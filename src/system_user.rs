//! The fixed system user that owns every seeded row (ADR-1623).

/// The owner of every seeded row, at every owner level, in every module.
///
/// ADR-1623: `owner_user_id` and `created_by` of each seeded row are this
/// literal. It is declared once, here, and is never derived. The owner field
/// never decides who governs a row; the level and `origin` decide that.
pub const SYSTEM_USER_ID: &str = "yadgar:user:01938a6e-2c00-7000-8000-000000000001";
