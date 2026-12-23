//! Trying a camera by hand (`casita --check-camera`): does it send a
//! person event, and does its video hold up well enough for a live view
//! and recordings?
//!
//! The video is copied, not decoded: `ffmpeg` writes one line of text per
//! frame (its `framecrc` format), from which everything here is read. The
//! Docker image has `ffmpeg` but not `ffprobe`.

use std::cell::Cell;
use std::collections::VecDeque;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};

use crate::dhip::{self, DhipError};
use crate::still::{StillError, VideoStream};

/// The two lenses of a P5D-5F-PV. A camera with one refuses the second.
const CHANNELS: [u32; 2] = [1, 2];
/// So many attempts, and a stream that never gave a frame is given up on. One
/// that did is tried to the end, to learn how long the camera stays away.
const ATTEMPTS: u32 = 3;
/// `ffmpeg`'s messages that are kept to explain a failure.
const KEPT_LINES: usize = 25;
/// A live view starts, and a clip can be cut, only at a key frame.
const GOOD_KEY_INTERVAL: f64 = 4.0;

/// A clip with a longer hole than this is not a recording.
const LONGEST_GOOD_GAP: Duration = Duration::from_secs(5);

/// How long things take; shortened by tests.
#[derive(Debug, Clone, Copy)]
pub struct Plan {
    /// Listening for events while the main streams run.
    pub watch: Duration,
    /// How long each sub stream is looked at afterwards.
    pub glance: Duration,
    /// No frame for this long, and the stream counts as broken.
    pub stall: Duration,
    /// Before trying a broken stream again.
    pub pause: Duration,
    /// Between the starts of the two main streams.
    pub stagger: Duration,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            watch: Duration::from_secs(60),
            glance: Duration::from_secs(15),
            stall: Duration::from_secs(12),
            pause: Duration::from_secs(3),
            stagger: Duration::from_secs(2),
        }
    }
}

/// What a run of the check found.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// The app protocol answered and stayed connected.
    pub events: bool,
    /// At least one main stream ran without a break.
    pub video: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Quality {
    Main,
    Sub,
}

impl Quality {
    pub(crate) fn subtype(self) -> u8 {
        match self {
            Self::Main => 0,
            Self::Sub => 1,
        }
    }
}

/// One line of `framecrc`.
#[derive(Debug, PartialEq)]
enum Line {
    Codec(usize, String),
    Size(String),
    Frame {
        stream: usize,
        /// Decoding time, in the stream's time base.
        dts: i64,
        bytes: u64,
        key: bool,
    },
    TimeBase(usize, f64),
}

impl Line {
    /// Header lines look like `#codec_id 0: hevc`, frames like
    /// `0, 2090, 14090, 6000, 10117, 0xa6489ea2, F=0x0, S=1, 1`; the flags
    /// (`F=`) are left out when a frame is a key frame and nothing else.
    fn parse(text: &str) -> Option<Self> {
        if let Some(header) = text.strip_prefix('#') {
            let (name, value) = header.split_once(':')?;
            let (name, stream) = name.trim().split_once(' ')?;
            let (stream, value) = (stream.trim().parse().ok()?, value.trim());
            return match name {
                "codec_id" => Some(Self::Codec(stream, value.to_owned())),
                "dimensions" if stream == 0 => Some(Self::Size(value.to_owned())),
                "tb" => {
                    let (num, den) = value.split_once('/')?;
                    let (num, den): (f64, f64) = (num.parse().ok()?, den.parse().ok()?);
                    (num > 0.0 && den > 0.0).then_some(Self::TimeBase(stream, num / den))
                }
                _ => None,
            };
        }
        let mut fields = text.split(',').map(str::trim);
        let stream = fields.next()?.parse().ok()?;
        let dts = fields.next()?.parse().ok()?;
        let bytes = fields.nth(2)?.parse().ok()?;
        let key = fields
            .find_map(|field| field.strip_prefix("F=0x"))
            .is_none_or(|flags| u32::from_str_radix(flags, 16).is_ok_and(|flags| flags & 1 == 1));
        Some(Self::Frame {
            stream,
            dts,
            bytes,
            key,
        })
    }
}

