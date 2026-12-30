//! The Shelly adapter against a fake device speaking WebSocket RPC.

use std::sync::Arc;
use std::time::Duration;

use hub_core::backoff::Backoff;
use hub_core::command::{Action, ActionKind, Command, CommandError, CommandGate, CommandRouter};
use hub_core::entity::{CoverMotion, Entity, EntityId, EntityState, SensorValue};
use hub_core::shutdown::{self, ShutdownTrigger};
use hub_core::status::{Part, PartState, StatusBoard};
use hub_core::store::StateStore;
use hub_shelly::fake_device::FakeShelly;
use hub_shelly::{Discovered, ShellyAdapter, ShellyOptions};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const SWITCH: &str = "shelly.shellyplus1pm-aabbccddeeff.switch_0";
const COVER: &str = "shelly.shelly2pmg3-aabbccddeeff.cover_0";
const POWER: &str = "shelly.shellyplus1pm-aabbccddeeff.switch_0_power";

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

async fn plus1pm(port: u16, password: Option<&str>) -> FakeShelly {
    FakeShelly::start_with(
        port,
        fixture("plus1pm/device_info.json"),
        fixture("plus1pm/config.json"),
        fixture("plus1pm/status.json"),
        password,
    )
    .await
}

fn options(devices: &[String], password: Option<&str>) -> ShellyOptions {
    let mut options = ShellyOptions {
        static_devices: devices.to_vec(),
        password: password.map(str::to_owned),
        backoff: Backoff::new(Duration::from_millis(50), Duration::from_millis(200)),
        auth_retry: Duration::from_millis(100),
        ..ShellyOptions::default()
    };
    options.timing.connect_timeout = Duration::from_secs(1);
    options.timing.call_timeout = Duration::from_secs(1);
    options.timing.ping_interval = Duration::from_millis(200);
    options.timing.liveness_timeout = Duration::from_millis(700);
    options
}

struct Hub {
    store: StateStore,
    router: CommandRouter,
    board: StatusBoard,
    trigger: ShutdownTrigger,
    task: JoinHandle<()>,
}

impl Hub {
    fn start(options: ShellyOptions, discovered: Option<mpsc::Receiver<Discovered>>) -> Self {
        Self::start_gated(options, discovered, false)
    }

    fn start_gated(
        options: ShellyOptions,
        discovered: Option<mpsc::Receiver<Discovered>>,
        read_only: bool,
    ) -> Self {
        let store = StateStore::default();
        let (trigger, shutdown) = shutdown::channel();
        let router = CommandRouter::with_timeout(
            store.clone(),
            CommandGate::new(read_only),
            Duration::from_millis(1500),
        );
        let board = options.status.clone();
        let adapter =
            ShellyAdapter::new(store.clone(), options, None, shutdown).with_commands(&router);
        let task = tokio::spawn(adapter.run(discovered));
        Self {
            store,
            router,
            board,
            trigger,
            task,
        }
    }

    fn entity(&self, id: &str) -> Option<Arc<Entity>> {
        self.store.get(&EntityId::parse(id).unwrap())
    }

    fn switch(&self) -> Option<(bool, bool)> {
        let entity = self.entity(SWITCH)?;
        match entity.state {
            Some(EntityState::Switch { on }) => Some((on, entity.available)),
            _ => None,
        }
    }

    fn power(&self) -> Option<f64> {
        match &self.entity(POWER)?.state {
            Some(EntityState::Sensor {
                value: SensorValue::Number(n),
            }) => Some(*n),
            _ => None,
        }
    }

    async fn send(&self, entity: &str, action: Action) -> Result<(), CommandError> {
        let command = Command {
            entity: EntityId::parse(entity).unwrap(),
            action,
        };
        self.router.send("test", command).await
    }

    fn cover(&self) -> Option<(CoverMotion, Option<u8>)> {
        match self.entity(COVER)?.state {
            Some(EntityState::Cover { motion, position }) => Some((motion, position)),
            _ => None,
        }
    }

    async fn stop(self) {
        self.trigger.trigger();
        timeout(Duration::from_secs(5), self.task)
            .await
            .expect("adapter stops on shutdown")
            .unwrap();
    }
}

