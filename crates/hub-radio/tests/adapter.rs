//! The adapter against a pretend radio that speaks FSAPI.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_core::command::{Action, Command, CommandError, CommandGate, CommandRouter, Source};
use hub_core::entity::{EntityId, EntityState, SensorValue};
use hub_core::shutdown::{self, ShutdownTrigger};
use hub_core::status::StatusBoard;
use hub_core::store::StateStore;
use hub_radio::{RadioAdapter, RadioOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const PIN: &str = "4711";

#[derive(Debug, Default)]
struct Fake {
    power: u32,
    /// 0 internet radio, 1 Spotify, 2 DAB.
    mode: u32,
    volume: u32,
    mute: u32,
    nav: u32,
    preset: Option<u32>,
    /// How many more times volume and navigation are refused, as on a
    /// radio that is still waking up.
    blocked: u32,
    /// Accept the connection but say nothing.
    silent: bool,
    /// Every request line, without the PIN.
    seen: Vec<String>,
}

fn answer(fake: &mut Fake, line: &str) -> (u16, String) {
    // GET /fsapi/<verb>/<node>?pin=..[&value=..] HTTP/1.1
    let path = line.split(' ').nth(1).unwrap_or("");
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let mut parts = path.trim_start_matches("/fsapi/").splitn(2, '/');
    let (verb, node) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let param = |name: &str| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
    };
    let value = param("value").and_then(|v| v.parse::<u32>().ok());
    fake.seen.push(match value {
        Some(value) => format!("{verb} {node} {value}"),
        None => format!("{verb} {node}"),
    });
    if param("pin") != Some(PIN) {
        return (403, String::new());
    }
    let status = |status: &str| {
        (
            200,
            format!("<fsapiResponse>\n<status>{status}</status>\n</fsapiResponse>"),
        )
    };
    let number = |n: u32| {
        (
            200,
            format!(
                "<fsapiResponse>\n<status>FS_OK</status>\n<value><u8>{n}</u8></value>\n</fsapiResponse>"
            ),
        )
    };
    let waking = node.contains(".audio.") || node.ends_with(".mode") || node.contains(".nav.");
    if verb == "SET" && waking && fake.blocked > 0 {
        fake.blocked -= 1;
        return status("FS_NODE_BLOCKED");
    }
    match (verb, node, value) {
        ("GET", "netRemote.sys.power", _) => number(fake.power),
        ("GET", "netRemote.sys.caps.volumeSteps", _) => number(21),
        ("GET", "netRemote.sys.audio.volume", _) => number(fake.volume),
        ("GET", "netRemote.sys.mode", _) => number(fake.mode),
        ("LIST_GET_NEXT", "netRemote.sys.caps.validModes/-1", _) => {
            let items: String = [
                ("IR", "Internetradio"),
                ("Spotify", "Spotify"),
                ("DAB", "DAB"),
            ]
            .iter()
            .enumerate()
            .map(|(key, (id, label))| {
                format!(
                    "<item key=\"{key}\">\n<field name=\"id\"><c8_array>{id}</c8_array></field>\n\
                         <field name=\"selectable\"><u8>1</u8></field>\n\
                         <field name=\"label\"><c8_array>{label}</c8_array></field>\n</item>\n"
                )
            })
            .collect();
            (
                200,
                format!(
                    "<fsapiResponse>\n<status>FS_OK</status>\n{items}<listend/>\n</fsapiResponse>"
                ),
            )
        }
        ("SET", "netRemote.sys.mode", Some(v)) if fake.power == 1 => {
            fake.mode = v;
            status("FS_OK")
        }
        ("SET", "netRemote.sys.power", Some(v)) => {
            fake.power = v;
            status("FS_OK")
        }
        ("SET", "netRemote.sys.audio.volume", Some(v)) if v <= 20 => {
            fake.volume = v;
            status("FS_OK")
        }
        ("SET", "netRemote.sys.audio.mute", Some(v)) => {
            fake.mute = v;
            status("FS_OK")
        }
        ("SET", "netRemote.nav.state", Some(v)) => {
            fake.nav = v;
            status("FS_OK")
        }
        ("SET", "netRemote.nav.action.selectPreset", Some(v)) if fake.nav == 1 => {
            fake.preset = Some(v);
            status("FS_OK")
        }
        ("SET", ..) => status("FS_FAIL"),
        _ => status("FS_NODE_DOES_NOT_EXIST"),
    }
}

async fn radio(fake: Fake) -> (String, Arc<Mutex<Fake>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let fake = Arc::new(Mutex::new(fake));
    let shared = Arc::clone(&fake);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let shared = Arc::clone(&shared);
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                if shared.lock().unwrap().silent {
                    return;
                }
                let (code, body) = answer(
                    &mut shared.lock().unwrap(),
                    request.lines().next().unwrap_or(""),
                );
                let response = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: text/xml\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (host, fake)
}

struct Hub {
    store: StateStore,
    board: StatusBoard,
    router: CommandRouter,
    stop: ShutdownTrigger,
    task: JoinHandle<()>,
}

