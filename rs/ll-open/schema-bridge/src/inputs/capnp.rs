// Capnp → IR.
//
// Reads a `CodeGeneratorRequest` (as produced by `capnp compile -o<plugin>`)
// and lowers the subset we currently understand into IR. Anything we
// don't recognize becomes `SchemaBridgeError::UnmappedConstruct` —
// loud, immediate, build-breaking. See README §"Self-maintenance
// invariant".

use std::collections::HashMap;

use ::capnp::Word;
use ::capnp::private::layout::{PointerReader, StructReader};
use ::capnp::schema_capnp;
use ::capnp::traits::FromPointerReader;

use crate::error::{Result, SchemaBridgeError};
use crate::ir::{
    Const, ConstValue, Enum, FieldType, OpInfo, ScalarType, Schema, Struct, StructField, Union,
    UnionVariant,
};

// Wrapper that lets `any_pointer::Reader::get_as::<_>()` hand us back the
// underlying low-level `StructReader`. Used for decoding struct const
// values: capnp's `value::Reader::which()` returns `Struct(any_pointer)`
// without exposing the inner struct layout, so we peel it open and walk
// it ourselves using the declared field offsets. `any_pointer::Reader::reader`
// is `pub(crate)` so this wrapper is the supported escape hatch.
struct StructPeek<'a>(StructReader<'a>);
impl<'a> FromPointerReader<'a> for StructPeek<'a> {
    fn get_from_pointer(
        reader: &PointerReader<'a>,
        _default: Option<&'a [Word]>,
    ) -> ::capnp::Result<Self> {
        Ok(StructPeek(reader.get_struct(None)?))
    }
}

// Sentinel capnp uses for a field that is NOT part of a discriminated
// union. Capnp ABI: `Field.discriminantValue` is `0xffff` (== max u16)
// for non-union fields.
const NO_DISCRIMINANT: u16 = 0xffff;

// Annotation ids from capnp/compat/json.capnp (`@0x8ef99297a43a5e34`).
// These affect JSON encoding and so MUST either be honoured or fail
// loudly — silently ignoring `$flatten` would silently produce a zod
// schema that rejects the JSON capnp actually emits. None of cloister's
// capnp files use annotations today; if any get added, schema-bridge
// stops on this list and forces a decision (handle or remove).
const ANN_JSON_FLATTEN: u64 = 0x82d3e852af0336bf;
const ANN_JSON_DISCRIMINATOR: u64 = 0xcfa794e8d19a0162;
const ANN_JSON_NAME: u64 = 0xfa5b1fd61c2e7c3d;
const ANN_JSON_BASE64: u64 = 0xd7d879450a253e4b;
const ANN_JSON_HEX: u64 = 0xf061e22f0ae5c7b5;
const ANN_JSON_NOTIFICATION: u64 = 0xa0a054dea32fd98c;

fn annotation_kind(id: u64) -> String {
    match id {
        ANN_JSON_FLATTEN => "annotation `$Json.flatten`".to_owned(),
        ANN_JSON_DISCRIMINATOR => "annotation `$Json.discriminator`".to_owned(),
        ANN_JSON_NAME => "annotation `$Json.name`".to_owned(),
        ANN_JSON_BASE64 => "annotation `$Json.base64`".to_owned(),
        ANN_JSON_HEX => "annotation `$Json.hex`".to_owned(),
        ANN_JSON_NOTIFICATION => "annotation `$Json.notification`".to_owned(),
        other => format!("annotation @{other:#x}"),
    }
}

fn check_annotations(
    annotations: capnp::struct_list::Reader<'_, schema_capnp::annotation::Owned>,
    location: &str,
) -> Result<()> {
    if !annotations.is_empty() {
        let kind = annotation_kind(annotations.get(0).get_id());
        return Err(SchemaBridgeError::unmapped(kind, location));
    }
    Ok(())
}

// `_traits.capnp` annotation ids — MUST match the ordinals declared
// there. These are the annotations schema-bridge LOWERS (as opposed to
// the json.* ids above, which it rejects). Per ley-line-open-beb8bb.
const ANN_TRAITS_OP: u64 = 0xd3b652fd6a4debed;
const ANN_TRAITS_DOC: u64 = 0xd3b652fd6a4debee;
const ANN_TRAITS_OPTIONAL: u64 = 0xd3b652fd6a4debef;
const ANN_TRAITS_DEFAULT: u64 = 0xd3b652fd6a4debf0;
const ANN_TRAITS_MAP: u64 = 0xd3b652fd6a4debf1;
const ANN_TRAITS_POSITION: u64 = 0xd3b652fd6a4debf2;
const ANN_TRAITS_VALUE_NAME: u64 = 0xd3b652fd6a4debf3;

// An annotation id we don't lower → the same loud UnmappedConstruct the
// old blanket `check_annotations` produced, with the same `kind` string
// (so the json.* fail-fast tests keep asserting on it).
fn unmapped_annotation(id: u64, location: &str) -> SchemaBridgeError {
    SchemaBridgeError::unmapped(annotation_kind(id), location)
}

// Read a Text-typed annotation value (`$Doc`, `$Default`).
fn annotation_text(ann: schema_capnp::annotation::Reader<'_>, location: &str) -> Result<String> {
    use schema_capnp::value::Which as VW;
    match ann.get_value()?.which()? {
        VW::Text(t) => Ok(t?.to_str()?.to_owned()),
        _ => Err(SchemaBridgeError::SchemaShape(format!(
            "{location}: expected a Text annotation value"
        ))),
    }
}

struct FieldAnnotations {
    doc: Option<String>,
    optional: bool,
    default: Option<String>,
    // `$Map` — render this `List(Entry)` field as a string-keyed
    // dictionary rather than an array. See `_traits.capnp`.
    map: bool,
    cli_position: Option<u16>,
    cli_value_name: Option<String>,
}

