//! A fake Shelly Gen2+ device for tests: a WebSocket RPC server that serves
//! canned device info/config/status, pushes `NotifyStatus`, optionally
//! demands digest auth, and can be stopped ("reboot") or made unresponsive.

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
    calls: Mutex<Vec<String>>,
    /// Outboxes of clients that have sent a request (and so told us their src).
    clients: Mutex<Vec<(u64, String, mpsc::UnboundedSender<String>)>>,
    next_connection: AtomicU64,
    accepted: AtomicUsize,
    nonce: AtomicU64,
    unresponsive: AtomicBool,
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
            calls: Mutex::default(),
            clients: Mutex::default(),
            next_connection: AtomicU64::new(0),
            accepted: AtomicUsize::new(0),
            nonce: AtomicU64::new(1_700_000_000),
            unresponsive: AtomicBool::new(false),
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
    let mut nonce: Option<u64> = None;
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

fn respond(state: &State, request: &Value, nonce: &mut Option<u64>) -> Value {
    let method = request["method"].as_str().unwrap_or_default();
    state.calls.lock().unwrap().push(method.to_owned());
    let mut reply = json!({"id": request["id"], "src": state.id(), "dst": request["src"]});

    // Like a real device, GetDeviceInfo is the one method open to everyone.
    if let Some(password) = &state.password
        && method != "Shelly.GetDeviceInfo"
        && !authorized(&state.id(), password, &request["auth"], *nonce)
    {
        let fresh = state.nonce.fetch_add(1, Ordering::SeqCst);
        *nonce = Some(fresh);
        let challenge = json!({"auth_type": "digest", "nonce": fresh, "nc": 1,
            "realm": state.id(), "algorithm": "SHA-256"});
        reply["error"] = json!({"code": 401, "message": challenge.to_string()});
        return reply;
    }
    match method {
        "Shelly.GetDeviceInfo" => reply["result"] = state.info.clone(),
        "Shelly.GetConfig" => reply["result"] = state.config.lock().unwrap().clone(),
        "Shelly.GetStatus" => reply["result"] = Value::Object(state.status.lock().unwrap().clone()),
        _ => reply["error"] = json!({"code": 404, "message": "No handler for method"}),
    }
    reply
}

fn authorized(realm: &str, password: &str, auth: &Value, nonce: Option<u64>) -> bool {
    let (Some(nonce), Some(cnonce), Some(nc), Some(response)) = (
        nonce,
        auth["cnonce"].as_str(),
        auth["nc"].as_u64(),
        auth["response"].as_str(),
    ) else {
        return false;
    };
    auth["nonce"].as_u64() == Some(nonce)
        && auth["realm"].as_str() == Some(realm)
        && auth["username"].as_str() == Some(auth::USERNAME)
        && response == auth::response(&auth::ha1(realm, password), &nonce.to_string(), nc, cnonce)
}
