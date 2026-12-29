//! ADR-0050 W3's falsifiers, and that accepting first changes nothing in the
//! end.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use proptest::prelude::*;
use tempfile::TempDir;

use super::*;
use crate::cmd_daemon::{live_db_path_for, publish_if_dirty, publish_living_db, snapshot_to_arena};
use crate::daemon::db_pool::LiveDb;
use crate::source_write::batch::tests::{
    Store, contents, create, projected_cold, projection, proposal, step, store, told, write_of,
};
use crate::source_write::batch::{Landed, Proposal, land};
use crate::source_write::{Base, Proposed};
use crate::store_root::DerivedFrom;

/// `proposal`, whose proposer does not wait for the projection.
fn ahead(proposal: Proposal) -> Proposal {
    Proposal {
        ahead: true,
        ..proposal
    }
}

fn behind(conn: &Connection) -> bool {
    is_behind(conn).unwrap()
}

/// Whether what the projection says it was built from is what the store holds.
fn matches(conn: &Connection) -> bool {
    let stamped = DerivedFrom::read(conn).unwrap().unwrap().store_root;
    stamped == crate::store_root::store_root(conn).unwrap()
}

fn defines(conn: &Connection, token: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM node_defs WHERE token = ?1)",
        [token],
        |r| r.get(0),
    )
    .unwrap()
}

fn one(outcomes: Vec<Result<Landed>>) -> Landed {
    let [landed] = <[_; 1]>::try_from(outcomes).expect("one outcome");
    landed.unwrap()
}

/// A daemon's store over the tree [`store`] makes, with an arena to publish
/// into.
struct Daemon {
    live: Arc<LiveDb>,
    ctrl: PathBuf,
    checkout: TempDir,
    _dir: TempDir,
}

fn daemon() -> Daemon {
    let s = store();
    let dir = TempDir::new().unwrap();
    let ctrl = dir.path().join("d.ctrl");
    let live = live_db_path_for(&ctrl);
    s.conn
        .execute("VACUUM INTO ?1", [live.to_str().unwrap()])
        .unwrap();
    const SIZE: u64 = 2 * 1024 * 1024;
    let arena = ctrl.with_extension("arena");
    leyline_core::create_arena(&arena, SIZE).unwrap();
    leyline_core::Controller::open_or_create(&ctrl)
        .unwrap()
        .set_arena(&arena.to_string_lossy(), SIZE)
        .unwrap();
    Daemon {
        live: Arc::new(LiveDb::open_fresh_for_test(&live)),
        ctrl,
        checkout: s.checkout,
        _dir: dir,
    }
}

impl Daemon {
    fn write(&self, path: &str, text: &str) -> Landed {
        let write = Proposed::write(path, Base::Any, text.as_bytes().to_vec());
        let proposal = proposal(self.checkout.path(), vec![write]);
        self.live.propose(ahead(proposal)).unwrap()
    }

    /// Accept a write that creates `new.go`, which defines `New`.
    fn accept(&self) -> Landed {
        let new = Proposed::create("new.go", b"package n\n\nfunc New() {}\n".to_vec());
        let proposal = proposal(self.checkout.path(), vec![new]);
        self.live.propose(ahead(proposal)).unwrap()
    }

    fn published<T>(&self, read: impl FnOnce(&Connection) -> T) -> T {
        read(
            leyline_fs::SqliteGraph::from_arena(&self.ctrl)
                .unwrap()
                .conn(),
        )
    }
}

