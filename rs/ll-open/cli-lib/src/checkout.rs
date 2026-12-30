//! A daemon's checkout of its source directory (bead
//! `ley-line-open-60f39f`; R3 of the proposed ADR-0043, for the one
//! checkout a daemon has).
//!
//! A daemon started with `--source <dir>` checks `<dir>` out. Three things
//! hold each path's entry (ADR-0045 T7: a file's git mode and blob hash —
//! σ over the bytes, a symlink's over its target — or a directory):
//!
//! - the **store**: the `_tree` manifest, which every accepted proposal
//!   advances (ADR-0040 D3, ADR-0042, ADR-0045 T1);
//! - the **directory**: the file, symlink or directory under `<dir>`, which
//!   a person edits;
//! - the **index**: `_checkout_index`, the entry last materialized into the
//!   directory or ingested from it — git's index, with the mode.
//!
//! Comparing the directory and the store each against the index tells which
//! side moved, path by path. "No entry" is a value on every side: a path
//! created on one side moved from no entry, and a path deleted on one side
//! moved to no entry (bead `ley-line-open-47fb03`). A mode change alone is a
//! move.
//!
//! | directory vs index | store vs index | action |
//! |---|---|---|
//! | same | same | nothing |
//! | same | moved | materialize the stored bytes into the directory, or remove the file the store deleted |
//! | changed | same | ingest the directory's bytes, or its deletion |
//! | changed | moved | converged when both hold the same bytes or both lost the file; otherwise a conflict |
//!
//! A conflict overwrites neither side: the store keeps its bytes (or its
//! deletion), the directory keeps its file (or its deletion), and the path
//! is recorded in `_checkout_conflict` until a proposal or an edit makes
//! the two agree. A path neither the store nor the index holds is a file
//! new in the directory: it is ingested.
//!
//! **Ordering.** A proposal commits to the store and leaves the index alone;
//! then each deleted file or symlink is removed (unlink, then its directory
//! ordered to the disk) and each removed directory (`rmdir`, deepest first;
//! its directories above stay, ADR-0045 T1), then each directory made and
//! each written file materialized (a temp file in the same directory with
//! the entry's permissions, its bytes ordered to the disk, or a staged
//! symlink, then `rename` and the directory ordered); then the index entries
//! advance, in one transaction (`crate::durable`, ADR-0041 amendment
//! 2026-10-23). A crash after the commit leaves directory == index while
//! the store moved, which the next [`reconcile`] carries out. A crash after
//! the rename or the unlink leaves directory == store while the index lags,
//! which converges. The ordering keeps a power loss to those two states: an
//! index row never reaches the disk ahead of the rename it records. No
//! ordering of crashes loses an accepted proposal or a person's edit.
//!
//! Startup, the watcher, `reparse` over the checkout and every accepted
//! proposal run [`reconcile`]. A daemon without a source directory has no
//! checkout: its proposals land in the store and nowhere else.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use leyline_core::{ContentAddressed, Hash};
use rusqlite::{Connection, OptionalExtension};

use crate::cmd_parse::ParseResult;
use crate::tree::{Entry, Mode};

pub mod alias;

/// What reconciling one path does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// Both sides agree with the index.
    Nothing,
    /// The store moved: write its bytes into the directory.
    Materialize,
    /// The directory changed: parse its bytes into the store.
    Ingest,
    /// Both moved to the same bytes, or both lost the file: the index
    /// follows them.
    Converge,
    /// Both moved, to different bytes: reported, nothing overwritten.
    Conflict,
    /// The store deleted the file: remove it from the directory.
    Remove,
}

/// The action for a path the store holds as `stored`. `disk` is the
/// directory's side (`None` when the directory has nothing there) and
/// `index` the index entry (`None` when there is none). Each side is a
/// blob hash or, as the checkout compares them, a whole [`Entry`].
pub fn classify<T: Copy + Eq>(disk: Option<T>, stored: T, index: Option<T>) -> Action {
    let disk_moved = disk != index;
    let store_moved = Some(stored) != index;
    match (disk_moved, store_moved) {
        (false, false) => Action::Nothing,
        (false, true) => Action::Materialize,
        (true, false) => Action::Ingest,
        (true, true) if disk == Some(stored) => Action::Converge,
        (true, true) => Action::Conflict,
    }
}

/// The action for a path the store does not hold: [`classify`] with the
/// store's side "no file". An index entry means the two once agreed on a
/// file, so the store deleted it: removed from an unchanged directory, a
/// conflict with a changed one. No index entry and a file on disk is a file
/// new to the directory, ingested.
pub fn classify_unstored<T: Copy + Eq>(disk: Option<T>, index: Option<T>) -> Action {
    match (disk, index) {
        (None, None) => Action::Nothing,
        (Some(_), None) => Action::Ingest,
        (None, Some(_)) => Action::Converge,
        (Some(d), Some(i)) if d == i => Action::Remove,
        (Some(_), Some(_)) => Action::Conflict,
    }
}

/// A path both sides changed, to different entries, since they last agreed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Conflict {
    pub path: String,
    /// The directory's entry; `None` when the path was deleted there.
    pub disk: Option<Entry>,
    /// The store's entry, which the store keeps; `None` when a proposal
    /// deleted the path.
    pub stored: Option<Entry>,
    /// Where the two last agreed.
    pub index: Option<Entry>,
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let side = |e: Option<Entry>| match e {
            None => "deleted".to_string(),
            Some(Entry::Dir) => "a directory".to_string(),
            Some(Entry::File {
                mode: Mode::Regular,
                blob,
            }) => format!("blob {blob}"),
            Some(Entry::File { mode, blob }) => format!("blob {blob}, mode {}", mode.octal()),
        };
        write!(
            f,
            "'{}' changed in the source directory ({}) and in the store ({}) \
             since they last agreed; neither was overwritten",
            self.path,
            side(self.disk),
            side(self.stored)
        )
    }
}

/// What one [`reconcile`] did.
#[derive(Debug)]
pub struct Reconciled {
    /// The parse that ingested the directory's changes. A whole-directory
    /// reconcile always parses; a scoped one only when a path was ingested.
    pub parse: Option<ParseResult>,
    /// Paths whose stored bytes were written into the directory.
    pub materialized: Vec<String>,
    /// Paths the store deleted that were removed from the directory.
    pub removed: Vec<String>,
    /// Paths the directory could not be brought up to the store for: a
    /// write or a removal that failed, with the reason. The store keeps its
    /// side, and the next reconcile tries again.
    pub unmaterialized: Vec<(String, String)>,
    /// Paths both sides changed.
    pub conflicts: Vec<Conflict>,
    /// Files read from the directory to compare them; a file whose stat
    /// matches the store's record of it is not read.
    pub hashed: usize,
}

impl Reconciled {
    /// The paths this reconcile left out of step, in one line, or `None`
    /// when every path agrees.
    pub fn problems(&self) -> Option<String> {
        self.problems_at(|_| true)
    }

    /// [`Reconciled::problems`] of the paths `of` names.
    pub fn problems_at(&self, of: impl Fn(&str) -> bool) -> Option<String> {
        let mut all: Vec<String> = self
            .unmaterialized
            .iter()
            .filter(|(path, _)| of(path))
            .map(|(path, why)| {
                format!("'{path}' was not brought up to the store in the source directory: {why}")
            })
            .collect();
        all.extend(
            (self.conflicts.iter())
                .filter(|c| of(&c.path))
                .map(Conflict::to_string),
        );
        (!all.is_empty()).then(|| all.join("; "))
    }
}

/// Where a file's bytes are staged before they are renamed over it: a
/// hidden sibling, so the rename stays on one file system and a directory
/// walk skips it.
pub fn staging_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    target.with_file_name(format!(".{name}.leyline-checkout"))
}

