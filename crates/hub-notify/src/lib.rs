//! Keeps notifications and delivers them by Web Push.
//!
//! Every notification raised through the hub's `Notifier` is written to
//! the database. If a VAPID key is configured it is also encrypted for
//! each subscribed browser and handed to that browser's push service.
//! This is the one part of the hub that needs the internet.

pub mod crypto;
pub mod vapid;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hub_core::notify::{EndpointPolicy, Notification, PushSubscription, base64url};
use hub_core::shutdown::Shutdown;
use hub_core::status::Reporter;
use hub_history::History;
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE};
use serde_json::json;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, error, info, warn};

pub use vapid::VapidKey;

/// How long a push service keeps a message for a browser that is offline.
const TTL_SECS: u32 = 24 * 3600;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Waits before the second, third and fourth attempt.
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(120),
];

#[derive(Debug, thiserror::Error)]
pub enum PushError {
    #[error("cannot set up the HTTPS client: {0}")]
    Client(#[from] reqwest::Error),
}

/// Everything needed to send Web Push messages.
#[derive(Debug, Clone)]
pub struct Push {
    vapid: VapidKey,
    contact: Arc<str>,
    policy: EndpointPolicy,
    client: reqwest::Client,
    retry_delays: Arc<[Duration]>,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Delivered,
    /// The push service says the subscription no longer exists.
    Gone,
    /// Worth another try: network trouble, 429, 5xx.
    Retry(String),
    Failed(String),
}

impl Push {
    pub fn new(vapid: VapidKey, contact: &str) -> Result<Self, PushError> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            // A push service has no reason to send us elsewhere.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            vapid,
            contact: contact.into(),
            policy: EndpointPolicy::KnownServices,
            client,
            retry_delays: RETRY_DELAYS.into(),
        })
    }

    /// For tests: other endpoints and shorter waits.
    pub fn with_test_settings(mut self, policy: EndpointPolicy, retry_delays: &[Duration]) -> Self {
        self.policy = policy;
        self.retry_delays = retry_delays.into();
        self
    }

    pub fn public_key(&self) -> &str {
        self.vapid.public_key()
    }

    pub fn policy(&self) -> EndpointPolicy {
        self.policy
    }

    async fn attempt(&self, subscription: &PushSubscription, payload: &[u8]) -> Outcome {
        // Checked when it was stored, and again here: the database is not
        // a reason to trust an address.
        if let Err(err) = subscription.validate(self.policy) {
            return Outcome::Failed(err);
        }
        let (Some(origin), Some(key), Some(auth)) = (
            subscription.origin(),
            base64url::decode(&subscription.p256dh),
            base64url::decode(&subscription.auth),
        ) else {
            return Outcome::Failed("unusable subscription".into());
        };
        // Fresh key and salt on every attempt.
        let body = match crypto::encrypt(payload, &key, &auth) {
            Ok(body) => body,
            Err(err) => return Outcome::Failed(err.to_string()),
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let request = self
            .client
            .post(&subscription.endpoint)
            .header(
                AUTHORIZATION,
                self.vapid.authorization(&origin, &self.contact, now),
            )
            .header(CONTENT_ENCODING, "aes128gcm")
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("TTL", TTL_SECS)
            .header("Urgency", "normal")
            .body(body);
        match request.send().await {
            Ok(response) => match response.status() {
                status if status.is_success() => Outcome::Delivered,
                StatusCode::NOT_FOUND | StatusCode::GONE => Outcome::Gone,
                status if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() => {
                    Outcome::Retry(format!("push service answered {status}"))
                }
                status => Outcome::Failed(format!("push service answered {status}")),
            },
            // Without the URL: the endpoint is a capability, keep it out
            // of the log.
            Err(err) => Outcome::Retry(err.without_url().to_string()),
        }
    }

    /// Sends to one subscription, retrying what may be temporary.
    async fn send(&self, subscription: &PushSubscription, payload: &[u8]) -> Outcome {
        let mut delays = self.retry_delays.iter();
        loop {
            match self.attempt(subscription, payload).await {
                Outcome::Retry(reason) => match delays.next() {
                    Some(delay) => {
                        debug!(wait = ?delay, "push failed, will retry: {reason}");
                        tokio::time::sleep(*delay).await;
                    }
                    None => return Outcome::Failed(reason),
                },
                outcome => return outcome,
            }
        }
    }

    /// Sends one notification to every subscribed browser.
    async fn deliver(&self, history: &History, notification: &Notification, status: &Reporter) {
        let subscriptions = match history.push_subscriptions().await {
            Ok(subscriptions) => subscriptions,
            Err(err) => {
                error!("push: cannot read subscriptions: {err}");
                status.down(err.to_string());
                return;
            }
        };
        let mut payload = json!({
            "title": notification.title,
            "body": notification.body,
            "at": notification.at,
        });
        if let Some(id) = &notification.picture {
            // Where the browser can fetch the picture.
            payload["image"] = json!(format!("/pictures/{id}"));
        }
        let payload: Arc<[u8]> = payload.to_string().into_bytes().into();
        let mut sends = JoinSet::new();
        for subscription in subscriptions {
            let (push, payload) = (self.clone(), Arc::clone(&payload));
            sends.spawn(async move {
                let outcome = push.send(&subscription, &payload).await;
                (subscription, outcome)
            });
        }
        let (mut delivered, mut failed) = (0u32, 0u32);
        let mut problem = None;
        while let Some(Ok((subscription, outcome))) = sends.join_next().await {
            let service = subscription.origin().unwrap_or_else(|| "?".into());
            match outcome {
                Outcome::Delivered => delivered += 1,
                Outcome::Gone => {
                    info!(%service, "push: subscription is gone, removing it");
                    if let Err(err) = history
                        .delete_push_subscription(&subscription.endpoint)
                        .await
                    {
                        error!("push: cannot remove subscription: {err}");
                    }
                }
                Outcome::Failed(reason) | Outcome::Retry(reason) => {
                    failed += 1;
                    warn!(%service, "push: not delivered: {reason}");
                    problem = Some(format!("{service}: {reason}"));
                }
            }
        }
        match problem {
            Some(problem) => status.down(problem),
            None if delivered > 0 => status.up(),
            None => {}
        }
        debug!(delivered, failed, title = %notification.title, "push: done");
    }
}

