//! Follows each camera's event stream, mirrors "person" and "motion" as
//! binary sensors, and when a person appears, raises a notification with a
//! still picture and has the video recorded.

use std::sync::Arc;
use std::time::Duration;

use hub_core::backoff::Backoff;
use hub_core::body::LimitedBody;
use hub_core::entity::{DeviceInfo, EntityId, EntityInfo, EntityKind, EntityState, Timestamp};
use hub_core::notify::{MAX_PICTURE_BYTES, Notifier};
use hub_core::record::Recorder;
use hub_core::recordings::Recordings;
use hub_core::shutdown::Shutdown;
use hub_core::status::{Reporter, StatusBoard};
use hub_core::store::StateStore;
use hub_core::tasks;
use hub_core::video::{CameraFeeds, LensFeeds};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::certificates::KnownKeys;
use crate::dhip::{self, DhipError, Session, Step};
use crate::digest::Challenge;
use crate::events::{Event, EventParser};
use crate::live::{self, Alarm, Lens};
use crate::recording::{self, CameraRecorder, Visits};
use crate::still::{self, StillError};
use crate::video::VideoStream;

const ADAPTER: &str = "camera";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The camera is asked for a heartbeat every 5 s; this long without a
/// byte and the connection counts as dead.
const HEARTBEAT_SECS: u64 = 5;
const SILENCE_LIMIT: Duration = Duration::from_secs(20);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a sensor stays on after an event that has no end.
const PULSE_HOLD: Duration = Duration::from_secs(10);
/// No second notification from the same camera within this time.
const NOTIFY_PAUSE: Duration = Duration::from_secs(60);
/// Cameras lock the account after a few wrong passwords; do not hammer.
const REFUSED_PAUSE: Duration = Duration::from_secs(600);

#[derive(Debug, thiserror::Error)]
pub enum CameraError {
    #[error("the camera cannot be reached: {0}")]
    Unreachable(#[source] reqwest::Error),
    #[error("the camera refuses the user name or password")]
    Refused,
    #[error("the camera asks for a login the hub does not speak (only digest is answered)")]
    UnknownLogin,
    #[error("the camera answered HTTP {0}")]
    Http(u16),
    #[error("the camera sent no usable picture")]
    NoPicture,
    #[error("the camera did not answer in time")]
    Timeout,
    #[error(transparent)]
    Dhip(#[from] DhipError),
}

impl CameraError {
    fn is_refusal(&self) -> bool {
        matches!(self, Self::Refused | Self::Dhip(DhipError::Refused(_)))
    }
}

/// How the hub talks to a camera.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Protocol {
    /// The camera's web interface (port 80): events and pictures.
    #[default]
    Http,
    /// The app protocol (port 37777): events only.
    Dhip,
}

fn unreachable(err: reqwest::Error) -> CameraError {
    CameraError::Unreachable(err.without_url())
}

/// One camera on the network. Only ever sends `GET`.
#[derive(Clone)]
pub struct Camera {
    client: reqwest::Client,
    /// `http://<host>`
    base: String,
    user: String,
    password: String,
}

impl std::fmt::Debug for Camera {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Camera")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl Camera {
    pub fn new(host: &str, user: &str, password: &str) -> Result<Self, CameraError> {
        Self::with_silence_limit(host, user, password, SILENCE_LIMIT)
    }

    fn with_silence_limit(
        host: &str,
        user: &str,
        password: &str,
        silence_limit: Duration,
    ) -> Result<Self, CameraError> {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            // No overall timeout: the event stream never ends.
            .read_timeout(silence_limit)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(unreachable)?;
        Ok(Self {
            client,
            base: format!("http://{host}"),
            user: user.to_owned(),
            password: password.to_owned(),
        })
    }

