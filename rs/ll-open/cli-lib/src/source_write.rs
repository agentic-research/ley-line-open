//! ADR-0040 D3 — the one write path (bead `ley-line-open-f2ffbd`), and the
//! proposal it is the one-file case of (ADR-0042 P1-P2).
//!
//! `propose(grant, writes)` is the only way a file's bytes change, a file
//! is created, or a file is deleted in an arena; `write(grant, path,
//! bytes)` is its one-file, unchecked replace. A proposal is refused whole
//! before anything is touched when a path is outside the grant, a path
//! moved since its author read it (its [`Base`]), or a file does not parse;
//! otherwise every written file is handed to the cold parse, and every
//! deleted file's rows are swept, in one pass and one transaction, so the
//! proposal lands exactly what a cold parse of the resulting tree lands:
//!
//! - the bytes in `source_blobs` under their hash, and `_source.content_hash`
//!   naming that row (bead `0d3b72`);
//! - `_ast` rows pointing at their subtree (`content_id`, projection-v10),
//!   their `node_content` / `node_edge` rows,
//!   `node_defs` / `node_refs` (bead `143f17`);
//! - `storeRoot` recomputed from the committed `_tree` and stamped into the
//!   sibling head when the arena is file-backed (D1; ADR-0047 D-ii).
//!
//! Publication stays with the caller: the daemon (its socket's `propose`, a
//! guest's share and the host mount alike) snapshots to the arena after the
//! commit, and `leyline splice` writes a file-backed database in place.
//!
//! The bytes land in the arena only; this module never writes a file. A
//! daemon with a source directory materializes accepted writes into it
//! after they commit, and reconciles the directory against the store at
//! startup and on every change, so a later parse of the directory does not
//! replace an accepted write with older bytes from disk
//! ([`crate::checkout`], bead `ley-line-open-60f39f`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use leyline_core::Hash;
use rusqlite::{Connection, OptionalExtension};

use crate::tree::Entry;
pub use crate::tree::Mode;

/// The paths a writer may change: ADR-0029's sub-manifest of paths, the
/// ring-2 slice grant. `Whole` is the grant the arena's owner holds — the
/// daemon over its own source tree and `leyline splice` over a database the
/// caller names.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Grant {
    Whole,
    Paths(BTreeSet<String>),
    /// Exact files and whole directory trees: an execution/v1
    /// `WorkspaceGrant.writeScope` (bead `ley-line-open-483134`). `trees`
    /// holds each directory's path with no trailing `/`; a tree covers every
    /// path beneath it, at any depth, whether or not it exists yet.
    Scoped {
        files: BTreeSet<String>,
        trees: BTreeSet<String>,
    },
}

/// Whether `path` lies strictly beneath the directory `dir`.
fn beneath(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
}

impl Grant {
    /// The grant an execution/v1 `writeScope` names. The single entry `/` is
    /// the whole tree; an entry ending in `/` is a directory tree; any other
    /// entry is one file. No entries grants nothing. Authorization has
    /// already held the entries to that grammar
    /// (`leyline_runtime::authorization`), so nothing is interpreted here.
    pub fn from_write_scope(entries: &[String]) -> Self {
        if entries.iter().any(|entry| entry == "/") {
            return Grant::Whole;
        }
        let (mut files, mut trees) = (BTreeSet::new(), BTreeSet::new());
        for entry in entries {
            match entry.strip_suffix('/') {
                Some(tree) => trees.insert(tree.to_owned()),
                None => files.insert(entry.clone()),
            };
        }
        Grant::Scoped { files, trees }
    }

    /// Whether `path` (a `_source.id`, the file's path relative to the
    /// tree root) is inside this grant.
    pub fn covers(&self, path: &str) -> bool {
        match self {
            Grant::Whole => true,
            Grant::Paths(paths) => paths.contains(path),
            Grant::Scoped { files, trees } => {
                files.contains(path) || trees.iter().any(|tree| beneath(path, tree))
            }
        }
    }

    /// Whether the directory `dir` is inside this grant: the whole tree, a
    /// granted path under it, or, for a scoped grant, a granted tree or a
    /// directory beneath one.
    pub fn covers_dir(&self, dir: &str) -> bool {
        match self {
            Grant::Whole => true,
            Grant::Paths(paths) => {
                let prefix = format!("{dir}/");
                paths.iter().any(|p| p.starts_with(&prefix))
            }
            Grant::Scoped { files, trees } => {
                files.iter().any(|file| beneath(file, dir))
                    || trees
                        .iter()
                        .any(|tree| tree == dir || beneath(dir, tree) || beneath(tree, dir))
            }
        }
    }

    /// Whether the directory `dir` may be removed (or moved away) under this
    /// grant. A scoped grant may make the directories on the way to what it
    /// names ([`Grant::covers_dir`]) and may not take one away: only a
    /// granted tree, or a directory beneath one, is its to remove. The other
    /// grants keep `covers_dir`'s rule.
    pub fn covers_rmdir(&self, dir: &str) -> bool {
        match self {
            Grant::Whole | Grant::Paths(_) => self.covers_dir(dir),
            Grant::Scoped { trees, .. } => {
                trees.iter().any(|tree| tree == dir || beneath(dir, tree))
            }
        }
    }
}

/// What a write produced.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Written {
    /// The `source_blobs` key of the bytes, now `_source.content_hash`.
    pub source_blob_hash: Hash,
    /// The arena's `storeRoot` after the write.
    pub store_root: Hash,
    /// See [`Accepted::post_commit_error`].
    pub post_commit_error: Option<String>,
}

/// What a proposal's author read at a path, checked before the proposal is
/// applied (ADR-0042 P2).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Base {
    /// No check: the write replaces, or the delete removes, whatever the
    /// file holds. What a writer that read nothing first (a splice of known
    /// bytes) uses.
    Any,
    /// The `source_blobs` hash of the file's bytes when the author read
    /// them. The proposal is refused unless the file still holds them.
    Blob(Hash),
    /// The author read no file at the path: the write creates it. The
    /// proposal is refused unless the path still holds no file.
    Absent,
}

/// What a proposal does at one path (ADR-0042 P1a, ADR-0045 T4).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Change {
    /// The file's new bytes: a replace, or a create when the base is
    /// [`Base::Absent`]. `mode: None` keeps the entry's mode (a create is
    /// regular); a symlink's bytes are its target.
    Write { bytes: Vec<u8>, mode: Option<Mode> },
    /// The file leaves the store, with every row its parse produced. Its
    /// directories stay.
    Delete,
    /// A directory entry, with its missing parents. Its base is
    /// [`Base::Absent`].
    Mkdir,
    /// A directory entry leaves; nothing may remain under it once the
    /// proposal's other changes apply. Its base is [`Base::Any`].
    Rmdir,
}

/// One path a proposal changes: its `_tree` path, the base its author read,
/// and the change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Proposed {
    pub path: String,
    pub base: Base,
    pub change: Change,
}

impl Proposed {
    /// The file at `path` holds `bytes`: a replace against `base`, or a
    /// create when `base` is [`Base::Absent`]. The entry keeps its mode.
    pub fn write(path: impl Into<String>, base: Base, bytes: Vec<u8>) -> Self {
        Proposed {
            path: path.into(),
            base,
            change: Change::Write { bytes, mode: None },
        }
    }

    /// [`Proposed::write`] that also sets the entry's mode: `chmod` is a
    /// write of the current bytes with a new mode, and a symlink is a write
    /// of its target with [`Mode::Symlink`].
    pub fn write_mode(path: impl Into<String>, base: Base, bytes: Vec<u8>, mode: Mode) -> Self {
        Proposed {
            path: path.into(),
            base,
            change: Change::Write {
                bytes,
                mode: Some(mode),
            },
        }
    }

    /// A new file at `path` holding `bytes`.
    pub fn create(path: impl Into<String>, bytes: Vec<u8>) -> Self {
        Proposed::write(path, Base::Absent, bytes)
    }

    /// The file at `path` leaves the store, if it still holds `base`.
    pub fn delete(path: impl Into<String>, base: Base) -> Self {
        Proposed {
            path: path.into(),
            base,
            change: Change::Delete,
        }
    }

    /// A new directory at `path`.
    pub fn mkdir(path: impl Into<String>) -> Self {
        Proposed {
            path: path.into(),
            base: Base::Absent,
            change: Change::Mkdir,
        }
    }

    /// The directory at `path` leaves the store.
    pub fn rmdir(path: impl Into<String>) -> Self {
        Proposed {
            path: path.into(),
            base: Base::Any,
            change: Change::Rmdir,
        }
    }
}

/// A path that moved since its author read it: one entry of
/// [`Refusal::Stale`]. `None` is "no file": a create's base, or a file
/// deleted since its author read it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stale {
    pub path: String,
    /// The blob the author read; `None` when the author read no file.
    pub expected: Option<Hash>,
    /// The blob the path holds now; `None` when it holds no file.
    pub current: Option<Hash>,
}

impl Stale {
    /// The wire spelling of a side: the blob hash, or [`BASE_ABSENT`].
    pub fn spell(side: Option<Hash>) -> String {
        side.map_or_else(|| BASE_ABSENT.to_string(), |h| h.to_string())
    }
}

impl std::fmt::Display for Stale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let side =
            |s: Option<Hash>| s.map_or_else(|| "no file".to_string(), |h| format!("blob {h}"));
        write!(
            f,
            "'{}' moved since it was read (read {}, now {})",
            self.path,
            side(self.expected),
            side(self.current)
        )
    }
}

/// Why a proposal was refused (ADR-0042 P1, P2). A refusal is decided
/// before anything is written and changes nothing; it is the error a
/// refused [`propose`] returns, so a caller tells it apart from an internal
/// failure by downcasting (bead `ley-line-open-5dc3a5`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// The proposal writes no file.
    Empty,
    /// A path is outside the writer's grant.
    OutsideGrant { path: String },
    /// A path names no file in the arena.
    NoSuchFile { path: String },
    /// A path appears twice.
    DuplicatePath { path: String },
    /// The arena records no tree root for a file (it was not produced by
    /// `leyline parse` or the daemon).
    NoTreeRoot { path: String },
    /// A file is under a different tree root than the proposal's first
    /// file; one proposal projects one tree.
    DifferentRoots { path: String, detail: String },
    /// A base does not fit its change: a replace or delete names a blob
    /// hash or `any`, a create or mkdir `absent`, an rmdir `any`.
    MalformedBase { path: String },
    /// Paths moved since their author read them: every one that moved. A
    /// create whose path now holds a file is stale with no expected blob.
    Stale(Vec<Stale>),
    /// A created path is not a plain relative path: empty, absolute, or
    /// with an empty, `.` or `..` component.
    MalformedPath { path: String },
    /// A created path is under a file once the proposal's deletes are
    /// applied: `other` names that file.
    PathConflict { path: String, other: String },
    /// Paths moved since their author read them and at least one moved
    /// file's merge conflicted (ADR-0045 T5): `moved` names every path that
    /// could not land, as [`Refusal::Stale`] does, and `conflicts` the base
    /// line ranges where the two sides overlap, per conflicting path.
    Conflict {
        moved: Vec<Stale>,
        conflicts: std::collections::BTreeMap<String, Vec<crate::merge::LineRange>>,
    },
    /// A directory is made where the store holds an entry, or a file is
    /// created where it holds a directory.
    Exists { path: String },
    /// A directory is removed with entries left under it.
    NotEmpty { path: String },
    /// A directory removal names a file.
    NotADirectory { path: String },
    /// A file write or delete names a directory.
    IsADirectory { path: String },
    /// A created path names, in the checkout's file system, the entry
    /// `other`: the file system folds the two spellings (case, or Unicode
    /// normalization), so the two would share one file on disk (bead
    /// `ley-line-open-23a26c`). `other` is spelled as the checkout
    /// holds it, or as the same proposal creates it.
    AliasesExisting { path: String, other: String },
}

