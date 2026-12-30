//! Recorded video: plain files in one directory. A file's name says all
//! there is to know about it, so there is no list that could disagree with
//! what is there, and files can be copied or deleted by hand.
//!
//! - `<start>-<length>-<id>-<lens>-<camera>.mp4`: a finished recording of
//!   one lens; times in milliseconds;
//! - `<start>-0-<id>-<lens>-<camera>.part`: still being recorded, or cut
//!   short by a power cut.
//!
//! Everything here blocks; call it where that is allowed.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::entity::Timestamp;

pub const FINISHED: &str = "mp4";
pub const UNFINISHED: &str = "part";

/// What the name of a file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    pub start: Timestamp,
    /// Zero while it is being recorded.
    pub length: Duration,
    /// 32 random hex digits, the same for all lenses of one recording.
    pub id: String,
    /// Counts from 1.
    pub lens: u32,
    /// As in the camera's entity ids.
    pub camera: String,
}

/// Whether `id` looks like one of ours.
pub fn is_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Clip {
    pub fn file_name(&self, extension: &str) -> String {
        format!(
            "{}-{}-{}-{}-{}.{extension}",
            self.start.millis(),
            self.length.as_millis(),
            self.id,
            self.lens,
            self.camera
        )
    }

    /// Reads a file's name; also returns its extension.
    pub fn parse(name: &str) -> Option<(Self, &str)> {
        let (stem, extension) = name.rsplit_once('.')?;
        // The camera comes last because its name may contain a hyphen.
        let mut fields = stem.splitn(5, '-');
        let mut next = || fields.next();
        let clip = Self {
            start: Timestamp(next()?.parse().ok()?),
            length: Duration::from_millis(next()?.parse().ok()?),
            id: next().filter(|id| is_id(id))?.to_owned(),
            lens: next()?.parse().ok()?,
            camera: next()?.to_owned(),
        };
        Some((clip, extension))
    }
}

/// What was recorded at one time, by all of a camera's lenses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Recording {
    /// Whoever knows it can fetch the video.
    pub id: String,
    pub camera: String,
    pub at: Timestamp,
    pub seconds: u64,
    pub lenses: Vec<u32>,
}

struct Entry {
    clip: Clip,
    extension: String,
    path: PathBuf,
}

/// The directory, and how much may be in it.
#[derive(Debug, Clone)]
pub struct Recordings {
    dir: Arc<Path>,
    keep: Duration,
    max_bytes: u64,
}

