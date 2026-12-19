//! HTTP + WebSocket API. Read-only: there is no route that changes anything.
//!
//! - `GET /health`
//! - `GET /entities`
//! - `GET /entities/{id}`
//! - `GET /entities/{id}/history?from=<ms>&to=<ms>&limit=<n>`
//! - `GET /ws` — a snapshot, then every change as it happens

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use hub_core::entity::{Entity, EntityId, Timestamp};
use hub_core::shutdown::Shutdown;
use hub_core::store::{Event, StateStore};
use hub_history::{History, HistoryQuery};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::timeout;
use tracing::{debug, warn};

const WS_PING_INTERVAL: Duration = Duration::from_secs(30);
/// A client that cannot take a message for this long is dropped.
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct AppState {
    pub store: StateStore,
    pub history: History,
    pub read_only: bool,
    pub shutdown: Shutdown,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/entities", get(list_entities))
        .route("/entities/{id}", get(get_entity))
        .route("/entities/{id}/history", get(get_history))
        .route("/ws", get(websocket))
        .fallback(|| async { ApiError::NotFound("no such route".into()) })
        .with_state(state)
}

/// Serves until shutdown is requested, then lets open requests finish.
pub async fn serve(listener: TcpListener, state: AppState) -> std::io::Result<()> {
    let shutdown = state.shutdown.clone();
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async move { shutdown.requested().await })
        .await
}

#[derive(Debug)]
enum ApiError {
    BadRequest(String),
    NotFound(String),
    Internal,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
            Self::NotFound(message) => (StatusCode::NOT_FOUND, message),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal error".into()),
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}

fn parse_id(raw: &str) -> Result<EntityId, ApiError> {
    EntityId::parse(raw).map_err(|err| ApiError::BadRequest(err.to_string()))
}

async fn health(State(app): State<AppState>) -> Json<Value> {
    let entities = app.store.list();
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "read_only": app.read_only,
        "entities": entities.len(),
        "available": entities.iter().filter(|e| e.available).count(),
    }))
}

async fn list_entities(State(app): State<AppState>) -> Json<Vec<Arc<Entity>>> {
    Json(app.store.list())
}

async fn get_entity(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Arc<Entity>>, ApiError> {
    let id = parse_id(&id)?;
    app.store
        .get(&id)
        .map(Json)
        .ok_or_else(|| ApiError::NotFound(format!("unknown entity {id}")))
}

#[derive(Debug, Deserialize)]
struct HistoryParams {
    from: Option<i64>,
    to: Option<i64>,
    limit: Option<u32>,
}

async fn get_history(
    State(app): State<AppState>,
    Path(id): Path<String>,
    params: Result<Query<HistoryParams>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    let Query(params) = params.map_err(|err| ApiError::BadRequest(err.body_text()))?;
    if let (Some(from), Some(to)) = (params.from, params.to)
        && from > to
    {
        return Err(ApiError::BadRequest("from must not be after to".into()));
    }
    let query = HistoryQuery {
        from: params.from.map(Timestamp),
        to: params.to.map(Timestamp),
        limit: params.limit,
    };
    let points = app.history.query(&id, query).await.map_err(|err| {
        warn!("history query failed: {err}");
        ApiError::Internal
    })?;
    // A removed entity may still have history; only a completely unknown
    // id is a 404.
    if points.is_empty() && app.store.get(&id).is_none() {
        return Err(ApiError::NotFound(format!("unknown entity {id}")));
    }
    Ok(Json(json!({ "entity_id": id, "points": points })))
}

async fn websocket(State(app): State<AppState>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| async move {
        stream(socket, app).await;
        debug!("websocket client gone");
    })
}

fn snapshot_message(entities: &[Arc<Entity>]) -> String {
    json!({ "type": "snapshot", "entities": entities }).to_string()
}

fn event_message(event: &Event) -> String {
    match event {
        Event::Changed { change, entity } => {
            json!({ "type": "changed", "change": change, "entity": entity })
        }
        Event::Removed { id } => json!({ "type": "removed", "id": id }),
    }
    .to_string()
}

async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        timeout(WS_SEND_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}

/// Feeds one client: the current state first, then changes in order. A
/// client too slow to keep up gets a fresh snapshot instead of a gap.
async fn stream(mut socket: WebSocket, app: AppState) {
    let (snapshot, mut events) = app.store.snapshot_and_subscribe();
    if !send(
        &mut socket,
        Message::Text(snapshot_message(&snapshot).into()),
    )
    .await
    {
        return;
    }
    let mut ping = tokio::time::interval(WS_PING_INTERVAL);
    ping.tick().await;
    loop {
        let outgoing = tokio::select! {
            biased;
            _ = app.shutdown.requested() => {
                let _ = send(&mut socket, Message::Close(None)).await;
                return;
            }
            event = events.recv() => match event {
                Ok(event) => Message::Text(event_message(&event).into()),
                Err(RecvError::Lagged(missed)) => {
                    debug!(missed, "websocket client lagged, resending snapshot");
                    let (snapshot, fresh) = app.store.snapshot_and_subscribe();
                    events = fresh;
                    Message::Text(snapshot_message(&snapshot).into())
                }
                Err(RecvError::Closed) => return,
            },
            incoming = socket.recv() => match incoming {
                // Nothing a client sends is acted upon.
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => continue,
            },
            _ = ping.tick() => Message::Ping(Default::default()),
        };
        if !send(&mut socket, outgoing).await {
            return;
        }
    }
}
