//! Mirrors each radio's power, source and volume and carries out commands.

use std::time::Duration;

use hub_core::command::{
    Action, ActionKind, Command, CommandRequest, CommandRouter, Source, WriteToken,
};
use hub_core::entity::{
    DeviceInfo, EntityId, EntityInfo, EntityKind, EntityState, SensorValue, Timestamp,
};
use hub_core::shutdown::Shutdown;
use hub_core::status::{Reporter, StatusBoard};
use hub_core::store::StateStore;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::fsapi::{self, FsError, Mode, Radio};

const ADAPTER: &str = "radio";
const KEY: &str = "power";
const SOURCE_KEY: &str = "source";
const VOLUME_KEY: &str = "volume";
const POLL_EVERY: Duration = Duration::from_secs(10);
/// One missed answer is not "gone": radios on Wi-Fi drop a request now
/// and then.
const MISSES_UNTIL_UNAVAILABLE: u8 = 2;
/// A radio that is waking up refuses some settings for a moment.
const RETRY_EVERY: Duration = Duration::from_millis(700);
const VOLUME_TRIES: u8 = 3;
const MODE_TRIES: u8 = 4;
const PRESET_TRIES: u8 = 8;

/// The radios to mirror.
#[derive(Debug, Clone, Default)]
pub struct RadioOptions {
    /// (id, name, host)
    pub radios: Vec<(String, String, String)>,
    pub pin: String,
    /// Shortens every wait; for tests.
    #[doc(hidden)]
    pub fast: bool,
}

struct Device {
    id: EntityId,
    source_id: EntityId,
    volume_id: EntityId,
    name: String,
    radio: Radio,
    on: Option<bool>,
    /// The radio's modes and volume steps, asked for once.
    modes: Option<Vec<Mode>>,
    steps: Option<u32>,
    misses: u8,
    /// Whether the last poll failed, so that it is logged once.
    silent: bool,
    status: Reporter,
}

impl Device {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            name: self.name.clone(),
            manufacturer: None,
            model: Some("Internet radio (Frontier Silicon)".into()),
        }
    }

    fn owns(&self, id: &EntityId) -> bool {
        [&self.id, &self.source_id, &self.volume_id].contains(&id)
    }
}

pub struct RadioAdapter {
    store: StateStore,
    devices: Vec<Device>,
    commands: Option<mpsc::Receiver<CommandRequest>>,
    poll_every: Duration,
    retry_every: Duration,
}

impl RadioAdapter {
    pub fn new(store: StateStore, options: RadioOptions) -> Result<Self, FsError> {
        let devices = options
            .radios
            .iter()
            .map(|(id, name, host)| {
                Ok(Device {
                    id: EntityId::new(ADAPTER, id, KEY),
                    source_id: EntityId::new(ADAPTER, id, SOURCE_KEY),
                    volume_id: EntityId::new(ADAPTER, id, VOLUME_KEY),
                    name: name.clone(),
                    radio: Radio::new(host, &options.pin)?,
                    on: None,
                    modes: None,
                    steps: None,
                    misses: 0,
                    silent: false,
                    status: Reporter::default(),
                })
            })
            .collect::<Result<_, FsError>>()?;
        let (poll_every, retry_every) = if options.fast {
            (Duration::from_millis(40), Duration::from_millis(20))
        } else {
            (POLL_EVERY, RETRY_EVERY)
        };
        Ok(Self {
            store,
            devices,
            commands: None,
            poll_every,
            retry_every,
        })
    }

    /// Lets the adapter take commands from `router`. Not calling this
    /// keeps it strictly read-only: it then only asks the radios for
    /// their state.
    pub fn with_commands(mut self, router: &CommandRouter) -> Self {
        self.commands = Some(router.register(ADAPTER));
        self
    }

    /// Reports for each radio whether it answers.
    pub fn with_status(mut self, board: &StatusBoard) -> Self {
        for device in &mut self.devices {
            device.status = board.minor(&format!("{ADAPTER}.{}", device.id.device()));
        }
        self
    }

    fn register(&self) {
        for device in &self.devices {
            self.store.upsert(EntityInfo {
                id: device.id.clone(),
                kind: EntityKind::Switch,
                name: device.name.clone(),
                device: device.info(),
                class: Some("radio".into()),
                unit: None,
                commands: vec![
                    ActionKind::TurnOn,
                    ActionKind::TurnOff,
                    ActionKind::Toggle,
                    ActionKind::Play,
                ],
            });
        }
    }

