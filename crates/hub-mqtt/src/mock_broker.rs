//! A tiny in-process MQTT 3.1.1 broker for tests.
//!
//! Supports what the hub needs: connect (optionally with credentials),
//! subscribe with retained replay, publish routing, pings. It can also be
//! stopped, restarted on the same port, and "stalled" (connections stay open
//! but the broker goes silent) to exercise reconnect and watchdog logic.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::BytesMut;
use rumqttc::mqttbytes::v4::{
    ConnAck, ConnectReturnCode, Packet, PubAck, Publish, SubAck, SubscribeReasonCode,
};
use rumqttc::mqttbytes::{Error as CodecError, QoS, matches};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

const MAX_PACKET: usize = 16 * 1024 * 1024;

struct Client {
    filters: Vec<String>,
    tx: mpsc::UnboundedSender<Packet>,
}

#[derive(Default)]
struct State {
    credentials: Option<(String, String)>,
    retained: Mutex<BTreeMap<String, Vec<u8>>>,
    clients: Mutex<HashMap<u64, Client>>,
    received: Mutex<Vec<(String, Vec<u8>)>>,
    /// Topic, QoS level and retain flag of each publish received.
    delivery: Mutex<Vec<(String, u8, bool)>>,
    next_id: AtomicU64,
    accepted: AtomicUsize,
    stalled: AtomicBool,
}

impl State {
    fn route(&self, topic: &str, payload: &[u8], retain: bool) {
        if retain {
            let mut retained = self.retained.lock().unwrap();
            if payload.is_empty() {
                retained.remove(topic);
            } else {
                retained.insert(topic.to_owned(), payload.to_vec());
            }
        }
        for client in self.clients.lock().unwrap().values() {
            if client.filters.iter().any(|f| matches(topic, f)) {
                let _ = client.tx.send(Packet::Publish(Publish::new(
                    topic,
                    QoS::AtMostOnce,
                    payload,
                )));
            }
        }
    }
}

pub struct MockBroker {
    addr: SocketAddr,
    state: Arc<State>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl MockBroker {
    /// Starts on a free localhost port.
    pub async fn start() -> Self {
        Self::start_with(0, None).await
    }

    /// Starts on a given port (0 = any), optionally requiring credentials.
    pub async fn start_with(port: u16, credentials: Option<(&str, &str)>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("bind mock broker");
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(State {
            credentials: credentials.map(|(u, p)| (u.to_owned(), p.to_owned())),
            ..State::default()
        });
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(accept_loop(listener, Arc::clone(&state), stopped));
        Self {
            addr,
            state,
            stop,
            task,
        }
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Publishes as if another client had sent the message.
    pub fn publish(&self, topic: &str, payload: impl AsRef<[u8]>, retain: bool) {
        self.state.route(topic, payload.as_ref(), retain);
    }

    /// Number of clients that completed CONNECT and are still connected.
    pub fn client_count(&self) -> usize {
        self.state.clients.lock().unwrap().len()
    }

    /// Number of TCP connections accepted since start.
    pub fn accepted_count(&self) -> usize {
        self.state.accepted.load(Ordering::SeqCst)
    }

    /// All topic filters currently subscribed by any client.
    pub fn subscriptions(&self) -> Vec<String> {
        let clients = self.state.clients.lock().unwrap();
        let mut filters: Vec<_> = clients.values().flat_map(|c| c.filters.clone()).collect();
        filters.sort();
        filters
    }

    /// Every message published by a connected client, in order.
    /// How each received publish was sent: topic, QoS level, retain flag.
    pub fn received_delivery(&self) -> Vec<(String, u8, bool)> {
        self.state.delivery.lock().unwrap().clone()
    }

    pub fn received(&self) -> Vec<(String, Vec<u8>)> {
        self.state.received.lock().unwrap().clone()
    }

    /// While stalled the broker keeps sockets open but neither reads
    /// meaningfully nor answers, like a host that silently dropped off.
    pub fn set_stalled(&self, stalled: bool) {
        self.state.stalled.store(stalled, Ordering::SeqCst);
    }

    /// Closes the listener and every connection; returns the port so a new
    /// broker can take its place.
    pub async fn stop(self) -> u16 {
        self.stop.send_replace(true);
        let _ = self.task.await;
        self.addr.port()
    }
}

async fn accept_loop(listener: TcpListener, state: Arc<State>, mut stop: watch::Receiver<bool>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { break };
                state.accepted.fetch_add(1, Ordering::SeqCst);
                connections.spawn(serve(stream, Arc::clone(&state), stop.clone()));
            }
        }
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
}