/// Whether the store has a checkout index. Asked before every landing, so it
/// reads the schema only where there may be none.
pub(crate) fn has_index(conn: &Connection) -> Result<bool> {
    match conn.prepare_cached("SELECT 1 FROM _checkout_index") {
        Ok(_) => Ok(true),
        Err(_) if !table_exists(conn, "_checkout_index")? => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Create the checkout's tables. An index created over a store that already
/// holds entries starts as the store: the agreement every parse before the
/// index existed left behind, so an edit made while an upgraded daemon was
/// down is ingested, as it was before. The index records each entry's git
/// mode (ADR-0045 T7); a directory's `blob_hash` is empty.
pub fn ensure_tables(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let had_index = table_exists(conn, "_checkout_index")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS _checkout_index (
             path TEXT PRIMARY KEY,
             blob_hash BLOB NOT NULL,
             mode INTEGER NOT NULL DEFAULT 33188
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS _checkout_conflict (
             path TEXT PRIMARY KEY,
             disk_hash BLOB,
             stored_hash BLOB,
             index_hash BLOB
         ) WITHOUT ROWID;",
    )?;
    let has_mode: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('_checkout_index') WHERE name = 'mode')",
        [],
        |r| r.get(0),
    )?;
    if !has_mode {
        conn.execute_batch(
            "ALTER TABLE _checkout_index ADD COLUMN mode INTEGER NOT NULL DEFAULT 33188",
        )?;
    }
    if !had_index && crate::tree::exists(conn) {
        conn.execute(
            "INSERT INTO _checkout_index (path, blob_hash, mode) \
             SELECT path, COALESCE(blob_hash, X''), mode FROM _tree",
            [],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Reconcile the checkout of `dir` (the whole directory when `scope` is
/// `None`, else the paths it names) against the store and the index: see
/// the module documentation. `lang_filter` is the daemon's `--language`;
/// a path the parse would skip is not part of the checkout.
///
/// Materializing or removing a file can fail without failing the
/// reconcile: the path is reported in [`Reconciled::unmaterialized`], and a
/// file the store deleted is kept out of the store whether or not it could
/// be removed. Conflicts are recorded in `_checkout_conflict` and reported
/// in [`Reconciled::conflicts`].
pub fn reconcile(
    conn: &Connection,
    dir: &Path,
    lang_filter: Option<&str>,
    scope: Option<&[String]>,
) -> Result<Reconciled> {
    ensure_tables(conn)?;
    let has_tree = crate::tree::exists(conn);
    // A scoped reconcile reads the rows of its paths and no others (ADR-0050
    // W1): every use below is of a path in `paths`.
    let mut stored: BTreeMap<String, Entry> = BTreeMap::new();
    let mut stats: HashMap<String, (i64, i64)> = HashMap::new();
    let mut index: HashMap<String, Entry> = HashMap::new();
    match scope {
        None => {
            if has_tree {
                stored = crate::tree::entries(conn)?;
                stats = crate::tree::stats(conn)?;
            }
            index = index_entries(conn)?;
        }
        Some(paths) => {
            for rel in paths {
                if has_tree {
                    if let Some(entry) = crate::tree::entry(conn, rel)? {
                        stored.insert(rel.clone(), entry);
                    }
                    if let Some(stat) = crate::tree::stat(conn, rel)? {
                        stats.insert(rel.clone(), stat);
                    }
                }
                if let Some(entry) = index_entry(conn, rel)? {
                    index.insert(rel.clone(), entry);
                }
            }
        }
    }

    // A directory that left the source directory took what was in it, and
    // each of those paths is judged as itself: one the store has changed
    // since is a conflict, and the rest leave the projection with it.
    let mut on_disk = crate::walk::Entries::new(dir);
    let mut within: Vec<String> = Vec::new();
    if scope.is_some() {
        for (rel, held) in &stored {
            if *held == Entry::Dir
                && inside(rel)
                && !matches!(on_disk.at(rel), Ok(Some(m)) if m.is_dir())
            {
                within.extend(crate::tree::under(conn, rel)?.into_iter().map(|(p, _)| p));
            }
        }
        for rel in &within {
            if let Some(entry) = crate::tree::entry(conn, rel)? {
                stored.insert(rel.clone(), entry);
            }
            if let Some(stat) = crate::tree::stat(conn, rel)? {
                stats.insert(rel.clone(), stat);
            }
            if let Some(entry) = index_entry(conn, rel)? {
                index.insert(rel.clone(), entry);
            }
        }
    }

    // Every path the store holds is the checkout's: `--language` narrows the
    // projection, not the checkout (ADR-0045 T3).
    let paths: BTreeSet<String> = match scope {
        Some(paths) => paths.iter().cloned().chain(within).collect(),
        None => {
            let walked = crate::walk::walk_tree(dir)?;
            walked
                .files
                .iter()
                .chain(&walked.symlinks)
                .chain(&walked.dirs)
                .filter_map(|abs| abs.strip_prefix(dir).ok())
                .map(|rel| rel.to_string_lossy().into_owned())
                .chain(stored.keys().cloned())
                .chain(index.keys().cloned())
                .collect()
        }
    };

    let mut ingest = Vec::new();
    let mut converge: Vec<(String, Option<Entry>)> = Vec::new();
    let mut materialize: Vec<(String, Entry)> = Vec::new();
    let mut remove: Vec<String> = Vec::new();
    let mut conflicts = Vec::new();
    let mut unmaterialized = Vec::new();
    let mut kept_out = BTreeSet::new();
    // The file the store put above `rel` since the two last agreed, if any.
    let file_above = |rel: &str| -> Result<Option<String>> {
        for above in crate::tree::parents(rel) {
            let (held, indexed) = match scope {
                None => (stored.get(above).copied(), index.get(above).copied()),
                Some(_) if crate::tree::exists(conn) => {
                    (crate::tree::entry(conn, above)?, index_entry(conn, above)?)
                }
                Some(_) => (None, None),
            };
            if matches!(held, Some(Entry::File { .. })) && held != indexed {
                return Ok(Some(above.to_string()));
            }
        }
        Ok(None)
    };
    let mut hashed = 0usize;
    for rel in &paths {
        if !inside(rel) {
            continue;
        }
        let abs = dir.join(rel);
        let meta = match on_disk.at(rel) {
            Ok(meta) => meta,
            Err(e) => {
                log::warn!("checkout: skip '{rel}': cannot read it: {e}");
                continue;
            }
        };
        // A socket, a fifo or a device is not part of the checkout.
        if let Some(m) = &meta
            && !(m.is_file() || m.is_dir() || m.file_type().is_symlink())
        {
            continue;
        }
        let indexed = index.get(rel).copied();
        let held = stored.get(rel).copied();
        // A file whose mode and stat match the store's record of it holds
        // the stored entry; an entry new to both the store and the index is
        // ingested unread, except beneath a path the store has since made a
        // file: taking it in would put a directory in that file's place.
        let disk = match (&meta, held, indexed) {
            (None, _, _) => None,
            (Some(_), None, None) => {
                match file_above(rel)? {
                    None => ingest.push(rel.clone()),
                    Some(file) => {
                        kept_out.insert(rel.clone());
                        unmaterialized
                            .push((rel.clone(), format!("the store holds '{file}' as a file")));
                    }
                }
                continue;
            }
            (Some(m), _, _) if m.is_dir() => Some(Entry::Dir),
            (Some(m), Some(held @ Entry::File { mode, .. }), _)
                if crate::cmd_parse::disk_mode(m) == mode
                    && stats.get(rel) == Some(&stat_pair(m)) =>
            {
                Some(held)
            }
            (Some(m), _, _) => {
                hashed += 1;
                let mode = crate::cmd_parse::disk_mode(m);
                let bytes = if mode == Mode::Symlink {
                    crate::cmd_parse::link_bytes(&abs)
                } else {
                    std::fs::read(&abs).map_err(anyhow::Error::from)
                };
                match bytes {
                    Ok(bytes) => Some(Entry::File {
                        mode,
                        blob: bytes.hash(),
                    }),
                    Err(e) => {
                        log::warn!("checkout: skip '{rel}': cannot read it: {e:#}");
                        continue;
                    }
                }
            }
        };
        let action = match held {
            Some(held) => classify(disk, held, indexed),
            None => classify_unstored(disk, indexed),
        };
        match action {
            Action::Nothing => {}
            Action::Materialize => materialize.extend(held.map(|h| (rel.clone(), h))),
            Action::Remove => remove.push(rel.clone()),
            Action::Ingest => ingest.push(rel.clone()),
            Action::Converge => converge.push((rel.clone(), held)),
            Action::Conflict => conflicts.push(Conflict {
                path: rel.clone(),
                disk,
                stored: held,
                index: indexed,
            }),
        }
    }

    // The directory is brought up to the store before anything is parsed
    // from it, so the parse reads the bytes it just received. Removals go
    // first, deepest first so a directory's entries leave before it does,
    // and so a proposal that turns a file into a directory of files lands
    // in the directory too. A path the store deleted is kept out of the
    // parse whether or not it could be removed.
    //
    // Each index entry advances after its file's rename or removal is
    // ordered to the disk, in the one transaction below (`crate::durable`).
    let mut applied = Applied::default();
    remove.sort();
    for rel in remove.into_iter().rev() {
        let done = remove_from(dir, &rel);
        applied.add(rel, None, done);
    }
    let mut staged = Vec::new();
    for (rel, held) in materialize {
        match materialize_entry(conn, dir, &rel, held) {
            Ok(Placed::There(parent)) => applied.add(rel, Some(held), Ok(parent)),
            Ok(Placed::Staged(file)) => {
                staged.push((rel, held, file));
                if staged.len() == OPEN_AT_ONCE {
                    applied.land(dir, std::mem::take(&mut staged));
                }
            }
            Err(e) => applied.add(rel, Some(held), Err(e)),
        }
    }
    applied.land(dir, staged);
    let (advanced, refused) = applied.ordered(dir);
    let named = |there: bool| {
        let named = advanced
            .iter()
            .filter(move |(_, held)| held.is_some() == there);
        named.map(|(rel, _)| rel.clone()).collect::<Vec<_>>()
    };
    let (materialized, removed) = (named(true), named(false));
    // What the store keeps through the parse, whatever the directory holds.
    let mut keeps: Vec<(String, Option<Entry>)> = Vec::new();
    for (rel, held, e) in refused {
        let verb = if held.is_some() {
            "written to"
        } else {
            "removed from"
        };
        log::warn!("checkout: '{rel}' was not {verb} the source directory: {e:#}");
        // Bytes the store cannot give back are not there to keep.
        let keep = match held {
            Some(Entry::File { blob: held, .. }) => blob(conn, &rel, held).is_ok(),
            Some(Entry::Dir) | None => true,
        };
        if keep {
            keeps.push((rel.clone(), held));
        }
        unmaterialized.push((rel, format!("{e:#}")));
    }

    // A conflict, and an entry the directory refused, keep the store's side
    // through the parse: a file's bytes (its mode stays the store's), a
    // directory, or a deletion. An accepted write is never undone by the
    // directory's older entry.
    for c in &conflicts {
        log::warn!("checkout conflict: {c}");
        keeps.push((c.path.clone(), c.stored));
    }
    // And so do the directories it is in, which the source directory may
    // have lost or replaced: one that left the store would take it along.
    let in_dirs: BTreeSet<String> = keeps
        .iter()
        .filter(|(_, held)| held.is_some())
        .flat_map(|(rel, _)| crate::tree::parents(rel).map(String::from))
        .collect();
    for dir in in_dirs {
        if !matches!(on_disk.at(&dir), Ok(Some(m)) if m.is_dir()) {
            keeps.push((dir, Some(Entry::Dir)));
        }
    }
    let mut kept = BTreeMap::new();
    let mut kept_dirs = BTreeSet::new();
    for (rel, held) in keeps {
        match held {
            Some(Entry::File { blob: held, .. }) => {
                let bytes = blob(conn, &rel, held)?;
                kept.insert(rel, bytes);
            }
            // Whatever is there in the directory is not read.
            Some(Entry::Dir) => {
                kept_out.insert(rel.clone());
                kept_dirs.insert(rel);
            }
            None => {
                kept_out.insert(rel);
            }
        }
    }
    let parse = match scope {
        None => Some(crate::cmd_parse::parse_checkout(
            conn,
            dir,
            lang_filter,
            None,
            &kept,
            kept_dirs,
            &kept_out,
        )?),
        Some(_) if !ingest.is_empty() => Some(crate::cmd_parse::parse_checkout(
            conn,
            dir,
            lang_filter,
            Some(&ingest),
            &kept,
            kept_dirs,
            &kept_out,
        )?),
        Some(_) => None,
    };

    // The index and the conflict table record what the store's durable rows
    // and the directory already hold: a lost commit here leaves the index
    // behind, which the next reconcile converges. So this commit does not
    // flush (`crate::durable::commit_unsynced`).
    crate::durable::commit_unsynced(conn, || {
        // A scoped pass names a file and not the directories made for it,
        // which the two sides hold as surely while the file is there.
        let mut above = BTreeSet::new();
        let mut agree = |rel: &str, entry: Option<Entry>| -> Result<()> {
            if entry.is_some() {
                above.extend(crate::tree::parents(rel).map(String::from));
            }
            set_index(conn, rel, entry)
        };
        for (rel, entry) in &advanced {
            agree(rel, *entry)?;
        }
        // An ingested path's index is what the parse stored from the directory.
        for rel in &ingest {
            let now = if crate::tree::exists(conn) {
                crate::tree::entry(conn, rel)?
            } else {
                None
            };
            agree(rel, now)?;
        }
        for (rel, held) in &converge {
            agree(rel, *held)?;
        }
        for dir in &above {
            if index_entry(conn, dir)? != Some(Entry::Dir) {
                set_index(conn, dir, Some(Entry::Dir))?;
            }
        }
        match scope {
            None => {
                conn.execute("DELETE FROM _checkout_conflict", [])?;
            }
            Some(_) => {
                for rel in &paths {
                    conn.execute("DELETE FROM _checkout_conflict WHERE path = ?1", [rel])?;
                }
            }
        }
        for c in &conflicts {
            conn.execute(
                "INSERT INTO _checkout_conflict (path, disk_hash, stored_hash, index_hash) \
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    c.path,
                    c.disk.map(index_blob),
                    c.stored.map(index_blob),
                    c.index.map(index_blob),
                ],
            )?;
        }
        Ok(())
    })?;

    Ok(Reconciled {
        parse,
        materialized,
        removed,
        unmaterialized,
        conflicts,
        hashed,
    })
}

/// Refuse a proposal that creates a path the checkout's file system would
/// land on another entry (bead `ley-line-open-23a26c`, ADR-0043 R3): `_tree`
/// paths are byte-distinct, but a file system that folds case or Unicode
/// normalization (the default APFS volume folds both) resolves `Readme.md`
/// to `README.md`, and NFD `é` to NFC `é`, so the two store entries would
/// share one file and the checkout could never agree with `_tree`. The
/// refusal is
/// [`crate::source_write::Refusal::AliasesExisting`], naming both paths.
///
/// `fold` is the rule the checkout's file system compares names by: the
/// caller asks it of the file system with [`alias::Fold::of`], never
/// assumes it from the platform. The decision is [`alias::alias`] over the
/// directory's listing. An alias of an entry the same proposal deletes is a
/// rename, and lands. A path the store already holds is its own name and is
/// not checked.
pub fn refuse_aliases(
    conn: &Connection,
    dir: &Path,
    fold: alias::Fold,
    writes: &[crate::source_write::Proposed],
) -> Result<()> {
    let has_tree = crate::tree::exists(conn);
    let stored =
        |path: &str| -> Result<bool> { Ok(has_tree && crate::tree::entry(conn, path)?.is_some()) };
    match alias::alias(fold, writes, stored, |rel| alias::listing(dir, rel))? {
        Some((path, other)) => {
            Err(crate::source_write::Refusal::AliasesExisting { path, other }.into())
        }
        None => Ok(()),
    }
}

/// How many files or directories a pass holds open while it orders them to
/// the disk: a process on macOS may open 256 by default.
const OPEN_AT_ONCE: usize = 64;

/// What a pass did to the directory, and what each step answered.
#[derive(Default)]
struct Applied {
    /// Each path, what is there now, and the directory that says so.
    done: Vec<(String, Option<Entry>, PathBuf)>,
    refused: Vec<Refused>,
}

/// A path the directory refused, what the store holds there, and why.
type Refused = (String, Option<Entry>, anyhow::Error);

impl Applied {
    fn add(&mut self, rel: String, held: Option<Entry>, done: Result<PathBuf>) {
        match done {
            Ok(parent) => self.done.push((rel, held, parent)),
            Err(e) => self.refused.push((rel, held, e)),
        }
    }

    fn land(&mut self, dir: &Path, staged: Vec<(String, Entry, Staged)>) {
        for (rel, held, landed) in land(dir, staged) {
            self.add(rel, Some(held), landed);
        }
    }

    /// Order every directory something changed in to the disk, each once:
    /// the paths the index may advance, in their order, and those refused.
    /// `root` is the source directory.
    ///
    /// What was removed with the directory it was in is gone once the
    /// removal of that directory is on the disk, which the nearest one that
    /// is still there says.
    fn ordered(mut self, root: &Path) -> (Vec<(String, Option<Entry>)>, Vec<Refused>) {
        for (_, held, dir) in &mut self.done {
            if held.is_none() {
                *dir = still_there(root, dir);
            }
        }
        let dirs: BTreeSet<&PathBuf> = self.done.iter().map(|(_, _, dir)| dir).collect();
        let dirs: Vec<PathBuf> = dirs.into_iter().cloned().collect();
        let mut answers: BTreeMap<PathBuf, std::io::Error> = BTreeMap::new();
        for dirs in dirs.chunks(OPEN_AT_ONCE) {
            let mut open = Vec::new();
            for dir in dirs {
                match std::fs::File::open(dir) {
                    Ok(file) => open.push((file, dir.clone())),
                    Err(e) => drop(answers.insert(dir.clone(), e)),
                }
            }
            let ordered = crate::durable::order_all(&open);
            for ((_, dir), answer) in open.into_iter().zip(ordered) {
                if let Err(e) = answer {
                    answers.insert(dir, e);
                }
            }
        }
        let mut advanced = Vec::new();
        for (rel, held, dir) in self.done {
            match answers.get(&dir) {
                Some(e) => {
                    let why = anyhow::anyhow!("order '{}' to the disk: {e}", dir.display());
                    self.refused.push((rel, held, why));
                }
                None => advanced.push((rel, held)),
            }
        }
        advanced.sort_by(|(a, _), (b, _)| a.cmp(b));
        (advanced, self.refused)
    }
}

/// `dir`, which is under `root`, or the nearest directory above it when it is
/// gone or something else took its name. Asked from `root` down, so no link
/// is followed beneath it.
fn still_there(root: &Path, dir: &Path) -> PathBuf {
    let mut there = root.to_path_buf();
    for name in dir.strip_prefix(root).iter().flat_map(|rel| rel.iter()) {
        let next = there.join(name);
        if !std::fs::symlink_metadata(&next).is_ok_and(|m| m.is_dir()) {
            break;
        }
        there = next;
    }
    there
}

/// An entry on its way into the directory.
enum Placed {
    /// It is there, in this directory, which is not ordered yet.
    There(PathBuf),
    Staged(Staged),
}

/// A file written beside its target. One that never reaches its target is
/// not left behind.
struct Staged {
    file: std::fs::File,
    staging: PathBuf,
    target: PathBuf,
    parent: PathBuf,
}

/// Order the bytes of every staged file to the disk, then rename each over
/// its target under `dir`, so a crash or a power loss leaves the old file or
/// the whole new one (`crate::durable`). A directory in its way goes just
/// before, when nothing is left to do but the rename. The directory of each,
/// or why it is not there.
fn land(dir: &Path, staged: Vec<(String, Entry, Staged)>) -> Vec<(String, Entry, Result<PathBuf>)> {
    let (names, files): (Vec<_>, Vec<_>) = staged
        .into_iter()
        .map(|(rel, held, s)| ((rel, held, s.target, s.parent), (s.file, s.staging)))
        .unzip();
    let ordered = crate::durable::order_all(&files);
    names
        .into_iter()
        .zip(files.into_iter().zip(ordered))
        .map(|((rel, held, target, parent), ((_, staging), ordered))| {
            let landed = ordered
                .map_err(anyhow::Error::from)
                .and_then(|()| make_way(dir, &rel, held))
                .and_then(|()| Ok(crate::durable::rename(&staging, &target)?))
                .with_context(|| format!("rename {} over {}", staging.display(), target.display()));
            if landed.is_err() {
                let _ = std::fs::remove_file(&staging);
            }
            (rel, held, landed.map(|()| parent))
        })
        .collect()
}

/// Write `bytes` beside the file `rel` names under `dir`, with its mode
/// (ADR-0045 T7): execute bits where the file is readable for `Executable`,
/// none for `Regular`; it otherwise keeps the permissions of the file it
/// will replace. [`land`] puts it in place. Refused when `rel` is not a
/// plain relative path or its directory resolves outside `dir` (a symlink
/// out of the tree).
fn stage(dir: &Path, rel: &str, bytes: &[u8], mode: Mode) -> Result<Staged> {
    let target = checked_target(dir, rel, "write")?;
    // The nearest directory that exists is checked before anything is
    // created, and the file's own directory after.
    let parent = existing_parent(dir, rel, &target, "write")?;
    let staging = staging_path(&target);
    let written = (|| -> Result<std::fs::File> {
        let _ = std::fs::remove_file(&staging);
        let mut file = std::fs::File::create(&staging)
            .with_context(|| format!("stage {}", staging.display()))?;
        file.write_all(bytes)?;
        // The file it replaces keeps its permissions; a new file has the
        // staged file's. The mode sets the execute bits where the read bits
        // are (git's rule), or clears them.
        let mut permissions = match std::fs::symlink_metadata(&target) {
            Ok(m) if m.is_file() => m.permissions(),
            _ => file.metadata()?.permissions(),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bits = permissions.mode() & !0o111;
            permissions.set_mode(match mode {
                Mode::Executable => bits + ((bits & 0o444) >> 2),
                _ => bits,
            });
        }
        #[cfg(not(unix))]
        let _ = mode;
        file.set_permissions(permissions)?;
        Ok(file)
    })();
    match written {
        Ok(file) => Ok(Staged {
            file,
            staging,
            target,
            parent,
        }),
        Err(e) => {
            let _ = std::fs::remove_file(&staging);
            Err(e.context(format!("write '{rel}' into {}", dir.display())))
        }
    }
}

/// Remove what is at `rel` under `dir` when `entry` is of another kind. It was
/// the entry the store replaced ([`Action::Materialize`]): a directory is
/// never made through a link, nor a file renamed over a directory. A
/// directory that still holds something the store does not is kept, and is an
/// error.
fn make_way(dir: &Path, rel: &str, entry: Entry) -> Result<()> {
    if let Ok(there) = std::fs::symlink_metadata(dir.join(rel))
        && there.is_dir() != (entry == Entry::Dir)
    {
        remove_from(dir, rel)?;
    }
    Ok(())
}

/// Write the store's `entry` at `rel` under `dir` (ADR-0045 T7): a file
/// with its bytes and permissions, a symlink to its target, or a directory.
/// What is there of another kind goes once its successor is ready
/// ([`make_way`]), for a file in [`land`].
fn materialize_entry(conn: &Connection, dir: &Path, rel: &str, entry: Entry) -> Result<Placed> {
    match entry {
        Entry::Dir => {
            make_way(dir, rel, entry)?;
            make_dir(dir, rel).map(Placed::There)
        }
        Entry::File {
            mode: Mode::Symlink,
            blob: target,
        } => {
            let target = blob(conn, rel, target)?;
            make_way(dir, rel, entry)?;
            link_into(dir, rel, &target).map(Placed::There)
        }
        Entry::File { mode, blob: held } => {
            stage(dir, rel, &blob(conn, rel, held)?, mode).map(Placed::Staged)
        }
    }
}

/// Make the directory `rel` names under `dir`, and its parents. The
/// directory it is in, to order to the disk.
fn make_dir(dir: &Path, rel: &str) -> Result<PathBuf> {
    let target = checked_target(dir, rel, "make")?;
    std::fs::create_dir_all(&target)
        .with_context(|| format!("make the directory '{rel}' in {}", dir.display()))?;
    let resolved = target.canonicalize()?;
    let root = dir.canonicalize()?;
    if !resolved.starts_with(&root) {
        bail!(
            "refusing to make '{rel}': {} is outside the source directory {}",
            resolved.display(),
            root.display()
        );
    }
    Ok(target.parent().unwrap_or(dir).to_path_buf())
}

/// Make `rel` under `dir` a symlink whose target is `target` (git's
/// bytes): staged beside it and renamed over it, so a crash leaves the old
/// entry or the new one. The directory it is in, to order to the disk.
fn link_into(dir: &Path, rel: &str, target: &[u8]) -> Result<PathBuf> {
    let path = checked_target(dir, rel, "link")?;
    let parent = existing_parent(dir, rel, &path, "link")?;
    let staging = staging_path(&path);
    let linked = (|| -> Result<()> {
        let _ = std::fs::remove_file(&staging);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), &staging)
                .with_context(|| format!("stage the link {}", staging.display()))?;
        }
        #[cfg(not(unix))]
        {
            let _ = target;
            bail!("symlinks are materialized on unix only");
        }
        crate::durable::rename(&staging, &path)
            .with_context(|| format!("rename {} over {}", staging.display(), path.display()))
    })();
    if linked.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    linked
        .map(|()| parent)
        .with_context(|| format!("link '{rel}' in {}", dir.display()))
}

