//! Schema definitions for the AST projection tables.
//!
//! Re-exports the shared `nodes` table from `leyline-schema` and adds
//! AST-specific tables (`_source`, `_ast`) that enable bidirectional splicing.

pub use leyline_schema::{
    ContentId, DirId, FileId, KindId, NODES_INDEXES_DDL, NODES_TABLE_DDL, NameId, Nid,
    create_nodes_indexes, create_nodes_table, create_schema, dir_nid, ensure_dir_nodes,
    ensure_file_id, file_nid, file_nid_range, insert_node, intern_kind, intern_name,
    lookup_file_id, nid_file_id, nid_ordinal, node_path, resolve_path,
};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

/// DDL for the `_source` table — tracks source files for splice and content resolution.
///
/// Two modes:
/// - **Inline** (single-file API): `content` is populated, `path` is NULL.
/// - **Reference** (multi-file CLI): `path` is populated, `content` is NULL.
///   Consumers read source from disk via `path` when `content` is NULL.
pub const SOURCE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS _source (
    id TEXT PRIMARY KEY,
    language TEXT NOT NULL,
    content BLOB,
    path TEXT,
    content_hash BLOB,
    -- projection-v5 (bead `ley-line-open-17c271`): the file's interned id in
    -- `files`. `nid >> 24` of any node row lands here directly, so joining a
    -- node to its source content is one integer equality instead of a path
    -- render. UNIQUE: one _source row per interned file.
    file_id INTEGER UNIQUE
);";

/// DDL for the `_ast` table — table only, no indexes. Pairs with
/// [`AST_INDEXES_DDL`] for bulk-load callers (see bead
/// `ley-line-open-9ccbc7`).
///
/// projection-v10 (bead `ley-line-open-738dd9`): the row points at its
/// subtree by `content_id`, the arena-local handle of a `node_content` row,
/// instead of repeating the 32-byte `node_hash` on every occurrence. The hash
/// is stored once, in `node_content`; [`AST_HASH_VIEW_DDL`] renders it back.
pub const AST_TABLE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS _ast (
    nid INTEGER PRIMARY KEY,
    kind_id INTEGER NOT NULL,
    start_byte INTEGER NOT NULL,
    end_byte INTEGER NOT NULL,
    start_row INTEGER NOT NULL,
    start_col INTEGER NOT NULL,
    end_row INTEGER NOT NULL,
    end_col INTEGER NOT NULL,
    content_id INTEGER REFERENCES node_content(content_id)
);";

/// DDL for the `_ast` indexes — deferred post-COMMIT for bulk-load.
///
/// projection-v5 has NO `_ast` secondary index for file scoping: a file's
/// rows are `nid BETWEEN (file_id<<24) AND (file_id<<24)|0xFFFFFF`, a
/// PRIMARY KEY range SEARCH. The pre-v5 `idx_ast_source` existed to serve
/// `WHERE source_id = ?`, which the nid range replaces outright (and the
/// TEXT PK's `sqlite_autoindex__ast_1` — 830 MB measured — vanishes with
/// the rowid-aliased INTEGER PK). `idx_ast_content` (projection-v10; was
/// `idx_ast_node_hash`) still lands post-COMMIT via [`create_ir_indexes`].
pub const AST_INDEXES_DDL: &str =
    "-- no _ast secondary indexes in projection-v5 (PK range scan scopes by file)";

/// Combined `_ast` table + index DDL. Preserves the pre-split contract.
pub const AST_DDL: &str = "\
CREATE TABLE IF NOT EXISTS _ast (
    nid INTEGER PRIMARY KEY,
    kind_id INTEGER NOT NULL,
    start_byte INTEGER NOT NULL,
    end_byte INTEGER NOT NULL,
    start_row INTEGER NOT NULL,
    start_col INTEGER NOT NULL,
    end_row INTEGER NOT NULL,
    end_col INTEGER NOT NULL,
    content_id INTEGER REFERENCES node_content(content_id)
);";

/// Create `nodes`, `_source`, and `_ast` tables + indexes (idempotent).
///
/// For bulk-load callers (e.g. `cmd_parse`), prefer the split
/// [`create_ast_tables`] + [`create_ast_indexes`] pair so the indexes
/// can be deferred until after `COMMIT`.
pub fn create_ast_schema(conn: &Connection) -> Result<()> {
    create_schema(conn)?;
    conn.execute_batch(SOURCE_DDL)?;
    // The occurrence tables carry a `content_id REFERENCES
    // node_content(content_id)` FK in their base DDL (projection-v10; a
    // `node_hash` FK since v5), so the content tables must exist BEFORE any
    // referencing table is written to.
    create_content_tables(conn)?;
    conn.execute_batch(AST_DDL)?;
    conn.execute_batch(AST_HASH_VIEW_DDL)?;
    Ok(())
}

/// Create `nodes`, `_source`, `_ast` tables only — no indexes. Pair
/// with [`create_ast_indexes`] post-`COMMIT` for bulk-load paths.
pub fn create_ast_tables(conn: &Connection) -> Result<()> {
    create_nodes_table(conn)?;
    conn.execute_batch(SOURCE_DDL)?;
    // FK-target ordering — see `create_ast_schema`.
    create_content_tables(conn)?;
    conn.execute_batch(AST_TABLE_DDL)?;
    conn.execute_batch(AST_HASH_VIEW_DDL)?;
    Ok(())
}

/// Create `nodes` + `_ast` indexes (idempotent). `_source` has no
/// secondary indexes — its PRIMARY KEY suffices.
pub fn create_ast_indexes(conn: &Connection) -> Result<()> {
    create_nodes_indexes(conn)?;
    conn.execute_batch(AST_INDEXES_DDL)?;
    Ok(())
}

/// Insert or replace a source row with inline content (single-file API).
pub fn insert_source(
    conn: &Connection,
    id: &str,
    language: &str,
    content: &[u8],
    file_id: FileId,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO _source (id, language, content, file_id) VALUES (?1, ?2, ?3, ?4)",
        params![id, language, content, file_id],
    )?;
    Ok(())
}

/// Insert or replace a source row with a file path reference (multi-file CLI).
/// No content BLOB is stored — consumers read from disk via `path`.
pub fn insert_source_ref(
    conn: &Connection,
    id: &str,
    language: &str,
    path: &str,
    file_id: FileId,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO _source (id, language, path, file_id) VALUES (?1, ?2, ?3, ?4)",
        params![id, language, path, file_id],
    )?;
    Ok(())
}

