//! The PostgreSQL pool (ADR-1638, memory M16).
//!
//! memory-db and wiki-db run on PostgreSQL 17 or later; every relational
//! module stays on MariaDB. This module is the PostgreSQL half of
//! [`crate::pool`], built behind the `postgres` feature and in its own types,
//! so that a MariaDB `-db` compiles and behaves exactly as it did before.
//!
//! **What is shared, and what is not.** The D4 arithmetic and the ADR-0859
//! zero refusal are one copy (`pool::Sizing`): both engines refuse the
//! same sizes with the same [`PoolError`]. What differs by engine has its own
//! type here: the TLS modes are libpq's, the account's own cap is the role's
//! `rolconnlimit` rather than `@@max_user_connections`, and sqlx's PostgreSQL
//! options read the libpq environment, which the MariaDB options never did.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;

use super::{PoolError, Sizing};
use crate::credentials::Secret;

/// Re-exported for the reason [`crate::pool::MySqlSslMode`] is: a `-db`
/// binary names the transport mode through the seam that owns connections.
pub use sqlx::postgres::PgSslMode;

mod error;
mod lock_wait;
mod role_cap;
pub use error::PgPoolError;
pub use lock_wait::{
    lock_wait, relock, relock_wait, set_local_lock_timeout, RelockError, LOCK_WAIT_FLOOR,
    LOCK_WAIT_LIMIT,
};

/// The libpq environment variables `sqlx` folds into a [`PgConnectOptions`]
/// and this crate has no setter to override.
///
/// Read from the vendored source, not assumed: `sqlx-postgres 0.9.1`'s
/// `PgConnectOptions::new_without_pgpass` reads `PGHOSTADDR`, `PGSSLROOTCERT`,
/// `PGSSLCERT`, `PGSSLKEY`, `PGAPPNAME` and `PGOPTIONS` from the process
/// environment. Host, port, user, password, database and sslmode are set from
/// [`PgPoolConfig`] below and so override their variables; these six are not.
/// `PGHOSTADDR` is the dangerous one: it replaces the address dialled while the
/// configured host still names the TLS identity.
pub const AMBIENT_LIBPQ_VARS: [&str; 6] = [
    "PGHOSTADDR",
    "PGSSLROOTCERT",
    "PGSSLCERT",
    "PGSSLKEY",
    "PGAPPNAME",
    "PGOPTIONS",
];

/// The PostgreSQL pool's configuration: [`crate::pool::PoolConfig`]'s fields,
/// with libpq's TLS modes and root-certificate file.
#[derive(Debug, Clone)]
pub struct PgPoolConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,

    /// Per-replica ceiling. See [`crate::pool::PoolConfig::max_connections`].
    pub max_connections: u32,
    /// See [`crate::pool::PoolConfig::replicas`].
    pub replicas: u32,
    /// The server's `max_connections`.
    pub engine_max_connections: u32,
    /// See [`crate::pool::PoolConfig::operator_reserve`]. PostgreSQL keeps its
    /// own `superuser_reserved_connections` above this; that reserve serves
    /// only a superuser, so this one stays required.
    pub operator_reserve: u32,

    /// See [`crate::pool::PoolConfig::acquire_timeout`].
    pub acquire_timeout: Duration,
    /// See [`crate::pool::PoolConfig::idle_timeout`].
    pub idle_timeout: Duration,
    /// See [`crate::pool::PoolConfig::max_lifetime`].
    pub max_lifetime: Duration,

    /// libpq's `sslmode`. Build it with [`parse_ssl_mode`].
    pub ssl_mode: PgSslMode,
    /// The authority that signs the server's certificate, as a PEM file path.
    /// It widens sqlx's trust store and never narrows it, exactly as
    /// [`crate::pool::PoolConfig::ssl_ca`] does, which is why `verify-ca` is
    /// refused (see [`PgPoolConfig::check_ssl_mode`]).
    pub ssl_root_cert: Option<PathBuf>,
}

/// Parse an operator-supplied libpq `sslmode`, refusing anything unrecognised.
///
/// Case and separator are normalised, as [`crate::pool::parse_ssl_mode`] does:
/// a chart writes `verify-full` and an operator may write `verify_full`.
pub fn parse_ssl_mode(value: &str) -> Result<PgSslMode, PgPoolError> {
    match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "disable" => Ok(PgSslMode::Disable),
        "allow" => Ok(PgSslMode::Allow),
        "prefer" => Ok(PgSslMode::Prefer),
        "require" => Ok(PgSslMode::Require),
        "verify-ca" => Ok(PgSslMode::VerifyCa),
        "verify-full" => Ok(PgSslMode::VerifyFull),
        _ => Err(PgPoolError::UnknownSslMode {
            value: value.to_string(),
        }),
    }
}

/// libpq's own name for a mode, so an error message and a real DSN agree.
fn ssl_mode_name(mode: PgSslMode) -> &'static str {
    match mode {
        PgSslMode::Disable => "disable",
        PgSslMode::Allow => "allow",
        PgSslMode::Prefer => "prefer",
        PgSslMode::Require => "require",
        PgSslMode::VerifyCa => "verify-ca",
        PgSslMode::VerifyFull => "verify-full",
    }
}

