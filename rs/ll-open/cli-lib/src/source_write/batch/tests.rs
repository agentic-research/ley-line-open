use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use leyline_core::{ContentAddressed, Hash};
use proptest::prelude::*;
use tempfile::TempDir;

use super::*;
use crate::source_write::{Base, Refusal};

/// A store, its writer, and the directory it is checked out in.
pub(crate) struct Store {
    pub conn: Connection,
    pub checkout: TempDir,
    _db: TempDir,
}

const START: [(&str, &str); 5] = [
    ("a/half.go", "package a\n\nfunc Half( {\n"),
    ("a/one.go", "package a\n\nfunc One() { Two() }\n"),
    ("a/two.go", "package a\n\nfunc Two() {}\n"),
    ("b/note.txt", "first\nsecond\nthird\n"),
    ("top.go", "package top\n\nfunc Top() { One() }\n"),
];

pub(crate) fn store() -> Store {
    let checkout = TempDir::new().unwrap();
    for (path, text) in START {
        let at = checkout.path().join(path);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
    }
    let db = TempDir::new().unwrap();
    let conn = Connection::open(db.path().join("live.db")).unwrap();
    crate::cmd_parse::parse_into_conn(&conn, checkout.path(), None, None).unwrap();
    crate::checkout::reconcile(&conn, checkout.path(), None, None).unwrap();
    Store {
        conn,
        checkout,
        _db: db,
    }
}

/// Checked out as a mount asks: each path and the directories it is in.
pub(crate) fn proposal(checkout: &Path, writes: Vec<Proposed>) -> Proposal {
    let mut scope: Vec<String> = writes.iter().map(|w| w.path.clone()).collect();
    let above: BTreeSet<String> = scope
        .iter()
        .flat_map(|p| crate::tree::parents(p).map(String::from))
        .collect();
    scope.extend(above);
    Proposal {
        grant: Grant::Whole,
        scope,
        writes,
        precheck: None,
        checkout: Some(Checkout {
            dir: checkout.to_path_buf(),
            lang_filter: None,
        }),
        ahead: false,
    }
}

pub(crate) fn create(checkout: &Path, path: &str) -> Proposal {
    proposal(
        checkout,
        vec![Proposed::create(path, format!("{path}\n").into_bytes())],
    )
}

/// What the proposer is told, but for where `s` is checked out and the state
/// it landed in: a batch has one, and members run alone have one each.
pub(crate) fn told(s: &Store, outcome: &Result<Landed>) -> String {
    let told = match outcome {
        Ok(Landed { accepted, checkout }) => {
            let a = accepted;
            let (blobs, removed, merged) = (&a.blobs, &a.removed, &a.merged);
            let (mkdirs, rmdirs, post) = (&a.mkdirs, &a.rmdirs, &a.post_commit_error);
            format!("{blobs:?} {removed:?} {merged:?} {mkdirs:?} {rmdirs:?} {post:?} {checkout:?}")
        }
        Err(e) => format!("{:?}", e.downcast_ref::<Refusal>().expect("a refusal")),
    };
    told.replace(s.checkout.path().to_str().unwrap(), "CHECKOUT")
}

fn rows(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(sql).unwrap();
    let columns = stmt.column_count();
    stmt.query_map([], |r| {
        (0..columns)
            .map(|i| Ok(format!("{:?}", r.get::<_, rusqlite::types::Value>(i)?)))
            .collect::<rusqlite::Result<Vec<_>>>()
    })
    .unwrap()
    .map(|r| r.unwrap().join(" "))
    .collect()
}

