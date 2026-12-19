//! Message encryption for Web Push (RFC 8291) with the `aes128gcm`
//! content encoding (RFC 8188), one record per message.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use hkdf::Hkdf;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{PublicKey, SecretKey};
use sha2::Sha256;

/// The record size we announce. The whole message is one record.
const RECORD_SIZE: u32 = 4096;
/// salt, record size, key id length, key id (our public key).
const HEADER_LEN: usize = 16 + 4 + 1 + 65;
/// Largest plaintext that fits one record: minus padding delimiter and tag.
pub const MAX_PLAINTEXT: usize = RECORD_SIZE as usize - HEADER_LEN - 1 - 16;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    #[error("not a valid P-256 key")]
    Key,
    #[error("message too long for one push record")]
    TooLong,
    #[error("malformed or tampered message")]
    Message,
    #[error("no secure random numbers available")]
    Random,
}

pub fn random<const N: usize>() -> Result<[u8; N], CryptoError> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|_| CryptoError::Random)?;
    Ok(bytes)
}

/// A fresh P-256 private key.
pub fn random_secret() -> Result<SecretKey, CryptoError> {
    // A random 32 byte string is a valid scalar except with negligible
    // probability; try again in that case.
    for _ in 0..8 {
        if let Ok(key) = SecretKey::from_slice(&random::<32>()?) {
            return Ok(key);
        }
    }
    Err(CryptoError::Random)
}

pub fn public_bytes(key: &PublicKey) -> [u8; 65] {
    let point = key.to_sec1_point(false);
    let mut bytes = [0u8; 65];
    bytes.copy_from_slice(point.as_bytes());
    bytes
}

/// Content encryption key and nonce shared by the two sides.
fn derive(
    shared: &[u8],
    auth_secret: &[u8],
    ua_public: &[u8; 65],
    as_public: &[u8; 65],
    salt: &[u8],
) -> ([u8; 16], [u8; 12]) {
    let mut info = Vec::with_capacity(14 + 130);
    info.extend_from_slice(b"WebPush: info\0");
    info.extend_from_slice(ua_public);
    info.extend_from_slice(as_public);
    let mut ikm = [0u8; 32];
    Hkdf::<Sha256>::new(Some(auth_secret), shared)
        .expand(&info, &mut ikm)
        .expect("32 bytes is a valid HKDF output length");
    let prk = Hkdf::<Sha256>::new(Some(salt), &ikm);
    let mut key = [0u8; 16];
    prk.expand(b"Content-Encoding: aes128gcm\0", &mut key)
        .expect("16 bytes is a valid HKDF output length");
    let mut nonce = [0u8; 12];
    prk.expand(b"Content-Encoding: nonce\0", &mut nonce)
        .expect("12 bytes is a valid HKDF output length");
    (key, nonce)
}

fn agree(secret: &SecretKey, public: &PublicKey) -> [u8; 32] {
    let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), public.as_affine());
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(shared.raw_secret_bytes());
    bytes
}

