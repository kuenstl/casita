//! Evaluates the rules: watches the state store and the clock, and sends
//! the resulting commands through the command router.
//!
//! While the hub is read-only nothing is sent: the engine does everything
//! else and records what it would have done ("dry run").

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use hub_core::automation::{AutomationBoard, AutomationStatus};
use hub_core::command::CommandRouter;
use hub_core::entity::{Entity, EntityId, Timestamp};
use hub_core::notify::Notifier;
use hub_core::shutdown::Shutdown;
use hub_core::store::{Event, StateStore};
use jiff::ZonedDateTime;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use crate::clock::{Clock, next_occurrence, time_of_day, weekday};
use crate::rule::{Condition, Rule, RuleError, Step, StepAction, Trigger, fits, render, word};

/// A rule firing more often than this per [`GUARD_WINDOW`] is switched off:
/// it is almost certainly feeding on its own effects.
const GUARD_LIMIT: usize = 20;
const GUARD_WINDOW: Duration = Duration::from_secs(60);
/// The wall clock is looked at at least this often, so a clock change
/// (NTP step, suspend) is noticed.
const CLOCK_CHECK: Duration = Duration::from_secs(30);
/// A time trigger found this late (the hub was suspended, the clock
/// jumped) is skipped rather than run at a surprising moment.
const LATE_LIMIT_SECS: i64 = 300;

/// What the engine remembers about a state trigger.
#[derive(Debug, Default)]
struct Watch {
    /// Whether the test held when the entity last reported; `None` until
    /// it reported at all.
    holds: Option<bool>,
    /// The state word last seen, for `from`.
    last_word: Option<String>,
    /// When a `for` period ends.
    pending: Option<Instant>,
    /// The current "holds" period already fired, or must not fire.
    done: bool,
}

struct Active {
    rule: Arc<Rule>,
    watch: Watch,
    /// Next time-of-day occurrence, for time triggers.
    next: Option<ZonedDateTime>,
    recent: VecDeque<Instant>,
    enabled: bool,
}

pub struct Engine {
    rules: Vec<Active>,
    store: StateStore,
    router: CommandRouter,
    clock: Arc<dyn Clock>,
    board: AutomationBoard,
    notifier: Notifier,
    running: JoinSet<()>,
}

impl Engine {
    /// Checks the rules against what the store already knows. An action
    /// that can never fit its entity is an error; an entity nobody has
    /// seen yet only a warning, since devices may show up later.
    pub fn new(
        rules: Vec<Rule>,
        store: StateStore,
        router: CommandRouter,
        clock: Arc<dyn Clock>,
        board: AutomationBoard,
        notifier: Notifier,
    ) -> Result<Self, RuleError> {
        for rule in &rules {
            let mut mentioned: Vec<&EntityId> = Vec::new();
            if let Trigger::State { entity, .. } = &rule.trigger {
                mentioned.push(entity);
            }
            for condition in &rule.conditions {
                if let Condition::State { entity, .. } = condition {
                    mentioned.push(entity);
                }
            }
            for command in rule.steps.iter().filter_map(Step::command) {
                let target = &command.entity;
                mentioned.push(target);
                let action = command.action.kind();
                if let Some(entity) = store.get(target)
                    && !fits(entity.info.kind, action)
                {
                    return Err(RuleError {
                        name: rule.name.clone(),
                        problem: format!(
                            "{target} is a {:?} and cannot {}",
                            entity.info.kind,
                            action.as_str()
                        ),
                    });
                }
            }
            for entity in mentioned {
                if store.get(entity).is_none() {
                    warn!(automation = %rule.name, %entity, "automation refers to an entity not seen yet");
                }
            }
        }
        board.set(
            rules
                .iter()
                .map(|rule| AutomationStatus {
                    name: rule.name.clone(),
                    enabled: rule.enabled,
                    disabled_reason: (!rule.enabled).then(|| "disabled in the config".to_owned()),
                    last_fired: None,
                    fired: 0,
                })
                .collect(),
        );
        Ok(Self {
            rules: rules
                .into_iter()
                .map(|rule| Active {
                    enabled: rule.enabled,
                    rule: Arc::new(rule),
                    watch: Watch::default(),
                    next: None,
                    recent: VecDeque::new(),
                })
                .collect(),
            store,
            router,
            clock,
            board,
            notifier,
            running: JoinSet::new(),
        })
    }

