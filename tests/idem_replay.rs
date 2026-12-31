//! AC2: a repeated key with the same payload and rpc replays the first stored
//! response, and writes no second row.
//!
//! The new `yadgar_store::idem` symbols are imported inside the helpers and test
//! bodies so the file collects before the module exists.
//!
//! No engine, no run. See `tests/common/mod.rs`.

mod common;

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
    sqlx::raw_sql(DDL)
        .execute(&pool)
        .await
        .expect("create table");
    pool
}

async fn rows(pool: &MySqlPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM claim_write")
        .fetch_one(pool)
        .await
        .expect("count")
}

/// One `claim` in its own transaction, committed.
async fn claim_committed(
    pool: &MySqlPool,
    user: &str,
    key: &str,
    payload: &[u8],
    rpc: &str,
) -> yadgar_store::idem::Claimed {
    use yadgar_store::idem::{claim, Claim, ClaimTable};
    let table = ClaimTable::new("claim_write").expect("table name");
    let mut tx = pool.begin().await.expect("begin");
    let got = claim(
        &mut tx,
        &table,
        &Claim {
            project_id: "p1",
            user_id: user,
            key,
            rpc,
            caller: None,
        },
        payload,
    )
    .await
    .expect("claim");
    tx.commit().await.expect("commit");
    got
}

/// One `record` in its own transaction, committed.
async fn record_committed(pool: &MySqlPool, key: &str, rpc: &str, response: &[u8]) {
    use yadgar_store::idem::{record, Claim, ClaimTable};
    let table = ClaimTable::new("claim_write").expect("table name");
    let mut tx = pool.begin().await.expect("begin");
    record(
        &mut tx,
        &table,
        &Claim {
            project_id: "p1",
            user_id: "u1",
            key,
            rpc,
            caller: None,
        },
        response,
    )
    .await
    .expect("record");
    tx.commit().await.expect("commit");
}

#[tokio::test]
async fn replay_returns_first_stored_response_and_writes_no_second_row() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_replay_1").await;

    // AC2: main example, first claim is Fresh, record R1, then the repeat replays R1.
    assert_eq!(
        claim_committed(&pool, "u1", "k1", b"abc", "ResolveTags").await,
        Claimed::Fresh
    );
    record_committed(&pool, "k1", "ResolveTags", b"R1").await;
    assert_eq!(
        claim_committed(&pool, "u1", "k1", b"abc", "ResolveTags").await,
        Claimed::Replay(b"R1".to_vec())
    );
    // AC2: the table still has one row.
    assert_eq!(rows(&pool).await, 1);
    // AC2: a replay changes neither the response nor the row.
    let response: Vec<u8> =
        sqlx::query_scalar("SELECT response FROM claim_write WHERE idem_key = 'k1'")
            .fetch_one(&pool)
            .await
            .expect("response");
    assert_eq!(response, b"R1".to_vec());
}

#[tokio::test]
async fn replay_of_other_key_payload_and_response_returns_that_response() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_replay_2").await;

    // AC2: triangulation, other key, payload, rpc and response; a hardcoded
    // return value fails.
    assert_eq!(
        claim_committed(&pool, "u1", "k-other", b"xyz", "PromoteTag").await,
        Claimed::Fresh
    );
    record_committed(&pool, "k-other", "PromoteTag", b"second-response").await;
    assert_eq!(
        claim_committed(&pool, "u1", "k-other", b"xyz", "PromoteTag").await,
        Claimed::Replay(b"second-response".to_vec())
    );
    assert_eq!(rows(&pool).await, 1);
}

#[tokio::test]
async fn replay_without_record_returns_empty_response() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_replay_3").await;

    // AC2: boundary, a committed claim with no record replays an empty response.
    assert_eq!(
        claim_committed(&pool, "u1", "k1", b"abc", "ResolveTags").await,
        Claimed::Fresh
    );
    assert_eq!(
        claim_committed(&pool, "u1", "k1", b"abc", "ResolveTags").await,
        Claimed::Replay(vec![])
    );
    assert_eq!(rows(&pool).await, 1);
}

#[tokio::test]
async fn replay_of_row_with_null_fingerprints_returns_stored_response() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_replay_4").await;

    // AC2: boundary, a row recorded before the fingerprint columns existed.
    sqlx::query(
        "INSERT INTO claim_write \
         (project_id, user_id, idem_key, rpc, response, request_fingerprint, caller_fingerprint) \
         VALUES ('p1', 'u1', 'k1', 'ResolveTags', ?, NULL, NULL)",
    )
    .bind(b"R0".as_slice())
    .execute(&pool)
    .await
    .expect("direct insert");

    assert_eq!(
        claim_committed(&pool, "u1", "k1", b"abd", "ResolveTags").await,
        Claimed::Replay(b"R0".to_vec())
    );
    assert_eq!(rows(&pool).await, 1);

    // AC2: triangulation, another stored response and another payload.
    sqlx::query(
        "INSERT INTO claim_write \
         (project_id, user_id, idem_key, rpc, response, request_fingerprint, caller_fingerprint) \
         VALUES ('p1', 'u1', 'k9', 'ResolveTags', ?, NULL, NULL)",
    )
    .bind(b"R9".as_slice())
    .execute(&pool)
    .await
    .expect("direct insert");
    assert_eq!(
        claim_committed(&pool, "u1", "k9", b"", "ResolveTags").await,
        Claimed::Replay(b"R9".to_vec())
    );
    assert_eq!(rows(&pool).await, 2);
}
