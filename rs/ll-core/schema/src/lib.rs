//! Canonical `nodes` table schema shared by all ley-line crates.
//!
//! This is the contract: mache reads it, leyline-fs reads and writes it,
//! leyline-ts projects tree-sitter ASTs into it. One definition, no drift.
//!
//! # projection-v5: file-scoped integer nids (bead `ley-line-open-17c271`)
//!
//! The pre-v5 `nodes.id` was the node's own ancestry path — an O(depth) TEXT
//! primary key repeated (with its prefix) on every descendant row and in
//! every referencing column. Measured on a 3,150,850-node arena that string
//! was ~72% of arena bytes, and the depth curve was super-linear: identical
//! content cost 5.3× the storage at directory depth 96 vs depth 1.
//!
//! v5 replaces the locator-as-key with a file-scoped integer surrogate:
//!
//! ```text
//! nid = (file_id << 24) | ordinal      // files and their AST nodes
//! nid = -dir_id                        // directories (negative space)
//! ```
//!
//! - `file_id` is interned in `files` (append-only; rows are never deleted,
//!   so ids are never reused and a re-created path re-binds to its old id).
//! - `ordinal` is the node's pre-order rank within its file's parse among
//!   the file's code occurrences — the same dense `0..n-1` the ADR-0026
//!   pointer store wrote as `blob_ord`. Ordinal 0 is the file's own node
//!   (the AST root). Comment occurrences (extraction epoch 7, bead
//!   `ley-line-open-aa1634`) take the ordinals after every code occurrence,
//!   in source order, and injected ids the ordinals after those, so `nid`
//!   order is document order only among code occurrences.
//! - Directories live in `dirs` as an interned adjacency chain; their nids
//!   are the negative of their `dir_id`, so the tree stays one namespace.
//!
//! `parent_nid` and `ord` (sibling index in source order) are STORED — the
//! pre-v5 `parent_id` was derived by string surgery on the id, which is
//! meaningless for an integer key. Display names are NOT stored per AST row:
//! a node's rendered name is `{raw_kind}` when it is its parent's only child
//! of that kind and `{raw_kind}_{k}` (k = rank among same-kind siblings by
//! `ord`, 0-based) otherwise — exactly the pre-v5 writer's `needs_suffix`
//! scheme, now derived at read time by [`node_path`] / [`V_NODE_PATH_DDL`].
//!
//! The path is thereby demoted from identity to DISPLAY (ADR-0034's D6
//! locator/address/content split): [`resolve_path`] turns a rendered path
//! back into a nid, and nothing else in the schema stores one.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

mod locator;
pub use locator::*;

// ---------------------------------------------------------------------------
// nid scheme
// ---------------------------------------------------------------------------

/// Bits of `nid` reserved for the within-file ordinal.
pub const NID_ORDINAL_BITS: u32 = 24;

/// Mask over the ordinal bits: `nid & NID_ORDINAL_MASK` is the ordinal (the
/// pre-order rank among code occurrences, comments and injected ids after
/// them); `nid >> NID_ORDINAL_BITS` is the `file_id`. 24 bits = 16,777,215
/// nodes per file; the writer must refuse a file that overflows it rather
/// than let ordinals bleed into the next file's range.
pub const NID_ORDINAL_MASK: i64 = (1 << NID_ORDINAL_BITS) - 1;

/// SQLite's bound-parameter ceiling (`SQLITE_MAX_VARIABLE_NUMBER`, 32766
/// since 3.32; the bundled build keeps that default). Exceeding it is a
/// RUNTIME error ("too many SQL variables"), so neither the compiler nor
/// review catches it. One definition, here, for every crate that sizes an
/// `IN (...)` list or a multi-row INSERT: it used to be two constants with
/// two values (32 766 in cmd_parse, 999 in lsp_pass), and the smaller one
/// sent every 1 000-to-32 766-file enrichment scope down a full-scan
/// fallback for no reason (bead `ley-line-open-35fc5e`). The test below
/// pins it against the SQLite this workspace actually links.
pub const SQLITE_MAX_BOUND_PARAMS: usize = 32_766;

/// The nid of `ordinal` within `file_id`'s range. `ordinal` 0 is the file's
/// own node (the AST root).
#[inline]
pub fn file_nid(file_id: FileId, ordinal: i64) -> Nid {
    let file_id = file_id.get();
    debug_assert!(file_id > 0, "file_id is 1-based (files.file_id rowid)");
    debug_assert!((0..=NID_ORDINAL_MASK).contains(&ordinal));
    Nid::from_raw((file_id << NID_ORDINAL_BITS) | ordinal)
}

/// The nid of a directory: dirs live in negative space.
#[inline]
pub fn dir_nid(dir_id: DirId) -> Nid {
    let dir_id = dir_id.get();
    debug_assert!(dir_id > 0, "dir_id is 1-based (dirs.dir_id rowid)");
    Nid::from_raw(-dir_id)
}

/// Inverse of [`dir_nid`]: `Some(dir_id)` when `nid` names a directory.
#[inline]
pub fn nid_dir_id(nid: Nid) -> Option<DirId> {
    let nid = nid.get();
    (nid < 0).then_some(DirId::from_raw(-nid))
}

/// The `file_id` a non-negative nid belongs to (`None` for dir nids).
#[inline]
pub fn nid_file_id(nid: Nid) -> Option<FileId> {
    let nid = nid.get();
    (nid >= 0).then_some(FileId::from_raw(nid >> NID_ORDINAL_BITS))
}

/// The within-file ordinal of a non-negative nid (`None` for dir nids).
#[inline]
pub fn nid_ordinal(nid: Nid) -> Option<i64> {
    let nid = nid.get();
    (nid >= 0).then_some(nid & NID_ORDINAL_MASK)
}

/// Inclusive nid range `[lo, hi]` owned by `file_id`. This is THE
/// file-scoping predicate of the projection: `WHERE nid BETWEEN ?1 AND ?2`
/// plans as a PRIMARY KEY range SEARCH on every nid-keyed table, replacing
/// the pre-v5 prefix-LIKE (which planned as a full SCAN — no
/// `case_sensitive_like`, non-literal prefix) and its unanchored-`%`
/// over-match hazard.
#[inline]
pub fn file_nid_range(file_id: FileId) -> (Nid, Nid) {
    let lo = file_id.get() << NID_ORDINAL_BITS;
    (Nid::from_raw(lo), Nid::from_raw(lo | NID_ORDINAL_MASK))
}

// ---------------------------------------------------------------------------
// DDL
// ---------------------------------------------------------------------------

/// Interning tables: every path component, tree-sitter kind, directory, and
/// file is stored ONCE. All four are append-only — a row, once written, is
/// never deleted and never renumbered. That append-only discipline is
/// load-bearing:
///
/// - `files.file_id` feeds nids; deleting a row would let SQLite reuse the
///   rowid and re-bind a dead file's nid range to an unrelated new file.
///   A deleted file's row simply goes stale; a re-created path re-binds to
///   its old `file_id`.
/// - Renaming a directory is `UPDATE dirs SET name_id = ?` — ONE row for a
///   subtree of any size, because descendants reference the dir by id, not
///   by path.
/// - `dirs.dir_id = 1` is the tree root (name "", parent NULL). The CHECK
///   pins root uniqueness structurally: `UNIQUE(parent_dir_id, name_id)`
///   cannot, because SQLite treats NULLs as distinct in UNIQUE indexes.
///
/// The append-only rule is enforced by the database, not by writer
/// discipline (bead `ley-line-open-80f037` F9): [`INTERN_GUARDS_DDL`]
/// refuses every DELETE and every UPDATE that changes a row's id.
pub const INTERN_TABLES_DDL: &str = "\
CREATE TABLE IF NOT EXISTS names (
    name_id INTEGER PRIMARY KEY,
    text TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS kinds (
    kind_id INTEGER PRIMARY KEY,
    lang TEXT NOT NULL,
    raw_kind TEXT NOT NULL,
    UNIQUE(lang, raw_kind)
);
CREATE TABLE IF NOT EXISTS dirs (
    dir_id INTEGER PRIMARY KEY,
    parent_dir_id INTEGER,
    name_id INTEGER NOT NULL,
    CHECK (dir_id = 1 OR parent_dir_id IS NOT NULL),
    UNIQUE(parent_dir_id, name_id)
);
CREATE TABLE IF NOT EXISTS files (
    file_id INTEGER PRIMARY KEY,
    dir_id INTEGER NOT NULL,
    name_id INTEGER NOT NULL,
    UNIQUE(dir_id, name_id)
);";

