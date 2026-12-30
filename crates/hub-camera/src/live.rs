//! A lens's video, running all the time: the camera's frames are packed
//! into small pieces of MP4, and the last seconds are kept in memory.
//! Nothing is decoded until a picture is asked for.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use hub_core::backoff::Backoff;
use hub_core::notify::Notifier;
use hub_core::shutdown::Shutdown;
use hub_core::status::Reporter;
use hub_core::video::{Feed, Packet};
use tokio::sync::watch;
use tokio::time::{Instant, sleep};
use tracing::{debug, info, warn};

use crate::mp4::{Packer, Piece};
use crate::still::{self, StillError};
use crate::video::{Broken, VideoStream};

/// How much video is kept, at least, once that much has arrived.
const KEEP: Duration = Duration::from_secs(10);
/// However the camera is set, no lens takes more memory than this.
const MAX_KEPT_BYTES: usize = 32 * 1024 * 1024;
/// Older than this, the newest piece does not show what happens now.
const FRESH: Duration = Duration::from_secs(3);
/// How long a stream that only runs for viewers goes on without any, so
/// that a page loaded anew does not start it anew.
const LINGER: Duration = Duration::from_secs(10);

/// The last seconds of one connection to the camera.
#[derive(Debug, Default)]
struct Kept {
    init: Bytes,
    /// With the time each arrived. The first one starts with a key frame.
    pieces: VecDeque<(Instant, Piece)>,
    bytes: usize,
    /// Which connection this is.
    connection: u64,
    /// How many pieces there have been, with those dropped since.
    taken: u64,
}

/// How far somebody has read in what is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cursor {
    connection: u64,
    taken: u64,
}

impl Kept {
    /// A video begins, or begins anew. The pieces of the one before do not
    /// go with it.
    fn begin(&mut self, init: Bytes) {
        *self = Self {
            init,
            connection: self.connection + 1,
            ..Self::default()
        }
    }