impl Recordings {
    pub fn new(dir: &Path, keep: Duration, max_bytes: u64) -> Self {
        Self {
            dir: dir.into(),
            keep,
            max_bytes,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Our files, oldest first; none when the directory does not exist.
    fn entries(&self) -> io::Result<Vec<Entry>> {
        let files = match std::fs::read_dir(&self.dir) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            files => files?,
        };
        let mut entries = Vec::new();
        for file in files {
            let file = file?;
            let name = file.file_name();
            if let Some((clip, extension)) = name.to_str().and_then(Clip::parse) {
                entries.push(Entry {
                    extension: extension.to_owned(),
                    path: file.path(),
                    clip,
                });
            }
        }
        entries.sort_by_key(|entry| (entry.clip.start, entry.clip.lens));
        Ok(entries)
    }

    /// What is finished, newest first.
    pub fn list(&self) -> io::Result<Vec<Recording>> {
        let mut recordings: Vec<Recording> = Vec::new();
        for Entry {
            clip, extension, ..
        } in self.entries()?
        {
            if extension != FINISHED {
                continue;
            }
            let seconds = clip.length.as_secs_f64().round() as u64;
            // The other lenses began at almost the same time.
            match recordings.iter_mut().rev().find(|r| r.id == clip.id) {
                Some(recording) => {
                    recording.lenses.push(clip.lens);
                    recording.lenses.sort_unstable();
                    recording.seconds = recording.seconds.max(seconds);
                }
                None => recordings.push(Recording {
                    id: clip.id,
                    camera: clip.camera,
                    at: clip.start,
                    seconds,
                    lenses: vec![clip.lens],
                }),
            }
        }
        recordings.reverse();
        Ok(recordings)
    }

    /// Where a finished recording is.
    pub fn find(&self, id: &str, lens: u32) -> io::Result<Option<PathBuf>> {
        let found = self.entries()?.into_iter().find(|entry| {
            entry.extension == FINISHED && entry.clip.id == id && entry.clip.lens == lens
        });
        Ok(found.map(|entry| entry.path))
    }

    /// What a camera left unfinished when the hub was last stopped.
    pub fn unfinished(&self, camera: &str) -> io::Result<Vec<(Clip, PathBuf)>> {
        let entries = self.entries()?.into_iter();
        Ok(entries
            .filter(|entry| entry.extension == UNFINISHED && entry.clip.camera == camera)
            .map(|entry| (entry.clip, entry.path))
            .collect())
    }

    /// Deletes what is too old, then the oldest until the rest fits.
    /// Returns the number of files.
    pub fn purge(&self, now: Timestamp) -> io::Result<usize> {
        let mut entries = Vec::new();
        for entry in self.entries()? {
            // Gone since it was listed: just finished, or deleted by hand.
            if let Ok(about) = std::fs::metadata(&entry.path) {
                entries.push((entry, about.len()));
            }
        }
        let mut total: u64 = entries.iter().map(|(_, bytes)| bytes).sum();
        let oldest = now.millis() - self.keep.as_millis() as i64;
        let mut deleted = 0;
        for (entry, bytes) in entries {
            if entry.clip.start.millis() >= oldest && total <= self.max_bytes {
                break;
            }
            match std::fs::remove_file(&entry.path) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
                _ => {}
            }
            total -= bytes;
            deleted += 1;
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400_000;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let name = format!("casita-recordings-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn add(&self, start: i64, id: char, lens: u32, extension: &str) {
            let name = clip(start, id, lens).file_name(extension);
            std::fs::write(self.0.join(name), [0; 100]).unwrap();
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn clip(start: i64, id: char, lens: u32) -> Clip {
        Clip {
            start: Timestamp(start),
            length: Duration::from_millis(20_600),
            id: id.to_string().repeat(32),
            lens,
            camera: "front-door".into(),
        }
    }

    fn ids(recordings: &Recordings) -> String {
        let all = recordings.list().unwrap();
        all.iter().map(|r| &r.id[..1]).collect()
    }

    #[test]
    fn names_say_everything_and_others_are_ignored() {
        let clip = clip(1_766_000_000_000, 'a', 2);
        let name = clip.file_name(FINISHED);
        assert_eq!(Clip::parse(&name), Some((clip, FINISHED)));
        for other in [
            "holiday.mp4",
            "1-2-abc-1-door.mp4",
            "1-2-../../../../../../../../../../../..-1-door.mp4",
            "",
        ] {
            assert_eq!(Clip::parse(other), None, "{other}");
        }
    }

    #[test]
    fn lenses_of_one_recording_are_listed_together() {
        let dir = Dir::new("list");
        let recordings = Recordings::new(&dir.0, Duration::from_secs(1), 1);
        dir.add(1000, 'a', 2, FINISHED);
        dir.add(1400, 'a', 1, FINISHED);
        dir.add(9000, 'b', 1, FINISHED);
        dir.add(9500, 'c', 1, UNFINISHED);
        std::fs::write(dir.0.join("holiday.mp4"), "mine").unwrap();
        let all = recordings.list().unwrap();
        assert_eq!(ids(&recordings), "ba");
        assert_eq!(
            all[1],
            Recording {
                id: "a".repeat(32),
                camera: "front-door".into(),
                at: Timestamp(1000),
                seconds: 21,
                lenses: vec![1, 2],
            }
        );
        let id = "a".repeat(32);
        assert!(recordings.find(&id, 2).unwrap().unwrap().exists());
        assert_eq!(recordings.find(&id, 3).unwrap(), None);
        assert_eq!(recordings.find(&"c".repeat(32), 1).unwrap(), None);
        assert_eq!(recordings.unfinished("front-door").unwrap().len(), 1);
        assert!(recordings.unfinished("garden").unwrap().is_empty());

        let missing = Recordings::new(&dir.0.join("none"), Duration::ZERO, 0);
        assert!(missing.list().unwrap().is_empty());
        assert_eq!(missing.purge(Timestamp(0)).unwrap(), 0);
    }

    #[test]
    fn old_ones_go_and_then_the_oldest_until_the_rest_fits() {
        let dir = Dir::new("purge");
        let now = Timestamp(100 * DAY);
        let keep = Duration::from_secs(14 * 86_400);
        for (days, id) in [(80, 'a'), (87, 'b'), (90, 'c'), (99, 'd')] {
            dir.add(days * DAY, id, 1, FINISHED);
        }
        dir.add(DAY, 'e', 1, UNFINISHED);
        std::fs::write(dir.0.join("holiday.mp4"), [0; 5000]).unwrap();
        let purge = |bytes| {
            let recordings = Recordings::new(&dir.0, keep, bytes);
            (recordings.purge(now).unwrap(), ids(&recordings))
        };
        assert_eq!(purge(1000), (2, "dcb".into()));
        assert_eq!(purge(300), (0, "dcb".into()));
        assert_eq!(purge(299), (1, "dc".into()));
        // What is not ours stays.
        assert!(dir.0.join("holiday.mp4").exists());
    }
}