    async fn poll(store: &StateStore, device: &mut Device) {
        let now = Timestamp::now();
        match device.radio.get(fsapi::POWER).await {
            Ok(power) => {
                if device.silent {
                    info!(radio = %device.name, "radio answers again");
                }
                device.silent = false;
                device.misses = 0;
                device.status.up();
                device.on = Some(power != 0);
                let state = EntityState::Switch { on: power != 0 };
                if let Err(err) = store.set_state(&device.id, state, now) {
                    warn!(%err, "cannot store the radio's state");
                }
                Self::poll_source(store, device).await;
                Self::poll_volume(store, device).await;
            }
            Err(err) => {
                device.misses = device.misses.saturating_add(1);
                if device.misses < MISSES_UNTIL_UNAVAILABLE {
                    return;
                }
                if !device.silent {
                    warn!(radio = %device.name, %err, "radio does not answer");
                }
                device.silent = true;
                device.status.down(err.to_string());
                for id in [&device.id, &device.source_id, &device.volume_id] {
                    let _ = store.set_available(id, false, now);
                }
            }
        }
    }

    /// Source and volume are extras: a radio that does not tell them
    /// still switches on and off.
    async fn poll_source(store: &StateStore, device: &mut Device) {
        if device.modes.is_none() {
            let Ok(modes) = device.radio.modes().await else {
                return;
            };
            store.upsert(EntityInfo {
                id: device.source_id.clone(),
                kind: EntityKind::Sensor,
                name: format!("{} Source", device.name),
                device: device.info(),
                class: Some("source".into()),
                unit: None,
                commands: if modes.iter().any(|m| m.source.is_some() && m.selectable) {
                    vec![ActionKind::SetSource]
                } else {
                    Vec::new()
                },
            });
            device.modes = Some(modes);
        }
        let mode = device.radio.get(fsapi::MODE).await.ok().and_then(|key| {
            let modes = device.modes.as_ref()?;
            modes.iter().find(|mode| mode.key == key)
        });
        let state = mode.map(|mode| EntityState::Sensor {
            value: SensorValue::Text(
                mode.source
                    .map_or_else(|| mode.label.clone(), |s| s.as_str().to_owned()),
            ),
        });
        Self::store_extra(store, &device.source_id, state);
    }

    async fn poll_volume(store: &StateStore, device: &mut Device) {
        let steps = match device.steps {
            Some(steps) => steps,
            None => {
                let Ok(steps) = device.radio.get(fsapi::VOLUME_STEPS).await else {
                    return;
                };
                store.upsert(EntityInfo {
                    id: device.volume_id.clone(),
                    kind: EntityKind::Sensor,
                    name: format!("{} Volume", device.name),
                    device: device.info(),
                    class: Some("volume".into()),
                    unit: Some("%".into()),
                    commands: vec![ActionKind::SetVolume],
                });
                device.steps = Some(steps);
                steps
            }
        };
        let state = device.radio.get(fsapi::VOLUME).await.ok().map(|step| {
            let percent = fsapi::volume_percent(step, steps);
            EntityState::Sensor {
                value: SensorValue::Number(f64::from(percent)),
            }
        });
        Self::store_extra(store, &device.volume_id, state);
    }

    fn store_extra(store: &StateStore, id: &EntityId, state: Option<EntityState>) {
        let now = Timestamp::now();
        let result = match state {
            Some(state) => store.set_state(id, state, now),
            None => store.set_available(id, false, now),
        };
        if let Err(err) = result {
            warn!(%err, "cannot store the radio's state");
        }
    }

    async fn set_volume(
        radio: &Radio,
        token: &WriteToken,
        percent: u8,
        retry_every: Duration,
    ) -> Result<(), FsError> {
        let set = || async {
            let steps = radio.get(fsapi::VOLUME_STEPS).await?;
            radio.set(token, fsapi::MUTE, 0).await?;
            radio
                .set(token, fsapi::VOLUME, fsapi::volume_step(percent, steps))
                .await
        };
        retry(VOLUME_TRIES, retry_every, set).await
    }

    /// Switches to a source, and the radio on if it is off: choosing what
    /// to listen to means wanting to hear it.
    async fn set_source(
        device: &Device,
        source: Source,
        token: &WriteToken,
        retry_every: Duration,
    ) -> Result<(), String> {
        let key = device
            .modes
            .iter()
            .flatten()
            .find(|mode| mode.source == Some(source) && mode.selectable)
            .map(|mode| mode.key)
            .ok_or_else(|| format!("this radio has no {}", source.as_str()))?;
        let radio = &device.radio;
        if radio
            .get(fsapi::POWER)
            .await
            .map_err(|err| err.to_string())?
            == 0
        {
            radio
                .set(token, fsapi::POWER, 1)
                .await
                .map_err(|err| err.to_string())?;
        }
        retry(MODE_TRIES, retry_every, || {
            radio.set(token, fsapi::MODE, key)
        })
        .await
        .map_err(|err| format!("the source was not changed: {err}"))
    }

