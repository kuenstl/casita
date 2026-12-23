//! Dahua's own protocol, as the DMSS app speaks it on port 37777: JSON
//! requests and answers, each behind a 32-byte header. Cameras speak one
//! of two framings:
//!
//! - **DHIP**: the header starts with `20 00 00 00 "DHIP"`, and the login
//!   is itself JSON.
//! - **DVRIP**, the older one: a binary login (`a0 01` asks for realm and
//!   random, `a0 05` sends the hash, `b0 ..` answers), then JSON behind a
//!   header that starts with `f6 00 00 00`. The P5D-5F-PV answers only
//!   this and ignores DHIP.
//!
//! The hub tries DVRIP first and DHIP when nothing answers it.
//!
//! Dahua publishes no description. This follows two open projects that
//! speak it: the Home Assistant Dahua integration's door-station client
//! (<https://github.com/rroller/dahua>, `vto.py`) and DahuaConsole
//! (<https://github.com/mcw0/DahuaConsole>, `net.py` and
//! `dahua_logon_modes.py`, read 2026-12-20), and was tried on a
//! P5D-5F-PV.

use std::collections::VecDeque;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::md5::md5;

pub const DEFAULT_PORT: u16 = 37777;
const HEADER_LEN: usize = 32;
const MAGIC: [u8; 8] = [0x20, 0, 0, 0, b'D', b'H', b'I', b'P'];
/// The DVRIP header of a JSON message.
const DVRIP_JSON: u8 = 0xf6;
/// DVRIP: what the client sends to ask for realm and random.
const DVRIP_REALM_REQUEST: [u8; 32] = [
    0xa0, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x05, 0x02, 0x01,
    0x01, 0, 0, 0xa1, 0xaa,
];
/// DVRIP: the last 8 bytes of the header that carries the login hash.
const DVRIP_LOGIN_TAIL: [u8; 8] = [0x05, 0x02, 0x00, 0x08, 0, 0, 0xa1, 0xaa];
/// How long a camera may take to answer the DVRIP realm request before
/// DHIP is tried instead.
const DVRIP_PROBE: Duration = Duration::from_secs(3);

/// Which framing a camera speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Wire {
    #[default]
    Dhip,
    Dvrip,
}

impl std::fmt::Display for Wire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Dhip => "DHIP",
            Self::Dvrip => "DVRIP",
        })
    }
}
/// No message the hub asks for comes near this.
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum DhipError {
    #[error("the camera cannot be reached: {0}")]
    Io(std::io::ErrorKind),
    #[error("the camera did not answer in time")]
    Timeout,
    #[error("what answers on this port is not the camera's app protocol (DHIP or DVRIP)")]
    NotDhip,
    #[error("the camera refuses the user name or password ({0})")]
    Refused(String),
    #[error("the camera asks for a login the hub does not speak ({0})")]
    UnknownLogin(String),
    #[error("the camera refused {0}: {1}")]
    Rejected(&'static str, String),
}

impl From<std::io::Error> for DhipError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.kind())
    }
}

/// One DVRIP JSON message with its header.
pub fn encode_dvrip(session: u32, id: u32, payload: &[u8]) -> Vec<u8> {
    let length = (payload.len() as u32).to_le_bytes();
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.extend_from_slice(&[DVRIP_JSON, 0, 0, 0]);
    frame.extend_from_slice(&length);
    frame.extend_from_slice(&id.to_le_bytes());
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(&length);
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(&session.to_le_bytes());
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(payload);
    frame
}

/// The DVRIP header that carries the login hash.
fn dvrip_login(hash: &str) -> Vec<u8> {
    let mut frame = vec![0xa0, 0x05, 0, 0];
    frame.extend_from_slice(&(hash.len() as u32).to_le_bytes());
    frame.extend_from_slice(&[0; 16]);
    frame.extend_from_slice(&DVRIP_LOGIN_TAIL);
    frame.extend_from_slice(hash.as_bytes());
    frame
}

/// One DHIP message with its header.
pub fn encode(session: u32, id: u32, payload: &[u8]) -> Vec<u8> {
    let length = (payload.len() as u32).to_le_bytes();
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.extend_from_slice(&MAGIC);
    frame.extend_from_slice(&session.to_le_bytes());
    frame.extend_from_slice(&id.to_le_bytes());
    frame.extend_from_slice(&length);
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(&length);
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(payload);
    frame
}

