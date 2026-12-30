//! The store-backed filesystem core behind LLO's virtio-fs device (ADR-0044
//! V2, bead `ley-line-open-f1ea99`) and, with the `mount` feature, behind
//! the host's FUSE and NFS clients ([`host`], ADR-0045 T8).
//!
//! [`StoreFs`] answers the FUSE requests a guest's file syscalls become —
//! LOOKUP, GETATTR, READDIR, READDIRPLUS, OPENDIR, OPEN, READ, WRITE,
//! FLUSH, FSYNC, RELEASE, SETATTR, CREATE, UNLINK, RENAME, MKDIR and RMDIR —
//! from the store, and lands changes as ADR-0042 proposals:
//!
//! - **Reads** resolve a path through the store's manifest (`_tree`,
//!   ADR-0045 T1: every file of any language with its git mode, every
//!   symlink, every directory) to its blob in `source_blobs`. An open reads
//!   the blob once; every READ on that handle serves those bytes.
//! - **OPEN for writing** records the blob it read as the handle's base;
//!   **CREATE** opens a handle whose base is "no file". WRITE and a SETATTR
//!   of the size stage bytes on the handle, whatever the store holds now.
//! - **FLUSH and FSYNC** propose the staged bytes against the handle's base
//!   through [`Store::propose`], on the store's one
//!   writer: a replace, or a create for a created file. When another writer
//!   moved the file since the base, the store merges the two three ways
//!   (ADR-0045 T5): a clean merge lands, and the next open serves the
//!   merged bytes; overlapping edits are `ESTALE`. An accepted proposal
//!   advances the handle's base to the bytes it proposed and, when a checkout
//!   is attached, is materialized into it. The handle keeps serving those
//!   bytes after a merge: its writer may still be inside a save. A refusal is the request's [`Errno`]
//!   ([`errno_for`]). The staged bytes stay, so the next FLUSH answers the
//!   same.
//! - **UNLINK** proposes a delete; **RENAME** of a file proposes the delete
//!   of the old path and the create (or replace) of the new one as one
//!   proposal, so a write-temp-then-rename save is one change; RENAME of a
//!   directory is one proposal over every path under it.
//! - **MKDIR**, **RMDIR**, **SYMLINK** and a SETATTR of the mode are
//!   proposals; **READLINK** answers a symlink's stored target.
//! - **RELEASE** drops the handle. The Linux FUSE client does not return a
//!   RELEASE error to `close`, so FLUSH is the commit point.
//!
//! A created file lives in this filesystem's session from CREATE until its
//! first FLUSH lands it (or UNLINK drops it); every name a guest can make is
//! a name the store holds. A second open of it before then reads what the
//! session holds. Once either has landed, the other's edit is one made from
//! what it read: merged, or `ESTALE`.
//!
//! **Requests may overlap** (ADR-0050 W4). A caller may ask from as many
//! threads as it likes; what each is answered, and what they leave, is as if
//! they had come one after the other. A request claims the paths it looks at
//! or changes for as long as it takes (`claims.rs`), so it waits only for
//! others on the same paths. What an open holds has a lock of its own.
//!
//! **Read freshness** (ADR-0044 V3): nothing can tell the guest a path
//! changed, so every OPEN reaches the store and reads the current blob, a
//! read-only open lets the guest keep its cached pages only when the blob is
//! the one the previous open served ([`Opened`]), and entry and attribute
//! timeouts are short only for recently changed paths ([`Freshness`]).
//!
//! **File times** (bead `ley-line-open-b8100d`): a node's [`Attr::mtime`]
//! is the time of the latest change this filesystem recorded to its path,
//! strictly increasing per path, or the [`Clock`]'s origin when it recorded
//! none; git's stat check sees every change, same-size edits included.
//!
//! Errors are Linux errno values whatever the host is: the guest is Linux.
//!
//! The crate adds no persisted state; it reads the tables
//! `source_write` and `checkout` own and writes only through them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use leyline_cli_lib::daemon::db_pool::{LiveDb, off_the_runtime};
use leyline_cli_lib::merge::{LineRange, changed_lines};
use leyline_cli_lib::source_write::batch::{self, Landed, Precheck, Proposal};
use leyline_cli_lib::source_write::{self, Accepted, Base, Change, Grant, Mode, Proposed, Refusal};
use leyline_cli_lib::tree::{self as store_tree, Entry as StoreEntry};
use leyline_core::Hash;
use parking_lot::{Mutex, MutexGuard};
use rusqlite::{Connection, OptionalExtension};

mod claims;
pub mod daemon;
mod derived;
#[cfg(feature = "mount")]
pub mod host;
pub mod share;
pub use daemon::{DaemonShares, scope_for};
pub use derived::{DEFAULT_LIMIT as DEFAULT_SCRATCH_LIMIT, Derived};
pub use share::StoreShare;

use claims::{Claim, Claims, Use};
use derived::{Scratch, ScratchStat, builtin_derived, errno_of, same_file};

#[cfg(test)]
mod daemon_tests;
#[cfg(test)]
mod derived_tests;
#[cfg(test)]
mod overlap_tests;
#[cfg(test)]
mod share_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tree_tests;

/// A Linux errno value: what a refused request answers the guest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Errno(pub i32);

impl Errno {
    pub const EPERM: Errno = Errno(1);
    pub const ENOENT: Errno = Errno(2);
    pub const EIO: Errno = Errno(5);
    pub const EBADF: Errno = Errno(9);
    pub const EACCES: Errno = Errno(13);
    pub const EEXIST: Errno = Errno(17);
    pub const EXDEV: Errno = Errno(18);
    pub const ENOTDIR: Errno = Errno(20);
    pub const EISDIR: Errno = Errno(21);
    pub const EINVAL: Errno = Errno(22);
    pub const ENOSPC: Errno = Errno(28);
    pub const ENAMETOOLONG: Errno = Errno(36);
    pub const ENOSYS: Errno = Errno(38);
    pub const ENOTEMPTY: Errno = Errno(39);
    pub const ELOOP: Errno = Errno(40);
    pub const ESTALE: Errno = Errno(116);
}

/// Linux `renameat2(2)` flag bits RENAME carries (`<linux/fs.h>`).
pub mod rename_flags {
    pub const RENAME_NOREPLACE: u32 = 1;
    pub const RENAME_EXCHANGE: u32 = 2;
}

/// Linux `open(2)` flag bits OPEN carries (`<asm-generic/fcntl.h>`).
pub mod open_flags {
    pub const O_ACCMODE: u32 = 0o3;
    pub const O_RDONLY: u32 = 0o0;
    pub const O_WRONLY: u32 = 0o1;
    pub const O_RDWR: u32 = 0o2;
    pub const O_TRUNC: u32 = 0o1000;
    pub const O_APPEND: u32 = 0o2000;
}

/// Linux `st_mode` file-type bits (`<linux/stat.h>`).
pub const S_IFREG: u32 = 0o100000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFLNK: u32 = 0o120000;

/// The inode of the tree's root directory.
pub const ROOT_INODE: u64 = 1;

/// What a guest may do with the store: the paths it sees and the paths it
/// may propose — a run's `WorkspaceGrant` (`execution/v1`) resolved to
/// paths, its `read`/`list` operations to `see` and its `mutate`/`commit`
/// operations to `propose`. A path outside `see` does not exist for the
/// guest (`ENOENT`); a write outside `propose` is `EACCES`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Scope {
    pub see: Grant,
    pub propose: Grant,
}

pub use leyline_cli_lib::source_write::batch::Checkout;

/// How long the guest may cache what a reply tells it (ADR-0044 V3, "Read
/// freshness"). Nothing can tell the guest that a path changed (libkrun's
/// device has no notification queue, nor does Linux's virtio-fs client), so
/// a cached entry or attribute is only as fresh as its timeout.
///
/// A path is **recently changed** at time `now` when this [`StoreFs`]
/// recorded a change to it at `t0` with `now - t0 < window`. It records a
/// change to a path, and to the path's parent directory, when
///
/// - a proposal it lands writes, creates or deletes the path (FLUSH, FSYNC,
///   SETATTR of a size, UNLINK, RENAME), or
/// - it serves the path (LOOKUP, GETATTR, SETATTR, OPEN, READDIRPLUS, and
///   the directory checks of every request naming a parent) in a state —
///   absent, a directory, or a file with its blob — other than the one it
///   last served: another writer's proposal, observed.
///
/// Entry, attribute and negative-entry timeouts are `changed` for a
/// recently changed path and `settled` for every other.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Freshness {
    /// The timeout of a path no change was recorded for within `window`.
    pub settled: Duration,
    /// The timeout of a recently changed path.
    pub changed: Duration,
    /// How long a recorded change keeps a path's timeouts at `changed`.
    pub window: Duration,
}

impl Default for Freshness {
    /// 60 s for settled paths, 1 s for a path changed in the last 60 s.
    fn default() -> Self {
        Freshness {
            settled: Duration::from_secs(60),
            changed: Duration::from_secs(1),
            window: Duration::from_secs(60),
        }
    }
}

/// How a [`StoreFs`] answers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Options {
    /// The entry, attribute and negative-entry timeouts replies carry.
    pub freshness: Freshness,
    /// Where accepted proposals are materialized; `None` lands them in the
    /// store only.
    pub checkout: Option<Checkout>,
    /// Where derived paths live (ADR-0045 T9); `None` makes every path a
    /// proposal.
    pub derived: Option<Derived>,
}

/// Time for [`Freshness`] and file times. Freshness counts durations, so
/// [`Clock::now`] is monotonic. File times are compared with the times the
/// host's own filesystems stamp (the guest's rootfs, where git keeps its
/// index), so they are [`Clock::wall`]: a monotonic count stops while the
/// host sleeps (macOS `CLOCK_UPTIME_RAW`, which Rust's `Instant` reads) and
/// falls behind the wall clock by every sleep since the daemon started
/// (bead `ley-line-open-2a7d66`).
pub trait Clock: Send + Sync {
    /// The time since a fixed origin, never decreasing.
    fn now(&self) -> Duration;
    /// The wall-clock time of the origin [`Clock::now`] counts from, since
    /// the Unix epoch: the time a path no change was recorded for reports.
    fn origin(&self) -> Duration;
    /// The wall-clock time now, since the Unix epoch.
    fn wall(&self) -> Duration;
}

/// [`Clock`] over [`Instant`], counting from its creation; its origin is
/// the [`SystemTime`] read at its creation.
#[derive(Clone, Copy, Debug)]
pub struct MonotonicClock {
    origin: Instant,
    wall: Duration,
}

impl Default for MonotonicClock {
    fn default() -> Self {
        MonotonicClock {
            origin: Instant::now(),
            wall: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default(),
        }
    }
}

impl Clock for MonotonicClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn origin(&self) -> Duration {
        self.wall
    }

    fn wall(&self) -> Duration {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
    }
}

/// An OPEN reply: the handle and what the guest's page cache does with the
/// file (FUSE `FOPEN_KEEP_CACHE`, `FOPEN_DIRECT_IO`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Opened {
    pub handle: u64,
    /// The guest may keep the pages it holds for the file: set on a
    /// read-only open of a stored file whose blob is the one the previous
    /// open of the inode served, that open read-only. Unset, the guest
    /// drops the file's pages at this open.
    pub keep_cache: bool,
    /// Every READ and WRITE reaches the backend, bypassing the page cache:
    /// set on every write open, so each WRITE meets the base check.
    pub direct_io: bool,
}

/// An OPENDIR reply: whether the guest may keep the listing it cached for
/// the directory (FUSE `FOPEN_KEEP_CACHE`; the adapter sets
/// `FOPEN_CACHE_DIR` on every OPENDIR).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenedDir {
    /// Set when the directory lists the same names, with the same kinds,
    /// as when the previous OPENDIR of the inode served it.
    pub keep_cache: bool,
}

/// The store's connections, serialized the way the daemon serializes them:
/// any number of readers, and one writer every proposal goes through.
pub trait Store: Send + Sync {
    fn with_read<T>(&self, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T>;
    fn with_write<T>(&self, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T>;

    /// Land a proposal on the writer. A store several writers share lands
    /// the ones that wait together in one pass (ADR-0050 W2); the default
    /// lands this one.
    fn propose(&self, proposal: Proposal) -> anyhow::Result<Landed> {
        self.with_write(|conn| {
            batch::land(conn, vec![proposal])
                .pop()
                .expect("one outcome for one proposal")
        })
    }

    /// Ask for the store to be published after a proposal landed, as the
    /// daemon's `propose` op does after its commit: out-of-process readers
    /// see the change once the publisher runs. Returns at once; the
    /// publisher coalesces every proposal landed before it runs (bead
    /// `ley-line-open-8c8ded`). The default asks nothing.
    fn request_publish(&self) {}
}

/// The daemon's living database: its reader pool and its single writer.
impl Store for LiveDb {
    fn with_read<T>(&self, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let conn = self
            .reader_pool
            .get()
            .map_err(|e| anyhow::anyhow!("reader pool checkout failed: {e}"))?;
        f(&conn)
    }

    fn with_write<T>(&self, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let writer = off_the_runtime(|| self.writer.lock());
        f(&writer)
    }

    fn propose(&self, proposal: Proposal) -> anyhow::Result<Landed> {
        LiveDb::propose(self, proposal)
    }
}

impl<S: Store> Store for Arc<S> {
    fn with_read<T>(&self, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
        S::with_read(self, f)
    }

    fn with_write<T>(&self, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
        S::with_write(self, f)
    }

    fn propose(&self, proposal: Proposal) -> anyhow::Result<Landed> {
        S::propose(self, proposal)
    }

    fn request_publish(&self) {
        S::request_publish(self)
    }
}

/// A file, a directory or a symbolic link: the store's entries (ADR-0045
/// T1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    File,
    Directory,
    Symlink,
}

/// A node's attributes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Attr {
    pub inode: u64,
    pub kind: Kind,
    /// Bytes (a symlink's: its target's); zero for a directory.
    pub size: u64,
    /// Permission bits: `0o644` for a file the scope may propose, `0o444`
    /// for one it may only see, each with the execute bits where the
    /// readable ones are for an executable file (`0o755`, `0o555`); `0o755`
    /// for a directory the scope may propose a path under, `0o555` for one
    /// it may not; `0o777` for a symlink.
    pub perm: u32,
    /// The node's modification time, since the Unix epoch: the time of the
    /// last change this filesystem recorded for the path, or the clock's
    /// origin when it recorded none (see "File times" in the README). The
    /// reply reports it as the change and access time too.
    pub mtime: Duration,
}

