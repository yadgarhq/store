//! AC5: a claim taken in a transaction that rolls back leaves no claim.

mod common;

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

async fn setup(db: &str) -> MySqlPool {
    let pool = common::scratch_pool(db).await;
    sqlx::query(DDL).execute(&pool).await.expect("ddl");
    pool
}

fn claim_for<'a>(key: &'a str) -> yadgar_store::idem::Claim<'a> {
    yadgar_store::idem::Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc: "ResolveTags",
        caller: None,
    }
}

async fn rows(pool: &MySqlPool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT idem_key, LOWER(HEX(request_fingerprint)) FROM claim_write ORDER BY idem_key",
    )
    .fetch_all(pool)
    .await
    .expect("rows")
}

async fn claim_then_rollback(pool: &MySqlPool, key: &str, payload: &[u8]) {
    use yadgar_store::idem::{claim, ClaimTable, Claimed};
    let table = ClaimTable::new("claim_write").expect("table");
    let mut tx = pool.begin().await.expect("begin");
    let first = claim(&mut tx, &table, &claim_for(key), payload)
        .await
        .expect("claim");
    assert_eq!(first, Claimed::Fresh);
    tx.rollback().await.expect("rollback");
}

#[tokio::test]
async fn a_rolled_back_claim_leaves_no_claim() {
    use yadgar_store::idem::{claim, ClaimTable, Claimed};
    let pool = setup("store_idem_rollback_1").await;
    let table = ClaimTable::new("claim_write").expect("table");

    claim_then_rollback(&pool, "k1", b"abc").await;
    // AC5: the rollback leaves no row behind.
    assert!(rows(&pool).await.is_empty());

    let mut tx = pool.begin().await.expect("begin");
    let again = claim(&mut tx, &table, &claim_for("k1"), b"abd")
        .await
        .expect("claim");
    tx.commit().await.expect("commit");

    // AC5: the same key claimed again returns Fresh, not Differs.
    assert_eq!(again, Claimed::Fresh);
    // AC5: one row exists with the digest of b"abd".
    assert_eq!(
        rows(&pool).await,
        vec![(
            "k1".to_string(),
            "a52d159f262b2c6ddb724a61840befc36eb30c88877a4030b65cbe86298449c9".to_string()
        )]
    );
}

#[tokio::test]
async fn a_rolled_back_claim_of_another_key_leaves_no_claim() {
    use yadgar_store::idem::{claim, ClaimTable, Claimed};
    let pool = setup("store_idem_rollback_2").await;
    let table = ClaimTable::new("claim_write").expect("table");

    claim_then_rollback(&pool, "k2", b"").await;

    let mut tx = pool.begin().await.expect("begin");
    let again = claim(&mut tx, &table, &claim_for("k2"), b"abc")
        .await
        .expect("claim");
    tx.commit().await.expect("commit");

    // AC5 (triangulation): a different key and payload behave the same way.
    assert_eq!(again, Claimed::Fresh);
    assert_eq!(
        rows(&pool).await,
        vec![(
            "k2".to_string(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string()
        )]
    );
}