/// Everything a reader can tell two projections apart by, with each row named
/// by its file and ordinal: the row ids are the arena's own.
pub(crate) fn projection(conn: &Connection) -> Vec<Vec<String>> {
    let mask = leyline_schema::NID_ORDINAL_MASK;
    let mut all: Vec<Vec<String>> = [
        "SELECT path, mode, blob_hash FROM _tree ORDER BY path".to_owned(),
        "SELECT path, blob_hash, projected, message FROM _parse_diagnostics ORDER BY path"
            .to_owned(),
        "SELECT value FROM _meta WHERE key IN ('unbound_facts', 'derived_from') ORDER BY key"
            .to_owned(),
        "SELECT id, content_hash FROM _source ORDER BY id".to_owned(),
        "SELECT v.path FROM v_node_path v JOIN nodes n ON n.nid = v.nid WHERE n.nid < 0 \
         ORDER BY v.path"
            .to_owned(),
    ]
    .iter()
    .map(|sql| rows(conn, sql))
    .collect();
    for (table, columns) in [
        ("v_ast_hash", "start_byte, end_byte"),
        ("v_node_defs_hash", "token"),
        ("v_node_refs_hash", "token"),
    ] {
        all.push(rows(
            conn,
            &format!(
                "SELECT s.id, t.nid & {mask}, t.node_hash, {columns} FROM {table} t \
                   JOIN _source s ON s.file_id = t.nid >> 24 ORDER BY 1, 2, 3, 4"
            ),
        ));
    }
    all
}

/// The projection a cold parse of what the store holds would make.
pub(crate) fn projected_cold(conn: &Connection) -> Vec<Vec<String>> {
    let cold = Connection::open_in_memory().unwrap();
    crate::cmd_rebuild::rebuild(conn, &cold, &Grant::Whole).unwrap();
    projection(&cold)
}

/// [`projection`], and what the checkout holds and is recorded to hold.
pub(crate) fn contents(s: &Store) -> Vec<Vec<String>> {
    let mut all = projection(&s.conn);
    for sql in [
        "SELECT path, blob_hash, mode FROM _checkout_index ORDER BY path",
        "SELECT path FROM _checkout_conflict ORDER BY path",
    ] {
        all.push(rows(&s.conn, sql));
    }
    let mut disk = Vec::new();
    let walked = crate::walk::walk_tree(s.checkout.path()).unwrap();
    for file in &walked.files {
        let rel = file.strip_prefix(s.checkout.path()).unwrap();
        disk.push(format!("{rel:?} {:?}", std::fs::read(file).unwrap()));
    }
    for dir in &walked.dirs {
        disk.push(format!(
            "{:?}",
            dir.strip_prefix(s.checkout.path()).unwrap()
        ));
    }
    disk.sort();
    all.push(disk);
    all
}

