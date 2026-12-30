//! The host mount through the kernel (bead `ley-line-open-3e73dc`): the
//! store mounted the way `daemon --mount` mounts it, on the platform's
//! default backend (our NFS server under `mount_nfs` on macOS, FUSE on
//! Linux), and driven with plain file syscalls. What a guest's file
//! operations land through its virtio-fs share, a host process's land here:
//! a save, a merge, a refusal of overlapping lines, a new file of any kind,
//! an empty directory, a mode, a symlink and a rename.
//!
//! The adapters' request-by-request behavior is tested below the kernel in
//! `src/host/tests.rs`; this file proves the kernel's clients reach it.
//!
//! One skip path, named: a macOS whose NFS client corrupts kernel memory is
//! refused by the mount itself (`host::unpatched_nfs_client`), and the test
//! prints that refusal and returns. Any other runner that cannot mount
//! fails. No functional workload here loads the NFS client beyond a handful
//! of operations.

// The platform's default backend is FUSE off macOS, which only a `fuse`
// build mounts; macOS's NFS default needs only `mount` (bead
// `ley-line-open-9d4712`).
#![cfg(all(feature = "mount", any(feature = "fuse", target_os = "macos")))]

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use leyline_cli_lib::daemon::db_pool::LiveDb;
#[cfg(not(target_os = "macos"))]
use leyline_cli_lib::source_write::batch::{Landed, Proposal};
use leyline_cli_lib::source_write::{self, Base, Grant, Proposed};
use leyline_cli_lib::tree::{self as store_tree, Entry, Mode};
use leyline_storefs::host::{self, Mounted};
use leyline_storefs::{Derived, Options, Scope, Store, StoreFs};
use tempfile::TempDir;

const A: &str = "package a\n\nfunc A() int { return 1 }\n";
/// `A` with a tail line under its function: a one-line edit that lands
/// alone, or beside an edit of the package line.
const A_TAILED: &str = "package a\n\nfunc A() int { return 1 }\n// tail\n";
/// Another writer's change to `A`'s function line.
const A_OTHER: &str = "package a\n\nfunc A() int { return 3 }\n";
/// `A` with a head line: an edit two unchanged lines away from
/// `A_OTHER`'s. `A_TAILED`'s line sits right under `A_OTHER`'s, so the two
/// only touch, and touching edits conflict (ADR-0045 T5, amended
/// 2026-11-22).
const A_HEADED: &str = "// head\npackage a\n\nfunc A() int { return 1 }\n";
/// `A_OTHER` and `A_HEADED`, merged.
const A_MERGED: &str = "// head\npackage a\n\nfunc A() int { return 3 }\n";
/// `A` with its package line changed: an edit of other lines than
/// `A_TAILED`'s, made to `A`.
const A_PACKAGED: &str = "package z\n\nfunc A() int { return 1 }\n";

/// How long the mount may take to appear in the mount table.
const ATTACH_DEADLINE: Duration = Duration::from_secs(10);

/// How long ONE kernel-facing call may block before the mount is declared
/// wedged. A call on a mount whose server stopped answering never returns,
/// so the deadline is enforced from outside the call.
const KERNEL_OP_DEADLINE: Duration = Duration::from_secs(30);

/// Run a kernel-facing call on its own thread and wait for it with a
/// deadline; on timeout force-unmount and fail naming the mount.
fn with_kernel_deadline<T: Send + 'static>(
    what: &str,
    mount: &Path,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = mpsc::channel();
    let call = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(KERNEL_OP_DEADLINE) {
        Ok(v) => v,
        Err(mpsc::RecvTimeoutError::Disconnected) => std::panic::resume_unwind(
            call.join()
                .expect_err("a call that sent nothing and ended has panicked"),
        ),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let diagnosis = force_unmount(mount);
            panic!(
                "{what} on the mount at {} did not return within {KERNEL_OP_DEADLINE:?}: \
                 the mount is wedged. {diagnosis}",
                mount.display()
            );
        }
    }
}

