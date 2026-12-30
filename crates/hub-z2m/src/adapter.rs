//! The adapter's state machine: MQTT events in, state store updates out.

use std::collections::HashMap;
use std::sync::Arc;

use hub_core::command::{Command, CommandRequest, CommandRouter, WriteToken};
use hub_core::entity::{EntityId, Timestamp};
use hub_core::record::Recorder;
use hub_core::shutdown::Shutdown;
use hub_core::status::Reporter;
use hub_core::store::StateStore;
use hub_mqtt::{Delivery, Message, MqttEvent, MqttPublisher, MqttSubscriber, Subscription};
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::devices::{Device, Write, parse_devices};

/// Adapter name; the first part of every entity id it owns.
pub const ADAPTER: &str = "z2m";

/// State messages for names not (yet) in the device list are kept so they
/// can be applied when the list arrives; this bounds how many.
const MAX_PENDING: usize = 256;

pub struct Z2mAdapter {
    store: StateStore,
    base_topic: String,
    recorder: Option<Arc<Recorder>>,
    /// Keyed by IEEE address.
    devices: HashMap<String, Device>,
    /// Friendly name to IEEE address.
    names: HashMap<String, String>,
    bridge_online: bool,
    /// Per friendly name, as published by Zigbee2MQTT's availability
    /// feature. Absent if the feature is off or nothing was received yet.
    availability: HashMap<String, bool>,
    pending: HashMap<String, Map<String, Value>>,
    /// Present only if the adapter was told to take commands.
    commands: Option<(mpsc::Receiver<CommandRequest>, Arc<dyn MqttPublisher>)>,
    status: Reporter,
}

/// Parses `{"state":"online"}` and the legacy plain `online`.
fn parse_online(payload: &[u8]) -> Option<bool> {
    let text = match serde_json::from_slice::<Value>(payload) {
        Ok(Value::Object(object)) => object.get("state")?.as_str()?.to_owned(),
        Ok(Value::String(text)) => text,
        _ => String::from_utf8_lossy(payload).trim().to_owned(),
    };
    match text.as_str() {
        "online" => Some(true),
        "offline" => Some(false),
        _ => None,
    }
}

impl Z2mAdapter {
    pub fn new(store: StateStore, base_topic: &str, recorder: Option<Arc<Recorder>>) -> Self {
        Self {
            store,
            base_topic: base_topic.to_owned(),
            recorder,
            devices: HashMap::new(),
            names: HashMap::new(),
            bridge_online: false,
            availability: HashMap::new(),
            pending: HashMap::new(),
            commands: None,
            status: Reporter::default(),
        }
    }

    /// Reports whether Zigbee2MQTT is online.
    pub fn with_status(mut self, status: Reporter) -> Self {
        self.status = status;
        self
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

    /// The topic and payload that carry out `command`, or why there is none.
    pub fn set_message(&self, command: &Command) -> Result<(String, Vec<u8>), String> {
        let device = self
            .devices
            .values()
            .find(|device| {
                device
                    .entities
                    .iter()
                    .any(|spec| spec.info.id == command.entity)
            })
            .ok_or("the device is no longer known to Zigbee2MQTT")?;
        let payload = device
            .entities
            .iter()
            .find(|spec| spec.info.id == command.entity)
            .and_then(|spec| spec.write.as_ref())
            .ok_or_else(|| format!("{} cannot do that", command.entity))?;
        let payload = payload
            .payload(command.action)
            .ok_or_else(|| match payload {
                Write::Temperature { min, max, .. } => {
                    format!("this thermostat takes {min} to {max} °C")
                }
                _ => format!("{} cannot do that", command.entity),
            })?;
        let topic = format!("{}/{}/set", self.base_topic, device.friendly_name);
        Ok((topic, payload.to_string().into_bytes()))
    }

    fn command(
        &self,
        publisher: &dyn MqttPublisher,
        command: &Command,
        token: &WriteToken,
    ) -> Result<(), String> {
        let (topic, payload) = self.set_message(command)?;
        info!(entity = %command.entity, action = %command.action, %topic, "z2m command");
        publisher
            .publish(token, &topic, &payload, Delivery::AtLeastOnce, false)
            .map_err(|err| err.to_string())
    }

    /// The topic filters this adapter needs.
    pub fn filters(&self) -> Vec<String> {
        vec![format!("{}/#", self.base_topic)]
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
            MqttEvent::Connected => debug!("z2m: broker connected, waiting for bridge state"),
            MqttEvent::Disconnected => {
                // Everything retained is replayed after reconnect, so
                // forget what the old connection told us.
                self.bridge_online = false;
                self.status.down("no connection to the MQTT broker");
                self.availability.clear();
                self.set_all_unavailable(now);
            }
            MqttEvent::Message(message) => self.message(message, now),
        }
    }

