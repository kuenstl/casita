//! Rooms: how the dashboard groups entities. Pure layout, no behaviour.

use serde::{Deserialize, Serialize};

use crate::entity::{Entity, EntityId};

/// Name of the group for everything no room claims.
pub const OTHER: &str = "Other";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomConfig {
    pub name: String,
    /// Devices (`<adapter>.<device>`) or single entities
    /// (`<adapter>.<device>.<key>`).
    #[serde(default)]
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DashboardConfig {
    /// Entities kept off the dashboard: a device, an entity, or `*.<key>`
    /// for one key on every device (e.g. `*.linkquality`).
    #[serde(default)]
    pub hidden: Vec<String>,
}

/// Names a device, one entity, or one key on every device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    Device(String),
    Entity(String),
    /// `*.<key>`: this key on any device.
    Key(String),
}

impl Pattern {
    /// `allow_key` permits the `*.<key>` form.
    pub fn parse(raw: &str, allow_key: bool) -> Result<Self, String> {
        let valid = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
        };
        let parts: Vec<&str> = raw.split('.').collect();
        match parts.as_slice() {
            ["*", key] if allow_key && valid(key) => Ok(Self::Key((*key).to_owned())),
            [adapter, device] if valid(adapter) && valid(device) => {
                Ok(Self::Device(raw.to_owned()))
            }
            [a, b, c] if valid(a) && valid(b) && valid(c) => Ok(Self::Entity(raw.to_owned())),
            _ => Err(format!(
                "{raw:?} is neither a device (<adapter>.<device>) nor an entity \
                 (<adapter>.<device>.<key>){}",
                if allow_key { " nor *.<key>" } else { "" }
            )),
        }
    }

    pub fn matches(&self, id: &EntityId) -> bool {
        match self {
            Self::Entity(entity) => id.as_str() == entity,
            Self::Device(device) => id
                .as_str()
                .strip_prefix(device.as_str())
                .is_some_and(|rest| rest.starts_with('.')),
            Self::Key(key) => id.key() == key,
        }
    }
}

#[derive(Debug, Clone)]
struct Room {
    name: String,
    members: Vec<Pattern>,
}

/// The validated room layout.
#[derive(Debug, Clone, Default)]
pub struct Rooms {
    rooms: Vec<Room>,
    hidden: Vec<Pattern>,
}

/// One room with the entities currently in it, as the dashboard shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoomView {
    pub name: String,
    pub entities: Vec<EntityId>,
}