/// Force-unmount the mountpoint; a diagnosis line for the failure message.
fn force_unmount(mount: &Path) -> String {
    let unmount = if cfg!(target_os = "macos") {
        Command::new("umount").arg("-f").arg(mount).output()
    } else {
        Command::new("fusermount").arg("-uz").arg(mount).output()
    };
    let unmount = match unmount {
        Ok(o) if o.status.success() => "force-unmounted".to_string(),
        Ok(o) => format!(
            "unmount exited {}: {}",
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => format!("unmount could not run: {e}"),
    };
    format!("mountpoint {}: {unmount}.", mount.display())
}

/// Whether the kernel's mount table names `mount` as a mountpoint. Asks the
/// table, never the filesystem, so polling cannot disturb an attach.
#[cfg(target_os = "macos")]
fn is_mounted(mount: &Path) -> bool {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(mount.as_os_str().as_bytes()).expect("mount path has no NUL");
    // SAFETY: statfs(2) writes a `struct statfs` into the zeroed buffer we
    // own; `c` is a valid NUL-terminated path for the call's duration.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    // SAFETY: the kernel NUL-terminates f_mntonname within its fixed array.
    let on = unsafe { CStr::from_ptr(st.f_mntonname.as_ptr()) };
    on.to_bytes() == mount.as_os_str().as_bytes()
}

#[cfg(not(target_os = "macos"))]
fn is_mounted(mount: &Path) -> bool {
    let want = mount.display().to_string();
    fs::read_to_string("/proc/mounts")
        .map(|t| {
            t.lines()
                .any(|l| l.split(' ').nth(1) == Some(want.as_str()))
        })
        .unwrap_or(false)
}

/// Wait until `mount` is in the mount table, yielding between polls and
/// never sleeping.
fn wait_until_mounted(mount: &Path) {
    let m = mount.to_path_buf();
    with_kernel_deadline("mount-table poll", mount, move || {
        let deadline = Instant::now() + ATTACH_DEADLINE;
        while !is_mounted(&m) {
            assert!(
                Instant::now() < deadline,
                "{} was not attached within {ATTACH_DEADLINE:?}",
                m.display()
            );
            std::thread::yield_now();
        }
    })
}

/// A cold-parsed store over a source tree holding `a.go` and `pkg/b.go`.
struct Fixture {
    _db_dir: TempDir,
    _src: TempDir,
    fs: Arc<StoreFs<Arc<LiveDb>>>,
}

fn fixture() -> Fixture {
    fixture_with(Options::default())
}

fn fixture_with(options: Options) -> Fixture {
    let src = tempfile::tempdir().unwrap();
    for (rel, text) in [("a.go", A), ("pkg/b.go", "package pkg\n")] {
        let p = src.path().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    let db_dir = tempfile::tempdir().unwrap();
    let live = Arc::new(LiveDb::open_fresh_for_test(&db_dir.path().join("live.db")));
    live.with_write(|conn| {
        leyline_cli_lib::cmd_parse::parse_into_conn(conn, src.path(), None, None)?;
        leyline_cli_lib::checkout::ensure_tables(conn)
    })
    .unwrap();
    let scope = Scope {
        see: Grant::Whole,
        propose: Grant::Whole,
    };
    Fixture {
        _db_dir: db_dir,
        _src: src,
        fs: Arc::new(StoreFs::new(live, scope, options)),
    }
}

impl Fixture {
    fn entry(&self, path: &str) -> Option<Entry> {
        self.fs
            .store()
            .with_read(|conn| store_tree::entry(conn, path))
            .unwrap()
    }

    fn stored(&self, path: &str) -> Option<String> {
        let Some(Entry::File { blob, .. }) = self.entry(path) else {
            return None;
        };
        let bytes = self
            .fs
            .store()
            .with_read(|conn| store_tree::blob_bytes(conn, blob))
            .unwrap()?;
        Some(String::from_utf8(bytes).unwrap())
    }

    fn other_writer(&self, path: &str, text: &str) {
        self.fs
            .store()
            .with_write(|conn| {
                source_write::propose(
                    conn,
                    &Grant::Whole,
                    vec![Proposed::write(path, Base::Any, text.as_bytes().to_vec())],
                )
            })
            .unwrap();
    }
}

/// A mount made the way the daemon makes one, attached before it is
/// returned; on a panic the mountpoint is force-unmounted first.
struct TestMount<S: Store + 'static = Arc<LiveDb>> {
    mounted: Option<Mounted<S>>,
    path: PathBuf,
    _dir: TempDir,
}

impl<S: Store + 'static> TestMount<S> {
    async fn new(fs: Arc<StoreFs<S>>) -> TestMount<S> {
        let dir = TempDir::new().expect("create mountpoint");
        let path = dir.path().canonicalize().expect("canonical mountpoint");
        let backend = leyline_cli_lib::lifecycle::default_backend();
        // Port 0: the NFS server takes a free port.
        let mounted = host::mount(fs, &path, &backend, 0)
            .await
            .unwrap_or_else(|e| panic!("mount on {backend}: {e:#}"));
        wait_until_mounted(&path);
        TestMount {
            mounted: Some(mounted),
            path,
            _dir: dir,
        }
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }

    /// Unmount through the guard: the kernel flushes, the server lands
    /// what it staged.
    fn unmount(&mut self) {
        drop(self.mounted.take());
    }
}

