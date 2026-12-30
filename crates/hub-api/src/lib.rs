//! HTTP + WebSocket API.
//!
//! - `GET /health` — whether everything the hub depends on works
//! - `GET /status` — each part of the hub in detail, and the latest runs
//! - `GET /entities`
//! - `GET /entities/{id}`
//! - `GET /entities/{id}/history?from=<ms>&to=<ms>&limit=<n>`
//! - `GET /commands?limit=<n>` — the audit log, newest first
//! - `GET /automations` — each rule and when it last fired
//! - `GET /rooms` — entities grouped the way the dashboard shows them,
//!   and the groups of covers it moves with one control
//! - `GET /notifications?limit=<n>` — newest first; the ids of pictures
//!   and recordings only with the bearer token
//! - `GET /push/key` — whether Web Push is on, and the key to subscribe with
//! - `GET /cameras` — those with live video, and how many lenses each has
//! - `GET /cameras/{id}/{lens}/live?size=small` — live video over a
//!   WebSocket, see the `video` module; needs the token
//! - `GET /recordings?limit=<n>` — recorded video, newest first; needs the
//!   token
//! - `GET /recordings/{id}/{lens}.mp4` — one of them
//! - `GET /ws` — a snapshot, then every change as it happens
//! - `GET /` and a few static files — the dashboard
//! - `POST /entities/{id}/command` — the one route that reaches a device.
//!   It needs the bearer token and goes through the `CommandRouter`, which
//!   refuses everything while the hub is read-only.
//! - `POST` / `DELETE /push/subscriptions`, `POST /push/test` — need the
//!   bearer token too, but touch no device and work while read-only.
//!
//! The token is accepted only through Tailscale, unless `control_from` says
//! otherwise; see `guard::Access`.

mod guard;
mod recordings;
mod video;
mod web;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::header::{self, AUTHORIZATION};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router, middleware};
use hub_core::automation::AutomationBoard;
use hub_core::command::{Action, Command, CommandError, CommandRouter};
use hub_core::config::ControlFrom;
use hub_core::entity::{Entity, EntityId, Timestamp};
use hub_core::groups::Groups;
use hub_core::notify::{EndpointPolicy, Notifier, PushSubscription};
use hub_core::recordings::Recordings;
use hub_core::rooms::Rooms;
use hub_core::shutdown::Shutdown;
use hub_core::status::StatusBoard;
use hub_core::store::{Event, StateStore};
use hub_core::video::CameraFeeds;
use hub_history::{History, HistoryQuery};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use tracing::{debug, warn};

use guard::Access;

const WS_PING_INTERVAL: Duration = Duration::from_secs(30);
/// A client that cannot take a message for this long is dropped.
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// Far more dashboards than a household has open. Each one costs the hub a
/// task and a buffer, and opening one needs no token.
const MAX_WS_CLIENTS: usize = 64;

/// How many of the hub's latest runs `/status` lists.
const RUNS: u32 = 20;

#[derive(Clone)]
pub struct AppState {
    pub store: StateStore,
    pub history: History,
    pub commands: CommandRouter,
    pub automations: AutomationBoard,
    pub rooms: Arc<Rooms>,
    pub groups: Arc<Groups>,
    pub notifier: Notifier,
    /// Cameras with live video.
    pub cameras: Arc<[CameraFeeds]>,
    pub recordings: Recordings,
    /// Set when Web Push is configured.
    pub push: Option<PushInfo>,
    /// The bearer token that authorizes commands. Without one, no command
    /// is accepted.
    pub api_token: Option<Arc<str>>,
    /// Names the hub goes by besides those that are always accepted.
    pub allowed_hosts: Arc<[String]>,
    /// From where the token is accepted.
    pub control_from: ControlFrom,
    pub status: StatusBoard,
    pub shutdown: Shutdown,
}

#[derive(Clone, Debug)]
pub struct PushInfo {
    /// The VAPID public key browsers subscribe with.
    pub public_key: Arc<str>,
    pub policy: EndpointPolicy,
}

pub fn router(state: AppState) -> Router {
    web::routes(Router::new())
        .route("/health", get(health))
        .route("/status", get(status))
        .route("/entities", get(list_entities))
        .route("/entities/{id}", get(get_entity))
        .route("/entities/{id}/history", get(get_history))
        .route("/entities/{id}/command", post(post_command))
        .route("/commands", get(list_commands))
        .route("/automations", get(list_automations))
        .route("/rooms", get(list_rooms))
        .route("/notifications", get(list_notifications))
        .route("/pictures/{id}", get(get_picture))
        .route("/push/key", get(push_key))
        .route(
            "/push/subscriptions",
            post(push_subscribe).delete(push_unsubscribe),
        )
        .route("/push/test", post(push_test))
        .route("/cameras", get(video::list))
        .route("/cameras/{id}/{lens}/live", get(video::live))
        .route("/recordings", get(recordings::list))
        .route("/recordings/{id}/{file}", get(recordings::video))
        .route("/ws", get(websocket))
        .fallback(|| async { ApiError::NotFound("no such route".into()) })
        .layer(Extension(Arc::new(Semaphore::new(MAX_WS_CLIENTS))))
        .layer(Extension(video::Seats::default()))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard::check_host,
        ))
        .with_state(state)
}

