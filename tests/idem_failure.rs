//! AC11: database failures during `idem::claim` surface as
//! `IdemError::Database` and leave no row.
//!
//! Needs a real engine (`YADGAR_TEST_DSN`); see `tests/common/mod.rs`. Every
//! scratch database is unique to its test function.

mod common;

use std::time::Duration;

use common::scratch_pool;
use sqlx::MySqlPool;

const DDL: &str = "CREATE TABLE claim_write (
  project_id          VARCHAR(255)    NOT NULL,
  user_id             VARCHAR(64)     NOT NULL,
  idem_key            VARCHAR(288)    NOT NULL,
  rpc                 VARCHAR(32)     NOT NULL,
  response            VARBINARY(4096) NOT NULL,
  request_fingerprint BINARY(32)      NULL DEFAULT NULL,
  caller_fingerprint  BINARY(32)      NULL DEFAULT NULL,
  created_at          TIMESTAMP       NOT NULL DEFAULT CURRENT_TIMESTAMP,
  PRIMARY KEY (project_id, user_id, idem_key)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_nopad_bin";

async fn pool_with_table(db: &str) -> MySqlPool {
    let pool = scratch_pool(db).await;
    sqlx::raw_sql(DDL).execute(&pool).await.expect("ddl");
    pool
}

async fn rows(pool: &MySqlPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM claim_write")
        .fetch_one(pool)
        .await
        .expect("count")
}

#[tokio::test]
async fn a_missing_table_is_a_database_error() {
    use yadgar_store::idem::{claim, Claim, ClaimTable, IdemError};
    let pool = scratch_pool("store_idem_failure_missing").await;

    // AC11: no table claim_missing -> Err(Database).
    let table = ClaimTable::new("claim_missing").expect("plain name");
    let mut tx = pool.begin().await.expect("begin");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key: "k1",
        rpc: "ResolveTags",
        caller: None,
    };
    let got = claim(&mut tx, &table, &c, b"abc").await;
    assert!(matches!(got, Err(IdemError::Database(_))), "got {got:?}");
    tx.rollback().await.expect("rollback");

    // AC11 (triangulation): another absent table, key, rpc and payload.
    let table = ClaimTable::new("claim_other_missing").expect("plain name");
    let mut tx = pool.begin().await.expect("begin");
    let c = Claim {
        project_id: "p9",
        user_id: "u9",
        key: "k2",
        rpc: "PromoteTag",
        caller: None,
    };
    let got = claim(&mut tx, &table, &c, b"xyz").await;
    assert!(matches!(got, Err(IdemError::Database(_))), "got {got:?}");
    tx.rollback().await.expect("rollback");
}

#[tokio::test]
async fn an_oversized_key_under_strict_mode_is_a_database_error_and_leaves_no_row() {
    use yadgar_store::idem::{claim, Claim, ClaimTable, Claimed, IdemError};
    let pool = pool_with_table("store_idem_failure_long_key").await;
    let table = ClaimTable::new("claim_write").expect("plain name");

    // AC11: key of 289 chars (one over VARCHAR(288)) under STRICT_TRANS_TABLES.
    let long = "k".repeat(289);
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("SET SESSION sql_mode = 'STRICT_TRANS_TABLES'")
        .execute(&mut *tx)
        .await
        .expect("sql_mode");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key: &long,
        rpc: "ResolveTags",
        caller: None,
    };
    let got = claim(&mut tx, &table, &c, b"abc").await;
    assert!(matches!(got, Err(IdemError::Database(_))), "got {got:?}");
    tx.commit().await.expect("commit");
    assert_eq!(rows(&pool).await, 0);

    // AC11 (triangulation): a far longer key fails the same way, no row.
    let longer = "k".repeat(400);
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("SET SESSION sql_mode = 'STRICT_TRANS_TABLES'")
        .execute(&mut *tx)
        .await
        .expect("sql_mode");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key: &longer,
        rpc: "ResolveTags",
        caller: None,
    };
    let got = claim(&mut tx, &table, &c, b"abd").await;
    assert!(matches!(got, Err(IdemError::Database(_))), "got {got:?}");
    tx.commit().await.expect("commit");
    assert_eq!(rows(&pool).await, 0);

    // AC11 (triangulation): a key of exactly 288 chars fits, so the error
    // above comes from the width and not from every long key.
    let fits = "k".repeat(288);
    let mut tx = pool.begin().await.expect("begin");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key: &fits,
        rpc: "ResolveTags",
        caller: None,
    };
    let got = claim(&mut tx, &table, &c, b"abc").await;
    assert_eq!(got.expect("claim"), Claimed::Fresh);
    tx.commit().await.expect("commit");
    assert_eq!(rows(&pool).await, 1);
}