    fn message(&mut self, message: Message, now: Timestamp) {
        let Some(topic) = message
            .topic
            .strip_prefix(&self.base_topic)
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return;
        };
        if let Some(recorder) = &self.recorder {
            recorder.record(ADAPTER, &message.topic, &message.payload);
        }
        match topic {
            "bridge/state" => match parse_online(&message.payload) {
                Some(online) => self.bridge_state(online, now),
                None => warn!("z2m: unreadable bridge state"),
            },
            "bridge/devices" => match parse_devices(&message.payload) {
                Ok(devices) => self.device_list(devices, now),
                Err(err) => warn!("z2m: unreadable device list: {err}"),
            },
            _ if topic.starts_with("bridge/") => {}
            _ => {
                if let Some(name) = topic.strip_suffix("/availability") {
                    if let Some(online) = parse_online(&message.payload) {
                        self.availability.insert(name.to_owned(), online);
                        self.refresh_availability(name, now);
                    }
                } else if let Ok(Value::Object(payload)) = serde_json::from_slice(&message.payload)
                {
                    self.device_state(topic, payload, now);
                }
            }
        }
    }

    fn bridge_state(&mut self, online: bool, now: Timestamp) {
        if self.bridge_online != online {
            info!(
                "z2m: bridge is {}",
                if online { "online" } else { "offline" }
            );
        }
        self.bridge_online = online;
        if online {
            self.status.up();
            let names: Vec<String> = self.names.keys().cloned().collect();
            for name in names {
                self.refresh_availability(&name, now);
            }
        } else {
            self.status.down("Zigbee2MQTT is offline");
            self.set_all_unavailable(now);
        }
    }

    fn device_list(&mut self, devices: Vec<Device>, now: Timestamp) {
        let mut current: HashMap<String, Device> = HashMap::new();
        for device in devices {
            for spec in &device.entities {
                self.store.upsert(spec.info.clone());
            }
            current.insert(device.ieee_address.clone(), device);
        }
        // Remove entities that no longer exist: the device left, was
        // disabled, or its definition changed.
        for old in self.devices.values() {
            let kept = current.get(&old.ieee_address);
            for spec in &old.entities {
                let still_there =
                    kept.is_some_and(|d| d.entities.iter().any(|e| e.info.id == spec.info.id));
                if !still_there {
                    self.store.remove(&spec.info.id);
                }
            }
        }
        if current.len() != self.devices.len() {
            info!("z2m: {} devices", current.len());
        }
        self.names = current
            .values()
            .map(|d| (d.friendly_name.clone(), d.ieee_address.clone()))
            .collect();
        self.devices = current;

        let pending = std::mem::take(&mut self.pending);
        for (name, payload) in pending {
            self.device_state(&name, payload, now);
        }
        let names: Vec<String> = self.names.keys().cloned().collect();
        for name in names {
            self.refresh_availability(&name, now);
        }
    }

    fn device_state(&mut self, name: &str, payload: Map<String, Value>, now: Timestamp) {
        let Some(device) = self.names.get(name).and_then(|ieee| self.devices.get(ieee)) else {
            // Probably arrived before the device list; skip sub-topics
            // such as `<name>/set` that can never be a device.
            if self.pending.len() < MAX_PENDING || self.pending.contains_key(name) {
                self.pending.insert(name.to_owned(), payload);
            }
            return;
        };
        for spec in &device.entities {
            if let Some(state) = spec.extract.state(&payload)
                && let Err(err) = self.store.set_state(&spec.info.id, state, now)
            {
                warn!("z2m: {err}");
            }
        }
        // A device marked offline that talks again is corrected by
        // Zigbee2MQTT itself; until then its explicit status wins.
        if self.availability.get(name) == Some(&false) || !self.bridge_online {
            self.refresh_availability(name, now);
        }
    }

    /// Recomputes availability of one device's entities.
    ///
    /// Available means: the bridge is online, the device is not reported
    /// offline, and we hold a value for the entity. Without Zigbee2MQTT's
    /// availability feature there is no per-device status, so a device is
    /// assumed reachable while the bridge is.
    fn refresh_availability(&self, name: &str, now: Timestamp) {
        let Some(device) = self.names.get(name).and_then(|ieee| self.devices.get(ieee)) else {
            return;
        };
        let reachable = self.bridge_online && self.availability.get(name) != Some(&false);
        for spec in &device.entities {
            let id: &EntityId = &spec.info.id;
            let has_state = self.store.get(id).is_some_and(|e| e.state.is_some());
            let _ = self.store.set_available(id, reachable && has_state, now);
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
    use hub_core::entity::{EntityState, SensorValue};

    const DEVICES: &str = include_str!("../tests/fixtures/bridge_devices.json");
    const HUMIDITY: &str = "z2m.0x00124b002f8a11d2.humidity";

    struct Harness {
        adapter: Z2mAdapter,
        store: StateStore,
        clock: i64,
    }

    impl Harness {
        fn new() -> Self {
            let store = StateStore::default();
            Self {
                adapter: Z2mAdapter::new(store.clone(), "zigbee2mqtt", None),
                store,
                clock: 0,
            }
        }

        /// Connected, bridge online, device list delivered.
        fn ready() -> Self {
            let mut harness = Self::new();
            harness.adapter.handle(MqttEvent::Connected, Timestamp(0));
            harness.publish("bridge/state", r#"{"state":"online"}"#);
            harness.publish("bridge/devices", DEVICES);
            harness
        }

        fn publish(&mut self, topic: &str, payload: &str) {
            self.clock += 1;
            let message = Message {
                topic: format!("zigbee2mqtt/{topic}"),
                payload: payload.as_bytes().to_vec(),
                retained: false,
            };
            self.adapter
                .handle(MqttEvent::Message(message), Timestamp(self.clock));
        }

        fn entity(&self, id: &str) -> Arc<hub_core::entity::Entity> {
            self.store
                .get(&EntityId::parse(id).unwrap())
                .unwrap_or_else(|| panic!("no entity {id}"))
        }

        fn number(&self, id: &str) -> Option<f64> {
            match &self.entity(id).state {
                Some(EntityState::Sensor {
                    value: SensorValue::Number(n),
                }) => Some(*n),
                _ => None,
            }
        }
    }

    #[test]
    fn online_payload_formats() {
        assert_eq!(parse_online(br#"{"state":"online"}"#), Some(true));
        assert_eq!(parse_online(br#"{"state":"offline"}"#), Some(false));
        assert_eq!(parse_online(b"online"), Some(true));
        assert_eq!(parse_online(b"offline"), Some(false));
        assert_eq!(parse_online(br#"{"state":"weird"}"#), None);
        assert_eq!(parse_online(b""), None);
    }

    #[test]
    fn discovers_entities_from_device_list() {
        let harness = Harness::ready();
        let ids: Vec<String> = harness
            .store
            .list()
            .iter()
            .map(|e| e.info.id.to_string())
            .collect();
        assert_eq!(ids.len(), 4 + 4 + 4 + 2 + 4 + 2 + 4);
        assert!(ids.contains(&HUMIDITY.to_owned()));
        // Nothing is available before a first report.
        assert!(
            harness
                .store
                .list()
                .iter()
                .all(|e| !e.available && e.state.is_none())
        );
    }

    #[test]
    fn state_message_updates_entities_and_marks_them_available() {
        let mut harness = Harness::ready();
        harness.publish(
            "bathroom",
            r#"{"battery":100,"humidity":56.3,"temperature":21.4,"linkquality":180}"#,
        );
        assert_eq!(harness.number(HUMIDITY), Some(56.3));
        assert!(harness.entity(HUMIDITY).available);
        assert_eq!(
            harness.number("z2m.0x00124b002f8a11d2.temperature"),
            Some(21.4)
        );
        // Other devices are untouched.
        assert!(!harness.entity("z2m.0x00124b002f8a22e3.humidity").available);
    }

    #[test]
    fn friendly_names_with_slashes_work() {
        let mut harness = Harness::ready();
        harness.publish("bedroom/sensor", r#"{"humidity":48}"#);
        assert_eq!(
            harness.number("z2m.0x00124b002f8a22e3.humidity"),
            Some(48.0)
        );
        harness.publish("bedroom/sensor/availability", r#"{"state":"offline"}"#);
        assert!(!harness.entity("z2m.0x00124b002f8a22e3.humidity").available);
    }

    #[test]
    fn command_and_bridge_topics_are_ignored() {
        let mut harness = Harness::ready();
        harness.publish("bathroom", r#"{"humidity":50}"#);
        harness.publish("bathroom/set", r#"{"humidity":99}"#);
        harness.publish("bathroom/get", r#"{"humidity":""}"#);
        harness.publish("bridge/logging", r#"{"level":"info","message":"x"}"#);
        harness.publish("bridge/info", r#"{"version":"2.14.4"}"#);
        assert_eq!(harness.number(HUMIDITY), Some(50.0));
    }

    #[test]
    fn state_before_device_list_is_applied_once_the_list_arrives() {
        let mut harness = Harness::new();
        harness.adapter.handle(MqttEvent::Connected, Timestamp(0));
        harness.publish("bathroom/availability", r#"{"state":"online"}"#);
        harness.publish("bathroom", r#"{"humidity":61}"#);
        harness.publish("bridge/devices", DEVICES);
        assert_eq!(harness.number(HUMIDITY), Some(61.0));
        // The bridge has not said it is online yet.
        assert!(!harness.entity(HUMIDITY).available);
        harness.publish("bridge/state", r#"{"state":"online"}"#);
        assert!(harness.entity(HUMIDITY).available);
    }

    #[test]
    fn device_availability_topic_controls_availability() {
        let mut harness = Harness::ready();
        harness.publish("bathroom", r#"{"humidity":50}"#);
        harness.publish("bathroom/availability", r#"{"state":"offline"}"#);
        assert!(!harness.entity(HUMIDITY).available);
        assert_eq!(harness.number(HUMIDITY), Some(50.0), "last value is kept");

        // A stray report does not override Zigbee2MQTT's explicit status.
        harness.publish("bathroom", r#"{"humidity":51}"#);
        assert!(!harness.entity(HUMIDITY).available);
        assert_eq!(harness.number(HUMIDITY), Some(51.0));

        harness.publish("bathroom/availability", r#"{"state":"online"}"#);
        assert!(harness.entity(HUMIDITY).available);
    }

    #[test]
    fn bridge_offline_and_back() {
        let mut harness = Harness::ready();
        harness.publish("bathroom", r#"{"humidity":50}"#);
        harness.publish("kitchen plug", r#"{"state":"ON","power":3}"#);
        harness.publish("bridge/state", r#"{"state":"offline"}"#);
        assert!(harness.store.list().iter().all(|e| !e.available));

        harness.publish("bridge/state", r#"{"state":"online"}"#);
        assert!(harness.entity(HUMIDITY).available);
        assert!(harness.entity("z2m.0x00158d00018255df.state").available);
        // Entities that never reported stay unavailable.
        assert!(!harness.entity("z2m.0x90fd9ffffe6494fc.state").available);
    }

    #[test]
    fn broker_disconnect_and_resync() {
        let mut harness = Harness::ready();
        harness.publish("bathroom", r#"{"humidity":50}"#);
        harness.publish("bathroom/availability", r#"{"state":"offline"}"#);
        harness
            .adapter
            .handle(MqttEvent::Disconnected, Timestamp(100));
        assert!(harness.store.list().iter().all(|e| !e.available));

        // Reconnect: retained bridge topics are replayed, the stale
        // per-device "offline" from the old session must be forgotten.
        harness.adapter.handle(MqttEvent::Connected, Timestamp(101));
        assert!(!harness.entity(HUMIDITY).available);
        harness.publish("bridge/state", r#"{"state":"online"}"#);
        harness.publish("bridge/devices", DEVICES);
        assert!(harness.entity(HUMIDITY).available);
        assert_eq!(harness.number(HUMIDITY), Some(50.0));
    }

    #[test]
    fn removed_and_renamed_devices() {
        let mut harness = Harness::ready();
        harness.publish("bathroom", r#"{"humidity":50}"#);

        let mut list: Vec<Value> = serde_json::from_str(DEVICES).unwrap();
        list.retain(|d| d["friendly_name"] != "kitchen plug");
        for device in &mut list {
            if device["friendly_name"] == "bathroom" {
                device["friendly_name"] = "bad".into();
            }
        }
        harness.publish("bridge/devices", &serde_json::to_string(&list).unwrap());

        assert!(
            harness
                .store
                .get(&EntityId::parse("z2m.0x00158d00018255df.state").unwrap())
                .is_none()
        );
        let humidity = harness.entity(HUMIDITY);
        assert_eq!(humidity.info.name, "bad Humidity");
        assert_eq!(harness.number(HUMIDITY), Some(50.0), "rename keeps state");
        assert!(humidity.available);

        harness.publish("bad", r#"{"humidity":52}"#);
        assert_eq!(harness.number(HUMIDITY), Some(52.0));
        harness.publish("bathroom", r#"{"humidity":99}"#);
        assert_eq!(
            harness.number(HUMIDITY),
            Some(52.0),
            "old name no longer maps"
        );
    }

    #[test]
    fn malformed_payloads_are_survived() {
        let mut harness = Harness::ready();
        harness.publish("bathroom", r#"{"humidity":50}"#);
        harness.publish("bathroom", "not json");
        harness.publish("bathroom", "[1,2]");
        harness.publish("bridge/devices", "{broken");
        harness.publish("bridge/state", "???");
        assert_eq!(harness.number(HUMIDITY), Some(50.0));
        assert!(harness.entity(HUMIDITY).available);
    }

    #[test]
    fn other_adapters_entities_are_left_alone() {
        let mut harness = Harness::ready();
        let foreign = hub_core::entity::EntityInfo {
            id: EntityId::new("shelly", "dev", "switch_0"),
            kind: hub_core::entity::EntityKind::Switch,
            name: "x".into(),
            device: hub_core::entity::DeviceInfo {
                name: "x".into(),
                manufacturer: None,
                model: None,
            },
            class: None,
            unit: None,
            commands: Vec::new(),
        };
        harness.store.upsert(foreign.clone());
        harness
            .store
            .set_state(&foreign.id, EntityState::Switch { on: true }, Timestamp(1))
            .unwrap();
        harness
            .adapter
            .handle(MqttEvent::Disconnected, Timestamp(2));
        assert!(harness.store.get(&foreign.id).unwrap().available);
    }
}
