//! The engine against a real state store and command router, with a fake
//! adapter and a clock tied to tokio's paused time.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_automation::{Clock, Engine, parse_rules};
use hub_core::automation::AutomationBoard;
use hub_core::command::{Action, ActionKind, Command, CommandGate, CommandRouter};
use hub_core::entity::{
    CoverMotion, DeviceInfo, EntityId, EntityInfo, EntityKind, EntityState, SensorValue, Timestamp,
};
use hub_core::notify::Notifier;
use hub_core::shutdown::{self, ShutdownTrigger};
use hub_core::store::StateStore;
use jiff::ZonedDateTime;
use serde::Deserialize;
use tokio::task::JoinHandle;
use tokio::time::Instant;

const HUMIDITY: &str = "z2m.0x01.humidity";
const PLUG: &str = "fake.plug.switch_0";
const BLIND: &str = "fake.blind.cover_0";
/// A Saturday evening.
const START: &str = "2026-12-19T21:00:00+01:00[Europe/Vienna]";

/// Wall clock that follows tokio's (paused, auto-advancing) time.
struct TestClock {
    base: ZonedDateTime,
    started: Instant,
    jump_ms: AtomicI64,
}

impl Clock for TestClock {
    fn now(&self) -> ZonedDateTime {
        let millis = self.base.timestamp().as_millisecond()
            + self.started.elapsed().as_millis() as i64
            + self.jump_ms.load(Ordering::SeqCst);
        jiff::Timestamp::from_millisecond(millis)
            .unwrap()
            .to_zoned_datetime(self.base.time_zone().clone())
    }
}

fn id(text: &str) -> EntityId {
    EntityId::parse(text).unwrap()
}

fn info(text: &str, kind: EntityKind, commands: &[ActionKind]) -> EntityInfo {
    EntityInfo {
        id: id(text),
        kind,
        name: text.to_owned(),
        device: DeviceInfo {
            name: "Device".into(),
            manufacturer: None,
            model: None,
        },
        class: None,
        unit: None,
        commands: commands.to_vec(),
    }
}

struct House {
    store: StateStore,
    router: CommandRouter,
    board: AutomationBoard,
    notifier: Notifier,
    clock: Arc<TestClock>,
    /// Commands the fake adapter received.
    sent: Arc<Mutex<Vec<Command>>>,
    trigger: ShutdownTrigger,
    engine: Option<JoinHandle<()>>,
}