/// Encrypts with a given sender key and salt. Both must be fresh for every
/// message; [`encrypt`] takes care of that.
pub fn encrypt_with(
    plaintext: &[u8],
    ua_public: &[u8],
    auth_secret: &[u8],
    sender: &SecretKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, CryptoError> {
    if plaintext.len() > MAX_PLAINTEXT {
        return Err(CryptoError::TooLong);
    }
    let receiver = PublicKey::from_sec1_bytes(ua_public).map_err(|_| CryptoError::Key)?;
    let ua_public = public_bytes(&receiver);
    let as_public = public_bytes(&sender.public_key());
    let shared = agree(sender, &receiver);
    let (key, nonce) = derive(&shared, auth_secret, &ua_public, &as_public, salt);

    let mut record = Vec::with_capacity(plaintext.len() + 1);
    record.extend_from_slice(plaintext);
    // Delimiter of the last (here: only) record, no further padding.
    record.push(2);
    let cipher = Aes128Gcm::new_from_slice(&key).map_err(|_| CryptoError::Key)?;
    let sealed = cipher
        .encrypt(&Nonce::from(nonce), record.as_slice())
        .map_err(|_| CryptoError::Message)?;

    let mut message = Vec::with_capacity(HEADER_LEN + sealed.len());
    message.extend_from_slice(salt);
    message.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    message.push(65);
    message.extend_from_slice(&as_public);
    message.extend_from_slice(&sealed);
    Ok(message)
}

/// Encrypts `plaintext` for the browser that owns `ua_public` (its
/// `p256dh` key) and `auth_secret`. The result is the request body.
pub fn encrypt(
    plaintext: &[u8],
    ua_public: &[u8],
    auth_secret: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    encrypt_with(
        plaintext,
        ua_public,
        auth_secret,
        &random_secret()?,
        &random()?,
    )
}

/// What a browser does with a received message. The hub never needs this;
/// it is here so tests and the fake push service can check what was sent.
pub fn decrypt(
    message: &[u8],
    ua_private: &SecretKey,
    auth_secret: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if message.len() < HEADER_LEN + 16 || message[20] != 65 {
        return Err(CryptoError::Message);
    }
    let (salt, rest) = message.split_at(16);
    let (as_public, sealed) = rest[5..].split_at(65);
    let sender = PublicKey::from_sec1_bytes(as_public).map_err(|_| CryptoError::Key)?;
    let shared = agree(ua_private, &sender);
    let (key, nonce) = derive(
        &shared,
        auth_secret,
        &public_bytes(&ua_private.public_key()),
        &public_bytes(&sender),
        salt,
    );
    let cipher = Aes128Gcm::new_from_slice(&key).map_err(|_| CryptoError::Key)?;
    let mut record = cipher
        .decrypt(&Nonce::from(nonce), sealed)
        .map_err(|_| CryptoError::Message)?;
    // Strip padding: zeros, then the delimiter.
    while record.last() == Some(&0) {
        record.pop();
    }
    match record.pop() {
        Some(2) => Ok(record),
        _ => Err(CryptoError::Message),
    }
}

#[cfg(test)]
mod tests {
    use hub_core::notify::base64url::{decode, encode};

    use super::*;

    // RFC 8291, appendix A.
    const PLAINTEXT: &[u8] = b"When I grow up, I want to be a watermelon";
    const AS_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
    const AS_PUBLIC: &str =
        "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
    const UA_PRIVATE: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
    const UA_PUBLIC: &str =
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    const AUTH_SECRET: &str = "BTBZMqHH6r4Tts7J_aSIgg";
    const SALT: &str = "DGv6ra1nlYgDCS1FRnbzlw";
    const MESSAGE: &str = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml\
        mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT\
        pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN";

    fn secret(text: &str) -> SecretKey {
        SecretKey::from_slice(&decode(text).unwrap()).unwrap()
    }

    #[test]
    fn matches_the_rfc_8291_example() {
        let sender = secret(AS_PRIVATE);
        assert_eq!(encode(&public_bytes(&sender.public_key())), AS_PUBLIC);
        assert_eq!(
            encode(&public_bytes(&secret(UA_PRIVATE).public_key())),
            UA_PUBLIC
        );
        let salt: [u8; 16] = decode(SALT).unwrap().try_into().unwrap();
        let message = encrypt_with(
            PLAINTEXT,
            &decode(UA_PUBLIC).unwrap(),
            &decode(AUTH_SECRET).unwrap(),
            &sender,
            &salt,
        )
        .unwrap();
        assert_eq!(encode(&message), MESSAGE);
    }

    #[test]
    fn decrypts_the_rfc_8291_example() {
        let plaintext = decrypt(
            &decode(MESSAGE).unwrap(),
            &secret(UA_PRIVATE),
            &decode(AUTH_SECRET).unwrap(),
        )
        .unwrap();
        assert_eq!(plaintext, PLAINTEXT);
    }

    #[test]
    fn every_message_uses_a_fresh_key_and_salt() {
        let (ua, auth) = (decode(UA_PUBLIC).unwrap(), decode(AUTH_SECRET).unwrap());
        let first = encrypt(b"hello", &ua, &auth).unwrap();
        let second = encrypt(b"hello", &ua, &auth).unwrap();
        assert_ne!(first[..16], second[..16], "salt");
        assert_ne!(first[21..86], second[21..86], "sender key");
        for message in [first, second] {
            assert_eq!(
                decrypt(&message, &secret(UA_PRIVATE), &auth).unwrap(),
                b"hello"
            );
        }
    }

    #[test]
    fn tampering_and_wrong_keys_are_detected() {
        let (ua, auth) = (decode(UA_PUBLIC).unwrap(), decode(AUTH_SECRET).unwrap());
        let mut message = encrypt(b"hello", &ua, &auth).unwrap();
        assert_eq!(
            decrypt(&message, &secret(AS_PRIVATE), &auth),
            Err(CryptoError::Message)
        );
        assert_eq!(
            decrypt(&message, &secret(UA_PRIVATE), &[0u8; 16]),
            Err(CryptoError::Message)
        );
        *message.last_mut().unwrap() ^= 1;
        assert_eq!(
            decrypt(&message, &secret(UA_PRIVATE), &auth),
            Err(CryptoError::Message)
        );
        assert_eq!(
            decrypt(&message[..50], &secret(UA_PRIVATE), &auth),
            Err(CryptoError::Message)
        );
    }

    #[test]
    fn bad_input_is_refused() {
        let auth = decode(AUTH_SECRET).unwrap();
        assert_eq!(encrypt(b"x", &[4u8; 65], &auth), Err(CryptoError::Key));
        assert_eq!(encrypt(b"x", b"short", &auth), Err(CryptoError::Key));
        let ua = decode(UA_PUBLIC).unwrap();
        let long = vec![b'a'; MAX_PLAINTEXT + 1];
        assert_eq!(encrypt(&long, &ua, &auth), Err(CryptoError::TooLong));
        let most = encrypt(&long[..MAX_PLAINTEXT], &ua, &auth).unwrap();
        assert_eq!(most.len(), RECORD_SIZE as usize);
    }
}
