//! The camera's event stream: an HTTP answer that never ends, cut into
//! parts by a boundary line, one event per part:
//!
//! ```text
//! --myboundary
//! Content-Type: text/plain
//! Content-Length: 39
//!
//! Code=VideoMotion;action=Start;index=0
//! ```
//!
//! Some events carry `;data={...}` as JSON over several lines. Between
//! events the camera sends a part that only says `Heartbeat`.

use serde_json::Value;

/// A part that grows beyond this is given up on.
const MAX_PART_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub code: String,
    /// `Start`, `Stop` or `Pulse` (something that has no duration).
    pub action: String,
    pub index: u32,
    pub data: Option<Value>,
}

impl Event {
    /// Reads `Code=X;action=Start;index=0[;data={...}]`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (head, data) = match text.find(";data=") {
            Some(at) => (&text[..at], Some(&text[at + 6..])),
            None => (text, None),
        };
        let field = |name: &str| {
            head.split(';')
                .find_map(|part| part.trim().strip_prefix(name)?.strip_prefix('='))
        };
        Some(Self {
            code: field("Code")?.trim().to_owned(),
            action: field("action")?.trim().to_owned(),
            index: field("index")
                .and_then(|index| index.trim().parse().ok())
                .unwrap_or(0),
            data: data.and_then(|json| serde_json::from_str(json.trim()).ok()),
        })
    }

    /// The events in a `client.notifyEventStream` message of the app
    /// protocol, which carries the same fields as JSON.
    pub fn from_notification(message: &Value) -> Vec<Self> {
        if message["method"] != "client.notifyEventStream" {
            return Vec::new();
        }
        let events = message["params"]["eventList"].as_array();
        events
            .into_iter()
            .flatten()
            .filter_map(|event| {
                Some(Self {
                    code: event["Code"].as_str()?.to_owned(),
                    action: event["Action"].as_str()?.to_owned(),
                    index: event["Index"].as_u64().unwrap_or(0) as u32,
                    data: event.get("Data").filter(|data| !data.is_null()).cloned(),
                })
            })
            .collect()
    }

    pub fn is_motion(&self) -> bool {
        self.code == "VideoMotion"
    }

    /// Whether the camera says it sees a person: its own "smart motion"
    /// for humans, or a tripwire or area rule set off by a human.
    pub fn is_person(&self) -> bool {
        match self.code.as_str() {
            "SmartMotionHuman" => true,
            "CrossLineDetection" | "CrossRegionDetection" => {
                let object = |data: &Value| {
                    data.get("Object")?
                        .get("ObjectType")?
                        .as_str()
                        .map(str::to_owned)
                };
                self.data
                    .as_ref()
                    .and_then(object)
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("human"))
            }
            _ => false,
        }
    }
}

/// Cuts the stream into parts as the bytes arrive.
#[derive(Debug)]
pub struct EventParser {
    boundary: Vec<u8>,
    buffer: Vec<u8>,
}

impl EventParser {
    /// `boundary` as named in the answer's `Content-Type`, without dashes.
    pub fn new(boundary: &str) -> Self {
        Self {
            boundary: format!("--{boundary}").into_bytes(),
            buffer: Vec::new(),
        }
    }

    /// The boundary named in a `Content-Type` header, or the one Dahua
    /// cameras use when it names none.
    pub fn boundary_of(content_type: &str) -> String {
        content_type
            .split(';')
            .find_map(|part| part.trim().strip_prefix("boundary="))
            .map_or_else(
                || "myboundary".to_owned(),
                |b| b.trim_matches('"').to_owned(),
            )
    }