/// Triggers that make the interning tables append-only (bead
/// `ley-line-open-80f037` F9). A DELETE would let SQLite hand the freed
/// rowid to the next INSERT and so re-bind a dead file's nid range; an
/// id-changing UPDATE re-binds it directly. Both abort. An UPDATE that keeps
/// the id (a rename: `UPDATE dirs SET name_id = ?`) is allowed. Rows removed
/// by `INSERT OR REPLACE` fire DELETE triggers only under
/// `recursive_triggers`; no writer replaces into these tables (they intern
/// with `INSERT OR IGNORE`). Same rung as the CDC generation triggers.
/// Idempotent, and applied by [`create_nodes_table`], so an arena created
/// before the guards gains them on its next schema pass.
pub const INTERN_GUARDS_DDL: &str = "\
CREATE TRIGGER IF NOT EXISTS names_append_only_delete BEFORE DELETE ON names
BEGIN SELECT RAISE(ABORT, 'names is append-only: rows are never deleted'); END;
CREATE TRIGGER IF NOT EXISTS names_append_only_update BEFORE UPDATE OF name_id ON names
WHEN NEW.name_id IS NOT OLD.name_id
BEGIN SELECT RAISE(ABORT, 'names is append-only: name_id never changes'); END;
CREATE TRIGGER IF NOT EXISTS kinds_append_only_delete BEFORE DELETE ON kinds
BEGIN SELECT RAISE(ABORT, 'kinds is append-only: rows are never deleted'); END;
CREATE TRIGGER IF NOT EXISTS kinds_append_only_update BEFORE UPDATE OF kind_id ON kinds
WHEN NEW.kind_id IS NOT OLD.kind_id
BEGIN SELECT RAISE(ABORT, 'kinds is append-only: kind_id never changes'); END;
CREATE TRIGGER IF NOT EXISTS dirs_append_only_delete BEFORE DELETE ON dirs
BEGIN SELECT RAISE(ABORT, 'dirs is append-only: rows are never deleted'); END;
CREATE TRIGGER IF NOT EXISTS dirs_append_only_update BEFORE UPDATE OF dir_id ON dirs
WHEN NEW.dir_id IS NOT OLD.dir_id
BEGIN SELECT RAISE(ABORT, 'dirs is append-only: dir_id never changes'); END;
CREATE TRIGGER IF NOT EXISTS files_append_only_delete BEFORE DELETE ON files
BEGIN SELECT RAISE(ABORT, 'files is append-only: rows are never deleted'); END;
CREATE TRIGGER IF NOT EXISTS files_append_only_update BEFORE UPDATE OF file_id ON files
WHEN NEW.file_id IS NOT OLD.file_id
BEGIN SELECT RAISE(ABORT, 'files is append-only: file_id never changes'); END;";

/// The `nodes` table DDL (table only, no indexes).
///
/// One row per tree node — directories (negative nids), files (ordinal 0 of
/// their range), and AST nodes. `name_id` is set for filesystem rows and
/// NULL for AST rows (their display name derives from `kind_id` + `ord`);
/// `kind_id` is set for AST rows (and the file row, which doubles as the
/// AST root) and NULL for directories.
///
/// `record` keeps its pre-v5 contract (leaf token text / file content —
/// TEXT, deliberately not JSON; see bead `ley-line-open-f7966d`).
/// `record_id` and `source_file` remain for mache's lazy-resolution flow;
/// ley-line's own writers leave both NULL — a row's file is `nid >> 24`,
/// so storing the path per row would re-import the locator freight v5
/// evicts.
pub const NODES_TABLE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS nodes (
    nid INTEGER PRIMARY KEY,
    parent_nid INTEGER,
    name_id INTEGER,
    kind_id INTEGER,
    kind INTEGER NOT NULL,
    ord INTEGER NOT NULL DEFAULT 0,
    size INTEGER DEFAULT 0,
    mtime INTEGER NOT NULL,
    record_id TEXT,
    record TEXT,
    source_file TEXT
);";

/// The `nodes` indexes (no table) — deferred post-load to avoid paying
/// B-tree maintenance per INSERT during bulk parse.
///
/// `idx_parent_kind_ord` serves both directory listing (prefix on
/// `parent_nid`, children in source order) and [`resolve_path`]'s AST-segment
/// step (`parent_nid = ? AND kind_id = ?` ordered by `ord`).
///
/// `idx_source_file` keeps its pre-v5 shape: partial, because ley-line's
/// writers leave `source_file` NULL and a full index over a NULL-only column
/// would add pages per row without serving a query.
pub const NODES_INDEXES_DDL: &str = "\
CREATE INDEX IF NOT EXISTS idx_parent_kind_ord ON nodes(parent_nid, kind_id, ord);
CREATE INDEX IF NOT EXISTS idx_source_file ON nodes(source_file) WHERE source_file IS NOT NULL;";

/// Bulk path renderer: `v_node_path(nid, path)` for every `nodes` row.
///
/// The recursive member walks parents upward; the name of each hop comes
/// from `v_node_name`. Point lookups should use [`node_path`] (Rust) — a
/// recursive-CTE view cannot use the caller's `WHERE nid = ?` to prune the
/// walk, so selecting one row from this view still renders every row. The
/// view exists for bulk export, debugging, and consumers (mache) that want
/// the whole mapping in one scan.
pub const V_NODE_PATH_DDL: &str = "\
CREATE VIEW IF NOT EXISTS v_node_name AS
SELECT n.nid AS nid,
       CASE
         WHEN n.name_id IS NOT NULL THEN (SELECT text FROM names WHERE name_id = n.name_id)
         WHEN (SELECT COUNT(*) FROM nodes s
                WHERE s.parent_nid = n.parent_nid AND s.kind_id = n.kind_id) > 1
           THEN (SELECT raw_kind FROM kinds k WHERE k.kind_id = n.kind_id)
                || '_' ||
                (SELECT COUNT(*) FROM nodes s
                  WHERE s.parent_nid = n.parent_nid AND s.kind_id = n.kind_id
                    AND s.ord < n.ord)
         ELSE (SELECT raw_kind FROM kinds k WHERE k.kind_id = n.kind_id)
       END AS name
FROM nodes n;
CREATE VIEW IF NOT EXISTS v_node_path AS
WITH RECURSIVE walk(nid, path, cursor) AS (
  SELECT n.nid, '', n.nid FROM nodes n
  UNION ALL
  SELECT w.nid,
         CASE WHEN v.name = '' THEN w.path
              WHEN w.path = '' THEN v.name
              ELSE v.name || '/' || w.path END,
         p.parent_nid
  FROM walk w
  JOIN nodes p ON p.nid = w.cursor
  JOIN v_node_name v ON v.nid = w.cursor
)
SELECT nid, path FROM walk WHERE cursor IS NULL;";

// ---------------------------------------------------------------------------
// Schema creation
// ---------------------------------------------------------------------------

/// Create the interning tables, the `nodes` table, its indexes, and the
/// display views (idempotent), and seed the root directory.
///
/// Defined as the two-phase bulk path run back to back, rather than as its
/// own DDL batch. The batch it replaced (`NODES_DDL`) was a hand-maintained
/// copy of [`INTERN_TABLES_DDL`] + [`NODES_TABLE_DDL`] + [`NODES_INDEXES_DDL`]
/// that omitted the display views, so a caller who reached for the
/// "everything in one batch" constant got a schema whose readers all fail
/// with "no such table: v_node_name" — see bead `ley-line-open-b23c41`.
pub fn create_schema(conn: &Connection) -> Result<()> {
    create_nodes_table(conn)?;
    create_nodes_indexes(conn)?;
    Ok(())
}

/// Create the interning tables and the `nodes` table — no indexes, no
/// views. Pair with [`create_nodes_indexes`] (called post-`COMMIT`) for
/// bulk-load paths where index maintenance during INSERT dominates wall
/// clock. Seeds the root directory.
pub fn create_nodes_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(INTERN_TABLES_DDL)?;
    conn.execute_batch(INTERN_GUARDS_DDL)?;
    conn.execute_batch(NODES_TABLE_DDL)?;
    ensure_root_dir(conn)?;
    Ok(())
}

/// Create only the `nodes` indexes and display views. Idempotent.
pub fn create_nodes_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(NODES_INDEXES_DDL)?;
    conn.execute_batch(V_NODE_PATH_DDL)?;
    Ok(())
}

