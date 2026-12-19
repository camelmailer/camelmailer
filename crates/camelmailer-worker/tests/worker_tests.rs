//! Integration tests for the delivery pipeline against a real PostgreSQL
//! plus in-process mock SMTP and HTTP servers. Gated on
//! `CAMELMAILER_TEST_DATABASE_URL` like the camelmailer-db tests.

use camelmailer_core::{
    AdminStore, MessageScope, NewOrganization, NewServer, NewSuppression, NewWebhook,
    QueuedMessage, ServerMode,
};
use camelmailer_db::{PgMessageSink, PgQueue, PgStore};
use camelmailer_worker::{ProcessOutcome, Worker};
use sqlx::{PgPool, Postgres};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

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

#[path = "../../camelmailer-db/tests/support/test_database.rs"]
mod test_database;
use test_database::TestDatabase;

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

/// A single-shot mock SMTP server. Replies to the transaction with the
/// given final DATA response code and records the client's envelope.
struct MockSmtp {
    port: u16,
    received: Arc<Mutex<Vec<String>>>,
}

struct PausedMockSmtp {
    port: u16,
    received: Arc<Mutex<Vec<String>>>,
    final_response_ready: Arc<tokio::sync::Notify>,
    final_response_release: Arc<tokio::sync::Notify>,
}

async fn mock_smtp(final_reply: &'static str) -> MockSmtp {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let captured = received.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let captured = captured.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                write_half.write_all(b"220 mock ESMTP\r\n").await.ok();
                let mut in_data = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim_end().to_string();
                    captured.lock().unwrap().push(trimmed.clone());
                    if in_data {
                        if trimmed == "." {
                            in_data = false;
                            write_half
                                .write_all(format!("{final_reply}\r\n").as_bytes())
                                .await
                                .ok();
                        }
                        continue;
                    }
                    let upper = trimmed.to_ascii_uppercase();
                    let reply: &str = if upper.starts_with("EHLO") {
                        "250-mock\r\n250 OK"
                    } else if upper.starts_with("DATA") {
                        in_data = true;
                        "354 Go ahead"
                    } else if upper.starts_with("QUIT") {
                        write_half.write_all(b"221 Bye\r\n").await.ok();
                        return;
                    } else {
                        "250 OK"
                    };
                    write_half
                        .write_all(format!("{reply}\r\n").as_bytes())
                        .await
                        .ok();
                }
            });
        }
    });
    MockSmtp { port, received }
}

/// A mock SMTP server that pauses after receiving the DATA terminator. Tests
/// use the pause to commit a DSN correlation before the SMTP outcome reaches
/// the outbound worker.
async fn paused_mock_smtp(final_reply: &'static str) -> PausedMockSmtp {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let captured = received.clone();
    let final_response_ready = Arc::new(tokio::sync::Notify::new());
    let ready = final_response_ready.clone();
    let final_response_release = Arc::new(tokio::sync::Notify::new());
    let release = final_response_release.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let captured = captured.clone();
            let ready = ready.clone();
            let release = release.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                write_half.write_all(b"220 mock ESMTP\r\n").await.ok();
                let mut in_data = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim_end().to_string();
                    captured.lock().unwrap().push(trimmed.clone());
                    if in_data {
                        if trimmed == "." {
                            in_data = false;
                            ready.notify_one();
                            release.notified().await;
                            write_half
                                .write_all(format!("{final_reply}\r\n").as_bytes())
                                .await
                                .ok();
                        }
                        continue;
                    }
                    let upper = trimmed.to_ascii_uppercase();
                    let reply: &str = if upper.starts_with("EHLO") {
                        "250-mock\r\n250 OK"
                    } else if upper.starts_with("DATA") {
                        in_data = true;
                        "354 Go ahead"
                    } else if upper.starts_with("QUIT") {
                        write_half.write_all(b"221 Bye\r\n").await.ok();
                        return;
                    } else {
                        "250 OK"
                    };
                    write_half
                        .write_all(format!("{reply}\r\n").as_bytes())
                        .await
                        .ok();
                }
            });
        }
    });
    PausedMockSmtp {
        port,
        received,
        final_response_ready,
        final_response_release,
    }
}

/// A mock HTTP server capturing POSTed JSON bodies.
struct MockHttp {
    url: String,
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
}

async fn mock_http(status: axum::http::StatusCode) -> MockHttp {
    use axum::extract::State;
    let requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new()
        .route(
            "/hook",
            axum::routing::post(
                move |State(captured): State<Arc<Mutex<Vec<serde_json::Value>>>>,
                      axum::Json(body): axum::Json<serde_json::Value>| async move {
                    captured.lock().unwrap().push(body);
                    status
                },
            ),
        )
        .with_state(requests.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    MockHttp {
        url: format!("http://127.0.0.1:{port}/hook"),
        requests,
    }
}

struct Setup {
    store: PgStore,
    sink: PgMessageSink,
    queue: PgQueue,
    server: camelmailer_core::Server,
    #[allow(dead_code)]
    organization: camelmailer_core::Organization,
}

async fn setup(pool: PgPool) -> Setup {
    let store = PgStore::new(pool.clone());
    let organization = store
        .create_organization(NewOrganization {
            name: "Org".into(),
            permalink: "org".into(),
        })
        .await
        .unwrap();
    let server = store
        .create_server(NewServer {
            organization_id: organization.id,
            name: "Server".into(),
            permalink: "server".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    Setup {
        sink: PgMessageSink::new(store.clone()),
        queue: PgQueue::new(pool),
        store,
        server,
        organization,
    }
}

fn worker_config(relay_port: u16) -> camelmailer_config::Config {
    let mut config = camelmailer_config::Config::default();
    config.camelmailer.smtp_relays = vec![format!("smtp://127.0.0.1:{relay_port}")];
    config.camelmailer.default_maximum_delivery_attempts = 3;
    config.dns.return_path_domain = "rp.camelmailer.com".into();
    config.dns.return_path_envelope = true;
    config.smtp_client.open_timeout = 5;
    // The webhook / route-endpoint mock servers in these tests bind to
    // 127.0.0.1, which the SSRF guard blocks by default. Allowlist loopback so
    // the delivery-path tests exercise the real request; the guard's blocking
    // behaviour has its own dedicated test (`webhook_to_a_blocked_host_...`).
    config.camelmailer.outbound_allowed_hosts = vec!["127.0.0.1".into()];
    config
}

fn outgoing_message(server_id: camelmailer_core::Id, rcpt_to: &str) -> QueuedMessage {
    QueuedMessage {
        server_id,
        rcpt_to: rcpt_to.into(),
        mail_from: "sender@org.example".into(),
        raw_message: b"Subject: Pipeline\r\n\r\nHello.\r\n".to_vec(),
        received_with_ssl: false,
        scope: MessageScope::Outgoing,
        bounce: false,
        domain_id: None,
        credential_id: None,
        route_id: None,
        tag: None,
        metadata: None,
        stream_id: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_messages_are_enqueued_automatically() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    assert_eq!(s.queue.queue_size().await.unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outgoing_messages_are_delivered_via_the_relay_and_webhooked() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;

    s.store
        .create_webhook(NewWebhook::all(s.server.id, "hook", &hook.url, false))
        .await
        .unwrap();

    let message_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let stored = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(matches!(outcome, ProcessOutcome::Delivered { .. }));
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    worker.drain_webhooks().await.unwrap();

    // the mock SMTP saw the right envelope and body
    let seen = smtp.received.lock().unwrap().clone();
    assert!(seen
        .iter()
        .any(|l| { l == &format!("MAIL FROM:<{}@rp.camelmailer.com>", s.server.token) }));
    assert!(seen.iter().any(|l| l == "RCPT TO:<user@dest.example>"));
    assert!(seen.iter().any(|l| l == "Subject: Pipeline"));
    assert!(seen
        .iter()
        .any(|l| l == &format!("X-CamelMailer-MsgID: {}", stored.token)));

    // the webhook fired with a MessageSent event
    let hooks = hook.requests.lock().unwrap().clone();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["event"], "MessageSent");
    assert_eq!(
        hooks[0]["payload"]["message"]["rcpt_to"],
        "user@dest.example"
    );
    // a message without a Message-ID header or tag carries explicit nulls
    assert!(hooks[0]["payload"]["message"]["message_id"].is_null());
    assert!(hooks[0]["payload"]["message"]["tag"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_webhooks_carry_the_message_id_header_and_tag() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    s.store
        .create_webhook(NewWebhook::all(s.server.id, "hook", &hook.url, false))
        .await
        .unwrap();

    let mut message = outgoing_message(s.server.id, "user@dest.example");
    message.raw_message =
        b"Message-ID: <order-123.abc@mail.example>\r\nSubject: Pipeline\r\n\r\nHello.\r\n".to_vec();
    message.tag = Some("order-confirmation".into());
    s.sink.insert_message(&message).await.unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));
    worker.drain_webhooks().await.unwrap();

    let hooks = hook.requests.lock().unwrap().clone();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["event"], "MessageSent");
    assert_eq!(
        hooks[0]["payload"]["message"]["message_id"],
        "order-123.abc@mail.example"
    );
    assert_eq!(hooks[0]["payload"]["message"]["tag"], "order-confirmation");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_webhook_during_sent_fanout_cannot_requeue_accepted_mail() {
    let base = require_db!();
    let (_db, pool) = test_pool_with_connections(&base, 4).await;
    let s = setup(pool.clone()).await;
    let smtp = mock_smtp("250 Accepted").await;
    let webhook = s
        .store
        .create_webhook(NewWebhook::all(
            s.server.id,
            "sent events",
            "https://hooks.example.test/sent",
            false,
        ))
        .await
        .unwrap();
    let message_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    // The trigger stops the request insert after the worker has received 250
    // and snapshotted the webhook. The delete must wait for that transaction,
    // then cascade the committed request without undoing Sent or queue
    // completion.
    let mut barrier = install_webhook_insert_barrier(&pool).await;
    let send_config = worker_config(smtp.port);
    let send_worker = Worker::new(&send_config, s.store.clone());
    let send_task = tokio::spawn(async move { send_worker.process_next().await });
    wait_for_locked_query(&pool, "INSERT INTO webhook_requests").await;

    let delete_store = s.store.clone();
    let delete_task = tokio::spawn(async move { delete_store.delete_webhook(webhook.id).await });
    wait_for_locked_query(&pool, "DELETE FROM webhooks").await;

    release_webhook_insert_barrier(&mut barrier).await;
    let outcome = send_task.await.unwrap().unwrap().unwrap();
    assert!(matches!(outcome, ProcessOutcome::Delivered { .. }));
    assert!(delete_task.await.unwrap().unwrap());

    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    let stored = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Sent");
    let deliveries = s
        .sink
        .deliveries_for_message(s.server.id, message_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "Sent");
    let webhook_requests: i64 = sqlx::query_scalar("SELECT count(*) FROM webhook_requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(webhook_requests, 0);

    let recovery_worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert!(recovery_worker.process_next().await.unwrap().is_none());
    assert_eq!(
        smtp.received
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.as_str() == ".")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_return_path_envelope_preserves_the_submitted_sender() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let mut config = worker_config(smtp.port);
    config.dns.return_path_envelope = false;
    let worker = Worker::new(&config, s.store.clone());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));
    let seen = smtp.received.lock().unwrap().clone();
    assert!(seen
        .iter()
        .any(|line| line == "MAIL FROM:<sender@org.example>"));
    // Correlation headers remain available independently of envelope rewriting.
    assert!(seen
        .iter()
        .any(|line| line.starts_with("X-CamelMailer-MsgID:")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_return_path_domains_preserve_the_submitted_envelope_sender() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    for return_path_domain in ["", "rp.example.com"] {
        s.sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();
        let mut config = worker_config(smtp.port);
        config.dns.return_path_domain = return_path_domain.into();
        let worker = Worker::new(&config, s.store.clone());
        assert!(matches!(
            worker.process_next().await.unwrap().unwrap(),
            ProcessOutcome::Delivered { .. }
        ));
    }

    let seen = smtp.received.lock().unwrap().clone();
    assert_eq!(
        seen.iter()
            .filter(|line| *line == "MAIL FROM:<sender@org.example>")
            .count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn valid_return_path_domains_are_normalized_before_sending() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let mut config = worker_config(smtp.port);
    config.dns.return_path_domain = "RP.Camelmailer.COM.".into();
    let worker = Worker::new(&config, s.store.clone());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));

    let seen = smtp.received.lock().unwrap().clone();
    assert!(seen
        .iter()
        .any(|line| line == &format!("MAIL FROM:<{}@rp.camelmailer.com>", s.server.token)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn soft_failures_are_requeued_with_backoff_and_delayed_webhook() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    let smtp = mock_smtp("421 Try again later").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    s.store
        .create_webhook(NewWebhook::all(s.server.id, "hook", &hook.url, false))
        .await
        .unwrap();

    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(matches!(outcome, ProcessOutcome::Delayed { .. }));
    worker.drain_webhooks().await.unwrap();

    // still queued, with attempts bumped and a retry_after in the future
    assert_eq!(s.queue.queue_size().await.unwrap(), 1);
    use sqlx::Row;
    let row = sqlx::query(
        "SELECT attempts, retry_after > now() AS deferred, locked_by FROM queued_messages",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.get::<i32, _>("attempts"), 1);
    assert!(row.get::<bool, _>("deferred"));
    assert!(row.get::<Option<String>, _>("locked_by").is_none());

    let hooks = hook.requests.lock().unwrap().clone();
    assert_eq!(hooks[0]["event"], "MessageDelayed");
    let message = &hooks[0]["payload"]["message"];
    assert!(message.get("message_id").is_some());
    assert!(message.get("tag").is_some());

    // nothing ready right now → the worker sees an empty queue
    assert!(worker.process_next().await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_failures_leave_the_queue_and_fire_failure_webhook() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("550 No such user").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    s.store
        .create_webhook(NewWebhook::all(s.server.id, "hook", &hook.url, false))
        .await
        .unwrap();

    let id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(matches!(outcome, ProcessOutcome::Failed { .. }));
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    worker.drain_webhooks().await.unwrap();
    let hooks = hook.requests.lock().unwrap().clone();
    assert_eq!(hooks[0]["event"], "MessageDeliveryFailed");

    // the 5xx reject classifies the bounce as hard
    let record = camelmailer_core::ServerStore::message(&s.store, s.server.id, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.bounce_category.as_deref(), Some("hard"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhooks_fire_only_for_subscribed_events() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let failures_hook = mock_http(axum::http::StatusCode::OK).await;
    let all_hook = mock_http(axum::http::StatusCode::OK).await;

    // subscribed to failures only — must NOT fire for MessageSent
    s.store
        .create_webhook(NewWebhook {
            server_id: s.server.id,
            name: "failures".into(),
            url: failures_hook.url.clone(),
            all_events: false,
            sign: false,
            events: vec!["MessageDeliveryFailed".into(), "MessageHeld".into()],
            headers: Default::default(),
        })
        .await
        .unwrap();
    // empty events = all events (backwards compatible)
    s.store
        .create_webhook(NewWebhook::all(s.server.id, "all", &all_hook.url, false))
        .await
        .unwrap();

    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(matches!(outcome, ProcessOutcome::Delivered { .. }));
    worker.drain_webhooks().await.unwrap();

    assert_eq!(failures_hook.requests.lock().unwrap().len(), 0);
    let all = all_hook.requests.lock().unwrap().clone();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0]["event"], "MessageSent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_requests_carry_the_configured_custom_headers() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http_full(axum::http::StatusCode::OK).await;

    let mut custom_headers = std::collections::BTreeMap::new();
    custom_headers.insert("Authorization".to_string(), "Bearer hunter2".to_string());
    custom_headers.insert("X-Custom".to_string(), "camel".to_string());
    s.store
        .create_webhook(NewWebhook {
            server_id: s.server.id,
            name: "hook".into(),
            url: hook.url.clone(),
            all_events: false,
            sign: false,
            events: vec!["MessageSent".into()],
            headers: custom_headers,
        })
        .await
        .unwrap();

    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    worker.process_next().await.unwrap().unwrap();
    assert_eq!(worker.drain_webhooks().await.unwrap(), 1);

    let requests = hook.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let (headers, _body) = &requests[0];
    // custom headers arrive alongside the platform headers
    assert_eq!(headers["authorization"], "Bearer hunter2");
    assert_eq!(headers["x-custom"], "camel");
    assert_eq!(headers["x-camelmailer-event"], "MessageSent");
    assert!(headers["x-camelmailer-uuid"].is_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attempts_exhaust_into_terminal_failure() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("421 Still broken").await;

    let id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    // max_attempts = 3 in worker_config
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    for expected_delayed in [true, true, false] {
        s.queue.clear_backoff().await.unwrap();
        let outcome = worker.process_next().await.unwrap().unwrap();
        if expected_delayed {
            assert!(matches!(outcome, ProcessOutcome::Delayed { .. }));
            // still transient — no bounce category yet
            let record = camelmailer_core::ServerStore::message(&s.store, s.server.id, id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.bounce_category, None);
        } else {
            assert!(matches!(outcome, ProcessOutcome::Failed { .. }));
        }
    }
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);

    // exhausting 4xx retries classifies the bounce as soft
    let record = camelmailer_core::ServerStore::message(&s.store, s.server.id, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.bounce_category.as_deref(), Some("soft"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_dsn_bounces_are_classified_from_their_status_fields() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let worker = Worker::new(&worker_config(1), s.store.clone());

    let dsn = |raw: &[u8]| {
        let mut message = outgoing_message(s.server.id, "return-path@org.example");
        message.scope = MessageScope::Incoming;
        message.bounce = true;
        message.raw_message = raw.to_vec();
        message
    };

    // Status: 5.1.1 -> hard; Status: 4.4.1 -> soft; a DSN without
    // Status:/Diagnostic-Code: fields stays undetermined. With no route or
    // matching token, each failed DSN is terminally recorded like Postal. A
    // return-path message without DSN structure keeps the normal fallback.
    let cases: [(&[u8], Option<&str>); 4] = [
        (
            b"Subject: Delivery Status Notification\r\n\r\n\
              Reporting-MTA: dns; mx.dest.example\r\n\
              Final-Recipient: rfc822; gone@example.com\r\n\
              Action: failed\r\n\
              Status: 5.1.1\r\n\
              Diagnostic-Code: smtp; 550 5.1.1 user unknown\r\n",
            Some("hard"),
        ),
        (
            b"Subject: Delayed\r\n\
              Content-Type: message/delivery-status\r\n\r\n\
              Action: failed\r\n\
              Status: 4.4.1\r\n",
            Some("soft"),
        ),
        (
            b"Subject: bounce\r\n\
              Content-Type: multipart/report; report-type=delivery-status; boundary=b\r\n\r\n\
              --b\r\nContent-Type: message/delivery-status\r\n\r\n\
              Final-Recipient: rfc822; gone@example.com\r\n\
              Action: failed\r\n\
              Your mail from 2026 got 550 problems.\r\n--b--\r\n",
            Some("undetermined"),
        ),
        (
            b"Subject: Automatic reply\r\n\r\nYour mail from 2026 got 550 problems.\r\n",
            None,
        ),
    ];

    for (raw, expected) in cases {
        let id = s.sink.insert_message(&dsn(raw)).await.unwrap();
        let outcome = worker.process_next().await.unwrap().unwrap();
        let record = camelmailer_core::ServerStore::message(&s.store, s.server.id, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.bounce_category.as_deref(), expected);
        let deliveries = s
            .sink
            .deliveries_for_message(s.server.id, id)
            .await
            .unwrap();
        if expected.is_some() {
            assert!(matches!(outcome, ProcessOutcome::Failed { .. }));
            assert_eq!(record.status, "HardFail");
            assert_eq!(deliveries.len(), 1);
            assert_eq!(deliveries[0].status, "HardFail");
            assert!(deliveries[0]
                .details
                .as_deref()
                .is_some_and(|details| details.contains("couldn't link it")));
        } else {
            assert_eq!(outcome, ProcessOutcome::NothingToDo);
            assert_eq!(record.status, "Pending");
            assert!(deliveries.is_empty());
        }
    }
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unmatched_failed_dsns_with_a_route_are_posted_to_the_endpoint() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let endpoint = mock_http(axum::http::StatusCode::OK).await;
    let domain = s
        .store
        .create_domain(
            camelmailer_core::DomainOwner::Server(s.server.id),
            "org.example",
            true,
            None,
        )
        .await
        .unwrap();
    let route = s
        .store
        .create_route_with_endpoint(
            s.server.id,
            Some(domain.id),
            "bounces",
            camelmailer_core::RouteMode::Endpoint,
            Some(endpoint.url.clone()),
        )
        .await
        .unwrap();

    let mut dsn = outgoing_message(s.server.id, "bounces@org.example");
    dsn.scope = MessageScope::Incoming;
    dsn.bounce = true;
    dsn.route_id = Some(route.id);
    dsn.raw_message = b"Content-Type: message/delivery-status\r\n\r\n\
        Final-Recipient: rfc822; gone@example.com\r\n\
        Action: failed\r\nStatus: 5.1.1\r\n"
        .to_vec();
    let dsn_id = s.sink.insert_message(&dsn).await.unwrap();

    let worker = Worker::new(&worker_config(1), s.store.clone());
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Routed
    );
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    let stored = s
        .sink
        .message_by_id(s.server.id, dsn_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.bounce_category.as_deref(), Some("hard"));
    assert!(s
        .sink
        .deliveries_for_message(s.server.id, dsn_id)
        .await
        .unwrap()
        .is_empty());
    let posts = endpoint.requests.lock().unwrap().clone();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["message"]["id"], dsn_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_dsns_correlate_only_the_first_matching_original_and_fire_one_webhook() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    let rspamd_port = mock_rspamd(0.5, "no action").await;
    s.store
        .create_webhook(NewWebhook {
            server_id: s.server.id,
            name: "bounces".into(),
            url: hook.url.clone(),
            all_events: false,
            sign: false,
            events: vec!["MessageBounced".into()],
            headers: Default::default(),
        })
        .await
        .unwrap();

    let domain = s
        .store
        .create_server_domain(s.server.id, "org.example", None)
        .await
        .unwrap();
    let mut outgoing = outgoing_message(s.server.id, "gone@dest.example");
    outgoing.domain_id = Some(domain.id);
    outgoing.raw_message = b"Message-ID: <original@example.com>\r\n\
        Subject: =?UTF-8?Q?Ol=C3=A1?=\r\n\r\nHello.\r\n"
        .to_vec();
    let original_id = s.sink.insert_message(&outgoing).await.unwrap();
    let mut second_outgoing = outgoing_message(s.server.id, "second@dest.example");
    second_outgoing.raw_message = b"Message-ID: <second@example.com>\r\n\
        Subject: Second message\r\n\r\nHello again.\r\n"
        .to_vec();
    let second_original_id = s.sink.insert_message(&second_outgoing).await.unwrap();

    let mut config = worker_config(smtp.port);
    config.rspamd.enabled = true;
    config.rspamd.host = "127.0.0.1".into();
    config.rspamd.port = rspamd_port;
    let worker = Worker::new(&config, s.store.clone());
    for _ in 0..2 {
        assert!(matches!(
            worker.process_next().await.unwrap().unwrap(),
            ProcessOutcome::Delivered { .. }
        ));
    }
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    let second_original = s
        .sink
        .message_by_id(s.server.id, second_original_id)
        .await
        .unwrap()
        .unwrap();

    let mut dsn = outgoing_message(
        s.server.id,
        &format!("{}@rp.camelmailer.com", s.server.token),
    );
    dsn.scope = MessageScope::Incoming;
    dsn.bounce = true;
    dsn.mail_from = "mailer-daemon@dest.example".into();
    dsn.raw_message = format!(
        "From: Mail Delivery System <mailer-daemon@dest.example>\r\n\
         Message-ID: <bounce@mx.example.com>\r\n\
         Subject: =?UTF-8?Q?Delivery_Status_Notification_=28Failure=29?=\r\n\
         Content-Type: multipart/report; report-type=delivery-status; boundary=b\r\n\r\n\
         --b\r\nContent-Type: message/delivery-status\r\n\r\n\
         Final-Recipient: rfc822; gone@dest.example\r\n\
         Action: failed\r\nStatus: 5.1.1\r\n\
         Diagnostic-Code: smtp; 550 5.1.1 user unknown\r\n\r\n\
         --b\r\nContent-Type: message/rfc822\r\n\r\n\
         X-CamelMailer-MsgID: unknown123\r\n\
         X-CamelMailer-MsgID: {}\r\n\
         X-Postal-MsgID: {}\r\n\
         Message-ID: <original@example.com>\r\n\
         Subject: Original message\r\n\r\nHello.\r\n--b--\r\n",
        original.token, second_original.token
    )
    .into_bytes();
    let bounce_id = s.sink.insert_message(&dsn).await.unwrap();

    // Disabling rewriting later must not stop intake/correlation of mail
    // already sent with the return path.
    config.dns.return_path_envelope = false;
    let worker = Worker::new(&config, s.store.clone());

    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::BounceCorrelated
    );
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);

    let bounced_original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bounced_original.status, "Bounced");
    assert_eq!(bounced_original.bounce_category.as_deref(), Some("hard"));
    let untouched_original = s
        .sink
        .message_by_id(s.server.id, second_original_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(untouched_original.status, "Sent");
    assert_eq!(untouched_original.bounce_category, None);

    let received_dsn = s
        .sink
        .message_by_id(s.server.id, bounce_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received_dsn.status, "Processed");
    assert_eq!(received_dsn.bounce_for_id, Some(original_id));
    assert!(received_dsn.bounce_correlated_at.is_some());
    assert_eq!(received_dsn.domain_id, Some(domain.id));
    assert_eq!(received_dsn.bounce_category.as_deref(), Some("hard"));
    assert_eq!(received_dsn.spam_status, "NotSpam");
    assert!((received_dsn.spam_score - 0.5).abs() < 1e-9);
    let correlated_at = received_dsn.bounce_correlated_at;

    let stats = camelmailer_core::ServerStore::message_stats(
        &s.store,
        s.server.id,
        &camelmailer_core::StatsFilter::default(),
    )
    .await
    .unwrap();
    assert_eq!(stats.bounced, 1);
    assert_eq!(stats.bounces_hard, 1);

    let original_deliveries = s
        .sink
        .deliveries_for_message(s.server.id, original_id)
        .await
        .unwrap();
    assert_eq!(original_deliveries.last().unwrap().status, "Bounced");
    assert!(original_deliveries
        .last()
        .unwrap()
        .details
        .as_deref()
        .is_some_and(|details| details.contains(&format!("See <msg:{bounce_id}> for details"))));
    let bounce_deliveries = s
        .sink
        .deliveries_for_message(s.server.id, bounce_id)
        .await
        .unwrap();
    assert_eq!(bounce_deliveries.len(), 1);
    assert_eq!(bounce_deliveries[0].status, "Processed");
    assert!(bounce_deliveries[0]
        .details
        .as_deref()
        .is_some_and(|details| details.contains(&format!("<msg:{original_id}>"))));

    assert_eq!(worker.drain_webhooks().await.unwrap(), 1);
    let hooks = hook.requests.lock().unwrap().clone();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["event"], "MessageBounced");
    assert_eq!(hooks[0]["payload"]["original_message"]["id"], original_id);
    assert_eq!(
        hooks[0]["payload"]["original_message"]["direction"],
        "outgoing"
    );
    assert_eq!(
        hooks[0]["payload"]["original_message"]["message_id"],
        "original@example.com"
    );
    assert_eq!(hooks[0]["payload"]["original_message"]["subject"], "Olá");
    assert_eq!(
        hooks[0]["payload"]["original_message"]["to"],
        "gone@dest.example"
    );
    assert_eq!(hooks[0]["payload"]["bounce"]["id"], bounce_id);
    assert_eq!(hooks[0]["payload"]["bounce"]["direction"], "incoming");
    assert_eq!(
        hooks[0]["payload"]["bounce"]["message_id"],
        "bounce@mx.example.com"
    );
    assert_eq!(
        hooks[0]["payload"]["bounce"]["subject"],
        "Delivery Status Notification (Failure)"
    );
    assert_eq!(hooks[0]["payload"]["bounce"]["spam_status"], "NotSpam");

    let original_delivery_count = original_deliveries.len();
    let bounce_delivery_count = bounce_deliveries.len();

    // The API's retry path may requeue an already correlated DSN. Processing
    // it again restores Processed without duplicating either delivery row or
    // the MessageBounced webhook.
    let retried = camelmailer_core::ServerStore::retry_message(&s.store, s.server.id, bounce_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retried.status, "Pending");
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::BounceCorrelated
    );

    // A second queue row models a stale-lock retry after correlation committed
    // but before the original queue row could be completed.
    s.queue
        .enqueue(bounce_id, s.server.id, "rp.camelmailer.com")
        .await
        .unwrap();
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::BounceCorrelated
    );

    let retried_dsn = s
        .sink
        .message_by_id(s.server.id, bounce_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retried_dsn.status, "Processed");
    assert_eq!(retried_dsn.bounce_correlated_at, correlated_at);
    assert_eq!(
        s.sink
            .deliveries_for_message(s.server.id, original_id)
            .await
            .unwrap()
            .len(),
        original_delivery_count
    );
    assert_eq!(
        s.sink
            .deliveries_for_message(s.server.id, bounce_id)
            .await
            .unwrap()
            .len(),
        bounce_delivery_count
    );
    assert_eq!(worker.drain_webhooks().await.unwrap(), 0);
    assert_eq!(hook.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_already_bounced_queue_row_is_completed_without_another_smtp_send() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    s.store
        .create_webhook(NewWebhook {
            server_id: s.server.id,
            name: "delivery-state".into(),
            url: hook.url.clone(),
            all_events: false,
            sign: false,
            events: vec!["MessageSent".into(), "MessageBounced".into()],
            headers: Default::default(),
        })
        .await
        .unwrap();

    let original_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "gone@dest.example"))
        .await
        .unwrap();
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();

    // Model an outbound worker that has claimed the message and is waiting
    // for its SMTP result. The other worker can then dequeue the later DSN.
    let claimed = s
        .queue
        .dequeue("paused-outbound-worker")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.message_id, original_id);

    let mut dsn = outgoing_message(
        s.server.id,
        &format!("{}@rp.camelmailer.com", s.server.token),
    );
    dsn.scope = MessageScope::Incoming;
    dsn.bounce = true;
    dsn.mail_from = "mailer-daemon@dest.example".into();
    dsn.raw_message = format!(
        "Content-Type: multipart/report; report-type=delivery-status; boundary=b\r\n\r\n\
         --b\r\nContent-Type: message/delivery-status\r\n\r\n\
         Final-Recipient: rfc822; gone@dest.example\r\n\
         Action: failed\r\nStatus: 5.1.1\r\n\r\n\
         --b\r\nContent-Type: message/rfc822\r\n\r\n\
         X-CamelMailer-MsgID: {}\r\n\r\nBody\r\n--b--\r\n",
        original.token
    )
    .into_bytes();
    let bounce_id = s.sink.insert_message(&dsn).await.unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::BounceCorrelated
    );

    // Release the abandoned queue row after the bounce has committed. A new
    // worker must remove it without suppression checks, tracking, or SMTP.
    s.queue.clear_backoff().await.unwrap();
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::AlreadyBounced
    );
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    assert!(smtp.received.lock().unwrap().is_empty());

    let stored = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Bounced");
    assert_eq!(stored.bounce_category.as_deref(), Some("hard"));
    let deliveries = s
        .sink
        .deliveries_for_message(s.server.id, original_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "Bounced");
    let bounce_deliveries = s
        .sink
        .deliveries_for_message(s.server.id, bounce_id)
        .await
        .unwrap();
    assert_eq!(bounce_deliveries.len(), 1);
    assert_eq!(bounce_deliveries[0].status, "Processed");

    let stats = camelmailer_core::ServerStore::message_stats(
        &s.store,
        s.server.id,
        &camelmailer_core::StatsFilter::default(),
    )
    .await
    .unwrap();
    assert_eq!(stats.sent, 0);
    assert_eq!(stats.bounced, 1);
    assert_eq!(stats.bounces_hard, 1);

    assert_eq!(worker.drain_webhooks().await.unwrap(), 1);
    let requests = hook.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["event"], "MessageBounced");
}

