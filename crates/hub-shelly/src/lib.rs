//! Shelly Gen2+ adapter: finds devices via mDNS or config, connects to each
//! device's WebSocket RPC endpoint and mirrors its status into the hub.
//!
//! Reading needs no permission: [`rpc::Method`] lists the read methods.
//! A call that changes a device can only be built with a
//! `hub_core::command::WriteToken` (see [`rpc::Call::write`]), and commands
//! only arrive if the adapter was given a router with `with_commands`.
//!
//! Protocol reference: the official Shelly Gen2+ API docs, with the
//! aioshelly library as a second opinion, and the real device payloads in
//! `tests/fixtures`.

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
