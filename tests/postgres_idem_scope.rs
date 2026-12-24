//! AC8 on PostgreSQL: an idempotency key is scoped to `(project_id, user_id)`.
//! Ported from `tests/idem_scope.rs`, plus two cases a literal port cannot
//! reach. In a literal port the second scope's INSERT never conflicts, so it
//! never runs the replay SELECT. `replay_is_scoped_by_user` and
//! `replay_is_scoped_by_project` make BOTH scopes replay, after the OTHER
//! scope claimed and recorded first. That is what fails when a scope column
//! drops out of the replay `WHERE` or the record `UPDATE ... WHERE`.
//!
//! No engine, no run. See `tests/common/pg.rs`.

mod common;

use sqlx::PgPool;
use yadgar_store::idem::pg::{claim, record};
use yadgar_store::idem::{Claim, ClaimTable, Claimed};

const DDL: &str = "CREATE TABLE claim_write (
  project_id          VARCHAR(255) NOT NULL,
  user_id             VARCHAR(64)  NOT NULL,
  idem_key            VARCHAR(288) NOT NULL,
  rpc                 VARCHAR(32)  NOT NULL,
  response            BYTEA        NOT NULL,
  request_fingerprint BYTEA        NULL,
  caller_fingerprint  BYTEA        NULL,
  created_at          TIMESTAMPTZ  NOT NULL DEFAULT now(),
  PRIMARY KEY (project_id, user_id, idem_key)
)";

async fn setup(db: &str) -> PgPool {
    let pool = common::pg::scratch_pool(db).await;
    sqlx::raw_sql(DDL)
        .execute(&pool)
        .await
        .expect("create table");
    pool
}

fn c<'a>(project: &'a str, user: &'a str, key: &'a str, rpc: &'a str) -> Claim<'a> {
    Claim {
        project_id: project,
        user_id: user,
        key,
        rpc,
        caller: None,
    }
}

fn table() -> ClaimTable {
    ClaimTable::new("claim_write").expect("table name")
}

/// Claim in its own transaction, commit, and return the outcome.
async fn claim_commit(
    pool: &PgPool,
    project: &str,
    user: &str,
    key: &str,
    rpc: &str,
    payload: &[u8],
) -> Claimed {
    let mut tx = pool.begin().await.expect("begin");
    let out = claim(&mut tx, &table(), &c(project, user, key, rpc), payload)
        .await
        .expect("claim");
    tx.commit().await.expect("commit");
    out
}

/// Record a response in its own transaction and commit.
async fn record_commit(
    pool: &PgPool,
    project: &str,
    user: &str,
    key: &str,
    rpc: &str,
    response: &[u8],
) {
    let mut tx = pool.begin().await.expect("begin");
    record(&mut tx, &table(), &c(project, user, key, rpc), response)
        .await
        .expect("record");
    tx.commit().await.expect("commit");
}

async fn row_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM claim_write")
        .fetch_one(pool)
        .await
        .expect("count")
}

async fn stored_response(pool: &PgPool, project: &str, user: &str, key: &str) -> Vec<u8> {
    sqlx::query_scalar(
        "SELECT response FROM claim_write WHERE project_id = $1 AND user_id = $2 AND idem_key = $3",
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
    let pool = setup("store_pg_scope_user").await;
    assert_eq!(
        claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await,
        Claimed::Fresh
    );
    record_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"R1").await;

    let out = claim_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"abc").await;
    assert_eq!(out, Claimed::Fresh);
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
    let pool = setup("store_pg_scope_project").await;
    assert_eq!(
        claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await,
        Claimed::Fresh
    );
    record_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"R1").await;

    let out = claim_commit(&pool, "p2", "u1", "k1", "ResolveTags", b"abc").await;
    assert_eq!(out, Claimed::Fresh);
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
    let pool = setup("store_pg_scope_triangulate").await;
    assert_eq!(
        claim_commit(&pool, "projA", "userA", "keyA", "PromoteTag", b"abd").await,
        Claimed::Fresh
    );
    record_commit(&pool, "projA", "userA", "keyA", "PromoteTag", b"R2").await;
    assert_eq!(
        claim_commit(&pool, "projA", "userB", "keyA", "PromoteTag", b"abd").await,
        Claimed::Fresh
    );
    assert_eq!(
        claim_commit(&pool, "projB", "userA", "keyA", "PromoteTag", b"abd").await,
        Claimed::Fresh
    );
    assert_eq!(
        claim_commit(&pool, "projB", "userB", "keyA", "ResolveTags", b"abd").await,
        Claimed::Fresh
    );
    assert_eq!(row_count(&pool).await, 4);
    assert_eq!(
        stored_response(&pool, "projA", "userA", "keyA").await,
        b"R2".to_vec()
    );
}

#[tokio::test]
async fn record_is_scoped_to_its_own_user() {
    let pool = setup("store_pg_scope_record").await;
    claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await;
    record_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"R1").await;
    claim_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"abc").await;
    record_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"R2").await;

    assert_eq!(
        claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await,
        Claimed::Replay(b"R1".to_vec())
    );
    assert_eq!(
        claim_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"abc").await,
        Claimed::Replay(b"R2".to_vec())
    );
}

/// The OTHER user claims and records first. Then both users replay, and each
/// must get its own stored response. A replay `WHERE` or a record `WHERE`
/// without `user_id` makes one of them read or overwrite the other's row.
#[tokio::test]
async fn replay_is_scoped_by_user() {
    let pool = setup("store_pg_scope_replay_user").await;
    claim_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"abc").await;
    record_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"R2").await;
    claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await;
    record_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"R1").await;

    assert_eq!(
        claim_commit(&pool, "p1", "u1", "k1", "ResolveTags", b"abc").await,
        Claimed::Replay(b"R1".to_vec())
    );
    assert_eq!(
        claim_commit(&pool, "p1", "u2", "k1", "ResolveTags", b"abc").await,
        Claimed::Replay(b"R2".to_vec())
    );
}

/// As `replay_is_scoped_by_user`, across projects.
#[tokio::test]
async fn replay_is_scoped_by_project() {
    let pool = setup("store_pg_scope_replay_project").await;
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
