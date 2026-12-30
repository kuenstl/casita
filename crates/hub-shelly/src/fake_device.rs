//! A fake Shelly Gen2+ device for tests: a WebSocket RPC server that serves
//! canned device info/config/status, pushes `NotifyStatus`, optionally
//! demands digest auth (firmware 2.0.0+ rules by default, older ones on
//! request), and can be stopped ("reboot") or made unresponsive.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

use crate::auth;
use crate::status::merge;

struct State {
    info: Value,
    config: Mutex<Value>,
    status: Mutex<Map<String, Value>>,
    password: Option<String>,
    logins: AtomicUsize,
    hide_auth: AtomicBool,
    calls: Mutex<Vec<String>>,
    /// Outboxes of clients that have sent a request (and so told us their src).
    clients: Mutex<Vec<(u64, String, mpsc::UnboundedSender<String>)>>,
    next_connection: AtomicU64,
    accepted: AtomicUsize,
    nonce: AtomicU64,
    /// Bumped to expire every nonce issued so far.
    nonce_epoch: AtomicU64,
    legacy_auth: AtomicBool,
    unresponsive: AtomicBool,
    /// When set, every command is refused with this message.
    command_error: Mutex<Option<String>>,
}

/// A nonce a connection was challenged with.
struct Issued {
    nonce: Value,
    epoch: u64,
    last_nc: u64,
}

enum Verdict {
    Granted,
    Denied,
    /// Right credentials, expired nonce.
    Stale,
}

impl State {
    fn id(&self) -> String {
        self.info["id"].as_str().unwrap_or("shelly-fake").to_owned()
    }

    fn notify(&self, method: &str, params: Value) {
        for (_, dst, tx) in self.clients.lock().unwrap().iter() {
            let frame = json!({"src": self.id(), "dst": dst, "method": method, "params": params});
            let _ = tx.send(frame.to_string());
        }
    }
}