impl Attr {
    /// The Linux `st_mode`: file-type bits and permission bits. The two
    /// fields occupy disjoint bits, so their sum is their union.
    pub fn mode(&self) -> u32 {
        match self.kind {
            Kind::File => S_IFREG + self.perm,
            Kind::Directory => S_IFDIR + self.perm,
            Kind::Symlink => S_IFLNK + self.perm,
        }
    }

    /// The link count: 2 for a directory, 1 for anything else.
    pub fn nlink(&self) -> u32 {
        match self.kind {
            Kind::File | Kind::Symlink => 1,
            Kind::Directory => 2,
        }
    }
}

/// A LOOKUP (or READDIRPLUS) reply: the node and how long the guest may
/// cache it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub attr: Attr,
    /// The entry and the attribute timeout ([`Freshness`]).
    pub ttl: Duration,
}

/// One READDIR entry. `offset` is the offset that resumes after it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirEntry {
    pub inode: u64,
    pub offset: u64,
    pub kind: Kind,
    pub name: String,
}

/// The attributes a SETATTR changes. A size is staged or proposed; a mode
/// is a proposal of the file's git mode (executable when any execute bit
/// is set, regular otherwise; a directory's or symlink's is accepted and
/// changes nothing); an owner is `EPERM`; times are not carried.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SetAttr {
    pub size: Option<u64>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

/// One open file: the path it has now, and what the open holds.
struct Open {
    /// A RENAME changes it, holding the claim on the path it was. Apart from
    /// what the open holds, whose lock is held while a save waits for the
    /// store: a RENAME asks every open file for its path.
    path: Mutex<String>,
    handle: Mutex<Handle>,
}

impl Open {
    fn path(&self) -> String {
        self.path.lock().clone()
    }

    /// Held by a save for as long as it waits for the store, so a wait for it
    /// is made off the runtime.
    fn lock(&self) -> MutexGuard<'_, Handle> {
        let free = self.handle.try_lock();
        free.unwrap_or_else(|| off_the_runtime(|| self.handle.lock()))
    }
}

/// What one open holds: what it read (its base: a blob, or [`Base::Absent`]
/// for a file the store does not hold yet), the bytes it serves and stages,
/// and whether those bytes are still to be proposed.
struct Handle {
    /// The scratch file it is open on, which a derived path is (ADR-0045
    /// T9): written through, so nothing is staged and no base is held. A
    /// RENAME that changes the file's class sets it or takes it away.
    scratch: Option<File>,
    base: Base,
    /// The file it opened, when that had not landed, and the bytes it read
    /// from it: what its edits were made from if another handle lands the
    /// file first. Only while `base` is [`Base::Absent`].
    new: Option<(NewFile, Vec<u8>)>,
    /// The blobs this handle served or landed before `base`, since its
    /// client last read after a refusal ([`StoreFs::settle`]). The host NFS
    /// mount has no OPEN and one client serves every process on the host,
    /// so it cannot tell which of its reads a save was made from, nor which
    /// process made it: a save lands only when it means the same thing
    /// against each of them ([`agree`]). A landed save is kept too, since
    /// another process may still hold what was read before it (bead
    /// 5ec040). Empty for every handle that is never reread.
    earlier: Reads,
    bytes: Vec<u8>,
    /// A mode an `fchmod` staged on this write handle, proposed with its
    /// bytes at FLUSH.
    mode: Option<Mode>,
    dirty: bool,
    writable: bool,
    /// Opened `O_APPEND`: a WRITE past the end goes at the end
    /// ([`StoreFs::write`]).
    append: bool,
}

impl Handle {
    fn on_scratch(file: File, writable: bool, append: bool) -> Handle {
        Handle {
            scratch: Some(file),
            base: Base::Absent,
            new: None,
            earlier: Reads::new(),
            bytes: Vec::new(),
            mode: None,
            dirty: false,
            writable,
            append,
        }
    }

    /// The size of what it serves.
    fn size(&self) -> Result<u64, Errno> {
        match &self.scratch {
            Some(file) => Ok(derived::stat_file(file).map_err(|e| errno_of(&e))?.size),
            None => Ok(self.bytes.len() as u64),
        }
    }

    /// The file it opened and what it read of it, while neither it nor its
    /// base says that the file has landed.
    fn not_landed(&self) -> Option<&(NewFile, Vec<u8>)> {
        self.new.as_ref().filter(|_| self.base == Base::Absent)
    }
}

/// How many earlier reads a reread handle remembers ([`Reads`]). A save
/// that may have been made from a read beyond these is refused, not
/// checked against an incomplete history.
pub(crate) const MAX_REMEMBERED_READS: usize = 32;

/// A reread handle's earlier reads ([`Handle::earlier`]): distinct blob
/// hashes, at most [`MAX_REMEMBERED_READS`]. `complete` is false once a
/// read was dropped for the bound; [`agree`] then refuses every save until
/// the handle settles. `reread` marks a handle the host NFS mount rereads
/// ([`StoreFs::reread`]): only such a handle is shared by every process on
/// its client, so only it keeps the base a landed save replaced. A guest or
/// FUSE handle belongs to one open and never does.
#[derive(Clone, Debug)]
struct Reads {
    blobs: Vec<Hash>,
    complete: bool,
    reread: bool,
}

impl Reads {
    fn new() -> Self {
        Reads {
            blobs: Vec::new(),
            complete: true,
            reread: false,
        }
    }

    /// After a save landed `landed` over `replaced`: a reread handle keeps
    /// `replaced`, which another process may still hold.
    fn landed(&mut self, replaced: &Base, landed: &Base) {
        if !self.reread {
            return;
        }
        if let Base::Blob(replaced) = replaced {
            self.remember(*replaced, landed);
        }
        if let Base::Blob(landed) = landed {
            self.blobs.retain(|blob| blob != landed);
        }
    }

    /// Remember `blob`, unless it is remembered already or is `base` (which
    /// [`agree`] checks first anyway). Beyond the bound the history is
    /// incomplete.
    fn remember(&mut self, blob: Hash, base: &Base) {
        if self.blobs.contains(&blob) || *base == Base::Blob(blob) {
            return;
        }
        if self.blobs.len() == MAX_REMEMBERED_READS {
            self.complete = false;
            return;
        }
        self.blobs.push(blob);
    }

    /// Forget every read: the client read what the handle serves now.
    fn clear(&mut self) {
        self.blobs.clear();
        self.complete = true;
    }

    /// Whether nothing is remembered and nothing was dropped: the handle
    /// was never reread, or settled since.
    fn is_empty(&self) -> bool {
        self.blobs.is_empty() && self.complete
    }
}

/// What this session holds that the store does not yet.
#[derive(Default)]
struct Session {
    /// Files created here and not landed yet. A file leaves when its first
    /// FLUSH lands it, when UNLINK drops it, or when RENAME lands it under
    /// its new name.
    pending: BTreeMap<String, Pending>,
}

/// The `.gitignore` rules read so far.
#[derive(Default)]
struct IgnoreRules {
    /// How many times a `.gitignore` landed or went.
    changes: u64,
    /// Per directory, its rules, or `None` when it has none.
    read: HashMap<String, Option<Arc<ignore::gitignore::Gitignore>>>,
}

/// A file created here and not landed yet.
struct Pending {
    /// Its bytes: empty from CREATE.
    bytes: Vec<u8>,
    /// A mode a `chmod` by path gave it, landed with it.
    mode: Option<Mode>,
    file: NewFile,
}

/// One file a CREATE made, whatever its name becomes: whether a FLUSH has
/// landed it. A later CREATE of the same name makes another.
type NewFile = Arc<AtomicBool>;

/// Inode numbers, stable per path for the life of the [`StoreFs`]; a
/// RENAME carries the inode to the new path.
struct Inodes {
    by_path: HashMap<String, u64>,
    by_inode: HashMap<u64, String>,
    next: u64,
}

impl Inodes {
    /// [`Inodes::rename`] of `from` and of every path under it.
    fn rename_tree(&mut self, from: &str, to: &str) {
        let prefix = format!("{from}/");
        let under: Vec<String> = self
            .by_path
            .keys()
            .filter(|p| p.starts_with(&prefix))
            .cloned()
            .collect();
        self.rename(from, to);
        for path in under {
            let moved = format!("{to}{}", &path[from.len()..]);
            self.rename(&path, &moved);
        }
    }

    /// The inode of `from` now names `to`; the inode `to` named, if any,
    /// names nothing.
    fn rename(&mut self, from: &str, to: &str) {
        let Some(inode) = self.by_path.remove(from) else {
            return;
        };
        if let Some(replaced) = self.by_path.insert(to.to_string(), inode) {
            self.by_inode.remove(&replaced);
        }
        self.by_inode.insert(inode, to.to_string());
    }
}

/// What a path was when this filesystem last served it: absent, or a node
/// of a kind and, for a stored file, its blob.
type Seen = Option<(Kind, Option<Hash>)>;

/// What this filesystem has told the guest, for [`Freshness`] and the
/// page-cache flags.
#[derive(Default)]
struct Served {
    /// Each path as it was last served.
    seen: HashMap<String, Seen>,
    /// When a change to each path was last recorded ([`Clock::now`]).
    changed: HashMap<String, Duration>,
    /// Per file inode, the blob the previous open served, when that open
    /// was read-only: what the guest's page cache may hold for it.
    pages: HashMap<u64, Hash>,
    /// Per directory inode, the listing the previous OPENDIR served.
    listings: HashMap<u64, BTreeMap<String, Kind>>,
    /// Per file inode, the size the last reply carrying its attributes
    /// (LOOKUP, GETATTR, SETATTR, READDIRPLUS, CREATE) told the guest: what
    /// the guest bounds a cached read by.
    told: HashMap<u64, u64>,
    /// Per path, the wall-clock time ([`Clock::wall`], since the Unix epoch)
    /// of the last change recorded for its file times: strictly increasing
    /// per path, so every change reports a time no earlier reply carried.
    times: HashMap<String, Duration>,
}

impl Served {
    /// A change to `path` at monotonic `now` and at `time` ([`Times`]): it
    /// and its parent directory are recently changed until `now + window`,
    /// and their times move ([`Served::touch`]).
    fn record_change(&mut self, path: &str, now: Duration, time: Times) {
        for changed in with_parent(path) {
            self.changed.insert(changed.to_string(), now);
        }
        self.touch(path, time);
    }

    /// A change to `path` that moves only its and its parent directory's
    /// times: each takes the wall-clock time, or the nanosecond after the
    /// time it reported before (its last change, or the clock's origin) when
    /// that is later, as on the same instant or after a wall clock set back.
    fn touch(&mut self, path: &str, time: Times) {
        for changed in with_parent(path) {
            let previous = self.times.get(changed).copied().unwrap_or(time.origin);
            let after = previous + Duration::from_nanos(1);
            self.times.insert(changed.to_string(), time.wall.max(after));
        }
    }
}

/// The wall-clock time of a change and of the clock's origin (the time a
/// path with no recorded change reports), since the Unix epoch.
#[derive(Clone, Copy, Debug)]
struct Times {
    wall: Duration,
    origin: Duration,
}

impl Times {
    fn of(clock: &dyn Clock) -> Times {
        Times {
            wall: clock.wall(),
            origin: clock.origin(),
        }
    }
}

/// `path`, then its parent directory unless `path` is the root.
fn with_parent(path: &str) -> impl Iterator<Item = &str> {
    let parent = (!path.is_empty()).then(|| path.rsplit_once('/').map_or("", |(dir, _)| dir));
    std::iter::once(path).chain(parent)
}

/// A node as the store and the session hold it.
#[derive(Clone, Copy, Debug)]
struct Stat {
    kind: Kind,
    size: u64,
    /// The blob of a stored file or symlink; `None` for a directory and for
    /// a file only the session holds.
    blob: Option<Hash>,
    /// A file's git mode; `None` for a directory.
    mode: Option<Mode>,
}