/// What the answer means: the bytes and the manifest are durable and in the
/// checkout, in one synced commit, and the projection is as it was.
#[test]
fn an_accepted_write_is_stored_and_checked_out_before_it_is_projected() {
    let s = store();
    let before = DerivedFrom::read(&s.conn).unwrap().unwrap();
    crate::durable::take_events();
    let write = Proposed::create("new.go", b"package n\n\nfunc New() {}\n".to_vec());
    let landed = one(land(
        &s.conn,
        vec![ahead(proposal(s.checkout.path(), vec![write]))],
    ));
    assert_eq!(landed.checkout, Ok(None));
    assert_eq!(landed.accepted.store_root, None, "no root is folded for it");
    let blob = landed.accepted.blobs["new.go"];
    assert_eq!(
        crate::tree::entry(&s.conn, "new.go")
            .unwrap()
            .unwrap()
            .blob(),
        Some(blob)
    );
    assert!(s.checkout.path().join("new.go").exists());
    assert!(!defines(&s.conn, "New"));
    assert!(behind(&s.conn));
    assert_eq!(DerivedFrom::read(&s.conn).unwrap().unwrap(), before);
    let first = crate::durable::take_events().into_iter().next();
    assert_eq!(first, Some(crate::durable::Event::Commit), "accepted first");

    assert!(catch_up(&s.conn).unwrap());
    assert!(!behind(&s.conn) && matches(&s.conn));
    assert!(defines(&s.conn, "New"));
    assert!(!catch_up(&s.conn).unwrap(), "nothing more is owed");
    let level: i64 = s
        .conn
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .unwrap();
    assert_eq!(level, 2, "the next acceptance is synced");
}

/// A proposer that waits for the projection has it, and so has whoever
/// shares its batch.
#[test]
fn a_member_that_needs_the_projection_has_the_batch_projected() {
    let s = store();
    let at = s.checkout.path();
    let outcomes = land(
        &s.conn,
        vec![ahead(create(at, "one.txt")), create(at, "two.txt")],
    );
    let root = crate::store_root::store_root(&s.conn).unwrap();
    for landed in outcomes {
        assert_eq!(landed.unwrap().accepted.store_root, Some(root));
    }
    assert!(!behind(&s.conn));
}

/// A store whose projection was built under another root has none that could
/// follow, so the write waits for it.
#[test]
fn a_write_under_another_root_is_not_accepted_ahead() {
    let s = store();
    s.conn
        .execute(
            "UPDATE _meta SET value = '/elsewhere' WHERE key = 'source_root'",
            [],
        )
        .unwrap();
    let write = Proposed::write("top.go", Base::Any, b"package t\n".to_vec());
    let landed = one(land(
        &s.conn,
        vec![ahead(proposal(s.checkout.path(), vec![write]))],
    ));
    assert!(landed.accepted.store_root.is_some());
    assert!(!behind(&s.conn) && matches(&s.conn));
}

/// W3a: whoever asks after the answer sees the write, whichever way they
/// ask; and what reads the manifest alone does not wait.
#[test]
fn a_query_after_the_answer_sees_the_write() {
    let d = daemon();
    d.accept();
    let raw = d.live.reader_pool.get().unwrap();
    assert!(crate::tree::entry(&raw, "new.go").unwrap().is_some());
    assert!(behind(&raw) && !defines(&raw, "New"));
    drop(raw);
    d.live
        .projected(|conn| {
            assert!(!conn.is_autocommit(), "one snapshot");
            assert!(defines(conn, "New") && !behind(conn) && matches(conn));
            Ok(())
        })
        .unwrap();

    d.write("top.go", "package top\n\nfunc Newer() {}\n");
    let writer = d.live.projected_writer().unwrap();
    assert!(defines(&writer, "Newer") && !behind(&writer));
}

/// W3a: with the projection stalled, a query waits for it and a mount's read
/// does not. The projection is stalled by whoever holds the writer.
#[test]
fn a_query_waits_for_a_stalled_projection() {
    let d = daemon();
    d.accept();
    let held = d.live.writer.lock();
    let (answered, answer) = mpsc::channel();
    let live = Arc::clone(&d.live);
    let query = std::thread::spawn(move || {
        let seen = live.projected(|conn| Ok(defines(conn, "New")));
        answered.send(seen.unwrap()).unwrap();
    });
    assert_eq!(
        answer.recv_timeout(Duration::from_millis(300)),
        Err(mpsc::RecvTimeoutError::Timeout),
        "an answer now would be a stale one"
    );
    let raw = d.live.reader_pool.get().unwrap();
    assert!(crate::tree::entry(&raw, "new.go").unwrap().is_some());
    assert!(
        d.live.reader_pool.state().idle_connections + 1 == d.live.reader_pool.max_size(),
        "a query that waits for the writer holds no reader"
    );
    drop((raw, held));
    assert_eq!(answer.recv_timeout(Duration::from_secs(60)), Ok(true));
    query.join().unwrap();
}

