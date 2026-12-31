//! An integer is bounded by its capnp width in both outputs that validate
//! (cloister's ask 18): a UInt16 port of 70000 is refused where the document
//! is read. The zod half of `fixtures/integer-bounds.json` runs in
//! `tools/zod_typecheck.sh`, which has zod.

use leyline_schema_bridge::{OutputFormat, emit};
use serde_json::{Value, json};

mod common;

fn schema() -> jsonschema::Validator {
    let schema = common::compile_schema("integers.capnp").unwrap();
    let mut document: Value =
        serde_json::from_str(&emit(&schema, OutputFormat::JsonSchema, "integers").unwrap())
            .unwrap();
    document["$ref"] = json!("#/$defs/Integers");
    // One field per case: the rest are not what is under test.
    document["$defs"]["Integers"]["required"] = json!([]);
    jsonschema::validator_for(&document).unwrap()
}

#[test]
fn json_schema_admits_each_width_to_its_bounds_and_no_further() {
    let schema = schema();
    let vectors: Value =
        serde_json::from_str(include_str!("fixtures/integer-bounds.json")).unwrap();
    for (field, range) in vectors["fields"].as_object().unwrap() {
        let bound = |name: &str| range[name].as_i64().unwrap();
        for (value, admitted) in [
            (bound("min"), true),
            (bound("max"), true),
            (bound("min") - 1, false),
            (bound("max") + 1, false),
        ] {
            assert_eq!(
                schema.is_valid(&json!({ field: value })),
                admitted,
                "{field} = {value}"
            );
        }
    }
    assert!(schema.is_valid(&json!({ "each": [0, 65535] })));
    assert!(!schema.is_valid(&json!({ "each": [65536] })));
}

/// A 64-bit field is a number in its exact range, or the decimal string
/// capnp's JSON encoding writes for it.
#[test]
fn json_schema_admits_a_64_bit_field_in_both_its_forms() {
    let schema = schema();
    for (field, value, admitted) in [
        ("i64", json!(i64::MIN), true),
        ("i64", json!(i64::MAX), true),
        ("i64", json!(u64::MAX / 2 + 1), false),
        ("i64", json!(-1e19), false),
        ("i64", json!(i64::MIN.to_string()), true),
        ("i64", json!(i64::MAX.to_string()), true),
        ("i64", json!("-0"), false),
        ("u64", json!(0), true),
        ("u64", json!(u64::MAX), true),
        ("u64", json!(-1), false),
        ("u64", json!(1.9e19), false),
        ("u64", json!("0"), true),
        ("u64", json!(u64::MAX.to_string()), true),
        ("u64", json!("-1"), false),
        ("u64", json!("007"), false),
        ("u64", json!("1e3"), false),
        ("u64", json!(""), false),
        // Only a 64-bit field has a string form.
        ("u32", json!("1"), false),
    ] {
        assert_eq!(
            schema.is_valid(&json!({ field: value })),
            admitted,
            "{field} = {value}"
        );
    }
}
