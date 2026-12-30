//! Requests that overlap (ADR-0050 W4): whatever is answered while a save
//! waits, both answers and everything after them are those of one of the two
//! asked before the other.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use super::open_flags::{O_RDONLY, O_RDWR};
use super::tests::{A, Fixture, Stop, fixture_copied, ino};
use super::*;

/// How long a request that overlaps a stopped one has to end by itself. One
/// that waits for the stopped one never does; one that is only slow is
/// tested less, not wrongly.
const OVERLAPS: Duration = Duration::from_millis(15);

/// A mount in the middle of its work: files made and not saved, and edits
/// of a file the store holds.
struct World {
    f: Fixture,
    /// The directory `pkg`, wherever it goes.
    pkg: u64,
    /// `new.go`, made here, and opened again before it was saved.
    new: u64,
    again: u64,
    /// `pkg/n.go`, made here.
    under: u64,
    /// `a.go`, edited at its head and at its tail by two writers.
    head: u64,
    tail: u64,
}

impl World {
    fn new() -> World {
        let f = fixture_copied();
        let written = |handle: u64, text: &str| {
            f.fs.write(handle, 0, text.as_bytes()).unwrap();
            handle
        };
        let made = |dir: u64, name: &[u8]| f.fs.create(dir, name, O_RDWR).unwrap().1;
        let opened = |path: &str| f.fs.open(ino(&f, path), O_RDWR).unwrap().handle;
        World {
            pkg: ino(&f, "pkg"),
            new: written(made(ROOT_INODE, b"new.go"), "package first\n"),
            again: written(opened("new.go"), "package again\n"),
            under: written(made(ino(&f, "pkg"), b"n.go"), "package pkg // n\n"),
            head: written(opened("a.go"), &format!("// head\n{A}")),
            tail: written(opened("a.go"), &format!("{A}\n\nfunc Tail() {{}}\n")),
            f,
        }
    }

    fn node(&self, path: &str) -> Result<u64, Errno> {
        path.split('/').try_fold(ROOT_INODE, |dir, name| {
            Ok(self.f.fs.lookup(dir, name.as_bytes())?.attr.inode)
        })
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), Errno> {
        let (from, to) = (from.as_bytes(), to.as_bytes());
        self.f.fs.rename(ROOT_INODE, from, ROOT_INODE, to, 0)
    }

    /// The bytes and size `path` has for whoever opens it now.
    fn read(&self, path: &str) -> Result<(String, u64), Errno> {
        let node = self.node(path)?;
        let size = self.f.fs.getattr(node, None)?.0.size;
        let handle = self.f.fs.open(node, O_RDONLY)?.handle;
        let bytes = self.f.fs.read(handle, 0, u32::MAX)?;
        self.f.fs.release(handle);
        Ok((String::from_utf8(bytes).unwrap(), size))
    }

    fn names(&self, dir: &str) -> Result<Vec<String>, Errno> {
        let dir = if dir.is_empty() {
            ROOT_INODE
        } else {
            self.node(dir)?
        };
        self.names_in(dir)
    }

    fn names_in(&self, dir: u64) -> Result<Vec<String>, Errno> {
        let listed = self.f.fs.readdir(dir, 0)?;
        Ok(listed.into_iter().map(|entry| entry.name).collect())
    }

    fn sizes_in(&self, dir: u64) -> Result<Vec<(String, u64)>, Errno> {
        let listed = self.f.fs.readdirplus(dir, 0)?.into_iter();
        Ok(listed.map(|(e, node)| (e.name, node.attr.size)).collect())
    }

    fn set(&self, path: &str, set: SetAttr) -> Result<u64, Errno> {
        Ok(self.f.fs.setattr(self.node(path)?, None, set)?.0.size)
    }

    /// Everything a later request can learn: what each open file's save
    /// answers now, then every name, and every file's mode and bytes.
    fn rest(&self) -> String {
        let fs = &self.f.fs;
        let handles = [self.new, self.again, self.under, self.head, self.tail];
        let saved = handles.map(|handle| fs.flush(handle));
        let names = ["", "pkg", "dir"].map(|dir| self.names(dir));
        let stored = fs.store().with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT t.path, t.mode, CAST(b.blob_bytes AS TEXT) FROM _tree t \
                   LEFT JOIN source_blobs b ON b.blob_hash = t.blob_hash",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?;
            Ok(rows.collect::<Result<BTreeMap<String, (u32, Option<String>)>, _>>()?)
        });
        format!("{saved:?} {names:?} {:?}", stored.unwrap())
    }
}

