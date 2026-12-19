//! What the automation engine tells the rest of the hub about its rules.

use std::sync::{Arc, RwLock};

use serde::Serialize;

use crate::entity::Timestamp;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutomationStatus {
    pub name: String,
    /// False if switched off in the config or stopped by the loop guard.
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    pub last_fired: Option<Timestamp>,
    /// How often it fired since the hub started.
    pub fired: u64,
}

/// Shared, read-mostly list of automation statuses. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct AutomationBoard {
    rules: Arc<RwLock<Vec<AutomationStatus>>>,
}

impl AutomationBoard {
    pub fn set(&self, rules: Vec<AutomationStatus>) {
        *self.rules.write().unwrap_or_else(|e| e.into_inner()) = rules;
    }

    pub fn list(&self) -> Vec<AutomationStatus> {
        self.rules.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Changes the status at `index`, if there is one.
    pub fn update(&self, index: usize, change: impl FnOnce(&mut AutomationStatus)) {
        let mut rules = self.rules.write().unwrap_or_else(|e| e.into_inner());
        if let Some(status) = rules.get_mut(index) {
            change(status);
        }
    }
}
