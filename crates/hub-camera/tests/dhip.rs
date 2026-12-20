//! The adapter against a pretend camera that speaks the app protocol
//! (DHIP): login in two rounds, event subscription, keep-alive.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_camera::dhip::{Frames, encode, password_hash};
use hub_camera::{CameraAdapter, CameraOptions, CameraSpec, Protocol};
use hub_core::entity::{EntityId, EntityState};
use hub_core::notify::{Notification, Notifier};
use hub_core::shutdown::{self, ShutdownTrigger};
use hub_core::store::StateStore;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

const USER: &str = "admin";
const PASSWORD: &str = "correct horse";
const REALM: &str = "Login to 7A0123BPAG00001";
const RANDOM: &str = "1946354871";
const SESSION: u32 = 0x7b96_2d8c;

#[derive(Debug, Clone)]
enum Say {
    /// An `eventList` to send.
    Events(Value),
    Hangup,
}

#[derive(Debug, Default)]
struct Fake {
    /// Stop answering keep-alives.
    mute: bool,
    /// Answer like a web server instead.
    not_dhip: bool,
    /// Send every message in two pieces.
    in_pieces: bool,
    /// An event that is sent in the same breath as the answer to the
    /// subscription.
    early: Option<Value>,
    /// The program to cut pictures with; none is installed otherwise.
    ffmpeg: Option<String>,
    logins: u32,
    refused: u32,
    attached: u32,
    keepalives: u32,
}

fn frames_for(message: &Value, in_pieces: bool) -> Vec<u8> {
    let payload = message.to_string().into_bytes();
    if !in_pieces {
        return encode(SESSION, 0, &payload);
    }
    let (first, second) = payload.split_at(payload.len() / 2);
    let mut bytes = Vec::new();
    for part in [first, second] {
        let mut frame = encode(SESSION, 0, part);
        frame[24..28].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&frame);
    }
    bytes
}

fn notification(id: &Value, events: &Value) -> Value {
    // Cameras reuse the subscription's number for every event.
    json!({
        "id": id,
        "method": "client.notifyEventStream",
        "params": { "SID": 513, "eventList": events },
        "session": SESSION,
    })
}

async fn serve(mut socket: TcpStream, fake: Arc<Mutex<Fake>>, say: broadcast::Sender<Say>) {
    let mut frames = Frames::default();
    let mut told = say.subscribe();
    let mut attach_id = None;
    let mut buffer = [0u8; 2048];
    loop {
        let read = tokio::select! {
            read = socket.read(&mut buffer) => read,
            said = told.recv() => {
                match (said, &attach_id) {
                    (Ok(Say::Events(events)), Some(id)) => {
                        let pieces = fake.lock().unwrap().in_pieces;
                        if socket.write_all(&frames_for(&notification(id, &events), pieces)).await.is_err() {
                            return;
                        }
                    }
                    (Ok(Say::Events(_)), None) => {}
                    _ => return,
                }
                continue;
            }
        };
        let Ok(read) = read else { return };
        if read == 0 {
            return;
        }
        if fake.lock().unwrap().not_dhip {
            let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            return;
        }
        for message in frames.push(&buffer[..read]).expect("a DHIP frame") {
            let request: Value = serde_json::from_slice(&message).unwrap();
            let id = request["id"].clone();
            let params = &request["params"];
            let mut extra = None;
            let reply = match request["method"].as_str().unwrap() {
                "global.login" if params["password"] == "" => json!({
                    "error": { "code": 268632079u32, "message": "Component error: login challenge!" },
                    "id": id,
                    "params": { "encryption": "Default", "random": RANDOM, "realm": REALM },
                    "result": false,
                    "session": SESSION,
                }),
                "global.login" => {
                    let expected = password_hash(USER, PASSWORD, REALM, RANDOM);
                    let mut fake = fake.lock().unwrap();
                    if params["password"] == json!(expected) && params["userName"] == USER {
                        fake.logins += 1;
                        json!({ "id": id, "params": { "keepAliveInterval": 60 }, "result": true, "session": SESSION })
                    } else {
                        fake.refused += 1;
                        json!({
                            "error": { "code": 268632085u32, "message": "Component error: User or password not valid!" },
                            "id": id, "params": { "remainLockSecond": 0 }, "result": false, "session": SESSION,
                        })
                    }
                }
                "eventManager.attach" => {
                    assert_eq!(request["session"], json!(SESSION));
                    assert_eq!(params["codes"], json!(["All"]));
                    attach_id = Some(id.clone());
                    let mut fake = fake.lock().unwrap();
                    fake.attached += 1;
                    extra = fake.early.take().map(|events| notification(&id, &events));
                    json!({ "id": id, "params": { "SID": 513 }, "result": true, "session": SESSION })
                }
                "global.keepAlive" => {
                    let mut fake = fake.lock().unwrap();
                    if fake.mute {
                        continue;
                    }
                    fake.keepalives += 1;
                    json!({ "id": id, "params": { "timeout": 60 }, "result": true, "session": SESSION })
                }
                other => panic!("unexpected method {other}"),
            };
            let pieces = fake.lock().unwrap().in_pieces;
            let mut bytes = Vec::new();
            // The event goes first, to be sure it is not taken for the answer.
            if let Some(extra) = extra {
                bytes.extend_from_slice(&frames_for(&extra, pieces));
            }
            bytes.extend_from_slice(&frames_for(&reply, pieces));
            if socket.write_all(&bytes).await.is_err() {
                return;
            }
        }
    }
}

