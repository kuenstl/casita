//! The nowcast answer and what the hub reads from it.

use serde::Deserialize;

/// One step of the nowcast.
const STEP_MILLIS: i64 = 15 * 60 * 1000;
/// Steps that make up "the next hour".
const HOUR_STEPS: usize = 4;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum NowcastError {
    #[error("not a nowcast answer: {0}")]
    Format(String),
    #[error("the answer has no rain values for this place")]
    Empty,
    #[error("cannot read the time {0:?}")]
    Time(String),
}

/// Rain amounts per 15 minutes, each for the quarter hour that ends at
/// its time.
#[derive(Debug, Clone, PartialEq)]
pub struct Nowcast {
    /// (end of the quarter hour in Unix milliseconds, millimetres)
    steps: Vec<(i64, f64)>,
}

/// What the hub shows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rain {
    /// Rain in the current quarter hour, as a rate in mm/h.
    pub rate: f64,
    /// Rain expected within the next hour, in mm.
    pub next_hour: f64,
}

#[derive(Deserialize)]
struct Answer {
    timestamps: Vec<String>,
    features: Vec<Feature>,
}

#[derive(Deserialize)]
struct Feature {
    properties: Properties,
}

#[derive(Deserialize)]
struct Properties {
    parameters: Parameters,
}

#[derive(Deserialize)]
struct Parameters {
    rr: Series,
}

#[derive(Deserialize)]
struct Series {
    data: Vec<Option<f64>>,
}

impl Nowcast {
    pub fn parse(body: &str) -> Result<Self, NowcastError> {
        let answer: Answer =
            serde_json::from_str(body).map_err(|err| NowcastError::Format(err.to_string()))?;
        let feature = answer.features.first().ok_or(NowcastError::Empty)?;
        let mut steps = Vec::new();
        for (time, amount) in answer
            .timestamps
            .iter()
            .zip(&feature.properties.parameters.rr.data)
        {
            // A gap in the data is not "dry".
            let Some(amount) = amount.filter(|mm| mm.is_finite()) else {
                continue;
            };
            let end = unix_millis(time).ok_or_else(|| NowcastError::Time(time.clone()))?;
            steps.push((end, amount.max(0.0)));
        }
        if steps.is_empty() {
            return Err(NowcastError::Empty);
        }
        steps.sort_by_key(|(end, _)| *end);
        Ok(Self { steps })
    }

    /// The rain around `now` (Unix milliseconds); `None` when the
    /// nowcast does not cover that moment (too old, or not yet begun).
    pub fn rain_at(&self, now: i64) -> Option<Rain> {
        let first = self.steps.iter().position(|(end, _)| *end > now)?;
        if self.steps[first].0 - now > STEP_MILLIS {
            return None;
        }
        let hour = &self.steps[first..self.steps.len().min(first + HOUR_STEPS)];
        Some(Rain {
            rate: round(self.steps[first].1 * 4.0),
            next_hour: round(hour.iter().map(|(_, mm)| mm).sum()),
        })
    }
}

/// Two decimals: the service reports hundredths of a millimetre.
fn round(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Reads `2026-12-20T14:00+00:00` (seconds optional) as Unix milliseconds.
fn unix_millis(text: &str) -> Option<i64> {
    let (date, rest) = text.split_once('T')?;
    let mut date = date.split('-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    if date.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (clock, offset) = match rest.strip_suffix('Z') {
        Some(clock) => (clock, 0),
        None => {
            let at = rest.rfind(['+', '-'])?;
            let (clock, zone) = rest.split_at(at);
            let (hours, minutes) = zone[1..].split_once(':')?;
            let minutes = hours.parse::<i64>().ok()? * 60 + minutes.parse::<i64>().ok()?;
            (
                clock,
                if zone.starts_with('-') {
                    -minutes
                } else {
                    minutes
                },
            )
        }
    };
    let mut clock = clock.split(':').map(|part| part.parse::<i64>().ok());
    let (hour, minute) = (clock.next()??, clock.next()??);
    let second = clock.next().unwrap_or(Some(0))?;
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..61).contains(&second) {
        return None;
    }

    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;

    Some((days * 86_400 + hour * 3600 + (minute - offset) * 60 + second) * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRY: &str = include_str!("../tests/fixtures/nowcast_dry.json");
    const RAIN: &str = include_str!("../tests/fixtures/nowcast_rain.json");

    fn at(text: &str) -> i64 {
        unix_millis(text).unwrap()
    }

    #[test]
    fn reads_times_with_and_without_seconds_and_offsets() {
        assert_eq!(at("1970-01-01T00:00+00:00"), 0);
        assert_eq!(at("2026-12-20T14:00+00:00"), 1_797_775_200_000);
        assert_eq!(at("2026-12-20T15:00+01:00"), at("2026-12-20T14:00+00:00"));
        assert_eq!(
            at("2026-12-20T14:00:30Z"),
            at("2026-12-20T14:00+00:00") + 30_000
        );
        assert_eq!(
            at("2024-02-29T23:59+00:00") + 60_000,
            at("2024-03-01T00:00+00:00")
        );
        for bad in [
            "",
            "2026-12-20",
            "2026-13-20T14:00+00:00",
            "2026-12-20T25:00+00:00",
            "x",
        ] {
            assert_eq!(unix_millis(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_dry_nowcast_reads_as_zero() {
        let nowcast = Nowcast::parse(DRY).unwrap();
        assert_eq!(
            nowcast.rain_at(at("2026-12-20T14:20+00:00")),
            Some(Rain {
                rate: 0.0,
                next_hour: 0.0
            })
        );
    }

    #[test]
    fn rain_is_the_current_quarter_hour_and_the_sum_of_four() {
        let nowcast = Nowcast::parse(RAIN).unwrap();
        // 14:20 lies in the quarter hour that ends 14:30: 1.11 mm.
        assert_eq!(
            nowcast.rain_at(at("2026-12-20T14:20+00:00")),
            Some(Rain {
                rate: 4.44,
                next_hour: 5.47
            })
        );
        // The end of a quarter hour belongs to the next one.
        assert_eq!(
            nowcast.rain_at(at("2026-12-20T14:30+00:00")).unwrap().rate,
            6.04
        );
    }

    #[test]
    fn the_last_steps_sum_what_is_left() {
        let nowcast = Nowcast::parse(RAIN).unwrap();
        let rain = nowcast.rain_at(at("2026-12-20T16:40+00:00")).unwrap();
        assert_eq!(
            rain,
            Rain {
                rate: 1.92,
                next_hour: 0.48
            }
        );
    }

    #[test]
    fn a_nowcast_that_does_not_cover_now_gives_nothing() {
        let nowcast = Nowcast::parse(RAIN).unwrap();
        assert_eq!(nowcast.rain_at(at("2026-12-20T16:45+00:00")), None);
        assert_eq!(nowcast.rain_at(at("2026-12-21T09:00+00:00")), None);
        assert_eq!(nowcast.rain_at(at("2026-12-20T13:00+00:00")), None);
    }

    #[test]
    fn gaps_and_other_answers_are_errors_not_dry_weather() {
        let gaps = DRY.replace("0.0", "null");
        assert_eq!(Nowcast::parse(&gaps), Err(NowcastError::Empty));
        let outside = r#"{"detail":"Requested point 40.0,16.37 is outside of dataset bounds!"}"#;
        assert!(matches!(
            Nowcast::parse(outside),
            Err(NowcastError::Format(_))
        ));
        assert!(matches!(
            Nowcast::parse("<html>"),
            Err(NowcastError::Format(_))
        ));
    }
}
