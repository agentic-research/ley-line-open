//! ADR-0040 D6 — `leyline rebuild` (bead `ley-line-open-f31efd`).
//!
//! The projection is derived state. Ring 0 is `source_blobs` plus the
//! manifest (`_tree`: relative path → mode and blob hash, and the
//! directories; ADR-0045 T1); every other table is
//! a function of ring 0 under one `parserId`, and `_meta.derived_from`
//! names which. `rebuild` reads ring 0 out of one arena and projects it into
//! a fresh one through the cold parse, reading nothing from disk.
//!
//! It refuses rather than guess:
//!
//! - an arena with no `derived_from` (parsed before D6) has no stated
//!   derivation to reproduce, and one whose `derived_from` is the retired
//!   v1 value (`storeRoot` first, before ADR-0047 M1) is refused by version;
//! - an arena whose `_tree` manifest no longer folds to its stamped
//!   `storeRoot` is not the store the stamp names;
//! - a stamped `parserId` other than this binary's (against the arena's own
//!   query overrides) is a different derivation. Rebuilding under it would
//!   produce an arena that is not a reproduction, so it is refused; reparse
//!   the source tree with this binary instead;
//! - a file whose bytes are missing from `source_blobs`, or do not hash to
//!   its `_tree.blob_hash`, fails the whole rebuild. A file that does not
//!   parse is rebuilt as the parse stores it: with a diagnostic.
//!
//! A whole-arena rebuild must land the stamped `storeRoot`; a rebuild of a
//! sub-manifest (`--path`, ADR-0040 F5) lands the `storeRoot` of that
//! subset.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::Connection;

use crate::source_write::Grant;
use crate::store_root::{DerivedFrom, Parser, ParserInputs, StoreRoot};
use leyline_core::Ref;

/// What a rebuild produced.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rebuilt {
    /// Files projected into the new arena.
    pub files: usize,
    /// The new arena's `derived_from`.
    pub derived_from: DerivedFrom,
}

/// Rebuild the files `grant` covers from `from`'s ring 0 into `into`, which
/// must hold no tables.
pub fn rebuild(from: &Connection, into: &Connection, grant: &Grant) -> Result<Rebuilt> {
    let stamp = DerivedFrom::read(from)?.context(
        "refusing to rebuild: the arena records no derived_from (it was parsed \
         before ADR-0040 D6); reparse it with this binary first",
    )?;
    let tree = crate::store_root::store_tree(from)?;
    // A store that accepted writes it has not projected yet (ADR-0050 W3) is
    // stamped with the tree before them, and this projects its own.
    let behind = crate::behind::is_behind(from)?;
    if !behind && Ref::<StoreRoot>::verified(stamp.store_root, &tree).is_none() {
        bail!(
            "refusing to rebuild: the arena's _tree manifest folds to storeRoot {}, \
             but derived_from names {}",
            tree.root(),
            stamp.store_root
        );
    }
    let trusted = crate::cmd_parse::trusted_query_hashes_from_env();
    let query_set = leyline_ts::query_engine::resolve_query_set(from, &trusted)?.query_set;
    let inputs = ParserInputs::current(&query_set);
    if Ref::<Parser>::verified(stamp.parser_id, &inputs).is_none() {
        bail!(
            "refusing to rebuild: the arena was derived under parserId {}, this binary \
             derives under {}; a rebuild here would not reproduce it. Reparse \
             the source tree with this binary instead.",
            stamp.parser_id,
            inputs.parser_ref()
        );
    }
    let source_root = leyline_ts::schema::get_meta(from, "source_root")?
        .context("refusing to rebuild: the arena records no source_root")?;
    // Ring 0 is the manifest (ADR-0045 T1): every file entry with its mode,
    // and, for the whole arena, every directory.
    let manifest = crate::tree::entries(from)?;
    if let Grant::Paths(paths) = grant {
        for path in paths {
            if !matches!(manifest.get(path), Some(crate::tree::Entry::File { .. })) {
                bail!("refusing to rebuild: no file '{path}' in the arena");
            }
        }
    }

    let mut files = BTreeMap::new();
    let mut edits = crate::cmd_parse::TreeEdits::default();
    for (path, entry) in &manifest {
        match entry {
            crate::tree::Entry::File { mode, blob } if grant.covers(path) => {
                // `blob_bytes` verifies the bytes against the blob hash.
                let bytes = crate::tree::blob_bytes(from, *blob)
                    .with_context(|| format!("refusing to rebuild '{path}'"))?
                    .with_context(|| {
                        format!("refusing to rebuild '{path}': the store holds no such blob {blob}")
                    })?;
                files.insert(path.clone(), bytes);
                edits.modes.insert(path.clone(), *mode);
            }
            crate::tree::Entry::Dir if *grant == Grant::Whole => {
                edits.mkdirs.insert(path.clone());
            }
            _ => {}
        }
    }

    let has_tables: bool = into.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table')",
        [],
        |r| r.get(0),
    )?;
    if has_tables {
        bail!("refusing to rebuild into a database that already holds tables");
    }
    copy_query_overrides(from, into)?;

    crate::cmd_parse::parse_tree_from_memory(into, Path::new(&source_root), &files, &edits)?;
    let derived_from = DerivedFrom::read(into)?
        .context("the rebuilt arena records no derived_from; the parse did not stamp it")?;
    if *grant == Grant::Whole && derived_from.store_root != tree.root() {
        bail!(
            "rebuild landed storeRoot {}, but the arena it was rebuilt from folds to {}",
            derived_from.store_root,
            tree.root()
        );
    }
    Ok(Rebuilt {
        files: files.len(),
        derived_from,
    })
}