type Op = (&'static str, fn(&World) -> String);

/// The saves, which a mount answers apart from the requests after them.
const SAVES: [Op; 5] = [
    ("save new", |w| format!("{:?}", w.f.fs.flush(w.new))),
    ("save new again", |w| format!("{:?}", w.f.fs.flush(w.again))),
    ("save pkg/n", |w| format!("{:?}", w.f.fs.fsync(w.under))),
    ("save a's head", |w| format!("{:?}", w.f.fs.flush(w.head))),
    ("save a's tail", |w| format!("{:?}", w.f.fs.fsync(w.tail))),
];

/// The other requests that change what the store or the session holds.
const CHANGES: [Op; 12] = [
    ("remove new", |w| {
        format!("{:?}", w.f.fs.unlink(ROOT_INODE, b"new.go"))
    }),
    ("remove a", |w| {
        format!("{:?}", w.f.fs.unlink(ROOT_INODE, b"a.go"))
    }),
    ("remove pkg/n", |w| {
        let dir = w.node("pkg");
        format!("{:?}", dir.and_then(|dir| w.f.fs.unlink(dir, b"n.go")))
    }),
    ("remove pkg", |w| {
        format!("{:?}", w.f.fs.rmdir(ROOT_INODE, b"pkg"))
    }),
    ("move new", |w| format!("{:?}", w.rename("new.go", "m.go"))),
    ("move new over a", |w| {
        format!("{:?}", w.rename("new.go", "a.go"))
    }),
    ("move a over new", |w| {
        format!("{:?}", w.rename("a.go", "new.go"))
    }),
    ("move pkg", |w| format!("{:?}", w.rename("pkg", "dir"))),
    ("make new", |w| {
        let made = w.f.fs.create(ROOT_INODE, b"new.go", O_RDWR);
        format!("{:?}", made.map(|(entry, _)| entry.attr.size))
    }),
    ("make a directory at new", |w| {
        let made = w.f.fs.mkdir(ROOT_INODE, b"new.go");
        format!("{:?}", made.map(|entry| entry.attr.kind))
    }),
    ("cut a", |w| {
        let size = Some(10);
        let set = SetAttr {
            size,
            ..SetAttr::default()
        };
        format!("{:?}", w.set("a.go", set))
    }),
    ("make new executable", |w| {
        let mode = Some(0o755);
        let set = SetAttr {
            mode,
            ..SetAttr::default()
        };
        format!("{:?}", w.set("new.go", set))
    }),
];

const READS: [Op; 3] = [
    ("read new", |w| format!("{:?}", w.read("new.go"))),
    ("read a", |w| format!("{:?}", w.read("a.go"))),
    ("read pkg/n", |w| format!("{:?}", w.read("pkg/n.go"))),
];

const LISTS: [Op; 4] = [
    LIST,
    ("list pkg", |w| format!("{:?}", w.names_in(w.pkg))),
    ("list with sizes", |w| {
        format!("{:?}", w.sizes_in(ROOT_INODE))
    }),
    ("list pkg with sizes", |w| {
        format!("{:?}", w.sizes_in(w.pkg))
    }),
];

/// A listing of names alone waits for nothing in the directory: it is not
/// ordered with a rename there, which changes two of them.
const LIST: Op = ("list", |w| format!("{:?}", w.names_in(ROOT_INODE)));

/// What two requests answered, and what everything after them finds.
type End = (String, String, String);

/// `first`, then `second`, answered one after the other.
fn in_order(first: Op, second: Op) -> End {
    let world = World::new();
    let answers = ((first.1)(&world), (second.1)(&world));
    (answers.0, answers.1, world.rest())
}

/// `first`, stopped at its proposal, and `second` asked while it is.
/// `None` when `first` ends without proposing anything.
fn overlapped(first: Op, second: Op, landed: bool) -> Option<End> {
    let world = World::new();
    let (reached, stopped) = mpsc::channel();
    let (release, go) = mpsc::channel::<()>();
    *world.f.fs.store().stop.lock() = Some(Stop {
        landed,
        reached,
        go,
    });
    let answers = std::thread::scope(|s| {
        let one = s.spawn(|| (first.1)(&world));
        // The stop is taken or, when `first` proposes nothing, still there.
        while stopped.recv_timeout(Duration::from_millis(1)).is_err() {
            if one.is_finished() {
                return None;
            }
        }
        let (ended, wait) = mpsc::channel();
        let world = &world;
        let other = s.spawn(move || {
            let answer = (second.1)(world);
            let _ = ended.send(());
            answer
        });
        let _ = wait.recv_timeout(OVERLAPS);
        drop(release);
        Some((one.join().unwrap(), other.join().unwrap()))
    })?;
    Some((answers.0, answers.1, world.rest()))
}

/// `run` for each of `all`, on as many threads as there are processors.
fn each<T: Sync>(all: &[T], run: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(4, usize::from) {
            s.spawn(|| {
                while let Some(one) = all.get(next.fetch_add(1, Ordering::Relaxed)) {
                    run(one);
                }
            });
        }
    });
}

