//! Typed entities: what a device exposes and the state it is in.

use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::command::ActionKind;

/// Milliseconds since the Unix epoch (UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(pub i64);

impl Timestamp {
    pub fn now() -> Self {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Self(millis)
    }

    pub fn millis(self) -> i64 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid entity id {0:?}: expected <adapter>.<device>.<key> using a-z, 0-9, '_' and '-'")]
pub struct InvalidEntityId(pub String);

/// Stable identifier `<adapter>.<device>.<key>`, e.g.
/// `z2m.0x00124b0012345678.humidity`. Built from hardware ids, never from
/// user-facing names, so renaming a device does not orphan its history.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EntityId(Arc<str>);

fn sanitize(part: &str) -> String {
    let cleaned: String = part
        .trim()
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9' | '_' | '-') => c,
            _ => '_',
        })
        .collect();
    if cleaned.is_empty() {
        "_".into()
    } else {
        cleaned
    }
}

fn valid_part(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

impl EntityId {
    /// Builds an id, lowercasing and replacing any other character with `_`.
    pub fn new(adapter: &str, device: &str, key: &str) -> Self {
        Self(
            format!(
                "{}.{}.{}",
                sanitize(adapter),
                sanitize(device),
                sanitize(key)
            )
            .into(),
        )
    }

    pub fn parse(s: &str) -> Result<Self, InvalidEntityId> {
        let mut parts = s.split('.');
        let ok =
            parts.by_ref().take(3).filter(|p| valid_part(p)).count() == 3 && parts.next().is_none();
        if ok {
            Ok(Self(s.into()))
        } else {
            Err(InvalidEntityId(s.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn part(&self, index: usize) -> &str {
        self.0.split('.').nth(index).unwrap_or_default()
    }

    pub fn adapter(&self) -> &str {
        self.part(0)
    }

    pub fn device(&self) -> &str {
        self.part(1)
    }

    pub fn key(&self) -> &str {
        self.part(2)
    }
}

impl fmt::Display for EntityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for EntityId {
    type Error = InvalidEntityId;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<EntityId> for String {
    fn from(id: EntityId) -> Self {
        id.0.as_ref().to_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Switch,
    Light,
    Sensor,
    Cover,
    BinarySensor,
    Lock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverMotion {
    Open,
    Closed,
    Opening,
    Closing,
    Stopped,
}

/// A sensor reading: a finite number or free text (e.g. an enum value).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SensorValue {
    Number(f64),
    Text(String),
}

impl SensorValue {
    /// `None` for NaN or infinity, which devices occasionally report and
    /// which neither JSON nor a history graph can represent.
    pub fn number(value: f64) -> Option<Self> {
        value.is_finite().then_some(Self::Number(value))
    }
}

/// State of an entity; the variant always matches the entity's kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntityState {
    Switch {
        on: bool,
    },
    Light {
        on: bool,
        /// Percent, 1..=100. Adapters convert from their native scale.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        brightness: Option<u8>,
    },
    Sensor {
        value: SensorValue,
    },
    Cover {
        motion: CoverMotion,
        /// Percent open, 0 = closed, 100 = fully open.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<u8>,
    },
    BinarySensor {
        on: bool,
    },
    Lock {
        locked: bool,
    },
}

impl EntityState {
    pub fn kind(&self) -> EntityKind {
        match self {
            Self::Switch { .. } => EntityKind::Switch,
            Self::Light { .. } => EntityKind::Light,
            Self::Sensor { .. } => EntityKind::Sensor,
            Self::Cover { .. } => EntityKind::Cover,
            Self::BinarySensor { .. } => EntityKind::BinarySensor,
            Self::Lock { .. } => EntityKind::Lock,
        }
    }
}

/// The physical device an entity belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// User-facing name; may change at any time.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Static description of an entity, provided by its adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityInfo {
    pub id: EntityId,
    pub kind: EntityKind,
    /// User-facing name, e.g. "Bathroom sensor humidity".
    pub name: String,
    pub device: DeviceInfo,
    /// What is measured, e.g. `temperature`, `humidity`, `power`, `battery`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// Unit of a numeric sensor, e.g. `°C`, `%`, `W`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Commands the entity accepts; empty for anything read-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<ActionKind>,
}

/// An entity as held by the state store and served by the API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    #[serde(flatten)]
    pub info: EntityInfo,
    /// `None` until the adapter has reported a first value.
    pub state: Option<EntityState>,
    /// Whether the hub currently has a working path to the device.
    pub available: bool,
    /// When state or availability last changed.
    pub last_changed: Option<Timestamp>,
    /// When the device was last heard from, changed or not.
    pub last_seen: Option<Timestamp>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn id_is_built_sanitized() {
        let id = EntityId::new("z2m", "0x00124B0012345678", "humidity");
        assert_eq!(id.as_str(), "z2m.0x00124b0012345678.humidity");
        assert_eq!(
            (id.adapter(), id.device(), id.key()),
            ("z2m", "0x00124b0012345678", "humidity")
        );
        assert_eq!(
            EntityId::new("shelly", "Shelly1PMG4-A1B2C3", "switch:0").as_str(),
            "shelly.shelly1pmg4-a1b2c3.switch_0"
        );
        assert_eq!(EntityId::new("a", "", "x.y").as_str(), "a._.x_y");
    }

    #[test]
    fn id_parse_accepts_only_three_clean_parts() {
        assert!(EntityId::parse("z2m.0x01.humidity").is_ok());
        for bad in ["", "a.b", "a.b.c.d", "a..c", "A.b.c", "a.b.c d", "a.b.c/"] {
            assert!(EntityId::parse(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(serde_json::from_value::<EntityId>(json!("nope")).is_err());
    }

    #[test]
    fn built_ids_always_parse() {
        let id = EntityId::new("Weird Adapter", "dev/ice#1", "Ünïcode");
        assert_eq!(EntityId::parse(id.as_str()).unwrap(), id);
    }

    #[test]
    fn state_json_shape() {
        let cases = [
            (
                EntityState::Switch { on: true },
                json!({"kind": "switch", "on": true}),
            ),
            (
                EntityState::Light {
                    on: true,
                    brightness: Some(40),
                },
                json!({"kind": "light", "on": true, "brightness": 40}),
            ),
            (
                EntityState::Light {
                    on: false,
                    brightness: None,
                },
                json!({"kind": "light", "on": false}),
            ),
            (
                EntityState::Sensor {
                    value: SensorValue::Number(21.5),
                },
                json!({"kind": "sensor", "value": 21.5}),
            ),
            (
                EntityState::Sensor {
                    value: SensorValue::Text("single".into()),
                },
                json!({"kind": "sensor", "value": "single"}),
            ),
            (
                EntityState::Cover {
                    motion: CoverMotion::Opening,
                    position: Some(30),
                },
                json!({"kind": "cover", "motion": "opening", "position": 30}),
            ),
            (
                EntityState::BinarySensor { on: false },
                json!({"kind": "binary_sensor", "on": false}),
            ),
            (
                EntityState::Lock { locked: true },
                json!({"kind": "lock", "locked": true}),
            ),
        ];
        for (state, expected) in cases {
            assert_eq!(serde_json::to_value(&state).unwrap(), expected);
            assert_eq!(
                serde_json::from_value::<EntityState>(expected).unwrap(),
                state
            );
        }
    }

    #[test]
    fn non_finite_numbers_are_refused() {
        assert!(SensorValue::number(f64::NAN).is_none());
        assert!(SensorValue::number(f64::INFINITY).is_none());
        assert_eq!(SensorValue::number(1.0), Some(SensorValue::Number(1.0)));
    }

    #[test]
    fn entity_json_is_flat() {
        let entity = Entity {
            info: EntityInfo {
                id: EntityId::new("z2m", "0x01", "humidity"),
                kind: EntityKind::Sensor,
                name: "Bath humidity".into(),
                device: DeviceInfo {
                    name: "Bath".into(),
                    manufacturer: Some("SONOFF".into()),
                    model: Some("SNZB-02".into()),
                },
                class: Some("humidity".into()),
                unit: Some("%".into()),
                commands: Vec::new(),
            },
            state: Some(EntityState::Sensor {
                value: SensorValue::Number(55.0),
            }),
            available: true,
            last_changed: Some(Timestamp(1000)),
            last_seen: Some(Timestamp(2000)),
        };
        let value = serde_json::to_value(&entity).unwrap();
        assert_eq!(
            value,
            json!({
                "id": "z2m.0x01.humidity",
                "kind": "sensor",
                "name": "Bath humidity",
                "device": {"name": "Bath", "manufacturer": "SONOFF", "model": "SNZB-02"},
                "class": "humidity",
                "unit": "%",
                "state": {"kind": "sensor", "value": 55.0},
                "available": true,
                "last_changed": 1000,
                "last_seen": 2000
            })
        );
        assert_eq!(serde_json::from_value::<Entity>(value).unwrap(), entity);
    }
}
