//! A camera's video as it comes over RTSP: login, frames, format. The
//! protocol is spoken by the `retina` crate, through a [`Relay`].

use std::num::NonZeroU32;
use std::time::Duration;

use futures_util::StreamExt;
use retina::client::{
    Credentials, Demuxed, PlayOptions, Session, SessionOptions, SetupOptions, TeardownPolicy,
};
use retina::codec::{CodecItem, FrameFormat, ParametersRef};
use tokio::time::timeout;
use url::Url;

use crate::certificates::KnownKey;
use crate::mp4::{Format, Frame};
use crate::relay::{Relay, Trouble};

const RTSP_PORT: u16 = 554;
/// The answers of a camera are a few kilobytes.
const MAX_ANSWER_BYTES: usize = 256 * 1024;
/// A jump of the camera's clock by more seconds than this is no pause.
const LONGEST_JUMP: i64 = 60;

/// Why there is no video, or no more.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Broken {
    /// Trying again could lock the account.
    #[error("the camera refuses the user name or password for video")]
    Refused,
    #[error("the camera stopped sending, or never began")]
    Silent,
    /// Somebody else may be posing as the camera.
    #[error("{0}")]
    Doubtful(Trouble),
    #[error("{0}")]
    Ended(String),
}

impl From<Trouble> for Broken {
    fn from(trouble: Trouble) -> Self {
        match trouble {
            Trouble::Stranger | Trouble::Unencrypted => Self::Doubtful(trouble),
            _ => Self::Ended(trouble.to_string()),
        }
    }
}

/// Where one camera's video is.
#[derive(Clone)]
pub struct VideoStream {
    /// Without a port.
    host: String,
    port: u16,
    user: String,
    password: String,
    known: Option<KnownKey>,
}

impl std::fmt::Debug for VideoStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoStream")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl VideoStream {
    /// `host` may carry the port of another protocol, which is dropped.
    pub fn new(host: &str, user: &str, password: &str) -> Self {
        let host = match host.rsplit_once(':') {
            Some((name, port)) if port.parse::<u16>().is_ok() => name,
            _ => host,
        };
        Self {
            host: host.to_owned(),
            port: RTSP_PORT,
            user: user.to_owned(),
            password: password.to_owned(),
            known: None,
        }
    }

    /// Only talks to the camera that `known` remembers.
    pub fn with_key(self, known: KnownKey) -> Self {
        Self {
            known: Some(known),
            ..self
        }
    }

    /// For tests: the pretend camera cannot have the usual port.
    #[doc(hidden)]
    pub fn with_port(self, port: u16) -> Self {
        Self { port, ..self }
    }

    /// Starts a channel's main (0) or sub stream (1). Channels count from 1.
    /// All steps together may take as long as `patience`, and so may each
    /// frame later on.
    pub(crate) async fn connect(
        &self,
        channel: u32,
        subtype: u8,
        patience: Duration,
    ) -> Result<Video, Broken> {
        let relay = Relay::open(format!("{}:{}", self.host, self.port), self.known.clone())
            .await
            .map_err(|err| Broken::Ended(format!("no port for the relay: {err}")))?;
        // Dahua's address.
        let url = format!(
            "rtsp://127.0.0.1:{}/cam/realmonitor?channel={channel}&subtype={subtype}",
            relay.port()
        );
        let url = Url::parse(&url).map_err(|err| Broken::Ended(err.to_string()))?;
        let begin = async {
            let options = SessionOptions::default()
                .creds(Some(Credentials {
                    username: self.user.clone(),
                    password: self.password.clone(),
                }))
                .user_agent("casita".to_owned())
                .max_message_size(MAX_ANSWER_BYTES)
                // Closing the connection is enough.
                .teardown(TeardownPolicy::Never);
            let mut session = Session::describe(url, options).await?;
            let find = |media| session.streams().iter().position(|s| s.media() == media);
            let sound = find("audio").map(|at| session.streams()[at].encoding_name().to_owned());
            let Some(stream) = find("video") else {
                return Ok(None);
            };
            // The format goes into the head of the MP4, not into the frames.
            let setup = SetupOptions::default().frame_format(FrameFormat::MP4);
            session.setup(stream, setup).await?;
            let playing = session.play(PlayOptions::default()).await?.demuxed()?;
            Ok(Some((playing, stream, sound)))
        };
        let begun = match timeout(patience, begin).await {
            Err(_) => Err(Broken::Silent),
            Ok(Err(err)) => Err(explain(&err)),
            Ok(Ok(None)) => Err(Broken::Ended("the camera offers no video there".into())),
            Ok(Ok(Some(begun))) => Ok(begun),
        };
        // The relay knows better than what its hanging up looked like.
        let (playing, stream, sound) =
            begun.map_err(|broken| relay.trouble().map_or(broken, Broken::from))?;
        Ok(Video {
            playing: Box::new(playing),
            stream,
            sound,
            format: None,
            last: None,
            patience,
            relay,
        })
    }
}

