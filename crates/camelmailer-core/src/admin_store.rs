//! The async storage interface behind the Admin API — implemented by
//! [`crate::MemoryStore`] for tests and by the Postgres store in
//! `camelmailer-db` for production.

use crate::model::*;
use async_trait::async_trait;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A uniqueness/validation conflict (maps to 422 in the API).
    #[error("{0}")]
    Conflict(String),
    #[error("storage error: {0}")]
    Other(String),
}

#[derive(Debug, Clone)]
pub struct NewOrganization {
    pub name: String,
    pub permalink: String,
}

#[derive(Debug, Clone)]
pub struct NewServer {
    pub organization_id: Id,
    pub name: String,
    pub permalink: String,
    pub mode: ServerMode,
}

#[derive(Debug, Clone)]
pub struct NewCredential {
    pub server_id: Id,
    pub credential_type: CredentialType,
    pub name: String,
    /// Generated when absent (except for SMTP-IP, where it is the CIDR).
    pub key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewRoute {
    pub server_id: Id,
    pub domain_id: Option<Id>,
    pub name: String,
    pub mode: RouteMode,
    pub endpoint_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewWebhook {
    pub server_id: Id,
    pub name: String,
    pub url: String,
    pub all_events: bool,
    pub sign: bool,
    /// Subscribed event names (see [`crate::model::WEBHOOK_EVENTS`]);
    /// empty = all events.
    pub events: Vec<String>,
    /// Extra HTTP headers for every delivery request. Values are
    /// secrets — never log them.
    pub headers: std::collections::BTreeMap<String, String>,
}

impl NewWebhook {
    /// A webhook subscribed to everything, without custom headers — the
    /// pre-events construction shape, kept for tests and callers that
    /// don't care about filtering.
    pub fn all(server_id: Id, name: &str, url: &str, sign: bool) -> Self {
        Self {
            server_id,
            name: name.into(),
            url: url.into(),
            all_events: true,
            sign,
            events: Vec::new(),
            headers: std::collections::BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewSenderAddress {
    pub server_id: Id,
    pub email_address: String,
    /// Hash of the verification token mailed to the address.
    pub verification_token_hash: String,
}

#[derive(Debug, Clone)]
pub struct NewSuppression {
    pub server_id: Id,
    pub suppression_type: String,
    pub address: String,
    pub reason: Option<String>,
    /// Stream to scope the suppression to (`None` = server-wide).
    pub stream_id: Option<Id>,
}

#[derive(Debug, Clone)]
pub struct NewUser {
    pub email_address: String,
    pub first_name: String,
    pub last_name: String,
    pub admin: bool,
}

#[derive(Debug, Clone)]
pub struct NewIpAddress {
    pub ip_pool_id: Id,
    pub ipv4: String,
    pub ipv6: Option<String>,
    pub hostname: String,
    pub priority: i32,
}

/// A resolved tracking token: which tenant/message it belongs to and, for
/// click tokens, the original URL to redirect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackingTarget {
    pub kind: String,
    pub server_id: Id,
    pub message_id: i64,
    pub link_id: Option<Id>,
    pub target_url: Option<String>,
}

/// The storage behind the public click/open tracking endpoints. Kept
/// separate from [`AdminStore`] because the tracking HTTP server is
/// unauthenticated and only needs token resolution + recording.
#[async_trait]
pub trait TrackingStore: Send + Sync {
    async fn resolve_token(&self, token: &str) -> Result<Option<TrackingTarget>, StoreError>;
    /// Record a click on a resolved token (ip/user-agent for the audit row).
    async fn record_click(
        &self,
        target: &TrackingTarget,
        ip_address: &str,
        user_agent: &str,
    ) -> Result<(), StoreError>;
    async fn record_open(
        &self,
        target: &TrackingTarget,
        ip_address: &str,
        user_agent: &str,
    ) -> Result<(), StoreError>;
}

#[async_trait]
pub trait AdminStore: Send + Sync {
    async fn list_organizations(&self) -> Result<Vec<Organization>, StoreError>;
    async fn organization_by_permalink(
        &self,
        permalink: &str,
    ) -> Result<Option<Organization>, StoreError>;
    async fn create_organization(&self, new: NewOrganization) -> Result<Organization, StoreError>;
    /// Persist changed organization fields (currently `name` and
    /// `require_two_factor`; the permalink is immutable through the API).
    async fn update_organization(
        &self,
        organization: Organization,
    ) -> Result<Organization, StoreError>;
    async fn delete_organization(&self, id: Id) -> Result<bool, StoreError>;

    async fn servers_for_organization(
        &self,
        organization_id: Id,
    ) -> Result<Vec<Server>, StoreError>;
    async fn server_by_permalink(
        &self,
        organization_id: Id,
        permalink: &str,
    ) -> Result<Option<Server>, StoreError>;
    async fn create_server(&self, new: NewServer) -> Result<Server, StoreError>;
    async fn update_server(&self, server: Server) -> Result<Server, StoreError>;
    async fn delete_server(&self, id: Id) -> Result<bool, StoreError>;

    /// Is this a valid database-backed admin API key? Implementations also
    /// record the use (`last_used_at`).
    async fn admin_api_key_valid(&self, key: &str) -> Result<bool, StoreError>;
    /// Resolve a presented admin API key to its record (including its
    /// organization/server scope). `None` for unknown keys; a successful
    /// resolution records the use (`last_used_at`).
    async fn admin_api_key_auth(&self, key: &str) -> Result<Option<AdminApiKey>, StoreError>;
    async fn create_admin_api_key(&self, name: &str, key: &str) -> Result<(), StoreError>;

    /// Every server named `permalink` across all organizations, joined with
    /// its organization — the global slug resolver behind
    /// `GET /api/v2/admin/servers/find/{permalink}`.
    async fn find_servers_by_permalink(
        &self,
        permalink: &str,
    ) -> Result<Vec<(Organization, Server)>, StoreError>;

    // domains (server-scoped; addressed by name)
    async fn list_domains(&self, server_id: Id) -> Result<Vec<Domain>, StoreError>;
    async fn domain_by_name(&self, server_id: Id, name: &str)
        -> Result<Option<Domain>, StoreError>;
    /// Create a server-scoped sending domain. A fresh, stable
    /// `verification_token` is generated; `dkim_private_key` (PEM) is the
    /// domain's own DKIM key — `None` keeps the installation-key fallback.
    async fn create_server_domain(
        &self,
        server_id: Id,
        name: &str,
        dkim_private_key: Option<String>,
    ) -> Result<Domain, StoreError>;
    async fn set_domain_verified(&self, domain_id: Id, verified: bool) -> Result<(), StoreError>;
    /// Enable/disable the DMARC health check for a domain (`false` = ignore).
    async fn set_domain_dmarc_check(
        &self,
        domain_id: Id,
        check_dmarc: bool,
    ) -> Result<(), StoreError>;
    /// Enable/disable the SPF health check for a domain (`false` = ignore).
    async fn set_domain_spf_check(&self, domain_id: Id, check_spf: bool) -> Result<(), StoreError>;
    async fn delete_domain(&self, domain_id: Id) -> Result<bool, StoreError>;

    // credentials
    async fn list_credentials(&self, server_id: Id) -> Result<Vec<Credential>, StoreError>;
    async fn credential_by_id(
        &self,
        server_id: Id,
        id: Id,
    ) -> Result<Option<Credential>, StoreError>;
    async fn create_credential_record(&self, new: NewCredential) -> Result<Credential, StoreError>;
    async fn update_credential(&self, credential: Credential) -> Result<Credential, StoreError>;
    async fn delete_credential(&self, id: Id) -> Result<bool, StoreError>;

    // routes
    async fn list_routes(&self, server_id: Id) -> Result<Vec<Route>, StoreError>;
    async fn route_by_id(&self, server_id: Id, id: Id) -> Result<Option<Route>, StoreError>;
    async fn create_route_record(&self, new: NewRoute) -> Result<Route, StoreError>;
    async fn update_route(&self, route: Route) -> Result<Route, StoreError>;
    async fn delete_route(&self, id: Id) -> Result<bool, StoreError>;

    // webhooks
    async fn list_webhooks(&self, server_id: Id) -> Result<Vec<Webhook>, StoreError>;
    async fn webhook_by_id(&self, server_id: Id, id: Id) -> Result<Option<Webhook>, StoreError>;
    async fn create_webhook(&self, new: NewWebhook) -> Result<Webhook, StoreError>;
    async fn update_webhook(&self, webhook: Webhook) -> Result<Webhook, StoreError>;
    async fn delete_webhook(&self, id: Id) -> Result<bool, StoreError>;

    // sender addresses (server-scoped; per-address From authorization)
    async fn list_sender_addresses(&self, server_id: Id) -> Result<Vec<SenderAddress>, StoreError>;
    async fn sender_address_by_id(
        &self,
        server_id: Id,
        id: Id,
    ) -> Result<Option<SenderAddress>, StoreError>;
    async fn create_sender_address(
        &self,
        new: NewSenderAddress,
    ) -> Result<SenderAddress, StoreError>;
    /// Confirm the sender address holding this verification-token hash:
    /// marks it verified, clears the token, and returns it. `None` when no
    /// unconfirmed address carries the hash (invalid or already used).
    async fn confirm_sender_address(
        &self,
        token_hash: &str,
    ) -> Result<Option<SenderAddress>, StoreError>;
    async fn delete_sender_address(&self, id: Id) -> Result<bool, StoreError>;
    /// Is `email` (case-insensitive, exact match) a confirmed sender
    /// address of the server? The per-address half of the From
    /// authorization used by the HTTP send path.
    async fn confirmed_sender_address(
        &self,
        server_id: Id,
        email: &str,
    ) -> Result<bool, StoreError>;

    // suppressions (tenant-scoped)
    async fn list_suppressions(&self, server_id: Id) -> Result<Vec<Suppression>, StoreError>;
    async fn create_suppression(&self, new: NewSuppression) -> Result<Suppression, StoreError>;
    async fn delete_suppression(&self, server_id: Id, address: &str) -> Result<bool, StoreError>;

    // users (global)
    async fn list_users(&self) -> Result<Vec<User>, StoreError>;
    async fn user_by_id(&self, id: Id) -> Result<Option<User>, StoreError>;
    async fn create_user(&self, new: NewUser) -> Result<User, StoreError>;
    async fn update_user(&self, user: User) -> Result<User, StoreError>;
    async fn delete_user(&self, id: Id) -> Result<bool, StoreError>;

    // IP pools (global) + nested addresses
    async fn list_ip_pools(&self) -> Result<Vec<IpPool>, StoreError>;
    async fn ip_pool_by_id(&self, id: Id) -> Result<Option<IpPool>, StoreError>;
    async fn create_ip_pool(&self, name: &str, default: bool) -> Result<IpPool, StoreError> {
        self.create_ip_pool_with_family(name, default, None).await
    }
    /// Create a pool with its `address_family` in one write.
    async fn create_ip_pool_with_family(
        &self,
        name: &str,
        default: bool,
        address_family: Option<String>,
    ) -> Result<IpPool, StoreError>;
    async fn update_ip_pool(&self, pool: IpPool) -> Result<IpPool, StoreError>;
    async fn delete_ip_pool(&self, id: Id) -> Result<bool, StoreError>;
    async fn list_ip_addresses(&self, ip_pool_id: Id) -> Result<Vec<IpAddress>, StoreError>;
    async fn ip_address_by_id(
        &self,
        ip_pool_id: Id,
        id: Id,
    ) -> Result<Option<IpAddress>, StoreError>;
    async fn create_ip_address(&self, new: NewIpAddress) -> Result<IpAddress, StoreError>;
    async fn delete_ip_address(&self, id: Id) -> Result<bool, StoreError>;

    /// Store the results of one reverse-DNS check run of a worker: each
    /// check replaces the previous result for its address. Results older
    /// than seven days are removed. With `prune_pool_addresses`, pool
    /// results for addresses that are no longer in any pool (absent from
    /// `checks`) are removed too; a run that could not read every pool
    /// passes `false`, so a transient storage error never wipes results.
    async fn record_source_address_checks(
        &self,
        checks: &[SourceAddressCheck],
        prune_pool_addresses: bool,
    ) -> Result<(), StoreError>;
    /// The latest reverse-DNS check of every source address, failures
    /// first, then by address.
    async fn list_source_address_checks(&self) -> Result<Vec<SourceAddressCheck>, StoreError>;

    /// Register a process in the cluster topology, or refresh its entry:
    /// `last_seen_at` becomes now, `details` and `version` are replaced, and
    /// a stopped entry with the same id is live again.
    async fn register_node(&self, node: &NodeRegistration) -> Result<(), StoreError>;
    /// Mark a process as stopped (graceful shutdown).
    async fn mark_node_stopped(&self, instance_id: &str, role: &str) -> Result<(), StoreError>;
    /// Every registered process, by node name, role and start time.
    async fn list_cluster_nodes(&self) -> Result<Vec<ClusterNode>, StoreError>;
    /// Remove entries not seen for `unseen_days` days, and entries stopped
    /// more than `stopped_hours` hours ago (a process that shut down
    /// gracefully, such as a replaced container); returns how many.
    async fn prune_cluster_nodes(
        &self,
        unseen_days: u32,
        stopped_hours: u32,
    ) -> Result<u64, StoreError>;
    /// The queue rows each worker holds right now (delivery queue, webhook
    /// queue, lifecycle outbox), by lock id.
    async fn cluster_leases(&self) -> Result<Vec<NodeLeases>, StoreError>;

    /// The installation signing key (PEM) that `camelmailer initialize`
    /// generated because no key file was configured; `None` until then.
    /// A secret: never render it in a response or a log line.
    async fn stored_signing_key(&self) -> Result<Option<String>, StoreError>;
    /// Store `pem` as the installation signing key unless one is stored
    /// already, and return the stored key. A stored key is never replaced,
    /// so concurrent callers all get the same (first) key.
    async fn store_signing_key_once(&self, pem: &str) -> Result<String, StoreError>;

    /// Assign (or clear) a server's outbound IP pool.
    async fn set_server_ip_pool(
        &self,
        server_id: Id,
        ip_pool_id: Option<Id>,
    ) -> Result<(), StoreError>;

    /// A per-server API token (`credentials` with type=API) resolves to
    /// exactly one server. Returns the server if the token is valid and the
    /// credential is not on hold; records the use (`last_used_at`).
    async fn server_for_api_token(&self, key: &str) -> Result<Option<Server>, StoreError>;

    /// The id of a verified domain named `domain_name` owned by the server
    /// or its organization — the From-domain authorization for HTTP send.
    async fn authenticated_domain(
        &self,
        server_id: Id,
        domain_name: &str,
    ) -> Result<Option<Id>, StoreError>;

    // organization quota and suspension (migration 0047)
    /// The organization's sending policy; the default (unlimited, not
    /// suspended) for an organization nobody set one for.
    async fn organization_policy(
        &self,
        organization_id: Id,
    ) -> Result<crate::OrganizationPolicy, StoreError>;
    async fn set_organization_policy(
        &self,
        organization_id: Id,
        policy: &crate::OrganizationPolicy,
    ) -> Result<(), StoreError>;
    /// Outgoing messages of the organization in `month`, across all of its
    /// servers (the authoritative monthly counter).
    async fn organization_send_usage(
        &self,
        organization_id: Id,
        month: crate::UsageMonth,
    ) -> Result<i64, StoreError>;

    /// Queue an installation lifecycle event for the worker to deliver to
    /// `lifecycle_webhooks.urls`.
    async fn enqueue_lifecycle_event(
        &self,
        event: &crate::LifecycleEvent,
    ) -> Result<(), StoreError>;

    // billing: the billing provider's customer attached to an organization
    // (`organizations.billing_customer_id`, nullable)
    async fn organization_billing_customer_id(
        &self,
        organization_id: Id,
    ) -> Result<Option<String>, StoreError>;
    async fn set_organization_billing_customer_id(
        &self,
        organization_id: Id,
        customer_id: &str,
    ) -> Result<(), StoreError>;

    // admin API key management (returns display records; never the secret)
    async fn list_admin_api_keys(&self) -> Result<Vec<AdminApiKey>, StoreError>;
    /// Create an admin API key, optionally scoped to an organization (and,
    /// within it, a single server). Unscoped keys have full access.
    async fn create_admin_api_key_record(
        &self,
        name: &str,
        key: &str,
        organization_id: Option<Id>,
        server_id: Option<Id>,
    ) -> Result<AdminApiKey, StoreError>;
    async fn delete_admin_api_key(&self, id: Id) -> Result<bool, StoreError>;

    // track domains (server-scoped): per-server click/open tracking hosts
    // that take precedence over the installation-wide `dns.track_domain`
    async fn list_track_domains(&self, server_id: Id) -> Result<Vec<TrackDomain>, StoreError>;
    async fn track_domain_by_id(
        &self,
        server_id: Id,
        id: Id,
    ) -> Result<Option<TrackDomain>, StoreError>;
    async fn create_track_domain(
        &self,
        server_id: Id,
        name: &str,
    ) -> Result<TrackDomain, StoreError>;
    async fn set_track_domain_verified(&self, id: Id, verified: bool) -> Result<(), StoreError>;
    async fn delete_track_domain(&self, id: Id) -> Result<bool, StoreError>;
    /// The track domain outgoing mail of this server should use: the first
    /// verified track domain (by id), or `None` when the server has none —
    /// callers then fall back to the installation-wide `dns.track_domain`.
    async fn effective_track_domain(&self, server_id: Id) -> Result<Option<String>, StoreError> {
        Ok(self
            .list_track_domains(server_id)
            .await?
            .into_iter()
            .find(|domain| domain.verified)
            .map(|domain| domain.name))
    }
}

#[async_trait]
impl AdminStore for crate::store::MemoryStore {
    async fn list_organizations(&self) -> Result<Vec<Organization>, StoreError> {
        Ok(self.organizations())
    }

    async fn organization_by_permalink(
        &self,
        permalink: &str,
    ) -> Result<Option<Organization>, StoreError> {
        Ok(self
            .organizations()
            .into_iter()
            .find(|o| o.permalink == permalink))
    }

    async fn create_organization(&self, new: NewOrganization) -> Result<Organization, StoreError> {
        if self
            .organizations()
            .iter()
            .any(|o| o.permalink == new.permalink)
        {
            return Err(StoreError::Conflict(
                "Permalink has already been taken".into(),
            ));
        }
        Ok(self.insert_organization(Organization {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            name: new.name,
            permalink: new.permalink,
            require_two_factor: false,
        }))
    }

    async fn update_organization(
        &self,
        organization: Organization,
    ) -> Result<Organization, StoreError> {
        if self
            .organizations()
            .iter()
            .any(|o| o.id != organization.id && o.permalink == organization.permalink)
        {
            return Err(StoreError::Conflict(
                "Permalink has already been taken".into(),
            ));
        }
        Ok(self.insert_organization(organization))
    }

    async fn delete_organization(&self, id: Id) -> Result<bool, StoreError> {
        Ok(crate::store::MemoryStore::delete_organization(self, id))
    }

    async fn servers_for_organization(
        &self,
        organization_id: Id,
    ) -> Result<Vec<Server>, StoreError> {
        Ok(self
            .servers()
            .into_iter()
            .filter(|s| s.organization_id == organization_id)
            .collect())
    }

    async fn server_by_permalink(
        &self,
        organization_id: Id,
        permalink: &str,
    ) -> Result<Option<Server>, StoreError> {
        Ok(self
            .servers()
            .into_iter()
            .find(|s| s.organization_id == organization_id && s.permalink == permalink))
    }

    async fn create_server(&self, new: NewServer) -> Result<Server, StoreError> {
        if self
            .servers()
            .iter()
            .any(|s| s.organization_id == new.organization_id && s.permalink == new.permalink)
        {
            return Err(StoreError::Conflict(
                "Permalink has already been taken".into(),
            ));
        }
        let server = self.insert_server(Server {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            organization_id: new.organization_id,
            name: new.name,
            permalink: new.permalink,
            token: crate::token::generate_token(6),
            mode: new.mode,
            suspended: false,
            suspension_reason: None,
            privacy_mode: false,
            log_smtp_data: false,
            allow_sender: false,
            send_limit: None,
            ip_pool_id: None,
            track_opens: false,
            track_clicks: false,
            spam_threshold: None,
            outbound_spam_threshold: None,
            bounce_hook_url: None,
            delivery_hook_url: None,
            inbound_domain: None,
            broadcast_physical_address: None,
            color: None,
            default_stream_id: None,
        });
        // Give every server a built-in transactional stream (parity with the
        // migration's backfill), and point default_stream_id at it.
        let stream = self.insert_stream(MessageStream {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            server_id: server.id,
            name: "Default Transactional Stream".into(),
            permalink: "outbound".into(),
            stream_type: "transactional".into(),
            archived: false,
            ip_pool_id: None,
        });
        Ok(self.insert_server(Server {
            default_stream_id: Some(stream.id),
            ..server
        }))
    }

    async fn update_server(&self, server: Server) -> Result<Server, StoreError> {
        Ok(self.insert_server(server))
    }

    async fn delete_server(&self, id: Id) -> Result<bool, StoreError> {
        Ok(crate::store::MemoryStore::delete_server(self, id))
    }

    async fn admin_api_key_valid(&self, key: &str) -> Result<bool, StoreError> {
        Ok(self.admin_api_key_exists(key))
    }

    async fn admin_api_key_auth(&self, key: &str) -> Result<Option<AdminApiKey>, StoreError> {
        Ok(self.admin_api_key_lookup(key))
    }

    async fn create_admin_api_key(&self, name: &str, key: &str) -> Result<(), StoreError> {
        self.insert_admin_api_key_named(name, key);
        Ok(())
    }

    async fn find_servers_by_permalink(
        &self,
        permalink: &str,
    ) -> Result<Vec<(Organization, Server)>, StoreError> {
        let inner = self.inner.read().unwrap();
        let mut matches: Vec<(Organization, Server)> = inner
            .servers
            .values()
            .filter(|server| server.permalink == permalink)
            .filter_map(|server| {
                inner
                    .organizations
                    .get(&server.organization_id)
                    .map(|organization| (organization.clone(), server.clone()))
            })
            .collect();
        matches.sort_by_key(|(_, server)| server.id);
        Ok(matches)
    }

    async fn server_for_api_token(&self, key: &str) -> Result<Option<Server>, StoreError> {
        let mut inner = self.inner.write().unwrap();
        let credential = inner
            .credentials
            .values_mut()
            .find(|c| c.credential_type == CredentialType::Api && c.key == key && !c.hold);
        let server_id = credential.map(|credential| {
            // successful API-key auth stamps last_used_at (Pg parity)
            credential.last_used_at = Some(chrono::Utc::now());
            credential.server_id
        });
        Ok(server_id.and_then(|id| inner.servers.get(&id).cloned()))
    }

    async fn authenticated_domain(
        &self,
        server_id: Id,
        domain_name: &str,
    ) -> Result<Option<Id>, StoreError> {
        let inner = self.inner.read().unwrap();
        let Some(server) = inner.servers.get(&server_id) else {
            return Ok(None);
        };
        Ok(inner
            .domains
            .values()
            .filter(|d| d.verified && d.name == domain_name)
            .find(|d| match d.owner {
                DomainOwner::Server(id) => id == server.id,
                DomainOwner::Organization(id) => id == server.organization_id,
            })
            .map(|d| d.id))
    }

    async fn organization_policy(
        &self,
        organization_id: Id,
    ) -> Result<crate::OrganizationPolicy, StoreError> {
        Ok(crate::Store::send_policy_for_organization(
            self,
            organization_id,
        ))
    }

    async fn set_organization_policy(
        &self,
        organization_id: Id,
        policy: &crate::OrganizationPolicy,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if !inner.organizations.contains_key(&organization_id) {
            return Err(StoreError::Other(format!(
                "organization {organization_id} not found"
            )));
        }
        inner
            .organization_policies
            .insert(organization_id, policy.clone());
        Ok(())
    }

    async fn organization_send_usage(
        &self,
        organization_id: Id,
        month: crate::UsageMonth,
    ) -> Result<i64, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .organization_send_counters
            .get(&(organization_id, month))
            .copied()
            .unwrap_or(0))
    }

    async fn enqueue_lifecycle_event(
        &self,
        event: &crate::LifecycleEvent,
    ) -> Result<(), StoreError> {
        self.inner
            .write()
            .unwrap()
            .lifecycle_events
            .push(event.clone());
        Ok(())
    }

    async fn organization_billing_customer_id(
        &self,
        organization_id: Id,
    ) -> Result<Option<String>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .billing_customer_ids
            .get(&organization_id)
            .cloned())
    }