// Lower the `_traits` annotations on a base data field: `$Doc`,
// `$Optional`, `$Default`. Any other annotation is a loud gap.
fn parse_field_annotations(
    annotations: capnp::struct_list::Reader<'_, schema_capnp::annotation::Owned>,
    location: &str,
) -> Result<FieldAnnotations> {
    let mut fa = FieldAnnotations {
        doc: None,
        optional: false,
        default: None,
        map: false,
        cli_position: None,
        cli_value_name: None,
    };
    for ann in annotations.iter() {
        match ann.get_id() {
            ANN_TRAITS_DOC => fa.doc = Some(annotation_text(ann, location)?),
            // `$Optional` is a Void annotation — presence is the signal.
            ANN_TRAITS_OPTIONAL => fa.optional = true,
            ANN_TRAITS_DEFAULT => fa.default = Some(annotation_text(ann, location)?),
            ANN_TRAITS_MAP => fa.map = true,
            ANN_TRAITS_POSITION => {
                let schema_capnp::value::Which::Uint16(position) = ann.get_value()?.which()? else {
                    return Err(SchemaBridgeError::SchemaShape(format!(
                        "{location}: expected a UInt16 position annotation value"
                    )));
                };
                fa.cli_position = Some(position);
            }
            ANN_TRAITS_VALUE_NAME => fa.cli_value_name = Some(annotation_text(ann, location)?),
            other => return Err(unmapped_annotation(other, location)),
        }
    }
    Ok(fa)
}

struct StructAnnotations {
    doc: Option<String>,
    op: Option<OpInfo>,
}

// Lower the `_traits` annotations on a struct node: `$Doc` and `$Op`.
fn parse_struct_annotations(
    annotations: capnp::struct_list::Reader<'_, schema_capnp::annotation::Owned>,
    location: &str,
) -> Result<StructAnnotations> {
    let mut sa = StructAnnotations {
        doc: None,
        op: None,
    };
    for ann in annotations.iter() {
        match ann.get_id() {
            ANN_TRAITS_DOC => sa.doc = Some(annotation_text(ann, location)?),
            ANN_TRAITS_OP => sa.op = Some(decode_op_info(ann, location)?),
            other => return Err(unmapped_annotation(other, location)),
        }
    }
    Ok(sa)
}

// Lower `$Doc` on an enum node. Other annotations are a loud gap.
fn parse_enum_doc(
    annotations: capnp::struct_list::Reader<'_, schema_capnp::annotation::Owned>,
    location: &str,
) -> Result<Option<String>> {
    let mut doc = None;
    for ann in annotations.iter() {
        match ann.get_id() {
            ANN_TRAITS_DOC => doc = Some(annotation_text(ann, location)?),
            other => return Err(unmapped_annotation(other, location)),
        }
    }
    Ok(doc)
}

// Enumerant annotations: `$Doc` is VALID per the vocabulary but NOT
// lowered — JSON Schema draft 2020-12 has no per-enum-value description
// slot, so there is nowhere to put it. Recognized-and-dropped (not a
// silent gap: any OTHER annotation still fails loud). Carry it the day a
// target grows a per-value doc slot.
fn check_enumerant_annotations(
    annotations: capnp::struct_list::Reader<'_, schema_capnp::annotation::Owned>,
    location: &str,
) -> Result<()> {
    for ann in annotations.iter() {
        match ann.get_id() {
            ANN_TRAITS_DOC => {}
            other => return Err(unmapped_annotation(other, location)),
        }
    }
    Ok(())
}

// Decode a `$Op(OpInfo)` struct-valued annotation. OpInfo is an
// all-pointer struct (`input @0`, `output @1`, `errors @2`, `name @3`, `tags @4` —
// all Text / List(Text)), so pointer-slot index == ordinal. We read the
// slots directly rather than looking up OpInfo's node: the layout is
// frozen by `_traits.capnp`'s append-only rule, and the annotation value
// carries only the wire bytes, not a node reference. Mirrors how
// `read_struct_slot` reads text/text-list off a StructReader.
fn decode_op_info(ann: schema_capnp::annotation::Reader<'_>, location: &str) -> Result<OpInfo> {
    use schema_capnp::value::Which as VW;
    let any = match ann.get_value()?.which()? {
        VW::Struct(any) => any,
        _ => {
            return Err(SchemaBridgeError::SchemaShape(format!(
                "{location}: $Op annotation value is not a struct"
            )));
        }
    };
    let StructPeek(sr) = any.get_as::<StructPeek>()?;
    Ok(OpInfo {
        input: read_op_text(&sr, 0)?,
        output: read_op_text(&sr, 1)?,
        errors: read_op_text_list(&sr, 2)?,
        name: read_op_text(&sr, 3)?,
        tags: read_op_text_list(&sr, 4)?,
    })
}

// Read a Text field from a pointer slot; a null pointer (unset field)
// yields "".
fn read_op_text(sr: &StructReader<'_>, ptr_offset: usize) -> Result<String> {
    let p = sr.get_pointer_field(ptr_offset);
    let t: ::capnp::text::Reader = FromPointerReader::get_from_pointer(&p, None)?;
    Ok(t.to_str()?.to_owned())
}

// Read a List(Text) field from a pointer slot; a null pointer yields [].
fn read_op_text_list(sr: &StructReader<'_>, ptr_offset: usize) -> Result<Vec<String>> {
    let p = sr.get_pointer_field(ptr_offset);
    let list: ::capnp::text_list::Reader = FromPointerReader::get_from_pointer(&p, None)?;
    let mut out = Vec::with_capacity(list.len() as usize);
    for entry in list.iter() {
        out.push(entry?.to_str()?.to_owned());
    }
    Ok(out)
}