async fn serve(stream: TcpStream, state: Arc<State>, mut stop: watch::Receiver<bool>) {
    let id = state.next_id.fetch_add(1, Ordering::SeqCst);
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut outbox) = mpsc::unbounded_channel::<Packet>();
    let mut buffer = BytesMut::new();

    'connection: loop {
        tokio::select! {
            _ = stop.changed() => break,
            Some(packet) = outbox.recv() => {
                if state.stalled.load(Ordering::SeqCst) {
                    continue;
                }
                let mut out = BytesMut::new();
                if packet.write(&mut out, MAX_PACKET).is_err()
                    || writer.write_all(&out).await.is_err()
                {
                    break;
                }
            }
            read = reader.read_buf(&mut buffer) => {
                if !matches!(read, Ok(n) if n > 0) {
                    break;
                }
                if state.stalled.load(Ordering::SeqCst) {
                    buffer.clear();
                    continue;
                }
                loop {
                    match Packet::read(&mut buffer, MAX_PACKET) {
                        Ok(packet) => {
                            if !handle(packet, id, &state, &tx) {
                                // Flush what is queued (e.g. a refusal), then close.
                                while let Ok(packet) = outbox.try_recv() {
                                    let mut out = BytesMut::new();
                                    let _ = packet.write(&mut out, MAX_PACKET);
                                    let _ = writer.write_all(&out).await;
                                }
                                break 'connection;
                            }
                        }
                        Err(CodecError::InsufficientBytes(_)) => break,
                        Err(_) => break 'connection,
                    }
                }
            }
        }
    }
    state.clients.lock().unwrap().remove(&id);
}

/// Returns false if the connection should be closed.
fn handle(packet: Packet, id: u64, state: &State, tx: &mpsc::UnboundedSender<Packet>) -> bool {
    match packet {
        Packet::Connect(connect) => {
            let login = connect.login.map(|l| (l.username, l.password));
            if state.credentials.is_some() && state.credentials != login {
                let refusal = ConnAck::new(ConnectReturnCode::BadUserNamePassword, false);
                let _ = tx.send(Packet::ConnAck(refusal));
                return false;
            }
            state.clients.lock().unwrap().insert(
                id,
                Client {
                    filters: Vec::new(),
                    tx: tx.clone(),
                },
            );
            let _ = tx.send(Packet::ConnAck(ConnAck::new(
                ConnectReturnCode::Success,
                false,
            )));
        }
        Packet::Subscribe(subscribe) => {
            let codes = subscribe
                .filters
                .iter()
                .map(|_| SubscribeReasonCode::Success(QoS::AtMostOnce))
                .collect();
            let _ = tx.send(Packet::SubAck(SubAck::new(subscribe.pkid, codes)));
            let filters: Vec<String> = subscribe.filters.into_iter().map(|f| f.path).collect();
            for (topic, payload) in state.retained.lock().unwrap().iter() {
                if filters.iter().any(|f| matches(topic, f)) {
                    let mut publish = Publish::new(topic, QoS::AtMostOnce, payload.clone());
                    publish.retain = true;
                    let _ = tx.send(Packet::Publish(publish));
                }
            }
            if let Some(client) = state.clients.lock().unwrap().get_mut(&id) {
                client.filters.extend(filters);
            }
        }
        Packet::Publish(publish) => {
            state
                .received
                .lock()
                .unwrap()
                .push((publish.topic.clone(), publish.payload.to_vec()));
            state.delivery.lock().unwrap().push((
                publish.topic.clone(),
                publish.qos as u8,
                publish.retain,
            ));
            if publish.qos == QoS::AtLeastOnce {
                let _ = tx.send(Packet::PubAck(PubAck::new(publish.pkid)));
            }
            state.route(&publish.topic, &publish.payload, publish.retain);
        }
        Packet::PingReq => {
            let _ = tx.send(Packet::PingResp);
        }
        Packet::Disconnect => return false,
        _ => {}
    }
    true
}
