//! AC7: the caller fingerprint decides only when both the stored claim and the
//! retry carry one (ADR-1051 rule 4). Otherwise the request fingerprint decides.
//!
//! No engine, no run. See `tests/common/mod.rs`.

mod common;

use common::scratch_pool;
use sqlx::MySqlPool;

const F1: [u8; 32] = [0x01; 32];
const F2: [u8; 32] = [0x02; 32];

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

/// A pool onto a fresh database holding `claim_write`.
async fn pool_with_table(db: &str) -> MySqlPool {
    let pool = scratch_pool(db).await;
    sqlx::raw_sql(DDL).execute(&pool).await.expect("ddl");
    pool
}

/// Commit a claim and its recorded response, as a first request does.
async fn commit_first(
    pool: &MySqlPool,
    key: &str,
    payload: &[u8],
    caller: Option<&[u8; 32]>,
    response: &[u8],
) {
    use yadgar_store::idem::{self, Claim, ClaimTable, Claimed};
    let table = ClaimTable::new("claim_write").expect("table");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc: "ResolveTags",
        caller,
    };
    let mut tx = pool.begin().await.expect("begin");
    let first = idem::claim(&mut tx, &table, &c, payload)
        .await
        .expect("first claim");
    assert_eq!(first, Claimed::Fresh);
    idem::record(&mut tx, &table, &c, response)
        .await
        .expect("record");
    tx.commit().await.expect("commit");
}

/// The retry: the same key and rpc, with the payload and caller given.
async fn retry(
    pool: &MySqlPool,
    key: &str,
    payload: &[u8],
    caller: Option<&[u8; 32]>,
) -> yadgar_store::idem::Claimed {
    use yadgar_store::idem::{self, Claim, ClaimTable};
    let table = ClaimTable::new("claim_write").expect("table");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc: "ResolveTags",
        caller,
    };
    let mut tx = pool.begin().await.expect("begin");
    let out = idem::claim(&mut tx, &table, &c, payload)
        .await
        .expect("retry claim");
    tx.commit().await.expect("commit");
    out
}

// AC7: same caller on both sides replays even when the payload differs.
#[tokio::test]
async fn same_caller_with_different_payload_replays() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_1").await;
    commit_first(&pool, "k1", b"abc", Some(&F1), b"R1").await;
    let out = retry(&pool, "k1", b"abd", Some(&F1)).await;
    assert_eq!(out, Claimed::Replay(b"R1".to_vec()));
}

// AC7 triangulation: another caller, another payload, another response.
#[tokio::test]
async fn same_caller_f2_with_other_payload_replays() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_2").await;
    commit_first(&pool, "k1", b"abc", Some(&F2), b"R2").await;
    let out = retry(&pool, "k1", b"xyz", Some(&F2)).await;
    assert_eq!(out, Claimed::Replay(b"R2".to_vec()));
}

// AC7: a different caller with the same payload differs.
#[tokio::test]
async fn different_caller_with_same_payload_differs() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_3").await;
    commit_first(&pool, "k1", b"abc", Some(&F1), b"R1").await;
    let out = retry(&pool, "k1", b"abc", Some(&F2)).await;
    assert_eq!(out, Claimed::Differs);
}

// AC7 triangulation: stored F2, retry F1, another payload on both sides.
#[tokio::test]
async fn different_caller_reversed_differs() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_4").await;
    commit_first(&pool, "k1", b"xyz", Some(&F2), b"R2").await;
    let out = retry(&pool, "k1", b"xyz", Some(&F1)).await;
    assert_eq!(out, Claimed::Differs);
}

// AC7: stored caller, retry without one and a different payload: the request
// fingerprint decides and differs.
#[tokio::test]
async fn stored_caller_retry_none_different_payload_differs() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_5").await;
    commit_first(&pool, "k1", b"abc", Some(&F1), b"R1").await;
    let out = retry(&pool, "k1", b"abd", None).await;
    assert_eq!(out, Claimed::Differs);
}

// AC7 triangulation: another payload pair, stored caller F2.
#[tokio::test]
async fn stored_caller_f2_retry_none_other_payload_differs() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_6").await;
    commit_first(&pool, "k1", b"xyz", Some(&F2), b"R2").await;
    let out = retry(&pool, "k1", b"abc", None).await;
    assert_eq!(out, Claimed::Differs);
}

// AC7: stored caller, retry without one and the same payload replays.
#[tokio::test]
async fn stored_caller_retry_none_same_payload_replays() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_7").await;
    commit_first(&pool, "k1", b"abc", Some(&F1), b"R1").await;
    let out = retry(&pool, "k1", b"abc", None).await;
    assert_eq!(out, Claimed::Replay(b"R1".to_vec()));
}

// AC7 triangulation: another payload, stored caller F2.
#[tokio::test]
async fn stored_caller_f2_retry_none_same_other_payload_replays() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_8").await;
    commit_first(&pool, "k1", b"xyz", Some(&F2), b"R2").await;
    let out = retry(&pool, "k1", b"xyz", None).await;
    assert_eq!(out, Claimed::Replay(b"R2".to_vec()));
}

// AC7: stored without caller, retry with one and a different payload: the
// request fingerprint decides and differs.
#[tokio::test]
async fn stored_none_retry_caller_different_payload_differs() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_9").await;
    commit_first(&pool, "k2", b"abc", None, b"R1").await;
    let out = retry(&pool, "k2", b"abd", Some(&F1)).await;
    assert_eq!(out, Claimed::Differs);
}

// AC7 triangulation: another payload pair and caller F2.
#[tokio::test]
async fn stored_none_retry_caller_f2_other_payload_differs() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_10").await;
    commit_first(&pool, "k2", b"xyz", None, b"R2").await;
    let out = retry(&pool, "k2", b"abc", Some(&F2)).await;
    assert_eq!(out, Claimed::Differs);
}

// AC7: stored without caller, retry with one and the same payload: the request
// fingerprint decides and replays (the caller does not make it differ).
#[tokio::test]
async fn stored_none_retry_caller_same_payload_replays() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_11").await;
    commit_first(&pool, "k2", b"abc", None, b"R1").await;
    let out = retry(&pool, "k2", b"abc", Some(&F1)).await;
    assert_eq!(out, Claimed::Replay(b"R1".to_vec()));
}

// N3: a stored caller with a NULL request fingerprint, and a retry with no
// caller: a stored NULL is no difference, so the retry replays.
#[tokio::test]
async fn stored_caller_null_request_retry_none_replays() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_caller_12").await;
    sqlx::query(
        "INSERT INTO claim_write (project_id, user_id, idem_key, rpc, response, \
         request_fingerprint, caller_fingerprint) VALUES ('p1', 'u1', 'k3', 'ResolveTags', 'R3', NULL, ?)",
    )
    .bind(&F1[..])
    .execute(&pool)
    .await
    .expect("seed row");
    let out = retry(&pool, "k3", b"abc", None).await;
    assert_eq!(out, Claimed::Replay(b"R3".to_vec()));
}
