@0xa1b2c3d4e5f60001;

# Go codegen annotations (inert for capnpc-rust; consumed by capnpc-go).
using Go = import "/go.capnp";
$Go.package("daemon");
$Go.import("github.com/agentic-research/ley-line-open/clients/go/leyline-schema/daemon");

# Json codec annotations (consumed by capnp-json at runtime). The
# JSON wire uses snake_case; the schema preserves camelCase per
# capnp convention. $Json.name maps each camelCase field to its
# snake_case wire name. See `rs/ll-open/cli-lib/src/daemon/wire.rs`
# for the integration point and ADR-0014's interim-status note for
# why JSON-as-carrier is the current discipline.
using Json = import "/capnp/compat/json.capnp";

# Daemon protocol schema — the contract between ley-line daemon (Rust)
# and mache (Go) over the UDS control socket.
#
# This is the single source of truth. Both sides generate types from
# this file. Schema drift is a build error, not a runtime bug.

# ── Data types ────────────────────────────────────────────────────

struct Node {
  id       @0 :Text;
  parentId @1 :Text  $Json.name("parent_id");
  name     @2 :Text;
  kind     @3 :Int32;   # 0=file, 1=dir
  size     @4 :Int64;
  record   @5 :Text;    # JSON-encoded content or metadata
}

struct Ref {
  nodeId   @0 :Text  $Json.name("node_id");
  sourceId @1 :Text  $Json.name("source_id");
}

struct ParseStats {
  parsed       @0 :UInt64;
  unchanged    @1 :UInt64;
  deleted      @2 :UInt64;
  errors       @3 :UInt64;
  changedFiles @4 :List(Text)  $Json.name("changed_files");
}

struct EnrichmentStats {
  passName       @0 :Text  $Json.name("pass_name");
  filesProcessed @1 :UInt64  $Json.name("files_processed");
  itemsAdded     @2 :UInt64  $Json.name("items_added");
  durationMs     @3 :UInt64  $Json.name("duration_ms");
  # Per-language / per-file skip reasons surfaced by passes that
  # otherwise would silently no-op (e.g. LspEnrichmentPass when a
  # language has no bundled server, when the server isn't on PATH,
  # or when caller-supplied changed_files match no _source.id rows).
  # Empty list = nothing skipped; consumers (mache et al.) display
  # the strings verbatim for debugging "why didn't this enrich
  # write the expected rows?" Bead `ley-line-open-661727`.
  skipped        @4 :List(Text)  $Json.name("skipped");
}

# Per-pass enrichment status — the *current* state of a registered
# enrichment pass (distinct from EnrichmentStats which is *per-run*
# stats). Populated from `DaemonState.enrichment` map values.
struct PassStatus {
  # Wall-clock millis when the pass last completed. capnp-json emits
  # Int64 fields as JSON strings; "0" means "not yet" (the pass has
  # never run on this daemon instance). Consumers ignore when "0".
  lastRunAtMs @0 :Int64  $Json.name("last_run_at_ms");
  # parse_version the pass last ran against (causal basis). Same "0
  # means not yet" convention.
  basis       @1 :UInt64;
  # Last error message, cleared on next successful run. Text field —
  # capnp-json omits when unset, so absence means "no error".
  error       @2 :Text;
}

# One entry in the per-pass enrichment status map. Used inside
# `StatusResponse.enrichmentTyped` to replace the legacy `enrichment
# @6 :Text` JSON-encoded-string field. Typed end-to-end; no double
# parse on consumers.
struct EnrichmentEntry {
  name   @0 :Text;
  status @1 :PassStatus;
}

struct Event {
  seq    @0 :UInt64;
  topic  @1 :Text;
  source @2 :Text;
  data   @3 :Text;   # JSON-encoded payload (flexible per topic)
}

# Retired (bead `ley-line-open-0a18bc`): the row type of
# `QueryResponse.retiredRows`, which is never emitted. Kept because that
# field still names it; schema evolution never removes a type a field
# references.
struct QueryRow {
  values @0 :List(Text);
}

# ── Request / Response pairs ──────────────────────────────────────
#
# The UDS protocol is request-response (one request, one response per
# line). Each request has an "op" field. These structs define the
# typed shape for each op.