/// The filesystem: see the crate documentation.
pub struct StoreFs<S> {
    store: S,
    scope: Scope,
    options: Options,
    clock: Arc<dyn Clock>,
    inodes: Mutex<Inodes>,
    handles: Mutex<HashMap<u64, Arc<Open>>>,
    next_handle: AtomicU64,
    /// Which requests may be answered at once ([`Claims`]). Taken before a
    /// handle's lock, never while one is held.
    claims: Claims,
    /// Never held across a store call.
    session: Mutex<Session>,
    /// Never held across a store call.
    served: Mutex<Served>,
    /// The scratch directory derived paths live in (ADR-0045 T9), made on
    /// the first derived write and removed with this filesystem.
    scratch: Mutex<Option<Arc<Scratch>>>,
    ignores: Mutex<IgnoreRules>,
}

/// Where a path is: the store (or this session's pending files), the
/// scratch directory, or nowhere.
enum Located {
    Stored(Stat),
    Scratch(ScratchStat),
    Absent,
}

impl<S: Store> StoreFs<S> {
    pub fn new(store: S, scope: Scope, options: Options) -> Self {
        Self::with_clock(store, scope, options, Arc::new(MonotonicClock::default()))
    }

    /// A filesystem whose [`Freshness`] reads `clock`.
    pub fn with_clock(store: S, scope: Scope, options: Options, clock: Arc<dyn Clock>) -> Self {
        StoreFs {
            store,
            scope,
            options,
            clock,
            served: Mutex::new(Served::default()),
            inodes: Mutex::new(Inodes {
                by_path: HashMap::from([(String::new(), ROOT_INODE)]),
                by_inode: HashMap::from([(ROOT_INODE, String::new())]),
                next: ROOT_INODE + 1,
            }),
            handles: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
            claims: Claims::default(),
            session: Mutex::new(Session::default()),
            scratch: Mutex::new(None),
            ignores: Mutex::default(),
        }
    }

    /// The scratch directory, once a derived write made it.
    pub fn scratch_dir(&self) -> Option<PathBuf> {
        self.scratch.lock().as_ref().map(|s| s.dir().to_path_buf())
    }

    /// The store this filesystem serves.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// LOOKUP: the entry `name` names in the directory `parent`.
    pub fn lookup(&self, parent: u64, name: &[u8]) -> Result<Entry, Errno> {
        let (path, _claim) = self.claim_child(parent, name, Use::Look)?;
        let entry = self.entry(&path)?;
        self.tell(&entry.attr);
        Ok(entry)
    }

    /// GETATTR. With a handle, the size is the bytes that handle serves.
    pub fn getattr(&self, inode: u64, handle: Option<u64>) -> Result<(Attr, Duration), Errno> {
        let (path, _claim) = self.claim_node(inode, Use::Look)?;
        self.getattr_of(&path, handle)
    }

    /// [`StoreFs::getattr`] of a claimed path.
    fn getattr_of(&self, path: &str, handle: Option<u64>) -> Result<(Attr, Duration), Errno> {
        let mut attr = self.attr(path)?;
        if let Some(open) = handle.and_then(|h| self.handle(h).ok()) {
            attr.size = open.lock().size()?;
        }
        self.tell(&attr);
        Ok((attr, self.timeout(path)))
    }

    /// Record the size a reply tells the guest a file has.
    fn tell(&self, attr: &Attr) {
        if attr.kind == Kind::File {
            self.served.lock().told.insert(attr.inode, attr.size);
        }
    }

    /// The negative-entry timeout for a LOOKUP of `name` in `parent` that
    /// answered `ENOENT` ([`Freshness`]); zero when the request names no
    /// path the guest could cache.
    pub fn negative_ttl(&self, parent: u64, name: &[u8]) -> Duration {
        match self.child(parent, name) {
            Ok(path) => self.timeout(&path),
            Err(_) => Duration::ZERO,
        }
    }

    /// READDIRPLUS: [`StoreFs::readdir`]'s entries, each with the reply a
    /// LOOKUP of it answers, so the guest needs no LOOKUP per name.
    pub fn readdirplus(&self, inode: u64, offset: u64) -> Result<Vec<(DirEntry, Entry)>, Errno> {
        let (dir, _claim) = self.claim_directory(inode, Use::List)?;
        let children = self.listing(&dir)?;
        let mut out = Vec::new();
        for (i, (name, (kind, in_scratch))) in
            children.into_iter().enumerate().skip(offset as usize)
        {
            let path = join(&dir, &name);
            if in_scratch {
                let Some(stat) = self.scratch_stat(&path)? else {
                    continue;
                };
                let attr = self.scratch_attr(&path, stat);
                self.tell(&attr);
                let entry = DirEntry {
                    inode: attr.inode,
                    offset: i as u64 + 1,
                    kind: stat.kind,
                    name,
                };
                let ttl = self.timeout(&path);
                out.push((entry, Entry { attr, ttl }));
                continue;
            }
            // A directory's kind is all its attributes carry; asking the
            // store again would scan for the files under it.
            let (size, mode) = match kind {
                Kind::Directory => {
                    self.observe(&path, Some((Kind::Directory, None)));
                    (0, None)
                }
                Kind::File | Kind::Symlink => match self.served(&path)? {
                    Some(stat) => (stat.size, stat.mode),
                    None => continue,
                },
            };
            let attr = self.attr_of(&path, kind, size, mode);
            self.tell(&attr);
            let entry = DirEntry {
                inode: attr.inode,
                offset: i as u64 + 1,
                kind,
                name,
            };
            let ttl = self.timeout(&path);
            out.push((entry, Entry { attr, ttl }));
        }
        Ok(out)
    }

    /// OPENDIR: the guest may keep the listing it cached for the directory
    /// when the directory lists what the previous OPENDIR of it served.
    pub fn opendir(&self, inode: u64) -> Result<OpenedDir, Errno> {
        let (dir, _claim) = self.claim_directory(inode, Use::Look)?;
        let listing = self.names_under(&dir)?;
        let time = Times::of(self.clock.as_ref());
        let mut served = self.served.lock();
        let keep_cache = served.listings.get(&inode) == Some(&listing);
        // A listing other than the previous one: entries changed in it.
        if served.listings.insert(inode, listing).is_some() && !keep_cache {
            served.touch(&dir, time);
        }
        Ok(OpenedDir { keep_cache })
    }

    /// READDIR: the directory's entries after `offset`, in name order. `.`
    /// and `..` are not listed.
    pub fn readdir(&self, inode: u64, offset: u64) -> Result<Vec<DirEntry>, Errno> {
        let (dir, _claim) = self.claim_directory(inode, Use::Look)?;
        let children = self.names_under(&dir)?;
        Ok(children
            .into_iter()
            .enumerate()
            .skip(offset as usize)
            .map(|(i, (name, kind))| DirEntry {
                inode: self.inode_of(&join(&dir, &name)),
                offset: i as u64 + 1,
                kind,
                name,
            })
            .collect())
    }

    /// OPEN: reads the file's blob, which the handle serves and, opened for
    /// writing, proposes against. `O_TRUNC` on a write open stages an empty
    /// file. A file this session created and the store does not hold yet
    /// serves its last flushed bytes, and its handle proposes a create.
    ///
    /// OPEN always reaches the store, so every open reads the current blob
    /// (fresh at open). See [`Opened`] for the page-cache flags.
    pub fn open(&self, inode: u64, flags: u32) -> Result<Opened, Errno> {
        let (path, _claim) = self.claim_node(inode, Use::Look)?;
        if self.attr(&path)?.kind == Kind::Directory {
            return Err(Errno::EISDIR);
        }
        let writable = flags & open_flags::O_ACCMODE != open_flags::O_RDONLY;
        let in_scratch = matches!(self.whereis(&path)?, Located::Scratch(_));
        let may = if in_scratch {
            self.may_change_derived(&path, false)
        } else {
            self.scope.propose.covers(&path)
        };
        if writable && !may {
            return Err(Errno::EACCES);
        }
        if in_scratch {
            let handle = self.open_scratch(&path, flags, false)?;
            return Ok(Opened {
                handle,
                keep_cache: false,
                direct_io: writable,
            });
        }
        let (base, mut bytes) = self.held(&path)?.ok_or(Errno::ENOENT)?;
        let new = match &base {
            Base::Absent => {
                let session = self.session.lock();
                let pending = session.pending.get(&path).ok_or(Errno::ENOENT)?;
                Some((Arc::clone(&pending.file), bytes.clone()))
            }
            _ => None,
        };
        let truncate = writable && flags & open_flags::O_TRUNC != 0;
        if truncate {
            bytes.clear();
        }
        let (keep_cache, stale_size) = {
            let mut served = self.served.lock();
            let keep_cache = match &base {
                Base::Blob(blob) if !writable => served.pages.insert(inode, *blob) == Some(*blob),
                _ => {
                    served.pages.remove(&inode);
                    false
                }
            };
            let told = served.told.get(&inode).copied();
            (
                keep_cache,
                told.is_some_and(|size| size != bytes.len() as u64),
            )
        };
        let handle = self.new_handle(
            path,
            Handle {
                scratch: None,
                base,
                new,
                earlier: Reads::new(),
                bytes,
                mode: None,
                dirty: truncate,
                writable,
                append: flags & open_flags::O_APPEND != 0,
            },
        );
        // The guest bounds a cached read by the size it was last told; the
        // OPEN reply carries none. Serving another size, reads bypass the
        // cache so they reach the whole blob.
        Ok(Opened {
            handle,
            keep_cache,
            direct_io: writable || stale_size,
        })
    }

    /// READ: up to `size` bytes from `offset` of what the handle serves.
    pub fn read(&self, handle: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let open = self.handle(handle)?;
        let open = open.lock();
        if let Some(file) = &open.scratch {
            let len = open.size()?;
            let start = offset.min(len);
            let want = (size as u64).min(len - start) as usize;
            let mut buf = vec![0u8; want];
            std::os::unix::fs::FileExt::read_exact_at(file, &mut buf, start)
                .map_err(|e| errno_of(&e))?;
            return Ok(buf);
        }
        let len = open.bytes.len();
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(len);
        let end = start.saturating_add(size as usize).min(len);
        Ok(open.bytes[start..end].to_vec())
    }

    /// WRITE: stages `data` at `offset` on the handle; a gap past the end
    /// reads as zeros. Nothing reaches the store until FLUSH or FSYNC, and
    /// a WRITE never asks it: another writer's change since the handle's
    /// base is decided at FLUSH, where the two merge (ADR-0045 T6).
    ///
    /// The kernel takes an `O_APPEND` write's offset from the size it last
    /// saw, which counts lines another writer landed and this handle does
    /// not hold. Such a write goes at the end of the handle's bytes; the
    /// gap would otherwise land as NULs.
    pub fn write(&self, handle: u64, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        let open = self.handle(handle)?;
        let mut open = open.lock();
        if !open.writable {
            return Err(Errno::EBADF);
        }
        if let Some(file) = &open.scratch {
            return self.write_scratch(file, offset, data);
        }
        let offset = if open.append {
            offset.min(open.bytes.len() as u64)
        } else {
            offset
        };
        splice(&mut open.bytes, offset, data);
        open.dirty = true;
        Ok(data.len())
    }

    /// WRITE as the host NFS mount makes it (ADR-0045 T8): staged only when
    /// the proposal its FLUSH would make lands against what the store holds
    /// now ([`source_write::check`]: grant, base, merge, structure), and
    /// refused with that proposal's errno otherwise, staging nothing. The
    /// macOS NFS client reports a refused WRITE at `fsync` and `close` and
    /// ignores a refused COMMIT, so the WRITE is where it learns of a
    /// conflict.
    pub fn write_checked(&self, handle: u64, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        let open = self.handle(handle)?;
        let (path, _claim, mut open) = self.claim_open(&open, Use::Look);
        if !open.writable {
            return Err(Errno::EBADF);
        }
        if let Some(file) = &open.scratch {
            return self.write_scratch(file, offset, data);
        }
        let mut bytes = open.bytes.clone();
        splice(&mut bytes, offset, data);
        if bytes == open.bytes {
            return Ok(data.len());
        }
        let write = match open.mode {
            Some(mode) => {
                Proposed::write_mode(path.as_str(), open.base.clone(), bytes.clone(), mode)
            }
            None => Proposed::write(path.as_str(), open.base.clone(), bytes.clone()),
        };
        self.store
            .with_read(|conn| {
                source_write::check(conn, &self.scope.propose, vec![write])?;
                agree(conn, &path, &open.base, &open.earlier, &bytes)
            })
            .map_err(|e| {
                log::info!("write to '{}' refused: {e:#}", path);
                errno_for(&e)
            })?;
        open.bytes = bytes;
        open.dirty = true;
        Ok(data.len())
    }

    /// REREAD: a handle with nothing staged takes the blob the store holds
    /// for its path now, as its base and as the bytes it serves; a handle
    /// with a staged edit keeps both, since the edit was made against them.
    /// The host NFS mount rereads before each READ it serves from a handle
    /// (ADR-0045 T8): NFSv3 has no OPEN, so a READ is where a client takes
    /// what it will later edit. `ENOENT` when the store holds no file there.
    ///
    /// The base it replaces is kept among the handle's earlier reads: the
    /// macOS client READs a page again before a partial WRITE once it saw
    /// the file change, so a READ may hand new bytes to the kernel while the
    /// editor still holds the old ones. A later edit must mean the same
    /// against every read it may have been made from ([`agree`]).
    pub fn reread(&self, handle: u64) -> Result<(), Errno> {
        let open = self.handle(handle)?;
        let (path, _claim, mut open) = self.claim_open(&open, Use::Look);
        if open.dirty || open.scratch.is_some() {
            return Ok(());
        }
        open.earlier.reread = true;
        let (base, bytes) = self.held(&path)?.ok_or(Errno::ENOENT)?;
        if base != open.base {
            if let Base::Blob(served) = open.base {
                open.earlier.remember(served, &base);
            }
            open.base = base;
            open.bytes = bytes;
        }
        Ok(())
    }

