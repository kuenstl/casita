//! A still picture cut from the camera's video stream (RTSP, port 554),
//! for cameras that hand out none any other way. Decoding video is left
//! to the `ffmpeg` program, run once per picture.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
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

/// `ffmpeg`, or the program in its place. It reads what comes from the
/// network, so it does not get the hub's environment, where all the
/// passwords are; only what is needed to find it.
pub(crate) fn ffmpeg(program: &str) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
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

    /// What makes a JPEG of the first frame that gets through `filter`.
    fn jpeg_arguments(filter: &str) -> Vec<String> {
        [
            "-frames:v",
            "1",
            "-vf",
            &format!("{filter}scale='min({MAX_WIDTH},iw)':-2"),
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
        let mut command = ffmpeg(&self.program);
        command
            // UDP loses packets on Wi-Fi, and a damaged frame is a grey one.
            .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
            .args(["-rtsp_transport", "tcp", "-i"])
            .arg(self.url(relay.port(), channel, 0))
            .args(Self::jpeg_arguments(""));
        let outcome = self.picture(command, Vec::new()).await;
        match (outcome, relay.trouble()) {
            (Err(StillError::Failed(_)), Some(trouble)) => Err(StillError::Failed(trouble)),
            (outcome, _) => outcome,
        }
    }

    /// One JPEG of the last of the `frames` in an MP4 file.
    pub(crate) async fn last_frame(
        &self,
        file: Vec<u8>,
        frames: u32,
    ) -> Result<Vec<u8>, StillError> {
        let last = format!("select='gte(n,{})',", frames.saturating_sub(1));
        let mut command = ffmpeg(&self.program);
        command
            .args(["-hide_banner", "-loglevel", "error"])
            .args(["-f", "mp4", "-i", "pipe:0"])
            .args(Self::jpeg_arguments(&last));
        self.picture(command, file).await
    }

    /// Runs `ffmpeg` on `input` and returns what it wrote.
    async fn picture(&self, mut command: Command, input: Vec<u8>) -> Result<Vec<u8>, StillError> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Also when the time runs out below.
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => StillError::NotInstalled,
                kind => StillError::Start(kind),
            })?;
        let stdin = child.stdin.take();
        let feed = async move {
            if let Some(mut stdin) = stdin {
                // It may have seen enough before the end.
                let _ = stdin.write_all(&input).await;
            }
        };
        let run = async { tokio::join!(child.wait_with_output(), feed).0 };
        let output = tokio::time::timeout(LIMIT, run)
            .await
            .map_err(|_| StillError::Timeout)?
            .map_err(|err| StillError::Start(err.kind()))?;
        if output.status.success() && !output.stdout.is_empty() {
            return Ok(output.stdout);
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
    async fn the_hubs_environment_stays_with_the_hub() {
        // Cargo sets this one for tests.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let output = ffmpeg("env").output().await.unwrap();
        let given = String::from_utf8(output.stdout).unwrap();
        assert!(!given.contains("CARGO_MANIFEST_DIR"), "{given}");
        assert!(given.contains("PATH="), "{given}");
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
