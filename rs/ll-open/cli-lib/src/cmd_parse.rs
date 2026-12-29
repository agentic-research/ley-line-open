//! Parse command — walks a source directory, runs tree-sitter on each file,
//! and writes nodes + _ast + _source tables into a SQLite .db.
//!
//! Performance:
//! - **Incremental**: unchanged files (same mtime+size) are skipped.
//! - **Parallel**: tree-sitter parsing runs on all cores via rayon.
//! - **Batched**: all inserts happen in a single SQLite transaction.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufWriter, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use leyline_core::ContentAddressed;
use leyline_ts::languages::TsLanguage;

/// Maximum file size that the parse pass will read into memory. Files
/// larger than this are skipped with a warning and counted as `errors`
/// in the summary. Bound chosen empirically: most source files are well
/// under 1 MiB; common "huge file" cases at registry-repo scale are
/// generated YAML/JSON dumps, vendored package-locks, and minified JS,
/// none of which carry semantic value worth parsing.
///
/// At 8 MiB × N parallel rayon workers, peak memory stays bounded even
/// in the worst case (one max-sized file per worker simultaneously).
/// Without this cap, a single 1 GiB file in the source tree would OOM
/// the daemon during full reparse on small machines.
pub const MAX_PARSE_FILE_SIZE: i64 = 8 * 1024 * 1024;

/// The `node_hash` ADDRESS LINEAGE this binary produces, recorded in
/// `_meta.ir_schema_version` (ADR-0027 §Consequences, ADR-0034 D4).
///
/// `node_hash`'s preimage carries the canonical κ kind, not the raw
/// tree-sitter kind — see `canonical_kind(raw).unwrap_or(raw)` below. So a
/// change to the κ map, or to a tree-sitter grammar that renames productions,
/// rewrites addresses for byte-identical sources. Neither is visible to the
/// mtime+size unchanged-skip, which is why this value participates in the
/// incremental-reuse guard alongside the extraction/injection/query-set epochs.
///
/// BUMP THIS whenever the preimage's meaning changes. Doing so forces full
/// re-derivation on next parse, which is the announcement: consumers that
/// pinned addresses under the prior lineage learn they are not comparable.
///
/// - `merkle-ast-v1` — the ADR-0027 shape (`node_content` / `node_child` /
///   `_ast.node_hash`), replacing the retired `symbols`/`fact_edges` shape.
/// - `merkle-ast-v2` — `ley-line-open-25811f` gave `function_signature_item`
///   the κ `function` it lacked, so every Rust trait signature's `node_hash`
///   moved. Nothing else changed: the fold, the `llo/ast/v1` domain tag, and
///   every other kind are untouched.
/// - `merkle-ast-v3` — ADR-0047 D-i (bead `ley-line-open-73add7`): the same
///   fields, keyed with `derive_key("leyline/ast-node/v3", …)` instead of
///   plain σ behind the in-band `llo/ast/v1 ‖ 0x00` prefix, and κ applied
///   to named nodes only (an anonymous token folds its grammar kind; before
///   v3, JavaScript's `class` keyword folded κ `type`). Every `node_hash`
///   moved.
pub use crate::daemon::version::IR_SCHEMA_VERSION;
use leyline_ts::query_engine::QuerySet;
use leyline_ts::refs::{ExtractedRef, current_extraction_epoch, extract_refs_resolved};
use leyline_ts::schema::{
    create_ast_tables, create_index_schema, create_ir_indexes, create_ir_tables,
    create_post_load_indexes_skip_unused, create_query_blob_tables, create_refs_tables,
    create_source_blobs_table, delete_file_rows, ensure_dir_nodes, ensure_file_id, file_nid,
    get_meta, read_file_stat, read_file_stats, set_meta, sweep_orphaned_dirs,
    sweep_orphaned_dirs_above,
};
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension};

// ---------------------------------------------------------------------------
// Data structures for parallel parse (no DB access)
// ---------------------------------------------------------------------------

// projection-v5: `ParsedNode` no longer carries a `name` — the display name
// derives from the interned kind + sibling `ord` at read time, so the id
// string (still built for per-file correlation) is the only locator-shaped
// field the worker emits.
struct ParsedNode {
    id: String,
    kind: i32,
    size: i64,
    record: String,
}

struct AstEntry {
    node_id: String,
    source_id: String,
    node_kind: String,
    start_byte: usize,
    end_byte: usize,
    start_row: usize,
    start_col: usize,
    end_row: usize,
    end_col: usize,
    /// Merkle-AST content address (ADR-0027): the intrinsic `node_hash`
    /// of this node's subtree (κ kind + terminal token + ordered child
    /// hashes; spans/paths/node_ids are OUT). Stamped onto the `_ast`
    /// occurrence row and pointing at the deduped `node_content` row.
    node_hash: [u8; 32],
    /// The entry's index in the fold's pre-order walk, comments included.
    /// Sibling order (`nodes.ord`) follows it; the nid ordinal does not,
    /// because comments take the ordinals after every code entry (bead
    /// `ley-line-open-aa1634`, [`order_ast_entries`]).
    pre: usize,
    /// A comment occurrence ([`emit_comment_occurrence`]).
    comment: bool,
}

/// Lay a file's `_ast` entries out in ordinal order: every code entry in
/// pre-order (root first), then every comment entry in source order (bead
/// `ley-line-open-aa1634`). Comments come after the code so that adding,
/// editing or removing a comment moves no code `nid`, the same edit
/// stability the file-local surrogate was chosen for (review-gate 4,
/// `stability_matrix_gate.rs`). Injected ids take the ordinals after both.
fn order_ast_entries(entries: Vec<AstEntry>) -> Vec<AstEntry> {
    let (mut code, comments): (Vec<AstEntry>, Vec<AstEntry>) =
        entries.into_iter().partition(|a| !a.comment);
    code.extend(comments);
    code
}

/// A `node_content` row — one per UNIQUE subtree (deduped by `node_hash`).
/// Every column is a function of `node_hash` (projection-v12, ADR-0047
/// D-iii): the grammar kind and language are occurrence facts, on `_ast`.
struct ContentRow {
    node_hash: [u8; 32],
    node_tag: u8,
    kind: String,
    token: Option<String>,
    arity: usize,
}

/// A named node of an injected subtree (bead `ley-line-open-c822a6`): its
/// fact id, its `node_hash`, and the occurrence facts `node_content` does not
/// hold (projection-v12, ADR-0047 D-iii): the injected grammar's language and
/// the node's grammar kind. It has no `_ast` row, so its `node_defs` /
/// `node_refs` rows carry these as `kind_id` (bead `ley-line-open-cc5c55`).
struct InjectedNode {
    id: String,
    hash: [u8; 32],
    lang: &'static str,
    raw_kind: &'static str,
}

/// A git-tree edge parent→child at `ordinal`, by hash; the insert loop
/// interns both endpoints into a `node_edge` row.
struct ChildRow {
    parent_hash: [u8; 32],
    ordinal: usize,
    child_hash: [u8; 32],
    field: Option<String>,
}

pub(crate) struct ParsedFile {
    rel: String,
    abs_path: String,
    language: String,
    nodes: Vec<ParsedNode>,
    ast_entries: Vec<AstEntry>,
    refs: Vec<ExtractedRef>,
    /// Deduped `node_content` rows for this file's subtrees (post-order,
    /// children before parents). Cross-file dedup happens at SQL insert
    /// time via `INSERT OR IGNORE` on the `node_hash` PK.
    node_contents: Vec<ContentRow>,
    /// `node_child` rows for this file's unique internal nodes.
    node_children: Vec<ChildRow>,
    file_mtime: i64,
    /// BLAKE3-32 of the file bytes. Computed in the rayon worker from the
    /// same `content` slice tree-sitter parsed, so it costs one extra hash
    /// pass over already-in-cache bytes. Populates `_source.contentHash`
    /// (closing the T8.5 TODO) and is the first component of every
    /// `symbol_id` (ADR-0027 / mache ADR-0023).
    content_hash: [u8; 32],
    /// Pre-serialized capnp bytes for the per-file `SourceFile` record.
    /// Built in the rayon worker so the post-parse main thread just
    /// writes the bytes to the BufWriter — no per-file canonicalize
    /// step. See bead `ley-line-open-cbbedf` Attack 1 (parallelization).
    source_capnp_bytes: Vec<u8>,
    /// Pre-serialized capnp bytes for the file's AstNode records. Same
    /// rationale as `source_capnp_bytes` — moves the ~310ms (per the
    /// mache bench) capnp serialization cost out of the serial insert
    /// phase and into the parallel parse phase.
    ast_capnp_bytes: Vec<u8>,
    /// ADR-0028 source-blob bytes (bead `ley-line-open-9e4416`, Phase 1):
    /// verbatim file bytes as read from disk by the rayon worker, moved into
    /// `source_blobs.blob_bytes` on the main-thread insert loop. Byte-identical
    /// to the input `content` slice (F1s asserts this). One `Vec<u8>` clone per
    /// file — the same allocation the existing `content_hash` already reads.
    source_blob_bytes: Vec<u8>,
    /// Injections (bead `ley-line-open-c822a6`): (node_id → merkle
    /// node_hash) for every named node of every INJECTED subtree in
    /// this file. Injected nodes have no `_ast` occurrence rows — the
    /// host occurrence layer is untouched by design, so host structural
    /// identity stays independent of the injected grammar's version —
    /// but their fact rows still need the `node_hash` pointer at their
    /// own content-addressed subtree. Merged into `hash_by_id` in the
    /// insert loop, next to the `_ast`-derived entries.
    injected_hashes: Vec<InjectedNode>,
    /// ADR-0045 T3: the first `ERROR` or `MISSING` node tree-sitter
    /// produced, when the file did not parse cleanly. The file is projected
    /// either way; this becomes its `_parse_diagnostics` row.
    syntax_error: Option<SyntaxError>,
}

/// Where a projected file first fails to parse cleanly (ADR-0045 T3).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SyntaxError {
    pub start_byte: i64,
    pub end_byte: i64,
    pub start_row: i64,
    pub start_col: i64,
    pub message: String,
}

/// The first `ERROR` or `MISSING` node under `root` in pre-order, or `None`
/// when the tree has no error.
fn first_syntax_error(root: tree_sitter::Node<'_>) -> Option<SyntaxError> {
    if !root.has_error() {
        return None;
    }
    let mut cursor = root.walk();
    let mut found = root;
    'walk: loop {
        let node = cursor.node();
        if node.is_error() || node.is_missing() {
            found = node;
            break 'walk;
        }
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    let at = found.start_position();
    let what = if found.is_missing() {
        format!("missing {}", found.kind())
    } else {
        "unexpected input".to_string()
    };
    Some(SyntaxError {
        start_byte: found.start_byte() as i64,
        end_byte: found.end_byte() as i64,
        start_row: at.row as i64,
        start_col: at.column as i64,
        message: format!(
            "syntax error: {what} at line {}, column {}",
            at.row + 1,
            at.column + 1
        ),
    })
}

/// Per-parse extraction context threaded through the fold (bead
/// `ley-line-open-e72629`). `queries` is the resolved effective query
/// set (compiled defaults + trusted arena overrides), shared read-only
/// across rayon workers. `bounds` is a per-FILE flag (created inside the
/// worker) set when an override engine trips its resource bounds.
/// `depth` is how deep the fold is, and `too_deep` that the file nests deeper
/// than [`MAX_DEPTH`].
struct ExtractCtx<'a> {
    queries: &'a QuerySet,
    bounds: &'a std::cell::Cell<bool>,
    depth: std::cell::Cell<usize>,
    too_deep: std::cell::Cell<bool>,
}

/// How many levels of syntax a file the projection takes may nest. The fold
/// recurses once a level, on a [`parsers`] thread's stack. An overflow cannot
/// be caught: it ends the daemon, and does so again at every start on a store
/// that has accepted the file (ADR-0050 W3). Half this many overflowed the
/// default 2 MiB stack, so no file that was projected is refused here.
const MAX_DEPTH: usize = 4096;

impl ExtractCtx<'_> {
    /// Run `fold` one level down, unless the file nests too deep: then the
    /// fold ends without going further, and the file is not projected.
    fn deeper(&self, fold: impl FnOnce() -> [u8; 32]) -> [u8; 32] {
        let depth = self.depth.get();
        if depth == MAX_DEPTH {
            self.too_deep.set(true);
        }
        if self.too_deep.get() {
            return [0; 32];
        }
        self.depth.set(depth + 1);
        let hash = fold();
        self.depth.set(depth);
        hash
    }
}

/// The threads files are parsed on, whose stacks hold a file [`MAX_DEPTH`]
/// deep in a debug build several times over.
fn parsers() -> &'static rayon::ThreadPool {
    static PARSERS: std::sync::LazyLock<rayon::ThreadPool> = std::sync::LazyLock::new(|| {
        rayon::ThreadPoolBuilder::new()
            .stack_size(128 << 20)
            .thread_name(|i| format!("leyline-parse-{i}"))
            .build()
            .expect("start the parser's threads")
    });
    &PARSERS
}

// ---------------------------------------------------------------------------
// Batched-insert plumbing
// ---------------------------------------------------------------------------

/// Rows per multi-row VALUES batch. 3000 × 9 columns (`_ast`, the
/// widest table) = 27 000 bound parameters per statement — under
/// SQLite's 32K bound-param cap (`SQLITE_MAX_VARIABLE_NUMBER` default
/// 32 766 since 3.32) with ~5 700 params of headroom. Larger batches
/// collapse more transaction edges per execute; on the mache
/// 765-file bench going from 500 → 2000 → 3000 rows/batch shaves
/// successive 10-15% chunks off insert wall.
///
/// The per-batch SQL string at 3000×9 is ~60 KiB. The prepared-
/// statement cache holds one entry per unique SQL string, so each
/// table pays this cost once (the always-full batch) plus one
/// per-table partial-batch string at flush time. Going past 3000
/// requires a smaller per-row column count or a higher
/// `SQLITE_MAX_VARIABLE_NUMBER` at SQLite build time.
const BULK_BATCH_ROWS: usize = 3000;

/// The ceiling lives in `leyline_schema` so there is one value for every
/// crate that sizes an `IN (...)` list or a multi-row INSERT (bead
/// `ley-line-open-35fc5e`).
use leyline_schema::{ContentId, DirId, FileId, KindId, NameId, Nid, SQLITE_MAX_BOUND_PARAMS};

/// Rows per multi-row INSERT for a table of `cols` columns.
///
/// [`BULK_BATCH_ROWS`] unless that many rows would exceed
/// [`SQLITE_MAX_BOUND_PARAMS`]. The margin used to be maintained by a COMMENT
/// — "3000 rows x 9 columns = 27 000 params, ~5 700 headroom" — which is
/// exactly the kind of invariant that goes stale silently: adding one column
/// to `_ast` took it to 33 000 params and every parse failed with "too many
/// SQL variables". Deriving it keeps the widest table correct by
/// construction, for one division per flush.
fn rows_per_batch(cols: usize) -> usize {
    BULK_BATCH_ROWS.min(SQLITE_MAX_BOUND_PARAMS / cols.max(1))
}

/// Files carried through parse → buffer-fill → flush as one pipeline chunk.
///
/// The whole-corpus shape this replaces did `par_iter().collect()` over every
/// file and only flushed the row buffers after the last one, so BOTH the
/// `ParsedFile` set and every buffered row were live at once and peak memory
/// scaled with the repository: 14.2 GB resident to ingest 193 MB of kibana
/// TypeScript (32k files, 28.5M rows), enough to drive an M-series laptop into
/// swap. Chunking bounds both to this many files — see bead
/// `ley-line-open-e9f829` for the measurements.
///
/// Chunks are sequential slices of the already-sorted `to_parse`, so the
/// sorted-insert B-tree locality win (see the `sort_unstable_by` above) is
/// fully preserved: order within a chunk and across chunks is unchanged from
/// the unchunked version. This is why the pipeline is chunked rather than
/// streamed through a channel — rayon would deliver results in completion
/// order and forfeit that.
///
/// Sized so a chunk still fills the `BULK_BATCH_ROWS` multi-row VALUES
/// statements many times over: at ~700-900 rows/file, 1024 files is ~800k
/// rows, i.e. ~270 full-width statements for the widest table. Smaller chunks
/// start paying partial-batch overhead on every flush; larger ones buy no
/// throughput and cost linear memory.
const PARSE_CHUNK_FILES: usize = 1024;

/// Number of pipeline chunks `n_files` will be carried through.
///
/// A pure function of the work-list length so the count is assertable without
/// running a parse, and so the tail-chunk boundary is pinned by a test rather
/// than by a `+= 1` nothing observes.
fn chunk_count_for(n_files: usize) -> usize {
    n_files.div_ceil(PARSE_CHUNK_FILES)
}

/// Whether the insert-phase profile breakdown is armed.
///
/// Split from the env read so the "exactly the literal 1" contract is checked
/// as a pure function — no test needs to mutate the process environment. Same
/// shape, and same reason, as the perf gates (bead `ley-line-open-f07c20`).
fn insert_profile_enabled_from(raw: Option<&str>) -> bool {
    raw == Some("1")
}

/// One entry in the parse work-list: `(rel_path, abs_path, language, mtime, size)`.
/// Named so the per-chunk parse closure can spell its parameter type.
type FileToParse = (String, PathBuf, TsLanguage, i64, i64);

/// Build a multi-row VALUES placeholder string: `(?,?,?,...),(?,?,...),...`.
/// `rows` total tuples, each with `cols` placeholders.
fn build_values_clause(rows: usize, cols: usize) -> String {
    let row_tuple = {
        let mut s = String::with_capacity(2 * cols + 2);
        s.push('(');
        for i in 0..cols {
            if i > 0 {
                s.push(',');
            }
            s.push('?');
        }
        s.push(')');
        s
    };
    let mut out = String::with_capacity(row_tuple.len() * rows + rows);
    for i in 0..rows {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&row_tuple);
    }
    out
}

/// Execute a multi-row INSERT against `conn`. `prefix` is the SQL up
/// to and including `VALUES `; this helper appends the placeholder
/// tuples and binds. `params` is borrowed `&dyn ToSql` references that
/// must outlive the statement step.
fn exec_batched(
    conn: &Connection,
    prefix: &str,
    rows: usize,
    cols: usize,
    params: &[&dyn rusqlite::ToSql],
) -> Result<()> {
    if rows == 0 {
        return Ok(());
    }
    let mut sql = String::with_capacity(prefix.len() + rows * (cols * 2 + 3));
    sql.push_str(prefix);
    sql.push_str(&build_values_clause(rows, cols));
    let mut stmt = conn.prepare_cached(&sql)?;
    stmt.execute(rusqlite::params_from_iter(params.iter().copied()))?;
    Ok(())
}

/// Generic flush: drain `rows`-shaped data in BULK_BATCH_ROWS chunks
/// plus a final partial-chunk. `prefix` is the SQL prefix ending in
/// `VALUES `, `cols` is the per-row placeholder count, and `into_params`
/// flattens a slice of rows into a `Vec<&dyn ToSql>` borrowing from
/// the chunk (no per-row allocation). Borrow rules: the returned
/// references live as long as the chunk slice, which is at least the
/// statement-step scope.
///
/// Takes `&mut Vec<R>` and `clear()`s on the way out rather than consuming
/// the Vec, so a buffer can be flushed repeatedly and keep its allocation.
/// The pipeline flushes once per `PARSE_CHUNK_FILES`-sized chunk, so a
/// consuming signature would drop and re-grow every buffer on every chunk
/// (bead `ley-line-open-e9f829`).
fn flush_in_batches<R, F>(
    conn: &Connection,
    rows: &mut Vec<R>,
    prefix: &str,
    cols: usize,
    mut into_params: F,
) -> Result<()>
where
    F: for<'a> FnMut(&'a [R]) -> Vec<&'a dyn rusqlite::ToSql>,
{
    let total = rows.len();
    if total == 0 {
        return Ok(());
    }
    let batch = rows_per_batch(cols);
    let mut i = 0;
    while i + batch <= total {
        let chunk = &rows[i..i + batch];
        let params = into_params(chunk);
        exec_batched(conn, prefix, batch, cols, &params)?;
        i += batch;
    }
    if i < total {
        let chunk = &rows[i..];
        let n = chunk.len();
        let params = into_params(chunk);
        exec_batched(conn, prefix, n, cols, &params)?;
    }
    // Keeps the capacity for the next chunk; `mem::take` would not.
    rows.clear();
    Ok(())
}

/// Macro to declare a per-table batch buffer + its flush_batched impl.
/// Centralizes the "Vec of owned rows + push() + flush_batched()"
/// boilerplate so each table only spells out its column list and the
/// per-row flatten closure.
///
/// The `Value` wire-type union eats the heterogeneity (TEXT/INTEGER mix)
/// without forcing per-table trait objects.
macro_rules! batch_table {
    (
        $name:ident, $row:ident, $prefix:expr, $cols:expr,
        push_fn: ($($push_arg:ident: $push_ty:ty),*),
        push_body: $push_body:block,
        flatten: |$chunk:ident| $flatten_body:block,
    ) => {
        struct $name {
            rows: Vec<$row>,
        }
        struct $row {
            $($push_arg: $push_ty),*
        }
        impl $name {
            fn with_capacity(cap: usize) -> Self {
                Self { rows: Vec::with_capacity(cap) }
            }
            #[allow(clippy::too_many_arguments)]
            fn push(&mut self, $($push_arg: $push_ty),*) {
                let row = $push_body;
                self.rows.push(row);
            }
            // RefBatch overrides this with `flush_batched_for` to thread
            // the per-table SQL prefix at flush time; the macro-generated
            // version is unused for that one type. `dead_code` is the
            // right knob here — the alternative (an extra macro arm or a
            // separate type per table) trades real complexity for one
            // warning we already understand.
            #[allow(dead_code)]
            fn flush_batched(&mut self, conn: &Connection) -> Result<()> {
                flush_in_batches(conn, &mut self.rows, $prefix, $cols, |$chunk| $flatten_body)
            }
        }
    };
}

batch_table! {
    // `INSERT OR IGNORE`: file-level nodes are deleted per file via
    // `delete_file_rows` before reparse, so they don't conflict. But dir
    // nodes (negative nids, from `collect_dirs`) may exist from a prior
    // parse — on incremental reparse, dirs survive across runs. `OR
    // IGNORE` skips the dup-PK row in that case. File/AST node rows still
    // write their new values (no PK collision because their rows were
    // just deleted).
    //
    // projection-v5 (bead `ley-line-open-17c271`): keyed on integer nids;
    // `parent_nid` + `ord` stored; `name_id` interned for filesystem rows
    // and NULL for AST rows (display derives from kind_id + ord);
    // `source_file` is no longer written — a row's file is `nid >> 24`.
    NodeBatch, NodeRow,
    "INSERT OR IGNORE INTO nodes (nid, parent_nid, name_id, kind_id, kind, ord, size, mtime, record) VALUES ",
    9,
    push_fn: (nid: Nid, parent_nid: Option<Nid>, name_id: Option<NameId>, kind_id: Option<KindId>, kind: i32, ord: i64, size: i64, mtime: i64, record: String),
    push_body: { NodeRow { nid, parent_nid, name_id, kind_id, kind, ord, size, mtime, record } },
    flatten: |chunk| {
        let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 9);
        for r in chunk {
            out.push(&r.nid);
            out.push(&r.parent_nid);
            out.push(&r.name_id);
            out.push(&r.kind_id);
            out.push(&r.kind);
            out.push(&r.ord);
            out.push(&r.size);
            out.push(&r.mtime);
            out.push(&r.record);
        }
        out
    },
}

batch_table! {
    // Plain `INSERT` (not `OR REPLACE`): `delete_file_rows` runs before
    // the parse loop and clears _ast rows for every file we're about
    // to reparse, so there's no PK conflict to handle. The `OR REPLACE`
    // path pays a per-row PK lookup even when no conflict exists; on
    // the mache 765-file bench that's ~535K extra B-tree probes. See
    // bead `ley-line-open-cbbedf`.
    //
    // projection-v5: the nid IS (file_id << 24) | blob_ord — the pointer
    // store's dense per-file ordinal moved into the key, so the
    // `source_id`/`blob_ord` columns are gone and `node_kind` interned.
    //
    // projection-v10 (bead `ley-line-open-738dd9`): the subtree pointer is
    // the `content_id` the writer assigned its `node_content` row, not the
    // 32-byte `node_hash` again.
    AstBatch, AstRow,
    "INSERT INTO _ast (nid, kind_id, start_byte, end_byte, start_row, start_col, end_row, end_col, content_id) VALUES ",
    9,
    push_fn: (nid: Nid, kind_id: KindId, start_byte: i64, end_byte: i64, start_row: i64, start_col: i64, end_row: i64, end_col: i64, content_id: ContentId),
    push_body: { AstRow { nid, kind_id, start_byte, end_byte, start_row, start_col, end_row, end_col, content_id } },
    flatten: |chunk| {
        let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 9);
        for r in chunk {
            out.push(&r.nid);
            out.push(&r.kind_id);
            out.push(&r.start_byte);
            out.push(&r.end_byte);
            out.push(&r.start_row);
            out.push(&r.start_col);
            out.push(&r.end_row);
            out.push(&r.end_col);
            out.push(&r.content_id);
        }
        out
    },
}

batch_table! {
    // Plain INSERT: same rationale as AstBatch — delete_file_rows
    // clears _source rows per file before reparse.
    SourceBatch, SourceRow,
    "INSERT INTO _source (id, language, path, content_hash, file_id) VALUES ",
    5,
    push_fn: (id: String, language: String, path: String, content_hash: Vec<u8>, file_id: FileId),
    push_body: { SourceRow { id, language, path, content_hash, file_id } },
    flatten: |chunk| {
        let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 5);
        for r in chunk {
            out.push(&r.id);
            out.push(&r.language);
            out.push(&r.path);
            out.push(&r.content_hash);
            out.push(&r.file_id);
        }
        out
    },
}

batch_table! {
    // Merkle-AST `node_content` rows (ADR-0027). One per UNIQUE subtree,
    // with the `content_id` the writer assigned in memory (projection-v9,
    // bead `ley-line-open-9b7d28`) so `node_edge` rows can be built with
    // their endpoint ids already in hand. Plain `INSERT`: the writer only
    // emits a hash it has checked is new to the arena, so a conflict on
    // either key is a writer bug and must fail the pass, not be ignored.
    NodeContentBatch, NodeContentRow,
    "INSERT INTO node_content (content_id, node_hash, node_tag, kind, token, arity) VALUES ",
    6,
    push_fn: (
        content_id: ContentId, node_hash: Vec<u8>, node_tag: i64, kind: String,
        token: Option<String>, arity: i64
    ),
    push_body: { NodeContentRow { content_id, node_hash, node_tag, kind, token, arity } },
    flatten: |chunk| {
        let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 6);
        for r in chunk {
            out.push(&r.content_id);
            out.push(&r.node_hash);
            out.push(&r.node_tag);
            out.push(&r.kind);
            out.push(&r.token);
            out.push(&r.arity);
        }
        out
    },
}

batch_table! {
    // Merkle-AST `node_edge` rows (ADR-0027) — the git-tree object, keyed on
    // the endpoints' `content_id`s (projection-v9, bead
    // `ley-line-open-9b7d28`). `INSERT OR IGNORE` on the (parent_id,
    // ordinal) PK keeps the pre-v9 semantics: a parent whose edges an
    // earlier pass already wrote is a no-op. FK endpoints resolve because
    // `node_content` is flushed first.
    NodeEdgeBatch, NodeEdgeRow,
    "INSERT OR IGNORE INTO node_edge (parent_id, ordinal, child_id, field) VALUES ",
    4,
    push_fn: (parent_id: ContentId, ordinal: i64, child_id: ContentId, field: Option<String>),
    push_body: { NodeEdgeRow { parent_id, ordinal, child_id, field } },
    flatten: |chunk| {
        let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 4);
        for r in chunk {
            out.push(&r.parent_id);
            out.push(&r.ordinal);
            out.push(&r.child_id);
            out.push(&r.field);
        }
        out
    },
}

batch_table! {
    // `node_refs` occurrence rows (ADR-0027). Shape:
    // (token, node_id, source_id, node_hash, container_node_id).
    // node_hash carries the merkle-AST identity of the occurrence
    // (ADR-0027); container_node_id (bead ley-line-open-6e798d) carries
    // the enclosing κ function/method's node_id for per-caller
    // aggregation without a recursive _ast walk. Keyed by
    // token+node_id+source_id, NEVER by node_hash (the one-to-many
    // invariant).
    //
    // Split from the old shared RefBatch when node_defs gained the
    // `canonical_kind` column (mache-parity follow-up to 6e798d) —
    // refs don't get canonical_kind because a ref site's κ kind is
    // `call_expression` etc., not a symbol kind, so the column would
    // always be NULL.
    //
    // `qualifier` (bead ley-line-open-4dde42) is the receiver/selector
    // text on the BARE-token row of a qualified call's dual-emit pair;
    // NULL on the qualified-token row and on genuinely bare calls.
    RefBatch, RefRow,
    "",
    13,
    push_fn: (token: String, nid: Nid, content_id: Option<ContentId>, container_nid: Option<Nid>, qualifier: Option<String>, node_kind: Option<String>, start_byte: Option<i64>, end_byte: Option<i64>, start_row: Option<i64>, start_col: Option<i64>, end_row: Option<i64>, end_col: Option<i64>, kind_id: Option<KindId>),
    push_body: { RefRow { token, nid, content_id, container_nid, qualifier, node_kind, start_byte, end_byte, start_row, start_col, end_row, end_col, kind_id } },
    flatten: |chunk| {
        let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 13);
        for r in chunk {
            out.push(&r.token);
            out.push(&r.nid);
            out.push(&r.content_id);
            out.push(&r.container_nid);
            out.push(&r.qualifier);
            out.push(&r.node_kind);
            out.push(&r.start_byte);
            out.push(&r.end_byte);
            out.push(&r.start_row);
            out.push(&r.start_col);
            out.push(&r.end_row);
            out.push(&r.end_col);
            out.push(&r.kind_id);
        }
        out
    },
}

impl RefBatch {
    fn flush_batched_for(&mut self, conn: &Connection, prefix: &str) -> Result<()> {
        flush_in_batches(conn, &mut self.rows, prefix, 13, |chunk| {
            let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 13);
            for r in chunk {
                out.push(&r.token);
                out.push(&r.nid);
                out.push(&r.content_id);
                out.push(&r.container_nid);
                out.push(&r.qualifier);
                out.push(&r.node_kind);
                out.push(&r.start_byte);
                out.push(&r.end_byte);
                out.push(&r.start_row);
                out.push(&r.start_col);
                out.push(&r.end_row);
                out.push(&r.end_col);
                out.push(&r.kind_id);
            }
            out
        })
    }
}

batch_table! {
    // `node_defs` occurrence rows. Wider than RefBatch by one column:
    // `canonical_kind` (mache-parity follow-up to bead
    // `ley-line-open-6e798d`, cross-repo signal 2026-07-13). κ kind of
    // the def itself so consumers filter by symbol-scope κ kind without
    // JOINing node_content. Same (token, node_id, source_id, node_hash,
    // container_node_id) shape as refs, plus `canonical_kind`.
    DefBatch, DefRow,
    "",
    13,
    push_fn: (
        token: String,
        nid: Nid,
        content_id: Option<ContentId>,
        container_nid: Option<Nid>,
        canonical_kind: Option<&'static str>,
        node_kind: Option<String>, start_byte: Option<i64>, end_byte: Option<i64>, start_row: Option<i64>, start_col: Option<i64>, end_row: Option<i64>, end_col: Option<i64>,
        kind_id: Option<KindId>
    ),
    push_body: { DefRow { token, nid, content_id, container_nid, canonical_kind, node_kind, start_byte, end_byte, start_row, start_col, end_row, end_col, kind_id } },
    flatten: |chunk| {
        let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 13);
        for r in chunk {
            out.push(&r.token);
            out.push(&r.nid);
            out.push(&r.content_id);
            out.push(&r.container_nid);
            out.push(&r.canonical_kind);
            out.push(&r.node_kind);
            out.push(&r.start_byte);
            out.push(&r.end_byte);
            out.push(&r.start_row);
            out.push(&r.start_col);
            out.push(&r.end_row);
            out.push(&r.end_col);
            out.push(&r.kind_id);
        }
        out
    },
}

impl DefBatch {
    fn flush_batched_for(&mut self, conn: &Connection, prefix: &str) -> Result<()> {
        flush_in_batches(conn, &mut self.rows, prefix, 13, |chunk| {
            let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 13);
            for r in chunk {
                out.push(&r.token);
                out.push(&r.nid);
                out.push(&r.content_id);
                out.push(&r.container_nid);
                out.push(&r.canonical_kind);
                out.push(&r.node_kind);
                out.push(&r.start_byte);
                out.push(&r.end_byte);
                out.push(&r.start_row);
                out.push(&r.start_col);
                out.push(&r.end_row);
                out.push(&r.end_col);
                out.push(&r.kind_id);
            }
            out
        })
    }
}

batch_table! {
    // `_imports` rows (alias, path, source_id). No `node_hash` — imports are
    // a flat alias→path projection, not an AST occurrence.
    ImportBatch, ImportRow,
    "INSERT INTO _imports (alias, path, source_id) VALUES ",
    3,
    push_fn: (alias: String, path: String, source_id: String),
    push_body: { ImportRow { alias, path, source_id } },
    flatten: |chunk| {
        let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 3);
        for r in chunk {
            out.push(&r.alias);
            out.push(&r.path);
            out.push(&r.source_id);
        }
        out
    },
}

batch_table! {
    // ADR-0028 source-blob rows (bead `ley-line-open-9e4416`, Phase 1 dual-
    // store). `INSERT OR IGNORE` on the `blob_hash` PK == intrinsic dedup:
    // two files with byte-identical source content share one blob (F5s).
    // Phase 1 blob unit is per-file; sub-file (CDC) refinement composes with
    // ley-line ADR-014 downstream.
    SourceBlobBatch, SourceBlobRow,
    "INSERT OR IGNORE INTO source_blobs (blob_hash, blob_bytes) VALUES ",
    2,
    push_fn: (blob_hash: Vec<u8>, blob_bytes: Vec<u8>),
    push_body: { SourceBlobRow { blob_hash, blob_bytes } },
    flatten: |chunk| {
        let mut out: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 2);
        for r in chunk {
            out.push(&r.blob_hash);
            out.push(&r.blob_bytes);
        }
        out
    },
}

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Result of a parse operation, including stats and changed file list.
#[derive(Debug)]
pub struct ParseResult {
    /// Number of files successfully parsed.
    pub parsed: u64,
    /// Number of files skipped (unchanged mtime+size).
    pub unchanged: u64,
    /// Number of stale files deleted.
    pub deleted: u64,
    /// Number of files that failed to parse.
    pub errors: u64,
    /// Relative paths of files that were actually parsed (not skipped).
    pub changed_files: Vec<String>,
    /// ADR-0047 D-ii: the arena's `storeRoot` after this pass, the directory
    /// Merkle root of the committed `_tree`.
    pub store_root: leyline_core::Hash,
}

/// A pass whose transaction committed. The steps after `COMMIT` (moving
/// the sidecars into place, the index builds, the head write) change no
/// committed row, so their failure is reported beside the result, not in
/// place of it: the rows landed either way (bead `ley-line-open-5db28e`).
#[derive(Debug)]
pub(crate) struct Committed {
    pub result: ParseResult,
    /// What failed after `COMMIT`, if anything. The arena holds the
    /// committed rows; its head or sidecars may still describe the
    /// previous pass until a later pass succeeds.
    pub post_commit: Option<anyhow::Error>,
}

impl Committed {
    /// The result, or the post-commit failure as the pass's error: what a
    /// whole-tree parse reports, since its head is the run's receipt (bead
    /// `ley-line-open-0c8ee7`).
    fn into_result(self) -> Result<ParseResult> {
        match self.post_commit {
            None => Ok(self.result),
            Some(e) => Err(e),
        }
    }
}

/// Bytes a pass reads from memory instead of from disk.
enum InMemory<'a> {
    /// ADR-0040 D3: the files one proposal writes, keyed by `_source.id`,
    /// and the files it removes (bead `ley-line-open-47fb03`): a removed
    /// file is out of the tree whether or not the directory holds it. The
    /// rest of the tree is untouched. Built by
    /// [`crate::source_write::propose`] and by a checkout's reconcile.
    Written {
        files: &'a BTreeMap<String, Vec<u8>>,
        removed: &'a BTreeSet<String>,
        edits: &'a TreeEdits,
    },
    /// ADR-0040 D6: the whole tree, keyed by `_tree` path, read from
    /// `source_blobs` by `leyline rebuild`, with its modes and directories
    /// in `edits`. No file is read from disk.
    Tree {
        files: &'a BTreeMap<String, Vec<u8>>,
        edits: &'a TreeEdits,
    },
}

/// The `_meta` key a whole-directory pass records its `--language` filter
/// under; a proposal's pass projects under it (ADR-0045 T3).
pub(crate) const PROJECTION_LANGUAGE_KEY: &str = "projection_language";

/// `_meta` key of the unbound-reference count the head records, kept with
/// the rows it counts (bead `ley-line-open-8c8ded`).
pub const UNBOUND_FACTS_KEY: &str = "unbound_facts";