pub fn parse(request: schema_capnp::code_generator_request::Reader<'_>) -> Result<Schema> {
    let nodes = request.get_nodes()?;

    // Pass 1: catalog every named-type node id → short name AND keep a
    // Reader handle for each node so group resolution can hop from
    // field.typeId back to the group's anonymous struct without
    // re-scanning the whole list. Capnp Readers are zero-cost views
    // into the message arena, so storing them in a HashMap is fine.
    let mut struct_names: HashMap<u64, String> = HashMap::new();
    let mut enum_names: HashMap<u64, String> = HashMap::new();
    let mut node_by_id: HashMap<u64, schema_capnp::node::Reader<'_>> = HashMap::new();
    for node in nodes.iter() {
        node_by_id.insert(node.get_id(), node);
        match node.which()? {
            schema_capnp::node::Which::Struct(_) => {
                // Group nodes have isGroup=true; only catalog real
                // top-level struct names. Anonymous group structs
                // have empty short names anyway, but skipping them
                // here keeps `struct_names` clean for ref resolution.
                let n = short_name(node)?;
                if !n.is_empty() {
                    struct_names.insert(node.get_id(), n);
                }
            }
            schema_capnp::node::Which::Enum(_) => {
                enum_names.insert(node.get_id(), short_name(node)?);
            }
            _ => {}
        }
    }

    // Pass 2: emit IR. Non-struct/non-enum top-level nodes are
    // tolerated only for `file` (the schema's own container);
    // anything else is an unmapped construct. Anonymous group nodes
    // (isGroup=true) are skipped at the top level because they're
    // owned by their parent struct, not first-class IR entities.
    let mut schema = Schema::new();
    // (struct name, field name, location) for every `$Map` field. Lowering
    // needs the Entry struct, which may be parsed after the field that
    // references it, so it happens in one pass at the end.
    let mut map_fields: Vec<(String, String, String)> = Vec::new();
    for node in nodes.iter() {
        let location = format!("node id={:x}", node.get_id());
        match node.which()? {
            schema_capnp::node::Which::File(_) => continue,
            schema_capnp::node::Which::Struct(s) => {
                if s.get_is_group() {
                    continue;
                }
                // Struct-level `$Doc`/`$Op` annotations are lowered
                // inside parse_struct; unknown annotations still fail
                // loud there.
                schema.structs.push(parse_struct(
                    node,
                    s,
                    &struct_names,
                    &enum_names,
                    &node_by_id,
                    &location,
                    &mut map_fields,
                )?);
            }
            schema_capnp::node::Which::Enum(e) => {
                // Enum `$Doc` is lowered inside parse_enum; unknown
                // annotations still fail loud there.
                schema.enums.push(parse_enum(node, e)?);
            }
            schema_capnp::node::Which::Interface(_) => {
                return Err(SchemaBridgeError::unmapped("interface", location));
            }
            schema_capnp::node::Which::Const(c) => {
                check_annotations(node.get_annotations()?, &location)?;
                schema.consts.push(parse_const(
                    node,
                    c,
                    &struct_names,
                    &enum_names,
                    &node_by_id,
                    &location,
                )?);
            }
            schema_capnp::node::Which::Annotation(_) => {
                // Top-level annotation DECLARATIONS (e.g. `annotation
                // package(file) :Text;` from an imported go.capnp).
                // These are metadata definitions — they declare what
                // annotations EXIST, not data we render. Skip them
                // outright; their uses on real nodes are gated
                // separately by `check_annotations`. Per cloister-77172d.
                continue;
            }
        }
    }

    lower_map_fields(&mut schema, &map_fields)?;
    Ok(schema)
}

/// Rewrite every `$Map`-annotated field from `List(Entry)` to `Map(value)`.
///
/// The shape is checked rather than assumed: the field must be a list of a
/// struct carrying exactly `key :Text` and `value :T`. Anything else is a
/// loud error, because a `$Map` on a field that is not entry-shaped is a
/// mistake in the schema and the alternative — quietly leaving it a list —
/// is the silent-fallback behaviour this crate exists to refuse.
fn lower_map_fields(schema: &mut Schema, map_fields: &[(String, String, String)]) -> Result<()> {
    for (struct_name, field_name, location) in map_fields {
        let entry_name = {
            let owner = schema
                .structs
                .iter()
                .find(|st| &st.name == struct_name)
                .ok_or_else(|| {
                    SchemaBridgeError::SchemaShape(format!(
                        "{location}: $Map on a field of unknown struct `{struct_name}`"
                    ))
                })?;
            let field = owner
                .fields
                .iter()
                .find(|f| &f.name == field_name)
                .ok_or_else(|| {
                    SchemaBridgeError::SchemaShape(format!(
                        "{location}: $Map field `{field_name}` vanished before lowering"
                    ))
                })?;
            match &field.ty {
                FieldType::List(inner) => match inner.as_ref() {
                    FieldType::StructRef(n) => n.clone(),
                    other => {
                        return Err(SchemaBridgeError::SchemaShape(format!(
                            "{location}: $Map requires List(Entry) where Entry is a struct of \
                             `key :Text` and `value :T`; this list holds {other:?}"
                        )));
                    }
                },
                other => {
                    return Err(SchemaBridgeError::SchemaShape(format!(
                        "{location}: $Map applies to a List(Entry) field; this field is {other:?}"
                    )));
                }
            }
        };

        let value_ty = {
            let entry = schema
                .structs
                .iter()
                .find(|st| st.name == entry_name)
                .ok_or_else(|| SchemaBridgeError::UnresolvedReference {
                    name: entry_name.clone(),
                    location: location.clone(),
                })?;
            let has_text_key = entry
                .fields
                .iter()
                .any(|f| f.name == "key" && matches!(f.ty, FieldType::Scalar(ScalarType::Text)));
            let value = entry.fields.iter().find(|f| f.name == "value");
            match (has_text_key, value) {
                (true, Some(v)) if entry.fields.len() == 2 => v.ty.clone(),
                _ => {
                    return Err(SchemaBridgeError::SchemaShape(format!(
                        "{location}: $Map entry struct `{entry_name}` must have exactly two \
                         fields, `key :Text` and `value :T`"
                    )));
                }
            }
        };

        let owner = schema
            .structs
            .iter_mut()
            .find(|st| &st.name == struct_name)
            .expect("located above");
        let field = owner
            .fields
            .iter_mut()
            .find(|f| &f.name == field_name)
            .expect("located above");
        field.ty = FieldType::Map(Box::new(value_ty));
    }
    Ok(())
}