fn explain(err: &retina::Error) -> Broken {
    match err.status_code() {
        Some(401) => return Broken::Refused,
        // 200 is an answer that made no sense.
        Some(code) if code != 200 => {
            return Broken::Ended(format!("the camera answers {code} for this video"));
        }
        _ => {}
    }
    // What follows the first line says which bytes on which connection.
    let text = err.to_string();
    let text = text.lines().next().unwrap_or_default();
    Broken::Ended(text.chars().take(200).collect())
}

/// A stream that is running.
pub(crate) struct Video {
    playing: Box<Demuxed>,
    stream: usize,
    /// What the camera calls the sound that goes with it. Not fetched.
    pub sound: Option<String>,
    format: Option<Format>,
    /// When the frame before was shown.
    last: Option<i64>,
    patience: Duration,
    relay: Relay,
}

impl Video {
    /// The next frame, and its format if that is new; always with the
    /// first one.
    pub async fn next(&mut self) -> Result<(Option<Format>, Frame), Broken> {
        let frame = loop {
            let wait = async {
                loop {
                    match self.playing.next().await {
                        Some(Ok(CodecItem::VideoFrame(frame))) => return Ok(frame),
                        Some(Ok(_)) => {}
                        Some(Err(err)) => return Err(explain(&err)),
                        None => return Err(Broken::Ended("the camera ended the video".into())),
                    }
                }
            };
            let frame = match timeout(self.patience, wait).await {
                Ok(Ok(frame)) => frame,
                Ok(Err(broken)) => return Err(self.relay.trouble().map_or(broken, Broken::from)),
                Err(_) => return Err(Broken::Silent),
            };
            // Some cameras name the format only with a key frame.
            let known = self.playing.streams()[self.stream].parameters().is_some();
            if known || frame.is_random_access_point() {
                break frame;
            }
        };
        let (time, clock) = (frame.timestamp().elapsed(), frame.timestamp().clock_rate());
        let jump = i64::from(clock.get()) * LONGEST_JUMP;
        if self
            .last
            .replace(time)
            .is_some_and(|last| (time - last).abs() > jump)
        {
            return Err(Broken::Ended("the camera's clock jumped".into()));
        }
        let new = if self.format.is_none() || frame.has_new_parameters() {
            let format = self.read_format(clock).ok_or_else(|| {
                Broken::Ended("the camera sends a video format the hub cannot use".into())
            })?;
            (self.format.as_ref() != Some(&format)).then_some(format)
        } else {
            None
        };
        if new.is_some() {
            self.format.clone_from(&new);
        }
        let key = frame.is_random_access_point();
        let data = frame.into_data();
        Ok((new, Frame { data, time, key }))
    }

    fn read_format(&self, clock: NonZeroU32) -> Option<Format> {
        let Some(ParametersRef::Video(video)) = self.playing.streams()[self.stream].parameters()
        else {
            return None;
        };
        Format::new(video.mp4_sample_entry().build().ok()?, clock.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_does_not_show_and_another_port_is_dropped() {
        let stream = VideoStream::new("192.168.1.70:37777", "admin", "p@ss");
        assert_eq!((stream.host.as_str(), stream.port), ("192.168.1.70", 554));
        assert_eq!(VideoStream::new("cam.lan", "u", "p").host, "cam.lan");
        assert!(!format!("{stream:?}").contains("p@ss"));
    }
}
