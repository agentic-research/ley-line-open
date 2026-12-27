//! ADR-0050 W1: `storeRoot` after a write, folding only the directories the
//! write changed.
//!
//! [`super::store_root`] reads every `_tree` row and folds every directory,
//! so it costs what the repository costs. This keeps each directory node's
//! address between passes and folds again only the nodes above a changed
//! entry. The construction is the same one (`leyline/store-tree/v1`), and so
//! is every address.
//!
//! The addresses live in an in-memory database attached to the connection
//! that writes:
//!
//! - they are written in the pass's transaction, so a rollback restores the
//!   addresses of the tree it restores;
//! - they commit with it. SQLite commits the databases of a transaction one
//!   after another, and only one with a file can fail after the main one has
//!   landed. Temporary tables have a file once they outgrow the page cache,
//!   which would leave the new tree beside the old addresses and report a
//!   durable write as failed;
//! - temporary triggers on `_tree` record every path a statement on this
//!   connection changes, whatever code ran it;
//! - `PRAGMA data_version` moves when another connection commits, and the
//!   addresses are then dropped;
//! - they are not in the database file, so no reader, snapshot or published
//!   arena has them, and they end with the connection.
//!
//! `leyline verify-head` and a whole-tree pass use the full fold, which
//! shares no state with this one.

use anyhow::{Context, Result};
use leyline_core::{Entry, Hash};
use rusqlite::{Connection, OptionalExtension};

use super::{components, push_child, store_tree_spec};
use crate::tree;

const ATTACH: &str = "ATTACH ':memory:' AS _leyline_kept";

/// A trigger cannot name the database of the table it writes, so the names
/// here are unique across the connection's. `_changed` may repeat a path: a
/// unique one would turn an upsert of `_tree` into a constraint error, since
/// a trigger takes the conflict policy of the statement that fired it.
const CREATE: &str = "\
CREATE TABLE _leyline_kept._leyline_store_node (
    path    TEXT PRIMARY KEY,
    address BLOB NOT NULL
) WITHOUT ROWID;
CREATE TABLE _leyline_kept._leyline_store_changed (path TEXT NOT NULL);
CREATE TABLE _leyline_kept._leyline_store_version (data_version INTEGER NOT NULL);
CREATE TEMP TRIGGER _leyline_store_insert AFTER INSERT ON main._tree BEGIN
    INSERT INTO _leyline_store_changed (path) VALUES (NEW.path);
END;
CREATE TEMP TRIGGER _leyline_store_update AFTER UPDATE ON main._tree BEGIN
    INSERT INTO _leyline_store_changed (path) VALUES (OLD.path), (NEW.path);
END;
CREATE TEMP TRIGGER _leyline_store_delete AFTER DELETE ON main._tree BEGIN
    INSERT INTO _leyline_store_changed (path) VALUES (OLD.path);
END;";

const DROP: &str = "\
DROP TRIGGER IF EXISTS temp._leyline_store_insert;
DROP TRIGGER IF EXISTS temp._leyline_store_update;
DROP TRIGGER IF EXISTS temp._leyline_store_delete;
DROP TABLE IF EXISTS _leyline_kept._leyline_store_node;
DROP TABLE IF EXISTS _leyline_kept._leyline_store_changed;
DROP TABLE IF EXISTS _leyline_kept._leyline_store_version;";

/// How many triggers [`CREATE`] makes. `DROP TABLE _tree` takes them with
/// it, and addresses nothing tracks are not used.
const TRIGGERS: i64 = 3;

/// Drop the kept addresses. A whole-tree pass calls it before it writes, so
/// its rows are not recorded one by one; the next [`store_root_cached`]
/// folds every directory once.
pub fn forget_nodes(conn: &Connection) -> Result<()> {
    if !attached(conn)? {
        return Ok(());
    }
    conn.execute_batch(DROP)
        .context("drop the kept directory addresses")
}