async fn assert_in_flight_smtp_result_loses_to_bounce(final_reply: &'static str) {
    let Some(base) = base_url() else {
        return;
    };
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = paused_mock_smtp(final_reply).await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    s.store
        .create_webhook(NewWebhook::all(
            s.server.id,
            "delivery-state",
            &hook.url,
            false,
        ))
        .await
        .unwrap();

    let original_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "gone@dest.example"))
        .await
        .unwrap();
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();

    let send_config = worker_config(smtp.port);
    let send_worker = Worker::new(&send_config, s.store.clone());
    let send_task = tokio::spawn(async move { send_worker.process_next().await });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        smtp.final_response_ready.notified(),
    )
    .await
    .expect("outbound SMTP reached the final response pause");

    let mut dsn = outgoing_message(
        s.server.id,
        &format!("{}@rp.camelmailer.com", s.server.token),
    );
    dsn.scope = MessageScope::Incoming;
    dsn.bounce = true;
    dsn.mail_from = "mailer-daemon@dest.example".into();
    dsn.raw_message = format!(
        "Content-Type: multipart/report; report-type=delivery-status; boundary=b\r\n\r\n\
         --b\r\nContent-Type: message/delivery-status\r\n\r\n\
         Final-Recipient: rfc822; gone@dest.example\r\n\
         Action: failed\r\nStatus: 5.1.1\r\n\r\n\
         --b\r\nContent-Type: message/rfc822\r\n\r\n\
         X-CamelMailer-MsgID: {}\r\n\r\nBody\r\n--b--\r\n",
        original.token
    )
    .into_bytes();
    let bounce_id = s.sink.insert_message(&dsn).await.unwrap();

    let correlation_config = worker_config(smtp.port);
    let correlation_worker = Worker::new(&correlation_config, s.store.clone());
    assert_eq!(
        correlation_worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::BounceCorrelated
    );

    smtp.final_response_release.notify_one();
    let outbound_outcome = tokio::time::timeout(std::time::Duration::from_secs(5), send_task)
        .await
        .expect("outbound worker completed after SMTP release")
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outbound_outcome, ProcessOutcome::AlreadyBounced);
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    assert!(smtp.received.lock().unwrap().iter().any(|line| line == "."));

    let stored = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Bounced");
    assert_eq!(stored.bounce_category.as_deref(), Some("hard"));
    let deliveries = s
        .sink
        .deliveries_for_message(s.server.id, original_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "Bounced");
    let bounce_deliveries = s
        .sink
        .deliveries_for_message(s.server.id, bounce_id)
        .await
        .unwrap();
    assert_eq!(bounce_deliveries.len(), 1);
    assert_eq!(bounce_deliveries[0].status, "Processed");

    let stats = camelmailer_core::ServerStore::message_stats(
        &s.store,
        s.server.id,
        &camelmailer_core::StatsFilter::default(),
    )
    .await
    .unwrap();
    assert_eq!(stats.sent, 0);
    assert_eq!(stats.bounced, 1);
    assert_eq!(stats.bounces_hard, 1);

    assert_eq!(correlation_worker.drain_webhooks().await.unwrap(), 1);
    let requests = hook.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["event"], "MessageBounced");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_flight_soft_failure_cannot_replace_or_requeue_a_correlated_bounce() {
    assert_in_flight_smtp_result_loses_to_bounce("421 Try again later").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_flight_hard_failure_cannot_replace_a_correlated_bounce() {
    assert_in_flight_smtp_result_loses_to_bounce("550 No such user").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_failure_dsns_do_not_bounce_the_original_or_emit_webhooks() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    s.store
        .create_webhook(NewWebhook {
            server_id: s.server.id,
            name: "bounces".into(),
            url: hook.url.clone(),
            all_events: false,
            sign: false,
            events: vec!["MessageBounced".into()],
            headers: Default::default(),
        })
        .await
        .unwrap();

    let original_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();

    for (action, status) in [
        ("delayed", "4.4.1"),
        ("delivered", "2.0.0"),
        ("relayed", "2.0.0"),
        ("expanded", "2.0.0"),
    ] {
        let mut dsn = outgoing_message(
            s.server.id,
            &format!("{}@rp.camelmailer.com", s.server.token),
        );
        dsn.scope = MessageScope::Incoming;
        dsn.bounce = true;
        dsn.raw_message = format!(
            "Content-Type: multipart/report; report-type=delivery-status; boundary=b\r\n\r\n\
             --b\r\nContent-Type: message/delivery-status\r\n\r\n\
             Final-Recipient: rfc822; user@dest.example\r\n\
             Action: {action}\r\nStatus: {status}\r\n\r\n\
             --b\r\nContent-Type: message/rfc822\r\n\r\n\
             X-CamelMailer-MsgID: {}\r\n\r\nBody\r\n--b--\r\n",
            original.token
        )
        .into_bytes();
        let dsn_id = s.sink.insert_message(&dsn).await.unwrap();

        assert_eq!(
            worker.process_next().await.unwrap().unwrap(),
            ProcessOutcome::NothingToDo
        );
        let stored_dsn = s
            .sink
            .message_by_id(s.server.id, dsn_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored_dsn.bounce_for_id, None, "Action: {action}");
        assert_eq!(stored_dsn.bounce_correlated_at, None, "Action: {action}");
        assert_eq!(stored_dsn.bounce_category, None, "Action: {action}");
    }

    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.status, "Sent");
    assert_eq!(original.bounce_category, None);
    assert_eq!(worker.drain_webhooks().await.unwrap(), 0);
    assert!(hook.requests.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn return_path_auto_replies_do_not_bounce_quoted_originals() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let original_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();

    let mut auto_reply = outgoing_message(
        s.server.id,
        &format!("{}@rp.camelmailer.com", s.server.token),
    );
    auto_reply.scope = MessageScope::Incoming;
    auto_reply.bounce = true;
    auto_reply.raw_message = format!(
        "From: user@dest.example\r\n\
         Subject: Automatic reply\r\n\
         Content-Type: text/plain\r\n\r\n\
         I am away. Your original message contained:\r\n\
         X-CamelMailer-MsgID: {}\r\n",
        original.token
    )
    .into_bytes();
    let reply_id = s.sink.insert_message(&auto_reply).await.unwrap();

    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::NothingToDo
    );
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.status, "Sent");
    assert_eq!(original.bounce_category, None);
    let stored_reply = s
        .sink
        .message_by_id(s.server.id, reply_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_reply.bounce_for_id, None);
    assert_eq!(stored_reply.bounce_category, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn infected_return_path_dsns_are_held_before_correlation() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let clamd_port = mock_clamd("stream: Eicar-Test-Signature FOUND").await;
    let original_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let mut config = worker_config(smtp.port);
    config.clamav.enabled = true;
    config.clamav.host = "127.0.0.1".into();
    config.clamav.port = clamd_port;
    let worker = Worker::new(&config, s.store.clone());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();

    let mut dsn = outgoing_message(
        s.server.id,
        &format!("{}@rp.camelmailer.com", s.server.token),
    );
    dsn.scope = MessageScope::Incoming;
    dsn.bounce = true;
    dsn.raw_message = format!(
        "Content-Type: multipart/report; report-type=delivery-status; boundary=b\r\n\r\n\
         --b\r\nContent-Type: message/delivery-status\r\n\r\n\
         Final-Recipient: rfc822; user@dest.example\r\n\
         Action: failed\r\nStatus: 5.1.1\r\n\r\n\
         --b\r\nContent-Type: message/rfc822\r\n\r\n\
         X-CamelMailer-MsgID: {}\r\n\r\nEICAR\r\n--b--\r\n",
        original.token
    )
    .into_bytes();
    let dsn_id = s.sink.insert_message(&dsn).await.unwrap();

    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Held
    );
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.status, "Sent");
    let stored_dsn = s
        .sink
        .message_by_id(s.server.id, dsn_id)
        .await
        .unwrap()
        .unwrap();
    assert!(stored_dsn.threat);
    assert_eq!(stored_dsn.status, "Held");
    assert_eq!(stored_dsn.bounce_for_id, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn housekeeping_prunes_expired_api_request_log_entries() {
    use camelmailer_core::ServerStore;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    let worker = Worker::new(&worker_config(1), s.store.clone());

    let entry = |path: &str| camelmailer_core::NewApiRequest {
        server_id: s.server.id,
        method: "GET".into(),
        path: path.into(),
        status_code: 200,
        duration_ms: 3,
        user_agent: Some("housekeeping-test".into()),
    };
    s.store
        .record_api_request(entry("/api/v2/server/fresh"))
        .await
        .unwrap();
    s.store
        .record_api_request(entry("/api/v2/server/stale"))
        .await
        .unwrap();
    // age one entry past the 30-day retention
    sqlx::query("UPDATE api_requests SET created_at = now() - interval '31 days' WHERE path = $1")
        .bind("/api/v2/server/stale")
        .execute(&pool)
        .await
        .unwrap();

    let removed = worker.housekeep().await.unwrap();
    assert_eq!(removed, 1);

    let remaining = s
        .store
        .api_requests(s.server.id, &camelmailer_core::ApiRequestFilter::default())
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].path, "/api/v2/server/fresh");

    // a second run has nothing left to prune
    assert_eq!(worker.housekeep().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suppressed_recipients_hold_the_message() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    s.store
        .create_suppression(NewSuppression {
            server_id: s.server.id,
            suppression_type: "recipient".into(),
            address: "blocked@dest.example".into(),
            reason: Some("hard bounce".into()),
            stream_id: None,
        })
        .await
        .unwrap();
    s.sink
        .insert_message(&outgoing_message(s.server.id, "blocked@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::Held);
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    // nothing was sent over SMTP
    assert!(smtp.received.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_released_message_is_delivered_despite_the_suppression() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    s.store
        .create_suppression(NewSuppression {
            server_id: s.server.id,
            suppression_type: "recipient".into(),
            address: "blocked@dest.example".into(),
            reason: Some("hard bounce".into()),
            stream_id: None,
        })
        .await
        .unwrap();
    let id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "blocked@dest.example"))
        .await
        .unwrap();
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Held
    );

    // A person releases it: the suppression check is skipped this time.
    let released = camelmailer_core::ServerStore::release_held_message(&s.store, s.server.id, id)
        .await
        .unwrap();
    assert!(matches!(
        released,
        camelmailer_core::OutboundRelease::Released(_)
    ));
    assert_eq!(s.queue.queue_size().await.unwrap(), 1);
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    let stored = s
        .sink
        .message_by_id(s.server.id, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Sent");
    let seen = smtp.received.lock().unwrap().clone();
    assert!(seen.iter().any(|l| l == "RCPT TO:<blocked@dest.example>"));

    // The suppression still holds the next message the pipeline queues.
    s.sink
        .insert_message(&outgoing_message(s.server.id, "blocked@dest.example"))
        .await
        .unwrap();
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Held
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_scoped_suppression_holds_broadcast_but_not_transactional() {
    use camelmailer_core::{NewStream, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    // A broadcast stream, and the recipient unsubscribed on it.
    let stream = ServerStore::create_stream(
        &s.store,
        NewStream {
            server_id: s.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();
    s.store
        .create_suppression(NewSuppression {
            server_id: s.server.id,
            suppression_type: "unsubscribe".into(),
            address: "reader@dest.example".into(),
            reason: Some("Unsubscribed via List-Unsubscribe".into()),
            stream_id: Some(stream.id),
        })
        .await
        .unwrap();

    // A broadcast message to that address is held.
    let mut broadcast = outgoing_message(s.server.id, "reader@dest.example");
    broadcast.stream_id = Some(stream.id);
    s.sink.insert_message(&broadcast).await.unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Held
    );
    assert!(smtp.received.lock().unwrap().is_empty());

    // The same address on a transactional (default) stream is NOT blocked.
    let mut transactional = outgoing_message(s.server.id, "reader@dest.example");
    transactional.stream_id = s.server.default_stream_id;
    s.sink.insert_message(&transactional).await.unwrap();
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(matches!(outcome, ProcessOutcome::Delivered { .. }));
    assert!(smtp
        .received
        .lock()
        .unwrap()
        .iter()
        .any(|l| l == "RCPT TO:<reader@dest.example>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_wide_suppression_holds_on_every_stream() {
    use camelmailer_core::{NewStream, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    // A server-wide suppression (stream_id NULL) blocks the address on ALL
    // streams — transactional and broadcast alike.
    s.store
        .create_suppression(NewSuppression {
            server_id: s.server.id,
            suppression_type: "recipient".into(),
            address: "blocked@dest.example".into(),
            reason: Some("hard bounce".into()),
            stream_id: None,
        })
        .await
        .unwrap();

    let stream = ServerStore::create_stream(
        &s.store,
        NewStream {
            server_id: s.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();

    // A message on the broadcast stream is held despite the suppression being
    // server-wide, not stream-scoped.
    let mut on_stream = outgoing_message(s.server.id, "blocked@dest.example");
    on_stream.stream_id = Some(stream.id);
    s.sink.insert_message(&on_stream).await.unwrap();

    // And so is one on the default (transactional) stream.
    let mut on_default = outgoing_message(s.server.id, "blocked@dest.example");
    on_default.stream_id = s.server.default_stream_id;
    s.sink.insert_message(&on_default).await.unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Held
    );
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Held
    );
    // Nothing was delivered on either stream.
    assert!(smtp.received.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incoming_route_messages_are_posted_to_their_endpoint() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let endpoint = mock_http(axum::http::StatusCode::OK).await;

    let domain = s
        .store
        .create_domain(
            camelmailer_core::DomainOwner::Server(s.server.id),
            "org.example",
            true,
            None,
        )
        .await
        .unwrap();
    let route = s
        .store
        .create_route_with_endpoint(
            s.server.id,
            Some(domain.id),
            "info",
            camelmailer_core::RouteMode::Endpoint,
            Some(endpoint.url.clone()),
        )
        .await
        .unwrap();

    let mut message = outgoing_message(s.server.id, "info@org.example");
    message.scope = MessageScope::Incoming;
    message.route_id = Some(route.id);
    s.sink.insert_message(&message).await.unwrap();

    let worker = Worker::new(&worker_config(1), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::Routed);
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);

    let posts = endpoint.requests.lock().unwrap().clone();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["message"]["rcpt_to"], "info@org.example");
    assert!(posts[0]["raw_base64"].is_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incoming_messages_without_an_endpoint_are_completed_silently() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;

    let mut message = outgoing_message(s.server.id, "info@org.example");
    message.scope = MessageScope::Incoming;
    s.sink.insert_message(&message).await.unwrap();

    let worker = Worker::new(&worker_config(1), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::NothingToDo);
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliveries_and_status_are_recorded_by_the_worker() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    let message_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    worker.process_next().await.unwrap().unwrap();

    let message = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.status, "Sent");

    let deliveries = s
        .sink
        .deliveries_for_message(s.server.id, message_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "Sent");
    assert!(deliveries[0]
        .output
        .as_deref()
        .unwrap_or_default()
        .contains("250 Accepted"));
}

// ------------------------------------------------- webhook queue (commit A)

/// A mock HTTP server capturing headers and raw bodies.
type CapturedRequests = Arc<Mutex<Vec<(serde_json::Value, String)>>>; // (headers, body)

struct MockHttpFull {
    url: String,
    requests: CapturedRequests,
}

async fn mock_http_full(status: axum::http::StatusCode) -> MockHttpFull {
    use axum::extract::State;
    let requests: CapturedRequests = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new()
        .route(
            "/hook",
            axum::routing::post(
                move |State(captured): State<CapturedRequests>,
                      headers: axum::http::HeaderMap,
                      body: String| async move {
                    let header_map: serde_json::Value = headers
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.as_str().to_string(),
                                serde_json::Value::String(v.to_str().unwrap_or("").to_string()),
                            )
                        })
                        .collect::<serde_json::Map<_, _>>()
                        .into();
                    captured.lock().unwrap().push((header_map, body));
                    status
                },
            ),
        )
        .with_state(requests.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    MockHttpFull {
        url: format!("http://127.0.0.1:{port}/hook"),
        requests,
    }
}

fn signing_key_path() -> String {
    format!(
        "{}/tests/fixtures/test_signing_key.pem",
        env!("CARGO_MANIFEST_DIR")
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_payloads_are_signed_and_verifiable() {
    use rsa::signature::Verifier;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http_full(axum::http::StatusCode::OK).await;

    s.store
        .create_webhook(NewWebhook::all(s.server.id, "signed", &hook.url, true))
        .await
        .unwrap();
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let mut config = worker_config(smtp.port);
    config.camelmailer.signing_key_path = signing_key_path();
    let worker = Worker::new(&config, s.store.clone());
    worker.process_next().await.unwrap().unwrap();
    assert_eq!(worker.drain_webhooks().await.unwrap(), 1);

    let requests = hook.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let (headers, body) = &requests[0];
    assert_eq!(headers["x-camelmailer-event"], "MessageSent");
    assert!(headers["x-camelmailer-uuid"].is_string());

    // verify the RSA-SHA256 signature against the signing key's public half
    use base64::Engine;
    let signature_b64 = headers["x-camelmailer-signature"].as_str().unwrap();
    let signature_bytes = base64::engine::general_purpose::STANDARD
        .decode(signature_b64)
        .unwrap();
    let pem = std::fs::read_to_string(signing_key_path()).unwrap();
    let signer = camelmailer_worker::Signer::from_pem(&pem).unwrap();
    let verifying_key = rsa::pkcs1v15::VerifyingKey::<rsa::sha2::Sha256>::new(signer.public_key());
    let signature = rsa::pkcs1v15::Signature::try_from(signature_bytes.as_slice()).unwrap();
    verifying_key.verify(body.as_bytes(), &signature).unwrap();

    // the audit log recorded the successful attempt
    let queue = camelmailer_db::PgWebhookQueue::new(s.store.pool().clone());
    let log = queue.log_for_server(s.server.id).await.unwrap();
    assert_eq!(log.len(), 1);
    assert!(log[0].success);
    assert_eq!(log[0].status_code, Some(200));
    assert_eq!(log[0].attempt, 1);
    assert_eq!(queue.queue_size().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failing_webhooks_are_retried_with_backoff_and_logged() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http(axum::http::StatusCode::INTERNAL_SERVER_ERROR).await;

    s.store
        .create_webhook(NewWebhook::all(s.server.id, "flaky", &hook.url, false))
        .await
        .unwrap();
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    worker.process_next().await.unwrap().unwrap();

    let outcome = worker.process_next_webhook().await.unwrap().unwrap();
    assert_eq!(outcome, camelmailer_worker::WebhookOutcome::Retrying);

    let queue = camelmailer_db::PgWebhookQueue::new(s.store.pool().clone());
    // still queued but deferred: nothing ready right now
    assert_eq!(queue.queue_size().await.unwrap(), 1);
    assert!(worker.process_next_webhook().await.unwrap().is_none());

    // second attempt after clearing the backoff
    queue.clear_backoff().await.unwrap();
    let outcome = worker.process_next_webhook().await.unwrap().unwrap();
    assert_eq!(outcome, camelmailer_worker::WebhookOutcome::Retrying);

    let log = queue.log_for_server(s.server.id).await.unwrap();
    assert_eq!(log.len(), 2);
    assert!(!log[0].success);
    assert_eq!(log[0].status_code, Some(500));
    assert_eq!(log[0].attempt, 1);
    assert_eq!(log[1].attempt, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_to_a_blocked_host_is_refused_by_the_ssrf_guard() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    // The mock binds to loopback — a non-global address the guard blocks.
    let hook = mock_http(axum::http::StatusCode::OK).await;

    let webhook = s
        .store
        .create_webhook(NewWebhook::all(s.server.id, "internal", &hook.url, false))
        .await
        .unwrap();

    let queue = camelmailer_db::PgWebhookQueue::new(s.store.pool().clone());
    queue
        .enqueue(
            s.server.id,
            webhook.id,
            "uuid-blocked",
            "MessageSent",
            &hook.url,
            "{}",
            false,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();

    // Guard ON with loopback NOT allowlisted: the request must be refused.
    let mut config = worker_config(1);
    config.camelmailer.outbound_allowed_hosts = vec![];
    let worker = Worker::new(&config, s.store.clone());

    let outcome = worker.process_next_webhook().await.unwrap().unwrap();
    assert_eq!(outcome, camelmailer_worker::WebhookOutcome::Retrying);

    // The request was never sent...
    assert!(hook.requests.lock().unwrap().is_empty());
    // ...and the audit log recorded a blocked attempt (no HTTP status).
    let log = queue.log_for_server(s.server.id).await.unwrap();
    assert_eq!(log.len(), 1);
    assert!(!log[0].success);
    assert_eq!(log[0].status_code, None);
    assert!(log[0]
        .response_body
        .as_deref()
        .unwrap_or_default()
        .contains("address guard"));
}

// --------------------------------------------------------- DKIM (commit B)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outgoing_mail_with_an_authenticated_domain_is_dkim_signed() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    let domain = s
        .store
        .create_domain(
            camelmailer_core::DomainOwner::Server(s.server.id),
            "org.example",
            true,
            None,
        )
        .await
        .unwrap();

    let mut message = outgoing_message(s.server.id, "user@dest.example");
    message.domain_id = Some(domain.id);
    s.sink.insert_message(&message).await.unwrap();

    let mut config = worker_config(smtp.port);
    config.camelmailer.signing_key_path = signing_key_path();
    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(matches!(outcome, ProcessOutcome::Delivered { .. }));

    let seen = smtp.received.lock().unwrap().clone();
    let dkim_line = seen
        .iter()
        .find(|l| l.starts_with("DKIM-Signature: "))
        .expect("mock SMTP must have received a DKIM-Signature header");
    assert!(dkim_line.contains("d=org.example;"));
    assert!(dkim_line.contains("s=postal;"));
    assert!(dkim_line.contains("a=rsa-sha256;"));
    // the original message follows unmodified
    assert!(seen.iter().any(|l| l == "Subject: Pipeline"));

    // the stored message stays unsigned
    let stored = s.sink.messages_for_server(s.server.id).await.unwrap();
    assert!(!String::from_utf8_lossy(&stored[0].raw_message).contains("DKIM-Signature"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outgoing_mail_uses_the_domain_dkim_key_when_present() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    let domain_key = std::fs::read_to_string(format!(
        "{}/tests/fixtures/test_domain_key.pem",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let domain = s
        .store
        .create_server_domain(s.server.id, "org.example", Some(domain_key.clone()))
        .await
        .unwrap();

    let mut message = outgoing_message(s.server.id, "user@dest.example");
    message.domain_id = Some(domain.id);
    s.sink.insert_message(&message).await.unwrap();

    // No installation signing key configured: the signature can only come
    // from the domain's own key.
    let config = worker_config(smtp.port);
    assert!(!std::path::Path::new(&config.camelmailer.signing_key_path).exists());
    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(matches!(outcome, ProcessOutcome::Delivered { .. }));

    let seen = smtp.received.lock().unwrap().clone();
    let dkim_line = seen
        .iter()
        .find(|l| l.starts_with("DKIM-Signature: "))
        .expect("the domain key must have signed the message");
    assert!(dkim_line.contains("d=org.example;"));
    assert!(dkim_line.contains("s=postal;"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outgoing_mail_without_a_domain_is_not_dkim_signed() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let mut config = worker_config(smtp.port);
    config.camelmailer.signing_key_path = signing_key_path();
    let worker = Worker::new(&config, s.store.clone());
    worker.process_next().await.unwrap().unwrap();

    let seen = smtp.received.lock().unwrap().clone();
    assert!(!seen.iter().any(|l| l.starts_with("DKIM-Signature:")));
}

// -------------------------------------------- inspection (commit C)

/// Mock rspamd returning a fixed score/action.
async fn mock_rspamd(score: f64, action: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(
        "/checkv2",
        axum::routing::post(move |_body: axum::body::Bytes| async move {
            axum::Json(serde_json::json!({ "score": score, "action": action }))
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    port
}

/// Mock clamd speaking the INSTREAM protocol, replying with a fixed verdict.
async fn mock_clamd(reply: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                // Drain the INSTREAM upload until the client's zero-length
                // terminator (a 4-byte length prefix of 0) arrives as the final
                // four bytes. We accumulate only the bytes actually read and
                // inspect the tail, so we neither false-match on the zeroed
                // read buffer (which would close the socket mid-upload and make
                // the scan flake) nor miss a terminator split across reads.
                let mut received = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match stream.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(n) => {
                            received.extend_from_slice(&chunk[..n]);
                            if received.ends_with(&[0, 0, 0, 0]) {
                                break;
                            }
                        }
                        Err(_) => return,
                    }
                }
                stream.write_all(format!("{reply}\0").as_bytes()).await.ok();
                stream.flush().await.ok();
                stream.shutdown().await.ok();
            });
        }
    });
    port
}

async fn incoming_route_setup(s: &Setup) -> (camelmailer_core::Domain, camelmailer_core::Route) {
    let domain = s
        .store
        .create_domain(
            camelmailer_core::DomainOwner::Server(s.server.id),
            "org.example",
            true,
            None,
        )
        .await
        .unwrap();
    let route = s
        .store
        .create_route_with_endpoint(
            s.server.id,
            Some(domain.id),
            "info",
            camelmailer_core::RouteMode::Accept,
            None,
        )
        .await
        .unwrap();
    (domain, route)
}

fn incoming_message(
    server_id: camelmailer_core::Id,
    route_id: camelmailer_core::Id,
) -> QueuedMessage {
    let mut message = outgoing_message(server_id, "info@org.example");
    message.scope = MessageScope::Incoming;
    message.route_id = Some(route_id);
    message
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_incoming_mail_is_inspected_and_scored_not_spam() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let (_domain, route) = incoming_route_setup(&s).await;
    let rspamd_port = mock_rspamd(0.5, "no action").await;

    let message_id = s
        .sink
        .insert_message(&incoming_message(s.server.id, route.id))
        .await
        .unwrap();

    let mut config = worker_config(1);
    config.rspamd.enabled = true;
    config.rspamd.host = "127.0.0.1".into();
    config.rspamd.port = rspamd_port;
    config.camelmailer.default_spam_threshold = 5;
    config.camelmailer.default_spam_failure_threshold = 20;

    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::NothingToDo);

    let message = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert!(message.inspected);
    assert_eq!(message.spam_status, "NotSpam");
    assert!((message.spam_score - 0.5).abs() < 1e-9);
    assert!(!message.threat);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spam_failure_mail_is_held() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let (_domain, route) = incoming_route_setup(&s).await;
    let rspamd_port = mock_rspamd(25.0, "reject").await;

    let message_id = s
        .sink
        .insert_message(&incoming_message(s.server.id, route.id))
        .await
        .unwrap();

    let mut config = worker_config(1);
    config.rspamd.enabled = true;
    config.rspamd.host = "127.0.0.1".into();
    config.rspamd.port = rspamd_port;
    config.camelmailer.default_spam_threshold = 5;
    config.camelmailer.default_spam_failure_threshold = 20;

    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::Held);

    let message = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.spam_status, "SpamFailure");
    let deliveries = s
        .sink
        .deliveries_for_message(s.server.id, message_id)
        .await
        .unwrap();
    assert_eq!(deliveries[0].status, "Held");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn virus_mail_is_held_with_the_signature_recorded() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let (_domain, route) = incoming_route_setup(&s).await;
    let clamd_port = mock_clamd("stream: Eicar-Test-Signature FOUND").await;

    let message_id = s
        .sink
        .insert_message(&incoming_message(s.server.id, route.id))
        .await
        .unwrap();

    let mut config = worker_config(1);
    config.clamav.enabled = true;
    config.clamav.host = "127.0.0.1".into();
    config.clamav.port = clamd_port;

    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::Held);

    let message = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert!(message.threat);
    assert_eq!(
        message.threat_details.as_deref(),
        Some("Eicar-Test-Signature")
    );
    assert!(message.inspected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_virus_scan_passes() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let (_domain, route) = incoming_route_setup(&s).await;
    let clamd_port = mock_clamd("stream: OK").await;

    let message_id = s
        .sink
        .insert_message(&incoming_message(s.server.id, route.id))
        .await
        .unwrap();

    let mut config = worker_config(1);
    config.clamav.enabled = true;
    config.clamav.host = "127.0.0.1".into();
    config.clamav.port = clamd_port;

    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::NothingToDo);

    let message = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!message.threat);
    assert!(message.inspected);
}

// -------------------------------------------------- tracking (commit D)

fn html_outgoing(server_id: camelmailer_core::Id) -> QueuedMessage {
    let mut message = outgoing_message(server_id, "user@dest.example");
    message.raw_message = b"Content-Type: text/html\r\n\r\n<html><body>\
        <a href=\"https://example.com/offer\">Offer</a> and \
        <a href=\"mailto:x@y.z\">mail</a></body></html>\r\n"
        .to_vec();
    message
}

/// Write the server's tracking toggles, mirroring what the server settings
/// API persists.
async fn set_tracking_toggles(
    store: &PgStore,
    server: &camelmailer_core::Server,
    track_opens: bool,
    track_clicks: bool,
) {
    let mut server = server.clone();
    server.track_opens = track_opens;
    server.track_clicks = track_clicks;
    store.update_server(server).await.unwrap();
}

async fn enable_tracking(store: &PgStore, server: &camelmailer_core::Server) {
    set_tracking_toggles(store, server, true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn html_outgoing_mail_gets_click_links_rewritten_and_an_open_pixel() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode as Code};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    s.store
        .create_webhook(NewWebhook {
            server_id: s.server.id,
            name: "engagement".into(),
            url: hook.url.clone(),
            all_events: false,
            sign: false,
            events: vec!["MessageLoaded".into(), "MessageLinkClicked".into()],
            headers: Default::default(),
        })
        .await
        .unwrap();

    let message_id = s
        .sink
        .insert_message(&html_outgoing(s.server.id))
        .await
        .unwrap();

    enable_tracking(&s.store, &s.server).await;

    let mut config = worker_config(smtp.port);
    config.camelmailer.web_protocol = "https".into();
    config.dns.track_domain = "track.example.com".into();
    let worker = Worker::new(&config, s.store.clone());
    worker.process_next().await.unwrap().unwrap();

    // the mock SMTP body carries the rewritten click link and the pixel
    let seen = smtp.received.lock().unwrap().clone();
    let body = seen.join("\n");
    assert!(body.contains("https://track.example.com/track/c/"));
    assert!(body.contains("/track/o/"));
    assert!(body.contains(".gif"));
    // the mailto link is untouched
    assert!(body.contains("href=\"mailto:x@y.z\""));

    // pull a click token out of the rewritten body
    let click_token = body
        .split("/track/c/")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    let open_token = body
        .split("/track/o/")
        .nth(1)
        .unwrap()
        .split(".gif")
        .next()
        .unwrap()
        .to_string();

    // drive the public tracking endpoints against the resolved store
    let tracking: std::sync::Arc<dyn camelmailer_core::TrackingStore> =
        std::sync::Arc::new(s.store.clone());
    let router =
        camelmailer_api::tracking_router(std::sync::Arc::new(camelmailer_api::TrackingState {
            store: tracking,
        }));

    // click → 302 redirect to the original URL, click recorded
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/track/c/{click_token}"))
                .header("x-forwarded-for", "9.9.9.9")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), Code::FOUND);
    assert_eq!(
        response.headers().get("location").unwrap(),
        "https://example.com/offer"
    );

    // open → 1x1 gif, open recorded
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/track/o/{open_token}.gif"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), Code::OK);
    assert_eq!(response.headers().get("content-type").unwrap(), "image/gif");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[0..6], b"GIF89a");

    // the activity counts reflect one click and one open
    let (clicks, opens) = s
        .sink
        .activity_counts(s.server.id, message_id)
        .await
        .unwrap();
    assert_eq!(clicks, 1);
    assert_eq!(opens, 1);

    // and each queued its webhook, carrying the request's client details
    assert_eq!(worker.drain_webhooks().await.unwrap(), 2);
    let hooks = hook.requests.lock().unwrap().clone();
    assert_eq!(hooks[0]["event"], "MessageLinkClicked");
    assert_eq!(hooks[0]["payload"]["url"], "https://example.com/offer");
    assert_eq!(hooks[0]["payload"]["ip_address"], "9.9.9.9");
    assert_eq!(hooks[0]["payload"]["message"]["id"], message_id);
    assert_eq!(hooks[0]["payload"]["message"]["to"], "user@dest.example");
    assert_eq!(hooks[1]["event"], "MessageLoaded");
    assert_eq!(hooks[1]["payload"]["message"]["id"], message_id);
    assert_eq!(hooks[1]["payload"]["ip_address"], "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_html_mail_is_not_rewritten_for_tracking() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    // An inline-PGP-signed HTML body: top-level text/html (so it would
    // normally be tracked), but a rewrite would break the signature.
    let mut message = outgoing_message(s.server.id, "user@dest.example");
    message.raw_message = b"Content-Type: text/html\r\n\r\n\
        -----BEGIN PGP SIGNED MESSAGE-----\r\nHash: SHA256\r\n\r\n\
        <html><body><a href=\"https://example.com/offer\">Offer</a></body></html>\r\n\
        -----BEGIN PGP SIGNATURE-----\r\nabc\r\n-----END PGP SIGNATURE-----\r\n"
        .to_vec();
    let message_id = s.sink.insert_message(&message).await.unwrap();

    // Tracking is on for this server, so only the signature guard can be
    // what keeps the body untouched.
    enable_tracking(&s.store, &s.server).await;

    let mut config = worker_config(smtp.port);
    config.camelmailer.web_protocol = "https".into();
    config.dns.track_domain = "track.example.com".into();
    let worker = Worker::new(&config, s.store.clone());
    worker.process_next().await.unwrap().unwrap();

    let seen = smtp.received.lock().unwrap().clone();
    let body = seen.join("\n");
    // the signature and original link survive untouched; no tracking injected
    assert!(body.contains("-----BEGIN PGP SIGNATURE-----"));
    assert!(body.contains("href=\"https://example.com/offer\""));
    assert!(!body.contains("track.example.com/track/c/"));
    assert!(!body.contains("/track/o/"));

    // and no click/open tokens were registered for it
    let (clicks, opens) = s
        .sink
        .activity_counts(s.server.id, message_id)
        .await
        .unwrap();
    assert_eq!(clicks, 0);
    assert_eq!(opens, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_server_tracking_toggles_gate_links_and_pixel() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    let mut config = worker_config(smtp.port);
    config.camelmailer.web_protocol = "https".into();
    config.dns.track_domain = "track.example.com".into();
    let worker = Worker::new(&config, s.store.clone());

    // Both toggles off (the default): the HTML goes out untouched and no
    // click or open tokens are registered for it.
    s.sink
        .insert_message(&html_outgoing(s.server.id))
        .await
        .unwrap();
    worker.process_next().await.unwrap().unwrap();
    let seen = smtp.received.lock().unwrap().clone();
    let body = seen.join("\n");
    assert!(!body.contains("track.example.com/track/c/"));
    assert!(!body.contains("/track/o/"));
    assert!(body.contains("href=\"https://example.com/offer\""));

    // Clicks only: links are rewritten, but no pixel is injected.
    let before = smtp.received.lock().unwrap().len();
    set_tracking_toggles(&s.store, &s.server, false, true).await;
    s.sink
        .insert_message(&html_outgoing(s.server.id))
        .await
        .unwrap();
    worker.process_next().await.unwrap().unwrap();
    let seen = smtp.received.lock().unwrap().clone();
    let body = seen[before..].join("\n");
    assert!(body.contains("https://track.example.com/track/c/"));
    assert!(!body.contains("/track/o/"));

    // Opens only: the pixel is injected, but the links stay as they were.
    let before = smtp.received.lock().unwrap().len();
    set_tracking_toggles(&s.store, &s.server, true, false).await;
    s.sink
        .insert_message(&html_outgoing(s.server.id))
        .await
        .unwrap();
    worker.process_next().await.unwrap().unwrap();
    let seen = smtp.received.lock().unwrap().clone();
    let body = seen[before..].join("\n");
    assert!(body.contains("https://track.example.com/track/o/"));
    assert!(!body.contains("track.example.com/track/c/"));
    assert!(body.contains("href=\"https://example.com/offer\""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_tracking_tokens_do_not_leak_validity() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode as Code};
    use tower::ServiceExt;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;

    let tracking: std::sync::Arc<dyn camelmailer_core::TrackingStore> =
        std::sync::Arc::new(s.store.clone());
    let router =
        camelmailer_api::tracking_router(std::sync::Arc::new(camelmailer_api::TrackingState {
            store: tracking,
        }));

    // unknown click → 404
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/track/c/nope")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), Code::NOT_FOUND);

    // unknown open → still a 200 pixel (no oracle)
    let response = router
        .oneshot(
            Request::builder()
                .uri("/track/o/nope.gif")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), Code::OK);
}

// ------------------------------- outbound STARTTLS + IP pools (commit E)

/// A mock SMTP server that advertises STARTTLS and upgrades to TLS with a
/// self-signed certificate, then accepts the message. Records whether the
/// final transaction happened over TLS.
struct MockTlsSmtp {
    port: u16,
    used_tls: Arc<Mutex<bool>>,
}

async fn mock_starttls_smtp() -> MockTlsSmtp {
    use tokio_rustls::TlsAcceptor;

    let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert = rustls::pki_types::CertificateDer::from(certified.cert.der().to_vec());
    let key =
        rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der()).unwrap();
    let _ = camelmailer_worker::smtp_client::tls_provider().install_default();
    let server_config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
        camelmailer_worker::smtp_client::tls_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server_config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let used_tls = Arc::new(Mutex::new(false));
    let flag = used_tls.clone();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            let flag = flag.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                write_half.write_all(b"220 mock ESMTP\r\n").await.ok();
                // read EHLO
                let mut line = String::new();
                reader.read_line(&mut line).await.ok();
                write_half
                    .write_all(b"250-mock\r\n250 STARTTLS\r\n")
                    .await
                    .ok();
                // expect STARTTLS
                line.clear();
                reader.read_line(&mut line).await.ok();
                if !line.to_uppercase().starts_with("STARTTLS") {
                    return;
                }
                write_half
                    .write_all(b"220 Ready to start TLS\r\n")
                    .await
                    .ok();
                // upgrade
                let raw = reader.into_inner().reunite(write_half).unwrap();
                let Ok(tls_stream) = acceptor.accept(raw).await else {
                    return;
                };
                *flag.lock().unwrap() = true;
                let (tls_read, mut tls_write) = tokio::io::split(tls_stream);
                let mut reader = BufReader::new(tls_read);
                let mut in_data = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim_end();
                    if in_data {
                        if trimmed == "." {
                            in_data = false;
                            tls_write.write_all(b"250 Accepted\r\n").await.ok();
                        }
                        continue;
                    }
                    let upper = trimmed.to_ascii_uppercase();
                    let reply: &str = if upper.starts_with("EHLO") {
                        "250 mock"
                    } else if upper.starts_with("DATA") {
                        in_data = true;
                        "354 Go ahead"
                    } else if upper.starts_with("QUIT") {
                        tls_write.write_all(b"221 Bye\r\n").await.ok();
                        return;
                    } else {
                        "250 OK"
                    };
                    tls_write
                        .write_all(format!("{reply}\r\n").as_bytes())
                        .await
                        .ok();
                }
            });
        }
    });
    MockTlsSmtp { port, used_tls }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_delivery_upgrades_to_starttls_and_records_ssl() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_starttls_smtp().await;

    let message_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let mut config = worker_config(smtp.port);
    // accept the self-signed cert (openssl_verify_mode=none)
    config.smtp.openssl_verify_mode = "none".into();
    config.smtp.enable_starttls_auto = true;

    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(matches!(outcome, ProcessOutcome::Delivered { .. }));
    assert!(*smtp.used_tls.lock().unwrap(), "delivery must use STARTTLS");

    let deliveries = s
        .sink
        .deliveries_for_message(s.server.id, message_id)
        .await
        .unwrap();
    assert_eq!(deliveries[0].status, "Sent");
    assert!(
        deliveries[0].sent_with_ssl,
        "sent_with_ssl must be recorded"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_binds_the_ip_pool_source_address() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    // a pool with a loopback source address the OS will let us bind
    let ip_pool = s.store.create_ip_pool("pool", true).await.unwrap();
    s.store
        .create_ip_address(camelmailer_core::NewIpAddress {
            ip_pool_id: ip_pool.id,
            ipv4: "127.0.0.1".into(),
            ipv6: None,
            hostname: "mx.example".into(),
            priority: 10,
        })
        .await
        .unwrap();
    s.store
        .set_server_ip_pool(s.server.id, Some(ip_pool.id))
        .await
        .unwrap();

    // the resolver returns the bound source for this server
    assert_eq!(
        s.store.source_ip_for_server(s.server.id).await,
        Some("127.0.0.1".parse().unwrap())
    );

    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    // binding 127.0.0.1 as source to a 127.0.0.1 relay succeeds
    assert!(matches!(outcome, ProcessOutcome::Delivered { .. }));
    let seen = smtp.received.lock().unwrap().clone();
    assert!(seen.iter().any(|l| l == "RCPT TO:<user@dest.example>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_address_family_decides_which_pool_values_are_bound() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    // ipv4 127.0.0.1 (the relay's family) and ipv6 ::1
    let ip_pool = s.store.create_ip_pool("pool", false).await.unwrap();
    s.store
        .create_ip_address(camelmailer_core::NewIpAddress {
            ip_pool_id: ip_pool.id,
            ipv4: "127.0.0.1".into(),
            ipv6: Some("::1".into()),
            hostname: "mx.example".into(),
            priority: 10,
        })
        .await
        .unwrap();
    s.store
        .set_server_ip_pool(s.server.id, Some(ip_pool.id))
        .await
        .unwrap();
    let set_family = |family: &str| camelmailer_core::IpPool {
        address_family: Some(family.into()),
        ..ip_pool.clone()
    };

    // ipv6_only: the relay at 127.0.0.1 has no IPv6 address, so the attempt
    // fails softly and says why, without connecting.
    s.store
        .update_ip_pool(set_family("ipv6_only"))
        .await
        .unwrap();
    s.sink
        .insert_message(&outgoing_message(s.server.id, "first@dest.example"))
        .await
        .unwrap();
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    match worker.process_next().await.unwrap().unwrap() {
        ProcessOutcome::Delayed { response } => assert!(
            response.contains("no IPv6 address for 127.0.0.1 (address family ipv6_only)"),
            "{response}"
        ),
        other => panic!("expected a soft failure, got {other:?}"),
    }
    assert!(smtp.received.lock().unwrap().is_empty());

    // dual_stack: the IPv4 value is bound for the IPv4 relay and delivers.
    s.store
        .update_ip_pool(set_family("dual_stack"))
        .await
        .unwrap();
    sqlx::query("UPDATE queued_messages SET retry_after = NULL")
        .execute(s.store.pool())
        .await
        .unwrap();
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    let seen = smtp.received.lock().unwrap().clone();
    assert!(seen.iter().any(|l| l == "RCPT TO:<first@dest.example>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_with_an_empty_pool_still_delivers_as_before() {
    // A pool without a usable address never sends dual-stack from the host's
    // IPv6 address: it sends as before address families and delivers.
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let ip_pool = s.store.create_ip_pool("empty", false).await.unwrap();
    s.store
        .set_server_ip_pool(s.server.id, Some(ip_pool.id))
        .await
        .unwrap();
    s.sink
        .insert_message(&outgoing_message(s.server.id, "empty@dest.example"))
        .await
        .unwrap();
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    let seen = smtp.received.lock().unwrap().clone();
    assert!(seen.iter().any(|l| l == "RCPT TO:<empty@dest.example>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reverse_dns_run_that_cannot_read_the_pools_keeps_the_stored_results() {
    use camelmailer_worker::reverse_dns::{
        run_once, LookupError, ReverseDnsResolver, ReverseDnsState,
    };

    struct NoPtr;
    #[async_trait::async_trait]
    impl ReverseDnsResolver for NoPtr {
        async fn ptr(&self, _: std::net::IpAddr) -> Result<Vec<String>, LookupError> {
            Err(LookupError::NotFound)
        }
        async fn addresses(
            &self,
            _: &str,
            _: std::net::IpAddr,
        ) -> Result<Vec<std::net::IpAddr>, LookupError> {
            Err(LookupError::NotFound)
        }
    }

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let ip_pool = s.store.create_ip_pool("main", false).await.unwrap();
    s.store
        .create_ip_address(camelmailer_core::NewIpAddress {
            ip_pool_id: ip_pool.id,
            ipv4: "203.0.113.10".into(),
            ipv6: None,
            hostname: "out.example.com".into(),
            priority: 10,
        })
        .await
        .unwrap();
    let state = ReverseDnsState::new();
    run_once(&NoPtr, &s.store, &state, None, None, "worker-1").await;
    let stored = s.store.list_source_address_checks().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].address, "203.0.113.10");

    // The pools cannot be read (a transient storage error): the run checks
    // what it can and leaves the stored pool results alone.
    sqlx::query("ALTER TABLE ip_addresses RENAME TO ip_addresses_away")
        .execute(s.store.pool())
        .await
        .unwrap();
    run_once(&NoPtr, &s.store, &state, None, None, "worker-1").await;
    let stored = s.store.list_source_address_checks().await.unwrap();
    assert_eq!(stored.len(), 1, "a failed enumeration must not prune");

    // Once the pools read again, an address that left every pool is pruned.
    sqlx::query("ALTER TABLE ip_addresses_away RENAME TO ip_addresses")
        .execute(s.store.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM ip_addresses")
        .execute(s.store.pool())
        .await
        .unwrap();
    run_once(&NoPtr, &s.store, &state, None, None, "worker-1").await;
    assert!(s
        .store
        .list_source_address_checks()
        .await
        .unwrap()
        .is_empty());
}

// -------------------------------------- HTTP send end-to-end (P2)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_sent_message_is_delivered_by_the_worker() {
    use camelmailer_core::{DomainOwner, QueuedMessage, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    // a verified sending domain for From-authorization + DKIM
    let domain = s
        .store
        .create_domain(DomainOwner::Server(s.server.id), "org.example", true, None)
        .await
        .unwrap();

    // simulate what the HTTP /messages handler does: build+store an outgoing
    // message via the ServerStore, carrying the authenticated domain_id.
    let queued = QueuedMessage {
        server_id: s.server.id,
        rcpt_to: "user@dest.example".into(),
        mail_from: "news@org.example".into(),
        raw_message: b"From: news@org.example\r\nSubject: API send\r\n\r\nHello via HTTP.\r\n"
            .to_vec(),
        received_with_ssl: false,
        scope: MessageScope::Outgoing,
        bounce: false,
        domain_id: Some(domain.id),
        credential_id: None,
        route_id: None,
        tag: Some("api".into()),
        metadata: None,
        stream_id: None,
    };
    let sent = s.store.store_outgoing(queued).await.unwrap();
    assert_eq!(s.queue.queue_size().await.unwrap(), 1);

    // the existing worker delivers it (proving DKIM + tracking reuse)
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(matches!(outcome, ProcessOutcome::Delivered { .. }));

    // the mock SMTP saw a DKIM-signed message with our subject
    let seen = smtp.received.lock().unwrap().clone();
    assert!(seen.iter().any(|l| l == "Subject: API send"));

    let message = s
        .sink
        .message_by_id(s.server.id, sent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.status, "Sent");
    assert_eq!(message.tag.as_deref(), Some("api"));
}

// ------------------------------------------ DMARC ingestion (RUA route)

/// A raw inbound mail carrying the given payload as a base64 attachment.
fn dmarc_mail(filename: &str, content_type: &str, payload: &[u8]) -> Vec<u8> {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
    format!(
        "From: noreply-dmarc-support@acme.com\r\n\
         To: dmarc@org.example\r\n\
         Subject: Report Domain: example.com\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"B\"\r\n\
         \r\n\
         --B\r\n\
         Content-Type: {content_type}; name=\"{filename}\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         Content-Disposition: attachment; filename=\"{filename}\"\r\n\
         \r\n\
         {encoded}\r\n\
         --B--\r\n"
    )
    .into_bytes()
}

fn gzipped_fixture_report() -> Vec<u8> {
    use std::io::Write;
    let xml = std::fs::read(format!(
        "{}/tests/fixtures/dmarc/rfc-appendix-c.xml",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&xml).unwrap();
    encoder.finish().unwrap()
}

/// A route targeting `internal://dmarc-reports` on org.example.
async fn dmarc_route_setup(s: &Setup) -> camelmailer_core::Route {
    let domain = s
        .store
        .create_domain(
            camelmailer_core::DomainOwner::Server(s.server.id),
            "org.example",
            true,
            None,
        )
        .await
        .unwrap();
    s.store
        .create_route_with_endpoint(
            s.server.id,
            Some(domain.id),
            "dmarc",
            camelmailer_core::RouteMode::Endpoint,
            Some(camelmailer_core::DMARC_REPORTS_ENDPOINT.to_string()),
        )
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dmarc_route_messages_are_ingested_into_the_report_tables() {
    use camelmailer_core::ServerStore;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let route = dmarc_route_setup(&s).await;

    let mut message = outgoing_message(s.server.id, "dmarc@org.example");
    message.scope = MessageScope::Incoming;
    message.route_id = Some(route.id);
    message.raw_message = dmarc_mail(
        "acme.com!example.com!1335571200!1335657599.xml.gz",
        "application/gzip",
        &gzipped_fixture_report(),
    );
    let message_id = s.sink.insert_message(&message).await.unwrap();

    let worker = Worker::new(&worker_config(1), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::DmarcReportIngested);
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);

    // the report landed in the tenant's tables
    let reports = s
        .store
        .dmarc_reports(s.server.id, &camelmailer_core::DmarcFilter::default())
        .await
        .unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].domain, "example.com");
    assert_eq!(reports[0].org_name.as_deref(), Some("acme.com"));
    assert_eq!(reports[0].report_id, "9391651994964116463");
    assert_eq!(reports[0].record_count, 1);
    let (_, records) = s
        .store
        .dmarc_report(s.server.id, reports[0].id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].source_ip, "72.150.241.94");
    assert_eq!(records[0].count, 2);
    assert!(records[0].spf_aligned);
    assert!(!records[0].dkim_aligned);

    // the message was marked processed — and nothing was POSTed anywhere
    // (an HTTP attempt against internal:// would have failed the message)
    let stored = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Processed");
    let deliveries = s
        .sink
        .deliveries_for_message(s.server.id, message_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert!(deliveries[0]
        .details
        .as_deref()
        .unwrap_or_default()
        .contains("DMARC aggregate report"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unparseable_dmarc_route_messages_are_held_not_fatal() {
    use camelmailer_core::ServerStore;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let route = dmarc_route_setup(&s).await;

    let mut message = outgoing_message(s.server.id, "dmarc@org.example");
    message.scope = MessageScope::Incoming;
    message.route_id = Some(route.id);
    message.raw_message =
        b"From: x@y.z\r\nContent-Type: text/plain\r\n\r\nnot a report at all\r\n".to_vec();
    let message_id = s.sink.insert_message(&message).await.unwrap();

    let worker = Worker::new(&worker_config(1), s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::Held);
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);

    // held like any undeliverable inbound message; nothing was stored
    let stored = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Held");
    assert!(s
        .store
        .dmarc_reports(s.server.id, &camelmailer_core::DmarcFilter::default())
        .await
        .unwrap()
        .is_empty());

    // the worker keeps running: a second, valid report still ingests
    let mut valid = outgoing_message(s.server.id, "dmarc@org.example");
    valid.scope = MessageScope::Incoming;
    valid.route_id = Some(route.id);
    valid.raw_message = dmarc_mail(
        "report.xml.gz",
        "application/gzip",
        &gzipped_fixture_report(),
    );
    s.sink.insert_message(&valid).await.unwrap();
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::DmarcReportIngested);
}

// ---------------------------------------- ARF ingestion (feedback loop)

/// A raw inbound ARF report whose embedded original carries the given
/// broadcast `List-Unsubscribe` token.
fn arf_mail(token: &str, message_token: Option<&str>) -> Vec<u8> {
    let message_token_header = message_token
        .map(|token| format!("X-CamelMailer-MsgID: {token}\r\n"))
        .unwrap_or_default();
    format!(
        "From: abuse@isp.example\r\n\
         To: fbl@track.example.com\r\n\
         Subject: FW: spam\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/report; report-type=\"feedback-report\";\r\n\
         \tboundary=\"B\"\r\n\
         \r\n\
         --B\r\n\
         Content-Type: text/plain\r\n\
         \r\n\
         This is an email abuse report.\r\n\
         --B\r\n\
         Content-Type: message/feedback-report\r\n\
         \r\n\
         Feedback-Type: abuse\r\n\
         Version: 1\r\n\
         Original-Rcpt-To: <r@dest.example>\r\n\
         \r\n\
         --B\r\n\
         Content-Type: message/rfc822\r\n\
         \r\n\
         From: <broadcast@org.example>\r\n\
         To: <r@dest.example>\r\n\
         Subject: Newsletter\r\n\
         {message_token_header}\
         List-Unsubscribe: <http://track.example.com/track/u/{token}>, <mailto:u@org.example>\r\n\
         \r\n\
         Spam spam spam\r\n\
         --B--\r\n"
    )
    .into_bytes()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn return_path_arf_reports_precede_bounce_correlation() {
    use camelmailer_core::{NewStream, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;

    let original_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "r@dest.example"))
        .await
        .unwrap();
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();

    // A broadcast stream with an opted-in recipient and a one-click token.
    let stream = ServerStore::create_stream(
        &s.store,
        NewStream {
            server_id: s.server.id,
            name: "Broadcast".into(),
            permalink: "broadcast".into(),
            stream_type: "broadcast".into(),
            ip_pool_id: None,
        },
    )
    .await
    .unwrap();
    ServerStore::upsert_subscription(
        &s.store,
        s.server.id,
        stream.id,
        "r@dest.example",
        "subscribed",
    )
    .await
    .unwrap();
    let token = ServerStore::create_unsubscribe_token(
        &s.store,
        s.server.id,
        Some(stream.id),
        "r@dest.example",
    )
    .await
    .unwrap();

    // The ISP feedback loop delivers the ARF report to the return path and
    // quotes a valid message token. It must remain a complaint, not a bounce.
    let mut message = outgoing_message(
        s.server.id,
        &format!("{}@rp.camelmailer.com", s.server.token),
    );
    message.scope = MessageScope::Incoming;
    message.bounce = true;
    message.raw_message = arf_mail(&token, Some(&original.token));
    let message_id = s.sink.insert_message(&message).await.unwrap();

    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::FeedbackReportIngested);
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);

    // The recipient is now stream-suppressed as `complaint` and opted out.
    assert!(
        !ServerStore::is_subscribed(&s.store, s.server.id, stream.id, "r@dest.example")
            .await
            .unwrap()
    );
    assert!(ServerStore::address_suppressed(
        &s.store,
        s.server.id,
        "r@dest.example",
        Some(stream.id)
    )
    .await
    .unwrap());

    // The message was marked processed with the complaint noted.
    let stored = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Processed");
    let deliveries = s
        .sink
        .deliveries_for_message(s.server.id, message_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert!(deliveries[0]
        .details
        .as_deref()
        .unwrap_or_default()
        .contains("spam complaint recorded"));

    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.status, "Sent");
    assert_eq!(stored.bounce_for_id, None);
}

/// An ARF report for mail that carried the sender's own List-Unsubscribe
/// header (no engine `/track/u/` token), as a transactional stream does.
fn arf_mail_with_sender_unsubscribe(message_token: Option<&str>, rcpt: &str) -> Vec<u8> {
    let message_token_header = message_token
        .map(|token| format!("X-CamelMailer-MsgID: {token}\r\n"))
        .unwrap_or_default();
    format!(
        "From: feedback@isp.example\r\n\
         To: fbl@org.example\r\n\
         Subject: Complaint\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/report; report-type=\"feedback-report\"; boundary=\"B\"\r\n\
         \r\n\
         --B\r\n\
         Content-Type: message/feedback-report\r\n\
         \r\n\
         Feedback-Type: abuse\r\n\
         User-Agent: ISP-FBL/1.0\r\n\
         Version: 1\r\n\
         \r\n\
         --B\r\n\
         Content-Type: message/rfc822\r\n\
         \r\n\
         From: <news@org.example>\r\n\
         To: <{rcpt}>\r\n\
         Subject: Sequence step 2\r\n\
         {message_token_header}\
         List-Unsubscribe: <https://app.org.example/unsubscribe/abc>\r\n\
         \r\n\
         Hello\r\n\
         --B--\r\n"
    )
    .into_bytes()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arf_reports_without_an_engine_unsubscribe_token_still_fire_message_complained() {
    use camelmailer_core::ServerStore;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    s.store
        .create_webhook(NewWebhook {
            server_id: s.server.id,
            name: "complaints".into(),
            url: hook.url.clone(),
            all_events: false,
            sign: false,
            events: vec!["MessageComplained".into()],
            headers: Default::default(),
        })
        .await
        .unwrap();

    let original_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "r@dest.example"))
        .await
        .unwrap();
    // With per-server suppression switched off the sender keeps opt-out for
    // its own List-Unsubscribe (the default suppresses; see
    // feedback_loop_reports_are_counted_per_provider_and_suppress_as_the_server_chooses).
    let mut config = worker_config(smtp.port);
    config.deliverability_feedback.fbl.suppress_complainants = false;
    let worker = Worker::new(&config, s.store.clone());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();

    // 1) matched through the engine message token quoted in the original
    let mut report = outgoing_message(s.server.id, "fbl@org.example");
    report.scope = MessageScope::Incoming;
    report.raw_message = arf_mail_with_sender_unsubscribe(Some(&original.token), "r@dest.example");
    let report_id = s.sink.insert_message(&report).await.unwrap();
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::FeedbackReportIngested
    );
    let deliveries = s
        .sink
        .deliveries_for_message(s.server.id, report_id)
        .await
        .unwrap();
    assert_eq!(
        deliveries[0].details.as_deref(),
        Some(format!("spam complaint recorded for <msg:{original_id}>").as_str())
    );

    // 2) a report with no token falls back to the recipient
    report.raw_message = arf_mail_with_sender_unsubscribe(None, "r@dest.example");
    s.sink.insert_message(&report).await.unwrap();
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::FeedbackReportIngested
    );

    assert_eq!(worker.drain_webhooks().await.unwrap(), 2);
    let hooks = hook.requests.lock().unwrap().clone();
    for hook in &hooks {
        assert_eq!(hook["event"], "MessageComplained");
        assert_eq!(hook["payload"]["message"]["id"], original_id);
        assert_eq!(hook["payload"]["message"]["token"], original.token);
        assert_eq!(hook["payload"]["message"]["direction"], "outgoing");
        assert_eq!(hook["payload"]["address"], "r@dest.example");
        assert_eq!(hook["payload"]["feedback_type"], "abuse");
        assert_eq!(hook["payload"]["user_agent"], "ISP-FBL/1.0");
    }

    // Suppression off: no suppression, and the original keeps its delivery
    // status.
    assert!(
        !ServerStore::address_suppressed(&s.store, s.server.id, "r@dest.example", None)
            .await
            .unwrap()
    );
    let original = s
        .sink
        .message_by_id(s.server.id, original_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.status, "Sent");
}

