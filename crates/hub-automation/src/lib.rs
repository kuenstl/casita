//! Automations: rules from the config file that turn state changes and
//! times of day into commands.

pub mod alerts;
pub mod clock;
mod engine;
pub mod rule;

pub use alerts::OfflineAlerts;
pub use clock::{Clock, SystemClock};
pub use engine::Engine;
pub use rule::{Rule, RuleError, parse_rules};
