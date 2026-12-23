//! A still picture cut from the camera's video stream (RTSP, port 554),
//! for cameras that hand out none any other way. Decoding video is left
//! to the `ffmpeg` program, run once per picture.

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::relay::Relay;

const RTSP_PORT: u16 = 554;
/// Connecting, waiting for the next full frame and encoding.
const LIMIT: Duration = Duration::from_secs(12);
/// Wide enough to recognise who it is, small enough to store and push.
const MAX_WIDTH: u32 = 1280;

#[derive(Debug, thiserror::Error)]
pub enum StillError {
    #[error("the ffmpeg program is not installed, so no picture can be cut from the video")]
    NotInstalled,
    #[error("ffmpeg could not be started: {0}")]
    Start(std::io::ErrorKind),
    #[error("no picture from the video stream in time")]
    Timeout,
    /// ffmpeg's own last words, with the password taken out.
    #[error("no picture from the video stream: {0}")]
    Failed(String),
}

/// Where one camera's video is.
#[derive(Clone)]
pub struct VideoStream {
    program: String,
    /// Without a port.
    host: String,
    user: String,
    password: String,
}

impl std::fmt::Debug for VideoStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoStream")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

/// For the user and password part of a URL.
fn escape(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

impl VideoStream {
    /// `host` may carry the port of another protocol, which is dropped.
    pub fn new(program: &str, host: &str, user: &str, password: &str) -> Self {
        let host = match host.rsplit_once(':') {
            Some((name, port)) if port.parse::<u16>().is_ok() => name,
            _ => host,
        };
        Self {
            program: program.to_owned(),
            host: host.to_owned(),
            user: user.to_owned(),
            password: password.to_owned(),
        }
    }

    pub(crate) fn program(&self) -> &str {
        &self.program
    }

    /// The way to the camera, for one run of `ffmpeg`.
    pub(crate) async fn relay(&self) -> std::io::Result<Relay> {
        Relay::open(format!("{}:{RTSP_PORT}", self.host)).await
    }

    /// Dahua's address for a channel's main (0) or sub stream (1), through
    /// the relay on `port`. Channels count from 1.
    pub(crate) fn url(&self, port: u16, channel: u32, subtype: u8) -> String {
        format!(
            "rtsp://{}:{}@127.0.0.1:{port}/cam/realmonitor?channel={channel}&subtype={subtype}",
            escape(&self.user),
            escape(&self.password),
        )
    }

    fn arguments(&self, port: u16, channel: u32) -> Vec<String> {
        [
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            // UDP loses packets on Wi-Fi, and a damaged frame is a grey one.
            "-rtsp_transport",
            "tcp",
            "-i",
            &self.url(port, channel, 0),
            "-frames:v",
            "1",
            "-vf",
            &format!("scale='min({MAX_WIDTH},iw)':-2"),
            "-q:v",
            "4",
            "-f",
            "image2pipe",
            "-c:v",
            "mjpeg",
            "pipe:1",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    pub(crate) fn without_secrets(&self, text: &str) -> String {
        let mut clean = text.replace(&escape(&self.password), "***");
        if !self.password.is_empty() {
            clean = clean.replace(&self.password, "***");
        }
        clean
    }

    /// One JPEG of what the camera sees now.
    pub async fn still(&self, channel: u32) -> Result<Vec<u8>, StillError> {
        let relay = self
            .relay()
            .await
            .map_err(|err| StillError::Start(err.kind()))?;
        let child = Command::new(&self.program)
            .args(self.arguments(relay.port(), channel))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Also when the time runs out below.
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => StillError::NotInstalled,
                kind => StillError::Start(kind),
            })?;
        let output = tokio::time::timeout(LIMIT, child.wait_with_output())
            .await
            .map_err(|_| StillError::Timeout)?
            .map_err(|err| StillError::Start(err.kind()))?;
        if output.status.success() && !output.stdout.is_empty() {
            return Ok(output.stdout);
        }
        if let Some(trouble) = relay.trouble() {
            return Err(StillError::Failed(trouble));
        }
        let said = String::from_utf8_lossy(&output.stderr);
        let last = said
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("ffmpeg gave no reason");
        let mut reason: String = self.without_secrets(last).chars().take(200).collect();
        if reason.is_empty() {
            reason.push_str("ffmpeg gave no reason");
        }
        Err(StillError::Failed(reason))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_is_dahuas_with_the_login_escaped() {
        let stream = VideoStream::new("ffmpeg", "192.168.1.70:37777", "admin", "p@ss/w:rd #1");
        assert_eq!(
            stream.url(4000, 2, 0),
            "rtsp://admin:p%40ss%2Fw%3Ard%20%231@127.0.0.1:4000/cam/realmonitor?channel=2&subtype=0"
        );
        let plain = VideoStream::new("ffmpeg", "cam.lan", "viewer", "abc");
        assert!(
            plain
                .url(4000, 1, 1)
                .starts_with("rtsp://viewer:abc@127.0.0.1:4000/")
        );
        assert!(plain.url(4000, 1, 1).ends_with("subtype=1"));
    }

    #[test]
    fn the_password_never_shows_in_what_is_reported() {
        let stream = VideoStream::new("ffmpeg", "h", "admin", "p@ss");
        let said = "rtsp://admin:p%40ss@h:554/x: 401 Unauthorized (p@ss)";
        let clean = stream.without_secrets(said);
        assert!(
            !clean.contains("p%40ss") && !clean.contains("p@ss"),
            "{clean}"
        );
        assert!(!format!("{stream:?}").contains("p@ss"));
    }

    #[tokio::test]
    async fn a_missing_program_is_said_plainly() {
        let stream = VideoStream::new("/nonexistent/ffmpeg", "h", "u", "p");
        assert!(matches!(
            stream.still(1).await,
            Err(StillError::NotInstalled)
        ));
    }
}
