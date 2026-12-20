//! HTTP digest login (RFC 7616, and its predecessor RFC 2617), the way
//! cameras ask for it: the password never travels, only a hash of it
//! mixed with numbers from both sides.

use sha2::{Digest as _, Sha256};

use crate::md5::md5;

/// What the camera sends with a 401 in `WWW-Authenticate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub realm: String,
    pub nonce: String,
    pub opaque: Option<String>,
    /// Whether the camera offers `qop=auth`.
    pub qop_auth: bool,
    pub sha256: bool,
    /// The algorithm as the camera wrote it, to be echoed.
    algorithm: Option<String>,
}

impl Challenge {
    /// Reads a `Digest ...` challenge; `None` for anything else (such as
    /// `Basic`, which would send the password itself).
    pub fn parse(header: &str) -> Option<Self> {
        let rest = header.trim();
        let (scheme, rest) = rest.split_at(rest.find(' ')?);
        if !scheme.eq_ignore_ascii_case("digest") {
            return None;
        }
        let mut fields = Vec::new();
        let mut rest = rest.trim_start();
        while !rest.is_empty() {
            let (name, after) = rest.split_once('=')?;
            let name = name.trim().trim_start_matches(',').trim();
            let (value, after) = match after.strip_prefix('"') {
                Some(quoted) => {
                    let end = quoted.find('"')?;
                    (&quoted[..end], &quoted[end + 1..])
                }
                None => {
                    let end = after.find(',').unwrap_or(after.len());
                    (after[..end].trim(), &after[end..])
                }
            };
            fields.push((name.to_ascii_lowercase(), value.to_owned()));
            rest = after.trim_start().trim_start_matches(',').trim_start();
        }
        let field = |name: &str| {
            fields
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        let algorithm = field("algorithm");
        let sha256 = match algorithm.as_deref().map(str::to_ascii_uppercase).as_deref() {
            None | Some("MD5") => false,
            Some("SHA-256") => true,
            // Session variants and anything newer: not spoken here.
            Some(_) => return None,
        };
        Some(Self {
            realm: field("realm")?,
            nonce: field("nonce")?,
            opaque: field("opaque"),
            qop_auth: field("qop").is_some_and(|qop| {
                qop.split(',')
                    .any(|q| q.trim().eq_ignore_ascii_case("auth"))
            }),
            sha256,
            algorithm,
        })
    }

    fn hash(&self, text: &str) -> String {
        let bytes: Vec<u8> = if self.sha256 {
            Sha256::digest(text.as_bytes()).to_vec()
        } else {
            md5(text.as_bytes()).to_vec()
        };
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The value of the `Authorization` header that answers this
    /// challenge. `cnonce` is our own random text.
    pub fn answer(
        &self,
        user: &str,
        password: &str,
        method: &str,
        uri: &str,
        cnonce: &str,
    ) -> String {
        const COUNT: &str = "00000001";
        let ha1 = self.hash(&format!("{user}:{}:{password}", self.realm));
        let ha2 = self.hash(&format!("{method}:{uri}"));
        let response = if self.qop_auth {
            self.hash(&format!("{ha1}:{}:{COUNT}:{cnonce}:auth:{ha2}", self.nonce))
        } else {
            self.hash(&format!("{ha1}:{}:{ha2}", self.nonce))
        };
        let mut header = format!(
            "Digest username=\"{user}\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", response=\"{response}\"",
            self.realm, self.nonce
        );
        if self.qop_auth {
            header.push_str(&format!(", qop=auth, nc={COUNT}, cnonce=\"{cnonce}\""));
        }
        if let Some(opaque) = &self.opaque {
            header.push_str(&format!(", opaque=\"{opaque}\""));
        }
        if let Some(algorithm) = &self.algorithm {
            header.push_str(&format!(", algorithm={algorithm}"));
        }
        header
    }
}

/// One field of an `Authorization: Digest ...` header, for whoever has to
/// check one (the pretend camera in the tests).
pub fn field(header: &str, name: &str) -> Option<String> {
    let quoted = format!("{name}=\"");
    if let Some(start) = header.find(&quoted) {
        let rest = &header[start + quoted.len()..];
        return Some(rest[..rest.find('"')?].to_owned());
    }
    let plain = format!("{name}=");
    let start = header.find(&plain)?;
    let rest = &header[start + plain.len()..];
    Some(
        rest[..rest.find(',').unwrap_or(rest.len())]
            .trim()
            .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example in RFC 2617, section 3.5.
    #[test]
    fn rfc_2617_example() {
        let challenge = Challenge::parse(
            "Digest realm=\"testrealm@host.com\", qop=\"auth,auth-int\", \
             nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", \
             opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"",
        )
        .unwrap();
        assert!(challenge.qop_auth && !challenge.sha256);
        let header = challenge.answer(
            "Mufasa",
            "Circle Of Life",
            "GET",
            "/dir/index.html",
            "0a4f113b",
        );
        assert_eq!(
            field(&header, "response").as_deref(),
            Some("6629fae49393a05397450978507c4ef1")
        );
        assert_eq!(field(&header, "username").as_deref(), Some("Mufasa"));
        assert_eq!(field(&header, "nc").as_deref(), Some("00000001"));
        assert_eq!(
            field(&header, "opaque").as_deref(),
            Some("5ccc069c403ebaf9f0171e9517f40e41")
        );
        assert!(!header.contains("Circle"));
    }

    /// The SHA-256 example in RFC 7616, section 3.9.1.
    #[test]
    fn rfc_7616_sha256_example() {
        let challenge = Challenge::parse(
            "Digest realm=\"http-auth@example.org\", qop=\"auth, auth-int\", algorithm=SHA-256, \
             nonce=\"7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v\", \
             opaque=\"FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS\"",
        )
        .unwrap();
        assert!(challenge.sha256);
        let header = challenge.answer(
            "Mufasa",
            "Circle of Life",
            "GET",
            "/dir/index.html",
            "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ",
        );
        assert_eq!(
            field(&header, "response").as_deref(),
            Some("753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1")
        );
        assert_eq!(field(&header, "algorithm").as_deref(), Some("SHA-256"));
    }

    #[test]
    fn a_challenge_as_a_dahua_camera_sends_it() {
        let challenge = Challenge::parse(
            "Digest realm=\"Login to 7A0123BPAG00001\", qop=\"auth\", nonce=\"1234567890\", opaque=\"abcdef\"",
        )
        .unwrap();
        assert_eq!(challenge.realm, "Login to 7A0123BPAG00001");
        assert_eq!(challenge.opaque.as_deref(), Some("abcdef"));
    }

    #[test]
    fn without_qop_the_older_form_is_used() {
        let challenge = Challenge::parse("Digest realm=\"r\", nonce=\"n\"").unwrap();
        let header = challenge.answer("u", "p", "GET", "/x", "c");
        assert!(!header.contains("qop") && !header.contains("cnonce"));
        // md5(md5("u:r:p") ":n:" md5("GET:/x"))
        let ha1 = challenge.hash("u:r:p");
        let ha2 = challenge.hash("GET:/x");
        assert_eq!(
            field(&header, "response"),
            Some(challenge.hash(&format!("{ha1}:n:{ha2}")))
        );
    }

    #[test]
    fn other_schemes_are_not_answered() {
        assert_eq!(Challenge::parse("Basic realm=\"camera\""), None);
        assert_eq!(Challenge::parse("Digest realm=\"r\""), None);
        assert_eq!(
            Challenge::parse("Digest realm=\"r\", nonce=\"n\", algorithm=MD5-sess"),
            None
        );
        assert_eq!(Challenge::parse(""), None);
    }
}
