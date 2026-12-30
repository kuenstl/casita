//! casita: a small home automation hub.

mod backup;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use hub_api::{AppState, PushInfo};
use hub_automation::{Engine, OfflineAlerts, SystemClock, parse_rules};
use hub_camera::certificates::KnownKeys;
use hub_camera::check;
use hub_camera::video::VideoStream;
use hub_camera::{CameraAdapter, CameraOptions, CameraSpec, Protocol};
use hub_core::automation::AutomationBoard;
use hub_core::command::{CommandGate, CommandRouter};
use hub_core::config::{
    CameraProtocol, Config, ENV_CAMERA_PASSWORD, ENV_VAPID_PRIVATE_KEY, LogLevel,
};
use hub_core::notify::Notifier;
use hub_core::record::Recorder;
use hub_core::recordings::Recordings;
use hub_core::shutdown::{self, Shutdown};
use hub_core::status::StatusBoard;
use hub_core::store::StateStore;
use hub_history::{History, Outcome};
use hub_mqtt::{MqttClient, MqttOptions};
use hub_notify::{Push, VapidKey};
use hub_radio::{RadioAdapter, RadioOptions};
use hub_shelly::{ShellyAdapter, ShellyOptions};
use hub_somfy::{SomfyAdapter, SomfyOptions};
use hub_weather::WeatherAdapter;
use hub_z2m::Z2mAdapter;
use tokio::task::JoinSet;
use tracing::{error, info, warn};

/// How long tasks get to finish after a shutdown request.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

const USAGE: &str = "\
Usage: casita [--config <path>] [--record <dir>]

Options:
  -c, --config <path>  Config file (default: $CASITA_CONFIG or ./casita.toml)
      --record <dir>   Append every raw device message to <dir>/<adapter>.jsonl
      --healthcheck    Ask the running hub's /health and exit 0 if it answers
      --generate-vapid-key
                       Print a new key for CASITA_VAPID_PRIVATE_KEY and exit
      --check-camera [user@]host[:port]
                       Try a camera that speaks the app protocol: watch its
                       events (port 37777) and video (port 554) for
                       about a minute and a half, say what was
                       seen and exit. Password from CASITA_CAMERA_PASSWORD
      --copy-database <from> <to>
                       Copy the history database, also while the hub runs
  -h, --help           Show this help
  -V, --version        Show version";

enum Cli {
    Run {
        config: PathBuf,
        record: Option<PathBuf>,
    },
    Healthcheck {
        config: PathBuf,
    },
    GenerateVapidKey,
    CopyDatabase {
        from: PathBuf,
        to: PathBuf,
    },
    CheckCamera {
        user: String,
        host: String,
    },
    Help,
    Version,
}

fn parse_args(mut args: impl Iterator<Item = String>, env_config: Option<String>) -> Result<Cli> {
    let mut config = env_config.map(PathBuf::from);
    let mut record = None;
    let mut healthcheck = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Cli::Help),
            "-V" | "--version" => return Ok(Cli::Version),
            "--generate-vapid-key" => return Ok(Cli::GenerateVapidKey),
            "--copy-database" => {
                let mut path = || args.next().context("--copy-database needs two paths");
                return Ok(Cli::CopyDatabase {
                    from: path()?.into(),
                    to: path()?.into(),
                });
            }
            "--check-camera" => {
                let target = args.next().context("--check-camera needs an address")?;
                let (user, host) = target.split_once('@').unwrap_or(("admin", &target));
                if user.is_empty() || host.is_empty() {
                    bail!("--check-camera needs [user@]host[:port]");
                }
                return Ok(Cli::CheckCamera {
                    user: user.to_owned(),
                    host: host.to_owned(),
                });
            }
            "-c" | "--config" => {
                let path = args.next().context("--config needs a path")?;
                config = Some(path.into());
            }
            "--healthcheck" => healthcheck = true,
            "--record" => {
                let dir = args.next().context("--record needs a directory")?;
                record = Some(dir.into());
            }
            other => {
                if let Some(path) = other.strip_prefix("--config=") {
                    config = Some(path.into());
                } else if let Some(dir) = other.strip_prefix("--record=") {
                    record = Some(dir.into());
                } else {
                    bail!("unknown argument {other:?}");
                }
            }
        }
    }
    let config = config.unwrap_or_else(|| "casita.toml".into());
    Ok(if healthcheck {
        Cli::Healthcheck { config }
    } else {
        Cli::Run { config, record }
    })
}

