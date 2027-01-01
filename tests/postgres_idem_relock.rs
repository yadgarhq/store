//! ADR-1919 (3), yaadgaar #1518: the caller's deadline bounds BOTH lock waits
//! a keyed claim can make on PostgreSQL, not each on its own.
//!
//! `idem::pg::claim` runs `INSERT ... ON CONFLICT DO NOTHING`, which waits on
//! another session's uncommitted insert of the same key. When that session
//! commits, the replay runs `SELECT ... FOR UPDATE` on the row: a second lock
//! wait. PostgreSQL applies `lock_timeout` to each wait separately, so the
//! bound the caller set at `BEGIN` covers the first wait only.
//! [`claim_within`] re-arms `lock_timeout` from what is left of the caller's
//! deadline before the second wait, with [`yadgar_store::pool::pg::relock`],
//! and answers [`ClaimWithinError::DeadlineSpent`] when nothing is left.
//!
//! The timeline is the one the task states: the deadline is 3 s; one session
//! holds an uncommitted insert of the key and commits it at 2 s; a second
//! session takes the committed row FOR UPDATE after that commit and holds it
//! until 4 s. The replay must answer by the deadline, with the engine's lock
//! timeout (`55P03`, [`Contention::LockTimeout`]).
//!
//! The second holder must own the row before the replay asks for it, or the
//! test proves nothing. So the re-arm closure, which `claim_within` calls
//! after the INSERT and before the replay, first waits until the second
//! holder reports the row taken. That wait costs deadline time, and the
//! closure computes the bound after it, as a real caller's would.
//!
//! No engine, no run. See `tests/common/pg.rs`.

mod common;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use sqlx::{Connection, PgConnection, PgPool};
use yadgar_store::idem::pg::{claim_within, ClaimWithinError};
use yadgar_store::idem::{Claim, ClaimTable, Claimed, IdemError};
use yadgar_store::pool::pg::set_local_lock_timeout;
use yadgar_store::sqlstate::{classify, Contention};

const DDL: &str = "CREATE TABLE claim_write (
  project_id          TEXT        NOT NULL,
  user_id             TEXT        NOT NULL,
  idem_key            TEXT        NOT NULL,
  rpc                 TEXT        NOT NULL,
  response            BYTEA       NOT NULL,
  request_fingerprint BYTEA       NULL,
  caller_fingerprint  BYTEA       NULL,
  created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (project_id, user_id, idem_key)
)";

/// The caller's whole budget.
const CALLER: Duration = Duration::from_secs(3);
/// When the inserting session commits: the replay then has 1 s left.
const INSERT_COMMITTED: Duration = Duration::from_secs(2);
/// When the row holder lets go: 1 s past the caller's deadline.
const ROW_RELEASED: Duration = Duration::from_secs(4);
/// What the ADR-1021 margin stands for here: the caller stops waiting this
/// long before its deadline (`yadgar_dial::Deadline::bound` in a -db).
const MARGIN: Duration = Duration::from_millis(100);
/// The ceiling a -db passes as `Deadline::bound`'s cap (its acquire timeout).
const CEILING: Duration = Duration::from_secs(25);
/// What the outer timer allows before the test calls the claim hung.
const HUNG: Duration = Duration::from_secs(8);

async fn pool_with_table(db: &str) -> PgPool {
    let pool = common::pg::scratch_pool(db).await;
    // AUDIT: DDL is a literal constant of this test, not input.
    sqlx::raw_sql(sqlx::AssertSqlSafe(DDL.to_string()))
        .execute(&pool)
        .await
        .expect("create claim_write");
    pool
}

fn table() -> ClaimTable {
    ClaimTable::new("claim_write").expect("table")
}

fn c(key: &str) -> Claim<'_> {
    Claim {
        project_id: "p1",
        user_id: "u1",
        key,
        rpc: "UpdateMemory",
        caller: None,
    }
}

/// Another session on `db`, inside a transaction.
async fn session(db: &str) -> PgConnection {
    let url = common::pg::dsn();
    let (base, _) = url.rsplit_once('/').expect("the DSN names a database");
    let dsn = format!("{base}/{db}");
    let mut conn = PgConnection::connect(&dsn).await.expect("connect");
    sqlx::raw_sql("BEGIN")
        .execute(&mut conn)
        .await
        .expect("begin");
    conn
}

/// What a -db's `Deadline::bound(ceiling)` computes: min(ceiling, remaining
/// less the margin), zero once the margin is reached.
fn bound(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .saturating_sub(MARGIN)
        .min(CEILING)
}

