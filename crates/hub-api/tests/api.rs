//! HTTP routes via the router, WebSocket stream via a real socket.

use std::path::PathBuf;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use futures_util::{SinkExt, StreamExt};
use hub_api::{AppState, PushInfo, router, serve};
use hub_core::automation::{AutomationBoard, AutomationStatus};
use hub_core::command::{ActionKind, CommandGate, CommandRouter};
use hub_core::config::ControlFrom;
use hub_core::entity::{
    DeviceInfo, EntityId, EntityInfo, EntityKind, EntityState, SensorValue, Timestamp,
};
use hub_core::groups::{GroupConfig, Groups};
use hub_core::notify::EndpointPolicy;
use hub_core::recordings::{Clip, Recordings};
use hub_core::rooms::{DashboardConfig, RoomConfig, Rooms};
use hub_core::shutdown::{self, ShutdownTrigger};
use hub_core::store::StateStore;
use hub_core::video::{CameraFeeds, Feed, LensFeeds, Packet};
use hub_history::History;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

const HUMIDITY: &str = "z2m.0x01.humidity";

struct TestApp {
    state: AppState,
    trigger: ShutdownTrigger,
    db: PathBuf,
}

impl Drop for TestApp {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.db.display()));
        }
        let _ = std::fs::remove_dir_all(self.state.recordings.dir());
    }
}

fn info(key: &str, kind: EntityKind) -> EntityInfo {
    EntityInfo {
        id: EntityId::new("z2m", "0x01", key),
        kind,
        name: format!("Bath {key}"),
        device: DeviceInfo {
            name: "Bath".into(),
            manufacturer: Some("SONOFF".into()),
            model: Some("SNZB-02D".into()),
        },
        class: Some(key.to_owned()),
        unit: Some("%".into()),
        commands: Vec::new(),
    }
}

fn number(value: f64) -> EntityState {
    EntityState::Sensor {
        value: SensorValue::Number(value),
    }
}

/// A store with a humidity sensor (three readings, all in history) and a
/// temperature sensor that never reported.
async fn app(name: &str) -> TestApp {
    let db = std::env::temp_dir().join(format!("casita-api-{}-{name}.db", std::process::id()));
    let _ = std::fs::remove_file(&db);
    let history = History::open(&db).await.unwrap();
    let store = StateStore::default();
    let mut events = store.subscribe();
    let humidity = info("humidity", EntityKind::Sensor);
    store.upsert(humidity.clone());
    store.upsert(info("temperature", EntityKind::Sensor));
    for (ts, value) in [(1000, 50.0), (2000, 55.5), (3000, 53.0)] {
        store
            .set_state(&humidity.id, number(value), Timestamp(ts))
            .unwrap();
    }
    let recorded: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    history.write(&recorded).await.unwrap();

    let (trigger, shutdown) = shutdown::channel();
    TestApp {
        state: AppState {
            history,
            commands: CommandRouter::new(store.clone(), CommandGate::new(true)),
            api_token: None,
            allowed_hosts: Default::default(),
            // Requests made without a connection have no sender.
            control_from: ControlFrom::Anywhere,
            automations: AutomationBoard::default(),
            rooms: Default::default(),
            groups: Default::default(),
            notifier: Default::default(),
            push: None,
            cameras: Default::default(),
            recordings: Recordings::new(&db.with_extension("video"), Duration::MAX, u64::MAX),
            store,
            status: Default::default(),
            shutdown,
        },
        trigger,
        db,
    }
}

async fn request(app: &TestApp, method: Method, uri: &str) -> (StatusCode, Value) {
    send(app, method, uri, None, None).await
}

