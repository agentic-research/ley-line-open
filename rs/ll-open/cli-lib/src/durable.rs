//! What each flush a proposal issues promises (bead `ley-line-open-98d0c3`).
//!
//! An accepted proposal is durable when its rows are durable in `live.db`:
//! the writer's WAL commit at `synchronous = FULL` with `fullfsync`, one
//! `F_FULLFSYNC` on macOS ([`crate::cmd_daemon`]'s WAL configuration). That
//! commit is the acknowledgement. Everything else a proposal writes is a copy
//! of those rows that a later pass rebuilds, so it needs order, not its own
//! flush:
//!
//! - a checkout file's bytes reach the disk before the rename that installs
//!   it, so a power loss leaves the old file or the whole new one, never a
//!   file whose rename landed ahead of its data;
//! - the rename reaches the disk before the `_checkout_index` row that
//!   records it, so the index never claims a file the directory lost (which
//!   [`crate::checkout::reconcile`] would read as an edit and ingest, undoing
//!   the proposal);
//! - the Σ head's bytes reach the disk before its rename (never a torn head).
//!
//! [`order`] gives that: `F_BARRIERFSYNC` on macOS, which writes the file's
//! data and orders it before later I/O without flushing the drive's cache.
//! Elsewhere it is `fsync(2)`, the only ordering POSIX offers, and a flush:
//! so a pass over many files asks for theirs together ([`order_all`]), then
//! renames them, then orders each directory once.
//!
//! The rows those copies record become durable at the next `F_FULLFSYNC`:
//! the next proposal's commit or a checkpoint. A power loss before then can
//! roll a copy back to its predecessor, which the next reconcile or parse
//! brings forward from the durable rows.

use std::fs::File;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Write `file`'s data and order it before any later write, without
/// flushing the drive's cache: `F_BARRIERFSYNC` on macOS, `fsync(2)`
/// elsewhere.
pub fn order(file: &File, path: &Path) -> io::Result<()> {
    #[cfg(test)]
    record(Event::Order(path.to_path_buf()));
    #[cfg(not(test))]
    let _ = path;
    barrier(file)
}

/// [`order`] on the directory `dir`, so the entries renamed into it or
/// removed from it are ordered before any later write.
pub fn order_dir(dir: &Path) -> io::Result<()> {
    order(&File::open(dir)?, dir)
}

/// How many files [`order_all`] orders at once.
const AT_ONCE: usize = 16;

/// [`order`] on each of `files`, several at once: flushes that are asked for
/// together are served together, by the file system and by the drive. What
/// each answered, in the order of `files`.
pub fn order_all(files: &[(File, PathBuf)]) -> Vec<io::Result<()>> {
    #[cfg(test)]
    for (_, path) in files {
        record(Event::Order(path.clone()));
    }
    let next = AtomicUsize::new(0);
    let answers: Vec<OnceLock<io::Result<()>>> = files.iter().map(|_| OnceLock::new()).collect();
    let work = || {
        while let Some(((file, _), answer)) = {
            let i = next.fetch_add(1, Ordering::Relaxed);
            files.get(i).zip(answers.get(i))
        } {
            let _ = answer.set(barrier(file));
        }
    };
    std::thread::scope(|s| {
        for _ in 1..files.len().min(AT_ONCE) {
            // One that cannot be started leaves its files to the others,
            // and this thread takes whatever they do not.
            let _ = std::thread::Builder::new().spawn_scoped(s, work);
        }
        work();
    });
    let answers = answers.into_iter().map(OnceLock::into_inner);
    answers
        .map(|answer| answer.expect("every file was taken"))
        .collect()
}

/// Rename `from` over `to`.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    record(Event::Rename(to.to_path_buf()));
    std::fs::rename(from, to)
}

// The barrier is the one platform-specific call, one file per platform, so
// a mutation run excludes the file its platform does not build (a mutant in
// code the compiler drops would pass every test: `tools/mutants_diff.sh`).
#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_vendor = "apple")]
use apple::barrier;
#[cfg(not(target_vendor = "apple"))]
mod other;
#[cfg(not(target_vendor = "apple"))]
use other::barrier;

/// Run `body` in one transaction whose commit does not sync the WAL
/// ([`unsynced`]). Inside an open transaction the enclosing commit decides,
/// so the level is left alone.
pub fn commit_unsynced<T>(
    conn: &rusqlite::Connection,
    body: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if !conn.is_autocommit() {
        return body();
    }
    unsynced(conn, || {
        let tx = conn.unchecked_transaction()?;
        let out = body()?;
        #[cfg(test)]
        record(Event::Commit);
        tx.commit()?;
        Ok(out)
    })
}

