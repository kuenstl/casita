//! The adapter end to end: real MQTT client against the in-process broker.

use std::sync::Arc;
use std::time::Duration;

use hub_core::command::{Action, Command, CommandGate, CommandRouter};
use hub_core::entity::{EntityId, EntityState, SensorValue};
use hub_core::shutdown;
use hub_core::status::StatusBoard;
use hub_core::store::StateStore;
use hub_mqtt::mock_broker::MockBroker;
use hub_mqtt::{Backoff, MqttClient, MqttOptions};
use hub_z2m::Z2mAdapter;
use tokio::time::timeout;

const DEVICES: &str = include_str!("fixtures/bridge_devices.json");
const HUMIDITY: &str = "z2m.0x00124b002f8a11d2.humidity";

fn options(port: u16) -> MqttOptions {
    MqttOptions {
        host: "127.0.0.1".into(),
        port,
        client_id: "casita-z2m-test".into(),
        credentials: None,
        keepalive: Duration::from_secs(1),
        connect_timeout: Duration::from_secs(1),
        backoff: Backoff::new(Duration::from_millis(50), Duration::from_millis(200)),
        status: Default::default(),
    }
}

fn publish_bridge(broker: &MockBroker) {
    broker.publish("zigbee2mqtt/bridge/state", r#"{"state":"online"}"#, true);
    broker.publish("zigbee2mqtt/bridge/devices", DEVICES, true);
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

fn humidity(store: &StateStore) -> Option<(f64, bool)> {
    let entity = store.get(&EntityId::parse(HUMIDITY).unwrap())?;
    match &entity.state {
        Some(EntityState::Sensor {
            value: SensorValue::Number(n),
        }) => Some((*n, entity.available)),
        _ => None,
    }
}

#[tokio::test]
async fn mirrors_state_and_survives_a_broker_restart_without_publishing() {
    let broker = MockBroker::start().await;
    publish_bridge(&broker);
    broker.publish(
        "zigbee2mqtt/bathroom/availability",
        r#"{"state":"online"}"#,
        true,
    );

    let store = StateStore::default();
    let (trigger, shutdown) = shutdown::channel();
    let board = StatusBoard::default();
    let mut mqtt_options = options(broker.port());
    mqtt_options.status = board.part("mqtt");
    let (client, mqtt_task) = MqttClient::spawn(mqtt_options, shutdown.clone());
    let adapter =
        Z2mAdapter::new(store.clone(), "zigbee2mqtt", None).with_status(board.part("z2m"));
    let down = || -> Vec<String> { board.problems().into_iter().map(|p| p.name).collect() };
    let adapter_task = tokio::spawn({
        let shutdown = shutdown.clone();
        async move { adapter.run(&client, shutdown).await }
    });

    // Discovery from retained bridge topics.
    until("entities are discovered", || store.list().len() == 24).await;
    assert_eq!(humidity(&store), None);

    // Live state.
    broker.publish(
        "zigbee2mqtt/bathroom",
        r#"{"humidity":55.5,"temperature":21}"#,
        false,
    );
    until("humidity is mirrored", || {
        humidity(&store) == Some((55.5, true))
    })
    .await;

    // Broker goes away: everything becomes unavailable, values are kept.
    let port = broker.stop().await;
    until("entities are unavailable", || {
        humidity(&store) == Some((55.5, false))
    })
    .await;
    assert!(store.list().iter().all(|e| !e.available));
    assert_eq!(down(), ["mqtt", "z2m"]);

    // Broker comes back with retained bridge topics: the adapter resyncs by
    // itself and picks up new values.
    let broker = MockBroker::start_with(port, None).await;
    publish_bridge(&broker);
    until("the adapter resubscribed", || {
        broker.subscriptions() == ["zigbee2mqtt/#"]
    })
    .await;
    until("availability is restored", || {
        humidity(&store) == Some((55.5, true))
    })
    .await;
    broker.publish("zigbee2mqtt/bathroom", r#"{"humidity":57}"#, false);
    until("new humidity is mirrored", || {
        humidity(&store) == Some((57.0, true))
    })
    .await;
    assert!(down().is_empty());

    // Zigbee2MQTT itself stops.
    broker.publish("zigbee2mqtt/bridge/state", r#"{"state":"offline"}"#, true);
    until("bridge offline is seen", || {
        humidity(&store) == Some((57.0, false))
    })
    .await;
    assert_eq!(down(), ["z2m"], "the broker is not to blame");
    let interruptions: Vec<_> = board.list().iter().map(|p| p.interruptions).collect();
    assert_eq!(interruptions, [1, 2]);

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

const PLUG: &str = "z2m.0x00158d00018255df.state";
const BLIND: &str = "z2m.0xa4c138f06a1b2c3d.cover";

/// Runs adapter + client against a broker that already knows the devices.
async fn command_setup(read_only: bool) -> (MockBroker, StateStore, CommandRouter, impl Future) {
    let broker = MockBroker::start().await;
    publish_bridge(&broker);
    broker.publish("zigbee2mqtt/kitchen plug", r#"{"state":"OFF"}"#, true);
    broker.publish("zigbee2mqtt/living blind", r#"{"position":100}"#, true);

    let store = StateStore::default();
    let router = CommandRouter::new(store.clone(), CommandGate::new(read_only));
    let (trigger, shutdown) = shutdown::channel();
    let (client, mqtt_task) = MqttClient::spawn(options(broker.port()), shutdown.clone());
    let client = Arc::new(client);
    let adapter =
        Z2mAdapter::new(store.clone(), "zigbee2mqtt", None).with_commands(&router, client.clone());
    let adapter_task = tokio::spawn(async move { adapter.run(client.as_ref(), shutdown).await });
    let available = |id: &str| {
        store
            .get(&EntityId::parse(id).unwrap())
            .is_some_and(|e| e.available)
    };
    until("plug and blind are available", || {
        available(PLUG) && available(BLIND)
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

#[tokio::test]
async fn commands_are_published_to_the_set_topic() {
    let (broker, _store, router, stop) = command_setup(false).await;

    router
        .send("test", command(PLUG, Action::TurnOn))
        .await
        .unwrap();
    router
        .send("test", command(PLUG, Action::Toggle))
        .await
        .unwrap();
    router
        .send("test", command(BLIND, Action::Close))
        .await
        .unwrap();
    let position = Action::SetPosition { position: 30 };
    router.send("test", command(BLIND, position)).await.unwrap();

    until("the broker got all four", || broker.received().len() == 4).await;
    let received: Vec<(String, String)> = broker
        .received()
        .into_iter()
        .map(|(topic, payload)| (topic, String::from_utf8(payload).unwrap()))
        .collect();
    let expected = [
        ("zigbee2mqtt/kitchen plug/set", r#"{"state":"ON"}"#),
        ("zigbee2mqtt/kitchen plug/set", r#"{"state":"TOGGLE"}"#),
        ("zigbee2mqtt/living blind/set", r#"{"state":"CLOSE"}"#),
        ("zigbee2mqtt/living blind/set", r#"{"position":30}"#),
    ];
    for (got, want) in received.iter().zip(expected) {
        assert_eq!((got.0.as_str(), got.1.as_str()), want);
    }

    // Sensors take no commands.
    let err = router
        .send("test", command(HUMIDITY, Action::TurnOn))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "unsupported");
    stop.await;
}

#[tokio::test]
async fn read_only_hub_publishes_nothing() {
    let (broker, _store, router, stop) = command_setup(true).await;
    let err = router
        .send("test", command(PLUG, Action::TurnOn))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "read_only");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(broker.received().is_empty());
    stop.await;
}