    async fn set_organization_billing_customer_id(
        &self,
        organization_id: Id,
        customer_id: &str,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if !inner.organizations.contains_key(&organization_id) {
            return Err(StoreError::Other(format!(
                "organization {organization_id} not found"
            )));
        }
        inner
            .billing_customer_ids
            .insert(organization_id, customer_id.to_string());
        Ok(())
    }

    async fn list_admin_api_keys(&self) -> Result<Vec<AdminApiKey>, StoreError> {
        Ok(crate::store::MemoryStore::list_admin_api_keys(self))
    }

    async fn create_admin_api_key_record(
        &self,
        name: &str,
        key: &str,
        organization_id: Option<Id>,
        server_id: Option<Id>,
    ) -> Result<AdminApiKey, StoreError> {
        Ok(self.insert_admin_api_key_scoped(name, key, organization_id, server_id))
    }

    async fn delete_admin_api_key(&self, id: Id) -> Result<bool, StoreError> {
        Ok(crate::store::MemoryStore::delete_admin_api_key(self, id))
    }

    async fn list_track_domains(&self, server_id: Id) -> Result<Vec<TrackDomain>, StoreError> {
        let mut domains: Vec<TrackDomain> = self
            .inner
            .read()
            .unwrap()
            .track_domains
            .values()
            .filter(|d| d.server_id == server_id)
            .cloned()
            .collect();
        domains.sort_by_key(|d| d.id);
        Ok(domains)
    }

