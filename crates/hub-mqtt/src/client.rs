//! rumqttc-backed client with our own liveness watchdog and reconnect policy.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hub_core::command::WriteToken;
use hub_core::config::MqttConfig;
use hub_core::shutdown::Shutdown;
use hub_core::status::Reporter;
use rumqttc::{AsyncClient, Event, EventLoop, Packet, QoS, SubscribeFilter};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};
use tracing::{debug, info, warn};

use crate::{
    Backoff, Delivery, Message, MqttError, MqttEvent, MqttPublisher, MqttSubscriber, Subscription,
};

/// Zigbee2MQTT's device list is one large retained message.
const MAX_PACKET_SIZE: usize = 8 * 1024 * 1024;
/// A connection must live this long before the backoff starts over.
const STABLE_AFTER: Duration = Duration::from_secs(10);

/// Connection settings, normally built from the `[mqtt]` config section.
#[derive(Debug, Clone)]
pub struct MqttOptions {
    pub host: String,
    pub port: u16,
    pub client_id: String,
    pub credentials: Option<(String, String)>,
    pub keepalive: Duration,
    pub connect_timeout: Duration,
    pub backoff: Backoff,
    /// Told whether the broker is connected.
    pub status: Reporter,
}

impl From<&MqttConfig> for MqttOptions {
    fn from(config: &MqttConfig) -> Self {
        let credentials = config.username.clone().map(|user| {
            let password = config.password.as_ref().map(|p| p.expose().to_owned());
            (user, password.unwrap_or_default())
        });
        Self {
            host: config.host.clone(),
            port: config.port,
            client_id: config.client_id.clone(),
            credentials,
            keepalive: Duration::from_secs(config.keepalive_secs.into()),
            connect_timeout: Duration::from_secs(10),
            backoff: Backoff::standard(),
            status: Reporter::default(),
        }
    }
}

struct Sub {
    filters: Vec<String>,
    tx: mpsc::UnboundedSender<MqttEvent>,
}

struct Inner {
    client: AsyncClient,
    subs: Mutex<Vec<Sub>>,
    connected: watch::Sender<bool>,
}

impl Inner {
    fn subs(&self) -> MutexGuard<'_, Vec<Sub>> {
        self.subs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn request_subscribe(&self, filters: &[String]) {
        if filters.is_empty() {
            return;
        }
        let filters = filters
            .iter()
            .map(|f| SubscribeFilter::new(f.clone(), QoS::AtMostOnce));
        if let Err(err) = self.client.try_subscribe_many(filters) {
            // The connection will fail its next keepalive and resubscribe.
            warn!("could not queue mqtt subscribe: {err}");
        }
    }

    fn on_connected(&self) {
        let mut subs = self.subs();
        subs.retain(|sub| !sub.tx.is_closed());
        let filters: Vec<String> = subs.iter().flat_map(|s| s.filters.clone()).collect();
        self.request_subscribe(&filters);
        self.connected.send_replace(true);
        for sub in subs.iter() {
            let _ = sub.tx.send(MqttEvent::Connected);
        }
    }

    fn on_disconnected(&self) {
        let subs = self.subs();
        self.connected.send_replace(false);
        for sub in subs.iter() {
            let _ = sub.tx.send(MqttEvent::Disconnected);
        }
    }

