//! Zigbee2MQTT adapter: discovers devices from the bridge topics and mirrors
//! their state into the hub. Read-only; it only ever subscribes.

mod adapter;
mod devices;

pub use adapter::{ADAPTER, Z2mAdapter};
pub use devices::{Device, EntitySpec, Extract, parse_devices};
