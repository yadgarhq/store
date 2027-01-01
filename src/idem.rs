//! The idempotency claim as one shared unit (ADR-1620).
//!
//! A write RPC that carries an idempotency key takes a claim on it inside its
//! own transaction: [`claim`] inserts a row, or reads the row a first call left
//! and decides between a replay and a refusal. [`record`] stores the response
//! under the key in the same transaction, so the claim and the write commit or
//! roll back together.
//!
//! # The column contract
//!
//! The consumer's migration creates the table [`ClaimTable`] names. This unit
//! reads and writes these columns, with primary key
//! `(project_id, user_id, idem_key)`:
//!
//! - `project_id`, `user_id`, `idem_key`: the scope and the key. These three
//!   MUST use `COLLATE utf8mb4_nopad_bin` (ADR-1808), so they compare
//!   byte-exact. The default `utf8mb4_uca1400_ai_ci` folds case and accents.
//!   `utf8mb4_bin` is NOT enough: on MariaDB 11.8 it is a PAD SPACE
//!   collation, so `'k ' = 'k'` is true (measured on 11.8.9). Under either,
//!   two distinct keys, users or projects can match one row and replay its
//!   response. `tests/idem_collation.rs` holds `k` and `k ` as two claims.
//! - `rpc`: the operation the key was first used for.
//! - `response`: the stored answer, empty until [`record`] runs.
//! - `request_fingerprint`: `BINARY(32)`, nullable, the SHA-256 of the payload.
//! - `caller_fingerprint`: `BINARY(32)`, nullable, bound as NULL when absent.
//!
//! Widths are the consumer's choice. The crate ships no DDL: a migration is
//! checksummed, so its SQL is a literal in the consumer.
//!
//! # The transaction contract
//!
//! [`claim`] MUST be the first read in `tx`, or `tx` MUST run at READ
//! COMMITTED. A transaction at REPEATABLE READ that read anything before the
//! claim holds a read view older than a concurrent first call's commit. With
//! `innodb_snapshot_isolation=ON` (the MariaDB default from 11.6), the
//! claim's INSERT then fails with error 1020 (`ER_CHECKREAD`, "Record has
//! changed since last read"). The caller gets [`IdemError::Database`], not
//! [`Claimed::Replay`]. Measured on MariaDB 11.8.9.
//!
//! The replay read is a locking read (`FOR UPDATE`). It reads the latest
//! committed row and holds its lock to the end of `tx`. It changes the
//! outcome only when the read view is older than the commit and
//! `innodb_snapshot_isolation=OFF`: a plain read would then miss the row.

use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, MySql, Row, Transaction};

/// The same unit on PostgreSQL (ADR-1638, memory M16).
#[cfg(feature = "postgres")]
pub mod pg;

/// Refusal text for a key already used under another rpc.
pub const DIFFERENT_OPERATION: &str =
    "this idempotency key was already used for a different operation";

/// Refusal text for a key already used with another request.
pub const DIFFERENT_REQUEST: &str = "this idempotency key was already used for a different request \u{2014} a replay would discard what this one asked for";

/// Why a claim call failed.
#[derive(Debug, thiserror::Error)]
pub enum IdemError {
    /// The table name is not a plain identifier.
    #[error("invalid claim table name: {0:?}")]
    InvalidTable(String),
    /// The database refused a statement.
    #[error("idempotency claim database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// A validated claim table name: the only text interpolated into SQL.
#[derive(Debug, Clone)]
pub struct ClaimTable {
    name: String,
}

impl ClaimTable {
    /// Accepts 1 to 64 characters: first `a-z` or `_`, the rest `a-z`, `0-9`
    /// or `_`.
    pub fn new(name: &str) -> Result<ClaimTable, IdemError> {
        let mut chars = name.chars();
        let ok = name.len() <= 64
            && chars
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if ok {
            Ok(ClaimTable { name: name.into() })
        } else {
            Err(IdemError::InvalidTable(name.into()))
        }
    }

    /// The table name.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// The per-call values of one claim.
#[derive(Debug, Clone, Copy)]
pub struct Claim<'a> {
    pub project_id: &'a str,
    pub user_id: &'a str,
    /// Empty means the call carries no key and does not participate.
    pub key: &'a str,
    pub rpc: &'a str,
    pub caller: Option<&'a [u8; 32]>,
}

/// The outcome of [`claim`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claimed {
    /// First use of the key: run the write.
    Fresh,
    /// Same request seen before: answer with the stored response.
    Replay(Vec<u8>),
    /// Same key, different request: refuse with [`DIFFERENT_REQUEST`].
    Differs,
    /// Same key, different rpc: refuse with [`DIFFERENT_OPERATION`].
    DifferentOperation,
}