fn parse_const<'a>(
    node: schema_capnp::node::Reader<'a>,
    c: schema_capnp::node::const_::Reader<'a>,
    struct_names: &HashMap<u64, String>,
    enum_names: &HashMap<u64, String>,
    node_by_id: &HashMap<u64, schema_capnp::node::Reader<'a>>,
    location: &str,
) -> Result<Const> {
    let name = short_name(node)?;
    let ty = field_type(c.get_type()?, struct_names, enum_names, location)?;
    let value = decode_value(
        c.get_value()?,
        &ty,
        struct_names,
        enum_names,
        node_by_id,
        location,
    )?;
    Ok(Const { name, ty, value })
}

// Decode a capnp `value::Reader` into our `ConstValue` IR. The `ty`
// parameter is the declared type of the const — required for list and
// struct values because their capnp-side value is an `any_pointer` and
// we need the element / field schema to walk it.
fn decode_value<'a>(
    value: schema_capnp::value::Reader<'a>,
    ty: &FieldType,
    struct_names: &HashMap<u64, String>,
    enum_names: &HashMap<u64, String>,
    node_by_id: &HashMap<u64, schema_capnp::node::Reader<'a>>,
    location: &str,
) -> Result<ConstValue> {
    use schema_capnp::value::Which as VW;
    match value.which()? {
        VW::Void(()) => Ok(ConstValue::Void),
        VW::Bool(b) => Ok(ConstValue::Bool(b)),
        VW::Int8(x) => Ok(ConstValue::Int(x as i64)),
        VW::Int16(x) => Ok(ConstValue::Int(x as i64)),
        VW::Int32(x) => Ok(ConstValue::Int(x as i64)),
        VW::Int64(x) => Ok(ConstValue::Int(x)),
        VW::Uint8(x) => Ok(ConstValue::UInt(x as u64)),
        VW::Uint16(x) => Ok(ConstValue::UInt(x as u64)),
        VW::Uint32(x) => Ok(ConstValue::UInt(x as u64)),
        VW::Uint64(x) => Ok(ConstValue::UInt(x)),
        VW::Float32(x) => Ok(ConstValue::Float(x as f64)),
        VW::Float64(x) => Ok(ConstValue::Float(x)),
        VW::Text(t) => Ok(ConstValue::Text(t?.to_str()?.to_owned())),
        VW::Data(_) => Err(SchemaBridgeError::unmapped("const :Data value", location)),
        VW::Enum(disc) => {
            let enum_name = match ty {
                FieldType::EnumRef(n) => n,
                _ => {
                    return Err(SchemaBridgeError::SchemaShape(format!(
                        "{location}: const value is Enum but declared type is {ty:?}"
                    )));
                }
            };
            // Resolve the discriminant to its variant name. Look up the
            // enum by its short name (matches what the IR carries).
            let variant = resolve_enum_variant(enum_name, disc, enum_names, node_by_id, location)?;
            Ok(ConstValue::Enum(variant))
        }
        VW::List(any_ptr) => decode_list_value(any_ptr, ty, location),
        VW::Struct(any_ptr) => {
            decode_struct_value(any_ptr, ty, struct_names, enum_names, node_by_id, location)
        }
        VW::Interface(()) | VW::AnyPointer(_) => Err(SchemaBridgeError::unmapped(
            "const value of interface/anyPointer type",
            location,
        )),
    }
}

// Walk capnp's enum-name → enum-id table to find the variant name at
// position `disc`. Falls back to a synthetic `Variant{disc}` only when
// the schema doesn't catalog the named enum — which shouldn't happen
// for legal capnp, but we degrade gracefully rather than panic.
fn resolve_enum_variant(
    enum_name: &str,
    disc: u16,
    enum_names: &HashMap<u64, String>,
    node_by_id: &HashMap<u64, schema_capnp::node::Reader<'_>>,
    location: &str,
) -> Result<String> {
    let id = enum_names
        .iter()
        .find_map(|(id, n)| (n == enum_name).then_some(*id))
        .ok_or_else(|| SchemaBridgeError::UnresolvedReference {
            name: format!("enum {enum_name}"),
            location: location.to_owned(),
        })?;
    let node = node_by_id
        .get(&id)
        .ok_or_else(|| SchemaBridgeError::UnresolvedReference {
            name: format!("enum node id={id:x}"),
            location: location.to_owned(),
        })?;
    let e = match node.which()? {
        schema_capnp::node::Which::Enum(e) => e,
        _ => {
            return Err(SchemaBridgeError::SchemaShape(format!(
                "{location}: id {id:x} is cataloged as enum but node is not"
            )));
        }
    };
    let enumerants = e.get_enumerants()?;
    let idx = disc as u32;
    if idx >= enumerants.len() {
        return Err(SchemaBridgeError::SchemaShape(format!(
            "{location}: enum discriminant {disc} out of range for {enum_name} \
             ({} variants)",
            enumerants.len()
        )));
    }
    Ok(enumerants.get(idx).get_name()?.to_str()?.to_owned())
}