impl Refusal {
    /// The file the refusal names; `None` for [`Refusal::Empty`] and
    /// [`Refusal::Stale`], which names its files in its list.
    pub fn path(&self) -> Option<&str> {
        match self {
            Refusal::Empty | Refusal::Stale(_) | Refusal::Conflict { .. } => None,
            Refusal::OutsideGrant { path }
            | Refusal::NoSuchFile { path }
            | Refusal::DuplicatePath { path }
            | Refusal::NoTreeRoot { path }
            | Refusal::DifferentRoots { path, .. }
            | Refusal::MalformedBase { path }
            | Refusal::MalformedPath { path }
            | Refusal::PathConflict { path, .. }
            | Refusal::Exists { path }
            | Refusal::NotEmpty { path }
            | Refusal::NotADirectory { path }
            | Refusal::IsADirectory { path }
            | Refusal::AliasesExisting { path, .. } => Some(path),
        }
    }

    /// The second path a refusal names: the file a created path is under
    /// ([`Refusal::PathConflict`]) or the entry it aliases
    /// ([`Refusal::AliasesExisting`]).
    pub fn other(&self) -> Option<&str> {
        match self {
            Refusal::PathConflict { other, .. } | Refusal::AliasesExisting { other, .. } => {
                Some(other)
            }
            _ => None,
        }
    }

    /// Every path that moved, for the two refusals that name them.
    pub fn moved(&self) -> &[Stale] {
        match self {
            Refusal::Stale(moved) | Refusal::Conflict { moved, .. } => moved,
            _ => &[],
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("proposal refused: ")?;
        match self {
            Refusal::Empty => f.write_str("it writes nothing"),
            Refusal::OutsideGrant { path } => {
                write!(f, "'{path}' is outside the grant")
            }
            Refusal::NoSuchFile { path } => write!(f, "'{path}': no such file in this arena"),
            Refusal::DuplicatePath { path } => write!(f, "it writes '{path}' twice"),
            Refusal::NoTreeRoot { path } => write!(
                f,
                "the arena records no tree root for '{path}' \
                 (it was not produced by `leyline parse` or the daemon)"
            ),
            Refusal::DifferentRoots { path, detail } => write!(f, "'{path}' is {detail}"),
            Refusal::MalformedBase { path } => write!(
                f,
                "the base for '{path}' does not fit its change: a replace or delete names a \
                 64-hex-char blob hash or \"{BASE_ANY}\", a create or mkdir names \
                 \"{BASE_ABSENT}\", an rmdir \"{BASE_ANY}\""
            ),
            Refusal::MalformedPath { path } => {
                write!(f, "'{path}' is not a plain relative path")
            }
            Refusal::PathConflict { path, other } => write!(
                f,
                "'{path}' cannot be created: the store holds '{other}', and one is the \
                 other's directory"
            ),
            Refusal::Stale(moved) => {
                let each: Vec<String> = moved.iter().map(Stale::to_string).collect();
                f.write_str(&each.join("; "))
            }
            Refusal::Conflict { moved, conflicts } => {
                let each: Vec<String> = moved
                    .iter()
                    .map(|m| match conflicts.get(&m.path) {
                        Some(ranges) => {
                            let lines: Vec<String> = ranges
                                .iter()
                                .map(|r| format!("{}..{}", r.start + 1, r.end + 1))
                                .collect();
                            format!(
                                "{m}, and its changes overlap or touch the other writer's at base lines {}",
                                lines.join(", ")
                            )
                        }
                        None => m.to_string(),
                    })
                    .collect();
                f.write_str(&each.join("; "))
            }
            Refusal::Exists { path } => write!(f, "'{path}' exists"),
            Refusal::NotEmpty { path } => {
                write!(f, "the directory '{path}' is not empty")
            }
            Refusal::NotADirectory { path } => write!(f, "'{path}' is not a directory"),
            Refusal::IsADirectory { path } => write!(f, "'{path}' is a directory"),
            Refusal::AliasesExisting { path, other } => write!(
                f,
                "'{path}' and '{other}' name one entry in the checkout: its file system \
                 folds their case or Unicode normalization"
            ),
        }
    }
}

impl std::error::Error for Refusal {}

/// The wire spelling of [`Base::Any`]: a write that names this base is
/// applied whatever the file holds (bead `ley-line-open-5dc3a5`).
pub const BASE_ANY: &str = "any";

/// The wire spelling of [`Base::Absent`], and of "no file" in a stale
/// refusal: a create names it as its base.
pub const BASE_ABSENT: &str = "absent";

/// What an accepted proposal produced.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Accepted {
    /// Each written path's new `source_blobs` key, now its `_source.content_hash`.
    pub blobs: std::collections::BTreeMap<String, Hash>,
    /// The paths the proposal deleted.
    pub removed: BTreeSet<String>,
    /// The written paths whose base had moved and whose bytes are the
    /// three-way merge (ADR-0045 T5): what landed is not what was sent.
    pub merged: BTreeSet<String>,
    /// The directories the proposal made, and removed.
    pub mkdirs: BTreeSet<String>,
    pub rmdirs: BTreeSet<String>,
    /// The arena's `storeRoot` after the proposal; `None` when it was
    /// accepted ahead of its projection (ADR-0050 W3), which names the root.
    pub store_root: Option<Hash>,
    /// A step after `COMMIT` that failed (moving the sidecars into place,
    /// an index build, the head write). The proposal is applied either
    /// way; the arena's head and sidecars may describe the previous state
    /// until a later write or reparse advances them (bead
    /// `ley-line-open-5db28e`).
    pub post_commit_error: Option<String>,
}

/// Apply `writes` as one change: every replace, create and delete lands, in
/// one transaction, or none does (ADR-0042 P1, P1a). A rename is a delete
/// and a create in one proposal.
///
/// Refused with a [`Refusal`], and no change to the arena, when it writes
/// nothing; when any path is outside `grant`, appears twice, or (with a
/// [`Base::Any`] replace or delete) names no file; when any base no longer
/// matches its path (every moved path is named: a create over a file, a
/// change to a file that moved or was deleted) or names a blob the arena
/// does not store; when a created path is not plain and relative, or is
/// under a file; when a directory change does not fit what the path holds;
/// or when the arena does not record where a file's tree is rooted, or the
/// files are under different roots.
///
/// ADR-0045: a path holds any bytes with a mode, directories are made and
/// removed, a written file that does not parse is stored with a
/// diagnostic, and a write whose base moved is merged three ways with what
/// the path holds: a clean merge lands as the write ([`Accepted::merged`]),
/// overlapping hunks refuse ([`Refusal::Conflict`]), and a moved symlink, a
/// moved file that is not UTF-8, a moved delete and a create over other
/// bytes refuse ([`Refusal::Stale`]).
///
/// Any failure inside the projection rolls the whole proposal back and is
/// an untyped error. `Ok` means the proposal committed, even when a step
/// after `COMMIT` failed ([`Accepted::post_commit_error`]).
///
/// Bases are checked before the projection's transaction opens, on the
/// writer's connection. They hold against every other writer because the
/// arena has one writer: the daemon's writer lock, or the one process that
/// owns a file-backed database.
///
/// This is one proposal on a connection the caller holds. A daemon's go
/// through [`batch::Queue`], which lands the ones that wait together in one
/// pass (ADR-0050 W2).
pub fn propose(conn: &Connection, grant: &Grant, writes: Vec<Proposed>) -> Result<Accepted> {
    let checked = checked(conn, grant, writes)?;
    let root = checked.root.clone();
    let mut accepted = land_checked(conn, &root, vec![checked], false)?;
    Ok(accepted
        .pop()
        .expect("one accepted proposal for one checked"))
}

/// Whether [`propose`] accepts `writes` now: the same grant check, bases,
/// merges and structure checks, refused with the same [`Refusal`], and
/// nothing written. What the host mount's NFS WRITE asks of the edit it
/// stages (ADR-0045 T8).
pub fn check(conn: &Connection, grant: &Grant, writes: Vec<Proposed>) -> Result<()> {
    granted(grant, &writes)?;
    let (plans, _) = decide(conn, writes)?;
    check_structure(conn, &plans)
}

/// Refuse a proposal that writes nothing, or names a path outside `grant`.
fn granted(grant: &Grant, writes: &[Proposed]) -> Result<()> {
    if writes.is_empty() {
        return Err(Refusal::Empty.into());
    }
    // A directory change is inside a path grant when the grant names a path
    // under the directory.
    let covered = |w: &Proposed| match w.change {
        Change::Mkdir => grant.covers_dir(&w.path),
        // Removing a directory is not making one: a scoped grant reaches
        // the ancestors of what it names only to create them.
        Change::Rmdir => grant.covers_rmdir(&w.path),
        Change::Write { .. } | Change::Delete => grant.covers(&w.path),
    };
    if let Some(w) = writes.iter().find(|w| !covered(w)) {
        return Err(Refusal::OutsideGrant {
            path: w.path.clone(),
        }
        .into());
    }
    Ok(())
}

/// One path of a proposal once its base has been checked (and, for a
/// moved base, merged).
struct Plan {
    path: String,
    /// The entry the store holds at the path now.
    current: Option<Entry>,
    change: Change,
}

/// What [`decide_one`] made of one path.
enum Decided {
    Plan(Plan),
    /// The path's base moved and its change cannot land; `conflicts` are
    /// the merge's overlapping base ranges, when there was a merge.
    Moved {
        stale: Stale,
        conflicts: Option<Vec<crate::merge::LineRange>>,
    },
}