/// SHA-256 of the payload bytes.
pub fn fingerprint(payload: &[u8]) -> [u8; 32] {
    Sha256::digest(payload).into()
}

/// Take the claim on `claim.key` inside `tx`.
///
/// Call it as the first read in `tx`, or run `tx` at READ COMMITTED. A
/// REPEATABLE READ transaction that read first can get
/// [`IdemError::Database`] with error 1020 when a concurrent claim of the
/// same key committed after that read; see the module's transaction contract.
pub async fn claim(
    tx: &mut Transaction<'_, MySql>,
    table: &ClaimTable,
    claim: &Claim<'_>,
    payload: &[u8],
) -> Result<Claimed, IdemError> {
    if claim.key.is_empty() {
        return Ok(Claimed::Fresh);
    }
    let digest = fingerprint(payload);
    // AUDIT: the table name is validated by `ClaimTable::new` (no backtick); every value is bound.
    let insert = sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO `{}` (project_id, user_id, idem_key, rpc, response, \
         request_fingerprint, caller_fingerprint) VALUES (?, ?, ?, ?, '', ?, ?)",
        table.name
    )))
    .bind(claim.project_id)
    .bind(claim.user_id)
    .bind(claim.key)
    .bind(claim.rpc)
    .bind(&digest[..])
    .bind(claim.caller.map(|c| &c[..]))
    .execute(&mut **tx)
    .await;
    match insert {
        Ok(_) => Ok(Claimed::Fresh),
        Err(e) if is_duplicate(&e) => replay(tx, table, claim, &digest).await,
        Err(e) => Err(IdemError::Database(e)),
    }
}

/// Store `response` under the key. An empty key is a no-op.
pub async fn record(
    tx: &mut Transaction<'_, MySql>,
    table: &ClaimTable,
    claim: &Claim<'_>,
    response: &[u8],
) -> Result<(), IdemError> {
    if claim.key.is_empty() {
        return Ok(());
    }
    // AUDIT: the table name is validated by `ClaimTable::new` (no backtick); every value is bound.
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE `{}` SET response = ? WHERE project_id = ? AND user_id = ? AND idem_key = ?",
        table.name
    )))
    .bind(response)
    .bind(claim.project_id)
    .bind(claim.user_id)
    .bind(claim.key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn is_duplicate(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.is_unique_violation())
}

/// Read the stored row with a locking read and decide. The read sees the
/// latest committed row only when the INSERT got past the read-view check:
/// see the module's transaction contract.
async fn replay(
    tx: &mut Transaction<'_, MySql>,
    table: &ClaimTable,
    claim: &Claim<'_>,
    digest: &[u8; 32],
) -> Result<Claimed, IdemError> {
    // AUDIT: the table name is validated by `ClaimTable::new` (no backtick); every value is bound.
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT rpc, response, request_fingerprint, caller_fingerprint FROM `{}` \
         WHERE project_id = ? AND user_id = ? AND idem_key = ? FOR UPDATE",
        table.name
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

/// Decide a stored claim against a lookup (ADR-1051 `LookupWrite`): a read of
/// the claim by key that carries an rpc and a caller fingerprint but no
/// request digest.
///
/// The same rule as [`claim`]'s decision: the rpc first, then the caller
/// fingerprints when the stored claim carries one. A stored claim with no
/// caller fingerprint replays, because the lookup has no request digest to
/// compare instead. Never answers [`Claimed::Fresh`]: a miss is the caller's
/// to report before it calls this.
pub fn decide_lookup(
    stored_rpc: &str,
    response: Vec<u8>,
    stored_caller: Option<&[u8]>,
    rpc: &str,
    caller: &[u8; 32],
) -> Claimed {
    if stored_rpc != rpc {
        return Claimed::DifferentOperation;
    }
    match stored_caller {
        Some(stored) if stored != &caller[..] => Claimed::Differs,
        _ => Claimed::Replay(response),
    }
}

/// The rpc first, then one fingerprint comparison: the caller's when both
/// sides carry one, the request's otherwise. A stored NULL is no difference.
fn decide(
    stored_rpc: &str,
    response: Vec<u8>,
    stored_request: Option<&[u8]>,
    stored_caller: Option<&[u8]>,
    claim: &Claim<'_>,
    digest: &[u8; 32],
) -> Claimed {
    if stored_rpc != claim.rpc {
        return Claimed::DifferentOperation;
    }
    let same = match (stored_caller, claim.caller) {
        (Some(stored), Some(presented)) => stored == &presented[..],
        _ => stored_request.is_none_or(|stored| stored == &digest[..]),
    };
    if same {
        Claimed::Replay(response)
    } else {
        Claimed::Differs
    }
}
