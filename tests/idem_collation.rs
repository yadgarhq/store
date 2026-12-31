//! ADR-1808, yaadgaar 1107: the claim unit's column contract makes the scope
//! and the key byte-exact. Keys, users or projects that differ only by a
//! trailing space or by case are distinct claims, and one never replays the
//! other's stored response.
//!
//! The table below is the contract exactly as `src/idem.rs` states it:
//! `project_id`, `user_id` and `idem_key` under `COLLATE utf8mb4_nopad_bin`.
//! On MariaDB 11.8 `utf8mb4_bin` is a PAD SPACE collation (`'k ' = 'k'` is
//! true), so under it the trailing-space tests here fail: the second claim
//! collides with the first on the primary key and replays its response.

mod common;

use sqlx::MySqlPool;
use yadgar_store::idem::{Claim, ClaimTable, Claimed};

const DDL: &str = "CREATE TABLE claim_write (
  project_id          VARCHAR(255)    COLLATE utf8mb4_nopad_bin NOT NULL,
  user_id             VARCHAR(64)     COLLATE utf8mb4_nopad_bin NOT NULL,
  idem_key            VARCHAR(288)    COLLATE utf8mb4_nopad_bin NOT NULL,
  rpc                 VARCHAR(32)     NOT NULL,
  response            VARBINARY(4096) NOT NULL,
  request_fingerprint BINARY(32)      NULL DEFAULT NULL,
  caller_fingerprint  BINARY(32)      NULL DEFAULT NULL,
  created_at          TIMESTAMP       NOT NULL DEFAULT CURRENT_TIMESTAMP,
  PRIMARY KEY (project_id, user_id, idem_key)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4";

async fn setup(db: &str) -> MySqlPool {
    let pool = common::scratch_pool(db).await;
    sqlx::raw_sql(DDL)
        .execute(&pool)
        .await
        .expect("create table");
    pool
}

fn claim_of<'a>(project: &'a str, user: &'a str, key: &'a str) -> Claim<'a> {
    Claim {
        project_id: project,
        user_id: user,
        key,
        rpc: "ResolveTags",
        caller: None,
    }
}

/// Claim in its own transaction, commit, and return the outcome.
async fn claim_commit(pool: &MySqlPool, project: &str, user: &str, key: &str) -> Claimed {
    let table = ClaimTable::new("claim_write").expect("table name");
    let mut tx = pool.begin().await.expect("begin");
    let out = yadgar_store::idem::claim(&mut tx, &table, &claim_of(project, user, key), b"abc")
        .await
        .expect("claim");
    tx.commit().await.expect("commit");
    out
}

/// Record a response in its own transaction and commit.
async fn record_commit(pool: &MySqlPool, project: &str, user: &str, key: &str, response: &[u8]) {
    let table = ClaimTable::new("claim_write").expect("table name");
    let mut tx = pool.begin().await.expect("begin");
    yadgar_store::idem::record(&mut tx, &table, &claim_of(project, user, key), response)
        .await
        .expect("record");
    tx.commit().await.expect("commit");
}

async fn row_count(pool: &MySqlPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM claim_write")
        .fetch_one(pool)
        .await
        .expect("count")
}

/// Claims `first` and records R1, then claims `second` in the same scope
/// fields as given: it must be Fresh, both rows must exist, and each must
/// replay its own response.
async fn assert_distinct(pool: &MySqlPool, first: (&str, &str, &str), second: (&str, &str, &str)) {
    let (p1, u1, k1) = first;
    let (p2, u2, k2) = second;
    assert_eq!(claim_commit(pool, p1, u1, k1).await, Claimed::Fresh);
    record_commit(pool, p1, u1, k1, b"R1").await;

    // The second spelling is a new claim, never Replay(R1).
    assert_eq!(claim_commit(pool, p2, u2, k2).await, Claimed::Fresh);
    record_commit(pool, p2, u2, k2, b"R2").await;
    assert_eq!(row_count(pool).await, 2);

    // Each replays its own response; the second record did not overwrite R1.
    assert_eq!(
        claim_commit(pool, p1, u1, k1).await,
        Claimed::Replay(b"R1".to_vec())
    );
    assert_eq!(
        claim_commit(pool, p2, u2, k2).await,
        Claimed::Replay(b"R2".to_vec())
    );
}

#[tokio::test]
async fn a_key_with_a_trailing_space_is_a_distinct_claim() {
    let pool = setup("store_idem_collation_key_space_1").await;
    assert_distinct(&pool, ("p1", "u1", "k"), ("p1", "u1", "k ")).await;
}

#[tokio::test]
async fn a_project_or_user_with_a_trailing_space_is_another_scope() {
    let pool = setup("store_idem_collation_scope_space_1").await;
    assert_distinct(&pool, ("p1", "u1", "k"), ("p1 ", "u1", "k")).await;
    // A third spelling, in the user id: one more row, again Fresh.
    assert_eq!(claim_commit(&pool, "p1", "u1 ", "k").await, Claimed::Fresh);
    assert_eq!(row_count(&pool).await, 3);
}

#[tokio::test]
async fn a_key_differing_only_in_case_is_a_distinct_claim() {
    let pool = setup("store_idem_collation_key_case_1").await;
    assert_distinct(&pool, ("p1", "u1", "key"), ("p1", "u1", "KEY")).await;
}
