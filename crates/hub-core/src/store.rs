//! In-memory registry of entities plus the event bus that reports changes.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use serde::Serialize;
use tokio::sync::broadcast;

use crate::entity::{Entity, EntityId, EntityInfo, EntityKind, EntityState, Timestamp};

/// What happened to an entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// The entity is new to the store.
    Added,
    /// Name or other metadata changed; state did not.
    Info,
    /// The state value changed (availability may have changed with it).
    State,
    /// Only availability changed.
    Availability,
}

/// Published on the bus after the store has been updated.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The entity as it is after the change.
    Changed {
        change: Change,
        entity: Arc<Entity>,
    },
    Removed {
        id: EntityId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("unknown entity {0}")]
    UnknownEntity(EntityId),
    #[error("entity {id} is a {expected:?} but got a {got:?} state")]
    KindMismatch {
        id: EntityId,
        expected: EntityKind,
        got: EntityKind,
    },
}

type Entities = BTreeMap<EntityId, Arc<Entity>>;

/// Shared state of the hub. Cheap to clone; all clones see the same data.
///
/// Events are sent while the write lock is held, so subscribers observe
/// changes in exactly the order they were applied.
#[derive(Debug, Clone)]
pub struct StateStore {
    entities: Arc<RwLock<Entities>>,
    bus: broadcast::Sender<Event>,
}

impl Default for StateStore {
    fn default() -> Self {
        Self::new(1024)
    }
}

impl StateStore {
    /// `bus_capacity` is how many events a slow subscriber may fall behind
    /// before it is told it lagged and has to resync from a snapshot.
    pub fn new(bus_capacity: usize) -> Self {
        let (bus, _) = broadcast::channel(bus_capacity);
        Self {
            entities: Arc::default(),
            bus,
        }
    }

    // A panic while holding the lock cannot leave the map half-updated
    // (every mutation is a single insert/remove), so poisoning is ignored.
    fn read(&self) -> RwLockReadGuard<'_, Entities> {
        self.entities.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Entities> {
        self.entities.write().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self, change: Change, entity: &Arc<Entity>) {
        // An error only means nobody is subscribed right now.
        let _ = self.bus.send(Event::Changed {
            change,
            entity: Arc::clone(entity),
        });
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.bus.subscribe()
    }

    /// A consistent snapshot plus a receiver for everything after it.
    pub fn snapshot_and_subscribe(&self) -> (Vec<Arc<Entity>>, broadcast::Receiver<Event>) {
        let entities = self.read();
        (entities.values().cloned().collect(), self.bus.subscribe())
    }

    pub fn get(&self, id: &EntityId) -> Option<Arc<Entity>> {
        self.read().get(id).cloned()
    }

    /// All entities, ordered by id.
    pub fn list(&self) -> Vec<Arc<Entity>> {
        self.read().values().cloned().collect()
    }

    /// Registers an entity or updates its metadata. State, availability and
    /// timestamps of an existing entity are kept, unless its kind changed.
    pub fn upsert(&self, info: EntityInfo) {
        let mut entities = self.write();
        let (change, entity) = match entities.get(&info.id) {
            Some(existing) if existing.info == info => return,
            Some(existing) => {
                let mut entity = Entity::clone(existing);
                if entity.info.kind != info.kind {
                    entity.state = None;
                }
                entity.info = info;
                (Change::Info, entity)
            }
            None => (
                Change::Added,
                Entity {
                    info,
                    state: None,
                    available: false,
                    last_changed: None,
                    last_seen: None,
                },
            ),
        };
        let entity = Arc::new(entity);
        entities.insert(entity.info.id.clone(), Arc::clone(&entity));
        self.publish(change, &entity);
    }

