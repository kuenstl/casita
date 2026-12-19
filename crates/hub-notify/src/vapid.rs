//! VAPID (RFC 8292): the hub identifies itself to a push service with a
//! signed token, so only it can send to the subscriptions made for it.

use std::time::Duration;

use hub_core::notify::base64url;
use p256::SecretKey;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::json;

use crate::crypto::{CryptoError, public_bytes, random_secret};

/// Push services refuse tokens valid for more than 24 hours.
const TOKEN_LIFETIME: Duration = Duration::from_secs(12 * 3600);

#[derive(Clone)]
pub struct VapidKey {
    signing: SigningKey,
    public: String,
}

impl std::fmt::Debug for VapidKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VapidKey(public {})", self.public)
    }
}

impl VapidKey {
    /// From the 32 byte private key in base64url, as in
    /// `CASITA_VAPID_PRIVATE_KEY`.
    pub fn from_base64url(text: &str) -> Result<Self, CryptoError> {
        let bytes = base64url::decode(text.trim()).ok_or(CryptoError::Key)?;
        let secret = SecretKey::from_slice(&bytes).map_err(|_| CryptoError::Key)?;
        Ok(Self::from_secret(&secret))
    }

    fn from_secret(secret: &SecretKey) -> Self {
        Self {
            public: base64url::encode(&public_bytes(&secret.public_key())),
            signing: SigningKey::from(secret),
        }
    }

    /// A new private key in the form [`Self::from_base64url`] reads.
    pub fn generate() -> Result<String, CryptoError> {
        Ok(base64url::encode(&random_secret()?.to_bytes()))
    }

    /// The public key browsers subscribe with (`applicationServerKey`).
    pub fn public_key(&self) -> &str {
        &self.public
    }

    /// The `Authorization` header value for a request to the push service
    /// at `origin` (`https://host`), made at `now` (seconds since 1970).
    pub fn authorization(&self, origin: &str, contact: &str, now: u64) -> String {
        let header = base64url::encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = json!({
            "aud": origin,
            "exp": now + TOKEN_LIFETIME.as_secs(),
            "sub": contact,
        });
        let unsigned = format!(
            "{header}.{}",
            base64url::encode(claims.to_string().as_bytes())
        );
        let signature: Signature = self.signing.sign(unsigned.as_bytes());
        format!(
            "vapid t={unsigned}.{}, k={}",
            base64url::encode(&signature.to_bytes()),
            self.public
        )
    }
}

#[cfg(test)]
mod tests {
    use p256::ecdsa::VerifyingKey;
    use p256::ecdsa::signature::Verifier;
    use serde_json::Value;

    use super::*;

    #[test]
    fn token_is_a_valid_es256_jwt() {
        let key = VapidKey::from_base64url(&VapidKey::generate().unwrap()).unwrap();
        let header =
            key.authorization("https://fcm.googleapis.com", "mailto:me@example.com", 1_000);
        let rest = header.strip_prefix("vapid t=").unwrap();
        let (token, public) = rest.split_once(", k=").unwrap();
        assert_eq!(public, key.public_key());

        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let json = |part: &str| -> Value {
            serde_json::from_slice(&base64url::decode(part).unwrap()).unwrap()
        };
        assert_eq!(json(parts[0]), json!({"typ": "JWT", "alg": "ES256"}));
        assert_eq!(
            json(parts[1]),
            json!({
                "aud": "https://fcm.googleapis.com",
                "exp": 1_000 + 12 * 3600,
                "sub": "mailto:me@example.com",
            })
        );
        let verifying = VerifyingKey::from_sec1_bytes(&base64url::decode(public).unwrap()).unwrap();
        let signature = Signature::from_slice(&base64url::decode(parts[2]).unwrap()).unwrap();
        let signed = format!("{}.{}", parts[0], parts[1]);
        verifying.verify(signed.as_bytes(), &signature).unwrap();
        assert!(verifying.verify(b"something else", &signature).is_err());
    }

    #[test]
    fn public_key_is_derived_from_the_private_key() {
        // The browser key pair of RFC 8291, appendix A.
        let key = VapidKey::from_base64url("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94").unwrap();
        assert_eq!(
            key.public_key(),
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"
        );
        assert!(!format!("{key:?}").contains("q1dX"));
    }

    #[test]
    fn bad_keys_are_refused() {
        for bad in [
            "",
            "abc",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "not base64!",
        ] {
            assert!(VapidKey::from_base64url(bad).is_err(), "{bad:?}");
        }
    }
}
