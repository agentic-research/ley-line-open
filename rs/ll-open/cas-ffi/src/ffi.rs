//! C FFI for `leyline-cas-ffi`.
//!
//! Follows the `leyline-sign` (rs/ll-open/sign/src/ffi.rs) pattern:
//! buffer-based API, return conventions:
//! - `>= 0`: bytes written to output buffer (always 32 for hash fns)
//! - `-1`:  error (null pointer, output buffer too small; for
//!   `leyline_derive_key` also an empty or non-UTF-8 context)

use leyline_core::partition::{Domain, Entry, PartitionSpec};
use leyline_core::substrate::{ContentAddressed, Hash, derive_key};
use leyline_ffi_helpers::{c_input, c_output};

/// Compute the substrate hash (BLAKE3-256) of `in_ptr..in_ptr+in_len`
/// and write the 32-byte digest into `out_buf`.
///
/// **Substrate guarantee**: the algorithm is BLAKE3 per Σ §3.4. This
/// FFI is the consumer-side entry point that delegates to
/// `leyline-core::ContentAddressed for [u8]` — every consumer (cloister
/// today, future cross-runtime callers later) computes the same bytes
/// for the same input, byte-for-byte across language boundaries.
///
/// Returns `32` on success (bytes written), `-1` on error (null
/// pointer in any argument, or `out_len < 32`).
///
/// # Safety
///
/// - `in_ptr` MUST be non-null and point to a readable buffer of at
///   least `in_len` bytes. `in_len == 0` is allowed; `in_ptr` must
///   still be non-null (empty slices have a non-null sentinel pointer
///   in well-behaved callers).
/// - `out_buf` MUST be non-null and writable for at least 32 bytes.
/// - The input and output buffers MUST NOT overlap. (Hashing reads
///   the input twice in some BLAKE3 micro-arch paths; aliased buffers
///   are UB.)
#[unsafe(no_mangle)]
pub unsafe extern "C" fn leyline_hash_bytes(
    in_ptr: *const u8,
    in_len: usize,
    out_buf: *mut u8,
    out_len: usize,
) -> i32 {
    // SAFETY: input pointer valid for in_len bytes per outer fn's
    // # Safety docstring; delegated to `c_input`.
    let Some(input) = (unsafe { c_input(in_ptr, in_len) }) else {
        return -1;
    };
    let h = input.hash();
    // SAFETY: out_buf writable for out_len bytes per outer fn's # Safety
    // docstring; delegated to `c_output`.
    unsafe { c_output(h.as_bytes(), out_buf, out_len) }
}

/// Compute BLAKE3 `derive_key(context, input)` and write the 32-byte key
/// into `out_buf`: the keyed primitive under every keyed Σ construction,
/// delegated to `leyline-core::substrate::derive_key` (bead
/// `ley-line-open-12e252`; the prerequisite of run-id v2, ADR-0047 D-i).
///
/// `context` is the construction's context string: `ctx_len` bytes of
/// UTF-8, not NUL-terminated. An empty context names no construction and
/// is refused, as is a context that is not UTF-8 (BLAKE3 defines the
/// context as a string). Pinned by the `deriveKey` cases of
/// `schema-spec/sigma/v1/test-vectors/constructions.json`, which are
/// BLAKE3's own published vectors.
///
/// Returns `32` on success (bytes written), `-1` on error (a null pointer
/// in any argument, an empty or non-UTF-8 context, or `out_len < 32`). On
/// error nothing is written.
///
/// # Safety
///
/// - `ctx_ptr` MUST be non-null and point to a readable buffer of at
///   least `ctx_len` bytes.
/// - `in_ptr` MUST be non-null and point to a readable buffer of at
///   least `in_len` bytes. `in_len == 0` is allowed; `in_ptr` must still
///   be non-null.
/// - `out_buf` MUST be non-null and writable for at least `out_len` bytes.
/// - The output buffer MUST NOT overlap either input buffer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn leyline_derive_key(
    ctx_ptr: *const u8,
    ctx_len: usize,
    in_ptr: *const u8,
    in_len: usize,
    out_buf: *mut u8,
    out_len: usize,
) -> i32 {
    // SAFETY: context pointer valid for ctx_len bytes per outer fn's
    // # Safety docstring; delegated to `c_input`.
    let Some(context) = (unsafe { c_input(ctx_ptr, ctx_len) }) else {
        return -1;
    };
    let Ok(context) = std::str::from_utf8(context) else {
        return -1;
    };
    if context.is_empty() {
        return -1;
    }
    // SAFETY: input pointer valid for in_len bytes per outer fn's
    // # Safety docstring; delegated to `c_input`.
    let Some(input) = (unsafe { c_input(in_ptr, in_len) }) else {
        return -1;
    };
    let key = derive_key(context, input);
    // SAFETY: out_buf writable for out_len bytes per outer fn's # Safety
    // docstring; delegated to `c_output`.
    unsafe { c_output(key.as_bytes(), out_buf, out_len) }
}

