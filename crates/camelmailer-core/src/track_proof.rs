//! The HTTP proof of a track domain.
//!
//! A track domain is verified when its CNAME points at the installation, or
//! when `{web_protocol}://{domain}/track/verify/{token}` reaches this
//! installation, directly or through a reverse proxy that forwards
//! `/track/*`. The token and the answer are derived from the installation
//! secret (the signing key), so nothing is stored and every web node of the
//! installation gives the same answer:
//!
//! - token `{id}.{name hash}.{mac}`: binds the track domain id and name;
//!   only this installation can make one;
//! - answer: a second MAC over the token, sent back in the
//!   [`PROOF_HEADER`] of a `204`. A server that answers `204` to anything
//!   cannot produce it, so only a domain that leads to this installation
//!   passes.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle_eq::constant_time_eq;

/// The response header that carries the answer.
pub const PROOF_HEADER: &str = "x-camelmailer-track-proof";

const CONTEXT: &[u8] = b"camelmailer track domain proof v1\0";

fn key(secret: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(CONTEXT);
    hasher.update(secret);
    hasher.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn mac_hex(secret: &[u8], message: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(&key(secret)).expect("HMAC accepts any key length");
    mac.update(message.as_bytes());
    hex(&mac.finalize().into_bytes())
}

fn name_hash(name: &str) -> String {
    let digest = Sha256::digest(name.trim().to_ascii_lowercase().as_bytes());
    hex(&digest)[..16].to_string()
}

fn token_mac(secret: &[u8], id: &str, hash: &str) -> String {
    mac_hex(secret, &format!("token|{id}|{hash}"))[..32].to_string()
}

/// The token for the track domain `id` with `name`.
pub fn token(secret: &[u8], id: u64, name: &str) -> String {
    let id = id.to_string();
    let hash = name_hash(name);
    let mac = token_mac(secret, &id, &hash);
    format!("{id}.{hash}.{mac}")
}

/// Whether `token` was made by the installation with `secret`.
pub fn is_valid(secret: &[u8], token: &str) -> bool {
    let mut parts = token.split('.');
    let (Some(id), Some(hash), Some(mac), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let hex_of = |value: &str, len: usize| {
        value.len() == len
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    if id.is_empty() || id.len() > 20 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if !hex_of(hash, 16) || !hex_of(mac, 32) {
        return false;
    }
    constant_time_eq(token_mac(secret, id, hash).as_bytes(), mac.as_bytes())
}

/// The answer the installation sends for a valid `token`.
pub fn answer(secret: &[u8], token: &str) -> String {
    mac_hex(secret, &format!("answer|{token}"))
}

/// Whether `received` is the answer for `token`.
pub fn answer_matches(secret: &[u8], token: &str, received: &str) -> bool {
    constant_time_eq(answer(secret, token).as_bytes(), received.trim().as_bytes())
}

mod subtle_eq {
    /// Compare without an early exit on the first difference.
    pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"-----BEGIN PRIVATE KEY-----test-----END PRIVATE KEY-----";

    #[test]
    fn a_token_is_valid_only_for_the_installation_that_made_it() {
        let token = token(SECRET, 42, "track.acme.example");
        assert!(token.starts_with("42."));
        assert!(is_valid(SECRET, &token));
        assert!(!is_valid(b"another installation", &token));
        // Stateless and stable: the same input gives the same token.
        assert_eq!(token, super::token(SECRET, 42, "Track.Acme.Example"));
        assert_ne!(token, super::token(SECRET, 43, "track.acme.example"));
        assert_ne!(token, super::token(SECRET, 42, "track.other.example"));
    }

    #[test]
    fn malformed_or_tampered_tokens_are_refused() {
        let token = token(SECRET, 7, "t.example");
        let mut parts: Vec<&str> = token.split('.').collect();
        let tampered_id = format!("8.{}.{}", parts[1], parts[2]);
        assert!(!is_valid(SECRET, &tampered_id));
        parts[2] = "00000000000000000000000000000000";
        assert!(!is_valid(SECRET, &parts.join(".")));
        for bad in [
            "",
            "7",
            "7.abc",
            "x.0123456789abcdef.0123",
            &format!("{token}.x"),
        ] {
            assert!(!is_valid(SECRET, bad), "{bad}");
        }
    }

    #[test]
    fn the_answer_belongs_to_the_token_and_the_secret() {
        let token = token(SECRET, 1, "t.example");
        let answer = answer(SECRET, &token);
        assert_eq!(answer.len(), 64);
        assert!(answer_matches(SECRET, &token, &answer));
        assert!(!answer_matches(SECRET, &token, "anything"));
        assert!(!answer_matches(b"other", &token, &answer));
        let other = super::token(SECRET, 2, "t.example");
        assert!(!answer_matches(SECRET, &other, &answer));
    }
}