/// Feedback-loop reports are counted per reporting provider and day (a
/// JMRP report from Hotmail counts for `microsoft`), and with
/// `deliverability_feedback.fbl.suppress_complainants` the complainant of a
/// transactional message is suppressed for that message's stream. Off by
/// default: transactional mail to the complainant keeps flowing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feedback_loop_reports_are_counted_per_provider_and_suppress_as_the_server_chooses() {
    use camelmailer_core::feedback::{provider, source};
    use camelmailer_core::{FeedbackStore, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    // (installation default, the server's own choice, suppressed?)
    for (default, choice, suppress, rcpt) in [
        (true, None, true, "default@dest.example"),
        (true, Some(false), false, "keep@dest.example"),
        (false, Some(true), true, "stop@dest.example"),
        (false, None, false, "off@dest.example"),
    ] {
        let mut config = worker_config(smtp.port);
        config.deliverability_feedback.fbl.suppress_complainants = default;
        s.store
            .set_server_complaint_suppression(s.server.id, choice)
            .await
            .unwrap();
        let worker = Worker::new(&config, s.store.clone());
        let original_id = s
            .sink
            .insert_message(&outgoing_message(s.server.id, rcpt))
            .await
            .unwrap();
        assert!(matches!(
            worker.process_next().await.unwrap().unwrap(),
            ProcessOutcome::Delivered { .. }
        ));
        let original = s
            .sink
            .message_by_id(s.server.id, original_id)
            .await
            .unwrap()
            .unwrap();
        let mut report = outgoing_message(s.server.id, "fbl@org.example");
        report.scope = MessageScope::Incoming;
        report.raw_message = String::from_utf8(arf_mail_with_sender_unsubscribe(
            Some(&original.token),
            rcpt,
        ))
        .unwrap()
        .replace("From: feedback@isp.example", "From: staff@hotmail.com")
        .into_bytes();
        s.sink.insert_message(&report).await.unwrap();
        assert_eq!(
            worker.process_next().await.unwrap().unwrap(),
            ProcessOutcome::FeedbackReportIngested
        );
        assert_eq!(
            ServerStore::address_suppressed(&s.store, s.server.id, rcpt, None)
                .await
                .unwrap(),
            suppress,
            "{rcpt}"
        );
    }
    let counts = s
        .store
        .latest_feedback_snapshots(source::FBL)
        .await
        .unwrap();
    assert_eq!(counts.len(), 1);
    assert_eq!(counts[0].provider, provider::MICROSOFT);
    assert_eq!(counts[0].metrics["complaints"], 4);
    assert_eq!(counts[0].detail, "4 complaints reported");

    // The raw reports carry recipient data: retention empties them and
    // keeps the counts.
    let pool = s.store.pool().clone();
    let reports: i64 = sqlx::query_scalar("SELECT count(*) FROM feedback_reports")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(reports, 4);
    assert_eq!(
        s.store
            .purge_feedback_reports(chrono::Utc::now() - chrono::Duration::days(1), 100)
            .await
            .unwrap(),
        0,
        "nothing older than the cutoff yet"
    );
    assert_eq!(
        s.store
            .purge_feedback_reports(chrono::Utc::now() + chrono::Duration::seconds(1), 3)
            .await
            .unwrap(),
        4
    );
    let reports: i64 = sqlx::query_scalar("SELECT count(*) FROM feedback_reports")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(reports, 0);
    let counts = s
        .store
        .latest_feedback_snapshots(source::FBL)
        .await
        .unwrap();
    assert_eq!(counts[0].metrics["complaints"], 4);
}

