//! Shelly's digest authentication for RPC frames (SHA-256, qop `auth`).

use std::hash::{BuildHasher, Hasher, RandomState};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Shelly devices have exactly one user.
pub const USERNAME: &str = "admin";
const ALGORITHM: &str = "SHA-256";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("unreadable auth challenge")]
    BadChallenge,
    #[error("unsupported auth algorithm {0:?}")]
    UnsupportedAlgorithm(String),
}

pub fn sha256_hex(input: &str) -> String {
    Sha256::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn ha1(realm: &str, password: &str) -> String {
    sha256_hex(&format!("{USERNAME}:{realm}:{password}"))
}

/// `SHA256(HA1:nonce:nc:cnonce:auth:HA2)`; over WebSocket Shelly fixes HA2
/// to the hash of `dummy_method:dummy_uri`. `nc` and `cnonce` go in exactly
/// as they are written in the `auth` object.
pub fn response(ha1: &str, nonce: &str, nc: &str, cnonce: &str) -> String {
    let ha2 = sha256_hex("dummy_method:dummy_uri");
    sha256_hex(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"))
}

/// A client nonce; the docs ask for a random number. Not a secret, so the
/// per-process random seed of the standard hasher is enough and saves a
/// dependency.
pub fn random_cnonce() -> u32 {
    RandomState::new().build_hasher().finish() as u32
}

/// The challenge a device puts in the `message` of a 401 error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub realm: String,
    /// As it goes into the hash.
    pub nonce: String,
    /// Firmware before 2.0.0 sends a numeric nonce and expects it back as one.
    pub nonce_is_number: bool,
    /// Only firmware before 2.0.0 sends a nonce count.
    pub legacy_nc: Option<u64>,
    /// The previous nonce expired; the credentials themselves were fine.
    pub stale: bool,
}

impl Challenge {
    /// Parses the JSON text found in `error.message`.
    pub fn parse(message: &str) -> Result<Self, AuthError> {
        let value: Value = serde_json::from_str(message).map_err(|_| AuthError::BadChallenge)?;
        let text = |key: &str| match value.get(key) {
            Some(Value::String(text)) => Some(text.clone()),
            Some(Value::Number(number)) => Some(number.to_string()),
            _ => None,
        };
        let algorithm = text("algorithm").unwrap_or_else(|| ALGORITHM.to_owned());
        if algorithm != ALGORITHM {
            return Err(AuthError::UnsupportedAlgorithm(algorithm));
        }
        Ok(Self {
            realm: text("realm").ok_or(AuthError::BadChallenge)?,
            nonce: text("nonce").ok_or(AuthError::BadChallenge)?,
            nonce_is_number: value.get("nonce").is_some_and(Value::is_number),
            // Some devices (Wall Display) send the count as a string.
            legacy_nc: text("nc").and_then(|nc| nc.parse().ok()),
            stale: value.get("stale").and_then(Value::as_bool) == Some(true),
        })
    }
}

/// How the nonce count is written.
#[derive(Debug, Clone, Copy)]
enum Counter {
    /// Firmware 2.0.0+: eight hex digits, checked by the device to be
    /// strictly increasing per nonce.
    Hex(u32),
    /// Older firmware announces a count in the challenge and does not track
    /// it; it is sent back as the plain number it came as.
    Legacy(u64),
}

/// Credentials for one connection, derived from a challenge.
#[derive(Debug, Clone)]
pub struct Session {
    realm: String,
    ha1: String,
    nonce: String,
    nonce_is_number: bool,
    counter: Counter,
}

impl Session {
    pub fn new(password: &str, challenge: Challenge) -> Self {
        Self {
            ha1: ha1(&challenge.realm, password),
            realm: challenge.realm,
            nonce_is_number: challenge.nonce_is_number,
            nonce: challenge.nonce,
            counter: challenge.legacy_nc.map_or(Counter::Hex(1), Counter::Legacy),
        }
    }

    /// The `auth` object for the next request; counts `nc` up.
    pub fn next(&mut self, cnonce: u32) -> Value {
        let (nc_text, nc) = match &mut self.counter {
            Counter::Hex(count) => {
                let text = format!("{count:08x}");
                *count = count.wrapping_add(1);
                (text.clone(), json!(text))
            }
            Counter::Legacy(count) => {
                let now = *count;
                *count += 1;
                (now.to_string(), json!(now))
            }
        };
        let nonce = match self.nonce.parse::<u64>() {
            Ok(number) if self.nonce_is_number => json!(number),
            _ => json!(self.nonce),
        };
        json!({
            "realm": self.realm,
            "username": USERNAME,
            "nonce": nonce,
            "cnonce": cnonce,
            "nc": nc,
            "response": response(&self.ha1, &self.nonce, &nc_text, &cnonce.to_string()),
            "algorithm": ALGORITHM,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: &str = include_str!("../tests/fixtures/auth_challenge.json");
    /// The challenge format documented for firmware 2.0.0 and later.
    const MODERN: &str = r#"{"auth_type": "digest", "nonce": "AAAAAABnQmFzZTY0Tm9uY2U=", "realm": "shellypro4pm-f008d1d8b8b8", "algorithm": "SHA-256"}"#;

    fn legacy() -> Challenge {
        let frame: Value = serde_json::from_str(FRAME).unwrap();
        Challenge::parse(frame["error"]["message"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn parses_a_recorded_legacy_challenge() {
        assert_eq!(
            legacy(),
            Challenge {
                realm: "shellyplus2pm-485519992590".into(),
                nonce: "1725185413".into(),
                nonce_is_number: true,
                legacy_nc: Some(1),
                stale: false,
            }
        );
    }

    #[test]
    fn parses_a_modern_challenge() {
        let challenge = Challenge::parse(MODERN).unwrap();
        assert_eq!(challenge.nonce, "AAAAAABnQmFzZTY0Tm9uY2U=");
        assert!(!challenge.nonce_is_number && !challenge.stale);
        assert_eq!(challenge.legacy_nc, None);

        let stale = MODERN.replace("\"realm\"", "\"stale\": true, \"realm\"");
        assert!(Challenge::parse(&stale).unwrap().stale);
    }

    #[test]
    fn reads_string_counts_and_rejects_bad_input() {
        let parsed = Challenge::parse(r#"{"nonce":"123","nc":"3","realm":"r"}"#).unwrap();
        assert_eq!(parsed.legacy_nc, Some(3));
        assert!(!parsed.nonce_is_number);
        assert_eq!(Challenge::parse("nope"), Err(AuthError::BadChallenge));
        assert_eq!(
            Challenge::parse(r#"{"nonce":1}"#),
            Err(AuthError::BadChallenge)
        );
        assert_eq!(
            Challenge::parse(r#"{"nonce":1,"realm":"r","algorithm":"MD5"}"#),
            Err(AuthError::UnsupportedAlgorithm("MD5".into()))
        );
    }

    /// Expected hashes computed independently with Python's hashlib.
    #[test]
    fn modern_session_sends_hex_counts() {
        let mut session = Session::new("secret", Challenge::parse(MODERN).unwrap());
        assert_eq!(
            session.next(42),
            json!({
                "realm": "shellypro4pm-f008d1d8b8b8",
                "username": "admin",
                "nonce": "AAAAAABnQmFzZTY0Tm9uY2U=",
                "cnonce": 42,
                "nc": "00000001",
                "response": "9b91eb435c7a008268e2b7b4f51c4b75a7da665f5ce60bb5ceb5df3b03bb71a4",
                "algorithm": "SHA-256",
            })
        );
        let mut tenth = Value::Null;
        for _ in 2..=10 {
            tenth = session.next(42);
        }
        assert_eq!(tenth["nc"], "0000000a");
        assert_eq!(
            tenth["response"],
            "c64b6e3c284049a72043e5aedb8423a80dcfe1913240c55747394710dbeab815"
        );
    }

    #[test]
    fn legacy_session_echoes_numbers() {
        assert_eq!(
            ha1("shellyplus2pm-485519992590", "secret"),
            "b6fe425071f1df8d59732befd22be6f665b7014ab89fef1a2bfdfb2d38a287e8"
        );
        let mut session = Session::new("secret", legacy());
        let first = session.next(313273957);
        assert_eq!(
            first,
            json!({
                "realm": "shellyplus2pm-485519992590",
                "username": "admin",
                "nonce": 1725185413,
                "cnonce": 313273957,
                "nc": 1,
                "response": "2c5eac6a6200f652a68b00d88c7190291be7282fcbd095677baeb7893652a021",
                "algorithm": "SHA-256",
            })
        );
        let second = session.next(313273957);
        assert_eq!(second["nc"], 2);
        assert_ne!(second["response"], first["response"]);
    }

    #[test]
    fn cnonces_differ() {
        let seen: std::collections::HashSet<u32> = (0..8).map(|_| random_cnonce()).collect();
        assert!(seen.len() > 1);
    }
}