#[test]
fn requests_that_overlap_end_as_one_order_of_them_does() {
    let changes = || SAVES.iter().chain(&CHANGES);
    let pairs: Vec<(Op, Op)> = changes()
        .flat_map(|first| {
            let moves = first.0.starts_with("move");
            let lists = LISTS
                .iter()
                .filter(move |(name, _)| !moves || *name != LIST.0);
            let others = changes().chain(&READS).chain(lists);
            others.map(|second| (*first, *second))
        })
        .collect();
    let ends = Mutex::new(Vec::new());
    each(&pairs, |&(one, two)| {
        for landed in [false, true] {
            if let Some(end) = overlapped(one, two, landed) {
                ends.lock().push((one, two, end));
            }
        }
    });
    let ends = ends.into_inner();
    // Every pair but those whose first proposes nothing.
    assert!(
        ends.len() > pairs.len(),
        "{} of {}",
        ends.len(),
        pairs.len()
    );

    // What each order of the pairs that overlapped ends as, asked once.
    let mut orders: BTreeMap<(&str, &str), (Op, Op)> = BTreeMap::new();
    for (one, two, _) in &ends {
        orders.insert((one.0, two.0), (*one, *two));
        orders.insert((two.0, one.0), (*two, *one));
    }
    let orders: Vec<(Op, Op)> = orders.into_values().collect();
    let serial = Mutex::new(BTreeMap::new());
    each(&orders, |&(one, two)| {
        let end = in_order(one, two);
        serial.lock().insert((one.0, two.0), end);
    });
    let serial = serial.into_inner();
    for (one, two, end) in ends {
        let (b, a, rest) = serial[&(two.0, one.0)].clone();
        let orders = [serial[&(one.0, two.0)].clone(), (a, b, rest)];
        assert!(
            orders.contains(&end),
            "{} and {} at once ended as neither order does.\n\
             at once: {end:#?}\nin order: {orders:#?}",
            one.0,
            two.0
        );
    }
}

/// A file leaves the session once the store has it. A listing that reads
/// the store before that and the session after must not miss it.
#[test]
fn a_file_that_lands_during_a_listing_is_listed() {
    let world = World::new();
    let (reading, begun) = mpsc::channel();
    let (landed, go) = mpsc::channel::<()>();
    std::thread::scope(|s| {
        let listed = s.spawn(|| {
            // This thread's reads take the connection it gave back last. The
            // query has its snapshot of the store after its first few steps.
            let mut steps = 0;
            let pause = move || {
                steps += 1;
                if steps == 20 {
                    reading.send(()).unwrap();
                    let _ = go.recv();
                }
                false
            };
            let mut reader = world.f.fs.store().reader_pool.get().unwrap();
            reader.progress_handler(1, Some(pause)).unwrap();
            drop(reader);
            world.names("").unwrap()
        });
        begun.recv_timeout(Duration::from_secs(10)).unwrap();
        world.f.fs.flush(world.new).unwrap();
        landed.send(()).unwrap();
        assert!(listed.join().unwrap().contains(&"new.go".to_string()));
    });
}

/// Which saves a mount answers from a worker: those with something to land.
#[test]
fn only_a_save_with_something_to_land_is_waited_for() {
    let world = World::new();
    let fs = &world.f.fs;
    let read = fs.open(ino(&world.f, "a.go"), O_RDONLY).unwrap().handle;
    assert!(!fs.lands(read));
    assert!(fs.lands(world.new));
    fs.flush(world.new).unwrap();
    assert!(!fs.lands(world.new));
    // One that is being saved may have something to land once it is.
    let open = fs.handle(world.new).unwrap();
    let held = open.lock();
    assert!(fs.lands(world.new));
    drop(held);
    assert!(!fs.lands(u64::MAX));
}

/// Of the attributes a request may set, a size and a mode change the store,
/// and only where they are not staged on an open file.
#[test]
fn only_a_size_or_a_mode_set_by_path_is_waited_for() {
    let world = World::new();
    let fs = &world.f.fs;
    let (size, mode) = (Some(0), Some(0o755));
    for (set, lands) in [
        (SetAttr::default(), false),
        (
            SetAttr {
                size,
                ..SetAttr::default()
            },
            true,
        ),
        (
            SetAttr {
                mode,
                ..SetAttr::default()
            },
            true,
        ),
        (
            SetAttr {
                size,
                mode,
                ..SetAttr::default()
            },
            true,
        ),
        (
            SetAttr {
                uid: Some(0),
                ..SetAttr::default()
            },
            false,
        ),
    ] {
        assert_eq!(fs.lands_attr(None, &set), lands, "{set:?}");
        assert!(!fs.lands_attr(Some(world.new), &set), "{set:?}");
    }
}