/// A reader's snapshot ends with it, however it ends.
#[test]
fn a_reader_returns_without_a_transaction() {
    let d = daemon();
    let one = Duration::from_secs(5);
    let failed: Result<()> = d.live.projected_within(one, |_| anyhow::bail!("no"));
    assert_eq!(failed.unwrap_err().to_string(), "no");
    d.live
        .projected(|conn| Ok(conn.execute_batch("COMMIT")?))
        .unwrap();
    let live = Arc::clone(&d.live);
    let panicked = std::thread::spawn(move || {
        let _ = live.projected(|_| -> Result<()> { panic!("while it reads") });
    });
    assert!(panicked.join().is_err());
    let pool = &d.live.reader_pool;
    let all: Vec<_> = (0..pool.max_size()).map(|_| pool.get().unwrap()).collect();
    assert!(all.iter().all(|conn| conn.is_autocommit()));
}

/// W3b: a daemon killed between acceptance and projection loses nothing: the
/// next one has the bytes, and projects them before it publishes or answers.
#[test]
fn a_write_accepted_before_a_crash_is_projected_after_it() {
    let d = daemon();
    d.accept();
    d.live
        .propose(ahead(proposal(
            d.checkout.path(),
            vec![Proposed::delete("a/two.go", Base::Any)],
        )))
        .unwrap();
    // What a kill leaves: the files as they are, with the WAL not folded in.
    let left = TempDir::new().unwrap();
    let ctrl = left.path().join("d.ctrl");
    let at = live_db_path_for(&ctrl);
    let from = live_db_path_for(&d.ctrl);
    for tail in ["", "-wal"] {
        let file = |db: &Path| PathBuf::from(format!("{}{tail}", db.display()));
        std::fs::copy(file(&from), file(&at)).unwrap();
    }
    {
        let conn = Connection::open(&at).unwrap();
        assert!(behind(&conn) && !defines(&conn, "New"));
        assert!(crate::tree::entry(&conn, "new.go").unwrap().is_some());
        let mut conn = conn;
        let refused = snapshot_to_arena(&mut conn, &d.ctrl).unwrap_err();
        assert!(refused.to_string().contains("behind"), "{refused:#}");
    }
    // A daemon that has no directory to read serves the store all the same.
    let conn = crate::cmd_daemon::init_living_db(&ctrl, &at, None, None, false).unwrap();
    assert!(!behind(&conn) && matches(&conn));
    assert!(defines(&conn, "New") && !defines(&conn, "Two"));
}

/// W3c: every published image is one state, whatever is accepted while it is
/// made, and the writes in it are published once.
#[test]
fn every_published_image_matches_its_manifest() {
    let d = daemon();
    let mut last = 0;
    publish_if_dirty(&d.live, &d.ctrl, &mut last).unwrap();
    d.accept();
    assert!(publish_if_dirty(&d.live, &d.ctrl, &mut last).unwrap());
    d.published(|conn| assert!(defines(conn, "New") && !behind(conn) && matches(conn)));
    assert!(
        !publish_if_dirty(&d.live, &d.ctrl, &mut last).unwrap(),
        "catching up is not a change of its own"
    );

    std::thread::scope(|threads| {
        let writer = threads.spawn(|| {
            for i in 0..40 {
                let text = format!("package top\n\nfunc Top{i}() {{}}\n");
                d.write(["top.go", "a/one.go", "a/two.go"][i % 3], &text);
            }
        });
        let mut images = 0;
        while !writer.is_finished() || images == 0 {
            publish_living_db(&d.live, &d.ctrl).unwrap();
            d.published(|conn| assert!(!behind(conn) && matches(conn)));
            images += 1;
        }
    });
    publish_living_db(&d.live, &d.ctrl).unwrap();
    d.published(|conn| assert!(defines(conn, "Top39") && matches(conn)));
}