fn init_tracing(level: LogLevel) {
    let level = match level {
        LogLevel::Trace => tracing::Level::TRACE,
        LogLevel::Debug => tracing::Level::DEBUG,
        LogLevel::Info => tracing::Level::INFO,
        LogLevel::Warn => tracing::Level::WARN,
        LogLevel::Error => tracing::Level::ERROR,
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .init();
}

/// Whether the hub is up: one plain HTTP request to our own API. The
/// install script waits for it.
fn healthcheck(config: &Config) -> Result<()> {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpStream};

    let mut address = config.api.listen;
    if address.ip().is_unspecified() {
        address = SocketAddr::from((Ipv4Addr::LOCALHOST, address.port()));
    }
    let limit = Duration::from_secs(3);
    let mut stream = TcpStream::connect_timeout(&address, limit)
        .with_context(|| format!("connect to {address}"))?;
    stream.set_read_timeout(Some(limit))?;
    stream.set_write_timeout(Some(limit))?;
    stream.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let status = response.lines().next().unwrap_or_default();
    if !status.contains(" 200 ") {
        bail!("unexpected answer from {address}: {status:?}");
    }
    Ok(())
}

/// Resolves on SIGINT (Ctrl-C) or SIGTERM (`systemctl stop`).
async fn wait_for_signal() -> Result<&'static str> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
    let mut terminate = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
    Ok(tokio::select! {
        _ = interrupt.recv() => "SIGINT",
        _ = terminate.recv() => "SIGTERM",
    })
}

/// Deletes old recordings, now and every hour.
async fn purge_recordings(recordings: Recordings, shutdown: Shutdown) {
    let mut hourly = tokio::time::interval(Duration::from_secs(3600));
    loop {
        tokio::select! {
            () = shutdown.requested() => return,
            _ = hourly.tick() => {}
        }
        let recordings = recordings.clone();
        let purge = move || recordings.purge(hub_core::entity::Timestamp::now());
        match hub_core::tasks::propagate(tokio::task::spawn_blocking(purge).await) {
            Some(Ok(0)) | None => {}
            Some(Ok(files)) => info!(files, "old recordings deleted"),
            Some(Err(err)) => warn!("cannot delete old recordings: {err}"),
        }
    }
}

/// Opens the database and runs the hub, noting there when it started and how
/// it ended.
async fn run(config: Config, recorder: Option<Arc<Recorder>>, shutdown: Shutdown) -> Result<()> {
    let status = StatusBoard::default();
    let history = History::open(&config.history.path)
        .await
        .with_context(|| format!("open history database {}", config.history.path.display()))?
        .with_status(status.part("history"));
    if let Some(last) = history.runs(1).await?.first() {
        let ago = Duration::from_millis(
            u64::try_from(status.started().millis() - last.last_alive.millis()).unwrap_or(0),
        );
        // Whole seconds: the last sign of life is no more exact.
        let ago = Duration::from_secs(ago.as_secs());
        match last.outcome {
            Outcome::Lost => warn!(
                ago = ?ago,
                "the last run ended without stopping: crash, kill or power cut"
            ),
            Outcome::Failed => warn!(
                ago = ?ago,
                "the last run failed: {}",
                last.failure.as_deref().unwrap_or("unknown")
            ),
            Outcome::Stopped | Outcome::Running => {}
        }
    }
    history.begin_run(env!("CARGO_PKG_VERSION")).await?;
    let result = run_hub(config, history.clone(), status, recorder, shutdown).await;
    let failure = result.as_ref().err().map(|err| format!("{err:#}"));
    if let Err(err) = history.end_run(failure.as_deref()).await {
        warn!("the end of this run was not recorded: {err}");
    }
    history.close().await;
    result
}