async fn send(
    app: &TestApp,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = router(app.state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get(app: &TestApp, uri: &str) -> (StatusCode, Value) {
    request(app, Method::GET, uri).await
}

#[tokio::test]
async fn health_reports_counts_and_read_only() {
    let app = app("health").await;
    let (status, body) = get(&app, "/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["read_only"], true);
    assert_eq!(
        (body["entities"].as_u64(), body["available"].as_u64()),
        (Some(2), Some(1))
    );
}

#[tokio::test]
async fn health_is_degraded_while_something_essential_is_down() {
    let app = app("degraded").await;
    let mqtt = app.state.status.part("mqtt");
    app.state.status.minor("shelly.plug").down("unplugged");
    mqtt.up();
    let (_, body) = get(&app, "/health").await;
    assert_eq!(
        body["status"], "ok",
        "one missing plug is not the hub's fault"
    );

    mqtt.down("connection refused");
    let (status, body) = get(&app, "/health").await;
    assert_eq!(status, StatusCode::OK, "the hub itself still answers");
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["problems"].as_array().unwrap().len(), 1);
    assert_eq!(body["problems"][0]["name"], "mqtt");
    assert_eq!(body["problems"][0]["message"], "connection refused");

    mqtt.up();
    assert_eq!(get(&app, "/health").await.1["status"], "ok");
}

#[tokio::test]
async fn status_lists_the_parts_and_the_latest_runs() {
    let app = app("status").await;
    app.state.history.begin_run("1.2.3").await.unwrap();
    let mqtt = app.state.status.part("mqtt");
    mqtt.up();
    mqtt.down("gone");
    let (status, body) = get(&app, "/status").await;
    assert_eq!(status, StatusCode::OK);
    let part = &body["parts"][0];
    assert_eq!(
        (&part["name"], &part["state"], &part["interruptions"]),
        (&json!("mqtt"), &json!("down"), &json!(1))
    );
    assert_eq!(part["last_problem"]["message"], "gone");
    assert_eq!(body["runs"][0]["version"], "1.2.3");
    assert_eq!(body["runs"][0]["outcome"], "running");
    assert!(body["uptime_secs"].is_u64());
    #[cfg(target_os = "linux")]
    {
        assert!(body["memory_bytes"].as_u64().unwrap() > 100_000);
        assert!(body["open_files"].as_u64().unwrap() > 2);
    }

    // With the database gone, the rest is still told.
    app.state.history.close().await;
    let (status, body) = get(&app, "/status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["parts"][0]["name"], "mqtt");
    assert_eq!(body["runs"], json!([]));
}

#[tokio::test]
async fn lists_entities_sorted_with_full_detail() {
    let app = app("list").await;
    let (status, body) = get(&app, "/entities").await;
    assert_eq!(status, StatusCode::OK);
    let entities = body.as_array().unwrap();
    assert_eq!(entities.len(), 2);
    assert_eq!(
        entities[0],
        json!({
            "id": HUMIDITY,
            "kind": "sensor",
            "name": "Bath humidity",
            "device": {"name": "Bath", "manufacturer": "SONOFF", "model": "SNZB-02D"},
            "class": "humidity",
            "unit": "%",
            "state": {"kind": "sensor", "value": 53.0},
            "available": true,
            "last_changed": 3000,
            "last_seen": 3000
        })
    );
    assert_eq!(entities[1]["id"], "z2m.0x01.temperature");
    assert_eq!(entities[1]["state"], Value::Null);
    assert_eq!(entities[1]["available"], false);
}

#[tokio::test]
async fn single_entity_and_errors() {
    let app = app("single").await;
    let (status, body) = get(&app, &format!("/entities/{HUMIDITY}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["state"]["value"], 53.0);

    let (status, body) = get(&app, "/entities/z2m.0x01.nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body["error"].as_str().unwrap().contains("unknown entity"));

    let (status, body) = get(&app, "/entities/Not%20An%20Id").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("invalid entity id")
    );

    let (status, body) = get(&app, "/nothing/here").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "no such route");
}

#[tokio::test]
async fn history_with_range_and_limit() {
    let app = app("history").await;
    let (status, body) = get(&app, &format!("/entities/{HUMIDITY}/history")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "entity_id": HUMIDITY,
            "points": [
                {"ts": 1000, "state": {"kind": "sensor", "value": 50.0}, "available": true},
                {"ts": 2000, "state": {"kind": "sensor", "value": 55.5}, "available": true},
                {"ts": 3000, "state": {"kind": "sensor", "value": 53.0}, "available": true}
            ]
        })
    );

    let timestamps = |body: &Value| -> Vec<i64> {
        body["points"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["ts"].as_i64().unwrap())
            .collect()
    };
    let (_, body) = get(
        &app,
        &format!("/entities/{HUMIDITY}/history?from=1500&to=2500"),
    )
    .await;
    assert_eq!(timestamps(&body), [2000]);
    let (_, body) = get(&app, &format!("/entities/{HUMIDITY}/history?limit=2")).await;
    assert_eq!(timestamps(&body), [2000, 3000]);

    // Known entity without history: empty list, not an error.
    let (status, body) = get(&app, "/entities/z2m.0x01.temperature/history").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(timestamps(&body), Vec::<i64>::new());
}

#[tokio::test]
async fn history_errors() {
    let app = app("history-errors").await;
    let (status, _) = get(&app, "/entities/z2m.0x01.nope/history").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&app, &format!("/entities/{HUMIDITY}/history?from=abc")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = get(&app, &format!("/entities/{HUMIDITY}/history?from=9&to=1")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "from must not be after to");
}

#[tokio::test]
async fn history_of_a_removed_entity_is_still_served() {
    let app = app("removed").await;
    app.state.store.remove(&EntityId::parse(HUMIDITY).unwrap());
    let (status, body) = get(&app, &format!("/entities/{HUMIDITY}/history")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["points"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn nothing_can_be_written_through_the_api() {
    let app = app("readonly").await;
    for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
        for uri in ["/entities", &format!("/entities/{HUMIDITY}"), "/ws"] {
            let (status, _) = request(&app, method.clone(), uri).await;
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
        }
    }
    let (_, body) = get(&app, &format!("/entities/{HUMIDITY}")).await;
    assert_eq!(body["state"]["value"], 53.0);
}

async fn next_json<S>(socket: &mut S) -> Value
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let message = timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("timed out waiting for a websocket message")
            .expect("websocket closed")
            .unwrap();
        if let Message::Text(text) = message {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

#[tokio::test]
async fn websocket_sends_snapshot_then_changes_and_closes_on_shutdown() {
    let app = app("ws").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, app.state.clone()));
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/ws"))
        .await
        .unwrap();

    let snapshot = next_json(&mut socket).await;
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["entities"].as_array().unwrap().len(), 2);
    assert_eq!(snapshot["entities"][0]["state"]["value"], 53.0);

    let store = &app.state.store;
    let humidity = EntityId::parse(HUMIDITY).unwrap();
    store
        .set_state(&humidity, number(60.0), Timestamp(4000))
        .unwrap();
    store
        .set_state(&humidity, number(60.0), Timestamp(4500))
        .unwrap();
    store
        .set_available(&humidity, false, Timestamp(5000))
        .unwrap();
    store.remove(&humidity);

    let changed = next_json(&mut socket).await;
    assert_eq!(
        (&changed["type"], &changed["change"]),
        (&json!("changed"), &json!("state"))
    );
    assert_eq!(changed["entity"]["id"], HUMIDITY);
    assert_eq!(changed["entity"]["state"]["value"], 60.0);
    assert_eq!(changed["entity"]["last_changed"], 4000);

    // The unchanged report at t=4500 produced nothing.
    let unavailable = next_json(&mut socket).await;
    assert_eq!(unavailable["change"], "availability");
    assert_eq!(unavailable["entity"]["available"], false);
    assert_eq!(
        next_json(&mut socket).await,
        json!({"type": "removed", "id": HUMIDITY})
    );

    // Messages from the client are ignored, the stream keeps working.
    use futures_util::SinkExt;
    socket
        .send(Message::text(r#"{"type":"set","id":"x","on":true}"#))
        .await
        .unwrap();
    store.upsert(info("battery", EntityKind::Sensor));
    assert_eq!(next_json(&mut socket).await["change"], "added");

    app.trigger.trigger();
    let closed = timeout(Duration::from_secs(5), async {
        while let Some(Ok(message)) = socket.next().await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    });
    closed.await.expect("server closes the stream on shutdown");
    timeout(Duration::from_secs(5), server)
        .await
        .expect("server stops")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn plain_http_over_a_real_socket() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let app = app("http").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, app.state.clone()));

    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(response.contains("application/json"));
    assert!(response.contains(r#""status":"ok""#));

    app.trigger.trigger();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

const PLUG: &str = "/entities/fake.dev.plug/command";

/// A writable hub with token "s3cret" and one switch served by an adapter
/// that accepts everything and reports the new state.
async fn writable(name: &str, read_only: bool) -> TestApp {
    let mut app = app(name).await;
    let store = app.state.store.clone();
    let id = EntityId::new("fake", "dev", "plug");
    store.upsert(EntityInfo {
        id: id.clone(),
        kind: EntityKind::Switch,
        name: "Plug".into(),
        device: DeviceInfo {
            name: "Dev".into(),
            manufacturer: None,
            model: None,
        },
        class: None,
        unit: None,
        commands: ActionKind::SWITCH.to_vec(),
    });
    store
        .set_state(&id, EntityState::Switch { on: false }, Timestamp(1))
        .unwrap();
    let router = CommandRouter::new(store.clone(), CommandGate::new(read_only));
    let mut requests = router.register("fake");
    tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            let on = request.command.action == hub_core::command::Action::TurnOn;
            let _ = store.set_state(
                &request.command.entity,
                EntityState::Switch { on },
                Timestamp(2),
            );
            let _ = request.reply.send(Ok(()));
        }
    });
    app.state.commands = router;
    app.state.api_token = Some("s3cret".into());
    app
}

#[tokio::test]
async fn command_with_the_token_is_sent() {
    let app = writable("command-ok", false).await;
    let body = json!({"action": "turn_on"});
    let (status, reply) = send(&app, Method::POST, PLUG, Some("s3cret"), Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["status"], "accepted");
    assert_eq!(reply["command"]["action"], "turn_on");

    let (_, entity) = get(&app, "/entities/fake.dev.plug").await;
    assert_eq!(entity["state"]["on"], true);
    assert_eq!(entity["commands"], json!(["turn_on", "turn_off", "toggle"]));
    // Read-only entities do not advertise commands at all.
    let (_, sensor) = get(&app, &format!("/entities/{HUMIDITY}")).await;
    assert!(sensor.get("commands").is_none());
}

#[tokio::test]
async fn command_needs_the_right_token() {
    let app = writable("command-auth", false).await;
    let body = || Some(json!({"action": "turn_on"}));
    for token in [None, Some("wrong"), Some("s3cre"), Some("s3cret ")] {
        let (status, _) = send(&app, Method::POST, PLUG, token, body()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "token {token:?}");
    }
    let (_, entity) = get(&app, "/entities/fake.dev.plug").await;
    assert_eq!(entity["state"]["on"], false);
}

/// One request over a real connection from this machine, as `tailscale
/// serve` makes it. `from` is who that says is asking.
async fn passed_on(
    address: std::net::SocketAddr,
    head: &str,
    from: Option<&str>,
    body: &str,
) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let from = from.map_or(String::new(), |from| format!("X-Forwarded-For: {from}\r\n"));
    let request = format!(
        "{head} HTTP/1.1\r\nHost: pi\r\nConnection: close\r\n{from}\
         Authorization: Bearer s3cret\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

#[tokio::test]
async fn the_token_counts_only_through_tailscale() {
    let mut app = writable("tailscale-only", false).await;
    app.state.control_from = ControlFrom::Tailscale;
    app.state.cameras = [CameraFeeds {
        id: "door".into(),
        name: "Haustür".into(),
        lenses: vec![LensFeeds::default()],
    }]
    .into();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, app.state.clone()));
    let command = format!("POST {PLUG}");
    let on = r#"{"action": "turn_on"}"#;

    // The home network: everything can be read, nothing done.
    let lan = Some("192.168.1.9");
    let health = passed_on(address, "GET /health", lan, "").await;
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert!(health.contains(r#""control":false"#), "{health}");
    let entities = passed_on(address, "GET /entities", lan, "").await;
    assert!(entities.contains("fake.dev.plug"), "{entities}");
    for (head, body) in [
        (command.as_str(), on),
        ("POST /push/test", ""),
        ("POST /push/subscriptions", "{}"),
        ("DELETE /push/subscriptions", "{}"),
    ] {
        let refused = passed_on(address, head, lan, body).await;
        assert!(refused.starts_with("HTTP/1.1 403"), "{head}: {refused}");
        assert!(refused.contains("tailscale_only"), "{head}: {refused}");
    }
    let (_, entity) = get(&app, "/entities/fake.dev.plug").await;
    assert_eq!(entity["state"]["on"], false);

    // Without a known sender the answer is no as well.
    let body = Some(json!({"action": "turn_on"}));
    let (status, reply) = send(&app, Method::POST, PLUG, Some("s3cret"), body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(reply["code"], "tailscale_only");

    // Live video does not even open.
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let video = |from: &'static str| {
        let mut request = format!("ws://{address}/cameras/door/1/live")
            .into_client_request()
            .unwrap();
        let headers = request.headers_mut();
        headers.insert("x-forwarded-for", from.parse().unwrap());
        tokio_tungstenite::connect_async(request)
    };
    assert!(video("192.168.1.9").await.is_err());
    assert!(video("100.100.1.2").await.is_ok());

    // A machine in the tailnet, with the token.
    let tailnet = Some("100.100.1.2");
    let health = passed_on(address, "GET /health", tailnet, "").await;
    assert!(health.contains(r#""control":true"#), "{health}");
    let sent = passed_on(address, &command, tailnet, on).await;
    assert!(sent.starts_with("HTTP/1.1 200"), "{sent}");
    let (_, entity) = get(&app, "/entities/fake.dev.plug").await;
    assert_eq!(entity["state"]["on"], true);

    app.trigger.trigger();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn read_only_hub_refuses_commands() {
    // With a token configured: authenticated, then refused by the gate.
    let app = writable("command-ro", true).await;
    let body = || Some(json!({"action": "turn_on"}));
    let (status, reply) = send(&app, Method::POST, PLUG, Some("s3cret"), body()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(reply["code"], "read_only");
    // Without any token configured the answer is the same.
    let mut bare = app.state.clone();
    bare.api_token = None;
    let request = Request::builder()
        .method(Method::POST)
        .uri(PLUG)
        .header("content-type", "application/json")
        .body(Body::from(r#"{"action":"turn_on"}"#))
        .unwrap();
    let response = router(bare).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let (_, entity) = get(&app, "/entities/fake.dev.plug").await;
    assert_eq!(entity["state"]["on"], false);
}

#[tokio::test]
async fn command_errors_have_fitting_statuses() {
    let app = writable("command-errors", false).await;
    let token = Some("s3cret");
    let cases = [
        (PLUG, json!({"action": "open"}), 422, "unsupported"),
        (PLUG, json!({"action": "explode"}), 422, "invalid"),
        (
            PLUG,
            json!({"action": "set_position", "position": 400}),
            422,
            "invalid",
        ),
        (
            "/entities/fake.dev.nope/command",
            json!({"action": "turn_on"}),
            404,
            "unknown_entity",
        ),
        (
            "/entities/z2m.0x01.temperature/command",
            json!({"action": "turn_on"}),
            422,
            "unsupported",
        ),
    ];
    for (uri, body, status, code) in cases {
        let (got, reply) = send(&app, Method::POST, uri, token, Some(body.clone())).await;
        assert_eq!(got.as_u16(), status, "{uri} {body}: {reply}");
        assert_eq!(reply["code"], code, "{uri} {body}");
    }
    let (status, _) = send(&app, Method::POST, PLUG, token, None).await;
    assert!(status.is_client_error());
    let (status, _) = send(&app, Method::POST, "/entities/Bad.Id/command", token, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // An entity whose device is gone.
    let id = EntityId::new("fake", "dev", "plug");
    app.state
        .store
        .set_available(&id, false, Timestamp(5))
        .unwrap();
    let body = Some(json!({"action": "turn_on"}));
    let (status, reply) = send(&app, Method::POST, PLUG, token, body).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["code"], "unavailable");
}

#[tokio::test]
async fn audit_log_is_served() {
    let app = writable("commands-list", false).await;
    let writer = app.state.history.spawn_writer(
        &app.state.store,
        Some(app.state.commands.audit()),
        Duration::from_secs(86_400),
        app.state.shutdown.clone(),
    );
    let body = Some(json!({"action": "turn_on"}));
    send(&app, Method::POST, PLUG, Some("s3cret"), body).await;
    let body = Some(json!({"action": "open"}));
    send(&app, Method::POST, PLUG, Some("s3cret"), body).await;
    app.trigger.trigger();
    writer.await.unwrap();

    let (status, reply) = get(&app, "/commands?limit=10").await;
    assert_eq!(status, StatusCode::OK);
    let commands = reply["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0]["result"], "unsupported");
    assert_eq!(commands[1]["result"], "ok");
    assert_eq!(commands[1]["source"], "api");
    assert_eq!(commands[1]["entity"], "fake.dev.plug");
    assert_eq!(commands[1]["action"], "turn_on");
}

#[tokio::test]
async fn automations_are_listed() {
    let app = app("automations").await;
    app.state.automations.set(vec![AutomationStatus {
        name: "Fan on".into(),
        enabled: true,
        disabled_reason: None,
        last_fired: Some(Timestamp(5000)),
        fired: 3,
    }]);
    let (status, body) = get(&app, "/automations").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"dry_run": true, "automations": [
            {"name": "Fan on", "enabled": true, "last_fired": 5000, "fired": 3}
        ]})
    );
}

#[tokio::test]
async fn rooms_group_the_entities() {
    let mut app = app("rooms").await;
    let (status, body) = get(&app, "/rooms").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rooms"][0]["name"], "Other");
    assert_eq!(body["rooms"][0]["entities"].as_array().unwrap().len(), 2);

    let rooms = [RoomConfig {
        name: "Bath".into(),
        members: vec!["z2m.0x01".into()],
    }];
    let dashboard = DashboardConfig {
        hidden: vec!["*.temperature".into()],
    };
    app.state.rooms = Rooms::new(&rooms, &dashboard).unwrap().into();
    let (_, body) = get(&app, "/rooms").await;
    assert_eq!(
        body,
        json!({"rooms": [{"name": "Bath", "entities": [HUMIDITY]}], "groups": []})
    );

    let mut blind = info("cover", EntityKind::Cover);
    blind.commands = vec![ActionKind::Open, ActionKind::Close];
    app.state.store.upsert(blind);
    let groups = [GroupConfig {
        name: "First floor".into(),
        members: vec!["z2m.0x01".into()],
    }];
    app.state.groups = Groups::new(&groups).unwrap().into();
    let (_, body) = get(&app, "/rooms").await;
    assert_eq!(
        body["groups"],
        json!([{"name": "First floor", "entities": ["z2m.0x01.cover"]}])
    );
}

fn browser_subscription(endpoint: &str) -> Value {
    json!({
        "endpoint": endpoint,
        "expirationTime": null,
        "keys": {
            // The browser key of RFC 8291, appendix A.
            "p256dh": "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            "auth": "BTBZMqHH6r4Tts7J_aSIgg",
        },
    })
}

#[tokio::test]
async fn push_subscriptions_need_the_token_and_a_known_service() {
    // Read-only on purpose: notifications do not depend on it.
    let mut app = app("push").await;
    let good = browser_subscription("https://fcm.googleapis.com/fcm/send/abc");
    let subscribe = |app: &TestApp, token: Option<&'static str>, body: Value| {
        let state = app.state.clone();
        async move {
            let app = TestApp {
                state,
                trigger: shutdown::channel().0,
                db: PathBuf::new(),
            };
            send(&app, Method::POST, "/push/subscriptions", token, Some(body)).await
        }
    };

    let (status, body) = get(&app, "/push/key").await;
    assert_eq!((status, body), (StatusCode::OK, json!({"enabled": false})));
    // No token configured at all.
    let (status, body) = subscribe(&app, Some("s3cret"), good.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "no_token");

    app.state.api_token = Some("s3cret".into());
    let (status, body) = subscribe(&app, Some("s3cret"), good.clone()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "push_disabled");

    app.state.push = Some(PushInfo {
        public_key: "BPublicKey".into(),
        policy: EndpointPolicy::KnownServices,
    });
    let (_, body) = get(&app, "/push/key").await;
    assert_eq!(body, json!({"enabled": true, "public_key": "BPublicKey"}));

    for token in [None, Some("wrong")] {
        let (status, _) = subscribe(&app, token, good.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    for bad in [
        browser_subscription("https://192.168.1.1/admin"),
        browser_subscription("http://fcm.googleapis.com/fcm/send/abc"),
        json!({"endpoint": "https://fcm.googleapis.com/x", "keys": {"p256dh": "AAAA", "auth": "AAAA"}}),
        json!({"endpoint": "https://fcm.googleapis.com/x"}),
    ] {
        let (status, body) = subscribe(&app, Some("s3cret"), bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert_eq!(body["code"], "invalid");
    }
    assert!(
        app.state
            .history
            .push_subscriptions()
            .await
            .unwrap()
            .is_empty()
    );

    for _ in 0..2 {
        let (status, body) = subscribe(&app, Some("s3cret"), good.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let stored = app.state.history.push_subscriptions().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].endpoint,
        "https://fcm.googleapis.com/fcm/send/abc"
    );
    assert_eq!(stored[0].auth, "BTBZMqHH6r4Tts7J_aSIgg");

    let gone = json!({"endpoint": "https://fcm.googleapis.com/fcm/send/abc"});
    let (status, _) = send(
        &app,
        Method::DELETE,
        "/push/subscriptions",
        None,
        Some(gone.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(
        &app,
        Method::DELETE,
        "/push/subscriptions",
        Some("s3cret"),
        Some(gone.clone()),
    )
    .await;
    assert_eq!(
        (status, body["removed"].as_bool()),
        (StatusCode::OK, Some(true))
    );
    let (_, body) = send(
        &app,
        Method::DELETE,
        "/push/subscriptions",
        Some("s3cret"),
        Some(gone),
    )
    .await;
    assert_eq!(body["removed"], false);
}

#[tokio::test]
async fn test_notification_is_raised_and_notifications_are_listed() {
    let mut app = app("notifications").await;
    app.state.api_token = Some("s3cret".into());
    let mut raised = app.state.notifier.subscribe();

    let (status, _) = send(&app, Method::POST, "/push/test", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(raised.try_recv().is_err());
    let (status, body) = send(&app, Method::POST, "/push/test", Some("s3cret"), None).await;
    assert_eq!(status, StatusCode::OK);
    let notification = raised.try_recv().unwrap();
    assert_eq!(notification.source, "api");
    assert_eq!(body["notification"]["title"], "casita");

    // The list shows what the notification task stored.
    let (_, body) = get(&app, "/notifications").await;
    assert_eq!(body, json!({"notifications": []}));
    app.state
        .history
        .write_notification(&notification)
        .await
        .unwrap();
    let (status, body) = get(&app, "/notifications?limit=5").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["notifications"][0]["body"], notification.body);
    let (status, _) = get(&app, "/notifications?limit=x").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_picture_is_served_to_whoever_knows_its_id() {
    let app = app("pictures").await;
    let id = "0123456789abcdef0123456789abcdef";
    let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
    app.state
        .history
        .write_picture(id, Timestamp(1), &jpeg)
        .await
        .unwrap();

    for path in [format!("/pictures/{id}"), format!("/pictures/{id}.jpg")] {
        let request = Request::builder().uri(&path).body(Body::empty()).unwrap();
        let response = router(app.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()["content-type"], "image/jpeg");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        let body = to_bytes(response.into_body(), 1 << 22).await.unwrap();
        assert_eq!(body.as_ref(), jpeg.as_slice());
    }
    for path in [
        "/pictures/0123456789abcdef0123456789abcdee",
        "/pictures/short",
        "/pictures/0123456789abcdef0123456789abcdeg",
    ] {
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        let response = router(app.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

/// The id is all it takes to fetch a picture, and the list is open to
/// everyone on the network.
#[tokio::test]
async fn picture_ids_are_listed_only_with_the_token() {
    let mut app = app("picture-ids").await;
    let id = "0123456789abcdef0123456789abcdef";
    let mut notification = app.state.notifier.send("camera", "Person erkannt", "Tür");
    notification.picture = Some(id.into());
    let history = &app.state.history;
    history
        .write_picture(id, Timestamp(1), &[0xFF, 0xD8, 0xFF])
        .await
        .unwrap();
    history.write_notification(&notification).await.unwrap();

    let list = async |app: &TestApp, token| {
        let (status, body) = send(app, Method::GET, "/notifications", token, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["notifications"][0]["title"], "Person erkannt");
        body["notifications"][0]["picture"].clone()
    };
    // Without a token configured nobody can prove anything.
    assert_eq!(list(&app, Some("s3cret")).await, Value::Null);
    app.state.api_token = Some("s3cret".into());
    assert_eq!(list(&app, None).await, Value::Null);
    assert_eq!(list(&app, Some("wrong")).await, Value::Null);
    assert_eq!(list(&app, Some("s3cret")).await, id);
}

#[tokio::test]
async fn recordings_are_listed_with_the_token_and_played_in_parts() {
    let mut app = writable("recordings", true).await;
    app.state.cameras = [CameraFeeds {
        id: "Haustür".into(),
        name: "Haustür".into(),
        lenses: Vec::new(),
    }]
    .into();
    let camera = EntityId::new("camera", "Haustür", "person");
    let dir = app.state.recordings.dir().to_owned();
    std::fs::create_dir_all(&dir).unwrap();
    let ids = ["a".repeat(32), "b".repeat(32), "c".repeat(32)];
    for (n, id) in ids.iter().enumerate() {
        let clip = Clip {
            start: Timestamp(1000 * (n as i64 + 1)),
            length: Duration::from_secs(25),
            id: id.clone(),
            lens: 1,
            camera: camera.device().to_owned(),
        };
        // The newest is still being recorded.
        let name = clip.file_name(if n == 2 { "part" } else { "mp4" });
        std::fs::write(dir.join(name), "0123456789").unwrap();
    }
    for id in [Some(&ids[0]), Some(&ids[2]), None] {
        let note = app
            .state
            .notifier
            .send_with("camera", "Person", "x", None, id.cloned());
        app.state.history.write_notification(&note).await.unwrap();
    }

    let list = async |uri, token| send(&app, Method::GET, uri, token, None).await;
    let (status, _) = list("/recordings", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = list("/recordings?limit=1", Some("s3cret")).await;
    assert_eq!((status, &body["total"]), (StatusCode::OK, &json!(2)));
    let shown = json!({
        "id": ids[1], "camera": camera.device(), "name": "Haustür",
        "at": 2000, "seconds": 25, "lenses": [1],
    });
    assert_eq!(body["recordings"], json!([shown]));

    // Messages lead to theirs, once it can be watched.
    let (_, body) = list("/notifications", Some("s3cret")).await;
    let notes = body["notifications"].as_array().unwrap();
    assert_eq!(notes[2]["recording"]["id"], json!(ids[0]));
    assert_eq!(notes[2]["recording"]["lenses"], json!([1]));
    assert!(notes[0].get("recording").is_none() && notes[1].get("recording").is_none());
    let (_, body) = list("/notifications", None).await;
    assert!(!body.to_string().contains("recording"), "{body}");

    let fetch = async |uri: &str, range: Option<&str>| {
        let mut request = Request::builder().uri(uri);
        if let Some(range) = range {
            request = request.header("range", range);
        }
        let request = request.body(Body::empty()).unwrap();
        let response = router(app.state.clone()).oneshot(request).await.unwrap();
        let (head, body) = response.into_parts();
        (head, to_bytes(body, 1 << 20).await.unwrap())
    };
    let (head, body) = fetch(&format!("/recordings/{}/1.mp4", ids[0]), None).await;
    assert_eq!(
        (head.status, &body[..]),
        (StatusCode::OK, &b"0123456789"[..])
    );
    assert_eq!(head.headers["content-type"], "video/mp4");
    assert_eq!(head.headers["accept-ranges"], "bytes");
    let uri = format!("/recordings/{}/1.mp4", ids[0]);
    let (head, body) = fetch(&uri, Some("bytes=2-4")).await;
    assert_eq!(
        (head.status, &body[..]),
        (StatusCode::PARTIAL_CONTENT, &b"234"[..])
    );
    assert_eq!(head.headers["content-range"], "bytes 2-4/10");
    for uri in [
        format!("/recordings/{}/2.mp4", ids[0]),
        format!("/recordings/{}/1", ids[0]),
        // Not finished.
        format!("/recordings/{}/1.mp4", ids[2]),
        "/recordings/..%2F..%2Fcasita.db/1.mp4".into(),
    ] {
        assert_eq!(
            fetch(&uri, None).await.0.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn requests_for_another_host_name_are_refused() {
    let mut app = app("hosts").await;
    app.state.allowed_hosts = ["hub.example".to_owned()].into();
    for (host, expected) in [
        ("192.168.1.5:8080", StatusCode::OK),
        ("pi.local:8080", StatusCode::OK),
        ("hub.example", StatusCode::OK),
        ("evil.example:8080", StatusCode::FORBIDDEN),
    ] {
        for path in ["/", "/entities", "/notifications"] {
            let request = Request::builder()
                .uri(path)
                .header("host", host)
                .body(Body::empty())
                .unwrap();
            let response = router(app.state.clone()).oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "{host}{path}");
        }
    }
}

#[tokio::test]
async fn websocket_refuses_other_websites_and_too_many_clients() {
    use tokio_tungstenite::tungstenite::Error;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let app = app("ws-origin").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, app.state.clone()));
    let connect = async |origin: Option<String>| {
        let mut request = format!("ws://{address}/ws").into_client_request().unwrap();
        if let Some(origin) = origin {
            let headers = request.headers_mut();
            headers.insert("origin", origin.parse().unwrap());
        }
        match tokio_tungstenite::connect_async(request).await {
            Ok((socket, _)) => Ok(socket),
            Err(Error::Http(response)) => Err(response.status().as_u16()),
            Err(other) => panic!("{other}"),
        }
    };

    let foreign = connect(Some("https://evil.example".into())).await;
    assert_eq!(foreign.err(), Some(403));
    let mut clients = vec![connect(Some(format!("http://{address}"))).await.unwrap()];
    while clients.len() < 64 {
        clients.push(connect(None).await.unwrap());
    }
    assert_eq!(connect(None).await.err(), Some(503));
    // A client that leaves makes room for another.
    drop(clients.pop());
    timeout(Duration::from_secs(5), async {
        while connect(None).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the place is free again");

    drop(clients);
    app.trigger.trigger();
    let _ = timeout(Duration::from_secs(5), server).await.unwrap();
}

#[tokio::test]
async fn live_video_needs_the_token_and_begins_at_a_key_frame() {
    let token = "0123456789abcdef";
    let mut app = app("video").await;
    let lens = LensFeeds::default();
    app.state.cameras = [CameraFeeds {
        id: "door".into(),
        name: "Haustür".into(),
        lenses: vec![lens.clone()],
    }]
    .into();
    app.state.api_token = Some(token.into());
    let (_, body) = get(&app, "/cameras").await;
    assert_eq!(
        body,
        json!({ "cameras": [{ "id": "door", "name": "Haustür", "lenses": 1 }] })
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, app.state.clone()));
    let open = async |path: &str| {
        tokio_tungstenite::connect_async(format!("ws://{address}/cameras/{path}")).await
    };
    for unknown in ["door/0/live", "door/2/live", "garden/1/live"] {
        assert!(open(unknown).await.is_err(), "{unknown}");
    }
    let hello = |token: &str| Message::text(json!({ "token": token }).to_string());
    let watched = |feed: &Feed| {
        let feed = feed.clone();
        async move {
            timeout(Duration::from_millis(100), feed.wanted())
                .await
                .is_ok()
        }
    };

    for wrong in [hello("0123456789abcdeX"), Message::text("hello")] {
        let (mut socket, _) = open("door/1/live").await.unwrap();
        socket.send(wrong).await.unwrap();
        match timeout(Duration::from_secs(3), socket.next()).await {
            Ok(Some(Ok(Message::Close(Some(frame))))) => {
                assert_eq!(u16::from(frame.code), 4401);
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(!watched(&lens.large).await);

    let packet = |bytes: &'static [u8], key| Packet {
        bytes: bytes.into(),
        key,
    };
    lens.large.start("hvc1.1.6.L150", b"head"[..].into());
    lens.large.send(packet(b"old", true));
    lens.large.send(packet(b"key", true));
    let (mut socket, _) = open("door/1/live").await.unwrap();
    socket.send(hello(token)).await.unwrap();
    assert!(watched(&lens.large).await && !watched(&lens.small).await);
    lens.large.send(packet(b"next", false));
    let start = next_json(&mut socket).await;
    assert_eq!(start, json!({ "type": "video", "codec": "hvc1.1.6.L150" }));
    for expected in [&b"head"[..], b"key", b"next"] {
        match timeout(Duration::from_secs(3), socket.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => assert_eq!(bytes, expected),
            other => panic!("{other:?}"),
        }
    }
    drop(socket);
    timeout(
        Duration::from_secs(3),
        lens.large.unwanted_for(Duration::from_millis(10)),
    )
    .await
    .expect("a viewer who leaves is noticed");

    let (mut socket, _) = open("door/1/live?size=small").await.unwrap();
    socket.send(hello(token)).await.unwrap();
    assert!(watched(&lens.small).await);
    app.trigger.trigger();
    let _ = timeout(Duration::from_secs(5), server).await.unwrap();
}

/// Everything between quotes in `text` that is a path on the hub.
fn quoted_paths(text: &str) -> Vec<&str> {
    text.split('"')
        .filter(|s| s.starts_with('/') && !s.contains(char::is_whitespace))
        .collect()
}

#[tokio::test]
async fn the_service_worker_keeps_all_the_dashboard_needs_to_open() {
    let app = app("worker").await;
    let text = async |path: &str| {
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        let response = router(app.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let body = to_bytes(response.into_body(), 1 << 22).await.unwrap();
        String::from_utf8_lossy(&body).into_owned()
    };
    let worker = text("/sw.js").await;
    // Filled in by the hub: a browser notices a new version by it.
    let cache = worker.split("\"casita-shell-").nth(1).unwrap();
    let fingerprint = cache.split('"').next().unwrap();
    assert!(
        fingerprint.len() == 16 && fingerprint.bytes().all(|b| b.is_ascii_hexdigit()),
        "{fingerprint}"
    );

    let list = worker.split("const SHELL = [").nth(1).unwrap();
    let kept = quoted_paths(list.split(']').next().unwrap());
    // One missing file and the browser refuses the whole worker.
    for path in &kept {
        text(path).await;
    }
    for source in ["/", "/style.css"] {
        for path in quoted_paths(&text(source).await) {
            // iOS copies its icon when the app is installed.
            if path != "/apple-touch-icon.png" {
                assert!(kept.contains(&path), "{source} needs {path}");
            }
        }
    }

    let manifest: Value = serde_json::from_str(&text("/manifest.webmanifest").await).unwrap();
    for icon in manifest["icons"].as_array().unwrap() {
        text(icon["src"].as_str().unwrap()).await;
    }
}

#[tokio::test]
async fn dashboard_files_are_served_with_a_strict_policy() {
    let app = app("web").await;
    for (path, mime) in [
        ("/", "text/html"),
        ("/app.js", "text/javascript"),
        ("/style.css", "text/css"),
        ("/commissioner.woff2", "font/woff2"),
        ("/sw.js", "text/javascript"),
        ("/manifest.webmanifest", "application/manifest+json"),
        ("/icon.svg", "image/svg+xml"),
        ("/icon-192.png", "image/png"),
        ("/icon-512.png", "image/png"),
        ("/icon-maskable-512.png", "image/png"),
        ("/badge-96.png", "image/png"),
        ("/apple-touch-icon.png", "image/png"),
    ] {
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        let response = router(app.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let header = |name: &str| response.headers()[name].to_str().unwrap().to_owned();
        assert!(header("content-type").starts_with(mime), "{path}");
        assert_eq!(header("x-content-type-options"), "nosniff");
        assert_eq!(header("cache-control"), "no-cache");
        let csp = header("content-security-policy");
        assert!(csp.contains("default-src 'self'") && csp.contains("script-src 'self'"));
        assert!(!csp.contains("unsafe"), "{csp}");
        let etag = header("etag");
        let body = to_bytes(response.into_body(), 1 << 22).await.unwrap();
        assert!(!body.is_empty(), "{path} is empty");

        // A browser that already has the file is not sent it again.
        let again = |tag: &str| {
            let request = Request::builder()
                .uri(path)
                .header("if-none-match", tag)
                .body(Body::empty())
                .unwrap();
            router(app.state.clone()).oneshot(request)
        };
        let response = again(&etag).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED, "{path}");
        assert_eq!(response.headers()["etag"].to_str().unwrap(), etag);
        let nothing = to_bytes(response.into_body(), 1 << 22).await.unwrap();
        assert!(nothing.is_empty(), "{path}");
        let response = again("\"something-else\"").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        if path == "/" {
            let html = String::from_utf8(body.to_vec()).unwrap();
            // Nothing inline and nothing from another origin.
            assert!(
                !html.contains("<script>") && !html.contains("style="),
                "inline code"
            );
            assert!(!html.contains("http://") && !html.contains("https://"));
        }
        if path.ends_with(".png") {
            assert!(body.starts_with(b"\x89PNG"), "{path} is not a PNG");
        }
    }
    let (status, _) = get(&app, "/index.html").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