/// Starts the task that stores every notification and, with `push`, sends
/// it to the subscribed browsers. On shutdown it stores what is still
/// queued; sends in flight are dropped. `status` tells whether the last
/// notification was sent to every browser.
pub fn spawn(
    history: History,
    mut notifications: broadcast::Receiver<Notification>,
    push: Option<Push>,
    status: Reporter,
    shutdown: Shutdown,
) -> JoinHandle<()> {
    /// Stores the notification and its picture; returns it as stored,
    /// with the picture's id in place of the picture.
    async fn store(history: &History, mut notification: Notification) -> Notification {
        info!(source = %notification.source, title = %notification.title, "notification: {}", notification.body);
        if let Some(jpeg) = notification.picture_data.take() {
            // The id is the only thing that guards the picture's address.
            let mut random = [0u8; 16];
            match getrandom::fill(&mut random) {
                Ok(()) => {
                    let id: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
                    match history.write_picture(&id, notification.at, &jpeg).await {
                        Ok(()) => notification.picture = Some(id),
                        Err(err) => error!("picture not stored: {err}"),
                    }
                }
                Err(err) => error!("picture not stored: no random numbers ({err})"),
            }
        }
        if let Err(err) = history.write_notification(&notification).await {
            error!("notification not stored: {err}");
        }
        notification
    }
    tokio::spawn(async move {
        let mut deliveries = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = shutdown.requested() => {
                    while let Ok(notification) = notifications.try_recv() {
                        store(&history, notification).await;
                    }
                    return;
                }
                received = notifications.recv() => match received {
                    Ok(notification) => {
                        let notification = store(&history, notification).await;
                        if let Some(push) = push.clone() {
                            let (history, status) = (history.clone(), status.clone());
                            deliveries.spawn(async move {
                                push.deliver(&history, &notification, &status).await;
                            });
                        }
                    }
                    Err(RecvError::Lagged(missed)) => {
                        warn!(missed, "notifications were dropped");
                        status.lost(missed);
                    }
                    Err(RecvError::Closed) => return,
                },
                Some(_) = deliveries.join_next(), if !deliveries.is_empty() => {}
            }
        }
    })
}