    /// `GET`s a path, answering the camera's digest challenge.
    async fn get(&self, path: &str) -> Result<reqwest::Response, CameraError> {
        let url = format!("{}{path}", self.base);
        let first = self.client.get(&url).send().await.map_err(unreachable)?;
        let response = if first.status().as_u16() == 401 {
            let challenge = first
                .headers()
                .get_all(WWW_AUTHENTICATE)
                .iter()
                .filter_map(|value| Challenge::parse(value.to_str().ok()?))
                .next()
                .ok_or(CameraError::UnknownLogin)?;
            let mut random = [0u8; 8];
            getrandom::fill(&mut random).map_err(|_| CameraError::UnknownLogin)?;
            let cnonce: String = random.iter().map(|b| format!("{b:02x}")).collect();
            let answer = challenge.answer(&self.user, &self.password, "GET", path, &cnonce);
            self.client
                .get(&url)
                .header(AUTHORIZATION, answer)
                .send()
                .await
                .map_err(unreachable)?
        } else {
            first
        };
        match response.status().as_u16() {
            200 => Ok(response),
            401 | 403 => Err(CameraError::Refused),
            other => Err(CameraError::Http(other)),
        }
    }

    /// Opens the stream of events.
    async fn events(&self) -> Result<reqwest::Response, CameraError> {
        self.get(&format!(
            "/cgi-bin/eventManager.cgi?action=attach&codes=[All]&heartbeat={HEARTBEAT_SECS}"
        ))
        .await
    }

    /// A still picture (JPEG) of what the camera sees now. Channels
    /// count from 1.
    pub async fn snapshot(&self, channel: u32) -> Result<Vec<u8>, CameraError> {
        let fetch = async {
            let mut response = self
                .get(&format!("/cgi-bin/snapshot.cgi?channel={channel}"))
                .await?;
            let mut picture = LimitedBody::new(MAX_PICTURE_BYTES);
            while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
                picture.push(&chunk).map_err(|_| CameraError::NoPicture)?;
            }
            let picture = picture.into_bytes();
            if picture.is_empty() {
                return Err(CameraError::NoPicture);
            }
            Ok(picture)
        };
        tokio::time::timeout(SNAPSHOT_TIMEOUT, fetch)
            .await
            .unwrap_or(Err(CameraError::Timeout))
    }
}

/// The cameras to follow.
#[derive(Debug, Clone, Default)]
pub struct CameraOptions {
    pub cameras: Vec<CameraSpec>,
    pub password: String,
    /// The program that cuts a picture from video; `ffmpeg` when empty.
    pub ffmpeg: String,
    /// The key each camera encrypts its video with; not checked without.
    pub keys: Option<KnownKeys>,
    /// Where the pretend camera of the tests has its video.
    #[doc(hidden)]
    pub video_port: Option<u16>,
    /// Where video goes; nothing is recorded without.
    pub recordings: Option<Recordings>,
    /// Shortens every wait; for tests.
    #[doc(hidden)]
    pub fast: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CameraSpec {
    pub id: String,
    pub name: String,
    pub host: String,
    pub user: String,
    pub protocol: Protocol,
    /// Whether a person raises a notification.
    pub notify: bool,
    /// How many lenses' video runs all the time; only over the app
    /// protocol.
    pub lenses: u32,
    /// Whether their video is recorded while a person is seen.
    pub record: bool,
    /// Whether video only comes from the camera seen first.
    pub check_key: bool,
}

#[derive(Debug, Clone, Copy)]
struct Timing {
    silence_limit: Duration,
    pulse_hold: Duration,
    notify_pause: Duration,
    refused_pause: Duration,
    backoff: (Duration, Duration),
}

/// One of a camera's two sensors.
struct Sensor {
    id: EntityId,
    on: bool,
    /// When an event without an end stops counting.
    off_at: Option<Instant>,
}

impl Sensor {
    fn new(camera: &str, key: &str) -> Self {
        Self {
            id: EntityId::new(ADAPTER, camera, key),
            on: false,
            off_at: None,
        }
    }

    /// Returns whether the sensor just went from off to on.
    fn apply(&mut self, store: &StateStore, action: &str, hold: Duration) -> bool {
        let (on, off_at) = match action {
            "Start" => (true, None),
            "Pulse" => (true, Some(Instant::now() + hold)),
            "Stop" => (false, None),
            _ => return false,
        };
        self.off_at = off_at;
        self.set(store, on)
    }