impl Rooms {
    pub fn new(rooms: &[RoomConfig], dashboard: &DashboardConfig) -> Result<Self, String> {
        let mut parsed: Vec<Room> = Vec::new();
        for room in rooms {
            let name = room.name.trim();
            if name.is_empty() {
                return Err("room name must not be empty".into());
            }
            if name == OTHER || parsed.iter().any(|r| r.name == name) {
                return Err(format!("room name {name:?} is used twice or reserved"));
            }
            let mut members = Vec::new();
            for raw in &room.members {
                let pattern =
                    Pattern::parse(raw, false).map_err(|err| format!("room {name:?}: {err}"))?;
                let taken = parsed
                    .iter()
                    .find(|r| r.members.contains(&pattern))
                    .map(|r| r.name.as_str())
                    .or_else(|| members.contains(&pattern).then_some(name));
                if let Some(other) = taken {
                    return Err(format!(
                        "room {name:?}: {raw:?} is already a member of room {other:?}"
                    ));
                }
                members.push(pattern);
            }
            parsed.push(Room {
                name: name.to_owned(),
                members,
            });
        }
        let hidden = dashboard
            .hidden
            .iter()
            .map(|raw| Pattern::parse(raw, true).map_err(|err| format!("dashboard.hidden: {err}")))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            rooms: parsed,
            hidden,
        })
    }

    pub fn is_hidden(&self, id: &EntityId) -> bool {
        self.hidden.iter().any(|p| p.matches(id))
    }

    /// Index of the room an entity belongs to. Naming the entity itself
    /// wins over naming its device.
    fn room_of(&self, id: &EntityId) -> Option<usize> {
        let find = |exact: bool| {
            self.rooms.iter().position(|room| {
                room.members
                    .iter()
                    .any(|p| matches!(p, Pattern::Entity(_)) == exact && p.matches(id))
            })
        };
        find(true).or_else(|| find(false))
    }

    /// Sorts entities into rooms, in config order, the unassigned ones last
    /// under [`OTHER`]. Hidden entities and empty groups are left out, except
    /// that configured rooms always show so a typo is visible.
    pub fn arrange<'a>(&self, entities: impl IntoIterator<Item = &'a Entity>) -> Vec<RoomView> {
        let mut views: Vec<RoomView> = self
            .rooms
            .iter()
            .map(|room| RoomView {
                name: room.name.clone(),
                entities: Vec::new(),
            })
            .collect();
        let mut other = Vec::new();
        for entity in entities {
            let id = &entity.info.id;
            if self.is_hidden(id) {
                continue;
            }
            match self.room_of(id) {
                Some(index) => views[index].entities.push(id.clone()),
                None => other.push(id.clone()),
            }
        }
        if !other.is_empty() {
            views.push(RoomView {
                name: OTHER.to_owned(),
                entities: other,
            });
        }
        for view in &mut views {
            view.entities.sort();
        }
        views
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{DeviceInfo, EntityInfo, EntityKind};
    use crate::store::StateStore;

    fn room(name: &str, members: &[&str]) -> RoomConfig {
        RoomConfig {
            name: name.into(),
            members: members.iter().map(|m| (*m).to_owned()).collect(),
        }
    }

    fn hidden(patterns: &[&str]) -> DashboardConfig {
        DashboardConfig {
            hidden: patterns.iter().map(|m| (*m).to_owned()).collect(),
        }
    }

    fn store(ids: &[&str]) -> StateStore {
        let store = StateStore::default();
        for id in ids {
            store.upsert(EntityInfo {
                id: EntityId::parse(id).unwrap(),
                kind: EntityKind::Sensor,
                name: (*id).to_owned(),
                device: DeviceInfo {
                    name: "d".into(),
                    manufacturer: None,
                    model: None,
                },
                class: None,
                unit: None,
                commands: Vec::new(),
            });
        }
        store
    }

    fn arranged(rooms: &Rooms, ids: &[&str]) -> Vec<(String, Vec<String>)> {
        let entities = store(ids).list();
        rooms
            .arrange(entities.iter().map(|e| e.as_ref()))
            .into_iter()
            .map(|view| {
                let ids = view.entities.iter().map(|id| id.to_string()).collect();
                (view.name, ids)
            })
            .collect()
    }

    #[test]
    fn entities_are_sorted_into_rooms() {
        let rooms = Rooms::new(
            &[
                room("Bath", &["z2m.0x01", "shelly.plug.switch_0"]),
                room("Hall", &["z2m.0x01.battery"]),
                room("Empty", &[]),
            ],
            &hidden(&["*.linkquality", "shelly.plug.temperature"]),
        )
        .unwrap();
        let views = arranged(
            &rooms,
            &[
                "z2m.0x01.humidity",
                "z2m.0x01.battery",
                "z2m.0x01.linkquality",
                "z2m.0x011.humidity",
                "shelly.plug.switch_0",
                "shelly.plug.power",
                "shelly.plug.temperature",
            ],
        );
        assert_eq!(
            views,
            vec![
                (
                    "Bath".to_owned(),
                    vec![
                        "shelly.plug.switch_0".to_owned(),
                        "z2m.0x01.humidity".to_owned()
                    ]
                ),
                ("Hall".to_owned(), vec!["z2m.0x01.battery".to_owned()]),
                ("Empty".to_owned(), vec![]),
                (
                    "Other".to_owned(),
                    vec![
                        "shelly.plug.power".to_owned(),
                        "z2m.0x011.humidity".to_owned()
                    ]
                ),
            ]
        );
    }

    #[test]
    fn without_rooms_everything_is_other() {
        let views = arranged(&Rooms::default(), &["z2m.0x01.humidity"]);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].0, OTHER);
        assert!(arranged(&Rooms::default(), &[]).is_empty());
    }

    #[test]
    fn mistakes_are_rejected() {
        let err = |rooms: &[RoomConfig], dash: &DashboardConfig| {
            Rooms::new(rooms, dash).expect_err("should be rejected")
        };
        let none = DashboardConfig::default();
        assert!(err(&[room(" ", &[])], &none).contains("empty"));
        assert!(err(&[room("A", &[]), room("A", &[])], &none).contains("twice"));
        assert!(err(&[room("Other", &[])], &none).contains("reserved"));
        assert!(err(&[room("A", &["Bad Id"])], &none).contains("neither"));
        assert!(err(&[room("A", &["*.battery"])], &none).contains("neither"));
        assert!(err(&[room("A", &["a.b"]), room("B", &["a.b"])], &none).contains("already"));
        assert!(err(&[room("A", &["a.b", "a.b"])], &none).contains("already"));
        assert!(err(&[], &hidden(&["a"])).contains("dashboard.hidden"));
    }
}
