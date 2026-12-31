//! AC4: an empty idempotency key does not participate: `claim` returns `Fresh`,
//! `record` returns `Ok(())`, and neither writes a row.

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

#[tokio::test]
async fn empty_key_claim_returns_fresh_and_writes_nothing() {
    use yadgar_store::idem::{claim, Claim, ClaimTable, Claimed};
    let pool = setup("store_idem_empty_key_claim_1").await;
    let table = ClaimTable::new("claim_write").expect("table");

    // AC4: claim with key "" and b"abc" returns Fresh.
    let mut tx = pool.begin().await.expect("begin");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key: "",
        rpc: "ResolveTags",
        caller: None,
    };
    let first = claim(&mut tx, &table, &c, b"abc").await.expect("claim");
    tx.commit().await.expect("commit");
    assert_eq!(first, Claimed::Fresh);

    // AC4: a second claim with "" and b"abd" also returns Fresh (no conflict).
    let mut tx = pool.begin().await.expect("begin");
    let second = claim(&mut tx, &table, &c, b"abd").await.expect("claim");
    tx.commit().await.expect("commit");
    assert_eq!(second, Claimed::Fresh);

    // AC4: the table has zero rows.
    assert_eq!(rows(&pool).await, 0);
}

#[tokio::test]
async fn empty_key_claim_other_scope_rpc_and_caller_writes_nothing() {
    use yadgar_store::idem::{claim, Claim, ClaimTable, Claimed};
    let pool = setup("store_idem_empty_key_claim_2").await;
    let table = ClaimTable::new("claim_write").expect("table");
    let caller = [0x01u8; 32];

    // AC4 (triangulation): other project, user, rpc, caller and payload; still
    // Fresh and still no row.
    let mut tx = pool.begin().await.expect("begin");
    let c = Claim {
        project_id: "p9",
        user_id: "u9",
        key: "",
        rpc: "PromoteTag",
        caller: Some(&caller),
    };
    let got = claim(&mut tx, &table, &c, b"").await.expect("claim");
    let again = claim(&mut tx, &table, &c, b"zzz").await.expect("claim");
    tx.commit().await.expect("commit");
    assert_eq!(got, Claimed::Fresh);
    assert_eq!(again, Claimed::Fresh);
    assert_eq!(rows(&pool).await, 0);
}

#[tokio::test]
async fn empty_key_record_returns_ok_and_writes_nothing() {
    use yadgar_store::idem::{record, Claim, ClaimTable};
    let pool = setup("store_idem_empty_key_record_1").await;
    let table = ClaimTable::new("claim_write").expect("table");

    // AC4: record with key "" and response b"R1" returns Ok(()).
    let mut tx = pool.begin().await.expect("begin");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key: "",
        rpc: "ResolveTags",
        caller: None,
    };
    let out = record(&mut tx, &table, &c, b"R1").await;
    tx.commit().await.expect("commit");
    assert!(matches!(out, Ok(())), "record returned {out:?}");

    // AC4: the table has zero rows.
    assert_eq!(rows(&pool).await, 0);
}

#[tokio::test]
async fn empty_key_record_does_not_touch_an_existing_row() {
    use yadgar_store::idem::{record, Claim, ClaimTable};
    let pool = setup("store_idem_empty_key_record_2").await;
    let table = ClaimTable::new("claim_write").expect("table");

    // AC4 (triangulation): with another row present, record on "" is still a
    // no-op: Ok(()), and the row count stays at the one seeded row.
    sqlx::query(
        "INSERT INTO claim_write (project_id, user_id, idem_key, rpc, response) \
         VALUES ('p2', 'u2', 'k2', 'PromoteTag', '')",
    )
    .execute(&pool)
    .await
    .expect("seed");
    let mut tx = pool.begin().await.expect("begin");
    let c = Claim {
        project_id: "p2",
        user_id: "u2",
        key: "",
        rpc: "PromoteTag",
        caller: None,
    };
    let out = record(&mut tx, &table, &c, b"R2").await;
    tx.commit().await.expect("commit");
    assert!(matches!(out, Ok(())), "record returned {out:?}");
    assert_eq!(rows(&pool).await, 1);
    let resp: Vec<u8> = sqlx::query_scalar("SELECT response FROM claim_write")
        .fetch_one(&pool)
        .await
        .expect("read");
    assert_eq!(resp, Vec::<u8>::new());
}