/// The two-lock timeline: the replay answers by the caller's deadline, after
/// the first holder committed, with the engine's lock timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_replay_waiting_on_two_locks_answers_by_the_deadline() {
    const DB: &str = "store_pg_idem_relock_two_waits";
    let pool = pool_with_table(DB).await;
    let start = Instant::now();
    let deadline = start + CALLER;

    // Session A: an uncommitted insert of the key, committed at 2 s.
    let (inserted_tx, inserted) = tokio::sync::oneshot::channel();
    let inserter = tokio::spawn(async move {
        let mut a = session(DB).await;
        sqlx::query(
            "INSERT INTO claim_write (project_id, user_id, idem_key, rpc, response, \
             request_fingerprint) VALUES ('p1', 'u1', 'k-relock', 'UpdateMemory', 'R1'::bytea, \
             $1)",
        )
        .bind(&yadgar_store::idem::fingerprint(b"f1")[..])
        .execute(&mut a)
        .await
        .expect("hold the uncommitted insert");
        inserted_tx.send(()).expect("inserted");
        tokio::time::sleep_until((start + INSERT_COMMITTED).into()).await;
        sqlx::raw_sql("COMMIT")
            .execute(&mut a)
            .await
            .expect("commit the insert");
    });
    inserted.await.expect("insert held");

    // Session B: the committed row FOR UPDATE, taken after A's commit and
    // held until 4 s. It reports the row taken on `taken`.
    let (taken_tx, taken) = mpsc::channel::<()>();
    let holder = tokio::spawn(async move {
        let mut b = session(DB).await;
        tokio::time::sleep_until((start + INSERT_COMMITTED).into()).await;
        loop {
            let got: Option<i32> = sqlx::query_scalar(
                "SELECT 1 FROM claim_write WHERE idem_key = 'k-relock' FOR UPDATE",
            )
            .fetch_optional(&mut b)
            .await
            .expect("lock the row");
            if got.is_some() {
                break;
            }
            // A's commit not visible yet: ask again.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        taken_tx.send(()).expect("taken");
        tokio::time::sleep_until((start + ROW_RELEASED).into()).await;
        sqlx::raw_sql("ROLLBACK")
            .execute(&mut b)
            .await
            .expect("release the row");
    });

    let mut tx = pool.begin().await.expect("begin");
    set_local_lock_timeout(&mut tx, bound(deadline))
        .await
        .expect("the first bound");
    let answer = tokio::time::timeout(
        HUNG,
        claim_within(&mut tx, &table(), &c("k-relock"), b"f1", || {
            // Called after the INSERT and before the replay: hold the replay
            // until B owns the row, so the second wait is real.
            taken
                .recv_timeout(Duration::from_secs(5))
                .expect("B took the row");
            bound(deadline)
        }),
    )
    .await
    .expect("the claim waited on the locks until the test gave up");
    let took = start.elapsed();
    drop(tx);

    assert!(
        took < CALLER,
        "the replay answered {took:?} after the start, past the caller's {CALLER:?} \
         deadline: {answer:?}"
    );
    assert!(
        took > INSERT_COMMITTED,
        "the replay answered before the insert committed, so it never waited twice: {took:?}"
    );
    match answer {
        Err(ClaimWithinError::Idem(IdemError::Database(e))) => {
            assert_eq!(classify(&e), Some(Contention::LockTimeout), "{e}");
        }
        other => panic!("expected the engine's lock timeout, got {other:?}"),
    }
    inserter.await.expect("inserter");
    holder.await.expect("holder");
}

/// A bound with nothing left answers DeadlineSpent before the replay, at
/// once, even though another session holds the row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spent_deadline_before_the_replay_answers_deadline_spent_at_once() {
    const DB: &str = "store_pg_idem_relock_spent";
    let pool = pool_with_table(DB).await;
    sqlx::query(
        "INSERT INTO claim_write (project_id, user_id, idem_key, rpc, response) \
         VALUES ('p1', 'u1', 'k-spent', 'UpdateMemory', 'R1'::bytea)",
    )
    .execute(&pool)
    .await
    .expect("a stored claim");
    let mut b = session(DB).await;
    sqlx::query("SELECT 1 FROM claim_write WHERE idem_key = 'k-spent' FOR UPDATE")
        .execute(&mut b)
        .await
        .expect("hold the row");

    let mut tx = pool.begin().await.expect("begin");
    set_local_lock_timeout(&mut tx, Duration::from_secs(5))
        .await
        .expect("the first bound");
    let start = Instant::now();
    let answer = tokio::time::timeout(
        HUNG,
        claim_within(&mut tx, &table(), &c("k-spent"), b"f1", || Duration::ZERO),
    )
    .await
    .expect("a spent deadline must not wait");
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    assert!(
        matches!(answer, Err(ClaimWithinError::DeadlineSpent)),
        "{answer:?}"
    );
    drop(tx);
    sqlx::raw_sql("ROLLBACK")
        .execute(&mut b)
        .await
        .expect("release");
}

/// A fresh claim makes one lock wait at most, so the re-arm is never asked
/// for; a replay with time left decides as `claim` does.
#[tokio::test]
async fn a_fresh_claim_never_re_arms_and_a_replay_with_time_left_replays() {
    let pool = pool_with_table("store_pg_idem_relock_fresh").await;
    let mut tx = pool.begin().await.expect("begin");
    let out = claim_within(&mut tx, &table(), &c("k-fresh"), b"f1", || {
        panic!("a fresh claim has no second lock wait")
    })
    .await
    .expect("fresh");
    assert_eq!(out, Claimed::Fresh);
    yadgar_store::idem::pg::record(&mut tx, &table(), &c("k-fresh"), b"R1")
        .await
        .expect("record");
    tx.commit().await.expect("commit");

    let mut tx = pool.begin().await.expect("begin");
    let out = claim_within(&mut tx, &table(), &c("k-fresh"), b"f1", || {
        Duration::from_secs(1)
    })
    .await
    .expect("replay");
    assert_eq!(out, Claimed::Replay(b"R1".to_vec()));
    tx.rollback().await.expect("rollback");
}
