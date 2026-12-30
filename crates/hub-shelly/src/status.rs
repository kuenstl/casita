//! Maps a Shelly's components (`switch:0`, `cover:0`, ...) to hub entities.

use hub_core::command::ActionKind;
use hub_core::entity::{
    CoverMotion, DeviceInfo, EntityId, EntityInfo, EntityKind, EntityState, SensorValue,
};
use serde_json::{Map, Value};

use crate::ADAPTER;
use crate::rpc::Target;

/// What `Shelly.GetDeviceInfo` tells us about a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceMeta {
    /// e.g. `shelly1minig4-aabbccddeeff`; unique and stable. As it stands
    /// in entity ids: two spellings of one id must not pass for two devices.
    pub id: String,
    pub name: String,
    pub model: Option<String>,
    pub generation: u64,
    pub auth_required: bool,
    /// Whether `name` is from the hub's config instead of the device.
    pub renamed: bool,
}

impl DeviceMeta {
    pub fn parse(info: &Value) -> Option<Self> {
        let id = EntityId::new(ADAPTER, info.get("id")?.as_str()?, "_")
            .device()
            .to_owned();
        let text = |key: &str| {
            info.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        Some(Self {
            name: text("name").unwrap_or(&id).to_owned(),
            model: text("model").map(str::to_owned),
            generation: info.get("gen").and_then(Value::as_u64).unwrap_or(2),
            auth_required: info
                .get("auth_en")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            renamed: false,
            id,
        })
    }

    /// Uses the name from the hub's config instead of the device's own.
    pub fn rename(&mut self, name: &str) {
        name.clone_into(&mut self.name);
        self.renamed = true;
    }

    fn device_info(&self) -> DeviceInfo {
        DeviceInfo {
            name: self.name.clone(),
            manufacturer: Some("Shelly".to_owned()),
            model: self.model.clone(),
        }
    }
}

/// How to read one entity's state out of the device's full status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read {
    Switch {
        component: String,
    },
    Light {
        component: String,
    },
    Cover {
        component: String,
    },
    Input {
        component: String,
    },
    Number {
        component: String,
        path: &'static [&'static str],
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntitySpec {
    pub info: EntityInfo,
    pub read: Read,
    /// The component commands for this entity go to, if it takes any.
    pub target: Option<Target>,
}

impl Read {
    pub fn state(&self, status: &Map<String, Value>) -> Option<EntityState> {
        let component = |name: &String| status.get(name)?.as_object();
        match self {
            Self::Switch { component: name } => Some(EntityState::Switch {
                on: component(name)?.get("output")?.as_bool()?,
            }),
            Self::Light { component: name } => {
                let light = component(name)?;
                let brightness = light
                    .get("brightness")
                    .and_then(Value::as_f64)
                    .map(|b| b.round().clamp(1.0, 100.0) as u8);
                Some(EntityState::Light {
                    on: light.get("output")?.as_bool()?,
                    brightness,
                })
            }
            Self::Cover { component: name } => {
                let cover = component(name)?;
                let motion = match cover.get("state")?.as_str()? {
                    "open" => CoverMotion::Open,
                    "closed" => CoverMotion::Closed,
                    "opening" => CoverMotion::Opening,
                    "closing" => CoverMotion::Closing,
                    "stopped" | "calibrating" => CoverMotion::Stopped,
                    _ => return None,
                };
                let position = cover
                    .get("current_pos")
                    .and_then(Value::as_f64)
                    .map(|p| p.round().clamp(0.0, 100.0) as u8);
                Some(EntityState::Cover { motion, position })
            }
            Self::Input { component: name } => Some(EntityState::BinarySensor {
                on: component(name)?.get("state")?.as_bool()?,
            }),
            Self::Number {
                component: name,
                path,
            } => {
                let mut value = status.get(name)?;
                for key in *path {
                    value = value.get(key)?;
                }
                Some(EntityState::Sensor {
                    value: SensorValue::number(value.as_f64()?)?,
                })
            }
        }
    }
}

/// Measurements that power-metering components may carry:
/// (path in the component, key suffix, label, class, unit).
const METERS: [(&[&str], &str, &str, &str, &str); 5] = [
    (&["apower"], "power", "power", "power", "W"),
    (&["voltage"], "voltage", "voltage", "voltage", "V"),
    (&["current"], "current", "current", "current", "A"),
    (&["aenergy", "total"], "energy", "energy", "energy", "Wh"),
    (
        &["temperature", "tC"],
        "temperature",
        "temperature",
        "temperature",
        "°C",
    ),
];

/// Which commands the entity behind `read` takes. A cover can only be sent
/// to a position once it is calibrated (`pos_control`).
fn commandable(read: &Read, status: &Map<String, Value>) -> (Option<Target>, Vec<ActionKind>) {
    let component = match read {
        Read::Switch { component } | Read::Light { component } | Read::Cover { component } => {
            component
        }
        _ => return (None, Vec::new()),
    };
    let Some(id) = component
        .split_once(':')
        .and_then(|(_, index)| index.parse().ok())
    else {
        return (None, Vec::new());
    };
    match read {
        Read::Switch { .. } => (Some(Target::Switch { id }), ActionKind::SWITCH.to_vec()),
        Read::Light { .. } => {
            let mut commands = ActionKind::SWITCH.to_vec();
            let light = status.get(component);
            if light.is_some_and(|light| light.get("brightness").is_some()) {
                commands.push(ActionKind::SetBrightness);
            }
            (Some(Target::Light { id }), commands)
        }
        _ => {
            let mut commands = vec![ActionKind::Open, ActionKind::Close, ActionKind::Stop];
            let calibrated = status
                .get(component)
                .and_then(|cover| cover.get("pos_control"))
                .and_then(Value::as_bool)
                == Some(true);
            if calibrated {
                commands.push(ActionKind::SetPosition);
            }
            (Some(Target::Cover { id }), commands)
        }
    }
}

impl EntitySpec {
    /// Brings the command list in line with the current status (a cover
    /// gains `set_position` when it gets calibrated). Returns whether it
    /// changed.
    pub fn refresh_commands(&mut self, status: &Map<String, Value>) -> bool {
        let (_, commands) = commandable(&self.read, status);
        let changed = self.info.commands != commands;
        if changed {
            self.info.commands = commands;
        }
        changed
    }
}

/// Builds the entity list from a device's config and full status. Only
/// components and measurements actually present in the status are exposed.
pub fn build_entities(
    meta: &DeviceMeta,
    config: &Value,
    status: &Map<String, Value>,
) -> Vec<EntitySpec> {
    let device = meta.device_info();
    let mut entities = Vec::new();
    let mut push =
        |key: String, kind, name: String, class: Option<&str>, unit: Option<&str>, read: Read| {
            let (target, commands) = commandable(&read, status);
            let spec = EntitySpec {
                info: EntityInfo {
                    id: EntityId::new(ADAPTER, &meta.id, &key),
                    kind,
                    name: format!("{} {}", meta.name, name),
                    device: device.clone(),
                    class: class.map(str::to_owned),
                    unit: unit.map(str::to_owned),
                    commands,
                },
                read,
                target,
            };
            // Never announce an entity whose value cannot be read.
            if spec.read.state(status).is_some() {
                entities.push(spec);
            }
        };

    for component in status.keys() {
        let Some((kind, index)) = component.split_once(':') else {
            continue;
        };
        let key = format!("{kind}_{index}");
        let default_label = {
            let mut label = kind.to_owned();
            if let Some(first) = label.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            format!("{label} {index}")
        };
        // With one cover, "Schlafzimmer Rollladen" says it all; the name the
        // device has for that cover would only repeat it.
        let only_one = status
            .keys()
            .filter(|other| other.split_once(':').is_some_and(|(k, _)| k == kind))
            .count()
            == 1;
        let label = config
            .get(component)
            .and_then(|c| c.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty() && !(meta.renamed && only_one))
            .map_or(default_label, str::to_owned);
        let component = component.clone();

        let metered = match kind {
            "switch" => {
                let read = Read::Switch {
                    component: component.clone(),
                };
                push(
                    key.clone(),
                    EntityKind::Switch,
                    label.clone(),
                    None,
                    None,
                    read,
                );
                true
            }
            "light" => {
                let read = Read::Light {
                    component: component.clone(),
                };
                push(
                    key.clone(),
                    EntityKind::Light,
                    label.clone(),
                    None,
                    None,
                    read,
                );
                true
            }
            "cover" => {
                let read = Read::Cover {
                    component: component.clone(),
                };
                push(
                    key.clone(),
                    EntityKind::Cover,
                    label.clone(),
                    None,
                    None,
                    read,
                );
                true
            }
            "input" => {
                let read = Read::Input {
                    component: component.clone(),
                };
                push(
                    key.clone(),
                    EntityKind::BinarySensor,
                    label.clone(),
                    Some("input"),
                    None,
                    read,
                );
                false
            }
            "temperature" => {
                let read = Read::Number {
                    component: component.clone(),
                    path: &["tC"],
                };
                push(
                    key.clone(),
                    EntityKind::Sensor,
                    label.clone(),
                    Some("temperature"),
                    Some("°C"),
                    read,
                );
                false
            }
            "humidity" => {
                let read = Read::Number {
                    component: component.clone(),
                    path: &["rh"],
                };
                push(
                    key.clone(),
                    EntityKind::Sensor,
                    label.clone(),
                    Some("humidity"),
                    Some("%"),
                    read,
                );
                false
            }
            "pm1" => true,
            _ => false,
        };
        if metered {
            for (path, suffix, word, class, unit) in METERS {
                let read = Read::Number {
                    component: component.clone(),
                    path,
                };
                push(
                    format!("{key}_{suffix}"),
                    EntityKind::Sensor,
                    format!("{label} {word}"),
                    Some(class),
                    Some(unit),
                    read,
                );
            }
        }
    }
    entities
}

/// Applies a `NotifyStatus` delta: objects are merged key by key, anything
/// else replaces the old value (the same rule aioshelly uses).
pub fn merge(status: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (key, value) in patch {
        match (status.get_mut(key), value) {
            (Some(Value::Object(existing)), Value::Object(update)) => merge(existing, update),
            _ => {
                status.insert(key.clone(), value.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn load(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn mini_gen4() -> (DeviceMeta, Value, Map<String, Value>) {
        let meta = DeviceMeta::parse(&load(include_str!(
            "../tests/fixtures/mini1g4/device_info.json"
        )));
        (
            meta.unwrap(),
            load(include_str!("../tests/fixtures/mini1g4/config.json")),
            object(load(include_str!("../tests/fixtures/mini1g4/status.json"))),
        )
    }

    fn plus1pm() -> (DeviceMeta, Value, Map<String, Value>) {
        let meta = DeviceMeta::parse(&load(include_str!(
            "../tests/fixtures/plus1pm/device_info.json"
        )));
        (
            meta.unwrap(),
            load(include_str!("../tests/fixtures/plus1pm/config.json")),
            object(load(include_str!("../tests/fixtures/plus1pm/status.json"))),
        )
    }

    fn summary(entities: &[EntitySpec]) -> Vec<(&str, EntityKind, &str)> {
        entities
            .iter()
            .map(|e| (e.info.id.key(), e.info.kind, e.info.name.as_str()))
            .collect()
    }

    fn state(
        entities: &[EntitySpec],
        key: &str,
        status: &Map<String, Value>,
    ) -> Option<EntityState> {
        entities
            .iter()
            .find(|e| e.info.id.key() == key)
            .unwrap_or_else(|| panic!("no entity {key}"))
            .read
            .state(status)
    }

    fn number(value: f64) -> Option<EntityState> {
        Some(EntityState::Sensor {
            value: SensorValue::Number(value),
        })
    }

    #[test]
    fn device_info_of_a_gen4_mini() {
        let (meta, ..) = mini_gen4();
        assert_eq!(
            meta,
            DeviceMeta {
                id: "shelly1minig4-aabbccddeeff".into(),
                name: "Shelly 1 Mini Gen4 [DDEEFF]".into(),
                model: Some("S4SW-001X8EU".into()),
                generation: 4,
                auth_required: false,
                renamed: false,
            }
        );
        assert_eq!(DeviceMeta::parse(&json!({"name": "no id"})), None);
        let unnamed = DeviceMeta::parse(&json!({"id": "shellyx-1", "name": null})).unwrap();
        assert_eq!(unnamed.name, "shellyx-1");
    }

    #[test]
    fn gen4_mini_entities() {
        let (meta, config, status) = mini_gen4();
        let entities = build_entities(&meta, &config, &status);
        assert_eq!(
            summary(&entities),
            [
                (
                    "input_0",
                    EntityKind::BinarySensor,
                    "Shelly 1 Mini Gen4 [DDEEFF] Input 0"
                ),
                (
                    "switch_0",
                    EntityKind::Switch,
                    "Shelly 1 Mini Gen4 [DDEEFF] Switch 0"
                ),
                (
                    "switch_0_temperature",
                    EntityKind::Sensor,
                    "Shelly 1 Mini Gen4 [DDEEFF] Switch 0 temperature"
                ),
            ]
        );
        assert_eq!(
            entities[1].info.id.as_str(),
            "shelly.shelly1minig4-aabbccddeeff.switch_0"
        );
        assert_eq!(
            entities[1].info.device.model.as_deref(),
            Some("S4SW-001X8EU")
        );
        assert_eq!(
            state(&entities, "switch_0", &status),
            Some(EntityState::Switch { on: false })
        );
        assert_eq!(
            state(&entities, "switch_0_temperature", &status),
            number(64.4)
        );
        assert_eq!(
            state(&entities, "input_0", &status),
            Some(EntityState::BinarySensor { on: false })
        );
    }

    #[test]
    fn plus1pm_uses_configured_names_and_exposes_metering() {
        let (meta, config, status) = plus1pm();
        let entities = build_entities(&meta, &config, &status);
        let keys: Vec<_> = entities.iter().map(|e| e.info.id.key()).collect();
        assert_eq!(
            keys,
            [
                "input_0",
                "switch_0",
                "switch_0_power",
                "switch_0_voltage",
                "switch_0_current",
                "switch_0_energy",
                "switch_0_temperature"
            ]
        );
        assert_eq!(entities[1].info.name, "Test Name Switch Test Name 0");
        assert_eq!(entities[2].info.unit.as_deref(), Some("W"));
        assert_eq!(entities[2].info.class.as_deref(), Some("power"));
        assert_eq!(state(&entities, "switch_0_voltage", &status), number(232.8));
        assert_eq!(
            state(&entities, "switch_0_energy", &status),
            number(110.046)
        );
    }

    #[test]
    fn a_name_from_the_config_replaces_the_devices_names() {
        let (mut meta, config, mut status) = plus1pm();
        meta.rename("Heizung");
        let name = |status: &Map<String, Value>, key: &str| {
            let entities = build_entities(&meta, &config, status);
            let entity = entities.iter().find(|e| e.info.id.key() == key).unwrap();
            assert_eq!(entity.info.device.name, "Heizung");
            entity.info.name.clone()
        };
        assert_eq!(name(&status, "switch_0"), "Heizung Switch 0");
        assert_eq!(name(&status, "switch_0_power"), "Heizung Switch 0 power");

        // With two switches their names are what tells them apart.
        status.insert("switch:1".into(), json!({"id": 1, "output": false}));
        assert_eq!(name(&status, "switch_0"), "Heizung Switch Test Name 0");
    }

    #[test]
    fn gen3_2pm_in_cover_mode() {
        let meta = DeviceMeta::parse(&json!({"id": "shelly2pmg3-aabbccddeeff", "gen": 3})).unwrap();
        let status = object(load(include_str!("../tests/fixtures/2pmg3/status.json")));
        let entities = build_entities(&meta, &json!({}), &status);
        let keys: Vec<_> = entities.iter().map(|e| e.info.id.key()).collect();
        // Both inputs report `state: null` (button mode) and are left out.
        assert_eq!(
            keys,
            [
                "cover_0",
                "cover_0_power",
                "cover_0_voltage",
                "cover_0_current",
                "cover_0_energy",
                "cover_0_temperature"
            ]
        );
        assert_eq!(
            state(&entities, "cover_0", &status),
            Some(EntityState::Cover {
                motion: CoverMotion::Open,
                position: Some(100)
            })
        );
    }

    #[test]
    fn notify_status_delta_is_merged_deeply() {
        let (meta, config, mut status) = plus1pm();
        let entities = build_entities(&meta, &config, &status);
        let delta = object(json!({
            "ts": 1707326940.5,
            "switch:0": {"id": 0, "output": true, "source": "button", "apower": 41.5,
                         "aenergy": {"total": 110.5}}
        }));
        merge(&mut status, &delta);

        assert_eq!(
            state(&entities, "switch_0", &status),
            Some(EntityState::Switch { on: true })
        );
        assert_eq!(state(&entities, "switch_0_power", &status), number(41.5));
        assert_eq!(state(&entities, "switch_0_energy", &status), number(110.5));
        // Fields the delta did not mention survive.
        assert_eq!(state(&entities, "switch_0_voltage", &status), number(232.8));
        assert_eq!(status["switch:0"]["aenergy"]["minute_ts"], 1707326934);
    }

    #[test]
    fn cover_motion_and_light_brightness() {
        let cover = Read::Cover {
            component: "cover:0".into(),
        };
        let moving = object(json!({"cover:0": {"state": "closing", "current_pos": 51}}));
        assert_eq!(
            cover.state(&moving),
            Some(EntityState::Cover {
                motion: CoverMotion::Closing,
                position: Some(51)
            })
        );
        let uncalibrated = object(json!({"cover:0": {"state": "stopped", "current_pos": null}}));
        assert_eq!(
            cover.state(&uncalibrated),
            Some(EntityState::Cover {
                motion: CoverMotion::Stopped,
                position: None
            })
        );
        assert_eq!(
            cover.state(&object(json!({"cover:0": {"state": "??"}}))),
            None
        );

        let light = Read::Light {
            component: "light:0".into(),
        };
        let dimmed = object(json!({"light:0": {"output": true, "brightness": 35}}));
        assert_eq!(
            light.state(&dimmed),
            Some(EntityState::Light {
                on: true,
                brightness: Some(35)
            })
        );
    }
}