// ------------------------------------------------ lifecycle webhooks

/// A receiver that records (headers, body) and answers `status`.
async fn start_lifecycle_receiver(
    status: u16,
) -> (String, Arc<Mutex<Vec<(axum::http::HeaderMap, String)>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hooks", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<(axum::http::HeaderMap, String)>>> = Arc::default();
    let log = seen.clone();
    let app = axum::Router::new().route(
        "/hooks",
        axum::routing::post(move |headers: axum::http::HeaderMap, body: String| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push((headers, body));
                axum::http::StatusCode::from_u16(status).unwrap()
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

fn lifecycle_config(urls: Vec<String>) -> camelmailer_config::Config {
    let mut config = camelmailer_config::Config::default();
    config.lifecycle_webhooks.urls = urls;
    config.lifecycle_webhooks.secret = Some("whsec_test".into());
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_events_are_delivered_signed_to_every_url() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let store = PgStore::new(pool.clone());
    let (first, first_seen) = start_lifecycle_receiver(200).await;
    let (second, second_seen) = start_lifecycle_receiver(204).await;
    let event = camelmailer_core::LifecycleEvent::new(
        camelmailer_core::lifecycle::USER_REGISTERED,
        serde_json::json!({ "user": { "email_address": "ada@example.com" } }),
    );
    store.enqueue_lifecycle_event(&event).await.unwrap();

    let worker = Worker::new(&lifecycle_config(vec![first, second]), store);
    assert_eq!(
        worker.process_next_lifecycle_event().await.unwrap(),
        Some(camelmailer_worker::WebhookOutcome::Delivered)
    );
    assert_eq!(worker.process_next_lifecycle_event().await.unwrap(), None);

    for seen in [first_seen, second_seen] {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (headers, body) = &seen[0];
        assert_eq!(body, &event.body());
        assert_eq!(headers["x-camelmailer-event"], "user.registered");
        assert_eq!(headers["x-camelmailer-event-id"], event.id.as_str());
        let signature = headers["x-camelmailer-signature"].to_str().unwrap();
        let now = chrono::Utc::now().timestamp();
        assert!(camelmailer_core::lifecycle::verify_signature(
            "whsec_test",
            signature,
            body,
            now,
            300
        ));
        assert!(!camelmailer_core::lifecycle::verify_signature(
            "wrong", signature, body, now, 300
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_lifecycle_url_is_retried_with_backoff() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let store = PgStore::new(pool.clone());
    let (url, seen) = start_lifecycle_receiver(500).await;
    store
        .enqueue_lifecycle_event(&camelmailer_core::LifecycleEvent::new(
            camelmailer_core::lifecycle::ORGANIZATION_DELETED,
            serde_json::json!({}),
        ))
        .await
        .unwrap();
    let worker = Worker::new(&lifecycle_config(vec![url]), store);
    assert_eq!(
        worker.process_next_lifecycle_event().await.unwrap(),
        Some(camelmailer_worker::WebhookOutcome::Retrying)
    );
    // Backed off, so not ready again yet.
    assert_eq!(worker.process_next_lifecycle_event().await.unwrap(), None);
    assert_eq!(seen.lock().unwrap().len(), 1);
    let queue = camelmailer_db::PgLifecycleQueue::new(pool, 1);
    let pending = queue.pending().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].attempts, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_lifecycle_urls_housekeeping_drops_the_outbox() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let store = PgStore::new(pool.clone());
    store
        .enqueue_lifecycle_event(&camelmailer_core::LifecycleEvent::new(
            camelmailer_core::lifecycle::ORGANIZATION_CREATED,
            serde_json::json!({}),
        ))
        .await
        .unwrap();
    let worker = Worker::new(&camelmailer_config::Config::default(), store);
    assert_eq!(worker.process_next_lifecycle_event().await.unwrap(), None);
    worker.housekeep().await.unwrap();
    let queue = camelmailer_db::PgLifecycleQueue::new(pool, 1);
    assert!(queue.pending().await.unwrap().is_empty());
}

// ---------------------------------------------------------- data retention

struct RetentionFixture {
    pool: PgPool,
    store: PgStore,
    org: camelmailer_core::Organization,
    server: camelmailer_core::Server,
    /// Last, so the pool and store above are dropped before the database.
    _db: TestDatabase,
}

async fn retention_fixture(base: &str) -> RetentionFixture {
    let (db, pool) = test_pool(base).await;
    let store = PgStore::new(pool.clone());
    let org = store
        .create_organization(NewOrganization {
            name: "Ret".into(),
            permalink: "ret".into(),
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
    RetentionFixture {
        pool,
        store,
        org,
        server,
        _db: db,
    }
}

impl RetentionFixture {
    /// Store an outgoing message created `age_days` ago (not queued).
    async fn message(&self, age_days: i64) -> i64 {
        use camelmailer_core::ServerStore;
        let sent = self
            .store
            .store_outgoing(QueuedMessage {
                server_id: self.server.id,
                rcpt_to: format!("r{age_days}@d.example"),
                mail_from: "a@b.example".into(),
                raw_message: b"Subject: x\r\n\r\nsecret body".to_vec(),
                received_with_ssl: false,
                scope: MessageScope::Outgoing,
                bounce: false,
                domain_id: None,
                credential_id: None,
                route_id: None,
                tag: None,
                metadata: None,
                stream_id: None,
            })
            .await
            .unwrap();
        let mut tx = self.tenant().await;
        sqlx::query(
            "UPDATE messages SET created_at = now() - make_interval(days => $1::int) WHERE id = $2",
        )
        .bind(age_days as i32)
        .bind(sent.id)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO deliveries (server_id, message_id, status, details, created_at)
             VALUES ($1, $2, 'Sent', 'ok', now())",
        )
        .bind(self.server.id as i64)
        .bind(sent.id)
        .execute(&mut *tx)
        .await
        .ok();
        tx.commit().await.unwrap();
        sqlx::query("DELETE FROM queued_messages WHERE message_id = $1")
            .bind(sent.id)
            .execute(&self.pool)
            .await
            .unwrap();
        sent.id
    }

    async fn tenant(&self) -> sqlx::Transaction<'static, Postgres> {
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('camelmailer.server_id', $1, true)")
            .bind(self.server.id.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        tx
    }

    /// (id, raw length, content purged) of every message.
    async fn messages(&self) -> Vec<(i64, usize, bool)> {
        let mut tx = self.tenant().await;
        let rows = sqlx::query(
            "SELECT id, length(raw_message) AS len, content_purged_at IS NOT NULL AS purged
             FROM messages ORDER BY id",
        )
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        use sqlx::Row;
        rows.iter()
            .map(|row| {
                (
                    row.get::<i64, _>("id"),
                    row.get::<i32, _>("len") as usize,
                    row.get::<bool, _>("purged"),
                )
            })
            .collect()
    }

    async fn count_in_tenant(&self, table: &str) -> i64 {
        let mut tx = self.tenant().await;
        let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        count
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn set_overrides(&self, overrides: camelmailer_core::RetentionOverrides) {
        self.store
            .set_organization_policy(
                self.org.id,
                &camelmailer_core::OrganizationPolicy {
                    retention: overrides,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
}

fn retention_config(yaml: &str) -> camelmailer_config::Config {
    let mut config = camelmailer_config::Config::from_yaml(yaml).unwrap();
    // Small batches so the loop runs more than once.
    config.retention.batch_size = 2;
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_keeps_every_message_forever() {
    let base = require_db!();
    let f = retention_fixture(&base).await;
    f.message(4000).await;
    let worker = Worker::new(&retention_config(""), f.store.clone());
    let report = worker.apply_retention().await.unwrap();
    assert_eq!(report.messages_deleted, 0);
    assert_eq!(report.message_content_purged, 0);
    assert_eq!(f.messages().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn content_is_purged_before_metadata_is_deleted() {
    let base = require_db!();
    let f = retention_fixture(&base).await;
    let fresh = f.message(1).await;
    let mid = f.message(40).await;
    let mid2 = f.message(41).await;
    let mid3 = f.message(42).await;
    let old = f.message(400).await;
    let worker = Worker::new(
        &retention_config("retention:\n  message_content_days: 30\n  message_metadata_days: 365\n"),
        f.store.clone(),
    );
    let report = worker.apply_retention().await.unwrap();
    assert_eq!(report.messages_deleted, 1);
    assert_eq!(
        report.message_content_purged, 3,
        "batched over two statements"
    );
    let messages = f.messages().await;
    let ids: Vec<i64> = messages.iter().map(|m| m.0).collect();
    assert!(!ids.contains(&old));
    for (id, len, purged) in &messages {
        if *id == fresh {
            assert!(*len > 0 && !purged);
        } else {
            assert!([mid, mid2, mid3].contains(id));
            assert_eq!(*len, 0);
            assert!(*purged);
        }
    }
    // The deleted message took its deliveries along.
    let deliveries = f.count_in_tenant("deliveries").await;
    assert_eq!(deliveries, 4);
    // A second pass finds nothing new.
    assert!(
        worker
            .apply_retention()
            .await
            .unwrap()
            .message_content_purged
            == 0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_deprecated_message_retention_days_still_deletes_messages() {
    let base = require_db!();
    let f = retention_fixture(&base).await;
    f.message(1).await;
    f.message(100).await;
    let worker = Worker::new(
        &retention_config("camelmailer:\n  message_retention_days: 30\n"),
        f.store.clone(),
    );
    assert_eq!(worker.apply_retention().await.unwrap().messages_deleted, 1);
    assert_eq!(f.messages().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_organization_override_beats_the_installation_default() {
    let base = require_db!();
    let f = retention_fixture(&base).await;
    f.message(10).await;
    f.message(100).await;
    // Installation keeps 30 days; this organization keeps forever.
    f.set_overrides(camelmailer_core::RetentionOverrides {
        message_metadata_days: Some(0),
        ..Default::default()
    })
    .await;
    let worker = Worker::new(
        &retention_config("retention:\n  message_metadata_days: 30\n"),
        f.store.clone(),
    );
    assert_eq!(worker.apply_retention().await.unwrap().messages_deleted, 0);
    // Installation keeps forever; this organization keeps 5 days.
    f.set_overrides(camelmailer_core::RetentionOverrides {
        message_metadata_days: Some(5),
        ..Default::default()
    })
    .await;
    let worker = Worker::new(&retention_config(""), f.store.clone());
    assert_eq!(worker.apply_retention().await.unwrap().messages_deleted, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_logs_dmarc_reports_and_auth_events_expire_by_class() {
    let base = require_db!();
    let f = retention_fixture(&base).await;
    let mut tx = f.tenant().await;
    for age in [1, 100] {
        sqlx::query(
            "INSERT INTO webhook_request_log
                 (server_id, uuid, event, url, attempt, success, created_at)
             VALUES ($1, 'u', 'MessageSent', 'https://x', 1, true,
                     now() - make_interval(days => $2::int))",
        )
        .bind(f.server.id as i64)
        .bind(age)
        .execute(&mut *tx)
        .await
        .unwrap();
        let report_id: i64 = sqlx::query_scalar(
            "INSERT INTO dmarc_reports
                 (server_id, domain, report_id, date_range_begin, date_range_end, received_at)
             VALUES ($1, 'd.example', $2, now(), now(), now() - make_interval(days => $3::int))
             RETURNING id",
        )
        .bind(f.server.id as i64)
        .bind(format!("r{age}"))
        .bind(age)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO dmarc_report_records
                 (server_id, report_id, source_ip, count, disposition, dkim_aligned, spf_aligned)
             VALUES ($1, $2, '192.0.2.1', 1, 'none', true, true)",
        )
        .bind(f.server.id as i64)
        .bind(report_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    for age in [1, 100] {
        sqlx::query(
            "INSERT INTO auth_events (email_address, event, created_at)
             VALUES ('a@b.example', 'login.success', now() - make_interval(days => $1::int))",
        )
        .bind(age)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let worker = Worker::new(
        &retention_config(
            "retention:\n  webhook_log_days: 30\n  dmarc_report_days: 30\n  auth_event_days: 30\n",
        ),
        f.store.clone(),
    );
    let report = worker.apply_retention().await.unwrap();
    assert_eq!(report.webhook_log_deleted, 1);
    assert_eq!(report.dmarc_reports_deleted, 1);
    assert_eq!(report.auth_events_deleted, 1);
    assert_eq!(f.count_in_tenant("webhook_request_log").await, 1);
    assert_eq!(f.count_in_tenant("dmarc_reports").await, 1);
    assert_eq!(f.count_in_tenant("dmarc_report_records").await, 1);
    assert_eq!(f.count("auth_events").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_auth_tokens_are_always_deleted_and_live_ones_kept() {
    let base = require_db!();
    let f = retention_fixture(&base).await;
    let user = f
        .store
        .create_user(camelmailer_core::NewUser {
            email_address: "u@b.example".into(),
            first_name: "U".into(),
            last_name: "B".into(),
            admin: false,
        })
        .await
        .unwrap();
    for (hash, offset) in [("expired", -1), ("live", 1)] {
        for table in ["auth_sessions", "password_resets"] {
            sqlx::query(&format!(
                "INSERT INTO {table} (user_id, token_hash, expires_at)
                 VALUES ($1, $2, now() + make_interval(hours => $3::int))"
            ))
            .bind(user.id as i64)
            .bind(format!("{table}-{hash}"))
            .bind(offset)
            .execute(&f.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO oidc_states (state, pkce_verifier, nonce, expires_at)
             VALUES ($1, 'v', 'n', now() + make_interval(hours => $2::int))",
        )
        .bind(hash)
        .bind(offset)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    // The default configuration: everything else is kept forever.
    let worker = Worker::new(&retention_config(""), f.store.clone());
    let report = worker.apply_retention().await.unwrap();
    assert_eq!(report.expired_tokens_deleted, 3);
    assert_eq!(f.count("auth_sessions").await, 1);
    assert_eq!(f.count("password_resets").await, 1);
    assert_eq!(f.count("oidc_states").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_user_anonymises_their_audit_events() {
    let base = require_db!();
    let f = retention_fixture(&base).await;
    let user = f
        .store
        .create_user(camelmailer_core::NewUser {
            email_address: "gone@b.example".into(),
            first_name: "G".into(),
            last_name: "B".into(),
            admin: false,
        })
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO auth_events (user_id, email_address, event) VALUES ($1, 'gone@b.example', 'login.success')",
    )
    .bind(user.id as i64)
    .execute(&f.pool)
    .await
    .unwrap();
    assert!(f.store.delete_user(user.id).await.unwrap());
    let (user_id, email): (Option<i64>, Option<String>) =
        sqlx::query_as("SELECT user_id, email_address FROM auth_events")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(user_id, None);
    assert_eq!(email, None);
}

/// Start `worker.run_until` in the background with a shutdown it controls.
fn run_in_background(
    worker: Worker,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), camelmailer_worker::LoopFailed>>,
) {
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(Arc::new(worker).run_until(async move {
        let _ = stopped.await;
    }));
    (stop, handle)
}

async fn queue_row_state(pool: &PgPool) -> Option<(Option<String>, i32)> {
    sqlx::query_as::<_, (Option<String>, i32)>("SELECT locked_by, attempts FROM queued_messages")
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// The remote has the whole message and holds its `250` when the grace
/// period runs out. It may well accept it, so the row must not go straight
/// back to the queue (a duplicate); it keeps its lock for the lease, as
/// after a crash, with no attempt counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_keeps_a_delivery_stopped_after_its_data_locked_for_the_lease() {
    let base = require_db!();
    let (_db, pool) = test_pool_with_connections(&base, 6).await;
    let s = setup(pool.clone()).await;
    let smtp = paused_mock_smtp("250 Accepted").await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone())
        .with_shutdown_grace(std::time::Duration::from_millis(300));
    let worker_id = worker.worker_id().to_string();
    let (stop, handle) = run_in_background(worker);

    // The remote holds its reply, so the delivery is in flight.
    smtp.final_response_ready.notified().await;
    assert_eq!(
        queue_row_state(&pool).await,
        Some((Some(worker_id.clone()), 0)),
        "the delivery holds its row"
    );

    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), handle)
        .await
        .expect("the worker stops within its grace period")
        .unwrap()
        .unwrap();

    // Still locked by the stopped worker, no attempt counted: another worker
    // takes it once the lease runs out, not now.
    assert_eq!(
        queue_row_state(&pool).await,
        Some((Some(worker_id.clone()), 0))
    );
    assert!(PgQueue::new(pool.clone())
        .dequeue("another-worker")
        .await
        .unwrap()
        .is_none());
    smtp.final_response_release.notify_one();
}

/// The receiver accepted the message, but recording that failed. The row
/// stays locked by this worker; a shutdown must not hand it back for an
/// immediate resend of a delivered message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_keeps_a_row_whose_recording_failed_after_the_250() {
    let base = require_db!();
    let (_db, pool) = test_pool_with_connections(&base, 6).await;
    let s = setup(pool.clone()).await;
    let smtp = mock_smtp("250 Accepted").await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    // Recording the delivery fails after the remote's 250.
    sqlx::query(
        "CREATE FUNCTION fail_delivery() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'recording failed'; END $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_delivery BEFORE INSERT ON deliveries
         FOR EACH ROW EXECUTE FUNCTION fail_delivery()",
    )
    .execute(&pool)
    .await
    .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone())
        .with_shutdown_grace(std::time::Duration::from_secs(5));
    let worker_id = worker.worker_id().to_string();
    let (stop, handle) = run_in_background(worker);

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !smtp.received.lock().unwrap().iter().any(|line| line == ".") {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the remote received the message");
    // Let the worker run into the failed recording.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), handle)
        .await
        .expect("the worker stops")
        .unwrap()
        .unwrap();

    assert_eq!(queue_row_state(&pool).await, Some((Some(worker_id), 0)));
    let deliveries = smtp
        .received
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line.to_ascii_uppercase().starts_with("MAIL FROM"))
        .count();
    assert_eq!(deliveries, 1, "sent exactly once");
}

/// A shutdown that arrives while the main loop is delivering a message lets
/// that delivery finish, but starts no webhook request after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_starts_no_webhook_after_the_running_delivery() {
    let base = require_db!();
    let (_db, pool) = test_pool_with_connections(&base, 6).await;
    let s = setup(pool.clone()).await;
    let smtp = paused_mock_smtp("250 Accepted").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    let webhook = s
        .store
        .create_webhook(NewWebhook::all(s.server.id, "hook", &hook.url, false))
        .await
        .unwrap();
    camelmailer_db::PgWebhookQueue::new(pool.clone())
        .enqueue(
            s.server.id,
            webhook.id,
            "u-1",
            "MessageSent",
            &hook.url,
            "{}",
            false,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
    let message_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    // One loop only, so the delivery and the webhooks share the main loop.
    let mut config = worker_config(smtp.port);
    config.worker.threads = 1;
    let worker = Worker::new(&config, s.store.clone())
        .with_shutdown_grace(std::time::Duration::from_secs(10));
    let (stop, handle) = run_in_background(worker);

    smtp.final_response_ready.notified().await;
    stop.send(()).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    smtp.final_response_release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(15), handle)
        .await
        .expect("the worker stops")
        .unwrap()
        .unwrap();

    let stored = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Sent", "the running delivery finished");
    assert!(
        hook.requests.lock().unwrap().is_empty(),
        "no webhook was sent after the shutdown request"
    );
    let unattempted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM webhook_requests WHERE attempts = 0 AND locked_by IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        unattempted >= 1,
        "the queued webhook waits for the next worker"
    );
}

/// A receiver that holds its greeting back for `delay` (as Hornetsecurity
/// does), then accepts the message.
async fn slow_greeting_mock_smtp(delay: std::time::Duration) -> MockSmtp {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let captured = received.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let captured = captured.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                tokio::time::sleep(delay).await;
                write_half
                    .write_all(b"220 slow.example ESMTP\r\n")
                    .await
                    .ok();
                let mut in_data = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim_end().to_string();
                    captured.lock().unwrap().push(trimmed.clone());
                    if in_data {
                        if trimmed == "." {
                            in_data = false;
                            write_half.write_all(b"250 Queued\r\n").await.ok();
                        }
                        continue;
                    }
                    let upper = trimmed.to_ascii_uppercase();
                    let reply: &str = if upper.starts_with("EHLO") {
                        "250-slow.example\r\n250 OK"
                    } else if upper.starts_with("DATA") {
                        in_data = true;
                        "354 Go ahead"
                    } else if upper.starts_with("QUIT") {
                        write_half.write_all(b"221 Bye\r\n").await.ok();
                        return;
                    } else {
                        "250 OK"
                    };
                    write_half
                        .write_all(format!("{reply}\r\n").as_bytes())
                        .await
                        .ok();
                }
            });
        }
    });
    MockSmtp { port, received }
}

/// End to end through the long-running worker (`run_until`, the path the
/// binary takes): the first endpoint refuses the connection, the second holds
/// its greeting back longer than the connect timeout. The message is still
/// delivered, once, and the worker shuts down cleanly with nothing locked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_running_worker_delivers_past_a_dead_first_endpoint_to_a_slow_greeting() {
    let base = require_db!();
    let (_db, pool) = test_pool_with_connections(&base, 6).await;
    let s = setup(pool.clone()).await;
    let dead_port = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    let slow = slow_greeting_mock_smtp(std::time::Duration::from_millis(1500)).await;
    let message_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let mut config = worker_config(slow.port);
    config.camelmailer.smtp_relays = vec![
        format!("smtp://127.0.0.1:{dead_port}"),
        format!("smtp://127.0.0.1:{}", slow.port),
    ];
    // Shorter than the held-back greeting: the greeting is read with the
    // read timeout, not the connect timeout.
    config.smtp_client.open_timeout = 1;
    config.camelmailer.queued_message_lock_stale_seconds = Some(90);
    let worker = Worker::new(&config, s.store.clone())
        .with_heartbeat_interval(std::time::Duration::from_millis(200));
    let (stop, handle) = run_in_background(worker);

    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let stored = s
                .sink
                .message_by_id(s.server.id, message_id)
                .await
                .unwrap()
                .unwrap();
            if stored.status == "Sent" {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the message is delivered");

    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(15), handle)
        .await
        .expect("the worker stops")
        .unwrap()
        .unwrap();
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    let mails = slow
        .received
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line.to_ascii_uppercase().starts_with("MAIL FROM"))
        .count();
    assert_eq!(mails, 1, "delivered once, by the second endpoint");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_lets_a_delivery_finish_within_the_grace_period() {
    let base = require_db!();
    let (_db, pool) = test_pool_with_connections(&base, 6).await;
    let s = setup(pool.clone()).await;
    let smtp = paused_mock_smtp("250 Accepted").await;
    let message_id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone())
        .with_shutdown_grace(std::time::Duration::from_secs(10));
    let (stop, handle) = run_in_background(worker);

    smtp.final_response_ready.notified().await;
    stop.send(()).unwrap();
    // The remote answers only after the shutdown was requested.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    smtp.final_response_release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(15), handle)
        .await
        .expect("the worker stops")
        .unwrap()
        .unwrap();

    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    let stored = s
        .sink
        .message_by_id(s.server.id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "Sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_heartbeat_keeps_a_long_delivery_from_being_taken_over() {
    let base = require_db!();
    let (_db, pool) = test_pool_with_connections(&base, 6).await;
    let s = setup(pool.clone()).await;
    let smtp = paused_mock_smtp("250 Accepted").await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let mut config = worker_config(smtp.port);
    config.camelmailer.queued_message_lock_stale_seconds = Some(300);
    let worker = Worker::new(&config, s.store.clone())
        .with_heartbeat_interval(std::time::Duration::from_millis(100))
        .with_shutdown_grace(std::time::Duration::from_millis(300));
    let (stop, handle) = run_in_background(worker);

    smtp.final_response_ready.notified().await;
    // Pretend the delivery has run for an hour, far past the lease.
    sqlx::query("UPDATE queued_messages SET locked_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let age_seconds: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM now() - locked_at)::float8 FROM queued_messages",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        age_seconds < 5.0,
        "the heartbeat refreshed the lock ({age_seconds} s old)"
    );
    let other = PgQueue::with_stale_lock_seconds(pool.clone(), 300);
    assert!(
        other.dequeue("another-host").await.unwrap().is_none(),
        "a live delivery is not taken over"
    );

    stop.send(()).unwrap();
    handle.await.unwrap().unwrap();
    smtp.final_response_release.notify_one();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_in_seconds_replaces_the_one_in_days() {
    let mut config = camelmailer_config::Config::default();
    assert_eq!(config.camelmailer.queue_lock_lease_seconds(), 86_400);
    config.camelmailer.queued_message_lock_stale_seconds = Some(300);
    assert_eq!(config.camelmailer.queue_lock_lease_seconds(), 300);
    config.camelmailer.queued_message_lock_stale_seconds = Some(10);
    assert_eq!(config.camelmailer.queue_lock_lease_seconds(), 90);
}

/// Put the test server into a new IP pool with the given (address, priority)
/// entries. Returns the pool id.
async fn pool_with(s: &Setup, addresses: &[(&str, i32)]) -> camelmailer_core::Id {
    let pool = s.store.create_ip_pool("pool", false).await.unwrap();
    for (ipv4, priority) in addresses {
        s.store
            .create_ip_address(camelmailer_core::NewIpAddress {
                ip_pool_id: pool.id,
                ipv4: (*ipv4).into(),
                ipv6: None,
                hostname: format!("host-{ipv4}.example"),
                priority: *priority,
            })
            .await
            .unwrap();
    }
    s.store
        .set_server_ip_pool(s.server.id, Some(pool.id))
        .await
        .unwrap();
    pool.id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_aware_worker_sends_from_the_pool_address_its_host_holds() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    // 192.0.2.1 (TEST-NET-1) is never local; it has the better priority, so
    // the legacy choice picks it and fails to bind.
    pool_with(&s, &[("192.0.2.1", 1), ("127.0.0.1", 10)]).await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let legacy = Worker::new(&worker_config(smtp.port), s.store.clone());
    let outcome = legacy.process_next().await.unwrap().unwrap();
    assert!(
        matches!(outcome, ProcessOutcome::Delayed { .. }),
        "{outcome:?}"
    );

    s.queue.clear_backoff().await.unwrap();
    let mut config = worker_config(smtp.port);
    config.worker.host_aware_pools = true;
    let host_aware = Worker::new(&config, s.store.clone());
    let outcome = host_aware.process_next().await.unwrap().unwrap();
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_without_a_local_address_is_left_to_other_hosts_without_an_attempt() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    let smtp = mock_smtp("250 Accepted").await;
    let pool_id = pool_with(&s, &[("192.0.2.1", 1)]).await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let mut config = worker_config(smtp.port);
    config.worker.host_aware_pools = true;
    let worker = Worker::new(&config, s.store.clone());
    // The queue's pool filter already skips the row: this host holds no
    // address of its pool.
    assert!(worker.process_next().await.unwrap().is_none());

    // A row queued without a pool (before the column existed) is dequeued,
    // then handed back without an attempt.
    sqlx::query("UPDATE queued_messages SET source_pool_id = NULL")
        .execute(&pool)
        .await
        .unwrap();
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::ForeignPool);
    let (locked_by, attempts, wait): (Option<String>, i32, f64) = sqlx::query_as(
        "SELECT locked_by, attempts, extract(epoch FROM retry_after - now())::float8
         FROM queued_messages",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(locked_by.is_none());
    assert_eq!(attempts, 0);
    assert!(
        wait > 20.0 && wait <= 30.0,
        "retry in about 30 s, got {wait}"
    );
    assert!(smtp.received.lock().unwrap().is_empty(), "nothing was sent");

    // The hand-back recorded the pool, so the queue filter skips the row from
    // now on instead of every foreign worker bouncing it every 30 s.
    let recorded: Option<i64> = sqlx::query_scalar("SELECT source_pool_id FROM queued_messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(recorded, Some(pool_id as i64));
    s.queue.clear_backoff().await.unwrap();
    assert!(worker.process_next().await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_whose_server_moved_to_another_pool_is_still_delivered() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    let smtp = mock_smtp("250 Accepted").await;
    // Queued while the server sent from a pool no host holds ...
    let old_pool = pool_with(&s, &[("192.0.2.1", 1)]).await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    // ... then the server moved to a pool this host holds.
    let new_pool = pool_with(&s, &[("127.0.0.1", 1)]).await;
    assert_ne!(old_pool, new_pool);

    let mut config = worker_config(smtp.port);
    config.worker.host_aware_pools = true;
    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().expect("row is served");
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_of_a_deleted_pool_is_still_delivered() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    let smtp = mock_smtp("250 Accepted").await;
    let gone = pool_with(&s, &[("192.0.2.1", 1)]).await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    // Deleting the pool sets servers.ip_pool_id to NULL; the queue row keeps
    // the old id (no foreign key).
    assert!(s.store.delete_ip_pool(gone).await.unwrap());

    let mut config = worker_config(smtp.port);
    config.worker.host_aware_pools = true;
    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().expect("row is served");
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_that_cannot_be_read_hands_the_row_back_unlocked() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    let smtp = mock_smtp("250 Accepted").await;
    pool_with(&s, &[("127.0.0.1", 1)]).await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    // Make every pool read fail.
    sqlx::query("ALTER TABLE ip_addresses RENAME TO ip_addresses_unavailable")
        .execute(&pool)
        .await
        .unwrap();

    let mut config = worker_config(smtp.port);
    config.worker.host_aware_pools = true;
    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert_eq!(outcome, ProcessOutcome::PoolUnavailable);
    let (locked_by, attempts, wait): (Option<String>, i32, f64) = sqlx::query_as(
        "SELECT locked_by, attempts, extract(epoch FROM retry_after - now())::float8
         FROM queued_messages",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        locked_by.is_none(),
        "not left locked until the stale reclaim"
    );
    assert_eq!(attempts, 0);
    assert!(
        wait > 20.0 && wait <= 30.0,
        "retry in about 30 s, got {wait}"
    );
    assert!(smtp.received.lock().unwrap().is_empty(), "nothing was sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listed_source_addresses_replace_discovery() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    let smtp = mock_smtp("250 Accepted").await;
    pool_with(&s, &[("127.0.0.1", 1)]).await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    // 127.0.0.1 is bindable, but the list says this host sends from another
    // address: an address configured here yet routed elsewhere stays unused.
    let mut config = worker_config(smtp.port);
    config.worker.host_aware_pools = true;
    config.worker.source_addresses = vec!["198.51.100.7".into()];
    let worker = Worker::new(&config, s.store.clone());
    assert!(worker.process_next().await.unwrap().is_none());

    config.worker.source_addresses = vec!["127.0.0.1".into()];
    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enqueue_records_the_pool_and_the_queue_filters_by_it() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    let pool_id = pool_with(&s, &[("192.0.2.1", 1)]).await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let recorded: Option<i64> = sqlx::query_scalar("SELECT source_pool_id FROM queued_messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(recorded, Some(pool_id as i64));

    let queue = PgQueue::new(pool.clone());
    queue.set_source_pools(Some(vec![pool_id as i64 + 1000]));
    assert!(queue.dequeue("elsewhere").await.unwrap().is_none());
    queue.set_source_pools(Some(vec![pool_id as i64]));
    let row = queue.dequeue("here").await.unwrap().expect("own pool");
    assert!(queue.retry(row.id, 0, "here").await.unwrap());
    queue.clear_backoff().await.unwrap();
    queue.set_source_pools(None);
    assert!(queue.dequeue("legacy").await.unwrap().is_some());
}

/// A front for a mock SMTP server that waits `delay` after accepting before
/// it connects through, so the receiver's greeting arrives late (a slow
/// receiver, such as a filtering service that tarpits new connections).
async fn slow_greeting_front(target_port: u16, delay: std::time::Duration) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut inbound, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let Ok(mut upstream) =
                    tokio::net::TcpStream::connect(("127.0.0.1", target_port)).await
                else {
                    return;
                };
                tokio::io::copy_bidirectional(&mut inbound, &mut upstream)
                    .await
                    .ok();
            });
        }
    });
    port
}

/// A local port nothing listens on: a connection to it is refused.
async fn refused_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_aware_worker_still_delivers_past_a_dead_first_address_to_a_slow_receiver() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let slow = slow_greeting_front(smtp.port, std::time::Duration::from_secs(2)).await;
    pool_with(&s, &[("192.0.2.1", 1), ("127.0.0.1", 10)]).await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    // The first address refuses the connection; the worker moves on to the
    // next one, which greets only after two seconds.
    let mut config = worker_config(smtp.port);
    config.camelmailer.smtp_relays = vec![
        format!("smtp://127.0.0.1:{}", refused_port().await),
        format!("smtp://127.0.0.1:{slow}"),
    ];
    config.worker.host_aware_pools = true;
    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    assert!(smtp
        .received
        .lock()
        .unwrap()
        .iter()
        .any(|line| line == "RCPT TO:<user@dest.example>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ehlo_uses_the_pool_addresses_hostname_when_asked_to() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    // pool_with names 127.0.0.1 "host-127.0.0.1.example".
    pool_with(&s, &[("127.0.0.1", 1)]).await;

    for (opt_in, expected) in [
        (false, "EHLO postal.example.com"),
        (true, "EHLO host-127.0.0.1.example"),
    ] {
        let smtp = mock_smtp("250 Accepted").await;
        s.sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();
        let mut config = worker_config(smtp.port);
        config.smtp_client.helo_from_ip_address = opt_in;
        let worker = Worker::new(&config, s.store.clone());
        let outcome = worker.process_next().await.unwrap().unwrap();
        assert!(
            matches!(outcome, ProcessOutcome::Delivered { .. }),
            "{outcome:?}"
        );
        let seen = smtp.received.lock().unwrap().clone();
        assert_eq!(seen.first().map(String::as_str), Some(expected), "{seen:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ehlo_falls_back_without_a_pool_address() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let mut config = worker_config(smtp.port);
    config.smtp_client.helo_from_ip_address = true;
    config.dns.helo_hostname = Some("out.example.net".into());
    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    let seen = smtp.received.lock().unwrap().clone();
    assert_eq!(
        seen.first().map(String::as_str),
        Some("EHLO out.example.net")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_aware_worker_greets_with_the_hostname_of_the_address_it_chose() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    // 192.0.2.1 has the better priority but is not on this host; the
    // host-aware worker binds 127.0.0.1 and must greet with its name, not
    // with the name of the pool's first address.
    pool_with(&s, &[("192.0.2.1", 1), ("127.0.0.1", 10)]).await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    // End to end past a refused first address to a receiver that greets
    // late: the opt-in changes the name only, not how delivery proceeds.
    let slow = slow_greeting_front(smtp.port, std::time::Duration::from_secs(2)).await;
    let mut config = worker_config(smtp.port);
    config.camelmailer.smtp_relays = vec![
        format!("smtp://127.0.0.1:{}", refused_port().await),
        format!("smtp://127.0.0.1:{slow}"),
    ];
    config.worker.host_aware_pools = true;
    config.smtp_client.helo_from_ip_address = true;
    let worker = Worker::new(&config, s.store.clone());
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    let seen = smtp.received.lock().unwrap().clone();
    assert_eq!(
        seen.first().map(String::as_str),
        Some("EHLO host-127.0.0.1.example"),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_pool_hostname_never_reaches_the_wire() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    pool_with(&s, &[("127.0.0.1", 1)]).await;

    // Rows written around the API's check: a CR/LF injection attempt, a bare
    // label, a trailing dot and an IP literal. Each falls back to
    // dns.helo_hostname, and no injected command is seen by the receiver.
    for (host_aware, hostname) in [
        (false, "out1.example.com\r\nRSET"),
        (true, "out1.example.com\r\nRSET"),
        (false, "out1"),
        (false, "out1.example.com."),
        (true, "127.0.0.1"),
    ] {
        sqlx::query("UPDATE ip_addresses SET hostname = $1")
            .bind(hostname)
            .execute(&pool)
            .await
            .unwrap();
        let smtp = mock_smtp("250 Accepted").await;
        s.sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();
        let mut config = worker_config(smtp.port);
        config.worker.host_aware_pools = host_aware;
        config.smtp_client.helo_from_ip_address = true;
        config.dns.helo_hostname = Some("out.example.net".into());
        let worker = Worker::new(&config, s.store.clone());
        let outcome = worker.process_next().await.unwrap().unwrap();
        assert!(
            matches!(outcome, ProcessOutcome::Delivered { .. }),
            "{hostname:?}: {outcome:?}"
        );
        let seen = smtp.received.lock().unwrap().clone();
        assert_eq!(
            seen.first().map(String::as_str),
            Some("EHLO out.example.net"),
            "{hostname:?}: {seen:?}"
        );
        assert!(
            !seen.iter().any(|line| line == "RSET"),
            "{hostname:?}: {seen:?}"
        );
    }
}

/// Issue #81: the worker lost its row while talking to the receiver (its
/// lease ran out and another worker took the row over). It must not record
/// its result over the new owner's: the message, its deliveries and the
/// queue row stay as the new owner left them, for every SMTP result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_for_a_row_another_worker_took_over_is_not_recorded() {
    for final_reply in ["250 Accepted", "451 Try later", "550 No such user"] {
        let base = require_db!();
        let (_db, pool) = test_pool_with_connections(&base, 6).await;
        let s = setup(pool.clone()).await;
        let smtp = paused_mock_smtp(final_reply).await;
        let message_id = s
            .sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();

        let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
        let task = tokio::spawn(async move { worker.process_next().await });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            smtp.final_response_ready.notified(),
        )
        .await
        .expect("the delivery reached the final reply");
        // Another worker takes the row over meanwhile.
        sqlx::query("UPDATE queued_messages SET locked_by = 'new-owner', locked_at = now()")
            .execute(&pool)
            .await
            .unwrap();
        smtp.final_response_release.notify_one();

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(outcome, ProcessOutcome::NotOwner, "{final_reply}");
        let stored = s
            .sink
            .message_by_id(s.server.id, message_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, "Pending", "{final_reply}");
        assert!(s
            .sink
            .deliveries_for_message(s.server.id, message_id)
            .await
            .unwrap()
            .is_empty());
        let (locked_by, attempts): (Option<String>, i32) =
            sqlx::query_as("SELECT locked_by, attempts FROM queued_messages")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(locked_by.as_deref(), Some("new-owner"), "{final_reply}");
        assert_eq!(attempts, 0, "{final_reply}");
        let webhooks: i64 = sqlx::query_scalar("SELECT count(*) FROM webhook_requests")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(webhooks, 0, "{final_reply}");
    }
}

/// Issue #81: a row the worker still holds is recorded exactly as before
/// the owner check, for every SMTP result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_for_a_row_the_worker_still_holds_is_recorded_as_before() {
    for (final_reply, status, queued_after) in [
        ("250 Accepted", "Sent", false),
        ("451 Try later", "SoftFail", true),
        ("550 No such user", "HardFail", false),
    ] {
        let base = require_db!();
        let (_db, pool) = test_pool_with_connections(&base, 6).await;
        let s = setup(pool.clone()).await;
        let smtp = mock_smtp(final_reply).await;
        let message_id = s
            .sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();
        let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
        worker.process_next().await.unwrap().unwrap();
        let stored = s
            .sink
            .message_by_id(s.server.id, message_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, status, "{final_reply}");
        let deliveries = s
            .sink
            .deliveries_for_message(s.server.id, message_id)
            .await
            .unwrap();
        assert_eq!(deliveries.len(), 1, "{final_reply}");
        assert_eq!(deliveries[0].status, status, "{final_reply}");
        let rows: Vec<(Option<String>, i32)> =
            sqlx::query_as("SELECT locked_by, attempts FROM queued_messages")
                .fetch_all(&pool)
                .await
                .unwrap();
        if queued_after {
            assert_eq!(rows, vec![(None, 1)], "{final_reply}");
        } else {
            assert!(rows.is_empty(), "{final_reply}");
        }
    }
}

/// A mock SMTP server that stops answering at one point of the conversation
/// and signals `ready` when it gets there: `"GREETING"` holds the 220 banner,
/// any other value holds the reply to the first command starting with it
/// (`"EHLO"`, `"MAIL"`, `"RCPT"`, `"DATA"`). Every other command is answered
/// as `mock_smtp` does. The lines it received are captured.
async fn stalling_mock_smtp(
    stall_at: &'static str,
) -> (u16, Arc<Mutex<Vec<String>>>, Arc<tokio::sync::Notify>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let captured = received.clone();
    let ready = Arc::new(tokio::sync::Notify::new());
    let signal = ready.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let captured = captured.clone();
            let signal = signal.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                if stall_at == "GREETING" {
                    signal.notify_one();
                    std::future::pending::<()>().await;
                }
                write_half.write_all(b"220 mock ESMTP\r\n").await.ok();
                let mut in_data = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim_end().to_string();
                    captured.lock().unwrap().push(trimmed.clone());
                    if in_data {
                        if trimmed == "." {
                            in_data = false;
                            write_half.write_all(b"250 Accepted\r\n").await.ok();
                        }
                        continue;
                    }
                    let upper = trimmed.to_ascii_uppercase();
                    if upper.starts_with(stall_at) {
                        signal.notify_one();
                        std::future::pending::<()>().await;
                    }
                    let reply: &str = if upper.starts_with("EHLO") {
                        "250-mock\r\n250 OK"
                    } else if upper.starts_with("DATA") {
                        in_data = true;
                        "354 Go ahead"
                    } else if upper.starts_with("QUIT") {
                        write_half.write_all(b"221 Bye\r\n").await.ok();
                        return;
                    } else {
                        "250 OK"
                    };
                    write_half
                        .write_all(format!("{reply}\r\n").as_bytes())
                        .await
                        .ok();
                }
            });
        }
    });
    (port, received, ready)
}

/// Issue #82: a delivery stopped by a shutdown before its client sent `DATA`
/// goes straight back to the queue with no attempt counted, wherever it was
/// stopped (greeting, EHLO, MAIL FROM, RCPT TO); one stopped after `DATA`
/// was sent keeps its lock for the lease. The receiver never sees `DATA` for
/// a released row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_releases_a_delivery_stopped_before_data_and_keeps_one_after() {
    for (stall_at, released) in [
        ("GREETING", true),
        ("EHLO", true),
        ("MAIL", true),
        ("RCPT", true),
        ("DATA", false),
    ] {
        let base = require_db!();
        let (_db, pool) = test_pool_with_connections(&base, 6).await;
        let s = setup(pool.clone()).await;
        let (port, received, ready) = stalling_mock_smtp(stall_at).await;
        s.sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();

        let mut config = worker_config(port);
        config.smtp_client.read_timeout = 60;
        let worker = Worker::new(&config, s.store.clone())
            .with_shutdown_grace(std::time::Duration::from_millis(300));
        let worker_id = worker.worker_id().to_string();
        let (stop, handle) = run_in_background(worker);

        tokio::time::timeout(std::time::Duration::from_secs(10), ready.notified())
            .await
            .unwrap_or_else(|_| panic!("the delivery reached {stall_at}"));
        assert_eq!(
            queue_row_state(&pool).await,
            Some((Some(worker_id.clone()), 0)),
            "{stall_at}: the delivery holds its row"
        );

        stop.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), handle)
            .await
            .expect("the worker stops within its grace period")
            .unwrap()
            .unwrap();

        if released {
            assert_eq!(
                queue_row_state(&pool).await,
                Some((None, 0)),
                "{stall_at}: released without an attempt"
            );
            assert!(
                PgQueue::new(pool.clone())
                    .dequeue("another-worker")
                    .await
                    .unwrap()
                    .is_some(),
                "{stall_at}: another worker takes it at once"
            );
            assert!(
                !received.lock().unwrap().iter().any(|l| l == "DATA"),
                "{stall_at}: no DATA for a released row"
            );
        } else {
            assert_eq!(
                queue_row_state(&pool).await,
                Some((Some(worker_id.clone()), 0)),
                "{stall_at}: kept for the lease"
            );
            assert!(PgQueue::new(pool.clone())
                .dequeue("another-worker")
                .await
                .unwrap()
                .is_none());
        }
    }
}

/// Issue #82: a closed data gate stops the client before `DATA`, and an open
/// one changes nothing: the same conversation, the same outcome.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_data_gate_only_observes_unless_it_is_closed() {
    use camelmailer_worker::smtp_client::{DataGate, OutboundSource};
    let smtp = mock_smtp("250 Accepted").await;
    let sender = camelmailer_worker::SmtpSender::new(&worker_config(smtp.port));
    let raw = b"Subject: x\r\n\r\nHello.\r\n";

    let plain = sender
        .send(
            "dest.example",
            "a@org.example",
            "b@dest.example",
            raw,
            OutboundSource::default(),
        )
        .await;
    let plain_lines = std::mem::take(&mut *smtp.received.lock().unwrap());

    let gate = DataGate::default();
    let gated = sender
        .send_gated(
            "dest.example",
            "a@org.example",
            "b@dest.example",
            raw,
            OutboundSource::default(),
            None,
            gate.clone(),
        )
        .await;
    let gated_lines = std::mem::take(&mut *smtp.received.lock().unwrap());
    assert_eq!(plain, gated);
    // QUIT is written without waiting, so it may land in either capture.
    let without_quit =
        |lines: Vec<String>| -> Vec<String> { lines.into_iter().filter(|l| l != "QUIT").collect() };
    assert_eq!(without_quit(plain_lines), without_quit(gated_lines));
    assert!(gate.data_started());
    assert!(!gate.close(), "a gate past DATA does not close");

    let closed = DataGate::default();
    assert!(closed.close());
    let outcome = sender
        .send_gated(
            "dest.example",
            "a@org.example",
            "b@dest.example",
            raw,
            OutboundSource::default(),
            None,
            closed,
        )
        .await;
    assert!(matches!(
        outcome,
        camelmailer_worker::SendOutcome::SoftFail { .. }
    ));
    let lines = smtp.received.lock().unwrap().clone();
    assert!(lines.iter().any(|l| l.starts_with("RCPT TO")));
    assert!(!lines.iter().any(|l| l == "DATA"));
}

fn fixed_providers() -> camelmailer_worker::provider::ProviderClassifier {
    camelmailer_worker::provider::ProviderClassifier::with_lookup(Arc::new(|domain: String| {
        Box::pin(async move {
            (domain == "dest.example")
                .then(|| "dest-example.mail.protection.outlook.com".to_string())
        })
    }))
}

/// IP metrics: every outbound SMTP result is counted against the pool
/// address it was bound to and the receiving provider; policy refusals are
/// counted apart; an accepted message remembers its source so a later
/// complaint is credited to that address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_results_are_counted_per_address_and_provider() {
    use camelmailer_core::{DeliveryStatsStore, ProviderGroup};
    for (reply, sent, deferred, bounced, blocks) in [
        ("250 Accepted", 1, 0, 0, 0),
        ("451 4.3.0 Try later", 0, 1, 0, 0),
        (
            "421 4.7.0 [TSS04] Messages from 127.0.0.1 temporarily deferred",
            0,
            1,
            0,
            1,
        ),
        (
            "550 5.7.1 Unfortunately, messages weren't sent. (S3150)",
            0,
            0,
            1,
            1,
        ),
        ("550 5.1.1 No such user", 0, 0, 1, 0),
    ] {
        let base = require_db!();
        let (_db, pool) = test_pool(&base).await;
        let s = setup(pool).await;
        let smtp = mock_smtp(reply).await;
        let ip_pool = s.store.create_ip_pool("pool", true).await.unwrap();
        let address = s
            .store
            .create_ip_address(camelmailer_core::NewIpAddress {
                ip_pool_id: ip_pool.id,
                ipv4: "127.0.0.1".into(),
                ipv6: None,
                hostname: "mx.example".into(),
                priority: 10,
            })
            .await
            .unwrap();
        s.store
            .set_server_ip_pool(s.server.id, Some(ip_pool.id))
            .await
            .unwrap();
        let message_id = s
            .sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();

        let worker = Worker::new(&worker_config(smtp.port), s.store.clone())
            .with_provider_classifier(fixed_providers());
        worker.process_next().await.unwrap().unwrap();

        let today = chrono::Utc::now().date_naive();
        let stats = s.store.ip_delivery_stats(today).await.unwrap();
        assert_eq!(stats.len(), 1, "{reply}");
        let stat = &stats[0];
        assert_eq!(stat.source_ip, "127.0.0.1");
        assert_eq!(stat.ip_address_id, Some(address.id));
        assert_eq!(stat.provider, ProviderGroup::microsoft(), "{reply}");
        assert_eq!(
            (stat.sent, stat.deferred, stat.bounced, stat.policy_blocks),
            (sent, deferred, bounced, blocks),
            "{reply}"
        );
        let credited = s
            .store
            .record_ip_complaint(message_id, chrono::Utc::now())
            .await
            .unwrap();
        assert_eq!(credited.is_some(), sent == 1, "{reply}");
    }
}

/// Without an IP pool the result is counted under the `default` source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivery_without_a_pool_counts_under_the_default_source() {
    use camelmailer_core::DeliveryStatsStore;
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@gmail.com"))
        .await
        .unwrap();
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone())
        .with_provider_classifier(fixed_providers());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));
    let stats = s
        .store
        .ip_delivery_stats(chrono::Utc::now().date_naive())
        .await
        .unwrap();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].source_ip, camelmailer_core::DEFAULT_SOURCE);
    assert_eq!(stats[0].provider, camelmailer_core::ProviderGroup::google());
    assert_eq!(stats[0].ip_address_id, None);
}

