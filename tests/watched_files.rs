//! THE READ SET THIS CRATE OWNS (ADR-0523, yaadgaar 274 option C).
//!
//! A `-db` service reads two files at boot inside this crate, not in its own
//! `src/`: the credential `CredentialSource::SecretFile` resolves, and the
//! authority sqlx loads from `PoolConfig::ssl_ca` (`PgPoolConfig::ssl_root_cert`
//! on the PostgreSQL path). Each type returns exactly those paths from
//! `watched_files()`, and the consumer folds them into its watch set with
//! `yadgar_lifecycle::rotate::Inputs::also` — the `yadgar_cache::ValkeyConfig`
//! shape. These tests hold the crate to that: a path the type reads and does not
//! report is a file rotation would never notice.

use std::path::{Path, PathBuf};
use std::time::Duration;

use yadgar_store::credentials::{CredentialError, CredentialSource};
use yadgar_store::pool::pg::{PgPoolConfig, PgSslMode};
use yadgar_store::pool::{MySqlSslMode, PoolConfig};

fn pool(ssl_ca: Option<PathBuf>) -> PoolConfig {
    PoolConfig {
        host: "mariadb".into(),
        port: 3306,
        database: "task".into(),
        username: "task".into(),
        max_connections: 10,
        replicas: 2,
        engine_max_connections: 151,
        operator_reserve: 5,
        acquire_timeout: Duration::from_secs(7),
        idle_timeout: Duration::from_secs(120),
        max_lifetime: Duration::from_secs(900),
        ssl_mode: MySqlSslMode::VerifyIdentity,
        ssl_ca,
    }
}

fn pg_pool(ssl_root_cert: Option<PathBuf>) -> PgPoolConfig {
    PgPoolConfig {
        host: "memory-db-pg".into(),
        port: 5432,
        database: "memory".into(),
        username: "memory".into(),
        max_connections: 4,
        replicas: 2,
        engine_max_connections: 100,
        operator_reserve: 5,
        acquire_timeout: Duration::from_secs(7),
        idle_timeout: Duration::from_secs(120),
        max_lifetime: Duration::from_secs(900),
        ssl_mode: PgSslMode::VerifyFull,
        ssl_root_cert,
    }
}

#[test]
fn a_secret_file_reports_the_file_it_reads() {
    let path = PathBuf::from("/var/run/secrets/db/password");
    let source = CredentialSource::SecretFile(path.clone());
    assert_eq!(source.watched_files(), vec![path.as_path()]);
}

/// The path reported is the path `resolve` actually opens, not a copy that
/// could drift from it: a missing file is refused naming the same path.
#[test]
fn the_reported_file_is_the_one_resolve_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absent");
    let source = CredentialSource::SecretFile(path.clone());
    match source.resolve() {
        Err(CredentialError::Unreadable { path: read, .. }) => {
            assert_eq!(source.watched_files(), vec![read.as_path()]);
        }
        other => panic!("expected Unreadable, got {other:?}"),
    }
}

#[test]
fn a_pool_with_a_ca_reports_the_ca() {
    let ca = PathBuf::from("/etc/yadgar/db-ca/ca.crt");
    let config = pool(Some(ca.clone()));
    assert_eq!(config.watched_files(), vec![ca.as_path()]);
}

/// sqlx reads no file when `ssl_ca` is unset, so there is nothing to watch.
#[test]
fn a_pool_without_a_ca_reports_nothing() {
    assert_eq!(pool(None).watched_files(), Vec::<&Path>::new());
}

#[test]
fn a_postgres_pool_with_a_root_cert_reports_it() {
    let ca = PathBuf::from("/etc/yadgar/db-ca/root.crt");
    let config = pg_pool(Some(ca.clone()));
    assert_eq!(config.watched_files(), vec![ca.as_path()]);
}

#[test]
fn a_postgres_pool_without_a_root_cert_reports_nothing() {
    assert_eq!(pg_pool(None).watched_files(), Vec::<&Path>::new());
}