fn decode_list_value(
    any_ptr: ::capnp::any_pointer::Reader<'_>,
    ty: &FieldType,
    location: &str,
) -> Result<ConstValue> {
    let elem_ty = match ty {
        FieldType::List(inner) => inner.as_ref(),
        _ => {
            return Err(SchemaBridgeError::SchemaShape(format!(
                "{location}: const value is List but declared type is {ty:?}"
            )));
        }
    };
    // Dispatch on element type. List-of-list and list-of-struct in const
    // values aren't on the cloister path today — surface them loudly so
    // the day someone writes one the codegen lights up rather than
    // silently emitting a wrong literal.
    match elem_ty {
        FieldType::Scalar(s) => decode_scalar_list(any_ptr, *s, location),
        FieldType::EnumRef(_) => Err(SchemaBridgeError::unmapped("const list of enum", location)),
        FieldType::StructRef(_) => Err(SchemaBridgeError::unmapped(
            "const list of struct",
            location,
        )),
        FieldType::List(_) => Err(SchemaBridgeError::unmapped("const list of list", location)),
        // A `$Map` field inside a const would need a literal dictionary,
        // which no schema needs yet. Loud rather than guessed, per the
        // crate's unmapped-construct invariant.
        FieldType::Map(_) => Err(SchemaBridgeError::unmapped("const list of map", location)),
    }
}

fn decode_scalar_list(
    any_ptr: ::capnp::any_pointer::Reader<'_>,
    scalar: ScalarType,
    location: &str,
) -> Result<ConstValue> {
    use ::capnp::primitive_list;
    use ::capnp::text_list;
    let out: Vec<ConstValue> = match scalar {
        ScalarType::Void => {
            return Err(SchemaBridgeError::unmapped("const list of Void", location));
        }
        ScalarType::Bool => {
            let l: primitive_list::Reader<bool> = any_ptr.get_as()?;
            l.iter().map(ConstValue::Bool).collect()
        }
        ScalarType::Int8 => any_ptr
            .get_as::<primitive_list::Reader<i8>>()?
            .iter()
            .map(|x| ConstValue::Int(x as i64))
            .collect(),
        ScalarType::Int16 => any_ptr
            .get_as::<primitive_list::Reader<i16>>()?
            .iter()
            .map(|x| ConstValue::Int(x as i64))
            .collect(),
        ScalarType::Int32 => any_ptr
            .get_as::<primitive_list::Reader<i32>>()?
            .iter()
            .map(|x| ConstValue::Int(x as i64))
            .collect(),
        ScalarType::Int64 => any_ptr
            .get_as::<primitive_list::Reader<i64>>()?
            .iter()
            .map(ConstValue::Int)
            .collect(),
        ScalarType::UInt8 => any_ptr
            .get_as::<primitive_list::Reader<u8>>()?
            .iter()
            .map(|x| ConstValue::UInt(x as u64))
            .collect(),
        ScalarType::UInt16 => any_ptr
            .get_as::<primitive_list::Reader<u16>>()?
            .iter()
            .map(|x| ConstValue::UInt(x as u64))
            .collect(),
        ScalarType::UInt32 => any_ptr
            .get_as::<primitive_list::Reader<u32>>()?
            .iter()
            .map(|x| ConstValue::UInt(x as u64))
            .collect(),
        ScalarType::UInt64 => any_ptr
            .get_as::<primitive_list::Reader<u64>>()?
            .iter()
            .map(ConstValue::UInt)
            .collect(),
        ScalarType::Float32 => any_ptr
            .get_as::<primitive_list::Reader<f32>>()?
            .iter()
            .map(|x| ConstValue::Float(x as f64))
            .collect(),
        ScalarType::Float64 => any_ptr
            .get_as::<primitive_list::Reader<f64>>()?
            .iter()
            .map(ConstValue::Float)
            .collect(),
        ScalarType::Text => {
            let l: text_list::Reader = any_ptr.get_as()?;
            let mut acc = Vec::with_capacity(l.len() as usize);
            for entry in l.iter() {
                acc.push(ConstValue::Text(entry?.to_str()?.to_owned()));
            }
            acc
        }
        ScalarType::Data => {
            return Err(SchemaBridgeError::unmapped("const list of Data", location));
        }
    };
    Ok(ConstValue::List(out))
}

// Decode a struct-typed const value. capnp gives us an `any_pointer`
// at the struct's wire layout; we walk the named struct's declared
// fields and read each slot directly from the underlying StructReader.
// Only scalar/text/enum/struct-ref/list-of-scalar fields are decoded
// here — anything else surfaces as `UnmappedConstruct` so future const
// schemas don't silently lose data.
fn decode_struct_value<'a>(
    any_ptr: ::capnp::any_pointer::Reader<'a>,
    ty: &FieldType,
    struct_names: &HashMap<u64, String>,
    enum_names: &HashMap<u64, String>,
    node_by_id: &HashMap<u64, schema_capnp::node::Reader<'a>>,
    location: &str,
) -> Result<ConstValue> {
    let struct_name = match ty {
        FieldType::StructRef(n) => n,
        _ => {
            return Err(SchemaBridgeError::SchemaShape(format!(
                "{location}: const value is Struct but declared type is {ty:?}"
            )));
        }
    };
    let struct_id = struct_names
        .iter()
        .find_map(|(id, n)| (n == struct_name).then_some(*id))
        .ok_or_else(|| SchemaBridgeError::UnresolvedReference {
            name: format!("struct {struct_name}"),
            location: location.to_owned(),
        })?;
    let struct_node =
        node_by_id
            .get(&struct_id)
            .ok_or_else(|| SchemaBridgeError::UnresolvedReference {
                name: format!("struct node id={struct_id:x}"),
                location: location.to_owned(),
            })?;
    let s = match struct_node.which()? {
        schema_capnp::node::Which::Struct(s) => s,
        _ => {
            return Err(SchemaBridgeError::SchemaShape(format!(
                "{location}: id {struct_id:x} cataloged as struct but node is not"
            )));
        }
    };

    let StructPeek(struct_reader) = any_ptr.get_as::<StructPeek>()?;

    let mut out: Vec<(String, ConstValue)> = Vec::new();
    for field in s.get_fields()?.iter() {
        let field_name = field.get_name()?.to_str()?.to_owned();
        let field_location = format!("{location} ({struct_name}.{field_name})");
        match field.which()? {
            schema_capnp::field::Which::Slot(slot) => {
                let field_ty =
                    field_type(slot.get_type()?, struct_names, enum_names, &field_location)?;
                let offset = slot.get_offset();
                let v = read_struct_slot(
                    &struct_reader,
                    &field_ty,
                    offset,
                    struct_names,
                    enum_names,
                    node_by_id,
                    &field_location,
                )?;
                out.push((field_name, v));
            }
            schema_capnp::field::Which::Group(_) => {
                return Err(SchemaBridgeError::unmapped(
                    "const struct value with group field",
                    field_location,
                ));
            }
        }
    }
    Ok(ConstValue::Struct(out))
}

