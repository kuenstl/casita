//! Somfy RTS shades through an ESPSomfy-RTS bridge (an ESP32 with a CC1101
//! radio) that talks MQTT. The hub mirrors what the bridge publishes and, if
//! allowed to, asks it to move a shade. It never speaks RTS itself.

mod adapter;
mod shade;

pub use adapter::{ADAPTER, SomfyAdapter};
pub use shade::{Field, Shade, Topic, View, parse_topic};
