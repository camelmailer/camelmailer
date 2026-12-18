//! The installation signing key: `camelmailer initialize` generates one and
//! stores it in the database when no key file is configured, keeps it on
//! every later run, and the web server loads it for the track-domain HTTP
//! check. A configured key file always wins.

use camelmailer_api::installation_key::{
    configured_signing_key, ensure_signing_key, SigningKeySource,
};
use camelmailer_api::ApiState;
use camelmailer_core::{AdminStore, MemoryStore, StaticDnsResolver};
use std::sync::Arc;

fn config_with_key_file(pem: Option<&str>) -> (camelmailer_config::Config, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "camelmailer-signing-key-{}-{}.pem",
        std::process::id(),
        camelmailer_core::token::generate_key()
    ));
    if let Some(pem) = pem {
        std::fs::write(&path, pem).unwrap();
    }
    let mut config = camelmailer_config::Config::default();
    config.camelmailer.signing_key_path = path.to_string_lossy().into_owned();
    (config, path)
}

fn state(store: Arc<MemoryStore>, config: camelmailer_config::Config) -> Arc<ApiState> {
    ApiState::full_with_resolver(
        store.clone(),
        Some(store.clone()),
        Some(store),
        None,
        config,
        Arc::new(StaticDnsResolver::new()),
    )
}

#[tokio::test]
async fn initialize_generates_a_key_once_and_keeps_it() {
    let (config, _) = config_with_key_file(None);
    let store = MemoryStore::new();
    assert_eq!(
        ensure_signing_key(&config, &store).await.unwrap(),
        SigningKeySource::Generated
    );
    let first = store.stored_signing_key().await.unwrap().unwrap();
    assert!(first.starts_with("-----BEGIN PRIVATE KEY-----"));
    assert_eq!(
        ensure_signing_key(&config, &store).await.unwrap(),
        SigningKeySource::Kept
    );
    assert_eq!(store.stored_signing_key().await.unwrap().unwrap(), first);
    // a later key is ignored, never stored over the first
    assert_eq!(
        store.store_signing_key_once("another").await.unwrap(),
        first
    );
}

#[tokio::test]
async fn a_configured_key_file_wins_and_nothing_is_stored() {
    let (config, path) = config_with_key_file(Some("file key pem"));
    let store = Arc::new(MemoryStore::new());
    assert_eq!(
        configured_signing_key(&config).as_deref(),
        Some("file key pem")
    );
    assert_eq!(
        ensure_signing_key(&config, store.as_ref()).await.unwrap(),
        SigningKeySource::Configured
    );
    assert!(store.stored_signing_key().await.unwrap().is_none());

    // a key stored earlier (before the file existed) stays unused
    store.store_signing_key_once("stored pem").await.unwrap();
    let state = state(store, config).with_stored_signing_key().await;
    assert_eq!(
        state.installation_signing_key_pem.as_deref(),
        Some("file key pem")
    );
    assert!(state.stored_signing_key_pem.is_none());
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn an_empty_key_file_counts_as_no_key() {
    let (config, path) = config_with_key_file(Some("  \n"));
    assert!(configured_signing_key(&config).is_none());
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn the_web_state_picks_the_stored_key_without_a_key_file() {
    let (config, _) = config_with_key_file(None);
    let store = Arc::new(MemoryStore::new());
    store.store_signing_key_once("stored pem").await.unwrap();
    let state = state(store, config).with_stored_signing_key().await;
    assert_eq!(state.stored_signing_key_pem.as_deref(), Some("stored pem"));
    // webhook signing and the DKIM fallback keep using the key file only
    assert!(state.installation_signing_key_pem.is_none());
    assert!(state.installation_dkim_public_key.is_none());
}

#[tokio::test]
async fn without_any_key_the_state_stays_without_one() {
    let (config, _) = config_with_key_file(None);
    let state = state(Arc::new(MemoryStore::new()), config)
        .with_stored_signing_key()
        .await;
    assert!(state.stored_signing_key_pem.is_none());
    assert!(state.installation_signing_key_pem.is_none());
}
