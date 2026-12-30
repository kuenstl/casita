//! The relay between ffmpeg and a camera's video port.

use std::sync::Arc;
use std::time::Duration;

use hub_camera::relay::Relay;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

/// Made for this test only, signed by itself and long expired, as a
/// camera's may be.
const CERTIFICATE: &str = "\
    308201873082012da00302010202147f63877c20330e57125a26ae8b39d44b683a5835300a06082a8648ce3d04\
    030230193117301506035504030c0e70726574656e642063616d657261301e170d323631323233323230343030\
    5a170d3236313232343232303430305a30193117301506035504030c0e70726574656e642063616d6572613059\
    301306072a8648ce3d020106082a8648ce3d03010703420004c538369cb47959ab33002f313cab35acd837b2fc\
    64e629b4dad54170a932124e4cb84c55f04aa2bc76650df1546b21911f7d67e14369c843d9edd2256b76a826a3\
    533051301d0603551d0e0416041472b9b82fc0282a82e95ea6ca0c7ef69d60091534301f0603551d2304183016\
    801472b9b82fc0282a82e95ea6ca0c7ef69d60091534300f0603551d130101ff040530030101ff300a06082a86\
    48ce3d040302034800304502207295c99e1b304ca4f019d9da01cf8c87b9e548c0c1c25fd9271624f493c41a57\
    0221009a2758240a0c4f39957ef15366429a44a790d79bbfe568975db1ae871c257f42";
const KEY: &str = "\
    308187020100301306072a8648ce3d020106082a8648ce3d030107046d306b0201010420b27d2f4eda97af76b9\
    c3617376ff11a5103a446675b7a7d4f41dc50cab56eaaca14403420004c538369cb47959ab33002f313cab35ac\
    d837b2fc64e629b4dad54170a932124e4cb84c55f04aa2bc76650df1546b21911f7d67e14369c843d9edd2256b\
    76a826";

fn bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
        .collect()
}

/// Answers one question.
async fn answer(mut stream: impl AsyncRead + AsyncWrite + Unpin) {
    let mut asked = [0u8; 7];
    stream.read_exact(&mut asked).await.unwrap();
    assert_eq!(&asked, b"OPTIONS");
    stream.write_all(b"RTSP/1.0 200 OK").await.unwrap();
    stream.shutdown().await.unwrap();
}

async fn ask(relay: &Relay) -> String {
    let mut client = TcpStream::connect(("127.0.0.1", relay.port()))
        .await
        .unwrap();
    let mut said = String::new();
    let talk = async {
        client.write_all(b"OPTIONS").await?;
        client.read_to_string(&mut said).await
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), talk)
        .await
        .expect("the relay does not hang");
    said
}

#[tokio::test]
async fn a_camera_that_wants_tls_gets_it() {
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        // As the P5D-5F-PV: nothing newer.
        .with_protocol_versions(&[&tokio_rustls::rustls::version::TLS12])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(bytes(CERTIFICATE))],
            PrivatePkcs8KeyDer::from(bytes(KEY)).into(),
        )
        .unwrap();
    let camera = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = Relay::open(camera.local_addr().unwrap().to_string())
        .await
        .unwrap();
    let serve = async {
        let (stream, _) = camera.accept().await.unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        answer(acceptor.accept(stream).await.unwrap()).await;
    };
    let ((), said) = tokio::join!(serve, ask(&relay));
    assert_eq!(said, "RTSP/1.0 200 OK");
    assert_eq!(relay.trouble(), None);
}

#[tokio::test]
async fn a_camera_without_tls_is_spoken_to_plainly() {
    let camera = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = Relay::open(camera.local_addr().unwrap().to_string())
        .await
        .unwrap();
    let serve = async {
        // It cannot make sense of the first connection and drops it.
        let (mut stream, _) = camera.accept().await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 0x16);
        drop(stream);
        let (stream, _) = camera.accept().await.unwrap();
        answer(stream).await;
    };
    let ((), said) = tokio::join!(serve, ask(&relay));
    assert_eq!(said, "RTSP/1.0 200 OK");
    assert_eq!(relay.trouble(), None);
}

#[tokio::test]
async fn a_camera_that_is_away_is_reported() {
    let camera = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = camera.local_addr().unwrap().to_string();
    drop(camera);
    let relay = Relay::open(address).await.unwrap();
    assert_eq!(ask(&relay).await, "");
    let trouble = relay.trouble().expect("a reason");
    assert!(trouble.contains("cannot be reached"), "{trouble}");
}

/// Whoever poses as the camera could otherwise simply ask for it.
#[tokio::test]
async fn a_readable_password_is_not_passed_on() {
    let camera = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = Relay::open(camera.local_addr().unwrap().to_string())
        .await
        .unwrap();
    let serve = async {
        let (stream, _) = camera.accept().await.unwrap();
        drop(stream);
        let (mut stream, _) = camera.accept().await.unwrap();
        let mut asked = [0u8; 7];
        stream.read_exact(&mut asked).await.unwrap();
        stream
            .write_all(b"RTSP/1.0 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"c\"\r\n\r\n")
            .await
            .unwrap();
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest).await;
        String::from_utf8(rest).unwrap()
    };
    let talk = async {
        let mut client = TcpStream::connect(("127.0.0.1", relay.port()))
            .await
            .unwrap();
        client.write_all(b"OPTIONS").await.unwrap();
        let mut refusal = [0u8; 64];
        client.read_exact(&mut refusal).await.unwrap();
        // As ffmpeg answers it: "admin:secret".
        client
            .write_all(b"OPTIONS a RTSP/1.0\r\nAuthorization: Basic YWRtaW46c2VjcmV0\r\n\r\n")
            .await
            .unwrap();
        // The relay hangs up.
        let mut rest = Vec::new();
        let _ = client.read_to_end(&mut rest).await;
    };
    let both = async { tokio::join!(serve, talk) };
    let (heard, ()) = tokio::time::timeout(Duration::from_secs(5), both)
        .await
        .expect("the relay does not hang");
    assert!(!heard.contains("YWRt"), "{heard}");
    let trouble = relay.trouble().expect("a reason");
    assert!(trouble.contains("readable"), "{trouble}");
}
