//! The adapter's state machine: MQTT events in, state store updates out,
//! and commands out to the bridge's `/set` topics.

use std::collections::BTreeMap;
use std::sync::Arc;

use hub_core::command::{Action, ActionKind, Command, CommandRequest, CommandRouter, WriteToken};
use hub_core::entity::{DeviceInfo, EntityId, EntityInfo, EntityKind, Timestamp};
use hub_core::record::Recorder;
use hub_core::shutdown::Shutdown;
use hub_core::store::StateStore;
use hub_mqtt::{Delivery, Message, MqttEvent, MqttPublisher, MqttSubscriber, Subscription};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::shade::{Field, Shade, Topic, View, parse_online, parse_topic};

/// Adapter name; the first part of every entity id it owns.
pub const ADAPTER: &str = "somfy";

#[derive(Default)]
struct Tracked {
    shade: Shade,
    /// The name the entity is in the store under, if it is.
    shown_as: Option<String>,
    /// Whether the "not shown" line was logged, so it is logged once.
    skip_logged: bool,
}

pub struct SomfyAdapter {
    store: StateStore,
    root_topic: String,
    recorder: Option<Arc<Recorder>>,
    /// Keyed by the bridge's shade id.
    shades: BTreeMap<u8, Tracked>,
    /// The bridge's own status. False until it says otherwise.
    online: bool,
    /// Present only if the adapter was told to take commands.
    commands: Option<(mpsc::Receiver<CommandRequest>, Arc<dyn MqttPublisher>)>,
}

impl SomfyAdapter {
    pub fn new(store: StateStore, root_topic: &str, recorder: Option<Arc<Recorder>>) -> Self {
        Self {
            store,
            root_topic: root_topic.to_owned(),
            recorder,
            shades: BTreeMap::new(),
            online: false,
            commands: None,
        }
    }

    /// Lets the adapter take commands for its entities from `router` and
    /// publish them through `publisher`. Not calling this keeps the adapter
    /// strictly read-only.
    pub fn with_commands(
        mut self,
        router: &CommandRouter,
        publisher: Arc<dyn MqttPublisher>,
    ) -> Self {
        self.commands = Some((router.register(ADAPTER), publisher));
        self
    }

    /// The topic filters this adapter needs.
    pub fn filters(&self) -> Vec<String> {
        vec![
            format!("{}/status", self.root_topic),
            format!("{}/shades/+/+", self.root_topic),
        ]
    }

    fn entity_id(&self, shade_id: u8) -> EntityId {
        EntityId::new(ADAPTER, &self.root_topic, &format!("shade_{shade_id}"))
    }

    /// The shade a command is for, if the hub currently shows it.
    fn shade_for(&self, entity: &EntityId) -> Option<(u8, &Shade)> {
        let shade_id = entity.key().strip_prefix("shade_")?.parse().ok()?;
        let tracked = self.shades.get(&shade_id)?;
        (tracked.shown_as.is_some() && self.entity_id(shade_id) == *entity)
            .then_some((shade_id, &tracked.shade))
    }

    /// The topic and payload that carry out `command`. `Ok(None)` if there
    /// is nothing to send, or the reason it cannot be done.
    pub fn set_message(&self, command: &Command) -> Result<Option<(String, String)>, String> {
        let (shade_id, shade) = self
            .shade_for(&command.entity)
            .ok_or("the shade is no longer known to the Somfy bridge")?;
        if !self.online {
            return Err("the Somfy bridge is offline".into());
        }
        let (topic, value) = match command.action {
            Action::Open => ("direction", "-1".to_owned()),
            Action::Close => ("direction", "1".to_owned()),
            // 0 presses the remote's "My" button. That stops a moving
            // shade, but sends one at rest to its favourite position, so
            // it is only pressed while the shade moves.
            Action::Stop if shade.is_moving() => ("direction", "0".to_owned()),
            Action::Stop => return Ok(None),
            Action::SetPosition { position } => (
                "target",
                shade
                    .convert(position)
                    .ok_or("the shade's position scale is not known yet")?
                    .to_string(),
            ),
            _ => return Err(format!("{} cannot do that", command.entity)),
        };
        let topic = format!("{}/shades/{shade_id}/{topic}/set", self.root_topic);
        Ok(Some((topic, value)))
    }

    fn command(
        &self,
        publisher: &dyn MqttPublisher,
        command: &Command,
        token: &WriteToken,
    ) -> Result<(), String> {
        let Some((topic, payload)) = self.set_message(command)? else {
            debug!(entity = %command.entity, "somfy: already at rest, nothing sent");
            return Ok(());
        };
        info!(entity = %command.entity, action = %command.action, %topic, %payload, "somfy command");
        // Once and not retained: a repeated or replayed "My" press would
        // move a shade that has already stopped.
        publisher
            .publish(
                token,
                &topic,
                payload.as_bytes(),
                Delivery::AtMostOnce,
                false,
            )
            .map_err(|err| err.to_string())
    }

