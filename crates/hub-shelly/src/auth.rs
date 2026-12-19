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

/// `SHA256(HA1:nonce:nc:cnonce:auth:HA2)`; Shelly fixes HA2 to the hash of
/// `dummy_method:dummy_uri`.
pub fn response(ha1: &str, nonce: &str, nc: u64, cnonce: &str) -> String {
    let ha2 = sha256_hex("dummy_method:dummy_uri");
    sha256_hex(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"))
}

/// A unique client nonce. Not a secret, so the per-process random seed of
/// the standard hasher is enough and saves a dependency.
pub fn random_cnonce() -> String {
    let word = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", word(), word())
}

/// The challenge a device puts in the `message` of a 401 error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub realm: String,
    pub nonce: String,
    pub nc: u64,
}

impl Challenge {
    /// Parses the JSON text found in `error.message`. Devices send `nonce`
    /// as a number and some send `nc` as a string, so both forms are read.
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
            nc: text("nc").and_then(|nc| nc.parse().ok()).unwrap_or(1),
        })
    }
}

/// Credentials for one connection, derived from a challenge.
#[derive(Debug, Clone)]
pub struct Session {
    realm: String,
    ha1: String,
    nonce: String,
    nc: u64,
}

impl Session {
    pub fn new(password: &str, challenge: Challenge) -> Self {
        Self {
            ha1: ha1(&challenge.realm, password),
            realm: challenge.realm,
            nonce: challenge.nonce,
            nc: challenge.nc,
        }
    }

    /// The `auth` object for the next request; counts `nc` up.
    pub fn next(&mut self, cnonce: &str) -> Value {
        let auth = json!({
            "realm": self.realm,
            "username": USERNAME,
            "nonce": self.nonce.parse::<u64>().map_or_else(|_| json!(self.nonce), |n| json!(n)),
            "nc": self.nc,
            "cnonce": cnonce,
            "response": response(&self.ha1, &self.nonce, self.nc, cnonce),
            "algorithm": ALGORITHM,
        });
        self.nc += 1;
        auth
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: &str = include_str!("../tests/fixtures/auth_challenge.json");

    fn challenge() -> Challenge {
        let frame: Value = serde_json::from_str(FRAME).unwrap();
        Challenge::parse(frame["error"]["message"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn parses_a_real_challenge() {
        assert_eq!(
            challenge(),
            Challenge {
                realm: "shellyplus2pm-485519992590".into(),
                nonce: "1725185413".into(),
                nc: 1,
            }
        );
    }

    #[test]
    fn parses_string_fields_and_rejects_bad_input() {
        let parsed = Challenge::parse(r#"{"nonce":"abc","nc":"3","realm":"r"}"#).unwrap();
        assert_eq!((parsed.nonce.as_str(), parsed.nc), ("abc", 3));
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

    /// Expected values computed independently with Python's hashlib.
    #[test]
    fn matches_reference_hashes() {
        let ha1 = ha1("shellyplus2pm-485519992590", "secret");
        assert_eq!(
            ha1,
            "b6fe425071f1df8d59732befd22be6f665b7014ab89fef1a2bfdfb2d38a287e8"
        );
        assert_eq!(
            response(&ha1, "1725185413", 1, "abc123"),
            "cb93a8bf88297f02aa67c66029aa58301a16c638fe88c58765b637fb711f5e23"
        );
    }

    #[test]
    fn session_builds_auth_object_and_counts_nc() {
        let mut session = Session::new("secret", challenge());
        let first = session.next("abc123");
        assert_eq!(
            first,
            json!({
                "realm": "shellyplus2pm-485519992590",
                "username": "admin",
                "nonce": 1725185413,
                "nc": 1,
                "cnonce": "abc123",
                "response": "cb93a8bf88297f02aa67c66029aa58301a16c638fe88c58765b637fb711f5e23",
                "algorithm": "SHA-256",
            })
        );
        let second = session.next("abc123");
        assert_eq!(second["nc"], 2);
        assert_ne!(second["response"], first["response"]);
    }

    #[test]
    fn cnonces_differ() {
        assert_ne!(random_cnonce(), random_cnonce());
        assert_eq!(random_cnonce().len(), 32);
    }
}
