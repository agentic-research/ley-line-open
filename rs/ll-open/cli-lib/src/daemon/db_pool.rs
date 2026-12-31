//! Living-database container — reader pool + dedicated writer connection.
//!
//! Bead `ley-line-open-f0239d` (WAL adoption 15b). Pairs with 15a
//! (bead `ley-line-open-98fb67`): 15a made the live db file-backed with
//! `journal_mode=WAL`; 15b splits the single `Mutex<Connection>` into
//! N pooled reader connections + 1 dedicated writer so the WAL win
//! (concurrent readers making progress against a single-writer db) is
//! actually realized end-to-end.
//!
//! Empirical target: `docs/research/2026-05-08-workerd-wal-sqlite-experiment.md`
//! measured p99 reads at 290–375 µs on file-backed WAL@N=10 readers +
//! 1 writer vs 120–250 ms p99 on DELETE-journal — ~600× improvement.
//! The single-`Mutex<Connection>` daemon shape prior to this change
//! would have serialized all reads at the Rust level, hiding the win.
//!
//! Design:
//! - **Reader pool**: `r2d2::Pool<SqliteConnectionManager>` with
//!   `PRAGMA query_only=ON` and `PRAGMA busy_timeout=5000` applied to
//!   every checkout via `with_init`. Writes on a reader connection
//!   fail-loud with `SQLITE_READONLY`.
//! - **Writer**: single `parking_lot::Mutex<rusqlite::Connection>`
//!   mirroring SQLite WAL's own writer-serialization at the Rust
//!   level. This is not a limitation — it *matches* SQLite's
//!   guarantee.
//!
//! Pool size defaults to `min(10, available_parallelism())`. The bench
//! showed N=10 as the sweet spot; higher hits diminishing returns as
//! per-connection overhead outweighs concurrency gain.

use parking_lot::Mutex;
use std::path::Path;

use anyhow::{Context, Result};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::Connection;

use crate::source_write::batch::{Landed, Proposal, Queue};

/// The reader pool's connection manager: [`SqliteConnectionManager`], except
/// that a reader whose temp database has been opened is discarded when it
/// returns to the pool, and the pool opens a fresh one (bead
/// `ley-line-open-3befbc`). The `query` op refuses a statement that opens
/// it, but SQLite opens the temp schema while preparing such a statement
/// (a `NATURAL` join with `temp.sqlite_master`, `pragma_table_info(..,
/// 'temp')`), before the refusal; no reader op uses it, so a reader that has
/// it open is one a caller changed, and is not handed out again.
#[derive(Debug)]
pub struct ReaderManager(SqliteConnectionManager);

impl r2d2::ManageConnection for ReaderManager {
    type Connection = Connection;
    type Error = rusqlite::Error;

    fn connect(&self) -> std::result::Result<Connection, rusqlite::Error> {
        self.0.connect()
    }

    fn is_valid(&self, conn: &mut Connection) -> std::result::Result<(), rusqlite::Error> {
        self.0.is_valid(conn)
    }

    fn has_broken(&self, conn: &mut Connection) -> bool {
        // One returned inside a transaction (its reader panicked) would
        // serve that snapshot to the next.
        !conn.is_autocommit() || super::sql_read_only::temp_is_open(conn)
    }
}

