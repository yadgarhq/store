//! `SYSTEM_USER_ID` is the ADR-1623 system user. No database is needed.

#[test]
fn system_user_id_is_the_adr_1623_literal() {
    // S1b: yadgar_store::SYSTEM_USER_ID is a pub const &str equal to the literal.
    const ID: &str = yadgar_store::SYSTEM_USER_ID;
    assert_eq!(ID, "yadgar:user:01938a6e-2c00-7000-8000-000000000001");
}
