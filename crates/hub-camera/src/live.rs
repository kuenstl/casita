//! A lens's video, running all the time: `ffmpeg` copies the camera's
//! stream into small pieces of MP4, and the last seconds are kept in
//! memory. Nothing is decoded until a picture is asked for.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hub_core::backoff::Backoff;
use hub_core::shutdown::Shutdown;
use hub_core::status::Reporter;
use hub_core::video::{Feed, Packet};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};
use tracing::{debug, info, warn};

use crate::mp4::{Cutter, Init, NotMp4, Part, Piece};
use crate::still::{StillError, VideoStream};

/// How much video is kept, at least, once that much has arrived.
const KEEP: Duration = Duration::from_secs(10);
/// However the camera is set, no lens takes more memory than this.
const MAX_KEPT_BYTES: usize = 32 * 1024 * 1024;
/// Length of a piece, in millionths of a second. A key frame always starts
/// a new one.
const PIECE_MICROS: &str = "500000";
/// Older than this, the newest piece does not show what happens now.
const FRESH: Duration = Duration::from_secs(3);
/// How long a stream that only runs for viewers goes on without any, so
/// that a page loaded anew does not start it anew.
const LINGER: Duration = Duration::from_secs(10);
/// `ffmpeg`'s last messages, to explain a failure.
const KEPT_LINES: usize = 10;

/// The last seconds of one connection to the camera.
#[derive(Debug, Default)]
struct Kept {
    init: Init,
    /// With the time each arrived. The first one starts with a key frame.
    pieces: VecDeque<(Instant, Piece)>,
    bytes: usize,
}

impl Kept {
    fn take(&mut self, part: Part, now: Instant) {
        match part {
            // The pieces of the connection before do not go with it.
            Part::Init(init) => {
                *self = Self {
                    init,
                    ..Self::default()
                }
            }
            Part::Piece(piece) => {
                if self.pieces.is_empty() && !piece.key {
                    return;
                }
                self.bytes += piece.bytes.len();
                self.pieces.push_back((now, piece));
                self.trim(now);
            }
        }
    }

    /// Drops from the front, up to a key frame, what is not needed.
    fn trim(&mut self, now: Instant) {
        while let Some(next) = (1..self.pieces.len()).find(|&at| self.pieces[at].1.key) {
            let old = now.duration_since(self.pieces[next].0) >= KEEP;
            if !old && self.bytes <= MAX_KEPT_BYTES {
                return;
            }
            for (_, piece) in self.pieces.drain(..next) {
                self.bytes -= piece.bytes.len();
            }
        }
        // Not one key frame to cut at in all that.
        if self.bytes > MAX_KEPT_BYTES {
            self.pieces.clear();
            self.bytes = 0;
        }
    }

    /// The newest video from its last key frame on, as an MP4 file, and
    /// the number of frames in it.
    fn latest(&self, now: Instant) -> Option<(Vec<u8>, u32)> {
        let (arrived, _) = self.pieces.back()?;
        if now.duration_since(*arrived) > FRESH {
            return None;
        }
        let start = self.pieces.iter().rposition(|(_, piece)| piece.key)?;
        let mut file = self.init.bytes.to_vec();
        let mut frames = 0;
        for (_, piece) in self.pieces.range(start..) {
            file.extend_from_slice(&piece.bytes);
            frames += piece.frames;
        }
        Some((file, frames))
    }
}

/// How long things take; shortened by tests.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    /// No video for this long, and the connection is given up.
    pub stall: Duration,
    /// Before the camera is asked again after it refused the password.
    pub refused_pause: Duration,
    pub backoff: (Duration, Duration),
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            // The P5D-5F-PV has paused for 10 seconds and gone on.
            stall: Duration::from_secs(12),
            refused_pause: Duration::from_secs(600),
            backoff: (Duration::from_secs(1), Duration::from_secs(60)),
        }
    }
}

