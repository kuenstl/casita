//! Shelly Gen2+ adapter: finds devices via mDNS or config, connects to each
//! device's WebSocket RPC endpoint and mirrors its status into the hub.
//!
//! Read-only: the only RPC methods this crate can send are the ones in
//! [`rpc::Method`], all of which only read.
//!
//! Protocol reference: the aioshelly library (used by Home Assistant) and the
//! real device payloads in `tests/fixtures`.

mod adapter;
pub mod auth;
mod connection;
pub mod discovery;
#[cfg(feature = "test-util")]
pub mod fake_device;
pub mod rpc;
pub mod status;

pub use adapter::{ShellyAdapter, ShellyOptions};
pub use discovery::Discovered;

/// Adapter name; the first part of every entity id it owns.
pub const ADAPTER: &str = "shelly";
