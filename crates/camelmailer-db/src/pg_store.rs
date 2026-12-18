//! The PostgreSQL implementations of the storage traits.
//!
//! [`PgStore`] implements both the async [`AdminStore`] (Admin API) and the
//! sync [`Store`] used by the SMTP session state machine. The sync methods
//! bridge onto the async pool via `block_in_place`, so they must run on a
//! multi-threaded tokio runtime (which the SMTP server does).

use crate::webhook_payload::{
    message_hash_from_row, postal_webhook_timestamp, MESSAGE_HASH_COLUMNS,
};
use async_trait::async_trait;
use camelmailer_core::{
    auth, store, token, ActivityEvent, AdminApiKey, AdminStore, Campaign, CampaignStats,
    CampaignUpdate, Credential, CredentialType, DeliveryRecord, Domain, DomainOwner, HeldDeletion,
    HoldCancellation, Id, IdempotencyLookup, IdempotencyRequest, IpAddress, IpPool, MessageFilter,
    MessageRecord, MessageScope, MessageSink, NewCampaign, NewCredential, NewIpAddress,
    NewOrganization, NewRoute, NewSenderAddress, NewServer, NewSuppression, NewUser, NewWebhook,
    Organization, OutboundRelease, OutboundRetry, QueueMessagesOutcome, QueuedMessage,
    ResolvedRoute, Route, RouteMode, SendOperationItem, SendOperationResult, SendPlanItem,
    SenderAddress, Server, ServerMode, Store, StoreError, StoreSendOutcome, StoredSendResult,
    Subscription, Suppression, TrackDomain, User, Webhook, RETRYABLE_OUTBOUND_STATUSES,
};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use std::future::Future;
use std::net::IpAddr;

#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
    handle: tokio::runtime::Handle,
}

impl PgStore {
    /// The organization's quota and suspension columns.
    pub async fn organization_policy_async(
        &self,
        organization_id: Id,
    ) -> Result<camelmailer_core::OrganizationPolicy, sqlx::Error> {
        let row = sqlx::query(&format!(
            "SELECT monthly_send_limit, suspended, suspension_reason, {RETENTION_COLUMNS}
             FROM organizations WHERE id = $1"
        ))
        .bind(organization_id as i64)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row
            .map(|row| camelmailer_core::OrganizationPolicy {
                monthly_send_limit: row.get("monthly_send_limit"),
                suspended: row.get("suspended"),
                suspension_reason: row.get("suspension_reason"),
                retention: retention_overrides_from_row(&row),
            })
            .unwrap_or_default())
    }

    /// Outgoing messages of an organization in one calendar month.
    pub async fn organization_send_usage_async(
        &self,
        organization_id: Id,
        month: camelmailer_core::UsageMonth,
    ) -> Result<i64, sqlx::Error> {
        let row = sqlx::query(
            "SELECT sent FROM organization_send_counters
             WHERE organization_id = $1 AND month = $2",
        )
        .bind(organization_id as i64)
        .bind(month.first_day())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| row.get::<i64, _>("sent")).unwrap_or(0))
    }

    /// Must be created from within a tokio runtime.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            handle: tokio::runtime::Handle::current(),
        }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Bridge for the sync [`Store`] trait. Uses `block_in_place` when
    /// called from a runtime thread (requires the multi-thread flavor).
    fn wait<F: Future>(&self, future: F) -> F::Output {
        match tokio::runtime::Handle::try_current() {
            Ok(_) => tokio::task::block_in_place(|| self.handle.block_on(future)),
            Err(_) => self.handle.block_on(future),
        }
    }

    fn sqlx_error(error: sqlx::Error) -> StoreError {
        if let sqlx::Error::Database(db_error) = &error {
            if db_error.code().as_deref() == Some("23505") {
                let message = match db_error.constraint() {
                    Some(constraint)
                        if constraint.starts_with("domains")
                            || constraint.starts_with("track_domains") =>
                    {
                        "Name has already been taken"
                    }
                    Some(constraint) if constraint.starts_with("suppressions") => {
                        "Address is already suppressed"
                    }
                    Some(constraint) if constraint.starts_with("users") => {
                        "Email address has already been taken"
                    }
                    _ => "Permalink has already been taken",
                };
                return StoreError::Conflict(message.into());
            }
        }
        StoreError::Other(error.to_string())
    }
}

fn organization_from_row(row: &PgRow) -> Organization {
    Organization {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        name: row.get("name"),
        permalink: row.get("permalink"),
        require_two_factor: row.get("require_two_factor"),
    }
}

fn admin_api_key_from_row(row: &PgRow) -> AdminApiKey {
    AdminApiKey {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        name: row.get("name"),
        key_prefix: row.get("key_prefix"),
        organization_id: row
            .get::<Option<i64>, _>("organization_id")
            .map(|id| id as Id),
        server_id: row.get::<Option<i64>, _>("server_id").map(|id| id as Id),
    }
}

fn track_domain_from_row(row: &PgRow) -> TrackDomain {
    TrackDomain {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        server_id: row.get::<i64, _>("server_id") as Id,
        name: row.get("name"),
        verified: row.get("verified"),
    }
}

fn server_from_row(row: &PgRow) -> Server {
    Server {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        organization_id: row.get::<i64, _>("organization_id") as Id,
        name: row.get("name"),
        permalink: row.get("permalink"),
        token: row.get("token"),
        mode: match row.get::<String, _>("mode").as_str() {
            "Development" => ServerMode::Development,
            _ => ServerMode::Live,
        },
        suspended: row.get("suspended"),
        suspension_reason: row.get("suspension_reason"),
        privacy_mode: row.get("privacy_mode"),
        log_smtp_data: row.get("log_smtp_data"),
        allow_sender: row.get("allow_sender"),
        send_limit: row.get("send_limit"),
        ip_pool_id: row.get::<Option<i64>, _>("ip_pool_id").map(|id| id as Id),
        track_opens: row.get("track_opens"),
        track_clicks: row.get("track_clicks"),
        spam_threshold: row.get("spam_threshold"),
        outbound_spam_threshold: row.get("outbound_spam_threshold"),
        bounce_hook_url: row.get("bounce_hook_url"),
        delivery_hook_url: row.get("delivery_hook_url"),
        inbound_domain: row.get("inbound_domain"),
        broadcast_physical_address: row.get("broadcast_physical_address"),
        color: row.get("color"),
        default_stream_id: row
            .get::<Option<i64>, _>("default_stream_id")
            .map(|id| id as Id),
    }
}

fn credential_from_row(row: &PgRow) -> Credential {
    Credential {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        server_id: row.get::<i64, _>("server_id") as Id,
        credential_type: match row.get::<String, _>("type").as_str() {
            "API" => CredentialType::Api,
            "SMTP-IP" => CredentialType::SmtpIp,
            _ => CredentialType::Smtp,
        },
        name: row.get("name"),
        key: row.get("key"),
        hold: row.get("hold"),
        last_used_at: row.get("last_used_at"),
    }
}

fn route_from_row(row: &PgRow) -> Route {
    Route {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        server_id: row.get::<i64, _>("server_id") as Id,
        domain_id: row.get::<Option<i64>, _>("domain_id").map(|id| id as Id),
        name: row.get("name"),
        token: row.get("token"),
        mode: route_mode_from_str(&row.get::<String, _>("mode")),
        endpoint_url: row.get("endpoint_url"),
    }
}

fn route_mode_from_str(mode: &str) -> RouteMode {
    match mode {
        "Accept" => RouteMode::Accept,
        "Hold" => RouteMode::Hold,
        "Bounce" => RouteMode::Bounce,
        "Reject" => RouteMode::Reject,
        _ => RouteMode::Endpoint,
    }
}

fn route_mode_to_str(mode: RouteMode) -> &'static str {
    match mode {
        RouteMode::Endpoint => "Endpoint",
        RouteMode::Accept => "Accept",
        RouteMode::Hold => "Hold",
        RouteMode::Bounce => "Bounce",
        RouteMode::Reject => "Reject",
    }
}

fn credential_type_to_str(credential_type: CredentialType) -> &'static str {
    match credential_type {
        CredentialType::Smtp => "SMTP",
        CredentialType::Api => "API",
        CredentialType::SmtpIp => "SMTP-IP",
    }
}

fn domain_from_row(row: &PgRow) -> Domain {
    let owner_id = row.get::<i64, _>("owner_id") as Id;
    Domain {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        owner: match row.get::<String, _>("owner_type").as_str() {
            "Organization" => DomainOwner::Organization(owner_id),
            _ => DomainOwner::Server(owner_id),
        },
        name: row.get("name"),
        verified: row.get("verified"),
        verification_token: row.get("verification_token"),
        check_dmarc: row.get("check_dmarc"),
        check_spf: row.get("check_spf"),
        dkim_private_key: row.get("dkim_private_key"),
    }
}

fn webhook_from_row(row: &PgRow) -> Webhook {
    Webhook {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        server_id: row.get::<i64, _>("server_id") as Id,
        name: row.get("name"),
        url: row.get("url"),
        all_events: row.get("all_events"),
        enabled: row.get("enabled"),
        sign: row.get("sign"),
        events: serde_json::from_value(row.get::<serde_json::Value, _>("events"))
            .unwrap_or_default(),
        headers: serde_json::from_value(row.get::<serde_json::Value, _>("headers"))
            .unwrap_or_default(),
    }
}