/// Insert an AST byte-range mapping.
#[allow(clippy::too_many_arguments)]
pub fn insert_ast(
    conn: &Connection,
    nid: Nid,
    kind_id: KindId,
    start_byte: usize,
    end_byte: usize,
    start_row: usize,
    start_col: usize,
    end_row: usize,
    end_col: usize,
    content_id: Option<ContentId>,
) -> Result<()> {
    // rusqlite 0.39 dropped the blanket `ToSql for usize` — bind through
    // `i64` instead. Tree-sitter byte/row/col indices fit comfortably in
    // `i64` (well under 2^63 even for pathological source files), so the
    // cast is lossless.
    conn.execute(
        "INSERT OR REPLACE INTO _ast (nid, kind_id, start_byte, end_byte, \
         start_row, start_col, end_row, end_col, content_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            nid,
            kind_id,
            start_byte as i64,
            end_byte as i64,
            start_row as i64,
            start_col as i64,
            end_row as i64,
            end_col as i64,
            content_id,
        ],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Refs / Defs / Imports tables
// ---------------------------------------------------------------------------

/// DDL for the `node_refs` table — table only, no indexes.
///
/// `container_node_id` is the node_id of the nearest ancestor whose κ
/// canonical kind is `function` or `method` — i.e. "which function/method
/// does this ref live inside?" NULL for top-level refs (file-scope
/// declarations, imports at the top of a Go file, etc.). Bead
/// `ley-line-open-6e798d` — the load-bearing signal mache's
/// `fan_out_skew` + `untested_function` rules `GROUP BY` on to get
/// per-caller aggregation. Additive column: legacy DBs read it as NULL
/// via `create_container_id_columns`'s idempotent ALTER path.
///
/// `qualifier` (bead `ley-line-open-4dde42`, the `b9d1d5` leftover) is
/// the syntactic receiver/selector text of a qualified call site,
/// carried on the BARE-token row of the dual-emit pair (`fmt.Println(..)`
/// → the `Println` row carries `'fmt'`; `std::process::exit()` → the
/// `exit` row carries `'std::process'`). The qualified-token row and
/// genuinely bare calls carry NULL — one row per qualified call site
/// holds the structural (name, qualifier) pair, so consumers never
/// double-count. NULL (not `''`) for "no qualifier": the additive ALTER
/// backfills NULL on legacy rows, and a second `''` encoding would split
/// the no-qualifier shape in two. Additive column: legacy DBs migrate
/// via `create_qualifier_column`'s idempotent ALTER path.
///
/// `kind_id` (projection-v12, ADR-0047 D-iii, bead `ley-line-open-cc5c55`)
/// is the occurrence's interned `(lang, raw_kind)` in `kinds`, as on `_ast`.
/// For a host occurrence it equals its `_ast` row's `kind_id`; an injected
/// occurrence (bead `ley-line-open-c822a6`) has no `_ast` row, and this is
/// where its language and grammar kind live, since `node_content` holds
/// neither. The parse writes it on every row it emits; NULL only on rows a
/// caller inserts without one (the `insert_ref`/`insert_def` helpers).
/// Same for `node_defs`.
pub const REFS_TABLE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS node_refs (
    token TEXT NOT NULL,
    -- projection-v5 (bead `ley-line-open-17c271`): integer nid of the
    -- referencing site. `nid >> 24` is the file, so per-file scoping is a
    -- range predicate — the pre-v5 `source_id` column is gone. Injected
    -- nodes (bead `ley-line-open-c822a6`) occupy ordinals PAST their host
    -- file's `_ast` count: real nids in the file's range with no `_ast` or
    -- `nodes` row, exactly as their path-shaped ids had no rows before.
    nid INTEGER NOT NULL,
    container_nid INTEGER,
    -- ADR-0026-adjacent denormalisation (bead `ley-line-open-b4509b`): the
    -- occurrence's own source span and grammar kind, so resolving a
    -- definition or a caller does not JOIN `_ast`. SCIP carries the range
    -- inline on the occurrence for the same reason.
    --
    -- NULLABLE, and NULL is meaningful: injected nodes have no `_ast` row,
    -- so they had no span under the old LEFT JOIN either.
    node_kind TEXT,
    start_byte INTEGER,
    end_byte INTEGER,
    start_row INTEGER,
    start_col INTEGER,
    end_row INTEGER,
    end_col INTEGER,
    qualifier TEXT,
    content_id INTEGER REFERENCES node_content(content_id),
    kind_id INTEGER
);";

/// DDL for the `node_refs` indexes — deferred post-COMMIT.
///
/// `idx_refs_container` accelerates `GROUP BY container_nid` — mache's
/// fan_out_skew query is a per-container aggregate over v_refs.
/// `idx_refs_node` also serves the per-file delete: `WHERE nid BETWEEN ?1
/// AND ?2` is a range SEARCH on it.
pub const REFS_INDEXES_DDL: &str = "\
CREATE INDEX IF NOT EXISTS idx_refs_token ON node_refs(token);
CREATE INDEX IF NOT EXISTS idx_refs_node ON node_refs(nid);
CREATE INDEX IF NOT EXISTS idx_refs_container ON node_refs(container_nid) WHERE container_nid IS NOT NULL;";

/// Combined `node_refs` table + index DDL.
pub const REFS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS node_refs (
    token TEXT NOT NULL,
    nid INTEGER NOT NULL,
    container_nid INTEGER,
    node_kind TEXT,
    start_byte INTEGER,
    end_byte INTEGER,
    start_row INTEGER,
    start_col INTEGER,
    end_row INTEGER,
    end_col INTEGER,
    qualifier TEXT,
    content_id INTEGER REFERENCES node_content(content_id),
    kind_id INTEGER
);
CREATE INDEX IF NOT EXISTS idx_refs_token ON node_refs(token);
CREATE INDEX IF NOT EXISTS idx_refs_node ON node_refs(nid);
CREATE INDEX IF NOT EXISTS idx_refs_container ON node_refs(container_nid) WHERE container_nid IS NOT NULL;";

/// DDL for the `node_defs` table — table only, no indexes.
///
/// See `REFS_TABLE_DDL` for `container_node_id` semantics.
///
/// `canonical_kind` (bead follow-up to `ley-line-open-6e798d`, cross-repo
/// signal from mache 2026-07-13) is the κ canonical kind of the
/// definition — one of `function`, `method`, `type`, `constant`,
/// `variable`, `field`, `module`, `import`, `parameter` per
/// `TsLanguage::canonical_kind`. Nullable so pre-migration DBs read as
/// NULL (open-world escape). Load-bearing for consumers that filter
/// dead-code / god-file rules by symbol-scope κ kind — mache's
/// `dead_code` rule on the LLO projection over-reports 321 vs
/// tree-sitter's 5 because it treats every `node_defs` row as a
/// dead-code candidate; adding `WHERE canonical_kind IN ('function',
/// 'method', 'type')` collapses the count without a JOIN through
/// `node_content` (which requires `content_id` populated on every row).
pub const DEFS_TABLE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS node_defs (
    token TEXT NOT NULL,
    -- projection-v5: integer nid of the defining site; see `REFS_TABLE_DDL`
    -- for the scheme (file scoping by range, injected-node ordinals).
    nid INTEGER NOT NULL,
    container_nid INTEGER,
    -- ADR-0026-adjacent denormalisation (bead `ley-line-open-b4509b`): the
    -- occurrence's own source span and grammar kind, so resolving a
    -- definition or a caller does not JOIN `_ast`. SCIP carries the range
    -- inline on the occurrence for the same reason.
    --
    -- NULLABLE, and NULL is meaningful: injected nodes have no `_ast` row,
    -- so they had no span under the old LEFT JOIN either.
    node_kind TEXT,
    start_byte INTEGER,
    end_byte INTEGER,
    start_row INTEGER,
    start_col INTEGER,
    end_row INTEGER,
    end_col INTEGER,
    canonical_kind TEXT,
    content_id INTEGER REFERENCES node_content(content_id),
    kind_id INTEGER
);";

/// DDL for the `node_defs` indexes — deferred post-COMMIT.
///
/// `idx_defs_canonical_kind` accelerates the mache-shaped `SELECT ...
/// FROM node_defs WHERE canonical_kind IN (...)` filter — the load-
/// bearing dead-code/god-file query on the LLO projection.
pub const DEFS_INDEXES_DDL: &str = "\
CREATE INDEX IF NOT EXISTS idx_defs_token ON node_defs(token);
CREATE INDEX IF NOT EXISTS idx_defs_node ON node_defs(nid);
CREATE INDEX IF NOT EXISTS idx_defs_container ON node_defs(container_nid) WHERE container_nid IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_defs_canonical_kind ON node_defs(canonical_kind) WHERE canonical_kind IS NOT NULL;";

/// Combined `node_defs` table + index DDL.
pub const DEFS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS node_defs (
    token TEXT NOT NULL,
    nid INTEGER NOT NULL,
    container_nid INTEGER,
    node_kind TEXT,
    start_byte INTEGER,
    end_byte INTEGER,
    start_row INTEGER,
    start_col INTEGER,
    end_row INTEGER,
    end_col INTEGER,
    canonical_kind TEXT,
    content_id INTEGER REFERENCES node_content(content_id),
    kind_id INTEGER
);
CREATE INDEX IF NOT EXISTS idx_defs_token ON node_defs(token);
CREATE INDEX IF NOT EXISTS idx_defs_node ON node_defs(nid);
CREATE INDEX IF NOT EXISTS idx_defs_container ON node_defs(container_nid) WHERE container_nid IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_defs_canonical_kind ON node_defs(canonical_kind) WHERE canonical_kind IS NOT NULL;";

/// DDL for the `_imports` table — table only, no indexes.
pub const IMPORTS_TABLE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS _imports (
    alias TEXT NOT NULL,
    path TEXT NOT NULL,
    source_id TEXT NOT NULL
);";

/// DDL for the `_imports` indexes — deferred post-COMMIT.
pub const IMPORTS_INDEXES_DDL: &str =
    "CREATE INDEX IF NOT EXISTS idx_imports_source ON _imports(source_id);";

/// Combined `_imports` table + index DDL.
pub const IMPORTS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS _imports (
    alias TEXT NOT NULL,
    path TEXT NOT NULL,
    source_id TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_imports_source ON _imports(source_id);";

// ---------------------------------------------------------------------------
// Merkle-AST content-addressed IR (ADR-0027 / mache ADR-0023)
// ---------------------------------------------------------------------------
//
// Replaces the location-keyed `symbol_id` + eager `symbols`/`fact_edges`
// tables with a bottom-up merkle-AST `node_hash`. Net change is mostly
// deletion + one deduped content table (`node_content`), the git-tree
// object (`node_child`), and a `node_hash` column stamped onto the
// occurrence tables that already exist (`_ast`, `node_defs`, `node_refs`).
// projection-v10 (bead `ley-line-open-738dd9`) stores that occurrence
// pointer as `content_id` — the hash lives once, in `node_content` — and the
// `v_ast_hash` / `v_node_refs_hash` / `v_node_defs_hash` views render it
// back. Tables keyed BY a subtree rather than pointing at one (`_cfg`,
// whose `(node_hash, block_id)` key is its dedup identity) keep the hash.
//
// `node_hash` is intrinsic (a function of κ kind + terminal token +
// ordered child hashes — spans/paths/parse-run node_ids are OUT), so a
// unique subtree is stored once. Two byte-identical functions in different
// files share a `node_hash`; a `a+b` vs `a-b` edit does not (the fold
// includes anonymous operator tokens). The one-to-many invariant: a
// reference's resolved target is a def OCCURRENCE (node_id), NEVER a
// `node_hash` — keying resolution on `node_hash` would silently collapse
// two distinct callees with identical bodies.

/// DDL for `node_content` — one row per UNIQUE subtree. `node_hash` is the
/// merkle-AST content address and stays the identity (`UNIQUE`, and the FK
/// target of `_cfg`); `content_id` is an arena-local integer handle for it
/// (projection-v9, bead `ley-line-open-9b7d28`), declared `INTEGER PRIMARY
/// KEY` so it is the rowid and survives `VACUUM`. It is the FK target of
/// `node_edge` (v9) and of `_ast`/`node_defs`/`node_refs` (projection-v10,
/// bead `ley-line-open-738dd9`). It is NOT an identity: two arenas number the
/// same subtree differently, and nothing outside this database may cite it.
/// `kind` is the hashed canonical κ kind; `token` is the terminal UTF-8 text
/// for leaves (NULL for internal nodes); `arity` is the child count. Every
/// column is a function of `node_hash` (projection-v12, ADR-0047 D-iii, bead
/// `ley-line-open-b5d354`): the grammar kind and language, which the hash
/// does not determine, are occurrence facts read through `_ast.kind_id →
/// kinds(lang, raw_kind)`. An anonymous token has no `_ast` row; its grammar
/// kind is its `kind`, because the merkle-ast-v3 fold applies κ to named
/// nodes only.
pub const NODE_CONTENT_TABLE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS node_content (
    content_id INTEGER PRIMARY KEY,
    node_hash  BLOB    NOT NULL UNIQUE,
    node_tag   INTEGER NOT NULL,
    kind       TEXT    NOT NULL,
    token      TEXT,
    arity      INTEGER NOT NULL
);";

/// DDL for `node_edge` — the git-tree object, interned (projection-v9,
/// bead `ley-line-open-9b7d28`). One row per (unique parent, ordinal) edge,
/// deduped per unique parent subtree, keyed on the two endpoints'
/// `node_content.content_id` instead of two 32-byte hashes. `field` is the
/// tree-sitter field name ("name","body",…) or NULL when the child has no
/// field. `WITHOUT ROWID`: the primary key IS the table, so there is no
/// second B-tree. Read it through the `node_child` view, which restores the
/// hash-keyed shape; join it directly when the ids are already in hand.
pub const NODE_EDGE_TABLE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS node_edge (
    parent_id INTEGER NOT NULL REFERENCES node_content(content_id),
    ordinal   INTEGER NOT NULL,
    child_id  INTEGER NOT NULL REFERENCES node_content(content_id),
    field     TEXT,
    PRIMARY KEY (parent_id, ordinal)
) WITHOUT ROWID;";

/// `node_child` — the projection-v8 hash-keyed edge shape, as a read-only
/// view over `node_edge`. Every query written against the stored table
/// (`WHERE parent_hash = ?`, `JOIN node_content c ON c.node_hash =
/// nc.child_hash`, `ORDER BY ordinal`) runs unchanged; each `parent_hash`
/// lookup is one probe into `node_content`'s `node_hash` index, then a
/// primary-key range on `node_edge`. Writes go to `node_edge`.
pub const NODE_CHILD_VIEW_DDL: &str = "\
CREATE VIEW IF NOT EXISTS node_child AS
SELECT p.node_hash AS parent_hash,
       e.ordinal   AS ordinal,
       c.node_hash AS child_hash,
       e.field     AS field
  FROM node_edge e
  JOIN node_content p ON p.content_id = e.parent_id
  JOIN node_content c ON c.content_id = e.child_id;";

/// Create `node_content`, `node_edge` and the `node_child` view, in FK
/// order. Idempotent.
fn create_content_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(NODE_CONTENT_TABLE_DDL)?;
    conn.execute_batch(NODE_EDGE_TABLE_DDL)?;
    conn.execute_batch(NODE_CHILD_VIEW_DDL)?;
    Ok(())
}

/// Index over `_ast.content_id` — "every location of this exact subtree".
/// projection-v10 (bead `ley-line-open-738dd9`) replaces `idx_ast_node_hash`:
/// a lookup by hash is one probe into `node_content`'s `node_hash` UNIQUE
/// index for the `content_id`, then a range on this one.
pub const AST_CONTENT_INDEX_DDL: &str =
    "CREATE INDEX IF NOT EXISTS idx_ast_content ON _ast(content_id);";

/// `v_ast_hash` — the projection-v9 `_ast` shape, `node_hash` included, as a
/// read-only view (projection-v10, bead `ley-line-open-738dd9`). Every v9
/// read of `_ast` runs unchanged against it: a filter on `nid` stays a
/// primary-key range, and a filter on `node_hash` plans as the
/// `node_content` UNIQUE probe then `idx_ast_content`. It is a join view, so
/// SQLite materializes all of it when it sits on the RIGHT of a `LEFT JOIN`;
/// there, join `_ast` and `node_content` on `content_id` instead
/// (`docs/TABLE_CONTRACT.md`). `content_id` is deliberately not a column: it
/// is arena-local and must not leave the database. `LEFT JOIN` because
/// [`insert_ast`] may store a NULL `content_id`; such a row reads a NULL
/// `node_hash`, as it did in v9.
///
/// Not named `v_ast`: mache installs a TEMP `v_ast` with its own vocabulary
/// (`node_id`, `source_id`, `node_kind`, ...) on every connection, and a TEMP
/// view shadows a main-schema one of the same name.
pub const AST_HASH_VIEW_DDL: &str = "\
CREATE VIEW IF NOT EXISTS v_ast_hash AS
SELECT a.nid, a.kind_id, a.start_byte, a.end_byte,
       a.start_row, a.start_col, a.end_row, a.end_col,
       c.node_hash AS node_hash
  FROM _ast a
  LEFT JOIN node_content c ON c.content_id = a.content_id;";

/// `v_node_refs_hash` — the projection-v9 `node_refs` shape, `node_hash`
/// included, as a read-only view, plus the occurrence's `kind_id`
/// (projection-v12). Same contract as [`AST_HASH_VIEW_DDL`].
pub const REFS_HASH_VIEW_DDL: &str = "\
CREATE VIEW IF NOT EXISTS v_node_refs_hash AS
SELECT r.token, r.nid, r.container_nid, r.node_kind,
       r.start_byte, r.end_byte, r.start_row, r.start_col, r.end_row, r.end_col,
       r.qualifier,
       c.node_hash AS node_hash,
       r.kind_id
  FROM node_refs r
  LEFT JOIN node_content c ON c.content_id = r.content_id;";

/// `v_node_defs_hash` — the projection-v9 `node_defs` shape, `node_hash`
/// included, as a read-only view, plus the occurrence's `kind_id`
/// (projection-v12). Same contract as [`AST_HASH_VIEW_DDL`].
pub const DEFS_HASH_VIEW_DDL: &str = "\
CREATE VIEW IF NOT EXISTS v_node_defs_hash AS
SELECT d.token, d.nid, d.container_nid, d.node_kind,
       d.start_byte, d.end_byte, d.start_row, d.start_col, d.end_row, d.end_col,
       d.canonical_kind,
       c.node_hash AS node_hash,
       d.kind_id
  FROM node_defs d
  LEFT JOIN node_content c ON c.content_id = d.content_id;";

/// Create the merkle-AST IR tables (`node_content`, `node_edge`) and the
/// `node_child` view. Idempotent.
///
/// The occurrence tables' `content_id` columns carry a
/// `REFERENCES node_content(content_id)` FK, so with `PRAGMA foreign_keys =
/// ON` at write time a pointer that doesn't resolve to a real content row is
/// a loud insert error.
pub fn create_ir_tables(conn: &Connection) -> Result<()> {
    create_content_tables(conn)?;
    // The occurrence pointer sits in the base DDL of `_ast`, `node_defs`,
    // and `node_refs` (`node_hash` since v5, `content_id` since v10) — an
    // older arena is refused at open, not migrated.
    Ok(())
}

/// Create the deferred merkle-AST IR index (idempotent). Called
/// post-`COMMIT` alongside the other bulk-load index passes. `node_content`
/// and `node_edge` are covered by their keys; the only extra
/// traversal index is `idx_ast_content`.
pub fn create_ir_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(AST_CONTENT_INDEX_DDL)?;
    Ok(())
}

