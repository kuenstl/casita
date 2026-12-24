//! Records video while a person is seen, from some seconds before until
//! some seconds after. The video is what [`Lens`] keeps in memory anyway;
//! every second, what is new there is written to a file. When it is
//! complete, `ffmpeg` copies it into an MP4 with a proper beginning and
//! length, without decoding it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use hub_core::entity::Timestamp;
use hub_core::recordings::{Clip, FINISHED, Recordings, UNFINISHED};
use hub_core::shutdown::Shutdown;
use hub_core::status::Reporter;
use hub_core::tasks;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};
use tracing::{info, warn};

use crate::live::{Cursor, Lens};

/// `ffmpeg` only copies some megabytes.
const FINISH_LIMIT: Duration = Duration::from_secs(120);

/// How long things take; shortened by tests.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    /// Recorded from before the person was seen, as far as it is kept.
    pub before: Duration,
    /// Recorded after the person was last seen.
    pub after: Duration,
    /// Longer recordings go on in a new one.
    pub longest: Duration,
    /// Well below the time video is kept in memory.
    pub tick: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            before: Duration::from_secs(10),
            after: Duration::from_secs(10),
            longest: Duration::from_secs(120),
            tick: Duration::from_secs(1),
        }
    }
}

/// Somebody in front of the camera, until some time after they left.
#[derive(Debug, Clone, Default)]
struct Visit {
    present: bool,
    last_seen: Option<Instant>,
    /// Of the recording that is being made of it.
    id: Option<String>,
}

/// Tells the recorder when a person is there. Clones share it.
#[derive(Debug, Clone)]
pub(crate) struct Visits(watch::Sender<Visit>);

/// What guards a recording's address, so it must not be guessable.
fn new_id() -> Option<String> {
    let mut random = [0u8; 16];
    match getrandom::fill(&mut random) {
        Ok(()) => Some(random.iter().map(|byte| format!("{byte:02x}")).collect()),
        Err(err) => {
            warn!("nothing is recorded: no random numbers ({err})");
            None
        }
    }
}

impl Default for Visits {
    fn default() -> Self {
        Self(watch::Sender::new(Visit::default()))
    }
}

impl Visits {
    /// Says whether a person is there now. Returns the id of the recording
    /// that is being made.
    pub fn present(&self, present: bool) -> Option<String> {
        self.0.send_if_modified(|visit| {
            if present || visit.present {
                visit.last_seen = Some(Instant::now());
            }
            visit.present = present;
            let begins = present && visit.id.is_none();
            if begins {
                visit.id = new_id();
            }
            begins
        });
        self.0.borrow().id.clone()
    }

    async fn begun(&self) -> String {
        let mut visits = self.0.subscribe();
        loop {
            let id = visits.borrow_and_update().id.clone();
            if let Some(id) = id {
                return id;
            }
            // Not while `self` holds the sender.
            let _ = visits.changed().await;
        }
    }

    /// Ends the recording if nobody has been there for this long.
    fn over(&self, after: Duration) -> bool {
        let mut over = false;
        self.0.send_if_modified(|visit| {
            over = !visit.present && visit.last_seen.is_none_or(|at| at.elapsed() >= after);
            if over {
                visit.id = None;
            }
            false
        });
        over
    }

    /// The person is still there, but a new recording begins.
    fn go_on(&self) -> Option<String> {
        let id = new_id();
        self.0.send_if_modified(|visit| {
            visit.id.clone_from(&id);
            false
        });
        id
    }
}

/// One lens's part of a recording.
#[derive(Debug, Default)]
enum Writing {
    /// No video yet.
    #[default]
    Waiting,
    Open(Box<Open>),
    /// The disk refused; the rest of the recording goes without this lens.
    Failed,
}

#[derive(Debug)]
struct Open {
    file: File,
    clip: Clip,
    path: PathBuf,
    /// When the first picture in it arrived.
    began: Instant,
    cursor: Cursor,
}

