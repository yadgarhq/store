//! The ROLE's connection limit, checked at boot: PostgreSQL's counterpart of
//! [`crate::pool`]'s `@@max_user_connections` check (yaadgaar #200,
//! ADR-1006). `rolconnlimit` is -1 for no limit.
//!
//! The DATABASE's own limit, `pg_database.datconnlimit`, is not read: only the
//! role's is checked, as the MariaDB pool checks only the account's. A
//! database created `CONNECTION LIMIT n` below the pool's product still fails
//! under load (SQLSTATE 53300), not at boot.

use sqlx::postgres::PgConnectOptions;
use sqlx::{ConnectOptions, Connection};

use super::{PgPoolConfig, PgPoolError};
use crate::pool::PoolError;

impl PgPoolConfig {
    /// Refuse a pool whose replicas together would exceed the role's
    /// connection limit. `cap` is `rolconnlimit`; -1 means no limit. Zero
    /// cannot reach here as a limit: a role limited to zero connects only as
    /// a superuser, which the limit does not bind.
    pub fn check_role_connection_limit(&self, cap: i32) -> Result<(), PgPoolError> {
        if cap <= 0 {
            return Ok(());
        }
        let requested = self.sizing().requested();
        if i64::from(requested) > i64::from(cap) {
            return Err(PgPoolError::WouldExceedRoleCap {
                requested,
                cap,
                username: self.username.clone(),
            });
        }
        Ok(())
    }
}

/// The limit the server applies to the role `options` connects as, read on
/// ONE connection of its own that is closed before this returns.
pub(super) async fn read(
    config: &PgPoolConfig,
    options: &PgConnectOptions,
) -> Result<i32, PgPoolError> {
    // config.dsn() deliberately: it carries no credential.
    let mut conn = options.connect().await.map_err(|source| {
        PgPoolError::Pool(PoolError::Connect {
            dsn: config.dsn(),
            source,
        })
    })?;
    let cap = sqlx::query_scalar("SELECT rolconnlimit FROM pg_roles WHERE rolname = current_user")
        .fetch_one(&mut conn)
        .await
        .map_err(|source| PgPoolError::RoleCapUnreadable {
            dsn: config.dsn(),
            source,
        });
    // Closed on both paths; a failed close leaves nothing a caller can act on.
    let _ = conn.close().await;
    cap
}