struct StatusResponse {
  # JSON wire uses snake_case (`arena_path`, `current_root`, etc.) —
  # the camelCase capnp field names map via `$Json.name(...)` annotations
  # consumed by capnp-json's codec at runtime.
  #
  # `generation` was the pre-T2.4 sequence counter; `current_root`
  # supersedes it. Post-b0ea2e (capnp-json wire codec): the field is
  # emitted on every status response as the UInt64 default `"0"` —
  # capnp-json emits all primitive fields including defaults, and
  # ADR-0014 §2 forbids removing the ordinal. Handlers never set it;
  # consumers ignore it. Identity comes from `current_root`.
  ok                @0 :Bool;
  generation        @1 :UInt64;
  arenaPath         @2 :Text  $Json.name("arena_path");
  arenaSize         @3 :UInt64  $Json.name("arena_size");
  phase             @4 :Text;
  currentRoot       @5 :Text  $Json.name("current_root");
  enrichment        @6 :Text;
  # **Legacy** — JSON-encoded `{name → {last_run_at_ms?, basis?,
  # error?}}`. Pre-b0ea2e the canonical shape. Post-b0ea2e the daemon
  # leaves this field unset (capnp-json omits unset Text on the wire),
  # but the ordinal stays per ADR-0014 §2 in case any pinned
  # consumer still reads it. **Use `enrichmentTyped @10` instead.**
  headSha           @7 :Text  $Json.name("head_sha");
  lastReparseAtMs   @8 :Int64  $Json.name("last_reparse_at_ms");
  # On the Cap'n Proto side this field is always present (capnp ints
  # can't be absent and default to 0). The JSON wire emits "0" pre-
  # first-reparse since capnp-json has no skip-if-default annotation;
  # consumers ignore the value when "0" — see ADR-0014's interim
  # status section.
  error             @9 :Text;
  # Typed per-pass enrichment status — replaces the legacy
  # `enrichment @6 :Text` JSON-string field. List of `(name,
  # PassStatus)` entries, fully typed end-to-end. No double parse
  # on consumers. Added in b0ea2e (PR #12) after the Text field's
  # double-parse design flaw was caught in review.
  enrichmentTyped   @10 :List(EnrichmentEntry)  $Json.name("enrichment_typed");
  # The daemon's `--source` directory, canonical (symlinks resolved): the
  # tree a `propose`'s and `read_source`'s relative paths name, and the
  # checkout an accepted proposal is materialized into. Unset (absent from
  # the JSON) when the daemon runs without `--source`. Bead
  # `ley-line-open-246526`.
  sourceRoot        @11 :Text  $Json.name("source_root");
  # Whether the controller names a published arena root. `false` before the
  # daemon's first publish, and after `--reset-arena` until the next one.
  #
  # THE ROOT ABSENCE RULE (bead `ley-line-open-80f037`), one rule for every
  # message on the daemon wire that carries `current_root`: the `status`,
  # `reparse`, `snapshot`, `enrich` and `load` responses, and the
  # `daemon.sheaf.invalidate` event.
  #   * `root_published` is always present.
  #   * `current_root` is present exactly when `root_published` is `true`,
  #     and is then the BLAKE3 of the published arena image as 64 lowercase
  #     hex digits (`Controller.current_root`).
  #   * When nothing is published, `current_root` is OMITTED. No zero, empty
  #     or placeholder spelling stands in for it; 64 zero hex digits never
  #     appear on the wire.
  #   * A controller read error is an error, never a root: a response fails
  #     with the daemon's error envelope, and the sheaf event carries
  #     `root_error` (text) in place of both `root_published` and
  #     `current_root` (see the sheaf section below).
  # `rootPublished @12` was additive in 80f037; omitting `current_root`
  # instead of sending the zero sentinel is a breaking change of that bead.
  rootPublished     @12 :Bool  $Json.name("root_published");
  # Directory Merkle address of the live store (`Head.storeRoot`,
  # `leyline/store-tree/v1`), as 64 lowercase hex digits. Unset whenever the
  # daemon cannot read it: before the store's first derivation stamp, and
  # also when the stamp is unparseable or the read fails (logged, not
  # surfaced). Absence is never an address; the workspace share verifies a
  # grant's graphRoot against the store itself at open time.
  storeRoot         @13 :Text  $Json.name("store_root");
}

struct ReparseRequest {
  source @0 :Text;
  lang   @1 :Text;
}

struct ReparseResponse {
  # Wire emits a flat shape; `stats` was the original nested form (kept
  # per ADR-0014's "never remove" rule but no longer populated).
  ok           @0 :Bool;
  generation   @1 :UInt64;
  stats        @2 :ParseStats;
  currentRoot  @3 :Text  $Json.name("current_root");
  parsed       @4 :UInt64;
  unchanged    @5 :UInt64;
  deleted      @6 :UInt64;
  errors       @7 :UInt64;
  changedFiles @8 :List(Text)  $Json.name("changed_files");
  # The root absence rule on `StatusResponse.rootPublished` governs
  # `currentRoot`. Additive (bead `ley-line-open-80f037`).
  rootPublished @9 :Bool  $Json.name("root_published");
}

struct SnapshotResponse {
  ok          @0 :Bool;
  generation  @1 :UInt64;
  currentRoot @2 :Text  $Json.name("current_root");
  # The root absence rule on `StatusResponse.rootPublished` governs
  # `currentRoot`. Additive (bead `ley-line-open-80f037`).
  rootPublished @3 :Bool  $Json.name("root_published");
}

# `FlushRequest` / `FlushResponse` were removed with the `flush` op: it
# read `current_root`, which `status` already returns, and changed
# nothing (bead `ley-line-open-8523ee`).

# `leyline_version` op response (bead ley-line-open-cb8960).
#
# Returned synchronously to any client that calls `{"op":"leyline_version"}`
# before any other op. Lets a consumer verify wire-format compatibility at
# connect time instead of discovering drift via parseUint64 returning 0 or
# a subscribe-but-no-events timeout (the failure modes ley-line-open-5caa59
# and ley-line-open-cb12fa exhibited).
#
# Fields are all populated from daemon build-time constants — see
# `rs/ll-open/cli-lib/src/daemon/version.rs`. There is no Request struct
# because the op takes no arguments; the daemon dispatches on `op` alone.
struct LeylineVersionResponse {
  ok               @0 :Bool;

  # The daemon build's version, as `leyline --version` prints it: the bare
  # crate version (e.g. "0.24.0") on a tagged release build only, and
  # "X.Y.Z-dev+<shortsha>[.dirty]" on every other build, so an unreleased
  # build is never taken for the release (bead `ley-line-open-5139a3`).
  # `compatibility.json`'s `binary_version` is the bare release line.
  binaryVersion    @1 :Text   $Json.name("binary_version");

