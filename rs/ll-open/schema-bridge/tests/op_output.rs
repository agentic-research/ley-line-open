//! An op that names its reply gives its tool an `outputSchema` and closes its
//! input (cloister's ask 3); one that names none has neither.

use leyline_schema_bridge::{OutputFormat, emit};
use serde_json::{Value, json};

mod common;
use common::compile_schema;

fn tools() -> Value {
    let schema = compile_schema("op-output.capnp").unwrap();
    serde_json::from_str(&emit(&schema, OutputFormat::ToolDefs, "op-output").unwrap()).unwrap()
}

#[test]
fn a_declared_reply_is_the_tools_output_schema() {
    let tool = &tools()[0];
    assert_eq!(tool["name"], "lookup");
    let output = &tool["outputSchema"];
    // MCP 2025-11-25 requires the root to say it is an object.
    assert_eq!(output["type"], "object");
    assert_eq!(output["$ref"], "#/$defs/Found");
    let defs: Vec<&String> = output["$defs"].as_object().unwrap().keys().collect();
    let mut sorted = defs.clone();
    sorted.sort();
    assert_eq!(sorted, ["Color", "Found", "Owner", "Part"], "{output}");

    let output = jsonschema::validator_for(output).unwrap();
    let leaf = json!({ "within": [], "name": "leaf" });
    for (reply, conforms) in [
        (
            json!({ "color": "red", "parts": [{ "within": [leaf], "name": "root" }], "owner": { "name": "a", "mark": null } }),
            true,
        ),
        (
            json!({ "color": "red", "parts": [], "owner": { "name": "a", "mark": 0 } }),
            false,
        ),
        (json!({ "color": "blue", "parts": [], "none": null }), true),
        (
            json!({ "color": "green", "parts": [], "none": null }),
            false,
        ),
        (
            json!({ "color": "red", "parts": [{}], "none": null }),
            false,
        ),
        (json!({ "color": "red", "parts": [], "owner": {} }), false),
        (
            json!({ "color": "red", "parts": [], "none": null, "more": 1 }),
            false,
        ),
        (json!("red"), false),
    ] {
        assert_eq!(output.is_valid(&reply), conforms, "{reply}");
    }
}

#[test]
fn only_an_op_that_declares_its_reply_closes_its_input() {
    let tools = tools();
    assert_eq!(
        tools[0]["inputSchema"]["additionalProperties"],
        json!(false)
    );
    assert_eq!(tools[1]["name"], "ping");
    assert_eq!(tools[1].get("outputSchema"), None);
    assert_eq!(tools[1]["inputSchema"].get("additionalProperties"), None);
}

#[test]
fn a_reply_no_struct_declares_is_refused() {
    let schema = compile_schema("op-unknown-output.capnp").unwrap();
    let error = emit(&schema, OutputFormat::ToolDefs, "op")
        .unwrap_err()
        .to_string();
    assert!(error.contains("$Op output struct `Missing`"), "{error}");
}
