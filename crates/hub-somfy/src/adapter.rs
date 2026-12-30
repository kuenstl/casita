//! Keeps the store in line with one bridge: list the shades, follow the
//! pushed changes, reconnect when the bridge goes away.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use hub_core::backoff::Backoff;
use hub_core::command::{Action, ActionKind, Command, CommandRequest, CommandRouter, WriteToken};
use hub_core::entity::{DeviceInfo, EntityId, EntityInfo, EntityKind, Timestamp};
use hub_core::record::Recorder;
use hub_core::shutdown::Shutdown;
use hub_core::status::Reporter;
use hub_core::store::StateStore;
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior, timeout};
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{debug, info, warn};

use crate::bridge::{Bridge, BridgeError, Event, MAX_ANSWER_BYTES, Press, ShadeList, parse_frame};
use crate::shade::Shade;

/// Adapter name; the first part of every entity id it owns.
pub const ADAPTER: &str = "somfy";

/// A session must live this long before the backoff starts over.
const STABLE_AFTER: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct Timing {
    pub connect_timeout: Duration,
    /// How often a WebSocket ping is sent.
    pub ping_interval: Duration,
    /// Silence longer than this (no frame, no pong) means the bridge is gone.
    pub liveness_timeout: Duration,
    /// How often the list of shades is read again. The bridge does not push
    /// changed settings: a new name, or worse a changed "flip position",
    /// which decides what a position means.
    pub refresh_interval: Duration,
    pub backoff: Backoff,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(15),
            liveness_timeout: Duration::from_secs(40),
            refresh_interval: Duration::from_secs(60),
            backoff: Backoff::standard(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SomfyOptions {
    /// The middle part of the entity ids.
    pub id: String,
    pub host: String,
    pub http_port: u16,
    pub ws_port: u16,
    pub timing: Timing,
}

#[derive(Debug, thiserror::Error)]
enum SessionError {
    #[error("cannot connect: {0}")]
    Connect(String),
    #[error("connect timed out")]
    ConnectTimeout,
    #[error("connection closed")]
    Closed,
    #[error("connection lost: {0}")]
    Socket(String),
    #[error("the bridge went silent")]
    Silent,
    #[error(transparent)]
    Bridge(#[from] BridgeError),
}

/// The hub's view of the bridge's shades.
struct Mirror {
    store: StateStore,
    /// The middle part of the entity ids.
    device: String,
    /// Keyed by the bridge's shade id. Only shades that are shown.
    shades: BTreeMap<u8, Shade>,
    /// Shades whose "not shown" line was logged, so it is logged once.
    skip_logged: BTreeSet<u8>,
}

impl Mirror {
    fn entity_id(&self, shade_id: u8) -> EntityId {
        EntityId::new(ADAPTER, &self.device, &format!("shade_{shade_id}"))
    }

    /// Takes over the full list. Shades that are not in it are gone, also
    /// ones that were deleted while the hub was not looking.
    fn replace(&mut self, list: ShadeList, now: Timestamp) {
        let mut listed: BTreeSet<u8> = BTreeSet::new();
        for (shade_id, reason) in &list.unreadable {
            warn!("somfy: shade {shade_id} cannot be read: {reason}");
            listed.insert(*shade_id);
        }
        for shade in list.shades {
            listed.insert(shade.id);
            self.update(shade, now);
        }
        self.shades.retain(|shade_id, _| listed.contains(shade_id));
        let listed: BTreeSet<EntityId> = listed.iter().map(|id| self.entity_id(*id)).collect();
        for entity in self.store.list() {
            let id = &entity.info.id;
            if id.adapter() == ADAPTER && !listed.contains(id) {
                info!("somfy: {id} is not on the bridge any more");
                self.store.remove(id);
            }
        }
    }

    fn update(&mut self, shade: Shade, now: Timestamp) {
        let id = self.entity_id(shade.id);
        if shade.is_toggle_only() {
            self.shades.remove(&shade.id);
            self.store.remove(&id);
            if self.skip_logged.insert(shade.id) {
                info!(
                    "somfy: shade {} is not shown: type {} only toggles",
                    shade.id,
                    shade.shade_type()
                );
            }
            return;
        }
        if !self.shades.contains_key(&shade.id) {
            info!("somfy: shade {} is {:?}", shade.id, shade.name);
        }
        self.store.upsert(EntityInfo {
            id: id.clone(),
            kind: EntityKind::Cover,
            name: shade.name.clone(),
            device: DeviceInfo {
                name: shade.name.clone(),
                manufacturer: Some("Somfy".into()),
                model: Some(shade.model().into()),
            },
            class: None,
            unit: None,
            commands: vec![
                ActionKind::Open,
                ActionKind::Close,
                ActionKind::Stop,
                ActionKind::SetPosition,
            ],
        });
        if let Err(err) = self.store.set_state(&id, shade.state(), now) {
            warn!("somfy: {err}");
        }
        self.shades.insert(shade.id, shade);
    }

    fn apply(&mut self, event: Event, now: Timestamp) {
        match event {
            Event::Shade(shade) => self.update(shade, now),
            Event::Removed(shade_id) => {
                self.skip_logged.remove(&shade_id);
                if self.shades.remove(&shade_id).is_some() {
                    info!("somfy: shade {shade_id} was removed from the bridge");
                    self.store.remove(&self.entity_id(shade_id));
                }
            }
        }
    }

    fn set_all_unavailable(&self) {
        self.store
            .set_available_where(|id| id.adapter() == ADAPTER, false, Timestamp::now());
    }

    /// The button press that carries out `command`. `Ok(None)` if there is
    /// nothing to send, or the reason it cannot be done.
    fn press(&self, command: &Command) -> Result<Option<(u8, Press)>, String> {
        let (shade_id, shade) = self
            .shades
            .iter()
            .find(|(shade_id, _)| self.entity_id(**shade_id) == command.entity)
            .ok_or("the shade is no longer known to the Somfy bridge")?;
        let press = match command.action {
            Action::Open => Press::Up,
            Action::Close => Press::Down,
            // "My" stops a moving shade, but sends one at rest to its
            // favourite position, so it is only pressed while it moves.
            Action::Stop if shade.is_moving() => Press::My,
            Action::Stop => return Ok(None),
            Action::SetPosition { position } => Press::Target(shade.convert(position)),
            _ => return Err(format!("{} cannot do that", command.entity)),
        };
        Ok(Some((*shade_id, press)))
    }
}

pub struct SomfyAdapter {
    mirror: Mirror,
    bridge: Bridge,
    ws_url: String,
    timing: Timing,
    recorder: Option<Arc<Recorder>>,
    /// Present only if the adapter was told to take commands.
    commands: Option<mpsc::Receiver<CommandRequest>>,
    status: Reporter,
}

impl SomfyAdapter {
    pub fn new(
        store: StateStore,
        options: SomfyOptions,
        recorder: Option<Arc<Recorder>>,
    ) -> Result<Self, BridgeError> {
        Ok(Self {
            mirror: Mirror {
                store,
                device: options.id,
                shades: BTreeMap::new(),
                skip_logged: BTreeSet::new(),
            },
            bridge: Bridge::new(&options.host, options.http_port)?,
            ws_url: format!("ws://{}:{}/", options.host, options.ws_port),
            timing: options.timing,
            recorder,
            commands: None,
            status: Reporter::default(),
        })
    }

    /// Reports whether the bridge is connected.
    pub fn with_status(mut self, status: Reporter) -> Self {
        self.status = status;
        self
    }

    /// Lets the adapter take commands for its entities from `router`. Not
    /// calling this keeps the adapter strictly read-only.
    pub fn with_commands(mut self, router: &CommandRouter) -> Self {
        self.commands = Some(router.register(ADAPTER));
        self
    }

    /// Runs until shutdown, reconnecting as often as it takes.
    pub async fn run(mut self, shutdown: Shutdown) {
        let mut commands = self.commands.take();
        let mut backoff = self.timing.backoff.clone();
        loop {
            // Commands meant for a session that has since ended are stale.
            while commands.as_mut().is_some_and(|rx| rx.try_recv().is_ok()) {}
            let mut connected = None;
            let ended = tokio::select! {
                biased;
                _ = shutdown.requested() => break,
                Err(ended) = self.follow(&mut commands, &mut connected) => ended,
            };
            self.mirror.set_all_unavailable();
            self.status.down(ended.to_string());
            if connected.is_some_and(|since: Instant| since.elapsed() >= STABLE_AFTER) {
                backoff.reset();
            }
            let delay = backoff.next_delay();
            warn!("somfy: {ended}; retrying in {delay:.1?}");
            tokio::select! {
                biased;
                _ = shutdown.requested() => break,
                _ = tokio::time::sleep(delay) => {}
            }
        }
        self.mirror.set_all_unavailable();
    }

    /// One connection to the bridge, until it ends.
    async fn follow(
        &mut self,
        commands: &mut Option<mpsc::Receiver<CommandRequest>>,
        connected: &mut Option<Instant>,
    ) -> Result<std::convert::Infallible, SessionError> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_ANSWER_BYTES))
            .max_frame_size(Some(MAX_ANSWER_BYTES));
        let (mut socket, _) = timeout(
            self.timing.connect_timeout,
            connect_async_with_config(self.ws_url.as_str(), Some(config), false),
        )
        .await
        .map_err(|_| SessionError::ConnectTimeout)?
        .map_err(|err| SessionError::Connect(err.to_string()))?;
        // Only now, so that no change can fall between the list and the
        // first pushed event.
        self.refresh().await?;
        info!(shades = self.mirror.shades.len(), "somfy bridge connected");
        self.status.up();

        let mut last_inbound = Instant::now();
        *connected = Some(last_inbound);
        let mut ping = tokio::time::interval(self.timing.ping_interval);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut refresh = tokio::time::interval(self.timing.refresh_interval);
        refresh.set_missed_tick_behavior(MissedTickBehavior::Delay);
        refresh.reset();
        loop {
            tokio::select! {
                biased;
                _ = ping.tick() => {
                    if last_inbound.elapsed() > self.timing.liveness_timeout {
                        return Err(SessionError::Silent);
                    }
                    socket
                        .send(Message::Ping(Default::default()))
                        .await
                        .map_err(|err| SessionError::Socket(err.to_string()))?;
                }
                // Before commands: whether "stop" may be passed on depends
                // on the latest news of the shade.
                message = socket.next() => {
                    last_inbound = Instant::now();
                    match message {
                        None | Some(Ok(Message::Close(_))) => return Err(SessionError::Closed),
                        Some(Err(err)) => return Err(SessionError::Socket(err.to_string())),
                        Some(Ok(Message::Text(text))) => self.frame(text.as_str()),
                        // Pings are answered by tungstenite.
                        Some(Ok(_)) => {}
                    }
                }
                Some(request) = async {
                    match commands.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // The caller gave up waiting: do not act late.
                    if !request.reply.is_closed() {
                        let answer = self.command(&request.command, &request.token).await;
                        let _ = request.reply.send(answer);
                    }
                }
                _ = refresh.tick() => {
                    // A missed answer is no reason to call the bridge gone:
                    // that is judged by the WebSocket.
                    if let Err(err) = self.refresh().await {
                        warn!("somfy: cannot read the shades again: {err}");
                    }
                }
            }
        }
    }

    async fn refresh(&mut self) -> Result<(), BridgeError> {
        let list = self.bridge.shades().await?;
        self.record("/shades", &list.raw);
        self.mirror.replace(list, Timestamp::now());
        Ok(())
    }

    fn frame(&mut self, text: &str) {
        let Some(frame) = parse_frame(text) else {
            return;
        };
        self.record(frame.event, &frame.raw);
        match frame.parsed {
            Ok(event) => self.mirror.apply(event, Timestamp::now()),
            Err(err) => warn!("somfy: unreadable {}: {err}", frame.event),
        }
    }

    fn record(&self, label: &str, payload: &serde_json::Value) {
        if let Some(recorder) = &self.recorder {
            recorder.record(ADAPTER, label, payload.to_string().as_bytes());
        }
    }

    async fn command(&self, command: &Command, token: &WriteToken) -> Result<(), String> {
        let Some((shade_id, press)) = self.mirror.press(command)? else {
            debug!(entity = %command.entity, "somfy: already at rest, nothing sent");
            return Ok(());
        };
        info!(entity = %command.entity, action = %command.action, ?press, "somfy command");
        self.bridge
            .press(token, shade_id, press)
            .await
            .map_err(|err| err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hub_core::entity::{CoverMotion, EntityState};
    use serde_json::{Value, json};

    const SHADES: &str = include_str!("../tests/fixtures/shades.json");
    const LIVING: &str = "somfy.somfy.shade_1";
    const AWNING: &str = "somfy.somfy.shade_2";

    fn empty(store: &StateStore) -> Mirror {
        Mirror {
            store: store.clone(),
            device: "somfy".into(),
            shades: BTreeMap::new(),
            skip_logged: BTreeSet::new(),
        }
    }

    fn list(change: impl FnOnce(&mut Value)) -> ShadeList {
        let mut shades = serde_json::from_str(SHADES).unwrap();
        change(&mut shades);
        ShadeList::parse(&shades.to_string()).unwrap()
    }

    fn ready() -> (Mirror, StateStore) {
        let store = StateStore::default();
        let mut mirror = empty(&store);
        mirror.replace(list(|_| {}), Timestamp(1));
        (mirror, store)
    }

    fn ids(store: &StateStore) -> Vec<String> {
        store.list().iter().map(|e| e.info.id.to_string()).collect()
    }

    fn cover(store: &StateStore, id: &str) -> (CoverMotion, Option<u8>, bool) {
        let entity = store.get(&EntityId::parse(id).unwrap()).unwrap();
        match &entity.state {
            Some(EntityState::Cover { motion, position }) => (*motion, *position, entity.available),
            other => panic!("{id} is not a cover: {other:?}"),
        }
    }

    fn press(mirror: &Mirror, id: &str, action: Action) -> Result<Option<(u8, Press)>, String> {
        mirror.press(&Command {
            entity: EntityId::parse(id).unwrap(),
            action,
        })
    }

    #[test]
    fn listed_shades_become_covers() {
        let (_, store) = ready();
        // The one-button garage door only toggles and is left out.
        assert_eq!(ids(&store), [LIVING, AWNING]);
        let living = store.get(&EntityId::parse(LIVING).unwrap()).unwrap();
        assert_eq!(living.info.name, "Living room");
        assert_eq!(
            living.info.device.model.as_deref(),
            Some("RTS roller shade")
        );
        assert_eq!(living.info.commands.len(), 4);
        assert_eq!(cover(&store, LIVING), (CoverMotion::Open, Some(100), true));
        // The awning has "flip position" set: 30 is already percent open.
        assert_eq!(
            cover(&store, AWNING),
            (CoverMotion::Stopped, Some(30), true)
        );
    }

    #[test]
    fn shades_missing_from_the_list_are_removed() {
        let (mut mirror, store) = ready();
        mirror.replace(
            list(|shades| {
                shades.as_array_mut().unwrap().remove(0);
            }),
            Timestamp(2),
        );
        assert_eq!(ids(&store), [AWNING]);
        assert!(press(&mirror, LIVING, Action::Open).is_err());

        // Also one only known from the history of an earlier run.
        empty(&store).replace(ShadeList::parse("[]").unwrap(), Timestamp(3));
        assert!(store.list().is_empty());
    }

    #[test]
    fn an_unreadable_shade_is_kept_as_it_was() {
        let (mut mirror, store) = ready();
        mirror.replace(
            list(|shades| shades[0]["position"] = json!(200)),
            Timestamp(2),
        );
        assert_eq!(cover(&store, LIVING), (CoverMotion::Open, Some(100), true));
    }

    #[test]
    fn changed_settings_are_taken_over() {
        let (mut mirror, store) = ready();
        mirror.replace(
            list(|shades| {
                shades[0]["name"] = json!("Lounge");
                shades[0]["flipPosition"] = json!(true);
                shades[0]["position"] = json!(100);
            }),
            Timestamp(2),
        );
        let living = store.get(&EntityId::parse(LIVING).unwrap()).unwrap();
        assert_eq!(living.info.name, "Lounge");
        assert_eq!(cover(&store, LIVING), (CoverMotion::Open, Some(100), true));
        assert_eq!(
            press(&mirror, LIVING, Action::SetPosition { position: 30 }),
            Ok(Some((1, Press::Target(30))))
        );
        // Changed to a type that only toggles, and back.
        mirror.replace(list(|s| s[0]["shadeType"] = json!(9)), Timestamp(3));
        assert_eq!(ids(&store), [AWNING]);
        mirror.replace(list(|_| {}), Timestamp(4));
        assert_eq!(ids(&store), [LIVING, AWNING]);
    }

    #[test]
    fn commands_map_to_presses() {
        let (mirror, _) = ready();
        assert_eq!(
            press(&mirror, LIVING, Action::Open),
            Ok(Some((1, Press::Up)))
        );
        assert_eq!(
            press(&mirror, LIVING, Action::Close),
            Ok(Some((1, Press::Down)))
        );
        // Hub: 30 % open. Bridge: 70 % closed.
        let position = Action::SetPosition { position: 30 };
        assert_eq!(
            press(&mirror, LIVING, position),
            Ok(Some((1, Press::Target(70))))
        );
        assert_eq!(
            press(&mirror, AWNING, position),
            Ok(Some((2, Press::Target(30))))
        );
        assert!(press(&mirror, LIVING, Action::TurnOn).is_err());
        // Not shown, so not commandable.
        assert!(press(&mirror, "somfy.somfy.shade_3", Action::Open).is_err());
        assert!(press(&mirror, "somfy.other.shade_1", Action::Open).is_err());
    }

    #[test]
    fn stop_is_only_pressed_while_moving() {
        let (mut mirror, _) = ready();
        assert_eq!(press(&mirror, LIVING, Action::Stop), Ok(None));
        mirror.replace(list(|s| s[0]["direction"] = json!(-1)), Timestamp(2));
        assert_eq!(
            press(&mirror, LIVING, Action::Stop),
            Ok(Some((1, Press::My)))
        );
    }
}