/// The base and change of `w` checked against the store's entry at its
/// path (ADR-0042 P2, ADR-0045 T4, T5). A refusal of this path alone is an
/// `Err`; a moved base is [`Decided::Moved`], so every moved path is named.
fn decide_one(conn: &Connection, w: Proposed) -> Result<Decided> {
    let current = crate::tree::entry(conn, &w.path)?;
    let path = w.path;
    let stale = |expected: Option<Hash>, current: Option<Hash>, path: &str| Decided::Moved {
        stale: Stale {
            path: path.to_string(),
            expected,
            current,
        },
        conflicts: None,
    };
    let plan = |change: Change| {
        Decided::Plan(Plan {
            path: path.clone(),
            current,
            change,
        })
    };
    match (&w.change, w.base, current) {
        // Shapes: a create names `Absent`, a delete does not; a mkdir names
        // `Absent` and an rmdir `Any`.
        (Change::Delete, Base::Absent, _)
        | (Change::Mkdir, Base::Any | Base::Blob(_), _)
        | (Change::Rmdir, Base::Absent | Base::Blob(_), _) => {
            Err(Refusal::MalformedBase { path }.into())
        }
        (Change::Mkdir, Base::Absent, None) if !plain_relative(&path) => {
            Err(Refusal::MalformedPath { path }.into())
        }
        (Change::Mkdir, Base::Absent, None) => Ok(plan(w.change)),
        (Change::Mkdir, Base::Absent, Some(_)) => Err(Refusal::Exists { path }.into()),
        (Change::Rmdir, Base::Any, None) => Err(Refusal::NoSuchFile { path }.into()),
        (Change::Rmdir, Base::Any, Some(Entry::File { .. })) => {
            Err(Refusal::NotADirectory { path }.into())
        }
        (Change::Rmdir, Base::Any, Some(Entry::Dir)) => Ok(plan(w.change)),
        // A create.
        (Change::Write { .. }, Base::Absent, None) if !plain_relative(&path) => {
            Err(Refusal::MalformedPath { path }.into())
        }
        (Change::Write { .. }, Base::Absent, None) => Ok(plan(w.change)),
        (Change::Write { .. }, Base::Absent, Some(Entry::Dir)) => {
            Err(Refusal::Exists { path }.into())
        }
        (Change::Write { bytes, mode }, Base::Absent, Some(Entry::File { mode: held, blob })) => {
            use leyline_core::ContentAddressed;
            // A create of exactly what the path holds changes nothing and
            // is accepted (ADR-0045 T5).
            let identical = bytes.as_slice().hash() == blob && mode.is_none_or(|m| m == held);
            if identical {
                Ok(plan(w.change))
            } else {
                Ok(stale(None, Some(blob), &path))
            }
        }
        // A replace or delete.
        (Change::Write { .. } | Change::Delete, _, Some(Entry::Dir)) => {
            Err(Refusal::IsADirectory { path }.into())
        }
        (Change::Write { .. } | Change::Delete, Base::Any, None) => {
            Err(Refusal::NoSuchFile { path }.into())
        }
        (Change::Write { .. } | Change::Delete, Base::Blob(expected), None) => {
            Ok(stale(Some(expected), None, &path))
        }
        (Change::Write { .. } | Change::Delete, Base::Any, Some(Entry::File { .. })) => {
            Ok(plan(w.change))
        }
        (
            Change::Write { .. } | Change::Delete,
            Base::Blob(expected),
            Some(Entry::File { blob, .. }),
        ) if blob == expected => Ok(plan(w.change)),
        (Change::Delete, Base::Blob(expected), Some(Entry::File { blob, .. })) => {
            Ok(stale(Some(expected), Some(blob), &path))
        }
        (
            Change::Write { bytes, mode },
            Base::Blob(expected),
            Some(Entry::File {
                mode: held,
                blob: theirs,
            }),
        ) => {
            if held == Mode::Symlink || *mode == Some(Mode::Symlink) {
                return Ok(stale(Some(expected), Some(theirs), &path));
            }
            let (Some(base), Some(current)) = (
                crate::tree::blob_bytes_at(conn, &path, expected)?,
                crate::tree::blob_bytes_at(conn, &path, theirs)?,
            ) else {
                return Ok(stale(Some(expected), Some(theirs), &path));
            };
            match crate::merge::merge(&base, bytes, &current) {
                crate::merge::Merged::Clean(merged) => Ok(plan(Change::Write {
                    bytes: merged,
                    mode: *mode,
                })),
                crate::merge::Merged::Conflict(ranges) => Ok(Decided::Moved {
                    stale: Stale {
                        path,
                        expected: Some(expected),
                        current: Some(theirs),
                    },
                    conflicts: Some(ranges),
                }),
                crate::merge::Merged::Binary => Ok(stale(Some(expected), Some(theirs), &path)),
            }
        }
    }
}

/// A proposal nothing refuses, against the store as it is.
struct Checked {
    /// The directory its tree is rooted at.
    root: PathBuf,
    plans: Vec<Plan>,
    /// The paths whose bytes are a merge.
    merged: BTreeSet<String>,
}

/// Everything that can refuse `writes` ([`propose`]).
fn checked(conn: &Connection, grant: &Grant, writes: Vec<Proposed>) -> Result<Checked> {
    granted(grant, &writes)?;
    let (plans, merged) = decide(conn, writes)?;
    let root = proposal_root(conn, &plans)?;
    check_structure(conn, &plans)?;
    Ok(Checked {
        root,
        plans,
        merged,
    })
}

/// Land `proposals`, all rooted at `root` and none touching a path of
/// another or one above or below it, in one transaction: all of them, or an
/// error and none. `ahead` asks for them to be accepted ahead of their
/// projection ([`crate::behind`]), where the store has one to follow.
fn land_checked(
    conn: &Connection,
    root: &Path,
    proposals: Vec<Checked>,
    ahead: bool,
) -> Result<Vec<Accepted>> {
    use leyline_core::ContentAddressed;
    let mut files = std::collections::BTreeMap::new();
    let mut removed = BTreeSet::new();
    let mut edits = crate::cmd_parse::TreeEdits::default();
    /// What one proposal changes.
    #[derive(Default)]
    struct Own {
        blobs: std::collections::BTreeMap<String, Hash>,
        removed: BTreeSet<String>,
        merged: BTreeSet<String>,
        mkdirs: BTreeSet<String>,
        rmdirs: BTreeSet<String>,
    }
    let mut landing = Vec::with_capacity(proposals.len());
    for proposal in proposals {
        let mut own = Own {
            merged: proposal.merged,
            ..Own::default()
        };
        for plan in proposal.plans {
            match plan.change {
                Change::Write { bytes, mode } => {
                    if let Some(mode) = mode {
                        edits.modes.insert(plan.path.clone(), mode);
                    }
                    own.blobs.insert(plan.path.clone(), bytes.as_slice().hash());
                    files.insert(plan.path, bytes);
                }
                Change::Delete => {
                    own.removed.insert(plan.path);
                }
                Change::Mkdir => {
                    own.mkdirs.insert(plan.path);
                }
                Change::Rmdir => {
                    own.rmdirs.insert(plan.path);
                }
            }
        }
        removed.extend(own.removed.iter().cloned());
        edits.mkdirs.extend(own.mkdirs.iter().cloned());
        edits.rmdirs.extend(own.rmdirs.iter().cloned());
        landing.push(own);
    }

    // The projection of an accepted write is built under the root the last
    // pass recorded, so one under another root is not accepted ahead of it.
    let ahead = ahead && recorded_root(conn)?.as_deref() == Some(root);
    let (store_root, post_commit_error) = if ahead {
        crate::behind::accept(conn, root, &files, &removed, &edits)?;
        (None, None)
    } else {
        let committed =
            crate::cmd_parse::parse_written_files(conn, root, &files, &removed, &edits)?;
        (
            Some(committed.result.store_root),
            committed.post_commit.map(|e| format!("{e:#}")),
        )
    };
    Ok(landing
        .into_iter()
        .map(|own| Accepted {
            blobs: own.blobs,
            removed: own.removed,
            merged: own.merged,
            mkdirs: own.mkdirs,
            rmdirs: own.rmdirs,
            store_root,
            post_commit_error: post_commit_error.clone(),
        })
        .collect())
}

/// Every path's entry, and every base checked (and merged), before
/// anything else: a stale refusal names every path that moved. Returns the
/// plans and the paths whose bytes are a merge.
fn decide(conn: &Connection, writes: Vec<Proposed>) -> Result<(Vec<Plan>, BTreeSet<String>)> {
    use leyline_core::ContentAddressed;
    let mut seen = BTreeSet::new();
    let mut moved = Vec::new();
    let mut conflicts = std::collections::BTreeMap::new();
    let mut plans = Vec::with_capacity(writes.len());
    let mut merged = BTreeSet::new();
    for w in writes {
        if !seen.insert(w.path.clone()) {
            return Err(Refusal::DuplicatePath { path: w.path }.into());
        }
        let sent = match &w.change {
            Change::Write { bytes, .. } => Some(bytes.as_slice().hash()),
            _ => None,
        };
        match decide_one(conn, w)? {
            Decided::Plan(plan) => {
                if let (Change::Write { bytes, .. }, Some(sent)) = (&plan.change, sent)
                    && bytes.as_slice().hash() != sent
                {
                    merged.insert(plan.path.clone());
                }
                plans.push(plan);
            }
            Decided::Moved {
                stale,
                conflicts: ranges,
            } => {
                if let Some(ranges) = ranges {
                    conflicts.insert(stale.path.clone(), ranges);
                }
                moved.push(stale);
            }
        }
    }
    if !conflicts.is_empty() {
        return Err(Refusal::Conflict { moved, conflicts }.into());
    }
    if !moved.is_empty() {
        return Err(Refusal::Stale(moved).into());
    }
    Ok((plans, merged))
}

/// The directory the proposal's tree is rooted at: every projected file's
/// recorded root (`_source.path`), which must agree, or the root the
/// store's last parse recorded (`_meta.source_root`) when none is named.
fn proposal_root(conn: &Connection, plans: &[Plan]) -> Result<PathBuf> {
    let mut root: Option<PathBuf> = None;
    for plan in plans {
        let row: Option<Option<String>> = conn
            .prepare_cached("SELECT path FROM _source WHERE id = ?1")?
            .query_row([&plan.path], |r| r.get(0))
            .optional()?;
        let Some(abs_path) = row else {
            continue;
        };
        let Some(abs_path) = abs_path else {
            return Err(Refusal::NoTreeRoot {
                path: plan.path.clone(),
            }
            .into());
        };
        let file_root = tree_root_dir(Path::new(&abs_path), &plan.path)?;
        match &root {
            None => root = Some(file_root),
            Some(r) if *r != file_root => {
                return Err(Refusal::DifferentRoots {
                    detail: format!(
                        "under {}, not the proposal's tree {}",
                        file_root.display(),
                        r.display()
                    ),
                    path: plan.path.clone(),
                }
                .into());
            }
            Some(_) => {}
        }
    }
    match root {
        Some(root) => Ok(root),
        None => recorded_root(conn)?.ok_or_else(|| {
            Refusal::NoTreeRoot {
                path: plans[0].path.clone(),
            }
            .into()
        }),
    }
}

/// The tree the proposal leaves must be a tree (ADR-0045 T1): no created
/// entry under a file, and no removed directory with an entry left under
/// it.
fn check_structure(conn: &Connection, plans: &[Plan]) -> Result<()> {
    let leaving: BTreeSet<&str> = plans
        .iter()
        .filter(|p| matches!(p.change, Change::Delete | Change::Rmdir))
        .map(|p| p.path.as_str())
        .collect();
    let created: Vec<&Plan> = plans
        .iter()
        // A plan for a path the store does not hold is a create or an
        // mkdir: every other change to such a path was refused.
        .filter(|p| p.current.is_none())
        .collect();
    let created_files: BTreeSet<&str> = created
        .iter()
        .filter(|p| matches!(p.change, Change::Write { .. }))
        .map(|p| p.path.as_str())
        .collect();
    for plan in &created {
        for dir in crate::tree::parents(&plan.path) {
            let held_file = !leaving.contains(dir)
                && matches!(crate::tree::entry(conn, dir)?, Some(Entry::File { .. }));
            if held_file || created_files.contains(dir) {
                return Err(Refusal::PathConflict {
                    path: plan.path.clone(),
                    other: dir.to_string(),
                }
                .into());
            }
        }
    }
    for plan in plans.iter().filter(|p| p.change == Change::Rmdir) {
        let prefix = format!("{}/", plan.path);
        let left = crate::tree::under(conn, &plan.path)?
            .into_iter()
            .any(|(under, _)| !leaving.contains(under.as_str()));
        let added = created.iter().any(|c| c.path.starts_with(&prefix));
        if left || added {
            return Err(Refusal::NotEmpty {
                path: plan.path.clone(),
            }
            .into());
        }
    }
    Ok(())
}

