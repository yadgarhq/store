//! `ClaimTable::new` accepts only a plain identifier. No database is needed.

fn accepted(name: &str) -> String {
    use yadgar_store::idem::ClaimTable;
    match ClaimTable::new(name) {
        Ok(table) => table.name().to_string(),
        Err(_) => panic!("ClaimTable::new({name:?}) was refused, expected Ok"),
    }
}

fn refused(name: &str) -> bool {
    use yadgar_store::idem::{ClaimTable, IdemError};
    matches!(ClaimTable::new(name), Err(IdemError::InvalidTable(_)))
}

#[test]
fn plain_name_is_accepted_and_kept() {
    // AC10: main, ClaimTable::new("tag_write") is Ok and .name() == "tag_write".
    assert_eq!(accepted("tag_write"), "tag_write");
    // AC10: triangulation, a different valid name comes back unchanged.
    assert_eq!(accepted("claims_2"), "claims_2");
}

#[test]
fn length_and_first_char_boundaries_are_accepted() {
    // AC10: boundary, "_t" is Ok (underscore first).
    assert_eq!(accepted("_t"), "_t");
    // AC10: boundary, "t1" is Ok (digit after the first char).
    assert_eq!(accepted("t1"), "t1");
    // AC10: boundary, 64 chars is Ok.
    let max = "a".repeat(64);
    assert_eq!(accepted(&max), max);
    // AC10: triangulation, a single letter and a lone underscore are Ok.
    assert_eq!(accepted("z"), "z");
    assert_eq!(accepted("_"), "_");
}

#[test]
fn listed_bad_names_are_refused() {
    let backtick = char::from(0x60u8);
    let injected = format!("tag_write{backtick}");
    let too_long = "a".repeat(65);
    let cases: Vec<(&str, &str)> = vec![
        ("empty", ""),
        ("65 chars", too_long.as_str()),
        ("digit first", "1tag"),
        ("hyphen", "tag-write"),
        ("uppercase", "Tag_Write"),
        ("space", "tag write"),
        ("dot", "tag.write"),
        ("sql injection", "tag_write; DROP TABLE t"),
        ("trailing backtick", injected.as_str()),
    ];
    for (label, name) in cases {
        // AC10: refusal, each listed name is Err(InvalidTable(_)).
        assert!(refused(name), "{label}: {name:?} was not refused");
    }
}

#[test]
fn other_bad_names_are_refused() {
    // AC10: triangulation of refusal, other names outside the grammar.
    let cases = [
        "9",
        "_t-",
        "t$",
        "tag/write",
        "TAG",
        "Tagwrite",
        "Z",
        "tagé",
        "tag\n",
        "a.b",
        "t;",
        "(t)",
    ];
    for name in cases {
        assert!(refused(name), "{name:?} was not refused");
    }
    // AC10: first char must be a-z or _, so an upper-case first letter alone is refused.
    assert!(refused("Tagwrite"));
    // AC10: triangulation of the length bound, 100 chars is refused.
    assert!(refused(&"b".repeat(100)));
}
