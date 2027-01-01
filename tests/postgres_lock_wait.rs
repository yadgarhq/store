//! The write session's `lock_timeout` (loop ruling D7, yaadgaar #729 and
//! #1167): `pool::pg::set_local_lock_timeout` sets it as the first statement
//! of a write transaction, so a write blocked on a row lock fails with
//! `55P03`, which `sqlstate::classify` maps to [`Contention::LockTimeout`]
//! (ADR-1616: UNAVAILABLE, no retry), instead of waiting until the caller's
//! deadline drops the request.
//!
//! The engine-backed tests need `YADGAR_TEST_PG_DSN`. See `tests/common/pg.rs`.

mod common;

use std::time::Duration;

use common::pg::scratch_pool;
use sqlx::{Acquire, PgConnection};
use yadgar_store::pool::pg::{
    lock_wait, relock, relock_wait, set_local_lock_timeout, RelockError, LOCK_WAIT_FLOOR,
    LOCK_WAIT_LIMIT,
};
use yadgar_store::sqlstate::{classify, Contention};

async fn shown(conn: &mut PgConnection) -> String {
    sqlx::query_scalar("SHOW lock_timeout")
        .fetch_one(conn)
        .await
        .expect("show lock_timeout")
}

#[test]
fn the_floor_is_one_millisecond_and_the_limit_is_postgresql_int4() {
    assert_eq!(LOCK_WAIT_FLOOR, Duration::from_millis(1));
    assert_eq!(LOCK_WAIT_LIMIT, Duration::from_millis(2_147_483_647));
}

#[test]
fn a_bound_inside_the_range_is_the_wait() {
    assert_eq!(
        lock_wait(Duration::from_millis(4_750)),
        Duration::from_millis(4_750)
    );
}

#[test]
fn a_spent_bound_waits_the_floor_never_zero() {
    // `lock_timeout = 0` DISABLES the timeout: the opposite of a spent deadline.
    assert_eq!(lock_wait(Duration::ZERO), LOCK_WAIT_FLOOR);
    assert_eq!(lock_wait(Duration::from_micros(500)), LOCK_WAIT_FLOOR);
}

/// ADR-1919 (3), yaadgaar #1518: a re-arm with nothing left refuses, where
/// [`lock_wait`] would wait the floor. A spent deadline is the caller's
/// DEADLINE_EXCEEDED, not a 1 ms lock wait that answers UNAVAILABLE.
#[test]
fn a_relock_with_a_spent_bound_is_refused_not_floored() {
    assert!(matches!(
        relock_wait(Duration::ZERO),
        Err(RelockError::Spent)
    ));
}

#[test]
fn a_relock_with_time_left_waits_what_lock_wait_gives() {
    assert_eq!(
        relock_wait(Duration::from_millis(750)).expect("time left"),
        Duration::from_millis(750)
    );
    // Under a millisecond but not zero: the caller has time left, so the
    // floor applies, as for the first wait.
    assert_eq!(
        relock_wait(Duration::from_micros(500)).expect("time left"),
        LOCK_WAIT_FLOOR
    );
}

#[test]
fn a_bound_past_the_int4_limit_waits_the_limit() {
    assert_eq!(
        lock_wait(Duration::from_secs(u32::MAX.into())),
        LOCK_WAIT_LIMIT
    );
    assert_eq!(lock_wait(LOCK_WAIT_LIMIT), LOCK_WAIT_LIMIT);
}

/// The value is set inside the transaction and ends with it: the pooled
/// connection carries nothing to its next user.
#[tokio::test]
async fn the_write_session_sets_lock_timeout_and_it_ends_with_the_transaction() {
    let pool = scratch_pool("store_pg_lock_wait_set").await;
    let mut conn = pool.acquire().await.expect("acquire");
    let before = shown(&mut conn).await;

    let mut tx = conn.begin().await.expect("begin");
    let set = set_local_lock_timeout(&mut tx, Duration::from_millis(250))
        .await
        .expect("set");
    assert_eq!(set, Duration::from_millis(250));
    assert_eq!(shown(&mut tx).await, "250ms");
    tx.commit().await.expect("commit");

    assert_eq!(shown(&mut conn).await, before);
}

