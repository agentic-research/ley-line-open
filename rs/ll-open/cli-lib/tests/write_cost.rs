//! ADR-0050 W1a: what a write reads does not depend on how large the store
//! is. Counted, not timed: SQLite calls the progress handler from its loops,
//! so the number of calls is the number of rows and seeks a statement took,
//! and it is the same on every machine. A bare `count(*)` of a whole table is
//! one step to it: `benches/write_path.rs` is what shows one.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use leyline_cli_lib::source_write::batch::{self, Checkout, Proposal};
use leyline_cli_lib::source_write::{self, Base, Grant, Proposed};
use leyline_cli_lib::tree::Mode;
use leyline_cli_lib::{behind, checkout, cmd_parse, tree};
use rusqlite::Connection;

/// A file whose references are shared with every other file, defined in one
/// of them (`F0`) and in none (`Println`), so each table the projection keeps
/// grows with the store.
fn source(name: &str, n: usize) -> String {
    format!(
        "package p\n\nimport \"fmt\"\n\n// {name} says so.\nfunc {name}() int {{\n\t\
         fmt.Println(F0())\n\treturn {n}\n}}\n"
    )
}

/// `files` files, none of them beside or above the paths [`costs`] writes:
/// a directory's own length is part of what a write in it reads.
fn fill(root: &Path, files: usize) {
    for i in 0..files {
        let dir = root.join(format!("rest/d{}", i % 25));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("f{i}.go")), source(&format!("F{i}"), i)).unwrap();
    }
    let hot = root.join("hot/deep/er");
    std::fs::create_dir_all(&hot).unwrap();
    for name in ["Edited", "Moved", "Mode", "Removed"] {
        std::fs::write(hot.join(format!("{name}.go")), source(name, 0)).unwrap();
    }
    std::fs::create_dir_all(root.join("hot/only")).unwrap();
    std::fs::write(root.join("hot/only/Last.go"), source("Last", 0)).unwrap();
}

/// A store of `files` files checked out in the returned directory's `src`,
/// and the steps its connection has taken.
fn store(files: usize) -> (tempfile::TempDir, Connection, Arc<AtomicU64>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("src");
    fill(&root, files);
    let mut conn = Connection::open(dir.path().join("live.db")).unwrap();
    let steps = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&steps);
    conn.progress_handler(
        1,
        Some(move || {
            seen.fetch_add(1, Ordering::Relaxed);
            false
        }),
    )
    .unwrap();
    let conn = conn;
    let _: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
        .unwrap();
    cmd_parse::parse_into_conn(&conn, &root, None, None).unwrap();
    checkout::reconcile(&conn, &root, None, None).unwrap();
    (dir, conn, steps)
}

/// Each write's cost over a store of `files` files, with its checkout.
fn costs(files: usize) -> Vec<(&'static str, u64, u64)> {
    let (dir, conn, steps) = store(files);
    let root = dir.path().join("src");
    let blob = |path: &str| {
        let entry = tree::entry(&conn, path).unwrap().unwrap();
        Base::Blob(entry.blob().unwrap())
    };
    let run = |writes: Vec<Proposed>| {
        let mut paths: Vec<String> = writes.iter().map(|w| w.path.clone()).collect();
        for path in paths.clone() {
            paths.extend(tree::parents(&path).map(str::to_string));
        }
        steps.store(0, Ordering::Relaxed);
        let accepted = source_write::propose(&conn, &Grant::Whole, writes).unwrap();
        assert_eq!(accepted.post_commit_error, None);
        let proposed = steps.swap(0, Ordering::Relaxed);
        let done = checkout::reconcile(&conn, &root, None, Some(&paths)).unwrap();
        assert_eq!(done.problems(), None);
        let checked_out = steps.load(Ordering::Relaxed);
        assert_eq!(
            accepted.store_root.unwrap(),
            leyline_cli_lib::store_root::store_root(&conn).unwrap(),
            "the reply names the store's root"
        );
        (proposed, checked_out)
    };
    let text = |name: &str| source(name, 1).into_bytes();
    // The first write after a whole pass folds every directory once.
    run(vec![Proposed::create("hot/first.go", text("First"))]);

    let at = |name: &str| format!("hot/deep/er/{name}.go");
    let mut out = Vec::new();
    let mut cost = |what, writes| {
        let (proposed, checked_out) = run(writes);
        out.push((what, proposed, checked_out));
    };
    cost("create", vec![Proposed::create(at("New"), text("New"))]);
    cost(
        "edit",
        vec![Proposed::write(
            at("Edited"),
            blob(&at("Edited")),
            text("Edited"),
        )],
    );
    cost(
        "mode",
        vec![Proposed::write_mode(
            at("Mode"),
            blob(&at("Mode")),
            source("Mode", 0).into_bytes(),
            Mode::Executable,
        )],
    );
    cost(
        "rename",
        source_write::rename(&conn, &at("Moved"), &at("Name")).unwrap(),
    );
    cost(
        "delete",
        vec![Proposed::delete(at("Removed"), blob(&at("Removed")))],
    );
    cost(
        "delete the last file of a directory",
        vec![Proposed::delete(
            "hot/only/Last.go",
            blob("hot/only/Last.go"),
        )],
    );
    cost("rmdir", vec![Proposed::rmdir("hot/only")]);
    cost("mkdir", vec![Proposed::mkdir("hot/made")]);
    steps.store(0, Ordering::Relaxed);
    let moved = source_write::rename(&conn, "hot/deep", "hot/dug").unwrap();
    let planned = steps.load(Ordering::Relaxed);
    let (proposed, checked_out) = run(moved);
    out.push(("plan a directory rename", planned, 0));
    out.push(("rename a directory", proposed, checked_out));
    out
}

