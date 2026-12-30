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
//!
//! Commands reach adapters only through the [`CommandRouter`], which checks
//! the entity, asks the gate, and records every attempt for the audit log.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::entity::{EntityId, Timestamp};
use crate::store::StateStore;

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

/// The kinds of command an entity can accept; listed in its metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    TurnOn,
    TurnOff,
    Toggle,
    Open,
    Close,
    Stop,
    SetPosition,
    Play,
    SetVolume,
    SetSource,
    SetBrightness,
    SetTemperature,
    Lock,
    Unlock,
}

impl ActionKind {
    pub const SWITCH: [Self; 3] = [Self::TurnOn, Self::TurnOff, Self::Toggle];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TurnOn => "turn_on",
            Self::TurnOff => "turn_off",
            Self::Toggle => "toggle",
            Self::Open => "open",
            Self::Close => "close",
            Self::Stop => "stop",
            Self::SetPosition => "set_position",
            Self::Play => "play",
            Self::SetVolume => "set_volume",
            Self::SetSource => "set_source",
            Self::SetBrightness => "set_brightness",
            Self::SetTemperature => "set_temperature",
            Self::Lock => "lock",
            Self::Unlock => "unlock",
        }
    }
}

/// Where a radio's sound comes from. Only what the hub can switch to; a
/// radio may play from elsewhere (DAB, a cable).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    InternetRadio,
    Spotify,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InternetRadio => "internet_radio",
            Self::Spotify => "spotify",
        }
    }
}

/// A temperature in tenths of a degree Celsius; written as `21.5`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct Celsius(i16);

impl Celsius {
    /// No thermostat goes further; its own limits are narrower.
    const RANGE: std::ops::RangeInclusive<f64> = 0.0..=50.0;

    pub fn degrees(self) -> f64 {
        f64::from(self.0) / 10.0
    }
}

impl TryFrom<f64> for Celsius {
    type Error = String;

    fn try_from(degrees: f64) -> Result<Self, Self::Error> {
        if Self::RANGE.contains(&degrees) {
            Ok(Self((degrees * 10.0).round() as i16))
        } else {
            Err(format!("temperature {degrees} is out of range (0 to 50)"))
        }
    }
}

impl From<Celsius> for f64 {
    fn from(temperature: Celsius) -> Self {
        temperature.degrees()
    }
}

/// What to do to an entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    TurnOn,
    TurnOff,
    Toggle,
    Open,
    Close,
    Stop,
    /// Percent open: 0 = closed, 100 = fully open.
    SetPosition {
        position: u8,
    },
    /// Switch a radio on and, where given, pick a saved station (its
    /// number as on the radio, from 1) and set the volume in percent.
    Play {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preset: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        volume: Option<u8>,
    },
    /// Volume in percent of the device's own scale.
    SetVolume {
        volume: u8,
    },
    /// `input`, because in the command log `source` is who asked.
    SetSource {
        input: Source,
    },
    /// Percent, 1..=100. Switches the light on.
    SetBrightness {
        brightness: u8,
    },
    /// What a thermostat heats up to.
    SetTemperature {
        temperature: Celsius,
    },
    Lock,
    Unlock,
}

/// What an action may carry, as written in the config file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActionParts {
    pub position: Option<u8>,
    pub preset: Option<u8>,
    pub volume: Option<u8>,
    pub input: Option<Source>,
    pub brightness: Option<u8>,
    pub temperature: Option<Celsius>,
}

impl Action {
    pub fn kind(self) -> ActionKind {
        match self {
            Self::TurnOn => ActionKind::TurnOn,
            Self::TurnOff => ActionKind::TurnOff,
            Self::Toggle => ActionKind::Toggle,
            Self::Open => ActionKind::Open,
            Self::Close => ActionKind::Close,
            Self::Stop => ActionKind::Stop,
            Self::SetPosition { .. } => ActionKind::SetPosition,
            Self::Play { .. } => ActionKind::Play,
            Self::SetVolume { .. } => ActionKind::SetVolume,
            Self::SetSource { .. } => ActionKind::SetSource,
            Self::SetBrightness { .. } => ActionKind::SetBrightness,
            Self::SetTemperature { .. } => ActionKind::SetTemperature,
            Self::Lock => ActionKind::Lock,
            Self::Unlock => ActionKind::Unlock,
        }
    }

