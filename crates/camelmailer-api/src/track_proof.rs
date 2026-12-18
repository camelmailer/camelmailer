//! The HTTP proof of a track domain (see `camelmailer_core::track_proof`).
//!
//! `GET /track/verify/{token}` is public: it answers `204` with the proof
//! header for a token this installation made, `404` for anything else.
//! Verification (`POST …/track_domains/{id}/verify`) fetches that URL on the
//! track domain when its CNAME does not point here, so a domain behind a
//! reverse proxy that forwards `/track/*` can be verified too.
//!
//! The fetch is guarded against server-side request forgery: the host is
//! resolved once, every address must be public (`camelmailer_core::net::
//! ip_blocked`), the request goes to exactly those addresses, redirects are
//! followed only on the same host (at most three), and the whole request
//! has a short timeout.

use crate::app::ApiState;
use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use camelmailer_core::track_proof;
use std::sync::Arc;
use std::time::Duration;

/// How long the whole HTTP check may take.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// Redirects followed on the same host.
const MAX_REDIRECTS: usize = 3;

/// What the track domain answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedProof {
    pub status: u16,
    /// The value of the proof header, if the answer had one.
    pub proof: Option<String>,
}

/// The HTTP leg of the check: real requests in production, a fake in tests.
#[async_trait]
pub trait TrackProofFetcher: Send + Sync {
    /// `GET url`; an error describes why no answer came back.
    async fn fetch(&self, url: &str) -> Result<FetchedProof, String>;
}

/// reqwest with the guard described in the module documentation.
#[derive(Debug, Default)]
pub struct HttpTrackProofFetcher;

#[async_trait]
impl TrackProofFetcher for HttpTrackProofFetcher {
    async fn fetch(&self, url: &str) -> Result<FetchedProof, String> {
        tokio::time::timeout(TIMEOUT, guarded_get(url))
            .await
            .map_err(|_| format!("no answer within {} s", TIMEOUT.as_secs()))?
    }
}

/// The public addresses `host` resolves to, or why it may not be fetched.
pub async fn public_addresses(host: &str, port: u16) -> Result<Vec<std::net::IpAddr>, String> {
    let addresses: Vec<std::net::IpAddr> = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => tokio::net::lookup_host((host, port))
            .await
            .map_err(|error| format!("{host} could not be resolved: {error}"))?
            .map(|socket| socket.ip())
            .collect(),
    };
    if addresses.is_empty() {
        return Err(format!("{host} does not resolve"));
    }
    if let Some(blocked) = addresses
        .iter()
        .find(|ip| camelmailer_core::net::ip_blocked(**ip))
    {
        return Err(format!(
            "{host} resolves to {blocked}, which is not a public address"
        ));
    }
    Ok(addresses)
}

async fn guarded_get(url: &str) -> Result<FetchedProof, String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| format!("invalid URL: {error}"))?;
    let host = parsed
        .host_str()
        .ok_or("the URL has no host")?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = parsed.port_or_known_default().unwrap_or(443);
    let addresses = public_addresses(&host, port).await?;
    // Port 0: the port of the URL is used.
    let pinned: Vec<std::net::SocketAddr> = addresses
        .iter()
        .map(|ip| std::net::SocketAddr::new(*ip, 0))
        .collect();
    let same_host = host.clone();
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .connect_timeout(TIMEOUT)
        .user_agent(concat!(
            "Camelmailer/",
            env!("CARGO_PKG_VERSION"),
            " track-domain-check"
        ))
        .resolve_to_addrs(&host, &pinned)
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            let same = attempt.url().host_str() == Some(same_host.as_str());
            if same && attempt.previous().len() <= MAX_REDIRECTS {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(|error| format!("could not build the HTTP client: {error}"))?;
    let response = client
        .get(parsed)
        .send()
        .await
        .map_err(|error| format!("the request failed: {error}"))?;
    Ok(FetchedProof {
        status: response.status().as_u16(),
        proof: response
            .headers()
            .get(track_proof::PROOF_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
    })
}

/// The installation secret the tokens are made with: the configured
/// signing key, else the one `camelmailer initialize` stored.
pub(crate) fn secret(state: &ApiState) -> Option<&[u8]> {
    state
        .installation_signing_key_pem
        .as_deref()
        .filter(|key| !key.is_empty())
        .or(state.stored_signing_key_pem.as_deref())
        .map(str::as_bytes)
        .filter(|key| !key.is_empty())
}

/// The URL the HTTP check fetches for a track domain, when the installation
/// has a signing key.
pub(crate) fn check_url(
    state: &ApiState,
    domain: &camelmailer_core::TrackDomain,
) -> Option<String> {
    let secret = secret(state)?;
    Some(format!(
        "{}://{}/track/verify/{}",
        state.config.camelmailer.web_protocol,
        domain.name.to_ascii_lowercase(),
        track_proof::token(secret, domain.id, &domain.name)
    ))
}

/// Run the HTTP check of `domain`: `Ok` when the domain reaches this
/// installation, else why not.
pub(crate) async fn prove(
    state: &ApiState,
    domain: &camelmailer_core::TrackDomain,
) -> Result<(), String> {
    let Some(secret) = secret(state) else {
        return Err(
            "the HTTP check needs the installation signing key: configure camelmailer.signing_key_path or run `camelmailer initialize`"
                .into(),
        );
    };
    if !camelmailer_core::dns::is_valid_helo_hostname(&domain.name) {
        return Err(format!("{} is not a host name", domain.name));
    }
    let url = check_url(state, domain).expect("the secret exists");
    let token = track_proof::token(secret, domain.id, &domain.name);
    let fetched = state.track_proof_fetcher.fetch(&url).await?;
    if fetched.status != 204 {
        return Err(format!("{url} answered {} instead of 204", fetched.status));
    }
    match fetched.proof {
        Some(proof) if track_proof::answer_matches(secret, &token, &proof) => Ok(()),
        _ => Err(format!(
            "{url} answered 204 without the proof of this installation"
        )),
    }
}

/// `GET /track/verify/{token}`: `204` with the proof for a token of this
/// installation, `404` otherwise (also when it has no signing key).
pub(crate) async fn track_verify(
    State(state): State<Arc<ApiState>>,
    Path(token): Path<String>,
) -> Response {
    let Some(secret) = secret(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if token.len() > 100 || !track_proof::is_valid(secret, &token) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let answer = track_proof::answer(secret, &token);
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(value) = HeaderValue::from_str(&answer) {
        headers.insert(track_proof::PROOF_HEADER, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn private_and_loopback_targets_are_refused_before_any_request() {
        let fetcher = HttpTrackProofFetcher;
        for url in [
            "http://127.0.0.1/track/verify/x",
            "http://localhost/track/verify/x",
            "http://10.0.0.1/track/verify/x",
            "http://169.254.169.254/latest",
            "http://[::1]/track/verify/x",
        ] {
            let error = fetcher.fetch(url).await.unwrap_err();
            assert!(
                error.contains("not a public address") || error.contains("could not be resolved"),
                "{url}: {error}"
            );
        }
        assert!(fetcher.fetch("not a url").await.is_err());
    }
}