/// Puts messages back together as the bytes arrive. A long message comes
/// in several pieces, each with its own header: the header says how long
/// the piece is and how long the whole message.
#[derive(Debug, Default)]
pub struct Frames {
    wire: Wire,
    buffer: Vec<u8>,
    message: Vec<u8>,
}

/// A complete message: the header of its first piece and what follows.
pub type Message = ([u8; HEADER_LEN], Vec<u8>);

impl Frames {
    pub fn new(wire: Wire) -> Self {
        Self {
            wire,
            ..Self::default()
        }
    }

    /// Takes the next bytes and returns every message now complete.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, DhipError> {
        Ok(self
            .push_with_headers(bytes)?
            .into_iter()
            .map(|(_, body)| body)
            .collect())
    }

    /// Whether what has arrived so far can be the start of a header.
    fn looks_like_header(&self) -> bool {
        let seen = &self.buffer[..self.buffer.len().min(MAGIC.len())];
        match self.wire {
            Wire::Dhip => *seen == MAGIC[..seen.len()],
            // Answers to the login start `b0 00` or `b1 00`, JSON `f6 00`.
            // The P5D-5F-PV puts 0x78 in the fourth byte of both.
            Wire::Dvrip => match seen {
                [] => true,
                [first] => matches!(*first, 0xb0 | 0xb1 | DVRIP_JSON),
                [first, second, ..] => matches!(*first, 0xb0 | 0xb1 | DVRIP_JSON) && *second == 0,
            },
        }
    }

    /// As [`Frames::push`], with each message's header.
    pub fn push_with_headers(&mut self, bytes: &[u8]) -> Result<Vec<Message>, DhipError> {
        self.buffer.extend_from_slice(bytes);
        let mut messages = Vec::new();
        loop {
            if !self.looks_like_header() {
                return Err(DhipError::NotDhip);
            }
            if self.buffer.len() < HEADER_LEN {
                return Ok(messages);
            }
            let number = |at: usize| {
                u32::from_le_bytes([
                    self.buffer[at],
                    self.buffer[at + 1],
                    self.buffer[at + 2],
                    self.buffer[at + 3],
                ]) as usize
            };
            let (piece, whole) = match self.wire {
                Wire::Dhip => (number(16), number(24)),
                Wire::Dvrip if self.buffer[0] == DVRIP_JSON => (number(4), number(16)),
                // Login answers come in one piece.
                Wire::Dvrip => (number(4), number(4)),
            };
            if piece > MAX_MESSAGE_BYTES || whole > MAX_MESSAGE_BYTES {
                return Err(DhipError::NotDhip);
            }
            if self.buffer.len() < HEADER_LEN + piece {
                return Ok(messages);
            }
            let mut header = [0u8; HEADER_LEN];
            header.copy_from_slice(&self.buffer[..HEADER_LEN]);
            self.message
                .extend_from_slice(&self.buffer[HEADER_LEN..HEADER_LEN + piece]);
            self.buffer.drain(..HEADER_LEN + piece);
            // A piece of nothing would never fill the message.
            if self.message.len() >= whole || piece == 0 {
                messages.push((header, std::mem::take(&mut self.message)));
            }
        }
    }
}

/// The JSON at the start of a message; some carry more data after it.
fn json_of(message: &[u8]) -> Option<Value> {
    serde_json::Deserializer::from_slice(message)
        .into_iter::<Value>()
        .next()?
        .ok()
}

/// What the camera wants as the password: two rounds of MD5, in capitals.
pub fn password_hash(user: &str, password: &str, realm: &str, random: &str) -> String {
    let hex = |text: String| -> String {
        md5(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect()
    };
    let inner = hex(format!("{user}:{realm}:{password}"));
    hex(format!("{user}:{random}:{inner}"))
}

/// Dahua's old 8-character password digest: MD5, folded pairwise into
/// 0-9, A-Z, a-z.
fn old_digest(password: &str) -> String {
    md5(password.as_bytes())
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[a, b]| {
            let value = ((u16::from(a) + u16::from(b)) % 62) as u8;
            char::from(match value {
                0..10 => b'0' + value,
                10..36 => b'A' + value - 10,
                _ => b'a' + value - 36,
            })
        })
        .collect()
}

