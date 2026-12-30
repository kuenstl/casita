//! Puts TLS between the hub's RTSP client and the camera's video port.
//!
//! Dahua cameras with "RTSP over TLS" switched on (the P5D-5F-PV) reset
//! every plain connection to port 554. Inside the TLS connection they want
//! plain `rtsp://` requests, and `retina` speaks no TLS. So it talks plain
//! RTSP to a port on this machine, and the relay passes it on.
//!
//! It also keeps the password from being sent readably: `retina` does that
//! for any camera that asks (HTTP "Basic"), and whoever poses as the camera
//! would ask. And it notices when somebody else answers in the camera's
//! place, see [`crate::certificates`].

use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, split};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{
    CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, ClientConfig, DigitallySignedStruct, SignatureScheme};

use crate::certificates::KnownKey;

/// For connecting, and again for the TLS handshake.
const PATIENCE: Duration = Duration::from_secs(4);
/// Many times what a camera sends. Nobody who poses as one gets to fill the
/// memory with a frame that never ends before the hub gives up on it.
const MAX_BYTES_PER_SECOND: usize = 8 * 1024 * 1024;

/// A port on this machine that leads to a camera's video port, until it is
/// dropped.
#[derive(Debug)]
pub struct Relay {
    port: u16,
    task: JoinHandle<()>,
    trouble: Arc<Mutex<Option<Trouble>>>,
}

impl Relay {
    /// `address` is the camera's, with port. With `known`, it has to be the
    /// same camera each time.
    pub async fn open(address: String, known: Option<KnownKey>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let trouble = Arc::new(Mutex::new(None));
        let report = Arc::clone(&trouble);
        let task = tokio::spawn(async move {
            // One at a time: each connection has its own relay.
            while let Ok((mut client, _)) = listener.accept().await {
                if let Err(trouble) = pass_on(&mut client, &address, known.as_ref()).await {
                    *report.lock().unwrap_or_else(PoisonError::into_inner) = Some(trouble);
                }
                // Not before the trouble is there to be read.
                drop(client);
            }
        });
        Ok(Self {
            port,
            task,
            trouble,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Why the camera could not be reached or was not given the password.
    /// The client does not know: it only sees its connection to the relay
    /// close.
    pub fn trouble(&self) -> Option<Trouble> {
        self.trouble
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn connect(address: &str) -> io::Result<TcpStream> {
    timeout(PATIENCE, TcpStream::connect(address))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Trouble {
    #[error("the camera's video port cannot be reached: {0}")]
    Unreachable(String),
    /// Somebody else, or a camera that was reset or replaced.
    #[error(
        "the camera's video port shows another key than before; nothing was sent to it \
         (if you replaced or reset the camera, remove its line from camera-keys and restart)"
    )]
    Stranger,
    /// What somebody would do who has no key to show.
    #[error(
        "the camera's video port used to encrypt and does not now; nothing was sent to it \
         (if you switched that off, remove its line from camera-keys and restart)"
    )]
    Unencrypted,
    #[error(
        "the camera's video port asks for the password in readable form; \
         it was not sent (switch the camera to digest login)"
    )]
    Readable,
}

impl From<io::Error> for Trouble {
    fn from(err: io::Error) -> Self {
        Self::Unreachable(err.to_string())
    }
}

/// Looks for a login other than digest in what `retina` sends. That is
/// `Authorization: Basic ...` or `Authorization: Digest ...`; it is on our
/// side, so there is no need to expect tricks in the spelling.
#[derive(Debug, Default)]
struct LoginGuard {
    /// How much of [`Self::NAME`] the last bytes were.
    matched: usize,
}

impl LoginGuard {
    const NAME: &[u8] = b"authorization:";

    /// Whether `bytes`, which follow on those before, may be sent.
    fn allows(&mut self, bytes: &[u8]) -> bool {
        for byte in bytes {
            let byte = byte.to_ascii_lowercase();
            if self.matched == Self::NAME.len() {
                match byte {
                    b' ' => continue,
                    b'd' => self.matched = 0,
                    _ => return false,
                }
            } else if byte == Self::NAME[self.matched] {
                self.matched += 1;
            } else {
                self.matched = usize::from(byte == Self::NAME[0]);
            }
        }
        true
    }
}

