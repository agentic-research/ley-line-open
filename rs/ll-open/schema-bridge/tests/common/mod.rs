//! Compile a fixture schema with the `capnp` CLI, as a plugin receives it.

use std::path::Path;
use std::process::Command;

use capnp::message::ReaderOptions;
use capnp::schema_capnp;
use leyline_schema_bridge::{Schema, inputs};

pub fn compile_schema(
    file: &str,
) -> Result<Schema, leyline_schema_bridge::error::SchemaBridgeError> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let spec = crate_dir.join("../../ll-core/schema-spec");
    let fixture = crate_dir.join("tests/fixtures").join(file);
    let output = Command::new("capnp")
        .args(["compile", "-o-"])
        .arg(format!("-I{}", spec.display()))
        .arg(&fixture)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let message =
        capnp::serialize::read_message(output.stdout.as_slice(), ReaderOptions::new()).unwrap();
    let request = message
        .get_root::<schema_capnp::code_generator_request::Reader<'_>>()
        .unwrap();
    inputs::capnp::parse(request)
}
