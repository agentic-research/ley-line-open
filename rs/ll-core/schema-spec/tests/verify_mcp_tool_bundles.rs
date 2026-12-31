//! `mcp-tool/v1/vectors/bundles.json` agrees with the rules of
//! `mcp-tool/v1/wire/meta-groups.md` §`bundles` (cloister's ask 24, bead
//! `ley-line-open-4e1efe`). The reader here is written from that section.

use serde_json::{Value, json};

/// The row a refusal names, if not the list itself, and the field, if not
/// the row itself.
type Refusal = (Option<usize>, Option<&'static str>);

const PUBLISHER: &str = "io.modelcontextprotocol.registry/publisher-provided";

fn images(document: &Value) -> Vec<&str> {
    let listed = document["packages"]
        .as_array()
        .or_else(|| document["_meta"][PUBLISHER]["artifacts"].as_array());
    let entries = listed.into_iter().flatten();
    entries
        .filter(|entry| entry["registryType"] == "oci")
        .filter_map(|entry| entry["identifier"].as_str())
        .collect()
}

fn read(document: &Value) -> Result<Value, Refusal> {
    let bundles = match &document["_meta"]["art.cloister/v1"]["bundles"] {
        Value::Null => return Ok(json!([])),
        Value::Array(rows) => rows,
        _ => return Err((None, None)),
    };
    let images = images(document);
    let mut names: Vec<&str> = Vec::new();
    let mut read = Vec::new();
    for (at, row) in bundles.iter().enumerate() {
        let row = row.as_object().ok_or((Some(at), None))?;
        let stated = |field: &'static str| {
            let text = row.get(field).and_then(Value::as_str);
            text.filter(|text| !text.is_empty())
                .ok_or((Some(at), Some(field)))
        };
        let name = stated("name")?;
        if names.contains(&name) {
            return Err((Some(at), Some("name")));
        }
        names.push(name);
        if !images.contains(&stated("package")?) {
            return Err((Some(at), Some("package")));
        }
        let mut kept = json!({ "name": name, "package": row["package"] });
        for field in ["tier", "kind", "httpPort", "ipcSocket"] {
            let Some(value) = row.get(field) else {
                continue;
            };
            let admitted = match field {
                "tier" => value == "hypervisor" || value == "cluster",
                "kind" => value == "workerd" || value == "external",
                "httpPort" => value.as_u64().is_some_and(|port| port <= 65535),
                _ => value.is_string(),
            };
            if !admitted {
                return Err((Some(at), Some(field)));
            }
            kept[field] = value.clone();
        }
        read.push(kept);
    }
    Ok(Value::Array(read))
}

#[test]
fn every_vector_reads_or_is_refused_as_it_says() {
    let vectors: Value =
        serde_json::from_str(include_str!("../mcp-tool/v1/vectors/bundles.json")).unwrap();
    for case in vectors["cases"].as_array().unwrap() {
        assert_eq!(
            read(&case["document"]).as_ref(),
            Ok(&case["bundles"]),
            "{}",
            case["name"]
        );
    }
    for reject in vectors["rejects"].as_array().unwrap() {
        let (row, field) = read(&reject["document"]).expect_err(reject["name"].as_str().unwrap());
        assert_eq!(
            (json!(row), json!(field)),
            (reject["row"].clone(), reject["field"].clone()),
            "{}",
            reject["name"]
        );
    }
}
