//! ADR-0050 W3: a store accepts a write before its projection is built.
//!
//! What a proposal's acceptance is, is its rows in `_tree` and
//! `source_blobs`, committed durably. The projection (every other table) is
//! a function of those rows, so it can follow. Between the two the
//! projection is *behind*: [`accept`] names the paths it owes in
//! `_projection_behind`, in the transaction that accepts them, so the two can
//! never disagree about it, through a rollback or a crash.
//!
//! Every parse pass on the store takes in what is owed and clears the table
//! in its own transaction ([`owed`], [`settle`]), whoever runs it and
//! whatever else it is for: `_meta.derived_from` and the Σ head are never
//! stamped over a projection that is behind. [`catch_up`] is a pass that is
//! for nothing else.
//!
//! Who reads the projection must not read one that is behind:
//! [`crate::daemon::db_pool::LiveDb::projected`] is how the daemon's readers
//! and its publisher ask. A reader of `_tree` and `source_blobs` alone (a
//! mount) has nothing to wait for.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::cmd_parse::TreeEdits;
use crate::tree::Entry;

/// Private to the daemon that owns the store, and empty in every image it
/// publishes.
const DDL: &str = "CREATE TABLE IF NOT EXISTS _projection_behind (
    path TEXT PRIMARY KEY
) WITHOUT ROWID";

/// Whether the projection is behind what the store accepted.
pub fn is_behind(conn: &Connection) -> Result<bool> {
    match conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM _projection_behind)") {
        Ok(mut stmt) => Ok(stmt.query_row([], |r| r.get(0))?),
        // A store that never accepted ahead of its projection.
        Err(_) if !crate::checkout::table_exists(conn, "_projection_behind")? => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Accept what a proposal writes: its blobs, its manifest entries and the
/// paths whose projection is owed, in one durable commit. The arguments are
/// those of [`crate::cmd_parse::parse_written_files`], which is this and the
/// projection in one.
pub(crate) fn accept(
    conn: &Connection,
    source: &Path,
    written: &BTreeMap<String, Vec<u8>>,
    removed: &BTreeSet<String>,
    edits: &TreeEdits,
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    conn.execute_batch(DDL)?;
    {
        let mut owe =
            conn.prepare_cached("INSERT OR IGNORE INTO _projection_behind (path) VALUES (?1)")?;
        // A directory has no projection of its own, but the root the
        // projection is stamped with holds it.
        let dirs = edits.mkdirs.iter().chain(&edits.rmdirs);
        for path in written.keys().chain(removed).chain(dirs) {
            owe.execute([path])?;
        }
    }
    crate::cmd_parse::sync_written(conn, source, written, removed, edits)?;
    #[cfg(test)]
    crate::durable::record(crate::durable::Event::Commit);
    tx.commit()?;
    Ok(())
}

/// The paths whose projection is owed. A pass projects each of them whatever
/// it holds: bytes that went away and came back look unchanged, and the
/// diagnostic they had is gone.
pub(crate) fn paths(conn: &Connection) -> Result<HashSet<String>> {
    if !is_behind(conn)? {
        return Ok(HashSet::new());
    }
    Ok(conn
        .prepare_cached("SELECT path FROM _projection_behind")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// What the store holds at the paths whose projection is owed.
#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct Owed {
    /// Each file's bytes.
    pub files: BTreeMap<String, Vec<u8>>,
    /// The paths that hold no file any more.
    pub gone: BTreeSet<String>,
    /// Those of `gone` that hold a directory.
    pub dirs: BTreeSet<String>,
}

/// What a pass over some paths takes in besides them, or `None` when nothing
/// is owed.
pub(crate) fn owed(conn: &Connection) -> Result<Option<Owed>> {
    let paths = paths(conn)?;
    if paths.is_empty() {
        return Ok(None);
    }
    let mut owed = Owed::default();
    for path in paths {
        match crate::tree::entry(conn, &path)? {
            Some(Entry::File { blob, .. }) => {
                let bytes = crate::tree::blob_bytes_at(conn, &path, blob)?
                    .with_context(|| format!("the store holds no blob {blob} for '{path}'"))?;
                owed.files.insert(path, bytes);
            }
            Some(Entry::Dir) => {
                owed.dirs.insert(path.clone());
                owed.gone.insert(path);
            }
            None => {
                owed.gone.insert(path);
            }
        }
    }
    Ok(Some(owed))
}

/// The projection holds everything `_tree` names once this transaction
/// commits.
pub(crate) fn settle(conn: &Connection) -> Result<()> {
    if is_behind(conn)? {
        conn.execute("DELETE FROM _projection_behind", [])?;
    }
    Ok(())
}

/// Project what is owed, answering whether anything was. `conn` is the
/// store's writer. The commit is not flushed: losing it leaves the store as
/// the durable rows say, with the projection owed.
pub fn catch_up(conn: &Connection) -> Result<bool> {
    if !is_behind(conn)? {
        return Ok(false);
    }
    let caught_up = (|| {
        let root = crate::source_write::recorded_root(conn)?
            .context("the store records no source root to project under")?;
        crate::durable::unsynced(conn, || {
            crate::cmd_parse::parse_written_files(
                conn,
                &root,
                &BTreeMap::new(),
                &BTreeSet::new(),
                &TreeEdits::default(),
            )
        })
    })();
    let committed = caught_up.context("project the writes the store has accepted")?;
    if let Some(e) = committed.post_commit {
        log::warn!("after the projection caught up: {e:#}");
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
