//! The dashboard: a handful of static files compiled into the binary, so
//! the hub stays one file and works with the internet down.

use std::sync::LazyLock;

use axum::Router;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, IF_NONE_MATCH, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

/// Only our own files: no inline script, no other origin, no framing.
/// `blob:` is how a page hands live video to its player.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
    img-src 'self' data:; media-src 'self' blob:; connect-src 'self'; manifest-src 'self'; worker-src 'self'; \
    base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

struct Asset {
    path: &'static str,
    mime: &'static str,
    body: &'static [u8],
}

macro_rules! asset {
    ($path:literal, $file:literal, $mime:literal) => {
        Asset {
            path: $path,
            mime: $mime,
            body: include_bytes!(concat!("../web/", $file)),
        }
    };
}

const ASSETS: &[Asset] = &[
    asset!("/", "index.html", "text/html; charset=utf-8"),
    asset!("/app.js", "app.js", "text/javascript; charset=utf-8"),
    asset!("/style.css", "style.css", "text/css; charset=utf-8"),
    asset!("/commissioner.woff2", "commissioner.woff2", "font/woff2"),
    asset!("/sw.js", "sw.js", "text/javascript; charset=utf-8"),
    asset!(
        "/manifest.webmanifest",
        "manifest.webmanifest",
        "application/manifest+json"
    ),
    asset!("/icon.svg", "icon.svg", "image/svg+xml"),
    asset!("/icon-192.png", "icon-192.png", "image/png"),
    asset!("/icon-512.png", "icon-512.png", "image/png"),
    asset!(
        "/icon-maskable-512.png",
        "icon-maskable-512.png",
        "image/png"
    ),
    asset!("/badge-96.png", "badge-96.png", "image/png"),
    asset!("/apple-touch-icon.png", "apple-touch-icon.png", "image/png"),
];

/// The service worker with a fingerprint of all files in it. Browsers look
/// for a new version of the dashboard by comparing this one file, so it has
/// to change whenever any other does.
static WORKER: LazyLock<String> = LazyLock::new(|| {
    let all = ASSETS.iter().flat_map(|asset| asset.body);
    include_str!("../web/sw.js").replace("{{FINGERPRINT}}", &format!("{:016x}", fingerprint(all)))
});

impl Asset {
    fn body(&self) -> &'static [u8] {
        if self.path == "/sw.js" {
            WORKER.as_bytes()
        } else {
            self.body
        }
    }
}

/// FNV-1a.
fn fingerprint<'a>(bytes: impl IntoIterator<Item = &'a u8>) -> u64 {
    bytes.into_iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// A fingerprint of a file's content, so a browser that already has it is
/// told so instead of being sent it again.
fn etag(body: &[u8]) -> HeaderValue {
    let hash = fingerprint(body);
    HeaderValue::from_str(&format!("\"{hash:016x}\"")).expect("hex is a valid header value")
}

fn respond(asset: &'static Asset, request: &HeaderMap) -> Response {
    let body = asset.body();
    let etag = etag(body);
    let unchanged = request
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|tag| tag.trim().trim_start_matches("W/") == etag)
        });
    let mut response = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        body.into_response()
    };
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(asset.mime));
    headers.insert(ETAG, etag);
    // Always ask the hub: a stale dashboard after an update is worse
    // than a request, and an unchanged file costs only the question.
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

pub fn routes<S: Clone + Send + Sync + 'static>(mut router: Router<S>) -> Router<S> {
    for asset in ASSETS {
        router = router.route(
            asset.path,
            get(move |headers: HeaderMap| async move { respond(asset, &headers) }),
        );
    }
    router
}