    /// Builds an action from its kind and what is given with it, as
    /// written in the config file.
    pub fn from_parts(kind: ActionKind, parts: ActionParts) -> Result<Self, InvalidAction> {
        let ActionParts {
            position,
            preset,
            volume,
            input,
            brightness,
            temperature,
        } = parts;
        let takes_volume = matches!(kind, ActionKind::Play | ActionKind::SetVolume);
        if (preset.is_some() && kind != ActionKind::Play) || (volume.is_some() && !takes_volume) {
            return Err(InvalidAction::PlayPartsUnexpected(kind));
        }
        if input.is_some() && kind != ActionKind::SetSource {
            return Err(InvalidAction::SourceUnexpected(kind));
        }
        if brightness.is_some() && kind != ActionKind::SetBrightness {
            return Err(InvalidAction::BrightnessUnexpected(kind));
        }
        if temperature.is_some() && kind != ActionKind::SetTemperature {
            return Err(InvalidAction::TemperatureUnexpected(kind));
        }
        let action = match (kind, position) {
            (ActionKind::SetPosition, Some(position)) => Self::SetPosition { position },
            (ActionKind::SetPosition, None) => return Err(InvalidAction::PositionMissing),
            (_, Some(_)) => return Err(InvalidAction::PositionUnexpected(kind)),
            (ActionKind::Play, None) => Self::Play { preset, volume },
            (ActionKind::SetVolume, None) => Self::SetVolume {
                volume: volume.ok_or(InvalidAction::VolumeMissing)?,
            },
            (ActionKind::SetSource, None) => Self::SetSource {
                input: input.ok_or(InvalidAction::SourceMissing)?,
            },
            (ActionKind::SetBrightness, None) => Self::SetBrightness {
                brightness: brightness.ok_or(InvalidAction::BrightnessMissing)?,
            },
            (ActionKind::SetTemperature, None) => Self::SetTemperature {
                temperature: temperature.ok_or(InvalidAction::TemperatureMissing)?,
            },
            (ActionKind::Lock, None) => Self::Lock,
            (ActionKind::Unlock, None) => Self::Unlock,
            (ActionKind::TurnOn, None) => Self::TurnOn,
            (ActionKind::TurnOff, None) => Self::TurnOff,
            (ActionKind::Toggle, None) => Self::Toggle,
            (ActionKind::Open, None) => Self::Open,
            (ActionKind::Close, None) => Self::Close,
            (ActionKind::Stop, None) => Self::Stop,
        };
        action.validate()?;
        Ok(action)
    }

    pub fn validate(self) -> Result<(), InvalidAction> {
        match self {
            Self::SetPosition { position } if position > 100 => {
                Err(InvalidAction::PositionOutOfRange(position))
            }
            Self::Play {
                preset: Some(preset),
                ..
            } if !(1..=99).contains(&preset) => Err(InvalidAction::PresetOutOfRange(preset)),
            Self::Play {
                volume: Some(volume),
                ..
            }
            | Self::SetVolume { volume }
                if volume > 100 =>
            {
                Err(InvalidAction::VolumeOutOfRange(volume))
            }
            Self::SetBrightness { brightness } if !(1..=100).contains(&brightness) => {
                Err(InvalidAction::BrightnessOutOfRange(brightness))
            }
            _ => Ok(()),
        }
    }
}