/// Run `f`, which may wait for the writer, without holding up the tasks of
/// the async runtime whose worker this is. Whoever has the writer may be
/// waiting for one of those (an enrichment, for its language server), so
/// readers parked on every worker would never be let go. The same goes for a
/// wait for whoever waits for the writer: a mount's request, for an earlier
/// one on the same path.
pub fn off_the_runtime<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// The daemon's living-database container. Replaces the pre-15b
/// `Mutex<Connection>` field on `DaemonContext`.
///
/// Field access is `pub` so helper functions in `cmd_daemon.rs` that
/// need the raw writer mutex (`read_total_changes`) or the publisher's
/// lock and pool (`publish_living_db`) reach them without going through
/// `with_read` / `with_write`.
pub struct LiveDb {
    /// Shared read-only connection pool. `with_read` checks out one
    /// connection per closure invocation; connections return to the
    /// pool on Drop. Each pool connection has `query_only=ON` so a
    /// misclassified write path fails with `SQLITE_READONLY` instead
    /// of silently mutating state.
    pub reader_pool: r2d2::Pool<ReaderManager>,
    /// Single dedicated writer connection. Held exclusively by
    /// `with_write` — SQLite WAL serializes writers at the file
    /// level, and this `Mutex` mirrors that constraint at the Rust
    /// level. There is no path to run two write transactions
    /// concurrently through this API; a caller that tries will block
    /// on the mutex, matching what SQLite would do at the file lock.
    pub writer: Mutex<Connection>,
    /// The single publisher (bead `ley-line-open-8c8ded`). Every daemon
    /// publish of the living db into the arena holds it from the serialize
    /// to the root advance, so two publishes never write the inactive
    /// buffer at once and a later publish never carries an older image.
    /// A publish reads through a pool connection and holds this lock, not
    /// `writer`: proposals commit while an image is being written.
    pub publish_lock: Mutex<()>,
    /// Wakes the daemon's publisher. A landed proposal requests a publish
    /// here instead of publishing inline; the publisher coalesces every
    /// commit since its last publish into one image.
    pub publish_requested: tokio::sync::Notify,
    /// The proposals waiting for `writer` ([`LiveDb::propose`]).
    proposals: Queue,
}

/// Compute the default reader pool size.
///
/// `min(10, available_parallelism())` with a floor of 2. The bench in
/// `docs/research/2026-05-08-workerd-wal-sqlite-experiment.md` showed
/// N=10 as the sweet spot on Apple Silicon; smaller machines cap at
/// their core count. Floor of 2 so a wonky `available_parallelism()`
/// (single-thread runners, containers with 1 CPU) can't collapse the
/// pool to a single connection — that would defeat the whole point.
pub fn default_pool_size() -> u32 {
    const MAX_POOL_SIZE: u32 = 10;
    const MIN_POOL_SIZE: u32 = 2;

    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4);
    cores.clamp(MIN_POOL_SIZE, MAX_POOL_SIZE)
}