pub(crate) async fn enqueue_webhook_requests(
    tx: &mut Transaction<'_, Postgres>,
    server_id: Id,
    event: &str,
    payload: &serde_json::Value,
) -> Result<(), sqlx::Error> {
    // A webhook request keeps a foreign key to its subscription. Hold each
    // snapshotted row until the requests and their owning state transition
    // commit, so a concurrent deletion cannot invalidate a later insert and
    // roll back the state or queue action.
    let webhooks = sqlx::query(
        "SELECT * FROM webhooks
         WHERE server_id = $1
         ORDER BY id
         FOR KEY SHARE",
    )
    .bind(server_id as i64)
    .fetch_all(&mut **tx)
    .await?;
    let timestamp = chrono::Utc::now().timestamp();
    for webhook in webhooks
        .iter()
        .map(webhook_from_row)
        .filter(|webhook| webhook.subscribes_to(event))
    {
        let uuid = camelmailer_core::token::generate_uuid();
        let body = serde_json::json!({
            "event": event,
            "timestamp": timestamp,
            "uuid": uuid,
            "payload": payload,
        });
        let headers = serde_json::to_value(&webhook.headers).unwrap_or_default();
        sqlx::query(
            "INSERT INTO webhook_requests
                 (server_id, webhook_id, uuid, event, url, payload, sign, headers)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(server_id as i64)
        .bind(webhook.id as i64)
        .bind(&uuid)
        .bind(event)
        .bind(&webhook.url)
        .bind(body.to_string())
        .bind(webhook.sign)
        .bind(&headers)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// The suppression side of an ARF complaint resolved through a one-click
/// unsubscribe token: an idempotent stream-scoped `complaint` suppression
/// plus the opt-out for that stream, inside the caller's tenant transaction.
async fn write_feedback_complaint(
    tx: &mut Transaction<'_, Postgres>,
    server_id: Id,
    stream_id: Option<Id>,
    address: &str,
) -> Result<(), sqlx::Error> {
    // ON CONFLICT DO NOTHING against the
    // (server_id, address, COALESCE(stream_id, 0)) unique index.
    sqlx::query(
        "INSERT INTO suppressions (server_id, type, address, reason, stream_id)
         VALUES ($1, 'complaint', $2, 'Spam complaint (feedback loop)', $3)
         ON CONFLICT (server_id, address, COALESCE(stream_id, 0)) DO NOTHING",
    )
    .bind(server_id as i64)
    .bind(address)
    .bind(stream_id.map(|id| id as i64))
    .execute(&mut **tx)
    .await?;
    // Flip the opt-in to `unsubscribed` for the targeted stream.
    if let Some(stream_id) = stream_id {
        sqlx::query(
            "INSERT INTO subscriptions (server_id, stream_id, address, status)
             VALUES ($1, $2, $3, 'unsubscribed')
             ON CONFLICT (server_id, stream_id, address)
             DO UPDATE SET status = 'unsubscribed'",
        )
        .bind(server_id as i64)
        .bind(stream_id as i64)
        .bind(address)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

fn sender_address_from_row(row: &PgRow) -> SenderAddress {
    SenderAddress {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        server_id: row.get::<i64, _>("server_id") as Id,
        email_address: row.get("email_address"),
        verified: row.get("verified"),
        verification_token_hash: row.get("verification_token_hash"),
    }
}

fn suppression_from_row(row: &PgRow) -> Suppression {
    Suppression {
        id: row.get::<i64, _>("id") as Id,
        server_id: row.get::<i64, _>("server_id") as Id,
        suppression_type: row.get("type"),
        address: row.get("address"),
        reason: row.get("reason"),
        stream_id: row.get::<Option<i64>, _>("stream_id").map(|id| id as Id),
    }
}

fn subscription_from_row(row: &PgRow) -> Subscription {
    Subscription {
        id: row.get::<i64, _>("id") as Id,
        server_id: row.get::<i64, _>("server_id") as Id,
        stream_id: row.get::<i64, _>("stream_id") as Id,
        address: row.get("address"),
        status: row.get("status"),
        created_at: row.get("created_at"),
    }
}

fn campaign_from_row(row: &PgRow) -> Campaign {
    Campaign {
        id: row.get::<i64, _>("id") as Id,
        server_id: row.get::<i64, _>("server_id") as Id,
        stream_id: row.get::<i64, _>("stream_id") as Id,
        name: row.get("name"),
        subject: row.get("subject"),
        from_address: row.get("from_address"),
        html_body: row.get("html_body"),
        text_body: row.get("text_body"),
        status: row.get("status"),
        total: row.get::<i32, _>("total") as i64,
        sent: row.get::<i32, _>("sent") as i64,
        scheduled_at: row.get("scheduled_at"),
        created_at: row.get("created_at"),
        completed_at: row.get("completed_at"),
    }
}

fn user_from_row(row: &PgRow) -> User {
    User {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        email_address: row.get("email_address"),
        first_name: row.get("first_name"),
        last_name: row.get("last_name"),
        admin: row.get("admin"),
    }
}

fn ip_pool_from_row(row: &PgRow) -> IpPool {
    IpPool {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        name: row.get("name"),
        default: row.get("default"),
        address_family: row.get("address_family"),
    }
}

fn ip_address_from_row(row: &PgRow) -> IpAddress {
    IpAddress {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        ip_pool_id: row.get::<i64, _>("ip_pool_id") as Id,
        ipv4: row.get("ipv4"),
        ipv6: row.get("ipv6"),
        hostname: row.get("hostname"),
        priority: row.get("priority"),
    }
}

/// Establish the tenant context on a transaction (`SET LOCAL`), scoping all
/// RLS-protected tables (messages, suppressions) to one mail server.
/// Put a stored outgoing message into the delivery queue with a fresh
/// attempt count, as transactional or bulk mail and with the IP pool it
/// would have been sent from. `manual` marks a release by a person.
async fn enqueue_stored_outbound(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    server_id: Id,
    message_id: i64,
    manual: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO queued_messages (message_id, server_id, domain, bulk, source_pool_id, manual)
         SELECT m.id, $2, coalesce(split_part(m.rcpt_to, '@', 2), ''), coalesce(
             (SELECT stream_type = 'broadcast' FROM message_streams WHERE id = m.stream_id),
             false),
             COALESCE(
                 (SELECT ip_pool_id FROM message_streams
                  WHERE id = m.stream_id AND server_id = $2),
                 (SELECT ip_pool_id FROM servers WHERE id = $2)),
             $3
         FROM messages m WHERE m.id = $1",
    )
    .bind(message_id)
    .bind(server_id as i64)
    .bind(manual)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(crate) async fn set_tenant_context(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    server_id: Id,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(server_id.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

const ROUTE_WITH_SERVER: &str = r#"
    SELECT r.id, r.uuid, r.server_id, r.domain_id, r.name, r.token, r.mode, r.endpoint_url,
           COALESCE(d.name, '') AS domain_name,
           s.id AS s_id, s.uuid AS s_uuid, s.organization_id, s.name AS s_name,
           s.permalink, s.token AS s_token, s.mode AS s_mode, s.suspended,
           s.suspension_reason, s.privacy_mode, s.log_smtp_data, s.allow_sender,
           s.ip_pool_id AS s_ip_pool_id, s.track_opens, s.track_clicks,
           s.spam_threshold, s.outbound_spam_threshold, s.bounce_hook_url,
           s.delivery_hook_url, s.inbound_domain, s.broadcast_physical_address,
           s.color, s.default_stream_id, s.send_limit
    FROM routes r
    JOIN servers s ON s.id = r.server_id
    LEFT JOIN domains d ON d.id = r.domain_id
"#;

fn resolved_route_from_row(row: &PgRow) -> ResolvedRoute {
    ResolvedRoute {
        route: route_from_row(row),
        server: Server {
            id: row.get::<i64, _>("s_id") as Id,
            uuid: row.get("s_uuid"),
            organization_id: row.get::<i64, _>("organization_id") as Id,
            name: row.get("s_name"),
            permalink: row.get("permalink"),
            token: row.get("s_token"),
            mode: match row.get::<String, _>("s_mode").as_str() {
                "Development" => ServerMode::Development,
                _ => ServerMode::Live,
            },
            suspended: row.get("suspended"),
            suspension_reason: row.get("suspension_reason"),
            privacy_mode: row.get("privacy_mode"),
            log_smtp_data: row.get("log_smtp_data"),
            allow_sender: row.get("allow_sender"),
            send_limit: row.get("send_limit"),
            ip_pool_id: row.get::<Option<i64>, _>("s_ip_pool_id").map(|id| id as Id),
            track_opens: row.get("track_opens"),
            track_clicks: row.get("track_clicks"),
            spam_threshold: row.get("spam_threshold"),
            outbound_spam_threshold: row.get("outbound_spam_threshold"),
            bounce_hook_url: row.get("bounce_hook_url"),
            delivery_hook_url: row.get("delivery_hook_url"),
            inbound_domain: row.get("inbound_domain"),
            broadcast_physical_address: row.get("broadcast_physical_address"),
            color: row.get("color"),
            default_stream_id: row
                .get::<Option<i64>, _>("default_stream_id")
                .map(|id| id as Id),
        },
        domain_name: row.get("domain_name"),
    }
}

// --------------------------------------------------------- async helpers

impl PgStore {
    pub async fn organization_async(&self, id: Id) -> Result<Option<Organization>, StoreError> {
        sqlx::query("SELECT * FROM organizations WHERE id = $1")
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(organization_from_row))
            .map_err(Self::sqlx_error)
    }

    /// The source IPv4 address to use for a server's outbound mail: the
    /// highest-priority (lowest priority number) address in the server's
    /// IP pool, if any.
    pub async fn source_ip_for_server(&self, server_id: Id) -> Option<std::net::IpAddr> {
        let row = self
            .wait(async {
                sqlx::query(
                    "SELECT a.ipv4 FROM ip_addresses a
                 JOIN servers s ON s.ip_pool_id = a.ip_pool_id
                 WHERE s.id = $1
                 ORDER BY a.priority, a.id
                 LIMIT 1",
                )
                .bind(server_id as i64)
                .fetch_optional(&self.pool)
                .await
            })
            .ok()
            .flatten()?;
        row.get::<String, _>("ipv4").parse().ok()
    }

    pub async fn domain_by_id(&self, id: Id) -> Result<Option<Domain>, StoreError> {
        sqlx::query("SELECT * FROM domains WHERE id = $1")
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(domain_from_row))
            .map_err(Self::sqlx_error)
    }

    pub async fn server_async(&self, id: Id) -> Result<Option<Server>, StoreError> {
        sqlx::query("SELECT * FROM servers WHERE id = $1")
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(server_from_row))
            .map_err(Self::sqlx_error)
    }

    pub async fn create_domain(
        &self,
        owner: DomainOwner,
        name: &str,
        verified: bool,
        dkim_private_key: Option<&str>,
    ) -> Result<Domain, StoreError> {
        let (owner_type, owner_id) = match owner {
            DomainOwner::Organization(id) => ("Organization", id as i64),
            DomainOwner::Server(id) => ("Server", id as i64),
        };
        let uuid = token::generate_uuid();
        let verification_token = token::generate_token(32);
        let row = sqlx::query(
            "INSERT INTO domains
                 (uuid, owner_type, owner_id, name, verified,
                  verification_token, dkim_private_key)
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
        )
        .bind(&uuid)
        .bind(owner_type)
        .bind(owner_id)
        .bind(name)
        .bind(verified)
        .bind(&verification_token)
        .bind(dkim_private_key)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(Domain {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            owner,
            name: name.into(),
            verified,
            verification_token,
            check_dmarc: true,
            check_spf: true,
            dkim_private_key: dkim_private_key.map(str::to_string),
        })
    }

    pub async fn create_route(
        &self,
        server_id: Id,
        domain_id: Option<Id>,
        name: &str,
        mode: RouteMode,
    ) -> Result<Route, StoreError> {
        self.create_route_with_endpoint(server_id, domain_id, name, mode, None)
            .await
    }

    pub async fn create_route_with_endpoint(
        &self,
        server_id: Id,
        domain_id: Option<Id>,
        name: &str,
        mode: RouteMode,
        endpoint_url: Option<String>,
    ) -> Result<Route, StoreError> {
        let uuid = token::generate_uuid();
        let route_token = token::generate_token(8);
        let row = sqlx::query(
            "INSERT INTO routes (uuid, server_id, domain_id, name, token, mode, endpoint_url)
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
        )
        .bind(&uuid)
        .bind(server_id as i64)
        .bind(domain_id.map(|id| id as i64))
        .bind(name)
        .bind(&route_token)
        .bind(route_mode_to_str(mode))
        .bind(&endpoint_url)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(Route {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            server_id,
            domain_id,
            name: name.into(),
            token: route_token,
            mode,
            endpoint_url,
        })
    }

    pub async fn create_credential(
        &self,
        server_id: Id,
        credential_type: CredentialType,
        key: &str,
    ) -> Result<Credential, StoreError> {
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO credentials (uuid, server_id, type, name, key)
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
        .bind(&uuid)
        .bind(server_id as i64)
        .bind(credential_type_to_str(credential_type))
        .bind("Credential")
        .bind(key)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(Credential {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            server_id,
            credential_type,
            name: "Credential".into(),
            key: key.into(),
            hold: false,
            last_used_at: None,
        })
    }
}

// ------------------------------------------------------------- AdminStore

#[async_trait]
impl AdminStore for PgStore {
    async fn list_organizations(&self) -> Result<Vec<Organization>, StoreError> {
        sqlx::query("SELECT * FROM organizations ORDER BY name")
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(organization_from_row).collect())
            .map_err(Self::sqlx_error)
    }

    async fn organization_by_permalink(
        &self,
        permalink: &str,
    ) -> Result<Option<Organization>, StoreError> {
        sqlx::query("SELECT * FROM organizations WHERE permalink = $1")
            .bind(permalink)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(organization_from_row))
            .map_err(Self::sqlx_error)
    }

    async fn create_organization(&self, new: NewOrganization) -> Result<Organization, StoreError> {
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO organizations (uuid, name, permalink)
             VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(&uuid)
        .bind(&new.name)
        .bind(&new.permalink)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(Organization {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            name: new.name,
            permalink: new.permalink,
            require_two_factor: false,
        })
    }

    async fn update_organization(
        &self,
        organization: Organization,
    ) -> Result<Organization, StoreError> {
        sqlx::query(
            "UPDATE organizations SET name = $2, permalink = $3, require_two_factor = $4
             WHERE id = $1",
        )
        .bind(organization.id as i64)
        .bind(&organization.name)
        .bind(&organization.permalink)
        .bind(organization.require_two_factor)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(organization)
    }

    async fn organization_policy(
        &self,
        organization_id: Id,
    ) -> Result<camelmailer_core::OrganizationPolicy, StoreError> {
        self.organization_policy_async(organization_id)
            .await
            .map_err(Self::sqlx_error)
    }

    async fn set_organization_policy(
        &self,
        organization_id: Id,
        policy: &camelmailer_core::OrganizationPolicy,
    ) -> Result<(), StoreError> {
        let result = sqlx::query(
            "UPDATE organizations
             SET monthly_send_limit = $2, suspended = $3, suspension_reason = $4,
                 retention_message_content_days = $5,
                 retention_message_metadata_days = $6,
                 retention_webhook_log_days = $7,
                 retention_dmarc_report_days = $8
             WHERE id = $1",
        )
        .bind(organization_id as i64)
        .bind(policy.monthly_send_limit)
        .bind(policy.suspended)
        .bind(&policy.suspension_reason)
        .bind(policy.retention.message_content_days.map(|d| d as i32))
        .bind(policy.retention.message_metadata_days.map(|d| d as i32))
        .bind(policy.retention.webhook_log_days.map(|d| d as i32))
        .bind(policy.retention.dmarc_report_days.map(|d| d as i32))
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        if result.rows_affected() == 0 {
            return Err(StoreError::Other(format!(
                "organization {organization_id} not found"
            )));
        }
        Ok(())
    }

    async fn organization_send_usage(
        &self,
        organization_id: Id,
        month: camelmailer_core::UsageMonth,
    ) -> Result<i64, StoreError> {
        self.organization_send_usage_async(organization_id, month)
            .await
            .map_err(Self::sqlx_error)
    }

    async fn enqueue_lifecycle_event(
        &self,
        event: &camelmailer_core::LifecycleEvent,
    ) -> Result<(), StoreError> {
        sqlx::query("INSERT INTO lifecycle_events (uuid, event, payload) VALUES ($1, $2, $3)")
            .bind(&event.id)
            .bind(&event.event)
            .bind(event.body())
            .execute(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(())
    }

    async fn organization_billing_customer_id(
        &self,
        organization_id: Id,
    ) -> Result<Option<String>, StoreError> {
        sqlx::query("SELECT billing_customer_id FROM organizations WHERE id = $1")
            .bind(organization_id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.and_then(|row| row.get::<Option<String>, _>("billing_customer_id")))
            .map_err(Self::sqlx_error)
    }

    async fn set_organization_billing_customer_id(
        &self,
        organization_id: Id,
        customer_id: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx::query("UPDATE organizations SET billing_customer_id = $2 WHERE id = $1")
            .bind(organization_id as i64)
            .bind(customer_id)
            .execute(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        if result.rows_affected() == 0 {
            return Err(StoreError::Other(format!(
                "organization {organization_id} not found"
            )));
        }
        Ok(())
    }

    async fn delete_organization(&self, id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn servers_for_organization(
        &self,
        organization_id: Id,
    ) -> Result<Vec<Server>, StoreError> {
        sqlx::query("SELECT * FROM servers WHERE organization_id = $1 ORDER BY id")
            .bind(organization_id as i64)
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(server_from_row).collect())
            .map_err(Self::sqlx_error)
    }

    async fn server_by_permalink(
        &self,
        organization_id: Id,
        permalink: &str,
    ) -> Result<Option<Server>, StoreError> {
        sqlx::query("SELECT * FROM servers WHERE organization_id = $1 AND permalink = $2")
            .bind(organization_id as i64)
            .bind(permalink)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(server_from_row))
            .map_err(Self::sqlx_error)
    }

    async fn create_server(&self, new: NewServer) -> Result<Server, StoreError> {
        let uuid = token::generate_uuid();
        let server_token = token::generate_token(6);
        let mode = match new.mode {
            ServerMode::Live => "Live",
            ServerMode::Development => "Development",
        };
        let row = sqlx::query(
            "INSERT INTO servers (uuid, organization_id, name, permalink, token, mode)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
        )
        .bind(&uuid)
        .bind(new.organization_id as i64)
        .bind(&new.name)
        .bind(&new.permalink)
        .bind(&server_token)
        .bind(mode)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        let server_id = row.get::<i64, _>("id") as Id;

        // Give every new server a built-in transactional stream (parity with
        // the 0012 migration's backfill) and point default_stream_id at it.
        let default_stream_id = sqlx::query(
            "INSERT INTO message_streams (uuid, server_id, name, permalink, stream_type)
             VALUES ($1, $2, 'Default Transactional Stream', 'outbound', 'transactional')
             RETURNING id",
        )
        .bind(token::generate_uuid())
        .bind(server_id as i64)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?
        .get::<i64, _>("id") as Id;
        sqlx::query("UPDATE servers SET default_stream_id = $2 WHERE id = $1")
            .bind(server_id as i64)
            .bind(default_stream_id as i64)
            .execute(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;

        Ok(Server {
            id: server_id,
            uuid,
            organization_id: new.organization_id,
            name: new.name,
            permalink: new.permalink,
            token: server_token,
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
            default_stream_id: Some(default_stream_id),
        })
    }

    async fn update_server(&self, server: Server) -> Result<Server, StoreError> {
        sqlx::query(
            "UPDATE servers SET name = $2, suspended = $3, suspension_reason = $4,
                    privacy_mode = $5, log_smtp_data = $6, allow_sender = $7,
                    mode = $8, track_opens = $9, track_clicks = $10,
                    spam_threshold = $11, outbound_spam_threshold = $12,
                    bounce_hook_url = $13, delivery_hook_url = $14,
                    inbound_domain = $15, broadcast_physical_address = $16,
                    color = $17, default_stream_id = $18, send_limit = $19
             WHERE id = $1",
        )
        .bind(server.id as i64)
        .bind(&server.name)
        .bind(server.suspended)
        .bind(&server.suspension_reason)
        .bind(server.privacy_mode)
        .bind(server.log_smtp_data)
        .bind(server.allow_sender)
        .bind(match server.mode {
            ServerMode::Live => "Live",
            ServerMode::Development => "Development",
        })
        .bind(server.track_opens)
        .bind(server.track_clicks)
        .bind(server.spam_threshold)
        .bind(server.outbound_spam_threshold)
        .bind(&server.bounce_hook_url)
        .bind(&server.delivery_hook_url)
        .bind(&server.inbound_domain)
        .bind(&server.broadcast_physical_address)
        .bind(&server.color)
        .bind(server.default_stream_id.map(|id| id as i64))
        .bind(server.send_limit)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(server)
    }

    async fn delete_server(&self, id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM servers WHERE id = $1")
            .bind(id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn admin_api_key_valid(&self, key: &str) -> Result<bool, StoreError> {
        // Look up by the hash of the presented key; the plaintext is never stored.
        sqlx::query("UPDATE admin_api_keys SET last_used_at = now() WHERE key_hash = $1")
            .bind(auth::hash_token(key))
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn admin_api_key_auth(&self, key: &str) -> Result<Option<AdminApiKey>, StoreError> {
        sqlx::query(
            "UPDATE admin_api_keys SET last_used_at = now() WHERE key_hash = $1
             RETURNING id, uuid, name, key_prefix, organization_id, server_id",
        )
        .bind(auth::hash_token(key))
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.as_ref().map(admin_api_key_from_row))
        .map_err(Self::sqlx_error)
    }

    async fn create_admin_api_key(&self, name: &str, key: &str) -> Result<(), StoreError> {
        self.create_admin_api_key_record(name, key, None, None)
            .await
            .map(|_| ())
    }

    async fn find_servers_by_permalink(
        &self,
        permalink: &str,
    ) -> Result<Vec<(Organization, Server)>, StoreError> {
        let rows = sqlx::query(
            "SELECT s.*,
                    o.id AS o_id, o.uuid AS o_uuid, o.name AS o_name,
                    o.permalink AS o_permalink, o.require_two_factor AS o_require_two_factor
             FROM servers s
             JOIN organizations o ON o.id = s.organization_id
             WHERE s.permalink = $1
             ORDER BY s.id",
        )
        .bind(permalink)
        .fetch_all(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(rows
            .iter()
            .map(|row| {
                (
                    Organization {
                        id: row.get::<i64, _>("o_id") as Id,
                        uuid: row.get("o_uuid"),
                        name: row.get("o_name"),
                        permalink: row.get("o_permalink"),
                        require_two_factor: row.get("o_require_two_factor"),
                    },
                    server_from_row(row),
                )
            })
            .collect())
    }

    async fn server_for_api_token(&self, key: &str) -> Result<Option<Server>, StoreError> {
        let server = sqlx::query(
            "SELECT s.* FROM credentials c
             JOIN servers s ON s.id = c.server_id
             WHERE c.type = 'API' AND c.key = $1 AND NOT c.hold",
        )
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::sqlx_error)?
        .as_ref()
        .map(server_from_row);
        if server.is_some() {
            let _ = sqlx::query("UPDATE credentials SET last_used_at = now() WHERE key = $1")
                .bind(key)
                .execute(&self.pool)
                .await;
        }
        Ok(server)
    }

    async fn authenticated_domain(
        &self,
        server_id: Id,
        domain_name: &str,
    ) -> Result<Option<Id>, StoreError> {
        sqlx::query(
            "SELECT d.id FROM domains d
             JOIN servers s ON s.id = $1
             WHERE d.verified AND d.name = $2
               AND ((d.owner_type = 'Server' AND d.owner_id = s.id)
                 OR (d.owner_type = 'Organization' AND d.owner_id = s.organization_id))
             LIMIT 1",
        )
        .bind(server_id as i64)
        .bind(domain_name)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(|row| row.get::<i64, _>("id") as Id))
        .map_err(Self::sqlx_error)
    }

    async fn list_admin_api_keys(&self) -> Result<Vec<AdminApiKey>, StoreError> {
        sqlx::query(
            "SELECT id, uuid, name, key_prefix, organization_id, server_id
             FROM admin_api_keys ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.iter().map(admin_api_key_from_row).collect())
        .map_err(Self::sqlx_error)
    }

    async fn create_admin_api_key_record(
        &self,
        name: &str,
        key: &str,
        organization_id: Option<Id>,
        server_id: Option<Id>,
    ) -> Result<AdminApiKey, StoreError> {
        let uuid = token::generate_uuid();
        let key_prefix: String = key.chars().take(6).collect();
        // Store only the hash and a short display prefix; the caller returns
        // the plaintext to the operator exactly once.
        let row = sqlx::query(
            "INSERT INTO admin_api_keys (uuid, name, key_hash, key_prefix, organization_id, server_id)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
        )
        .bind(&uuid)
        .bind(name)
        .bind(auth::hash_token(key))
        .bind(&key_prefix)
        .bind(organization_id.map(|id| id as i64))
        .bind(server_id.map(|id| id as i64))
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(AdminApiKey {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            name: name.into(),
            key_prefix,
            organization_id,
            server_id,
        })
    }

    async fn delete_admin_api_key(&self, id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM admin_api_keys WHERE id = $1")
            .bind(id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn list_track_domains(&self, server_id: Id) -> Result<Vec<TrackDomain>, StoreError> {
        sqlx::query("SELECT * FROM track_domains WHERE server_id = $1 ORDER BY id")
            .bind(server_id as i64)
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(track_domain_from_row).collect())
            .map_err(Self::sqlx_error)
    }

    async fn track_domain_by_id(
        &self,
        server_id: Id,
        id: Id,
    ) -> Result<Option<TrackDomain>, StoreError> {
        sqlx::query("SELECT * FROM track_domains WHERE server_id = $1 AND id = $2")
            .bind(server_id as i64)
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(track_domain_from_row))
            .map_err(Self::sqlx_error)
    }

    async fn create_track_domain(
        &self,
        server_id: Id,
        name: &str,
    ) -> Result<TrackDomain, StoreError> {
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO track_domains (uuid, server_id, name)
             VALUES ($1, $2, $3) RETURNING *",
        )
        .bind(&uuid)
        .bind(server_id as i64)
        .bind(name)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(track_domain_from_row(&row))
    }

    async fn set_track_domain_verified(&self, id: Id, verified: bool) -> Result<(), StoreError> {
        sqlx::query("UPDATE track_domains SET verified = $2 WHERE id = $1")
            .bind(id as i64)
            .bind(verified)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(Self::sqlx_error)
    }

    async fn delete_track_domain(&self, id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM track_domains WHERE id = $1")
            .bind(id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn list_domains(&self, server_id: Id) -> Result<Vec<Domain>, StoreError> {
        sqlx::query(
            "SELECT * FROM domains WHERE owner_type = 'Server' AND owner_id = $1 ORDER BY id",
        )
        .bind(server_id as i64)
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.iter().map(domain_from_row).collect())
        .map_err(Self::sqlx_error)
    }

    async fn domain_by_name(
        &self,
        server_id: Id,
        name: &str,
    ) -> Result<Option<Domain>, StoreError> {
        sqlx::query(
            "SELECT * FROM domains WHERE owner_type = 'Server' AND owner_id = $1 AND name = $2",
        )
        .bind(server_id as i64)
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.as_ref().map(domain_from_row))
        .map_err(Self::sqlx_error)
    }

    async fn create_server_domain(
        &self,
        server_id: Id,
        name: &str,
        dkim_private_key: Option<String>,
    ) -> Result<Domain, StoreError> {
        self.create_domain(
            DomainOwner::Server(server_id),
            name,
            false,
            dkim_private_key.as_deref(),
        )
        .await
    }

    async fn set_domain_verified(&self, domain_id: Id, verified: bool) -> Result<(), StoreError> {
        sqlx::query("UPDATE domains SET verified = $2 WHERE id = $1")
            .bind(domain_id as i64)
            .bind(verified)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(Self::sqlx_error)
    }

    async fn set_domain_dmarc_check(
        &self,
        domain_id: Id,
        check_dmarc: bool,
    ) -> Result<(), StoreError> {
        sqlx::query("UPDATE domains SET check_dmarc = $2 WHERE id = $1")
            .bind(domain_id as i64)
            .bind(check_dmarc)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(Self::sqlx_error)
    }

    async fn set_domain_spf_check(&self, domain_id: Id, check_spf: bool) -> Result<(), StoreError> {
        sqlx::query("UPDATE domains SET check_spf = $2 WHERE id = $1")
            .bind(domain_id as i64)
            .bind(check_spf)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(Self::sqlx_error)
    }

    async fn delete_domain(&self, domain_id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM domains WHERE id = $1")
            .bind(domain_id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn list_credentials(&self, server_id: Id) -> Result<Vec<Credential>, StoreError> {
        sqlx::query("SELECT * FROM credentials WHERE server_id = $1 ORDER BY id")
            .bind(server_id as i64)
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(credential_from_row).collect())
            .map_err(Self::sqlx_error)
    }

    async fn credential_by_id(
        &self,
        server_id: Id,
        id: Id,
    ) -> Result<Option<Credential>, StoreError> {
        sqlx::query("SELECT * FROM credentials WHERE server_id = $1 AND id = $2")
            .bind(server_id as i64)
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(credential_from_row))
            .map_err(Self::sqlx_error)
    }

    async fn create_credential_record(&self, new: NewCredential) -> Result<Credential, StoreError> {
        let key = new.key.unwrap_or_else(token::generate_key);
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO credentials (uuid, server_id, type, name, key)
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
        .bind(&uuid)
        .bind(new.server_id as i64)
        .bind(credential_type_to_str(new.credential_type))
        .bind(&new.name)
        .bind(&key)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(Credential {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            server_id: new.server_id,
            credential_type: new.credential_type,
            name: new.name,
            key,
            hold: false,
            last_used_at: None,
        })
    }

    async fn update_credential(&self, credential: Credential) -> Result<Credential, StoreError> {
        sqlx::query("UPDATE credentials SET name = $2, hold = $3 WHERE id = $1")
            .bind(credential.id as i64)
            .bind(&credential.name)
            .bind(credential.hold)
            .execute(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(credential)
    }

    async fn delete_credential(&self, id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM credentials WHERE id = $1")
            .bind(id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn list_routes(&self, server_id: Id) -> Result<Vec<Route>, StoreError> {
        sqlx::query("SELECT * FROM routes WHERE server_id = $1 ORDER BY id")
            .bind(server_id as i64)
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(route_from_row).collect())
            .map_err(Self::sqlx_error)
    }

    async fn route_by_id(&self, server_id: Id, id: Id) -> Result<Option<Route>, StoreError> {
        sqlx::query("SELECT * FROM routes WHERE server_id = $1 AND id = $2")
            .bind(server_id as i64)
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(route_from_row))
            .map_err(Self::sqlx_error)
    }

    async fn create_route_record(&self, new: NewRoute) -> Result<Route, StoreError> {
        self.create_route_with_endpoint(
            new.server_id,
            new.domain_id,
            &new.name,
            new.mode,
            new.endpoint_url,
        )
        .await
    }

    async fn update_route(&self, route: Route) -> Result<Route, StoreError> {
        sqlx::query(
            "UPDATE routes SET name = $2, domain_id = $3, mode = $4, endpoint_url = $5
             WHERE id = $1",
        )
        .bind(route.id as i64)
        .bind(&route.name)
        .bind(route.domain_id.map(|id| id as i64))
        .bind(route_mode_to_str(route.mode))
        .bind(&route.endpoint_url)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(route)
    }

    async fn delete_route(&self, id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM routes WHERE id = $1")
            .bind(id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn list_webhooks(&self, server_id: Id) -> Result<Vec<Webhook>, StoreError> {
        sqlx::query("SELECT * FROM webhooks WHERE server_id = $1 ORDER BY id")
            .bind(server_id as i64)
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(webhook_from_row).collect())
            .map_err(Self::sqlx_error)
    }

    async fn webhook_by_id(&self, server_id: Id, id: Id) -> Result<Option<Webhook>, StoreError> {
        sqlx::query("SELECT * FROM webhooks WHERE server_id = $1 AND id = $2")
            .bind(server_id as i64)
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(webhook_from_row))
            .map_err(Self::sqlx_error)
    }

    async fn create_webhook(&self, new: NewWebhook) -> Result<Webhook, StoreError> {
        let uuid = token::generate_uuid();
        let events = serde_json::to_value(&new.events).unwrap_or_default();
        let headers = serde_json::to_value(&new.headers).unwrap_or_default();
        let row = sqlx::query(
            "INSERT INTO webhooks (uuid, server_id, name, url, all_events, sign, events, headers)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
        )
        .bind(&uuid)
        .bind(new.server_id as i64)
        .bind(&new.name)
        .bind(&new.url)
        .bind(new.all_events)
        .bind(new.sign)
        .bind(&events)
        .bind(&headers)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(Webhook {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            server_id: new.server_id,
            name: new.name,
            url: new.url,
            all_events: new.all_events,
            enabled: true,
            sign: new.sign,
            events: new.events,
            headers: new.headers,
        })
    }

    async fn update_webhook(&self, webhook: Webhook) -> Result<Webhook, StoreError> {
        let events = serde_json::to_value(&webhook.events).unwrap_or_default();
        let headers = serde_json::to_value(&webhook.headers).unwrap_or_default();
        sqlx::query(
            "UPDATE webhooks SET name = $2, url = $3, all_events = $4, enabled = $5, sign = $6,
                 events = $7, headers = $8
             WHERE id = $1",
        )
        .bind(webhook.id as i64)
        .bind(&webhook.name)
        .bind(&webhook.url)
        .bind(webhook.all_events)
        .bind(webhook.enabled)
        .bind(webhook.sign)
        .bind(&events)
        .bind(&headers)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(webhook)
    }

    async fn delete_webhook(&self, id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM webhooks WHERE id = $1")
            .bind(id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn list_sender_addresses(&self, server_id: Id) -> Result<Vec<SenderAddress>, StoreError> {
        sqlx::query("SELECT * FROM sender_addresses WHERE server_id = $1 ORDER BY id")
            .bind(server_id as i64)
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(sender_address_from_row).collect())
            .map_err(Self::sqlx_error)
    }

    async fn sender_address_by_id(
        &self,
        server_id: Id,
        id: Id,
    ) -> Result<Option<SenderAddress>, StoreError> {
        sqlx::query("SELECT * FROM sender_addresses WHERE server_id = $1 AND id = $2")
            .bind(server_id as i64)
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(sender_address_from_row))
            .map_err(Self::sqlx_error)
    }

    async fn create_sender_address(
        &self,
        new: NewSenderAddress,
    ) -> Result<SenderAddress, StoreError> {
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO sender_addresses (uuid, server_id, email_address, verification_token_hash)
             VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(&uuid)
        .bind(new.server_id as i64)
        .bind(&new.email_address)
        .bind(&new.verification_token_hash)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| {
            if let sqlx::Error::Database(db_error) = &error {
                if db_error.code().as_deref() == Some("23505") {
                    return StoreError::Conflict("Email address has already been added".into());
                }
            }
            Self::sqlx_error(error)
        })?;
        Ok(SenderAddress {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            server_id: new.server_id,
            email_address: new.email_address,
            verified: false,
            verification_token_hash: Some(new.verification_token_hash),
        })
    }

    async fn confirm_sender_address(
        &self,
        token_hash: &str,
    ) -> Result<Option<SenderAddress>, StoreError> {
        sqlx::query(
            "UPDATE sender_addresses
             SET verified = TRUE, verification_token_hash = NULL
             WHERE verification_token_hash = $1 AND NOT verified
             RETURNING *",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.as_ref().map(sender_address_from_row))
        .map_err(Self::sqlx_error)
    }

    async fn delete_sender_address(&self, id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM sender_addresses WHERE id = $1")
            .bind(id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn confirmed_sender_address(
        &self,
        server_id: Id,
        email: &str,
    ) -> Result<bool, StoreError> {
        sqlx::query(
            "SELECT 1 AS one FROM sender_addresses
             WHERE server_id = $1 AND verified AND LOWER(email_address) = LOWER($2)
             LIMIT 1",
        )
        .bind(server_id as i64)
        .bind(email)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.is_some())
        .map_err(Self::sqlx_error)
    }

    async fn list_suppressions(&self, server_id: Id) -> Result<Vec<Suppression>, StoreError> {
        // Tenant-scoped table: enter the tenant context; the SELECT itself
        // carries no WHERE server_id — RLS scopes it.
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let rows = sqlx::query("SELECT * FROM suppressions ORDER BY id")
            .fetch_all(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(suppression_from_row).collect())
    }

    async fn create_suppression(&self, new: NewSuppression) -> Result<Suppression, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, new.server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let row = sqlx::query(
            "INSERT INTO suppressions (server_id, type, address, reason, stream_id)
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
        .bind(new.server_id as i64)
        .bind(&new.suppression_type)
        .bind(&new.address)
        .bind(&new.reason)
        .bind(new.stream_id.map(|id| id as i64))
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(Suppression {
            id: row.get::<i64, _>("id") as Id,
            server_id: new.server_id,
            suppression_type: new.suppression_type,
            address: new.address,
            reason: new.reason,
            stream_id: new.stream_id,
        })
    }

    async fn delete_suppression(&self, server_id: Id, address: &str) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let result = sqlx::query("DELETE FROM suppressions WHERE address = $1")
            .bind(address)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(result.rows_affected() > 0)
    }

    async fn list_users(&self) -> Result<Vec<User>, StoreError> {
        sqlx::query("SELECT * FROM users ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(user_from_row).collect())
            .map_err(Self::sqlx_error)
    }

    async fn user_by_id(&self, id: Id) -> Result<Option<User>, StoreError> {
        sqlx::query("SELECT * FROM users WHERE id = $1")
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(user_from_row))
            .map_err(Self::sqlx_error)
    }

    async fn create_user(&self, new: NewUser) -> Result<User, StoreError> {
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO users (uuid, email_address, first_name, last_name, admin)
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
        .bind(&uuid)
        .bind(&new.email_address)
        .bind(&new.first_name)
        .bind(&new.last_name)
        .bind(new.admin)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(User {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            email_address: new.email_address,
            first_name: new.first_name,
            last_name: new.last_name,
            admin: new.admin,
        })
    }

    async fn update_user(&self, user: User) -> Result<User, StoreError> {
        sqlx::query(
            "UPDATE users SET email_address = $2, first_name = $3, last_name = $4, admin = $5
             WHERE id = $1",
        )
        .bind(user.id as i64)
        .bind(&user.email_address)
        .bind(&user.first_name)
        .bind(&user.last_name)
        .bind(user.admin)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(user)
    }

    async fn delete_user(&self, id: Id) -> Result<bool, StoreError> {
        // The audit log keeps the events (the foreign key nulls user_id) but
        // not the address of a deleted person: anonymise in the same
        // transaction as the delete.
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        sqlx::query("UPDATE auth_events SET email_address = NULL WHERE user_id = $1")
            .bind(id as i64)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        let deleted = sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(id as i64)
            .execute(&mut *tx)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(deleted)
    }

    async fn list_ip_pools(&self) -> Result<Vec<IpPool>, StoreError> {
        sqlx::query("SELECT * FROM ip_pools ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(ip_pool_from_row).collect())
            .map_err(Self::sqlx_error)
    }

    async fn ip_pool_by_id(&self, id: Id) -> Result<Option<IpPool>, StoreError> {
        sqlx::query("SELECT * FROM ip_pools WHERE id = $1")
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(ip_pool_from_row))
            .map_err(Self::sqlx_error)
    }

    async fn create_ip_pool_with_family(
        &self,
        name: &str,
        default: bool,
        address_family: Option<String>,
    ) -> Result<IpPool, StoreError> {
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO ip_pools (uuid, name, \"default\", address_family)
             VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(&uuid)
        .bind(name)
        .bind(default)
        .bind(&address_family)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(IpPool {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            name: name.into(),
            default,
            address_family,
        })
    }

    async fn update_ip_pool(&self, pool: IpPool) -> Result<IpPool, StoreError> {
        sqlx::query(
            "UPDATE ip_pools SET name = $2, \"default\" = $3, address_family = $4 WHERE id = $1",
        )
        .bind(pool.id as i64)
        .bind(&pool.name)
        .bind(pool.default)
        .bind(&pool.address_family)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(pool)
    }

    async fn delete_ip_pool(&self, id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM ip_pools WHERE id = $1")
            .bind(id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn list_ip_addresses(&self, ip_pool_id: Id) -> Result<Vec<IpAddress>, StoreError> {
        sqlx::query("SELECT * FROM ip_addresses WHERE ip_pool_id = $1 ORDER BY id")
            .bind(ip_pool_id as i64)
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(ip_address_from_row).collect())
            .map_err(Self::sqlx_error)
    }

    async fn ip_address_by_id(
        &self,
        ip_pool_id: Id,
        id: Id,
    ) -> Result<Option<IpAddress>, StoreError> {
        sqlx::query("SELECT * FROM ip_addresses WHERE ip_pool_id = $1 AND id = $2")
            .bind(ip_pool_id as i64)
            .bind(id as i64)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.as_ref().map(ip_address_from_row))
            .map_err(Self::sqlx_error)
    }

    async fn create_ip_address(&self, new: NewIpAddress) -> Result<IpAddress, StoreError> {
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO ip_addresses (uuid, ip_pool_id, ipv4, ipv6, hostname, priority)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
        )
        .bind(&uuid)
        .bind(new.ip_pool_id as i64)
        .bind(&new.ipv4)
        .bind(&new.ipv6)
        .bind(&new.hostname)
        .bind(new.priority)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(IpAddress {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            ip_pool_id: new.ip_pool_id,
            ipv4: new.ipv4,
            ipv6: new.ipv6,
            hostname: new.hostname,
            priority: new.priority,
        })
    }

    async fn delete_ip_address(&self, id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM ip_addresses WHERE id = $1")
            .bind(id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn record_source_address_checks(
        &self,
        checks: &[camelmailer_core::SourceAddressCheck],
        prune_pool_addresses: bool,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        for check in checks {
            sqlx::query(
                "INSERT INTO source_address_checks
                     (address, family, origin, status, ptr, detail, checked_by, checked_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT (address) DO UPDATE SET
                     family = EXCLUDED.family, origin = EXCLUDED.origin,
                     status = EXCLUDED.status, ptr = EXCLUDED.ptr,
                     detail = EXCLUDED.detail, checked_by = EXCLUDED.checked_by,
                     checked_at = EXCLUDED.checked_at",
            )
            .bind(&check.address)
            .bind(&check.family)
            .bind(&check.origin)
            .bind(&check.status)
            .bind(&check.ptr)
            .bind(&check.detail)
            .bind(&check.checked_by)
            .bind(check.checked_at)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        }
        let pool_addresses: Vec<&str> = checks
            .iter()
            .filter(|check| check.origin == "pool")
            .map(|check| check.address.as_str())
            .collect();
        sqlx::query(
            "DELETE FROM source_address_checks
             WHERE checked_at < now() - interval '7 days'
                OR ($2 AND origin = 'pool' AND NOT (address = ANY($1)))",
        )
        .bind(&pool_addresses)
        .bind(prune_pool_addresses)
        .execute(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)
    }

    async fn list_source_address_checks(
        &self,
    ) -> Result<Vec<camelmailer_core::SourceAddressCheck>, StoreError> {
        let rows = sqlx::query(
            "SELECT * FROM source_address_checks
             ORDER BY CASE status WHEN 'no_ptr' THEN 0 WHEN 'mismatch' THEN 0
                 WHEN 'lookup_failed' THEN 1 WHEN 'not_public' THEN 1 ELSE 2 END, address",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(rows
            .iter()
            .map(|row| camelmailer_core::SourceAddressCheck {
                address: row.get("address"),
                family: row.get("family"),
                origin: row.get("origin"),
                status: row.get("status"),
                ptr: row.get("ptr"),
                detail: row.get("detail"),
                checked_by: row.get("checked_by"),
                checked_at: row.get("checked_at"),
            })
            .collect())
    }

    async fn register_node(
        &self,
        node: &camelmailer_core::NodeRegistration,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO cluster_nodes (instance_id, role, node_name, version, details)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (instance_id, role) DO UPDATE SET
                 node_name = EXCLUDED.node_name, version = EXCLUDED.version,
                 details = EXCLUDED.details, last_seen_at = now(), stopped_at = NULL",
        )
        .bind(&node.instance_id)
        .bind(&node.role)
        .bind(&node.node_name)
        .bind(&node.version)
        .bind(&node.details)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(())
    }

    async fn mark_node_stopped(&self, instance_id: &str, role: &str) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE cluster_nodes SET stopped_at = now() WHERE instance_id = $1 AND role = $2",
        )
        .bind(instance_id)
        .bind(role)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(())
    }

    async fn list_cluster_nodes(&self) -> Result<Vec<camelmailer_core::ClusterNode>, StoreError> {
        let rows = sqlx::query("SELECT * FROM cluster_nodes ORDER BY node_name, role, started_at")
            .fetch_all(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(rows
            .iter()
            .map(|row| camelmailer_core::ClusterNode {
                instance_id: row.get("instance_id"),
                role: row.get("role"),
                node_name: row.get("node_name"),
                version: row.get("version"),
                details: row.get("details"),
                started_at: row.get("started_at"),
                last_seen_at: row.get("last_seen_at"),
                stopped_at: row.get("stopped_at"),
            })
            .collect())
    }

    async fn prune_cluster_nodes(
        &self,
        unseen_days: u32,
        stopped_hours: u32,
    ) -> Result<u64, StoreError> {
        let done = sqlx::query(
            "DELETE FROM cluster_nodes
             WHERE last_seen_at < now() - make_interval(days => $1)
                OR stopped_at < now() - make_interval(hours => $2)",
        )
        .bind(unseen_days as i32)
        .bind(stopped_hours as i32)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(done.rows_affected())
    }

    async fn stored_signing_key(&self) -> Result<Option<String>, StoreError> {
        sqlx::query_scalar("SELECT private_key_pem FROM installation_signing_key WHERE singleton")
            .fetch_optional(&self.pool)
            .await
            .map_err(Self::sqlx_error)
    }

    async fn store_signing_key_once(&self, pem: &str) -> Result<String, StoreError> {
        // The table holds at most one row (primary key on a column that can
        // only be true), so of two concurrent inserts one does nothing and
        // both read back the same key.
        sqlx::query(
            "INSERT INTO installation_signing_key (singleton, private_key_pem)
             VALUES (true, $1) ON CONFLICT (singleton) DO NOTHING",
        )
        .bind(pem)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        self.stored_signing_key()
            .await?
            .ok_or_else(|| StoreError::Other("the stored signing key vanished".into()))
    }

    async fn cluster_leases(&self) -> Result<Vec<camelmailer_core::NodeLeases>, StoreError> {
        // queued_messages has no row-level security (only messages does), so
        // the counts cover every server.
        let rows = sqlx::query(
            "SELECT locked_by,
                    count(*) FILTER (WHERE queue = 'messages') AS queued_messages,
                    count(*) FILTER (WHERE queue = 'webhooks') AS webhook_requests,
                    count(*) FILTER (WHERE queue = 'lifecycle') AS lifecycle_events,
                    min(locked_at) AS oldest_lock_at
             FROM (
                 SELECT 'messages' AS queue, locked_by, locked_at FROM queued_messages
                     WHERE locked_by IS NOT NULL
                 UNION ALL
                 SELECT 'webhooks', locked_by, locked_at FROM webhook_requests
                     WHERE locked_by IS NOT NULL
                 UNION ALL
                 SELECT 'lifecycle', locked_by, locked_at FROM lifecycle_events
                     WHERE locked_by IS NOT NULL
             ) locks
             GROUP BY locked_by
             ORDER BY locked_by",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(rows
            .iter()
            .map(|row| camelmailer_core::NodeLeases {
                locked_by: row.get("locked_by"),
                queued_messages: row.get("queued_messages"),
                webhook_requests: row.get("webhook_requests"),
                lifecycle_events: row.get("lifecycle_events"),
                oldest_lock_at: row.get("oldest_lock_at"),
            })
            .collect())
    }

    async fn set_server_ip_pool(
        &self,
        server_id: Id,
        ip_pool_id: Option<Id>,
    ) -> Result<(), StoreError> {
        sqlx::query("UPDATE servers SET ip_pool_id = $2 WHERE id = $1")
            .bind(server_id as i64)
            .bind(ip_pool_id.map(|id| id as i64))
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(Self::sqlx_error)
    }
}

// ----------------------------------------------------- Store (SMTP, sync)

#[async_trait]
impl camelmailer_core::ServerStore for PgStore {
    async fn send_usage(&self, server_id: Id) -> Result<i64, StoreError> {
        PgMessageSink::new(self.clone())
            .send_usage(server_id)
            .await
            .map_err(Self::sqlx_error)
    }

    async fn store_outgoing(
        &self,
        message: QueuedMessage,
    ) -> Result<camelmailer_core::SentMessage, StoreError> {
        let rcpt_to = message.rcpt_to.clone();
        let sink = PgMessageSink::new(self.clone());
        let (id, token) = sink
            .insert_message_returning(&message)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        Ok(camelmailer_core::SentMessage { id, token, rcpt_to })
    }

    async fn idempotency_lookup(
        &self,
        server_id: Id,
        request: &IdempotencyRequest,
    ) -> Result<IdempotencyLookup, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let row = sqlx::query(
            "SELECT request_hash, operation, response
             FROM idempotency_requests
             WHERE server_id = $1 AND key_hash = $2 AND expires_at > now()",
        )
        .bind(server_id as i64)
        .bind(&request.key_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;

        let Some(row) = row else {
            return Ok(IdempotencyLookup::New);
        };
        if row.get::<String, _>("request_hash") != request.request_hash
            || row.get::<String, _>("operation") != request.operation
        {
            return Ok(IdempotencyLookup::Conflict);
        }
        let response = serde_json::from_value(row.get::<serde_json::Value, _>("response"))
            .map_err(|error| StoreError::Other(format!("invalid cached send response: {error}")))?;
        Ok(IdempotencyLookup::Replay(response))
    }

    async fn store_send_operation(
        &self,
        server_id: Id,
        plan: Vec<SendPlanItem>,
        idempotency: Option<IdempotencyRequest>,
    ) -> Result<StoreSendOutcome, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;

        if let Some(request) = &idempotency {
            sqlx::query(
                "DELETE FROM idempotency_requests
                 WHERE server_id = $1 AND key_hash = $2 AND expires_at <= now()",
            )
            .bind(server_id as i64)
            .bind(&request.key_hash)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;

            if let Some(row) = sqlx::query(
                "SELECT request_hash, operation, response
                 FROM idempotency_requests
                 WHERE server_id = $1 AND key_hash = $2",
            )
            .bind(server_id as i64)
            .bind(&request.key_hash)
            .fetch_optional(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?
            {
                tx.rollback().await.map_err(Self::sqlx_error)?;
                if row.get::<String, _>("request_hash") != request.request_hash
                    || row.get::<String, _>("operation") != request.operation
                {
                    return Ok(StoreSendOutcome::Conflict);
                }
                let response = serde_json::from_value(row.get::<serde_json::Value, _>("response"))
                    .map_err(|error| {
                        StoreError::Other(format!("invalid cached send response: {error}"))
                    })?;
                return Ok(StoreSendOutcome::Replayed(response));
            }
        }

        let mut items = Vec::with_capacity(plan.len());
        for item in plan {
            match item {
                SendPlanItem::Messages(messages) => {
                    let mut recipients = Vec::with_capacity(messages.len());
                    for planned in messages {
                        let message = planned.message;
                        if message.server_id != server_id {
                            return Err(StoreError::Other(
                                "send operation crossed server boundary".into(),
                            ));
                        }
                        if let Some(token) = planned.unsubscribe_token {
                            sqlx::query(
                                "INSERT INTO unsubscribe_tokens
                                     (server_id, stream_id, address, token)
                                 VALUES ($1, $2, $3, $4)",
                            )
                            .bind(server_id as i64)
                            .bind(token.stream_id.map(|id| id as i64))
                            .bind(&token.address)
                            .bind(&token.token)
                            .execute(&mut *tx)
                            .await
                            .map_err(Self::sqlx_error)?;
                        }
                        recipients.push(
                            insert_message_in_tx(&mut tx, &message)
                                .await
                                .map_err(Self::sqlx_error)?,
                        );
                    }
                    items.push(SendOperationItem::Success(StoredSendResult {
                        message_id: recipients.first().map(|message| message.id),
                        recipients,
                    }));
                }
                SendPlanItem::Error { code, message } => {
                    items.push(SendOperationItem::Error { code, message });
                }
            }
        }
        let response = SendOperationResult { items };

        if let Some(request) = &idempotency {
            let response_json = serde_json::to_value(&response).map_err(|error| {
                StoreError::Other(format!("could not cache send response: {error}"))
            })?;
            let inserted = sqlx::query(
                "INSERT INTO idempotency_requests
                     (server_id, key_hash, request_hash, operation, response, expires_at)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (server_id, key_hash) DO NOTHING",
            )
            .bind(server_id as i64)
            .bind(&request.key_hash)
            .bind(&request.request_hash)
            .bind(&request.operation)
            .bind(response_json)
            .bind(request.expires_at)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;

            if inserted.rows_affected() == 0 {
                tx.rollback().await.map_err(Self::sqlx_error)?;
                return match camelmailer_core::ServerStore::idempotency_lookup(
                    self, server_id, request,
                )
                .await?
                {
                    IdempotencyLookup::Replay(response) => Ok(StoreSendOutcome::Replayed(response)),
                    IdempotencyLookup::Conflict => Ok(StoreSendOutcome::Conflict),
                    IdempotencyLookup::New => Err(StoreError::Other(
                        "concurrent idempotency result disappeared".into(),
                    )),
                };
            }
        }

        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(StoreSendOutcome::Stored(response))
    }

    async fn import_message(
        &self,
        message: camelmailer_core::ImportMessage,
    ) -> Result<i64, StoreError> {
        PgMessageSink::new(self.clone())
            .import_message(&message)
            .await
    }

    async fn messages(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, StoreError> {
        PgMessageSink::new(self.clone())
            .message_records(server_id, filter)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError> {
        PgMessageSink::new(self.clone())
            .message_record(server_id, message_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn deliveries(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<DeliveryRecord>, StoreError> {
        // A message id from another tenant returns no rows under RLS, so
        // there is no cross-tenant leak even without an existence check.
        PgMessageSink::new(self.clone())
            .delivery_records(server_id, message_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn opens(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<ActivityEvent>, StoreError> {
        PgMessageSink::new(self.clone())
            .opens_for_message(server_id, message_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn clicks(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<ActivityEvent>, StoreError> {
        PgMessageSink::new(self.clone())
            .clicks_for_message(server_id, message_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn message_stats(
        &self,
        server_id: Id,
        filter: &camelmailer_core::StatsFilter,
    ) -> Result<camelmailer_core::MessageStats, StoreError> {
        PgMessageSink::new(self.clone())
            .message_stats(server_id, filter)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn message_volume(
        &self,
        server_id: Id,
        windows: camelmailer_core::VolumeWindows,
    ) -> Result<camelmailer_core::MessageVolume, StoreError> {
        PgMessageSink::new(self.clone())
            .message_volume(server_id, windows)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn delivery_stats(
        &self,
        server_id: Id,
    ) -> Result<camelmailer_core::DeliveryStats, StoreError> {
        PgMessageSink::new(self.clone())
            .delivery_stats(server_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn bounces(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, StoreError> {
        PgMessageSink::new(self.clone())
            .bounce_records(server_id, filter)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn bounce(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError> {
        Ok(PgMessageSink::new(self.clone())
            .message_record(server_id, message_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?
            .filter(|m| m.bounce || m.status == "Bounced"))
    }

    async fn recipients(
        &self,
        server_id: Id,
        filter: &camelmailer_core::RecipientFilter,
    ) -> Result<camelmailer_core::RecipientPage, StoreError> {
        PgMessageSink::new(self.clone())
            .recipients(server_id, filter)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn list_streams(
        &self,
        server_id: Id,
    ) -> Result<Vec<camelmailer_core::MessageStream>, StoreError> {
        let rows = sqlx::query("SELECT * FROM message_streams WHERE server_id = $1 ORDER BY id")
            .bind(server_id as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(message_stream_from_row).collect())
    }

    async fn stream_by_permalink(
        &self,
        server_id: Id,
        permalink: &str,
    ) -> Result<Option<camelmailer_core::MessageStream>, StoreError> {
        let row =
            sqlx::query("SELECT * FROM message_streams WHERE server_id = $1 AND permalink = $2")
                .bind(server_id as i64)
                .bind(permalink)
                .fetch_optional(&self.pool)
                .await
                .map_err(Self::sqlx_error)?;
        Ok(row.as_ref().map(message_stream_from_row))
    }

    async fn create_stream(
        &self,
        new: camelmailer_core::NewStream,
    ) -> Result<camelmailer_core::MessageStream, StoreError> {
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO message_streams (uuid, server_id, name, permalink, stream_type, ip_pool_id)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
        )
        .bind(&uuid)
        .bind(new.server_id as i64)
        .bind(&new.name)
        .bind(&new.permalink)
        .bind(&new.stream_type)
        .bind(new.ip_pool_id.map(|id| id as i64))
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(camelmailer_core::MessageStream {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            server_id: new.server_id,
            name: new.name,
            permalink: new.permalink,
            stream_type: new.stream_type,
            archived: false,
            ip_pool_id: new.ip_pool_id,
        })
    }

    async fn update_stream(
        &self,
        stream: camelmailer_core::MessageStream,
    ) -> Result<camelmailer_core::MessageStream, StoreError> {
        sqlx::query(
            "UPDATE message_streams
             SET name = $2, stream_type = $3, archived = $4, ip_pool_id = $5 WHERE id = $1",
        )
        .bind(stream.id as i64)
        .bind(&stream.name)
        .bind(&stream.stream_type)
        .bind(stream.archived)
        .bind(stream.ip_pool_id.map(|id| id as i64))
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(stream)
    }

    async fn pool_source_for(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
        ipv4: Option<&str>,
    ) -> Result<Option<camelmailer_core::PoolSource>, StoreError> {
        // The same pool resolution as source_ip_for: the stream's pool first,
        // then the server's.
        let Some(ipv4) = ipv4 else {
            let row = sqlx::query(
                "SELECT p.address_family FROM ip_pools p
                 WHERE p.id = COALESCE(
                     (SELECT ms.ip_pool_id FROM message_streams ms
                      WHERE ms.id = $2 AND ms.server_id = $1),
                     (SELECT s.ip_pool_id FROM servers s WHERE s.id = $1))",
            )
            .bind(server_id as i64)
            .bind(stream_id.map(|id| id as i64))
            .fetch_optional(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
            return Ok(row.map(|row| camelmailer_core::PoolSource {
                address_family: row.get("address_family"),
                ipv6: None,
            }));
        };
        let row = sqlx::query(
            "SELECT p.address_family, a.ipv6 FROM ip_addresses a
             JOIN ip_pools p ON p.id = a.ip_pool_id
             WHERE a.ip_pool_id = COALESCE(
                 (SELECT ms.ip_pool_id FROM message_streams ms
                  WHERE ms.id = $2 AND ms.server_id = $1),
                 (SELECT s.ip_pool_id FROM servers s WHERE s.id = $1))
               AND a.ipv4 = $3
             ORDER BY a.priority, a.id
             LIMIT 1",
        )
        .bind(server_id as i64)
        .bind(stream_id.map(|id| id as i64))
        .bind(ipv4)
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(row.map(|row| camelmailer_core::PoolSource {
            address_family: row.get("address_family"),
            ipv6: row.get("ipv6"),
        }))
    }

    async fn source_ip_for(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
    ) -> Result<Option<String>, StoreError> {
        // COALESCE resolves the stream's pool first, then the server's — so a
        // NULL stream_id, an unknown stream, or a stream without a pool all
        // fall through to the server pool, matching source_ip_for_server
        // exactly (no regression for transactional streams).
        let row = sqlx::query(
            "SELECT a.ipv4 FROM ip_addresses a
             WHERE a.ip_pool_id = COALESCE(
                 (SELECT ms.ip_pool_id FROM message_streams ms
                  WHERE ms.id = $2 AND ms.server_id = $1),
                 (SELECT s.ip_pool_id FROM servers s WHERE s.id = $1))
             ORDER BY a.priority, a.id
             LIMIT 1",
        )
        .bind(server_id as i64)
        .bind(stream_id.map(|id| id as i64))
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(row.map(|row| row.get::<String, _>("ipv4")))
    }

    async fn source_addresses_for(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
    ) -> Result<Vec<IpAddress>, StoreError> {
        let rows = sqlx::query(
            "SELECT a.* FROM ip_addresses a
             WHERE a.ip_pool_id = COALESCE(
                 (SELECT ms.ip_pool_id FROM message_streams ms
                  WHERE ms.id = $2 AND ms.server_id = $1),
                 (SELECT s.ip_pool_id FROM servers s WHERE s.id = $1))
             ORDER BY a.priority, a.id",
        )
        .bind(server_id as i64)
        .bind(stream_id.map(|id| id as i64))
        .fetch_all(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(ip_address_from_row).collect())
    }

    async fn inbound_messages(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, StoreError> {
        let filter = MessageFilter {
            scope: Some("incoming".into()),
            ..filter.clone()
        };
        PgMessageSink::new(self.clone())
            .message_records(server_id, &filter)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn inbound_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError> {
        Ok(PgMessageSink::new(self.clone())
            .message_record(server_id, message_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?
            .filter(|m| m.scope == "incoming"))
    }

    async fn bypass_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError> {
        PgMessageSink::new(self.clone())
            .requeue_inbound(server_id, message_id, true)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn retry_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError> {
        PgMessageSink::new(self.clone())
            .requeue_inbound(server_id, message_id, false)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn retry_outbound_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<OutboundRetry, StoreError> {
        PgMessageSink::new(self.clone())
            .requeue_outbound(server_id, message_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn release_held_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<OutboundRelease, StoreError> {
        PgMessageSink::new(self.clone())
            .release_held(server_id, message_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn delete_held_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<HeldDeletion, StoreError> {
        PgMessageSink::new(self.clone())
            .delete_held(server_id, message_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn cancel_held_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<HoldCancellation, StoreError> {
        PgMessageSink::new(self.clone())
            .cancel_held(server_id, message_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn outgoing_message_ids(
        &self,
        server_id: Id,
        status: &str,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<i64>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let ids = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM messages
             WHERE scope = 'outgoing' AND status = $1 AND id > $2
             ORDER BY id LIMIT $3",
        )
        .bind(status)
        .bind(after_id)
        .bind(limit.max(0))
        .fetch_all(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(ids)
    }

    async fn list_templates(
        &self,
        server_id: Id,
    ) -> Result<Vec<camelmailer_core::Template>, StoreError> {
        let rows = sqlx::query("SELECT * FROM templates WHERE server_id = $1 ORDER BY id")
            .bind(server_id as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(template_from_row).collect())
    }

    async fn template_by_permalink(
        &self,
        server_id: Id,
        permalink: &str,
    ) -> Result<Option<camelmailer_core::Template>, StoreError> {
        let row = sqlx::query("SELECT * FROM templates WHERE server_id = $1 AND permalink = $2")
            .bind(server_id as i64)
            .bind(permalink)
            .fetch_optional(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(row.as_ref().map(template_from_row))
    }

    async fn create_template(
        &self,
        new: camelmailer_core::NewTemplate,
    ) -> Result<camelmailer_core::Template, StoreError> {
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO templates (uuid, server_id, name, permalink, subject, html_body, text_body, layout_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
        )
        .bind(&uuid)
        .bind(new.server_id as i64)
        .bind(&new.name)
        .bind(&new.permalink)
        .bind(&new.subject)
        .bind(&new.html_body)
        .bind(&new.text_body)
        .bind(new.layout_id.map(|id| id as i64))
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(camelmailer_core::Template {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            server_id: new.server_id,
            name: new.name,
            permalink: new.permalink,
            subject: new.subject,
            html_body: new.html_body,
            text_body: new.text_body,
            archived: false,
            layout_id: new.layout_id,
        })
    }

    async fn update_template(
        &self,
        template: camelmailer_core::Template,
    ) -> Result<camelmailer_core::Template, StoreError> {
        sqlx::query(
            "UPDATE templates
             SET name = $2, subject = $3, html_body = $4, text_body = $5, archived = $6,
                 layout_id = $7
             WHERE id = $1",
        )
        .bind(template.id as i64)
        .bind(&template.name)
        .bind(&template.subject)
        .bind(&template.html_body)
        .bind(&template.text_body)
        .bind(template.archived)
        .bind(template.layout_id.map(|id| id as i64))
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(template)
    }

    async fn list_layouts(
        &self,
        server_id: Id,
    ) -> Result<Vec<camelmailer_core::Layout>, StoreError> {
        let rows = sqlx::query("SELECT * FROM layouts WHERE server_id = $1 ORDER BY id")
            .bind(server_id as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(layout_from_row).collect())
    }

    async fn layout_by_permalink(
        &self,
        server_id: Id,
        permalink: &str,
    ) -> Result<Option<camelmailer_core::Layout>, StoreError> {
        let row = sqlx::query("SELECT * FROM layouts WHERE server_id = $1 AND permalink = $2")
            .bind(server_id as i64)
            .bind(permalink)
            .fetch_optional(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(row.as_ref().map(layout_from_row))
    }

    async fn layout_by_id(
        &self,
        server_id: Id,
        layout_id: Id,
    ) -> Result<Option<camelmailer_core::Layout>, StoreError> {
        let row = sqlx::query("SELECT * FROM layouts WHERE server_id = $1 AND id = $2")
            .bind(server_id as i64)
            .bind(layout_id as i64)
            .fetch_optional(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(row.as_ref().map(layout_from_row))
    }

    async fn create_layout(
        &self,
        new: camelmailer_core::NewLayout,
    ) -> Result<camelmailer_core::Layout, StoreError> {
        let uuid = token::generate_uuid();
        let row = sqlx::query(
            "INSERT INTO layouts (uuid, server_id, name, permalink, html_wrapper, text_wrapper)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
        )
        .bind(&uuid)
        .bind(new.server_id as i64)
        .bind(&new.name)
        .bind(&new.permalink)
        .bind(&new.html_wrapper)
        .bind(&new.text_wrapper)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(camelmailer_core::Layout {
            id: row.get::<i64, _>("id") as Id,
            uuid,
            server_id: new.server_id,
            name: new.name,
            permalink: new.permalink,
            html_wrapper: new.html_wrapper,
            text_wrapper: new.text_wrapper,
        })
    }

    async fn update_layout(
        &self,
        layout: camelmailer_core::Layout,
    ) -> Result<camelmailer_core::Layout, StoreError> {
        sqlx::query(
            "UPDATE layouts SET name = $2, html_wrapper = $3, text_wrapper = $4 WHERE id = $1",
        )
        .bind(layout.id as i64)
        .bind(&layout.name)
        .bind(&layout.html_wrapper)
        .bind(&layout.text_wrapper)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(layout)
    }

    async fn delete_layout(&self, server_id: Id, layout_id: Id) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM layouts WHERE id = $1 AND server_id = $2")
            .bind(layout_id as i64)
            .bind(server_id as i64)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(Self::sqlx_error)
    }

    async fn set_layout_logo(
        &self,
        server_id: Id,
        layout_id: Id,
        data: Vec<u8>,
        content_type: String,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE layouts SET logo = $1, logo_content_type = $2 WHERE id = $3 AND server_id = $4",
        )
        .bind(data)
        .bind(content_type)
        .bind(layout_id as i64)
        .bind(server_id as i64)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(())
    }

    async fn layout_logo(
        &self,
        layout_uuid: &str,
    ) -> Result<Option<(Vec<u8>, String)>, StoreError> {
        let row = sqlx::query("SELECT logo, logo_content_type FROM layouts WHERE uuid = $1")
            .bind(layout_uuid)
            .fetch_optional(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(row.and_then(|r| {
            let data: Option<Vec<u8>> = r.get("logo");
            let content_type: Option<String> = r.get("logo_content_type");
            match (data, content_type) {
                (Some(d), Some(c)) => Some((d, c)),
                _ => None,
            }
        }))
    }

    // DMARC aggregate reports — tenant tables: every query runs inside a
    // transaction that enters the tenant context first; RLS scopes the rows.

    async fn store_dmarc_report(
        &self,
        new: camelmailer_core::NewDmarcReport,
    ) -> Result<camelmailer_core::DmarcReport, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, new.server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let row = sqlx::query(
            "INSERT INTO dmarc_reports
                 (server_id, domain, org_name, org_email, report_id,
                  date_range_begin, date_range_end)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             RETURNING id, received_at",
        )
        .bind(new.server_id as i64)
        .bind(&new.domain)
        .bind(&new.org_name)
        .bind(&new.org_email)
        .bind(&new.report_id)
        .bind(new.date_range_begin)
        .bind(new.date_range_end)
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        let id: i64 = row.get("id");
        let received_at: chrono::DateTime<chrono::Utc> = row.get("received_at");
        for record in &new.records {
            sqlx::query(
                "INSERT INTO dmarc_report_records
                     (server_id, report_id, source_ip, count, disposition,
                      dkim_result, spf_result, dkim_aligned, spf_aligned,
                      header_from, envelope_from)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
            )
            .bind(new.server_id as i64)
            .bind(id)
            .bind(&record.source_ip)
            .bind(record.count)
            .bind(&record.disposition)
            .bind(&record.dkim_result)
            .bind(&record.spf_result)
            .bind(record.dkim_aligned)
            .bind(record.spf_aligned)
            .bind(&record.header_from)
            .bind(&record.envelope_from)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        }
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(camelmailer_core::DmarcReport {
            id,
            server_id: new.server_id,
            domain: new.domain,
            org_name: new.org_name,
            org_email: new.org_email,
            report_id: new.report_id,
            date_range_begin: new.date_range_begin,
            date_range_end: new.date_range_end,
            received_at,
            record_count: new.records.len() as i64,
        })
    }

    async fn dmarc_reports(
        &self,
        server_id: Id,
        filter: &camelmailer_core::DmarcFilter,
    ) -> Result<Vec<camelmailer_core::DmarcReport>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        // No WHERE server_id — RLS scopes the rows to the tenant context.
        let rows = sqlx::query(
            "SELECT r.*, (SELECT COUNT(*) FROM dmarc_report_records d
                          WHERE d.report_id = r.id) AS record_count
             FROM dmarc_reports r
             WHERE ($1::text IS NULL OR lower(r.domain) = lower($1))
               AND ($2::timestamptz IS NULL OR r.date_range_end >= $2)
               AND ($3::timestamptz IS NULL OR r.date_range_begin <= $3)
             ORDER BY r.date_range_begin DESC, r.id DESC",
        )
        .bind(&filter.domain)
        .bind(filter.from)
        .bind(filter.to)
        .fetch_all(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(dmarc_report_from_row).collect())
    }

    async fn dmarc_report(
        &self,
        server_id: Id,
        report_id: i64,
    ) -> Result<
        Option<(
            camelmailer_core::DmarcReport,
            Vec<camelmailer_core::DmarcRecordRow>,
        )>,
        StoreError,
    > {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let row = sqlx::query(
            "SELECT r.*, (SELECT COUNT(*) FROM dmarc_report_records d
                          WHERE d.report_id = r.id) AS record_count
             FROM dmarc_reports r WHERE r.id = $1",
        )
        .bind(report_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        let Some(row) = row else {
            tx.commit().await.map_err(Self::sqlx_error)?;
            return Ok(None);
        };
        let report = dmarc_report_from_row(&row);
        let records =
            sqlx::query("SELECT * FROM dmarc_report_records WHERE report_id = $1 ORDER BY id")
                .bind(report_id)
                .fetch_all(&mut *tx)
                .await
                .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(Some((
            report,
            records.iter().map(dmarc_record_from_row).collect(),
        )))
    }

    async fn dmarc_records(
        &self,
        server_id: Id,
        filter: &camelmailer_core::DmarcFilter,
    ) -> Result<Vec<camelmailer_core::DmarcRecordRow>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let rows = sqlx::query(
            "SELECT d.* FROM dmarc_report_records d
             JOIN dmarc_reports r ON r.id = d.report_id
             WHERE ($1::text IS NULL OR lower(r.domain) = lower($1))
               AND ($2::timestamptz IS NULL OR r.date_range_end >= $2)
               AND ($3::timestamptz IS NULL OR r.date_range_begin <= $3)
             ORDER BY d.id",
        )
        .bind(&filter.domain)
        .bind(filter.from)
        .bind(filter.to)
        .fetch_all(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(dmarc_record_from_row).collect())
    }

    // Message share links — a cross-tenant lookup table (like
    // tracking_tokens): only the token hash is stored, and resolution by
    // hash deliberately runs without a tenant context.

    async fn create_message_share(
        &self,
        new: camelmailer_core::NewMessageShare,
    ) -> Result<camelmailer_core::MessageShare, StoreError> {
        let row = sqlx::query(
            "INSERT INTO message_shares (server_id, message_id, token_hash, expires_at)
             VALUES ($1, $2, $3, $4) RETURNING id, created_at",
        )
        .bind(new.server_id as i64)
        .bind(new.message_id)
        .bind(&new.token_hash)
        .bind(new.expires_at)
        .fetch_one(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(camelmailer_core::MessageShare {
            id: row.get("id"),
            server_id: new.server_id,
            message_id: new.message_id,
            token_hash: new.token_hash,
            expires_at: new.expires_at,
            created_at: row.get("created_at"),
        })
    }

    async fn message_share_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<camelmailer_core::MessageShare>, StoreError> {
        let row = sqlx::query("SELECT * FROM message_shares WHERE token_hash = $1")
            .bind(token_hash)
            .fetch_optional(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(row.map(|row| camelmailer_core::MessageShare {
            id: row.get("id"),
            server_id: row.get::<i64, _>("server_id") as Id,
            message_id: row.get("message_id"),
            token_hash: row.get("token_hash"),
            expires_at: row.get("expires_at"),
            created_at: row.get("created_at"),
        }))
    }

    async fn address_suppressed(
        &self,
        server_id: Id,
        address: &str,
        stream_id: Option<Id>,
    ) -> Result<bool, StoreError> {
        // Tenant-scoped table: enter the RLS context (no WHERE server_id).
        // Suppressed when a server-wide (stream_id IS NULL) or matching
        // stream-scoped row exists for the address.
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let row = sqlx::query(
            "SELECT count(*) AS c FROM suppressions
             WHERE address = $1 AND (stream_id IS NULL OR stream_id = $2)",
        )
        .bind(address)
        .bind(stream_id.map(|id| id as i64))
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(row.get::<i64, _>("c") > 0)
    }

    async fn create_unsubscribe_token(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
        address: &str,
    ) -> Result<String, StoreError> {
        // Cross-tenant lookup table (resolved by token alone); no RLS.
        let token = token::generate_token(32);
        sqlx::query(
            "INSERT INTO unsubscribe_tokens (server_id, stream_id, address, token)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(server_id as i64)
        .bind(stream_id.map(|id| id as i64))
        .bind(address)
        .bind(&token)
        .execute(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(token)
    }

    async fn resolve_unsubscribe_token(
        &self,
        token: &str,
    ) -> Result<Option<(Id, Option<Id>, String)>, StoreError> {
        let row = sqlx::query(
            "SELECT server_id, stream_id, address FROM unsubscribe_tokens WHERE token = $1",
        )
        .bind(token)
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(row.map(|row| {
            (
                row.get::<i64, _>("server_id") as Id,
                row.get::<Option<i64>, _>("stream_id").map(|id| id as Id),
                row.get::<String, _>("address"),
            )
        }))
    }

    async fn record_unsubscribe(&self, token: &str) -> Result<bool, StoreError> {
        let Some((server_id, stream_id, address)) = self.resolve_unsubscribe_token(token).await?
        else {
            return Ok(false);
        };
        // Idempotent stream-scoped suppression: ON CONFLICT DO NOTHING against
        // the (server_id, address, COALESCE(stream_id, 0)) unique index.
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        sqlx::query(
            "INSERT INTO suppressions (server_id, type, address, reason, stream_id)
             VALUES ($1, 'unsubscribe', $2, 'Unsubscribed via List-Unsubscribe', $3)
             ON CONFLICT (server_id, address, COALESCE(stream_id, 0)) DO NOTHING",
        )
        .bind(server_id as i64)
        .bind(&address)
        .bind(stream_id.map(|id| id as i64))
        .execute(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        // Flip the opt-in to `unsubscribed` for the targeted stream (a
        // subscription always belongs to a concrete stream). Same tenant tx.
        if let Some(stream_id) = stream_id {
            sqlx::query(
                "INSERT INTO subscriptions (server_id, stream_id, address, status)
                 VALUES ($1, $2, $3, 'unsubscribed')
                 ON CONFLICT (server_id, stream_id, address)
                 DO UPDATE SET status = 'unsubscribed'",
            )
            .bind(server_id as i64)
            .bind(stream_id as i64)
            .bind(&address)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        }
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(true)
    }

    async fn record_complaint_by_token(&self, token: &str) -> Result<bool, StoreError> {
        let Some((server_id, stream_id, address)) = self.resolve_unsubscribe_token(token).await?
        else {
            return Ok(false);
        };
        // Same tenant transaction writes both sides, mirroring record_unsubscribe
        // but with a `complaint` suppression (the ARF feedback-loop reason).
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        write_feedback_complaint(&mut tx, server_id, stream_id, &address)
            .await
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(true)
    }

    async fn list_subscriptions(
        &self,
        server_id: Id,
        stream_id: Id,
    ) -> Result<Vec<Subscription>, StoreError> {
        // Tenant-scoped table: enter the RLS context; the query filters the
        // stream (server scope comes from RLS).
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let rows = sqlx::query("SELECT * FROM subscriptions WHERE stream_id = $1 ORDER BY id")
            .bind(stream_id as i64)
            .fetch_all(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(subscription_from_row).collect())
    }

    async fn upsert_subscription(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
        status: &str,
    ) -> Result<Subscription, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let row = sqlx::query(
            "INSERT INTO subscriptions (server_id, stream_id, address, status)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (server_id, stream_id, address)
             DO UPDATE SET status = EXCLUDED.status
             RETURNING *",
        )
        .bind(server_id as i64)
        .bind(stream_id as i64)
        .bind(address)
        .bind(status)
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(subscription_from_row(&row))
    }

    async fn remove_subscription(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let result = sqlx::query("DELETE FROM subscriptions WHERE stream_id = $1 AND address = $2")
            .bind(stream_id as i64)
            .bind(address)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(result.rows_affected() > 0)
    }

    async fn is_subscribed(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let row = sqlx::query(
            "SELECT 1 AS one FROM subscriptions
             WHERE stream_id = $1 AND address = $2 AND status = 'subscribed'
             LIMIT 1",
        )
        .bind(stream_id as i64)
        .bind(address)
        .fetch_optional(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(row.is_some())
    }

    async fn record_complaint(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
    ) -> Result<Subscription, StoreError> {
        // Same tenant transaction writes both sides, mirroring
        // record_unsubscribe but with a `complaint` suppression keyed on the
        // address (no token) and a concrete stream.
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        // Idempotent stream-scoped suppression: ON CONFLICT DO NOTHING against
        // the (server_id, address, COALESCE(stream_id, 0)) unique index.
        sqlx::query(
            "INSERT INTO suppressions (server_id, type, address, reason, stream_id)
             VALUES ($1, 'complaint', $2, 'Marked as spam', $3)
             ON CONFLICT (server_id, address, COALESCE(stream_id, 0)) DO NOTHING",
        )
        .bind(server_id as i64)
        .bind(address)
        .bind(stream_id as i64)
        .execute(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        // Flip the opt-in closed for the targeted stream.
        let row = sqlx::query(
            "INSERT INTO subscriptions (server_id, stream_id, address, status)
             VALUES ($1, $2, $3, 'unsubscribed')
             ON CONFLICT (server_id, stream_id, address)
             DO UPDATE SET status = 'unsubscribed'
             RETURNING *",
        )
        .bind(server_id as i64)
        .bind(stream_id as i64)
        .bind(address)
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(subscription_from_row(&row))
    }

    async fn create_campaign(&self, new: NewCampaign) -> Result<Campaign, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, new.server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let row = sqlx::query(
            "INSERT INTO campaigns
                 (server_id, stream_id, name, subject, from_address, html_body,
                  text_body, total, status, scheduled_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             RETURNING *",
        )
        .bind(new.server_id as i64)
        .bind(new.stream_id as i64)
        .bind(&new.name)
        .bind(&new.subject)
        .bind(&new.from_address)
        .bind(&new.html_body)
        .bind(&new.text_body)
        .bind(new.total as i32)
        .bind(&new.status)
        .bind(new.scheduled_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(campaign_from_row(&row))
    }

    async fn get_campaign(&self, server_id: Id, id: Id) -> Result<Option<Campaign>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let row = sqlx::query("SELECT * FROM campaigns WHERE id = $1")
            .bind(id as i64)
            .fetch_optional(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(row.as_ref().map(campaign_from_row))
    }

    async fn list_campaigns(
        &self,
        server_id: Id,
        stream_id: Id,
    ) -> Result<Vec<Campaign>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let rows = sqlx::query("SELECT * FROM campaigns WHERE stream_id = $1 ORDER BY id DESC")
            .bind(stream_id as i64)
            .fetch_all(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(campaign_from_row).collect())
    }

    async fn list_server_campaigns(&self, server_id: Id) -> Result<Vec<Campaign>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        // RLS scopes the read to this server; no explicit server_id filter.
        let rows = sqlx::query("SELECT * FROM campaigns ORDER BY created_at DESC, id DESC")
            .fetch_all(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(campaign_from_row).collect())
    }

    async fn update_campaign(
        &self,
        server_id: Id,
        id: Id,
        update: CampaignUpdate,
    ) -> Result<Option<Campaign>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        // No fields to change: return the current row (an empty SET is invalid
        // SQL). RLS scopes the read to the tenant.
        let has_updates = update.name.is_some()
            || update.subject.is_some()
            || update.from_address.is_some()
            || update.html_body.is_some()
            || update.text_body.is_some()
            || update.scheduled_at.is_some()
            || update.status.is_some()
            || update.total.is_some();
        if !has_updates {
            let row = sqlx::query("SELECT * FROM campaigns WHERE id = $1")
                .bind(id as i64)
                .fetch_optional(&mut *tx)
                .await
                .map_err(Self::sqlx_error)?;
            tx.commit().await.map_err(Self::sqlx_error)?;
            return Ok(row.as_ref().map(campaign_from_row));
        }
        // Build a targeted UPDATE from the provided fields only. RLS scopes the
        // WHERE to the tenant, so a foreign id matches no row (returns None).
        let mut builder = QueryBuilder::new("UPDATE campaigns SET ");
        let mut sep = builder.separated(", ");
        if let Some(name) = &update.name {
            sep.push("name = ").push_bind_unseparated(name);
        }
        if let Some(subject) = &update.subject {
            sep.push("subject = ").push_bind_unseparated(subject);
        }
        if let Some(from_address) = &update.from_address {
            sep.push("from_address = ")
                .push_bind_unseparated(from_address);
        }
        if let Some(html_body) = &update.html_body {
            sep.push("html_body = ").push_bind_unseparated(html_body);
        }
        if let Some(text_body) = &update.text_body {
            sep.push("text_body = ").push_bind_unseparated(text_body);
        }
        if let Some(scheduled_at) = &update.scheduled_at {
            sep.push("scheduled_at = ")
                .push_bind_unseparated(*scheduled_at);
        }
        if let Some(status) = &update.status {
            sep.push("status = ").push_bind_unseparated(status);
        }
        if let Some(total) = &update.total {
            sep.push("total = ").push_bind_unseparated(*total as i32);
        }
        builder.push(" WHERE id = ").push_bind(id as i64);
        builder.push(" RETURNING *");
        let row = builder
            .build()
            .fetch_optional(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(row.as_ref().map(campaign_from_row))
    }

    async fn claim_due_campaigns(
        &self,
        server_id: Id,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Campaign>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        // Flip every due scheduled campaign to `sending` in one statement and
        // return the claimed rows, so a concurrent tick never double-claims.
        let rows = sqlx::query(
            "UPDATE campaigns SET status = 'sending'
             WHERE status = 'scheduled' AND scheduled_at IS NOT NULL
               AND scheduled_at <= $1
             RETURNING *",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(campaign_from_row).collect())
    }

    async fn set_campaign_progress(
        &self,
        server_id: Id,
        id: Id,
        sent: i64,
        status: &str,
        completed: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        sqlx::query("UPDATE campaigns SET sent = $1, status = $2, completed_at = $3 WHERE id = $4")
            .bind(sent as i32)
            .bind(status)
            .bind(completed)
            .bind(id as i64)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(())
    }

    async fn set_message_campaign(
        &self,
        server_id: Id,
        message_id: i64,
        campaign_id: Id,
    ) -> Result<(), StoreError> {
        // RLS scopes the UPDATE to the tenant; a foreign message id matches no
        // row and is a silent no-op.
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        let tagged = sqlx::query("UPDATE messages SET campaign_id = $1 WHERE id = $2")
            .bind(campaign_id as i64)
            .bind(message_id)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        // Campaign mail is bulk whatever its stream, so it waits behind the
        // server's transactional mail if it is still queued.
        if tagged.rows_affected() > 0 {
            sqlx::query(
                "UPDATE queued_messages SET bulk = true
                 WHERE message_id = $1 AND server_id = $2",
            )
            .bind(message_id)
            .bind(server_id as i64)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        }
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(())
    }

    async fn campaign_stats(
        &self,
        server_id: Id,
        campaign_id: Id,
    ) -> Result<CampaignStats, StoreError> {
        let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
        set_tenant_context(&mut tx, server_id)
            .await
            .map_err(Self::sqlx_error)?;
        // total/sent come from the campaign row; the rest aggregate over the
        // attributed messages plus their loads/link_clicks. When the campaign
        // is not the tenant's, RLS returns no row and we report zeros.
        let campaign = sqlx::query("SELECT * FROM campaigns WHERE id = $1")
            .bind(campaign_id as i64)
            .fetch_optional(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;
        let Some(campaign) = campaign.as_ref().map(campaign_from_row) else {
            tx.commit().await.map_err(Self::sqlx_error)?;
            return Ok(CampaignStats::default());
        };
        let counts = sqlx::query(
            "SELECT
                 count(*) FILTER (WHERE status = 'Sent' AND NOT held) AS delivered,
                 count(*) FILTER (WHERE status IN ('Bounced', 'HardFail') OR bounce) AS failed
             FROM messages WHERE campaign_id = $1",
        )
        .bind(campaign_id as i64)
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        let opened = sqlx::query(
            "SELECT count(DISTINCT l.message_id) AS opened
             FROM loads l JOIN messages m ON m.id = l.message_id
             WHERE m.campaign_id = $1",
        )
        .bind(campaign_id as i64)
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        let clicked = sqlx::query(
            "SELECT count(DISTINCT li.message_id) AS clicked
             FROM link_clicks lc
             JOIN links li ON li.id = lc.link_id
             JOIN messages m ON m.id = li.message_id
             WHERE m.campaign_id = $1",
        )
        .bind(campaign_id as i64)
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        let unsubscribed = sqlx::query(
            "SELECT count(*) AS unsubscribed FROM suppressions
             WHERE stream_id = $1 AND type IN ('unsubscribe', 'complaint')
               AND created_at >= $2",
        )
        .bind(campaign.stream_id as i64)
        .bind(campaign.created_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::sqlx_error)?;
        tx.commit().await.map_err(Self::sqlx_error)?;
        Ok(CampaignStats {
            total: campaign.total,
            sent: campaign.sent,
            delivered: counts.get("delivered"),
            failed: counts.get("failed"),
            opened: opened.get("opened"),
            clicked: clicked.get("clicked"),
            unsubscribed: unsubscribed.get("unsubscribed"),
        })
    }

    async fn list_all_servers(&self) -> Result<Vec<Server>, StoreError> {
        // `servers` is plain config (not RLS): a cross-tenant read with no
        // tenant context, for the scheduler to fan out over.
        let rows = sqlx::query("SELECT * FROM servers ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(server_from_row).collect())
    }

    async fn tags(
        &self,
        server_id: Id,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<camelmailer_core::TagCount>, StoreError> {
        PgMessageSink::new(self.clone())
            .tag_counts(server_id, since)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))
    }

    // The api_requests table is deliberately not RLS-protected (the
    // worker's retention job deletes across tenants) — every query here
    // therefore carries an explicit server_id filter.
    async fn record_api_request(
        &self,
        new: camelmailer_core::NewApiRequest,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO api_requests
                 (server_id, method, path, status_code, duration_ms, user_agent)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(new.server_id as i64)
        .bind(&new.method)
        .bind(&new.path)
        .bind(new.status_code)
        .bind(new.duration_ms)
        .bind(&new.user_agent)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(Self::sqlx_error)
    }

    async fn api_requests(
        &self,
        server_id: Id,
        filter: &camelmailer_core::ApiRequestFilter,
    ) -> Result<Vec<camelmailer_core::ApiRequestRecord>, StoreError> {
        let rows = sqlx::query(
            "SELECT * FROM api_requests
             WHERE server_id = $1
               AND ($2::int IS NULL OR status_code / 100 = $2)
               AND ($3::text IS NULL OR upper(method) = upper($3))
               AND ($4::timestamptz IS NULL OR created_at >= $4)
               AND ($5::timestamptz IS NULL OR created_at <= $5)
             ORDER BY id DESC",
        )
        .bind(server_id as i64)
        .bind(filter.status_class)
        .bind(&filter.method)
        .bind(filter.from)
        .bind(filter.to)
        .fetch_all(&self.pool)
        .await
        .map_err(Self::sqlx_error)?;
        Ok(rows.iter().map(api_request_from_row).collect())
    }

    async fn prune_api_requests(
        &self,
        older_than: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError> {
        sqlx::query("DELETE FROM api_requests WHERE created_at < $1")
            .bind(older_than)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected())
            .map_err(Self::sqlx_error)
    }

    async fn prune_idempotency_requests(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError> {
        let server_ids: Vec<i64> = sqlx::query("SELECT id FROM servers ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(Self::sqlx_error)?
            .iter()
            .map(|row| row.get("id"))
            .collect();
        let mut removed = 0;
        for server_id in server_ids {
            let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
            set_tenant_context(&mut tx, server_id as Id)
                .await
                .map_err(Self::sqlx_error)?;
            removed += sqlx::query(
                "DELETE FROM idempotency_requests
                 WHERE server_id = $1 AND expires_at <= $2",
            )
            .bind(server_id)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?
            .rows_affected();
            tx.commit().await.map_err(Self::sqlx_error)?;
        }
        Ok(removed)
    }

    async fn prune_messages(
        &self,
        older_than: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError> {
        // `messages` is RLS-protected, so a cross-tenant DELETE cannot run in
        // one statement (a query with no tenant context sees no rows). Fan out
        // over every server — the plain `servers` table is a cross-tenant read,
        // like the in-process scheduler does — and prune each inside its own
        // tenant context, deleting dependent rows in FK-safe order.
        let server_ids: Vec<i64> = sqlx::query("SELECT id FROM servers ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(Self::sqlx_error)?
            .iter()
            .map(|row| row.get::<i64, _>("id"))
            .collect();

        let mut removed_total: u64 = 0;
        for server_id in server_ids {
            let mut tx = self.pool.begin().await.map_err(Self::sqlx_error)?;
            set_tenant_context(&mut tx, server_id as Id)
                .await
                .map_err(Self::sqlx_error)?;

            // The RLS policy scopes this to the current server.
            let expired: Vec<i64> = sqlx::query("SELECT id FROM messages WHERE created_at < $1")
                .bind(older_than)
                .fetch_all(&mut *tx)
                .await
                .map_err(Self::sqlx_error)?
                .iter()
                .map(|row| row.get::<i64, _>("id"))
                .collect();
            if expired.is_empty() {
                tx.commit().await.map_err(Self::sqlx_error)?;
                continue;
            }

            // Correlation follows the repository's no-FK message-reference
            // convention. Clear links to originals before deleting them.
            sqlx::query(
                "UPDATE messages SET bounce_for_id = NULL
                 WHERE bounce_for_id = ANY($1)",
            )
            .bind(&expired)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;

            // Children first. link_clicks references links (ON DELETE CASCADE),
            // but delete it explicitly for clarity; the rest carry no FK to
            // messages, so order is enforced here.
            sqlx::query(
                "DELETE FROM link_clicks
                 WHERE link_id IN (SELECT id FROM links WHERE message_id = ANY($1))",
            )
            .bind(&expired)
            .execute(&mut *tx)
            .await
            .map_err(Self::sqlx_error)?;

            for table in ["links", "loads", "deliveries"] {
                sqlx::query(&format!("DELETE FROM {table} WHERE message_id = ANY($1)"))
                    .bind(&expired)
                    .execute(&mut *tx)
                    .await
                    .map_err(Self::sqlx_error)?;
            }

            // tracking_tokens and queued_messages are cross-tenant (not RLS),
            // so scope them explicitly by server_id.
            for table in ["tracking_tokens", "queued_messages"] {
                sqlx::query(&format!(
                    "DELETE FROM {table} WHERE server_id = $1 AND message_id = ANY($2)"
                ))
                .bind(server_id)
                .bind(&expired)
                .execute(&mut *tx)
                .await
                .map_err(Self::sqlx_error)?;
            }

            let removed = sqlx::query("DELETE FROM messages WHERE id = ANY($1)")
                .bind(&expired)
                .execute(&mut *tx)
                .await
                .map_err(Self::sqlx_error)?
                .rows_affected();
            tx.commit().await.map_err(Self::sqlx_error)?;
            removed_total += removed;
        }
        Ok(removed_total)
    }
}

fn api_request_from_row(row: &PgRow) -> camelmailer_core::ApiRequestRecord {
    camelmailer_core::ApiRequestRecord {
        id: row.get("id"),
        server_id: row.get::<i64, _>("server_id") as Id,
        method: row.get("method"),
        path: row.get("path"),
        status_code: row.get("status_code"),
        duration_ms: row.get("duration_ms"),
        user_agent: row.get("user_agent"),
        created_at: row.get("created_at"),
    }
}

fn dmarc_report_from_row(row: &PgRow) -> camelmailer_core::DmarcReport {
    camelmailer_core::DmarcReport {
        id: row.get("id"),
        server_id: row.get::<i64, _>("server_id") as Id,
        domain: row.get("domain"),
        org_name: row.get("org_name"),
        org_email: row.get("org_email"),
        report_id: row.get("report_id"),
        date_range_begin: row.get("date_range_begin"),
        date_range_end: row.get("date_range_end"),
        received_at: row.get("received_at"),
        record_count: row.get("record_count"),
    }
}

fn dmarc_record_from_row(row: &PgRow) -> camelmailer_core::DmarcRecordRow {
    camelmailer_core::DmarcRecordRow {
        id: row.get("id"),
        report_id: row.get("report_id"),
        source_ip: row.get("source_ip"),
        count: row.get("count"),
        disposition: row.get("disposition"),
        dkim_result: row.get("dkim_result"),
        spf_result: row.get("spf_result"),
        dkim_aligned: row.get("dkim_aligned"),
        spf_aligned: row.get("spf_aligned"),
        header_from: row.get("header_from"),
        envelope_from: row.get("envelope_from"),
    }
}

impl Store for PgStore {
    fn organization(&self, id: Id) -> Option<Organization> {
        self.wait(self.organization_async(id)).ok().flatten()
    }

    fn server(&self, id: Id) -> Option<Server> {
        self.wait(self.server_async(id)).ok().flatten()
    }

    fn find_smtp_credential_by_key(&self, key: &str) -> Option<Credential> {
        self.wait(async {
            sqlx::query("SELECT * FROM credentials WHERE type = 'SMTP' AND key = $1 LIMIT 1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await
        })
        .ok()
        .flatten()
        .as_ref()
        .map(credential_from_row)
    }

    fn find_server_by_token(&self, server_token: &str) -> Option<Server> {
        self.wait(async {
            sqlx::query("SELECT * FROM servers WHERE token = $1")
                .bind(server_token)
                .fetch_optional(&self.pool)
                .await
        })
        .ok()
        .flatten()
        .as_ref()
        .map(server_from_row)
    }

    fn find_route_by_token(&self, route_token: &str) -> Option<ResolvedRoute> {
        self.wait(async {
            sqlx::query(&format!("{ROUTE_WITH_SERVER} WHERE r.token = $1"))
                .bind(route_token)
                .fetch_optional(&self.pool)
                .await
        })
        .ok()
        .flatten()
        .as_ref()
        .map(resolved_route_from_row)
    }

    fn find_route_by_name_and_domain(&self, name: &str, domain: &str) -> Option<ResolvedRoute> {
        self.wait(async {
            sqlx::query(&format!(
                "{ROUTE_WITH_SERVER} WHERE r.name = $1 AND d.name = $2"
            ))
            .bind(name)
            .bind(domain)
            .fetch_optional(&self.pool)
            .await
        })
        .ok()
        .flatten()
        .as_ref()
        .map(resolved_route_from_row)
    }

    fn find_ip_credential(&self, ip: IpAddr) -> Option<Credential> {
        let credentials = self
            .wait(async {
                sqlx::query("SELECT * FROM credentials WHERE type = 'SMTP-IP'")
                    .fetch_all(&self.pool)
                    .await
            })
            .ok()?
            .iter()
            .map(credential_from_row)
            .collect();
        store::match_ip_credential(credentials, ip)
    }

    fn smtp_credentials_for_server(&self, server_id: Id) -> Vec<Credential> {
        self.wait(async {
            sqlx::query(
                "SELECT * FROM credentials WHERE server_id = $1 AND type = 'SMTP' ORDER BY id",
            )
            .bind(server_id as i64)
            .fetch_all(&self.pool)
            .await
        })
        .map(|rows| rows.iter().map(credential_from_row).collect())
        .unwrap_or_default()
    }

    fn find_server_by_permalinks(
        &self,
        org_permalink: &str,
        server_permalink: &str,
    ) -> Option<Server> {
        self.wait(async {
            sqlx::query(
                "SELECT s.* FROM servers s
                 JOIN organizations o ON o.id = s.organization_id
                 WHERE o.permalink = $1 AND s.permalink = $2",
            )
            .bind(org_permalink)
            .bind(server_permalink)
            .fetch_optional(&self.pool)
            .await
        })
        .ok()
        .flatten()
        .as_ref()
        .map(server_from_row)
    }

    fn find_authenticated_domain(&self, server_id: Id, header_values: &[&str]) -> Option<Id> {
        let server = self.server(server_id)?;

        let domain_for_address = |address: &str| -> Option<Id> {
            let address = store::strip_name_from_address(address);
            let (uname, domain_name) = address.split_once('@')?;
            if uname.is_empty() {
                return None;
            }
            self.wait(async {
                sqlx::query(
                    "SELECT id FROM domains
                     WHERE verified AND name = $1
                       AND ((owner_type = 'Server' AND owner_id = $2)
                         OR (owner_type = 'Organization' AND owner_id = $3))
                     ORDER BY owner_type DESC LIMIT 1",
                )
                .bind(domain_name)
                .bind(server.id as i64)
                .bind(server.organization_id as i64)
                .fetch_optional(&self.pool)
                .await
            })
            .ok()
            .flatten()
            .map(|row| row.get::<i64, _>("id") as Id)
        };

        let domains: Vec<Option<Id>> = header_values
            .iter()
            .map(|value| domain_for_address(value))
            .collect();
        if !domains.is_empty() && domains.iter().all(Option::is_some) {
            return domains[0];
        }
        None
    }

    fn send_policy_for_organization(
        &self,
        organization_id: Id,
    ) -> camelmailer_core::OrganizationPolicy {
        // A failed read falls back to the default policy; the usage read
        // below fails closed, and the rest of the session would fail on the
        // next query anyway.
        self.wait(self.organization_policy_async(organization_id))
            .unwrap_or_else(|error| {
                tracing::error!(%error, organization_id, "could not read the organization policy");
                camelmailer_core::OrganizationPolicy::default()
            })
    }

    fn organization_month_usage(&self, organization_id: Id) -> i64 {
        // Fail closed like `send_usage`: an unreadable counter reads as
        // fully consumed.
        self.wait(self.organization_send_usage_async(
            organization_id,
            camelmailer_core::UsageMonth::current(),
        ))
        .unwrap_or_else(|error| {
            tracing::error!(%error, organization_id, "could not read organization usage");
            i64::MAX
        })
    }

    fn send_usage(&self, server_id: Id) -> i64 {
        // A failed read must not open the gate: report the limit as fully
        // consumed so an unreachable database refuses submissions rather
        // than waving them through unmetered. The error is logged, and the
        // rest of the session would fail on the next query anyway.
        self.wait(PgMessageSink::new(self.clone()).send_usage(server_id))
            .unwrap_or_else(|error| {
                tracing::error!(%error, server_id, "could not read send usage");
                i64::MAX
            })
    }

    fn return_path_route_for_server(&self, server_id: Id) -> Option<ResolvedRoute> {
        self.wait(async {
            sqlx::query(&format!(
                "{ROUTE_WITH_SERVER} WHERE r.server_id = $1 AND r.name = '__returnpath__'"
            ))
            .bind(server_id as i64)
            .fetch_optional(&self.pool)
            .await
        })
        .ok()
        .flatten()
        .as_ref()
        .map(resolved_route_from_row)
    }

    fn record_credential_use(&self, credential_id: Id) {
        let result = self.wait(async {
            sqlx::query("UPDATE credentials SET last_used_at = now() WHERE id = $1")
                .bind(credential_id as i64)
                .execute(&self.pool)
                .await
        });
        if let Err(error) = result {
            tracing::warn!(%error, credential_id, "failed to record credential use");
        }
    }

    fn find_confirmed_sender_address(&self, server_id: Id, header_values: &[&str]) -> bool {
        if header_values.is_empty() {
            return false;
        }
        header_values.iter().all(|value| {
            let address = store::strip_name_from_address(value);
            self.wait(AdminStore::confirmed_sender_address(
                self, server_id, address,
            ))
            .unwrap_or(false)
        })
    }
}

// ----------------------------------------------------------- message sink

/// A message stored in the shared, RLS-protected `messages` table.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredMessage {
    pub id: i64,
    pub server_id: Id,
    pub token: String,
    pub scope: String,
    pub rcpt_to: String,
    pub mail_from: String,
    pub bounce: bool,
    pub received_with_ssl: bool,
    pub domain_id: Option<Id>,
    pub credential_id: Option<Id>,
    pub route_id: Option<Id>,
    pub raw_message: Vec<u8>,
    pub status: String,
    pub bounce_for_id: Option<i64>,
    pub bounce_correlated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub bounce_category: Option<String>,
    pub subject: Option<String>,
    pub message_id_header: Option<String>,
    pub spam_status: String,
    pub spam_score: f64,
    pub held: bool,
    pub size: i64,
    pub threat: bool,
    pub threat_details: Option<String>,
    pub inspected: bool,
    pub tag: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub stream_id: Option<Id>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// The original-message fields needed to correlate a DSN and build Postal's
/// `MessageBounced` webhook payload. The raw body is deliberately omitted.
#[derive(Debug, Clone, PartialEq)]
pub struct BounceOriginal {
    pub id: i64,
    pub token: String,
    pub scope: String,
    pub rcpt_to: String,
    pub mail_from: String,
    pub domain_id: Option<Id>,
    pub subject: Option<String>,
    pub message_id_header: Option<String>,
    pub spam_status: String,
    pub tag: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Result of trying to correlate one inbound delivery-status message.
#[derive(Debug, Clone, PartialEq)]
pub enum BounceCorrelationOutcome {
    Correlated(Box<BounceOriginal>),
    AlreadyCorrelated,
    NotMatched,
}

/// What an ARF feedback report says about the complained-about message.
/// Every field is optional evidence; [`PgMessageSink::record_feedback_complaint`]
/// tries them strongest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeedbackComplaint {
    /// The `Feedback-Type` (e.g. `abuse`).
    pub feedback_type: String,
    /// The reporting system's `User-Agent`, if the report names one.
    pub user_agent: Option<String>,
    /// The engine's `/track/u/{token}` one-click unsubscribe token, present
    /// when the original went out on a broadcast stream.
    pub unsubscribe_token: Option<String>,
    /// Engine message tokens (`X-CamelMailer-MsgID` / `X-Postal-MsgID`)
    /// quoted in the embedded original.
    pub message_tokens: Vec<String>,
    /// The embedded original's `Message-ID`, without angle brackets.
    pub message_id: Option<String>,
    /// The complaining recipient (bare address).
    pub recipient: Option<String>,
    /// Also suppress the recipient when the complaint is about a
    /// transactional message (no broadcast unsubscribe token), for that
    /// message's stream (`deliverability_feedback.fbl.suppress_complainants`).
    pub suppress_transactional: bool,
}

/// Result of recording one ARF complaint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackComplaintOutcome {
    /// `MessageComplained` was queued. `message_id` is the matched outgoing
    /// message (if any); `suppressed` is true when a stream-scoped complaint
    /// suppression was written (always for a broadcast unsubscribe token,
    /// for transactional mail only with `suppress_transactional`).
    Recorded {
        message_id: Option<i64>,
        address: String,
        suppressed: bool,
    },
    /// Neither a message nor a recipient could be recovered.
    NotMatched,
}

/// How far back the recipient-only fallback looks for the complained-about
/// message. Feedback loops report within hours to a few days.
const COMPLAINT_RECIPIENT_LOOKBACK_DAYS: i32 = 30;

/// Queue change committed with an outbound delivery result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundQueueAction {
    Complete,
    Retry { attempts: i32 },
}

/// What [`PgMessageSink::record_outbound_delivery`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundRecord {
    /// The result was recorded as this delivery row.
    Recorded(i64),
    /// A terminal DSN had already bounced the message: nothing was recorded
    /// and the stale queue row was removed.
    AlreadyBounced,
    /// The recording worker no longer holds the queue row (its lease ran out
    /// and another worker took it over, or the row is gone). Nothing was
    /// recorded; the row belongs to its new owner.
    NotOwner,
}

impl OutboundRecord {
    /// The delivery row, when the result was recorded.
    pub fn delivery_id(self) -> Option<i64> {
        match self {
            Self::Recorded(id) => Some(id),
            Self::AlreadyBounced | Self::NotOwner => None,
        }
    }
}

fn stored_message_from_row(row: &PgRow) -> StoredMessage {
    StoredMessage {
        id: row.get("id"),
        server_id: row.get::<i64, _>("server_id") as Id,
        token: row.get("token"),
        scope: row.get("scope"),
        rcpt_to: row.get("rcpt_to"),
        mail_from: row.get("mail_from"),
        bounce: row.get("bounce"),
        received_with_ssl: row.get("received_with_ssl"),
        domain_id: row.get::<Option<i64>, _>("domain_id").map(|id| id as Id),
        credential_id: row
            .get::<Option<i64>, _>("credential_id")
            .map(|id| id as Id),
        route_id: row.get::<Option<i64>, _>("route_id").map(|id| id as Id),
        raw_message: row.get("raw_message"),
        status: row.get("status"),
        bounce_for_id: row.get("bounce_for_id"),
        bounce_correlated_at: row.get("bounce_correlated_at"),
        bounce_category: row.get("bounce_category"),
        subject: row.get("subject"),
        message_id_header: row.get("message_id_header"),
        spam_status: row.get("spam_status"),
        spam_score: row.get("spam_score"),
        held: row.get("held"),
        size: row.get("size"),
        threat: row.get("threat"),
        threat_details: row.get("threat_details"),
        inspected: row.get("inspected"),
        tag: row.get("tag"),
        metadata: row.get("metadata"),
        stream_id: row.get::<Option<i64>, _>("stream_id").map(|id| id as Id),
        created_at: row.get("created_at"),
    }
}

fn bounce_original_from_row(row: &PgRow) -> BounceOriginal {
    BounceOriginal {
        id: row.get("id"),
        token: row.get("token"),
        scope: row.get("scope"),
        rcpt_to: row.get("rcpt_to"),
        mail_from: row.get("mail_from"),
        domain_id: row.get::<Option<i64>, _>("domain_id").map(|id| id as Id),
        subject: row.get("subject"),
        message_id_header: row.get("message_id_header"),
        spam_status: row.get("spam_status"),
        tag: row.get("tag"),
        created_at: row.get("created_at"),
    }
}

/// A delivery attempt record (port of the message DB `deliveries` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub id: i64,
    pub message_id: i64,
    pub status: String,
    pub details: Option<String>,
    pub output: Option<String>,
    pub sent_with_ssl: bool,
}

fn delivery_from_row(row: &PgRow) -> Delivery {
    Delivery {
        id: row.get("id"),
        message_id: row.get("message_id"),
        status: row.get("status"),
        details: row.get("details"),
        output: row.get("output"),
        sent_with_ssl: row.get("sent_with_ssl"),
    }
}

async fn insert_message_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    message: &QueuedMessage,
) -> Result<camelmailer_core::SentMessage, sqlx::Error> {
    let subject = camelmailer_core::message::header_value(&message.raw_message, "subject");
    let message_id_header =
        camelmailer_core::message::header_value(&message.raw_message, "message-id");
    let public_token = token::generate_token(12);
    let row = sqlx::query(
        "INSERT INTO messages
             (server_id, token, scope, rcpt_to, mail_from, bounce,
              received_with_ssl, domain_id, credential_id, route_id, raw_message,
              subject, message_id_header, size, tag, metadata, stream_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
         RETURNING id",
    )
    .bind(message.server_id as i64)
    .bind(&public_token)
    .bind(match message.scope {
        MessageScope::Incoming => "incoming",
        MessageScope::Outgoing => "outgoing",
    })
    .bind(&message.rcpt_to)
    .bind(&message.mail_from)
    .bind(message.bounce)
    .bind(message.received_with_ssl)
    .bind(message.domain_id.map(|id| id as i64))
    .bind(message.credential_id.map(|id| id as i64))
    .bind(message.route_id.map(|id| id as i64))
    .bind(&message.raw_message)
    .bind(&subject)
    .bind(&message_id_header)
    .bind(message.raw_message.len() as i64)
    .bind(&message.tag)
    .bind(&message.metadata)
    .bind(message.stream_id.map(|id| id as i64))
    .fetch_one(&mut **tx)
    .await?;
    let message_id: i64 = row.get("id");

    let destination_domain = message
        .rcpt_to
        .rsplit_once('@')
        .map(|(_, domain)| domain)
        .unwrap_or_default();
    // Mail on a broadcast stream (campaigns included) is bulk: the worker
    // delivers a server's transactional mail first.
    // Outgoing mail records the pool it sends from (stream pool, else server
    // pool), so a worker can skip the pools its host holds no address of.
    sqlx::query(
        "INSERT INTO queued_messages (message_id, server_id, domain, bulk, source_pool_id)
         VALUES ($1, $2, $3, coalesce(
             (SELECT stream_type = 'broadcast' FROM message_streams WHERE id = $4),
             false),
             CASE WHEN $5 THEN COALESCE(
                 (SELECT ip_pool_id FROM message_streams WHERE id = $4 AND server_id = $2),
                 (SELECT ip_pool_id FROM servers WHERE id = $2)) END)",
    )
    .bind(message_id)
    .bind(message.server_id as i64)
    .bind(destination_domain)
    .bind(message.stream_id.map(|id| id as i64))
    .bind(message.scope == camelmailer_core::MessageScope::Outgoing)
    .execute(&mut **tx)
    .await?;

    // Count the message against the server's send limit in the same
    // transaction, so the counter cannot drift from what was stored. The
    // bucket outlives the message: `message_retention_days` prunes the
    // `messages` row, and counting rows there would hand a server its
    // quota back early.
    if matches!(message.scope, MessageScope::Outgoing) {
        sqlx::query(
            "INSERT INTO server_send_counters (server_id, day, sent)
                 VALUES ($1, (now() AT TIME ZONE 'UTC')::date, 1)
                 ON CONFLICT (server_id, day)
                 DO UPDATE SET sent = server_send_counters.sent + 1",
        )
        .bind(message.server_id as i64)
        .execute(&mut **tx)
        .await?;
        count_organization_send(tx, message.server_id).await?;
    }

    Ok(camelmailer_core::SentMessage {
        id: message_id,
        token: public_token,
        rcpt_to: message.rcpt_to.clone(),
    })
}

/// The organization columns holding retention overrides (migration 0048).
pub(crate) const RETENTION_COLUMNS: &str = "retention_message_content_days, \
     retention_message_metadata_days, retention_webhook_log_days, retention_dmarc_report_days";

pub(crate) fn retention_overrides_from_row(row: &PgRow) -> camelmailer_core::RetentionOverrides {
    let days = |column: &str| row.get::<Option<i32>, _>(column).map(|d| d.max(0) as u32);
    camelmailer_core::RetentionOverrides {
        message_content_days: days("retention_message_content_days"),
        message_metadata_days: days("retention_message_metadata_days"),
        webhook_log_days: days("retention_webhook_log_days"),
        dmarc_report_days: days("retention_dmarc_report_days"),
    }
}

/// Count one outgoing message against its organization's month, and queue an
/// `organization.usage_threshold` lifecycle event the first time in a month
/// the count reaches 80 % or 100 % of the organization's limit. Runs in the
/// transaction that stores the message, so the counter cannot drift from
/// what was stored and an event exists exactly when the crossing committed.
async fn count_organization_send(
    tx: &mut Transaction<'_, Postgres>,
    server_id: Id,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "WITH counted AS (
             INSERT INTO organization_send_counters (organization_id, month, sent)
             SELECT organization_id,
                    date_trunc('month', now() AT TIME ZONE 'UTC')::date, 1
             FROM servers WHERE id = $1
             ON CONFLICT (organization_id, month)
             DO UPDATE SET sent = organization_send_counters.sent + 1
             RETURNING organization_id, month, sent
         )
         SELECT c.month, c.sent, o.id, o.uuid, o.name, o.permalink,
                o.require_two_factor, o.monthly_send_limit
         FROM counted c JOIN organizations o ON o.id = c.organization_id",
    )
    .bind(server_id as i64)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(());
    };
    let limit: Option<i64> = row.get("monthly_send_limit");
    let sent: i64 = row.get("sent");
    let thresholds = camelmailer_core::quota::reached_thresholds(sent, limit);
    if thresholds.is_empty() {
        return Ok(());
    }
    let month = camelmailer_core::UsageMonth::of(row.get::<chrono::NaiveDate, _>("month"));
    let organization = organization_from_row(&row);
    for threshold in thresholds {
        let inserted = sqlx::query(
            "INSERT INTO organization_usage_alerts (organization_id, month, threshold)
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(organization.id as i64)
        .bind(month.first_day())
        .bind(threshold as i16)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if inserted == 0 {
            continue;
        }
        let event = camelmailer_core::lifecycle::usage_threshold_event(
            &organization,
            month,
            threshold,
            sent,
            limit.unwrap_or_default(),
        );
        sqlx::query("INSERT INTO lifecycle_events (uuid, event, payload) VALUES ($1, $2, $3)")
            .bind(&event.id)
            .bind(&event.event)
            .bind(event.body())
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// [`MessageSink`] backed by the RLS-protected `messages` table. All access
/// runs inside a transaction that establishes the tenant context first, so
/// the RLS policy validates every write.
#[derive(Clone)]
pub struct PgMessageSink {
    store: PgStore,
}

impl PgMessageSink {
    pub fn new(store: PgStore) -> Self {
        Self { store }
    }

    pub async fn insert_message(&self, message: &QueuedMessage) -> Result<i64, sqlx::Error> {
        self.insert_message_returning(message)
            .await
            .map(|(id, _)| id)
    }

    /// Insert and return both the id and the generated public token.
    pub async fn insert_message_returning(
        &self,
        message: &QueuedMessage,
    ) -> Result<(i64, String), sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, message.server_id).await?;
        let sent = insert_message_in_tx(&mut tx, message).await?;
        tx.commit().await?;
        Ok((sent.id, sent.token))
    }

    /// Outgoing messages counted against the server's send limit in the
    /// trailing 30-day window: today plus the 29 days before it, in UTC, the
    /// same shape as the 30-day usage figure the dashboard shows.
    pub async fn send_usage(&self, server_id: Id) -> Result<i64, sqlx::Error> {
        let row = sqlx::query(
            // sum(bigint) is numeric in PostgreSQL, so cast it back.
            "SELECT COALESCE(sum(sent), 0)::bigint AS used
             FROM server_send_counters
             WHERE server_id = $1
               AND day > (now() AT TIME ZONE 'UTC')::date - 30
               AND day <= (now() AT TIME ZONE 'UTC')::date",
        )
        .bind(server_id as i64)
        .fetch_one(&self.store.pool)
        .await?;
        Ok(row.get::<i64, _>("used"))
    }

    /// Drop counter buckets that have left every window. Called from the
    /// worker's hourly housekeeping. The margin past 30 days keeps a clock
    /// skew or a long-running transaction from deleting a bucket that a
    /// concurrent read still needs.
    pub async fn prune_send_counters(&self) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "DELETE FROM server_send_counters
             WHERE day < (now() AT TIME ZONE 'UTC')::date - 40",
        )
        .execute(&self.store.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Import a historical message as a completed record WITHOUT queuing it
    /// for delivery. Inserts the message (explicit `created_at`, indexed
    /// subject/message_id, status derived from the imported deliveries), then
    /// its delivery attempts, opens (`loads`) and clicks (`links` +
    /// `link_clicks`), each with its own `created_at`, all in ONE RLS
    /// transaction. It deliberately never touches `queued_messages`, so an
    /// imported message is never enqueued or sent. Returns the new message id.
    pub async fn import_message(
        &self,
        message: &camelmailer_core::ImportMessage,
    ) -> Result<i64, StoreError> {
        // Validate every delivery status up front so a bad status is a clean
        // error rather than a mid-transaction CHECK-constraint violation.
        for delivery in &message.deliveries {
            if !camelmailer_core::is_valid_delivery_status(&delivery.status) {
                return Err(StoreError::Other(format!(
                    "invalid delivery status: {:?}",
                    delivery.status
                )));
            }
        }

        let subject = camelmailer_core::message::header_value(&message.raw_message, "subject");
        let message_id_header =
            camelmailer_core::message::header_value(&message.raw_message, "message-id");
        let public_token = token::generate_token(12);
        let status = message.resulting_status();
        let held = status == "Held";
        let scope = message.scope.as_str();

        let mut tx = self
            .store
            .pool
            .begin()
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        set_tenant_context(&mut tx, message.server_id)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;

        // NOTE: no `queued_messages` insert here — a historical import is a
        // completed record, never a pending delivery.
        let row = sqlx::query(
            "INSERT INTO messages
                 (server_id, token, scope, rcpt_to, mail_from, bounce,
                  received_with_ssl, domain_id, credential_id, raw_message,
                  subject, message_id_header, size, tag, status, held, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
             RETURNING id",
        )
        .bind(message.server_id as i64)
        .bind(&public_token)
        .bind(scope)
        .bind(&message.rcpt_to)
        .bind(&message.mail_from)
        .bind(message.bounce)
        .bind(message.received_with_ssl)
        .bind(message.domain_id.map(|id| id as i64))
        .bind(message.credential_id.map(|id| id as i64))
        .bind(&message.raw_message)
        .bind(&subject)
        .bind(&message_id_header)
        .bind(message.raw_message.len() as i64)
        .bind(&message.tag)
        .bind(status)
        .bind(held)
        .bind(message.created_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| StoreError::Other(e.to_string()))?;
        let message_id: i64 = row.get("id");

        for delivery in &message.deliveries {
            sqlx::query(
                "INSERT INTO deliveries
                     (server_id, message_id, status, details, output, sent_with_ssl, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(message.server_id as i64)
            .bind(message_id)
            .bind(&delivery.status)
            .bind(&delivery.details)
            .bind(&delivery.output)
            .bind(delivery.sent_with_ssl)
            .bind(delivery.created_at)
            .execute(&mut *tx)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        }

        for open in &message.opens {
            sqlx::query(
                "INSERT INTO loads (server_id, message_id, ip_address, user_agent, created_at)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(message.server_id as i64)
            .bind(message_id)
            .bind(&open.ip)
            .bind(&open.user_agent)
            .bind(open.created_at)
            .execute(&mut *tx)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        }

        for click in &message.clicks {
            // A click needs a link to hang off (link_clicks references links);
            // synthesize one per imported click carrying the clicked URL.
            let link_row = sqlx::query(
                "INSERT INTO links (server_id, message_id, token, url)
                 VALUES ($1, $2, $3, $4) RETURNING id",
            )
            .bind(message.server_id as i64)
            .bind(message_id)
            .bind(token::generate_token(16))
            .bind(&click.url)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
            let link_id: i64 = link_row.get("id");
            sqlx::query(
                "INSERT INTO link_clicks (server_id, link_id, ip_address, user_agent, created_at)
                 VALUES ($1, $2, NULL, NULL, $3)",
            )
            .bind(message.server_id as i64)
            .bind(link_id)
            .bind(click.created_at)
            .execute(&mut *tx)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        }

        tx.commit()
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        Ok(message_id)
    }

    /// Load one message within its tenant's RLS context.
    pub async fn message_by_id(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<StoredMessage>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let row = sqlx::query("SELECT * FROM messages WHERE id = $1")
            .bind(message_id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row.as_ref().map(stored_message_from_row))
    }

    /// Worker load with the current server token in the same query. Message
    /// content remains protected by the owning server's RLS context.
    pub async fn message_with_server_token(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<(StoredMessage, String)>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let row = sqlx::query(
            "SELECT m.*, s.token AS server_token FROM messages m
             JOIN servers s ON s.id = m.server_id WHERE m.id = $1",
        )
        .bind(message_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row
            .as_ref()
            .map(|row| (stored_message_from_row(row), row.get("server_token"))))
    }

    /// Record a delivery attempt and update the message's status,
    /// `last_delivery_attempt` and `held` flag (port of
    /// `Postal::MessageDB::Message#create_delivery`). `bounce_category`
    /// (hard / soft / undetermined) is persisted on the message for
    /// terminal failures; `None` leaves any existing classification alone.
    /// An outbound result that loses the row race to bounce correlation
    /// returns `None` without changing the message or inserting a stale
    /// delivery.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_delivery(
        &self,
        server_id: Id,
        message_id: i64,
        status: &str,
        details: &str,
        output: &str,
        sent_with_ssl: bool,
        bounce_category: Option<&str>,
    ) -> Result<Option<i64>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let updated = sqlx::query(
            "UPDATE messages
             SET status = $2, held = ($2 = 'Held'), last_delivery_attempt = now(),
                 bounce_category = COALESCE($3, bounce_category)
             WHERE id = $1
               AND status <> 'Bounced'",
        )
        .bind(message_id)
        .bind(status)
        .bind(bounce_category)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(None);
        }

        let row = sqlx::query(
            "INSERT INTO deliveries (server_id, message_id, status, details, output, sent_with_ssl)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
        )
        .bind(server_id as i64)
        .bind(message_id)
        .bind(status)
        .bind(details)
        .bind(output)
        .bind(sent_with_ssl)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(row.get("id")))
    }

    /// Apply one outbound SMTP or suppression result together with its queue
    /// action and webhook outbox rows. The message-row update serializes this
    /// transaction with bounce correlation. If correlation committed first,
    /// the stale queue row is completed without changing the message,
    /// recording a delivery, retrying, or enqueueing the older event.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_outbound_delivery(
        &self,
        server_id: Id,
        message_id: i64,
        queued_message_id: i64,
        worker_id: &str,
        status: &str,
        details: &str,
        output: &str,
        sent_with_ssl: bool,
        bounce_category: Option<&str>,
        queue_action: OutboundQueueAction,
        event: &str,
        webhook_payload: &serde_json::Value,
    ) -> Result<OutboundRecord, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        // The worker must still hold the queue row. The row lock taken here
        // keeps any other worker from taking it over until the result is
        // committed; a row another worker took over is left to that worker.
        if !crate::queue::lock_owned_row(&mut tx, queued_message_id, worker_id).await? {
            tx.rollback().await?;
            return Ok(OutboundRecord::NotOwner);
        }
        set_tenant_context(&mut tx, server_id).await?;
        let updated = sqlx::query(
            "UPDATE messages
             SET status = $2, held = ($2 = 'Held'), last_delivery_attempt = now(),
                 bounce_category = COALESCE($3, bounce_category)
             WHERE id = $1 AND scope = 'outgoing' AND status <> 'Bounced'",
        )
        .bind(message_id)
        .bind(status)
        .bind(bounce_category)
        .execute(&mut *tx)
        .await?;

        if updated.rows_affected() == 0 {
            crate::queue::complete_message(
                &mut *tx,
                queued_message_id,
                Some((message_id, server_id)),
                Some(worker_id),
            )
            .await?;
            tx.commit().await?;
            return Ok(OutboundRecord::AlreadyBounced);
        }

        let delivery = sqlx::query(
            "INSERT INTO deliveries (server_id, message_id, status, details, output, sent_with_ssl)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
        )
        .bind(server_id as i64)
        .bind(message_id)
        .bind(status)
        .bind(details)
        .bind(output)
        .bind(sent_with_ssl)
        .fetch_one(&mut *tx)
        .await?;

        match queue_action {
            OutboundQueueAction::Complete => {
                crate::queue::complete_message(
                    &mut *tx,
                    queued_message_id,
                    Some((message_id, server_id)),
                    Some(worker_id),
                )
                .await?;
            }
            OutboundQueueAction::Retry { attempts } => {
                crate::queue::retry_message(
                    &mut *tx,
                    queued_message_id,
                    attempts,
                    Some((message_id, server_id)),
                    Some(worker_id),
                )
                .await?;
            }
        }

        enqueue_webhook_requests(&mut tx, server_id, event, webhook_payload).await?;
        tx.commit().await?;
        Ok(OutboundRecord::Recorded(delivery.get("id")))
    }

    /// Record an unmatched, unrouted DSN as a terminal failure and remove its
    /// queue row in the same transaction.
    pub async fn record_unmatched_bounce(
        &self,
        server_id: Id,
        bounce_message_id: i64,
        queued_message_id: i64,
        bounce_category: &str,
        details: &str,
    ) -> Result<Option<i64>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let updated = sqlx::query(
            "UPDATE messages
             SET status = 'HardFail', held = FALSE, last_delivery_attempt = now(),
                 bounce_category = $2
             WHERE id = $1 AND scope = 'incoming' AND bounce",
        )
        .bind(bounce_message_id)
        .bind(bounce_category)
        .execute(&mut *tx)
        .await?;

        let delivery_id = if updated.rows_affected() == 1 {
            let delivery = sqlx::query(
                "INSERT INTO deliveries
                     (server_id, message_id, status, details, output, sent_with_ssl)
                 VALUES ($1, $2, 'HardFail', $3, '', FALSE)
                 RETURNING id",
            )
            .bind(server_id as i64)
            .bind(bounce_message_id)
            .bind(details)
            .fetch_one(&mut *tx)
            .await?;
            Some(delivery.get("id"))
        } else {
            None
        };

        crate::queue::complete_message(
            &mut *tx,
            queued_message_id,
            Some((bounce_message_id, server_id)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(delivery_id)
    }

    /// Correlate an inbound DSN with the first returned token that resolves
    /// to an outgoing message. The relationship, both sides' delivery state,
    /// and every subscribed `MessageBounced` webhook request are committed
    /// together.
    pub async fn correlate_bounce<F>(
        &self,
        server_id: Id,
        bounce_message_id: i64,
        message_tokens: &[String],
        bounce_category: &str,
        make_webhook_payload: F,
    ) -> Result<BounceCorrelationOutcome, sqlx::Error>
    where
        F: FnOnce(&BounceOriginal) -> serde_json::Value,
    {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;

        // Lock the DSN before looking up its original. Concurrent workers and
        // requeued copies then serialize on this row, so only the first can
        // create deliveries and a webhook-worthy correlation result.
        let bounce = sqlx::query(
            "SELECT bounce_correlated_at IS NOT NULL AS already_correlated
             FROM messages
             WHERE id = $1 AND scope = 'incoming' AND bounce
             FOR UPDATE",
        )
        .bind(bounce_message_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(bounce) = bounce else {
            tx.commit().await?;
            return Ok(BounceCorrelationOutcome::NotMatched);
        };
        if bounce.get::<bool, _>("already_correlated") {
            // An API retry may have reset the visible status to Pending. Put
            // the durable DSN back in its completed state without appending a
            // delivery or asking the worker to emit another webhook.
            sqlx::query(
                "UPDATE messages SET status = 'Processed', held = FALSE
                 WHERE id = $1",
            )
            .bind(bounce_message_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(BounceCorrelationOutcome::AlreadyCorrelated);
        }

        // Classification is useful even when the DSN cannot be matched.
        sqlx::query(
            "UPDATE messages SET bounce_category = $2
             WHERE id = $1 AND scope = 'incoming' AND bounce",
        )
        .bind(bounce_message_id)
        .bind(bounce_category)
        .execute(&mut *tx)
        .await?;

        if message_tokens.is_empty() {
            tx.commit().await?;
            return Ok(BounceCorrelationOutcome::NotMatched);
        }
        let original = sqlx::query(
            "SELECT id, token, scope, rcpt_to, mail_from, domain_id, subject,
                    message_id_header, spam_status, tag, created_at
             FROM messages
             WHERE token = ANY($1::text[]) AND scope = 'outgoing'
             ORDER BY array_position($1::text[], token), id
             LIMIT 1
             FOR UPDATE",
        )
        .bind(message_tokens)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(bounce_original_from_row);
        let Some(original) = original else {
            tx.commit().await?;
            return Ok(BounceCorrelationOutcome::NotMatched);
        };
        let webhook_payload = make_webhook_payload(&original);

        let linked = sqlx::query(
            "UPDATE messages
             SET bounce_for_id = $2, bounce_correlated_at = now(), domain_id = $3,
                 status = 'Processed',
                 held = FALSE, last_delivery_attempt = now()
             WHERE id = $1 AND scope = 'incoming' AND bounce
               AND bounce_correlated_at IS NULL",
        )
        .bind(bounce_message_id)
        .bind(original.id)
        .bind(original.domain_id.map(|id| id as i64))
        .execute(&mut *tx)
        .await?;
        if linked.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(BounceCorrelationOutcome::NotMatched);
        }

        sqlx::query(
            "INSERT INTO deliveries
                 (server_id, message_id, status, details, output, sent_with_ssl)
             VALUES ($1, $2, 'Processed', $3, '', FALSE)",
        )
        .bind(server_id as i64)
        .bind(bounce_message_id)
        .bind(format!(
            "This has been detected as a bounce message for <msg:{}>.",
            original.id
        ))
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO deliveries
                 (server_id, message_id, status, details, output, sent_with_ssl)
             VALUES ($1, $2, 'Bounced', $3, '', FALSE)",
        )
        .bind(server_id as i64)
        .bind(original.id)
        .bind(format!(
            "We've received a bounce message for this e-mail. See <msg:{bounce_message_id}> for details."
        ))
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE messages
             SET status = 'Bounced', held = FALSE,
                 bounce_category = $2, last_delivery_attempt = now()
             WHERE id = $1",
        )
        .bind(original.id)
        .bind(bounce_category)
        .execute(&mut *tx)
        .await?;

        // This is the transactional outbox boundary for bounce correlation.
        // If listing or inserting any target fails, PostgreSQL rolls back the
        // correlation marker, both message states, both delivery rows, and
        // every webhook request already inserted by this loop.
        enqueue_webhook_requests(&mut tx, server_id, "MessageBounced", &webhook_payload).await?;

        tx.commit().await?;
        Ok(BounceCorrelationOutcome::Correlated(Box::new(original)))
    }

    /// Record an ARF spam complaint and queue `MessageComplained`.
    ///
    /// The tenant is the unsubscribe token's server when the report carries a
    /// valid engine token (broadcast streams), otherwise `server_id`, the
    /// server that received the report. Within that tenant the complained
    /// message is matched by engine message token, then by `Message-ID`, then
    /// by the most recent outgoing message to the recipient. The last two
    /// cover senders that set their own List-Unsubscribe header (no engine
    /// token in the report).
    ///
    /// Only the unsubscribe-token path writes a suppression (stream-scoped,
    /// as before). The webhook fires whenever a message or at least a
    /// recipient is known, with `message: null` when only the recipient is.
    /// The suppression and every webhook request commit together.
    pub async fn record_feedback_complaint(
        &self,
        server_id: Id,
        complaint: &FeedbackComplaint,
    ) -> Result<FeedbackComplaintOutcome, sqlx::Error> {
        let token_target = match complaint.unsubscribe_token.as_deref() {
            Some(token) => sqlx::query(
                "SELECT server_id, stream_id, address FROM unsubscribe_tokens WHERE token = $1",
            )
            .bind(token)
            .fetch_optional(&self.store.pool)
            .await?
            .map(|row| {
                (
                    row.get::<i64, _>("server_id") as Id,
                    row.get::<Option<i64>, _>("stream_id").map(|id| id as Id),
                    row.get::<String, _>("address"),
                )
            }),
            None => None,
        };
        let tenant = token_target
            .as_ref()
            .map_or(server_id, |(server_id, _, _)| *server_id);
        let recipient = token_target
            .as_ref()
            .map(|(_, _, address)| address.clone())
            .or_else(|| complaint.recipient.clone());

        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, tenant).await?;

        let mut message = None;
        if !complaint.message_tokens.is_empty() {
            message = sqlx::query(&format!(
                "SELECT {MESSAGE_HASH_COLUMNS} FROM messages
                 WHERE token = ANY($1::text[]) AND scope = 'outgoing'
                 ORDER BY array_position($1::text[], token), id
                 LIMIT 1"
            ))
            .bind(&complaint.message_tokens)
            .fetch_optional(&mut *tx)
            .await?;
        }
        if message.is_none() {
            if let Some(message_id) = complaint.message_id.as_deref() {
                // Stored as the raw header value, normally `<id>`.
                let variants = vec![format!("<{message_id}>"), message_id.to_string()];
                message = sqlx::query(&format!(
                    "SELECT {MESSAGE_HASH_COLUMNS} FROM messages
                     WHERE scope = 'outgoing' AND btrim(message_id_header) = ANY($1::text[])
                     ORDER BY id DESC
                     LIMIT 1"
                ))
                .bind(&variants)
                .fetch_optional(&mut *tx)
                .await?;
            }
        }
        if message.is_none() {
            if let Some(recipient) = recipient.as_deref() {
                message = sqlx::query(&format!(
                    "SELECT {MESSAGE_HASH_COLUMNS} FROM messages
                     WHERE scope = 'outgoing' AND lower(rcpt_to) = lower($1)
                       AND created_at > now() - make_interval(days => $2)
                     ORDER BY id DESC
                     LIMIT 1"
                ))
                .bind(recipient)
                .bind(COMPLAINT_RECIPIENT_LOOKBACK_DAYS)
                .fetch_optional(&mut *tx)
                .await?;
            }
        }

        // The token's address is authoritative, then the matched message's
        // recipient; the report's own recipient is the last resort (some
        // feedback loops redact it).
        let message_id = message.as_ref().map(|row| row.get::<i64, _>("id"));
        let address = token_target
            .as_ref()
            .map(|(_, _, address)| address.clone())
            .or_else(|| message.as_ref().map(|row| row.get("rcpt_to")))
            .or(recipient);
        let Some(address) = address else {
            tx.commit().await?;
            return Ok(FeedbackComplaintOutcome::NotMatched);
        };

        let mut suppressed = false;
        if let Some((_, stream_id, _)) = &token_target {
            write_feedback_complaint(&mut tx, tenant, *stream_id, &address).await?;
            suppressed = true;
        } else if complaint.suppress_transactional {
            if let Some(message_id) = message_id {
                let stream_id: Option<i64> =
                    sqlx::query_scalar("SELECT stream_id FROM messages WHERE id = $1")
                        .bind(message_id)
                        .fetch_optional(&mut *tx)
                        .await?
                        .flatten();
                write_feedback_complaint(&mut tx, tenant, stream_id.map(|id| id as Id), &address)
                    .await?;
                suppressed = true;
            }
        }

        let payload = serde_json::json!({
            "message": message.as_ref().map(message_hash_from_row),
            "address": address,
            "feedback_type": complaint.feedback_type,
            "user_agent": complaint.user_agent,
            "timestamp": postal_webhook_timestamp(chrono::Utc::now()),
        });
        enqueue_webhook_requests(&mut tx, tenant, "MessageComplained", &payload).await?;

        tx.commit().await?;
        Ok(FeedbackComplaintOutcome::Recorded {
            message_id,
            address,
            suppressed,
        })
    }

    pub async fn deliveries_for_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<Delivery>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let rows = sqlx::query("SELECT * FROM deliveries WHERE message_id = $1 ORDER BY id")
            .bind(message_id)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows.iter().map(delivery_from_row).collect())
    }

    /// Store a spam-check result (port of `update_spam` on the message).
    pub async fn set_spam_result(
        &self,
        server_id: Id,
        message_id: i64,
        spam_status: &str,
        spam_score: f64,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        sqlx::query("UPDATE messages SET spam_status = $2, spam_score = $3 WHERE id = $1")
            .bind(message_id)
            .bind(spam_status)
            .bind(spam_score)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Store the result of inspecting an incoming message (rspamd spam
    /// score + status, ClamAV threat verdict). Sets `inspected = true`.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_inspection(
        &self,
        server_id: Id,
        message_id: i64,
        spam_status: &str,
        spam_score: f64,
        threat: bool,
        threat_details: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        sqlx::query(
            "UPDATE messages
             SET spam_status = $2, spam_score = $3, threat = $4, threat_details = $5,
                 inspected = true
             WHERE id = $1",
        )
        .bind(message_id)
        .bind(spam_status)
        .bind(spam_score)
        .bind(threat)
        .bind(threat_details)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Register a trackable link in a message; returns (link id, token).
    pub async fn create_link(
        &self,
        server_id: Id,
        message_id: i64,
        url: &str,
    ) -> Result<(i64, String), sqlx::Error> {
        let link_token = token::generate_token(16);
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let row = sqlx::query(
            "INSERT INTO links (server_id, message_id, token, url)
             VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(server_id as i64)
        .bind(message_id)
        .bind(&link_token)
        .bind(url)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((row.get("id"), link_token))
    }

    /// Record a click on a tracked link.
    pub async fn record_link_click(
        &self,
        server_id: Id,
        link_id: i64,
        ip_address: &str,
        user_agent: &str,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        sqlx::query(
            "INSERT INTO link_clicks (server_id, link_id, ip_address, user_agent)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(server_id as i64)
        .bind(link_id)
        .bind(ip_address)
        .bind(user_agent)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Record an open (tracking-pixel load).
    pub async fn record_load(
        &self,
        server_id: Id,
        message_id: i64,
        ip_address: &str,
        user_agent: &str,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        sqlx::query(
            "INSERT INTO loads (server_id, message_id, ip_address, user_agent)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(server_id as i64)
        .bind(message_id)
        .bind(ip_address)
        .bind(user_agent)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Clicks (per link) and opens for a message: (clicks, opens).
    pub async fn activity_counts(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<(i64, i64), sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let clicks: i64 = sqlx::query(
            "SELECT count(*) AS c FROM link_clicks lc
             JOIN links l ON l.id = lc.link_id
             WHERE l.message_id = $1",
        )
        .bind(message_id)
        .fetch_one(&mut *tx)
        .await?
        .get("c");
        let opens: i64 = sqlx::query("SELECT count(*) AS c FROM loads WHERE message_id = $1")
            .bind(message_id)
            .fetch_one(&mut *tx)
            .await?
            .get("c");
        tx.commit().await?;
        Ok((clicks, opens))
    }

    /// List a tenant's messages. The query carries no `WHERE server_id`
    /// filter — row-level security scopes the result to the tenant context.
    pub async fn messages_for_server(
        &self,
        server_id: Id,
    ) -> Result<Vec<StoredMessage>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let rows = sqlx::query("SELECT * FROM messages ORDER BY id")
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows.iter().map(stored_message_from_row).collect())
    }

    /// The tenant's messages matching `filter`, newest first. RLS scopes the
    /// result to the tenant; the filter narrows scope/status/tag and does an
    /// ILIKE substring match on subject/recipient.
    pub async fn message_records(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, sqlx::Error> {
        self.message_rows(server_id, filter, false).await
    }

    /// Bounced messages (`bounce` flag or `Bounced` status), newest first.
    pub async fn bounce_records(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, sqlx::Error> {
        self.message_rows(server_id, filter, true).await
    }

    async fn message_rows(
        &self,
        server_id: Id,
        filter: &MessageFilter,
        only_bounces: bool,
    ) -> Result<Vec<MessageRecord>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let mut qb: QueryBuilder<sqlx::Postgres> =
            QueryBuilder::new("SELECT * FROM messages WHERE TRUE");
        if only_bounces {
            qb.push(" AND (bounce OR status = 'Bounced')");
        }
        if let Some(scope) = &filter.scope {
            qb.push(" AND scope = ").push_bind(scope.clone());
        }
        if let Some(status) = &filter.status {
            qb.push(" AND status = ").push_bind(status.clone());
        }
        if let Some(tag) = &filter.tag {
            qb.push(" AND tag = ").push_bind(tag.clone());
        }
        if let Some(stream_id) = filter.stream_id {
            qb.push(" AND stream_id = ").push_bind(stream_id as i64);
        }
        if let Some(campaign_id) = filter.campaign_id {
            qb.push(" AND campaign_id = ").push_bind(campaign_id as i64);
        }
        if let Some(rcpt_to) = &filter.rcpt_to {
            // The stored lower-case column (migration 0058) compared with a
            // lower-cased bind: `=` on text is leakproof, so the per-server
            // address index qualifies under RLS. The bind is lower-cased in
            // SQL so the folding matches the generated column exactly.
            qb.push(" AND rcpt_to_lower = lower(")
                .push_bind(rcpt_to.clone())
                .push("::text)");
        }
        if let Some(from) = filter.from {
            qb.push(" AND created_at >= ").push_bind(from);
        }
        if let Some(to) = filter.to {
            qb.push(" AND created_at <= ").push_bind(to);
        }
        if let Some(query) = &filter.query {
            let like = format!("%{query}%");
            qb.push(" AND (subject ILIKE ")
                .push_bind(like.clone())
                .push(" OR rcpt_to ILIKE ")
                .push_bind(like)
                .push(")");
        }
        qb.push(" ORDER BY id DESC");
        let rows = qb.build().fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows.iter().map(message_record_from_row).collect())
    }

    /// One message as a read-model record, tenant-scoped.
    pub async fn message_record(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let row = sqlx::query("SELECT * FROM messages WHERE id = $1")
            .bind(message_id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row.as_ref().map(message_record_from_row))
    }

    /// Re-queue an incoming message for processing: reset status to Pending,
    /// optionally set the `bypassed` flag, and enqueue it (the worker's
    /// inbound path re-delivers). Both the status update and the enqueue run
    /// in one tenant transaction. Returns the updated record, or `None` if it
    /// isn't the server's incoming message.
    pub async fn requeue_inbound(
        &self,
        server_id: Id,
        message_id: i64,
        bypass: bool,
    ) -> Result<Option<MessageRecord>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let row = sqlx::query(
            "UPDATE messages
             SET status = 'Pending', bypassed = (bypassed OR $2)
             WHERE id = $1 AND scope = 'incoming'
             RETURNING *",
        )
        .bind(message_id)
        .bind(bypass)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let record = message_record_from_row(&row);
        let domain = record
            .rcpt_to
            .rsplit_once('@')
            .map(|(_, d)| d)
            .unwrap_or_default();
        sqlx::query(
            "INSERT INTO queued_messages (message_id, server_id, domain) VALUES ($1, $2, $3)",
        )
        .bind(message_id)
        .bind(server_id as i64)
        .bind(domain)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(record))
    }

    /// Send an outgoing message again now (the dashboard's "Retry"). In one
    /// tenant transaction, with the message row locked against the worker
    /// and bounce correlation:
    ///
    /// - a message still in the queue (`Pending`, `SoftFail`) becomes due at
    ///   once; its attempt count stays, so the give-up limit still holds;
    /// - one that was given up on (`HardFail`) goes back into the queue with
    ///   a fresh count, as transactional or bulk mail like when it was sent.
    ///
    /// A row a worker holds right now is left to that worker. Delivered,
    /// bounced and held messages are refused, and so is a message whose
    /// content retention already removed.
    pub async fn requeue_outbound(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<OutboundRetry, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let row = sqlx::query(
            "SELECT status, content_purged_at IS NOT NULL AS purged FROM messages
             WHERE id = $1 AND scope = 'outgoing' FOR UPDATE",
        )
        .bind(message_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(OutboundRetry::NotFound);
        };
        let status: String = row.get("status");
        if !RETRYABLE_OUTBOUND_STATUSES.contains(&status.as_str()) {
            tx.commit().await?;
            return Ok(OutboundRetry::NotRetryable { status });
        }
        if row.get::<bool, _>("purged") {
            tx.commit().await?;
            return Ok(OutboundRetry::ContentPurged);
        }

        let queued = sqlx::query(
            "UPDATE queued_messages SET retry_after = NULL
             WHERE message_id = $1 AND server_id = $2 AND locked_by IS NULL",
        )
        .bind(message_id)
        .bind(server_id as i64)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let in_queue = queued > 0
            || sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM queued_messages
                                WHERE message_id = $1 AND server_id = $2)",
            )
            .bind(message_id)
            .bind(server_id as i64)
            .fetch_one(&mut *tx)
            .await?;
        if !in_queue {
            enqueue_stored_outbound(&mut tx, server_id, message_id, false).await?;
        }

        let row = sqlx::query(
            "UPDATE messages SET status = 'Pending', held = FALSE
             WHERE id = $1 RETURNING *",
        )
        .bind(message_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(OutboundRetry::Requeued(Box::new(message_record_from_row(
            &row,
        ))))
    }

    /// Release a held outgoing message (the dashboard's "Release"). In one
    /// tenant transaction, with the message row locked: the message goes
    /// back into the queue with a fresh attempt count and the queue row's
    /// `manual` flag set, so the worker skips the checks that held it.
    /// Messages that are not held, incoming messages and messages whose
    /// content retention removed are refused.
    pub async fn release_held(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<OutboundRelease, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let row = sqlx::query(
            "SELECT scope, status, content_purged_at IS NOT NULL AS purged FROM messages
             WHERE id = $1 FOR UPDATE",
        )
        .bind(message_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(OutboundRelease::NotFound);
        };
        if row.get::<String, _>("scope") != "outgoing" {
            tx.commit().await?;
            return Ok(OutboundRelease::Incoming);
        }
        let status: String = row.get("status");
        if status != "Held" {
            tx.commit().await?;
            return Ok(OutboundRelease::NotHeld { status });
        }
        if row.get::<bool, _>("purged") {
            tx.commit().await?;
            return Ok(OutboundRelease::ContentPurged);
        }
        // A hold completes the queue row, so normally there is none. One left
        // over (a hold recorded by an older worker) is reused.
        let updated = sqlx::query(
            "UPDATE queued_messages SET manual = TRUE, retry_after = NULL, attempts = 0
             WHERE message_id = $1 AND server_id = $2",
        )
        .bind(message_id)
        .bind(server_id as i64)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if updated == 0 {
            enqueue_stored_outbound(&mut tx, server_id, message_id, true).await?;
        }
        let row = sqlx::query(
            "UPDATE messages SET status = 'Pending', held = FALSE
             WHERE id = $1 RETURNING *",
        )
        .bind(message_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(OutboundRelease::Released(Box::new(
            message_record_from_row(&row),
        )))
    }

    /// Cancel the hold on a held outgoing message (Postal's `cancel_hold`).
    /// In one tenant transaction, with the message row locked: the message
    /// becomes `HoldCancelled`, a `HoldCancelled` delivery entry records it,
    /// a queue row left over from an older worker is removed, and every
    /// webhook subscribed to `MessageHoldCancelled` gets a request. The
    /// message and its content stay until data retention removes them.
    pub async fn cancel_held(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<HoldCancellation, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let row = sqlx::query("SELECT scope, status FROM messages WHERE id = $1 FOR UPDATE")
            .bind(message_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(HoldCancellation::NotFound);
        };
        if row.get::<String, _>("scope") != "outgoing" {
            tx.commit().await?;
            return Ok(HoldCancellation::Incoming);
        }
        let status: String = row.get("status");
        if status != "Held" {
            tx.commit().await?;
            return Ok(HoldCancellation::NotHeld { status });
        }
        sqlx::query("DELETE FROM queued_messages WHERE message_id = $1 AND server_id = $2")
            .bind(message_id)
            .bind(server_id as i64)
            .execute(&mut *tx)
            .await?;
        let row = sqlx::query(
            "UPDATE messages SET status = $2, held = FALSE, last_delivery_attempt = now()
             WHERE id = $1 RETURNING *",
        )
        .bind(message_id)
        .bind(camelmailer_core::HOLD_CANCELLED_STATUS)
        .fetch_one(&mut *tx)
        .await?;
        let record = message_record_from_row(&row);
        sqlx::query(
            "INSERT INTO deliveries (server_id, message_id, status, details, output, sent_with_ssl)
             VALUES ($1, $2, $3, $4, '', FALSE)",
        )
        .bind(server_id as i64)
        .bind(message_id)
        .bind(camelmailer_core::HOLD_CANCELLED_STATUS)
        .bind(camelmailer_core::HOLD_CANCELLED_DETAILS)
        .execute(&mut *tx)
        .await?;
        // The same payload shape as the worker's delivery events.
        let payload = serde_json::json!({
            "message": {
                "id": record.id,
                "token": record.token,
                "rcpt_to": record.rcpt_to,
                "mail_from": record.mail_from,
                "scope": record.scope,
                "bounce": record.bounce,
            },
            "details": camelmailer_core::HOLD_CANCELLED_DETAILS,
        });
        enqueue_webhook_requests(&mut tx, server_id, "MessageHoldCancelled", &payload).await?;
        tx.commit().await?;
        Ok(HoldCancellation::Cancelled(Box::new(record)))
    }

    /// Delete a held outgoing message with everything recorded for it, the
    /// same set of rows data retention removes. Only `Held` outgoing
    /// messages; the message row is locked while it is checked.
    pub async fn delete_held(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<HeldDeletion, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let row = sqlx::query("SELECT scope, status FROM messages WHERE id = $1 FOR UPDATE")
            .bind(message_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(HeldDeletion::NotFound);
        };
        if row.get::<String, _>("scope") != "outgoing" {
            tx.commit().await?;
            return Ok(HeldDeletion::Incoming);
        }
        let status: String = row.get("status");
        if status != "Held" {
            tx.commit().await?;
            return Ok(HeldDeletion::NotHeld { status });
        }
        crate::retention::delete_message_rows(&mut tx, server_id, &[message_id]).await?;
        tx.commit().await?;
        Ok(HeldDeletion::Deleted)
    }

    /// Delivery attempts (with timestamps) for a message, tenant-scoped.
    pub async fn delivery_records(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<DeliveryRecord>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let rows = sqlx::query("SELECT * FROM deliveries WHERE message_id = $1 ORDER BY id")
            .bind(message_id)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows.iter().map(delivery_record_from_row).collect())
    }

    /// Opens (pixel loads) for a message, newest first, tenant-scoped.
    pub async fn opens_for_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<ActivityEvent>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let rows = sqlx::query(
            "SELECT ip_address, user_agent, NULL::text AS url, created_at
             FROM loads WHERE message_id = $1 ORDER BY id DESC",
        )
        .bind(message_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows.iter().map(activity_event_from_row).collect())
    }

    /// Link clicks for a message, newest first, tenant-scoped.
    pub async fn clicks_for_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<ActivityEvent>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let rows = sqlx::query(
            "SELECT lc.ip_address AS ip_address, lc.user_agent AS user_agent,
                    l.url AS url, lc.created_at AS created_at
             FROM link_clicks lc
             JOIN links l ON l.id = lc.link_id
             WHERE l.message_id = $1
             ORDER BY lc.id DESC",
        )
        .bind(message_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows.iter().map(activity_event_from_row).collect())
    }

    /// Aggregate message + engagement counters over an optional time window,
    /// tenant-scoped (RLS).
    pub async fn message_stats(
        &self,
        server_id: Id,
        filter: &camelmailer_core::StatsFilter,
    ) -> Result<camelmailer_core::MessageStats, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let from = filter.from;
        let to = filter.to;
        let tag = filter.tag.as_deref();
        let counts = sqlx::query(
            "SELECT
                 count(*) AS total,
                 count(*) FILTER (WHERE scope = 'incoming') AS incoming,
                 count(*) FILTER (WHERE scope = 'outgoing') AS outgoing,
                 count(*) FILTER (WHERE status = 'Sent') AS sent,
                 count(*) FILTER (WHERE status = 'Held') AS held,
                 count(*) FILTER (WHERE status = 'SoftFail') AS soft_fail,
                 count(*) FILTER (WHERE status = 'HardFail') AS hard_fail,
                 count(*) FILTER (WHERE status = 'Bounced') AS bounced,
                 count(*) FILTER (WHERE status = 'Pending') AS pending,
                 count(*) FILTER (WHERE bounce_category = 'hard'
                     AND NOT (bounce AND bounce_correlated_at IS NOT NULL)) AS bounces_hard,
                 count(*) FILTER (WHERE bounce_category = 'soft'
                     AND NOT (bounce AND bounce_correlated_at IS NOT NULL)) AS bounces_soft,
                 count(*) FILTER (WHERE (bounce_category = 'undetermined'
                     OR (bounce_category IS NULL AND (bounce OR status = 'Bounced')))
                     AND NOT (bounce AND bounce_correlated_at IS NOT NULL))
                     AS bounces_undetermined
             FROM messages
             WHERE ($1::timestamptz IS NULL OR created_at >= $1)
               AND ($2::timestamptz IS NULL OR created_at <= $2)
               AND ($3::text IS NULL OR tag = $3)",
        )
        .bind(from)
        .bind(to)
        .bind(tag)
        .fetch_one(&mut *tx)
        .await?;
        let opens = sqlx::query(
            "SELECT count(*) AS opens, count(DISTINCT l.message_id) AS unique_opens
             FROM loads l JOIN messages m ON m.id = l.message_id
             WHERE ($1::timestamptz IS NULL OR m.created_at >= $1)
               AND ($2::timestamptz IS NULL OR m.created_at <= $2)
               AND ($3::text IS NULL OR m.tag = $3)",
        )
        .bind(from)
        .bind(to)
        .bind(tag)
        .fetch_one(&mut *tx)
        .await?;
        let clicks = sqlx::query(
            "SELECT count(*) AS clicks, count(DISTINCT li.message_id) AS unique_clicks
             FROM link_clicks lc
             JOIN links li ON li.id = lc.link_id
             JOIN messages m ON m.id = li.message_id
             WHERE ($1::timestamptz IS NULL OR m.created_at >= $1)
               AND ($2::timestamptz IS NULL OR m.created_at <= $2)
               AND ($3::text IS NULL OR m.tag = $3)",
        )
        .bind(from)
        .bind(to)
        .bind(tag)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(camelmailer_core::MessageStats {
            total: counts.get("total"),
            incoming: counts.get("incoming"),
            outgoing: counts.get("outgoing"),
            sent: counts.get("sent"),
            held: counts.get("held"),
            soft_fail: counts.get("soft_fail"),
            hard_fail: counts.get("hard_fail"),
            bounced: counts.get("bounced"),
            pending: counts.get("pending"),
            opens: opens.get("opens"),
            unique_opens: opens.get("unique_opens"),
            clicks: clicks.get("clicks"),
            unique_clicks: clicks.get("unique_clicks"),
            bounces_hard: counts.get("bounces_hard"),
            bounces_soft: counts.get("bounces_soft"),
            bounces_undetermined: counts.get("bounces_undetermined"),
        })
    }

    /// The distinct outgoing recipients over a window, one page plus the
    /// totals of the whole filtered set, in a single statement inside the
    /// tenant transaction (RLS scopes every table it reads).
    ///
    /// `m` is the window's outgoing messages (an index range scan on
    /// `(server_id, created_at)`, or on `(server_id, rcpt_to_lower,
    /// created_at)` for one address), `r` groups them by lower-cased
    /// address, `f` applies the latest-status filter and numbers the rows in
    /// sort order, and `page` keeps one page. `pm` looks up the window's
    /// messages of just the page's addresses through the address index, and
    /// opens and clicks are counted over those as two set-based aggregates.
    /// The totals row is left-joined to the page so an empty page still
    /// reports them. The ORDER BY comes from [`RecipientSort`], never from a
    /// caller.
    ///
    /// Addresses are read from the stored `rcpt_to_lower` column (migration
    /// 0058). An expression index on `lower(rcpt_to)` never qualifies under
    /// the RLS policy because `lower()` is not leakproof; `=` on a plain text
    /// column is, so address lookups use the per-server address index. The
    /// address condition is only written into the statement when an address
    /// is given: a `($4 IS NULL OR ...)` form would stop a cached generic
    /// plan from using the index.
    ///
    /// [`RecipientSort`]: camelmailer_core::RecipientSort
    pub async fn recipients(
        &self,
        server_id: Id,
        filter: &camelmailer_core::RecipientFilter,
    ) -> Result<camelmailer_core::RecipientPage, sqlx::Error> {
        let order = match filter.sort {
            camelmailer_core::RecipientSort::LastActivity => "last_message_at DESC",
            camelmailer_core::RecipientSort::Messages => "messages DESC",
        };
        let address_condition = if filter.address.is_some() {
            "AND rcpt_to_lower = lower($4::text)"
        } else {
            "AND $4::text IS NULL"
        };
        let sql = format!(
            "WITH m AS (
                 SELECT id, rcpt_to_lower AS addr, rcpt_to, status, created_at
                 FROM messages
                 WHERE scope = 'outgoing'
                   AND created_at >= $1 AND created_at <= $2
                   AND ($3::text IS NULL OR strpos(rcpt_to_lower, lower($3::text)) > 0)
                   {address_condition}
             ),
             r AS (
                 SELECT addr,
                     count(*) AS messages,
                     count(*) FILTER (WHERE status = 'Sent') AS sent,
                     count(*) FILTER (WHERE status = 'Pending') AS pending,
                     count(*) FILTER (WHERE status = 'Held') AS held,
                     count(*) FILTER (WHERE status = 'SoftFail') AS soft_fail,
                     count(*) FILTER (WHERE status = 'HardFail') AS hard_fail,
                     count(*) FILTER (WHERE status = 'Bounced') AS bounced,
                     min(created_at) AS first_message_at,
                     max(created_at) AS last_message_at,
                     (array_agg(status ORDER BY created_at DESC, id DESC))[1] AS latest_status,
                     (array_agg(id ORDER BY created_at DESC, id DESC))[1] AS latest_message_id,
                     (array_agg(rcpt_to ORDER BY created_at DESC, id DESC))[1] AS address
                 FROM m
                 GROUP BY addr
             ),
             f AS (
                 SELECT r.*, row_number() OVER (ORDER BY {order}, addr) AS rn
                 FROM r
                 WHERE ($5::text IS NULL OR latest_status = $5)
             ),
             totals AS (
                 SELECT count(*) AS total, COALESCE(sum(messages), 0)::bigint AS total_messages
                 FROM f
             ),
             page AS (
                 SELECT * FROM f WHERE rn > $6 AND rn <= $6 + $7
             ),
             pm AS (
                 SELECT p.addr, x.id
                 FROM page p
                 JOIN messages x ON x.rcpt_to_lower = p.addr
                 WHERE x.scope = 'outgoing'
                   AND x.created_at >= $1 AND x.created_at <= $2
             ),
             opens AS (
                 SELECT pm.addr, count(*) AS n
                 FROM loads l JOIN pm ON pm.id = l.message_id
                 GROUP BY pm.addr
             ),
             clicks AS (
                 SELECT pm.addr, count(*) AS n
                 FROM link_clicks lc
                 JOIN links li ON li.id = lc.link_id
                 JOIN pm ON pm.id = li.message_id
                 GROUP BY pm.addr
             )
             SELECT t.total, t.total_messages, p.address, p.messages, p.sent, p.pending,
                    p.held, p.soft_fail, p.hard_fail, p.bounced, p.first_message_at,
                    p.last_message_at, p.latest_status, p.latest_message_id,
                    COALESCE(o.n, 0) AS opens, COALESCE(c.n, 0) AS clicks
             FROM totals t
             LEFT JOIN page p ON TRUE
             LEFT JOIN opens o ON o.addr = p.addr
             LEFT JOIN clicks c ON c.addr = p.addr
             ORDER BY p.rn"
        );
        // Both are lower-cased in SQL, by the same `lower()` that fills
        // `rcpt_to_lower`, so the folding always matches the stored column.
        let query = filter.query.as_deref();
        let address = filter.address.as_deref();
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let rows = sqlx::query(&sql)
            .bind(filter.from)
            .bind(filter.to)
            .bind(query)
            .bind(address)
            .bind(filter.status.as_deref())
            .bind(filter.offset as i64)
            .bind(filter.limit as i64)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;

        let mut page = camelmailer_core::RecipientPage::default();
        for row in &rows {
            page.total = row.get("total");
            page.total_messages = row.get("total_messages");
            let Some(address) = row.get::<Option<String>, _>("address") else {
                continue;
            };
            page.recipients.push(camelmailer_core::RecipientSummary {
                address,
                messages: row.get("messages"),
                sent: row.get("sent"),
                pending: row.get("pending"),
                held: row.get("held"),
                soft_fail: row.get("soft_fail"),
                hard_fail: row.get("hard_fail"),
                bounced: row.get("bounced"),
                opens: row.get("opens"),
                clicks: row.get("clicks"),
                first_message_at: row.get("first_message_at"),
                last_message_at: row.get("last_message_at"),
                latest_status: row.get("latest_status"),
                latest_message_id: row.get("latest_message_id"),
            });
        }
        Ok(page)
    }

    /// Traffic counters over three nested windows plus the first and last
    /// message inside the widest one, tenant-scoped (RLS).
    ///
    /// All three windows are counted in a single pass with `FILTER`
    /// predicates, and only the widest window is scanned. The column list
    /// is generated from one table of counters so a window and its
    /// counters cannot drift apart; nothing in it comes from a caller.
    pub async fn message_volume(
        &self,
        server_id: Id,
        windows: camelmailer_core::VolumeWindows,
    ) -> Result<camelmailer_core::MessageVolume, sqlx::Error> {
        /// Every counter, as a predicate evaluated within each window.
        const COUNTERS: [(&str, &str); 7] = [
            ("total", "TRUE"),
            ("outgoing", "scope = 'outgoing'"),
            ("incoming", "scope = 'incoming'"),
            ("sent", "status = 'Sent'"),
            ("held", "status = 'Held'"),
            ("failed", "status IN ('HardFail', 'SoftFail')"),
            ("bounced", "status = 'Bounced'"),
        ];
        /// The windows, narrowest first, with the bind parameter holding
        /// each one's start.
        const WINDOWS: [(&str, &str); 3] = [("day", "$1"), ("week", "$2"), ("month", "$3")];

        let columns = WINDOWS
            .iter()
            .flat_map(|(window, param)| {
                COUNTERS.iter().map(move |(counter, predicate)| {
                    format!(
                        "count(*) FILTER (WHERE created_at >= {param} AND {predicate}) \
                         AS {window}_{counter}"
                    )
                })
            })
            .collect::<Vec<_>>()
            .join(",\n                 ");
        let sql = format!(
            "SELECT {columns},
                 min(created_at) AS first_message_at,
                 max(created_at) AS last_message_at
             FROM messages
             WHERE created_at >= $3"
        );

        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let row = sqlx::query(&sql)
            .bind(windows.day)
            .bind(windows.week)
            .bind(windows.month)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;

        let counters = |window: &str| camelmailer_core::VolumeCounters {
            total: row.get(format!("{window}_total").as_str()),
            outgoing: row.get(format!("{window}_outgoing").as_str()),
            incoming: row.get(format!("{window}_incoming").as_str()),
            sent: row.get(format!("{window}_sent").as_str()),
            held: row.get(format!("{window}_held").as_str()),
            failed: row.get(format!("{window}_failed").as_str()),
            bounced: row.get(format!("{window}_bounced").as_str()),
        };
        Ok(camelmailer_core::MessageVolume {
            day: counters("day"),
            week: counters("week"),
            month: counters("month"),
            first_message_at: row.get("first_message_at"),
            last_message_at: row.get("last_message_at"),
        })
    }

    /// Tags used by the tenant's messages since `since`, with counts,
    /// most used first. RLS scopes the rows to the tenant context.
    pub async fn tag_counts(
        &self,
        server_id: Id,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<camelmailer_core::TagCount>, sqlx::Error> {
        let mut tx = self.store.pool.begin().await?;
        set_tenant_context(&mut tx, server_id).await?;
        let rows = sqlx::query(
            "SELECT tag, count(*) AS c FROM messages
             WHERE tag IS NOT NULL AND created_at >= $1
             GROUP BY tag ORDER BY c DESC, tag ASC",
        )
        .bind(since)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows
            .iter()
            .map(|row| camelmailer_core::TagCount {
                tag: row.get("tag"),
                count: row.get("c"),
            })
            .collect())
    }

    /// Pending outbound queue depth per destination domain. Reads the
    /// cross-tenant `queued_messages` work list with an explicit
    /// `server_id` filter (the table is deliberately not RLS-protected).
    pub async fn delivery_stats(
        &self,
        server_id: Id,
    ) -> Result<camelmailer_core::DeliveryStats, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT domain, count(*) AS c FROM queued_messages
             WHERE server_id = $1 GROUP BY domain ORDER BY domain",
        )
        .bind(server_id as i64)
        .fetch_all(&self.store.pool)
        .await?;
        let domains: Vec<camelmailer_core::QueuedDomain> = rows
            .iter()
            .map(|row| camelmailer_core::QueuedDomain {
                domain: row.get("domain"),
                count: row.get("c"),
            })
            .collect();
        let queued = domains.iter().map(|d| d.count).sum();
        Ok(camelmailer_core::DeliveryStats { queued, domains })
    }
}

fn message_record_from_row(row: &PgRow) -> MessageRecord {
    MessageRecord {
        id: row.get("id"),
        token: row.get("token"),
        server_id: row.get::<i64, _>("server_id") as Id,
        scope: row.get("scope"),
        rcpt_to: row.get("rcpt_to"),
        mail_from: row.get("mail_from"),
        subject: row.get("subject"),
        message_id_header: row.get("message_id_header"),
        tag: row.get("tag"),
        status: row.get("status"),
        bounce: row.get("bounce"),
        bounce_for_id: row.get("bounce_for_id"),
        bounce_correlated_at: row.get("bounce_correlated_at"),
        bounce_category: row.get("bounce_category"),
        spam_status: row.get("spam_status"),
        spam_score: row.get("spam_score"),
        held: row.get("held"),
        threat: row.get("threat"),
        size: row.get("size"),
        metadata: row.get("metadata"),
        stream_id: row.get::<Option<i64>, _>("stream_id").map(|id| id as Id),
        campaign_id: row.get::<Option<i64>, _>("campaign_id").map(|id| id as Id),
        bypassed: row.get("bypassed"),
        created_at: row.get("created_at"),
        raw_message: row.get("raw_message"),
    }
}

fn message_stream_from_row(row: &PgRow) -> camelmailer_core::MessageStream {
    camelmailer_core::MessageStream {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        server_id: row.get::<i64, _>("server_id") as Id,
        name: row.get("name"),
        permalink: row.get("permalink"),
        stream_type: row.get("stream_type"),
        archived: row.get("archived"),
        ip_pool_id: row.get::<Option<i64>, _>("ip_pool_id").map(|id| id as Id),
    }
}

fn template_from_row(row: &PgRow) -> camelmailer_core::Template {
    camelmailer_core::Template {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        server_id: row.get::<i64, _>("server_id") as Id,
        name: row.get("name"),
        permalink: row.get("permalink"),
        subject: row.get("subject"),
        html_body: row.get("html_body"),
        text_body: row.get("text_body"),
        archived: row.get("archived"),
        layout_id: row.get::<Option<i64>, _>("layout_id").map(|id| id as Id),
    }
}

fn layout_from_row(row: &PgRow) -> camelmailer_core::Layout {
    camelmailer_core::Layout {
        id: row.get::<i64, _>("id") as Id,
        uuid: row.get("uuid"),
        server_id: row.get::<i64, _>("server_id") as Id,
        name: row.get("name"),
        permalink: row.get("permalink"),
        html_wrapper: row.get("html_wrapper"),
        text_wrapper: row.get("text_wrapper"),
    }
}

fn delivery_record_from_row(row: &PgRow) -> DeliveryRecord {
    DeliveryRecord {
        id: row.get("id"),
        status: row.get("status"),
        details: row.get("details"),
        output: row.get("output"),
        sent_with_ssl: row.get("sent_with_ssl"),
        created_at: row.get("created_at"),
    }
}

fn activity_event_from_row(row: &PgRow) -> ActivityEvent {
    ActivityEvent {
        ip_address: row.get("ip_address"),
        user_agent: row.get("user_agent"),
        url: row.get("url"),
        created_at: row.get("created_at"),
    }
}

impl MessageSink for PgMessageSink {
    fn queue_message(&self, message: QueuedMessage) {
        let result = self.store.wait(self.insert_message(&message));
        if let Err(error) = result {
            tracing::error!(
                %error,
                server_id = message.server_id,
                rcpt_to = %message.rcpt_to,
                "failed to store accepted message"
            );
        }
    }

    fn queue_messages(
        &self,
        messages: Vec<QueuedMessage>,
        idempotency: Option<IdempotencyRequest>,
        allowance: camelmailer_core::SendAllowance,
    ) -> QueueMessagesOutcome {
        let Some(server_id) = messages.first().map(|message| message.server_id) else {
            return QueueMessagesOutcome::Stored;
        };
        // Completed submissions do not consume quota. Check the durable result
        // before refusing an over-quota request, even on a new SMTP connection.
        if !allowance.allows(
            messages
                .iter()
                .filter(|m| m.scope == MessageScope::Outgoing)
                .count() as i64,
        ) {
            if let Some(request) = &idempotency {
                match self
                    .store
                    .wait(camelmailer_core::ServerStore::idempotency_lookup(
                        &self.store,
                        server_id,
                        request,
                    )) {
                    Ok(IdempotencyLookup::Replay(_)) => return QueueMessagesOutcome::Replayed,
                    Ok(IdempotencyLookup::Conflict) => return QueueMessagesOutcome::Conflict,
                    Ok(IdempotencyLookup::New) => {}
                    Err(error) => return QueueMessagesOutcome::Failed(error.to_string()),
                }
            }
            return QueueMessagesOutcome::LimitExceeded(allowance.rejection_message());
        }
        let plan = vec![SendPlanItem::Messages(
            messages.into_iter().map(Into::into).collect(),
        )];
        match self
            .store
            .wait(camelmailer_core::ServerStore::store_send_operation(
                &self.store,
                server_id,
                plan,
                idempotency,
            )) {
            Ok(StoreSendOutcome::Stored(_)) => QueueMessagesOutcome::Stored,
            Ok(StoreSendOutcome::Replayed(_)) => QueueMessagesOutcome::Replayed,
            Ok(StoreSendOutcome::Conflict) => QueueMessagesOutcome::Conflict,
            Err(error) => QueueMessagesOutcome::Failed(error.to_string()),
        }
    }
}
