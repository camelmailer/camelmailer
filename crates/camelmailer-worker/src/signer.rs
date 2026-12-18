//! RSA signing with the installation's signing key
//! (`camelmailer.signing_key_path`) — used for webhook payload signatures
//! and DKIM. The port of `lib/postal/signer.rb`.

use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::sha2::Sha256;
use rsa::{PrivateKey, PublicKey};

#[derive(Clone)]
pub struct Signer {
    key: PrivateKey,
}

impl Signer {
    pub fn from_pem(pem: &str) -> Result<Self, String> {
        let key = PrivateKey::from_pkcs8_pem(pem)
            .or_else(|_| PrivateKey::from_pkcs1_pem(pem))
            .map_err(|error| format!("could not parse RSA private key: {error}"))?;
        Ok(Self { key })
    }

    /// Load from the configured path; `None` when the file does not exist
    /// (signing is then disabled).
    pub fn from_pem_file(path: &str) -> std::io::Result<Option<Self>> {
        match std::fs::read_to_string(path) {
            Ok(pem) => Self::from_pem(&pem)
                .map(Some)
                .map_err(std::io::Error::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// PKCS#1 v1.5 RSA-SHA256 signature. Deterministic: the same key and
    /// data always give the same bytes (blinding does not change them).
    pub fn sign_sha256(&self, data: &[u8]) -> Vec<u8> {
        self.key
            .pkcs1v15_sign::<Sha256>(data)
            .expect("RSA signing cannot fail for a valid key")
    }

    pub fn public_key(&self) -> PublicKey {
        self.key.to_public_key()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use rsa::signature::Verifier;

    const PKCS8_KEY: &str = include_str!("../tests/fixtures/test_signing_key.pem");
    const PKCS1_KEY: &str = include_str!("../tests/fixtures/test_signing_key_pkcs1.pem");

    #[test]
    fn signs_and_verifies_sha256() {
        let key = PrivateKey::new(&mut rand::rngs::SysRng, 1024).unwrap();
        let signer = Signer { key };
        let signature = signer.sign_sha256(b"payload");

        let verifying_key = rsa::pkcs1v15::VerifyingKey::<Sha256>::new(signer.public_key());
        let signature = rsa::pkcs1v15::Signature::try_from(signature.as_slice()).unwrap();
        verifying_key.verify(b"payload", &signature).unwrap();
    }

    /// The webhook signature for a fixed key and payload, byte for byte as
    /// the rsa 0.9 code produced it (and as `openssl dgst -sha256 -sign`
    /// produces it). Receivers verify this header with openssl.
    #[test]
    fn the_signature_matches_the_recorded_fixture() {
        let payload = include_bytes!("../tests/fixtures/webhook_payload.json");
        let expected = include_str!("../tests/fixtures/webhook_signature_signing_key.txt").trim();
        for pem in [PKCS8_KEY, PKCS1_KEY] {
            let signer = Signer::from_pem(pem).unwrap();
            let signature = signer.sign_sha256(payload);
            assert_eq!(
                base64::engine::general_purpose::STANDARD.encode(&signature),
                expected
            );
        }
    }

    #[test]
    fn pkcs1_and_pkcs8_pem_load_the_same_key() {
        let pkcs8 = Signer::from_pem(PKCS8_KEY).unwrap();
        let pkcs1 = Signer::from_pem(PKCS1_KEY).unwrap();
        assert_eq!(pkcs8.public_key(), pkcs1.public_key());
        assert!(Signer::from_pem("not a pem").is_err());
    }
}