    /// Puts back an entity loaded from persistent storage at startup. It is
    /// marked unavailable until its adapter confirms it. Does nothing if the
    /// entity is already known.
    pub fn restore(&self, mut entity: Entity) {
        let mut entities = self.write();
        if entities.contains_key(&entity.info.id) {
            return;
        }
        entity.available = false;
        if entity
            .state
            .as_ref()
            .is_some_and(|s| s.kind() != entity.info.kind)
        {
            entity.state = None;
        }
        let entity = Arc::new(entity);
        entities.insert(entity.info.id.clone(), Arc::clone(&entity));
        self.publish(Change::Added, &entity);
    }

    pub fn remove(&self, id: &EntityId) -> bool {
        let mut entities = self.write();
        let removed = entities.remove(id).is_some();
        if removed {
            let _ = self.bus.send(Event::Removed { id: id.clone() });
        }
        removed
    }

    /// Records a state report from a device, which also proves the device is
    /// reachable. Returns whether anything changed (and an event was sent).
    pub fn set_state(
        &self,
        id: &EntityId,
        state: EntityState,
        at: Timestamp,
    ) -> Result<bool, StoreError> {
        let mut entities = self.write();
        let existing = entities
            .get(id)
            .ok_or_else(|| StoreError::UnknownEntity(id.clone()))?;
        if state.kind() != existing.info.kind {
            return Err(StoreError::KindMismatch {
                id: id.clone(),
                expected: existing.info.kind,
                got: state.kind(),
            });
        }
        let state_changed = existing.state.as_ref() != Some(&state);
        let change = match (state_changed, existing.available) {
            (true, _) => Some(Change::State),
            (false, false) => Some(Change::Availability),
            (false, true) => None,
        };
        let mut entity = Entity::clone(existing);
        entity.state = Some(state);
        entity.available = true;
        entity.last_seen = Some(at);
        if change.is_some() {
            entity.last_changed = Some(at);
        }
        let entity = Arc::new(entity);
        entities.insert(id.clone(), Arc::clone(&entity));
        if let Some(change) = change {
            self.publish(change, &entity);
        }
        Ok(change.is_some())
    }

    /// Sets availability of one entity. Returns whether it changed.
    pub fn set_available(
        &self,
        id: &EntityId,
        available: bool,
        at: Timestamp,
    ) -> Result<bool, StoreError> {
        let mut entities = self.write();
        let existing = entities
            .get(id)
            .cloned()
            .ok_or_else(|| StoreError::UnknownEntity(id.clone()))?;
        Ok(self.apply_available(&mut entities, &existing, available, at))
    }

    /// Sets availability of every entity matching `filter`, e.g. all entities
    /// of one device or one adapter. Returns how many changed.
    pub fn set_available_where(
        &self,
        filter: impl Fn(&EntityId) -> bool,
        available: bool,
        at: Timestamp,
    ) -> usize {
        let mut entities = self.write();
        let matching: Vec<_> = entities
            .values()
            .filter(|e| e.available != available && filter(&e.info.id))
            .cloned()
            .collect();
        matching
            .iter()
            .filter(|e| self.apply_available(&mut entities, e, available, at))
            .count()
    }

