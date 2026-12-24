//! The PostgreSQL half of the shared engine setup (ADR-1638, memory M16).
//!
//! Same rule as the MariaDB half: **no engine, no run**. The PostgreSQL DSN is
//! its own variable, `YADGAR_TEST_PG_DSN`, beside `YADGAR_TEST_DSN`, so one CI
//! run proves both engines (yadgarhq/actions v1.73.0).

use sqlx::{Connection, PgConnection, PgPool};
use yadgar_store::credentials::Secret;
use yadgar_store::pool::pg::{PgPoolConfig, PgSslMode};

pub fn dsn() -> String {
    let Ok(value) = std::env::var("YADGAR_TEST_PG_DSN") else {
        panic!(
            "YADGAR_TEST_PG_DSN is unset. These tests assert what a real \
             PostgreSQL 17 does; running them without one reports success \
             while proving nothing. Start one with \
             `podman run -d --rm -e POSTGRES_PASSWORD=ci -e POSTGRES_DB=ci \
             -p 127.0.0.1:5432:5432 postgres:17` and set \
             YADGAR_TEST_PG_DSN=postgres://postgres:ci@127.0.0.1:5432/ci"
        )
    };
    value
}

/// Parse the test DSN into a config plus its secret, so the pool constructor is
/// exercised through the same path a service uses.
pub fn config_and_secret(db: &str) -> (PgPoolConfig, Secret) {
    let url = dsn();
    let rest = url
        .trim_start_matches("postgres://")
        .trim_start_matches("postgresql://");
    let (creds, hostpart) = rest.split_once('@').expect("dsn needs user:pass@host");
    let (user, pass) = creds.split_once(':').expect("dsn needs a password");
    let hostport = hostpart.split('/').next().unwrap();
    let (host, port) = hostport.split_once(':').expect("dsn needs a port");

    (
        PgPoolConfig {
            host: host.to_string(),
            port: port.parse().expect("port"),
            database: db.to_string(),
            username: user.to_string(),
            max_connections: 4,
            replicas: 2,
            engine_max_connections: 100,
            operator_reserve: 5,
            acquire_timeout: std::time::Duration::from_secs(25),
            idle_timeout: std::time::Duration::from_secs(600),
            max_lifetime: std::time::Duration::from_secs(1800),
            // The CI service container speaks plaintext on loopback, as the
            // MariaDB half's does; tests/postgres_pool.rs asserts the mode
            // reaches the DSN and the connect options.
            ssl_mode: PgSslMode::Disable,
            ssl_root_cert: None,
        },
        Secret::new(pass.to_string()),
    )
}

pub async fn root() -> PgConnection {
    PgConnection::connect(&dsn()).await.expect("connect")
}

/// Run one statement as the DSN's superuser.
pub async fn root_exec(stmt: &str) {
    let mut root = root().await;
    // AUDIT: every caller passes a statement built from test literals.
    sqlx::raw_sql(sqlx::AssertSqlSafe(stmt.to_string()))
        .execute(&mut root)
        .await
        // The statement is not echoed: some carry a test role's password.
        .unwrap_or_else(|e| panic!("root statement failed: {e}"));
    let _ = root.close().await;
}

/// An empty database named `name`, dropped first so a rerun starts clean.
pub async fn scratch(name: &str) -> PgPoolConfig {
    root_exec(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await;
    root_exec(&format!("CREATE DATABASE {name}")).await;
    config_and_secret(name).0
}

/// [`scratch`] plus a pool onto it, which is how every engine test starts.
pub async fn scratch_pool(name: &str) -> PgPool {
    let cfg = scratch(name).await;
    let (_, secret) = config_and_secret(name);
    yadgar_store::pool::pg::connect(&cfg, &secret)
        .await
        .expect("pool")
}

/// A password generated per run, so no credential is a literal in the source.
pub fn password() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    format!("t{nanos:x}{:x}", std::process::id())
}

/// A login role `name` with `password`, dropped first so a rerun starts clean.
/// Roles are server-wide, so every caller passes a name no other test uses.
pub async fn role(name: &str, password: &str, connection_limit: i32) {
    root_exec(&format!("DROP ROLE IF EXISTS {name}")).await;
    root_exec(&format!(
        "CREATE ROLE {name} LOGIN PASSWORD '{password}' CONNECTION LIMIT {connection_limit}"
    ))
    .await;
}