impl<S: Store + 'static> Drop for TestMount<S> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "host_mount: cleaned up after a failure: {}",
                force_unmount(&self.path)
            );
        }
        self.unmount();
    }
}

/// Open `path` for reading and writing and read it whole, as an editor
/// loads a file it will save. The open's read is the edit's base on both
/// clients: FUSE takes it at OPEN, NFS at the READ.
fn open_and_read(path: PathBuf) -> (fs::File, String) {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    (file, text)
}

/// Save `text` through the descriptor the file was read with — rewrite from
/// the start, set the length, `fsync`, `close` — and answer the first
/// refusal.
fn save_through(mut file: fs::File, text: &'static str) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.write_all(text.as_bytes())?;
    file.set_len(text.len() as u64)?;
    file.sync_all()?;
    drop(file);
    Ok(())
}

/// Every edit a host process makes through the mount lands as the same
/// proposal storefs makes for a guest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_process_edits_the_store_through_the_mount() {
    #[cfg(target_os = "macos")]
    if let Some(refusal) = host::unpatched_nfs_client(&host::macos::product_version().unwrap()) {
        eprintln!("host_mount: SKIPPED on this host: {refusal}");
        return;
    }
    let f = fixture();
    let mut m = TestMount::new(Arc::clone(&f.fs)).await;

    // Reads: the store's files, as files. An editor holds the file open
    // from its read to its save; another writer lands in between. That
    // writer proposes to the store directly, as a guest or the socket does;
    // a second process through this same mount is
    // `a_second_process_on_one_mount_never_loses_an_edit`.
    let a = m.at("a.go");
    let (file, read) = with_kernel_deadline("open and read", &m.path, move || open_and_read(a));
    assert_eq!(read, A);

    // A save over a disjoint change another writer landed merges.
    f.other_writer("a.go", A_OTHER);
    with_kernel_deadline("disjoint save", &m.path, move || {
        save_through(file, A_HEADED)
    })
    .unwrap();
    assert_eq!(f.stored("a.go").as_deref(), Some(A_MERGED));

    // A save over an overlapping change is refused, and the store keeps the
    // other writer's bytes.
    let b = m.at("pkg/b.go");
    let (file, read) = with_kernel_deadline("open and read", &m.path, move || open_and_read(b));
    assert_eq!(read, "package pkg\n");
    f.other_writer("pkg/b.go", "package other\n");
    let refused = with_kernel_deadline("overlapping save", &m.path, move || {
        save_through(file, "package mine\n")
    });
    assert!(
        refused.is_err(),
        "an overlapping save must fail at fsync or close"
    );
    assert_eq!(f.stored("pkg/b.go").as_deref(), Some("package other\n"));

    // New entries of every kind.
    let root = m.path.clone();
    with_kernel_deadline(
        "create, mkdir, chmod, symlink, rename",
        &m.path,
        move || {
            let mut notes = fs::File::create(root.join("NOTES.txt")).unwrap();
            notes.write_all(b"notes\n").unwrap();
            notes.sync_all().unwrap();
            drop(notes);
            fs::create_dir(root.join("empty")).unwrap();
            let mut run = fs::File::create(root.join("run.sh")).unwrap();
            run.write_all(b"#!/bin/sh\n").unwrap();
            run.sync_all().unwrap();
            drop(run);
            fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("a.go", root.join("main.link")).unwrap();
            fs::rename(root.join("NOTES.txt"), root.join("pkg/NOTES.txt")).unwrap();
        },
    );

    // And out again.
    let root = m.path.clone();
    with_kernel_deadline("mkdir, rmdir, unlink", &m.path, move || {
        fs::create_dir(root.join("gone")).unwrap();
        fs::write(root.join("gone/file.txt"), "gone\n").unwrap();
        assert!(fs::remove_dir(root.join("gone")).is_err(), "not empty");
        fs::remove_file(root.join("gone/file.txt")).unwrap();
        fs::remove_dir(root.join("gone")).unwrap();
        fs::remove_file(root.join("pkg/b.go")).unwrap();
        assert!(!root.join("gone").exists() && !root.join("pkg/b.go").exists());
    });
    m.unmount();

    assert_eq!(f.stored("pkg/NOTES.txt").as_deref(), Some("notes\n"));
    for removed in ["NOTES.txt", "gone", "gone/file.txt", "pkg/b.go"] {
        assert_eq!(f.entry(removed), None, "{removed}");
    }
    assert_eq!(f.entry("empty"), Some(Entry::Dir));
    assert!(matches!(
        f.entry("run.sh"),
        Some(Entry::File {
            mode: Mode::Executable,
            ..
        })
    ));
    assert!(matches!(
        f.entry("main.link"),
        Some(Entry::File {
            mode: Mode::Symlink,
            ..
        })
    ));
    assert_eq!(f.stored("main.link").as_deref(), Some("a.go"));
}