    fn take(&mut self, piece: Piece, now: Instant) {
        if self.pieces.is_empty() && !piece.key {
            return;
        }
        self.bytes += piece.bytes.len();
        self.pieces.push_back((now, piece));
        self.taken += 1;
        self.trim(now);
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

    fn cursor(&self) -> Cursor {
        Cursor {
            connection: self.connection,
            taken: self.taken,
        }
    }

    /// The video from `since` on, or a little earlier because it has to
    /// start with a key frame: as the beginning of an MP4 file, with the
    /// time its first piece arrived. `None` without any video since then.
    fn since(&self, since: Instant) -> Option<(Vec<u8>, Instant, Cursor)> {
        // The camera may have been away for hours.
        if self.pieces.back()?.0 < since {
            return None;
        }
        let start = self
            .pieces
            .iter()
            .rposition(|(arrived, piece)| piece.key && *arrived <= since)
            .unwrap_or(0);
        let mut file = self.init.to_vec();
        for (_, piece) in self.pieces.range(start..) {
            file.extend_from_slice(&piece.bytes);
        }
        Some((file, self.pieces[start].0, self.cursor()))
    }

    /// What has arrived after `cursor`. `None` when it does not follow on
    /// what was there: another connection, or pieces dropped in between.
    fn after(&self, cursor: Cursor) -> Option<(Vec<u8>, Cursor)> {
        let new = usize::try_from(self.taken.checked_sub(cursor.taken)?).ok()?;
        if cursor.connection != self.connection {
            return None;
        }
        let start = self.pieces.len().checked_sub(new)?;
        let mut bytes = Vec::new();
        for (_, piece) in self.pieces.range(start..) {
            bytes.extend_from_slice(&piece.bytes);
        }
        Some((bytes, self.cursor()))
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

/// One lens of one camera. Clones share the video.
#[derive(Debug, Clone)]
pub(crate) struct Lens {
    /// For the log.
    name: String,
    video: VideoStream,
    /// `ffmpeg`, for pictures.
    program: Arc<str>,
    /// Counts from 1.
    channel: u32,
    /// Dahua's number for the stream: 0 is the large picture, 1 the small.
    subtype: u8,
    timing: Timing,
    feed: Feed,
    kept: Arc<Mutex<Kept>>,
    status: Reporter,
    alarm: Alarm,
}

/// Tells the household when somebody else may be posing as the camera; once,
/// until its video runs again. Shared by all streams of a camera.
#[derive(Debug, Clone)]
pub(crate) struct Alarm {
    pub notifier: Notifier,
    /// The camera, as shown.
    pub name: String,
    pub raised: Arc<AtomicBool>,
}

impl Alarm {
    fn raise(&self) {
        if !self.raised.swap(true, Ordering::Relaxed) {
            let text = format!(
                "{}: Es meldet sich ein anderes Gerät als bisher. Wurde die Kamera nicht \
                 getauscht oder zurückgesetzt, gibt sich vielleicht jemand als sie aus. \
                 Bis das geklärt ist, gibt es kein Video.",
                self.name
            );
            self.notifier.send("camera", "Kamera prüfen", &text);
        }
    }

    fn clear(&self) {
        self.raised.store(false, Ordering::Relaxed);
    }
}

impl Lens {
    /// The large picture, which runs all the time.
    pub fn new(
        name: String,
        video: VideoStream,
        program: &str,
        channel: u32,
        timing: Timing,
        alarm: Alarm,
    ) -> Self {
        Self {
            name,
            video,
            program: program.into(),
            channel,
            subtype: 0,
            timing,
            feed: Feed::default(),
            kept: Arc::default(),
            status: Reporter::default(),
            alarm,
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

    /// See [`Kept::since`].
    pub fn kept_since(&self, since: Instant) -> Option<(Vec<u8>, Instant, Cursor)> {
        self.kept().since(since)
    }

    /// See [`Kept::after`].
    pub fn kept_after(&self, cursor: Cursor) -> Option<(Vec<u8>, Cursor)> {
        self.kept().after(cursor)
    }

    /// One JPEG of the newest frame. While the video is away, the camera
    /// is asked for one over a connection of its own.
    pub async fn picture(&self) -> Result<Vec<u8>, StillError> {
        let latest = self.kept().latest(Instant::now());
        if let Some((file, frames)) = latest {
            match still::last_frame(&self.program, file, frames).await {
                Err(StillError::NotInstalled) => return Err(StillError::NotInstalled),
                Err(err) => debug!(lens = %self.name, %err, "no picture from the kept video"),
                jpeg => return jpeg,
            }
        }
        still::still(&self.program, &self.video, self.channel).await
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
                if matches!(broken, Broken::Doubtful(_)) {
                    self.alarm.raise();
                }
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
        let connect = self
            .video
            .connect(self.channel, self.subtype, self.timing.stall);
        let mut video = match connect.await {
            Ok(video) => video,
            Err(broken) => return broken,
        };
        let mut packer = None;
        let mut running = false;
        loop {
            let (format, frame) = match video.next().await {
                Ok(next) => next,
                Err(broken) => return broken,
            };
            if let Some(format) = format {
                let init = format.init();
                self.kept().begin(init.clone());
                self.feed.start(&format.codec, init);
                packer = Some(Packer::new(&format));
            }
            let Some(piece) = packer.as_mut().and_then(|packer| packer.push(frame)) else {
                continue;
            };
            if !running {
                running = true;
                *said = false;
                self.status.up();
                self.alarm.clear();
                info!(lens = %self.name, "video is running");
            }
            self.feed.send(Packet {
                bytes: piece.bytes.clone(),
                key: piece.key,
            });
            self.kept().take(piece, Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `size` bytes with 7 frames.
    fn piece(key: bool, size: usize) -> Piece {
        Piece {
            bytes: vec![7; size].into(),
            key,
            frames: 7,
        }
    }

    const INIT: &[u8] = b"init";

    fn begun() -> Kept {
        let mut kept = Kept::default();
        kept.begin(INIT.into());
        kept
    }

    #[test]
    fn ten_seconds_are_kept_from_a_key_frame_on() {
        let start = Instant::now();
        let mut kept = begun();
        // Nothing can be decoded before the first key frame.
        kept.take(piece(false, 10), start);
        assert!(kept.pieces.is_empty());
        // A key frame every 2 seconds, a piece every half second.
        for at in 0..100u32 {
            let now = start + Duration::from_millis(500) * at;
            kept.take(piece(at.is_multiple_of(4), 10), now);
        }
        let now = start + Duration::from_millis(500) * 99;
        let (oldest, first) = &kept.pieces[0];
        assert!(first.key);
        assert!((KEEP..KEEP + Duration::from_secs(2)).contains(&(now - *oldest)));
        assert_eq!(kept.bytes, kept.pieces.len() * 10);

        // Piece 96 was the last to start with a key frame.
        let (file, frames) = kept.latest(now).unwrap();
        assert_eq!(frames, 4 * 7);
        assert_eq!(file, [INIT, &[7; 40]].concat());
        assert_eq!(kept.latest(now + FRESH * 2), None);

        // A new connection starts afresh.
        kept.begin(INIT.into());
        assert!(kept.pieces.is_empty() && kept.bytes == 0);
    }

    #[test]
    fn a_recording_begins_at_a_key_frame_and_goes_on_without_a_gap() {
        let start = Instant::now();
        let at = |piece: u32| start + Duration::from_millis(500) * piece;
        let mut kept = Kept::default();
        assert!(kept.since(start).is_none());
        kept.begin(INIT.into());
        // Each with its number in it; a key frame in every fourth.
        let piece = |n: u32| Piece {
            bytes: n.to_be_bytes().to_vec().into(),
            ..piece(n.is_multiple_of(4), 0)
        };
        for n in 0..10 {
            kept.take(piece(n), at(n));
        }
        let joined = |pieces: std::ops::Range<u32>| -> Vec<u8> {
            pieces.flat_map(|n| piece(n).bytes).collect()
        };
        let (file, began, cursor) = kept.since(at(6)).unwrap();
        assert_eq!(file, [INIT, &joined(4..10)].concat());
        assert_eq!(began, at(4));
        // Longer ago than anything there is.
        assert_eq!(
            kept.since(start - Duration::from_millis(1)).unwrap().0,
            [INIT, &joined(0..10)].concat()
        );
        // The camera has been away since.
        assert!(kept.since(at(10)).is_none());

        assert_eq!(kept.after(cursor), Some((Vec::new(), cursor)));
        for n in 10..13 {
            kept.take(piece(n), at(n));
        }
        let (bytes, cursor) = kept.after(cursor).unwrap();
        assert_eq!(bytes, joined(10..13));
        // Nobody looked for so long that some are gone.
        for n in 13..100 {
            kept.take(piece(n), at(n));
        }
        assert_eq!(kept.after(cursor), None);
        // A new connection, even with as many pieces.
        let (_, _, cursor) = kept.since(at(99)).unwrap();
        kept.begin(INIT.into());
        assert_eq!(kept.after(cursor), None);
        for n in 0..100 {
            kept.take(piece(n), at(100 + n));
        }
        assert_eq!(kept.after(cursor), None);
    }

    #[test]
    fn memory_is_limited() {
        let now = Instant::now();
        let mut kept = begun();
        for at in 0..12u32 {
            kept.take(piece(at.is_multiple_of(2), 7 << 20), now);
            assert!(kept.bytes <= MAX_KEPT_BYTES);
        }
        assert!(kept.pieces.len() >= 3 && kept.pieces[0].1.key);
        // Key frames that never come again.
        for _ in 0..6 {
            kept.take(piece(false, 7 << 20), now);
            assert!(kept.bytes <= MAX_KEPT_BYTES);
        }
    }
}
