//! Live video for the dashboard.
//!
//! `GET /cameras/{id}/{lens}/live` is a WebSocket. A browser cannot send
//! the bearer token as a header there, and in the address it would end up
//! in logs, so the client's first message carries it: `{"token": "..."}`.
//! The hub then sends, over and over:
//!
//! - text `{"type": "video", "codec": "avc1.4d001e"}`: a video begins, or
//!   begins anew; what came before is over;
//! - binary: first the MP4's head, then its pieces.
//!
//! It closes with code 4401 for a wrong token and 4403 when it has none.
//! Where the token is not accepted, it does not open.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::{Extension, Json};
use hub_core::video::{Feed, Watched};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tracing::debug;

use crate::guard::Access;
use crate::{ApiError, AppState, WS_PING_INTERVAL, check_access, open_socket, same_bytes, send};

/// How long a client may take to show its token.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(5);
/// Its message is small; nothing else a client sends matters.
const MAX_INCOMING: usize = 4096;
/// Each may take a megabit per second and more, on the Pi's connection.
const MAX_VIEWERS: usize = 16;

const CLOSE_WRONG_TOKEN: u16 = 4401;
const CLOSE_NO_TOKEN: u16 = 4403;
/// "Try again later."
const CLOSE_TOO_MANY: u16 = 1013;

/// Places for those who watch.
#[derive(Clone)]
pub struct Seats(Arc<Semaphore>);

impl Default for Seats {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(MAX_VIEWERS)))
    }
}

pub async fn list(State(app): State<AppState>) -> Json<Value> {
    let cameras: Vec<Value> = app
        .cameras
        .iter()
        .map(
            |camera| json!({ "id": camera.id, "name": camera.name, "lenses": camera.lenses.len() }),
        )
        .collect();
    Json(json!({ "cameras": cameras }))
}

#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Size {
    #[default]
    Large,
    Small,
}

#[derive(Debug, Deserialize)]
pub struct LiveParams {
    #[serde(default)]
    size: Size,
}

pub async fn live(
    State(app): State<AppState>,
    Path((id, lens)): Path<(String, usize)>,
    Query(params): Query<LiveParams>,
    (Extension(slots), Extension(seats)): (Extension<Arc<Semaphore>>, Extension<Seats>),
    access: Access,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    check_access(access)?;
    let feeds = app
        .cameras
        .iter()
        .find(|camera| camera.id == id)
        .and_then(|camera| camera.lenses.get(lens.checked_sub(1)?))
        .ok_or_else(|| {
            ApiError::Command(StatusCode::NOT_FOUND, "unknown", "no such lens".into())
        })?;
    let feed = match params.size {
        Size::Large => feeds.large.clone(),
        Size::Small => feeds.small.clone(),
    };
    let slot = open_socket(&app, &headers, slots)?;
    let upgrade = upgrade.max_message_size(MAX_INCOMING);
    Ok(upgrade.on_upgrade(move |mut socket| async move {
        if let Err((code, reason)) = show(&mut socket, &app, &feed, &seats).await {
            let frame = CloseFrame {
                code,
                reason: reason.into(),
            };
            let _ = send(&mut socket, Message::Close(Some(frame))).await;
        }
        drop(slot);
        debug!("video client gone");
    }))
}

#[derive(Deserialize)]
struct Hello {
    token: String,
}

async fn check_token(socket: &mut WebSocket, app: &AppState) -> Result<(), (u16, &'static str)> {
    let Some(expected) = &app.api_token else {
        return Err((CLOSE_NO_TOKEN, "the hub has no API token"));
    };
    let first = timeout(TOKEN_TIMEOUT, socket.recv()).await;
    if let Ok(Some(Ok(Message::Text(text)))) = first
        && let Ok(hello) = serde_json::from_str::<Hello>(&text)
        && same_bytes(hello.token.as_bytes(), expected.as_bytes())
    {
        return Ok(());
    }
    Err((CLOSE_WRONG_TOKEN, "a valid token is required"))
}

/// Sends the video until the client leaves. `Err` is what to tell it.
async fn show(
    socket: &mut WebSocket,
    app: &AppState,
    feed: &Feed,
    seats: &Seats,
) -> Result<(), (u16, &'static str)> {
    check_token(socket, app).await?;
    let Ok(_seat) = seats.0.try_acquire() else {
        return Err((CLOSE_TOO_MANY, "too many viewers"));
    };
    // Only now: watching may start a connection to the camera.
    let mut viewer = feed.watch();
    let mut ping = tokio::time::interval(WS_PING_INTERVAL);
    ping.tick().await;
    loop {
        let message = tokio::select! {
            biased;
            () = app.shutdown.requested() => {
                let _ = send(socket, Message::Close(None)).await;
                return Ok(());
            }
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Ok(()),
                Some(Ok(_)) => continue,
            },
            watched = viewer.next() => match watched {
                Watched::Start { codec, init } => {
                    let head = json!({ "type": "video", "codec": &*codec }).to_string();
                    if !send(socket, Message::Text(head.into())).await {
                        return Ok(());
                    }
                    Message::Binary(init)
                }
                Watched::Packet(bytes) => Message::Binary(bytes),
            },
            _ = ping.tick() => Message::Ping(Default::default()),
        };
        if !send(socket, message).await {
            return Ok(());
        }
    }
}