/// The clamp reaches the server: zero becomes 1 ms, not "no timeout", and the
/// largest value the server takes is accepted.
#[tokio::test]
async fn the_server_receives_the_clamped_value() {
    let pool = scratch_pool("store_pg_lock_wait_clamp").await;
    let mut conn = pool.acquire().await.expect("acquire");

    let mut tx = conn.begin().await.expect("begin");
    let set = set_local_lock_timeout(&mut tx, Duration::ZERO)
        .await
        .expect("set zero");
    assert_eq!(set, LOCK_WAIT_FLOOR);
    assert_eq!(shown(&mut tx).await, "1ms");
    tx.rollback().await.expect("rollback");

    let mut tx = conn.begin().await.expect("begin");
    set_local_lock_timeout(&mut tx, Duration::from_secs(u32::MAX.into()))
        .await
        .expect("set huge");
    assert_eq!(shown(&mut tx).await, "2147483647ms");
    tx.rollback().await.expect("rollback");
}

/// A write blocked on a row lock fails with 55P03 inside its `lock_timeout`,
/// and `classify` maps it to the no-retry arm.
#[tokio::test]
async fn a_write_blocked_on_a_row_lock_gets_the_55p03_arm() {
    let pool = scratch_pool("store_pg_lock_wait_blocked").await;
    sqlx::raw_sql("CREATE TABLE r (id INT PRIMARY KEY, v INT); INSERT INTO r VALUES (1, 0);")
        .execute(&pool)
        .await
        .expect("ddl");

    let mut holder = pool.acquire().await.expect("acquire holder");
    let mut held = holder.begin().await.expect("begin holder");
    sqlx::query("SELECT v FROM r WHERE id = 1 FOR UPDATE")
        .execute(&mut *held)
        .await
        .expect("hold the row");

    let mut writer = pool.acquire().await.expect("acquire writer");
    let mut tx = writer.begin().await.expect("begin writer");
    set_local_lock_timeout(&mut tx, Duration::from_millis(100))
        .await
        .expect("set");
    // Without the lock_timeout this UPDATE waits for the holder forever; the
    // outer timeout turns that into a failure rather than a hung suite.
    let blocked = tokio::time::timeout(
        Duration::from_secs(10),
        sqlx::query("UPDATE r SET v = 1 WHERE id = 1").execute(&mut *tx),
    )
    .await
    .expect("the write must fail inside its lock_timeout, not wait for the holder");
    let err = blocked.expect_err("a blocked write fails");
    assert_eq!(
        err.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("55P03"),
        "{err}"
    );
    assert_eq!(classify(&err), Some(Contention::LockTimeout));

    drop(tx);
    held.rollback().await.expect("release");
}

/// A re-arm inside the transaction replaces the first bound; a spent bound
/// sends nothing and leaves the first bound in place.
#[tokio::test]
async fn relock_re_arms_the_timeout_and_a_spent_bound_sends_nothing() {
    let pool = scratch_pool("store_pg_lock_wait_relock").await;
    let mut conn = pool.acquire().await.expect("acquire");
    let mut tx = conn.begin().await.expect("begin");
    set_local_lock_timeout(&mut tx, Duration::from_millis(900))
        .await
        .expect("first bound");
    let set = relock(&mut tx, Duration::from_millis(300))
        .await
        .expect("re-arm");
    assert_eq!(set, Duration::from_millis(300));
    assert_eq!(shown(&mut tx).await, "300ms");
    assert!(matches!(
        relock(&mut tx, Duration::ZERO).await,
        Err(RelockError::Spent)
    ));
    assert_eq!(shown(&mut tx).await, "300ms");
    tx.rollback().await.expect("rollback");
}