/// `dir.join(rel)`, refused when `rel` is not a plain relative path, or lies
/// beneath a link: what is there is the link's target's, inside the
/// directory or out of it, and not `rel`'s (`crate::walk::Entries`).
fn checked_target(dir: &Path, rel: &str, verb: &str) -> Result<PathBuf> {
    if !inside(rel) {
        bail!("refusing to {verb} '{rel}': not a path inside the source directory");
    }
    for above in crate::tree::parents(rel) {
        let link = std::fs::symlink_metadata(dir.join(above)).is_ok_and(|m| m.is_symlink());
        if link {
            bail!("refusing to {verb} '{rel}': '{above}' is a link, and may lead outside");
        }
    }
    Ok(dir.join(rel))
}

/// The directory `path` is in, made if missing, refused when it resolves
/// outside `dir` (a symlink out of the tree) before or after it is made.
fn existing_parent(dir: &Path, rel: &str, path: &Path, verb: &str) -> Result<PathBuf> {
    let parent = path
        .parent()
        .with_context(|| format!("refusing to {verb} '{rel}': it names no directory"))?;
    let root = dir
        .canonicalize()
        .with_context(|| format!("resolve the source directory {}", dir.display()))?;
    let existing = parent
        .ancestors()
        .find(|a| a.exists())
        .unwrap_or(dir)
        .canonicalize()?;
    if !existing.starts_with(&root) {
        bail!(
            "refusing to {verb} '{rel}': {} is outside the source directory {}",
            existing.display(),
            root.display()
        );
    }
    std::fs::create_dir_all(parent)?;
    let resolved = parent.canonicalize()?;
    if !resolved.starts_with(&root) {
        bail!(
            "refusing to {verb} '{rel}': {} is outside the source directory {}",
            resolved.display(),
            root.display()
        );
    }
    Ok(parent.to_path_buf())
}

/// Remove the entry `rel` names under `dir` — a file, a symlink, or an
/// empty directory. The directory it was in, to order to the disk before
/// the index row that drops it (`crate::durable`). The directories above it
/// stay (ADR-0045 T1). Refused when `rel` is not a plain relative path or
/// its directory resolves outside `dir` (a symlink out of the tree).
fn remove_from(dir: &Path, rel: &str) -> Result<PathBuf> {
    let target = checked_target(dir, rel, "remove")?;
    let parent = target
        .parent()
        .with_context(|| format!("refusing to remove '{rel}': it names no directory"))?;
    let root = dir
        .canonicalize()
        .with_context(|| format!("resolve the source directory {}", dir.display()))?;
    let resolved = parent
        .canonicalize()
        .with_context(|| format!("resolve the directory of '{rel}'"))?;
    if !resolved.starts_with(&root) {
        bail!(
            "refusing to remove '{rel}': {} is outside the source directory {}",
            resolved.display(),
            root.display()
        );
    }
    let removed = (|| -> Result<PathBuf> {
        let is_dir = std::fs::symlink_metadata(&target)?.is_dir();
        if is_dir {
            std::fs::remove_dir(&target)?;
        } else {
            std::fs::remove_file(&target)?;
        }
        Ok(parent.to_path_buf())
    })();
    removed.with_context(|| format!("remove '{rel}' from {}", dir.display()))
}

/// Whether `rel` is a plain relative path: one or more normal components,
/// no root, no `..`.
fn inside(rel: &str) -> bool {
    let path = Path::new(rel);
    path.components().next().is_some()
        && path.components().all(|c| matches!(c, Component::Normal(_)))
}

/// The `(mtime ns, size)` pair the parse records for a file.
fn stat_pair(meta: &std::fs::Metadata) -> (i64, i64) {
    let mtime = meta
        .modified()
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64;
    (mtime, meta.len() as i64)
}

pub(crate) fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn to_hash(bytes: Vec<u8>) -> Option<Hash> {
    <[u8; 32]>::try_from(bytes).ok().map(Hash::from_bytes)
}