async fn lock_wait_timeout_case(db: &str, key: &'static str, payload: &'static [u8]) {
    use yadgar_store::idem::{claim, Claim, ClaimTable, Claimed, IdemError};
    let pool = pool_with_table(db).await;
    let table = ClaimTable::new("claim_write").expect("plain name");

    // A holds an uncommitted claim.
    let mut a = pool.begin().await.expect("begin a");
    let ca = Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc: "ResolveTags",
        caller: None,
    };
    assert_eq!(
        claim(&mut a, &table, &ca, payload).await.expect("a"),
        Claimed::Fresh
    );

    // B waits for the lock for one second at most, then fails.
    let b_pool = pool.clone();
    let b = tokio::spawn(async move {
        let table = ClaimTable::new("claim_write").expect("plain name");
        let mut b = b_pool.begin().await.expect("begin b");
        sqlx::query("SET SESSION innodb_lock_wait_timeout = 1")
            .execute(&mut *b)
            .await
            .expect("timeout");
        let cb = Claim {
            project_id: "p1",
            user_id: "u1",
            key,
            rpc: "ResolveTags",
            caller: None,
        };
        let got = claim(&mut b, &table, &cb, payload).await;
        b.rollback().await.expect("rollback b");
        got
    });
    let got = tokio::time::timeout(Duration::from_secs(10), b)
        .await
        .expect("B returned within 10 s")
        .expect("join");
    // AC11: lock wait timeout -> Err(Database).
    assert!(matches!(got, Err(IdemError::Database(_))), "got {got:?}");

    a.rollback().await.expect("rollback a");
}

#[tokio::test]
async fn a_lock_wait_timeout_is_a_database_error() {
    // AC11: A holds "k1"/b"abc"; B times out on the same claim.
    lock_wait_timeout_case("store_idem_failure_lock_1", "k1", b"abc").await;
}

#[tokio::test]
async fn a_lock_wait_timeout_is_a_database_error_for_another_key_and_payload() {
    // AC11 (triangulation): other key and payload, same outcome.
    lock_wait_timeout_case("store_idem_failure_lock_2", "k2", b"xyz").await;
}

async fn non_duplicate_failure_with_existing_row(db: &str, key: &'static str, rpc_len: usize) {
    use yadgar_store::idem::{claim, Claim, ClaimTable, Claimed, IdemError};
    let pool = pool_with_table(db).await;
    let table = ClaimTable::new("claim_write").expect("plain name");

    // A committed claim on the key exists.
    let mut a = pool.begin().await.expect("begin a");
    let ca = Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc: "ResolveTags",
        caller: None,
    };
    assert_eq!(
        claim(&mut a, &table, &ca, b"abc").await.expect("a"),
        Claimed::Fresh
    );
    a.commit().await.expect("commit a");

    // B's insert fails for a reason other than a duplicate key: the rpc is
    // wider than VARCHAR(32) under strict mode.
    let wide = "r".repeat(rpc_len);
    let mut b = pool.begin().await.expect("begin b");
    sqlx::query("SET SESSION sql_mode = 'STRICT_TRANS_TABLES'")
        .execute(&mut *b)
        .await
        .expect("sql_mode");
    let cb = Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc: &wide,
        caller: None,
    };
    let got = claim(&mut b, &table, &cb, b"abc").await;
    // AC11: a non-duplicate insert failure stays Err(Database) even though a
    // committed row exists for the key; it is not read as a replay.
    assert!(matches!(got, Err(IdemError::Database(_))), "got {got:?}");
    b.rollback().await.expect("rollback b");
    // The committed row is untouched.
    assert_eq!(rows(&pool).await, 1);
}

#[tokio::test]
async fn a_non_duplicate_insert_failure_is_not_read_as_a_replay() {
    // AC11: "k1" committed under "ResolveTags"; a 33-char rpc is a database error.
    non_duplicate_failure_with_existing_row("store_idem_failure_nondup_1", "k1", 33).await;
}

#[tokio::test]
async fn a_non_duplicate_insert_failure_is_not_read_as_a_replay_for_another_key() {
    // AC11 (triangulation): other key and a far wider rpc, same outcome.
    non_duplicate_failure_with_existing_row("store_idem_failure_nondup_2", "k2", 100).await;
}