impl House {
    /// Humidity at 60 %, plug off, blind open; all available.
    fn new(read_only: bool) -> Self {
        let store = StateStore::default();
        store.upsert(info(HUMIDITY, EntityKind::Sensor, &[]));
        store.upsert(info(PLUG, EntityKind::Switch, &ActionKind::SWITCH));
        let cover = [
            ActionKind::Open,
            ActionKind::Close,
            ActionKind::Stop,
            ActionKind::SetPosition,
        ];
        store.upsert(info(BLIND, EntityKind::Cover, &cover));
        let router = CommandRouter::new(store.clone(), CommandGate::new(read_only));
        let sent = Arc::new(Mutex::new(Vec::new()));

        // The adapter does what a device would: obey and report back.
        let mut requests = router.register("fake");
        let (adapter_store, adapter_sent) = (store.clone(), Arc::clone(&sent));
        tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                let command = request.command.clone();
                adapter_sent.lock().unwrap().push(command.clone());
                let state = match command.action {
                    Action::TurnOn => EntityState::Switch { on: true },
                    Action::TurnOff => EntityState::Switch { on: false },
                    Action::Close => EntityState::Cover {
                        motion: CoverMotion::Closed,
                        position: Some(0),
                    },
                    _ => EntityState::Cover {
                        motion: CoverMotion::Open,
                        position: Some(100),
                    },
                };
                let _ = adapter_store.set_state(&command.entity, state, Timestamp::now());
                let _ = request.reply.send(Ok(()));
            }
        });

        let (trigger, _) = shutdown::channel();
        let house = Self {
            store,
            router,
            board: AutomationBoard::default(),
            notifier: Notifier::default(),
            clock: Arc::new(TestClock {
                base: START.parse().unwrap(),
                started: Instant::now(),
                jump_ms: AtomicI64::new(0),
            }),
            sent,
            trigger,
            engine: None,
        };
        house.humidity(60.0);
        house.plug(false);
        house.set(
            BLIND,
            EntityState::Cover {
                motion: CoverMotion::Open,
                position: Some(100),
            },
        );
        house
    }

    fn set(&self, entity: &str, state: EntityState) {
        self.store
            .set_state(&id(entity), state, Timestamp::now())
            .unwrap();
    }

    fn humidity(&self, value: f64) {
        let value = SensorValue::Number(value);
        self.set(HUMIDITY, EntityState::Sensor { value });
    }

    fn plug(&self, on: bool) {
        self.set(PLUG, EntityState::Switch { on });
    }

    fn engine(&self, rules: &str) -> Result<Engine, hub_automation::RuleError> {
        #[derive(Deserialize)]
        struct File {
            automation: Vec<toml::Table>,
        }
        let tables = toml::from_str::<File>(rules).unwrap().automation;
        Engine::new(
            parse_rules(&tables)?,
            self.store.clone(),
            self.router.clone(),
            self.clock.clone(),
            self.board.clone(),
            self.notifier.clone(),
        )
    }

    async fn start(&mut self, rules: &str) {
        let engine = self.engine(rules).unwrap();
        let (trigger, shutdown) = shutdown::channel();
        self.trigger = trigger;
        self.engine = Some(tokio::spawn(engine.run(shutdown)));
        pass(Duration::from_millis(1)).await;
    }

    fn sent(&self) -> Vec<(String, Action)> {
        let sent = self.sent.lock().unwrap();
        sent.iter()
            .map(|command| (command.entity.to_string(), command.action))
            .collect()
    }

    fn fired(&self, index: usize) -> u64 {
        self.board.list()[index].fired
    }

    async fn stop(mut self) {
        self.trigger.trigger();
        if let Some(engine) = self.engine.take() {
            engine.await.unwrap();
        }
    }
}

/// Lets `duration` of (virtual) time go by.
async fn pass(duration: Duration) {
    tokio::time::sleep(duration).await;
}

const MINUTE: Duration = Duration::from_secs(60);

const FAN: &str = r#"
    [[automation]]
    name = "Fan on"
    trigger = { entity = "z2m.0x01.humidity", above = 70, for = "5m" }
    action = [{ entity = "fake.plug.switch_0", do = "turn_on" }]
"#;