    fn apply_available(
        &self,
        entities: &mut Entities,
        existing: &Arc<Entity>,
        available: bool,
        at: Timestamp,
    ) -> bool {
        if existing.available == available {
            return false;
        }
        let mut entity = Entity::clone(existing);
        entity.available = available;
        entity.last_changed = Some(at);
        let entity = Arc::new(entity);
        entities.insert(entity.info.id.clone(), Arc::clone(&entity));
        self.publish(Change::Availability, &entity);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{DeviceInfo, SensorValue};
    use tokio::sync::broadcast::error::TryRecvError;

    fn info(key: &str, kind: EntityKind) -> EntityInfo {
        EntityInfo {
            id: EntityId::new("test", "dev1", key),
            kind,
            name: key.to_owned(),
            device: DeviceInfo {
                name: "Device".into(),
                manufacturer: None,
                model: None,
            },
            class: None,
            unit: None,
            commands: Vec::new(),
        }
    }

    fn number(value: f64) -> EntityState {
        EntityState::Sensor {
            value: SensorValue::Number(value),
        }
    }

    fn next_change(rx: &mut broadcast::Receiver<Event>) -> (Change, Arc<Entity>) {
        match rx.try_recv().expect("an event") {
            Event::Changed { change, entity } => (change, entity),
            other => panic!("unexpected {other:?}"),
        }
    }

    fn assert_quiet(rx: &mut broadcast::Receiver<Event>) {
        assert_eq!(rx.try_recv().unwrap_err(), TryRecvError::Empty);
    }

    #[test]
    fn new_entity_starts_unknown_and_unavailable() {
        let store = StateStore::default();
        let mut rx = store.subscribe();
        let temp = info("temp", EntityKind::Sensor);
        store.upsert(temp.clone());

        let (change, entity) = next_change(&mut rx);
        assert_eq!(change, Change::Added);
        assert_eq!(entity.state, None);
        assert!(!entity.available);

        store.upsert(temp);
        assert_quiet(&mut rx);
    }

    #[test]
    fn state_report_updates_and_marks_available() {
        let store = StateStore::default();
        let temp = info("temp", EntityKind::Sensor);
        store.upsert(temp.clone());
        let mut rx = store.subscribe();

        assert!(
            store
                .set_state(&temp.id, number(21.0), Timestamp(10))
                .unwrap()
        );
        let (change, entity) = next_change(&mut rx);
        assert_eq!(change, Change::State);
        assert!(entity.available);
        assert_eq!(entity.state, Some(number(21.0)));
        assert_eq!(entity.last_changed, Some(Timestamp(10)));
        assert_eq!(store.get(&temp.id).unwrap(), entity);
    }

    #[test]
    fn unchanged_state_is_silent_but_refreshes_last_seen() {
        let store = StateStore::default();
        let temp = info("temp", EntityKind::Sensor);
        store.upsert(temp.clone());
        store
            .set_state(&temp.id, number(21.0), Timestamp(10))
            .unwrap();
        let mut rx = store.subscribe();

        assert!(
            !store
                .set_state(&temp.id, number(21.0), Timestamp(20))
                .unwrap()
        );
        assert_quiet(&mut rx);
        let entity = store.get(&temp.id).unwrap();
        assert_eq!(entity.last_changed, Some(Timestamp(10)));
        assert_eq!(entity.last_seen, Some(Timestamp(20)));
    }

    #[test]
    fn same_state_after_outage_reports_availability() {
        let store = StateStore::default();
        let temp = info("temp", EntityKind::Sensor);
        store.upsert(temp.clone());
        store
            .set_state(&temp.id, number(21.0), Timestamp(10))
            .unwrap();
        assert!(store.set_available(&temp.id, false, Timestamp(20)).unwrap());
        assert!(!store.set_available(&temp.id, false, Timestamp(21)).unwrap());
        let mut rx = store.subscribe();

        assert!(
            store
                .set_state(&temp.id, number(21.0), Timestamp(30))
                .unwrap()
        );
        let (change, entity) = next_change(&mut rx);
        assert_eq!(change, Change::Availability);
        assert!(entity.available);
        assert_eq!(entity.last_changed, Some(Timestamp(30)));
    }

    #[test]
    fn wrong_kind_and_unknown_entity_are_errors() {
        let store = StateStore::default();
        let temp = info("temp", EntityKind::Sensor);
        store.upsert(temp.clone());
        let err = store
            .set_state(&temp.id, EntityState::Switch { on: true }, Timestamp(1))
            .unwrap_err();
        assert!(matches!(err, StoreError::KindMismatch { .. }));
        assert_eq!(store.get(&temp.id).unwrap().state, None);

        let ghost = EntityId::new("test", "dev1", "ghost");
        assert_eq!(
            store
                .set_state(&ghost, number(1.0), Timestamp(1))
                .unwrap_err(),
            StoreError::UnknownEntity(ghost.clone())
        );
        assert!(store.set_available(&ghost, true, Timestamp(1)).is_err());
    }

    #[test]
    fn info_update_keeps_state_unless_kind_changes() {
        let store = StateStore::default();
        let mut relay = info("relay", EntityKind::Switch);
        store.upsert(relay.clone());
        store
            .set_state(&relay.id, EntityState::Switch { on: true }, Timestamp(1))
            .unwrap();
        let mut rx = store.subscribe();

        relay.name = "Renamed".into();
        store.upsert(relay.clone());
        let (change, entity) = next_change(&mut rx);
        assert_eq!(change, Change::Info);
        assert_eq!(entity.info.name, "Renamed");
        assert_eq!(entity.state, Some(EntityState::Switch { on: true }));

        relay.kind = EntityKind::Light;
        store.upsert(relay);
        assert_eq!(next_change(&mut rx).1.state, None);
    }

    #[test]
    fn bulk_availability_only_touches_matching_entities() {
        let store = StateStore::default();
        let a = info("a", EntityKind::Sensor);
        let b = info("b", EntityKind::Sensor);
        let mut other = info("c", EntityKind::Sensor);
        other.id = EntityId::new("test", "dev2", "c");
        for i in [&a, &b, &other] {
            store.upsert(i.clone());
            store.set_state(&i.id, number(1.0), Timestamp(1)).unwrap();
        }
        let mut rx = store.subscribe();

        let changed = store.set_available_where(|id| id.device() == "dev1", false, Timestamp(5));
        assert_eq!(changed, 2);
        assert_eq!(next_change(&mut rx).0, Change::Availability);
        assert_eq!(next_change(&mut rx).0, Change::Availability);
        assert_quiet(&mut rx);
        assert!(!store.get(&a.id).unwrap().available);
        assert!(store.get(&other.id).unwrap().available);
        assert_eq!(
            store.set_available_where(|id| id.device() == "dev1", false, Timestamp(6)),
            0
        );
    }

    #[test]
    fn remove_emits_once() {
        let store = StateStore::default();
        let temp = info("temp", EntityKind::Sensor);
        store.upsert(temp.clone());
        let mut rx = store.subscribe();
        assert!(store.remove(&temp.id));
        assert!(!store.remove(&temp.id));
        assert_eq!(
            rx.try_recv().unwrap(),
            Event::Removed {
                id: temp.id.clone()
            }
        );
        assert_quiet(&mut rx);
        assert!(store.list().is_empty());
    }

    #[test]
    fn restore_is_unavailable_and_never_overwrites() {
        let store = StateStore::default();
        let temp = info("temp", EntityKind::Sensor);
        let saved = Entity {
            info: temp.clone(),
            state: Some(number(19.0)),
            available: true,
            last_changed: Some(Timestamp(1)),
            last_seen: Some(Timestamp(1)),
        };
        store.restore(saved.clone());
        let entity = store.get(&temp.id).unwrap();
        assert!(!entity.available);
        assert_eq!(entity.state, Some(number(19.0)));

        store
            .set_state(&temp.id, number(20.0), Timestamp(2))
            .unwrap();
        store.restore(saved);
        assert_eq!(store.get(&temp.id).unwrap().state, Some(number(20.0)));
    }

    #[test]
    fn snapshot_then_events_has_no_gap() {
        let store = StateStore::default();
        let temp = info("temp", EntityKind::Sensor);
        store.upsert(temp.clone());
        let (snapshot, mut rx) = store.snapshot_and_subscribe();
        assert_eq!(snapshot.len(), 1);
        store
            .set_state(&temp.id, number(1.0), Timestamp(1))
            .unwrap();
        assert_eq!(next_change(&mut rx).0, Change::State);
    }

    #[test]
    fn list_is_sorted_by_id() {
        let store = StateStore::default();
        for key in ["b", "a", "c"] {
            store.upsert(info(key, EntityKind::Sensor));
        }
        let keys: Vec<_> = store
            .list()
            .iter()
            .map(|e| e.info.id.key().to_owned())
            .collect();
        assert_eq!(keys, ["a", "b", "c"]);
    }
}