/// What a DVRIP camera wants after the realm and random: the user, then
/// the new and the old hash.
pub fn dvrip_hash(user: &str, password: &str, realm: &str, random: &str) -> String {
    let old: String = md5(format!("{user}:{random}:{}", old_digest(password)).as_bytes())
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect();
    format!(
        "{user}&&{}{old}",
        password_hash(user, password, realm, random)
    )
}

/// Reads `Realm:Login to X\r\nRandom:123\r\n` from a DVRIP answer.
fn realm_and_random(body: &[u8]) -> Option<(String, String)> {
    let text = String::from_utf8_lossy(body);
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(name))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    Some((field("Realm:")?, field("Random:")?))
}

/// What the answer to a DVRIP login says, from bytes 8 and 9 of its
/// header. `Ok` carries the session.
fn dvrip_login_outcome(header: &[u8; HEADER_LEN]) -> Result<u32, DhipError> {
    let session = u32::from_le_bytes([header[16], header[17], header[18], header[19]]);
    match [header[8], header[9]] {
        [0x00, 0x08] => Ok(session),
        [0x01, 0x00] => Err(DhipError::Refused("wrong password".into())),
        [0x01, 0x01] => Err(DhipError::Refused("no such user".into())),
        [0x01, 0x04] => Err(DhipError::Refused("the account is locked".into())),
        [0x01, 0x11] => Err(DhipError::Rejected(
            "the login",
            "the camera is not set up yet".into(),
        )),
        [0x03, 0x03] => Err(DhipError::Rejected(
            "the login",
            "this user is already logged in".into(),
        )),
        [a, b] => Err(DhipError::Rejected(
            "the login",
            format!("answer code {a:02x} {b:02x}"),
        )),
    }
}

/// What [`Session::next`] came back with.
#[derive(Debug)]
pub enum Step {
    /// Messages the camera sent on its own, as text and parsed.
    Messages(Vec<(String, Value)>),
    /// The time given to `next` has come.
    Deadline,
}

#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub connect: Duration,
    /// How long an answer may take.
    pub answer: Duration,
    /// How often the camera is asked whether it is still there.
    pub keepalive: Duration,
    /// This long without a byte and the connection counts as dead.
    pub silence: Duration,
}

/// A logged-in connection.
#[derive(Debug)]
pub struct Session {
    stream: TcpStream,
    wire: Wire,
    frames: Frames,
    session: u32,
    next_id: u32,
    /// Messages that arrived while waiting for an answer.
    waiting: VecDeque<(String, Value)>,
    timeouts: Timeouts,
    last_heard: Instant,
    keepalive_at: Instant,
}

impl Session {
    /// Connects and logs in. `host` may carry a port; without one the
    /// app protocol's usual port is used. DVRIP is tried first; when the
    /// camera does not answer it, DHIP.
    pub async fn connect(
        host: &str,
        user: &str,
        password: &str,
        timeouts: Timeouts,
    ) -> Result<Self, DhipError> {
        let address = if host
            .rsplit_once(':')
            .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
        {
            host.to_owned()
        } else {
            format!("{host}:{DEFAULT_PORT}")
        };
        let mut session = Self::open(&address, Wire::Dvrip, timeouts).await?;
        match session.dvrip_realm().await {
            Ok((realm, random)) => {
                session.dvrip_login(user, password, &realm, &random).await?;
                Ok(session)
            }
            // Not DVRIP: nothing was sent that could count as a wrong
            // password, so DHIP may be tried.
            Err(DhipError::Timeout | DhipError::NotDhip | DhipError::Io(_)) => {
                let mut session = Self::open(&address, Wire::Dhip, timeouts).await?;
                session.dhip_login(user, password).await?;
                Ok(session)
            }
            Err(err) => Err(err),
        }
    }

    /// The framing this session speaks.
    pub fn wire(&self) -> Wire {
        self.wire
    }

    async fn open(address: &str, wire: Wire, timeouts: Timeouts) -> Result<Self, DhipError> {
        let stream = tokio::time::timeout(timeouts.connect, TcpStream::connect(address))
            .await
            .map_err(|_| DhipError::Timeout)??;
        let now = Instant::now();
        Ok(Self {
            stream,
            wire,
            frames: Frames::new(wire),
            session: 0,
            next_id: 1,
            waiting: VecDeque::new(),
            timeouts,
            last_heard: now,
            keepalive_at: now + timeouts.keepalive,
        })
    }

