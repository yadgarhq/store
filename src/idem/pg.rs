//! The ADR-1620 claim unit on PostgreSQL (ADR-1638, memory M16).
//!
//! The same unit, not a second one: [`Claim`], [`ClaimTable`], [`Claimed`],
//! [`IdemError`], the fingerprint, the refusal texts and the decision between
//! replay and refusal are [`crate::idem`]'s. Only the SQL is PostgreSQL's.
//!
//! # The column contract
//!
//! As on MariaDB, with PostgreSQL types and primary key
//! `(project_id, user_id, idem_key)`:
//!
//! - `project_id`, `user_id`, `idem_key`: `TEXT` or `VARCHAR`, under a
//!   DETERMINISTIC collation (the default). A deterministic collation compares
//!   equal only byte-equal strings, so `k` and `k ` are two claims and case is
//!   not folded — what ADR-1808 needs `utf8mb4_nopad_bin` for on MariaDB. A
//!   nondeterministic ICU collation would fold them and MUST NOT be used.
//! - `rpc`: `TEXT`.
//! - `response`: `BYTEA NOT NULL`, empty until [`record`] runs.
//! - `request_fingerprint`, `caller_fingerprint`: `BYTEA`, nullable.
//!
//! A key, project or user id containing a NUL byte (U+0000) fails on
//! PostgreSQL: `TEXT` cannot hold one, and the server refuses the bound value
//! (SQLSTATE 22021) as [`IdemError::Database`]. A caller
//! that admits NUL in a key must refuse it before the claim.
//!
//! [`ClaimTable`] admits 64-character names; PostgreSQL truncates identifiers
//! to 63 bytes, in the DDL and in every query alike, so a 64-character name
//! still addresses one table.
//!
//! # Why the INSERT is `ON CONFLICT DO NOTHING`
//!
//! The MariaDB unit inserts, catches the duplicate-key error, and reads the
//! stored row. That does not port: a failed statement aborts a PostgreSQL
//! transaction, and every later statement in it — the read included — fails
//! with `25P02`. `ON CONFLICT (project_id, user_id, idem_key) DO NOTHING`
//! inserts nothing on a conflict and leaves the transaction usable; one
//! affected row means the claim is fresh.
//!
//! # The transaction contract
//!
//! `tx` MUST run at READ COMMITTED, PostgreSQL's default. There, a claim that
//! meets a concurrent first call's uncommitted row waits for it; after that
//! commit the INSERT does nothing and the locking read (`FOR UPDATE`), which
//! takes a fresh snapshot per statement, returns the stored answer. At
//! REPEATABLE READ or SERIALIZABLE the INSERT fails with `40001` when a
//! conflicting claim committed after `tx`'s snapshot, and the caller gets
//! [`IdemError::Database`], not [`Claimed::Replay`]. Measured on PostgreSQL 17.
//!
//! # Two lock waits, one deadline
//!
//! A replay can wait twice: the INSERT on a concurrent first call's
//! uncommitted row, then the `FOR UPDATE` on the stored row. PostgreSQL
//! applies `lock_timeout` to each wait separately, so [`claim`] can pass the
//! caller's deadline by up to the whole bound again. [`claim_within`] takes
//! the caller's remaining bound and re-arms the timeout between the two
//! statements (ADR-1919 (3)); a caller with a deadline uses it.

use std::time::Duration;

use sqlx::{AssertSqlSafe, Postgres, Row, Transaction};

use super::{decide, fingerprint, Claim, ClaimTable, Claimed, IdemError};
use crate::pool::pg::{relock, RelockError};

/// Take the claim on `claim.key` inside `tx`. `tx` runs at READ COMMITTED;
/// see the module's transaction contract.
pub async fn claim(
    tx: &mut Transaction<'_, Postgres>,
    table: &ClaimTable,
    claim: &Claim<'_>,
    payload: &[u8],
) -> Result<Claimed, IdemError> {
    if claim.key.is_empty() {
        return Ok(Claimed::Fresh);
    }
    let digest = fingerprint(payload);
    if insert(tx, table, claim, &digest).await? {
        return Ok(Claimed::Fresh);
    }
    replay(tx, table, claim, &digest).await
}

