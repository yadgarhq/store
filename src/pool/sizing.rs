//! The engine-neutral pool sizing: one copy of the D4 arithmetic and the
//! ADR-0859 zero refusal, read by the MariaDB and the PostgreSQL pool alike.

use std::time::Duration;

use super::{PoolError, MIN_CONNECTIONS};

/// The sizes and durations every engine's pool config carries.
///
/// One copy of the D4 arithmetic and the ADR-0859 zero refusal, so the
/// MariaDB and PostgreSQL paths cannot drift apart on what they refuse.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sizing {
    pub(crate) max_connections: u32,
    pub(crate) replicas: u32,
    pub(crate) engine_max_connections: u32,
    pub(crate) operator_reserve: u32,
    pub(crate) acquire_timeout: Duration,
    pub(crate) idle_timeout: Duration,
    pub(crate) max_lifetime: Duration,
}

impl Sizing {
    /// `max_connections x replicas.max(1)`: the most connections every replica
    /// together can hold.
    pub(crate) fn requested(&self) -> u32 {
        self.max_connections.saturating_mul(self.replicas.max(1))
    }

    /// Refuse a zero pool setting (operator ruling 2026-10-03).
    ///
    /// Zero is never a working value for any of these: an acquire timeout of
    /// zero fails every acquire that has to wait, an idle timeout or lifetime
    /// of zero closes connections as fast as the pool opens them, and a reserve
    /// of zero leaves a non-admin operator no way in. Each `-db` chart's schema
    /// already demands an integer of at least one; this is the same rule held
    /// where the values are used, so a caller that skips the chart cannot
    /// reach the engine with one.
    fn check_pool_settings(&self) -> Result<(), PoolError> {
        for (field, chart_key, zero) in [
            (
                "acquire_timeout",
                "database.acquireTimeoutSeconds",
                self.acquire_timeout.is_zero(),
            ),
            (
                "idle_timeout",
                "database.idleTimeoutSeconds",
                self.idle_timeout.is_zero(),
            ),
            (
                "max_lifetime",
                "database.maxLifetimeSeconds",
                self.max_lifetime.is_zero(),
            ),
            (
                "operator_reserve",
                "database.engineOperatorReserve",
                self.operator_reserve == 0,
            ),
        ] {
            if zero {
                return Err(PoolError::InvalidPoolSetting {
                    field,
                    chart_key,
                    value: "0".to_string(),
                });
            }
        }
        Ok(())
    }

    /// Refuse a configuration whose replicas would exhaust the engine, or whose
    /// pool settings are zero.
    pub(crate) fn check(&self) -> Result<(), PoolError> {
        self.check_pool_settings()?;

        if self.max_connections < MIN_CONNECTIONS {
            return Err(PoolError::InvalidSize {
                max_connections: self.max_connections,
                minimum: MIN_CONNECTIONS,
            });
        }

        let requested = self.requested();
        let usable = self
            .engine_max_connections
            .saturating_sub(self.operator_reserve);

        if requested > usable {
            return Err(PoolError::WouldExhaustEngine {
                requested,
                available: self.engine_max_connections,
                reserved: self.operator_reserve,
            });
        }
        Ok(())
    }
}