    fn set(&mut self, store: &StateStore, on: bool) -> bool {
        let rose = on && !self.on;
        self.on = on;
        let state = EntityState::BinarySensor { on };
        if let Err(err) = store.set_state(&self.id, state, Timestamp::now()) {
            warn!(%err, "cannot store the camera's state");
        }
        rose
    }
}

/// Where a camera's events come from, once connected.
enum Source {
    Http {
        response: reqwest::Response,
        parser: EventParser,
    },
    Dhip(Box<Session>),
}

enum Incoming {
    /// What arrived, as recorded, with the events found in it.
    Parts(Vec<(String, Vec<Event>)>),
    Deadline,
    Closed,
}

impl Source {
    async fn next(&mut self, deadline: Option<Instant>) -> Incoming {
        match self {
            Self::Http { response, parser } => {
                tokio::select! {
                    chunk = response.chunk() => match chunk {
                        Ok(Some(bytes)) => Incoming::Parts(
                            parser
                                .push(&bytes)
                                .into_iter()
                                .map(|part| {
                                    let events = Event::parse(&part).into_iter().collect();
                                    (part, events)
                                })
                                .collect(),
                        ),
                        Ok(None) => Incoming::Closed,
                        Err(err) => {
                            debug!(err = %err.without_url(), "the event stream broke");
                            Incoming::Closed
                        }
                    },
                    () = async {
                        match deadline {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    } => Incoming::Deadline,
                }
            }
            Self::Dhip(session) => match session.next(deadline).await {
                Ok(Step::Messages(messages)) => Incoming::Parts(
                    messages
                        .into_iter()
                        .map(|(text, message)| (text, Event::from_notification(&message)))
                        .collect(),
                ),
                Ok(Step::Deadline) => Incoming::Deadline,
                Err(err) => {
                    debug!(%err, "the connection to the camera broke");
                    Incoming::Closed
                }
            },
        }
    }
}

struct Follower {
    spec: CameraSpec,
    password: String,
    video: VideoStream,
    /// `ffmpeg`, for pictures.
    program: String,
    lenses: Vec<Lens>,
    /// The same lenses' small pictures, for viewers.
    small: Vec<Lens>,
    /// Set if video is recorded.
    visits: Option<Visits>,
    /// Tells the lenses whether the camera is there and takes the password.
    logged_in: watch::Sender<bool>,
    /// Whether the missing ffmpeg has been mentioned.
    no_ffmpeg_said: Arc<std::sync::atomic::AtomicBool>,
    camera: Camera,
    store: StateStore,
    notifier: Notifier,
    recorder: Option<Arc<Recorder>>,
    timing: Timing,
    person: Sensor,
    motion: Sensor,
    last_notified: Option<Instant>,
    /// Whether the last attempt failed, so that it is logged once.
    silent: bool,
    status: Reporter,
}

impl Follower {
    fn set_unavailable(&mut self) {
        self.logged_in.send_replace(false);
        let now = Timestamp::now();
        for sensor in [&mut self.person, &mut self.motion] {
            sensor.on = false;
            sensor.off_at = None;
            let _ = self.store.set_available(&sensor.id, false, now);
        }
        self.tell_recorder();
    }

    /// Whether a person is there. Returns the id of the recording being made.
    fn tell_recorder(&self) -> Option<String> {
        self.visits.as_ref()?.present(self.person.on)
    }

    fn handle(&mut self, text: &str, events: Vec<Event>) {
        if let Some(recorder) = &self.recorder {
            recorder.record(ADAPTER, &self.spec.id, text.as_bytes());
        }
        // Heartbeats and answers carry no event.
        for event in events {
            debug!(camera = %self.spec.name, code = %event.code, action = %event.action, "camera event");
            let hold = self.timing.pulse_hold;
            if event.is_motion() {
                self.motion.apply(&self.store, &event.action, hold);
            } else if event.is_person() {
                let appeared = self.person.apply(&self.store, &event.action, hold);
                let recording = self.tell_recorder();
                if appeared {
                    self.notify(event.index, recording);
                }
            }
        }
    }

