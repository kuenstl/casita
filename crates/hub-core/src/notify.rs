//! Notifications: short messages for the people living in the house.
//!
//! Anything in the hub can raise one through a [`Notifier`]. They are kept
//! for the dashboard and, if Web Push is set up, sent to the subscribed
//! browsers. Raising one never touches a device, so it works while the hub
//! is read-only.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use url::Url;

use crate::entity::Timestamp;

const MAX_TITLE_CHARS: usize = 80;
/// Keeps the encrypted push message well inside one 4096 byte record.
const MAX_BODY_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    pub at: Timestamp,
    /// Who raised it, e.g. `automation:Humidity warning` or `api`.
    pub source: String,
    pub title: String,
    pub body: String,
    /// Id of the picture that goes with it, served at `/pictures/<id>`.
    /// Given when the notification is stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    /// Id of the video being recorded of it. It can be watched once it is
    /// finished, and until it is deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<String>,
    /// The picture itself (a JPEG) on its way to being stored.
    #[serde(skip)]
    pub picture_data: Option<Arc<[u8]>>,
}

/// Larger pictures are dropped rather than stored: a camera snapshot is a
/// few hundred kilobytes.
pub const MAX_PICTURE_BYTES: usize = 4 * 1024 * 1024;

/// Whether `data` starts like a JPEG file and is of a storable size.
pub fn is_storable_jpeg(data: &[u8]) -> bool {
    data.len() <= MAX_PICTURE_BYTES && data.starts_with(&[0xFF, 0xD8, 0xFF])
}

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max - 1).collect();
    clipped.push('…');
    clipped
}

/// Handle for raising notifications. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Notifier {
    tx: broadcast::Sender<Notification>,
}

impl Default for Notifier {
    fn default() -> Self {
        Self {
            tx: broadcast::channel(64).0,
        }
    }
}

impl Notifier {
    pub fn send(&self, source: &str, title: &str, body: &str) -> Notification {
        self.send_with(source, title, body, None, None)
    }

    /// Like [`Notifier::send`], with a JPEG picture and the id of a
    /// recording. A picture that is not a JPEG or is too large is left out;
    /// the text still goes.
    pub fn send_with(
        &self,
        source: &str,
        title: &str,
        body: &str,
        jpeg: Option<Vec<u8>>,
        recording: Option<String>,
    ) -> Notification {
        let picture_data = jpeg.filter(|jpeg| is_storable_jpeg(jpeg)).map(Arc::from);
        let notification = Notification {
            at: Timestamp::now(),
            source: source.to_owned(),
            title: clip(title, MAX_TITLE_CHARS),
            body: clip(body, MAX_BODY_CHARS),
            picture: None,
            recording,
            picture_data,
        };
        // Nobody listening is fine (tests, shutdown).
        let _ = self.tx.send(notification.clone());
        notification
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Notification> {
        self.tx.subscribe()
    }
}

/// Base64 in the URL-safe alphabet without padding, as Web Push uses it.
pub mod base64url {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

    pub fn encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
            for i in 0..=chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            }
        }
        out
    }

    /// Accepts the standard alphabet and padding too; browsers and tools
    /// are not consistent about it.
    pub fn decode(text: &str) -> Option<Vec<u8>> {
        let text = text.trim_end_matches('=');
        if text.len() % 4 == 1 {
            return None;
        }
        let mut out = Vec::with_capacity(text.len() * 3 / 4);
        let (mut buffer, mut bits) = (0u32, 0u32);
        for c in text.bytes() {
            let value = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'-' | b'+' => 62,
                b'_' | b'/' => 63,
                _ => return None,
            };
            buffer = buffer << 6 | u32::from(value);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buffer >> bits) as u8);
            }
        }
        Some(out)
    }
}

/// Which push endpoints the hub is willing to send requests to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EndpointPolicy {
    /// HTTPS on the push services of the browser vendors only. Without
    /// this, whoever holds the API token could make the hub send requests
    /// to any address on the home network.
    #[default]
    KnownServices,
    /// Anything; for tests against a local fake push service.
    Any,
}

/// Exact hosts and `.suffix` matches of the browser push services
/// (Chrome/Android, Firefox, Safari/iOS, Edge).
const PUSH_HOSTS: &[&str] = &[
    "fcm.googleapis.com",
    "updates.push.services.mozilla.com",
    "web.push.apple.com",
    ".push.apple.com",
    ".notify.windows.com",
];

/// What a browser hands out when it subscribes to push (`PushSubscription`
/// in the Push API), flattened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushSubscription {
    pub endpoint: String,
    /// The browser's P-256 public key, uncompressed, base64url.
    pub p256dh: String,
    /// The 16 byte authentication secret, base64url.
    pub auth: String,
}

impl PushSubscription {
    /// The `scheme://host[:port]` part of the endpoint.
    pub fn origin(&self) -> Option<String> {
        let origin = Url::parse(&self.endpoint).ok()?.origin();
        origin.is_tuple().then(|| origin.ascii_serialization())
    }

