//! Supervises one reconnecting task per Shelly device.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use hub_core::backoff::Backoff;
use hub_core::command::{CommandRequest, CommandRouter};
use hub_core::entity::{EntityId, Timestamp};
use hub_core::record::Recorder;
use hub_core::shutdown::Shutdown;
use hub_core::status::StatusBoard;
use hub_core::store::StateStore;
use hub_core::tasks;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::ADAPTER;
use crate::connection::{SessionContext, SessionError, name_key, run_session};
use crate::discovery::Discovered;
use crate::status::DeviceMeta;

pub use crate::connection::Timing;

/// A session must live this long before the backoff starts over.
const STABLE_AFTER: Duration = Duration::from_secs(10);
/// How long a task waits before checking again whether the device it
/// duplicates is still served by another task.
const DUPLICATE_RETRY: Duration = Duration::from_secs(60);
/// How long a listed device waits for the session it replaces to end.
const TAKEOVER_RETRY: Duration = Duration::from_millis(100);
/// Far more devices than a household has. Announcing one costs nothing, so
/// without a limit anyone on the network could fill the hub's memory.
const MAX_ANNOUNCED: usize = 128;

/// What a device task was started for. Two kinds rather than one string:
/// an announcement on the network may carry any name, and must never pass
/// for a device from the config file or change where that one connects to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Source {
    /// The address from the config file.
    Listed(String),
    /// The name a device announced over mDNS.
    Announced(String),
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Listed(name) | Self::Announced(name)) = self;
        f.write_str(name)
    }
}

#[derive(Debug, Clone)]
pub struct ShellyOptions {
    /// Devices to connect to regardless of discovery (`host` or `host:port`).
    pub static_devices: Vec<String>,
    /// What to call a device instead of its own name, by its address.
    pub names: HashMap<String, String>,
    pub password: Option<String>,
    pub timing: Timing,
    pub backoff: Backoff,
    /// Pause after a device refused our credentials. Firmware 2.0.0+ counts
    /// failed logins and slows down every client once there are too many,
    /// so this must not follow the fast reconnect backoff.
    pub auth_retry: Duration,
    /// Told for each device whether it is connected.
    pub status: StatusBoard,
}

impl Default for ShellyOptions {
    fn default() -> Self {
        Self {
            static_devices: Vec::new(),
            names: HashMap::new(),
            password: None,
            timing: Timing::default(),
            backoff: Backoff::standard(),
            auth_retry: Duration::from_secs(600),
            status: StatusBoard::default(),
        }
    }
}

/// Which task serves a device.
struct Claim {
    owner: Source,
    /// Whether a session is running. A listed device keeps its claim without
    /// one, or an impostor could step in whenever it restarts.
    active: bool,
    /// Ends the running session.
    evict: Arc<Notify>,
}

/// The supervisor's end of a device task.
struct Task {
    address: watch::Sender<String>,
    /// Whether a device has ever answered there. Set once, by whoever is
    /// first: the task when it gets an answer, or the supervisor when it
    /// gives the task up.
    answered: Arc<OnceLock<bool>>,
    handle: AbortHandle,
}

impl Task {
    /// Ends the task unless a device has answered it. One that has not
    /// holds no claim, so it can end anywhere.
    fn give_up(&self) -> bool {
        let unanswered = !*self.answered.get_or_init(|| false);
        if unanswered {
            self.handle.abort();
        }
        unanswered
    }
}

struct Shared {
    ctx: SessionContext,
    backoff: Backoff,
    auth_retry: Duration,
    /// By device id. Prevents a device that is both configured and
    /// discovered from being connected twice.
    claims: Mutex<HashMap<String, Claim>>,
    /// Device part of the entity id to the session that takes its commands.
    routes: Mutex<HashMap<String, mpsc::Sender<CommandRequest>>>,
}

impl Shared {
    /// Hands a command to the session of its device. Without a session the
    /// request is dropped, which the router reports as "unavailable".
    fn route(&self, request: CommandRequest) {
        let routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = routes.get(request.command.entity.device()) {
            let _ = session.try_send(request);
        }
    }

    /// Gives the device to `key`, if it may have it. Anyone can announce any
    /// id, so a listed device takes its id from an announced one, and never
    /// the other way round.
    fn claim(
        &self,
        key: &Source,
        meta: &DeviceMeta,
        evict: &Arc<Notify>,
    ) -> Result<(), SessionError> {
        let listed = matches!(key, Source::Listed(_));
        let mut claims = self.claims.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(claim) = claims.get_mut(&meta.id) {
            if listed && matches!(claim.owner, Source::Announced(_)) {
                info!(device = %meta.id, "shelly: a listed device replaces an announced one");
                claim.owner = key.clone();
                claim.evict.notify_one();
            }
            if claim.owner == *key {
                if claim.active {
                    return Err(SessionError::TakingOver(meta.id.clone()));
                }
            } else if claim.active || !listed {
                return Err(SessionError::Duplicate(meta.id.clone()));
            }
        }
        // It cannot log in, so it must not claim the device and keep out a
        // session that can.
        if meta.auth_required && !listed && self.ctx.password.is_some() {
            return Err(SessionError::PasswordWithheld);
        }
        // Another device may have got the address since.
        claims.retain(|_, claim| claim.active || claim.owner != *key);
        let claim = Claim {
            owner: key.clone(),
            active: true,
            evict: Arc::clone(evict),
        };
        claims.insert(meta.id.clone(), claim);
        Ok(())
    }