    async fn track_domain_by_id(
        &self,
        server_id: Id,
        id: Id,
    ) -> Result<Option<TrackDomain>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .track_domains
            .get(&id)
            .filter(|d| d.server_id == server_id)
            .cloned())
    }

    async fn create_track_domain(
        &self,
        server_id: Id,
        name: &str,
    ) -> Result<TrackDomain, StoreError> {
        {
            let inner = self.inner.read().unwrap();
            if inner
                .track_domains
                .values()
                .any(|d| d.server_id == server_id && d.name == name)
            {
                return Err(StoreError::Conflict("Name has already been taken".into()));
            }
        }
        let domain = TrackDomain {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            server_id,
            name: name.into(),
            verified: false,
        };
        self.inner
            .write()
            .unwrap()
            .track_domains
            .insert(domain.id, domain.clone());
        Ok(domain)
    }

    async fn set_track_domain_verified(&self, id: Id, verified: bool) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if let Some(domain) = inner.track_domains.get_mut(&id) {
            domain.verified = verified;
        }
        Ok(())
    }

    async fn delete_track_domain(&self, id: Id) -> Result<bool, StoreError> {
        Ok(self
            .inner
            .write()
            .unwrap()
            .track_domains
            .remove(&id)
            .is_some())
    }

    async fn list_domains(&self, server_id: Id) -> Result<Vec<Domain>, StoreError> {
        let mut domains: Vec<Domain> = self
            .inner
            .read()
            .unwrap()
            .domains
            .values()
            .filter(|d| d.owner == DomainOwner::Server(server_id))
            .cloned()
            .collect();
        domains.sort_by_key(|d| d.id);
        Ok(domains)
    }

    async fn domain_by_name(
        &self,
        server_id: Id,
        name: &str,
    ) -> Result<Option<Domain>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .domains
            .values()
            .find(|d| d.owner == DomainOwner::Server(server_id) && d.name == name)
            .cloned())
    }

    async fn create_server_domain(
        &self,
        server_id: Id,
        name: &str,
        dkim_private_key: Option<String>,
    ) -> Result<Domain, StoreError> {
        if self.domain_by_name(server_id, name).await?.is_some() {
            return Err(StoreError::Conflict("Name has already been taken".into()));
        }
        Ok(self.insert_domain(Domain {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            owner: DomainOwner::Server(server_id),
            name: name.into(),
            verified: false,
            verification_token: crate::token::generate_token(32),
            check_dmarc: true,
            check_spf: true,
            dkim_private_key,
        }))
    }

    async fn set_domain_dmarc_check(
        &self,
        domain_id: Id,
        check_dmarc: bool,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if let Some(domain) = inner.domains.get_mut(&domain_id) {
            domain.check_dmarc = check_dmarc;
        }
        Ok(())
    }

    async fn set_domain_spf_check(&self, domain_id: Id, check_spf: bool) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if let Some(domain) = inner.domains.get_mut(&domain_id) {
            domain.check_spf = check_spf;
        }
        Ok(())
    }

    async fn set_domain_verified(&self, domain_id: Id, verified: bool) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if let Some(domain) = inner.domains.get_mut(&domain_id) {
            domain.verified = verified;
        }
        Ok(())
    }

    async fn delete_domain(&self, domain_id: Id) -> Result<bool, StoreError> {
        Ok(crate::store::MemoryStore::delete_domain(self, domain_id))
    }

    async fn list_credentials(&self, server_id: Id) -> Result<Vec<Credential>, StoreError> {
        let mut credentials: Vec<Credential> = self
            .inner
            .read()
            .unwrap()
            .credentials
            .values()
            .filter(|c| c.server_id == server_id)
            .cloned()
            .collect();
        credentials.sort_by_key(|c| c.id);
        Ok(credentials)
    }

    async fn credential_by_id(
        &self,
        server_id: Id,
        id: Id,
    ) -> Result<Option<Credential>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .credentials
            .get(&id)
            .filter(|c| c.server_id == server_id)
            .cloned())
    }

    async fn create_credential_record(&self, new: NewCredential) -> Result<Credential, StoreError> {
        let key = new.key.unwrap_or_else(crate::token::generate_key);
        Ok(self.insert_credential(Credential {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            server_id: new.server_id,
            credential_type: new.credential_type,
            name: new.name,
            key,
            hold: false,
            last_used_at: None,
        }))
    }

    async fn update_credential(&self, credential: Credential) -> Result<Credential, StoreError> {
        Ok(self.insert_credential(credential))
    }

    async fn delete_credential(&self, id: Id) -> Result<bool, StoreError> {
        Ok(self
            .inner
            .write()
            .unwrap()
            .credentials
            .remove(&id)
            .is_some())
    }

    async fn list_routes(&self, server_id: Id) -> Result<Vec<Route>, StoreError> {
        let mut routes: Vec<Route> = self
            .inner
            .read()
            .unwrap()
            .routes
            .values()
            .filter(|r| r.server_id == server_id)
            .cloned()
            .collect();
        routes.sort_by_key(|r| r.id);
        Ok(routes)
    }

    async fn route_by_id(&self, server_id: Id, id: Id) -> Result<Option<Route>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .routes
            .get(&id)
            .filter(|r| r.server_id == server_id)
            .cloned())
    }

    async fn create_route_record(&self, new: NewRoute) -> Result<Route, StoreError> {
        Ok(self.insert_route(Route {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            server_id: new.server_id,
            domain_id: new.domain_id,
            name: new.name,
            token: crate::token::generate_token(8),
            mode: new.mode,
            endpoint_url: new.endpoint_url,
        }))
    }

    async fn update_route(&self, route: Route) -> Result<Route, StoreError> {
        Ok(self.insert_route(route))
    }

    async fn delete_route(&self, id: Id) -> Result<bool, StoreError> {
        Ok(self.inner.write().unwrap().routes.remove(&id).is_some())
    }

    async fn list_webhooks(&self, server_id: Id) -> Result<Vec<Webhook>, StoreError> {
        let mut webhooks: Vec<Webhook> = self
            .inner
            .read()
            .unwrap()
            .webhooks
            .values()
            .filter(|w| w.server_id == server_id)
            .cloned()
            .collect();
        webhooks.sort_by_key(|w| w.id);
        Ok(webhooks)
    }

    async fn webhook_by_id(&self, server_id: Id, id: Id) -> Result<Option<Webhook>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .webhooks
            .get(&id)
            .filter(|w| w.server_id == server_id)
            .cloned())
    }

    async fn create_webhook(&self, new: NewWebhook) -> Result<Webhook, StoreError> {
        let webhook = Webhook {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            server_id: new.server_id,
            name: new.name,
            url: new.url,
            all_events: new.all_events,
            enabled: true,
            sign: new.sign,
            events: new.events,
            headers: new.headers,
        };
        self.inner
            .write()
            .unwrap()
            .webhooks
            .insert(webhook.id, webhook.clone());
        Ok(webhook)
    }

    async fn update_webhook(&self, webhook: Webhook) -> Result<Webhook, StoreError> {
        self.inner
            .write()
            .unwrap()
            .webhooks
            .insert(webhook.id, webhook.clone());
        Ok(webhook)
    }

    async fn delete_webhook(&self, id: Id) -> Result<bool, StoreError> {
        Ok(self.inner.write().unwrap().webhooks.remove(&id).is_some())
    }

    async fn list_sender_addresses(&self, server_id: Id) -> Result<Vec<SenderAddress>, StoreError> {
        let mut addresses: Vec<SenderAddress> = self
            .inner
            .read()
            .unwrap()
            .sender_addresses
            .values()
            .filter(|a| a.server_id == server_id)
            .cloned()
            .collect();
        addresses.sort_by_key(|a| a.id);
        Ok(addresses)
    }

    async fn sender_address_by_id(
        &self,
        server_id: Id,
        id: Id,
    ) -> Result<Option<SenderAddress>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .sender_addresses
            .get(&id)
            .filter(|a| a.server_id == server_id)
            .cloned())
    }

    async fn create_sender_address(
        &self,
        new: NewSenderAddress,
    ) -> Result<SenderAddress, StoreError> {
        {
            let inner = self.inner.read().unwrap();
            if inner.sender_addresses.values().any(|a| {
                a.server_id == new.server_id
                    && a.email_address.eq_ignore_ascii_case(&new.email_address)
            }) {
                return Err(StoreError::Conflict(
                    "Email address has already been added".into(),
                ));
            }
        }
        let address = SenderAddress {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            server_id: new.server_id,
            email_address: new.email_address,
            verified: false,
            verification_token_hash: Some(new.verification_token_hash),
        };
        self.inner
            .write()
            .unwrap()
            .sender_addresses
            .insert(address.id, address.clone());
        Ok(address)
    }

    async fn confirm_sender_address(
        &self,
        token_hash: &str,
    ) -> Result<Option<SenderAddress>, StoreError> {
        let mut inner = self.inner.write().unwrap();
        let address = inner
            .sender_addresses
            .values_mut()
            .find(|a| !a.verified && a.verification_token_hash.as_deref() == Some(token_hash));
        Ok(address.map(|address| {
            address.verified = true;
            address.verification_token_hash = None;
            address.clone()
        }))
    }

    async fn delete_sender_address(&self, id: Id) -> Result<bool, StoreError> {
        Ok(self
            .inner
            .write()
            .unwrap()
            .sender_addresses
            .remove(&id)
            .is_some())
    }

    async fn confirmed_sender_address(
        &self,
        server_id: Id,
        email: &str,
    ) -> Result<bool, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .sender_addresses
            .values()
            .any(|a| {
                a.server_id == server_id
                    && a.verified
                    && a.email_address.eq_ignore_ascii_case(email)
            }))
    }

    async fn list_suppressions(&self, server_id: Id) -> Result<Vec<Suppression>, StoreError> {
        let mut suppressions: Vec<Suppression> = self
            .inner
            .read()
            .unwrap()
            .suppressions
            .values()
            .filter(|s| s.server_id == server_id)
            .cloned()
            .collect();
        suppressions.sort_by_key(|s| s.id);
        Ok(suppressions)
    }

    async fn create_suppression(&self, new: NewSuppression) -> Result<Suppression, StoreError> {
        {
            let inner = self.inner.read().unwrap();
            if inner.suppressions.values().any(|s| {
                s.server_id == new.server_id
                    && s.address == new.address
                    && s.stream_id == new.stream_id
            }) {
                return Err(StoreError::Conflict("Address is already suppressed".into()));
            }
        }
        let suppression = Suppression {
            id: self.next_id(),
            server_id: new.server_id,
            suppression_type: new.suppression_type,
            address: new.address,
            reason: new.reason,
            stream_id: new.stream_id,
        };
        self.inner
            .write()
            .unwrap()
            .suppressions
            .insert(suppression.id, suppression.clone());
        Ok(suppression)
    }

    async fn delete_suppression(&self, server_id: Id, address: &str) -> Result<bool, StoreError> {
        let mut inner = self.inner.write().unwrap();
        let id = inner
            .suppressions
            .values()
            .find(|s| s.server_id == server_id && s.address == address)
            .map(|s| s.id);
        Ok(id.map(|id| inner.suppressions.remove(&id)).is_some())
    }

    async fn list_users(&self) -> Result<Vec<User>, StoreError> {
        let mut users: Vec<User> = self.inner.read().unwrap().users.values().cloned().collect();
        users.sort_by_key(|u| u.id);
        Ok(users)
    }

    async fn user_by_id(&self, id: Id) -> Result<Option<User>, StoreError> {
        Ok(self.inner.read().unwrap().users.get(&id).cloned())
    }

    async fn create_user(&self, new: NewUser) -> Result<User, StoreError> {
        {
            let inner = self.inner.read().unwrap();
            if inner
                .users
                .values()
                .any(|u| u.email_address == new.email_address)
            {
                return Err(StoreError::Conflict(
                    "Email address has already been taken".into(),
                ));
            }
        }
        let user = User {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            email_address: new.email_address,
            first_name: new.first_name,
            last_name: new.last_name,
            admin: new.admin,
        };
        self.inner
            .write()
            .unwrap()
            .users
            .insert(user.id, user.clone());
        Ok(user)
    }

    async fn update_user(&self, user: User) -> Result<User, StoreError> {
        self.inner
            .write()
            .unwrap()
            .users
            .insert(user.id, user.clone());
        Ok(user)
    }

    async fn delete_user(&self, id: Id) -> Result<bool, StoreError> {
        let mut inner = self.inner.write().unwrap();
        // Mirror Postgres: keep the audit events, drop the person's address.
        for event in inner.auth_events.iter_mut() {
            if event.user_id == Some(id) {
                event.email_address = None;
                event.user_id = None;
            }
        }
        Ok(inner.users.remove(&id).is_some())
    }

    async fn list_ip_pools(&self) -> Result<Vec<IpPool>, StoreError> {
        let mut pools: Vec<IpPool> = self
            .inner
            .read()
            .unwrap()
            .ip_pools
            .values()
            .cloned()
            .collect();
        pools.sort_by_key(|p| p.id);
        Ok(pools)
    }

    async fn ip_pool_by_id(&self, id: Id) -> Result<Option<IpPool>, StoreError> {
        Ok(self.inner.read().unwrap().ip_pools.get(&id).cloned())
    }

    async fn create_ip_pool_with_family(
        &self,
        name: &str,
        default: bool,
        address_family: Option<String>,
    ) -> Result<IpPool, StoreError> {
        let pool = IpPool {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            name: name.into(),
            default,
            address_family,
        };
        self.inner
            .write()
            .unwrap()
            .ip_pools
            .insert(pool.id, pool.clone());
        Ok(pool)
    }

    async fn update_ip_pool(&self, pool: IpPool) -> Result<IpPool, StoreError> {
        self.inner
            .write()
            .unwrap()
            .ip_pools
            .insert(pool.id, pool.clone());
        Ok(pool)
    }

    async fn delete_ip_pool(&self, id: Id) -> Result<bool, StoreError> {
        Ok(self.inner.write().unwrap().ip_pools.remove(&id).is_some())
    }

    async fn list_ip_addresses(&self, ip_pool_id: Id) -> Result<Vec<IpAddress>, StoreError> {
        let mut addresses: Vec<IpAddress> = self
            .inner
            .read()
            .unwrap()
            .ip_addresses
            .values()
            .filter(|a| a.ip_pool_id == ip_pool_id)
            .cloned()
            .collect();
        addresses.sort_by_key(|a| a.id);
        Ok(addresses)
    }

    async fn ip_address_by_id(
        &self,
        ip_pool_id: Id,
        id: Id,
    ) -> Result<Option<IpAddress>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .ip_addresses
            .get(&id)
            .filter(|a| a.ip_pool_id == ip_pool_id)
            .cloned())
    }

    async fn create_ip_address(&self, new: NewIpAddress) -> Result<IpAddress, StoreError> {
        let address = IpAddress {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            ip_pool_id: new.ip_pool_id,
            ipv4: new.ipv4,
            ipv6: new.ipv6,
            hostname: new.hostname,
            priority: new.priority,
        };
        self.inner
            .write()
            .unwrap()
            .ip_addresses
            .insert(address.id, address.clone());
        Ok(address)
    }

    async fn delete_ip_address(&self, id: Id) -> Result<bool, StoreError> {
        Ok(self
            .inner
            .write()
            .unwrap()
            .ip_addresses
            .remove(&id)
            .is_some())
    }

    async fn record_source_address_checks(
        &self,
        checks: &[SourceAddressCheck],
        prune_pool_addresses: bool,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        let stored = &mut inner.source_address_checks;
        for check in checks {
            stored.insert(check.address.clone(), check.clone());
        }
        let cutoff = chrono::Utc::now() - chrono::Duration::days(7);
        stored.retain(|address, check| {
            check.checked_at >= cutoff
                && (!prune_pool_addresses
                    || check.origin != "pool"
                    || checks
                        .iter()
                        .any(|c| c.origin == "pool" && &c.address == address))
        });
        Ok(())
    }

    async fn list_source_address_checks(&self) -> Result<Vec<SourceAddressCheck>, StoreError> {
        let mut checks: Vec<SourceAddressCheck> = self
            .inner
            .read()
            .unwrap()
            .source_address_checks
            .values()
            .cloned()
            .collect();
        checks.sort_by(|a, b| {
            source_check_rank(&a.status)
                .cmp(&source_check_rank(&b.status))
                .then_with(|| a.address.cmp(&b.address))
        });
        Ok(checks)
    }

    async fn register_node(&self, node: &NodeRegistration) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        let now = chrono::Utc::now();
        let key = (node.instance_id.clone(), node.role.clone());
        let started_at = inner
            .cluster_nodes
            .get(&key)
            .map(|existing| existing.started_at)
            .unwrap_or(now);
        inner.cluster_nodes.insert(
            key,
            ClusterNode {
                instance_id: node.instance_id.clone(),
                role: node.role.clone(),
                node_name: node.node_name.clone(),
                version: node.version.clone(),
                details: node.details.clone(),
                started_at,
                last_seen_at: now,
                stopped_at: None,
            },
        );
        Ok(())
    }

    async fn mark_node_stopped(&self, instance_id: &str, role: &str) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if let Some(node) = inner
            .cluster_nodes
            .get_mut(&(instance_id.to_string(), role.to_string()))
        {
            node.stopped_at = Some(chrono::Utc::now());
        }
        Ok(())
    }

    async fn list_cluster_nodes(&self) -> Result<Vec<ClusterNode>, StoreError> {
        let mut nodes: Vec<ClusterNode> = self
            .inner
            .read()
            .unwrap()
            .cluster_nodes
            .values()
            .cloned()
            .collect();
        nodes.sort_by(|a, b| {
            a.node_name
                .cmp(&b.node_name)
                .then_with(|| a.role.cmp(&b.role))
                .then_with(|| a.started_at.cmp(&b.started_at))
        });
        Ok(nodes)
    }

    async fn prune_cluster_nodes(
        &self,
        unseen_days: u32,
        stopped_hours: u32,
    ) -> Result<u64, StoreError> {
        let mut inner = self.inner.write().unwrap();
        let now = chrono::Utc::now();
        let unseen = now - chrono::Duration::days(i64::from(unseen_days));
        let stopped = now - chrono::Duration::hours(i64::from(stopped_hours));
        let before = inner.cluster_nodes.len();
        inner.cluster_nodes.retain(|_, node| {
            node.last_seen_at >= unseen && node.stopped_at.is_none_or(|at| at >= stopped)
        });
        Ok((before - inner.cluster_nodes.len()) as u64)
    }

    async fn cluster_leases(&self) -> Result<Vec<NodeLeases>, StoreError> {
        // The in-memory store has no delivery queues.
        Ok(Vec::new())
    }

    async fn stored_signing_key(&self) -> Result<Option<String>, StoreError> {
        Ok(self.inner.read().unwrap().stored_signing_key.clone())
    }

    async fn store_signing_key_once(&self, pem: &str) -> Result<String, StoreError> {
        let mut inner = self.inner.write().unwrap();
        Ok(inner
            .stored_signing_key
            .get_or_insert_with(|| pem.to_string())
            .clone())
    }

    async fn set_server_ip_pool(
        &self,
        server_id: Id,
        ip_pool_id: Option<Id>,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if let Some(server) = inner.servers.get_mut(&server_id) {
            server.ip_pool_id = ip_pool_id;
        }
        Ok(())
    }
}

