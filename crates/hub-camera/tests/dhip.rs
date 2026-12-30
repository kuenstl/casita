//! The adapter against a pretend camera that speaks the app protocol,
//! in either framing (DHIP, or DVRIP with its binary login): login in two
//! rounds, event subscription, keep-alive.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_camera::check::{Plan, Verdict, check};
use hub_camera::dhip::{Frames, dvrip_hash, encode, encode_dvrip, password_hash};
use hub_camera::still::VideoStream;
use hub_camera::{CameraAdapter, CameraOptions, CameraSpec, Protocol};
use hub_core::entity::{EntityId, EntityState, Timestamp};
use hub_core::notify::{Notification, Notifier};
use hub_core::recordings::{Clip, Recordings};
use hub_core::shutdown::{self, ShutdownTrigger};
use hub_core::status::{PartState, StatusBoard};
use hub_core::store::StateStore;
use hub_core::video::{CameraFeeds, Watched};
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
    /// Speak DVRIP, as the P5D-5F-PV does, and ignore DHIP.
    dvrip: bool,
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
    recordings: Option<Recordings>,
    /// Lenses whose video runs all the time.
    lenses: u32,
    logins: u32,
    refused: u32,
    attached: u32,
    keepalives: u32,
}

fn frames_for(message: &Value, in_pieces: bool, dvrip: bool) -> Vec<u8> {
    let payload = message.to_string().into_bytes();
    let frame = |part: &[u8]| {
        let mut frame = if dvrip {
            let mut frame = encode_dvrip(SESSION, 0, part);
            // As the real camera sends it.
            frame[3] = 0x78;
            frame[16..20].copy_from_slice(&(payload.len() as u32).to_le_bytes());
            frame
        } else {
            encode(SESSION, 0, part)
        };
        if !dvrip {
            frame[24..28].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        }
        frame
    };
    if !in_pieces {
        return frame(&payload);
    }
    let (first, second) = payload.split_at(payload.len() / 2);
    [frame(first), frame(second)].concat()
}

/// A DVRIP login answer: `00 08` and the session, or `01 00`.
fn dvrip_answer(ok: bool, body: &[u8]) -> Vec<u8> {
    let mut header = vec![0xb0, 0, 0, 0x78];
    header.extend_from_slice(&(body.len() as u32).to_le_bytes());
    header.extend_from_slice(if ok {
        &[0x00, 0x08, 0x02, 0x00]
    } else {
        &[0x01, 0x00, 0x02, 0x00]
    });
    header.extend_from_slice(&[0; 4]);
    header.extend_from_slice(&(if ok { SESSION } else { 0 }).to_le_bytes());
    header.extend_from_slice(&[1, 0, 0, 0, 0x06, 0x00, 0xf9, 0x00, 0, 0, 0, 2]);
    header.extend_from_slice(body);
    header
}

