//! Lock contention classified once for both engines (ADR-1616, ADR-1638).
//!
//! ADR-1616 rules on MariaDB's error numbers: 1213 (deadlock) retries the
//! whole transaction up to three times and then answers UNAVAILABLE; 1205
//! (lock wait timeout) answers UNAVAILABLE at once. PostgreSQL raises SQLSTATE
//! 40P01 and 55P03 for the same two conditions. Every case below provokes the
//! real error on a real engine; a constructed error would test the
//! constructor, not the engine.
//!
//! Needs both `YADGAR_TEST_DSN` and `YADGAR_TEST_PG_DSN`.

mod common;

use std::time::Duration;

use sqlx::{Connection, MySqlConnection, PgConnection};
use yadgar_store::sqlstate::{classify, Contention, DEADLOCK_RETRIES};

async fn pg(db: &str) -> PgConnection {
    let (cfg, secret) = common::pg::config_and_secret(db);
    let options = yadgar_store::pool::pg::connect_options(&cfg, &secret).expect("options");
    PgConnection::connect_with(&options).await.expect("connect")
}

async fn pg_rows(db: &str) {
    common::pg::scratch(db).await;
    let mut c = pg(db).await;
    sqlx::raw_sql(
        "CREATE TABLE r (id INT PRIMARY KEY, v INT); INSERT INTO r VALUES (1, 0), (2, 0);",
    )
    .execute(&mut c)
    .await
    .expect("rows");
}

async fn maria(db: &str) -> MySqlConnection {
    let (cfg, secret) = common::config_and_secret(db);
    let options = yadgar_store::pool::connect_options(&cfg, &secret).expect("options");
    MySqlConnection::connect_with(&options)
        .await
        .expect("connect")
}

async fn maria_rows(db: &str) {
    common::scratch(db).await;
    let mut c = maria(db).await;
    sqlx::raw_sql(
        "CREATE TABLE r (id INT PRIMARY KEY, v INT) ENGINE=InnoDB; INSERT INTO r VALUES (1, 0), (2, 0);",
    )
    .execute(&mut c)
    .await
    .expect("rows");
}

/// Two transactions lock rows 1 and 2, then each asks for the other's row.
/// Exactly one of them is chosen as the deadlock victim; return its error.
macro_rules! deadlock {
    ($a:expr, $b:expr, $q1:expr, $q2:expr) => {{
        let mut a = $a;
        let mut b = $b;
        sqlx::query("BEGIN").execute(&mut a).await.expect("begin a");
        sqlx::query("BEGIN").execute(&mut b).await.expect("begin b");
        sqlx::query($q1).execute(&mut a).await.expect("a locks 1");
        sqlx::query($q2).execute(&mut b).await.expect("b locks 2");
        let (ra, rb) = tokio::join!(
            async {
                let r = sqlx::query($q2).execute(&mut a).await;
                if r.is_err() {
                    let _ = sqlx::query("ROLLBACK").execute(&mut a).await;
                }
                r
            },
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let r = sqlx::query($q1).execute(&mut b).await;
                if r.is_err() {
                    let _ = sqlx::query("ROLLBACK").execute(&mut b).await;
                }
                r
            }
        );
        match (ra, rb) {
            (Err(e), Ok(_)) | (Ok(_), Err(e)) => e,
            other => panic!("expected exactly one deadlock victim: {other:?}"),
        }
    }};
}

/// M16 criterion 4, first half: 40P01 is the class ADR-1616 gives 1213.
#[tokio::test]
async fn postgres_40p01_is_a_deadlock_as_mariadb_1213_is() {
    pg_rows("store_pg_sqlstate_dl").await;
    let e = deadlock!(
        pg("store_pg_sqlstate_dl").await,
        pg("store_pg_sqlstate_dl").await,
        "UPDATE r SET v = v + 1 WHERE id = 1",
        "UPDATE r SET v = v + 1 WHERE id = 2"
    );
    assert_eq!(
        e.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("40P01"),
        "{e}"
    );
    assert_eq!(classify(&e), Some(Contention::Deadlock), "{e}");
}