/// `path → hash` rows of a two-column query; rows whose hash is not 32
/// bytes are not hashes and are left out.
#[cfg(test)]
fn hashes(conn: &Connection, sql: &str) -> Result<HashMap<String, Hash>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (path, bytes) = row?;
        if let Some(h) = to_hash(bytes) {
            out.insert(path, h);
        }
    }
    Ok(out)
}

/// The verified bytes of `path`'s blob `hash` (bead `ley-line-open-12d305`):
/// a row whose bytes do not hash to `hash` is refused, never materialised.
fn blob(conn: &Connection, path: &str, hash: Hash) -> Result<Vec<u8>> {
    crate::tree::blob_bytes_at(conn, path, hash)?
        .with_context(|| format!("the store holds no bytes for '{path}' blob {hash}"))
}

/// How the index and the conflict table spell an entry's blob: the hash,
/// or no bytes for a directory.
fn index_blob(entry: Entry) -> Vec<u8> {
    entry
        .blob()
        .map_or_else(Vec::new, |h| h.as_bytes().to_vec())
}

/// Every index entry, by path; rows that are not a git entry are left out.
fn index_entries(conn: &Connection) -> Result<HashMap<String, Entry>> {
    let mut stmt = conn.prepare("SELECT path, blob_hash, mode FROM _checkout_index")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Vec<u8>>(1)?,
            r.get::<_, u32>(2)?,
        ))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (path, blob, mode) = row?;
        if let Some(entry) = decode_index(blob, mode) {
            out.insert(path, entry);
        }
    }
    Ok(out)
}

