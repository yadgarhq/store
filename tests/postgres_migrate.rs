//! Migrations on PostgreSQL (ADR-1638, memory M16): the same guarantees as
//! `tests/engine_migrate.rs` gives MariaDB — in order, exactly once, refusing a
//! newer or an edited ledger, serialised across replicas — over PostgreSQL's
//! ledger and advisory lock.
//!
//! No engine, no run. See `tests/common/pg.rs`.

mod common;

use common::pg::{config_and_secret, scratch, scratch_pool};
use common::{lock, migration, migrations};
use sqlx::PgPool;
use yadgar_store::migrate::{pg::apply, LockOptions, MigrationError, MigrationSet};

/// (version, name, checksum) of every ledger row, in version order.
async fn ledger(pool: &PgPool) -> Vec<(i64, String, String)> {
    sqlx::query_as(
        "SELECT version, name, checksum::text FROM yadgar_schema_migrations ORDER BY version",
    )
    .fetch_all(pool)
    .await
    .expect("ledger")
}

/// M16 criterion 2: two migrations apply in order and are recorded; a second
/// run applies none.
#[tokio::test]
async fn two_migrations_apply_in_order_are_recorded_and_apply_once() {
    let pool = scratch_pool("store_pg_mig_order").await;

    let applied = apply(&pool, &migrations(), &lock()).await.expect("apply");
    assert_eq!(applied, 2);

    // Migration 2's column exists, so 1 ran before 2.
    sqlx::query("SELECT id, label FROM thing")
        .fetch_optional(&pool)
        .await
        .expect("migration 2 ran after migration 1");

    let rows = ledger(&pool).await;
    let set = migrations();
    let expected: Vec<(i64, String, String)> = set
        .pending_after(0)
        .map(|m| (m.version as i64, m.name.clone(), m.checksum()))
        .collect();
    assert_eq!(rows, expected, "both recorded, with their checksums");

    let again = apply(&pool, &migrations(), &lock()).await.expect("again");
    assert_eq!(again, 2, "a second run applies nothing new");
    assert_eq!(ledger(&pool).await.len(), 2, "and records nothing new");
}

/// M16 criterion 3: an applied migration whose text was edited fails the next
/// run, naming that migration, as on MariaDB.
#[tokio::test]
async fn an_edited_applied_migration_is_refused_by_name() {
    let pool = scratch_pool("store_pg_mig_edited").await;
    apply(&pool, &migrations(), &lock()).await.expect("apply");

    let edited = MigrationSet::new(vec![
        migration(
            1,
            "create_thing",
            "CREATE TABLE thing (id BIGINT PRIMARY KEY)",
        ),
        migration(2, "add_label", "ALTER TABLE thing ADD COLUMN label TEXT"),
    ])
    .expect("valid");

    let err = apply(&pool, &edited, &lock())
        .await
        .expect_err("an edited migration must refuse");
    assert!(
        matches!(&err, MigrationError::ChecksumMismatch { version: 1, name, .. } if name == "create_thing"),
        "{err:?}"
    );
    assert!(err.to_string().contains("create_thing"), "{err}");
}

#[tokio::test]
async fn a_database_ahead_of_the_binary_refuses_to_boot() {
    let pool = scratch_pool("store_pg_mig_ahead").await;
    apply(&pool, &migrations(), &lock()).await.expect("apply");

    let older = MigrationSet::new(vec![migration(
        1,
        "create_thing",
        "CREATE TABLE thing (id INT PRIMARY KEY)",
    )])
    .expect("valid");
    let err = apply(&pool, &older, &lock()).await.expect_err("ahead");
    assert!(
        matches!(
            err,
            MigrationError::DatabaseAhead {
                applied: 2,
                known: 1
            }
        ),
        "{err:?}"
    );
}

/// PostgreSQL DDL is transactional, so a failed migration leaves neither its
/// earlier statements nor a ledger row — unlike MariaDB, where DDL commits.
#[tokio::test]
async fn a_failing_migration_rolls_back_whole_and_records_nothing() {
    let pool = scratch_pool("store_pg_mig_fail").await;
    let set = MigrationSet::new(vec![
        migration(1, "create_thing", "CREATE TABLE thing (id INT PRIMARY KEY)"),
        migration(
            2,
            "half_then_fail",
            "CREATE TABLE half (id INT); SELECT * FROM no_such_table;",
        ),
    ])
    .expect("valid");

    let err = apply(&pool, &set, &lock()).await.expect_err("2 fails");
    assert!(
        matches!(&err, MigrationError::Failed { version: 2, name, .. } if name == "half_then_fail"),
        "{err:?}"
    );
    let half: Option<String> = sqlx::query_scalar("SELECT to_regclass('half')::text")
        .fetch_one(&pool)
        .await
        .expect("regclass");
    assert_eq!(half, None, "the failed migration's CREATE rolled back");
    let rows = ledger(&pool).await;
    assert_eq!(rows.len(), 1, "only migration 1 is recorded: {rows:?}");
}