/// What was seen of one stream. Stream 0 is the video, 1 the sound.
#[derive(Debug, Default)]
struct Seen {
    video: Option<String>,
    audio: Option<String>,
    size: Option<String>,
    frames: u64,
    bytes: u64,
    /// Time during which frames were arriving.
    running: Duration,
    /// The same by the camera's clock. The first frames come in a burst, so
    /// only this gives a true rate.
    played: f64,
    longest_gap: Duration,
    longest_key_interval: f64,
    /// Connections that ended before their time or gave nothing.
    failed: u32,
    /// How often frames stopped coming, for how long at most, and whether
    /// they came again.
    breaks: u32,
    longest_away: Duration,
    gone: bool,
    // Of the current connection:
    time_base: f64,
    first_frame: Option<Instant>,
    last_frame: Option<Instant>,
    last_key: Option<i64>,
    /// Decoding times of the first and the latest frame.
    span: Option<(i64, i64)>,
}

impl Seen {
    fn take(&mut self, line: Line, now: Instant) {
        match line {
            Line::Codec(0, codec) => self.video = Some(codec),
            Line::Codec(_, codec) => self.audio = Some(codec),
            Line::Size(size) => self.size = Some(size),
            Line::TimeBase(0, seconds) => self.time_base = seconds,
            Line::TimeBase(..) => {}
            Line::Frame {
                stream,
                dts,
                bytes,
                key,
            } => {
                self.bytes += bytes;
                if stream != 0 {
                    return;
                }
                self.frames += 1;
                self.first_frame.get_or_insert(now);
                self.span = Some((self.span.map_or(dts, |(first, _)| first), dts));
                if let Some(last) = self.last_frame.replace(now) {
                    self.longest_gap = self.longest_gap.max(now - last);
                }
                if key && let Some(last) = self.last_key.replace(dts) {
                    let interval = dts.saturating_sub(last) as f64 * self.time_base;
                    self.longest_key_interval = self.longest_key_interval.max(interval);
                }
            }
        }
    }

    /// Closes the books on one connection.
    fn disconnected(&mut self) {
        if let (Some(first), Some(last)) = (self.first_frame.take(), self.last_frame.take()) {
            self.running += last - first;
        }
        if let Some((first, last)) = self.span.take() {
            self.played += last.saturating_sub(first) as f64 * self.time_base;
        }
        self.last_key = None;
    }

    fn describe(&self) -> String {
        let codec = |name: &Option<String>| match name.as_deref() {
            Some("hevc") => "H.265".to_owned(),
            Some("h264") => "H.264".to_owned(),
            Some(other) => other.to_owned(),
            None => "none".to_owned(),
        };
        let mut text = format!(
            "{} {}, sound: {}",
            codec(&self.video),
            self.size.as_deref().unwrap_or("of unknown size"),
            codec(&self.audio),
        );
        let seconds = self.played;
        if seconds > 0.5 {
            text.push_str(&format!(
                ", {:.0} pictures/s, {:.1} Mbit/s",
                self.frames as f64 / seconds,
                self.bytes as f64 * 8.0 / seconds / 1e6,
            ));
        }
        if self.longest_key_interval > 0.0 {
            text.push_str(&format!(
                ", key frame every {:.1} s",
                self.longest_key_interval
            ));
        } else {
            text.push_str(", fewer than two key frames");
        }
        text.push_str(&format!(
            ", longest pause {:.1} s",
            self.longest_gap.as_secs_f64()
        ));
        text
    }
}

/// Why a connection to a stream ended before its time.
#[derive(Debug, PartialEq)]
enum Broken {
    NotInstalled,
    Start(std::io::ErrorKind),
    /// The camera refused the login; trying again could lock the account.
    Refused,
    Silent,
    Ended(String),
}

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => StillError::NotInstalled.fmt(f),
            Self::Start(kind) => StillError::Start(*kind).fmt(f),
            Self::Refused => f.write_str("the camera refuses the user name or password for video"),
            Self::Silent => f.write_str("the camera stopped sending, or never began"),
            Self::Ended(reason) => f.write_str(reason),
        }
    }
}

