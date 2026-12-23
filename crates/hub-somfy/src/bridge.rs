//! The bridge's two interfaces, as its firmware source (v2.4.7) has them.
//!
//! - HTTP, port 8081: `GET /shades` lists every shade, `GET /shadeCommand`
//!   presses a button or sets a target. There is no login on this port,
//!   whatever is set under "security" on the bridge.
//! - WebSocket, port 8080: text frames `42[<event>,<json>]`. The event name
//!   has no quotes, so a frame as a whole is not JSON.

use std::time::Duration;

use hub_core::body::LimitedBody;
use hub_core::command::WriteToken;
use serde_json::Value;

use crate::shade::Shade;

/// Short enough that the bridge's silence is reported before the command
/// router gives up waiting (5 s).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);

/// The full list of the 32 shades a bridge can have is well below this.
pub(crate) const MAX_ANSWER_BYTES: usize = 256 * 1024;

/// What identifies the hub's shades to a motor. With both, anyone could
/// build a remote for it, so neither goes into a recording.
const SECRET_FIELDS: [&str; 3] = ["remoteAddress", "lastRollingCode", "linkedRemotes"];

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("the Somfy bridge cannot be reached: {0}")]
    Unreachable(#[source] reqwest::Error),
    #[error("the Somfy bridge answered HTTP {0}")]
    Http(u16),
    /// The bridge's own words.
    #[error("the Somfy bridge refused: {0}")]
    Refused(String),
    #[error("the Somfy bridge's answer cannot be read: {0}")]
    Malformed(String),
}

/// What can be asked of a shade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Up,
    Down,
    /// Stops a moving shade, but sends one at rest to its favourite
    /// position.
    My,
    /// A position as the bridge counts it.
    Target(u8),
}

impl Press {
    pub fn query(self, shade_id: u8) -> String {
        let what = match self {
            Self::Up => "command=up".to_owned(),
            Self::Down => "command=down".to_owned(),
            Self::My => "command=my".to_owned(),
            Self::Target(position) => format!("target={}", position.min(100)),
        };
        format!("shadeId={shade_id}&{what}")
    }
}

/// The bridge's answer to `/shades`.
#[derive(Debug, Default)]
pub struct ShadeList {
    pub shades: Vec<Shade>,
    /// Shades that exist but could not be read, with the reason.
    pub unreadable: Vec<(u8, String)>,
    /// What came in, without the secret fields.
    pub raw: Value,
}

impl ShadeList {
    pub fn parse(body: &str) -> Result<Self, String> {
        let mut raw: Value = serde_json::from_str(body).map_err(|err| err.to_string())?;
        let items = raw.as_array_mut().ok_or("not a list of shades")?;
        let mut list = Self::default();
        for item in items {
            redact(item);
            let id = shade_id(item).ok_or("a shade without an id")?;
            match Shade::deserialize_from(item) {
                Ok(shade) => list.shades.push(shade),
                Err(err) => list.unreadable.push((id, err)),
            }
        }
        list.raw = raw;
        Ok(list)
    }
}

impl Shade {
    fn deserialize_from(value: &Value) -> Result<Self, String> {
        serde_json::from_value(value.clone()).map_err(|err| err.to_string())
    }
}

fn shade_id(value: &Value) -> Option<u8> {
    value.get("shadeId")?.as_u64()?.try_into().ok()
}

fn redact(shade: &mut Value) {
    if let Some(fields) = shade.as_object_mut() {
        fields.retain(|name, _| !SECRET_FIELDS.contains(&name.as_str()));
    }
}

/// Something the bridge pushed that concerns a shade.
#[derive(Debug, PartialEq)]
pub enum Event {
    Shade(Shade),
    Removed(u8),
}

/// A pushed frame, taken apart.
#[derive(Debug, PartialEq)]
pub struct Frame<'a> {
    pub event: &'a str,
    /// Without the secret fields.
    pub raw: Value,
    pub parsed: Result<Event, String>,
}

/// Parses one text frame. `None` for everything the hub does not use: the
/// greeting, Wi-Fi strength, groups, rooms, pressed buttons, firmware news.
pub fn parse_frame(text: &str) -> Option<Frame<'_>> {
    let (event, payload) = text
        .trim()
        .strip_prefix("42[")?
        .strip_suffix(']')?
        .split_once(',')?;
    if !matches!(event, "shadeState" | "shadeAdded" | "shadeRemoved") {
        return None;
    }
    let mut raw: Value = match serde_json::from_str(payload) {
        Ok(raw) => raw,
        Err(err) => {
            return Some(Frame {
                event,
                raw: Value::Null,
                parsed: Err(err.to_string()),
            });
        }
    };
    redact(&mut raw);
    let parsed = if event == "shadeRemoved" {
        shade_id(&raw)
            .map(Event::Removed)
            .ok_or_else(|| "no shade id".to_owned())
    } else {
        Shade::deserialize_from(&raw).map(Event::Shade)
    };
    Some(Frame { event, raw, parsed })
}

/// The HTTP side of one bridge.
#[derive(Debug, Clone)]
pub struct Bridge {
    client: reqwest::Client,
    /// `http://<host>:<port>`
    base: String,
}

