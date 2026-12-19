//! HTTP + WebSocket API.
//!
//! - `GET /health`
//! - `GET /entities`
//! - `GET /entities/{id}`
//! - `GET /entities/{id}/history?from=<ms>&to=<ms>&limit=<n>`
//! - `GET /commands?limit=<n>` — the audit log, newest first
//! - `GET /automations` — each rule and when it last fired
//! - `GET /rooms` — entities grouped the way the dashboard shows them
//! - `GET /ws` — a snapshot, then every change as it happens
//! - `POST /entities/{id}/command` — the one route that changes anything.
//!   It needs the bearer token and goes through the `CommandRouter`, which
//!   refuses everything while the hub is read-only.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hub_core::automation::AutomationBoard;
use hub_core::command::{Action, Command, CommandError, CommandRouter};
use hub_core::entity::{Entity, EntityId, Timestamp};
use hub_core::rooms::Rooms;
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
    pub commands: CommandRouter,
    pub automations: AutomationBoard,
    pub rooms: Arc<Rooms>,
    /// The bearer token that authorizes commands. Without one, no command
    /// is accepted.
    pub api_token: Option<Arc<str>>,
    pub shutdown: Shutdown,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/entities", get(list_entities))
        .route("/entities/{id}", get(get_entity))
        .route("/entities/{id}/history", get(get_history))
        .route("/entities/{id}/command", post(post_command))
        .route("/commands", get(list_commands))
        .route("/automations", get(list_automations))
        .route("/rooms", get(list_rooms))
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
    Unauthorized,
    NotFound(String),
    /// A status and a short code that clients can match on.
    Command(StatusCode, &'static str, String),
    Internal,
}

impl From<CommandError> for ApiError {
    fn from(err: CommandError) -> Self {
        let status = match &err {
            CommandError::UnknownEntity(_) => StatusCode::NOT_FOUND,
            CommandError::Invalid(_) | CommandError::Unsupported { .. } => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            CommandError::Unavailable(_) => StatusCode::CONFLICT,
            CommandError::ReadOnly(_) => StatusCode::FORBIDDEN,
            CommandError::NoAdapter(_) => StatusCode::SERVICE_UNAVAILABLE,
            CommandError::Rejected(_) => StatusCode::BAD_GATEWAY,
            CommandError::Timeout => StatusCode::GATEWAY_TIMEOUT,
        };
        Self::Command(status, err.code(), err.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Command(status, code, message) => {
                let body = json!({ "error": message, "code": code });
                return (status, Json(body)).into_response();
            }
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "a valid bearer token is required".into(),
            ),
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
        "read_only": app.commands.is_read_only(),
        "automations": app.automations.list().len(),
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

/// Compares without stopping at the first difference, so the time taken
/// says nothing about how much of a guessed token was right.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn authorize(app: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let Some(expected) = &app.api_token else {
        // No token configured. The hub only starts that way when it is
        // read-only, so say that rather than ask for a token that cannot exist.
        return Err(CommandError::ReadOnly(hub_core::command::ReadOnly).into());
    };
    let given = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or(ApiError::Unauthorized)?;
    if same_bytes(given.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(ApiError::Unauthorized)
    }
}

async fn post_command(
    State(app): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<Action>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    authorize(&app, &headers)?;
    let entity = parse_id(&id)?;
    let Json(action) =
        body.map_err(|err| ApiError::Command(err.status(), "invalid", err.body_text()))?;
    let command = Command { entity, action };
    app.commands.send("api", command.clone()).await?;
    Ok(Json(json!({ "status": "accepted", "command": command })))
}

#[derive(Debug, Deserialize)]
struct CommandsParams {
    limit: Option<u32>,
}

async fn list_commands(
    State(app): State<AppState>,
    params: Result<Query<CommandsParams>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let Query(params) = params.map_err(|err| ApiError::BadRequest(err.body_text()))?;
    let commands = app.history.commands(params.limit).await.map_err(|err| {
        warn!("audit log query failed: {err}");
        ApiError::Internal
    })?;
    Ok(Json(json!({ "commands": commands })))
}

async fn list_automations(State(app): State<AppState>) -> Json<Value> {
    Json(json!({
        "dry_run": app.commands.is_read_only(),
        "automations": app.automations.list(),
    }))
}

async fn list_rooms(State(app): State<AppState>) -> Json<Value> {
    let entities = app.store.list();
    let rooms = app.rooms.arrange(entities.iter().map(|e| e.as_ref()));
    Json(json!({ "rooms": rooms }))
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
