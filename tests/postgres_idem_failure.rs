//! AC11 on PostgreSQL: a database failure during `idem::pg::claim` surfaces
//! as `IdemError::Database`, never as a claim outcome, and leaves no row.
//! Ported from `tests/idem_failure.rs`.
//!
//! No engine, no run. See `tests/common/pg.rs`.

mod common;

use sqlx::PgPool;
use yadgar_store::idem::pg::{claim, record};
use yadgar_store::idem::{Claim, ClaimTable, Claimed, IdemError};

const DDL: &str = "CREATE TABLE claim_write (
  project_id          VARCHAR(255) NOT NULL,
  user_id             VARCHAR(64)  NOT NULL,
  idem_key            VARCHAR(255) NOT NULL,
  rpc                 VARCHAR(32)  NOT NULL,
  response            BYTEA        NOT NULL,
  request_fingerprint BYTEA        NULL,
  caller_fingerprint  BYTEA        NULL,
  created_at          TIMESTAMPTZ  NOT NULL DEFAULT now(),
  PRIMARY KEY (project_id, user_id, idem_key)
)";

async fn pool_with_table(db: &str) -> PgPool {
    let pool = common::pg::scratch_pool(db).await;
    sqlx::raw_sql(DDL).execute(&pool).await.expect("ddl");
    pool
}

async fn rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM claim_write")
        .fetch_one(pool)
        .await
        .expect("count")
}

fn c(key: &str) -> Claim<'_> {
    Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc: "CreateMemory",
        caller: None,
    }
}

#[tokio::test]
async fn a_missing_table_is_a_database_error() {
    let pool = common::pg::scratch_pool("store_pg_idemfail_missing").await;
    for name in ["claim_missing", "claim_other_missing"] {
        let table = ClaimTable::new(name).expect("plain name");
        let mut tx = pool.begin().await.expect("begin");
        let got = claim(&mut tx, &table, &c("k1"), b"abc").await;
        assert!(
            matches!(got, Err(IdemError::Database(_))),
            "{name}: {got:?}"
        );
        tx.rollback().await.expect("rollback");
    }
}

/// PostgreSQL has no non-strict mode: a value over `VARCHAR(255)` is refused
/// (SQLSTATE 22001), never truncated into another key's claim.
#[tokio::test]
async fn an_over_length_key_is_a_database_error_and_leaves_no_row() {
    let pool = pool_with_table("store_pg_idemfail_long").await;
    let table = ClaimTable::new("claim_write").expect("plain name");
    for len in [256, 400] {
        let long = "k".repeat(len);
        let mut tx = pool.begin().await.expect("begin");
        let got = claim(&mut tx, &table, &c(&long), b"abc").await;
        let Err(IdemError::Database(e)) = &got else {
            panic!("{len}: {got:?}")
        };
        assert_eq!(
            e.as_database_error().and_then(|d| d.code()).as_deref(),
            Some("22001"),
            "{e}"
        );
        tx.rollback().await.expect("rollback");
        assert_eq!(rows(&pool).await, 0, "{len}");
    }
    // 255 fits, so the refusal above is the width and not every long key.
    let fits = "k".repeat(255);
    let mut tx = pool.begin().await.expect("begin");
    assert_eq!(
        claim(&mut tx, &table, &c(&fits), b"abc")
            .await
            .expect("fits"),
        Claimed::Fresh
    );
    tx.commit().await.expect("commit");
    assert_eq!(rows(&pool).await, 1);
}

/// While another transaction holds the claim row, a replay that cannot take
/// the row lock within `lock_timeout` fails as a database error (55P03), not
/// as a replay of a row it could not lock.
#[tokio::test]
async fn a_lock_timeout_on_the_replay_is_a_database_error_not_a_replay() {
    let pool = pool_with_table("store_pg_idemfail_lock").await;
    let table = ClaimTable::new("claim_write").expect("plain name");
    let mut first = pool.begin().await.expect("begin first");
    claim(&mut first, &table, &c("k1"), b"abc")
        .await
        .expect("first");
    record(&mut first, &table, &c("k1"), b"R1")
        .await
        .expect("record");
    first.commit().await.expect("commit first");

    // A holder locks the committed row and keeps its transaction open.
    let mut holder = pool.begin().await.expect("begin holder");
    sqlx::query("SELECT 1 FROM claim_write WHERE idem_key = 'k1' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .expect("lock the row");

    let mut tx = pool.begin().await.expect("begin");
    // SET LOCAL: the timeout ends with this transaction and never reaches
    // the pooled connection.
    sqlx::query("SET LOCAL lock_timeout = '200ms'")
        .execute(&mut *tx)
        .await
        .expect("lock_timeout");
    let got = claim(&mut tx, &table, &c("k1"), b"abc").await;
    let Err(IdemError::Database(e)) = &got else {
        panic!("{got:?}")
    };
    assert_eq!(
        e.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("55P03"),
        "{e}"
    );
    tx.rollback().await.expect("rollback");
    holder.rollback().await.expect("release");
    assert_eq!(rows(&pool).await, 1);
}

/// A NUL byte in a key fails on PostgreSQL: `TEXT` cannot hold U+0000, so the
/// bound value is refused (SQLSTATE 22021) as a database error, with no row.
#[tokio::test]
async fn a_nul_byte_in_a_key_is_a_database_error() {
    let pool = pool_with_table("store_pg_idemfail_nul").await;
    let table = ClaimTable::new("claim_write").expect("plain name");
    let mut tx = pool.begin().await.expect("begin");
    let got = claim(&mut tx, &table, &c("k\u{0}1"), b"abc").await;
    let Err(IdemError::Database(e)) = &got else {
        panic!("{got:?}")
    };
    assert_eq!(
        e.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("22021"),
        "{e}"
    );
    tx.rollback().await.expect("rollback");
    assert_eq!(rows(&pool).await, 0);
}