/// Create `node_refs`, `node_defs`, and `_imports` tables + indexes
/// (idempotent).
///
/// For bulk-load callers (e.g. `cmd_parse`), prefer
/// [`create_refs_tables`] + [`create_refs_indexes`] so the indexes can
/// be deferred until after `COMMIT`.
pub fn create_refs_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(REFS_DDL)?;
    conn.execute_batch(DEFS_DDL)?;
    conn.execute_batch(IMPORTS_DDL)?;
    create_occurrence_hash_views(conn)?;
    Ok(())
}

/// The `node_hash`-rendering compatibility views over `node_refs` and
/// `node_defs` (projection-v10). Idempotent.
fn create_occurrence_hash_views(conn: &Connection) -> Result<()> {
    conn.execute_batch(REFS_HASH_VIEW_DDL)?;
    conn.execute_batch(DEFS_HASH_VIEW_DDL)?;
    Ok(())
}

/// Create `node_refs`, `node_defs`, `_imports` tables only — no
/// indexes. Pair with [`create_refs_indexes`] post-`COMMIT` for
/// bulk-load paths.
pub fn create_refs_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(REFS_TABLE_DDL)?;
    conn.execute_batch(DEFS_TABLE_DDL)?;
    conn.execute_batch(IMPORTS_TABLE_DDL)?;
    create_occurrence_hash_views(conn)?;
    Ok(())
}

/// Create indexes for `node_refs`, `node_defs`, and `_imports`
/// (idempotent).
pub fn create_refs_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(REFS_INDEXES_DDL)?;
    conn.execute_batch(DEFS_INDEXES_DDL)?;
    conn.execute_batch(IMPORTS_INDEXES_DDL)?;
    Ok(())
}

/// Insert a reference row.
///
/// `container_node_id` = node_id of the nearest enclosing function/method
/// ancestor (per κ canonical kind); `None` for top-level refs. Bead
/// `ley-line-open-6e798d`.
///
/// `qualifier` = receiver/selector text on the BARE-token row of a
/// qualified call's dual-emit pair; `None` on the qualified-token row
/// and on genuinely bare calls. See `REFS_TABLE_DDL`. Bead
/// `ley-line-open-4dde42`.
pub fn insert_ref(
    conn: &Connection,
    token: &str,
    nid: Nid,
    container_nid: Option<Nid>,
    qualifier: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO node_refs (token, nid, container_nid, qualifier) VALUES (?1, ?2, ?3, ?4)",
        params![token, nid, container_nid, qualifier],
    )?;
    Ok(())
}

/// Insert a definition row.
///
/// `container_node_id` = node_id of the nearest enclosing function/method
/// ancestor (per κ canonical kind); `None` for top-level defs. Bead
/// `ley-line-open-6e798d`.
///
/// `canonical_kind` = κ canonical kind of the def itself
/// (`function`/`method`/`type`/`constant`/`variable`/`field`/etc.).
/// `None` when the extractor emitted a raw kind that has no κ mapping.
/// Enables consumers (mache's `dead_code` / `god_file` rules) to
/// filter by symbol-scope κ kind without a JOIN through
/// `node_content.kind`.
pub fn insert_def(
    conn: &Connection,
    token: &str,
    nid: Nid,
    container_nid: Option<Nid>,
    canonical_kind: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO node_defs (token, nid, container_nid, canonical_kind) VALUES (?1, ?2, ?3, ?4)",
        params![token, nid, container_nid, canonical_kind],
    )?;
    Ok(())
}

// The pre-v5 additive-ALTER migrations (`create_canonical_kind_column`,
// `create_container_id_columns`, `create_qualifier_column`,
// `create_occurrence_span_columns`) are gone: projection-v5 re-keys the
// occurrence tables outright, every column they stamped is in the base DDL,
// and a pre-v5 arena is refused at open (`_meta.projection_schema_version`
// mismatch) rather than migrated — the projection is derived-only, so a
// stale arena is rebuilt by a cold reparse, never patched in place.

/// Insert an import row.
pub fn insert_import(conn: &Connection, alias: &str, path: &str, source_id: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO _imports (alias, path, source_id) VALUES (?1, ?2, ?3)",
        params![alias, path, source_id],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// ADR-0028 source_blobs — Phase 1 dual-store (bead ley-line-open-9e4416)
// ---------------------------------------------------------------------------
//
// Content-addressed source storage: `_source` gains a byte-identical companion
// (`source_blobs`) keyed on BLAKE3(bytes). `_source.content_hash` (populated
// already for the Σ head chain) becomes the FK-shaped pointer into
// `source_blobs`. Phase 1 is dual-store — `_source` still populated as before,
// `source_blobs` populated additively; consumer migration is Phase 2, drop of
// `_source.source` is Phase 3.
//
// Blob unit: per-file (ADR-0028 §2.2). Sub-file dedup via CDC (ley-line
// ADR-014) is a downstream refinement.

/// DDL for `source_blobs` — content-addressed source byte store. One row per
/// UNIQUE byte content keyed on BLAKE3(blob_bytes). `byte_len` is a stored
/// generated column so consumers can filter by size without materializing the
/// blob (index scan + covering `byte_len` predicate). Populated by
/// `INSERT OR IGNORE`, so byte-identical source content across files/repos
/// deduplicates at insert time.
pub const SOURCE_BLOBS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS source_blobs (
    blob_hash BLOB PRIMARY KEY,
    blob_bytes BLOB NOT NULL,
    byte_len INTEGER GENERATED ALWAYS AS (length(blob_bytes)) STORED
);";

/// Create the ADR-0028 source-blobs table (idempotent). Runs alongside the
/// existing `_source` schema; Phase 1 is dual-store.
pub fn create_source_blobs_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(SOURCE_BLOBS_DDL)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Arena-resident query blobs — override .scm store (bead ley-line-open-e72629)
// ---------------------------------------------------------------------------
//
// An arena may carry OVERRIDE tree-sitter `.scm` query blobs that replace the
// compiled-in `queries/<lang>/tags.scm` defaults for a language, behind a
// BLAKE3-hash allowlist (operator-controlled env `LLO_TRUSTED_QUERY_HASHES`).
// Storage mirrors source_blobs: a content-addressed blob table
// plus an FK-shaped pointer. Everything durable lives inside the one .db, so
// an arena moves/backs-up as a single file — a sidecar would silently detach.
//
// `query_blobs` keys on BLAKE3(blob_bytes); the resolver verifies bytes hash
// to their key before trusting a row. `_queries` points a (lang, kind) at a
// blob. `kind` is 'tags' today (the extraction query); the column leaves room
// for 'injections' without a schema change.

/// DDL for `query_blobs` — content-addressed override-query store. One row per
/// UNIQUE `.scm` blob keyed on BLAKE3(blob_bytes).
pub const QUERY_BLOBS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS query_blobs (
    blob_hash BLOB PRIMARY KEY,
    blob_bytes BLOB NOT NULL
);";

/// DDL for `_queries` — pointer from (lang, kind) to an override blob. The
/// FK-shaped `blob_hash` references `query_blobs`, same discipline as
/// `_source.content_hash → source_blobs.blob_hash`.
pub const QUERIES_DDL: &str = "\
CREATE TABLE IF NOT EXISTS _queries (
    lang TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'tags',
    blob_hash BLOB NOT NULL REFERENCES query_blobs(blob_hash),
    PRIMARY KEY (lang, kind)
);";

/// Create the override-query tables (idempotent). Runs alongside the existing
/// schema; an arena with no override rows behaves exactly as the compiled-in
/// defaults.
pub fn create_query_blob_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(QUERY_BLOBS_DDL)?;
    conn.execute_batch(QUERIES_DDL)?;
    Ok(())
}

/// One arena-resident `tags` override: the pointer row joined to its blob
/// bytes. `blob_hash` is the pointer's stored key; the resolver re-hashes
/// `blob_bytes` and rejects any row where the two disagree.
pub struct QueryOverrideRow {
    pub lang: String,
    pub blob_hash: Vec<u8>,
    pub blob_bytes: Vec<u8>,
}