/// A pass for something else takes in what is owed: what it stamps is what
/// the store holds.
#[test]
fn any_pass_takes_in_what_is_owed() {
    for scope in [Some(["b/note.go".to_string()]), None] {
        let s = store();
        let at = s.checkout.path();
        let writes = vec![
            Proposed::create("new.go", b"package n\n\nfunc New() {}\n".to_vec()),
            Proposed::delete("a/two.go", Base::Any),
        ];
        one(land(&s.conn, vec![ahead(proposal(at, writes))]));
        std::fs::write(at.join("b/note.go"), "package b\n\nfunc Note() {}\n").unwrap();
        let scope = scope.as_ref().map(|s| &s[..]);
        let reconciled = crate::checkout::reconcile(&s.conn, at, None, scope).unwrap();
        assert_eq!(reconciled.problems(), None);
        assert!(reconciled.parse.is_some(), "the edit on disk was read");
        assert!(!behind(&s.conn) && matches(&s.conn));
        assert!(defines(&s.conn, "Note") && defines(&s.conn, "New"));
        assert!(!defines(&s.conn, "Two"));
    }
}

/// The pass's own word on a path is the newer one.
#[test]
fn a_pass_overrules_what_is_owed_at_its_own_paths() {
    let s = store();
    let at = s.checkout.path();
    let go = |name: &str| format!("package n\n\nfunc {name}() {{}}\n").into_bytes();
    let write = |path: &str, name: &str| Proposed::write(path, Base::Any, go(name));
    let first = vec![
        write("top.go", "Old"),
        Proposed::create("gone.go", go("Gone")),
        Proposed::delete("a/two.go", Base::Any),
        Proposed::create("kept.go", go("Kept")),
    ];
    one(land(&s.conn, vec![ahead(proposal(at, first))]));
    let then = vec![
        write("top.go", "Now"),
        Proposed::delete("gone.go", Base::Any),
        Proposed::create("a/two.go", go("Again")),
    ];
    one(land(&s.conn, vec![proposal(at, then)]));
    assert!(!behind(&s.conn) && matches(&s.conn));
    for (token, there) in [
        ("Old", false),
        ("Now", true),
        ("Gone", false),
        ("Two", false),
        ("Again", true),
        ("Kept", true),
    ] {
        assert_eq!(defines(&s.conn, token), there, "{token}");
    }
}

/// A file that is edited and put back before anyone reads the projection
/// looks unchanged, and has what it had.
#[test]
fn a_file_put_back_while_behind_keeps_its_diagnostic() {
    let half = "a/half.go";
    for whole in [false, true] {
        let s = store();
        let at = s.checkout.path();
        let held = std::fs::read(at.join(half)).unwrap();
        let before = crate::tree::diagnostic(&s.conn, half).unwrap();
        assert!(before.is_some());
        for bytes in [b"package a\n".to_vec(), held] {
            let write = vec![Proposed::write(half, Base::Any, bytes)];
            one(land(&s.conn, vec![ahead(proposal(at, write))]));
        }
        if whole {
            crate::cmd_parse::parse_into_conn(&s.conn, at, None, None).unwrap();
        } else {
            catch_up(&s.conn).unwrap();
        }
        assert!(!behind(&s.conn));
        assert_eq!(crate::tree::diagnostic(&s.conn, half).unwrap(), before);
    }
}

/// The bytes are the store's, so a source directory that is gone keeps no
/// accepted write from its projection.
#[test]
fn the_projection_needs_no_directory() {
    let s = store();
    let write = Proposed::create("new.go", b"package n\n\nfunc New() {}\n".to_vec());
    one(land(
        &s.conn,
        vec![ahead(proposal(s.checkout.path(), vec![write]))],
    ));
    std::fs::remove_dir_all(s.checkout.path()).unwrap();
    catch_up(&s.conn).unwrap();
    assert!(defines(&s.conn, "New") && matches(&s.conn));
}

