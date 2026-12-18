//! The installation signing key: the key file `camelmailer.signing_key_path`
//! or, when there is none, a key `camelmailer initialize` generates once and
//! keeps in the database.
//!
//! The two are used differently. The key file signs webhook payloads, is
//! the DKIM fallback for domains without their own key, and is the secret
//! of the track-domain HTTP proof. The stored key is only the secret of the
//! track-domain HTTP proof: using it for webhooks or DKIM would sign with a
//! key whose public half nobody has (there is no file to export it from and
//! no DNS record carries it), and it would change what receivers see the
//! moment an existing installation upgrades.
//!
//! The private key never appears in a response or a log line.

use crate::app::ApiState;
use camelmailer_core::{AdminStore, StoreError};
use std::sync::Arc;

/// Where the installation signing key comes from after
/// [`ensure_signing_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningKeySource {
    /// The key file `camelmailer.signing_key_path` exists; nothing stored.
    Configured,
    /// A key stored by an earlier run is kept.
    Kept,
    /// No key existed; one was generated and stored now.
    Generated,
}

/// The configured key file's PEM, or `None` when the file is missing,
/// unreadable or empty.
pub fn configured_signing_key(config: &camelmailer_config::Config) -> Option<String> {
    std::fs::read_to_string(&config.camelmailer.signing_key_path)
        .ok()
        .filter(|pem| !pem.trim().is_empty())
}

/// A fresh RSA-2048 private key in PKCS#8 PEM form.
pub fn generate_signing_key() -> Result<String, String> {
    crate::resources::generate_rsa_key()
}

/// Make sure the installation has a signing key: when no key file is
/// configured and none is stored yet, generate one and store it. A stored
/// key is never replaced, and of two concurrent runs only the first key is
/// kept. Run by `camelmailer initialize`.
pub async fn ensure_signing_key(
    config: &camelmailer_config::Config,
    store: &dyn AdminStore,
) -> Result<SigningKeySource, StoreError> {
    if configured_signing_key(config).is_some() {
        return Ok(SigningKeySource::Configured);
    }
    if store.stored_signing_key().await?.is_some() {
        return Ok(SigningKeySource::Kept);
    }
    let pem = tokio::task::spawn_blocking(generate_signing_key)
        .await
        .map_err(|error| StoreError::Other(error.to_string()))?
        .map_err(StoreError::Other)?;
    let stored = store.store_signing_key_once(&pem).await?;
    Ok(if stored == pem {
        SigningKeySource::Generated
    } else {
        SigningKeySource::Kept
    })
}

impl ApiState {
    /// Load the stored signing key for the track-domain HTTP proof when no
    /// key file is configured. A configured key always wins; a store that
    /// cannot answer (e.g. `initialize` has not run on this version yet)
    /// leaves the HTTP proof off and logs why.
    pub async fn with_stored_signing_key(self: Arc<Self>) -> Arc<Self> {
        if self.installation_signing_key_pem.is_some() {
            return self;
        }
        match self.store.stored_signing_key().await {
            Ok(Some(pem)) => {
                let mut state = (*self).clone();
                state.stored_signing_key_pem = Some(pem);
                Arc::new(state)
            }
            Ok(None) => {
                tracing::warn!(
                    "no installation signing key: configure camelmailer.signing_key_path or run `camelmailer initialize`; the track-domain HTTP check is off"
                );
                self
            }
            Err(error) => {
                tracing::warn!(%error, "could not load the stored installation signing key; the track-domain HTTP check is off");
                self
            }
        }
    }
}
