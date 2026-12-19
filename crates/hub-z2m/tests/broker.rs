//! The adapter end to end: real MQTT client against the in-process broker.

use std::time::Duration;

use hub_core::entity::{EntityId, EntityState, SensorValue};
use hub_core::shutdown;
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
    let (client, mqtt_task) = MqttClient::spawn(options(broker.port()), shutdown.clone());
    let adapter = Z2mAdapter::new(store.clone(), "zigbee2mqtt", None);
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

    // Zigbee2MQTT itself stops.
    broker.publish("zigbee2mqtt/bridge/state", r#"{"state":"offline"}"#, true);
    until("bridge offline is seen", || {
        humidity(&store) == Some((57.0, false))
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