/// Read every `kind = 'tags'` override from the arena, joining the pointer to
/// its blob bytes. A legacy arena with no `_queries`/`query_blobs` tables
/// (the JOIN's prepare fails) yields an empty vec — absence of the tables is
/// "no overrides", never an error.
pub fn read_query_overrides(conn: &Connection) -> Result<Vec<QueryOverrideRow>> {
    let mut stmt = match conn.prepare(
        "SELECT q.lang, q.blob_hash, b.blob_bytes \
         FROM _queries q JOIN query_blobs b ON b.blob_hash = q.blob_hash \
         WHERE q.kind = 'tags' ORDER BY q.lang",
    ) {
        Ok(s) => s,
        Err(_) => return Ok(Vec::new()),
    };
    let rows = stmt
        .query_map([], |r| {
            Ok(QueryOverrideRow {
                lang: r.get(0)?,
                blob_hash: r.get(1)?,
                blob_bytes: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Analysis-substrate: _cfg + _cfg_edge (decade `dataflow-substrate` T1.b2)
// bead `ley-line-open-46d46b`
// ---------------------------------------------------------------------------
//
// Intra-procedural control-flow-graph tables the CFG builder (T1.b3) emits.
// Additive to the existing schema — no consumer read yet in this bead; that
// lands with the builder in T1.b3.
//
// Keying discipline: `_cfg.node_hash` REFERENCES `node_content(node_hash)`
// (ADR-0027 merkle-AST IR), so a CFG row without a corresponding subtree in
// the content-addressed store is a loud FK error under
// `PRAGMA foreign_keys = ON`. `_cfg_edge` carries a composite FK to
// `_cfg(node_hash, block_id)` for the same reason: an edge to a
// non-existent block is caught at insert time, not at query.
//
// `block_kind` is a κ-canonical CFG kind — one of the 10 entries in
// `crate::languages::CFG_CANONICAL_KINDS` (T1.b1, bead `46aef2`). The DDL
// doesn't enforce membership via CHECK (SQLite CHECK constraints would need
// listing all 10 literals inline, which drifts from the Rust-side const);
// the builder (T1.b3) is the invariant-holder here, and a pin test in T1.b3
// asserts every emitted `block_kind` lives in the const array.
//
// `complexity` is stamped by T1.b4 (McCabe cyclomatic complexity as a
// materialized `_cfg.complexity` column). Nullable so T1.b3 can land the
// builder before T1.b4 wires the computation.

/// DDL for `_cfg` — table only, no indexes. One row per basic block in the
/// intra-procedural CFG of a function-body subtree, keyed on
/// `(node_hash, block_id)`. `node_hash` is the function-body subtree's
/// merkle address (ADR-0027); `block_id` is a walk-local index. Two
/// byte-identical function bodies share ALL their `_cfg` rows — dedupes
/// cross-file for the same reason `node_content` does. `source_id` is
/// denormalized alongside for cheap "CFG blocks in this file" queries
/// (see `idx_cfg_source`).
pub const CFG_TABLE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS _cfg (
    node_hash BLOB NOT NULL REFERENCES node_content(node_hash),
    source_id TEXT NOT NULL,
    block_id INTEGER NOT NULL,
    block_kind TEXT NOT NULL,
    entry_offset INTEGER NOT NULL,
    exit_offset INTEGER NOT NULL,
    complexity INTEGER,
    PRIMARY KEY (node_hash, block_id)
);";

/// DDL for `_cfg_edge` — table only, no indexes. One row per directed edge
/// between two basic blocks. FK is composite (endpoints of the edge each
/// point at a `_cfg(node_hash, block_id)` row). `edge_kind` is a free-form
/// tag the builder stamps (e.g. `fallthrough`, `taken`, `not_taken`,
/// `back`, `throw`) — not κ-canonical in this bead; the builder decides
/// the closed set once it lands (T1.b3).
pub const CFG_EDGE_TABLE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS _cfg_edge (
    from_node_hash BLOB NOT NULL,
    from_block_id INTEGER NOT NULL,
    to_node_hash BLOB NOT NULL,
    to_block_id INTEGER NOT NULL,
    edge_kind TEXT NOT NULL,
    FOREIGN KEY (from_node_hash, from_block_id) REFERENCES _cfg(node_hash, block_id),
    FOREIGN KEY (to_node_hash, to_block_id) REFERENCES _cfg(node_hash, block_id)
);";

/// DDL for the `_cfg` + `_cfg_edge` indexes — deferred post-COMMIT for
/// bulk-load, matching the existing schema pattern. Successor lookup
/// (`(from_node_hash, from_block_id)`) is the load-bearing traversal for
/// T3 taint fixpoint (`iterate` over successors); predecessor lookup
/// (`(to_node_hash, to_block_id)`) is needed for T2 dominance/phi
/// placement. `_cfg.source_id` for "give me all CFG blocks in this file"
/// smell-rule queries.
pub const CFG_INDEXES_DDL: &str = "\
CREATE INDEX IF NOT EXISTS idx_cfg_source ON _cfg(source_id);
CREATE INDEX IF NOT EXISTS idx_cfg_edge_from ON _cfg_edge(from_node_hash, from_block_id);
CREATE INDEX IF NOT EXISTS idx_cfg_edge_to ON _cfg_edge(to_node_hash, to_block_id);";

/// Combined `_cfg` + `_cfg_edge` table + index DDL. Preserves the
/// pre-split contract offered by the sibling `AST_DDL`, `REFS_DDL`, etc.
pub const CFG_DDL: &str = "\
CREATE TABLE IF NOT EXISTS _cfg (
    node_hash BLOB NOT NULL REFERENCES node_content(node_hash),
    source_id TEXT NOT NULL,
    block_id INTEGER NOT NULL,
    block_kind TEXT NOT NULL,
    entry_offset INTEGER NOT NULL,
    exit_offset INTEGER NOT NULL,
    complexity INTEGER,
    PRIMARY KEY (node_hash, block_id)
);
CREATE TABLE IF NOT EXISTS _cfg_edge (
    from_node_hash BLOB NOT NULL,
    from_block_id INTEGER NOT NULL,
    to_node_hash BLOB NOT NULL,
    to_block_id INTEGER NOT NULL,
    edge_kind TEXT NOT NULL,
    FOREIGN KEY (from_node_hash, from_block_id) REFERENCES _cfg(node_hash, block_id),
    FOREIGN KEY (to_node_hash, to_block_id) REFERENCES _cfg(node_hash, block_id)
);
CREATE INDEX IF NOT EXISTS idx_cfg_source ON _cfg(source_id);
CREATE INDEX IF NOT EXISTS idx_cfg_edge_from ON _cfg_edge(from_node_hash, from_block_id);
CREATE INDEX IF NOT EXISTS idx_cfg_edge_to ON _cfg_edge(to_node_hash, to_block_id);";

/// Create the `_cfg` + `_cfg_edge` tables (idempotent), no indexes.
/// Pair with [`create_cfg_indexes`] post-`COMMIT` on bulk-load paths.
///
/// Depends on `node_content` (ADR-0027 merkle-AST IR) existing on the
/// same connection — the FK `_cfg.node_hash REFERENCES node_content` errors
/// at CREATE TABLE time if the target is missing. Call after
/// [`create_ir_tables`].
pub fn create_cfg_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(CFG_TABLE_DDL)?;
    conn.execute_batch(CFG_EDGE_TABLE_DDL)?;
    Ok(())
}

/// Create `_cfg` + `_cfg_edge` indexes (idempotent). Deferred
/// post-COMMIT for bulk-load per the existing pattern
/// ([`create_ast_indexes`], [`create_refs_indexes`]).
pub fn create_cfg_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(CFG_INDEXES_DDL)?;
    Ok(())
}

/// Create `_cfg`, `_cfg_edge`, and their indexes (idempotent). For
/// callers that don't need the deferred-index split.
pub fn create_cfg_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(CFG_DDL)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Meta table (parse metadata) and the incremental-reparse stat index
// ---------------------------------------------------------------------------

/// DDL for the `_meta` table — key/value store for parse metadata.
pub const META_DDL: &str = "\
CREATE TABLE IF NOT EXISTS _meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);";

/// Create the `_meta` table (idempotent). No secondary index — the PRIMARY
/// KEY suffices.
///
/// projection-v6 (bead `ley-line-open-8f37c4`): `_file_index` is gone. It
/// held `(path, mtime, size)` for the incremental-reparse stat prefilter,
/// which the projection already carries on the file's own `nodes` row
/// (`size`, `mtime`, stamped from the filesystem since #381) keyed by
/// `_source.file_id`. [`read_file_stats`] reads that join.
pub fn create_index_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(META_DDL)?;
    Ok(())
}

/// Create every secondary index across `nodes`, `_ast`, `node_refs`,
/// `node_defs`, and `_imports`. Idempotent (`IF NOT EXISTS`), so it's
/// safe to call on an already-indexed connection (used by `cmd_parse`
/// after `COMMIT` to defer index maintenance out of the bulk-insert
/// hot path — see bead `ley-line-open-9ccbc7`).
pub fn create_post_load_indexes(conn: &Connection) -> Result<()> {
    create_ast_indexes(conn)?;
    create_refs_indexes(conn)?;
    Ok(())
}

/// Variant of [`create_post_load_indexes`] that omits `idx_source_file`.
/// Ley-line's `cmd_parse` never populates the `nodes.source_file`
/// column (that's mache's lazy-resolution flow), so the partial index
/// `WHERE source_file IS NOT NULL` materializes to zero rows yet still
/// pays a 535K-row scan on the mache 765-file bench (~45 ms) to
/// evaluate the predicate against every row. Skipping here is safe
/// because:
///   - mache builds its own schema with the indexes mache needs
///     (via mache's own DDL, not via `create_post_load_indexes_*`).
///   - Any ley-line code path that needs `idx_source_file` will
///     trigger its creation via `create_nodes_indexes` (still
///     idempotent), so semantics are preserved.
///
/// See bead `ley-line-open-cbbedf` Attack 3.
pub fn create_post_load_indexes_skip_unused(conn: &Connection) -> Result<()> {
    // Just `idx_parent_kind_ord` from the nodes-indexes pair — the second
    // (`idx_source_file`) is the unused one we're skipping. The display
    // views land here too (post-COMMIT, zero insert-phase cost).
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_parent_kind_ord ON nodes(parent_nid, kind_id, ord);",
    )?;
    conn.execute_batch(leyline_schema::V_NODE_PATH_DDL)?;
    conn.execute_batch(AST_INDEXES_DDL)?;
    create_refs_indexes(conn)?;
    Ok(())
}

/// Read every projected file's `(mtime_ns, size)` keyed by its rel path —
/// the stat pair the incremental-reparse prefilter compares against the
/// filesystem (bead `ley-line-open-8f37c4`).
///
/// The pair lives on the file's own `nodes` row (ordinal 0 of its
/// `file_id` range), stamped from the filesystem at parse time (#381);
/// `_source.id` is the rel path and `_source.file_id` names the row. A
/// `_source` row whose file node is missing has no stat pair and is
/// absent from the map, so it reparses — the honest answer for a
/// half-written file.
pub fn read_file_stats(conn: &Connection) -> Result<std::collections::HashMap<String, (i64, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT s.id, n.mtime, n.size FROM _source s \
         JOIN nodes n ON n.nid = (s.file_id << 24)",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            (row.get::<_, i64>(1)?, row.get::<_, i64>(2)?),
        ))
    })?;
    let mut map = std::collections::HashMap::new();
    for row in rows {
        let (path, (mtime, size)) = row?;
        map.insert(path, (mtime, size));
    }
    Ok(map)
}