/// A pass that has to read a directory still says that there is none.
#[test]
fn a_pass_that_reads_a_missing_directory_says_so() {
    let s = store();
    std::fs::remove_dir_all(s.checkout.path()).unwrap();
    for scope in [None, Some(&["top.go".to_string()][..])] {
        let refused = crate::cmd_parse::parse_into_conn(&s.conn, s.checkout.path(), None, scope);
        let refused = format!("{:#}", refused.expect_err("a refusal"));
        assert!(refused.contains("is not a directory"), "{refused}");
    }
}

/// Offline, a store that stopped between accepting and projecting is told
/// from one whose head is not its own.
#[test]
fn verify_head_says_that_a_store_is_behind() {
    use crate::store_root::{Verification, verify};
    let d = daemon();
    let db = live_db_path_for(&d.ctrl);
    d.write("top.go", "package top\n");
    drop(d.live.projected_writer().unwrap());
    assert!(matches!(verify(&db).unwrap(), Verification::Valid { .. }));
    d.accept();
    assert!(matches!(verify(&db).unwrap(), Verification::Behind { .. }));
    let told = crate::store_root::cmd_verify_head(&db).unwrap_err();
    assert!(told.to_string().contains("start the daemon"), "{told:#}");
    drop(d.live.projected_writer().unwrap());
    assert!(matches!(verify(&db).unwrap(), Verification::Valid { .. }));
}

/// A shutdown does not wait for whoever holds the writer: the next daemon
/// projects what this one accepted.
#[test]
fn a_bounded_read_does_not_wait_for_a_busy_writer() {
    let d = daemon();
    let soon = Duration::from_millis(50);
    d.accept();
    let held = d.live.writer.lock();
    let late = d.live.projected_within(soon, |_| Ok(())).unwrap_err();
    assert!(late.to_string().contains("behind"), "{late:#}");
    drop(held);
    d.live.projected_within(soon, |_| Ok(())).unwrap();
}

/// A store that cannot be read is not one that owes nothing, or has no
/// checkout index.
#[test]
fn a_store_that_cannot_be_asked_says_so() {
    let dir = TempDir::new().unwrap();
    let at = dir.path().join("s.db");
    let holder = Connection::open(&at).unwrap();
    holder.execute_batch("CREATE TABLE t (x)").unwrap();
    let conn = Connection::open(&at).unwrap();
    conn.busy_timeout(Duration::ZERO).unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    is_behind(&conn).unwrap_err();
    crate::checkout::has_index(&conn).unwrap_err();
    holder.execute_batch("COMMIT").unwrap();
    assert!(!is_behind(&conn).unwrap());
    assert!(!crate::checkout::has_index(&conn).unwrap());
}

/// The paths owed are read as the store holds them.
#[test]
fn what_is_owed_is_what_the_store_holds() {
    let s = store();
    assert_eq!(owed(&s.conn).unwrap(), None, "a store that never owed");
    let at = s.checkout.path();
    let land_ahead = |writes| one(land(&s.conn, vec![ahead(proposal(at, writes))]));
    land_ahead(vec![
        Proposed::create("new.go", b"package n\n".to_vec()),
        Proposed::delete("top.go", Base::Any),
        Proposed::delete("b/note.txt", Base::Any),
    ]);
    land_ahead(vec![Proposed::mkdir("top.go")]);
    let expected = Owed {
        files: [("new.go".to_string(), b"package n\n".to_vec())].into(),
        gone: ["b/note.txt", "top.go"].map(String::from).into(),
        dirs: ["top.go".to_string()].into(),
    };
    assert_eq!(owed(&s.conn).unwrap(), Some(expected));
    catch_up(&s.conn).unwrap();
    assert_eq!(owed(&s.conn).unwrap(), None);
    assert!(matches(&s.conn));
}

/// The projection holds what the store does, and nothing else.
fn assert_projected(conn: &Connection) {
    assert!(!behind(conn) && matches(conn));
    assert_eq!(projection(conn), projected_cold(conn));
}

