//! Integration tests against a real PostgreSQL server.
//!
//! Set `CAMELMAILER_TEST_DATABASE_URL` (a role with CREATEDB, e.g.
//! `postgres://camelmailer:camelmailer@127.0.0.1:5433/camelmailer_test`) to
//! run these; they are skipped otherwise. Each test creates its own
//! throwaway database and runs the embedded migrations, so tests run in
//! parallel without interfering.

use camelmailer_core::{
    AdminStore, CredentialType, DomainOwner, HeldDeletion, HoldCancellation, IdempotencyRequest,
    ImportClick, ImportDelivery, ImportEvent, ImportMessage, MessageFilter, MessageScope,
    NewOrgEmailDomain, NewOrgSsoConnection, NewOrganization, NewRoute, NewServer, NewWebhook,
    OrgSsoConnectionUpdate, OrgSsoStore, OutboundRelease, OutboundRetry, QueuedMessage, Role,
    RouteMode, SendPlanItem, ServerMode, ServerStore, SsoKind, Store, StoreSendOutcome,
    TrackingStore, TrackingTarget,
};
use camelmailer_db::{PgMessageSink, PgStore};
use sqlx::{PgPool, Postgres, Row};

fn base_url() -> Option<String> {
    std::env::var("CAMELMAILER_TEST_DATABASE_URL").ok()
}

macro_rules! require_db {
    () => {
        match base_url() {
            Some(url) => url,
            None => {
                eprintln!("skipping: CAMELMAILER_TEST_DATABASE_URL is not set");
                return;
            }
        }
    };
}

mod support {
    pub mod test_database;
}
use support::test_database::{now_secs, TestDatabase};

/// Create a throwaway database with `max_connections` pool connections. The
/// returned guard drops the database; keep it alive for the whole test.
async fn test_pool_with_connections(base: &str, max_connections: u32) -> (TestDatabase, PgPool) {
    TestDatabase::create(base, max_connections).await
}

async fn test_pool(base: &str) -> (TestDatabase, PgPool) {
    test_pool_with_connections(base, 2).await
}

const WEBHOOK_INSERT_BARRIER_CLASS: i32 = 61_703;
const WEBHOOK_INSERT_BARRIER_KEY: i32 = 7;

async fn install_webhook_insert_barrier(pool: &PgPool) -> sqlx::pool::PoolConnection<Postgres> {
    sqlx::query(
        "CREATE FUNCTION pause_webhook_request_insert() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_advisory_xact_lock(61703, 7);
             RETURN NEW;
         END
         $$",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER pause_webhook_request_insert
         BEFORE INSERT ON webhook_requests
         FOR EACH ROW EXECUTE FUNCTION pause_webhook_request_insert()",
    )
    .execute(pool)
    .await
    .unwrap();

    let mut connection = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1, $2)")
        .bind(WEBHOOK_INSERT_BARRIER_CLASS)
        .bind(WEBHOOK_INSERT_BARRIER_KEY)
        .execute(&mut *connection)
        .await
        .unwrap();
    connection
}

async fn wait_for_locked_query(pool: &PgPool, query_prefix: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                     SELECT 1
                     FROM pg_stat_activity
                     WHERE datname = current_database()
                       AND query LIKE $1
                       AND wait_event_type = 'Lock'
                 )",
            )
            .bind(format!("{query_prefix}%"))
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("query did not reach lock barrier: {query_prefix}"));
}

async fn release_webhook_insert_barrier(connection: &mut sqlx::pool::PoolConnection<Postgres>) {
    let released: bool = sqlx::query_scalar("SELECT pg_advisory_unlock($1, $2)")
        .bind(WEBHOOK_INSERT_BARRIER_CLASS)
        .bind(WEBHOOK_INSERT_BARRIER_KEY)
        .fetch_one(&mut **connection)
        .await
        .unwrap();
    assert!(released);
}

struct PgFixtures {
    store: PgStore,
    organization: camelmailer_core::Organization,
    server: camelmailer_core::Server,
}