/// Records one camera.
#[derive(Debug)]
pub(crate) struct CameraRecorder {
    /// For the log.
    pub name: String,
    /// As in the entity ids.
    pub camera: String,
    pub program: String,
    pub lenses: Vec<Lens>,
    pub visits: Visits,
    pub recordings: Recordings,
    pub timing: Timing,
    /// Whether recordings can be stored.
    pub status: Reporter,
}

impl CameraRecorder {
    /// On shutdown a recording stays unfinished; the next start finishes
    /// it, as it does after a power cut.
    pub async fn run(self, shutdown: Shutdown) {
        let mut finishing = JoinSet::new();
        let recordings = self.recordings.clone();
        let camera = self.camera.clone();
        match blocking(move || recordings.unfinished(&camera)).await {
            Ok(left) => {
                for (clip, path) in left {
                    self.finish(&mut finishing, clip, path);
                }
            }
            Err(err) => warn!(camera = %self.name, %err, "cannot look for unfinished recordings"),
        }
        let work = async {
            loop {
                let id = self.visits.begun().await;
                self.record(id, &mut finishing).await;
            }
        };
        tokio::select! {
            () = shutdown.requested() => {}
            () = work => {}
        }
    }

    /// Records until nobody is there any more.
    async fn record(&self, mut id: String, finishing: &mut JoinSet<()>) {
        let now = Instant::now();
        let mut since = now.checked_sub(self.timing.before).unwrap_or(now);
        let mut lenses: Vec<Writing> = self.lenses.iter().map(|_| Writing::Waiting).collect();
        info!(camera = %self.name, "recording");
        loop {
            while let Some(finished) = finishing.try_join_next() {
                tasks::propagate(finished);
            }
            let started = Instant::now();
            // Whether some lens's video has begun anew, which needs a new file.
            let mut interrupted = false;
            for ((lens, writing), number) in self.lenses.iter().zip(&mut lenses).zip(1..) {
                match self.write(lens, number, writing, &id, since).await {
                    Ok(true) => {}
                    Ok(false) => interrupted = true,
                    Err(err) => {
                        warn!(camera = %self.name, lens = number, %err, "cannot record");
                        self.status.down(err.to_string());
                        let failed = std::mem::replace(writing, Writing::Failed);
                        self.close(failed, finishing);
                    }
                }
            }
            let over = self.visits.over(self.timing.after);
            let full = lenses.iter().any(|writing| {
                matches!(writing, Writing::Open(open) if open.began.elapsed() >= self.timing.longest)
            });
            if over || full || interrupted {
                for writing in &mut lenses {
                    self.close(std::mem::take(writing), finishing);
                }
                if over {
                    return;
                }
                let Some(next) = self.visits.go_on() else {
                    return;
                };
                id = next;
                // Rather a second twice than one missing.
                since = started.checked_sub(self.timing.tick).unwrap_or(started);
            }
            sleep(self.timing.tick).await;
        }
    }

    /// Writes what is new. `Ok(false)` when it does not follow on what is
    /// already in the file.
    async fn write(
        &self,
        lens: &Lens,
        number: u32,
        writing: &mut Writing,
        id: &str,
        since: Instant,
    ) -> std::io::Result<bool> {
        match writing {
            Writing::Failed => {}
            Writing::Waiting => {
                let Some((bytes, began, cursor)) = lens.kept_since(since) else {
                    return Ok(true);
                };
                let clip = Clip {
                    start: Timestamp(
                        Timestamp::now().millis() - began.elapsed().as_millis() as i64,
                    ),
                    length: Duration::ZERO,
                    id: id.to_owned(),
                    lens: number,
                    camera: self.camera.clone(),
                };
                let path = self.recordings.dir().join(clip.file_name(UNFINISHED));
                let mut file = File::create(&path).await?;
                let written = append(&mut file, &bytes).await;
                *writing = Writing::Open(Box::new(Open {
                    file,
                    clip,
                    path,
                    began,
                    cursor,
                }));
                written?;
            }
            Writing::Open(open) => {
                let Some((bytes, cursor)) = lens.kept_after(open.cursor) else {
                    return Ok(false);
                };
                append(&mut open.file, &bytes).await?;
                open.cursor = cursor;
            }
        }
        Ok(true)
    }