/// Takes DVRIP bytes off `pending`: answers the binary login directly and
/// returns the JSON requests. `None`: something that is not DVRIP, which
/// the real camera ignores.
fn dvrip_requests(
    pending: &mut Vec<u8>,
    fake: &Mutex<Fake>,
    replies: &mut Vec<u8>,
) -> Option<Vec<Value>> {
    let mut requests = Vec::new();
    while pending.len() >= 32 {
        let length = u32::from_le_bytes(pending[4..8].try_into().unwrap()) as usize;
        match [pending[0], pending[1]] {
            [0xa0, 0x01] => {
                pending.drain(..32);
                let body = format!("Realm:{REALM}\r\nRandom:{RANDOM}\r\n\r\n");
                replies.extend_from_slice(&dvrip_answer(false, body.as_bytes())[..]);
                // The realm answer carries no code of its own.
                let at = replies.len() - body.len() - 32;
                replies[at + 8..at + 12].copy_from_slice(&[0x01, 0x0e, 0x02, 0x00]);
            }
            [0xa0, 0x05] | [0xf6, 0x00] if pending.len() < 32 + length => break,
            [0xa0, 0x05] => {
                let hash = String::from_utf8_lossy(&pending[32..32 + length]).into_owned();
                pending.drain(..32 + length);
                let ok = hash == dvrip_hash(USER, PASSWORD, REALM, RANDOM);
                let mut fake = fake.lock().unwrap();
                if ok {
                    fake.logins += 1;
                } else {
                    fake.refused += 1;
                }
                replies.extend_from_slice(&dvrip_answer(ok, b"MediaEncrypt:2\r\n"));
            }
            [0xf6, 0x00] => {
                requests.push(serde_json::from_slice(&pending[32..32 + length]).unwrap());
                pending.drain(..32 + length);
            }
            _ => return None,
        }
    }
    Some(requests)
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
    let dvrip = fake.lock().unwrap().dvrip;
    let mut pending = Vec::new();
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
                        if socket.write_all(&frames_for(&notification(id, &events), pieces, dvrip)).await.is_err() {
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
        let requests = if dvrip {
            pending.extend_from_slice(&buffer[..read]);
            let mut replies = Vec::new();
            let requests = dvrip_requests(&mut pending, &fake, &mut replies);
            if !replies.is_empty() && socket.write_all(&replies).await.is_err() {
                return;
            }
            match requests {
                Some(requests) => requests,
                // Like the real camera: no answer at all.
                None => {
                    pending.clear();
                    continue;
                }
            }
        } else {
            match frames.push(&buffer[..read]) {
                Ok(messages) => messages
                    .iter()
                    .map(|message| serde_json::from_slice(message).unwrap())
                    .collect::<Vec<Value>>(),
                // Not DHIP (the DVRIP login, say): hang up.
                Err(_) => return,
            }
        };
        for request in requests {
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
                "magicBox.getDeviceType" => {
                    json!({ "id": id, "params": { "type": "DH-PRETEND" }, "result": true, "session": SESSION })
                }
                other => panic!("unexpected method {other}"),
            };
            let pieces = fake.lock().unwrap().in_pieces;
            let mut bytes = Vec::new();
            // The event goes first, to be sure it is not taken for the answer.
            if let Some(extra) = extra {
                bytes.extend_from_slice(&frames_for(&extra, pieces, dvrip));
            }
            bytes.extend_from_slice(&frames_for(&reply, pieces, dvrip));
            if socket.write_all(&bytes).await.is_err() {
                return;
            }
        }
    }
}

struct Rig {
    host: String,
    store: StateStore,
    board: StatusBoard,
    fake: Arc<Mutex<Fake>>,
    say: broadcast::Sender<Say>,
    notes: broadcast::Receiver<Notification>,
    trigger: ShutdownTrigger,
    feeds: Vec<CameraFeeds>,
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
        let (lenses, recordings) = (fake.lenses, fake.recordings.clone());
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
        let board = StatusBoard::default();
        let notifier = Notifier::default();
        let notes = notifier.subscribe();
        let options = CameraOptions {
            cameras: vec![CameraSpec {
                id: "door".into(),
                name: "Haustür".into(),
                host: host.clone(),
                user: USER.into(),
                protocol: Protocol::Dhip,
                notify: true,
                lenses,
                record: true,
            }],
            password: password.into(),
            ffmpeg,
            recordings,
            fast: true,
        };
        let adapter = CameraAdapter::new(store.clone(), notifier, options, None)
            .unwrap()
            .with_status(&board);
        let feeds = adapter.feeds();
        let (trigger, shutdown) = shutdown::channel();
        let adapter = tokio::spawn(adapter.run(shutdown));
        Self {
            host,
            store,
            board,
            fake,
            say,
            notes,
            trigger,
            feeds,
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
        called.contains("rtsp://admin:correct%20horse@127.0.0.1:")
            && called.contains("/cam/realmonitor?channel=2&subtype=0"),
        "{called}"
    );
    assert!(called.contains("-rtsp_transport tcp") && called.contains("-frames:v 1"));
    rig.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A stand-in for ffmpeg that also copies video: it hands out `video.mp4`
/// and goes on running, or cuts a picture from what it is given. Notes
/// what it was asked for in `called`.
#[cfg(unix)]
fn pretend_ffmpeg(name: &str, video: &[u8]) -> (std::path::PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("casita-live-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("video.mp4"), video).unwrap();
    let program = dir.join("ffmpeg");
    let script = format!(
        "#!/bin/sh\ncd '{}'\ncase \"$*\" in\n\
         *pipe:0*) echo \"cut $*\" >> called; cat > given.mp4; printf '\\377\\330\\377kept';;\n\
         *frag_duration*) echo \"live $*\" >> called; cat video.mp4; exec sleep 5;;\n\
         *) echo \"still $*\" >> called; printf '\\377\\330\\377asked';;\nesac",
        dir.display()
    );
    // By another process, for the reason given at `run_check`.
    let written = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s\\n' \"$1\" > \"$2\" && chmod +x \"$2\"",
            "sh",
        ])
        .arg(script)
        .arg(&program)
        .status()
        .unwrap();
    assert!(written.success());
    (dir, program.display().to_string())
}

