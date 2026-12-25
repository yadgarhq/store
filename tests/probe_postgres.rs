//! The capability probe against a real PostgreSQL 17 (memory M10, ADR-1638).
//!
//! `vector` and `fulltext-bm25` are PROBED here, never asserted (D69): each is
//! an expression the server evaluates or rejects. The serving credential
//! probes, so every test connects as a role that holds `CONNECT` on its own
//! database, `USAGE` on `public` and `SELECT` on what is there, and nothing
//! more. `CREATE TEMP TABLE` is checked refused on the same connection, because
//! PostgreSQL grants `TEMP` to `PUBLIC` on every new database and a role that
//! still holds it would make "`SELECT`-only" a claim nobody measured.
//!
//! Each test gets its own database and its own role, because roles are
//! server-wide. The DSN is `YADGAR_TEST_PG_DSN`; see `tests/common/pg.rs`.

mod common;

use std::str::FromStr;

use common::pg::{dsn, password, root_exec};
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection};
use yadgar_store::capability::{Capability, CapabilityError, CapabilitySet, Determination};
use yadgar_store::probe;

/// Which extensions the test's database has.
struct Extensions {
    vector: bool,
    pg_textsearch: bool,
}

/// A database `name` with the requested extensions created by the superuser,
/// and a connection to it as `<name>_ro`, a role with a `SELECT`-only grant.
async fn select_only(name: &str, ext: Extensions) -> PgConnection {
    let role = format!("{name}_ro");
    let pass = password();

    root_exec(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await;
    root_exec(&format!("DROP ROLE IF EXISTS {role}")).await;
    root_exec(&format!("CREATE DATABASE {name}")).await;
    root_exec(&format!("CREATE ROLE {role} LOGIN PASSWORD '{pass}'")).await;
    // The defaults PostgreSQL hands PUBLIC on a new database: TEMP and CONNECT.
    // TEMP goes, so the role cannot create even a temporary table.
    root_exec(&format!("REVOKE ALL ON DATABASE {name} FROM PUBLIC")).await;
    root_exec(&format!("GRANT CONNECT ON DATABASE {name} TO {role}")).await;

    let mut db = superuser_on(name).await;
    let mut stmts = vec![
        "REVOKE ALL ON SCHEMA public FROM PUBLIC".to_string(),
        format!("GRANT USAGE ON SCHEMA public TO {role}"),
    ];
    if ext.vector {
        stmts.push("CREATE EXTENSION vector".into());
    }
    if ext.pg_textsearch {
        stmts.push("CREATE EXTENSION pg_textsearch".into());
    }
    stmts.push(format!(
        "GRANT SELECT ON ALL TABLES IN SCHEMA public TO {role}"
    ));
    for stmt in stmts {
        // AUDIT: every statement is built from test literals.
        sqlx::raw_sql(sqlx::AssertSqlSafe(stmt))
            .execute(&mut db)
            .await
            .expect("database setup");
    }
    let _ = db.close().await;

    let opts = base_options()
        .database(name)
        .username(&role)
        .password(&pass);
    let mut conn = PgConnection::connect_with(&opts)
        .await
        .expect("connect as the SELECT-only role");

    // The grant is measured, not assumed.
    let temp = sqlx::query("CREATE TEMP TABLE m10_probe_temp (a int)")
        .execute(&mut conn)
        .await;
    match temp {
        Err(sqlx::Error::Database(e)) => assert_eq!(
            e.code().as_deref(),
            Some("42501"),
            "CREATE TEMP TABLE must be refused for lack of privilege: {e}"
        ),
        other => panic!("the role is not SELECT-only: CREATE TEMP TABLE gave {other:?}"),
    }
    conn
}

fn base_options() -> PgConnectOptions {
    PgConnectOptions::from_str(&dsn()).expect("YADGAR_TEST_PG_DSN parses")
}

async fn superuser_on(db: &str) -> PgConnection {
    PgConnection::connect_with(&base_options().database(db))
        .await
        .expect("connect as the DSN's superuser")
}

/// Criterion 1: `vector` created, `SELECT`-only grant → `vector` present,
/// determined by probe.
#[tokio::test]
async fn vector_is_probed_present_when_the_extension_is_created() {
    let mut conn = select_only(
        "store_m10_vector",
        Extensions {
            vector: true,
            pg_textsearch: false,
        },
    )
    .await;
    let report = probe::pg::run(&mut conn).await.expect("probe");

    assert!(
        report.offers(Capability::Vector),
        "pgvector is created, so vector distance evaluates: {report:?}"
    );
    assert_eq!(
        report.determination(Capability::Vector),
        Some(&Determination::Probed),
        "vector must be PROBED, never asserted (D69)"
    );
    assert_eq!(report.message(Capability::Vector), None);
    // Only `vector` was created, so the other one is absent — and says why.
    assert!(!report.offers(Capability::FullTextBm25));
    let bm25 = report
        .message(Capability::FullTextBm25)
        .expect("an absent fulltext-bm25 carries a message");
    assert!(
        bm25.contains("`pg_textsearch`"),
        "the message must name the missing extension: {bm25}"
    );
}

/// Criterion 2: `pg_textsearch` created → `fulltext-bm25` present, determined
/// by probe.
#[tokio::test]
async fn fulltext_bm25_is_probed_present_when_pg_textsearch_is_created() {
    let mut conn = select_only(
        "store_m10_bm25",
        Extensions {
            vector: true,
            pg_textsearch: true,
        },
    )
    .await;
    let report = probe::pg::run(&mut conn).await.expect("probe");

    for cap in [Capability::FullTextBm25, Capability::Vector] {
        assert!(report.offers(cap), "{cap} should be present: {report:?}");
        assert_eq!(
            report.determination(cap),
            Some(&Determination::Probed),
            "{cap} must be PROBED, never asserted (D69)"
        );
    }
    report
        .satisfies(&CapabilitySet::from([
            Capability::Vector,
            Capability::FullTextBm25,
        ]))
        .expect("a ranked module boots on a server with both extensions");
}

/// Criterion 3: neither extension → both absent, determined by probe, each
/// with a message naming the missing extension — and the boot error prints
/// both messages.
#[tokio::test]
async fn both_are_probed_absent_with_a_message_naming_the_extension() {
    let mut conn = select_only(
        "store_m10_none",
        Extensions {
            vector: false,
            pg_textsearch: false,
        },
    )
    .await;
    let report = probe::pg::run(&mut conn).await.expect("probe");

    for (cap, extension) in [
        (Capability::Vector, "vector"),
        (Capability::FullTextBm25, "pg_textsearch"),
    ] {
        assert!(!report.offers(cap), "{cap} must be absent: {report:?}");
        assert!(report.absent().contains(cap));
        assert_eq!(
            report.determination(cap),
            Some(&Determination::Probed),
            "{cap}'s absence is the server's answer, so it is PROBED"
        );
        let message = report
            .message(cap)
            .unwrap_or_else(|| panic!("{cap} absent with no message"));
        assert!(
            message.contains(&format!("`{extension}`")),
            "{cap}'s message must name the extension `{extension}`: {message}"
        );
    }

    let err = report
        .satisfies(&CapabilitySet::from([
            Capability::Vector,
            Capability::FullTextBm25,
        ]))
        .expect_err("a ranked module must not boot without its extensions");
    assert!(matches!(err, CapabilityError::MissingWithProvenance(_)));
    let msg = err.to_string();
    assert!(msg.contains("`vector`"), "{msg}");
    assert!(msg.contains("`pg_textsearch`"), "{msg}");
}

/// PROPAGATION. A dropped connection is NOT an absent extension. Reporting it
/// as one would print "create `pg_textsearch`" at an operator whose server has
/// it, over a network blip.
#[tokio::test]
async fn a_dropped_connection_propagates_and_is_never_reported_as_absence() {
    let mut victim = select_only(
        "store_m10_drop",
        Extensions {
            vector: true,
            pg_textsearch: true,
        },
    )
    .await;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut victim)
        .await
        .expect("backend pid");
    // AUDIT: `pid` is an i32 read from the server on the line above.
    root_exec(&format!("SELECT pg_terminate_backend({pid})")).await;

    let err = probe::pg::run(&mut victim)
        .await
        .expect_err("a terminated connection must fail the probe, not answer it");
    // Measured 2026-12-25 on PostgreSQL 17.12, three runs of three: the
    // terminated backend's last word arrives as a FATAL `57P01`
    // (admin_shutdown), a `Database` error, before the socket closes. So the
    // assertion is not "never `Database`", which PostgreSQL makes false; it is
    // EXACTLY that code, or a transport error if the socket closes first. Any
    // other code — `42704` and `42883` above all — fails.
    match err {
        sqlx::Error::Database(ref e) => assert_eq!(
            e.code().as_deref(),
            Some("57P01"),
            "a terminated backend must arrive as admin_shutdown: {err:?}"
        ),
        sqlx::Error::Io(_) | sqlx::Error::Protocol(_) => {}
        other => panic!("a terminated backend must be 57P01 or a transport error: {other:?}"),
    }
}

/// PROPAGATION of a SERVER error that is not "undefined". A `42501` is the
/// server refusing the role, on a database that HAS the extension; reporting
/// it as absence would print "create `pg_textsearch`" at an operator whose
/// database already has it. Only `42704` and `42883` mean absent.
#[tokio::test]
async fn a_permission_error_propagates_and_is_never_reported_as_absence() {
    let mut conn = select_only(
        "store_m10_perm",
        Extensions {
            vector: true,
            pg_textsearch: true,
        },
    )
    .await;
    let mut db = superuser_on("store_m10_perm").await;
    sqlx::raw_sql("REVOKE EXECUTE ON FUNCTION to_bm25query(text) FROM PUBLIC")
        .execute(&mut db)
        .await
        .expect("revoke");
    let _ = db.close().await;

    match probe::pg::run(&mut conn).await {
        Err(sqlx::Error::Database(e)) => assert_eq!(
            e.code().as_deref(),
            Some("42501"),
            "the refusal must arrive as insufficient_privilege: {e}"
        ),
        other => panic!(
            "a permission refusal must propagate as a server error, not an \
             answer about the extension: {other:?}"
        ),
    }
}