    fn close(&self, writing: Writing, finishing: &mut JoinSet<()>) {
        if let Writing::Open(open) = writing {
            self.finish(finishing, open.clip, open.path);
        }
    }

    /// Makes the finished file in the background, then makes room.
    fn finish(&self, finishing: &mut JoinSet<()>, mut clip: Clip, path: PathBuf) {
        let (program, camera) = (self.program.clone(), self.name.clone());
        let (recordings, status) = (self.recordings.clone(), self.status.clone());
        finishing.spawn(async move {
            let about = tokio::fs::metadata(&path).await;
            // A power cut can leave the name without what was written.
            if about.as_ref().is_ok_and(|about| about.len() == 0) {
                let _ = tokio::fs::remove_file(&path).await;
                return;
            }
            // Written to until its end.
            let length = about
                .and_then(|about| about.modified())
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |at| at.as_millis() as i64 - clip.start.millis());
            // Not even one millisecond if the clock was set back.
            clip.length = Duration::from_millis(u64::try_from(length).unwrap_or(0));
            let done = path.with_file_name(clip.file_name(FINISHED));
            match complete(&program, &path, &done).await {
                Ok(None) => {
                    info!(%camera, lens = clip.lens, length = ?clip.length, "recorded");
                    status.up();
                }
                Ok(Some(problem)) => {
                    warn!(%camera, lens = clip.lens, %problem, "ffmpeg could not finish a recording; it is kept as it is");
                    status.down("ffmpeg could not finish a recording");
                }
                Err(err) => {
                    warn!(%camera, lens = clip.lens, %err, "recording not finished");
                    status.down(err.to_string());
                }
            }
            match blocking(move || recordings.purge(Timestamp::now())).await {
                Ok(0) => {}
                Ok(files) => info!(files, "old recordings deleted"),
                Err(err) => warn!(%err, "cannot delete old recordings"),
            }
        });
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tasks::propagate(tokio::task::spawn_blocking(work).await)
        .unwrap_or_else(|| Err(std::io::ErrorKind::Interrupted.into()))
}

async fn append(file: &mut File, bytes: &[u8]) -> std::io::Result<()> {
    file.write_all(bytes).await?;
    // Otherwise an error only shows with the next write.
    file.flush().await
}

/// Turns the pieces in `part` into the file `done`. If `ffmpeg` cannot, the
/// pieces are kept as they are, because most players can make something of
/// them, and what it said is returned.
async fn complete(program: &str, part: &Path, done: &Path) -> std::io::Result<Option<String>> {
    let new = part.with_extension("new");
    let copy = Command::new(program)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "mp4", "-i"])
        .arg(part)
        .args(["-map", "0:v:0", "-c", "copy"])
        // The table of contents first, so that playing starts at once.
        .args(["-movflags", "+faststart", "-f", "mp4"])
        .arg(&new)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let problem = match timeout(FINISH_LIMIT, copy).await {
        Ok(Ok(output)) if output.status.success() => None,
        Ok(Ok(output)) => {
            let said = String::from_utf8_lossy(&output.stderr);
            let last = said.lines().last().unwrap_or("no reason given");
            Some(last.chars().take(200).collect())
        }
        Ok(Err(err)) => Some(err.to_string()),
        Err(_) => Some("it took too long".to_owned()),
    };
    if let Some(problem) = problem {
        let _ = tokio::fs::remove_file(&new).await;
        tokio::fs::rename(part, done).await?;
        return Ok(Some(problem));
    }
    tokio::fs::rename(&new, done).await?;
    tokio::fs::remove_file(part).await?;
    Ok(None)
}
