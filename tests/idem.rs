//! AC1: a fresh claim writes one row and returns `Fresh`.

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

const SHA_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const SHA_EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const SHA_ABD: &str = "a52d159f262b2c6ddb724a61840befc36eb30c88877a4030b65cbe86298449c9";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn pool_with_table(db: &str) -> MySqlPool {
    let pool = common::scratch_pool(db).await;
    sqlx::raw_sql(DDL)
        .execute(&pool)
        .await
        .expect("create claim_write");
    pool
}

type Row = (String, Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>);

async fn rows(pool: &MySqlPool, key: &str) -> Vec<Row> {
    sqlx::query_as::<_, Row>(
        "SELECT rpc, response, request_fingerprint, caller_fingerprint \
         FROM claim_write WHERE project_id = ? AND user_id = ? AND idem_key = ?",
    )
    .bind("p1")
    .bind("u1")
    .bind(key)
    .fetch_all(pool)
    .await
    .expect("read rows")
}

async fn count(pool: &MySqlPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM claim_write")
        .fetch_one(pool)
        .await
        .expect("count")
}

/// Claim once, commit, and return the outcome.
async fn claim_commit(
    pool: &MySqlPool,
    key: &str,
    caller: Option<&[u8; 32]>,
    payload: &[u8],
) -> yadgar_store::idem::Claimed {
    use yadgar_store::idem::{self, Claim, ClaimTable};
    let table = ClaimTable::new("claim_write").expect("table");
    let mut tx = pool.begin().await.expect("begin");
    let out = idem::claim(
        &mut tx,
        &table,
        &Claim {
            project_id: "p1",
            user_id: "u1",
            key,
            rpc: "ResolveTags",
            caller,
        },
        payload,
    )
    .await
    .expect("claim");
    tx.commit().await.expect("commit");
    out
}

#[tokio::test]
async fn fresh_claim_writes_one_row() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_fresh_1").await;
    let out = claim_commit(&pool, "k1", None, b"abc").await;
    // AC1: a fresh claim returns Fresh.
    assert_eq!(out, Claimed::Fresh);
    // AC1: exactly one row with rpc, empty response, NULL caller, SHA-256 of payload.
    let r = rows(&pool, "k1").await;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].0, "ResolveTags");
    assert!(r[0].1.is_empty());
    assert_eq!(r[0].2.as_deref().map(hex), Some(SHA_ABC.to_string()));
    assert_eq!(r[0].3, None);
    assert_eq!(count(&pool).await, 1);
}

#[tokio::test]
async fn fresh_claim_empty_payload_boundary() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_fresh_2").await;
    let out = claim_commit(&pool, "k1", None, b"").await;
    // AC1: boundary, empty payload gives the SHA-256 of the empty string.
    assert_eq!(out, Claimed::Fresh);
    let r = rows(&pool, "k1").await;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].2.as_deref().map(hex), Some(SHA_EMPTY.to_string()));
}

#[tokio::test]
async fn fresh_claim_stores_caller_fingerprint() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_fresh_3").await;
    let out = claim_commit(&pool, "k1", Some(&[0x01; 32]), b"abc").await;
    // AC1: with a caller, caller_fingerprint is the 32 bytes given.
    assert_eq!(out, Claimed::Fresh);
    let r = rows(&pool, "k1").await;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].3, Some(vec![0x01u8; 32]));
}

#[tokio::test]
async fn fresh_claim_triangulation_other_key_payload_caller() {
    use yadgar_store::idem::Claimed;
    let pool = pool_with_table("store_idem_fresh_4").await;
    let out = claim_commit(&pool, "k9", Some(&[0x02; 32]), b"abd").await;
    // AC1: triangulation, other key, payload and caller are stored as given.
    assert_eq!(out, Claimed::Fresh);
    let r = rows(&pool, "k9").await;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].2.as_deref().map(hex), Some(SHA_ABD.to_string()));
    assert_eq!(r[0].3, Some(vec![0x02u8; 32]));
    assert_eq!(count(&pool).await, 1);
}

#[test]
fn fingerprint_is_sha256_of_payload() {
    use yadgar_store::idem::fingerprint;
    // AC1: fingerprint of "abc" and of "" are the published digests.
    assert_eq!(hex(&fingerprint(b"abc")), SHA_ABC);
    assert_eq!(hex(&fingerprint(b"")), SHA_EMPTY);
    // AC1: triangulation, a third payload gives its own digest.
    assert_eq!(hex(&fingerprint(b"abd")), SHA_ABD);
}

#[tokio::test]
async fn reserved_word_table_name_works() {
    use yadgar_store::idem::{self, Claim, ClaimTable, Claimed};
    // N1: `order` passes ClaimTable::new and is a reserved word, so every SQL
    // site must quote it.
    let pool = common::scratch_pool("store_idem_reserved_1").await;
    // AUDIT: DDL is a literal in this test, not input.
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        DDL.replace("CREATE TABLE claim_write", "CREATE TABLE `order`"),
    ))
    .execute(&pool)
    .await
    .expect("create `order`");
    let table = ClaimTable::new("order").expect("table");
    let c = Claim {
        project_id: "p1",
        user_id: "u1",
        key: "k1",
        rpc: "ResolveTags",
        caller: None,
    };
    let mut tx = pool.begin().await.expect("begin");
    let first = idem::claim(&mut tx, &table, &c, b"abc")
        .await
        .expect("claim");
    assert_eq!(first, Claimed::Fresh);
    idem::record(&mut tx, &table, &c, b"R1")
        .await
        .expect("record");
    tx.commit().await.expect("commit");

    let mut tx = pool.begin().await.expect("begin retry");
    let again = idem::claim(&mut tx, &table, &c, b"abc")
        .await
        .expect("retry");
    tx.commit().await.expect("commit retry");
    assert_eq!(again, Claimed::Replay(b"R1".to_vec()));
}
