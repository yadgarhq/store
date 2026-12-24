//! The PostgreSQL pool (ADR-1638, memory M16): it opens with the serving
//! credential, refuses what the MariaDB pool refuses, and refuses the three
//! things only PostgreSQL brings — libpq's `verify-ca`, the role's own
//! connection limit, and the libpq environment sqlx reads on its own.
//!
//! The engine-backed tests need `YADGAR_TEST_PG_DSN`. See `tests/common/pg.rs`.

mod common;

use std::time::Duration;

use common::pg::{config_and_secret, role, scratch};
use yadgar_store::credentials::Secret;
use yadgar_store::pool::pg::{
    connect, connect_options, parse_ssl_mode, pool_options, refuse_ambient_libpq, PgPoolConfig,
    PgPoolError, PgSslMode, AMBIENT_LIBPQ_VARS,
};
use yadgar_store::pool::PoolError;

fn cfg() -> PgPoolConfig {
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
        ssl_root_cert: None,
    }
}

fn secret() -> Secret {
    Secret::new("hunter2".into())
}

/// M16 criterion 1: a `postgres://` DSN and the serving credential open the
/// pool, and `SELECT 1` answers 1.
#[tokio::test]
async fn the_pool_opens_with_the_serving_credential_and_answers_select_1() {
    let cfg = scratch("store_pg_pool_open").await;
    let (_, secret) = config_and_secret("store_pg_pool_open");
    assert!(cfg.dsn().starts_with("postgres://"));

    let pool = connect(&cfg, &secret).await.expect("pool");
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&pool)
        .await
        .expect("select 1");
    assert_eq!(one, 1);
}

#[test]
fn a_dsn_never_contains_the_password_and_names_the_sslmode() {
    let dsn = cfg().dsn();
    assert_eq!(
        dsn,
        "postgres://memory@memory-db-pg:5432/memory?sslmode=verify-full"
    );
    assert!(!dsn.contains("hunter2"));
}