/// A pass that the store's side of a conflict is kept from, because what it
/// reads is the directory above, projects that side all the same.
#[test]
fn a_write_into_a_directory_that_is_gone_is_projected() {
    for (executable, delete) in [(false, false), (true, false), (false, true)] {
        let s = store();
        let at = s.checkout.path();
        std::fs::remove_dir_all(at.join("a")).unwrap();
        let write = if delete {
            Proposed::delete("a/one.go", Base::Any)
        } else {
            let mode = match executable {
                true => crate::tree::Mode::Executable,
                false => crate::tree::Mode::Regular,
            };
            let text = b"package a\n\nfunc Kept( {}\n".to_vec();
            Proposed::write_mode("a/one.go", Base::Any, text, mode)
        };
        one(land(&s.conn, vec![ahead(proposal(at, vec![write]))]));
        let held = crate::tree::entry(&s.conn, "a/one.go").unwrap();
        assert_eq!(held.is_none(), delete);
        catch_up(&s.conn).unwrap();
        assert_projected(&s.conn);
        assert_eq!(crate::tree::entry(&s.conn, "a/one.go").unwrap(), held);
        assert_eq!(
            crate::tree::diagnostic(&s.conn, "a/one.go")
                .unwrap()
                .is_none(),
            delete
        );
        assert!(!defines(&s.conn, "Two"), "its neighbour went");
        // And so it stays, whoever looks at the directory again.
        crate::checkout::reconcile(&s.conn, at, None, None).unwrap();
        assert_projected(&s.conn);
        assert_eq!(crate::tree::entry(&s.conn, "a/one.go").unwrap(), held);
    }
}

/// A pass that makes a directory where a file was owed takes the file out.
#[test]
fn a_directory_made_where_a_file_was_removed_leaves_nothing_of_it() {
    let s = store();
    let at = s.checkout.path();
    let land_one = |write, is_ahead| {
        let proposal = proposal(at, vec![write]);
        one(land(
            &s.conn,
            vec![Proposal {
                ahead: is_ahead,
                ..proposal
            }],
        ))
    };
    land_one(Proposed::delete("top.go", Base::Any), true);
    land_one(Proposed::mkdir("top.go"), false);
    assert_projected(&s.conn);
}

/// The head is durable before the projection it was written after, so a power
/// loss can keep the head and lose the projection: the roots agree, and the
/// store is behind all the same.
#[test]
fn a_store_that_lost_its_projection_is_behind_its_own_head() {
    use crate::store_root::{Verification, verify};
    let d = daemon();
    let db = live_db_path_for(&d.ctrl);
    d.accept();
    d.live
        .writer
        .lock()
        .execute_batch("CREATE TABLE owed AS SELECT * FROM _projection_behind")
        .unwrap();
    d.live.projected(|_| Ok(())).unwrap();
    d.live
        .writer
        .lock()
        .execute_batch("INSERT INTO _projection_behind SELECT * FROM owed")
        .unwrap();
    let Verification::Behind {
        stamped,
        recomputed,
    } = verify(&db).unwrap()
    else {
        panic!("a store that is behind")
    };
    assert_eq!(stamped, recomputed);
}

/// What a daemon that was killed left can be rebuilt from as it is.
#[test]
fn a_store_that_is_behind_can_be_rebuilt_from() {
    let s = store();
    let write = Proposed::create("new.go", b"package n\n\nfunc New() {}\n".to_vec());
    one(land(
        &s.conn,
        vec![ahead(proposal(s.checkout.path(), vec![write]))],
    ));
    let rebuilt = projected_cold(&s.conn);
    assert!(behind(&s.conn), "it is only read");
    catch_up(&s.conn).unwrap();
    assert_eq!(projection(&s.conn), rebuilt);
}