    /// Carries out the part of a command that must work for it to count
    /// as accepted. Returns the station still to be selected, if any.
    async fn command(
        device: &Device,
        command: &Command,
        token: &WriteToken,
        retry_every: Duration,
    ) -> Result<Option<u8>, String> {
        let radio = &device.radio;
        let kind = command.action.kind();
        let wanted = match kind {
            ActionKind::SetSource => &device.source_id,
            ActionKind::SetVolume => &device.volume_id,
            _ => &device.id,
        };
        if command.entity != *wanted {
            return Err(format!("{} cannot do {}", command.entity, kind.as_str()));
        }
        let power = |on: bool| async move {
            radio
                .set(token, fsapi::POWER, u32::from(on))
                .await
                .map_err(|err| err.to_string())
        };
        match command.action {
            Action::TurnOn => power(true).await.map(|()| None),
            Action::TurnOff => power(false).await.map(|()| None),
            Action::Toggle => {
                let on = match device.on {
                    Some(on) => on,
                    None => {
                        radio
                            .get(fsapi::POWER)
                            .await
                            .map_err(|err| err.to_string())?
                            != 0
                    }
                };
                power(!on).await.map(|()| None)
            }
            Action::Play { preset, volume } => {
                power(true).await?;
                if let Some(percent) = volume {
                    Self::set_volume(radio, token, percent, retry_every)
                        .await
                        .map_err(|err| format!("switched on, but the volume was not set: {err}"))?;
                }
                Ok(preset)
            }
            Action::SetVolume { volume } => Self::set_volume(radio, token, volume, retry_every)
                .await
                .map(|()| None)
                .map_err(|err| err.to_string()),
            Action::SetSource { input } => Self::set_source(device, input, token, retry_every)
                .await
                .map(|()| None),
            other => Err(format!(
                "{} cannot do {}",
                command.entity,
                other.kind().as_str()
            )),
        }
    }

    /// Picks a saved station; numbers count from 1 as on the radio's
    /// buttons, the radio counts from 0.
    async fn select(device: &Device, preset: u8, token: &WriteToken, retry_every: Duration) {
        let radio = &device.radio;
        let select = || async {
            // The radio only takes a selection while "navigation" is on,
            // and switches it off whenever its mode changes.
            radio.set(token, fsapi::NAV_STATE, 1).await?;
            radio
                .set(
                    token,
                    fsapi::SELECT_PRESET,
                    u32::from(preset.saturating_sub(1)),
                )
                .await
        };
        if let Err(err) = retry(PRESET_TRIES, retry_every, select).await {
            warn!(radio = %device.name, preset, %err, "radio is on, but the station was not selected");
        }
    }

    pub async fn run(mut self, shutdown: Shutdown) {
        self.register();
        let mut requests = self.commands.take();
        let mut tick = tokio::time::interval(self.poll_every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = shutdown.requested() => break,
                request = async {
                    match requests.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => match request {
                    // The caller gave up waiting: do not act late.
                    Some(request) if request.reply.is_closed() => {}
                    Some(request) => {
                        let Some(index) = self
                            .devices
                            .iter()
                            .position(|device| device.owns(&request.command.entity))
                        else {
                            let _ = request.reply.send(Err(format!("{} is not a radio", request.command.entity)));
                            continue;
                        };
                        let answer =
                            Self::command(&self.devices[index], &request.command, &request.token, self.retry_every).await;
                        let preset = answer.as_ref().ok().copied().flatten();
                        let _ = request.reply.send(answer.map(|_| ()));
                        if let Some(preset) = preset {
                            Self::select(&self.devices[index], preset, &request.token, self.retry_every).await;
                        }
                        Self::poll(&self.store, &mut self.devices[index]).await;
                    }
                    None => requests = None,
                },
                _ = tick.tick() => {
                    for device in &mut self.devices {
                        Self::poll(&self.store, device).await;
                    }
                }
            }
        }
    }
}

/// Runs `attempt` again while the radio's refusal is of the passing kind.
async fn retry<F, Fut>(tries: u8, pause: Duration, attempt: F) -> Result<(), FsError>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<(), FsError>>,
{
    let mut left = tries;
    loop {
        left = left.saturating_sub(1);
        match attempt().await {
            Err(err) if err.is_passing() && left > 0 => tokio::time::sleep(pause).await,
            other => return other,
        }
    }
}