// Read a single slot off a low-level StructReader by its capnp offset.
// Offset semantics differ per type: data fields index into the struct's
// data section (in units of the field's bit width); pointer fields
// index into the pointer section. This mirrors what generated capnp
// readers do internally — see schema_capnp.rs's `get_offset` callsites.
fn read_struct_slot<'a>(
    sr: &StructReader<'a>,
    field_ty: &FieldType,
    offset: u32,
    struct_names: &HashMap<u64, String>,
    enum_names: &HashMap<u64, String>,
    node_by_id: &HashMap<u64, schema_capnp::node::Reader<'a>>,
    location: &str,
) -> Result<ConstValue> {
    let off = offset as usize;
    match field_ty {
        // A dictionary-valued const would need a literal map; nothing
        // needs one yet, so it stays loud rather than being guessed.
        FieldType::Map(_) => Err(SchemaBridgeError::unmapped("const of map", location)),
        FieldType::Scalar(ScalarType::Void) => Ok(ConstValue::Void),
        FieldType::Scalar(ScalarType::Bool) => Ok(ConstValue::Bool(sr.get_bool_field(off))),
        FieldType::Scalar(ScalarType::Int8) => {
            Ok(ConstValue::Int(sr.get_data_field::<i8>(off) as i64))
        }
        FieldType::Scalar(ScalarType::Int16) => {
            Ok(ConstValue::Int(sr.get_data_field::<i16>(off) as i64))
        }
        FieldType::Scalar(ScalarType::Int32) => {
            Ok(ConstValue::Int(sr.get_data_field::<i32>(off) as i64))
        }
        FieldType::Scalar(ScalarType::Int64) => Ok(ConstValue::Int(sr.get_data_field::<i64>(off))),
        FieldType::Scalar(ScalarType::UInt8) => {
            Ok(ConstValue::UInt(sr.get_data_field::<u8>(off) as u64))
        }
        FieldType::Scalar(ScalarType::UInt16) => {
            Ok(ConstValue::UInt(sr.get_data_field::<u16>(off) as u64))
        }
        FieldType::Scalar(ScalarType::UInt32) => {
            Ok(ConstValue::UInt(sr.get_data_field::<u32>(off) as u64))
        }
        FieldType::Scalar(ScalarType::UInt64) => {
            Ok(ConstValue::UInt(sr.get_data_field::<u64>(off)))
        }
        FieldType::Scalar(ScalarType::Float32) => {
            Ok(ConstValue::Float(sr.get_data_field::<f32>(off) as f64))
        }
        FieldType::Scalar(ScalarType::Float64) => {
            Ok(ConstValue::Float(sr.get_data_field::<f64>(off)))
        }
        FieldType::Scalar(ScalarType::Text) => {
            let p = sr.get_pointer_field(off);
            // Text is stored as a list<byte> with a trailing NUL; the
            // text_list element type handles the slice -> &str cast.
            let t: ::capnp::text::Reader = FromPointerReader::get_from_pointer(&p, None)?;
            Ok(ConstValue::Text(t.to_str()?.to_owned()))
        }
        FieldType::Scalar(ScalarType::Data) => Err(SchemaBridgeError::unmapped(
            "const struct field of Data type",
            location,
        )),
        FieldType::EnumRef(enum_name) => {
            let disc = sr.get_data_field::<u16>(off);
            let variant = resolve_enum_variant(enum_name, disc, enum_names, node_by_id, location)?;
            Ok(ConstValue::Enum(variant))
        }
        FieldType::StructRef(_) => {
            // Recurse into the nested struct via its pointer slot.
            let p = sr.get_pointer_field(off);
            let any = ::capnp::any_pointer::Reader::new(p);
            // Re-route through decode_struct_value so the recursion uses
            // the same offset-driven decoder. decode_struct_value will
            // re-look-up the nested struct's fields by name.
            decode_struct_value(
                any,
                field_ty,
                struct_names,
                enum_names,
                node_by_id,
                location,
            )
        }
        FieldType::List(_) => {
            let p = sr.get_pointer_field(off);
            let any = ::capnp::any_pointer::Reader::new(p);
            decode_list_value(any, field_ty, location)
        }
    }
}

fn parse_enum(
    node: schema_capnp::node::Reader<'_>,
    e: schema_capnp::node::enum_::Reader<'_>,
) -> Result<Enum> {
    let name = short_name(node)?;
    let doc = parse_enum_doc(node.get_annotations()?, &format!("enum {name}"))?;
    let mut variants = Vec::new();
    for enumerant in e.get_enumerants()?.iter() {
        let v = enumerant.get_name()?.to_str()?.to_owned();
        check_enumerant_annotations(enumerant.get_annotations()?, &format!("enum {name}.{v}"))?;
        variants.push(v);
    }
    Ok(Enum {
        name,
        doc,
        variants,
    })
}