    /// Runs until shutdown. Action sequences still waiting on a delay are
    /// dropped then.
    pub async fn run(mut self, shutdown: Shutdown) {
        let (snapshot, mut events) = self.store.snapshot_and_subscribe();
        for entity in &snapshot {
            self.observe(entity);
        }
        let now = self.clock.now();
        for index in 0..self.rules.len() {
            self.schedule(index, &now);
        }
        info!(
            rules = self.rules.len(),
            dry_run = self.router.is_read_only(),
            "automations started"
        );

        loop {
            let wake = self.next_wake();
            tokio::select! {
                biased;
                _ = shutdown.requested() => break,
                event = events.recv() => match event {
                    Ok(Event::Changed { entity, .. }) => self.observe(&entity),
                    Ok(Event::Removed { id }) => self.gone(&id),
                    Err(RecvError::Lagged(missed)) => {
                        debug!(missed, "automations fell behind, reading the store again");
                        let (snapshot, fresh) = self.store.snapshot_and_subscribe();
                        events = fresh;
                        for entity in &snapshot {
                            self.observe(entity);
                        }
                    }
                    Err(RecvError::Closed) => break,
                },
                Some(_) = self.running.join_next(), if !self.running.is_empty() => {}
                _ = tokio::time::sleep_until(wake) => {}
            }
            self.tick();
        }
        self.running.shutdown().await;
    }

    fn next_wake(&self) -> Instant {
        let now = Instant::now();
        let mut wake = now + CLOCK_CHECK;
        let wall = self.clock.now();
        for active in self.rules.iter().filter(|active| active.enabled) {
            if let Some(pending) = active.watch.pending {
                wake = wake.min(pending);
            }
            if let Some(next) = &active.next {
                let millis = next.timestamp().as_millisecond() - wall.timestamp().as_millisecond();
                wake = wake.min(now + Duration::from_millis(millis.max(0) as u64));
            }
        }
        wake
    }

    /// Fires whatever has become due: `for` periods and times of day.
    fn tick(&mut self) {
        let now = Instant::now();
        let wall = self.clock.now();
        for index in 0..self.rules.len() {
            let active = &mut self.rules[index];
            if active.watch.pending.is_some_and(|pending| pending <= now) {
                active.watch.pending = None;
                active.watch.done = true;
                self.fire(index);
            }
            let active = &mut self.rules[index];
            if let Some(next) = active.next.clone()
                && next <= wall
            {
                let late =
                    (wall.timestamp().as_millisecond() - next.timestamp().as_millisecond()) / 1000;
                self.schedule(index, &wall);
                if late <= LATE_LIMIT_SECS {
                    self.fire(index);
                } else {
                    let name = &self.rules[index].rule.name;
                    warn!(automation = %name, late_secs = late, "time trigger missed, skipping");
                }
            }
        }
    }

    fn schedule(&mut self, index: usize, now: &ZonedDateTime) {
        let active = &mut self.rules[index];
        if let Trigger::Time { at, days } = active.rule.trigger {
            active.next = next_occurrence(now, at, days);
        }
    }

    /// Feeds one entity's current state to the state triggers watching it.
    fn observe(&mut self, entity: &Entity) {
        for index in 0..self.rules.len() {
            let active = &mut self.rules[index];
            let Trigger::State {
                entity: watched,
                from,
                test,
                hold,
                hysteresis,
            } = &active.rule.trigger
            else {
                continue;
            };
            if *watched != entity.info.id {
                continue;
            }
            let watch = &mut active.watch;
            let state = entity.state.as_ref().filter(|_| entity.available);
            let Some(state) = state else {
                // Unknown for now: whatever was being waited for is off.
                watch.pending = None;
                continue;
            };
            // Once it holds, it keeps holding until the value has moved
            // back past the limit by the hysteresis.
            let holds = if watch.holds == Some(true) {
                test.holds_within(state, *hysteresis)
            } else {
                test.holds(state)
            };
            let previous_word = std::mem::replace(&mut watch.last_word, word(state));
            let before = watch.holds.replace(holds);
            if !holds {
                watch.pending = None;
                watch.done = false;
                continue;
            }
            let start = |watch: &mut Watch| {
                if hold.is_zero() {
                    watch.done = true;
                    true
                } else {
                    watch.pending = Some(Instant::now() + *hold);
                    false
                }
            };
            let fire_now = match before {
                // First report since the hub started. A level that is
                // already past its threshold is acted on (the fan should
                // run if it is humid now); a plain state such as "on" is
                // an event the hub did not witness, so it is not.
                None if test.is_threshold() && from.is_none() => start(watch),
                None => {
                    watch.done = true;
                    false
                }
                Some(false) => {
                    let from_matches = from
                        .as_ref()
                        .is_none_or(|from| previous_word.as_ref() == Some(from));
                    if from_matches {
                        start(watch)
                    } else {
                        watch.done = true;
                        false
                    }
                }
                // Still true. If the wait was interrupted by the entity
                // being unavailable, it starts over.
                Some(true) => {
                    if !watch.done && watch.pending.is_none() {
                        watch.pending = Some(Instant::now() + *hold);
                    }
                    false
                }
            };
            if fire_now {
                self.fire(index);
            }
        }
    }

