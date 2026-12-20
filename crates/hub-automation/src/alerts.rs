//! Device-offline alerts: a notification when a device has been
//! unreachable for a while, and another when it is back.
//!
//! A device is everything sharing `<adapter>.<device>`. It counts as
//! offline while none of its entities is available. The store is read on
//! a timer; nothing is kept between runs except which devices were
//! reported, so a restart starts the wait again.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use hub_core::config::AlertsConfig;
use hub_core::entity::{Entity, Timestamp};
use hub_core::notify::Notifier;
use hub_core::rooms::Pattern;
use hub_core::shutdown::Shutdown;
use hub_core::store::StateStore;
use tracing::info;

use crate::rule::parse_duration;

const SOURCE: &str = "alerts";
const MIN_OFFLINE_AFTER: Duration = Duration::from_secs(10);
/// How many names a notification spells out before it counts the rest.
const MAX_NAMES: usize = 4;

pub struct OfflineAlerts {
    after: Duration,
    ignore: Vec<Pattern>,
    /// Devices that existed before the hub started are not known to be
    /// offline any longer than since then.
    started: Timestamp,
    /// Devices an offline notification was raised for, with the names used.
    reported: BTreeMap<String, Vec<String>>,
}

struct Device {
    /// Device names of its entities; more than one for a bridge whose
    /// entities are devices of their own.
    names: BTreeSet<String>,
    online: bool,
    /// Whether any of its entities ever had a value.
    heard_from: bool,
    /// The latest change of any of its entities.
    last_changed: Timestamp,
}

fn device_key(entity: &Entity) -> String {
    format!("{}.{}", entity.info.id.adapter(), entity.info.id.device())
}

fn list(names: &[String]) -> String {
    let shown = names.len().min(MAX_NAMES);
    let mut text = names[..shown].join(", ");
    if names.len() > shown {
        text.push_str(&format!(" und {} weitere", names.len() - shown));
    }
    text
}

fn spell(duration: Duration) -> String {
    // After "seit": "seit 1 Stunde", "seit 15 Minuten".
    let unit =
        |amount: u64, name: &str| format!("{amount} {name}{}", if amount == 1 { "" } else { "n" });
    match duration.as_secs() {
        secs if secs >= 3600 && secs % 3600 == 0 => unit(secs / 3600, "Stunde"),
        secs if secs >= 60 => unit(secs / 60, "Minute"),
        secs => unit(secs, "Sekunde"),
    }
}

impl OfflineAlerts {
    /// `Ok(None)` if the config asks for no offline alerts.
    pub fn new(config: &AlertsConfig, started: Timestamp) -> Result<Option<Self>, String> {
        let ignore = config
            .ignore
            .iter()
            .map(|raw| Pattern::parse(raw, false).map_err(|err| format!("alerts.ignore: {err}")))
            .collect::<Result<Vec<_>, _>>()?;
        let Some(text) = &config.offline_after else {
            return Ok(None);
        };
        let after = parse_duration(text)
            .filter(|after| *after >= MIN_OFFLINE_AFTER)
            .ok_or_else(|| {
                format!(
                    "alerts.offline_after {text:?} must be a duration between 10s and 24h, \
                     such as \"15m\""
                )
            })?;
        Ok(Some(Self {
            after,
            ignore,
            started,
            reported: BTreeMap::new(),
        }))
    }

    pub fn offline_after(&self) -> Duration {
        self.after
    }

    fn devices(&self, entities: &[Arc<Entity>]) -> BTreeMap<String, Device> {
        let mut devices: BTreeMap<String, Device> = BTreeMap::new();
        for entity in entities {
            if self.ignore.iter().any(|p| p.matches(&entity.info.id)) {
                continue;
            }
            let device = devices.entry(device_key(entity)).or_insert(Device {
                names: BTreeSet::new(),
                online: false,
                heard_from: false,
                last_changed: Timestamp(i64::MIN),
            });
            device.names.insert(entity.info.device.name.clone());
            device.online |= entity.available;
            device.heard_from |= entity.state.is_some();
            if let Some(changed) = entity.last_changed {
                device.last_changed = device.last_changed.max(changed);
            }
        }
        devices
    }

