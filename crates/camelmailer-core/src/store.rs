//! Storage abstraction over the main database.
//!
//! The Ruby implementation reaches straight into ActiveRecord from the SMTP
//! server (`Credential.where(...)`, `Server.where(token: ...)` etc.). Here
//! those lookups live behind the [`Store`] trait, with [`MemoryStore`] as the
//! in-memory implementation used by tests, and a MariaDB-backed
//! implementation to follow.

use crate::model::*;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

pub trait Store: Send + Sync {
    fn organization(&self, id: Id) -> Option<Organization>;
    fn server(&self, id: Id) -> Option<Server>;

    /// `Credential.where(type: "SMTP", key: password).first`
    fn find_smtp_credential_by_key(&self, key: &str) -> Option<Credential>;

    /// `Server.where(token: token).first`
    fn find_server_by_token(&self, token: &str) -> Option<Server>;

    /// `Route.where(token: token).first`, joined with server + domain
    fn find_route_by_token(&self, token: &str) -> Option<ResolvedRoute>;

    /// `Route.find_by_name_and_domain(name, domain)`
    fn find_route_by_name_and_domain(&self, name: &str, domain: &str) -> Option<ResolvedRoute>;

    /// SMTP-IP credentials sorted by prefix length descending; first whose
    /// CIDR contains `ip` wins (IPv4-mapped IPv6 addresses match their IPv4
    /// CIDRs).
    fn find_ip_credential(&self, ip: IpAddr) -> Option<Credential>;

    /// All SMTP credentials for a server (used by CRAM-MD5).
    fn smtp_credentials_for_server(&self, server_id: Id) -> Vec<Credential>;

    /// `Server.includes(:organization).where(organizations: { permalink: .. }, permalink: ..)`
    fn find_server_by_permalinks(
        &self,
        org_permalink: &str,
        server_permalink: &str,
    ) -> Option<Server>;

    /// `server.find_authenticated_domain_from_headers` — given the values of
    /// the From (and, if the server allows it, Sender) headers, find a
    /// verified domain owned by the server or its organization which matches
    /// every address in the header. Returns the domain's id.
    fn find_authenticated_domain(&self, server_id: Id, header_values: &[&str]) -> Option<Id>;

    /// Outgoing messages counted against the server's send limit in the
    /// current 30-day window. Combined with `Server::send_limit` this gives
    /// a [`crate::SendAllowance`]. Kept on the synchronous `Store` trait
    /// because the SMTP session checks it after `DATA`.
    fn send_usage(&self, server_id: Id) -> i64;

    /// The sending policy (monthly limit, suspension) of an organization.
    /// The SMTP session reads it for every authenticated submission.
    fn send_policy_for_organization(&self, organization_id: Id) -> crate::OrganizationPolicy;

    /// Outgoing messages of an organization, across all of its servers, in
    /// the current calendar month (UTC). Paired with
    /// [`crate::OrganizationPolicy::monthly_send_limit`] this gives the
    /// organization's [`crate::SendAllowance`].
    fn organization_month_usage(&self, organization_id: Id) -> i64;

    /// Does the server have a `__returnpath__` route?
    fn return_path_route_for_server(&self, server_id: Id) -> Option<ResolvedRoute>;

    /// Record a use of a credential (`credential.use` — bumps last_used_at).
    fn record_credential_use(&self, credential_id: Id);

    /// Per-address From authorization for SMTP submission: every address
    /// in the header values must be a confirmed sender address of the
    /// server (the counterpart of [`Store::find_authenticated_domain`]
    /// when no verified sending domain matches).
    fn find_confirmed_sender_address(&self, server_id: Id, header_values: &[&str]) -> bool;
}

/// Extract the bare address from a header value like `Name <addr@host>`
/// (ports `Postal::Helpers.strip_name_from_address`).
pub fn strip_name_from_address(value: &str) -> &str {
    if let (Some(start), Some(end)) = (value.find('<'), value.rfind('>')) {
        if start < end {
            return value[start + 1..end].trim();
        }
    }
    value.trim()
}

/// Longest-prefix matching of SMTP-IP credentials against a client address
/// (IPv4-mapped IPv6 clients match IPv4 CIDRs). Shared by the in-memory and
/// Postgres stores.
pub fn match_ip_credential(credentials: Vec<Credential>, ip: IpAddr) -> Option<Credential> {
    let mut candidates: Vec<(ipnet::IpNet, Credential)> = credentials
        .into_iter()
        .filter(|c| c.credential_type == CredentialType::SmtpIp)
        .filter_map(|c| {
            let net = c
                .key
                .parse::<ipnet::IpNet>()
                .or_else(|_| c.key.parse::<IpAddr>().map(ipnet::IpNet::from))
                .ok()?;
            Some((net, c))
        })
        .collect();
    // Longest prefix first, mirroring `sort_by { |c| c.ipaddr&.prefix }.reverse`
    candidates.sort_by_key(|c| std::cmp::Reverse(c.0.prefix_len()));
    candidates
        .into_iter()
        .find(|(net, _)| {
            if net.contains(&ip) {
                return true;
            }
            // an IPv4 CIDR should match the IPv4-mapped form of an IPv6 client
            if let (ipnet::IpNet::V4(net4), IpAddr::V6(ip6)) = (net, ip) {
                if let Some(mapped) = ip6.to_ipv4_mapped() {
                    return net4.contains(&mapped);
                }
            }
            false
        })
        .map(|(_, c)| c)
}

/// Count one stored outgoing message: the server's daily bucket, the
/// organization's monthly counter, and any usage threshold it crosses. The
/// in-memory analogue of the counting in the Postgres insert transaction.
pub(crate) fn count_outgoing(
    inner: &mut MemoryStoreInner,
    server_id: Id,
    at: chrono::DateTime<chrono::Utc>,
) {
    *inner
        .send_counters
        .entry((server_id, at.date_naive()))
        .or_insert(0) += 1;
    let Some(organization) = inner
        .servers
        .get(&server_id)
        .and_then(|server| inner.organizations.get(&server.organization_id))
        .cloned()
    else {
        return;
    };
    let month = crate::UsageMonth::of(at.date_naive());
    let counter = inner
        .organization_send_counters
        .entry((organization.id, month))
        .or_insert(0);
    *counter += 1;
    let sent = *counter;
    let limit = inner
        .organization_policies
        .get(&organization.id)
        .and_then(|policy| policy.monthly_send_limit);
    for threshold in crate::quota::reached_thresholds(sent, limit) {
        if inner
            .usage_alerts
            .insert((organization.id, month, threshold))
        {
            inner
                .lifecycle_events
                .push(crate::lifecycle::usage_threshold_event(
                    &organization,
                    month,
                    threshold,
                    sent,
                    limit.unwrap_or_default(),
                ));
        }
    }
}