fn parse_struct<'a>(
    node: schema_capnp::node::Reader<'a>,
    s: schema_capnp::node::struct_::Reader<'a>,
    struct_names: &HashMap<u64, String>,
    enum_names: &HashMap<u64, String>,
    node_by_id: &HashMap<u64, schema_capnp::node::Reader<'a>>,
    location: &str,
    // `$Map` fields, appended as (struct, field, location). Lowered by
    // `lower_map_fields` once every struct exists.
    map_fields: &mut Vec<(String, String, String)>,
) -> Result<Struct> {
    let name = short_name(node)?;
    // Struct-level `$Doc`/`$Op`; unknown annotations fail loud.
    let sann = parse_struct_annotations(node.get_annotations()?, location)?;

    let mut fields = Vec::new();
    let mut union: Option<Union> = None;
    // Variants collected from fields that carry a non-sentinel
    // discriminant_value — only populated for anonymous-inline unions
    // (`struct Foo { union { … } }`, where the discriminator lives on
    // the parent struct itself rather than a nested group). Per
    // cloister-77172d.
    let is_anonymous_inline = s.get_discriminant_count() > 0;
    let mut inline_variants: Vec<UnionVariant> = Vec::new();

    for field in s.get_fields()?.iter() {
        let field_name = field.get_name()?.to_str()?.to_owned();
        let ordinal = field.get_code_order();
        let field_location = format!("{location} ({name}.{field_name})");

        // For anonymous-inline unions, a `discriminant_value !=
        // NO_DISCRIMINANT` marks the field as a variant of the
        // parent's union (vs a base field, which has
        // discriminant_value == NO_DISCRIMINANT). For named-group
        // unions, the discriminant_value on the parent struct's
        // group field is also NO_DISCRIMINANT (it's the group that
        // carries the discriminant_count, not the parent), so this
        // partitioning is only meaningful when is_anonymous_inline.
        let is_inline_variant =
            is_anonymous_inline && field.get_discriminant_value() != NO_DISCRIMINANT;

        match field.which()? {
            schema_capnp::field::Which::Slot(slot) => {
                let ty = field_type(slot.get_type()?, struct_names, enum_names, &field_location)?;
                if is_inline_variant {
                    check_union_variant_annotations(field.get_annotations()?, &field_location)?;
                    inline_variants.push(UnionVariant {
                        name: field_name,
                        ty,
                    });
                } else {
                    let fann = parse_field_annotations(field.get_annotations()?, &field_location)?;
                    // capnp's NATIVE default (`loud @0 :Bool = true`).
                    //
                    // `ley-line-open-f72fca`: this was never read, so
                    // `ley-line-open-8c00c6` — which fills every field with
                    // capnp's implicit default so appends stay
                    // backwards-compatible — substituted the TYPE's zero and
                    // emitted `.default(false)` for a field declared `= true`.
                    // Silently, and capnp has no linter to say otherwise.
                    //
                    // `had_explicit_default` is the discriminator: capnp always
                    // reports a defaultValue, so without it a declared `= false`
                    // is indistinguishable from an undeclared Bool.
                    let native_default = if slot.get_had_explicit_default() {
                        let decoded = decode_value(
                            slot.get_default_value()?,
                            &ty,
                            struct_names,
                            enum_names,
                            node_by_id,
                            &field_location,
                        )?;
                        Some(crate::outputs::json_schema::render_const_value(
                            &decoded,
                            &field_location,
                        )?)
                    } else {
                        None
                    };
                    fields.push(StructField {
                        name: field_name,
                        ordinal,
                        ty,
                        doc: fann.doc,
                        optional: fann.optional,
                        // Precedence: `$Default` annotation > capnp `= value` >
                        // the type's implicit zero (applied downstream by the
                        // emitters). An explicit annotation overrides the
                        // schema; the schema overrides the type.
                        default: fann.default.or(native_default),
                        cli_position: fann.cli_position,
                        cli_value_name: fann.cli_value_name,
                    });
                    if fann.map {
                        // Resolved after the walk: the Entry struct this
                        // field points at may not be parsed yet.
                        map_fields.push((
                            name.clone(),
                            fields.last().expect("just pushed").name.clone(),
                            field_location.clone(),
                        ));
                    }
                }
            }
            schema_capnp::field::Which::Group(g) => {
                // Group (named-union) fields don't carry the field
                // vocabulary — reject any annotation.
                check_annotations(field.get_annotations()?, &field_location)?;
                // A group field points at an anonymous struct node.
                // We only support the case where that node carries a
                // union (the `name :union { … }` sugar). Non-union
                // groups (plain field-namespacing groups) need a
                // separate emit shape and aren't used in cloister.
                let group_id = g.get_type_id();
                let group_node = node_by_id.get(&group_id).ok_or_else(|| {
                    SchemaBridgeError::UnresolvedReference {
                        name: format!("group node id={group_id:x}"),
                        location: field_location.clone(),
                    }
                })?;
                let group_struct = match group_node.which()? {
                    schema_capnp::node::Which::Struct(gs) => gs,
                    _ => {
                        return Err(SchemaBridgeError::SchemaShape(format!(
                            "group field {field_location} references non-struct node"
                        )));
                    }
                };
                if group_struct.get_discriminant_count() == 0 {
                    return Err(SchemaBridgeError::unmapped(
                        "non-union group",
                        field_location,
                    ));
                }
                if union.is_some() {
                    return Err(SchemaBridgeError::SchemaShape(format!(
                        "struct {name} has more than one union group; \
                         schema-bridge supports only one union per struct"
                    )));
                }
                union = Some(parse_union(
                    &field_name,
                    group_struct,
                    struct_names,
                    enum_names,
                    node_by_id,
                    &field_location,
                )?);
            }
        }
    }

    // Assemble the anonymous-inline union from collected variants, if
    // we saw a discriminant on the parent struct. Mutually exclusive
    // with the named-group case in the current IR. Cap'n Proto sets
    // discriminant_count at different levels for the two shapes.
    if is_anonymous_inline {
        if union.is_some() {
            return Err(SchemaBridgeError::SchemaShape(format!(
                "struct {name} has both an anonymous-inline union and a \
                 named-group union; schema-bridge supports only one union per struct"
            )));
        }
        union = Some(Union {
            discriminant_name: None,
            variants: inline_variants,
        });
    }

    // A positional argument names one slot on the command line; two fields
    // claiming the same slot leave a consumer no order to parse them in.
    let mut positions = std::collections::BTreeMap::new();
    for field in &fields {
        if let Some(position) = field.cli_position
            && let Some(earlier) = positions.insert(position, &field.name)
        {
            return Err(SchemaBridgeError::SchemaShape(format!(
                "struct {name}: fields {earlier} and {} both claim $Traits.position({position})",
                field.name
            )));
        }
    }

    Ok(Struct {
        name,
        doc: sann.doc,
        op: sann.op,
        fields,
        union,
    })
}

