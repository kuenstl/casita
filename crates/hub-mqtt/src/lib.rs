//! MQTT access for the hub, behind our own traits.
//!
//! Adapters only ever see [`MqttSubscriber`]. Publishing is a separate trait
//! whose only method needs a [`WriteToken`], which cannot exist while the hub
//! is read-only.

mod client;
#[cfg(feature = "test-util")]
pub mod mock_broker;

use hub_core::command::WriteToken;
use tokio::sync::{mpsc, watch};

pub use client::{MqttClient, MqttOptions};
pub use hub_core::backoff::Backoff;
pub use rumqttc::matches as topic_matches;

/// A message received from the broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub topic: String,
    pub payload: Vec<u8>,
    /// True if the broker replayed a retained message on subscribe.
    pub retained: bool,
}

/// What a subscription yields, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MqttEvent {
    /// The broker connection is up and the filters have been (re)requested.
    /// Retained messages follow once the broker has processed the subscribe;
    /// non-retained messages published in between are not seen.
    Connected,
    /// The connection was lost. Everything learned over it may be stale.
    Disconnected,
    Message(Message),
}

#[derive(Debug, thiserror::Error)]
pub enum MqttError {
    #[error("mqtt request could not be queued: {0}")]
    Queue(String),
}

/// Stream of events for one set of topic filters.
#[derive(Debug)]
pub struct Subscription {
    rx: mpsc::UnboundedReceiver<MqttEvent>,
}

impl Subscription {
    /// A subscription fed by hand, for fakes and tests.
    pub fn channel() -> (mpsc::UnboundedSender<MqttEvent>, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, Self { rx })
    }

    /// `None` once the client is gone for good (hub shutting down).
    pub async fn recv(&mut self) -> Option<MqttEvent> {
        self.rx.recv().await
    }
}

/// Read side of the broker connection.
pub trait MqttSubscriber: Send + Sync {
    /// Subscribes to MQTT topic filters. The subscription survives
    /// reconnects; a `Connected` event is delivered each time it is live.
    fn subscribe(&self, filters: &[String]) -> Subscription;

    /// Whether the broker connection is currently up.
    fn connected(&self) -> watch::Receiver<bool>;
}

/// How hard the broker connection tries to get a published message through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// QoS 0: sent once, lost if the connection drops. For receivers that
    /// must not see a command twice or late.
    AtMostOnce,
    /// QoS 1: repeated until the broker confirms it.
    AtLeastOnce,
}

/// Write side of the broker connection. Unusable without a [`WriteToken`].
pub trait MqttPublisher: Send + Sync {
    fn publish(
        &self,
        token: &WriteToken,
        topic: &str,
        payload: &[u8],
        delivery: Delivery,
        retain: bool,
    ) -> Result<(), MqttError>;
}
