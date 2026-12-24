//! MqttClient against the in-process broker: delivery, reconnect, watchdog.

use std::time::Duration;

use hub_core::command::CommandGate;
use hub_core::shutdown;
use hub_mqtt::mock_broker::MockBroker;
use hub_mqtt::{
    Backoff, Delivery, Message, MqttClient, MqttEvent, MqttOptions, MqttPublisher, MqttSubscriber,
    Subscription,
};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

fn options(port: u16) -> MqttOptions {
    MqttOptions {
        host: "127.0.0.1".into(),
        port,
        client_id: "casita-test".into(),
        credentials: None,
        keepalive: Duration::from_secs(1),
        connect_timeout: Duration::from_secs(1),
        backoff: Backoff::new(Duration::from_millis(50), Duration::from_millis(200)),
        status: Default::default(),
    }
}

fn filters(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

async fn next(sub: &mut Subscription) -> MqttEvent {
    timeout(WAIT, sub.recv())
        .await
        .expect("timed out waiting for mqtt event")
        .expect("subscription closed")
}

async fn next_message(sub: &mut Subscription) -> Message {
    match next(sub).await {
        MqttEvent::Message(message) => message,
        other => panic!("expected a message, got {other:?}"),
    }
}

async fn until(what: &str, check: impl Fn() -> bool) {
    let poll = async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(WAIT, poll)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

#[tokio::test]
async fn delivers_retained_then_live_messages() {
    let broker = MockBroker::start().await;
    broker.publish("home/a", "retained", true);
    let (_trigger, shutdown) = shutdown::channel();
    let (client, _task) = MqttClient::spawn(options(broker.port()), shutdown);
    let mut sub = client.subscribe(&filters(&["home/#"]));

    assert_eq!(next(&mut sub).await, MqttEvent::Connected);
    let first = next_message(&mut sub).await;
    assert_eq!((first.topic.as_str(), first.retained), ("home/a", true));
    assert_eq!(first.payload, b"retained");

    broker.publish("home/b/c", "live", false);
    broker.publish("elsewhere", "ignored", false);
    let second = next_message(&mut sub).await;
    assert_eq!(
        (second.topic.as_str(), second.retained),
        ("home/b/c", false)
    );
    assert!(*client.connected().borrow());
}

#[tokio::test]
async fn subscribing_after_connect_works_and_routes_by_filter() {
    let broker = MockBroker::start().await;
    let (_trigger, shutdown) = shutdown::channel();
    let (client, _task) = MqttClient::spawn(options(broker.port()), shutdown);
    let mut connected = client.connected();
    timeout(WAIT, connected.wait_for(|c| *c))
        .await
        .unwrap()
        .unwrap();

    let mut a = client.subscribe(&filters(&["a/+"]));
    let mut b = client.subscribe(&filters(&["b/+"]));
    assert_eq!(next(&mut a).await, MqttEvent::Connected);
    assert_eq!(next(&mut b).await, MqttEvent::Connected);
    until("both filters are subscribed", || {
        broker.subscriptions().len() == 2
    })
    .await;

    broker.publish("b/1", "for b", false);
    broker.publish("a/1", "for a", false);
    assert_eq!(next_message(&mut a).await.topic, "a/1");
    assert_eq!(next_message(&mut b).await.topic, "b/1");
}

#[tokio::test]
async fn reconnects_and_resubscribes_after_broker_restart() {
    let broker = MockBroker::start().await;
    let (_trigger, shutdown) = shutdown::channel();
    let (client, _task) = MqttClient::spawn(options(broker.port()), shutdown);
    let mut sub = client.subscribe(&filters(&["home/#"]));
    assert_eq!(next(&mut sub).await, MqttEvent::Connected);

    let port = broker.stop().await;
    assert_eq!(next(&mut sub).await, MqttEvent::Disconnected);
    assert!(!*client.connected().borrow());

    // Stay down long enough for a few failed attempts.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let broker = MockBroker::start_with(port, None).await;
    broker.publish("home/a", "after restart", true);

    assert_eq!(next(&mut sub).await, MqttEvent::Connected);
    assert_eq!(next_message(&mut sub).await.payload, b"after restart");
    assert_eq!(broker.subscriptions(), ["home/#"]);
}

#[tokio::test]
async fn idle_connection_is_kept_alive() {
    let broker = MockBroker::start().await;
    let (_trigger, shutdown) = shutdown::channel();
    let (client, _task) = MqttClient::spawn(options(broker.port()), shutdown);
    let mut sub = client.subscribe(&filters(&["home/#"]));
    assert_eq!(next(&mut sub).await, MqttEvent::Connected);

    // Several keepalive periods with no traffic except pings.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(
        broker.accepted_count(),
        1,
        "watchdog must not fire on a healthy idle link"
    );
    broker.publish("home/a", "still here", false);
    assert_eq!(next_message(&mut sub).await.payload, b"still here");
}

#[tokio::test]
async fn recovers_from_a_silently_dead_connection() {
    let broker = MockBroker::start().await;
    let (_trigger, shutdown) = shutdown::channel();
    let (client, _task) = MqttClient::spawn(options(broker.port()), shutdown);
    let mut sub = client.subscribe(&filters(&["home/#"]));
    assert_eq!(next(&mut sub).await, MqttEvent::Connected);

    // The socket stays open but nothing comes back, not even ping replies.
    broker.set_stalled(true);
    assert_eq!(next(&mut sub).await, MqttEvent::Disconnected);
    until("the client tries a new connection", || {
        broker.accepted_count() >= 2
    })
    .await;

    broker.set_stalled(false);
    assert_eq!(next(&mut sub).await, MqttEvent::Connected);
    until("the filter is subscribed again", || {
        !broker.subscriptions().is_empty()
    })
    .await;
    broker.publish("home/a", "back", false);
    assert_eq!(next_message(&mut sub).await.payload, b"back");
}

#[tokio::test]
async fn wrong_credentials_keep_retrying_without_connecting() {
    let broker = MockBroker::start_with(0, Some(("casita", "right"))).await;
    let (_trigger, shutdown) = shutdown::channel();
    let mut bad = options(broker.port());
    bad.credentials = Some(("casita".into(), "wrong".into()));
    let (client, _task) = MqttClient::spawn(bad, shutdown.clone());
    until("several attempts were refused", || {
        broker.accepted_count() >= 3
    })
    .await;
    assert!(!*client.connected().borrow());
    assert_eq!(broker.client_count(), 0);

    let mut good = options(broker.port());
    good.credentials = Some(("casita".into(), "right".into()));
    let (client, _task) = MqttClient::spawn(good, shutdown);
    let mut connected = client.connected();
    timeout(WAIT, connected.wait_for(|c| *c))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn shutdown_disconnects_cleanly_and_ends_subscriptions() {
    let broker = MockBroker::start().await;
    let (trigger, shutdown) = shutdown::channel();
    let (client, task) = MqttClient::spawn(options(broker.port()), shutdown);
    let mut sub = client.subscribe(&filters(&["home/#"]));
    assert_eq!(next(&mut sub).await, MqttEvent::Connected);

    trigger.trigger();
    timeout(WAIT, task).await.expect("task stops").unwrap();
    assert_eq!(next(&mut sub).await, MqttEvent::Disconnected);
    until("the broker saw the client leave", || {
        broker.client_count() == 0
    })
    .await;
    drop(client);
    assert_eq!(timeout(WAIT, sub.recv()).await.unwrap(), None);
}

#[tokio::test]
async fn publishing_needs_a_write_token() {
    let broker = MockBroker::start().await;
    let (_trigger, shutdown) = shutdown::channel();
    let (client, _task) = MqttClient::spawn(options(broker.port()), shutdown);
    let mut connected = client.connected();
    timeout(WAIT, connected.wait_for(|c| *c))
        .await
        .unwrap()
        .unwrap();

    // Read-only: there is no token, so publish() cannot even be called.
    assert!(CommandGate::new(true).authorize().is_err());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(broker.received().is_empty());

    let token = CommandGate::new(false).authorize().unwrap();
    client
        .publish(&token, "cmd/x", b"on", Delivery::AtLeastOnce, false)
        .unwrap();
    client
        .publish(&token, "cmd/y", b"1", Delivery::AtMostOnce, false)
        .unwrap();
    until("the publishes arrived", || broker.received().len() == 2).await;
    assert_eq!(
        broker.received(),
        [
            ("cmd/x".to_owned(), b"on".to_vec()),
            ("cmd/y".to_owned(), b"1".to_vec())
        ]
    );
    assert_eq!(
        broker.received_delivery(),
        [
            ("cmd/x".to_owned(), 1, false),
            ("cmd/y".to_owned(), 0, false)
        ]
    );
}