    /// SETTLE: forget the handle's earlier reads, keeping its base. The
    /// host NFS mount settles a handle when its client READs after a
    /// refused save: the refusal told the client its bytes were stale, so
    /// what it saves next is made from the bytes that READ served.
    pub fn settle(&self, handle: u64) -> Result<(), Errno> {
        let open = self.handle(handle)?;
        open.lock().earlier.clear();
        Ok(())
    }

    /// DISCARD: drop what the handle staged and serve its base's bytes
    /// again, keeping the base. The host NFS mount discards a refused edit
    /// (ADR-0045 T8): its client has not read what the store holds now, so
    /// every later WRITE through the handle is checked against the bytes
    /// the client read, and refused, until a READ takes the store's bytes
    /// ([`StoreFs::reread`]). Dropping the handle instead would let the
    /// client's retry land as an edit of bytes it never saw.
    pub fn discard(&self, handle: u64) -> Result<(), Errno> {
        let open = self.handle(handle)?;
        let mut open = open.lock();
        let bytes = match &open.base {
            Base::Blob(blob) => {
                let blob = *blob;
                self.query(|conn| store_tree::blob_bytes(conn, blob))?
                    .ok_or(Errno::EIO)?
            }
            _ => Vec::new(),
        };
        open.bytes = bytes;
        open.mode = None;
        open.dirty = false;
        Ok(())
    }

    /// PARENT: the inode of the directory `inode` is in; the root's is the
    /// root. What an NFS LOOKUP of `..` answers.
    pub fn parent(&self, inode: u64) -> Result<u64, Errno> {
        let path = self.path_of(inode)?;
        Ok(match path.rsplit_once('/') {
            Some((dir, _)) => self.inode_of(dir),
            None => ROOT_INODE,
        })
    }

    /// FLUSH (each `close`): proposes the staged bytes. See [`errno_for`].
    pub fn flush(&self, handle: u64) -> Result<(), Errno> {
        self.commit(handle)
    }

    /// FSYNC: proposes the staged bytes, as FLUSH does.
    pub fn fsync(&self, handle: u64) -> Result<(), Errno> {
        self.commit(handle)
    }

    /// Whether a FLUSH or FSYNC of `handle` has something to land, or waits
    /// for one that has: what a mount answers apart from the requests after
    /// it (ADR-0050 W4). Most closes are of files only read, and land
    /// nothing.
    pub fn lands(&self, handle: u64) -> bool {
        self.handle(handle)
            .is_ok_and(|open| open.handle.try_lock().is_none_or(|open| open.dirty))
    }

    /// [`StoreFs::lands`] of a SETATTR: with a handle the size and the mode
    /// are staged on it, and the rest changes nothing.
    pub fn lands_attr(&self, handle: Option<u64>, set: &SetAttr) -> bool {
        handle.is_none() && (set.size.is_some() || set.mode.is_some())
    }

    /// [`StoreFs::lands`] of an UNLINK or RMDIR of `name` in `parent`: build
    /// output changes in the scratch directory, and waits for
    /// nothing.
    pub fn lands_name(&self, parent: u64, name: &[u8]) -> bool {
        self.named(parent, name)
            .and_then(|path| self.scratch_stat(&path))
            .is_ok_and(|stat| stat.is_none())
    }

    /// [`StoreFs::lands`] of a RENAME: one within build output waits for
    /// nothing, one out of it lands the file.
    pub fn lands_rename(&self, from: (u64, &[u8]), to: (u64, &[u8])) -> bool {
        let derived = |to: String| self.derived_new(&to, false);
        self.lands_name(from.0, from.1) || !self.named(to.0, to.1).and_then(derived).unwrap_or(true)
    }

    /// RELEASE: drops the handle and any bytes no FLUSH landed.
    pub fn release(&self, handle: u64) {
        self.handles.lock().remove(&handle);
    }

    /// WRITE to a scratch file: written through, within scratch's limit.
    fn write_scratch(&self, file: &File, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        self.scratch()?
            .write(file, offset, data)
            .map_err(|e| errno_of(&e))?;
        Ok(data.len())
    }

    /// SETATTR of the size through a handle (`ftruncate`).
    fn resize(&self, open: &mut Handle, size: u64) -> Result<(), Errno> {
        if !open.writable {
            return Err(Errno::EBADF);
        }
        if let Some(file) = &open.scratch {
            let set = self.scratch()?.set_len(file, size);
            return set.map_err(|e| errno_of(&e));
        }
        open.bytes.resize(size as usize, 0);
        open.dirty = true;
        Ok(())
    }

    /// SETATTR. A size with a handle (`ftruncate`) stages on it; a size
    /// without one (`truncate`) is a proposal of its own against the
    /// file's current blob. A mode with a write handle (`fchmod`) stages on
    /// it; without one (`chmod`) it is a proposal of the file's git mode
    /// against its current blob, or, for a file not landed yet, lands with
    /// it. A directory's or symlink's mode changes nothing. An owner is
    /// `EPERM`; times are not carried.
    pub fn setattr(
        &self,
        inode: u64,
        handle: Option<u64>,
        set: SetAttr,
    ) -> Result<(Attr, Duration), Errno> {
        let (path, _claim) = self.claim_node(inode, Use::Change)?;
        if set.uid.is_some() || set.gid.is_some() {
            return Err(Errno::EPERM);
        }
        if let Located::Scratch(stat) = self.whereis(&path)? {
            self.setattr_scratch(&path, stat, handle, &set)?;
            return self.getattr_of(&path, handle);
        }
        if let Some(bits) = set.mode {
            self.set_mode(&path, handle, bits)?;
        }
        if let Some(size) = set.size {
            if self.attr(&path)?.kind == Kind::Directory {
                return Err(Errno::EISDIR);
            }
            match handle {
                Some(handle) => {
                    let open = self.handle(handle)?;
                    self.resize(&mut open.lock(), size)?;
                }
                None => {
                    if !self.scope.propose.covers(&path) {
                        return Err(Errno::EACCES);
                    }
                    let (base, mut bytes) = self.held(&path)?.ok_or(Errno::ENOENT)?;
                    bytes.resize(size as usize, 0);
                    self.land(&path, base, &Reads::new(), bytes, None)?;
                }
            }
        }
        self.getattr_of(&path, handle)
    }

    /// A SETATTR of a derived path: its permission bits and size, set on the
    /// scratch file (a symlink's mode changes nothing).
    fn setattr_scratch(
        &self,
        path: &str,
        stat: ScratchStat,
        handle: Option<u64>,
        set: &SetAttr,
    ) -> Result<(), Errno> {
        if set.mode.is_none() && set.size.is_none() {
            return Ok(());
        }
        if !self.may_change_derived(path, stat.kind == Kind::Directory) {
            return Err(Errno::EACCES);
        }
        let scratch = self.scratch()?;
        if let Some(bits) = set.mode
            && stat.kind != Kind::Symlink
        {
            scratch.chmod(path, bits).map_err(|e| errno_of(&e))?;
        }
        if let Some(size) = set.size {
            if stat.kind == Kind::Directory {
                return Err(Errno::EISDIR);
            }
            match handle.and_then(|h| self.handle(h).ok()) {
                Some(open) => self.resize(&mut open.lock(), size)?,
                None => {
                    let file = scratch
                        .open(path, libc::O_RDWR, 0)
                        .map_err(|e| errno_of(&e))?;
                    scratch.set_len(&file, size).map_err(|e| errno_of(&e))?;
                }
            }
        }
        Ok(())
    }

    /// A SETATTR of the mode `bits` (ADR-0045 T4): see [`StoreFs::setattr`].
    fn set_mode(&self, path: &str, handle: Option<u64>, bits: u32) -> Result<(), Errno> {
        let mode = if bits & 0o111 != 0 {
            Mode::Executable
        } else {
            Mode::Regular
        };
        let stat = self.served(path)?.ok_or(Errno::ENOENT)?;
        if stat.kind != Kind::File {
            return Ok(());
        }
        if !self.scope.propose.covers(path) {
            return Err(Errno::EACCES);
        }
        if let Some(open) = handle.and_then(|h| self.handle(h).ok()) {
            let mut open = open.lock();
            if open.writable && open.scratch.is_none() {
                open.mode = Some(mode);
                open.dirty = true;
                return Ok(());
            }
        }
        if stat.mode == Some(mode) {
            return Ok(());
        }
        match self.held(path)?.ok_or(Errno::ENOENT)? {
            (base @ Base::Blob(_), bytes) => {
                self.propose(vec![Proposed::write_mode(path, base, bytes, mode)])?;
            }
            _ => {
                if let Some(pending) = self.session.lock().pending.get_mut(path) {
                    pending.mode = Some(mode);
                }
                self.touch(path);
            }
        }
        Ok(())
    }

    /// SYMLINK: a symbolic link `name` in `parent` whose target is
    /// `target`, proposed as a create of the target's bytes with the
    /// symlink mode (ADR-0045 T4). `EEXIST` when the name exists, `EACCES`
    /// outside the proposal scope.
    pub fn symlink(&self, parent: u64, name: &[u8], target: &[u8]) -> Result<Entry, Errno> {
        let (path, _claim) = self.claim_child(parent, name, Use::Change)?;
        if !matches!(self.whereis(&path)?, Located::Absent) {
            return Err(Errno::EEXIST);
        }
        let derived = self.derived_new(&path, false)?;
        let may = if derived {
            self.may_change_derived(&path, false)
        } else {
            self.scope.propose.covers(&path)
        };
        if !may {
            return Err(Errno::EACCES);
        }
        if derived {
            self.scratch()?
                .symlink(target, &path)
                .map_err(|e| errno_of(&e))?;
            return self.entry(&path);
        }
        self.propose(vec![Proposed::write_mode(
            path.as_str(),
            Base::Absent,
            target.to_vec(),
            Mode::Symlink,
        )])?;
        let entry = self.entry(&path)?;
        Ok(entry)
    }

    /// READLINK: a symbolic link's target. `EINVAL` for anything else.
    pub fn readlink(&self, inode: u64) -> Result<Vec<u8>, Errno> {
        let (path, _claim) = self.claim_node(inode, Use::Look)?;
        if self.attr(&path)?.kind != Kind::Symlink {
            return Err(Errno::EINVAL);
        }
        if let Located::Scratch(_) = self.whereis(&path)? {
            return self.scratch()?.readlink(&path).map_err(|e| errno_of(&e));
        }
        let (_, bytes) = self.held(&path)?.ok_or(Errno::ENOENT)?;
        Ok(bytes)
    }

    /// CREATE: a new file `name` in `parent`, and a handle on it whose base
    /// is "no file". The file exists for the guest at once; its first FLUSH
    /// proposes it as a create, refused `EEXIST` when another writer
    /// created the path first. `EEXIST` when the name exists, `EACCES`
    /// outside the proposal scope.
    pub fn create(&self, parent: u64, name: &[u8], flags: u32) -> Result<(Entry, u64), Errno> {
        let (path, _claim) = self.claim_child(parent, name, Use::Change)?;
        if !matches!(self.whereis(&path)?, Located::Absent) {
            return Err(Errno::EEXIST);
        }
        let derived = self.derived_new(&path, false)?;
        let may = if derived {
            self.may_change_derived(&path, false)
        } else {
            self.scope.propose.covers(&path)
        };
        if !may {
            return Err(Errno::EACCES);
        }
        if derived {
            let handle = self.open_scratch(&path, flags, true)?;
            let entry = self.entry(&path)?;
            self.tell(&entry.attr);
            return Ok((entry, handle));
        }
        let file = NewFile::default();
        let pending = Pending {
            bytes: Vec::new(),
            mode: None,
            file: Arc::clone(&file),
        };
        self.session.lock().pending.insert(path.clone(), pending);
        self.touch(&path);
        let handle = self.new_handle(
            path.clone(),
            Handle {
                scratch: None,
                base: Base::Absent,
                new: Some((file, Vec::new())),
                earlier: Reads::new(),
                bytes: Vec::new(),
                mode: None,
                dirty: true,
                writable: flags & open_flags::O_ACCMODE != open_flags::O_RDONLY,
                append: flags & open_flags::O_APPEND != 0,
            },
        );
        let entry = self.entry(&path)?;
        self.tell(&entry.attr);
        Ok((entry, handle))
    }

    /// MKDIR: a directory, proposed (ADR-0045 T4). `EEXIST` when the name
    /// exists, `EACCES` when the scope may propose no path under it.
    pub fn mkdir(&self, parent: u64, name: &[u8]) -> Result<Entry, Errno> {
        let (path, _claim) = self.claim_child(parent, name, Use::Change)?;
        if !matches!(self.whereis(&path)?, Located::Absent) {
            return Err(Errno::EEXIST);
        }
        let derived = self.derived_new(&path, true)?;
        let may = if derived {
            self.may_change_derived(&path, true)
        } else {
            self.may_propose_under(&path)
        };
        if !may {
            return Err(Errno::EACCES);
        }
        if derived {
            self.scratch()?.mkdir(&path).map_err(|e| errno_of(&e))?;
            return self.entry(&path);
        }
        self.propose(vec![Proposed::mkdir(path.as_str())])?;
        self.entry(&path)
    }

