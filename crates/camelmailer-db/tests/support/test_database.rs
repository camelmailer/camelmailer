//! Throwaway PostgreSQL databases for integration tests.
//!
//! Every test that needs PostgreSQL gets its own database, created from
//! `CAMELMAILER_TEST_DATABASE_URL` and migrated, so tests run in parallel
//! without sharing state. The [`TestDatabase`] guard drops that database
//! when it goes out of scope, which includes a test that panics. Keep the
//! guard alive for the whole test (`let (_db, pool) = ...`; a bare `_`
//! would drop it at once).
//!
//! Used by `camelmailer-db/tests/pg_tests.rs` and, through `#[path]`, by the
//! `camelmailer-worker` integration tests.

use rand::RngExt;
use sqlx::{PgPool, Row};
use std::time::Duration;

/// Prefix of every throwaway database. The sweep only ever touches names
/// with this prefix.
const PREFIX: &str = "cm_test_";

/// How old a `cm_test_*` database must be before the sweep drops it. Long
/// enough that a suite running concurrently is never touched.
const STALE_TEST_DATABASE_SECS: u64 = 3600;

/// Upper bound for dropping one database in [`TestDatabase::drop`], so a
/// stuck server cannot hang the test binary.
const DROP_TIMEOUT: Duration = Duration::from_secs(30);

/// A throwaway database that is dropped together with this guard.
pub struct TestDatabase {
    base_url: String,
    name: String,
}

impl TestDatabase {
    /// Create a unique database, run the migrations and return the guard
    /// plus a pool of `max_connections` connections to it.
    pub async fn create(base: &str, max_connections: u32) -> (TestDatabase, PgPool) {
        let (guard, pool) = Self::create_empty(base, max_connections).await;
        camelmailer_db::migrate(&pool).await.unwrap();
        (guard, pool)
    }

    /// Like [`TestDatabase::create`], without running any migration: for
    /// tests that migrate step by step themselves.
    #[allow(dead_code)] // shared with suites that only need `create`
    pub async fn create_empty(base: &str, max_connections: u32) -> (TestDatabase, PgPool) {
        sweep_stale_test_databases(base).await;
        let suffix: String = {
            let mut rng = rand::rng();
            (0..12)
                .map(|_| char::from(b'a' + rng.random_range(0..26)))
                .collect()
        };
        // The creation time is part of the name so the sweep can judge age
        // without catalog privileges.
        let name = format!("{PREFIX}{}_{suffix}", now_secs());

        let admin_pool = camelmailer_db::connect(base, 1).await.unwrap();
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&admin_pool)
            .await
            .unwrap();
        admin_pool.close().await;
        // From here on the guard owns the database, so a failing migration
        // or test still cleans up.
        let guard = TestDatabase {
            base_url: base.to_owned(),
            name,
        };

        let position = base.rfind('/').unwrap();
        let url = format!("{}/{}", &base[..position], guard.name);
        let pool = camelmailer_db::connect(&url, max_connections)
            .await
            .unwrap();
        (guard, pool)
    }
}

impl Drop for TestDatabase {
    /// `Drop` cannot await, and the test's own runtime may be the thread we
    /// are on. A short-lived thread with its own runtime opens a separate
    /// admin connection and drops the database. `WITH (FORCE)` ends the
    /// connections the test's pool still holds; they all belong to this
    /// test, because nobody else knows the random name. Errors are only
    /// reported: panicking in `Drop` while a failed test unwinds would
    /// abort the whole binary, and the sweep catches anything left over.
    fn drop(&mut self) {
        let base = self.base_url.clone();
        let name = self.name.clone();
        let outcome = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime.block_on(async {
                tokio::time::timeout(DROP_TIMEOUT, async {
                    let admin_pool = camelmailer_db::connect(&base, 1)
                        .await
                        .map_err(|error| error.to_string())?;
                    let result =
                        sqlx::query(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
                            .execute(&admin_pool)
                            .await
                            .map(|_| ())
                            .map_err(|error| error.to_string());
                    admin_pool.close().await;
                    result
                })
                .await
                .map_err(|_| "timed out".to_owned())?
            })
        })
        .join();
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("could not drop test database {}: {error}", self.name),
            Err(_) => eprintln!(
                "could not drop test database {}: cleanup panicked",
                self.name
            ),
        }
    }
}

/// Seconds since the epoch, used to stamp throwaway database names.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Drop `cm_test_*` databases that earlier runs left behind, once per
/// process.
///
/// The guard covers every test that finishes or panics. This sweep covers
/// the rest: a run killed with Ctrl-C or SIGKILL, or a guard whose drop
/// failed. It only touches databases older than an hour, so a suite running
/// concurrently (another checkout, another crate's tests) keeps its
/// databases. It uses a plain `DROP DATABASE`, which PostgreSQL refuses
/// while anybody is connected.
///
/// The age comes from the name rather than the catalog, because
/// `pg_database` has no creation timestamp and `pg_stat_file` needs
/// privileges the test role deliberately lacks (it is NOSUPERUSER so the
/// row-level-security tests are meaningful). A name without a parseable
/// stamp comes from test code that predates the stamp and counts as stale.
/// Failures are ignored.
async fn sweep_stale_test_databases(base: &str) {
    static SWEPT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if SWEPT.set(()).is_err() {
        return;
    }
    let Ok(admin_pool) = camelmailer_db::connect(base, 1).await else {
        return;
    };
    let cutoff = now_secs().saturating_sub(STALE_TEST_DATABASE_SECS);
    let names: Vec<String> = sqlx::query(
        "SELECT datname FROM pg_database
         WHERE datname LIKE 'cm\\_test\\_%' AND NOT datistemplate",
    )
    .fetch_all(&admin_pool)
    .await
    .map(|rows| rows.iter().map(|row| row.get("datname")).collect())
    .unwrap_or_default();

    let mut dropped = 0;
    for name in names {
        let stamp = name
            .strip_prefix(PREFIX)
            .and_then(|rest| rest.split('_').next())
            .and_then(|stamp| stamp.parse::<u64>().ok());
        // None = predates the stamped naming, so definitionally old.
        if stamp.is_some_and(|created| created > cutoff) {
            continue;
        }
        if sqlx::query(&format!("DROP DATABASE IF EXISTS \"{name}\""))
            .execute(&admin_pool)
            .await
            .is_ok()
        {
            dropped += 1;
        }
    }
    if dropped > 0 {
        eprintln!("swept {dropped} stale cm_test_* database(s)");
    }
    admin_pool.close().await;
}