fn check_union_variant_annotations(
    annotations: capnp::struct_list::Reader<'_, schema_capnp::annotation::Owned>,
    location: &str,
) -> Result<()> {
    if annotations.iter().any(|ann| ann.get_id() == ANN_TRAITS_DOC) {
        return Err(SchemaBridgeError::SchemaShape(format!(
            "{location}: schema-bridge does not support $Traits.doc on union variants"
        )));
    }
    check_annotations(annotations, location)
}

fn parse_union<'a>(
    discriminant_name: &str,
    group: schema_capnp::node::struct_::Reader<'a>,
    struct_names: &HashMap<u64, String>,
    enum_names: &HashMap<u64, String>,
    node_by_id: &HashMap<u64, schema_capnp::node::Reader<'a>>,
    location: &str,
) -> Result<Union> {
    let mut variants = Vec::new();
    for field in group.get_fields()?.iter() {
        let variant_name = field.get_name()?.to_str()?.to_owned();
        let variant_location = format!("{location}.{variant_name}");

        check_union_variant_annotations(field.get_annotations()?, &variant_location)?;

        // Defensive: union variants always carry a discriminant value
        // (and non-variant fields shouldn't appear inside a union
        // group). If something with NO_DISCRIMINANT lands here, it's
        // a schema shape we don't understand.
        if field.get_discriminant_value() == NO_DISCRIMINANT {
            return Err(SchemaBridgeError::SchemaShape(format!(
                "field {variant_location} inside a union group has no \
                 discriminant value"
            )));
        }

        match field.which()? {
            schema_capnp::field::Which::Slot(slot) => {
                let ty = field_type(
                    slot.get_type()?,
                    struct_names,
                    enum_names,
                    &variant_location,
                )?;
                variants.push(UnionVariant {
                    name: variant_name,
                    ty,
                });
            }
            schema_capnp::field::Which::Group(_) => {
                // A union variant that is itself a group (sub-struct
                // of fields). Capnp permits this; we don't yet emit
                // it. Loud failure rather than silent.
                let _ = node_by_id; // (lookup deliberately unused here)
                return Err(SchemaBridgeError::unmapped(
                    "group variant inside union",
                    variant_location,
                ));
            }
        }
    }

    Ok(Union {
        discriminant_name: Some(discriminant_name.to_owned()),
        variants,
    })
}

fn field_type(
    ty: schema_capnp::type_::Reader<'_>,
    struct_names: &HashMap<u64, String>,
    enum_names: &HashMap<u64, String>,
    location: &str,
) -> Result<FieldType> {
    use schema_capnp::type_::Which as TW;
    let which = ty.which()?;
    Ok(match which {
        TW::Void(()) => FieldType::Scalar(ScalarType::Void),
        TW::Bool(()) => FieldType::Scalar(ScalarType::Bool),
        TW::Int8(()) => FieldType::Scalar(ScalarType::Int8),
        TW::Int16(()) => FieldType::Scalar(ScalarType::Int16),
        TW::Int32(()) => FieldType::Scalar(ScalarType::Int32),
        TW::Int64(()) => FieldType::Scalar(ScalarType::Int64),
        TW::Uint8(()) => FieldType::Scalar(ScalarType::UInt8),
        TW::Uint16(()) => FieldType::Scalar(ScalarType::UInt16),
        TW::Uint32(()) => FieldType::Scalar(ScalarType::UInt32),
        TW::Uint64(()) => FieldType::Scalar(ScalarType::UInt64),
        TW::Float32(()) => FieldType::Scalar(ScalarType::Float32),
        TW::Float64(()) => FieldType::Scalar(ScalarType::Float64),
        TW::Text(()) => FieldType::Scalar(ScalarType::Text),
        TW::Data(()) => FieldType::Scalar(ScalarType::Data),
        TW::Struct(s) => {
            let id = s.get_type_id();
            let name =
                struct_names
                    .get(&id)
                    .ok_or_else(|| SchemaBridgeError::UnresolvedReference {
                        name: format!("struct id={id:x}"),
                        location: location.to_owned(),
                    })?;
            FieldType::StructRef(name.clone())
        }
        TW::List(list) => {
            let elem = field_type(list.get_element_type()?, struct_names, enum_names, location)?;
            FieldType::List(Box::new(elem))
        }
        TW::Enum(e) => {
            let id = e.get_type_id();
            let name =
                enum_names
                    .get(&id)
                    .ok_or_else(|| SchemaBridgeError::UnresolvedReference {
                        name: format!("enum id={id:x}"),
                        location: location.to_owned(),
                    })?;
            FieldType::EnumRef(name.clone())
        }
        TW::Interface(_) => {
            return Err(SchemaBridgeError::unmapped(
                "interface (type ref)",
                location,
            ));
        }
        TW::AnyPointer(_) => {
            return Err(SchemaBridgeError::unmapped("anyPointer", location));
        }
    })
}

// Extract the unqualified name from a capnp node. `display_name` is the
// fully-qualified form like `"manifest/cli-config.capnp:EnabledItem"`;
// `display_name_prefix_length` marks where the filename ends.
fn short_name(node: schema_capnp::node::Reader<'_>) -> Result<String> {
    let display = node.get_display_name()?.to_str()?;
    let prefix = node.get_display_name_prefix_length() as usize;
    if prefix > display.len() {
        return Err(SchemaBridgeError::SchemaShape(format!(
            "display_name_prefix_length {prefix} exceeds display_name length {}",
            display.len()
        )));
    }
    Ok(display[prefix..].to_owned())
}