    /// UNLINK: a delete proposal against the blob the file holds; a file
    /// not landed yet leaves the session. The directory it was in stays,
    /// in the store too (ADR-0045 T1), until RMDIR. `EISDIR` on a
    /// directory, `EACCES` outside the proposal scope.
    pub fn unlink(&self, parent: u64, name: &[u8]) -> Result<(), Errno> {
        let (path, _claim) = self.claim_child(parent, name, Use::Change)?;
        let in_scratch = match self.whereis(&path)? {
            Located::Absent => return Err(Errno::ENOENT),
            Located::Stored(Stat {
                kind: Kind::Directory,
                ..
            })
            | Located::Scratch(ScratchStat {
                kind: Kind::Directory,
                ..
            }) => return Err(Errno::EISDIR),
            Located::Stored(_) => false,
            Located::Scratch(_) => true,
        };
        let may = if in_scratch {
            self.may_change_derived(&path, false)
        } else {
            self.scope.propose.covers(&path)
        };
        if !may {
            return Err(Errno::EACCES);
        }
        if in_scratch {
            return self.scratch()?.unlink(&path).map_err(|e| errno_of(&e));
        }
        match self.held(&path)? {
            Some((base @ Base::Blob(_), _)) => {
                self.propose(vec![Proposed::delete(path.as_str(), base)])?;
            }
            _ => {
                self.session.lock().pending.remove(&path);
                self.touch(&path);
            }
        }
        Ok(())
    }

    /// RMDIR: an rmdir proposal for a directory that holds nothing.
    /// `ENOTEMPTY` when a file or directory is under it, `ENOTDIR` on a
    /// file, `EACCES` when the scope may propose no path under it.
    pub fn rmdir(&self, parent: u64, name: &[u8]) -> Result<(), Errno> {
        let (path, _claim) = self.claim_child(parent, name, Use::ChangeTree)?;
        let in_scratch = match self.whereis(&path)? {
            Located::Absent => return Err(Errno::ENOENT),
            Located::Stored(Stat {
                kind: Kind::Directory,
                ..
            }) => false,
            Located::Scratch(ScratchStat {
                kind: Kind::Directory,
                ..
            }) => true,
            Located::Stored(_) | Located::Scratch(_) => return Err(Errno::ENOTDIR),
        };
        if !self.listing(&path)?.is_empty() {
            return Err(Errno::ENOTEMPTY);
        }
        // A stored directory is removed only where the grant reaches for
        // removal: a scope reaches the directories above it to make them,
        // never to take them away.
        let may = if in_scratch {
            self.may_change_derived(&path, true)
        } else {
            self.scope.propose.covers_rmdir(&path)
        };
        if !may {
            return Err(Errno::EACCES);
        }
        if in_scratch {
            return self.scratch()?.rmdir(&path).map_err(|e| errno_of(&e));
        }
        self.propose(vec![Proposed::rmdir(path.as_str())])?;
        // The empty directory scratch made beside it for derived names.
        if let Some(scratch) = self.scratch_made()
            && let Ok(Some(_)) = scratch.stat(&path)
            && let Err(e) = scratch.rmdir(&path)
        {
            log::info!("scratch directory '{path}' left: {e}");
        }
        Ok(())
    }

    /// RENAME. A file is moved by one proposal: the delete of the old path
    /// against the blob it holds and the create of the new one with its
    /// bytes and mode, or the replace of the file already there against
    /// that file's blob. Refused whole, so a refused rename leaves the old
    /// path in place. A file not landed yet is proposed at its new name as
    /// a create or replace: a write-temp-then-rename save is one proposal.
    /// A directory is moved by one proposal over every path under it
    /// (ADR-0045 T4). Handles open on the old paths follow the files.
    ///
    /// `EISDIR`, `ENOTDIR`, `ENOTEMPTY` and `EEXIST` (`RENAME_NOREPLACE`)
    /// as `rename(2)`; `EINVAL` for `RENAME_EXCHANGE` and for a directory
    /// moved under itself; `EACCES` outside the proposal scope.
    pub fn rename(
        &self,
        olddir: u64,
        oldname: &[u8],
        newdir: u64,
        newname: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        if flags & !rename_flags::RENAME_NOREPLACE != 0 {
            return Err(Errno::EINVAL);
        }
        let (from, to, _claim) = self.claim_move((olddir, oldname), (newdir, newname))?;
        let (kind, from_derived) = match self.whereis(&from)? {
            Located::Absent => return Err(Errno::ENOENT),
            Located::Stored(stat) => (stat.kind, false),
            Located::Scratch(stat) => (stat.kind, true),
        };
        if from == to {
            return Ok(());
        }
        let (target, to_derived) = match self.whereis(&to)? {
            Located::Absent => (None, self.derived_new(&to, kind == Kind::Directory)?),
            Located::Stored(stat) => (Some(stat.kind), false),
            Located::Scratch(stat) => (Some(stat.kind), true),
        };
        if flags & rename_flags::RENAME_NOREPLACE != 0 && target.is_some() {
            return Err(Errno::EEXIST);
        }
        match (kind, from_derived, to_derived) {
            (Kind::Directory, false, false) => self.rename_directory(&from, &to, target)?,
            (Kind::File | Kind::Symlink, false, false) => self.rename_file(&from, &to, target)?,
            (_, true, true) => self.rename_in_scratch(&from, &to, kind)?,
            // A directory changes class only by copy: `mv` answers EXDEV so.
            (Kind::Directory, _, _) => return Err(Errno::EXDEV),
            (_, true, false) => self.rename_out_of_scratch(&from, &to, kind, target)?,
            (_, false, true) => self.rename_into_scratch(&from, &to, target)?,
        }
        self.inodes.lock().rename_tree(&from, &to);
        self.follow(&from, &to);
        Ok(())
    }

    /// RENAME within scratch: a derived path to a derived path.
    /// Both ends are scratch's (a path the store holds is never derived), so
    /// `renameat` itself refuses a directory moved under itself (`EINVAL`),
    /// a directory over a file (`ENOTDIR`) or over a non-empty directory
    /// (`ENOTEMPTY`, or `EEXIST` on Linux), and a file over a directory
    /// (`EISDIR`), as `rename(2)` does for the guest.
    fn rename_in_scratch(&self, from: &str, to: &str, kind: Kind) -> Result<(), Errno> {
        let may = |path: &str| self.may_change_derived(path, kind == Kind::Directory);
        if !may(from) || !may(to) {
            return Err(Errno::EACCES);
        }
        self.scratch()?.rename(from, to).map_err(|e| errno_of(&e))
    }

    /// RENAME of a derived file or symlink to an authored path: its bytes
    /// land as a proposal at `to`, then the scratch file goes. The files open
    /// on it are open on the authored one after.
    fn rename_out_of_scratch(
        &self,
        from: &str,
        to: &str,
        kind: Kind,
        target: Option<Kind>,
    ) -> Result<(), Errno> {
        if target == Some(Kind::Directory) {
            return Err(Errno::EISDIR);
        }
        // `from` is scratch's; `to` is authored, and the proposal below
        // holds it to the scope.
        if !self.may_change_derived(from, false) {
            return Err(Errno::EACCES);
        }
        let opened = self.opened(|path| path == from);
        // Held until each is open on the authored file: a WRITE before that
        // would go to a file that is gone.
        let mut open: Vec<_> = opened.iter().map(|open| open.lock()).collect();
        let scratch = self.scratch()?;
        let (bytes, mode) = if kind == Kind::Symlink {
            let target = scratch.readlink(from).map_err(|e| errno_of(&e))?;
            (target, Mode::Symlink)
        } else {
            let file = scratch
                .open(from, libc::O_RDONLY, 0)
                .map_err(|e| errno_of(&e))?;
            // Not one on a file that was removed, or renamed over.
            open.retain(|open| open.scratch.as_ref().is_some_and(|on| same_file(on, &file)));
            let stat = derived::stat_file(&file).map_err(|e| errno_of(&e))?;
            let mut bytes = vec![0u8; stat.size as usize];
            std::os::unix::fs::FileExt::read_exact_at(&file, &mut bytes, 0)
                .map_err(|e| errno_of(&e))?;
            let mode = if stat.perm & 0o111 != 0 {
                Mode::Executable
            } else {
                Mode::Regular
            };
            (bytes, mode)
        };
        let target_base = match self.held(to)? {
            Some((blob @ Base::Blob(_), _)) => blob,
            _ => Base::Absent,
        };
        // The proposal's grant check answers `EACCES` outside the scope.
        self.propose(vec![Proposed::write_mode(to, target_base, bytes, mode)])?;
        self.session.lock().pending.remove(to);
        if !open.is_empty() {
            let (base, bytes) = self.held(to)?.ok_or(Errno::EIO)?;
            for open in &mut open {
                open.base = base.clone();
                open.bytes.clone_from(&bytes);
                open.scratch = None;
            }
        }
        scratch.unlink(from).map_err(|e| errno_of(&e))
    }

    /// RENAME of an authored file or symlink to a derived path: its bytes go
    /// to scratch at `to`, then the delete of `from` is proposed. A refused
    /// delete takes the scratch copy away again.
    ///
    /// The files open on `from` are open on the scratch file after. What is
    /// staged on them is saved first, as their FLUSH would save it, so two
    /// writers are merged or the rename is refused.
    fn rename_into_scratch(&self, from: &str, to: &str, target: Option<Kind>) -> Result<(), Errno> {
        if target == Some(Kind::Directory) {
            return Err(Errno::EISDIR);
        }
        // `from` is authored and leaves the store; `to` is scratch's.
        if !self.scope.propose.covers(from) || !self.may_change_derived(to, false) {
            return Err(Errno::EACCES);
        }
        let opened = self.opened(|path| path == from);
        // Held until each is open on the scratch file: a WRITE before that
        // would be staged on a file that has left the store.
        let mut open: Vec<_> = opened.iter().map(|open| open.lock()).collect();
        for open in &mut open {
            self.save(from, open)?;
        }
        open.retain(|open| open.scratch.is_none() && !self.is_gone(from, open));
        let mut followed = Vec::with_capacity(open.len());
        let (base, bytes) = self.held(from)?.ok_or(Errno::ENOENT)?;
        let mode = self.served(from)?.and_then(|s| s.mode);
        let mode = mode.unwrap_or(Mode::Regular);
        let scratch = self.scratch()?;
        if target.is_some() {
            scratch.unlink(to).map_err(|e| errno_of(&e))?;
        }
        if mode == Mode::Symlink {
            scratch.symlink(&bytes, to).map_err(|e| errno_of(&e))?;
        } else {
            let perm = if mode == Mode::Executable {
                0o755
            } else {
                0o644
            };
            let file = scratch
                .open(to, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, perm)
                .map_err(|e| errno_of(&e))?;
            let written = scratch.write(&file, 0, &bytes).and_then(|()| {
                for open in &open {
                    let flags = if open.writable {
                        libc::O_RDWR
                    } else {
                        libc::O_RDONLY
                    };
                    followed.push(scratch.open(to, flags, 0)?);
                }
                Ok(())
            });
            if let Err(e) = written {
                drop(file);
                let _ = scratch.unlink(to);
                return Err(errno_of(&e));
            }
        }
        match base {
            Base::Blob(_) => {
                if let Err(errno) = self.propose(vec![Proposed::delete(from, base)]) {
                    let _ = scratch.unlink(to);
                    return Err(errno);
                }
            }
            _ => {
                self.session.lock().pending.remove(from);
                self.touch(from);
            }
        }
        for (open, file) in open.iter_mut().zip(followed) {
            **open = Handle::on_scratch(file, open.writable, open.append);
        }
        Ok(())
    }

    /// RENAME of a directory: one proposal over every path under it
    /// ([`source_write::rename_dir`]); an empty directory at `to` is
    /// replaced.
    fn rename_directory(&self, from: &str, to: &str, target: Option<Kind>) -> Result<(), Errno> {
        if to.starts_with(&join(from, "")) {
            return Err(Errno::EINVAL);
        }
        match target {
            Some(Kind::File | Kind::Symlink) => return Err(Errno::ENOTDIR),
            Some(Kind::Directory) if !self.listing(to)?.is_empty() => {
                return Err(Errno::ENOTEMPTY);
            }
            _ => {}
        }
        // The proposal's grant check answers `EACCES` for a path outside
        // the proposal scope at either end.
        let writes = self
            .store
            .with_read(|conn| source_write::rename_dir(conn, from, to))
            .map_err(|e| {
                log::info!("rename of '{from}' to '{to}' not planned: {e:#}");
                Errno::EIO
            })?;
        self.propose(writes)?;
        // Derived names under the directory move with it.
        if let Some(scratch) = self.scratch_made()
            && let Ok(Some(_)) = scratch.stat(from)
            && let Err(e) = scratch.rename(from, to)
        {
            log::warn!("derived names under '{from}' did not move to '{to}': {e}");
        }
        let prefix = join(from, "");
        {
            let mut session = self.session.lock();
            let pending: Vec<String> = session
                .pending
                .keys()
                .filter(|p| p.starts_with(&prefix))
                .cloned()
                .collect();
            for path in pending {
                let moved = format!("{to}{}", &path[from.len()..]);
                if let Some(file) = session.pending.remove(&path) {
                    session.pending.insert(moved, file);
                }
            }
        }
        Ok(())
    }