/// `ffmpeg`'s messages that say something about the camera, shortened to
/// what a person can use: not how it read its own command line.
fn worth_keeping(line: &str) -> Option<String> {
    let line = line.trim_end();
    if line.is_empty() {
        return None;
    }
    let Some(rest) = line.strip_prefix('[') else {
        // The camera's answer, printed over several lines.
        return Some(line.to_owned());
    };
    let (tag, text) = rest.split_once("] ")?;
    let telling = ["[error]", "[warning]", "[fatal]"]
        .iter()
        .any(|level| line.contains(level))
        || ["error", "warning", "fatal"].contains(&tag);
    let source = tag.split(" @ ").next().unwrap_or(tag);
    // What ffmpeg works out by itself says nothing about the camera.
    let own = ["rfps:", "jitter buffer", "first_dts", "All info found"]
        .iter()
        .any(|noise| text.contains(noise));
    (telling || (source == "rtsp" || source == "sdp") && !own).then(|| format!("[{source}] {text}"))
}

/// The message that says best why there is no video.
fn reason(kept: &VecDeque<String>) -> Option<String> {
    let text = |line: &str| {
        line.rsplit_once("[error] ")
            .map(|(_, text)| text.to_owned())
    };
    // The reason proper; what follows it only repeats the address.
    let input = kept.iter().rev().find(|line| line.starts_with("[in#"));
    input
        .and_then(|line| text(line))
        .or_else(|| kept.iter().rev().find_map(|line| text(line)))
}

async fn keep_messages(video: &VideoStream, stderr: impl AsyncRead + Unpin) -> VecDeque<String> {
    let mut kept = VecDeque::new();
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(line) = worth_keeping(&line) {
            if kept.len() == KEPT_LINES {
                kept.pop_front();
            }
            kept.push_back(
                video
                    .without_secrets(&line)
                    .chars()
                    .take(300)
                    .collect::<String>(),
            );
        }
    }
    kept
}

/// Runs one connection until `end`. `Ok` means it lasted.
async fn follow(
    video: &VideoStream,
    channel: u32,
    quality: Quality,
    end: Instant,
    stall: Duration,
    seen: &mut Seen,
) -> Result<(), (Broken, VecDeque<String>)> {
    let relay = video
        .relay()
        .await
        .map_err(|err| (Broken::Start(err.kind()), VecDeque::new()))?;
    let url = video.url(relay.port(), channel, quality.subtype());
    let mut child = Command::new(video.program())
        .args(["-nostdin", "-hide_banner", "-loglevel", "level+debug"])
        .args(["-rtsp_transport", "tcp", "-i", &url])
        .args(["-map", "0:v:0", "-map", "0:a:0?", "-c", "copy"])
        .args(["-flush_packets", "1", "-f", "framecrc", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| {
            let why = match err.kind() {
                std::io::ErrorKind::NotFound => Broken::NotInstalled,
                kind => Broken::Start(kind),
            };
            (why, VecDeque::new())
        })?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        unreachable!("both were asked for above");
    };

    let read = async {
        let mut lines = BufReader::new(stdout).lines();
        let mut patience = Instant::now() + stall;
        loop {
            match timeout_at(end.min(patience), lines.next_line()).await {
                Ok(Ok(Some(line))) => {
                    if let Some(line) = Line::parse(&line) {
                        if matches!(line, Line::Frame { stream: 0, .. }) {
                            patience = Instant::now() + stall;
                        }
                        seen.take(line, Instant::now());
                    }
                }
                // Its output ended before its time.
                Ok(_) => break Some(None),
                Err(_) if Instant::now() >= end => break None,
                Err(_) => break Some(Some(Broken::Silent)),
            }
        }
    };
    let mut messages = std::pin::pin!(keep_messages(video, stderr));
    let mut read = std::pin::pin!(read);
    let mut kept = None;
    let outcome = loop {
        tokio::select! {
            outcome = &mut read => break outcome,
            all = &mut messages, if kept.is_none() => kept = Some(all),
        }
    };
    // Ends ffmpeg, and with it its messages, if it has not ended itself.
    let _ = child.kill().await;
    let Some(broken) = outcome else {
        return Ok(());
    };
    let kept = match kept {
        Some(kept) => kept,
        None => messages.await,
    };
    let broken = broken.unwrap_or_else(|| {
        if kept.iter().any(|line| line.contains("401 Unauthorized")) {
            return Broken::Refused;
        }
        Broken::Ended(
            relay
                .trouble()
                .or_else(|| reason(&kept))
                .unwrap_or_else(|| "the camera ended the video".to_owned()),
        )
    });
    Err((broken, kept))
}

