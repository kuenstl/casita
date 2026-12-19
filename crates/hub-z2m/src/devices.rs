//! Turns `bridge/devices` into entity descriptions and value extractors.
//!
//! Format reference: Zigbee2MQTT docs, "MQTT topics and messages" and
//! "Exposes".

use hub_core::command::{Action, ActionKind};
use hub_core::entity::{
    CoverMotion, DeviceInfo, EntityId, EntityInfo, EntityKind, EntityState, SensorValue,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::ADAPTER;

/// Expose `access` bit: the property appears in published state.
const ACCESS_STATE: u8 = 0b001;
/// Expose `access` bit: the property can be written with `/set`.
const ACCESS_SET: u8 = 0b010;

#[derive(Debug, Deserialize)]
struct RawDevice {
    ieee_address: String,
    #[serde(rename = "type")]
    kind: String,
    friendly_name: String,
    #[serde(default)]
    disabled: bool,
    definition: Option<RawDefinition>,
}

#[derive(Debug, Deserialize)]
struct RawDefinition {
    model: Option<String>,
    vendor: Option<String>,
    #[serde(default)]
    exposes: Vec<RawExpose>,
}

#[derive(Debug, Default, Deserialize)]
struct RawExpose {
    #[serde(rename = "type")]
    kind: String,
    name: Option<String>,
    label: Option<String>,
    property: Option<String>,
    #[serde(default)]
    access: u8,
    unit: Option<String>,
    category: Option<String>,
    endpoint: Option<String>,
    value_on: Option<Value>,
    value_off: Option<Value>,
    value_max: Option<f64>,
    #[serde(default)]
    features: Vec<RawExpose>,
}

/// How to read one entity's state out of a device's state message.
#[derive(Debug, Clone, PartialEq)]
pub enum Extract {
    Switch {
        property: String,
        on: Value,
        off: Value,
    },
    Light {
        property: String,
        on: Value,
        off: Value,
        /// Brightness property and the raw value that means 100 %.
        brightness: Option<(String, f64)>,
    },
    BinarySensor {
        property: String,
        on: Value,
        off: Value,
    },
    Number {
        property: String,
    },
    Text {
        property: String,
    },
    Cover {
        state: Option<String>,
        position: Option<String>,
    },
}

/// How to command one entity through the device's `/set` topic.
#[derive(Debug, Clone, PartialEq)]
pub enum Write {
    OnOff {
        property: String,
        on: Value,
        off: Value,
        /// Zigbee2MQTT's switch and light exposes also take `TOGGLE`.
        toggle: bool,
    },
    Cover {
        state: Option<String>,
        position: Option<String>,
    },
}

impl Write {
    /// The commands this entity accepts.
    pub fn commands(&self) -> Vec<ActionKind> {
        match self {
            Self::OnOff { toggle, .. } => {
                let mut commands = vec![ActionKind::TurnOn, ActionKind::TurnOff];
                if *toggle {
                    commands.push(ActionKind::Toggle);
                }
                commands
            }
            Self::Cover { state, position } => {
                let mut commands = Vec::new();
                if state.is_some() {
                    commands.extend([ActionKind::Open, ActionKind::Close, ActionKind::Stop]);
                }
                if position.is_some() {
                    commands.push(ActionKind::SetPosition);
                }
                commands
            }
        }
    }

    /// The JSON to publish to `<device>/set`, or `None` if the entity has
    /// no such command.
    pub fn payload(&self, action: Action) -> Option<Value> {
        let (property, value) = match (self, action) {
            (Self::OnOff { property, on, .. }, Action::TurnOn) => (property, on.clone()),
            (Self::OnOff { property, off, .. }, Action::TurnOff) => (property, off.clone()),
            (
                Self::OnOff {
                    property,
                    toggle: true,
                    ..
                },
                Action::Toggle,
            ) => (property, json!("TOGGLE")),
            (
                Self::Cover {
                    state: Some(state), ..
                },
                Action::Open | Action::Close | Action::Stop,
            ) => {
                let word = match action {
                    Action::Open => "OPEN",
                    Action::Close => "CLOSE",
                    _ => "STOP",
                };
                (state, json!(word))
            }
            (
                Self::Cover {
                    position: Some(position),
                    ..
                },
                Action::SetPosition { position: percent },
            ) => (position, json!(percent)),
            _ => return None,
        };
        let mut payload = Map::new();
        payload.insert(property.clone(), value);
        Some(Value::Object(payload))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EntitySpec {
    pub info: EntityInfo,
    pub extract: Extract,
    /// `None` for anything that cannot be commanded.
    pub write: Option<Write>,
}

/// A usable Zigbee device and the entities it provides.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub ieee_address: String,
    pub friendly_name: String,
    pub entities: Vec<EntitySpec>,
}

fn binary(value: &Value, on: &Value, off: &Value) -> Option<bool> {
    if value == on {
        Some(true)
    } else if value == off {
        Some(false)
    } else {
        None
    }
}

fn percent(raw: f64, max: f64) -> u8 {
    (raw / max * 100.0).round().clamp(0.0, 100.0) as u8
}

impl Extract {
    /// The entity's state according to a state message, or `None` if the
    /// message does not mention it (Zigbee2MQTT may publish partial state).
    pub fn state(&self, payload: &Map<String, Value>) -> Option<EntityState> {
        match self {
            Self::Switch { property, on, off } => {
                let on = binary(payload.get(property)?, on, off)?;
                Some(EntityState::Switch { on })
            }
            Self::BinarySensor { property, on, off } => {
                let on = binary(payload.get(property)?, on, off)?;
                Some(EntityState::BinarySensor { on })
            }
            Self::Light {
                property,
                on,
                off,
                brightness,
            } => {
                let on = binary(payload.get(property)?, on, off)?;
                let brightness = brightness.as_ref().and_then(|(property, max)| {
                    let raw = payload.get(property)?.as_f64()?;
                    // A lit lamp is never shown as 0 %.
                    Some(percent(raw, *max).max(1))
                });
                Some(EntityState::Light { on, brightness })
            }
            Self::Number { property } => {
                let value = SensorValue::number(payload.get(property)?.as_f64()?)?;
                Some(EntityState::Sensor { value })
            }
            Self::Text { property } => {
                let value = match payload.get(property)? {
                    Value::String(text) if !text.is_empty() => text.clone(),
                    Value::Bool(flag) => flag.to_string(),
                    Value::Number(number) => number.to_string(),
                    _ => return None,
                };
                Some(EntityState::Sensor {
                    value: SensorValue::Text(value),
                })
            }
            Self::Cover { state, position } => {
                let position = position
                    .as_ref()
                    .and_then(|p| payload.get(p)?.as_f64())
                    .map(|raw| percent(raw, 100.0));
                let reported = state.as_ref().and_then(|s| payload.get(s)?.as_str());
                let motion = match (reported, position) {
                    (Some("STOP"), _) => CoverMotion::Stopped,
                    (_, Some(0)) | (Some("CLOSE"), None) => CoverMotion::Closed,
                    (_, Some(_)) | (Some("OPEN"), None) => CoverMotion::Open,
                    _ => return None,
                };
                Some(EntityState::Cover { motion, position })
            }
        }
    }
}

struct Builder<'a> {
    device: &'a RawDevice,
    info: DeviceInfo,
    entities: Vec<EntitySpec>,
}

impl Builder<'_> {
    fn push(
        &mut self,
        key: &str,
        kind: EntityKind,
        label: &str,
        class: Option<&str>,
        unit: Option<&str>,
        extract: Extract,
    ) {
        self.push_writable(key, kind, label, class, unit, extract, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn push_writable(
        &mut self,
        key: &str,
        kind: EntityKind,
        label: &str,
        class: Option<&str>,
        unit: Option<&str>,
        extract: Extract,
        write: Option<Write>,
    ) {
        let id = EntityId::new(ADAPTER, &self.device.ieee_address, key);
        if self.entities.iter().any(|e| e.info.id == id) {
            return;
        }
        self.entities.push(EntitySpec {
            info: EntityInfo {
                id,
                kind,
                name: format!("{} {}", self.device.friendly_name, label),
                device: self.info.clone(),
                class: class.map(str::to_owned),
                unit: unit.map(str::to_owned),
                commands: write.as_ref().map(Write::commands).unwrap_or_default(),
            },
            extract,
            write,
        });
    }

    fn expose(&mut self, expose: &RawExpose) {
        match expose.kind.as_str() {
            "switch" => self.switch_like(expose, EntityKind::Switch),
            "light" => self.switch_like(expose, EntityKind::Light),
            "cover" => self.cover(expose),
            "binary" | "numeric" | "enum" | "text" => self.generic(expose),
            // climate, lock, fan, composite, list: not mirrored yet.
            _ => {}
        }
    }

    fn feature<'e>(expose: &'e RawExpose, name: &str) -> Option<(&'e RawExpose, &'e str)> {
        let feature = expose
            .features
            .iter()
            .find(|f| f.name.as_deref() == Some(name))?;
        Some((feature, feature.property.as_deref()?))
    }

    fn suffix(expose: &RawExpose) -> String {
        match &expose.endpoint {
            Some(endpoint) => format!(" {endpoint}"),
            None => String::new(),
        }
    }

    fn switch_like(&mut self, expose: &RawExpose, kind: EntityKind) {
        let Some((state, property)) = Self::feature(expose, "state") else {
            return;
        };
        let (Some(on), Some(off)) = (state.value_on.clone(), state.value_off.clone()) else {
            return;
        };
        let property = property.to_owned();
        let suffix = Self::suffix(expose);
        let write = (state.access & ACCESS_SET != 0).then(|| Write::OnOff {
            property: property.clone(),
            on: on.clone(),
            off: off.clone(),
            toggle: true,
        });
        if kind == EntityKind::Light {
            let brightness = Self::feature(expose, "brightness").map(|(f, p)| {
                (
                    p.to_owned(),
                    f.value_max.filter(|m| *m > 0.0).unwrap_or(254.0),
                )
            });
            let extract = Extract::Light {
                property: property.clone(),
                on,
                off,
                brightness,
            };
            let label = format!("Light{suffix}");
            self.push_writable(&property, kind, &label, None, None, extract, write);
        } else {
            let extract = Extract::Switch {
                property: property.clone(),
                on,
                off,
            };
            let label = format!("Switch{suffix}");
            self.push_writable(&property, kind, &label, None, None, extract, write);
        }
    }

    fn cover(&mut self, expose: &RawExpose) {
        let settable = |name: &str| {
            Self::feature(expose, name)
                .filter(|(feature, _)| feature.access & ACCESS_SET != 0)
                .map(|(_, property)| property.to_owned())
        };
        let write = Some(Write::Cover {
            state: settable("state"),
            position: settable("position"),
        })
        .filter(|write| !write.commands().is_empty());
        let state = Self::feature(expose, "state").map(|(_, p)| p.to_owned());
        let position = Self::feature(expose, "position").map(|(_, p)| p.to_owned());
        if state.is_none() && position.is_none() {
            return;
        }
        let key = match &expose.endpoint {
            Some(endpoint) => format!("cover_{endpoint}"),
            None => "cover".to_owned(),
        };
        let label = format!("Cover{}", Self::suffix(expose));
        let extract = Extract::Cover { state, position };
        self.push_writable(&key, EntityKind::Cover, &label, None, None, extract, write);
    }

    fn generic(&mut self, expose: &RawExpose) {
        let (Some(name), Some(property)) = (expose.name.as_deref(), expose.property.as_deref())
        else {
            return;
        };
        // Device settings (calibration, power-on behaviour, ...) are not state.
        if expose.category.as_deref() == Some("config") || expose.access & ACCESS_STATE == 0 {
            return;
        }
        let settable = expose.access & ACCESS_SET != 0;
        let label = expose.label.as_deref().unwrap_or(name);
        let property = property.to_owned();
        match expose.kind.as_str() {
            "binary" => {
                let (Some(on), Some(off)) = (expose.value_on.clone(), expose.value_off.clone())
                else {
                    return;
                };
                if settable {
                    let write = Write::OnOff {
                        property: property.clone(),
                        on: on.clone(),
                        off: off.clone(),
                        toggle: false,
                    };
                    let extract = Extract::Switch {
                        property: property.clone(),
                        on,
                        off,
                    };
                    self.push_writable(
                        &property,
                        EntityKind::Switch,
                        label,
                        Some(name),
                        None,
                        extract,
                        Some(write),
                    );
                } else {
                    let extract = Extract::BinarySensor {
                        property: property.clone(),
                        on,
                        off,
                    };
                    let kind = EntityKind::BinarySensor;
                    self.push(&property, kind, label, Some(name), None, extract);
                }
            }
            // Writable numbers and enums are settings even when not marked so.
            _ if settable => {}
            "numeric" => {
                let extract = Extract::Number {
                    property: property.clone(),
                };
                let unit = expose.unit.as_deref();
                self.push(
                    &property,
                    EntityKind::Sensor,
                    label,
                    Some(name),
                    unit,
                    extract,
                );
            }
            _ => {
                let extract = Extract::Text {
                    property: property.clone(),
                };
                self.push(
                    &property,
                    EntityKind::Sensor,
                    label,
                    Some(name),
                    None,
                    extract,
                );
            }
        }
    }
}

/// Parses a `bridge/devices` payload. The coordinator, disabled devices and
/// devices Zigbee2MQTT does not support (no definition) are left out.
pub fn parse_devices(payload: &[u8]) -> Result<Vec<Device>, serde_json::Error> {
    let raw: Vec<RawDevice> = serde_json::from_slice(payload)?;
    let devices = raw
        .iter()
        .filter(|device| device.kind != "Coordinator" && !device.disabled)
        .filter_map(|device| {
            let definition = device.definition.as_ref()?;
            let mut builder = Builder {
                device,
                info: DeviceInfo {
                    name: device.friendly_name.clone(),
                    manufacturer: definition.vendor.clone(),
                    model: definition.model.clone(),
                },
                entities: Vec::new(),
            };
            for expose in &definition.exposes {
                builder.expose(expose);
            }
            Some(Device {
                ieee_address: device.ieee_address.clone(),
                friendly_name: device.friendly_name.clone(),
                entities: builder.entities,
            })
        })
        .collect();
    Ok(devices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DEVICES: &[u8] = include_bytes!("../tests/fixtures/bridge_devices.json");

    fn devices() -> Vec<Device> {
        parse_devices(DEVICES).unwrap()
    }

    fn device(name: &str) -> Device {
        devices()
            .into_iter()
            .find(|d| d.friendly_name == name)
            .unwrap_or_else(|| panic!("no device {name}"))
    }

    fn keys(device: &Device) -> Vec<&str> {
        device.entities.iter().map(|e| e.info.id.key()).collect()
    }

    fn state_of(device: &Device, key: &str, payload: Value) -> Option<EntityState> {
        let spec = device
            .entities
            .iter()
            .find(|e| e.info.id.key() == key)
            .unwrap_or_else(|| panic!("no entity {key}"));
        spec.extract.state(payload.as_object().unwrap())
    }

    fn number(value: f64) -> Option<EntityState> {
        Some(EntityState::Sensor {
            value: SensorValue::Number(value),
        })
    }

    #[test]
    fn skips_coordinator_unsupported_and_disabled() {
        let names: Vec<_> = devices().into_iter().map(|d| d.friendly_name).collect();
        assert_eq!(
            names,
            [
                "bathroom",
                "bedroom/sensor",
                "kitchen plug",
                "hall bulb",
                "front door",
                "living blind",
                "wall switch"
            ]
        );
    }

    #[test]
    fn sonoff_sensor_exposes_readings_but_not_settings() {
        let bathroom = device("bathroom");
        assert_eq!(
            keys(&bathroom),
            ["battery", "temperature", "humidity", "linkquality"]
        );

        let humidity = &bathroom.entities[2].info;
        assert_eq!(humidity.id.as_str(), "z2m.0x00124b002f8a11d2.humidity");
        assert_eq!(humidity.kind, EntityKind::Sensor);
        assert_eq!(humidity.name, "bathroom Humidity");
        assert_eq!(humidity.unit.as_deref(), Some("%"));
        assert_eq!(humidity.class.as_deref(), Some("humidity"));
        assert_eq!(humidity.device.manufacturer.as_deref(), Some("SONOFF"));
        assert_eq!(humidity.device.model.as_deref(), Some("SNZB-02D"));

        let payload = json!({"battery": 100, "humidity": 56.3, "temperature": 21.4,
            "linkquality": 180, "comfort_humidity_max": 60, "temperature_units": "celsius"});
        assert_eq!(
            state_of(&bathroom, "humidity", payload.clone()),
            number(56.3)
        );
        assert_eq!(
            state_of(&bathroom, "temperature", payload.clone()),
            number(21.4)
        );
        assert_eq!(state_of(&bathroom, "battery", payload), number(100.0));
    }

    #[test]
    fn partial_and_odd_payloads_only_update_what_they_mention() {
        let bathroom = device("bathroom");
        assert_eq!(
            state_of(&bathroom, "humidity", json!({"temperature": 20})),
            None
        );
        assert_eq!(
            state_of(&bathroom, "humidity", json!({"humidity": null})),
            None
        );
        assert_eq!(
            state_of(&bathroom, "humidity", json!({"humidity": "wet"})),
            None
        );
    }

    #[test]
    fn plug_is_a_switch_with_power_sensors() {
        let plug = device("kitchen plug");
        assert_eq!(keys(&plug), ["state", "power", "energy", "linkquality"]);
        assert_eq!(plug.entities[0].info.kind, EntityKind::Switch);
        assert_eq!(
            state_of(&plug, "state", json!({"state": "ON", "power": 12.5})),
            Some(EntityState::Switch { on: true })
        );
        assert_eq!(
            state_of(&plug, "state", json!({"state": "OFF"})),
            Some(EntityState::Switch { on: false })
        );
        assert_eq!(state_of(&plug, "state", json!({"state": "TOGGLE"})), None);
        assert_eq!(plug.entities[1].info.unit.as_deref(), Some("W"));
    }

    #[test]
    fn bulb_brightness_becomes_percent() {
        let bulb = device("hall bulb");
        assert_eq!(keys(&bulb), ["state", "linkquality"]);
        assert_eq!(bulb.entities[0].info.kind, EntityKind::Light);
        let light = |payload| state_of(&bulb, "state", payload);
        assert_eq!(
            light(json!({"state": "ON", "brightness": 254})),
            Some(EntityState::Light {
                on: true,
                brightness: Some(100)
            })
        );
        assert_eq!(
            light(json!({"state": "ON", "brightness": 127})),
            Some(EntityState::Light {
                on: true,
                brightness: Some(50)
            })
        );
        assert_eq!(
            light(json!({"state": "ON", "brightness": 1})),
            Some(EntityState::Light {
                on: true,
                brightness: Some(1)
            })
        );
        assert_eq!(
            light(json!({"state": "OFF"})),
            Some(EntityState::Light {
                on: false,
                brightness: None
            })
        );
    }

    #[test]
    fn contact_sensor_uses_documented_on_off_values() {
        let door = device("front door");
        assert_eq!(
            keys(&door),
            ["contact", "battery_low", "battery", "linkquality"]
        );
        assert_eq!(door.entities[0].info.kind, EntityKind::BinarySensor);
        // For `contact`, Zigbee2MQTT's value_on is `false` (= open).
        assert_eq!(
            state_of(&door, "contact", json!({"contact": false})),
            Some(EntityState::BinarySensor { on: true })
        );
        assert_eq!(
            state_of(&door, "contact", json!({"contact": true})),
            Some(EntityState::BinarySensor { on: false })
        );
    }

    #[test]
    fn cover_state_and_position() {
        let blind = device("living blind");
        assert_eq!(keys(&blind), ["cover", "linkquality"]);
        let cover = |payload| state_of(&blind, "cover", payload);
        assert_eq!(
            cover(json!({"state": "OPEN", "position": 70})),
            Some(EntityState::Cover {
                motion: CoverMotion::Open,
                position: Some(70)
            })
        );
        assert_eq!(
            cover(json!({"position": 0})),
            Some(EntityState::Cover {
                motion: CoverMotion::Closed,
                position: Some(0)
            })
        );
        assert_eq!(
            cover(json!({"state": "STOP", "position": 40})),
            Some(EntityState::Cover {
                motion: CoverMotion::Stopped,
                position: Some(40)
            })
        );
        assert_eq!(
            cover(json!({"state": "CLOSE"})),
            Some(EntityState::Cover {
                motion: CoverMotion::Closed,
                position: None
            })
        );
        assert_eq!(cover(json!({"linkquality": 3})), None);
    }

    #[test]
    fn multi_endpoint_switch_and_action_text() {
        let wall = device("wall switch");
        assert_eq!(
            keys(&wall),
            ["state_l1", "state_l2", "action", "linkquality"]
        );
        assert_eq!(wall.entities[0].info.name, "wall switch Switch l1");
        assert_eq!(
            state_of(
                &wall,
                "state_l2",
                json!({"state_l1": "ON", "state_l2": "OFF"})
            ),
            Some(EntityState::Switch { on: false })
        );
        assert_eq!(
            state_of(&wall, "action", json!({"action": "single_l1"})),
            Some(EntityState::Sensor {
                value: SensorValue::Text("single_l1".into())
            })
        );
        assert_eq!(state_of(&wall, "action", json!({"action": ""})), None);
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        assert!(parse_devices(b"not json").is_err());
        assert!(parse_devices(b"{}").is_err());
        assert_eq!(parse_devices(b"[]").unwrap(), []);
    }

    #[test]
    fn commands_follow_the_set_access_bit() {
        let devices = parse_devices(DEVICES).unwrap();
        let spec = |id: &str| {
            devices
                .iter()
                .flat_map(|d| &d.entities)
                .find(|e| e.info.id.as_str() == id)
                .unwrap_or_else(|| panic!("no entity {id}"))
        };
        let plug = spec("z2m.0x00158d00018255df.state");
        assert_eq!(plug.info.commands, ActionKind::SWITCH);
        let write = plug.write.as_ref().unwrap();
        assert_eq!(
            write.payload(Action::TurnOff),
            Some(json!({"state": "OFF"}))
        );
        assert_eq!(write.payload(Action::Open), None);

        let blind = spec("z2m.0xa4c138f06a1b2c3d.cover");
        assert_eq!(
            blind.info.commands,
            [
                ActionKind::Open,
                ActionKind::Close,
                ActionKind::Stop,
                ActionKind::SetPosition
            ]
        );
        let write = blind.write.as_ref().unwrap();
        assert_eq!(write.payload(Action::Stop), Some(json!({"state": "STOP"})));
        assert_eq!(
            write.payload(Action::SetPosition { position: 5 }),
            Some(json!({"position": 5}))
        );

        // Sensors expose nothing settable.
        let humidity = spec("z2m.0x00124b002f8a11d2.humidity");
        assert!(humidity.info.commands.is_empty() && humidity.write.is_none());
    }
}
