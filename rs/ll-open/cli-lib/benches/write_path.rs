//! ADR-0050: what one write costs, by kind and by store size, and what the
//! same files cost as one proposal. Reproduces the ADR's tables.
//!
//! `cargo bench -p leyline-cli-lib --bench write_path [-- <files>...]`
//! (default 200, 5000 and 20000 files; `TMPDIR` picks the disk).
//!
//! It times the proposal and its checkout as the daemon runs them: a file
//! database in WAL mode with `synchronous=FULL`. It asserts nothing: the
//! gate is `tests/write_cost.rs`, which counts rather than times.

use std::path::Path;
use std::time::Instant;

use leyline_cli_lib::source_write::{self, Base, Grant, Proposed};
use leyline_cli_lib::{checkout, cmd_parse, tree};
use rusqlite::Connection;

const ROUNDS: usize = 15;
const DIRS: usize = 50;

fn source(i: usize, value: usize) -> Vec<u8> {
    format!(
        "package p\n\nimport \"fmt\"\n\nfunc F{i}(a int) int {{\n\tfmt.Println(a)\n\treturn a + {value}\n}}\n"
    )
    .into_bytes()
}

fn file(i: usize) -> String {
    format!("d{}/f{i}.go", i % DIRS)
}

fn median(mut ms: Vec<f64>) -> f64 {
    ms.sort_by(f64::total_cmp);
    ms[ms.len() / 2]
}

fn time<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let start = Instant::now();
    let out = f();
    (out, start.elapsed().as_secs_f64() * 1e3)
}

/// Propose `writes`, then check them out: the milliseconds each took.
fn land(conn: &Connection, root: &Path, writes: Vec<Proposed>) -> (f64, f64) {
    let mut paths: Vec<String> = writes.iter().map(|w| w.path.clone()).collect();
    for path in paths.clone() {
        paths.extend(tree::parents(&path).map(str::to_string));
    }
    let (_, propose) = time(|| source_write::propose(conn, &Grant::Whole, writes).unwrap());
    let (_, check_out) = time(|| checkout::reconcile(conn, root, None, Some(&paths)).unwrap());
    (propose, check_out)
}

fn main() {
    let mut sizes: Vec<usize> = std::env::args().filter_map(|a| a.parse().ok()).collect();
    if sizes.is_empty() {
        sizes = vec![200, 5_000, 20_000];
    }
    for files in sizes {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        for i in 0..files {
            let path = root.join(file(i));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source(i, 0)).unwrap();
        }
        let conn = Connection::open(dir.path().join("live.db")).unwrap();
        let _: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .unwrap();
        conn.pragma_update(None, "synchronous", "FULL").unwrap();
        cmd_parse::parse_into_conn(&conn, &root, None, None).unwrap();
        checkout::reconcile(&conn, &root, None, None).unwrap();

        let first = land(
            &conn,
            &root,
            vec![Proposed::create("d0/first.go", source(0, 9))],
        );
        println!(
            "WRITE {files} files, first after a whole pass: proposal {:.1} ms, checkout {:.1} ms",
            first.0, first.1
        );
        let base =
            |path: &str| Base::Blob(tree::entry(&conn, path).unwrap().unwrap().blob().unwrap());
        let kinds: [(&str, &dyn Fn(usize) -> Proposed); 4] = [
            ("create", &|k| {
                Proposed::create(file(files + k), source(k, 1))
            }),
            ("edit", &|k| {
                Proposed::write(file(k), base(&file(k)), source(k, 2))
            }),
            ("delete", &|k| {
                Proposed::delete(file(ROUNDS + k), base(&file(ROUNDS + k)))
            }),
            ("mkdir", &|k| Proposed::mkdir(format!("d1/new{k}"))),
        ];
        for (kind, write) in kinds {
            let (propose, check_out): (Vec<f64>, Vec<f64>) = (0..ROUNDS)
                .map(|k| land(&conn, &root, vec![write(k)]))
                .unzip();
            println!(
                "WRITE {files} files, {kind}: proposal {:.1} ms, checkout {:.1} ms",
                median(propose),
                median(check_out)
            );
        }

        let mut next = files + 1_000;
        for n in [8, 32, 128] {
            let mut create = || {
                next += 1;
                Proposed::create(file(next), source(next, 3))
            };
            let separate: f64 = (0..n)
                .map(|_| land(&conn, &root, vec![create()]))
                .map(|(p, c)| p + c)
                .sum();
            let (p, c) = land(&conn, &root, (0..n).map(|_| create()).collect());
            println!(
                "WRITE {files} files, {n} creates: separate {separate:.0} ms, together {:.0} ms",
                p + c
            );
        }
    }
}
