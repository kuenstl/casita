//! Automation rules as written in `[[automation]]` tables.

use std::time::Duration;

use hub_core::command::{Action, ActionKind, ActionParts, Celsius, Command, Source};
use hub_core::entity::{CoverMotion, EntityId, EntityKind, EntityState, SensorValue};
use jiff::civil::Weekday;
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("automation {name:?}: {problem}")]
pub struct RuleError {
    pub name: String,
    pub problem: String,
}

/// A local time of day, to the minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TimeOfDay {
    pub hour: i8,
    pub minute: i8,
}

impl TimeOfDay {
    pub fn parse(text: &str) -> Option<Self> {
        let (hour, minute) = text.split_once(':')?;
        if hour.len() > 2 || minute.len() != 2 {
            return None;
        }
        let (hour, minute) = (hour.parse::<i8>().ok()?, minute.parse::<i8>().ok()?);
        ((0..24).contains(&hour) && (0..60).contains(&minute)).then_some(Self { hour, minute })
    }
}

/// A set of weekdays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Days(u8);

impl Days {
    pub const ALL: Self = Self(0x7f);

    fn bit(day: Weekday) -> u8 {
        1 << day.to_monday_zero_offset()
    }

    pub fn contains(self, day: Weekday) -> bool {
        self.0 & Self::bit(day) != 0
    }

    fn parse(names: &[String]) -> Result<Self, String> {
        let mut days = 0;
        for name in names {
            let day = match name.to_ascii_lowercase().as_str() {
                "mon" | "monday" => Weekday::Monday,
                "tue" | "tuesday" => Weekday::Tuesday,
                "wed" | "wednesday" => Weekday::Wednesday,
                "thu" | "thursday" => Weekday::Thursday,
                "fri" | "friday" => Weekday::Friday,
                "sat" | "saturday" => Weekday::Saturday,
                "sun" | "sunday" => Weekday::Sunday,
                _ => return Err(format!("unknown day {name:?} (use mon, tue, ... sun)")),
            };
            days |= Self::bit(day);
        }
        if days == 0 {
            return Err("days must not be empty".into());
        }
        Ok(Self(days))
    }
}

/// A test on an entity's state.
#[derive(Debug, Clone, PartialEq)]
pub struct Test {
    /// `on`, `off`, a cover state such as `open`, or a sensor's text.
    pub equals: Option<String>,
    pub above: Option<f64>,
    pub below: Option<f64>,
}

/// The word a state is written as in a rule: `on`/`off`, a cover state, or
/// the text of a sensor. Numbers have none.
pub fn word(state: &EntityState) -> Option<String> {
    let word = match state {
        EntityState::Switch { on }
        | EntityState::Light { on, .. }
        | EntityState::BinarySensor { on } => {
            if *on {
                "on"
            } else {
                "off"
            }
        }
        EntityState::Cover { motion, .. } => match motion {
            CoverMotion::Open => "open",
            CoverMotion::Closed => "closed",
            CoverMotion::Opening => "opening",
            CoverMotion::Closing => "closing",
            CoverMotion::Stopped => "stopped",
        },
        EntityState::Lock { locked: true } => "locked",
        EntityState::Lock { locked: false } => "unlocked",
        EntityState::Sensor {
            value: SensorValue::Text(text),
        } => return Some(text.to_ascii_lowercase()),
        EntityState::Sensor { .. } => return None,
    };
    Some(word.to_owned())
}

/// The number a threshold is compared with: a sensor reading, a cover's
/// position or a light's brightness.
fn number(state: &EntityState) -> Option<f64> {
    match state {
        EntityState::Sensor {
            value: SensorValue::Number(number),
        } => Some(*number),
        EntityState::Cover { position, .. } => position.map(f64::from),
        EntityState::Light { brightness, .. } => brightness.map(f64::from),
        _ => None,
    }
}

impl Test {
    pub fn holds(&self, state: &EntityState) -> bool {
        self.holds_within(state, 0.0)
    }