    /// Fetches a picture and raises the notification, without holding up
    /// the event stream.
    fn notify(&mut self, index: u32, recording: Option<String>) {
        if !self.spec.notify {
            return;
        }
        let now = Instant::now();
        if self
            .last_notified
            .is_some_and(|last| now.duration_since(last) < self.timing.notify_pause)
        {
            return;
        }
        self.last_notified = Some(now);
        if self.spec.protocol == Protocol::Dhip {
            // The app protocol hands out no pictures; the video does.
            let (video, program, lens, notifier, name) = (
                self.video.clone(),
                self.program.clone(),
                self.lenses.get(index as usize).cloned(),
                self.notifier.clone(),
                self.spec.name.clone(),
            );
            let said = Arc::clone(&self.no_ffmpeg_said);
            tokio::spawn(async move {
                let picture = match lens {
                    Some(lens) => lens.picture().await,
                    None => still::still(&program, &video, index.saturating_add(1)).await,
                };
                match &picture {
                    Ok(_) => {}
                    Err(StillError::NotInstalled) => {
                        use std::sync::atomic::Ordering;
                        if !said.swap(true, Ordering::Relaxed) {
                            warn!(camera = %name, "person detected; notifications go without a picture because ffmpeg is not installed");
                        }
                    }
                    Err(err) => warn!(camera = %name, %err, "person detected, but no picture"),
                }
                notifier.send_with(ADAPTER, "Person erkannt", &name, picture.ok(), recording);
            });
            return;
        }
        let (camera, notifier, name) = (
            self.camera.clone(),
            self.notifier.clone(),
            self.spec.name.clone(),
        );
        tokio::spawn(async move {
            match camera.snapshot(index.saturating_add(1)).await {
                Ok(jpeg) => {
                    notifier.send_with(ADAPTER, "Person erkannt", &name, Some(jpeg), None);
                }
                Err(err) => {
                    warn!(camera = %name, %err, "person detected, but no picture could be fetched");
                    notifier.send(ADAPTER, "Person erkannt", &name);
                }
            }
        });
    }

    async fn connect(&self) -> Result<Source, CameraError> {
        match self.spec.protocol {
            Protocol::Http => {
                let response = self.camera.events().await?;
                let boundary = response
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .map_or_else(|| EventParser::boundary_of(""), EventParser::boundary_of);
                let parser = EventParser::new(&boundary);
                Ok(Source::Http { response, parser })
            }
            Protocol::Dhip => {
                let timeouts = dhip::Timeouts {
                    connect: CONNECT_TIMEOUT.min(self.timing.silence_limit),
                    answer: SNAPSHOT_TIMEOUT.min(self.timing.silence_limit),
                    keepalive: self.timing.silence_limit / 4,
                    silence: self.timing.silence_limit,
                };
                let mut session =
                    Session::connect(&self.spec.host, &self.spec.user, &self.password, timeouts)
                        .await?;
                session.attach_events().await?;
                Ok(Source::Dhip(Box::new(session)))
            }
        }
    }

    /// Follows one connection until it ends. `Ok` means it was up.
    async fn follow(&mut self, shutdown: &Shutdown) -> Result<(), CameraError> {
        let mut source = tokio::select! {
            () = shutdown.requested() => return Ok(()),
            source = self.connect() => source?,
        };
        if self.silent {
            info!(camera = %self.spec.name, "camera answers again");
        } else {
            info!(camera = %self.spec.name, "following the camera's events");
        }
        self.silent = false;
        self.status.up();
        self.logged_in.send_replace(true);
        // The camera reports what is going on right now as it connects;
        // until then nothing is.
        self.person.set(&self.store, false);
        self.motion.set(&self.store, false);

        loop {
            let off_at = [self.person.off_at, self.motion.off_at]
                .into_iter()
                .flatten()
                .min();
            let incoming = tokio::select! {
                biased;
                () = shutdown.requested() => return Ok(()),
                incoming = source.next(off_at) => incoming,
            };
            match incoming {
                Incoming::Parts(parts) => {
                    for (text, events) in parts {
                        self.handle(&text, events);
                    }
                }
                Incoming::Closed => return Ok(()),
                Incoming::Deadline => {
                    let now = Instant::now();
                    for sensor in [&mut self.person, &mut self.motion] {
                        if sensor.off_at.is_some_and(|at| at <= now) {
                            sensor.off_at = None;
                            sensor.set(&self.store, false);
                        }
                    }
                    self.tell_recorder();
                }
            }
        }
    }