  # Schema-client version this daemon ships against. Tracks the
  # `clients/go/leyline-schema/` Go module's published tag. Today the
  # daemon and schema-client release in lockstep so this equals
  # `binary_version`; reserved as a separate field so the two can
  # diverge later without a wire shape change.
  schemaVersion    @2 :Text   $Json.name("schema_version");

  # Major version of the JSON wire envelope shape. Bumps every time
  # the wire shape changes incompatibly (e.g. the `data: {...}` nesting
  # the v0.4.2→v0.4.3 transition introduced). Inside the same major
  # additions are non-breaking. v0.4.4 ships major 1.
  wireFormatMajor  @3 :UInt32 $Json.name("wire_format_major");

  # Earliest schema-client version this daemon binary is compatible
  # with. Clients call `leyline_version` at connect, compare their
  # schema-client version against `compat_min`, fail-fast on mismatch
  # with a clear error rather than silent parseUint64-returns-0 drift.
  compatMin        @4 :Text   $Json.name("compat_min");

  # ISO-8601 date of the daemon build. Populated from $LLO_BUILD_DATE
  # at compile time; "unspecified" when the env var is absent (local
  # dev builds). Useful for support when versions match but behavior
  # disagrees.
  buildDate        @5 :Text   $Json.name("build_date");

  # The node_hash ADDRESS LINEAGE this daemon's parse produces, e.g.
  # "merkle-ast-v3". node_hash's preimage carries the canonical kappa kind, so
  # a kappa-map or grammar change rewrites addresses for byte-identical
  # sources, as does a change of construction (merkle-ast-v3 keyed the fold,
  # ADR-0047 D-i). Consumers that MEMOIZE on node_hash compare this against the
  # lineage they cached under; a mismatch means those addresses are not
  # comparable. Additive field — per the wireFormatMajor note above, additions
  # inside the same major are non-breaking.
  irSchemaVersion  @6 :Text   $Json.name("ir_schema_version");
}

struct EnrichRequest {
  pass  @0 :Text;
  files @1 :List(Text);
}

struct EnrichResponse {
  ok          @0 :Bool;
  generation  @1 :UInt64;
  passes      @2 :List(EnrichmentStats);
  currentRoot @3 :Text  $Json.name("current_root");
  # The root absence rule on `StatusResponse.rootPublished` governs
  # `currentRoot`. Additive (bead `ley-line-open-80f037`).
  rootPublished @4 :Bool  $Json.name("root_published");
}

struct LoadRequest {
  db @0 :Data;   # raw .db bytes (not base64 — capnp handles binary)
}

struct LoadResponse {
  ok          @0 :Bool;
  generation  @1 :UInt64;
  currentRoot @2 :Text  $Json.name("current_root");
  # The root absence rule on `StatusResponse.rootPublished` governs
  # `currentRoot`. Additive (bead `ley-line-open-80f037`).
  rootPublished @3 :Bool  $Json.name("root_published");
}

struct QueryRequest {
  sql   @0 :Text;
  # The most rows to return; absent or 0 (the field's default, which an
  # absent field reads as) means the daemon's default (1000). Any other
  # value that is not an integer fitting `UInt32` (too wide, negative,
  # fractional, not a number) is refused as `limit_out_of_range` before the
  # statement runs, never clamped (bead `ley-line-open-0a18bc`).
  limit @1 :UInt32;
}

# `query` runs one read-only SELECT (bead `ley-line-open-b7e9a3`). `ok` true
# carries the rows. `ok` false with `refusal` means the statement was refused
# before it returned anything and nothing changed; `ok` false without
# `refusal` is an error running an allowed statement (a syntax error, a
# missing table).
struct QueryResponse {
  ok      @0 :Bool;
  columns @1 :List(Text);
  # Retired, never emitted (bead `ley-line-open-0a18bc`, ADR-0014 §2). It
  # declared rows as `{"values": [...]}` structs while the daemon sent
  # objects keyed by column name, and a keyed row drops a value whenever two
  # columns share a name. The ordinal stays reserved; `rows` @5 carries the
  # rows.
  retiredRows @2 :List(QueryRow)  $Json.name("retired_rows");
  error   @3 :Text;
  refusal @4 :QueryRefusal;
  # One element per result row; each row holds one `QueryCell` per entry of
  # `columns`, in `columns` order (bead `ley-line-open-0a18bc`).
  rows    @5 :List(List(QueryCell));
  # Set only when the statement had more rows than the row limit, and
  # `rows` holds the first `limit` of them; absent otherwise. A caller that
  # needs the rest pages with LIMIT/OFFSET in its SQL.
  truncation @6 :QueryTruncation;
}

# How a `query` reply was cut short (bead `ley-line-open-0a18bc`).
struct QueryTruncation {
  # The row limit that applied: the request's `limit`, or the daemon's
  # default when the request named none.
  limit @0 :UInt32;
}

# One value of a `query` result row. The member names the SQLite value, so
# SQL NULL is carried by the schema itself, distinct from the empty string.
# On the JSON wire a cell is `{"null": null}` or `{"text": "..."}`.
#
# `text` carries every non-NULL value as text: an integer or real in
# decimal, text as itself, a blob as lowercase hex. Typed members
# (`integer`, `real`, `blob`) are the intended extension; adding one is
# additive, and a reader that meets a member it does not know must refuse
# the cell rather than guess.
struct QueryCell {
  union {
    null @0 :Void;
    text @1 :Text;
  }
}