    fn gone(&mut self, id: &EntityId) {
        for active in &mut self.rules {
            if matches!(&active.rule.trigger, Trigger::State { entity, .. } if entity == id) {
                active.watch.pending = None;
            }
        }
    }

    fn conditions_hold(&self, rule: &Rule) -> bool {
        let wall = self.clock.now();
        rule.conditions.iter().all(|condition| match condition {
            Condition::State { entity, test } => self.store.get(entity).is_some_and(|entity| {
                entity.available && entity.state.as_ref().is_some_and(|state| test.holds(state))
            }),
            Condition::Time {
                after,
                before,
                days,
            } => {
                let now = time_of_day(&wall);
                let in_window = match (after, before) {
                    (Some(after), Some(before)) if after <= before => {
                        *after <= now && now < *before
                    }
                    // Wraps around midnight, e.g. 22:00 to 06:00.
                    (Some(after), Some(before)) => *after <= now || now < *before,
                    (Some(after), None) => *after <= now,
                    (None, Some(before)) => now < *before,
                    (None, None) => true,
                };
                in_window && days.contains(weekday(&wall))
            }
        })
    }

    fn fire(&mut self, index: usize) {
        let active = &mut self.rules[index];
        if !active.enabled {
            return;
        }
        let rule = Arc::clone(&active.rule);
        if !self.conditions_hold(&rule) {
            debug!(automation = %rule.name, "triggered, but conditions do not hold");
            return;
        }
        let active = &mut self.rules[index];
        let now = Instant::now();
        active.recent.push_back(now);
        while active
            .recent
            .front()
            .is_some_and(|at| now.duration_since(*at) > GUARD_WINDOW)
        {
            active.recent.pop_front();
        }
        if active.recent.len() > GUARD_LIMIT {
            active.enabled = false;
            active.watch.pending = None;
            let reason = format!(
                "fired more than {GUARD_LIMIT} times in {} s; disabled until restart",
                GUARD_WINDOW.as_secs()
            );
            error!(automation = %rule.name, "automation {reason}");
            self.board.update(index, |status| {
                status.enabled = false;
                status.disabled_reason = Some(reason);
            });
            return;
        }
        self.board.update(index, |status| {
            status.last_fired = Some(Timestamp::now());
            status.fired += 1;
        });
        let dry_run = self.router.is_read_only();
        info!(automation = %rule.name, dry_run, "automation fired");
        self.running.spawn(run_steps(
            rule,
            self.router.clone(),
            self.store.clone(),
            self.notifier.clone(),
        ));
    }
}

/// Carries out a rule's actions in order. A failed one is logged and the
/// rest still run.
async fn run_steps(rule: Arc<Rule>, router: CommandRouter, store: StateStore, notifier: Notifier) {
    let source = format!("automation:{}", rule.name);
    for Step { delay, action } in &rule.steps {
        if !delay.is_zero() {
            tokio::time::sleep(*delay).await;
        }
        let command = match action {
            StepAction::Command(command) => command,
            StepAction::Notify { title, message } => {
                // Sent while read-only too: it touches no device.
                let entity = match &rule.trigger {
                    Trigger::State { entity, .. } => store.get(entity),
                    Trigger::Time { .. } => None,
                };
                let name = entity.as_ref().map(|e| e.info.name.as_str());
                let state = entity.as_ref().and_then(|e| e.state.as_ref());
                notifier.send(
                    &source,
                    &render(title, name, state),
                    &render(message, name, state),
                );
                continue;
            }
        };
        let (entity, action) = (&command.entity, command.action);
        if router.is_read_only() {
            match router.dry_run(&source, command.clone()) {
                Ok(()) => {
                    info!(automation = %rule.name, %entity, %action, "dry run: would send")
                }
                Err(err) => {
                    warn!(automation = %rule.name, %entity, %action, "dry run: would fail: {err}")
                }
            }
        } else if let Err(err) = router.send(&source, command.clone()).await {
            warn!(automation = %rule.name, %entity, %action, "action failed: {err}");
        }
    }
}
