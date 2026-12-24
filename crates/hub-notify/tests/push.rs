//! The sender against a fake push service that checks and decrypts what
//! the hub sends, the way a push service and a browser would.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use hub_core::notify::{EndpointPolicy, Notifier, PushSubscription, base64url};
use hub_core::shutdown::{self, ShutdownTrigger};
use hub_core::status::{PartState, StatusBoard};
use hub_history::History;
use hub_notify::crypto::{decrypt, public_bytes, random, random_secret};
use hub_notify::{Push, VapidKey};
use p256::SecretKey;
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const CONTACT: &str = "mailto:me@example.com";

#[derive(Debug, Clone)]
struct Received {
    headers: HeaderMap,
    body: Vec<u8>,
}

/// Per device name: the statuses still to answer with (then 201) and the
/// requests seen.
#[derive(Default)]
struct Service {
    answers: Mutex<HashMap<String, Vec<StatusCode>>>,
    received: Mutex<HashMap<String, Vec<Received>>>,
}

async fn receive(
    State(service): State<Arc<Service>>,
    Path(device): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    service
        .received
        .lock()
        .unwrap()
        .entry(device.clone())
        .or_default()
        .push(Received {
            headers,
            body: body.to_vec(),
        });
    let mut answers = service.answers.lock().unwrap();
    match answers.get_mut(&device) {
        Some(queue) if !queue.is_empty() => queue.remove(0),
        _ => StatusCode::CREATED,
    }
}

/// A browser's side of a subscription.
struct Browser {
    secret: SecretKey,
    auth: [u8; 16],
    subscription: PushSubscription,
}

struct Setup {
    service: Arc<Service>,
    address: SocketAddr,
    history: History,
    notifier: Notifier,
    vapid_public: String,
    task: JoinHandle<()>,
    trigger: ShutdownTrigger,
    board: StatusBoard,
    db: PathBuf,
}

impl Drop for Setup {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.db.display()));
        }
    }
}