    /// Ends what [`Shared::claim`] began, once the session is over.
    fn release(&self, key: &Source, device_id: &str) {
        let mut claims = self.claims.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(claim) = claims.get_mut(device_id) {
            claim.active = false;
            // Not if a listed device has taken it over.
            if matches!(key, Source::Announced(_)) && claim.owner == *key {
                claims.remove(device_id);
            }
        }
    }

    fn is_served(&self, device_id: &str) -> bool {
        let claims = self.claims.lock().unwrap_or_else(|e| e.into_inner());
        claims.get(device_id).is_some_and(|claim| claim.active)
    }
}

pub struct ShellyAdapter {
    shared: Arc<Shared>,
    static_devices: Vec<String>,
    commands: Option<mpsc::Receiver<CommandRequest>>,
}

impl ShellyAdapter {
    pub fn new(
        store: StateStore,
        options: ShellyOptions,
        recorder: Option<Arc<Recorder>>,
        shutdown: Shutdown,
    ) -> Self {
        let ctx = SessionContext {
            store,
            password: options.password,
            names: options
                .names
                .into_iter()
                .map(|(address, name)| (name_key(&address), name))
                .collect(),
            recorder,
            timing: options.timing,
            shutdown,
            status: options.status,
            src: format!("casita-{}", std::process::id()),
        };
        Self {
            shared: Arc::new(Shared {
                ctx,
                backoff: options.backoff,
                auth_retry: options.auth_retry,
                claims: Mutex::default(),
                routes: Mutex::default(),
            }),
            static_devices: options.static_devices,
            commands: None,
        }
    }

    /// Lets the adapter take commands for its entities from `router`. Not
    /// calling this keeps the adapter strictly read-only.
    pub fn with_commands(mut self, router: &CommandRouter) -> Self {
        self.commands = Some(router.register(ADAPTER));
        self
    }