/// Seed `dirs` row 1 — the tree root (name "", parent NULL) — exactly once.
///
/// `INSERT OR IGNORE` keyed on the PRIMARY KEY, not the UNIQUE pair: SQLite
/// treats NULLs as distinct in UNIQUE indexes, so `(NULL, '')` would
/// otherwise insert a second root per call.
fn ensure_root_dir(conn: &Connection) -> Result<()> {
    let root_name = intern_name(conn, "")?;
    conn.execute(
        "INSERT OR IGNORE INTO dirs (dir_id, parent_dir_id, name_id) VALUES (1, NULL, ?1)",
        [root_name],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Interning
// ---------------------------------------------------------------------------

/// Intern a path component (dir or file name). Returns its stable `name_id`.
pub fn intern_name(conn: &Connection, text: &str) -> Result<NameId> {
    conn.execute("INSERT OR IGNORE INTO names (text) VALUES (?1)", [text])?;
    conn.query_row("SELECT name_id FROM names WHERE text = ?1", [text], |r| {
        r.get(0)
    })
    .context("names row must exist after INSERT OR IGNORE")
}

/// Intern a tree-sitter kind under its language. Returns its stable
/// `kind_id`.
pub fn intern_kind(conn: &Connection, lang: &str, raw_kind: &str) -> Result<KindId> {
    conn.execute(
        "INSERT OR IGNORE INTO kinds (lang, raw_kind) VALUES (?1, ?2)",
        params![lang, raw_kind],
    )?;
    conn.query_row(
        "SELECT kind_id FROM kinds WHERE lang = ?1 AND raw_kind = ?2",
        params![lang, raw_kind],
        |r| r.get(0),
    )
    .context("kinds row must exist after INSERT OR IGNORE")
}

/// Intern the directory chain of `dir_path` (e.g. `"a/b/c"`; `""` is the
/// root) and return the leaf `dir_id`. Creates missing links; existing
/// links keep their ids.
pub fn intern_dir_chain(conn: &Connection, dir_path: &str) -> Result<DirId> {
    let mut cur = DirId::ROOT;
    if dir_path.is_empty() {
        return Ok(cur);
    }
    for comp in dir_path.split('/') {
        let name_id = intern_name(conn, comp)?;
        conn.execute(
            "INSERT OR IGNORE INTO dirs (parent_dir_id, name_id) VALUES (?1, ?2)",
            params![cur, name_id],
        )?;
        cur = conn
            .query_row(
                "SELECT dir_id FROM dirs WHERE parent_dir_id = ?1 AND name_id = ?2",
                params![cur, name_id],
                |r| r.get(0),
            )
            .context("dirs row must exist after INSERT OR IGNORE")?;
    }
    Ok(cur)
}

/// Look up or create the `file_id` for `rel_path` (a `/`-separated path
/// relative to the tree root). Append-only: a path parses to the same
/// `file_id` for the life of the arena, and ids are never reused.
pub fn ensure_file_id(conn: &Connection, rel_path: &str) -> Result<FileId> {
    let (dir_path, file_name) = match rel_path.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", rel_path),
    };
    let dir_id = intern_dir_chain(conn, dir_path)?;
    let name_id = intern_name(conn, file_name)?;
    conn.execute(
        "INSERT OR IGNORE INTO files (dir_id, name_id) VALUES (?1, ?2)",
        params![dir_id, name_id],
    )?;
    conn.query_row(
        "SELECT file_id FROM files WHERE dir_id = ?1 AND name_id = ?2",
        params![dir_id, name_id],
        |r| r.get(0),
    )
    .context("files row must exist after INSERT OR IGNORE")
}

/// Intern the directory chain of `file_rel_path`'s parent and make sure a
/// presentation row exists in `nodes` for the root and every link (negative
/// nids, `INSERT OR IGNORE` so an existing dir row keeps its mtime).
/// Returns the leaf `dir_id` — the file node's parent is `dir_nid` of it.
pub fn ensure_dir_nodes(conn: &Connection, file_rel_path: &str, mtime: i64) -> Result<DirId> {
    let dir_path = file_rel_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let root_name = intern_name(conn, "")?;
    conn.execute(
        "INSERT OR IGNORE INTO nodes (nid, parent_nid, name_id, kind, ord, mtime, record) \
         VALUES (?1, NULL, ?2, 1, 0, ?3, '')",
        params![dir_nid(DirId::ROOT), root_name, mtime],
    )?;
    let mut cur = DirId::ROOT;
    if dir_path.is_empty() {
        return Ok(cur);
    }
    for comp in dir_path.split('/') {
        let name_id = intern_name(conn, comp)?;
        conn.execute(
            "INSERT OR IGNORE INTO dirs (parent_dir_id, name_id) VALUES (?1, ?2)",
            params![cur, name_id],
        )?;
        let next: DirId = conn
            .query_row(
                "SELECT dir_id FROM dirs WHERE parent_dir_id = ?1 AND name_id = ?2",
                params![cur, name_id],
                |r| r.get(0),
            )
            .context("dirs row must exist after INSERT OR IGNORE")?;
        conn.execute(
            "INSERT OR IGNORE INTO nodes (nid, parent_nid, name_id, kind, ord, mtime, record) \
             VALUES (?1, ?2, ?3, 1, 0, ?4, '')",
            params![dir_nid(next), dir_nid(cur), name_id, mtime],
        )?;
        cur = next;
    }
    Ok(cur)
}

/// The `dir_id` of each directory on `dir_path`, outermost first and
/// without the root, if the arena has ever interned all of them. Empty for
/// `""`.
pub fn lookup_dir_chain(conn: &Connection, dir_path: &str) -> Result<Option<Vec<DirId>>> {
    let mut chain = Vec::new();
    if dir_path.is_empty() {
        return Ok(Some(chain));
    }
    let mut cur = DirId::ROOT;
    for comp in dir_path.split('/') {
        let next: Option<DirId> = conn
            .query_row(
                "SELECT d.dir_id FROM dirs d JOIN names n ON n.name_id = d.name_id \
                 WHERE d.parent_dir_id = ?1 AND n.text = ?2",
                params![cur, comp],
                |r| r.get(0),
            )
            .optional()?;
        let Some(next) = next else {
            return Ok(None);
        };
        chain.push(next);
        cur = next;
    }
    Ok(Some(chain))
}

/// The `file_id` of `rel_path`, if the arena has ever parsed it.
pub fn lookup_file_id(conn: &Connection, rel_path: &str) -> Result<Option<FileId>> {
    let (dir_path, file_name) = match rel_path.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", rel_path),
    };
    let Some(chain) = lookup_dir_chain(conn, dir_path)? else {
        return Ok(None);
    };
    let cur = chain.last().copied().unwrap_or(DirId::ROOT);
    conn.query_row(
        "SELECT f.file_id FROM files f JOIN names n ON n.name_id = f.name_id \
         WHERE f.dir_id = ?1 AND n.text = ?2",
        params![cur, file_name],
        |r| r.get(0),
    )
    .optional()
    .map_err(Into::into)
}

// ---------------------------------------------------------------------------
// Row insert
// ---------------------------------------------------------------------------