/// THE REPLICA RACE on PostgreSQL: two pools migrate one database at once and
/// both succeed, because the advisory lock serialises them.
#[tokio::test]
async fn concurrent_replicas_do_not_race_on_migrations() {
    let cfg = scratch("store_pg_mig_race").await;
    let (_, secret) = config_and_secret("store_pg_mig_race");
    let a = yadgar_store::pool::pg::connect(&cfg, &secret)
        .await
        .expect("a");
    let b = yadgar_store::pool::pg::connect(&cfg, &secret)
        .await
        .expect("b");

    let (ma, mb) = (migrations(), migrations());
    let (la, lb) = (lock(), lock());
    let (ra, rb) = tokio::join!(apply(&a, &ma, &la), apply(&b, &mb, &lb));
    assert_eq!(ra.expect("replica a"), 2);
    assert_eq!(rb.expect("replica b"), 2);
    assert_eq!(ledger(&a).await.len(), 2);
}

/// A lock held by another session refuses within the configured wait, naming
/// the per-database lock, rather than waiting forever (PostgreSQL's default
/// `lock_timeout` is 0, which never times out).
#[tokio::test]
async fn a_held_lock_refuses_within_the_wait_and_names_the_lock() {
    let pool = scratch_pool("store_pg_mig_held").await;
    let held = LockOptions::new(1)
        .expect("1s")
        .with_name("store_pg_mig_held_lock");

    // A first apply on a connection that never releases: hold the lock by
    // running a second apply while a session already holds the same key.
    let key_name = held.per_database_name("store_pg_mig_held");
    let mut holder = pool.acquire().await.expect("holder");
    let key: i64 = yadgar_store::migrate::pg::advisory_key(&key_name);
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut *holder)
        .await
        .expect("hold");

    let started = std::time::Instant::now();
    // Bounded: a regression that drops `lock_timeout` must fail this test, not
    // hang CI until the job's own ceiling.
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        apply(&pool, &migrations(), &held),
    )
    .await
    .expect("apply must give up within the lock wait, not hang")
    .expect_err("held elsewhere");
    let waited = started.elapsed();
    assert!(
        matches!(&err, MigrationError::LockUnavailable { name, seconds: 1 } if *name == key_name),
        "{err:?}"
    );
    assert!(
        waited >= std::time::Duration::from_millis(900) && waited.as_secs() < 10,
        "waited {waited:?}"
    );

    // Released, the same apply proceeds.
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .execute(&mut *holder)
        .await
        .expect("release");
    assert_eq!(apply(&pool, &migrations(), &held).await.expect("apply"), 2);
}

/// The advisory key is a pure function of the per-database lock name, so every
/// replica of one database computes the same key, and two databases differ.
#[test]
fn the_advisory_key_is_stable_and_per_database() {
    use yadgar_store::migrate::pg::advisory_key;
    let l = lock();
    let a = advisory_key(&l.per_database_name("memory"));
    assert_eq!(a, advisory_key(&l.per_database_name("memory")));
    assert_ne!(a, advisory_key(&l.per_database_name("wiki")));
    // Pinned: the key is the first eight bytes of SHA-256 of the name,
    // big-endian. Changing it splits replicas across a rollout.
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(b"yadgar_migrate:memory");
    let expected = i64::from_be_bytes(d[..8].try_into().unwrap());
    assert_eq!(a, expected);
}

/// One migration and its ledger row are ONE transaction: when the ledger row
/// cannot be written, the migration's own DDL rolls back with it. (Provoked by
/// a migration that writes its own version into the ledger first.)
#[tokio::test]
async fn a_migration_whose_ledger_row_fails_leaves_no_trace() {
    let pool = scratch_pool("store_pg_mig_atomic").await;
    let set = MigrationSet::new(vec![
        migration(1, "create_thing", "CREATE TABLE thing (id INT PRIMARY KEY)"),
        migration(
            2,
            "steals_its_row",
            "CREATE TABLE side (id INT); \
             INSERT INTO yadgar_schema_migrations (version, name, checksum) \
             VALUES (2, 'impostor', repeat('0', 64));",
        ),
    ])
    .expect("valid");

    apply(&pool, &set, &lock())
        .await
        .expect_err("the ledger insert for 2 conflicts");
    let side: Option<String> = sqlx::query_scalar("SELECT to_regclass('side')::text")
        .fetch_one(&pool)
        .await
        .expect("regclass");
    assert_eq!(side, None, "migration 2's DDL rolled back with its row");
    let rows = ledger(&pool).await;
    assert_eq!(rows.len(), 1, "no impostor row either: {rows:?}");
}

/// A ledger with a hole below its newest row is refused (#487), as on MariaDB.
#[tokio::test]
async fn a_ledger_with_a_hole_is_refused() {
    let pool = scratch_pool("store_pg_mig_hole").await;
    apply(&pool, &migrations(), &lock()).await.expect("apply");
    sqlx::query("DELETE FROM yadgar_schema_migrations WHERE version = 1")
        .execute(&pool)
        .await
        .expect("punch a hole");

    let err = apply(&pool, &migrations(), &lock())
        .await
        .expect_err("hole");
    assert!(
        matches!(
            &err,
            MigrationError::NotApplied {
                version: 1,
                applied: 2,
                ..
            }
        ),
        "{err:?}"
    );
}