/// Allocate a byte buffer. Release it with `leyline_cas_free`.
// SAFETY: `no_mangle` exports this symbol under its own name; no other
// item in the linked artifact defines `leyline_cas_alloc`.
#[unsafe(no_mangle)]
pub extern "C" fn leyline_cas_alloc(size: usize) -> *mut u8 {
    let mut buffer = Vec::<u8>::with_capacity(size);
    let ptr = buffer.as_mut_ptr();
    core::mem::forget(buffer);
    ptr
}

/// Release a byte buffer allocated by `leyline_cas_alloc`.
///
/// # Safety
/// A non-null `ptr` must come from `leyline_cas_alloc(size)` and may be
/// freed only once. The size must equal the original allocation size.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn leyline_cas_free(ptr: *mut u8, size: usize) {
    if !ptr.is_null() && size != 0 {
        // SAFETY: the caller supplies the original pointer and capacity.
        unsafe { drop(Vec::from_raw_parts(ptr, 0, size)) };
    }
}

/// Compute the declared partition address via `PartitionSpec::address`.
///
/// Spec bytes are the domain tag (1 for ByteStream, 2 for ChunkSet, 3
/// for RowSet), canonical version (u32 LE), and the UTF-8 scheme and raw
/// parameters, each prefixed by a u64 LE byte length. Entry bytes are
/// the count (u64 LE) followed by that many records of address (32 bytes),
/// a (u64 LE), and b (u64 LE).
///
/// ByteStream commits to the entries in the order given. ChunkSet and
/// RowSet are sets: the fold sorts whole entries first, so any enumeration
/// order gives one address, while each entry's a and b stay committed.
///
/// Returns 32 on success. Returns -1 on malformed input or an invalid
/// output argument, leaving the output untouched.
///
/// # Safety
/// Every non-null input pointer must be readable for its declared length.
/// A non-null output pointer must be writable for its declared length and
/// must not overlap either input.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn leyline_partition_address(
    spec_ptr: *const u8,
    spec_len: usize,
    entries_ptr: *const u8,
    entries_len: usize,
    out_buf: *mut u8,
    out_len: usize,
) -> i32 {
    // SAFETY: the caller guarantees that non-null inputs are readable.
    let (Some(spec), Some(entries)) = (unsafe {
        (
            c_input(spec_ptr, spec_len),
            c_input(entries_ptr, entries_len),
        )
    }) else {
        return -1;
    };
    let (Some(spec), Some(entries)) = (decode_partition_spec(spec), decode_entries(entries)) else {
        return -1;
    };
    let address = spec.address(&entries);
    // SAFETY: the caller guarantees writable, non-overlapping output.
    unsafe { c_output(address.as_bytes(), out_buf, out_len) }
}

fn decode_partition_spec(bytes: &[u8]) -> Option<PartitionSpec> {
    let (tag, bytes) = bytes.split_first()?;
    let domain = match tag {
        1 => Domain::ByteStream,
        2 => Domain::ChunkSet,
        3 => Domain::RowSet,
        _ => return None,
    };
    let (canon_version, bytes) = bytes.split_first_chunk::<4>()?;
    let (scheme_length, bytes) = bytes.split_first_chunk::<8>()?;
    let scheme_length = usize::try_from(u64::from_le_bytes(*scheme_length)).ok()?;
    let (scheme, bytes) = bytes.split_at_checked(scheme_length)?;
    let (params_length, params) = bytes.split_first_chunk::<8>()?;
    if u64::from_le_bytes(*params_length) != params.len() as u64 {
        return None;
    }
    Some(PartitionSpec {
        domain,
        scheme: std::str::from_utf8(scheme).ok()?.to_owned(),
        params: params.to_vec(),
        canon_version: u32::from_le_bytes(*canon_version),
    })
}