/// Insert a single node row.
///
/// `INSERT OR REPLACE` keeps the pre-v5 upsert contract: re-parsing the
/// same tree rewrites rows in place, and a changed file simply replaces its
/// range.
#[allow(clippy::too_many_arguments)]
pub fn insert_node(
    conn: &Connection,
    nid: Nid,
    parent_nid: Option<Nid>,
    name_id: Option<NameId>,
    kind_id: Option<KindId>,
    kind: i32,
    ord: i64,
    size: i64,
    mtime: i64,
    record: &str,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO nodes (nid, parent_nid, name_id, kind_id, kind, ord, size, mtime, record) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![nid, parent_nid, name_id, kind_id, kind, ord, size, mtime, record],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Display: nid → path, path → nid
// ---------------------------------------------------------------------------

/// Render one node's display name — the interned text for filesystem rows,
/// `{raw_kind}[_{k}]` for AST rows (`needs_suffix` parity with the pre-v5
/// writer: suffixed iff the parent has >1 child of this kind; `k` is the
/// rank among same-kind siblings ordered by `ord`, 0-based).
fn node_display_name(conn: &Connection, nid: Nid) -> Result<Option<String>> {
    type NodeNameRow = (Option<Nid>, Option<NameId>, Option<KindId>, i64);
    // Every statement here is prepared through the connection's statement
    // cache: a FUSE op resolves a path segment by segment and renders names
    // hop by hop, so an uncached prepare per call compiled 10-15 statements
    // per `getattr` (bead `ley-line-open-c6cbb4`).
    let row: Option<NodeNameRow> = conn
        .prepare_cached("SELECT parent_nid, name_id, kind_id, ord FROM nodes WHERE nid = ?1")?
        .query_row([nid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    let Some((parent_nid, name_id, kind_id, ord)) = row else {
        return Ok(None);
    };
    if let Some(name_id) = name_id {
        let text: String = conn
            .prepare_cached("SELECT text FROM names WHERE name_id = ?1")?
            .query_row([name_id], |r| r.get(0))?;
        return Ok(Some(text));
    }
    let Some(kind_id) = kind_id else {
        bail!("nodes row {nid} has neither name_id nor kind_id");
    };
    let raw_kind: String = conn
        .prepare_cached("SELECT raw_kind FROM kinds WHERE kind_id = ?1")?
        .query_row([kind_id], |r| r.get(0))?;
    let same_kind: i64 = conn
        .prepare_cached("SELECT COUNT(*) FROM nodes WHERE parent_nid IS ?1 AND kind_id = ?2")?
        .query_row(params![parent_nid, kind_id], |r| r.get(0))?;
    if same_kind > 1 {
        let rank: i64 = conn
            .prepare_cached(
                "SELECT COUNT(*) FROM nodes WHERE parent_nid IS ?1 AND kind_id = ?2 AND ord < ?3",
            )?
            .query_row(params![parent_nid, kind_id, ord], |r| r.get(0))?;
        Ok(Some(format!("{raw_kind}_{rank}")))
    } else {
        Ok(Some(raw_kind))
    }
}

/// Memoised nid → display path renderer for bulk exports.
///
/// Renders each node's path once and each ANCESTOR once, whatever the
/// number of rows that share it: a path is its parent's memoised path plus
/// the node's own display name, so an export over a whole arena costs one
/// name lookup per distinct node and no per-row tree walk. This is the bulk
/// counterpart of [`node_path`]; the `v_node_path` view is not — a
/// recursive view cannot take the caller's row set as its anchor, so
/// joining it renders every node in the arena and materialises the result
/// (bead `ley-line-open-c6be90`).
#[derive(Default)]
pub struct PathRenderer {
    paths: std::collections::HashMap<Nid, Option<String>>,
}

impl PathRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    /// The display path of `nid`, or `None` when `nid` (or an ancestor) has
    /// no `nodes` row. Memoised for every nid it visits.
    pub fn path(&mut self, conn: &Connection, nid: Nid) -> Result<Option<String>> {
        if let Some(hit) = self.paths.get(&nid) {
            return Ok(hit.clone());
        }
        let Some(name) = node_display_name(conn, nid)? else {
            self.paths.insert(nid, None);
            return Ok(None);
        };
        let parent: Option<Nid> = conn
            .prepare_cached("SELECT parent_nid FROM nodes WHERE nid = ?1")?
            .query_row([nid], |r| r.get::<_, Option<Nid>>(0))
            .optional()?
            .flatten();
        // Only the root directory has an empty name, and it has no parent,
        // so a child's name is never empty here.
        let rendered = match parent {
            None => Some(name),
            Some(parent) => match self.path(conn, parent)? {
                None => None,
                Some(prefix) if prefix.is_empty() => Some(name),
                Some(prefix) => Some(format!("{prefix}/{name}")),
            },
        };
        self.paths.insert(nid, rendered.clone());
        Ok(rendered)
    }
}

/// Render a nid's full display path (`""` for the root directory), walking
/// `parent_nid` upward. Point-lookup counterpart of [`V_NODE_PATH_DDL`].
pub fn node_path(conn: &Connection, nid: Nid) -> Result<Option<String>> {
    let mut segments: Vec<String> = Vec::new();
    let mut cursor = Some(nid);
    while let Some(cur) = cursor {
        let Some(name) = node_display_name(conn, cur)? else {
            // Dangling parent chain, or `nid` not in `nodes` at all.
            return Ok(None);
        };
        if !name.is_empty() {
            segments.push(name);
        }
        cursor = conn
            .prepare_cached("SELECT parent_nid FROM nodes WHERE nid = ?1")?
            .query_row([cur], |r| r.get::<_, Option<Nid>>(0))
            .optional()?
            .flatten();
    }
    segments.reverse();
    Ok(Some(segments.join("/")))
}

/// Resolve a display path back to its nid — the inverse of [`node_path`].
///
/// Walks `dirs`/`files` by interned name while the prefix names filesystem
/// levels, then AST segments by the `{raw_kind}[_{k}]` scheme. For an AST
/// segment the singleton form is tried first (a segment that IS a raw kind
/// with exactly one such child); otherwise the trailing `_{k}` splits off as
/// the same-kind rank. `""` resolves to the root directory's nid.
pub fn resolve_path(conn: &Connection, path: &str) -> Result<Option<Nid>> {
    if path.is_empty() {
        return Ok(Some(dir_nid(DirId::ROOT)));
    }
    // Longest filesystem prefix: descend dirs while components match; at
    // each level, a matching file switches the walk into nid space.
    let comps: Vec<&str> = path.split('/').collect();
    let mut dir_id = DirId::ROOT;
    let mut i = 0;
    let mut node: Option<Nid> = None;
    while i < comps.len() {
        let comp = comps[i];
        // A file at the current level?
        let file: Option<FileId> = conn
            .prepare_cached(
                "SELECT f.file_id FROM files f JOIN names n ON n.name_id = f.name_id \
                 WHERE f.dir_id = ?1 AND n.text = ?2",
            )?
            .query_row(params![dir_id, comp], |r| r.get(0))
            .optional()?;
        if let Some(file_id) = file {
            node = Some(file_nid(file_id, 0));
            i += 1;
            break;
        }
        // A subdirectory?
        let sub: Option<DirId> = conn
            .prepare_cached(
                "SELECT d.dir_id FROM dirs d JOIN names n ON n.name_id = d.name_id \
                 WHERE d.parent_dir_id = ?1 AND n.text = ?2",
            )?
            .query_row(params![dir_id, comp], |r| r.get(0))
            .optional()?;
        match sub {
            Some(d) => {
                dir_id = d;
                i += 1;
            }
            None => return Ok(None),
        }
    }
    let mut cur = match node {
        Some(n) => n,
        // Path named a directory.
        None => return Ok(Some(dir_nid(dir_id))),
    };
    // AST segments.
    for comp in &comps[i..] {
        let next = resolve_ast_segment(conn, cur, comp)?;
        match next {
            Some(n) => cur = n,
            None => return Ok(None),
        }
    }
    Ok(Some(cur))
}

/// Resolve one `{raw_kind}[_{k}]` segment under `parent_nid`.
fn resolve_ast_segment(conn: &Connection, parent_nid: Nid, segment: &str) -> Result<Option<Nid>> {
    // Singleton form: the segment is a raw kind with EXACTLY one such child
    // (the writer only renders the bare kind in that case — a bare kind with
    // multiple children cannot be a rendered name, so it is not a match).
    let singleton: Option<Nid> = conn
        .prepare_cached(
            "SELECT CASE WHEN COUNT(*) = 1 THEN MIN(n.nid) END \
             FROM nodes n JOIN kinds k ON k.kind_id = n.kind_id \
             WHERE n.parent_nid = ?1 AND k.raw_kind = ?2",
        )?
        .query_row(params![parent_nid, segment], |r| r.get(0))
        .optional()?
        .flatten();
    if let Some(nid) = singleton {
        return Ok(Some(nid));
    }
    // Suffixed form: split the trailing `_{k}`. Raw kinds contain
    // underscores, so only the LAST underscore with an all-digit tail is a
    // candidate rank.
    let Some((kind, rank_str)) = segment.rsplit_once('_') else {
        return Ok(None);
    };
    if rank_str.is_empty() || !rank_str.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    // All digits, but possibly more than an i64 holds: that names no
    // sibling, so it resolves to nothing rather than to an OFFSET fallback.
    let Ok(rank) = rank_str.parse::<i64>() else {
        return Ok(None);
    };
    conn.prepare_cached(
        "SELECT n.nid FROM nodes n JOIN kinds k ON k.kind_id = n.kind_id \
         WHERE n.parent_nid = ?1 AND k.raw_kind = ?2 \
         ORDER BY n.ord LIMIT 1 OFFSET ?3",
    )?
    .query_row(params![parent_nid, kind, rank], |r| r.get(0))
    .optional()
    .map_err(Into::into)
}

// ---------------------------------------------------------------------------
// File-keyed rows: the one owner of "delete a file's rows" and "move them"
// ---------------------------------------------------------------------------
//
// Three modules used to decide what "a file's rows" are: `leyline-ts`'s
// `delete_file_rows` knew the full list, `leyline-fs`'s mount `rm`/`mv`
// touched `nodes` alone (leaving `_ast`, `node_refs`, `node_defs` and `_lsp*`
// pointing at the dead or old nid range), and `reproject`
// cleared three tables for the WHOLE arena before re-projecting one file
// (beads `ley-line-open-af3817`, `ley-line-open-2b6444`). This crate owns
// the nid encoding, every crate above depends on it without a feature
// flag, so the list and both operations live here.

/// How a projection table is keyed by a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKey {
    /// Rows whose `nid` lies in the file's range. `extra_nid_columns` are
    /// further nid columns that point into the same file and move with it
    /// (`parent_nid`, `container_nid`, `referrer_nid`); each is shifted only
    /// where it lies in the range, because it may also point elsewhere.
    NidRange {
        extra_nid_columns: &'static [&'static str],
    },
    /// Rows carrying the file's rel path in a TEXT column.
    SourcePath { column: &'static str },
}

/// One projection table keyed by a file.
#[derive(Debug, Clone, Copy)]
pub struct FileKeyedTable {
    pub name: &'static str,
    pub key: FileKey,
}

const fn keyed(name: &'static str, key: FileKey) -> FileKeyedTable {
    FileKeyedTable { name, key }
}

const fn by_nid(name: &'static str, extra_nid_columns: &'static [&'static str]) -> FileKeyedTable {
    keyed(name, FileKey::NidRange { extra_nid_columns })
}

/// Every table whose rows belong to a file, with how. The parser, the
/// mount, the LSP pass and the pointer store all write into this set; a
/// table missing from it is a row that outlives its file. Which tables
/// exist depends on which writer built the arena (the single-file
/// projector creates neither `node_refs` nor `_imports`; the LSP pass and
/// the pointer store are optional), so every entry is probed and an absent
/// table is simply one with no rows to touch — the probe's own failure is
/// still an error.
pub const FILE_KEYED_TABLES: &[FileKeyedTable] = &[
    by_nid("nodes", &["parent_nid"]),
    by_nid("_ast", &[]),
    by_nid("node_refs", &["container_nid"]),
    by_nid("node_defs", &["container_nid"]),
    // LSP enrichment tables exist only once the pass has run.
    by_nid("_lsp", &[]),
    by_nid("_lsp_defs", &[]),
    // `_lsp_refs.nid` is the TARGET definition (any file); `referrer_nid`
    // is the site. Each column is keyed on its own.
    by_nid("_lsp_refs", &["referrer_nid"]),
    by_nid("_lsp_hover", &[]),
    by_nid("_lsp_completions", &[]),
    keyed("_source", FileKey::SourcePath { column: "id" }),
    keyed(
        "_imports",
        FileKey::SourcePath {
            column: "source_id",
        },
    ),
    // `_cfg` (`leyline-ts` `cfg.rs`; filled only by callers of
    // `emit_cfg_for_source`, never by the parse): keyed by rel path.
    keyed(
        "_cfg",
        FileKey::SourcePath {
            column: "source_id",
        },
    ),
];

/// Whether `name` exists as a table on this connection. Returns the
/// error instead of folding it into `false`: a probe that cannot run is
/// not evidence of absence, and the callers that want "treat as absent"
/// say so at the call site.
pub fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |r| r.get(0),
    )
}

