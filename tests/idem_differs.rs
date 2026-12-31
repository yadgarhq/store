//! AC3: a repeated key with a different payload returns `Differs` and leaves
//! the stored claim untouched; `DIFFERENT_REQUEST` holds task-db's text.

mod common;

use sha2::{Digest, Sha256};
use sqlx::{MySqlPool, Row};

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
    let pool = common::scratch_pool(db).await;
    // AUDIT: DDL is a literal constant of this test, not input.
    sqlx::raw_sql(sqlx::AssertSqlSafe(DDL.to_string()))
        .execute(&pool)
        .await
        .expect("create claim_write");
    pool
}

/// Commit a first claim for `key` / `payload` / `rpc` and record `response`.
async fn seed(pool: &MySqlPool, key: &str, rpc: &str, payload: &[u8], response: &[u8]) {
    use yadgar_store::idem::{claim, record, Claim, ClaimTable, Claimed};
    let table = ClaimTable::new("claim_write").expect("table");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc,
        caller: None,
    };
    let mut tx = pool.begin().await.expect("begin");
    let first = claim(&mut tx, &table, &c, payload).await.expect("claim");
    assert_eq!(first, Claimed::Fresh);
    record(&mut tx, &table, &c, response).await.expect("record");
    tx.commit().await.expect("commit");
}

/// Claim again with another payload, commit, and return the outcome.
async fn second(
    pool: &MySqlPool,
    key: &str,
    rpc: &str,
    payload: &[u8],
) -> yadgar_store::idem::Claimed {
    use yadgar_store::idem::{claim, Claim, ClaimTable};
    let table = ClaimTable::new("claim_write").expect("table");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc,
        caller: None,
    };
    let mut tx = pool.begin().await.expect("begin");
    let out = claim(&mut tx, &table, &c, payload).await.expect("claim");
    tx.commit().await.expect("commit");
    out
}

/// (row count, hex request_fingerprint, response) of the one row for `key`.
async fn stored(pool: &MySqlPool, key: &str) -> (i64, String, Vec<u8>) {
    let n: i64 = sqlx::query("SELECT COUNT(*) FROM claim_write")
        .fetch_one(pool)
        .await
        .expect("count")
        .get(0);
    let row = sqlx::query(
        "SELECT CAST(HEX(request_fingerprint) AS CHAR), response \
         FROM claim_write WHERE project_id = 'p1' AND user_id = 'u1' AND idem_key = ?",
    )
    .bind(key)
    .fetch_one(pool)
    .await
    .expect("row");
    (n, row.get::<String, _>(0), row.get::<Vec<u8>, _>(1))
}

#[tokio::test]
async fn a_repeated_key_with_another_payload_differs_and_keeps_the_row() {
    let pool = pool_with_table("store_idem_differs_1").await;
    seed(&pool, "k1", "ResolveTags", b"abc", b"R1").await;

    let out = second(&pool, "k1", "ResolveTags", b"abd").await;

    // AC3: committed "k1"/"abc" claim, repeated with "abd" -> Differs.
    assert_eq!(out, yadgar_store::idem::Claimed::Differs);
    // AC3: the row still holds the fingerprint of "abc" and response "R1".
    let (n, hex, response) = stored(&pool, "k1").await;
    assert_eq!(n, 1);
    assert_eq!(
        hex.to_lowercase(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(response, b"R1".to_vec());
}

#[tokio::test]
async fn triangulation_other_key_rpc_and_payloads_differ_and_keep_the_row() {
    let pool = pool_with_table("store_idem_differs_2").await;
    seed(&pool, "key-two", "PromoteTag", b"xyz", b"R2").await;

    let out = second(&pool, "key-two", "PromoteTag", b"xyy").await;

    // AC3 (triangulation): different key, rpc and payloads, same rule.
    assert_eq!(out, yadgar_store::idem::Claimed::Differs);
    let (n, hex, response) = stored(&pool, "key-two").await;
    assert_eq!(n, 1);
    let expected: String = Sha256::digest(b"xyz")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(hex.to_lowercase(), expected);
    assert_eq!(response, b"R2".to_vec());
}

#[test]
fn different_request_holds_the_task_db_text_verbatim() {
    // AC3: the dash is an em dash (U+2014), not a hyphen or an en dash.
    let em_dash = '\u{2014}';
    let expected = format!(
        "this idempotency key was already used for a different request {em_dash} \
         a replay would discard what this one asked for"
    );
    assert_eq!(yadgar_store::idem::DIFFERENT_REQUEST, expected);
}