    async fn run(mut self, shutdown: Shutdown) {
        let mut backoff = Backoff::new(self.timing.backoff.0, self.timing.backoff.1);
        loop {
            let started = Instant::now();
            let outcome = self.follow(&shutdown).await;
            self.set_unavailable();
            if shutdown.is_requested() {
                return;
            }
            let pause = match outcome {
                Ok(()) => {
                    self.status.down("the event stream ended");
                    if !self.silent {
                        warn!(camera = %self.spec.name, "lost the camera's event stream");
                    }
                    self.silent = true;
                    // A connection that held is no reason to wait longer.
                    if started.elapsed() > self.timing.silence_limit {
                        backoff.reset();
                    }
                    backoff.next_delay()
                }
                Err(err) => {
                    self.status.down(err.to_string());
                    if !self.silent {
                        warn!(camera = %self.spec.name, %err, "cannot follow the camera");
                    }
                    self.silent = true;
                    if err.is_refusal() {
                        self.timing.refused_pause
                    } else {
                        backoff.next_delay()
                    }
                }
            };
            tokio::select! {
                () = shutdown.requested() => return,
                () = tokio::time::sleep(pause) => {}
            }
        }
    }
}

pub struct CameraAdapter {
    followers: Vec<Follower>,
    recorders: Vec<CameraRecorder>,
}

impl CameraAdapter {
    pub fn new(
        store: StateStore,
        notifier: Notifier,
        options: CameraOptions,
        recorder: Option<Arc<Recorder>>,
    ) -> Result<Self, CameraError> {
        let timing = if options.fast {
            Timing {
                silence_limit: Duration::from_millis(400),
                pulse_hold: Duration::from_millis(150),
                notify_pause: Duration::from_millis(400),
                refused_pause: Duration::from_millis(300),
                backoff: (Duration::from_millis(20), Duration::from_millis(80)),
            }
        } else {
            Timing {
                silence_limit: SILENCE_LIMIT,
                pulse_hold: PULSE_HOLD,
                notify_pause: NOTIFY_PAUSE,
                refused_pause: REFUSED_PAUSE,
                backoff: (Duration::from_secs(1), Duration::from_secs(60)),
            }
        };
        let live_timing = if options.fast {
            live::Timing {
                stall: timing.silence_limit,
                refused_pause: timing.refused_pause,
                backoff: timing.backoff,
            }
        } else {
            live::Timing::default()
        };
        let record_timing = if options.fast {
            recording::Timing {
                before: Duration::from_millis(500),
                after: Duration::from_millis(300),
                longest: Duration::from_secs(2),
                tick: Duration::from_millis(50),
            }
        } else {
            recording::Timing::default()
        };
        let mut recorders = Vec::new();
        let followers = options
            .cameras
            .iter()
            .map(|spec| {
                let ffmpeg = if options.ffmpeg.is_empty() {
                    "ffmpeg"
                } else {
                    &options.ffmpeg
                };
                let mut video = VideoStream::new(&spec.host, &spec.user, &options.password);
                if let Some(port) = options.video_port {
                    video = video.with_port(port);
                }
                let person = Sensor::new(&spec.id, "person");
                if let Some(keys) = options.keys.as_ref().filter(|_| spec.check_key) {
                    video = video.with_key(keys.of(person.id.device()));
                }
                let alarm = Alarm {
                    notifier: notifier.clone(),
                    name: spec.name.clone(),
                    raised: Arc::default(),
                };
                let lenses = match spec.protocol {
                    Protocol::Http => 0,
                    Protocol::Dhip => spec.lenses,
                };
                let lens = |channel| {
                    let name = format!("{} {channel}", spec.name);
                    Lens::new(
                        name,
                        video.clone(),
                        ffmpeg,
                        channel,
                        live_timing,
                        alarm.clone(),
                    )
                };
                let lenses: Vec<Lens> = (1..=lenses).map(lens).collect();
                let recordings = options
                    .recordings
                    .as_ref()
                    .filter(|_| spec.record && !lenses.is_empty());
                let visits = recordings.map(|recordings| {
                    let visits = Visits::default();
                    recorders.push(CameraRecorder {
                        name: spec.name.clone(),
                        camera: person.id.device().to_owned(),
                        lenses: lenses.clone(),
                        visits: visits.clone(),
                        recordings: recordings.clone(),
                        timing: record_timing,
                        status: Reporter::default(),
                    });
                    visits
                });
                Ok(Follower {
                    password: options.password.clone(),
                    small: lenses.iter().map(Lens::small).collect(),
                    lenses,
                    visits,
                    logged_in: watch::Sender::new(false),
                    video,
                    program: ffmpeg.to_owned(),
                    no_ffmpeg_said: Arc::default(),
                    camera: Camera::with_silence_limit(
                        &spec.host,
                        &spec.user,
                        &options.password,
                        timing.silence_limit,
                    )?,
                    person,
                    motion: Sensor::new(&spec.id, "motion"),
                    spec: spec.clone(),
                    store: store.clone(),
                    notifier: notifier.clone(),
                    recorder: recorder.clone(),
                    timing,
                    last_notified: None,
                    silent: false,
                    status: Reporter::default(),
                })
            })
            .collect::<Result<_, CameraError>>()?;
        Ok(Self {
            followers,
            recorders,
        })
    }