pub struct FakeShelly {
    addr: SocketAddr,
    state: Arc<State>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl FakeShelly {
    /// Starts a device on a free localhost port.
    pub async fn start(info: Value, config: Value, status: Value) -> Self {
        Self::start_with(0, info, config, status, None).await
    }

    /// Starts on a given port (0 = any), optionally password protected.
    pub async fn start_with(
        port: u16,
        mut info: Value,
        config: Value,
        status: Value,
        password: Option<&str>,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("bind fake shelly");
        let addr = listener.local_addr().unwrap();
        info["auth_en"] = json!(password.is_some());
        let state = Arc::new(State {
            info,
            config: Mutex::new(config),
            status: Mutex::new(status.as_object().cloned().unwrap_or_default()),
            password: password.map(str::to_owned),
            logins: AtomicUsize::new(0),
            hide_auth: AtomicBool::new(false),
            calls: Mutex::default(),
            clients: Mutex::default(),
            next_connection: AtomicU64::new(0),
            accepted: AtomicUsize::new(0),
            nonce: AtomicU64::new(1_700_000_000),
            nonce_epoch: AtomicU64::new(0),
            legacy_auth: AtomicBool::new(false),
            unresponsive: AtomicBool::new(false),
            command_error: Mutex::default(),
        });
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(accept_loop(listener, Arc::clone(&state), stopped));
        Self {
            addr,
            state,
            stop,
            task,
        }
    }

    /// `ip:port`, as it would appear in the hub's config.
    pub fn address(&self) -> String {
        self.addr.to_string()
    }

    /// How many requests came with an answer to a login challenge.
    pub fn login_count(&self) -> usize {
        self.state.logins.load(Ordering::SeqCst)
    }

    /// Makes the device claim that it needs no password, and ask for one
    /// all the same.
    pub fn hide_auth(&self) {
        self.state.hide_auth.store(true, Ordering::SeqCst);
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Changes status like the device would and pushes `NotifyStatus`
    /// with just the delta.
    pub fn update_status(&self, delta: Value) {
        let delta = delta.as_object().cloned().unwrap_or_default();
        merge(&mut self.state.status.lock().unwrap(), &delta);
        let mut params = delta;
        params.insert("ts".into(), json!(1_707_326_940.5));
        self.state.notify("NotifyStatus", Value::Object(params));
    }

    /// Changes status without telling anyone (as if a notification was lost).
    pub fn set_status_silently(&self, delta: Value) {
        let delta = delta.as_object().cloned().unwrap_or_default();
        merge(&mut self.state.status.lock().unwrap(), &delta);
    }

    /// Replaces the config and announces `config_changed`.
    pub fn change_config(&self, config: Value) {
        *self.state.config.lock().unwrap() = config;
        let event = json!({"component": "sys", "event": "config_changed", "cfg_rev": 99});
        self.state.notify(
            "NotifyEvent",
            json!({"ts": 1_707_326_941.0, "events": [event]}),
        );
    }

    /// Every RPC method name received so far, in order.
    pub fn calls(&self) -> Vec<String> {
        self.state.calls.lock().unwrap().clone()
    }

    /// Clients that are connected and have made at least one request.
    pub fn client_count(&self) -> usize {
        self.state.clients.lock().unwrap().len()
    }

    /// TCP connections accepted since start.
    pub fn accepted_count(&self) -> usize {
        self.state.accepted.load(Ordering::SeqCst)
    }

    /// While unresponsive, sockets stay open but nothing is read or sent,
    /// not even pongs: a device that hung or fell off Wi-Fi.
    pub fn set_unresponsive(&self, unresponsive: bool) {
        self.state
            .unresponsive
            .store(unresponsive, Ordering::SeqCst);
    }

    /// Switches to the digest rules of firmware before 2.0.0: numeric
    /// nonce, a count in the challenge, no tracking of the count.
    pub fn set_legacy_auth(&self, legacy: bool) {
        self.state.legacy_auth.store(legacy, Ordering::SeqCst);
    }

    /// Expires every nonce issued so far; the next request with one gets a
    /// `stale` challenge.
    pub fn expire_nonces(&self) {
        self.state.nonce_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Makes the device refuse every command with `message` (`None` to
    /// accept them again), like a relay in overpower protection.
    pub fn refuse_commands(&self, message: Option<&str>) {
        *self.state.command_error.lock().unwrap() = message.map(str::to_owned);
    }

    /// The current value of one status field, e.g. `("switch:0", "output")`.
    pub fn status(&self, component: &str, field: &str) -> Value {
        self.state.status.lock().unwrap()[component][field].clone()
    }

    /// Closes everything, like a power cut. Returns the port so the device
    /// can "boot" again with [`FakeShelly::start_with`].
    pub async fn stop(self) -> u16 {
        self.stop.send_replace(true);
        let _ = self.task.await;
        self.addr.port()
    }
}

async fn accept_loop(listener: TcpListener, state: Arc<State>, mut stop: watch::Receiver<bool>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { break };
                state.accepted.fetch_add(1, Ordering::SeqCst);
                connections.spawn(serve(stream, Arc::clone(&state), stop.clone()));
            }
        }
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
}

async fn serve(stream: TcpStream, state: Arc<State>, mut stop: watch::Receiver<bool>) {
    let Ok(mut socket) = accept_async(stream).await else {
        return;
    };
    let connection = state.next_connection.fetch_add(1, Ordering::SeqCst);
    let (tx, mut outbox) = mpsc::unbounded_channel::<String>();
    // The nonce this connection was challenged with, once it was.
    let mut nonce: Option<Issued> = None;
    loop {
        if state.unresponsive.load(Ordering::SeqCst) {
            tokio::select! {
                _ = stop.changed() => break,
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => continue,
            }
        }
        tokio::select! {
            _ = stop.changed() => break,
            Some(text) = outbox.recv() => {
                if socket.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
            message = socket.next() => {
                let Some(Ok(message)) = message else { break };
                // A frame that raced with becoming unresponsive is lost too.
                if state.unresponsive.load(Ordering::SeqCst) { continue }
                let Message::Text(text) = message else { continue };
                let Ok(request) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                let reply = respond(&state, &request, &mut nonce);
                if let Some(src) = request["src"].as_str() {
                    let mut clients = state.clients.lock().unwrap();
                    if !clients.iter().any(|(id, ..)| *id == connection) {
                        clients.push((connection, src.to_owned(), tx.clone()));
                    }
                }
                if socket.send(Message::text(reply.to_string())).await.is_err() {
                    break;
                }
            }
        }
    }
    state
        .clients
        .lock()
        .unwrap()
        .retain(|(id, ..)| *id != connection);
}

fn respond(state: &State, request: &Value, issued: &mut Option<Issued>) -> Value {
    let method = request["method"].as_str().unwrap_or_default();
    state.calls.lock().unwrap().push(method.to_owned());
    if request["auth"].is_object() {
        state.logins.fetch_add(1, Ordering::SeqCst);
    }
    let mut reply = json!({"id": request["id"], "src": state.id(), "dst": request["src"]});

    // Like a real device, GetDeviceInfo is the one method open to everyone.
    if let Some(password) = &state.password
        && method != "Shelly.GetDeviceInfo"
    {
        let epoch = state.nonce_epoch.load(Ordering::SeqCst);
        let verdict = authorized(&state.id(), password, &request["auth"], issued, epoch);
        if !matches!(verdict, Verdict::Granted) {
            let fresh = state.nonce.fetch_add(1, Ordering::SeqCst);
            let mut challenge =
                json!({"auth_type": "digest", "realm": state.id(), "algorithm": "SHA-256"});
            let nonce = if state.legacy_auth.load(Ordering::SeqCst) {
                challenge["nc"] = json!(1);
                json!(fresh)
            } else {
                json!(format!("AAAAAABn{fresh:x}="))
            };
            challenge["nonce"] = nonce.clone();
            if matches!(verdict, Verdict::Stale) {
                challenge["stale"] = json!(true);
            }
            *issued = Some(Issued {
                nonce,
                epoch,
                last_nc: 0,
            });
            reply["error"] = json!({"code": 401, "message": challenge.to_string()});
            return reply;
        }
    }
    match method {
        "Shelly.GetDeviceInfo" => {
            reply["result"] = state.info.clone();
            if state.hide_auth.load(Ordering::SeqCst) {
                reply["result"]["auth_en"] = json!(false);
            }
        }
        "Shelly.GetConfig" => reply["result"] = state.config.lock().unwrap().clone(),
        "Shelly.GetStatus" => reply["result"] = Value::Object(state.status.lock().unwrap().clone()),
        _ => match command(state, method, &request["params"]) {
            Ok(result) => reply["result"] = result,
            Err((code, message)) => reply["error"] = json!({"code": code, "message": message}),
        },
    }
    reply
}

/// Executes `Switch.*`, `Light.*` and `Cover.*` the way a device does: the status
/// changes and the change is announced with `NotifyStatus`.
fn command(state: &State, method: &str, params: &Value) -> Result<Value, (i64, String)> {
    let Some((kind, verb)) = method.split_once('.') else {
        return Err((404, "No handler for method".into()));
    };
    let component = format!("{}:{}", kind.to_ascii_lowercase(), params["id"]);
    let current = state.status.lock().unwrap().get(&component).cloned();
    let known = matches!(
        method,
        "Switch.Set" | "Switch.Toggle" | "Light.Set" | "Light.Toggle"
    ) || matches!(
        method,
        "Cover.Open" | "Cover.Close" | "Cover.Stop" | "Cover.GoToPosition"
    );
    if !known {
        return Err((404, "No handler for method".into()));
    }
    let Some(current) = current else {
        return Err((
            -105,
            format!("Argument 'id', value {} not found!", params["id"]),
        ));
    };
    if let Some(message) = state.command_error.lock().unwrap().clone() {
        return Err((-1, message));
    }
    let (delta, result) = match (kind, verb) {
        ("Switch", "Set") => {
            let Some(on) = params["on"].as_bool() else {
                return Err((-103, "Missing required argument 'on'!".into()));
            };
            (json!({"output": on}), json!({"was_on": current["output"]}))
        }
        ("Light", "Set") => {
            let mut light = Map::new();
            if let Some(on) = params["on"].as_bool() {
                light.insert("output".into(), json!(on));
            }
            match params["brightness"].as_u64() {
                Some(1..=100) => light.insert("brightness".into(), params["brightness"].clone()),
                Some(_) => return Err((-105, "Argument 'brightness' is invalid".into())),
                None => None,
            };
            (Value::Object(light), Value::Null)
        }
        ("Switch" | "Light", _) => {
            let was_on = current["output"].as_bool().unwrap_or(false);
            (json!({"output": !was_on}), json!({"was_on": was_on}))
        }
        ("Cover", "Open") => (json!({"state": "open", "current_pos": 100}), Value::Null),
        ("Cover", "Close") => (json!({"state": "closed", "current_pos": 0}), Value::Null),
        ("Cover", "Stop") => (json!({"state": "stopped"}), Value::Null),
        _ => {
            if current["pos_control"] != json!(true) {
                return Err((-1, "Cover is not calibrated".into()));
            }
            let Some(pos) = params["pos"].as_u64().filter(|pos| *pos <= 100) else {
                return Err((-105, "Argument 'pos' is invalid".into()));
            };
            let motion = match pos {
                0 => "closed",
                100 => "open",
                _ => "stopped",
            };
            (json!({"state": motion, "current_pos": pos}), Value::Null)
        }
    };
    let mut patch = Map::new();
    patch.insert(component, delta);
    merge(&mut state.status.lock().unwrap(), &patch);
    patch.insert("ts".into(), json!(1_707_326_950.0));
    state.notify("NotifyStatus", Value::Object(patch));
    Ok(result)
}

/// Checks an `auth` object the way the documentation describes: firmware
/// 2.0.0+ wants a string nonce, `nc` as eight hex digits that grow with
/// every request and a numeric `cnonce`; older firmware a numeric nonce
/// and an untracked numeric `nc`.
fn authorized(
    realm: &str,
    password: &str,
    auth: &Value,
    issued: &mut Option<Issued>,
    epoch: u64,
) -> Verdict {
    let Some(issued) = issued else {
        return Verdict::Denied;
    };
    let text = |value: &Value| match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let (Some(response), true, true) = (
        auth["response"].as_str(),
        auth["cnonce"].is_number(),
        auth["nonce"] == issued.nonce,
    ) else {
        return Verdict::Denied;
    };
    let legacy = issued.nonce.is_number();
    let count = match &auth["nc"] {
        Value::Number(nc) if legacy => nc.as_u64(),
        Value::String(nc) if !legacy && nc.len() == 8 => u64::from_str_radix(nc, 16).ok(),
        _ => None,
    };
    let Some(count) = count else {
        return Verdict::Denied;
    };
    let expected = auth::response(
        &auth::ha1(realm, password),
        &text(&issued.nonce),
        &text(&auth["nc"]),
        &text(&auth["cnonce"]),
    );
    if auth["realm"].as_str() != Some(realm)
        || auth["username"].as_str() != Some(auth::USERNAME)
        || response != expected
        || (!legacy && count <= issued.last_nc)
    {
        return Verdict::Denied;
    }
    if issued.epoch != epoch {
        return Verdict::Stale;
    }
    issued.last_nc = count;
    Verdict::Granted
}