    /// Compares the entities with what was reported before and returns
    /// the notifications to raise, as (title, body).
    pub fn check(&mut self, entities: &[Arc<Entity>], now: Timestamp) -> Vec<(String, String)> {
        let devices = self.devices(entities);
        let after = i64::try_from(self.after.as_millis()).unwrap_or(i64::MAX);

        let mut back = Vec::new();
        self.reported.retain(|key, names| match devices.get(key) {
            Some(device) if device.online => {
                back.append(names);
                false
            }
            Some(_) => true,
            // Removed from the hub: nothing left to say about it.
            None => false,
        });

        let mut gone = Vec::new();
        for (key, device) in devices {
            let since = device.last_changed.max(self.started);
            // A device the hub never heard from has not gone offline: it
            // was listed by its bridge and has yet to say anything.
            if device.online
                || !device.heard_from
                || self.reported.contains_key(&key)
                || now.millis().saturating_sub(since.millis()) < after
            {
                continue;
            }
            let names: Vec<String> = device.names.into_iter().collect();
            gone.extend(names.iter().cloned());
            self.reported.insert(key, names);
        }

        // Devices that go together usually have one cause (the broker,
        // the Wi-Fi, a power cut), so they share one notification.
        let title = |names: &[String], one: &str, many: &str| match names.len() {
            1 => format!("Gerät {one}"),
            count => format!("{count} Geräte {many}"),
        };
        let mut notifications = Vec::new();
        if !gone.is_empty() {
            notifications.push((
                title(&gone, "offline", "offline"),
                format!("Seit {} offline: {}.", spell(self.after), list(&gone)),
            ));
        }
        if !back.is_empty() {
            notifications.push((
                title(&back, "wieder online", "wieder online"),
                format!("Wieder online: {}.", list(&back)),
            ));
        }
        notifications
    }