/// A directory rename as one proposal (ADR-0045 T4): every file under
/// `from` deleted against the blob it holds and created at the same place
/// under `to` with its bytes and mode, every directory removed and made
/// again under `to`, and `from` itself. Refused before anything is planned
/// when `from` is not a directory or `to` holds an entry with entries
/// under it; an empty directory at `to` is replaced.
pub fn rename_dir(conn: &Connection, from: &str, to: &str) -> Result<Vec<Proposed>> {
    if crate::tree::entry(conn, from)? != Some(Entry::Dir) {
        bail!("rename of '{from}': not a directory in the store");
    }
    if !plain_relative(to) || to.starts_with(&format!("{from}/")) {
        bail!("rename of '{from}' to '{to}': not a plain path outside it");
    }
    let mut writes = Vec::new();
    match crate::tree::entry(conn, to)? {
        None => writes.push(Proposed::mkdir(to)),
        Some(Entry::Dir) if crate::tree::under(conn, to)?.is_empty() => {}
        Some(_) => {
            bail!("rename of '{from}' to '{to}': '{to}' exists and is not an empty directory")
        }
    }
    writes.push(Proposed::rmdir(from));
    for (path, entry) in crate::tree::under(conn, from)? {
        let moved_to = format!("{to}{}", &path[from.len()..]);
        match entry {
            Entry::Dir => {
                writes.push(Proposed::rmdir(path));
                writes.push(Proposed::mkdir(moved_to));
            }
            Entry::File { mode, blob } => {
                let bytes = crate::tree::blob_bytes_at(conn, &path, blob)?.with_context(|| {
                    format!("rename of '{path}': the store holds no blob {blob}")
                })?;
                writes.push(Proposed::delete(path, Base::Blob(blob)));
                writes.push(Proposed::write_mode(moved_to, Base::Absent, bytes, mode));
            }
        }
    }
    Ok(writes)
}

/// A rename of what the store holds at `from` as one proposal, as
/// storefs's RENAME makes it: a file is deleted against its blob and
/// written at `to` with its bytes and mode, replacing a file there against
/// that file's blob; a directory is [`rename_dir`]. Refused with a typed
/// [`Refusal`] before anything is planned: `NoSuchFile` when `from` holds
/// nothing, `IsADirectory` for a file renamed over a directory,
/// `NotADirectory` for a directory renamed over a file, `NotEmpty` over a
/// directory with entries under it, and `MalformedPath` for a directory
/// renamed under itself.
pub fn rename(conn: &Connection, from: &str, to: &str) -> Result<Vec<Proposed>> {
    let target = crate::tree::entry(conn, to)?;
    match crate::tree::entry(conn, from)? {
        None => Err(Refusal::NoSuchFile { path: from.into() }.into()),
        Some(Entry::File { mode, blob }) => {
            let replaced = match target {
                Some(Entry::Dir) => return Err(Refusal::IsADirectory { path: to.into() }.into()),
                Some(Entry::File { blob, .. }) => Base::Blob(blob),
                None => Base::Absent,
            };
            let bytes = crate::tree::blob_bytes_at(conn, from, blob)?
                .with_context(|| format!("rename of '{from}': the store holds no blob {blob}"))?;
            Ok(vec![
                Proposed::delete(from, Base::Blob(blob)),
                Proposed::write_mode(to, replaced, bytes, mode),
            ])
        }
        Some(Entry::Dir) => {
            if to.starts_with(&format!("{from}/")) {
                return Err(Refusal::MalformedPath { path: to.into() }.into());
            }
            match target {
                Some(Entry::File { .. }) => Err(Refusal::NotADirectory { path: to.into() }.into()),
                Some(Entry::Dir) if !crate::tree::under(conn, to)?.is_empty() => {
                    Err(Refusal::NotEmpty { path: to.into() }.into())
                }
                _ => rename_dir(conn, from, to),
            }
        }
    }
}