struct Rig {
    store: StateStore,
    fake: Arc<Mutex<Fake>>,
    say: broadcast::Sender<Say>,
    notes: broadcast::Receiver<Notification>,
    trigger: ShutdownTrigger,
    adapter: JoinHandle<()>,
    server: JoinHandle<()>,
}

impl Rig {
    async fn start(password: &str, fake: Fake) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let ffmpeg = fake
            .ffmpeg
            .clone()
            .unwrap_or_else(|| "/nonexistent/ffmpeg".into());
        let fake = Arc::new(Mutex::new(fake));
        let (say, _) = broadcast::channel(16);
        let server = {
            let (fake, say) = (Arc::clone(&fake), say.clone());
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(serve(socket, Arc::clone(&fake), say.clone()));
                }
            })
        };
        let store = StateStore::new(64);
        let notifier = Notifier::default();
        let notes = notifier.subscribe();
        let options = CameraOptions {
            cameras: vec![CameraSpec {
                id: "door".into(),
                name: "Haustür".into(),
                host,
                user: USER.into(),
                protocol: Protocol::Dhip,
                notify: true,
            }],
            password: password.into(),
            ffmpeg,
            fast: true,
        };
        let adapter = CameraAdapter::new(store.clone(), notifier, options, None).unwrap();
        let (trigger, shutdown) = shutdown::channel();
        let adapter = tokio::spawn(adapter.run(shutdown));
        Self {
            store,
            fake,
            say,
            notes,
            trigger,
            adapter,
            server,
        }
    }

    async fn connected(fake: Fake) -> Self {
        let rig = Self::start(PASSWORD, fake).await;
        rig.until("the subscription", |rig| {
            rig.fake.lock().unwrap().attached == 1 && rig.on("motion") == Some(false)
        })
        .await;
        rig
    }

    fn on(&self, key: &str) -> Option<bool> {
        let entity = self.store.get(&EntityId::new("camera", "door", key))?;
        match (&entity.state, entity.available) {
            (Some(EntityState::BinarySensor { on }), true) => Some(*on),
            _ => None,
        }
    }

    fn events(&self, events: Value) {
        self.say.send(Say::Events(events)).unwrap();
    }

    async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..400 {
            if done(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    async fn note(&mut self) -> Notification {
        tokio::time::timeout(Duration::from_secs(3), self.notes.recv())
            .await
            .expect("a notification")
            .unwrap()
    }

    async fn stop(self) {
        self.trigger.trigger();
        tokio::time::timeout(Duration::from_secs(3), self.adapter)
            .await
            .expect("the adapter stops")
            .unwrap();
        self.server.abort();
    }
}

fn human(action: &str) -> Value {
    json!([{ "Action": action, "Code": "SmartMotionHuman", "Index": 0, "Data": { "RegionName": ["Region1"] } }])
}

#[tokio::test]
async fn a_person_turns_the_sensor_on_and_notifies_without_a_picture() {
    let mut rig = Rig::connected(Fake::default()).await;
    assert_eq!(rig.on("person"), Some(false));

    rig.events(human("Start"));
    rig.until("person on", |rig| rig.on("person") == Some(true))
        .await;
    let note = rig.note().await;
    assert_eq!(
        (
            note.source.as_str(),
            note.title.as_str(),
            note.body.as_str()
        ),
        ("camera", "Person erkannt", "Haustür")
    );
    assert_eq!(note.picture_data, None);

    rig.events(human("Stop"));
    rig.until("person off", |rig| rig.on("person") == Some(false))
        .await;
    assert_eq!(rig.fake.lock().unwrap().logins, 1);
    rig.stop().await;
}

/// A stand-in for ffmpeg: notes how it was called and prints a JPEG.
#[cfg(unix)]
#[tokio::test]
async fn the_picture_is_cut_from_the_video_stream() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("casita-ffmpeg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (program, called) = (dir.join("ffmpeg"), dir.join("called"));
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\necho \"$@\" > '{}'\nprintf '\\377\\330\\377\\340pretend'\n",
            called.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

    let fake = Fake {
        ffmpeg: Some(program.display().to_string()),
        ..Fake::default()
    };
    let mut rig = Rig::connected(fake).await;
    // The second lens.
    rig.events(json!([{ "Action": "Start", "Code": "SmartMotionHuman", "Index": 1 }]));
    let note = rig.note().await;
    assert_eq!(
        note.picture_data.as_deref(),
        Some(&b"\xff\xd8\xff\xe0pretend"[..])
    );
    let called = std::fs::read_to_string(&called).unwrap();
    assert!(
        called.contains(
            "rtsp://admin:correct%20horse@127.0.0.1:554/cam/realmonitor?channel=2&subtype=0"
        ),
        "{called}"
    );
    assert!(called.contains("-rtsp_transport tcp") && called.contains("-frames:v 1"));
    rig.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn several_events_in_one_message_and_messages_in_pieces() {
    let fake = Fake {
        in_pieces: true,
        ..Fake::default()
    };
    let mut rig = Rig::connected(fake).await;
    rig.events(json!([
        { "Action": "Start", "Code": "VideoMotion", "Index": 0 },
        { "Action": "State", "Code": "VideoMotionInfo", "Index": 0, "Data": [{ "Id": 0 }] },
        { "Action": "Pulse", "Code": "CrossRegionDetection", "Index": 0,
          "Data": { "Object": { "ObjectType": "Human" }, "Name": "Einfahrt ü" } },
    ]));
    rig.until("both on", |rig| {
        rig.on("motion") == Some(true) && rig.on("person") == Some(true)
    })
    .await;
    rig.note().await;
    // A pulse has no end of its own.
    rig.until("person off by itself", |rig| {
        rig.on("person") == Some(false)
    })
    .await;
    assert_eq!(rig.on("motion"), Some(true));
    rig.stop().await;
}

#[tokio::test]
async fn an_event_that_arrives_with_the_subscription_is_not_lost() {
    let fake = Fake {
        early: Some(human("Start")),
        ..Fake::default()
    };
    let mut rig = Rig::start(PASSWORD, fake).await;
    rig.note().await;
    assert_eq!(rig.on("person"), Some(true));
    rig.stop().await;
}

#[tokio::test]
async fn the_connection_is_kept_alive_and_picked_up_again_when_dropped() {
    let rig = Rig::connected(Fake::default()).await;
    rig.until("keep-alives", |rig| {
        rig.fake.lock().unwrap().keepalives >= 3
    })
    .await;
    assert_eq!(rig.on("person"), Some(false));

    rig.events(json!([{ "Action": "Start", "Code": "VideoMotion", "Index": 0 }]));
    rig.until("motion on", |rig| rig.on("motion") == Some(true))
        .await;
    rig.say.send(Say::Hangup).unwrap();
    rig.until("a second login", |rig| {
        rig.fake.lock().unwrap().attached == 2
    })
    .await;
    rig.until("sensors back, off", |rig| rig.on("motion") == Some(false))
        .await;
    rig.stop().await;
}

#[tokio::test]
async fn a_camera_that_goes_quiet_is_unavailable_until_it_answers_again() {
    let rig = Rig::connected(Fake::default()).await;
    rig.fake.lock().unwrap().mute = true;
    rig.until("unavailable", |rig| rig.on("person").is_none())
        .await;
    rig.fake.lock().unwrap().mute = false;
    rig.until("available again", |rig| rig.on("person") == Some(false))
        .await;
    assert!(rig.fake.lock().unwrap().attached >= 2);
    rig.stop().await;
}

#[tokio::test]
async fn a_wrong_password_is_not_tried_over_and_over() {
    let rig = Rig::start("wrong", Fake::default()).await;
    rig.until("the first refusal", |rig| {
        rig.fake.lock().unwrap().refused >= 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(450)).await;
    {
        let fake = rig.fake.lock().unwrap();
        assert!((1..=3).contains(&fake.refused), "{} attempts", fake.refused);
        assert_eq!((fake.logins, fake.attached), (0, 0));
    }
    assert_eq!(rig.on("person"), None);
    rig.stop().await;
}

#[tokio::test]
async fn something_else_on_the_port_leaves_the_camera_unavailable() {
    let fake = Fake {
        not_dhip: true,
        ..Fake::default()
    };
    let rig = Rig::start(PASSWORD, fake).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(rig.on("person"), None);
    assert_eq!(rig.fake.lock().unwrap().logins, 0);
    rig.stop().await;
}
