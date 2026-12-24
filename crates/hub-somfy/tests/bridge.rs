//! The adapter end to end, against a fake ESPSomfy-RTS bridge.

use std::time::Duration;

use hub_core::backoff::Backoff;
use hub_core::command::{Action, Command, CommandGate, CommandRouter};
use hub_core::entity::{CoverMotion, EntityId, EntityState};
use hub_core::shutdown::{self, ShutdownTrigger};
use hub_core::status::StatusBoard;
use hub_core::store::StateStore;
use hub_somfy::fake_bridge::FakeBridge;
use hub_somfy::{SomfyAdapter, SomfyOptions, Timing};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const SHADES: &str = include_str!("fixtures/shades.json");
const LIVING: &str = "somfy.somfy.shade_1";
const AWNING: &str = "somfy.somfy.shade_2";

fn shades() -> Value {
    serde_json::from_str(SHADES).unwrap()
}

/// Refreshes too rarely to matter unless a test asks for it.
fn timing() -> Timing {
    Timing {
        connect_timeout: Duration::from_secs(1),
        ping_interval: Duration::from_millis(50),
        liveness_timeout: Duration::from_millis(400),
        refresh_interval: Duration::from_secs(600),
        backoff: Backoff::new(Duration::from_millis(50), Duration::from_millis(200)),
    }
}

struct Hub {
    store: StateStore,
    router: CommandRouter,
    board: StatusBoard,
    trigger: ShutdownTrigger,
    task: JoinHandle<()>,
}

impl Hub {
    fn start(bridge: &FakeBridge, read_only: bool, timing: Timing) -> Self {
        let store = StateStore::default();
        let board = StatusBoard::default();
        let router = CommandRouter::new(store.clone(), CommandGate::new(read_only));
        let options = SomfyOptions {
            id: "somfy".into(),
            host: "127.0.0.1".into(),
            http_port: bridge.http_port(),
            ws_port: bridge.ws_port(),
            timing,
        };
        let mut adapter = SomfyAdapter::new(store.clone(), options, None)
            .unwrap()
            .with_status(board.part("somfy"));
        if !read_only {
            adapter = adapter.with_commands(&router);
        }
        let (trigger, shutdown) = shutdown::channel();
        Self {
            store,
            router,
            board,
            trigger,
            task: tokio::spawn(adapter.run(shutdown)),
        }
    }

    fn cover(&self, id: &str) -> Option<(CoverMotion, Option<u8>, bool)> {
        let entity = self.store.get(&EntityId::parse(id).unwrap())?;
        match &entity.state {
            Some(EntityState::Cover { motion, position }) => {
                Some((*motion, *position, entity.available))
            }
            _ => None,
        }
    }

    async fn until_cover(&self, id: &str, want: (CoverMotion, Option<u8>, bool)) {
        until(&format!("{id} is {want:?}"), || {
            self.cover(id) == Some(want)
        })
        .await;
    }

    async fn send(&self, id: &str, action: Action) -> Result<(), String> {
        let command = Command {
            entity: EntityId::parse(id).unwrap(),
            action,
        };
        self.router
            .send("test", command)
            .await
            .map(|_| ())
            .map_err(|err| err.code().to_string())
    }

    async fn stop(self) {
        self.trigger.trigger();
        timeout(Duration::from_secs(5), self.task)
            .await
            .expect("the adapter stops on shutdown")
            .unwrap();
        assert!(self.store.list().iter().all(|e| !e.available));
    }
}

async fn until(what: &str, check: impl Fn() -> bool) {
    let poll = async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(10), poll)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

const LIVING_OPEN: (CoverMotion, Option<u8>, bool) = (CoverMotion::Open, Some(100), true);
const AWNING_30: (CoverMotion, Option<u8>, bool) = (CoverMotion::Stopped, Some(30), true);

