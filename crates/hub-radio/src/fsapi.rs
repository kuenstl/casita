//! The radio's HTTP interface: `GET` and `SET` of named nodes, answered
//! with a few lines of XML.
//!
//! There is no official description. This follows the community one at
//! <https://github.com/flammy/fsapi/blob/master/FSAPI.md>.

use std::time::Duration;

use hub_core::body::LimitedBody;
use hub_core::command::{Source, WriteToken};

pub const POWER: &str = "netRemote.sys.power";
pub const MODE: &str = "netRemote.sys.mode";
pub const VALID_MODES: &str = "netRemote.sys.caps.validModes";
pub const VOLUME: &str = "netRemote.sys.audio.volume";
pub const VOLUME_STEPS: &str = "netRemote.sys.caps.volumeSteps";
pub const MUTE: &str = "netRemote.sys.audio.mute";
pub const NAV_STATE: &str = "netRemote.nav.state";
pub const SELECT_PRESET: &str = "netRemote.nav.action.selectPreset";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// An answer is a few lines of XML.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum FsError {
    /// Never carries the URL: the PIN is part of it.
    #[error("the radio cannot be reached: {0}")]
    Unreachable(#[source] reqwest::Error),
    #[error("the radio refuses the PIN")]
    WrongPin,
    #[error("the radio answered HTTP {0}")]
    Http(u16),
    /// `FS_NODE_BLOCKED`, `FS_FAIL` and the like.
    #[error("the radio answered {0}")]
    Status(String),
    #[error("the radio's answer cannot be read")]
    Malformed,
}

impl FsError {
    /// Whether trying again shortly can help: a radio that is just
    /// waking up blocks some nodes for a moment.
    pub fn is_passing(&self) -> bool {
        matches!(self, Self::Status(status) if status == "FS_NODE_BLOCKED" || status == "FS_FAIL" || status == "FS_TIMEOUT")
    }
}

/// One radio on the network.
#[derive(Debug, Clone)]
pub struct Radio {
    client: reqwest::Client,
    /// `http://<host>/fsapi`
    base: String,
    pin: String,
}

impl Radio {
    pub fn new(host: &str, pin: &str) -> Result<Self, FsError> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| FsError::Unreachable(err.without_url()))?;
        Ok(Self {
            client,
            base: format!("http://{host}/fsapi"),
            pin: pin.to_owned(),
        })
    }

    async fn request(&self, url: String) -> Result<String, FsError> {
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|err| FsError::Unreachable(err.without_url()))?;
        match response.status().as_u16() {
            200 => {}
            403 => return Err(FsError::WrongPin),
            other => return Err(FsError::Http(other)),
        }
        let mut body = LimitedBody::new(MAX_ANSWER_BYTES);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| FsError::Unreachable(err.without_url()))?
        {
            body.push(&chunk).map_err(|_| FsError::Malformed)?;
        }
        let body = body.into_text();
        match element(&body, "status") {
            Some("FS_OK") => Ok(body),
            Some(status) => Err(FsError::Status(status.to_owned())),
            None => Err(FsError::Malformed),
        }
    }

    /// Reads a node that holds a number.
    pub async fn get(&self, node: &str) -> Result<u32, FsError> {
        let body = self
            .request(format!("{}/GET/{node}?pin={}", self.base, self.pin))
            .await?;
        value(&body).ok_or(FsError::Malformed)
    }

    /// The modes the radio has: its number for each, and what it is.
    pub async fn modes(&self) -> Result<Vec<Mode>, FsError> {
        let body = self
            .request(format!(
                "{}/LIST_GET_NEXT/{VALID_MODES}/-1?pin={}&maxItems=50",
                self.base, self.pin
            ))
            .await?;
        let modes = modes(&body);
        if modes.is_empty() {
            return Err(FsError::Malformed);
        }
        Ok(modes)
    }

    /// Writes a node. Needs the proof that the hub may send commands.
    pub async fn set(&self, _token: &WriteToken, node: &str, value: u32) -> Result<(), FsError> {
        self.request(format!(
            "{}/SET/{node}?pin={}&value={value}",
            self.base, self.pin
        ))
        .await
        .map(|_| ())
    }
}

/// One of the radio's modes: internet radio, Spotify, DAB and so on. Which
/// number means which differs from radio to radio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mode {
    pub key: u32,
    /// The hub can switch to these.
    pub source: Option<Source>,
    pub selectable: bool,
    /// As the radio shows it, in the radio's language.
    pub label: String,
}

