//! `connect_options` refuses an ambient libpq variable from the REAL process
//! environment, not only through the injectable check `tests/postgres_pool.rs`
//! exercises. Alone in its own test binary, because it sets a variable for the
//! whole process and no other test may observe it.

use yadgar_store::credentials::Secret;
use yadgar_store::pool::pg::{connect_options, PgPoolConfig, PgPoolError, PgSslMode};

#[test]
fn an_ambient_pgoptions_in_the_process_environment_refuses_the_options() {
    let cfg = PgPoolConfig {
        host: "memory-db-pg".into(),
        port: 5432,
        database: "memory".into(),
        username: "memory".into(),
        max_connections: 4,
        replicas: 2,
        engine_max_connections: 100,
        operator_reserve: 5,
        acquire_timeout: std::time::Duration::from_secs(7),
        idle_timeout: std::time::Duration::from_secs(120),
        max_lifetime: std::time::Duration::from_secs(900),
        ssl_mode: PgSslMode::VerifyFull,
        ssl_root_cert: None,
    };
    let secret = Secret::new("hunter2".into());
    connect_options(&cfg, &secret).expect("a clean environment builds options");

    // Edition 2021: `set_var` is safe, and this binary runs one test.
    std::env::set_var("PGOPTIONS", "-c search_path=attacker");
    let err = connect_options(&cfg, &secret).expect_err("PGOPTIONS is refused");
    std::env::remove_var("PGOPTIONS");
    assert!(
        matches!(err, PgPoolError::AmbientEnvironment { var: "PGOPTIONS" }),
        "{err:?}"
    );
}