fn decode_entries(bytes: &[u8]) -> Option<Vec<Entry>> {
    let (count, bytes) = bytes.split_first_chunk::<8>()?;
    let (records, remainder) = bytes.as_chunks::<48>();
    if !remainder.is_empty() || u64::from_le_bytes(*count) != records.len() as u64 {
        return None;
    }
    Some(
        records
            .iter()
            .map(|record| {
                // A record is exactly 48 bytes, so every index below is in
                // bounds: addr is 0..32, a is 32..40, b is 40..48.
                let field =
                    |offset: usize| u64::from_le_bytes(std::array::from_fn(|i| record[offset + i]));
                Entry {
                    addr: Hash::from_bytes(std::array::from_fn(|i| record[i])),
                    a: field(32),
                    b: field(40),
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    //! FFI surface tested from the caller's point of view: raw
    //! pointers, return-code branches, byte-for-byte equality with the
    //! in-Rust hash. These tests are the executable contract for the
    //! consumer (cloister will hold against the SAME byte sequences).
    use super::*;

    fn hash_via_ffi(input: &[u8]) -> [u8; 32] {
        let mut out = [0u8; 32];
        let rc =
            unsafe { leyline_hash_bytes(input.as_ptr(), input.len(), out.as_mut_ptr(), out.len()) };
        assert_eq!(rc, 32, "leyline_hash_bytes returned {rc}, expected 32");
        out
    }

    #[test]
    fn ffi_hash_matches_in_rust_hash() {
        for input in [
            b"".as_slice(),
            b"a".as_slice(),
            b"hello cas-ffi".as_slice(),
            &[0u8; 1024][..],
            // A sample of bytes that exercise BLAKE3's multi-block path.
            &(0..=255u8).collect::<Vec<u8>>()[..],
        ] {
            let via_ffi = hash_via_ffi(input);
            let via_trait = input.hash();
            assert_eq!(
                &via_ffi[..],
                via_trait.as_bytes(),
                "FFI hash diverged from ContentAddressed::hash for input of len {}",
                input.len(),
            );
        }
    }

    #[test]
    fn ffi_hash_byte_equal_to_direct_blake3() {
        // Substrate cross-check: the FFI hash MUST equal `blake3::hash`
        // applied to the same bytes. If this test ever fails, ll-core's
        // BLAKE3 lock has been broken silently (or the FFI is computing
        // the wrong σ — either is a substrate-correctness incident).
        let input = b"substrate-cross-check";
        let via_ffi = hash_via_ffi(input);
        let via_blake3 = *blake3::hash(input).as_bytes();
        assert_eq!(via_ffi, via_blake3);
    }

    #[test]
    fn ffi_rejects_null_input_pointer() {
        let mut out = [0u8; 32];
        let rc = unsafe { leyline_hash_bytes(std::ptr::null(), 0, out.as_mut_ptr(), out.len()) };
        assert_eq!(rc, -1);
    }

    #[test]
    fn ffi_rejects_null_output_pointer() {
        let input = b"x";
        let rc =
            unsafe { leyline_hash_bytes(input.as_ptr(), input.len(), std::ptr::null_mut(), 32) };
        assert_eq!(rc, -1);
    }

    #[test]
    fn ffi_rejects_undersized_output_buffer() {
        let input = b"x";
        let mut out = [0u8; 31]; // one byte short
        let rc =
            unsafe { leyline_hash_bytes(input.as_ptr(), input.len(), out.as_mut_ptr(), out.len()) };
        assert_eq!(rc, -1);
    }

    #[test]
    fn ffi_accepts_oversized_output_buffer_and_writes_exactly_32() {
        let input = b"y";
        let mut out = [0xFFu8; 64];
        let rc =
            unsafe { leyline_hash_bytes(input.as_ptr(), input.len(), out.as_mut_ptr(), out.len()) };
        assert_eq!(rc, 32);
        // The first 32 bytes equal the hash; the rest are untouched.
        assert_eq!(&out[..32], input.hash().as_bytes());
        assert!(out[32..].iter().all(|&b| b == 0xFF));
    }

    // ── leyline_derive_key (bead ley-line-open-12e252) ─────────────────

    fn derive_key_via_ffi(context: &[u8], input: &[u8]) -> [u8; 32] {
        let mut out = [0u8; 32];
        let rc = unsafe {
            leyline_derive_key(
                context.as_ptr(),
                context.len(),
                input.as_ptr(),
                input.len(),
                out.as_mut_ptr(),
                out.len(),
            )
        };
        assert_eq!(rc, 32, "leyline_derive_key returned {rc}, expected 32");
        out
    }

    fn sigma_vectors() -> serde_json::Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../ll-core/schema-spec/sigma/v1/test-vectors/constructions.json");
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("Σ vectors must ship with the schema: {e}"));
        serde_json::from_slice(&bytes).expect("Σ vectors are JSON")
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The C ABI reproduces the checked-in `deriveKey` vectors (BLAKE3's
    /// own test vectors), byte for byte — what cloister's run-id v2 relies
    /// on when it derives through the wasm build of this function.
    #[test]
    fn ffi_derive_key_matches_the_sigma_vectors() {
        let v = sigma_vectors();
        let cases = v["deriveKey"].as_array().expect("deriveKey cases");
        assert!(
            !cases.is_empty(),
            "deriveKey has no cases: it gates nothing"
        );
        for case in cases {
            let context = case["context"].as_str().unwrap();
            let len = case["inputLen"].as_u64().unwrap() as usize;
            let input: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            assert_eq!(
                hex(&derive_key_via_ffi(context.as_bytes(), &input)),
                case["key"].as_str().unwrap(),
                "leyline_derive_key drifted for {}",
                case["name"]
            );
        }
    }

    #[test]
    fn ffi_derive_key_is_keyed_by_the_context() {
        let a = derive_key_via_ffi(b"leyline/test/a", b"x");
        let b = derive_key_via_ffi(b"leyline/test/b", b"x");
        assert_ne!(a, b, "two contexts must give two keys");
        assert_eq!(a, blake3::derive_key("leyline/test/a", b"x"));
        assert_ne!(&a, blake3::hash(b"x").as_bytes(), "keyed is not σ_bytes");
    }

    #[test]
    fn ffi_derive_key_accepts_empty_input_with_a_dummy_pointer() {
        let dummy = [0u8; 1];
        let mut out = [0u8; 32];
        let ctx = b"leyline/test/empty";
        let rc = unsafe {
            leyline_derive_key(
                ctx.as_ptr(),
                ctx.len(),
                dummy.as_ptr(),
                0,
                out.as_mut_ptr(),
                out.len(),
            )
        };
        assert_eq!(rc, 32);
        assert_eq!(out, blake3::derive_key("leyline/test/empty", b""));
    }

    /// Every refusal returns -1 and leaves the output buffer untouched.
    #[test]
    fn ffi_derive_key_refuses_bad_arguments() {
        let ctx = b"leyline/test/refuse";
        let input = b"x";
        let call = |ctx_ptr: *const u8,
                    ctx_len: usize,
                    in_ptr: *const u8,
                    out_ptr: *mut u8,
                    out_len: usize| unsafe {
            leyline_derive_key(ctx_ptr, ctx_len, in_ptr, input.len(), out_ptr, out_len)
        };
        let mut out = [0xAAu8; 32];
        let o = out.as_mut_ptr();
        // Null context, null input, null output.
        assert_eq!(call(std::ptr::null(), 0, input.as_ptr(), o, 32), -1);
        assert_eq!(call(ctx.as_ptr(), ctx.len(), std::ptr::null(), o, 32), -1);
        assert_eq!(
            call(
                ctx.as_ptr(),
                ctx.len(),
                input.as_ptr(),
                std::ptr::null_mut(),
                32
            ),
            -1
        );
        // An empty context names no construction.
        assert_eq!(call(ctx.as_ptr(), 0, input.as_ptr(), o, 32), -1);
        // A context that is not UTF-8 is not a BLAKE3 context string.
        let bad = [0xFFu8, 0xFE];
        assert_eq!(call(bad.as_ptr(), bad.len(), input.as_ptr(), o, 32), -1);
        // One byte short.
        assert_eq!(call(ctx.as_ptr(), ctx.len(), input.as_ptr(), o, 31), -1);
        assert!(out.iter().all(|&b| b == 0xAA), "a refusal writes nothing");
    }

    #[test]
    fn ffi_derive_key_writes_exactly_32_into_an_oversized_buffer() {
        let ctx = b"leyline/test/oversized";
        let mut out = [0xFFu8; 64];
        let rc = unsafe {
            leyline_derive_key(
                ctx.as_ptr(),
                ctx.len(),
                b"y".as_ptr(),
                1,
                out.as_mut_ptr(),
                out.len(),
            )
        };
        assert_eq!(rc, 32);
        assert_eq!(
            &out[..32],
            &blake3::derive_key("leyline/test/oversized", b"y")
        );
        assert!(out[32..].iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn ffi_empty_input_returns_blake3_of_empty() {
        // Even for zero-length input the FFI must produce the 32-byte
        // BLAKE3 of empty (af1349b9...). Common edge in OCI manifests
        // (empty layers).
        let mut out = [0u8; 32];
        let dummy = [0u8; 1]; // dummy non-null pointer for empty slice
        let rc = unsafe { leyline_hash_bytes(dummy.as_ptr(), 0, out.as_mut_ptr(), out.len()) };
        assert_eq!(rc, 32);
        assert_eq!(&out[..], blake3::hash(&[]).as_bytes());
    }

    // ── leyline_partition_address and the allocator ─────────────────────

    fn encode_spec(tag: u8, canon_version: u32, scheme: &[u8], params: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend_from_slice(&canon_version.to_le_bytes());
        out.extend_from_slice(&(scheme.len() as u64).to_le_bytes());
        out.extend_from_slice(scheme);
        out.extend_from_slice(&(params.len() as u64).to_le_bytes());
        out.extend_from_slice(params);
        out
    }

    fn encode_entries(entries: &[Entry]) -> Vec<u8> {
        let mut out = (entries.len() as u64).to_le_bytes().to_vec();
        for entry in entries {
            out.extend_from_slice(entry.addr.as_bytes());
            out.extend_from_slice(&entry.a.to_le_bytes());
            out.extend_from_slice(&entry.b.to_le_bytes());
        }
        out
    }

    /// The return code and the output, which starts as a 0xa5 sentinel so a
    /// refusal can be seen to leave it untouched.
    fn partition_via_ffi(spec: &[u8], entries: &[u8]) -> (i32, [u8; 32]) {
        let mut out = [0xa5u8; 32];
        let rc = unsafe {
            leyline_partition_address(
                spec.as_ptr(),
                spec.len(),
                entries.as_ptr(),
                entries.len(),
                out.as_mut_ptr(),
                out.len(),
            )
        };
        (rc, out)
    }

    fn vector_entries(vector: &serde_json::Value) -> Vec<Entry> {
        vector["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|entry| {
                let addr = (0..32)
                    .map(|i| {
                        u8::from_str_radix(
                            &entry["addr"].as_str().expect("addr")[2 * i..2 * i + 2],
                            16,
                        )
                        .expect("hex")
                    })
                    .collect::<Vec<u8>>();
                Entry {
                    addr: Hash::from_bytes(addr.try_into().expect("32 bytes")),
                    a: entry["a"].as_u64().expect("a"),
                    b: entry["b"].as_u64().expect("b"),
                }
            })
            .collect()
    }

    fn vector_spec(vector: &serde_json::Value) -> Vec<u8> {
        let tag = match vector["domain"].as_str().expect("domain") {
            "ByteStream" => 1,
            "ChunkSet" => 2,
            "RowSet" => 3,
            other => panic!("unknown domain {other}"),
        };
        let params_hex = vector["paramsHex"].as_str().expect("paramsHex");
        let params = (0..params_hex.len() / 2)
            .map(|i| u8::from_str_radix(&params_hex[2 * i..2 * i + 2], 16).expect("hex"))
            .collect::<Vec<u8>>();
        encode_spec(
            tag,
            u32::try_from(vector["canonVersion"].as_u64().expect("canonVersion")).expect("u32"),
            vector["scheme"].as_str().expect("scheme").as_bytes(),
            &params,
        )
    }

    /// Every Σ partition vector, one per domain at least, through the C ABI:
    /// each tag decodes to its own domain and the entries reach the fold.
    #[test]
    fn ffi_partition_address_matches_the_sigma_vectors() {
        let vectors = sigma_vectors();
        let partition = vectors["partition"].as_array().expect("partition vectors");
        let mut domains = std::collections::BTreeSet::new();
        for vector in partition {
            domains.insert(vector["domain"].as_str().expect("domain").to_owned());
            let (rc, out) = partition_via_ffi(
                &vector_spec(vector),
                &encode_entries(&vector_entries(vector)),
            );
            assert_eq!(rc, 32, "{}", vector["name"]);
            assert_eq!(
                hex(&out),
                vector["address"].as_str().expect("address"),
                "{}",
                vector["name"]
            );
        }
        assert_eq!(
            domains.len(),
            3,
            "the vectors cover ByteStream, ChunkSet and RowSet"
        );
    }

    /// The domain tag is committed: one spec under each of the three tags
    /// folds to three addresses, each equal to the in-Rust fold.
    #[test]
    fn ffi_partition_address_decodes_each_domain_tag() {
        let entries = vec![
            Entry {
                addr: Hash::from_bytes([1; 32]),
                a: 0,
                b: 7,
            },
            Entry {
                addr: Hash::from_bytes([2; 32]),
                a: 7,
                b: 9,
            },
        ];
        let mut seen = std::collections::BTreeSet::new();
        for (tag, domain) in [
            (1, Domain::ByteStream),
            (2, Domain::ChunkSet),
            (3, Domain::RowSet),
        ] {
            let (rc, out) = partition_via_ffi(
                &encode_spec(tag, 4, b"s/v1", b"p"),
                &encode_entries(&entries),
            );
            assert_eq!(rc, 32);
            let direct = PartitionSpec {
                domain,
                scheme: "s/v1".into(),
                params: b"p".to_vec(),
                canon_version: 4,
            }
            .address(&entries);
            assert_eq!(&out, direct.as_bytes(), "tag {tag}");
            seen.insert(out);
        }
        assert_eq!(seen.len(), 3);
    }

    /// Every malformed input is refused with -1 and the output untouched.
    #[test]
    fn ffi_partition_address_refuses_malformed_input() {
        let entry = Entry {
            addr: Hash::from_bytes([3; 32]),
            a: 1,
            b: 2,
        };
        let spec = encode_spec(2, 1, b"s/v1", b"pp");
        let entries = encode_entries(&[entry]);
        assert_eq!(partition_via_ffi(&spec, &entries).0, 32);

        let mut cases: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();
        for tag in [0u8, 4, 255] {
            cases.push((
                "unknown domain tag",
                encode_spec(tag, 1, b"s/v1", b"pp"),
                entries.clone(),
            ));
        }
        let mut short_params = spec.clone();
        short_params.pop();
        cases.push((
            "params shorter than declared",
            short_params,
            entries.clone(),
        ));
        let mut long_params = spec.clone();
        long_params.push(0);
        cases.push(("params longer than declared", long_params, entries.clone()));
        let mut wide = encode_spec(2, 1, b"s/v1", b"pp");
        wide[5..13].copy_from_slice(&((1u64 << 32) + 4).to_le_bytes());
        cases.push(("scheme length 2^32 + n", wide, entries.clone()));
        cases.push((
            "non-UTF-8 scheme",
            encode_spec(2, 1, &[0xff], b""),
            entries.clone(),
        ));
        let mut trailing = entries.clone();
        trailing.push(0);
        cases.push(("a partial record", spec.clone(), trailing));
        let mut overcount = entries.clone();
        overcount[..8].copy_from_slice(&2u64.to_le_bytes());
        cases.push(("count above the records", spec.clone(), overcount));
        let mut undercount = entries.clone();
        undercount[..8].copy_from_slice(&0u64.to_le_bytes());
        cases.push(("count below the records", spec.clone(), undercount));
        cases.push(("no count", spec.clone(), Vec::new()));
        for (name, spec, entries) in cases {
            assert_eq!(
                partition_via_ffi(&spec, &entries),
                (-1, [0xa5; 32]),
                "{name}"
            );
        }
    }

    /// The entries reach the fold: zero entries and one entry give different
    /// addresses, and each entry's framing is committed.
    #[test]
    fn ffi_partition_address_commits_to_the_entries() {
        let spec = encode_spec(3, 1, b"s/v1", b"");
        let one = Entry {
            addr: Hash::from_bytes([4; 32]),
            a: 5,
            b: 6,
        };
        let (_, none) = partition_via_ffi(&spec, &encode_entries(&[]));
        let (_, some) = partition_via_ffi(&spec, &encode_entries(&[one.clone()]));
        let (_, reframed) = partition_via_ffi(
            &spec,
            &encode_entries(&[Entry {
                b: 7,
                ..one.clone()
            }]),
        );
        assert_ne!(none, some);
        assert_ne!(some, reframed);
    }

    #[test]
    fn ffi_alloc_returns_a_writable_buffer_that_free_releases() {
        for size in [1usize, 48, 4096] {
            let ptr = leyline_cas_alloc(size);
            assert!(!ptr.is_null(), "size {size}");
            unsafe {
                std::ptr::write_bytes(ptr, 0x5a, size);
                assert_eq!(*ptr.add(size - 1), 0x5a);
                leyline_cas_free(ptr, size);
            }
        }
        unsafe { leyline_cas_free(std::ptr::null_mut(), 8) };
    }
}
