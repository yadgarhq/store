//! D58: credential acquisition lives behind `store`, so no module knows how it
//! authenticates. In-cluster that is a mounted Secret; a managed engine has no
//! password at all and authenticates with a token from a workload identity.
//! Two mechanisms means what is tested is not what runs — unless the seam that
//! already owns pools and connections owns this too (D7).

use std::io::Write;
use yadgar_store::credentials::{CredentialError, CredentialSource};

#[test]
fn reads_a_password_from_a_mounted_secret_file() {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    write!(f, "hunter2").unwrap();

    let source = CredentialSource::SecretFile(f.path().to_path_buf());
    assert_eq!(source.resolve().unwrap().expose(), "hunter2");
}

#[test]
fn trailing_newline_is_stripped_because_kubernetes_secrets_and_editors_add_one() {
    // The failure this prevents is a password that is silently wrong by one
    // byte, which presents as an authentication error and sends you looking at
    // the wrong thing entirely.
    let mut f = tempfile::NamedTempFile::new().unwrap();
    writeln!(f, "hunter2").unwrap();

    let source = CredentialSource::SecretFile(f.path().to_path_buf());
    assert_eq!(source.resolve().unwrap().expose(), "hunter2");
}

#[test]
fn a_missing_secret_file_is_an_error_that_names_the_path() {
    let source = CredentialSource::SecretFile("/nonexistent/db-password".into());
    let err = source.resolve().unwrap_err();
    assert!(matches!(err, CredentialError::Unreadable { .. }));
    assert!(err.to_string().contains("/nonexistent/db-password"));
}

#[test]
fn an_empty_secret_file_is_rejected_rather_than_returned_as_an_empty_password() {
    // An empty password reaches the engine and fails there, one layer further
    // from the cause. Catch it where the cause is visible.
    let f = tempfile::NamedTempFile::new().unwrap();
    let source = CredentialSource::SecretFile(f.path().to_path_buf());
    assert!(matches!(
        source.resolve(),
        Err(CredentialError::Empty { .. })
    ));
}

#[test]
fn a_secret_never_appears_in_debug_output() {
    // Debug formatting reaches logs, panics and tracing spans. A credential
    // that formats itself is a credential that leaks eventually.
    let mut f = tempfile::NamedTempFile::new().unwrap();
    write!(f, "hunter2").unwrap();

    let secret = CredentialSource::SecretFile(f.path().to_path_buf())
        .resolve()
        .unwrap();
    let rendered = format!("{secret:?}");
    assert!(
        !rendered.contains("hunter2"),
        "secret leaked into Debug: {rendered}"
    );
}

// ---------------------------------------------------------------------------
// Rotation, on both engines (memory M16). The credential file is rewritten IN
// PLACE, as kubelet does to a mounted Secret. What the store does with that is
// the same on MariaDB and PostgreSQL, and these two tests pin it on each:
//
// - the next connection opened THROUGH THE CREDENTIAL SEAM — `resolve`, then
//   `connect` — reads the file again and uses the new password;
// - a pool opened BEFORE the rewrite keeps the password it was built with, so
//   its next physical connection still presents the old one and is refused.
//
// The second is not a defect to fix here. ADR-0523: a process that reads
// security material once at boot watches that file and exits when it changes,
// and its restart is the "next connection through the seam". Each -db watches
// DB_PASSWORD_FILE that way (e.g. tag-db's `rotate::watch_set`).
// ---------------------------------------------------------------------------

mod common;

use std::time::Duration;

fn secret_file(password: &str) -> tempfile::NamedTempFile {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    writeln!(f, "{password}").unwrap();
    f
}

/// Rewrite `f` in place — same path, same inode, truncated — as kubelet's
/// atomic-writer is seen through the mount.
fn rewrite(f: &tempfile::NamedTempFile, password: &str) {
    std::fs::write(f.path(), format!("{password}\n")).unwrap();
}

#[tokio::test]
async fn mariadb_a_rewritten_credential_is_used_by_the_next_connection_through_the_seam() {
    use sqlx::{Connection, MySqlConnection};
    let db = "store_my_cred_rot";
    let mut cfg = common::scratch(db).await;
    let mut root = common::root().await;
    let (pw1, pw2) = (
        common::pg::password(),
        format!("{}x", common::pg::password()),
    );
    for stmt in [
        "DROP USER IF EXISTS 'store_my_rot'@'%'".to_string(),
        format!("CREATE USER 'store_my_rot'@'%' IDENTIFIED BY '{pw1}'"),
        format!("GRANT ALL ON {db}.* TO 'store_my_rot'@'%'"),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(stmt))
            .execute(&mut root)
            .await
            .expect("user");
    }
    cfg.username = "store_my_rot".into();
    cfg.max_connections = 2;
    cfg.acquire_timeout = Duration::from_secs(3);

    let file = secret_file(&pw1);
    let source = CredentialSource::SecretFile(file.path().to_path_buf());
    let before = yadgar_store::pool::connect(&cfg, &source.resolve().unwrap())
        .await
        .expect("pool on the first password");
    let held = before.acquire().await.expect("first connection");

    // AUDIT: pw2 is generated by the test, not input.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ALTER USER 'store_my_rot'@'%' IDENTIFIED BY '{pw2}'"
    )))
    .execute(&mut root)
    .await
    .expect("rotate");
    rewrite(&file, &pw2);

    let fresh = source.resolve().unwrap();
    assert_eq!(fresh.expose(), pw2);
    let options = yadgar_store::pool::connect_options(&cfg, &fresh).unwrap();
    let mut next = MySqlConnection::connect_with(&options)
        .await
        .expect("the next connection through the seam uses the new password");
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&mut next)
        .await
        .unwrap();
    assert_eq!(one, 1);

    // The pool built before the rewrite presents the old password.
    assert!(
        before.acquire().await.is_err(),
        "a pool keeps the password it was built with (ADR-0523 restarts it)"
    );
    drop(held);
}

#[tokio::test]
async fn postgres_a_rewritten_credential_is_used_by_the_next_connection_through_the_seam() {
    use sqlx::{Connection, PgConnection};
    let mut cfg = common::pg::scratch("store_pg_cred_rot").await;
    let (pw1, pw2) = (
        common::pg::password(),
        format!("{}x", common::pg::password()),
    );
    common::pg::role("store_pg_rot", &pw1, -1).await;
    cfg.username = "store_pg_rot".into();
    cfg.max_connections = 2;
    cfg.acquire_timeout = Duration::from_secs(3);

    let file = secret_file(&pw1);
    let source = CredentialSource::SecretFile(file.path().to_path_buf());
    let before = yadgar_store::pool::pg::connect(&cfg, &source.resolve().unwrap())
        .await
        .expect("pool on the first password");
    let held = before.acquire().await.expect("first connection");

    common::pg::root_exec(&format!("ALTER ROLE store_pg_rot PASSWORD '{pw2}'")).await;
    rewrite(&file, &pw2);

    let fresh = source.resolve().unwrap();
    assert_eq!(fresh.expose(), pw2);
    let options = yadgar_store::pool::pg::connect_options(&cfg, &fresh).unwrap();
    let mut next = PgConnection::connect_with(&options)
        .await
        .expect("the next connection through the seam uses the new password");
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&mut next)
        .await
        .unwrap();
    assert_eq!(one, 1);

    assert!(
        before.acquire().await.is_err(),
        "a pool keeps the password it was built with (ADR-0523 restarts it)"
    );
    drop(held);
}
