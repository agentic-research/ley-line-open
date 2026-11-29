//! `confinement/v1` §2 `guestState`: one operator-provisioned directory a
//! microVM workload keeps across runs, mounted at `/data`.
//!
//! ## Why (bead `ley-line-open-e0e595`, GitHub #600)
//!
//! A service that owns a database needs state that outlives its run. The
//! decision is a grant committed in the confinement digest: the issuer names
//! a namespace, the operator provisions its directory, and the document
//! carries the name only, never the operator's path. The extension is
//! additive within v1: a document without `guestState` digests as before.
//!
//! This test is the schema half of `test-vectors/manifest-guest-state.json`:
//! every input and canonical form satisfies the schema, every pinned
//! `confinementDigest` is BLAKE3-256 of its canonical bytes, and the schema
//! refuses every reject it marks. The implementation half is
//! `confinement_guest_state_vectors` in `leyline-runtime`.

use jsonschema::Validator;
use serde_json::Value;

fn spec_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("confinement/v1")
}

fn schema() -> Validator {
    let raw = std::fs::read_to_string(spec_dir().join("confinement.schema.json"))
        .expect("confinement/v1 ships confinement.schema.json");
    let value: Value = serde_json::from_str(&raw).expect("schema is valid JSON");
    Validator::new(&value).expect("schema is a valid JSON Schema")
}

fn vectors() -> Value {
    let raw = std::fs::read_to_string(spec_dir().join("test-vectors/manifest-guest-state.json"))
        .expect("the guest-state vector file");
    serde_json::from_str(&raw).expect("vector file is valid JSON")
}

fn entries<'a>(vectors: &'a Value, key: &str) -> &'a [Value] {
    vectors[key]
        .as_array()
        .unwrap_or_else(|| panic!("vector file must carry a `{key}` array"))
}

#[test]
fn every_case_digests_to_its_pin_and_satisfies_the_schema() {
    let validator = schema();
    let vectors = vectors();
    let cases = entries(&vectors, "cases");
    for case in cases {
        let name = case["name"].as_str().expect("every case is named");
        if let Err(error) = validator.validate(&case["input"]) {
            panic!("{name}/input does not satisfy the schema: {error}");
        }
        let canonical = case["canonical"].as_str().expect("canonical is a string");
        let parsed: Value = serde_json::from_str(canonical).expect("canonical is JSON");
        if let Err(error) = validator.validate(&parsed) {
            panic!("{name}/canonical does not satisfy the schema: {error}");
        }
        assert_eq!(
            case["confinementDigest"].as_str(),
            Some(format!("blake3-256:{}", blake3::hash(canonical.as_bytes()).to_hex()).as_str()),
            "{name}: the pinned confinementDigest is not BLAKE3-256 of the canonical \
             bytes beside it"
        );
    }
    assert!(cases.len() >= 2, "expected two cases, got {}", cases.len());
}

#[test]
fn the_schema_refuses_every_guest_state_reject() {
    let validator = schema();
    let vectors = vectors();
    let rejects = entries(&vectors, "rejects");
    for reject in rejects {
        let name = reject["name"].as_str().expect("every reject is named");
        assert_eq!(
            reject["schemaRefuses"].as_bool(),
            Some(true),
            "reject {name}: every guestState rule is one string pattern the schema states"
        );
        assert!(
            validator.validate(&reject["input"]).is_err(),
            "schema accepted reject {name}"
        );
    }
    assert!(rejects.len() >= 7, "expected seven rejects, got {}", rejects.len());
}
