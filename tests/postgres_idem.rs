//! The ADR-1620 claim unit's contract on PostgreSQL (ADR-1638, memory M16).
//!
//! The MariaDB contract tests (`tests/idem*.rs`) are unchanged and still run on
//! MariaDB. This file states the same contract on PostgreSQL, with the
//! PostgreSQL claim table the module documentation gives, plus the two cases
//! the engine changes: trailing-space keys (ADR-1808) and the transaction
//! contract (READ COMMITTED, PostgreSQL's default).
//!
//! No engine, no run. See `tests/common/pg.rs`.

mod common;

use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use yadgar_store::idem::pg::{claim, record};
use yadgar_store::idem::{Claim, ClaimTable, Claimed, IdemError};

const DDL: &str = "CREATE TABLE claim_write (
  project_id          TEXT        NOT NULL,
  user_id             TEXT        NOT NULL,
  idem_key            TEXT        NOT NULL,
  rpc                 TEXT        NOT NULL,
  response            BYTEA       NOT NULL,
  request_fingerprint BYTEA       NULL,
  caller_fingerprint  BYTEA       NULL,
  created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (project_id, user_id, idem_key)
)";

async fn pool_with_table(db: &str) -> PgPool {
    let pool = common::pg::scratch_pool(db).await;
    // AUDIT: DDL is a literal constant of this test, not input.
    sqlx::raw_sql(sqlx::AssertSqlSafe(DDL.to_string()))
        .execute(&pool)
        .await
        .expect("create claim_write");
    pool
}

fn table() -> ClaimTable {
    ClaimTable::new("claim_write").expect("table")
}

fn c<'a>(key: &'a str, rpc: &'a str, caller: Option<&'a [u8; 32]>) -> Claim<'a> {
    Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc,
        caller,
    }
}

/// Claim, record `response` when fresh, commit; return the outcome.
async fn call(pool: &PgPool, claim_: &Claim<'_>, payload: &[u8], response: &[u8]) -> Claimed {
    let mut tx = pool.begin().await.expect("begin");
    let out = claim(&mut tx, &table(), claim_, payload)
        .await
        .expect("claim");
    if out == Claimed::Fresh {
        record(&mut tx, &table(), claim_, response)
            .await
            .expect("record");
    }
    tx.commit().await.expect("commit");
    out
}

async fn rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM claim_write")
        .fetch_one(pool)
        .await
        .expect("count")
}

/// M16 criterion 5: `k1`/`f1` committed, repeated, replays the stored answer.
#[tokio::test]
async fn a_repeated_claim_replays_the_stored_answer() {
    let pool = pool_with_table("store_pg_idem_replay").await;
    let k = c("k1", "CreateMemory", None);
    assert_eq!(call(&pool, &k, b"f1", b"R1").await, Claimed::Fresh);
    assert_eq!(
        call(&pool, &k, b"f1", b"ignored").await,
        Claimed::Replay(b"R1".to_vec())
    );
    assert_eq!(rows(&pool).await, 1);
}

/// M16 criterion 5: `k1` with `f2` is refused DIFFERENT_REQUEST, and the
/// stored row keeps the first fingerprint and answer.
#[tokio::test]
async fn the_same_key_with_another_payload_differs_and_keeps_the_row() {
    let pool = pool_with_table("store_pg_idem_differs").await;
    let k = c("k1", "CreateMemory", None);
    call(&pool, &k, b"f1", b"R1").await;
    assert_eq!(call(&pool, &k, b"f2", b"R2").await, Claimed::Differs);

    let row = sqlx::query("SELECT request_fingerprint, response FROM claim_write")
        .fetch_one(&pool)
        .await
        .expect("row");
    let fp: Vec<u8> = row.get(0);
    let response: Vec<u8> = row.get(1);
    assert_eq!(fp, Sha256::digest(b"f1").to_vec());
    assert_eq!(response, b"R1".to_vec());
    assert_eq!(rows(&pool).await, 1);
}

/// M16 criterion 5: `k1` under another RPC is refused.
#[tokio::test]
async fn the_same_key_under_another_rpc_is_refused() {
    let pool = pool_with_table("store_pg_idem_op").await;
    call(&pool, &c("k1", "CreateMemory", None), b"f1", b"R1").await;
    assert_eq!(
        call(&pool, &c("k1", "UpdateMemory", None), b"f1", b"R").await,
        Claimed::DifferentOperation
    );
}

/// The caller fingerprint decides when both sides carry one, as on MariaDB.
#[tokio::test]
async fn the_caller_fingerprint_decides_when_both_sides_carry_one() {
    let pool = pool_with_table("store_pg_idem_caller").await;
    let caller_a = [7u8; 32];
    let caller_b = [8u8; 32];
    call(
        &pool,
        &c("k1", "CreateMemory", Some(&caller_a)),
        b"f1",
        b"R1",
    )
    .await;
    // Same caller, other payload: the caller fingerprint matches, so replay.
    assert_eq!(
        call(
            &pool,
            &c("k1", "CreateMemory", Some(&caller_a)),
            b"f2",
            b"x"
        )
        .await,
        Claimed::Replay(b"R1".to_vec())
    );
    // Other caller, same payload: differs.
    assert_eq!(
        call(
            &pool,
            &c("k1", "CreateMemory", Some(&caller_b)),
            b"f1",
            b"x"
        )
        .await,
        Claimed::Differs
    );
}