#[test]
fn a_write_costs_the_same_in_a_store_of_any_size() {
    let (few, many) = (50, 1000);
    // A pass iterates hash sets, which moves a few steps from run to run.
    // Reading one table through costs a step or more for each file added.
    let slack = (many - few) as u64 / 10;
    for ((what, small, small_out), (_, large, large_out)) in costs(few).into_iter().zip(costs(many))
    {
        println!("{what}: {small} + {small_out} steps, then {large} + {large_out}");
        assert!(small > 0, "{what}: nothing was counted");
        assert!(
            small.abs_diff(large) < slack,
            "{what}: the proposal took {small} steps with {few} files and {large} with {many}"
        );
        assert!(
            small_out.abs_diff(large_out) < slack,
            "{what}: the checkout took {small_out} steps with {few} files and {large_out} with {many}"
        );
    }
}

/// ADR-0050 W3: what a mount's write waits for does not grow with the store
/// either, and leaves out most of what the projection costs.
#[test]
fn an_accepted_write_costs_the_same_in_a_store_of_any_size_and_less_than_its_projection() {
    let cost = |files: usize| {
        let (dir, conn, steps) = store(files);
        let run = |path: &str, writes: Vec<Proposed>| {
            let proposal = Proposal {
                grant: Grant::Whole,
                writes,
                precheck: None,
                checkout: Some(Checkout {
                    dir: dir.path().join("src"),
                    lang_filter: None,
                }),
                scope: vec![path.to_string()],
                ahead: true,
            };
            steps.store(0, Ordering::Relaxed);
            let landed = batch::land(&conn, vec![proposal]).pop().unwrap().unwrap();
            assert_eq!(landed.checkout, Ok(None));
            let accepted = steps.swap(0, Ordering::Relaxed);
            assert!(behind::catch_up(&conn).unwrap());
            (accepted, steps.swap(0, Ordering::Relaxed))
        };
        let new = "hot/deep/er/New.go";
        // The first write after a whole pass folds every directory once.
        run(
            "hot/first.go",
            vec![Proposed::create(
                "hot/first.go",
                source("First", 1).into_bytes(),
            )],
        );
        [
            (
                "create",
                run(
                    new,
                    vec![Proposed::create(new, source("New", 1).into_bytes())],
                ),
            ),
            (
                "edit",
                run(
                    new,
                    vec![Proposed::write(
                        new,
                        Base::Any,
                        source("New", 2).into_bytes(),
                    )],
                ),
            ),
            ("delete", run(new, vec![Proposed::delete(new, Base::Any)])),
        ]
    };
    let (few, many) = (50, 1000);
    let slack = (many - few) as u64 / 10;
    for ((what, small), (_, large)) in cost(few).into_iter().zip(cost(many)) {
        println!("{what}: {small:?} steps, then {large:?} (accepted, projected)");
        assert!(small.0.abs_diff(large.0) < slack, "{what}: accepting grew");
        assert!(small.1.abs_diff(large.1) < slack, "{what}: projecting grew");
        assert!(
            large.0 * 2 < large.1,
            "{what}: accepting took {} steps of {}",
            large.0,
            large.0 + large.1
        );
    }
}

/// ADR-0050 W2c: a writer nobody waits with makes the passes it always made.
#[test]
fn a_batch_of_one_costs_what_the_proposal_does() {
    let write = || {
        vec![Proposed::create(
            "hot/New.go",
            source("New", 1).into_bytes(),
        )]
    };
    let scope = ["hot/New.go".to_string()];

    let (dir, conn, steps) = store(50);
    steps.store(0, Ordering::Relaxed);
    let root = dir.path().join("src");
    let fold = checkout::alias::Fold::of(&root).unwrap();
    checkout::refuse_aliases(&conn, &root, fold, &write()).unwrap();
    source_write::propose(&conn, &Grant::Whole, write()).unwrap();
    checkout::reconcile(&conn, &root, None, Some(&scope)).unwrap();
    let alone = steps.load(Ordering::Relaxed);

    let (dir, conn, steps) = store(50);
    steps.store(0, Ordering::Relaxed);
    let proposal = Proposal {
        grant: Grant::Whole,
        writes: write(),
        precheck: None,
        checkout: Some(Checkout {
            dir: dir.path().join("src"),
            lang_filter: None,
        }),
        scope: scope.to_vec(),
        ahead: false,
    };
    let landed = batch::land(&conn, vec![proposal]).pop().unwrap().unwrap();
    assert_eq!(landed.checkout, Ok(None));
    let batched = steps.load(Ordering::Relaxed);
    println!("a create and its checkout: {alone} steps, {batched} as a batch of one");
    // A pass iterates hash sets, which moves a few steps from run to run.
    assert!(alone > 1_000 && alone.abs_diff(batched) < 50);
}
