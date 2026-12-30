//! A pretend camera's video port: RTSP with a digest login that is really
//! checked, and H.264 frames with nothing in them, 20 a second.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_camera::digest::{Challenge, field};
use hub_core::notify::base64url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// 704x480.
const FORMAT: &str = "Z2QAHqwsaoLA9puCgIKgAAADACAAAAMD0IAA,aO4xshsA";
const NONCE: &str = "8c2f";

#[derive(Debug, Clone)]
pub struct Manner {
    pub password: String,
    /// Ask for the password in readable form.
    pub basic: bool,
    /// Say nothing after the login.
    pub silent: bool,
    /// How many lenses there are.
    pub lenses: u32,
    /// Hang up after so many frames.
    pub frames: u32,
    /// Name the video's format in the key frames, not beforehand, and begin
    /// between two of them.
    pub format_in_frames: bool,
}

impl Default for Manner {
    fn default() -> Self {
        Self {
            password: String::new(),
            basic: false,
            silent: false,
            lenses: 2,
            frames: u32::MAX,
            format_in_frames: false,
        }
    }
}

#[derive(Debug, Default)]
pub struct Seen {
    /// `channel=1&subtype=0` and so on, one for each time it was started.
    pub asked: Vec<String>,
    /// Every login that was tried, as it came.
    pub logins: Vec<String>,
}

pub struct VideoPort {
    pub port: u16,
    pub seen: Arc<Mutex<Seen>>,
    pub manner: Arc<Mutex<Manner>>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
    server: JoinHandle<()>,
}

impl VideoPort {
    pub async fn open(manner: Manner) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let manner = Arc::new(Mutex::new(manner));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let connections = Arc::new(Mutex::new(Vec::new()));
        let (m, s, c) = (manner.clone(), seen.clone(), connections.clone());
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let manner = m.lock().unwrap().clone();
                let serve = serve(stream, manner, s.clone());
                c.lock().unwrap().push(tokio::spawn(async move {
                    let _ = serve.await;
                }));
            }
        });
        Self {
            port,
            seen,
            manner,
            connections,
            server,
        }
    }

    pub fn asked(&self, what: &str) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.asked.iter().filter(|asked| *asked == what).count()
    }

    /// Breaks off every connection there is.
    pub fn hang_up(&self) {
        for connection in self.connections.lock().unwrap().drain(..) {
            connection.abort();
        }
    }
}

impl Drop for VideoPort {
    fn drop(&mut self) {
        self.server.abort();
        self.hang_up();
    }
}

/// Reads one request. Whatever else comes in between is skipped.
async fn request(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut text = Vec::new();
    loop {
        let byte = stream.read_u8().await?;
        if text.is_empty() && byte == b'$' {
            stream.read_u8().await?;
            let mut packet = vec![0; stream.read_u16().await?.into()];
            stream.read_exact(&mut packet).await?;
            continue;
        }
        if text.is_empty() && byte == 0x16 {
            // TLS, which this one does not speak.
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        text.push(byte);
        if text.ends_with(b"\r\n\r\n") {
            return Ok(String::from_utf8(text).unwrap());
        }
    }
}

async fn serve(
    mut stream: TcpStream,
    manner: Manner,
    seen: Arc<Mutex<Seen>>,
) -> std::io::Result<()> {
    let challenge = format!("Digest realm=\"cam\", nonce=\"{NONCE}\"");
    loop {
        let text = request(&mut stream).await?;
        let header = |name: &str| {
            text.lines().find_map(|line| {
                let (key, value) = line.split_once(": ")?;
                key.eq_ignore_ascii_case(name).then(|| value.to_owned())
            })
        };
        let mut words = text.split(' ');
        let (method, url) = (words.next().unwrap(), words.next().unwrap());
        let login = header("Authorization");
        let right = login.as_ref().is_some_and(|login| {
            let expected = Challenge::parse(&challenge).unwrap();
            let expected = expected.answer("admin", &manner.password, method, url, "");
            !manner.basic && field(login, "response") == field(&expected, "response")
        });
        seen.lock().unwrap().logins.extend(login);
        let (mut status, mut more, mut body) = ("200 OK", String::new(), String::new());
        if !right {
            status = "401 Unauthorized";
            let ask = if manner.basic {
                "Basic realm=\"cam\""
            } else {
                &challenge
            };
            more = format!("WWW-Authenticate: {ask}\r\n");
        } else if method == "DESCRIBE" {
            let wanted = url.split_once('?').unwrap().1.to_owned();
            seen.lock().unwrap().asked.push(wanted.clone());
            let lens = wanted.strip_prefix("channel=").unwrap()[..1].parse::<u32>();
            if lens.unwrap() > manner.lenses {
                status = "404 Not Found";
            } else {
                let format = if manner.format_in_frames {
                    String::new()
                } else {
                    format!(";sprop-parameter-sets={FORMAT}")
                };
                body = format!(
                    "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n\
                     m=video 0 RTP/AVP 96\r\na=control:trackID=0\r\na=rtpmap:96 H264/90000\r\n\
                     a=fmtp:96 packetization-mode=1{format}\r\n\
                     m=audio 0 RTP/AVP 8\r\na=control:trackID=1\r\na=rtpmap:8 PCMA/8000\r\n"
                );
                more = "Content-Type: application/sdp\r\n".into();
            }
        } else if method == "SETUP" {
            more = "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\nSession: 1\r\n".into();
        } else if method == "PLAY" {
            more = "Session: 1\r\n".into();
        }
        let cseq = header("CSeq").unwrap();
        let length = body.len();
        let answer = format!(
            "RTSP/1.0 {status}\r\nCSeq: {cseq}\r\n{more}Content-Length: {length}\r\n\r\n{body}"
        );
        stream.write_all(answer.as_bytes()).await?;
        if right && method == "PLAY" {
            break;
        }
    }
    let (mut requests, mut frames) = stream.into_split();
    let deaf = async {
        // Whoever hangs up is not sent anything any more.
        let mut buffer = [0; 1024];
        while requests.read(&mut buffer).await? > 0 {}
        std::io::Result::Ok(())
    };
    let send = async {
        if manner.silent {
            std::future::pending::<()>().await;
        }
        let mut sequence = 7u16;
        for n in 0..manner.frames {
            // A key frame every fourth, of its own size.
            let n = n + u32::from(manner.format_in_frames);
            let key = n % 4 == 0;
            let mut frame = vec![n as u8 | 1; if key { 300 } else { 60 }];
            frame[..2].copy_from_slice(if key { &[0x65, 0x88] } else { &[0x41, 0x9a] });
            let mut parts = vec![frame];
            if key && manner.format_in_frames {
                let sets = FORMAT.split(',').map(|set| base64url::decode(set).unwrap());
                parts.splice(0..0, sets);
            }
            let last = parts.len() - 1;
            for (at, part) in parts.into_iter().enumerate() {
                let mut packet = vec![b'$', 0];
                packet.extend((part.len() as u16 + 12).to_be_bytes());
                packet.extend([0x80, if at == last { 0x80 | 96 } else { 96 }]);
                packet.extend(sequence.to_be_bytes());
                packet.extend((n * 4500 + 1000).to_be_bytes());
                packet.extend([0, 0, 0, 9]);
                packet.extend(part);
                frames.write_all(&packet).await?;
                sequence += 1;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    };
    tokio::select! {
        done = deaf => done,
        done = send => done,
    }
}
