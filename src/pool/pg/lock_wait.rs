//! The write session's `lock_timeout` (loop ruling D7, yaadgaar #729; lifted
//! from memory-db and wiki-db by yaadgaar #1167).
//!
//! PostgreSQL's default `lock_timeout` is 0, which waits forever. A write
//! blocked on a row lock then waits until the caller's deadline drops the
//! request, and ADR-1616's `55P03` arm ([`crate::sqlstate::Contention::LockTimeout`],
//! UNAVAILABLE with no retry) is unreachable. A `-db` therefore runs
//! [`set_local_lock_timeout`] as the FIRST statement after a write
//! transaction's `BEGIN`.
//!
//! **THE BOUND IS THE CALLER'S.** The `-db` passes the wait its deadline
//! allows, min(ceiling, remaining - margin) (`yadgar_dial::Deadline::bound`),
//! with the pool's acquire timeout as the ceiling: the one "longest wait for a
//! resource" the chart already bounds. This crate takes that `Duration` and
//! not the deadline, so it gains no dependency on the dial crate; it adds no
//! compiled-in default and no chart knob.
//!
//! **THE TIMEOUT IS PER LOCK WAIT, NOT PER TRANSACTION.** PostgreSQL applies
//! `lock_timeout` to each wait on its own, so a transaction that waits twice
//! (a claim row, then an entity row) can pass the caller's deadline in total.
//! [`relock`] re-arms it from what is left before each later wait (ADR-1919
//! (3)).

use std::time::Duration;

use sqlx::PgConnection;

/// What `lock_timeout` may never be: zero DISABLES it in PostgreSQL, the
/// opposite of what a spent deadline means.
pub const LOCK_WAIT_FLOOR: Duration = Duration::from_millis(1);

/// PostgreSQL's `lock_timeout` is an int4 of milliseconds; a larger value makes
/// `SET LOCAL` fail.
pub const LOCK_WAIT_LIMIT: Duration = Duration::from_millis(2_147_483_647); // ADR-0569-EXCEPTION(CC): the server's int4 limit, not a tunable.

/// The `lock_timeout` for a write whose caller allows `bound`: never below
/// [`LOCK_WAIT_FLOOR`] and never above [`LOCK_WAIT_LIMIT`].
pub fn lock_wait(bound: Duration) -> Duration {
    bound.clamp(LOCK_WAIT_FLOOR, LOCK_WAIT_LIMIT)
}

/// `SET LOCAL lock_timeout` to [`lock_wait`]`(bound)` on `conn`, which MUST be
/// inside a transaction: `LOCAL` ends with it, so the pooled connection
/// carries nothing to its next user. Outside a transaction PostgreSQL warns
/// and the setting has no effect.
///
/// Returns the wait set. A blocked lock wait then fails with `55P03`, which
/// [`crate::sqlstate::classify`] maps to `Contention::LockTimeout`.
pub async fn set_local_lock_timeout(
    conn: &mut PgConnection,
    bound: Duration,
) -> Result<Duration, sqlx::Error> {
    let wait = lock_wait(bound);
    // `SET` takes no bind parameter; the value is an integer computed here.
    let set = format!("SET LOCAL lock_timeout = '{}ms'", wait.as_millis());
    // AUDIT: the statement carries only an integer this function computed.
    sqlx::raw_sql(sqlx::AssertSqlSafe(set))
        .execute(&mut *conn)
        .await?;
    Ok(wait)
}

/// Why [`relock`] sent nothing, or what the server said.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RelockError {
    /// The caller's deadline leaves no time for another lock wait.
    #[error("the caller's deadline passed before the next lock wait")]
    Spent,
    /// The server refused the `SET LOCAL`.
    #[error("could not re-arm lock_timeout: {0}")]
    Database(#[from] sqlx::Error),
}

/// The `lock_timeout` a re-arm sets for a caller that allows `bound`:
/// [`RelockError::Spent`] when `bound` is zero, else [`lock_wait`]`(bound)`.
///
/// Zero is checked BEFORE [`lock_wait`], which raises it to
/// [`LOCK_WAIT_FLOOR`]: for the first wait of a transaction a 1 ms floor is
/// right (the `-db` refuses a spent deadline before it begins), but before a
/// later wait a zero bound means the caller is already giving up, and the
/// answer is the caller's DEADLINE_EXCEEDED, not a 1 ms wait that answers
/// UNAVAILABLE.
pub fn relock_wait(bound: Duration) -> Result<Duration, RelockError> {
    if bound.is_zero() {
        return Err(RelockError::Spent);
    }
    Ok(lock_wait(bound))
}

/// Re-arm `lock_timeout` before a second or later statement of the same
/// transaction that can wait on a lock (ADR-1919 (3), yaadgaar #1501, #1518).
///
/// [`set_local_lock_timeout`] bounds the FIRST wait. PostgreSQL applies
/// `lock_timeout` to each wait on its own, so a later wait would get the whole
/// first bound again, and the two together could pass the caller's deadline.
/// The caller passes what is left NOW, `Deadline::bound(ceiling)` in a `-db`
/// (the ADR-1021 margin stays in `yadgar-dial`), so the waits together end by
/// the deadline less its margin.
///
/// With nothing left it answers [`RelockError::Spent`] and sends nothing; the
/// `-db` maps that to `DEADLINE_EXCEEDED`, as memory-db's and wiki-db's
/// `Held::relock` do. `conn` MUST be inside the transaction.
pub async fn relock(conn: &mut PgConnection, bound: Duration) -> Result<Duration, RelockError> {
    relock_wait(bound)?;
    Ok(set_local_lock_timeout(conn, bound).await?)
}
