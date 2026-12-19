//! AC9: a concurrent second claim of the same key waits for the first
//! transaction, then replays its committed response or, after a rollback,
//! becomes the fresh claim.

mod common;

use std::time::Duration;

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
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4";

async fn pool_with_table(db: &str) -> MySqlPool {
    let pool = common::scratch_pool(db).await;
    // AUDIT: DDL is a literal in this test, not input.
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

/// Claim `(project, "u1", key)` with `payload` under `rpc` on a fresh
/// transaction of its own, then commit. Returns the claim outcome.
async fn claim_and_commit(
    pool: MySqlPool,
    project: String,
    key: String,
    rpc: String,
    payload: Vec<u8>,
) -> Result<yadgar_store::idem::Claimed, yadgar_store::idem::IdemError> {
    use yadgar_store::idem::{claim, Claim, ClaimTable};
    let table = ClaimTable::new("claim_write").expect("table");
    let mut tx = pool.begin().await.expect("begin B");
    let spec = Claim {
        project_id: &project,
        user_id: "u1",
        key: &key,
        rpc: &rpc,
        caller: None,
    };
    let out = claim(&mut tx, &table, &spec, &payload).await?;
    tx.commit().await.expect("commit B");
    Ok(out)
}

/// Run the waits-then-replays scenario for one set of literals.
async fn waits_then_replays(
    db: &str,
    project: &str,
    key: &str,
    rpc: &str,
    payload: &[u8],
    resp: &[u8],
) {
    use yadgar_store::idem::{claim, record, Claim, ClaimTable, Claimed};
    let pool = pool_with_table(db).await;
    let table = ClaimTable::new("claim_write").expect("table");
    let spec = Claim {
        project_id: project,
        user_id: "u1",
        key,
        rpc,
        caller: None,
    };

    let mut a = pool.begin().await.expect("begin A");
    assert_eq!(
        claim(&mut a, &table, &spec, payload)
            .await
            .expect("claim A"),
        Claimed::Fresh
    );

    let mut b = tokio::spawn(claim_and_commit(
        pool.clone(),
        project.to_string(),
        key.to_string(),
        rpc.to_string(),
        payload.to_vec(),
    ));

    // AC9: B has not returned at 300 ms while A is uncommitted.
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut b)
            .await
            .is_err(),
        "B returned while A's claim was uncommitted"
    );

    record(&mut a, &table, &spec, resp).await.expect("record A");
    a.commit().await.expect("commit A");

    // AC9: B then returns Replay of the committed response within 10 s.
    let out = tokio::time::timeout(Duration::from_secs(10), b)
        .await
        .expect("B returned within 10 s")
        .expect("B task")
        .expect("B claim");
    assert_eq!(out, Claimed::Replay(resp.to_vec()));
    assert_eq!(rows(&pool).await, 1);
}

/// Run the waits-then-fresh-after-rollback scenario for one set of literals.
async fn waits_then_fresh(db: &str, project: &str, key: &str, rpc: &str, payload: &[u8]) {
    use yadgar_store::idem::{claim, Claim, ClaimTable, Claimed};
    let pool = pool_with_table(db).await;
    let table = ClaimTable::new("claim_write").expect("table");
    let spec = Claim {
        project_id: project,
        user_id: "u1",
        key,
        rpc,
        caller: None,
    };

    let mut a = pool.begin().await.expect("begin A");
    assert_eq!(
        claim(&mut a, &table, &spec, payload)
            .await
            .expect("claim A"),
        Claimed::Fresh
    );

    let mut b = tokio::spawn(claim_and_commit(
        pool.clone(),
        project.to_string(),
        key.to_string(),
        rpc.to_string(),
        payload.to_vec(),
    ));

    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut b)
            .await
            .is_err(),
        "B returned while A's claim was uncommitted"
    );

    a.rollback().await.expect("rollback A");

    // AC9: B returns Fresh once A rolled back, and its commit leaves one row.
    let out = tokio::time::timeout(Duration::from_secs(10), b)
        .await
        .expect("B returned within 10 s")
        .expect("B task")
        .expect("B claim");
    assert_eq!(out, Claimed::Fresh);
    assert_eq!(rows(&pool).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac9_second_claim_waits_then_replays_committed_response() {
    // AC9: A holds "k1"/abc/ResolveTags; B waits; A records R1 and commits.
    waits_then_replays(
        "store_idem_conc_1",
        "p1",
        "k1",
        "ResolveTags",
        b"abc",
        b"R1",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac9_triangulation_other_key_payload_rpc_replays() {
    // AC9: same behaviour for a different project, key, rpc, payload, response.
    waits_then_replays("store_idem_conc_2", "p2", "k9", "PromoteTag", b"abd", b"R2").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac9_second_claim_waits_then_fresh_after_rollback() {
    // AC9: A rolls back; B returns Fresh and one row exists after B commits.
    waits_then_fresh("store_idem_conc_3", "p1", "k1", "ResolveTags", b"abc").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac9_triangulation_other_key_payload_rpc_fresh_after_rollback() {
    // AC9: same rollback behaviour for different literals.
    waits_then_fresh("store_idem_conc_4", "p2", "k9", "PromoteTag", b"abd").await;
}

/// B sets its read snapshot BEFORE A claims and commits; B's later claim must
/// still see A's committed row (a locking read), not its stale snapshot.
async fn snapshot_then_replays(
    db: &str,
    project: &str,
    key: &str,
    rpc: &str,
    payload: &[u8],
    resp: &[u8],
) {
    use yadgar_store::idem::{claim, record, Claim, ClaimTable, Claimed};
    let pool = pool_with_table(db).await;
    let table = ClaimTable::new("claim_write").expect("table");
    let spec = Claim {
        project_id: project,
        user_id: "u1",
        key,
        rpc,
        caller: None,
    };

    // B fixes its snapshot with a plain consistent read; the table is empty.
    let mut b = pool.begin().await.expect("begin B");
    let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM claim_write")
        .fetch_one(&mut *b)
        .await
        .expect("B snapshot read");
    assert_eq!(seen, 0);

    // A claims, records and commits on another connection.
    let mut a = pool.begin().await.expect("begin A");
    assert_eq!(
        claim(&mut a, &table, &spec, payload)
            .await
            .expect("claim A"),
        Claimed::Fresh
    );
    record(&mut a, &table, &spec, resp).await.expect("record A");
    a.commit().await.expect("commit A");

    // AC9: B's claim of the same key returns Replay of A's committed response.
    let out = claim(&mut b, &table, &spec, payload).await;
    assert_eq!(out.expect("B claim"), Claimed::Replay(resp.to_vec()));
    b.commit().await.expect("commit B");
    assert_eq!(rows(&pool).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac9_claim_after_earlier_snapshot_sees_committed_row() {
    // AC9: B's snapshot predates A's commit; B still replays R1.
    snapshot_then_replays(
        "store_idem_conc_5",
        "p1",
        "k1",
        "ResolveTags",
        b"abc",
        b"R1",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac9_triangulation_earlier_snapshot_other_literals() {
    // AC9: same snapshot behaviour for different literals.
    snapshot_then_replays("store_idem_conc_6", "p2", "k9", "PromoteTag", b"abd", b"R2").await;
}
