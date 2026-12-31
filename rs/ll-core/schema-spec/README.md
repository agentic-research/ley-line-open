# leyline-schema-spec

Vendor-neutral capability specifications for the ley-line substrate. Each
capability lives under `<capability>/v<n>/` and defines a wire-shape contract
that any second implementation can conform to.

## What's here

- **`_traits.capnp`** — canonical Cap'n Proto trait annotations
  (`$Sensitive`, `$Op(...)`, `$SinceVersion(...)`, …) used across every
  capability spec's schema. Downstream emitters and Cap'n Proto language
  generators read these annotations from the same IDL at codegen time.
- **`_capability-mapping.md`** — the three-lane identifier scheme
  (signet URN / WIMSE URI / cloister interface name) that keys every
  capability to its concrete implementation.
- **`_traits.md`** — human-readable documentation of the trait
  annotations declared in `_traits.capnp`.
- **`LAYOUT.md`** — the on-disk layout contract every capability spec
  MUST follow.
- **`credential-isolation/v1/`** — credential-proxy wire protocol
  (envelope shape, receipt commitment, error responses, injection
  strategies). Ships a Python reference implementation under
  `ref-impl-py/` and 12 conformance vector files under `test-vectors/`.
- **`confinement/v1/`** — the kernel-confinement manifest
  (`ConfinementManifest`): its JSON Schema, canonical serialization and
  BLAKE3 identity pins (ADR-0035).
- **`connections/v1/`** — the connection broker's input document
  (ADR-0046 Slice 1): JSON Schema, canonical form, `connectionsDigest`
  pins, one vector per parse refusal, and an independent Python
  reference under `ref-impl-py/`. Its normative implementation is the
  crate's one Rust module, `leyline_schema_spec::connections`: an issuer
  builds with `ConnectionsDocument::new`, writes `canonical_bytes()` and
  digests with `digest_hex()` (`DIGEST_ALGORITHM` = `blake3-256`); a runner
  reads with `parse`. Depend on `leyline-schema-spec` at the LLO release's
  version rather than reimplementing the canonical form.
- **`deployment-config/v1/`** — the deployment configuration documents of
  LLO's daemons, apiVersion `config.leyline/v1` (ADR-0049): three kind
  schemas over shared definitions, their generated self-contained published
  forms and the removed-variable list (released as assets), vectors per
  kind with canonical bytes and `configDigest`, and an independent Python
  reference. Its implementation is `leyline_schema_spec::deployment_config`;
  `leyline_runtime::deployment` maps an execution document into the
  structs the execution daemon builds.
- **`build-cache/v1/`** — OCI-shaped remote build cache transport
  (manifest shape, digest encoding, push/pull protocols). Ships a
  5-file vector bundle under `vectors/`.
- **`mcp-tool/v1/`** — MCP tool meta-groups wire contract with two
  example vectors.
- **`leyline-net/v1/`** — the leyline-net generic wire frames
  (`Manifest` / `ToolCall` / `ToolResult`; schema at
  `../schema-capnp/schemas/net.capnp`, canonicalized from cloister's
  `wire/cloister.capnp` — bead `ley-line-open-083344`). Ships 12
  digest-pinned frame vectors in two byte-forms (reference + strict
  canonical) under `test-vectors/`.
- **`execution/v1/`** — execution intent, resolved grant, lifecycle, errors,
  receipts, and operation annotations. The same `execution.capnp` generates
  Rust wire types, JSON Schema, and self-contained MCP tool definitions.
- **`sigma/v1/`** — known-answer vectors for every shipped Σ construction
  (σ_bytes, the partition fold, head digest v3, `parserId`, `storeRoot`,
  `node_hash`, the restriction key), with pinned preimages, read by the Σ
  axiom suite (ADR-0047 §5).

## Conformance vectors and `VECTORS.sha256`

These spec dirs pin their vector bundles with a `VECTORS.sha256` file:

- `credential-isolation/v1/VECTORS.sha256` — 12 vectors under `test-vectors/`
- `build-cache/v1/vectors/VECTORS.sha256` — 5 vectors alongside it
- `confinement/v1/VECTORS.sha256` — the canonical `ConfinementManifest` vector and the port-list, guest-port, guest-state and path vectors
- `connections/v1/VECTORS.sha256` — the two canonical connections documents and the cases/rejects file
- `deployment-config/v1/VECTORS.sha256` — the per-kind cases, canonical-strings and TOML-equivalence files
- `leyline-net/v1/test-vectors/VECTORS.sha256` — 24 frame vectors + digests.json + fixtures.capnp
- `execution/v1/VECTORS.sha256` — the canonical intent/grant/receipt carrier, the OCI resource-limit case, and the `run_id` derivation vectors
- `sigma/v1/VECTORS.sha256` — the Σ construction known-answer vectors

The crate's `verify_vectors_sha256` test walks every listed file and re-hashes
every listed vector, asserting SHA-256 equality. Any drift between the
pinned digests and the committed bytes fails `cargo test -p
leyline-schema-spec`.

## History

The initial content moved verbatim from `cloister/cloister-spec/` (see bead
`ley-line-open-729a7e` and ADR-0029), with byte identity verified by `cmp -s`.
New substrate capabilities such as execution/v1 are authored here. The
cloister-side follow-up deletes its copies and consumes the packaged spec and
generated artifacts instead.
