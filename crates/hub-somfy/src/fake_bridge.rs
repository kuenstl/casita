//! A fake ESPSomfy-RTS bridge for tests: the HTTP interface and the
//! WebSocket as the firmware source (v2.4.7) has them, with shades that
//! only move when told to by the test.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::task::{JoinHandle, JoinSet};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

/// What `emitState` of the firmware puts into an event. The shade's type is
/// called `type` there.
const EVENT_FIELDS: [&str; 14] = [
    "shadeId",
    "remoteAddress",
    "name",
    "direction",
    "position",
    "target",
    "myPos",
    "tiltType",
    "flipCommands",
    "flipPosition",
    "flags",
    "sunSensor",
    "light",
    "sortOrder",
];

struct State {
    /// As `GET /shades` lists them.
    shades: Mutex<Vec<Value>>,
    /// Path and query of every HTTP request.
    requests: Mutex<Vec<String>>,
    /// When set, every command is refused with this message.
    refusal: Mutex<Option<String>>,
    events: broadcast::Sender<String>,
    accepted: AtomicUsize,
    unresponsive: AtomicBool,
}

impl State {
    fn emit(&self, event: &str, shade: &Value) {
        let mut payload = json!({ "type": shade["shadeType"] });
        for field in EVENT_FIELDS {
            payload[field] = shade[field].clone();
        }
        // The event name is not quoted, and slashes are escaped.
        let payload = payload.to_string().replace('/', "\\/");
        let _ = self.events.send(format!("42[{event},{payload}]"));
    }

    fn answer(&self, target: &str) -> (u16, String) {
        self.requests.lock().unwrap().push(target.to_owned());
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let error = |desc: &str| (500, json!({"status": "ERROR", "desc": desc}).to_string());
        let shades = self.shades.lock().unwrap();
        match path {
            "/shades" => (200, Value::from(shades.clone()).to_string()),
            "/shadeCommand" => {
                if let Some(refusal) = self.refusal.lock().unwrap().as_deref() {
                    return error(refusal);
                }
                let id = query
                    .split('&')
                    .find_map(|arg| arg.strip_prefix("shadeId="))
                    .and_then(|id| id.parse::<u8>().ok());
                match shades
                    .iter()
                    .find(|s| s["shadeId"].as_u64() == id.map(u64::from))
                {
                    // The firmware's slip: "flipPosition" is "flipCommands".
                    Some(shade) => (
                        200,
                        json!({
                            "shadeId": shade["shadeId"], "name": shade["name"],
                            "flipCommands": shade["flipCommands"],
                            "flipPosition": shade["flipCommands"],
                        })
                        .to_string(),
                    ),
                    None => error("Shade with the specified id not found."),
                }
            }
            _ => (404, format!("404 Service Not Found: {path}")),
        }
    }
}

pub struct FakeBridge {
    http: SocketAddr,
    ws: SocketAddr,
    state: Arc<State>,
    tasks: [JoinHandle<()>; 2],
}

impl FakeBridge {
    /// Starts a bridge on free localhost ports. `shades` is a list as
    /// `GET /shades` answers it.
    pub async fn start(shades: Value) -> Self {
        Self::start_with(0, 0, shades).await
    }

    /// Starts on given ports (0 = any).
    pub async fn start_with(http_port: u16, ws_port: u16, shades: Value) -> Self {
        let bind = async |port: u16| {
            TcpListener::bind(("127.0.0.1", port))
                .await
                .expect("bind fake bridge")
        };
        let (http, ws) = (bind(http_port).await, bind(ws_port).await);
        let state = Arc::new(State {
            shades: Mutex::new(shades.as_array().cloned().unwrap_or_default()),
            requests: Mutex::default(),
            refusal: Mutex::default(),
            events: broadcast::channel(256).0,
            accepted: AtomicUsize::new(0),
            unresponsive: AtomicBool::new(false),
        });
        Self {
            http: http.local_addr().unwrap(),
            ws: ws.local_addr().unwrap(),
            tasks: [
                tokio::spawn(serve(http, Arc::clone(&state), answer_http)),
                tokio::spawn(serve(ws, Arc::clone(&state), push_events)),
            ],
            state,
        }
    }