#[derive(Default)]
pub(crate) struct MemoryStoreInner {
    /// Provider feedback snapshots and fetch state.
    pub(crate) feedback: crate::feedback::MemoryFeedback,
    /// Daily outgoing-message counts per server, the in-memory analogue of
    /// the `server_send_counters` table. Keyed by (server id, UTC date).
    pub(crate) send_counters: HashMap<(Id, chrono::NaiveDate), i64>,
    /// Monthly outgoing-message counts per organization, the in-memory
    /// analogue of `organization_send_counters`.
    pub(crate) organization_send_counters: HashMap<(Id, crate::UsageMonth), i64>,
    /// Usage thresholds already announced: (organization, month, percent).
    pub(crate) usage_alerts: std::collections::HashSet<(Id, crate::UsageMonth, u8)>,
    /// Organization quota and suspension (the `organizations` columns of
    /// migration 0047 in Postgres).
    pub(crate) organization_policies: HashMap<Id, crate::OrganizationPolicy>,
    /// The lifecycle-event outbox, in insertion order.
    pub(crate) lifecycle_events: Vec<crate::LifecycleEvent>,
    pub(crate) organizations: HashMap<Id, Organization>,
    /// Billing-provider customer ids keyed by organization id (the
    /// `organizations.billing_customer_id` column in Postgres).
    pub(crate) billing_customer_ids: HashMap<Id, String>,
    pub(crate) servers: HashMap<Id, Server>,
    pub(crate) domains: HashMap<Id, Domain>,
    pub(crate) routes: HashMap<Id, Route>,
    pub(crate) credentials: HashMap<Id, Credential>,
    pub(crate) credential_uses: HashMap<Id, u64>,
    /// SHA-256(key) -> record (record holds only the prefix for display; the
    /// map key is the token hash, never the plaintext).
    pub(crate) admin_api_keys: HashMap<String, AdminApiKey>,
    /// Per-server click/open tracking domains (config records, like routes).
    pub(crate) track_domains: HashMap<Id, TrackDomain>,
    pub(crate) users: HashMap<Id, User>,
    pub(crate) ip_pools: HashMap<Id, IpPool>,
    pub(crate) ip_addresses: HashMap<Id, IpAddress>,
    /// Latest reverse-DNS check per source address.
    pub(crate) source_address_checks: HashMap<String, SourceAddressCheck>,
    /// The cluster topology, by (instance id, role).
    pub(crate) cluster_nodes: HashMap<(String, String), ClusterNode>,
    /// The installation signing key `camelmailer initialize` generated
    /// (PEM); see [`crate::AdminStore::stored_signing_key`].
    pub(crate) stored_signing_key: Option<String>,
    pub(crate) webhooks: HashMap<Id, Webhook>,
    /// Verified single sender addresses (per-address From authorization).
    pub(crate) sender_addresses: HashMap<Id, SenderAddress>,
    pub(crate) suppressions: HashMap<Id, Suppression>,
    /// One-click unsubscribe tokens: (token, server_id, stream_id, address).
    /// Cross-tenant lookup table resolved by token alone.
    pub(crate) unsubscribe_tokens: Vec<(String, Id, Option<Id>, String)>,
    /// Opt-in consent rows keyed by id (tenant-scoped, like suppressions).
    pub(crate) subscriptions: HashMap<Id, Subscription>,
    /// Broadcast campaigns keyed by id (tenant-scoped, like suppressions).
    pub(crate) campaigns: HashMap<Id, Campaign>,
    /// Message id -> campaign id attribution (the in-memory analogue of the
    /// `messages.campaign_id` column).
    pub(crate) message_campaigns: HashMap<i64, Id>,
    /// HTTP-sent / stored messages, for the per-server read API tests.
    pub(crate) messages: Vec<crate::message::MessageRecord>,
    /// Delivery attempts keyed by message id (per-server read API tests).
    pub(crate) message_deliveries: Vec<(i64, crate::server_store::DeliveryRecord)>,
    /// Opens keyed by message id.
    pub(crate) message_opens: Vec<(i64, crate::server_store::ActivityEvent)>,
    /// Clicks keyed by message id.
    pub(crate) message_clicks: Vec<(i64, crate::server_store::ActivityEvent)>,
    /// Message streams (config; server-scoped).
    pub(crate) message_streams: HashMap<Id, MessageStream>,
    /// Message templates (config; server-scoped).
    pub(crate) templates: HashMap<Id, Template>,
    /// Reusable layouts wrapped around template bodies (config;
    /// server-scoped).
    pub(crate) layouts: HashMap<Id, crate::model::Layout>,
    /// Layout logo images keyed by layout id: (bytes, content_type). The
    /// in-memory analogue of the `layouts.logo`/`logo_content_type` columns.
    pub(crate) layout_logos: HashMap<Id, (Vec<u8>, String)>,
    /// Public message share links (cross-tenant lookup by token hash).
    pub(crate) message_shares: Vec<crate::server_store::MessageShare>,
    /// DMARC aggregate reports (tenant-scoped like messages).
    pub(crate) dmarc_reports: Vec<crate::dmarc::DmarcReport>,
    /// Report rows, keyed by owning server for tenant scoping.
    pub(crate) dmarc_records: Vec<(Id, crate::dmarc::DmarcRecordRow)>,
    /// Per-user authentication state (password digest, TOTP, lockout).
    pub(crate) user_auth: HashMap<Id, crate::auth::UserAuth>,
    /// Login sessions keyed by id.
    pub(crate) auth_sessions: HashMap<Id, crate::auth::AuthSession>,
    /// Organization memberships (RBAC).
    pub(crate) memberships: HashMap<Id, crate::auth::OrganizationMembership>,
    /// Pending/accepted organization invitations.
    pub(crate) invitations: HashMap<Id, crate::auth::Invitation>,
    /// Outstanding password-reset tokens: (user_id, token_hash, expires_at).
    pub(crate) password_resets: Vec<(Id, String, chrono::DateTime<chrono::Utc>)>,
    /// In-flight OIDC logins: state -> (pkce_verifier, nonce, expires_at).
    pub(crate) oidc_states: HashMap<String, (String, String, chrono::DateTime<chrono::Utc>)>,
    /// Social SSO account links: (provider, subject) -> user id.
    pub(crate) sso_identities: HashMap<(String, String), Id>,
    /// Registered WebAuthn credentials (passkeys) keyed by id.
    pub(crate) webauthn_credentials: HashMap<Id, crate::auth::WebAuthnCredential>,
    /// In-flight WebAuthn ceremonies: challenge key ->
    /// (user_id, state_json, expires_at).
    pub(crate) webauthn_states:
        HashMap<String, (Option<Id>, String, chrono::DateTime<chrono::Utc>)>,
    /// In-flight SAML logins: AuthnRequest id -> expires_at.
    pub(crate) saml_requests: HashMap<String, chrono::DateTime<chrono::Utc>>,
    /// Replay cache of consumed SAML assertion ids -> expires_at.
    pub(crate) saml_assertions: HashMap<String, chrono::DateTime<chrono::Utc>>,
    /// Authentication audit log, in insertion order.
    pub(crate) auth_events: Vec<crate::auth::AuthEvent>,
    /// Per-server API request log (metadata only), in insertion order.
    pub(crate) api_requests: Vec<crate::server_store::ApiRequestRecord>,
    /// Completed send operations keyed by (server id, SHA-256 key).
    pub(crate) idempotency_requests: HashMap<(Id, String), MemoryIdempotencyRecord>,
    /// Per-organization SSO connections (tenant OIDC/SAML/social).
    pub(crate) org_sso_connections: HashMap<Id, crate::org_sso::OrgSsoConnection>,
    /// Email domains organizations have claimed for SSO login routing.
    pub(crate) org_email_domains: HashMap<Id, crate::org_sso::OrgEmailDomain>,
    /// Delivery counters per (day, source address, provider).
    pub(crate) ip_delivery_stats: std::collections::BTreeMap<
        (
            chrono::NaiveDate,
            String,
            crate::delivery_stats::ProviderGroup,
        ),
        crate::delivery_stats::IpDeliveryStat,
    >,
    /// Warm-up mode and profile set on an address / a pool.
    pub(crate) warmup_address_settings: HashMap<
        Id,
        (
            crate::warmup::WarmupMode,
            Option<crate::warmup::WarmupProfile>,
        ),
    >,
    pub(crate) warmup_pool_settings: HashMap<
        Id,
        (
            crate::warmup::WarmupMode,
            Option<crate::warmup::WarmupProfile>,
        ),
    >,
    pub(crate) warmup_states:
        HashMap<(Id, crate::delivery_stats::ProviderGroup), crate::warmup::WarmupState>,
    pub(crate) warmup_usage:
        HashMap<(chrono::NaiveDate, Id, crate::delivery_stats::ProviderGroup), i64>,
    pub(crate) warmup_log: Vec<crate::warmup::WarmupLogEntry>,
    /// The address that sent each accepted message, and when.
    pub(crate) message_sources: HashMap<
        i64,
        (
            crate::delivery_stats::IpComplaint,
            chrono::DateTime<chrono::Utc>,
        ),
    >,
}

pub(crate) struct MemoryIdempotencyRecord {
    request_hash: String,
    operation: String,
    response: crate::server_store::SendOperationResult,
    expires_at: chrono::DateTime<chrono::Utc>,
}