# Why a `query` statement was refused.
enum QueryRefusalReason {
  # The SQLite authorizer denied an action the statement takes; `action`
  # names it. Allowed are SELECT, reading a table, a recursive CTE, a listed
  # pure function, and a listed schema-introspection pragma in its
  # table-valued form; everything else is denied.
  deniedAction       @0 $Json.name("denied_action");
  # The SQL holds more than one statement. None of them ran.
  multipleStatements @1 $Json.name("multiple_statements");
  # The statement is not a read-only SELECT (`VACUUM`, a bare `PRAGMA`, an
  # empty statement); `action` is its leading keyword.
  notAQuery          @2 $Json.name("not_a_query");
  # The request's `limit` is not an integer that fits the schema's `UInt32`;
  # `action` is `limit` and `subject` the requested value as JSON text
  # (`-1`, `1.5`, `"10"`). Nothing ran.
  limitOutOfRange    @3 $Json.name("limit_out_of_range");
}

struct QueryRefusal {
  reason  @0 :QueryRefusalReason;
  # The refused action. For `denied_action`, the SQLite authorizer action in
  # snake case: `insert`, `update`, `delete`, `drop_table`, `create_table`,
  # `attach`, `detach`, `pragma`, `function`, `transaction`, ... It is the
  # first action SQLite asked for and was denied: a DROP, or a CREATE of a
  # table, asks first to write the schema table, so it is refused as
  # `delete` or `insert` with `subject` `sqlite_master` (`sqlite_temp_master`
  # for a temporary object). For
  # `not_a_query`, the statement's leading keyword, lower case (`vacuum`), or
  # `empty`. For `multiple_statements`, `statement`. For
  # `limit_out_of_range`, `limit`.
  action  @1 :Text;
  # What the action names, when it names something: the table, index,
  # trigger, view, pragma or function, or the file an ATTACH names as a
  # literal; for `limit_out_of_range`, the requested limit in decimal. Unset
  # otherwise.
  subject @2 :Text;
}

struct ListChildrenRequest {
  id @0 :Text;
}

struct ListChildrenResponse {
  ok       @0 :Bool;
  children @1 :List(Node);
}

struct ReadContentRequest {
  id @0 :Text;
}

struct ReadContentResponse {
  ok      @0 :Bool;
  content @1 :Text;
  error   @2 :Text;
}

# A whole file by its path relative to the tree root (its `_tree` path),
# with the blob hash a later `propose` names as its base (ADR-0042 P2). The
# store holds any file, not only those the parse projects (ADR-0045 T1).
struct ReadSourceRequest {
  path @0 :Text;
}

struct ReadSourceResponse {
  ok       @0 :Bool;
  # The file's bytes as UTF-8; a symlink's target. A file that is not
  # UTF-8 answers `error`.
  content  @1 :Text;
  # The file's `_tree.blob_hash`, 64 hex chars: the `source_blobs` key of
  # `content` and the hash `propose` compares a base against.
  blobHash @2 :Text  $Json.name("blob_hash");
  # Retired by ADR-0047 M1 and never sent: was `tree_root`, the arena's
  # parser-qualified treeRoot. Its ordinal is kept; read `store_root`.
  retiredTreeRoot @3 :Text  $Json.name("retired_tree_root");
  error    @4 :Text;
  # The file's git mode, six octal digits: `100644` (regular), `100755`
  # (executable) or `120000` (symlink; `content` is its target). ADR-0045.
  mode     @5 :Text;
  # The arena's storeRoot (ADR-0047 D-ii: the parser-free directory Merkle
  # root `leyline/store-tree/v1` of `_tree`) the file was read under, 64 hex
  # chars. Unset when the arena records no `derived_from`.
  storeRoot @6 :Text  $Json.name("store_root");
}

# What one write of a proposal does at its path (ADR-0042 P1, ADR-0045 T4).
enum WriteKind {
  # The file's content becomes `content`. `base` is the `blob_hash` the
  # author read, or `any`. A base that moved is merged three ways with what
  # the path holds (ADR-0045 T5).
  replace @0;
  # A new file holding `content`. `base` is `absent`: refused `stale` when
  # the path holds a file with other bytes, `exists` when it holds a
  # directory.
  create  @1;
  # The file leaves the store; its directories stay. `base` is the
  # `blob_hash` the author read, or `any`; `content` is ignored.
  delete  @2;
  # A directory, with its missing parents. `base` is `absent`; `content`
  # and `mode` are ignored.
  mkdir   @3;
  # The directory leaves the store; nothing may remain under it once the
  # proposal's other writes apply (`not_empty`). `base` is `any`.
  rmdir   @4;
}

# One path of a proposal: its path, the base its author read, its new
# content, and what the write does. `base` is required: the `blob_hash`
# from `read_source` (64 hex chars), `any` to write whatever the file
# holds, or `absent` for a create or mkdir. `kind` defaults to `replace`,
# the only kind before it existed. A rename is one proposal: a `delete` of
# the old path and a `create` (or `replace`) of the new one with its
# content; a directory rename is that for every path under it, with an
# `rmdir` of each old directory and an `mkdir` of each new one.
struct ProposedWrite {
  path    @0 :Text;
  base    @1 :Text;
  content @2 :Text;
  kind    @3 :WriteKind;
  # A replace's or create's git mode: `100644`, `100755` or `120000`
  # (`content` is the symlink's target). Unset keeps the file's mode; a
  # create without it is `100644`. Any other value is a malformed request.
  mode    @4 :Text;
}