/// The tables in [`FILE_KEYED_TABLES`] that exist on `conn`.
fn present_file_keyed_tables(conn: &Connection) -> Result<Vec<&'static FileKeyedTable>> {
    let mut out = Vec::with_capacity(FILE_KEYED_TABLES.len());
    for t in FILE_KEYED_TABLES {
        if table_exists(conn, t.name)? {
            out.push(t);
        }
    }
    Ok(out)
}

/// Delete every row that belongs to the file at `rel_path`, in every table
/// that carries one. Node-level tables are cleared by nid range (a primary
/// key range SEARCH); path-keyed tables by the rel path. A path the arena
/// never interned owns no node rows, so only the path-keyed tables are
/// touched. The `files` interning row is deliberately kept: file_id
/// assignment is append-only, so a re-created path re-binds to its old id
/// and a dead id is never reused by an unrelated file.
pub fn delete_file_rows(conn: &Connection, rel_path: &str) -> Result<()> {
    let file_id = lookup_file_id(conn, rel_path)?;
    delete_file_rows_keyed(conn, file_id, rel_path)
}

/// [`delete_file_rows`] addressed by `file_id`, for callers that hold a
/// nid rather than a path (the mount's `rm` of a file or a directory
/// subtree). The rel path the path-keyed tables need is read from
/// `_source`, falling back to the tree; a file with neither owns no
/// path-keyed rows.
pub fn delete_file_rows_by_id(conn: &Connection, file_id: FileId) -> Result<()> {
    let rel_path = match source_rel_path(conn, file_id)? {
        Some(p) => Some(p),
        None => node_path(conn, file_nid(file_id, 0))?,
    };
    delete_file_rows_keyed(conn, Some(file_id), rel_path.as_deref().unwrap_or(""))
}

/// The rel path `_source` records for `file_id`, or `None` when the arena
/// has no `_source` table (a `nodes`-only mount fixture) or no row.
fn source_rel_path(conn: &Connection, file_id: FileId) -> Result<Option<String>> {
    if !table_exists(conn, "_source")? {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT id FROM _source WHERE file_id = ?1",
            [file_id],
            |r| r.get(0),
        )
        .optional()?)
}

fn delete_file_rows_keyed(
    conn: &Connection,
    file_id: Option<FileId>,
    rel_path: &str,
) -> Result<()> {
    for t in present_file_keyed_tables(conn)? {
        match (t.key, file_id) {
            (FileKey::NidRange { .. }, Some(file_id)) => {
                let (lo, hi) = file_nid_range(file_id);
                conn.execute(
                    &format!("DELETE FROM {} WHERE nid BETWEEN ?1 AND ?2", t.name),
                    params![lo, hi],
                )?;
            }
            (FileKey::SourcePath { column }, _) => {
                conn.execute(
                    &format!("DELETE FROM {} WHERE {column} = ?1", t.name),
                    [rel_path],
                )?;
            }
            (FileKey::NidRange { .. }, None) => {}
        }
    }
    Ok(())
}

/// Re-key every row of the file at `old_rel` onto the file at `new_rel`,
/// interning `new_rel` if it is new, and return the new `file_id`. Every
/// nid column in [`FILE_KEYED_TABLES`] that lies in the old range moves
/// to the same ordinal in the new range; `file_id` and rel-path columns
/// are rewritten. The file node's own `parent_nid`/`name_id` are the
/// caller's (the mount knows the destination directory).
pub fn move_file_rows(conn: &Connection, old_rel: &str, new_rel: &str) -> Result<FileId> {
    let old_file_id = lookup_file_id(conn, old_rel)?
        .with_context(|| format!("move of a file the arena never interned: {old_rel}"))?;
    let new_file_id = ensure_file_id(conn, new_rel)?;
    if new_file_id == old_file_id {
        return Ok(new_file_id);
    }
    let (lo, hi) = file_nid_range(old_file_id);
    let (new_lo, _) = file_nid_range(new_file_id);
    for t in present_file_keyed_tables(conn)? {
        match t.key {
            FileKey::NidRange { extra_nid_columns } => {
                // The new range is a fresh file_id's, so it is empty and the
                // primary-key rewrite cannot collide.
                for column in std::iter::once(&"nid").chain(extra_nid_columns.iter()) {
                    conn.execute(
                        &format!(
                            "UPDATE {} SET {column} = {column} - ?1 + ?3 \
                             WHERE {column} BETWEEN ?1 AND ?2",
                            t.name
                        ),
                        params![lo, hi, new_lo],
                    )?;
                }
            }
            FileKey::SourcePath { column } => {
                conn.execute(
                    &format!("UPDATE {} SET {column} = ?1 WHERE {column} = ?2", t.name),
                    params![new_rel, old_rel],
                )?;
            }
        }
    }
    Ok(new_file_id)
}