async fn fixtures(pool: PgPool) -> PgFixtures {
    let store = PgStore::new(pool);
    let organization = store
        .create_organization(NewOrganization {
            name: "Example Org".into(),
            permalink: "example-org".into(),
        })
        .await
        .unwrap();
    let server = store
        .create_server(NewServer {
            organization_id: organization.id,
            name: "Example Server".into(),
            permalink: "example-server".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    PgFixtures {
        store,
        organization,
        server,
    }
}

fn message_for(server_id: camelmailer_core::Id, rcpt_to: &str) -> QueuedMessage {
    QueuedMessage {
        server_id,
        rcpt_to: rcpt_to.into(),
        mail_from: "sender@example.com".into(),
        raw_message: b"Subject: Test\r\n\r\nBody\r\n".to_vec(),
        received_with_ssl: false,
        scope: MessageScope::Incoming,
        bounce: false,
        domain_id: None,
        credential_id: None,
        route_id: None,
        tag: None,
        metadata: None,
        stream_id: None,
    }
}

fn idempotency_request(
    key: &str,
    request: &str,
    expires_at: chrono::DateTime<chrono::Utc>,
) -> IdempotencyRequest {
    IdempotencyRequest {
        key_hash: camelmailer_core::hashing::sha256_hex(key.as_bytes()),
        request_hash: camelmailer_core::hashing::sha256_hex(request.as_bytes()),
        operation: "messages.send".into(),
        expires_at,
    }
}

// ------------------------------------------------------------ RLS isolation

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idempotent_send_replays_atomically_in_postgres() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let messages = || {
        vec![
            QueuedMessage {
                scope: MessageScope::Outgoing,
                ..message_for(f.server.id, "a@dest.example")
            }
            .into(),
            QueuedMessage {
                scope: MessageScope::Outgoing,
                ..message_for(f.server.id, "b@dest.example")
            }
            .into(),
        ]
    };
    let request = idempotency_request(
        "welcome/user-42",
        "normalized-request",
        chrono::Utc::now() + chrono::Duration::hours(24),
    );

    let first = f
        .store
        .store_send_operation(
            f.server.id,
            vec![SendPlanItem::Messages(messages())],
            Some(request.clone()),
        )
        .await
        .unwrap();
    let second = f
        .store
        .store_send_operation(
            f.server.id,
            vec![SendPlanItem::Messages(messages())],
            Some(request),
        )
        .await
        .unwrap();

    let StoreSendOutcome::Stored(first) = first else {
        panic!("first send was not stored");
    };
    let StoreSendOutcome::Replayed(second) = second else {
        panic!("second send was not replayed");
    };
    assert_eq!(first, second);
    assert_eq!(
        f.store
            .messages(f.server.id, &MessageFilter::default())
            .await
            .unwrap()
            .len(),
        2
    );
    let queued: i64 = sqlx::query("SELECT count(*) AS c FROM queued_messages")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("c");
    assert_eq!(queued, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_postgres_sends_with_one_key_create_one_recipient_set() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let request = idempotency_request(
        "concurrent/send-1",
        "normalized-request",
        chrono::Utc::now() + chrono::Duration::hours(24),
    );
    let plan = || {
        vec![SendPlanItem::Messages(vec![QueuedMessage {
            scope: MessageScope::Outgoing,
            ..message_for(f.server.id, "a@dest.example")
        }
        .into()])]
    };

    let first = f
        .store
        .store_send_operation(f.server.id, plan(), Some(request.clone()));
    let second = f
        .store
        .store_send_operation(f.server.id, plan(), Some(request));
    let (first, second) = tokio::join!(first, second);
    let first = first.unwrap();
    let second = second.unwrap();
    assert!(matches!(
        (&first, &second),
        (StoreSendOutcome::Stored(_), StoreSendOutcome::Replayed(_))
            | (StoreSendOutcome::Replayed(_), StoreSendOutcome::Stored(_))
    ));
    let first_response = match first {
        StoreSendOutcome::Stored(response) | StoreSendOutcome::Replayed(response) => response,
        StoreSendOutcome::Conflict => unreachable!(),
    };
    let second_response = match second {
        StoreSendOutcome::Stored(response) | StoreSendOutcome::Replayed(response) => response,
        StoreSendOutcome::Conflict => unreachable!(),
    };
    assert_eq!(first_response, second_response);

    assert_eq!(
        f.store
            .messages(f.server.id, &MessageFilter::default())
            .await
            .unwrap()
            .len(),
        1
    );
    let queued: i64 = sqlx::query("SELECT count(*) AS c FROM queued_messages")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("c");
    assert_eq!(queued, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_payload_conflicts_and_expired_key_can_be_reused() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let plan = || {
        vec![SendPlanItem::Messages(vec![QueuedMessage {
            scope: MessageScope::Outgoing,
            ..message_for(f.server.id, "a@dest.example")
        }
        .into()])]
    };
    let expired = idempotency_request(
        "receipt/order-7",
        "original",
        chrono::Utc::now() - chrono::Duration::seconds(1),
    );
    assert!(matches!(
        f.store
            .store_send_operation(f.server.id, plan(), Some(expired))
            .await
            .unwrap(),
        StoreSendOutcome::Stored(_)
    ));

    let fresh = idempotency_request(
        "receipt/order-7",
        "new-after-expiry",
        chrono::Utc::now() + chrono::Duration::hours(24),
    );
    assert!(matches!(
        f.store
            .store_send_operation(f.server.id, plan(), Some(fresh.clone()))
            .await
            .unwrap(),
        StoreSendOutcome::Stored(_)
    ));

    let changed = IdempotencyRequest {
        request_hash: camelmailer_core::hashing::sha256_hex(b"changed-again"),
        ..fresh
    };
    assert!(matches!(
        f.store
            .store_send_operation(f.server.id, plan(), Some(changed))
            .await
            .unwrap(),
        StoreSendOutcome::Conflict
    ));
    assert_eq!(
        f.store
            .messages(f.server.id, &MessageFilter::default())
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rls_scopes_reads_to_the_tenant_context() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let other_server = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();

    let sink = PgMessageSink::new(f.store.clone());
    sink.insert_message(&message_for(f.server.id, "a@tenant-a.example"))
        .await
        .unwrap();
    sink.insert_message(&message_for(other_server.id, "b@tenant-b.example"))
        .await
        .unwrap();

    // messages_for_server issues `SELECT * FROM messages` with no WHERE
    // clause — the visible rows are scoped purely by the RLS policy.
    let tenant_a = sink.messages_for_server(f.server.id).await.unwrap();
    assert_eq!(tenant_a.len(), 1);
    assert_eq!(tenant_a[0].rcpt_to, "a@tenant-a.example");

    let tenant_b = sink.messages_for_server(other_server.id).await.unwrap();
    assert_eq!(tenant_b.len(), 1);
    assert_eq!(tenant_b[0].rcpt_to, "b@tenant-b.example");

    let (loaded, token) = sink
        .message_with_server_token(f.server.id, tenant_a[0].id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.id, tenant_a[0].id);
    assert_eq!(token, f.server.token);
    assert!(sink
        .message_with_server_token(other_server.id, tenant_a[0].id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rls_hides_all_rows_without_a_tenant_context() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    sink.insert_message(&message_for(f.server.id, "a@tenant-a.example"))
        .await
        .unwrap();

    // A plain connection without the tenant context set sees nothing —
    // FORCE ROW LEVEL SECURITY applies even to the table owner.
    let count: i64 = sqlx::query("SELECT count(*) AS c FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("c");
    assert_eq!(count, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rls_rejects_writes_for_a_foreign_tenant() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other_server = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();

    // Try to insert a row for server A while the transaction's tenant
    // context is server B — the WITH CHECK clause must reject it.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(other_server.id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let result = sqlx::query(
        "INSERT INTO messages (server_id, token, scope, rcpt_to, mail_from, raw_message)
         VALUES ($1, 'tok', 'incoming', 'x@example.com', 'y@example.com', ''::bytea)",
    )
    .bind(f.server.id as i64)
    .execute(&mut *tx)
    .await;
    let error = result.expect_err("cross-tenant insert must be rejected");
    assert!(
        error.to_string().contains("row-level security"),
        "unexpected error: {error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rls_confines_bulk_updates_and_deletes_to_the_tenant() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other_server = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();

    let sink = PgMessageSink::new(f.store.clone());
    sink.insert_message(&message_for(f.server.id, "a@tenant-a.example"))
        .await
        .unwrap();
    sink.insert_message(&message_for(other_server.id, "b@tenant-b.example"))
        .await
        .unwrap();

    // An unfiltered UPDATE under tenant A's context must only touch A's rows.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(f.server.id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let updated = sqlx::query("UPDATE messages SET mail_from = 'rewritten@example.com'")
        .execute(&mut *tx)
        .await
        .unwrap()
        .rows_affected();
    tx.commit().await.unwrap();
    assert_eq!(updated, 1);

    let tenant_b = sink.messages_for_server(other_server.id).await.unwrap();
    assert_eq!(tenant_b[0].mail_from, "sender@example.com");

    // Same for an unfiltered DELETE.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(f.server.id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let deleted = sqlx::query("DELETE FROM messages")
        .execute(&mut *tx)
        .await
        .unwrap()
        .rows_affected();
    tx.commit().await.unwrap();
    assert_eq!(deleted, 1);
    assert_eq!(
        sink.messages_for_server(other_server.id)
            .await
            .unwrap()
            .len(),
        1
    );
}

// -------------------------------------------------- Store (SMTP lookups)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_finds_smtp_credentials_servers_and_routes() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let credential = f
        .store
        .create_credential(f.server.id, CredentialType::Smtp, "secret-key")
        .await
        .unwrap();
    let domain = f
        .store
        .create_domain(DomainOwner::Server(f.server.id), "example.com", true, None)
        .await
        .unwrap();
    let route = f
        .store
        .create_route(f.server.id, Some(domain.id), "info", RouteMode::Endpoint)
        .await
        .unwrap();

    // sync Store trait, as used by the SMTP session
    let found = f.store.find_smtp_credential_by_key("secret-key").unwrap();
    assert_eq!(found.id, credential.id);
    assert!(f.store.find_smtp_credential_by_key("wrong").is_none());

    let found = f.store.find_server_by_token(&f.server.token).unwrap();
    assert_eq!(found.id, f.server.id);

    let resolved = f.store.find_route_by_token(&route.token).unwrap();
    assert_eq!(resolved.route.id, route.id);
    assert_eq!(resolved.domain_name, "example.com");
    assert_eq!(resolved.server.id, f.server.id);

    let resolved = f
        .store
        .find_route_by_name_and_domain("info", "example.com")
        .unwrap();
    assert_eq!(resolved.route.id, route.id);
    assert!(f
        .store
        .find_route_by_name_and_domain("info", "wrong.com")
        .is_none());

    let found = f
        .store
        .find_server_by_permalinks(&f.organization.permalink, &f.server.permalink)
        .unwrap();
    assert_eq!(found.id, f.server.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_matches_ip_credentials_by_longest_prefix() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let wide = f
        .store
        .create_credential(f.server.id, CredentialType::SmtpIp, "1.0.0.0/8")
        .await
        .unwrap();
    let narrow = f
        .store
        .create_credential(f.server.id, CredentialType::SmtpIp, "1.2.3.0/24")
        .await
        .unwrap();

    let found = f
        .store
        .find_ip_credential("1.2.3.4".parse().unwrap())
        .unwrap();
    assert_eq!(found.id, narrow.id);
    let found = f
        .store
        .find_ip_credential("1.9.9.9".parse().unwrap())
        .unwrap();
    assert_eq!(found.id, wide.id);
    assert!(f
        .store
        .find_ip_credential("9.9.9.9".parse().unwrap())
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_authenticates_from_domains_only_when_verified() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let verified = f
        .store
        .create_domain(DomainOwner::Server(f.server.id), "example.com", true, None)
        .await
        .unwrap();
    f.store
        .create_domain(
            DomainOwner::Server(f.server.id),
            "unverified.net",
            false,
            None,
        )
        .await
        .unwrap();
    let org_domain = f
        .store
        .create_domain(
            DomainOwner::Organization(f.organization.id),
            "org.example",
            true,
            None,
        )
        .await
        .unwrap();

    assert_eq!(
        f.store
            .find_authenticated_domain(f.server.id, &["test@example.com"]),
        Some(verified.id)
    );
    assert_eq!(
        f.store
            .find_authenticated_domain(f.server.id, &["Name <person@org.example>"]),
        Some(org_domain.id)
    );
    assert_eq!(
        f.store
            .find_authenticated_domain(f.server.id, &["test@unverified.net"]),
        None
    );
    assert_eq!(
        f.store
            .find_authenticated_domain(f.server.id, &["test@example.com", "x@unverified.net"]),
        None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn domains_store_dkim_keys_and_stable_verification_tokens() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let with_key = f
        .store
        .create_server_domain(f.server.id, "keyed.example", Some("PEM".into()))
        .await
        .unwrap();
    assert_eq!(with_key.dkim_private_key.as_deref(), Some("PEM"));
    assert!(!with_key.verification_token.is_empty());
    assert!(!with_key.verified);

    let without_key = f
        .store
        .create_server_domain(f.server.id, "plain.example", None)
        .await
        .unwrap();
    assert!(without_key.dkim_private_key.is_none());
    assert!(!without_key.verification_token.is_empty());
    assert_ne!(
        with_key.verification_token, without_key.verification_token,
        "tokens must be per-domain"
    );

    // the token and the key are stable across reads (by name and by id)
    let reread = f
        .store
        .domain_by_name(f.server.id, "keyed.example")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reread.verification_token, with_key.verification_token);
    assert_eq!(reread.dkim_private_key, with_key.dkim_private_key);
    let by_id = f.store.domain_by_id(with_key.id).await.unwrap().unwrap();
    assert_eq!(by_id.verification_token, with_key.verification_token);
    assert_eq!(by_id.dkim_private_key, with_key.dkim_private_key);

    // verifying does not touch the token or the key
    f.store
        .set_domain_verified(with_key.id, true)
        .await
        .unwrap();
    let verified = f.store.domain_by_id(with_key.id).await.unwrap().unwrap();
    assert!(verified.verified);
    assert_eq!(verified.verification_token, with_key.verification_token);
    assert_eq!(verified.dkim_private_key, with_key.dkim_private_key);

    let error = f
        .store
        .create_server_domain(f.server.id, "keyed.example", None)
        .await
        .expect_err("duplicate domain must conflict");
    assert!(matches!(error, camelmailer_core::StoreError::Conflict(_)));
}

// ------------------------------------------------------------- AdminStore

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_store_crud_and_conflicts() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    // duplicate permalink → Conflict
    let error = f
        .store
        .create_organization(NewOrganization {
            name: "Duplicate".into(),
            permalink: "example-org".into(),
        })
        .await
        .expect_err("duplicate permalink must conflict");
    assert!(matches!(error, camelmailer_core::StoreError::Conflict(_)));

    let organizations = f.store.list_organizations().await.unwrap();
    assert_eq!(organizations.len(), 1);

    let found = f
        .store
        .organization_by_permalink("example-org")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, f.organization.id);

    // suspend via update_server (also round-trips broadcast_physical_address)
    let mut server = f.server.clone();
    server.suspended = true;
    server.suspension_reason = Some("abuse".into());
    server.broadcast_physical_address = Some("Acme Inc, 1 Main St".into());
    f.store.update_server(server).await.unwrap();
    let reloaded = f
        .store
        .server_by_permalink(f.organization.id, "example-server")
        .await
        .unwrap()
        .unwrap();
    assert!(reloaded.suspended);
    assert_eq!(reloaded.suspension_reason.as_deref(), Some("abuse"));
    assert_eq!(
        reloaded.broadcast_physical_address.as_deref(),
        Some("Acme Inc, 1 Main St")
    );

    // deleting the organization cascades to servers
    assert!(f
        .store
        .delete_organization(f.organization.id)
        .await
        .unwrap());
    assert!(f
        .store
        .server_by_permalink(f.organization.id, "example-server")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_api_keys_validate_and_record_use() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;

    f.store
        .create_admin_api_key("ci", "test-admin-key")
        .await
        .unwrap();
    assert!(f.store.admin_api_key_valid("test-admin-key").await.unwrap());
    assert!(!f.store.admin_api_key_valid("wrong").await.unwrap());

    // The plaintext key is never persisted: the row stores its SHA-256 hash.
    let row = sqlx::query("SELECT key_hash, key_prefix, last_used_at FROM admin_api_keys")
        .fetch_one(&pool)
        .await
        .unwrap();
    let key_hash: String = row.get("key_hash");
    assert_eq!(
        key_hash,
        camelmailer_core::auth::hash_token("test-admin-key")
    );
    assert_ne!(key_hash, "test-admin-key");
    let key_prefix: String = row.get("key_prefix");
    assert_eq!(key_prefix, "test-a");
    let last_used: Option<chrono::DateTime<chrono::Utc>> = row.get("last_used_at");
    assert!(last_used.is_some());
}

// --------------------------------------------- end-to-end: SMTP → Postgres

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_smtp_session_stores_the_message_in_postgres() {
    use camelmailer_smtp::{Reply, Session, SessionConfig};
    use std::sync::Arc;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    f.store
        .create_domain(DomainOwner::Server(f.server.id), "example.com", true, None)
        .await
        .unwrap();
    let credential = f
        .store
        .create_credential(f.server.id, CredentialType::Smtp, "smtp-key")
        .await
        .unwrap();

    let store = Arc::new(f.store.clone());
    let sink = Arc::new(PgMessageSink::new(f.store.clone()));
    let config = SessionConfig {
        smtp_hostname: "postal.example.com".into(),
        tls_enabled: false,
        auth_requires_tls: true,
        max_message_size: 14,
        return_path_domain: "rp.postal.example.com".into(),
        custom_return_path_prefix: "psrp".into(),
        route_domain: "routes.postal.example.com".into(),
    };
    let mut session = Session::new(config, store, sink.clone(), Some("1.2.3.4".into()));

    // The blocking Store bridge must work from inside the runtime — this is
    // exactly how the tokio SMTP server drives the session.
    let auth = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(format!("\0XX\0{}", credential.key))
    };
    session.handle("HELO client.example.com");
    let reply = session.handle(&format!("AUTH PLAIN {auth}"));
    assert!(matches!(reply, Reply::Line(ref text) if text.starts_with("235 ")));
    session.handle("MAIL FROM: sender@example.com");
    let reply = session.handle("RCPT TO: someone@elsewhere.example");
    assert_eq!(reply, Reply::Line("250 OK".into()));
    session.handle("DATA");
    session.handle("From: sender@example.com");
    session.handle("Subject: E2E");
    session.handle("");
    session.handle("Hello from the Rust SMTP server.");
    session.handle("\r");
    let reply = session.handle(".\r");
    assert_eq!(reply, Reply::Line("250 OK".into()));

    let messages = sink.messages_for_server(f.server.id).await.unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].scope, "outgoing");
    assert_eq!(messages[0].rcpt_to, "someone@elsewhere.example");
    assert_eq!(messages[0].credential_id, Some(credential.id));
    assert!(String::from_utf8_lossy(&messages[0].raw_message).contains("Subject: E2E"));
}

// ------------------------------------------------- suppressions (RLS)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suppressions_are_tenant_isolated_by_rls() {
    use camelmailer_core::NewSuppression;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other_server = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();

    f.store
        .create_suppression(NewSuppression {
            server_id: f.server.id,
            suppression_type: "recipient".into(),
            address: "a@tenant-a.example".into(),
            reason: None,
            stream_id: None,
        })
        .await
        .unwrap();
    f.store
        .create_suppression(NewSuppression {
            server_id: other_server.id,
            suppression_type: "recipient".into(),
            address: "b@tenant-b.example".into(),
            reason: None,
            stream_id: None,
        })
        .await
        .unwrap();

    // duplicate within the tenant conflicts
    let error = f
        .store
        .create_suppression(NewSuppression {
            server_id: f.server.id,
            suppression_type: "recipient".into(),
            address: "a@tenant-a.example".into(),
            reason: None,
            stream_id: None,
        })
        .await
        .expect_err("duplicate suppression must conflict");
    assert!(matches!(error, camelmailer_core::StoreError::Conflict(_)));

    // each tenant sees only its own entries
    let tenant_a = f.store.list_suppressions(f.server.id).await.unwrap();
    assert_eq!(tenant_a.len(), 1);
    assert_eq!(tenant_a[0].address, "a@tenant-a.example");
    let tenant_b = f.store.list_suppressions(other_server.id).await.unwrap();
    assert_eq!(tenant_b.len(), 1);

    // without a tenant context the table appears empty (FORCE RLS)
    let count: i64 = sqlx::query("SELECT count(*) AS c FROM suppressions")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("c");
    assert_eq!(count, 0);

    // deleting from tenant A cannot touch tenant B's entry
    assert!(!f
        .store
        .delete_suppression(f.server.id, "b@tenant-b.example")
        .await
        .unwrap());
    assert!(f
        .store
        .delete_suppression(f.server.id, "a@tenant-a.example")
        .await
        .unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_scoped_suppressions_and_unsubscribe_tokens() {
    use camelmailer_core::{NewStream, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let stream = ServerStore::create_stream(
        &f.store,
        NewStream {
            server_id: f.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();

    // A stream-scoped unsubscribe token round-trips.
    let token = ServerStore::create_unsubscribe_token(
        &f.store,
        f.server.id,
        Some(stream.id),
        "r@dest.example",
    )
    .await
    .unwrap();
    assert_eq!(
        ServerStore::resolve_unsubscribe_token(&f.store, &token)
            .await
            .unwrap(),
        Some((f.server.id, Some(stream.id), "r@dest.example".to_string()))
    );
    assert_eq!(
        ServerStore::resolve_unsubscribe_token(&f.store, "nope")
            .await
            .unwrap(),
        None
    );

    // Recording is idempotent and creates the stream-scoped suppression.
    assert!(ServerStore::record_unsubscribe(&f.store, &token)
        .await
        .unwrap());
    assert!(ServerStore::record_unsubscribe(&f.store, &token)
        .await
        .unwrap());
    assert!(!ServerStore::record_unsubscribe(&f.store, "nope")
        .await
        .unwrap());

    // Blocks only the matching stream — not another stream, not server-wide.
    assert!(ServerStore::address_suppressed(
        &f.store,
        f.server.id,
        "r@dest.example",
        Some(stream.id)
    )
    .await
    .unwrap());
    assert!(
        !ServerStore::address_suppressed(&f.store, f.server.id, "r@dest.example", None)
            .await
            .unwrap()
    );
    let other_stream = f.server.default_stream_id;
    assert!(!ServerStore::address_suppressed(
        &f.store,
        f.server.id,
        "r@dest.example",
        other_stream
    )
    .await
    .unwrap());

    // A server-wide suppression blocks every stream (today's bounce behaviour).
    f.store
        .create_suppression(camelmailer_core::NewSuppression {
            server_id: f.server.id,
            suppression_type: "recipient".into(),
            address: "bounce@dest.example".into(),
            reason: None,
            stream_id: None,
        })
        .await
        .unwrap();
    assert!(ServerStore::address_suppressed(
        &f.store,
        f.server.id,
        "bounce@dest.example",
        Some(stream.id)
    )
    .await
    .unwrap());
    assert!(
        ServerStore::address_suppressed(&f.store, f.server.id, "bounce@dest.example", None)
            .await
            .unwrap()
    );

    // The idempotent record left exactly one suppression row.
    let list = f.store.list_suppressions(f.server.id).await.unwrap();
    let unsub: Vec<_> = list
        .iter()
        .filter(|s| s.suppression_type == "unsubscribe")
        .collect();
    assert_eq!(unsub.len(), 1);
    assert_eq!(unsub[0].stream_id, Some(stream.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_complaint_by_token_suppresses_and_opts_out() {
    use camelmailer_core::{NewStream, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let stream = ServerStore::create_stream(
        &f.store,
        NewStream {
            server_id: f.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();

    // Opt in on the broadcast stream, then a feedback-loop complaint arrives
    // carrying the recipient's unsubscribe token.
    ServerStore::upsert_subscription(
        &f.store,
        f.server.id,
        stream.id,
        "r@dest.example",
        "subscribed",
    )
    .await
    .unwrap();
    let token = ServerStore::create_unsubscribe_token(
        &f.store,
        f.server.id,
        Some(stream.id),
        "r@dest.example",
    )
    .await
    .unwrap();

    // A known token matches and is idempotent; an unknown token is a no-op.
    assert!(ServerStore::record_complaint_by_token(&f.store, &token)
        .await
        .unwrap());
    assert!(ServerStore::record_complaint_by_token(&f.store, &token)
        .await
        .unwrap());
    assert!(!ServerStore::record_complaint_by_token(&f.store, "nope")
        .await
        .unwrap());

    // The recipient is stream-suppressed as `complaint` and opted out.
    assert!(
        !ServerStore::is_subscribed(&f.store, f.server.id, stream.id, "r@dest.example")
            .await
            .unwrap()
    );
    assert!(ServerStore::address_suppressed(
        &f.store,
        f.server.id,
        "r@dest.example",
        Some(stream.id)
    )
    .await
    .unwrap());
    // Scoped to the broadcast stream only — not server-wide.
    assert!(
        !ServerStore::address_suppressed(&f.store, f.server.id, "r@dest.example", None)
            .await
            .unwrap()
    );

    // The idempotent record left exactly one `complaint` suppression row.
    let list = f.store.list_suppressions(f.server.id).await.unwrap();
    let complaints: Vec<_> = list
        .iter()
        .filter(|s| s.suppression_type == "complaint")
        .collect();
    assert_eq!(complaints.len(), 1);
    assert_eq!(complaints[0].stream_id, Some(stream.id));
    assert_eq!(
        complaints[0].reason.as_deref(),
        Some("Spam complaint (feedback loop)")
    );
}

// ------------------------------------------- subscriptions (phase 4, RLS)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscriptions_gate_broadcast_and_are_tenant_isolated() {
    use camelmailer_core::{NewStream, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let stream = ServerStore::create_stream(
        &f.store,
        NewStream {
            server_id: f.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();

    // upsert opt-in, then flip status in place (no duplicate).
    let created = ServerStore::upsert_subscription(
        &f.store,
        f.server.id,
        stream.id,
        "r@dest.example",
        "subscribed",
    )
    .await
    .unwrap();
    assert_eq!(created.status, "subscribed");
    assert!(created.created_at.is_some());
    assert!(
        ServerStore::is_subscribed(&f.store, f.server.id, stream.id, "r@dest.example")
            .await
            .unwrap()
    );

    let flipped = ServerStore::upsert_subscription(
        &f.store,
        f.server.id,
        stream.id,
        "r@dest.example",
        "unsubscribed",
    )
    .await
    .unwrap();
    assert_eq!(flipped.id, created.id);
    assert_eq!(flipped.status, "unsubscribed");
    assert!(
        !ServerStore::is_subscribed(&f.store, f.server.id, stream.id, "r@dest.example")
            .await
            .unwrap()
    );
    assert_eq!(
        ServerStore::list_subscriptions(&f.store, f.server.id, stream.id)
            .await
            .unwrap()
            .len(),
        1
    );

    // record_unsubscribe flips the subscription to unsubscribed and the gate
    // then reads closed.
    ServerStore::upsert_subscription(
        &f.store,
        f.server.id,
        stream.id,
        "r@dest.example",
        "subscribed",
    )
    .await
    .unwrap();
    assert!(
        ServerStore::is_subscribed(&f.store, f.server.id, stream.id, "r@dest.example")
            .await
            .unwrap()
    );
    let token = ServerStore::create_unsubscribe_token(
        &f.store,
        f.server.id,
        Some(stream.id),
        "r@dest.example",
    )
    .await
    .unwrap();
    assert!(ServerStore::record_unsubscribe(&f.store, &token)
        .await
        .unwrap());
    assert!(
        !ServerStore::is_subscribed(&f.store, f.server.id, stream.id, "r@dest.example")
            .await
            .unwrap()
    );

    // remove is a boolean; a second remove is a no-op.
    assert!(
        ServerStore::remove_subscription(&f.store, f.server.id, stream.id, "r@dest.example")
            .await
            .unwrap()
    );
    assert!(
        !ServerStore::remove_subscription(&f.store, f.server.id, stream.id, "r@dest.example")
            .await
            .unwrap()
    );

    // Tenant isolation: a second server sees none of the first's rows, even
    // with a raw (bypass-free) count.
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: camelmailer_core::ServerMode::Live,
        })
        .await
        .unwrap();
    ServerStore::upsert_subscription(
        &f.store,
        f.server.id,
        stream.id,
        "keep@dest.example",
        "subscribed",
    )
    .await
    .unwrap();
    assert_eq!(
        ServerStore::list_subscriptions(&f.store, other.id, stream.id)
            .await
            .unwrap()
            .len(),
        0
    );
}

// ------------------------------------------- message metadata (phase 3)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_index_subject_and_message_id_at_insert() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let sink = PgMessageSink::new(f.store.clone());

    let mut message = message_for(f.server.id, "user@example.net");
    message.raw_message =
        b"Subject: Quarterly Report\r\nMessage-ID: <q1@org.example>\r\n\r\nBody\r\n".to_vec();
    let id = sink.insert_message(&message).await.unwrap();

    let stored = sink.message_by_id(f.server.id, id).await.unwrap().unwrap();
    assert_eq!(stored.subject.as_deref(), Some("Quarterly Report"));
    assert_eq!(
        stored.message_id_header.as_deref(),
        Some("<q1@org.example>")
    );
    assert_eq!(stored.status, "Pending");
    assert_eq!(stored.spam_status, "NotChecked");
    assert_eq!(stored.size, message.raw_message.len() as i64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliveries_update_message_status_and_are_listed() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let sink = PgMessageSink::new(f.store.clone());
    let id = sink
        .insert_message(&message_for(f.server.id, "user@example.net"))
        .await
        .unwrap();

    sink.record_delivery(
        f.server.id,
        id,
        "SoftFail",
        "greylisted",
        "451 try later",
        false,
        None,
    )
    .await
    .unwrap();
    sink.record_delivery(f.server.id, id, "Sent", "accepted", "250 OK", true, None)
        .await
        .unwrap();

    let message = sink.message_by_id(f.server.id, id).await.unwrap().unwrap();
    assert_eq!(message.status, "Sent");
    assert!(!message.held);

    let deliveries = sink.deliveries_for_message(f.server.id, id).await.unwrap();
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0].status, "SoftFail");
    assert_eq!(deliveries[1].status, "Sent");
    assert_eq!(deliveries[1].output.as_deref(), Some("250 OK"));

    // Held marks the message held
    sink.record_delivery(f.server.id, id, "Held", "suppressed", "", false, None)
        .await
        .unwrap();
    let message = sink.message_by_id(f.server.id, id).await.unwrap().unwrap();
    assert_eq!(message.status, "Held");
    assert!(message.held);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spam_results_are_stored() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let sink = PgMessageSink::new(f.store.clone());
    let id = sink
        .insert_message(&message_for(f.server.id, "user@example.net"))
        .await
        .unwrap();
    sink.set_spam_result(f.server.id, id, "Spam", 7.5)
        .await
        .unwrap();
    let message = sink.message_by_id(f.server.id, id).await.unwrap().unwrap();
    assert_eq!(message.spam_status, "Spam");
    assert!((message.spam_score - 7.5).abs() < f64::EPSILON);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clicks_and_opens_are_recorded_per_message() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let sink = PgMessageSink::new(f.store.clone());
    let id = sink
        .insert_message(&message_for(f.server.id, "user@example.net"))
        .await
        .unwrap();

    let (link_id, link_token) = sink
        .create_link(f.server.id, id, "https://example.com/offer")
        .await
        .unwrap();
    assert_eq!(link_token.len(), 16);

    sink.record_link_click(f.server.id, link_id, "1.2.3.4", "TestUA/1.0")
        .await
        .unwrap();
    sink.record_link_click(f.server.id, link_id, "1.2.3.5", "TestUA/1.0")
        .await
        .unwrap();
    sink.record_load(f.server.id, id, "1.2.3.4", "TestUA/1.0")
        .await
        .unwrap();

    let (clicks, opens) = sink.activity_counts(f.server.id, id).await.unwrap();
    assert_eq!(clicks, 2);
    assert_eq!(opens, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_message_writes_a_completed_record_and_never_enqueues() {
    use camelmailer_core::{
        ImportClick, ImportDelivery, ImportEvent, ImportMessage, MessageScope, ServerStore,
    };

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());

    // Postgres timestamptz has microsecond precision; truncate the source
    // timestamp to microseconds so the round-tripped value compares exactly.
    // (Utc::now() carries nanoseconds on Linux but only microseconds on macOS,
    // so an untruncated comparison passes locally and fails in CI.)
    use chrono::SubsecRound;
    let at = (chrono::Utc::now() - chrono::Duration::days(10)).trunc_subsecs(6);
    let id = ServerStore::import_message(
        &f.store,
        ImportMessage {
            server_id: f.server.id,
            scope: MessageScope::Outgoing,
            mail_from: "sender@example.com".into(),
            rcpt_to: "user@example.net".into(),
            raw_message:
                b"Subject: Historical Import\r\nMessage-ID: <hist@org.example>\r\n\r\nBody\r\n"
                    .to_vec(),
            received_with_ssl: true,
            bounce: false,
            tag: Some("migrated".into()),
            domain_id: None,
            credential_id: None,
            created_at: at,
            deliveries: vec![ImportDelivery {
                status: "Sent".into(),
                details: Some("accepted".into()),
                output: Some("250 OK".into()),
                sent_with_ssl: true,
                created_at: at,
            }],
            opens: vec![ImportEvent {
                created_at: at,
                ip: Some("1.2.3.4".into()),
                user_agent: Some("UA/1.0".into()),
            }],
            clicks: vec![ImportClick {
                url: "https://example.com/offer".into(),
                created_at: at,
            }],
        },
    )
    .await
    .unwrap();

    // The message is stored with its delivery-derived status, indexed subject
    // and original timestamp.
    let stored = sink.message_by_id(f.server.id, id).await.unwrap().unwrap();
    assert_eq!(stored.status, "Sent");
    assert!(!stored.held);
    assert_eq!(stored.subject.as_deref(), Some("Historical Import"));
    assert_eq!(stored.created_at, at);

    // Its delivery, open and click all landed.
    let deliveries = sink.deliveries_for_message(f.server.id, id).await.unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "Sent");
    let (clicks, opens) = sink.activity_counts(f.server.id, id).await.unwrap();
    assert_eq!(clicks, 1);
    assert_eq!(opens, 1);

    // CRUCIAL: the import path never enqueues a delivery — no queue row exists
    // for this message (nothing will ever be sent).
    let queued: i64 =
        sqlx::query("SELECT count(*) AS c FROM queued_messages WHERE message_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("c");
    assert_eq!(queued, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_message_rejects_an_invalid_delivery_status() {
    use camelmailer_core::{ImportDelivery, ImportMessage, MessageScope, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());

    let at = chrono::Utc::now();
    let result = ServerStore::import_message(
        &f.store,
        ImportMessage {
            server_id: f.server.id,
            scope: MessageScope::Outgoing,
            mail_from: "sender@example.com".into(),
            rcpt_to: "user@example.net".into(),
            raw_message: b"Subject: X\r\n\r\nBody\r\n".to_vec(),
            received_with_ssl: false,
            bounce: false,
            tag: None,
            domain_id: None,
            credential_id: None,
            created_at: at,
            deliveries: vec![ImportDelivery {
                status: "Delivered".into(), // not one of the 5 allowed
                details: None,
                output: None,
                sent_with_ssl: false,
                created_at: at,
            }],
            opens: vec![],
            clicks: vec![],
        },
    )
    .await;
    assert!(result.is_err());

    // No message row was written (validation happens before the insert).
    let stored = sink.messages_for_server(f.server.id).await.unwrap();
    assert!(stored.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn campaign_stats_aggregate_over_attributed_messages() {
    use camelmailer_core::{NewCampaign, NewStream, NewSuppression, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let sink = PgMessageSink::new(f.store.clone());

    let stream = ServerStore::create_stream(
        &f.store,
        NewStream {
            server_id: f.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();

    // A suppression created BEFORE the campaign must not count towards its
    // unsubscribes (it predates the campaign's created_at).
    f.store
        .create_suppression(NewSuppression {
            server_id: f.server.id,
            suppression_type: "unsubscribe".into(),
            address: "old@dest.example".into(),
            reason: None,
            stream_id: Some(stream.id),
        })
        .await
        .unwrap();

    // Three messages attributed to the campaign, plus one unattributed message
    // that must never appear in the stats.
    let mut ids = Vec::new();
    for rcpt in ["a@dest.example", "b@dest.example", "c@dest.example"] {
        let mut message = message_for(f.server.id, rcpt);
        message.scope = MessageScope::Outgoing;
        message.stream_id = Some(stream.id);
        let sent = f.store.store_outgoing(message).await.unwrap();
        ids.push(sent.id);
    }
    let unattributed = message_for(f.server.id, "z@dest.example");
    sink.insert_message(&unattributed).await.unwrap();

    let campaign = f
        .store
        .create_campaign(NewCampaign {
            server_id: f.server.id,
            stream_id: stream.id,
            name: Some("Digest".into()),
            subject: Some("Hi".into()),
            from_address: Some("news@org.example".into()),
            html_body: Some("<p>x</p>".into()),
            text_body: None,
            total: 3,
            status: "sending".into(),
            scheduled_at: None,
        })
        .await
        .unwrap();
    f.store
        .set_campaign_progress(
            f.server.id,
            campaign.id,
            3,
            "sent",
            Some(chrono::Utc::now()),
        )
        .await
        .unwrap();
    for id in &ids {
        f.store
            .set_message_campaign(f.server.id, *id, campaign.id)
            .await
            .unwrap();
    }

    // message a: delivered + opened; message b: delivered + clicked;
    // message c: bounced (failed).
    sink.record_delivery(f.server.id, ids[0], "Sent", "ok", "250 OK", true, None)
        .await
        .unwrap();
    sink.record_delivery(f.server.id, ids[1], "Sent", "ok", "250 OK", true, None)
        .await
        .unwrap();
    sink.record_delivery(f.server.id, ids[2], "Bounced", "550", "", false, None)
        .await
        .unwrap();
    sink.record_load(f.server.id, ids[0], "1.2.3.4", "UA")
        .await
        .unwrap();
    let (link_id, _) = sink
        .create_link(f.server.id, ids[1], "https://example.com/o")
        .await
        .unwrap();
    sink.record_link_click(f.server.id, link_id, "1.2.3.4", "UA")
        .await
        .unwrap();

    // A stream-scoped unsubscribe created after the campaign counts; one on a
    // different stream does not.
    f.store
        .create_suppression(NewSuppression {
            server_id: f.server.id,
            suppression_type: "unsubscribe".into(),
            address: "new@dest.example".into(),
            reason: None,
            stream_id: Some(stream.id),
        })
        .await
        .unwrap();

    let stats = f
        .store
        .campaign_stats(f.server.id, campaign.id)
        .await
        .unwrap();
    assert_eq!(stats.total, 3);
    assert_eq!(stats.sent, 3);
    assert_eq!(stats.delivered, 2);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.opened, 1);
    assert_eq!(stats.clicked, 1);
    assert_eq!(stats.unsubscribed, 1);

    // Listing and lookup are tenant-scoped and newest-first.
    let list = f
        .store
        .list_campaigns(f.server.id, stream.id)
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, campaign.id);
    assert!(f
        .store
        .get_campaign(f.server.id, campaign.id)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn campaign_planning_lifecycle_and_scheduler_claim() {
    use camelmailer_core::{CampaignUpdate, NewCampaign, NewStream, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let stream = ServerStore::create_stream(
        &f.store,
        NewStream {
            server_id: f.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();

    // A draft (honors the provided status + no schedule).
    let draft = f
        .store
        .create_campaign(NewCampaign {
            server_id: f.server.id,
            stream_id: stream.id,
            name: Some("Draft".into()),
            subject: Some("Hi".into()),
            from_address: Some("news@org.example".into()),
            html_body: Some("<p>x</p>".into()),
            text_body: None,
            total: 0,
            status: "draft".into(),
            scheduled_at: None,
        })
        .await
        .unwrap();
    assert_eq!(draft.status, "draft");
    assert!(draft.scheduled_at.is_none());

    // A scheduled campaign, due in the past.
    let past = chrono::Utc::now() - chrono::Duration::minutes(5);
    let scheduled = f
        .store
        .create_campaign(NewCampaign {
            server_id: f.server.id,
            stream_id: stream.id,
            name: Some("Scheduled".into()),
            subject: Some("Hi".into()),
            from_address: Some("news@org.example".into()),
            html_body: Some("<p>x</p>".into()),
            text_body: None,
            total: 0,
            status: "scheduled".into(),
            scheduled_at: Some(past),
        })
        .await
        .unwrap();
    assert_eq!(scheduled.status, "scheduled");

    // Editing the draft: change the subject and give it a schedule.
    let later = chrono::Utc::now() + chrono::Duration::hours(1);
    let edited = f
        .store
        .update_campaign(
            f.server.id,
            draft.id,
            CampaignUpdate {
                subject: Some(Some("Edited".into())),
                scheduled_at: Some(Some(later)),
                status: Some("scheduled".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(edited.subject.as_deref(), Some("Edited"));
    assert_eq!(edited.status, "scheduled");
    assert!(edited.scheduled_at.is_some());

    // The server-level index returns both, newest first.
    let all = f.store.list_server_campaigns(f.server.id).await.unwrap();
    assert_eq!(all.len(), 2);

    // Claiming due campaigns: only the past-due `scheduled` one, exactly once.
    let claimed = f
        .store
        .claim_due_campaigns(f.server.id, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, scheduled.id);
    assert_eq!(claimed[0].status, "sending");
    // A second claim finds nothing (it is already `sending`).
    let again = f
        .store
        .claim_due_campaigns(f.server.id, chrono::Utc::now())
        .await
        .unwrap();
    assert!(again.is_empty());

    // Canceling the (future-scheduled) draft-turned-scheduled campaign: it is
    // then never claimed even once its time arrives.
    f.store
        .update_campaign(
            f.server.id,
            edited.id,
            CampaignUpdate {
                status: Some("canceled".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let far_future = chrono::Utc::now() + chrono::Duration::days(1);
    let due = f
        .store
        .claim_due_campaigns(f.server.id, far_future)
        .await
        .unwrap();
    assert!(due.is_empty());

    // list_all_servers is a cross-tenant read that includes this server.
    let servers = f.store.list_all_servers().await.unwrap();
    assert!(servers.iter().any(|s| s.id == f.server.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activity_tables_are_rls_protected() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    let id = sink
        .insert_message(&message_for(f.server.id, "user@example.net"))
        .await
        .unwrap();
    sink.record_delivery(f.server.id, id, "Sent", "ok", "250 OK", false, None)
        .await
        .unwrap();
    let (link_id, _) = sink
        .create_link(f.server.id, id, "https://example.com")
        .await
        .unwrap();
    sink.record_link_click(f.server.id, link_id, "1.1.1.1", "UA")
        .await
        .unwrap();
    sink.record_load(f.server.id, id, "1.1.1.1", "UA")
        .await
        .unwrap();

    // without a tenant context every activity table appears empty
    for table in ["deliveries", "links", "link_clicks", "loads"] {
        let count: i64 = sqlx::query(&format!("SELECT count(*) AS c FROM {table}"))
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("c");
        assert_eq!(count, 0, "{table} must be invisible without tenant context");
    }

    // a foreign tenant context sees nothing either
    let other_server = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    let deliveries = sink
        .deliveries_for_message(other_server.id, id)
        .await
        .unwrap();
    assert!(deliveries.is_empty());
}

// ------------------------------------------- server API tokens (P1)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_for_api_token_resolves_and_records_use() {
    use camelmailer_core::{CredentialType, NewCredential};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;

    let token = "server-api-token-abc123";
    f.store
        .create_credential_record(NewCredential {
            server_id: f.server.id,
            credential_type: CredentialType::Api,
            name: "api".into(),
            key: Some(token.into()),
        })
        .await
        .unwrap();

    // resolves to the owning server
    let resolved = f.store.server_for_api_token(token).await.unwrap().unwrap();
    assert_eq!(resolved.id, f.server.id);
    assert!(f
        .store
        .server_for_api_token("wrong")
        .await
        .unwrap()
        .is_none());

    // last_used_at was stamped
    use sqlx::Row;
    let last_used: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query("SELECT last_used_at FROM credentials WHERE key = $1")
            .bind(token)
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("last_used_at");
    assert!(last_used.is_some());

    // ... and surfaces on the trait-level credential listing
    let listed = f.store.list_credentials(f.server.id).await.unwrap();
    assert!(listed[0].last_used_at.is_some());

    // held credentials do not resolve
    sqlx::query("UPDATE credentials SET hold = true WHERE key = $1")
        .bind(token)
        .execute(&pool)
        .await
        .unwrap();
    assert!(f.store.server_for_api_token(token).await.unwrap().is_none());
}

// ------------------------------------------- message read APIs (P3)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_store_reads_are_filtered_and_tenant_scoped() {
    use camelmailer_core::{MessageFilter, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();

    // two outgoing messages for our server (distinct tags) + one for the other
    let mut welcome = message_for(f.server.id, "a@dest.example");
    welcome.scope = MessageScope::Outgoing;
    welcome.tag = Some("welcome".into());
    welcome.raw_message = b"Subject: Hello A\r\n\r\nBody\r\n".to_vec();
    let (welcome_id, _) = f
        .store
        .store_outgoing(welcome)
        .await
        .map(|m| (m.id, m.token))
        .unwrap();

    let mut promo = message_for(f.server.id, "b@dest.example");
    promo.scope = MessageScope::Outgoing;
    promo.tag = Some("promo".into());
    promo.raw_message = b"Subject: Hello B\r\n\r\nBody\r\n".to_vec();
    f.store.store_outgoing(promo).await.unwrap();

    let mut theirs = message_for(other.id, "c@dest.example");
    theirs.scope = MessageScope::Outgoing;
    f.store.store_outgoing(theirs).await.unwrap();

    // list is scoped to the tenant and newest-first
    let all = f
        .store
        .messages(f.server.id, &MessageFilter::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert!(all[0].id > all[1].id);

    // filter by tag
    let tagged = f
        .store
        .messages(
            f.server.id,
            &MessageFilter {
                tag: Some("promo".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(tagged.len(), 1);
    assert_eq!(tagged[0].rcpt_to, "b@dest.example");

    // ILIKE substring on subject
    let by_subject = f
        .store
        .messages(
            f.server.id,
            &MessageFilter {
                query: Some("hello a".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(by_subject.len(), 1);
    assert_eq!(by_subject[0].id, welcome_id);

    // a delivery + open + click recorded on our message are readable
    let sink = PgMessageSink::new(f.store.clone());
    sink.record_delivery(f.server.id, welcome_id, "Sent", "250 OK", "", true, None)
        .await
        .unwrap();
    sink.record_load(f.server.id, welcome_id, "1.2.3.4", "Mail")
        .await
        .unwrap();
    let (link_id, _) = sink
        .create_link(f.server.id, welcome_id, "https://example.com")
        .await
        .unwrap();
    sink.record_link_click(f.server.id, link_id, "1.2.3.4", "Mail")
        .await
        .unwrap();

    assert_eq!(
        f.store
            .deliveries(f.server.id, welcome_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        f.store.opens(f.server.id, welcome_id).await.unwrap().len(),
        1
    );
    let clicks = f.store.clicks(f.server.id, welcome_id).await.unwrap();
    assert_eq!(clicks.len(), 1);
    assert_eq!(clicks[0].url.as_deref(), Some("https://example.com"));

    // the other tenant sees none of it (RLS)
    assert!(f
        .store
        .message(other.id, welcome_id)
        .await
        .unwrap()
        .is_none());
    assert!(f
        .store
        .deliveries(other.id, welcome_id)
        .await
        .unwrap()
        .is_empty());
    assert!(f
        .store
        .opens(other.id, welcome_id)
        .await
        .unwrap()
        .is_empty());
    assert!(f
        .store
        .clicks(other.id, welcome_id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_store_stats_and_bounces_are_tenant_scoped() {
    use camelmailer_core::{MessageFilter, ServerStore, StatsFilter};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    let sink = PgMessageSink::new(f.store.clone());

    // two outgoing messages for our server: one Sent (with open + click),
    // one Bounced. Plus one message for the other tenant.
    let mut sent = message_for(f.server.id, "a@dest.example");
    sent.scope = MessageScope::Outgoing;
    let (sent_id, _) = f
        .store
        .store_outgoing(sent)
        .await
        .map(|m| (m.id, m.token))
        .unwrap();
    sink.record_delivery(f.server.id, sent_id, "Sent", "250 OK", "", true, None)
        .await
        .unwrap();
    sink.record_load(f.server.id, sent_id, "1.2.3.4", "Mail")
        .await
        .unwrap();
    let (link_id, _) = sink
        .create_link(f.server.id, sent_id, "https://example.com")
        .await
        .unwrap();
    sink.record_link_click(f.server.id, link_id, "1.2.3.4", "Mail")
        .await
        .unwrap();

    let mut bounced = message_for(f.server.id, "b@dest.example");
    bounced.scope = MessageScope::Outgoing;
    let (bounced_id, _) = f
        .store
        .store_outgoing(bounced)
        .await
        .map(|m| (m.id, m.token))
        .unwrap();
    sink.record_delivery(f.server.id, bounced_id, "Bounced", "550", "", false, None)
        .await
        .unwrap();

    let mut theirs = message_for(other.id, "c@dest.example");
    theirs.scope = MessageScope::Outgoing;
    f.store.store_outgoing(theirs).await.unwrap();

    // stats for our tenant
    let stats = f
        .store
        .message_stats(f.server.id, &StatsFilter::default())
        .await
        .unwrap();
    assert_eq!(stats.total, 2);
    assert_eq!(stats.outgoing, 2);
    assert_eq!(stats.sent, 1);
    assert_eq!(stats.bounced, 1);
    assert_eq!(stats.opens, 1);
    assert_eq!(stats.unique_opens, 1);
    assert_eq!(stats.clicks, 1);
    assert_eq!(stats.unique_clicks, 1);

    // bounces list contains only the bounced message
    let bounces = f
        .store
        .bounces(f.server.id, &MessageFilter::default())
        .await
        .unwrap();
    assert_eq!(bounces.len(), 1);
    assert_eq!(bounces[0].id, bounced_id);
    assert!(f
        .store
        .bounce(f.server.id, bounced_id)
        .await
        .unwrap()
        .is_some());
    assert!(f
        .store
        .bounce(f.server.id, sent_id)
        .await
        .unwrap()
        .is_none());

    // delivery stats read the queue (each store_outgoing enqueued one row)
    let queue = f.store.delivery_stats(f.server.id).await.unwrap();
    assert_eq!(queue.queued, 2);

    // the other tenant sees only its own data
    let their_stats = f
        .store
        .message_stats(other.id, &StatsFilter::default())
        .await
        .unwrap();
    assert_eq!(their_stats.total, 1);
    assert_eq!(their_stats.sent, 0);
    assert!(f
        .store
        .bounces(other.id, &MessageFilter::default())
        .await
        .unwrap()
        .is_empty());
    assert!(f
        .store
        .bounce(other.id, bounced_id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(f.store.delivery_stats(other.id).await.unwrap().queued, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_streams_default_crud_and_scoping() {
    use camelmailer_core::{MessageFilter, NewStream, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();

    // create_server backfilled a default transactional stream + pointer
    let streams = f.store.list_streams(f.server.id).await.unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].permalink, "outbound");
    assert_eq!(f.server.default_stream_id, Some(streams[0].id));

    // create a second stream, duplicate permalink rejected
    let broadcast = f
        .store
        .create_stream(NewStream {
            server_id: f.server.id,
            name: "Broadcasts".into(),
            permalink: "broadcasts".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        })
        .await
        .unwrap();
    assert!(f
        .store
        .create_stream(NewStream {
            server_id: f.server.id,
            name: "Dup".into(),
            permalink: "broadcasts".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        })
        .await
        .is_err());

    // send a message into the broadcast stream and filter by it
    let mut msg = message_for(f.server.id, "a@dest.example");
    msg.scope = MessageScope::Outgoing;
    msg.stream_id = Some(broadcast.id);
    let (msg_id, _) = f
        .store
        .store_outgoing(msg)
        .await
        .map(|m| (m.id, m.token))
        .unwrap();

    let in_stream = f
        .store
        .messages(
            f.server.id,
            &MessageFilter {
                stream_id: Some(broadcast.id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(in_stream.len(), 1);
    assert_eq!(in_stream[0].id, msg_id);
    assert_eq!(in_stream[0].stream_id, Some(broadcast.id));

    // archive via update_stream
    let archived = f
        .store
        .update_stream(camelmailer_core::MessageStream {
            archived: true,
            ..broadcast.clone()
        })
        .await
        .unwrap();
    assert!(archived.archived);
    assert!(
        f.store
            .stream_by_permalink(f.server.id, "broadcasts")
            .await
            .unwrap()
            .unwrap()
            .archived
    );

    // the other tenant sees only its own (default) stream
    let their_streams = f.store.list_streams(other.id).await.unwrap();
    assert_eq!(their_streams.len(), 1);
    assert_eq!(their_streams[0].permalink, "outbound");
    assert!(f
        .store
        .stream_by_permalink(other.id, "broadcasts")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ip_pool_address_family_and_pool_source_round_trip() {
    use camelmailer_core::{IpPool, NewIpAddress, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    // Without a pool the lookup without an address finds none.
    assert_eq!(
        ServerStore::pool_source_for(&f.store, f.server.id, None, None)
            .await
            .unwrap(),
        None
    );
    let ip_pool = f.store.create_ip_pool("dual", false).await.unwrap();
    assert_eq!(ip_pool.address_family, None);
    f.store
        .create_ip_address(NewIpAddress {
            ip_pool_id: ip_pool.id,
            ipv4: "198.51.100.1".into(),
            ipv6: Some("2001:db8::1".into()),
            hostname: "out1.example".into(),
            priority: 10,
        })
        .await
        .unwrap();
    f.store
        .set_server_ip_pool(f.server.id, Some(ip_pool.id))
        .await
        .unwrap();

    let source = ServerStore::pool_source_for(&f.store, f.server.id, None, Some("198.51.100.1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.address_family, None);
    assert_eq!(source.ipv6.as_deref(), Some("2001:db8::1"));

    f.store
        .update_ip_pool(IpPool {
            address_family: Some("ipv6_only".into()),
            ..ip_pool.clone()
        })
        .await
        .unwrap();
    let reread = f.store.ip_pool_by_id(ip_pool.id).await.unwrap().unwrap();
    assert_eq!(reread.address_family.as_deref(), Some("ipv6_only"));
    let source = ServerStore::pool_source_for(&f.store, f.server.id, None, Some("198.51.100.1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.address_family.as_deref(), Some("ipv6_only"));
    assert_eq!(
        ServerStore::pool_source_for(&f.store, f.server.id, None, Some("203.0.113.9"))
            .await
            .unwrap(),
        None
    );
    // Without an address: the server has a pool, and its family.
    assert_eq!(
        ServerStore::pool_source_for(&f.store, f.server.id, None, None)
            .await
            .unwrap(),
        Some(camelmailer_core::PoolSource {
            address_family: Some("ipv6_only".into()),
            ipv6: None,
        })
    );

    // The column only takes the known values.
    let invalid = f
        .store
        .update_ip_pool(IpPool {
            address_family: Some("ipv4_first".into()),
            ..ip_pool
        })
        .await;
    assert!(invalid.is_err());

    // A pool is created with its family in one write: a rejected family
    // leaves no pool behind.
    let created = f
        .store
        .create_ip_pool_with_family("v6", false, Some("dual_stack".into()))
        .await
        .unwrap();
    assert_eq!(created.address_family.as_deref(), Some("dual_stack"));
    let reread = f.store.ip_pool_by_id(created.id).await.unwrap().unwrap();
    assert_eq!(reread, created);
    let before = f.store.list_ip_pools().await.unwrap().len();
    assert!(f
        .store
        .create_ip_pool_with_family("bad", false, Some("ipv4_first".into()))
        .await
        .is_err());
    assert_eq!(f.store.list_ip_pools().await.unwrap().len(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_address_checks_are_replaced_and_pruned() {
    use camelmailer_core::SourceAddressCheck;
    use chrono::SubsecRound;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let now = chrono::Utc::now().trunc_subsecs(6);
    let check = |address: &str, origin: &str, status: &str| SourceAddressCheck {
        address: address.into(),
        family: if address.contains(':') {
            "ipv6"
        } else {
            "ipv4"
        }
        .into(),
        origin: origin.into(),
        status: status.into(),
        ptr: vec!["out.example.com".into()],
        detail: format!("{address} checked"),
        checked_by: "worker-1".into(),
        checked_at: now,
    };
    f.store
        .record_source_address_checks(
            &[
                check("198.51.100.1", "pool", "pass"),
                check("198.51.100.2", "pool", "pass"),
                check("2001:db8::9", "host", "no_ptr"),
            ],
            true,
        )
        .await
        .unwrap();
    let listed = f.store.list_source_address_checks().await.unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0], check("2001:db8::9", "host", "no_ptr"));

    // The status column only takes the known results.
    assert!(f
        .store
        .record_source_address_checks(&[check("198.51.100.3", "pool", "ok")], true)
        .await
        .is_err());
    assert_eq!(f.store.list_source_address_checks().await.unwrap().len(), 3);

    // A run that could not read every pool does not prune pool results.
    f.store
        .record_source_address_checks(&[check("2001:db8::9", "host", "no_ptr")], false)
        .await
        .unwrap();
    assert_eq!(f.store.list_source_address_checks().await.unwrap().len(), 3);

    let mut old_host = check("192.0.2.50", "host", "pass");
    old_host.checked_at = now - chrono::Duration::days(8);
    f.store
        .record_source_address_checks(
            &[
                check("198.51.100.1", "pool", "mismatch"),
                check("2001:db8::9", "host", "pass"),
                old_host,
            ],
            true,
        )
        .await
        .unwrap();
    let listed = f.store.list_source_address_checks().await.unwrap();
    let summary: Vec<(&str, &str)> = listed
        .iter()
        .map(|c| (c.address.as_str(), c.status.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![("198.51.100.1", "mismatch"), ("2001:db8::9", "pass")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_ip_pool_round_trips_and_resolves_source_ip() {
    use camelmailer_core::{NewIpAddress, NewStream, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    // Server's own pool (today's behaviour): lowest priority number wins.
    let server_pool = f.store.create_ip_pool("server", false).await.unwrap();
    f.store
        .create_ip_address(NewIpAddress {
            ip_pool_id: server_pool.id,
            ipv4: "10.0.0.9".into(),
            ipv6: None,
            hostname: "b.example".into(),
            priority: 5,
        })
        .await
        .unwrap();
    f.store
        .create_ip_address(NewIpAddress {
            ip_pool_id: server_pool.id,
            ipv4: "10.0.0.1".into(),
            ipv6: None,
            hostname: "a.example".into(),
            priority: 0,
        })
        .await
        .unwrap();
    f.store
        .set_server_ip_pool(f.server.id, Some(server_pool.id))
        .await
        .unwrap();

    // A separate broadcast pool for the stream to source from.
    let stream_pool = f.store.create_ip_pool("stream", false).await.unwrap();
    f.store
        .create_ip_address(NewIpAddress {
            ip_pool_id: stream_pool.id,
            ipv4: "10.0.0.2".into(),
            ipv6: None,
            hostname: "c.example".into(),
            priority: 0,
        })
        .await
        .unwrap();

    // create_stream with an ip_pool_id round-trips and persists.
    let with_pool = f
        .store
        .create_stream(NewStream {
            server_id: f.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: Some(stream_pool.id),
        })
        .await
        .unwrap();
    assert_eq!(with_pool.ip_pool_id, Some(stream_pool.id));
    assert_eq!(
        f.store
            .stream_by_permalink(f.server.id, "broadcast")
            .await
            .unwrap()
            .unwrap()
            .ip_pool_id,
        Some(stream_pool.id)
    );

    let without_pool = f
        .store
        .create_stream(NewStream {
            server_id: f.server.id,
            name: "Transactional".into(),
            permalink: "txn".into(),
            stream_type: "transactional".into(),
            ip_pool_id: None,
        })
        .await
        .unwrap();
    assert_eq!(without_pool.ip_pool_id, None);

    // The stream's own pool wins when set.
    assert_eq!(
        ServerStore::source_ip_for(&f.store, f.server.id, Some(with_pool.id))
            .await
            .unwrap(),
        Some("10.0.0.2".to_string())
    );
    // A stream without a pool falls back to the server pool exactly like the
    // legacy source_ip_for_server (which is IP-typed).
    assert_eq!(
        ServerStore::source_ip_for(&f.store, f.server.id, Some(without_pool.id))
            .await
            .unwrap(),
        Some("10.0.0.1".to_string())
    );
    assert_eq!(
        ServerStore::source_ip_for(&f.store, f.server.id, None)
            .await
            .unwrap(),
        Some("10.0.0.1".to_string())
    );
    assert_eq!(
        f.store.source_ip_for_server(f.server.id).await,
        Some("10.0.0.1".parse().unwrap())
    );

    // Clearing the server pool leaves no source when the stream has none.
    f.store.set_server_ip_pool(f.server.id, None).await.unwrap();
    assert_eq!(
        ServerStore::source_ip_for(&f.store, f.server.id, None)
            .await
            .unwrap(),
        None
    );
    // But the broadcast stream still resolves via its own pool.
    assert_eq!(
        ServerStore::source_ip_for(&f.store, f.server.id, Some(with_pool.id))
            .await
            .unwrap(),
        Some("10.0.0.2".to_string())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_bypass_retry_requeue_and_scope() {
    use camelmailer_core::{MessageFilter, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    let sink = PgMessageSink::new(f.store.clone());

    // an incoming message that has already been drained from the queue
    let incoming = message_for(f.server.id, "support@tenant-a.example");
    let id = sink.insert_message(&incoming).await.unwrap();
    sqlx::query("DELETE FROM queued_messages WHERE message_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    // and an outgoing message for the same server
    let mut outgoing = message_for(f.server.id, "x@dest.example");
    outgoing.scope = MessageScope::Outgoing;
    let out_id = sink.insert_message(&outgoing).await.unwrap();

    // inbound list carries only the incoming message
    let inbound = f
        .store
        .inbound_messages(f.server.id, &MessageFilter::default())
        .await
        .unwrap();
    assert_eq!(inbound.len(), 1);
    assert_eq!(inbound[0].id, id);

    // bypass re-queues it and flags it
    let bypassed = f
        .store
        .bypass_message(f.server.id, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bypassed.status, "Pending");
    assert!(bypassed.bypassed);
    let queued: i64 =
        sqlx::query("SELECT count(*) AS c FROM queued_messages WHERE message_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("c");
    assert_eq!(queued, 1);

    // retry on an outgoing message is rejected (scope guard)
    assert!(f
        .store
        .retry_message(f.server.id, out_id)
        .await
        .unwrap()
        .is_none());

    // the other tenant can neither see nor requeue server A's inbound message
    assert!(f
        .store
        .inbound_messages(other.id, &MessageFilter::default())
        .await
        .unwrap()
        .is_empty());
    assert!(f
        .store
        .inbound_message(other.id, id)
        .await
        .unwrap()
        .is_none());
    assert!(f
        .store
        .bypass_message(other.id, id)
        .await
        .unwrap()
        .is_none());
    // no extra queue row was created by the rejected cross-tenant bypass
    let queued: i64 =
        sqlx::query("SELECT count(*) AS c FROM queued_messages WHERE message_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("c");
    assert_eq!(queued, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dequeue_reclaims_stale_locks_but_not_fresh_ones() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    // A one-day stale window: a lock older than a day is abandoned.
    let queue = camelmailer_db::PgQueue::with_stale_lock_days(pool.clone(), 1);

    // Two queued messages (message_id carries no FK, so bare ids are fine).
    let stale = queue
        .enqueue(1001, f.server.id, "stale.example")
        .await
        .unwrap();
    let fresh = queue
        .enqueue(1002, f.server.id, "fresh.example")
        .await
        .unwrap();

    // Simulate a worker that crashed two days ago still "holding" `stale`,
    // and a healthy worker that just locked `fresh`.
    sqlx::query(
        "UPDATE queued_messages SET locked_by = 'dead', locked_at = now() - interval '2 days' \
         WHERE id = $1",
    )
    .bind(stale)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE queued_messages SET locked_by = 'alive', locked_at = now() WHERE id = $1")
        .bind(fresh)
        .execute(&pool)
        .await
        .unwrap();

    // The stale lock is reclaimed (re-dequeued to a live worker)...
    let reclaimed = queue
        .dequeue("reaper")
        .await
        .unwrap()
        .expect("stale lock should be reclaimed");
    assert_eq!(reclaimed.id, stale);
    assert_eq!(reclaimed.message_id, 1001);

    // ...but the freshly locked message is left untouched, so nothing else is
    // ready (the just-reclaimed row now carries a fresh lock too).
    assert!(queue.dequeue("reaper").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_in_seconds_reclaims_a_dead_workers_row_after_the_lease() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let queue = camelmailer_db::PgQueue::with_stale_lock_seconds(pool.clone(), 300);

    let expired = queue.enqueue(1001, f.server.id, "a.example").await.unwrap();
    let within = queue.enqueue(1002, f.server.id, "b.example").await.unwrap();
    sqlx::query(
        "UPDATE queued_messages SET locked_by = 'dead', locked_at = now() - interval '301 seconds' \
         WHERE id = $1",
    )
    .bind(expired)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE queued_messages SET locked_by = 'alive', locked_at = now() - interval '200 seconds' \
         WHERE id = $1",
    )
    .bind(within)
    .execute(&pool)
    .await
    .unwrap();

    let reclaimed = queue
        .dequeue("reaper")
        .await
        .unwrap()
        .expect("expired lease");
    assert_eq!(reclaimed.id, expired);
    assert!(queue.dequeue("reaper").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_below_ninety_seconds_is_raised_to_ninety() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    // A lease of 1 s would take rows from workers whose heartbeat is late.
    let queue = camelmailer_db::PgQueue::with_stale_lock_seconds(pool.clone(), 1);
    let id = queue.enqueue(1001, f.server.id, "a.example").await.unwrap();
    sqlx::query(
        "UPDATE queued_messages SET locked_by = 'slow', locked_at = now() - interval '60 seconds' \
         WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    assert!(queue.dequeue("reaper").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_heartbeat_keeps_a_live_workers_rows_and_only_its_own() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let queue = camelmailer_db::PgQueue::with_stale_lock_seconds(pool.clone(), 300);

    let mine = queue.enqueue(1001, f.server.id, "a.example").await.unwrap();
    let theirs = queue.enqueue(1002, f.server.id, "b.example").await.unwrap();
    let locked = queue.dequeue("worker-a").await.unwrap().unwrap();
    assert_eq!(locked.id, mine);
    sqlx::query(
        "UPDATE queued_messages SET locked_by = 'worker-b', locked_at = now() WHERE id = $1",
    )
    .bind(theirs)
    .execute(&pool)
    .await
    .unwrap();
    // Both locks are old enough to be taken over.
    sqlx::query("UPDATE queued_messages SET locked_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();

    // worker-a refreshes its row; naming a row it does not hold does nothing.
    assert_eq!(
        queue.heartbeat("worker-a", &[mine, theirs]).await.unwrap(),
        vec![mine]
    );
    assert!(queue.heartbeat("worker-a", &[]).await.unwrap().is_empty());

    // Only worker-b's row, which nobody refreshed, can be taken over.
    let reclaimed = queue
        .dequeue("reaper")
        .await
        .unwrap()
        .expect("unrefreshed row");
    assert_eq!(reclaimed.id, theirs);
    assert!(queue.dequeue("reaper").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_hands_rows_back_without_an_attempt() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let queue = camelmailer_db::PgQueue::with_stale_lock_seconds(pool.clone(), 300);

    let first = queue.enqueue(1001, f.server.id, "a.example").await.unwrap();
    let second = queue.enqueue(1002, f.server.id, "b.example").await.unwrap();
    let kept = queue.enqueue(1003, f.server.id, "c.example").await.unwrap();
    assert_eq!(queue.dequeue("stopping").await.unwrap().unwrap().id, first);
    assert_eq!(queue.dequeue("other").await.unwrap().unwrap().id, second);
    assert_eq!(queue.dequeue("stopping").await.unwrap().unwrap().id, kept);

    // Only the named row of the stopping worker goes back: not the other
    // worker's row, and not a row of its own it did not name (one whose
    // delivery failed half way keeps its lock for the lease).
    assert_eq!(
        queue.release("stopping", &[first, second]).await.unwrap(),
        1
    );
    assert_eq!(queue.release("stopping", &[]).await.unwrap(), 0);
    let kept_by: Option<String> =
        sqlx::query_scalar("SELECT locked_by FROM queued_messages WHERE id = $1")
            .bind(kept)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kept_by.as_deref(), Some("stopping"));

    let row = sqlx::query(
        "SELECT locked_by, locked_at, attempts, retry_after FROM queued_messages WHERE id = $1",
    )
    .bind(first)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(row.get::<Option<String>, _>("locked_by").is_none());
    assert!(row
        .get::<Option<chrono::DateTime<chrono::Utc>>, _>("locked_at")
        .is_none());
    assert_eq!(row.get::<i32, _>("attempts"), 0);
    assert!(row
        .get::<Option<chrono::DateTime<chrono::Utc>>, _>("retry_after")
        .is_none());
    // Ready for the next worker at once; the other worker's row stays held.
    assert_eq!(queue.dequeue("next").await.unwrap().unwrap().id, first);
    assert!(queue.dequeue("next").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_and_lifecycle_queues_have_the_same_lease_heartbeat_and_release() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;

    let webhook = f
        .store
        .create_webhook(camelmailer_core::NewWebhook::all(
            f.server.id,
            "hook",
            "https://hooks.example.test/x",
            false,
        ))
        .await
        .unwrap();
    let webhooks = camelmailer_db::PgWebhookQueue::with_stale_lock_seconds(pool.clone(), 300);
    let headers = std::collections::BTreeMap::new();
    let request = webhooks
        .enqueue(
            f.server.id,
            webhook.id,
            "u-1",
            "MessageSent",
            "https://hooks.example.test/x",
            "{}",
            false,
            &headers,
        )
        .await
        .unwrap();
    assert_eq!(webhooks.dequeue("w").await.unwrap().unwrap().id, request);
    sqlx::query("UPDATE webhook_requests SET locked_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        webhooks.heartbeat("w", &[request]).await.unwrap(),
        vec![request]
    );
    assert!(webhooks.dequeue("reaper").await.unwrap().is_none());
    sqlx::query("UPDATE webhook_requests SET locked_at = now() - interval '301 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        webhooks.dequeue("reaper").await.unwrap().unwrap().id,
        request
    );
    assert_eq!(webhooks.release("reaper", &[request]).await.unwrap(), 1);
    let attempts: i32 = sqlx::query_scalar("SELECT attempts FROM webhook_requests WHERE id = $1")
        .bind(request)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 0);
    assert_eq!(webhooks.dequeue("next").await.unwrap().unwrap().id, request);

    let lifecycle = camelmailer_db::PgLifecycleQueue::with_stale_lock_seconds(pool.clone(), 300);
    let event: i64 = sqlx::query_scalar(
        "INSERT INTO lifecycle_events (uuid, event, payload) VALUES ('e-1', 'test', '{}') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(lifecycle.dequeue("w").await.unwrap().unwrap().id, event);
    sqlx::query("UPDATE lifecycle_events SET locked_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        lifecycle.heartbeat("w", &[event]).await.unwrap(),
        vec![event]
    );
    assert!(lifecycle.dequeue("reaper").await.unwrap().is_none());
    assert_eq!(lifecycle.release("w", &[event]).await.unwrap(), 1);
    assert_eq!(lifecycle.dequeue("next").await.unwrap().unwrap().id, event);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_that_panicked_comes_back_with_an_attempt_and_no_sooner_than_the_lease() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let queue = camelmailer_db::PgQueue::with_stale_lock_seconds(pool.clone(), 600);

    let id = queue.enqueue(1001, f.server.id, "a.example").await.unwrap();
    let theirs = queue.enqueue(1002, f.server.id, "b.example").await.unwrap();
    assert_eq!(queue.dequeue("w").await.unwrap().unwrap().id, id);
    assert_eq!(queue.dequeue("other").await.unwrap().unwrap().id, theirs);

    // A row this worker does not hold is left alone.
    assert_eq!(queue.defer_panicked("w", &[id, theirs]).await.unwrap(), 1);
    assert!(queue.defer_panicked("w", &[]).await.unwrap() == 0);

    let (locked_by, attempts, wait): (Option<String>, i32, f64) = sqlx::query_as(
        "SELECT locked_by, attempts, extract(epoch FROM retry_after - now())::float8
         FROM queued_messages WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(locked_by.is_none());
    assert_eq!(attempts, 1);
    // Backoff for attempt 0 is one minute; the lease of ten minutes wins.
    assert!((590.0..=600.0).contains(&wait), "waits the lease: {wait}");
    assert!(queue.dequeue("next").await.unwrap().is_none());

    // Once the backoff outgrows the lease, the backoff wins (2^10 minutes).
    sqlx::query("UPDATE queued_messages SET attempts = 12, locked_by = 'w', locked_at = now() WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(queue.defer_panicked("w", &[id]).await.unwrap(), 1);
    let wait: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM retry_after - now())::float8 FROM queued_messages WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        (61_400.0..=61_440.0).contains(&wait),
        "waits the backoff: {wait}"
    );

    let webhook = f
        .store
        .create_webhook(camelmailer_core::NewWebhook::all(
            f.server.id,
            "hook",
            "https://hooks.example.test/x",
            false,
        ))
        .await
        .unwrap();
    let webhooks = camelmailer_db::PgWebhookQueue::with_stale_lock_seconds(pool.clone(), 600);
    let request = webhooks
        .enqueue(
            f.server.id,
            webhook.id,
            "u-1",
            "MessageSent",
            "https://hooks.example.test/x",
            "{}",
            false,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
    assert_eq!(webhooks.dequeue("w").await.unwrap().unwrap().id, request);
    assert_eq!(webhooks.defer_panicked("w", &[request]).await.unwrap(), 1);
    assert!(webhooks.dequeue("next").await.unwrap().is_none());

    let lifecycle = camelmailer_db::PgLifecycleQueue::with_stale_lock_seconds(pool.clone(), 600);
    let event: i64 = sqlx::query_scalar(
        "INSERT INTO lifecycle_events (uuid, event, payload) VALUES ('e-1', 'test', '{}') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(lifecycle.dequeue("w").await.unwrap().unwrap().id, event);
    assert_eq!(lifecycle.defer_panicked("w", &[event]).await.unwrap(), 1);
    assert!(lifecycle.dequeue("next").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn templates_crud_and_scoping() {
    use camelmailer_core::{NewTemplate, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();

    let template = f
        .store
        .create_template(NewTemplate {
            server_id: f.server.id,
            name: "Welcome".into(),
            permalink: "welcome".into(),
            subject: Some("Hi {{ name }}".into()),
            html_body: Some("<p>{{ name }}</p>".into()),
            text_body: None,
            layout_id: None,
        })
        .await
        .unwrap();
    assert_eq!(template.permalink, "welcome");

    // duplicate permalink rejected
    assert!(f
        .store
        .create_template(NewTemplate {
            server_id: f.server.id,
            name: "Dup".into(),
            permalink: "welcome".into(),
            subject: None,
            html_body: None,
            text_body: None,
            layout_id: None,
        })
        .await
        .is_err());

    // update (archive + change subject)
    let updated = f
        .store
        .update_template(camelmailer_core::Template {
            subject: Some("Hello {{ name }}".into()),
            archived: true,
            ..template.clone()
        })
        .await
        .unwrap();
    assert!(updated.archived);
    let reloaded = f
        .store
        .template_by_permalink(f.server.id, "welcome")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.subject.as_deref(), Some("Hello {{ name }}"));
    assert!(reloaded.archived);

    // the other tenant sees nothing
    assert!(f.store.list_templates(other.id).await.unwrap().is_empty());
    assert!(f
        .store
        .template_by_permalink(other.id, "welcome")
        .await
        .unwrap()
        .is_none());
}

// ------------------------------------------------------------------- auth

#[tokio::test(flavor = "multi_thread")]
async fn pg_auth_account_state_round_trips() {
    use camelmailer_core::{AuthStore, NewUser};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let user = f
        .store
        .create_user(NewUser {
            email_address: "Ada@Example.com".into(),
            first_name: "Ada".into(),
            last_name: "L".into(),
            admin: false,
        })
        .await
        .unwrap();

    // duplicate email → Conflict (same behaviour as MemoryStore)
    let error = f
        .store
        .create_user(NewUser {
            email_address: "Ada@Example.com".into(),
            first_name: "Ada".into(),
            last_name: "L".into(),
            admin: false,
        })
        .await
        .expect_err("duplicate email must conflict");
    assert!(matches!(error, camelmailer_core::StoreError::Conflict(_)));

    // case-insensitive email lookup
    let found = f.store.user_by_email("ada@example.COM").await.unwrap();
    assert_eq!(found.unwrap().id, user.id);
    assert!(f.store.user_by_email("nobody@x").await.unwrap().is_none());

    // defaults exist without a user_auth row
    let auth = f.store.user_auth(user.id).await.unwrap().unwrap();
    assert_eq!(auth.password_digest, None);
    assert!(!auth.totp_enabled);
    assert!(f.store.user_auth(999_999).await.unwrap().is_none());

    f.store
        .set_password_digest(user.id, "$argon2id$test")
        .await
        .unwrap();
    f.store
        .set_totp(user.id, Some("SECRET32"), true)
        .await
        .unwrap();
    let locked = chrono::Utc::now() + chrono::Duration::minutes(15);
    f.store
        .set_login_state(user.id, 3, Some(locked), None)
        .await
        .unwrap();
    let auth = f.store.user_auth(user.id).await.unwrap().unwrap();
    assert_eq!(auth.password_digest.as_deref(), Some("$argon2id$test"));
    assert_eq!(auth.totp_secret.as_deref(), Some("SECRET32"));
    assert!(auth.totp_enabled);
    assert_eq!(auth.failed_login_attempts, 3);
    assert!(auth.locked_until.is_some());
    // last_login_at survives a state write that passes None
    f.store
        .set_login_state(user.id, 0, None, Some(chrono::Utc::now()))
        .await
        .unwrap();
    f.store
        .set_login_state(user.id, 1, None, None)
        .await
        .unwrap();
    let auth = f.store.user_auth(user.id).await.unwrap().unwrap();
    assert!(auth.last_login_at.is_some());
    assert_eq!(auth.failed_login_attempts, 1);

    // disabled flag round trip (SCIM active=false)
    assert!(!auth.disabled);
    f.store.set_user_disabled(user.id, true).await.unwrap();
    assert!(f.store.user_auth(user.id).await.unwrap().unwrap().disabled);
    f.store.set_user_disabled(user.id, false).await.unwrap();
    assert!(!f.store.user_auth(user.id).await.unwrap().unwrap().disabled);
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_organization_require_two_factor_round_trips() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    // defaults to off (same as MemoryStore)
    assert!(!f.organization.require_two_factor);
    let reread = f
        .store
        .organization_by_permalink("example-org")
        .await
        .unwrap()
        .unwrap();
    assert!(!reread.require_two_factor);

    // update_organization round trip
    let updated = f
        .store
        .update_organization(camelmailer_core::Organization {
            require_two_factor: true,
            ..f.organization.clone()
        })
        .await
        .unwrap();
    assert!(updated.require_two_factor);
    let reread = f
        .store
        .organization_by_permalink("example-org")
        .await
        .unwrap()
        .unwrap();
    assert!(reread.require_two_factor);
    assert_eq!(reread.name, "Example Org");

    // the joined membership lookup carries the flag too
    {
        use camelmailer_core::{AuthStore, NewUser, Role};
        let user = f
            .store
            .create_user(NewUser {
                email_address: "member@example.com".into(),
                first_name: "M".into(),
                last_name: "Ember".into(),
                admin: false,
            })
            .await
            .unwrap();
        f.store
            .upsert_membership(f.organization.id, user.id, Role::Member)
            .await
            .unwrap();
        let memberships = f.store.memberships_for_user(user.id).await.unwrap();
        assert_eq!(memberships.len(), 1);
        assert!(memberships[0].1.require_two_factor);
    }

    // a permalink collision on update is a conflict, like on create
    let other = f
        .store
        .create_organization(NewOrganization {
            name: "Other".into(),
            permalink: "other-org".into(),
        })
        .await
        .unwrap();
    let error = f
        .store
        .update_organization(camelmailer_core::Organization {
            permalink: "example-org".into(),
            ..other
        })
        .await
        .expect_err("duplicate permalink must conflict");
    assert!(matches!(error, camelmailer_core::StoreError::Conflict(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_user_has_two_factor_covers_totp_and_passkeys() {
    use camelmailer_core::{AuthStore, NewUser, NewWebAuthnCredential};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let user = f
        .store
        .create_user(NewUser {
            email_address: "2fa@example.com".into(),
            first_name: "Two".into(),
            last_name: "Factor".into(),
            admin: false,
        })
        .await
        .unwrap();

    assert!(!f.store.user_has_two_factor(user.id).await.unwrap());

    // enrolled but not activated does not count
    f.store
        .set_totp(user.id, Some("SECRET32"), false)
        .await
        .unwrap();
    assert!(!f.store.user_has_two_factor(user.id).await.unwrap());

    // activated TOTP counts, disabling clears it again
    f.store
        .set_totp(user.id, Some("SECRET32"), true)
        .await
        .unwrap();
    assert!(f.store.user_has_two_factor(user.id).await.unwrap());
    f.store.set_totp(user.id, None, false).await.unwrap();
    assert!(!f.store.user_has_two_factor(user.id).await.unwrap());

    // a registered passkey counts on its own
    let credential = f
        .store
        .add_webauthn_credential(NewWebAuthnCredential {
            user_id: user.id,
            name: "MacBook".into(),
            credential_id: "cred-2fa".into(),
            credential_json: "{}".into(),
        })
        .await
        .unwrap();
    assert!(f.store.user_has_two_factor(user.id).await.unwrap());
    f.store
        .delete_webauthn_credential(user.id, credential.id)
        .await
        .unwrap();
    assert!(!f.store.user_has_two_factor(user.id).await.unwrap());

    // unknown users simply have no second factor
    assert!(!f.store.user_has_two_factor(999_999).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_saml_requests_and_assertion_replay_cache() {
    use camelmailer_core::AuthStore;
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let now = chrono::Utc::now();

    // request ids are single use and expire
    f.store
        .create_saml_request("_req-1", now + chrono::Duration::minutes(10))
        .await
        .unwrap();
    assert!(f.store.consume_saml_request("_req-1", now).await.unwrap());
    assert!(!f.store.consume_saml_request("_req-1", now).await.unwrap());
    assert!(!f.store.consume_saml_request("_nope", now).await.unwrap());
    f.store
        .create_saml_request("_req-2", now - chrono::Duration::minutes(1))
        .await
        .unwrap();
    assert!(!f.store.consume_saml_request("_req-2", now).await.unwrap());

    // assertion replay cache
    let expires = now + chrono::Duration::minutes(5);
    assert!(f
        .store
        .register_saml_assertion("_a1", expires, now)
        .await
        .unwrap());
    assert!(!f
        .store
        .register_saml_assertion("_a1", expires, now)
        .await
        .unwrap());
    assert!(f
        .store
        .register_saml_assertion("_a2", expires, now)
        .await
        .unwrap());
    // after expiry the id may be seen again (cache cleanup)
    assert!(f
        .store
        .register_saml_assertion("_a1", expires, now + chrono::Duration::minutes(6))
        .await
        .unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_auth_sessions_lifecycle() {
    use camelmailer_core::{AuthStore, NewAuthSession, NewUser};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let user = f
        .store
        .create_user(NewUser {
            email_address: "s@example.com".into(),
            first_name: "S".into(),
            last_name: "U".into(),
            admin: false,
        })
        .await
        .unwrap();

    let expires = chrono::Utc::now() + chrono::Duration::days(14);
    let session = f
        .store
        .create_session(NewAuthSession {
            user_id: user.id,
            token_hash: "hash-1".into(),
            expires_at: expires,
            ip_address: Some("10.1.2.3".into()),
            user_agent: Some("tests".into()),
            oidc_logout: None,
        })
        .await
        .unwrap();

    let (found, found_user) = f.store.session_with_user("hash-1").await.unwrap().unwrap();
    assert_eq!(found.id, session.id);
    assert_eq!(found_user.id, user.id);
    assert!(f.store.session_with_user("nope").await.unwrap().is_none());

    let new_expiry = expires + chrono::Duration::days(1);
    f.store
        .touch_session(session.id, chrono::Utc::now(), new_expiry)
        .await
        .unwrap();
    let (touched, _) = f.store.session_with_user("hash-1").await.unwrap().unwrap();
    assert!((touched.expires_at - new_expiry).num_seconds().abs() < 2);

    assert!(f.store.delete_session("hash-1").await.unwrap());
    assert!(!f.store.delete_session("hash-1").await.unwrap());

    for n in 0..2 {
        f.store
            .create_session(NewAuthSession {
                user_id: user.id,
                token_hash: format!("bulk-{n}"),
                expires_at: expires,
                ip_address: None,
                user_agent: None,
                oidc_logout: None,
            })
            .await
            .unwrap();
    }
    assert_eq!(f.store.delete_sessions_for_user(user.id).await.unwrap(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_auth_memberships_and_invitations() {
    use camelmailer_core::{AuthStore, NewInvitation, NewUser, Role, StoreError};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let user = f
        .store
        .create_user(NewUser {
            email_address: "m@example.com".into(),
            first_name: "M".into(),
            last_name: "U".into(),
            admin: false,
        })
        .await
        .unwrap();

    let membership = f
        .store
        .upsert_membership(f.organization.id, user.id, Role::Member)
        .await
        .unwrap();
    assert_eq!(membership.role, Role::Member);
    let updated = f
        .store
        .upsert_membership(f.organization.id, user.id, Role::Owner)
        .await
        .unwrap();
    assert_eq!(updated.id, membership.id);
    assert_eq!(updated.role, Role::Owner);

    let mine = f.store.memberships_for_user(user.id).await.unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].1.id, f.organization.id);
    let members = f
        .store
        .memberships_for_organization(f.organization.id)
        .await
        .unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].1.id, user.id);
    assert!(f
        .store
        .membership(f.organization.id, user.id)
        .await
        .unwrap()
        .is_some());

    // invitations: pending duplicates conflict (case-insensitive)
    let new_invite = |email: &str, hash: &str| NewInvitation {
        organization_id: f.organization.id,
        email_address: email.to_string(),
        role: Role::Member,
        token_hash: hash.to_string(),
        invited_by_user_id: user.id,
        expires_at: chrono::Utc::now() + chrono::Duration::days(7),
    };
    let invitation = f
        .store
        .create_invitation(new_invite("new@example.com", "inv-1"))
        .await
        .unwrap();
    assert!(matches!(
        f.store
            .create_invitation(new_invite("NEW@example.com", "inv-2"))
            .await,
        Err(StoreError::Conflict(_))
    ));
    let found = f
        .store
        .invitation_by_token_hash("inv-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, invitation.id);
    f.store
        .mark_invitation_accepted(invitation.id)
        .await
        .unwrap();
    f.store
        .create_invitation(new_invite("new@example.com", "inv-3"))
        .await
        .unwrap();
    assert_eq!(
        f.store
            .list_invitations(f.organization.id)
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(!f
        .store
        .delete_invitation(999_999, invitation.id)
        .await
        .unwrap());
    assert!(f
        .store
        .delete_invitation(f.organization.id, invitation.id)
        .await
        .unwrap());

    assert!(f
        .store
        .delete_membership(f.organization.id, user.id)
        .await
        .unwrap());
    assert!(!f
        .store
        .delete_membership(f.organization.id, user.id)
        .await
        .unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_auth_resets_oidc_and_audit() {
    use camelmailer_core::{AuthStore, NewAuthEvent, NewUser};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let user = f
        .store
        .create_user(NewUser {
            email_address: "r@example.com".into(),
            first_name: "R".into(),
            last_name: "U".into(),
            admin: false,
        })
        .await
        .unwrap();

    // password resets are single-use and expire
    f.store
        .create_password_reset(
            user.id,
            "reset-1",
            chrono::Utc::now() + chrono::Duration::hours(2),
        )
        .await
        .unwrap();
    assert_eq!(
        f.store
            .consume_password_reset("reset-1", chrono::Utc::now())
            .await
            .unwrap(),
        Some(user.id)
    );
    assert_eq!(
        f.store
            .consume_password_reset("reset-1", chrono::Utc::now())
            .await
            .unwrap(),
        None
    );
    f.store
        .create_password_reset(
            user.id,
            "reset-2",
            chrono::Utc::now() - chrono::Duration::hours(1),
        )
        .await
        .unwrap();
    assert_eq!(
        f.store
            .consume_password_reset("reset-2", chrono::Utc::now())
            .await
            .unwrap(),
        None
    );

    // oidc sub linking + one-shot states
    assert!(f.store.user_by_oidc_sub("sub-1").await.unwrap().is_none());
    f.store.set_oidc_sub(user.id, "sub-1").await.unwrap();
    assert_eq!(
        f.store.user_by_oidc_sub("sub-1").await.unwrap().unwrap().id,
        user.id
    );
    f.store
        .create_oidc_state(
            "state-1",
            "verifier",
            "nonce",
            chrono::Utc::now() + chrono::Duration::minutes(10),
        )
        .await
        .unwrap();
    assert_eq!(
        f.store
            .consume_oidc_state("state-1", chrono::Utc::now())
            .await
            .unwrap(),
        Some(("verifier".into(), "nonce".into()))
    );
    assert_eq!(
        f.store
            .consume_oidc_state("state-1", chrono::Utc::now())
            .await
            .unwrap(),
        None
    );

    // social SSO identities: several providers per account, upsert per
    // provider, foreign subjects conflict
    assert!(f
        .store
        .user_by_sso_identity("google", "g-1")
        .await
        .unwrap()
        .is_none());
    f.store
        .link_sso_identity(user.id, "google", "g-1")
        .await
        .unwrap();
    f.store
        .link_sso_identity(user.id, "github", "h-1")
        .await
        .unwrap();
    assert_eq!(
        f.store
            .user_by_sso_identity("google", "g-1")
            .await
            .unwrap()
            .unwrap()
            .id,
        user.id
    );
    assert!(f
        .store
        .user_by_sso_identity("github", "g-1")
        .await
        .unwrap()
        .is_none());
    f.store
        .link_sso_identity(user.id, "google", "g-2")
        .await
        .unwrap();
    assert!(f
        .store
        .user_by_sso_identity("google", "g-1")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        f.store
            .user_by_sso_identity("google", "g-2")
            .await
            .unwrap()
            .unwrap()
            .id,
        user.id
    );
    let other = f
        .store
        .create_user(NewUser {
            email_address: "other@example.com".into(),
            first_name: "O".into(),
            last_name: "U".into(),
            admin: false,
        })
        .await
        .unwrap();
    assert!(matches!(
        f.store
            .link_sso_identity(other.id, "google", "g-2")
            .await
            .unwrap_err(),
        camelmailer_core::StoreError::Conflict(_)
    ));

    // audit log, newest first
    for event in ["login.success", "logout"] {
        f.store
            .record_auth_event(NewAuthEvent {
                user_id: Some(user.id),
                email_address: Some("r@example.com".into()),
                event: event.into(),
                ip_address: Some("10.0.0.9".into()),
                user_agent: None,
            })
            .await
            .unwrap();
    }
    let events = f.store.list_auth_events(10).await.unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event, "logout");
    assert_eq!(events[1].event, "login.success");
}

// ------------------------------------- webhook events + custom headers

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_events_and_headers_roundtrip() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let mut headers = std::collections::BTreeMap::new();
    headers.insert("Authorization".to_string(), "Bearer hunter2".to_string());
    let webhook = f
        .store
        .create_webhook(camelmailer_core::NewWebhook {
            server_id: f.server.id,
            name: "hook".into(),
            url: "https://hooks.example/cb".into(),
            all_events: false,
            sign: true,
            events: vec!["MessageSent".into(), "MessageHeld".into()],
            headers: headers.clone(),
        })
        .await
        .unwrap();
    assert_eq!(
        webhook.events,
        vec!["MessageSent".to_string(), "MessageHeld".to_string()]
    );
    assert_eq!(webhook.headers, headers);

    let listed = f.store.list_webhooks(f.server.id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].events, webhook.events);
    assert_eq!(listed[0].headers, headers);
    assert!(listed[0].subscribes_to("MessageSent"));
    assert!(!listed[0].subscribes_to("MessageDelayed"));

    // update replaces both fields
    let mut updated = webhook.clone();
    updated.events = Vec::new();
    updated.headers.insert("X-Extra".into(), "1".into());
    f.store.update_webhook(updated).await.unwrap();
    let fetched = f
        .store
        .webhook_by_id(f.server.id, webhook.id)
        .await
        .unwrap()
        .unwrap();
    assert!(fetched.events.is_empty());
    assert_eq!(
        fetched.headers.get("X-Extra").map(String::as_str),
        Some("1")
    );
    assert!(fetched.subscribes_to("MessageDelayed"));

    // a pre-events webhook shape defaults to all events, no headers
    let broad = f
        .store
        .create_webhook(camelmailer_core::NewWebhook::all(
            f.server.id,
            "all",
            "https://hooks.example/all",
            false,
        ))
        .await
        .unwrap();
    assert!(broad.events.is_empty());
    assert!(broad.headers.is_empty());
}

// ---------------------------------------------------- sender addresses

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sender_addresses_create_confirm_and_authorize() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let address = f
        .store
        .create_sender_address(camelmailer_core::NewSenderAddress {
            server_id: f.server.id,
            email_address: "solo@external.example".into(),
            verification_token_hash: "hash-1".into(),
        })
        .await
        .unwrap();
    assert!(!address.verified);

    // duplicates conflict
    let error = f
        .store
        .create_sender_address(camelmailer_core::NewSenderAddress {
            server_id: f.server.id,
            email_address: "solo@external.example".into(),
            verification_token_hash: "hash-2".into(),
        })
        .await
        .expect_err("duplicate must conflict");
    assert!(matches!(error, camelmailer_core::StoreError::Conflict(_)));

    // pending addresses do not authorize (async and sync paths)
    assert!(!f
        .store
        .confirmed_sender_address(f.server.id, "solo@external.example")
        .await
        .unwrap());
    assert!(!f
        .store
        .find_confirmed_sender_address(f.server.id, &["solo@external.example"]));

    // an unknown token confirms nothing; the right one is single-use
    assert!(f
        .store
        .confirm_sender_address("wrong")
        .await
        .unwrap()
        .is_none());
    let confirmed = f
        .store
        .confirm_sender_address("hash-1")
        .await
        .unwrap()
        .expect("token must confirm");
    assert!(confirmed.verified);
    assert!(confirmed.verification_token_hash.is_none());
    assert!(f
        .store
        .confirm_sender_address("hash-1")
        .await
        .unwrap()
        .is_none());

    // confirmed: authorizes case-insensitively, exact address, per server
    assert!(f
        .store
        .confirmed_sender_address(f.server.id, "Solo@External.example")
        .await
        .unwrap());
    assert!(!f
        .store
        .confirmed_sender_address(f.server.id, "other@external.example")
        .await
        .unwrap());
    assert!(f
        .store
        .find_confirmed_sender_address(f.server.id, &["Solo <solo@external.example>"]));
    assert!(!f.store.find_confirmed_sender_address(f.server.id, &[]));

    // list + scoped fetch + delete
    let listed = f.store.list_sender_addresses(f.server.id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].verified);
    assert!(f
        .store
        .sender_address_by_id(f.server.id, address.id)
        .await
        .unwrap()
        .is_some());
    assert!(f
        .store
        .sender_address_by_id(f.server.id + 1, address.id)
        .await
        .unwrap()
        .is_none());
    assert!(f.store.delete_sender_address(address.id).await.unwrap());
    assert!(!f.store.delete_sender_address(address.id).await.unwrap());
    assert!(!f
        .store
        .confirmed_sender_address(f.server.id, "solo@external.example")
        .await
        .unwrap());
}

// ------------------------------------------------------------ billing

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn billing_customer_id_roundtrip() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    // Absent by default (nullable column).
    assert_eq!(
        f.store
            .organization_billing_customer_id(f.organization.id)
            .await
            .unwrap(),
        None
    );

    // Set, read back, overwrite (idempotent customer reuse).
    f.store
        .set_organization_billing_customer_id(f.organization.id, "cus_123")
        .await
        .unwrap();
    assert_eq!(
        f.store
            .organization_billing_customer_id(f.organization.id)
            .await
            .unwrap()
            .as_deref(),
        Some("cus_123")
    );
    f.store
        .set_organization_billing_customer_id(f.organization.id, "cus_456")
        .await
        .unwrap();
    assert_eq!(
        f.store
            .organization_billing_customer_id(f.organization.id)
            .await
            .unwrap()
            .as_deref(),
        Some("cus_456")
    );

    // Unknown organizations: get is None, set is an error — the same
    // behaviour as MemoryStore.
    assert_eq!(
        f.store
            .organization_billing_customer_id(9999)
            .await
            .unwrap(),
        None
    );
    assert!(f
        .store
        .set_organization_billing_customer_id(9999, "cus_x")
        .await
        .is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_webauthn_credentials_and_states() {
    use camelmailer_core::{AuthStore, NewUser, NewWebAuthnCredential, StoreError};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let user = f
        .store
        .create_user(NewUser {
            email_address: "w@example.com".into(),
            first_name: "W".into(),
            last_name: "U".into(),
            admin: false,
        })
        .await
        .unwrap();
    let other = f
        .store
        .create_user(NewUser {
            email_address: "o@example.com".into(),
            first_name: "O".into(),
            last_name: "U".into(),
            admin: false,
        })
        .await
        .unwrap();
    let new = |user_id, name: &str, credential_id: &str| NewWebAuthnCredential {
        user_id,
        name: name.to_string(),
        credential_id: credential_id.to_string(),
        credential_json: "{\"cred\":\"data\"}".to_string(),
    };

    // add + duplicate credential id conflicts (also across users)
    let credential = f
        .store
        .add_webauthn_credential(new(user.id, "MacBook", "cred-a"))
        .await
        .unwrap();
    assert_eq!(credential.user_id, user.id);
    assert_eq!(credential.name, "MacBook");
    assert_eq!(credential.last_used_at, None);
    f.store
        .add_webauthn_credential(new(user.id, "YubiKey", "cred-b"))
        .await
        .unwrap();
    assert!(matches!(
        f.store
            .add_webauthn_credential(new(other.id, "Clone", "cred-a"))
            .await,
        Err(StoreError::Conflict(_))
    ));

    // list is per-user, oldest first
    let mine = f.store.list_webauthn_credentials(user.id).await.unwrap();
    assert_eq!(mine.len(), 2);
    assert_eq!(mine[0].name, "MacBook");
    assert_eq!(mine[1].name, "YubiKey");
    assert!(f
        .store
        .list_webauthn_credentials(other.id)
        .await
        .unwrap()
        .is_empty());

    // lookup by credential id
    let found = f
        .store
        .webauthn_credential_by_credential_id("cred-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, credential.id);
    assert!(f
        .store
        .webauthn_credential_by_credential_id("nope")
        .await
        .unwrap()
        .is_none());

    // counter/backup-flag update stamps last_used_at
    f.store
        .update_webauthn_credential(credential.id, "{\"cred\":\"updated\"}", chrono::Utc::now())
        .await
        .unwrap();
    let found = f
        .store
        .webauthn_credential_by_credential_id("cred-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.credential_json, "{\"cred\":\"updated\"}");
    assert!(found.last_used_at.is_some());

    // deletion is scoped to the owner
    assert!(!f
        .store
        .delete_webauthn_credential(other.id, credential.id)
        .await
        .unwrap());
    assert!(f
        .store
        .delete_webauthn_credential(user.id, credential.id)
        .await
        .unwrap());
    assert!(!f
        .store
        .delete_webauthn_credential(user.id, credential.id)
        .await
        .unwrap());

    // ceremony states: upsert on the same key, single use, expiring
    f.store
        .create_webauthn_state(
            "login:chal-1",
            Some(user.id),
            "{\"state\":1}",
            chrono::Utc::now() + chrono::Duration::minutes(5),
        )
        .await
        .unwrap();
    f.store
        .create_webauthn_state(
            "login:chal-1",
            Some(user.id),
            "{\"state\":2}",
            chrono::Utc::now() + chrono::Duration::minutes(5),
        )
        .await
        .unwrap();
    assert_eq!(
        f.store
            .consume_webauthn_state("login:chal-1", chrono::Utc::now())
            .await
            .unwrap(),
        Some((Some(user.id), "{\"state\":2}".into()))
    );
    assert_eq!(
        f.store
            .consume_webauthn_state("login:chal-1", chrono::Utc::now())
            .await
            .unwrap(),
        None
    );
    f.store
        .create_webauthn_state(
            "reg:chal-2",
            None,
            "{}",
            chrono::Utc::now() - chrono::Duration::minutes(1),
        )
        .await
        .unwrap();
    assert_eq!(
        f.store
            .consume_webauthn_state("reg:chal-2", chrono::Utc::now())
            .await
            .unwrap(),
        None
    );
}

// ------------------------------------------------- DMARC reports (RLS)

fn dmarc_report_for(
    server_id: camelmailer_core::Id,
    domain: &str,
    external_id: &str,
) -> camelmailer_core::NewDmarcReport {
    let now = chrono::Utc::now();
    camelmailer_core::NewDmarcReport {
        server_id,
        domain: domain.into(),
        org_name: Some("google.com".into()),
        org_email: Some("noreply@google.com".into()),
        report_id: external_id.into(),
        date_range_begin: now - chrono::Duration::days(1),
        date_range_end: now,
        records: vec![
            camelmailer_core::NewDmarcRecord {
                source_ip: "203.0.113.10".into(),
                count: 7,
                disposition: "none".into(),
                dkim_result: Some("pass".into()),
                spf_result: Some("pass".into()),
                dkim_aligned: true,
                spf_aligned: true,
                header_from: Some(domain.to_string()),
                envelope_from: None,
            },
            camelmailer_core::NewDmarcRecord {
                source_ip: "198.51.100.7".into(),
                count: 3,
                disposition: "quarantine".into(),
                dkim_result: Some("fail".into()),
                spf_result: Some("softfail".into()),
                dkim_aligned: false,
                spf_aligned: false,
                header_from: Some(domain.to_string()),
                envelope_from: Some("spoof.example".into()),
            },
        ],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dmarc_reports_are_tenant_isolated_by_rls() {
    use camelmailer_core::ServerStore;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other_server = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();

    let mine = f
        .store
        .store_dmarc_report(dmarc_report_for(f.server.id, "tenant-a.example", "a-1"))
        .await
        .unwrap();
    f.store
        .store_dmarc_report(dmarc_report_for(other_server.id, "tenant-b.example", "b-1"))
        .await
        .unwrap();

    // each tenant lists exactly its own reports (queries carry no WHERE
    // server_id — RLS does the filtering)
    let filter = camelmailer_core::DmarcFilter::default();
    let tenant_a = f.store.dmarc_reports(f.server.id, &filter).await.unwrap();
    assert_eq!(tenant_a.len(), 1);
    assert_eq!(tenant_a[0].domain, "tenant-a.example");
    assert_eq!(tenant_a[0].record_count, 2);
    let tenant_b = f
        .store
        .dmarc_reports(other_server.id, &filter)
        .await
        .unwrap();
    assert_eq!(tenant_b.len(), 1);
    assert_eq!(tenant_b[0].domain, "tenant-b.example");

    // a foreign report id resolves to nothing (indistinguishable from
    // not existing)
    assert!(f
        .store
        .dmarc_report(other_server.id, mine.id)
        .await
        .unwrap()
        .is_none());
    let (report, records) = f
        .store
        .dmarc_report(f.server.id, mine.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.report_id, "a-1");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].source_ip, "203.0.113.10");
    assert!(records[0].dkim_aligned);
    assert_eq!(records[1].disposition, "quarantine");

    // record queries are scoped the same way
    let rows_a = f.store.dmarc_records(f.server.id, &filter).await.unwrap();
    assert_eq!(rows_a.len(), 2);
    let rows_b = f
        .store
        .dmarc_records(other_server.id, &filter)
        .await
        .unwrap();
    assert_eq!(rows_b.len(), 2);
    assert!(rows_b.iter().all(|r| r.report_id != mine.id));

    // the domain filter narrows within the tenant
    let filtered = f
        .store
        .dmarc_reports(
            f.server.id,
            &camelmailer_core::DmarcFilter {
                domain: Some("tenant-b.example".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(filtered.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dmarc_tables_hide_all_rows_without_a_tenant_context() {
    use camelmailer_core::ServerStore;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    f.store
        .store_dmarc_report(dmarc_report_for(f.server.id, "tenant-a.example", "a-1"))
        .await
        .unwrap();

    // FORCE ROW LEVEL SECURITY: even the table owner sees nothing
    // without the tenant context — on both tables.
    for table in ["dmarc_reports", "dmarc_report_records"] {
        let count: i64 = sqlx::query(&format!("SELECT count(*) AS c FROM {table}"))
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("c");
        assert_eq!(count, 0, "{table} must be empty without a tenant context");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dmarc_tables_reject_writes_for_a_foreign_tenant() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other_server = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();

    // Insert a report for server A inside server B's tenant context —
    // the WITH CHECK clause must reject it.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(other_server.id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let result = sqlx::query(
        "INSERT INTO dmarc_reports
             (server_id, domain, report_id, date_range_begin, date_range_end)
         VALUES ($1, 'x.example', 'r-1', now(), now())",
    )
    .bind(f.server.id as i64)
    .execute(&mut *tx)
    .await;
    let error = result.expect_err("cross-tenant report insert must be rejected");
    assert!(
        error.to_string().contains("row-level security"),
        "unexpected error: {error}"
    );
    drop(tx);

    // the records table enforces the same policy
    let report = {
        use camelmailer_core::ServerStore;
        f.store
            .store_dmarc_report(dmarc_report_for(f.server.id, "tenant-a.example", "a-1"))
            .await
            .unwrap()
    };
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(other_server.id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let result = sqlx::query(
        "INSERT INTO dmarc_report_records
             (server_id, report_id, source_ip, count, disposition,
              dkim_aligned, spf_aligned)
         VALUES ($1, $2, '1.2.3.4', 1, 'none', true, true)",
    )
    .bind(f.server.id as i64)
    .bind(report.id)
    .execute(&mut *tx)
    .await;
    let error = result.expect_err("cross-tenant record insert must be rejected");
    assert!(
        error.to_string().contains("row-level security"),
        "unexpected error: {error}"
    );
}

// ---------------------------------------------------------- message shares

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_shares_round_trip_by_token_hash() {
    use camelmailer_core::ServerStore;
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;

    let sent = f
        .store
        .store_outgoing(QueuedMessage {
            scope: MessageScope::Outgoing,
            ..message_for(f.server.id, "share@example.net")
        })
        .await
        .unwrap();

    let token_hash = camelmailer_core::auth::hash_token("share-token");
    let expires_at = chrono::Utc::now() + chrono::Duration::hours(48);
    let share = f
        .store
        .create_message_share(camelmailer_core::NewMessageShare {
            server_id: f.server.id,
            message_id: sent.id,
            token_hash: token_hash.clone(),
            expires_at,
        })
        .await
        .unwrap();
    assert_eq!(share.server_id, f.server.id);
    assert_eq!(share.message_id, sent.id);

    // resolvable by hash (cross-tenant lookup), not by the raw token
    let found = f
        .store
        .message_share_by_token_hash(&token_hash)
        .await
        .unwrap()
        .expect("share must resolve by hash");
    assert_eq!(found.id, share.id);
    assert_eq!(found.message_id, sent.id);
    assert!((found.expires_at - expires_at).num_seconds().abs() < 2);
    assert!(f
        .store
        .message_share_by_token_hash("share-token")
        .await
        .unwrap()
        .is_none());

    // duplicate hashes are rejected (UNIQUE)
    let duplicate = f
        .store
        .create_message_share(camelmailer_core::NewMessageShare {
            server_id: f.server.id,
            message_id: sent.id,
            token_hash,
            expires_at,
        })
        .await;
    assert!(duplicate.is_err());

    // the resolved share's tenant context reads the message under RLS
    let message = f
        .store
        .message(found.server_id, found.message_id)
        .await
        .unwrap()
        .expect("shared message must load in its tenant context");
    assert_eq!(message.rcpt_to, "share@example.net");
}

// -------------------- observability: last_used, tags, bounces, request log

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_credential_use_stamps_last_used_at_for_smtp_auth() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let credential = f
        .store
        .create_credential(f.server.id, CredentialType::Smtp, "smtp-secret")
        .await
        .unwrap();
    assert!(credential.last_used_at.is_none());
    let listed = f.store.list_credentials(f.server.id).await.unwrap();
    assert!(listed[0].last_used_at.is_none());

    // the SMTP session calls this after a successful AUTH
    f.store.record_credential_use(credential.id);

    let listed = f.store.list_credentials(f.server.id).await.unwrap();
    assert!(listed[0].last_used_at.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bounce_categories_are_persisted_and_surfaced() {
    use camelmailer_core::{MessageFilter, ServerStore, StatsFilter};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let sink = PgMessageSink::new(f.store.clone());
    let outgoing = |rcpt: &str| {
        let mut message = message_for(f.server.id, rcpt);
        message.scope = MessageScope::Outgoing;
        message
    };

    // terminal 5xx reject -> hard
    let hard = sink
        .insert_message(&outgoing("a@dest.example"))
        .await
        .unwrap();
    sink.record_delivery(
        f.server.id,
        hard,
        "HardFail",
        "message rejected by the remote server",
        "550 5.1.1 user unknown",
        false,
        Some("hard"),
    )
    .await
    .unwrap();

    // exhausted 4xx retries -> soft
    let soft = sink
        .insert_message(&outgoing("b@dest.example"))
        .await
        .unwrap();
    sink.record_delivery(
        f.server.id,
        soft,
        "HardFail",
        "delivery attempts exhausted",
        "421 try later",
        false,
        Some("soft"),
    )
    .await
    .unwrap();

    // an unclassified bounce counts as undetermined
    let dsn = sink
        .insert_message(&outgoing("c@dest.example"))
        .await
        .unwrap();
    sink.record_delivery(
        f.server.id,
        dsn,
        "Bounced",
        "bounce received",
        "",
        false,
        Some("undetermined"),
    )
    .await
    .unwrap();

    // a transient SoftFail keeps no category (the message may still send)
    let retrying = sink
        .insert_message(&outgoing("d@dest.example"))
        .await
        .unwrap();
    sink.record_delivery(
        f.server.id,
        retrying,
        "SoftFail",
        "temporary delivery failure",
        "451 greylisted",
        false,
        None,
    )
    .await
    .unwrap();

    // A processed return-path message with no correlation remains part of
    // the category breakdown.
    let mut uncorrelated = message_for(f.server.id, "return-path@org.example");
    uncorrelated.scope = MessageScope::Incoming;
    uncorrelated.bounce = true;
    let uncorrelated = sink.insert_message(&uncorrelated).await.unwrap();
    sink.record_delivery(
        f.server.id,
        uncorrelated,
        "Processed",
        "uncorrelated return-path message processed",
        "",
        false,
        Some("hard"),
    )
    .await
    .unwrap();

    let record = f.store.message(f.server.id, hard).await.unwrap().unwrap();
    assert_eq!(record.bounce_category.as_deref(), Some("hard"));
    let record = f
        .store
        .message(f.server.id, retrying)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.bounce_category, None);

    let record = f.store.message(f.server.id, dsn).await.unwrap().unwrap();
    assert_eq!(record.bounce_category.as_deref(), Some("undetermined"));

    // stats break bounces down by category (HardFail terminal failures
    // and Bounced messages; the retrying SoftFail is in no bucket)
    let stats = f
        .store
        .message_stats(f.server.id, &StatsFilter::default())
        .await
        .unwrap();
    assert_eq!(stats.bounces_hard, 2);
    assert_eq!(stats.bounces_soft, 1);
    assert_eq!(stats.bounces_undetermined, 1);

    // the bounce listing carries the category
    let bounces = f
        .store
        .bounces(f.server.id, &MessageFilter::default())
        .await
        .unwrap();
    assert_eq!(bounces.len(), 2);
    assert!(bounces
        .iter()
        .any(|message| message.id == dsn
            && message.bounce_category.as_deref() == Some("undetermined")));
    assert!(bounces
        .iter()
        .any(|message| message.id == uncorrelated
            && message.bounce_category.as_deref() == Some("hard")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tags_and_tag_scoped_stats_are_tenant_isolated_by_rls() {
    use camelmailer_core::{ServerStore, StatsFilter};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    let sink = PgMessageSink::new(f.store.clone());
    let tagged = |server_id, tag: &str| {
        let mut message = message_for(server_id, "user@dest.example");
        message.scope = MessageScope::Outgoing;
        message.tag = Some(tag.into());
        message
    };

    sink.insert_message(&tagged(f.server.id, "welcome"))
        .await
        .unwrap();
    sink.insert_message(&tagged(f.server.id, "welcome"))
        .await
        .unwrap();
    sink.insert_message(&tagged(f.server.id, "promo"))
        .await
        .unwrap();
    sink.insert_message(&tagged(other.id, "other-tag"))
        .await
        .unwrap();
    // an out-of-window message: age it inside the tenant's RLS context
    let stale = sink
        .insert_message(&tagged(f.server.id, "stale"))
        .await
        .unwrap();
    {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
            .bind(f.server.id.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("UPDATE messages SET created_at = now() - interval '40 days' WHERE id = $1")
            .bind(stale)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    let since = chrono::Utc::now() - chrono::Duration::days(30);
    let tags = f.store.tags(f.server.id, since).await.unwrap();
    let pairs: Vec<(String, i64)> = tags.into_iter().map(|t| (t.tag, t.count)).collect();
    assert_eq!(
        pairs,
        vec![("welcome".to_string(), 2), ("promo".to_string(), 1)]
    );

    // the other tenant sees only its own tag
    let tags = f.store.tags(other.id, since).await.unwrap();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].tag, "other-tag");

    // tag-scoped stats
    let stats = f
        .store
        .message_stats(
            f.server.id,
            &StatsFilter {
                tag: Some("welcome".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.total, 2);
    let stats = f
        .store
        .message_stats(
            f.server.id,
            &StatsFilter {
                tag: Some("other-tag".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.total, 0, "a foreign tenant's tag matches nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_request_log_roundtrip_scoping_and_retention() {
    use camelmailer_core::{ApiRequestFilter, NewApiRequest, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    let entry = |server_id, method: &str, status| NewApiRequest {
        server_id,
        method: method.into(),
        path: "/api/v2/server/messages".into(),
        status_code: status,
        duration_ms: 7,
        user_agent: Some("pg-test".into()),
    };
    f.store
        .record_api_request(entry(f.server.id, "GET", 200))
        .await
        .unwrap();
    f.store
        .record_api_request(entry(f.server.id, "POST", 422))
        .await
        .unwrap();
    f.store
        .record_api_request(entry(other.id, "GET", 200))
        .await
        .unwrap();

    // newest first, explicitly scoped to the server
    let all = f
        .store
        .api_requests(f.server.id, &ApiRequestFilter::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].method, "POST");
    assert_eq!(all[0].user_agent.as_deref(), Some("pg-test"));

    // status-class + case-insensitive method filters
    let four = f
        .store
        .api_requests(
            f.server.id,
            &ApiRequestFilter {
                status_class: Some(4),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(four.len(), 1);
    assert_eq!(four[0].status_code, 422);
    let gets = f
        .store
        .api_requests(
            f.server.id,
            &ApiRequestFilter {
                method: Some("get".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(gets.len(), 1);

    // the foreign server never sees these entries
    let theirs = f
        .store
        .api_requests(other.id, &ApiRequestFilter::default())
        .await
        .unwrap();
    assert_eq!(theirs.len(), 1);

    // retention: entries older than the cutoff are pruned across tenants
    sqlx::query("UPDATE api_requests SET created_at = now() - interval '31 days' WHERE id = $1")
        .bind(all[1].id)
        .execute(&pool)
        .await
        .unwrap();
    let removed = f
        .store
        .prune_api_requests(chrono::Utc::now() - chrono::Duration::days(30))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let remaining = f
        .store
        .api_requests(f.server.id, &ApiRequestFilter::default())
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, all[0].id);
}

// -------------------------------------------------------------- org SSO

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn org_sso_routes_verified_domains_and_manages_connections() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let store = &f.store;
    let org_a = f.organization.id;
    let org_b = store
        .create_organization(NewOrganization {
            name: "Other Org".into(),
            permalink: "other-org".into(),
        })
        .await
        .unwrap()
        .id;

    // Claim a domain for org A; it is normalized and does not route while
    // unverified.
    let domain = store
        .create_org_email_domain(NewOrgEmailDomain {
            organization_id: org_a,
            domain: "Acme.COM".into(),
            verification_token: "tok-a".into(),
        })
        .await
        .unwrap();
    assert_eq!(domain.domain, "acme.com");
    assert!(!domain.verified);
    assert_eq!(
        store
            .organization_for_verified_email_domain("user@acme.com")
            .await
            .unwrap(),
        None
    );

    // Verify it: now it routes to org A (case-insensitive).
    store
        .mark_org_email_domain_verified(domain.id)
        .await
        .unwrap();
    assert_eq!(
        store
            .organization_for_verified_email_domain("ACME.com")
            .await
            .unwrap(),
        Some(org_a)
    );

    // Org B may claim the same domain, but the partial unique index blocks
    // a second verification.
    let dup = store
        .create_org_email_domain(NewOrgEmailDomain {
            organization_id: org_b,
            domain: "acme.com".into(),
            verification_token: "tok-b".into(),
        })
        .await
        .unwrap();
    assert!(matches!(
        store.mark_org_email_domain_verified(dup.id).await,
        Err(camelmailer_core::StoreError::Conflict(_))
    ));
    assert_eq!(
        store
            .organization_for_verified_email_domain("acme.com")
            .await
            .unwrap(),
        Some(org_a)
    );

    // Connections are org-scoped; JSONB config round-trips.
    let created = store
        .create_org_sso_connection(NewOrgSsoConnection {
            organization_id: org_a,
            kind: SsoKind::Oidc,
            name: "Acme Okta".into(),
            enabled: true,
            config: serde_json::json!({ "issuer": "https://acme.okta.com", "client_id": "abc" }),
            default_role: Role::Member,
            auto_provision: true,
        })
        .await
        .unwrap();
    assert_eq!(created.kind, SsoKind::Oidc);
    assert_eq!(created.config["issuer"], "https://acme.okta.com");
    assert_eq!(
        store.list_org_sso_connections(org_a).await.unwrap().len(),
        1
    );
    assert!(store
        .list_org_sso_connections(org_b)
        .await
        .unwrap()
        .is_empty());

    // COALESCE update: change name + disable, config left untouched.
    let updated = store
        .update_org_sso_connection(
            created.id,
            OrgSsoConnectionUpdate {
                name: Some("Renamed".into()),
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.name, "Renamed");
    assert!(!updated.enabled);
    assert_eq!(updated.config, created.config);
    assert_eq!(updated.default_role, Role::Member);

    assert!(store.delete_org_sso_connection(created.id).await.unwrap());
    assert!(store
        .list_org_sso_connections(org_a)
        .await
        .unwrap()
        .is_empty());

    // Deleting the org cascades its SSO rows away.
    store
        .create_org_sso_connection(NewOrgSsoConnection {
            organization_id: org_b,
            kind: SsoKind::Saml,
            name: "B SAML".into(),
            enabled: true,
            config: serde_json::json!({}),
            default_role: Role::Member,
            auto_provision: false,
        })
        .await
        .unwrap();
    assert!(store.delete_organization(org_b).await.unwrap());
    assert!(store
        .list_org_sso_connections(org_b)
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .list_org_email_domains(org_b)
        .await
        .unwrap()
        .is_empty());
}

// --------------------------------------------------------------- layouts

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn layouts_round_trip_and_unhook_templates_on_delete() {
    use camelmailer_core::{NewLayout, NewTemplate, ServerStore};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let store = &f.store;

    let layout = store
        .create_layout(NewLayout {
            server_id: f.server.id,
            name: "Brand".into(),
            permalink: "brand".into(),
            html_wrapper: "<header>Acme</header>{{{ content }}}".into(),
            text_wrapper: None,
        })
        .await
        .unwrap();
    // duplicate permalink on the same server is a conflict
    assert!(store
        .create_layout(NewLayout {
            server_id: f.server.id,
            name: "Dup".into(),
            permalink: "brand".into(),
            html_wrapper: "{{{ content }}}".into(),
            text_wrapper: None,
        })
        .await
        .is_err());

    let template = store
        .create_template(NewTemplate {
            server_id: f.server.id,
            name: "Wrapped".into(),
            permalink: "wrapped".into(),
            subject: None,
            html_body: Some("<p>Hi</p>".into()),
            text_body: None,
            layout_id: Some(layout.id),
        })
        .await
        .unwrap();
    assert_eq!(template.layout_id, Some(layout.id));
    // round-trips through a fresh read
    let read = store
        .template_by_permalink(f.server.id, "wrapped")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.layout_id, Some(layout.id));

    // deleting the layout unhooks the template (FK ON DELETE SET NULL)
    assert!(store.delete_layout(f.server.id, layout.id).await.unwrap());
    let read = store
        .template_by_permalink(f.server.id, "wrapped")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.layout_id, None);
    assert!(store.list_layouts(f.server.id).await.unwrap().is_empty());
}

// ------------------------------------------- Postal-audit robustness fixes

/// Item 2: free-text columns are `TEXT` (unbounded in Postgres). An overlong,
/// attacker-controlled User-Agent stores rather than erroring with
/// "Data too long for column" (the truncation cap lives in the API layer).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlong_user_agent_stores_without_erroring() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let sink = PgMessageSink::new(f.store.clone());
    let (message_id, _) = sink
        .insert_message_returning(&message_for(f.server.id, "a@dest.example"))
        .await
        .unwrap();

    let huge_ua = "M".repeat(100_000);
    let target = TrackingTarget {
        kind: "open".into(),
        server_id: f.server.id,
        message_id,
        link_id: None,
        target_url: None,
    };
    f.store
        .record_open(&target, "1.2.3.4", &huge_ua)
        .await
        .expect("overlong user-agent must insert, not error");

    let opens = ServerStore::opens(&f.store, f.server.id, message_id)
        .await
        .unwrap();
    assert_eq!(opens.len(), 1);
    assert_eq!(opens[0].user_agent.as_deref(), Some(huge_ua.as_str()));
}

/// Item 3: deleting a domain a route references leaves the route intact with a
/// null domain (the `ON DELETE SET NULL` FK), never a dangling reference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_domain_nulls_referencing_routes() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let domain = f
        .store
        .create_server_domain(f.server.id, "inbound.example", None)
        .await
        .unwrap();
    let route = f
        .store
        .create_route_record(NewRoute {
            server_id: f.server.id,
            domain_id: Some(domain.id),
            name: "catch-all".into(),
            mode: RouteMode::Endpoint,
            endpoint_url: Some("https://hook.example/inbound".into()),
        })
        .await
        .unwrap();
    assert_eq!(route.domain_id, Some(domain.id));

    assert!(f.store.delete_domain(domain.id).await.unwrap());

    let surviving = f
        .store
        .route_by_id(f.server.id, route.id)
        .await
        .unwrap()
        .expect("route survives its domain's deletion");
    assert_eq!(surviving.domain_id, None);
    assert_eq!(
        surviving.endpoint_url.as_deref(),
        Some("https://hook.example/inbound")
    );
}

fn import_for(server_id: camelmailer_core::Id, at: chrono::DateTime<chrono::Utc>) -> ImportMessage {
    ImportMessage {
        server_id,
        scope: MessageScope::Outgoing,
        mail_from: "from@example.com".into(),
        rcpt_to: "to@example.com".into(),
        raw_message: b"Subject: T\r\n\r\nx\r\n".to_vec(),
        received_with_ssl: false,
        bounce: false,
        tag: None,
        domain_id: None,
        credential_id: None,
        created_at: at,
        deliveries: vec![ImportDelivery {
            status: "Sent".into(),
            details: None,
            output: Some("250 OK".into()),
            sent_with_ssl: true,
            created_at: at,
        }],
        opens: vec![ImportEvent {
            created_at: at,
            ip: Some("1.2.3.4".into()),
            user_agent: Some("agent".into()),
        }],
        clicks: vec![ImportClick {
            url: "https://example.com".into(),
            created_at: at,
        }],
    }
}

/// Item 4: message retention prunes messages older than the cutoff together
/// with every dependent row, in FK-safe order and per-tenant (RLS), while
/// keeping recent messages; a far-past cutoff prunes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prune_messages_removes_expired_with_dependents_and_keeps_recent() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let now = chrono::Utc::now();

    let old_id = ServerStore::import_message(
        &f.store,
        import_for(f.server.id, now - chrono::Duration::days(90)),
    )
    .await
    .unwrap();
    let recent_id = ServerStore::import_message(
        &f.store,
        import_for(f.server.id, now - chrono::Duration::days(1)),
    )
    .await
    .unwrap();

    // A far-past cutoff prunes nothing.
    let none = ServerStore::prune_messages(&f.store, now - chrono::Duration::days(365))
        .await
        .unwrap();
    assert_eq!(none, 0);
    assert_eq!(
        ServerStore::messages(&f.store, f.server.id, &MessageFilter::default())
            .await
            .unwrap()
            .len(),
        2
    );

    // A 30-day cutoff prunes only the old message and its dependents.
    let removed = ServerStore::prune_messages(&f.store, now - chrono::Duration::days(30))
        .await
        .unwrap();
    assert_eq!(removed, 1);

    assert!(ServerStore::message(&f.store, f.server.id, old_id)
        .await
        .unwrap()
        .is_none());
    assert!(ServerStore::deliveries(&f.store, f.server.id, old_id)
        .await
        .unwrap()
        .is_empty());
    assert!(ServerStore::opens(&f.store, f.server.id, old_id)
        .await
        .unwrap()
        .is_empty());
    assert!(ServerStore::clicks(&f.store, f.server.id, old_id)
        .await
        .unwrap()
        .is_empty());

    // The recent message and all its activity survive.
    assert!(ServerStore::message(&f.store, f.server.id, recent_id)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        ServerStore::deliveries(&f.store, f.server.id, recent_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ServerStore::opens(&f.store, f.server.id, recent_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ServerStore::clicks(&f.store, f.server.id, recent_id)
            .await
            .unwrap()
            .len(),
        1
    );

    // The dependent tables backing the old message are physically gone: no
    // orphaned deliveries/loads/links/link_clicks remain for the whole server.
    let orphan_deliveries: i64 = {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
            .bind(f.server.id.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        let count: i64 = sqlx::query("SELECT count(*) AS c FROM deliveries")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("c");
        tx.commit().await.unwrap();
        count
    };
    assert_eq!(
        orphan_deliveries, 1,
        "only the recent message's delivery remains"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pruning_an_original_clears_the_link_without_recounting_its_dsn() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let now = chrono::Utc::now();
    let original_id = ServerStore::import_message(
        &f.store,
        import_for(f.server.id, now - chrono::Duration::days(90)),
    )
    .await
    .unwrap();
    let original = ServerStore::message(&f.store, f.server.id, original_id)
        .await
        .unwrap()
        .unwrap();

    let mut dsn = import_for(f.server.id, now - chrono::Duration::days(1));
    dsn.scope = MessageScope::Incoming;
    dsn.bounce = true;
    dsn.deliveries.clear();
    dsn.opens.clear();
    dsn.clicks.clear();
    let dsn_id = ServerStore::import_message(&f.store, dsn).await.unwrap();
    let sink = PgMessageSink::new(f.store.clone());
    assert!(matches!(
        sink.correlate_bounce(
            f.server.id,
            dsn_id,
            &[original.token],
            "hard",
            |_| serde_json::json!({}),
        )
        .await
        .unwrap(),
        camelmailer_db::BounceCorrelationOutcome::Correlated(_)
    ));

    let recent = camelmailer_core::StatsFilter {
        from: Some(now - chrono::Duration::days(30)),
        ..Default::default()
    };
    assert_eq!(
        ServerStore::message_stats(&f.store, f.server.id, &recent)
            .await
            .unwrap()
            .bounces_hard,
        0
    );

    assert_eq!(
        ServerStore::prune_messages(&f.store, now - chrono::Duration::days(30))
            .await
            .unwrap(),
        1
    );
    let retained_dsn = ServerStore::message(&f.store, f.server.id, dsn_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained_dsn.bounce_for_id, None);
    assert!(retained_dsn.bounce_correlated_at.is_some());
    assert_eq!(retained_dsn.status, "Processed");
    assert_eq!(
        ServerStore::message_stats(&f.store, f.server.id, &recent)
            .await
            .unwrap()
            .bounces_hard,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_bounce_correlation_writes_each_delivery_once() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let sink = PgMessageSink::new(f.store.clone());

    let mut original = message_for(f.server.id, "user@dest.example");
    original.scope = MessageScope::Outgoing;
    let original_id = sink.insert_message(&original).await.unwrap();
    let original = sink
        .message_by_id(f.server.id, original_id)
        .await
        .unwrap()
        .unwrap();

    let mut dsn = message_for(f.server.id, "server@rp.example.com");
    dsn.bounce = true;
    let dsn_id = sink.insert_message(&dsn).await.unwrap();
    let first_sink = sink.clone();
    let second_sink = sink.clone();
    let first_tokens = vec![original.token.clone()];
    let second_tokens = first_tokens.clone();
    let (first, second) = tokio::join!(
        first_sink.correlate_bounce(f.server.id, dsn_id, &first_tokens, "hard", |_| {
            serde_json::json!({})
        }),
        second_sink.correlate_bounce(f.server.id, dsn_id, &second_tokens, "hard", |_| {
            serde_json::json!({})
        })
    );
    let outcomes = [first.unwrap(), second.unwrap()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(
                outcome,
                camelmailer_db::BounceCorrelationOutcome::Correlated(_)
            ))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(
                outcome,
                camelmailer_db::BounceCorrelationOutcome::AlreadyCorrelated
            ))
            .count(),
        1
    );

    assert_eq!(
        sink.deliveries_for_message(f.server.id, original_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        sink.deliveries_for_message(f.server.id, dsn_id)
            .await
            .unwrap()
            .len(),
        1
    );
    let stored_dsn = sink
        .message_by_id(f.server.id, dsn_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_dsn.status, "Processed");
    assert_eq!(stored_dsn.bounce_for_id, Some(original_id));
    assert!(stored_dsn.bounce_correlated_at.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bounce_correlation_and_multi_webhook_fanout_commit_atomically() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());

    let first_webhook = f
        .store
        .create_webhook(NewWebhook {
            server_id: f.server.id,
            name: "first".into(),
            url: "https://first.example/hook".into(),
            all_events: false,
            sign: false,
            events: vec!["MessageBounced".into()],
            headers: Default::default(),
        })
        .await
        .unwrap();
    let second_webhook = f
        .store
        .create_webhook(NewWebhook {
            server_id: f.server.id,
            name: "second".into(),
            url: "https://second.example/hook".into(),
            all_events: false,
            sign: false,
            events: vec!["MessageBounced".into()],
            headers: Default::default(),
        })
        .await
        .unwrap();

    let mut original = message_for(f.server.id, "user@dest.example");
    original.scope = MessageScope::Outgoing;
    let original_id = sink.insert_message(&original).await.unwrap();
    let original = sink
        .message_by_id(f.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    let mut dsn = message_for(f.server.id, "server@rp.example.com");
    dsn.bounce = true;
    let dsn_id = sink.insert_message(&dsn).await.unwrap();

    // Force the second request insert to fail after the first one has run.
    // The whole correlation transaction must roll back, including the first
    // request, both message states, and both delivery rows.
    sqlx::query(&format!(
        "ALTER TABLE webhook_requests ADD CONSTRAINT reject_second_webhook \
         CHECK (webhook_id <> {})",
        second_webhook.id
    ))
    .execute(&pool)
    .await
    .unwrap();
    assert!(sink
        .correlate_bounce(
            f.server.id,
            dsn_id,
            std::slice::from_ref(&original.token),
            "hard",
            |matched| {
                serde_json::json!({
                    "original_message": { "id": matched.id },
                    "bounce": { "id": dsn_id },
                })
            },
        )
        .await
        .is_err());

    let original_after_failure = sink
        .message_by_id(f.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    let dsn_after_failure = sink
        .message_by_id(f.server.id, dsn_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original_after_failure.status, "Pending");
    assert_eq!(dsn_after_failure.status, "Pending");
    assert_eq!(dsn_after_failure.bounce_for_id, None);
    assert_eq!(dsn_after_failure.bounce_correlated_at, None);
    assert!(sink
        .deliveries_for_message(f.server.id, original_id)
        .await
        .unwrap()
        .is_empty());
    assert!(sink
        .deliveries_for_message(f.server.id, dsn_id)
        .await
        .unwrap()
        .is_empty());
    let queued_after_failure: i64 = sqlx::query("SELECT count(*) AS c FROM webhook_requests")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("c");
    assert_eq!(queued_after_failure, 0);

    sqlx::query("ALTER TABLE webhook_requests DROP CONSTRAINT reject_second_webhook")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        sink.correlate_bounce(f.server.id, dsn_id, &[original.token], "hard", |matched| {
            serde_json::json!({
                "original_message": { "id": matched.id },
                "bounce": { "id": dsn_id },
            })
        },)
            .await
            .unwrap(),
        camelmailer_db::BounceCorrelationOutcome::Correlated(_)
    ));

    let requests = sqlx::query(
        "SELECT webhook_id, uuid, event, payload FROM webhook_requests ORDER BY webhook_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].get::<i64, _>("webhook_id"),
        first_webhook.id as i64
    );
    assert_eq!(
        requests[1].get::<i64, _>("webhook_id"),
        second_webhook.id as i64
    );
    for request in &requests {
        assert_eq!(request.get::<String, _>("event"), "MessageBounced");
        let uuid = request.get::<String, _>("uuid");
        let body: serde_json::Value =
            serde_json::from_str(&request.get::<String, _>("payload")).unwrap();
        assert_eq!(body["uuid"], uuid);
        assert_eq!(body["event"], "MessageBounced");
        assert_eq!(body["payload"]["original_message"]["id"], original_id);
        assert_eq!(body["payload"]["bounce"]["id"], dsn_id);
    }

    // Reprocessing the committed DSN does not create a second request for
    // either subscriber.
    assert!(matches!(
        sink.correlate_bounce(f.server.id, dsn_id, &[], "hard", |_| {
            panic!("an already correlated DSN must not rebuild its event")
        })
        .await
        .unwrap(),
        camelmailer_db::BounceCorrelationOutcome::AlreadyCorrelated
    ));
    let queued_after_replay: i64 = sqlx::query("SELECT count(*) AS c FROM webhook_requests")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("c");
    assert_eq!(queued_after_replay, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_delete_during_soft_failure_fanout_preserves_retry_schedule() {
    let base = require_db!();
    let (_db, pool) = test_pool_with_connections(&base, 4).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    let webhook = f
        .store
        .create_webhook(NewWebhook::all(
            f.server.id,
            "delivery events",
            "https://hooks.example.test/delivery",
            false,
        ))
        .await
        .unwrap();

    let mut message = message_for(f.server.id, "user@dest.example");
    message.scope = MessageScope::Outgoing;
    let message_id = sink.insert_message(&message).await.unwrap();
    let queue = camelmailer_db::PgQueue::new(pool.clone());
    let queued = queue.dequeue("soft-failure-worker").await.unwrap().unwrap();
    assert_eq!(queued.message_id, message_id);
    let queued_message_id = queued.id;
    let attempts = queued.attempts;

    // Pause the request insert after record_outbound_delivery has snapshotted
    // and key-share locked the webhook. A concurrent delete must then wait
    // for the outbound state and retry transaction instead of invalidating
    // the request's foreign key and rolling that transaction back.
    let mut barrier = install_webhook_insert_barrier(&pool).await;
    let record_sink = sink.clone();
    let server_id = f.server.id;
    let record_task = tokio::spawn(async move {
        let payload = serde_json::json!({ "message": { "id": message_id } });
        record_sink
            .record_outbound_delivery(
                server_id,
                message_id,
                queued_message_id,
                "soft-failure-worker",
                "SoftFail",
                "temporary delivery failure",
                "421 Try again later",
                false,
                None,
                camelmailer_db::OutboundQueueAction::Retry { attempts },
                "MessageDelayed",
                &payload,
            )
            .await
    });
    wait_for_locked_query(&pool, "INSERT INTO webhook_requests").await;

    let delete_store = f.store.clone();
    let delete_task = tokio::spawn(async move { delete_store.delete_webhook(webhook.id).await });
    wait_for_locked_query(&pool, "DELETE FROM webhooks").await;

    release_webhook_insert_barrier(&mut barrier).await;
    assert!(matches!(
        record_task.await.unwrap().unwrap(),
        camelmailer_db::OutboundRecord::Recorded(_)
    ));
    assert!(delete_task.await.unwrap().unwrap());

    let stored = sink
        .message_by_id(f.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "SoftFail");
    let deliveries = sink
        .deliveries_for_message(f.server.id, message_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "SoftFail");

    let queued = sqlx::query(
        "SELECT attempts, retry_after, locked_by, locked_at, now() AS database_now
         FROM queued_messages
         WHERE id = $1",
    )
    .bind(queued_message_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(queued.get::<i32, _>("attempts"), 1);
    assert!(queued.get::<Option<String>, _>("locked_by").is_none());
    assert!(queued
        .get::<Option<chrono::DateTime<chrono::Utc>>, _>("locked_at")
        .is_none());
    let retry_after = queued.get::<chrono::DateTime<chrono::Utc>, _>("retry_after");
    let database_now = queued.get::<chrono::DateTime<chrono::Utc>, _>("database_now");
    let remaining = retry_after - database_now;
    assert!(remaining > chrono::Duration::seconds(45));
    assert!(remaining <= chrono::Duration::minutes(1));

    let webhook_requests: i64 = sqlx::query_scalar("SELECT count(*) FROM webhook_requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(webhook_requests, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_outbound_results_cannot_overwrite_a_correlated_bounce() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());

    let mut original = message_for(f.server.id, "user@dest.example");
    original.scope = MessageScope::Outgoing;
    let original_id = sink.insert_message(&original).await.unwrap();
    let original = sink
        .message_by_id(f.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    let mut dsn = message_for(f.server.id, "server@rp.example.com");
    dsn.bounce = true;
    let dsn_id = sink.insert_message(&dsn).await.unwrap();

    assert!(matches!(
        sink.correlate_bounce(
            f.server.id,
            dsn_id,
            &[original.token],
            "hard",
            |_| serde_json::json!({}),
        )
        .await
        .unwrap(),
        camelmailer_db::BounceCorrelationOutcome::Correlated(_)
    ));
    for (status, category) in [
        ("Sent", None),
        ("SoftFail", None),
        ("HardFail", Some("hard")),
        ("Held", None),
    ] {
        assert!(
            sink.record_delivery(
                f.server.id,
                original_id,
                status,
                "stale outbound result",
                "stale SMTP response",
                status == "Sent",
                category,
            )
            .await
            .unwrap()
            .is_none(),
            "{status} must lose to the correlated bounce"
        );
    }

    f.store
        .create_webhook(NewWebhook::all(
            f.server.id,
            "all delivery events",
            "https://hooks.example.test/delivery",
            false,
        ))
        .await
        .unwrap();
    let queue = camelmailer_db::PgQueue::new(pool.clone());
    for (status, category, action, event) in [
        (
            "Sent",
            None,
            camelmailer_db::OutboundQueueAction::Complete,
            "MessageSent",
        ),
        (
            "SoftFail",
            None,
            camelmailer_db::OutboundQueueAction::Retry { attempts: 0 },
            "MessageDelayed",
        ),
        (
            "HardFail",
            Some("hard"),
            camelmailer_db::OutboundQueueAction::Complete,
            "MessageDeliveryFailed",
        ),
        (
            "Held",
            None,
            camelmailer_db::OutboundQueueAction::Complete,
            "MessageHeld",
        ),
    ] {
        let queued_message_id = queue
            .enqueue(original_id, f.server.id, "dest.example")
            .await
            .unwrap();
        sqlx::query("UPDATE queued_messages SET locked_by = 'w', locked_at = now() WHERE id = $1")
            .bind(queued_message_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sink.record_outbound_delivery(
                f.server.id,
                original_id,
                queued_message_id,
                "w",
                status,
                "stale outbound result",
                "stale SMTP response",
                status == "Sent",
                category,
                action,
                event,
                &serde_json::json!({ "message": { "id": original_id } }),
            )
            .await
            .unwrap()
                == camelmailer_db::OutboundRecord::AlreadyBounced,
            "queued {status} result must lose to the correlated bounce"
        );
        let queue_row_exists: bool =
            sqlx::query("SELECT EXISTS(SELECT 1 FROM queued_messages WHERE id = $1) AS present")
                .bind(queued_message_id)
                .fetch_one(&pool)
                .await
                .unwrap()
                .get("present");
        assert!(!queue_row_exists, "stale {status} queue row must complete");
    }
    let stale_webhooks: i64 = sqlx::query("SELECT count(*) AS count FROM webhook_requests")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("count");
    assert_eq!(stale_webhooks, 0);

    let stored = sink
        .message_by_id(f.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Bounced");
    assert_eq!(stored.bounce_category.as_deref(), Some("hard"));
    let deliveries = sink
        .deliveries_for_message(f.server.id, original_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "Bounced");

    let stats = ServerStore::message_stats(
        &f.store,
        f.server.id,
        &camelmailer_core::StatsFilter::default(),
    )
    .await
    .unwrap();
    assert_eq!(stats.sent, 0);
    assert_eq!(stats.bounced, 1);
    assert_eq!(stats.bounces_hard, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_api_keys_carry_their_scope_and_resolve_on_auth() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;

    f.store
        .create_admin_api_key_record(
            "tenant",
            "scoped-key",
            Some(f.organization.id),
            Some(f.server.id),
        )
        .await
        .unwrap();
    let record = f
        .store
        .admin_api_key_auth("scoped-key")
        .await
        .unwrap()
        .expect("key must resolve");
    assert_eq!(record.organization_id, Some(f.organization.id));
    assert_eq!(record.server_id, Some(f.server.id));
    assert!(f.store.admin_api_key_auth("wrong").await.unwrap().is_none());

    // listing carries the scope too
    let keys = f.store.list_admin_api_keys().await.unwrap();
    assert_eq!(keys[0].server_id, Some(f.server.id));

    // deleting the server cascades the scoped key away
    assert!(f.store.delete_server(f.server.id).await.unwrap());
    assert!(f
        .store
        .admin_api_key_auth("scoped-key")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn find_servers_by_permalink_joins_the_organization() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;

    let matches = f
        .store
        .find_servers_by_permalink("example-server")
        .await
        .unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].0.id, f.organization.id);
    assert_eq!(matches[0].1.id, f.server.id);
    assert!(f
        .store
        .find_servers_by_permalink("nope")
        .await
        .unwrap()
        .is_empty());

    // a second organization with the same server permalink both match
    let other_org = f
        .store
        .create_organization(NewOrganization {
            name: "Other".into(),
            permalink: "other-org".into(),
        })
        .await
        .unwrap();
    f.store
        .create_server(NewServer {
            organization_id: other_org.id,
            name: "Example Server".into(),
            permalink: "example-server".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    let matches = f
        .store
        .find_servers_by_permalink("example-server")
        .await
        .unwrap();
    assert_eq!(matches.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn track_domains_crud_and_effective_domain() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;

    // none yet: no effective track domain (callers fall back to config)
    assert!(f
        .store
        .effective_track_domain(f.server.id)
        .await
        .unwrap()
        .is_none());

    let first = f
        .store
        .create_track_domain(f.server.id, "track.one.example")
        .await
        .unwrap();
    let second = f
        .store
        .create_track_domain(f.server.id, "track.two.example")
        .await
        .unwrap();
    assert!(!first.verified);

    // duplicates conflict per server
    let error = f
        .store
        .create_track_domain(f.server.id, "track.one.example")
        .await
        .expect_err("duplicate must conflict");
    assert!(matches!(error, camelmailer_core::StoreError::Conflict(_)));

    // unverified domains are never effective; the first verified one wins
    f.store
        .set_track_domain_verified(second.id, true)
        .await
        .unwrap();
    assert_eq!(
        f.store
            .effective_track_domain(f.server.id)
            .await
            .unwrap()
            .as_deref(),
        Some("track.two.example")
    );
    f.store
        .set_track_domain_verified(first.id, true)
        .await
        .unwrap();
    assert_eq!(
        f.store
            .effective_track_domain(f.server.id)
            .await
            .unwrap()
            .as_deref(),
        Some("track.one.example")
    );

    // scoping + delete
    assert!(f
        .store
        .track_domain_by_id(f.server.id, first.id)
        .await
        .unwrap()
        .is_some());
    assert!(f
        .store
        .track_domain_by_id(f.server.id + 1, first.id)
        .await
        .unwrap()
        .is_none());
    assert!(f.store.delete_track_domain(first.id).await.unwrap());
    assert!(!f.store.delete_track_domain(first.id).await.unwrap());
    assert_eq!(
        f.store.list_track_domains(f.server.id).await.unwrap().len(),
        1
    );
}

// ------------------------------------------------------------ send limits

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outgoing_messages_are_counted_and_incoming_ones_are_not() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());

    assert_eq!(sink.send_usage(f.server.id).await.unwrap(), 0);

    for rcpt in ["a@dest.example", "b@dest.example", "c@dest.example"] {
        let mut message = message_for(f.server.id, rcpt);
        message.scope = MessageScope::Outgoing;
        f.store.store_outgoing(message).await.unwrap();
    }
    // Inbound mail is not a send and must not consume the quota.
    sink.insert_message(&message_for(f.server.id, "inbox@example.com"))
        .await
        .unwrap();

    assert_eq!(sink.send_usage(f.server.id).await.unwrap(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_usage_is_scoped_to_its_own_server() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    let sink = PgMessageSink::new(f.store.clone());

    let mut mine = message_for(f.server.id, "mine@dest.example");
    mine.scope = MessageScope::Outgoing;
    f.store.store_outgoing(mine).await.unwrap();

    assert_eq!(sink.send_usage(f.server.id).await.unwrap(), 1);
    assert_eq!(sink.send_usage(other.id).await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pruned_message_does_not_return_its_quota() {
    // The whole reason usage lives in counter buckets rather than a COUNT
    // over `messages`: retention deletes the rows, and counting them would
    // hand a server its quota back before the window rolled forward.
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    let now = chrono::Utc::now();

    let mut message = message_for(f.server.id, "a@dest.example");
    message.scope = MessageScope::Outgoing;
    f.store.store_outgoing(message).await.unwrap();
    assert_eq!(sink.send_usage(f.server.id).await.unwrap(), 1);

    // Age the message past retention and prune it. `messages` is under RLS,
    // so the update needs the tenant context the store would set.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(f.server.id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE messages SET created_at = $1")
        .bind(now - chrono::Duration::days(90))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let pruned = ServerStore::prune_messages(&f.store, now - chrono::Duration::days(30))
        .await
        .unwrap();
    assert_eq!(pruned, 1);

    assert_eq!(sink.send_usage(f.server.id).await.unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_counts_the_trailing_thirty_days_only() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());

    // One bucket inside the window (day 29 back) and one just outside it.
    for offset in [29, 30] {
        sqlx::query(
            "INSERT INTO server_send_counters (server_id, day, sent)
             VALUES ($1, (now() AT TIME ZONE 'UTC')::date - $2::int, 1)",
        )
        .bind(f.server.id as i64)
        .bind(offset)
        .execute(&pool)
        .await
        .unwrap();
    }
    assert_eq!(sink.send_usage(f.server.id).await.unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn housekeeping_prunes_buckets_that_left_every_window() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());

    // 41 days back is outside the retained margin; 39 is inside it.
    for offset in [39, 41] {
        sqlx::query(
            "INSERT INTO server_send_counters (server_id, day, sent)
             VALUES ($1, (now() AT TIME ZONE 'UTC')::date - $2::int, 1)",
        )
        .bind(f.server.id as i64)
        .bind(offset)
        .execute(&pool)
        .await
        .unwrap();
    }
    assert_eq!(sink.prune_send_counters().await.unwrap(), 1);
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM server_send_counters WHERE server_id = $1")
            .bind(f.server.id as i64)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(remaining, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_limit_round_trips_through_the_server_row() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;

    assert_eq!(f.server.send_limit, None);
    let mut server = f.server.clone();
    server.send_limit = Some(5000);
    f.store.update_server(server).await.unwrap();

    let reloaded = camelmailer_core::AdminStore::server_by_permalink(
        &f.store,
        f.organization.id,
        "example-server",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(reloaded.send_limit, Some(5000));

    // and it can be cleared back to unlimited
    let mut cleared = reloaded.clone();
    cleared.send_limit = None;
    f.store.update_server(cleared).await.unwrap();
    let reloaded = camelmailer_core::AdminStore::server_by_permalink(
        &f.store,
        f.organization.id,
        "example-server",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(reloaded.send_limit, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smtp_idempotency_replays_before_quota_rejection_in_postgres() {
    use camelmailer_core::{MessageSink, QueueMessagesOutcome, SendAllowance};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let sink = PgMessageSink::new(f.store.clone());
    let messages = || {
        vec![QueuedMessage {
            scope: MessageScope::Outgoing,
            ..message_for(f.server.id, "recipient@example.net")
        }]
    };
    let mut request = idempotency_request(
        "smtp/quota",
        "original",
        chrono::Utc::now() + chrono::Duration::hours(24),
    );
    request.operation = "smtp.send".into();
    let available = SendAllowance::server(Some(1), 0);
    let exhausted = SendAllowance::server(Some(1), 1);
    assert_eq!(
        sink.queue_messages(messages(), Some(request.clone()), available),
        QueueMessagesOutcome::Stored
    );
    assert_eq!(sink.send_usage(f.server.id).await.unwrap(), 1);
    // A fresh sink uses the durable response from the first submission.
    let retry_sink = PgMessageSink::new(f.store.clone());
    assert_eq!(
        retry_sink.queue_messages(messages(), Some(request.clone()), exhausted),
        QueueMessagesOutcome::Replayed
    );
    let changed = IdempotencyRequest {
        request_hash: "changed".into(),
        ..request.clone()
    };
    assert_eq!(
        retry_sink.queue_messages(messages(), Some(changed), exhausted),
        QueueMessagesOutcome::Conflict
    );
    let new = IdempotencyRequest {
        key_hash: "new-key-hash".into(),
        ..request
    };
    assert!(matches!(
        retry_sink.queue_messages(messages(), Some(new.clone()), exhausted),
        QueueMessagesOutcome::LimitExceeded(_)
    ));
    assert!(matches!(
        retry_sink.queue_messages(messages(), None, exhausted),
        QueueMessagesOutcome::LimitExceeded(_)
    ));
    assert!(matches!(
        f.store.idempotency_lookup(f.server.id, &new).await.unwrap(),
        camelmailer_core::IdempotencyLookup::New
    ));
    assert_eq!(sink.send_usage(f.server.id).await.unwrap(), 1);
    assert_eq!(
        sink.messages_for_server(f.server.id).await.unwrap().len(),
        1
    );
    assert_eq!(
        retry_sink.queue_messages(messages(), Some(new), SendAllowance::server(Some(2), 1)),
        QueueMessagesOutcome::Stored
    );
    assert_eq!(sink.send_usage(f.server.id).await.unwrap(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idempotency_rows_are_tenant_isolated_and_pruned_across_servers() {
    use camelmailer_core::IdempotencyLookup;
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let expired = idempotency_request("expired", "body", now - chrono::Duration::seconds(1));
    let fresh = idempotency_request("fresh", "body", now + chrono::Duration::hours(24));
    for server in [f.server.id, other.id] {
        for request in [&expired, &fresh] {
            assert!(matches!(
                f.store
                    .store_send_operation(server, vec![], Some(request.clone()))
                    .await
                    .unwrap(),
                StoreSendOutcome::Stored(_)
            ));
        }
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
            .bind(server.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        let ids: Vec<i64> = sqlx::query_scalar("SELECT server_id FROM idempotency_requests")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(ids, vec![server as i64; 2]);
        tx.commit().await.unwrap();
    }
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM idempotency_requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(visible, 0);
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(f.server.id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let error = sqlx::query("INSERT INTO idempotency_requests (server_id, key_hash, request_hash, operation, response, expires_at) VALUES ($1, 'foreign-key', 'body', 'smtp.send', '{}', now())")
        .bind(other.id as i64).execute(&mut *tx).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    tx.rollback().await.unwrap();
    assert_eq!(f.store.prune_idempotency_requests(now).await.unwrap(), 2);
    for server in [f.server.id, other.id] {
        assert!(matches!(
            f.store.idempotency_lookup(server, &expired).await.unwrap(),
            IdempotencyLookup::New
        ));
        assert!(matches!(
            f.store.idempotency_lookup(server, &fresh).await.unwrap(),
            IdempotencyLookup::Replay(_)
        ));
    }
    assert_eq!(f.store.prune_idempotency_requests(now).await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idempotency_storage_failure_rolls_back_every_send_artifact() {
    use camelmailer_core::{IdempotencyLookup, PendingUnsubscribeToken, SendPlanMessage};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let request = idempotency_request(
        "atomic/send",
        "body",
        chrono::Utc::now() + chrono::Duration::hours(24),
    );
    let plan = |second_token: &str| {
        vec![SendPlanItem::Messages(
            ["first-token", second_token]
                .into_iter()
                .enumerate()
                .map(|(index, token)| {
                    let address = format!("recipient{index}@example.net");
                    SendPlanMessage {
                        message: QueuedMessage {
                            scope: MessageScope::Outgoing,
                            ..message_for(f.server.id, &address)
                        },
                        unsubscribe_token: Some(PendingUnsubscribeToken {
                            token: token.into(),
                            stream_id: None,
                            address,
                        }),
                    }
                })
                .collect(),
        )]
    };
    // The duplicate token fails on the second recipient, after the first
    // recipient's message, queue row, counter and unsubscribe token exist.
    assert!(f
        .store
        .store_send_operation(f.server.id, plan("first-token"), Some(request.clone()))
        .await
        .is_err());
    assert!(matches!(
        f.store
            .idempotency_lookup(f.server.id, &request)
            .await
            .unwrap(),
        IdempotencyLookup::New
    ));
    assert_eq!(
        ServerStore::send_usage(&f.store, f.server.id)
            .await
            .unwrap(),
        0
    );
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(f.server.id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    for table in [
        "messages",
        "queued_messages",
        "unsubscribe_tokens",
        "server_send_counters",
        "idempotency_requests",
    ] {
        let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(count, 0, "{table} must roll back");
    }
    tx.commit().await.unwrap();
    assert!(matches!(
        f.store
            .store_send_operation(f.server.id, plan("second-token"), Some(request))
            .await
            .unwrap(),
        StoreSendOutcome::Stored(_)
    ));
    assert_eq!(
        ServerStore::send_usage(&f.store, f.server.id)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        f.store
            .messages(f.server.id, &MessageFilter::default())
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_round_trips_its_oidc_logout_context() {
    use camelmailer_core::{AuthStore, NewAuthSession, NewUser};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let user = f
        .store
        .create_user(NewUser {
            email_address: "sso@example.com".into(),
            first_name: "Ada".into(),
            last_name: "Lovelace".into(),
            admin: false,
        })
        .await
        .unwrap();

    f.store
        .create_session(NewAuthSession {
            user_id: user.id,
            token_hash: "oidc-session".into(),
            expires_at: chrono::Utc::now() + chrono::Duration::days(1),
            ip_address: None,
            user_agent: None,
            oidc_logout: Some(camelmailer_core::auth::OidcLogout {
                id_token: "header.payload.signature".into(),
                end_session_endpoint: "https://idp.example/logout".into(),
            }),
        })
        .await
        .unwrap();

    let (session, _) = f
        .store
        .session_with_user("oidc-session")
        .await
        .unwrap()
        .unwrap();
    let logout = session.oidc_logout.expect("the context should round-trip");
    assert_eq!(logout.id_token, "header.payload.signature");
    assert_eq!(logout.end_session_endpoint, "https://idp.example/logout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_without_oidc_reads_back_as_local_only() {
    use camelmailer_core::{AuthStore, NewAuthSession, NewUser};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let user = f
        .store
        .create_user(NewUser {
            email_address: "local@example.com".into(),
            first_name: "Ada".into(),
            last_name: "Lovelace".into(),
            admin: false,
        })
        .await
        .unwrap();
    f.store
        .create_session(NewAuthSession {
            user_id: user.id,
            token_hash: "local-session".into(),
            expires_at: chrono::Utc::now() + chrono::Duration::days(1),
            ip_address: None,
            user_agent: None,
            oidc_logout: None,
        })
        .await
        .unwrap();

    let (session, _) = f
        .store
        .session_with_user("local-session")
        .await
        .unwrap()
        .unwrap();
    assert!(session.oidc_logout.is_none());

    // A row carrying only one of the two columns cannot produce a usable
    // end-session request, so it reads as a local-only session rather than
    // half of one. Written directly, since the API never creates this shape.
    sqlx::query("UPDATE auth_sessions SET oidc_id_token = 'orphan' WHERE token_hash = $1")
        .bind("local-session")
        .execute(&pool)
        .await
        .unwrap();
    let (session, _) = f
        .store
        .session_with_user("local-session")
        .await
        .unwrap()
        .unwrap();
    assert!(
        session.oidc_logout.is_none(),
        "a half-populated row must not become a logout request"
    );
}

/// The instance-wide admin overview reads three nested windows per tenant
/// in a single aggregate. Counters must match the in-memory store, stay
/// inside their window, and never cross a tenant boundary (RLS).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_volume_counts_three_nested_windows_per_tenant() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool).await;
    let now = chrono::Utc::now();
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();

    let imported = |server_id, hours_ago: i64, status: &str, scope| {
        let at = now - chrono::Duration::hours(hours_ago);
        let mut message = import_for(server_id, at);
        message.scope = scope;
        message.deliveries[0].status = status.to_string();
        message
    };
    for message in [
        imported(f.server.id, 1, "Sent", MessageScope::Outgoing),
        imported(f.server.id, 2, "Sent", MessageScope::Incoming),
        imported(f.server.id, 72, "Bounced", MessageScope::Outgoing),
        imported(f.server.id, 480, "Held", MessageScope::Outgoing),
        imported(f.server.id, 24 * 45, "Sent", MessageScope::Outgoing),
        imported(other.id, 1, "HardFail", MessageScope::Outgoing),
    ] {
        ServerStore::import_message(&f.store, message)
            .await
            .unwrap();
    }

    let windows = camelmailer_core::VolumeWindows {
        day: now - chrono::Duration::hours(24),
        week: now - chrono::Duration::days(7),
        month: now - chrono::Duration::days(30),
    };
    let volume = ServerStore::message_volume(&f.store, f.server.id, windows)
        .await
        .unwrap();

    assert_eq!(volume.day.total, 2);
    assert_eq!(volume.day.outgoing, 1);
    assert_eq!(volume.day.incoming, 1);
    assert_eq!(volume.week.total, 3, "the three-day bounce joins");
    assert_eq!(volume.week.bounced, 1);
    assert_eq!(volume.month.total, 4, "the 45-day message stays out");
    assert_eq!(volume.month.held, 1);
    assert_eq!(volume.month.sent, 2);
    assert_eq!(volume.month.failed, 0);
    // The activity span covers the widest window only.
    let first = volume.first_message_at.expect("first message");
    let last = volume.last_message_at.expect("last message");
    assert!(
        first >= windows.month,
        "{first} is outside the month window"
    );
    assert!(last > windows.day, "{last} should be the newest message");

    // The other tenant's failure belongs to the other tenant.
    let other_volume = ServerStore::message_volume(&f.store, other.id, windows)
        .await
        .unwrap();
    assert_eq!(other_volume.month.total, 1);
    assert_eq!(other_volume.month.failed, 1);
    assert_eq!(other_volume.day.total, 1);
}

// ------------------------------------------- engagement + complaint webhooks

fn hook(server_id: camelmailer_core::Id, name: &str, events: &[&str]) -> NewWebhook {
    NewWebhook {
        server_id,
        name: name.into(),
        url: format!("https://{name}.example/hook"),
        all_events: events.is_empty(),
        sign: false,
        events: events.iter().map(|event| event.to_string()).collect(),
        headers: Default::default(),
    }
}

/// `(webhook_id, event, body)` of every queued webhook request, in id order.
async fn queued_webhooks(pool: &PgPool) -> Vec<(i64, String, serde_json::Value)> {
    sqlx::query("SELECT webhook_id, event, payload FROM webhook_requests ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.get::<i64, _>("webhook_id"),
                row.get::<String, _>("event"),
                serde_json::from_str(&row.get::<String, _>("payload")).unwrap(),
            )
        })
        .collect()
}

fn outgoing_for(server_id: camelmailer_core::Id, rcpt_to: &str) -> QueuedMessage {
    let mut message = message_for(server_id, rcpt_to);
    message.scope = MessageScope::Outgoing;
    message.tag = Some("welcome".into());
    message.raw_message = b"Message-ID: <hello-1@sender.example>\r\n\
        Subject: =?UTF-8?Q?Ol=C3=A1?=\r\n\r\nHello.\r\n"
        .to_vec();
    message
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_opens_and_clicks_queue_postal_engagement_webhooks() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());

    let opens_only = f
        .store
        .create_webhook(hook(f.server.id, "opens", &["MessageLoaded"]))
        .await
        .unwrap();
    let everything = f
        .store
        .create_webhook(hook(f.server.id, "everything", &[]))
        .await
        .unwrap();
    // subscribed to something else: gets nothing
    f.store
        .create_webhook(hook(f.server.id, "sent", &["MessageSent"]))
        .await
        .unwrap();

    let (message_id, token) = sink
        .insert_message_returning(&outgoing_for(f.server.id, "reader@dest.example"))
        .await
        .unwrap();
    let open_token = f
        .store
        .create_open_token(f.server.id, message_id)
        .await
        .unwrap();
    let (link_id, _) = sink
        .create_link(f.server.id, message_id, "https://example.com/offer")
        .await
        .unwrap();
    let click_token = f
        .store
        .create_click_token(
            f.server.id,
            message_id,
            link_id,
            "https://example.com/offer",
        )
        .await
        .unwrap();

    let open = f.store.resolve_token(&open_token).await.unwrap().unwrap();
    f.store
        .record_open(&open, "203.0.113.10", "Mail/1.0")
        .await
        .unwrap();
    // Postal semantics: every load fires, repeats included.
    f.store
        .record_open(&open, "203.0.113.10", "Mail/1.0")
        .await
        .unwrap();
    let click = f.store.resolve_token(&click_token).await.unwrap().unwrap();
    f.store
        .record_click(&click, "203.0.113.11", "Browser/2.0")
        .await
        .unwrap();

    let queued = queued_webhooks(&pool).await;
    let summary: Vec<(i64, &str)> = queued
        .iter()
        .map(|(webhook_id, event, _)| (*webhook_id, event.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![
            (opens_only.id as i64, "MessageLoaded"),
            (everything.id as i64, "MessageLoaded"),
            (opens_only.id as i64, "MessageLoaded"),
            (everything.id as i64, "MessageLoaded"),
            (everything.id as i64, "MessageLinkClicked"),
        ]
    );

    let (_, _, loaded) = &queued[0];
    assert_eq!(loaded["event"], "MessageLoaded");
    let payload = &loaded["payload"];
    assert_eq!(payload["ip_address"], "203.0.113.10");
    assert_eq!(payload["user_agent"], "Mail/1.0");
    assert!(payload["timestamp"].is_f64());
    let message = &payload["message"];
    assert_eq!(message["id"], message_id);
    assert_eq!(message["token"], token);
    assert_eq!(message["direction"], "outgoing");
    assert_eq!(message["message_id"], "hello-1@sender.example");
    assert_eq!(message["to"], "reader@dest.example");
    assert_eq!(message["from"], "sender@example.com");
    assert_eq!(message["subject"], "Olá");
    assert_eq!(message["tag"], "welcome");
    assert_eq!(message["spam_status"], "NotChecked");
    assert!(message["timestamp"].is_f64());

    let (_, _, clicked) = &queued[4];
    assert_eq!(clicked["payload"]["url"], "https://example.com/offer");
    assert_eq!(clicked["payload"]["ip_address"], "203.0.113.11");
    assert_eq!(clicked["payload"]["user_agent"], "Browser/2.0");
    assert_eq!(clicked["payload"]["message"]["id"], message_id);

    // the events themselves are still recorded
    assert_eq!(
        ServerStore::opens(&f.store, f.server.id, message_id)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feedback_complaints_resolve_without_an_unsubscribe_token() {
    use camelmailer_db::{FeedbackComplaint, FeedbackComplaintOutcome};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    f.store
        .create_webhook(hook(f.server.id, "complaints", &["MessageComplained"]))
        .await
        .unwrap();

    let (older_id, _) = sink
        .insert_message_returning(&outgoing_for(f.server.id, "jane@dest.example"))
        .await
        .unwrap();
    let mut newer = outgoing_for(f.server.id, "jane@dest.example");
    newer.raw_message =
        b"Message-ID: <newer@sender.example>\r\nSubject: Later\r\n\r\nHi\r\n".to_vec();
    let (newer_id, newer_token) = sink.insert_message_returning(&newer).await.unwrap();

    let abuse = |complaint: FeedbackComplaint| FeedbackComplaint {
        feedback_type: "abuse".into(),
        ..complaint
    };

    // 1) the engine message token wins
    let outcome = sink
        .record_feedback_complaint(
            f.server.id,
            &abuse(FeedbackComplaint {
                message_tokens: vec!["unknown".into(), newer_token.clone()],
                message_id: Some("hello-1@sender.example".into()),
                recipient: Some("someone@else.example".into()),
                user_agent: Some("Yahoo!-Mail-Feedback/2.0".into()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        FeedbackComplaintOutcome::Recorded {
            message_id: Some(newer_id),
            address: "jane@dest.example".into(),
            suppressed: false,
        }
    );

    // 2) then the original's Message-ID
    let outcome = sink
        .record_feedback_complaint(
            f.server.id,
            &abuse(FeedbackComplaint {
                message_id: Some("hello-1@sender.example".into()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        FeedbackComplaintOutcome::Recorded { message_id: Some(id), .. } if id == older_id
    ));

    // 3) then the most recent outgoing message to the recipient
    let outcome = sink
        .record_feedback_complaint(
            f.server.id,
            &abuse(FeedbackComplaint {
                recipient: Some("JANE@dest.example".into()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        FeedbackComplaintOutcome::Recorded { message_id: Some(id), .. } if id == newer_id
    ));

    // 4) a recipient with no message still fires, with `message: null`
    let outcome = sink
        .record_feedback_complaint(
            f.server.id,
            &abuse(FeedbackComplaint {
                recipient: Some("nobody@dest.example".into()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        FeedbackComplaintOutcome::Recorded {
            message_id: None,
            address: "nobody@dest.example".into(),
            suppressed: false,
        }
    );

    // 5) nothing to attribute it to: no webhook
    let outcome = sink
        .record_feedback_complaint(f.server.id, &abuse(FeedbackComplaint::default()))
        .await
        .unwrap();
    assert_eq!(outcome, FeedbackComplaintOutcome::NotMatched);

    let queued = queued_webhooks(&pool).await;
    assert_eq!(queued.len(), 4);
    assert!(queued
        .iter()
        .all(|(_, event, _)| event == "MessageComplained"));
    let first = &queued[0].2["payload"];
    assert_eq!(first["message"]["id"], newer_id);
    assert_eq!(first["message"]["message_id"], "newer@sender.example");
    assert_eq!(first["address"], "jane@dest.example");
    assert_eq!(first["feedback_type"], "abuse");
    assert_eq!(first["user_agent"], "Yahoo!-Mail-Feedback/2.0");
    assert!(first["timestamp"].is_f64());
    assert_eq!(queued[1].2["payload"]["message"]["id"], older_id);
    assert!(queued[1].2["payload"]["user_agent"].is_null());
    assert!(queued[3].2["payload"]["message"].is_null());
    assert_eq!(queued[3].2["payload"]["address"], "nobody@dest.example");

    // None of the fallback paths writes a suppression.
    assert!(
        !ServerStore::address_suppressed(&f.store, f.server.id, "jane@dest.example", None)
            .await
            .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feedback_complaints_with_an_unsubscribe_token_suppress_and_fire() {
    use camelmailer_core::NewStream;
    use camelmailer_db::{FeedbackComplaint, FeedbackComplaintOutcome};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    f.store
        .create_webhook(hook(f.server.id, "everything", &[]))
        .await
        .unwrap();
    let stream = ServerStore::create_stream(
        &f.store,
        NewStream {
            server_id: f.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();
    let token = ServerStore::create_unsubscribe_token(
        &f.store,
        f.server.id,
        Some(stream.id),
        "r@dest.example",
    )
    .await
    .unwrap();
    let (message_id, _) = sink
        .insert_message_returning(&outgoing_for(f.server.id, "r@dest.example"))
        .await
        .unwrap();

    let outcome = sink
        .record_feedback_complaint(
            f.server.id,
            &FeedbackComplaint {
                feedback_type: "abuse".into(),
                unsubscribe_token: Some(token),
                message_id: Some("hello-1@sender.example".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        FeedbackComplaintOutcome::Recorded {
            message_id: Some(message_id),
            address: "r@dest.example".into(),
            suppressed: true,
        }
    );
    assert!(ServerStore::address_suppressed(
        &f.store,
        f.server.id,
        "r@dest.example",
        Some(stream.id)
    )
    .await
    .unwrap());
    let queued = queued_webhooks(&pool).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].1, "MessageComplained");
    assert_eq!(queued[0].2["payload"]["message"]["id"], message_id);
}

// ------------------------------------------- organization quota (0047)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn organization_policy_round_trips_and_defaults_to_unlimited() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let policy = f
        .store
        .organization_policy(f.organization.id)
        .await
        .unwrap();
    assert_eq!(policy, camelmailer_core::OrganizationPolicy::default());

    let set = camelmailer_core::OrganizationPolicy {
        monthly_send_limit: Some(5000),
        suspended: true,
        suspension_reason: Some("Unpaid".into()),
        retention: camelmailer_core::RetentionOverrides {
            message_content_days: Some(30),
            message_metadata_days: Some(0),
            webhook_log_days: None,
            dmarc_report_days: Some(90),
        },
    };
    f.store
        .set_organization_policy(f.organization.id, &set)
        .await
        .unwrap();
    assert_eq!(
        f.store
            .organization_policy(f.organization.id)
            .await
            .unwrap(),
        set
    );
    // The sync view used by the SMTP session agrees.
    let store = f.store.clone();
    let org_id = f.organization.id;
    let sync = tokio::task::spawn_blocking(move || store.send_policy_for_organization(org_id))
        .await
        .unwrap();
    assert_eq!(sync, set);
    assert!(f
        .store
        .set_organization_policy(999_999, &set)
        .await
        .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outgoing_mail_counts_per_organization_and_month_across_servers() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    for (server, rcpt) in [(f.server.id, "a@d.example"), (other.id, "b@d.example")] {
        let mut message = message_for(server, rcpt);
        message.scope = MessageScope::Outgoing;
        f.store.store_outgoing(message).await.unwrap();
    }
    // Incoming mail is not a send.
    f.store
        .store_outgoing(message_for(f.server.id, "in@d.example"))
        .await
        .unwrap();
    let month = camelmailer_core::UsageMonth::current();
    assert_eq!(
        f.store
            .organization_send_usage(f.organization.id, month)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        f.store
            .organization_send_usage(
                f.organization.id,
                camelmailer_core::UsageMonth::parse("2001-01").unwrap()
            )
            .await
            .unwrap(),
        0
    );
    let store = f.store.clone();
    let org_id = f.organization.id;
    let sync = tokio::task::spawn_blocking(move || store.organization_month_usage(org_id))
        .await
        .unwrap();
    assert_eq!(sync, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_thresholds_queue_one_lifecycle_event_each_per_month() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    f.store
        .set_organization_policy(
            f.organization.id,
            &camelmailer_core::OrganizationPolicy {
                monthly_send_limit: Some(5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let queue = camelmailer_db::PgLifecycleQueue::new(pool.clone(), 1);
    for index in 0..6 {
        let mut message = message_for(f.server.id, &format!("r{index}@d.example"));
        message.scope = MessageScope::Outgoing;
        f.store.store_outgoing(message).await.unwrap();
        let expected = match index {
            0..=2 => 0, // 1..3 of 5
            3 => 1,     // 4 of 5 = 80 %
            _ => 2,     // 5 and 6 of 5: 100 % fires once
        };
        assert_eq!(
            queue.pending().await.unwrap().len(),
            expected,
            "after {index}"
        );
    }
    let pending = queue.pending().await.unwrap();
    let first: serde_json::Value = serde_json::from_str(&pending[0].payload).unwrap();
    assert_eq!(pending[0].event, "organization.usage_threshold");
    assert_eq!(first["data"]["threshold"], serde_json::json!(80));
    assert_eq!(first["data"]["sent"], serde_json::json!(4));
    assert_eq!(
        first["data"]["organization"]["permalink"],
        serde_json::json!("example-org")
    );
    assert_eq!(first["id"], serde_json::json!(pending[0].uuid));
    let second: serde_json::Value = serde_json::from_str(&pending[1].payload).unwrap();
    assert_eq!(second["data"]["threshold"], serde_json::json!(100));

    // Deleting the organization keeps the outbox (no foreign key) and drops
    // its counters.
    f.store
        .delete_organization(f.organization.id)
        .await
        .unwrap();
    assert_eq!(queue.pending().await.unwrap().len(), 2);
    let counters: i64 = sqlx::query_scalar("SELECT count(*) FROM organization_send_counters")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(counters, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lifecycle_queue_dequeues_retries_and_completes() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let event = camelmailer_core::LifecycleEvent::new(
        camelmailer_core::lifecycle::ORGANIZATION_CREATED,
        serde_json::json!({ "organization": { "permalink": "x" } }),
    );
    f.store.enqueue_lifecycle_event(&event).await.unwrap();
    let queue = camelmailer_db::PgLifecycleQueue::new(pool.clone(), 1);
    let row = queue.dequeue("w1").await.unwrap().unwrap();
    assert_eq!(row.uuid, event.id);
    assert_eq!(row.payload, event.body());
    // Locked: a second worker sees nothing.
    assert!(queue.dequeue("w2").await.unwrap().is_none());
    // Only the worker holding the row may reschedule it.
    assert!(!queue
        .retry(row.id, row.attempts, "HTTP 500", "w2")
        .await
        .unwrap());
    assert!(queue
        .retry(row.id, row.attempts, "HTTP 500", "w1")
        .await
        .unwrap());
    // Backed off: not ready yet.
    assert!(queue.dequeue("w2").await.unwrap().is_none());
    assert_eq!(queue.pending().await.unwrap()[0].attempts, 1);
    // Released by the retry: w1 no longer holds it.
    assert!(!queue.complete(row.id, "w1").await.unwrap());
    sqlx::query("UPDATE lifecycle_events SET retry_after = NULL")
        .execute(&pool)
        .await
        .unwrap();
    let row = queue.dequeue("w2").await.unwrap().unwrap();
    assert!(queue.complete(row.id, "w2").await.unwrap());
    assert!(queue.pending().await.unwrap().is_empty());
    f.store.enqueue_lifecycle_event(&event.clone()).await.ok();
    assert_eq!(queue.discard_all().await.unwrap(), 1);
}

async fn second_server(f: &PgFixtures, permalink: &str) -> camelmailer_core::Server {
    f.store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: permalink.into(),
            permalink: permalink.into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dequeue_takes_turns_between_servers() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let quiet = second_server(&f, "quiet").await;
    let queue = camelmailer_db::PgQueue::new(pool.clone());

    // One server queues a large send first, the other one mail after it.
    for n in 0..50 {
        queue
            .enqueue(10_000 + n, f.server.id, "bulk.example")
            .await
            .unwrap();
    }
    queue
        .enqueue(20_000, quiet.id, "reset.example")
        .await
        .unwrap();

    // The quiet server's mail is delivered second, not 51st.
    let first = queue.dequeue("w").await.unwrap().unwrap();
    let second = queue.dequeue("w").await.unwrap().unwrap();
    assert_eq!(first.server_id, f.server.id);
    assert_eq!(second.message_id, 20_000);

    // With only one server left, the queue drains in order.
    let mut rest = Vec::new();
    while let Some(row) = queue.dequeue("w").await.unwrap() {
        rest.push(row.message_id);
    }
    assert_eq!(rest, (10_001..10_050).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dequeue_delivers_transactional_mail_before_bulk_within_a_server() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let queue = camelmailer_db::PgQueue::new(pool.clone());

    for n in 0..5 {
        queue
            .enqueue_with_kind(30_000 + n, f.server.id, "list.example", true)
            .await
            .unwrap();
    }
    queue
        .enqueue_with_kind(40_000, f.server.id, "user.example", false)
        .await
        .unwrap();

    assert_eq!(
        queue.dequeue("w").await.unwrap().unwrap().message_id,
        40_000
    );
    assert_eq!(
        queue.dequeue("w").await.unwrap().unwrap().message_id,
        30_000
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_filtered_worker_serves_only_its_part_of_the_queue() {
    use camelmailer_db::{QueueFilter, QueueKind};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other = second_server(&f, "other").await;
    let all = camelmailer_db::PgQueue::new(pool.clone());
    all.enqueue_with_kind(1, f.server.id, "a.example", false)
        .await
        .unwrap();
    all.enqueue_with_kind(2, f.server.id, "a.example", true)
        .await
        .unwrap();
    all.enqueue_with_kind(3, other.id, "b.example", false)
        .await
        .unwrap();

    let only_other = camelmailer_db::PgQueue::new(pool.clone()).with_filter(QueueFilter {
        servers: Some(vec![other.id]),
        ..QueueFilter::default()
    });
    assert_eq!(
        only_other.dequeue("w").await.unwrap().unwrap().message_id,
        3
    );
    assert!(only_other.dequeue("w").await.unwrap().is_none());

    let bulk_elsewhere = camelmailer_db::PgQueue::new(pool.clone()).with_filter(QueueFilter {
        exclude_servers: vec![other.id],
        kind: QueueKind::Bulk,
        ..QueueFilter::default()
    });
    assert_eq!(
        bulk_elsewhere
            .dequeue("w")
            .await
            .unwrap()
            .unwrap()
            .message_id,
        2
    );
    assert!(bulk_elsewhere.dequeue("w").await.unwrap().is_none());

    let transactional = camelmailer_db::PgQueue::new(pool.clone()).with_filter(QueueFilter {
        kind: QueueKind::Transactional,
        ..QueueFilter::default()
    });
    assert_eq!(
        transactional
            .dequeue("w")
            .await
            .unwrap()
            .unwrap()
            .message_id,
        1
    );
    assert!(transactional.dequeue("w").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_dequeues_never_hand_out_a_row_twice() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other = second_server(&f, "other").await;
    let queue = camelmailer_db::PgQueue::new(pool.clone());
    for n in 0..40 {
        let server = if n % 2 == 0 { f.server.id } else { other.id };
        queue
            .enqueue(50_000 + n, server, "x.example")
            .await
            .unwrap();
    }

    let mut tasks = tokio::task::JoinSet::new();
    for worker in 0..4 {
        let queue = queue.clone();
        tasks.spawn(async move {
            let mut got = Vec::new();
            while let Some(row) = queue.dequeue(&format!("w{worker}")).await.unwrap() {
                got.push(row.id);
            }
            got
        });
    }
    let mut all = Vec::new();
    while let Some(got) = tasks.join_next().await {
        all.extend(got.unwrap());
    }
    all.sort_unstable();
    let before = all.len();
    all.dedup();
    assert_eq!(all.len(), before, "a row was dequeued twice");
    assert_eq!(all.len(), 40);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broadcast_and_campaign_mail_is_queued_as_bulk() {
    use camelmailer_core::{NewStream, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let broadcast = ServerStore::create_stream(
        &f.store,
        NewStream {
            server_id: f.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();
    let sink = PgMessageSink::new(f.store.clone());
    let transactional = sink
        .insert_message(&message_for(f.server.id, "user@dest.example"))
        .await
        .unwrap();
    let newsletter = sink
        .insert_message(&QueuedMessage {
            stream_id: Some(broadcast.id),
            ..message_for(f.server.id, "list@dest.example")
        })
        .await
        .unwrap();
    let campaign = sink
        .insert_message(&message_for(f.server.id, "campaign@dest.example"))
        .await
        .unwrap();
    ServerStore::set_message_campaign(&f.store, f.server.id, campaign, 7)
        .await
        .unwrap();

    let bulk = |id: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, bool>("SELECT bulk FROM queued_messages WHERE message_id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert!(!bulk(transactional).await);
    assert!(bulk(newsletter).await);
    assert!(bulk(campaign).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_scope_permalinks_resolve_or_fail_loudly() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;

    let ids = camelmailer_db::resolve_server_permalinks(
        &pool,
        &["example-org/example-server".to_string()],
    )
    .await
    .unwrap();
    assert_eq!(ids, vec![f.server.id]);
    assert!(
        camelmailer_db::resolve_server_permalinks(&pool, &["example-org/nope".to_string()])
            .await
            .is_err()
    );
    assert!(
        camelmailer_db::resolve_server_permalinks(&pool, &["no-slash".to_string()])
            .await
            .is_err()
    );
}

/// Change a message row inside its server's RLS context (`set` is the SET
/// clause; test-only, the values are literals of the test).
async fn set_message(pool: &PgPool, server_id: camelmailer_core::Id, id: i64, set: &str) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(server_id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let changed = sqlx::query(&format!("UPDATE messages SET {set} WHERE id = $1"))
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(changed, 1, "{set}");
    tx.commit().await.unwrap();
}

/// A row of the delivery queue for a message: attempts, whether it is due,
/// and whether it counts as bulk. `None` when the message is not queued.
async fn queue_row(pool: &PgPool, message_id: i64) -> Option<(i32, bool, bool)> {
    sqlx::query(
        "SELECT attempts, (retry_after IS NULL OR retry_after <= now()) AS due, bulk
         FROM queued_messages WHERE message_id = $1",
    )
    .bind(message_id)
    .fetch_optional(pool)
    .await
    .unwrap()
    .map(|row| (row.get("attempts"), row.get("due"), row.get("bulk")))
}

#[tokio::test]
async fn an_outgoing_message_is_sent_again_on_request() {
    use camelmailer_core::NewStream;
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    let broadcast = ServerStore::create_stream(
        &f.store,
        NewStream {
            server_id: f.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();
    let mut outgoing = message_for(f.server.id, "rainer@dest.example");
    outgoing.scope = MessageScope::Outgoing;
    let id = sink.insert_message(&outgoing).await.unwrap();

    // Waiting for its next attempt: due at once, the attempt count stays.
    sqlx::query(
        "UPDATE queued_messages SET attempts = 7, retry_after = now() + interval '8 hours'
         WHERE message_id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    set_message(&pool, f.server.id, id, "status = 'SoftFail'").await;
    let OutboundRetry::Requeued(record) = f
        .store
        .retry_outbound_message(f.server.id, id)
        .await
        .unwrap()
    else {
        panic!("a soft-failed message must be requeued");
    };
    assert_eq!(record.status, "Pending");
    assert_eq!(queue_row(&pool, id).await, Some((7, true, false)));

    // A row a worker holds right now is left to it.
    sqlx::query(
        "UPDATE queued_messages SET locked_by = 'worker-1', locked_at = now(),
                retry_after = now() + interval '1 hour' WHERE message_id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(
        f.store
            .retry_outbound_message(f.server.id, id)
            .await
            .unwrap(),
        OutboundRetry::Requeued(_)
    ));
    let locked: (Option<String>, bool) = sqlx::query_as(
        "SELECT locked_by, retry_after > now() FROM queued_messages WHERE message_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(locked, (Some("worker-1".into()), true));

    // Given up on: no queue row left; it goes back with a fresh count, and a
    // broadcast-stream message as bulk.
    sqlx::query("DELETE FROM queued_messages WHERE message_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    set_message(
        &pool,
        f.server.id,
        id,
        &format!("status = 'HardFail', stream_id = {}", broadcast.id),
    )
    .await;
    assert!(matches!(
        f.store
            .retry_outbound_message(f.server.id, id)
            .await
            .unwrap(),
        OutboundRetry::Requeued(_)
    ));
    assert_eq!(queue_row(&pool, id).await, Some((0, true, true)));
    let domain: String =
        sqlx::query_scalar("SELECT domain FROM queued_messages WHERE message_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(domain, "dest.example");

    // Delivered, bounced or held: refused, nothing queued.
    for status in ["Sent", "Bounced", "Held"] {
        sqlx::query("DELETE FROM queued_messages WHERE message_id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        set_message(&pool, f.server.id, id, &format!("status = '{status}'")).await;
        assert_eq!(
            f.store
                .retry_outbound_message(f.server.id, id)
                .await
                .unwrap(),
            OutboundRetry::NotRetryable {
                status: status.into()
            }
        );
        assert_eq!(queue_row(&pool, id).await, None);
    }

    // Content removed by retention: nothing to send.
    set_message(
        &pool,
        f.server.id,
        id,
        "status = 'HardFail', raw_message = ''::bytea, content_purged_at = now()",
    )
    .await;
    assert_eq!(
        f.store
            .retry_outbound_message(f.server.id, id)
            .await
            .unwrap(),
        OutboundRetry::ContentPurged
    );
    assert_eq!(queue_row(&pool, id).await, None);

    // Another server cannot reach it, and an incoming message is not an
    // outgoing one.
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other-retry".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    assert_eq!(
        f.store.retry_outbound_message(other.id, id).await.unwrap(),
        OutboundRetry::NotFound
    );
    let incoming = sink
        .insert_message(&message_for(f.server.id, "support@tenant-a.example"))
        .await
        .unwrap();
    assert_eq!(
        f.store
            .retry_outbound_message(f.server.id, incoming)
            .await
            .unwrap(),
        OutboundRetry::NotFound
    );
}

/// Whether a message's queue row is a manual release. `None` when the
/// message is not queued.
async fn queue_row_manual(pool: &PgPool, message_id: i64) -> Option<bool> {
    sqlx::query_scalar("SELECT manual FROM queued_messages WHERE message_id = $1")
        .bind(message_id)
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_held_message_is_released_as_a_manual_queue_row() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    let mut outgoing = message_for(f.server.id, "rainer@dest.example");
    outgoing.scope = MessageScope::Outgoing;
    let id = sink.insert_message(&outgoing).await.unwrap();
    // queued by the pipeline: not manual
    assert_eq!(queue_row_manual(&pool, id).await, Some(false));

    // A hold completes the queue row.
    sqlx::query("DELETE FROM queued_messages WHERE message_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    set_message(&pool, f.server.id, id, "status = 'Held', held = TRUE").await;

    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other-release".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    assert_eq!(
        f.store.release_held_message(other.id, id).await.unwrap(),
        OutboundRelease::NotFound
    );
    assert_eq!(queue_row(&pool, id).await, None);

    let OutboundRelease::Released(record) =
        f.store.release_held_message(f.server.id, id).await.unwrap()
    else {
        panic!("a held message must be released");
    };
    assert_eq!(record.status, "Pending");
    assert!(!record.held);
    assert_eq!(queue_row(&pool, id).await, Some((0, true, false)));
    assert_eq!(queue_row_manual(&pool, id).await, Some(true));

    // Released, it is no longer held.
    assert_eq!(
        f.store.release_held_message(f.server.id, id).await.unwrap(),
        OutboundRelease::NotHeld {
            status: "Pending".into()
        }
    );

    // Content removed by retention: nothing to send, nothing queued.
    sqlx::query("DELETE FROM queued_messages WHERE message_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    set_message(
        &pool,
        f.server.id,
        id,
        "status = 'Held', raw_message = ''::bytea, content_purged_at = now()",
    )
    .await;
    assert_eq!(
        f.store.release_held_message(f.server.id, id).await.unwrap(),
        OutboundRelease::ContentPurged
    );
    assert_eq!(queue_row(&pool, id).await, None);

    // An incoming message is released through the inbound endpoints.
    let incoming = sink
        .insert_message(&message_for(f.server.id, "support@tenant-a.example"))
        .await
        .unwrap();
    set_message(&pool, f.server.id, incoming, "status = 'Held'").await;
    assert_eq!(
        f.store
            .release_held_message(f.server.id, incoming)
            .await
            .unwrap(),
        OutboundRelease::Incoming
    );
}

#[tokio::test]
async fn deleting_a_held_message_removes_what_retention_would() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    let mut outgoing = message_for(f.server.id, "rainer@dest.example");
    outgoing.scope = MessageScope::Outgoing;
    let held = sink.insert_message(&outgoing).await.unwrap();
    let sent = sink.insert_message(&outgoing).await.unwrap();
    sink.record_delivery(
        f.server.id,
        held,
        "Held",
        "recipient is on the suppression list",
        "",
        false,
        None,
    )
    .await
    .unwrap();
    set_message(&pool, f.server.id, sent, "status = 'Sent'").await;
    // a bounce that points at the held message keeps its row
    let bounce = sink
        .insert_message(&message_for(f.server.id, "rp@tenant-a.example"))
        .await
        .unwrap();
    set_message(
        &pool,
        f.server.id,
        bounce,
        &format!("bounce_for_id = {held}"),
    )
    .await;
    assert!(queue_row(&pool, held).await.is_some());

    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other-delete".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    assert_eq!(
        f.store.delete_held_message(other.id, held).await.unwrap(),
        HeldDeletion::NotFound
    );
    assert_eq!(
        f.store
            .delete_held_message(f.server.id, sent)
            .await
            .unwrap(),
        HeldDeletion::NotHeld {
            status: "Sent".into()
        }
    );
    assert_eq!(
        f.store
            .delete_held_message(f.server.id, bounce)
            .await
            .unwrap(),
        HeldDeletion::Incoming
    );

    assert_eq!(
        f.store
            .delete_held_message(f.server.id, held)
            .await
            .unwrap(),
        HeldDeletion::Deleted
    );
    assert!(ServerStore::message(&f.store, f.server.id, held)
        .await
        .unwrap()
        .is_none());
    assert!(ServerStore::deliveries(&f.store, f.server.id, held)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(queue_row(&pool, held).await, None);
    let bounce_record = ServerStore::message(&f.store, f.server.id, bounce)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bounce_record.bounce_for_id, None);
    assert!(ServerStore::message(&f.store, f.server.id, sent)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn outgoing_ids_by_status_page_by_id_inside_the_tenant() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    let mut outgoing = message_for(f.server.id, "rainer@dest.example");
    outgoing.scope = MessageScope::Outgoing;
    let mut held = Vec::new();
    for _ in 0..3 {
        let id = sink.insert_message(&outgoing).await.unwrap();
        set_message(&pool, f.server.id, id, "status = 'Held'").await;
        held.push(id);
    }
    let soft = sink.insert_message(&outgoing).await.unwrap();
    set_message(&pool, f.server.id, soft, "status = 'SoftFail'").await;
    let incoming = sink
        .insert_message(&message_for(f.server.id, "support@tenant-a.example"))
        .await
        .unwrap();
    set_message(&pool, f.server.id, incoming, "status = 'Held'").await;

    let first = f
        .store
        .outgoing_message_ids(f.server.id, "Held", 0, 2)
        .await
        .unwrap();
    assert_eq!(first, held[..2]);
    let rest = f
        .store
        .outgoing_message_ids(f.server.id, "Held", first[1], 2)
        .await
        .unwrap();
    assert_eq!(rest, held[2..]);
    assert_eq!(
        f.store
            .outgoing_message_ids(f.server.id, "SoftFail", 0, 10)
            .await
            .unwrap(),
        vec![soft]
    );
    // RLS keeps another server's view empty
    assert!(f
        .store
        .outgoing_message_ids(f.server.id + 1000, "Held", 0, 10)
        .await
        .unwrap()
        .is_empty());
}

/// Issue #81: `complete`, `retry` and `defer` change a queue row only while
/// the calling worker still holds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_changes_need_the_worker_that_holds_the_row() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    let mut message = message_for(f.server.id, "user@dest.example");
    message.scope = MessageScope::Outgoing;
    sink.insert_message(&message).await.unwrap();
    let queue = camelmailer_db::PgQueue::new(pool.clone());
    let row = queue.dequeue("w1").await.unwrap().unwrap();

    assert!(!queue.complete(row.id, "w2").await.unwrap());
    assert!(!queue.retry(row.id, 0, "w2").await.unwrap());
    assert!(!queue.defer(row.id, "w2", 60, None).await.unwrap());
    let (locked_by, attempts): (Option<String>, i32) =
        sqlx::query_as("SELECT locked_by, attempts FROM queued_messages WHERE id = $1")
            .bind(row.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((locked_by.as_deref(), attempts), (Some("w1"), 0));

    assert!(queue.retry(row.id, 0, "w1").await.unwrap());
    queue.clear_backoff().await.unwrap();
    let row = queue.dequeue("w2").await.unwrap().unwrap();
    assert!(!queue.complete(row.id, "w1").await.unwrap());
    assert!(queue.complete(row.id, "w2").await.unwrap());
    assert_eq!(queue.queue_size().await.unwrap(), 0);
}

/// Issue #81: `record_outbound_delivery` records nothing for a queue row the
/// worker no longer holds, and records as before for one it holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_outbound_delivery_needs_the_worker_that_holds_the_row() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    let mut message = message_for(f.server.id, "user@dest.example");
    message.scope = MessageScope::Outgoing;
    let message_id = sink.insert_message(&message).await.unwrap();
    let queue = camelmailer_db::PgQueue::new(pool.clone());
    let row = queue.dequeue("w1").await.unwrap().unwrap();
    let payload = serde_json::json!({ "message": { "id": message_id } });

    for action in [
        camelmailer_db::OutboundQueueAction::Complete,
        camelmailer_db::OutboundQueueAction::Retry { attempts: 0 },
    ] {
        let recorded = sink
            .record_outbound_delivery(
                f.server.id,
                message_id,
                row.id,
                "w2",
                "Sent",
                "message accepted by the remote server",
                "250 OK",
                true,
                None,
                action,
                "MessageSent",
                &payload,
            )
            .await
            .unwrap();
        assert_eq!(recorded, camelmailer_db::OutboundRecord::NotOwner);
    }
    let stored = sink
        .message_by_id(f.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Pending");
    assert!(sink
        .deliveries_for_message(f.server.id, message_id)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(queue.queue_size().await.unwrap(), 1);

    let recorded = sink
        .record_outbound_delivery(
            f.server.id,
            message_id,
            row.id,
            "w1",
            "SoftFail",
            "temporary delivery failure",
            "451 later",
            false,
            None,
            camelmailer_db::OutboundQueueAction::Retry { attempts: 0 },
            "MessageDelayed",
            &payload,
        )
        .await
        .unwrap();
    assert!(recorded.delivery_id().is_some());
    let (locked_by, attempts): (Option<String>, i32) =
        sqlx::query_as("SELECT locked_by, attempts FROM queued_messages WHERE id = $1")
            .bind(row.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((locked_by, attempts), (None, 1));

    // Released by the retry: the worker that held it cannot record again.
    let recorded = sink
        .record_outbound_delivery(
            f.server.id,
            message_id,
            row.id,
            "w1",
            "Sent",
            "message accepted by the remote server",
            "250 OK",
            true,
            None,
            camelmailer_db::OutboundQueueAction::Complete,
            "MessageSent",
            &payload,
        )
        .await
        .unwrap();
    assert_eq!(recorded, camelmailer_db::OutboundRecord::NotOwner);
}

/// Issue #81: the webhook queue checks the owner as the delivery queue does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_queue_changes_need_the_worker_that_holds_the_row() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    f.store
        .create_webhook(NewWebhook::all(
            f.server.id,
            "events",
            "https://hooks.example.test/x",
            false,
        ))
        .await
        .unwrap();
    let mut message = message_for(f.server.id, "user@dest.example");
    message.scope = MessageScope::Outgoing;
    let message_id = sink.insert_message(&message).await.unwrap();
    let queue = camelmailer_db::PgQueue::new(pool.clone());
    let row = queue.dequeue("w1").await.unwrap().unwrap();
    sink.record_outbound_delivery(
        f.server.id,
        message_id,
        row.id,
        "w1",
        "Sent",
        "accepted",
        "250 OK",
        true,
        None,
        camelmailer_db::OutboundQueueAction::Complete,
        "MessageSent",
        &serde_json::json!({ "message": { "id": message_id } }),
    )
    .await
    .unwrap();
    let webhooks = camelmailer_db::PgWebhookQueue::new(pool.clone());
    let request = webhooks.dequeue("w1").await.unwrap().unwrap();
    assert!(!webhooks.complete(request.id, "w2").await.unwrap());
    assert!(!webhooks.retry(request.id, 0, "w2").await.unwrap());
    assert!(webhooks.retry(request.id, 0, "w1").await.unwrap());
    assert!(!webhooks.complete(request.id, "w1").await.unwrap());
}

/// The cluster topology: registration upserts and keeps started_at, a
/// graceful stop is recorded and undone by the next registration, old
/// entries are pruned, and the leases each worker holds are counted per
/// queue by its lock id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_nodes_register_stop_prune_and_count_leases() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let node = camelmailer_core::NodeRegistration {
        instance_id: "worker-abc".into(),
        role: "worker".into(),
        node_name: "mail-1".into(),
        version: "0.15.0".into(),
        details: serde_json::json!({ "threads": 4 }),
    };
    f.store.register_node(&node).await.unwrap();
    let first = f.store.list_cluster_nodes().await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].details["threads"], 4);

    f.store
        .mark_node_stopped("worker-abc", "worker")
        .await
        .unwrap();
    assert!(f.store.list_cluster_nodes().await.unwrap()[0]
        .stopped_at
        .is_some());
    let mut again = node.clone();
    again.version = "0.15.1".into();
    f.store.register_node(&again).await.unwrap();
    let listed = f.store.list_cluster_nodes().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].stopped_at.is_none());
    assert_eq!(listed[0].version, "0.15.1");
    assert_eq!(listed[0].started_at, first[0].started_at);

    // A row the worker holds in the delivery queue.
    let sink = PgMessageSink::new(f.store.clone());
    let mut message = message_for(f.server.id, "user@dest.example");
    message.scope = MessageScope::Outgoing;
    sink.insert_message(&message).await.unwrap();
    let queue = camelmailer_db::PgQueue::new(pool.clone());
    queue.dequeue("worker-abc").await.unwrap().unwrap();
    let leases = f.store.cluster_leases().await.unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].locked_by, "worker-abc");
    assert_eq!(leases[0].queued_messages, 1);
    assert_eq!(leases[0].webhook_requests, 0);
    assert!(leases[0].oldest_lock_at.is_some());

    // Stopped entries go after `stopped_hours`, the others after
    // `unseen_days` without a heartbeat.
    let mut stopped = node.clone();
    stopped.instance_id = "worker-old".into();
    f.store.register_node(&stopped).await.unwrap();
    f.store
        .mark_node_stopped("worker-old", "worker")
        .await
        .unwrap();
    assert_eq!(f.store.prune_cluster_nodes(7, 24).await.unwrap(), 0);
    sqlx::query(
        "UPDATE cluster_nodes SET stopped_at = now() - interval '25 hours'
         WHERE instance_id = 'worker-old'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(f.store.prune_cluster_nodes(7, 24).await.unwrap(), 1);
    assert_eq!(f.store.list_cluster_nodes().await.unwrap().len(), 1);

    sqlx::query("UPDATE cluster_nodes SET last_seen_at = now() - interval '8 days'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(f.store.prune_cluster_nodes(7, 24).await.unwrap(), 1);
    assert!(f.store.list_cluster_nodes().await.unwrap().is_empty());
}

/// `DeliveryStatsStore` on Postgres behaves like the MemoryStore test in
/// camelmailer-core: counters per day/address/provider, complaints credited
/// through the message source, pruning.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_counters_add_up_and_complaints_reach_the_sending_address() {
    use camelmailer_core::{DeliveryKind, DeliveryStatsStore, IpDeliveryRecord, ProviderGroup};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let store = PgStore::new(pool.clone());
    let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 14).unwrap();
    let record = |kind, message_id, policy_block| IpDeliveryRecord {
        day,
        source_ip: "203.0.113.5".into(),
        ip_address_id: Some(3),
        provider: ProviderGroup::microsoft(),
        kind,
        policy_block,
        server_id: 1,
        message_id,
    };
    store
        .record_ip_delivery(&record(DeliveryKind::Sent, 1, false))
        .await
        .unwrap();
    store
        .record_ip_delivery(&record(DeliveryKind::Sent, 2, false))
        .await
        .unwrap();
    store
        .record_ip_delivery(&record(DeliveryKind::Bounced, 3, true))
        .await
        .unwrap();
    store
        .record_ip_delivery(&record(DeliveryKind::Deferred, 4, false))
        .await
        .unwrap();
    let mut google = record(DeliveryKind::Sent, 5, false);
    google.provider = ProviderGroup::google();
    store.record_ip_delivery(&google).await.unwrap();

    let at = chrono::DateTime::parse_from_rfc3339("2026-11-15T08:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let credited = store.record_ip_complaint(2, at).await.unwrap().unwrap();
    assert_eq!(credited.provider, ProviderGroup::microsoft());
    assert_eq!(credited.ip_address_id, Some(3));
    assert!(store.record_ip_complaint(3, at).await.unwrap().is_none());

    let stats = store
        .ip_delivery_stats(chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap())
        .await
        .unwrap();
    assert_eq!(stats.len(), 3);
    let ms = stats
        .iter()
        .find(|s| s.provider == ProviderGroup::microsoft() && s.day == day)
        .unwrap();
    assert_eq!(
        (ms.sent, ms.deferred, ms.bounced, ms.policy_blocks),
        (2, 1, 1, 1)
    );
    assert_eq!(stats.iter().map(|s| s.complaints).sum::<i64>(), 1);

    // Sources carry the database clock of their insert, so prune them with a
    // cutoff after "now" rather than the fixed complaint time.
    let removed = store
        .prune_delivery_stats(
            chrono::NaiveDate::from_ymd_opt(2026, 11, 15).unwrap(),
            chrono::Utc::now() + chrono::Duration::days(1),
        )
        .await
        .unwrap();
    assert_eq!(removed, 2 + 3);
}

/// `WarmupStore` on Postgres, in lockstep with the MemoryStore test in
/// camelmailer-core: reservations stop at the allowance and while paused,
/// optimistic concurrency, inherited settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warmup_reservations_settings_and_state_on_postgres() {
    use camelmailer_core::{
        ProviderGroup, WarmupLogEntry, WarmupMode, WarmupProfile, WarmupState, WarmupStatus,
        WarmupStore,
    };
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let store = PgStore::new(pool.clone());
    let ip_pool = store.create_ip_pool("Main", true).await.unwrap();
    let address = store
        .create_ip_address(camelmailer_core::NewIpAddress {
            ip_pool_id: ip_pool.id,
            ipv4: "203.0.113.5".into(),
            ipv6: None,
            hostname: "out1.example.com".into(),
            priority: 100,
        })
        .await
        .unwrap();
    let profile = WarmupProfile::uniform(2, 2.0, 100);
    let initial = WarmupState::initial(
        address.id,
        ProviderGroup::google(),
        &profile.ramp(&ProviderGroup::google()),
    );
    let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 14).unwrap();
    let now = chrono::Utc::now();
    for expected in [true, true, false] {
        assert_eq!(
            store
                .try_reserve_warmup(address.id, ProviderGroup::google(), day, &initial, now)
                .await
                .unwrap(),
            expected
        );
    }
    assert!(store
        .try_reserve_warmup(address.id, ProviderGroup::yahoo(), day, &initial, now)
        .await
        .unwrap());
    assert_eq!(
        store.warmup_usage(day).await.unwrap(),
        vec![
            (address.id, ProviderGroup::google(), 2),
            (address.id, ProviderGroup::yahoo(), 1)
        ]
    );

    let mut state = store
        .warmup_states()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.provider == ProviderGroup::google())
        .unwrap();
    assert_eq!(state.version, 1);
    state.status = WarmupStatus::Paused;
    state.paused_until = Some(now + chrono::Duration::hours(1));
    let entry = WarmupLogEntry {
        ip_address_id: address.id,
        provider: Some(ProviderGroup::google()),
        decision: "brake".into(),
        reason: "test".into(),
        allowance_before: Some(2),
        allowance_after: Some(2),
        created_at: now,
    };
    assert!(store.save_warmup_state(&state, Some(&entry)).await.unwrap());
    assert!(
        !store.save_warmup_state(&state, None).await.unwrap(),
        "stale version"
    );
    assert!(!store
        .try_reserve_warmup(
            address.id,
            ProviderGroup::google(),
            day.succ_opt().unwrap(),
            &initial,
            now
        )
        .await
        .unwrap());
    assert_eq!(
        store.warmup_log(Some(address.id), 10).await.unwrap().len(),
        1
    );

    assert!(store
        .set_pool_warmup(ip_pool.id, Some(WarmupMode::Slow), None)
        .await
        .unwrap());
    assert_eq!(
        store.warmup_addresses().await.unwrap()[0].effective_mode(),
        (WarmupMode::Slow, "pool")
    );
    assert!(store
        .set_address_warmup(address.id, Some(WarmupMode::Custom), Some(profile.clone()))
        .await
        .unwrap());
    let listed = store.warmup_addresses().await.unwrap();
    assert_eq!(listed[0].effective_mode(), (WarmupMode::Custom, "address"));
    assert_eq!(
        listed[0].effective_profile(&camelmailer_core::WarmupProfiles::default()),
        Some(profile.clone())
    );
    assert!(store
        .set_address_warmup(address.id, None, None)
        .await
        .unwrap());
    assert_eq!(
        store.warmup_addresses().await.unwrap()[0].effective_mode(),
        (WarmupMode::Slow, "pool")
    );
    assert!(!store.set_address_warmup(99_999, None, None).await.unwrap());
    assert!(!store.set_pool_warmup(99_999, None, None).await.unwrap());
    let removed = store
        .prune_warmup(day.succ_opt().unwrap(), now + chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert_eq!(removed, 2 + 1);
}

/// The Postgres feedback store in lockstep with `MemoryStore`
/// (`camelmailer_core::feedback` tests).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_feedback_snapshots_claims_and_signals() {
    use camelmailer_core::feedback::{provider, source, subject_kind};
    use camelmailer_core::{FeedbackStore, NewFeedbackSnapshot, Verdict};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let store = &f.store;
    let snap = |src: &str, prov: &str, kind: &str, subject: &str, day: u32, verdict: Verdict| {
        NewFeedbackSnapshot {
            source: src.into(),
            provider: prov.into(),
            subject_kind: kind.into(),
            subject: subject.into(),
            data_date: chrono::NaiveDate::from_ymd_opt(2026, 11, day).unwrap(),
            verdict,
            detail: format!("{verdict:?}"),
            metrics: serde_json::json!({ "day": day }),
        }
    };
    store
        .upsert_feedback_snapshots(&[
            snap(
                source::SNDS,
                provider::MICROSOFT,
                subject_kind::IP,
                "192.0.2.1",
                10,
                Verdict::Bad,
            ),
            snap(
                source::SNDS,
                provider::MICROSOFT,
                subject_kind::IP,
                "192.0.2.1",
                11,
                Verdict::Ok,
            ),
            snap(
                source::SNDS,
                provider::MICROSOFT,
                subject_kind::IP,
                "192.0.2.2",
                11,
                Verdict::Warn,
            ),
            snap(
                source::POSTMASTER_TOOLS,
                provider::GOOGLE,
                subject_kind::DOMAIN,
                "example.com",
                11,
                Verdict::Bad,
            ),
        ])
        .await
        .unwrap();
    store
        .upsert_feedback_snapshots(&[snap(
            source::SNDS,
            provider::MICROSOFT,
            subject_kind::IP,
            "192.0.2.2",
            11,
            Verdict::Bad,
        )])
        .await
        .unwrap();
    let latest = store.latest_feedback_snapshots(source::SNDS).await.unwrap();
    let summary: Vec<(&str, Verdict)> = latest
        .iter()
        .map(|s| (s.subject.as_str(), s.verdict))
        .collect();
    assert_eq!(
        summary,
        vec![("192.0.2.2", Verdict::Bad), ("192.0.2.1", Verdict::Ok)]
    );

    let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 12).unwrap();
    store
        .record_fbl_complaint(provider::MICROSOFT, day)
        .await
        .unwrap();
    store
        .record_fbl_complaint(provider::MICROSOFT, day)
        .await
        .unwrap();
    let signals = store
        .latest_provider_signals("192.0.2.1", provider::MICROSOFT)
        .await
        .unwrap();
    let sources: Vec<(&str, &str)> = signals
        .iter()
        .map(|s| (s.source.as_str(), s.subject.as_str()))
        .collect();
    assert_eq!(sources, vec![("snds", "192.0.2.1"), ("fbl", "microsoft")]);
    assert_eq!(signals[1].detail, "2 complaints reported");
    let google = store
        .latest_provider_signals("192.0.2.1", provider::GOOGLE)
        .await
        .unwrap();
    assert_eq!(google.len(), 1);
    assert_eq!(google[0].verdict, Verdict::Bad);

    assert!(store
        .claim_feedback_fetch(source::SNDS, "w1", 60)
        .await
        .unwrap());
    assert!(!store
        .claim_feedback_fetch(source::SNDS, "w2", 60)
        .await
        .unwrap());
    let later = chrono::Utc::now() + chrono::Duration::hours(1);
    store
        .finish_feedback_fetch(source::SNDS, "w2", None, later)
        .await
        .unwrap();
    store
        .finish_feedback_fetch(source::SNDS, "w1", Some("HTTP 500"), later)
        .await
        .unwrap();
    store
        .set_feedback_source_enabled(source::SNDS, true)
        .await
        .unwrap();
    let status = &store.feedback_source_statuses().await.unwrap()[0];
    assert_eq!(status.source, "snds");
    assert!(status.enabled);
    assert_eq!(status.last_error.as_deref(), Some("HTTP 500"));
    assert_eq!(status.consecutive_failures, 1);
    assert!(status.last_success_at.is_none());
    assert!(!store
        .claim_feedback_fetch(source::SNDS, "w2", 60)
        .await
        .unwrap());

    assert_eq!(
        store
            .server_complaint_suppression(f.server.id)
            .await
            .unwrap(),
        None
    );
    store
        .set_server_complaint_suppression(f.server.id, Some(false))
        .await
        .unwrap();
    assert_eq!(
        store
            .server_complaint_suppression(f.server.id)
            .await
            .unwrap(),
        Some(false)
    );
    store
        .set_server_complaint_suppression(f.server.id, None)
        .await
        .unwrap();
    assert_eq!(
        store
            .server_complaint_suppression(f.server.id)
            .await
            .unwrap(),
        None
    );
    store.record_feedback_report(f.server.id, 42).await.unwrap();
    store.record_feedback_report(f.server.id, 42).await.unwrap();

    // everything above is from 2026-11, far older than one day
    assert!(store.prune_feedback_snapshots(1).await.unwrap() >= 4);
    assert!(store
        .latest_feedback_snapshots(source::SNDS)
        .await
        .unwrap()
        .is_empty());
}

/// Placement rounds and tests in Postgres, in lockstep with `MemoryStore`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn placement_rounds_tests_and_signals() {
    use camelmailer_core::feedback::{placement_status, provider};
    use camelmailer_core::{FeedbackStore, NewPlacementTest, PlacementResult, Verdict};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let store = &f.store;
    let round = store
        .request_placement_round("manual", 3600)
        .await
        .unwrap()
        .expect("first round");
    assert!(store
        .request_placement_round("schedule", 3600)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        store.last_placement_round().await.unwrap().unwrap().id,
        round.id
    );
    assert_eq!(
        store.start_placement_round().await.unwrap().unwrap().id,
        round.id
    );
    assert!(store.start_placement_round().await.unwrap().is_none());

    let new = |token: &str, group: &str| NewPlacementTest {
        round_id: round.id,
        token: token.into(),
        server_id: f.server.id,
        ip_pool_id: 1,
        ip_address_id: 2,
        ip: "192.0.2.1".into(),
        seed_address: format!("seed@{group}.example"),
        seed_provider: "imap".into(),
        provider: group.into(),
        check_at: chrono::Utc::now() - chrono::Duration::seconds(1),
    };
    let tests = store
        .create_placement_tests(&[new("t1", "google"), new("t2", "microsoft")])
        .await
        .unwrap();
    store.set_placement_message(tests[0].id, 42).await.unwrap();
    let by_token = store.placement_test_by_token("t1").await.unwrap().unwrap();
    assert_eq!(by_token.message_id, Some(42));
    assert!(store
        .placement_test_by_token("nope")
        .await
        .unwrap()
        .is_none());

    assert_eq!(
        store
            .claim_due_placement_tests(10, 300)
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(store
        .claim_due_placement_tests(10, 300)
        .await
        .unwrap()
        .is_empty());
    store
        .record_placement_result(
            tests[0].id,
            &PlacementResult {
                status: placement_status::SPAM.into(),
                folder: Some("[Gmail]/Spam".into()),
                spf: Some("pass".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store
        .record_placement_result(
            tests[1].id,
            &PlacementResult {
                status: placement_status::PENDING.into(),
                detail: "not found yet".into(),
                check_again_at: Some(chrono::Utc::now() - chrono::Duration::seconds(1)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let listed = store
        .list_placement_tests(&camelmailer_core::PlacementFilter {
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(listed[0].id, tests[1].id);
    assert_eq!(listed[0].checks, 1);
    assert_eq!(listed[1].status, "spam");
    assert_eq!(listed[1].spf.as_deref(), Some("pass"));
    let due = store.claim_due_placement_tests(10, 300).await.unwrap();
    assert_eq!(
        due.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![tests[1].id]
    );

    let google = store
        .latest_provider_signals("192.0.2.1", provider::GOOGLE)
        .await
        .unwrap();
    assert_eq!(google.len(), 1);
    assert_eq!(google[0].source, "placement");
    assert_eq!(google[0].verdict, Verdict::Bad);

    // The worst result of the last 24 hours counts; the history keeps all.
    let more = store
        .create_placement_tests(&[new("t3", "google")])
        .await
        .unwrap();
    store
        .record_placement_result(
            more[0].id,
            &PlacementResult {
                status: placement_status::INBOX.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let google = store
        .latest_provider_signals("192.0.2.1", provider::GOOGLE)
        .await
        .unwrap();
    assert_eq!(google[0].verdict, Verdict::Bad);
    assert!(
        google[0].detail.contains("1 inbox, 1 spam"),
        "{}",
        google[0].detail
    );
    let history = store
        .list_placement_tests(&camelmailer_core::PlacementFilter {
            ip: Some("192.0.2.1".into()),
            provider: Some("google".into()),
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(history.len(), 2);
    let summary = store.latest_feedback_snapshots("placement").await.unwrap();
    assert_eq!(summary.len(), 1, "one row per provider and IP");
}

// ------------------------------------------- recipients aggregate

/// Set a message's status and age inside the tenant's RLS context (the test
/// role is not a superuser, so a bare UPDATE would see no rows).
async fn set_status_and_age(
    pool: &PgPool,
    server_id: camelmailer_core::Id,
    message_id: i64,
    status: &str,
    created_at: chrono::DateTime<chrono::Utc>,
) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(server_id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let updated = sqlx::query("UPDATE messages SET status = $2, created_at = $3 WHERE id = $1")
        .bind(message_id)
        .bind(status)
        .bind(created_at)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    tx.commit().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recipients_aggregate_matches_the_memory_store_and_is_tenant_scoped() {
    use camelmailer_core::{RecipientFilter, RecipientSort};
    use chrono::{Duration, DurationRound, Utc};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    let sink = PgMessageSink::new(f.store.clone());
    // Postgres keeps microseconds; truncate so the read-back compares equal
    let now = Utc::now().duration_trunc(Duration::seconds(1)).unwrap();

    let outgoing = |server_id, rcpt: &str| {
        let mut message = message_for(server_id, rcpt);
        message.scope = MessageScope::Outgoing;
        message
    };
    let a1 = f
        .store
        .store_outgoing(outgoing(f.server.id, "A@x.example"))
        .await
        .unwrap()
        .id;
    let a2 = f
        .store
        .store_outgoing(outgoing(f.server.id, "a@x.example"))
        .await
        .unwrap()
        .id;
    let b = f
        .store
        .store_outgoing(outgoing(f.server.id, "b@x.example"))
        .await
        .unwrap()
        .id;
    let old = f
        .store
        .store_outgoing(outgoing(f.server.id, "old@x.example"))
        .await
        .unwrap()
        .id;
    // an incoming message is not a recipient
    f.store
        .store_outgoing(message_for(f.server.id, "in@x.example"))
        .await
        .unwrap();
    // the other tenant's mail to the same address never counts
    let theirs = f
        .store
        .store_outgoing(outgoing(other.id, "a@x.example"))
        .await
        .unwrap()
        .id;
    set_status_and_age(&pool, f.server.id, a1, "Sent", now - Duration::hours(5)).await;
    set_status_and_age(&pool, f.server.id, a2, "HardFail", now - Duration::hours(4)).await;
    set_status_and_age(&pool, f.server.id, b, "Held", now - Duration::hours(1)).await;
    set_status_and_age(&pool, f.server.id, old, "Sent", now - Duration::days(40)).await;
    set_status_and_age(&pool, other.id, theirs, "Sent", now - Duration::hours(2)).await;
    sink.record_load(f.server.id, a1, "1.2.3.4", "Mail")
        .await
        .unwrap();
    let (link_id, _) = sink
        .create_link(f.server.id, a2, "https://example.com")
        .await
        .unwrap();
    sink.record_link_click(f.server.id, link_id, "1.2.3.4", "Mail")
        .await
        .unwrap();
    sink.record_load(other.id, theirs, "1.2.3.4", "Mail")
        .await
        .unwrap();

    let window = |days: i64| RecipientFilter {
        from: now - Duration::days(days),
        to: now,
        query: None,
        address: None,
        status: None,
        sort: RecipientSort::LastActivity,
        offset: 0,
        limit: 100,
    };

    let page = f.store.recipients(f.server.id, &window(30)).await.unwrap();
    assert_eq!(page.total, 2);
    assert_eq!(page.total_messages, 3);
    assert_eq!(page.recipients[0].address, "b@x.example");
    let a = &page.recipients[1];
    assert_eq!(a.address, "a@x.example");
    assert_eq!(
        (a.messages, a.sent, a.hard_fail, a.opens, a.clicks),
        (2, 1, 1, 1, 1)
    );
    assert_eq!(a.latest_status, "HardFail");
    assert_eq!(a.latest_message_id, a2);
    assert_eq!(a.first_message_at, now - Duration::hours(5));
    assert_eq!(a.last_message_at, now - Duration::hours(4));

    let by_count = RecipientFilter {
        sort: RecipientSort::Messages,
        ..window(30)
    };
    let page = f.store.recipients(f.server.id, &by_count).await.unwrap();
    assert_eq!(page.recipients[0].address, "a@x.example");

    let held = RecipientFilter {
        status: Some("Held".into()),
        ..window(30)
    };
    let page = f.store.recipients(f.server.id, &held).await.unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.recipients[0].address, "b@x.example");

    let query = RecipientFilter {
        query: Some("B@X".into()),
        ..window(30)
    };
    let page = f.store.recipients(f.server.id, &query).await.unwrap();
    assert_eq!(page.total, 1);

    let exact = RecipientFilter {
        address: Some("A@X.EXAMPLE".into()),
        ..window(30)
    };
    let page = f.store.recipients(f.server.id, &exact).await.unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.recipients[0].messages, 2);

    // an empty page past the end still reports the totals
    let past_end = RecipientFilter {
        offset: 5,
        limit: 1,
        ..window(30)
    };
    let page = f.store.recipients(f.server.id, &past_end).await.unwrap();
    assert!(page.recipients.is_empty());
    assert_eq!((page.total, page.total_messages), (2, 3));
    let second = RecipientFilter {
        offset: 1,
        limit: 1,
        ..window(30)
    };
    let page = f.store.recipients(f.server.id, &second).await.unwrap();
    assert_eq!(page.recipients.len(), 1);
    assert_eq!(page.recipients[0].address, "a@x.example");

    let page = f.store.recipients(f.server.id, &window(90)).await.unwrap();
    assert_eq!(page.total, 3);

    // RLS: the other tenant sees only its own message and its own open
    let page = f.store.recipients(other.id, &window(30)).await.unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.recipients[0].messages, 1);
    assert_eq!(page.recipients[0].opens, 1);
    assert_eq!(page.recipients[0].clicks, 0);

    // the exact rcpt_to filter on the message list
    let listed = f
        .store
        .messages(
            f.server.id,
            &MessageFilter {
                rcpt_to: Some("A@x.EXAMPLE".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.len(), 2);
}

// ------------------------------------------- rcpt_to_lower (migration 0058)

/// Migration 0058 fills `rcpt_to_lower` for the messages already stored
/// when it runs, and every later insert or address change keeps it in step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migration_0058_fills_rcpt_to_lower_for_old_and_new_rows() {
    let base = require_db!();
    let (_db, pool) = TestDatabase::create_empty(&base, 2).await;

    // Migrate to just before 0058 from a copy of the migrations directory.
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let before = std::env::temp_dir().join(format!(
        "cm_migrations_before_0058_{}_{}",
        std::process::id(),
        now_secs()
    ));
    std::fs::create_dir_all(&before).unwrap();
    for entry in std::fs::read_dir(&source).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let version: u32 = name[..4].parse().unwrap();
        if version < 58 {
            std::fs::copy(&path, before.join(&name)).unwrap();
        }
    }
    sqlx::migrate::Migrator::new(before.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    std::fs::remove_dir_all(&before).unwrap();

    let f = fixtures(pool.clone()).await;
    let old = f
        .store
        .store_outgoing(message_for(f.server.id, "Mixed.Case@Example.COM"))
        .await
        .unwrap()
        .id;

    camelmailer_db::migrate(&pool).await.unwrap();

    let lower_of = |id: i64| {
        let pool = pool.clone();
        let server_id = f.server.id;
        async move {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
                .bind(server_id.to_string())
                .execute(&mut *tx)
                .await
                .unwrap();
            let value: String =
                sqlx::query_scalar("SELECT rcpt_to_lower FROM messages WHERE id = $1")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
            tx.commit().await.unwrap();
            value
        }
    };
    assert_eq!(lower_of(old).await, "mixed.case@example.com");

    let new = f
        .store
        .store_outgoing(message_for(f.server.id, "New@Example.COM"))
        .await
        .unwrap()
        .id;
    assert_eq!(lower_of(new).await, "new@example.com");

    // an UPDATE of rcpt_to recomputes the stored column
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
        .bind(f.server.id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE messages SET rcpt_to = 'Changed@Example.COM' WHERE id = $1")
        .bind(new)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(lower_of(new).await, "changed@example.com");
}

/// The exact `rcpt_to` filter and the `from`/`to` window on the message
/// lists, against Postgres: case-insensitive through the stored column,
/// bounded by `created_at`, and scoped to the tenant by RLS.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_lists_filter_by_recipient_and_window_within_the_tenant() {
    use chrono::{Duration, DurationRound, Utc};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    // Postgres keeps microseconds; whole seconds make the bounds exact
    let now = Utc::now().duration_trunc(Duration::seconds(1)).unwrap();
    let outgoing = |server_id, rcpt: &str| {
        let mut message = message_for(server_id, rcpt);
        message.scope = MessageScope::Outgoing;
        message
    };
    let recent = f
        .store
        .store_outgoing(outgoing(f.server.id, "Jane@Example.com"))
        .await
        .unwrap()
        .id;
    let older = f
        .store
        .store_outgoing(outgoing(f.server.id, "jane@example.com"))
        .await
        .unwrap()
        .id;
    let bounced = f
        .store
        .store_outgoing(outgoing(f.server.id, "JANE@example.com"))
        .await
        .unwrap()
        .id;
    let inbound = f
        .store
        .store_outgoing(message_for(f.server.id, "jane@example.com"))
        .await
        .unwrap()
        .id;
    let theirs = f
        .store
        .store_outgoing(outgoing(other.id, "jane@example.com"))
        .await
        .unwrap()
        .id;
    set_status_and_age(&pool, f.server.id, recent, "Sent", now - Duration::hours(1)).await;
    set_status_and_age(&pool, f.server.id, older, "Sent", now - Duration::days(10)).await;
    set_status_and_age(
        &pool,
        f.server.id,
        bounced,
        "Bounced",
        now - Duration::hours(2),
    )
    .await;
    set_status_and_age(
        &pool,
        f.server.id,
        inbound,
        "Sent",
        now - Duration::hours(3),
    )
    .await;
    set_status_and_age(&pool, other.id, theirs, "Sent", now - Duration::hours(1)).await;

    let ids = |records: Vec<camelmailer_core::MessageRecord>| {
        records.into_iter().map(|m| m.id).collect::<Vec<_>>()
    };
    let filter = |from: Option<i64>, to: Option<i64>| MessageFilter {
        rcpt_to: Some("jAnE@EXAMPLE.com".into()),
        from: from.map(|h| now - Duration::hours(h)),
        to: to.map(|h| now - Duration::hours(h)),
        ..Default::default()
    };

    // no window: every message of this tenant to the address, newest id first
    let all = f
        .store
        .messages(f.server.id, &filter(None, None))
        .await
        .unwrap();
    assert_eq!(ids(all), vec![inbound, bounced, older, recent]);
    // the last day
    let day = f
        .store
        .messages(f.server.id, &filter(Some(24), None))
        .await
        .unwrap();
    assert_eq!(ids(day), vec![inbound, bounced, recent]);
    // both ends inclusive of the range between them
    let mid = f
        .store
        .messages(f.server.id, &filter(Some(24), Some(2)))
        .await
        .unwrap();
    assert_eq!(ids(mid), vec![inbound, bounced]);
    // only an upper bound
    let before = f
        .store
        .messages(f.server.id, &filter(None, Some(24)))
        .await
        .unwrap();
    assert_eq!(ids(before), vec![older]);
    // bounces and inbound share the filter
    let bounces = f
        .store
        .bounces(f.server.id, &filter(Some(24), None))
        .await
        .unwrap();
    assert_eq!(ids(bounces), vec![bounced]);
    let incoming = f
        .store
        .inbound_messages(f.server.id, &filter(Some(24), None))
        .await
        .unwrap();
    assert_eq!(ids(incoming), vec![inbound]);

    // RLS: the other tenant only ever sees its own message
    let theirs_listed = f
        .store
        .messages(other.id, &filter(Some(24), None))
        .await
        .unwrap();
    assert_eq!(ids(theirs_listed), vec![theirs]);
}

// ------------------------------------------- cancel hold

#[tokio::test]
async fn cancelling_a_hold_keeps_the_message_records_it_and_queues_the_webhook() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let f = fixtures(pool.clone()).await;
    let sink = PgMessageSink::new(f.store.clone());
    for (name, events) in [
        ("cancelled", vec!["MessageHoldCancelled".to_string()]),
        ("sent-only", vec!["MessageSent".to_string()]),
    ] {
        f.store
            .create_webhook(camelmailer_core::NewWebhook {
                server_id: f.server.id,
                name: name.into(),
                url: format!("https://hooks.example/{name}"),
                all_events: false,
                sign: false,
                events,
                headers: Default::default(),
            })
            .await
            .unwrap();
    }
    let mut outgoing = message_for(f.server.id, "rainer@dest.example");
    outgoing.scope = MessageScope::Outgoing;
    let held = sink.insert_message(&outgoing).await.unwrap();
    let sent = sink.insert_message(&outgoing).await.unwrap();
    // a queue row left over from an older worker's hold is removed
    set_message(&pool, f.server.id, held, "status = 'Held', held = TRUE").await;
    set_message(&pool, f.server.id, sent, "status = 'Sent'").await;
    assert!(queue_row(&pool, held).await.is_some());

    let other = f
        .store
        .create_server(NewServer {
            organization_id: f.organization.id,
            name: "Other".into(),
            permalink: "other-cancel".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    assert_eq!(
        f.store.cancel_held_message(other.id, held).await.unwrap(),
        HoldCancellation::NotFound
    );
    assert_eq!(
        f.store
            .cancel_held_message(f.server.id, sent)
            .await
            .unwrap(),
        HoldCancellation::NotHeld {
            status: "Sent".into()
        }
    );

    let HoldCancellation::Cancelled(record) = f
        .store
        .cancel_held_message(f.server.id, held)
        .await
        .unwrap()
    else {
        panic!("a held message must be cancelled");
    };
    assert_eq!(record.status, "HoldCancelled");
    assert!(!record.held);
    assert_eq!(queue_row(&pool, held).await, None);
    let deliveries = ServerStore::deliveries(&f.store, f.server.id, held)
        .await
        .unwrap();
    let last = deliveries.last().unwrap();
    assert_eq!(last.status, "HoldCancelled");
    assert_eq!(
        last.details.as_deref(),
        Some(camelmailer_core::HOLD_CANCELLED_DETAILS)
    );
    // still in the history, with its content
    let stored = ServerStore::message(&f.store, f.server.id, held)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "HoldCancelled");

    // only the subscribed webhook gets a request
    let requests = sqlx::query("SELECT event, url, payload FROM webhook_requests")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.get::<String, _>("event"), "MessageHoldCancelled");
    assert_eq!(
        request.get::<String, _>("url"),
        "https://hooks.example/cancelled"
    );
    let payload: serde_json::Value =
        serde_json::from_str(&request.get::<String, _>("payload")).unwrap();
    assert_eq!(payload["payload"]["message"]["id"], held);
    assert_eq!(
        payload["payload"]["details"],
        camelmailer_core::HOLD_CANCELLED_DETAILS
    );

    // final: neither cancelled again, released, deleted nor retried
    let not_held = || "HoldCancelled".to_string();
    assert_eq!(
        f.store
            .cancel_held_message(f.server.id, held)
            .await
            .unwrap(),
        HoldCancellation::NotHeld { status: not_held() }
    );
    assert_eq!(
        f.store
            .release_held_message(f.server.id, held)
            .await
            .unwrap(),
        OutboundRelease::NotHeld { status: not_held() }
    );
    assert_eq!(
        f.store
            .delete_held_message(f.server.id, held)
            .await
            .unwrap(),
        HeldDeletion::NotHeld { status: not_held() }
    );
    assert!(matches!(
        f.store
            .retry_outbound_message(f.server.id, held)
            .await
            .unwrap(),
        OutboundRetry::NotRetryable { .. }
    ));

    // the cancelled message is listed by its status
    assert_eq!(
        f.store
            .outgoing_message_ids(f.server.id, "HoldCancelled", 0, 10)
            .await
            .unwrap(),
        vec![held]
    );
}

// ------------------------------------------- installation signing key

/// The installation signing key `camelmailer initialize` stores: absent at
/// first, stored once, never replaced, and of two concurrent inserts both
/// callers read back the same key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installation_signing_key_is_stored_once() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let store = PgStore::new(pool.clone());
    assert!(store.stored_signing_key().await.unwrap().is_none());

    let (a, b) = tokio::join!(
        store.store_signing_key_once("key a"),
        store.store_signing_key_once("key b")
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a, b, "both callers see the same key");
    assert!(a == "key a" || a == "key b");
    assert_eq!(
        store.stored_signing_key().await.unwrap().as_deref(),
        Some(a.as_str())
    );

    assert_eq!(store.store_signing_key_once("key c").await.unwrap(), a);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM installation_signing_key")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    assert!(
        sqlx::query(
            "INSERT INTO installation_signing_key (singleton, private_key_pem) VALUES (false, 'x')"
        )
        .execute(&pool)
        .await
        .is_err(),
        "a second row is impossible"
    );
}