/// What a pass read from memory changes in the manifest beyond file bytes
/// (ADR-0045 T1): a written file's mode (absent: the entry's current mode,
/// or regular for a new file), and directories made and removed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TreeEdits {
    pub modes: BTreeMap<String, crate::tree::Mode>,
    pub mkdirs: BTreeSet<String>,
    pub rmdirs: BTreeSet<String>,
}

impl InMemory<'_> {
    fn bytes(&self, rel: &str) -> Option<&Vec<u8>> {
        match self {
            InMemory::Written { files, .. } | InMemory::Tree { files, .. } => files.get(rel),
        }
    }

    fn removes(&self, rel: &str) -> bool {
        match self {
            InMemory::Written { removed, .. } => removed.contains(rel),
            InMemory::Tree { .. } => false,
        }
    }

    fn edits(&self) -> &TreeEdits {
        match self {
            InMemory::Written { edits, .. } | InMemory::Tree { edits, .. } => edits,
        }
    }
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Orchestrate a multi-file parse of `source` into `output` (file-backed).
///
/// Opens a file-backed SQLite connection with portable pragmas, then
/// delegates to [`parse_into_conn`].
pub fn cmd_parse(source: &Path, output: &Path, lang_filter: Option<&str>) -> Result<()> {
    if !source.is_dir() {
        bail!("{} is not a directory", source.display());
    }

    let conn = Connection::open(output).with_context(|| format!("open {}", output.display()))?;
    // Perf pragmas for file-backed bulk insert.
    // DELETE journal (not WAL) — the .db is a portable snapshot. WAL requires
    // -shm/-wal sidecar files on the same filesystem, breaking portability.
    // synchronous=OFF — no fsync during batch (re-parse on crash is safe).
    // page_size=65536 — larger B-tree pages, fewer page splits.
    // cache_size=-262144 (256 MB) — fits the working set of `_ast` (~120 MB)
    //   + `nodes` (~80 MB) entirely in memory for the mache benchmark. The
    //   prior 64 MB cap forced LRU eviction during the bulk-insert pass,
    //   causing repeated re-reads of B-tree interior pages. At registry-
    //   repo scale the cache caps gracefully via SQLite's LRU eviction.
    // temp_store=MEMORY — rollback journal stays in RAM (we're not crash-
    //   safe with synchronous=OFF anyway; a crash mid-parse discards the
    //   half-built db and the user reparses cold).
    // mmap_size=256 MB — memory-map the db file so SQLite reads (e.g. PK
    //   lookups during INSERT) go through the kernel page cache directly
    //   instead of pread/copy-to-buffer per page.
    conn.pragma_update(None, "journal_mode", "DELETE")?;
    conn.pragma_update(None, "synchronous", "OFF")?;
    conn.pragma_update(None, "page_size", "65536")?;
    conn.pragma_update(None, "cache_size", "-262144")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "mmap_size", 268_435_456_i64)?;

    let result = parse_into_conn(&conn, source, lang_filter, None)?;
    eprintln!(
        "{} parsed, {} unchanged, {} deleted, {} errors -> {}",
        result.parsed,
        result.unchanged,
        result.deleted,
        result.errors,
        output.display()
    );

    // Skip the SQLite connection's Drop on the way out — on macOS the
    // close call burns ~65 ms (cache teardown + page-table release),
    // which is pure user-visible wall time after the real work is
    // done. With `synchronous=OFF` and `journal_mode=DELETE` there's
    // no pending fsync owed and no journal to clean up (the journal
    // was deleted at COMMIT). The kernel will close the FD when the
    // process exits.
    //
    // The `libc::_exit` shortcut that bypasses the rest of the rust
    // shutdown lives in `cli/src/main.rs` (gated to the parse subcommand
    // success path only). It is not reachable from this function, from
    // integration tests, or from the daemon path — those still go
    // through normal Drop. This `mem::forget` is the local saving:
    // ~65ms of SQLite FD-teardown that the kernel will reclaim on
    // process exit anyway.
    //
    // See bead `ley-line-open-cbbedf` Attack 3.
    std::mem::forget(conn);

    Ok(())
}

/// Parse `source` into an already-open connection.
///
/// The caller is responsible for opening the connection (file-backed or
/// `:memory:`) and setting appropriate pragmas. This function creates
/// the schema if needed, then runs incremental parallel parse.
///
/// `scope` restricts the parse to a subset of relative paths (e.g. the dirty
/// set from the git watcher). When `Some`, only files in the scope are stat'd
/// and reparsed, and only those paths are considered for deletion. When
/// `None`, the entire `source` tree is walked.
/// The ordinal an injected-subtree id takes within its host file.
///
/// projection-v5 lays a file's 24-bit ordinal space out in one order: the AST
/// entries take `0..ast_entries` in pre-order (index == the pointer store's
/// blob_ord; since extraction epoch 7 the code entries in pre-order, then the
/// comment entries, [`order_ast_entries`]), and injected-subtree ids — which carry fact rows but no
/// `_ast`/`nodes` row — take the ordinals immediately after, in fold order.
/// `j` therefore counts from the AST entry count, not from zero.
fn injected_ordinal(ast_entries: usize, j: usize) -> usize {
    ast_entries + j
}

/// Exclusive upper bound on the ordinals one parsed file will mint — the
/// ordinal just past the last injected id.
///
/// The 24-bit bound check and the injected assignment must agree on the
/// layout or a file could pass the check and then mint an ordinal outside its
/// own range, so both read it from here.
fn ordinal_space_needed(ast_entries: usize, injected: usize) -> usize {
    injected_ordinal(ast_entries, injected)
}

/// A file with more nodes than its ordinals can name is one the projection
/// cannot take.
fn check_ordinal_space(rel: &str, ordinals: usize) -> Result<()> {
    anyhow::ensure!(
        (ordinals as i64) <= leyline_schema::NID_ORDINAL_MASK,
        "{rel}: file exceeds the 24-bit per-file ordinal space ({ordinals} nodes)",
    );
    Ok(())
}

/// projection-v5 refuses a pre-v5 arena rather than migrating it: the
/// projection is DERIVED-ONLY (no identity domain — TABLE_CONTRACT §1),
/// so a stale arena is rebuilt by a cold reparse, never patched in
/// place. Without this guard, `CREATE TABLE IF NOT EXISTS` would no-op
/// against the old TEXT-keyed tables and the first INSERT would fail
/// with a confusing "no column named nid".
///
/// Two detection layers (seam-audit COMMENT-1): the version label when
/// present, AND a direct shape probe — arenas written before the
/// `projection_schema_version` key existed carry no label at all, and
/// the label check alone would wave them through. The shape probe also
/// cannot false-refuse a crashed half-built v5 arena, because a v5
/// `nodes` table always has the `nid` column from its first CREATE.
///
/// Called from the parse path AND from the daemon's warm-start branches
/// (publication-audit F1): a serve-only daemon (`--source` unset) never
/// parses, and without the open-time check it would publish a v4 image
/// to the arena and serve ops that each die with per-op "no such column:
/// nid" noise instead of this one actionable refusal.
///
/// A db with no `_source` has no projection to refuse — cold starts and
/// fresh live dbs pass through. (`_source` is the file registry every
/// projection since v1 carries; `_file_index`, the previous probe target,
/// left the projection in v6 — bead `ley-line-open-8f37c4`.)
pub(crate) fn refuse_pre_v5_projection(conn: &Connection) -> Result<()> {
    if conn.prepare("SELECT 1 FROM _source LIMIT 1").is_err() {
        return Ok(());
    }
    if let Ok(Some(stored)) = get_meta(conn, "projection_schema_version")
        && stored != crate::daemon::version::PROJECTION_SCHEMA_VERSION
    {
        bail!(
            "this arena was written by {stored}; this binary writes {}. The \
             projection is derived state, but the same .db is the store: \
             deleting it also deletes every accepted write that is not in a \
             source checkout. With the checkout current, delete the .db (its \
             sibling .capnp segment files keep their lineage) and reparse \
             cold; otherwise read the files out with the release that wrote \
             it first.",
            crate::daemon::version::PROJECTION_SCHEMA_VERSION,
        );
    }
    let nodes_lacks_nid: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='nodes') \
             AND NOT EXISTS(SELECT 1 FROM pragma_table_info('nodes') WHERE name='nid')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if nodes_lacks_nid {
        bail!(
            "this arena's `nodes` table predates {} (no `nid` column — a \
             pre-versioning legacy shape). The projection is derived state, \
             but the same .db is the store: deleting it also deletes every \
             accepted write that is not in a source checkout. With the \
             checkout current, delete the .db and reparse cold.",
            crate::daemon::version::PROJECTION_SCHEMA_VERSION,
        );
    }
    Ok(())
}

pub fn parse_into_conn(
    conn: &Connection,
    source: &Path,
    lang_filter: Option<&str>,
    scope: Option<&[String]>,
) -> Result<ParseResult> {
    parse_into_conn_with(conn, source, lang_filter, scope, None)?.into_result()
}

/// Project written files through the cold parse (ADR-0040 D3), in one pass
/// and one transaction, and remove the `removed` files' rows in the same
/// transaction (bead `ley-line-open-47fb03`). The pass is scoped to those
/// paths and reads the written bytes from `written`, never from disk; a
/// removed file is removed whether or not the directory holds it, and
/// `edits` sets modes and makes and removes directories (ADR-0045 T1). A
/// written file that does not parse is stored with a diagnostic (T3). `Ok`
/// means the transaction committed; a failure after `COMMIT` rides in
/// [`Committed::post_commit`].
pub(crate) fn parse_written_files(
    conn: &Connection,
    source: &Path,
    written: &BTreeMap<String, Vec<u8>>,
    removed: &BTreeSet<String>,
    edits: &TreeEdits,
) -> Result<Committed> {
    let scope: Vec<String> = written.keys().chain(removed).cloned().collect();
    parse_into_conn_with(
        conn,
        source,
        None,
        Some(&scope),
        Some(InMemory::Written {
            files: written,
            removed,
            edits,
        }),
    )
}

/// The manifest's part of [`parse_written_files`], inside the caller's
/// transaction: `_tree` and `source_blobs` hold what is written, and nothing
/// is projected (ADR-0050 W3, [`crate::behind::accept`]).
pub(crate) fn sync_written(
    conn: &Connection,
    source: &Path,
    written: &BTreeMap<String, Vec<u8>>,
    removed: &BTreeSet<String>,
    edits: &TreeEdits,
) -> Result<()> {
    let scope: Vec<String> = written.keys().chain(removed).cloned().collect();
    tree_sync::sync(
        conn,
        source,
        tree_sync::Reach::Paths(&scope),
        Some(&InMemory::Written {
            files: written,
            removed,
            edits,
        }),
        &tree_sync::Outcomes {
            projected: &HashMap::new(),
            unprojected: &BTreeMap::new(),
        },
    )
}

/// Parse a daemon's checkout from disk, except the files in `kept`, whose
/// bytes come from `kept` whether or not the directory holds them, and the
/// files in `removed`, which stay out of the store whether or not it does
/// (beads `ley-line-open-60f39f`, `ley-line-open-47fb03`). `kept` carries
/// the stored bytes of each file whose two sides differ (a conflict, or a
/// file the directory refused), `dirs` each such directory, and `removed`
/// each path the store does not hold that the directory still does, so a
/// pass over the directory overrides neither side.
pub(crate) fn parse_checkout(
    conn: &Connection,
    source: &Path,
    lang_filter: Option<&str>,
    scope: Option<&[String]>,
    kept: &BTreeMap<String, Vec<u8>>,
    dirs: BTreeSet<String>,
    removed: &BTreeSet<String>,
) -> Result<ParseResult> {
    let edits = TreeEdits {
        mkdirs: dirs,
        ..TreeEdits::default()
    };
    parse_into_conn_with(
        conn,
        source,
        lang_filter,
        scope,
        Some(InMemory::Written {
            files: kept,
            removed,
            edits: &edits,
        }),
    )?
    .into_result()
}

/// The language a file under the tree is parsed as: by extension, then by
/// file name (Dockerfile and the like), and `None` when the pass would
/// skip it, including when `lang_filter` names another language.
pub(crate) fn file_language(path: &Path, lang_filter: Option<TsLanguage>) -> Option<TsLanguage> {
    let lang = path
        .extension()
        .and_then(|e| e.to_str())
        .and_then(TsLanguage::from_extension)
        .or_else(|| {
            path.file_name()
                .and_then(|n| n.to_str())
                .and_then(TsLanguage::from_filename)
        })?;
    match lang_filter {
        Some(filter) if lang != filter => None,
        _ => Some(lang),
    }
}

/// Project a whole tree whose file bytes are `files` (`_tree` path →
/// bytes), with the modes and directories `edits` names, through the cold
/// parse, as if `source` held exactly that tree (ADR-0040 D6, ADR-0045).
/// Nothing is read from disk and `source` need not exist; it only names
/// the root the `_source.path` column is rendered under.
pub(crate) fn parse_tree_from_memory(
    conn: &Connection,
    source: &Path,
    files: &BTreeMap<String, Vec<u8>>,
    edits: &TreeEdits,
) -> Result<ParseResult> {
    parse_into_conn_with(
        conn,
        source,
        None,
        None,
        Some(InMemory::Tree { files, edits }),
    )?
    .into_result()
}

fn parse_into_conn_with(
    conn: &Connection,
    source: &Path,
    lang_filter: Option<&str>,
    scope: Option<&[String]>,
    memory: Option<InMemory<'_>>,
) -> Result<Committed> {
    // A pass over some paths takes in every path the projection owes besides
    // (ADR-0050 W3), as the store holds it, except where the pass has its own
    // word on one. A whole pass projects every path as it is.
    let owed = match scope {
        Some(_) => crate::behind::owed(conn)?,
        None => None,
    };
    let (Some(scope), Some(owed)) = (scope, owed) else {
        return parse_pass(conn, source, lang_filter, scope, memory);
    };
    // Whoever has the word on an owed path, the pass is over it: it settles
    // them all, and what the path held before leaves the projection here or
    // not at all.
    let mut paths: BTreeSet<String> = scope.iter().cloned().collect();
    paths.extend(owed.files.keys().chain(&owed.gone).cloned());
    let crate::behind::Owed {
        mut files,
        mut gone,
        mut dirs,
    } = owed;
    for path in scope {
        files.remove(path);
        gone.remove(path);
        dirs.remove(path);
    }
    let mut edits = TreeEdits::default();
    if let Some(InMemory::Written {
        files: written,
        removed,
        edits: theirs,
    }) = memory
    {
        for (path, bytes) in written {
            gone.remove(path);
            dirs.remove(path);
            files.insert(path.clone(), bytes.clone());
        }
        // A directory made, kept or removed is no file.
        for path in removed.iter().chain(&theirs.mkdirs).chain(&theirs.rmdirs) {
            files.remove(path);
            dirs.remove(path);
            gone.insert(path.clone());
        }
        edits = theirs.clone();
    }
    edits.mkdirs.extend(dirs);
    let paths: Vec<String> = paths.into_iter().collect();
    let memory = InMemory::Written {
        files: &files,
        removed: &gone,
        edits: &edits,
    };
    parse_pass(conn, source, lang_filter, Some(&paths), Some(memory))
}