async fn warmup_pool(s: &Setup) -> camelmailer_core::IpAddress {
    let ip_pool = s.store.create_ip_pool("pool", true).await.unwrap();
    let address = s
        .store
        .create_ip_address(camelmailer_core::NewIpAddress {
            ip_pool_id: ip_pool.id,
            ipv4: "127.0.0.1".into(),
            ipv6: None,
            hostname: "mx.example".into(),
            priority: 10,
        })
        .await
        .unwrap();
    s.store
        .set_server_ip_pool(s.server.id, Some(ip_pool.id))
        .await
        .unwrap();
    address
}

/// Warm-up off (the default): nothing is reserved or limited, and every
/// message goes out from the pool address as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_warmup_off_nothing_is_limited() {
    use camelmailer_core::WarmupStore;
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    warmup_pool(&s).await;
    for _ in 0..5 {
        s.sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();
    }
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone())
        .with_provider_classifier(fixed_providers());
    for _ in 0..5 {
        assert!(matches!(
            worker.process_next().await.unwrap().unwrap(),
            ProcessOutcome::Delivered { .. }
        ));
    }
    let today = chrono::Utc::now().date_naive();
    assert!(s.store.warmup_usage(today).await.unwrap().is_empty());
    assert!(s.store.warmup_states().await.unwrap().is_empty());
}

