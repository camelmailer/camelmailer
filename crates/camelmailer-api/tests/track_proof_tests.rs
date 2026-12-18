//! Track domains behind a reverse proxy: verification accepts the HTTP
//! proof (`GET /track/verify/{token}` on the track domain reaches this
//! installation) when there is no CNAME, and the public route answers only
//! for tokens of this installation.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use camelmailer_api::track_proof::{FetchedProof, TrackProofFetcher};
use camelmailer_api::{build_app, ApiState};
use camelmailer_core::{MemoryStore, StaticDnsResolver};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};
use tower::ServiceExt;

const GLOBAL_KEY: &str = "global-admin-key";
const BASE: &str = "/api/v2/admin/organizations/acme/servers/mail";
const SIGNING_KEY: &str = "-----BEGIN PRIVATE KEY-----\ntest key\n-----END PRIVATE KEY-----\n";

/// Where the fetched URL leads.
#[derive(Clone, Copy)]
enum Target {
    /// A reverse proxy that forwards `/track/*` to this installation.
    ThisInstallation,
    /// A server that answers 204 to anything, without the proof.
    AlwaysNoContent,
    /// Another installation of Camelmailer (another signing key).
    Other,
}

struct ProxyFetcher {
    target: Mutex<Target>,
    app: OnceLock<Router>,
    other: OnceLock<Router>,
    urls: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl TrackProofFetcher for ProxyFetcher {
    async fn fetch(&self, url: &str) -> Result<FetchedProof, String> {
        self.urls.lock().unwrap().push(url.to_string());
        let path = url
            .split_once("://")
            .and_then(|(_, rest)| rest.find('/').map(|i| rest[i..].to_string()))
            .unwrap();
        let target = *self.target.lock().unwrap();
        let app = match target {
            Target::AlwaysNoContent => {
                return Ok(FetchedProof {
                    status: 204,
                    proof: None,
                })
            }
            Target::ThisInstallation => self.app.get().unwrap(),
            Target::Other => self.other.get().unwrap(),
        };
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        Ok(FetchedProof {
            status: response.status().as_u16(),
            proof: response
                .headers()
                .get(camelmailer_core::track_proof::PROOF_HEADER)
                .map(|v| v.to_str().unwrap().to_string()),
        })
    }
}

fn state_with(key: Option<&str>, fetcher: Arc<ProxyFetcher>) -> Arc<ApiState> {
    let store = Arc::new(MemoryStore::new());
    let base = ApiState::new_with_resolver(
        store,
        Some(GLOBAL_KEY.to_string()),
        Arc::new(StaticDnsResolver::new()),
    );
    let mut state = (*base).clone();
    state.installation_signing_key_pem = key.map(String::from);
    Arc::new(state).with_track_proof_fetcher(fetcher)
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("X-Admin-API-Key", GLOBAL_KEY);
    let body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn new_fetcher() -> Arc<ProxyFetcher> {
    Arc::new(ProxyFetcher {
        target: Mutex::new(Target::ThisInstallation),
        app: OnceLock::new(),
        other: OnceLock::new(),
        urls: Mutex::new(Vec::new()),
    })
}

async fn setup(key: Option<&str>) -> (Router, Arc<ProxyFetcher>, u64) {
    let fetcher = new_fetcher();
    let state = state_with(key, fetcher.clone());
    setup_with(state, fetcher).await
}

async fn setup_with(
    state: Arc<ApiState>,
    fetcher: Arc<ProxyFetcher>,
) -> (Router, Arc<ProxyFetcher>, u64) {
    let app = build_app(state, None);
    let other = build_app(state_with(Some("another key"), fetcher.clone()), None);
    let _ = fetcher.app.set(app.clone());
    let _ = fetcher.other.set(other);
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(json!({ "name": "Acme", "permalink": "acme" })),
    )
    .await;
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations/acme/servers",
        Some(json!({ "name": "Mail", "permalink": "mail" })),
    )
    .await;
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains"),
        Some(json!({ "name": "track.acme.com" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["track_domain"]["id"].as_u64().unwrap();
    (app, fetcher, id)
}

#[tokio::test]
async fn a_track_domain_behind_a_reverse_proxy_verifies_over_http() {
    let (app, fetcher, id) = setup(Some(SIGNING_KEY)).await;
    let (_, body) = request(&app, "GET", &format!("{BASE}/track_domains/{id}"), None).await;
    let check_url = body["data"]["track_domain"]["http_check_url"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        check_url.starts_with(&format!("https://track.acme.com/track/verify/{id}.")),
        "{check_url}"
    );

    // A server that answers 204 to everything proves nothing.
    *fetcher.target.lock().unwrap() = Target::AlwaysNoContent;
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains/{id}/verify"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("CNAME record at track.acme.com"),
        "{message}"
    );
    assert!(message.contains("reverse proxy"), "{message}");
    assert!(message.contains("without the proof"), "{message}");

    // Another installation does not know this installation's tokens.
    *fetcher.target.lock().unwrap() = Target::Other;
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains/{id}/verify"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("answered 404"));

    // Forwarded to this installation: verified without any CNAME.
    *fetcher.target.lock().unwrap() = Target::ThisInstallation;
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains/{id}/verify"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["track_domain"]["verified"], true);
    assert_eq!(fetcher.urls.lock().unwrap().last().unwrap(), &check_url);
}

#[tokio::test]
async fn the_verify_route_answers_only_for_tokens_of_this_installation() {
    let (app, _, id) = setup(Some(SIGNING_KEY)).await;
    let token = camelmailer_core::track_proof::token(SIGNING_KEY.as_bytes(), id, "track.acme.com");
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/track/verify/{token}"))
                .header("host", "anything.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let proof = response
        .headers()
        .get(camelmailer_core::track_proof::PROOF_HEADER)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(camelmailer_core::track_proof::answer_matches(
        SIGNING_KEY.as_bytes(),
        &token,
        &proof
    ));
    assert_eq!(response.headers()["cache-control"], "no-store");

    let foreign = camelmailer_core::track_proof::token(b"another key", id, "track.acme.com");
    for path in [
        format!("/track/verify/{foreign}"),
        "/track/verify/garbage".to_string(),
        format!("/track/verify/{}", "1".repeat(200)),
    ] {
        let response = app
            .clone()
            .oneshot(Request::get(path.as_str()).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn without_a_signing_key_only_the_cname_proves_a_track_domain() {
    let (app, fetcher, id) = setup(None).await;
    let (_, body) = request(&app, "GET", &format!("{BASE}/track_domains/{id}"), None).await;
    assert_eq!(body["data"]["track_domain"]["http_check_url"], Value::Null);
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains/{id}/verify"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("camelmailer.signing_key_path"));
    assert!(fetcher.urls.lock().unwrap().is_empty(), "nothing fetched");
    let response = app
        .clone()
        .oneshot(
            Request::get("/track/verify/1.0123456789abcdef.0123456789abcdef0123456789abcdef")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// The default Docker setup has no config file and so no key file:
/// `camelmailer initialize` stores a generated key, the web server loads it,
/// and the HTTP check works with it.
#[tokio::test]
async fn without_a_config_file_the_stored_key_proves_a_track_domain() {
    let config = camelmailer_config::Config::default();
    assert!(camelmailer_api::installation_key::configured_signing_key(&config).is_none());
    let store = Arc::new(MemoryStore::new());
    camelmailer_api::installation_key::ensure_signing_key(&config, store.as_ref())
        .await
        .unwrap();
    let fetcher = new_fetcher();
    let state = ApiState::full_with_resolver(
        store.clone(),
        Some(store.clone()),
        Some(store.clone()),
        Some(GLOBAL_KEY.to_string()),
        config,
        Arc::new(StaticDnsResolver::new()),
    )
    .with_stored_signing_key()
    .await
    .with_track_proof_fetcher(fetcher.clone());
    assert!(state.installation_signing_key_pem.is_none());
    assert!(
        state.installation_dkim_public_key.is_none(),
        "the stored key is not a DKIM key"
    );
    let (app, fetcher, id) = setup_with(state, fetcher).await;

    let (_, body) = request(&app, "GET", &format!("{BASE}/track_domains/{id}"), None).await;
    let check_url = body["data"]["track_domain"]["http_check_url"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(check_url.contains("/track/verify/"), "{check_url}");
    let body_text = body.to_string();
    assert!(
        !body_text.contains("PRIVATE KEY"),
        "the key is never rendered"
    );

    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains/{id}/verify"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["track_domain"]["verified"], true);
    assert_eq!(fetcher.urls.lock().unwrap().last().unwrap(), &check_url);
}