/// [`read_file_stats`] for one path.
pub fn read_file_stat(conn: &Connection, path: &str) -> Result<Option<(i64, i64)>> {
    Ok(conn
        .prepare_cached(
            "SELECT n.mtime, n.size FROM _source s \
             JOIN nodes n ON n.nid = (s.file_id << 24) WHERE s.id = ?1",
        )?
        .query_row([path], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?)
}

/// Insert or replace a meta key/value pair.
pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO _meta (key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

/// Read a meta key. Returns `Ok(None)` when the row is absent. SQL errors
/// (broken connection, missing _meta table, etc.) propagate as `Err`.
///
/// Counterpart to `set_meta`. Centralizes the `SELECT value FROM _meta`
/// query so callers can't independently drift on column name or NULL
/// handling.
pub fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    match conn.query_row("SELECT value FROM _meta WHERE key = ?1", [key], |row| {
        row.get::<_, String>(0)
    }) {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Delete all rows for a source file across ALL tables.
///
/// The `nodes` table uses path-prefix deletion because node IDs are structured
/// as `<file>/<ast_path>` (e.g. `main.go/function_declaration_0/identifier`).
///
/// Optional `_lsp*` tables are handled defensively: if LSP enrichment has
/// run on this database the tables exist and rows keyed by node_id need
/// to follow the file deletion (otherwise stale `_lsp*` rows orphan and
/// accumulate at registry-repo scale across file churn). If LSP has
/// never run, the tables don't exist and we skip.
pub fn delete_file_rows(conn: &Connection, path: &str) -> Result<()> {
    // The table list and the operation live in `leyline_schema`
    // (`FILE_KEYED_TABLES`), which every crate above can reach without a
    // feature flag — the mount's `rm`/`mv` and `reproject` used to keep
    // their own shorter lists (beads `ley-line-open-af3817`, `2b6444`).
    // Content-addressed stores (`source_blobs`, `node_content`) are not
    // per-file and are left to the GC sweep, as before.
    leyline_schema::delete_file_rows(conn, path)
}

/// Remove directory nodes (negative nids) that have no remaining children,
/// iterating until no more orphans remain. Returns the total number of rows
/// removed. The `dirs` interning rows stay — like `files`, the dir-id
/// assignment is append-only; this sweeps only the presentation rows in
/// `nodes`.
pub fn sweep_orphaned_dirs(conn: &Connection) -> Result<usize> {
    let mut total = 0;
    loop {
        let removed = conn.execute(
            "DELETE FROM nodes WHERE nid < -1 \
             AND nid NOT IN (SELECT DISTINCT parent_nid FROM nodes WHERE parent_nid IS NOT NULL)",
            [],
        )?;
        if removed == 0 {
            break;
        }
        total += removed;
    }
    Ok(total)
}

/// [`sweep_orphaned_dirs`] for the directories above `path`, the only ones
/// deleting that file can have emptied. Reads one index entry per level,
/// where the full sweep reads every node (ADR-0050 W1).
pub fn sweep_orphaned_dirs_above(conn: &Connection, path: &str) -> Result<()> {
    let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    for dir_id in leyline_schema::lookup_dir_chain(conn, dir)?
        .unwrap_or_default()
        .into_iter()
        .rev()
    {
        conn.prepare_cached(
            "DELETE FROM nodes WHERE nid = ?1 \
             AND NOT EXISTS (SELECT 1 FROM nodes WHERE parent_nid = ?1)",
        )?
        .execute([leyline_schema::dir_nid(dir_id)])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_schema_creates_tables() {
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();

        let file_id = ensure_file_id(&conn, "main.go").unwrap();
        insert_ref(&conn, "Println", file_nid(file_id, 3), None, None).unwrap();
        insert_def(&conn, "Add", file_nid(file_id, 1), None, None).unwrap();
        insert_import(&conn, "fmt", "fmt", "main.go").unwrap();

        let ref_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM node_refs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ref_count, 1);
        let def_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM node_defs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(def_count, 1);
        let import_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM _imports", [], |r| r.get(0))
            .unwrap();
        assert_eq!(import_count, 1);
    }

    #[test]
    fn file_stats_come_from_the_file_row() {
        // projection-v6: the incremental prefilter's stat pair is the file
        // row's own (mtime, size), keyed through _source.file_id. A _source
        // row with no file node has no pair and is absent, so it reparses.
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_index_schema(&conn).unwrap();

        let main_id = ensure_file_id(&conn, "main.go").unwrap();
        insert_source(&conn, "main.go", "go", b"package main", main_id).unwrap();
        insert_node(
            &conn,
            file_nid(main_id, 0),
            None,
            None,
            None,
            1,
            0,
            500,
            1000,
            "",
        )
        .unwrap();

        let util_id = ensure_file_id(&conn, "util.go").unwrap();
        insert_source(&conn, "util.go", "go", b"package util", util_id).unwrap();
        insert_node(
            &conn,
            file_nid(util_id, 0),
            None,
            None,
            None,
            1,
            0,
            300,
            2000,
            "",
        )
        .unwrap();

        let orphan_id = ensure_file_id(&conn, "half.go").unwrap();
        insert_source(&conn, "half.go", "go", b"package half", orphan_id).unwrap();

        let stats = read_file_stats(&conn).unwrap();
        assert_eq!(
            stats.len(),
            2,
            "a _source row without its file node has no stat pair"
        );
        assert_eq!(stats["main.go"], (1000, 500));
        assert_eq!(stats["util.go"], (2000, 300));
        assert!(!stats.contains_key("half.go"));
        for path in ["main.go", "util.go", "half.go", "absent.go"] {
            assert_eq!(
                read_file_stat(&conn, path).unwrap(),
                stats.get(path).copied(),
                "{path}: one path reads what the whole read has for it"
            );
        }
    }

    #[test]
    fn meta_roundtrip() {
        let conn = Connection::open_in_memory().unwrap();
        create_index_schema(&conn).unwrap();

        set_meta(&conn, "source_root", "/tmp/project").unwrap();
        let val: String = conn
            .query_row(
                "SELECT value FROM _meta WHERE key = 'source_root'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(val, "/tmp/project");
    }

    #[test]
    fn meta_upsert_overwrites_existing_key() {
        // _meta uses TEXT PRIMARY KEY on key + INSERT OR REPLACE in
        // set_meta. Pin the overwrite path: subsequent set_meta on
        // the same key replaces the value, doesn't error or duplicate.
        // Load-bearing for the daemon's `tree-sitter_version` /
        // `lsp_version` / per-pass-version meta tracking — these are
        // bumped on every successful pass.
        let conn = Connection::open_in_memory().unwrap();
        create_index_schema(&conn).unwrap();

        set_meta(&conn, "tree-sitter_version", "1").unwrap();
        set_meta(&conn, "tree-sitter_version", "5").unwrap();
        set_meta(&conn, "tree-sitter_version", "12").unwrap();

        let val: String = conn
            .query_row(
                "SELECT value FROM _meta WHERE key = 'tree-sitter_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(val, "12", "third write must win");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM _meta WHERE key = 'tree-sitter_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "must not duplicate rows");
    }

    #[test]
    fn get_meta_roundtrip_and_missing_key() {
        // Counterpart to meta_roundtrip: pin get_meta's three-way
        // contract. Drift here would silently change every
        // enrichment-pass version-tracking decision.
        let conn = Connection::open_in_memory().unwrap();
        create_index_schema(&conn).unwrap();

        // Missing key → Ok(None), NOT Err.
        assert_eq!(get_meta(&conn, "absent_key").unwrap(), None);

        // Round-trip: set then get returns the exact value.
        set_meta(&conn, "k1", "v1").unwrap();
        assert_eq!(get_meta(&conn, "k1").unwrap(), Some("v1".to_string()));

        // Overwrite: get reflects the latest set.
        set_meta(&conn, "k1", "v2").unwrap();
        assert_eq!(get_meta(&conn, "k1").unwrap(), Some("v2".to_string()));
    }

    #[test]
    fn get_meta_propagates_sql_errors() {
        // Drift guard against the silent-swallow pattern. If `_meta`
        // doesn't exist (caller has the wrong connection / pre-schema
        // database), get_meta MUST return Err so callers can see and
        // log it. Callers that want "treat missing-table as None" can
        // .ok() at the call site — making the choice explicit.
        let conn = Connection::open_in_memory().unwrap();
        // Note: no create_index_schema call.
        let r = get_meta(&conn, "any");
        assert!(
            r.is_err(),
            "missing _meta table must propagate as Err, got {r:?}",
        );
    }

    /// Mint a minimal two-row file (file node + one leaf) plus a ref and a
    /// def, the v5 way. Returns the file's nid range.
    fn mint_file(conn: &Connection, rel: &str, token: &str) -> (Nid, Nid) {
        let file_id = ensure_file_id(conn, rel).unwrap();
        let dir_id = ensure_dir_nodes(conn, rel, 1).unwrap();
        let base = file_nid(file_id, 0);
        let name = rel.rsplit_once('/').map(|(_, n)| n).unwrap_or(rel);
        let name_id = intern_name(conn, name).unwrap();
        let k_root = intern_kind(conn, "go", "source_file").unwrap();
        let k_fn = intern_kind(conn, "go", "function_declaration").unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO nodes (nid, parent_nid, name_id, kind_id, kind, ord, mtime, record) \
             VALUES (?1, ?2, ?3, ?4, 1, 0, 1, '')",
            params![base, dir_nid(dir_id), name_id, k_root],
        )
        .unwrap();
        insert_node(
            conn,
            base + 1,
            Some(base),
            None,
            Some(k_fn),
            0,
            0,
            4,
            1,
            "body",
        )
        .unwrap();
        insert_source(conn, rel, "go", b"package x", file_id).unwrap();
        insert_ref(conn, token, base + 1, None, None).unwrap();
        insert_def(conn, token, base + 1, None, None).unwrap();
        file_nid_range(file_id)
    }

    fn rows_in_range(conn: &Connection, table: &str, key: &str, lo: Nid, hi: Nid) -> i64 {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE {key} BETWEEN ?1 AND ?2"),
            params![lo, hi],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn delete_file_rows_cleans_all_tables() {
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_index_schema(&conn).unwrap();

        // Two files
        let (a_lo, a_hi) = mint_file(&conn, "a.go", "Foo");
        let (b_lo, b_hi) = mint_file(&conn, "b.go", "Bar");

        delete_file_rows(&conn, "a.go").unwrap();

        // a.go gone
        assert_eq!(rows_in_range(&conn, "nodes", "nid", a_lo, a_hi), 0);
        assert_eq!(rows_in_range(&conn, "node_refs", "nid", a_lo, a_hi), 0);
        assert_eq!(rows_in_range(&conn, "node_defs", "nid", a_lo, a_hi), 0);
        let a_source: i64 = conn
            .query_row("SELECT COUNT(*) FROM _source WHERE id = 'a.go'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(a_source, 0);
        assert!(
            !read_file_stats(&conn).unwrap().contains_key("a.go"),
            "a deleted file has no stat pair for the incremental prefilter"
        );

        // b.go intact
        assert_eq!(rows_in_range(&conn, "nodes", "nid", b_lo, b_hi), 2);
        assert_eq!(rows_in_range(&conn, "node_refs", "nid", b_lo, b_hi), 1);

        // The interning row survives deletion: a re-created a.go re-binds to
        // its old file_id (append-only assignment, no id reuse).
        assert!(lookup_file_id(&conn, "a.go").unwrap().is_some());
    }

    #[test]
    fn delete_file_rows_cleans_lsp_tables_when_present() {
        // Cross-crate cleanup pin. _lsp* tables are created by leyline-
        // lsp::project::create_lsp_schema; if LSP enrichment ran at
        // least once they exist on the connection, and rows are keyed
        // by node_id (matching the file's path namespace). Without
        // explicit cleanup, _lsp* rows accumulate as files churn at
        // registry scale — every file delete+reparse cycle leaves the
        // prior LSP enrichment as orphaned rows.
        //
        // Simulate the leyline-lsp schema in-place (we can't use it
        // directly without inverting the dep graph; the schema is
        // simple enough to recreate here with the same column shapes).
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_index_schema(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE _lsp (
                nid INTEGER PRIMARY KEY,
                symbol_kind TEXT,
                detail TEXT,
                start_line INTEGER NOT NULL,
                start_col INTEGER NOT NULL,
                end_line INTEGER NOT NULL,
                end_col INTEGER NOT NULL,
                diagnostics TEXT
            );
            CREATE TABLE _lsp_defs (nid INTEGER, def_uri TEXT, def_start_line INT, def_start_col INT, def_end_line INT, def_end_col INT);
            CREATE TABLE _lsp_refs (nid INTEGER, ref_uri TEXT, ref_start_line INT, ref_start_col INT, ref_end_line INT, ref_end_col INT);
            CREATE TABLE _lsp_hover (nid INTEGER PRIMARY KEY, hover_text TEXT);
            CREATE TABLE _lsp_completions (nid INTEGER, label TEXT, kind TEXT, detail TEXT, documentation TEXT, sort_text TEXT);",
        )
        .unwrap();

        let (a_lo, a_hi) = mint_file(&conn, "a.go", "Foo");
        let (b_lo, b_hi) = mint_file(&conn, "b.go", "Bar");

        // Two files' worth of LSP rows, keyed by nids in each file's range.
        conn.execute(
            "INSERT INTO _lsp (nid, symbol_kind, detail, start_line, start_col, end_line, end_col) \
             VALUES (?1, 'function', 'a-detail', 0, 0, 1, 0), \
                    (?2, 'function', 'b-detail', 0, 0, 1, 0)",
            params![a_lo + 1, b_lo + 1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _lsp_hover (nid, hover_text) VALUES (?1, 'a-hover'), (?2, 'b-hover')",
            params![a_lo + 1, b_lo + 1],
        )
        .unwrap();

        // Pre-condition: a.go's LSP rows exist.
        assert_eq!(
            rows_in_range(&conn, "_lsp", "nid", a_lo, a_hi),
            1,
            "pre-condition: a.go LSP row should exist"
        );

        delete_file_rows(&conn, "a.go").unwrap();

        // a.go's LSP rows: gone.
        assert_eq!(
            rows_in_range(&conn, "_lsp", "nid", a_lo, a_hi),
            0,
            "_lsp rows for a.go must be cleaned up"
        );
        assert_eq!(
            rows_in_range(&conn, "_lsp_hover", "nid", a_lo, a_hi),
            0,
            "_lsp_hover rows for a.go must be cleaned up"
        );

        // b.go's LSP rows: intact.
        assert_eq!(
            rows_in_range(&conn, "_lsp", "nid", b_lo, b_hi),
            1,
            "_lsp rows for b.go must NOT be cleaned up"
        );
    }

    #[test]
    fn delete_file_rows_skips_lsp_tables_when_absent() {
        // The optional _lsp* cleanup must NOT error when the tables
        // don't exist (i.e. LSP enrichment never ran on this database).
        // Without the IF EXISTS guard, every parse-pass deletion on a
        // never-LSP'd db would hit "no such table: _lsp" and error.
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_index_schema(&conn).unwrap();
        // Note: NO _lsp* tables created.

        let (a_lo, a_hi) = mint_file(&conn, "a.go", "Foo");

        // delete_file_rows must succeed even without _lsp* tables.
        delete_file_rows(&conn, "a.go").unwrap();
        assert_eq!(rows_in_range(&conn, "nodes", "nid", a_lo, a_hi), 0);
    }

    #[test]
    fn delete_file_rows_does_not_touch_the_adjacent_range() {
        // Range-boundary pin, the v5 descendant of the pre-v5
        // prefix-sibling trap ("a" vs "ab" under an unanchored LIKE). Two
        // CONSECUTIVE file_ids own adjacent nid ranges; an off-by-one in
        // `file_nid_range` (`.. (file_id+1) << 24` inclusive instead of
        // `.. base | 0xFFFFFF`) deletes the first row of the NEXT file.
        // Plant that exact row: the second file's node at ordinal 0.
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_index_schema(&conn).unwrap();

        let (a_lo, a_hi) = mint_file(&conn, "a.go", "Foo");
        let (b_lo, b_hi) = mint_file(&conn, "b.go", "Bar");
        assert_eq!(
            a_hi + 1,
            b_lo,
            "fixture: consecutive file_ids must own adjacent ranges, or this \
             pin asserts nothing"
        );

        delete_file_rows(&conn, "a.go").unwrap();

        assert_eq!(rows_in_range(&conn, "nodes", "nid", a_lo, a_hi), 0);
        assert_eq!(
            rows_in_range(&conn, "nodes", "nid", b_lo, b_hi),
            2,
            "the adjacent file's rows — its ordinal-0 node above all — must \
             survive deletion of its neighbour"
        );
    }

    #[test]
    fn ts_schema_creates_all_indexes() {
        // Scale-problem pin completing the index-existence triplet
        // (leyline-schema ✓, leyline-lsp ✓, leyline-ts ←). These
        // indexes accelerate ref/def token search, per-file occurrence
        // deletes (nid range on idx_refs_node/idx_defs_node), and
        // per-source import enumeration. A refactor DROP'ing any
        // silently degrades query latency on every populated db.
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_index_schema(&conn).unwrap();
        // projection-v5: no idx_ast_source — `_ast` file scoping is a PK
        // range; idx_refs_node/idx_defs_node serve the per-file deletes.
        for index_name in [
            "idx_refs_token",
            "idx_refs_node",
            "idx_defs_token",
            "idx_defs_node",
            "idx_imports_source",
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='index' AND name=?1",
                    [index_name],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "missing index: {index_name}");
        }
    }

    #[test]
    fn read_file_stats_handles_thousand_entries() {
        // Scale-problem pin. read_file_stats loads EVERY projected file's
        // stat pair into a HashMap at once — at 50k files (a registry-
        // sized repo) this is ~3 MB held in memory per call. The
        // two-entry test above can't catch a refactor that introduced a
        // LIMIT, an early break, or a chunked read that silently dropped
        // the tail. Pin: 1000 entries round-trip identity (a refactor
        // stopping at SQLite's default page-size boundary would catch here).
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_index_schema(&conn).unwrap();

        for i in 0..1000 {
            let rel = format!("path/{i:04}.go");
            let file_id = ensure_file_id(&conn, &rel).unwrap();
            insert_source(&conn, &rel, "go", b"package p", file_id).unwrap();
            insert_node(
                &conn,
                file_nid(file_id, 0),
                None,
                None,
                None,
                1,
                0,
                (i * 7) as i64,
                i as i64,
                "",
            )
            .unwrap();
        }

        let index = read_file_stats(&conn).unwrap();
        assert_eq!(index.len(), 1000, "must read every row, no truncation");
        // Spot-check the first, middle, and last entries.
        assert_eq!(index["path/0000.go"], (0, 0));
        assert_eq!(index["path/0500.go"], (500, 500 * 7));
        assert_eq!(index["path/0999.go"], (999, 999 * 7));
    }

    #[test]
    fn sweep_orphaned_dirs_handles_deep_nesting() {
        // Scale-problem pin. sweep_orphaned_dirs runs DELETE in a
        // loop until no rows are removed — depth-N nesting needs N
        // iterations because each pass only deletes the
        // currently-leaf dirs. Helm-charts ingest sweeps 2k+ orphan
        // dirs across many depths; a 50k-file registry repo could
        // hit depth 20+. Pin: a 30-deep chain terminates and removes
        // all 30 orphan dirs in one call. A refactor that capped
        // iterations or used a single non-recursive DELETE would
        // leave deep orphans behind.
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();

        // Build a deeply-nested chain: root→d0→d0/d1→...→d0/.../d29→file.
        let rel = (0..30)
            .map(|i| format!("d{i}"))
            .collect::<Vec<_>>()
            .join("/")
            + "/leaf.go";
        let file_id = ensure_file_id(&conn, &rel).unwrap();
        let dir_id = ensure_dir_nodes(&conn, &rel, 1).unwrap();
        let base = file_nid(file_id, 0);
        let name_id = intern_name(&conn, "leaf.go").unwrap();
        insert_node(
            &conn,
            base,
            Some(dir_nid(dir_id)),
            Some(name_id),
            None,
            1,
            0,
            0,
            1,
            "",
        )
        .unwrap();

        // Delete the file — every dir in the chain is now orphaned.
        conn.execute("DELETE FROM nodes WHERE nid = ?1", [base])
            .unwrap();

        let removed = sweep_orphaned_dirs(&conn).unwrap();
        assert_eq!(removed, 30, "must sweep all 30 nested dirs");
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 1, "only the root dir row should remain");
    }

    // ---------------------------------------------------------------------
    // T1.b2 — _cfg + _cfg_edge schema DDL (bead `ley-line-open-46d46b`)
    // ---------------------------------------------------------------------

    /// Insert a `node_content` row for a synthetic subtree so the
    /// `_cfg.node_hash` FK has a real target to point at. The tests
    /// here don't care about the content-addressing semantics — just
    /// that the FK resolves.
    fn insert_test_node_content(conn: &Connection, node_hash: &[u8]) {
        conn.execute(
            "INSERT OR IGNORE INTO node_content (node_hash, node_tag, kind, token, arity) \
             VALUES (?1, 1, 'function', NULL, 0)",
            rusqlite::params![node_hash],
        )
        .unwrap();
    }

    #[test]
    fn schema_cfg_ddl_creates_tables() {
        // Bead ley-line-open-46d46b. Pin the additive DDL — `_cfg` and
        // `_cfg_edge` exist after create_cfg_schema, indexes registered,
        // idempotent on repeat call.
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_ir_tables(&conn).unwrap();
        create_cfg_schema(&conn).unwrap();

        for table in ["_cfg", "_cfg_edge"] {
            let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "table missing: {table}");
        }
        for index_name in ["idx_cfg_source", "idx_cfg_edge_from", "idx_cfg_edge_to"] {
            let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='index' AND name=?1",
                    [index_name],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "index missing: {index_name}");
        }

        // Idempotent — second call must succeed (uses IF NOT EXISTS).
        create_cfg_schema(&conn).unwrap();
    }

    #[test]
    fn schema_cfg_ddl_enforces_foreign_keys() {
        // Bead ley-line-open-46d46b. FK-enforcement is the whole point
        // of the additive schema — a `_cfg` row with `node_hash` that
        // has no `node_content` target MUST error at insert, not
        // silently corrupt the analysis substrate.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_ir_tables(&conn).unwrap();
        create_cfg_schema(&conn).unwrap();

        let orphan_hash = &[0xFFu8; 32][..];
        let insert_result = conn.execute(
            "INSERT INTO _cfg (node_hash, source_id, block_id, block_kind, entry_offset, exit_offset) \
             VALUES (?1, 'a.go', 0, 'branch', 0, 42)",
            rusqlite::params![orphan_hash],
        );
        assert!(
            insert_result.is_err(),
            "orphan _cfg.node_hash MUST error under PRAGMA foreign_keys=ON, got Ok",
        );

        // Companion positive case: with a real node_content row, the
        // insert succeeds.
        let real_hash = &[0x11u8; 32][..];
        insert_test_node_content(&conn, real_hash);
        conn.execute(
            "INSERT INTO _cfg (node_hash, source_id, block_id, block_kind, entry_offset, exit_offset) \
             VALUES (?1, 'a.go', 0, 'branch', 0, 42)",
            rusqlite::params![real_hash],
        )
        .unwrap();
    }

    #[test]
    fn schema_cfg_ddl_edge_fks_enforce_endpoints() {
        // Bead ley-line-open-46d46b. Companion of the previous test for
        // the composite FK on `_cfg_edge`. An edge to a block_id that
        // doesn't exist in `_cfg` MUST error.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_ir_tables(&conn).unwrap();
        create_cfg_schema(&conn).unwrap();

        let hash = &[0x22u8; 32][..];
        insert_test_node_content(&conn, hash);

        // Insert one real block; edges to block_id=999 must error.
        conn.execute(
            "INSERT INTO _cfg (node_hash, source_id, block_id, block_kind, entry_offset, exit_offset) \
             VALUES (?1, 'a.go', 0, 'branch', 0, 42)",
            rusqlite::params![hash],
        )
        .unwrap();

        let bad_edge = conn.execute(
            "INSERT INTO _cfg_edge (from_node_hash, from_block_id, to_node_hash, to_block_id, edge_kind) \
             VALUES (?1, 0, ?1, 999, 'fallthrough')",
            rusqlite::params![hash],
        );
        assert!(
            bad_edge.is_err(),
            "_cfg_edge.to_block_id=999 with no matching _cfg row MUST error, got Ok",
        );
    }

    #[test]
    fn schema_cfg_ddl_complexity_column_is_nullable() {
        // Bead ley-line-open-46d46b. T1.b3 (CFG builder) lands the
        // schema BEFORE T1.b4 (cyclomatic complexity) wires the
        // computation. `_cfg.complexity` MUST accept NULL so T1.b3 can
        // ship without stamping the column, and T1.b4's UPDATE fills
        // it in later. Pin the nullable contract so a future refactor
        // adding NOT NULL breaks the phasing loudly.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_ir_tables(&conn).unwrap();
        create_cfg_schema(&conn).unwrap();

        let hash = &[0x33u8; 32][..];
        insert_test_node_content(&conn, hash);

        // Insert with NULL complexity — must succeed.
        conn.execute(
            "INSERT INTO _cfg (node_hash, source_id, block_id, block_kind, entry_offset, exit_offset, complexity) \
             VALUES (?1, 'a.go', 0, 'branch', 0, 42, NULL)",
            rusqlite::params![hash],
        )
        .unwrap();

        // Read back NULL as Option<i64>::None.
        let stored: Option<i64> = conn
            .query_row(
                "SELECT complexity FROM _cfg WHERE node_hash = ?1 AND block_id = 0",
                rusqlite::params![hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, None, "complexity must round-trip as NULL");

        // Update with a real complexity — must succeed and be visible
        // to a subsequent read.
        conn.execute(
            "UPDATE _cfg SET complexity = ?1 WHERE node_hash = ?2 AND block_id = 0",
            rusqlite::params![7i64, hash],
        )
        .unwrap();
        let updated: Option<i64> = conn
            .query_row(
                "SELECT complexity FROM _cfg WHERE node_hash = ?1 AND block_id = 0",
                rusqlite::params![hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(updated, Some(7));
    }

    #[test]
    fn schema_cfg_ddl_primary_key_dedupes_identical_blocks() {
        // Bead ley-line-open-46d46b. Two byte-identical function
        // bodies produce the same `node_hash` (ADR-0027 merkle-AST
        // dedup); the CFG built for that body is a pure function of
        // the hash, so both should collapse to ONE `_cfg` row set —
        // not two separately-keyed copies. The `(node_hash, block_id)`
        // PRIMARY KEY is the enforcer: `INSERT OR IGNORE` on the second
        // parse of the same body is a no-op.
        //
        // This is the dedup story that the whole differential-dataflow
        // arrangement in T3 hinges on — pin loudly.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_ir_tables(&conn).unwrap();
        create_cfg_schema(&conn).unwrap();

        let hash = &[0x44u8; 32][..];
        insert_test_node_content(&conn, hash);

        // First parse.
        conn.execute(
            "INSERT INTO _cfg (node_hash, source_id, block_id, block_kind, entry_offset, exit_offset) \
             VALUES (?1, 'a.go', 0, 'branch', 0, 42)",
            rusqlite::params![hash],
        )
        .unwrap();

        // Second parse — same body, different file. INSERT OR IGNORE
        // must silently keep the first row.
        conn.execute(
            "INSERT OR IGNORE INTO _cfg (node_hash, source_id, block_id, block_kind, entry_offset, exit_offset) \
             VALUES (?1, 'b.go', 0, 'branch', 0, 42)",
            rusqlite::params![hash],
        )
        .unwrap();

        let row_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM _cfg WHERE node_hash = ?1",
                rusqlite::params![hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            row_count, 1,
            "PRIMARY KEY (node_hash, block_id) must collapse identical bodies to one row"
        );

        // The first-writer's source_id wins under INSERT OR IGNORE.
        let source_id: String = conn
            .query_row(
                "SELECT source_id FROM _cfg WHERE node_hash = ?1 AND block_id = 0",
                rusqlite::params![hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            source_id, "a.go",
            "first-writer's source_id must win under INSERT OR IGNORE",
        );
    }

    /// `create_ir_tables` builds the ADR-0027 content tables and the base
    /// DDL's `node_hash` FK is enforceable. (The pre-v5 additive-ALTER
    /// mutation story this doc used to tell — `has_column` guards, inverted
    /// idempotence — died with the migrations themselves in projection-v5;
    /// the surviving contract is table existence, idempotence, and a live
    /// FK.)
    #[test]
    fn create_ir_tables_builds_content_tables_and_fk_holds() {
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        conn.execute_batch(DEFS_TABLE_DDL).unwrap();
        conn.execute_batch(REFS_TABLE_DDL).unwrap();
        create_ir_tables(&conn).unwrap();

        for table in ["node_content", "node_edge"] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "{table} MUST exist after create_ir_tables");
        }

        // Idempotent — runs on every parse.
        create_ir_tables(&conn).unwrap();

        // The base-DDL `content_id` FK (projection-v10) is enforceable: with
        // foreign_keys ON, a pointer at a nonexistent content row is a loud
        // insert error, and a resolving pointer succeeds.
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        let dangling = conn.execute(
            "INSERT INTO _ast (nid, kind_id, start_byte, end_byte, start_row, start_col, end_row, end_col, content_id) \
             VALUES (1, 1, 0, 1, 0, 0, 0, 1, 4242)",
            [],
        );
        let err = dangling.expect_err("a content_id with no node_content row must fail");
        assert!(
            err.to_string().contains("FOREIGN KEY"),
            "the refusal must be the FK; got: {err}"
        );
        insert_test_node_content(&conn, &[0u8; 32]);
        let id: i64 = conn
            .query_row(
                "SELECT content_id FROM node_content WHERE node_hash = ?1",
                params![&[0u8; 32][..]],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO _ast (nid, kind_id, start_byte, end_byte, start_row, start_col, end_row, end_col, content_id) \
             VALUES (1, 1, 0, 1, 0, 0, 0, 1, ?1)",
            params![id],
        )
        .unwrap();
    }

    /// projection-v10 (bead `ley-line-open-738dd9`): `create_ir_indexes`
    /// builds `idx_ast_content`, and "every location of this subtree" —
    /// the lookup `idx_ast_node_hash` served in v9 — plans as the
    /// `node_content` UNIQUE probe then a search on it, not a scan of `_ast`.
    /// Falsifier: `create_ir_indexes` doing nothing, or indexing the wrong
    /// column.
    #[test]
    fn create_ir_indexes_builds_the_content_index_a_hash_lookup_uses() {
        let conn = Connection::open_in_memory().unwrap();
        create_ast_tables(&conn).unwrap();
        assert!(!has_object(&conn, "index", "idx_ast_content"));
        create_ir_indexes(&conn).unwrap();
        let cols: Vec<String> = conn
            .prepare("SELECT name FROM pragma_index_info('idx_ast_content')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(cols, vec!["content_id".to_string()]);
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT a.nid FROM node_content c \
                 JOIN _ast a ON a.content_id = c.content_id WHERE c.node_hash = ?1",
            )
            .unwrap()
            .query_map([&[0u8; 32][..]], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|d| d.contains("idx_ast_content")),
            "the hash lookup must search idx_ast_content; plan: {plan:?}"
        );
        create_ir_indexes(&conn).unwrap(); // idempotent
    }

    /// projection-v10 (bead `ley-line-open-738dd9`): the three compatibility
    /// views render each occurrence's `content_id` back to the `node_hash`
    /// it names, keep the v9 column set (and only it — `content_id` stays
    /// inside the base tables), and keep a row whose pointer is NULL.
    /// Falsifier: a view joining on the wrong column, an INNER join (drops
    /// the NULL row), or a view that leaks `content_id`.
    #[test]
    fn hash_views_render_content_ids_back_to_node_hash() {
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        for view in ["v_ast_hash", "v_node_refs_hash", "v_node_defs_hash"] {
            assert!(has_object(&conn, "view", view), "{view} MUST exist");
        }
        // Two content rows, so a join on the wrong id renders the wrong hash.
        insert_test_node_content(&conn, &[0x11u8; 32]);
        insert_test_node_content(&conn, &[0x22u8; 32]);
        let id: ContentId = conn
            .query_row(
                "SELECT content_id FROM node_content WHERE node_hash = ?1",
                params![&[0x22u8; 32][..]],
                |r| r.get(0),
            )
            .unwrap();
        let kind = KindId::from_raw(1);
        insert_ast(&conn, Nid::from_raw(7), kind, 0, 1, 0, 0, 0, 1, Some(id)).unwrap();
        insert_ast(&conn, Nid::from_raw(8), kind, 0, 1, 0, 0, 0, 1, None).unwrap();
        conn.execute(
            "INSERT INTO node_refs (token, nid, content_id) VALUES ('r', 7, ?1)",
            params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO node_defs (token, nid, content_id) VALUES ('d', 7, ?1)",
            params![id],
        )
        .unwrap();

        for view in ["v_ast_hash", "v_node_refs_hash", "v_node_defs_hash"] {
            let h: Vec<u8> = conn
                .query_row(
                    &format!("SELECT node_hash FROM {view} WHERE nid = 7"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(h, vec![0x22u8; 32], "{view} renders the named hash");
            assert!(
                !has_column(&conn, view, "content_id").unwrap(),
                "{view} must not expose the arena-local content_id"
            );
        }
        let null_row: Option<Vec<u8>> = conn
            .query_row("SELECT node_hash FROM v_ast_hash WHERE nid = 8", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(null_row, None, "a NULL pointer keeps its row, hash NULL");
        let by_hash: i64 = conn
            .query_row(
                "SELECT nid FROM v_ast_hash WHERE node_hash = ?1",
                params![&[0x22u8; 32][..]],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(by_hash, 7, "a lookup by hash finds the occurrence");

        // The v9 column sets, exactly.
        for (view, base) in [
            ("v_ast_hash", "_ast"),
            ("v_node_refs_hash", "node_refs"),
            ("v_node_defs_hash", "node_defs"),
        ] {
            let cols = |t: &str| -> Vec<String> {
                let mut s = conn
                    .prepare("SELECT name FROM pragma_table_info(?1)")
                    .unwrap();
                s.query_map([t], |r| r.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            };
            let expected: Vec<String> = cols(base)
                .into_iter()
                .map(|c| {
                    if c == "content_id" {
                        "node_hash".into()
                    } else {
                        c
                    }
                })
                .collect();
            assert_eq!(cols(view), expected, "{view} keeps {base}'s v9 columns");
        }
    }

    /// **The v5 base DDL carries every occurrence column at birth.**
    ///
    /// Pre-v5, five additive ALTER migrations stamped these columns onto
    /// legacy arenas, and each survived body-replaced-by-`Ok(())` mutation at
    /// least once. projection-v5 removed the migrations outright — a pre-v5
    /// arena is refused at open, not patched — so the surviving guarantee is
    /// simpler and pinned here: the columns exist on a FRESH arena, which is
    /// the only arena shape v5 code ever writes.
    #[test]
    fn base_ddl_carries_every_occurrence_column() {
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        for (table, cols) in [
            (
                "_ast",
                &["nid", "kind_id", "start_byte", "end_col", "content_id"][..],
            ),
            (
                "node_defs",
                &[
                    "token",
                    "nid",
                    "container_nid",
                    "node_kind",
                    "start_byte",
                    "end_col",
                    "canonical_kind",
                    "content_id",
                ][..],
            ),
            (
                "node_refs",
                &[
                    "token",
                    "nid",
                    "container_nid",
                    "node_kind",
                    "start_byte",
                    "end_col",
                    "qualifier",
                    "content_id",
                ][..],
            ),
        ] {
            for col in cols {
                assert!(
                    has_column(&conn, table, col).unwrap(),
                    "{table}.{col} MUST exist in the base DDL — every INSERT \
                     naming it fails at runtime otherwise"
                );
            }
        }
    }

    /// Test-support probe (the production ALTER migrations that used it are
    /// gone as of projection-v5).
    fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
            [table, column],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    #[test]
    fn has_column_distinguishes_present_from_absent() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (a INTEGER, b TEXT);")
            .unwrap();

        assert!(has_column(&conn, "t", "a").unwrap(), "column a is present");
        assert!(has_column(&conn, "t", "b").unwrap(), "column b is present");
        assert!(
            !has_column(&conn, "t", "nope").unwrap(),
            "column `nope` is absent"
        );
        assert!(
            !has_column(&conn, "t", "").unwrap(),
            "the empty name matches nothing"
        );
    }

    /// Review-gate 3 of the identity ladder (bead `ley-line-open-17c271`):
    /// file-scoped deletes must plan as an index/PK range SEARCH, never a
    /// SCAN. The pre-v5 prefix-LIKE (`node_id LIKE ?1 || '/%'`) planned as
    /// a full SCAN on every one of these tables — no `case_sensitive_like`,
    /// non-literal prefix — measured 1,370–2,000× slower than a PK seek.
    #[test]
    fn file_scoped_deletes_plan_as_search_not_scan() {
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();
        create_refs_schema(&conn).unwrap();
        create_index_schema(&conn).unwrap();
        create_ast_indexes(&conn).unwrap();
        create_refs_indexes(&conn).unwrap();
        let (a_lo, a_hi) = mint_file(&conn, "a.go", "Foo");

        for sql in [
            "DELETE FROM nodes WHERE nid BETWEEN ?1 AND ?2",
            "DELETE FROM _ast WHERE nid BETWEEN ?1 AND ?2",
            "DELETE FROM node_refs WHERE nid BETWEEN ?1 AND ?2",
            "DELETE FROM node_defs WHERE nid BETWEEN ?1 AND ?2",
        ] {
            let plan: Vec<String> = {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                stmt.query_map(params![a_lo, a_hi], |r| r.get::<_, String>(3))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect()
            };
            let rendered = plan.join(" | ");
            assert!(
                rendered.contains("SEARCH"),
                "{sql}: plan must SEARCH an index or the PK; got {rendered:?}"
            );
            assert!(
                !rendered.contains("SCAN"),
                "{sql}: plan must not SCAN the table; got {rendered:?}"
            );
        }
    }

    #[test]
    fn sweep_orphaned_dirs_removes_empty_parents() {
        let conn = Connection::open_in_memory().unwrap();
        create_ast_schema(&conn).unwrap();

        let rel = "src/pkg/a.go";
        let file_id = ensure_file_id(&conn, rel).unwrap();
        let dir_id = ensure_dir_nodes(&conn, rel, 1).unwrap();
        let base = file_nid(file_id, 0);
        let name_id = intern_name(&conn, "a.go").unwrap();
        insert_node(
            &conn,
            base,
            Some(dir_nid(dir_id)),
            Some(name_id),
            None,
            1,
            0,
            0,
            1,
            "",
        )
        .unwrap();

        conn.execute("DELETE FROM nodes WHERE nid = ?1", [base])
            .unwrap();

        let removed = sweep_orphaned_dirs(&conn).unwrap();
        assert_eq!(removed, 2, "should remove src/pkg and src");

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "only the root dir row should remain");
    }

    // ---------------------------------------------------------------------
    // Schema-construction EFFECTS.
    //
    // Every `create_*` here returns `Result<()>`, so a test that only
    // `.unwrap()`s the call observes nothing: a body replaced with `Ok(())`
    // passes it. Each test below therefore starts from a BARE connection —
    // no sibling `create_*` that would have made the tables anyway — and
    // asserts the objects the function is responsible for actually landed.
    // ---------------------------------------------------------------------

    /// Whether `sqlite_master` holds an object of this type under this name.
    fn has_object(conn: &Connection, kind: &str, name: &str) -> bool {
        conn.query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = ?1 AND name = ?2",
            params![kind, name],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn create_ast_tables_creates_every_table_the_ast_pass_writes_to() {
        // Bare connection ON PURPOSE. The sibling `create_ast_schema` builds
        // the same five tables, so a test that called it first would pass
        // against a `create_ast_tables` that did nothing at all.
        let conn = Connection::open_in_memory().unwrap();
        for table in ["nodes", "_source", "node_content", "node_edge", "_ast"] {
            assert!(
                !has_object(&conn, "table", table),
                "precondition: {table} must not exist before the call",
            );
        }

        create_ast_tables(&conn).unwrap();
        assert!(has_object(&conn, "view", "node_child"));

        for table in ["nodes", "_source", "node_content", "node_edge", "_ast"] {
            assert!(
                has_object(&conn, "table", table),
                "{table} MUST exist after create_ast_tables",
            );
        }

        // Usable, not merely present: the bulk-load pass writes a source row
        // and an `_ast` row through exactly these tables.
        let file_id = ensure_file_id(&conn, "main.go").unwrap();
        insert_source(&conn, "main.go", "go", b"package main\n", file_id).unwrap();
        let kind = intern_kind(&conn, "go", "source_file").unwrap();
        insert_ast(&conn, file_nid(file_id, 0), kind, 0, 13, 0, 0, 1, 0, None).unwrap();

        // Idempotent — `cmd_parse` calls it once per invocation on a
        // possibly-existing arena.
        create_ast_tables(&conn).unwrap();
    }

    #[test]
    fn insert_source_ref_writes_a_path_row_with_no_inline_content() {
        let conn = Connection::open_in_memory().unwrap();
        create_ast_tables(&conn).unwrap();

        let seven = FileId::from_raw(7);
        insert_source_ref(&conn, "pkg/main.go", "go", "/repo/pkg/main.go", seven).unwrap();

        let (id, language, path, content, file_id): (
            String,
            String,
            Option<String>,
            Option<Vec<u8>>,
            i64,
        ) = conn
            .query_row(
                "SELECT id, language, path, content, file_id FROM _source",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(id, "pkg/main.go");
        assert_eq!(language, "go");
        assert_eq!(path.as_deref(), Some("/repo/pkg/main.go"));
        assert_eq!(
            content, None,
            "reference mode stores NO inline content — consumers read from disk",
        );
        assert_eq!(
            file_id, 7,
            "the interned file id is what `nid >> 24` joins against",
        );

        // INSERT OR REPLACE: re-registering the same id updates in place.
        insert_source_ref(&conn, "pkg/main.go", "go", "/elsewhere/main.go", seven).unwrap();
        let (n, path): (i64, Option<String>) = conn
            .query_row("SELECT COUNT(*), MAX(path) FROM _source", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(n, 1, "re-registration must replace, not duplicate");
        assert_eq!(path.as_deref(), Some("/elsewhere/main.go"));
    }

    #[test]
    fn create_ir_tables_creates_the_content_tables_on_a_bare_connection() {
        // The companion test above this one
        // (`create_ir_tables_builds_content_tables_and_fk_holds`) calls
        // `create_ast_schema` first, which ALSO creates the content tables —
        // so it cannot see the difference between this function working and
        // doing nothing. This one starts bare, which is the only way to
        // observe the effect.
        let conn = Connection::open_in_memory().unwrap();
        assert!(!has_object(&conn, "table", "node_content"));
        assert!(!has_object(&conn, "table", "node_edge"));
        assert!(!has_object(&conn, "view", "node_child"));

        create_ir_tables(&conn).unwrap();

        assert!(
            has_object(&conn, "table", "node_content"),
            "node_content MUST exist after create_ir_tables",
        );
        assert!(
            has_object(&conn, "table", "node_edge"),
            "node_edge MUST exist after create_ir_tables",
        );
        assert!(
            has_object(&conn, "view", "node_child"),
            "the node_child view MUST exist after create_ir_tables",
        );

        // Usable: a content row and an edge referencing it both insert, and
        // the view renders the edge by hash.
        insert_test_node_content(&conn, &[0xABu8; 32]);
        let id: i64 = conn
            .query_row(
                "SELECT content_id FROM node_content WHERE node_hash = ?1",
                params![&[0xABu8; 32][..]],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO node_edge (parent_id, ordinal, child_id, field) \
             VALUES (?1, 0, ?1, 'body')",
            params![id],
        )
        .unwrap();
        let (parent, child, field): (Vec<u8>, Vec<u8>, String) = conn
            .query_row(
                "SELECT parent_hash, child_hash, field FROM node_child",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (parent.as_slice(), child.as_slice()),
            (&[0xABu8; 32][..], &[0xABu8; 32][..])
        );
        assert_eq!(field, "body");

        create_ir_tables(&conn).unwrap(); // idempotent
    }

    #[test]
    fn create_post_load_indexes_skip_unused_creates_its_indexes_and_skips_idx_source_file() {
        let conn = Connection::open_in_memory().unwrap();
        create_ast_tables(&conn).unwrap();
        create_refs_tables(&conn).unwrap();

        // Tables only so far — the whole point of the post-load pass is that
        // none of these exist during the bulk insert.
        for index in [
            "idx_parent_kind_ord",
            "idx_refs_token",
            "idx_refs_node",
            "idx_refs_container",
        ] {
            assert!(
                !has_object(&conn, "index", index),
                "precondition: {index} must not exist before the post-load pass",
            );
        }
        assert!(!has_object(&conn, "view", "v_node_path"));

        create_post_load_indexes_skip_unused(&conn).unwrap();

        for index in [
            "idx_parent_kind_ord",
            "idx_refs_token",
            "idx_refs_node",
            "idx_refs_container",
        ] {
            assert!(
                has_object(&conn, "index", index),
                "{index} MUST exist after create_post_load_indexes_skip_unused",
            );
        }
        assert!(
            has_object(&conn, "view", "v_node_path"),
            "the display view lands post-COMMIT too",
        );

        // The "skip_unused" half of the contract (bead
        // `ley-line-open-cbbedf` Attack 3): `idx_source_file` is the partial
        // index ley-line never populates, and it must NOT be built here.
        assert!(
            !has_object(&conn, "index", "idx_source_file"),
            "idx_source_file is the index this variant exists to skip",
        );

        create_post_load_indexes_skip_unused(&conn).unwrap(); // idempotent
    }
}
