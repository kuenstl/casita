//! Remembers which key each camera encrypts with. Cameras sign their own
//! certificates, so nobody vouches for them; but the camera of today should
//! be the one of yesterday. The first key seen is believed.
//!
//! What is kept is the key and not the certificate, because a camera may
//! renew that, with new dates, and keep the key.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use sha2::{Digest, Sha256};
use tracing::{info, warn};

const HEAD: &str = "\
# The key each camera showed when the hub first saw it (SHA-256).
# After a camera was replaced or reset: remove its line and restart casita.
";

/// The keys, in a file. Clones share them.
#[derive(Debug, Clone)]
pub struct KnownKeys(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    file: PathBuf,
    /// By camera id.
    keys: Mutex<BTreeMap<String, String>>,
}

impl KnownKeys {
    /// Fails if there is a file that cannot be read: to go on without it
    /// would be to believe anyone.
    pub fn open(file: &Path) -> io::Result<Self> {
        let text = match std::fs::read_to_string(file) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
            text => text?,
        };
        let mut keys = BTreeMap::new();
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (camera, key) = line
                .split_once(char::is_whitespace)
                .map(|(camera, key)| (camera, key.trim()))
                .filter(|(_, key)| key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| {
                    let what = format!("not a camera and its key: {line:?}");
                    io::Error::new(io::ErrorKind::InvalidData, what)
                })?;
            keys.insert(camera.to_owned(), key.to_ascii_lowercase());
        }
        Ok(Self(Arc::new(Shared {
            file: file.to_owned(),
            keys: Mutex::new(keys),
        })))
    }

    /// For one camera, by the id in its entity ids.
    pub fn of(&self, camera: &str) -> KnownKey {
        KnownKey {
            all: self.clone(),
            camera: camera.to_owned(),
        }
    }
}

/// What is known about one camera.
#[derive(Debug, Clone)]
pub struct KnownKey {
    all: KnownKeys,
    camera: String,
}

impl KnownKey {
    /// Whether the camera has ever encrypted.
    pub(crate) fn exists(&self) -> bool {
        let keys = self.all.0.keys.lock();
        keys.unwrap_or_else(PoisonError::into_inner)
            .contains_key(&self.camera)
    }

    /// Whether this is the camera's certificate. The first one is.
    pub(crate) fn matches(&self, certificate: &[u8]) -> bool {
        let Some(key) = public_key(certificate) else {
            return false;
        };
        let key: String = Sha256::digest(key)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let shared = &self.all.0;
        let mut keys = shared.keys.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = keys.get(&self.camera) {
            return *known == key;
        }
        info!(camera = %self.camera, %key, "first contact: remembering the camera's key");
        keys.insert(self.camera.clone(), key);
        let lines = keys.iter().map(|(camera, key)| format!("{camera} {key}\n"));
        let text = HEAD.to_owned() + &lines.collect::<String>();
        let new = shared.file.with_extension("new");
        let saved = std::fs::write(&new, text).and_then(|()| std::fs::rename(&new, &shared.file));
        if let Err(err) = saved {
            // It still holds until the next start.
            warn!(file = %shared.file.display(), %err, "cannot save the camera's key");
        }
        true
    }
}

/// The part of a certificate that holds the key (`subjectPublicKeyInfo`,
/// RFC 5280).
fn public_key(certificate: &[u8]) -> Option<&[u8]> {
    /// `[0] EXPLICIT`, which only the version has.
    const VERSION: u8 = 0xa0;
    let (_, certificate, _) = field(certificate)?;
    let (_, mut content, _) = field(certificate)?;
    let (tag, _, rest) = field(content)?;
    if tag == VERSION {
        content = rest;
    }
    // Number, signature method, issuer, dates, subject.
    for _ in 0..5 {
        (_, _, content) = field(content)?;
    }
    let (_, _, rest) = field(content)?;
    Some(&content[..content.len() - rest.len()])
}

/// The first DER field: its tag, its content, and what follows it.
fn field(der: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let [tag, length, rest @ ..] = der else {
        return None;
    };
    let (length, rest) = match length {
        0..=0x7f => (usize::from(*length), rest),
        // The number of bytes that the length takes.
        0x81..=0x83 => {
            let (length, rest) = rest.split_at_checked(usize::from(length - 0x80))?;
            let length = length.iter().fold(0, |sum, b| sum << 8 | usize::from(*b));
            (length, rest)
        }
        _ => return None,
    };
    let (content, rest) = rest.split_at_checked(length)?;
    Some((*tag, content, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two certificates of one key, with other dates and names, and one of
    /// another; made with openssl for this test.
    const CERTIFICATES: [&[u8]; 3] = [
        include_bytes!("../tests/fixtures/first.der"),
        include_bytes!("../tests/fixtures/renewed.der"),
        include_bytes!("../tests/fixtures/other.der"),
    ];

    fn file(name: &str) -> PathBuf {
        let name = format!("casita-keys-{name}-{}", std::process::id());
        let file = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&file);
        file
    }

    #[test]
    fn a_renewed_certificate_is_the_same_camera_and_another_key_is_not() {
        let file = file("same");
        let [first, renewed, other] = CERTIFICATES;
        let keys = KnownKeys::open(&file).unwrap();
        let door = keys.of("door");
        assert!(!door.exists());
        assert!(door.matches(first) && door.exists());
        assert!(door.matches(renewed));
        assert!(!door.matches(other));
        assert!(!door.matches(b"no certificate"));
        // Another camera may have it.
        assert!(keys.of("garden").matches(other));

        // Also after a restart.
        let keys = KnownKeys::open(&file).unwrap();
        assert!(!keys.of("door").matches(other) && keys.of("door").matches(first));
        // As `openssl x509 -pubkey | openssl pkey -pubin -outform DER | sha256sum`.
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(include_str!("../tests/fixtures/first.sha256").trim()));
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_damaged_file_is_no_empty_file() {
        let file = file("damaged");
        std::fs::write(&file, "# mine\n\ndoor 12ab\n").unwrap();
        let err = KnownKeys::open(&file).unwrap_err().to_string();
        assert!(err.contains("door 12ab"), "{err}");
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn half_a_certificate_has_no_key() {
        let whole = CERTIFICATES[0];
        for end in 0..whole.len() {
            assert_eq!(public_key(&whole[..end]), None);
        }
    }
}