    /// Runs until shutdown. `discovered` delivers devices found on the
    /// network; pass `None` to use only the configured ones.
    pub async fn run(mut self, mut discovered: Option<mpsc::Receiver<Discovered>>) {
        let shutdown = self.shared.ctx.shutdown.clone();
        let mut commands = self.commands.take();
        let mut running = JoinSet::new();
        let mut tasks: HashMap<Source, Task> = HashMap::new();
        let mut full_said = false;

        let mut start = |key: Source, address: String, running: &mut JoinSet<()>| {
            if let Some(task) = tasks.get(&key) {
                task.address.send_if_modified(|old| {
                    let changed = *old != address;
                    if changed {
                        info!(device = %key, %address, "shelly address changed");
                        old.clone_from(&address);
                    }
                    changed
                });
                return;
            }
            let is_announced = |key: &Source| matches!(key, Source::Announced(_));
            if is_announced(&key)
                && tasks.keys().filter(|key| is_announced(key)).count() >= MAX_ANNOUNCED
            {
                let silent = tasks
                    .iter()
                    .find(|(key, task)| is_announced(key) && task.give_up())
                    .map(|(key, _)| key.clone());
                if !std::mem::replace(&mut full_said, true) {
                    warn!(
                        "shelly: more than {MAX_ANNOUNCED} devices announced on the network; \
                         forgetting those that do not answer"
                    );
                }
                let Some(silent) = silent else {
                    debug!(device = %key, "announcement ignored");
                    return;
                };
                tasks.remove(&silent);
            }
            debug!(device = %key, %address, "shelly device added");
            let (tx, rx) = watch::channel(address);
            let answered = Arc::default();
            let task = device_task(
                Arc::clone(&self.shared),
                key.clone(),
                rx,
                Arc::clone(&answered),
            );
            let handle = running.spawn(task);
            let task = Task {
                address: tx,
                answered,
                handle,
            };
            tasks.insert(key, task);
        };

        for address in &self.static_devices {
            start(
                Source::Listed(address.clone()),
                address.clone(),
                &mut running,
            );
        }
        loop {
            tokio::select! {
                biased;
                _ = shutdown.requested() => break,
                request = async {
                    match commands.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => match request {
                    Some(request) => self.shared.route(request),
                    None => commands = None,
                },
                Some(finished) = running.join_next(), if !running.is_empty() => {
                    tasks::propagate(finished);
                }
                // Last, so that a flood of announcements holds up nothing else.
                found = async {
                    match discovered.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => match found {
                    Some(found) => start(Source::Announced(found.name), found.address, &mut running),
                    // Discovery ended; keep serving the devices we know.
                    None => discovered = None,
                },
            }
        }
        while let Some(finished) = running.join_next().await {
            tasks::propagate(finished);
        }
    }
}

fn mark_unavailable(store: &StateStore, device_id: &str) {
    let device = EntityId::new(ADAPTER, device_id, "x").device().to_owned();
    store.set_available_where(
        |id| id.adapter() == ADAPTER && id.device() == device,
        false,
        Timestamp::now(),
    );
}

/// The device part of the entity ids built for a device.
fn route_key(device_id: &str) -> String {
    EntityId::new(ADAPTER, device_id, "_").device().to_owned()
}

/// The device's name on the status board.
pub(crate) fn part_name(device: &str) -> String {
    format!("{ADAPTER}.{device}")
}

/// Keeps one device connected: session, mark unavailable, back off, repeat.
async fn device_task(
    shared: Arc<Shared>,
    key: Source,
    mut address: watch::Receiver<String>,
    answered: Arc<OnceLock<bool>>,
) {
    let ctx = &shared.ctx;
    let listed = matches!(key, Source::Listed(_));
    let name = key.to_string();
    let mut backoff = shared.backoff.clone();
    // What the board calls the device: its id, once that is known. An
    // announced name is not shown, as anyone can make one up.
    let mut known_as = listed.then(|| name.clone());
    let rename = |known_as: &mut Option<String>, device_id: &str| {
        if known_as.as_deref() != Some(device_id)
            && let Some(old) = known_as.replace(device_id.to_owned())
        {
            ctx.status.minor(&part_name(&old)).remove();
        }
    };
    let (command_tx, mut commands) = mpsc::channel::<CommandRequest>(8);
    loop {
        // Commands addressed to a session that has since ended are stale.
        while commands.try_recv().is_ok() {}
        let target = address.borrow_and_update().clone();
        let started = Instant::now();
        let mut identified: Option<String> = None;
        let mut refused: Option<String> = None;
        let evict = Arc::new(Notify::new());
        let session = run_session(
            &target,
            listed,
            ctx,
            &mut commands,
            |meta| {
                if !*answered.get_or_init(|| true) {
                    // Given up a moment ago.
                    return Err(SessionError::Closed);
                }
                shared.claim(&key, meta, &evict).inspect_err(|err| {
                    if matches!(err, SessionError::PasswordWithheld) {
                        refused = Some(meta.id.clone());
                    }
                })
            },
            |meta| {
                identified = Some(meta.id.clone());
                rename(&mut known_as, &meta.id);
                let mut routes = shared.routes.lock().unwrap_or_else(|e| e.into_inner());
                routes.insert(route_key(&meta.id), command_tx.clone());
            },
        );
        let ended = tokio::select! {
            ended = session => Some(ended),
            () = evict.notified() => None,
        };
        let result = ended.unwrap_or_else(|| {
            let device = identified.clone().unwrap_or_default();
            Err(SessionError::Duplicate(device))
        });

        if let Some(device_id) = &identified {
            mark_unavailable(&ctx.store, device_id);
            let mut routes = shared.routes.lock().unwrap_or_else(|e| e.into_inner());
            routes.remove(&route_key(device_id));
            drop(routes);
            // Last: from here on another session may serve the device.
            shared.release(&key, device_id);
        }
        if let Some(device_id) = &refused {
            rename(&mut known_as, device_id);
        }
        // Another task may have the device; then it is not down.
        let report = |err: &SessionError| {
            if let Some(known_as) = &known_as
                && !shared.is_served(known_as)
            {
                ctx.status.minor(&part_name(known_as)).down(err.to_string());
            }
        };
        let delay = match result {
            Ok(()) => return,
            Err(SessionError::Duplicate(device_id)) => {
                debug!(device = %device_id, address = %target, "already connected elsewhere");
                if let Some(old) = known_as.as_ref().filter(|old| **old != device_id) {
                    ctx.status.minor(&part_name(old)).remove();
                }
                DUPLICATE_RETRY
            }
            Err(SessionError::TakingOver(device_id)) => {
                debug!(device = %device_id, address = %target, "waiting for the announced one to end");
                TAKEOVER_RETRY
            }
            Err(err) if err.is_auth_failure() => {
                report(&err);
                let delay = shared.auth_retry;
                let device = identified.as_deref().unwrap_or(&name);
                warn!(device, address = %target, "shelly: {err}; retrying in {delay:.0?}");
                delay
            }
            Err(err) => {
                report(&err);
                if identified.is_some() && started.elapsed() >= STABLE_AFTER {
                    backoff.reset();
                }
                let delay = backoff.next_delay();
                let device = identified.as_deref().unwrap_or(&name);
                warn!(device, address = %target, "shelly: {err}; retrying in {delay:.1?}");
                delay
            }
        };
        tokio::select! {
            biased;
            _ = ctx.shutdown.requested() => return,
            // A new address from discovery is worth trying right away.
            changed = address.changed() => if changed.is_err() { return },
            _ = tokio::time::sleep(delay) => {}
        }
    }
}