/// Why a connection ended.
#[derive(Debug, thiserror::Error)]
enum Broken {
    #[error("ffmpeg is not installed")]
    NotInstalled,
    #[error("ffmpeg could not be started: {0}")]
    Start(std::io::ErrorKind),
    #[error("the camera refuses the user name or password for video")]
    Refused,
    #[error("the camera stopped sending, or never began")]
    Silent,
    #[error(transparent)]
    NotMp4(#[from] NotMp4),
    #[error("{0}")]
    Ended(String),
}

/// One lens of one camera. Clones share the video.
#[derive(Debug, Clone)]
pub(crate) struct Lens {
    /// For the log.
    name: String,
    video: VideoStream,
    /// Counts from 1.
    channel: u32,
    /// Dahua's number for the stream: 0 is the large picture, 1 the small.
    subtype: u8,
    timing: Timing,
    feed: Feed,
    kept: Arc<Mutex<Kept>>,
    status: Reporter,
}

impl Lens {
    /// The large picture, which runs all the time.
    pub fn new(name: String, video: VideoStream, channel: u32, timing: Timing) -> Self {
        Self {
            name,
            video,
            channel,
            subtype: 0,
            timing,
            feed: Feed::default(),
            kept: Arc::default(),
            status: Reporter::default(),
        }
    }

    pub fn report_to(&mut self, status: Reporter) {
        self.status = status;
    }

    /// The same lens's small picture, which runs only while it is watched.
    pub fn small(&self) -> Self {
        Self {
            name: format!("{} (small)", self.name),
            subtype: 1,
            feed: Feed::default(),
            kept: Arc::default(),
            status: Reporter::default(),
            ..self.clone()
        }
    }

    /// Where the video can be watched.
    pub fn feed(&self) -> Feed {
        self.feed.clone()
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One JPEG of the newest frame. While the video is away, the camera
    /// is asked for one over a connection of its own.
    pub async fn picture(&self) -> Result<Vec<u8>, StillError> {
        let latest = self.kept().latest(Instant::now());
        if let Some((file, frames)) = latest {
            match self.video.last_frame(file, frames).await {
                Err(StillError::NotInstalled) => return Err(StillError::NotInstalled),
                Err(err) => debug!(lens = %self.name, %err, "no picture from the kept video"),
                jpeg => return jpeg,
            }
        }
        self.video.still(self.channel).await
    }

    fn on_demand(&self) -> bool {
        self.subtype != 0
    }

    /// Keeps the video running. Connects only while `logged_in` says that
    /// the camera is there and takes the password: every wrong attempt
    /// counts towards locking the account.
    pub async fn run(self, mut logged_in: watch::Receiver<bool>, shutdown: Shutdown) {
        let work = async {
            let mut backoff = Backoff::new(self.timing.backoff.0, self.timing.backoff.1);
            // Whether a failure has been logged since it last worked.
            let mut said = false;
            loop {
                if self.on_demand() {
                    self.feed.wanted().await;
                }
                if logged_in.wait_for(|yes| *yes).await.is_err() {
                    return;
                }
                let started = Instant::now();
                let broken = tokio::select! {
                    broken = self.follow(&mut said) => Some(broken),
                    () = self.feed.unwanted_for(LINGER), if self.on_demand() => None,
                };
                self.feed.stop();
                let Some(broken) = broken else {
                    debug!(lens = %self.name, "nobody is watching any more");
                    continue;
                };
                self.status.down(broken.to_string());
                if said {
                    debug!(lens = %self.name, %broken, "still no video");
                } else {
                    warn!(lens = %self.name, %broken, "no video from the camera");
                }
                said = true;
                if started.elapsed() > self.timing.stall * 2 {
                    backoff.reset();
                }
                let pause = match broken {
                    Broken::NotInstalled => return,
                    Broken::Refused => self.timing.refused_pause,
                    _ => backoff.next_delay(),
                };
                sleep(pause).await;
            }
        };
        tokio::select! {
            () = shutdown.requested() => {}
            () = work => {}
        }
    }

    /// One connection, until it breaks.
    async fn follow(&self, said: &mut bool) -> Broken {
        let relay = match self.video.relay().await {
            Ok(relay) => relay,
            Err(err) => return Broken::Start(err.kind()),
        };
        let url = self.video.url(relay.port(), self.channel, self.subtype);
        let child = Command::new(self.video.program())
            .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
            .args(["-rtsp_transport", "tcp", "-i", &url])
            .args(["-map", "0:v:0", "-c", "copy", "-f", "mp4"])
            .args(["-movflags", "frag_keyframe+empty_moov+default_base_moof"])
            .args(["-frag_duration", PIECE_MICROS, "-flush_packets", "1"])
            .arg("pipe:1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Also when the hub shuts down.
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Broken::NotInstalled,
            Err(err) => return Broken::Start(err.kind()),
        };
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            unreachable!("both were asked for above");
        };
        let read = async {
            let broken = self.read(stdout, said).await;
            // Ends its messages too, if it has not ended itself.
            let _ = child.kill().await;
            broken
        };
        let (broken, messages) = tokio::join!(read, last_lines(stderr));
        let Some(broken) = broken else {
            if messages
                .iter()
                .any(|line| line.contains("401 Unauthorized"))
            {
                return Broken::Refused;
            }
            let why = relay
                .trouble()
                .or_else(|| messages.back().map(|line| self.video.without_secrets(line)));
            return Broken::Ended(why.unwrap_or_else(|| "the camera ended the video".to_owned()));
        };
        broken
    }

