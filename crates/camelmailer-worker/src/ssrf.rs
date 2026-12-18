//! Outbound-request address guard (SSRF protection).
//!
//! Webhook URLs and HTTP route endpoints are tenant-controlled. Without a
//! guard a tenant can point one at `http://169.254.169.254/…` (the cloud
//! metadata service), `http://127.0.0.1/…` or any internal host and have the
//! worker fetch it — and, for webhooks, read the first 2 KB of the reply back
//! out of the audit log (a semi-blind SSRF read primitive). This mirrors the
//! address guard Postal shipped in v3.3.7.
//!
//! Before making either request the guard parses the URL, resolves its host,
//! and rejects it when *any* resolved address (or a literal-IP host) is
//! loopback, private (RFC1918), link-local, unique-local (`fc00::/7`),
//! IPv4-mapped / IPv4-compatible IPv6, or otherwise non-global. A self-hoster
//! who deliberately targets internal endpoints can opt specific hosts back in
//! via `camelmailer.outbound_allowed_hosts`, or disable the guard entirely
//! with `camelmailer.outbound_ssrf_protection: false`.

use std::net::IpAddr;

/// Reasons the guard refuses to send a request.
#[derive(Debug, thiserror::Error)]
pub enum SsrfError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("URL has no host")]
    NoHost,
    #[error("could not resolve host {host}: {source}")]
    Resolve {
        host: String,
        source: std::io::Error,
    },
    #[error("host {host} did not resolve to any address")]
    Unresolved { host: String },
    #[error("destination {host} maps to a non-global address ({ip})")]
    Blocked { host: String, ip: IpAddr },
}

/// Address guard applied to every outbound webhook / route-endpoint request.
#[derive(Debug, Clone)]
pub struct SsrfGuard {
    enabled: bool,
    /// Hosts (domains or IP literals) that bypass the guard even when they
    /// resolve to a non-global address. Compared case-insensitively.
    allowed_hosts: Vec<String>,
}

impl SsrfGuard {
    pub fn new(enabled: bool, allowed_hosts: Vec<String>) -> Self {
        Self {
            enabled,
            allowed_hosts: allowed_hosts
                .into_iter()
                .map(|h| h.to_lowercase())
                .collect(),
        }
    }

    /// Build the guard from the `camelmailer` config group.
    pub fn from_config(config: &camelmailer_config::Config) -> Self {
        Self::new(
            config.camelmailer.outbound_ssrf_protection,
            config.camelmailer.outbound_allowed_hosts.clone(),
        )
    }

    fn is_allowlisted(&self, host: &str) -> bool {
        let host = host.to_lowercase();
        self.allowed_hosts.contains(&host)
    }

    /// Reject the URL when its host resolves to (or literally is) a non-global
    /// address. `Ok(())` means the request is safe to send.
    pub async fn check_url(&self, url: &str) -> Result<(), SsrfError> {
        if !self.enabled {
            return Ok(());
        }

        let parsed =
            reqwest::Url::parse(url).map_err(|error| SsrfError::InvalidUrl(error.to_string()))?;
        let raw_host = parsed.host_str().ok_or(SsrfError::NoHost)?;
        // `host_str` serialises IPv6 hosts with brackets (`[::1]`); strip them
        // so the literal-IP parse below sees a bare address.
        let host = raw_host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(raw_host);

        if self.is_allowlisted(host) {
            return Ok(());
        }

        // Literal-IP host: classify directly, no DNS.
        if let Ok(ip) = host.parse::<IpAddr>() {
            if ip_blocked(ip) {
                return Err(SsrfError::Blocked {
                    host: host.to_string(),
                    ip,
                });
            }
            return Ok(());
        }

        // Domain host: resolve and classify every address it maps to. Any
        // non-global address is fatal, so a name that resolves to a mix of
        // public and private addresses is still refused.
        let port = parsed.port_or_known_default().unwrap_or(80);
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|source| SsrfError::Resolve {
                host: host.to_string(),
                source,
            })?
            .collect();

        if addrs.is_empty() {
            return Err(SsrfError::Unresolved {
                host: host.to_string(),
            });
        }
        for addr in addrs {
            let ip = addr.ip();
            if ip_blocked(ip) {
                return Err(SsrfError::Blocked {
                    host: host.to_string(),
                    ip,
                });
            }
        }
        Ok(())
    }
}

/// The address classification lives in `camelmailer_core::net`, shared
/// with the HTTP proof of track domains in the API.
pub use camelmailer_core::net::ip_blocked;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn check_url_rejects_literal_private_hosts() {
        let guard = SsrfGuard::new(true, vec![]);
        assert!(guard.check_url("http://127.0.0.1/hook").await.is_err());
        assert!(guard
            .check_url("http://169.254.169.254/latest")
            .await
            .is_err());
        assert!(guard.check_url("http://[::1]:8080/x").await.is_err());
        assert!(guard.check_url("http://10.1.2.3/x").await.is_err());
    }

    #[tokio::test]
    async fn check_url_allows_literal_public_hosts() {
        let guard = SsrfGuard::new(true, vec![]);
        assert!(guard.check_url("https://8.8.8.8/x").await.is_ok());
        assert!(guard
            .check_url("https://[2606:4700:4700::1111]/x")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn allowlist_bypasses_the_guard() {
        let guard = SsrfGuard::new(true, vec!["127.0.0.1".into()]);
        assert!(guard.check_url("http://127.0.0.1:9000/hook").await.is_ok());
        // a host not on the allowlist is still checked
        assert!(guard.check_url("http://10.0.0.1/hook").await.is_err());
    }

    #[tokio::test]
    async fn disabled_guard_allows_everything() {
        let guard = SsrfGuard::new(false, vec![]);
        assert!(guard.check_url("http://127.0.0.1/hook").await.is_ok());
        assert!(guard.check_url("http://169.254.169.254/x").await.is_ok());
    }

    #[tokio::test]
    async fn invalid_and_hostless_urls_are_rejected() {
        let guard = SsrfGuard::new(true, vec![]);
        assert!(guard.check_url("not a url").await.is_err());
    }
}