    /// RENAME of a file: see [`StoreFs::rename`].
    fn rename_file(&self, from: &str, to: &str, target: Option<Kind>) -> Result<(), Errno> {
        if target == Some(Kind::Directory) {
            return Err(Errno::EISDIR);
        }
        let (base, bytes) = self.held(from)?.ok_or(Errno::ENOENT)?;
        let stored = matches!(base, Base::Blob(_));
        // The proposal's grant check answers `EACCES` for a path outside
        // the proposal scope at either end.
        let mode = self.served(from)?.and_then(|s| s.mode);
        let mode = mode.unwrap_or(Mode::Regular);
        let target_base = match self.held(to)? {
            Some((blob @ Base::Blob(_), _)) => blob,
            _ => Base::Absent,
        };
        let mut writes = Vec::with_capacity(2);
        if stored {
            writes.push(Proposed::delete(from, base));
        }
        writes.push(Proposed::write_mode(to, target_base, bytes, mode));
        let accepted = self.propose(writes)?;
        let new = {
            let mut session = self.session.lock();
            session.pending.remove(to);
            match session.pending.remove(from) {
                // Another writer landed a file of its name first, and that is
                // what moved. This one still has not landed, and its save is
                // refused at the new name as it was at the old.
                Some(pending) if stored => {
                    session.pending.insert(to.to_string(), pending);
                    None
                }
                pending => pending.map(|pending| pending.file),
            }
        };
        // The proposal names `from` only when the store held it.
        if !stored {
            self.touch(from);
        }
        let moved = landed(&accepted, to)?;
        for open in self.opened(|path| path == from) {
            // A handle's base is what it read, wherever the file now is:
            // taking the moved blob for it would hide what another writer
            // changed since. A file that had not landed has one only now,
            // and a handle on one removed before it landed still has none.
            let mut open = open.lock();
            let opened = open.new.as_ref().map(|(file, _)| file);
            if let (Some(new), Some(opened)) = (&new, opened)
                && Arc::ptr_eq(new, opened)
            {
                open.base = moved.clone();
                open.new = None;
            }
        }
        Ok(())
    }

    /// FLUSH and FSYNC: propose the handle's staged bytes (and staged mode)
    /// against its base, which then becomes those bytes.
    ///
    /// When the store merged them with another writer's change, the handle
    /// still serves its own, and they are the base its next edit is merged
    /// from. A FLUSH does not mean the writer is done: an `fsync` or the
    /// close of a forked child's copy of the descriptor sends one in the
    /// middle of a save, and a length or an offset the writer sends next
    /// counts the bytes it wrote. Applied to the merged bytes, they would cut
    /// or overwrite lines the writer never saw.
    ///
    /// A reread handle takes the merged bytes: every process on its NFS
    /// client shares it, and [`agree`] refuses a save that would undo them.
    fn commit(&self, handle: u64) -> Result<(), Errno> {
        // A derived file is written through and carries no durability: its
        // handle is never dirty.
        let open = self.handle(handle)?;
        if !open.lock().dirty {
            return Ok(());
        }
        let (path, _claim, mut open) = self.claim_open(&open, Use::Change);
        self.save(&path, &mut open)
    }

    /// Propose what is staged on `open`, whose path is claimed.
    fn save(&self, path: &str, open: &mut Handle) -> Result<(), Errno> {
        if !open.dirty {
            return Ok(());
        }
        let Some(read) = self.read_from(path, open)? else {
            open.dirty = false;
            open.mode = None;
            return Ok(());
        };
        let (base, merged) = self.land(path, read, &open.earlier, open.bytes.clone(), open.mode)?;
        let base = match merged {
            Some(merged) if open.earlier.reread => {
                open.bytes = merged;
                base
            }
            // Kept in the store so a later merge can read it. If this fails
            // the merge has landed and the handle is as it was: the next
            // FLUSH proposes the same bytes, which merge to the same file.
            Some(_) => Base::Blob(
                self.store
                    .with_write(|conn| store_tree::store_blob(conn, &open.bytes))
                    .map_err(|e| errno_for(&e))?,
            ),
            None => base,
        };
        // A reread handle keeps the base the save replaced: one NFS client
        // serves every process on the host, and another may still hold it.
        let replaced = std::mem::replace(&mut open.base, base);
        open.new = None;
        let landed = open.base.clone();
        open.earlier.landed(&replaced, &landed);
        open.mode = None;
        open.dirty = false;
        Ok(())
    }

    /// What the edits of `open`, on `path`, were made from, for the store to
    /// check them against. A file that had not landed when it was opened is
    /// still not there ([`Base::Absent`]), or has landed through another
    /// handle: then it is the bytes this one read, so the two are merged or
    /// refused as two edits of any file are. `None` when it was removed or
    /// replaced before it landed: no name reaches it, and its bytes go with
    /// it.
    fn read_from(&self, path: &str, open: &Handle) -> Result<Option<Base>, Errno> {
        let Some((file, read)) = open.not_landed() else {
            return Ok(Some(open.base.clone()));
        };
        if self.is_gone(path, open) {
            return Ok(None);
        }
        if !file.load(Ordering::Acquire) {
            return Ok(Some(Base::Absent));
        }
        self.store
            .with_write(|conn| store_tree::store_blob(conn, read))
            .map(|blob| Some(Base::Blob(blob)))
            .map_err(|e| errno_for(&e))
    }

    /// Whether the file `open` is open on was removed or replaced before it
    /// landed: no name reaches it.
    fn is_gone(&self, path: &str, open: &Handle) -> bool {
        open.not_landed().is_some_and(|(file, _)| {
            let session = self.session.lock();
            let here = |pending: &Pending| Arc::ptr_eq(&pending.file, file);
            !session.pending.get(path).is_some_and(here) && !file.load(Ordering::Acquire)
        })
    }

    /// Land `bytes` (with `mode`, when set) at `path` against `base`,
    /// answering the base a later write is checked against and, when the
    /// store merged them with another writer's change, the merged bytes. A
    /// blob base is a replace. A file not landed yet ([`Base::Absent`])
    /// takes the bytes in the session (what a later open or rename of it
    /// carries) and is proposed as a create. `earlier` are the handle's
    /// earlier reads ([`Handle::earlier`]): the bytes must mean the same
    /// against each of them as against `base`, decided under the writer with
    /// the proposal.
    fn land(
        &self,
        path: &str,
        base: Base,
        earlier: &Reads,
        bytes: Vec<u8>,
        mode: Option<Mode>,
    ) -> Result<(Base, Option<Vec<u8>>), Errno> {
        let mut mode = mode;
        if base == Base::Absent {
            let mut session = self.session.lock();
            let pending = session.pending.get_mut(path).ok_or(Errno::EIO)?;
            pending.bytes.clone_from(&bytes);
            mode = mode.or(pending.mode);
        }
        let precheck: Precheck = {
            let (base, earlier) = (base.clone(), earlier.clone());
            Box::new(move |conn, writes| {
                writes.iter().try_for_each(|w| match &w.change {
                    Change::Write { bytes, .. } => agree(conn, &w.path, &base, &earlier, bytes),
                    _ => Ok(()),
                })
            })
        };
        let write = match mode {
            Some(mode) => Proposed::write_mode(path, base, bytes, mode),
            None => Proposed::write(path, base, bytes),
        };
        let accepted = self.propose_after(vec![write], Some(precheck))?;
        if let Some(pending) = self.session.lock().pending.remove(path) {
            pending.file.store(true, Ordering::Release);
        }
        let landed = landed(&accepted, path)?;
        let merged = match (&landed, accepted.merged.contains(path)) {
            (Base::Blob(blob), true) => {
                let blob = *blob;
                Some(
                    self.query(|conn| store_tree::blob_bytes(conn, blob))?
                        .ok_or(Errno::EIO)?,
                )
            }
            _ => None,
        };
        Ok((landed, merged))
    }

    /// A proposal through the store's writer (ADR-0042), then materialized
    /// into the checkout under the same writer, as the daemon's `propose`
    /// op does.
    fn propose(&self, writes: Vec<Proposed>) -> Result<Accepted, Errno> {
        self.propose_after(writes, None)
    }

