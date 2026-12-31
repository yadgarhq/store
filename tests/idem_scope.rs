//! AC8: an idempotency key is scoped to `(project_id, user_id)`. The same key
//! from another user or another project is a fresh claim and never returns
//! another caller's stored response.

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

/// Claim in its own transaction, commit, and return the outcome.
async fn claim_commit(
    pool: &MySqlPool,
    project: &str,
    user: &str,
    key: &str,
    rpc: &str,
    payload: &[u8],
) -> yadgar_store::idem::Claimed {
    let table = yadgar_store::idem::ClaimTable::new("claim_write").expect("table name");
    let c = yadgar_store::idem::Claim {
        project_id: project,
        user_id: user,
        key,
        rpc,
        caller: None,
    };
    let mut tx = pool.begin().await.expect("begin");
    let out = yadgar_store::idem::claim(&mut tx, &table, &c, payload)
        .await
        .expect("claim");
    tx.commit().await.expect("commit");
    out
}

/// Record a response in its own transaction and commit.
async fn record_commit(
    pool: &MySqlPool,
    project: &str,
    user: &str,
    key: &str,
    rpc: &str,
    response: &[u8],
) {
    let table = yadgar_store::idem::ClaimTable::new("claim_write").expect("table name");
    let c = yadgar_store::idem::Claim {
        project_id: project,
        user_id: user,
        key,
        rpc,
        caller: None,
    };
    let mut tx = pool.begin().await.expect("begin");
    yadgar_store::idem::record(&mut tx, &table, &c, response)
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

async fn stored_response(pool: &MySqlPool, project: &str, user: &str, key: &str) -> Vec<u8> {
    sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT response FROM claim_write WHERE project_id = ? AND user_id = ? AND idem_key = ?",
    )
    .bind(project)
    .bind(user)
    .bind(key)
    .fetch_one(pool)
    .await
    .expect("row")
}

#[tokio::test]
async fn another_user_with_the_same_key_gets_fresh() {
    use yadgar_store::idem::Claimed;
    let pool = setup("store_idem_scope_user_1").await;

    assert_eq!(
        claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await,
        Claimed::Fresh
    );
    record_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"R1").await;

    // AC8: same key and payload from user u2 is Fresh, never Replay(R1).
    let out = claim_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"abc").await;
    assert_eq!(out, Claimed::Fresh);

    // AC8: two rows exist, and u1's response is untouched.
    assert_eq!(row_count(&pool).await, 2);
    assert_eq!(
        stored_response(&pool, "p1", "u1", "k1").await,
        b"R1".to_vec()
    );
    assert_eq!(
        stored_response(&pool, "p1", "u2", "k1").await,
        Vec::<u8>::new()
    );
}

#[tokio::test]
async fn another_project_with_the_same_key_gets_fresh() {
    use yadgar_store::idem::Claimed;
    let pool = setup("store_idem_scope_project_1").await;

    assert_eq!(
        claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await,
        Claimed::Fresh
    );
    record_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"R1").await;

    // AC8: same key and payload from project p2 is Fresh.
    let out = claim_commit(&pool, "p2", "u1", "k1", "ResolveTags", b"abc").await;
    assert_eq!(out, Claimed::Fresh);

    // AC8: two rows exist, and p1's response is untouched.
    assert_eq!(row_count(&pool).await, 2);
    assert_eq!(
        stored_response(&pool, "p1", "u1", "k1").await,
        b"R1".to_vec()
    );
    assert_eq!(
        stored_response(&pool, "p2", "u1", "k1").await,
        Vec::<u8>::new()
    );
}

#[tokio::test]
async fn scoping_holds_for_other_identities_and_payloads() {
    use yadgar_store::idem::Claimed;
    let pool = setup("store_idem_scope_triangulate_1").await;

    // AC8 triangulation: different project, user, key, rpc and payload.
    assert_eq!(
        claim_commit(&pool, "projA", "userA", "keyA", "PromoteTag", b"abd").await,
        Claimed::Fresh
    );
    record_commit(&pool, "projA", "userA", "keyA", "PromoteTag", b"R2").await;

    // Another user, same key, same payload: Fresh, not Replay(R2).
    assert_eq!(
        claim_commit(&pool, "projA", "userB", "keyA", "PromoteTag", b"abd").await,
        Claimed::Fresh
    );
    // Another project, same key, same payload: Fresh, not Replay(R2).
    assert_eq!(
        claim_commit(&pool, "projB", "userA", "keyA", "PromoteTag", b"abd").await,
        Claimed::Fresh
    );
    // Another user and project together, with a different rpc: still Fresh.
    assert_eq!(
        claim_commit(&pool, "projB", "userB", "keyA", "ResolveTags", b"abd").await,
        Claimed::Fresh
    );

    // AC8: four rows, one per scope.
    assert_eq!(row_count(&pool).await, 4);
    assert_eq!(
        stored_response(&pool, "projA", "userA", "keyA").await,
        b"R2".to_vec()
    );
}

#[tokio::test]
async fn record_is_scoped_to_its_own_user() {
    use yadgar_store::idem::Claimed;
    let pool = setup("store_idem_scope_record_1").await;

    // N2: u1 and u2 claim the same key; each records its own response.
    assert_eq!(
        claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await,
        Claimed::Fresh
    );
    record_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"R1").await;
    assert_eq!(
        claim_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"abc").await,
        Claimed::Fresh
    );
    record_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"R2").await;

    // N2: u2's record did not overwrite u1's response.
    assert_eq!(
        claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await,
        Claimed::Replay(b"R1".to_vec())
    );
    assert_eq!(
        claim_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"abc").await,
        Claimed::Replay(b"R2".to_vec())
    );
}

/// The OTHER project claims and records first; then both projects replay and
/// each must get its own stored response. The tests above never make the
/// second scope replay, so a replay or record `WHERE` without `project_id`
/// would pass them.
#[tokio::test]
async fn replay_is_scoped_by_project() {
    use yadgar_store::idem::Claimed;
    let pool = setup("store_idem_scope_replay_project_1").await;
    claim_commit(&pool, "p2", "u1", "k1", "ResolveTags", b"abc").await;
    record_commit(&pool, "p2", "u1", "k1", "ResolveTags", b"R2").await;
    claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await;
    record_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"R1").await;

    assert_eq!(
        claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await,
        Claimed::Replay(b"R1".to_vec())
    );
    assert_eq!(
        claim_commit(&pool, "p2", "u1", "k1", "ResolveTags", b"abc").await,
        Claimed::Replay(b"R2".to_vec())
    );
}