/// Serves until shutdown is requested, then lets open requests finish.
pub async fn serve(listener: TcpListener, state: AppState) -> std::io::Result<()> {
    let shutdown = state.shutdown.clone();
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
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

/// "degraded" is still a 200: the hub answers and does what it can, and a
/// restart would not bring back a broker that is away.
async fn health(State(app): State<AppState>, access: Access) -> Json<Value> {
    let entities = app.store.list();
    let problems = app.status.problems();
    Json(json!({
        "status": if problems.is_empty() { "ok" } else { "degraded" },
        "problems": problems.iter().map(|part| json!({
            "name": part.name,
            "since": part.since,
            "message": part.last_problem.as_ref().map(|problem| &problem.message),
        })).collect::<Vec<_>>(),
        "started": app.status.started(),
        "uptime_secs": app.status.uptime().as_secs(),
        "version": env!("CARGO_PKG_VERSION"),
        "read_only": app.commands.is_read_only(),
        // Whether the token is accepted from where this request came.
        "control": access.control,
        "automations": app.automations.list().len(),
        "entities": entities.len(),
        "available": entities.iter().filter(|e| e.available).count(),
    }))
}

async fn status(State(app): State<AppState>) -> Json<Value> {
    // The rest is worth having above all when the database is in trouble.
    let runs = app.history.runs(RUNS).await.unwrap_or_else(|err| {
        warn!("runs query failed: {err}");
        Vec::new()
    });
    Json(json!({
        "started": app.status.started(),
        "uptime_secs": app.status.uptime().as_secs(),
        "memory_bytes": memory_bytes(),
        "open_files": open_files(),
        "parts": app.status.list(),
        "runs": runs,
    }))
}

/// The memory the hub itself occupies, without `ffmpeg`. Linux only.
fn memory_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib * 1024)
}

/// Open files and connections. Linux only.
fn open_files() -> Option<usize> {
    Some(std::fs::read_dir("/proc/self/fd").ok()?.count())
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

/// What a request with a bearer token is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Command,
    Notifications,
}

/// Refuses whoever is somewhere the token is not accepted from. Whether
/// the token was right is not said.
fn check_access(access: Access) -> Result<(), ApiError> {
    if access.control {
        return Ok(());
    }
    Err(ApiError::Command(
        StatusCode::FORBIDDEN,
        "tailscale_only",
        "the token is accepted only through Tailscale; see control_from in the [api] section"
            .into(),
    ))
}

fn authorize(
    app: &AppState,
    access: Access,
    headers: &HeaderMap,
    purpose: Purpose,
) -> Result<(), ApiError> {
    let Some(expected) = &app.api_token else {
        return Err(match purpose {
            // No token configured. The hub only starts that way when it is
            // read-only, so say that rather than ask for a token that
            // cannot exist.
            Purpose::Command => CommandError::ReadOnly(hub_core::command::ReadOnly).into(),
            Purpose::Notifications => ApiError::Command(
                StatusCode::FORBIDDEN,
                "no_token",
                "the hub has no API token; set CASITA_API_TOKEN to manage notifications".into(),
            ),
        });
    };
    check_access(access)?;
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
    access: Access,
    headers: HeaderMap,
    body: Result<Json<Action>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    authorize(&app, access, &headers, Purpose::Command)?;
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
    let entities = entities.iter().map(|e| e.as_ref());
    Json(json!({
        "rooms": app.rooms.arrange(entities.clone()),
        "groups": app.groups.arrange(entities),
    }))
}

async fn list_notifications(
    State(app): State<AppState>,
    access: Access,
    headers: HeaderMap,
    params: Result<Query<CommandsParams>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let Query(params) = params.map_err(|err| ApiError::BadRequest(err.body_text()))?;
    let notifications = app
        .history
        .notifications(params.limit)
        .await
        .map_err(|err| {
            warn!("notifications query failed: {err}");
            ApiError::Internal
        })?;
    // Whoever has the id of a picture or recording can fetch it, so only
    // the token gets ids.
    let with_ids = authorize(&app, access, &headers, Purpose::Notifications).is_ok();
    let wanted = with_ids && notifications.iter().any(|note| note.recording.is_some());
    let finished = if wanted {
        recordings::all(&app).await
    } else {
        Vec::new()
    };
    let notifications: Vec<Value> = notifications
        .into_iter()
        .map(|mut notification| {
            if !with_ids {
                notification.picture = None;
            }
            // All about it instead of the id, once it can be watched.
            let id = notification.recording.take();
            let recording = finished.iter().find(|r| Some(&r.id) == id.as_ref());
            let mut shown = json!(notification);
            if let Some(recording) = recording {
                shown["recording"] = recordings::describe(&app, recording);
            }
            shown
        })
        .collect();
    Ok(Json(json!({ "notifications": notifications })))
}