/// [`super::store_root`], from the addresses kept by the last call on this
/// connection. Reads the direct entries of each directory above a path
/// changed since, and nothing else. `conn` must be in the transaction that
/// made the changes, so what it reads and what it keeps are one state.
pub fn store_root_cached(conn: &Connection) -> Result<Hash> {
    let version: i64 = conn.pragma_query_value(None, "data_version", |r| r.get(0))?;
    if !current(conn, version)? {
        forget_nodes(conn)?;
        if !attached(conn)? {
            conn.execute_batch(ATTACH)
                .context("attach the database of kept directory addresses")?;
        }
        conn.execute_batch(CREATE)
            .context("create the kept directory addresses")?;
        conn.execute(
            "INSERT INTO _leyline_store_version (data_version) VALUES (?1)",
            [version],
        )?;
    }
    drop_changed(conn)?;
    fold(conn)
}

/// Whether the kept addresses' database is attached. A rollback leaves it so.
fn attached(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_database_list WHERE name = '_leyline_kept')",
        [],
        |r| r.get(0),
    )?)
}

/// Whether the kept addresses, with the recorded changes, describe `_tree`.
/// The triggers are made and dropped with the tables, so three of them mean
/// the tables are there too.
fn current(conn: &Connection, version: i64) -> Result<bool> {
    let triggers: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_temp_master \
          WHERE type = 'trigger' AND name IN \
                ('_leyline_store_insert', '_leyline_store_update', '_leyline_store_delete')",
        [],
        |r| r.get(0),
    )?;
    if triggers != TRIGGERS {
        return Ok(false);
    }
    let kept: Option<i64> = conn
        .query_row("SELECT data_version FROM _leyline_store_version", [], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(kept == Some(version))
}

/// Forget the address of every directory at or above a changed path.
fn drop_changed(conn: &Connection) -> Result<()> {
    let changed: Vec<String> = conn
        .prepare_cached("SELECT path FROM _leyline_store_changed")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut drop_node = conn.prepare_cached("DELETE FROM _leyline_store_node WHERE path = ?1")?;
    for path in &changed {
        for dir in tree::parents(path).chain(["", path]) {
            drop_node.execute([dir])?;
        }
    }
    conn.execute("DELETE FROM _leyline_store_changed", [])?;
    Ok(())
}

fn kept(conn: &Connection, dir: &str) -> Result<Option<Hash>> {
    Ok(conn
        .prepare_cached("SELECT address FROM _leyline_store_node WHERE path = ?1")?
        .query_row([dir], |r| r.get::<_, [u8; 32]>(0))
        .optional()?
        .map(Hash::from_bytes))
}

