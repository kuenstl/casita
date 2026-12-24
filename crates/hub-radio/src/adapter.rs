//! Mirrors each radio's power state as a switch and carries out commands.

use std::time::Duration;

use hub_core::command::{Action, ActionKind, Command, CommandRequest, CommandRouter, WriteToken};
use hub_core::entity::{DeviceInfo, EntityId, EntityInfo, EntityKind, EntityState, Timestamp};
use hub_core::shutdown::Shutdown;
use hub_core::status::{Reporter, StatusBoard};
use hub_core::store::StateStore;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::fsapi::{self, FsError, Radio};

const ADAPTER: &str = "radio";
const KEY: &str = "power";
const POLL_EVERY: Duration = Duration::from_secs(10);
/// One missed answer is not "gone": radios on Wi-Fi drop a request now
/// and then.
const MISSES_UNTIL_UNAVAILABLE: u8 = 2;
/// A radio that is waking up refuses some settings for a moment.
const RETRY_EVERY: Duration = Duration::from_millis(700);
const VOLUME_TRIES: u8 = 3;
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
    name: String,
    radio: Radio,
    on: Option<bool>,
    misses: u8,
    /// Whether the last poll failed, so that it is logged once.
    silent: bool,
    status: Reporter,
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
                    name: name.clone(),
                    radio: Radio::new(host, &options.pin)?,
                    on: None,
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
    /// keeps it strictly read-only: it then only asks the radios whether
    /// they are on.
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
                device: DeviceInfo {
                    name: device.name.clone(),
                    manufacturer: None,
                    model: Some("Internet radio (Frontier Silicon)".into()),
                },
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
                let _ = store.set_available(&device.id, false, now);
            }
        }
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
                    let set = || async {
                        let steps = radio.get(fsapi::VOLUME_STEPS).await?;
                        radio.set(token, fsapi::MUTE, 0).await?;
                        radio
                            .set(token, fsapi::VOLUME, fsapi::volume_step(percent, steps))
                            .await
                    };
                    retry(VOLUME_TRIES, retry_every, set)
                        .await
                        .map_err(|err| format!("switched on, but the volume was not set: {err}"))?;
                }
                Ok(preset)
            }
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
                            .position(|device| device.id == request.command.entity)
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