/// One pass, over exactly the paths it is given.
fn parse_pass(
    conn: &Connection,
    source: &Path,
    lang_filter: Option<&str>,
    scope: Option<&[String]>,
    memory: Option<InMemory<'_>>,
) -> Result<Committed> {
    // The bytes of `rel`, when this pass reads it from memory.
    let written_bytes = |rel: &str| -> Option<&Vec<u8>> { memory.as_ref()?.bytes(rel) };
    // Whether this pass takes `rel` out of the tree, whatever the disk holds.
    let removed = |rel: &str| memory.as_ref().is_some_and(|m| m.removes(rel));
    let tree_in_memory = match &memory {
        Some(InMemory::Tree { files, .. }) => Some(*files),
        _ => None,
    };
    // A whole-directory pass walks the tree once: its files are what the
    // parse may project, and its files, symlinks and directories are what
    // the store holds (ADR-0045 T3).
    let mut walked: Option<crate::walk::Walked> = None;
    // A pass that has every path of it in memory reads no directory.
    let reads_disk = match scope {
        None => tree_in_memory.is_none(),
        Some(paths) => paths
            .iter()
            .any(|p| written_bytes(p).is_none() && !removed(p)),
    };
    if reads_disk && !source.is_dir() {
        bail!("{} is not a directory", source.display());
    }

    // A whole-directory pass records its `--language` filter; a proposal's
    // pass, which names none, projects under the one recorded, so the
    // projection is the same whichever path wrote a file (ADR-0045 T3).
    let recorded_filter = match (&memory, lang_filter) {
        (Some(InMemory::Written { .. }), None) => {
            get_meta(conn, PROJECTION_LANGUAGE_KEY).ok().flatten()
        }
        _ => None,
    };
    let filter_name = lang_filter.map(str::to_string).or(recorded_filter);
    let lang_filter = filter_name
        .as_deref()
        .map(TsLanguage::from_name)
        .transpose()
        .context("invalid --lang")?;

    let files = if let Some(scope) = scope {
        // Scoped pass — caller (typically git watcher) supplied the file set.
        // Pre-size to scope.len(): we may filter out vanished paths but
        // never grow beyond that bound.
        let mut v: Vec<PathBuf> = Vec::with_capacity(scope.len());
        let mut on_disk = crate::walk::Entries::new(source);
        for rel in scope {
            let abs = source.join(rel);
            // A symlink on disk is stored by the tree sync, never parsed
            // through to its target (ADR-0045 T3).
            let regular_file = matches!(on_disk.at(rel), Ok(Some(m)) if m.is_file());
            if !removed(rel) && (regular_file || written_bytes(rel).is_some()) {
                v.push(abs);
            }
        }
        v
    } else if let Some(files) = tree_in_memory {
        // The tree is exactly the in-memory set.
        files.keys().map(|rel| source.join(rel)).collect()
    } else {
        // Full-tree walk — collect_files doesn't know the file count up
        // front (no cheap way without a pre-pass), so the inner Vec
        // resizes during traversal. Acceptable trade-off: registry-scale
        // walks dominated by stat/readdir cost, not Vec resizing.
        let walk = crate::walk::walk_tree(source)?;
        let mut v = walk.files.clone();
        walked = Some(walk);
        // A file read from memory is in the tree whether or not the
        // directory holds it (a checkout conflict whose directory side
        // was deleted, `parse_checkout`).
        // A removed file is out of the tree whether or not the directory
        // holds it (a path the store deleted whose directory side could
        // not be removed, or changed since).
        if let Some(InMemory::Written { files, removed, .. }) = &memory {
            v.retain(|abs| {
                let rel = abs.strip_prefix(source).unwrap_or(abs);
                !removed.contains(rel.to_string_lossy().as_ref())
            });
            let walked: HashSet<PathBuf> = v.iter().cloned().collect();
            v.extend(
                files
                    .keys()
                    .map(|rel| source.join(rel))
                    .filter(|abs| !walked.contains(abs)),
            );
        }
        v
    };

    // Check if tables already exist (incremental mode).
    let incremental = conn.prepare("SELECT 1 FROM _source LIMIT 1").is_ok();

    refuse_pre_v5_projection(conn)?;

    // Tables only (no secondary indexes). At registry-repo scale the
    // bulk INSERT loop pays O(rows × indexes × log N) on B-tree
    // maintenance — the mache benchmark (764 files, 534k _ast rows)
    // attributes ~3s of the 4.1s insert phase to per-row index
    // updates. Indexes get rebuilt in one shot after `COMMIT` via
    // `create_post_load_indexes`. See bead `ley-line-open-9ccbc7`.
    create_ast_tables(conn)?;
    create_refs_tables(conn)?;
    // Merkle-AST IR (ADR-0027): node_content/node_edge. The occurrence
    // tables' subtree pointer is in their base DDL (`node_hash` as of
    // projection-v5, `content_id` as of v10) — an older arena is refused at
    // open, not patched.
    create_ir_tables(conn)?;
    // The ADR-0026 pointer store (`capnp_blobs`, `_ast_blob`) is retired at
    // projection-v8 (ADR-0040 D5, bead `ley-line-open-f30fdf`): it was a
    // second stored copy of the syntax tree that nothing read.
    // ADR-0028 Phase 1 dual-store (bead `ley-line-open-9e4416`): source_blobs
    // lands alongside `_source`. `_source.content_hash` (already populated for
    // the Σ head chain) becomes the FK-shaped pointer into source_blobs. F1s
    // (round-trip integrity), F4s (cross-gen dedup), F5s (cross-file dedup),
    // F-rename, and F-git assert continuous agreement.
    create_source_blobs_table(conn)?;
    // Arena-resident query overrides (bead `ley-line-open-e72629`): the
    // override-blob store lands with the rest of the schema so `resolve_query_set`
    // below reads a well-formed (possibly empty) `_queries`/`query_blobs` pair,
    // and so the FK check at COMMIT finds both tables present.
    create_query_blob_tables(conn)?;
    create_index_schema(conn)?;
    // ADR-0045 T1, T3: the store's manifest and the parse's diagnostics.
    crate::tree::ensure_tables(conn)?;

    let mtime = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64;

    // Root directory presentation row (nid -1). `ensure_dir_nodes` with a
    // root-level path seeds exactly the root.
    ensure_dir_nodes(conn, "_", mtime)?;

    // ---- Classify files ----

    // A scoped pass looks up its own paths only: every use below is of a path
    // in scope, and reading the rest made one write cost what the repository
    // costs (ADR-0050 W1).
    let old_index = match (incremental, scope) {
        (false, _) => HashMap::new(),
        (true, None) => read_file_stats(conn)?,
        (true, Some(paths)) => {
            let mut stats = HashMap::with_capacity(paths.len());
            for rel in paths {
                if let Some(stat) = read_file_stat(conn, rel)? {
                    stats.insert(rel.clone(), stat);
                }
            }
            stats
        }
    };

    // The mutation identity for each already-projected file, read once per pass
    // alongside the stat index. Consulted only when the stat pair MOVED, so a
    // fully-unchanged tree never pays for it (bead `ley-line-open-8f37c4`).
    // `_source.id` is the file's rel path — the same key `old_index` uses.
    let old_hashes: HashMap<String, Vec<u8>> = match (incremental, scope) {
        (false, _) => HashMap::new(),
        (true, None) => {
            let mut stmt = conn
                .prepare("SELECT id, content_hash FROM _source WHERE content_hash IS NOT NULL")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            rows.collect::<std::result::Result<HashMap<_, _>, _>>()?
        }
        (true, Some(paths)) => {
            let mut stmt = conn.prepare_cached(
                "SELECT content_hash FROM _source WHERE id = ?1 AND content_hash IS NOT NULL",
            )?;
            let mut hashes = HashMap::with_capacity(paths.len());
            for rel in paths {
                if let Some(hash) = stmt.query_row([rel], |r| r.get(0)).optional()? {
                    hashes.insert(rel.clone(), hash);
                }
            }
            hashes
        }
    };

    // Extraction-rules provenance (bead `ley-line-open-20988a`).
    // Derived facts (node_defs/node_refs/_imports) are keyed on
    // node_hash — a fold over source bytes — so a rules change with
    // unchanged sources is invisible to both the mtime+size skip below
    // and the sheaf's node_hash invalidation (v0.7.8 shipped exactly
    // this: extract_go emission changed, existing arenas kept serving
    // the old node_refs). Compare the epoch that produced the arena's
    // facts against this binary's; on any disagreement — including the
    // missing row every pre-epoch arena has — disable the
    // unchanged-skip so this pass re-derives every file. A rules
    // change is inherently global: one-shot invalidation here, and the
    // sheaf repopulates from the reparse like any other change.
    let extraction_epoch = current_extraction_epoch().to_string();
    // Composite injection epoch (bead `ley-line-open-c822a6`): injected
    // facts depend on inputs the scalar epoch does not see — the host's
    // injections.scm, the injected language's tags.scm, and both
    // grammars. Same staleness shape as above, so the same gate: ANY
    // disagreement (including the missing row every pre-injection arena
    // has) disables the unchanged-skip. The missing-row case is also
    // what delivers injected facts to existing arenas on upgrade — no
    // EXTRACTION_EPOCH bump accompanies the injections feature.
    let injection_epoch = leyline_ts::injections::current_injection_epoch();

    // Arena-resident query overrides (bead `ley-line-open-e72629`): resolve the
    // effective query set (compiled defaults + TRUSTED arena overrides) once per
    // pass. The allowlist is operator-controlled via env — the arena writer must
    // not be able to self-trust a blob. An untrusted/corrupt override is ignored
    // with exactly one stderr line (compiled fallback); a trusted-but-malformed
    // one fails the whole pass loud.
    let trusted_hashes = trusted_query_hashes_from_env();
    let resolution = leyline_ts::query_engine::resolve_query_set(conn, &trusted_hashes)?;
    for w in &resolution.warnings {
        eprintln!("warn: {w}");
    }
    let query_set = resolution.query_set;
    // Composite query-set epoch — the active override set is a fact-derivation
    // input the scalar extraction_epoch does not see (swapping an arena's
    // override changes emission for byte-identical sources). Same staleness
    // shape as extraction/injection epochs: ANY disagreement — including the
    // missing row every pre-override arena has — disables the unchanged-skip and
    // forces re-derivation; the missing-row case also delivers overrides to an
    // existing arena on first adoption.
    let query_set_epoch = leyline_ts::query_engine::query_set_epoch(&query_set);

    let epoch_current = incremental
        && get_meta(conn, "extraction_epoch").ok().flatten().as_deref()
            == Some(extraction_epoch.as_str())
        && get_meta(conn, "injection_epoch").ok().flatten().as_deref()
            == Some(injection_epoch.as_str())
        && get_meta(conn, "query_set_epoch").ok().flatten().as_deref()
            == Some(query_set_epoch.as_str())
        // The node_hash ADDRESS lineage. The three epochs above guard derived
        // FACTS going stale when emission rules change; this guards derived
        // ADDRESSES going stale when the κ map does, since κ is in the
        // node_hash preimage. Same staleness shape, one level down — and the
        // same treatment of a MISSING row (every pre-marker arena) as
        // disagreement, so absence reads as stale rather than as current.
        && get_meta(conn, "ir_schema_version").ok().flatten().as_deref()
            == Some(IR_SCHEMA_VERSION);
    if incremental && !epoch_current {
        eprintln!(
            "extraction epoch changed (binary epoch {extraction_epoch}, \
             injection composite {injection_epoch}, query-set {query_set_epoch}, \
             ir-schema {IR_SCHEMA_VERSION}); re-deriving facts for all files",
        );
    }

    // Pre-allocate worst-case (every file gets reparsed) to avoid Vec
    // resizes during the classification loop. At registry-repo scale
    // (50k+ files) the default doubling-resize pattern would do
    // ~16 reallocations from 4-element initial capacity to 50000.
    let mut to_parse: Vec<FileToParse> = Vec::with_capacity(files.len());
    let mut unchanged = 0u64;
    let mut oversized = 0u64;
    // ADR-0045 T3: files the parse took up and could not project (oversized,
    // binary), with why — stored with a diagnostic — and the files it
    // projected, with their blob and their first syntax error if any.
    let mut unprojected: BTreeMap<String, String> = BTreeMap::new();
    let mut projected_now: HashMap<String, ([u8; 32], Option<SyntaxError>)> = HashMap::new();
    // Symlinks written by this pass: stored, not projected, no diagnostic.
    let mut unprojected_links: Vec<String> = Vec::new();

    let owed = crate::behind::paths(conn)?;
    for path in &files {
        let Some(lang) = file_language(path, lang_filter) else {
            continue;
        };

        let rel = path.strip_prefix(source).unwrap_or(path);
        let rel_str = rel.to_string_lossy().to_string();

        // A written file has no stat pair: its mtime is the write's, its size
        // the written bytes'.
        let written_here = written_bytes(&rel_str);
        // A symlink is stored, never projected (ADR-0045 T3): bytes written
        // with the symlink mode, or over a symlink without naming a mode,
        // are its target. A file it replaces leaves the projection.
        if written_here.is_some() {
            let mode = match memory
                .as_ref()
                .and_then(|m| m.edits().modes.get(&rel_str).copied())
            {
                Some(mode) => Some(mode),
                None => match crate::tree::exists(conn)
                    .then(|| crate::tree::entry(conn, &rel_str))
                    .transpose()?
                    .flatten()
                {
                    Some(crate::tree::Entry::File { mode, .. }) => Some(mode),
                    _ => None,
                },
            };
            if mode == Some(crate::tree::Mode::Symlink) {
                unprojected_links.push(rel_str);
                continue;
            }
        }
        let may_skip = epoch_current && !owed.contains(&rel_str);
        let (file_mtime, file_size) = match written_here {
            Some(bytes) => (mtime, bytes.len() as i64),
            None => {
                let meta =
                    std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
                let file_mtime = meta
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as i64;
                (file_mtime, meta.len() as i64)
            }
        };

        // Fast path: the stat pair agrees, so the bytes are almost certainly
        // unchanged and we skip without reading. `mtime` here is NANOSECOND
        // resolution, which is what makes a stat pair usable at all — the
        // false-negative this would otherwise carry (same tick, same size,
        // different bytes) needs two writes inside one nanosecond.
        if may_skip
            && let Some(&(old_m, old_s)) = old_index.get(&rel_str)
            && file_mtime == old_m
            && file_size == old_s
        {
            unchanged += 1;
            continue;
        }

        // Slow path: the stat pair MOVED, which is not the same as the content
        // changing. `touch`, `git checkout`, a CI fetch, and an editor
        // save-with-no-edit all rewrite mtime while leaving bytes identical —
        // and reprojecting an identical file costs a full parse + insert
        // (measured 825ms on a 460-file tree) to reproduce byte-for-byte what
        // is already stored.
        //
        // `_source.content_hash` is the mutation identity and is already
        // populated for every projected file, so ask it before doing the work.
        // The read costs ~0.04ms per file against the ~1.8ms parse + insert it
        // avoids, and it is paid ONLY by files whose stat moved.
        //
        // This is `ley-line-open-b82f56`'s conclusion — a freshness witness must
        // be a mutation identity, not a stat pair — applied to the parse path,
        // which never adopted it (bead `ley-line-open-8f37c4`).
        // σ through the one content-address surface (`ContentAddressed::hash`),
        // never inline blake3 — the same path `_source.content_hash` was
        // written on, enforced by `lint:blake3`. Comparing against a hash
        // computed any other way would be a silent mismatch.
        if may_skip
            && let Some(stored_hash) = old_hashes.get(&rel_str)
            && let Some(bytes) = match written_here {
                Some(b) => Some(b.clone()),
                None => std::fs::read(path).ok(),
            }
            && bytes.hash().as_bytes()[..] == stored_hash[..]
        {
            unchanged += 1;
            continue;
        }

        // Scale guard: reject files above MAX_PARSE_FILE_SIZE. tree-sitter
        // parses the full source in memory; a 100MB+ file (generated YAML
        // dump, vendored package-lock, minified bundle) would either OOM
        // the worker or take many minutes producing nodes that have no
        // semantic value anyway.
        // The store holds it; the projection does not (ADR-0045 T3).
        if file_size > MAX_PARSE_FILE_SIZE {
            log::warn!(
                "skip {rel_str}: size {file_size} bytes exceeds MAX_PARSE_FILE_SIZE \
                 ({MAX_PARSE_FILE_SIZE} bytes)",
            );
            unprojected.insert(
                rel_str,
                format!(
                    "not projected: {file_size} bytes exceeds MAX_PARSE_FILE_SIZE \
                     ({MAX_PARSE_FILE_SIZE} bytes)"
                ),
            );
            oversized += 1;
            continue;
        }

        to_parse.push((rel_str, path.clone(), lang, file_mtime, file_size));
    }

    // Unified code-fact IR (ADR-0027): enforce `fact_edges` FK endpoints at
    // write time so a dangling edge is a loud insert error, not a silently-
    // zeroed downstream JOIN (the be6136 lesson). `foreign_keys` is a
    // per-connection, no-op-inside-a-transaction pragma, so it must be set
    // before BEGIN. Set here in `parse_into_conn` (not `cmd_parse`) so the
    // in-memory test path gets it too. Only `fact_edges` has FKs; the other
    // tables predate this and are unaffected, including the delete_file_rows
    // sweep below (it touches no FK relationship).
    conn.pragma_update(None, "foreign_keys", "ON")?;

    // The transaction opens BEFORE the stale-row sweep, so a pass that fails
    // after deleting a file's rows restores them instead of committing the
    // deletion alone. A written file (ADR-0040 D3) depends on this: a write
    // that does not project leaves the arena as it was.
    conn.execute_batch("BEGIN")?;

    // Roll back on any bail between here and COMMIT. parse_into_conn runs
    // on the daemon's long-lived writer connection and the watcher survives
    // a failed parse; without this, an in-transaction error (ordinal-space
    // overflow, parent-unmapped bail, constraint violation) leaves that
    // connection inside the open transaction — every later reparse then
    // fails at BEGIN until restart, and interim writer-connection writes
    // silently join the zombie transaction (publication-audit F2, bead
    // `ley-line-open-17c271`).
    struct TxRollbackGuard<'c> {
        conn: &'c Connection,
        armed: bool,
    }
    impl Drop for TxRollbackGuard<'_> {
        fn drop(&mut self) {
            if self.armed {
                // Best-effort: the original error is already propagating; a
                // ROLLBACK failure here must not mask it.
                let _ = self.conn.execute_batch("ROLLBACK");
            }
        }
    }
    let mut tx_guard = TxRollbackGuard { conn, armed: true };

    // ---- Delete stale rows ----

    let unbound_before = match scope {
        Some(paths) => unbound::Before::read(conn, paths)?,
        None => None,
    };
    // Paths that left the projection.
    let mut left: Vec<String> = Vec::new();
    let current_rels: HashSet<&str> = to_parse.iter().map(|(r, _, _, _, _)| r.as_str()).collect();

    // Build the rel-path set ONCE for the deletion sweep below. Without
    // this, the inner check did `files.iter().any(|f| strip_prefix +
    // to_string_lossy + cmp)` per old_path — at registry-repo scale
    // (50k old × 50k files) that's billions of string comparisons. The
    // HashSet of relative paths makes the lookup O(1) at the cost of
    // one rel-string per file (already paid by `current_rels`).
    let all_file_rels: HashSet<String> = files
        .iter()
        .map(|f| {
            f.strip_prefix(source)
                .unwrap_or(f)
                .to_string_lossy()
                .into_owned()
        })
        .collect();

    // For a full-tree pass, every path in old_index that isn't in `files` is
    // a deletion candidate. For a scoped pass, only paths in scope can be
    // deleted — paths outside scope are simply not visible to this pass.
    let scope_set: Option<HashSet<&str>> = scope.map(|s| s.iter().map(|p| p.as_str()).collect());

    for old_path in old_index.keys() {
        if let Some(set) = &scope_set
            && !set.contains(old_path.as_str())
        {
            continue;
        }
        // Two ways an old_path can survive deletion:
        //   1. It's being reparsed this run (in current_rels), OR
        //   2. It exists on disk but was filtered out (in all_file_rels
        //      but not in current_rels — e.g. extension lost a tree-
        //      sitter mapping or --lang filter excluded it).
        if !current_rels.contains(old_path.as_str()) && !all_file_rels.contains(old_path.as_str()) {
            delete_file_rows(conn, old_path)?;
            left.push(old_path.clone());
        }
    }
    for (rel, _, _, _, _) in &to_parse {
        if old_index.contains_key(rel) {
            delete_file_rows(conn, rel)?;
        }
    }
    // A file that grew past the parse's size limit, or became a symlink,
    // leaves the projection.
    for rel in unprojected.keys().chain(&unprojected_links) {
        if old_index.contains_key(rel) {
            delete_file_rows(conn, rel)?;
            left.push(rel.clone());
        }
    }
    let deleted = left.len() as u64;
    // A whole pass folds every directory; its rows are not tracked one by one.
    if scope.is_none() {
        crate::store_root::forget_nodes(conn)?;
    }

    // ---- Parallel parse (CPU-bound tree-sitter on all cores) ----

    // DX: surface a progress line BEFORE the silent rayon parse.
    // At registry-repo scale (50k files) the parallel parse runs
    // ~30s, with no output until the final summary. A user invoking
    // `leyline parse ./helm-charts` would otherwise see silence and
    // wonder if it's hung. This line tells them the work is real
    // and bounded; the final summary still reports timing + counts.
    // Suppress at low scale where the silent path is fine.
    const PARSE_PROGRESS_THRESHOLD: usize = 200;
    if to_parse.len() >= PARSE_PROGRESS_THRESHOLD {
        eprintln!(
            "parsing {} files (skipped {unchanged} unchanged{}{})",
            to_parse.len(),
            if oversized > 0 {
                format!(", {oversized} oversized")
            } else {
                String::new()
            },
            if deleted > 0 {
                format!(", {deleted} deleted")
            } else {
                String::new()
            },
        );
    }

    // Sort to_parse by relative path so the post-parse iteration
    // generates SQL inserts in alphabetical key order. The `_ast` and
    // `nodes` tables use path-derived TEXT primary keys; inserts in
    // sorted order land in the tail of each B-tree leaf page rather
    // than splitting random interior pages, which is a 1.3-1.5×
    // speedup on bulk-load of TEXT PK tables (per SQLite optimizer
    // notes on "sorted INSERT amortization"). On the mache 765-file
    // bench this saves ~150-200ms across the nodes + _ast flushes.
    to_parse.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    // Parse and insert are interleaved per chunk (see PARSE_CHUNK_FILES), so
    // both phase timings accumulate across chunks rather than bracketing one
    // contiguous span. The reported `parse=` / `insert=` split keeps meaning
    // exactly what it did before: total CPU-wall spent in each phase.
    let mut parse_elapsed = std::time::Duration::ZERO;

    // Canonicalize so `_source.path` matches the LSP-derived file:// URI
    // (lsp_pass.rs canonicalizes before constructing the URI). Without this,
    // on macOS `/tmp` vs `/private/tmp` and elsewhere any symlink-rooted path
    // produces a path mismatch in `lookup_referrer_node_id` — every lookup
    // misses, every `_lsp_refs.referrer_node_id` is NULL (be6136). The root
    // alone: no entry lies beneath a link (`crate::walk::Entries`), and what
    // the directory has at a written file's path may be the entry the write
    // replaces, whose own path a link would give (bead `ley-line-open-b2e687`).
    // A root that cannot be resolved (a tree in memory) is recorded as given.
    let root = source
        .canonicalize()
        .unwrap_or_else(|_| source.to_path_buf());

    let parse_one =
        |(rel, abs_path, lang, file_mtime, file_size): &FileToParse| -> Result<ParsedFile> {
            let content = match written_bytes(rel) {
                Some(bytes) => bytes.clone(),
                None => std::fs::read(abs_path)
                    .with_context(|| format!("read {}", abs_path.display()))?,
            };

            // Skip binary files (null byte in first 8KB — same heuristic as git).
            let check_len = content.len().min(8192);
            // The message names the relative path: it becomes the
            // file's diagnostic, a function of the tree (ADR-0045 T3).
            if content[..check_len].contains(&0) {
                bail!("binary file (null byte in first 8KB): {rel}");
            }

            let abs_str = root.join(rel).to_string_lossy().to_string();
            // `content` is MOVED here — this worker has no further use for it,
            // and handing over the original allocation is what lets the bytes
            // reach `source_blobs.blob_bytes` without a copy
            // (ley-line-open-cd052b).
            let parsed = parse_file_pure(
                content,
                *lang,
                rel,
                &abs_str,
                *file_mtime,
                *file_size,
                &query_set,
            )?;
            check_ordinal_space(
                rel,
                ordinal_space_needed(parsed.ast_entries.len(), parsed.injected_hashes.len()),
            )?;
            #[cfg(test)]
            assert!(!rel.ends_with(tests::PANICS), "the parser panicked");
            Ok(parsed)
        };
    let parse_chunk = |chunk: &[FileToParse]| -> Vec<Result<ParsedFile>> {
        // A file that makes the parser panic is one the projection cannot
        // take, like any other error of it: the store holds it (ADR-0045 T3),
        // and a pass for other files goes on.
        let parse_or_say = |file| {
            catch_unwind(AssertUnwindSafe(|| parse_one(file)))
                .unwrap_or_else(|_| bail!("the parser panicked on {}", file.0))
        };
        parsers().install(|| chunk.par_iter().map(parse_or_say).collect())
    };

    // ---- Batch insert (multi-row VALUES + single transaction) ----
    //
    // The bulk-insert hot path: 534K nodes, 535K _ast rows on the mache
    // benchmark. Single-row INSERTs via prepare_cached pay a transaction-
    // edge cost per row (statement step, B-tree page split, locking
    // arbitration). Multi-row `VALUES(...),(...)` batches collapse that
    // by ~10×: SQLite parses one statement, executes it once, and the
    // B-tree maintenance amortizes across rows.
    //
    // Batch size: BULK_BATCH_ROWS (== 3000) rows per execute, under
    // SQLite's 32K bound-param cap even for the 9-column _ast table
    // (27 000 params, ~5 700 headroom). The "full batch" SQL string is
    // the same every execute → prepare_cached hits the per-table key
    // once and reuses. The trailing partial batch (< BULK_BATCH_ROWS
    // rows) is flushed with a separately-sized statement; on a
    // 765-file corpus this happens once per table at end of insert.
    //
    // See bead `ley-line-open-cbbedf`.

    let insert_start = std::time::Instant::now();
    let mut parsed = 0u64;
    let mut errors = 0u64;

    // Defer FK enforcement to COMMIT: with immediate FKs, every node_edge /
    // occurrence-pointer insert probes node_content's key synchronously (~880k
    // per-row probes into a large index → cache thrash). `defer_foreign_keys`
    // batches all checks into a single validation pass at COMMIT — still
    // fail-loud (a dangling edge aborts the COMMIT), but no per-row probe. It
    // is a per-transaction pragma, so it is set after BEGIN and resets on
    // COMMIT. Insert order (node_content before its referrers) still holds, so
    // the deferred check passes on well-formed input.
    conn.pragma_update(None, "defer_foreign_keys", "ON")?;

    // capnp dual-write (bead `ley-line-open-cdf098`) — open snapshot
    // files alongside the SQL writes. Each parse run produces a fresh
    // snapshot of `_ast` and `_source`, written beside the previous one and
    // renamed over it only after `COMMIT`, so a pass that rolls back leaves
    // the previous snapshot in place (bead `ley-line-open-5db28e`).
    // `:memory:` connections skip (no path to write next to). The
    // segment-hashing → Σ root advance is bead `ley-line-open-ce55b1`.
    let (mut ast_writer, mut source_writer, sidecars) = sibling_snapshot_writers(conn);

    // Per-table row buffers. Owned strings/values so we can hand
    // ToSql references to params_from_iter without lifetime gymnastics
    // through the parsed_files Vec.
    //
    // Pre-allocate at the per-file estimate × the CHUNK size, not × the
    // corpus. Buffers are flushed and `clear()`ed once per chunk and keep
    // their allocation, so one chunk's worth is the steady-state high-water
    // mark; sizing at corpus scale was itself a term in the O(corpus) memory
    // profile this pipeline exists to remove (bead `ley-line-open-e9f829`).
    // ~700-900 rows/file on the mache and kibana benchmarks.
    const ROWS_PER_FILE_EST: usize = 900;
    let chunk_files = to_parse.len().min(PARSE_CHUNK_FILES);
    let chunk_rows = chunk_files * ROWS_PER_FILE_EST;
    let mut nodes_buf: NodeBatch = NodeBatch::with_capacity(chunk_rows);
    let mut ast_buf: AstBatch = AstBatch::with_capacity(chunk_rows);
    let mut refs_buf: RefBatch = RefBatch::with_capacity(40_000);
    let mut defs_buf: DefBatch = DefBatch::with_capacity(3_000);
    let mut imports_buf: ImportBatch = ImportBatch::with_capacity(2_000);
    let mut source_buf: SourceBatch = SourceBatch::with_capacity(chunk_files);

    // ADR-0028 source blobs (Phase 1 dual-store, bead `ley-line-open-9e4416`).
    // One `source_blobs` row per file *before* `INSERT OR IGNORE` dedup; unique
    // source content collapses at flush time. Pre-sized at one chunk's file
    // count — the per-chunk pre-dedup upper bound.
    let mut source_blob_buf: SourceBlobBatch = SourceBlobBatch::with_capacity(chunk_files);

    // Merkle-AST IR (ADR-0027). `node_content`/`node_child` are the deduped
    // content layer (`INSERT OR IGNORE` collapses identical subtrees across
    // files); `_ast`/`node_defs`/`node_refs` point at it by `content_id`
    // (projection-v10). No `gen`/edge machinery: contains is intrinsic (node_edge),
    // and defines/references stay as occurrence rows keyed by token+node_id.
    let mut content_buf: NodeContentBatch = NodeContentBatch::with_capacity(chunk_rows);
    let mut child_buf: NodeEdgeBatch = NodeEdgeBatch::with_capacity(chunk_rows);
    // Cross-file dedup in memory, NOT via `INSERT OR IGNORE`. The per-file
    // fold already dedups within a file, but identical subtrees recur across
    // files (~2M fold rows collapse to ~150k unique). Letting SQL dedup means
    // ~2M probes into a growing BLOB primary-key B-tree during the insert —
    // the classic "maintain a UNIQUE index during a bulk load" anti-pattern,
    // and the measured cold-parse hot spot. A HashSet lookup is ~2 orders of
    // magnitude cheaper than a BLOB index probe that misses to disk once the
    // index outgrows the page cache. `node_content` is a content-addressed
    // blob store; dedup belongs at the write, not in a per-row index probe.
    //
    // projection-v9 (bead `ley-line-open-9b7d28`): the same map assigns each
    // unique subtree its `content_id`, so `node_edge` rows are built with
    // both endpoint ids in hand. Resolving ids by a SQL join per flush was
    // measured SLOWER than the hash-keyed insert it replaces; in-memory ids
    // are 2.7x faster than it (bead comment, 771k edges). A hash an earlier
    // pass stored is looked up once by its `node_hash` index — never on a
    // cold parse, whose arena starts empty.
    let mut content_ids: HashMap<[u8; 32], ContentId> = HashMap::with_capacity(200_000);
    let mut next_content_id: i64 = conn.query_row(
        "SELECT COALESCE(MAX(content_id), 0) + 1 FROM node_content",
        [],
        |r| r.get(0),
    )?;
    // Only a lookup-skipping optimisation: a cold arena has nothing to find,
    // and a lookup that misses mints the same id it would have anyway.
    let arena_had_content: bool =
        conn.query_row("SELECT EXISTS (SELECT 1 FROM node_content)", [], |r| {
            r.get(0)
        })?;
    // Parents whose edges this pass has already buffered. A parent's edge
    // set is a function of its hash, emitted whole by the first file that
    // folds it; `INSERT OR IGNORE` covers a parent an earlier pass wrote.
    let mut edges_written: HashSet<ContentId> = HashSet::with_capacity(200_000);

    // rel-path → leaf dir_id memo, so each file's dir chain hits SQL once.
    let mut dir_cache: HashMap<String, DirId> = HashMap::new();
    // (lang, raw_kind) → kind_id memo for the interning below.
    let mut kind_cache: HashMap<(String, String), KindId> = HashMap::new();
    let mut changed_files: Vec<String> = Vec::new();

    // Buffer-fill and flush time, accumulated per chunk for the
    // LEYLINE_PROFILE=1 breakdown (they no longer occupy contiguous spans).
    let mut buffer_elapsed = std::time::Duration::ZERO;
    let mut flush_elapsed = std::time::Duration::ZERO;

    // ---- Chunked pipeline (bead `ley-line-open-e9f829`) ----
    //
    // Each chunk is parsed in parallel, drained into the row buffers, and
    // flushed before the next chunk is read, so peak memory is bounded by
    // PARSE_CHUNK_FILES rather than by the size of the repository.
    //
    // What deliberately does NOT reset per chunk: `content_ids` / `edges_written`
    // (cross-file content dedup — keyed by BLAKE3 hash and bounded by the
    // number of UNIQUE subtrees, ~150k, not by corpus size), `dirs_created`,
    // and `changed_files`. Resetting those would re-emit already-inserted
    // content rows and change the projection.
    for chunk in to_parse.chunks(PARSE_CHUNK_FILES) {
        let chunk_parse_start = std::time::Instant::now();
        let parsed_files = parse_chunk(chunk);
        parse_elapsed += chunk_parse_start.elapsed();

        let chunk_buffer_start = std::time::Instant::now();

        for (result, (chunk_rel, ..)) in parsed_files.into_iter().zip(chunk) {
            match result {
                Ok(pf) => {
                    projected_now
                        .insert(pf.rel.clone(), (pf.content_hash, pf.syntax_error.clone()));
                    // ── projection-v5 minting (bead `ley-line-open-17c271`) ──
                    //
                    // The file's identity: `ensure_file_id` interns the rel
                    // path append-only. On a cold parse this runs in sorted
                    // work-list order (the `to_parse` sort above), so the
                    // assignment is a function of the TREE, not of discovery
                    // order (gate F4c); on a scoped reparse an existing file
                    // re-binds to its persisted id and new files append,
                    // leaving every other file's nids untouched (gates F4b/F4d).
                    let file_id = ensure_file_id(conn, &pf.rel)?;
                    let dir_id = match dir_cache.get(&pf.rel) {
                        Some(d) => *d,
                        None => {
                            let d = ensure_dir_nodes(conn, &pf.rel, mtime)?;
                            dir_cache.insert(pf.rel.clone(), d);
                            d
                        }
                    };
                    let base = file_nid(file_id, 0);

                    // Ordinals: `ast_entries` is pre-order (root first; code
                    // entries, then comment entries, `order_ast_entries`),
                    // and its index IS the pointer store's blob_ord — the nid's
                    // low 24 bits are one and the same number. Injected
                    // nodes (no `_ast`/`nodes` rows, fact rows only) take
                    // the ordinals PAST the `_ast` count, in fold order.
                    // `parse_one` refused a file with more than fit.
                    let total_ordinals =
                        ordinal_space_needed(pf.ast_entries.len(), pf.injected_hashes.len());
                    // `base` is ordinal 0, so `base + k` is `file_nid(file_id, k)`.
                    let mut nid_by_id: HashMap<&str, Nid> = HashMap::with_capacity(total_ordinals);
                    for (i, a) in pf.ast_entries.iter().enumerate() {
                        nid_by_id.insert(a.node_id.as_str(), base + i as i64);
                    }
                    for (j, n) in pf.injected_hashes.iter().enumerate() {
                        nid_by_id
                            .entry(n.id.as_str())
                            .or_insert(base + injected_ordinal(pf.ast_entries.len(), j) as i64);
                    }

                    // parent_nid + sibling ord per entry, derived from the
                    // ancestry-prefix id the fold builds (parents precede
                    // children in pre-order, siblings keep source order).
                    // Walked in the fold's pre-order, comments in place, so
                    // `ord` is the source order among code and comment
                    // siblings alike (bead `ley-line-open-aa1634`).
                    // The per-kind display rank derives from `ord` at read
                    // time, reproducing the pre-v5 `{kind}[_{idx}]` names.
                    let mut sib_next: HashMap<Nid, i64> = HashMap::new();
                    let mut placement: HashMap<&str, (Nid, i64)> =
                        HashMap::with_capacity(pf.ast_entries.len());
                    let mut in_pre_order: Vec<&AstEntry> = pf.ast_entries.iter().collect();
                    in_pre_order.sort_unstable_by_key(|a| a.pre);
                    for a in in_pre_order.into_iter().skip(1) {
                        let parent_str = a
                            .node_id
                            .rsplit_once('/')
                            .map(|(p, _)| p)
                            .unwrap_or(pf.rel.as_str());
                        let parent_nid = *nid_by_id.get(parent_str).with_context(|| {
                            format!("{}: parent id {parent_str:?} unmapped", pf.rel)
                        })?;
                        let ord_slot = sib_next.entry(parent_nid).or_insert(0);
                        placement.insert(a.node_id.as_str(), (parent_nid, *ord_slot));
                        *ord_slot += 1;
                    }

                    source_buf.push(
                        pf.rel.clone(),
                        pf.language.clone(),
                        pf.abs_path.clone(),
                        pf.content_hash.to_vec(),
                        file_id,
                    );

                    // ADR-0028 dual-store (Phase 1, bead `ley-line-open-9e4416`).
                    // One `source_blobs` row per file, byte-verbatim; `INSERT OR
                    // IGNORE` on the `blob_hash` PK collapses byte-identical files
                    // to one row (F5s). `_source.content_hash` (pushed above) is
                    // the FK-shaped pointer at this blob (F1s asserts round-trip).
                    // MOVED, not cloned: this is the only use of
                    // `source_blob_bytes` in the loop, `pf` is owned by value, and
                    // the generated `push` takes `blob_bytes: Vec<u8>` by value.
                    // The clone that used to be here copied every file's verbatim
                    // bytes a second time, on this single-threaded path — roughly
                    // one extra full-corpus memcpy per ingest, serialized behind
                    // the insert loop (ley-line-open-cd052b).
                    source_blob_buf.push(pf.content_hash.to_vec(), pf.source_blob_bytes);

                    // capnp dual-write (`ley-line-open-cdf098`): same fields
                    // as the SQL row, typed and content-addressable. The
                    // per-message capnp serialization happened in the rayon
                    // worker (`parse_file_pure`); here we just append the
                    // pre-built byte buffer to the BufWriter. See bead
                    // `ley-line-open-cbbedf`.
                    if let Some(w) = source_writer.as_mut() {
                        w.write_all(&pf.source_capnp_bytes)
                            .context("write SourceFile capnp bytes")?;
                    }
                    if let Some(w) = ast_writer.as_mut() {
                        w.write_all(&pf.ast_capnp_bytes)
                            .context("write AstNode capnp bytes")?;
                    }

                    // (nodes rows are pushed below, once `entry_by_id` is
                    // built — their kind_id comes from the `_ast` entry.
                    // `source_file` is no longer written as of projection-v5:
                    // a row's file is `nid >> 24`, which retired the caf423
                    // per-row path column.)

                    // Merkle-AST content layer (post-order, children before
                    // parents). Cross-file dedup happens here in memory: only the
                    // FIRST occurrence of a content hash is buffered, under the
                    // `content_id` assigned here, so the SQL insert sees ~150k
                    // unique rows, not ~2M. A file's fold lists every unique
                    // subtree it contains, so both endpoints of each of its
                    // edges have an id by the time the edge loop runs.
                    for c in pf.node_contents {
                        if content_ids.contains_key(&c.node_hash) {
                            continue;
                        }
                        let stored = if arena_had_content {
                            conn.prepare_cached(
                                "SELECT content_id FROM node_content WHERE node_hash = ?1",
                            )?
                            .query_row([&c.node_hash[..]], |r| r.get::<_, ContentId>(0))
                            .optional()?
                        } else {
                            None
                        };
                        let id = match stored {
                            Some(id) => id,
                            None => {
                                let id = ContentId::from_raw(next_content_id);
                                next_content_id += 1;
                                content_buf.push(
                                    id,
                                    c.node_hash.to_vec(),
                                    c.node_tag as i64,
                                    c.kind,
                                    c.token,
                                    c.arity as i64,
                                );
                                id
                            }
                        };
                        content_ids.insert(c.node_hash, id);
                    }
                    // Every pointer this file writes — `node_edge` endpoints
                    // (v9), `_ast`/`node_defs`/`node_refs` occurrences (v10,
                    // bead `ley-line-open-738dd9`) — resolves here. A miss is
                    // a fold that named a subtree it did not emit: loud.
                    let id_of = |h: &[u8; 32]| -> Result<ContentId> {
                        content_ids.get(h).copied().with_context(|| {
                            format!(
                                "node_hash {} has no node_content row in {}",
                                hex::encode(h),
                                pf.rel
                            )
                        })
                    };
                    let mut parents_here: Vec<ContentId> = Vec::new();
                    for c in pf.node_children {
                        let parent_id = id_of(&c.parent_hash)?;
                        if edges_written.contains(&parent_id) {
                            continue;
                        }
                        // Marked after the loop, not here: this file's later
                        // edges of the same parent must still be buffered.
                        parents_here.push(parent_id);
                        child_buf.push(parent_id, c.ordinal as i64, id_of(&c.child_hash)?, c.field);
                    }
                    edges_written.extend(parents_here);

                    // node_id → node_hash for this file, so the subtree
                    // pointer on node_defs/node_refs (its `content_id`, via
                    // `id_of`) can be attached by the ref locator (which is
                    // always an `_ast` node_id).
                    let mut hash_by_id: HashMap<&str, [u8; 32]> =
                        HashMap::with_capacity(pf.ast_entries.len() + pf.injected_hashes.len());
                    for a in &pf.ast_entries {
                        hash_by_id.insert(a.node_id.as_str(), a.node_hash);
                    }
                    // Injections (bead `ley-line-open-c822a6`): injected
                    // nodes have no `_ast` rows; their (node_id →
                    // node_hash) pairs ride ParsedFile so injected fact
                    // rows resolve to their own content-addressed subtrees.
                    for n in &pf.injected_hashes {
                        hash_by_id.insert(n.id.as_str(), n.hash);
                    }
                    // The same nodes' language and grammar kind, for the
                    // `kind_id` their fact rows carry (projection-v12).
                    let injected_kind: HashMap<&str, (&str, &str)> = pf
                        .injected_hashes
                        .iter()
                        .map(|n| (n.id.as_str(), (n.lang, n.raw_kind)))
                        .collect();

                    // node_id -> the `_ast` entry, so an occurrence row can
                    // carry its OWN span and grammar kind instead of the
                    // consumer JOINing `_ast` to recover them
                    // (bead `ley-line-open-b4509b`).
                    //
                    // Built only from `ast_entries`, deliberately: injected
                    // nodes (`ley-line-open-c822a6`) appear in `hash_by_id`
                    // but have no `_ast` row, so they resolve to None here and
                    // their span columns stay NULL — exactly what the LEFT
                    // JOIN this replaces produced for them.
                    let mut entry_by_id: HashMap<&str, &AstEntry> =
                        HashMap::with_capacity(pf.ast_entries.len());
                    for a in &pf.ast_entries {
                        entry_by_id.insert(a.node_id.as_str(), a);
                    }
                    let span_of = |id: &str| OccurrenceSpan::of(entry_by_id.get(id).copied());

                    // Interning memo for this file's kinds: the host
                    // language's, and an injected grammar's for injected
                    // occurrences.
                    let lang = pf.language.clone();
                    let mut kind_in = |conn: &Connection,
                                       lang: &str,
                                       raw_kind: &str|
                     -> Result<KindId> {
                        if let Some(k) = kind_cache.get(&(lang.to_string(), raw_kind.to_string())) {
                            return Ok(*k);
                        }
                        let k = leyline_ts::schema::intern_kind(conn, lang, raw_kind)?;
                        kind_cache.insert((lang.to_string(), raw_kind.to_string()), k);
                        Ok(k)
                    };
                    let mut kind_id_of =
                        |conn: &Connection, raw_kind: &str| kind_in(conn, &lang, raw_kind);

                    // `nodes` rows: the file's own node (ordinal 0, parent =
                    // its directory) and every AST node (parent + sibling
                    // ord from `placement`; display name derives from
                    // kind_id + ord at read time).
                    let file_name = pf
                        .rel
                        .rsplit_once('/')
                        .map(|(_, n)| n)
                        .unwrap_or(pf.rel.as_str());
                    let file_name_id = leyline_ts::schema::intern_name(conn, file_name)?;
                    for n in &pf.nodes {
                        let kind_id = match entry_by_id.get(n.id.as_str()) {
                            Some(e) => Some(kind_id_of(conn, &e.node_kind)?),
                            None => None,
                        };
                        if n.id == pf.rel {
                            // `pf.file_mtime`, not the parse-run `mtime`. A mount
                            // fills atime/mtime/ctime/crtime from this column
                            // (`fs/src/fuse.rs:55-68`), so stamping every row with
                            // the parse time gave a whole tree one timestamp and
                            // defeated every make-style staleness check
                            // (bead `ley-line-open-ca51fa`). Directory rows keep
                            // the parse-run value — they have no filesystem mtime
                            // of their own in this projection.
                            nodes_buf.push(
                                base,
                                Some(leyline_schema::dir_nid(dir_id)),
                                Some(file_name_id),
                                kind_id,
                                n.kind,
                                0,
                                n.size,
                                pf.file_mtime,
                                n.record.clone(),
                            );
                        } else {
                            let nid = *nid_by_id.get(n.id.as_str()).with_context(|| {
                                format!("{}: node id {:?} unmapped", pf.rel, n.id)
                            })?;
                            let (parent_nid, ord) =
                                *placement.get(n.id.as_str()).with_context(|| {
                                    format!("{}: node id {:?} unplaced", pf.rel, n.id)
                                })?;
                            nodes_buf.push(
                                nid,
                                Some(parent_nid),
                                None,
                                kind_id,
                                n.kind,
                                ord,
                                n.size,
                                mtime,
                                n.record.clone(),
                            );
                        }
                    }

                    // `_ast` rows: the entry's pre-order index in the file
                    // IS the nid's low 24 bits (`ley-line-open-17c271`).
                    for (ordinal, a) in pf.ast_entries.iter().enumerate() {
                        let kind_id = kind_id_of(conn, &a.node_kind)?;
                        ast_buf.push(
                            base + ordinal as i64,
                            kind_id,
                            a.start_byte as i64,
                            a.end_byte as i64,
                            a.start_row as i64,
                            a.start_col as i64,
                            a.end_row as i64,
                            a.end_col as i64,
                            id_of(&a.node_hash)?,
                        );
                    }

                    // Fact rows translate the extraction pipeline's string
                    // correlation ids to nids here, where the file's ordinal
                    // assignment is in hand. Injected ids resolve through
                    // the same map (they own the post-`_ast` ordinals).
                    let nid_of = |id: &str| -> Result<Nid> {
                        nid_by_id
                            .get(id)
                            .copied()
                            .with_context(|| format!("{}: fact id {id:?} unmapped", pf.rel))
                    };
                    // The occurrence's interned (lang, raw_kind): its `_ast`
                    // row's for a host node, the injected grammar's for an
                    // injected one (projection-v12, bead `ley-line-open-cc5c55`).
                    let mut occurrence_kind =
                        |conn: &Connection, id: &str| -> Result<Option<KindId>> {
                            let kind = match entry_by_id.get(id) {
                                Some(e) => Some((lang.as_str(), e.node_kind.as_str())),
                                None => injected_kind.get(id).copied(),
                            };
                            kind.map(|(l, k)| kind_in(conn, l, k)).transpose()
                        };
                    for r in &pf.refs {
                        match r {
                            ExtractedRef::Ref {
                                token,
                                node_id,
                                source_id: _,
                                container_node_id,
                                qualifier,
                            } => {
                                let nh = hash_by_id.get(node_id.as_str()).map(id_of).transpose()?;
                                let sp = span_of(node_id.as_str());
                                let container_nid =
                                    container_node_id.as_deref().map(&nid_of).transpose()?;
                                refs_buf.push(
                                    token.clone(),
                                    nid_of(node_id)?,
                                    nh,
                                    container_nid,
                                    qualifier.clone(),
                                    sp.node_kind,
                                    sp.start_byte,
                                    sp.end_byte,
                                    sp.start_row,
                                    sp.start_col,
                                    sp.end_row,
                                    sp.end_col,
                                    occurrence_kind(conn, node_id)?,
                                );
                            }
                            ExtractedRef::Def {
                                token,
                                node_id,
                                source_id: _,
                                container_node_id,
                                canonical_kind,
                            } => {
                                let nh = hash_by_id.get(node_id.as_str()).map(id_of).transpose()?;
                                let sp = span_of(node_id.as_str());
                                let container_nid =
                                    container_node_id.as_deref().map(&nid_of).transpose()?;
                                defs_buf.push(
                                    token.clone(),
                                    nid_of(node_id)?,
                                    nh,
                                    container_nid,
                                    *canonical_kind,
                                    sp.node_kind,
                                    sp.start_byte,
                                    sp.end_byte,
                                    sp.start_row,
                                    sp.start_col,
                                    sp.end_row,
                                    sp.end_col,
                                    occurrence_kind(conn, node_id)?,
                                );
                            }
                            ExtractedRef::Import {
                                alias,
                                path,
                                source_id,
                            } => imports_buf.push(alias.clone(), path.clone(), source_id.clone()),
                        }
                    }

                    changed_files.push(pf.rel);
                    parsed += 1;
                }
                // A file the parse cannot project is still stored, with a
                // diagnostic, whether it came from disk or from a proposal
                // (ADR-0045 T3).
                Err(e) => {
                    eprintln!("warn: {e:#}");
                    unprojected.insert(chunk_rel.clone(), format!("not projected: {e:#}"));
                    errors += 1;
                }
            }
        }

        buffer_elapsed += chunk_buffer_start.elapsed();

        let chunk_flush_start = std::time::Instant::now();

        // Flush each table in BULK_BATCH_ROWS-sized chunks via multi-row
        // VALUES inserts. Tail (last <BULK_BATCH_ROWS rows) flushed in one
        // partial-size statement so we don't fall back to per-row execute.
        //
        // FK ordering (ADR-0027): with `foreign_keys = ON` the node_hash FKs
        // (_ast/node_defs/node_refs → node_content, node_edge → node_content)
        // are checked immediately per row. `node_content` must therefore land
        // FIRST so every referencing row finds its content target (uncommitted
        // rows in the same transaction satisfy the FK). The post-order fold
        // already emitted content children-before-parents, but the cross-table
        // ordering here is what makes the referencing rows safe.
        content_buf.flush_batched(conn)?;
        child_buf.flush_batched(conn)?;
        nodes_buf.flush_batched(conn)?;
        ast_buf.flush_batched(conn)?;
        // ADR-0028 source-blob dual-store (bead `ley-line-open-9e4416`). Flush
        // source_blobs BEFORE `_source` so the FK-shaped pointer (`_source.
        // content_hash → source_blobs.blob_hash`) always finds its referent.
        // Phase 1 doesn't declare the FK (dual-store is additive; the FK becomes load-bearing
        // when Phase 2 flips consumers to reads), but ordering the writes
        // correctly means the promotion is a one-line edit.
        source_blob_buf.flush_batched(conn)?;
        source_buf.flush_batched(conn)?;
        refs_buf.flush_batched_for(
        conn,
        "INSERT INTO node_refs (token, nid, content_id, container_nid, qualifier, node_kind, start_byte, end_byte, start_row, start_col, end_row, end_col, kind_id) VALUES ",
    )?;
        defs_buf.flush_batched_for(
        conn,
        "INSERT INTO node_defs (token, nid, content_id, container_nid, canonical_kind, node_kind, start_byte, end_byte, start_row, start_col, end_row, end_col, kind_id) VALUES ",
    )?;
        imports_buf.flush_batched(conn)?;

        flush_elapsed += chunk_flush_start.elapsed();
    }
    let sub_chunks_end = std::time::Instant::now();

    // Insert-phase sub-timing (gated on LEYLINE_PROFILE=1) — measures
    // where the insert budget goes: main-thread row-buffer loop (which
    // includes the capnp BufWriter writes), bulk INSERT flushes,
    // capnp-flush-before-COMMIT, COMMIT itself, and the post-load index
    // build. Immune to background I/O contention because it's measuring
    // wall-time deltas in-process, not sampling.
    //
    // Buffer-fill and flush are accumulated per chunk (they interleave now),
    // so they are reported as summed Durations rather than Instant deltas.
    let profile_insert =
        insert_profile_enabled_from(std::env::var("LEYLINE_PROFILE").ok().as_deref());

    // Flush the capnp dual-write `BufWriter`s before COMMIT and before
    // `write_head_for_path` reads the segments for hashing —
    // otherwise the buffered tail would be invisible to the Σ root
    // computation, yielding a hash that disagrees with the on-disk
    // bytes once the writer is dropped. Drop after flush so the file
    // handle is closed by the time the head pass runs.
    if let Some(mut w) = ast_writer.take() {
        w.flush().context("flush ast.capnp BufWriter")?;
    }
    if let Some(mut w) = source_writer.take() {
        w.flush().context("flush source.capnp BufWriter")?;
    }
    let sub_capnp_flush_end = std::time::Instant::now();

    // The transaction stays open through the sweep and the `_meta` stamps
    // below: a write is one transaction, so a reader of the WAL never sees
    // the new rows under the old `derived_from`, and a failure anywhere
    // before COMMIT rolls the whole pass back. Only the index builds, which
    // change no query result, and the head write run after COMMIT.

    // Merkle-AST IR (ADR-0027): count the UNRESOLVED reference targets —
    // node_refs rows whose token matches no node_defs token (a builtin, an
    // external dependency, or a not-yet-parsed file). This is the exact
    // parity image of the old `fact_edges WHERE dst IS NULL AND kind IN
    // ('references','calls')` count: every ref locator is an `_ast` node so
    // it always resolved to a `src`, and the producer never emitted `calls`,
    // so the old count reduced to "references with no matching def token".
    // Recorded in the Head as a binding-fidelity ratchet (W5 asserts it
    // stays <= baseline). Queried on the main thread here — inside the
    // transaction, before the head thread is spawned and before
    // `create_post_load_indexes` runs — so no second connection contends for
    // the db lock. Whole-db
    // count, so it stays correct if a later run reparses only part of the tree.
    //
    // The count scans every reference: O(store). It is a function of
    // node_refs and node_defs alone, and a pass changes those only when it
    // parses or deletes a file; any other pass (a proposal of a file the
    // parse does not project) reuses the count recorded with the rows, in
    // this transaction's `_meta` (bead `ley-line-open-8c8ded`). A scoped pass
    // applies what its files changed to the recorded count (ADR-0050 W1).
    let facts_changed = !to_parse.is_empty() || deleted > 0;
    let recorded = if facts_changed {
        None
    } else {
        get_meta(conn, UNBOUND_FACTS_KEY)
            .ok()
            .flatten()
            .and_then(|v| v.parse::<u64>().ok())
    };
    let advanced = match (recorded, unbound_before, scope) {
        (Some(n), ..) => Some(n),
        (None, Some(before), Some(paths)) => before.advance(conn, paths)?,
        _ => None,
    };
    let unbound_facts: u64 = match advanced {
        Some(n) => n,
        None => unbound::count(conn).unwrap_or(0),
    };
    set_meta(conn, UNBOUND_FACTS_KEY, &unbound_facts.to_string())?;

    // Pre-grab the db_path so we can dispatch the head-write hash pass
    // (pure filesystem work, reads ast.capnp + source.capnp) on a worker
    // thread that runs concurrently with `create_post_load_indexes`
    // (CPU + SQLite-disk work on the .db file). The two workloads touch
    // disjoint files and need no SQLite handle for the head pass beyond
    // the path, so the parallel run is safe. On the mache bench this
    // collapses the 169ms head pass entirely into the 365ms index pass.
    // See bead `ley-line-open-cbbedf` Attack 3.
    let db_path_for_head: Option<std::path::PathBuf> = {
        let row: rusqlite::Result<String> = conn.query_row(
            "SELECT file FROM pragma_database_list WHERE name = 'main' LIMIT 1",
            [],
            |r| r.get(0),
        );
        match row {
            Ok(s) if !s.is_empty() => Some(std::path::PathBuf::from(s)),
            _ => None,
        }
    };
    // ADR-0047 D-ii: the store identity and the derivation identity, folded
    // from `_tree` inside the transaction — the whole store, not this run's
    // delta — on the main thread where the connection is. The head writer
    // stays pure filesystem work and just stamps them, after COMMIT.
    // ADR-0045 T1, T3: the manifest follows what this pass saw — every file
    // (projected or not), symlink and directory — and the diagnostics
    // follow what the parse made of the files it took up.
    let reach = match (&walked, scope) {
        (Some(w), _) => tree_sync::Reach::Walked(w),
        (None, Some(paths)) => tree_sync::Reach::Paths(paths),
        (None, None) => tree_sync::Reach::Tree,
    };
    tree_sync::sync(
        conn,
        source,
        reach,
        memory.as_ref(),
        &tree_sync::Outcomes {
            projected: &projected_now,
            unprojected: &unprojected,
        },
    )?;
    crate::behind::settle(conn)?;
    let parser = crate::store_root::ParserInputs::current(&query_set).parser_ref();
    // Parser-free (ADR-0047 law C7): the store's name does not depend on the
    // derivation, which the head and `derived_from` bind beside it.
    // The stamps are wire and `_meta` fields: they carry the bare address. A
    // scoped pass folds only the directories above what it changed, to the
    // same address (ADR-0050 W1).
    let store_root = match scope {
        None => *crate::store_root::store_root_ref(conn)?.as_hash(),
        Some(_) => crate::store_root::store_root_cached(conn)?,
    };
    let parser_id = *parser.as_hash();

    // ---- Post-sweep ----
    //
    // The sweep is nodes-driven (`nid < -1` with no children in `nodes`),
    // so it is safe under scope: out-of-scope files keep their presentation
    // rows, so their dirs always have children and cannot be dropped. The
    // old `scope.is_none()` gate was inherited from the pre-v5 sweep that
    // walked `_file_index`; keeping it left watcher-driven (scoped)
    // deletions with phantom empty dir rows no later pass ever reaped
    // (publication-audit F4, bead `ley-line-open-17c271`).
    //
    // Cold-parse fast-path: when no files were deleted this run, no dir
    // node can be orphaned — `ensure_dirs` only inserts dirs whose
    // descendant file we're parsing, so every dir we touched has at
    // least one child by construction, and we didn't touch any other
    // dirs. The full-scan DELETE is pure overhead. Pre-Attack 3 this
    // burned ~500ms on the mache 765-file bench (an O(N) scan of the
    // 535K-row nodes table without an `idx_kind` to accelerate it).
    // See bead `ley-line-open-cbbedf` Attack 3.
    let sweep_close_start = std::time::Instant::now();
    if scope.is_some() {
        // Only a directory above a file this pass took out of the projection
        // can have lost its last child: one that was deleted, or one whose
        // new bytes the parse could not project.
        for rel in left.iter().chain(unprojected.keys()) {
            sweep_orphaned_dirs_above(conn, rel)?;
        }
    } else if deleted > 0 {
        let swept = sweep_orphaned_dirs(conn)?;
        if swept > 0 {
            eprintln!("{swept} orphaned dirs removed");
        }
    }

    // ---- Metadata ----

    let source_abs = source
        .canonicalize()
        .unwrap_or_else(|_| source.to_path_buf());
    set_meta(conn, "source_root", &source_abs.to_string_lossy())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    set_meta(conn, "parse_time", &now.to_string())?;
    if scope.is_none() && tree_in_memory.is_none() {
        match &filter_name {
            Some(name) => set_meta(conn, PROJECTION_LANGUAGE_KEY, name)?,
            None => {
                conn.execute(
                    "DELETE FROM _meta WHERE key = ?1",
                    [PROJECTION_LANGUAGE_KEY],
                )?;
            }
        }
    }
    // Merkle-AST IR generation lineage (ADR-0027): the head.capnp root shape
    // changed (span left symbol identity), so this is a new schema
    // generation. Bump the meta marker so consumers can tell the merkle-AST
    // shape (node_content/node_child/_ast.node_hash) from the retired
    // symbols/fact_edges shape.
    set_meta(conn, "ir_schema_version", IR_SCHEMA_VERSION)?;
    // Projection shape, so a consumer can tell one table shape from another
    // without interrogating `sqlite_master` (bead `ley-line-open-17c271`).
    set_meta(
        conn,
        "projection_schema_version",
        crate::daemon::version::PROJECTION_SCHEMA_VERSION,
    )?;
    // ADR-0040 D6 / ADR-0047 D-ii: what this projection was derived from —
    // the whole store, so a scoped pass stamps it too.
    set_meta(
        conn,
        crate::store_root::DERIVED_FROM_KEY,
        &crate::store_root::DerivedFrom {
            store_root,
            parser_id,
            projection_schema_version: crate::daemon::version::PROJECTION_SCHEMA_VERSION
                .to_string(),
        }
        .to_meta(),
    )?;
    // Stamp the extraction epoch only on full-tree passes. A scoped
    // pass reparses just the dirty set; stamping the binary's epoch
    // there would mark still-stale out-of-scope facts as current. The
    // warm-start initial reparse and every cold parse are full-tree,
    // so adoption of an arena by a new binary always lands here.
    if scope.is_none() {
        set_meta(conn, "extraction_epoch", &extraction_epoch)?;
        // Composite injection epoch — same full-tree-only rationale as
        // extraction_epoch above (bead `ley-line-open-c822a6`).
        set_meta(conn, "injection_epoch", &injection_epoch)?;
        // Query-set epoch + active-override provenance (bead
        // `ley-line-open-e72629`). `query_source:<lang>` rows make the ACTIVE
        // query-set source observable (`arena:<hex>`); absence of a row means
        // the compiled default. Stale rows from a removed override are cleared
        // first so provenance never over-reports.
        set_meta(conn, "query_set_epoch", &query_set_epoch)?;
        conn.execute("DELETE FROM _meta WHERE key LIKE 'query_source:%'", [])?;
        for (lang, hex) in query_set.active() {
            set_meta(
                conn,
                &format!("query_source:{}", lang.name()),
                &format!("arena:{hex}"),
            )?;
        }
    }
    let sweep_close_elapsed = sweep_close_start.elapsed();

    conn.execute_batch("COMMIT")?;
    tx_guard.armed = false;
    let sub_commit_end = std::time::Instant::now();

    // From here the rows are committed. Every later step changes no query
    // result; a failure is collected and reported beside the result rather
    // than in place of it, and the remaining steps still run (bead
    // `ley-line-open-5db28e`). That includes a panic: a caller that reads an
    // error as "nothing landed" may run the write again (ADR-0050 W2).
    let mut post_commit: Vec<anyhow::Error> = Vec::new();
    let mut sub_index_end = sub_commit_end;
    let mut insert_elapsed = insert_start.elapsed();
    let mut head_write_elapsed = std::time::Duration::ZERO;
    let after_commit = || {
        #[cfg(test)]
        if PANIC_AFTER_COMMIT.take() {
            panic!("asked to");
        }

        // The new sidecars replace the previous ones. The head hashes them, so
        // when they could not be moved into place the head is not advanced over
        // the previous sidecars.
        let sidecars_in_place = match sidecars.commit() {
            Ok(()) => true,
            Err(e) => {
                post_commit.push(e.context(
                "the capnp sidecars of a committed parse were not replaced; the head was not advanced",
            ));
                false
            }
        };
        let head_handle = db_path_for_head.filter(|_| sidecars_in_place).map(|p| {
            // Not `thread::spawn`, which panics when there is no thread to have.
            std::thread::Builder::new().spawn(move || -> Result<()> {
                write_head_for_path(&p, unbound_facts, store_root, parser_id)
            })
        });

        // Build secondary indexes in one pass now that all rows are
        // landed. SQLite materializes each index by a single sorted scan
        // (~O(rows · log rows)) which is roughly an order of magnitude
        // cheaper than incremental per-row B-tree maintenance during the
        // INSERT loop. Idempotent (`IF NOT EXISTS`) so the incremental-
        // reparse path (where indexes already exist from the prior run)
        // is a no-op. An index changes no query result, so building it after
        // COMMIT does not split the write. See bead `ley-line-open-9ccbc7`.
        //
        // `idx_source_file` is intentionally excluded from this hot path —
        // it's a partial index whose predicate (`source_file IS NOT NULL`)
        // is false for every ley-line-produced row (only mache populates
        // `source_file`). Building it on cold parse still costs a full
        // 535K-row scan (~45 ms on the mache bench) even though the
        // resulting index is empty; the mache flow paths build their own
        // schema with the indexes mache needs, so skipping here is safe.
        // See bead `ley-line-open-cbbedf` Attack 3.
        if let Err(e) = create_post_load_indexes_skip_unused(conn) {
            post_commit.push(e.context("building the post-load indexes after a committed parse"));
        }
        // Unified code-fact IR (ADR-0027): the `symbols`/`fact_edges` traversal
        // indexes (idx_symbols_node/kind, idx_edges_src/dst) are deferred to here
        // — same rationale as the other post-load indexes: one sorted scan per
        // index is cheaper than incremental B-tree maintenance during the insert.
        // The UNIQUE symbol_id index the FK targets was built earlier (pre-insert)
        // by create_ir_tables and is not rebuilt here.
        if let Err(e) = create_ir_indexes(conn) {
            post_commit.push(e.context("building the IR indexes after a committed parse"));
        }
        sub_index_end = std::time::Instant::now();

        insert_elapsed = insert_start.elapsed();

        // Σ root advance (bead `ley-line-open-ce55b1`) — join the worker
        // thread spawned right after COMMIT to overlap head-write FS work
        // with post-COMMIT index creation. `:memory:` connections skipped (no
        // head_handle in that case).
        //
        // A head-write failure is reported (bead `ley-line-open-0c8ee7`). It
        // used to log and return Ok: the rows are committed, so the parse
        // "worked". But the head is what names what was committed — the run
        // receipt, and since ADR-0047 D-ii the store identity — and a parse whose
        // head could not be advanced (a corrupt existing head the chain refuses
        // to re-root over, an unwritable sidecar, a signing-key error) must say
        // so, not advertise a head that still describes the previous tree. The
        // rows stay committed either way: the failure rides beside the result
        // in `Committed::post_commit`, and a whole-tree parse turns it into its
        // error (bead `ley-line-open-5db28e`).
        let head_write_start = std::time::Instant::now();
        if let Some(h) = head_handle {
            match h.map(std::thread::JoinHandle::join) {
            Err(e) => post_commit.push(anyhow::Error::new(e).context(
                "no thread to write the Σ head after a committed parse; the rows are committed but the head was not advanced",
            )),
            Ok(joined) => match joined {
            Ok(Ok(())) => {}
            Ok(Err(e)) => post_commit.push(e.context(
                "Σ head write after a committed parse failed; the rows are committed but the head was not advanced",
            )),
            Err(_) => post_commit.push(anyhow::anyhow!(
                "Σ head-write thread panicked after a committed parse; the rows are committed but the head was not advanced"
            )),
            },
        }
        }
        head_write_elapsed = head_write_start.elapsed();
    };
    if catch_unwind(AssertUnwindSafe(after_commit)).is_err() {
        post_commit.push(anyhow::anyhow!(
            "a step after a committed parse panicked; the rows are committed"
        ));
    }

    if profile_insert {
        // buffer / sql_flush are summed across chunks; the rest still bracket
        // single contiguous spans after the chunk loop. `commit` now spans
        // the sweep and the `_meta` stamps, which run inside the transaction.
        let buf_ms = buffer_elapsed.as_millis();
        let flush_ms = flush_elapsed.as_millis();
        let capnp_ms = sub_capnp_flush_end
            .duration_since(sub_chunks_end)
            .as_millis();
        let commit_ms = sub_commit_end
            .duration_since(sub_capnp_flush_end)
            .as_millis();
        let index_ms = sub_index_end.duration_since(sub_commit_end).as_millis();
        let _ = catch_unwind(|| {
            eprintln!(
                "  insert-detail: buffer+capnp_write={buf_ms}ms \
             sql_flush={flush_ms}ms capnp_flush={capnp_ms}ms \
             commit={commit_ms}ms index_build={index_ms}ms \
             chunks={} chunk_files={PARSE_CHUNK_FILES}",
                chunk_count_for(to_parse.len())
            )
        });
    }

    // Per-phase timing trace — single line, stderr, surfacing the
    // wall-clock split so the next person debugging cold-parse can see
    // where time goes without rebuilding with custom timing prints.
    // See bead `ley-line-open-cbbedf` for the 1500ms gate this enables.
    let phases = [
        parse_elapsed,
        insert_elapsed,
        sweep_close_elapsed,
        head_write_elapsed,
    ];
    let wall_elapsed: std::time::Duration = phases.iter().sum();
    // `eprintln!` panics when nothing reads stderr any more, which must not
    // fail a write that has committed.
    let _ = catch_unwind(|| {
        eprintln!(
            "{parsed} parsed, {unchanged} unchanged, {deleted} deleted, {errors} errors{} \
             parse={}ms insert={}ms head_write={}ms sweep_close={}ms wall={}ms",
            skipped(oversized),
            parse_elapsed.as_millis(),
            insert_elapsed.as_millis(),
            head_write_elapsed.as_millis(),
            sweep_close_elapsed.as_millis(),
            wall_elapsed.as_millis(),
        )
    });

    // Oversized files count as errors at the result level — they
    // weren't parsed, so the caller's "did this run produce data for
    // every file" check stays honest. The dedicated summary field makes
    // it easy for clients to distinguish skip-by-size from parse failure.
    Ok(Committed {
        result: ParseResult {
            parsed,
            unchanged,
            deleted,
            errors: errors + oversized,
            changed_files,
            store_root,
        },
        post_commit: combine_post_commit(post_commit),
    })
}