/// Bead `ley-line-open-bc7df6`: an empty file is a file through the
/// kernel. A stored empty file reads as 0 bytes and stats `st_size` 0; a
/// file truncated to empty rereads as empty; a zero-length write to a file
/// changes nothing and to a new file creates it empty; an editor's save of
/// an empty buffer (temp file, rename over) empties the file. Each lands in
/// the store as BLAKE3(""), never as success with nothing landed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_file_reads_and_writes_through_the_mount() {
    #[cfg(target_os = "macos")]
    if let Some(refusal) = host::unpatched_nfs_client(&host::macos::product_version().unwrap()) {
        eprintln!("host_mount: SKIPPED on this host: {refusal}");
        return;
    }
    let f = fixture();
    f.fs.store()
        .with_write(|conn| {
            source_write::propose(
                conn,
                &Grant::Whole,
                vec![
                    Proposed::create("empty.txt", Vec::new()),
                    Proposed::create("swap.txt", b"to be emptied\n".to_vec()),
                ],
            )
        })
        .unwrap();
    let mut m = TestMount::new(Arc::clone(&f.fs)).await;
    let root = m.path.clone();
    let seen = with_kernel_deadline("empty-file reads and writes", &m.path, move || {
        let mut seen = Vec::new();
        let stat = |rel: &str| {
            let meta = fs::metadata(root.join(rel)).unwrap();
            assert!(meta.is_file(), "{rel} is a file");
            meta.len()
        };
        // A stored empty file.
        seen.push((
            "cat empty.txt",
            fs::read(root.join("empty.txt")).unwrap(),
            stat("empty.txt"),
        ));

        // Truncate to empty, then reread.
        let a = fs::OpenOptions::new()
            .write(true)
            .open(root.join("a.go"))
            .unwrap();
        a.set_len(0).unwrap();
        a.sync_all().unwrap();
        drop(a);
        seen.push((
            "truncated a.go",
            fs::read(root.join("a.go")).unwrap(),
            stat("a.go"),
        ));

        // A zero-length write to a file, and to a new one.
        let mut b = fs::OpenOptions::new()
            .write(true)
            .open(root.join("pkg/b.go"))
            .unwrap();
        b.write_all(b"").unwrap();
        b.sync_all().unwrap();
        drop(b);
        seen.push((
            "0-byte write pkg/b.go",
            fs::read(root.join("pkg/b.go")).unwrap(),
            stat("pkg/b.go"),
        ));
        let mut z = fs::File::create(root.join("z.txt")).unwrap();
        z.write_all(b"").unwrap();
        z.sync_all().unwrap();
        drop(z);
        seen.push((
            "0-byte write z.txt",
            fs::read(root.join("z.txt")).unwrap(),
            stat("z.txt"),
        ));

        // An editor saves an empty buffer: write a temp file, rename it over.
        let tmp = root.join(".swap.txt.tmp");
        let t = fs::File::create(&tmp).unwrap();
        t.sync_all().unwrap();
        drop(t);
        fs::rename(&tmp, root.join("swap.txt")).unwrap();
        seen.push((
            "editor save swap.txt",
            fs::read(root.join("swap.txt")).unwrap(),
            stat("swap.txt"),
        ));
        seen
    });
    let expected: Vec<(&str, Vec<u8>, u64)> = vec![
        ("cat empty.txt", Vec::new(), 0),
        ("truncated a.go", Vec::new(), 0),
        ("0-byte write pkg/b.go", b"package pkg\n".to_vec(), 12),
        ("0-byte write z.txt", Vec::new(), 0),
        ("editor save swap.txt", Vec::new(), 0),
    ];
    assert_eq!(seen, expected);
    m.unmount();

    let empty = Some(String::new());
    assert_eq!(f.stored("empty.txt"), empty);
    assert_eq!(f.stored("a.go"), empty, "the truncate landed");
    assert_eq!(f.stored("pkg/b.go").as_deref(), Some("package pkg\n"));
    assert_eq!(f.stored("z.txt"), empty, "the new file landed empty");
    assert_eq!(f.stored("swap.txt"), empty, "the saved empty buffer landed");
    assert_eq!(f.entry(".swap.txt.tmp"), None);
    use leyline_core::ContentAddressed;
    assert_eq!(
        f.entry("a.go"),
        Some(Entry::File {
            mode: Mode::Regular,
            blob: b"".as_slice().hash(),
        })
    );
}