async fn run_hub(
    config: Config,
    history: History,
    status: StatusBoard,
    recorder: Option<Arc<Recorder>>,
    shutdown: Shutdown,
) -> Result<()> {
    let gate = CommandGate::new(config.read_only);
    if gate.is_read_only() {
        info!("read_only is on: no command can be sent to any device");
    } else {
        warn!("read_only is off: the API and automations can switch devices");
    }
    // Mistakes in the automations stop the start before anything runs.
    let rules = parse_rules(&config.automations)?;
    let offline_alerts = OfflineAlerts::new(&config.alerts, hub_core::entity::Timestamp::now())
        .map_err(|err| anyhow::anyhow!("invalid config: {err}"))?;
    let clock = SystemClock::new(config.timezone.as_deref())?;
    let store = StateStore::default();
    let commands = CommandRouter::new(store.clone(), gate);
    let automations = AutomationBoard::default();
    let notifier = Notifier::default();
    let notifications = &config.notifications;
    let push = match (&notifications.vapid_private_key, &notifications.contact) {
        (Some(key), Some(contact)) => {
            let key = VapidKey::from_base64url(key.expose())
                .map_err(|err| anyhow::anyhow!("{ENV_VAPID_PRIVATE_KEY}: {err}"))?;
            Some(Push::new(key, contact)?)
        }
        _ => None,
    };
    let mut tasks: JoinSet<&'static str> = JoinSet::new();

    // History first: restore last known states, then record everything the
    // adapters do from their very first update.
    let restored = history.restore_into(&store).await?;
    info!(
        path = %config.history.path.display(),
        restored,
        retention_days = config.history.retention_days,
        "history ready"
    );
    // The writer stops last so it also records the adapters shutting down.
    let (stop_history, history_shutdown) = shutdown::channel();
    let retention = Duration::from_secs(u64::from(config.history.retention_days) * 86_400);
    let mut history_writer =
        history.spawn_writer(&store, Some(commands.audit()), retention, history_shutdown);

    // Notifications are kept in the database and, with a VAPID key, pushed
    // to the subscribed browsers.
    match &push {
        Some(_) => info!("web push is on"),
        None => info!(
            "web push is off ({ENV_VAPID_PRIVATE_KEY} not set); notifications only show in the dashboard"
        ),
    }
    let push_info = push.as_ref().map(|push| PushInfo {
        public_key: push.public_key().into(),
        policy: push.policy(),
    });
    {
        let task = hub_notify::spawn(
            history.clone(),
            notifier.subscribe(),
            push,
            status.minor("notifications"),
            shutdown.clone(),
        );
        tasks.spawn(async move {
            let _ = task.await;
            "notifications"
        });
    }

    // After the restore, so rules are checked against the entities the hub
    // already knows.
    if !rules.is_empty() {
        info!(
            rules = rules.len(),
            timezone = clock.zone_name(),
            dry_run = gate.is_read_only(),
            "automations loaded"
        );
        let engine = Engine::new(
            rules,
            store.clone(),
            commands.clone(),
            Arc::new(clock),
            automations.clone(),
            notifier.clone(),
        )?;
        let shutdown = shutdown.clone();
        tasks.spawn(async move {
            engine.run(shutdown).await;
            "automations"
        });
    }

    if let Some(alerts) = offline_alerts {
        info!(offline_after = ?alerts.offline_after(), "device-offline alerts on");
        let (store, notifier, shutdown) = (store.clone(), notifier.clone(), shutdown.clone());
        tasks.spawn(async move {
            alerts.run(store, notifier, shutdown).await;
            "alerts"
        });
    }

    if let Some(file) = std::env::var_os(backup::ENV_STATUS) {
        let status = status.part("backup");
        let (notifier, shutdown) = (notifier.clone(), shutdown.clone());
        tasks.spawn(async move {
            backup::watch(file.into(), status, notifier, shutdown).await;
            "backup"
        });
    }

    let recordings = config.recordings();
    if config.cameras.iter().any(|camera| camera.records()) {
        let dir = recordings.dir();
        std::fs::create_dir_all(dir)
            .with_context(|| format!("create the directory for recordings {}", dir.display()))?;
        info!(
            path = %dir.display(),
            keep_days = config.recordings.keep_days,
            max_gb = config.recordings.max_gb,
            "video is recorded while a person is seen"
        );
    }
    // Also when nothing is recorded any more: what is there still expires.
    {
        let (recordings, shutdown) = (recordings.clone(), shutdown.clone());
        tasks.spawn(async move {
            purge_recordings(recordings, shutdown).await;
            "recordings"
        });
    }

    // Made before the API, which hands out its video, but started later.
    let camera_adapter = if config.cameras.is_empty() {
        None
    } else {
        let keys = config.history.path.with_file_name("camera-keys");
        let keys = KnownKeys::open(&keys)
            .with_context(|| format!("read the cameras' keys in {}", keys.display()))?;
        let options = CameraOptions {
            keys: Some(keys),
            cameras: config
                .cameras
                .iter()
                .map(|camera| CameraSpec {
                    protocol: match camera.protocol {
                        CameraProtocol::Http => Protocol::Http,
                        CameraProtocol::App => Protocol::Dhip,
                    },
                    id: camera.device_id().to_owned(),
                    name: camera.name.clone(),
                    host: camera.host.clone(),
                    user: camera.user.clone(),
                    notify: camera.notify,
                    lenses: camera.lenses,
                    record: camera.record,
                    check_key: camera.check_key,
                })
                .collect(),
            password: config
                .camera_password
                .as_ref()
                .map(|password| password.expose().to_owned())
                .unwrap_or_default(),
            recordings: Some(recordings.clone()),
            ..CameraOptions::default()
        };
        Some(
            CameraAdapter::new(store.clone(), notifier.clone(), options, recorder.clone())
                .context("cannot start the camera adapter")?
                .with_status(&status),
        )
    };

    // Bind before starting adapters so a busy port fails the start at once.
    let listener = tokio::net::TcpListener::bind(config.api.listen)
        .await
        .with_context(|| format!("bind API address {}", config.api.listen))?;
    info!(listen = %config.api.listen, "api listening");
    let app = AppState {
        store: store.clone(),
        history: history.clone(),
        commands: commands.clone(),
        automations: automations.clone(),
        rooms: Arc::new(config.rooms().map_err(anyhow::Error::msg)?),
        groups: Arc::new(config.groups().map_err(anyhow::Error::msg)?),
        notifier: notifier.clone(),
        push: push_info,
        cameras: camera_adapter
            .as_ref()
            .map(CameraAdapter::feeds)
            .unwrap_or_default()
            .into(),
        recordings,
        allowed_hosts: config.api.allowed_hosts.clone().into(),
        control_from: config.api.control_from,
        api_token: config.api.token.as_ref().map(|t| t.expose().into()),
        status: status.clone(),
        shutdown: shutdown.clone(),
    };
    tasks.spawn(async move {
        if let Err(err) = hub_api::serve(listener, app).await {
            error!("api server failed: {err}");
        }
        "api"
    });

    let mqtt = config.mqtt.as_ref().map(|mqtt| {
        let mut options = MqttOptions::from(mqtt);
        options.status = status.part("mqtt");
        let (client, task) = MqttClient::spawn(options, shutdown.clone());
        tasks.spawn(async move {
            let _ = task.await;
            "mqtt"
        });
        client
    });

    if config.z2m.enabled {
        let mqtt = mqtt.clone().context("z2m needs an [mqtt] section")?;
        let mut adapter = Z2mAdapter::new(store.clone(), &config.z2m.base_topic, recorder.clone())
            .with_status(status.part("z2m"));
        // A read-only hub does not even hand the adapters a way to be told.
        if !gate.is_read_only() {
            adapter = adapter.with_commands(&commands, Arc::new(mqtt.clone()));
        }
        let shutdown = shutdown.clone();
        tasks.spawn(async move {
            adapter.run(&mqtt, shutdown).await;
            "z2m"
        });
        info!(base_topic = %config.z2m.base_topic, "zigbee2mqtt adapter started");
    }

    if config.somfy.enabled {
        let host = config.somfy.host.clone().context("somfy needs a host")?;
        info!(%host, "somfy adapter started");
        let options = SomfyOptions {
            id: config.somfy.id.clone(),
            host,
            http_port: config.somfy.http_port,
            ws_port: config.somfy.ws_port,
            timing: hub_somfy::Timing::default(),
        };
        let mut adapter = SomfyAdapter::new(store.clone(), options, recorder.clone())
            .context("cannot start the somfy adapter")?
            .with_status(status.part("somfy"));
        if !gate.is_read_only() {
            adapter = adapter.with_commands(&commands);
        }
        let shutdown = shutdown.clone();
        tasks.spawn(async move {
            adapter.run(shutdown).await;
            "somfy"
        });
    }

    if !config.radios.is_empty() {
        let options = RadioOptions {
            radios: config
                .radios
                .iter()
                .map(|radio| {
                    (
                        radio.device_id().to_owned(),
                        radio.name.clone(),
                        radio.host.clone(),
                    )
                })
                .collect(),
            pin: config
                .radio_pin
                .as_ref()
                .map_or("1234", |pin| pin.expose())
                .to_owned(),
            ..RadioOptions::default()
        };
        let mut adapter = RadioAdapter::new(store.clone(), options)
            .context("cannot start the radio adapter")?
            .with_status(&status);
        if !gate.is_read_only() {
            adapter = adapter.with_commands(&commands);
        }
        let shutdown = shutdown.clone();
        tasks.spawn(async move {
            adapter.run(shutdown).await;
            "radio"
        });
        info!(radios = config.radios.len(), "radio adapter started");
    }

    // Cameras are only read from, so this runs in read-only mode too.
    if let Some(adapter) = camera_adapter {
        let shutdown = shutdown.clone();
        tasks.spawn(async move {
            adapter.run(shutdown).await;
            "camera"
        });
        info!(cameras = config.cameras.len(), "camera adapter started");
    }

    if config.weather.enabled {
        let adapter = WeatherAdapter::new(store.clone(), &config.weather, recorder.clone())
            .context("cannot start the weather adapter")?
            .with_status(status.part("weather"));
        let shutdown = shutdown.clone();
        tasks.spawn(async move {
            adapter.run(shutdown).await;
            "weather"
        });
        info!("weather adapter started (GeoSphere Austria nowcast)");
    }

    if config.shelly.enabled {
        let options = ShellyOptions {
            static_devices: config
                .shelly
                .devices
                .iter()
                .map(|d| d.host.clone())
                .collect(),
            names: config
                .shelly
                .devices
                .iter()
                .filter_map(|d| Some((d.host.clone(), d.name.as_ref()?.trim().to_owned())))
                .collect(),
            password: config
                .shelly
                .password
                .as_ref()
                .map(|p| p.expose().to_owned()),
            status: status.clone(),
            ..ShellyOptions::default()
        };
        let discovered = if config.shelly.mdns {
            match hub_shelly::discovery::spawn(shutdown.clone()) {
                Ok(discovered) => Some(discovered),
                Err(err) => {
                    // Typical in a container without host networking.
                    warn!(
                        "mDNS discovery unavailable ({err}); using configured Shelly devices only"
                    );
                    None
                }
            }
        } else {
            None
        };
        info!(
            mdns = discovered.is_some(),
            configured = options.static_devices.len(),
            "shelly adapter started"
        );
        let mut adapter =
            ShellyAdapter::new(store.clone(), options, recorder.clone(), shutdown.clone());
        if !gate.is_read_only() {
            adapter = adapter.with_commands(&commands);
        }
        tasks.spawn(async move {
            adapter.run(discovered).await;
            "shelly"
        });
    }

    // Every task runs until shutdown; one ending early is a bug worth a
    // restart by the service manager rather than a half-working hub.
    let mut writing = true;
    let early_exit = tokio::select! {
        biased;
        _ = shutdown.requested() => None,
        Some(ended) = tasks.join_next(), if !tasks.is_empty() => Some(ended),
        ended = &mut history_writer => {
            writing = false;
            Some(ended.map(|()| "history"))
        }
    };
    // A task that ended because shutdown had just been requested is fine.
    let early_exit = early_exit.filter(|_| !shutdown.is_requested());
    let failure = match early_exit {
        Some(ended) => {
            tasks.shutdown().await;
            Some(match ended {
                Ok(name) => anyhow::anyhow!("{name} task stopped unexpectedly"),
                Err(err) => anyhow::anyhow!("a task failed: {err}"),
            })
        }
        None => {
            let drain = async { while tasks.join_next().await.is_some() {} };
            if tokio::time::timeout(SHUTDOWN_GRACE, drain).await.is_err() {
                warn!("some tasks did not stop within {SHUTDOWN_GRACE:?}");
            }
            None
        }
    };

    stop_history.trigger();
    if writing
        && tokio::time::timeout(SHUTDOWN_GRACE, history_writer)
            .await
            .is_err()
    {
        warn!("history writer did not stop within {SHUTDOWN_GRACE:?}");
    }
    failure.map_or(Ok(()), Err)
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match parse_args(
        std::env::args().skip(1),
        std::env::var("CASITA_CONFIG").ok(),
    ) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("error: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if let Cli::Healthcheck { config } = &cli {
        let result = Config::load(config)
            .map_err(anyhow::Error::from)
            .and_then(|config| healthcheck(&config));
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("unhealthy: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    let (path, record) = match cli {
        Cli::Help => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Cli::Version => {
            println!("casita {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Cli::GenerateVapidKey => {
            return match VapidKey::generate() {
                Ok(key) => {
                    println!("{key}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            };
        }
        Cli::CopyDatabase { from, to } => {
            return match History::copy(&from, &to).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: cannot copy {}: {err}", from.display());
                    ExitCode::FAILURE
                }
            };
        }
        Cli::CheckCamera { user, host } => {
            let Some(password) = std::env::var(ENV_CAMERA_PASSWORD)
                .ok()
                .filter(|password| !password.is_empty())
            else {
                eprintln!("error: set {ENV_CAMERA_PASSWORD} to the camera's password first");
                return ExitCode::from(2);
            };
            println!("Connecting to {host} as {user} ...");
            let say = |line: String| println!("{line}");
            let video = VideoStream::new(&host, &user, &password);
            let plan = check::Plan::default();
            let verdict = check::check(&host, &video, &user, &password, plan, say).await;
            return if verdict.events && verdict.video {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        Cli::Run { config, record } => (config, record),
        Cli::Healthcheck { .. } => unreachable!("handled above"),
    };
    let config = match Config::load(&path) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };
    init_tracing(config.log.level);
    info!(version = env!("CARGO_PKG_VERSION"), config = %path.display(), "starting casita");

    let recorder = match record.as_deref().map(Recorder::new) {
        Some(Ok(recorder)) => {
            warn!(dir = %record.unwrap_or_default().display(), "recording raw device messages");
            Some(Arc::new(recorder))
        }
        Some(Err(err)) => {
            error!("cannot use --record directory: {err}");
            return ExitCode::from(2);
        }
        None => None,
    };

    let (trigger, shutdown) = shutdown::channel();
    let mut hub = tokio::spawn(run(config, recorder, shutdown));

    let result = tokio::select! {
        signal = wait_for_signal() => match signal {
            Ok(name) => {
                info!(signal = name, "shutting down");
                trigger.trigger();
                (&mut hub).await
            }
            Err(err) => {
                trigger.trigger();
                Ok(Err(err))
            }
        },
        // The hub only returns on its own if something went fatally wrong.
        result = &mut hub => result,
    };

    match result {
        Ok(Ok(())) => {
            info!("stopped");
            ExitCode::SUCCESS
        }
        Ok(Err(err)) => {
            error!("fatal: {err:#}");
            ExitCode::FAILURE
        }
        Err(err) => {
            error!("hub task failed: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn config_path_precedence() {
        let path =
            |list: &[&str], env: Option<&str>| match parse_args(args(list), env.map(String::from))
                .unwrap()
            {
                Cli::Run { config, .. } => config,
                _ => panic!("expected run"),
            };
        assert_eq!(path(&[], None), PathBuf::from("casita.toml"));
        assert_eq!(path(&[], Some("/env.toml")), PathBuf::from("/env.toml"));
        assert_eq!(
            path(&["-c", "/a.toml"], Some("/env.toml")),
            PathBuf::from("/a.toml")
        );
        assert_eq!(path(&["--config=/b.toml"], None), PathBuf::from("/b.toml"));
    }

    #[test]
    fn bad_arguments_are_rejected() {
        assert!(parse_args(args(&["--nope"]), None).is_err());
        assert!(parse_args(args(&["--config"]), None).is_err());
        assert!(parse_args(args(&["--record"]), None).is_err());
    }

    #[test]
    fn check_camera_takes_an_address_and_maybe_a_user() {
        let target = |list: &[&str]| match parse_args(args(list), None).unwrap() {
            Cli::CheckCamera { user, host } => (user, host),
            _ => panic!("expected check-camera"),
        };
        assert_eq!(
            target(&["--check-camera", "192.168.1.70"]),
            ("admin".into(), "192.168.1.70".into())
        );
        assert_eq!(
            target(&["--check-camera", "viewer@cam:37777"]),
            ("viewer".into(), "cam:37777".into())
        );
        assert!(parse_args(args(&["--check-camera"]), None).is_err());
        assert!(parse_args(args(&["--check-camera", "@cam"]), None).is_err());
    }

    #[test]
    fn record_dir_is_optional() {
        let record = |list: &[&str]| match parse_args(args(list), None).unwrap() {
            Cli::Run { record, .. } => record,
            _ => panic!("expected run"),
        };
        assert_eq!(record(&[]), None);
        assert_eq!(record(&["--record", "/r"]), Some(PathBuf::from("/r")));
        assert_eq!(record(&["--record=/s"]), Some(PathBuf::from("/s")));
    }

    #[test]
    fn healthcheck_mode_keeps_the_config_path() {
        match parse_args(args(&["--healthcheck", "-c", "/a.toml"]), None).unwrap() {
            Cli::Healthcheck { config } => assert_eq!(config, PathBuf::from("/a.toml")),
            _ => panic!("expected healthcheck"),
        }
    }
}
