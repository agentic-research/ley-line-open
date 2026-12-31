// IR → MCP `tools/list` array (ley-line-open-beb8bb).
//
// The `JsonSchema` emitter produces a `$defs` bag of type schemas — one
// entry per struct. That is the wrong shape for an MCP tool registry: a
// registry is an ARRAY of `{name, description, inputSchema}` objects (and
// `outputSchema`, for an operation that declares its reply), one per
// operation. This emitter produces exactly that array so its
// output is "pluckable" into a consumer's `tools/list` response (rosary
// wraps it as `json!({ "tools": <array> })`).
//
//   [
//     {
//       "name": "rsry_bead_create",
//       "description": "<tool-level $Doc on the $Op struct>",
//       "inputSchema": {
//         "type": "object",
//         "properties": { "<field>": { "type": …, "description": …, "default": … }, … },
//         "required": ["<non-optional fields>"]
//       }
//     },
//     …
//   ]
//
// Which structs become tools: every struct carrying a `$Op` annotation
// (`_traits.capnp`), in IR declaration order (deterministic — no
// map-keyed serialization anywhere). The tool `name` is `OpInfo.name`
// verbatim (an explicit MCP name, not a fragile CamelCase→snake
// heuristic). The `inputSchema` is the object schema of the struct named
// by `OpInfo.input`, or the annotated struct itself when `input` is
// empty.
//
// An op that names its reply (`OpInfo.output`) is a contract on both sides:
// its tool carries an `outputSchema`, a `$ref` to the reply's definition with
// the definitions it reaches, and its `inputSchema` is closed
// (`additionalProperties: false`), as every nested object already is. MCP
// holds a server to the first: a tool that declares an `outputSchema` returns
// `structuredContent` that conforms to it.
//
// An op that names no reply carries neither, a divergence from the `$defs`
// emitter by design. MCP tool inputSchemas are open by convention (the live
// rosary registry omits `additionalProperties`); adding it would make a
// generated schema drift from every hand-written tool.
// Property/type/description/default rendering is shared verbatim with
// `json_schema` (`render_property`), so the two emitters can't drift on
// field-shape.

use std::fmt::Write as _;

use super::json_schema::{
    escape_json_string, render_definitions, render_property, render_reachable_definitions,
};
use crate::error::{Result, SchemaBridgeError};
use crate::ir::{OpInfo, Schema, Struct};

pub fn emit(schema: &Schema) -> Result<String> {
    let mut tools: Vec<String> = Vec::new();
    for s in &schema.structs {
        // Only `$Op`-annotated structs are tools; plain data structs are
        // skipped (they're referenced by tools' inputSchemas, not tools
        // themselves).
        if let Some(op) = &s.op {
            tools.push(render_tool(schema, s, op)?);
        }
    }

    if tools.is_empty() {
        return Ok("[]\n".to_owned());
    }
    let mut out = String::from("[\n");
    out.push_str(&tools.join(",\n"));
    out.push_str("\n]\n");
    Ok(out)
}