/// Two processes on one mount read `a.go`; B saves an edit of one line,
/// then A saves its edit of another line, made from what it read before
/// B's save. Both go through one NFS client, so the server cannot tell A's
/// write is stale from the write itself. B's edit is never lost: A's save
/// either lands carrying both edits or fails at `fsync` or `close` (bead
/// `ley-line-open-5ec040`). Two descriptors in this process stand for the
/// two processes: to the server they are the same client either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_process_on_one_mount_never_loses_an_edit() {
    #[cfg(target_os = "macos")]
    if let Some(refusal) = host::unpatched_nfs_client(&host::macos::product_version().unwrap()) {
        eprintln!("host_mount: SKIPPED on this host: {refusal}");
        return;
    }
    let f = fixture();
    let mut m = TestMount::new(Arc::clone(&f.fs)).await;
    let (a_path, b_path) = (m.at("a.go"), m.at("a.go"));
    let (a_file, read) =
        with_kernel_deadline("A opens and reads", &m.path, move || open_and_read(a_path));
    assert_eq!(read, A);
    let (b_file, read) =
        with_kernel_deadline("B opens and reads", &m.path, move || open_and_read(b_path));
    assert_eq!(read, A);
    with_kernel_deadline("B saves", &m.path, move || save_through(b_file, A_TAILED)).unwrap();
    assert_eq!(f.stored("a.go").as_deref(), Some(A_TAILED));
    let a_saved = with_kernel_deadline("A saves from its earlier read", &m.path, move || {
        save_through(a_file, A_PACKAGED)
    });
    m.unmount();
    let stored = f.stored("a.go").unwrap();
    assert!(
        stored.contains("// tail"),
        "B's edit was lost: A's save answered {a_saved:?} and the store holds {stored:?}"
    );
    if a_saved.is_ok() {
        assert!(
            stored.contains("package z"),
            "A's save reported success but did not land: {stored:?}"
        );
    }
}

/// A store whose proposals each wait until `want` of them are waiting, or
/// give up and say so.
#[cfg(not(target_os = "macos"))]
struct Together {
    live: Arc<LiveDb>,
    want: usize,
    waiting: std::sync::Mutex<usize>,
    came: std::sync::Condvar,
    alone: std::sync::atomic::AtomicBool,
}

#[cfg(not(target_os = "macos"))]
impl Store for Together {
    fn with_read<T>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        self.live.with_read(f)
    }

    fn with_write<T>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        self.live.with_write(f)
    }

    fn propose(&self, proposal: Proposal) -> anyhow::Result<Landed> {
        let mut waiting = self.waiting.lock().unwrap();
        *waiting += 1;
        self.came.notify_all();
        let (waiting, waited) = self
            .came
            .wait_timeout_while(waiting, Duration::from_secs(10), |n| *n < self.want)
            .unwrap();
        drop(waiting);
        if waited.timed_out() {
            self.alone.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Store::propose(&self.live, proposal)
    }
}

