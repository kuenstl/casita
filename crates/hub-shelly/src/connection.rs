//! One WebSocket session with one device: identify, sync, then follow
//! notifications until the connection dies or the hub shuts down.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use hub_core::command::{CommandRequest, WriteToken};
use hub_core::entity::Timestamp;
use hub_core::record::Recorder;
use hub_core::shutdown::Shutdown;
use hub_core::status::StatusBoard;
use hub_core::store::StateStore;
use serde_json::{Map, Value};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout, timeout_at};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use tracing::{debug, info, warn};

use crate::ADAPTER;
use crate::adapter::part_name;
use crate::auth::{self, Challenge};
use crate::rpc::{Call, Frame, Method, RpcError, parse_frame, request};
use crate::status::{DeviceMeta, EntitySpec, build_entities, merge};

#[derive(Debug, Clone)]
pub struct Timing {
    pub connect_timeout: Duration,
    pub call_timeout: Duration,
    /// How often a WebSocket ping is sent on an otherwise idle connection.
    pub ping_interval: Duration,
    /// Silence longer than this (no frame, no pong) means the device is gone.
    pub liveness_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            call_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(15),
            liveness_timeout: Duration::from_secs(40),
        }
    }
}

/// How often one call answers a `stale` challenge before giving up.
const MAX_STALE_RETRIES: u8 = 2;
/// A full status or config is some ten kilobytes.
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("connect failed: {0}")]
    Connect(String),
    #[error("connect timed out")]
    ConnectTimeout,
    #[error("connection closed")]
    Closed,
    #[error("websocket error: {0}")]
    Socket(String),
    #[error("no response to {0} in time")]
    CallTimeout(&'static str),
    #[error("device went silent")]
    Silent,
    #[error("device requires a password; set CASITA_SHELLY_PASSWORD")]
    PasswordMissing,
    /// Anyone on the network can announce a "Shelly", pass on a real
    /// device's challenge and use our answer to log in there.
    #[error(
        "device wants the password but was only found on the network; \
         list its address under [[shelly.device]] if it is yours"
    )]
    PasswordWithheld,
    #[error("device rejected the password")]
    PasswordRejected,
    #[error("device is throttling logins (too many failed attempts)")]
    Throttled,
    #[error("{0}")]
    Auth(#[from] auth::AuthError),
    #[error("{0}")]
    Rpc(#[from] RpcError),
    #[error("unexpected reply to {0}")]
    BadReply(&'static str),
    #[error("device {0} is already connected through another address")]
    Duplicate(String),
    #[error("device {0} is being taken over from another address")]
    TakingOver(String),
}

impl SessionError {
    /// Failures that retrying soon cannot fix and that count against the
    /// device's brute-force protection.
    pub fn is_auth_failure(&self) -> bool {
        matches!(
            self,
            Self::PasswordMissing
                | Self::PasswordWithheld
                | Self::PasswordRejected
                | Self::Throttled
        )
    }
}

/// Everything a session needs from the adapter.
pub struct SessionContext {
    pub store: StateStore,
    pub password: Option<String>,
    /// Names from the config file, by [`name_key`] of the address.
    pub names: HashMap<String, String>,
    pub recorder: Option<Arc<Recorder>>,
    pub timing: Timing,
    pub shutdown: Shutdown,
    pub status: StatusBoard,
    /// Our name on the wire; devices address notifications to it.
    pub src: String,
}

/// An address without the default port, so that `192.168.1.50` in the config
/// and `192.168.1.50:80` from discovery are the same device.
pub fn name_key(address: &str) -> String {
    let address = address.trim();
    address.strip_suffix(":80").unwrap_or(address).to_owned()
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Connection<'a> {
    socket: Socket,
    ctx: &'a SessionContext,
    address: &'a str,
    /// Whether the address is from the config file, so that the device
    /// behind it may see our answer to a login challenge.
    listed: bool,
    next_id: u64,
    auth: Option<auth::Session>,
    last_inbound: Instant,
    /// Notifications that arrived while waiting for a response.
    backlog: Vec<(String, Value)>,
}

impl Connection<'_> {
    /// Reads the next text frame, answering nothing and noting liveness.
    async fn read(&mut self) -> Result<Option<Frame>, SessionError> {
        let message = match self.socket.next().await {
            None => return Err(SessionError::Closed),
            Some(Err(err)) => return Err(SessionError::Socket(err.to_string())),
            Some(Ok(message)) => message,
        };
        self.last_inbound = Instant::now();
        let text = match &message {
            Message::Text(text) => text.as_str(),
            Message::Close(_) => return Err(SessionError::Closed),
            // Pings are answered by tungstenite; pongs only prove liveness.
            _ => return Ok(None),
        };
        if let Some(recorder) = &self.ctx.recorder {
            recorder.record(ADAPTER, self.address, text.as_bytes());
        }
        match parse_frame(text) {
            Ok(frame) => Ok(Some(frame)),
            Err(err) => {
                debug!(address = self.address, "ignoring unreadable frame: {err}");
                Ok(None)
            }
        }
    }

    async fn send(&mut self, message: Message) -> Result<(), SessionError> {
        self.socket
            .send(message)
            .await
            .map_err(|err| SessionError::Socket(err.to_string()))
    }

    async fn call_once(&mut self, call: &Call) -> Result<Result<Value, RpcError>, SessionError> {
        let id = self.next_id;
        self.next_id += 1;
        let auth = self.auth.as_mut().map(|a| a.next(auth::random_cnonce()));
        self.send(Message::text(request(id, &self.ctx.src, call, auth)))
            .await?;
        let deadline = Instant::now() + self.ctx.timing.call_timeout;
        loop {
            let frame = timeout_at(deadline, self.read())
                .await
                .map_err(|_| SessionError::CallTimeout(call.method()))??;
            match frame {
                Some(Frame::Response { id: got, result }) if got == id => return Ok(result),
                Some(Frame::Notification { method, params }) => self.backlog.push((method, params)),
                _ => {}
            }
        }
    }

    /// Calls a method, answering the digest challenge if the device
    /// asks for one. A challenge marked `stale` only means the nonce
    /// expired, so it is answered again instead of blaming the password.
    async fn call(&mut self, call: impl Into<Call>) -> Result<Value, SessionError> {
        let call = call.into();
        let mut answered = false;
        let mut stale_left = MAX_STALE_RETRIES;
        loop {
            match self.call_once(&call).await? {
                Ok(result) => return Ok(result),
                Err(error) if error.is_unauthorized() => {
                    let Some(password) = &self.ctx.password else {
                        return Err(SessionError::PasswordMissing);
                    };
                    if !self.listed {
                        return Err(SessionError::PasswordWithheld);
                    }
                    let challenge = Challenge::parse(&error.message)?;
                    if answered {
                        if !challenge.stale || stale_left == 0 {
                            return Err(SessionError::PasswordRejected);
                        }
                        stale_left -= 1;
                    }
                    answered = true;
                    self.auth = Some(auth::Session::new(password, challenge));
                }
                Err(error) if error.code == 429 => return Err(SessionError::Throttled),
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// The hub's view of a connected device.
struct Mirror {
    meta: DeviceMeta,
    entities: Vec<EntitySpec>,
    status: Map<String, Value>,
}

impl Mirror {
    /// Fetches config and full status and reconciles the store with them.
    async fn sync(connection: &mut Connection<'_>, meta: DeviceMeta) -> Result<Self, SessionError> {
        let config = connection.call(Method::GetConfig).await?;
        let Value::Object(status) = connection.call(Method::GetStatus).await? else {
            return Err(SessionError::BadReply(Method::GetStatus.as_str()));
        };
        let entities = build_entities(&meta, &config, &status);
        let store = &connection.ctx.store;
        for spec in &entities {
            store.upsert(spec.info.clone());
        }
        // Entities from an earlier session (or from history) that the
        // device no longer has, e.g. after a profile change.
        if let Some(first) = entities.first() {
            let device = first.info.id.device().to_owned();
            for stale in store.list().iter().filter(|e| {
                e.info.id.adapter() == ADAPTER
                    && e.info.id.device() == device
                    && !entities.iter().any(|spec| spec.info.id == e.info.id)
            }) {
                store.remove(&stale.info.id);
            }
        }
        let mirror = Self {
            meta,
            entities,
            status,
        };
        mirror.publish(store);
        Ok(mirror)
    }

    /// Pushes every readable value to the store. A value the device no
    /// longer reports (it sends `null` for keys that disappear) makes the
    /// entity unavailable rather than leaving the old reading as current.
    fn publish(&self, store: &StateStore) {
        let now = Timestamp::now();
        for spec in &self.entities {
            let id = &spec.info.id;
            let result = match spec.read.state(&self.status) {
                Some(state) => store.set_state(id, state, now),
                None => store.set_available(id, false, now),
            };
            if let Err(err) = result {
                warn!(device = %self.meta.id, "{err}");
            }
        }
    }

    fn refresh_commands(&mut self, store: &StateStore) {
        for spec in &mut self.entities {
            if spec.refresh_commands(&self.status) {
                store.upsert(spec.info.clone());
            }
        }
    }

    /// Sends one command to the device. An `Err` inside the `Ok` is the
    /// device's or our own refusal and leaves the session intact.
    async fn command(
        &self,
        connection: &mut Connection<'_>,
        request: &CommandRequest,
    ) -> Result<Result<(), String>, SessionError> {
        let command = &request.command;
        let token: &WriteToken = &request.token;
        let call = self
            .entities
            .iter()
            .find(|spec| spec.info.id == command.entity)
            .and_then(|spec| spec.target)
            .and_then(|target| Call::write(token, target, command.action));
        let Some(call) = call else {
            return Ok(Err(format!("{} cannot do that", command.entity)));
        };
        info!(device = %self.meta.id, entity = %command.entity, action = %command.action, "shelly command");
        match connection.call(call).await {
            Ok(_) => Ok(Ok(())),
            Err(SessionError::Rpc(error)) => Ok(Err(error.message)),
            Err(other) => Err(other),
        }
    }

    /// Returns true if the device says its configuration changed and a
    /// fresh sync is needed.
    fn notification(&mut self, method: &str, params: Value, store: &StateStore) -> bool {
        match (method, params) {
            ("NotifyStatus", Value::Object(delta)) => {
                merge(&mut self.status, &delta);
                self.refresh_commands(store);
                self.publish(store);
            }
            ("NotifyFullStatus", Value::Object(status)) => {
                self.status = status;
                self.refresh_commands(store);
                self.publish(store);
            }
            ("NotifyEvent", params) => {
                let events = params.get("events").and_then(Value::as_array);
                return events.into_iter().flatten().any(|event| {
                    event.get("event").and_then(Value::as_str) == Some("config_changed")
                });
            }
            _ => {}
        }
        false
    }
}

/// Runs one session. Commands arriving on `commands` are sent to the
/// device between notifications. `listed` says whether the address comes from
/// the config file; only then is the password used. `claim` is called once the
/// device has identified itself and may end the session, e.g. because another
/// one already serves the device.
///
/// Returns `Ok(())` only on shutdown; every other end is an error the
/// caller turns into a reconnect.
pub async fn run_session(
    address: &str,
    listed: bool,
    ctx: &SessionContext,
    commands: &mut mpsc::Receiver<CommandRequest>,
    claim: impl FnOnce(&DeviceMeta) -> Result<(), SessionError>,
    on_identified: impl FnOnce(&DeviceMeta),
) -> Result<(), SessionError> {
    let url = format!("ws://{address}/rpc");
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    let connect = connect_async_with_config(url.as_str(), Some(config), false);
    let (socket, _) = timeout(ctx.timing.connect_timeout, connect)
        .await
        .map_err(|_| SessionError::ConnectTimeout)?
        .map_err(|err| SessionError::Connect(err.to_string()))?;
    let mut connection = Connection {
        socket,
        ctx,
        address,
        listed,
        next_id: 1,
        auth: None,
        last_inbound: Instant::now(),
        backlog: Vec::new(),
    };

    let info = connection.call(Method::GetDeviceInfo).await?;
    let mut meta =
        DeviceMeta::parse(&info).ok_or(SessionError::BadReply(Method::GetDeviceInfo.as_str()))?;
    if let Some(name) = ctx.names.get(&name_key(address)) {
        meta.rename(name);
    }
    claim(&meta)?;
    on_identified(&meta);
    let mut mirror = Mirror::sync(&mut connection, meta).await?;
    info!(
        device = %mirror.meta.id,
        address,
        generation = mirror.meta.generation,
        entities = mirror.entities.len(),
        "shelly connected"
    );
    ctx.status.minor(&part_name(&mirror.meta.id)).up();

    let mut ping = tokio::time::interval(ctx.timing.ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let mut resync = false;
        for (method, params) in std::mem::take(&mut connection.backlog) {
            resync |= mirror.notification(&method, params, &ctx.store);
        }
        if resync {
            debug!(device = %mirror.meta.id, "config changed, syncing again");
            mirror = Mirror::sync(&mut connection, mirror.meta).await?;
            continue;
        }
        tokio::select! {
            biased;
            _ = ctx.shutdown.requested() => {
                let _ = timeout(Duration::from_secs(1), connection.socket.close(None)).await;
                return Ok(());
            }
            _ = ping.tick() => {
                if connection.last_inbound.elapsed() > ctx.timing.liveness_timeout {
                    return Err(SessionError::Silent);
                }
                connection.send(Message::Ping(Default::default())).await?;
            }
            frame = connection.read() => {
                if let Some(Frame::Notification { method, params }) = frame? {
                    connection.backlog.push((method, params));
                }
            }
            Some(request) = commands.recv() => {
                // The caller stopped waiting (timeout): a command must not
                // run later than whoever asked for it was told.
                if request.reply.is_closed() {
                    continue;
                }
                match mirror.command(&mut connection, &request).await {
                    Ok(answer) => {
                        let _ = request.reply.send(answer);
                    }
                    Err(err) => {
                        let _ = request.reply.send(Err(err.to_string()));
                        return Err(err);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_found_with_and_without_the_default_port() {
        assert_eq!(name_key("192.168.1.50:80"), name_key("192.168.1.50"));
        assert_ne!(name_key("192.168.1.50:8080"), name_key("192.168.1.50"));
    }
}