/// After a directory is re-parented or renamed in `dirs`, rewrite the
/// rel-path columns of every file beneath it to the path the tree now
/// spells. Node rows need nothing: a file's nid range is its `file_id`,
/// which a directory move does not change.
pub fn refresh_source_paths_under_dir(conn: &Connection, dir_id: DirId) -> Result<()> {
    if !table_exists(conn, "_source")? {
        // A nodes-only arena (mount fixtures, pre-parse live dbs) has no
        // rel-path columns to keep in step.
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "WITH RECURSIVE sub(dir_id) AS ( \
             SELECT ?1 \
             UNION ALL \
             SELECT d.dir_id FROM dirs d JOIN sub s ON d.parent_dir_id = s.dir_id) \
         SELECT f.file_id FROM files f JOIN sub s ON f.dir_id = s.dir_id",
    )?;
    let file_ids: Vec<FileId> = stmt
        .query_map([dir_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let path_tables: Vec<&FileKeyedTable> = present_file_keyed_tables(conn)?
        .into_iter()
        .filter(|t| matches!(t.key, FileKey::SourcePath { .. }))
        .collect();
    for file_id in file_ids {
        let Some(new_rel) = node_path(conn, file_nid(file_id, 0))? else {
            continue;
        };
        let Some(old_rel) = source_rel_path(conn, file_id)? else {
            continue;
        };
        if old_rel == new_rel {
            continue;
        }
        for t in &path_tables {
            let FileKey::SourcePath { column } = t.key else {
                unreachable!("filtered to SourcePath above");
            };
            conn.execute(
                &format!("UPDATE {} SET {column} = ?1 WHERE {column} = ?2", t.name),
                params![new_rel, old_rel],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        conn
    }

    /// `nodes.record` stores numeric-looking tokens verbatim: a leading-zero
    /// literal, a markdown ordered-list marker and an identifier all read
    /// back as TEXT with their exact bytes. A NUMERIC-affinity column type
    /// (`record JSON`) coerced the first two (bead `ley-line-open-f7966d`).
    #[test]
    fn nodes_record_stores_numeric_tokens_verbatim() {
        let conn = Connection::open_in_memory().unwrap();
        create_nodes_table(&conn).unwrap();
        let mut nids = Vec::new();
        for (file, ordinal, record) in [
            ("a.rs", 1, "main"),
            ("a.rs", 2, "007"),
            ("README.md", 1, "1. "),
        ] {
            let file_id = ensure_file_id(&conn, file).unwrap();
            ensure_dir_nodes(&conn, file, 7).unwrap();
            let nid = file_nid(file_id, ordinal);
            insert_node(
                &conn,
                nid,
                Some(file_nid(file_id, 0)),
                None,
                None,
                0,
                ordinal,
                record.len() as i64,
                7,
                record,
            )
            .unwrap();
            nids.push((nid, record));
        }

        let coerced: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE typeof(record) <> 'text'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(coerced, 0, "every record must read back as text");
        for (nid, expected) in nids {
            let stored: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(record AS BLOB) FROM nodes WHERE nid = ?1",
                    [nid],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                stored,
                expected.as_bytes(),
                "nid {nid} round-trips verbatim"
            );
        }
    }

    // ── nid scheme ─────────────────────────────────────────────────────

    #[test]
    fn bound_param_ceiling_is_the_linked_sqlite_s_ceiling() {
        // The constant is only true of the SQLite this workspace links. Prove
        // it against that library, not against a comment: a statement with
        // exactly SQLITE_MAX_BOUND_PARAMS placeholders prepares, one more is
        // refused with "too many SQL variables". A bumped or down-tuned
        // bundled build moves this test, which is the point.
        let conn = mem();
        let sql = |n: usize| {
            let marks = std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",");
            format!("SELECT 1 WHERE 1 IN ({marks})")
        };
        conn.prepare(&sql(SQLITE_MAX_BOUND_PARAMS))
            .expect("SQLITE_MAX_BOUND_PARAMS placeholders must prepare");
        let err = conn
            .prepare(&sql(SQLITE_MAX_BOUND_PARAMS + 1))
            .expect_err("one placeholder past the ceiling must be refused");
        assert!(
            err.to_string().contains("too many SQL variables"),
            "unexpected refusal: {err}"
        );
    }

    /// A file-keyed fixture: `_ast` (nid-keyed) and `_imports` (path-keyed)
    /// rows for `a.go` and `b.go`, the two key shapes `FILE_KEYED_TABLES`
    /// knows.
    fn file_keyed_fixture() -> (Connection, FileId, FileId) {
        let conn = mem();
        conn.execute_batch(
            "CREATE TABLE _ast (nid INTEGER PRIMARY KEY);
             CREATE TABLE _imports (alias TEXT, path TEXT, source_id TEXT);",
        )
        .unwrap();
        let a = ensure_file_id(&conn, "a.go").unwrap();
        let b = ensure_file_id(&conn, "b.go").unwrap();
        for (fid, rel) in [(a, "a.go"), (b, "b.go")] {
            for ord in 0..3 {
                conn.execute("INSERT INTO _ast (nid) VALUES (?1)", [file_nid(fid, ord)])
                    .unwrap();
            }
            conn.execute(
                "INSERT INTO _imports (alias, path, source_id) VALUES ('f', 'fmt', ?1)",
                [rel],
            )
            .unwrap();
        }
        (conn, a, b)
    }

    fn ast_rows_of(conn: &Connection, fid: FileId) -> i64 {
        let (lo, hi) = file_nid_range(fid);
        conn.query_row(
            "SELECT count(*) FROM _ast WHERE nid BETWEEN ?1 AND ?2",
            [lo, hi],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn imports_of(conn: &Connection, rel: &str) -> i64 {
        conn.query_row(
            "SELECT count(*) FROM _imports WHERE source_id = ?1",
            [rel],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn delete_file_rows_clears_both_key_shapes_for_that_file_only() {
        let (conn, a, b) = file_keyed_fixture();
        delete_file_rows(&conn, "a.go").unwrap();
        assert_eq!(ast_rows_of(&conn, a), 0, "a.go's nid range is cleared");
        assert_eq!(imports_of(&conn, "a.go"), 0, "a.go's path rows are cleared");
        assert_eq!(ast_rows_of(&conn, b), 3, "b.go is untouched");
        assert_eq!(imports_of(&conn, "b.go"), 1, "b.go is untouched");
    }

    #[test]
    fn move_file_rows_rekeys_both_shapes_and_returns_the_new_file_id() {
        let (conn, _a, b) = file_keyed_fixture();
        let moved = move_file_rows(&conn, "b.go", "c.go").unwrap();
        assert_eq!(Some(moved), lookup_file_id(&conn, "c.go").unwrap());
        assert_ne!(moved, b);
        assert_eq!(
            ast_rows_of(&conn, moved),
            3,
            "the rows land in c.go's range"
        );
        assert_eq!(ast_rows_of(&conn, b), 0, "and leave b.go's");
        assert_eq!(imports_of(&conn, "c.go"), 1);
        assert_eq!(imports_of(&conn, "b.go"), 0);
    }

    /// A directory rename re-spells the rel-path columns of every file
    /// beneath it, and only those.
    #[test]
    fn refresh_source_paths_under_dir_follows_a_directory_rename() {
        let conn = mem();
        conn.execute_batch(
            "CREATE TABLE _source (id TEXT PRIMARY KEY, file_id INTEGER);
             CREATE TABLE _imports (alias TEXT, path TEXT, source_id TEXT);",
        )
        .unwrap();
        for rel in ["a/x.go", "c/y.go"] {
            let fid = ensure_file_id(&conn, rel).unwrap();
            let dir = ensure_dir_nodes(&conn, rel, 1).unwrap();
            let name = intern_name(&conn, rel.rsplit_once('/').unwrap().1).unwrap();
            let parent = Some(dir_nid(dir));
            insert_node(
                &conn,
                file_nid(fid, 0),
                parent,
                Some(name),
                None,
                0,
                0,
                0,
                1,
                "",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO _source (id, file_id) VALUES (?1, ?2)",
                params![rel, fid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO _imports (alias, path, source_id) VALUES ('f', 'fmt', ?1)",
                [rel],
            )
            .unwrap();
        }
        let a = intern_dir_chain(&conn, "a").unwrap();
        let b = intern_name(&conn, "b").unwrap();
        conn.execute(
            "UPDATE dirs SET name_id = ?1 WHERE dir_id = ?2",
            params![b, a],
        )
        .unwrap();
        conn.execute(
            "UPDATE nodes SET name_id = ?1 WHERE nid = ?2",
            params![b, dir_nid(a)],
        )
        .unwrap();

        refresh_source_paths_under_dir(&conn, a).unwrap();

        let ids: Vec<String> = conn
            .prepare("SELECT id FROM _source ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(ids, ["b/x.go", "c/y.go"]);
        assert_eq!(imports_of(&conn, "b/x.go"), 1);
        assert_eq!(imports_of(&conn, "a/x.go"), 0);
        assert_eq!(imports_of(&conn, "c/y.go"), 1, "a sibling dir is untouched");
    }

    #[test]
    fn nid_scheme_round_trips_and_partitions() {
        let (f3, f4) = (FileId::from_raw(3), FileId::from_raw(4));
        let nid = file_nid(f3, 41);
        assert_eq!(
            nid.get(),
            (3 << NID_ORDINAL_BITS) | 41,
            "encoding unchanged"
        );
        assert_eq!(nid_file_id(nid), Some(f3));
        assert_eq!(nid_ordinal(nid), Some(41));
        assert_eq!(nid_dir_id(nid), None);

        let d = dir_nid(DirId::from_raw(7));
        assert_eq!(d.get(), -7, "dirs live in negative space");
        assert_eq!(nid_dir_id(d), Some(DirId::from_raw(7)));
        assert_eq!(nid_file_id(d), None);
        assert_eq!(nid_ordinal(d), None);
        // Zero is the non-negative side: never a directory.
        let zero = Nid::from_raw(0);
        assert_eq!(nid_dir_id(zero), None);
        assert_eq!(nid_file_id(zero), Some(FileId::from_raw(0)));

        // The range of file f ends exactly one below file f+1's base —
        // an off-by-one here is the failure F4d's trap exists to catch.
        let (lo, hi) = file_nid_range(f3);
        assert_eq!(lo, file_nid(f3, 0));
        assert_eq!(hi, file_nid(f3, NID_ORDINAL_MASK));
        assert_eq!(hi.get() + 1, file_nid(f4, 0).get());
    }

    // ── schema + interning ─────────────────────────────────────────────

    /// Bead `ley-line-open-80f037` F9: the interning tables are append-only
    /// in the database, not only in prose. A DELETE, or an UPDATE that
    /// changes a row's id, is refused, so no writer can let SQLite reuse a
    /// `file_id` and re-bind a dead file's nid range. A directory rename,
    /// which keeps the id, still works.
    #[test]
    fn interning_tables_refuse_delete_and_renumbering() {
        let conn = mem();
        let fid = ensure_file_id(&conn, "src/a.go").unwrap();
        intern_kind(&conn, "go", "identifier").unwrap();
        for (table, id) in [
            ("names", "name_id"),
            ("kinds", "kind_id"),
            ("dirs", "dir_id"),
            ("files", "file_id"),
        ] {
            let del = conn
                .execute(&format!("DELETE FROM {table}"), [])
                .expect_err("DELETE must be refused");
            assert!(del.to_string().contains("append-only"), "{table}: {del}");
            let renumber = conn
                .execute(&format!("UPDATE {table} SET {id} = {id} + 1000"), [])
                .expect_err("an id-changing UPDATE must be refused");
            assert!(
                renumber.to_string().contains("append-only"),
                "{table}: {renumber}"
            );
            let rows: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert!(rows > 0, "{table} lost rows");
        }
        // Same-id UPDATE (a rename) is the documented one-row operation.
        let new_name = intern_name(&conn, "b.go").unwrap();
        conn.execute(
            "UPDATE files SET name_id = ?1 WHERE file_id = ?2",
            params![new_name, fid],
        )
        .unwrap();
        assert_eq!(ensure_file_id(&conn, "src/b.go").unwrap(), fid);
    }

    #[test]
    fn create_schema_is_idempotent() {
        let conn = mem();
        create_schema(&conn).unwrap();
        // Exactly one root even after repeated creation: the UNIQUE pair
        // cannot pin (NULL, "") so the PK seed must.
        let roots: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dirs WHERE parent_dir_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(roots, 1);
    }

    #[test]
    fn interning_is_stable_and_deduplicating() {
        let conn = mem();
        let a = intern_name(&conn, "src").unwrap();
        let b = intern_name(&conn, "src").unwrap();
        let c = intern_name(&conn, "lib").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);

        let k1 = intern_kind(&conn, "go", "identifier").unwrap();
        let k2 = intern_kind(&conn, "go", "identifier").unwrap();
        let k3 = intern_kind(&conn, "python", "identifier").unwrap();
        assert_eq!(k1, k2);
        assert_ne!(k1, k3, "kinds are interned per language");
    }

    #[test]
    fn dir_chain_reuses_shared_prefixes() {
        let conn = mem();
        let abc = intern_dir_chain(&conn, "a/b/c").unwrap();
        let abd = intern_dir_chain(&conn, "a/b/d").unwrap();
        let abc2 = intern_dir_chain(&conn, "a/b/c").unwrap();
        assert_eq!(abc, abc2);
        assert_ne!(abc, abd);
        // Three links for a/b/c plus one for d plus the root.
        let dirs: i64 = conn
            .query_row("SELECT COUNT(*) FROM dirs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dirs, 5);
    }

    #[test]
    fn file_ids_are_stable_and_never_reused() {
        let conn = mem();
        let a = ensure_file_id(&conn, "src/a.go").unwrap();
        let b = ensure_file_id(&conn, "src/b.go").unwrap();
        assert_ne!(a, b);
        assert_eq!(ensure_file_id(&conn, "src/a.go").unwrap(), a);
        assert_eq!(lookup_file_id(&conn, "src/a.go").unwrap(), Some(a));
        assert_eq!(lookup_file_id(&conn, "src/zzz.go").unwrap(), None);

        // Append-only: `files` rows are never deleted, so the max id only
        // grows and a re-created path re-binds to its old id.
        let c = ensure_file_id(&conn, "src/c.go").unwrap();
        assert!(c > b);
        assert_eq!(ensure_file_id(&conn, "src/a.go").unwrap(), a);
    }

    // ── display round-trip ─────────────────────────────────────────────

    /// Hand-built tree:
    ///
    /// ```text
    /// ""                          dir 1        nid -1
    /// src/                        dir 2        nid -2
    /// src/a.go                    file 1       nid  1<<24        (root, kind source_file)
    ///   function_declaration      ord 0        nid  base+1   (singleton kind)
    ///     identifier              ord 0        nid  base+2   (two identifiers → _0)
    ///     identifier              ord 1        nid  base+3   (→ _1)
    /// ```
    fn display_fixture() -> (Connection, Nid) {
        let conn = mem();
        let file_id = ensure_file_id(&conn, "src/a.go").unwrap();
        let base = file_nid(file_id, 0);
        let dir_src = intern_dir_chain(&conn, "src").unwrap();
        let n_src = intern_name(&conn, "src").unwrap();
        let n_ago = intern_name(&conn, "a.go").unwrap();
        let k_root = intern_kind(&conn, "go", "source_file").unwrap();
        let k_fn = intern_kind(&conn, "go", "function_declaration").unwrap();
        let k_id = intern_kind(&conn, "go", "identifier").unwrap();

        let root_name = intern_name(&conn, "").unwrap();
        insert_node(
            &conn,
            dir_nid(DirId::ROOT),
            None,
            Some(root_name),
            None,
            1,
            0,
            0,
            1,
            "",
        )
        .unwrap();
        insert_node(
            &conn,
            dir_nid(dir_src),
            Some(dir_nid(DirId::ROOT)),
            Some(n_src),
            None,
            1,
            0,
            0,
            1,
            "",
        )
        .unwrap();
        insert_node(
            &conn,
            base,
            Some(dir_nid(dir_src)),
            Some(n_ago),
            Some(k_root),
            1,
            0,
            0,
            1,
            "",
        )
        .unwrap();
        insert_node(
            &conn,
            base + 1,
            Some(base),
            None,
            Some(k_fn),
            1,
            0,
            0,
            1,
            "",
        )
        .unwrap();
        insert_node(
            &conn,
            base + 2,
            Some(base + 1),
            None,
            Some(k_id),
            0,
            0,
            1,
            1,
            "x",
        )
        .unwrap();
        insert_node(
            &conn,
            base + 3,
            Some(base + 1),
            None,
            Some(k_id),
            0,
            1,
            1,
            1,
            "y",
        )
        .unwrap();
        (conn, base)
    }

    #[test]
    fn node_path_renders_the_pre_v5_display_scheme() {
        let (conn, base) = display_fixture();
        assert_eq!(node_path(&conn, dir_nid(DirId::ROOT)).unwrap().unwrap(), "");
        assert_eq!(node_path(&conn, base).unwrap().unwrap(), "src/a.go");
        assert_eq!(
            node_path(&conn, base + 1).unwrap().unwrap(),
            "src/a.go/function_declaration",
            "a singleton kind renders bare — no suffix"
        );
        assert_eq!(
            node_path(&conn, base + 2).unwrap().unwrap(),
            "src/a.go/function_declaration/identifier_0",
            "same-kind siblings suffix by rank in `ord` order"
        );
        assert_eq!(
            node_path(&conn, base + 3).unwrap().unwrap(),
            "src/a.go/function_declaration/identifier_1"
        );
    }

    /// The memoised bulk renderer and the point renderer agree on every
    /// row, in any visiting order, and a nid with no row renders `None`
    /// without poisoning the memo of its neighbours.
    #[test]
    fn path_renderer_matches_node_path_for_every_row() {
        let (conn, _) = display_fixture();
        let mut nids: Vec<Nid> = {
            let mut stmt = conn.prepare("SELECT nid FROM nodes").unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert!(nids.len() >= 6, "fixture must produce rows");
        // Deepest first, so the memo is filled bottom-up on the first
        // visit and hit top-down afterwards.
        nids.sort_unstable_by_key(|n| std::cmp::Reverse(*n));
        let mut renderer = PathRenderer::new();
        for pass in 0..2 {
            for &nid in &nids {
                assert_eq!(
                    renderer.path(&conn, nid).unwrap(),
                    node_path(&conn, nid).unwrap(),
                    "pass {pass}: nid {nid}"
                );
            }
        }
        let ghost = file_nid(FileId::from_raw(1), 999_999);
        assert_eq!(renderer.path(&conn, ghost).unwrap(), None);
        assert_eq!(
            renderer.path(&conn, nids[0]).unwrap(),
            node_path(&conn, nids[0]).unwrap()
        );
    }

    /// A rank suffix that is all digits but overflows i64 names no sibling:
    /// it resolves to `None`, not to whatever `OFFSET` makes of a fallback
    /// value.
    #[test]
    fn resolve_path_rejects_an_overflowing_rank() {
        let (conn, _) = display_fixture();
        assert!(
            resolve_path(&conn, "src/a.go/function_declaration/identifier_1")
                .unwrap()
                .is_some(),
            "fixture: the suffixed identifier resolves"
        );
        assert_eq!(
            resolve_path(
                &conn,
                "src/a.go/function_declaration/identifier_99999999999999999999"
            )
            .unwrap(),
            None
        );
        assert_eq!(
            resolve_path(&conn, "src/a.go/function_declaration/identifier_7").unwrap(),
            None,
            "an in-range rank past the last sibling resolves to nothing too"
        );
    }

    #[test]
    fn resolve_path_inverts_node_path_for_every_row() {
        let (conn, _) = display_fixture();
        let nids: Vec<Nid> = {
            let mut stmt = conn.prepare("SELECT nid FROM nodes").unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert!(nids.len() >= 6, "fixture must produce rows");
        for nid in nids {
            let path = node_path(&conn, nid).unwrap().unwrap();
            assert_eq!(
                resolve_path(&conn, &path).unwrap(),
                Some(nid),
                "resolve_path must invert node_path for {path:?}"
            );
        }
    }

    #[test]
    fn resolve_path_rejects_a_bare_kind_with_multiple_children() {
        let (conn, _) = display_fixture();
        // `identifier` is never a rendered name here (there are two), so it
        // must not resolve; the suffixed forms must.
        assert_eq!(
            resolve_path(&conn, "src/a.go/function_declaration/identifier").unwrap(),
            None
        );
        assert_eq!(resolve_path(&conn, "src/a.go/nope").unwrap(), None);
        assert_eq!(resolve_path(&conn, "missing/a.go").unwrap(), None);
    }

    #[test]
    fn v_node_path_matches_the_rust_renderer_for_every_row() {
        let (conn, _) = display_fixture();
        let mut stmt = conn.prepare("SELECT nid, path FROM v_node_path").unwrap();
        let rows: Vec<(Nid, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(rows.len() >= 6);
        for (nid, view_path) in rows {
            assert_eq!(
                node_path(&conn, nid).unwrap().unwrap(),
                view_path,
                "view and Rust renderer must agree on nid {nid}"
            );
        }
    }

    #[test]
    fn directory_rename_is_one_row_and_re_renders_descendants() {
        let (conn, base) = display_fixture();
        let renamed = intern_name(&conn, "pkg").unwrap();
        let n: usize = conn
            .execute(
                "UPDATE dirs SET name_id = ?1 WHERE dir_id = \
                 (SELECT dir_id FROM dirs d JOIN names n ON n.name_id = d.name_id WHERE n.text = 'src')",
                [renamed],
            )
            .unwrap();
        assert_eq!(n, 1, "a directory rename must be exactly one row");
        // The dir's OWN nodes row still names it via name_id — same rename
        // must apply there for the display layer. Two rows total, k-free.
        let n2: usize = conn
            .execute(
                "UPDATE nodes SET name_id = ?1 WHERE nid = \
                 (SELECT -dir_id FROM dirs d JOIN names n ON n.name_id = d.name_id WHERE n.text = 'pkg')",
                [renamed],
            )
            .unwrap();
        assert_eq!(n2, 1);
        assert_eq!(
            node_path(&conn, base + 2).unwrap().unwrap(),
            "pkg/a.go/function_declaration/identifier_0",
            "descendant paths re-derive from the renamed link"
        );
    }

    #[test]
    fn ensure_dir_nodes_is_idempotent_and_renders() {
        let conn = mem();
        let leaf = ensure_dir_nodes(&conn, "a/b/c.go", 100).unwrap();
        assert_eq!(node_path(&conn, dir_nid(leaf)).unwrap().unwrap(), "a/b");
        // Second call with a different mtime must not disturb existing rows
        // (INSERT OR IGNORE — a reparse must not rewrite other dirs' rows,
        // which is exactly what F4d watches).
        let leaf2 = ensure_dir_nodes(&conn, "a/b/c.go", 999).unwrap();
        assert_eq!(leaf, leaf2);
        let mtime: i64 = conn
            .query_row(
                "SELECT mtime FROM nodes WHERE nid = ?1",
                [dir_nid(leaf)],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mtime, 100, "existing dir rows keep their original mtime");
    }

    /// Review-gate 2 of the identity ladder (bead `ley-line-open-17c271`):
    /// renaming a directory is O(1) rows regardless of subtree size. Under
    /// the pre-v5 path keys, renaming a dir over k descendants rewrote k
    /// ancestry strings (every row's PK plus every referencing column);
    /// under v5 the descendants reference the dir by id, so the rename is
    /// the `dirs` link row plus the dir's own presentation row — two
    /// single-row UPDATEs at k = 100,000 exactly as at k = 3.
    #[test]
    fn directory_rename_is_one_row_at_one_hundred_thousand_descendants() {
        let conn = mem();
        let dir_id = intern_dir_chain(&conn, "big").unwrap();
        let n_big = intern_name(&conn, "big").unwrap();
        let root_name = intern_name(&conn, "").unwrap();
        insert_node(
            &conn,
            dir_nid(DirId::ROOT),
            None,
            Some(root_name),
            None,
            1,
            0,
            0,
            1,
            "",
        )
        .unwrap();
        insert_node(
            &conn,
            dir_nid(dir_id),
            Some(dir_nid(DirId::ROOT)),
            Some(n_big),
            None,
            1,
            0,
            0,
            1,
            "",
        )
        .unwrap();

        // 100 files under big/, 1000 AST rows each = 100,000 descendants.
        let k_id = intern_kind(&conn, "go", "identifier").unwrap();
        conn.execute_batch("BEGIN").unwrap();
        for f in 0..100 {
            let file_id = ensure_file_id(&conn, &format!("big/f{f}.go")).unwrap();
            let base = file_nid(file_id, 0);
            let fname = intern_name(&conn, &format!("f{f}.go")).unwrap();
            insert_node(
                &conn,
                base,
                Some(dir_nid(dir_id)),
                Some(fname),
                Some(k_id),
                1,
                0,
                0,
                1,
                "",
            )
            .unwrap();
            let mut stmt = conn
                .prepare_cached(
                    "INSERT INTO nodes (nid, parent_nid, kind_id, kind, ord, mtime, record) \
                     VALUES (?1, ?2, ?3, 0, ?4, 1, '')",
                )
                .unwrap();
            for i in 1..=999 {
                stmt.execute(params![base + i, base, k_id, i - 1]).unwrap();
            }
        }
        conn.execute_batch("COMMIT").unwrap();
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
            .unwrap();
        assert!(
            total >= 100_000,
            "fixture must hold ≥100k rows; got {total}"
        );

        // Snapshot a descendant's path pre-rename and a checksum over every
        // row EXCEPT the renamed dir's own presentation row.
        let sample = file_nid(lookup_file_id(&conn, "big/f42.go").unwrap().unwrap(), 500);
        assert!(
            node_path(&conn, sample)
                .unwrap()
                .unwrap()
                .starts_with("big/")
        );
        let untouched_checksum = |conn: &Connection| -> (i64, i64) {
            conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(nid * 31 + COALESCE(parent_nid, 0)), 0) \
                 FROM nodes WHERE nid <> ?1",
                [dir_nid(dir_id)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let before = untouched_checksum(&conn);

        // THE rename: two single-row UPDATEs, k-free.
        let renamed = intern_name(&conn, "renamed").unwrap();
        let n1 = conn
            .execute(
                "UPDATE dirs SET name_id = ?1 WHERE dir_id = ?2",
                params![renamed, dir_id],
            )
            .unwrap();
        let n2 = conn
            .execute(
                "UPDATE nodes SET name_id = ?1 WHERE nid = ?2",
                params![renamed, dir_nid(dir_id)],
            )
            .unwrap();
        assert_eq!(
            (n1, n2),
            (1, 1),
            "a rename over 100k descendants must change exactly one row per \
             surface — the pre-v5 scheme rewrote all 100k"
        );

        assert_eq!(
            untouched_checksum(&conn),
            before,
            "no descendant row may move on a rename"
        );
        assert!(
            node_path(&conn, sample)
                .unwrap()
                .unwrap()
                .starts_with("renamed/"),
            "descendant display paths must re-derive from the renamed link"
        );
    }

    #[test]
    fn insert_node_upserts_in_place() {
        let conn = mem();
        let (nid, kind) = (Nid::from_raw(42), Some(KindId::from_raw(1)));
        insert_node(&conn, nid, None, None, kind, 0, 0, 1, 100, "a").unwrap();
        insert_node(&conn, nid, None, None, kind, 0, 0, 9, 200, "b").unwrap();
        let (size, mtime, record): (i64, i64, String) = conn
            .query_row(
                "SELECT size, mtime, record FROM nodes WHERE nid = 42",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((size, mtime, record.as_str()), (9, 200, "b"));
    }

    #[test]
    fn schema_creates_index_and_views() {
        let conn = mem();
        for (ty, name) in [
            ("index", "idx_parent_kind_ord"),
            ("index", "idx_source_file"),
            ("view", "v_node_name"),
            ("view", "v_node_path"),
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = ?1 AND name = ?2",
                    params![ty, name],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "missing {ty}: {name}");
        }
    }
}