fn id() -> EntityId {
    EntityId::new("radio", "kitchen", "power")
}

fn start(host: &str, pin: &str, read_only: bool) -> Hub {
    let store = StateStore::new(64);
    let board = StatusBoard::default();
    let router = CommandRouter::new(store.clone(), CommandGate::new(read_only));
    let options = RadioOptions {
        radios: vec![("kitchen".into(), "Kitchen radio".into(), host.to_owned())],
        pin: pin.to_owned(),
        fast: true,
    };
    let mut adapter = RadioAdapter::new(store.clone(), options)
        .unwrap()
        .with_status(&board);
    if !read_only {
        adapter = adapter.with_commands(&router);
    }
    let (stop, shutdown) = shutdown::channel();
    let task = tokio::spawn(adapter.run(shutdown));
    Hub {
        store,
        board,
        router,
        stop,
        task,
    }
}

impl Hub {
    /// (on, available)
    fn power(&self) -> Option<(bool, bool)> {
        let entity = self.store.get(&id())?;
        match entity.state.as_ref()? {
            EntityState::Switch { on } => Some((*on, entity.available)),
            _ => None,
        }
    }

    /// The value of `source` or `volume`, while it is available.
    fn extra(&self, key: &str) -> Option<SensorValue> {
        let entity = self.store.get(&EntityId::new("radio", "kitchen", key))?;
        match entity.state.clone()? {
            EntityState::Sensor { value } if entity.available => Some(value),
            _ => None,
        }
    }

    async fn send(&self, action: Action) -> Result<(), CommandError> {
        self.send_to("power", action).await
    }

    async fn send_to(&self, key: &str, action: Action) -> Result<(), CommandError> {
        self.router
            .send(
                "test",
                Command {
                    entity: EntityId::new("radio", "kitchen", key),
                    action,
                },
            )
            .await
    }

    async fn stop(self) {
        self.stop.trigger();
        self.task.await.unwrap();
    }
}