impl Setup {
    async fn new(name: &str, with_push: bool, policy: EndpointPolicy) -> Self {
        let service = Arc::new(Service::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/push/{device}", post(receive))
            .with_state(Arc::clone(&service));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let db = std::env::temp_dir().join(format!("casita-push-{}-{name}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let history = History::open(&db).await.unwrap();
        let notifier = Notifier::default();
        let vapid = VapidKey::from_base64url(&VapidKey::generate().unwrap()).unwrap();
        let vapid_public = vapid.public_key().to_owned();
        let push = with_push.then(|| {
            Push::new(vapid, CONTACT)
                .unwrap()
                .with_test_settings(policy, &[Duration::from_millis(20); 2])
        });
        let board = StatusBoard::default();
        let (trigger, shutdown) = shutdown::channel();
        let task = hub_notify::spawn(
            history.clone(),
            notifier.subscribe(),
            push,
            board.minor("notifications"),
            shutdown,
        );
        Self {
            service,
            address,
            history,
            notifier,
            vapid_public,
            task,
            trigger,
            board,
            db,
        }
    }

    async fn subscribe(&self, device: &str) -> Browser {
        let secret = random_secret().unwrap();
        let auth: [u8; 16] = random().unwrap();
        let subscription = PushSubscription {
            endpoint: format!("http://{}/push/{device}", self.address),
            p256dh: base64url::encode(&public_bytes(&secret.public_key())),
            auth: base64url::encode(&auth),
        };
        assert!(
            self.history
                .save_push_subscription(&subscription)
                .await
                .unwrap()
        );
        Browser {
            secret,
            auth,
            subscription,
        }
    }

    fn answer(&self, device: &str, statuses: &[StatusCode]) {
        self.service
            .answers
            .lock()
            .unwrap()
            .insert(device.to_owned(), statuses.to_vec());
    }

    fn received(&self, device: &str) -> Vec<Received> {
        self.service
            .received
            .lock()
            .unwrap()
            .get(device)
            .cloned()
            .unwrap_or_default()
    }

    /// Waits until `device` got `count` requests.
    async fn wait_for(&self, device: &str, count: usize) -> Vec<Received> {
        for _ in 0..200 {
            let received = self.received(device);
            if received.len() >= count {
                return received;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{device} did not get {count} requests");
    }

    async fn endpoints(&self) -> Vec<String> {
        let subscriptions = self.history.push_subscriptions().await.unwrap();
        subscriptions.into_iter().map(|s| s.endpoint).collect()
    }
}

fn header<'a>(request: &'a Received, name: &str) -> &'a str {
    request.headers.get(name).unwrap().to_str().unwrap()
}

#[tokio::test]
async fn a_notification_reaches_the_browser_encrypted_and_signed() {
    let setup = Setup::new("deliver", true, EndpointPolicy::Any).await;
    let browser = setup.subscribe("phone").await;
    let sent = setup.notifier.send("test", "casita", "Humidity is 81 %");

    let requests = setup.wait_for("phone", 1).await;
    let request = &requests[0];
    assert_eq!(header(request, "content-encoding"), "aes128gcm");
    assert_eq!(header(request, "ttl"), "86400");
    assert_eq!(header(request, "urgency"), "normal");

    // What the push service checks: a token signed by the key the browser
    // subscribed with, for this service, not expired.
    let authorization = header(request, "authorization");
    let (token, key) = authorization
        .strip_prefix("vapid t=")
        .unwrap()
        .split_once(", k=")
        .unwrap();
    assert_eq!(key, setup.vapid_public);
    let (signed, signature) = token.rsplit_once('.').unwrap();
    VerifyingKey::from_sec1_bytes(&base64url::decode(key).unwrap())
        .unwrap()
        .verify(
            signed.as_bytes(),
            &Signature::from_slice(&base64url::decode(signature).unwrap()).unwrap(),
        )
        .unwrap();
    let claims: Value =
        serde_json::from_slice(&base64url::decode(signed.split_once('.').unwrap().1).unwrap())
            .unwrap();
    assert_eq!(claims["aud"], format!("http://{}", setup.address));
    assert_eq!(claims["sub"], CONTACT);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let exp = claims["exp"].as_u64().unwrap();
    assert!(exp > now && exp <= now + 24 * 3600, "{exp}");

    // What the browser does: decrypt with its own keys.
    let plaintext = decrypt(&request.body, &browser.secret, &browser.auth).unwrap();
    let payload: Value = serde_json::from_slice(&plaintext).unwrap();
    assert_eq!(
        payload,
        json!({"title": "casita", "body": "Humidity is 81 %", "at": sent.at})
    );
    // The text is nowhere in what travelled.
    assert!(!String::from_utf8_lossy(&request.body).contains("Humidity"));

    assert_eq!(setup.history.notifications(None).await.unwrap(), [sent]);
    assert_eq!(setup.endpoints().await, [browser.subscription.endpoint]);
}

#[tokio::test]
async fn a_picture_is_stored_and_the_browser_is_told_where_it_is() {
    let setup = Setup::new("picture", true, EndpointPolicy::Any).await;
    let browser = setup.subscribe("phone").await;
    let jpeg = [&[0xFF, 0xD8, 0xFF, 0xE0][..], b"not really a picture"].concat();
    setup.notifier.send_with(
        "camera",
        "Person erkannt",
        "Einfahrt",
        Some(jpeg.clone()),
        None,
    );

    let requests = setup.wait_for("phone", 1).await;
    let plaintext = decrypt(&requests[0].body, &browser.secret, &browser.auth).unwrap();
    let payload: Value = serde_json::from_slice(&plaintext).unwrap();
    let image = payload["image"].as_str().unwrap();
    let id = image.strip_prefix("/pictures/").unwrap();
    assert_eq!(id.len(), 32, "{image}");
    assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));

    let stored = setup.history.notifications(None).await.unwrap();
    assert_eq!(stored[0].picture.as_deref(), Some(id));
    assert_eq!(setup.history.picture(id).await.unwrap(), Some(jpeg));

    // Something that is no JPEG travels as text only.
    setup.notifier.send_with(
        "camera",
        "Person erkannt",
        "Einfahrt",
        Some(b"<html>".to_vec()),
        None,
    );
    let requests = setup.wait_for("phone", 2).await;
    let plaintext = decrypt(&requests[1].body, &browser.secret, &browser.auth).unwrap();
    let payload: Value = serde_json::from_slice(&plaintext).unwrap();
    assert!(payload.get("image").is_none());
}

#[tokio::test]
async fn a_gone_subscription_is_removed_and_the_others_still_served() {
    let setup = Setup::new("gone", true, EndpointPolicy::Any).await;
    let old = setup.subscribe("old").await;
    let refused = setup.subscribe("refused").await;
    let phone = setup.subscribe("phone").await;
    setup.answer("old", &[StatusCode::GONE]);
    setup.answer("refused", &[StatusCode::FORBIDDEN]);

    setup.notifier.send("test", "casita", "one");
    setup.wait_for("old", 1).await;
    setup.wait_for("phone", 1).await;
    setup.wait_for("refused", 1).await;
    for _ in 0..200 {
        if setup.endpoints().await.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let left = setup.endpoints().await;
    assert!(!left.contains(&old.subscription.endpoint), "{left:?}");
    // A refusal is not retried and does not cost the subscription.
    assert!(left.contains(&refused.subscription.endpoint));
    assert!(left.contains(&phone.subscription.endpoint));

    setup.notifier.send("test", "casita", "two");
    setup.wait_for("phone", 2).await;
    assert_eq!(setup.received("old").len(), 1);
    assert_eq!(setup.received("refused").len(), 2);
}

#[tokio::test]
async fn temporary_failures_are_retried_a_few_times() {
    let setup = Setup::new("retry", true, EndpointPolicy::Any).await;
    let phone = setup.subscribe("phone").await;
    setup.subscribe("down").await;
    setup.answer(
        "phone",
        &[
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::TOO_MANY_REQUESTS,
        ],
    );
    setup.answer("down", &[StatusCode::INTERNAL_SERVER_ERROR; 10]);

    setup.notifier.send("test", "casita", "hello");
    let requests = setup.wait_for("phone", 3).await;
    // Each attempt is encrypted afresh.
    assert_ne!(requests[0].body, requests[2].body);
    let plaintext = decrypt(&requests[2].body, &phone.secret, &phone.auth).unwrap();
    assert!(String::from_utf8(plaintext).unwrap().contains("hello"));

    // One first try and two retries (the test settings), then it gives up
    // and keeps the subscription.
    setup.wait_for("down", 3).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(setup.received("down").len(), 3);
    assert_eq!(setup.received("phone").len(), 3);
    assert_eq!(setup.endpoints().await.len(), 2);
    let part = setup.board.list().remove(0);
    assert_eq!(part.state, PartState::Down);
    // The service's name, never the endpoint: that one is a secret.
    let message = part.last_problem.unwrap().message;
    assert!(message.contains("500") && !message.contains("/push/"));
}

#[tokio::test]
async fn unknown_endpoints_get_no_request() {
    let setup = Setup::new("policy", true, EndpointPolicy::KnownServices).await;
    setup.subscribe("lan").await;
    setup.notifier.send("test", "casita", "hello");
    for _ in 0..50 {
        if !setup.history.notifications(None).await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(setup.received("lan").is_empty());
}

#[tokio::test]
async fn without_push_notifications_are_only_stored() {
    let setup = Setup::new("stored", false, EndpointPolicy::Any).await;
    setup.subscribe("phone").await;
    setup.notifier.send("test", "casita", "first");
    for _ in 0..200 {
        if !setup.history.notifications(None).await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(setup.received("phone").is_empty());

    // What is queued at shutdown is still stored.
    setup.notifier.send("test", "casita", "second");
    setup.trigger.trigger();
    let history = setup.history.clone();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !setup.task.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let bodies: Vec<String> = history
        .notifications(None)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.body)
        .collect();
    assert_eq!(bodies, ["second", "first"]);
}