/// Warm-up on: once the address's allowance for the provider is used up and
/// no other address of the pool has room, the message waits without an
/// attempt and nothing reaches the receiver.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn beyond_the_warmup_allowance_a_message_waits_without_an_attempt() {
    use camelmailer_core::{WarmupMode, WarmupProfile, WarmupStore};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    let smtp = mock_smtp("250 Accepted").await;
    let address = warmup_pool(&s).await;
    s.store
        .set_address_warmup(
            address.id,
            Some(WarmupMode::Custom),
            Some(WarmupProfile::uniform(1, 2.0, 100)),
        )
        .await
        .unwrap();
    for _ in 0..2 {
        s.sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();
    }
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone())
        .with_provider_classifier(fixed_providers());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::WarmupDeferred
    );
    let (locked_by, attempts, waits): (Option<String>, i32, bool) = sqlx::query_as(
        "SELECT locked_by, attempts, retry_after > now() + interval '10 minutes' FROM queued_messages",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((locked_by, attempts, waits), (None, 0, true));
    let received = smtp.received.lock().unwrap().clone();
    assert_eq!(received.iter().filter(|l| l.as_str() == "DATA").count(), 1);
    let today = chrono::Utc::now().date_naive();
    assert_eq!(
        s.store.warmup_usage(today).await.unwrap(),
        vec![(address.id, camelmailer_core::ProviderGroup::microsoft(), 1)]
    );
}