fn render_tool(schema: &Schema, op_struct: &Struct, op: &OpInfo) -> Result<String> {
    // The MCP tool name is `OpInfo.name`, used verbatim. An empty name
    // can't identify a tool — fail loud rather than emit a nameless entry.
    if op.name.is_empty() {
        return Err(SchemaBridgeError::unmapped(
            "$Op with empty `name` (tool-definitions needs an explicit MCP tool name)",
            format!("struct {}", op_struct.name),
        ));
    }
    // A tool must carry a description ($Doc on the $Op struct) — MCP's
    // tools/list surfaces it as load-bearing UX.
    let description = op_struct.doc.as_deref().ok_or_else(|| {
        SchemaBridgeError::SchemaShape(format!(
            "$Op struct `{}` has no `$Doc` — a tool-level description is required",
            op_struct.name
        ))
    })?;

    // Resolve the input struct: `OpInfo.input` names it, or (empty) the
    // annotated struct is itself the input shape.
    let input_struct = if op.input.is_empty() {
        op_struct
    } else {
        schema
            .find_struct(&op.input)
            .ok_or_else(|| SchemaBridgeError::UnresolvedReference {
                name: format!("$Op input struct `{}`", op.input),
                location: format!("struct {}", op_struct.name),
            })?
    };
    // An MCP inputSchema is a plain `type: object`; a union input would
    // need a top-level `oneOf`, which no rosary tool uses. Fail loud.
    if input_struct.union.is_some() {
        return Err(SchemaBridgeError::unmapped(
            "$Op input struct with a union (tool inputSchema must be a plain object)",
            format!("struct {}", input_struct.name),
        ));
    }

    let mut out = String::new();
    writeln!(out, "  {{").expect("write! to String is infallible");
    writeln!(out, r#"    "name": "{}","#, escape_json_string(&op.name))
        .expect("write! to String is infallible");
    writeln!(
        out,
        r#"    "description": "{}","#,
        escape_json_string(description)
    )
    .expect("write! to String is infallible");
    if !op.tags.is_empty() {
        let tags = op
            .tags
            .iter()
            .map(|tag| format!(r#""{}""#, escape_json_string(tag)))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(out, r#"    "_meta": {{"leyline.dev/cliTags": [{tags}]}},"#)
            .expect("write! to String is infallible");
    }
    writeln!(out, r#"    "inputSchema": {{"#).expect("write! to String is infallible");
    writeln!(out, r#"      "type": "object","#).expect("write! to String is infallible");

    if input_struct.fields.is_empty() {
        writeln!(out, r#"      "properties": {{}},"#).expect("write! to String is infallible");
    } else {
        writeln!(out, r#"      "properties": {{"#).expect("write! to String is infallible");
        let props: Vec<String> = input_struct
            .fields
            .iter()
            .map(|f| {
                format!(
                    "        \"{name}\": {prop}",
                    name = escape_json_string(&f.name),
                    prop = render_tool_property(f)
                )
            })
            .collect();
        out.push_str(&props.join(",\n"));
        out.push('\n');
        writeln!(out, "      }},").expect("write! to String is infallible");
    }

    // `required` is the non-`$Optional` field subset.
    let required: Vec<String> = input_struct
        .fields
        .iter()
        .filter(|f| !f.optional)
        .map(|f| format!("\"{}\"", escape_json_string(&f.name)))
        .collect();
    if input_struct
        .fields
        .iter()
        .any(|field| field.ty.reference().is_some())
    {
        let defs = render_definitions(schema)?;
        writeln!(out, r#"      "$defs": {{"#).expect("write! to String is infallible");
        out.push_str(&defs.join(",\n"));
        out.push('\n');
        writeln!(out, "      }},").expect("write! to String is infallible");
    }
    let required = required.join(", ");
    if op.output.is_empty() {
        // No `additionalProperties` key: this inputSchema is open (see header).
        writeln!(out, r#"      "required": [{required}]"#).expect("write! to String is infallible");
        writeln!(out, "    }}").expect("write! to String is infallible");
    } else {
        writeln!(out, r#"      "required": [{required}],"#)
            .expect("write! to String is infallible");
        writeln!(out, r#"      "additionalProperties": false"#)
            .expect("write! to String is infallible");
        writeln!(out, "    }},").expect("write! to String is infallible");
        out.push_str(&render_output_schema(schema, op_struct, &op.output)?);
    }
    write!(out, "  }}").expect("write! to String is infallible");
    Ok(out)
}

// `type` sits beside the `$ref` because MCP 2025-11-25 requires an
// `outputSchema` whose root says `"type": "object"`; every capnp struct,
// a union included, is a JSON object.
fn render_output_schema(schema: &Schema, op_struct: &Struct, output: &str) -> Result<String> {
    if schema.find_struct(output).is_none() {
        return Err(SchemaBridgeError::UnresolvedReference {
            name: format!("$Op output struct `{output}`"),
            location: format!("struct {}", op_struct.name),
        });
    }
    Ok(format!(
        r##"    "outputSchema": {{
      "type": "object",
      "$ref": "#/$defs/{}",
      "$defs": {{
{}
      }}
    }}
"##,
        escape_json_string(output),
        render_reachable_definitions(schema, output).join(",\n"),
    ))
}

fn render_tool_property(field: &crate::ir::StructField) -> String {
    let mut property = render_property(field);
    if let Some(position) = field.cli_position {
        property.pop();
        write!(property, r#", "x-leyline-cli-position": {position}}}"#)
            .expect("write! to String is infallible");
    }
    if let Some(value_name) = &field.cli_value_name {
        property.pop();
        write!(
            property,
            r#", "x-leyline-cli-value-name": "{}"}}"#,
            escape_json_string(value_name)
        )
        .expect("write! to String is infallible");
    }
    property
}