/// [`index_entries`] for one path.
fn index_entry(conn: &Connection, path: &str) -> Result<Option<Entry>> {
    let row: Option<(Vec<u8>, u32)> = conn
        .prepare_cached("SELECT blob_hash, mode FROM _checkout_index WHERE path = ?1")?
        .query_row([path], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(row.and_then(|(blob, mode)| decode_index(blob, mode)))
}

/// An index row as an entry; `None` when it is not a git entry.
fn decode_index(blob: Vec<u8>, mode: u32) -> Option<Entry> {
    match crate::tree::GitMode::from_git(mode)?.file_mode() {
        None => Some(Entry::Dir),
        Some(mode) => to_hash(blob).map(|blob| Entry::File { mode, blob }),
    }
}

fn set_index(conn: &Connection, rel: &str, entry: Option<Entry>) -> Result<()> {
    match entry {
        Some(e) => conn.execute(
            "INSERT OR REPLACE INTO _checkout_index (path, blob_hash, mode) VALUES (?1, ?2, ?3)",
            rusqlite::params![rel, index_blob(e), e.git_mode()],
        )?,
        None => conn.execute("DELETE FROM _checkout_index WHERE path = ?1", [rel])?,
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_write::{Base, Grant, Proposed, propose};
    use tempfile::TempDir;

    const A: &str = "package a\n\nfunc A() int { return 1 }\n";
    const A2: &str = "package a\n\nfunc A() int { return 2 }\n";
    const A3: &str = "package a\n\nfunc A() int { return 3 }\n";
    const B: &str = "package a\n\nfunc B() string { return \"b\" }\n";
    const B2: &str = "package a\n\nfunc B() string { return \"bee\" }\n";

    fn h(text: &str) -> Hash {
        text.as_bytes().hash()
    }

    /// A checkout of `files`, reconciled once from cold.
    struct Checkout {
        _dir: TempDir,
        src: PathBuf,
        conn: Connection,
    }

    fn checkout(files: &[(&str, &str)]) -> Checkout {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        for (rel, text) in files {
            let path = src.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let conn = Connection::open(dir.path().join("live.db")).unwrap();
        let cold = reconcile(&conn, &src, None, None).unwrap();
        assert_eq!(cold.parse.as_ref().unwrap().parsed, files.len() as u64);
        Checkout {
            _dir: dir,
            src,
            conn,
        }
    }

    /// Commit a proposal to the store without materializing it: the state
    /// a crash between `COMMIT` and the file write leaves.
    fn commit_only(c: &Checkout, path: &str, text: &str) {
        propose(
            &c.conn,
            &Grant::Whole,
            vec![Proposed::write(path, Base::Any, text.as_bytes().to_vec())],
        )
        .unwrap();
    }

    fn stored(c: &Checkout, path: &str) -> Option<Hash> {
        crate::tree::entry(&c.conn, path)
            .unwrap()
            .and_then(Entry::blob)
    }

    /// A regular file holding `text`, as the checkout compares entries.
    fn file(text: &str) -> Entry {
        Entry::File {
            mode: Mode::Regular,
            blob: h(text),
        }
    }

    fn indexed(c: &Checkout, path: &str) -> Option<Hash> {
        hashes(&c.conn, "SELECT path, blob_hash FROM _checkout_index")
            .unwrap()
            .get(path)
            .copied()
    }

    fn conflict_paths(c: &Checkout) -> Vec<String> {
        let mut stmt = c
            .conn
            .prepare("SELECT path FROM _checkout_conflict ORDER BY path")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn disk(c: &Checkout, path: &str) -> Option<String> {
        std::fs::read_to_string(c.src.join(path)).ok()
    }

    #[test]
    fn classify_follows_the_three_way_table() {
        let (x, y, z) = (h(A), h(A2), h(A3));
        assert_eq!(classify(Some(x), x, Some(x)), Action::Nothing);
        assert_eq!(classify(Some(x), y, Some(x)), Action::Materialize);
        assert_eq!(classify(None, y, None), Action::Materialize);
        assert_eq!(classify(Some(y), x, Some(x)), Action::Ingest);
        assert_eq!(classify(None, x, Some(x)), Action::Ingest);
        assert_eq!(classify(Some(y), y, Some(x)), Action::Converge);
        assert_eq!(classify(Some(y), y, None), Action::Converge);
        assert_eq!(classify(Some(z), y, Some(x)), Action::Conflict);
        assert_eq!(classify(None, y, Some(x)), Action::Conflict);
        assert_eq!(classify(Some(z), y, None), Action::Conflict);
    }

    /// A directory that is gone takes the files the store holds as they were
    /// there, with their rows, though the scope names only the directory. One
    /// the store has changed since is a conflict, and stays.
    #[test]
    fn each_file_of_a_directory_that_is_gone_is_judged_as_itself() {
        use crate::source_write::batch::tests::{projected_cold, projection, proposal, store};
        use crate::source_write::batch::{Proposal, land};
        use crate::source_write::{Base, Proposed};
        let s = store();
        let at = s.checkout.path();
        let kept = b"package a\n\nfunc Kept() {}\n".to_vec();
        // Nothing checks this one out.
        let write = Proposed::write("a/two.go", Base::Any, kept.clone());
        let unseen = Proposal {
            checkout: None,
            ..proposal(at, vec![write])
        };
        let landed = land(&s.conn, vec![unseen]).pop().unwrap().unwrap();
        std::fs::remove_dir_all(at.join("a")).unwrap();

        let reconciled = reconcile(&s.conn, at, None, Some(&["a".to_string()])).unwrap();
        let conflicts: Vec<_> = reconciled.conflicts.iter().map(|c| &c.path[..]).collect();
        assert_eq!(conflicts, ["a/two.go"]);
        let left: Vec<_> = crate::tree::under(&s.conn, "a").unwrap();
        let [(path, entry)] = &left[..] else {
            panic!("one file is left: {left:?}")
        };
        assert_eq!(path, "a/two.go");
        assert_eq!(entry.blob(), Some(landed.accepted.blobs["a/two.go"]));
        assert_eq!(projection(&s.conn), projected_cold(&s.conn));
    }

    /// A scope that names a directory which is still there is about the
    /// directory. What changed in it is for the pass that names it: a mount's
    /// write names every directory above its file, and reads none of the rest.
    #[test]
    fn a_directory_that_is_there_leaves_its_files_to_their_own_pass() {
        let c = checkout(&[("d/a.go", A), ("d/b.go", B)]);
        commit_only(&c, "d/a.go", A2);
        std::fs::write(c.src.join("d/b.go"), B2).unwrap();
        let r = reconcile(&c.conn, &c.src, None, Some(&scope(&["d"]))).unwrap();
        assert_eq!(r.hashed, 0, "{r:?}");
        assert!(r.materialized.is_empty() && r.parse.is_none(), "{r:?}");
        assert_eq!(disk(&c, "d/a.go").as_deref(), Some(A));
        assert_eq!(stored(&c, "d/b.go"), Some(h(B)));
    }

    /// A path the store does not hold: the same table with the store's side
    /// absent. The store deleted it when the index still names it.
    #[test]
    fn classify_unstored_follows_the_table_with_the_store_absent() {
        let (x, y) = (h(A), h(A2));
        assert_eq!(classify_unstored::<Hash>(None, None), Action::Nothing);
        assert_eq!(classify_unstored(Some(x), None), Action::Ingest);
        assert_eq!(classify_unstored(None, Some(x)), Action::Converge);
        assert_eq!(classify_unstored(Some(x), Some(x)), Action::Remove);
        assert_eq!(classify_unstored(Some(y), Some(x)), Action::Conflict);
    }

    fn commit(c: &Checkout, writes: Vec<Proposed>) {
        propose(&c.conn, &Grant::Whole, writes).unwrap();
    }

    fn scope(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    /// Bead `ley-line-open-47fb03`: a create is written into the directory
    /// (its directories made) and a delete removes the file, and the index
    /// follows each.
    #[test]
    fn a_proposed_create_is_materialized_and_a_proposed_delete_removes_the_file() {
        let c = checkout(&[("a.go", A), ("b.go", B)]);
        commit(
            &c,
            vec![
                Proposed::create("sub/c.go", A3.as_bytes().to_vec()),
                Proposed::delete("b.go", Base::Blob(h(B))),
            ],
        );
        let r = reconcile(&c.conn, &c.src, None, Some(&scope(&["sub/c.go", "b.go"]))).unwrap();
        assert_eq!(r.materialized, ["sub/c.go"]);
        assert_eq!(r.removed, ["b.go"]);
        assert_eq!(r.problems(), None);
        assert!(r.parse.is_none(), "nothing was ingested");
        assert_eq!(disk(&c, "sub/c.go").as_deref(), Some(A3));
        assert_eq!(disk(&c, "b.go"), None);
        assert_eq!(indexed(&c, "sub/c.go"), Some(h(A3)));
        assert_eq!(indexed(&c, "b.go"), None);
        assert_eq!(stored(&c, "b.go"), None);

        // The last file of a directory leaves the directory, as an empty
        // entry, in the store and on disk (ADR-0045 T1).
        commit(&c, vec![Proposed::delete("sub/c.go", Base::Blob(h(A3)))]);
        let r = reconcile(&c.conn, &c.src, None, Some(&scope(&["sub/c.go"]))).unwrap();
        assert_eq!(r.removed, ["sub/c.go"]);
        assert!(c.src.join("sub").is_dir());
        assert_eq!(
            crate::tree::entry(&c.conn, "sub").unwrap(),
            Some(Entry::Dir)
        );

        // Nothing is left to do.
        let quiet = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert!(quiet.removed.is_empty() && quiet.materialized.is_empty());
        assert_eq!(stored(&c, "b.go"), None);
    }

    /// Bead `ley-line-open-12d305`: a `source_blobs` row whose bytes were
    /// changed under an unchanged key is refused at materialisation. The
    /// tampered bytes never reach the directory, and the refusal names the
    /// path and the blob.
    #[test]
    fn a_tampered_blob_is_refused_at_materialisation() {
        let c = checkout(&[("a.go", A)]);
        commit_only(&c, "a.go", A2);
        c.conn
            .execute(
                "UPDATE source_blobs SET blob_bytes = ?1 WHERE blob_hash = ?2",
                rusqlite::params![A3.as_bytes(), h(A2).as_bytes().as_slice()],
            )
            .unwrap();
        let r = reconcile(&c.conn, &c.src, None, Some(&scope(&["a.go"]))).unwrap();
        assert_ne!(
            disk(&c, "a.go").as_deref(),
            Some(A3),
            "tampered bytes served"
        );
        assert_eq!(disk(&c, "a.go").as_deref(), Some(A));
        assert!(r.materialized.is_empty(), "{:?}", r.materialized);
        let problems = r.problems().expect("the refusal is reported");
        assert!(problems.contains("a.go"), "{problems}");
        assert!(problems.contains(&h(A2).to_string()), "{problems}");
        assert!(problems.contains("content address"), "{problems}");
    }

    /// A create and a delete committed before a crash are carried out by
    /// the whole-directory reconcile a restart runs: the deleted file is
    /// removed from the directory, not ingested back into the store.
    #[test]
    fn a_create_and_delete_committed_before_a_crash_are_carried_out_at_restart() {
        let c = checkout(&[("a.go", A), ("b.go", B)]);
        commit(
            &c,
            vec![
                Proposed::delete("a.go", Base::Blob(h(A))),
                Proposed::create("c.go", A.as_bytes().to_vec()),
            ],
        );
        // The restart: a new connection to the same database.
        let db = c.src.parent().unwrap().join("live.db");
        let restarted = Connection::open(&db).unwrap();
        let r = reconcile(&restarted, &c.src, None, None).unwrap();
        assert_eq!(r.removed, ["a.go"]);
        assert_eq!(r.materialized, ["c.go"]);
        assert_eq!(r.problems(), None);
        let c = Checkout {
            conn: restarted,
            ..c
        };
        assert_eq!(disk(&c, "a.go"), None);
        assert_eq!(stored(&c, "a.go"), None, "the delete is not undone");
        assert_eq!(disk(&c, "c.go").as_deref(), Some(A));
        assert_eq!(stored(&c, "c.go"), Some(h(A)));
        assert_eq!(indexed(&c, "a.go"), None);
        assert_eq!(indexed(&c, "c.go"), Some(h(A)));
    }

    /// The store deleted a file the directory changed: a conflict. Neither
    /// side is overwritten — the store does not take the file back, the
    /// directory keeps it — until the two agree.
    #[test]
    fn a_store_delete_against_a_directory_edit_is_a_conflict_that_keeps_both() {
        let c = checkout(&[("a.go", A), ("b.go", B)]);
        commit(&c, vec![Proposed::delete("b.go", Base::Blob(h(B)))]);
        std::fs::write(c.src.join("b.go"), B2).unwrap();

        let r = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert_eq!(
            r.conflicts,
            [Conflict {
                path: "b.go".to_string(),
                disk: Some(file(B2)),
                stored: None,
                index: Some(file(B)),
            }]
        );
        assert!(r.removed.is_empty());
        assert_eq!(stored(&c, "b.go"), None, "the store keeps the delete");
        assert_eq!(disk(&c, "b.go").as_deref(), Some(B2), "the edit is kept");
        assert_eq!(conflict_paths(&c), ["b.go"]);
        let problems = r.problems().unwrap();
        assert!(problems.contains("in the store (deleted)"), "{problems}");

        // The person deletes it too: the two agree.
        std::fs::remove_file(c.src.join("b.go")).unwrap();
        let settled = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert!(settled.conflicts.is_empty());
        assert!(conflict_paths(&c).is_empty());
        assert_eq!(indexed(&c, "b.go"), None);
    }

    /// A delete the directory refuses (a read-only directory) is reported,
    /// and a whole-directory pass does not ingest the file back.
    #[cfg(unix)]
    #[test]
    fn a_removal_the_directory_refuses_keeps_the_store_deletion() {
        use std::os::unix::fs::PermissionsExt;
        let c = checkout(&[("a.go", A), ("ro/b.go", B)]);
        commit(&c, vec![Proposed::delete("ro/b.go", Base::Blob(h(B)))]);
        let ro = c.src.join("ro");
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = reconcile(&c.conn, &c.src, None, None);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = r.unwrap();
        assert!(r.removed.is_empty());
        assert_eq!(r.unmaterialized.len(), 1, "{:?}", r.unmaterialized);
        assert_eq!(r.unmaterialized[0].0, "ro/b.go");
        assert!(r.problems().unwrap().contains("ro/b.go"));
        assert_eq!(stored(&c, "ro/b.go"), None, "not ingested back");
        assert_eq!(indexed(&c, "ro/b.go"), Some(h(B)), "tried again next time");

        let retried = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert_eq!(retried.removed, ["ro/b.go"]);
        assert_eq!(disk(&c, "ro/b.go"), None);
    }

    #[test]
    fn remove_from_refuses_a_path_outside_the_directory() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(dir.path().join("outside.go"), A).unwrap();
        for rel in ["../outside.go", "/etc/hosts", "", "./a.go"] {
            let err = remove_from(&src, rel).unwrap_err();
            assert!(format!("{err:#}").contains("refusing"), "{rel}: {err:#}");
        }
        assert!(dir.path().join("outside.go").exists());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path(), src.join("link")).unwrap();
            let err = remove_from(&src, "link/outside.go").unwrap_err();
            assert!(format!("{err:#}").contains("outside"), "{err:#}");
            assert!(dir.path().join("outside.go").exists());
        }
    }

    #[test]
    fn a_cold_reconcile_indexes_what_it_ingested_and_the_next_reads_nothing() {
        let c = checkout(&[("a.go", A), ("b.go", B)]);
        assert_eq!(indexed(&c, "a.go"), Some(h(A)));
        assert_eq!(indexed(&c, "b.go"), Some(h(B)));
        let again = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert_eq!(again.parse.as_ref().unwrap().unchanged, 2);
        assert_eq!(again.hashed, 0, "a file whose stat matches is not read");
        assert!(again.materialized.is_empty() && again.conflicts.is_empty());
        assert_eq!(again.problems(), None);
    }

    #[test]
    fn a_scoped_reconcile_materializes_the_store_and_ingests_the_directory() {
        let c = checkout(&[("a.go", A), ("b.go", B)]);
        commit_only(&c, "a.go", A2);
        std::fs::write(c.src.join("b.go"), B2).unwrap();

        let scope = ["a.go".to_string(), "b.go".to_string()];
        let r = reconcile(&c.conn, &c.src, None, Some(&scope)).unwrap();
        assert_eq!(r.materialized, ["a.go"]);
        assert_eq!(r.hashed, 2, "both files' stats moved, so both were read");
        assert_eq!(disk(&c, "a.go").as_deref(), Some(A2));
        assert_eq!(indexed(&c, "a.go"), Some(h(A2)));
        assert_eq!(r.parse.as_ref().unwrap().changed_files, ["b.go"]);
        assert_eq!(stored(&c, "b.go"), Some(h(B2)));
        assert_eq!(indexed(&c, "b.go"), Some(h(B2)));
        assert!(!staging_path(&c.src.join("a.go")).exists());

        // Nothing left to ingest: a scoped reconcile runs no parse.
        let quiet = reconcile(&c.conn, &c.src, None, Some(&scope)).unwrap();
        assert!(quiet.parse.is_none());
        assert!(quiet.materialized.is_empty());
    }

    #[test]
    fn a_conflict_keeps_the_store_through_a_whole_directory_pass() {
        let c = checkout(&[("a.go", A), ("b.go", B)]);
        commit_only(&c, "a.go", A2);
        std::fs::remove_file(c.src.join("a.go")).unwrap();

        let r = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert_eq!(
            r.conflicts,
            [Conflict {
                path: "a.go".to_string(),
                disk: None,
                stored: Some(file(A2)),
                index: Some(file(A)),
            }]
        );
        assert_eq!(
            r.parse.as_ref().unwrap().unchanged,
            2,
            "the kept file and b.go, each once"
        );
        assert_eq!(
            stored(&c, "a.go"),
            Some(h(A2)),
            "the store keeps the proposal"
        );
        assert_eq!(disk(&c, "a.go"), None, "the deletion is not undone");
        assert_eq!(indexed(&c, "a.go"), Some(h(A)));
        assert_eq!(conflict_paths(&c), ["a.go"]);
        let problems = r.problems().unwrap();
        assert!(
            problems.contains("'a.go' changed in the source directory (deleted)"),
            "{problems}"
        );

        // A second pass reports it again, once.
        let again = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert_eq!(again.conflicts.len(), 1);
        assert_eq!(conflict_paths(&c), ["a.go"]);

        // The directory comes to hold the stored bytes: converged.
        std::fs::write(c.src.join("a.go"), A2).unwrap();
        let settled = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert!(settled.conflicts.is_empty());
        assert!(settled.materialized.is_empty());
        assert!(conflict_paths(&c).is_empty());
        assert_eq!(indexed(&c, "a.go"), Some(h(A2)));
    }

    /// Bead `ley-line-open-bc7df6`: an empty file is checked out as a file.
    /// A cold checkout indexes it under BLAKE3(""); a proposed create of no
    /// bytes and a replace to no bytes each materialize a 0-byte file and
    /// advance the index; a file emptied in the directory is ingested.
    #[test]
    fn an_empty_file_is_checked_out_materialized_and_ingested() {
        let c = checkout(&[("a.go", A), ("e.go", ""), ("b.go", B)]);
        assert_eq!(stored(&c, "e.go"), Some(h("")));
        assert_eq!(indexed(&c, "e.go"), Some(h("")));
        assert_eq!(disk(&c, "e.go").as_deref(), Some(""));

        commit(
            &c,
            vec![
                Proposed::create("sub/new.txt", Vec::new()),
                Proposed::write("a.go", Base::Blob(h(A)), Vec::new()),
            ],
        );
        let r = reconcile(
            &c.conn,
            &c.src,
            None,
            Some(&scope(&["sub/new.txt", "a.go"])),
        )
        .unwrap();
        assert_eq!(r.materialized, ["a.go", "sub/new.txt"]);
        assert_eq!(r.problems(), None);
        for path in ["sub/new.txt", "a.go"] {
            let meta = std::fs::symlink_metadata(c.src.join(path)).unwrap();
            assert!(meta.is_file() && meta.len() == 0, "{path} is a 0-byte file");
            assert_eq!(indexed(&c, path), Some(h("")), "{path}");
            assert_eq!(stored(&c, path), Some(h("")), "{path}");
        }
        let quiet = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert!(
            quiet.materialized.is_empty() && quiet.conflicts.is_empty(),
            "the empty files agree on every side"
        );
        assert_eq!(quiet.parse.as_ref().unwrap().errors, 0);

        // Emptied in the directory: ingested, not skipped.
        std::fs::write(c.src.join("b.go"), "").unwrap();
        let r = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
        assert_eq!(stored(&c, "b.go"), Some(h("")));
        assert_eq!(indexed(&c, "b.go"), Some(h("")));
        // And from empty to bytes in the directory.
        std::fs::write(c.src.join("e.go"), B2).unwrap();
        reconcile(&c.conn, &c.src, None, None).unwrap();
        assert_eq!(stored(&c, "e.go"), Some(h(B2)));
    }

    /// The conflict check compares an empty file by its blob like any other:
    /// emptied in the directory while the store moved elsewhere is a
    /// conflict that keeps both sides; emptied on both sides converges.
    #[test]
    fn an_empty_side_of_a_checkout_conflict_is_compared_by_its_blob() {
        let c = checkout(&[("a.go", A), ("b.go", B)]);
        commit_only(&c, "a.go", A2);
        std::fs::write(c.src.join("a.go"), "").unwrap();
        commit_only(&c, "b.go", "");
        std::fs::write(c.src.join("b.go"), "").unwrap();

        let r = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert_eq!(
            r.conflicts,
            [Conflict {
                path: "a.go".to_string(),
                disk: Some(file("")),
                stored: Some(file(A2)),
                index: Some(file(A)),
            }]
        );
        assert_eq!(stored(&c, "a.go"), Some(h(A2)), "the store keeps its bytes");
        assert_eq!(
            disk(&c, "a.go").as_deref(),
            Some(""),
            "the directory keeps its"
        );
        assert_eq!(conflict_paths(&c), ["a.go"]);
        assert_eq!(indexed(&c, "b.go"), Some(h("")), "both emptied: converged");
        assert!(!r.materialized.contains(&"b.go".to_string()));

        // The store comes to hold the empty file too: converged.
        commit(
            &c,
            vec![Proposed::write("a.go", Base::Blob(h(A2)), Vec::new())],
        );
        let settled = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert!(settled.conflicts.is_empty());
        assert!(conflict_paths(&c).is_empty());
        assert_eq!(indexed(&c, "a.go"), Some(h("")));
    }

    #[test]
    fn a_crash_after_the_rename_converges_without_a_write() {
        let c = checkout(&[("a.go", A)]);
        commit_only(&c, "a.go", A2);
        std::fs::write(c.src.join("a.go"), A2).unwrap();
        let r = reconcile(&c.conn, &c.src, None, Some(&["a.go".to_string()])).unwrap();
        assert!(r.materialized.is_empty() && r.conflicts.is_empty());
        assert!(r.parse.is_none());
        assert_eq!(indexed(&c, "a.go"), Some(h(A2)));
    }

    /// Bead `ley-line-open-98d0c3`: a materialized file's bytes are ordered
    /// before its rename, the rename before the index row that records it,
    /// and the index commits once, after every file, without a flush of its
    /// own. The files of one pass are ordered together, and a directory once
    /// for all of them. Nothing on this path flushes the drive: the
    /// proposal's commit already did.
    #[test]
    fn a_materialized_file_is_ordered_before_its_rename_and_its_index_row() {
        use crate::durable::{Event, take_events};
        let c = checkout(&[("a.go", A), ("b.go", B)]);
        commit_only(&c, "a.go", A2);
        commit_only(&c, "b.go", B2);
        take_events();
        let r = reconcile(&c.conn, &c.src, None, Some(&scope(&["a.go", "b.go"]))).unwrap();
        assert_eq!(r.materialized, ["a.go", "b.go"]);
        let a = c.src.join("a.go");
        let b = c.src.join("b.go");
        assert_eq!(
            take_events(),
            [
                Event::Order(staging_path(&a)),
                Event::Order(staging_path(&b)),
                Event::Rename(a),
                Event::Rename(b),
                Event::Order(c.src.clone()),
                Event::Commit,
            ]
        );
        assert_eq!(indexed(&c, "a.go"), Some(h(A2)));
        assert_eq!(indexed(&c, "b.go"), Some(h(B2)));
        let level: i64 = c
            .conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        let before: i64 = {
            let fresh = Connection::open_in_memory().unwrap();
            fresh
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(level, before, "the connection's level is restored");
    }

    /// A removal is ordered before the index row that drops it.
    #[test]
    fn a_removal_is_ordered_before_its_index_row() {
        use crate::durable::{Event, take_events};
        let c = checkout(&[("a.go", A), ("b.go", B)]);
        propose(
            &c.conn,
            &Grant::Whole,
            vec![Proposed::delete("b.go", Base::Any)],
        )
        .unwrap();
        take_events();
        let r = reconcile(&c.conn, &c.src, None, Some(&scope(&["b.go"]))).unwrap();
        assert_eq!(r.removed, ["b.go"]);
        assert_eq!(take_events(), [Event::Order(c.src.clone()), Event::Commit]);
        assert_eq!(indexed(&c, "b.go"), None);
    }

    /// Why the index row must not be durable before the rename: an index
    /// that names the store's bytes over a directory that lost them reads as
    /// a person's edit, and reconcile ingests the old bytes, undoing the
    /// proposal. The ordering in [`write_file`] makes this state unreachable
    /// after a power loss; this test pins what it would cost.
    #[test]
    fn an_index_row_landed_ahead_of_its_rename_reads_as_an_edit() {
        let c = checkout(&[("a.go", A)]);
        commit_only(&c, "a.go", A2);
        // The rename was lost; the index row was not.
        set_index(&c.conn, "a.go", Some(file(A2))).unwrap();
        assert_eq!(disk(&c, "a.go").as_deref(), Some(A));
        reconcile(&c.conn, &c.src, None, None).unwrap();
        assert_eq!(stored(&c, "a.go"), Some(h(A)), "the proposal is undone");
    }

    /// A crash after the proposal's commit and before the file reached the
    /// directory: the directory still matches the index, the store moved,
    /// and the next reconcile writes the accepted bytes.
    #[test]
    fn a_crash_before_the_write_materializes_the_accepted_bytes_at_restart() {
        let c = checkout(&[("a.go", A)]);
        commit_only(&c, "a.go", A2);
        let restarted = Connection::open(c.src.parent().unwrap().join("live.db")).unwrap();
        let r = reconcile(&restarted, &c.src, None, None).unwrap();
        assert_eq!(r.materialized, ["a.go"]);
        assert_eq!(disk(&c, "a.go").as_deref(), Some(A2));
        assert_eq!(stored(&c, "a.go"), Some(h(A2)));
    }

    #[test]
    fn an_index_entry_with_no_file_on_either_side_is_dropped() {
        let c = checkout(&[("a.go", A)]);
        set_index(&c.conn, "gone.go", Some(file(B))).unwrap();
        reconcile(&c.conn, &c.src, None, None).unwrap();
        assert_eq!(indexed(&c, "gone.go"), None);
        assert_eq!(indexed(&c, "a.go"), Some(h(A)));
    }

    #[test]
    fn an_upgraded_arena_ingests_an_edit_made_while_it_was_down() {
        // A store parsed before the checkout index existed.
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.go"), A).unwrap();
        let conn = Connection::open(dir.path().join("live.db")).unwrap();
        crate::cmd_parse::parse_into_conn(&conn, &src, None, None).unwrap();
        assert!(!table_exists(&conn, "_checkout_index").unwrap());
        std::fs::write(src.join("a.go"), A3).unwrap();

        let r = reconcile(&conn, &src, None, None).unwrap();
        assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
        let c = Checkout {
            _dir: dir,
            src,
            conn,
        };
        assert_eq!(stored(&c, "a.go"), Some(h(A3)));
        assert_eq!(indexed(&c, "a.go"), Some(h(A3)));
    }

    /// ADR-0045 T3: `--language` narrows the projection, not the checkout:
    /// every file is stored and indexed, the other language unprojected.
    #[test]
    fn a_file_the_language_filter_skips_is_checked_out_and_not_projected() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.go"), A).unwrap();
        std::fs::write(src.join("x.py"), "x = 1\n").unwrap();
        let conn = Connection::open(dir.path().join("live.db")).unwrap();
        reconcile(&conn, &src, Some("go"), None).unwrap();
        let mut index: Vec<String> = hashes(&conn, "SELECT path, blob_hash FROM _checkout_index")
            .unwrap()
            .into_keys()
            .collect();
        index.sort();
        assert_eq!(index, ["a.go", "x.py"]);
        let projected: i64 = conn
            .query_row("SELECT count(*) FROM _source WHERE id = 'x.py'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(projected, 0);
    }

    /// A path out of the tree is not a checkout path: a reconcile scoped to
    /// it reads, parses and indexes nothing. A directory and a file over the
    /// parse size limit are entries like any other (ADR-0045 T1, T3).
    #[test]
    fn a_path_outside_the_checkout_is_left_alone_and_directories_are_entries() {
        let c = checkout(&[("a.go", A)]);
        let outside = c.src.parent().unwrap().join("escape.go");
        std::fs::write(&outside, A).unwrap();
        let r = reconcile(&c.conn, &c.src, None, Some(&["../escape.go".to_string()])).unwrap();
        assert!(r.parse.is_none(), "{:?}", r.parse);
        assert_eq!(r.hashed, 0);

        std::fs::create_dir_all(c.src.join("d.go")).unwrap();
        let limit = crate::cmd_parse::MAX_PARSE_FILE_SIZE as usize;
        let big = "x".repeat(limit + 1);
        std::fs::write(c.src.join("big.go"), &big).unwrap();
        let scope = ["d.go".to_string(), "big.go".to_string()];
        reconcile(&c.conn, &c.src, None, Some(&scope)).unwrap();
        assert_eq!(
            crate::tree::entry(&c.conn, "d.go").unwrap(),
            Some(Entry::Dir)
        );
        assert_eq!(stored(&c, "big.go"), Some(h(&big)));
        assert_eq!(indexed(&c, "big.go"), Some(h(&big)));
        let d = crate::tree::diagnostic(&c.conn, "big.go").unwrap().unwrap();
        assert!(!d.projected, "{d:?}");
    }

    /// An entry the store replaced by one of another kind is replaced in the
    /// directory: a file by a directory, a directory by a file, and a link to
    /// a directory by a directory, whose files must not land in the link's
    /// target.
    #[cfg(unix)]
    #[test]
    fn an_entry_that_changes_kind_is_replaced() {
        let c = checkout(&[("a.go", A), ("pkg/a.go", A), ("pkg/b.go", B)]);
        let land = |writes: Vec<Proposed>, whole: bool| {
            let paths: Vec<String> = writes.iter().map(|w| w.path.clone()).collect();
            propose(&c.conn, &Grant::Whole, writes).unwrap();
            let paths = (!whole).then_some(&paths[..]);
            reconcile(&c.conn, &c.src, None, paths).unwrap()
        };
        for whole in [false, true] {
            let link = Proposed::write_mode("link", Base::Absent, "pkg".into(), Mode::Symlink);
            assert_eq!(land(vec![link], whole).problems(), None);
            let r = land(
                vec![
                    Proposed::delete("link", Base::Any),
                    Proposed::create("link/a.go", A2.into()),
                    Proposed::delete("a.go", Base::Any),
                    Proposed::create("a.go/deep/b.go", B.into()),
                ],
                whole,
            );
            assert_eq!(r.problems(), None);
            assert_eq!(
                disk(&c, "pkg/a.go").as_deref(),
                Some(A),
                "the link's target"
            );
            assert_eq!(disk(&c, "link/a.go").as_deref(), Some(A2));
            assert_eq!(disk(&c, "a.go/deep/b.go").as_deref(), Some(B));
            // The store recorded it at its own path, though the link was
            // still there when it was parsed.
            let recorded: String = c
                .conn
                .query_row("SELECT path FROM _source WHERE id = 'link/a.go'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            let root = c.src.canonicalize().unwrap();
            assert_eq!(Path::new(&recorded), root.join("link/a.go"));

            // Back, and the other way round. A directory that holds a file
            // the store does not is kept, and said so, until it is empty.
            let mine = c.src.join("a.go/deep/.git");
            std::fs::create_dir(&mine).unwrap();
            let paths = ["a.go", "a.go/deep", "a.go/deep/b.go", "link", "link/a.go"];
            let paths = paths.map(String::from);
            let gone = vec![
                Proposed::delete("a.go/deep/b.go", Base::Any),
                Proposed::rmdir("a.go/deep"),
                Proposed::rmdir("a.go"),
                Proposed::delete("link/a.go", Base::Any),
                Proposed::rmdir("link"),
            ];
            propose(&c.conn, &Grant::Whole, gone).unwrap();
            let back = Proposed::create("a.go", A.into());
            propose(&c.conn, &Grant::Whole, vec![back]).unwrap();
            let scope = (!whole).then_some(&paths[..]);
            let why = reconcile(&c.conn, &c.src, None, scope).unwrap().problems();
            let why = why.unwrap();
            assert!(why.contains("'a.go'"), "{why}");
            assert!(mine.is_dir());
            std::fs::remove_dir(&mine).unwrap();
            let r = reconcile(&c.conn, &c.src, None, scope).unwrap();
            assert_eq!(r.problems(), None);
            assert_eq!(disk(&c, "a.go").as_deref(), Some(A));
            assert!(std::fs::symlink_metadata(c.src.join("link")).is_err());
            assert_eq!(stored(&c, "pkg/a.go"), Some(h(A)));
        }
        let quiet = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert!(quiet.problems().is_none() && quiet.materialized.is_empty());
    }

    /// What the directory could not be given stays in the store, through a
    /// whole pass as through a scoped one, and lands once it can.
    #[cfg(unix)]
    #[test]
    fn an_entry_the_directory_refuses_stays_in_the_store() {
        use std::os::unix::fs::PermissionsExt;
        for whole in [false, true] {
            let c = checkout(&[("sub/a.go", A), ("b.go", B)]);
            let writable = |yes: bool| {
                let mode = if yes { 0o755 } else { 0o555 };
                std::fs::set_permissions(c.src.join("sub"), std::fs::Permissions::from_mode(mode))
                    .unwrap();
            };
            let writes = vec![
                Proposed::write("sub/a.go", Base::Any, A2.into()),
                Proposed::create("sub/new.go", B2.into()),
                Proposed::mkdir("sub/dir"),
            ];
            let scope: Vec<String> = writes.iter().map(|w| w.path.clone()).collect();
            propose(&c.conn, &Grant::Whole, writes).unwrap();
            writable(false);
            if std::fs::write(c.src.join("sub/probe"), "").is_ok() {
                writable(true);
                eprintln!("SKIPPED (NOT a pass): this user writes to a read-only directory");
                return;
            }
            let scope = (!whole).then_some(&scope[..]);
            for _ in 0..2 {
                let r = reconcile(&c.conn, &c.src, None, scope).unwrap();
                assert_eq!(r.unmaterialized.len(), 3, "whole {whole}: {r:?}");
                assert_eq!(stored(&c, "sub/a.go"), Some(h(A2)), "whole {whole}: {r:?}");
                assert_eq!(stored(&c, "sub/new.go"), Some(h(B2)), "whole {whole}");
                assert_eq!(
                    crate::tree::entry(&c.conn, "sub/dir").unwrap(),
                    Some(Entry::Dir)
                );
            }
            writable(true);
            let r = reconcile(&c.conn, &c.src, None, scope).unwrap();
            assert_eq!(r.problems(), None);
            assert_eq!(disk(&c, "sub/a.go").as_deref(), Some(A2));
            assert_eq!(disk(&c, "sub/new.go").as_deref(), Some(B2));
            assert!(c.src.join("sub/dir").is_dir());
        }
    }

    /// The store made a directory a file, and the reverse, while the
    /// directory holds something of its own there: each side keeps what it
    /// has, both are named, and neither pass puts one in the other's place.
    #[cfg(unix)]
    #[test]
    fn an_entry_of_each_kind_at_one_path_keeps_both_sides() {
        for whole in [false, true] {
            let c = checkout(&[("pkg/a.go", A), ("b.go", B)]);
            let writes = vec![
                Proposed::delete("pkg/a.go", Base::Any),
                Proposed::rmdir("pkg"),
                Proposed::delete("b.go", Base::Any),
                Proposed::create("b.go/new.go", B2.into()),
            ];
            propose(&c.conn, &Grant::Whole, writes).unwrap();
            let file = Proposed::create("pkg", "a file\n".into());
            propose(&c.conn, &Grant::Whole, vec![file]).unwrap();
            std::fs::write(c.src.join("pkg/mine.go"), A3).unwrap();
            std::fs::create_dir(c.src.join("pkg/own")).unwrap();
            std::fs::write(c.src.join("b.go"), A3).unwrap();
            let held = crate::tree::entries(&c.conn).unwrap();
            let scope = [
                "b.go",
                "b.go/new.go",
                "pkg",
                "pkg/a.go",
                "pkg/mine.go",
                "pkg/own",
            ];
            let scope = scope.map(String::from);
            let scope = (!whole).then_some(&scope[..]);
            for _ in 0..2 {
                let r = reconcile(&c.conn, &c.src, None, scope).unwrap();
                let why = r.problems().unwrap();
                for named in ["'pkg'", "'pkg/mine.go'", "'pkg/own'", "'b.go'"] {
                    assert!(why.contains(named), "whole {whole}: {named}: {why}");
                }
                assert!(why.contains("the store holds 'pkg' as a file"), "{why}");
                let now = crate::tree::entries(&c.conn).unwrap();
                assert_eq!(now, held, "whole {whole}: {r:?}");
                assert_eq!(disk(&c, "pkg/mine.go").as_deref(), Some(A3));
                assert_eq!(disk(&c, "b.go").as_deref(), Some(A3));
                let projected: Vec<String> = c
                    .conn
                    .prepare("SELECT id FROM _source ORDER BY id")
                    .unwrap()
                    .query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                assert_eq!(projected, ["b.go/new.go"], "whole {whole}: {r:?}");
            }
            // The author clears the way: the store's side lands.
            std::fs::remove_dir_all(c.src.join("pkg")).unwrap();
            std::fs::remove_file(c.src.join("b.go")).unwrap();
            for rel in ["pkg", "b.go", "b.go/new.go"] {
                set_index(&c.conn, rel, None).unwrap();
            }
            let r = reconcile(&c.conn, &c.src, None, scope).unwrap();
            assert_eq!(r.problems(), None, "whole {whole}");
            assert_eq!(disk(&c, "pkg").as_deref(), Some("a file\n"));
            assert_eq!(disk(&c, "b.go/new.go").as_deref(), Some(B2));
        }
    }

    /// A new file directly beneath a file the directory made a directory is
    /// the directory's change, and is taken in.
    #[test]
    fn a_file_the_directory_made_a_directory_takes_its_files_in() {
        for whole in [false, true] {
            let c = checkout(&[("b.go", B)]);
            std::fs::remove_file(c.src.join("b.go")).unwrap();
            std::fs::create_dir(c.src.join("b.go")).unwrap();
            std::fs::write(c.src.join("b.go/a.go"), A).unwrap();
            let scope = ["b.go", "b.go/a.go"].map(String::from);
            let scope = (!whole).then_some(&scope[..]);
            let r = reconcile(&c.conn, &c.src, None, scope).unwrap();
            assert_eq!(r.problems(), None, "whole {whole}: {r:?}");
            assert_eq!(stored(&c, "b.go/a.go"), Some(h(A)), "whole {whole}");
            assert_eq!(
                crate::tree::entry(&c.conn, "b.go").unwrap(),
                Some(Entry::Dir)
            );
        }
    }

    /// A store with nothing in it yet, its tables included, takes in a path
    /// below a directory.
    #[test]
    fn a_scoped_pass_fills_an_empty_store() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/a.go"), A).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        let r = reconcile(&conn, dir.path(), None, Some(&["sub/a.go".to_string()])).unwrap();
        assert_eq!(r.problems(), None);
        assert_eq!(
            crate::tree::entry(&conn, "sub/a.go")
                .unwrap()
                .unwrap()
                .blob(),
            Some(h(A))
        );
        assert_eq!(index_entry(&conn, "sub").unwrap(), Some(Entry::Dir));
    }

    /// One file written as a pass writes it: staged, then put in place.
    fn write_into(dir: &Path, rel: &str, bytes: &[u8], mode: Mode) -> Result<PathBuf> {
        let staged = stage(dir, rel, bytes, mode)?;
        let one = (rel.to_string(), file("x"), staged);
        let (_, _, landed) = land(dir, vec![one]).pop().unwrap();
        landed
    }

    /// A pass over more files than it holds open puts each in its place, and
    /// orders the directory once however many went into it.
    #[test]
    fn a_pass_over_many_files_lands_them_all() {
        use crate::durable::{Event, take_events};
        let c = checkout(&[("a.go", A)]);
        let names: Vec<String> = (0..OPEN_AT_ONCE + 5)
            .map(|i| format!("m/f{i:03}.txt"))
            .collect();
        let writes = names
            .iter()
            .map(|name| Proposed::create(name.as_str(), name.clone().into_bytes()));
        propose(&c.conn, &Grant::Whole, writes.collect()).unwrap();
        take_events();
        let mut scope = names.clone();
        scope.push("m".to_string());
        let r = reconcile(&c.conn, &c.src, None, Some(&scope)).unwrap();
        assert_eq!(r.materialized.len(), scope.len(), "{r:?}");
        for name in &names {
            assert_eq!(disk(&c, name).as_ref(), Some(name));
            assert_eq!(indexed(&c, name), Some(h(name)));
        }
        let of_dir = |dir: PathBuf| {
            let mut events = take_events();
            events.retain(|event| *event == Event::Order(dir.clone()));
            events.len()
        };
        assert_eq!(of_dir(c.src.join("m")), 1);
    }

    /// A directory that cannot be ordered to the disk keeps the index where
    /// it was for everything that changed in it, and only for that.
    #[test]
    fn a_directory_that_cannot_be_ordered_advances_nothing_in_it() {
        let dir = TempDir::new().unwrap();
        let here = dir.path().to_path_buf();
        let gone = here.join("gone");
        let mut applied = Applied::default();
        applied.add("b.go".into(), Some(file(B)), Ok(here.clone()));
        applied.add("a.go".into(), None, Ok(here.clone()));
        applied.add("gone/c.go".into(), Some(file(A)), Ok(gone.clone()));
        // What was removed with its directory is as gone as it is.
        applied.add("gone/d.go".into(), None, Ok(gone));
        let (advanced, refused) = applied.ordered(&here);
        let advanced: Vec<_> = advanced.iter().map(|(rel, _)| rel.as_str()).collect();
        assert_eq!(advanced, ["a.go", "b.go", "gone/d.go"]);
        let refused: Vec<_> = refused
            .iter()
            .map(|(rel, held, _)| (rel.as_str(), *held))
            .collect();
        assert_eq!(refused, [("gone/c.go", Some(file(A)))]);
    }

    /// What was removed with its directory is gone only once that directory's
    /// removal is on the disk, which the one it was in says: not one that a
    /// link in its place leads to, nor whatever took its name.
    #[cfg(unix)]
    #[test]
    fn what_went_with_its_directory_waits_for_the_one_above() {
        use crate::durable::{Event, take_events};
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let top = dir.path().join("top");
        std::fs::create_dir_all(dir.path().join("other/deep")).unwrap();
        std::fs::create_dir(&top).unwrap();
        std::os::unix::fs::symlink("../other", top.join("link")).unwrap();
        std::fs::write(top.join("file"), "").unwrap();
        let ordered = || {
            let mut applied = Applied::default();
            for rel in ["top/link/deep", "top/file", "top/gone/deep"] {
                applied.add(format!("{rel}/a.go"), None, Ok(dir.path().join(rel)));
            }
            take_events();
            let (advanced, refused) = applied.ordered(dir.path());
            (advanced.len(), refused.len(), take_events())
        };
        assert_eq!(ordered(), (3, 0, vec![Event::Order(top.clone())]));

        // It takes names away, and cannot be opened to be ordered.
        let mode = |bits| std::fs::set_permissions(&top, std::fs::Permissions::from_mode(bits));
        mode(0o300).unwrap();
        if std::fs::File::open(&top).is_ok() {
            eprintln!("SKIPPED (NOT a pass): this user reads an unreadable directory");
            return;
        }
        let refused = ordered();
        mode(0o755).unwrap();
        assert_eq!(refused, (0, 3, vec![]));
    }

    /// The old entry of another kind stays until the new one is ready to take
    /// its place.
    #[cfg(unix)]
    #[test]
    fn an_entry_of_another_kind_goes_just_before_its_successor_comes() {
        let c = checkout(&[("keep.go", A)]);
        let at = c.src.join("x");
        std::fs::create_dir(&at).unwrap();
        for mode in [Mode::Regular, Mode::Symlink] {
            let missing = Entry::File {
                mode,
                blob: h("not in the store"),
            };
            assert!(materialize_entry(&c.conn, &c.src, "x", missing).is_err());
            assert!(at.is_dir(), "{mode:?}");
        }
        let staged = stage(&c.src, "x", b"file", Mode::Regular).unwrap();
        assert!(at.is_dir());
        let landed = land(&c.src, vec![("x".into(), file("file"), staged)]);
        assert!(landed[0].2.is_ok());
        assert_eq!(disk(&c, "x").as_deref(), Some("file"));
    }

    /// Nothing is written, made, linked or removed through a link beneath
    /// the directory, wherever it leads.
    #[cfg(unix)]
    #[test]
    fn a_path_beneath_a_link_is_refused_by_every_verb() {
        let c = checkout(&[("other/a.go", A)]);
        std::os::unix::fs::symlink("other", c.src.join("pkg")).unwrap();
        let refused = [
            write_into(&c.src, "pkg/a.go", A2.as_bytes(), Mode::Regular),
            make_dir(&c.src, "pkg/deep/dir"),
            link_into(&c.src, "pkg/l", b"a.go"),
            remove_from(&c.src, "pkg/a.go"),
        ];
        for (verb, r) in ["write", "make", "link", "remove"].iter().zip(refused) {
            let why = format!("{:#}", r.unwrap_err());
            assert!(why.contains(&format!("refusing to {verb}")), "{why}");
            assert!(why.contains("'pkg' is a link"), "{why}");
        }
        let left: Vec<_> = std::fs::read_dir(c.src.join("other")).unwrap().collect();
        assert_eq!(left.len(), 1);
        assert_eq!(disk(&c, "other/a.go").as_deref(), Some(A));
    }

    /// The same change made in the directory reaches the store the same way
    /// from a scoped pass as from a whole one: the paths beneath an entry
    /// that is no longer a directory are gone. A proposal to one of them is a
    /// conflict, and is not written through the link that is there now.
    #[cfg(unix)]
    #[test]
    fn a_directory_replaced_on_disk_takes_its_paths_with_it() {
        for whole in [false, true] {
            for link in [false, true] {
                let c = checkout(&[("pkg/a.go", A), ("pkg/b.go", B), ("other/a.go", A)]);
                let new = Proposed::write("pkg/a.go", Base::Any, A2.into());
                propose(&c.conn, &Grant::Whole, vec![new]).unwrap();
                std::fs::remove_dir_all(c.src.join("pkg")).unwrap();
                if link {
                    std::os::unix::fs::symlink("other", c.src.join("pkg")).unwrap();
                } else {
                    std::fs::write(c.src.join("pkg"), "a file\n").unwrap();
                }
                let scope: Vec<String> = ["pkg", "pkg/a.go", "pkg/b.go"].map(String::from).into();
                let paths = (!whole).then_some(&scope[..]);
                let r = reconcile(&c.conn, &c.src, None, paths).unwrap();
                let said = format!("whole {whole}, link {link}: {r:?}");
                assert_eq!(r.conflicts.len(), 1, "{said}");
                assert_eq!(r.conflicts[0].path, "pkg/a.go", "{said}");
                assert_eq!(r.conflicts[0].disk, None, "{said}");
                assert_eq!(disk(&c, "other/a.go").as_deref(), Some(A), "{said}");
                assert_eq!(stored(&c, "pkg/b.go"), None, "{said}");

                // The author takes the deletion: the store follows the disk.
                propose(
                    &c.conn,
                    &Grant::Whole,
                    vec![Proposed::delete("pkg/a.go", Base::Any)],
                )
                .unwrap();
                let r = reconcile(&c.conn, &c.src, None, paths).unwrap();
                let said = format!("whole {whole}, link {link}: {r:?}");
                assert_eq!(r.problems(), None, "{said}");
                let held = crate::tree::entries(&c.conn).unwrap();
                let held: Vec<&str> = held.keys().map(String::as_str).collect();
                assert_eq!(held, ["other", "other/a.go", "pkg"], "{said}");
                assert!(
                    matches!(
                        crate::tree::entry(&c.conn, "pkg").unwrap(),
                        Some(Entry::File { mode, .. }) if (mode == Mode::Symlink) == link
                    ),
                    "{said}"
                );
            }
        }
    }

    /// ADR-0045 T7: the checkout carries modes, symlinks and directories in
    /// both directions, and its index records them.
    #[cfg(unix)]
    #[test]
    fn checkout_materializes_modes_symlinks_and_empty_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let c = checkout(&[("a.go", A), ("b.go", B)]);
        let tree = |writes: Vec<Proposed>| propose(&c.conn, &Grant::Whole, writes).unwrap();
        tree(vec![
            Proposed::write_mode("a.go", Base::Blob(h(A)), A.into(), Mode::Executable),
            Proposed::write_mode("link", Base::Absent, "a.go".into(), Mode::Symlink),
            Proposed::mkdir("empty/inner"),
            Proposed::create("notes.txt", "n\n".into()),
        ]);
        let paths = scope(&["a.go", "link", "empty", "empty/inner", "notes.txt"]);
        let r = reconcile(&c.conn, &c.src, None, Some(&paths)).unwrap();
        assert_eq!(r.problems(), None);
        let mode_of = |rel: &str| {
            std::fs::symlink_metadata(c.src.join(rel))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode_of("a.go") & 0o111, 0o111, "a.go is executable");
        assert_eq!(
            std::fs::read_link(c.src.join("link")).unwrap(),
            Path::new("a.go")
        );
        assert!(c.src.join("empty/inner").is_dir());
        assert_eq!(disk(&c, "notes.txt").as_deref(), Some("n\n"));
        let index = index_entries(&c.conn).unwrap();
        assert_eq!(
            index["a.go"],
            Entry::File {
                mode: Mode::Executable,
                blob: h(A)
            }
        );
        assert_eq!(
            index["link"],
            Entry::File {
                mode: Mode::Symlink,
                blob: h("a.go")
            }
        );
        assert_eq!(index["empty/inner"], Entry::Dir);
        // Nothing left to do, and a whole pass reads nothing back.
        let quiet = reconcile(&c.conn, &c.src, None, None).unwrap();
        assert!(
            quiet.materialized.is_empty() && quiet.conflicts.is_empty(),
            "{quiet:?}"
        );

        // The store removes the directory and the link, and clears the bit.
        tree(vec![
            Proposed::rmdir("empty/inner"),
            Proposed::delete("link", Base::Any),
            Proposed::write_mode("a.go", Base::Any, A.into(), Mode::Regular),
        ]);
        let r = reconcile(&c.conn, &c.src, None, Some(&paths)).unwrap();
        assert_eq!(r.problems(), None);
        assert!(!c.src.join("empty/inner").exists() && c.src.join("empty").is_dir());
        assert!(std::fs::symlink_metadata(c.src.join("link")).is_err());
        assert_eq!(mode_of("a.go") & 0o111, 0);

        // Execute bits follow the read bits (git's rule): a file only its
        // owner reads becomes executable by its owner only; a new file
        // created executable is executable.
        std::fs::set_permissions(c.src.join("b.go"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        reconcile(&c.conn, &c.src, None, None).unwrap();
        tree(vec![
            Proposed::write_mode("b.go", Base::Any, B.into(), Mode::Executable),
            Proposed::write_mode(
                "new.sh",
                Base::Absent,
                "#!/bin/sh\n".into(),
                Mode::Executable,
            ),
        ]);
        reconcile(&c.conn, &c.src, None, Some(&scope(&["b.go", "new.sh"]))).unwrap();
        assert_eq!(mode_of("b.go"), 0o700);
        assert_eq!(mode_of("new.sh") & 0o111, 0o111);
        tree(vec![Proposed::write_mode(
            "b.go",
            Base::Any,
            B.into(),
            Mode::Regular,
        )]);
        reconcile(&c.conn, &c.src, None, Some(&scope(&["b.go"]))).unwrap();
        assert_eq!(mode_of("b.go"), 0o600);

        // The directory side: a mode, a link and a directory are ingested.
        std::fs::set_permissions(c.src.join("b.go"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::os::unix::fs::symlink("b.go", c.src.join("l2")).unwrap();
        std::fs::create_dir_all(c.src.join("made")).unwrap();
        reconcile(&c.conn, &c.src, None, None).unwrap();
        assert_eq!(
            crate::tree::entry(&c.conn, "b.go").unwrap(),
            Some(Entry::File {
                mode: Mode::Executable,
                blob: h(B)
            })
        );
        assert_eq!(
            crate::tree::entry(&c.conn, "l2").unwrap(),
            Some(Entry::File {
                mode: Mode::Symlink,
                blob: h("b.go")
            })
        );
        assert_eq!(
            crate::tree::entry(&c.conn, "made").unwrap(),
            Some(Entry::Dir)
        );
    }

    #[test]
    fn a_file_at_the_parse_size_limit_is_checked_out() {
        let limit = crate::cmd_parse::MAX_PARSE_FILE_SIZE as usize;
        let mut text = String::from("package a\n//");
        text.push_str(&"x".repeat(limit - text.len() - 1));
        text.push('\n');
        assert_eq!(text.len(), limit);
        let c = checkout(&[("big.go", &text)]);
        assert_eq!(indexed(&c, "big.go"), Some(h(&text)));
    }

    #[test]
    fn write_into_refuses_a_path_outside_the_directory() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        for rel in ["../outside/a.go", "/etc/a.go", "", "./a.go"] {
            let err = write_into(&src, rel, b"x", Mode::Regular).unwrap_err();
            assert!(format!("{err:#}").contains("refusing"), "{rel}: {err:#}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, src.join("link")).unwrap();
            let err = write_into(&src, "link/a.go", b"x", Mode::Regular).unwrap_err();
            assert!(format!("{err:#}").contains("outside"), "{err:#}");
            let err = write_into(&src, "link/deeper/a.go", b"x", Mode::Regular).unwrap_err();
            assert!(format!("{err:#}").contains("outside"), "{err:#}");
            assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        }
    }

    #[test]
    fn write_into_creates_directories_and_keeps_permissions() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().to_path_buf();
        write_into(&src, "new/dir/c.go", b"package c\n", Mode::Regular).unwrap();
        assert_eq!(
            std::fs::read(src.join("new/dir/c.go")).unwrap(),
            b"package c\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = src.join("run.sh");
            std::fs::write(&script, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            write_into(&src, "run.sh", b"#!/bin/sh\necho\n", Mode::Executable).unwrap();
            let mode = || std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(), 0o755);
            // The mode is git's: who may read and write it stays the file's.
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
            write_into(&src, "run.sh", b"#!/bin/sh\n", Mode::Regular).unwrap();
            assert_eq!(mode(), 0o640);

            // A file written over a symlink is a new regular file: it does
            // not take the link's permissions (`lrwxr-xr-x`).
            std::fs::write(src.join("plain"), "p\n").unwrap();
            std::fs::set_permissions(src.join("plain"), std::fs::Permissions::from_mode(0o644))
                .unwrap();
            std::os::unix::fs::symlink("plain", src.join("over")).unwrap();
            write_into(&src, "over", b"x\n", Mode::Regular).unwrap();
            let over = std::fs::symlink_metadata(src.join("over")).unwrap();
            assert!(over.is_file());
            assert_eq!(over.permissions().mode() & 0o111, 0, "not executable");
        }
    }

    #[test]
    fn a_failed_write_leaves_no_staged_file() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().to_path_buf();
        // A directory where the file goes: the rename over it fails.
        std::fs::create_dir_all(src.join("a.go/inner")).unwrap();
        assert!(write_into(&src, "a.go", b"package a\n", Mode::Regular).is_err());
        assert!(!staging_path(&src.join("a.go")).exists());
    }

    #[test]
    fn the_staging_path_is_a_hidden_sibling() {
        assert_eq!(
            staging_path(Path::new("/w/src/pkg/a.go")),
            PathBuf::from("/w/src/pkg/.a.go.leyline-checkout")
        );
    }

    // ── path aliasing (bead `ley-line-open-23a26c`) ─────────────────────

    fn aliases_of(
        c: &Checkout,
        fold: alias::Fold,
        writes: &[Proposed],
    ) -> Option<(String, String)> {
        match refuse_aliases(&c.conn, &c.src, fold, writes) {
            Ok(()) => None,
            Err(e) => match e.downcast_ref::<crate::source_write::Refusal>() {
                Some(crate::source_write::Refusal::AliasesExisting { path, other }) => {
                    Some((path.clone(), other.clone()))
                }
                _ => panic!("an untyped refusal: {e:#}"),
            },
        }
    }

    fn new_file(path: &str) -> Proposed {
        Proposed::create(path, b"x\n".to_vec())
    }

    /// The checkout's own listing and store, under a folding rule given to
    /// it rather than probed, so this runs alike on every file system: a
    /// create that folds onto a file or directory of the checkout is refused
    /// typed, naming both paths as the directory spells them; a path the
    /// store holds and a case-only rename are not aliases; and a rule that
    /// folds nothing refuses nothing.
    #[test]
    fn a_create_the_checkout_folds_onto_an_entry_is_refused_typed() {
        let c = checkout(&[("README.md", A), ("docs/a.md", B)]);
        let apfs = alias::Fold {
            case: true,
            normalization: true,
        };
        let pair = |a: &str, b: &str| Some((a.to_string(), b.to_string()));
        assert_eq!(
            aliases_of(&c, apfs, &[new_file("Readme.md")]),
            pair("Readme.md", "README.md")
        );
        assert_eq!(
            aliases_of(&c, apfs, &[new_file("Docs/b.md")]),
            pair("Docs/b.md", "docs")
        );
        assert_eq!(
            aliases_of(&c, apfs, &[new_file("New.md"), new_file("new.md")]),
            pair("new.md", "New.md")
        );
        assert_eq!(
            aliases_of(&c, alias::Fold::NONE, &[new_file("Readme.md")]),
            None
        );
        assert_eq!(aliases_of(&c, apfs, &[new_file("docs/b.md")]), None);
        assert_eq!(
            aliases_of(
                &c,
                apfs,
                &[
                    Proposed::delete("README.md", Base::Blob(h(A))),
                    new_file("Readme.md"),
                ]
            ),
            None,
            "a case-only rename aliases only what it deletes"
        );
        // A store that already holds the second spelling (proposed with no
        // checkout check): a write to it is its own name.
        propose(&c.conn, &Grant::Whole, vec![new_file("Readme.md")]).unwrap();
        assert_eq!(
            aliases_of(
                &c,
                apfs,
                &[Proposed::write("Readme.md", Base::Any, b"y\n".to_vec())]
            ),
            None
        );
    }

    /// Before a store exists nothing is stored, and a create is checked
    /// against the directory alone.
    #[test]
    fn a_checkout_without_a_store_checks_the_directory() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("README.md"), A).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        let fold = alias::Fold {
            case: true,
            normalization: false,
        };
        assert!(refuse_aliases(&conn, dir.path(), fold, &[new_file("Readme.md")]).is_err());
        assert!(refuse_aliases(&conn, dir.path(), fold, &[new_file("Other.md")]).is_ok());
    }
}
