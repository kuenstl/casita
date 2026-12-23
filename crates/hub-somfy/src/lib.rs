//! Somfy RTS shades through an ESPSomfy-RTS bridge (an ESP32 with a CC1101
//! radio). The hub follows the bridge's WebSocket and, if allowed to, asks
//! it over HTTP to move a shade. It never speaks RTS itself.

mod adapter;
mod bridge;
#[cfg(feature = "test-util")]
pub mod fake_bridge;
mod shade;

pub use adapter::{ADAPTER, SomfyAdapter, SomfyOptions, Timing};
pub use bridge::{Bridge, BridgeError, Press};