impl std::fmt::Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SetPosition { position } => write!(f, "set_position {position}"),
            Self::Play { preset, volume } => {
                f.write_str("play")?;
                if let Some(preset) = preset {
                    write!(f, " preset {preset}")?;
                }
                if let Some(volume) = volume {
                    write!(f, " volume {volume}")?;
                }
                Ok(())
            }
            Self::SetVolume { volume } => write!(f, "set_volume {volume}"),
            Self::SetSource { input } => write!(f, "set_source {}", input.as_str()),
            Self::SetBrightness { brightness } => write!(f, "set_brightness {brightness}"),
            Self::SetTemperature { temperature } => {
                write!(f, "set_temperature {}", temperature.degrees())
            }
            other => f.write_str(other.kind().as_str()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidAction {
    #[error("brightness {0} is out of range (1 to 100)")]
    BrightnessOutOfRange(u8),
    #[error("set_brightness needs a brightness")]
    BrightnessMissing,
    #[error("{} takes no brightness", .0.as_str())]
    BrightnessUnexpected(ActionKind),
    #[error("set_temperature needs a temperature")]
    TemperatureMissing,
    #[error("{} takes no temperature", .0.as_str())]
    TemperatureUnexpected(ActionKind),
    #[error("position {0} is out of range (0 to 100)")]
    PositionOutOfRange(u8),
    #[error("set_position needs a position")]
    PositionMissing,
    #[error("{} takes no position", .0.as_str())]
    PositionUnexpected(ActionKind),
    #[error("preset {0} is out of range (1 to 99)")]
    PresetOutOfRange(u8),
    #[error("volume {0} is out of range (0 to 100)")]
    VolumeOutOfRange(u8),
    #[error("{} takes no preset or volume", .0.as_str())]
    PlayPartsUnexpected(ActionKind),
    #[error("set_volume needs a volume")]
    VolumeMissing,
    #[error("set_source needs an input (internet_radio or spotify)")]
    SourceMissing,
    #[error("{} takes no input", .0.as_str())]
    SourceUnexpected(ActionKind),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub entity: EntityId,
    #[serde(flatten)]
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    #[error("unknown entity {0}")]
    UnknownEntity(EntityId),
    #[error("{0}")]
    Invalid(#[from] InvalidAction),
    #[error("{entity} does not accept {}", .action.as_str())]
    Unsupported {
        entity: EntityId,
        action: ActionKind,
    },
    #[error("{0} is unavailable")]
    Unavailable(EntityId),
    #[error("{0}")]
    ReadOnly(#[from] ReadOnly),
    #[error("no adapter is running for {0}")]
    NoAdapter(EntityId),
    #[error("device refused: {0}")]
    Rejected(String),
    #[error("no answer from the device in time")]
    Timeout,
}

impl CommandError {
    /// A short stable code, used in the API and the audit log.
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownEntity(_) => "unknown_entity",
            Self::Invalid(_) => "invalid",
            Self::Unsupported { .. } => "unsupported",
            Self::Unavailable(_) => "unavailable",
            Self::ReadOnly(_) => "read_only",
            Self::NoAdapter(_) => "no_adapter",
            Self::Rejected(_) => "rejected",
            Self::Timeout => "timeout",
        }
    }
}

/// A command on its way to an adapter, with the proof that it may be sent.
#[derive(Debug)]
pub struct CommandRequest {
    pub command: Command,
    pub token: WriteToken,
    /// `Ok` once the device accepted the command; the error text otherwise.
    pub reply: oneshot::Sender<Result<(), String>>,
}

/// One command attempt, as kept in the audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRecord {
    pub at: Timestamp,
    /// Who asked: `api` or `automation:<name>`.
    pub source: String,
    #[serde(flatten)]
    pub command: Command,
    /// `ok`, `dry_run` or a [`CommandError::code`].
    pub result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// [`CommandRecord::result`] of a command the device accepted.
pub const RESULT_OK: &str = "ok";
/// [`CommandRecord::result`] of a command that was only checked.
pub const RESULT_DRY_RUN: &str = "dry_run";

struct RouterInner {
    store: StateStore,
    gate: CommandGate,
    timeout: Duration,
    adapters: RwLock<HashMap<String, mpsc::Sender<CommandRequest>>>,
    audit: broadcast::Sender<CommandRecord>,
}

/// The only way to send a command to a device. Cheap to clone.
#[derive(Clone)]
pub struct CommandRouter {
    inner: Arc<RouterInner>,
}

impl CommandRouter {
    pub fn new(store: StateStore, gate: CommandGate) -> Self {
        Self::with_timeout(store, gate, Duration::from_secs(5))
    }

    pub fn with_timeout(store: StateStore, gate: CommandGate, timeout: Duration) -> Self {
        let (audit, _) = broadcast::channel(256);
        Self {
            inner: Arc::new(RouterInner {
                store,
                gate,
                timeout,
                adapters: RwLock::default(),
                audit,
            }),
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.inner.gate.is_read_only()
    }

    /// Called by an adapter to receive the commands for its entities.
    pub fn register(&self, adapter: &str) -> mpsc::Receiver<CommandRequest> {
        let (tx, rx) = mpsc::channel(32);
        self.inner
            .adapters
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(adapter.to_owned(), tx);
        rx
    }

    /// Every attempt, for the audit log.
    pub fn audit(&self) -> broadcast::Receiver<CommandRecord> {
        self.inner.audit.subscribe()
    }

    /// Whether the command could be sent right now, without sending it.
    pub fn check(&self, command: &Command) -> Result<(), CommandError> {
        command.action.validate()?;
        let entity = self
            .inner
            .store
            .get(&command.entity)
            .ok_or_else(|| CommandError::UnknownEntity(command.entity.clone()))?;
        let action = command.action.kind();
        if !entity.info.commands.contains(&action) {
            return Err(CommandError::Unsupported {
                entity: command.entity.clone(),
                action,
            });
        }
        if !entity.available {
            return Err(CommandError::Unavailable(command.entity.clone()));
        }
        Ok(())
    }

    /// Sends a command and waits until the device accepted it. While the
    /// hub is read-only this fails before any adapter is involved.
    pub async fn send(&self, source: &str, command: Command) -> Result<(), CommandError> {
        let result = self.deliver(&command).await;
        let (code, detail) = match &result {
            Ok(()) => (RESULT_OK, None),
            Err(err) => (err.code(), Some(err.to_string())),
        };
        self.record(source, command, code, detail);
        result
    }

    /// Checks a command and records that it would have been sent.
    pub fn dry_run(&self, source: &str, command: Command) -> Result<(), CommandError> {
        let result = self.check(&command);
        let (code, detail) = match &result {
            Ok(()) => (RESULT_DRY_RUN, None),
            Err(err) => (err.code(), Some(err.to_string())),
        };
        self.record(source, command, code, detail);
        result
    }

    async fn deliver(&self, command: &Command) -> Result<(), CommandError> {
        self.check(command)?;
        let token = self.inner.gate.authorize()?;
        let adapter = self
            .inner
            .adapters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(command.entity.adapter())
            .cloned()
            .ok_or_else(|| CommandError::NoAdapter(command.entity.clone()))?;
        let (reply, answer) = oneshot::channel();
        let request = CommandRequest {
            command: command.clone(),
            token,
            reply,
        };
        let exchange = async {
            adapter
                .send(request)
                .await
                .map_err(|_| CommandError::NoAdapter(command.entity.clone()))?;
            match answer.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(reason)) => Err(CommandError::Rejected(reason)),
                // The adapter dropped the request, e.g. the device went away.
                Err(_) => Err(CommandError::Unavailable(command.entity.clone())),
            }
        };
        tokio::time::timeout(self.inner.timeout, exchange)
            .await
            .unwrap_or(Err(CommandError::Timeout))
    }

    fn record(&self, source: &str, command: Command, result: &str, detail: Option<String>) {
        let _ = self.inner.audit.send(CommandRecord {
            at: Timestamp::now(),
            source: source.to_owned(),
            command,
            result: result.to_owned(),
            detail,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{DeviceInfo, EntityInfo, EntityKind, EntityState};
    use serde_json::json;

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

    #[test]
    fn command_json_shape() {
        let command: Command = serde_json::from_value(
            json!({"entity": "shelly.dev.cover_0", "action": "set_position", "position": 40}),
        )
        .unwrap();
        assert_eq!(command.action, Action::SetPosition { position: 40 });
        assert_eq!(
            serde_json::to_value(Action::TurnOn).unwrap(),
            json!({"action": "turn_on"})
        );
        for bad in [
            json!({"action": "explode"}),
            json!({"action": "set_position"}),
            json!({"action": "set_position", "position": 300}),
        ] {
            assert!(
                serde_json::from_value::<Action>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    fn position(position: u8) -> ActionParts {
        ActionParts {
            position: Some(position),
            ..ActionParts::default()
        }
    }

    #[test]
    fn play_carries_an_optional_preset_and_volume() {
        let parts = |preset, volume| ActionParts {
            preset,
            volume,
            ..ActionParts::default()
        };
        assert_eq!(
            Action::from_parts(ActionKind::Play, parts(Some(2), Some(100))),
            Ok(Action::Play {
                preset: Some(2),
                volume: Some(100)
            })
        );
        assert_eq!(
            Action::from_parts(ActionKind::Play, ActionParts::default()),
            Ok(Action::Play {
                preset: None,
                volume: None
            })
        );
        assert_eq!(
            Action::from_parts(ActionKind::Play, parts(Some(0), None)),
            Err(InvalidAction::PresetOutOfRange(0))
        );
        assert_eq!(
            Action::from_parts(ActionKind::Play, parts(None, Some(101))),
            Err(InvalidAction::VolumeOutOfRange(101))
        );
        assert_eq!(
            Action::from_parts(ActionKind::Play, position(5)),
            Err(InvalidAction::PositionUnexpected(ActionKind::Play))
        );
        assert_eq!(
            Action::from_parts(ActionKind::TurnOn, parts(None, Some(50))),
            Err(InvalidAction::PlayPartsUnexpected(ActionKind::TurnOn))
        );

        let play = Action::Play {
            preset: Some(2),
            volume: None,
        };
        assert_eq!(play.to_string(), "play preset 2");
        assert_eq!(
            serde_json::to_value(play).unwrap(),
            json!({"action": "play", "preset": 2})
        );
        assert_eq!(
            serde_json::from_value::<Action>(json!({"action": "play", "volume": 80})).unwrap(),
            Action::Play {
                preset: None,
                volume: Some(80)
            }
        );
    }

    #[test]
    fn brightness_and_temperature_are_checked_wherever_they_come_from() {
        let action = |json| serde_json::from_value::<Action>(json);
        let warm = action(json!({"action": "set_temperature", "temperature": 21.5})).unwrap();
        assert_eq!(warm.to_string(), "set_temperature 21.5");
        assert_eq!(
            serde_json::to_value(warm).unwrap(),
            json!({"action": "set_temperature", "temperature": 21.5})
        );
        for degrees in [-1.0, 50.1, 1e9] {
            let bad = json!({"action": "set_temperature", "temperature": degrees});
            assert!(action(bad).is_err(), "{degrees}");
        }
        for brightness in [0, 101] {
            assert_eq!(
                Action::SetBrightness { brightness }.validate(),
                Err(InvalidAction::BrightnessOutOfRange(brightness))
            );
        }
        let parts = ActionParts {
            brightness: Some(40),
            ..ActionParts::default()
        };
        assert_eq!(
            Action::from_parts(ActionKind::SetBrightness, parts),
            Ok(Action::SetBrightness { brightness: 40 })
        );
        assert_eq!(
            Action::from_parts(ActionKind::TurnOn, parts),
            Err(InvalidAction::BrightnessUnexpected(ActionKind::TurnOn))
        );
        assert_eq!(
            Action::from_parts(ActionKind::SetTemperature, ActionParts::default()),
            Err(InvalidAction::TemperatureMissing)
        );
    }

    #[test]
    fn actions_from_config_parts() {
        assert_eq!(
            Action::from_parts(ActionKind::Close, ActionParts::default()),
            Ok(Action::Close)
        );
        assert_eq!(
            Action::from_parts(ActionKind::SetPosition, position(101)),
            Err(InvalidAction::PositionOutOfRange(101))
        );
        assert_eq!(
            Action::from_parts(ActionKind::SetPosition, ActionParts::default()),
            Err(InvalidAction::PositionMissing)
        );
        assert_eq!(
            Action::from_parts(ActionKind::TurnOn, position(1)),
            Err(InvalidAction::PositionUnexpected(ActionKind::TurnOn))
        );
    }

    fn switch_id() -> EntityId {
        EntityId::new("fake", "dev", "switch_0")
    }

    fn store_with_switch(available: bool) -> StateStore {
        let store = StateStore::default();
        store.upsert(EntityInfo {
            id: switch_id(),
            kind: EntityKind::Switch,
            name: "Switch".into(),
            device: DeviceInfo {
                name: "Dev".into(),
                manufacturer: None,
                model: None,
            },
            class: None,
            unit: None,
            commands: ActionKind::SWITCH.to_vec(),
        });
        if available {
            store
                .set_state(
                    &switch_id(),
                    EntityState::Switch { on: false },
                    Timestamp(1),
                )
                .unwrap();
        }
        store
    }

    fn turn_on() -> Command {
        Command {
            entity: switch_id(),
            action: Action::TurnOn,
        }
    }

    /// An adapter that answers every request with `answer`.
    fn adapter(router: &CommandRouter, answer: Result<(), String>) -> mpsc::Receiver<Command> {
        let mut requests = router.register("fake");
        let (seen_tx, seen) = mpsc::channel(8);
        tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                let _ = seen_tx.send(request.command).await;
                let _ = request.reply.send(answer.clone());
            }
        });
        seen
    }

    #[tokio::test]
    async fn read_only_router_never_reaches_the_adapter() {
        let router = CommandRouter::new(store_with_switch(true), CommandGate::new(true));
        let mut seen = adapter(&router, Ok(()));
        let mut audit = router.audit();

        let err = router.send("api", turn_on()).await.unwrap_err();
        assert_eq!(err, CommandError::ReadOnly(ReadOnly));
        assert!(seen.try_recv().is_err(), "the adapter must see nothing");
        let record = audit.try_recv().unwrap();
        assert_eq!(
            (record.source.as_str(), record.result.as_str()),
            ("api", "read_only")
        );
    }

    #[tokio::test]
    async fn dry_run_checks_and_records_but_sends_nothing() {
        let router = CommandRouter::new(store_with_switch(true), CommandGate::new(true));
        let mut seen = adapter(&router, Ok(()));
        let mut audit = router.audit();

        router.dry_run("automation:test", turn_on()).unwrap();
        assert!(seen.try_recv().is_err());
        assert_eq!(audit.try_recv().unwrap().result, RESULT_DRY_RUN);
    }

    #[tokio::test]
    async fn accepted_command_is_delivered_and_recorded() {
        let router = CommandRouter::new(store_with_switch(true), CommandGate::new(false));
        let mut seen = adapter(&router, Ok(()));
        let mut audit = router.audit();

        router.send("api", turn_on()).await.unwrap();
        assert_eq!(seen.recv().await.unwrap(), turn_on());
        let record = audit.try_recv().unwrap();
        assert_eq!(record.result, RESULT_OK);
        assert_eq!(record.detail, None);
    }

    #[tokio::test]
    async fn refusals_are_reported_with_their_reason() {
        let router = CommandRouter::new(store_with_switch(true), CommandGate::new(false));
        let _seen = adapter(&router, Err("overpower".into()));
        assert_eq!(
            router.send("api", turn_on()).await,
            Err(CommandError::Rejected("overpower".into()))
        );
    }

    #[tokio::test]
    async fn commands_are_checked_against_the_entity() {
        let router = CommandRouter::new(store_with_switch(false), CommandGate::new(false));
        let mut seen = adapter(&router, Ok(()));

        assert_eq!(
            router.send("api", turn_on()).await,
            Err(CommandError::Unavailable(switch_id()))
        );
        let open = Command {
            entity: switch_id(),
            action: Action::Open,
        };
        assert_eq!(
            router.send("api", open).await.unwrap_err().code(),
            "unsupported"
        );
        let unknown = Command {
            entity: EntityId::new("fake", "dev", "nope"),
            action: Action::TurnOn,
        };
        assert_eq!(
            router.send("api", unknown).await.unwrap_err().code(),
            "unknown_entity"
        );
        assert!(seen.try_recv().is_err());
    }

    #[tokio::test]
    async fn missing_or_silent_adapters_fail_cleanly() {
        let store = store_with_switch(true);
        let router = CommandRouter::with_timeout(
            store.clone(),
            CommandGate::new(false),
            Duration::from_millis(50),
        );
        assert_eq!(
            router.send("api", turn_on()).await.unwrap_err().code(),
            "no_adapter"
        );
        // Registered, but never answers.
        let mut requests = router.register("fake");
        let send = router.send("api", turn_on());
        let hold = async {
            let request = requests.recv().await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(request);
        };
        let (result, ()) = tokio::join!(send, hold);
        assert_eq!(result, Err(CommandError::Timeout));
    }

    #[test]
    fn volume_and_source_are_built_and_logged() {
        let parts = |volume, input| ActionParts {
            volume,
            input,
            ..ActionParts::default()
        };
        let source = Action::SetSource {
            input: Source::Spotify,
        };
        assert_eq!(
            Action::from_parts(ActionKind::SetSource, parts(None, Some(Source::Spotify))),
            Ok(source)
        );
        assert_eq!(
            Action::from_parts(ActionKind::SetVolume, parts(Some(30), None)),
            Ok(Action::SetVolume { volume: 30 })
        );
        for (kind, volume, input) in [
            (ActionKind::SetSource, None, None),
            (ActionKind::SetSource, Some(1), Some(Source::Spotify)),
            (ActionKind::SetVolume, None, None),
            (ActionKind::SetVolume, Some(101), None),
            (ActionKind::TurnOn, None, Some(Source::Spotify)),
        ] {
            assert!(
                Action::from_parts(kind, parts(volume, input)).is_err(),
                "{kind:?} {volume:?} {input:?}"
            );
        }

        // Who asked and what was chosen are both in the log.
        let record = CommandRecord {
            at: Timestamp(1),
            source: "api".into(),
            command: Command {
                entity: EntityId::new("radio", "kitchen", "source"),
                action: source,
            },
            result: RESULT_OK.into(),
            detail: None,
        };
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains(r#""input":"spotify""#), "{json}");
        assert_eq!(
            serde_json::from_str::<CommandRecord>(&json).unwrap(),
            record
        );
    }
}
