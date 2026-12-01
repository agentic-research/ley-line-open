//! `verify_vectors_sha256` — walk every `VECTORS.sha256` file in the spec
//! tree and re-hash the listed vector files, asserting SHA-256 equality.
//!
//! Each capability that publishes conformance vectors ships one
//! `VECTORS.sha256` file; [`VECTORS_FILES`] lists them, and
//! `every_vectors_file_on_disk_is_listed` keeps that list complete.
//!
//! Each file uses the standard `sha256sum` line shape (`<hex>  <path>`),
//! where `<path>` is relative to the directory containing the
//! `VECTORS.sha256` file. Blank lines and `#`-comments are ignored so
//! future spec authors can annotate the pin file without breaking the
//! parser.
//!
//! Any drift between a pinned digest and the bytes on disk fails this
//! test — the same guarantee `shasum -a 256 -c VECTORS.sha256` gives
//! shell users, encoded so `cargo test -p leyline-schema-spec` enforces
//! it on every workspace test run.

use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

/// Every `VECTORS.sha256` file in the spec tree, expressed relative to
/// `CARGO_MANIFEST_DIR`. Extend this list when a new capability's spec
/// starts publishing pinned vectors.
const VECTORS_FILES: &[&str] = &[
    "credential-isolation/v1/VECTORS.sha256",
    "build-cache/v1/vectors/VECTORS.sha256",
    // Bead ley-line-open-a2f94f: kernel-confinement IDL, sibling to
    // credential-isolation/v1. Ships a canonical `ConfinementManifest`
    // JSON vector so two independent implementations reach the same
    // BLAKE3-256 digest under §6's canonical serialization rules.
    "confinement/v1/VECTORS.sha256",
    // Bead ley-line-open-f7d6cd: execution intent, resolved authority,
    // lifecycle, and terminal receipt carrier fixture.
    "execution/v1/VECTORS.sha256",
    // Bead ley-line-open-083344: leyline-net generic wire frames
    // (Manifest/ToolCall/ToolResult, schemas/net.capnp). Pins the 12
    // frame vectors in both byte forms (reference + strict canonical),
    // digests.json, and fixtures.capnp. The BLAKE3 half of the gate
    // lives in leyline-schema-capnp's tests/leyline_net_vectors.rs.
    "leyline-net/v1/test-vectors/VECTORS.sha256",
    "sigma/v1/VECTORS.sha256",
    // Bead ley-line-open-e9d940: the connection broker's input contract
    // (ADR-0046 Slice 1). The BLAKE3 half lives in verify_connections_digest.
    "connections/v1/VECTORS.sha256",
    // Bead ley-line-open-52c177: deployment configuration documents
    // (ADR-0049). The BLAKE3 half lives in verify_deployment_config_vectors.
    "deployment-config/v1/VECTORS.sha256",
];

#[test]
fn verify_vectors_sha256() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut checked = 0usize;

    for rel in VECTORS_FILES {
        let manifest_path = root.join(rel);
        let manifest_dir = manifest_path.parent().expect("manifest has a parent");
        let contents = fs::read_to_string(&manifest_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", manifest_path.display()));

        for (lineno, line) in contents.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (expected_hex, path_str) = split_sha256_line(trimmed).unwrap_or_else(|| {
                panic!(
                    "{}:{} — malformed sha256sum line: {trimmed:?}",
                    manifest_path.display(),
                    lineno + 1
                )
            });
            let vector_path = manifest_dir.join(path_str);
            let actual_hex = hash_file(&vector_path);
            assert_eq!(
                actual_hex,
                expected_hex.to_ascii_lowercase(),
                "sha256 mismatch for {} pinned by {}",
                vector_path.display(),
                manifest_path.display()
            );
            checked += 1;
        }
    }

    // Non-zero to catch a future refactor that empties the manifest list
    // or moves the manifest files out from under the crate root.
    assert!(
        checked > 0,
        "verify_vectors_sha256 found no vectors to check — did the spec tree move?"
    );
}

/// Every vector a pin file sits beside is pinned by it: each `*.json`
/// directly in the `test-vectors/` directory next to a listed
/// `VECTORS.sha256` appears on one of its lines. A vector added without a pin
/// would otherwise drift unchecked (the guestState review found
/// `manifest-guest-state.json` could have).
#[test]
fn every_vector_beside_a_pin_file_is_pinned() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut unpinned = Vec::new();
    for rel in VECTORS_FILES {
        let manifest_path = root.join(rel);
        let manifest_dir = manifest_path.parent().expect("manifest has a parent");
        let contents = fs::read_to_string(&manifest_path).expect("pin file");
        let pinned: Vec<PathBuf> = contents
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(split_sha256_line)
            .map(|(_, path)| manifest_dir.join(path))
            .collect();
        let vectors = manifest_dir.join("test-vectors");
        let Ok(entries) = fs::read_dir(&vectors) else {
            continue;
        };
        for entry in entries {
            let path = entry.expect("dir entry").path();
            if path.extension().is_some_and(|ext| ext == "json") && !pinned.contains(&path) {
                unpinned.push(path.display().to_string());
            }
        }
    }
    assert!(
        unpinned.is_empty(),
        "vectors with no SHA-256 pin: {unpinned:#?}"
    );
}

/// Every `VECTORS.sha256` file in the spec tree is in [`VECTORS_FILES`]: a
/// pin file the list misses would never be checked.
#[test]
fn every_vectors_file_on_disk_is_listed() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut on_disk = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in
            fs::read_dir(&dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|n| n == "VECTORS.sha256") {
                let rel = path.strip_prefix(&root).expect("under the crate root");
                on_disk.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    on_disk.sort();
    let mut listed: Vec<String> = VECTORS_FILES.iter().map(|s| s.to_string()).collect();
    listed.sort();
    assert_eq!(
        on_disk, listed,
        "VECTORS_FILES must list exactly the VECTORS.sha256 files in the spec tree"
    );
}

/// Split a `sha256sum` line into `(hex, path)`. The canonical shape is
/// `<64-hex>  <path>` (two spaces); we accept any run of whitespace to
/// stay forgiving of hand-edited pin files.
fn split_sha256_line(line: &str) -> Option<(&str, &str)> {
    let mut parts = line.splitn(2, char::is_whitespace);
    let hex = parts.next()?.trim();
    let path = parts.next()?.trim();
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    if path.is_empty() {
        return None;
    }
    Some((hex, path))
}

fn hash_file(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("read vector {}: {e}", path.display()));
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hex_lower(&hasher.finalize())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}