/// An MP4 as ffmpeg writes it to a pipe, with one piece of 7 frames.
#[cfg(unix)]
fn mp4() -> Vec<u8> {
    let boxed = |name: &[u8; 4], content: &[u8]| {
        [&(content.len() as u32 + 8).to_be_bytes()[..], name, content].concat()
    };
    let numbers = |all: &[u32]| -> Vec<u8> { all.iter().flat_map(|n| n.to_be_bytes()).collect() };
    let settings = boxed(b"avcC", &[1, 0x4d, 0, 0x1e]);
    let format = boxed(b"avc1", &[&[0; 78][..], &settings].concat());
    let mut moov = [&[0, 0, 0, 0, 0, 0, 0, 1][..], &format].concat();
    for name in [b"stsd", b"stbl", b"minf", b"mdia", b"trak", b"moov"] {
        moov = boxed(name, &moov);
    }
    let track = [
        boxed(b"tfhd", &numbers(&[0x2_0020, 1, 0x101_0000])),
        boxed(b"trun", &numbers(&[0x5, 7, 0, 0x200_0000])),
    ];
    [
        boxed(b"ftyp", b"iso5"),
        moov,
        boxed(b"moof", &boxed(b"traf", &track.concat())),
        boxed(b"mdat", b"frames"),
    ]
    .concat()
}