/// What the timing line says of the files too large to parse.
fn skipped(oversized: u64) -> String {
    match oversized {
        0 => String::new(),
        n => format!(", {n} skipped >{}MB", MAX_PARSE_FILE_SIZE / (1024 * 1024)),
    }
}

#[cfg(test)]
thread_local! {
    /// The next pass on this thread panics right after its `COMMIT`.
    pub(crate) static PANIC_AFTER_COMMIT: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// One error for the steps that failed after `COMMIT`, naming each with
/// its full chain of context.
fn combine_post_commit(failures: Vec<anyhow::Error>) -> Option<anyhow::Error> {
    let all: Vec<String> = failures.iter().map(|e| format!("{e:#}")).collect();
    (!all.is_empty()).then(|| anyhow::anyhow!("{}", all.join("; ")))
}

// ---------------------------------------------------------------------------
// T8.5 Σ root advance (segment hash → Head chain)
// ---------------------------------------------------------------------------

/// T8.5: canonical order of capnp segment files for hashing. Matches
/// the comment in `head.capnp`: `source.capnp || ast.capnp ||
/// bindings.capnp`. Stable, lexicographic-by-suffix. Files that don't
/// exist in this run are simply skipped (their absence contributes
/// nothing to the hash) — keeps the chain meaningful when binding
/// dual-write hasn't run yet (e.g. parse-only without enrichment).
const SEGMENT_FILE_SUFFIXES: &[&str] = &["source.capnp", "ast.capnp", "bindings.capnp"];

/// Scheme tag for the segment-root fold, bound into the address itself.
///
/// Names the decomposition this root commits to: three ordinally-framed
/// segments in `SEGMENT_FILE_SUFFIXES` order, each addressed by σ over its
/// canonical bytes. Protocol-visible — changing the suffix list, their order,
/// or the framing is a `v2`, not an edit, because it changes what every
/// previously-issued root *means*.
const SEGMENT_ROOT_SCHEME: &str = "leyline/segment-root/v1";

/// T8.5+RTFM: hash the run's capnp segment files in canonical order
/// over **canonical bytes** (segment-table prefix stripped per the
/// canonical-encoding spec, bullet 2: *"the segment table shall not
/// be included"*). Returns `(rootHash, totalCanonicalBytes)`.
///
/// Hashing canonical bytes (not raw on-disk bytes) gives Σ root
/// **byte-stability across additive schema changes**: appending a
/// field at `@N` with default value does not change the canonical
/// encoding for instances that don't set it (encoding spec, bullet 3).
/// IPLD/ATproto precedent: the CID is the version. Schema evolution
/// is handled at the typed-reading level, not by versioning the wire.
///
/// **Fast path**: when every message in the file is single-segment
/// (the case for all `set_root_canonical`-produced messages — which is
/// what `write_source_file_record` and `write_ast_node_record` always
/// emit), the on-disk format reduces to a stream of
/// `[8-byte header][N*8 bytes canonical data]` records. We can hash
/// the canonical bytes by walking the headers and feeding the data
/// slices to BLAKE3 directly — no `capnp::serialize::read_message`
/// parse, no `canonicalize()` rebuild. Empirically this is ~6× faster
/// on the mache 163 MB ast.capnp bench. See bead `ley-line-open-cbbedf`.
///
/// **Defensive path**: if a record's segment count is anything other
/// than 1 (legacy producer, future change), fall back to the
/// `read_message` + `canonicalize()` route for that whole file. The
/// fallback is opt-in for the single file with a non-canonical record,
/// not the whole hash — so a single legacy file doesn't pay the slow
/// path for the entire set.
fn hash_segment_files(db_path: &Path) -> Result<([u8; 32], u64)> {
    use leyline_core::{Domain, Entry, Hash, PartitionSpec};

    let mut entries = Vec::with_capacity(SEGMENT_FILE_SUFFIXES.len());
    let mut total: u64 = 0;

    for (ordinal, suffix) in SEGMENT_FILE_SUFFIXES.iter().enumerate() {
        let p = with_extension(db_path, suffix);
        let ordinal = ordinal as u64;

        if !p.exists() {
            // Absent segment. `Hash::ZERO` is the substrate's "nothing here"
            // sentinel and no content hashes to it, so an absent segment stays
            // distinguishable from a present-but-empty one — whose σ is
            // BLAKE3-of-empty. Previously both contributed nothing and collided.
            entries.push(Entry {
                addr: Hash::ZERO,
                a: ordinal,
                b: 0,
            });
            continue;
        }

        let file_bytes =
            std::fs::read(&p).with_context(|| format!("read segment {}", p.display()))?;

        // A fresh hasher per attempt. The fast path updates as it walks and can
        // bail on a later record, so sharing one hasher with the fallback would
        // feed the prefix twice and silently corrupt the segment's address.
        let mut fast = blake3::Hasher::new();
        let (digest, bytes_after) = match hash_canonical_stream_fast(&file_bytes, &mut fast) {
            Some(n) => (*fast.finalize().as_bytes(), n),
            None => {
                // Legacy producer / multi-segment record / corruption — fall
                // through to read_message+canonicalize so the contract holds
                // even when the fast path's assumptions don't.
                let mut slow = blake3::Hasher::new();
                let n = hash_canonical_stream_slow(&file_bytes, &mut slow, &p)
                    .with_context(|| format!("parse segment {}", p.display()))?;
                (*slow.finalize().as_bytes(), n)
            }
        };

        entries.push(Entry {
            addr: Hash::from_bytes(digest),
            a: ordinal,
            b: bytes_after,
        });
        total = total.saturating_add(bytes_after);
    }

    let spec = PartitionSpec {
        domain: Domain::ByteStream,
        scheme: SEGMENT_ROOT_SCHEME.to_string(),
        params: Vec::new(),
        canon_version: 1,
    };
    Ok((*spec.address(&entries).as_bytes(), total))
}

/// Fast canonical-bytes hash: walks the on-disk capnp stream as
/// `[8-byte header][segment]` records, feeding each segment's bytes
/// (the canonical bytes per `set_root_canonical`) directly to the
/// running BLAKE3 hasher. Returns `Some(total_canonical_bytes)` on
/// success, `None` if any record is multi-segment (≠ canonical-form-
/// from-producer) — the caller falls back to the slow path on `None`.
///
/// Invariant: the producer (`write_source_file_record`,
/// `write_ast_node_record`) always writes single-segment messages via
/// `set_root_canonical`. The Cap'n Proto framing format for a single
/// segment message is exactly:
///   - 4 bytes: `segment_count - 1` (== 0 for single-segment)
///   - 4 bytes: segment length in words
///   - segment_length * 8 bytes: segment data
///
/// No padding required since the header is already 8-byte aligned.
fn hash_canonical_stream_fast(file_bytes: &[u8], hasher: &mut blake3::Hasher) -> Option<u64> {
    const WORD_BYTES: usize = 8;
    const HEADER_BYTES: usize = 8;
    let mut total: u64 = 0;
    let mut i = 0;
    while i < file_bytes.len() {
        if i + HEADER_BYTES > file_bytes.len() {
            return None; // truncated header
        }
        let seg_count_minus_1 = u32::from_le_bytes([
            file_bytes[i],
            file_bytes[i + 1],
            file_bytes[i + 2],
            file_bytes[i + 3],
        ]);
        if seg_count_minus_1 != 0 {
            return None; // multi-segment — fall back to slow path
        }
        let seg_words = u32::from_le_bytes([
            file_bytes[i + 4],
            file_bytes[i + 5],
            file_bytes[i + 6],
            file_bytes[i + 7],
        ]) as usize;
        i += HEADER_BYTES;
        let seg_bytes = seg_words * WORD_BYTES;
        if i + seg_bytes > file_bytes.len() {
            return None; // truncated segment
        }
        let canonical = &file_bytes[i..i + seg_bytes];
        hasher.update(canonical);
        total = total.saturating_add(seg_bytes as u64);
        i += seg_bytes;
    }
    Some(total)
}

/// Slow canonical-bytes hash via `read_message` + `canonicalize()`.
/// Kept as the fallback when `hash_canonical_stream_fast` returns
/// `None` (legacy producer or multi-segment record). The pre-9ccbc7
/// implementation; preserved verbatim for the fallback contract.
fn hash_canonical_stream_slow(
    file_bytes: &[u8],
    hasher: &mut blake3::Hasher,
    p: &Path,
) -> Result<u64> {
    let mut total: u64 = 0;
    let mut slice: &[u8] = file_bytes;
    while !slice.is_empty() {
        let msg = capnp::serialize::read_message(&mut slice, capnp::message::ReaderOptions::new())
            .with_context(|| format!("parse segment {}", p.display()))?;
        let canonical_words = msg
            .canonicalize()
            .with_context(|| format!("canonicalize segment {}", p.display()))?;
        let canonical_bytes = capnp::Word::words_to_bytes(&canonical_words);
        total = total.saturating_add(canonical_bytes.len() as u64);
        hasher.update(canonical_bytes);
    }
    Ok(total)
}

/// The path of the head beside a parsed db: `foo.db` → `foo.head.capnp`.
pub fn head_path_for(db_path: &Path) -> PathBuf {
    with_extension(db_path, "head.capnp")
}

/// The operator's trusted query-override allowlist, `LLO_TRUSTED_QUERY_HASHES`:
/// comma-separated BLAKE3 hex. Operator-controlled via env — the arena writer
/// must not be able to self-trust a blob. Shared by the parse and by
/// `leyline verify-head`, which must resolve the same effective query set to
/// recompute the same `parserId`.
pub fn trusted_query_hashes_from_env() -> std::collections::HashSet<String> {
    parse_trusted_query_hashes(std::env::var("LLO_TRUSTED_QUERY_HASHES").ok().as_deref())
}

/// The allowlist's parse: comma-separated, trimmed, lowercased, empties
/// dropped; unset is empty. Pure, so it is testable without the process
/// environment.
pub fn parse_trusted_query_hashes(raw: Option<&str>) -> std::collections::HashSet<String> {
    raw.map(|s| {
        s.split(',')
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

/// T8.5: read the existing `${db}.head.capnp`, returning the chain
/// state. Returns `(parentHash, generation, parentDigest)` where
/// parentHash is the previous root (zero if no Head exists yet),
/// generation is the next monotonic counter value (1 if no Head exists
/// yet), and parentDigest is the v3 digest of the previous head's claim
/// (`None` if there is no previous head or it had no claim; bead b68fa6).
/// A head digest v2 head is refused, typed
/// ([`crate::head_claim::HeadFormatError::RetiredDigestV2`]): a v3 chain
/// never extends a v2 one.
///
/// Fails closed (bead `ley-line-open-0c8ee7`): only a head that does not
/// exist starts a chain. A head that exists but cannot be read, framed or
/// decoded is an error, never a silent restart at generation 1 — a signed
/// chain whose head file was truncated must not be re-rooted by the next
/// parse. Deleting the file is the deliberate way to start over.
fn read_head_for_chain(
    head_path: &Path,
    policy: &crate::head_claim::HeadPolicy,
) -> Result<([u8; 32], u64, Option<leyline_core::Hash>)> {
    use leyline_schema_capnp::head_capnp::head;

    let bytes = match std::fs::read(head_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(([0u8; 32], 1, None)),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "head at {} exists but cannot be read; refusing to restart the chain (delete it to start over)",
                    head_path.display()
                )
            });
        }
    };
    let mut slice: &[u8] = &bytes;
    let msg = capnp::serialize::read_message(&mut slice, capnp::message::ReaderOptions::new())
        .with_context(|| {
            format!(
                "head at {} is not a readable capnp message; refusing to restart the chain (delete it to start over)",
                head_path.display()
            )
        })?;
    let h: head::Reader = msg.get_root().with_context(|| {
        format!(
            "head at {} has no Head root; refusing to restart the chain",
            head_path.display()
        )
    })?;
    let prev_root: [u8; 32] = h
        .get_root_hash()
        .and_then(|rh| rh.get_bytes())
        .with_context(|| format!("head at {} has no rootHash", head_path.display()))?
        .try_into()
        .map_err(|_| {
            anyhow::anyhow!(
                "head at {} has a rootHash that is not 32 bytes",
                head_path.display()
            )
        })?;
    let prev_gen = h.get_generation();

    // S2: verify before adopting this head as chain state; the signature
    // covers the whole v3 claim (bead b68fa6). See `head_claim`.
    crate::head_claim::enforce_signature(h, head_path, crate::head_claim::Reader::Chain, policy)
        .context("refusing to chain onto the head")?;
    let prev_digest = crate::head_claim::digest_of(h)
        .with_context(|| format!("head at {} has a malformed claim", head_path.display()))?;

    Ok((prev_root, prev_gen.saturating_add(1), prev_digest))
}

/// S2: the trusted head-verification keys — a comma-separated list of
/// hex-encoded 32-byte Ed25519 public keys in `LEYLINE_HEAD_TRUSTED_KEYS`.
///
/// A list (not a single key) because rotation needs an overlap window where
/// both the outgoing and incoming key verify. A malformed entry is a hard
/// error for the same reason a malformed signing key is: a trust set that
/// silently parsed to empty would disable verification while looking enabled.
pub(crate) fn head_trusted_keys_from_env() -> Result<Vec<leyline_sign::root_signer::VerifyingKey>> {
    let Ok(raw) = std::env::var("LEYLINE_HEAD_TRUSTED_KEYS") else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            leyline_sign::root_signer::verifying_key_from_hex(s)
                .context("LEYLINE_HEAD_TRUSTED_KEYS entry is not a valid Ed25519 public key")
        })
        .collect()
}

/// S1: the optional head signing key — a hex-encoded 32-byte Ed25519 seed in
/// `LEYLINE_HEAD_SIGNING_KEY`. Absent or empty ⇒ heads are written unsigned,
/// byte-identical to pre-S1 behavior.
///
/// A *malformed* value is a hard error rather than a silent fall back to
/// unsigned: a misconfigured signer must never be indistinguishable from
/// "signing is switched off", or you get unsigned heads believing they're
/// signed.
fn head_signer_from_env() -> Result<Option<leyline_sign::root_signer::Ed25519RootSigner>> {
    let Ok(raw) = std::env::var("LEYLINE_HEAD_SIGNING_KEY") else {
        return Ok(None);
    };
    let hex = raw.trim();
    if hex.is_empty() {
        return Ok(None);
    }
    if !hex.is_ascii() || hex.len() != 64 {
        anyhow::bail!(
            "LEYLINE_HEAD_SIGNING_KEY must be 64 hex chars (32-byte Ed25519 seed), got {} chars",
            hex.len()
        );
    }
    let mut seed = [0u8; 32];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .context("LEYLINE_HEAD_SIGNING_KEY is not valid hex")?;
    }
    Ok(Some(
        leyline_sign::root_signer::Ed25519RootSigner::from_seed(&seed),
    ))
}

/// T8.5: compute the segment hash for this run (from `db_path`'s
/// sibling ast/source segment files), read the existing Head for the
/// parent/gen chain, and write the new Head. Pure filesystem work —
/// no SQLite handle required, so a parent caller can dispatch this on
/// a worker thread that runs concurrently with post-COMMIT SQLite work
/// (e.g. `create_post_load_indexes`). See bead `ley-line-open-cbbedf`.
fn write_head_for_path(
    db_path: &Path,
    unbound_facts: u64,
    store_root: leyline_core::Hash,
    parser_id: leyline_core::Hash,
) -> Result<()> {
    // Readers refuse a half-stamped head (bead `ley-line-open-80f037` F3), so
    // the writer never produces one: the next parse could not chain onto it.
    if (store_root == leyline_core::Hash::ZERO) != (parser_id == leyline_core::Hash::ZERO) {
        bail!(
            "refusing to write a half-stamped head: storeRoot and parserId are stamped together or not at all"
        );
    }
    let (root, segment_bytes) = hash_segment_files(db_path)?;
    let head_path = head_path_for(db_path);
    let (parent, generation, parent_digest) =
        read_head_for_chain(&head_path, &crate::head_claim::HeadPolicy::from_env()?)?;

    use leyline_schema_capnp::head_capnp::head;
    let mut src = capnp::message::Builder::new_default();
    {
        let mut h: head::Builder = src.init_root();
        h.set_generation(generation);
        h.set_segment_bytes(segment_bytes);
        // Unified code-fact IR ratchet (ADR-0027): NULL-dst reference/call
        // edge count, threaded from the caller's post-COMMIT db query.
        h.set_unbound_facts(unbound_facts);
        h.reborrow().init_root_hash().set_bytes(&root);
        h.reborrow().init_parent_hash().set_bytes(&parent);
        // ADR-0047 D-ii: the store identity and the derivation identity,
        // computed by the caller from the committed `_tree` (see
        // `store_root`). `retiredTreeRoot` is never set: its presence is
        // what marks a head as v2.
        h.reborrow()
            .init_store_root()
            .set_bytes(store_root.as_bytes());
        h.reborrow()
            .init_parser_id()
            .set_bytes(parser_id.as_bytes());
        // Bead b68fa6: the previous head's claim digest; left unset when
        // there is none, so absence stays an unset field (ADR-0014 §1).
        if let Some(d) = parent_digest {
            h.reborrow().init_parent_digest().set_bytes(d.as_bytes());
        }

        // S1: sign the head when a signing key is configured. The signature
        // covers the v3 head digest over the whole claim — generation,
        // rootHash, parentHash, parentDigest, storeRoot, parserId (bead
        // b68fa6, ADR-0047 M1) — so it cannot be replayed at another
        // generation, grafted onto another chain, or cited for another store
        // or derivation. A head without a stamped store identity has no
        // claim and is refused rather than signed. No key ⇒ the head is
        // written unsigned.
        if let Some(signer) = head_signer_from_env()? {
            use leyline_core::RootSigner;
            let claim = leyline_core::HeadClaim::new(
                generation,
                leyline_core::Hash::from_bytes(root),
                leyline_core::Hash::from_bytes(parent),
                parent_digest,
                store_root,
                parser_id,
            )
            .context("refusing to sign a head without a stamped storeRoot and parserId")?;
            let digest = leyline_core::head_digest(&claim);
            let sig = signer.sign(digest).context("sign head digest")?;
            let pk = signer.verifying_key();
            // kid = the canonical identifier signet ratified (ADR-012 /
            // signet-248d17): lowercasehex(SHA-256(canonical SPKI)[:16]), 32
            // hex chars. Stamped as the ASCII hex string so signerKid is
            // byte-identical to notme's JWKS kid and cloister's resolved kid —
            // the whole point of one derivation across the substrate. Lets a
            // verifier select the key; it never confers authority (R1).
            let kid = leyline_sign::kid::canonical_kid(&pk);
            let sig_bytes = sig.to_bytes();
            h.set_signature(&sig_bytes);
            h.set_signer_kid(kid.as_bytes());
        }
    }
    let mut bytes = Vec::new();
    leyline_schema_capnp::canonical::write_canonical_message::<head::Owned, _>(&src, &mut bytes)
        .context("encode Head capnp record")?;
    replace_file_atomically(&head_path, &bytes)
        .with_context(|| format!("write head {}", head_path.display()))
}

// ---------------------------------------------------------------------------
// T8.3 capnp dual-write helpers
// ---------------------------------------------------------------------------

/// T8.3: derive `(ast.capnp, source.capnp)` snapshot paths from a
/// connection's backing file. `:memory:` returns `(None, None)` and
/// the caller skips the dual-write. Each parse run truncates and
/// rewrites these files — they're snapshots of `_ast` and `_source`,
/// not append-only event logs (the binding log in T8.2 is append-only
/// because LSP enrichment calls accumulate; parse is a single pass).
///
/// Returns `BufWriter<File>` so each `capnp::serialize::write_message`
/// call batches its (typically tiny) byte sequence in userspace
/// instead of issuing a `write(2)` per message. On the mache benchmark
/// (534k AstNode records) raw `File` writes burned ~3.5s in
/// `write_message` alone; with default 8 KiB userspace buffering the
/// system-call rate drops by ~30×. See bead `ley-line-open-9ccbc7`.
type CapnpWriter = BufWriter<std::fs::File>;

fn sibling_snapshot_writers(
    conn: &Connection,
) -> (Option<CapnpWriter>, Option<CapnpWriter>, PendingSidecars) {
    let mut pending = PendingSidecars {
        renames: Vec::new(),
    };
    let row: rusqlite::Result<String> = conn.query_row(
        "SELECT file FROM pragma_database_list WHERE name = 'main' LIMIT 1",
        [],
        |r| r.get(0),
    );
    let db_path = match row {
        Ok(s) if !s.is_empty() => std::path::PathBuf::from(s),
        _ => return (None, None, pending),
    };

    let mut open = |ext: &str| -> Option<CapnpWriter> {
        let path = with_extension(&db_path, ext);
        let temp = temp_path_for(&path);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temp)
            .ok()?;
        pending.renames.push((temp, path));
        Some(BufWriter::new(file))
    };

    let ast = open("ast.capnp");
    let source = open("source.capnp");
    (ast, source, pending)
}

/// The sidecars a pass is writing, each in a temp file beside the one it
/// replaces. [`PendingSidecars::commit`] renames them into place after the
/// pass's `COMMIT`; dropped uncommitted (the pass failed and rolled back),
/// it removes them, so the previous sidecars stay as they were (bead
/// `ley-line-open-5db28e`).
struct PendingSidecars {
    /// `(temp, final)` pairs.
    renames: Vec<(PathBuf, PathBuf)>,
}

impl PendingSidecars {
    fn commit(mut self) -> Result<()> {
        for (temp, path) in std::mem::take(&mut self.renames) {
            if let Err(e) = std::fs::rename(&temp, &path) {
                let _ = std::fs::remove_file(&temp);
                return Err(e).with_context(|| format!("move sidecar into {}", path.display()));
            }
        }
        Ok(())
    }
}

impl Drop for PendingSidecars {
    fn drop(&mut self) {
        for (temp, _) in &self.renames {
            let _ = std::fs::remove_file(temp);
        }
    }
}

/// The temp file a replacement of `path` is written to before it is
/// renamed over `path`: `foo.head.capnp` → `foo.head.capnp.tmp`.
fn temp_path_for(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    PathBuf::from(name)
}

/// Replace `path` with `bytes` atomically: the bytes go to a temp file
/// beside it, are ordered to the disk before the temp file is renamed over
/// `path`, and the rename is ordered after them (`crate::durable`). A
/// reader sees the previous file or the new one, never a partial one, a
/// power loss included; a write that fails leaves the previous file as it
/// was (bead `ley-line-open-5db28e`). The rename becomes durable at the
/// next `F_FULLFSYNC` (bead `ley-line-open-98d0c3`).
fn replace_file_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let temp = temp_path_for(path);
    let written = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temp)
            .with_context(|| format!("open {}", temp.display()))?;
        f.write_all(bytes)
            .with_context(|| format!("write {}", temp.display()))?;
        crate::durable::order(&f, &temp).with_context(|| format!("sync {}", temp.display()))?;
        crate::durable::rename(&temp, path)
            .with_context(|| format!("rename {} over {}", temp.display(), path.display()))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
        return written;
    }
    let path = std::path::absolute(path).with_context(|| format!("resolve {}", path.display()))?;
    if let Some(dir) = path.parent() {
        crate::durable::order_dir(dir)
            .with_context(|| format!("sync directory {}", dir.display()))?;
    }
    Ok(())
}

/// `set_extension` replaces only the *last* dotted component, so
/// `foo.bar.db` → `foo.bar.ast.capnp`. We want that exact behavior:
/// the snapshot files sit beside the db file.
fn with_extension(p: &Path, ext: &str) -> std::path::PathBuf {
    let mut out = p.to_path_buf();
    out.set_extension(ext);
    out
}

/// T8.3: serialize a single `SourceFile` capnp message to a byte buffer.
/// Per the post-RTFM canonical-encoding commitment in ADR-0014, the
/// producer writes via `set_root_canonical` so the on-disk bytes are
/// byte-stable across additive schema changes (encoding spec bullet 3:
/// *"adding a new field to a struct does not affect the canonical
/// encoding of messages that do not set that field"*).
///
/// Writes into a `Vec<u8>` so the parallel parse phase can call this
/// concurrently (the BufWriter path is single-threaded — one
/// `&mut CapnpWriter` per main-thread iteration). Main thread later
/// concatenates the per-file buffers into the BufWriter. See bead
/// `ley-line-open-cbbedf`.
fn serialize_source_file_record(
    buf: &mut Vec<u8>,
    id: &str,
    language: &str,
    canonical_path: &str,
    mtime: i64,
    size: i64,
    content_hash: &[u8; 32],
) -> Result<()> {
    use leyline_schema_capnp::source_capnp::source_file;

    let mut src = capnp::message::Builder::new_default();
    {
        let mut sf: source_file::Builder = src.init_root();
        sf.set_id(id);
        sf.set_language(language);
        sf.set_canonical_path(canonical_path);
        sf.set_mtime(mtime as u64);
        sf.set_size(size as u64);
        // BLAKE3-32 of the file bytes (T8.5 wired in ADR-0027). Feeds the
        // Σ segment hash and — projected into `_source.contentHash` — the
        // `symbol_id` content address consumers join on.
        sf.init_content_hash().set_bytes(content_hash);
    }

    leyline_schema_capnp::canonical::write_canonical_message::<source_file::Owned, _>(&src, buf)
        .context("write SourceFile capnp record")?;
    Ok(())
}