/// The claim's INSERT: true when it inserted the row, so the claim is fresh.
async fn insert(
    tx: &mut Transaction<'_, Postgres>,
    table: &ClaimTable,
    claim: &Claim<'_>,
    digest: &[u8; 32],
) -> Result<bool, IdemError> {
    // AUDIT: the table name is validated by `ClaimTable::new` (lowercase,
    // digits and underscore only, so no quote); every value is bound.
    let inserted = sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO \"{}\" (project_id, user_id, idem_key, rpc, response, \
         request_fingerprint, caller_fingerprint) VALUES ($1, $2, $3, $4, ''::bytea, $5, $6) \
         ON CONFLICT (project_id, user_id, idem_key) DO NOTHING",
        table.name()
    )))
    .bind(claim.project_id)
    .bind(claim.user_id)
    .bind(claim.key)
    .bind(claim.rpc)
    .bind(&digest[..])
    .bind(claim.caller.map(|c| &c[..]))
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// Why [`claim_within`] failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClaimWithinError {
    /// What [`claim`] can answer.
    #[error(transparent)]
    Idem(#[from] IdemError),
    /// The caller's deadline left no time to wait on the stored claim row.
    #[error("the caller's deadline passed before the wait on the stored claim row")]
    DeadlineSpent,
}

/// [`claim`], with `lock_timeout` re-armed before the replay's second lock
/// wait (ADR-1919 (3), yaadgaar #1518).
///
/// **THE TWO WAITS.** The INSERT waits on another session's uncommitted insert
/// of the same key; when that session commits, the replay's `SELECT ... FOR
/// UPDATE` can wait again, on whoever holds the stored row. `claim` runs both
/// under the one `lock_timeout` the caller set at `BEGIN`, so together they can
/// pass the caller's deadline. Here, between the two statements, `bound` is
/// called for what the caller's deadline allows NOW (`Deadline::bound(ceiling)`
/// in a `-db`) and [`relock`] re-arms the timeout with it. With nothing left
/// the answer is [`ClaimWithinError::DeadlineSpent`] and the replay is not
/// sent.
///
/// `bound` is called only when the INSERT met a stored claim: a fresh claim
/// makes one wait at most, the one the caller already bounded. The caller sets
/// the first bound itself, with
/// [`set_local_lock_timeout`](crate::pool::pg::set_local_lock_timeout), as the
/// first statement after `BEGIN`. `tx` runs at READ COMMITTED, as for
/// [`claim`].
pub async fn claim_within(
    tx: &mut Transaction<'_, Postgres>,
    table: &ClaimTable,
    claim: &Claim<'_>,
    payload: &[u8],
    bound: impl FnOnce() -> Duration,
) -> Result<Claimed, ClaimWithinError> {
    if claim.key.is_empty() {
        return Ok(Claimed::Fresh);
    }
    let digest = fingerprint(payload);
    if insert(tx, table, claim, &digest).await? {
        return Ok(Claimed::Fresh);
    }
    match relock(tx, bound()).await {
        Ok(_) => {}
        Err(RelockError::Spent) => return Err(ClaimWithinError::DeadlineSpent),
        Err(RelockError::Database(e)) => return Err(IdemError::Database(e).into()),
    }
    Ok(replay(tx, table, claim, &digest).await?)
}

/// Store `response` under the key. An empty key is a no-op.
pub async fn record(
    tx: &mut Transaction<'_, Postgres>,
    table: &ClaimTable,
    claim: &Claim<'_>,
    response: &[u8],
) -> Result<(), IdemError> {
    if claim.key.is_empty() {
        return Ok(());
    }
    // AUDIT: the table name is validated by `ClaimTable::new`; every value is bound.
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE \"{}\" SET response = $1 WHERE project_id = $2 AND user_id = $3 AND idem_key = $4",
        table.name()
    )))
    .bind(response)
    .bind(claim.project_id)
    .bind(claim.user_id)
    .bind(claim.key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Read the stored row with a locking read and decide, with the MariaDB
/// unit's own [`decide`].
async fn replay(
    tx: &mut Transaction<'_, Postgres>,
    table: &ClaimTable,
    claim: &Claim<'_>,
    digest: &[u8; 32],
) -> Result<Claimed, IdemError> {
    // AUDIT: the table name is validated by `ClaimTable::new`; every value is bound.
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT rpc, response, request_fingerprint, caller_fingerprint FROM \"{}\" \
         WHERE project_id = $1 AND user_id = $2 AND idem_key = $3 FOR UPDATE",
        table.name()
    )))
    .bind(claim.project_id)
    .bind(claim.user_id)
    .bind(claim.key)
    .fetch_one(&mut **tx)
    .await?;
    let rpc: String = row.try_get("rpc")?;
    let response: Vec<u8> = row.try_get("response")?;
    let stored_request: Option<Vec<u8>> = row.try_get("request_fingerprint")?;
    let stored_caller: Option<Vec<u8>> = row.try_get("caller_fingerprint")?;
    Ok(decide(
        &rpc,
        response,
        stored_request.as_deref(),
        stored_caller.as_deref(),
        claim,
        digest,
    ))
}