/// A reader that waits for the writer holds up no task of the runtime it runs
/// on, one of which the writer's holder may be waiting for.
#[test]
fn readers_that_wait_leave_the_runtime_running() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let d = daemon();
    d.accept();
    let held = d.live.writer.lock();
    let (begins, begun) = mpsc::channel();
    let readers: Vec<_> = (0..4)
        .map(|i| {
            let (live, begins) = (Arc::clone(&d.live), begins.clone());
            runtime.spawn(async move {
                begins.send(()).unwrap();
                match i % 2 {
                    0 => live.projected(|conn| Ok(defines(conn, "New"))).unwrap(),
                    _ => defines(&live.projected_writer().unwrap(), "New"),
                }
            })
        })
        .collect();
    // Two workers: the third and the fourth begin only where the first two
    // gave theirs away, and another task after them.
    let mut ran = Vec::new();
    for _ in 0..4 {
        ran.push(begun.recv_timeout(Duration::from_secs(20)));
    }
    runtime.spawn(async move { begins.send(()).unwrap() });
    ran.push(begun.recv_timeout(Duration::from_secs(20)));
    drop(held);
    assert_eq!(ran, [Ok(()); 5], "every worker was parked");
    for reader in readers {
        assert!(runtime.block_on(reader).unwrap());
    }
}

/// Something done to the source directory by hand.
#[derive(Clone, Copy, Debug)]
enum Edit {
    None,
    Remove(&'static str),
    Write(&'static str, &'static str),
}

fn edit() -> impl Strategy<Value = Edit> {
    prop::sample::select(vec![
        Edit::None,
        Edit::None,
        Edit::None,
        Edit::Remove("a"),
        Edit::Remove("b/c"),
        Edit::Remove("top.go"),
        Edit::Write("a", "a file now\n"),
        Edit::Write("a/one.go", "package a\n\nfunc Hand( {\n"),
        Edit::Write("a/hand.go", "package a\n\nfunc Made() {}\n"),
    ])
}

fn make(s: &Store, edit: Edit) {
    let (Edit::Remove(path) | Edit::Write(path, _)) = edit else {
        return;
    };
    let at = s.checkout.path().join(path);
    match std::fs::symlink_metadata(&at) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&at).unwrap(),
        Ok(_) => std::fs::remove_file(&at).unwrap(),
        Err(_) => {}
    }
    if let Edit::Write(_, text) = edit
        && at.parent().unwrap().is_dir()
    {
        std::fs::write(&at, text).unwrap();
    }
}

#[derive(Clone, Copy, Debug)]
enum Then {
    /// The next proposal lands with the projection still behind.
    Go,
    /// Someone reads the projection.
    CatchUp,
    /// The proposer waits for it.
    Wait,
    /// The daemon restarts over its directory.
    Reconcile,
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Accepting first changes when the projection is built and nothing else:
    /// each proposer is told the same, and the store and the checkout end as
    /// they do when every proposal waits for it, whatever is done to the
    /// source directory meanwhile; and that is what a cold parse of the store
    /// makes.
    #[test]
    fn accepting_first_ends_where_waiting_does(
        steps in prop::collection::vec(
            (
                edit(),
                prop::collection::vec(step(), 1..3),
                prop::sample::select(
                    vec![Then::Go, Then::Go, Then::Go, Then::CatchUp, Then::Wait, Then::Reconcile],
                ),
            ),
            1..10,
        )
    ) {
        let (waits, goes) = (store(), store());
        for (edit, writes, then) in &steps {
            make(&waits, *edit);
            make(&goes, *edit);
            let land = |s: &Store, ahead: bool| {
                let writes = writes.iter().map(write_of).collect();
                let proposal = Proposal { ahead, ..proposal(s.checkout.path(), writes) };
                told(s, &land(&s.conn, vec![proposal]).pop().unwrap())
            };
            let waited = land(&waits, false);
            prop_assert_eq!(waited, land(&goes, !matches!(then, Then::Wait)), "{:?}", writes);
            match then {
                Then::Go | Then::Wait => {}
                Then::CatchUp => {
                    catch_up(&goes.conn).unwrap();
                }
                Then::Reconcile => {
                    for s in [&waits, &goes] {
                        crate::checkout::reconcile(&s.conn, s.checkout.path(), None, None)
                            .unwrap();
                    }
                }
            }
        }
        catch_up(&goes.conn).unwrap();
        prop_assert!(!behind(&goes.conn) && matches(&goes.conn));
        prop_assert_eq!(contents(&waits), contents(&goes));
        prop_assert_eq!(projection(&goes.conn), projected_cold(&goes.conn));
    }
}