impl Bridge {
    pub fn new(host: &str, port: u16) -> Result<Self, BridgeError> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            // The bridge serves one connection at a time, so none is kept
            // open. It also rules out a command being sent a second time
            // because a kept connection turned out to be dead.
            .pool_max_idle_per_host(0)
            .build()
            .map_err(BridgeError::Unreachable)?;
        Ok(Self {
            client,
            base: format!("http://{host}:{port}"),
        })
    }

    async fn get(&self, path: &str) -> Result<String, BridgeError> {
        let mut response = self
            .client
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .map_err(BridgeError::Unreachable)?;
        let status = response.status().as_u16();
        let mut body = LimitedBody::new(MAX_ANSWER_BYTES);
        while let Some(chunk) = response.chunk().await.map_err(BridgeError::Unreachable)? {
            body.push(&chunk)
                .map_err(|_| BridgeError::Malformed("far too long".into()))?;
        }
        let body = body.into_text();
        if status == 200 {
            return Ok(body);
        }
        // Errors come as HTTP 500 with {"status":"ERROR","desc":"..."}.
        let reason = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|body| Some(body.get("desc")?.as_str()?.to_owned()));
        Err(match reason {
            Some(reason) => BridgeError::Refused(reason),
            None => BridgeError::Http(status),
        })
    }

    pub async fn shades(&self) -> Result<ShadeList, BridgeError> {
        ShadeList::parse(&self.get("/shades").await?).map_err(BridgeError::Malformed)
    }

    /// Presses a button. Needs the proof that the hub may send commands.
    ///
    /// Sent once: a repeated "My" moves a shade that has already stopped.
    /// The answer describes the shade but is not used: the firmware puts
    /// the "flip commands" setting into its `flipPosition`.
    pub async fn press(
        &self,
        _token: &WriteToken,
        shade_id: u8,
        press: Press,
    ) -> Result<(), BridgeError> {
        self.get(&format!("/shadeCommand?{}", press.query(shade_id)))
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENTS: &str = include_str!("../tests/fixtures/events.txt");
    const SHADES: &str = include_str!("../tests/fixtures/shades.json");

    #[test]
    fn frames_are_taken_apart() {
        let frames: Vec<_> = EVENTS
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(parse_frame)
            .collect();
        let events: Vec<_> = frames.iter().map(|frame| frame.event).collect();
        assert_eq!(
            events,
            ["shadeState", "shadeState", "shadeAdded", "shadeRemoved"]
        );
        let Ok(Event::Shade(shade)) = &frames[0].parsed else {
            panic!("{:?}", frames[0]);
        };
        assert_eq!((shade.id, shade.name.as_str()), (1, "Living room"));
        assert!(shade.is_moving());
        // The firmware escapes slashes, and names may hold any character.
        let Ok(Event::Shade(shade)) = &frames[1].parsed else {
            panic!("{:?}", frames[1]);
        };
        assert_eq!(shade.name, "Terrace, south/west [2]");
        assert_eq!(frames[3].parsed, Ok(Event::Removed(3)));
    }

    #[test]
    fn broken_frames_are_reported_not_applied() {
        let cut = r#"42[shadeState,{"shadeId":1,"name":"Liv]"#;
        assert!(parse_frame(cut).unwrap().parsed.is_err());
        assert!(
            parse_frame(r#"42[shadeState,{"shadeId":1}]"#)
                .unwrap()
                .parsed
                .is_err()
        );
        assert!(parse_frame("42[shadeRemoved,{}]").unwrap().parsed.is_err());
        for ignored in ["Connected", "", "42[", "42[]", "42[shadeState]", "2"] {
            assert_eq!(parse_frame(ignored), None, "{ignored}");
        }
    }

    #[test]
    fn list_is_read_and_one_bad_shade_does_not_hide_the_others() {
        let list = ShadeList::parse(SHADES).unwrap();
        assert_eq!(list.shades.len(), 3);
        assert!(list.unreadable.is_empty());

        let mut shades: Value = serde_json::from_str(SHADES).unwrap();
        shades[0]["position"] = Value::from(200);
        let list = ShadeList::parse(&shades.to_string()).unwrap();
        assert_eq!(list.shades.len(), 2);
        assert_eq!(list.unreadable[0].0, 1);

        assert!(ShadeList::parse("[]").unwrap().shades.is_empty());
        for bad in ["", "{}", "[{}]", r#"[{"shadeId":1"#] {
            assert!(ShadeList::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn what_a_remote_could_be_cloned_from_is_not_kept() {
        let list = ShadeList::parse(SHADES).unwrap().raw.to_string();
        let frame = EVENTS
            .lines()
            .find_map(parse_frame)
            .unwrap()
            .raw
            .to_string();
        for secret in SECRET_FIELDS {
            assert!(SHADES.contains(secret), "fixture lacks {secret}");
            assert!(!list.contains(secret) && !frame.contains(secret));
        }
    }

    #[test]
    fn presses_become_queries() {
        assert_eq!(Press::Up.query(1), "shadeId=1&command=up");
        assert_eq!(Press::Down.query(1), "shadeId=1&command=down");
        assert_eq!(Press::My.query(12), "shadeId=12&command=my");
        assert_eq!(Press::Target(70).query(2), "shadeId=2&target=70");
        // Above 100 the firmware would take it for a "My" press.
        assert_eq!(Press::Target(255).query(2), "shadeId=2&target=100");
    }
}