/// A picture that came with a notification. Its random id is what guards
/// it: a browser showing a push notification cannot send the API token.
async fn get_picture(State(app): State<AppState>, Path(id): Path<String>) -> Response {
    let id = id.strip_suffix(".jpg").unwrap_or(&id);
    let well_formed = id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
    if !well_formed {
        return StatusCode::NOT_FOUND.into_response();
    }
    match app.history.picture(id).await {
        Ok(Some(jpeg)) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                // The picture behind an id never changes.
                (header::CACHE_CONTROL, "private, max-age=604800, immutable"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            jpeg,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            warn!("picture query failed: {err}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn push_key(State(app): State<AppState>) -> Json<Value> {
    Json(match &app.push {
        Some(push) => json!({ "enabled": true, "public_key": push.public_key }),
        None => json!({ "enabled": false }),
    })
}

/// A subscription the way browsers serialize it.
#[derive(Debug, Deserialize)]
struct BrowserSubscription {
    endpoint: String,
    keys: BrowserKeys,
}

#[derive(Debug, Deserialize)]
struct BrowserKeys {
    p256dh: String,
    auth: String,
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::Command(StatusCode::UNPROCESSABLE_ENTITY, "invalid", message.into())
}

async fn push_subscribe(
    State(app): State<AppState>,
    access: Access,
    headers: HeaderMap,
    body: Result<Json<BrowserSubscription>, JsonRejection>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    authorize(&app, access, &headers, Purpose::Notifications)?;
    let Some(push) = &app.push else {
        return Err(ApiError::Command(
            StatusCode::SERVICE_UNAVAILABLE,
            "push_disabled",
            "Web Push is not set up on this hub".into(),
        ));
    };
    let Json(body) = body.map_err(|err| invalid(err.body_text()))?;
    let subscription = PushSubscription {
        endpoint: body.endpoint,
        p256dh: body.keys.p256dh,
        auth: body.keys.auth,
    };
    subscription.validate(push.policy).map_err(invalid)?;
    let saved = app
        .history
        .save_push_subscription(&subscription)
        .await
        .map_err(|err| {
            warn!("storing push subscription failed: {err}");
            ApiError::Internal
        })?;
    if !saved {
        return Err(ApiError::Command(
            StatusCode::CONFLICT,
            "too_many",
            "too many push subscriptions; remove one first".into(),
        ));
    }
    Ok((StatusCode::CREATED, Json(json!({ "status": "subscribed" }))))
}

#[derive(Debug, Deserialize)]
struct Unsubscribe {
    endpoint: String,
}

async fn push_unsubscribe(
    State(app): State<AppState>,
    access: Access,
    headers: HeaderMap,
    body: Result<Json<Unsubscribe>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    authorize(&app, access, &headers, Purpose::Notifications)?;
    let Json(body) = body.map_err(|err| invalid(err.body_text()))?;
    let removed = app
        .history
        .delete_push_subscription(&body.endpoint)
        .await
        .map_err(|err| {
            warn!("removing push subscription failed: {err}");
            ApiError::Internal
        })?;
    Ok(Json(
        json!({ "status": "unsubscribed", "removed": removed }),
    ))
}

/// Raises a notification, to check that it arrives.
async fn push_test(
    State(app): State<AppState>,
    access: Access,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    authorize(&app, access, &headers, Purpose::Notifications)?;
    let sent = app
        .notifier
        .send("api", "casita", "Testbenachrichtigung von deinem Hub.");
    Ok(Json(json!({ "status": "sent", "notification": sent })))
}

/// Whether a WebSocket may be opened, and a place for it.
fn open_socket(
    app: &AppState,
    headers: &HeaderMap,
    slots: Arc<Semaphore>,
) -> Result<OwnedSemaphorePermit, ApiError> {
    if !guard::same_origin(headers, &app.allowed_hosts) {
        return Err(ApiError::Command(
            StatusCode::FORBIDDEN,
            "foreign_origin",
            "only the hub's own dashboard may connect from a browser".into(),
        ));
    }
    slots.try_acquire_owned().map_err(|_| {
        ApiError::Command(
            StatusCode::SERVICE_UNAVAILABLE,
            "too_many",
            "too many open connections".into(),
        )
    })
}

async fn websocket(
    State(app): State<AppState>,
    Extension(slots): Extension<Arc<Semaphore>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let slot = open_socket(&app, &headers, slots)?;
    Ok(upgrade.on_upgrade(move |socket| async move {
        stream(socket, app).await;
        drop(slot);
        debug!("websocket client gone");
    }))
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