/// Warm-up on: a run of policy refusals brakes the address for that provider
/// at once (paused, allowance stepped back, logged), and the next message to
/// that provider waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn policy_refusals_brake_the_warmup_during_the_day() {
    use camelmailer_core::{WarmupMode, WarmupProfile, WarmupStatus, WarmupStore};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp =
        mock_smtp("550 5.7.1 Unfortunately, messages from [127.0.0.1] weren't sent. (S3150)").await;
    let address = warmup_pool(&s).await;
    s.store
        .set_address_warmup(
            address.id,
            Some(WarmupMode::Custom),
            Some(WarmupProfile::uniform(20, 2.0, 1000)),
        )
        .await
        .unwrap();
    for _ in 0..4 {
        s.sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();
    }
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone())
        .with_provider_classifier(fixed_providers());
    for _ in 0..3 {
        assert!(matches!(
            worker.process_next().await.unwrap().unwrap(),
            ProcessOutcome::Failed { .. }
        ));
    }
    let states = s.store.warmup_states().await.unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].status, WarmupStatus::Paused);
    assert_eq!(states[0].allowance, 20, "never below the start");
    assert!(states[0]
        .last_brake_reason
        .as_deref()
        .unwrap()
        .contains("3 policy refusals"));
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::WarmupDeferred
    );
    let log = s.store.warmup_log(Some(address.id), 10).await.unwrap();
    assert_eq!(log[0].decision, "brake");
}