    /// `None` when the output ended, for reasons only the messages tell.
    async fn read(&self, mut stdout: impl AsyncRead + Unpin, said: &mut bool) -> Option<Broken> {
        let mut cutter = Cutter::default();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut running = false;
        loop {
            let read = match timeout(self.timing.stall, stdout.read(&mut buffer)).await {
                Err(_) => return Some(Broken::Silent),
                Ok(Ok(0) | Err(_)) => return None,
                Ok(Ok(read)) => read,
            };
            let parts = match cutter.push(&buffer[..read]) {
                Ok(parts) => parts,
                Err(err) => return Some(err.into()),
            };
            for part in parts {
                if !running && matches!(part, Part::Piece(_)) {
                    running = true;
                    *said = false;
                    self.status.up();
                    info!(lens = %self.name, "video is running");
                }
                match &part {
                    Part::Init(Init { bytes, codec }) => match codec {
                        Some(codec) => self.feed.start(codec, bytes.clone()),
                        None => warn!(lens = %self.name, "browsers cannot show this video format"),
                    },
                    Part::Piece(piece) => self.feed.send(Packet {
                        bytes: piece.bytes.clone(),
                        key: piece.key,
                    }),
                }
                self.kept().take(part, Instant::now());
            }
        }
    }
}

async fn last_lines(stderr: impl AsyncRead + Unpin) -> VecDeque<String> {
    let mut kept = VecDeque::new();
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        if kept.len() == KEPT_LINES {
            kept.pop_front();
        }
        kept.push_back(line.chars().take(300).collect());
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::tests::{cut, init, piece};

    #[test]
    fn ten_seconds_are_kept_from_a_key_frame_on() {
        let start = Instant::now();
        let mut kept = Kept::default();
        for part in cut(&init()) {
            kept.take(part, start);
        }
        // Nothing can be decoded before the first key frame.
        for part in cut(&piece(false, 7, 10)) {
            kept.take(part, start);
        }
        assert!(kept.pieces.is_empty());
        // A key frame every 2 seconds, a piece every half second.
        for at in 0..100u32 {
            for part in cut(&piece(at.is_multiple_of(4), 7, 10)) {
                kept.take(part, start + Duration::from_millis(500) * at);
            }
        }
        let now = start + Duration::from_millis(500) * 99;
        let (oldest, first) = &kept.pieces[0];
        assert!(first.key);
        assert!((KEEP..KEEP + Duration::from_secs(2)).contains(&(now - *oldest)));
        let bytes: usize = kept.pieces.iter().map(|(_, piece)| piece.bytes.len()).sum();
        assert_eq!(kept.bytes, bytes);

        // Piece 96 was the last to start with a key frame.
        let (file, frames) = kept.latest(now).unwrap();
        assert_eq!(frames, 4 * 7);
        assert!(file.starts_with(&init()));
        assert_eq!(cut(&file).len(), 5);
        assert_eq!(kept.latest(now + FRESH * 2), None);

        // A new connection starts afresh.
        for part in cut(&init()) {
            kept.take(part, now);
        }
        assert!(kept.pieces.is_empty() && kept.bytes == 0);
    }

    #[test]
    fn memory_is_limited() {
        let now = Instant::now();
        let mut kept = Kept::default();
        for at in 0..12u32 {
            for part in cut(&piece(at.is_multiple_of(2), 1, 7 << 20)) {
                kept.take(part, now);
            }
            assert!(kept.bytes <= MAX_KEPT_BYTES);
        }
        assert!(kept.pieces.len() >= 3 && kept.pieces[0].1.key);
        // Key frames that never come again.
        for _ in 0..6 {
            for part in cut(&piece(false, 1, 7 << 20)) {
                kept.take(part, now);
            }
            assert!(kept.bytes <= MAX_KEPT_BYTES);
        }
    }
}