/// The arena-resident query overrides are a `parserId` input: carry them,
/// verbatim, so the rebuild resolves the same query set.
fn copy_query_overrides(from: &Connection, into: &Connection) -> Result<()> {
    leyline_ts::schema::create_query_blob_tables(into)?;
    if !leyline_schema::table_exists(from, "_queries")? {
        return Ok(());
    }
    let mut blobs = from.prepare("SELECT blob_hash, blob_bytes FROM query_blobs")?;
    let blob_rows = blobs.query_map([], |r| {
        Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    for row in blob_rows {
        let (hash, bytes) = row?;
        into.execute(
            "INSERT INTO query_blobs (blob_hash, blob_bytes) VALUES (?1, ?2)",
            rusqlite::params![hash, bytes],
        )?;
    }
    let mut queries = from.prepare("SELECT lang, kind, blob_hash FROM _queries")?;
    let query_rows = queries.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Vec<u8>>(2)?,
        ))
    })?;
    for row in query_rows {
        let (lang, kind, hash) = row?;
        into.execute(
            "INSERT INTO _queries (lang, kind, blob_hash) VALUES (?1, ?2, ?3)",
            rusqlite::params![lang, kind, hash],
        )?;
    }
    Ok(())
}

/// `leyline rebuild <from> <into> [--path P]...`: rebuild into a new file.
pub fn cmd_rebuild(from: &Path, into: &Path, paths: Vec<String>) -> Result<()> {
    if into.exists() {
        bail!("refusing to rebuild: {} already exists", into.display());
    }
    let src = Connection::open_with_flags(from, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open {} read-only", from.display()))?;
    let dst = Connection::open(into).with_context(|| format!("open {}", into.display()))?;
    dst.pragma_update(None, "journal_mode", "DELETE")?;
    let grant = if paths.is_empty() {
        Grant::Whole
    } else {
        Grant::Paths(paths.into_iter().collect())
    };
    let rebuilt = rebuild(&src, &dst, &grant)?;
    println!(
        "{} files rebuilt -> {} storeRoot={} parserId={}",
        rebuilt.files,
        into.display(),
        rebuilt.derived_from.store_root,
        rebuilt.derived_from.parser_id
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_write::write;
    use std::collections::{BTreeSet, HashMap};
    use std::path::PathBuf;
    use tempfile::TempDir;

    const A: &str = "package a\n\nfunc A() int { return 1 }\n";
    const A2: &str = "package a\n\nfunc A() int { return 2 }\n\nfunc B(x int) int { return x }\n";
    const B: &str = "package b\n\nfunc C() string { return \"c\" }\n";
    const R: &str = "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n";

    /// A cold-parsed, file-backed arena over `files`.
    struct Arena {
        src: TempDir,
        dir: TempDir,
        db: PathBuf,
        conn: Connection,
    }

    fn arena(files: &[(&str, &str)]) -> Arena {
        let src = tempfile::tempdir().unwrap();
        for (rel, text) in files {
            let p = src.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("live.db");
        let conn = Connection::open(&db).unwrap();
        crate::cmd_parse::parse_into_conn(&conn, src.path(), None, None).unwrap();
        Arena { src, dir, db, conn }
    }

    const FILES: &[(&str, &str)] = &[("a.go", A), ("sub/b.go", B), ("sub/deep/r.rs", R)];

    /// The rows of an arena, canonicalised as ADR-0040 D6 declares: interned
    /// ids (`file_id`, nids, `name_id`, `kind_id`) rendered as what they name;
    /// `nodes.mtime`, `_tree.mtime`/`size`, `_meta.parse_time`,
    /// `_meta.source_root` and the absolute `_source.path` dropped; `_lsp*`
    /// excluded; content-addressed
    /// stores restricted to what the projection reaches, since a write
    /// leaves the replaced bytes and subtrees behind without changing what
    /// the arena projects.
    struct Logical {
        files: HashMap<i64, String>,
        dirs: HashMap<i64, String>,
        names: HashMap<i64, String>,
        kinds: HashMap<i64, String>,
        /// `content_id → node_hash`: content ids are arena-local
        /// (projection-v9), so a row compares by the hash an id names.
        content: HashMap<i64, Vec<u8>>,
    }

    /// One rendered row: its table, the file it belongs to (if any), and
    /// its canonical text.
    type Row = (String, Option<String>, String);

    impl Logical {
        fn new(conn: &Connection) -> Self {
            let map = |sql: &str| -> HashMap<i64, String> {
                let mut stmt = conn.prepare(sql).unwrap();
                stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            };
            let names = map("SELECT name_id, text FROM names");
            let mut dirs = HashMap::new();
            let raw: HashMap<i64, (Option<i64>, i64)> = {
                let mut stmt = conn
                    .prepare("SELECT dir_id, parent_dir_id, name_id FROM dirs")
                    .unwrap();
                stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            };
            for &id in raw.keys() {
                let mut parts = Vec::new();
                let mut cur = Some(id);
                while let Some(d) = cur {
                    let (parent, name) = raw[&d];
                    if parent.is_some() {
                        parts.push(names[&name].clone());
                    }
                    cur = parent;
                }
                parts.reverse();
                dirs.insert(id, parts.join("/"));
            }
            Self {
                files: map("SELECT file_id, id FROM _source"),
                dirs,
                names,
                kinds: map("SELECT kind_id, lang || ':' || raw_kind FROM kinds"),
                content: {
                    let mut stmt = conn
                        .prepare("SELECT content_id, node_hash FROM node_content")
                        .unwrap();
                    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                        .unwrap()
                        .collect::<rusqlite::Result<_>>()
                        .unwrap()
                },
            }
        }

        fn nid(&self, n: i64) -> (Option<String>, String) {
            if n < 0 {
                return (None, format!("dir:{}", self.dirs[&-n]));
            }
            let fid = n >> 24;
            let ord = n - leyline_schema::file_nid(leyline_schema::FileId::from_raw(fid), 0).get();
            let rel = self.files[&fid].clone();
            (Some(rel.clone()), format!("{rel}#{ord}"))
        }

        fn rows(&self, conn: &Connection) -> Vec<Row> {
            let reach = reachable_hashes(conn, OCCURRENCES, i64::MIN, i64::MAX);
            let named = |col: &str, table: &str| -> BTreeSet<Vec<u8>> {
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT {col} FROM {table} WHERE {col} IS NOT NULL"
                    ))
                    .unwrap();
                stmt.query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            };
            let source_hashes = named("content_hash", "_source");
            let tables: Vec<String> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT name FROM sqlite_master WHERE type = 'table' \
                         AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '\\_lsp%' ESCAPE '\\' \
                         AND name NOT IN ('names', 'kinds', 'dirs', 'files') ORDER BY name",
                    )
                    .unwrap();
                stmt.query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            };
            let mut out = Vec::new();
            for table in tables {
                let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
                let cols: Vec<String> = stmt.column_names().map(str::to_string).collect();
                let mut q = stmt.query([]).unwrap();
                'row: while let Some(r) = q.next().unwrap() {
                    let mut file = None;
                    let mut text = Vec::new();
                    for (i, col) in cols.iter().enumerate() {
                        let v: rusqlite::types::Value = r.get(i).unwrap();
                        use rusqlite::types::Value as V;
                        let keyed = |set: &BTreeSet<Vec<u8>>| match &v {
                            V::Blob(b) => set.contains(b),
                            _ => false,
                        };
                        match (table.as_str(), col.as_str()) {
                            // `_tree.mtime`/`size` are the walk's stat
                            // cache, not identity (ADR-0045 T1).
                            ("nodes", "mtime")
                            | ("_source", "path")
                            | ("_tree", "mtime")
                            | ("_tree", "size") => continue,
                            ("_meta", "key") if matches!(&v, V::Text(k) if k == "parse_time" || k == "source_root") =>
                            {
                                continue 'row;
                            }
                            ("source_blobs", "blob_hash") if !keyed(&source_hashes) => {
                                continue 'row;
                            }
                            ("node_content", "node_hash") if !keyed(&reach) => {
                                continue 'row;
                            }
                            // Arena-local handle, not content (projection-v9).
                            ("node_content", "content_id") => continue,
                            ("node_edge", "parent_id")
                                if !matches!(&v, V::Integer(n)
                                    if self.content.get(n).is_some_and(|h| reach.contains(h))) =>
                            {
                                continue 'row;
                            }
                            _ => {}
                        }
                        let rendered = match (col.as_str(), &v) {
                            (_, V::Null) => "∅".to_string(),
                            ("nid" | "parent_nid" | "container_nid", V::Integer(n)) => {
                                let (f, s) = self.nid(*n);
                                file = file.or(f);
                                s
                            }
                            ("file_id", V::Integer(n)) => {
                                let rel = self.files[n].clone();
                                file = file.or(Some(rel.clone()));
                                rel
                            }
                            ("name_id", V::Integer(n)) => self.names[n].clone(),
                            ("kind_id", V::Integer(n)) => self.kinds[n].clone(),
                            // `content_id` on `_ast`/`node_refs`/`node_defs`
                            // (projection-v10); `node_content`'s own is
                            // skipped above.
                            ("parent_id" | "child_id" | "content_id", V::Integer(n)) => {
                                hex::encode(&self.content[n])
                            }
                            (_, V::Integer(n)) => n.to_string(),
                            (_, V::Real(x)) => x.to_string(),
                            (_, V::Text(s)) => format!("{s:?}"),
                            (_, V::Blob(b)) => hex::encode(b),
                        };
                        text.push(format!("{col}={rendered}"));
                    }
                    out.push((table.clone(), file, text.join(" ")));
                }
            }
            out.sort();
            out
        }
    }

    /// The `node_hash`es the rows `roots_sql` selects reach: those hashes
    /// and everything below them in `node_child`.
    fn reachable_hashes(
        conn: &Connection,
        roots_sql: &[&str],
        lo: i64,
        hi: i64,
    ) -> BTreeSet<Vec<u8>> {
        let mut children: HashMap<Vec<u8>, Vec<Vec<u8>>> = HashMap::new();
        let mut stmt = conn
            .prepare("SELECT parent_hash, child_hash FROM node_child")
            .unwrap();
        for row in stmt
            .query_map([], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .unwrap()
        {
            let (p, c) = row.unwrap();
            children.entry(p).or_default().push(c);
        }
        let mut stack: Vec<Vec<u8>> = Vec::new();
        for table in roots_sql {
            let mut s = conn
                .prepare(&format!(
                    "SELECT node_hash FROM {table} WHERE node_hash IS NOT NULL \
                     AND nid BETWEEN ?1 AND ?2"
                ))
                .unwrap();
            stack.extend(
                s.query_map([lo, hi], |r| r.get(0))
                    .unwrap()
                    .map(Result::unwrap),
            );
        }
        let mut seen = BTreeSet::new();
        while let Some(h) = stack.pop() {
            if seen.insert(h.clone())
                && let Some(cs) = children.get(&h)
            {
                stack.extend(cs.iter().cloned());
            }
        }
        seen
    }

    /// The occurrence tables, read through their projection-v10 `*_hash`
    /// views so the walk starts from hashes, not arena-local ids.
    const OCCURRENCES: &[&str] = &["v_ast_hash", "v_node_refs_hash", "v_node_defs_hash"];

    fn logical(conn: &Connection) -> Vec<Row> {
        Logical::new(conn).rows(conn)
    }

    /// Assert two row sets agree, naming only the rows that differ.
    fn assert_same_rows(rebuilt: &[Row], original: &[Row]) {
        let only = |x: &[Row], y: &[Row]| -> Vec<String> {
            x.iter()
                .filter(|r| !y.contains(r))
                .map(|(t, _, s)| format!("{t}: {s}"))
                .collect()
        };
        let (extra, missing) = (only(rebuilt, original), only(original, rebuilt));
        assert!(
            extra.is_empty() && missing.is_empty() && rebuilt.len() == original.len(),
            "only in the rebuild: {extra:#?}\nonly in the original: {missing:#?}"
        );
    }

    /// The rows one file contributes: every row a nid or `file_id` places in
    /// it, and the `node_content` / `node_child` rows its occurrences reach.
    fn file_image(conn: &Connection, rel: &str) -> Vec<String> {
        let rows = logical(conn);
        let fid: leyline_schema::FileId = conn
            .query_row("SELECT file_id FROM _source WHERE id = ?1", [rel], |r| {
                r.get(0)
            })
            .unwrap();
        let (lo, hi) = leyline_schema::file_nid_range(fid);
        let hashes: BTreeSet<String> = reachable_hashes(conn, OCCURRENCES, lo.get(), hi.get())
            .into_iter()
            .map(hex::encode)
            .collect();
        rows.into_iter()
            .filter(|(table, file, text)| {
                file.as_deref() == Some(rel)
                    || (table == "node_content"
                        && hashes
                            .iter()
                            .any(|h| text.starts_with(&format!("node_hash={h} "))))
                    || (table == "node_edge"
                        && hashes
                            .iter()
                            .any(|h| text.starts_with(&format!("parent_id={h} "))))
            })
            .map(|(table, _, text)| format!("{table}: {text}"))
            .collect()
    }

    fn rebuilt(from: &Connection, grant: &Grant) -> (Connection, Rebuilt) {
        let into = Connection::open_in_memory().unwrap();
        let r = rebuild(from, &into, grant).unwrap();
        (into, r)
    }

    /// F3, the cold-parse half: a rebuild reproduces the logical row set.
    #[test]
    fn a_rebuild_reproduces_a_cold_parsed_arena() {
        let a = arena(FILES);
        let (into, r) = rebuilt(&a.conn, &Grant::Whole);
        assert_eq!(r.files, 3);
        assert_same_rows(&logical(&into), &logical(&a.conn));
        assert_eq!(
            DerivedFrom::read(&into).unwrap(),
            DerivedFrom::read(&a.conn).unwrap()
        );
    }

    /// F3 in its stated form: cold parse, writes through D3, rebuild into a
    /// fresh arena; the logical row sets, `storeRoot` and `derived_from`
    /// agree.
    #[test]
    fn a_rebuild_after_writes_reproduces_the_written_arena() {
        let a = arena(FILES);
        write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        let w = write(
            &a.conn,
            &Grant::Whole,
            "sub/b.go",
            b"package b\n\nfunc D() bool { return true }\n".to_vec(),
        )
        .unwrap();
        let (into, r) = rebuilt(&a.conn, &Grant::Whole);
        assert_eq!(r.derived_from.store_root, w.store_root);
        assert_same_rows(&logical(&into), &logical(&a.conn));
        assert_eq!(
            DerivedFrom::read(&into).unwrap(),
            DerivedFrom::read(&a.conn).unwrap()
        );
    }

    /// `node_content` is a function of `node_hash` (ADR-0047 D-iii, bead
    /// `ley-line-open-b5d354`). The Go and Rust files share the anonymous
    /// `"` leaf, so one `node_content` row serves both languages, and the Go
    /// file is parsed first. A write removes the Go file's only string; the
    /// row the written arena holds for the leaf must equal the row a cold
    /// parse of the written tree holds, every column but the arena-local
    /// `content_id`, and the Rust occurrence still reads its own language and
    /// grammar kind through `_ast.kind_id → kinds`. Before projection-v12 the
    /// row kept `lang = 'go'` and the cold parse said `rust`.
    #[test]
    fn a_write_leaves_no_stale_language_on_a_shared_node() {
        let a = arena(FILES);
        let quote: Vec<u8> = a
            .conn
            .query_row(
                "SELECT node_hash FROM node_content WHERE node_tag = 0 AND token = '\"'",
                [],
                |r| r.get(0),
            )
            .expect("both files hold the `\"` leaf");
        write(
            &a.conn,
            &Grant::Whole,
            "sub/b.go",
            b"package b\n\nfunc C() int { return 3 }\n".to_vec(),
        )
        .unwrap();
        let cold = arena(&[
            ("a.go", A),
            ("sub/b.go", "package b\n\nfunc C() int { return 3 }\n"),
            ("sub/deep/r.rs", R),
        ]);
        let row = |conn: &Connection| -> Vec<String> {
            let mut stmt = conn
                .prepare("SELECT * FROM node_content WHERE node_hash = ?1")
                .unwrap();
            let cols: Vec<String> = stmt.column_names().map(str::to_string).collect();
            stmt.query_row([&quote], |r| {
                Ok(cols
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.as_str() != "content_id")
                    .map(|(i, c)| {
                        format!("{c}={:?}", r.get::<_, rusqlite::types::Value>(i).unwrap())
                    })
                    .collect())
            })
            .unwrap()
        };
        assert_eq!(row(&a.conn), row(&cold.conn));
        // The language and grammar kind are occurrence facts: the one
        // remaining occurrence of a string in the written arena is Rust's.
        let langs: Vec<(String, String)> = a
            .conn
            .prepare(
                "SELECT DISTINCT k.lang, k.raw_kind FROM _ast a JOIN kinds k ON k.kind_id = a.kind_id \
                 WHERE k.raw_kind IN ('interpreted_string_literal', 'string_literal')",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            langs,
            vec![("rust".to_string(), "string_literal".to_string())]
        );
    }

    /// F3 over injected occurrences (bead `ley-line-open-cc5c55`): a Go file
    /// with SQL in a string has def and ref rows whose `kind_id` names
    /// `sql:*` kinds and no `_ast` row; a rebuild after a write reproduces
    /// them, `kind_id` rendered as what it names.
    #[test]
    fn a_rebuild_reproduces_injected_occurrence_kinds() {
        const Q: &str = "package q\n\nimport \"database/sql\"\n\n\
            func setup(db *sql.DB) {\n\tdb.Exec(`CREATE TABLE users (id INTEGER)`)\n}\n";
        const Q2: &str = "package q\n\nimport \"database/sql\"\n\n\
            func setup(db *sql.DB) {\n\tdb.Exec(`CREATE TABLE teams (id INTEGER)`)\n}\n";
        let a = arena(&[("q.go", Q), ("sub/deep/r.rs", R)]);
        write(&a.conn, &Grant::Whole, "q.go", Q2.as_bytes().to_vec()).unwrap();
        let injected: i64 = a
            .conn
            .query_row(
                "SELECT count(*) FROM node_defs d JOIN kinds k ON k.kind_id = d.kind_id \
                 WHERE k.lang = 'sql' AND d.token = 'teams'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            injected, 1,
            "the written file's injected def carries its kind"
        );
        let (into, _) = rebuilt(&a.conn, &Grant::Whole);
        assert_same_rows(&logical(&into), &logical(&a.conn));
    }

    /// F3 over comment occurrences (bead `ley-line-open-aa1634`): files with
    /// line, block and doc comments rebuild to the same rows, the comment
    /// `_ast`/`nodes` rows and their leaf `node_content` rows included, after
    /// a write that changes only a comment.
    #[test]
    fn a_rebuild_reproduces_comment_occurrences() {
        const G: &str = "// Package c.\npackage c\n\n/* block */\n\n// F is documented.\n\
            func F() int {\n\t// inside\n\treturn 1 /* trailing */\n}\n";
        const RS: &str = "//! Crate doc.\n\n/// Outer doc.\nfn f() {\n    // line\n}\n\n/** Block. */\nstruct S;\n";
        let a = arena(&[("c.go", G), ("sub/deep/r.rs", RS)]);
        write(
            &a.conn,
            &Grant::Whole,
            "c.go",
            G.replace("// F is documented.", "// F, reworded.")
                .into_bytes(),
        )
        .unwrap();
        let rows = logical(&a.conn);
        for text in [
            "// F, reworded.",
            "/// Outer doc.\n",
            "/** Block. */",
            "// inside",
        ] {
            assert!(
                rows.iter()
                    .any(|(t, _, s)| t == "node_content" && s.contains(&format!("{text:?}"))),
                "the arena holds the comment leaf {text:?}"
            );
        }
        let (into, _) = rebuilt(&a.conn, &Grant::Whole);
        assert_same_rows(&logical(&into), &rows);
    }

    /// F5: a sub-manifest rebuilt on its own produces the same file-local
    /// row images the full arena holds, compared modulo `file_id`.
    #[test]
    fn a_sub_manifest_rebuild_matches_the_full_arenas_files() {
        let a = arena(FILES);
        let sub = Grant::Paths(["sub/deep/r.rs".to_string()].into());
        let (into, r) = rebuilt(&a.conn, &sub);
        assert_eq!(r.files, 1);
        let only: Vec<String> = into
            .prepare("SELECT id FROM _source")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(only, vec!["sub/deep/r.rs".to_string()]);
        let image = file_image(&into, "sub/deep/r.rs");
        assert!(image.iter().any(|row| row.starts_with("_ast: ")));
        assert_eq!(image, file_image(&a.conn, "sub/deep/r.rs"));
        // The subset's own tree root, not the whole arena's.
        assert_ne!(
            r.derived_from.store_root,
            DerivedFrom::read(&a.conn).unwrap().unwrap().store_root
        );
        assert_eq!(
            r.derived_from.store_root,
            crate::store_root::store_root(&into).unwrap()
        );
    }

    /// Every parse stamps `derived_from`, and it names what the head names.
    #[test]
    fn derived_from_matches_the_head() {
        let a = arena(FILES);
        let stamp = DerivedFrom::read(&a.conn).unwrap().unwrap();
        assert_eq!(
            stamp.projection_schema_version,
            crate::daemon::version::PROJECTION_SCHEMA_VERSION
        );
        match crate::store_root::verify(&a.db).unwrap() {
            crate::store_root::Verification::Valid {
                store_root,
                parser_id,
                ..
            } => {
                assert_eq!(stamp.store_root, store_root);
                assert_eq!(stamp.parser_id, parser_id);
            }
            other => panic!("head does not verify: {other:?}"),
        }
        // A write restamps it with the tree the head now names.
        let w = write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        assert_eq!(
            DerivedFrom::read(&a.conn).unwrap().unwrap().store_root,
            w.store_root
        );
        assert_ne!(w.store_root, stamp.store_root);
    }

    #[test]
    fn derived_from_round_trips_and_rejects_malformed_values() {
        let d = DerivedFrom {
            store_root: leyline_core::Hash::from_bytes([7; 32]),
            parser_id: leyline_core::Hash::from_bytes([9; 32]),
            projection_schema_version: "projection-v6".into(),
        };
        assert_eq!(DerivedFrom::from_meta(&d.to_meta()).unwrap(), d);
        let hex7 = "07".repeat(32);
        for bad in [
            String::new(),
            format!("v2 {hex7} {hex7}"),
            format!("v2 {hex7} {hex7} v extra"),
            format!("v2 {} {hex7} v", "07".repeat(31)),
            format!("v2 {hex7} zz{} v", "07".repeat(31)),
            // The retired v1 value: three fields, treeRoot first.
            format!("{hex7} {hex7} v"),
            format!("v1 {hex7} {hex7} v"),
        ] {
            assert!(DerivedFrom::from_meta(&bad).is_err(), "accepted {bad:?}");
        }
    }

    /// ADR-0047 M1: an arena stamped with the retired v1 `derived_from`
    /// (parser-qualified `treeRoot` first) is refused by version, never read
    /// as a v2 stamp.
    #[test]
    fn an_arena_with_a_v1_derived_from_is_refused() {
        let a = arena(FILES);
        let stamp = DerivedFrom::read(&a.conn).unwrap().unwrap();
        let v1 = format!("{} {} projection-v10", stamp.store_root, stamp.parser_id);
        leyline_ts::schema::set_meta(&a.conn, "derived_from", &v1).unwrap();
        let into = Connection::open_in_memory().unwrap();
        let err = rebuild(&a.conn, &into, &Grant::Whole).unwrap_err();
        assert!(format!("{err:#}").contains("retired v1"), "{err:#}");
    }

    /// ADR-0045: ring 0 carries directories. A whole rebuild reproduces an
    /// empty directory (and so the stamped `storeRoot`); a rebuild of named
    /// files carries only the directories above them.
    #[test]
    fn a_rebuild_carries_empty_directories_for_the_whole_tree_only() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.go"), A).unwrap();
        std::fs::create_dir_all(src.path().join("empty")).unwrap();
        let from = Connection::open_in_memory().unwrap();
        crate::cmd_parse::parse_into_conn(&from, src.path(), None, None).unwrap();

        let whole = Connection::open_in_memory().unwrap();
        rebuild(&from, &whole, &Grant::Whole).unwrap();
        assert_eq!(
            crate::tree::entry(&whole, "empty").unwrap(),
            Some(crate::tree::Entry::Dir)
        );
        let some = Connection::open_in_memory().unwrap();
        rebuild(
            &from,
            &some,
            &Grant::Paths(BTreeSet::from(["a.go".to_string()])),
        )
        .unwrap();
        assert_eq!(crate::tree::entry(&some, "empty").unwrap(), None);
    }

    #[test]
    fn a_missing_blob_fails_the_rebuild() {
        let a = arena(FILES);
        a.conn
            .execute(
                "DELETE FROM source_blobs WHERE blob_hash = \
                 (SELECT content_hash FROM _source WHERE id = 'sub/b.go')",
                [],
            )
            .unwrap();
        let into = Connection::open_in_memory().unwrap();
        let err = rebuild(&a.conn, &into, &Grant::Whole).unwrap_err();
        assert!(format!("{err:#}").contains("sub/b.go"), "{err:#}");
        assert!(format!("{err:#}").contains("no such blob"), "{err:#}");
    }

    #[test]
    fn bytes_that_do_not_match_their_hash_fail_the_rebuild() {
        let a = arena(FILES);
        a.conn
            .execute(
                "UPDATE source_blobs SET blob_bytes = X'00' WHERE blob_hash = \
                 (SELECT content_hash FROM _source WHERE id = 'a.go')",
                [],
            )
            .unwrap();
        let into = Connection::open_in_memory().unwrap();
        let err = rebuild(&a.conn, &into, &Grant::Whole).unwrap_err();
        assert!(
            format!("{err:#}").contains("stored bytes hash to"),
            "{err:#}"
        );
    }

    #[test]
    fn an_arena_without_derived_from_is_refused() {
        let a = arena(FILES);
        a.conn
            .execute("DELETE FROM _meta WHERE key = 'derived_from'", [])
            .unwrap();
        let into = Connection::open_in_memory().unwrap();
        let err = rebuild(&a.conn, &into, &Grant::Whole).unwrap_err();
        assert!(
            format!("{err:#}").contains("records no derived_from"),
            "{err:#}"
        );
    }

    /// A different `parserId` is a different derivation: refused, not
    /// rebuilt under this binary's.
    #[test]
    fn a_foreign_parser_id_is_refused() {
        let a = arena(FILES);
        let mut stamp = DerivedFrom::read(&a.conn).unwrap().unwrap();
        stamp.parser_id = leyline_core::Hash::from_bytes([1; 32]);
        leyline_ts::schema::set_meta(&a.conn, "derived_from", &stamp.to_meta()).unwrap();
        let into = Connection::open_in_memory().unwrap();
        let err = rebuild(&a.conn, &into, &Grant::Whole).unwrap_err();
        assert!(
            format!("{err:#}").contains("derived under parserId"),
            "{err:#}"
        );
    }

    /// A `_source` set that no longer folds to the stamped `storeRoot` is not
    /// the tree the stamp names.
    #[test]
    fn a_source_set_that_disagrees_with_its_stamp_is_refused() {
        let a = arena(FILES);
        let mut stamp = DerivedFrom::read(&a.conn).unwrap().unwrap();
        stamp.store_root = leyline_core::Hash::from_bytes([2; 32]);
        leyline_ts::schema::set_meta(&a.conn, "derived_from", &stamp.to_meta()).unwrap();
        let into = Connection::open_in_memory().unwrap();
        let err = rebuild(&a.conn, &into, &Grant::Whole).unwrap_err();
        assert!(format!("{err:#}").contains("folds to storeRoot"), "{err:#}");
    }

    #[test]
    fn an_unknown_path_and_a_non_empty_target_are_refused() {
        let a = arena(FILES);
        let into = Connection::open_in_memory().unwrap();
        let err = rebuild(
            &a.conn,
            &into,
            &Grant::Paths(["nope.go".to_string()].into()),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("no file 'nope.go'"), "{err:#}");

        into.execute_batch("CREATE TABLE t(x)").unwrap();
        let err = rebuild(&a.conn, &into, &Grant::Whole).unwrap_err();
        assert!(
            format!("{err:#}").contains("already holds tables"),
            "{err:#}"
        );
    }

    /// The rebuild reads nothing from disk: with the source tree deleted it
    /// still reproduces the arena.
    #[test]
    fn a_rebuild_needs_no_source_tree() {
        let a = arena(FILES);
        let expected = logical(&a.conn);
        std::fs::remove_dir_all(a.src.path()).unwrap();
        let (into, _) = rebuilt(&a.conn, &Grant::Whole);
        assert_same_rows(&logical(&into), &expected);
    }

    /// Arena-resident query overrides are a `parserId` input; the rebuild
    /// carries them.
    #[test]
    fn query_overrides_are_carried_into_the_rebuild() {
        let a = arena(FILES);
        a.conn
            .execute_batch(
                "INSERT INTO query_blobs (blob_hash, blob_bytes) VALUES (X'AB', X'CD'); \
                 INSERT INTO _queries (lang, kind, blob_hash) VALUES ('go', 'other', X'AB');",
            )
            .unwrap();
        let (into, _) = rebuilt(&a.conn, &Grant::Whole);
        let row: (String, String, Vec<u8>, Vec<u8>) = into
            .query_row(
                "SELECT q.lang, q.kind, q.blob_hash, b.blob_bytes FROM _queries q \
                   JOIN query_blobs b USING (blob_hash)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(row, ("go".into(), "other".into(), vec![0xAB], vec![0xCD]));
    }

    #[test]
    fn cmd_rebuild_writes_a_new_file_and_refuses_an_existing_one() {
        let a = arena(FILES);
        drop(a.conn);
        let out = a.dir.path().join("rebuilt.db");
        cmd_rebuild(&a.db, &out, vec!["a.go".into()]).unwrap();
        let conn = Connection::open(&out).unwrap();
        let ids: Vec<String> = conn
            .prepare("SELECT id FROM _source")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(ids, vec!["a.go".to_string()]);
        // The rebuilt arena carries its own head, and it verifies.
        assert!(matches!(
            crate::store_root::verify(&out).unwrap(),
            crate::store_root::Verification::Valid { .. }
        ));
        let err = cmd_rebuild(&a.db, &out, Vec::new()).unwrap_err();
        assert!(format!("{err:#}").contains("already exists"), "{err:#}");
    }
}