impl PgPoolConfig {
    /// Every file the pool reads at boot (ADR-0523): the authority sqlx loads
    /// from [`PgPoolConfig::ssl_root_cert`], and nothing when it is unset. See
    /// [`crate::pool::PoolConfig::watched_files`].
    pub fn watched_files(&self) -> Vec<&Path> {
        self.ssl_root_cert.iter().map(PathBuf::as_path).collect()
    }

    /// Connection string **without** the credential, for logs and errors.
    pub fn dsn(&self) -> String {
        format!(
            "postgres://{user}@{host}:{port}/{db}?sslmode={mode}",
            user = self.username,
            host = self.host,
            port = self.port,
            db = self.database,
            mode = ssl_mode_name(self.ssl_mode),
        )
    }

    /// Refuse `verify-ca`, for the reason the MariaDB path refuses it.
    ///
    /// Read from the vendored crates: `sqlx-postgres 0.9.1`'s
    /// `connection/tls.rs` sets `accept_invalid_hostnames` for every mode but
    /// `VerifyFull`, and `sqlx-core`'s `tls_rustls.rs` then wraps the verifier
    /// in `NoHostnameTlsVerifier` over a trust store seeded with the public web
    /// roots before `ssl_root_cert` is appended. `verify-ca` therefore accepts
    /// any publicly-trusted certificate for any name, with or without a CA
    /// file — the same finding as [`crate::pool::PoolConfig::check_ssl_mode`].
    pub fn check_ssl_mode(&self) -> Result<(), PgPoolError> {
        if matches!(self.ssl_mode, PgSslMode::VerifyCa) {
            return Err(PgPoolError::SslModeCannotVerify {
                mode: ssl_mode_name(self.ssl_mode),
            });
        }
        Ok(())
    }

    /// The same refusals [`crate::pool::PoolConfig::check_engine_headroom`]
    /// makes, from the same code.
    pub fn check_engine_headroom(&self) -> Result<(), PoolError> {
        self.sizing().check()
    }

    pub(crate) fn sizing(&self) -> Sizing {
        Sizing {
            max_connections: self.max_connections,
            replicas: self.replicas,
            engine_max_connections: self.engine_max_connections,
            operator_reserve: self.operator_reserve,
            acquire_timeout: self.acquire_timeout,
            idle_timeout: self.idle_timeout,
            max_lifetime: self.max_lifetime,
        }
    }
}

/// Refuse a process whose environment sets a libpq variable sqlx would fold
/// into the connection with no way to override it ([`AMBIENT_LIBPQ_VARS`]).
///
/// `is_set` answers whether a variable is set; [`connect_options`] passes the
/// process environment. Taken as a function so a test can state an
/// environment without mutating the shared one.
pub fn refuse_ambient_libpq(is_set: impl Fn(&str) -> bool) -> Result<(), PgPoolError> {
    match AMBIENT_LIBPQ_VARS.into_iter().find(|var| is_set(var)) {
        Some(var) => Err(PgPoolError::AmbientEnvironment { var }),
        None => Ok(()),
    }
}

/// The ONE description of a connection to the server, shared by the pool and
/// by any probe a `-db` runs before the pool exists.
///
/// Refuses `verify-ca` and an ambient libpq variable before building anything,
/// so neither the pool nor a probe can connect under either.
///
/// Built from `new_without_pgpass`, so a `~/.pgpass` or `PGPASSFILE` is never
/// read: the password is the [`Secret`] and nothing else.
pub fn connect_options(
    config: &PgPoolConfig,
    secret: &Secret,
) -> Result<PgConnectOptions, PgPoolError> {
    config.check_ssl_mode()?;
    refuse_ambient_libpq(|var| std::env::var_os(var).is_some())?;

    let options = PgConnectOptions::new_without_pgpass()
        .host(&config.host)
        .port(config.port)
        .database(&config.database)
        .username(&config.username)
        .password(secret.expose())
        .ssl_mode(config.ssl_mode);

    Ok(match &config.ssl_root_cert {
        Some(path) => options.ssl_root_cert(path),
        None => options,
    })
}

/// The pool's own behaviour, every value stated rather than inherited
/// (ADR-0569), as [`crate::pool::pool_options`].
pub fn pool_options(config: &PgPoolConfig) -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(config.max_connections)
        .acquire_timeout(config.acquire_timeout)
        .idle_timeout(config.idle_timeout)
        .max_lifetime(config.max_lifetime)
        .test_before_acquire(true) // ADR-0569-EXCEPTION(CC): ping before handing out, as the MariaDB pool does.
        .min_connections(0) // ADR-0569-EXCEPTION(CC): no idle floor, as the MariaDB pool.
}

/// Open the pool, refusing first: headroom, TLS mode, ambient libpq
/// environment, then the role's own connection limit read from the server.
pub async fn connect(config: &PgPoolConfig, secret: &Secret) -> Result<PgPool, PgPoolError> {
    config.check_engine_headroom()?;

    let options = connect_options(config, secret)?;

    // The role's own limit needs a session to read, on one connection closed
    // again before the pool exists, as the MariaDB pool reads its cap.
    let cap = role_cap::read(config, &options).await?;
    config.check_role_connection_limit(cap)?;

    pool_options(config)
        .connect_with(options)
        .await
        .map_err(|source| {
            PgPoolError::Pool(PoolError::Connect {
                // config.dsn() deliberately: it carries no credential.
                dsn: config.dsn(),
                source,
            })
        })
}
