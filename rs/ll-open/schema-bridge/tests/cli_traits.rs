use leyline_schema_bridge::{OutputFormat, emit};

mod common;
use common::compile_schema;

#[test]
fn cli_annotations_reach_tooldefs_and_zod_optional_types() {
    let schema = compile_schema("cli-traits.capnp").unwrap();
    let tools: serde_json::Value =
        serde_json::from_str(&emit(&schema, OutputFormat::ToolDefs, "cli-traits").unwrap())
            .unwrap();
    let tool = &tools[0];
    assert_eq!(tool["name"], "runtime_plan");
    assert_eq!(
        tool["_meta"]["leyline.dev/cliTags"],
        serde_json::json!(["standalone"])
    );
    let props = &tool["inputSchema"]["properties"];
    assert_eq!(props["bundle"]["x-leyline-cli-position"], 0);
    assert_eq!(props["config"]["x-leyline-cli-value-name"], "file");
    let zod = emit(&schema, OutputFormat::Zod, "cli-traits").unwrap();
    assert!(zod.contains("config?: string | undefined;"), "{zod}");
    assert!(zod.contains("config: z.string().optional()"), "{zod}");
}

#[test]
fn two_fields_claiming_one_position_are_refused() {
    let error = compile_schema("duplicate-position.capnp")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("fields from and to both claim $Traits.position(0)"),
        "{error}"
    );
}

#[test]
fn legal_capnp_union_shapes_get_named_generator_diagnostics() {
    let multi = compile_schema("multiple-unions.capnp")
        .unwrap_err()
        .to_string();
    assert!(
        multi.contains("schema-bridge supports only one union per struct"),
        "{multi}"
    );
    let doc = compile_schema("union-variant-doc.capnp")
        .unwrap_err()
        .to_string();
    assert!(
        doc.contains("schema-bridge does not support $Traits.doc on union variants"),
        "{doc}"
    );
}