    /// Reports for each camera whether its events can be followed, and for
    /// each lens whether its video runs; for all together, whether
    /// recordings can be stored.
    pub fn with_status(mut self, board: &StatusBoard) -> Self {
        for follower in &mut self.followers {
            let name = format!("{ADAPTER}.{}", follower.spec.id);
            follower.status = board.minor(&name);
            for (index, lens) in follower.lenses.iter_mut().enumerate() {
                lens.report_to(board.minor(&format!("{name}.video_{}", index + 1)));
            }
        }
        for recorder in &mut self.recorders {
            // Not of one device: the disk is full, say.
            recorder.status = board.part("recordings");
        }
        self
    }

    /// The cameras whose video can be watched.
    pub fn feeds(&self) -> Vec<CameraFeeds> {
        self.followers
            .iter()
            .filter(|follower| !follower.lenses.is_empty())
            .map(|follower| CameraFeeds {
                id: follower.spec.id.clone(),
                name: follower.spec.name.clone(),
                lenses: follower
                    .lenses
                    .iter()
                    .zip(&follower.small)
                    .map(|(large, small)| LensFeeds {
                        large: large.feed(),
                        small: small.feed(),
                    })
                    .collect(),
            })
            .collect()
    }

    fn register(&self) {
        for follower in &self.followers {
            for (sensor, name, class) in [
                (&follower.person, "Person", "person"),
                (&follower.motion, "Motion", "motion"),
            ] {
                follower.store.upsert(EntityInfo {
                    id: sensor.id.clone(),
                    kind: EntityKind::BinarySensor,
                    name: format!("{} {name}", follower.spec.name),
                    device: DeviceInfo {
                        name: follower.spec.name.clone(),
                        manufacturer: Some("Dahua".into()),
                        model: Some("Camera".into()),
                    },
                    class: Some(class.into()),
                    unit: None,
                    commands: Vec::new(),
                });
            }
        }
    }

    pub async fn run(self, shutdown: Shutdown) {
        self.register();
        let mut running = tokio::task::JoinSet::new();
        for recorder in self.recorders {
            running.spawn(recorder.run(shutdown.clone()));
        }
        for follower in self.followers {
            for lens in follower.lenses.iter().chain(&follower.small) {
                let logged_in = follower.logged_in.subscribe();
                running.spawn(lens.clone().run(logged_in, shutdown.clone()));
            }
            running.spawn(follower.run(shutdown.clone()));
        }
        while let Some(finished) = running.join_next().await {
            tasks::propagate(finished);
        }
    }
}
