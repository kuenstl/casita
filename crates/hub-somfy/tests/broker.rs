//! The adapter end to end: real MQTT client against the in-process broker,
//! which plays the ESPSomfy-RTS bridge by publishing what the bridge would.

use std::sync::Arc;
use std::time::Duration;

use hub_core::command::{Action, Command, CommandGate, CommandRouter};
use hub_core::entity::{CoverMotion, EntityId, EntityState};
use hub_core::shutdown;
use hub_core::store::StateStore;
use hub_mqtt::mock_broker::MockBroker;
use hub_mqtt::{Backoff, MqttClient, MqttOptions};
use hub_somfy::SomfyAdapter;
use tokio::time::timeout;

const TOPICS: &str = include_str!("fixtures/bridge_topics.txt");
const LIVING: &str = "somfy.somfy.shade_1";
const AWNING: &str = "somfy.somfy.shade_2";

fn options(port: u16) -> MqttOptions {
    MqttOptions {
        host: "127.0.0.1".into(),
        port,
        client_id: "casita-somfy-test".into(),
        credentials: None,
        keepalive: Duration::from_secs(1),
        connect_timeout: Duration::from_secs(1),
        backoff: Backoff::new(Duration::from_millis(50), Duration::from_millis(200)),
    }
}

/// Everything the bridge retains, as after its own connect.
fn publish_bridge(broker: &MockBroker) {
    for line in TOPICS.lines().filter(|line| !line.starts_with('#')) {
        let (topic, payload) = line.split_once(' ').unwrap();
        broker.publish(topic, payload, true);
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

fn cover(store: &StateStore, id: &str) -> Option<(CoverMotion, Option<u8>, bool)> {
    let entity = store.get(&EntityId::parse(id).unwrap())?;
    match &entity.state {
        Some(EntityState::Cover { motion, position }) => {
            Some((*motion, *position, entity.available))
        }
        _ => None,
    }
}

#[tokio::test]
async fn mirrors_shades_and_survives_bridge_and_broker_outages_without_publishing() {
    let broker = MockBroker::start().await;
    publish_bridge(&broker);

    let store = StateStore::default();
    let (trigger, shutdown) = shutdown::channel();
    let (client, mqtt_task) = MqttClient::spawn(options(broker.port()), shutdown.clone());
    let adapter = SomfyAdapter::new(store.clone(), "somfy", None);
    let adapter_task = tokio::spawn({
        let shutdown = shutdown.clone();
        async move { adapter.run(&client, shutdown).await }
    });

    // Discovery from retained topics; the awning has "flip position" set.
    until("both shades are mirrored", || {
        cover(&store, LIVING) == Some((CoverMotion::Open, Some(100), true))
            && cover(&store, AWNING) == Some((CoverMotion::Stopped, Some(30), true))
    })
    .await;
    assert_eq!(store.list().len(), 2);

    // Someone uses the real remote.
    broker.publish("somfy/shades/1/direction", "1", true);
    broker.publish("somfy/shades/1/position", "45", true);
    until("movement is mirrored", || {
        cover(&store, LIVING) == Some((CoverMotion::Closing, Some(55), true))
    })
    .await;
    broker.publish("somfy/shades/1/direction", "0", true);
    until("the stop is mirrored", || {
        cover(&store, LIVING) == Some((CoverMotion::Stopped, Some(55), true))
    })
    .await;

    // The bridge loses power: the broker publishes its last will.
    broker.publish("somfy/status", "offline", true);
    until("shades are unavailable", || {
        cover(&store, LIVING) == Some((CoverMotion::Stopped, Some(55), false))
    })
    .await;
    assert!(store.list().iter().all(|e| !e.available));
    broker.publish("somfy/status", "online", true);
    until("shades are back", || {
        store.list().iter().all(|e| e.available)
    })
    .await;

    // Broker goes away: everything becomes unavailable, values are kept.
    let port = broker.stop().await;
    until("shades are unavailable again", || {
        cover(&store, LIVING) == Some((CoverMotion::Stopped, Some(55), false))
    })
    .await;

    // Broker comes back; the bridge reconnects and republishes. The shade
    // moved in the meantime.
    let broker = MockBroker::start_with(port, None).await;
    publish_bridge(&broker);
    broker.publish("somfy/shades/1/position", "100", true);
    until("the adapter resubscribed", || {
        broker.subscriptions() == ["somfy/shades/+/+", "somfy/status"]
    })
    .await;
    until("state is resynced", || {
        cover(&store, LIVING) == Some((CoverMotion::Closed, Some(0), true))
            && cover(&store, AWNING) == Some((CoverMotion::Stopped, Some(30), true))
    })
    .await;

    // A read-only mirror never publishes anything.
    assert!(broker.received().is_empty());

    trigger.trigger();
    timeout(Duration::from_secs(5), async {
        adapter_task.await.unwrap();
        mqtt_task.await.unwrap();
    })
    .await
    .expect("tasks stop on shutdown");
}

/// Runs adapter + client against a broker that already knows the shades.
async fn command_setup(read_only: bool) -> (MockBroker, StateStore, CommandRouter, impl Future) {
    let broker = MockBroker::start().await;
    publish_bridge(&broker);

    let store = StateStore::default();
    let router = CommandRouter::new(store.clone(), CommandGate::new(read_only));
    let (trigger, shutdown) = shutdown::channel();
    let (client, mqtt_task) = MqttClient::spawn(options(broker.port()), shutdown.clone());
    let client = Arc::new(client);
    let adapter = SomfyAdapter::new(store.clone(), "somfy", None);
    let adapter = if read_only {
        adapter
    } else {
        adapter.with_commands(&router, client.clone())
    };
    let adapter_task = tokio::spawn(async move { adapter.run(client.as_ref(), shutdown).await });
    until("both shades are available", || {
        [LIVING, AWNING]
            .iter()
            .all(|id| cover(&store, id).is_some_and(|(_, _, available)| available))
    })
    .await;
    let stop = async move {
        trigger.trigger();
        timeout(Duration::from_secs(5), async {
            adapter_task.await.unwrap();
            mqtt_task.await.unwrap();
        })
        .await
        .expect("tasks stop on shutdown");
    };
    (broker, store, router, stop)
}

fn command(entity: &str, action: Action) -> Command {
    Command {
        entity: EntityId::parse(entity).unwrap(),
        action,
    }
}

fn received(broker: &MockBroker) -> Vec<(String, String)> {
    broker
        .received()
        .into_iter()
        .map(|(topic, payload)| (topic, String::from_utf8(payload).unwrap()))
        .collect()
}

#[tokio::test]
async fn commands_reach_the_bridge_once_and_unretained() {
    let (broker, store, router, stop) = command_setup(false).await;

    // At rest, stop presses nothing: "My" would move the shade.
    router
        .send("test", command(LIVING, Action::Stop))
        .await
        .unwrap();

    router
        .send("test", command(LIVING, Action::Close))
        .await
        .unwrap();
    until("the close arrived", || broker.received().len() == 1).await;
    // The bridge reports the movement; now a stop is passed on.
    broker.publish("somfy/shades/1/direction", "1", true);
    until("the shade is closing", || {
        cover(&store, LIVING).is_some_and(|(motion, _, _)| motion == CoverMotion::Closing)
    })
    .await;
    router
        .send("test", command(LIVING, Action::Stop))
        .await
        .unwrap();
    router
        .send("test", command(LIVING, Action::Open))
        .await
        .unwrap();
    let position = Action::SetPosition { position: 30 };
    router
        .send("test", command(LIVING, position))
        .await
        .unwrap();
    router
        .send("test", command(AWNING, position))
        .await
        .unwrap();

    until("the broker got all five", || broker.received().len() == 5).await;
    let expected = [
        ("somfy/shades/1/direction/set", "1"),
        ("somfy/shades/1/direction/set", "0"),
        ("somfy/shades/1/direction/set", "-1"),
        ("somfy/shades/1/target/set", "70"),
        ("somfy/shades/2/target/set", "30"),
    ];
    let got = received(&broker);
    for (got, want) in got.iter().zip(expected) {
        assert_eq!((got.0.as_str(), got.1.as_str()), want);
    }
    // QoS 0, not retained, as the bridge's documentation asks.
    for (topic, qos, retain) in broker.received_delivery() {
        assert_eq!((qos, retain), (0, false), "{topic}");
    }

    // Covers cannot be switched.
    let err = router
        .send("test", command(LIVING, Action::TurnOn))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "unsupported");

    // With the bridge offline nothing is sent.
    broker.publish("somfy/status", "offline", true);
    until("the shade is unavailable", || {
        cover(&store, LIVING).is_some_and(|(_, _, available)| !available)
    })
    .await;
    let err = router
        .send("test", command(LIVING, Action::Open))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "unavailable");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(broker.received().len(), 5);
    stop.await;
}

#[tokio::test]
async fn read_only_hub_publishes_nothing() {
    let (broker, _store, router, stop) = command_setup(true).await;
    for action in [
        Action::Open,
        Action::Stop,
        Action::SetPosition { position: 50 },
    ] {
        let err = router
            .send("test", command(LIVING, action))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "read_only");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(broker.received().is_empty());
    stop.await;
}