async fn until(what: &str, mut holds: impl FnMut() -> bool) {
    for _ in 0..300 {
        if holds() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

fn sets(fake: &Arc<Mutex<Fake>>) -> Vec<String> {
    let fake = fake.lock().unwrap();
    fake.seen
        .iter()
        .filter(|line| line.starts_with("SET"))
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn mirrors_power_and_notices_a_radio_that_is_gone() {
    let (host, fake) = radio(Fake::default()).await;
    let hub = start(&host, PIN, false);
    until("off", || hub.power() == Some((false, true))).await;
    let entity = hub.store.get(&id()).unwrap();
    assert_eq!(entity.info.id.as_str(), "radio.kitchen.power");
    assert_eq!(entity.info.name, "Kitchen radio");

    // Switched on at the radio itself.
    fake.lock().unwrap().power = 1;
    until("on", || hub.power() == Some((true, true))).await;

    fake.lock().unwrap().silent = true;
    until("unavailable", || hub.power() == Some((true, false))).await;
    fake.lock().unwrap().silent = false;
    until("back", || hub.power() == Some((true, true))).await;
    let part = hub.board.list().remove(0);
    assert_eq!(
        (part.name.as_str(), part.interruptions),
        ("radio.kitchen", 1)
    );
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn play_switches_on_sets_the_volume_and_picks_the_station() {
    let (host, fake) = radio(Fake {
        mute: 1,
        ..Fake::default()
    })
    .await;
    let hub = start(&host, PIN, false);
    until("known", || hub.power().is_some()).await;

    hub.send(Action::Play {
        preset: Some(2),
        volume: Some(100),
    })
    .await
    .unwrap();
    until("station", || fake.lock().unwrap().preset == Some(1)).await;
    {
        let fake = fake.lock().unwrap();
        assert_eq!(
            (fake.power, fake.volume, fake.mute, fake.nav),
            (1, 20, 0, 1)
        );
    }
    assert_eq!(
        sets(&fake),
        [
            "SET netRemote.sys.power 1",
            "SET netRemote.sys.audio.mute 0",
            "SET netRemote.sys.audio.volume 20",
            "SET netRemote.nav.state 1",
            "SET netRemote.nav.action.selectPreset 1",
        ]
    );
    until("shown as on", || hub.power() == Some((true, true))).await;
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn play_waits_for_a_radio_that_is_waking_up() {
    let (host, fake) = radio(Fake {
        blocked: 2,
        ..Fake::default()
    })
    .await;
    let hub = start(&host, PIN, false);
    until("known", || hub.power().is_some()).await;

    hub.send(Action::Play {
        preset: Some(1),
        volume: Some(50),
    })
    .await
    .unwrap();
    until("station", || fake.lock().unwrap().preset == Some(0)).await;
    assert_eq!(fake.lock().unwrap().volume, 10);
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn play_without_numbers_only_switches_on() {
    let (host, fake) = radio(Fake::default()).await;
    let hub = start(&host, PIN, false);
    until("known", || hub.power().is_some()).await;
    hub.send(Action::Play {
        preset: None,
        volume: None,
    })
    .await
    .unwrap();
    until("on", || hub.power() == Some((true, true))).await;
    assert_eq!(sets(&fake), ["SET netRemote.sys.power 1"]);
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn switches_off_and_toggles() {
    let (host, fake) = radio(Fake {
        power: 1,
        ..Fake::default()
    })
    .await;
    let hub = start(&host, PIN, false);
    until("on", || hub.power() == Some((true, true))).await;

    hub.send(Action::TurnOff).await.unwrap();
    until("off", || hub.power() == Some((false, true))).await;
    hub.send(Action::Toggle).await.unwrap();
    until("on again", || hub.power() == Some((true, true))).await;
    hub.send(Action::TurnOn).await.unwrap();
    assert_eq!(
        sets(&fake),
        [
            "SET netRemote.sys.power 0",
            "SET netRemote.sys.power 1",
            "SET netRemote.sys.power 1",
        ]
    );
    // A radio is not a blind.
    assert!(hub.send(Action::Open).await.is_err());
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_volume_the_radio_refuses_fails_the_command() {
    let (host, fake) = radio(Fake {
        blocked: 99,
        ..Fake::default()
    })
    .await;
    let hub = start(&host, PIN, false);
    until("known", || hub.power().is_some()).await;
    let err = hub
        .send(Action::Play {
            preset: None,
            volume: Some(80),
        })
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("volume was not set"), "{text}");
    assert!(!text.contains(PIN), "{text}");
    assert_eq!(fake.lock().unwrap().power, 1);
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_pin_never_makes_the_radio_available() {
    let (host, fake) = radio(Fake::default()).await;
    let hub = start(&host, "0000", false);
    until("asked twice", || fake.lock().unwrap().seen.len() >= 3).await;
    assert!(!hub.store.get(&id()).unwrap().available);
    assert!(matches!(
        hub.send(Action::TurnOn).await,
        Err(CommandError::Unavailable(_))
    ));
    assert!(sets(&fake).is_empty());
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_only_ever_asks() {
    let (host, fake) = radio(Fake::default()).await;
    let hub = start(&host, PIN, true);
    until("known", || hub.power() == Some((false, true))).await;
    assert!(matches!(
        hub.send(Action::Play {
            preset: Some(1),
            volume: Some(100)
        })
        .await,
        Err(CommandError::ReadOnly(_))
    ));
    assert!(matches!(
        hub.send(Action::TurnOn).await,
        Err(CommandError::ReadOnly(_))
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    {
        let fake = fake.lock().unwrap();
        assert!(
            fake.seen
                .iter()
                .all(|line| line.starts_with("GET ") || line.starts_with("LIST_GET_NEXT ")),
            "{:?}",
            fake.seen
        );
        assert_eq!(fake.power, 0);
    }
    hub.stop().await;
}

fn text(value: &str) -> Option<SensorValue> {
    Some(SensorValue::Text(value.into()))
}

#[tokio::test(flavor = "multi_thread")]
async fn shows_and_changes_source_and_volume() {
    let (host, fake) = radio(Fake {
        power: 1,
        mode: 2,
        volume: 5,
        mute: 1,
        ..Fake::default()
    })
    .await;
    let hub = start(&host, PIN, false);
    // A source the hub cannot switch to is shown as the radio calls it.
    until("DAB", || hub.extra("source") == text("DAB")).await;
    until("25 %", || {
        hub.extra("volume") == Some(SensorValue::Number(25.0))
    })
    .await;

    let spotify = Action::SetSource {
        input: Source::Spotify,
    };
    hub.send_to("source", spotify).await.unwrap();
    until("Spotify", || hub.extra("source") == text("spotify")).await;
    hub.send_to("volume", Action::SetVolume { volume: 50 })
        .await
        .unwrap();
    until("50 %", || {
        hub.extra("volume") == Some(SensorValue::Number(50.0))
    })
    .await;
    assert_eq!(
        sets(&fake),
        [
            "SET netRemote.sys.mode 1",
            "SET netRemote.sys.audio.mute 0",
            "SET netRemote.sys.audio.volume 10",
        ]
    );

    // Each command only where it belongs.
    assert!(hub.send(spotify).await.is_err());
    assert!(hub.send_to("source", Action::TurnOn).await.is_err());

    fake.lock().unwrap().silent = true;
    until("both unavailable", || {
        hub.extra("source").is_none() && hub.extra("volume").is_none()
    })
    .await;
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn choosing_a_source_switches_the_radio_on() {
    let (host, fake) = radio(Fake {
        mode: 1,
        blocked: 2,
        ..Fake::default()
    })
    .await;
    let hub = start(&host, PIN, false);
    until("known", || hub.extra("source") == text("spotify")).await;
    hub.send_to(
        "source",
        Action::SetSource {
            input: Source::InternetRadio,
        },
    )
    .await
    .unwrap();
    until("on", || hub.power() == Some((true, true))).await;
    assert_eq!(fake.lock().unwrap().mode, 0);
    hub.stop().await;
}
