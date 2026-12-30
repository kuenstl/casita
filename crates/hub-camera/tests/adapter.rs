//! The adapter against a pretend camera that speaks Dahua's HTTP
//! interface: digest login, the endless event stream, still pictures.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_camera::digest::{Challenge, field};
use hub_camera::{CameraAdapter, CameraOptions, CameraSpec, Protocol};
use hub_core::entity::{EntityId, EntityState};
use hub_core::notify::{Notification, Notifier};
use hub_core::shutdown::{self, ShutdownTrigger};
use hub_core::store::StateStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

const USER: &str = "admin";
const PASSWORD: &str = "correct horse";
const REALM: &str = "Login to 7A0123BPAG00001";

/// What the test tells every open event stream to do.
#[derive(Debug, Clone)]
enum Say {
    Event(String),
    /// Close the connection.
    Hangup,
}

#[derive(Debug, Default)]
struct Fake {
    /// Keep connections open but stop sending heartbeats.
    mute: bool,
    /// Answer snapshot requests with an error.
    no_pictures: bool,
    /// How often each kind of request arrived with a valid login.
    streams: u32,
    snapshots: Vec<String>,
    /// Requests whose login was wrong (not counting the first, bare one).
    refused: u32,
}

fn jpeg() -> Vec<u8> {
    let mut picture = vec![0xff, 0xd8, 0xff, 0xe0];
    picture.extend_from_slice(b"pretend picture");
    picture.extend_from_slice(&[0xff, 0xd9]);
    picture
}

fn part(body: &str) -> String {
    format!(
        "--myboundary\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}\r\n\r\n",
        body.len()
    )
}