/// The root's address, folding each directory that has none kept, children
/// before parents. An explicit stack, as [`super::StoreTree::root`] has, so
/// a deep path cannot exhaust the thread's.
fn fold(conn: &Connection) -> Result<Hash> {
    struct Frame {
        dir: String,
        children: std::vec::IntoIter<(String, tree::Entry)>,
        entries: Vec<Entry>,
        /// The child directory this frame is waiting on.
        pending: Option<String>,
    }
    let open = |dir: String| -> Result<Frame> {
        let children = tree::children(conn, &dir)?;
        Ok(Frame {
            entries: Vec::with_capacity(2 * children.len()),
            children: children.into_iter(),
            dir,
            pending: None,
        })
    };
    if let Some(root) = kept(conn, "")? {
        return Ok(root);
    }
    let spec = store_tree_spec();
    let mut stack = vec![open(String::new())?];
    loop {
        let top = stack
            .last_mut()
            .expect("the stack holds the root until it returns");
        match top.children.next() {
            Some((name, entry)) => {
                let path = if top.dir.is_empty() {
                    name.clone()
                } else {
                    format!("{}/{name}", top.dir)
                };
                // As the full fold, refuse a path that is not plain.
                components(&path)?;
                let child = match entry {
                    tree::Entry::File { blob, .. } => Some(blob),
                    tree::Entry::Dir => kept(conn, &path)?,
                };
                match child {
                    Some(child) => push_child(&mut top.entries, &name, child, entry.git_mode()),
                    None => {
                        top.pending = Some(name);
                        stack.push(open(path)?);
                    }
                }
            }
            None => {
                let done = stack.pop().expect("a frame was on top");
                let address = spec.address(&done.entries);
                conn.prepare_cached(
                    "INSERT INTO _leyline_store_node (path, address) VALUES (?1, ?2)",
                )?
                .execute(rusqlite::params![done.dir, address.as_bytes().as_slice()])?;
                let Some(parent) = stack.last_mut() else {
                    return Ok(address);
                };
                let name = parent
                    .pending
                    .take()
                    .expect("the parent waits on this child");
                push_child(&mut parent.entries, &name, address, tree::DIRECTORY_MODE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_root::store_root;
    use crate::tree::Mode;
    use proptest::prelude::*;

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    /// A store file and its writer connection, in WAL mode as the daemon's.
    fn store() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir);
        tree::ensure_tables(&conn).unwrap();
        (dir, conn)
    }

    fn open(dir: &tempfile::TempDir) -> Connection {
        let conn = Connection::open(dir.path().join("live.db")).unwrap();
        let _: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .unwrap();
        conn
    }

    fn put(conn: &Connection, path: &str, byte: u8) {
        tree::put_file(conn, path, Mode::Regular, hash(byte), None).unwrap();
    }

    /// Run `edit` and take the cached root in one transaction, committed.
    fn pass(conn: &Connection, edit: impl FnOnce(&Connection)) -> Hash {
        conn.execute_batch("BEGIN").unwrap();
        edit(conn);
        let root = store_root_cached(conn).unwrap();
        conn.execute_batch("COMMIT").unwrap();
        root
    }

    /// The directories folded since the last call: their addresses are
    /// dropped first, so each one present now was folded by `pass`.
    fn folded(conn: &Connection, edit: impl FnOnce(&Connection)) -> Vec<String> {
        conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS folded (path TEXT);
             CREATE TEMP TRIGGER IF NOT EXISTS count_folded AFTER INSERT ON _leyline_store_node
             BEGIN INSERT INTO folded VALUES (NEW.path); END;
             DELETE FROM folded;",
        )
        .unwrap();
        pass(conn, edit);
        conn.prepare("SELECT path FROM folded ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[derive(Clone, Debug)]
    enum Edit {
        Put(String, u8, bool),
        Dir(String),
        Remove(String),
    }

    fn path() -> impl Strategy<Value = String> {
        // `a-b` and `a0` sort around `a/…`, where a listing steps over it.
        prop::collection::vec(prop::sample::select(vec!["a", "a-b", "a0", "é"]), 1..4)
            .prop_map(|parts| parts.join("/"))
    }

    fn edit() -> impl Strategy<Value = Edit> {
        prop_oneof![
            4 => (path(), any::<u8>(), any::<bool>()).prop_map(|(p, b, x)| Edit::Put(p, b, x)),
            1 => path().prop_map(Edit::Dir),
            2 => path().prop_map(Edit::Remove),
        ]
    }

    /// Apply one edit, keeping the manifest a tree.
    fn apply(conn: &Connection, edit: &Edit) {
        let remove = |path: &str| {
            for (under, _) in tree::under(conn, path).unwrap() {
                tree::remove(conn, &under).unwrap();
            }
            tree::remove(conn, path).unwrap();
        };
        let (Edit::Put(path, ..) | Edit::Dir(path) | Edit::Remove(path)) = edit;
        if !matches!(edit, Edit::Remove(_)) {
            for parent in tree::parents(path) {
                if tree::entry(conn, parent).unwrap() != Some(tree::Entry::Dir) {
                    remove(parent);
                }
            }
        }
        match edit {
            Edit::Put(path, byte, executable) => {
                remove(path);
                let mode = if *executable {
                    Mode::Executable
                } else {
                    Mode::Regular
                };
                tree::put_file(conn, path, mode, hash(*byte), None).unwrap();
            }
            Edit::Dir(path) => {
                if tree::entry(conn, path).unwrap() != Some(tree::Entry::Dir) {
                    remove(path);
                    tree::put_dir(conn, path).unwrap();
                }
            }
            Edit::Remove(path) => remove(path),
        }
    }

    /// Who makes a pass's edits, and how it ends.
    #[derive(Clone, Copy, Debug)]
    enum Pass {
        Commit,
        /// Rolled back after the root was taken.
        RollBack,
        /// Rolled back before it was.
        Abandon,
        /// Another connection's commit.
        Elsewhere,
        /// A whole-tree pass, which keeps nothing.
        Whole,
        /// A whole-tree pass that is rolled back.
        WholeRollBack,
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(96))]

        /// ADR-0050 W1b: whatever changed `_tree`, and however the pass
        /// ended, the cached root is the full fold's.
        #[test]
        fn the_cached_root_is_the_root(
            passes in prop::collection::vec(
                (
                    prop::collection::vec(edit(), 0..5),
                    prop::sample::select(vec![
                        Pass::Commit, Pass::Commit, Pass::Commit,
                        Pass::RollBack, Pass::Abandon, Pass::Elsewhere, Pass::Whole,
                        Pass::WholeRollBack,
                    ]),
                ),
                1..10,
            )
        ) {
            let (dir, conn) = store();
            let other = open(&dir);
            for (edits, how) in passes {
                let by = if matches!(how, Pass::Elsewhere) { &other } else { &conn };
                by.execute_batch("BEGIN").unwrap();
                if matches!(how, Pass::Whole | Pass::WholeRollBack) {
                    forget_nodes(&conn).unwrap();
                }
                for e in &edits {
                    apply(by, e);
                }
                if matches!(how, Pass::Commit | Pass::RollBack) {
                    prop_assert_eq!(store_root_cached(&conn).unwrap(), store_root(&conn).unwrap());
                }
                by.execute_batch(match how {
                    Pass::RollBack | Pass::Abandon | Pass::WholeRollBack => "ROLLBACK",
                    _ => "COMMIT",
                }).unwrap();
                let root = pass(&conn, |_| {});
                prop_assert_eq!(root, store_root(&conn).unwrap(), "after {:?}", how);
            }
        }
    }

    #[test]
    fn a_write_folds_the_directories_above_it_and_no_others() {
        let (_dir, conn) = store();
        pass(&conn, |c| {
            for p in ["a/b/one", "a/c/two", "d/e/three", "four"] {
                put(c, p, 1);
            }
        });
        assert_eq!(folded(&conn, |c| put(c, "a/b/one", 2)), ["", "a", "a/b"]);
        assert_eq!(folded(&conn, |c| put(c, "four", 2)), [""]);
        assert_eq!(
            folded(&conn, |c| tree::put_dir(c, "d/new").unwrap()),
            ["", "d", "d/new"]
        );
        assert_eq!(
            folded(&conn, |c| tree::remove(c, "d/new").unwrap()),
            ["", "d"]
        );
        assert!(folded(&conn, |_| {}).is_empty(), "nothing changed");
    }

    /// The addresses are the connection's own: `_tree` dropped and made
    /// again takes the triggers with it, and the addresses are not used.
    #[test]
    fn a_table_made_again_is_folded_again() {
        let (_dir, conn) = store();
        pass(&conn, |c| put(c, "a/one", 1));
        conn.execute_batch("DROP TABLE _tree").unwrap();
        tree::ensure_tables(&conn).unwrap();
        let root = pass(&conn, |c| put(c, "b", 2));
        assert_eq!(root, store_root(&conn).unwrap());
    }

    #[test]
    fn no_other_reader_sees_the_kept_addresses() {
        let (dir, mut conn) = store();
        pass(&conn, |c| put(c, "a/one", 1));
        let named = |c: &Connection, table: &str| -> i64 {
            c.query_row(
                &format!("SELECT count(*) FROM {table} WHERE name LIKE '%leyline_store%'"),
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(named(&conn, "_leyline_kept.sqlite_master"), 3);
        assert_eq!(named(&conn, "sqlite_master"), 0);
        assert_eq!(named(&open(&dir), "sqlite_master"), 0);
        let image = conn.serialize("main").unwrap();
        assert!(
            !String::from_utf8_lossy(&image).contains("leyline_store"),
            "a published image holds none of them"
        );
    }

    /// A commit writes the main database's file and then the others'. None of
    /// the others may have one: it could fail after the write has landed, and
    /// keep the addresses of the tree before it.
    #[test]
    fn only_the_store_has_a_file_to_commit() {
        let (_dir, conn) = store();
        pass(&conn, |c| put(c, "a/one", 1));
        let files: Vec<(String, bool)> = conn
            .prepare("SELECT name, file <> '' FROM pragma_database_list ORDER BY name")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let expected = [("_leyline_kept", false), ("main", true), ("temp", false)];
        assert_eq!(files, expected.map(|(name, file)| (name.to_owned(), file)));
        // The temporary database has a file once it outgrows its cache, and
        // the list above does not name it. It holds the triggers, no rows.
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_temp_master WHERE type = 'table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }

    /// Every way SQL can change a row is recorded, whatever the conflict
    /// policy of the statement.
    #[test]
    fn a_statement_of_any_kind_is_recorded() {
        for sql in [
            "INSERT INTO _tree VALUES ('a/one', 33188, zeroblob(32), NULL, NULL) \
             ON CONFLICT(path) DO UPDATE SET blob_hash = excluded.blob_hash",
            "INSERT OR REPLACE INTO _tree VALUES ('a/one', 33188, zeroblob(32), NULL, NULL)",
            "UPDATE OR REPLACE _tree SET path = 'a/two' WHERE path = 'a/one'",
            "DELETE FROM _tree",
        ] {
            let (_dir, conn) = store();
            pass(&conn, |c| {
                put(c, "a/one", 1);
                put(c, "a/two", 2);
            });
            let root = pass(&conn, |c| {
                // Twice, so a path is recorded twice before a pass reads it.
                c.execute(sql, []).unwrap();
                c.execute(sql, []).unwrap();
            });
            assert_eq!(root, store_root(&conn).unwrap(), "{sql}");
        }
    }

    /// What the full fold refuses in a changed row, the cached one refuses,
    /// and a rollback leaves the root it had.
    #[test]
    fn a_manifest_that_is_not_a_tree_is_refused() {
        for (what, sql) in [
            (
                "no parent row",
                "INSERT INTO _tree VALUES ('x/y', 33188, zeroblob(32), NULL, NULL)",
            ),
            (
                "an entry under a file",
                "INSERT INTO _tree VALUES ('f/y', 33188, zeroblob(32), NULL, NULL)",
            ),
            (
                "a directory row removed",
                "DELETE FROM _tree WHERE path = 'a'",
            ),
            (
                "a blob on a directory",
                "UPDATE _tree SET blob_hash = zeroblob(32) WHERE path = 'a'",
            ),
            (
                "a file without a blob",
                "UPDATE _tree SET blob_hash = NULL WHERE path = 'f'",
            ),
            (
                "a mode git does not store",
                "UPDATE _tree SET mode = 33152 WHERE path = 'f'",
            ),
            (
                "..",
                "INSERT INTO _tree VALUES ('..', 33188, zeroblob(32), NULL, NULL)",
            ),
            (
                ". in a directory",
                "INSERT INTO _tree VALUES ('a/.', 33188, zeroblob(32), NULL, NULL)",
            ),
            (
                "an empty path",
                "INSERT INTO _tree VALUES ('', 33188, zeroblob(32), NULL, NULL)",
            ),
            (
                "a trailing slash",
                "INSERT INTO _tree VALUES ('a/', 33188, zeroblob(32), NULL, NULL)",
            ),
            (
                "a double slash",
                "INSERT INTO _tree VALUES ('a//b', 33188, zeroblob(32), NULL, NULL)",
            ),
        ] {
            let (_dir, conn) = store();
            let before = pass(&conn, |c| {
                put(c, "a/one", 1);
                put(c, "f", 1);
            });
            conn.execute_batch("BEGIN").unwrap();
            conn.execute(sql, []).unwrap();
            assert!(store_root(&conn).is_err(), "{what}: the full fold");
            assert!(store_root_cached(&conn).is_err(), "{what}: the cached one");
            conn.execute_batch("ROLLBACK").unwrap();
            assert_eq!(pass(&conn, |_| {}), before, "{what}: after the rollback");
        }
    }
}
