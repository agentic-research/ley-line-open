//! The schema half of `confinement/v1/test-vectors/manifest-path.json`: a
//! path in a confinement document has one form (cloister's ask 4, bead
//! `ley-line-open-41297c`). `confinement_path_vectors` (leyline-runtime) is
//! the implementation half.

use jsonschema::Validator;
use serde_json::Value;

fn json(relative: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("confinement/v1")
        .join(relative);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn every_case_digests_to_its_pin_and_satisfies_the_schema() {
    let schema = Validator::new(&json("confinement.schema.json")).unwrap();
    let vectors = json("test-vectors/manifest-path.json");
    for case in vectors["cases"].as_array().unwrap() {
        let name = &case["name"];
        let canonical = case["canonical"].as_str().unwrap();
        assert!(schema.is_valid(&case["input"]), "{name}");
        assert!(
            schema.is_valid(&serde_json::from_str(canonical).unwrap()),
            "{name}"
        );
        assert_eq!(
            case["confinementDigest"],
            format!("blake3-256:{}", blake3::hash(canonical.as_bytes())),
            "{name}"
        );
    }
}

#[test]
fn the_schema_refuses_every_reject() {
    let schema = Validator::new(&json("confinement.schema.json")).unwrap();
    for reject in json("test-vectors/manifest-path.json")["rejects"]
        .as_array()
        .unwrap()
    {
        let name = &reject["name"];
        assert_eq!(reject["schemaRefuses"], true, "{name}");
        assert!(!schema.is_valid(&reject["input"]), "{name}");
    }
}
