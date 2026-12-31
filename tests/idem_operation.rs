//! AC6: a key already used under another rpc returns `DifferentOperation`.
//! The rpc is checked before the payload, by exact case-sensitive match.

mod common;

use sqlx::MySqlPool;
use yadgar_store::idem::{self, Claim, ClaimTable, Claimed};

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

async fn setup(db: &str) -> (MySqlPool, ClaimTable) {
    let pool = common::scratch_pool(db).await;
    // AUDIT: DDL is a literal in this test, not input.
    sqlx::raw_sql(sqlx::AssertSqlSafe(DDL.to_string()))
        .execute(&pool)
        .await
        .expect("create claim_write");
    (pool, ClaimTable::new("claim_write").expect("table name"))
}

/// Claim and commit in its own transaction; returns what `claim` answered.
async fn claim_commit(
    pool: &MySqlPool,
    table: &ClaimTable,
    key: &str,
    rpc: &str,
    payload: &[u8],
) -> Claimed {
    let mut tx = pool.begin().await.expect("begin");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc,
        caller: None,
    };
    let out = idem::claim(&mut tx, table, &c, payload)
        .await
        .expect("claim");
    tx.commit().await.expect("commit");
    out
}

#[tokio::test]
async fn same_payload_other_rpc_is_different_operation() {
    let (pool, table) = setup("store_idem_op_1").await;
    assert_eq!(
        claim_commit(&pool, &table, "k1", "ResolveTags", b"abc").await,
        Claimed::Fresh
    );
    // AC6: committed "k1"/"abc" under ResolveTags, claimed under PromoteTag.
    assert_eq!(
        claim_commit(&pool, &table, "k1", "PromoteTag", b"abc").await,
        Claimed::DifferentOperation
    );
    // The stored claim keeps its rpc.
    let rpc: String = sqlx::query_scalar("SELECT rpc FROM claim_write WHERE idem_key = 'k1'")
        .fetch_one(&pool)
        .await
        .expect("row");
    assert_eq!(rpc, "ResolveTags");
}

#[tokio::test]
async fn rpc_is_checked_before_payload() {
    let (pool, table) = setup("store_idem_op_2").await;
    claim_commit(&pool, &table, "k1", "ResolveTags", b"abc").await;
    // AC6: different payload AND different rpc: DifferentOperation, not Differs.
    assert_eq!(
        claim_commit(&pool, &table, "k1", "PromoteTag", b"abd").await,
        Claimed::DifferentOperation
    );
}

#[tokio::test]
async fn rpc_match_is_exact_and_case_sensitive() {
    let (pool, table) = setup("store_idem_op_3").await;
    claim_commit(&pool, &table, "k1", "ResolveTags", b"abc").await;
    // AC6: "resolvetags" is not "ResolveTags".
    assert_eq!(
        claim_commit(&pool, &table, "k1", "resolvetags", b"abc").await,
        Claimed::DifferentOperation
    );
}

#[tokio::test]
async fn triangulation_other_key_and_rpc_names() {
    let (pool, table) = setup("store_idem_op_4").await;
    assert_eq!(
        claim_commit(&pool, &table, "key-9", "Alpha", b"abd").await,
        Claimed::Fresh
    );
    // AC6: triangulation, other rpc names and payload: still DifferentOperation.
    assert_eq!(
        claim_commit(&pool, &table, "key-9", "Beta", b"abd").await,
        Claimed::DifferentOperation
    );
    assert_eq!(
        claim_commit(&pool, &table, "key-9", "Beta", b"abc").await,
        Claimed::DifferentOperation
    );
    // AC6: the same rpc is not DifferentOperation (it replays), so the answer
    // is not a constant.
    assert_eq!(
        claim_commit(&pool, &table, "key-9", "Alpha", b"abd").await,
        Claimed::Replay(Vec::new())
    );
}

#[test]
fn different_operation_text_is_task_dbs_verbatim() {
    // AC6: idem::DIFFERENT_OPERATION holds task-db's text.
    assert_eq!(
        idem::DIFFERENT_OPERATION,
        "this idempotency key was already used for a different operation"
    );
}