#[tokio::test]
async fn shades_are_mirrored_and_followed() {
    let bridge = FakeBridge::start(shades()).await;
    let hub = Hub::start(&bridge, true, timing());
    hub.until_cover(LIVING, LIVING_OPEN).await;
    hub.until_cover(AWNING, AWNING_30).await;
    assert_eq!(hub.store.list().len(), 2);

    // Someone uses the real remote.
    bridge.move_shade(1, json!({"direction": 1, "position": 45, "target": 100}));
    hub.until_cover(LIVING, (CoverMotion::Closing, Some(55), true))
        .await;
    // Frames the hub cannot use do not disturb it.
    bridge.push_raw(r#"42[wifiStrength,{"strength":-61}]"#);
    bridge.push_raw(r#"42[shadeState,{"shadeId":1,"name":"Liv]"#);
    bridge.move_shade(1, json!({"direction": 0}));
    hub.until_cover(LIVING, (CoverMotion::Stopped, Some(55), true))
        .await;

    // Shades come and go.
    let mut added = shades()[0].clone();
    added["shadeId"] = json!(4);
    added["name"] = json!("Bath/WC");
    bridge.add_shade(added);
    hub.until_cover("somfy.somfy.shade_4", LIVING_OPEN).await;
    let bath = EntityId::parse("somfy.somfy.shade_4").unwrap();
    assert_eq!(hub.store.get(&bath).unwrap().info.name, "Bath/WC");
    bridge.remove_shade(4);
    until("the shade is gone", || hub.store.get(&bath).is_none()).await;

    // One connection did all that, and a mirror only ever reads.
    assert_eq!(bridge.connections(), 1);
    assert_eq!(bridge.requests(), ["/shades"]);
    hub.stop().await;
}

#[tokio::test]
async fn settings_the_bridge_does_not_push_are_picked_up() {
    let bridge = FakeBridge::start(shades()).await;
    let timing = Timing {
        refresh_interval: Duration::from_millis(100),
        ..timing()
    };
    let hub = Hub::start(&bridge, false, timing);
    hub.until_cover(LIVING, LIVING_OPEN).await;
    // Flipped: what was 0 for "open" now reads 100.
    bridge.save_shade(
        1,
        json!({"name": "Lounge", "flipPosition": true, "position": 100}),
    );
    let living = EntityId::parse(LIVING).unwrap();
    until("the new name arrived", || {
        hub.store.get(&living).unwrap().info.name == "Lounge"
    })
    .await;
    assert_eq!(hub.cover(LIVING), Some(LIVING_OPEN));
    hub.send(LIVING, Action::SetPosition { position: 30 })
        .await
        .unwrap();
    assert_eq!(bridge.commands(), ["shadeId=1&target=30"]);
    hub.stop().await;
}

#[tokio::test]
async fn a_bridge_that_loses_power_is_noticed_and_found_again() {
    let bridge = FakeBridge::start(shades()).await;
    let (http_port, ws_port) = (bridge.http_port(), bridge.ws_port());
    let hub = Hub::start(&bridge, false, timing());
    hub.until_cover(LIVING, LIVING_OPEN).await;

    bridge.stop().await;
    hub.until_cover(LIVING, (CoverMotion::Open, Some(100), false))
        .await;
    assert!(hub.store.list().iter().all(|e| !e.available));
    assert_eq!(
        hub.send(LIVING, Action::Close).await,
        Err("unavailable".into())
    );

    assert_eq!(hub.board.problems()[0].name, "somfy");

    // Back again. Meanwhile one shade was moved and one deleted.
    let mut changed = shades();
    changed[0]["position"] = json!(100);
    changed.as_array_mut().unwrap().remove(1);
    let bridge = FakeBridge::start_with(http_port, ws_port, changed).await;
    hub.until_cover(LIVING, (CoverMotion::Closed, Some(0), true))
        .await;
    assert_eq!(hub.store.list().len(), 1);
    until("the bridge is reported up", || {
        hub.board.problems().is_empty()
    })
    .await;
    // The command refused while it was away was not kept for later.
    assert!(bridge.commands().is_empty());
    hub.stop().await;
}

#[tokio::test]
async fn a_silent_bridge_is_noticed() {
    let bridge = FakeBridge::start(shades()).await;
    let hub = Hub::start(&bridge, true, timing());
    hub.until_cover(LIVING, LIVING_OPEN).await;
    // An idle bridge that answers pings stays available.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(hub.cover(LIVING), Some(LIVING_OPEN));
    assert_eq!(bridge.connections(), 1);

    bridge.set_unresponsive(true);
    until("the silence was noticed", || {
        hub.cover(LIVING)
            .is_some_and(|(_, _, available)| !available)
    })
    .await;
    bridge.set_unresponsive(false);
    hub.until_cover(LIVING, LIVING_OPEN).await;
    hub.stop().await;
}

#[tokio::test]
async fn commands_reach_the_bridge_once() {
    let bridge = FakeBridge::start(shades()).await;
    let hub = Hub::start(&bridge, false, timing());
    hub.until_cover(LIVING, LIVING_OPEN).await;

    // At rest, stop presses nothing: "My" would move the shade.
    hub.send(LIVING, Action::Stop).await.unwrap();
    assert!(bridge.commands().is_empty());

    hub.send(LIVING, Action::Close).await.unwrap();
    bridge.move_shade(1, json!({"direction": 1, "target": 100}));
    hub.until_cover(LIVING, (CoverMotion::Closing, Some(100), true))
        .await;
    hub.send(LIVING, Action::Stop).await.unwrap();
    hub.send(LIVING, Action::Open).await.unwrap();
    let position = Action::SetPosition { position: 30 };
    hub.send(LIVING, position).await.unwrap();
    hub.send(AWNING, position).await.unwrap();
    assert_eq!(
        bridge.commands(),
        [
            "shadeId=1&command=down",
            "shadeId=1&command=my",
            "shadeId=1&command=up",
            "shadeId=1&target=70",
            "shadeId=2&target=30",
        ]
    );

    // Covers cannot be switched.
    assert_eq!(
        hub.send(LIVING, Action::TurnOn).await,
        Err("unsupported".into())
    );
    // A refusal is passed on, not retried, and ends nothing.
    bridge.refuse_commands(Some("radio is busy"));
    assert!(hub.send(LIVING, Action::Open).await.is_err());
    assert_eq!(bridge.commands().len(), 6);
    assert_eq!(bridge.connections(), 1);
    hub.stop().await;
}

#[tokio::test]
async fn read_only_hub_sends_no_command() {
    let bridge = FakeBridge::start(shades()).await;
    let hub = Hub::start(&bridge, true, timing());
    hub.until_cover(LIVING, LIVING_OPEN).await;
    for action in [
        Action::Open,
        Action::Stop,
        Action::SetPosition { position: 50 },
    ] {
        assert_eq!(hub.send(LIVING, action).await, Err("read_only".into()));
    }
    assert_eq!(bridge.requests(), ["/shades"]);
    hub.stop().await;
}

#[tokio::test]
async fn an_endless_list_is_not_read_to_its_end() {
    let mut shades = shades();
    shades[0]["name"] = json!("x".repeat(300 * 1024));
    let bridge = FakeBridge::start(shades).await;
    let hub = Hub::start(&bridge, true, timing());
    until("the hub asked again", || bridge.requests().len() >= 3).await;
    assert!(hub.store.list().is_empty());
    hub.trigger.trigger();
    timeout(Duration::from_secs(5), hub.task)
        .await
        .unwrap()
        .unwrap();
}
