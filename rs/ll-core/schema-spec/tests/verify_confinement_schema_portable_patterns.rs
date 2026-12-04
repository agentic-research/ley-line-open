//! `confinement.schema.json`'s patterns compile in every consumer's regex
//! engine, and say what the parser says.
//!
//! ## Why (beads `ley-line-open-db2172`, `ley-line-open-e0e595`)
//!
//! A consumer validating confinement/v1 documents in Go uses RE2, which has
//! no lookaround: a schema pattern with `(?=`, `(?!`, `(?<=` or `(?<!` does
//! not compile there, and the validator fails or skips the rule. JSON Schema
//! patterns are ECMA-262, so a backreference is out too. Two patterns used a
//! negative lookahead until the guestPath review; their RE2 forms replace
//! them. The `AbsolutePath` lookahead also missed a `..` first component
//! (`/../x`), which the parser refuses; the replacement refuses it as well.

use jsonschema::Validator;
use serde_json::{Value, json};

fn schema() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("confinement/v1/confinement.schema.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("schema")).expect("JSON")
}

fn patterns(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                match (key.as_str(), child) {
                    ("pattern", Value::String(pattern)) => out.push(pattern.clone()),
                    _ => patterns(child, out),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| patterns(item, out)),
        _ => {}
    }
}

#[test]
fn no_pattern_needs_lookaround_or_a_backreference() {
    let mut found = Vec::new();
    patterns(&schema(), &mut found);
    assert!(
        found.len() >= 5,
        "expected the schema's patterns, got {found:?}"
    );
    for pattern in &found {
        for construct in ["(?=", "(?!", "(?<=", "(?<!", "\\1", "\\k<"] {
            assert!(
                !pattern.contains(construct),
                "{pattern:?} uses {construct:?}, which RE2 (Go) does not compile"
            );
        }
    }
}

#[test]
fn a_leading_dot_dot_component_is_refused_like_any_other() {
    let validator = Validator::new(&schema()).expect("valid schema");
    let document =
        |path: &str| json!({"version": "cloister/confinement/v1", "fs": {"allow": [path]}});
    for refused in ["/..", "/../x", "/a/../x", "/a/.."] {
        assert!(
            validator.validate(&document(refused)).is_err(),
            "{refused:?} must be refused"
        );
    }
    for admitted in ["/", "/etc/hosts", "/var/lib/x/", "/..a", "/a/.b", "/a/./b"] {
        assert!(
            validator.validate(&document(admitted)).is_ok(),
            "{admitted:?} must be admitted"
        );
    }
}
