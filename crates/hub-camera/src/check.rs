//! Trying a camera by hand (`casita --check-camera`): does it send a
//! person event, and does its video hold up well enough for a live view
//! and recordings?

use std::cell::Cell;
use std::time::Duration;

use tokio::time::{Instant, sleep, sleep_until, timeout_at};

use crate::dhip::{self, DhipError};
use crate::mp4::{Format, Frame};
use crate::video::{Broken, VideoStream};

/// The two lenses of a P5D-5F-PV. A camera with one refuses the second.
const CHANNELS: [u32; 2] = [1, 2];
/// So many attempts, and a stream that never gave a frame is given up on. One
/// that did is tried to the end, to learn how long the camera stays away.
const ATTEMPTS: u32 = 3;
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

/// What was seen of one stream.
#[derive(Debug, Default)]
struct Seen {
    format: Option<Format>,
    /// As the camera calls it. It is not fetched.
    sound: Option<String>,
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
    first_frame: Option<Instant>,
    last_frame: Option<Instant>,
    last_key: Option<i64>,
    /// Times of the first and the latest frame, by the camera's clock.
    span: Option<(i64, i64)>,
}

impl Seen {
    /// By the camera's clock.
    fn seconds(&self, time: i64) -> f64 {
        let clock = self.format.as_ref().map_or(1, |format| format.clock);
        time as f64 / f64::from(clock.max(1))
    }

    fn take(&mut self, format: Option<Format>, frame: &Frame, now: Instant) {
        if format.is_some() {
            self.format = format;
        }
        self.bytes += frame.data.len() as u64;
        self.frames += 1;
        self.first_frame.get_or_insert(now);
        self.span = Some((self.span.map_or(frame.time, |(first, _)| first), frame.time));
        if let Some(last) = self.last_frame.replace(now) {
            self.longest_gap = self.longest_gap.max(now - last);
        }
        if frame.key
            && let Some(last) = self.last_key.replace(frame.time)
        {
            let interval = self.seconds(frame.time - last);
            self.longest_key_interval = self.longest_key_interval.max(interval);
        }
    }

    /// Closes the books on one connection.
    fn disconnected(&mut self) {
        if let (Some(first), Some(last)) = (self.first_frame.take(), self.last_frame.take()) {
            self.running += last - first;
        }
        if let Some((first, last)) = self.span.take() {
            self.played += self.seconds(last - first);
        }
        self.last_key = None;
    }

    fn describe(&self) -> String {
        let video = self.format.as_ref().map_or_else(
            || "unknown format".to_owned(),
            |format| {
                let name = if format.codec.starts_with("avc1") {
                    "H.264"
                } else {
                    "H.265"
                };
                format!("{name} {}x{}", format.width, format.height)
            },
        );
        let sound = self.sound.as_deref().unwrap_or("none");
        let mut text = format!("{video}, sound: {sound}");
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

/// Runs one connection until `end`. `Ok` means it lasted.
async fn follow(
    video: &VideoStream,
    channel: u32,
    quality: Quality,
    end: Instant,
    stall: Duration,
    seen: &mut Seen,
) -> Result<(), Broken> {
    let run = async {
        let mut video = video.connect(channel, quality.subtype(), stall).await?;
        seen.sound.clone_from(&video.sound);
        loop {
            let (format, frame) = video.next().await?;
            seen.take(format, &frame, Instant::now());
        }
    };
    timeout_at(end, run).await.unwrap_or(Ok(()))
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
    /// Set when trying again does harm: a refused login could lock the
    /// account. Ends every attempt.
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
            let Err(why) = outcome else {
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
            }
            if why == Broken::Refused {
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
    fn a_stream_is_summed_up_over_its_connections() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let frame = |time, key| Frame {
            data: vec![0; 125_000],
            time,
            key,
        };
        let mut seen = Seen {
            sound: Some("mpeg4-generic".into()),
            ..Seen::default()
        };
        let mut format = Some(crate::mp4::tests::format());
        for (time, key) in [(0, true), (500, false), (2000, true)] {
            seen.take(format.take(), &frame(time, key), at(time as u64));
        }
        seen.disconnected();
        // The time between connections, and the jump of the camera's clock
        // across them, count for nothing.
        assert!(seen.first_frame.is_none() && seen.last_frame.is_none());
        for (time, key) in [(900_000, true), (901_000, false)] {
            seen.take(None, &frame(time, key), at(time as u64 - 800_000));
        }
        seen.disconnected();
        assert_eq!(seen.running, Duration::from_secs(3));
        assert_eq!(
            seen.describe(),
            "H.264 640x360, sound: mpeg4-generic, 2 pictures/s, 1.7 Mbit/s, \
             key frame every 2.0 s, longest pause 1.5 s"
        );
    }
}