    fn dispatch(&self, publish: rumqttc::Publish) {
        let subs = self.subs();
        let targets: Vec<_> = subs
            .iter()
            .filter(|sub| {
                sub.filters
                    .iter()
                    .any(|filter| rumqttc::matches(&publish.topic, filter))
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let message = Message {
            topic: publish.topic,
            payload: publish.payload.to_vec(),
            retained: publish.retain,
        };
        for sub in targets {
            let _ = sub.tx.send(MqttEvent::Message(message.clone()));
        }
    }
}

/// Handle to the broker connection. Cheap to clone.
#[derive(Clone)]
pub struct MqttClient {
    inner: Arc<Inner>,
}

impl MqttClient {
    /// Starts the connection task. It reconnects forever until shutdown.
    pub fn spawn(options: MqttOptions, shutdown: Shutdown) -> (Self, JoinHandle<()>) {
        let mut mqtt = rumqttc::MqttOptions::new(&options.client_id, &options.host, options.port);
        mqtt.set_keep_alive(options.keepalive);
        // A clean session makes the broker replay retained messages after
        // every reconnect, which is how adapters resync.
        mqtt.set_clean_session(true);
        mqtt.set_max_packet_size(MAX_PACKET_SIZE, MAX_PACKET_SIZE);
        if let Some((user, password)) = &options.credentials {
            mqtt.set_credentials(user, password);
        }
        let (client, mut eventloop) = AsyncClient::new(mqtt, 64);
        let mut network = rumqttc::NetworkOptions::new();
        network.set_connection_timeout(options.connect_timeout.as_secs().max(1));
        eventloop.set_network_options(network);

        let inner = Arc::new(Inner {
            client,
            subs: Mutex::default(),
            connected: watch::channel(false).0,
        });
        let task = tokio::spawn(run(eventloop, Arc::clone(&inner), options, shutdown));
        (Self { inner }, task)
    }
}

impl MqttSubscriber for MqttClient {
    fn subscribe(&self, filters: &[String]) -> Subscription {
        let (tx, subscription) = Subscription::channel();
        // Holding the lock keeps this consistent with on_connected().
        let mut subs = self.inner.subs();
        if *self.inner.connected.borrow() {
            self.inner.request_subscribe(filters);
            let _ = tx.send(MqttEvent::Connected);
        }
        subs.push(Sub {
            filters: filters.to_vec(),
            tx,
        });
        subscription
    }

    fn connected(&self) -> watch::Receiver<bool> {
        self.inner.connected.subscribe()
    }
}

impl MqttPublisher for MqttClient {
    fn publish(
        &self,
        _token: &WriteToken,
        topic: &str,
        payload: &[u8],
        delivery: Delivery,
        retain: bool,
    ) -> Result<(), MqttError> {
        let qos = match delivery {
            Delivery::AtMostOnce => QoS::AtMostOnce,
            Delivery::AtLeastOnce => QoS::AtLeastOnce,
        };
        self.inner
            .client
            .try_publish(topic, qos, retain, payload)
            .map_err(|err| MqttError::Queue(err.to_string()))
    }
}

async fn run(
    mut eventloop: EventLoop,
    inner: Arc<Inner>,
    options: MqttOptions,
    shutdown: Shutdown,
) {
    let broker = format!("{}:{}", options.host, options.port);
    // rumqttc pings after `keepalive` of silence and the broker answers at
    // once, so 1.5x keepalive without any inbound packet means the link is
    // dead even if TCP has not noticed.
    let liveness = options.keepalive.mul_f64(1.5);
    let connect_deadline = options.connect_timeout + Duration::from_secs(2);
    let mut backoff = options.backoff.clone();
    let mut connected_at: Option<Instant> = None;
    let mut last_inbound = Instant::now();

    loop {
        let deadline = last_inbound
            + if connected_at.is_some() {
                liveness
            } else {
                connect_deadline
            };
        let polled = tokio::select! {
            biased;
            _ = shutdown.requested() => break,
            polled = timeout_at(deadline, eventloop.poll()) => polled,
        };
        let failure = match polled {
            Ok(Ok(Event::Incoming(packet))) => {
                last_inbound = Instant::now();
                match packet {
                    Packet::ConnAck(_) => {
                        info!(%broker, "mqtt connected");
                        connected_at = Some(last_inbound);
                        options.status.up();
                        inner.on_connected();
                    }
                    Packet::Publish(publish) => inner.dispatch(publish),
                    _ => {}
                }
                continue;
            }
            Ok(Ok(Event::Outgoing(_))) => continue,
            Ok(Err(err)) => err.to_string(),
            Err(_) => {
                // Drop the socket; the next poll() starts a new connection.
                eventloop.clean();
                if connected_at.is_some() {
                    format!("no packet from broker for {liveness:?}")
                } else {
                    "connect timed out".to_owned()
                }
            }
        };

        if let Some(since) = connected_at.take() {
            inner.on_disconnected();
            if since.elapsed() >= STABLE_AFTER {
                backoff.reset();
            }
        }
        options.status.down(failure.as_str());
        let delay = backoff.next_delay();
        warn!(%broker, "mqtt connection failed: {failure}; retrying in {delay:.1?}");
        tokio::select! {
            biased;
            _ = shutdown.requested() => break,
            _ = tokio::time::sleep(delay) => {}
        }
        last_inbound = Instant::now();
    }

    if connected_at.is_some() {
        inner.on_disconnected();
        // Say goodbye so the broker does not treat this as a dropped client.
        if inner.client.try_disconnect().is_ok() {
            let flush = async {
                while !matches!(
                    eventloop.poll().await,
                    Ok(Event::Outgoing(rumqttc::Outgoing::Disconnect)) | Err(_)
                ) {}
            };
            let _ = timeout(Duration::from_secs(1), flush).await;
        }
    }
    debug!(%broker, "mqtt task stopped");
}