impl LiveDb {
    /// Build a `LiveDb` from a writer connection + a file-backed db path.
    ///
    /// The writer connection is passed in already-configured — 15a's
    /// `configure_wal` runs on it in `init_living_db` before this
    /// constructor sees it. The reader pool is built fresh here,
    /// attaching to the same `.live.db` file with `query_only=ON` +
    /// `busy_timeout=5000` applied per-connection.
    ///
    /// # Errors
    ///
    /// - Pool build fails when the file cannot be opened for read (missing
    ///   file, permission error, corrupt header). The writer connection
    ///   must have been created against `path` before this call so the
    ///   file exists.
    /// - Any `with_init` pragma failure aborts pool build.
    pub fn new(writer: Connection, path: &Path, pool_size: u32) -> Result<Self> {
        // Reader pragmas applied on every pool checkout:
        // - `query_only=ON` — writes fail SQLITE_READONLY. Belt-and-braces
        //   against a misclassified `with_read` path that tries to mutate.
        // - `busy_timeout=5000` — wait 5s rather than fail immediately on
        //   transient WAL contention. WAL rarely blocks readers, but a
        //   long checkpoint under load can briefly acquire the writer
        //   lock; we'd rather wait than surface the transient failure.
        //
        // We deliberately do NOT set `journal_mode=WAL` on readers —
        // journal_mode is per-database-file, not per-connection, and once
        // the writer sets it, every subsequent connection sees WAL.
        // Setting it on a read-only connection also fails silently in
        // some SQLite versions, which would mask real WAL regressions.
        // - Only the virtual-table modules the `query` op may reach
        //   (`sql_read_only::restrict_modules`, bead `ley-line-open-a9be1f`):
        //   dropped before anything runs, so no reader ever connects a
        //   module outside the allow-list, however a statement names it.
        //   No reader op reads an FTS, R-tree or vec0 table in `live.db`.
        //   No statement may read a virtual table on the connection before
        //   it: one connected before the drop would stay readable.
        let manager = SqliteConnectionManager::file(path).with_init(|conn| {
            conn.pragma_update(None, "query_only", "ON")?;
            conn.pragma_update(None, "busy_timeout", 5000i64)?;
            super::sql_read_only::restrict_modules(conn)?;
            Ok(())
        });

        let reader_pool = r2d2::Pool::builder()
            .max_size(pool_size)
            // Eager min_idle so the pragma-consistency invariant holds
            // at startup — the wal_pool_concurrent_readers_daemon_test
            // suite asserts every pool connection has journal_mode=wal
            // + query_only=ON, and lazy fill would let that pass by
            // never having opened a connection. Also warms the pool
            // for the p99-read-latency assertion; a cold pool would
            // pay a first-open cost inside the measured window.
            .min_idle(Some(pool_size))
            // Nothing is gained by closing a reader of a local file after a
            // while to open it again. The timer that would also outlives the
            // pool: its three threads stay for up to 30 s after a drop, and
            // a process that opens many stores runs out of threads.
            .idle_timeout(None)
            .max_lifetime(None)
            .build(ReaderManager(manager))
            .with_context(|| {
                format!(
                    "build reader connection pool for live_db at {}",
                    path.display()
                )
            })?;

        Ok(Self {
            reader_pool,
            writer: Mutex::new(writer),
            publish_lock: Mutex::new(()),
            publish_requested: tokio::sync::Notify::new(),
            proposals: Queue::default(),
        })
    }

    /// Land a proposal on the writer, in one pass with the others waiting
    /// for it (ADR-0050 W2). Blocks as taking the writer does.
    pub fn propose(&self, proposal: Proposal) -> Result<Landed> {
        off_the_runtime(|| self.proposals.submit(&self.writer, proposal))
    }

    #[cfg(test)]
    pub(crate) fn wait_for_proposals(&self, n: usize) {
        self.proposals.wait_for(n);
    }