/// T8.3: serialize a single `AstNode` capnp message to a byte buffer —
/// canonical form per the ADR-0014 producer commitment (see
/// serialize_source_file_record).
fn serialize_ast_node_record(buf: &mut Vec<u8>, a: &AstEntry) -> Result<()> {
    use leyline_schema_capnp::ast_capnp::ast_node;

    let mut src = capnp::message::Builder::new_default();
    {
        let mut node: ast_node::Builder = src.init_root();
        // Phase A of bead ley-line-open-17c271: the locator is EVICTED from
        // every hashed preimage. The path-shaped id was write-only freight
        // that bound the segment root to the locator SCHEME, so re-keying the
        // projection (Phase B) would have moved the Σ lineage with it.
        // Emptied, not removed: capnp ordinals are never reused, so
        // `nodeId @0` keeps its slot.
        node.set_node_id("");
        node.set_source_id(&a.source_id);
        node.set_node_kind(&a.node_kind);
        let mut r = node.init_range();
        {
            let mut s = r.reborrow().init_start();
            s.set_line(a.start_row as u32);
            s.set_column(a.start_col as u32);
            s.set_byte(a.start_byte as u64);
        }
        {
            let mut e = r.reborrow().init_end();
            e.set_line(a.end_row as u32);
            e.set_column(a.end_col as u32);
            e.set_byte(a.end_byte as u64);
        }
    }

    leyline_schema_capnp::canonical::write_canonical_message::<ast_node::Owned, _>(&src, buf)
        .context("write AstNode capnp record")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Merkle-AST content address (ADR-0027) — node_hash
// ---------------------------------------------------------------------------
//
// A bottom-up (POST-ORDER) fold: a node's `node_hash` is a function of its
// canonical κ kind, its terminal token text (leaves), and the ordered
// hashes of its non-`extra` children (internal nodes). Spans, paths, and
// parse-run node_ids are OUT of the preimage, so a unique subtree hashes to
// one value regardless of where it appears — two byte-identical functions
// in different files share a `node_hash`. Anonymous children (operators
// like `+`/`-`, keywords, punctuation) ARE folded, which is what
// distinguishes `a+b` from `a-b`; comments/`extra` nodes are excluded, so a
// comment-only edit leaves every enclosing hash unchanged. A comment is an
// `_ast` occurrence with an address of its own (a leaf over its text, bead
// `ley-line-open-aa1634`), never a child in another node's preimage.
//
// merkle-ast-v3 (ADR-0047 D-i, step M2, bead `ley-line-open-73add7`): the
// encoding is keyed with BLAKE3 `derive_key` under [`NODE_HASH_CONTEXT`].
// merkle-ast-v2 hashed the same fields as plain σ behind an in-band
// `llo/ast/v1 ‖ 0x00` prefix, so a file whose bytes were that preimage had a
// `blob_hash` equal to the node's `node_hash` (law (c)). Derive-key mode
// hashes under different domain flags from plain mode, so no `blob_hash`
// reaches a `node_hash`.

/// The derive-key context of `node_hash` (merkle-ast-v3), owned by this
/// construction alone. Pinned by the `astNode` cases of
/// `schema-spec/sigma/v1/test-vectors/constructions.json`.
const NODE_HASH_CONTEXT: &str = "leyline/ast-node/v3";
/// Node-tag byte: leaf (terminal) node.
const NODE_TAG_LEAF: u8 = 0x00;
/// Node-tag byte: internal (n-ary) node.
const NODE_TAG_INTERNAL: u8 = 0x01;

/// Append `v` as an unsigned LEB128 varint. Length-prefixing (NOT a 0x00
/// delimiter) is what keeps token text unambiguous once string/char
/// literals — which can contain NUL — enter σ.
fn write_uvarint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if v == 0 {
            break;
        }
    }
}

/// Merkle-AST hash of a terminal node: `derive_key(NODE_HASH_CONTEXT,
/// leaf_tag ‖ uvarint(len(kind)) ‖ kind ‖ uvarint(len(token)) ‖ token)`.
/// Keyed through `leyline_core::substrate::derive_key`, never `blake3`
/// directly (the `lint:blake3` gate).
fn hash_leaf(kind: &str, token: &str) -> [u8; 32] {
    let mut p = Vec::with_capacity(5 + kind.len() + token.len());
    p.push(NODE_TAG_LEAF);
    write_uvarint(&mut p, kind.len() as u64);
    p.extend_from_slice(kind.as_bytes());
    write_uvarint(&mut p, token.len() as u64);
    p.extend_from_slice(token.as_bytes());
    *leyline_core::substrate::derive_key(NODE_HASH_CONTEXT, &p).as_bytes()
}

/// Merkle-AST hash of an internal node: `derive_key(NODE_HASH_CONTEXT,
/// internal_tag ‖ uvarint(len(kind)) ‖ kind ‖ uvarint(child_count) ‖
/// child_hash[0..n])` (32 bytes each, SOURCE ORDER). Same keyed primitive as
/// [`hash_leaf`].
fn hash_internal(kind: &str, child_hashes: &[[u8; 32]]) -> [u8; 32] {
    let mut p = Vec::with_capacity(5 + kind.len() + child_hashes.len() * 32);
    p.push(NODE_TAG_INTERNAL);
    write_uvarint(&mut p, kind.len() as u64);
    p.extend_from_slice(kind.as_bytes());
    write_uvarint(&mut p, child_hashes.len() as u64);
    for h in child_hashes {
        p.extend_from_slice(h);
    }
    *leyline_core::substrate::derive_key(NODE_HASH_CONTEXT, &p).as_bytes()
}

/// The kind a node's `node_hash` folds and its `node_content.kind` stores:
/// the canonical κ kind of a NAMED node, and the grammar kind of an
/// anonymous token, verbatim (merkle-ast-v3). κ is a vocabulary for
/// constructs; an anonymous token is a keyword, operator or punctuation
/// whose spelling can collide with a construct's name (JavaScript's `class`
/// keyword against the `class` expression, which κ maps to `type`). An
/// anonymous token has no `_ast` occurrence row, so its content row is the
/// only place its grammar kind is kept (ADR-0047 D-iii).
fn hashed_kind(language: TsLanguage, node: tree_sitter::Node<'_>) -> &'static str {
    let raw = node.kind();
    if node.is_named() {
        language.canonical_kind(raw).unwrap_or(raw)
    } else {
        raw
    }
}

/// The `node_hash` construction (`merkle-ast-v3`, ADR-0027 as keyed by
/// ADR-0047 D-i), typed (ADR-0047 §2.3). Its fold is [`hash_leaf`] /
/// [`hash_internal`] under `derive_key("leyline/ast-node/v3", …)`, so a
/// `Ref<AstNode>` neither compares with a `Ref<Blob>` (law (b)) nor shares
/// its bytes with one (law (c)).
pub enum AstNode {}

/// What a `node_hash` is a function of: a leaf's canonical kind and token,
/// or an internal node's canonical kind and its non-`extra` children in
/// source order.
#[derive(Clone, Copy, Debug)]
pub enum AstNodeWitness<'w> {
    Leaf {
        kind: &'w str,
        token: &'w str,
    },
    Internal {
        kind: &'w str,
        children: &'w [leyline_core::Ref<AstNode>],
    },
}

impl leyline_core::Construction for AstNode {
    const NAME: &'static str = "ast-node";
    type Witness<'w> = AstNodeWitness<'w>;
    fn fold(w: AstNodeWitness<'_>) -> leyline_core::Hash {
        let addr = match w {
            AstNodeWitness::Leaf { kind, token } => hash_leaf(kind, token),
            AstNodeWitness::Internal { kind, children } => {
                let children: Vec<[u8; 32]> =
                    children.iter().map(|c| *c.as_hash().as_bytes()).collect();
                hash_internal(kind, &children)
            }
        };
        leyline_core::Hash::from_bytes(addr)
    }
}

// ---------------------------------------------------------------------------
// Pure file parser (no Connection — safe for rayon)
// ---------------------------------------------------------------------------

/// The span and grammar kind an occurrence row carries in its own columns,
/// denormalised from the matching `_ast` entry.
///
/// Every field is `None` together when the ref/def locator has no `_ast` row.
/// That is not missing data: injected nodes (bead `ley-line-open-c822a6`) have
/// facts but no `_ast` row, so the LEFT JOIN this denormalisation replaces
/// yielded NULLs for them, and preserving NULL keeps their behaviour identical
/// rather than inventing coordinates in the host file's space.
struct OccurrenceSpan {
    node_kind: Option<String>,
    start_byte: Option<i64>,
    end_byte: Option<i64>,
    start_row: Option<i64>,
    start_col: Option<i64>,
    end_row: Option<i64>,
    end_col: Option<i64>,
}

impl OccurrenceSpan {
    fn of(entry: Option<&AstEntry>) -> Self {
        match entry {
            Some(a) => Self {
                node_kind: Some(a.node_kind.clone()),
                start_byte: Some(a.start_byte as i64),
                end_byte: Some(a.end_byte as i64),
                start_row: Some(a.start_row as i64),
                start_col: Some(a.start_col as i64),
                end_row: Some(a.end_row as i64),
                end_col: Some(a.end_col as i64),
            },
            None => Self {
                node_kind: None,
                start_byte: None,
                end_byte: None,
                start_row: None,
                start_col: None,
                end_row: None,
                end_col: None,
            },
        }
    }
}

/// Parse a single file into a `ParsedFile`. No database access.
///
/// Takes `content` BY VALUE so the ADR-0028 `source_blob_bytes` field can be
/// the caller's original allocation rather than a copy of it. Every read here
/// borrows it (`&content`); the last statement moves it. Passing `&[u8]` forced
/// a `content.to_vec()` at the end, which cost one full-file copy per file on
/// top of the read — see ley-line-open-cd052b.
pub(crate) fn parse_file_pure(
    content: Vec<u8>,
    language: TsLanguage,
    source_id: &str,
    abs_path: &str,
    file_mtime: i64,
    file_size: i64,
    queries: &QuerySet,
) -> Result<ParsedFile> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&language.ts_language())
        .context("failed to set tree-sitter language")?;

    let tree = parser
        .parse(&content, None)
        .context("tree-sitter parse returned None")?;

    // BLAKE3 of the file bytes — the byte-level content address feeding
    // `_source.contentHash` (retained, e251083). Complementary to the
    // merkle-AST node_hash (which is structure-level, whitespace-invariant).
    // σ via the one content-address surface (ContentAddressed), not inline
    // blake3 — byte-identical (substrate.rs locks the algorithm) and keeps
    // _source.contentHash on the same σ path as the rest of the Σ substrate.
    // Enforced by the `lint:blake3` gate.
    let content_hash: [u8; 32] = *content.hash().as_bytes();

    let root = tree.root_node();
    let syntax_error = first_syntax_error(root);

    let mut nodes = Vec::new();
    let mut ast_entries = Vec::new();
    let mut refs = Vec::new();
    let mut node_contents: Vec<ContentRow> = Vec::new();
    let mut node_children: Vec<ChildRow> = Vec::new();
    // Per-file dedup: emit a subtree's content/child rows only on first
    // sight. Cross-file dedup is handled by `INSERT OR IGNORE` at flush time.
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    // Injections (bead `ley-line-open-c822a6`): (node_id → node_hash)
    // for injected-subtree nodes, which have no `_ast` rows. The
    // env-var off-switch is the falsification seam for the host-hash-
    // independence gate, read once per file (rayon workers only read).
    let mut injected_hashes: Vec<InjectedNode> = Vec::new();
    let injections_on = !leyline_ts::injections::injections_disabled();
    // Arena query overrides (bead `ley-line-open-e72629`): per-file bounds flag
    // set when an override engine trips its resource ceiling on any node.
    let bounds_tripped = std::cell::Cell::new(false);
    let ctx = ExtractCtx {
        queries,
        bounds: &bounds_tripped,
        depth: Default::default(),
        too_deep: Default::default(),
    };

    // File node.
    //
    // `size` is the file's BYTE LENGTH, not 0. A mount returns this straight
    // out of `getattr` (`fs/src/fuse.rs:52` -> `st_size`), so a 0 here makes
    // every file on a mounted arena stat as empty — and `cat`, `wc`, `rsync`,
    // editors and most build systems believe `st_size` before they read
    // (bead `ley-line-open-ca51fa`). AST node rows carry their span length in
    // the same column; only the file's own row was left at 0.
    nodes.push(ParsedNode {
        id: source_id.to_string(),
        kind: 1,
        size: file_size,
        record: String::new(),
    });

    // Root AST entry — pushed pre-order with a placeholder node_hash that is
    // patched once the fold returns the root's content address.
    let root_kind = root.kind();
    let root_idx = ast_entries.len();
    ast_entries.push(AstEntry {
        node_id: source_id.to_string(),
        source_id: source_id.to_string(),
        node_kind: root_kind.to_string(),
        start_byte: root.start_byte(),
        end_byte: root.end_byte(),
        start_row: root.start_position().row,
        start_col: root.start_position().column,
        end_row: root.end_position().row,
        end_col: root.end_position().column,
        node_hash: [0u8; 32],
        pre: root_idx,
        comment: false,
    });

    // Fold the whole tree bottom-up. Creates the `_ast`/`nodes`/refs rows
    // for every NAMED descendant (parent-creates-child, pre-order) and the
    // deduped `node_content`/`node_child` rows for every unique subtree.
    let root_hash = fold_children(
        &content,
        root,
        source_id,
        source_id,
        language,
        // Bead ley-line-open-6e798d: root has no enclosing function/method.
        None,
        injections_on,
        &mut seen,
        &mut nodes,
        &mut ast_entries,
        &mut refs,
        &mut node_contents,
        &mut node_children,
        &mut injected_hashes,
        &ctx,
    );
    anyhow::ensure!(
        !ctx.too_deep.get(),
        "{source_id}: syntax nested more than {MAX_DEPTH} levels deep"
    );
    ast_entries[root_idx].node_hash = root_hash;
    let ast_entries = order_ast_entries(ast_entries);

    // Arena query overrides (bead `ley-line-open-e72629`): a pathological
    // override tripped its resource ceiling somewhere in this file. Drop the
    // file's extracted facts — "no facts for this file" — with exactly one
    // stderr line; structural rows stay valid. Never a partial fact set, never
    // a hung parse.
    if bounds_tripped.get() {
        refs.clear();
        eprintln!(
            "warn: query override for {} exceeded its resource bounds on {source_id}; \
             dropped extracted facts for this file",
            language.name()
        );
    }

    // Pre-serialize capnp records in the rayon worker so the post-
    // parse main-thread loop just writes pre-built byte buffers to the
    // BufWriter — moves the per-file canonicalize cost out of the
    // serial insert phase. See bead `ley-line-open-cbbedf`.
    let mut source_capnp_bytes = Vec::with_capacity(256);
    serialize_source_file_record(
        &mut source_capnp_bytes,
        source_id,
        language.name(),
        abs_path,
        file_mtime,
        file_size,
        &content_hash,
    )?;
    // ~150 bytes per AstNode record (canonical: id + source_id + kind +
    // Range); pre-size to avoid re-allocs during the per-node loop.
    let mut ast_capnp_bytes = Vec::with_capacity(ast_entries.len() * 160);
    for a in &ast_entries {
        serialize_ast_node_record(&mut ast_capnp_bytes, a)?;
    }

    // ADR-0028 source-blob bytes (bead `ley-line-open-9e4416`, Phase 1 dual-
    // store). The caller's own allocation, moved — not copied. The main-thread
    // insert loop then moves it again into `source_blobs.blob_bytes`, so the
    // bytes read from disk reach SQLite without an intervening copy.
    // `content_hash` above is BLAKE3 of these exact bytes, so
    // (blob_hash, blob_bytes) is content-consistent by construction (F1s pins
    // this in-DB; F-git pins hash-compatibility with `git cat-file blob`).
    //
    // This must stay the LAST use of `content` in this function
    // (ley-line-open-cd052b).
    let source_blob_bytes = content;

    Ok(ParsedFile {
        rel: source_id.to_string(),
        abs_path: abs_path.to_string(),
        language: language.name().to_string(),
        nodes,
        ast_entries,
        refs,
        node_contents,
        node_children,
        file_mtime,
        content_hash,
        source_capnp_bytes,
        ast_capnp_bytes,
        source_blob_bytes,
        injected_hashes,
        syntax_error,
    })
}

/// Parse `content` under `language` and serialize the resulting AST +
/// extracted refs as JSON matching the shipped `_ast` / `node_defs` /
/// `node_refs` / `_imports` schema. Bead `ley-line-open-851f24`
/// follow-up: powers the daemon's `{"emit_ast": true}` extension on
/// the `validate` op, so mache's writeback linter can fold ONE parse
/// into both syntax validation AND SQL-shaped AST rows — killing the
/// interim `go/parser` and unblocking CGO removal on the mache side.
///
/// Response shape:
///
/// ```json
/// {
///   "source_id": "<source_id>",
///   "language": "<name>",
///   "content_hash": "<hex-32>",
///   "ast": [
///     {"node_id": "...", "source_id": "...", "node_kind": "...",
///      "start_byte": N, "end_byte": N, "start_row": N, "start_col": N,
///      "end_row": N, "end_col": N, "node_hash": "<hex-32>"}
///   ],
///   "defs": [
///     {"token": "...", "node_id": "...", "source_id": "...",
///      "container_node_id": "..."|null, "canonical_kind": "..."|null}
///   ],
///   "refs": [
///     {"token": "...", "node_id": "...", "source_id": "...",
///      "container_node_id": "..."|null, "qualifier": "..."|null}
///   ],
///   "imports": [{"alias": "...", "path": "...", "source_id": "..."}]
/// }
/// ```
///
/// The `source_id` on every row is exactly the `source_id` argument
/// passed in — caller controls the identity (typically the file's
/// path-relative-to-repo or a stable synthetic id). Content hash is
/// BLAKE3-32 of `content`; node hashes are the merkle-AST addresses
/// from ADR-0027 (byte-identical to what `parse_into_conn` produces
/// so a folded row inserts cleanly into an existing `_ast` snapshot).
pub(crate) fn parse_to_ast_json(
    content: &[u8],
    language: leyline_ts::languages::TsLanguage,
    source_id: &str,
) -> Result<serde_json::Value> {
    // file_mtime + file_size default to 0 for in-memory buffers —
    // they're the file row's stat pair, which callers of
    // parse_to_ast_json don't populate (no file row in the JSON
    // response shape).
    // No arena connection here (in-memory validate path), so no overrides can
    // apply — the compiled defaults are the effective query set.
    // This path holds only a borrow, so it owes the copy `parse_file_pure`
    // used to make internally — same cost as before, not a regression.
    let parsed = parsers().install(|| {
        parse_file_pure(
            content.to_vec(),
            language,
            source_id,
            source_id,
            0,
            content.len() as i64,
            &QuerySet::compiled(),
        )
    })?;

    let ast: Vec<serde_json::Value> = parsed
        .ast_entries
        .iter()
        .map(|a| {
            serde_json::json!({
                "node_id": a.node_id,
                "source_id": a.source_id,
                "node_kind": a.node_kind,
                "start_byte": a.start_byte,
                "end_byte": a.end_byte,
                "start_row": a.start_row,
                "start_col": a.start_col,
                "end_row": a.end_row,
                "end_col": a.end_col,
                "node_hash": hex::encode(a.node_hash),
            })
        })
        .collect();

    let mut defs = Vec::new();
    let mut refs = Vec::new();
    let mut imports = Vec::new();
    for r in &parsed.refs {
        match r {
            leyline_ts::refs::ExtractedRef::Def {
                token,
                node_id,
                source_id,
                container_node_id,
                canonical_kind,
            } => defs.push(serde_json::json!({
                "token": token,
                "node_id": node_id,
                "source_id": source_id,
                "container_node_id": container_node_id,
                "canonical_kind": canonical_kind,
            })),
            leyline_ts::refs::ExtractedRef::Ref {
                token,
                node_id,
                source_id,
                container_node_id,
                qualifier,
            } => refs.push(serde_json::json!({
                "token": token,
                "node_id": node_id,
                "source_id": source_id,
                "container_node_id": container_node_id,
                "qualifier": qualifier,
            })),
            leyline_ts::refs::ExtractedRef::Import {
                alias,
                path,
                source_id,
            } => imports.push(serde_json::json!({
                "alias": alias,
                "path": path,
                "source_id": source_id,
            })),
        }
    }

    Ok(serde_json::json!({
        "source_id": source_id,
        "language": parsed.language,
        "content_hash": hex::encode(parsed.content_hash),
        "ast": ast,
        "defs": defs,
        "refs": refs,
        "imports": imports,
    }))
}