    pub fn validate(&self, policy: EndpointPolicy) -> Result<(), String> {
        let endpoint = &self.endpoint;
        if endpoint.len() > 2048
            || endpoint
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("endpoint is not a plain URL".into());
        }
        // Read by the parser that also decides where the request goes:
        // a check of the text alone can be tricked with `?`, `#` or `\`.
        let url = Url::parse(endpoint).map_err(|_| "endpoint is not a URL")?;
        let host = url.host_str().ok_or("endpoint is not a URL")?;
        if policy == EndpointPolicy::KnownServices {
            if url.scheme() != "https" {
                return Err("endpoint must use https".into());
            }
            let known = PUSH_HOSTS
                .iter()
                .any(|known| match known.strip_prefix('.') {
                    Some(_) => host.ends_with(known),
                    None => host == *known,
                });
            // No port, no user info: exactly a known host and nothing else.
            let plain =
                url.port().is_none() && url.username().is_empty() && url.password().is_none();
            if !known || !plain {
                return Err(format!("{host:?} is not a known push service"));
            }
        }
        match base64url::decode(&self.p256dh) {
            Some(key) if key.len() == 65 && key[0] == 4 => {}
            _ => return Err("p256dh is not an uncompressed P-256 public key".into()),
        }
        match base64url::decode(&self.auth) {
            Some(auth) if auth.len() == 16 => Ok(()),
            _ => Err("auth is not a 16 byte secret".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_round_trips() {
        for (bytes, text) in [
            (&b""[..], ""),
            (b"f", "Zg"),
            (b"fo", "Zm8"),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg"),
            (&[0xfb, 0xff, 0xfe][..], "-__-"),
        ] {
            assert_eq!(base64url::encode(bytes), text);
            assert_eq!(base64url::decode(text).as_deref(), Some(bytes));
        }
        assert_eq!(base64url::decode("Zg==").as_deref(), Some(&b"f"[..]));
        assert_eq!(
            base64url::decode("+//+").as_deref(),
            Some(&[0xfb, 0xff, 0xfe][..])
        );
        assert_eq!(base64url::decode("Z"), None);
        assert_eq!(base64url::decode("Zm 9"), None);
    }

    fn subscription(endpoint: &str) -> PushSubscription {
        let mut key = vec![4u8];
        key.extend([7u8; 64]);
        PushSubscription {
            endpoint: endpoint.into(),
            p256dh: base64url::encode(&key),
            auth: base64url::encode(&[1u8; 16]),
        }
    }

    #[test]
    fn only_known_push_services_are_accepted() {
        for good in [
            "https://fcm.googleapis.com/fcm/send/abc",
            "https://updates.push.services.mozilla.com/wpush/v2/abc",
            "https://web.push.apple.com/abc",
            "https://wns2-par02p.notify.windows.com/w/?token=abc",
        ] {
            subscription(good)
                .validate(EndpointPolicy::KnownServices)
                .unwrap();
        }
        for bad in [
            "http://fcm.googleapis.com/fcm/send/abc",
            "https://192.168.1.1/admin",
            "https://fcm.googleapis.com.evil.example/x",
            "https://evil.example/fcm.googleapis.com",
            "https://fcm.googleapis.com@evil.example/x",
            "https://fcm.googleapis.com:8443/x",
            "https://evilnotify.windows.com.example/x",
            "https://fcm.googleapis.com/a b",
            "https://127.0.0.1?.push.apple.com/x",
            "https://127.0.0.1#.push.apple.com/x",
            "https://127.0.0.1\\.push.apple.com/x",
            "https://evil.example?.notify.windows.com",
            "https://user:pw@fcm.googleapis.com/x",
            "fcm.googleapis.com/x",
        ] {
            assert!(
                subscription(bad)
                    .validate(EndpointPolicy::KnownServices)
                    .is_err(),
                "{bad} should be refused"
            );
        }
        subscription("http://127.0.0.1:9000/push")
            .validate(EndpointPolicy::Any)
            .unwrap();
    }

    #[test]
    fn keys_are_checked() {
        let mut sub = subscription("https://fcm.googleapis.com/x");
        sub.auth = base64url::encode(&[1u8; 15]);
        assert!(
            sub.validate(EndpointPolicy::Any)
                .unwrap_err()
                .contains("auth")
        );
        let mut sub = subscription("https://fcm.googleapis.com/x");
        sub.p256dh = base64url::encode(&[4u8; 33]);
        assert!(
            sub.validate(EndpointPolicy::Any)
                .unwrap_err()
                .contains("p256dh")
        );
        assert_eq!(
            subscription("https://fcm.googleapis.com/x")
                .origin()
                .as_deref(),
            Some("https://fcm.googleapis.com")
        );
    }

    #[test]
    fn long_texts_are_clipped() {
        let notifier = Notifier::default();
        let mut rx = notifier.subscribe();
        let sent = notifier.send("test", "  Title ", &"ä".repeat(600));
        assert_eq!(sent.title, "Title");
        assert_eq!(sent.body.chars().count(), 500);
        assert!(sent.body.ends_with('…'));
        assert_eq!(rx.try_recv().unwrap(), sent);
    }
}