/// Whether `path` is a plain relative path: one or more `/`-separated
/// components, none empty, `.` or `..`.
fn plain_relative(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// The tree root the store's last parse recorded (`_meta.source_root`).
pub(crate) fn recorded_root(conn: &Connection) -> Result<Option<PathBuf>> {
    let root: Option<String> = conn
        .query_row(
            "SELECT value FROM _meta WHERE key = 'source_root'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(root.map(PathBuf::from))
}

/// Write `bytes` as the content of the file `path` names, whatever it holds:
/// a one-file [`propose`] with [`Base::Any`].
pub fn write(conn: &Connection, grant: &Grant, path: &str, bytes: Vec<u8>) -> Result<Written> {
    let accepted = propose(conn, grant, vec![Proposed::write(path, Base::Any, bytes)])?;
    Ok(Written {
        source_blob_hash: accepted.blobs[path],
        store_root: (accepted.store_root).expect("the pass that projected it named the root"),
        post_commit_error: accepted.post_commit_error,
    })
}

/// The directory `rel` is relative to, given the file's absolute path.
fn tree_root_dir(abs: &Path, rel: &str) -> Result<PathBuf> {
    let rel_path = Path::new(rel);
    if !abs.ends_with(rel_path) {
        bail!(
            "write to '{rel}' refused: its recorded path {} does not end in it",
            abs.display()
        );
    }
    let depth = rel_path.components().count();
    abs.ancestors()
        .nth(depth)
        .map(Path::to_path_buf)
        .with_context(|| {
            format!(
                "write to '{rel}' refused: no tree root above {}",
                abs.display()
            )
        })
}

pub mod batch;

#[cfg(test)]
mod tree_tests;

#[cfg(test)]
mod empty_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use leyline_core::ContentAddressed;
    use tempfile::TempDir;

    const A: &str = "package a\n\nfunc A() int { return 1 }\n";
    const A2: &str = "package a\n\nfunc A() int { return 2 }\n\nfunc B(x int) int { return x }\n";
    const B: &str = "package a\n\nfunc C() string { return \"c\" }\n";

    /// A cold-parsed, file-backed arena over `files`.
    struct Arena {
        _src: TempDir,
        _dir: TempDir,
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
        Arena {
            _src: src,
            _dir: dir,
            db,
            conn,
        }
    }

    fn file_id(conn: &Connection, rel: &str) -> leyline_schema::FileId {
        conn.query_row("SELECT file_id FROM _source WHERE id = ?1", [rel], |r| {
            r.get(0)
        })
        .unwrap()
    }

    /// Every row a cold parse writes for one file, with the arena-local
    /// `file_id` masked out of every nid (ADR-0040 F5).
    type AstRow = (i64, String, i64, i64, i64, i64, i64, i64, Option<Vec<u8>>);
    type ContentRow = (Vec<u8>, i64, String, Option<String>, Option<i64>);
    type ChildRow = (Vec<u8>, i64, Vec<u8>, Option<String>);

    #[derive(Debug, PartialEq)]
    struct FileImage {
        ast: Vec<AstRow>,
        content: Vec<ContentRow>,
        children: Vec<ChildRow>,
        defs: Vec<(String, i64, Option<Vec<u8>>)>,
        refs: Vec<(String, i64, Option<Vec<u8>>)>,
    }

    fn rows<T, F>(
        conn: &Connection,
        sql: &str,
        lo: leyline_schema::Nid,
        hi: leyline_schema::Nid,
        f: F,
    ) -> Vec<T>
    where
        F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    {
        let mut stmt = conn.prepare(sql).unwrap();
        stmt.query_map([lo, hi], f)
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    /// Read through the `*_hash` views (projection-v10): a written arena and a
    /// cold one number their subtrees differently, so the image compares
    /// occurrences by the `node_hash` their `content_id` names.
    fn image(conn: &Connection, rel: &str) -> FileImage {
        let fid = file_id(conn, rel);
        let (lo, hi) = leyline_schema::file_nid_range(fid);
        let mask = leyline_schema::NID_ORDINAL_MASK;
        let ast = rows(
            conn,
            "SELECT a.nid, k.raw_kind, a.start_byte, a.end_byte, a.start_row, a.start_col, \
                    a.end_row, a.end_col, a.node_hash \
               FROM v_ast_hash a JOIN kinds k ON k.kind_id = a.kind_id \
              WHERE a.nid BETWEEN ?1 AND ?2 ORDER BY a.nid",
            lo,
            hi,
            |r| {
                Ok((
                    r.get::<_, i64>(0)? & mask,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            },
        );
        let content = rows(
            conn,
            "SELECT node_hash, node_tag, kind, token, arity FROM node_content \
              WHERE node_hash IN (SELECT node_hash FROM v_ast_hash WHERE nid BETWEEN ?1 AND ?2) \
              ORDER BY node_hash",
            lo,
            hi,
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        );
        let children = rows(
            conn,
            "SELECT parent_hash, ordinal, child_hash, field FROM node_child \
              WHERE parent_hash IN (SELECT node_hash FROM v_ast_hash WHERE nid BETWEEN ?1 AND ?2) \
              ORDER BY parent_hash, ordinal",
            lo,
            hi,
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        );
        let defs = rows(
            conn,
            "SELECT token, nid, node_hash FROM v_node_defs_hash WHERE nid BETWEEN ?1 AND ?2 \
              ORDER BY nid, token",
            lo,
            hi,
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? & mask, r.get(2)?)),
        );
        let refs = rows(
            conn,
            "SELECT token, nid, node_hash FROM v_node_refs_hash WHERE nid BETWEEN ?1 AND ?2 \
              ORDER BY nid, token",
            lo,
            hi,
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? & mask, r.get(2)?)),
        );
        FileImage {
            ast,
            content,
            children,
            defs,
            refs,
        }
    }

    fn whole_image(conn: &mut Connection) -> Vec<u8> {
        conn.serialize("main").unwrap().to_vec()
    }

    /// Bead `0d3b72`: the hash `_source.content_hash` names after a write is
    /// a `source_blobs` row holding exactly the written bytes.
    #[test]
    fn a_write_stores_its_bytes_in_source_blobs_under_their_hash() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        let w = write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();

        let expected = A2.as_bytes().hash();
        assert_eq!(w.source_blob_hash, expected);
        let stored: Vec<u8> = a
            .conn
            .query_row(
                "SELECT content_hash FROM _source WHERE id = 'a.go'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, expected.as_bytes().to_vec());
        let blob = crate::tree::blob_bytes(&a.conn, expected).unwrap().unwrap();
        assert_eq!(blob, A2.as_bytes());
        assert_eq!(
            leyline_ts::splice::source_bytes(&a.conn, file_id(&a.conn, "a.go")).unwrap(),
            A2.as_bytes(),
        );
    }

    /// Bead `143f17`: a written file's rows are the rows a cold parse of the
    /// same bytes writes — `node_hash` on `_ast`, the `node_content` and
    /// `node_child` rows, defs and refs.
    #[test]
    fn a_write_projects_the_file_exactly_as_a_cold_parse_of_the_same_bytes() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        let cold = arena(&[("a.go", A2), ("b.go", B)]);

        let written = image(&a.conn, "a.go");
        assert!(
            written.ast.iter().any(|row| row.8.is_some()),
            "the written file's _ast rows carry node_hash",
        );
        assert!(!written.content.is_empty() && !written.children.is_empty());
        assert!(
            written.defs.iter().any(|d| d.0 == "B"),
            "the new def is extracted"
        );
        assert_eq!(written, image(&cold.conn, "a.go"));
        assert_eq!(image(&a.conn, "b.go"), image(&cold.conn, "b.go"));
    }

    /// D1 through D3: the head's `storeRoot` moves with the write and still
    /// verifies against the arena; it is the cold parse's root for the same
    /// tree.
    #[test]
    fn a_write_restamps_the_heads_store_root() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        let crate::store_root::Verification::Valid {
            store_root: before, ..
        } = crate::store_root::verify(&a.db).unwrap()
        else {
            panic!("a cold parse stamps a valid head");
        };
        let w = write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        let crate::store_root::Verification::Valid {
            store_root: after, ..
        } = crate::store_root::verify(&a.db).unwrap()
        else {
            panic!("the head verifies after a write");
        };
        assert_ne!(before, after);
        assert_eq!(w.store_root, after);
        let cold = arena(&[("a.go", A2), ("b.go", B)]);
        let crate::store_root::Verification::Valid {
            store_root: cold_root,
            ..
        } = crate::store_root::verify(&cold.db).unwrap()
        else {
            panic!("a cold parse stamps a valid head");
        };
        assert_eq!(after, cold_root);
    }

    /// ADR-0040 F6: a write outside the grant is refused and changes no byte
    /// of the arena.
    #[test]
    fn a_write_outside_the_grant_is_refused_with_no_side_effect() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        let before = whole_image(&mut a.conn);
        let grant = Grant::Paths(BTreeSet::from(["b.go".to_string()]));
        let err = write(&a.conn, &grant, "a.go", A2.as_bytes().to_vec()).unwrap_err();
        assert!(format!("{err:#}").contains("outside the grant"), "{err:#}");
        assert_eq!(whole_image(&mut a.conn), before);

        write(&a.conn, &grant, "b.go", A2.as_bytes().to_vec()).unwrap();
        assert_ne!(
            whole_image(&mut a.conn),
            before,
            "a path inside the grant is written"
        );
    }

    /// ADR-0045 T3 (reverses the rollback this test used to pin): a written
    /// file the parse cannot project (the NUL byte the binary-file rule
    /// rejects) is stored, leaves the projection, and carries a diagnostic.
    #[test]
    fn a_written_file_the_parse_cannot_project_is_stored_with_a_diagnostic() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        let bytes = b"package a\n\n// \0\n".to_vec();
        crate::cmd_parse::parse_written_files(
            &a.conn,
            a._src.path(),
            &std::collections::BTreeMap::from([("a.go".to_string(), bytes.clone())]),
            &BTreeSet::new(),
            &crate::cmd_parse::TreeEdits::default(),
        )
        .unwrap();
        assert_eq!(source_ids(&a.conn), ["b.go"], "a.go left the projection");
        assert_eq!(
            crate::tree::entry(&a.conn, "a.go").unwrap(),
            Some(crate::tree::Entry::File {
                mode: crate::tree::Mode::Regular,
                blob: bytes.as_slice().hash()
            })
        );
        let d = crate::tree::diagnostic(&a.conn, "a.go").unwrap().unwrap();
        assert!(!d.projected);
        assert!(d.message.contains("binary file"), "{}", d.message);
    }

    /// A write is one transaction: its rows, the sweep and the `_meta`
    /// stamps (`derived_from` among them) commit together or not at all.
    /// The stamps used to run after `COMMIT`, so a reader of the WAL saw
    /// the new `_source` under the old `derived_from`, and a failure while
    /// stamping left them disagreeing for good. The failure is injected
    /// with a trigger on the `derived_from` stamp, the last step.
    #[test]
    fn a_write_that_fails_after_its_rows_leaves_the_arena_unchanged() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        a.conn
            .execute_batch(
                "CREATE TRIGGER refuse_derived_from BEFORE INSERT ON _meta
                   WHEN NEW.key = 'derived_from'
                 BEGIN SELECT RAISE(ABORT, 'injected stamp failure'); END;",
            )
            .unwrap();
        let before = whole_image(&mut a.conn);

        let err = write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap_err();
        assert!(
            format!("{err:#}").contains("injected stamp failure"),
            "{err:#}"
        );
        assert!(
            whole_image(&mut a.conn) == before,
            "nothing of a failed write is committed"
        );
        assert_eq!(
            leyline_ts::splice::source_bytes(&a.conn, file_id(&a.conn, "a.go")).unwrap(),
            A.as_bytes(),
        );
    }

    /// Bead `ley-line-open-5db28e`: the `ast.capnp` / `source.capnp`
    /// sidecars are replaced only when the proposal commits. A proposal that
    /// rolls back leaves them byte-identical; they used to be truncated and
    /// rewritten inside the transaction and kept the rolled-back rows.
    #[test]
    fn a_rolled_back_proposal_leaves_the_sidecars_byte_identical() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        let sidecars = [
            a.db.with_extension("ast.capnp"),
            a.db.with_extension("source.capnp"),
        ];
        let before: Vec<Vec<u8>> = sidecars.iter().map(|p| std::fs::read(p).unwrap()).collect();
        assert!(
            before.iter().all(|b| !b.is_empty()),
            "a cold parse writes both"
        );
        a.conn
            .execute_batch(
                "CREATE TRIGGER refuse_derived_from BEFORE INSERT ON _meta
                   WHEN NEW.key = 'derived_from'
                 BEGIN SELECT RAISE(ABORT, 'injected stamp failure'); END;",
            )
            .unwrap();

        write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap_err();

        let after: Vec<Vec<u8>> = sidecars.iter().map(|p| std::fs::read(p).unwrap()).collect();
        assert!(after == before, "a rolled-back proposal changes no sidecar");
        let leftovers: Vec<_> = std::fs::read_dir(a._dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "no temp sidecar is left: {leftovers:?}"
        );
    }

    /// The sidecars a committed proposal writes are in place once it lands.
    #[test]
    fn a_committed_proposal_replaces_the_sidecars() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        let source = a.db.with_extension("source.capnp");
        let before = std::fs::read(&source).unwrap();
        write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        assert_ne!(std::fs::read(&source).unwrap(), before);
    }

    /// Corrupt the head beside the arena, so the head write after `COMMIT`
    /// refuses to chain onto it.
    fn corrupt_head(a: &Arena) {
        std::fs::write(crate::cmd_parse::head_path_for(&a.db), b"not a head").unwrap();
    }

    /// Bead `ley-line-open-5db28e`: a step after `COMMIT` that fails does
    /// not turn an applied proposal into a reported failure. The bytes are
    /// in `source_blobs`, the proposal is accepted, and the failure is
    /// reported beside it.
    #[test]
    fn a_proposal_whose_head_write_fails_after_commit_is_applied() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        corrupt_head(&a);
        let accepted = propose(&a.conn, &Grant::Whole, vec![proposed("a.go", blob(A), A2)])
            .expect("an applied proposal is accepted");
        assert_eq!(accepted.blobs["a.go"], A2.as_bytes().hash());
        let problem = accepted
            .post_commit_error
            .expect("the failed head write is reported");
        assert!(problem.contains("head"), "{problem}");
        let stored = crate::tree::blob_bytes(&a.conn, A2.as_bytes().hash())
            .unwrap()
            .unwrap();
        assert_eq!(stored, A2.as_bytes());

        let clean = arena(&[("a.go", A), ("b.go", B)]);
        let accepted = propose(
            &clean.conn,
            &Grant::Whole,
            vec![proposed("a.go", blob(A), A2)],
        )
        .unwrap();
        assert_eq!(accepted.post_commit_error, None);
    }

    /// A one-file write whose head write fails after `COMMIT` reports the
    /// landed blob and the failure.
    #[test]
    fn a_write_whose_head_write_fails_after_commit_reports_both() {
        let a = arena(&[("a.go", A)]);
        corrupt_head(&a);
        let w = write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        assert_eq!(w.source_blob_hash, A2.as_bytes().hash());
        assert!(w.post_commit_error.is_some());
    }

    const B2: &str = "package a\n\nfunc C() string { return \"see\" }\n";

    fn proposed(path: &str, base: Base, text: &str) -> Proposed {
        Proposed::write(path, base, text.as_bytes().to_vec())
    }

    fn blob(text: &str) -> Base {
        Base::Blob(text.as_bytes().hash())
    }

    /// A proposal lands every file it names in one pass, exactly as a cold
    /// parse of the resulting tree.
    #[test]
    fn a_proposal_lands_all_its_files_as_a_cold_parse() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        let w = propose(
            &a.conn,
            &Grant::Whole,
            vec![proposed("a.go", blob(A), A2), proposed("b.go", blob(B), B2)],
        )
        .unwrap();
        let cold = arena(&[("a.go", A2), ("b.go", B2)]);
        assert_eq!(image(&a.conn, "a.go"), image(&cold.conn, "a.go"));
        assert_eq!(image(&a.conn, "b.go"), image(&cold.conn, "b.go"));
        let crate::store_root::Verification::Valid {
            store_root: cold_root,
            ..
        } = crate::store_root::verify(&cold.db).unwrap()
        else {
            panic!("a cold parse stamps a valid head");
        };
        assert_eq!(w.store_root, Some(cold_root));
    }

    /// A proposal is applied whole or not at all: one change the store
    /// refuses refuses the others.
    #[test]
    fn a_proposal_with_one_invalid_file_changes_nothing() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        let before = whole_image(&mut a.conn);
        let err = propose(
            &a.conn,
            &Grant::Whole,
            vec![proposed("a.go", blob(A), A2), Proposed::rmdir("b.go")],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("b.go"), "{err:#}");
        assert!(
            whole_image(&mut a.conn) == before,
            "nothing of the proposal lands"
        );
    }

    /// A base is the blob its author read. When the file has moved since
    /// and the two edits overlap, the proposal is refused, says which file
    /// moved, to what, and where they overlap, and changes nothing: a stale
    /// overwrite never wins (ADR-0045 T5).
    #[test]
    fn a_stale_base_is_refused_and_names_what_moved() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        let before = whole_image(&mut a.conn);

        let err = propose(
            &a.conn,
            &Grant::Whole,
            vec![
                proposed("a.go", blob(A), "package a\n\nfunc A() int { return 3 }\n"),
                proposed("b.go", blob(B), B2),
            ],
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<Refusal>(),
            Some(&Refusal::Conflict {
                moved: vec![Stale {
                    path: "a.go".to_string(),
                    expected: Some(A.as_bytes().hash()),
                    current: Some(A2.as_bytes().hash()),
                }],
                conflicts: std::collections::BTreeMap::from([(
                    "a.go".to_string(),
                    vec![crate::merge::LineRange { start: 2, end: 3 }]
                )]),
            }),
            "a typed stale refusal: {err:#}"
        );
        assert!(
            whole_image(&mut a.conn) == before,
            "nothing of the proposal lands"
        );
        let message = err.to_string();
        assert!(
            message.contains("'a.go' moved since it was read")
                && message.contains(&A.as_bytes().hash().to_string())
                && message.contains(&A2.as_bytes().hash().to_string()),
            "the refusal names the file and both blobs: {message}"
        );
    }

    /// Bead `ley-line-open-5dc3a5`: a stale refusal names every file that
    /// moved, not only the first, so its author re-reads them all at once.
    #[test]
    fn a_stale_refusal_names_every_moved_file() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        write(&a.conn, &Grant::Whole, "b.go", B2.as_bytes().to_vec()).unwrap();
        // Each edit overlaps the other writer's on the same line.
        let a_ours = A.replace("return 1", "return 7");
        let b_ours = B.replace("\"c\"", "\"x\"");
        let err = propose(
            &a.conn,
            &Grant::Whole,
            vec![
                proposed("a.go", blob(A), &a_ours),
                proposed("b.go", blob(B), &b_ours),
            ],
        )
        .unwrap_err();
        let refusal = err.downcast_ref::<Refusal>().expect("typed");
        assert_eq!(
            refusal.moved(),
            [
                Stale {
                    path: "a.go".to_string(),
                    expected: Some(A.as_bytes().hash()),
                    current: Some(A2.as_bytes().hash()),
                },
                Stale {
                    path: "b.go".to_string(),
                    expected: Some(B.as_bytes().hash()),
                    current: Some(B2.as_bytes().hash()),
                },
            ],
            "{err:#}"
        );
        let message = err.to_string();
        assert!(
            message.contains("'a.go' moved") && message.contains("'b.go' moved"),
            "{message}"
        );
    }

    /// Bead `ley-line-open-5dc3a5`: every refusal a client can act on is
    /// typed, so it is told apart from an internal error, and changes
    /// nothing.
    #[test]
    fn every_refusal_is_typed_and_changes_nothing() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        let before = whole_image(&mut a.conn);
        // Takes the connection rather than capturing it, so `whole_image`
        // can borrow it mutably between refusals.
        let refusal = |conn: &Connection, grant: &Grant, writes: Vec<Proposed>| -> Refusal {
            let err = propose(conn, grant, writes).unwrap_err();
            err.downcast_ref::<Refusal>()
                .unwrap_or_else(|| panic!("an untyped refusal: {err:#}"))
                .clone()
        };
        let only_b = Grant::Paths(BTreeSet::from(["b.go".to_string()]));

        assert_eq!(refusal(&a.conn, &Grant::Whole, vec![]), Refusal::Empty);
        assert_eq!(
            refusal(&a.conn, &only_b, vec![proposed("a.go", Base::Any, A2)]),
            Refusal::OutsideGrant {
                path: "a.go".to_string()
            }
        );
        assert_eq!(
            refusal(
                &a.conn,
                &Grant::Whole,
                vec![proposed("z.go", Base::Any, A2)]
            ),
            Refusal::NoSuchFile {
                path: "z.go".to_string()
            }
        );
        assert_eq!(
            refusal(
                &a.conn,
                &Grant::Whole,
                vec![
                    proposed("a.go", Base::Any, A2),
                    proposed("a.go", Base::Any, A)
                ]
            ),
            Refusal::DuplicatePath {
                path: "a.go".to_string()
            }
        );
        assert_eq!(
            refusal(&a.conn, &Grant::Whole, vec![Proposed::rmdir("a.go")]),
            Refusal::NotADirectory {
                path: "a.go".to_string()
            }
        );
        assert_eq!(whole_image(&mut a.conn), before);

        a.conn
            .execute(
                "UPDATE _source SET path = '/elsewhere/b.go' WHERE id = 'b.go'",
                [],
            )
            .unwrap();
        assert!(matches!(
            refusal(
                &a.conn,
                &Grant::Whole,
                vec![proposed("a.go", Base::Any, A2), proposed("b.go", Base::Any, B2)]
            ),
            Refusal::DifferentRoots { path, .. } if path == "b.go"
        ));
        a.conn
            .execute("UPDATE _source SET path = NULL WHERE id = 'b.go'", [])
            .unwrap();
        assert_eq!(
            refusal(
                &a.conn,
                &Grant::Whole,
                vec![proposed("b.go", Base::Any, B2)]
            ),
            Refusal::NoTreeRoot {
                path: "b.go".to_string()
            }
        );
    }

    /// Bead `ley-line-open-5dc3a5`, as ADR-0045 T1 leaves it: bases are
    /// checked against the manifest, whose file entries always name a blob.
    /// A manifest entry without one is a broken store, not a refusal: every
    /// proposal naming it fails closed and nothing lands.
    #[test]
    fn a_manifest_entry_without_a_blob_fails_closed() {
        let mut a = arena(&[("a.go", A)]);
        a.conn
            .execute("UPDATE _tree SET blob_hash = NULL WHERE path = 'a.go'", [])
            .unwrap();
        let before = whole_image(&mut a.conn);
        for base in [Base::Blob(Hash::ZERO), Base::Any] {
            let err =
                propose(&a.conn, &Grant::Whole, vec![proposed("a.go", base, A2)]).unwrap_err();
            assert!(err.downcast_ref::<Refusal>().is_none(), "{err:#}");
            assert!(format!("{err:#}").contains("no blob_hash"), "{err:#}");
        }
        assert!(whole_image(&mut a.conn) == before, "nothing lands");
    }

    /// One proposal is one tree: files recorded under different roots are
    /// refused together, since one pass projects one tree.
    #[test]
    fn a_proposal_spanning_two_trees_is_refused() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        a.conn
            .execute(
                "UPDATE _source SET path = '/elsewhere/b.go' WHERE id = 'b.go'",
                [],
            )
            .unwrap();
        let before = whole_image(&mut a.conn);
        let err = propose(
            &a.conn,
            &Grant::Whole,
            vec![proposed("a.go", blob(A), A2), proposed("b.go", blob(B), B2)],
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("not the proposal's tree"),
            "{err:#}"
        );
        assert!(
            whole_image(&mut a.conn) == before,
            "nothing of the proposal lands"
        );
    }

    /// Every path of a proposal must be inside the grant, or none lands.
    #[test]
    fn a_proposal_reaching_outside_its_grant_changes_nothing() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        let before = whole_image(&mut a.conn);
        let grant = Grant::Paths(BTreeSet::from(["a.go".to_string()]));
        let err = propose(
            &a.conn,
            &grant,
            vec![proposed("a.go", blob(A), A2), proposed("b.go", blob(B), B2)],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("outside the grant"), "{err:#}");
        assert!(
            whole_image(&mut a.conn) == before,
            "nothing of the proposal lands"
        );
    }

    #[test]
    fn a_write_to_a_file_the_arena_does_not_hold_is_refused() {
        let mut a = arena(&[("a.go", A)]);
        let before = whole_image(&mut a.conn);
        let err = write(&a.conn, &Grant::Whole, "z.go", A2.as_bytes().to_vec()).unwrap_err();
        assert!(format!("{err:#}").contains("no such file"), "{err:#}");
        assert_eq!(whole_image(&mut a.conn), before);
    }

    /// `check` decides as `propose` would, landing nothing: an overlapping
    /// edit against a moved base is refused with `propose`'s refusal, one
    /// outside the grant is refused, and an edit that merges is accepted.
    #[test]
    fn check_decides_as_propose_and_lands_nothing() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        let before = whole_image(&mut a.conn);

        let overlapping = vec![proposed(
            "a.go",
            blob(A),
            "package a\n\nfunc A() int { return 3 }\n",
        )];
        let err = check(&a.conn, &Grant::Whole, overlapping.clone()).unwrap_err();
        let want = propose(&a.conn, &Grant::Whole, overlapping).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Refusal>(),
            want.downcast_ref::<Refusal>()
        );
        assert!(matches!(
            err.downcast_ref::<Refusal>(),
            Some(Refusal::Conflict { .. })
        ));

        let narrow = Grant::Paths(BTreeSet::from(["b.go".to_string()]));
        let err = check(&a.conn, &narrow, vec![proposed("a.go", Base::Any, A)]).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<Refusal>(),
            Some(Refusal::OutsideGrant { .. })
        ));

        check(&a.conn, &Grant::Whole, vec![proposed("b.go", blob(B), B2)]).unwrap();
        assert!(whole_image(&mut a.conn) == before, "a check lands nothing");
    }

    /// Bead `ley-line-open-12d305`: a proposal against a moved base reads
    /// the base's bytes to merge. A base blob whose bytes were changed under
    /// its key is refused with a typed error naming the path and the blob,
    /// and nothing lands.
    #[test]
    fn a_tampered_merge_base_is_refused_naming_the_path_and_blob() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        let base = A.as_bytes().hash();
        a.conn
            .execute(
                "UPDATE source_blobs SET blob_bytes = ?1 WHERE blob_hash = ?2",
                rusqlite::params![B.as_bytes(), base.as_bytes().as_slice()],
            )
            .unwrap();
        let before = whole_image(&mut a.conn);
        let err = propose(
            &a.conn,
            &Grant::Whole,
            vec![proposed("a.go", Base::Blob(base), B2)],
        )
        .unwrap_err();
        let tampered = err
            .downcast_ref::<leyline_core::source_blob::SourceBlobError>()
            .expect("a typed source-blob refusal");
        assert_eq!(tampered.path.as_deref(), Some("a.go"));
        assert_eq!(tampered.blob, base);
        let msg = format!("{err:#}");
        assert!(
            msg.contains("a.go") && msg.contains(&base.to_string()),
            "{msg}"
        );
        assert!(
            whole_image(&mut a.conn) == before,
            "a refused proposal lands nothing"
        );
    }

    /// The written bytes, not the disk's, are what the arena holds: the
    /// cold parse is handed the write and never reads the file.
    #[test]
    fn a_write_does_not_read_or_touch_the_file_on_disk() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        let disk = a._src.path().join("a.go");
        write(&a.conn, &Grant::Whole, "a.go", A2.as_bytes().to_vec()).unwrap();
        assert_eq!(std::fs::read_to_string(&disk).unwrap(), A);
        std::fs::remove_file(&disk).unwrap();
        write(&a.conn, &Grant::Whole, "a.go", B.as_bytes().to_vec()).unwrap();
        assert_eq!(
            leyline_ts::splice::source_bytes(&a.conn, file_id(&a.conn, "a.go")).unwrap(),
            B.as_bytes(),
        );
    }

    // ── structural proposals: create, delete, rename (bead 47fb03) ──────

    const C: &str = "package a\n\nfunc D() int { return 4 }\n";

    /// The `storeRoot` a verified head names.
    fn verified_root(db: &Path) -> Hash {
        match crate::store_root::verify(db).unwrap() {
            crate::store_root::Verification::Valid { store_root, .. } => store_root,
            other => panic!("the head does not verify: {other:?}"),
        }
    }

    fn source_ids(conn: &Connection) -> Vec<String> {
        let mut stmt = conn.prepare("SELECT id FROM _source ORDER BY id").unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// Rows a file's `file_id` still owns anywhere in the projection.
    fn rows_of_file_id(conn: &Connection, fid: leyline_schema::FileId) -> i64 {
        let (lo, hi) = leyline_schema::file_nid_range(fid);
        let count = |sql: &str| -> i64 { conn.query_row(sql, [lo, hi], |r| r.get(0)).unwrap() };
        count("SELECT count(*) FROM _ast WHERE nid BETWEEN ?1 AND ?2")
            + count("SELECT count(*) FROM node_defs WHERE nid BETWEEN ?1 AND ?2")
            + count("SELECT count(*) FROM node_refs WHERE nid BETWEEN ?1 AND ?2")
    }

    fn refusal_of(err: &anyhow::Error) -> Refusal {
        err.downcast_ref::<Refusal>()
            .unwrap_or_else(|| panic!("an untyped refusal: {err:#}"))
            .clone()
    }

    /// A create lands the new file exactly as a cold parse of the tree that
    /// holds it, under a `file_id` of its own, and moves the head's root to
    /// the cold parse's.
    #[test]
    fn a_create_lands_the_new_file_as_a_cold_parse_of_the_tree_holding_it() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        let accepted = propose(
            &a.conn,
            &Grant::Whole,
            vec![Proposed::create("sub/c.go", C.as_bytes().to_vec())],
        )
        .unwrap();
        assert_eq!(accepted.blobs["sub/c.go"], C.as_bytes().hash());
        assert!(accepted.removed.is_empty());
        let cold = arena(&[("a.go", A), ("b.go", B), ("sub/c.go", C)]);
        assert_eq!(image(&a.conn, "sub/c.go"), image(&cold.conn, "sub/c.go"));
        assert_eq!(image(&a.conn, "a.go"), image(&cold.conn, "a.go"));
        let ids: BTreeSet<leyline_schema::FileId> = ["a.go", "b.go", "sub/c.go"]
            .iter()
            .map(|p| file_id(&a.conn, p))
            .collect();
        assert_eq!(ids.len(), 3, "the created file has a file_id of its own");
        assert_eq!(
            leyline_ts::splice::source_bytes(&a.conn, file_id(&a.conn, "sub/c.go")).unwrap(),
            C.as_bytes()
        );
        assert_eq!(accepted.store_root.unwrap(), verified_root(&a.db));
        assert_eq!(accepted.store_root.unwrap(), verified_root(&cold.db));
        assert!(
            !a._src.path().join("sub/c.go").exists(),
            "a proposal writes no file"
        );
    }

    /// A delete removes every row the file's parse produced, in the
    /// proposal's transaction, and the head's root is the cold parse's of
    /// the tree without it.
    #[test]
    fn a_delete_removes_the_files_rows_as_a_cold_parse_of_the_rest() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        let fid = file_id(&a.conn, "b.go");
        assert!(rows_of_file_id(&a.conn, fid) > 0);
        let accepted = propose(
            &a.conn,
            &Grant::Whole,
            vec![Proposed::delete("b.go", blob(B))],
        )
        .unwrap();
        assert_eq!(accepted.removed, BTreeSet::from(["b.go".to_string()]));
        assert!(accepted.blobs.is_empty());
        assert_eq!(source_ids(&a.conn), ["a.go"]);
        assert_eq!(rows_of_file_id(&a.conn, fid), 0, "no row of b.go is left");
        let defs: i64 = a
            .conn
            .query_row(
                "SELECT count(*) FROM node_defs WHERE token = 'C'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(defs, 0, "b.go's definition left with it");
        let cold = arena(&[("a.go", A)]);
        assert_eq!(image(&a.conn, "a.go"), image(&cold.conn, "a.go"));
        assert_eq!(accepted.store_root.unwrap(), verified_root(&a.db));
        assert_eq!(accepted.store_root.unwrap(), verified_root(&cold.db));
        assert!(
            a._src.path().join("b.go").exists(),
            "a proposal removes no file from disk"
        );
    }

    /// A create is refused when the path holds a file: stale, read as no
    /// file, now that file's blob. A delete or replace against a file that
    /// was deleted since is stale with no current blob.
    #[test]
    fn a_create_over_a_file_and_a_change_to_a_deleted_file_are_stale() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        let before = whole_image(&mut a.conn);
        let err = propose(
            &a.conn,
            &Grant::Whole,
            vec![Proposed::create("b.go", C.as_bytes().to_vec())],
        )
        .unwrap_err();
        assert_eq!(
            refusal_of(&err),
            Refusal::Stale(vec![Stale {
                path: "b.go".into(),
                expected: None,
                current: Some(B.as_bytes().hash()),
            }])
        );
        assert!(err.to_string().contains("read no file"), "{err}");
        assert!(whole_image(&mut a.conn) == before);

        propose(
            &a.conn,
            &Grant::Whole,
            vec![Proposed::delete("b.go", Base::Any)],
        )
        .unwrap();
        let before = whole_image(&mut a.conn);
        for change in [
            Proposed::delete("b.go", blob(B)),
            proposed("b.go", blob(B), B2),
        ] {
            let err = propose(&a.conn, &Grant::Whole, vec![change]).unwrap_err();
            assert_eq!(
                refusal_of(&err),
                Refusal::Stale(vec![Stale {
                    path: "b.go".into(),
                    expected: Some(B.as_bytes().hash()),
                    current: None,
                }])
            );
        }
        let err = propose(
            &a.conn,
            &Grant::Whole,
            vec![Proposed::delete("b.go", Base::Any)],
        )
        .unwrap_err();
        assert_eq!(
            refusal_of(&err),
            Refusal::NoSuchFile {
                path: "b.go".into()
            }
        );
        assert!(whole_image(&mut a.conn) == before);
    }

    /// A delete against a file that moved since it was read is stale.
    #[test]
    fn a_delete_against_a_moved_file_is_stale_and_changes_nothing() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        write(&a.conn, &Grant::Whole, "b.go", B2.as_bytes().to_vec()).unwrap();
        let before = whole_image(&mut a.conn);
        let err = propose(
            &a.conn,
            &Grant::Whole,
            vec![Proposed::delete("b.go", blob(B))],
        )
        .unwrap_err();
        assert_eq!(
            refusal_of(&err),
            Refusal::Stale(vec![Stale {
                path: "b.go".into(),
                expected: Some(B.as_bytes().hash()),
                current: Some(B2.as_bytes().hash()),
            }])
        );
        assert!(whole_image(&mut a.conn) == before);
    }

    /// A rename is one proposal: the source deleted against the blob it
    /// held, the target created with its bytes. It lands as a cold parse of
    /// the renamed tree.
    #[test]
    fn a_rename_is_one_proposal_that_lands_as_a_cold_parse_of_the_renamed_tree() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        let accepted = propose(
            &a.conn,
            &Grant::Whole,
            vec![
                Proposed::delete("a.go", blob(A)),
                Proposed::create("moved/a.go", A.as_bytes().to_vec()),
            ],
        )
        .unwrap();
        assert_eq!(source_ids(&a.conn), ["b.go", "moved/a.go"]);
        let cold = arena(&[("b.go", B), ("moved/a.go", A)]);
        assert_eq!(
            image(&a.conn, "moved/a.go"),
            image(&cold.conn, "moved/a.go")
        );
        assert_eq!(accepted.store_root.unwrap(), verified_root(&cold.db));
    }

    /// A rename over an existing file replaces it against the blob the
    /// renamer read.
    #[test]
    fn a_rename_over_an_existing_file_replaces_it() {
        let a = arena(&[("a.go", A), ("b.go", B)]);
        propose(
            &a.conn,
            &Grant::Whole,
            vec![
                Proposed::delete("a.go", blob(A)),
                proposed("b.go", blob(B), A),
            ],
        )
        .unwrap();
        assert_eq!(source_ids(&a.conn), ["b.go"]);
        assert_eq!(
            leyline_ts::splice::source_bytes(&a.conn, file_id(&a.conn, "b.go")).unwrap(),
            A.as_bytes()
        );
    }

    /// A rename whose create is refused leaves its source in place: the
    /// delete is not applied alone.
    #[test]
    fn a_rename_whose_create_is_refused_leaves_the_source_in_place() {
        let mut a = arena(&[("a.go", A), ("b.go", B)]);
        let before = whole_image(&mut a.conn);
        for target in [
            Proposed::create("b.go", A.as_bytes().to_vec()),
            Proposed::create("b.go/c.go", A.as_bytes().to_vec()),
            Proposed::create("../c.go", A.as_bytes().to_vec()),
        ] {
            let err = propose(
                &a.conn,
                &Grant::Whole,
                vec![Proposed::delete("a.go", blob(A)), target.clone()],
            )
            .unwrap_err();
            assert!(
                err.downcast_ref::<Refusal>().is_some(),
                "{target:?}: {err:#}"
            );
            assert!(
                whole_image(&mut a.conn) == before,
                "{target:?} changed the arena"
            );
        }
        assert_eq!(source_ids(&a.conn), ["a.go", "b.go"]);
    }

    /// A create the store cannot hold is refused before anything changes:
    /// a path that is not plain and relative, a path under a file, a path
    /// that is a directory.
    #[test]
    fn a_create_the_store_cannot_hold_is_refused() {
        let mut a = arena(&[("a.go", A), ("lib.go/b.go", B)]);
        let before = whole_image(&mut a.conn);
        let refused = |writes: Vec<Proposed>| {
            refusal_of(&propose(&a.conn, &Grant::Whole, writes).unwrap_err())
        };
        let create = |path: &str| Proposed::create(path, C.as_bytes().to_vec());

        for path in [
            "",
            "/abs.go",
            "../up.go",
            "./c.go",
            "x//c.go",
            "x/../c.go",
            "x/",
        ] {
            assert_eq!(
                refused(vec![create(path)]),
                Refusal::MalformedPath { path: path.into() },
                "{path:?}"
            );
        }
        assert_eq!(
            refused(vec![create("a.go/c.go")]),
            Refusal::PathConflict {
                path: "a.go/c.go".into(),
                other: "a.go".into()
            }
        );
        // ADR-0045 T1: `lib.go` is a directory entry, so a file there
        // exists already.
        assert_eq!(
            refused(vec![create("lib.go")]),
            Refusal::Exists {
                path: "lib.go".into()
            }
        );
        assert_eq!(
            refused(vec![create("n/c.go"), create("n/c.go/d.go")]),
            Refusal::PathConflict {
                path: "n/c.go/d.go".into(),
                other: "n/c.go".into()
            }
        );
        assert_eq!(
            refused(vec![Proposed::delete("a.go", Base::Absent)]),
            Refusal::MalformedBase {
                path: "a.go".into()
            }
        );
        let only_a = Grant::Paths(BTreeSet::from(["a.go".to_string()]));
        let err = propose(&a.conn, &only_a, vec![create("c.go")]).unwrap_err();
        assert_eq!(
            refusal_of(&err),
            Refusal::OutsideGrant {
                path: "c.go".into()
            }
        );
        assert!(whole_image(&mut a.conn) == before);

        // The proposal's own delete frees the path: a file becomes a
        // directory in one change.
        propose(
            &a.conn,
            &Grant::Whole,
            vec![Proposed::delete("a.go", blob(A)), create("a.go/c.go")],
        )
        .unwrap();
        assert_eq!(source_ids(&a.conn), ["a.go/c.go", "lib.go/b.go"]);
    }

    /// A store that holds no file yet takes its first create under the
    /// root its parse recorded.
    #[test]
    fn the_first_create_in_an_empty_store_lands_under_the_recorded_root() {
        let a = arena(&[]);
        propose(
            &a.conn,
            &Grant::Whole,
            vec![Proposed::create("c.go", C.as_bytes().to_vec())],
        )
        .unwrap();
        let cold = arena(&[("c.go", C)]);
        assert_eq!(image(&a.conn, "c.go"), image(&cold.conn, "c.go"));
        let recorded: String = a
            .conn
            .query_row("SELECT path FROM _source WHERE id = 'c.go'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            Path::new(&recorded),
            a._src.path().canonicalize().unwrap().join("c.go")
        );
    }

    /// An execution/v1 `writeScope` (bead `ley-line-open-483134`): exact
    /// files and `/`-terminated directory trees.
    #[test]
    fn a_write_scope_covers_its_files_and_everything_under_its_trees() {
        let scope = |entries: &[&str]| {
            Grant::from_write_scope(&entries.iter().map(|e| e.to_string()).collect::<Vec<_>>())
        };
        let g = scope(&["src/a.rs", "docs/"]);
        // Files: the named one, and anything at any depth under a tree.
        assert!(g.covers("src/a.rs"));
        assert!(g.covers("docs/new.md"));
        assert!(g.covers("docs/adr/0001.md"));
        assert!(!g.covers("src/b.rs"));
        assert!(!g.covers("new.md"));
        // A tree is a directory: neither a file of that name nor a sibling
        // sharing its spelling is inside it.
        assert!(!g.covers("docs"));
        assert!(!g.covers("docs2/x.md"));
        assert!(!g.covers("src/a.rs/x"));
        assert!(!g.covers("src/a.rsx"));

        // Directories: a tree, anything under it, and the ancestors of a
        // granted file or tree (so they can be created on the way to it).
        assert!(g.covers_dir("docs"));
        assert!(g.covers_dir("docs/adr"));
        assert!(g.covers_dir("src"));
        assert!(!g.covers_dir("src/a.rs"));
        assert!(!g.covers_dir("other"));
        assert!(!g.covers_dir("doc"));
        assert!(!g.covers_dir("docs2"));
        let deep = scope(&["a/b/c/"]);
        assert!(deep.covers_dir("a"));
        assert!(deep.covers_dir("a/b"));
        assert!(deep.covers_dir("a/b/c/d"));
        assert!(!deep.covers_dir("a/x"));

        // Removal: a granted tree and what is beneath it, never an ancestor
        // of a granted file or tree.
        assert!(g.covers_rmdir("docs"));
        assert!(g.covers_rmdir("docs/adr"));
        assert!(!g.covers_rmdir("src"));
        assert!(deep.covers_rmdir("a/b/c"));
        assert!(deep.covers_rmdir("a/b/c/d"));
        assert!(!deep.covers_rmdir("a/b"));
        assert!(!deep.covers_rmdir("a"));
        assert!(Grant::Whole.covers_rmdir("a"));

        // "/" is the whole workspace; no entries is nothing.
        assert_eq!(scope(&["/"]), Grant::Whole);
        assert!(!scope(&[]).covers("a"));
        assert!(!scope(&[]).covers_dir("a"));
    }

    #[test]
    fn grant_paths_covers_exactly_its_paths() {
        let g = Grant::Paths(BTreeSet::from(["a/b.go".to_string()]));
        assert!(g.covers("a/b.go"));
        assert!(!g.covers("a/c.go"));
        assert!(!g.covers("a"));
        assert!(Grant::Whole.covers("anything"));
    }

    #[test]
    fn the_tree_root_is_the_directory_above_the_relative_path() {
        assert_eq!(
            tree_root_dir(Path::new("/w/src/pkg/a.go"), "pkg/a.go").unwrap(),
            PathBuf::from("/w/src"),
        );
        assert!(tree_root_dir(Path::new("/w/src/pkg/a.go"), "other/a.go").is_err());
    }

    // ── merge commutativity on the conflict-free fragment (bead 238c85) ──

    /// One edit in base coordinates: base lines `[start, end)` replaced by
    /// `with`.
    #[derive(Clone, Debug)]
    struct Edit {
        start: usize,
        end: usize,
        with: Vec<&'static str>,
    }

    fn lines(ls: &[&str]) -> Vec<u8> {
        ls.iter()
            .flat_map(|l| [l.as_bytes(), b"\n"].concat())
            .collect()
    }

    fn applied(base: &[&'static str], e: &Edit) -> Vec<u8> {
        let mut out = base[..e.start].to_vec();
        out.extend(&e.with);
        out.extend(&base[e.end..]);
        lines(&out)
    }

    /// What one order of two proposals lands: the merged bytes, or the
    /// second proposal's typed refusal.
    type Landed = std::result::Result<Vec<u8>, Refusal>;

    /// What lands at `path` when it holds `first`, which replaced `base`,
    /// and `second` is proposed against `base`: the second's base is stale,
    /// so it is merged (ADR-0045 T5). Decided exactly as `propose` decides
    /// it ([`decide`]), without committing.
    fn second_lands(conn: &Connection, path: &str, base: &[u8], second: &[u8]) -> Landed {
        let w = Proposed::write(path, Base::Blob(base.hash()), second.to_vec());
        match decide(conn, vec![w]) {
            Ok((plans, _)) => match &plans[..] {
                [
                    Plan {
                        change: Change::Write { bytes, .. },
                        ..
                    },
                ] => Ok(bytes.clone()),
                _ => panic!("one write plans one write"),
            },
            Err(e) => Err(refusal_of(&e)),
        }
    }

    /// Both arrival orders of each case's two edits, through the store:
    /// each case gets two paths holding its base, `xy` takes `x` and `yx`
    /// takes `y` in one accepted proposal, and the other edit is then
    /// decided against each with the base as the blob its author read.
    fn both_orders(cases: &[(Vec<&'static str>, Edit, Edit)]) -> Vec<(Landed, Landed)> {
        let a = arena(&[]);
        let base = |i: usize| lines(&cases[i].0);
        let paths = |i: usize| (format!("c{i}/xy.txt"), format!("c{i}/yx.txt"));
        let mut creates = Vec::new();
        let mut firsts = Vec::new();
        for (i, (b, x, y)) in cases.iter().enumerate() {
            let (xy, yx) = paths(i);
            creates.push(Proposed::create(xy.clone(), base(i)));
            creates.push(Proposed::create(yx.clone(), base(i)));
            firsts.push(Proposed::write(
                xy,
                Base::Blob(base(i).hash()),
                applied(b, x),
            ));
            firsts.push(Proposed::write(
                yx,
                Base::Blob(base(i).hash()),
                applied(b, y),
            ));
        }
        propose(&a.conn, &Grant::Whole, creates).unwrap();
        propose(&a.conn, &Grant::Whole, firsts).unwrap();
        cases
            .iter()
            .enumerate()
            .map(|(i, (b, x, y))| {
                let (xy, yx) = paths(i);
                (
                    second_lands(&a.conn, &xy, &base(i), &applied(b, y)),
                    second_lands(&a.conn, &yx, &base(i), &applied(b, x)),
                )
            })
            .collect()
    }

    /// A base over the two-line alphabet {a, b} (repeated lines are where
    /// Myers alignment has choices) and two edits disjoint in its
    /// coordinates: the first ends at or before the second starts, and
    /// two insertions never share a point.
    fn disjoint_edits() -> impl proptest::strategy::Strategy<Value = (Vec<&'static str>, Edit, Edit)>
    {
        use proptest::prelude::*;
        let line = || prop_oneof![Just("a"), Just("b")];
        proptest::collection::vec(line(), 0..8)
            .prop_flat_map(move |base| {
                let n = base.len();
                (Just(base), 0..=n)
            })
            .prop_flat_map(move |(base, s1)| {
                let n = base.len();
                (Just(base), Just(s1), s1..=n)
            })
            .prop_flat_map(move |(base, s1, e1)| {
                let n = base.len();
                (Just(base), Just(s1), Just(e1), e1..=n)
            })
            .prop_flat_map(move |(base, s1, e1, s2)| {
                let n = base.len();
                (
                    Just(base),
                    Just(s1),
                    Just(e1),
                    Just(s2),
                    s2..=n,
                    proptest::collection::vec(line(), 0..4),
                    proptest::collection::vec(line(), 0..4),
                )
            })
            .prop_filter(
                "two insertions at one point overlap",
                |(_, s1, e1, s2, e2, _, _)| !(s1 == e1 && e1 == s2 && s2 == e2),
            )
            .prop_map(|(base, s1, e1, s2, e2, w1, w2)| {
                (
                    base,
                    Edit {
                        start: s1,
                        end: e1,
                        with: w1,
                    },
                    Edit {
                        start: s2,
                        end: e2,
                        with: w2,
                    },
                )
            })
    }

    /// Whether both orders agree: the same bytes, or a refusal in both.
    fn commute(orders: &(Landed, Landed)) -> bool {
        match orders {
            (Ok(l), Ok(r)) => l == r,
            (Err(_), Err(_)) => true,
            _ => false,
        }
    }

    /// Two proposals whose edits are disjoint in their shared base land the
    /// same bytes in either arrival order, or are refused in both (bead
    /// `ley-line-open-238c85`): 10,000 cases drawn from the fixed seed
    /// `0x238c85`, each decided by the store as `propose` decides it. A
    /// failure names the smallest disagreeing case.
    #[test]
    fn disjoint_stale_proposals_commute() {
        use proptest::strategy::{Strategy, ValueTree};
        use proptest::test_runner::{Config, RngSeed, TestRunner};
        let mut runner = TestRunner::new(Config {
            rng_seed: RngSeed::Fixed(0x238c85),
            ..Config::default()
        });
        let strategy = disjoint_edits();
        let cases: Vec<_> = (0..10_000)
            .map(|_| strategy.new_tree(&mut runner).unwrap().current())
            .collect();
        let decided: Vec<_> = cases
            .chunks(1_000)
            .flat_map(|chunk| chunk.iter().cloned().zip(both_orders(chunk)))
            .collect();
        // The property is not vacuous: both clean merges and refusals occur,
        // and some clean merges are not the two edits applied in base
        // coordinates (Myers re-aligned a repeated line), yet still commute.
        let clean = decided.iter().filter(|(_, o)| o.0.is_ok()).count();
        let refused = decided.iter().filter(|(_, o)| o.0.is_err()).count();
        let mut realigned_cases: Vec<_> = decided
            .iter()
            .filter(|((b, x, y), o)| {
                let (lo, hi) = if x.start <= y.start { (x, y) } else { (y, x) };
                let mut both = b[..lo.start].to_vec();
                both.extend(&lo.with);
                both.extend(&b[lo.end..hi.start]);
                both.extend(&hi.with);
                both.extend(&b[hi.end..]);
                o.0.as_ref().is_ok_and(|bytes| *bytes != lines(&both))
            })
            .collect();
        realigned_cases.sort_by_key(|((b, x, y), _)| b.len() + x.with.len() + y.with.len());
        let realigned = realigned_cases.len();
        eprintln!(
            "10000 cases: {clean} clean, {refused} refused, {realigned} clean but re-aligned; \
             the smallest re-aligned: {:?}",
            realigned_cases.first().map(|(case, o)| (
                case,
                o.0.as_ref()
                    .map(|b| String::from_utf8_lossy(b).into_owned())
            ))
        );
        assert!(
            clean > 1_000 && refused > 1_000,
            "{clean} clean, {refused} refused"
        );
        let mut disagree: Vec<_> = decided
            .into_iter()
            .filter(|(_, orders)| !commute(orders))
            .collect();
        disagree.sort_by_key(|((b, x, y), _)| b.len() + x.with.len() + y.with.len());
        assert!(
            disagree.is_empty(),
            "{} of 10000 cases land differently by arrival order; the smallest: {:?}",
            disagree.len(),
            disagree.first()
        );
    }
}
