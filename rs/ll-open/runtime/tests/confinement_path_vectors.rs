//! The implementation half of `confinement/v1/test-vectors/manifest-path.json`
//! (cloister's ask 4, bead `ley-line-open-41297c`): what the schema refuses of
//! a path, `ConfinementManifest` refuses too, naming the clause.

use leyline_runtime::confinement::ConfinementManifest;
use serde_json::Value;

fn vectors() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../ll-core/schema-spec/confinement/v1/test-vectors/manifest-path.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn every_case_reaches_its_canonical_bytes_and_digest() {
    for case in vectors()["cases"].as_array().unwrap() {
        let name = &case["name"];
        let manifest = ConfinementManifest::parse(&case["input"].to_string())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(
            case["canonical"],
            manifest.to_canonical_json().unwrap(),
            "{name}"
        );
        assert_eq!(
            case["confinementDigest"],
            manifest.confinement_digest().unwrap(),
            "{name}"
        );
    }
}

#[test]
fn every_reject_is_refused_naming_its_clause() {
    for reject in vectors()["rejects"].as_array().unwrap() {
        let name = &reject["name"];
        let clause = if reject["input"].get("fs").is_some() {
            "§2 fs.allow path"
        } else {
            "§6 unixSocket.allow path"
        };
        let error =
            ConfinementManifest::parse(&reject["input"].to_string()).expect_err(&name.to_string());
        assert!(error.to_string().contains(clause), "{name}: {error}");
    }
}
