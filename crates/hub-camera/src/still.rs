//! A still picture cut from the camera's video, for cameras that hand out
//! none any other way. Decoding video is left to the `ffmpeg` program, run
//! once per picture. It gets the video from the hub and never talks to the
//! camera.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use tokio::time::timeout;

use crate::mp4::Packer;
use crate::video::VideoStream;

/// For decoding and encoding, and before that for connecting and waiting
/// for the next full frame.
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
    #[error("no picture from the video stream: {0}")]
    Failed(String),
}

/// `ffmpeg`, or the program in its place. It reads what comes from the
/// network, so it does not get the hub's environment, where all the
/// passwords are; only what is needed to find it.
fn ffmpeg(program: &str) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
}

/// Starts `ffmpeg`, to make a JPEG of the last of the `frames` in the MP4
/// file it will be given.
fn start(program: &str, frames: u32) -> Result<Child, StillError> {
    let filter = format!(
        "select='gte(n,{})',scale='min({MAX_WIDTH},iw)':-2",
        frames.saturating_sub(1)
    );
    ffmpeg(program)
        .args(["-hide_banner", "-loglevel", "error"])
        .args(["-f", "mp4", "-i", "pipe:0", "-frames:v", "1"])
        .args(["-vf", &filter, "-q:v", "4"])
        .args(["-f", "image2pipe", "-c:v", "mjpeg", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Also when the time runs out.
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => StillError::NotInstalled,
            kind => StillError::Start(kind),
        })
}

async fn cut(mut child: Child, file: Vec<u8>) -> Result<Vec<u8>, StillError> {
    let stdin = child.stdin.take();
    let feed = async move {
        if let Some(mut stdin) = stdin {
            // It may have seen enough before the end.
            let _ = stdin.write_all(&file).await;
        }
    };
    let run = async { tokio::join!(child.wait_with_output(), feed).0 };
    let output = timeout(LIMIT, run)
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
    Err(StillError::Failed(last.chars().take(200).collect()))
}

/// One JPEG of the last of the `frames` in an MP4 file.
pub(crate) async fn last_frame(
    program: &str,
    file: Vec<u8>,
    frames: u32,
) -> Result<Vec<u8>, StillError> {
    cut(start(program, frames)?, file).await
}

/// One JPEG of what the camera sees now, over a connection of its own.
pub(crate) async fn still(
    program: &str,
    video: &VideoStream,
    channel: u32,
) -> Result<Vec<u8>, StillError> {
    // First, so that nobody asks the camera in vain.
    let ffmpeg = start(program, 1)?;
    let fetch = async {
        let mut video = video.connect(channel, 0, LIMIT).await?;
        let mut packer = None;
        loop {
            let (format, frame) = video.next().await?;
            if let Some(format) = format {
                packer = Some((format.init(), Packer::new(&format)));
            }
            if let Some((init, packer)) = packer.as_mut().filter(|_| frame.key) {
                packer.push(frame);
                let piece = packer.finish().map(|piece| piece.bytes).unwrap_or_default();
                return Ok([&init[..], &piece].concat());
            }
        }
    };
    let file = timeout(LIMIT, fetch)
        .await
        .map_err(|_| StillError::Timeout)?
        .map_err(|broken: crate::video::Broken| StillError::Failed(broken.to_string()))?;
    cut(ffmpeg, file).await
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(matches!(
            last_frame("/nonexistent/ffmpeg", Vec::new(), 1).await,
            Err(StillError::NotInstalled)
        ));
    }
}