/// Provider feedback reaches the nightly warm-up decision: a red SNDS
/// reading for the address brakes it for Microsoft and the log says why;
/// Google, without a signal and with a quiet day, only holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_feedback_brakes_the_warmup_for_that_provider() {
    use camelmailer_core::{
        FeedbackStore, NewFeedbackSnapshot, ProviderGroup, Verdict, WarmupMode, WarmupProfile,
        WarmupState, WarmupStatus, WarmupStore,
    };
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let address = warmup_pool(&s).await;
    s.store
        .set_address_warmup(address.id, Some(WarmupMode::Normal), None)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let yesterday = now.date_naive() - chrono::Duration::days(1);
    for provider in [ProviderGroup::microsoft(), ProviderGroup::google()] {
        let ramp = WarmupProfile::normal().ramp(&provider);
        let initial = WarmupState::initial(address.id, provider.clone(), &ramp);
        assert!(s
            .store
            .try_reserve_warmup(address.id, provider.clone(), yesterday, &initial, now)
            .await
            .unwrap());
    }
    s.store
        .upsert_feedback_snapshots(&[NewFeedbackSnapshot {
            source: "snds".into(),
            provider: "microsoft".into(),
            subject_kind: "ip".into(),
            subject: "127.0.0.1".into(),
            data_date: yesterday,
            verdict: Verdict::Bad,
            detail: "filter result RED".into(),
            metrics: serde_json::json!({}),
        }])
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(25), s.store.clone());
    assert_eq!(worker.evaluate_warmup(now).await.unwrap(), 2);
    let states = s.store.warmup_states().await.unwrap();
    let microsoft = states
        .iter()
        .find(|s| s.provider == ProviderGroup::microsoft())
        .unwrap();
    assert_eq!(microsoft.status, WarmupStatus::Paused);
    assert!(microsoft
        .last_reason
        .contains("snds: ip 127.0.0.1: filter result RED"));
    let google = states
        .iter()
        .find(|s| s.provider == ProviderGroup::google())
        .unwrap();
    assert_eq!(google.status, WarmupStatus::Holding);
    let log = s.store.warmup_log(Some(address.id), 10).await.unwrap();
    assert!(log
        .iter()
        .any(|e| e.decision == "brake" && e.reason.contains("snds")));
}

/// Decision 1, end to end: while the warm-up storage cannot be read, a
/// message that would go out from a not-yet-warm address waits without an
/// attempt and nothing reaches the receiver; once it can be read again the
/// message is delivered and the outage is in the address's warm-up log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_warmup_storage_is_unreadable_a_cold_address_does_not_send() {
    use camelmailer_core::{WarmupMode, WarmupProfile, WarmupStore};
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool.clone()).await;
    let smtp = mock_smtp("250 Accepted").await;
    let address = warmup_pool(&s).await;
    s.store
        .set_address_warmup(
            address.id,
            Some(WarmupMode::Custom),
            Some(WarmupProfile::uniform(5, 2.0, 100)),
        )
        .await
        .unwrap();
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone())
        .with_provider_classifier(fixed_providers());
    // Load the settings, then make the reservations fail.
    worker.process_next().await.ok();
    sqlx::query("DELETE FROM deliveries")
        .execute(&pool)
        .await
        .ok();
    sqlx::query("UPDATE queued_messages SET retry_after = NULL, attempts = 0, locked_by = NULL")
        .execute(&pool)
        .await
        .unwrap();
    smtp.received.lock().unwrap().clear();
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM queued_messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    if queued == 0 {
        // The first pass delivered it: queue another one.
        s.sink
            .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
            .await
            .unwrap();
    }
    sqlx::query("ALTER TABLE ip_warmup_usage RENAME TO ip_warmup_usage_away")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::WarmupStorageUnavailable
    );
    let (attempts, waits): (i32, bool) = sqlx::query_as(
        "SELECT attempts, retry_after BETWEEN now() + interval '30 seconds' AND now() + interval '90 seconds' FROM queued_messages",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((attempts, waits), (0, true));
    assert!(!smtp.received.lock().unwrap().iter().any(|l| l == "DATA"));

    sqlx::query("ALTER TABLE ip_warmup_usage_away RENAME TO ip_warmup_usage")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE queued_messages SET retry_after = NULL")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Delivered { .. }
    ));
    let log = s.store.warmup_log(Some(address.id), 10).await.unwrap();
    assert!(log.iter().any(|e| e.decision == "storage"), "{log:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn development_mode_servers_hold_outgoing_mail() {
    use camelmailer_core::ServerStore;

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let hook = mock_http(axum::http::StatusCode::OK).await;
    s.store
        .create_webhook(NewWebhook::all(s.server.id, "hook", &hook.url, false))
        .await
        .unwrap();
    let mut server = s.server.clone();
    server.mode = ServerMode::Development;
    s.store.update_server(server).await.unwrap();

    let id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();

    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Held
    );
    // the queue row is done and nothing went out over SMTP
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    assert!(smtp.received.lock().unwrap().is_empty());

    let record = ServerStore::message(&s.store, s.server.id, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.status, "Held");
    let deliveries = ServerStore::deliveries(&s.store, s.server.id, id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "Held");
    assert_eq!(
        deliveries[0].details.as_deref(),
        Some(camelmailer_worker::DEVELOPMENT_MODE_HOLD_DETAILS)
    );

    worker.drain_webhooks().await.unwrap();
    let hooks = hook.requests.lock().unwrap().clone();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["event"], "MessageHeld");
    assert_eq!(
        hooks[0]["payload"]["details"],
        camelmailer_worker::DEVELOPMENT_MODE_HOLD_DETAILS
    );
    assert_eq!(hooks[0]["payload"]["message"]["id"], id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retrying_on_a_development_mode_server_holds_again() {
    use camelmailer_core::{OutboundRetry, ServerStore};

    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("550 No such user").await;

    // Fails while the server is Live ...
    let id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert!(matches!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Failed { .. }
    ));
    let sent_lines = smtp.received.lock().unwrap().len();
    assert!(sent_lines > 0);

    // ... then the server switches to Development and the message is retried.
    let mut server = s.server.clone();
    server.mode = ServerMode::Development;
    s.store.update_server(server).await.unwrap();
    assert!(matches!(
        ServerStore::retry_outbound_message(&s.store, s.server.id, id)
            .await
            .unwrap(),
        OutboundRetry::Requeued(_)
    ));
    assert_eq!(s.queue.queue_size().await.unwrap(), 1);

    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Held
    );
    assert_eq!(s.queue.queue_size().await.unwrap(), 0);
    // the retry made no new SMTP conversation
    assert_eq!(smtp.received.lock().unwrap().len(), sent_lines);
    let record = ServerStore::message(&s.store, s.server.id, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.status, "Held");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_released_message_is_delivered_on_a_development_mode_server() {
    let base = require_db!();
    let (_db, pool) = test_pool(&base).await;
    let s = setup(pool).await;
    let smtp = mock_smtp("250 Accepted").await;
    let mut server = s.server.clone();
    server.mode = ServerMode::Development;
    s.store.update_server(server).await.unwrap();

    let id = s
        .sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    let worker = Worker::new(&worker_config(smtp.port), s.store.clone());
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Held
    );

    // A person releases it: the Development-mode hold is skipped, as in Postal.
    let released = camelmailer_core::ServerStore::release_held_message(&s.store, s.server.id, id)
        .await
        .unwrap();
    assert!(matches!(
        released,
        camelmailer_core::OutboundRelease::Released(_)
    ));
    let outcome = worker.process_next().await.unwrap().unwrap();
    assert!(
        matches!(outcome, ProcessOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    let seen = smtp.received.lock().unwrap().clone();
    assert!(seen.iter().any(|l| l == "RCPT TO:<user@dest.example>"));

    // The next message of the Development server is held again.
    s.sink
        .insert_message(&outgoing_message(s.server.id, "user@dest.example"))
        .await
        .unwrap();
    assert_eq!(
        worker.process_next().await.unwrap().unwrap(),
        ProcessOutcome::Held
    );
}
