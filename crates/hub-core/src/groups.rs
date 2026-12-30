//! Groups of covers that the dashboard moves with one control, for example
//! all shutters of a floor. Rooms say where something is shown; a group
//! says what moves together, and a cover may be in several.

use serde::{Deserialize, Serialize};

use crate::command::ActionKind;
use crate::entity::{Entity, EntityId, EntityKind};
use crate::rooms::Pattern;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupConfig {
    pub name: String,
    /// Devices (`<adapter>.<device>`, all their covers) or single covers
    /// (`<adapter>.<device>.<key>`).
    pub members: Vec<String>,
}

#[derive(Debug, Clone)]
struct Group {
    name: String,
    members: Vec<Pattern>,
}

/// The validated groups, in config order.
#[derive(Debug, Clone, Default)]
pub struct Groups {
    groups: Vec<Group>,
}

/// One group with the covers that currently belong to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupView {
    pub name: String,
    pub entities: Vec<EntityId>,
}

impl Groups {
    pub fn new(groups: &[GroupConfig]) -> Result<Self, String> {
        let mut parsed: Vec<Group> = Vec::new();
        for group in groups {
            let name = group.name.trim();
            if name.is_empty() {
                return Err("group name must not be empty".into());
            }
            if parsed.iter().any(|g| g.name == name) {
                return Err(format!("group name {name:?} is used twice"));
            }
            if group.members.is_empty() {
                return Err(format!("group {name:?} has no members"));
            }
            let members = group
                .members
                .iter()
                .map(|raw| {
                    Pattern::parse(raw, false).map_err(|err| format!("group {name:?}: {err}"))
                })
                .collect::<Result<_, _>>()?;
            parsed.push(Group {
                name: name.to_owned(),
                members,
            });
        }
        Ok(Self { groups: parsed })
    }

    /// The covers of each group. What cannot be opened and closed is left
    /// out: a cover's device also reports its power, for example. Groups
    /// without any cover are kept, so a typo is visible.
    pub fn arrange<'a>(
        &self,
        entities: impl IntoIterator<Item = &'a Entity> + Clone,
    ) -> Vec<GroupView> {
        self.groups
            .iter()
            .map(|group| {
                let mut members: Vec<EntityId> = entities
                    .clone()
                    .into_iter()
                    .map(|entity| &entity.info)
                    .filter(|info| {
                        info.kind == EntityKind::Cover
                            && info.commands.contains(&ActionKind::Open)
                            && info.commands.contains(&ActionKind::Close)
                            && group.members.iter().any(|p| p.matches(&info.id))
                    })
                    .map(|info| info.id.clone())
                    .collect();
                members.sort();
                GroupView {
                    name: group.name.clone(),
                    entities: members,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{DeviceInfo, EntityInfo};
    use crate::store::StateStore;

    fn group(name: &str, members: &[&str]) -> GroupConfig {
        GroupConfig {
            name: name.into(),
            members: members.iter().map(|m| (*m).to_owned()).collect(),
        }
    }

    fn add(store: &StateStore, id: &str, kind: EntityKind, commands: &[ActionKind]) {
        store.upsert(EntityInfo {
            id: EntityId::parse(id).unwrap(),
            kind,
            name: id.to_owned(),
            device: DeviceInfo {
                name: "d".into(),
                manufacturer: None,
                model: None,
            },
            class: None,
            unit: None,
            commands: commands.to_vec(),
        });
    }

    #[test]
    fn a_group_holds_the_covers_its_members_name() {
        let up_and_down = [ActionKind::Open, ActionKind::Close];
        let store = StateStore::default();
        for id in [
            "shelly.a.cover_0",
            "somfy.somfy.shade_1",
            "somfy.somfy.shade_2",
        ] {
            add(&store, id, EntityKind::Cover, &up_and_down);
        }
        add(&store, "shelly.a.power", EntityKind::Sensor, &[]);
        // Cannot be moved, so it is no use in a group.
        add(&store, "shelly.a.cover_1", EntityKind::Cover, &[]);

        let groups = Groups::new(&[
            group("Upstairs", &["somfy.somfy.shade_2", "shelly.a"]),
            // In two groups at once, and named twice over.
            group("All", &["somfy.somfy", "somfy.somfy.shade_2"]),
            group("Typo", &["somfy.sofmy.shade_1"]),
        ])
        .unwrap();
        let entities = store.list();
        let views: Vec<(String, Vec<String>)> = groups
            .arrange(entities.iter().map(|e| e.as_ref()))
            .into_iter()
            .map(|view| {
                let ids = view.entities.iter().map(|id| id.to_string()).collect();
                (view.name, ids)
            })
            .collect();
        let expected = |name: &str, ids: &[&str]| {
            let ids = ids.iter().map(|id| (*id).to_owned()).collect();
            (name.to_owned(), ids)
        };
        assert_eq!(
            views,
            [
                expected("Upstairs", &["shelly.a.cover_0", "somfy.somfy.shade_2"]),
                expected("All", &["somfy.somfy.shade_1", "somfy.somfy.shade_2"]),
                expected("Typo", &[]),
            ]
        );
    }

    #[test]
    fn mistakes_are_rejected() {
        let err = |groups: &[GroupConfig]| Groups::new(groups).expect_err("should be rejected");
        assert!(err(&[group(" ", &["a.b"])]).contains("empty"));
        assert!(err(&[group("A", &[])]).contains("no members"));
        assert!(err(&[group("A", &["a.b"]), group("A", &["a.c"])]).contains("twice"));
        assert!(err(&[group("A", &["Bad Id"])]).contains("neither"));
        assert!(err(&[group("A", &["*.cover_0"])]).contains("neither"));
    }
}
