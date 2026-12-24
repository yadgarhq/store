//! Migrations on PostgreSQL (ADR-1638, memory M16).
//!
//! The same five guarantees as the MariaDB path, from the same
//! [`MigrationSet`] checks — in order, exactly once, never onto a database
//! ahead of this binary, never onto a ledger with a hole, never onto edited
//! SQL — over a PostgreSQL ledger and lock. Two things differ, both because
//! the engine differs:
//!
//! - **One migration and its ledger row are one transaction.** PostgreSQL DDL
//!   is transactional, so a migration that fails part-way leaves neither its
//!   earlier statements nor a ledger row; on MariaDB DDL commits implicitly
//!   and a failure leaves what ran. The cost: a statement PostgreSQL refuses
//!   inside a transaction block (`CREATE INDEX CONCURRENTLY`, `VACUUM`) cannot
//!   be a migration here.
//! - **The lock is a session-level advisory lock**, keyed by
//!   `advisory_key` of [`LockOptions::per_database_name`], and bounded by
//!   `lock_timeout` on the lock's own session. PostgreSQL's default
//!   `lock_timeout` is 0, which waits forever; the configured wait replaces it.
//!   Like MariaDB's `GET_LOCK`, the lock belongs to the session, so a killed
//!   replica cannot strand it, and the lock connection is closed on drop so an
//!   in-process cancellation cannot either.
//!
//! The ledger is created with `checksum` NOT NULL: there is no PostgreSQL
//! ledger from before checksums, so the MariaDB path's trust-on-first-use
//! backfill has nothing to do here.

use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use super::{LockOptions, MigrationError, MigrationSet, LEDGER};

/// PostgreSQL `lock_not_available`, which a `lock_timeout` raises.
const LOCK_NOT_AVAILABLE: &str = "55P03";

/// The advisory-lock key for a per-database lock name: the first eight bytes
/// of SHA-256 of the name, big-endian.
///
/// **AN ADDRESS, NOT A KNOB**, as the lock name is: every replica of one
/// database must compute the same key or they do not serialise.
/// `tests/postgres_migrate.rs` pins the derivation.
pub fn advisory_key(name: &str) -> i64 {
    let digest = Sha256::digest(name.as_bytes());
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(first)
}

/// Apply everything pending, in order, and return the version now applied.
///
/// `lock` carries the wait the caller read from its own configuration
/// (ADR-0569), exactly as [`super::apply`] takes it.
pub async fn apply(
    pool: &PgPool,
    set: &MigrationSet,
    lock: &LockOptions,
) -> Result<u64, MigrationError> {
    // See `super::apply` for why the lock session is closed on drop.
    let mut lock_conn = pool.acquire().await.map_err(MigrationError::engine)?;
    lock_conn.close_on_drop();

    // The session's own database names the lock, as on MariaDB.
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(&mut *lock_conn)
        .await
        .map_err(MigrationError::engine)?;
    let name = lock.per_database_name(&database);
    let key = advisory_key(&name);

    take_lock(&mut lock_conn, &name, key, lock.timeout_secs()).await?;

    let outcome = apply_locked(pool, set).await;

    // Released explicitly so the next replica proceeds at once; the close on
    // drop releases it too if this fails.
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .execute(&mut *lock_conn)
        .await;

    outcome
}

async fn take_lock(
    conn: &mut PgConnection,
    name: &str,
    key: i64,
    timeout_secs: i32,
) -> Result<(), MigrationError> {
    // AUDIT: timeout_secs is an i32 that LockOptions::new bounded to >= 1; no
    // text reaches the statement. SET takes no bind parameters.
    sqlx::raw_sql(AssertSqlSafe(format!(
        "SET lock_timeout = '{timeout_secs}s'"
    )))
    .execute(&mut *conn)
    .await
    .map_err(MigrationError::engine)?;

    match sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut *conn)
        .await
    {
        Ok(_) => Ok(()),
        Err(e)
            if e.as_database_error()
                .and_then(|d| d.code())
                .is_some_and(|c| c == LOCK_NOT_AVAILABLE) =>
        {
            Err(MigrationError::LockUnavailable {
                name: name.to_string(),
                seconds: timeout_secs,
            })
        }
        Err(e) => Err(MigrationError::engine(e)),
    }
}

/// A ledger version as this crate's `u64`. PostgreSQL has no unsigned type;
/// the `CHECK (version > 0)` on the ledger keeps every stored value positive.
fn version(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

async fn apply_locked(pool: &PgPool, set: &MigrationSet) -> Result<u64, MigrationError> {
    // AUDIT: the only interpolation is LEDGER, a private const.
    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE TABLE IF NOT EXISTS {LEDGER} (
             version    BIGINT       NOT NULL PRIMARY KEY CHECK (version > 0),
             name       VARCHAR(255) NOT NULL,
             applied_at TIMESTAMPTZ  NOT NULL DEFAULT now(),
             checksum   CHAR(64)     NOT NULL
         )"
    )))
    .execute(pool)
    .await
    .map_err(MigrationError::engine)?;

    // AUDIT: LEDGER const only.
    let rows: Vec<(i64, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT version, checksum::text FROM {LEDGER} ORDER BY version"
    )))
    .fetch_all(pool)
    .await
    .map_err(MigrationError::engine)?;
    let recorded: Vec<u64> = rows.iter().map(|(v, _)| version(*v)).collect();
    let applied = recorded.iter().copied().max().unwrap_or(0);

    // Before applying anything, the three refusals the MariaDB path makes, in
    // its order: a newer database, a hole in the ledger, edited SQL.
    set.check_not_ahead(applied)?;
    set.check_ledger(&recorded)?;
    for (v, checksum) in &rows {
        let Some(m) = set.pending_after(0).find(|m| m.version == version(*v)) else {
            continue;
        };
        let embedded = m.checksum();
        if *checksum != embedded {
            return Err(MigrationError::ChecksumMismatch {
                version: m.version,
                name: m.name.clone(),
                recorded: checksum.clone(),
                embedded,
            });
        }
    }

    let mut current = applied;
    for m in set.pending_after(applied) {
        let failed = |e| MigrationError::Failed {
            version: m.version,
            name: m.name.clone(),
            source: e,
        };
        let mut tx = pool.begin().await.map_err(MigrationError::engine)?;
        // AUDIT: the module's own migration; see `super::apply_locked`.
        sqlx::raw_sql(AssertSqlSafe(m.sql.clone()))
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        // AUDIT: LEDGER const; every value is bound.
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {LEDGER} (version, name, checksum) VALUES ($1, $2, $3)"
        )))
        .bind(
            i64::try_from(m.version).map_err(|_| MigrationError::Failed {
                version: m.version,
                name: m.name.clone(),
                source: sqlx::Error::Protocol("migration version exceeds BIGINT".into()),
            })?,
        )
        .bind(&m.name)
        .bind(m.checksum())
        .execute(&mut *tx)
        .await
        .map_err(MigrationError::engine)?;
        tx.commit().await.map_err(MigrationError::engine)?;
        current = m.version;
    }

    Ok(current)
}
