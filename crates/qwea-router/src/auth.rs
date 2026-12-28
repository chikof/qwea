//! Client key generation and request authentication.

use std::sync::Arc;

use http::HeaderMap;
use sha2::{Digest as _, Sha256};

use crate::config::ClientKeyConfig;

/// Prefix of every key this router issues.
const PREFIX: &str = "qwea-sk-";

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    s
}

fn sha256_hex(s: &str) -> String {
    hex(&Sha256::digest(s.as_bytes()))
}

/// Generate a client key: returns `(plaintext, sha256 hex of the plaintext)`. The plaintext is
/// `qwea-sk-` followed by 64 lowercase hex characters (32 random bytes). Show it once, store only
/// the hash.
///
/// # Panics
/// When the OS random source fails; there is no safe fallback for key generation.
#[must_use]
pub fn generate() -> (String, String) {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS random source unavailable");
    let plain = format!("{PREFIX}{}", hex(&bytes));
    let hash = sha256_hex(&plain);
    (plain, hash)
}

/// One configured client key, as matched by [`ClientKeys::authenticate`].
#[derive(Clone, Debug)]
pub struct ClientKey {
    /// Label written to the ledger; shared so a row costs a refcount bump.
    pub label: Arc<str>,
    /// May call `/admin/*`.
    pub admin: bool,
    sha256: String,
}

/// Lookup of inbound credentials against the configured client keys.
#[derive(Clone, Debug)]
pub struct ClientKeys {
    keys: Vec<ClientKey>,
}

impl ClientKeys {
    /// Index the configured keys.
    #[must_use]
    pub fn new(keys: &[ClientKeyConfig]) -> Self {
        Self {
            keys: keys
                .iter()
                .map(|k| ClientKey {
                    label: k.label.as_str().into(),
                    admin: k.admin,
                    sha256: k.sha256.clone(),
                })
                .collect(),
        }
    }

    /// Authenticate a request by `x-api-key`, else `Authorization: Bearer`. Anything that is not
    /// one of our own keys (including Anthropic API keys and OAuth tokens) is rejected, so a
    /// client's own credential is never accepted and never forwarded.
    #[must_use]
    pub fn authenticate(&self, h: &HeaderMap) -> Option<&ClientKey> {
        let presented = h
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .or_else(|| {
                let v = h.get(http::header::AUTHORIZATION)?.to_str().ok()?;
                // Auth schemes are case-insensitive (RFC 7235).
                let (scheme, token) = v.split_once(' ')?;
                scheme.eq_ignore_ascii_case("Bearer").then_some(token)
            })?
            .trim();
        let hash = sha256_hex(presented);
        // Only hashes are compared, never the secret, and every key is compared in full without
        // early exit, so timing reveals neither which key matched nor how much of it.
        let mut found = None;
        for k in &self.keys {
            let diff = k
                .sha256
                .bytes()
                .zip(hash.bytes())
                .fold(0u8, |d, (a, b)| d | (a ^ b));
            if diff == 0 && k.sha256.len() == hash.len() {
                found = Some(k);
            }
        }
        found
    }
}

#[cfg(test)]
mod test {
    use http::{HeaderMap, HeaderValue};

    use super::{ClientKeys, generate, sha256_hex};
    use crate::config::ClientKeyConfig;

    fn keys() -> (ClientKeys, String) {
        let (plain, hash) = generate();
        let cfg = |label: &str, sha256: String, admin| ClientKeyConfig {
            label: label.into(),
            sha256,
            admin,
        };
        let ks = ClientKeys::new(&[cfg("other", sha256_hex("x"), false), cfg("me", hash, true)]);
        (ks, plain)
    }

    fn with(name: &'static str, v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(name, HeaderValue::from_str(v).expect("header"));
        h
    }

    #[test]
    fn generated_key_shape_and_hash() {
        let (plain, hash) = generate();
        assert_eq!(plain.len(), "qwea-sk-".len() + 64);
        assert!(
            plain["qwea-sk-".len()..]
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_eq!(hash, sha256_hex(&plain));
        assert_ne!(generate().0, plain);
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn accepts_own_key_in_either_header_and_rejects_the_rest() {
        let (ks, plain) = keys();
        assert_eq!(
            ks.authenticate(&with("x-api-key", &plain))
                .map(|k| &*k.label),
            Some("me")
        );
        assert!(
            ks.authenticate(&with("authorization", &format!("Bearer {plain}")))
                .is_some()
        );
        assert!(
            ks.authenticate(&with("x-api-key", "sk-ant-api03-real"))
                .is_none()
        );
        assert!(
            ks.authenticate(&with("authorization", "Bearer sk-ant-oat01-token"))
                .is_none()
        );
        assert!(
            ks.authenticate(&with("authorization", &format!("bearer {plain}")))
                .is_some(),
            "scheme is case-insensitive"
        );
        assert!(
            ks.authenticate(&with("authorization", &plain)).is_none(),
            "scheme required"
        );
        assert!(
            ks.authenticate(&with("authorization", &format!("Basic {plain}")))
                .is_none()
        );
        assert!(ks.authenticate(&HeaderMap::new()).is_none());
    }
}