async fn until(what: &str, check: impl Fn() -> bool) {
    let poll = async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(Duration::from_secs(10), poll)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

fn assert_only_read_calls(device: &FakeShelly) {
    let calls = device.calls();
    assert!(!calls.is_empty());
    for call in calls {
        assert!(
            call.starts_with("Shelly.Get"),
            "hub sent a non-read method: {call}"
        );
    }
}

#[tokio::test]
async fn mirrors_initial_status_and_notifications() {
    let device = plus1pm(0, None).await;
    let hub = Hub::start(options(&[device.address()], None), None);

    until("the switch is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;
    assert_eq!(hub.store.list().len(), 7);
    assert_eq!(hub.power(), Some(0.0));
    let switch = hub.entity(SWITCH).unwrap();
    assert_eq!(switch.info.name, "Test Name Switch Test Name 0");
    assert_eq!(switch.info.device.model.as_deref(), Some("SNSW-001P16EU"));

    // Someone presses the wall switch.
    device.update_status(json!({"switch:0": {"id": 0, "output": true, "source": "button"}}));
    until("the switch turns on", || hub.switch() == Some((true, true))).await;
    device.update_status(json!({"switch:0": {"id": 0, "apower": 41.5, "current": 0.18}}));
    until("power is updated", || hub.power() == Some(41.5)).await;
    assert_eq!(
        hub.switch(),
        Some((true, true)),
        "a partial delta keeps other fields"
    );

    assert_only_read_calls(&device);
    hub.stop().await;
    until("the hub disconnected", || device.client_count() == 0).await;
}

#[tokio::test]
async fn recovers_from_a_device_reboot() {
    let device = plus1pm(0, None).await;
    let hub = Hub::start(options(&[device.address()], None), None);
    until("the switch is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;

    let port = device.stop().await;
    until("entities are unavailable", || {
        hub.switch() == Some((false, false))
    })
    .await;
    assert!(hub.store.list().iter().all(|e| !e.available));

    // Down for a while, then back with a different state.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let device = plus1pm(port, None).await;
    device.set_status_silently(json!({"switch:0": {"output": true}}));
    until("the new state is picked up", || {
        hub.switch() == Some((true, true))
    })
    .await;
    assert!(hub.store.list().iter().all(|e| e.available));
    assert_only_read_calls(&device);
    hub.stop().await;
}

#[tokio::test]
async fn detects_a_device_that_went_silent() {
    let device = plus1pm(0, None).await;
    let hub = Hub::start(options(&[device.address()], None), None);
    until("the switch is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;

    // The socket stays open but the device answers nothing, not even pings.
    device.set_unresponsive(true);
    until("the silence is noticed", || {
        hub.switch() == Some((false, false))
    })
    .await;

    device.set_status_silently(json!({"switch:0": {"output": true}}));
    device.set_unresponsive(false);
    until("the hub reconnected and resynced", || {
        hub.switch() == Some((true, true))
    })
    .await;
    assert!(device.accepted_count() >= 2);
    hub.stop().await;
}

#[tokio::test]
async fn idle_connection_stays_up() {
    let device = plus1pm(0, None).await;
    let hub = Hub::start(options(&[device.address()], None), None);
    until("the switch is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;

    // Several liveness periods without any status change.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        device.accepted_count(),
        1,
        "pings must keep an idle link alive"
    );
    assert_eq!(hub.switch(), Some((false, true)));
    hub.stop().await;
}

#[tokio::test]
async fn a_value_that_disappears_makes_the_entity_unavailable() {
    let device = plus1pm(0, None).await;
    let hub = Hub::start(options(&[device.address()], None), None);
    until("the switch is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;

    // Devices announce a vanished status key with a null value.
    device.update_status(json!({"switch:0": {"output": null}}));
    until("the switch is unavailable", || {
        hub.switch() == Some((false, false))
    })
    .await;
    device.update_status(json!({"switch:0": {"output": true}}));
    until("the switch is back", || hub.switch() == Some((true, true))).await;
    hub.stop().await;
}

#[tokio::test]
async fn digest_auth_with_the_right_password() {
    let device = plus1pm(0, Some("secret")).await;
    let hub = Hub::start(options(&[device.address()], Some("secret")), None);
    until("the switch is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;

    device.update_status(json!({"switch:0": {"output": true}}));
    until("notifications arrive", || {
        hub.switch() == Some((true, true))
    })
    .await;
    // Info is open; the first protected call is challenged once, then
    // every later call carries valid credentials.
    assert_eq!(
        device.calls(),
        [
            "Shelly.GetDeviceInfo",
            "Shelly.GetConfig",
            "Shelly.GetConfig",
            "Shelly.GetStatus"
        ]
    );
    hub.stop().await;
}

#[tokio::test]
async fn digest_auth_survives_an_expired_nonce() {
    let device = plus1pm(0, Some("secret")).await;
    let hub = Hub::start(options(&[device.address()], Some("secret")), None);
    until("the switch is mirrored", || hub.switch().is_some()).await;

    // The next protected call (the resync after a config change) meets a
    // stale nonce and must carry on with the new one on the same socket.
    device.expire_nonces();
    let mut config = fixture("plus1pm/config.json");
    config["switch:0"]["name"] = json!("Boiler");
    device.change_config(config);
    until("the entity is renamed", || {
        hub.entity(SWITCH)
            .is_some_and(|e| e.info.name == "Test Name Boiler")
    })
    .await;
    assert_eq!(device.accepted_count(), 1, "no reconnect was needed");
    hub.stop().await;
}

#[tokio::test]
async fn digest_auth_with_firmware_before_2_0() {
    let device = plus1pm(0, Some("secret")).await;
    device.set_legacy_auth(true);
    let hub = Hub::start(options(&[device.address()], Some("secret")), None);
    until("the switch is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;
    assert_eq!(device.accepted_count(), 1);
    hub.stop().await;
}

#[tokio::test]
async fn refused_credentials_are_retried_slowly() {
    let device = plus1pm(0, Some("secret")).await;
    let mut slow = options(&[device.address()], Some("guess"));
    slow.auth_retry = Duration::from_secs(600);
    let hub = Hub::start(slow, None);
    until("the first attempt was made", || {
        device.accepted_count() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        device.accepted_count(),
        1,
        "a wrong password must not hammer the device's brute-force counter"
    );
    assert!(hub.store.list().is_empty());
    hub.stop().await;
}

#[tokio::test]
async fn wrong_or_missing_password_never_mirrors() {
    let device = plus1pm(0, Some("secret")).await;
    let wrong = Hub::start(options(&[device.address()], Some("guess")), None);
    let missing = Hub::start(options(&[device.address()], None), None);

    until("both hubs retried", || device.accepted_count() >= 6).await;
    for hub in [&wrong, &missing] {
        assert!(hub.store.list().is_empty());
    }
    assert_only_read_calls(&device);
    wrong.stop().await;
    missing.stop().await;
}

#[tokio::test]
async fn config_change_renames_entities() {
    let device = plus1pm(0, None).await;
    let hub = Hub::start(options(&[device.address()], None), None);
    until("the switch is mirrored", || hub.switch().is_some()).await;

    let mut config = fixture("plus1pm/config.json");
    config["switch:0"]["name"] = json!("Boiler");
    device.change_config(config);
    until("the entity is renamed", || {
        hub.entity(SWITCH)
            .is_some_and(|e| e.info.name == "Test Name Boiler")
    })
    .await;
    assert_eq!(
        hub.switch(),
        Some((false, true)),
        "state and availability survive"
    );
    assert_eq!(
        device.accepted_count(),
        1,
        "resync happens on the same connection"
    );
    hub.stop().await;
}

#[tokio::test]
async fn discovered_devices_connect_and_follow_address_changes() {
    let (found, discovered) = mpsc::channel(8);
    let hub = Hub::start(options(&[], None), Some(discovered));
    let device = plus1pm(0, None).await;
    let announce = |address: String| Discovered {
        name: "shellyplus1pm-aabbccddeeff".into(),
        address,
    };

    found.send(announce(device.address())).await.unwrap();
    until("the discovered device is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;

    // Announcing the same address again must not open a second connection.
    found.send(announce(device.address())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(device.accepted_count(), 1);

    // The device comes back on another address (new DHCP lease).
    device.stop().await;
    until("the device is unavailable", || {
        hub.switch() == Some((false, false))
    })
    .await;
    let moved = plus1pm(0, None).await;
    moved.set_status_silently(json!({"switch:0": {"output": true}}));
    found.send(announce(moved.address())).await.unwrap();
    until("the hub follows the new address", || {
        hub.switch() == Some((true, true))
    })
    .await;
    hub.stop().await;
}

#[tokio::test]
async fn a_device_reachable_twice_is_connected_once() {
    let device = plus1pm(0, None).await;
    let (found, discovered) = mpsc::channel(8);
    let hub = Hub::start(options(&[device.address()], None), Some(discovered));
    until("the configured device is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;

    found
        .send(Discovered {
            name: "shellyplus1pm-aabbccddeeff".into(),
            address: device.address(),
        })
        .await
        .unwrap();
    until("the duplicate connected and identified", || {
        device.accepted_count() == 2
    })
    .await;
    until("the duplicate backed off", || device.client_count() == 1).await;
    assert_eq!(
        hub.switch(),
        Some((false, true)),
        "the first connection is undisturbed"
    );
    assert_eq!(hub.store.list().len(), 7);
    hub.stop().await;
}

/// Anyone can announce a "Shelly". Our answer to its challenge would let
/// it log in to a real one.
#[tokio::test]
async fn an_announced_device_never_gets_a_login() {
    for lies in [false, true] {
        let device = plus1pm(0, Some("secret")).await;
        if lies {
            device.hide_auth();
        }
        let (found, discovered) = mpsc::channel(8);
        let hub = Hub::start(options(&[], Some("secret")), Some(discovered));
        for name in ["shellyplus1pm-aabbccddeeff", "static:x", "listed:x"] {
            let address = device.address();
            let name = name.into();
            found.send(Discovered { name, address }).await.unwrap();
        }
        until("it was tried", || device.accepted_count() >= 6).await;
        assert_eq!(device.login_count(), 0, "lies: {lies}");
        assert!(hub.store.list().is_empty());
        hub.stop().await;
    }
}

/// An announcement must not lead a configured device's connection, and
/// with it the login, to another address.
#[tokio::test]
async fn an_announcement_cannot_redirect_a_listed_device() {
    let port = plus1pm(0, None).await.stop().await;
    let listed = format!("127.0.0.1:{port}");
    let rogue = plus1pm(0, Some("secret")).await;
    let (found, discovered) = mpsc::channel(8);
    let hub = Hub::start(
        options(std::slice::from_ref(&listed), Some("secret")),
        Some(discovered),
    );
    for name in [listed.clone(), format!("static:{listed}")] {
        let address = rogue.address();
        found.send(Discovered { name, address }).await.unwrap();
    }
    until("the rogue was tried", || rogue.accepted_count() >= 4).await;
    assert_eq!(rogue.login_count(), 0);

    // The real one still gets its login, though it was announced too.
    let device = plus1pm(port, Some("secret")).await;
    let (name, address) = ("shellyplus1pm-aabbccddeeff".into(), device.address());
    found.send(Discovered { name, address }).await.unwrap();
    until("the listed device is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;
    assert_eq!(rogue.login_count(), 0);
    hub.stop().await;
}

/// An impostor that says it needs no password, under any spelling of the
/// real device's id.
async fn impostor(id: &str) -> FakeShelly {
    let mut info = fixture("plus1pm/device_info.json");
    info["id"] = json!(id);
    FakeShelly::start(
        info,
        fixture("plus1pm/config.json"),
        fixture("plus1pm/status.json"),
    )
    .await
}

async fn announce(found: &mpsc::Sender<Discovered>, name: &str, address: String) {
    let name = name.into();
    found.send(Discovered { name, address }).await.unwrap();
}

#[tokio::test]
async fn an_impostor_cannot_take_over_a_connected_device() {
    let device = plus1pm(0, Some("secret")).await;
    let (found, discovered) = mpsc::channel(8);
    let hub = Hub::start(
        options(&[device.address()], Some("secret")),
        Some(discovered),
    );
    until("the device is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;

    let ids = [
        "shellyplus1pm-aabbccddeeff",
        "SHELLYPLUS1PM-AABBCCDDEEFF",
        " shellyplus1pm-aabbccddeeff ",
    ];
    for id in ids {
        let fake = impostor(id).await;
        announce(&found, id, fake.address()).await;
        until("the impostor was turned away", || {
            fake.accepted_count() == 1 && fake.client_count() == 0
        })
        .await;
        hub.send(SWITCH, Action::Toggle).await.unwrap();
        assert_eq!(fake.calls(), ["Shelly.GetDeviceInfo"], "{id:?}");
    }
    let toggles = |call: &String| call == "Switch.Toggle";
    assert_eq!(
        device.calls().into_iter().filter(toggles).count(),
        ids.len()
    );
    assert_eq!(hub.store.list().len(), 7);
    hub.stop().await;
}

#[tokio::test]
async fn an_impostor_cannot_step_in_while_a_listed_device_restarts() {
    let device = plus1pm(0, Some("secret")).await;
    let (found, discovered) = mpsc::channel(8);
    let hub = Hub::start(
        options(&[device.address()], Some("secret")),
        Some(discovered),
    );
    until("the device is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;
    let port = device.stop().await;
    until("the device is gone", || {
        hub.switch().is_some_and(|(_, available)| !available)
    })
    .await;

    let fake = impostor("shellyplus1pm-aabbccddeeff").await;
    announce(&found, "x", fake.address()).await;
    until("the impostor was turned away", || {
        fake.accepted_count() == 1 && fake.client_count() == 0
    })
    .await;
    assert_eq!(fake.calls(), ["Shelly.GetDeviceInfo"]);
    assert!(hub.switch().is_some_and(|(_, available)| !available));

    let device = plus1pm(port, Some("secret")).await;
    until("the device is back", || hub.switch() == Some((false, true))).await;
    hub.send(SWITCH, Action::TurnOn).await.unwrap();
    assert!(device.calls().contains(&"Switch.Set".to_owned()));
    hub.stop().await;
}

/// The hub starts while the real device is away, so it cannot know yet
/// which id is behind the listed address.
#[tokio::test]
async fn a_listed_device_takes_its_id_back_from_an_impostor() {
    const PLUG: &str = "shelly.shellyplus1pm-aabbccddeeff";
    let port = plus1pm(0, None).await.stop().await;
    let (found, discovered) = mpsc::channel(8);
    let listed = format!("127.0.0.1:{port}");
    let hub = Hub::start(options(&[listed], Some("secret")), Some(discovered));
    let fake = impostor("shellyplus1pm-aabbccddeeff").await;
    announce(&found, "x", fake.address()).await;
    until("the impostor is believed", || {
        hub.switch() == Some((false, true))
    })
    .await;

    let device = plus1pm(port, Some("secret")).await;
    until("the real device is mirrored", || {
        device.login_count() > 0 && hub.switch() == Some((false, true))
    })
    .await;
    assert_eq!(fake.client_count(), 0);
    let before = fake.calls().len();
    hub.send(SWITCH, Action::TurnOn).await.unwrap();
    assert!(device.calls().contains(&"Switch.Set".to_owned()));
    // What the impostor says no longer counts.
    fake.update_status(json!({"switch:0": {"apower": 4242.0}}));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fake.calls().len(), before);
    assert_ne!(hub.power(), Some(4242.0));
    assert_eq!(parts(&hub), [(PLUG.to_owned(), PartState::Up, 0)]);
    hub.stop().await;
}

#[tokio::test]
async fn made_up_announcements_do_not_pile_up() {
    let device = plus1pm(0, None).await;
    let (found, discovered) = mpsc::channel(8);
    let hub = Hub::start(options(&[], None), Some(discovered));
    announce(&found, "real", device.address()).await;
    until("the device is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;

    let tasks = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    for n in 0..2000 {
        announce(&found, &format!("x{n}"), "127.0.0.1:1".into()).await;
    }
    until("most are forgotten", || tasks() < 200).await;
    assert_eq!(hub.board.list().len(), 1, "names nobody answers to");
    assert_eq!(hub.switch(), Some((false, true)));
    assert_eq!(device.accepted_count(), 1, "the real one was left alone");

    // There is still room for one that answers.
    let second = impostor("shellyplus1pm-000000000001").await;
    announce(&found, "second", second.address()).await;
    until("another device is mirrored", || {
        hub.store.list().len() == 14
    })
    .await;
    hub.stop().await;
}

fn parts(hub: &Hub) -> Vec<(String, PartState, u64)> {
    let brief = |part: Part| (part.name, part.state, part.interruptions);
    hub.board.list().into_iter().map(brief).collect()
}

#[tokio::test]
async fn the_board_says_which_device_is_away_and_why() {
    const PLUG: &str = "shelly.shellyplus1pm-aabbccddeeff";
    let device = plus1pm(0, None).await;
    let (found, discovered) = mpsc::channel(4);
    let hub = Hub::start(options(&[device.address()], None), Some(discovered));
    until("the device is up", || {
        parts(&hub) == [(PLUG.to_owned(), PartState::Up, 0)]
    })
    .await;

    // The same device under a second address: a dead one, so that this task
    // keeps failing while the other one serves the device.
    let stale = Discovered {
        name: "shellyplus1pm-aabbccddeeff".into(),
        address: "127.0.0.1:1".into(),
    };
    found.send(stale).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(parts(&hub), [(PLUG.to_owned(), PartState::Up, 0)]);

    device.stop().await;
    until("the device is down", || {
        parts(&hub) == [(PLUG.to_owned(), PartState::Down, 1)]
    })
    .await;
    let problem = hub.board.list()[0].last_problem.clone().unwrap();
    assert!(!problem.message.is_empty());
    assert!(hub.board.problems().is_empty(), "one device is not the hub");
    hub.stop().await;
}

#[tokio::test]
async fn a_device_never_reached_is_listed_by_its_address() {
    let hub = Hub::start(options(&["127.0.0.1:1".into()], None), None);
    until("the failure is reported", || {
        parts(&hub) == [("shelly.127.0.0.1:1".to_owned(), PartState::Down, 0)]
    })
    .await;
    hub.stop().await;
}

#[tokio::test]
async fn unreachable_address_keeps_retrying_quietly() {
    // A port nothing listens on.
    let port = plus1pm(0, None).await.stop().await;
    let hub = Hub::start(options(&[format!("127.0.0.1:{port}")], None), None);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(hub.store.list().is_empty());

    let device = plus1pm(port, None).await;
    until("the device is found once it exists", || {
        hub.switch() == Some((false, true))
    })
    .await;
    drop(device);
    hub.stop().await;
}

#[tokio::test]
async fn switch_commands_reach_the_device_and_come_back_as_state() {
    let device = plus1pm(0, None).await;
    let hub = Hub::start(options(&[device.address()], None), None);
    until("the switch is mirrored", || {
        hub.switch() == Some((false, true))
    })
    .await;
    assert_eq!(
        hub.entity(SWITCH).unwrap().info.commands,
        ActionKind::SWITCH
    );
    assert!(hub.entity(POWER).unwrap().info.commands.is_empty());

    hub.send(SWITCH, Action::TurnOn).await.unwrap();
    assert_eq!(device.status("switch:0", "output"), json!(true));
    until("the device reported on", || {
        hub.switch() == Some((true, true))
    })
    .await;

    hub.send(SWITCH, Action::Toggle).await.unwrap();
    until("the device reported off", || {
        hub.switch() == Some((false, true))
    })
    .await;
    hub.send(SWITCH, Action::TurnOff).await.unwrap();
    let calls = device.calls();
    assert_eq!(
        calls[calls.len() - 3..],
        ["Switch.Set", "Switch.Toggle", "Switch.Set"]
    );
    assert_eq!(device.accepted_count(), 1);

    // Sensors take no commands, and neither do switches take cover ones.
    assert_eq!(
        hub.send(POWER, Action::TurnOn).await.unwrap_err().code(),
        "unsupported"
    );
    assert_eq!(
        hub.send(SWITCH, Action::Open).await.unwrap_err().code(),
        "unsupported"
    );
    hub.stop().await;
}

#[tokio::test]
async fn commands_work_with_digest_auth() {
    let device = plus1pm(0, Some("secret")).await;
    let hub = Hub::start(options(&[device.address()], Some("secret")), None);
    until("the switch is mirrored", || hub.switch().is_some()).await;
    hub.send(SWITCH, Action::TurnOn).await.unwrap();
    // Also right after the nonce expired.
    device.expire_nonces();
    hub.send(SWITCH, Action::TurnOff).await.unwrap();
    assert_eq!(device.status("switch:0", "output"), json!(false));
    hub.stop().await;
}

#[tokio::test]
async fn read_only_hub_sends_no_command() {
    let device = plus1pm(0, None).await;
    let hub = Hub::start_gated(options(&[device.address()], None), None, true);
    until("the switch is mirrored", || hub.switch().is_some()).await;

    for action in [Action::TurnOn, Action::Toggle] {
        assert_eq!(
            hub.send(SWITCH, action).await.unwrap_err().code(),
            "read_only"
        );
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_only_read_calls(&device);
    assert_eq!(device.status("switch:0", "output"), json!(false));
    hub.stop().await;
}

#[tokio::test]
async fn a_device_refusal_is_reported_and_keeps_the_session() {
    let device = plus1pm(0, None).await;
    let hub = Hub::start(options(&[device.address()], None), None);
    until("the switch is mirrored", || hub.switch().is_some()).await;

    device.refuse_commands(Some("Overpower protection"));
    assert_eq!(
        hub.send(SWITCH, Action::TurnOn).await,
        Err(CommandError::Rejected("Overpower protection".into()))
    );
    device.refuse_commands(None);
    hub.send(SWITCH, Action::TurnOn).await.unwrap();
    assert_eq!(device.accepted_count(), 1, "no reconnect");
    hub.stop().await;
}

#[tokio::test]
async fn a_hung_device_times_out_and_an_offline_one_is_unavailable() {
    let device = plus1pm(0, None).await;
    let hub = Hub::start(options(&[device.address()], None), None);
    until("the switch is mirrored", || hub.switch().is_some()).await;

    device.set_unresponsive(true);
    let err = hub.send(SWITCH, Action::TurnOn).await.unwrap_err();
    assert!(
        matches!(err.code(), "timeout" | "rejected" | "unavailable"),
        "{err}"
    );
    until("the switch is unavailable", || {
        hub.switch() == Some((false, false))
    })
    .await;
    assert_eq!(
        hub.send(SWITCH, Action::TurnOn).await.unwrap_err().code(),
        "unavailable"
    );
    assert_eq!(device.status("switch:0", "output"), json!(false));
    hub.stop().await;
}

#[tokio::test]
async fn light_commands() {
    const LIGHT: &str = "shelly.shellydimmerg3-aabbccddeeff.light_0";
    let dimmer = FakeShelly::start(
        json!({"id": "shellydimmerg3-aabbccddeeff", "name": "Lamp", "gen": 3}),
        json!({"light:0": {"id": 0, "name": null}, "light:1": {"id": 1, "name": null}}),
        json!({
            "light:0": {"id": 0, "output": false, "brightness": 50},
            // Not every light can be dimmed.
            "light:1": {"id": 1, "output": false},
        }),
    )
    .await;
    let hub = Hub::start(options(&[dimmer.address()], None), None);
    let light = |on, brightness| Some(EntityState::Light { on, brightness });
    let state = || hub.entity(LIGHT).and_then(|entity| entity.state.clone());
    until("the light is mirrored", || {
        state() == light(false, Some(50))
    })
    .await;

    hub.send(LIGHT, Action::SetBrightness { brightness: 20 })
        .await
        .unwrap();
    until("dimmed and on", || state() == light(true, Some(20))).await;
    hub.send(LIGHT, Action::Toggle).await.unwrap();
    until("off", || state() == light(false, Some(20))).await;
    hub.send(LIGHT, Action::TurnOn).await.unwrap();
    until("on as it was", || state() == light(true, Some(20))).await;

    let plain = LIGHT.replace("light_0", "light_1");
    assert_eq!(
        hub.entity(&plain).unwrap().info.commands,
        ActionKind::SWITCH
    );
    assert!(matches!(
        hub.send(&plain, Action::SetBrightness { brightness: 20 })
            .await,
        Err(CommandError::Unsupported { .. })
    ));
    hub.stop().await;
}

async fn cover_device(calibrated: bool) -> FakeShelly {
    let mut status = fixture("2pmg3/status.json");
    status["cover:0"]["pos_control"] = json!(calibrated);
    let mut info = fixture("plus1pm/device_info.json");
    info["id"] = json!("shelly2pmg3-aabbccddeeff");
    FakeShelly::start_with(0, info, json!({}), status, None).await
}

#[tokio::test]
async fn cover_commands() {
    let device = cover_device(true).await;
    let hub = Hub::start(options(&[device.address()], None), None);
    until("the cover is mirrored", || {
        hub.cover() == Some((CoverMotion::Open, Some(100)))
    })
    .await;
    assert_eq!(
        hub.entity(COVER).unwrap().info.commands,
        [
            ActionKind::Open,
            ActionKind::Close,
            ActionKind::Stop,
            ActionKind::SetPosition
        ]
    );

    hub.send(COVER, Action::Close).await.unwrap();
    until("the cover closed", || {
        hub.cover() == Some((CoverMotion::Closed, Some(0)))
    })
    .await;
    hub.send(COVER, Action::SetPosition { position: 40 })
        .await
        .unwrap();
    until("the cover is at 40", || {
        hub.cover() == Some((CoverMotion::Stopped, Some(40)))
    })
    .await;
    hub.send(COVER, Action::Open).await.unwrap();
    hub.send(COVER, Action::Stop).await.unwrap();
    let calls = device.calls();
    assert_eq!(
        calls[calls.len() - 4..],
        [
            "Cover.Close",
            "Cover.GoToPosition",
            "Cover.Open",
            "Cover.Stop"
        ]
    );
    assert_eq!(
        hub.send(COVER, Action::SetPosition { position: 101 })
            .await
            .unwrap_err()
            .code(),
        "invalid"
    );
    hub.stop().await;
}

#[tokio::test]
async fn an_uncalibrated_cover_cannot_be_positioned() {
    let device = cover_device(false).await;
    let hub = Hub::start(options(&[device.address()], None), None);
    until("the cover is mirrored", || hub.cover().is_some()).await;

    assert_eq!(
        hub.send(COVER, Action::SetPosition { position: 40 })
            .await
            .unwrap_err()
            .code(),
        "unsupported"
    );
    hub.send(COVER, Action::Close).await.unwrap();
    assert!(!device.calls().iter().any(|c| c == "Cover.GoToPosition"));

    // Calibrated while the hub runs: positioning works without a restart.
    device.update_status(json!({"cover:0": {"pos_control": true, "current_pos": 0}}));
    until("set_position is offered", || {
        hub.entity(COVER)
            .is_some_and(|e| e.info.commands.contains(&ActionKind::SetPosition))
    })
    .await;
    hub.send(COVER, Action::SetPosition { position: 40 })
        .await
        .unwrap();
    until("the cover is at 40", || {
        hub.cover() == Some((CoverMotion::Stopped, Some(40)))
    })
    .await;
    hub.stop().await;
}

#[tokio::test]
async fn a_name_from_the_config_is_used() {
    let device = plus1pm(0, None).await;
    let mut options = options(&[device.address()], None);
    options.names = [(device.address(), "Heizung".to_owned())].into();
    let hub = Hub::start(options, None);
    until("the switch is mirrored", || hub.switch().is_some()).await;

    let entity = hub.entity(SWITCH).unwrap();
    assert_eq!(entity.info.name, "Heizung Switch 0");
    assert_eq!(entity.info.device.name, "Heizung");
    hub.stop().await;
}