#[tokio::test(start_paused = true)]
async fn threshold_must_hold_for_the_whole_period() {
    let mut house = House::new(false);
    house.start(FAN).await;

    house.humidity(75.0);
    pass(4 * MINUTE).await;
    assert!(house.sent().is_empty());
    // Drops below in time: the wait is cancelled.
    house.humidity(65.0);
    pass(10 * MINUTE).await;
    assert!(house.sent().is_empty());

    house.humidity(75.0);
    pass(4 * MINUTE).await;
    house.humidity(78.0); // still above: the wait continues, not restarts
    pass(2 * MINUTE).await;
    assert_eq!(house.sent(), [(PLUG.to_owned(), Action::TurnOn)]);

    // Staying above does not fire again; a new rise does.
    house.humidity(80.0);
    pass(30 * MINUTE).await;
    assert_eq!(house.sent().len(), 1);
    house.humidity(60.0);
    house.humidity(90.0);
    pass(6 * MINUTE).await;
    assert_eq!(house.sent().len(), 2);
    assert_eq!(house.fired(0), 2);
    assert!(house.board.list()[0].last_fired.is_some());
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_threshold_already_passed_at_startup_counts() {
    let mut house = House::new(false);
    house.humidity(80.0);
    house.start(FAN).await;
    // It still has to hold for the five minutes, counted from the start.
    pass(4 * MINUTE).await;
    assert!(house.sent().is_empty());
    pass(2 * MINUTE).await;
    assert_eq!(house.sent(), [(PLUG.to_owned(), Action::TurnOn)]);
    house.humidity(81.0);
    pass(20 * MINUTE).await;
    assert_eq!(house.sent().len(), 1, "once per rise");
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_plain_state_already_there_at_startup_is_not_an_event() {
    let mut house = House::new(false);
    house.plug(true);
    house
        .start(
            r#"
            [[automation]]
            name = "Blind follows plug"
            trigger = { entity = "fake.plug.switch_0", to = "on" }
            action = [{ entity = "fake.blind.cover_0", do = "close" }]
            "#,
        )
        .await;
    pass(20 * MINUTE).await;
    assert!(house.sent().is_empty());
    house.plug(false);
    house.plug(true);
    pass(MINUTE).await;
    assert_eq!(house.sent().len(), 1);
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn hysteresis_keeps_a_wobbling_value_from_firing_again() {
    let mut house = House::new(false);
    house
        .start(
            r#"
            [[automation]]
            name = "Fan on"
            trigger = { entity = "z2m.0x01.humidity", above = 70, hysteresis = 5 }
            action = [{ entity = "fake.plug.switch_0", do = "turn_on" }]

            [[automation]]
            name = "No hysteresis"
            trigger = { entity = "z2m.0x01.humidity", above = 70 }
            action = [{ entity = "fake.blind.cover_0", do = "close" }]
            "#,
        )
        .await;
    for value in [71.0, 69.0, 71.0, 66.0, 72.0] {
        house.humidity(value);
        pass(MINUTE).await;
    }
    assert_eq!(house.fired(0), 1, "68..70 is still 'above' once it was");
    assert_eq!(house.fired(1), 3);
    // Only a real drop (to 65 or less) ends it.
    house.humidity(65.0);
    house.humidity(71.0);
    pass(MINUTE).await;
    assert_eq!(house.fired(0), 2);
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn losing_the_sensor_restarts_the_wait() {
    let mut house = House::new(false);
    house.start(FAN).await;
    house.humidity(75.0);
    pass(4 * MINUTE).await;
    house
        .store
        .set_available(&id(HUMIDITY), false, Timestamp::now())
        .unwrap();
    pass(10 * MINUTE).await;
    assert!(house.sent().is_empty(), "nothing fires on stale data");

    // Back with the same value: the five minutes start over.
    house.humidity(75.0);
    pass(4 * MINUTE).await;
    assert!(house.sent().is_empty());
    pass(2 * MINUTE).await;
    assert_eq!(house.sent().len(), 1);
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn immediate_trigger_with_from_conditions_and_delays() {
    let mut house = House::new(false);
    house
        .start(
            r#"
            [[automation]]
            name = "Blind follows plug"
            trigger = { entity = "fake.plug.switch_0", from = "off", to = "on" }
            condition = [{ entity = "z2m.0x01.humidity", below = 70 }]
            action = [
                { entity = "fake.blind.cover_0", do = "close" },
                { entity = "fake.blind.cover_0", do = "open", delay = "30s" },
            ]
            "#,
        )
        .await;

    house.plug(true);
    pass(Duration::from_secs(1)).await;
    assert_eq!(house.sent(), [(BLIND.to_owned(), Action::Close)]);
    pass(Duration::from_secs(30)).await;
    assert_eq!(house.sent().len(), 2);
    assert_eq!(house.sent()[1].1, Action::Open);

    // Condition not met: triggered but nothing happens.
    house.plug(false);
    house.humidity(90.0);
    house.plug(true);
    pass(MINUTE).await;
    assert_eq!(house.sent().len(), 2);
    assert_eq!(house.fired(0), 1);
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn time_of_day_trigger_fires_once_a_day_on_its_days() {
    let mut house = House::new(false);
    house
        .start(
            r#"
            [[automation]]
            name = "Every evening"
            trigger = { at = "21:30" }
            action = [{ entity = "fake.blind.cover_0", do = "close" }]

            [[automation]]
            name = "Sunday morning"
            trigger = { at = "08:00", days = ["sun"] }
            action = [{ entity = "fake.plug.switch_0", do = "turn_on" }]

            [[automation]]
            name = "Monday only"
            trigger = { at = "21:15", days = ["mon"] }
            condition = [{ after = "21:00", before = "22:00" }]
            action = [{ entity = "fake.plug.switch_0", do = "turn_off" }]
            "#,
        )
        .await;

    // 21:00 Saturday.
    pass(29 * MINUTE).await;
    assert!(house.sent().is_empty());
    pass(2 * MINUTE).await;
    assert_eq!(house.sent(), [(BLIND.to_owned(), Action::Close)]);
    pass(60 * MINUTE).await;
    assert_eq!(house.sent().len(), 1, "once, not every minute");

    // Sunday 08:01.
    pass(9 * 60 * MINUTE + 30 * MINUTE).await;
    assert_eq!(house.sent()[1], (PLUG.to_owned(), Action::TurnOn));
    // Sunday 21:31: the evening rule again; the Monday rule not yet.
    pass(13 * 60 * MINUTE + 30 * MINUTE).await;
    assert_eq!(house.sent().len(), 3);
    assert_eq!(house.fired(2), 0);
    // Monday 21:31.
    pass(24 * 60 * MINUTE).await;
    assert_eq!(house.fired(2), 1);
    assert_eq!(house.fired(0), 3);
    assert_eq!(house.fired(1), 1);
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn time_window_condition_wraps_midnight() {
    let mut house = House::new(false);
    house
        .start(
            r#"
            [[automation]]
            name = "Night only"
            trigger = { entity = "fake.plug.switch_0", to = "on" }
            condition = [{ after = "22:00", before = "06:00" }]
            action = [{ entity = "fake.blind.cover_0", do = "close" }]
            "#,
        )
        .await;
    // 21:00: outside.
    house.plug(true);
    pass(MINUTE).await;
    assert!(house.sent().is_empty());
    // 23:01: inside.
    house.plug(false);
    pass(2 * 60 * MINUTE).await;
    house.plug(true);
    pass(MINUTE).await;
    assert_eq!(house.sent().len(), 1);
    // 05:02 inside, 06:03 outside.
    house.plug(false);
    pass(6 * 60 * MINUTE).await;
    house.plug(true);
    pass(MINUTE).await;
    assert_eq!(house.sent().len(), 2);
    house.plug(false);
    pass(60 * MINUTE).await;
    house.plug(true);
    pass(MINUTE).await;
    assert_eq!(house.sent().len(), 2);
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_time_missed_by_a_clock_jump_is_skipped() {
    let mut house = House::new(false);
    house
        .start(
            r#"
            [[automation]]
            name = "Every evening"
            trigger = { at = "21:30" }
            action = [{ entity = "fake.blind.cover_0", do = "close" }]
            "#,
        )
        .await;
    // The machine sleeps from 21:00 to 23:00.
    house.clock.jump_ms.store(2 * 3_600_000, Ordering::SeqCst);
    pass(60 * MINUTE).await;
    assert!(house.sent().is_empty(), "not run two hours late");
    // The next evening it runs normally.
    pass(22 * 60 * MINUTE).await;
    assert_eq!(house.sent().len(), 1);
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn read_only_hub_only_dry_runs() {
    let mut house = House::new(true);
    let mut audit = house.router.audit();
    house
        .start(
            r#"
            [[automation]]
            name = "Fan"
            trigger = { entity = "z2m.0x01.humidity", above = 70 }
            action = [
                { entity = "fake.plug.switch_0", do = "turn_on" },
                { entity = "fake.nowhere.switch_0", do = "turn_on" },
            ]
            "#,
        )
        .await;
    house.humidity(75.0);
    pass(MINUTE).await;

    assert!(house.sent().is_empty(), "the adapter must see nothing");
    assert_eq!(house.fired(0), 1);
    let first = audit.try_recv().unwrap();
    assert_eq!(
        (first.source.as_str(), first.result.as_str()),
        ("automation:Fan", "dry_run")
    );
    // The dry run also tells what would not have worked.
    assert_eq!(audit.try_recv().unwrap().result, "unknown_entity");
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_feedback_loop_is_stopped() {
    let mut house = House::new(false);
    house
        .start(
            r#"
            [[automation]]
            name = "Flip on"
            trigger = { entity = "fake.plug.switch_0", to = "off" }
            action = [{ entity = "fake.plug.switch_0", do = "turn_on" }]

            [[automation]]
            name = "Flip off"
            trigger = { entity = "fake.plug.switch_0", to = "on" }
            action = [{ entity = "fake.plug.switch_0", do = "turn_off" }]
            "#,
        )
        .await;
    house.plug(true);
    pass(10 * MINUTE).await;

    let sent = house.sent().len();
    assert!((20..=45).contains(&sent), "{sent} commands were sent");
    let board = house.board.list();
    assert!(board.iter().any(|rule| !rule.enabled));
    let stopped = board.iter().find(|rule| !rule.enabled).unwrap();
    assert!(
        stopped
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("disabled until restart")
    );
    // And it stays quiet.
    house.plug(false);
    house.plug(true);
    pass(10 * MINUTE).await;
    assert!(house.sent().len() <= sent + 2);
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn disabled_rules_do_nothing_and_say_so() {
    let mut house = House::new(false);
    let rules = FAN.replace("name = \"Fan on\"", "name = \"Fan on\"\nenabled = false");
    house.start(&rules).await;
    house.humidity(75.0);
    pass(10 * MINUTE).await;
    assert!(house.sent().is_empty());
    let status = &house.board.list()[0];
    assert!(!status.enabled);
    assert_eq!(
        status.disabled_reason.as_deref(),
        Some("disabled in the config")
    );
    house.stop().await;
}

#[tokio::test(start_paused = true)]
async fn rules_are_checked_against_known_entities() {
    let house = House::new(false);
    let rule = |entity: &str, action: &str| {
        format!(
            "[[automation]]\nname = \"x\"\ntrigger = {{ at = \"07:00\" }}\n\
             action = [{{ entity = \"{entity}\", do = \"{action}\" }}]"
        )
    };
    let err = house.engine(&rule(HUMIDITY, "turn_on")).err().unwrap();
    assert!(err.to_string().contains("cannot turn_on"), "{err}");
    let err = house.engine(&rule(PLUG, "close")).err().unwrap();
    assert!(err.to_string().contains("cannot close"), "{err}");
    // Entities that may still appear are accepted.
    assert!(
        house
            .engine(&rule("shelly.later.switch_0", "turn_on"))
            .is_ok()
    );
    assert!(house.engine(&rule(BLIND, "close")).is_ok());
}

#[tokio::test(start_paused = true)]
async fn notify_actions_fill_in_the_trigger_entity() {
    // Read-only: commands are only dry-run, notifications still go out.
    let mut house = House::new(true);
    let mut notifications = house.notifier.subscribe();
    house
        .start(
            r#"
            [[automation]]
            name = "Humidity warning"
            trigger = { entity = "z2m.0x01.humidity", above = 70, for = "5m" }
            action = [
              { notify = "{name} is at {value} %" },
              { entity = "fake.plug.switch_0", do = "turn_on" },
              { notify = "Still {value} %", title = "Bath", delay = "10m" },
            ]

            [[automation]]
            name = "Bedtime"
            trigger = { at = "22:00" }
            action = [{ notify = "Time for bed" }]
            "#,
        )
        .await;

    house.humidity(75.25);
    pass(6 * MINUTE).await;
    let first = notifications.try_recv().unwrap();
    assert_eq!(first.source, "automation:Humidity warning");
    assert_eq!(first.title, "casita");
    assert_eq!(first.body, format!("{HUMIDITY} is at 75.3 %"));
    assert!(notifications.try_recv().is_err());
    assert!(house.sent().is_empty(), "read-only: nothing is sent");

    // The delayed one shows the value at the time it is sent.
    house.humidity(82.0);
    pass(10 * MINUTE).await;
    let second = notifications.try_recv().unwrap();
    assert_eq!(
        (second.title.as_str(), second.body.as_str()),
        ("Bath", "Still 82 %")
    );

    pass(45 * MINUTE).await;
    let third = notifications.try_recv().unwrap();
    assert_eq!(third.body, "Time for bed");
    assert_eq!(third.source, "automation:Bedtime");
    house.stop().await;
}
