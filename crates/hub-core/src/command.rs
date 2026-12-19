//! The single choke point for anything that could change a device.
//!
//! Every transport that can write to a device (MQTT publish, a mutating
//! Shelly RPC call) requires a [`WriteToken`]. The only way to get one is
//! [`CommandGate::authorize`], which refuses while the hub is read-only.
//! The token cannot be built anywhere else:
//!
//! ```compile_fail
//! let token = hub_core::command::WriteToken { _private: () };
//! ```

/// Returned when a write is attempted while `read_only = true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("hub is read-only: commands are disabled")]
pub struct ReadOnly;

/// Proof that the hub is allowed to write to devices.
#[derive(Debug)]
pub struct WriteToken {
    _private: (),
}

/// Decides whether commands may be sent. Fixed for the life of the process.
#[derive(Debug, Clone, Copy)]
pub struct CommandGate {
    read_only: bool,
}

impl CommandGate {
    pub fn new(read_only: bool) -> Self {
        Self { read_only }
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn authorize(&self) -> Result<WriteToken, ReadOnly> {
        if self.read_only {
            Err(ReadOnly)
        } else {
            Ok(WriteToken { _private: () })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_gate_never_hands_out_a_token() {
        let gate = CommandGate::new(true);
        assert!(gate.is_read_only());
        for _ in 0..3 {
            assert_eq!(gate.authorize().unwrap_err(), ReadOnly);
        }
    }

    #[test]
    fn writable_gate_authorizes() {
        assert!(CommandGate::new(false).authorize().is_ok());
    }
}
