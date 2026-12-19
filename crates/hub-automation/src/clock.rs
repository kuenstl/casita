//! Wall-clock time in the configured time zone.

use jiff::civil::Weekday;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

use crate::rule::{Days, TimeOfDay};

/// Where the engine gets the local time from; replaced in tests.
pub trait Clock: Send + Sync {
    fn now(&self) -> ZonedDateTime;
}

/// The real clock in a fixed time zone.
#[derive(Debug, Clone)]
pub struct SystemClock {
    zone: TimeZone,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown time zone {name:?}: {reason}")]
pub struct UnknownTimeZone {
    pub name: String,
    pub reason: String,
}

impl SystemClock {
    /// `name` is an IANA name such as `Europe/Vienna`; `None` uses the
    /// system's time zone (UTC if the system does not say).
    pub fn new(name: Option<&str>) -> Result<Self, UnknownTimeZone> {
        let zone = match name {
            Some(name) => TimeZone::get(name).map_err(|err| UnknownTimeZone {
                name: name.to_owned(),
                reason: err.to_string(),
            })?,
            None => TimeZone::system(),
        };
        Ok(Self { zone })
    }

    pub fn zone_name(&self) -> &str {
        self.zone.iana_name().unwrap_or("unnamed")
    }
}

impl Clock for SystemClock {
    fn now(&self) -> ZonedDateTime {
        Timestamp::now().to_zoned_datetime(self.zone.clone())
    }
}

pub fn time_of_day(now: &ZonedDateTime) -> TimeOfDay {
    TimeOfDay {
        hour: now.hour(),
        minute: now.minute(),
    }
}

pub fn weekday(now: &ZonedDateTime) -> Weekday {
    now.weekday()
}

/// The first moment strictly after `now` at which the local clock shows
/// `at` on one of `days`.
///
/// Daylight saving: a time skipped in spring happens at the corresponding
/// later instant (02:30 becomes 03:30); a time repeated in autumn happens
/// once, the first time.
pub fn next_occurrence(now: &ZonedDateTime, at: TimeOfDay, days: Days) -> Option<ZonedDateTime> {
    let mut date = now.date();
    // Today plus a full week covers every non-empty set of days.
    for _ in 0..=8 {
        if days.contains(date.weekday())
            && let Ok(candidate) = date
                .at(at.hour, at.minute, 0, 0)
                .to_zoned_datetime(now.time_zone().clone())
            && candidate > *now
        {
            return Some(candidate);
        }
        date = date.tomorrow().ok()?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> ZonedDateTime {
        text.parse().unwrap()
    }

    fn time(hour: i8, minute: i8) -> TimeOfDay {
        TimeOfDay { hour, minute }
    }

    #[test]
    fn next_is_today_or_tomorrow() {
        let now = at("2026-12-19T10:00:00+01:00[Europe/Vienna]");
        assert_eq!(
            next_occurrence(&now, time(21, 30), Days::ALL).unwrap(),
            at("2026-12-19T21:30:00+01:00[Europe/Vienna]")
        );
        assert_eq!(
            next_occurrence(&now, time(7, 0), Days::ALL).unwrap(),
            at("2026-12-20T07:00:00+01:00[Europe/Vienna]")
        );
        // Exactly now is not "after now".
        assert_eq!(
            next_occurrence(&now, time(10, 0), Days::ALL).unwrap(),
            at("2026-12-20T10:00:00+01:00[Europe/Vienna]")
        );
    }

    #[test]
    fn spring_forward_and_fall_back() {
        // 2026-03-29: 02:00 jumps to 03:00 in Vienna.
        let before = at("2026-03-28T12:00:00+01:00[Europe/Vienna]");
        assert_eq!(
            next_occurrence(&before, time(2, 30), Days::ALL).unwrap(),
            at("2026-03-29T03:30:00+02:00[Europe/Vienna]")
        );
        // The day is only 23 hours long, 07:00 still means 07:00.
        assert_eq!(
            next_occurrence(
                &at("2026-03-28T08:00:00+01:00[Europe/Vienna]"),
                time(7, 0),
                Days::ALL
            )
            .unwrap(),
            at("2026-03-29T07:00:00+02:00[Europe/Vienna]")
        );
        // 2026-10-25: 03:00 falls back to 02:00, so 02:30 happens twice.
        let first = next_occurrence(
            &at("2026-10-24T12:00:00+02:00[Europe/Vienna]"),
            time(2, 30),
            Days::ALL,
        )
        .unwrap();
        assert_eq!(first, at("2026-10-25T02:30:00+02:00[Europe/Vienna]"));
        // After the first one the next is tomorrow, not the repeat.
        assert_eq!(
            next_occurrence(&first, time(2, 30), Days::ALL).unwrap(),
            at("2026-10-26T02:30:00+01:00[Europe/Vienna]")
        );
    }

    #[test]
    fn unknown_zone_is_an_error() {
        assert!(SystemClock::new(Some("Europe/Vienna")).is_ok());
        assert!(SystemClock::new(Some("Mars/Olympus")).is_err());
        assert!(SystemClock::new(None).is_ok());
    }
}
