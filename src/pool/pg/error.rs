//! Every refusal the PostgreSQL pool makes that the MariaDB pool's
//! [`PoolError`] cannot word correctly. The refusals both engines share —
//! sizes, zero settings, a failed connect — arrive as [`PgPoolError::Pool`].

use crate::pool::PoolError;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PgPoolError {
    /// A refusal shared with the MariaDB pool, worded identically.
    #[error(transparent)]
    Pool(#[from] PoolError),

    #[error(
        "pool would exceed the database role's connection limit: {requested} \
         connections requested (max_connections x replicas) but the role \
         {username} may hold at most {cap} at once — its rolconnlimit, read \
         from the server in pg_roles. Lower the chart key \
         database.maxConnections (DB_MAX_CONNECTIONS) or the replica ceiling \
         (autoscaling.maxReplicas when autoscaling.enabled is true, or \
         replicaCount; REPLICAS), or raise the role's limit (ALTER ROLE ... \
         CONNECTION LIMIT; under CloudNativePG, the managed role's \
         connectionLimit). Refusing at boot: the alternative is SQLSTATE 53300 \
         once enough replicas fill their pools, on whichever replica connects \
         last."
    )]
    WouldExceedRoleCap {
        requested: u32,
        cap: i32,
        username: String,
    },

    #[error(
        "connected to {dsn} but could not read the role's connection limit \
         (SELECT rolconnlimit FROM pg_roles WHERE rolname = current_user): \
         {source}. Refusing at boot rather than skipping the check: the pool \
         may not fit the role."
    )]
    RoleCapUnreadable {
        dsn: String,
        #[source]
        source: sqlx::Error,
    },

    #[error(
        "{value:?} is not an sslmode. Accepted: disable, allow, prefer, require, \
         verify-ca, verify-full. Refusing at boot rather than guessing. \
         `verify-ca` names a check it does not perform and is refused when a \
         connection is built, see SslModeCannotVerify; `verify-full` checks \
         the certificate chain AND the hostname, and is the only mode that \
         binds the connection to the server it names."
    )]
    UnknownSslMode { value: String },

    #[error(
        "sslmode {mode} cannot verify the server's identity, so it is refused \
         at boot rather than offered. Use verify-full, which checks the same \
         certificate chain AND the hostname. Measured in sqlx 0.9.1: the trust \
         store is seeded from the public web roots before the configured \
         ssl_root_cert is appended, so naming an authority widens it and never \
         restricts it, and verify-ca skips the hostname check. Together those \
         accept ANY publicly-trusted certificate for ANY name as the server."
    )]
    SslModeCannotVerify { mode: &'static str },

    #[error(
        "the environment sets {var}, which sqlx folds into every PostgreSQL \
         connection and this crate cannot override. Refusing at boot rather \
         than connecting with a setting no chart value states (ADR-0569). \
         Unset {var} in the pod; the chart's database values are the only \
         source of connection settings."
    )]
    AmbientEnvironment { var: &'static str },
}