    /// Run `f` on a reader held to one snapshot, in which the projection is
    /// not behind what the store had accepted when this was called (ADR-0050
    /// W3). Where it is behind, this takes the writer and catches it up; the
    /// snapshot is then taken before anything more is accepted, so a stream
    /// of writes does not put a reader off for ever.
    ///
    /// Not from a thread that holds `writer`.
    pub fn projected<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let writer = || Ok(self.writer.lock());
        self.read_projected(self.reader_pool.connection_timeout(), writer, f)
    }

    /// [`LiveDb::projected`], waiting no longer than `wait` for a reader, nor
    /// for the writer where the projection is behind.
    pub fn projected_within<T>(
        &self,
        wait: std::time::Duration,
        f: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let writer = || {
            self.writer.try_lock_for(wait).with_context(|| {
                format!("the projection is behind, and the writer was busy for {wait:?}")
            })
        };
        self.read_projected(wait, writer, f)
    }

    fn read_projected<'a, T>(
        &'a self,
        wait: std::time::Duration,
        writer: impl FnOnce() -> Result<parking_lot::MutexGuard<'a, Connection>>,
        f: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let reader = || {
            let conn = self
                .reader_pool
                .get_timeout(wait)
                .map_err(|e| anyhow::anyhow!("reader pool checkout failed: {e}"))?;
            conn.execute_batch("BEGIN")?;
            // The snapshot is the one this reads.
            let behind = crate::behind::is_behind(&conn)?;
            anyhow::Ok((conn, behind))
        };
        let (mut conn, behind) = reader()?;
        if behind {
            // Back to the pool first: a thread that waits for the writer
            // holds no reader, which the mounts take without waiting.
            conn.execute_batch("ROLLBACK")?;
            drop(conn);
            (conn, _) = off_the_runtime(|| {
                let writer = writer()?;
                crate::behind::catch_up(&writer)?;
                reader()
            })?;
        }
        let out = f(&mut conn);
        // The transaction only read, so how it ends changes nothing, and an
        // error of `f` may have ended it.
        if !conn.is_autocommit() {
            conn.execute_batch("ROLLBACK")?;
        }
        out
    }

    /// The writer, with the projection caught up: what a pass that reads or
    /// extends the projection takes.
    pub fn projected_writer(&self) -> Result<parking_lot::MutexGuard<'_, Connection>> {
        off_the_runtime(|| {
            let writer = self.writer.lock();
            crate::behind::catch_up(&writer)?;
            Ok(writer)
        })
    }

    /// The writer, whatever the projection owes: what a parse pass takes,
    /// which takes in what is owed itself.
    pub(crate) fn unprojected_writer(&self) -> parking_lot::MutexGuard<'_, Connection> {
        off_the_runtime(|| self.writer.lock())
    }

    /// Ask the daemon's publisher to publish what has committed. Returns at
    /// once; requests made while a publish runs are served by the next one.
    pub fn request_publish(&self) {
        self.publish_requested.notify_one();
    }

    /// Open a fresh file-backed WAL LiveDb at `path`. Convenience for
    /// integration tests + fixtures that need a working LiveDb without
    /// running the full `init_living_db` recovery pipeline.
    ///
    /// Applies the same WAL pragma set the daemon uses in production
    /// (`journal_mode=WAL`, `synchronous=NORMAL`) so tests reflect
    /// real behavior. Panics on failure — meant for tests, not
    /// production.
    ///
    /// Pool size defaults to 4 for test workloads — enough to
    /// exercise concurrency without opening more file handles than
    /// a typical test needs.
    pub fn open_fresh_for_test(path: &Path) -> Self {
        let writer = Connection::open(path).expect("open test live db");
        let mode: String = writer
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .expect("set journal_mode=WAL");
        assert_eq!(
            mode.to_lowercase(),
            "wal",
            "test live db must accept WAL pragma",
        );
        writer
            .pragma_update(None, "synchronous", "NORMAL")
            .expect("set synchronous=NORMAL");
        Self::new(writer, path, 4).expect("build test LiveDb")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Build a fresh WAL-configured writer connection at `path`. Mirrors
    /// what `init_living_db` produces so tests exercise the same shape
    /// as production.
    fn wal_writer(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        conn.pragma_update(None, "synchronous", "NORMAL").unwrap();
        conn
    }

    /// Bead `ley-line-open-3befbc`: a reader returned with its temp database
    /// open is discarded and replaced by a fresh one; a reader returned
    /// without is kept, the same connection, its per-connection settings
    /// intact.
    #[test]
    fn a_reader_with_its_temp_database_open_is_discarded() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("pool_test.db");
        let live = LiveDb::new(wal_writer(&path), &path, 1).unwrap();
        let cache_size = |conn: &Connection| -> i64 {
            conn.query_row("PRAGMA cache_size", [], |r| r.get(0))
                .unwrap()
        };

        let reader = live.reader_pool.get().unwrap();
        assert!(!crate::daemon::sql_read_only::temp_is_open(&reader));
        reader.pragma_update(None, "cache_size", -1234).unwrap();
        drop(reader);
        let reader = live.reader_pool.get().unwrap();
        assert_eq!(cache_size(&reader), -1234, "a clean reader is kept");

        reader
            .query_row("SELECT count(*) FROM temp.sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap();
        assert!(crate::daemon::sql_read_only::temp_is_open(&reader));
        drop(reader);
        let reader = live.reader_pool.get().unwrap();
        assert!(
            !crate::daemon::sql_read_only::temp_is_open(&reader),
            "the dirtied reader was replaced"
        );
        assert_ne!(cache_size(&reader), -1234, "by a fresh connection");
    }

    #[test]
    fn default_pool_size_respects_bounds() {
        let size = default_pool_size();
        assert!(size >= 2, "pool size floor is 2, got {size}");
        assert!(size <= 10, "pool size cap is 10, got {size}");
    }

    #[test]
    fn new_populates_reader_pool_with_query_only_readers() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("pool_test.db");
        let writer = wal_writer(&path);
        let live = LiveDb::new(writer, &path, 4).expect("build LiveDb");

        // Every checkout must report `query_only = ON` (returned as
        // "1"/"0" or "on"/"off" depending on SQLite version; both are
        // acceptable when the numeric-1 case is truthy).
        for _ in 0..4 {
            let conn = live.reader_pool.get().expect("checkout reader");
            let query_only: i64 = conn
                .query_row("PRAGMA query_only", [], |r| r.get(0))
                .unwrap();
            assert_eq!(query_only, 1, "every reader must have query_only=ON");
        }
    }

    #[test]
    fn reader_pool_write_fails_readonly() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("readonly_test.db");
        let writer = wal_writer(&path);
        // Seed a table via the writer so the reader has something to
        // legitimately query — the point is that a WRITE from a reader
        // fails, not that reads fail on an empty db.
        writer
            .execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);")
            .unwrap();
        let live = LiveDb::new(writer, &path, 2).unwrap();

        let reader = live.reader_pool.get().unwrap();
        let err = reader
            .execute("INSERT INTO t (v) VALUES ('nope')", [])
            .expect_err("write through reader must fail");
        // rusqlite renders `SQLITE_READONLY` errors with the string
        // "readonly" in the message; assert on that rather than
        // exact enum variant (which changed shape across rusqlite
        // versions).
        let msg = format!("{err}");
        assert!(
            msg.to_lowercase().contains("readonly"),
            "expected SQLITE_READONLY error, got: {msg}",
        );

        // --- post-fault usability (bead `ley-line-open-5e6ce6`) ---
        //
        // Everything above stops at "it returned an error", which is only
        // half the contract. A refusal that also wedged the connection, or
        // poisoned the pool, or left a lock behind would satisfy every
        // assertion above and still break the caller.
        //
        // That is not hypothetical: the same shape let a first-draft fix for
        // a Turso checkpoint bug look complete, because its test checked only
        // `result.is_err()`. An adversarial pass had to add "insert another
        // row, read it back" to catch that the connection had been left
        // corrupt. These three assertions are that pass, applied here.

        // 1. The connection that refused the write still reads. A refusal
        //    must not consume the connection it refused on.
        let seen: i64 = reader
            .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
            .expect("the refusing connection must remain usable for reads");
        assert_eq!(seen, 0, "the refused INSERT must not have landed");

        // 2. The pool still vends. Returning a connection that errored must
        //    not poison it for the next checkout — this is the assertion
        //    that would fail if a failed statement left an open transaction.
        drop(reader);
        let reader = live
            .reader_pool
            .get()
            .expect("the pool must still vend readers after a refused write");
        let seen: i64 = reader
            .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
            .expect("a freshly checked-out reader must work");
        assert_eq!(seen, 0);

        // 3. The writer is unaffected, and its work is visible to readers.
        //    A refused write that had left a lock behind would hang or fail
        //    here rather than at the point of the refusal, which is exactly
        //    why asserting on the error alone is not enough.
        //
        //    (`writer` is a `parking_lot::Mutex`, which does not poison, so
        //    the thing under test is SQLite's file-level state rather than
        //    Rust's lock state.)
        live.writer
            .lock()
            .execute("INSERT INTO t (v) VALUES ('real')", [])
            .expect("the writer must still write after a reader was refused");
        let seen: i64 = reader
            .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
            .expect("reader must observe the writer's committed row");
        assert_eq!(
            seen, 1,
            "a reader must see a post-refusal commit — otherwise the refusal \
             left the WAL or the pool in a state that hides new writes"
        );
    }
}