async fn serve(mut socket: TcpStream, fake: Arc<Mutex<Fake>>, say: broadcast::Sender<Say>) {
    loop {
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            match socket.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(n) => request.extend_from_slice(&buffer[..n]),
            }
        }
        let request = String::from_utf8_lossy(&request).into_owned();
        let path = request.split(' ').nth(1).unwrap_or("").to_owned();
        let login = request
            .lines()
            .find_map(|line| line.strip_prefix("authorization: Digest "))
            .map(str::to_owned);

        let challenge = format!(
            "Digest realm=\"{REALM}\", qop=\"auth\", nonce=\"1722334455\", opaque=\"0f0f0f\""
        );
        let valid = login.as_deref().is_some_and(|login| {
            let expected = Challenge::parse(&challenge).unwrap().answer(
                USER,
                PASSWORD,
                "GET",
                &path,
                &field(login, "cnonce").unwrap_or_default(),
            );
            field(login, "uri").as_deref() == Some(path.as_str())
                && field(login, "response") == field(&expected, "response")
        });
        if !valid {
            if login.is_some() {
                fake.lock().unwrap().refused += 1;
            }
            let answer = format!(
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: {challenge}\r\nContent-Length: 0\r\n\r\n"
            );
            if socket.write_all(answer.as_bytes()).await.is_err() {
                return;
            }
            continue;
        }

        if path.starts_with("/cgi-bin/snapshot.cgi") {
            let fail = {
                let mut fake = fake.lock().unwrap();
                fake.snapshots.push(path.clone());
                fake.no_pictures
            };
            let (head, body) = if fail {
                (
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_owned(),
                    Vec::new(),
                )
            } else {
                let body = jpeg();
                (
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    ),
                    body,
                )
            };
            if socket.write_all(head.as_bytes()).await.is_err()
                || socket.write_all(&body).await.is_err()
            {
                return;
            }
            continue;
        }

        if path == "/cgi-bin/eventManager.cgi?action=attach&codes=[All]&heartbeat=5" {
            // Subscribe before counting, so a test that saw the count
            // can speak and be heard.
            let mut told = say.subscribe();
            fake.lock().unwrap().streams += 1;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=myboundary\r\nConnection: close\r\n\r\n";
            if socket.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            loop {
                let text = tokio::select! {
                    said = told.recv() => match said {
                        Ok(Say::Event(text)) => text,
                        _ => return,
                    },
                    () = tokio::time::sleep(Duration::from_millis(50)) => {
                        if fake.lock().unwrap().mute {
                            continue;
                        }
                        "Heartbeat".to_owned()
                    }
                };
                if socket.write_all(part(&text).as_bytes()).await.is_err() {
                    return;
                }
            }
        }

        let _ = socket
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
            .await;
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
    async fn start(password: &str, notify: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let fake = Arc::new(Mutex::new(Fake::default()));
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
                protocol: Protocol::Http,
                notify,
                ..CameraSpec::default()
            }],
            password: password.into(),
            fast: true,
            ..CameraOptions::default()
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

    async fn connected(password: &str, notify: bool) -> Self {
        let rig = Self::start(password, notify).await;
        rig.until("the stream to open", |rig| {
            rig.streams() == 1 && rig.on("person") == Some(false)
        })
        .await;
        rig
    }

    fn streams(&self) -> u32 {
        self.fake.lock().unwrap().streams
    }

    /// `Some(on)` while the sensor is available.
    fn on(&self, key: &str) -> Option<bool> {
        let entity = self.store.get(&EntityId::new("camera", "door", key))?;
        match (&entity.state, entity.available) {
            (Some(EntityState::BinarySensor { on }), true) => Some(*on),
            _ => None,
        }
    }

    fn event(&self, text: &str) {
        self.say.send(Say::Event(text.to_owned())).unwrap();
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

    async fn no_note_for(&mut self, time: Duration) {
        let note = tokio::time::timeout(time, self.notes.recv()).await;
        assert!(note.is_err(), "unexpected notification: {note:?}");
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

#[tokio::test]
async fn a_person_turns_the_sensor_on_and_sends_a_picture() {
    let mut rig = Rig::connected(PASSWORD, true).await;
    assert_eq!(rig.on("motion"), Some(false));

    rig.event("Code=SmartMotionHuman;action=Start;index=0");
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
    assert_eq!(note.picture_data.as_deref(), Some(jpeg().as_slice()));
    assert_eq!(
        rig.fake.lock().unwrap().snapshots,
        ["/cgi-bin/snapshot.cgi?channel=1"]
    );
    assert_eq!(rig.on("motion"), Some(false));

    rig.event("Code=SmartMotionHuman;action=Stop;index=0");
    rig.until("person off", |rig| rig.on("person") == Some(false))
        .await;

    // Walking in and out of view is one visit, not five notifications.
    rig.event("Code=SmartMotionHuman;action=Start;index=0");
    rig.until("person on again", |rig| rig.on("person") == Some(true))
        .await;
    rig.no_note_for(Duration::from_millis(200)).await;
    rig.event("Code=SmartMotionHuman;action=Stop;index=0");
    rig.until("person off again", |rig| rig.on("person") == Some(false))
        .await;

    // Later it is news again.
    tokio::time::sleep(Duration::from_millis(300)).await;
    rig.event("Code=SmartMotionHuman;action=Start;index=0");
    rig.note().await;
    assert_eq!(rig.fake.lock().unwrap().refused, 0);
    rig.stop().await;
}

#[tokio::test]
async fn motion_and_vehicles_do_not_notify() {
    let mut rig = Rig::connected(PASSWORD, true).await;
    rig.event("Code=VideoMotion;action=Start;index=0");
    rig.until("motion on", |rig| rig.on("motion") == Some(true))
        .await;
    rig.event(
        "Code=CrossLineDetection;action=Start;index=0;data={\n \"Object\" : { \"ObjectType\" : \"Vehicle\" }\n}",
    );
    rig.event("Code=VideoMotion;action=Stop;index=0");
    rig.until("motion off", |rig| rig.on("motion") == Some(false))
        .await;
    assert_eq!(rig.on("person"), Some(false));
    rig.no_note_for(Duration::from_millis(150)).await;
    assert!(rig.fake.lock().unwrap().snapshots.is_empty());
    rig.stop().await;
}

#[tokio::test]
async fn a_human_crossing_a_line_counts_and_ends_by_itself() {
    let mut rig = Rig::connected(PASSWORD, true).await;
    // The second lens of a camera with two.
    rig.event(
        "Code=CrossRegionDetection;action=Pulse;index=1;data={\n   \"Object\" : {\n      \"ObjectType\" : \"Human\"\n   }\n}",
    );
    rig.until("person on", |rig| rig.on("person") == Some(true))
        .await;
    let note = rig.note().await;
    assert!(note.picture_data.is_some());
    assert_eq!(
        rig.fake.lock().unwrap().snapshots,
        ["/cgi-bin/snapshot.cgi?channel=2"]
    );
    // No "Stop" ever comes for a pulse.
    rig.until("person off by itself", |rig| {
        rig.on("person") == Some(false)
    })
    .await;
    rig.stop().await;
}

#[tokio::test]
async fn without_a_picture_the_text_still_goes() {
    let mut rig = Rig::connected(PASSWORD, true).await;
    rig.fake.lock().unwrap().no_pictures = true;
    rig.event("Code=SmartMotionHuman;action=Start;index=0");
    let note = rig.note().await;
    assert_eq!(note.title, "Person erkannt");
    assert_eq!(note.picture_data, None);
    rig.stop().await;
}

#[tokio::test]
async fn a_camera_can_be_followed_without_notifying() {
    let mut rig = Rig::connected(PASSWORD, false).await;
    rig.event("Code=SmartMotionHuman;action=Start;index=0");
    rig.until("person on", |rig| rig.on("person") == Some(true))
        .await;
    rig.no_note_for(Duration::from_millis(150)).await;
    assert!(rig.fake.lock().unwrap().snapshots.is_empty());
    rig.stop().await;
}

#[tokio::test]
async fn a_dropped_stream_is_noticed_and_picked_up_again() {
    let rig = Rig::connected(PASSWORD, true).await;
    rig.event("Code=VideoMotion;action=Start;index=0");
    rig.until("motion on", |rig| rig.on("motion") == Some(true))
        .await;

    rig.say.send(Say::Hangup).unwrap();
    rig.until("a second stream", |rig| rig.streams() == 2).await;
    // Whatever was on before is not assumed to still be on.
    rig.until("sensors back, off", |rig| {
        rig.on("motion") == Some(false) && rig.on("person") == Some(false)
    })
    .await;
    rig.stop().await;
}

#[tokio::test]
async fn a_camera_that_goes_quiet_is_unavailable_until_it_answers_again() {
    let rig = Rig::connected(PASSWORD, true).await;
    rig.fake.lock().unwrap().mute = true;
    rig.until("unavailable", |rig| {
        rig.on("person").is_none() && rig.on("motion").is_none()
    })
    .await;
    rig.fake.lock().unwrap().mute = false;
    rig.until("available again", |rig| rig.on("person") == Some(false))
        .await;
    assert!(rig.streams() >= 2);
    rig.stop().await;
}

#[tokio::test]
async fn a_wrong_password_is_not_tried_over_and_over() {
    let mut rig = Rig::start("wrong", true).await;
    rig.until("the first refusal", |rig| {
        rig.fake.lock().unwrap().refused >= 1
    })
    .await;
    // The pause after a refusal is 300 ms here; a reconnect loop without
    // it would get through dozens of attempts in this time.
    tokio::time::sleep(Duration::from_millis(450)).await;
    let refused = rig.fake.lock().unwrap().refused;
    assert!((1..=3).contains(&refused), "{refused} attempts");
    assert_eq!(rig.streams(), 0);
    assert_eq!(rig.on("person"), None);
    rig.no_note_for(Duration::from_millis(50)).await;
    rig.stop().await;
}