#[cfg(unix)]
#[tokio::test]
async fn the_picture_is_cut_from_the_video_already_running() {
    let (dir, ffmpeg) = pretend_ffmpeg("kept", &mp4());
    let mut rig = Rig::connected(Fake {
        ffmpeg: Some(ffmpeg),
        lenses: 2,
        ..Fake::default()
    })
    .await;
    let calls = || std::fs::read_to_string(dir.join("called")).unwrap_or_default();
    rig.until("both lenses", |_| calls().matches("live").count() >= 2)
        .await;
    // Until the video is through the pipe.
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.events(json!([{ "Action": "Start", "Code": "SmartMotionHuman", "Index": 1 }]));
    let picture = rig.note().await.picture_data;
    let calls = calls();
    assert_eq!(
        picture.as_deref(),
        Some(&b"\xff\xd8\xffkept"[..]),
        "{calls}"
    );
    assert!(calls.contains("channel=1&subtype=0") && calls.contains("channel=2&subtype=0"));
    assert!(calls.contains("select='gte(n,6)'"), "{calls}");
    assert!(!calls.contains("still"), "{calls}");
    assert_eq!(std::fs::read(dir.join("given.mp4")).unwrap(), mp4());
    let parts: Vec<_> = rig.board.list().into_iter().map(|p| p.name).collect();
    assert_eq!(
        parts,
        ["camera.door", "camera.door.video_1", "camera.door.video_2"]
    );
    rig.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// `ffmpeg` that sends a piece of video ten times a second, and finishes a
/// recording by copying it.
#[cfg(unix)]
fn recording_ffmpeg(name: &str) -> (std::path::PathBuf, String) {
    let (dir, program) = pretend_ffmpeg(name, &mp4());
    std::fs::write(dir.join("piece.mp4"), head_and_piece().1).unwrap();
    let script = "#!/bin/sh\nd=$(dirname \"$0\")\ncase \"$*\" in\n\
        *faststart*) for last; do :; done; while [ \"$1\" != -i ]; do shift; done; \
            { printf finished; cat \"$2\"; } > \"$last\";;\n\
        *pipe:0*) cat > /dev/null; printf '\\377\\330\\377kept';;\n\
        *) cat \"$d/video.mp4\"; while [ ! -e \"$d/break\" ]; do sleep 0.1; cat \"$d/piece.mp4\"; done; rm \"$d/break\";;\n\
        esac";
    // In place, so that no other process can have it open for writing.
    let written = std::process::Command::new("/bin/sh")
        .args(["-c", "printf '%s\\n' \"$1\" > \"$2\"", "sh"])
        .args([script, &program])
        .status()
        .unwrap();
    assert!(written.success());
    (dir, program)
}

/// [`mp4`] in two: what a player needs first, and the piece.
#[cfg(unix)]
fn head_and_piece() -> (Vec<u8>, Vec<u8>) {
    let mut head = mp4();
    let name = head.windows(4).position(|bytes| bytes == b"moof").unwrap();
    let piece = head.split_off(name - 4);
    (head, piece)
}

#[cfg(unix)]
#[tokio::test]
async fn video_is_recorded_while_a_person_is_there() {
    let (dir, ffmpeg) = recording_ffmpeg("record");
    let shelf = Recordings::new(&dir, Duration::from_secs(3600), 1 << 30);
    // Left behind when the hub was stopped.
    let left = Clip {
        start: Timestamp(Timestamp::now().millis() - 60_000),
        length: Duration::ZERO,
        id: "e".repeat(32),
        lens: 1,
        camera: "door".into(),
    };
    std::fs::write(dir.join(left.file_name("part")), "cut short").unwrap();
    // One whose content never arrived on the disk.
    let empty = Clip {
        id: "f".repeat(32),
        ..left.clone()
    };
    std::fs::write(dir.join(empty.file_name("part")), "").unwrap();
    let mut rig = Rig::connected(Fake {
        ffmpeg: Some(ffmpeg),
        lenses: 2,
        recordings: Some(shelf.clone()),
        ..Fake::default()
    })
    .await;
    rig.until("what was left behind", |_| shelf.list().unwrap().len() == 1)
        .await;
    let file = |id: &str, lens| {
        let path = shelf.find(id, lens).unwrap().unwrap();
        std::fs::read(path).unwrap()
    };
    assert_eq!(file(&left.id, 1), b"finishedcut short");

    // Some video from before.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(shelf.list().unwrap().len(), 1);
    rig.events(human("Start"));
    let id = rig.note().await.recording.expect("the recording's id");
    rig.events(human("Stop"));
    // Back before the recording ends: still the same one.
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.events(human("Start"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    rig.events(human("Stop"));
    rig.until("the recording", |_| {
        shelf
            .list()
            .unwrap()
            .first()
            .is_some_and(|r| r.lenses == [1, 2])
    })
    .await;
    let all = shelf.list().unwrap();
    assert_eq!(
        (all.len(), &all[0].id, all[0].camera.as_str()),
        (2, &id, "door")
    );
    for lens in [1, 2] {
        let video = file(&id, lens);
        let video = video.strip_prefix(b"finished").unwrap();
        let (head, piece) = head_and_piece();
        let pieces = video.strip_prefix(&head[..]).unwrap();
        // From before, during and after, and nothing cut in half.
        assert!(pieces.chunks(piece.len()).all(|bytes| bytes == piece));
        let pieces = pieces.len() / piece.len();
        assert!((7..=20).contains(&pieces), "{pieces}");
    }
    assert!(shelf.unfinished("door").unwrap().is_empty());

    // It ends with the person, and the next visit is another one.
    tokio::time::sleep(Duration::from_millis(400)).await;
    rig.events(human("Start"));
    let next = rig.note().await.recording.unwrap();
    assert_ne!(next, id);
    // Stopped in the middle: the file stays, for the next start.
    tokio::time::sleep(Duration::from_millis(300)).await;
    rig.stop().await;
    let left = shelf.unfinished("door").unwrap();
    assert!(left.iter().all(|(clip, _)| clip.id == next));
    assert_eq!((left.len(), shelf.list().unwrap().len()), (2, 2));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn trouble_with_recording_is_reported_and_nothing_else_suffers() {
    let (dir, ffmpeg) = recording_ffmpeg("trouble");
    let shelf = Recordings::new(&dir.join("shelf"), Duration::from_secs(3600), 1 << 30);
    let mut rig = Rig::connected(Fake {
        ffmpeg: Some(ffmpeg),
        lenses: 1,
        recordings: Some(shelf.clone()),
        ..Fake::default()
    })
    .await;
    let state = |rig: &Rig| {
        let parts = rig.board.list();
        let part = parts.iter().find(|part| part.name == "recordings");
        part.unwrap().state
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The directory is missing, as a disk that is not plugged in.
    rig.events(human("Start"));
    rig.until("the trouble", |rig| state(rig) == PartState::Down)
        .await;
    assert!(rig.note().await.picture_data.is_some());
    rig.events(human("Stop"));

    std::fs::create_dir(shelf.dir()).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    rig.events(human("Start"));
    rig.note().await;
    rig.events(human("Stop"));
    rig.until("a recording", |rig| state(rig) == PartState::Up)
        .await;
    assert_eq!(shelf.list().unwrap().len(), 1);
    rig.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn a_long_visit_or_a_break_goes_on_in_a_new_file() {
    let (dir, ffmpeg) = recording_ffmpeg("long");
    let shelf = Recordings::new(&dir, Duration::from_secs(3600), 1 << 30);
    let mut rig = Rig::connected(Fake {
        ffmpeg: Some(ffmpeg),
        lenses: 1,
        recordings: Some(shelf.clone()),
        ..Fake::default()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    rig.events(human("Start"));
    let first = rig.note().await.recording.unwrap();
    // 2 seconds are the most here.
    rig.until("the first part", |_| shelf.list().unwrap().len() == 1)
        .await;
    assert_eq!(shelf.list().unwrap()[0].id, first);
    // The camera's video breaks off and comes back.
    std::fs::write(dir.join("break"), "").unwrap();
    rig.until("the part before the break", |_| {
        shelf.list().unwrap().len() == 2
    })
    .await;
    rig.events(human("Stop"));
    rig.until("the part after the break", |_| {
        shelf.list().unwrap().len() == 3 && shelf.unfinished("door").unwrap().is_empty()
    })
    .await;
    rig.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn the_small_picture_runs_only_for_viewers() {
    let (dir, ffmpeg) = pretend_ffmpeg("small", &mp4());
    let rig = Rig::connected(Fake {
        ffmpeg: Some(ffmpeg),
        lenses: 1,
        ..Fake::default()
    })
    .await;
    let calls = || std::fs::read_to_string(dir.join("called")).unwrap_or_default();
    rig.until("the large picture", |_| calls().contains("subtype=0"))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!calls().contains("subtype=1"));
    assert_eq!((rig.feeds.len(), rig.feeds[0].id.as_str()), (1, "door"));

    let mut viewer = rig.feeds[0].lenses[0].small.watch();
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(3), viewer.next())
            .await
            .expect("video")
    };
    let Watched::Start { codec, init } = next().await else {
        panic!("a packet before the start");
    };
    assert_eq!(&*codec, "avc1.4d001e");
    let Watched::Packet(piece) = next().await else {
        panic!("no packet");
    };
    assert_eq!([init, piece].concat(), mp4());
    assert!(calls().contains("subtype=1"));
    rig.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn without_running_video_the_camera_is_asked_for_a_picture() {
    let (dir, ffmpeg) = pretend_ffmpeg("away", b"");
    let mut rig = Rig::connected(Fake {
        ffmpeg: Some(ffmpeg),
        lenses: 1,
        ..Fake::default()
    })
    .await;
    rig.events(human("Start"));
    let picture = rig.note().await.picture_data;
    assert_eq!(picture.as_deref(), Some(&b"\xff\xd8\xffasked"[..]));
    // Video that never begins is given up and tried again.
    let calls = || std::fs::read_to_string(dir.join("called")).unwrap_or_default();
    rig.until("a second attempt", |_| calls().matches("live").count() >= 2)
        .await;
    rig.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn video_does_not_use_a_password_the_camera_refuses() {
    let (dir, ffmpeg) = pretend_ffmpeg("refused", &mp4());
    let rig = Rig::start(
        "wrong",
        Fake {
            dvrip: true,
            ffmpeg: Some(ffmpeg),
            lenses: 2,
            ..Fake::default()
        },
    )
    .await;
    rig.until("a refusal", |rig| rig.fake.lock().unwrap().refused >= 1)
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!dir.join("called").exists());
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
    let part = rig.board.list().remove(0);
    assert_eq!(part.name, "camera.door");
    assert!(part.interruptions >= 1 && part.minor);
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
    let problem = rig.board.list().remove(0).last_problem.unwrap();
    assert!(problem.message.contains("password"), "{}", problem.message);
    assert!(!problem.message.contains("wrong"), "{}", problem.message);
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

/// The P5D-5F-PV: binary login, JSON behind `f6` headers, and silence for
/// anything in DHIP.
#[tokio::test]
async fn a_dvrip_camera_logs_in_and_reports_a_person() {
    let fake = Fake {
        dvrip: true,
        in_pieces: true,
        ..Fake::default()
    };
    let mut rig = Rig::connected(fake).await;
    rig.events(human("Start"));
    rig.until("person on", |rig| rig.on("person") == Some(true))
        .await;
    assert_eq!(rig.note().await.title, "Person erkannt");
    rig.until("keep-alives", |rig| {
        rig.fake.lock().unwrap().keepalives >= 2
    })
    .await;
    rig.say.send(Say::Hangup).unwrap();
    rig.until("a second login", |rig| {
        rig.fake.lock().unwrap().attached == 2
    })
    .await;
    assert_eq!(rig.fake.lock().unwrap().logins, 2);
    rig.stop().await;
}

#[tokio::test]
async fn a_wrong_password_over_dvrip_is_not_tried_over_and_over() {
    let fake = Fake {
        dvrip: true,
        ..Fake::default()
    };
    let rig = Rig::start("wrong", fake).await;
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

/// Runs `--check-camera` with a shell script in place of ffmpeg. The
/// script finds the stream's address in `$url`.
#[cfg(unix)]
async fn run_check(name: &str, password: &str, script: &str) -> (Verdict, Vec<String>, u32) {
    let dir = std::env::temp_dir().join(format!("casita-check-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let program = dir.join("ffmpeg");
    // Written by another process: were this one to hold the file open while
    // a test next to it starts a program, running it would fail as "busy".
    let written = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s\\n' \"$1\" > \"$2\" && chmod +x \"$2\"",
            "sh",
        ])
        .arg(format!(
            "#!/bin/sh\nfor a in \"$@\"; do case $a in rtsp:*) url=$a;; esac; done\n\
             echo \"$url\" >> '{}'\n{script}",
            dir.join("called").display()
        ))
        .arg(&program)
        .status()
        .unwrap();
    assert!(written.success());

    let rig = Rig::connected(Fake {
        dvrip: true,
        ..Fake::default()
    })
    .await;
    let host = rig.host.clone();
    let video = VideoStream::new(program.to_str().unwrap(), &host, USER, password);
    let plan = Plan {
        watch: Duration::from_millis(1200),
        glance: Duration::from_millis(300),
        stall: Duration::from_millis(800),
        pause: Duration::from_millis(50),
        stagger: Duration::from_millis(20),
    };
    let said = Mutex::new(Vec::new());
    let say = |line: String| said.lock().unwrap().push(line);
    let verdict = {
        let run = check(&host, &video, USER, password, plan, say);
        let walk = async {
            // The rig's own adapter is one subscriber, the check the other.
            rig.until("the check's subscription", |rig| {
                rig.fake.lock().unwrap().attached == 2
            })
            .await;
            rig.events(human("Start"));
            rig.events(human("Stop"));
        };
        if password == PASSWORD {
            tokio::join!(run, walk).0
        } else {
            run.await
        }
    };
    rig.stop().await;
    let calls = std::fs::read_to_string(dir.join("called")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    let said = said.into_inner().unwrap();
    assert!(
        !said.iter().any(|line| line.contains("correct")),
        "the password was printed: {said:#?}"
    );
    (verdict, said, calls.lines().count() as u32)
}

/// Prints frames as ffmpeg's framecrc does, 20 a second.
#[cfg(unix)]
const FRAMES: &str = "echo '#tb 0: 1/20'; echo '#codec_id 0: hevc'; echo '#dimensions 0: 64x48'
i=0; while [ $i -lt ${count:-1000} ]; do
if [ $((i % 10)) = 0 ]; then echo \"0, $i, $i, 1, 900, 0x1\"; else echo \"0, $i, $i, 1, 90, 0x1, F=0x0\"; fi
i=$((i + 1)); sleep 0.05; done";

#[cfg(unix)]
fn has(said: &[String], text: &str) -> bool {
    said.iter().any(|line| line.contains(text))
}

#[cfg(unix)]
#[tokio::test]
async fn the_check_reports_a_person_and_steady_video() {
    let (verdict, said, calls) = run_check("good", PASSWORD, FRAMES).await;
    assert_eq!(
        verdict,
        Verdict {
            events: true,
            video: true
        },
        "{said:#?}"
    );
    assert!(has(&said, "a person was reported 1 times"), "{said:#?}");
    assert!(
        has(&said, "Video 2 (main): H.265 64x48, sound: none"),
        "{said:#?}"
    );
    assert!(has(&said, "key frame every 0.5 s"), "{said:#?}");
    // Both main and both sub streams, each once.
    assert_eq!(calls, 4, "{said:#?}");
}

#[cfg(unix)]
#[tokio::test]
async fn the_check_notices_a_stream_that_breaks_and_a_lens_that_is_missing() {
    let script = format!(
        "case $url in *channel=2*) echo \"[rtsp @ 0x1] [error] method DESCRIBE failed: 404 Not Found\" >&2; \
         echo \"[error] Error opening input file $url.\" >&2; exit 1;; esac\ncount=8\n{FRAMES}"
    );
    let (verdict, said, _) = run_check("broken", PASSWORD, &script).await;
    assert_eq!((verdict.events, verdict.video), (true, false), "{said:#?}");
    assert!(
        has(&said, "Video 1 (main): the camera ended the video"),
        "{said:#?}"
    );
    assert!(has(&said, "INTERRUPTED"), "{said:#?}");
    assert!(has(&said, "away for up to"), "{said:#?}");
    assert!(
        has(&said, "Video 2 (main): given up after 3 attempts"),
        "{said:#?}"
    );
    assert!(!has(&said, "Video 2 (sub)"), "{said:#?}");
}

#[cfg(unix)]
#[tokio::test]
async fn the_check_notices_silence() {
    let (verdict, said, _) = run_check("silent", PASSWORD, "exec sleep 5").await;
    assert_eq!((verdict.events, verdict.video), (true, false), "{said:#?}");
    assert!(has(&said, "never began"), "{said:#?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_wrong_password_is_tried_once_and_never_on_the_video() {
    let (verdict, said, calls) = run_check("wrong", "incorrect", FRAMES).await;
    assert_eq!(verdict, Verdict::default());
    assert_eq!(calls, 0, "{said:#?}");

    // Right for the app protocol but refused for video: no second try.
    let refuse = "echo '[in#0 @ 0x1] [error] Server returned 401 Unauthorized' >&2; exit 1";
    let (verdict, said, calls) = run_check("refused", PASSWORD, refuse).await;
    assert_eq!((verdict.events, verdict.video), (true, false), "{said:#?}");
    assert!(calls <= 2, "{said:#?}");
}
