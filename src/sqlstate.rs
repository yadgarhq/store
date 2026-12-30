//! Lock contention, classified once for every engine (ADR-1616, ADR-1638).
//!
//! ADR-1616 rules on two MariaDB errors: 1213 (deadlock) retries the whole
//! transaction up to three times inside the call's deadline and then answers
//! UNAVAILABLE; 1205 (lock wait timeout) answers UNAVAILABLE at once. MariaDB
//! 1020 (`ER_CHECKREAD`, a snapshot conflict) joins the 1213 arm: see
//! [`Contention::Deadlock`].
//! PostgreSQL raises the same two conditions as SQLSTATE `40P01`
//! (`deadlock_detected`) and `55P03` (`lock_not_available`, raised by
//! `lock_timeout` and by `NOWAIT`). One function maps all four, so every
//! `-db` answers the same condition with the same code whichever engine it
//! runs on.
//!
//! **MariaDB is matched by error NUMBER, not SQLSTATE.** sqlx's
//! `DatabaseError::code` is the SQLSTATE on both engines, and MariaDB's is too
//! coarse to use: 1213 reports `40001`, and 1205 and 1020 report `HY000`, the
//! catch-all. `MySqlDatabaseError::number` is the granular one.
//!
//! Anything else — a unique violation, a PostgreSQL serialization failure
//! (`40001`), an error that never reached an engine — is `None`: ADR-1616
//! rules on these two conditions only.

use sqlx::mysql::MySqlDatabaseError;

/// ADR-1616's retry budget for a deadlock: the whole transaction, this many
/// more times, inside the call's own deadline.
pub const DEADLOCK_RETRIES: u32 = 3; // ADR-0569-EXCEPTION(CC): ruled by ADR-1616, not a tunable.

/// MariaDB `ER_LOCK_DEADLOCK`.
const MARIADB_DEADLOCK: u16 = 1213; // ADR-0569-EXCEPTION(CC): an engine error number.
/// MariaDB `ER_CHECKREAD`: "Record has changed since last read". Under
/// `innodb_snapshot_isolation=ON` (the default from MariaDB 11.6) a locking
/// read of a row that another transaction changed after this transaction's
/// snapshot raises it. Running the whole transaction again reads the new row,
/// so it takes the 1213 retry budget.
const MARIADB_SNAPSHOT_CONFLICT: u16 = 1020; // ADR-0569-EXCEPTION(CC): an engine error number.
/// MariaDB `ER_LOCK_WAIT_TIMEOUT`.
const MARIADB_LOCK_WAIT_TIMEOUT: u16 = 1205; // ADR-0569-EXCEPTION(CC): an engine error number.
/// PostgreSQL `deadlock_detected`.
#[cfg(feature = "postgres")]
const PG_DEADLOCK: &str = "40P01";
/// PostgreSQL `lock_not_available`.
#[cfg(feature = "postgres")]
const PG_LOCK_NOT_AVAILABLE: &str = "55P03";

/// What ADR-1616 tells a `-db` to do with a lock-contention error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Contention {
    /// MariaDB 1213 and 1020, PostgreSQL 40P01. 1020 is a snapshot conflict
    /// (`ER_CHECKREAD`) and takes the same arm as a deadlock. Retry the whole
    /// transaction up to [`DEADLOCK_RETRIES`] times inside the deadline, then
    /// answer UNAVAILABLE.
    Deadlock,
    /// MariaDB 1205, PostgreSQL 55P03. Answer UNAVAILABLE at once; no retry.
    LockTimeout,
}

impl Contention {
    /// How many times ADR-1616 retries the whole transaction for this class.
    pub const fn retries(self) -> u32 {
        match self {
            Self::Deadlock => DEADLOCK_RETRIES,
            Self::LockTimeout => 0,
        }
    }
}

/// Classify `error` under ADR-1616, on either engine.
pub fn classify(error: &sqlx::Error) -> Option<Contention> {
    let db = error.as_database_error()?;
    if let Some(my) = db.try_downcast_ref::<MySqlDatabaseError>() {
        return match my.number() {
            MARIADB_DEADLOCK | MARIADB_SNAPSHOT_CONFLICT => Some(Contention::Deadlock),
            MARIADB_LOCK_WAIT_TIMEOUT => Some(Contention::LockTimeout),
            _ => None,
        };
    }
    #[cfg(feature = "postgres")]
    if let Some(pg) = db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>() {
        return match pg.code() {
            PG_DEADLOCK => Some(Contention::Deadlock),
            PG_LOCK_NOT_AVAILABLE => Some(Contention::LockTimeout),
            _ => None,
        };
    }
    None
}