/// ADR-0050 W4: a program waiting for the store keeps no other waiting. Four
/// changes land by proposals that each wait for the other three, and between
/// the third and the fourth the mount answers everything else. FUSE only,
/// whose session is one thread.
#[cfg(not(target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_waits_keeps_no_other_request_waiting() {
    let f = fixture();
    let together = Arc::new(Together {
        live: Arc::clone(f.fs.store()),
        want: 4,
        waiting: Default::default(),
        came: Default::default(),
        alone: Default::default(),
    });
    let scope = Scope {
        see: Grant::Whole,
        propose: Grant::Whole,
    };
    let fs = StoreFs::new(Arc::clone(&together), scope, Options::default());
    let mut m = TestMount::new(Arc::new(fs)).await;
    let root = m.path.clone();
    let store = Arc::clone(&together);
    with_kernel_deadline("changes that wait for each other", &m.path, move || {
        let save = |name: &str, sync: bool| {
            let mut file = fs::File::create(root.join(name)).unwrap();
            file.write_all(name.as_bytes()).unwrap();
            // A `File` closed by its drop reports no error; `sync_all` does,
            // and the store is asked for the bytes below.
            if sync {
                file.sync_all().unwrap();
            }
        };
        std::thread::scope(|s| {
            s.spawn(|| save("one.txt", true));
            s.spawn(|| save("two.txt", false));
            s.spawn(|| fs::rename(root.join("pkg/b.go"), root.join("pkg/moved.go")).unwrap());
            let waiting = store.waiting.lock().unwrap();
            let (waiting, late) = store
                .came
                .wait_timeout_while(waiting, Duration::from_secs(10), |n| *n < 3)
                .unwrap();
            assert!(!late.timed_out(), "{} of 3 changes came", *waiting);
            drop(waiting);
            assert_eq!(fs::read_to_string(root.join("a.go")).unwrap(), A);
            let names: Vec<_> = fs::read_dir(&root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            for name in ["a.go", "pkg", "one.txt", "two.txt"] {
                assert!(names.iter().any(|n| n == name), "{name} of {names:?}");
            }
            save("three.txt", true);
        });
        for name in ["one.txt", "two.txt", "three.txt"] {
            let path = root.join(name);
            assert_eq!(fs::metadata(&path).unwrap().len(), name.len() as u64);
            assert_eq!(fs::read_to_string(&path).unwrap(), name);
        }
    });
    m.unmount();
    assert_eq!(f.stored("pkg/moved.go").as_deref(), Some("package pkg\n"));
    assert_eq!(f.entry("pkg/b.go"), None);
    assert!(!together.alone.load(std::sync::atomic::Ordering::SeqCst));
    for name in ["one.txt", "two.txt", "three.txt"] {
        assert_eq!(f.stored(name).as_deref(), Some(name));
    }
}

/// Build output and the metadata a host writes through the mount stay out
/// of the store (ADR-0045 T9): files under `target/`, and on macOS the
/// AppleDouble `._` file the NFS client writes for an extended attribute
/// (bead `ley-line-open-8d6a8a`), which reads back through the mount.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_output_and_host_metadata_stay_out_of_the_store_through_the_mount() {
    #[cfg(target_os = "macos")]
    if let Some(refusal) = host::unpatched_nfs_client(&host::macos::product_version().unwrap()) {
        eprintln!("host_mount: SKIPPED on this host: {refusal}");
        return;
    }
    let parent = tempfile::tempdir().unwrap();
    let f = fixture_with(Options {
        derived: Some(Derived {
            parent: parent.path().to_path_buf(),
            limit: 64 << 20,
        }),
        ..Options::default()
    });
    let mut m = TestMount::new(Arc::clone(&f.fs)).await;
    let root = m.path.clone();
    let built = with_kernel_deadline("build output", &m.path, move || {
        fs::create_dir_all(root.join("target/debug")).unwrap();
        for i in 0..20 {
            fs::write(
                root.join(format!("target/debug/obj-{i}.o")),
                format!("o{i}\n"),
            )
            .unwrap();
        }
        fs::read_to_string(root.join("target/debug/obj-7.o")).unwrap()
    });
    assert_eq!(built, "o7\n");
    #[cfg(target_os = "macos")]
    {
        let a = m.at("a.go");
        let read = with_kernel_deadline("set and read an extended attribute", &m.path, move || {
            let set = Command::new("xattr")
                .args(["-w", "org.leyline.test", "kept"])
                .arg(&a)
                .status()
                .unwrap();
            assert!(set.success(), "xattr -w through the mount");
            let out = Command::new("xattr")
                .args(["-p", "org.leyline.test"])
                .arg(&a)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        });
        assert_eq!(
            read.trim(),
            "kept",
            "the attribute reads back through the mount"
        );
    }
    let scratch = f.fs.scratch_dir().expect("the mount made its scratch");
    assert!(scratch.join("target/debug/obj-7.o").is_file());
    #[cfg(target_os = "macos")]
    assert!(
        scratch.join("._a.go").is_file(),
        "the NFS client's AppleDouble file is in scratch"
    );
    m.unmount();

    assert_eq!(f.entry("target"), None);
    assert_eq!(f.entry("target/debug/obj-7.o"), None);
    assert_eq!(f.entry("._a.go"), None, "no AppleDouble file in the store");
    assert_eq!(
        f.stored("a.go").as_deref(),
        Some(A),
        "a.go itself is unchanged"
    );
}