# Several files written as one change, applied whole or refused whole
# (ADR-0042 P1).
struct ProposeRequest {
  writes @0 :List(ProposedWrite);
}

struct PathHash {
  path     @0 :Text;
  blobHash @1 :Text  $Json.name("blob_hash");
}

# A range of a base's lines, 0-based and half-open: `[start, end)`. Two
# insertions at one line are the empty range `[line, line)`.
struct LineRange {
  start @0 :UInt32;
  end   @1 :UInt32;
}

# A path that moved since its author read it. Either side is `absent` when
# it is no file: a create's `expected`, or the `current` of a file deleted
# since it was read.
struct StaleRefusal {
  path      @0 :Text;
  # The blob the author read, or `absent`.
  expected  @1 :Text;
  # The blob the path holds now, or `absent`.
  current   @2 :Text;
  # Set when the write was merged three ways with `current` and the two
  # sides changed overlapping or touching lines (ADR-0045 T5, amended
  # 2026-11-22: a change and an edit right next to it conflict, as in git):
  # the lines of `expected` where they collide. Unset when the path could
  # not be merged at all (a delete, a create, a symlink, bytes that are not
  # UTF-8).
  conflicts @3 :List(LineRange);
}

# Why a proposal was refused (ADR-0042 P1, P2, ADR-0045). Every refusal is
# decided before anything is written and changes nothing.
enum RefusalReason {
  # Paths moved since their author read them and could not be merged;
  # `moved` names every one, with the conflicting lines of a merge. A create
  # whose path holds other bytes is stale with `expected` `absent`.
  stale          @0;
  # A path is outside the writer's grant.
  outsideGrant   @1 $Json.name("outside_grant");
  # A path names no file or directory in the arena.
  noSuchFile     @2 $Json.name("no_such_file");
  # A path appears twice.
  duplicatePath  @3 $Json.name("duplicate_path");
  # A file is under a different tree root than the proposal's first file.
  differentRoots @4 $Json.name("different_roots");
  # The arena records no tree root for a file.
  noTreeRoot     @5 $Json.name("no_tree_root");
  # Retired by ADR-0045 and never sent: a file that does not parse is
  # stored with a diagnostic. Its ordinal is kept; `syntax` is no longer a
  # reason.
  retiredSyntax  @6 $Json.name("retired_syntax");
  # A base does not fit its write's kind: a replace or delete names a
  # 64-hex-char blob hash or `any`, a create or mkdir names `absent`, an
  # rmdir `any`.
  malformedBase  @7 $Json.name("malformed_base");
  # Retired by ADR-0045 and never sent: every manifest file entry names its
  # blob. Its ordinal is kept; `no_stored_blob` is no longer a reason.
  retiredNoStoredBlob @8 $Json.name("retired_no_stored_blob");
  # The proposal writes no file.
  empty          @9;
  # Retired by ADR-0045 and never sent: the store holds any file. Its
  # ordinal is kept; `no_language` is no longer a reason.
  retiredNoLanguage @10 $Json.name("retired_no_language");
  # A created path is not a plain relative path.
  malformedPath  @11 $Json.name("malformed_path");
  # A created path is under a file.
  pathConflict   @12 $Json.name("path_conflict");
  # An mkdir where the path holds an entry, or a create where it holds a
  # directory.
  exists         @13;
  # An rmdir with entries left under the directory.
  notEmpty       @14 $Json.name("not_empty");
  # An rmdir of a file.
  notADirectory  @15 $Json.name("not_a_directory");
  # A replace or delete of a directory.
  isADirectory   @16 $Json.name("is_a_directory");
  # A created path names, in the daemon's checkout, the entry `other`: the
  # checkout's file system folds the two spellings (case, or Unicode
  # normalization), so the two would share one file on disk.
  aliasesExisting @17 $Json.name("aliases_existing");
}

struct ProposalRefusal {
  reason @0 :RefusalReason;
  # The file the refusal names; unset for `stale` and `empty`.
  path   @1 :Text;
  # `stale` only: every file that moved.
  moved  @2 :List(StaleRefusal);
  # The second path the refusal names: for `path_conflict` the file `path`
  # is under, for `aliases_existing` the entry `path` aliases. Unset
  # otherwise.
  other  @3 :Text;
}

# `ok` true means the proposal was applied: its files are committed. `ok`
# false with `refusal` means it was refused and nothing changed; `ok` false
# without `refusal` is an internal error (a projection failure rolls back,
# so nothing changed either).
struct ProposeResponse {
  ok              @0 :Bool;
  # Retired by ADR-0047 M1 and never sent: was `tree_root`, the arena's
  # parser-qualified treeRoot. Its ordinal is kept; read `store_root`.
  retiredTreeRoot @1 :Text  $Json.name("retired_tree_root");
  # Each written path's new blob hash (ok only).
  blobs           @2 :List(PathHash);
  # Set when the proposal was refused.
  refusal         @3 :ProposalRefusal;
  error           @4 :Text;
  # ok only: a step after the commit that failed (the head write, an index
  # build, the checkout). The proposal is applied; the head may lag it until
  # the next write or reparse advances it. The arena image follows through
  # the daemon's publisher, never in this reply.
  postCommitError @5 :Text  $Json.name("post_commit_error");
  # ok only: the written paths whose base had moved and whose content is
  # the three-way merge with what the path held (ADR-0045 T5); what landed
  # is not the `content` sent. Unset when nothing merged.
  merged          @6 :List(Text);
  # The arena's storeRoot after the proposal (ok only; ADR-0047 D-ii), 64
  # hex chars. A grammar or epoch upgrade does not move it.
  storeRoot       @7 :Text  $Json.name("store_root");
}

