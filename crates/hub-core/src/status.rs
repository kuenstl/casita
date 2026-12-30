//! How the hub's parts are doing: each connection and the database report
//! here whether they work, since when, and what went wrong last.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::entity::Timestamp;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PartState {
    /// Has neither worked nor failed yet.
    Starting,
    Up,
    Down,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub at: Timestamp,
    pub message: String,
}

/// One part of the hub, counted since the hub started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Part {
    pub name: String,
    pub state: PartState,
    /// When it entered this state.
    pub since: Timestamp,
    /// True for what the hub as a whole does not depend on, above all
    /// single devices: one that is unplugged is not the hub's fault, so it
    /// does not make the hub "degraded".
    pub minor: bool,
    /// How often it went from up to down.
    pub interruptions: u64,
    /// Records dropped because they could not be stored in time.
    pub lost: u64,
    /// Kept after the part has recovered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_problem: Option<Problem>,
}

type Parts = BTreeMap<String, Part>;

/// Shared list of the hub's parts. Cheap to clone.
#[derive(Debug, Clone)]
pub struct StatusBoard {
    started: Timestamp,
    /// For the uptime: a Pi's clock may be set only after the start.
    started_at: Instant,
    parts: Arc<Mutex<Parts>>,
}

impl Default for StatusBoard {
    fn default() -> Self {
        Self {
            started: Timestamp::now(),
            started_at: Instant::now(),
            parts: Arc::default(),
        }
    }
}

impl StatusBoard {
    fn parts(&self) -> MutexGuard<'_, Parts> {
        self.parts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn started(&self) -> Timestamp {
        self.started
    }

    pub fn uptime(&self) -> Duration {
        self.started_at.elapsed()
    }

    fn add(&self, name: &str, minor: bool) -> Reporter {
        self.parts().entry(name.to_owned()).or_insert_with(|| Part {
            name: name.to_owned(),
            state: PartState::Starting,
            since: Timestamp::now(),
            minor,
            interruptions: 0,
            lost: 0,
            last_problem: None,
        });
        Reporter {
            board: self.clone(),
            name: name.into(),
        }
    }

    /// Adds a part the hub as a whole relies on.
    pub fn part(&self, name: &str) -> Reporter {
        self.add(name, false)
    }

    /// Adds a part whose failure leaves the rest of the hub as it is, such
    /// as the connection to one device.
    pub fn minor(&self, name: &str) -> Reporter {
        self.add(name, true)
    }

    /// All parts, ordered by name.
    pub fn list(&self) -> Vec<Part> {
        self.parts().values().cloned().collect()
    }

    /// The parts that make the hub "degraded".
    pub fn problems(&self) -> Vec<Part> {
        let mut parts = self.list();
        parts.retain(|part| part.state == PartState::Down && !part.minor);
        parts
    }
}

/// Reports for one part. The default one reports to nobody.
#[derive(Debug, Clone)]
pub struct Reporter {
    board: StatusBoard,
    name: Arc<str>,
}

impl Default for Reporter {
    fn default() -> Self {
        StatusBoard::default().part("")
    }
}

impl Reporter {
    fn change(&self, change: impl FnOnce(&mut Part)) {
        if let Some(part) = self.board.parts().get_mut(&*self.name) {
            change(part);
        }
    }

    pub fn up(&self) {
        self.change(|part| {
            if part.state != PartState::Up {
                part.state = PartState::Up;
                part.since = Timestamp::now();
            }
        });
    }

    /// `message` is shown to everyone who can read the API: no secrets, and
    /// no address that carries one.
    pub fn down(&self, message: impl Into<String>) {
        let now = Timestamp::now();
        self.change(|part| {
            if part.state == PartState::Up {
                part.interruptions += 1;
            }
            if part.state != PartState::Down {
                part.state = PartState::Down;
                part.since = now;
            }
            part.last_problem = Some(Problem {
                at: now,
                message: message.into(),
            });
        });
    }

    /// Counts records that are gone for good.
    pub fn lost(&self, records: u64) {
        self.change(|part| part.lost += records);
    }

    /// Takes the part off the list.
    pub fn remove(&self) {
        self.board.parts().remove(&*self.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn only(board: &StatusBoard) -> Part {
        let mut parts = board.list();
        assert_eq!(parts.len(), 1);
        parts.remove(0)
    }

    #[test]
    fn a_part_starts_undecided_and_is_no_problem() {
        let board = StatusBoard::default();
        let _mqtt = board.part("mqtt");
        assert_eq!(only(&board).state, PartState::Starting);
        assert!(board.problems().is_empty());
    }

    #[test]
    fn interruptions_count_outages_not_failed_attempts() {
        let board = StatusBoard::default();
        let mqtt = board.part("mqtt");
        mqtt.down("refused");
        assert_eq!(only(&board).interruptions, 0, "it was never up");
        mqtt.up();
        mqtt.down("gone");
        let since = only(&board).since;
        mqtt.down("refused");
        mqtt.down("refused again");

        let part = only(&board);
        assert_eq!(part.interruptions, 1);
        assert_eq!(part.since, since, "still the same outage");
        assert_eq!(part.last_problem.unwrap().message, "refused again");
        assert_eq!(board.problems().len(), 1);
    }

    #[test]
    fn the_last_problem_outlives_the_recovery() {
        let board = StatusBoard::default();
        let history = board.part("history");
        history.down("disk full");
        history.lost(3);
        history.lost(2);
        history.up();
        let part = only(&board);
        assert_eq!(part.state, PartState::Up);
        assert_eq!(part.lost, 5);
        assert_eq!(part.last_problem.unwrap().message, "disk full");
        assert!(board.problems().is_empty());
    }

    #[test]
    fn a_device_is_listed_but_does_not_degrade_the_hub() {
        let board = StatusBoard::default();
        let plug = board.minor("shelly.plug");
        plug.down("unplugged");
        assert_eq!(only(&board).state, PartState::Down);
        assert!(board.problems().is_empty());

        plug.remove();
        assert!(board.list().is_empty());
        plug.up();
        assert!(board.list().is_empty());
    }
}