    /// Takes the next bytes and returns the text of every part that is
    /// now complete, heartbeats included.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(bytes);
        let mut parts = Vec::new();
        while let Some(part) = self.pop() {
            parts.push(part);
        }
        if self.buffer.len() > MAX_PART_BYTES {
            self.buffer.clear();
        }
        parts
    }

    fn pop(&mut self) -> Option<String> {
        let start = find(&self.buffer, &self.boundary, 0)?;
        let after_boundary = start + self.boundary.len();
        let next = find(&self.buffer, &self.boundary, after_boundary);
        let limit = next.unwrap_or(self.buffer.len());

        // Headers end at an empty line, somewhere before the next part.
        let headers_end = find(&self.buffer[..limit], b"\r\n\r\n", after_boundary)
            .map(|at| (at, 4))
            .or_else(|| find(&self.buffer[..limit], b"\n\n", after_boundary).map(|at| (at, 2)));
        let (body_start, length) = match headers_end {
            Some((at, gap)) => {
                let headers =
                    String::from_utf8_lossy(&self.buffer[after_boundary..at]).to_ascii_lowercase();
                let length = headers.lines().find_map(|line| {
                    line.trim()
                        .strip_prefix("content-length:")?
                        .trim()
                        .parse::<usize>()
                        .ok()
                });
                (at + gap, length)
            }
            // No empty line: wait for it, unless the next part is already
            // here, in which case this one is whatever it is.
            None if next.is_some() => (after_boundary, None),
            None => return None,
        };

        // The length is whatever the camera wrote, up to `usize::MAX`.
        let announced_end = length
            .and_then(|length| body_start.checked_add(length))
            .filter(|end| *end <= limit);
        let end = match (announced_end, next) {
            // The length says the part is complete: no need to wait for
            // the next boundary, which may be a heartbeat away.
            (Some(end), _) => end,
            (_, Some(next)) => next,
            _ => return None,
        };
        let text = String::from_utf8_lossy(&self.buffer[body_start..end])
            .trim()
            .to_owned();
        self.buffer.drain(..end);
        Some(text)
    }
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from > haystack.len() || needle.is_empty() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn part(body: &str) -> String {
        format!(
            "--myboundary\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}\r\n\r\n",
            body.len()
        )
    }

    #[test]
    fn reads_plain_events() {
        let event = Event::parse("Code=VideoMotion;action=Start;index=0").unwrap();
        assert_eq!(
            (event.code.as_str(), event.action.as_str(), event.index),
            ("VideoMotion", "Start", 0)
        );
        assert!(event.is_motion() && !event.is_person());
        assert!(
            Event::parse("Code=SmartMotionHuman;action=Stop;index=0")
                .unwrap()
                .is_person()
        );
        assert_eq!(Event::parse("Heartbeat"), None);
        assert_eq!(Event::parse(""), None);
    }

    #[test]
    fn reads_data_over_several_lines() {
        let text = "Code=CrossRegionDetection;action=Start;index=0;data={\n   \"Class\" : \"Normal\",\n   \"Object\" : {\n      \"ObjectType\" : \"Human\"\n   }\n}";
        let event = Event::parse(text).unwrap();
        assert_eq!(
            event.data.as_ref().unwrap()["Object"]["ObjectType"],
            json!("Human")
        );
        assert!(event.is_person());
        let car = Event::parse(
            "Code=CrossLineDetection;action=Start;index=0;data={\"Object\":{\"ObjectType\":\"Vehicle\"}}",
        )
        .unwrap();
        assert!(!car.is_person());
        // Data that is no JSON does not lose the event.
        let odd = Event::parse("Code=VideoMotion;action=Start;index=0;data={oops").unwrap();
        assert_eq!(odd.data, None);
        assert!(odd.is_motion());
    }

    /// The shape is from a message quoted in the Home Assistant
    /// integration's source.
    #[test]
    fn reads_events_of_the_app_protocol() {
        let message = json!({
            "id": 8,
            "method": "client.notifyEventStream",
            "params": { "SID": 513, "eventList": [
                { "Action": "Start", "Code": "CrossRegionDetection", "Index": 0,
                  "Data": { "Object": { "ObjectType": "Human" } } },
                { "Action": "State", "Code": "VideoMotionInfo", "Index": 0, "Data": [{ "Id": 0 }] },
                { "Action": "Pulse", "Code": "IntelliFrame" },
            ]},
            "session": 1722306858
        });
        let events = Event::from_notification(&message);
        assert_eq!(events.len(), 3);
        assert!(events[0].is_person());
        assert!(!events[1].is_person() && !events[1].is_motion());
        assert_eq!(
            (events[2].action.as_str(), events[2].index, &events[2].data),
            ("Pulse", 0, &None)
        );
        assert!(Event::from_notification(&json!({"id": 3, "result": true})).is_empty());
    }

    #[test]
    fn cuts_the_stream_wherever_the_chunks_fall() {
        let stream = [
            part("Code=VideoMotion;action=Start;index=0"),
            part("Heartbeat"),
            part("Code=SmartMotionHuman;action=Start;index=0;data={\n \"a\" : 1\n}"),
        ]
        .concat();
        let expected = [
            "Code=VideoMotion;action=Start;index=0",
            "Heartbeat",
            "Code=SmartMotionHuman;action=Start;index=0;data={\n \"a\" : 1\n}",
        ];
        for size in [1, 2, 7, 64, stream.len()] {
            let mut parser = EventParser::new("myboundary");
            let parts: Vec<String> = stream
                .as_bytes()
                .chunks(size)
                .flat_map(|chunk| parser.push(chunk))
                .collect();
            assert_eq!(parts, expected, "chunks of {size}");
        }
    }

    #[test]
    fn a_part_with_a_length_does_not_wait_for_the_next() {
        let mut parser = EventParser::new("myboundary");
        let parts = parser.push(part("Code=VideoMotion;action=Start;index=0").as_bytes());
        assert_eq!(parts, ["Code=VideoMotion;action=Start;index=0"]);
    }

    #[test]
    fn parts_without_a_length_end_at_the_next_boundary() {
        let mut parser = EventParser::new("b");
        assert!(parser.push(b"--b\r\nContent-Type: text/plain\r\n\r\nCode=VideoMotion;action=Stop;index=0\r\n").is_empty());
        assert_eq!(
            parser.push(b"--b\r\n"),
            ["Code=VideoMotion;action=Stop;index=0"]
        );
    }

    #[test]
    fn an_absurd_length_is_survived() {
        let mut parser = EventParser::new("b");
        let huge = format!("--b\r\nContent-Length: {}\r\n\r\nx\r\n", usize::MAX);
        assert!(parser.push(huge.as_bytes()).is_empty());
        // The next boundary ends the part, and the stream goes on.
        assert_eq!(
            parser.push(b"--b\r\nContent-Length: 2\r\n\r\nok\r\n"),
            ["x", "ok"]
        );
    }

    #[test]
    fn finds_the_boundary_name() {
        assert_eq!(
            EventParser::boundary_of("multipart/x-mixed-replace; boundary=myboundary"),
            "myboundary"
        );
        assert_eq!(
            EventParser::boundary_of("multipart/x-mixed-replace;boundary=\"x-1\""),
            "x-1"
        );
        assert_eq!(EventParser::boundary_of("text/plain"), "myboundary");
    }

    #[test]
    fn endless_garbage_does_not_grow_the_buffer_forever() {
        let mut parser = EventParser::new("myboundary");
        for _ in 0..40 {
            assert!(parser.push(&[b'x'; 16 * 1024]).is_empty());
        }
        assert!(parser.buffer.len() <= MAX_PART_BYTES);
    }
}