/// A child [`fold_children`] visits: a non-`extra` child, which it folds
/// into the parent's `node_hash`, or a comment extra, which it records as an
/// occurrence only.
#[derive(Clone, Copy)]
enum Visit<'t> {
    Folded(tree_sitter::Node<'t>),
    Comment(tree_sitter::Node<'t>),
}

/// Whether `node` is a comment that tree-sitter parsed as an `extra` (bead
/// `ley-line-open-aa1634`): named, `extra`, and of a grammar kind that names
/// a comment: `comment`, `line_comment`, `block_comment`, `html_comment`,
/// `multiline_comment`, `js_comment` across the compiled grammars. Other
/// named extras, such as Python's `line_continuation`, are not comments and
/// stay out of the projection. A comment a grammar parses as an ordinary
/// child (Swift's member-separator `multiline_comment`, bead
/// `ley-line-open-1b5f3c`) is not an extra and stays in the fold.
fn is_comment_extra(node: tree_sitter::Node<'_>) -> bool {
    node.is_extra() && node.is_named() && node.kind().contains("comment")
}

/// Record one comment extra as a terminal occurrence (bead
/// `ley-line-open-aa1634`): an `_ast` row with its grammar kind and span, and
/// a leaf `nodes` row carrying its text, in source order under the node
/// tree-sitter attached it to. Its nid ordinal comes after every code
/// entry's ([`order_ast_entries`]), so a comment edit moves no code nid.
///
/// OCCURRENCE-ONLY: the comment never enters its parent's `node_hash` fold,
/// so a comment-only edit leaves every code `node_hash` unchanged. Its own
/// `content_id` names the leaf `node_content` row `hash_leaf(kind, text)`,
/// the merkle-ast-v3 address of a terminal with the comment's full text as
/// its token, so every column of that row is a function of its `node_hash`
/// and `token` holds the text. The comment is terminal whatever its
/// grammar's inner structure: Rust's `line_comment` hides a plain comment's
/// text in anonymous tokens, so folding its children would give every plain
/// Rust line comment one address. No facts are extracted and no injection is
/// probed under a comment.
#[allow(clippy::too_many_arguments)]
fn emit_comment_occurrence(
    content: &[u8],
    comment: tree_sitter::Node<'_>,
    id: String,
    source_id: &str,
    language: TsLanguage,
    seen: &mut HashSet<[u8; 32]>,
    nodes: &mut Vec<ParsedNode>,
    ast_entries: &mut Vec<AstEntry>,
    node_contents: &mut Vec<ContentRow>,
) {
    let text = comment.utf8_text(content).unwrap_or("");
    let kind = hashed_kind(language, comment);
    let h = hash_leaf(kind, text);
    if seen.insert(h) {
        node_contents.push(ContentRow {
            node_hash: h,
            node_tag: NODE_TAG_LEAF,
            kind: kind.to_string(),
            token: Some(text.to_string()),
            arity: 0,
        });
    }
    ast_entries.push(AstEntry {
        node_id: id.clone(),
        source_id: source_id.to_string(),
        node_kind: comment.kind().to_string(),
        start_byte: comment.start_byte(),
        end_byte: comment.end_byte(),
        start_row: comment.start_position().row,
        start_col: comment.start_position().column,
        end_row: comment.end_position().row,
        end_col: comment.end_position().column,
        node_hash: h,
        pre: ast_entries.len(),
        comment: true,
    });
    nodes.push(ParsedNode {
        id,
        kind: 0,
        size: text.len() as i64,
        record: text.to_string(),
    });
}

/// Bottom-up (post-order) fold of `node`'s subtree.
///
/// Returns `node`'s merkle-AST `node_hash`. As a side effect it:
/// - creates an `_ast` occurrence row, a `nodes` row, and any extracted
///   refs for every NAMED child (pre-order, so `_ast`/`nodes` insertion
///   stays in sorted node_id order — the B-tree bulk-load fast path);
/// - stamps each named child's `node_hash` onto its `_ast` row after the
///   child's subtree is folded;
/// - emits one deduped `node_content` row per unique subtree and the
///   `node_child` edges of every unique internal node.
///
/// ALL non-`extra` children (named AND anonymous) are folded into the
/// parent's hash in source order. Anonymous children are terminal tokens
/// (operators/keywords/punctuation) with no children, so they never
/// produce `_ast`/`nodes` rows — they only contribute their leaf hash.
/// Comment extras get `_ast`/`nodes` rows in source order among the named
/// children and are not folded ([`emit_comment_occurrence`]); every other
/// extra is skipped.
#[allow(clippy::too_many_arguments)]
fn fold_children(
    content: &[u8],
    node: tree_sitter::Node,
    node_id: &str,
    source_id: &str,
    language: TsLanguage,
    // Bead `ley-line-open-6e798d`: node_id of the nearest enclosing κ
    // `function`/`method` ancestor. `None` at top level. When we descend
    // into a child whose κ canonical kind is `function`/`method`, we
    // pass its own `id` as the new container for its subtree.
    container_node_id: Option<&str>,
    // Injections (bead `ley-line-open-c822a6`): false only under the
    // `LLO_DISABLE_INJECTIONS=1` falsification seam.
    injections_on: bool,
    seen: &mut HashSet<[u8; 32]>,
    nodes: &mut Vec<ParsedNode>,
    ast_entries: &mut Vec<AstEntry>,
    refs: &mut Vec<ExtractedRef>,
    node_contents: &mut Vec<ContentRow>,
    node_children: &mut Vec<ChildRow>,
    injected_hashes: &mut Vec<InjectedNode>,
    ctx: &ExtractCtx,
) -> [u8; 32] {
    // Gather the children in source order: the non-extra ones (folded, with
    // their tree-sitter field names) and the comment extras (occurrences
    // only, bead `ley-line-open-aa1634`); any other extra is skipped. Count
    // named children per kind, comments included, for the node_id suffix.
    let mut children: Vec<tree_sitter::Node> = Vec::new();
    let mut visits: Vec<Visit> = Vec::new();
    let mut fields: Vec<Option<&'static str>> = Vec::new();
    let mut named_kind_counts = HashMap::<&str, usize>::new();
    {
        let mut cur = node.walk();
        if cur.goto_first_child() {
            loop {
                let ch = cur.node();
                let visit = if !ch.is_extra() {
                    fields.push(cur.field_name());
                    children.push(ch);
                    Some(Visit::Folded(ch))
                } else if is_comment_extra(ch) {
                    Some(Visit::Comment(ch))
                } else {
                    None
                };
                if let Some(v) = visit {
                    if ch.is_named() {
                        *named_kind_counts.entry(ch.kind()).or_insert(0) += 1;
                    }
                    visits.push(v);
                }
                if !cur.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    let mut child_hashes: Vec<[u8; 32]> = Vec::with_capacity(children.len());
    let mut kind_indices = HashMap::<&str, usize>::new();
    let mut occurrence_name = |kind: &'static str| -> String {
        if named_kind_counts[kind] > 1 {
            let idx = kind_indices.entry(kind).or_insert(0);
            let n = format!("{kind}_{idx}");
            *idx += 1;
            n
        } else {
            kind.to_string()
        }
    };

    for visit in &visits {
        let child = match visit {
            Visit::Folded(child) => child,
            Visit::Comment(comment) => {
                let id = format!("{node_id}/{}", occurrence_name(comment.kind()));
                emit_comment_occurrence(
                    content,
                    *comment,
                    id,
                    source_id,
                    language,
                    seen,
                    nodes,
                    ast_entries,
                    node_contents,
                );
                continue;
            }
        };
        if child.is_named() {
            let kind = child.kind();
            let id = format!("{node_id}/{}", occurrence_name(kind));

            // _ast occurrence row (pre-order; node_hash patched post-fold).
            let entry_idx = ast_entries.len();
            ast_entries.push(AstEntry {
                node_id: id.clone(),
                source_id: source_id.to_string(),
                node_kind: kind.to_string(),
                start_byte: child.start_byte(),
                end_byte: child.end_byte(),
                start_row: child.start_position().row,
                start_col: child.start_position().column,
                end_row: child.end_position().row,
                end_col: child.end_position().column,
                node_hash: [0u8; 32],
                pre: entry_idx,
                comment: false,
            });

            // Refs via the language-dispatched factory.
            // Bead ley-line-open-6e798d: pass the current container so
            // every ExtractedRef::{Def, Ref} the language extractor
            // emits carries the enclosing κ function/method's node_id.
            refs.extend(extract_refs_resolved(
                child,
                content,
                &id,
                source_id,
                language,
                container_node_id,
                ctx.queries,
                ctx.bounds,
            ));

            // Injections (bead `ley-line-open-c822a6`): probe this node
            // against the host language's injections.scm, anchored the
            // same way extract_refs is. A hit reparses the captured
            // byte range under the target grammar and folds the
            // injected subtree into fact + content rows rooted at
            // `{id}#inj{k}` — its OWN content-addressed space; nothing
            // it produces enters this fold's hashes or occurrence rows.
            // The container is the literal's enclosing function: a
            // string literal is never itself a κ container.
            if injections_on
                && let Some(engine) = leyline_ts::injections::injection_engine(language)
            {
                for (k, site) in engine.sites(child, content).into_iter().enumerate() {
                    fold_injected(
                        content,
                        &site,
                        &format!("{id}#inj{k}"),
                        source_id,
                        container_node_id,
                        seen,
                        refs,
                        node_contents,
                        node_children,
                        injected_hashes,
                        ctx,
                    );
                }
            }

            // Structural `nodes` row: kind 1 (dir-like) when the child has
            // named children, else kind 0 (leaf) carrying its text.
            let has_named_children = {
                let mut c = child.walk();
                let mut found = false;
                if c.goto_first_child() {
                    loop {
                        if c.node().is_named() {
                            found = true;
                            break;
                        }
                        if !c.goto_next_sibling() {
                            break;
                        }
                    }
                }
                found
            };
            if has_named_children {
                nodes.push(ParsedNode {
                    id: id.clone(),
                    kind: 1,
                    size: 0,
                    record: String::new(),
                });
            } else {
                let text = child.utf8_text(content).unwrap_or("");
                nodes.push(ParsedNode {
                    id: id.clone(),
                    kind: 0,
                    size: text.len() as i64,
                    record: text.to_string(),
                });
            }

            // Fold the child's subtree (all non-extra grandchildren — even
            // when it has no NAMED children, its anonymous tokens still shape
            // its hash), then stamp the resulting address onto the occurrence.
            //
            // Bead ley-line-open-6e798d: if THIS child is itself a
            // function/method (per κ), its subtree's container becomes
            // its own id — every ref/def inside it will carry that
            // container. Otherwise the enclosing container passes through
            // unchanged.
            let child_container_owned;
            let child_container = match language.canonical_kind(child.kind()) {
                Some("function") | Some("method") => {
                    child_container_owned = id.clone();
                    Some(child_container_owned.as_str())
                }
                _ => container_node_id,
            };
            let child_hash = ctx.deeper(|| {
                fold_children(
                    content,
                    *child,
                    &id,
                    source_id,
                    language,
                    child_container,
                    injections_on,
                    seen,
                    nodes,
                    ast_entries,
                    refs,
                    node_contents,
                    node_children,
                    injected_hashes,
                    ctx,
                )
            });
            ast_entries[entry_idx].node_hash = child_hash;
            child_hashes.push(child_hash);
        } else {
            // Anonymous child: a terminal token. No _ast/nodes row — it only
            // contributes its leaf hash to this node's fold. `node_id` is
            // unused for anonymous nodes (terminals have no named children).
            // Container passes through — anonymous tokens can't introduce
            // a new function scope.
            let child_hash = ctx.deeper(|| {
                fold_children(
                    content,
                    *child,
                    "",
                    source_id,
                    language,
                    container_node_id,
                    injections_on,
                    seen,
                    nodes,
                    ast_entries,
                    refs,
                    node_contents,
                    node_children,
                    injected_hashes,
                    ctx,
                )
            });
            child_hashes.push(child_hash);
        }
    }

    // Compute this node's content address and emit its deduped content rows.
    let canonical = hashed_kind(language, node);
    if children.is_empty() {
        // Leaf: hash the terminal token verbatim (length-prefixed, NUL-safe).
        let token = node.utf8_text(content).unwrap_or("");
        let h = hash_leaf(canonical, token);
        if seen.insert(h) {
            node_contents.push(ContentRow {
                node_hash: h,
                node_tag: NODE_TAG_LEAF,
                kind: canonical.to_string(),
                token: Some(token.to_string()),
                arity: 0,
            });
        }
        h
    } else {
        let h = hash_internal(canonical, &child_hashes);
        if seen.insert(h) {
            node_contents.push(ContentRow {
                node_hash: h,
                node_tag: NODE_TAG_INTERNAL,
                kind: canonical.to_string(),
                token: None,
                arity: child_hashes.len(),
            });
            for (ord, (ch, field)) in child_hashes.iter().zip(&fields).enumerate() {
                node_children.push(ChildRow {
                    parent_hash: h,
                    ordinal: ord,
                    child_hash: *ch,
                    field: field.map(|f| f.to_string()),
                });
            }
        }
        h
    }
}

// ---------------------------------------------------------------------------
// Injections (bead ley-line-open-c822a6)
// ---------------------------------------------------------------------------

/// Reparse one injection site under its target grammar and fold the
/// injected subtree into fact + content rows.
///
/// The injected subtree gets its OWN content-addressed root: its
/// hashes are computed by the same [`hash_leaf`]/[`hash_internal`]
/// fold — over the INJECTED grammar's kinds — and land as
/// `node_content`/`node_child` rows, so a standalone file with the same statement bytes dedups to the
/// same rows. Nothing here touches the HOST fold's preimages,
/// `_ast`/`nodes` occurrence rows, or the pointer/capnp stores — host
/// structural identity is independent of the injected grammar's
/// version by construction (pinned by
/// `inj_host_node_hashes_independent_of_injection_pass`).
///
/// Node identity: the injected root is `root_id` =
/// `{host_node_id}#inj{k}` (built by the caller); descendants follow
/// the host fold's `{parent}/{kind}[_{idx}]` naming. `#` cannot occur
/// in host node_ids (path + grammar-kind derived), so the scheme
/// cannot collide. Facts carry the HOST file as `source_id` and the
/// host's enclosing function as the initial container.
///
/// Failure shape: an unloadable grammar, rejected range, or failed
/// parse degrades to zero facts — never an error for the host parse
/// (same contract as `extract_refs` on unsupported languages).
#[allow(clippy::too_many_arguments)]
fn fold_injected(
    content: &[u8],
    site: &leyline_ts::injections::InjectionSite,
    root_id: &str,
    source_id: &str,
    container_node_id: Option<&str>,
    seen: &mut HashSet<[u8; 32]>,
    refs: &mut Vec<ExtractedRef>,
    node_contents: &mut Vec<ContentRow>,
    node_children: &mut Vec<ChildRow>,
    injected_hashes: &mut Vec<InjectedNode>,
    ctx: &ExtractCtx,
) {
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&site.language.ts_language()).is_err() {
        return;
    }
    if parser.set_included_ranges(&[site.range]).is_err() {
        return;
    }
    let Some(tree) = parser.parse(content, None) else {
        return;
    };
    let root = tree.root_node();
    let root_hash = fold_injected_node(
        content,
        root,
        root_id,
        source_id,
        site.language,
        container_node_id,
        seen,
        refs,
        node_contents,
        node_children,
        injected_hashes,
        ctx,
    );
    injected_hashes.push(InjectedNode {
        id: root_id.to_string(),
        hash: root_hash,
        lang: site.language.name(),
        raw_kind: root.kind(),
    });
}

/// Bottom-up fold of an INJECTED subtree — [`fold_children`] minus the
/// occurrence layer. Same traversal (non-`extra` children in source
/// order), same node_id naming, same κ container threading, same
/// [`hash_leaf`]/[`hash_internal`] content addressing with deduped
/// `node_content`/`node_child` emission; but no `nodes`/`_ast` rows —
/// injected nodes record their (node_id → node_hash) pairs in
/// `injected_hashes` instead, which is how their fact rows get the
/// `node_hash` pointer the `node_defs`/`node_refs` FK requires.
///
/// Kept as its own function rather than a mode flag on
/// [`fold_children`]: the shared behavior is pinned externally — the
/// node_id scheme by `inj_injected_node_id_scheme_pinned`, the hash
/// fold by `inj_own_ca_root_dedups_with_standalone_sql` (injected vs
/// standalone hash equality fails loudly if the folds drift).
#[allow(clippy::too_many_arguments)]
fn fold_injected_node(
    content: &[u8],
    node: tree_sitter::Node,
    node_id: &str,
    source_id: &str,
    language: TsLanguage,
    container_node_id: Option<&str>,
    seen: &mut HashSet<[u8; 32]>,
    refs: &mut Vec<ExtractedRef>,
    node_contents: &mut Vec<ContentRow>,
    node_children: &mut Vec<ChildRow>,
    injected_hashes: &mut Vec<InjectedNode>,
    ctx: &ExtractCtx,
) -> [u8; 32] {
    let mut children: Vec<tree_sitter::Node> = Vec::new();
    let mut fields: Vec<Option<&'static str>> = Vec::new();
    let mut named_kind_counts = HashMap::<&str, usize>::new();
    {
        let mut cur = node.walk();
        if cur.goto_first_child() {
            loop {
                let ch = cur.node();
                if !ch.is_extra() {
                    if ch.is_named() {
                        *named_kind_counts.entry(ch.kind()).or_insert(0) += 1;
                    }
                    fields.push(cur.field_name());
                    children.push(ch);
                }
                if !cur.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    let mut child_hashes: Vec<[u8; 32]> = Vec::with_capacity(children.len());
    let mut kind_indices = HashMap::<&str, usize>::new();

    for child in &children {
        if child.is_named() {
            let kind = child.kind();
            let needs_suffix = named_kind_counts[kind] > 1;
            let name = if needs_suffix {
                let idx = kind_indices.entry(kind).or_insert(0);
                let n = format!("{kind}_{idx}");
                *idx += 1;
                n
            } else {
                kind.to_string()
            };
            let id = format!("{node_id}/{name}");

            refs.extend(extract_refs_resolved(
                child,
                content,
                &id,
                source_id,
                language,
                container_node_id,
                ctx.queries,
                ctx.bounds,
            ));

            let child_container_owned;
            let child_container = match language.canonical_kind(child.kind()) {
                Some("function") | Some("method") => {
                    child_container_owned = id.clone();
                    Some(child_container_owned.as_str())
                }
                _ => container_node_id,
            };
            let child_hash = ctx.deeper(|| {
                fold_injected_node(
                    content,
                    *child,
                    &id,
                    source_id,
                    language,
                    child_container,
                    seen,
                    refs,
                    node_contents,
                    node_children,
                    injected_hashes,
                    ctx,
                )
            });
            injected_hashes.push(InjectedNode {
                id,
                hash: child_hash,
                lang: language.name(),
                raw_kind: child.kind(),
            });
            child_hashes.push(child_hash);
        } else {
            let child_hash = ctx.deeper(|| {
                fold_injected_node(
                    content,
                    *child,
                    "",
                    source_id,
                    language,
                    container_node_id,
                    seen,
                    refs,
                    node_contents,
                    node_children,
                    injected_hashes,
                    ctx,
                )
            });
            child_hashes.push(child_hash);
        }
    }

    let canonical = hashed_kind(language, node);
    if children.is_empty() {
        let token = node.utf8_text(content).unwrap_or("");
        let h = hash_leaf(canonical, token);
        if seen.insert(h) {
            node_contents.push(ContentRow {
                node_hash: h,
                node_tag: NODE_TAG_LEAF,
                kind: canonical.to_string(),
                token: Some(token.to_string()),
                arity: 0,
            });
        }
        h
    } else {
        let h = hash_internal(canonical, &child_hashes);
        if seen.insert(h) {
            node_contents.push(ContentRow {
                node_hash: h,
                node_tag: NODE_TAG_INTERNAL,
                kind: canonical.to_string(),
                token: None,
                arity: child_hashes.len(),
            });
            for (ord, (ch, field)) in child_hashes.iter().zip(&fields).enumerate() {
                node_children.push(ChildRow {
                    parent_hash: h,
                    ordinal: ord,
                    child_hash: *ch,
                    field: field.map(|f| f.to_string()),
                });
            }
        }
        h
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// (The pre-v5 `collect_dirs` path builder is gone: directory rows are
// interned + upserted through `leyline_schema::ensure_dir_nodes`, memoized
// per file path in the insert loop's `dir_cache`.)

/// True when the directory name should be excluded from the parse walk.
/// Decoupled from `collect_files` so tests can assert membership without
/// constructing a temp-dir per case, and so future entries can be added
/// in one place. The list is conservative — only directories that are
/// *definitively* generated/cached/vendored, never legitimate sources.
///
/// At registry-repo scale (50k+ files) a single un-skipped vendored copy
/// or pyc cache can 10× the walk's file count.
pub(crate) fn is_bloat_dir(name: &str) -> bool {
    // Hidden directories: .git, .venv, .tox, .pytest_cache, .next, .cache, ...
    if name.starts_with('.') {
        return true;
    }
    matches!(
        name,
        "node_modules"
        | "vendor"
        | "target"
        // Python bytecode cache. Always generated; never legitimate source.
        | "__pycache__"
        // PEP 582 local-deps (rare but real, contains third-party packages).
        | "__pypackages__"
        // Python virtualenv (when not dot-prefixed). Common: `python -m venv venv`.
        | "venv"
    )
}

/// Recursively collect files. Skips gitignored entries (via the
/// `ignore` crate — see `crate::walk`) AND directories matched by
/// `is_bloat_dir`. See `tests::collect_files_skips_known_bloat_dirs`
/// for the skip-list pin and `tests::collect_files_respects_gitignore`
/// for the gitignore pin. The pass itself walks with
/// [`crate::walk::walk_tree`], which applies the same excludes.
#[cfg(test)]
fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    crate::walk::walk_into(dir, out)
}

mod tree_sync;
mod unbound;
pub(crate) use tree_sync::{disk_mode, link_bytes, store_blob};

#[cfg(test)]
mod tree_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// The parser panics on a file of this name.
    pub(super) const PANICS: &str = "panics_in_the_parser.go";

    /// ADR-0045 T3, ADR-0050 W3: a file that makes the parser panic is stored
    /// with a diagnostic and left out of the projection, and the pass goes on
    /// for the others.
    #[test]
    fn a_file_the_parser_panics_on_is_one_it_cannot_take() {
        let dir = TempDir::new().unwrap();
        let go = |name: &str| format!("package a\n\nfunc {name}() {{}}\n");
        std::fs::write(dir.path().join("a.go"), go("A")).unwrap();
        std::fs::write(dir.path().join(PANICS), go("P")).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        let result = parse_into_conn(&conn, dir.path(), None, None).unwrap();
        assert_eq!((result.parsed, result.errors), (1, 1));
        assert!(crate::tree::entry(&conn, PANICS).unwrap().is_some());
        let diagnostic = crate::tree::diagnostic(&conn, PANICS).unwrap().unwrap();
        assert!(!diagnostic.projected);
        assert!(diagnostic.message.contains("panicked"), "{diagnostic:?}");
        assert_eq!(crate::tree::diagnostic(&conn, "a.go").unwrap(), None);
    }

    /// A file nested deeper than the fold goes is stored with a diagnostic;
    /// one nested as deep as it goes is projected, on whichever thread asks.
    #[test]
    fn a_file_nested_too_deep_is_one_the_projection_cannot_take() {
        let nested = |levels: usize| "[".repeat(levels) + &"]".repeat(levels);
        // The root, an array a level, and the innermost one's brackets.
        let most = MAX_DEPTH - 1;
        let dir = TempDir::new().unwrap();
        for (name, levels) in [("most.json", most), ("one.json", most + 1)] {
            std::fs::write(dir.path().join(name), nested(levels)).unwrap();
        }
        std::fs::write(dir.path().join("many.json"), nested(1_000_000)).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        let result = parse_into_conn(&conn, dir.path(), None, None).unwrap();
        assert_eq!((result.parsed, result.errors), (1, 2));
        assert_eq!(crate::tree::diagnostic(&conn, "most.json").unwrap(), None);
        for name in ["one.json", "many.json"] {
            let diagnostic = crate::tree::diagnostic(&conn, name).unwrap().unwrap();
            assert!(!diagnostic.projected);
            assert!(diagnostic.message.contains("levels deep"), "{diagnostic:?}");
        }
        let refused = parse_to_ast_json(nested(most + 1).as_bytes(), TsLanguage::Json, "x.json");
        assert!(refused.unwrap_err().to_string().contains("levels deep"));
        parse_to_ast_json(nested(most).as_bytes(), TsLanguage::Json, "x.json").unwrap();
    }

    #[test]
    fn a_file_has_as_many_nodes_as_its_ordinals_name_and_no_more() {
        let most = leyline_schema::NID_ORDINAL_MASK as usize;
        check_ordinal_space("big.go", most).unwrap();
        let refused = check_ordinal_space("big.go", most + 1).unwrap_err();
        assert!(refused.to_string().contains("big.go"), "{refused:#}");
    }

    #[test]
    fn the_timing_line_names_files_skipped_by_size_only_when_there_are_some() {
        assert_eq!(skipped(0), "");
        assert_eq!(skipped(2), ", 2 skipped >8MB");
    }

    /// Σ (DET), ADR-0047 §5 `det_known_answer_vectors`, the `node_hash` slice
    /// (bead `ley-line-open-10d71a`): the private leaf and internal folds
    /// reproduce the `astNode` cases of
    /// `schema-spec/sigma/v1/test-vectors/constructions.json`, and each
    /// pinned address is `derive_key("leyline/ast-node/v3", preimage)` and
    /// not σ of any byte string a file could hold (merkle-ast-v3, ADR-0047
    /// M2, bead `ley-line-open-73add7`). The Go module checks the same cases
    /// (`task schema:go-sigma-vectors`).
    #[test]
    fn det_known_answer_vectors() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../ll-core/schema-spec/sigma/v1/test-vectors/constructions.json");
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let cases = v["astNode"].as_array().unwrap();
        assert!(!cases.is_empty());
        let unhex = |s: &serde_json::Value| hex::decode(s.as_str().unwrap()).unwrap();
        // The typed leaves, each derived from its own witness: the children
        // an internal case's typed witness is built from.
        let leaf_refs: Vec<leyline_core::Ref<AstNode>> = cases
            .iter()
            .filter(|c| c["tag"] == "leaf")
            .map(|c| {
                leyline_core::Ref::derive(AstNodeWitness::Leaf {
                    kind: c["kind"].as_str().unwrap(),
                    token: c["token"].as_str().unwrap(),
                })
            })
            .collect();
        for case in cases {
            let kind = case["kind"].as_str().unwrap();
            let (address, typed) = match case["tag"].as_str().unwrap() {
                "leaf" => {
                    let token = case["token"].as_str().unwrap();
                    (
                        hash_leaf(kind, token),
                        leyline_core::Ref::<AstNode>::derive(AstNodeWitness::Leaf { kind, token }),
                    )
                }
                "internal" => {
                    let children: Vec<[u8; 32]> = case["children"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|c| unhex(c).try_into().unwrap())
                        .collect();
                    let typed_children: Vec<leyline_core::Ref<AstNode>> = children
                        .iter()
                        .map(|c| {
                            *leaf_refs
                                .iter()
                                .find(|r| r.as_hash().as_bytes() == c)
                                .expect("internal cases fold pinned leaves")
                        })
                        .collect();
                    (
                        hash_internal(kind, &children),
                        leyline_core::Ref::derive(AstNodeWitness::Internal {
                            kind,
                            children: &typed_children,
                        }),
                    )
                }
                other => panic!("unknown tag {other}"),
            };
            assert_eq!(
                address.to_vec(),
                unhex(&case["address"]),
                "{}",
                case["name"]
            );
            assert_eq!(typed.as_hash().as_bytes(), &address, "{}", case["name"]);
            // The address is the keyed digest of the pinned encoding, under
            // the pinned context (merkle-ast-v3, ADR-0047 D-i) ...
            let preimage = unhex(&case["preimageHex"]);
            assert_eq!(case["context"].as_str(), Some(NODE_HASH_CONTEXT));
            assert_eq!(
                leyline_core::substrate::derive_key(NODE_HASH_CONTEXT, &preimage).as_bytes(),
                &address,
                "{}",
                case["name"]
            );
            // ... and no plain σ reaches it, with or without merkle-ast-v2's
            // in-band prefix: law (c), the `73add7` collision.
            let legacy = [b"llo/ast/v1\0".as_slice(), &preimage].concat();
            assert_ne!(preimage.as_slice().hash().as_bytes(), &address);
            assert_ne!(legacy.as_slice().hash().as_bytes(), &address);
        }
    }

    #[test]
    fn collect_files_skips_known_bloat_dirs() {
        // Scale-problem pin. The skip-list keeps registry-repo walks
        // bounded — a 50k-file Aports clone with a vendored copy of
        // any large dependency, or a Python repo with __pycache__
        // hierarchies under every package, would 10× the walk if any
        // entry slipped out of the skip-list. Pin every entry by
        // constructing a minimal repo with each bloat dir + a sibling
        // source file and asserting only the source file is collected.
        let td = TempDir::new().unwrap();
        let root = td.path();

        // The one file we expect to find.
        std::fs::write(root.join("source.go"), b"package m").unwrap();

        // Create one bloat dir per skip-list entry. The set must stay
        // in sync with `is_bloat_dir`; a refactor that drops one of
        // these names from the matcher fails this test loudly.
        let bloat_names = [
            ".git",
            ".cache",
            ".venv",         // dot-prefix
            ".pytest_cache", // dot-prefix
            "node_modules",
            "vendor",
            "target",
            "__pycache__",
            "__pypackages__",
            "venv",
        ];
        for bloat in bloat_names {
            let dir = root.join(bloat);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("inner.go"), b"package x").unwrap();
        }

        let mut found = Vec::new();
        collect_files(root, &mut found).unwrap();
        assert_eq!(
            found.len(),
            1,
            "only source.go should be collected, got {found:?}",
        );
        assert_eq!(
            found[0].file_name().and_then(|s| s.to_str()),
            Some("source.go"),
        );
    }

    #[test]
    fn is_bloat_dir_does_not_falsely_match_normal_names() {
        // Sister pin: legitimate source-bearing directory names must
        // not be caught by the bloat matcher. Pinning these explicitly
        // means a future "skip all uppercase dirs" or similar over-
        // aggressive rewrite would break here. Includes names that
        // *contain* bloat substrings (e.g. "node_modules_helper",
        // "venvironment") to catch a refactor that switched from
        // exact-match to substring-match.
        for name in [
            "src",
            "lib",
            "pkg",
            "internal",
            "cmd",
            "tests",
            "vendored_data",       // contains "vendor"
            "subtarget",           // contains "target"
            "venvironment",        // contains "venv"
            "node_modules_helper", // contains "node_modules"
            "__init__.py",         // begins with __ but is not __pycache__/__pypackages__
            "_internal",           // begins with _ but not __
            "build",               // intentionally NOT in skip-list (often source)
            "dist",                // intentionally NOT in skip-list (often source)
        ] {
            assert!(
                !is_bloat_dir(name),
                "is_bloat_dir(`{name}`) must be false, but matched",
            );
        }
    }

    /// Freshness must be a mutation identity, not a stat pair — the conclusion
    /// `ley-line-open-b82f56` reached for CDC and this path never adopted.
    /// A `touch` moves mtime while the bytes are identical, and the projection
    /// that results is byte-for-byte what is already stored, so reparsing it is
    /// pure waste (measured: 825ms on a 460-file tree). Bead
    /// `ley-line-open-8f37c4`.
    #[test]
    fn a_touched_but_byte_identical_file_is_not_reprojected() {
        let td = TempDir::new().unwrap();
        let root = td.path();
        std::fs::write(root.join("a.go"), b"package m\nfunc A() {}\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        let first = parse_into_conn(&conn, root, None, None).unwrap();
        assert_eq!(first.parsed, 1, "first parse must do the work");

        // Move mtime without touching a byte, and WITHOUT sleeping. A sleep
        // here would be a timing-dependent test — the exact shape the
        // `sleep_in_tests` smell rule exists to reject, and the shape that
        // produced this session's ETXTBSY flake. `File::set_times` states the
        // new mtime outright, so the test is deterministic and instant.
        let f = std::fs::File::options()
            .write(true)
            .open(root.join("a.go"))
            .unwrap();
        let moved = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        f.set_times(std::fs::FileTimes::new().set_modified(moved))
            .unwrap();
        drop(f);

        let second = parse_into_conn(&conn, root, None, None).unwrap();
        assert_eq!(
            second.parsed, 0,
            "identical content must not be reprojected merely because mtime moved"
        );
        assert_eq!(second.unchanged, 1, "it must be counted as unchanged");
    }

    /// A mount reports `nodes.size` straight into `getattr` (`fs/src/fuse.rs:52`)
    /// and `nodes.mtime` into all four timestamps. Both were unpopulated for file
    /// rows — every file stat'd as 0 bytes at the parse time — while the real
    /// values sat in `_file_index` (bead `ley-line-open-ca51fa`).
    #[test]
    fn a_file_row_carries_its_filesystem_size_and_mtime() {
        let td = TempDir::new().unwrap();
        let root = td.path();
        let body = b"package m\nfunc A() {}\n";
        std::fs::write(root.join("a.go"), body).unwrap();
        let want_mtime = std::fs::metadata(root.join("a.go"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;

        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, root, None, None).unwrap();

        // The file's own node is ordinal 0 of its file_id range.
        let (size, mtime): (i64, i64) = conn
            .query_row(
                "SELECT size, mtime FROM nodes WHERE nid > 0 AND (nid & 16777215) = 0",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();

        assert_eq!(
            size,
            body.len() as i64,
            "file row size must be the file's byte length, not 0 — a mount stats this"
        );
        assert_eq!(
            mtime, want_mtime,
            "file row mtime must be the filesystem mtime, not the parse time"
        );
    }

    #[test]
    fn a_failed_parse_leaves_the_connection_out_of_transaction() {
        // Publication-audit F2 (bead `ley-line-open-17c271`): parse_into_conn
        // runs on the daemon's long-lived writer connection. If the insert
        // phase bails between BEGIN and COMMIT, the connection must NOT be
        // left inside the open transaction — the daemon watcher survives the
        // error and loops, so a poisoned connection turns one bad parse into
        // "every later reparse fails at BEGIN until restart", with interim
        // writer-connection writes silently joining the zombie transaction.
        //
        // Failure injection: `_ast` uses plain INSERT (delete_file_rows
        // guarantees the range is clear on the honest path), so pre-seeding
        // a row at the nid the next parse will mint (file_id 2, ordinal 0)
        // makes the bulk flush fail with a PK conflict mid-transaction.
        let td = TempDir::new().unwrap();
        let root = td.path();
        std::fs::write(root.join("a.go"), b"package m\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, root, None, None).unwrap();

        // b.go will intern as file_id 2; ordinal 0 is its file node.
        conn.execute(
            "INSERT INTO _ast (nid, kind_id, start_byte, end_byte, start_row, start_col, end_row, end_col, content_id) \
             VALUES (?1, 1, 0, 0, 0, 0, 0, 0, NULL)",
            [leyline_schema::file_nid(FileId::from_raw(2), 0)],
        )
        .unwrap();
        std::fs::write(root.join("b.go"), b"package m\nfunc B() {}\n").unwrap();

        let err = parse_into_conn(&conn, root, None, None);
        assert!(err.is_err(), "the seeded PK conflict must surface as Err");
        assert!(
            conn.is_autocommit(),
            "a failed parse must roll its transaction back, not poison the \
             writer connection with an open transaction",
        );
        // The connection stays usable: a fresh transaction opens cleanly.
        conn.execute_batch("BEGIN; COMMIT;").expect(
            "the writer connection must accept a new transaction after a \
             failed parse",
        );
    }

    #[test]
    fn parse_into_conn_skips_oversized_files() {
        // Scale-guard pin. parse_into_conn must skip files larger than
        // MAX_PARSE_FILE_SIZE rather than reading them into memory. A
        // 100MB+ generated YAML in a registry repo would otherwise OOM
        // a worker or take many minutes producing nodes with no semantic
        // value. The skip is reflected in the returned `errors` count
        // (so callers' "did every file land?" check stays honest) and
        // logged via log::warn with the path.
        //
        // Construct a 9 MiB file (1 byte over the cap) alongside a
        // small one. The small file must parse, the big one must skip,
        // and the result MUST count exactly one error from the skip.
        let td = TempDir::new().unwrap();
        let root = td.path();

        // Small file — must parse.
        std::fs::write(root.join("small.go"), b"package m\n").unwrap();

        // Huge file — `MAX_PARSE_FILE_SIZE + 1` bytes of valid Go.
        // Padding with newlines keeps it valid Go (just a `package m\n`
        // followed by a million empty lines).
        let mut huge = Vec::with_capacity(MAX_PARSE_FILE_SIZE as usize + 1);
        huge.extend_from_slice(b"package m\n");
        huge.resize(MAX_PARSE_FILE_SIZE as usize + 1, b'\n');
        std::fs::write(root.join("huge.go"), &huge).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        let result = parse_into_conn(&conn, root, None, None).unwrap();

        assert_eq!(result.parsed, 1, "small.go must parse cleanly");
        assert_eq!(
            result.errors, 1,
            "huge.go must contribute exactly 1 error (skip-by-size)",
        );

        // Sanity: the small file's nodes are present, huge.go's are absent.
        let small_present: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM _source WHERE id = 'small.go'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(small_present, 1);
        let huge_present: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM _source WHERE id = 'huge.go'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(huge_present, 0, "huge.go must NOT have been indexed");
    }

    #[test]
    fn sweep_orphaned_dirs_runs_when_files_are_deleted_between_parses() {
        // Skeptic finding on bead `ley-line-open-cbbedf`: the sweep-skip
        // optimization in `parse_into_conn` only fires when `deleted == 0`,
        // which is the cold-parse path. The "deleted > 0" path was logically
        // correct but had no test exercising it — meaning a future refactor
        // could break the sweep-fires path and CI would stay green.
        //
        // This test pins the contract: parse a tree, delete one file's
        // parent dir, reparse, assert the orphan dir is gone from `nodes`.
        let td = TempDir::new().unwrap();
        let root = td.path();
        std::fs::create_dir_all(root.join("doomed")).unwrap();
        std::fs::write(root.join("doomed/a.go"), b"package m\n").unwrap();
        std::fs::write(root.join("keep.go"), b"package m\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        let _ = parse_into_conn(&conn, root, None, None).unwrap();

        // Confirm the dir row exists after the cold parse (v5: dirs are
        // negative nids; resolve the display path to find it).
        let doomed_nid = leyline_ts::schema::resolve_path(&conn, "doomed")
            .unwrap()
            .expect("doomed/ dir row must exist after cold parse");
        assert!(
            leyline_schema::nid_dir_id(doomed_nid).is_some(),
            "a directory resolves to a negative nid"
        );

        // Remove the file AND its parent dir from disk, then reparse.
        std::fs::remove_file(root.join("doomed/a.go")).unwrap();
        std::fs::remove_dir(root.join("doomed")).unwrap();
        let r2 = parse_into_conn(&conn, root, None, None).unwrap();
        assert!(r2.deleted >= 1, "incremental must observe ≥1 deletion");

        // The sweep-runs path must fire and remove the now-orphaned dir.
        let dir_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE nid = ?1",
                [doomed_nid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            dir_after, 0,
            "sweep_orphaned_dirs must remove the orphaned dir row when its only \
             child was deleted (deleted > 0 path of parse_into_conn)",
        );

        // Sanity: keep.go's file row survives.
        let keep_present: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM _source WHERE id = 'keep.go'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(keep_present, 1);
    }

    #[test]
    fn the_ordinal_layout_puts_injected_ids_after_the_ast_entries() {
        // projection-v5 lays a file's 24-bit ordinal space out in exactly one
        // order, and TWO sites depend on that layout agreeing: the `ensure!`
        // that refuses a file too big for the space, and the assignment that
        // gives each injected-subtree id its ordinal. If they disagreed, a
        // file could pass the bound check and then mint an ordinal outside
        // its own nid range — a silent cross-file nid collision.
        //
        // Pinned as exact values, not as a relation: the arithmetic is the
        // whole contract here.
        assert_eq!(
            injected_ordinal(3, 0),
            3,
            "the first injected id takes the ordinal right after the last AST entry",
        );
        assert_eq!(
            injected_ordinal(3, 2),
            5,
            "injected ids run in fold order from the AST count",
        );
        assert_eq!(
            ordinal_space_needed(3, 2),
            5,
            "the space a file needs is the ordinal just past its last injected id",
        );
        // A file with no injections needs exactly its AST count.
        assert_eq!(ordinal_space_needed(7, 0), 7);
        assert_eq!(injected_ordinal(0, 0), 0);
    }

    #[test]
    fn sibling_ord_counts_up_from_zero_in_source_order() {
        // `ord` is the stored sibling index that replaced pre-v5's
        // lexicographic `ORDER BY name` (which sorted `_10` before `_2`).
        // Its whole value is that consecutive siblings get 0, 1, 2 … in
        // SOURCE order, so a listing can recover the file's real shape.
        // Nothing observed the counter itself before this test.
        let td = TempDir::new().unwrap();
        let root = td.path();
        std::fs::write(
            root.join("m.go"),
            b"package m\n\nfunc A() {}\nfunc B() {}\nfunc C() {}\nfunc D() {}\n",
        )
        .unwrap();

        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, root, None, None).unwrap();

        // Every parent in the file's own nid space must hand its children a
        // dense 0..k-1 run. A counter that decremented (or failed to advance)
        // shows up here as negative or duplicated ords.
        let mut stmt = conn
            .prepare("SELECT parent_nid, ord FROM nodes WHERE nid > 0 AND parent_nid IS NOT NULL")
            .unwrap();
        let rows: Vec<(i64, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(!rows.is_empty(), "the fixture must produce parented nodes");

        let mut by_parent: std::collections::HashMap<i64, Vec<i64>> =
            std::collections::HashMap::new();
        for (parent, ord) in rows {
            by_parent.entry(parent).or_default().push(ord);
        }
        for (parent, mut ords) in by_parent {
            ords.sort_unstable();
            let expected: Vec<i64> = (0..ords.len() as i64).collect();
            assert_eq!(
                ords, expected,
                "parent {parent}'s children must carry ord 0..k-1 with no gaps, \
                 negatives or duplicates",
            );
        }
    }

    #[test]
    fn a_parse_that_deleted_nothing_skips_the_orphan_dir_sweep() {
        // Characterization of the cold-parse fast path (bead
        // `ley-line-open-cbbedf` Attack 3): when no file was deleted this
        // run, no dir node CAN have been orphaned by this run, so the
        // full-scan sweep is pure overhead — ~500ms on the 765-file mache
        // bench — and is skipped.
        //
        // The trade-off that buys is real and deliberate: a dir orphaned by
        // some EARLIER event the sweep never saw (a crash between COMMIT and
        // the sweep) is not reaped by a later clean pass. That residue is
        // display-only, and this test pins the skip so the optimization
        // cannot be quietly dropped — or quietly turned into an
        // every-parse full scan.
        let td = TempDir::new().unwrap();
        let root = td.path();
        std::fs::write(root.join("a.go"), b"package m\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        let r1 = parse_into_conn(&conn, root, None, None).unwrap();
        assert_eq!(r1.deleted, 0, "a cold parse deletes nothing");

        // Plant a childless dir row: exactly what a crash-interrupted sweep
        // would leave behind. `ensure_dir_nodes` interns the chain and writes
        // the dir presentation rows but mints no file node, so `ghost` has no
        // children the moment it exists.
        let orphan = leyline_schema::dir_nid(
            leyline_schema::ensure_dir_nodes(&conn, "ghost/x.go", 0).unwrap(),
        );
        let planted: i64 = conn
            .query_row("SELECT COUNT(*) FROM nodes WHERE nid = ?1", [orphan], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            planted, 1,
            "the orphan dir row must exist before the reparse"
        );

        // A second pass over the unchanged tree: nothing parsed, nothing
        // deleted — so the sweep must not run.
        let r2 = parse_into_conn(&conn, root, None, None).unwrap();
        assert_eq!(r2.deleted, 0, "the reparse must observe no deletions");
        let survived: i64 = conn
            .query_row("SELECT COUNT(*) FROM nodes WHERE nid = ?1", [orphan], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            survived, 1,
            "with nothing deleted the sweep is skipped, so a pre-existing \
             orphan dir survives — dropping the `deleted > 0` guard would turn \
             every parse into a full nodes scan",
        );
    }

    /// A file whose new bytes the parse cannot project leaves the projection
    /// as a deleted one does, and so does a directory it was alone in: what a
    /// cold parse of the same tree has.
    #[test]
    fn a_scoped_pass_sweeps_the_dir_of_a_file_it_can_no_longer_project() {
        let td = TempDir::new().unwrap();
        let root = td.path();
        std::fs::create_dir_all(root.join("a/deep")).unwrap();
        std::fs::write(root.join("a/deep/x.go"), b"package m\n").unwrap();
        std::fs::write(root.join("b.go"), b"package m\n").unwrap();
        let dirs = |conn: &Connection| -> Vec<String> {
            conn.prepare(
                "SELECT path FROM v_node_path WHERE nid IN \
                 (SELECT nid FROM nodes WHERE nid < -1) ORDER BY path",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, root, None, None).unwrap();
        assert_eq!(dirs(&conn), ["a", "a/deep"]);

        std::fs::write(root.join("a/deep/x.go"), b"package m\n\0\xff").unwrap();
        let scope = vec!["a/deep/x.go".to_string()];
        let r = parse_into_conn(&conn, root, None, Some(&scope)).unwrap();
        assert_eq!(r.errors, 1, "the bytes must not project");
        assert_eq!(r.deleted, 0, "the file is still in the store");

        let cold = Connection::open_in_memory().unwrap();
        parse_into_conn(&cold, root, None, None).unwrap();
        assert_eq!(dirs(&conn), dirs(&cold));
        assert!(dirs(&conn).is_empty());
    }

    #[test]
    fn a_scoped_deletion_sweeps_the_orphaned_dir_row() {
        // Publication-audit F4 (bead `ley-line-open-17c271`): the sweep was
        // gated on `scope.is_none()`, a rationale inherited from the pre-v5
        // sweep that walked `_file_index`. The v5 sweep is nodes-driven —
        // out-of-scope files keep their presentation rows, so their dirs
        // always have children and cannot be dropped by a scoped pass. The
        // stale gate meant a watcher-driven (scoped) deletion left a phantom
        // empty dir row that no later pass ever reaped.
        let td = TempDir::new().unwrap();
        let root = td.path();
        std::fs::create_dir_all(root.join("doomed")).unwrap();
        std::fs::create_dir_all(root.join("kept")).unwrap();
        std::fs::write(root.join("doomed/a.go"), b"package m\n").unwrap();
        std::fs::write(root.join("kept/b.go"), b"package m\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, root, None, None).unwrap();
        let doomed_nid = leyline_ts::schema::resolve_path(&conn, "doomed")
            .unwrap()
            .expect("doomed/ dir row must exist after cold parse");

        // Watcher-style event: the file vanishes, the pass is scoped to it.
        std::fs::remove_file(root.join("doomed/a.go")).unwrap();
        std::fs::remove_dir(root.join("doomed")).unwrap();
        let scope = vec!["doomed/a.go".to_string()];
        let r2 = parse_into_conn(&conn, root, None, Some(&scope)).unwrap();
        assert_eq!(r2.deleted, 1, "the scoped pass must observe the deletion");

        let dir_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE nid = ?1",
                [doomed_nid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            dir_after, 0,
            "a scoped deletion must sweep the now-empty dir row — the \
             nodes-driven sweep is safe under scope",
        );

        // The out-of-scope dir and its file survive untouched.
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE nid IN \
                 (SELECT nid FROM v_node_path WHERE path IN ('kept', 'kept/b.go'))",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 2, "out-of-scope rows must survive the scoped sweep");
    }

    /// `node_refs` and `node_defs` are flushed through `flush_batched_for`,
    /// which is the one flush path the macro does not generate. Nothing
    /// asserted that it actually wrote anything: replacing either body with
    /// `Ok(())` left every test passing while the symbol layer — the rows
    /// mache's find_definition / find_callers are built on — silently landed
    /// empty. Surfaced as two surviving mutants on bead
    /// `ley-line-open-e9f829` (cmd_parse.rs:545, :595).
    ///
    /// Asserts content, not just cardinality: a token that exists only in the
    /// def position and one that exists only in the ref position, so a flush
    /// that wrote the wrong buffer to the wrong table also fails.
    #[test]
    fn flush_batched_for_actually_writes_the_symbol_layer() {
        let td = TempDir::new().unwrap();
        let root = td.path();
        std::fs::write(
            root.join("sym.go"),
            b"package sym\n\nfunc Definiendum() {}\n\nfunc Caller() { Definiendum() }\n",
        )
        .unwrap();

        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, root, None, None).unwrap();

        let defs: i64 = conn
            .query_row("SELECT COUNT(*) FROM node_defs", [], |r| r.get(0))
            .unwrap();
        assert!(
            defs > 0,
            "node_defs is empty — DefBatch::flush_batched_for wrote nothing"
        );

        let refs: i64 = conn
            .query_row("SELECT COUNT(*) FROM node_refs", [], |r| r.get(0))
            .unwrap();
        assert!(
            refs > 0,
            "node_refs is empty — RefBatch::flush_batched_for wrote nothing"
        );

        // `Definiendum` is declared once and referenced once, so it must be
        // reachable through BOTH tables. Pins that each flush wrote its own
        // rows rather than one table receiving both buffers.
        let def_hit: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM node_defs WHERE token = 'Definiendum'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            def_hit > 0,
            "node_defs has rows but not the declared token — wrong buffer flushed"
        );

        let ref_hit: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM node_refs WHERE token = 'Definiendum'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            ref_hit > 0,
            "node_refs has rows but not the referenced token — wrong buffer flushed"
        );
    }

    /// `ParseResult.errors` is the only signal a caller gets that a file in
    /// the tree did not parse. Nothing asserted it, so dropping the increment
    /// reported a clean run over a corpus that partly failed — the shape of
    /// bug that makes an arena silently incomplete. Surviving mutant on bead
    /// `ley-line-open-e9f829` (cmd_parse.rs:1508, `errors += 1`).
    ///
    /// Uses the binary-file rejection (null byte inside the first 8 KiB) as
    /// the failure injector: it is the parse path's own documented error, so
    /// the test does not depend on a malformed-syntax heuristic that a
    /// future grammar bump could start accepting.
    #[test]
    fn parse_errors_are_counted_not_silently_swallowed() {
        let td = TempDir::new().unwrap();
        let root = td.path();
        // Parses cleanly.
        std::fs::write(root.join("ok.go"), b"package ok\n\nfunc Fine() {}\n").unwrap();
        // `.go` extension so it is selected for parsing, NUL byte so the
        // worker rejects it as binary.
        std::fs::write(root.join("bad.go"), b"package bad\n\x00\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        let result = parse_into_conn(&conn, root, None, None).unwrap();

        assert_eq!(
            result.errors, 1,
            "exactly one file is unparseable; errors must report it (got {})",
            result.errors
        );
        assert_eq!(
            result.parsed, 1,
            "the other file parses; parsed must report it (got {})",
            result.parsed
        );
    }

    /// The insert-phase profile breakdown is opt-in via `LEYLINE_PROFILE=1`.
    /// Checked as a pure predicate so no test mutates the process
    /// environment — same contract, and same reasoning, as the perf gates in
    /// `cold_parse_perf_regression.rs` (bead `ley-line-open-f07c20`), where a
    /// concurrent env write is what armed a release ceiling inside a debug
    /// build.
    #[test]
    fn insert_profile_arms_on_exactly_one() {
        assert!(insert_profile_enabled_from(Some("1")));
        assert!(!insert_profile_enabled_from(Some("0")));
        assert!(!insert_profile_enabled_from(Some("true")));
        assert!(!insert_profile_enabled_from(None));
    }

    /// The pipeline runs `to_parse.len().div_ceil(PARSE_CHUNK_FILES)` chunks.
    /// Pinned because the count is reported in the profile line and, more
    /// importantly, because an off-by-one here would either drop the tail
    /// chunk or run an empty one.
    #[test]
    fn chunk_count_covers_every_file_including_a_partial_tail() {
        assert_eq!(chunk_count_for(0), 0, "no files, no chunks");
        assert_eq!(chunk_count_for(1), 1);
        assert_eq!(
            chunk_count_for(PARSE_CHUNK_FILES),
            1,
            "an exactly-full chunk must not spill into a second, empty one"
        );
        assert_eq!(
            chunk_count_for(PARSE_CHUNK_FILES + 1),
            2,
            "one file past the boundary needs a tail chunk"
        );
        assert_eq!(chunk_count_for(PARSE_CHUNK_FILES * 3), 3);
    }

    /// `node_defs` / `node_refs` now carry their own span and grammar kind, so
    /// `query_definitions` reads them directly instead of LEFT JOINing `_ast`.
    /// That join was the reason the 3.15M-row `_ast` table had to be
    /// materialised eagerly to answer a 337k-row question
    /// (bead `ley-line-open-b4509b`).
    ///
    /// The contract is EQUIVALENCE, not merely "a span is present": every
    /// occurrence row must carry exactly what the old join would have yielded,
    /// including NULL where there is no `_ast` row. Injected nodes
    /// (`ley-line-open-c822a6`) are precisely that case — they have refs but no
    /// `_ast` row, so the LEFT JOIN produced NULLs and the denormalised columns
    /// must too, rather than inventing coordinates in the host file's space.
    #[test]
    fn occurrence_spans_equal_what_the_ast_join_would_have_returned() {
        let td = TempDir::new().unwrap();
        let root = td.path();
        // Plain Go: every ref/def locator has an `_ast` row.
        std::fs::write(
            root.join("plain.go"),
            b"package plain\n\nfunc Alpha() {}\n\nfunc Beta() { Alpha() }\n",
        )
        .unwrap();
        // SQL injected into a Go string literal: refs with NO `_ast` row.
        std::fs::write(
            root.join("inj.go"),
            b"package inj\n\nimport \"database/sql\"\n\nfunc Load(db *sql.DB) {\n\trows, _ := db.Query(\"SELECT id FROM users JOIN orgs ON orgs.id = users.org_id\")\n\t_ = rows\n}\n",
        )
        .unwrap();

        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, root, None, None).unwrap();

        // `IS NOT` is null-safe in SQLite, so this counts genuine divergence
        // including NULL-vs-value on either side.
        for table in ["node_defs", "node_refs"] {
            let sql = format!(
                "SELECT COUNT(*) FROM {table} o \
                 LEFT JOIN _ast a ON a.nid = o.nid \
                 LEFT JOIN kinds k ON k.kind_id = a.kind_id \
                 WHERE o.node_kind IS NOT k.raw_kind \
                    OR o.start_byte IS NOT a.start_byte OR o.end_byte IS NOT a.end_byte \
                    OR o.start_row IS NOT a.start_row OR o.start_col IS NOT a.start_col \
                    OR o.end_row IS NOT a.end_row OR o.end_col IS NOT a.end_col"
            );
            let diverged: i64 = conn.query_row(&sql, [], |r| r.get(0)).unwrap();
            assert_eq!(
                diverged, 0,
                "{table}: denormalised span must equal the `_ast` join result on every row"
            );
        }

        // The populated case must actually be exercised, or the equivalence
        // above is satisfied trivially by everything being NULL.
        let populated: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM node_defs WHERE start_byte IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            populated > 0,
            "the fixture must produce defs WITH spans, otherwise this test \
             passes on an empty projection"
        );

        // And the NULL case must be exercised too: injected refs have no `_ast`
        // row, and the count must agree exactly with the join's own view.
        let null_spans: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM node_refs WHERE start_byte IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let no_ast_row: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM node_refs r \
                 LEFT JOIN _ast a ON a.nid = r.nid \
                 WHERE a.nid IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            null_spans, no_ast_row,
            "a NULL span must mean exactly `no _ast row` — no more, no fewer"
        );
        assert!(
            null_spans > 0,
            "the injected-SQL fixture must produce refs with no `_ast` row, or \
             the NULL-preservation half of the contract is untested"
        );
    }

    /// `flush_in_batches` walks `i` forward one batch at a time and flushes a
    /// short tail. Nothing exercised that walk: every existing test flushes
    /// far fewer rows than one batch, so the loop body ran at most once and
    /// its arithmetic was unobserved. Mutating `i + batch` to `i - batch`, or
    /// `i += batch` to `i -= batch`, survived (bead `ley-line-open-17c271`).
    ///
    /// A silent failure here drops or duplicates rows at a batch boundary —
    /// the projection would be wrong only on corpora large enough to cross
    /// 3000 rows in a single table, which is every real one and no test one.
    ///
    /// Sized `BULK_BATCH_ROWS * 2 + 1` so the loop runs twice AND leaves a
    /// one-row tail, covering both the full-batch path and the partial one.
    #[test]
    fn flush_in_batches_lands_every_row_across_batch_boundaries() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (v INTEGER NOT NULL);")
            .unwrap();

        let n = BULK_BATCH_ROWS * 2 + 1;
        let mut rows: Vec<i64> = (0..n as i64).collect();
        flush_in_batches(&conn, &mut rows, "INSERT INTO t (v) VALUES ", 1, |chunk| {
            chunk
                .iter()
                .map(|r| r as &dyn rusqlite::ToSql)
                .collect::<Vec<_>>()
        })
        .unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count,
            n as i64,
            "every row must land: {n} pushed across {} batches plus a tail",
            n / BULK_BATCH_ROWS
        );

        // Content, not just cardinality — a boundary bug that re-flushes one
        // batch twice and skips another keeps the count and corrupts the data.
        let sum: i64 = conn
            .query_row("SELECT SUM(v) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            sum,
            (0..n as i64).sum::<i64>(),
            "the rows that landed must be the rows that were pushed, once each"
        );

        assert!(
            rows.is_empty(),
            "the buffer is cleared for reuse — the chunked pipeline flushes it \
             once per chunk and relies on it keeping its allocation"
        );
    }
    /// `rows_per_batch` is the only thing keeping a multi-row INSERT under
    /// SQLite's bound-parameter ceiling. Stubbing it to `1`, or flipping its
    /// division to a multiplication, left every test passing: a batch of 1 is
    /// merely slow, and an oversized batch only fails at RUNTIME on the widest
    /// table. Both survived as mutants on bead `ley-line-open-17c271`.
    ///
    /// The load-bearing assertion is the invariant, not any single value —
    /// that is what stays true when a column is added to any table.
    #[test]
    fn rows_per_batch_never_exceeds_the_bound_parameter_ceiling() {
        for cols in 1..=64usize {
            let rows = rows_per_batch(cols);
            assert!(
                rows >= 1,
                "a batch must carry at least one row (cols={cols})"
            );
            assert!(
                rows * cols <= SQLITE_MAX_BOUND_PARAMS,
                "cols={cols}: {rows} rows x {cols} cols = {} params, over the \
                 {SQLITE_MAX_BOUND_PARAMS} ceiling — this is the failure that \
                 took every parse down when `_ast` gained a column",
                rows * cols
            );
        }
    }

    /// The ceiling must BIND on wide tables and NOT cost anything on narrow
    /// ones. Without this, `rows_per_batch -> 1` satisfies the ceiling
    /// invariant above while destroying the batching the insert path exists
    /// for (`ley-line-open-cbbedf` measured un-batched inserts at ~10x).
    #[test]
    fn rows_per_batch_binds_only_where_the_ceiling_requires_it() {
        // 2 columns: 3000 x 2 = 6000 params, far under the cap — full batch.
        assert_eq!(
            rows_per_batch(2),
            BULK_BATCH_ROWS,
            "a narrow table must still get the full {BULK_BATCH_ROWS}-row batch"
        );
        // 11 columns (today's `_ast`): 3000 x 11 = 33000, over the cap, so the
        // batch must shrink to exactly the ceiling's quotient.
        assert_eq!(
            rows_per_batch(11),
            SQLITE_MAX_BOUND_PARAMS / 11,
            "a table wide enough to breach the cap must be clamped to the quotient"
        );
        assert!(
            rows_per_batch(11) < BULK_BATCH_ROWS,
            "11 columns MUST bind — if this stops holding, the constant moved \
             and the clamp is no longer exercised by any test"
        );
    }
    #[test]
    fn batched_inserts_preserve_record_content_not_just_row_count() {
        // Skeptic finding on bead `ley-line-open-cbbedf`: row-count parity
        // (which `parse_into_conn_skips_oversized_files` and friends cover)
        // is necessary but not sufficient — a chunk-boundary misalignment
        // in the multi-row VALUES batch could shift bound params between
        // rows, producing same-count-different-content output. This test
        // spot-checks that `_source` AND `_ast` rows for distinct files
        // survive the batched-insert path with their bound parameters
        // correctly aligned (no row-to-row leakage).
        let td = TempDir::new().unwrap();
        let root = td.path();
        // Two files so we exercise the multi-file batched path (single-row
        // batches would have hidden a chunk-boundary bug too).
        std::fs::write(root.join("a.go"), b"package alpha\n\nfunc Aaa() {}\n").unwrap();
        std::fs::write(root.join("b.go"), b"package beta\n\nfunc Bbb() {}\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, root, None, None).unwrap();

        // _source(id, language, path) — file-backed parse stores the
        // canonicalized absolute path (not the relative one), so we
        // query by filename suffix rather than equality. Pin: each
        // file has exactly one row with language='go'.
        let a_row: (String, String) = conn
            .query_row(
                "SELECT id, language FROM _source WHERE path LIKE '%/a.go'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let b_row: (String, String) = conn
            .query_row(
                "SELECT id, language FROM _source WHERE path LIKE '%/b.go'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (a_source_id, a_lang) = a_row;
        let (b_source_id, b_lang) = b_row;
        assert_eq!(a_lang, "go", "_source.language for a.go must be 'go'");
        assert_eq!(b_lang, "go", "_source.language for b.go must be 'go'");
        assert_ne!(
            a_source_id, b_source_id,
            "distinct files must have distinct _source.id",
        );

        // _ast(nid, kind_id, ...) — pin: exactly one function_declaration
        // per file (the nid range IS the file linkage). If batched VALUES
        // misaligned nids across rows, the count for one file would be 0
        // and the other would be doubled.
        let fn_count_for = |rel: &str| -> i64 {
            let (lo, hi) = leyline_ts::schema::file_nid_range(
                leyline_ts::schema::lookup_file_id(&conn, rel)
                    .unwrap()
                    .unwrap(),
            );
            conn.query_row(
                "SELECT COUNT(*) FROM _ast a JOIN kinds k ON k.kind_id = a.kind_id \
                 WHERE k.raw_kind = 'function_declaration' AND a.nid BETWEEN ?1 AND ?2",
                rusqlite::params![lo, hi],
                |r| r.get(0),
            )
            .unwrap()
        };
        let a_fn_count: i64 = fn_count_for(&a_source_id);
        let b_fn_count: i64 = fn_count_for(&b_source_id);
        assert_eq!(
            a_fn_count, 1,
            "a.go must contribute exactly 1 function_declaration via batched insert",
        );
        assert_eq!(
            b_fn_count, 1,
            "b.go must contribute exactly 1 function_declaration via batched insert",
        );
    }

    /// The projection version is stamped on every parse AND the literal is
    /// pinned. Bead `ley-line-open-cbd3c9` records that v3/v4 both shipped
    /// as blind bumps (no test named the string, so two in-flight changes
    /// once claimed the same number). This is the non-blind pin: bumping
    /// the constant without meaning it fails here; meaning it, you update
    /// this literal in the same diff that documents the new shape in
    /// `daemon/version.rs`.
    #[test]
    fn projection_schema_version_is_stamped_and_pinned() {
        assert_eq!(
            crate::daemon::version::PROJECTION_SCHEMA_VERSION,
            "projection-v13",
            "the projection version literal is pinned — see version.rs docs \
             before changing it",
        );

        let td = TempDir::new().unwrap();
        std::fs::write(td.path().join("v.go"), b"package v\n").unwrap();
        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, td.path(), Some("go"), None).unwrap();
        assert_eq!(
            get_meta(&conn, "projection_schema_version")
                .unwrap()
                .as_deref(),
            Some("projection-v13"),
            "every parse must stamp _meta.projection_schema_version",
        );
    }

    /// projection-v13 (bead `ley-line-open-aa1634`): an arena that still
    /// carries the v12 label is refused at open — it has no comment
    /// occurrences, and a reader of it relies on the v12 invariants (every
    /// `_ast` child has a `node_edge`; `nid` order is document order) that
    /// v13 breaks. v11 (merkle-ast-v2 addresses and `lang`/`raw_kind` on
    /// `node_content`, ADR-0047 M2), v10 (a parser-qualified `treeRoot` in
    /// `derived_from`, ADR-0047 M1) and v9 (a `node_hash` column where this
    /// writer inserts `content_id`) are refused the same way.
    #[test]
    fn projection_v9_to_v12_arenas_are_refused_at_open() {
        for old in [
            "projection-v9",
            "projection-v10",
            "projection-v11",
            "projection-v12",
        ] {
            let td = TempDir::new().unwrap();
            std::fs::write(td.path().join("v.go"), b"package v\n").unwrap();
            let conn = Connection::open_in_memory().unwrap();
            parse_into_conn(&conn, td.path(), Some("go"), None).unwrap();
            set_meta(&conn, "projection_schema_version", old).unwrap();
            let err = parse_into_conn(&conn, td.path(), Some("go"), None)
                .expect_err("an older projection arena must be refused");
            let msg = format!("{err:#}");
            assert!(
                msg.contains(old) && msg.contains("projection-v13"),
                "the refusal must name both versions; got: {msg}",
            );
        }
    }

    /// One `node_child` edge: parent hash, ordinal, child hash, field name.
    type EdgeRow = (Vec<u8>, i64, Vec<u8>, Option<String>);

    /// The `node_child` edge set of each subtree, rendered by hash.
    fn edges_by_hash(conn: &Connection) -> Vec<EdgeRow> {
        let mut stmt = conn
            .prepare(
                "SELECT parent_hash, ordinal, child_hash, field FROM node_child \
                 ORDER BY parent_hash, ordinal",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// projection-v9: a second pass over an arena that already holds content
    /// resolves stored subtrees to their existing `content_id` instead of
    /// minting a duplicate, so an incremental reparse of an edited file leaves
    /// the same edge set (by hash) a cold parse of the edited tree holds.
    /// Falsifier: skipping the stored-id lookup, which makes the new
    /// `node_content` INSERT collide on `node_hash` and fail the pass, or
    /// re-minting ids, which orphans edges.
    #[test]
    fn an_incremental_pass_reuses_stored_content_ids() {
        let td = TempDir::new().unwrap();
        let a = "package v\n\nfunc A(x int) int {\n\treturn x + 1\n}\n";
        let b = "package v\n\nfunc B(x int) int {\n\treturn x + 1\n}\n\nfunc C() {}\n";
        std::fs::write(td.path().join("a.go"), a).unwrap();
        std::fs::write(td.path().join("b.go"), b).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, td.path(), Some("go"), None).unwrap();
        let before: i64 = conn
            .query_row("SELECT count(*) FROM node_content", [], |r| r.get(0))
            .unwrap();

        // Edit a.go so it shares subtrees with b.go and adds a new one.
        let a2 = "package v\n\nfunc A(x int) int {\n\treturn x + 2\n}\n\nfunc C() {}\n";
        std::fs::write(td.path().join("a.go"), a2).unwrap();
        let mtime = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(td.path().join("a.go"))
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        parse_into_conn(&conn, td.path(), Some("go"), None).unwrap();
        let after: i64 = conn
            .query_row("SELECT count(*) FROM node_content", [], |r| r.get(0))
            .unwrap();
        assert!(after > before, "the edit adds new subtrees");

        let cold_dir = TempDir::new().unwrap();
        std::fs::write(cold_dir.path().join("a.go"), a2).unwrap();
        std::fs::write(cold_dir.path().join("b.go"), b).unwrap();
        let cold = Connection::open_in_memory().unwrap();
        parse_into_conn(&cold, cold_dir.path(), Some("go"), None).unwrap();

        // Content-addressed stores keep replaced subtrees, so the incremental
        // arena holds a superset; every cold edge must be present, with the
        // same field, and every stored edge must render by hash.
        let inc = edges_by_hash(&conn);
        for e in edges_by_hash(&cold) {
            assert!(
                inc.contains(&e),
                "edge {e:?} missing after the incremental pass"
            );
        }
        let stored: i64 = conn
            .query_row("SELECT count(*) FROM node_edge", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            stored as usize,
            inc.len(),
            "every node_edge row resolves through the view"
        );
    }

    /// A pre-v5 arena is refused at open with an actionable message, not
    /// migrated and not silently clobbered.
    #[test]
    fn a_pre_v5_arena_is_refused_at_open() {
        let td = TempDir::new().unwrap();
        std::fs::write(td.path().join("v.go"), b"package v\n").unwrap();
        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, td.path(), Some("go"), None).unwrap();
        // Forge a v4 stamp on an otherwise-live arena.
        set_meta(&conn, "projection_schema_version", "projection-v4").unwrap();
        let err = parse_into_conn(&conn, td.path(), Some("go"), None)
            .expect_err("a projection-v4 arena must be refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("projection-v4") && msg.contains("projection-v13"),
            "the refusal must name both versions; got: {msg}",
        );
        assert!(
            msg.contains("reparse"),
            "the refusal must tell the operator the remedy; got: {msg}",
        );
    }

    /// Seam-audit COMMENT-1 closing test: an arena from BEFORE the
    /// `projection_schema_version` key existed carries no label at all —
    /// the label check alone waves it through and the parse then dies on
    /// "no column named nid" AFTER mutating the arena. The shape probe
    /// must refuse it up front.
    #[test]
    fn a_pre_versioning_legacy_arena_is_refused_at_open() {
        let td = TempDir::new().unwrap();
        std::fs::write(td.path().join("v.go"), b"package v\n").unwrap();
        let conn = Connection::open_in_memory().unwrap();
        // A minimal legacy-shaped arena: old TEXT-keyed nodes, the file
        // registry the probe keys on (_source), and NO version key anywhere.
        conn.execute_batch(
            "CREATE TABLE nodes (id TEXT PRIMARY KEY, name TEXT, kind INTEGER, \
                                 size INTEGER, mtime INTEGER, record TEXT);
             CREATE TABLE _source (id TEXT PRIMARY KEY, language TEXT, path TEXT);",
        )
        .unwrap();
        let err = parse_into_conn(&conn, td.path(), Some("go"), None)
            .expect_err("a label-less legacy arena must be refused by the shape probe");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("no `nid` column") && msg.contains("reparse"),
            "the refusal must name the shape mismatch and the remedy; got: {msg}",
        );
    }

    #[test]
    fn collect_files_descends_into_normal_dirs() {
        // Sister pin: normal directories ARE descended. Pin so a
        // refactor over-aggressively pruning (e.g. skip every dir
        // starting with a letter) wouldn't silently miss source.
        let td = TempDir::new().unwrap();
        let root = td.path();
        let pkg = root.join("pkg");
        std::fs::create_dir(&pkg).unwrap();
        let nested = pkg.join("util");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("helper.go"), b"package u").unwrap();

        let mut found = Vec::new();
        collect_files(root, &mut found).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with("pkg/util/helper.go"));
    }

    #[test]
    fn collect_files_respects_gitignore() {
        // Bead ley-line-open-25685d: a `.gitignore` at the tree root
        // must exclude matching paths from the ingest walk. Without
        // this, users with big ignored `data/` / model-checkpoint dirs
        // get them indexed (blows up DB size + adds smell-rule noise)
        // and downstream consumers (mache) have to git-archive the
        // tracked tree before feeding it to LLO.
        let td = TempDir::new().unwrap();
        let root = td.path();

        std::fs::write(root.join("source.go"), b"package m").unwrap();
        std::fs::write(root.join(".gitignore"), b"data/\nbig.bin\n").unwrap();

        let data = root.join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("checkpoint.bin"), b"\x00\x01\x02").unwrap();
        std::fs::write(root.join("big.bin"), b"\x00").unwrap();

        let mut found = Vec::new();
        collect_files(root, &mut found).unwrap();

        let names: Vec<String> = found
            .iter()
            .filter_map(|p| p.file_name().and_then(|s| s.to_str().map(str::to_owned)))
            .collect();
        assert!(
            names.contains(&"source.go".to_string()),
            "source.go must be collected: {names:?}",
        );
        assert!(
            !names.contains(&"checkpoint.bin".to_string()),
            "data/checkpoint.bin is gitignored; must NOT be collected: {names:?}",
        );
        assert!(
            !names.contains(&"big.bin".to_string()),
            "big.bin is gitignored; must NOT be collected: {names:?}",
        );
    }

    #[test]
    fn collect_files_gitignore_works_without_a_git_repo() {
        // The walker uses `require_git(false)` so a `.gitignore` in a
        // plain directory (test fixture, extracted tarball) is honored
        // even without a `.git` directory present. Pin so a future
        // refactor that flips this back to `require_git(true)` fails
        // loudly instead of silently regressing consumers.
        let td = TempDir::new().unwrap();
        let root = td.path();
        assert!(
            !root.join(".git").exists(),
            "test precondition: temp dir is not a git repo",
        );

        std::fs::write(root.join("keep.go"), b"package k").unwrap();
        std::fs::write(root.join(".gitignore"), b"skip.go\n").unwrap();
        std::fs::write(root.join("skip.go"), b"package s").unwrap();

        let mut found = Vec::new();
        collect_files(root, &mut found).unwrap();

        let names: Vec<String> = found
            .iter()
            .filter_map(|p| p.file_name().and_then(|s| s.to_str().map(str::to_owned)))
            .collect();
        assert!(names.contains(&"keep.go".to_string()), "{names:?}");
        assert!(!names.contains(&"skip.go".to_string()), "{names:?}");
    }

    /// T8.3: file-backed parse emits both `${db}.ast.capnp` and
    /// `${db}.source.capnp` snapshots alongside the `.db`. The capnp
    /// records' fields agree with the SQL rows. Pin: SQL-row count ==
    /// capnp-message count for both tables.
    #[test]
    fn parse_into_conn_dual_writes_capnp_snapshots() {
        use leyline_schema_capnp::ast_capnp::ast_node;
        use leyline_schema_capnp::source_capnp::source_file;
        let td = TempDir::new().unwrap();
        let src = td.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("main.go"), b"package m\n\nfunc Foo() {}\n").unwrap();

        let db_path = td.path().join("out.db");
        let conn = Connection::open(&db_path).unwrap();
        let r = parse_into_conn(&conn, &src, None, None).unwrap();
        assert_eq!(r.parsed, 1, "fixture file must parse");

        let ast_log = with_extension(&db_path, "ast.capnp");
        let source_log = with_extension(&db_path, "source.capnp");
        assert!(ast_log.exists(), "T8.3: ast.capnp snapshot must exist");
        assert!(
            source_log.exists(),
            "T8.3: source.capnp snapshot must exist"
        );

        // Read SourceFile snapshot — should have one record matching
        // the fixture file. Iterate to EOF (capnp messages back-to-
        // back, same convention as binding.capnp).
        let mut bytes: &[u8] = &std::fs::read(&source_log).unwrap();
        let mut sf_count = 0;
        let mut saw_main_go = false;
        while !bytes.is_empty() {
            let msg =
                capnp::serialize::read_message(&mut bytes, capnp::message::ReaderOptions::new())
                    .unwrap();
            let sf: source_file::Reader = msg.get_root().unwrap();
            sf_count += 1;
            if sf.get_id().unwrap().to_str().unwrap() == "main.go" {
                saw_main_go = true;
                assert_eq!(sf.get_language().unwrap().to_str().unwrap(), "go");
                assert!(
                    sf.get_canonical_path()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .ends_with("/main.go"),
                    "canonicalPath must point to the actual file",
                );
            }
        }
        assert_eq!(sf_count, 1);
        assert!(saw_main_go, "main.go SourceFile record must be present");

        // Parity: SQL `_source` row count == capnp message count.
        let sql_source_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM _source", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            sql_source_count, sf_count,
            "T8.3 parity: SQL _source rows == capnp SourceFile messages",
        );

        // AST snapshot: count messages, parity-check against SQL.
        let mut bytes: &[u8] = &std::fs::read(&ast_log).unwrap();
        let mut ast_count = 0;
        let mut saw_function_kind = false;
        while !bytes.is_empty() {
            let msg =
                capnp::serialize::read_message(&mut bytes, capnp::message::ReaderOptions::new())
                    .unwrap();
            let node: ast_node::Reader = msg.get_root().unwrap();
            ast_count += 1;
            if node.get_node_kind().unwrap().to_str().unwrap() == "function_declaration" {
                saw_function_kind = true;
            }
        }
        let sql_ast_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM _ast", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            sql_ast_count, ast_count,
            "T8.3 parity: SQL _ast rows == capnp AstNode messages",
        );
        assert!(
            saw_function_kind,
            "fixture's `func Foo()` must show up as a function_declaration AstNode",
        );
    }

    /// T8.5: parse twice; head.capnp chains correctly:
    /// - run 1: parentHash == [0;32] (sentinel), generation == 1, rootHash != 0
    /// - run 2: parentHash == run1.rootHash, generation == 2
    ///
    /// And rootHash equals BLAKE3 of the segment files in canonical order.
    /// S1 end-to-end: with a signing key configured, the head written to disk
    /// carries a signature that verifies against the canonical head digest.
    /// Without this test, "the head is signed" is a claim, not a fact.
    /// One single-segment capnp stream record: `[u32 segcount-1][u32 words][payload]`.
    fn capnp_record(payload: &[u8]) -> Vec<u8> {
        assert!(
            payload.len().is_multiple_of(8),
            "capnp segments are word-aligned"
        );
        let mut out = 0u32.to_le_bytes().to_vec();
        out.extend_from_slice(&((payload.len() / 8) as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// `rootHash` must commit to WHERE the segment boundaries fall, not just to
    /// the concatenated bytes.
    ///
    /// Today it does not: `hash_segment_files` feeds all three files into one
    /// running BLAKE3, so two runs that divide identical bytes differently share
    /// a root. `segmentBytes` only records the TOTAL, so it detects a torn write
    /// and not a re-division.
    ///
    /// Bead `ley-line-open-b64505`; ADR-0032 D2 — an address must commit to its
    /// decomposition, not merely to its parts' concatenation.
    #[test]
    fn segment_root_commits_to_segment_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let x = capnp_record(b"XXXXXXXX");
        let y = capnp_record(b"YYYYYYYY");

        // A: both records live in `source`; no `ast` segment at all.
        let db_a = dir.path().join("a.db");
        let mut both = x.clone();
        both.extend_from_slice(&y);
        std::fs::write(with_extension(&db_a, "source.capnp"), &both).unwrap();

        // B: the same two records, split across `source` and `ast`.
        let db_b = dir.path().join("b.db");
        std::fs::write(with_extension(&db_b, "source.capnp"), &x).unwrap();
        std::fs::write(with_extension(&db_b, "ast.capnp"), &y).unwrap();

        let (root_a, bytes_a) = hash_segment_files(&db_a).unwrap();
        let (root_b, bytes_b) = hash_segment_files(&db_b).unwrap();

        assert_eq!(
            bytes_a, bytes_b,
            "precondition: both runs carry identical canonical bytes"
        );
        assert_ne!(
            root_a, root_b,
            "distinct segment divisions of identical bytes MUST NOT share a root"
        );
    }

    /// An absent segment and a present-but-empty one are different worlds and
    /// must not collide. Today both contribute nothing to the running hash.
    #[test]
    fn segment_root_distinguishes_absent_from_empty() {
        let dir = tempfile::tempdir().unwrap();
        let x = capnp_record(b"XXXXXXXX");

        let db_absent = dir.path().join("absent.db");
        std::fs::write(with_extension(&db_absent, "source.capnp"), &x).unwrap();

        let db_empty = dir.path().join("empty.db");
        std::fs::write(with_extension(&db_empty, "source.capnp"), &x).unwrap();
        std::fs::write(with_extension(&db_empty, "ast.capnp"), b"").unwrap();

        let (root_absent, _) = hash_segment_files(&db_absent).unwrap();
        let (root_empty, _) = hash_segment_files(&db_empty).unwrap();

        assert_ne!(
            root_absent, root_empty,
            "\"no ast segment\" and \"an empty ast segment\" must be distinguishable"
        );
    }

    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn head_is_signed_and_verifies_when_key_configured() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("signed.db");
        std::fs::write(&db, b"").unwrap();

        let seed = [3u8; 32];
        let hex: String = seed.iter().map(|b| format!("{b:02x}")).collect();
        // SAFETY: edition-2024 env mutation, serialized against every other
        // test that touches the head signing/trust vars by the `serial` label.
        unsafe { std::env::set_var("LEYLINE_HEAD_SIGNING_KEY", &hex) };
        let wrote = write_head_for_path(&db, 0, TEST_STORE_ROOT, TEST_PARSER_ID);
        unsafe { std::env::remove_var("LEYLINE_HEAD_SIGNING_KEY") };
        wrote.expect("write signed head");

        let bytes = std::fs::read(with_extension(&db, "head.capnp")).unwrap();
        let msg = capnp::serialize::read_message(&mut &bytes[..], Default::default()).unwrap();
        let h: leyline_schema_capnp::head_capnp::head::Reader = msg.get_root().unwrap();

        let sig_bytes = h.get_signature().unwrap();
        assert_eq!(sig_bytes.len(), 64, "head must carry an Ed25519 signature");
        // signerKid is the ADR-012 canonical kid: 32 lowercase-hex chars, and
        // byte-identical to `canonical_kid` of the signing key.
        let kid = h.get_signer_kid().unwrap();
        assert!(
            leyline_sign::kid::is_canonical_kid_shape(kid),
            "head kid must be canonical shape, got {:?}",
            std::str::from_utf8(kid)
        );
        let expected_kid = leyline_sign::kid::canonical_kid(
            &leyline_sign::root_signer::Ed25519RootSigner::from_seed(&seed).verifying_key(),
        );
        assert_eq!(
            kid,
            expected_kid.as_bytes(),
            "head kid must equal canonical_kid(signing key)"
        );

        // Re-derive the digest the way a verifier would, from the head itself:
        // the whole v3 claim, storeRoot and parserId included.
        let claim = crate::head_claim::claim_of(h)
            .unwrap()
            .expect("a signed head carries a claim");
        assert_eq!(
            claim,
            leyline_core::HeadClaim::new(
                1,
                leyline_core::Hash::from_bytes(
                    h.get_root_hash().unwrap().get_bytes().unwrap()[..]
                        .try_into()
                        .unwrap()
                ),
                leyline_core::Hash::ZERO,
                None,
                TEST_STORE_ROOT,
                TEST_PARSER_ID,
            )
            .unwrap(),
            "the signed claim carries the stamped storeRoot and parserId"
        );
        let digest = leyline_core::head_digest(&claim);

        let sig = ed25519_dalek::Signature::from_bytes(sig_bytes.try_into().unwrap());
        let signer = leyline_sign::root_signer::Ed25519RootSigner::from_seed(&seed);
        assert!(
            <leyline_sign::root_signer::Ed25519RootSigner as leyline_core::RootSigner>::verify(
                digest,
                &sig,
                &signer.verifying_key()
            ),
            "the written head signature must verify against the canonical digest"
        );
    }

    /// Rewrite the head on disk: copy every field, signature included, then
    /// let `tamper` overwrite some of them. The signature is kept, so a
    /// verifying reader must refuse any field the signature covers.
    fn rewrite_head(
        head_path: &Path,
        tamper: impl FnOnce(&mut leyline_schema_capnp::head_capnp::head::Builder),
    ) {
        use leyline_schema_capnp::head_capnp::head;
        let bytes = std::fs::read(head_path).unwrap();
        let msg = capnp::serialize::read_message(&mut &bytes[..], Default::default()).unwrap();
        let old: head::Reader = msg.get_root().unwrap();

        let mut out = capnp::message::Builder::new_default();
        {
            let mut h = out.init_root::<head::Builder>();
            h.set_generation(old.get_generation());
            h.set_segment_bytes(old.get_segment_bytes());
            h.set_unbound_facts(old.get_unbound_facts());
            h.set_signature(old.get_signature().unwrap());
            h.set_signer_kid(old.get_signer_kid().unwrap());
            h.reborrow()
                .init_root_hash()
                .set_bytes(old.get_root_hash().unwrap().get_bytes().unwrap());
            h.reborrow()
                .init_parent_hash()
                .set_bytes(old.get_parent_hash().unwrap().get_bytes().unwrap());
            h.reborrow()
                .init_store_root()
                .set_bytes(old.get_store_root().unwrap().get_bytes().unwrap());
            h.reborrow()
                .init_parser_id()
                .set_bytes(old.get_parser_id().unwrap().get_bytes().unwrap());
            if old.has_parent_digest() {
                h.reborrow()
                    .init_parent_digest()
                    .set_bytes(old.get_parent_digest().unwrap().get_bytes().unwrap());
            }
            tamper(&mut h);
        }
        let mut buf = Vec::new();
        capnp::serialize::write_message(&mut buf, &out).unwrap();
        std::fs::write(head_path, buf).unwrap();
    }

    /// Bump `generation` while keeping the original signature — the cheapest
    /// real tamper.
    fn tamper_head_generation(head_path: &Path) {
        rewrite_head(head_path, |h| {
            let g = h.reborrow_as_reader().get_generation();
            h.set_generation(g + 1);
        });
    }

    /// Stamped identities for heads the signing tests write: a v3 claim needs
    /// both, and neither may be the unstamped ZERO.
    const TEST_STORE_ROOT: leyline_core::Hash = leyline_core::Hash::from_bytes([0x11; 32]);
    const TEST_PARSER_ID: leyline_core::Hash = leyline_core::Hash::from_bytes([0x22; 32]);

    /// Write a head signed by `seed` and return `(head path, trusted pk hex)`.
    fn write_signed_test_head(db: &Path, seed: [u8; 32]) -> (std::path::PathBuf, String) {
        std::fs::write(db, b"").unwrap();
        let sk_hex: String = seed.iter().map(|b| format!("{b:02x}")).collect();
        let pk_hex: String = leyline_sign::root_signer::Ed25519RootSigner::from_seed(&seed)
            .verifying_key()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        // SAFETY: callers hold the `env_leyline_head_keys` serial label.
        unsafe { std::env::set_var("LEYLINE_HEAD_SIGNING_KEY", &sk_hex) };
        let wrote = write_head_for_path(db, 0, TEST_STORE_ROOT, TEST_PARSER_ID);
        unsafe { std::env::remove_var("LEYLINE_HEAD_SIGNING_KEY") };
        wrote.expect("write signed head");
        (with_extension(db, "head.capnp"), pk_hex)
    }

    /// A head policy trusting `pk_hex`, passed explicitly rather than through
    /// the process environment, so no concurrent test sees it.
    fn trusting(pk_hex: &str) -> crate::head_claim::HeadPolicy {
        crate::head_claim::HeadPolicy {
            trusted: vec![leyline_sign::root_signer::verifying_key_from_hex(pk_hex).unwrap()],
            require_signature: false,
        }
    }

    /// Read the head as chain state with `pk_hex` trusted.
    fn read_head_trusting(
        head_path: &Path,
        pk_hex: &str,
    ) -> Result<([u8; 32], u64, Option<leyline_core::Hash>)> {
        read_head_for_chain(head_path, &trusting(pk_hex))
    }

    /// Bead b68fa6 (ADR-0047 D-ii: storeRoot is the root signatures cite): a
    /// signed head whose storeRoot was rewritten after signing is refused.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn read_head_rejects_a_rewritten_store_root_when_trust_set_configured() {
        let dir = tempfile::tempdir().unwrap();
        let (head_path, pk_hex) = write_signed_test_head(&dir.path().join("t.db"), [5u8; 32]);
        assert!(read_head_trusting(&head_path, &pk_hex).is_ok());
        rewrite_head(&head_path, |h| {
            h.reborrow().init_store_root().set_bytes(&[0x33; 32]);
        });
        let got = read_head_trusting(&head_path, &pk_hex);
        assert!(
            got.is_err(),
            "a rewritten storeRoot must be refused, got {got:?}"
        );
    }

    /// Bead b68fa6: the same tree under another derivation is another claim,
    /// so a rewritten parserId is refused.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn read_head_rejects_a_rewritten_parser_id_when_trust_set_configured() {
        let dir = tempfile::tempdir().unwrap();
        let (head_path, pk_hex) = write_signed_test_head(&dir.path().join("p.db"), [5u8; 32]);
        assert!(read_head_trusting(&head_path, &pk_hex).is_ok());
        rewrite_head(&head_path, |h| {
            h.reborrow().init_parser_id().set_bytes(&[0x44; 32]);
        });
        let got = read_head_trusting(&head_path, &pk_hex);
        assert!(
            got.is_err(),
            "a rewritten parserId must be refused, got {got:?}"
        );
    }

    /// Bead b68fa6 (identity review N1): each head names the previous head's
    /// claim digest, and that link is signed. The first head has none; the
    /// second carries the first's digest; rewriting it is refused.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn a_signed_head_binds_the_previous_heads_claim_digest() {
        use leyline_schema_capnp::head_capnp::head;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("chain.db");
        let read = |p: &Path| -> (Option<leyline_core::Hash>, Option<leyline_core::Hash>) {
            let bytes = std::fs::read(p).unwrap();
            let msg = capnp::serialize::read_message(&mut &bytes[..], Default::default()).unwrap();
            let h: head::Reader = msg.get_root().unwrap();
            let stamped = h.has_parent_digest().then(|| {
                leyline_core::Hash::from_bytes(
                    h.get_parent_digest().unwrap().get_bytes().unwrap()[..]
                        .try_into()
                        .unwrap(),
                )
            });
            (stamped, crate::head_claim::digest_of(h).unwrap())
        };
        let (head_path, pk_hex) = write_signed_test_head(&db, [5u8; 32]);
        let (first_parent, first_digest) = read(&head_path);
        assert_eq!(first_parent, None, "the first head has no parent digest");
        let (_, second_pk) = write_signed_test_head(&db, [5u8; 32]);
        assert_eq!(pk_hex, second_pk);
        let (second_parent, _) = read(&head_path);
        assert_eq!(
            second_parent, first_digest,
            "the second head names the first's claim"
        );
        assert!(read_head_trusting(&head_path, &pk_hex).is_ok());

        rewrite_head(&head_path, |h| {
            h.reborrow().init_parent_digest().set_bytes(&[0x55; 32]);
        });
        let got = read_head_trusting(&head_path, &pk_hex);
        assert!(
            got.is_err(),
            "a rewritten parentDigest must be refused, got {got:?}"
        );
    }

    /// Bead b68fa6, the unstamped case: with a signing key configured, a head
    /// without a stamped storeRoot or parserId is refused, never signed over a
    /// ZERO stand-in.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn a_head_without_a_stamped_tree_identity_is_not_signed() {
        let dir = tempfile::tempdir().unwrap();
        let sk_hex: String = [5u8; 32].iter().map(|b| format!("{b:02x}")).collect();
        for (name, tree, parser) in [
            ("no_tree.db", leyline_core::Hash::ZERO, TEST_PARSER_ID),
            ("no_parser.db", TEST_STORE_ROOT, leyline_core::Hash::ZERO),
        ] {
            let db = dir.path().join(name);
            std::fs::write(&db, b"").unwrap();
            // SAFETY: serialized by the `serial` label above.
            unsafe { std::env::set_var("LEYLINE_HEAD_SIGNING_KEY", &sk_hex) };
            let wrote = write_head_for_path(&db, 0, tree, parser);
            unsafe { std::env::remove_var("LEYLINE_HEAD_SIGNING_KEY") };
            let err = wrote.expect_err("an unstamped head must not be signed");
            assert!(
                format!("{err:#}").contains("storeRoot and parserId"),
                "{err:#}"
            );
            assert!(
                !head_path_for(&db).exists(),
                "no head is written when it cannot be signed"
            );
        }
    }

    /// Bead b68fa6: a signed head whose fields were cleared to the unstamped
    /// state no longer carries the claim its signature covers, so it is
    /// refused rather than read as an unsigned pre-ADR-0040 head.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn read_head_rejects_a_signed_head_with_its_tree_identity_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let (head_path, pk_hex) = write_signed_test_head(&dir.path().join("c.db"), [5u8; 32]);
        rewrite_head(&head_path, |h| {
            h.reborrow().init_store_root().set_bytes(&[]);
            h.reborrow().init_parser_id().set_bytes(&[]);
        });
        let got = read_head_trusting(&head_path, &pk_hex);
        assert!(got.is_err(), "a cleared claim must be refused, got {got:?}");
    }

    /// S2: a head whose fields were edited after signing must not be adopted
    /// as chain state. Without this, S1's signature is decorative.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn read_head_rejects_a_tampered_head_when_trust_set_configured() {
        let dir = tempfile::tempdir().unwrap();
        let (head_path, pk_hex) =
            write_signed_test_head(&dir.path().join("tampered.db"), [5u8; 32]);

        // Untampered + trusted ⇒ reads fine.
        let clean = read_head_trusting(&head_path, &pk_hex);
        assert!(clean.is_ok(), "a validly signed head must read: {clean:?}");

        tamper_head_generation(&head_path);
        let tampered = read_head_trusting(&head_path, &pk_hex);

        assert!(
            tampered.is_err(),
            "a tampered head must be refused, got {tampered:?}"
        );
    }

    /// With no trust set configured, behavior is unchanged from pre-S2: an
    /// unsigned head still reads. Signing is opt-in; verification must not
    /// break every existing arena.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn read_head_accepts_unsigned_head_when_no_trust_set() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("unsigned.db");
        std::fs::write(&db, b"").unwrap();
        write_head_for_path(&db, 0, leyline_core::Hash::ZERO, leyline_core::Hash::ZERO)
            .expect("write unsigned head");
        let got = read_head_for_chain(
            &with_extension(&db, "head.capnp"),
            &crate::head_claim::HeadPolicy::default(),
        );
        assert!(got.is_ok(), "unsigned head must still read: {got:?}");
    }

    /// Reads `(rootHash, storeRoot, parserId)` from the head beside `db`.
    fn read_head_roots(db: &Path) -> ([u8; 32], [u8; 32], [u8; 32]) {
        use leyline_schema_capnp::head_capnp::head;
        let bytes = std::fs::read(head_path_for(db)).unwrap();
        let mut slice: &[u8] = &bytes;
        let msg = capnp::serialize::read_message(&mut slice, capnp::message::ReaderOptions::new())
            .unwrap();
        let h: head::Reader = msg.get_root().unwrap();
        let get = |r: capnp::Result<&[u8]>| -> [u8; 32] {
            r.ok()
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .unwrap_or([0u8; 32])
        };
        (
            get(h.get_root_hash().and_then(|x| x.get_bytes())),
            get(h.get_store_root().and_then(|x| x.get_bytes())),
            get(h.get_parser_id().and_then(|x| x.get_bytes())),
        )
    }

    fn parse_dir(db: &Path, src: &Path, scope: Option<&[String]>) {
        let conn = Connection::open(db).unwrap();
        parse_into_conn(&conn, src, None, scope).unwrap();
    }

    /// ADR-0040 D1, falsifier F1 (bead `ley-line-open-f2df7f`), carried to
    /// ADR-0047 D-ii: `storeRoot` names the store and `rootHash` names the
    /// run. Four parses of the same
    /// bytes — a second directory, a touched mtime, a no-op rerun, a scoped
    /// reparse — yield one `storeRoot`; one changed byte changes it. The same
    /// test records the two shipped `rootHash` facts it replaces: the run
    /// receipt moves with the directory (bead `143002`) and with the set of
    /// files a run re-parsed (bead `0c80c7`).
    #[test]
    fn store_root_names_the_store_and_root_hash_names_the_run() {
        let td = TempDir::new().unwrap();
        let write_tree = |dir: &Path| {
            std::fs::create_dir_all(dir.join("pkg")).unwrap();
            std::fs::write(dir.join("a.go"), b"package m\n\nfunc Foo() {}\n").unwrap();
            std::fs::write(dir.join("pkg/b.go"), b"package pkg\n\nfunc Bar() {}\n").unwrap();
        };

        // Cold parse of tree A.
        let src_a = td.path().join("a");
        write_tree(&src_a);
        let db_a = td.path().join("a.db");
        parse_dir(&db_a, &src_a, None);
        let (root_1, tree_1, parser_1) = read_head_roots(&db_a);
        assert_ne!(tree_1, [0u8; 32], "storeRoot must be stamped");
        assert_ne!(parser_1, [0u8; 32], "parserId must be stamped");
        assert_ne!(
            tree_1, root_1,
            "storeRoot and rootHash are different domains"
        );

        // The same bytes in a second directory.
        let src_b = td.path().join("b");
        write_tree(&src_b);
        let db_b = td.path().join("b.db");
        parse_dir(&db_b, &src_b, None);
        let (root_2, tree_2, parser_2) = read_head_roots(&db_b);
        assert_eq!(
            tree_2, tree_1,
            "storeRoot is the same for the same bytes elsewhere"
        );
        assert_eq!(parser_2, parser_1, "parserId is a function of the binary");
        assert_ne!(
            root_2, root_1,
            "rootHash commits to the absolute path (bead 143002); recorded, not endorsed"
        );

        // A touched mtime, identical bytes.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(src_a.join("pkg/b.go"))
            .unwrap()
            .set_modified(later)
            .unwrap();
        parse_dir(&db_a, &src_a, None);
        let (_, tree_3, _) = read_head_roots(&db_a);
        assert_eq!(tree_3, tree_1, "a touched mtime does not move storeRoot");

        // A no-op rerun.
        parse_dir(&db_a, &src_a, None);
        let (root_4, tree_4, _) = read_head_roots(&db_a);
        assert_eq!(tree_4, tree_1, "a no-op rerun does not move storeRoot");
        assert_ne!(
            root_4, root_1,
            "rootHash of a no-op rerun covers no files (bead 0c80c7); recorded, not endorsed"
        );

        // A scoped reparse of one file.
        parse_dir(&db_a, &src_a, Some(&["pkg/b.go".to_string()]));
        let (_, tree_5, _) = read_head_roots(&db_a);
        assert_eq!(
            tree_5, tree_1,
            "a scoped reparse still names the whole tree"
        );

        // Discovery order: the scope list reversed.
        parse_dir(
            &db_a,
            &src_a,
            Some(&["pkg/b.go".to_string(), "a.go".to_string()]),
        );
        let (_, tree_6, _) = read_head_roots(&db_a);
        assert_eq!(tree_6, tree_1, "discovery order is not identity");

        // One changed byte.
        std::fs::write(src_a.join("pkg/b.go"), b"package pkg\n\nfunc Baz() {}\n").unwrap();
        parse_dir(&db_a, &src_a, None);
        let (_, tree_7, parser_7) = read_head_roots(&db_a);
        assert_ne!(tree_7, tree_1, "one changed byte moves storeRoot");
        assert_eq!(parser_7, parser_1, "the derivation did not change");

        // The verifier agrees with the head it just wrote, and disagrees once
        // the manifest changes under it (ADR-0045 T2: `storeRoot` names
        // `_tree`), whether a blob or only a mode moves.
        assert!(matches!(
            crate::store_root::verify(&db_a).unwrap(),
            crate::store_root::Verification::Valid { .. }
        ));
        {
            let conn = Connection::open(&db_a).unwrap();
            conn.execute("UPDATE _tree SET mode = 33261 WHERE path = 'a.go'", [])
                .unwrap();
        }
        assert!(matches!(
            crate::store_root::verify(&db_a).unwrap(),
            crate::store_root::Verification::StoreRootMismatch { .. }
        ));
        {
            let conn = Connection::open(&db_a).unwrap();
            conn.execute(
                "UPDATE _tree SET mode = 33188, blob_hash = zeroblob(32) WHERE path = 'a.go'",
                [],
            )
            .unwrap();
        }
        assert!(matches!(
            crate::store_root::verify(&db_a).unwrap(),
            crate::store_root::Verification::StoreRootMismatch { .. }
        ));
    }

    /// Bead b68fa6: `leyline verify-head` checks the signature over the
    /// stamped storeRoot when a trust set is configured, so a head whose
    /// storeRoot was rewritten is refused on the signature, before (and
    /// independently of) the comparison with the arena.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn verify_head_checks_the_signature_over_store_root() {
        let td = TempDir::new().unwrap();
        let (db, pk_hex) = signed_parse(&td);

        let policy = trusting(&pk_hex);
        let clean = crate::store_root::verify_with(&db, &policy);
        rewrite_head(&head_path_for(&db), |h| {
            h.reborrow().init_store_root().set_bytes(&[0x33; 32]);
        });
        let forged = crate::store_root::verify_with(&db, &policy);

        assert!(
            matches!(
                clean,
                Ok(crate::store_root::Verification::Valid {
                    signature: crate::head_claim::SignatureCheck::Verified,
                    ..
                })
            ),
            "{clean:?}"
        );
        let err = format!(
            "{:#}",
            forged.expect_err("a rewritten storeRoot is refused")
        );
        assert!(err.contains("failed signature verification"), "{err}");
    }

    /// Parse a one-file tree with a signing key configured; return the db
    /// and the trusted public key hex. Callers hold `env_leyline_head_keys`.
    fn signed_parse(td: &TempDir) -> (std::path::PathBuf, String) {
        let src = td.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.go"), b"package m\n").unwrap();
        let db = td.path().join("out.db");
        let seed = [5u8; 32];
        let sk_hex: String = seed.iter().map(|b| format!("{b:02x}")).collect();
        let pk_hex: String = leyline_sign::root_signer::Ed25519RootSigner::from_seed(&seed)
            .verifying_key()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        // SAFETY: callers hold the `env_leyline_head_keys` serial label.
        unsafe { std::env::set_var("LEYLINE_HEAD_SIGNING_KEY", &sk_hex) };
        parse_dir(&db, &src, None);
        unsafe { std::env::remove_var("LEYLINE_HEAD_SIGNING_KEY") };
        (db, pk_hex)
    }

    /// Bead b68fa6 (identity review C1): a signed → unsigned downgrade. The
    /// attacker strips the signature and kid, edits the arena, and restamps
    /// storeRoot to match. With a trust set configured, `verify-head` must not
    /// report that head as valid, with or without
    /// `LEYLINE_HEAD_REQUIRE_SIGNATURE`.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn verify_head_refuses_a_stripped_signature_when_a_trust_set_is_configured() {
        let td = TempDir::new().unwrap();
        let (db, pk_hex) = signed_parse(&td);
        let forged_tree = {
            let conn = Connection::open(&db).unwrap();
            conn.execute("UPDATE _tree SET mode = 33261 WHERE path = 'a.go'", [])
                .unwrap();
            crate::store_root::store_root(&conn).unwrap()
        };
        rewrite_head(&head_path_for(&db), |h| {
            h.set_signature(&[]);
            h.set_signer_kid(&[]);
            h.reborrow()
                .init_store_root()
                .set_bytes(forged_tree.as_bytes());
        });

        let got = crate::store_root::verify_with(&db, &trusting(&pk_hex));
        let err = format!("{:#}", got.expect_err("a stripped signature is refused"));
        assert!(err.contains("unsigned"), "{err}");

        // With no trust set the stamp is consistent with the arena, and the
        // verdict says the signature was not checked rather than a bare valid.
        let unchecked =
            crate::store_root::verify_with(&db, &crate::head_claim::HeadPolicy::default());
        assert!(
            matches!(
                unchecked,
                Ok(crate::store_root::Verification::Valid {
                    signature: crate::head_claim::SignatureCheck::NotChecked,
                    ..
                })
            ),
            "{unchecked:?}"
        );
    }

    /// A head that stamps neither field; the verifier says so instead of
    /// calling it valid.
    #[test]
    fn verify_reports_a_head_without_store_root_as_not_stamped() {
        let td = TempDir::new().unwrap();
        let src = td.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.go"), b"package m\n").unwrap();
        let db = td.path().join("out.db");
        parse_dir(&db, &src, None);
        crate::store_root::cmd_verify_head(&db).expect("a freshly parsed arena verifies");
        // Rewrite the head with the run-receipt fields only.
        use leyline_schema_capnp::head_capnp::head;
        let mut src_msg = capnp::message::Builder::new_default();
        {
            let mut h: head::Builder = src_msg.init_root();
            h.set_generation(1);
            h.reborrow().init_root_hash().set_bytes(&[7u8; 32]);
            h.reborrow().init_parent_hash().set_bytes(&[0u8; 32]);
        }
        let mut f = std::fs::File::create(head_path_for(&db)).unwrap();
        leyline_schema_capnp::canonical::write_canonical_message::<head::Owned, _>(
            &src_msg, &mut f,
        )
        .unwrap();
        assert_eq!(
            crate::store_root::verify(&db).unwrap(),
            crate::store_root::Verification::NotStamped
        );
        let err = crate::store_root::cmd_verify_head(&db)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no storeRoot"), "{err}");
    }

    /// Bead `ley-line-open-80f037` F3(d): the writer never produces the
    /// half-stamped head the readers refuse, signed or not.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn an_unsigned_head_is_never_written_half_stamped() {
        let dir = tempfile::tempdir().unwrap();
        for (name, tree, parser) in [
            ("no_tree.db", leyline_core::Hash::ZERO, TEST_PARSER_ID),
            ("no_parser.db", TEST_STORE_ROOT, leyline_core::Hash::ZERO),
        ] {
            let db = dir.path().join(name);
            std::fs::write(&db, b"").unwrap();
            let err = write_head_for_path(&db, 0, tree, parser).expect_err("half-stamped");
            assert!(format!("{err:#}").contains("half-stamped"), "{err:#}");
            assert!(!head_path_for(&db).exists(), "{name}: no head is written");
        }
    }

    /// Bead `ley-line-open-80f037` F3(d): a head carrying `storeRoot` without
    /// `parserId` is malformed. `verify-head` refuses it instead of calling
    /// it unstamped.
    #[test]
    fn verify_refuses_a_half_stamped_head() {
        let td = TempDir::new().unwrap();
        let src = td.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.go"), b"package m\n").unwrap();
        let db = td.path().join("out.db");
        parse_dir(&db, &src, None);
        use leyline_schema_capnp::head_capnp::head;
        let mut src_msg = capnp::message::Builder::new_default();
        {
            let mut h: head::Builder = src_msg.init_root();
            h.set_generation(1);
            h.reborrow().init_root_hash().set_bytes(&[7u8; 32]);
            h.reborrow().init_parent_hash().set_bytes(&[0u8; 32]);
            h.reborrow().init_store_root().set_bytes(&[9u8; 32]);
        }
        let mut f = std::fs::File::create(head_path_for(&db)).unwrap();
        leyline_schema_capnp::canonical::write_canonical_message::<head::Owned, _>(
            &src_msg, &mut f,
        )
        .unwrap();
        let err = crate::store_root::verify_with(&db, &crate::head_claim::HeadPolicy::default())
            .expect_err("a half-stamped head is malformed");
        let err = format!("{err:#}");
        assert!(err.contains("half-stamped"), "{err}");
    }

    /// ADR-0047 M1: a head digest v2 head beside an arena — `treeRoot` at
    /// ordinal 7, as v0.25 wrote it, signed or not — is refused with the
    /// typed error by both readers: `verify-head` does not call it
    /// unstamped, and the next parse does not chain onto it.
    #[test]
    fn a_v2_head_is_refused_by_verify_head_and_by_the_chain() {
        let td = TempDir::new().unwrap();
        let src = td.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.go"), b"package m\n").unwrap();
        let db = td.path().join("out.db");
        parse_dir(&db, &src, None);
        let (_, store, parser) = read_head_roots(&db);
        rewrite_head(&head_path_for(&db), |h| {
            h.reborrow().init_store_root().set_bytes(&[]);
            h.reborrow().init_retired_tree_root().set_bytes(&store);
            h.reborrow().init_parser_id().set_bytes(&parser);
        });
        let typed = |err: &anyhow::Error| {
            err.chain()
                .find_map(|e| e.downcast_ref::<crate::head_claim::HeadFormatError>())
                .copied()
        };
        let err = crate::store_root::verify_with(&db, &crate::head_claim::HeadPolicy::default())
            .expect_err("a v2 head is refused");
        assert_eq!(
            typed(&err),
            Some(crate::head_claim::HeadFormatError::RetiredDigestV2),
            "{err:#}"
        );
        let err = read_head_for_chain(
            &head_path_for(&db),
            &crate::head_claim::HeadPolicy::default(),
        )
        .expect_err("a v3 chain does not extend a v2 head");
        assert_eq!(
            typed(&err),
            Some(crate::head_claim::HeadFormatError::RetiredDigestV2),
            "{err:#}"
        );
        let err = write_head_for_path(&db, 0, TEST_STORE_ROOT, TEST_PARSER_ID)
            .expect_err("the writer refuses to chain onto a v2 head");
        assert_eq!(
            typed(&err),
            Some(crate::head_claim::HeadFormatError::RetiredDigestV2),
            "{err:#}"
        );
    }

    /// The env wrapper reads `LLO_TRUSTED_QUERY_HASHES` and nothing else.
    /// The process environment is global, so the variable is set under a
    /// lock and restored; no other test in this binary sets it.
    #[test]
    fn trusted_query_hashes_from_env_reads_the_variable() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _l = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        const KEY: &str = "LLO_TRUSTED_QUERY_HASHES";
        let prev = std::env::var(KEY).ok();
        // SAFETY: held under ENV_LOCK; this is the only writer of KEY in the
        // lib test binary, and the value is restored below.
        unsafe { std::env::set_var(KEY, " ABC, def ,,") };
        let got = trusted_query_hashes_from_env();
        unsafe { std::env::remove_var(KEY) };
        let empty = trusted_query_hashes_from_env();
        if let Some(p) = prev {
            unsafe { std::env::set_var(KEY, p) };
        }
        let want: std::collections::HashSet<String> =
            ["abc", "def"].into_iter().map(String::from).collect();
        assert_eq!(got, want);
        assert!(empty.is_empty());
    }

    #[test]
    fn trusted_query_hashes_parse_trims_lowercases_and_drops_empties() {
        let got = parse_trusted_query_hashes(Some(" ABC, def ,,Ghi "));
        let want: std::collections::HashSet<String> = ["abc", "def", "ghi"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(got, want);
        assert!(parse_trusted_query_hashes(None).is_empty());
        assert!(parse_trusted_query_hashes(Some("")).is_empty());
        assert!(parse_trusted_query_hashes(Some(" , ")).is_empty());
    }

    /// Bead `ley-line-open-0c8ee7`, the other refusal: a head that exists
    /// but cannot be opened (permissions) is not "no head"; only NotFound
    /// starts a chain.
    #[cfg(unix)]
    #[test]
    fn an_unopenable_head_fails_the_parse_instead_of_restarting_the_chain() {
        use std::os::unix::fs::PermissionsExt;
        let td = TempDir::new().unwrap();
        let src = td.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.go"), b"package m\n").unwrap();
        let db = td.path().join("out.db");
        parse_dir(&db, &src, None);
        let head = head_path_for(&db);
        std::fs::set_permissions(&head, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&head).is_ok() {
            // root reads anything; the refusal cannot be observed here.
            std::fs::set_permissions(&head, std::fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }
        let conn = Connection::open(&db).unwrap();
        let err = parse_into_conn(&conn, &src, None, None).unwrap_err();
        std::fs::set_permissions(&head, std::fs::Permissions::from_mode(0o644)).unwrap();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("cannot be read") && msg.contains("refusing to restart the chain"),
            "{msg}"
        );
    }

    /// Bead `ley-line-open-0c8ee7`: an unreadable head fails the parse
    /// instead of silently restarting the chain at generation 1. A missing
    /// head still starts a chain.
    #[test]
    fn a_truncated_head_fails_the_parse_instead_of_restarting_the_chain() {
        let td = TempDir::new().unwrap();
        let src = td.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.go"), b"package m\n").unwrap();
        let db = td.path().join("out.db");
        parse_dir(&db, &src, None);
        let head = head_path_for(&db);
        let bytes = std::fs::read(&head).unwrap();
        let truncated = bytes[..bytes.len() / 2].to_vec();
        std::fs::write(&head, &truncated).unwrap();

        let conn = Connection::open(&db).unwrap();
        let err = parse_into_conn(&conn, &src, None, None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("refusing to restart the chain"),
            "the error must name the refusal: {msg}"
        );
        assert_eq!(
            std::fs::read(&head).unwrap(),
            truncated,
            "a refused parse must not rewrite the head"
        );

        // Deleting the head is the deliberate restart.
        std::fs::remove_file(&head).unwrap();
        parse_into_conn(&conn, &src, None, None).unwrap();
        let (root, _, _) = read_head_roots(&db);
        assert_ne!(root, [0u8; 32]);
    }

    #[test]
    fn parse_into_conn_chains_head_across_runs() {
        use leyline_schema_capnp::head_capnp::head;
        let td = TempDir::new().unwrap();
        let src = td.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.go"), b"package m\n\nfunc Foo() {}\n").unwrap();
        let db_path = td.path().join("out.db");
        let head_path = with_extension(&db_path, "head.capnp");

        // Run 1.
        {
            let conn = Connection::open(&db_path).unwrap();
            parse_into_conn(&conn, &src, None, None).unwrap();
        }
        let bytes = std::fs::read(&head_path).unwrap();
        let mut slice: &[u8] = &bytes;
        let msg = capnp::serialize::read_message(&mut slice, capnp::message::ReaderOptions::new())
            .unwrap();
        let h: head::Reader = msg.get_root().unwrap();
        let run1_root: [u8; 32] = h
            .get_root_hash()
            .unwrap()
            .get_bytes()
            .unwrap()
            .try_into()
            .unwrap();
        let run1_parent: [u8; 32] = h
            .get_parent_hash()
            .unwrap()
            .get_bytes()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            run1_parent, [0u8; 32],
            "T8.5: first parse parent must be zero"
        );
        assert_eq!(h.get_generation(), 1, "T8.5: first parse gen == 1");
        assert_ne!(run1_root, [0u8; 32], "T8.5: rootHash must be non-zero");

        // Independently re-hash to verify the rootHash is correct.
        let (independent_hash, _) = hash_segment_files(&db_path).unwrap();
        assert_eq!(
            run1_root, independent_hash,
            "T8.5: rootHash must equal BLAKE3 of segment files",
        );

        // Run 2 — modify the file so the segment changes.
        std::fs::write(
            src.join("a.go"),
            b"package m\n\nfunc Foo() {}\nfunc Bar() {}\n",
        )
        .unwrap();
        {
            let conn = Connection::open(&db_path).unwrap();
            parse_into_conn(&conn, &src, None, None).unwrap();
        }
        let bytes = std::fs::read(&head_path).unwrap();
        let mut slice: &[u8] = &bytes;
        let msg = capnp::serialize::read_message(&mut slice, capnp::message::ReaderOptions::new())
            .unwrap();
        let h: head::Reader = msg.get_root().unwrap();
        let run2_root: [u8; 32] = h
            .get_root_hash()
            .unwrap()
            .get_bytes()
            .unwrap()
            .try_into()
            .unwrap();
        let run2_parent: [u8; 32] = h
            .get_parent_hash()
            .unwrap()
            .get_bytes()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            run2_parent, run1_root,
            "T8.5: run2 parentHash must == run1 rootHash (chain invariant)",
        );
        assert_eq!(h.get_generation(), 2, "T8.5: gen monotonically increments");
        assert_ne!(
            run2_root, run1_root,
            "rootHash differs because segment changed"
        );
    }

    /// T8 canonical-encoding (post-RTFM, ADR-0014): hashing the same
    /// run's segment files must yield the same `rootHash` regardless
    /// of whether the producer wrote canonical or non-canonical bytes,
    /// because `hash_segment_files` re-canonicalizes on read. Also
    /// pins the structural property: a fresh head.capnp's `rootHash`
    /// equals an independent `hash_segment_files()` call against the
    /// same db. Pin guards the byte-stability invariant the math-
    /// friend's analysis and the RTFM dossier both flag as load-
    /// bearing.
    #[test]
    fn segment_hash_is_canonical_byte_stable() {
        let td = TempDir::new().unwrap();
        let src = td.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.go"), b"package m\n\nfunc Foo() {}\n").unwrap();
        let db_path = td.path().join("out.db");

        let conn = Connection::open(&db_path).unwrap();
        parse_into_conn(&conn, &src, None, None).unwrap();
        drop(conn);

        let (h1, total1) = hash_segment_files(&db_path).unwrap();
        let (h2, total2) = hash_segment_files(&db_path).unwrap();
        assert_eq!(h1, h2, "hash_segment_files must be deterministic");
        assert_eq!(total1, total2, "canonical-byte total must be deterministic");
        assert_ne!(h1, [0u8; 32], "non-zero rootHash with real data");

        // Read the head.capnp written by parse_into_conn; assert it
        // matches the independent hash. This is the consumer-verifiability
        // property: a third party can validate Σ root by re-hashing the
        // segments themselves, not by trusting the producer.
        use leyline_schema_capnp::head_capnp::head;
        let head_path = with_extension(&db_path, "head.capnp");
        let bytes = std::fs::read(&head_path).unwrap();
        let mut slice: &[u8] = &bytes;
        let msg = capnp::serialize::read_message(&mut slice, capnp::message::ReaderOptions::new())
            .unwrap();
        let h: head::Reader = msg.get_root().unwrap();
        let stored: [u8; 32] = h
            .get_root_hash()
            .unwrap()
            .get_bytes()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            stored, h1,
            "Head.rootHash must equal independent canonical hash of segments",
        );

        // Pin: total canonical bytes is non-zero AND strictly less than
        // raw file bytes (canonical form strips segment-table prefixes).
        let raw_total: u64 = SEGMENT_FILE_SUFFIXES
            .iter()
            .map(|s| {
                std::fs::metadata(with_extension(&db_path, s))
                    .map(|m| m.len())
                    .unwrap_or(0)
            })
            .sum();
        assert!(
            total1 < raw_total,
            "canonical bytes ({total1}) must be < raw bytes ({raw_total}) — segment table stripped"
        );
    }

    /// T8.3: `:memory:` connections must NOT attempt the capnp dual-
    /// write (no path to write next to). Pin so a future refactor that
    /// changes `sibling_snapshot_writers` doesn't accidentally write
    /// to `cwd/.ast.capnp` or fail with a panic on the fallback path.
    #[test]
    fn parse_into_conn_memory_skips_capnp_snapshots() {
        let td = TempDir::new().unwrap();
        let src = td.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("main.go"), b"package m\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        parse_into_conn(&conn, &src, None, None).unwrap();

        // No files should have been written into the cwd or temp dir.
        assert!(
            !td.path().join(".ast.capnp").exists() && !td.path().join(".source.capnp").exists(),
            "T8.3: :memory: parse must not produce capnp snapshots",
        );
    }

    /// Bead `ley-line-open-5db28e`: the head is replaced, never rewritten in
    /// place. A reader holding the previous head reads it whole after the
    /// next head lands, so a crash mid-write cannot leave a head that
    /// `read_head_for_chain` refuses. Rewritten in place, the held handle
    /// reads the new (or a truncated) head through the same inode.
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn a_head_write_replaces_the_file_and_never_rewrites_it_in_place() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("atomic.db");
        std::fs::write(&db, b"").unwrap();
        write_head_for_path(&db, 0, leyline_core::Hash::ZERO, leyline_core::Hash::ZERO).unwrap();
        let head = head_path_for(&db);
        let before = std::fs::read(&head).unwrap();
        let mut held = std::fs::File::open(&head).unwrap();

        write_head_for_path(
            &db,
            7,
            leyline_core::Hash::from_bytes([1u8; 32]),
            leyline_core::Hash::from_bytes([2u8; 32]),
        )
        .unwrap();

        let mut seen = Vec::new();
        held.read_to_end(&mut seen).unwrap();
        assert_eq!(seen, before, "the previous head's bytes are untouched");
        let after = std::fs::read(&head).unwrap();
        assert_ne!(after, before, "the new head is in place");
        assert_eq!(
            read_head_for_chain(&head, &crate::head_claim::HeadPolicy::default())
                .unwrap()
                .1,
            3,
            "the chain is at generation 2"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temp file is left: {leftovers:?}");
    }

    /// Bead `ley-line-open-5db28e`: a head write that fails leaves the
    /// previous head readable, so the next write chains onto it. The
    /// failure is a directory the writer cannot create its new file in.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env_leyline_head_keys)]
    fn a_failed_head_write_leaves_the_previous_head_readable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let heads = dir.path().join("heads");
        std::fs::create_dir(&heads).unwrap();
        let db = heads.join("failed.db");
        std::fs::write(&db, b"").unwrap();
        write_head_for_path(&db, 0, leyline_core::Hash::ZERO, leyline_core::Hash::ZERO).unwrap();
        let head = head_path_for(&db);
        let before = std::fs::read(&head).unwrap();

        std::fs::set_permissions(&heads, std::fs::Permissions::from_mode(0o555)).unwrap();
        let wrote = write_head_for_path(
            &db,
            7,
            leyline_core::Hash::from_bytes([1u8; 32]),
            leyline_core::Hash::from_bytes([2u8; 32]),
        );
        std::fs::set_permissions(&heads, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(wrote.is_err(), "the write cannot land: {wrote:?}");
        assert_eq!(std::fs::read(&head).unwrap(), before);
        assert_eq!(
            read_head_for_chain(&head, &crate::head_claim::HeadPolicy::default())
                .unwrap()
                .1,
            2
        );
    }

    // --- bead ley-line-open-8c8ded: the unbound count is carried, not rescanned

    /// A Go tree with one call (`println`) that nothing defines.
    fn unbound_fixture() -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("main.go"),
            "package main\n\nfunc main() {\n\tprintln(add(1, 2))\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("util.go"),
            "package main\n\nfunc add(a, b int) int {\n\treturn a + b\n}\n",
        )
        .unwrap();
        dir
    }

    /// The head's `unboundFacts` for the file-backed db at `db_path`.
    fn head_unbound_facts(db_path: &Path) -> u64 {
        use leyline_schema_capnp::head_capnp::head;
        let bytes = std::fs::read(head_path_for(db_path)).unwrap();
        let mut slice: &[u8] = &bytes;
        let msg = capnp::serialize::read_message(&mut slice, capnp::message::ReaderOptions::new())
            .unwrap();
        let h: head::Reader = msg.get_root().unwrap();
        h.get_unbound_facts()
    }

    fn recount_unbound(conn: &Connection) -> u64 {
        conn.query_row(
            "SELECT count(*) FROM node_refs WHERE token NOT IN (SELECT token FROM node_defs)",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap() as u64
    }

    /// A pass that changes no reference or definition reuses the recorded
    /// count instead of scanning every reference, and the head stays exact
    /// across passes that do change them.
    #[test]
    fn unbound_facts_stay_exact_across_passes_that_do_and_do_not_change_facts() {
        let src = unbound_fixture();
        let out = TempDir::new().unwrap();
        let db_path = out.path().join("test.db");
        let conn = Connection::open(&db_path).unwrap();
        let parse = |scope: &[&str]| {
            let scope: Vec<String> = scope.iter().map(|s| s.to_string()).collect();
            parse_into_conn(&conn, src.path(), Some("go"), Some(&scope)).unwrap();
        };
        parse_into_conn(&conn, src.path(), Some("go"), None).unwrap();
        assert_eq!(head_unbound_facts(&db_path), 1, "println has no def");

        // A file the parse does not project: no fact changes.
        std::fs::write(src.path().join("notes.txt"), "notes\n").unwrap();
        parse(&["notes.txt"]);
        assert_eq!(head_unbound_facts(&db_path), recount_unbound(&conn));
        assert_eq!(head_unbound_facts(&db_path), 1);

        // A call to a function nothing defines: one more unbound reference.
        std::fs::write(
            src.path().join("extra.go"),
            "package main\n\nfunc extra() { missing() }\n",
        )
        .unwrap();
        parse(&["extra.go"]);
        assert_eq!(head_unbound_facts(&db_path), recount_unbound(&conn));
        assert_eq!(head_unbound_facts(&db_path), 2);

        // Defining it elsewhere binds the reference.
        std::fs::write(
            src.path().join("defs.go"),
            "package main\n\nfunc missing() {}\n",
        )
        .unwrap();
        parse(&["defs.go"]);
        assert_eq!(head_unbound_facts(&db_path), recount_unbound(&conn));
        assert_eq!(head_unbound_facts(&db_path), 1);

        // Deleting the definition unbinds it again.
        std::fs::remove_file(src.path().join("defs.go")).unwrap();
        parse(&["defs.go"]);
        assert_eq!(head_unbound_facts(&db_path), recount_unbound(&conn));
        assert_eq!(head_unbound_facts(&db_path), 2);
    }

    /// The carried count is the one recorded with the rows, not a recount:
    /// with the record set to a marker, a pass that changes no fact reports
    /// the marker, and the marker is written back for the next pass.
    #[test]
    fn a_pass_that_changes_no_facts_carries_the_recorded_unbound_count() {
        let src = unbound_fixture();
        let out = TempDir::new().unwrap();
        let db_path = out.path().join("test.db");
        let conn = Connection::open(&db_path).unwrap();
        parse_into_conn(&conn, src.path(), Some("go"), None).unwrap();
        assert_eq!(
            get_meta(&conn, UNBOUND_FACTS_KEY).unwrap().as_deref(),
            Some("1"),
            "a full pass records the count it scanned"
        );
        set_meta(&conn, UNBOUND_FACTS_KEY, "999").unwrap();
        std::fs::write(src.path().join("notes.txt"), "notes\n").unwrap();
        parse_into_conn(
            &conn,
            src.path(),
            Some("go"),
            Some(&["notes.txt".to_string()]),
        )
        .unwrap();
        assert_eq!(head_unbound_facts(&db_path), 999);
        assert_eq!(
            get_meta(&conn, UNBOUND_FACTS_KEY).unwrap().as_deref(),
            Some("999")
        );
    }

    /// Every node of `src` under `lang`, with whether [`is_comment_extra`]
    /// accepts it.
    fn comment_classification(lang: &str, src: &str) -> Vec<(String, bool, bool)> {
        let language = TsLanguage::from_name(lang).unwrap();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language.ts_language()).unwrap();
        let tree = parser.parse(src.as_bytes(), None).unwrap();
        let mut out = Vec::new();
        let mut stack = vec![tree.root_node()];
        while let Some(n) = stack.pop() {
            out.push((n.kind().to_string(), n.is_extra(), is_comment_extra(n)));
            let mut c = n.walk();
            stack.extend(n.children(&mut c));
        }
        out
    }

    /// Bead `ley-line-open-aa1634`: a comment is a node that is `extra`,
    /// named, and of a comment kind — all three. Python's `line_continuation`
    /// is a named extra that is not a comment; Rust's `doc_comment` is a
    /// named comment-kind node that is not an extra (it sits inside the
    /// `line_comment` extra).
    #[test]
    fn a_comment_extra_is_extra_named_and_of_a_comment_kind() {
        let accepted = |lang: &str, src: &str, kind: &str| -> Vec<bool> {
            comment_classification(lang, src)
                .into_iter()
                .filter(|(k, _, _)| k == kind)
                .map(|(_, _, yes)| yes)
                .collect()
        };
        let py = "x = 1 + \\\n    2  # c\n";
        assert_eq!(accepted("python", py, "comment"), vec![true]);
        assert_eq!(accepted("python", py, "line_continuation"), vec![false]);
        assert!(
            comment_classification("python", py)
                .iter()
                .any(|(k, extra, _)| k == "line_continuation" && *extra),
            "the fixture's line_continuation is an extra"
        );
        let rs = "/// d\nfn f() {}\n";
        assert_eq!(accepted("rust", rs, "line_comment"), vec![true]);
        assert_eq!(accepted("rust", rs, "doc_comment"), vec![false]);
        assert_eq!(accepted("rust", rs, "function_item"), vec![false]);
    }

    /// Bead `ley-line-open-aa1634`: the comment occurrences come after every
    /// code entry ([`order_ast_entries`]), the root first, and a comment's
    /// fold id takes a per-kind suffix only when its parent has more than one
    /// named child of that kind, exactly as a code node's does.
    #[test]
    fn comment_entries_follow_the_code_and_name_like_code() {
        let json = parse_to_ast_json(
            b"// a\npackage p\n\n// b\nfunc F() {\n\t// c\n}\n",
            TsLanguage::from_name("go").unwrap(),
            "p.go",
        )
        .unwrap();
        let rows: Vec<(String, String)> = json["ast"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["node_id"].as_str().unwrap().to_string(),
                    a["node_kind"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let pair = |id: &str, kind: &str| (id.to_string(), kind.to_string());
        assert_eq!(
            rows,
            vec![
                pair("p.go", "source_file"),
                pair("p.go/package_clause", "package_clause"),
                pair(
                    "p.go/package_clause/package_identifier",
                    "package_identifier"
                ),
                pair("p.go/function_declaration", "function_declaration"),
                pair("p.go/function_declaration/identifier", "identifier"),
                pair("p.go/function_declaration/parameter_list", "parameter_list"),
                pair("p.go/function_declaration/block", "block"),
                pair("p.go/comment_0", "comment"),
                pair("p.go/comment_1", "comment"),
                pair("p.go/function_declaration/block/comment", "comment"),
            ]
        );
    }
}