struct FindCallersRequest {
  token @0 :Text;
}

struct FindCallersResponse {
  ok      @0 :Bool;
  callers @1 :List(Ref);
}

struct FindDefsRequest {
  token @0 :Text;
}

struct FindDefsResponse {
  ok   @0 :Bool;
  defs @1 :List(Ref);
}

struct FindCalleesRequest {
  # The node whose forward references we want resolved to their definitions.
  # Mirrors FindCallersRequest's input slot but takes a node_id instead of a
  # token: `find_callers(token)` = "who refers to this?", `find_callees(id)`
  # = "what does this node refer to?"
  id @0 :Text;
}

struct FindCalleesResponse {
  ok      @0 :Bool;
  callees @1 :List(Ref);
}

# The `get_refs_map`, `get_defs_map` and `get_schema` ops and their
# structs (`TokenMapEntry`, `GetRefsMap*`, `GetDefsMap*`, `SchemaTier`,
# `GetSchema*`) were removed with no caller in LLO, mache or
# ley-line (bead `ley-line-open-8523ee`).

struct GetDbPathRequest {}

struct GetDbPathResponse {
  # Filesystem paths the daemon owns. Used by mache for optional capnp
  # readthrough fast-paths (serve_lsp, serve_find_smells). Strictly
  # opt-in optimization — falling back to UDS query ops is always safe.
  ok           @0 :Bool;
  dbPath       @1 :Text  $Json.name("db_path");
  ctrlPath     @2 :Text  $Json.name("ctrl_path");
  bindingsPath @3 :Text  $Json.name("bindings_path");
  astPath      @4 :Text  $Json.name("ast_path");
  sourcePath   @5 :Text  $Json.name("source_path");
  headPath     @6 :Text  $Json.name("head_path");
}

struct GetNodeRequest {
  id @0 :Text;
}

struct GetNodeResponse {
  ok    @0 :Bool;
  node  @1 :Node;
  error @2 :Text;
}

struct SubscribeRequest {
  topics   @0 :List(Text);
  identity @1 :Text;
  since    @2 :UInt64;
}

struct SubscribeResponse {
  ok           @0 :Bool;
  headSeq      @1 :UInt64  $Json.name("head_seq");
  replayCount  @2 :UInt64  $Json.name("replay_count");
  replayGap    @3 :Bool  $Json.name("replay_gap");
}

struct ErrorResponse {
  error @0 :Text;
  ok    @1 :Bool;
  # On the JSON wire the error envelope emits `{"ok": false, "error": "..."}`.
  # Bool defaults to false in capnp; handlers never explicitly set this,
  # so the wire always reads `"ok": false` for error responses. Added
  # additively per ADR-0014 §2; pre-b0ea2e the field was on every typed
  # envelope via the hand-written wire.rs ErrorResponse struct.

  executionError @2 :ExecutionError $Json.name("executionError");
  # Set on every failed execution/v1 op (`llo_execution_*`): the runtime's
  # typed error, a request the op could not decode (`invalidSpec`), or a
  # daemon serving no execution/v1 service (`unsupportedBackend`), so a
  # caller branches on `code` and `retryable` instead of reading `error`
  # (bead `ley-line-open-e347ae`). Absent from every other error envelope;
  # in the binary encoding check `hasExecutionError` before reading it, since
  # an unset pointer reads as the default `invalidSpec`. Additive: `error`
  # keeps its text, whose `<Code>: ` prefix (Rust Debug spelling, e.g.
  # `WorkspaceUnserved: `) existing consumers match.
}

# execution/v1's `ExecutionError` (`execution.capnp`) as the daemon's error
# envelope carries it on the UDS and MCP transports alike, without the
# optional `detailRef`, which the runtime does not produce.
struct ExecutionError {
  code      @0 :ExecutionErrorCode;
  retryable @1 :Bool;
  # Whether a retry under the same authority may succeed.
  message   @2 :Text;
  # Safe operator-facing message with no secrets: the error's detail, the
  # part of `error` after its `<Code>: ` prefix.
}

# execution/v1's `ErrorCode` (`rs/ll-core/schema-spec/execution/v1/
# execution.capnp`), enumerant for enumerant and ordinal for ordinal; a test
# (`daemon::ops`) fails if the two drift. On the JSON wire each is its
# camelCase name, the spelling of execution-tools.json's `ErrorCode`.
enum ExecutionErrorCode {
  invalidSpec            @0;
  invalidGrant           @1;
  unauthenticated        @2;
  unauthorized           @3;
  identityPolicyMismatch @4;
  unsupportedBackend     @5;
  notProvisioned         @6;
  resourceConflict       @7;
  resourceExhausted      @8;
  backendFailed          @9;
  cancelled              @10;
  internal               @11;
  workspaceUnserved      @12;
}

# ── Sheaf cache UDS operations ─────────────────────────────────────
# Surfaces the leyline-sheaf SheafCache + CoChangeTracker over the
# daemon's UDS + MCP wire. Consumers (mache, cloister) push community
# topology and query structural cache invalidation.
#
# Six ops; all structs additive per ADR-0014 §2.