/// A thread-safe in-memory [`Store`].
#[derive(Default)]
pub struct MemoryStore {
    pub(crate) inner: RwLock<MemoryStoreInner>,
    next_id: AtomicU64,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self {
            inner: RwLock::default(),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn next_id(&self) -> Id {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    pub fn insert_organization(&self, organization: Organization) -> Organization {
        let mut inner = self.inner.write().unwrap();
        inner
            .organizations
            .insert(organization.id, organization.clone());
        organization
    }

    pub fn insert_server(&self, server: Server) -> Server {
        let mut inner = self.inner.write().unwrap();
        inner.servers.insert(server.id, server.clone());
        server
    }

    pub fn insert_domain(&self, domain: Domain) -> Domain {
        let mut inner = self.inner.write().unwrap();
        inner.domains.insert(domain.id, domain.clone());
        domain
    }

    pub fn insert_route(&self, route: Route) -> Route {
        let mut inner = self.inner.write().unwrap();
        inner.routes.insert(route.id, route.clone());
        route
    }

    pub fn insert_credential(&self, credential: Credential) -> Credential {
        let mut inner = self.inner.write().unwrap();
        inner.credentials.insert(credential.id, credential.clone());
        credential
    }

    /// Insert or replace a sender address (test seeding).
    pub fn insert_sender_address(&self, address: SenderAddress) -> SenderAddress {
        let mut inner = self.inner.write().unwrap();
        inner.sender_addresses.insert(address.id, address.clone());
        address
    }

    pub fn delete_organization(&self, id: Id) -> bool {
        let mut inner = self.inner.write().unwrap();
        inner.billing_customer_ids.remove(&id);
        inner.organization_policies.remove(&id);
        inner
            .organization_send_counters
            .retain(|(organization_id, _), _| *organization_id != id);
        inner
            .usage_alerts
            .retain(|(organization_id, _, _)| *organization_id != id);
        inner.organizations.remove(&id).is_some()
    }

    pub fn delete_server(&self, id: Id) -> bool {
        self.inner.write().unwrap().servers.remove(&id).is_some()
    }

    pub fn delete_domain(&self, id: Id) -> bool {
        let mut inner = self.inner.write().unwrap();
        let removed = inner.domains.remove(&id).is_some();
        // Mirror the `routes.domain_id … ON DELETE SET NULL` foreign key: a
        // route that targeted this domain survives with a null domain, rather
        // than dangling at a now-missing row.
        for route in inner.routes.values_mut() {
            if route.domain_id == Some(id) {
                route.domain_id = None;
            }
        }
        removed
    }

    pub fn organizations(&self) -> Vec<Organization> {
        let mut all: Vec<_> = self
            .inner
            .read()
            .unwrap()
            .organizations
            .values()
            .cloned()
            .collect();
        all.sort_by_key(|o| o.id);
        all
    }

    pub fn servers(&self) -> Vec<Server> {
        let mut all: Vec<_> = self
            .inner
            .read()
            .unwrap()
            .servers
            .values()
            .cloned()
            .collect();
        all.sort_by_key(|s| s.id);
        all
    }

    pub fn domains(&self) -> Vec<Domain> {
        let mut all: Vec<_> = self
            .inner
            .read()
            .unwrap()
            .domains
            .values()
            .cloned()
            .collect();
        all.sort_by_key(|d| d.id);
        all
    }

    pub fn domain(&self, id: Id) -> Option<Domain> {
        self.inner.read().unwrap().domains.get(&id).cloned()
    }

    pub fn insert_admin_api_key(&self, key: &str) -> AdminApiKey {
        self.insert_admin_api_key_named("api-key", key)
    }

    pub fn insert_admin_api_key_named(&self, name: &str, key: &str) -> AdminApiKey {
        self.insert_admin_api_key_scoped(name, key, None, None)
    }

    pub fn insert_admin_api_key_scoped(
        &self,
        name: &str,
        key: &str,
        organization_id: Option<Id>,
        server_id: Option<Id>,
    ) -> AdminApiKey {
        let record = AdminApiKey {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            name: name.to_string(),
            key_prefix: key.chars().take(6).collect(),
            organization_id,
            server_id,
        };
        // Keyed by the SHA-256 hash, never the plaintext: the store mirrors
        // sessions/invitations and never holds a working key.
        self.inner
            .write()
            .unwrap()
            .admin_api_keys
            .insert(crate::auth::hash_token(key), record.clone());
        record
    }

    pub fn admin_api_key_exists(&self, key: &str) -> bool {
        self.inner
            .read()
            .unwrap()
            .admin_api_keys
            .contains_key(&crate::auth::hash_token(key))
    }

    /// Resolve a presented key to its record (scope included), by hash.
    pub fn admin_api_key_lookup(&self, key: &str) -> Option<AdminApiKey> {
        self.inner
            .read()
            .unwrap()
            .admin_api_keys
            .get(&crate::auth::hash_token(key))
            .cloned()
    }

    /// Store an accepted outbound message as a read-model record and return
    /// its public identity (in-memory analogue of the Postgres insert path).
    pub fn insert_message_record(
        &self,
        message: crate::message::QueuedMessage,
    ) -> crate::message::SentMessage {
        let (record, sent) = self.build_message_record(message);
        let mut inner = self.inner.write().unwrap();
        if record.scope == "outgoing" {
            count_outgoing(&mut inner, record.server_id, record.created_at);
        }
        inner.messages.push(record);
        sent
    }

    /// The lifecycle events queued so far (tests).
    pub fn lifecycle_events(&self) -> Vec<crate::LifecycleEvent> {
        self.inner.read().unwrap().lifecycle_events.clone()
    }

    fn build_message_record(
        &self,
        message: crate::message::QueuedMessage,
    ) -> (crate::message::MessageRecord, crate::message::SentMessage) {
        let id = self.next_id() as i64;
        let token = crate::token::generate_token(12);
        let record = crate::message::MessageRecord {
            id,
            token: token.clone(),
            server_id: message.server_id,
            scope: match message.scope {
                crate::message::MessageScope::Incoming => "incoming".into(),
                crate::message::MessageScope::Outgoing => "outgoing".into(),
            },
            rcpt_to: message.rcpt_to.clone(),
            mail_from: message.mail_from,
            subject: crate::message::header_value(&message.raw_message, "subject"),
            message_id_header: crate::message::header_value(&message.raw_message, "message-id"),
            tag: message.tag,
            status: "Pending".into(),
            bounce: message.bounce,
            bounce_for_id: None,
            bounce_correlated_at: None,
            bounce_category: None,
            spam_status: "NotChecked".into(),
            spam_score: 0.0,
            held: false,
            threat: false,
            size: message.raw_message.len() as i64,
            metadata: message.metadata,
            stream_id: message.stream_id,
            campaign_id: None,
            bypassed: false,
            created_at: chrono::Utc::now(),
            raw_message: message.raw_message,
        };
        let sent = crate::message::SentMessage {
            id,
            token,
            rcpt_to: message.rcpt_to,
        };
        (record, sent)
    }

    pub fn idempotency_result(
        &self,
        server_id: Id,
        request: &crate::server_store::IdempotencyRequest,
    ) -> crate::server_store::IdempotencyLookup {
        let inner = self.inner.read().unwrap();
        let Some(record) = inner
            .idempotency_requests
            .get(&(server_id, request.key_hash.clone()))
        else {
            return crate::server_store::IdempotencyLookup::New;
        };
        if record.expires_at <= chrono::Utc::now() {
            return crate::server_store::IdempotencyLookup::New;
        }
        if record.request_hash != request.request_hash || record.operation != request.operation {
            return crate::server_store::IdempotencyLookup::Conflict;
        }
        crate::server_store::IdempotencyLookup::Replay(record.response.clone())
    }

    pub fn insert_send_operation(
        &self,
        server_id: Id,
        plan: Vec<crate::server_store::SendPlanItem>,
        idempotency: Option<crate::server_store::IdempotencyRequest>,
    ) -> crate::server_store::StoreSendOutcome {
        let mut inner = self.inner.write().unwrap();

        if let Some(request) = &idempotency {
            let cache_key = (server_id, request.key_hash.clone());
            if let Some(record) = inner.idempotency_requests.get(&cache_key) {
                if record.expires_at > chrono::Utc::now() {
                    if record.request_hash == request.request_hash
                        && record.operation == request.operation
                    {
                        return crate::server_store::StoreSendOutcome::Replayed(
                            record.response.clone(),
                        );
                    }
                    return crate::server_store::StoreSendOutcome::Conflict;
                }
            }
            inner.idempotency_requests.remove(&cache_key);
        }

        let mut items = Vec::with_capacity(plan.len());
        for item in plan {
            match item {
                crate::server_store::SendPlanItem::Messages(messages) => {
                    let mut recipients = Vec::with_capacity(messages.len());
                    for planned in messages {
                        if let Some(token) = planned.unsubscribe_token {
                            inner.unsubscribe_tokens.push((
                                token.token,
                                server_id,
                                token.stream_id,
                                token.address,
                            ));
                        }
                        let message = planned.message;
                        debug_assert_eq!(message.server_id, server_id);
                        let (record, sent) = self.build_message_record(message);
                        if record.scope == "outgoing" {
                            count_outgoing(&mut inner, record.server_id, record.created_at);
                        }
                        inner.messages.push(record);
                        recipients.push(sent);
                    }
                    items.push(crate::server_store::SendOperationItem::Success(
                        crate::server_store::StoredSendResult {
                            message_id: recipients.first().map(|message| message.id),
                            recipients,
                        },
                    ));
                }
                crate::server_store::SendPlanItem::Error { code, message } => {
                    items.push(crate::server_store::SendOperationItem::Error { code, message });
                }
            }
        }
        let response = crate::server_store::SendOperationResult { items };
        if let Some(request) = idempotency {
            inner.idempotency_requests.insert(
                (server_id, request.key_hash),
                MemoryIdempotencyRecord {
                    request_hash: request.request_hash,
                    operation: request.operation,
                    response: response.clone(),
                    expires_at: request.expires_at,
                },
            );
        }
        crate::server_store::StoreSendOutcome::Stored(response)
    }

    pub fn prune_idempotency_requests_at(&self, now: chrono::DateTime<chrono::Utc>) -> u64 {
        let mut inner = self.inner.write().unwrap();
        let before = inner.idempotency_requests.len();
        inner
            .idempotency_requests
            .retain(|_, record| record.expires_at > now);
        (before - inner.idempotency_requests.len()) as u64
    }

    /// Import a historical message as a completed record WITHOUT queuing it
    /// (the in-memory analogue of the Postgres import path). Inserts the
    /// message with its original `created_at` and a status derived from the
    /// imported deliveries, then attaches the deliveries, opens and clicks —
    /// so a read-back reflects them. Nothing is enqueued. Returns the new id.
    pub fn import_message_record(
        &self,
        message: crate::server_store::ImportMessage,
    ) -> Result<i64, crate::admin_store::StoreError> {
        // Validate every delivery status before writing anything (parity with
        // the Postgres CHECK constraint the tenant transaction would hit).
        for delivery in &message.deliveries {
            if !crate::server_store::is_valid_delivery_status(&delivery.status) {
                return Err(crate::admin_store::StoreError::Other(format!(
                    "invalid delivery status: {:?}",
                    delivery.status
                )));
            }
        }

        let status = message.resulting_status().to_string();
        let held = status == "Held";
        let id = self.next_id() as i64;
        let token = crate::token::generate_token(12);
        let record = crate::message::MessageRecord {
            id,
            token,
            server_id: message.server_id,
            scope: message.scope.as_str().into(),
            rcpt_to: message.rcpt_to,
            mail_from: message.mail_from,
            subject: crate::message::header_value(&message.raw_message, "subject"),
            message_id_header: crate::message::header_value(&message.raw_message, "message-id"),
            tag: message.tag,
            status,
            bounce: message.bounce,
            bounce_for_id: None,
            bounce_correlated_at: None,
            bounce_category: None,
            spam_status: "NotChecked".into(),
            spam_score: 0.0,
            held,
            threat: false,
            size: message.raw_message.len() as i64,
            metadata: None,
            stream_id: None,
            campaign_id: None,
            bypassed: false,
            created_at: message.created_at,
            raw_message: message.raw_message,
        };

        let mut inner = self.inner.write().unwrap();
        inner.messages.push(record);
        for delivery in message.deliveries {
            let delivery_id = self.next_id() as i64;
            inner.message_deliveries.push((
                id,
                crate::server_store::DeliveryRecord {
                    id: delivery_id,
                    status: delivery.status,
                    details: delivery.details,
                    output: delivery.output,
                    sent_with_ssl: delivery.sent_with_ssl,
                    created_at: delivery.created_at,
                },
            ));
        }
        for open in message.opens {
            inner.message_opens.push((
                id,
                crate::server_store::ActivityEvent {
                    ip_address: open.ip,
                    user_agent: open.user_agent,
                    url: None,
                    created_at: open.created_at,
                },
            ));
        }
        for click in message.clicks {
            inner.message_clicks.push((
                id,
                crate::server_store::ActivityEvent {
                    ip_address: None,
                    user_agent: None,
                    url: Some(click.url),
                    created_at: click.created_at,
                },
            ));
        }
        Ok(id)
    }

    /// Insert a campaign record (honoring `new.status`/`scheduled_at`, `sent =
    /// 0`) and return it.
    pub fn insert_campaign(&self, new: crate::model::NewCampaign) -> crate::model::Campaign {
        let id = self.next_id();
        let campaign = crate::model::Campaign {
            id,
            server_id: new.server_id,
            stream_id: new.stream_id,
            name: new.name,
            subject: new.subject,
            from_address: new.from_address,
            html_body: new.html_body,
            text_body: new.text_body,
            status: new.status,
            total: new.total,
            sent: 0,
            scheduled_at: new.scheduled_at,
            created_at: Some(chrono::Utc::now()),
            completed_at: None,
        };
        self.inner
            .write()
            .unwrap()
            .campaigns
            .insert(id, campaign.clone());
        campaign
    }

    /// Override a stored message's delivery status (test seeding).
    pub fn set_message_status(&self, message_id: i64, status: &str) {
        let mut inner = self.inner.write().unwrap();
        if let Some(message) = inner.messages.iter_mut().find(|m| m.id == message_id) {
            message.status = status.to_string();
            if status == "Bounced" {
                message.bounce = true;
            }
        }
    }

    /// Empty a stored message's content, as data retention does (test
    /// seeding).
    pub fn purge_message_content(&self, message_id: i64) {
        let mut inner = self.inner.write().unwrap();
        if let Some(message) = inner.messages.iter_mut().find(|m| m.id == message_id) {
            message.raw_message.clear();
        }
    }

    /// Set a message's bounce category (the in-memory analogue of the
    /// worker persisting the classification on a terminal failure).
    pub fn set_bounce_category(&self, message_id: i64, category: crate::bounce::BounceCategory) {
        let mut inner = self.inner.write().unwrap();
        if let Some(message) = inner.messages.iter_mut().find(|m| m.id == message_id) {
            message.bounce_category = Some(category.as_str().to_string());
        }
    }

    /// Link a stored bounce to its original message (test seeding).
    pub fn set_bounce_for_id(&self, message_id: i64, original_message_id: i64) {
        let mut inner = self.inner.write().unwrap();
        if let Some(message) = inner.messages.iter_mut().find(|m| m.id == message_id) {
            message.bounce_for_id = Some(original_message_id);
            message.bounce_correlated_at = Some(chrono::Utc::now());
        }
    }

    /// Override a message's created_at (test seeding for time windows).
    pub fn set_message_created_at(&self, message_id: i64, at: chrono::DateTime<chrono::Utc>) {
        let mut inner = self.inner.write().unwrap();
        if let Some(message) = inner.messages.iter_mut().find(|m| m.id == message_id) {
            message.created_at = at;
        }
    }

    /// All stored messages for a server (test read model).
    pub fn messages_for(&self, server_id: Id) -> Vec<crate::message::MessageRecord> {
        self.inner
            .read()
            .unwrap()
            .messages
            .iter()
            .filter(|m| m.server_id == server_id)
            .cloned()
            .collect()
    }

    /// Server's messages matching a filter, newest first (test read model).
    pub fn messages_filtered(
        &self,
        server_id: Id,
        filter: &crate::server_store::MessageFilter,
    ) -> Vec<crate::message::MessageRecord> {
        let query = filter.query.as_deref().map(str::to_lowercase);
        let mut matched: Vec<_> = self
            .inner
            .read()
            .unwrap()
            .messages
            .iter()
            .filter(|m| m.server_id == server_id)
            .filter(|m| filter.scope.as_deref().is_none_or(|s| m.scope == s))
            .filter(|m| filter.status.as_deref().is_none_or(|s| m.status == s))
            .filter(|m| {
                filter
                    .tag
                    .as_deref()
                    .is_none_or(|t| m.tag.as_deref() == Some(t))
            })
            .filter(|m| filter.stream_id.is_none_or(|s| m.stream_id == Some(s)))
            .filter(|m| filter.campaign_id.is_none_or(|c| m.campaign_id == Some(c)))
            .filter(|m| {
                filter
                    .rcpt_to
                    .as_deref()
                    .is_none_or(|r| m.rcpt_to.eq_ignore_ascii_case(r))
            })
            .filter(|m| filter.from.is_none_or(|from| m.created_at >= from))
            .filter(|m| filter.to.is_none_or(|to| m.created_at <= to))
            .filter(|m| {
                query.as_deref().is_none_or(|q| {
                    m.subject
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(q))
                        || m.rcpt_to.to_lowercase().contains(q)
                })
            })
            .cloned()
            .collect();
        matched.sort_by_key(|m| std::cmp::Reverse(m.id));
        matched
    }

    /// Distinct outgoing recipients over a window (test read model, the
    /// analogue of the single Postgres aggregate in `camelmailer-db`).
    pub fn recipients_for(
        &self,
        server_id: Id,
        filter: &crate::server_store::RecipientFilter,
    ) -> crate::server_store::RecipientPage {
        use crate::server_store::{RecipientPage, RecipientSort, RecipientSummary};
        use std::collections::HashMap;
        let inner = self.inner.read().unwrap();
        let query = filter.query.as_deref().map(str::to_lowercase);
        let address = filter.address.as_deref().map(str::to_lowercase);
        let mut groups: HashMap<String, RecipientSummary> = HashMap::new();
        let mut message_owner: HashMap<i64, String> = HashMap::new();
        // (created_at, id) of each group's latest message
        let mut latest: HashMap<String, (chrono::DateTime<chrono::Utc>, i64)> = HashMap::new();
        for m in inner.messages.iter().filter(|m| {
            m.server_id == server_id
                && m.scope == "outgoing"
                && m.created_at >= filter.from
                && m.created_at <= filter.to
        }) {
            let key = m.rcpt_to.to_lowercase();
            if query.as_deref().is_some_and(|q| !key.contains(q)) {
                continue;
            }
            if address.as_deref().is_some_and(|a| key != a) {
                continue;
            }
            message_owner.insert(m.id, key.clone());
            let entry = groups
                .entry(key.clone())
                .or_insert_with(|| RecipientSummary {
                    address: m.rcpt_to.clone(),
                    messages: 0,
                    sent: 0,
                    pending: 0,
                    held: 0,
                    soft_fail: 0,
                    hard_fail: 0,
                    bounced: 0,
                    opens: 0,
                    clicks: 0,
                    first_message_at: m.created_at,
                    last_message_at: m.created_at,
                    latest_status: m.status.clone(),
                    latest_message_id: m.id,
                });
            entry.messages += 1;
            match m.status.as_str() {
                "Sent" => entry.sent += 1,
                "Pending" => entry.pending += 1,
                "Held" => entry.held += 1,
                "SoftFail" => entry.soft_fail += 1,
                "HardFail" => entry.hard_fail += 1,
                "Bounced" => entry.bounced += 1,
                _ => {}
            }
            entry.first_message_at = entry.first_message_at.min(m.created_at);
            let newest = latest.entry(key).or_insert((m.created_at, m.id));
            if (m.created_at, m.id) >= *newest {
                *newest = (m.created_at, m.id);
                entry.last_message_at = m.created_at;
                entry.latest_status = m.status.clone();
                entry.latest_message_id = m.id;
                entry.address = m.rcpt_to.clone();
            }
        }
        for (message_id, _) in &inner.message_opens {
            if let Some(entry) = message_owner
                .get(message_id)
                .and_then(|k| groups.get_mut(k))
            {
                entry.opens += 1;
            }
        }
        for (message_id, _) in &inner.message_clicks {
            if let Some(entry) = message_owner
                .get(message_id)
                .and_then(|k| groups.get_mut(k))
            {
                entry.clicks += 1;
            }
        }
        let mut rows: Vec<RecipientSummary> = groups
            .into_values()
            .filter(|r| {
                filter
                    .status
                    .as_deref()
                    .is_none_or(|s| r.latest_status == s)
            })
            .collect();
        rows.sort_by(|a, b| {
            let primary = match filter.sort {
                RecipientSort::LastActivity => b.last_message_at.cmp(&a.last_message_at),
                RecipientSort::Messages => b.messages.cmp(&a.messages),
            };
            primary.then_with(|| a.address.to_lowercase().cmp(&b.address.to_lowercase()))
        });
        let total = rows.len() as i64;
        let total_messages = rows.iter().map(|r| r.messages).sum();
        let recipients = rows
            .into_iter()
            .skip(filter.offset as usize)
            .take(filter.limit as usize)
            .collect();
        RecipientPage {
            recipients,
            total,
            total_messages,
        }
    }

    /// One message by id, scoped to the server (test read model).
    pub fn message_for(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Option<crate::message::MessageRecord> {
        self.inner
            .read()
            .unwrap()
            .messages
            .iter()
            .find(|m| m.server_id == server_id && m.id == message_id)
            .cloned()
    }

    fn message_belongs_to(&self, server_id: Id, message_id: i64) -> bool {
        self.inner
            .read()
            .unwrap()
            .messages
            .iter()
            .any(|m| m.server_id == server_id && m.id == message_id)
    }

    /// Attach a delivery attempt to a message (test seeding).
    pub fn insert_delivery_record(
        &self,
        message_id: i64,
        delivery: crate::server_store::DeliveryRecord,
    ) {
        self.inner
            .write()
            .unwrap()
            .message_deliveries
            .push((message_id, delivery));
    }

    /// Attach an open to a message (test seeding).
    pub fn insert_open_record(&self, message_id: i64, open: crate::server_store::ActivityEvent) {
        self.inner
            .write()
            .unwrap()
            .message_opens
            .push((message_id, open));
    }

    /// Attach a click to a message (test seeding).
    pub fn insert_click_record(&self, message_id: i64, click: crate::server_store::ActivityEvent) {
        self.inner
            .write()
            .unwrap()
            .message_clicks
            .push((message_id, click));
    }

    /// Delivery attempts for a message, tenant-scoped (test read model).
    pub fn deliveries_for(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Vec<crate::server_store::DeliveryRecord> {
        if !self.message_belongs_to(server_id, message_id) {
            return Vec::new();
        }
        self.inner
            .read()
            .unwrap()
            .message_deliveries
            .iter()
            .filter(|(id, _)| *id == message_id)
            .map(|(_, d)| d.clone())
            .collect()
    }

    /// Opens for a message, tenant-scoped (test read model).
    pub fn opens_for(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Vec<crate::server_store::ActivityEvent> {
        if !self.message_belongs_to(server_id, message_id) {
            return Vec::new();
        }
        self.inner
            .read()
            .unwrap()
            .message_opens
            .iter()
            .filter(|(id, _)| *id == message_id)
            .map(|(_, e)| e.clone())
            .collect()
    }

    /// Clicks for a message, tenant-scoped (test read model).
    pub fn clicks_for(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Vec<crate::server_store::ActivityEvent> {
        if !self.message_belongs_to(server_id, message_id) {
            return Vec::new();
        }
        self.inner
            .read()
            .unwrap()
            .message_clicks
            .iter()
            .filter(|(id, _)| *id == message_id)
            .map(|(_, e)| e.clone())
            .collect()
    }

    /// Aggregate message + engagement counters for a server (test read model).
    pub fn message_stats_for(
        &self,
        server_id: Id,
        filter: &crate::server_store::StatsFilter,
    ) -> crate::server_store::MessageStats {
        use std::collections::HashSet;
        let inner = self.inner.read().unwrap();
        let ids: HashSet<i64> = inner
            .messages
            .iter()
            .filter(|m| m.server_id == server_id)
            .filter(|m| filter.from.is_none_or(|from| m.created_at >= from))
            .filter(|m| filter.to.is_none_or(|to| m.created_at <= to))
            .filter(|m| {
                filter
                    .tag
                    .as_deref()
                    .is_none_or(|tag| m.tag.as_deref() == Some(tag))
            })
            .map(|m| m.id)
            .collect();

        let mut stats = crate::server_store::MessageStats::default();
        for message in inner.messages.iter().filter(|m| ids.contains(&m.id)) {
            stats.total += 1;
            match message.scope.as_str() {
                "incoming" => stats.incoming += 1,
                _ => stats.outgoing += 1,
            }
            match message.status.as_str() {
                "Sent" => stats.sent += 1,
                "Held" => stats.held += 1,
                "SoftFail" => stats.soft_fail += 1,
                "HardFail" => stats.hard_fail += 1,
                "Bounced" => stats.bounced += 1,
                "Pending" => stats.pending += 1,
                _ => {}
            }
            // A correlated inbound DSN is bookkeeping for the original
            // message's bounce. The durable marker survives retention
            // removing the original and clearing bounce_for_id.
            if message.bounce && message.bounce_correlated_at.is_some() {
                continue;
            }
            match message.bounce_category.as_deref() {
                Some("hard") => stats.bounces_hard += 1,
                Some("soft") => stats.bounces_soft += 1,
                Some("undetermined") => stats.bounces_undetermined += 1,
                Some(_) => {}
                // unclassified bounces count as undetermined
                None if message.bounce || message.status == "Bounced" => {
                    stats.bounces_undetermined += 1
                }
                None => {}
            }
        }

        let opens_for: HashSet<i64> = inner
            .message_opens
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .map(|(id, _)| *id)
            .collect();
        stats.opens = inner
            .message_opens
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .count() as i64;
        stats.unique_opens = opens_for.len() as i64;

        let clicks_for: HashSet<i64> = inner
            .message_clicks
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .map(|(id, _)| *id)
            .collect();
        stats.clicks = inner
            .message_clicks
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .count() as i64;
        stats.unique_clicks = clicks_for.len() as i64;
        stats
    }

    /// Traffic counters over three nested windows (test read model, the
    /// analogue of the single Postgres aggregate).
    pub fn message_volume_for(
        &self,
        server_id: Id,
        windows: crate::server_store::VolumeWindows,
    ) -> crate::server_store::MessageVolume {
        let inner = self.inner.read().unwrap();
        let mut volume = crate::server_store::MessageVolume::default();
        for message in inner
            .messages
            .iter()
            .filter(|m| m.server_id == server_id && m.created_at >= windows.month)
        {
            for counters in [
                Some(&mut volume.month),
                (message.created_at >= windows.week).then_some(&mut volume.week),
                (message.created_at >= windows.day).then_some(&mut volume.day),
            ]
            .into_iter()
            .flatten()
            {
                counters.total += 1;
                match message.scope.as_str() {
                    "incoming" => counters.incoming += 1,
                    _ => counters.outgoing += 1,
                }
                match message.status.as_str() {
                    "Sent" => counters.sent += 1,
                    "Held" => counters.held += 1,
                    "HardFail" | "SoftFail" => counters.failed += 1,
                    "Bounced" => counters.bounced += 1,
                    _ => {}
                }
            }
            volume.first_message_at = Some(match volume.first_message_at {
                Some(first) => first.min(message.created_at),
                None => message.created_at,
            });
            volume.last_message_at = Some(match volume.last_message_at {
                Some(last) => last.max(message.created_at),
                None => message.created_at,
            });
        }
        volume
    }

    /// Pending-outbound queue depth per destination domain (test read model,
    /// derived from `Pending` outgoing messages as the queue proxy).
    pub fn delivery_stats_for(&self, server_id: Id) -> crate::server_store::DeliveryStats {
        use std::collections::BTreeMap;
        let inner = self.inner.read().unwrap();
        let mut per_domain: BTreeMap<String, i64> = BTreeMap::new();
        for message in inner
            .messages
            .iter()
            .filter(|m| m.server_id == server_id && m.scope == "outgoing" && m.status == "Pending")
        {
            let domain = message
                .rcpt_to
                .rsplit_once('@')
                .map(|(_, d)| d.to_string())
                .unwrap_or_default();
            *per_domain.entry(domain).or_insert(0) += 1;
        }
        let queued = per_domain.values().sum();
        let domains = per_domain
            .into_iter()
            .map(|(domain, count)| crate::server_store::QueuedDomain { domain, count })
            .collect();
        crate::server_store::DeliveryStats { queued, domains }
    }

    /// Persist a message share link (in-memory analogue of the Postgres
    /// insert; only the token hash arrives here).
    pub fn insert_message_share(
        &self,
        new: crate::server_store::NewMessageShare,
    ) -> crate::server_store::MessageShare {
        let share = crate::server_store::MessageShare {
            id: self.next_id() as i64,
            server_id: new.server_id,
            message_id: new.message_id,
            token_hash: new.token_hash,
            expires_at: new.expires_at,
            created_at: chrono::Utc::now(),
        };
        self.inner
            .write()
            .unwrap()
            .message_shares
            .push(share.clone());
        share
    }

    /// Resolve a share token hash to its record (cross-tenant lookup).
    pub fn find_message_share(
        &self,
        token_hash: &str,
    ) -> Option<crate::server_store::MessageShare> {
        self.inner
            .read()
            .unwrap()
            .message_shares
            .iter()
            .find(|share| share.token_hash == token_hash)
            .cloned()
    }

    /// Tags used by a server's messages since `since`, with counts, most
    /// used first (ties by tag name) — the read model of `GET /tags`.
    pub fn tags_for(
        &self,
        server_id: Id,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Vec<crate::server_store::TagCount> {
        use std::collections::BTreeMap;
        let inner = self.inner.read().unwrap();
        let mut counts: BTreeMap<String, i64> = BTreeMap::new();
        for message in inner
            .messages
            .iter()
            .filter(|m| m.server_id == server_id && m.created_at >= since)
        {
            if let Some(tag) = &message.tag {
                *counts.entry(tag.clone()).or_insert(0) += 1;
            }
        }
        let mut tags: Vec<_> = counts
            .into_iter()
            .map(|(tag, count)| crate::server_store::TagCount { tag, count })
            .collect();
        tags.sort_by(|a, b| b.count.cmp(&a.count).then(a.tag.cmp(&b.tag)));
        tags
    }

    /// Append one API request-log entry.
    pub fn insert_api_request(&self, new: crate::server_store::NewApiRequest) {
        let id = self.next_id() as i64;
        let mut inner = self.inner.write().unwrap();
        inner
            .api_requests
            .push(crate::server_store::ApiRequestRecord {
                id,
                server_id: new.server_id,
                method: new.method,
                path: new.path,
                status_code: new.status_code,
                duration_ms: new.duration_ms,
                user_agent: new.user_agent,
                created_at: chrono::Utc::now(),
            });
    }

    /// A server's logged API requests matching the filter, newest first.
    pub fn api_requests_for(
        &self,
        server_id: Id,
        filter: &crate::server_store::ApiRequestFilter,
    ) -> Vec<crate::server_store::ApiRequestRecord> {
        let mut requests: Vec<_> = self
            .inner
            .read()
            .unwrap()
            .api_requests
            .iter()
            .filter(|r| r.server_id == server_id && filter.matches(r))
            .cloned()
            .collect();
        requests.sort_by_key(|r| std::cmp::Reverse(r.id));
        requests
    }

    /// Delete API request-log entries older than the cutoff (all servers);
    /// returns how many were removed.
    pub fn prune_api_requests_before(&self, older_than: chrono::DateTime<chrono::Utc>) -> u64 {
        let mut inner = self.inner.write().unwrap();
        let before = inner.api_requests.len();
        inner.api_requests.retain(|r| r.created_at >= older_than);
        (before - inner.api_requests.len()) as u64
    }

    /// Delete stored messages older than the cutoff (all servers), together
    /// with their deliveries, opens and clicks. Returns how many messages
    /// were removed — the in-memory analogue of [`ServerStore::prune_messages`].
    pub fn prune_messages_before(&self, older_than: chrono::DateTime<chrono::Utc>) -> u64 {
        let mut inner = self.inner.write().unwrap();
        let expired: std::collections::HashSet<i64> = inner
            .messages
            .iter()
            .filter(|m| m.created_at < older_than)
            .map(|m| m.id)
            .collect();
        if expired.is_empty() {
            return 0;
        }
        for message in &mut inner.messages {
            if message
                .bounce_for_id
                .is_some_and(|original_id| expired.contains(&original_id))
            {
                message.bounce_for_id = None;
            }
        }
        inner.messages.retain(|m| !expired.contains(&m.id));
        inner
            .message_deliveries
            .retain(|(message_id, _)| !expired.contains(message_id));
        inner
            .message_opens
            .retain(|(message_id, _)| !expired.contains(message_id));
        inner
            .message_clicks
            .retain(|(message_id, _)| !expired.contains(message_id));
        inner
            .message_campaigns
            .retain(|message_id, _| !expired.contains(message_id));
        expired.len() as u64
    }

    /// Override a logged request's created_at (test seeding for retention).
    pub fn set_api_request_created_at(&self, id: i64, at: chrono::DateTime<chrono::Utc>) {
        let mut inner = self.inner.write().unwrap();
        if let Some(request) = inner.api_requests.iter_mut().find(|r| r.id == id) {
            request.created_at = at;
        }
    }

    /// Insert or replace a message stream.
    pub fn insert_stream(&self, stream: MessageStream) -> MessageStream {
        self.inner
            .write()
            .unwrap()
            .message_streams
            .insert(stream.id, stream.clone());
        stream
    }

    /// A server's message streams, ordered by id.
    pub fn streams_for(&self, server_id: Id) -> Vec<MessageStream> {
        let mut streams: Vec<MessageStream> = self
            .inner
            .read()
            .unwrap()
            .message_streams
            .values()
            .filter(|s| s.server_id == server_id)
            .cloned()
            .collect();
        streams.sort_by_key(|s| s.id);
        streams
    }

    /// Re-queue an incoming message: reset status to Pending, optionally set
    /// the bypassed flag, and return the updated record (test read model).
    /// `None` if it isn't the server's incoming message.
    pub fn requeue_inbound(
        &self,
        server_id: Id,
        message_id: i64,
        bypass: bool,
    ) -> Option<crate::message::MessageRecord> {
        let mut inner = self.inner.write().unwrap();
        let message = inner
            .messages
            .iter_mut()
            .find(|m| m.id == message_id && m.server_id == server_id && m.scope == "incoming")?;
        message.status = "Pending".into();
        if bypass {
            message.bypassed = true;
        }
        Some(message.clone())
    }

    /// Send an outgoing message again (test read model; `Pending` outgoing
    /// messages stand in for the queue). Mirrors
    /// `PgMessageSink::requeue_outbound`.
    pub fn requeue_outbound(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> crate::server_store::OutboundRetry {
        use crate::server_store::{OutboundRetry, RETRYABLE_OUTBOUND_STATUSES};
        let mut inner = self.inner.write().unwrap();
        let Some(message) = inner
            .messages
            .iter_mut()
            .find(|m| m.id == message_id && m.server_id == server_id && m.scope == "outgoing")
        else {
            return OutboundRetry::NotFound;
        };
        if !RETRYABLE_OUTBOUND_STATUSES.contains(&message.status.as_str()) {
            return OutboundRetry::NotRetryable {
                status: message.status.clone(),
            };
        }
        if message.raw_message.is_empty() {
            return OutboundRetry::ContentPurged;
        }
        message.status = "Pending".into();
        message.held = false;
        OutboundRetry::Requeued(Box::new(message.clone()))
    }

    /// Release a held outgoing message (test read model; `Pending` outgoing
    /// messages stand in for the queue, which here has no manual flag).
    /// Mirrors `PgMessageSink::release_held`.
    pub fn release_held(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> crate::server_store::OutboundRelease {
        use crate::server_store::OutboundRelease;
        let mut inner = self.inner.write().unwrap();
        let Some(message) = inner
            .messages
            .iter_mut()
            .find(|m| m.id == message_id && m.server_id == server_id)
        else {
            return OutboundRelease::NotFound;
        };
        if message.scope != "outgoing" {
            return OutboundRelease::Incoming;
        }
        if message.status != "Held" {
            return OutboundRelease::NotHeld {
                status: message.status.clone(),
            };
        }
        if message.raw_message.is_empty() {
            return OutboundRelease::ContentPurged;
        }
        message.status = "Pending".into();
        message.held = false;
        OutboundRelease::Released(Box::new(message.clone()))
    }

    /// Delete a held outgoing message with its deliveries, opens, clicks and
    /// share links (test read model). Mirrors `PgMessageSink::delete_held`.
    pub fn delete_held(&self, server_id: Id, message_id: i64) -> crate::server_store::HeldDeletion {
        use crate::server_store::HeldDeletion;
        let mut inner = self.inner.write().unwrap();
        let Some(message) = inner
            .messages
            .iter()
            .find(|m| m.id == message_id && m.server_id == server_id)
        else {
            return HeldDeletion::NotFound;
        };
        if message.scope != "outgoing" {
            return HeldDeletion::Incoming;
        }
        if message.status != "Held" {
            return HeldDeletion::NotHeld {
                status: message.status.clone(),
            };
        }
        inner
            .messages
            .retain(|m| !(m.id == message_id && m.server_id == server_id));
        inner.message_deliveries.retain(|(id, _)| *id != message_id);
        inner.message_opens.retain(|(id, _)| *id != message_id);
        inner.message_clicks.retain(|(id, _)| *id != message_id);
        inner
            .message_shares
            .retain(|share| !(share.message_id == message_id && share.server_id == server_id));
        inner.message_campaigns.remove(&message_id);
        for other in inner.messages.iter_mut() {
            if other.server_id == server_id && other.bounce_for_id == Some(message_id) {
                other.bounce_for_id = None;
            }
        }
        HeldDeletion::Deleted
    }

    /// Cancel the hold on a held outgoing message (test read model): it
    /// becomes `HoldCancelled` with a `HoldCancelled` delivery entry.
    /// Mirrors `PgMessageSink::cancel_held` (which also queues the
    /// `MessageHoldCancelled` webhooks; this model keeps no webhook queue).
    pub fn cancel_hold(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> crate::server_store::HoldCancellation {
        use crate::server_store::{
            DeliveryRecord, HoldCancellation, HOLD_CANCELLED_DETAILS, HOLD_CANCELLED_STATUS,
        };
        let delivery_id = self.next_id() as i64;
        let mut inner = self.inner.write().unwrap();
        let Some(message) = inner
            .messages
            .iter_mut()
            .find(|m| m.id == message_id && m.server_id == server_id)
        else {
            return HoldCancellation::NotFound;
        };
        if message.scope != "outgoing" {
            return HoldCancellation::Incoming;
        }
        if message.status != "Held" {
            return HoldCancellation::NotHeld {
                status: message.status.clone(),
            };
        }
        message.status = HOLD_CANCELLED_STATUS.into();
        message.held = false;
        let record = message.clone();
        inner.message_deliveries.push((
            message_id,
            DeliveryRecord {
                id: delivery_id,
                status: HOLD_CANCELLED_STATUS.into(),
                details: Some(HOLD_CANCELLED_DETAILS.into()),
                output: None,
                sent_with_ssl: false,
                created_at: chrono::Utc::now(),
            },
        ));
        HoldCancellation::Cancelled(Box::new(record))
    }

    /// Ids of a server's outgoing messages with `status` above `after_id`,
    /// ascending, at most `limit` (test read model).
    pub fn outgoing_ids_with_status(
        &self,
        server_id: Id,
        status: &str,
        after_id: i64,
        limit: i64,
    ) -> Vec<i64> {
        let inner = self.inner.read().unwrap();
        let mut ids: Vec<i64> = inner
            .messages
            .iter()
            .filter(|m| {
                m.server_id == server_id
                    && m.scope == "outgoing"
                    && m.status == status
                    && m.id > after_id
            })
            .map(|m| m.id)
            .collect();
        ids.sort_unstable();
        ids.truncate(limit.max(0) as usize);
        ids
    }

    /// One of a server's streams by permalink.
    pub fn find_stream(&self, server_id: Id, permalink: &str) -> Option<MessageStream> {
        self.inner
            .read()
            .unwrap()
            .message_streams
            .values()
            .find(|s| s.server_id == server_id && s.permalink == permalink)
            .cloned()
    }

    /// Insert or replace a message template.
    pub fn insert_template(&self, template: Template) -> Template {
        self.inner
            .write()
            .unwrap()
            .templates
            .insert(template.id, template.clone());
        template
    }

    pub fn insert_layout(&self, layout: crate::model::Layout) -> crate::model::Layout {
        self.inner
            .write()
            .unwrap()
            .layouts
            .insert(layout.id, layout.clone());
        layout
    }

    /// A server's layouts, ordered by id.
    pub fn layouts_for(&self, server_id: Id) -> Vec<crate::model::Layout> {
        let mut layouts: Vec<crate::model::Layout> = self
            .inner
            .read()
            .unwrap()
            .layouts
            .values()
            .filter(|l| l.server_id == server_id)
            .cloned()
            .collect();
        layouts.sort_by_key(|l| l.id);
        layouts
    }

    pub fn find_layout(&self, server_id: Id, permalink: &str) -> Option<crate::model::Layout> {
        self.inner
            .read()
            .unwrap()
            .layouts
            .values()
            .find(|l| l.server_id == server_id && l.permalink == permalink)
            .cloned()
    }

    /// A server's message templates, ordered by id.
    pub fn templates_for(&self, server_id: Id) -> Vec<Template> {
        let mut templates: Vec<Template> = self
            .inner
            .read()
            .unwrap()
            .templates
            .values()
            .filter(|t| t.server_id == server_id)
            .cloned()
            .collect();
        templates.sort_by_key(|t| t.id);
        templates
    }

    /// Store one parsed DMARC aggregate report with its rows (the
    /// in-memory analogue of the Postgres two-table insert).
    pub fn insert_dmarc_report(
        &self,
        new: crate::dmarc::NewDmarcReport,
    ) -> crate::dmarc::DmarcReport {
        let report_id = self.next_id() as i64;
        let report = crate::dmarc::DmarcReport {
            id: report_id,
            server_id: new.server_id,
            domain: new.domain,
            org_name: new.org_name,
            org_email: new.org_email,
            report_id: new.report_id,
            date_range_begin: new.date_range_begin,
            date_range_end: new.date_range_end,
            received_at: chrono::Utc::now(),
            record_count: new.records.len() as i64,
        };
        let mut inner = self.inner.write().unwrap();
        inner.dmarc_reports.push(report.clone());
        for record in new.records {
            let id = report_id * 1000 + inner.dmarc_records.len() as i64;
            inner.dmarc_records.push((
                report.server_id,
                crate::dmarc::DmarcRecordRow {
                    id,
                    report_id,
                    source_ip: record.source_ip,
                    count: record.count,
                    disposition: record.disposition,
                    dkim_result: record.dkim_result,
                    spf_result: record.spf_result,
                    dkim_aligned: record.dkim_aligned,
                    spf_aligned: record.spf_aligned,
                    header_from: record.header_from,
                    envelope_from: record.envelope_from,
                },
            ));
        }
        report
    }

    /// A server's DMARC reports matching the filter, newest range first.
    pub fn dmarc_reports_for(
        &self,
        server_id: Id,
        filter: &crate::dmarc::DmarcFilter,
    ) -> Vec<crate::dmarc::DmarcReport> {
        let mut reports: Vec<_> = self
            .inner
            .read()
            .unwrap()
            .dmarc_reports
            .iter()
            .filter(|r| r.server_id == server_id)
            .filter(|r| filter.matches(&r.domain, r.date_range_begin, r.date_range_end))
            .cloned()
            .collect();
        reports.sort_by(|a, b| {
            b.date_range_begin
                .cmp(&a.date_range_begin)
                .then(b.id.cmp(&a.id))
        });
        reports
    }

    /// One report plus its rows, tenant-scoped.
    pub fn dmarc_report_for(
        &self,
        server_id: Id,
        report_id: i64,
    ) -> Option<(crate::dmarc::DmarcReport, Vec<crate::dmarc::DmarcRecordRow>)> {
        let inner = self.inner.read().unwrap();
        let report = inner
            .dmarc_reports
            .iter()
            .find(|r| r.server_id == server_id && r.id == report_id)
            .cloned()?;
        let records = inner
            .dmarc_records
            .iter()
            .filter(|(owner, record)| *owner == server_id && record.report_id == report_id)
            .map(|(_, record)| record.clone())
            .collect();
        Some((report, records))
    }

    /// All rows of a server's reports matching the filter.
    pub fn dmarc_records_for(
        &self,
        server_id: Id,
        filter: &crate::dmarc::DmarcFilter,
    ) -> Vec<crate::dmarc::DmarcRecordRow> {
        let matching: std::collections::HashSet<i64> = self
            .dmarc_reports_for(server_id, filter)
            .into_iter()
            .map(|r| r.id)
            .collect();
        self.inner
            .read()
            .unwrap()
            .dmarc_records
            .iter()
            .filter(|(owner, record)| *owner == server_id && matching.contains(&record.report_id))
            .map(|(_, record)| record.clone())
            .collect()
    }

    /// One of a server's templates by permalink.
    pub fn find_template(&self, server_id: Id, permalink: &str) -> Option<Template> {
        self.inner
            .read()
            .unwrap()
            .templates
            .values()
            .find(|t| t.server_id == server_id && t.permalink == permalink)
            .cloned()
    }

    pub fn list_admin_api_keys(&self) -> Vec<AdminApiKey> {
        let mut all: Vec<_> = self
            .inner
            .read()
            .unwrap()
            .admin_api_keys
            .values()
            .cloned()
            .collect();
        all.sort_by_key(|k| k.id);
        all
    }

    pub fn delete_admin_api_key(&self, id: Id) -> bool {
        let mut inner = self.inner.write().unwrap();
        let key = inner
            .admin_api_keys
            .iter()
            .find(|(_, record)| record.id == id)
            .map(|(k, _)| k.clone());
        key.map(|k| inner.admin_api_keys.remove(&k)).is_some()
    }

    pub fn credential_use_count(&self, credential_id: Id) -> u64 {
        self.inner
            .read()
            .unwrap()
            .credential_uses
            .get(&credential_id)
            .copied()
            .unwrap_or(0)
    }

    fn resolve_route(inner: &MemoryStoreInner, route: &Route) -> Option<ResolvedRoute> {
        let server = inner.servers.get(&route.server_id)?.clone();
        let domain_name = route
            .domain_id
            .and_then(|id| inner.domains.get(&id))
            .map(|d| d.name.clone())
            .unwrap_or_default();
        Some(ResolvedRoute {
            route: route.clone(),
            server,
            domain_name,
        })
    }
}

impl Store for MemoryStore {
    fn organization(&self, id: Id) -> Option<Organization> {
        self.inner.read().unwrap().organizations.get(&id).cloned()
    }

    fn server(&self, id: Id) -> Option<Server> {
        self.inner.read().unwrap().servers.get(&id).cloned()
    }

    fn find_smtp_credential_by_key(&self, key: &str) -> Option<Credential> {
        let inner = self.inner.read().unwrap();
        inner
            .credentials
            .values()
            .find(|c| c.credential_type == CredentialType::Smtp && c.key == key)
            .cloned()
    }

    fn find_server_by_token(&self, token: &str) -> Option<Server> {
        let inner = self.inner.read().unwrap();
        inner.servers.values().find(|s| s.token == token).cloned()
    }

    fn find_route_by_token(&self, token: &str) -> Option<ResolvedRoute> {
        let inner = self.inner.read().unwrap();
        let route = inner.routes.values().find(|r| r.token == token)?;
        Self::resolve_route(&inner, route)
    }

    fn find_route_by_name_and_domain(&self, name: &str, domain: &str) -> Option<ResolvedRoute> {
        let inner = self.inner.read().unwrap();
        let route = inner.routes.values().find(|r| {
            r.name == name
                && r.domain_id
                    .and_then(|id| inner.domains.get(&id))
                    .is_some_and(|d| d.name == domain)
        })?;
        Self::resolve_route(&inner, route)
    }

    fn find_ip_credential(&self, ip: IpAddr) -> Option<Credential> {
        let credentials: Vec<Credential> = {
            let inner = self.inner.read().unwrap();
            inner.credentials.values().cloned().collect()
        };
        match_ip_credential(credentials, ip)
    }

    fn smtp_credentials_for_server(&self, server_id: Id) -> Vec<Credential> {
        let inner = self.inner.read().unwrap();
        let mut credentials: Vec<_> = inner
            .credentials
            .values()
            .filter(|c| c.server_id == server_id && c.credential_type == CredentialType::Smtp)
            .cloned()
            .collect();
        credentials.sort_by_key(|c| c.id);
        credentials
    }

    fn find_server_by_permalinks(
        &self,
        org_permalink: &str,
        server_permalink: &str,
    ) -> Option<Server> {
        let inner = self.inner.read().unwrap();
        let organization = inner
            .organizations
            .values()
            .find(|o| o.permalink == org_permalink)?;
        inner
            .servers
            .values()
            .find(|s| s.organization_id == organization.id && s.permalink == server_permalink)
            .cloned()
    }

    fn find_authenticated_domain(&self, server_id: Id, header_values: &[&str]) -> Option<Id> {
        let inner = self.inner.read().unwrap();
        let server = inner.servers.get(&server_id)?;

        let domain_for_address = |address: &str| -> Option<Id> {
            let address = strip_name_from_address(address);
            let (uname, domain_name) = address.split_once('@')?;
            if uname.is_empty() {
                return None;
            }
            inner
                .domains
                .values()
                .filter(|d| d.verified && d.name == domain_name)
                .find(|d| match d.owner {
                    DomainOwner::Server(id) => id == server.id,
                    DomainOwner::Organization(id) => id == server.organization_id,
                })
                .map(|d| d.id)
        };

        // Every address in the header must authenticate; the first one's
        // domain is returned (mirrors find_authenticated_domain_from_headers).
        let domains: Vec<Option<Id>> = header_values
            .iter()
            .map(|value| domain_for_address(value))
            .collect();
        if !domains.is_empty() && domains.iter().all(Option::is_some) {
            return domains[0];
        }
        None
    }

    fn send_policy_for_organization(&self, organization_id: Id) -> crate::OrganizationPolicy {
        self.inner
            .read()
            .unwrap()
            .organization_policies
            .get(&organization_id)
            .cloned()
            .unwrap_or_default()
    }

    fn organization_month_usage(&self, organization_id: Id) -> i64 {
        self.inner
            .read()
            .unwrap()
            .organization_send_counters
            .get(&(organization_id, crate::UsageMonth::current()))
            .copied()
            .unwrap_or(0)
    }

    fn send_usage(&self, server_id: Id) -> i64 {
        let today = chrono::Utc::now().date_naive();
        let window_start = today - chrono::Duration::days(29);
        self.inner
            .read()
            .unwrap()
            .send_counters
            .iter()
            .filter(|((counted_server, day), _)| {
                *counted_server == server_id && *day >= window_start && *day <= today
            })
            .map(|(_, sent)| *sent)
            .sum()
    }

    fn return_path_route_for_server(&self, server_id: Id) -> Option<ResolvedRoute> {
        let inner = self.inner.read().unwrap();
        let route = inner
            .routes
            .values()
            .find(|r| r.server_id == server_id && r.name == "__returnpath__")?;
        Self::resolve_route(&inner, route)
    }

    fn record_credential_use(&self, credential_id: Id) {
        let mut inner = self.inner.write().unwrap();
        *inner.credential_uses.entry(credential_id).or_insert(0) += 1;
        if let Some(credential) = inner.credentials.get_mut(&credential_id) {
            credential.last_used_at = Some(chrono::Utc::now());
        }
    }

    fn find_confirmed_sender_address(&self, server_id: Id, header_values: &[&str]) -> bool {
        let inner = self.inner.read().unwrap();
        let authorized = |value: &str| -> bool {
            let address = strip_name_from_address(value);
            inner.sender_addresses.values().any(|a| {
                a.server_id == server_id
                    && a.verified
                    && a.email_address.eq_ignore_ascii_case(address)
            })
        };
        !header_values.is_empty() && header_values.iter().all(|value| authorized(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Fixtures;

    #[test]
    fn strip_name_from_address_handles_all_forms() {
        assert_eq!(strip_name_from_address("a@b.com"), "a@b.com");
        assert_eq!(strip_name_from_address("Name <a@b.com>"), "a@b.com");
        assert_eq!(strip_name_from_address("  a@b.com  "), "a@b.com");
        assert_eq!(
            strip_name_from_address("\"Last, First\" <a@b.com>"),
            "a@b.com"
        );
    }

    #[test]
    fn finds_smtp_credential_by_key() {
        let fixtures = Fixtures::new();
        let credential = fixtures.credential(CredentialType::Smtp, "secret-key");
        let store = fixtures.store();
        assert_eq!(
            store.find_smtp_credential_by_key("secret-key").unwrap().id,
            credential.id
        );
        assert!(store.find_smtp_credential_by_key("wrong").is_none());
    }

    #[test]
    fn ip_credential_prefers_longest_prefix_and_matches_mapped_ipv6() {
        let fixtures = Fixtures::new();
        let wide = fixtures.credential(CredentialType::SmtpIp, "1.0.0.0/8");
        let narrow = fixtures.credential(CredentialType::SmtpIp, "1.2.3.0/24");
        let store = fixtures.store();

        let found = store
            .find_ip_credential("1.2.3.4".parse().unwrap())
            .unwrap();
        assert_eq!(found.id, narrow.id);

        let found = store
            .find_ip_credential("1.9.9.9".parse().unwrap())
            .unwrap();
        assert_eq!(found.id, wide.id);

        let found = store
            .find_ip_credential("::ffff:1.2.3.4".parse().unwrap())
            .unwrap();
        assert_eq!(found.id, narrow.id);

        assert!(store
            .find_ip_credential("9.9.9.9".parse().unwrap())
            .is_none());
    }

    #[test]
    fn authenticated_domain_requires_all_addresses_to_match() {
        let fixtures = Fixtures::new();
        let domain = fixtures.verified_server_domain("example.com");
        let store = fixtures.store();
        let server_id = fixtures.server_id();

        assert_eq!(
            store.find_authenticated_domain(server_id, &["test@example.com"]),
            Some(domain.id)
        );
        assert_eq!(
            store.find_authenticated_domain(server_id, &["Name <test@example.com>"]),
            Some(domain.id)
        );
        assert_eq!(
            store.find_authenticated_domain(server_id, &["test@other.com"]),
            None
        );
        assert_eq!(
            store.find_authenticated_domain(
                server_id,
                &["test@example.com", "other@unverified.net"]
            ),
            None
        );
    }

    #[test]
    fn unverified_domains_do_not_authenticate() {
        let fixtures = Fixtures::new();
        fixtures.unverified_server_domain("example.com");
        let store = fixtures.store();
        assert_eq!(
            store.find_authenticated_domain(fixtures.server_id(), &["test@example.com"]),
            None
        );
    }

    #[test]
    fn confirmed_sender_addresses_authorize_the_exact_from_address() {
        let fixtures = Fixtures::new();
        fixtures.sender_address("solo@external.example", true);
        fixtures.sender_address("pending@external.example", false);
        let store = fixtures.store();
        let server_id = fixtures.server_id();

        assert!(store.find_confirmed_sender_address(server_id, &["solo@external.example"]));
        assert!(store.find_confirmed_sender_address(server_id, &["Solo <SOLO@external.example>"]));
        // unconfirmed, unknown, or empty header values do not authorize
        assert!(!store.find_confirmed_sender_address(server_id, &["pending@external.example"]));
        assert!(!store.find_confirmed_sender_address(server_id, &["other@external.example"]));
        assert!(!store.find_confirmed_sender_address(server_id, &[]));
        // every address in the header must be confirmed
        assert!(!store.find_confirmed_sender_address(
            server_id,
            &["solo@external.example", "other@external.example"]
        ));
        // scoped to the server
        assert!(!store.find_confirmed_sender_address(server_id + 1000, &["solo@external.example"]));
    }

    #[test]
    fn record_credential_use_bumps_count_and_stamps_last_used_at() {
        let fixtures = Fixtures::new();
        let credential = fixtures.credential(CredentialType::Smtp, "secret-key");
        let store = fixtures.store();
        assert!(store
            .find_smtp_credential_by_key("secret-key")
            .unwrap()
            .last_used_at
            .is_none());

        // SMTP AUTH calls this after a successful login
        store.record_credential_use(credential.id);
        assert_eq!(store.credential_use_count(credential.id), 1);
        assert!(store
            .find_smtp_credential_by_key("secret-key")
            .unwrap()
            .last_used_at
            .is_some());
    }

    #[test]
    fn route_lookup_by_name_and_domain() {
        let fixtures = Fixtures::new();
        let domain = fixtures.verified_server_domain("example.com");
        let route = fixtures.route("info", Some(domain.id), RouteMode::Endpoint);
        let store = fixtures.store();

        let resolved = store
            .find_route_by_name_and_domain("info", "example.com")
            .unwrap();
        assert_eq!(resolved.route.id, route.id);
        assert_eq!(resolved.domain_name, "example.com");
        assert!(store
            .find_route_by_name_and_domain("info", "wrong.com")
            .is_none());
    }
}