/// Sort order of reverse-DNS results: failures first, then the ones that
/// could not be decided, passes last.
pub fn source_check_rank(status: &str) -> u8 {
    match status {
        "no_ptr" | "mismatch" => 0,
        "lookup_failed" | "not_public" => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;

    #[tokio::test]
    async fn webhooks_persist_events_and_headers() {
        let store = MemoryStore::new();
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer secret".to_string());
        let webhook = store
            .create_webhook(NewWebhook {
                server_id: 1,
                name: "hook".into(),
                url: "https://example.com/hook".into(),
                all_events: false,
                sign: true,
                events: vec!["MessageSent".into()],
                headers: headers.clone(),
            })
            .await
            .unwrap();
        assert_eq!(webhook.events, vec!["MessageSent".to_string()]);
        assert_eq!(webhook.headers, headers);
        assert!(webhook.subscribes_to("MessageSent"));
        assert!(!webhook.subscribes_to("MessageHeld"));

        let listed = store.list_webhooks(1).await.unwrap();
        assert_eq!(listed[0].events, vec!["MessageSent".to_string()]);
        assert_eq!(listed[0].headers, headers);

        // empty events = all events (backwards compatible)
        let broad = store
            .create_webhook(NewWebhook::all(1, "all", "https://example.com/all", false))
            .await
            .unwrap();
        for event in crate::model::WEBHOOK_EVENTS {
            assert!(broad.subscribes_to(event));
        }

        // update round-trips the new fields
        let mut updated = webhook.clone();
        updated.events = vec!["MessageHeld".into()];
        updated.headers.insert("X-Extra".into(), "1".into());
        let updated = store.update_webhook(updated).await.unwrap();
        let fetched = store.webhook_by_id(1, updated.id).await.unwrap().unwrap();
        assert_eq!(fetched.events, vec!["MessageHeld".to_string()]);
        assert_eq!(
            fetched.headers.get("X-Extra").map(String::as_str),
            Some("1")
        );
    }

    #[tokio::test]
    async fn disabled_webhooks_do_not_subscribe() {
        let store = MemoryStore::new();
        let mut webhook = store
            .create_webhook(NewWebhook::all(1, "hook", "https://example.com", false))
            .await
            .unwrap();
        webhook.enabled = false;
        let webhook = store.update_webhook(webhook).await.unwrap();
        assert!(!webhook.subscribes_to("MessageSent"));
    }

    #[tokio::test]
    async fn sender_addresses_are_created_confirmed_and_authorize_sends() {
        let store = MemoryStore::new();
        let created = store
            .create_sender_address(NewSenderAddress {
                server_id: 1,
                email_address: "ada@external.example".into(),
                verification_token_hash: "hash-1".into(),
            })
            .await
            .unwrap();
        assert!(!created.verified);
        assert_eq!(created.email_address, "ada@external.example");

        // pending addresses do not authorize
        assert!(!store
            .confirmed_sender_address(1, "ada@external.example")
            .await
            .unwrap());

        // an unknown token confirms nothing
        assert!(store
            .confirm_sender_address("wrong-hash")
            .await
            .unwrap()
            .is_none());

        let confirmed = store
            .confirm_sender_address("hash-1")
            .await
            .unwrap()
            .expect("token must confirm");
        assert!(confirmed.verified);
        assert!(confirmed.verification_token_hash.is_none());

        // the token is single-use
        assert!(store
            .confirm_sender_address("hash-1")
            .await
            .unwrap()
            .is_none());

        // confirmed addresses authorize, case-insensitively, per server
        assert!(store
            .confirmed_sender_address(1, "Ada@External.Example")
            .await
            .unwrap());
        assert!(!store
            .confirmed_sender_address(2, "ada@external.example")
            .await
            .unwrap());
        assert!(!store
            .confirmed_sender_address(1, "other@external.example")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn sender_addresses_reject_duplicates_and_delete() {
        let store = MemoryStore::new();
        let new = |email: &str| NewSenderAddress {
            server_id: 1,
            email_address: email.into(),
            verification_token_hash: crate::token::generate_token(8),
        };
        let address = store
            .create_sender_address(new("ada@external.example"))
            .await
            .unwrap();
        let error = store
            .create_sender_address(new("ADA@external.example"))
            .await
            .expect_err("duplicate address must conflict");
        assert!(matches!(error, StoreError::Conflict(_)));

        assert!(store
            .sender_address_by_id(1, address.id)
            .await
            .unwrap()
            .is_some());
        // scoping: another server does not see it
        assert!(store
            .sender_address_by_id(2, address.id)
            .await
            .unwrap()
            .is_none());

        assert!(store.delete_sender_address(address.id).await.unwrap());
        assert!(!store.delete_sender_address(address.id).await.unwrap());
        assert!(store.list_sender_addresses(1).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn create_server_domain_stores_the_dkim_key_and_a_stable_verification_token() {
        let store = MemoryStore::new();
        let with_key = store
            .create_server_domain(1, "keyed.example", Some("PEM".into()))
            .await
            .unwrap();
        assert_eq!(with_key.dkim_private_key.as_deref(), Some("PEM"));
        assert!(!with_key.verification_token.is_empty());
        assert!(!with_key.verified);

        let without_key = store
            .create_server_domain(1, "plain.example", None)
            .await
            .unwrap();
        assert!(without_key.dkim_private_key.is_none());
        assert!(!without_key.verification_token.is_empty());
        assert_ne!(
            with_key.verification_token, without_key.verification_token,
            "tokens must be per-domain"
        );

        // the token and the key are stable across reads
        let reread = store
            .domain_by_name(1, "keyed.example")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reread.verification_token, with_key.verification_token);
        assert_eq!(reread.dkim_private_key, with_key.dkim_private_key);

        let error = store
            .create_server_domain(1, "keyed.example", None)
            .await
            .expect_err("duplicate domain must conflict");
        assert!(matches!(error, StoreError::Conflict(_)));
    }

    #[tokio::test]
    async fn create_user_rejects_a_duplicate_email_address() {
        let store = MemoryStore::new();
        let new = || NewUser {
            email_address: "ada@example.com".into(),
            first_name: "Ada".into(),
            last_name: "Lovelace".into(),
            admin: false,
        };
        let user = store.create_user(new()).await.unwrap();
        assert_eq!(user.email_address, "ada@example.com");
        assert!(!user.admin);
        let error = store
            .create_user(new())
            .await
            .expect_err("duplicate email must conflict");
        assert!(matches!(error, StoreError::Conflict(_)));
    }

    #[tokio::test]
    async fn organizations_default_to_and_round_trip_require_two_factor() {
        let store = MemoryStore::new();
        let organization = store
            .create_organization(NewOrganization {
                name: "Acme".into(),
                permalink: "acme".into(),
            })
            .await
            .unwrap();
        assert!(!organization.require_two_factor);

        let updated = store
            .update_organization(Organization {
                require_two_factor: true,
                ..organization.clone()
            })
            .await
            .unwrap();
        assert!(updated.require_two_factor);
        let reread = store
            .organization_by_permalink("acme")
            .await
            .unwrap()
            .unwrap();
        assert!(reread.require_two_factor);
        assert_eq!(reread.name, "Acme");

        let updated = store
            .update_organization(Organization {
                require_two_factor: false,
                ..updated
            })
            .await
            .unwrap();
        assert!(!updated.require_two_factor);

        let other = store
            .create_organization(NewOrganization {
                name: "Beta".into(),
                permalink: "beta".into(),
            })
            .await
            .unwrap();
        let error = store
            .update_organization(Organization {
                permalink: "acme".into(),
                ..other
            })
            .await
            .expect_err("duplicate permalink must conflict");
        assert!(matches!(error, StoreError::Conflict(_)));
    }

    #[tokio::test]
    async fn api_token_auth_stamps_the_credentials_last_used_at() {
        let store = MemoryStore::new();
        let organization = store
            .create_organization(NewOrganization {
                name: "Acme".into(),
                permalink: "acme".into(),
            })
            .await
            .unwrap();
        assert!(!organization.require_two_factor);

        let updated = store
            .update_organization(Organization {
                require_two_factor: true,
                ..organization.clone()
            })
            .await
            .unwrap();
        assert!(updated.require_two_factor);
        let reread = store
            .organization_by_permalink("acme")
            .await
            .unwrap()
            .unwrap();
        assert!(reread.require_two_factor);
        assert_eq!(reread.name, "Acme");

        // switching it back off round-trips too
        let updated = store
            .update_organization(Organization {
                require_two_factor: false,
                ..updated
            })
            .await
            .unwrap();
        assert!(!updated.require_two_factor);

        // a permalink collision with another organization is a conflict
        let other = store
            .create_organization(NewOrganization {
                name: "Beta".into(),
                permalink: "beta".into(),
            })
            .await
            .unwrap();
        let error = store
            .update_organization(Organization {
                permalink: "acme".into(),
                ..other
            })
            .await
            .expect_err("duplicate permalink must conflict");
        assert!(matches!(error, StoreError::Conflict(_)));
        let server = store
            .create_server(NewServer {
                organization_id: organization.id,
                name: "S".into(),
                permalink: "s".into(),
                mode: ServerMode::Live,
            })
            .await
            .unwrap();
        let credential = store
            .create_credential_record(NewCredential {
                server_id: server.id,
                credential_type: CredentialType::Api,
                name: "api".into(),
                key: Some("tok".into()),
            })
            .await
            .unwrap();
        assert!(credential.last_used_at.is_none());

        // an invalid key stamps nothing
        assert!(store.server_for_api_token("wrong").await.unwrap().is_none());
        let listed = store.list_credentials(server.id).await.unwrap();
        assert!(listed[0].last_used_at.is_none());

        // successful API-key auth records the use
        let resolved = store.server_for_api_token("tok").await.unwrap().unwrap();
        assert_eq!(resolved.id, server.id);
        let listed = store.list_credentials(server.id).await.unwrap();
        assert!(listed[0].last_used_at.is_some());

        // held credentials do not resolve
        let mut held = listed[0].clone();
        held.hold = true;
        store.update_credential(held).await.unwrap();
        assert!(store.server_for_api_token("tok").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn billing_customer_id_roundtrip() {
        let store = MemoryStore::new();
        let organization = store
            .create_organization(NewOrganization {
                name: "Acme".into(),
                permalink: "acme".into(),
            })
            .await
            .unwrap();

        // Absent by default.
        assert_eq!(
            store
                .organization_billing_customer_id(organization.id)
                .await
                .unwrap(),
            None
        );

        // Set, read back, overwrite.
        store
            .set_organization_billing_customer_id(organization.id, "cus_123")
            .await
            .unwrap();
        assert_eq!(
            store
                .organization_billing_customer_id(organization.id)
                .await
                .unwrap()
                .as_deref(),
            Some("cus_123")
        );
        store
            .set_organization_billing_customer_id(organization.id, "cus_456")
            .await
            .unwrap();
        assert_eq!(
            store
                .organization_billing_customer_id(organization.id)
                .await
                .unwrap()
                .as_deref(),
            Some("cus_456")
        );

        // Unknown organizations: get is None, set is an error.
        assert_eq!(
            store.organization_billing_customer_id(9999).await.unwrap(),
            None
        );
        assert!(store
            .set_organization_billing_customer_id(9999, "cus_x")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn deleting_a_domain_nulls_referencing_routes_rather_than_breaking_them() {
        // Mirrors the Postgres `routes.domain_id … ON DELETE SET NULL` FK:
        // deleting a domain a route points at leaves the route intact with a
        // null domain, never a dangling reference (Postal-audit item 3).
        let store = MemoryStore::new();
        let org = store
            .create_organization(NewOrganization {
                name: "Org".into(),
                permalink: "org".into(),
            })
            .await
            .unwrap();
        let server = store
            .create_server(NewServer {
                organization_id: org.id,
                name: "S".into(),
                permalink: "s".into(),
                mode: ServerMode::Live,
            })
            .await
            .unwrap();
        let domain = store
            .create_server_domain(server.id, "inbound.example", None)
            .await
            .unwrap();
        let route = store
            .create_route_record(NewRoute {
                server_id: server.id,
                domain_id: Some(domain.id),
                name: "catch-all".into(),
                mode: RouteMode::Endpoint,
                endpoint_url: Some("https://hook.example/inbound".into()),
            })
            .await
            .unwrap();
        assert_eq!(route.domain_id, Some(domain.id));

        assert!(AdminStore::delete_domain(&store, domain.id).await.unwrap());

        // The route survives, its endpoint intact, with the domain nulled.
        let surviving = store
            .route_by_id(server.id, route.id)
            .await
            .unwrap()
            .expect("route still exists after its domain is deleted");
        assert_eq!(surviving.domain_id, None);
        assert_eq!(
            surviving.endpoint_url.as_deref(),
            Some("https://hook.example/inbound")
        );
    }

    /// The same rule as the Postgres test: stopped entries go after
    /// `stopped_hours`, the others after `unseen_days` without a heartbeat.
    #[tokio::test]
    async fn cluster_nodes_are_pruned_when_stopped_or_long_unseen() {
        let store = MemoryStore::new();
        for id in ["web-live", "web-stopped", "web-gone"] {
            store
                .register_node(&NodeRegistration {
                    instance_id: id.into(),
                    role: "web".into(),
                    node_name: "mail-1".into(),
                    version: "1.0.0".into(),
                    details: serde_json::json!({}),
                })
                .await
                .unwrap();
        }
        store.mark_node_stopped("web-stopped", "web").await.unwrap();
        assert_eq!(store.prune_cluster_nodes(7, 24).await.unwrap(), 0);
        {
            let mut inner = store.inner.write().unwrap();
            let now = chrono::Utc::now();
            let key = |id: &str| (id.to_string(), "web".to_string());
            inner
                .cluster_nodes
                .get_mut(&key("web-stopped"))
                .unwrap()
                .stopped_at = Some(now - chrono::Duration::hours(25));
            inner
                .cluster_nodes
                .get_mut(&key("web-gone"))
                .unwrap()
                .last_seen_at = now - chrono::Duration::days(8);
        }
        assert_eq!(store.prune_cluster_nodes(7, 24).await.unwrap(), 2);
        let left = store.list_cluster_nodes().await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].instance_id, "web-live");
    }
}