    /// Runs until shutdown. Recovery from broker and bridge outages is
    /// driven entirely by the events of the subscription.
    pub async fn run(mut self, mqtt: &dyn MqttSubscriber, shutdown: Shutdown) {
        let mut subscription: Subscription = mqtt.subscribe(&self.filters());
        let (mut requests, publisher) = match self.commands.take() {
            Some((requests, publisher)) => (Some(requests), Some(publisher)),
            None => (None, None),
        };
        loop {
            tokio::select! {
                biased;
                _ = shutdown.requested() => break,
                request = async {
                    match requests.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => match (request, &publisher) {
                    // The caller gave up waiting: do not act late.
                    (Some(request), Some(_)) if request.reply.is_closed() => {}
                    (Some(request), Some(publisher)) => {
                        let answer =
                            self.command(publisher.as_ref(), &request.command, &request.token);
                        let _ = request.reply.send(answer);
                    }
                    _ => requests = None,
                },
                event = subscription.recv() => match event {
                    Some(event) => self.handle(event, Timestamp::now()),
                    None => break,
                },
            }
        }
        self.set_all_unavailable(Timestamp::now());
    }

    /// Applies one MQTT event. Synchronous and free of I/O.
    pub fn handle(&mut self, event: MqttEvent, now: Timestamp) {
        match event {
            MqttEvent::Connected => debug!("somfy: broker connected, waiting for bridge status"),
            MqttEvent::Disconnected => {
                // The status is retained and replayed after reconnect.
                self.online = false;
                self.set_all_unavailable(now);
            }
            MqttEvent::Message(message) => self.message(message, now),
        }
    }

    fn message(&mut self, message: Message, now: Timestamp) {
        let Some(topic) = message
            .topic
            .strip_prefix(&self.root_topic)
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(parse_topic)
        else {
            return;
        };
        if let Some(recorder) = &self.recorder {
            recorder.record(ADAPTER, &message.topic, &message.payload);
        }
        let payload = String::from_utf8_lossy(&message.payload);
        match topic {
            Topic::Status => match parse_online(&payload) {
                Some(online) => self.bridge_status(online, now),
                None => warn!("somfy: unreadable bridge status {payload:?}"),
            },
            // The bridge clears a deleted shade's retained topics.
            Topic::Shade(shade_id, field) if payload.is_empty() => {
                if field == Field::Name {
                    self.forget(shade_id);
                }
            }
            Topic::Shade(shade_id, field) => {
                let tracked = self.shades.entry(shade_id).or_default();
                if tracked.shade.set(field, &payload) {
                    self.sync(shade_id, now);
                } else {
                    warn!("somfy: shade {shade_id}: unreadable {field:?} {payload:?}");
                }
            }
        }
    }

    fn bridge_status(&mut self, online: bool, now: Timestamp) {
        if self.online != online {
            info!(
                "somfy: bridge is {}",
                if online { "online" } else { "offline" }
            );
        }
        self.online = online;
        if online {
            for (shade_id, tracked) in &self.shades {
                if tracked.shown_as.is_some() {
                    let _ = self
                        .store
                        .set_available(&self.entity_id(*shade_id), true, now);
                }
            }
        } else {
            self.set_all_unavailable(now);
        }
    }

    fn forget(&mut self, shade_id: u8) {
        if let Some(tracked) = self.shades.remove(&shade_id)
            && tracked.shown_as.is_some()
        {
            info!("somfy: shade {shade_id} was removed from the bridge");
            self.store.remove(&self.entity_id(shade_id));
        }
    }

    /// Brings the store in line with what is known about one shade.
    fn sync(&mut self, shade_id: u8, now: Timestamp) {
        let id = self.entity_id(shade_id);
        let online = self.online;
        let Some(tracked) = self.shades.get_mut(&shade_id) else {
            return;
        };
        match tracked.shade.view() {
            View::Incomplete => {}
            View::ToggleOnly(shade_type) => {
                if tracked.shown_as.take().is_some() {
                    self.store.remove(&id);
                }
                if !tracked.skip_logged {
                    tracked.skip_logged = true;
                    info!("somfy: shade {shade_id} is not shown: type {shade_type} only toggles");
                }
            }
            View::Cover { name, model, state } => {
                if tracked.shown_as.as_deref() != Some(name.as_str()) {
                    if tracked.shown_as.is_none() {
                        info!("somfy: shade {shade_id} is {name:?}");
                    }
                    self.store.upsert(EntityInfo {
                        id: id.clone(),
                        kind: EntityKind::Cover,
                        name: name.clone(),
                        device: DeviceInfo {
                            name: name.clone(),
                            manufacturer: Some("Somfy".into()),
                            model: Some(model.into()),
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
                    tracked.shown_as = Some(name);
                }
                if let Err(err) = self.store.set_state(&id, state, now) {
                    warn!("somfy: {err}");
                }
                let _ = self.store.set_available(&id, online, now);
            }
        }
    }

    fn set_all_unavailable(&self, now: Timestamp) {
        self.store
            .set_available_where(|id| id.adapter() == ADAPTER, false, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hub_core::entity::{CoverMotion, Entity, EntityState};

    const TOPICS: &str = include_str!("../tests/fixtures/bridge_topics.txt");
    const LIVING: &str = "somfy.somfy.shade_1";
    const AWNING: &str = "somfy.somfy.shade_2";

    struct Harness {
        adapter: SomfyAdapter,
        store: StateStore,
        clock: i64,
    }

    impl Harness {
        fn new() -> Self {
            let store = StateStore::default();
            Self {
                adapter: SomfyAdapter::new(store.clone(), "somfy", None),
                store,
                clock: 0,
            }
        }

        /// Connected, with everything the bridge retains delivered.
        fn ready() -> Self {
            let mut harness = Self::new();
            harness.adapter.handle(MqttEvent::Connected, Timestamp(0));
            for line in TOPICS.lines().filter(|line| !line.starts_with('#')) {
                let (topic, payload) = line.split_once(' ').unwrap();
                harness.publish(topic.strip_prefix("somfy/").unwrap(), payload);
            }
            harness
        }

        fn publish(&mut self, topic: &str, payload: &str) {
            self.clock += 1;
            let message = Message {
                topic: format!("somfy/{topic}"),
                payload: payload.as_bytes().to_vec(),
                retained: false,
            };
            self.adapter
                .handle(MqttEvent::Message(message), Timestamp(self.clock));
        }

        fn entity(&self, id: &str) -> Arc<Entity> {
            self.store
                .get(&EntityId::parse(id).unwrap())
                .unwrap_or_else(|| panic!("no entity {id}"))
        }

        fn cover(&self, id: &str) -> (CoverMotion, Option<u8>, bool) {
            let entity = self.entity(id);
            match &entity.state {
                Some(EntityState::Cover { motion, position }) => {
                    (*motion, *position, entity.available)
                }
                other => panic!("{id} is not a cover: {other:?}"),
            }
        }

        fn set_message(
            &self,
            id: &str,
            action: Action,
        ) -> Result<Option<(String, String)>, String> {
            self.adapter.set_message(&Command {
                entity: EntityId::parse(id).unwrap(),
                action,
            })
        }
    }

    fn sent(topic: &str, payload: &str) -> Result<Option<(String, String)>, String> {
        Ok(Some((topic.to_owned(), payload.to_owned())))
    }

    #[test]
    fn shades_become_covers_and_the_rest_is_ignored() {
        let harness = Harness::ready();
        let ids: Vec<String> = harness
            .store
            .list()
            .iter()
            .map(|e| e.info.id.to_string())
            .collect();
        // Shade 3 is a one-button garage door; groups are not shown.
        assert_eq!(ids, [LIVING, AWNING]);

        let living = harness.entity(LIVING);
        assert_eq!(living.info.name, "Living room");
        assert_eq!(living.info.kind, EntityKind::Cover);
        assert_eq!(living.info.device.manufacturer.as_deref(), Some("Somfy"));
        assert_eq!(
            living.info.device.model.as_deref(),
            Some("RTS roller shade")
        );
        assert_eq!(living.info.commands.len(), 4);
        assert_eq!(harness.cover(LIVING), (CoverMotion::Open, Some(100), true));
        // The awning has "flip position" set: 30 is already percent open.
        assert_eq!(
            harness.cover(AWNING),
            (CoverMotion::Stopped, Some(30), true)
        );
    }

    #[test]
    fn movement_is_followed() {
        let mut harness = Harness::ready();
        harness.publish("shades/1/direction", "1");
        assert_eq!(
            harness.cover(LIVING),
            (CoverMotion::Closing, Some(100), true)
        );
        harness.publish("shades/1/position", "40");
        assert_eq!(
            harness.cover(LIVING),
            (CoverMotion::Closing, Some(60), true)
        );
        harness.publish("shades/1/position", "100");
        harness.publish("shades/1/direction", "0");
        assert_eq!(harness.cover(LIVING), (CoverMotion::Closed, Some(0), true));
    }

    #[test]
    fn nothing_is_available_before_the_bridge_says_online() {
        let mut harness = Harness::new();
        harness.adapter.handle(MqttEvent::Connected, Timestamp(0));
        for (field, payload) in [
            ("name", "Living room"),
            ("shadeType", "0"),
            ("flipPosition", "false"),
            ("position", "0"),
        ] {
            harness.publish(&format!("shades/1/{field}"), payload);
        }
        assert_eq!(harness.cover(LIVING), (CoverMotion::Open, Some(100), false));
        harness.publish("status", "online");
        assert_eq!(harness.cover(LIVING), (CoverMotion::Open, Some(100), true));
    }

    #[test]
    fn bridge_offline_and_broker_loss_make_shades_unavailable() {
        let mut harness = Harness::ready();
        harness.publish("status", "offline");
        assert_eq!(harness.cover(LIVING), (CoverMotion::Open, Some(100), false));
        assert_eq!(
            harness.set_message(LIVING, Action::Close),
            Err("the Somfy bridge is offline".into())
        );
        harness.publish("status", "online");
        assert!(harness.cover(LIVING).2 && harness.cover(AWNING).2);

        harness
            .adapter
            .handle(MqttEvent::Disconnected, Timestamp(100));
        assert!(!harness.cover(LIVING).2 && !harness.cover(AWNING).2);
        // After reconnect a shade's own topics do not make it available:
        // only the bridge's status does.
        harness.adapter.handle(MqttEvent::Connected, Timestamp(101));
        harness.publish("shades/1/position", "0");
        assert!(!harness.cover(LIVING).2);
        harness.publish("status", "online");
        assert!(harness.cover(LIVING).2 && harness.cover(AWNING).2);
    }

    #[test]
    fn rename_keeps_the_entity() {
        let mut harness = Harness::ready();
        harness.publish("shades/1/name", "Lounge");
        let entity = harness.entity(LIVING);
        assert_eq!(entity.info.name, "Lounge");
        assert_eq!(harness.cover(LIVING), (CoverMotion::Open, Some(100), true));
    }

    #[test]
    fn deleted_shade_is_removed() {
        let mut harness = Harness::ready();
        // The firmware clears every retained topic of the shade.
        for field in ["shadeId", "name", "shadeType", "position", "direction"] {
            harness.publish(&format!("shades/1/{field}"), "");
        }
        assert!(
            harness
                .store
                .get(&EntityId::parse(LIVING).unwrap())
                .is_none()
        );
        assert!(
            harness
                .store
                .get(&EntityId::parse(AWNING).unwrap())
                .is_some()
        );
        assert!(harness.set_message(LIVING, Action::Open).is_err());
    }

    #[test]
    fn shade_changed_to_a_toggle_type_disappears() {
        let mut harness = Harness::ready();
        harness.publish("shades/1/shadeType", "9");
        assert!(
            harness
                .store
                .get(&EntityId::parse(LIVING).unwrap())
                .is_none()
        );
        harness.publish("shades/1/shadeType", "0");
        assert_eq!(harness.cover(LIVING), (CoverMotion::Open, Some(100), true));
    }

    #[test]
    fn commands_map_to_set_topics() {
        let harness = Harness::ready();
        assert_eq!(
            harness.set_message(LIVING, Action::Open),
            sent("somfy/shades/1/direction/set", "-1")
        );
        assert_eq!(
            harness.set_message(LIVING, Action::Close),
            sent("somfy/shades/1/direction/set", "1")
        );
        // Hub: 30 % open. Bridge: 70 % closed.
        assert_eq!(
            harness.set_message(LIVING, Action::SetPosition { position: 30 }),
            sent("somfy/shades/1/target/set", "70")
        );
        // Flipped shade: the bridge takes percent open as is.
        assert_eq!(
            harness.set_message(AWNING, Action::SetPosition { position: 30 }),
            sent("somfy/shades/2/target/set", "30")
        );
        assert!(harness.set_message(LIVING, Action::TurnOn).is_err());
        // Not shown, so not commandable.
        assert!(
            harness
                .set_message("somfy.somfy.shade_3", Action::Open)
                .is_err()
        );
        assert!(
            harness
                .set_message("somfy.other.shade_1", Action::Open)
                .is_err()
        );
    }

    #[test]
    fn stop_is_only_sent_while_moving() {
        let mut harness = Harness::ready();
        assert_eq!(harness.set_message(LIVING, Action::Stop), Ok(None));
        harness.publish("shades/1/direction", "-1");
        assert_eq!(
            harness.set_message(LIVING, Action::Stop),
            sent("somfy/shades/1/direction/set", "0")
        );
        harness.publish("shades/1/direction", "0");
        assert_eq!(harness.set_message(LIVING, Action::Stop), Ok(None));
    }
}
