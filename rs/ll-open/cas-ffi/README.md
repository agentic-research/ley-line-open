# leyline-cas-ffi

Wasm32-callable C FFI for ll-core CAS (content-addressed storage) primitives. The substrate's BLAKE3 hash and its keyed `derive_key` primitive, exposed to non-Rust consumers (cloister via workerd's cdylib loader; future Swift / TS hosts).

**License:** AGPL-3.0-or-later. **Bead:** `ley-line-open-0c8c0b`.

## Why this exists

ley-line's Σ Merkle-CAS substrate (§3.4) locks on BLAKE3 for all content-addressing. Before this crate, cloister re-hashed in TypeScript via `@noble/hashes` — a drift surface against the substrate invariant. This crate gives non-Rust consumers a single way to compute the substrate hash, ensuring the wire-level digest matches what Rust-side `leyline_core::substrate::ContentAddressed` would produce.

Mirrors `leyline-sign` (ADR-0019) as the precedent pattern: "Rust substrate primitives compiled to wasm32 and consumed by cloister via workerd."

## What's here

- **`ffi`** — C-ABI functions, declared in [`include/leyline_cas_ffi.h`](include/leyline_cas_ffi.h) (cbindgen output; `tests/c_header.rs` compiles a probe against it):
  - `leyline_hash_bytes(in_ptr, in_len, out_buf, out_len) -> i32` — σ_bytes, BLAKE3 of the input.
  - `leyline_derive_key(ctx_ptr, ctx_len, in_ptr, in_len, out_buf, out_len) -> i32` — BLAKE3 `derive_key(context, input)`, the keyed primitive every keyed Σ construction is built on. The context is UTF-8, not NUL-terminated, and must be non-empty. The prerequisite of run-id v2 (ADR-0047 D-i): cloister derives `run_id` through it. Pinned by the `deriveKey` cases of `ll-core/schema-spec/sigma/v1/test-vectors/constructions.json` (BLAKE3's own test vectors). Bead `ley-line-open-12e252`.

  - `leyline_partition_address(spec_ptr, spec_len, entries_ptr, entries_len, out_buf, out_len) -> i32` — computes the declared partition address using the substrate's partition fold. The spec is the domain tag (1 for ByteStream, 2 for ChunkSet, 3 for RowSet), canonical version (u32 LE), then scheme (UTF-8) and parameters (bytes), each prefixed with its u64 LE length. The entry buffer is the count (u64 LE), followed by the records `address[32] | a (u64 LE) | b (u64 LE)`. ByteStream commits to the order of the entries; ChunkSet and RowSet are sets, folded over the entries sorted by `(address, a, b)`, so enumeration order does not change the address while each entry's `a` and `b` stay committed.
  - `leyline_cas_alloc(size)` and `leyline_cas_free(ptr, size)` — allocate and release caller buffers. In Wasm, the buffers live in the module's exported `memory`. Use the original size to free each buffer and recreate JavaScript memory views after allocations that can grow memory.

  The digest functions write 32 bytes and return `32`, or return `-1` (writing nothing) on a null pointer, a refused argument, or `out_len < 32`.
- **Crate-type triple** — `cdylib` (wasm32 + dlopen from TS), `staticlib` (Swift/C consumers), `rlib` (in-workspace Rust composition). Matches `leyline-sign/Cargo.toml`.

## Out of scope

SHA-256 is deliberately NOT here. Web Crypto / OpenSSL / equivalent provide hardware-accelerated SHA-256 everywhere this FFI runs; pulling SHA-256 through wasm32 would be slower without buying any substrate invariant (SHA-256 is OCI ecosystem compat, not a substrate commitment).

Future additions (separate beads): `verify_claimed_digest` for substrate-side composition; streaming-hash for incremental hashing without buffering.

## Safety

Each public FFI function documents its own safety contract on pointer + length arguments. Internally uses `std::slice::from_raw_parts` which is unsound under aliased mutable pointers — callers MUST NOT pass overlapping input/output buffers. Crate tests cover the well-behaved-caller path; the FFI's safety story rests on documented contracts the consumer (cloister) is expected to honor.

## Release artifact

`leyline_cas_ffi.wasm` is included in the release's `SHA256SUMS`.
`task cas-ffi:wasm:verify` checks the exports and runs the substrate's blob
and partition vectors against the Wasm binary in Node.js.

Cloister's bridge and this artifact use the same spec and entry bytes. To
switch the wrapper, use the LLO export names, pass the output length
(`32`) as the sixth partition argument, and check for a return value of
`32`.

## Used by

- **cloister** — wasm32 bridge crate (`cloister/rs/crates/cas`, which depends on this) emits `cloister_cas.wasm` for the workerd bundle pipeline.