# Region stalk = content-hash summary for one cache region. The
# `hash` field is hex-encoded over the wire so consumers don't have
# to JSON-encode a 32-byte byte array.
#
# STALK HASH RULES (bead `ley-line-open-1c5d28`):
#   * A present `hash` is exactly 64 lowercase hex digits. Anything else,
#     `""` included, is refused with an error and the request changes
#     nothing; nothing is zero-padded or truncated.
#   * An OMITTED `hash` (or JSON `null`) means the region's content is
#     unknown: the stalk is CHANGED, every boundary it touches fires, and
#     the cascade proceeds through it (no under-eviction). It stays changed
#     until a later `sheaf_invalidate` or topology supplies a hash.
#   * REGION-HASH CONTRACT. For the XOR pre-filter to stop a cascade only
#     when content held, a region's hash must be content-derived and
#     computed identically at topology time and at invalidate time:
#       regionHash(R) = PartitionSpec{RowSet, scheme
#         "leyline/sheaf-region/v1", params = parserId (32 bytes),
#         canon_version 1}.address({(node_hash(m), 0, 0) : m in members(R)})
#     i.e. a BLAKE3 derive_key("leyline partition fold v1") fold over the
#     members' node_hash multiset, members sorted, parserId bound. A hash
#     of member names or ids is not content-derived and under-evicts.
#     Rust: `leyline_sheaf::region::region_hash`; vectors:
#     `clients/go/leyline-schema/vectors/sheaf-region-v1.json`.
#   * `SheafRestriction.boundaryHash` is required, under the same 64-hex
#     rule, and is `regionHash(a) XOR regionHash(b)` at topology time
#     (`leyline_sheaf::region::boundary_hash`).
#
# `data` is optional: when non-empty AND the request's `nodeStalkDim`
# is > 0, the cache pushes it into the attached `CellComplex` via
# `set_stalk_value` so `detect_violations` sees the latest section
# and the δ⁰-driven invalidation path engages. When empty, the
# region only feeds the XOR-Merkle heuristic.
struct SheafStalk {
  id   @0 :UInt32;
  hash @1 :Text;
  data @2 :List(Float32);
}

# Restriction edge between two cache regions. `boundaryHash` is the
# XOR-pre-filter hash; `weights` carries per-dimension learned
# coupling strengths (empty = `[1.0]` default in handler).
#
# `agreementDim` opts the edge into δ⁰-driven mode: the implicit
# restriction map is "project the first `agreementDim` coordinates"
# of each endpoint's stalk. When 0, only the XOR pre-filter governs
# this edge's cascade.
struct SheafRestriction {
  a            @0 :UInt32;
  b            @1 :UInt32;
  boundaryHash @2 :Text     $Json.name("boundary_hash");
  coChangeRate @3 :Float64  $Json.name("co_change_rate");
  revertRate   @4 :Float64  $Json.name("revert_rate");
  weights      @5 :List(Float64);
  agreementDim @6 :UInt32   $Json.name("agreement_dim");
}

struct SheafSetTopologyRequest {
  regions      @0 :List(SheafStalk);
  restrictions @1 :List(SheafRestriction);
  # Stalk dimension for δ⁰ mode. When > 0, every region's `data`
  # field must be exactly this length and every restriction's
  # `agreementDim` must be ≤ `nodeStalkDim`. The handler then
  # builds a backing `CellComplex` and runs `refresh_baseline()`
  # before returning so subsequent `sheaf_invalidate` calls land
  # against a snapshot of the seed state.
  nodeStalkDim @2 :UInt32  $Json.name("node_stalk_dim");
}

struct SheafSetTopologyResponse {
  ok            @0 :Bool;
  regions       @1 :UInt32;
  restrictions  @2 :UInt32;
  # Whether δ⁰-driven invalidation was activated (every stalk has
  # `data` of length `nodeStalkDim`, every restriction has
  # `agreementDim > 0`). False = the cache fell back to the XOR-
  # only heuristic path for this topology.
  deltaZeroMode @3 :Bool  $Json.name("delta_zero_mode");
}

struct SheafInvalidateRequest {
  regions @0 :List(UInt32);
  # Optional new stalks delivered alongside the invalidation hint.
  # When present, the handler updates the cache's stored stalks
  # before running on_change so the boundary check sees the new
  # state.
  stalks  @1 :List(SheafStalk);
}

struct SheafInvalidateResponse {
  invalidated     @0 :List(UInt32);
  count           @1 :UInt32;
  generation      @2 :UInt64;
  # Generation counter immediately BEFORE this invalidate bumped it.
  # Consumers correlate sequence continuity: `their_last_seen ==
  # response.prior_generation` ⇔ no events missed between then and now.
  # On the first ever invalidate, equals 0 (the cache's initial gen).
  priorGeneration @3 :UInt64  $Json.name("prior_generation");
}

