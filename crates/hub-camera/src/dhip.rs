//! Dahua's own protocol, as the DMSS app speaks it on port 37777: JSON
//! requests and answers, each behind a 32-byte header that starts with
//! `20 00 00 00 "DHIP"`.
//!
//! Dahua publishes no description. This follows two open projects that
//! speak it: the Home Assistant Dahua integration's door-station client
//! (<https://github.com/rroller/dahua>, `vto.py`) and DahuaConsole
//! (<https://github.com/mcw0/DahuaConsole>).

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
/// No message the hub asks for comes near this.
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum DhipError {
    #[error("the camera cannot be reached: {0}")]
    Io(std::io::ErrorKind),
    #[error("the camera did not answer in time")]
    Timeout,
    #[error("what answers on this port is not the camera's app protocol (DHIP)")]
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

/// One message with its header.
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
    buffer: Vec<u8>,
    message: Vec<u8>,
}

impl Frames {
    /// Takes the next bytes and returns every message now complete.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, DhipError> {
        self.buffer.extend_from_slice(bytes);
        let mut messages = Vec::new();
        loop {
            if self.buffer.len() < HEADER_LEN {
                // Whatever has arrived must already look like a header.
                let seen = self.buffer.len().min(MAGIC.len());
                if self.buffer[..seen] != MAGIC[..seen] {
                    return Err(DhipError::NotDhip);
                }
                return Ok(messages);
            }
            if self.buffer[..8] != MAGIC {
                return Err(DhipError::NotDhip);
            }
            let number = |at: usize| {
                u32::from_le_bytes([
                    self.buffer[at],
                    self.buffer[at + 1],
                    self.buffer[at + 2],
                    self.buffer[at + 3],
                ]) as usize
            };
            let (piece, whole) = (number(16), number(24));
            if piece > MAX_MESSAGE_BYTES || whole > MAX_MESSAGE_BYTES {
                return Err(DhipError::NotDhip);
            }
            if self.buffer.len() < HEADER_LEN + piece {
                return Ok(messages);
            }
            self.message
                .extend_from_slice(&self.buffer[HEADER_LEN..HEADER_LEN + piece]);
            self.buffer.drain(..HEADER_LEN + piece);
            // A piece of nothing would never fill the message.
            if self.message.len() >= whole || piece == 0 {
                messages.push(std::mem::take(&mut self.message));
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
    /// app protocol's usual port is used.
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
        let stream = tokio::time::timeout(timeouts.connect, TcpStream::connect(address))
            .await
            .map_err(|_| DhipError::Timeout)??;
        let now = Instant::now();
        let mut session = Self {
            stream,
            frames: Frames::default(),
            session: 0,
            next_id: 1,
            waiting: VecDeque::new(),
            timeouts,
            last_heard: now,
            keepalive_at: now + timeouts.keepalive,
        };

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
        Ok(session)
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
        let frame = encode(self.session, id, message.to_string().as_bytes());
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

/// Logs in over the app protocol, subscribes to events and reports in
/// plain words what happens, for `seconds`. For trying a camera by hand.
pub async fn check(
    host: &str,
    user: &str,
    password: &str,
    seconds: u64,
    mut say: impl FnMut(String),
) -> Result<(), DhipError> {
    let timeouts = Timeouts {
        connect: Duration::from_secs(5),
        answer: Duration::from_secs(10),
        keepalive: Duration::from_secs(5),
        silence: Duration::from_secs(20),
    };
    let mut session = Session::connect(host, user, password, timeouts).await?;
    say("Logged in over the app protocol.".into());
    // Reading the model changes nothing on the camera.
    match session.call("magicBox.getDeviceType", json!({})).await {
        Ok(reply) => match reply["params"]["type"].as_str() {
            Some(model) => say(format!("The camera says it is a {model}.")),
            None => say(format!("Asked for the model, got: {reply}")),
        },
        Err(err) => say(format!("Asked for the model: {err}")),
    }
    session.attach_events().await?;
    say(format!(
        "Subscribed to events. Walk past the camera now; listening for {seconds} seconds."
    ));
    let end = Instant::now() + Duration::from_secs(seconds);
    let (mut events, mut persons) = (0u32, 0u32);
    loop {
        match session.next(Some(end)).await? {
            Step::Deadline => break,
            Step::Messages(messages) => {
                for (text, message) in messages {
                    for event in crate::Event::from_notification(&message) {
                        events += 1;
                        let counts = if event.is_person() {
                            persons += 1;
                            "  <- counts as a person"
                        } else if event.is_motion() {
                            "  <- counts as motion"
                        } else {
                            ""
                        };
                        say(format!("{} {}{counts}", event.code, event.action));
                        if counts.is_empty() {
                            say(format!("    {text}"));
                        }
                    }
                }
            }
        }
    }
    say(format!(
        "Done: {events} events, {persons} of them counted as a person."
    ));
    Ok(())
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

    /// Checked against Python's hashlib with the same inputs.
    #[test]
    fn password_hash_matches_the_reference() {
        assert_eq!(
            password_hash("admin", "geheim-123", "Login to FAKE0001", "1234567890"),
            "10299736850BB2AFB9BC3A6DC4D6DD6A"
        );
    }
}