#[tokio::test]
async fn mariadb_1213_is_a_deadlock() {
    maria_rows("store_my_sqlstate_dl").await;
    let e = deadlock!(
        maria("store_my_sqlstate_dl").await,
        maria("store_my_sqlstate_dl").await,
        "UPDATE r SET v = v + 1 WHERE id = 1",
        "UPDATE r SET v = v + 1 WHERE id = 2"
    );
    let number = e
        .as_database_error()
        .and_then(|d| d.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
        .map(|d| d.number());
    assert_eq!(number, Some(1213), "{e}");
    assert_eq!(classify(&e), Some(Contention::Deadlock), "{e}");
}

/// M16 criterion 4, second half: 55P03 is the class ADR-1616 gives 1205.
#[tokio::test]
async fn postgres_55p03_is_a_lock_timeout_as_mariadb_1205_is() {
    pg_rows("store_pg_sqlstate_lt").await;
    let mut holder = pg("store_pg_sqlstate_lt").await;
    let mut waiter = pg("store_pg_sqlstate_lt").await;
    sqlx::query("BEGIN")
        .execute(&mut holder)
        .await
        .expect("begin");
    sqlx::query("UPDATE r SET v = 1 WHERE id = 1")
        .execute(&mut holder)
        .await
        .expect("hold row 1");
    sqlx::query("SET lock_timeout = '300ms'")
        .execute(&mut waiter)
        .await
        .expect("lock_timeout");
    let e = sqlx::query("UPDATE r SET v = 2 WHERE id = 1")
        .execute(&mut waiter)
        .await
        .expect_err("times out");
    assert_eq!(
        e.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("55P03"),
        "{e}"
    );
    assert_eq!(classify(&e), Some(Contention::LockTimeout), "{e}");
}

#[tokio::test]
async fn mariadb_1205_is_a_lock_timeout() {
    maria_rows("store_my_sqlstate_lt").await;
    let mut holder = maria("store_my_sqlstate_lt").await;
    let mut waiter = maria("store_my_sqlstate_lt").await;
    sqlx::query("BEGIN")
        .execute(&mut holder)
        .await
        .expect("begin");
    sqlx::query("UPDATE r SET v = 1 WHERE id = 1")
        .execute(&mut holder)
        .await
        .expect("hold row 1");
    sqlx::query("SET SESSION innodb_lock_wait_timeout = 1")
        .execute(&mut waiter)
        .await
        .expect("wait timeout");
    let e = sqlx::query("UPDATE r SET v = 2 WHERE id = 1")
        .execute(&mut waiter)
        .await
        .expect_err("times out");
    let number = e
        .as_database_error()
        .and_then(|d| d.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
        .map(|d| d.number());
    assert_eq!(number, Some(1205), "{e}");
    assert_eq!(classify(&e), Some(Contention::LockTimeout), "{e}");
}

/// Everything else is no contention: a unique violation on either engine, and
/// an error that never reached an engine.
#[tokio::test]
async fn other_errors_are_not_contention() {
    pg_rows("store_pg_sqlstate_other").await;
    let mut p = pg("store_pg_sqlstate_other").await;
    let e = sqlx::query("INSERT INTO r VALUES (1, 0)")
        .execute(&mut p)
        .await
        .expect_err("duplicate");
    assert_eq!(classify(&e), None, "{e}");

    maria_rows("store_my_sqlstate_other").await;
    let mut m = maria("store_my_sqlstate_other").await;
    let e = sqlx::query("INSERT INTO r VALUES (1, 0)")
        .execute(&mut m)
        .await
        .expect_err("duplicate");
    assert_eq!(classify(&e), None, "{e}");

    assert_eq!(classify(&sqlx::Error::RowNotFound), None);
}

/// ADR-1616's two rules, stated where the class is: a deadlock retries the
/// whole transaction three times, a lock timeout never.
#[test]
fn the_retry_budget_is_adr_1616s() {
    assert_eq!(DEADLOCK_RETRIES, 3);
    assert_eq!(Contention::Deadlock.retries(), 3);
    assert_eq!(Contention::LockTimeout.retries(), 0);
}

/// MariaDB 1020 (`ER_CHECKREAD`, "Record has changed since last read") is the
/// lost race of a snapshot-isolated transaction: it read a row, another
/// transaction changed the row and committed, and the first one then locked
/// the row. ADR-1616 rules the retry of 1213; 1020 is the same kind of loss —
/// the whole transaction runs again and the second run reads the new row — so
/// it joins the 1213 arm, not the 1205 arm (yaadgaar 1430).
#[tokio::test]
async fn mariadb_1020_is_a_deadlock_class_conflict() {
    maria_rows("store_my_sqlstate_snap").await;
    let mut a = maria("store_my_sqlstate_snap").await;
    let mut b = maria("store_my_sqlstate_snap").await;
    sqlx::query("SET SESSION innodb_snapshot_isolation = ON")
        .execute(&mut a)
        .await
        .expect("snapshot isolation");
    sqlx::query("BEGIN").execute(&mut a).await.expect("begin");
    sqlx::query("SELECT v FROM r WHERE id = 1")
        .fetch_one(&mut a)
        .await
        .expect("a reads row 1: the snapshot starts here");
    sqlx::query("UPDATE r SET v = 1 WHERE id = 1")
        .execute(&mut b)
        .await
        .expect("b changes row 1 and commits");
    let e = sqlx::query("SELECT v FROM r WHERE id = 1 FOR UPDATE")
        .fetch_one(&mut a)
        .await
        .expect_err("a locks a row that changed after its snapshot");
    let number = e
        .as_database_error()
        .and_then(|d| d.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
        .map(|d| d.number());
    assert_eq!(number, Some(1020), "{e}");
    assert_eq!(classify(&e), Some(Contention::Deadlock), "{e}");
    assert_eq!(
        classify(&e).map(Contention::retries),
        Some(DEADLOCK_RETRIES),
        "{e}"
    );
}