    /// Whether the test compares numbers (`above` / `below`).
    pub fn is_threshold(&self) -> bool {
        self.above.is_some() || self.below.is_some()
    }

    /// Like [`Test::holds`], but with the thresholds moved outwards by
    /// `margin`: used to decide whether a test that held still does.
    pub fn holds_within(&self, state: &EntityState, margin: f64) -> bool {
        if let Some(expected) = &self.equals
            && word(state).as_ref() != Some(expected)
        {
            return false;
        }
        if self.above.is_none() && self.below.is_none() {
            return true;
        }
        let Some(value) = number(state) else {
            return false;
        };
        self.above.is_none_or(|limit| value > limit - margin)
            && self.below.is_none_or(|limit| value < limit + margin)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Trigger {
    /// Fires when `test` starts to hold (and has held for `hold`).
    State {
        entity: EntityId,
        /// Only fire when coming from this state.
        from: Option<String>,
        test: Test,
        hold: Duration,
        /// Once a threshold test holds, the value has to move this far
        /// back past the limit before it counts as over.
        hysteresis: f64,
    },
    /// Fires at a local time of day.
    Time { at: TimeOfDay, days: Days },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Condition {
    State {
        entity: EntityId,
        test: Test,
    },
    /// Local time window; may wrap around midnight.
    Time {
        after: Option<TimeOfDay>,
        before: Option<TimeOfDay>,
        days: Days,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// Waited before the action is carried out.
    pub delay: Duration,
    pub action: StepAction,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StepAction {
    Command(Command),
    /// Raises a notification. `message` may contain `{value}` and
    /// `{name}`, filled from the trigger entity.
    Notify {
        title: String,
        message: String,
    },
}

impl Step {
    pub fn command(&self) -> Option<&Command> {
        match &self.action {
            StepAction::Command(command) => Some(command),
            StepAction::Notify { .. } => None,
        }
    }
}

pub const DEFAULT_TITLE: &str = "casita";
const PLACEHOLDERS: [&str; 2] = ["{value}", "{name}"];

/// How a state reads in a notification: `61.5`, `on`, `closed`.
pub fn display(state: &EntityState) -> String {
    match (word(state), number(state)) {
        (Some(word), _) => word,
        (None, Some(number)) => {
            let rounded = (number * 10.0).round() / 10.0;
            format!("{rounded}")
        }
        (None, None) => "?".into(),
    }
}

/// Fills the placeholders of a notification text.
pub fn render(message: &str, name: Option<&str>, state: Option<&EntityState>) -> String {
    message
        .replace("{value}", &state.map_or("?".into(), display))
        .replace("{name}", name.unwrap_or("?"))
}

/// Finds placeholders the engine could not fill.
fn check_placeholders(text: &str, has_entity: bool) -> Result<(), String> {
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        let end = rest[start..]
            .find('}')
            .ok_or_else(|| format!("unclosed '{{' in {text:?}"))?;
        let placeholder = &rest[start..=start + end];
        if !PLACEHOLDERS.contains(&placeholder) {
            return Err(format!(
                "unknown placeholder {placeholder} in {text:?}; there are {{value}} and {{name}}"
            ));
        }
        if !has_entity {
            return Err(format!(
                "{placeholder} needs a trigger with an entity, a time trigger has none"
            ));
        }
        rest = &rest[start + end + 1..];
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub name: String,
    pub enabled: bool,
    pub trigger: Trigger,
    pub conditions: Vec<Condition>,
    pub steps: Vec<Step>,
}

/// Whether an entity of `kind` could ever accept `action`.
pub fn fits(kind: EntityKind, action: ActionKind) -> bool {
    match kind {
        EntityKind::Switch => ActionKind::SWITCH.contains(&action) || action == ActionKind::Play,
        EntityKind::Light => {
            ActionKind::SWITCH.contains(&action) || action == ActionKind::SetBrightness
        }
        // Not `Unlock`, see `step`.
        EntityKind::Lock => action == ActionKind::Lock,
        EntityKind::Cover => matches!(
            action,
            ActionKind::Open | ActionKind::Close | ActionKind::Stop | ActionKind::SetPosition
        ),
        // A radio's volume and source, what a thermostat heats up to:
        // readings that can also be set.
        EntityKind::Sensor => matches!(
            action,
            ActionKind::SetVolume | ActionKind::SetSource | ActionKind::SetTemperature
        ),
        EntityKind::BinarySensor => false,
    }
}

/// Parses `"30s"`, `"5m"`, `"2h"` or `"500ms"`.
pub fn parse_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit())?;
    let (digits, unit) = text.split_at(split);
    let amount: u64 = digits.parse().ok()?;
    let duration = match unit.trim() {
        "ms" => Duration::from_millis(amount),
        "s" => Duration::from_secs(amount),
        "m" | "min" => Duration::from_secs(amount.checked_mul(60)?),
        "h" => Duration::from_secs(amount.checked_mul(3600)?),
        _ => return None,
    };
    // Longer waits would not survive a restart anyway.
    (duration <= Duration::from_secs(86_400)).then_some(duration)
}

/// `"on"` may also be written as the TOML boolean `true`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Word {
    Text(String),
    Flag(bool),
}

impl Word {
    fn into_word(self) -> String {
        match self {
            Self::Text(text) => text.trim().to_ascii_lowercase(),
            Self::Flag(true) => "on".into(),
            Self::Flag(false) => "off".into(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTrigger {
    entity: Option<String>,
    to: Option<Word>,
    from: Option<Word>,
    above: Option<f64>,
    below: Option<f64>,
    #[serde(rename = "for")]
    hold: Option<String>,
    hysteresis: Option<f64>,
    at: Option<String>,
    days: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCondition {
    entity: Option<String>,
    state: Option<Word>,
    above: Option<f64>,
    below: Option<f64>,
    after: Option<String>,
    before: Option<String>,
    days: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    entity: Option<String>,
    #[serde(rename = "do")]
    action: Option<ActionKind>,
    position: Option<u8>,
    preset: Option<u8>,
    volume: Option<u8>,
    input: Option<Source>,
    brightness: Option<u8>,
    temperature: Option<Celsius>,
    notify: Option<String>,
    title: Option<String>,
    delay: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    name: String,
    #[serde(default = "yes")]
    enabled: bool,
    trigger: RawTrigger,
    #[serde(default)]
    condition: Vec<RawCondition>,
    action: Vec<RawStep>,
}

fn entity(raw: &str) -> Result<EntityId, String> {
    EntityId::parse(raw).map_err(|err| err.to_string())
}

fn time(field: &str, raw: &str) -> Result<TimeOfDay, String> {
    TimeOfDay::parse(raw).ok_or_else(|| format!("{field} = {raw:?} is not a time like \"21:30\""))
}

fn duration(field: &str, raw: &str) -> Result<Duration, String> {
    parse_duration(raw).ok_or_else(|| {
        format!("{field} = {raw:?} is not a duration like \"30s\", \"5m\" or \"2h\" (at most 24h)")
    })
}

fn test(equals: Option<Word>, above: Option<f64>, below: Option<f64>) -> Result<Test, String> {
    if let (Some(above), Some(below)) = (above, below)
        && above >= below
    {
        return Err(format!(
            "above = {above} and below = {below} can never both hold"
        ));
    }
    if [above, below]
        .iter()
        .flatten()
        .any(|limit| !limit.is_finite())
    {
        return Err("thresholds must be finite numbers".into());
    }
    Ok(Test {
        equals: equals.map(Word::into_word),
        above,
        below,
    })
}

fn trigger(raw: RawTrigger) -> Result<Trigger, String> {
    match (raw.entity, raw.at) {
        (Some(_), Some(_)) => Err("trigger has both entity and at; use one".into()),
        (None, None) => Err("trigger needs either entity (state change) or at (time)".into()),
        (None, Some(at)) => {
            if raw.to.is_some()
                || raw.from.is_some()
                || raw.above.is_some()
                || raw.below.is_some()
                || raw.hold.is_some()
                || raw.hysteresis.is_some()
            {
                return Err("a time trigger takes only at and days".into());
            }
            Ok(Trigger::Time {
                at: time("at", &at)?,
                days: raw.days.as_deref().map_or(Ok(Days::ALL), Days::parse)?,
            })
        }
        (Some(id), None) => {
            if raw.days.is_some() {
                return Err("days belongs to a time trigger; use a condition instead".into());
            }
            if raw.to.is_none() && raw.above.is_none() && raw.below.is_none() {
                return Err("a state trigger needs to, above or below".into());
            }
            let hysteresis = raw.hysteresis.unwrap_or(0.0);
            if !hysteresis.is_finite() || hysteresis < 0.0 {
                return Err("hysteresis must be zero or a positive number".into());
            }
            if hysteresis > 0.0 && raw.above.is_none() && raw.below.is_none() {
                return Err("hysteresis needs above or below".into());
            }
            Ok(Trigger::State {
                hysteresis,
                entity: entity(&id)?,
                from: raw.from.map(Word::into_word),
                test: test(raw.to, raw.above, raw.below)?,
                hold: raw
                    .hold
                    .as_deref()
                    .map_or(Ok(Duration::ZERO), |hold| duration("for", hold))?,
            })
        }
    }
}

fn condition(raw: RawCondition) -> Result<Condition, String> {
    let timed = raw.after.is_some() || raw.before.is_some() || raw.days.is_some();
    match raw.entity {
        Some(_) if timed => Err("a condition is either about an entity or about time".into()),
        Some(id) => {
            if raw.state.is_none() && raw.above.is_none() && raw.below.is_none() {
                return Err("an entity condition needs state, above or below".into());
            }
            Ok(Condition::State {
                entity: entity(&id)?,
                test: test(raw.state, raw.above, raw.below)?,
            })
        }
        None if !timed || raw.state.is_some() || raw.above.is_some() || raw.below.is_some() => {
            Err("a condition needs an entity, or after/before/days".into())
        }
        None => Ok(Condition::Time {
            after: raw.after.as_deref().map(|t| time("after", t)).transpose()?,
            before: raw
                .before
                .as_deref()
                .map(|t| time("before", t))
                .transpose()?,
            days: raw.days.as_deref().map_or(Ok(Days::ALL), Days::parse)?,
        }),
    }
}

fn step(raw: RawStep, has_entity: bool) -> Result<Step, String> {
    let delay = raw
        .delay
        .as_deref()
        .map_or(Ok(Duration::ZERO), |delay| duration("delay", delay))?;
    let action = match (raw.notify, raw.entity, raw.action) {
        (Some(message), None, None) => {
            if raw.position.is_some()
                || raw.preset.is_some()
                || raw.volume.is_some()
                || raw.input.is_some()
                || raw.brightness.is_some()
                || raw.temperature.is_some()
            {
                return Err("a notify action has notify, title and delay, but no position, volume and so on".into());
            }
            let title = raw.title.unwrap_or_else(|| DEFAULT_TITLE.to_owned());
            if message.trim().is_empty() || title.trim().is_empty() {
                return Err("notify and title must not be empty".into());
            }
            check_placeholders(&message, has_entity)?;
            check_placeholders(&title, has_entity)?;
            StepAction::Notify { title, message }
        }
        (None, Some(target), Some(kind)) => {
            if raw.title.is_some() {
                return Err("title belongs to a notify action".into());
            }
            // Whoever can pose as a sensor could otherwise open the door.
            if kind == ActionKind::Unlock {
                return Err("a rule cannot unlock a door; that takes a person".into());
            }
            StepAction::Command(Command {
                entity: entity(&target)?,
                action: Action::from_parts(
                    kind,
                    ActionParts {
                        position: raw.position,
                        preset: raw.preset,
                        volume: raw.volume,
                        input: raw.input,
                        brightness: raw.brightness,
                        temperature: raw.temperature,
                    },
                )
                .map_err(|err| err.to_string())?,
            })
        }
        _ => {
            return Err(
                "an action is either { entity = \"...\", do = \"...\" } or { notify = \"...\" }"
                    .into(),
            );
        }
    };
    Ok(Step { delay, action })
}

/// Parses the `[[automation]]` tables of the config file.
pub fn parse_rules(tables: &[toml::Table]) -> Result<Vec<Rule>, RuleError> {
    let mut rules: Vec<Rule> = Vec::with_capacity(tables.len());
    for (index, table) in tables.iter().enumerate() {
        let fallback = || {
            let name = table.get("name").and_then(|name| name.as_str());
            name.map_or(format!("#{}", index + 1), str::to_owned)
        };
        let fail = |name: &str, problem: String| RuleError {
            name: name.to_owned(),
            problem,
        };
        let raw: RawRule = table
            .clone()
            .try_into()
            .map_err(|err: toml::de::Error| fail(&fallback(), err.message().to_owned()))?;
        let name = raw.name.trim().to_owned();
        if name.is_empty() {
            return Err(fail(&fallback(), "name must not be empty".into()));
        }
        if rules.iter().any(|rule| rule.name == name) {
            return Err(fail(&name, "the name is used twice".into()));
        }
        if raw.action.is_empty() {
            return Err(fail(&name, "needs at least one action".into()));
        }
        let rule = (|| {
            let trigger = trigger(raw.trigger)?;
            let has_entity = matches!(trigger, Trigger::State { .. });
            Ok(Rule {
                trigger,
                conditions: raw
                    .condition
                    .into_iter()
                    .map(condition)
                    .collect::<Result<_, String>>()?,
                steps: raw
                    .action
                    .into_iter()
                    .map(|raw| step(raw, has_entity))
                    .collect::<Result<_, String>>()?,
                enabled: raw.enabled,
                name: name.clone(),
            })
        })()
        .map_err(|problem: String| fail(&name, problem))?;
        rules.push(rule);
    }
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(text: &str) -> Vec<toml::Table> {
        #[derive(Deserialize)]
        struct File {
            automation: Vec<toml::Table>,
        }
        toml::from_str::<File>(text).unwrap().automation
    }

    fn parse(text: &str) -> Result<Vec<Rule>, RuleError> {
        parse_rules(&tables(text))
    }

    fn problem(text: &str) -> String {
        parse_rules(&tables(text)).unwrap_err().to_string()
    }

    const FAN: &str = r#"
        [[automation]]
        name = "Bathroom fan on"
        trigger = { entity = "z2m.0x01.humidity", above = 70, for = "5m" }
        action = [{ entity = "shelly.plug.switch_0", do = "turn_on" }]
    "#;

    #[test]
    fn parses_a_state_rule() {
        let rules = parse_rules(&tables(FAN)).unwrap();
        assert_eq!(rules.len(), 1);
        let rule = &rules[0];
        assert!(rule.enabled && rule.conditions.is_empty());
        assert_eq!(
            rule.trigger,
            Trigger::State {
                entity: EntityId::parse("z2m.0x01.humidity").unwrap(),
                from: None,
                test: Test {
                    equals: None,
                    above: Some(70.0),
                    below: None
                },
                hold: Duration::from_secs(300),
                hysteresis: 0.0,
            }
        );
        assert_eq!(rule.steps[0].command().unwrap().action, Action::TurnOn);
        assert_eq!(rule.steps[0].delay, Duration::ZERO);
    }

    #[test]
    fn parses_a_time_rule_with_conditions_and_steps() {
        let rules = parse_rules(&tables(
            r#"
            [[automation]]
            name = "Blinds down"
            enabled = false
            trigger = { at = "21:30", days = ["mon", "Friday"] }
            condition = [
                { entity = "shelly.blind.cover_0", state = "open" },
                { after = "20:00", before = "06:00" },
                { entity = "shelly.plug.switch_0", state = true },
            ]
            action = [
                { entity = "shelly.blind.cover_0", do = "set_position", position = 20 },
                { entity = "shelly.plug.switch_0", do = "turn_off", delay = "30s" },
                { entity = "radio.kitchen.power", do = "play", preset = 1, volume = 100 },
            ]
            "#,
        ))
        .unwrap();
        let rule = &rules[0];
        assert!(!rule.enabled);
        let Trigger::Time { at, days } = rule.trigger else {
            panic!("not a time trigger");
        };
        assert_eq!(
            at,
            TimeOfDay {
                hour: 21,
                minute: 30
            }
        );
        assert!(days.contains(Weekday::Monday) && days.contains(Weekday::Friday));
        assert!(!days.contains(Weekday::Sunday));
        assert_eq!(rule.conditions.len(), 3);
        let Condition::State { test, .. } = &rule.conditions[2] else {
            panic!("not a state condition");
        };
        assert_eq!(test.equals.as_deref(), Some("on"));
        assert_eq!(
            rule.steps[0].command().unwrap().action,
            Action::SetPosition { position: 20 }
        );
        assert_eq!(rule.steps[1].delay, Duration::from_secs(30));
        assert_eq!(
            rule.steps[2].command().unwrap().action,
            Action::Play {
                preset: Some(1),
                volume: Some(100)
            }
        );
    }

    #[test]
    fn mistakes_are_named() {
        let with = |trigger: &str, action: &str| {
            problem(&format!(
                "[[automation]]\nname = \"x\"\ntrigger = {trigger}\naction = [{action}]"
            ))
        };
        let ok_action = r#"{ entity = "a.b.c", do = "turn_on" }"#;
        let ok_trigger = r#"{ at = "07:00" }"#;
        for (trigger, action, expected) in [
            (r#"{ at = "25:00" }"#, ok_action, "not a time"),
            (r#"{ at = "7:5" }"#, ok_action, "not a time"),
            (
                r#"{ at = "07:00", days = ["someday"] }"#,
                ok_action,
                "unknown day",
            ),
            (
                r#"{ at = "07:00", above = 3 }"#,
                ok_action,
                "only at and days",
            ),
            (
                r#"{ entity = "a.b.c" }"#,
                ok_action,
                "needs to, above or below",
            ),
            (
                r#"{ entity = "nope", to = "on" }"#,
                ok_action,
                "invalid entity id",
            ),
            (
                r#"{ entity = "a.b.c", above = 5, below = 3 }"#,
                ok_action,
                "never both hold",
            ),
            (
                r#"{ entity = "a.b.c", to = "on", for = "soon" }"#,
                ok_action,
                "not a duration",
            ),
            (
                r#"{ entity = "a.b.c", to = "on", at = "07:00" }"#,
                ok_action,
                "use one",
            ),
            (r#"{ }"#, ok_action, "either entity"),
            (
                r#"{ entity = "a.b.c", to = "on", hysteresis = 2 }"#,
                ok_action,
                "needs above",
            ),
            (
                r#"{ entity = "a.b.c", above = 1, hysteresis = -2 }"#,
                ok_action,
                "positive",
            ),
            (r#"{ at = "07:00", when = 1 }"#, ok_action, "unknown field"),
            (
                ok_trigger,
                r#"{ entity = "a.b.c", do = "explode" }"#,
                "unknown variant",
            ),
            (
                ok_trigger,
                r#"{ entity = "a.b.c", do = "unlock" }"#,
                "cannot unlock",
            ),
            (
                ok_trigger,
                r#"{ entity = "a.b.c", do = "set_temperature", temperature = 90 }"#,
                "out of range",
            ),
            (
                ok_trigger,
                r#"{ entity = "a.b.c", do = "set_position" }"#,
                "needs a position",
            ),
            (
                ok_trigger,
                r#"{ entity = "a.b.c", do = "set_position", position = 101 }"#,
                "out of range",
            ),
            (
                ok_trigger,
                r#"{ entity = "a.b.c", do = "turn_on", position = 3 }"#,
                "no position",
            ),
            (
                ok_trigger,
                r#"{ entity = "a.b.c", do = "turn_on", volume = 50 }"#,
                "no preset or volume",
            ),
            (
                ok_trigger,
                r#"{ entity = "a.b.c", do = "play", volume = 150 }"#,
                "out of range",
            ),
            (
                ok_trigger,
                r#"{ entity = "a.b.c", do = "turn_on", delay = "2d" }"#,
                "not a duration",
            ),
            (ok_trigger, "", "at least one action"),
        ] {
            let message = with(trigger, action);
            assert!(
                message.contains(expected),
                "{trigger} / {action}: {message}"
            );
            assert!(message.contains("automation \"x\""), "{message}");
        }
        let twice = format!("{FAN}{FAN}");
        assert!(problem(&twice).contains("used twice"));
        assert!(
            problem("[[automation]]\ntrigger = { at = \"07:00\" }\naction = []")
                .contains("automation \"#1\"")
        );
        let condition = |condition: &str| {
            problem(&format!(
                "[[automation]]\nname = \"x\"\ntrigger = {ok_trigger}\ncondition = [{condition}]\naction = [{ok_action}]"
            ))
        };
        assert!(condition(r#"{ entity = "a.b.c" }"#).contains("needs state"));
        assert!(
            condition(r#"{ entity = "a.b.c", state = "on", after = "07:00" }"#)
                .contains("either about")
        );
        assert!(condition("{ }").contains("needs an entity"));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(parse_duration("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
        for bad in ["", "5", "m", "5 minutes", "-5m", "1.5h", "25h"] {
            assert_eq!(parse_duration(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn tests_on_states() {
        let test = |equals: Option<&str>, above, below| Test {
            equals: equals.map(str::to_owned),
            above,
            below,
        };
        let number = |value| EntityState::Sensor {
            value: SensorValue::Number(value),
        };
        assert!(test(None, Some(70.0), None).holds(&number(70.5)));
        assert!(!test(None, Some(70.0), None).holds(&number(70.0)));
        assert!(test(None, Some(10.0), Some(20.0)).holds(&number(15.0)));
        assert!(!test(None, Some(10.0), Some(20.0)).holds(&number(20.0)));
        assert!(test(Some("on"), None, None).holds(&EntityState::Switch { on: true }));
        assert!(!test(Some("on"), None, None).holds(&EntityState::BinarySensor { on: false }));
        // With a margin the limits move outwards.
        assert!(test(None, Some(70.0), None).holds_within(&number(66.0), 5.0));
        assert!(!test(None, Some(70.0), None).holds_within(&number(65.0), 5.0));
        assert!(test(None, None, Some(60.0)).holds_within(&number(63.0), 5.0));
        // A threshold on something without a number never holds.
        assert!(!test(None, Some(1.0), None).holds(&EntityState::Switch { on: true }));
        let cover = EntityState::Cover {
            motion: CoverMotion::Stopped,
            position: Some(40),
        };
        assert!(test(Some("stopped"), None, Some(50.0)).holds(&cover));
        assert!(!test(Some("open"), None, None).holds(&cover));
        let text = EntityState::Sensor {
            value: SensorValue::Text("Single".into()),
        };
        assert!(test(Some("single"), None, None).holds(&text));
    }

    #[test]
    fn actions_fit_kinds() {
        assert!(fits(EntityKind::Switch, ActionKind::Toggle));
        assert!(fits(EntityKind::Cover, ActionKind::SetPosition));
        assert!(!fits(EntityKind::Cover, ActionKind::TurnOn));
        assert!(!fits(EntityKind::Switch, ActionKind::Open));
        assert!(!fits(EntityKind::Sensor, ActionKind::TurnOn));
        assert!(fits(EntityKind::Switch, ActionKind::Play));
        assert!(!fits(EntityKind::Cover, ActionKind::Play));
        assert!(fits(EntityKind::Sensor, ActionKind::SetVolume));
        assert!(!fits(EntityKind::Switch, ActionKind::SetSource));
        assert!(fits(EntityKind::Light, ActionKind::SetBrightness));
        assert!(fits(EntityKind::Sensor, ActionKind::SetTemperature));
        assert!(fits(EntityKind::Lock, ActionKind::Lock));
        assert!(!fits(EntityKind::Lock, ActionKind::Unlock));
        assert_eq!(
            word(&EntityState::Lock { locked: false }).as_deref(),
            Some("unlocked")
        );
    }

    #[test]
    fn parses_notify_actions() {
        let rules = parse(
            r#"
            [[automation]]
            name = "warn"
            trigger = { entity = "z2m.a.humidity", above = 75 }
            action = [
              { notify = "{name} is at {value} %" },
              { notify = "still high", title = "Bath", delay = "10m" },
              { entity = "shelly.fan.switch_0", do = "turn_on" },
            ]
            "#,
        )
        .unwrap();
        let steps = &rules[0].steps;
        assert_eq!(
            steps[0].action,
            StepAction::Notify {
                title: "casita".into(),
                message: "{name} is at {value} %".into()
            }
        );
        assert_eq!(steps[1].delay, Duration::from_secs(600));
        assert!(matches!(&steps[1].action, StepAction::Notify { title, .. } if title == "Bath"));
        assert!(steps[2].command().is_some());
    }

    #[test]
    fn notify_mistakes_are_rejected() {
        let rule = |trigger: &str, action: &str| {
            parse(&format!(
                "[[automation]]\nname = \"n\"\ntrigger = {trigger}\naction = [{action}]"
            ))
            .expect_err("should be rejected")
            .to_string()
        };
        let state = r#"{ entity = "z2m.a.humidity", above = 75 }"#;
        assert!(rule(state, r#"{ notify = "" }"#).contains("empty"));
        assert!(rule(state, r#"{ notify = "{temp} high" }"#).contains("unknown placeholder"));
        assert!(rule(state, r#"{ notify = "{value high" }"#).contains("unclosed"));
        assert!(rule(state, r#"{ notify = "x", entity = "a.b.c" }"#).contains("either"));
        assert!(rule(state, r#"{ notify = "x", position = 3 }"#).contains("position"));
        assert!(rule(state, r#"{ entity = "a.b.c" }"#).contains("either"));
        assert!(
            rule(
                state,
                r#"{ entity = "a.b.c", do = "turn_on", title = "x" }"#
            )
            .contains("title")
        );
        assert!(rule(r#"{ at = "07:00" }"#, r#"{ notify = "{value}" }"#).contains("time trigger"));
        parse(
            "[[automation]]\nname = \"n\"\ntrigger = { at = \"07:00\" }\naction = [{ notify = \"Good morning\" }]",
        )
        .unwrap();
    }

    #[test]
    fn notification_texts_are_filled_in() {
        let humidity = EntityState::Sensor {
            value: SensorValue::Number(61.46),
        };
        assert_eq!(
            render("{name}: {value} %", Some("Bath"), Some(&humidity)),
            "Bath: 61.5 %"
        );
        let whole = EntityState::Sensor {
            value: SensorValue::Number(70.0),
        };
        assert_eq!(display(&whole), "70");
        assert_eq!(display(&EntityState::Switch { on: true }), "on");
        assert_eq!(render("{name} {value}", None, None), "? ?");
        assert_eq!(render("plain", None, None), "plain");
    }
}