    /// [`StoreFs::propose`], after `precheck` passes under the same writer:
    /// nothing lands between the two.
    fn propose_after(
        &self,
        writes: Vec<Proposed>,
        precheck: Option<Precheck>,
    ) -> Result<Accepted, Errno> {
        let mut paths: Vec<String> = writes.iter().map(|w| w.path.clone()).collect();
        // A created path's new parent directories are checked out too.
        let parents: BTreeSet<String> = paths
            .iter()
            .flat_map(|p| {
                store_tree::parents(p)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .collect();
        paths.extend(parents);
        let named = paths.join("', '");
        let Landed { accepted, checkout } = self
            .store
            .propose(Proposal {
                grant: self.scope.propose.clone(),
                writes,
                precheck,
                checkout: self.options.checkout.clone(),
                scope: paths,
                // Nothing a mount answers reads the projection.
                ahead: true,
            })
            .map_err(|e| {
                log::info!("proposal to '{named}' not applied: {e:#}");
                errno_for(&e)
            })?;
        match checkout {
            Ok(None) => {}
            Ok(Some(problem)) => log::warn!("proposal to '{named}' landed; {problem}"),
            Err(e) => log::warn!(
                "proposal to '{named}' landed; the checkout was not brought up to it: {e}"
            ),
        }
        if let Some(problem) = &accepted.post_commit_error {
            log::warn!("proposal to '{named}' landed; after it: {problem}");
        }
        // A `.gitignore` landed or went: derived-path rules are read again.
        let is_ignore_file = |p: &String| p == ".gitignore" || p.ends_with("/.gitignore");
        if accepted.blobs.keys().any(is_ignore_file) || accepted.removed.iter().any(is_ignore_file)
        {
            let mut ignores = self.ignores.lock();
            ignores.changes += 1;
            ignores.read.clear();
        }
        self.store.request_publish();
        let now = self.clock.now();
        let time = Times::of(self.clock.as_ref());
        // What each landed path is now, as the guest will be served it.
        let mut landed: Vec<(String, Seen)> = Vec::new();
        for path in accepted.blobs.keys() {
            let stat = self.query(|conn| self.stat_path(conn, path))?;
            landed.push((path.clone(), stat.map(|s| (s.kind, s.blob))));
        }
        landed.extend(accepted.removed.iter().map(|p| (p.clone(), None)));
        landed.extend(accepted.rmdirs.iter().map(|p| (p.clone(), None)));
        landed.extend(
            accepted
                .mkdirs
                .iter()
                .map(|p| (p.clone(), Some((Kind::Directory, None)))),
        );
        let merged: Vec<u64> = accepted.merged.iter().map(|p| self.inode_of(p)).collect();
        let mut served = self.served.lock();
        for (path, seen) in landed {
            served.seen.insert(path.clone(), seen);
            served.record_change(&path, now, time);
        }
        // A merged file holds bytes no guest page holds: its next open
        // drops the guest's pages and, serving another size than the guest
        // was told, reads directly (ADR-0045 T6).
        for inode in merged {
            served.pages.remove(&inode);
        }
        drop(served);
        Ok(accepted)
    }

    /// The entry and attribute timeout of `path` ([`Freshness`]).
    fn timeout(&self, path: &str) -> Duration {
        let fresh = &self.options.freshness;
        let now = self.clock.now();
        let recent = self
            .served
            .lock()
            .changed
            .get(path)
            .is_some_and(|&at| now.saturating_sub(at) < fresh.window);
        if recent { fresh.changed } else { fresh.settled }
    }

    /// Serve `path` as it is now, recording a change when it was last
    /// served otherwise.
    fn observe(&self, path: &str, seen: Seen) {
        let now = self.clock.now();
        let time = Times::of(self.clock.as_ref());
        let mut served = self.served.lock();
        if let Some(before) = served.seen.insert(path.to_string(), seen)
            && before != seen
        {
            served.record_change(path, now, time);
        }
    }

    /// What `path` is now, as [`StoreFs::observe`] serves it.
    fn served(&self, path: &str) -> Result<Option<Stat>, Errno> {
        let stat = self.query(|conn| self.stat_path(conn, path))?;
        self.observe(path, stat.map(|s| (s.kind, s.blob)));
        Ok(stat)
    }

    fn new_handle(&self, path: String, handle: Handle) -> u64 {
        let id = self.next_handle.fetch_add(1, Ordering::Relaxed);
        let open = Open {
            path: Mutex::new(path),
            handle: Mutex::new(handle),
        };
        self.handles.lock().insert(id, Arc::new(open));
        id
    }

    /// The files open now on the paths `on` answers for.
    fn opened(&self, on: impl Fn(&str) -> bool) -> Vec<Arc<Open>> {
        let handles = self.handles.lock();
        let opened = handles.values().filter(|open| on(&open.path.lock()));
        opened.cloned().collect()
    }

    /// The files open on `from`, or under it, are on `to` now.
    fn follow(&self, from: &str, to: &str) {
        let under = join(from, "");
        for open in self.opened(|path| path == from || path.starts_with(&under)) {
            let mut path = open.path.lock();
            *path = format!("{to}{}", &path[from.len()..]);
        }
    }

    /// The path of `open`, claimed for `used`, and what it holds. The claim
    /// comes before the lock: a RENAME holds its claim while it takes the
    /// lock of each file open on the path.
    fn claim_open<'a>(
        &'a self,
        open: &'a Open,
        used: Use,
    ) -> (String, Claim<'a>, MutexGuard<'a, Handle>) {
        loop {
            let path = open.path();
            let claim = self.claims.claim(vec![(path.clone(), used)]);
            if open.path() == path {
                return (path, claim, open.lock());
            }
        }
    }

    /// What `path` holds: the stored blob, or a file this session created
    /// that the store does not hold ([`Base::Absent`]), with its bytes.
    fn held(&self, path: &str) -> Result<Option<(Base, Vec<u8>)>, Errno> {
        if let Some((hash, bytes)) = self.query(|conn| blob_of(conn, path))? {
            return Ok(Some((Base::Blob(hash), bytes)));
        }
        Ok(self
            .session
            .lock()
            .pending
            .get(path)
            .map(|pending| (Base::Absent, pending.bytes.clone())))
    }

    /// The path `name` names in the directory `parent`. `ENOENT` for an
    /// empty name, a name containing `/`, or non-UTF-8.
    fn child(&self, parent: u64, name: &[u8]) -> Result<String, Errno> {
        let dir = self.directory(parent)?;
        let name = std::str::from_utf8(name).map_err(|_| Errno::ENOENT)?;
        if name.is_empty() || name.contains('/') {
            return Err(Errno::ENOENT);
        }
        Ok(join(&dir, name))
    }

    /// [`StoreFs::child`], claimed for `used`: what the request learns of the
    /// path stays so until the claim is dropped. The directory is asked for
    /// under the claim, since it may move or go before it is granted.
    fn claim_child(
        &self,
        parent: u64,
        name: &[u8],
        used: Use,
    ) -> Result<(String, Claim<'_>), Errno> {
        loop {
            let named = self.named(parent, name)?;
            let claim = self.claims.claim(vec![(named.clone(), used)]);
            let path = self.child(parent, name)?;
            if path == named {
                return Ok((path, claim));
            }
        }
    }

    /// Both ends of a rename, claimed at once with what is under them.
    fn claim_move(
        &self,
        from: (u64, &[u8]),
        to: (u64, &[u8]),
    ) -> Result<(String, String, Claim<'_>), Errno> {
        loop {
            let named = [self.named(from.0, from.1)?, self.named(to.0, to.1)?];
            let spans = named.iter().map(|p| (p.clone(), Use::ChangeTree));
            let claim = self.claims.claim(spans.collect());
            let paths = [self.child(from.0, from.1)?, self.child(to.0, to.1)?];
            if paths == named {
                let [from, to] = paths;
                return Ok((from, to, claim));
            }
        }
    }

    /// The path `name` would have in `parent`, whatever `parent` is.
    fn named(&self, parent: u64, name: &[u8]) -> Result<String, Errno> {
        let dir = self.path_of(parent)?;
        Ok(join(&dir, &String::from_utf8_lossy(name)))
    }

    /// The path of `inode`, claimed for `used`.
    fn claim_node(&self, inode: u64, used: Use) -> Result<(String, Claim<'_>), Errno> {
        loop {
            let path = self.path_of(inode)?;
            let claim = self.claims.claim(vec![(path.clone(), used)]);
            if self.path_of(inode)? == path {
                return Ok((path, claim));
            }
        }
    }

    /// [`StoreFs::claim_node`] of a directory, which is listed. READDIR and
    /// OPENDIR look at its names, which a save under it does not change.
    fn claim_directory(&self, inode: u64, used: Use) -> Result<(String, Claim<'_>), Errno> {
        let (_, claim) = self.claim_node(inode, used)?;
        Ok((self.directory(inode)?, claim))
    }

    fn entry(&self, path: &str) -> Result<Entry, Errno> {
        let attr = self.attr(path)?;
        Ok(Entry {
            attr,
            ttl: self.timeout(path),
        })
    }

    /// Whether the scope may change the derived path `path` (a directory
    /// when `is_dir`), which lives in scratch and is never a proposal.
    ///
    /// A write's behavior follows its path's class. An execution/v1 write
    /// scope (`Grant::Scoped`, bead `ley-line-open-483134`) bounds authored
    /// paths, the ones that become proposals; a run that may write at all
    /// may write its own scratch, so a narrow scope does not stop a build's
    /// output or a derived temp file. A scope naming nothing writes nowhere.
    /// The other grants keep their path rule for derived paths too.
    fn may_change_derived(&self, path: &str, is_dir: bool) -> bool {
        match &self.scope.propose {
            Grant::Scoped { files, trees } => !(files.is_empty() && trees.is_empty()),
            Grant::Whole | Grant::Paths(_) if is_dir => self.may_propose_under(path),
            grant @ (Grant::Whole | Grant::Paths(_)) => grant.covers(path),
        }
    }

    /// Whether the scope may propose some path under the directory `dir`.
    fn may_propose_under(&self, dir: &str) -> bool {
        match &self.scope.propose {
            Grant::Whole => true,
            Grant::Paths(paths) => {
                let prefix = join(dir, "");
                paths.iter().any(|p| p.starts_with(&prefix))
            }
            // A write scope reaches under the root when it names anything,
            // and under any other directory the grant's own rule covers.
            scoped @ Grant::Scoped { files, trees } => {
                if dir.is_empty() {
                    !(files.is_empty() && trees.is_empty())
                } else {
                    scoped.covers_dir(dir)
                }
            }
        }
    }

    fn handle(&self, handle: u64) -> Result<Arc<Open>, Errno> {
        self.handles
            .lock()
            .get(&handle)
            .cloned()
            .ok_or(Errno::EBADF)
    }

    fn path_of(&self, inode: u64) -> Result<String, Errno> {
        self.inodes
            .lock()
            .by_inode
            .get(&inode)
            .cloned()
            .ok_or(Errno::ENOENT)
    }

    fn inode_of(&self, path: &str) -> u64 {
        let mut inodes = self.inodes.lock();
        if let Some(&inode) = inodes.by_path.get(path) {
            return inode;
        }
        let inode = inodes.next;
        inodes.next += 1;
        inodes.by_path.insert(path.to_string(), inode);
        inodes.by_inode.insert(inode, path.to_string());
        inode
    }

    /// The path of `inode` when it names a directory.
    fn directory(&self, inode: u64) -> Result<String, Errno> {
        let path = self.path_of(inode)?;
        match self.attr(&path)?.kind {
            Kind::Directory => Ok(path),
            Kind::File | Kind::Symlink => Err(Errno::ENOTDIR),
        }
    }

    /// The attributes of `path`, as [`StoreFs::observe`] serves it, or as
    /// scratch holds it.
    fn attr(&self, path: &str) -> Result<Attr, Errno> {
        match self.locate(path)? {
            Located::Stored(stat) => Ok(self.attr_of(path, stat.kind, stat.size, stat.mode)),
            Located::Scratch(stat) => Ok(self.scratch_attr(path, stat)),
            Located::Absent => Err(Errno::ENOENT),
        }
    }

    fn attr_of(&self, path: &str, kind: Kind, size: u64, mode: Option<Mode>) -> Attr {
        let perm = match kind {
            Kind::Directory if self.may_propose_under(path) => 0o755,
            Kind::Directory => 0o555,
            Kind::Symlink => 0o777,
            Kind::File => match (
                self.scope.propose.covers(path),
                mode == Some(Mode::Executable),
            ) {
                (true, true) => 0o755,
                (true, false) => 0o644,
                (false, true) => 0o555,
                (false, false) => 0o444,
            },
        };
        Attr {
            inode: self.inode_of(path),
            kind,
            size,
            perm,
            mtime: self.mtime(path),
        }
    }

    /// The time of the last change recorded for `path`, since the Unix
    /// epoch; the clock's origin when none was recorded.
    fn mtime(&self, path: &str) -> Duration {
        let changed = self.served.lock().times.get(path).copied();
        changed.unwrap_or_else(|| self.clock.origin())
    }

    /// A change to `path` that only this session holds (a directory, or a
    /// file the store does not hold): its and its parent directory's times
    /// move ([`Served::touch`]); the guest made it, so its timeouts stay.
    fn touch(&self, path: &str) {
        let time = Times::of(self.clock.as_ref());
        self.served.lock().touch(path, time);
    }

    /// What `path` is for the guest: an entry of the store's manifest the
    /// scope sees (a file or symlink the scope's `see` covers; a directory
    /// with the whole tree in sight, or with a visible file under it), a
    /// file this session created and has not landed, or nothing. The root
    /// is always a directory.
    fn stat_path(&self, conn: &Connection, path: &str) -> anyhow::Result<Option<Stat>> {
        let dir = Some(Stat {
            kind: Kind::Directory,
            size: 0,
            blob: None,
            mode: None,
        });
        if path.is_empty() {
            return Ok(dir);
        }
        let row: Option<(u32, Option<Vec<u8>>, Option<i64>)> = conn
            .prepare_cached(
                "SELECT t.mode, t.blob_hash, length(b.blob_bytes) FROM _tree t \
                   LEFT JOIN source_blobs b ON b.blob_hash = t.blob_hash WHERE t.path = ?1",
            )?
            .query_row([path], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        // The row as `tree::decode` reads it: a malformed row (a directory
        // with a blob, a file without one, a mode git does not store) is an
        // error here too, never served (bead `ley-line-open-bbd7c8`).
        let row = row
            .map(|(git_mode, hash, size)| {
                store_tree::decode(path, git_mode, hash).map(|entry| (entry, size))
            })
            .transpose()?;
        match row {
            Some((StoreEntry::Dir, _)) => {
                if self.scope.see == Grant::Whole || !self.children(conn, path)?.is_empty() {
                    return Ok(dir);
                }
            }
            Some((StoreEntry::File { mode, blob }, Some(size))) if self.scope.see.covers(path) => {
                return Ok(Some(Stat {
                    kind: if mode == Mode::Symlink {
                        Kind::Symlink
                    } else {
                        Kind::File
                    },
                    size: size as u64,
                    blob: Some(blob),
                    mode: Some(mode),
                }));
            }
            _ => {}
        }
        let session = self.session.lock();
        Ok(session.pending.get(path).map(|pending| Stat {
            kind: Kind::File,
            size: pending.bytes.len() as u64,
            blob: None,
            mode: Some(pending.mode.unwrap_or(Mode::Regular)),
        }))
    }

    /// The names directly under the directory `dir`: the store's entries
    /// the scope sees, and this session's files not landed yet.
    fn children(&self, conn: &Connection, dir: &str) -> anyhow::Result<BTreeMap<String, Kind>> {
        let prefix = join(dir, "");
        // The session before the store: a file lands in the store and then
        // leaves the session, so one that lands meanwhile is in one of the
        // two. The session's paths are never empty and never end in `/`, so
        // a path under `prefix` is longer than it.
        let pending: Vec<String> = self
            .session
            .lock()
            .pending
            .keys()
            .filter(|p| p.starts_with(&prefix))
            .cloned()
            .collect();
        let mut stmt = conn.prepare_cached(
            "SELECT path, mode, blob_hash FROM _tree WHERE substr(path, 1, length(?1)) = ?1",
        )?;
        let whole = self.scope.see == Grant::Whole;
        let mut out = BTreeMap::new();
        for row in stmt.query_map([&prefix], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, u32>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
            ))
        })? {
            let (path, git_mode, blob) = row?;
            // Refuse a malformed row as `tree::decode` does (bead
            // `ley-line-open-bbd7c8`), rather than list it.
            let entry = store_tree::decode(&path, git_mode, blob)?;
            let is_dir = entry == StoreEntry::Dir;
            let rest = &path[prefix.len()..];
            match rest.split_once('/') {
                // A directory is listed with the whole tree in sight, or
                // when a file the scope sees is under it.
                Some((name, _)) => {
                    if whole || (!is_dir && self.scope.see.covers(&path)) {
                        out.insert(name.to_string(), Kind::Directory);
                    }
                }
                None if is_dir => {
                    if whole {
                        out.insert(rest.to_string(), Kind::Directory);
                    }
                }
                None => {
                    if self.scope.see.covers(&path) {
                        let kind = if Mode::from_git(git_mode) == Some(Mode::Symlink) {
                            Kind::Symlink
                        } else {
                            Kind::File
                        };
                        out.insert(rest.to_string(), kind);
                    }
                }
            }
        }
        for path in pending {
            match path[prefix.len()..].split_once('/') {
                Some((name, _)) => out.entry(name.to_string()).or_insert(Kind::Directory),
                None => out
                    .entry(path[prefix.len()..].to_string())
                    .or_insert(Kind::File),
            };
        }
        Ok(out)
    }

    fn query<T>(&self, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> Result<T, Errno> {
        self.store.with_read(f).map_err(|e| {
            log::warn!("store read failed: {e:#}");
            Errno::EIO
        })
    }

    // ── derived paths (ADR-0045 T9) ─────────────────────────────────────

    /// The scratch directory, made now if no derived write made it yet.
    /// `EIO` when derived paths are not enabled or it cannot be made: a
    /// derived write never falls back to the store.
    fn scratch(&self) -> Result<Arc<Scratch>, Errno> {
        let Some(derived) = &self.options.derived else {
            return Err(Errno::EIO);
        };
        let mut held = self.scratch.lock();
        if let Some(scratch) = held.as_ref() {
            return Ok(Arc::clone(scratch));
        }
        let made = Scratch::create(derived).map_err(|e| {
            log::warn!("scratch under {} not made: {e}", derived.parent.display());
            Errno::EIO
        })?;
        let made = Arc::new(made);
        *held = Some(Arc::clone(&made));
        Ok(made)
    }

    fn scratch_made(&self) -> Option<Arc<Scratch>> {
        self.scratch.lock().clone()
    }

    fn scratch_stat(&self, path: &str) -> Result<Option<ScratchStat>, Errno> {
        if path.is_empty() {
            return Ok(None);
        }
        match self.scratch_made() {
            None => Ok(None),
            Some(scratch) => scratch.stat(path).map_err(|e| errno_of(&e)),
        }
    }

    /// Where `path` is: a path the store or this session holds is stored
    /// (tracked wins), else scratch's, else absent. Served as
    /// [`StoreFs::observe`] serves it.
    fn locate(&self, path: &str) -> Result<Located, Errno> {
        let stored = self.served(path)?;
        self.located(path, stored)
    }

    /// [`StoreFs::locate`] without serving: what a request checks before it
    /// changes the path, as a reply never told the guest.
    fn whereis(&self, path: &str) -> Result<Located, Errno> {
        let stored = self.query(|conn| self.stat_path(conn, path))?;
        self.located(path, stored)
    }

    fn located(&self, path: &str, stored: Option<Stat>) -> Result<Located, Errno> {
        if let Some(stat) = stored {
            return Ok(Located::Stored(stat));
        }
        Ok(match self.scratch_stat(path)? {
            Some(stat) => Located::Scratch(stat),
            None => Located::Absent,
        })
    }

    /// Whether a path being made (a directory when `is_dir`) is derived: its
    /// parent is scratch's, or a rule matches it (ADR-0045 T9).
    fn derived_new(&self, path: &str, is_dir: bool) -> Result<bool, Errno> {
        if self.options.derived.is_none() {
            return Ok(false);
        }
        if let Some((parent, _)) = path.rsplit_once('/')
            && matches!(self.whereis(parent)?, Located::Scratch(_))
        {
            return Ok(true);
        }
        if builtin_derived(path, is_dir) {
            return Ok(true);
        }
        self.gitignored(path, is_dir)
    }

    /// Whether the `.gitignore` rules of `path`'s directories ignore it,
    /// nearest directory first: an ignore match is `true`, a whitelist
    /// match `false`, and no match defers to the next directory up.
    fn gitignored(&self, path: &str, is_dir: bool) -> Result<bool, Errno> {
        let mut dir = path.rsplit_once('/').map_or("", |(d, _)| d);
        loop {
            if let Some(rules) = self.ignore_rules(dir)? {
                // `path` relative to `dir`, which is one of its ancestors.
                let rel = path
                    .strip_prefix(dir)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .unwrap_or(path);
                let matched = rules.matched_path_or_any_parents(rel, is_dir);
                if matched.is_ignore() {
                    return Ok(true);
                }
                if matched.is_whitelist() {
                    return Ok(false);
                }
            }
            if dir.is_empty() {
                return Ok(false);
            }
            dir = dir.rsplit_once('/').map_or("", |(d, _)| d);
        }
    }

    /// The rules of `dir`'s `.gitignore`: the store's file, or the
    /// checkout's when the store holds none. Read once; a `.gitignore`
    /// this filesystem lands clears what was read ([`StoreFs::propose_after`]).
    fn ignore_rules(&self, dir: &str) -> Result<Option<Arc<ignore::gitignore::Gitignore>>, Errno> {
        let changes = {
            let ignores = self.ignores.lock();
            if let Some(rules) = ignores.read.get(dir) {
                return Ok(rules.clone());
            }
            ignores.changes
        };
        let file = join(dir, ".gitignore");
        let bytes = match self.query(|conn| blob_of(conn, &file))? {
            Some((_, bytes)) => Some(bytes),
            None => self
                .options
                .checkout
                .as_ref()
                .and_then(|c| std::fs::read(c.dir.join(&file)).ok()),
        };
        let rules = bytes.and_then(|bytes| {
            let mut builder = ignore::gitignore::GitignoreBuilder::new("");
            for line in String::from_utf8_lossy(&bytes).lines() {
                if let Err(e) = builder.add_line(None, line) {
                    log::info!("'{file}': rule {line:?} skipped: {e}");
                }
            }
            match builder.build() {
                Ok(rules) => Some(Arc::new(rules)),
                Err(e) => {
                    log::warn!("'{file}' not read: {e}");
                    None
                }
            }
        });
        // One that landed since these were read may be another file's or
        // this one's: the next to ask reads again.
        let mut ignores = self.ignores.lock();
        if ignores.changes == changes {
            ignores.read.insert(dir.to_string(), rules.clone());
        }
        Ok(rules)
    }

    fn scratch_attr(&self, path: &str, stat: ScratchStat) -> Attr {
        Attr {
            inode: self.inode_of(path),
            kind: stat.kind,
            size: stat.size,
            perm: if stat.kind == Kind::Symlink {
                0o777
            } else {
                stat.perm
            },
            mtime: stat.mtime,
        }
    }

    /// The names under the directory `dir`: the store's
    /// ([`StoreFs::children`]) and scratch's, each marked `true` when it is
    /// scratch's; a name both hold is the stored one.
    fn listing(&self, dir: &str) -> Result<BTreeMap<String, (Kind, bool)>, Errno> {
        let mut out: BTreeMap<String, (Kind, bool)> = self
            .query(|conn| self.children(conn, dir))?
            .into_iter()
            .map(|(name, kind)| (name, (kind, false)))
            .collect();
        if let Some(scratch) = self.scratch_made() {
            for (name, kind) in scratch.list(dir).map_err(|e| errno_of(&e))? {
                out.entry(name).or_insert((kind, true));
            }
        }
        Ok(out)
    }

    fn names_under(&self, dir: &str) -> Result<BTreeMap<String, Kind>, Errno> {
        Ok(self
            .listing(dir)?
            .into_iter()
            .map(|(name, (kind, _))| (name, kind))
            .collect())
    }

    /// Open the scratch file `path` (made with `create`) on a new handle.
    fn open_scratch(&self, path: &str, flags: u32, create: bool) -> Result<u64, Errno> {
        let writable = flags & open_flags::O_ACCMODE != open_flags::O_RDONLY;
        let mut oflags = if writable {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        };
        if create {
            oflags |= libc::O_CREAT | libc::O_EXCL;
        }
        let scratch = self.scratch()?;
        if writable && !create && flags & open_flags::O_TRUNC != 0 {
            let file = scratch
                .open(path, libc::O_RDWR, 0)
                .map_err(|e| errno_of(&e))?;
            scratch.set_len(&file, 0).map_err(|e| errno_of(&e))?;
        }
        let file = scratch
            .open(path, oflags, 0o644)
            .map_err(|e| errno_of(&e))?;
        let append = flags & open_flags::O_APPEND != 0;
        let handle = Handle::on_scratch(file, writable, append);
        Ok(self.new_handle(path.to_string(), handle))
    }
}

