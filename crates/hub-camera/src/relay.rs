//! Puts TLS between `ffmpeg` and the camera's video port.
//!
//! Dahua cameras with "RTSP over TLS" switched on (the P5D-5F-PV) reset
//! every plain connection to port 554. `ffmpeg` speaks TLS, but then asks
//! for `rtsps://...`, and such a request the camera never answers: inside
//! the TLS connection it wants plain `rtsp://`. So `ffmpeg` talks plain
//! RTSP to a port on this machine, and the relay passes it on.

use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{
    CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, ClientConfig, DigitallySignedStruct, SignatureScheme};

/// For connecting, and again for the TLS handshake.
const PATIENCE: Duration = Duration::from_secs(4);

/// A port on this machine that leads to a camera's video port, until it is
/// dropped.
#[derive(Debug)]
pub struct Relay {
    port: u16,
    task: JoinHandle<()>,
    trouble: Arc<Mutex<Option<String>>>,
}

impl Relay {
    /// `address` is the camera's, with port.
    pub async fn open(address: String) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let trouble = Arc::new(Mutex::new(None));
        let report = Arc::clone(&trouble);
        let task = tokio::spawn(async move {
            // One at a time: each run of ffmpeg has its own relay.
            while let Ok((client, _)) = listener.accept().await {
                if let Err(err) = pass_on(client, &address).await {
                    *report.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(format!("the camera's video port cannot be reached: {err}"));
                }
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

    /// Why the camera could not be reached. `ffmpeg` does not know: it only
    /// sees its connection to the relay close.
    pub fn trouble(&self) -> Option<String> {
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

/// Fails only when the camera cannot be reached. How a connection ends
/// later is for `ffmpeg` to judge.
async fn pass_on(mut client: TcpStream, address: &str) -> io::Result<()> {
    let camera = connect(address).await?;
    let name = ServerName::IpAddress(Ipv4Addr::LOCALHOST.into());
    let handshake = TlsConnector::from(tls_config()?).connect(name, camera);
    if let Ok(Ok(mut camera)) = timeout(PATIENCE, handshake).await {
        let _ = copy_bidirectional(&mut client, &mut camera).await;
    } else {
        // No TLS there: an ordinary RTSP port, which needs a new connection.
        let mut camera = connect(address).await?;
        let _ = copy_bidirectional(&mut client, &mut camera).await;
    }
    Ok(())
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
/// them. This is no worse than plain RTSP, the only alternative: the
/// password itself is never sent, only a digest of it.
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
