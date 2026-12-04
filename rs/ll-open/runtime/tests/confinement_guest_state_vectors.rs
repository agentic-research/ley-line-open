//! The implementation half of `confinement/v1/test-vectors/manifest-guest-state.json`.
//!
//! ## Why (bead `ley-line-open-e0e595`, GitHub #600)
//!
//! A microVM service keeps state across runs only through a `guestState`
//! grant: one namespace the issuer chooses and the digest commits to, under a
//! directory the operator provisions. `ConfinementManifest` must reach the
//! canonical bytes and digests the spec pins and refuse every reject, naming
//! the clause.

use leyline_runtime::confinement::ConfinementManifest;
use serde_json::Value;

fn vectors() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../ll-core/schema-spec/confinement/v1/test-vectors/manifest-guest-state.json");
    let raw = std::fs::read_to_string(path).expect("the guest-state vector file");
    serde_json::from_str(&raw).expect("vector file is valid JSON")
}

fn section<'a>(vectors: &'a Value, key: &str) -> &'a [Value] {
    vectors[key]
        .as_array()
        .unwrap_or_else(|| panic!("vector file must carry `{key}`"))
}

#[test]
fn every_case_reaches_its_canonical_bytes_and_digest() {
    let vectors = vectors();
    for case in section(&vectors, "cases") {
        let name = case["name"].as_str().expect("named");
        let manifest = ConfinementManifest::parse(&case["input"].to_string())
            .unwrap_or_else(|error| panic!("case {name} must parse: {error}"));
        let canonical = manifest.to_canonical_json().expect("canonicalizes");
        assert_eq!(
            canonical,
            case["canonical"].as_str().expect("canonical"),
            "case {name}: canonical bytes differ from the vector"
        );
        assert_eq!(
            manifest.confinement_digest().expect("digests"),
            case["confinementDigest"].as_str().expect("digest"),
            "case {name}: confinementDigest differs from the vector"
        );
        assert_eq!(
            ConfinementManifest::parse(&canonical).expect("canonical parses"),
            manifest,
            "case {name}"
        );
    }
}

/// The vector file's meets: each computed in both operand orders reaches its
/// pinned canonical bytes and digest, and each refused pair is refused in
/// both orders, naming the clause.
#[test]
fn every_pinned_meet_and_refusal_holds_in_both_orders() {
    let vectors = vectors();
    let parse = |value: &Value| ConfinementManifest::parse(&value.to_string()).expect("operand");
    for meet in section(&vectors, "meets") {
        let name = meet["name"].as_str().expect("named");
        let (left, right) = (parse(&meet["left"]), parse(&meet["right"]));
        for result in [left.meet(&right), right.meet(&left)] {
            let result = result.unwrap_or_else(|error| panic!("meet {name}: {error}"));
            assert_eq!(
                result.to_canonical_json().unwrap(),
                meet["canonical"].as_str().unwrap(),
                "{name}"
            );
            assert_eq!(
                result.confinement_digest().unwrap(),
                meet["confinementDigest"].as_str().unwrap(),
                "{name}"
            );
        }
    }
    for refusal in section(&vectors, "meetRefusals") {
        let name = refusal["name"].as_str().expect("named");
        let naming = refusal["refusedNaming"].as_str().expect("refusedNaming");
        let (left, right) = (parse(&refusal["left"]), parse(&refusal["right"]));
        for result in [left.meet(&right), right.meet(&left)] {
            let error = result.expect_err(name);
            assert!(error.to_string().contains(naming), "{name}: {error}");
        }
    }
}

/// §7 "Meet": `guestState` has no meet of its own, so two documents meet
/// only when they carry the same namespace, or neither does.
#[test]
fn guest_state_meets_only_an_equal_guest_state() {
    let service = ConfinementManifest::new()
        .with_guest_state("service")
        .unwrap();
    assert_eq!(service.meet(&service).unwrap(), service);
    for other in [
        ConfinementManifest::new(),
        ConfinementManifest::new()
            .with_guest_state("other")
            .unwrap(),
    ] {
        let error = service.meet(&other).expect_err("unequal guestState");
        assert!(error.to_string().contains("guestState"), "{error}");
        let error = other.meet(&service).expect_err("unequal guestState");
        assert!(error.to_string().contains("guestState"), "{error}");
    }
}

#[test]
fn every_reject_is_refused_naming_the_clause() {
    let vectors = vectors();
    for reject in section(&vectors, "rejects") {
        let name = reject["name"].as_str().expect("named");
        let error = ConfinementManifest::parse(&reject["input"].to_string())
            .expect_err(&format!("reject {name} must be refused"));
        assert!(
            error.to_string().contains("guestState"),
            "reject {name}: the refusal must name guestState: {error}"
        );
    }
}