/// `data` written into `bytes` at `offset`; a gap past the end reads as
/// zeros.
fn splice(bytes: &mut Vec<u8>, offset: u64, data: &[u8]) {
    let start = offset as usize;
    let end = start + data.len();
    let len = bytes.len().max(end);
    bytes.resize(len, 0);
    bytes[start..end].copy_from_slice(data);
}

/// `name` under the directory `dir` (the root is `""`).
fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// The blob the file or symlink at `path` holds and its bytes, or `None`
/// when the store holds none there.
/// A save whose result depends on which of its handle's reads it was made
/// from ([`Handle::earlier`]): refused `ESTALE`, as a conflicting merge is.
#[derive(Debug)]
pub struct Ambiguous {
    pub path: String,
}

impl std::fmt::Display for Ambiguous {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}': the save means different things against the reads it may have been made from",
            self.path
        )
    }
}

impl std::error::Error for Ambiguous {}

/// Whether `bytes`, saved at `path` by a handle whose base is `base` and
/// which served or landed `earlier` before it, keep every change the store
/// took since each of those, so that landing them loses no one's edit
/// whichever it was made from (bead 5ec040). For each read that differs
/// from what the store holds now, the lines that changed since that read
/// ([`changed_lines`] read → current, on current's side) must be untouched
/// by the save's own edit (current → `bytes`, on current's side): a save
/// that touches them may have been made from that read and would undo
/// them. A handle with no earlier reads always agrees; so does a path the
/// store no longer holds as a file, which the proposal itself decides. A
/// handle whose history dropped a read for its bound never agrees: the
/// save may have been made from the read it no longer remembers.
///
/// [`changed_lines`]: leyline_cli_lib::merge::changed_lines
fn agree(
    conn: &Connection,
    path: &str,
    base: &Base,
    earlier: &Reads,
    bytes: &[u8],
) -> anyhow::Result<()> {
    let Base::Blob(latest) = base else {
        return Ok(());
    };
    if earlier.is_empty() {
        return Ok(());
    }
    let Some((_, current)) = blob_of(conn, path)? else {
        return Ok(());
    };
    let ambiguous = || {
        anyhow::Error::new(Ambiguous {
            path: path.to_string(),
        })
    };
    if !earlier.complete {
        return Err(ambiguous());
    }
    let edit: Vec<LineRange> = changed_lines(&current, bytes)
        .into_iter()
        .map(|c| c.from)
        .collect();
    for read in std::iter::once(latest).chain(&earlier.blobs) {
        let read_bytes = store_tree::blob_bytes(conn, *read)?
            .ok_or_else(|| anyhow::anyhow!("'{path}': a read blob is missing from the store"))?;
        if read_bytes == current {
            continue;
        }
        let since = changed_lines(&read_bytes, &current);
        if since
            .iter()
            .any(|change| edit.iter().any(|e| touches(change.to, *e)))
        {
            return Err(ambiguous());
        }
    }
    Ok(())
}

/// Whether a save's edit `e` (lines of the current file it replaces) undoes
/// or overwrites `since` (lines of the current file a change since a read
/// produced). Two line ranges that share a line touch. An empty `since` is a
/// deletion at that line: an edit that starts, ends or spans there may put
/// the deleted lines back. An empty `e` is an insertion: it overwrites
/// nothing, so it touches only when it falls strictly inside `since`.
fn touches(since: LineRange, e: LineRange) -> bool {
    if since.start == since.end {
        return e.start <= since.start && since.start <= e.end;
    }
    if e.start == e.end {
        return since.start < e.start && e.start < since.end;
    }
    since.start < e.end && e.start < since.end
}

fn blob_of(conn: &Connection, path: &str) -> anyhow::Result<Option<(Hash, Vec<u8>)>> {
    let Some(StoreEntry::File { blob, .. }) = store_tree::entry(conn, path)? else {
        return Ok(None);
    };
    Ok(store_tree::blob_bytes(conn, blob)?.map(|bytes| (blob, bytes)))
}

/// The base a later write to `path` is checked against: the blob an
/// accepted proposal wrote there.
fn landed(accepted: &Accepted, path: &str) -> Result<Base, Errno> {
    accepted
        .blobs
        .get(path)
        .copied()
        .map(Base::Blob)
        .ok_or(Errno::EIO)
}

/// The errno a proposal that was not applied answers: a create whose path
/// another writer filled first is `EEXIST`; any other stale base (a file
/// that moved, or was deleted, and did not merge) `ESTALE`; a path outside
/// the grant `EACCES`; a path no longer there `ENOENT`; a directory change
/// that does not fit the path `EEXIST`, `ENOTEMPTY`, `ENOTDIR` or `EISDIR`
/// as `mkdir(2)`, `rmdir(2)` and `open(2)` answer; a path under a file
/// `ENOTDIR`; every other refusal and every internal failure `EIO`.
pub fn errno_for(err: &anyhow::Error) -> Errno {
    if err.downcast_ref::<Ambiguous>().is_some() {
        return Errno::ESTALE;
    }
    match err.downcast_ref::<Refusal>() {
        Some(Refusal::Stale(moved)) if moved.iter().all(|m| m.expected.is_none()) => Errno::EEXIST,
        Some(Refusal::Stale(_) | Refusal::Conflict { .. }) => Errno::ESTALE,
        Some(Refusal::OutsideGrant { .. }) => Errno::EACCES,
        Some(Refusal::NoSuchFile { .. }) => Errno::ENOENT,
        Some(Refusal::Exists { .. } | Refusal::AliasesExisting { .. }) => Errno::EEXIST,
        Some(Refusal::NotEmpty { .. }) => Errno::ENOTEMPTY,
        Some(Refusal::NotADirectory { .. } | Refusal::PathConflict { .. }) => Errno::ENOTDIR,
        Some(Refusal::IsADirectory { .. }) => Errno::EISDIR,
        _ => Errno::EIO,
    }
}
