//! Recorded video.
//!
//! `GET /recordings` needs the bearer token. The video itself is at
//! `/recordings/{id}/{lens}.mp4` for whoever knows the id, as with
//! pictures: a browser's player cannot send the token.

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hub_core::entity::EntityId;
use hub_core::recordings::{Recording, is_id};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_http::services::ServeFile;
use tracing::warn;

use crate::guard::Access;
use crate::{ApiError, AppState, Purpose, authorize};

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 1000;

#[derive(Debug, Deserialize)]
pub struct Params {
    limit: Option<usize>,
}

/// What is finished, newest first.
pub async fn all(app: &AppState) -> Vec<Recording> {
    let recordings = app.recordings.clone();
    match tokio::task::spawn_blocking(move || recordings.list()).await {
        Ok(Ok(all)) => all,
        Ok(Err(err)) => {
            warn!("cannot list the recordings: {err}");
            Vec::new()
        }
        Err(_) => Vec::new(),
    }
}

/// With the camera's name as shown.
pub fn describe(app: &AppState, recording: &Recording) -> Value {
    let named = app
        .cameras
        .iter()
        .find(|camera| EntityId::new("camera", &camera.id, "person").device() == recording.camera);
    let mut described = json!(recording);
    described["name"] = json!(named.map_or(&recording.camera, |camera| &camera.name));
    described
}

pub async fn list(
    State(app): State<AppState>,
    access: Access,
    headers: HeaderMap,
    params: Result<Query<Params>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    authorize(&app, access, &headers, Purpose::Notifications)?;
    let Query(params) = params.map_err(|err| ApiError::BadRequest(err.body_text()))?;
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let all = all(&app).await;
    let recordings: Vec<Value> = all
        .iter()
        .take(limit)
        .map(|recording| describe(&app, recording))
        .collect();
    Ok(Json(
        json!({ "recordings": recordings, "total": all.len() }),
    ))
}

/// One lens's video, or the part of it that the player asks for.
pub async fn video(
    State(app): State<AppState>,
    Path((id, file)): Path<(String, String)>,
    request: Request<Body>,
) -> Response {
    let lens = file.strip_suffix(".mp4").and_then(|lens| lens.parse().ok());
    let (Some(lens), true) = (lens, is_id(&id)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let recordings = app.recordings.clone();
    let found = tokio::task::spawn_blocking(move || recordings.find(&id, lens)).await;
    let path = match found {
        Ok(Ok(Some(path))) => path,
        Ok(Ok(None)) => return StatusCode::NOT_FOUND.into_response(),
        Ok(Err(err)) => {
            warn!("cannot look for a recording: {err}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    match ServeFile::new(path).try_call(request).await {
        Ok(response) => {
            let mut response = response.map(Body::new);
            let headers = response.headers_mut();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
            // The video behind an address never changes.
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=604800, immutable"),
            );
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            response
        }
        Err(err) => {
            warn!("cannot read a recording: {err}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