fn modes(xml: &str) -> Vec<Mode> {
    let field = |item: &str, name: &str| {
        let start = item.find(&format!("<field name=\"{name}\">"))?;
        let field = element(
            &item[start..].replacen(&format!(" name=\"{name}\""), "", 1),
            "field",
        )?
        .to_owned();
        let start = field.find('>')? + 1;
        let end = start + field[start..].find('<')?;
        Some(unescape(field[start..end].trim()))
    };
    xml.split("<item key=\"")
        .skip(1)
        .filter_map(|item| {
            let key = item[..item.find('"')?].parse().ok()?;
            let id = field(item, "id")?;
            Some(Mode {
                key,
                source: match id.to_ascii_lowercase().as_str() {
                    "ir" => Some(Source::InternetRadio),
                    "spotify" => Some(Source::Spotify),
                    _ => None,
                },
                selectable: field(item, "selectable").is_none_or(|flag| flag != "0"),
                label: field(item, "label").filter(|l| !l.is_empty()).unwrap_or(id),
            })
        })
        .collect()
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The text between `<name>` and `</name>`.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let start = xml.find(&format!("<{name}>"))? + name.len() + 2;
    let end = start + xml[start..].find(&format!("</{name}>"))?;
    Some(xml[start..end].trim())
}

/// The number in `<value><u8>1</u8></value>`, whatever its type tag.
fn value(xml: &str) -> Option<u32> {
    let inner = element(xml, "value")?;
    let start = inner.find('>')? + 1;
    let end = start + inner[start..].find('<')?;
    inner[start..end].trim().parse().ok()
}

/// A volume in percent as one of the radio's steps (0 to `steps - 1`).
pub fn volume_step(percent: u8, steps: u32) -> u32 {
    let top = steps.saturating_sub(1);
    (u32::from(percent.min(100)) * top + 50) / 100
}

/// One of the radio's volume steps in percent.
pub fn volume_percent(step: u32, steps: u32) -> u8 {
    let top = steps.saturating_sub(1).max(1);
    let percent = (step.min(top) * 100 + top / 2) / top;
    u8::try_from(percent).unwrap_or(100)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_list_of_modes() {
        // Shortened from a Hama radio (firmware ir-mmi-FS2026).
        let xml = r#"<fsapiResponse>
<status>FS_OK</status>
<item key="0">
<field name="id"><c8_array>IR</c8_array></field>
<field name="selectable"><u8>1</u8></field>
<field name="label"><c8_array>Internetradio</c8_array></field>
</item>
<item key="1">
<field name="id"><c8_array>Spotify</c8_array></field>
<field name="selectable"><u8>1</u8></field>
<field name="label"><c8_array>Spotify</c8_array></field>
</item>
<item key="2">
<field name="id"><c8_array>DMR</c8_array></field>
<field name="selectable"><u8>0</u8></field>
<field name="label"><c8_array>TV &amp; DMR</c8_array></field>
</item>
<listend/>
</fsapiResponse>"#;
        let mode = |key, source, selectable, label: &str| Mode {
            key,
            source,
            selectable,
            label: label.into(),
        };
        assert_eq!(
            modes(xml),
            [
                mode(0, Some(Source::InternetRadio), true, "Internetradio"),
                mode(1, Some(Source::Spotify), true, "Spotify"),
                mode(2, None, false, "TV & DMR"),
            ]
        );
        assert_eq!(modes("<item key=\"x"), []);
        assert_eq!(modes("<item key=\"1\"><field name=\"id\">"), []);
    }

    #[test]
    fn steps_map_onto_percent_and_back() {
        assert_eq!(volume_percent(12, 33), 38);
        assert_eq!(volume_percent(99, 33), 100);
        assert_eq!(volume_percent(0, 0), 0);
        for steps in [2, 21, 33, 101] {
            for step in 0..steps {
                assert_eq!(volume_step(volume_percent(step, steps), steps), step);
            }
        }
    }

    #[test]
    fn reads_status_and_value() {
        let xml =
            "<fsapiResponse>\n<status>FS_OK</status>\n<value><u8>1</u8></value>\n</fsapiResponse>";
        assert_eq!(element(xml, "status"), Some("FS_OK"));
        assert_eq!(value(xml), Some(1));
        let wide = "<fsapiResponse><status>FS_OK</status><value><u32>4294967295</u32></value></fsapiResponse>";
        assert_eq!(value(wide), Some(u32::MAX));
        // A SET is answered without a value.
        let set = "<fsapiResponse>\n<status>FS_OK</status>\n</fsapiResponse>";
        assert_eq!(element(set, "status"), Some("FS_OK"));
        assert_eq!(value(set), None);
        let text = "<fsapiResponse><status>FS_OK</status><value><c8_array>Kitchen</c8_array></value></fsapiResponse>";
        assert_eq!(value(text), None);
        assert_eq!(element("<html>", "status"), None);
    }

    #[test]
    fn percent_maps_onto_the_radios_steps() {
        // 21 steps: 0 to 20.
        assert_eq!(volume_step(0, 21), 0);
        assert_eq!(volume_step(100, 21), 20);
        assert_eq!(volume_step(50, 21), 10);
        assert_eq!(volume_step(4, 21), 1);
        assert_eq!(volume_step(2, 21), 0);
        assert_eq!(volume_step(100, 33), 32);
        assert_eq!(volume_step(100, 0), 0);
    }

    #[test]
    fn only_passing_refusals_are_worth_another_try() {
        assert!(FsError::Status("FS_NODE_BLOCKED".into()).is_passing());
        assert!(!FsError::Status("FS_NODE_DOES_NOT_EXIST".into()).is_passing());
        assert!(!FsError::WrongPin.is_passing());
    }
}