/// A stream's name as printed.
fn name(channel: u32, quality: Quality) -> String {
    let quality = match quality {
        Quality::Main => "main",
        Quality::Sub => "sub",
    };
    format!("Video {channel} ({quality})")
}

struct Videos<'a, S> {
    video: &'a VideoStream,
    plan: Plan,
    started: Instant,
    /// Set when trying again is no use (no `ffmpeg`) or does harm (a
    /// refused login could lock the account). Ends every attempt.
    hopeless: &'a Cell<bool>,
    say: &'a S,
}

impl<S: Fn(String)> Videos<'_, S> {
    fn tell(&self, text: &str) {
        let at = self.started.elapsed().as_secs();
        (self.say)(format!("[{at:>3} s] {text}"));
    }

    /// Keeps a stream running until `end`, reconnecting as the hub would.
    async fn hold(&self, channel: u32, quality: Quality, end: Instant) -> Seen {
        let name = name(channel, quality);
        let mut seen = Seen::default();
        let mut last_reason = None;
        // When the latest frame came, while the stream is away.
        let mut away_since: Option<Instant> = None;
        while Instant::now() < end && !self.hopeless.get() {
            let outcome = follow(
                self.video,
                channel,
                quality,
                end,
                self.plan.stall,
                &mut seen,
            )
            .await;
            let worked = seen.first_frame.is_some();
            if let (Some(since), Some(back)) = (away_since, seen.first_frame) {
                seen.longest_away = seen.longest_away.max(back - since);
                away_since = None;
            }
            let last_frame = seen.last_frame;
            seen.disconnected();
            let Err((why, messages)) = outcome else {
                break;
            };
            seen.failed += 1;
            if worked {
                seen.breaks += 1;
                away_since = last_frame;
            }
            // The same words again and again help nobody.
            if worked || last_reason.as_ref() != Some(&why) {
                self.tell(&format!("{name}: {why}"));
                for line in &messages {
                    // How a connection that worked was set up is no news.
                    if !worked || line.contains("[error]") || line.contains("[warning]") {
                        (self.say)(format!("        {line}"));
                    }
                }
            }
            if matches!(
                why,
                Broken::Refused | Broken::NotInstalled | Broken::Start(_)
            ) {
                self.hopeless.set(true);
                break;
            }
            last_reason = Some(why);
            if seen.frames == 0 && seen.failed == ATTEMPTS {
                self.tell(&format!("{name}: given up after {ATTEMPTS} attempts."));
                break;
            }
            sleep_until(end.min(Instant::now() + self.plan.pause)).await;
        }
        if let Some(since) = away_since {
            seen.longest_away = seen.longest_away.max(since.elapsed());
            seen.gone = true;
        }
        if seen.frames == 0 {
            if seen.failed == 0 && !self.hopeless.get() {
                self.tell(&format!("{name}: no picture in this time."));
            }
        } else {
            let away = seen.longest_away.as_secs_f64();
            let breaks = match seen.breaks {
                0 => "no interruption".to_owned(),
                n if seen.gone => {
                    format!("INTERRUPTED {n} times, did not come back within {away:.0} s")
                }
                n => format!("INTERRUPTED {n} times, away for up to {away:.0} s"),
            };
            self.tell(&format!("{name}: {}, {breaks}.", seen.describe()));
        }
        seen
    }

    /// The main streams together, as the hub would use them.
    async fn main_streams(&self) -> Vec<(u32, Seen)> {
        let end = self.started + self.plan.watch;
        let [first, second] = CHANNELS;
        let late = async {
            sleep(self.plan.stagger).await;
            self.hold(second, Quality::Main, end).await
        };
        let (one, two) = tokio::join!(self.hold(first, Quality::Main, end), late);
        vec![(first, one), (second, two)]
    }
}