/// Run `body`, whose commits do not sync the WAL (`synchronous = NORMAL`),
/// restoring the connection's level after. For rows that only record or
/// derive from what a durable commit already holds: a later `F_FULLFSYNC`
/// makes them durable, and losing them before then loses nothing a later
/// pass cannot rebuild. Not inside an open transaction, whose level SQLite
/// does not change.
pub fn unsynced<T>(
    conn: &rusqlite::Connection,
    body: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let level: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // A caller may outlive a panic of `body` and go on to commit rows that
    // must be synced (ADR-0050 W2).
    let done = catch_unwind(AssertUnwindSafe(body));
    conn.pragma_update(None, "synchronous", level)?;
    done.unwrap_or_else(|panic| resume_unwind(panic))
}

/// One durability-relevant step, in the order a test thread issued them.
#[cfg(test)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    Order(std::path::PathBuf),
    Rename(std::path::PathBuf),
    Commit,
}

#[cfg(test)]
thread_local! {
    static EVENTS: std::cell::RefCell<Vec<Event>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn record(event: Event) {
    EVENTS.with(|e| e.borrow_mut().push(event));
}

/// The steps this thread issued since the last call, oldest first.
#[cfg(test)]
pub fn take_events() -> Vec<Event> {
    EVENTS.with(|e| std::mem::take(&mut *e.borrow_mut()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn order_writes_the_data_and_records_the_step() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"bytes").unwrap();
        take_events();
        order(&File::open(&path).unwrap(), &path).unwrap();
        order_dir(dir.path()).unwrap();
        assert_eq!(
            take_events(),
            [
                Event::Order(path.clone()),
                Event::Order(dir.path().to_path_buf())
            ]
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"bytes");
    }

    #[test]
    fn order_all_answers_for_each_file_in_its_place() {
        let dir = TempDir::new().unwrap();
        // More than are ordered at once, and one that cannot be.
        let bad = AT_ONCE + 3;
        let mut files: Vec<(File, PathBuf)> = (0..2 * AT_ONCE)
            .map(|i| {
                let path = dir.path().join(i.to_string());
                (File::create(&path).unwrap(), path)
            })
            .collect();
        let (_reader, writer) = std::io::pipe().unwrap();
        files[bad].0 = File::from(std::os::fd::OwnedFd::from(writer));
        take_events();
        let answers = order_all(&files);
        assert_eq!(answers.len(), files.len());
        for (i, answer) in answers.iter().enumerate() {
            assert_eq!(answer.is_err(), i == bad, "file {i}: {answer:?}");
        }
        let ordered = files.iter().map(|(_, path)| Event::Order(path.clone()));
        assert_eq!(take_events(), ordered.collect::<Vec<_>>());
        assert!(order_all(&[]).is_empty());
    }

    #[test]
    fn order_reports_a_descriptor_it_cannot_sync() {
        // A pipe has no data on a disk to order: the OS refuses the sync
        // (EBADF for F_BARRIERFSYNC on macOS, EINVAL for fsync on Linux),
        // and `order` must surface that error, not swallow it.
        let (_reader, writer) = std::io::pipe().unwrap();
        let pipe = File::from(std::os::fd::OwnedFd::from(writer));
        let err = order(&pipe, Path::new("pipe")).unwrap_err();
        #[cfg(target_vendor = "apple")]
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        #[cfg(not(target_vendor = "apple"))]
        assert!(err.raw_os_error().is_some(), "{err}");
    }

    #[test]
    fn an_unsynced_commit_lands_its_rows_and_restores_the_level() {
        let dir = TempDir::new().unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("db")).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "synchronous", "FULL").unwrap();
        conn.execute("CREATE TABLE t (v INTEGER)", []).unwrap();
        take_events();
        let seen = commit_unsynced(&conn, || {
            let level: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
            conn.execute("INSERT INTO t VALUES (1)", [])?;
            Ok(level)
        })
        .unwrap();
        assert_eq!(seen, 1, "the body commits at NORMAL");
        let after: i64 = conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after, 2, "FULL is restored");
        let n: i64 = conn
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(take_events(), [Event::Commit]);
    }

    #[test]
    fn a_failed_unsynced_commit_rolls_back_and_restores_the_level() {
        let dir = TempDir::new().unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("db")).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "synchronous", "FULL").unwrap();
        conn.execute("CREATE TABLE t (v INTEGER)", []).unwrap();
        let failed = commit_unsynced(&conn, || -> anyhow::Result<()> {
            conn.execute("INSERT INTO t VALUES (1)", [])?;
            anyhow::bail!("refused")
        });
        assert!(failed.is_err());
        let level: i64 = conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(level, 2);
        let n: i64 = conn
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "nothing of the failed body landed");
    }

    #[test]
    fn inside_an_open_transaction_the_level_is_left_alone() {
        let dir = TempDir::new().unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("db")).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "synchronous", "FULL").unwrap();
        conn.execute("CREATE TABLE t (v INTEGER)", []).unwrap();
        let outer = conn.unchecked_transaction().unwrap();
        let seen = commit_unsynced(&conn, || {
            Ok(conn.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?)
        })
        .unwrap();
        outer.commit().unwrap();
        assert_eq!(seen, 2);
    }
}