#[test]
fn every_libpq_sslmode_parses_and_spelling_does_not_change_it() {
    for (text, mode) in [
        ("disable", PgSslMode::Disable),
        ("allow", PgSslMode::Allow),
        ("prefer", PgSslMode::Prefer),
        ("require", PgSslMode::Require),
        ("verify-ca", PgSslMode::VerifyCa),
        ("verify-full", PgSslMode::VerifyFull),
        ("VERIFY_FULL", PgSslMode::VerifyFull),
        (" Require ", PgSslMode::Require),
    ] {
        let parsed = parse_ssl_mode(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        assert_eq!(format!("{parsed:?}"), format!("{mode:?}"), "{text}");
    }
}

#[test]
fn an_unrecognised_sslmode_is_refused_rather_than_guessed() {
    for text in ["true", "yes", "verify_identity", ""] {
        let err = parse_ssl_mode(text).expect_err(text);
        assert!(
            matches!(&err, PgPoolError::UnknownSslMode { value } if value == text),
            "{text}: {err:?}"
        );
    }
}

#[test]
fn verify_ca_is_refused_when_a_connection_is_built() {
    let mut c = cfg();
    c.ssl_mode = PgSslMode::VerifyCa;
    c.ssl_root_cert = Some("/etc/yadgar/db-ca/ca.crt".into());
    let err = connect_options(&c, &secret()).expect_err("verify-ca must not reach sqlx");
    assert!(
        matches!(err, PgPoolError::SslModeCannotVerify { mode: "verify-ca" }),
        "{err:?}"
    );
}

#[test]
fn the_options_carry_every_configured_value() {
    let mut c = cfg();
    c.ssl_root_cert = Some("/etc/yadgar/db-ca/ca.crt".into());
    let options = connect_options(&c, &secret()).expect("options");
    assert_eq!(options.get_host(), "memory-db-pg");
    assert_eq!(options.get_port(), 5432);
    assert_eq!(options.get_username(), "memory");
    assert_eq!(options.get_database(), Some("memory"));
    assert!(matches!(options.get_ssl_mode(), PgSslMode::VerifyFull));
    // sqlx has no getter for the root cert; its Debug output is the only
    // reachable evidence that the path was handed over.
    assert!(format!("{options:?}").contains("/etc/yadgar/db-ca/ca.crt"));
}

#[test]
fn the_non_verifying_modes_are_not_refused() {
    for mode in [
        PgSslMode::Disable,
        PgSslMode::Allow,
        PgSslMode::Prefer,
        PgSslMode::Require,
    ] {
        let mut c = cfg();
        c.ssl_mode = mode;
        connect_options(&c, &secret()).unwrap_or_else(|e| panic!("{mode:?}: {e}"));
    }
}

#[test]
fn an_ambient_libpq_variable_is_refused_naming_it() {
    for var in AMBIENT_LIBPQ_VARS {
        let err = refuse_ambient_libpq(|name| name == var).expect_err(var);
        assert!(
            matches!(err, PgPoolError::AmbientEnvironment { var: v } if v == var),
            "{var}: {err:?}"
        );
        assert!(err.to_string().contains(var));
    }
    refuse_ambient_libpq(|_| false).expect("a clean environment passes");
}

#[test]
fn the_ambient_set_is_the_six_sqlx_reads_and_cannot_override() {
    assert_eq!(
        AMBIENT_LIBPQ_VARS,
        [
            "PGHOSTADDR",
            "PGSSLROOTCERT",
            "PGSSLCERT",
            "PGSSLKEY",
            "PGAPPNAME",
            "PGOPTIONS"
        ]
    );
}

#[test]
fn the_headroom_refusal_is_the_mariadb_pools_own() {
    let mut c = cfg();
    c.max_connections = 50;
    c.replicas = 2;
    let err = c.check_engine_headroom().expect_err("100 > 95");
    assert!(
        matches!(
            err,
            PoolError::WouldExhaustEngine {
                requested: 100,
                available: 100,
                reserved: 5
            }
        ),
        "{err:?}"
    );
    // connect() refuses before any connection is attempted.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let err = rt.block_on(connect(&c, &secret())).expect_err("refused");
    assert!(
        matches!(err, PgPoolError::Pool(PoolError::WouldExhaustEngine { .. })),
        "{err:?}"
    );
}

#[test]
fn a_zero_setting_and_a_one_connection_pool_are_refused_as_on_mariadb() {
    let mut c = cfg();
    c.acquire_timeout = Duration::ZERO;
    assert!(matches!(
        c.check_engine_headroom(),
        Err(PoolError::InvalidPoolSetting {
            field: "acquire_timeout",
            ..
        })
    ));
    let mut c = cfg();
    c.max_connections = 1;
    assert!(matches!(
        c.check_engine_headroom(),
        Err(PoolError::InvalidSize {
            max_connections: 1,
            minimum: 2
        })
    ));
}

#[test]
fn pool_options_carry_the_configured_durations_and_the_crates_choices() {
    let options = pool_options(&cfg());
    assert_eq!(options.get_acquire_timeout(), Duration::from_secs(7));
    assert_eq!(options.get_idle_timeout(), Some(Duration::from_secs(120)));
    assert_eq!(options.get_max_lifetime(), Some(Duration::from_secs(900)));
    assert_eq!(options.get_max_connections(), 4);
    assert!(options.get_test_before_acquire());
    assert_eq!(options.get_min_connections(), 0);
}

#[test]
fn the_role_limit_check_refuses_above_and_accepts_at_or_below() {
    let c = cfg(); // 4 x 2 = 8
    let err = c.check_role_connection_limit(7).expect_err("8 > 7");
    assert!(
        matches!(
            &err,
            PgPoolError::WouldExceedRoleCap { requested: 8, cap: 7, username } if username == "memory"
        ),
        "{err:?}"
    );
    c.check_role_connection_limit(8).expect("8 = 8 fits");
    c.check_role_connection_limit(-1).expect("-1 is no limit");
    c.check_role_connection_limit(0)
        .expect("0 binds only a superuser, whom it does not bind");
}

/// The role's limit is read from the server, not configured: a role created
/// `CONNECTION LIMIT 3` refuses a 4 x 2 pool at boot, with the role named.
#[tokio::test]
async fn a_pool_above_the_roles_connection_limit_is_refused_at_boot() {
    let mut c = scratch("store_pg_pool_rolecap").await;
    let pw = common::pg::password();
    role("store_pg_rolecap", &pw, 3).await;
    c.username = "store_pg_rolecap".into();

    let err = connect(&c, &Secret::new(pw)).await.expect_err("8 > 3");
    assert!(
        matches!(
            &err,
            PgPoolError::WouldExceedRoleCap { requested: 8, cap: 3, username }
                if username == "store_pg_rolecap"
        ),
        "{err:?}"
    );
}

/// A role with no limit (-1) is not refused, and the pool it opens works.
#[tokio::test]
async fn a_role_with_no_limit_opens_the_pool() {
    let mut c = scratch("store_pg_pool_nolimit").await;
    let pw = common::pg::password();
    role("store_pg_nolimit", &pw, -1).await;
    c.username = "store_pg_nolimit".into();

    let pool = connect(&c, &Secret::new(pw)).await.expect("pool");
    let user: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&pool)
        .await
        .expect("current_user");
    assert_eq!(user, "store_pg_nolimit");
}
