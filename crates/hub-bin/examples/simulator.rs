//! A pretend house for trying the hub without real devices: an MQTT broker
//! with a simulated Zigbee2MQTT bridge, and one fake Shelly Plus 1PM.
//!
//! ```sh
//! cargo run -p hub-bin --example simulator
//! ```
//!
//! It prints a config to use with `casita`. Humidity rises and falls so
//! there is something to watch, and every command the hub sends is printed.
//! With `read_only = true` in the hub's config there must be none.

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

/// One shade of a pretend ESPSomfy-RTS bridge. Like the real one it only
/// knows where a shade is by timing its travel.
struct Shade {
    id: u8,
    name: &'static str,
    shade_type: u8,
    flip_position: bool,
    /// Percent closed, as the bridge counts.
    position: i16,
    target: i16,
}

impl Shade {
    fn new(id: u8, name: &'static str, shade_type: u8, flip_position: bool) -> Self {
        Self {
            id,
            name,
            shade_type,
            flip_position,
            position: 0,
            target: 0,
        }
    }

    /// The firmware's `transformPosition`: both for what it publishes and
    /// for targets it is given.
    fn transform(&self, position: i16) -> i16 {
        if self.flip_position {
            100 - position
        } else {
            position
        }
    }

    fn publish(&self, broker: &MockBroker, field: &str, value: impl ToString) {
        let topic = format!("somfy/shades/{}/{field}", self.id);
        broker.publish(&topic, value.to_string(), true);
    }

    fn announce(&self, broker: &MockBroker) {
        self.publish(broker, "shadeId", self.id);
        self.publish(broker, "name", self.name);
        self.publish(broker, "shadeType", self.shade_type);
        self.publish(broker, "flipPosition", self.flip_position);
        self.publish_state(broker);
    }

    fn publish_state(&self, broker: &MockBroker) {
        let direction = (self.target - self.position).signum();
        self.publish(broker, "position", self.transform(self.position));
        self.publish(broker, "direction", direction);
        self.publish(broker, "target", self.transform(self.target));
    }

    fn command(&mut self, topic: &str, payload: &str) {
        let Some(command) = topic.strip_prefix(&format!("somfy/shades/{}/", self.id)) else {
            return;
        };
        let Ok(value) = payload.trim().parse::<i16>() else {
            return;
        };
        match command {
            "direction/set" if value < 0 => self.target = 0,
            "direction/set" if value > 0 => self.target = 100,
            // The "My" button: stop, or from rest go to the favourite.
            "direction/set" if self.target != self.position => self.target = self.position,
            "direction/set" => self.target = 50,
            "target/set" if (0..=100).contains(&value) => self.target = self.transform(value),
            _ => {}
        }
    }

    /// One tick of travel.
    fn step(&mut self, broker: &MockBroker) {
        if self.position == self.target {
            // Also reports a stop asked for since the last tick.
            self.publish(broker, "direction", 0);
            return;
        }
        let travel = (self.target - self.position).clamp(-20, 20);
        self.position += travel;
        self.publish_state(broker);
    }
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