    /// Checks the store until shutdown.
    pub async fn run(mut self, store: StateStore, notifier: Notifier, shutdown: Shutdown) {
        let every = (self.after / 4).clamp(Duration::from_secs(1), Duration::from_secs(30));
        let mut ticks = tokio::time::interval(every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.requested() => break,
                _ = ticks.tick() => {
                    for (title, body) in self.check(&store.list(), Timestamp::now()) {
                        info!(%title, %body, "alert");
                        notifier.send(SOURCE, &title, &body);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hub_core::entity::{
        DeviceInfo, EntityId, EntityInfo, EntityKind, EntityState, SensorValue,
    };

    const MINUTE: i64 = 60_000;

    fn alerts(ignore: &[&str]) -> OfflineAlerts {
        let config = AlertsConfig {
            offline_after: Some("15m".into()),
            ignore: ignore.iter().map(|s| (*s).to_owned()).collect(),
        };
        OfflineAlerts::new(&config, Timestamp(0)).unwrap().unwrap()
    }

    fn entity(id: &str, device: &str, available: bool, changed_min: i64) -> Arc<Entity> {
        Arc::new(Entity {
            info: EntityInfo {
                id: EntityId::parse(id).unwrap(),
                kind: EntityKind::Sensor,
                name: id.to_owned(),
                device: DeviceInfo {
                    name: device.to_owned(),
                    manufacturer: None,
                    model: None,
                },
                class: None,
                unit: None,
                commands: Vec::new(),
            },
            state: Some(EntityState::Sensor {
                value: SensorValue::Number(1.0),
            }),
            available,
            last_changed: Some(Timestamp(changed_min * MINUTE)),
            last_seen: None,
        })
    }

    fn at(minute: i64) -> Timestamp {
        Timestamp(minute * MINUTE)
    }

    fn one(title: &str, body: &str) -> Vec<(String, String)> {
        vec![(title.to_owned(), body.to_owned())]
    }

    #[test]
    fn alerts_once_after_the_wait_and_once_when_back() {
        let mut alerts = alerts(&[]);
        let offline = [
            entity("z2m.0x01.humidity", "Bathroom sensor", false, 100),
            entity("z2m.0x01.battery", "Bathroom sensor", false, 100),
        ];
        assert!(alerts.check(&offline, at(114)).is_empty());
        assert_eq!(
            alerts.check(&offline, at(115)),
            one("Gerät offline", "Seit 15 Minuten offline: Bathroom sensor.")
        );
        assert!(alerts.check(&offline, at(500)).is_empty());

        let online = [entity("z2m.0x01.humidity", "Bathroom sensor", true, 501)];
        assert_eq!(
            alerts.check(&online, at(501)),
            one("Gerät wieder online", "Wieder online: Bathroom sensor.")
        );
        assert!(alerts.check(&online, at(502)).is_empty());
        // And again the next time.
        assert_eq!(alerts.check(&offline, at(600)).len(), 1);
    }

    #[test]
    fn one_available_entity_keeps_the_device_online() {
        let mut alerts = alerts(&[]);
        let entities = [
            entity("shelly.plug.switch_0", "Plug", true, 1),
            entity("shelly.plug.input_0", "Plug", false, 1),
        ];
        assert!(alerts.check(&entities, at(100)).is_empty());
    }

    #[test]
    fn a_short_outage_says_nothing() {
        let mut alerts = alerts(&[]);
        let offline = [entity("shelly.plug.switch_0", "Plug", false, 100)];
        assert!(alerts.check(&offline, at(110)).is_empty());
        let online = [entity("shelly.plug.switch_0", "Plug", true, 111)];
        assert!(alerts.check(&online, at(111)).is_empty());
        // The wait starts again with the next outage.
        let offline = [entity("shelly.plug.switch_0", "Plug", false, 112)];
        assert!(alerts.check(&offline, at(120)).is_empty());
        assert_eq!(alerts.check(&offline, at(127)).len(), 1);
    }

    #[test]
    fn the_wait_starts_no_earlier_than_the_hub() {
        // Restored from history: last changed long before the start.
        let config = AlertsConfig {
            offline_after: Some("15m".into()),
            ignore: Vec::new(),
        };
        let mut alerts = OfflineAlerts::new(&config, at(1000)).unwrap().unwrap();
        let offline = [entity("z2m.0x01.humidity", "Sensor", false, 3)];
        assert!(alerts.check(&offline, at(1001)).is_empty());
        assert_eq!(alerts.check(&offline, at(1015)).len(), 1);
    }

    #[test]
    fn devices_that_go_together_share_one_notification() {
        let mut alerts = alerts(&[]);
        let all = |available| {
            ["a", "b", "c", "d", "e", "f"].map(|d| {
                entity(
                    &format!("z2m.{d}.state"),
                    &format!("Device {d}"),
                    available,
                    10,
                )
            })
        };
        assert_eq!(
            alerts.check(&all(false), at(25)),
            one(
                "6 Geräte offline",
                "Seit 15 Minuten offline: Device a, Device b, Device c, Device d und 2 weitere."
            )
        );
        assert_eq!(
            alerts.check(&all(true), at(26)),
            one(
                "6 Geräte wieder online",
                "Wieder online: Device a, Device b, Device c, Device d und 2 weitere."
            )
        );
    }

    #[test]
    fn a_bridge_is_named_by_what_hangs_on_it() {
        let mut alerts = alerts(&[]);
        let shades = [
            entity("somfy.somfy.shade_1", "Bedroom shade", false, 0),
            entity("somfy.somfy.shade_2", "Terrace awning", false, 0),
        ];
        assert_eq!(
            alerts.check(&shades, at(15)),
            one(
                "2 Geräte offline",
                "Seit 15 Minuten offline: Bedroom shade, Terrace awning."
            )
        );
    }

    #[test]
    fn a_device_never_heard_from_is_not_offline() {
        let mut alerts = alerts(&[]);
        let mut silent = entity("z2m.0x09.state", "New plug", false, 0);
        Arc::make_mut(&mut silent).state = None;
        assert!(alerts.check(&[silent], at(100)).is_empty());
    }

    #[test]
    fn ignored_and_removed_devices_are_quiet() {
        let mut alerts = alerts(&["z2m.0x02", "shelly.plug.input_0"]);
        let entities = [
            entity("z2m.0x01.state", "Lamp", false, 0),
            entity("z2m.0x02.state", "Spare plug", false, 0),
            // Ignoring its dead input leaves the plug online.
            entity("shelly.plug.switch_0", "Plug", true, 0),
            entity("shelly.plug.input_0", "Plug", false, 0),
        ];
        assert_eq!(
            alerts.check(&entities, at(15)),
            one("Gerät offline", "Seit 15 Minuten offline: Lamp.")
        );
        // The lamp is removed from Zigbee2MQTT: no "back online".
        assert!(alerts.check(&entities[1..], at(16)).is_empty());
    }

    #[test]
    fn config_is_checked() {
        let config = |after: Option<&str>, ignore: &[&str]| AlertsConfig {
            offline_after: after.map(str::to_owned),
            ignore: ignore.iter().map(|s| (*s).to_owned()).collect(),
        };
        let new = |c: AlertsConfig| OfflineAlerts::new(&c, Timestamp(0));
        assert!(new(config(None, &[])).unwrap().is_none());
        assert_eq!(
            new(config(Some("2h"), &[]))
                .unwrap()
                .unwrap()
                .offline_after(),
            Duration::from_secs(7200)
        );
        assert!(new(config(Some("5s"), &[])).is_err());
        assert!(new(config(Some("soon"), &[])).is_err());
        assert!(new(config(Some("15m"), &["*.battery"])).is_err());
        assert!(new(config(None, &["nonsense"])).is_err());
        assert_eq!(spell(Duration::from_secs(3600)), "1 Stunde");
        assert_eq!(spell(Duration::from_secs(5400)), "90 Minuten");
        assert_eq!(spell(Duration::from_secs(30)), "30 Sekunden");
    }
}