    pub fn http_port(&self) -> u16 {
        self.http.port()
    }

    pub fn ws_port(&self) -> u16 {
        self.ws.port()
    }

    fn change(&self, id: u8, change: &Value) -> Value {
        let mut shades = self.state.shades.lock().unwrap();
        let shade = shades
            .iter_mut()
            .find(|shade| shade["shadeId"] == id)
            .expect("known shade");
        for (field, value) in change.as_object().expect("an object") {
            shade[field] = value.clone();
        }
        shade.clone()
    }

    /// Changes a shade and pushes `shadeState`, as for a movement.
    pub fn move_shade(&self, id: u8, change: Value) {
        let shade = self.change(id, &change);
        self.state.emit("shadeState", &shade);
    }

    /// Changes a shade without pushing anything, as the bridge does when
    /// its settings are saved.
    pub fn save_shade(&self, id: u8, change: Value) {
        self.change(id, &change);
    }

    pub fn add_shade(&self, shade: Value) {
        self.state.shades.lock().unwrap().push(shade.clone());
        self.state.emit("shadeAdded", &shade);
    }

    pub fn remove_shade(&self, id: u8) {
        let shade = self.change(id, &json!({}));
        self.state.emit("shadeRemoved", &shade);
        let mut shades = self.state.shades.lock().unwrap();
        shades.retain(|shade| shade["shadeId"] != id);
    }

    /// Sends a text frame as is.
    pub fn push_raw(&self, text: &str) {
        let _ = self.state.events.send(text.to_owned());
    }

    /// Path and query of every HTTP request so far.
    pub fn requests(&self) -> Vec<String> {
        self.state.requests.lock().unwrap().clone()
    }

    /// The queries of every `/shadeCommand` so far.
    pub fn commands(&self) -> Vec<String> {
        self.requests()
            .iter()
            .filter_map(|request| request.strip_prefix("/shadeCommand?"))
            .map(str::to_owned)
            .collect()
    }

    /// Refuses commands with this message, or takes them again.
    pub fn refuse_commands(&self, message: Option<&str>) {
        *self.state.refusal.lock().unwrap() = message.map(str::to_owned);
    }

    /// Keeps connections open but stops reading and writing them.
    pub fn set_unresponsive(&self, unresponsive: bool) {
        self.state
            .unresponsive
            .store(unresponsive, Ordering::SeqCst);
    }

    /// How many WebSocket connections were accepted so far.
    pub fn connections(&self) -> usize {
        self.state.accepted.load(Ordering::SeqCst)
    }

    /// Cuts the power. Every connection drops.
    pub async fn stop(self) {
        for task in self.tasks {
            task.abort();
            let _ = task.await;
        }
    }
}

async fn serve<F: Future<Output = ()> + Send + 'static>(
    listener: TcpListener,
    state: Arc<State>,
    handle: impl Fn(TcpStream, Arc<State>) -> F,
) {
    // Dropped, and with it every connection, when the bridge stops.
    let mut connections = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        connections.spawn(handle(stream, Arc::clone(&state)));
        while connections.try_join_next().is_some() {}
    }
}

async fn answer_http(mut stream: TcpStream, state: Arc<State>) {
    let mut request = Vec::new();
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        match stream.read_buf(&mut request).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
    let request = String::from_utf8_lossy(&request);
    let target = request.split(' ').nth(1).unwrap_or_default();
    let (status, body) = state.answer(target);
    let answer = format!(
        "HTTP/1.1 {status} x\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(answer.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn push_events(stream: TcpStream, state: Arc<State>) {
    let mut events = state.events.subscribe();
    let Ok(mut socket) = accept_async(stream).await else {
        return;
    };
    state.accepted.fetch_add(1, Ordering::SeqCst);
    if socket.send(Message::text("Connected")).await.is_err() {
        return;
    }
    loop {
        if state.unresponsive.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            continue;
        }
        tokio::select! {
            event = events.recv() => match event {
                Ok(event) => if socket.send(Message::text(event)).await.is_err() { return },
                Err(_) => return,
            },
            // Reading also answers pings.
            message = socket.next() => match message {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
        }
    }
}
