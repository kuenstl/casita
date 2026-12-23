//! A lens's video, running all the time: `ffmpeg` copies the camera's
//! stream into small pieces of MP4, and the last seconds are kept in
//! memory. Nothing is decoded until a picture is asked for.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use hub_core::backoff::Backoff;
use hub_core::shutdown::Shutdown;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};
use tracing::{debug, info, warn};

use crate::still::{StillError, VideoStream};

/// How much video is kept, at least, once that much has arrived.
const KEEP: Duration = Duration::from_secs(10);
/// However the camera is set, no lens takes more memory than this.
const MAX_KEPT_BYTES: usize = 32 * 1024 * 1024;
/// No part of the MP4 comes near this.
const MAX_BOX_BYTES: usize = 16 * 1024 * 1024;
/// Length of a piece, in millionths of a second. A key frame always starts
/// a new one.
const PIECE_MICROS: &str = "500000";
/// Older than this, the newest piece does not show what happens now.
const FRESH: Duration = Duration::from_secs(3);
/// `ffmpeg`'s last messages, to explain a failure.
const KEPT_LINES: usize = 10;

/// A piece of video: some frames that follow on the piece before.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Piece {
    bytes: Bytes,
    /// Starts with a key frame, so that decoding can begin here.
    key: bool,
    frames: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Part {
    /// What a player needs before the first piece.
    Init(Bytes),
    Piece(Piece),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("what ffmpeg wrote is not the expected MP4")]
struct NotMp4;

/// Cuts `ffmpeg`'s output into its parts as the bytes arrive.
#[derive(Debug, Default)]
struct Cutter {
    buffer: Vec<u8>,
    init: Vec<u8>,
    /// The table of contents of the next piece.
    moof: Vec<u8>,
}

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    let field = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(field.try_into().ok()?))
}

/// The content of the first box called `name` directly inside `content`.
fn find<'a>(mut content: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    loop {
        let size = number(content, 0)? as usize;
        let inside = content.get(8..size)?;
        if content[4..8] == *name {
            return Some(inside);
        }
        content = &content[size..];
    }
}

/// Whether a piece starts with a key frame, and how many frames it has.
fn contents(moof: &[u8]) -> Option<(bool, u32)> {
    /// "This frame needs others."
    const NOT_KEY: u32 = 0x1_0000;
    let track = find(moof.get(8..)?, b"traf")?;
    let (header, run) = (find(track, b"tfhd")?, find(track, b"trun")?);
    let (given, run_given) = (number(header, 0)?, number(run, 0)?);
    let length = |given: u32, fields: &[(u32, usize)]| -> usize {
        let present = fields.iter().filter(|(bit, _)| given & bit != 0);
        present.map(|(_, length)| length).sum()
    };
    // After the number of frames; what is said of the first frame itself
    // goes before what is said of all.
    let first = 8 + length(run_given, &[(0x1, 4)]);
    let flags = if run_given & 0x4 != 0 {
        number(run, first)?
    } else if run_given & 0x400 != 0 {
        number(run, first + length(run_given, &[(0x100, 4), (0x200, 4)]))?
    } else if given & 0x20 != 0 {
        number(
            header,
            8 + length(given, &[(0x1, 8), (0x2, 4), (0x8, 4), (0x10, 4)]),
        )?
    } else {
        0
    };
    Some((flags & NOT_KEY == 0, number(run, 4)?))
}

impl Cutter {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<Part>, NotMp4> {
        self.buffer.extend_from_slice(bytes);
        let mut parts = Vec::new();
        while let Some(size) = number(&self.buffer, 0) {
            let size = size as usize;
            if !(8..=MAX_BOX_BYTES).contains(&size) {
                return Err(NotMp4);
            }
            if self.buffer.len() < size {
                break;
            }
            let whole: Vec<u8> = self.buffer.drain(..size).collect();
            match &whole[4..8] {
                b"ftyp" => self.init = whole,
                b"moov" => {
                    self.init.extend_from_slice(&whole);
                    parts.push(Part::Init(std::mem::take(&mut self.init).into()));
                }
                b"moof" => self.moof = whole,
                b"mdat" => {
                    let (key, frames) = contents(&self.moof).ok_or(NotMp4)?;
                    let mut bytes = std::mem::take(&mut self.moof);
                    bytes.extend_from_slice(&whole);
                    parts.push(Part::Piece(Piece {
                        bytes: bytes.into(),
                        key,
                        frames,
                    }));
                }
                // An index at the end, and the like.
                _ => {}
            }
        }
        Ok(parts)
    }
}