fn is_good(seen: &Seen, plan: Plan) -> bool {
    // Running from soon after the start to the end.
    seen.failed == 0 && seen.longest_gap < LONGEST_GOOD_GAP && seen.running * 2 > plan.watch
}

/// Logs in, listens for events while both main streams run, then looks at
/// the sub streams, and says in plain words what it saw.
pub async fn check(
    host: &str,
    video: &VideoStream,
    user: &str,
    password: &str,
    plan: Plan,
    say: impl Fn(String),
) -> Verdict {
    let mut verdict = Verdict::default();
    // First and alone: a wrong password must not be tried three times.
    let session = match dhip::check_login(host, user, password, &say).await {
        Ok(session) => Some(session),
        Err(err @ (DhipError::Refused(_) | DhipError::UnknownLogin(_))) => {
            say(format!("Failed: {err}"));
            return verdict;
        }
        Err(err) => {
            say(format!("Failed: {err}. Trying the video anyway."));
            None
        }
    };

    say(format!(
        "Watching events and video for {} seconds. WALK PAST THE CAMERA NOW.",
        plan.watch.as_secs()
    ));
    let hopeless = Cell::new(false);
    let videos = Videos {
        video,
        plan,
        started: Instant::now(),
        hopeless: &hopeless,
        say: &say,
    };
    let events = async {
        match session {
            Some(session) => dhip::check_events(session, plan.watch, &say).await,
            None => Ok(None),
        }
    };
    let (events, mains) = tokio::join!(events, videos.main_streams());
    let persons = match events {
        Ok(persons) => persons,
        Err(err) => {
            say(format!("The connection for events broke: {err}"));
            None
        }
    };
    verdict.events = persons.is_some();

    say(String::new());
    say("Now the small streams, one after the other.".to_owned());
    for channel in CHANNELS {
        if hopeless.get() {
            break;
        }
        // The other lens does not exist; its small stream will not either.
        let missing = |seen: &Seen| seen.frames == 0;
        if channel > 1 && mains.iter().any(|(c, seen)| *c == channel && missing(seen)) {
            continue;
        }
        let end = Instant::now() + plan.glance;
        videos.hold(channel, Quality::Sub, end).await;
    }

    verdict.video = mains.iter().any(|(_, seen)| is_good(seen, plan));
    say(String::new());
    say("Result".to_owned());
    say(match persons {
        Some(0) => "  Events: connected, but NO PERSON was reported.".to_owned(),
        Some(n) => format!("  Events: connected, a person was reported {n} times."),
        None => "  Events: NOT WORKING.".to_owned(),
    });
    for (channel, seen) in &mains {
        let state = if is_good(seen, plan) {
            "ran the whole time"
        } else if seen.frames > 0 {
            "INTERRUPTED"
        } else {
            "NO PICTURE"
        };
        say(format!("  {}: {state}.", name(*channel, Quality::Main)));
        if seen.longest_key_interval > GOOD_KEY_INTERVAL {
            say(format!(
                "    A key frame comes only every {:.0} seconds. In DMSS a smaller \
                 \"I frame interval\" makes the live view start faster.",
                seen.longest_key_interval
            ));
        }
    }
    say(if verdict.video {
        "  Enough for live view and recordings at this time of day.".to_owned()
    } else {
        "  Not enough for live view and recordings.".to_owned()
    });
    verdict
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framecrc_lines_are_read() {
        assert_eq!(
            Line::parse("#codec_id 0: hevc"),
            Some(Line::Codec(0, "hevc".into()))
        );
        assert_eq!(
            Line::parse("#dimensions 0: 2880x1620"),
            Some(Line::Size("2880x1620".into()))
        );
        assert_eq!(Line::parse("#tb 0: 1/4"), Some(Line::TimeBase(0, 0.25)));
        for ignored in ["#software: Lavf61.7.100", "#tb 0: 1/0", "", "nonsense", "#"] {
            assert_eq!(Line::parse(ignored), None, "{ignored}");
        }
        let frame = |text| match Line::parse(text) {
            Some(Line::Frame {
                stream,
                dts,
                bytes,
                key,
            }) => (stream, dts, bytes, key),
            other => panic!("{text}: {other:?}"),
        };
        // As ffmpeg 6.1 and 7.1 write them.
        assert_eq!(
            frame("0,      -9910,       2090,     6000,    27287, 0xeb7bc6d4, S=1,        1"),
            (0, -9910, 27287, true)
        );
        assert_eq!(
            frame("0,       2090,      14090,     6000,    10117, 0xa6489ea2, F=0x0, S=1, 1"),
            (0, 2090, 10117, false)
        );
        assert_eq!(
            frame("1,       2090,       2090,     2089,      265, 0x75577a3a"),
            (1, 2090, 265, true)
        );
        assert!(frame("0, 1, 1, 1, 9, 0x1, F=0x5").3);
    }

    #[test]
    fn a_stream_is_summed_up_over_its_connections() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let frame = |dts, key| Line::Frame {
            stream: 0,
            dts,
            bytes: 125_000,
            key,
        };
        let mut seen = Seen::default();
        seen.take(Line::Codec(0, "hevc".into()), at(0));
        seen.take(Line::Codec(1, "aac".into()), at(0));
        seen.take(Line::Size("64x48".into()), at(0));
        seen.take(Line::TimeBase(0, 0.001), at(0));
        for (dts, key) in [(0, true), (500, false), (2000, true)] {
            seen.take(frame(dts, key), at(dts as u64));
        }
        seen.disconnected();
        // The time between connections, and the jump of the camera's clock
        // across them, count for nothing.
        assert!(seen.first_frame.is_none() && seen.last_frame.is_none());
        for (dts, key) in [(900_000, true), (901_000, false)] {
            seen.take(frame(dts, key), at(dts as u64 - 800_000));
        }
        seen.disconnected();
        assert_eq!(seen.running, Duration::from_secs(3));
        assert_eq!(
            seen.describe(),
            "H.265 64x48, sound: aac, 2 pictures/s, 1.7 Mbit/s, \
             key frame every 2.0 s, longest pause 1.5 s"
        );
    }

    #[test]
    fn the_reason_is_the_message_that_explains() {
        let kept = |lines: &[&str]| lines.iter().map(|line| (*line).to_owned()).collect();
        assert_eq!(
            reason(&kept(&[
                "[rtsp] [warning] CSeq 1 expected, 0 received.",
                "[in#0] [error] Error opening input: Invalid data found",
                "[error] Error opening input file rtsp://admin:***@h/x.",
                "[fatal] Error opening input files: Invalid data found",
            ])),
            Some("Error opening input: Invalid data found".into())
        );
        assert_eq!(
            reason(&kept(&["[rtsp] [error] method SETUP failed: 461"])),
            Some("method SETUP failed: 461".into())
        );
        assert_eq!(reason(&kept(&["[rtsp] [debug] All info found"])), None);
    }

    #[test]
    fn only_messages_about_the_camera_are_kept() {
        for (line, kept) in [
            ("[debug] Reading option '-i' ... 'rtsp://u:p@h'", None),
            ("[tcp @ 0x7f] [debug] No default whitelist set", None),
            ("", None),
            (
                "[rtsp @ 0x7f29] [error] method DESCRIBE failed: 401 Unauthorized",
                Some("[rtsp] [error] method DESCRIBE failed: 401 Unauthorized"),
            ),
            (
                "[rtsp @ 0x7f29] [debug] CSeq: 3",
                Some("[rtsp] [debug] CSeq: 3"),
            ),
            ("Server: Rtsp Server/3.0", Some("Server: Rtsp Server/3.0")),
            (
                "[in#0 @ 0x7f] [error] Error opening input: Invalid data",
                Some("[in#0] [error] Error opening input: Invalid data"),
            ),
        ] {
            assert_eq!(worth_keeping(line).as_deref(), kept, "{line}");
        }
    }
}
