//! The lookup decision (ADR-1051, yaadgaar #1167): a `LookupWrite` reads a
//! stored claim by key and decides it against a presented rpc and caller
//! fingerprint. It carries no request digest, so it is not `idem::claim`'s
//! decision: a stored claim with no caller fingerprint replays.
//!
//! Pure: no engine.

use yadgar_store::idem::{decide_lookup, Claimed};

const F1: [u8; 32] = [0x01; 32];
const F2: [u8; 32] = [0x02; 32];

#[test]
fn a_different_rpc_is_a_different_operation_before_any_fingerprint() {
    // Even with matching callers, the rpc decides first.
    let got = decide_lookup(
        "UpdateWikiPage",
        b"r".to_vec(),
        Some(&F1),
        "DeleteWikiPage",
        &F1,
    );
    assert_eq!(got, Claimed::DifferentOperation);
    let got = decide_lookup("UpdateWikiPage", b"r".to_vec(), None, "DeleteWikiPage", &F1);
    assert_eq!(got, Claimed::DifferentOperation);
}

#[test]
fn the_same_rpc_and_caller_replays_the_stored_response() {
    let got = decide_lookup(
        "DeleteWikiPage",
        b"stored".to_vec(),
        Some(&F1),
        "DeleteWikiPage",
        &F1,
    );
    assert_eq!(got, Claimed::Replay(b"stored".to_vec()));
}

#[test]
fn a_different_caller_differs() {
    let got = decide_lookup(
        "DeleteWikiPage",
        b"stored".to_vec(),
        Some(&F1),
        "DeleteWikiPage",
        &F2,
    );
    assert_eq!(got, Claimed::Differs);
}

#[test]
fn a_stored_claim_without_a_caller_replays() {
    // The claim's write carried no caller fingerprint; the lookup has no
    // request digest to fall back on, so there is nothing to compare.
    let got = decide_lookup(
        "DeleteWikiPage",
        b"stored".to_vec(),
        None,
        "DeleteWikiPage",
        &F2,
    );
    assert_eq!(got, Claimed::Replay(b"stored".to_vec()));
}