/// Passes on both directions until both have ended or one breaks. How a
/// connection ends is for the client to judge; only a readable password is
/// an error.
async fn exchange(
    client: &mut TcpStream,
    camera: impl AsyncRead + AsyncWrite,
) -> Result<(), Trouble> {
    let (mut from_client, mut to_client) = client.split();
    let (mut from_camera, mut to_camera) = split(camera);
    let up = async {
        let mut guard = LoginGuard::default();
        let mut buffer = [0u8; 4096];
        loop {
            let read = from_client.read(&mut buffer).await?;
            if read == 0 {
                to_camera.shutdown().await?;
                return Ok(());
            }
            if !guard.allows(&buffer[..read]) {
                return Err(Trouble::Readable);
            }
            to_camera.write_all(&buffer[..read]).await?;
            to_camera.flush().await?;
        }
    };
    let down = async {
        let mut buffer = vec![0u8; 64 * 1024];
        let (mut second, mut passed) = (Instant::now(), 0);
        loop {
            let read = from_camera.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            to_client.write_all(&buffer[..read]).await?;
            passed += read;
            if passed >= MAX_BYTES_PER_SECOND {
                sleep_until(second + Duration::from_secs(1)).await;
            }
            if second.elapsed() >= Duration::from_secs(1) {
                (second, passed) = (Instant::now(), 0);
            }
        }
        to_client.shutdown().await?;
        Ok(())
    };
    match tokio::try_join!(up, down) {
        Ok(_) | Err(Trouble::Unreachable(_)) => Ok(()),
        Err(trouble) => Err(trouble),
    }
}

/// Fails when the camera cannot be reached, is another one or wants a
/// readable password.
async fn pass_on(
    client: &mut TcpStream,
    address: &str,
    known: Option<&KnownKey>,
) -> Result<(), Trouble> {
    let camera = connect(address).await?;
    let name = ServerName::IpAddress(Ipv4Addr::LOCALHOST.into());
    let handshake = TlsConnector::from(tls_config()?).connect(name, camera);
    if let Ok(Ok(camera)) = timeout(PATIENCE, handshake).await {
        let shown = camera.get_ref().1.peer_certificates();
        let shown = shown.and_then(|chain| chain.first());
        if known.is_some_and(|known| !shown.is_some_and(|shown| known.matches(shown))) {
            return Err(Trouble::Stranger);
        }
        exchange(client, camera).await
    } else if known.is_some_and(KnownKey::exists) {
        Err(Trouble::Unencrypted)
    } else {
        // No TLS there: an ordinary RTSP port, which needs a new connection.
        exchange(client, connect(address).await?).await
    }
}

fn tls_config() -> io::Result<Arc<ClientConfig>> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
    // The name is made up; the camera need not hear it.
    config.enable_sni = false;
    Ok(Arc::new(config))
}

/// Cameras sign their own certificates, so there is nobody to vouch for
/// them; whether it is the one from last time is checked after the handshake. This is no worse than plain RTSP, the only alternative: the
/// password itself is never sent, only a digest of it (see [`LoginGuard`]).
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_digest_login_may_pass() {
        let allows = |text: &str, chunk: usize| {
            let mut guard = LoginGuard::default();
            text.as_bytes().chunks(chunk).all(|part| guard.allows(part))
        };
        let request =
            |login: &str| format!("DESCRIBE rtsp://c/a RTSP/1.0\r\nCSeq: 2\r\n{login}\r\n");
        for chunk in [1, 7, 4096] {
            for good in [
                "",
                "Authorization: Digest username=\"basic\"\r\n",
                "X-A: authorizatio\r\n",
            ] {
                assert!(allows(&request(good), chunk), "{good} in {chunk}");
            }
            for bad in [
                "Authorization: Basic YTpi\r\n",
                "authorization:basic YTpi\r\n",
                "Authorization: Digest x\r\nAuthorization: Basic YTpi\r\n",
                "Authorization: Bearer x\r\n",
            ] {
                assert!(!allows(&request(bad), chunk), "{bad} in {chunk}");
            }
        }
    }
}
