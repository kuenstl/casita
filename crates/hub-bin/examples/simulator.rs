//! A pretend house for trying the hub without real devices: an MQTT broker
//! with a simulated Zigbee2MQTT bridge, and one fake Shelly Plus 1PM.
//!
//! ```sh
//! cargo run -p hub-bin --example simulator
//! ```
//!
//! It prints a config to use with `casita`. Humidity drifts and the Shelly
//! toggles every few seconds so there is something to watch.

use std::time::Duration;

use hub_mqtt::mock_broker::MockBroker;
use hub_shelly::fake_device::FakeShelly;
use serde_json::{Value, json};

const Z2M_DEVICES: &str = include_str!("../../hub-z2m/tests/fixtures/bridge_devices.json");
const SHELLY_INFO: &str = include_str!("../../hub-shelly/tests/fixtures/plus1pm/device_info.json");
const SHELLY_CONFIG: &str = include_str!("../../hub-shelly/tests/fixtures/plus1pm/config.json");
const SHELLY_STATUS: &str = include_str!("../../hub-shelly/tests/fixtures/plus1pm/status.json");

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("fixture is valid JSON")
}

#[tokio::main]
async fn main() {
    let mut ports = std::env::args()
        .skip(1)
        .map(|p| p.parse::<u16>().expect("port number"));
    let (mqtt_port, shelly_port) = (ports.next().unwrap_or(1883), ports.next().unwrap_or(8081));

    let broker = MockBroker::start_with(mqtt_port, None).await;
    broker.publish("zigbee2mqtt/bridge/state", r#"{"state":"online"}"#, true);
    broker.publish("zigbee2mqtt/bridge/devices", Z2M_DEVICES, true);
    broker.publish(
        "zigbee2mqtt/bathroom/availability",
        r#"{"state":"online"}"#,
        true,
    );
    let shelly = FakeShelly::start_with(
        shelly_port,
        parse(SHELLY_INFO),
        parse(SHELLY_CONFIG),
        parse(SHELLY_STATUS),
        None,
    )
    .await;

    println!(
        "# simulator running; use this as casita.toml:\n\
         read_only = true\n\
         [mqtt]\nhost = \"127.0.0.1\"\nport = {}\n\
         [z2m]\nenabled = true\n\
         [shelly]\nenabled = true\nmdns = false\n\
         [[shelly.device]]\nhost = \"{}\"",
        broker.port(),
        shelly.address()
    );

    let mut tick = 0u32;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        tick += 1;
        let humidity = 55.0 + f64::from(tick % 10) * 0.5;
        let reading =
            json!({"battery": 100, "humidity": humidity, "temperature": 21.5, "linkquality": 180});
        broker.publish("zigbee2mqtt/bathroom", reading.to_string(), false);
        let on = tick.is_multiple_of(2);
        let power = if on { 41.5 } else { 0.0 };
        shelly.update_status(json!({"switch:0": {"id": 0, "output": on, "apower": power}}));
        let published = broker.received();
        if !published.is_empty() {
            eprintln!(
                "WARNING: a client published {} message(s): {published:?}",
                published.len()
            );
        }
        let writes: Vec<_> = shelly
            .calls()
            .into_iter()
            .filter(|c| !c.starts_with("Shelly.Get"))
            .collect();
        if !writes.is_empty() {
            eprintln!("WARNING: the Shelly received non-read calls: {writes:?}");
        }
    }
}
