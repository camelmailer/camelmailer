//! The core domain model, ported from the ActiveRecord models in
//! `app/models`. These are plain data types; persistence is behind the
//! [`crate::store::Store`] trait so the SMTP server and admin API can be
//! tested without a database.

use serde::Serialize;

pub type Id = u64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Organization {
    pub id: Id,
    pub uuid: String,
    pub name: String,
    pub permalink: String,
    /// Org-wide two-factor enforcement (Postmark-style): while set, users
    /// without an active second factor (TOTP or a passkey) may not access
    /// this organization's resources via a user session. Admin API keys
    /// are unaffected.
    pub require_two_factor: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Server {
    pub id: Id,
    pub uuid: String,
    pub organization_id: Id,
    pub name: String,
    pub permalink: String,
    pub token: String,
    pub mode: ServerMode,
    pub suspended: bool,
    pub suspension_reason: Option<String>,
    pub privacy_mode: bool,
    pub log_smtp_data: bool,
    /// Whether the Sender header may authenticate a message in addition to From
    pub allow_sender: bool,
    /// IP pool to source outbound mail from (None = system default).
    pub ip_pool_id: Option<Id>,
    /// Default open-tracking for mail sent via the HTTP API.
    pub track_opens: bool,
    /// Default click-tracking for mail sent via the HTTP API.
    pub track_clicks: bool,
    /// Outgoing messages this server may store in the trailing 30-day
    /// window. `None` is unlimited, which is every server until an operator
    /// sets a value. See [`crate::send_limit`].
    pub send_limit: Option<i64>,
    /// Per-server spam threshold override (None = installation default).
    pub spam_threshold: Option<f64>,
    /// Per-server outbound spam threshold override.
    pub outbound_spam_threshold: Option<f64>,
    pub bounce_hook_url: Option<String>,
    pub delivery_hook_url: Option<String>,
    /// Domain that accepts inbound mail for this server.
    pub inbound_domain: Option<String>,
    /// Physical postal address rendered in the CAN-SPAM compliance footer of
    /// broadcast mail (None = not configured).
    pub broadcast_physical_address: Option<String>,
    /// UI accent color.
    pub color: Option<String>,
    /// Default message stream for HTTP sends (populated by migration 0012).
    pub default_stream_id: Option<Id>,
}

impl Server {
    pub fn full_permalink(&self, organization: &Organization) -> String {
        format!("{}/{}", organization.permalink, self.permalink)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub enum ServerMode {
    Live,
    Development,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Domain {
    pub id: Id,
    pub uuid: String,
    pub owner: DomainOwner,
    pub name: String,
    pub verified: bool,
    /// Stable token published as a TXT record at
    /// `_camelmailer-challenge.<domain>` to prove ownership. Generated once
    /// when the domain is created.
    pub verification_token: String,
    /// Whether the domain health check evaluates DMARC. `false` opts the
    /// domain out — the DMARC check reports `ignored` and is excluded from
    /// the overall grade. For domains whose DNS (and thus DMARC policy) is
    /// managed externally, where a "missing" DMARC would be noise.
    pub check_dmarc: bool,
    /// Whether the domain health check evaluates SPF. `false` opts the
    /// domain out — the SPF check reports `ignored` and is excluded from the
    /// overall grade. For domains whose SPF is managed externally (an
    /// existing multi-provider record the owner will not extend), where a
    /// "warning" would be permanent noise.
    pub check_spf: bool,
    /// Per-domain DKIM RSA private key (PEM). `None` means the domain signs
    /// with the installation key (`camelmailer.signing_key_path`) — that
    /// fallback stays valid forever. Never serialized.
    #[serde(skip_serializing)]
    pub dkim_private_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "type", content = "id")]
pub enum DomainOwner {
    Organization(Id),
    Server(Id),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Route {
    pub id: Id,
    pub uuid: String,
    pub server_id: Id,
    pub domain_id: Option<Id>,
    pub name: String,
    pub token: String,
    pub mode: RouteMode,
    /// HTTP delivery target for incoming mail (simplification of Postal's
    /// polymorphic endpoints).
    pub endpoint_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RouteMode {
    Endpoint,
    Accept,
    Hold,
    Bounce,
    Reject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Credential {
    pub id: Id,
    pub uuid: String,
    pub server_id: Id,
    pub credential_type: CredentialType,
    pub name: String,
    /// For SMTP/API credentials this is the secret key; for SMTP-IP
    /// credentials it is a CIDR (e.g. `1.0.0.0/8`).
    pub key: String,
    pub hold: bool,
    /// When the credential last authenticated a request (API-key auth on
    /// the per-server API, SMTP AUTH). `None` = never used.
    pub last_used_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum CredentialType {
    #[serde(rename = "SMTP")]
    Smtp,
    #[serde(rename = "API")]
    Api,
    #[serde(rename = "SMTP-IP")]
    SmtpIp,
}

/// A route joined with its server and domain name — what the SMTP session
/// needs in one lookup.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRoute {
    pub route: Route,
    pub server: Server,
    /// The name of the route's domain (`route.domain.name` in Ruby)
    pub domain_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdminApiKey {
    pub id: Id,
    pub uuid: String,
    pub name: String,
    /// First few characters of the key, for display; never the full secret.
    pub key_prefix: String,
    /// Organization this key is scoped to (`None` = installation-wide).
    /// A scoped key may only act inside its organization's subtree.
    pub organization_id: Option<Id>,
    /// Server this key is scoped to (always inside `organization_id`).
    /// The narrowest scope: only that server's resources are reachable.
    pub server_id: Option<Id>,
}

impl AdminApiKey {
    /// An installation-wide key (no organization/server scope).
    pub fn is_global(&self) -> bool {
        self.organization_id.is_none() && self.server_id.is_none()
    }
}

/// A per-server click/open tracking domain. When a server has at least one
/// verified track domain, tracking URLs in its outgoing mail use it instead
/// of the installation-wide `dns.track_domain`. The domain must CNAME to
/// this installation so the public `/track/*` endpoints receive the hits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrackDomain {
    pub id: Id,
    pub uuid: String,
    pub server_id: Id,
    /// Full hostname, e.g. `track.acme.com`.
    pub name: String,
    pub verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct User {
    pub id: Id,
    pub uuid: String,
    pub email_address: String,
    pub first_name: String,
    pub last_name: String,
    pub admin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IpPool {
    pub id: Id,
    pub uuid: String,
    pub name: String,
    pub default: bool,
    /// Overrides `smtp_client.address_family` for mail sent from this pool
    /// (`dual_stack`, `prefer_ipv4`, `ipv4_only`, `ipv6_only`). `None` sends
    /// from each address's IPv4 value only, as pools always have.
    pub address_family: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IpAddress {
    pub id: Id,
    pub uuid: String,
    pub ip_pool_id: Id,
    pub ipv4: String,
    pub ipv6: Option<String>,
    pub hostname: String,
    pub priority: i32,
}

/// What the worker needs besides the bound IPv4 to send from a pool address:
/// the pool's address family and the address's IPv6 value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSource {
    pub address_family: Option<String>,
    pub ipv6: Option<String>,
}

/// The latest reverse-DNS check of one address a worker may send from
/// (`source_address_checks`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceAddressCheck {
    pub address: String,
    /// `ipv4` or `ipv6`.
    pub family: String,
    /// `pool` (an IP pool address) or `host` (what a worker host sends from
    /// for servers without a pool).
    pub origin: String,
    /// `pass`, `no_ptr`, `mismatch`, `lookup_failed` or `not_public`.
    pub status: String,
    /// The PTR names found.
    pub ptr: Vec<String>,
    pub detail: String,
    /// The host name of the worker that ran the check.
    pub checked_by: String,
    pub checked_at: chrono::DateTime<chrono::Utc>,
}

/// What one process reports about itself in the cluster topology
/// (`cluster_nodes`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeRegistration {
    /// Unique per process; for a worker its queue lock id (`locked_by`).
    pub instance_id: String,
    /// `web`, `smtp` or `worker`.
    pub role: String,
    /// `cluster.node_name`, else the host name.
    pub node_name: String,
    pub version: String,
    /// Role-specific facts (public addresses, threads, listeners, ...).
    pub details: serde_json::Value,
}

/// One registered process as stored, with its heartbeat times.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClusterNode {
    pub instance_id: String,
    pub role: String,
    pub node_name: String,
    pub version: String,
    pub details: serde_json::Value,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub last_seen_at: chrono::DateTime<chrono::Utc>,
    /// Set by a graceful shutdown.
    pub stopped_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The queue rows one worker holds right now, by queue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct NodeLeases {
    /// The worker's lock id (`locked_by`).
    pub locked_by: String,
    pub queued_messages: i64,
    pub webhook_requests: i64,
    pub lifecycle_events: i64,
    /// When the oldest of those locks was taken or last refreshed.
    pub oldest_lock_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The webhook event names Camelmailer can fire (the worker for delivery,
/// bounce and complaint events, the tracking endpoints for opens and
/// clicks, the server API for a cancelled hold). The only valid values for
/// [`Webhook::events`]; API validation and the webhook fan-out both use this
/// list, so it is the single source of truth.
pub const WEBHOOK_EVENTS: [&str; 9] = [
    "MessageSent",
    "MessageDelayed",
    "MessageDeliveryFailed",
    "MessageHeld",
    "MessageHoldCancelled",
    "MessageBounced",
    "MessageLoaded",
    "MessageLinkClicked",
    "MessageComplained",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Webhook {
    pub id: Id,
    pub uuid: String,
    pub server_id: Id,
    pub name: String,
    pub url: String,
    pub all_events: bool,
    pub enabled: bool,
    pub sign: bool,
    /// Event names this webhook subscribes to (see [`WEBHOOK_EVENTS`]).
    /// Empty = all events (backwards compatible).
    pub events: Vec<String>,
    /// Extra HTTP headers set on every delivery request (e.g.
    /// `Authorization`). Values are secrets — never log them.
    pub headers: std::collections::BTreeMap<String, String>,
}

impl Webhook {
    /// Should this webhook fire for `event`? (Enabled + subscribed; an
    /// empty `events` list subscribes to everything.)
    pub fn subscribes_to(&self, event: &str) -> bool {
        self.enabled && (self.events.is_empty() || self.events.iter().any(|e| e == event))
    }
}

/// A verified single sender address of a server: authorizes the exact
/// From address even when its domain is not a verified sending domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SenderAddress {
    pub id: Id,
    pub uuid: String,
    pub server_id: Id,
    pub email_address: String,
    /// Confirmed via the emailed verification token.
    pub verified: bool,
    /// Hash of the outstanding verification token (cleared on confirm).
    #[serde(skip_serializing)]
    pub verification_token_hash: Option<String>,
}

/// A message stream — a flat label grouping mail for a server
/// (transactional / broadcast / inbound). A config record, filtered by
/// `server_id`; not RLS-protected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageStream {
    pub id: Id,
    pub uuid: String,
    pub server_id: Id,
    pub name: String,
    pub permalink: String,
    pub stream_type: String,
    pub archived: bool,
    /// IP pool this stream sources outbound mail from (`None` = fall back to
    /// the server's pool). Lets broadcast streams send from separate IPs so
    /// marketing sends never share reputation with transactional mail.
    pub ip_pool_id: Option<Id>,
}

/// A message template — named subject/html/text bodies rendered with a
/// per-send model. A config record, filtered by `server_id`; not
/// RLS-protected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Template {
    pub id: Id,
    pub uuid: String,
    pub server_id: Id,
    pub name: String,
    pub permalink: String,
    pub subject: Option<String>,
    pub html_body: Option<String>,
    pub text_body: Option<String>,
    pub archived: bool,
    /// Layout the rendered bodies are wrapped in (None = no layout).
    pub layout_id: Option<Id>,
}

/// A reusable layout: wrapper HTML (and optionally text) around a
/// template's rendered body — the place for logos, postal addresses and
/// social links that every mail shares. The HTML wrapper must embed the
/// body via raw interpolation (`{{{ content }}}`), so the rendered
/// template HTML is not escaped a second time. A config record, filtered
/// by `server_id`; not RLS-protected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Layout {
    pub id: Id,
    pub uuid: String,
    pub server_id: Id,
    pub name: String,
    pub permalink: String,
    pub html_wrapper: String,
    pub text_wrapper: Option<String>,
}

/// A suppression-list entry. Tenant-scoped: lives under RLS in Postgres
/// (in the Ruby app this was a table in the per-server message database).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Suppression {
    pub id: Id,
    pub server_id: Id,
    #[serde(rename = "type")]
    pub suppression_type: String,
    pub address: String,
    pub reason: Option<String>,
    /// Stream this suppression is scoped to. `None` = server-wide (blocks
    /// every stream); `Some(id)` = only the given message stream.
    pub stream_id: Option<Id>,
}

/// A recorded opt-in (consent) for one (server, stream, address). Broadcast
/// streams may only send to an address with a `subscribed` row. Tenant-scoped:
/// lives under RLS in Postgres like [`Suppression`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Subscription {
    pub id: Id,
    pub server_id: Id,
    /// The broadcast stream this consent applies to (always set — a
    /// subscription is never server-wide).
    pub stream_id: Id,
    pub address: String,
    /// `subscribed` or `unsubscribed`.
    pub status: String,
    /// When the row was first created (Postgres default `now()`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Fields for creating (or upserting) a subscription.
#[derive(Debug, Clone)]
pub struct NewSubscription {
    pub server_id: Id,
    pub stream_id: Id,
    pub address: String,
    pub status: String,
}

/// A broadcast campaign — a first-class, planned send of one piece of content
/// to a broadcast stream's subscribers (its audience, via `stream_id`).
/// Creating a campaign records this row; it can start as a `draft` (editable,
/// not sent), a `scheduled` send (a `scheduled_at` the in-process scheduler
/// acts on), or go straight to `sending`. A background expansion produces one
/// message per recipient (each carrying `campaign_id`), updating `sent` as it
/// progresses. Status moves through `draft`/`scheduled` → `sending` → `sent`
/// (or `failed`), or `draft`/`scheduled` → `canceled`. Tenant-scoped like
/// [`Suppression`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Campaign {
    pub id: Id,
    pub server_id: Id,
    pub stream_id: Id,
    pub name: Option<String>,
    pub subject: Option<String>,
    pub from_address: Option<String>,
    pub html_body: Option<String>,
    pub text_body: Option<String>,
    /// `draft`, `scheduled`, `sending`, `sent`, `failed` or `canceled`.
    pub status: String,
    /// Recipient count captured at creation (the subscriber count then).
    pub total: i64,
    /// Recipients expanded into messages so far.
    pub sent: i64,
    /// When set on a `scheduled` campaign, the time the scheduler auto-sends it.
    pub scheduled_at: Option<chrono::DateTime<chrono::Utc>>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Fields for creating a campaign. `status` selects the initial lifecycle
/// state (`draft`, `scheduled` or `sending`); `scheduled_at` carries the send
/// time for a `scheduled` campaign. `sent` always starts at 0.
#[derive(Debug, Clone)]
pub struct NewCampaign {
    pub server_id: Id,
    pub stream_id: Id,
    pub name: Option<String>,
    pub subject: Option<String>,
    pub from_address: Option<String>,
    pub html_body: Option<String>,
    pub text_body: Option<String>,
    /// Recipient count captured at creation time.
    pub total: i64,
    /// Initial status: `draft`, `scheduled` or `sending`.
    pub status: String,
    /// The send time for a `scheduled` campaign (`None` otherwise).
    pub scheduled_at: Option<chrono::DateTime<chrono::Utc>>,
}