    broker.publish("zigbee2mqtt/kitchen plug", r#"{"state":"OFF"}"#, true);
    broker.publish(
        "zigbee2mqtt/living blind",
        r#"{"state":"OPEN","position":100}"#,
        true,
    );
    let (mut plug_on, mut blind) = (false, 100u64);
    let mut shades = [
        Shade::new(1, "Bedroom shade", 0, false),
        Shade::new(2, "Terrace awning", 3, true),
    ];
    broker.publish("somfy/status", "online", true);
    for shade in &shades {
        shade.announce(&broker);
    }
    println!(
        "# simulator running; use this as casita.toml:\n\
         read_only = true\n\
         [mqtt]\nhost = \"127.0.0.1\"\nport = {}\n\
         [z2m]\nenabled = true\n\
         [somfy]\nenabled = true\n\
         [shelly]\nenabled = true\nmdns = false\n\
         [[shelly.device]]\nhost = \"{}\"\n\
         [[automation]]\nname = \"Fan on when humid\"\n\
         trigger = {{ entity = \"z2m.0x00124b002f8a11d2.humidity\", above = 58, for = \"4s\" }}\n\
         action = [\n  {{ entity = \"shelly.shellyplus1pm-aabbccddeeff.switch_0\", do = \"turn_on\" }},\n  \
         {{ notify = \"Bathroom humidity is {{value}} %, fan switched on\" }},\n]\n\
         [[automation]]\nname = \"Fan off when dry\"\n\
         trigger = {{ entity = \"z2m.0x00124b002f8a11d2.humidity\", below = 56 }}\n\
         action = [{{ entity = \"shelly.shellyplus1pm-aabbccddeeff.switch_0\", do = \"turn_off\" }}]\n\
         [dashboard]\nhidden = [\"*.linkquality\"]\n\
         [[room]]\nname = \"Bathroom\"\n\
         members = [\"z2m.0x00124b002f8a11d2\", \"shelly.shellyplus1pm-aabbccddeeff\"]\n\
         [[room]]\nname = \"Living room\"\n\
         members = [\"z2m.0xa4c138f06a1b2c3d\", \"z2m.0x00158d00018255df\"]\n\
         [[room]]\nname = \"Bedroom\"\nmembers = [\"somfy.somfy.shade_1\"]\n\
         [[room]]\nname = \"Terrace\"\nmembers = [\"somfy.somfy.shade_2\"]",
        broker.port(),
        shelly.address()
    );

    let mut tick = 0u32;
    let (mut seen_publishes, mut seen_calls) = (0, 0);
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        tick += 1;
        // A slow wave between 55 % and 60 %.
        let step = tick % 20;
        let humidity = 55.0 + f64::from(step.min(20 - step)) * 0.5;
        let reading =
            json!({"battery": 100, "humidity": humidity, "temperature": 21.5, "linkquality": 180});
        broker.publish("zigbee2mqtt/bathroom", reading.to_string(), false);
        let on = shelly.status("switch:0", "output") == json!(true);
        let power = if on { 41.5 } else { 0.0 };
        shelly.update_status(json!({"switch:0": {"id": 0, "apower": power}}));

        let published = broker.received();
        for (topic, payload) in &published[seen_publishes..] {
            eprintln!(
                "COMMAND via MQTT: {topic} {}",
                String::from_utf8_lossy(payload)
            );
            // Do what the device would, and report the new state.
            let request: Value = serde_json::from_slice(payload).unwrap_or_default();
            match topic.as_str() {
                "zigbee2mqtt/kitchen plug/set" => {
                    plug_on = match request["state"].as_str() {
                        Some("ON") => true,
                        Some("OFF") => false,
                        _ => !plug_on,
                    };
                    let state = if plug_on { "ON" } else { "OFF" };
                    let report = json!({ "state": state });
                    broker.publish("zigbee2mqtt/kitchen plug", report.to_string(), true);
                }
                "zigbee2mqtt/living blind/set" => {
                    blind = match (request["state"].as_str(), request["position"].as_u64()) {
                        (_, Some(position)) => position.min(100),
                        (Some("OPEN"), _) => 100,
                        (Some("CLOSE"), _) => 0,
                        _ => blind,
                    };
                    let state = if blind == 0 { "CLOSE" } else { "OPEN" };
                    let report = json!({ "state": state, "position": blind });
                    broker.publish("zigbee2mqtt/living blind", report.to_string(), true);
                }
                _ => {
                    for shade in &mut shades {
                        shade.command(topic, &String::from_utf8_lossy(payload));
                    }
                }
            }
        }
        seen_publishes = published.len();
        for shade in &mut shades {
            shade.step(&broker);
        }
        let calls = shelly.calls();
        for call in calls[seen_calls..]
            .iter()
            .filter(|call| !call.starts_with("Shelly.Get"))
        {
            eprintln!("COMMAND to Shelly: {call}");
        }
        seen_calls = calls.len();
    }
}