# `daemon.sheaf.invalidate` event payload (the `data` of an `Event`). Emitted
# by `sheaf_invalidate` (consumer-driven) and by the source watcher. JSON:
#   invalidated       [UInt32]  region ids the cascade touched
#   count             UInt32    length of `invalidated`
#   scope             Text      "changed-only" | "all-known"
#   changed_files     [Text]    file scope (empty when consumer-driven)
#   root_published    Bool      see the root absence rule on
#                               `StatusResponse.rootPublished`
#   current_root      Text      present exactly when `root_published` is true
#   root_error        Text      present only when the controller could not be
#                               read; then `root_published` and `current_root`
#                               are both absent. Watcher emits only: the
#                               consumer-driven op reads the root before it
#                               touches the cache and fails instead.
#   generation        UInt64 as a JSON string
#   prior_generation  UInt64 as a JSON string
#   timestamp_ms      Int64 as a JSON string
# A consumer reads exactly one of three states: a root (`root_published:
# true` + `current_root`), no root (`root_published: false`), or an unknown
# root (`root_error`). Bead `ley-line-open-80f037`.

struct SheafDefectResponse {
  defect     @0 :Float64;
  generation @1 :UInt64;
  valid      @2 :UInt32;
  total      @3 :UInt32;
}

# `SheafStalksResponse` was removed with the `sheaf_stalks` op: its
# fields are a strict subset of `SheafStatusResponse` (bead
# `ley-line-open-8523ee`).

struct SheafStatusResponse {
  generation   @0 :UInt64;
  valid        @1 :UInt32;
  total        @2 :UInt32;
  defect       @3 :Float64;
  trackedEdges @4 :UInt32  $Json.name("tracked_edges");
}

struct SheafLearnedWeight {
  a            @0 :UInt32;
  b            @1 :UInt32;
  coChangeRate @2 :Float64  $Json.name("co_change_rate");
  observations @3 :UInt64;
}

struct SheafLearnedWeightsResponse {
  ok        @0 :Bool;
  weights   @1 :List(SheafLearnedWeight);
  edgeCount @2 :UInt32  $Json.name("edge_count");
}

# ── Incremental topology updates ───────────────────────────────────
# `sheaf_update_topology` mirrors `sheaf_set_topology` but applies a
# delta instead of replacing the complex wholesale. After applying the
# delta the handler re-snapshots `‖δ⁰‖²` only for the touched subgraph
# (touched regions + radius-1 neighbours) and returns that affected
# region list — consumers use it as the eviction set, leaving cache
# entries for untouched regions byte-identical.
#
# Region IDs stay `UInt32` to match `SheafStalk.id` and
# `SheafRestriction.{a,b}`; introducing `Text` IDs here would split the
# wire's region-naming convention across two ops.

struct EdgeRef {
  source @0 :UInt32;
  target @1 :UInt32;
}

struct StalkUpdate {
  regionId @0 :UInt32       $Json.name("region_id");
  # New stalk values for the region. Must match the topology's
  # `node_stalk_dim` when δ⁰ mode is active.
  stalk    @1 :List(Float32);
}

struct TopologyDelta {
  addedRegions   @0 :List(SheafStalk)         $Json.name("added_regions");
  removedRegions @1 :List(UInt32)             $Json.name("removed_regions");
  addedEdges     @2 :List(SheafRestriction)   $Json.name("added_edges");
  removedEdges   @3 :List(EdgeRef)            $Json.name("removed_edges");
  updatedStalks  @4 :List(StalkUpdate)        $Json.name("updated_stalks");
}

struct SheafUpdateTopologyRequest {
  delta        @0 :TopologyDelta;
  # Matches the `node_stalk_dim` of the prior `sheaf_set_topology` call
  # when δ⁰ mode is active. Required for `addedRegions` whose `data`
  # must be exactly this length.
  nodeStalkDim @1 :UInt32  $Json.name("node_stalk_dim");
}

struct SheafUpdateTopologyResponse {
  ok              @0 :Bool;
  generation      @1 :UInt64;
  # Touched regions ∪ their radius-1 BFS neighbours. The consumer's
  # cache-eviction set — every region outside this list is guaranteed
  # to be byte-identical to its pre-update entry.
  affectedRegions @2 :List(UInt32)  $Json.name("affected_regions");
  # `Σ‖δ⁰‖²` snapshot AFTER the delta applies and the affected subgraph
  # baseline is refreshed. Lets consumers track sheaf health across
  # incremental updates without a separate `sheaf_defect` round-trip.
  defectAfter     @3 :Float32       $Json.name("defect_after");
  # Generation counter immediately BEFORE this update bumped it. Same
  # continuity contract as SheafInvalidateResponse.priorGeneration —
  # consumers can verify they didn't miss an event between gen N and now.
  priorGeneration @4 :UInt64        $Json.name("prior_generation");
}

# Reaper request. Empty today; reserved struct so future scoping
# (e.g. "reap only within this subgraph") doesn't require a wire bump.
struct SheafReapRequest {
}

# Response from `sheaf_reap` — the GC op that asks "given today's stalks
# vs the last baseline, which cached region IDs can the consumer
# safely evict?". Structural, payload-blind: this daemon never sees the
# consumer's cached values, only the topology.
struct SheafReapResponse {
  # Region IDs whose boundary signal has moved beyond DELTA0_EPS (norm space)
  # since the last baseline refresh, plus their bounded-radius BFS
  # expansion (same depth bound as `on_change`'s cascade). Sorted
  # ascending; deduplicated.
  reclaimable     @0 :List(UInt32);
  count           @1 :UInt32;
  generation      @2 :UInt64;
  # `Σ‖δ⁰‖²` evaluated against the current section at the moment of
  # reap, for diagnostics. NaN when no CellComplex is attached.
  reapedAtDefect  @3 :Float32  $Json.name("reaped_at_defect");
}