/// Land `proposals` as a queue would with all of them waiting, answering the
/// outcomes in the order the proposals came and how many batches there were.
fn batched(s: &Store, proposals: Vec<Proposal>) -> (Vec<Result<Landed>>, usize) {
    let mut waiting: VecDeque<(u64, Proposal)> = (0..).zip(proposals).collect();
    let mut outcomes = BTreeMap::new();
    let mut batches = 0;
    while !waiting.is_empty() {
        let (tickets, batch): (Vec<_>, Vec<_>) = next_batch(&mut waiting).into_iter().unzip();
        assert!(!batch.is_empty(), "a batch takes the first that waits");
        batches += 1;
        outcomes.extend(tickets.into_iter().zip(land(&s.conn, batch)));
    }
    (outcomes.into_values().collect(), batches)
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Read {
    Nothing,
    /// What the store held at the start.
    Start,
    Any,
}

#[derive(Clone, Debug)]
pub(crate) enum Step {
    Write(&'static str, u8, Read, bool),
    Delete(&'static str, Read),
    Mkdir(&'static str),
    Rmdir(&'static str),
}

const PATHS: [&str; 13] = [
    "a/half.go",
    "a/one.go",
    "a/two.go",
    "a/new.go",
    "A/other.go",
    "b/note.txt",
    "b/Note.txt",
    "b/c/deep.go",
    "b",
    "b/c",
    "top.go",
    "new",
    "new/file.txt",
];

pub(crate) fn step() -> impl Strategy<Value = Step> {
    let path = prop::sample::select(PATHS.to_vec());
    let read = prop::sample::select(vec![Read::Nothing, Read::Start, Read::Start, Read::Any]);
    prop_oneof![
        5 => (path.clone(), 0..5u8, read.clone(), any::<bool>())
            .prop_map(|(p, v, r, x)| Step::Write(p, v, r, x)),
        2 => (path.clone(), read).prop_map(|(p, r)| Step::Delete(p, r)),
        1 => path.clone().prop_map(Step::Mkdir),
        1 => path.prop_map(Step::Rmdir),
    ]
}

/// The proposal a step makes. Its bases are what the store held at the
/// start, so a later one is often stale, or merges.
pub(crate) fn write_of(step: &Step) -> Proposed {
    let held = |path: &str| {
        START
            .iter()
            .find(|(p, _)| *p == path)
            .map(|(_, text)| *text)
    };
    let base = |path: &str, read: Read| match (read, held(path)) {
        (Read::Any, _) => Base::Any,
        (Read::Nothing, _) | (Read::Start, None) => Base::Absent,
        (Read::Start, Some(text)) => Base::Blob(text.as_bytes().hash()),
    };
    match step {
        Step::Write(path, version, read, executable) => {
            let text = match (held(path), version) {
                // Edits of different lines, so that some of them merge.
                (Some(text), 0) => format!("{text}// at the end\n"),
                (Some(text), 1) => format!("// at the start\n{text}"),
                (Some(text), 2) => text.to_string(),
                (_, 3) => "package v3\n\nfunc V3( {\n".to_string(),
                (_, v) => format!("package v{v}\n\nfunc V{v}() {{ One() }}\n"),
            };
            let mode = if *executable {
                crate::tree::Mode::Executable
            } else {
                crate::tree::Mode::Regular
            };
            Proposed::write_mode(*path, base(path, *read), text.into_bytes(), mode)
        }
        Step::Delete(path, read) => Proposed::delete(*path, base(path, *read)),
        Step::Mkdir(path) => Proposed::mkdir(*path),
        Step::Rmdir(path) => Proposed::rmdir(*path),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// ADR-0050 W2a: whatever waits together, each proposer is told what it
    /// would have been told had the proposals run one at a time in the order
    /// they came, and the store and the checkout end the same.
    #[test]
    fn a_batch_is_its_members_run_in_order(
        steps in prop::collection::vec(prop::collection::vec(step(), 1..3), 1..10)
    ) {
        let (on_its_own, batch) = (store(), store());
        let on = |s: &Store| -> Vec<Proposal> {
            steps
                .iter()
                .map(|p| proposal(s.checkout.path(), p.iter().map(write_of).collect()))
                .collect()
        };
        let one_at_a_time: Vec<_> = on(&on_its_own)
            .into_iter()
            .map(|p| land(&on_its_own.conn, vec![p]).pop().unwrap())
            .collect();
        let (outcomes, _) = batched(&batch, on(&batch));
        for ((alone, together), step) in one_at_a_time.iter().zip(&outcomes).zip(&steps) {
            prop_assert_eq!(told(&on_its_own, alone), told(&batch, together), "{:?}", step);
        }
        prop_assert_eq!(contents(&on_its_own), contents(&batch));
    }
}

/// ADR-0050 W2b, and one state: the good ones land together, at one root,
/// and the stale one between them is refused as it would be alone.
#[test]
fn a_refusal_is_the_members_own() {
    let s = store();
    let dir = s.checkout.path();
    let stale = Proposed::write(
        "top.go",
        Base::Blob(Hash::from_bytes([9; 32])),
        b"x".to_vec(),
    );
    let (outcomes, batches) = batched(
        &s,
        vec![
            create(dir, "one.txt"),
            proposal(dir, vec![stale]),
            create(dir, "two.txt"),
        ],
    );
    assert_eq!(batches, 1);
    let roots: Vec<_> = [&outcomes[0], &outcomes[2]]
        .map(|o| o.as_ref().unwrap().accepted.store_root.unwrap())
        .to_vec();
    assert_eq!(roots[0], roots[1]);
    assert_eq!(roots[0], crate::store_root::store_root(&s.conn).unwrap());
    let refusal = outcomes[1].as_ref().unwrap_err().downcast_ref::<Refusal>();
    assert!(matches!(refusal, Some(Refusal::Stale(_))), "{refusal:?}");
}

/// A pass one member breaks rolls back, and the others land alone.
#[test]
fn a_member_that_breaks_the_pass_fails_alone() {
    let s = store();
    let dir = s.checkout.path();
    s.conn
        .execute_batch(
            "CREATE TEMP TRIGGER broken BEFORE INSERT ON main._tree WHEN NEW.path = 'bad.txt' \
             BEGIN SELECT RAISE(ABORT, 'the disk is on fire'); END",
        )
        .unwrap();
    let batch = ["one.txt", "bad.txt", "two.txt"].map(|p| create(dir, p));
    let outcomes = land(&s.conn, batch.into());
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    let why = format!("{:#}", outcomes[1].as_ref().unwrap_err());
    assert!(why.contains("the disk is on fire"), "{why}");
    let held = |p: &str| crate::tree::entry(&s.conn, p).unwrap().is_some();
    assert_eq!(
        ["one.txt", "bad.txt", "two.txt"].map(held),
        [true, false, true]
    );
    assert!(dir.join("two.txt").exists());
}

/// A member's own condition is decided with the proposal, reads the store
/// under the writer, and stops only its member, even when it panics.
#[test]
fn a_precheck_stops_its_own_member() {
    let s = store();
    let dir = s.checkout.path();
    let with = |path: &str, precheck: Precheck| Proposal {
        precheck: Some(precheck),
        ..create(dir, path)
    };
    let outcomes = land(
        &s.conn,
        vec![
            with(
                "one.txt",
                Box::new(|conn, writes| {
                    assert_eq!(writes[0].path, "one.txt");
                    assert!(crate::tree::entry(conn, "top.go")?.is_some());
                    Ok(())
                }),
            ),
            with("two.txt", Box::new(|_, _| anyhow::bail!("not now"))),
            with("three.txt", Box::new(|_, _| panic!("lost {}", "it"))),
            create(dir, "four.txt"),
        ],
    );
    let said: Vec<Option<String>> = outcomes
        .iter()
        .map(|o| o.as_ref().err().map(|e| format!("{e:#}")))
        .collect();
    assert_eq!(
        said,
        [
            None,
            Some("not now".to_owned()),
            Some("the proposal's pass panicked: lost it".to_owned()),
            None
        ]
    );
}

/// What the checkout could not be brought up to is told to the proposal it
/// concerns.
#[test]
fn a_checkout_problem_is_told_to_its_own_member() {
    let s = store();
    let dir = s.checkout.path();
    // An edit made in the directory and not yet taken up.
    std::fs::write(dir.join("top.go"), "package mine\n").unwrap();
    let theirs = Proposed::write("top.go", Base::Any, b"package theirs\n".to_vec());
    let outcomes = land(
        &s.conn,
        vec![create(dir, "one.txt"), proposal(dir, vec![theirs])],
    );
    let told: Vec<_> = outcomes
        .iter()
        .map(|o| o.as_ref().unwrap().checkout.clone().unwrap())
        .collect();
    assert_eq!(told[0], None);
    assert!(told[1].as_ref().unwrap().contains("'top.go' changed"));
    assert!(dir.join("one.txt").exists());
}

/// A checkout pass that fails for one member's paths is run again for each.
#[test]
fn a_checkout_that_fails_for_one_member_is_brought_up_for_the_others() {
    let s = store();
    let dir = s.checkout.path();
    s.conn
        .execute_batch(
            "CREATE TEMP TRIGGER broken BEFORE INSERT ON main._checkout_index \
             WHEN NEW.path LIKE 'bad.%' BEGIN SELECT RAISE(ABORT, 'no index'); END",
        )
        .unwrap();
    let batch = ["one.txt", "bad.txt", "two.txt"].map(|p| create(dir, p));
    let outcomes = land(&s.conn, batch.into());
    let checkouts: Vec<_> = outcomes.into_iter().map(|o| o.unwrap().checkout).collect();
    assert_eq!(checkouts[0], Ok(None));
    assert!(checkouts[1].as_ref().unwrap_err().contains("no index"));
    assert_eq!(checkouts[2], Ok(None));
    let alone = land(&s.conn, vec![create(dir, "bad.too")]);
    let checkout = &alone[0].as_ref().unwrap().checkout;
    assert!(checkout.as_ref().unwrap_err().contains("no index"));
}

/// Members of one tree with different checkouts each land in their own.
#[test]
fn a_member_with_another_checkout_does_not_share_the_pass() {
    let s = store();
    let dir = s.checkout.path();
    let stored = Proposal {
        checkout: None,
        ..create(dir, "stored.txt")
    };
    let outcomes = land(&s.conn, vec![create(dir, "both.txt"), stored]);
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    let on_disk = ["both.txt", "stored.txt"].map(|p| dir.join(p).exists());
    assert_eq!(on_disk, [true, false]);
    let held = |p: &str| crate::tree::entry(&s.conn, p).unwrap().is_some();
    assert!(held("both.txt") && held("stored.txt"));
}

/// A pass has one checkout and one tree root. From a member of another on,
/// each lands after it, as it would alone: a new file is recorded under the
/// root the pass before it left.
#[test]
fn members_after_one_of_another_root_land_as_they_would_alone() {
    let ended = [false, true].map(|together| {
        let s = store();
        let dir = s.checkout.path();
        // One file of the store was parsed under another root.
        let other = TempDir::new().unwrap();
        let root = other.path().canonicalize().unwrap();
        let elsewhere = root.join("top.go");
        std::fs::write(&elsewhere, "package top\n").unwrap();
        s.conn
            .execute(
                "UPDATE _source SET path = ?1 WHERE id = 'top.go'",
                [elsewhere.to_str().unwrap()],
            )
            .unwrap();
        let stored = |path| Proposal {
            checkout: None,
            ..create(dir, path)
        };
        let edit = Proposed::write("top.go", Base::Any, b"package moved\n".to_vec());
        let batch = vec![
            create(dir, "a/new.go"),
            create(dir, "one.txt"),
            Proposal {
                checkout: None,
                ..proposal(dir, vec![edit])
            },
            create(dir, "b/new.go"),
            stored("stored.txt"),
        ];
        let outcomes = if together {
            land(&s.conn, batch)
        } else {
            let one = |p| land(&s.conn, vec![p]).pop().unwrap();
            batch.into_iter().map(one).collect()
        };
        let roots: Vec<Hash> = outcomes
            .iter()
            .map(|o| o.as_ref().unwrap().accepted.store_root.unwrap())
            .collect();
        assert_eq!(roots[0] == roots[1], together, "the first two share a pass");
        let under = rows(&s.conn, "SELECT id, path FROM _source ORDER BY id")
            .iter()
            .map(|row| row.contains(root.to_str().unwrap()))
            .collect::<Vec<_>>();
        let on_disk =
            ["a/new.go", "one.txt", "b/new.go", "stored.txt"].map(|p| dir.join(p).exists());
        (under, on_disk, contents(&s))
    });
    assert!(ended[0].0.contains(&true) && ended[0].0.contains(&false));
    assert_eq!(ended[0], ended[1]);
}

/// A step that panics after the commit does not undo it: the members landed,
/// are told so with what went wrong, and none runs again.
#[test]
fn a_panic_after_the_commit_is_not_run_again() {
    let s = store();
    let dir = s.checkout.path();
    let batch = vec![
        proposal(dir, vec![Proposed::delete("top.go", Base::Any)]),
        proposal(dir, vec![Proposed::mkdir("made")]),
        create(dir, "one.txt"),
    ];
    crate::cmd_parse::PANIC_AFTER_COMMIT.set(true);
    for outcome in land(&s.conn, batch) {
        let Landed { accepted, checkout } = outcome.unwrap();
        let why = accepted.post_commit_error.unwrap();
        assert!(why.contains("the rows are committed"), "{why}");
        assert_eq!(checkout, Ok(None));
    }
    let on_disk = ["top.go", "made", "one.txt"].map(|p| dir.join(p).exists());
    assert_eq!(on_disk, [false, true, true]);
}

/// Which of `paths`, each proposed alone and in this order, the first batch
/// takes.
fn taken(paths: &[&str]) -> Vec<usize> {
    let mut waiting = (0..)
        .zip(paths.iter().map(|p| create(Path::new("/"), p)))
        .collect();
    let batch = next_batch(&mut waiting);
    let taken: Vec<usize> = batch.iter().map(|(t, _)| *t as usize).collect();
    let left: Vec<usize> = waiting.iter().map(|(t, _)| *t as usize).collect();
    let mut all = [taken.clone(), left.clone()].concat();
    all.sort_unstable();
    assert_eq!(all, (0..paths.len()).collect::<Vec<_>>(), "none is lost");
    assert!(left.is_sorted(), "those left keep their order");
    taken
}

#[test]
fn a_batch_holds_proposals_that_cannot_see_each_other() {
    for (paths, first) in [
        (&["a", "b", "a/x.txt", "c"][..], &[0, 1, 3][..]),
        // The same path; one above; one below.
        (&["a/x", "a/x"], &[0]),
        (&["a/x", "a"], &[0]),
        (&["a/b/x", "a"], &[0]),
        (&["a", "a/b/x"], &[0]),
        // Beside each other, under a directory neither names.
        (&["a/x", "a/y", "a/b/z"], &[0, 1, 2]),
        // Names one file system or another takes for one.
        (&["Read.me", "read.me"], &[0]),
        (&["Docs/x", "docs/y"], &[0]),
        (&["\u{e9}/x", "e\u{301}/y"], &[0]),
        (&["\u{c9}", "e\u{301}/y"], &[0]),
        (&["\u{17f}.txt", "s.txt"], &[0]),
        (
            &["\u{39f}\u{3a3}", "\u{3bf}\u{3c2}/x", "\u{3bf}\u{3c3}"],
            &[0],
        ),
        (&["Docs/x", "docs/y", "Docs/z", "docs/w", "x"], &[0, 4]),
        // One that waits holds its paths: a later one it overlaps waits too.
        (&["a", "a/x", "a/x/y", "b"], &[0, 3]),
        (&["a.txt", "a", "ab"], &[0, 1, 2]),
    ] {
        assert_eq!(taken(paths), first, "{paths:?}");
    }
}

/// A proposal that names several paths waits when any of them does, and
/// then holds them all; its own may be above one another.
#[test]
fn a_proposal_of_several_paths_is_taken_whole() {
    let of = |writes: Vec<Proposed>| proposal(Path::new("/"), writes);
    let new = |p: &str| Proposed::create(p, Vec::new());
    let mut waiting: VecDeque<_> = (0..)
        .zip([
            of(vec![Proposed::mkdir("d"), new("d/x")]),
            of(vec![new("free"), new("d/y")]),
            of(vec![new("free")]),
            of(vec![new("other")]),
        ])
        .collect();
    let mut batches = Vec::new();
    while !waiting.is_empty() {
        let batch: Vec<u64> = next_batch(&mut waiting).iter().map(|(t, _)| *t).collect();
        assert!(!batch.is_empty(), "a batch takes the first that waits");
        batches.push(batch);
    }
    assert_eq!(batches, [vec![0, 3], vec![1], vec![2]]);
}

/// A proposal made from bytes that an earlier one is about to store waits
/// for them, and merges as it would alone.
#[test]
fn a_base_that_is_still_waiting_is_waited_for() {
    let told_of = |together: bool| {
        let s = store();
        let dir = s.checkout.path();
        let base = "first\nsecond\nTHIRD\n";
        let edit = base.replace("first", "FIRST").into_bytes();
        let batch = vec![
            proposal(dir, vec![Proposed::create("base.txt", base.into())]),
            proposal(
                dir,
                vec![Proposed::write(
                    "b/note.txt",
                    Base::Blob(base.as_bytes().hash()),
                    edit,
                )],
            ),
            create(dir, "one.txt"),
        ];
        let (outcomes, batches) = if together {
            batched(&s, batch)
        } else {
            let one = |p| land(&s.conn, vec![p]).pop().unwrap();
            (batch.into_iter().map(one).collect(), 3)
        };
        assert_eq!(batches, if together { 2 } else { 3 });
        outcomes.iter().map(|o| told(&s, o)).collect::<Vec<_>>()
    };
    let alone = told_of(false);
    assert!(!alone[1].contains("Stale"), "its base was found: {alone:?}");
    assert_eq!(alone, told_of(true));
}

#[test]
fn a_batch_is_bounded_in_paths_and_bytes() {
    let sized = |sizes: &[(usize, usize)]| -> Vec<usize> {
        let mut n = 0;
        let mut waiting: VecDeque<(u64, Proposal)> = VecDeque::new();
        for (paths, bytes) in sizes {
            let writes = (0..*paths)
                .map(|i| {
                    n += 1;
                    Proposed::create(format!("{n}"), vec![0; if i == 0 { *bytes } else { 0 }])
                })
                .collect();
            waiting.push_back((n, proposal(Path::new("/"), writes)));
        }
        let mut batches = Vec::new();
        while !waiting.is_empty() {
            batches.push(next_batch(&mut waiting).len());
            assert_ne!(batches.last(), Some(&0), "it takes the first that waits");
        }
        batches
    };
    assert_eq!(sized(&[(MAX_PATHS - 1, 0), (1, 0), (1, 0)]), [2, 1]);
    assert_eq!(sized(&[(1, MAX_BYTES - 1), (1, 1), (1, 1)]), [2, 1]);
    // One that is over the bound alone still runs, alone.
    assert_eq!(
        sized(&[(1, 0), (MAX_PATHS + 1, 0), (1, MAX_BYTES + 1), (1, 0)]),
        [1, 1, 1, 1]
    );
}

/// The first proposal to a checkout that no reconcile has seen is accepted
/// like any other: the directory's older bytes are no edit to it.
#[test]
fn a_first_proposal_is_not_undone_by_its_checkout() {
    for ahead in [false, true] {
        let s = store();
        s.conn
            .execute_batch("DROP TABLE _checkout_index; DROP TABLE _checkout_conflict;")
            .unwrap();
        let text = b"package top\n\nfunc First() {}\n".to_vec();
        let write = Proposed::write("top.go", Base::Any, text.clone());
        let proposal = Proposal {
            ahead,
            ..proposal(s.checkout.path(), vec![write])
        };
        let landed = land(&s.conn, vec![proposal]).pop().unwrap().unwrap();
        assert_eq!(landed.checkout, Ok(None));
        assert_eq!(
            std::fs::read(s.checkout.path().join("top.go")).unwrap(),
            text
        );
        let held = crate::tree::entry(&s.conn, "top.go").unwrap().unwrap();
        assert_eq!(held.blob(), Some(landed.accepted.blobs["top.go"]));
    }
}

/// A store that is checked out nowhere keeps no record of a checkout: one
/// made now would say that a directory had held what the store does.
#[test]
fn a_landing_without_a_checkout_makes_no_index_of_one() {
    let s = store();
    s.conn
        .execute_batch("DROP TABLE _checkout_index; DROP TABLE _checkout_conflict;")
        .unwrap();
    let nowhere = Proposal {
        checkout: None,
        ..create(s.checkout.path(), "new.txt")
    };
    let landed = land(&s.conn, vec![nowhere]).pop().unwrap().unwrap();
    assert_eq!(landed.checkout, Ok(None));
    assert!(!crate::checkout::has_index(&s.conn).unwrap());
}

/// The queue: proposals that arrive while the writer is held land in one
/// pass when it is free, each on its own thread with its own outcome.
#[test]
fn proposals_that_wait_for_the_writer_land_together() {
    let s = store();
    let dir = s.checkout.path().to_path_buf();
    let writer = Arc::new(Mutex::new(s.conn));
    let queue = Arc::new(Queue::default());
    let held = writer.lock();
    let threads: Vec<_> = (0..8)
        .map(|i| {
            let (writer, queue, dir) = (writer.clone(), queue.clone(), dir.clone());
            std::thread::spawn(move || {
                let path = format!("{i}.txt");
                let landed = queue.submit(&writer, create(&dir, &path)).unwrap();
                assert!(landed.accepted.blobs.contains_key(&path));
                assert!(dir.join(&path).exists(), "checked out before the answer");
                landed.accepted.store_root.unwrap()
            })
        })
        .collect();
    queue.wait_for(8);
    drop(held);
    let roots: BTreeSet<Hash> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(roots.len(), 1, "one pass has one root");
    let conn = writer.lock();
    assert_eq!(
        roots.first().copied(),
        Some(crate::store_root::store_root(&conn).unwrap())
    );
    let state = queue.state.lock();
    assert!(!state.led && state.outcomes.is_empty());
}

/// Writers of one file merge into it however they meet: each edited its own
/// line of what all of them read, and every edit is in the file at the end.
#[test]
fn writers_of_one_file_all_land() {
    let s = store();
    let start: String = (0..9).map(|i| format!("line {i}\n")).collect();
    let shared = Proposed::create("shared.txt", start.clone().into_bytes());
    land(&s.conn, vec![proposal(s.checkout.path(), vec![shared])])
        .pop()
        .unwrap()
        .unwrap();
    let edited = |line: usize, text: &str| {
        text.replace(&format!("line {line}\n"), &format!("line {line}, edited\n"))
    };
    let writer = Mutex::new(s.conn);
    let queue = Queue::default();
    std::thread::scope(|threads| {
        let held = writer.lock();
        for line in [0, 2, 4, 6, 8] {
            let mine = edited(line, &start).into_bytes();
            let base = Base::Blob(start.as_bytes().hash());
            let write = Proposed::write("shared.txt", base, mine);
            let proposal = proposal(s.checkout.path(), vec![write]);
            let (queue, writer) = (&queue, &writer);
            threads.spawn(move || {
                let landed = queue.submit(writer, proposal).unwrap();
                assert_eq!(landed.checkout, Ok(None));
            });
        }
        queue.wait_for(5);
        drop(held);
    });
    let all = [0, 2, 4, 6, 8]
        .into_iter()
        .fold(start, |text, line| edited(line, &text));
    let on_disk = std::fs::read_to_string(s.checkout.path().join("shared.txt")).unwrap();
    assert_eq!(on_disk, all);
}

/// A leader whose turn ends without outcomes leaves nobody waiting.
#[test]
fn a_lost_leader_answers_the_proposals_it_took() {
    let queue = Queue::default();
    queue.state.lock().led = true;
    drop(Lead {
        queue: &queue,
        tickets: vec![3],
    });
    let mut state = queue.state.lock();
    assert!(!state.led);
    let lost = state.outcomes.remove(&3).unwrap().unwrap_err();
    assert!(lost.is::<Lost>());
    assert!(lost.to_string().contains("without its outcome"), "{lost}");
}