/// The last seconds of one connection to the camera.
#[derive(Debug, Default)]
struct Kept {
    init: Bytes,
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
        let mut file = self.init.to_vec();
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
    timing: Timing,
    kept: Arc<Mutex<Kept>>,
}

impl Lens {
    pub fn new(name: String, video: VideoStream, channel: u32, timing: Timing) -> Self {
        Self {
            name,
            video,
            channel,
            timing,
            kept: Arc::default(),
        }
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

    /// Keeps the video running. Connects only while `logged_in` says that
    /// the camera is there and takes the password: every wrong attempt
    /// counts towards locking the account.
    pub async fn run(self, mut logged_in: watch::Receiver<bool>, shutdown: Shutdown) {
        let work = async {
            let mut backoff = Backoff::new(self.timing.backoff.0, self.timing.backoff.1);
            // Whether a failure has been logged since it last worked.
            let mut said = false;
            while logged_in.wait_for(|yes| *yes).await.is_ok() {
                let started = Instant::now();
                let broken = self.follow(&mut said).await;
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
        let url = self.video.url(relay.port(), self.channel, 0);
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
                    info!(lens = %self.name, "video is running");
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

    fn boxed(name: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let size = (content.len() as u32 + 8).to_be_bytes();
        [&size[..], name, content].concat()
    }

    fn numbers(all: &[u32]) -> Vec<u8> {
        all.iter().flat_map(|n| n.to_be_bytes()).collect()
    }

    /// As ffmpeg writes them: "not a key frame" for all, and an exception
    /// for the first if it is one.
    fn piece(key: bool, frames: u32, size: usize) -> Vec<u8> {
        let header = numbers(&[0x2_0038, 1, 6000, 900, 0x101_0000]);
        let run = if key {
            numbers(&[0x205, frames, 108, 0x200_0000, 900])
        } else {
            numbers(&[0x201, frames, 108, 900])
        };
        let track = [boxed(b"tfhd", &header), boxed(b"trun", &run)].concat();
        let moof = [boxed(b"mfhd", &[0; 8]), boxed(b"traf", &track)].concat();
        [boxed(b"moof", &moof), boxed(b"mdat", &vec![7; size])].concat()
    }

    fn init() -> Vec<u8> {
        [boxed(b"ftyp", b"iso5"), boxed(b"moov", b"tracks")].concat()
    }

    fn cut(bytes: &[u8]) -> Vec<Part> {
        Cutter::default().push(bytes).unwrap()
    }

    #[test]
    fn output_is_cut_wherever_the_bytes_happen_to_break() {
        let all = [
            init(),
            piece(true, 7, 100),
            piece(false, 8, 50),
            boxed(b"mfra", b""),
        ]
        .concat();
        let mut cutter = Cutter::default();
        let parts: Vec<Part> = all
            .chunks(3)
            .flat_map(|bytes| cutter.push(bytes).unwrap())
            .collect();
        let expected = |key, frames, size| {
            Part::Piece(Piece {
                bytes: piece(key, frames, size).into(),
                key,
                frames,
            })
        };
        assert_eq!(
            parts,
            [
                Part::Init(init().into()),
                expected(true, 7, 100),
                expected(false, 8, 50)
            ]
        );
        assert_eq!(cut(&all), parts);
    }

    #[test]
    fn frames_may_carry_their_own_flags() {
        let moof = |run: &[u32]| {
            let track = [
                boxed(b"tfhd", &numbers(&[0, 1])),
                boxed(b"trun", &numbers(run)),
            ];
            boxed(b"moof", &boxed(b"traf", &track.concat()))
        };
        let run = |flags| [0xf01, 1, 108, 6000, 900, flags, 0];
        assert_eq!(contents(&moof(&run(0x200_0000))), Some((true, 1)));
        assert_eq!(contents(&moof(&run(0x101_0000))), Some((false, 1)));
        // Cut short.
        assert_eq!(contents(&moof(&run(0)[..4])), None);
        assert_eq!(contents(&[]), None);
    }

    #[test]
    fn anything_else_is_noticed() {
        for wrong in [&b"\xff\xd8\xff\xe0pretend"[..], &[0; 8]] {
            assert_eq!(Cutter::default().push(wrong), Err(NotMp4));
        }
        // A piece without its table.
        assert_eq!(Cutter::default().push(&boxed(b"mdat", b"")), Err(NotMp4));
    }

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