    /// Sends raw bytes and waits for the next message, header and all.
    async fn exchange(
        &mut self,
        bytes: &[u8],
        limit: Duration,
    ) -> Result<([u8; HEADER_LEN], Vec<u8>), DhipError> {
        self.stream.write_all(bytes).await?;
        let wait = async {
            let mut buffer = [0u8; 4096];
            loop {
                let read = self.stream.read(&mut buffer).await?;
                if read == 0 {
                    return Err(DhipError::Io(std::io::ErrorKind::UnexpectedEof));
                }
                if let Some(message) = self
                    .frames
                    .push_with_headers(&buffer[..read])?
                    .into_iter()
                    .next()
                {
                    return Ok(message);
                }
            }
        };
        tokio::time::timeout(limit, wait)
            .await
            .unwrap_or(Err(DhipError::Timeout))
    }

    /// DVRIP, first round: realm and random. Sends nothing secret.
    async fn dvrip_realm(&mut self) -> Result<(String, String), DhipError> {
        let limit = self.timeouts.answer.min(DVRIP_PROBE);
        let (_, body) = self.exchange(&DVRIP_REALM_REQUEST, limit).await?;
        realm_and_random(&body).ok_or(DhipError::NotDhip)
    }

    /// DVRIP, second round: the hash.
    async fn dvrip_login(
        &mut self,
        user: &str,
        password: &str,
        realm: &str,
        random: &str,
    ) -> Result<(), DhipError> {
        let hash = dvrip_hash(user, password, realm, random);
        let limit = self.timeouts.answer;
        let (header, _) = self.exchange(&dvrip_login(&hash), limit).await?;
        self.session = dvrip_login_outcome(&header)?;
        Ok(())
    }

    async fn dhip_login(&mut self, user: &str, password: &str) -> Result<(), DhipError> {
        let session = self;
        // First round: the camera answers "no" and says how to ask.
        let login = |password: &str| {
            json!({
                "clientType": "",
                "ipAddr": "(null)",
                "loginType": "Direct",
                "userName": user,
                "password": password,
            })
        };
        let challenge = session.request("global.login", login("")).await?;
        if challenge["result"] != json!(true) {
            let params = &challenge["params"];
            let (Some(realm), Some(random)) = (params["realm"].as_str(), params["random"].as_str())
            else {
                return Err(DhipError::Rejected("the login", describe(&challenge)));
            };
            match params["encryption"].as_str() {
                None | Some("Default") => {}
                Some(other) => return Err(DhipError::UnknownLogin(other.to_owned())),
            }
            session.session = challenge["session"].as_u64().unwrap_or(0) as u32;
            let mut answer = login(&password_hash(user, password, realm, random));
            answer["authorityType"] = json!("Default");
            let reply = session.request("global.login", answer).await?;
            if reply["result"] != json!(true) {
                return Err(DhipError::Refused(describe(&reply)));
            }
            if let Some(id) = reply["session"].as_u64() {
                session.session = id as u32;
            }
        }
        Ok(())
    }

    /// Asks the camera to send every event.
    pub async fn attach_events(&mut self) -> Result<(), DhipError> {
        let reply = self
            .request("eventManager.attach", json!({ "codes": ["All"] }))
            .await?;
        if reply["result"] != json!(true) {
            return Err(DhipError::Rejected("sending events", describe(&reply)));
        }
        Ok(())
    }