/// An empty key does not participate: no row, every call fresh.
#[tokio::test]
async fn an_empty_key_writes_nothing_and_is_always_fresh() {
    let pool = pool_with_table("store_pg_idem_empty").await;
    let k = c("", "CreateMemory", None);
    assert_eq!(call(&pool, &k, b"f1", b"R1").await, Claimed::Fresh);
    assert_eq!(call(&pool, &k, b"f2", b"R2").await, Claimed::Fresh);
    assert_eq!(rows(&pool).await, 0);
}

/// A rolled-back claim leaves no row: the claim and the write commit together.
#[tokio::test]
async fn a_rolled_back_claim_leaves_the_key_free() {
    let pool = pool_with_table("store_pg_idem_rollback").await;
    let k = c("k1", "CreateMemory", None);
    let mut tx = pool.begin().await.expect("begin");
    assert_eq!(
        claim(&mut tx, &table(), &k, b"f1").await.expect("claim"),
        Claimed::Fresh
    );
    tx.rollback().await.expect("rollback");
    assert_eq!(rows(&pool).await, 0);
    assert_eq!(call(&pool, &k, b"f2", b"R2").await, Claimed::Fresh);
}

/// ADR-1808 on PostgreSQL: `k` and `k ` are two claims. A deterministic
/// collation compares bytes, so no column collation is needed for this.
#[tokio::test]
async fn keys_that_differ_by_a_trailing_space_are_distinct_claims() {
    let pool = pool_with_table("store_pg_idem_space").await;
    assert_eq!(
        call(&pool, &c("k", "CreateMemory", None), b"f1", b"R1").await,
        Claimed::Fresh
    );
    assert_eq!(
        call(&pool, &c("k ", "CreateMemory", None), b"f2", b"R2").await,
        Claimed::Fresh
    );
    assert_eq!(
        call(&pool, &c("K", "CreateMemory", None), b"f3", b"R3").await,
        Claimed::Fresh,
        "case is not folded either"
    );
    assert_eq!(rows(&pool).await, 3);
}

/// Two first calls race on one key at READ COMMITTED (PostgreSQL's default).
/// The second waits on the first's uncommitted row and then replays it; it
/// never sees an error and never writes a second row.
#[tokio::test]
async fn a_concurrent_first_call_waits_and_then_replays() {
    let pool = pool_with_table("store_pg_idem_race").await;
    let k = c("k1", "CreateMemory", None);

    let mut first = pool.begin().await.expect("begin first");
    assert_eq!(
        claim(&mut first, &table(), &k, b"f1").await.expect("first"),
        Claimed::Fresh
    );

    let pool2 = pool.clone();
    let second = tokio::spawn(async move {
        let k = c("k1", "CreateMemory", None);
        let mut tx = pool2.begin().await.expect("begin second");
        let out = claim(&mut tx, &table(), &k, b"f1").await;
        tx.commit().await.expect("commit second");
        out
    });

    // The second is blocked on the first's row until the first commits.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!second.is_finished(), "the second must wait on the first");
    record(&mut first, &table(), &k, b"R1")
        .await
        .expect("record");
    first.commit().await.expect("commit first");

    let out = second.await.expect("join").expect("second claim");
    assert_eq!(out, Claimed::Replay(b"R1".to_vec()));
    assert_eq!(rows(&pool).await, 1);
}

/// The transaction contract, measured: at REPEATABLE READ a transaction whose
/// snapshot predates a concurrent claim's commit gets SQLSTATE 40001, as an
/// [`IdemError::Database`], not a replay. The module documentation states it.
#[tokio::test]
async fn at_repeatable_read_a_stale_snapshot_fails_with_40001() {
    let pool = pool_with_table("store_pg_idem_rr").await;
    let k = c("k1", "CreateMemory", None);

    let mut stale = pool.begin().await.expect("begin");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *stale)
        .await
        .expect("rr");
    // The snapshot is taken here, before the other claim commits.
    sqlx::query("SELECT 1")
        .execute(&mut *stale)
        .await
        .expect("snapshot");

    call(&pool, &k, b"f1", b"R1").await;

    let err = claim(&mut stale, &table(), &k, b"f1")
        .await
        .expect_err("stale snapshot");
    let IdemError::Database(e) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(
        e.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("40001"),
        "{e}"
    );
}

/// The replay read is a locking read, as on MariaDB: until the replaying
/// transaction ends, nothing else can change or delete the claim it answered
/// from (a sweep, a concurrent record).
#[tokio::test]
async fn a_replay_holds_the_claim_row_until_its_transaction_ends() {
    let pool = pool_with_table("store_pg_idem_lock").await;
    let k = c("k1", "CreateMemory", None);
    call(&pool, &k, b"f1", b"R1").await;

    let mut replaying = pool.begin().await.expect("begin");
    assert_eq!(
        claim(&mut replaying, &table(), &k, b"f1")
            .await
            .expect("claim"),
        Claimed::Replay(b"R1".to_vec())
    );

    let mut other = pool.acquire().await.expect("other");
    // Closed on drop, so the session's lock_timeout never returns to the pool.
    other.close_on_drop();
    sqlx::query("SET lock_timeout = '200ms'")
        .execute(&mut *other)
        .await
        .expect("lock_timeout");
    let err = sqlx::query("DELETE FROM claim_write WHERE idem_key = 'k1'")
        .execute(&mut *other)
        .await
        .expect_err("the replay holds the row");
    assert_eq!(
        err.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("55P03"),
        "{err}"
    );
    replaying.commit().await.expect("commit");
    sqlx::query("DELETE FROM claim_write WHERE idem_key = 'k1'")
        .execute(&mut *other)
        .await
        .expect("free once the replay commits");
}
