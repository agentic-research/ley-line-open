//! `_traits.capnp` says, for each field trait, what each output writes, and
//! the outputs write that (cloister's ask 19). The expectations are read from
//! the comments: a changed emitter or a changed comment fails here.

use leyline_schema_bridge::{OutputFormat, emit};
use serde_json::Value;

mod common;

const TRAITS: &str = include_str!("../../../ll-core/schema-spec/_traits.capnp");

const TARGETS: [(&str, OutputFormat); 4] = [
    ("JSON Schema", OutputFormat::JsonSchema),
    ("tooldefs", OutputFormat::ToolDefs),
    ("zod", OutputFormat::Zod),
    ("Go", OutputFormat::Go),
];

fn squeezed(text: &str) -> String {
    text.split_whitespace().collect()
}

/// What `_traits.capnp` says `target` writes for the trait whose comment
/// opens with `heading`: its bullet, with continuation lines joined.
fn documented(heading: &str, target: &str) -> String {
    let comment = TRAITS
        .split_once(&format!("# `{heading}`"))
        .unwrap_or_else(|| panic!("no comment for {heading}"))
        .1
        .split("\nannotation")
        .next()
        .unwrap();
    let bullet = comment
        .split_once(&format!("#   - {target}: "))
        .unwrap_or_else(|| panic!("{heading} does not say what {target} writes"))
        .1;
    let mut lines = bullet.lines();
    let mut text = lines.next().unwrap().to_owned();
    for more in lines.map_while(|line| line.strip_prefix("#     ")) {
        text = format!("{text} {more}");
    }
    text
}

/// Everything `output` says of `field`, but for its place in `required`:
/// the lines that name it, a doc comment above one included.
fn written(output: &str, field: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let mut text = String::new();
    for (at, line) in lines.iter().enumerate() {
        let name = line.trim_start().trim_start_matches('"');
        let names_it = name.get(..field.len()).is_some_and(|start| {
            start.eq_ignore_ascii_case(field)
                && !name[field.len()..].starts_with(char::is_alphanumeric)
        });
        if names_it {
            let above = lines[at - 1].trim_start();
            if above.starts_with("/**") || above.starts_with("//") {
                text += &squeezed(above);
            }
            text += &squeezed(line).trim_end_matches(',').to_lowercase();
        }
    }
    assert!(!text.is_empty(), "{field} is not in:\n{output}");
    text
}

/// The `required` list of the struct every output is taken from, for the
/// two outputs that have one.
fn required(format: OutputFormat, output: &str) -> Option<Vec<String>> {
    let schema = match format {
        OutputFormat::JsonSchema => {
            serde_json::from_str::<Value>(output).unwrap()["$defs"]["Traited"].take()
        }
        OutputFormat::ToolDefs => {
            serde_json::from_str::<Value>(output).unwrap()[0]["inputSchema"].take()
        }
        _ => return None,
    };
    Some(serde_json::from_value(schema["required"].clone()).unwrap())
}

#[test]
fn every_output_writes_what_the_trait_comments_say() {
    let schema = common::compile_schema("traits.capnp").unwrap();
    // The fixture's field for each trait, and what its placeholders stand for.
    for (heading, field, text) in [
        ("$Doc(text)", "documented", "DocText"),
        ("$Optional", "omittable", ""),
        ("$Default(json)", "defaulted", ""),
        ("$Map", "mapped", ""),
        ("$Position(n)", "placed", ""),
        ("$ValueName(text)", "named", "file"),
    ] {
        for (target, format) in TARGETS {
            let output = emit(&schema, format, "traits").unwrap();
            let says = documented(heading, target);
            let field_text = written(&output, field);
            let value = match (field, format) {
                ("omittable", _) => "string",
                (_, OutputFormat::Zod) => "z.boolean()",
                (_, OutputFormat::Go) => "bool",
                _ => r#"{ "type": "boolean" }"#,
            };

            let optional = says == "the field is left out of `required`";
            if let Some(required) = required(format, &output) {
                assert_eq!(
                    required.iter().any(|name| name == field),
                    !optional,
                    "{heading}, {target}: {required:?}"
                );
            }
            if optional || says.starts_with("nothing") {
                assert_eq!(
                    field_text.replace(field, "plain"),
                    written(&output, "plain"),
                    "{heading}: {target} writes something"
                );
                continue;
            }
            // Every literal the bullet quotes, but the names of traits.
            let literals: Vec<&str> = says
                .split('`')
                .skip(1)
                .step_by(2)
                .filter(|literal| !literal.starts_with('$'))
                .collect();
            assert!(!literals.is_empty(), "{heading}, {target}: {says}");
            for literal in literals {
                let literal = squeezed(
                    &literal
                        .replace("<text>", text)
                        .replace("<json>", r#""set""#)
                        .replace("<n>", "0")
                        .replace("<name>", field)
                        .replace("<T>", value),
                )
                .to_lowercase();
                assert!(
                    field_text.to_lowercase().contains(&literal),
                    "{heading}: {target} does not write {literal}: {field_text}"
                );
            }
        }
    }
}

#[test]
fn doc_reaches_a_struct_and_an_enum_and_not_an_enumerant() {
    let schema = common::compile_schema("traits.capnp").unwrap();
    for (target, format) in TARGETS {
        let output = emit(&schema, format, "traits").unwrap();
        // The struct, its one documented field, and (outside tooldefs, which
        // carries no definition this tool does not reach) the enum.
        let expected = if format == OutputFormat::ToolDefs {
            2
        } else {
            3
        };
        assert_eq!(
            output.matches("DocText").count(),
            expected,
            "{target}: {output}"
        );
        assert!(!output.contains("EnumerantText"), "{target}: {output}");
    }
}
