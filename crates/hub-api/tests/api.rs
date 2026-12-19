//! HTTP routes via the router, WebSocket stream via a real socket.

use std::path::PathBuf;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use futures_util::StreamExt;
use hub_api::{AppState, router, serve};
use hub_core::entity::{
    DeviceInfo, EntityId, EntityInfo, EntityKind, EntityState, SensorValue, Timestamp,
};
use hub_core::shutdown::{self, ShutdownTrigger};
use hub_core::store::StateStore;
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
            store,
            history,
            read_only: true,
            shutdown,
        },
        trigger,
        db,
    }
}

async fn request(app: &TestApp, method: Method, uri: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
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