    /// Asks once and returns the answer, whatever it says.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, DhipError> {
        self.request(method, params).await
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<u32, DhipError> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let message = json!({
            "id": id,
            "session": self.session,
            "method": method,
            "params": params,
        });
        let payload = message.to_string();
        let frame = match self.wire {
            Wire::Dhip => encode(self.session, id, payload.as_bytes()),
            Wire::Dvrip => encode_dvrip(self.session, id, payload.as_bytes()),
        };
        self.stream.write_all(&frame).await?;
        Ok(id)
    }

    /// Reads until at least one message is complete.
    async fn read(&mut self) -> Result<Vec<(String, Value)>, DhipError> {
        let mut buffer = [0u8; 4096];
        loop {
            let read = self.stream.read(&mut buffer).await?;
            if read == 0 {
                return Err(DhipError::Io(std::io::ErrorKind::UnexpectedEof));
            }
            self.last_heard = Instant::now();
            let messages: Vec<_> = self
                .frames
                .push(&buffer[..read])?
                .iter()
                .filter_map(|message| {
                    let value = json_of(message)?;
                    Some((value.to_string(), value))
                })
                .collect();
            if !messages.is_empty() {
                return Ok(messages);
            }
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, DhipError> {
        let id = self.send(method, params).await?;
        let limit = self.timeouts.answer;
        let wait = async {
            loop {
                let mut answer = None;
                for (text, message) in self.read().await? {
                    // An answer has our number and, unlike an event, no
                    // method of its own.
                    if answer.is_none()
                        && message["id"] == json!(id)
                        && message.get("method").is_none()
                    {
                        answer = Some(message);
                    } else {
                        self.waiting.push_back((text, message));
                    }
                }
                if let Some(answer) = answer {
                    return Ok(answer);
                }
            }
        };
        tokio::time::timeout(limit, wait)
            .await
            .unwrap_or(Err(DhipError::Timeout))
    }

    /// Waits for what the camera sends next, keeping the connection
    /// alive meanwhile. Ends with an error when the connection is lost
    /// or the camera has gone quiet.
    pub async fn next(&mut self, deadline: Option<Instant>) -> Result<Step, DhipError> {
        loop {
            if !self.waiting.is_empty() {
                return Ok(Step::Messages(self.waiting.drain(..).collect()));
            }
            let silent_at = self.last_heard + self.timeouts.silence;
            let keepalive_at = self.keepalive_at;
            tokio::select! {
                messages = self.read() => return Ok(Step::Messages(messages?)),
                () = tokio::time::sleep_until(keepalive_at) => {
                    self.keepalive_at = Instant::now() + self.timeouts.keepalive;
                    // The answer comes back through `read`, like an event.
                    let seconds = self.timeouts.silence.as_secs().max(1);
                    self.send("global.keepAlive", json!({ "timeout": seconds, "action": true })).await?;
                }
                () = tokio::time::sleep_until(silent_at) => return Err(DhipError::Timeout),
                () = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => return Ok(Step::Deadline),
            }
        }
    }
}

/// Logs in over the app protocol and says what answered. For trying a
/// camera by hand; see [`crate::check`].
pub async fn check_login(
    host: &str,
    user: &str,
    password: &str,
    say: impl Fn(String),
) -> Result<Session, DhipError> {
    let timeouts = Timeouts {
        connect: Duration::from_secs(5),
        answer: Duration::from_secs(10),
        keepalive: Duration::from_secs(5),
        silence: Duration::from_secs(20),
    };
    let mut session = Session::connect(host, user, password, timeouts).await?;
    say(format!(
        "Logged in over the app protocol ({}).",
        session.wire()
    ));
    // Reading the model changes nothing on the camera.
    match session.call("magicBox.getDeviceType", json!({})).await {
        Ok(reply) => match reply["params"]["type"].as_str() {
            Some(model) => say(format!("The camera says it is a {model}.")),
            None => say(format!("Asked for the model, got: {reply}")),
        },
        Err(err) => say(format!("Asked for the model: {err}")),
    }
    Ok(session)
}

/// Says every event that arrives during `time`. Returns how many of them
/// counted as a person appearing.
pub async fn check_events(
    mut session: Session,
    time: Duration,
    say: impl Fn(String),
) -> Result<Option<u32>, DhipError> {
    let started = Instant::now();
    session.attach_events().await?;
    let mut persons = 0;
    loop {
        match session.next(Some(started + time)).await? {
            Step::Deadline => return Ok(Some(persons)),
            Step::Messages(messages) => {
                for (text, message) in messages {
                    let at = started.elapsed().as_secs();
                    for event in crate::Event::from_notification(&message) {
                        let counts = if event.is_person() {
                            persons += u32::from(event.action != "Stop");
                            "  <- counts as a person"
                        } else if event.is_motion() {
                            "  <- counts as motion"
                        } else {
                            ""
                        };
                        say(format!(
                            "[{at:>3} s] Event: {} {}{counts}",
                            event.code, event.action
                        ));
                        if counts.is_empty() {
                            say(format!("        {text}"));
                        }
                    }
                }
            }
        }
    }
}

/// The camera's own words for a refusal. Never contains what was sent.
fn describe(reply: &Value) -> String {
    let error = &reply["error"];
    match (error["code"].as_u64(), error["message"].as_str()) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (Some(code), None) => code.to_string(),
        (None, Some(message)) => message.to_owned(),
        (None, None) => "no reason given".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_has_the_header_the_camera_expects() {
        let frame = encode(0x1122_3344, 7, b"{}");
        assert_eq!(frame.len(), 34);
        assert_eq!(&frame[..8], b"\x20\0\0\0DHIP");
        assert_eq!(&frame[8..12], &[0x44, 0x33, 0x22, 0x11]);
        assert_eq!(&frame[12..16], &[7, 0, 0, 0]);
        assert_eq!(&frame[16..24], &[2, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&frame[24..32], &[2, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&frame[32..], b"{}");
    }

    /// A header as a camera sent it, from a comment in the Home
    /// Assistant integration: session, id 8, length 0x17b twice.
    #[test]
    fn reads_a_header_seen_on_a_real_camera() {
        let mut bytes =
            b"\x20\0\0\0DHIP\x8c\x2d\x96\x7b\x08\0\0\0\x7b\x01\0\0\0\0\0\0\x7b\x01\0\0\0\0\0\0"
                .to_vec();
        let body = format!("{{\"id\":8,\"pad\":\"{}\"}}", "x".repeat(0x17b - 17));
        assert_eq!(body.len(), 0x17b);
        bytes.extend_from_slice(body.as_bytes());
        let messages = Frames::default().push(&bytes).unwrap();
        assert_eq!(messages, [body.into_bytes()]);
    }

    #[test]
    fn messages_survive_any_cut() {
        let stream = [encode(1, 1, b"{\"a\":1}"), encode(1, 2, b"{\"b\":2}\n")].concat();
        for size in [1, 3, 31, 32, 33, stream.len()] {
            let mut frames = Frames::default();
            let mut messages = Vec::new();
            for chunk in stream.chunks(size) {
                messages.extend(frames.push(chunk).unwrap());
            }
            assert_eq!(
                messages,
                [b"{\"a\":1}".to_vec(), b"{\"b\":2}\n".to_vec()],
                "chunks of {size}"
            );
        }
    }

    #[test]
    fn a_message_in_pieces_is_put_together() {
        let whole = br#"{"method":"client.notifyEventStream","params":{}}"#;
        let (first, second) = whole.split_at(20);
        let piece = |part: &[u8]| {
            let mut frame = encode(9, 4, part);
            frame[24..28].copy_from_slice(&(whole.len() as u32).to_le_bytes());
            frame
        };
        let mut frames = Frames::default();
        assert!(frames.push(&piece(first)).unwrap().is_empty());
        assert_eq!(frames.push(&piece(second)).unwrap(), [whole.to_vec()]);
    }

    #[test]
    fn something_else_on_the_port_is_noticed_at_once() {
        assert!(matches!(
            Frames::default().push(b"HTTP/1.1 400 Bad Request\r\n"),
            Err(DhipError::NotDhip)
        ));
        assert!(matches!(
            Frames::default().push(b"\xb0\x00"),
            Err(DhipError::NotDhip)
        ));
        let mut huge = encode(0, 0, b"");
        huge[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            Frames::default().push(&huge),
            Err(DhipError::NotDhip)
        ));
    }

    #[test]
    fn json_is_read_even_with_data_after_it() {
        assert_eq!(json_of(b"{\"a\":1}\n\xff\xd8binary"), Some(json!({"a": 1})));
        assert_eq!(json_of(b"nonsense"), None);
    }

    #[test]
    fn a_dvrip_frame_has_the_header_the_camera_expects() {
        let frame = encode_dvrip(0x0422, 7, b"{}");
        assert_eq!(frame.len(), 34);
        assert_eq!(&frame[..4], &[0xf6, 0, 0, 0]);
        assert_eq!(&frame[4..8], &[2, 0, 0, 0]);
        assert_eq!(&frame[8..12], &[7, 0, 0, 0]);
        assert_eq!(&frame[16..20], &[2, 0, 0, 0]);
        assert_eq!(&frame[24..28], &[0x22, 0x04, 0, 0]);
        assert_eq!(&frame[32..], b"{}");
        let login = dvrip_login("admin&&AB");
        assert_eq!(&login[..8], &[0xa0, 0x05, 0, 0, 9, 0, 0, 0]);
        assert_eq!(&login[24..32], &DVRIP_LOGIN_TAIL);
        assert_eq!(&login[32..], b"admin&&AB");
    }

    fn header(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect()
    }

    /// Headers as the P5D-5F-PV sent them: the realm answer, the login
    /// answer (session 0x42c) and a JSON answer, `78` in the fourth byte.
    #[test]
    fn reads_dvrip_headers_seen_on_a_real_camera() {
        let mut frames = Frames::new(Wire::Dvrip);
        let body = b"Realm:Login to FAKE0001\r\nRandom:1234567890\r\n\r\n";
        let mut bytes = header("b000007833000000010e02000000000000000000010000000600f90000000002");
        bytes[4] = body.len() as u8;
        bytes.extend_from_slice(body);
        let [(_, answer)] = frames
            .push_with_headers(&bytes)
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            realm_and_random(&answer),
            Some(("Login to FAKE0001".into(), "1234567890".into()))
        );

        let mut bytes = header("b00000784100000000080200330000002c040000010000000600f90000000002");
        bytes.extend_from_slice(&[b'x'; 0x41]);
        let [(login, _)] = frames
            .push_with_headers(&bytes)
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(dvrip_login_outcome(&login).unwrap(), 0x042c);

        let json = br#"{"result":true,"params":{"type":"DH-P5D-5F-PV"},"id":2,"session":1068}"#;
        let mut bytes = header("f600007846000000020000000000000046000000000000002c04000000000000");
        bytes.extend_from_slice(json);
        assert_eq!(frames.push(&bytes).unwrap(), [json.to_vec()]);
    }

    #[test]
    fn a_long_dvrip_message_in_pieces_is_put_together() {
        let whole = br#"{"method":"client.notifyEventStream","params":{}}"#;
        let (first, second) = whole.split_at(20);
        let piece = |part: &[u8]| {
            let mut frame = encode_dvrip(9, 4, part);
            frame[16..20].copy_from_slice(&(whole.len() as u32).to_le_bytes());
            frame
        };
        let mut frames = Frames::new(Wire::Dvrip);
        assert!(frames.push(&piece(first)).unwrap().is_empty());
        assert_eq!(frames.push(&piece(second)).unwrap(), [whole.to_vec()]);
        assert!(matches!(
            Frames::new(Wire::Dvrip).push(b"HTTP/1.1 400"),
            Err(DhipError::NotDhip)
        ));
    }

    #[test]
    fn dvrip_login_answers_are_told_apart() {
        let mut answer = [0u8; HEADER_LEN];
        for (code, words) in [
            ([0x01, 0x00], "wrong password"),
            ([0x01, 0x01], "no such user"),
            ([0x01, 0x04], "locked"),
        ] {
            answer[8..10].copy_from_slice(&code);
            match dvrip_login_outcome(&answer) {
                Err(DhipError::Refused(reason)) => assert!(reason.contains(words), "{reason}"),
                other => panic!("{other:?}"),
            }
        }
        answer[8..10].copy_from_slice(&[0x01, 0x11]);
        assert!(matches!(
            dvrip_login_outcome(&answer),
            Err(DhipError::Rejected(..))
        ));
    }

    /// `6QNMIQGe` for "admin" is the value published widely for Dahua's
    /// old hash; the rest checked against Python's hashlib.
    #[test]
    fn dvrip_hashes_match_the_reference() {
        assert_eq!(old_digest("admin"), "6QNMIQGe");
        assert_eq!(old_digest("geheim-123"), "70nKlbh1");
        assert_eq!(
            dvrip_hash("admin", "geheim-123", "Login to FAKE0001", "1234567890"),
            "admin&&10299736850BB2AFB9BC3A6DC4D6DD6A6A453E665A4294569B25EEE43E7C7A91"
        );
    }

    /// Checked against Python's hashlib with the same inputs.
    #[test]
    fn password_hash_matches_the_reference() {
        assert_eq!(
            password_hash("admin", "geheim-123", "Login to FAKE0001", "1234567890"),
            "10299736850BB2AFB9BC3A6DC4D6DD6A"
        );
    }
}
