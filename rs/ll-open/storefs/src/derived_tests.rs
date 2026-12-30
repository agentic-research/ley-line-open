//! ADR-0045 T9: derived paths (build output, tool state) are never
//! proposals. They live in this filesystem's scratch directory, outside the
//! store, its tree root and the checkout, and are gone with the filesystem.

use leyline_cli_lib::source_write::{Base, Grant, Proposed};
use leyline_cli_lib::tree::{self as store_tree, Entry as StoreEntry, Mode};
use tempfile::TempDir;

use super::open_flags::{O_APPEND, O_RDONLY, O_RDWR, O_TRUNC};
use super::tests::{
    A, Counted, Fixture, Stop, count_landed, fixture_derived, ino, landed, on_disk, whole,
};
use super::*;

/// A filesystem with derived paths enabled, its scratch under a fresh
/// directory the test owns, limited to `limit` bytes; with a checkout.
fn derived_fixture(limit: u64) -> (Fixture, TempDir) {
    derived_fixture_scoped(whole(), limit)
}

fn derived_fixture_scoped(scope: Scope, limit: u64) -> (Fixture, TempDir) {
    let parent = tempfile::tempdir().unwrap();
    let f = fixture_derived(
        scope,
        true,
        A,
        Some(Derived {
            parent: parent.path().to_path_buf(),
            limit,
        }),
    );
    (f, parent)
}

const MIB: u64 = 1 << 20;

fn entry(f: &Fixture, path: &str) -> Option<StoreEntry> {
    f.fs.store()
        .with_read(|conn| store_tree::entry(conn, path))
        .unwrap()
}

/// Every `_tree` path, in order.
fn tree_paths(f: &Fixture) -> Vec<String> {
    f.fs.store()
        .with_read(|conn| {
            let mut stmt = conn.prepare("SELECT path FROM _tree ORDER BY path")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap()
}

fn store_root(f: &Fixture) -> Option<String> {
    f.fs.store()
        .projected(|conn| {
            Ok(leyline_cli_lib::store_root::DerivedFrom::read(conn)?
                .map(|d| d.store_root.to_string()))
        })
        .unwrap()
}

fn mkdir_p(f: &Fixture, path: &str) -> u64 {
    let mut parent = ROOT_INODE;
    for name in path.split('/') {
        parent = match f.fs.lookup(parent, name.as_bytes()) {
            Ok(e) => e.attr.inode,
            Err(_) => f.fs.mkdir(parent, name.as_bytes()).unwrap().attr.inode,
        };
    }
    parent
}

/// CREATE `name` in `parent`, WRITE `text`, FLUSH and RELEASE.
fn write_new(f: &Fixture, parent: u64, name: &str, text: &str) -> Result<u64, Errno> {
    let (entry, h) = f.fs.create(parent, name.as_bytes(), O_RDWR)?;
    f.fs.write(h, 0, text.as_bytes())?;
    f.fs.flush(h)?;
    f.fs.release(h);
    Ok(entry.attr.inode)
}

fn read_text(f: &Fixture, path: &str) -> String {
    let h = f.fs.open(ino(f, path), O_RDONLY).unwrap().handle;
    let bytes = f.fs.read(h, 0, u32::MAX).unwrap();
    f.fs.release(h);
    String::from_utf8(bytes).unwrap()
}

fn names(f: &Fixture, inode: u64) -> Vec<String> {
    f.fs.readdir(inode, 0)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect()
}

fn scratch(f: &Fixture) -> std::path::PathBuf {
    f.fs.scratch_dir().expect("the filesystem made its scratch")
}

#[test]
fn build_output_under_target_and_node_modules_is_never_a_proposal() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let root_before = store_root(&f);
    let tree_before = tree_paths(&f);
    count_landed(&f);

    let debug = mkdir_p(&f, "target/debug");
    write_new(&f, debug, "app", "binary bytes").unwrap();
    let pkg = mkdir_p(&f, "node_modules/left-pad");
    write_new(&f, pkg, "index.js", "module.exports = 1;\n").unwrap();

    assert_eq!(landed(&f), 0, "no proposal landed");
    assert_eq!(tree_paths(&f), tree_before, "the store holds no new entry");
    assert_eq!(store_root(&f), root_before);
    assert_eq!(
        on_disk(&f, "target/debug/app"),
        None,
        "the checkout is unchanged"
    );
    assert_eq!(read_text(&f, "target/debug/app"), "binary bytes");
    assert_eq!(
        read_text(&f, "node_modules/left-pad/index.js"),
        "module.exports = 1;\n"
    );
    let root = names(&f, ROOT_INODE);
    assert!(root.contains(&"target".to_string()), "{root:?}");
    assert!(root.contains(&"node_modules".to_string()), "{root:?}");
    assert!(
        root.contains(&"a.go".to_string()),
        "stored names stay listed: {root:?}"
    );
    assert!(scratch(&f).join("target/debug/app").is_file());
}

/// What a mount asks to know which requests wait for the store (ADR-0050
/// W4): build output does not.
#[test]
fn a_change_of_build_output_lands_nothing() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let debug = mkdir_p(&f, "target/debug");
    write_new(&f, debug, "app", "binary bytes").unwrap();
    assert!(!f.fs.lands_name(ROOT_INODE, b"target"));
    assert!(!f.fs.lands_name(debug, b"app"));
    assert!(f.fs.lands_name(ROOT_INODE, b"a.go"));
    assert!(!f.fs.lands_name(u64::MAX, b"app"), "no such directory");
    let app: (u64, &[u8]) = (debug, b"app");
    assert!(!f.fs.lands_rename(app, (debug, b"app.old")));
    assert!(f.fs.lands_rename(app, (ROOT_INODE, b"app")));
    assert!(f.fs.lands_rename((ROOT_INODE, b"a.go"), (debug, b"a.go")));
    assert!(!f.fs.lands_rename(app, (u64::MAX, b"app")));
}

#[test]
fn an_authored_file_still_lands_beside_derived_ones() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    write_new(&f, target, "out", "x").unwrap();
    write_new(&f, ROOT_INODE, "notes.txt", "kept\n").unwrap();
    assert!(matches!(
        entry(&f, "notes.txt"),
        Some(StoreEntry::File { .. })
    ));
    assert_eq!(on_disk(&f, "notes.txt").as_deref(), Some("kept\n"));
}

#[test]
fn a_tracked_file_under_an_ignored_directory_stays_a_proposal() {
    let (f, _parent) = derived_fixture(64 * MIB);
    f.fs.store()
        .with_write(|conn| {
            leyline_cli_lib::source_write::propose(
                conn,
                &Grant::Whole,
                vec![Proposed::write(
                    "target/keep.txt",
                    Base::Absent,
                    b"v1\n".to_vec(),
                )],
            )
        })
        .unwrap();
    let h =
        f.fs.open(ino(&f, "target/keep.txt"), O_RDWR)
            .unwrap()
            .handle;
    f.fs.write(h, 0, b"v2\n").unwrap();
    f.fs.flush(h).unwrap();
    let Some(StoreEntry::File { blob, .. }) = entry(&f, "target/keep.txt") else {
        panic!("the tracked file is still stored");
    };
    let bytes =
        f.fs.store()
            .with_read(|conn| store_tree::blob_bytes(conn, blob))
            .unwrap()
            .unwrap();
    assert_eq!(bytes, b"v2\n");
    // A new name beside it is derived: ignore rules govern untracked paths.
    write_new(&f, ino(&f, "target"), "new.o", "o").unwrap();
    assert_eq!(entry(&f, "target/new.o"), None);
    assert_eq!(read_text(&f, "target/new.o"), "o");
    let listed = names(&f, ino(&f, "target"));
    assert_eq!(listed, vec!["keep.txt".to_string(), "new.o".to_string()]);
}

#[test]
fn a_gitignore_rule_makes_a_new_path_derived_and_a_whitelist_keeps_one_authored() {
    let (f, _parent) = derived_fixture(64 * MIB);
    write_new(&f, ROOT_INODE, ".gitignore", "build/\n*.log\n!keep.log\n").unwrap();
    assert!(matches!(
        entry(&f, ".gitignore"),
        Some(StoreEntry::File { .. })
    ));
    let build = mkdir_p(&f, "build");
    write_new(&f, build, "out.bin", "bin").unwrap();
    write_new(&f, ROOT_INODE, "run.log", "log").unwrap();
    write_new(&f, ROOT_INODE, "keep.log", "keep").unwrap();
    assert_eq!(entry(&f, "build"), None);
    assert_eq!(entry(&f, "build/out.bin"), None);
    assert_eq!(entry(&f, "run.log"), None);
    assert!(matches!(
        entry(&f, "keep.log"),
        Some(StoreEntry::File { .. })
    ));
    assert_eq!(read_text(&f, "build/out.bin"), "bin");
}

#[test]
fn a_gitignore_in_the_checkout_only_is_read() {
    let (f, _parent) = derived_fixture(64 * MIB);
    std::fs::write(f.src.path().join(".gitignore"), "dist/\n").unwrap();
    let dist = mkdir_p(&f, "dist");
    write_new(&f, dist, "bundle.js", "js").unwrap();
    assert_eq!(entry(&f, "dist"), None);
    assert_eq!(read_text(&f, "dist/bundle.js"), "js");
}

#[test]
fn macos_metadata_files_are_derived() {
    let (f, _parent) = derived_fixture(64 * MIB);
    write_new(&f, ROOT_INODE, "._a.go", "appledouble").unwrap();
    write_new(&f, ino(&f, "pkg"), ".DS_Store", "finder").unwrap();
    assert_eq!(entry(&f, "._a.go"), None);
    assert_eq!(entry(&f, "pkg/.DS_Store"), None);
    assert_eq!(read_text(&f, "._a.go"), "appledouble");
}

#[test]
fn a_rename_from_a_derived_path_to_an_authored_one_lands_a_create() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    write_new(&f, target, "gen.go", "package gen\n").unwrap();
    f.fs.rename(target, b"gen.go", ROOT_INODE, b"gen.go", 0)
        .unwrap();
    assert!(matches!(entry(&f, "gen.go"), Some(StoreEntry::File { .. })));
    assert_eq!(on_disk(&f, "gen.go").as_deref(), Some("package gen\n"));
    assert!(!scratch(&f).join("target/gen.go").exists());
    assert_eq!(f.fs.lookup(target, b"gen.go"), Err(Errno::ENOENT));
}

#[test]
fn a_rename_from_an_authored_path_to_a_derived_one_proposes_the_delete() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    f.fs.rename(ROOT_INODE, b"a.go", target, b"a.go", 0)
        .unwrap();
    assert_eq!(entry(&f, "a.go"), None);
    assert_eq!(on_disk(&f, "a.go"), None);
    assert_eq!(read_text(&f, "target/a.go"), A);
}

#[test]
fn a_rename_within_derived_paths_moves_the_scratch_file() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    write_new(&f, target, "x.tmp", "x").unwrap();
    f.fs.rename(target, b"x.tmp", target, b"x", 0).unwrap();
    assert_eq!(read_text(&f, "target/x"), "x");
    assert_eq!(f.fs.lookup(target, b"x.tmp"), Err(Errno::ENOENT));
}

#[test]
fn a_directory_rename_across_classes_is_exdev() {
    let (f, _parent) = derived_fixture(64 * MIB);
    mkdir_p(&f, "target/sub");
    let target = ino(&f, "target");
    assert_eq!(
        f.fs.rename(target, b"sub", ROOT_INODE, b"sub", 0),
        Err(Errno::EXDEV)
    );
    assert_eq!(
        f.fs.rename(ROOT_INODE, b"pkg", target, b"pkg", 0),
        Err(Errno::EXDEV)
    );
}

#[test]
fn unlink_and_rmdir_remove_derived_entries() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let debug = mkdir_p(&f, "target/debug");
    write_new(&f, debug, "app", "a").unwrap();
    let target = ino(&f, "target");
    assert_eq!(f.fs.rmdir(target, b"debug"), Err(Errno::ENOTEMPTY));
    f.fs.unlink(debug, b"app").unwrap();
    f.fs.rmdir(target, b"debug").unwrap();
    assert_eq!(f.fs.lookup(target, b"debug"), Err(Errno::ENOENT));
    assert!(!scratch(&f).join("target/debug").exists());
}

#[test]
fn a_derived_file_keeps_its_mode_and_size() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    let app = write_new(&f, target, "app", "12345").unwrap();
    let (attr, _) =
        f.fs.setattr(
            app,
            None,
            SetAttr {
                mode: Some(0o755),
                ..SetAttr::default()
            },
        )
        .unwrap();
    assert_eq!(attr.perm & 0o111, 0o111);
    assert_eq!(attr.size, 5);
    assert_eq!(attr.kind, Kind::File);
    let (attr, _) =
        f.fs.setattr(
            app,
            None,
            SetAttr {
                size: Some(2),
                ..SetAttr::default()
            },
        )
        .unwrap();
    assert_eq!(attr.size, 2);
    assert_eq!(read_text(&f, "target/app"), "12");
}

#[test]
fn a_symlink_in_scratch_is_served_and_never_followed_on_the_host() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let outside = tempfile::tempdir().unwrap();
    let target = mkdir_p(&f, "node_modules");
    let link =
        f.fs.symlink(
            target,
            b".bin",
            outside.path().as_os_str().as_encoded_bytes(),
        )
        .unwrap();
    assert_eq!(link.attr.kind, Kind::Symlink);
    assert_eq!(
        f.fs.readlink(link.attr.inode).unwrap(),
        outside.path().as_os_str().as_encoded_bytes()
    );
    // The guest's kernel resolves the link; a request naming a path
    // through it reaches storefs only as a lookup under a symlink, which
    // is not a directory here.
    assert_eq!(
        f.fs.create(link.attr.inode, b"escape", O_RDWR).map(|_| ()),
        Err(Errno::ENOTDIR)
    );
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    assert_eq!(entry(&f, "node_modules/.bin"), None);
}

#[test]
fn a_write_past_the_scratch_limit_is_enospc_and_nothing_reaches_the_store() {
    let (f, _parent) = derived_fixture(8);
    let target = mkdir_p(&f, "target");
    let (_, h) = f.fs.create(target, b"big", O_RDWR).unwrap();
    assert_eq!(f.fs.write(h, 0, b"12345678"), Ok(8));
    assert_eq!(f.fs.write(h, 8, b"9"), Err(Errno::ENOSPC));
    f.fs.flush(h).unwrap();
    f.fs.release(h);
    assert_eq!(entry(&f, "target/big"), None);
    // Removing the file frees its bytes.
    f.fs.unlink(target, b"big").unwrap();
    write_new(&f, target, "again", "12345678").unwrap();
}

#[test]
fn a_derived_write_outside_the_proposal_scope_is_eacces() {
    let scope = Scope {
        see: Grant::Whole,
        propose: Grant::Paths(["a.go".to_string()].into()),
    };
    let (f, _parent) = derived_fixture_scoped(scope, 64 * MIB);
    assert_eq!(
        f.fs.mkdir(ROOT_INODE, b"target").map(|_| ()),
        Err(Errno::EACCES)
    );
    assert_eq!(
        f.fs.create(ROOT_INODE, b"._a.go", O_RDWR).map(|_| ()),
        Err(Errno::EACCES)
    );
}

/// Under a path grant a derived directory is judged as a directory: it may
/// be made, changed and renamed when the grant names a path beneath it, even
/// though the directory itself is not a granted file.
#[test]
fn a_derived_directory_under_a_path_grant_is_judged_as_a_directory() {
    let scope = Scope {
        see: Grant::Whole,
        propose: Grant::Paths(
            ["target/a/f", "target/b/f"]
                .map(String::from)
                .into_iter()
                .collect(),
        ),
    };
    let (f, _parent) = derived_fixture_scoped(scope, 64 * MIB);
    let target = mkdir_p(&f, "target");
    let a =
        f.fs.mkdir(target, b"a")
            .expect("a derived directory")
            .attr
            .inode;
    // A mode change on the directory.
    f.fs.setattr(
        a,
        None,
        SetAttr {
            mode: Some(0o700),
            ..SetAttr::default()
        },
    )
    .expect("the grant names a path beneath it");
    // A rename to another directory the grant reaches beneath.
    assert_eq!(f.fs.rename(target, b"a", target, b"b", 0), Ok(()));
    // And not to one it does not.
    assert_eq!(
        f.fs.rename(target, b"b", target, b"c", 0),
        Err(Errno::EACCES)
    );
}

/// A write's behavior follows its path's class. An execution/v1 write scope
/// (bead `ley-line-open-483134`) bounds authored paths, which are proposals.
/// A derived path is never a proposal: it lives in the run's scratch, so a
/// narrow scope does not stop a build writing `target/` or an editor's
/// derived temp file, and none of it reaches the store.
#[test]
fn a_narrow_write_scope_leaves_derived_paths_to_scratch() {
    let scope = Scope {
        see: Grant::Whole,
        propose: Grant::from_write_scope(&["a.go".to_string()]),
    };
    let (f, _parent) = derived_fixture_scoped(scope, 64 * MIB);
    let root_before = store_root(&f);

    // Derived: made, written, renamed and removed, all in scratch.
    let target = mkdir_p(&f, "target/debug");
    write_new(&f, target, "app", "binary").unwrap();
    assert_eq!(read_text(&f, "target/debug/app"), "binary");
    assert_eq!(f.fs.rename(target, b"app", target, b"app2", 0), Ok(()));
    write_new(&f, ROOT_INODE, "._a.go", "temp").unwrap();
    let h =
        f.fs.open(ino(&f, "target/debug/app2"), O_RDWR | O_TRUNC)
            .unwrap()
            .handle;
    f.fs.write(h, 0, b"again").unwrap();
    f.fs.flush(h).unwrap();
    f.fs.release(h);
    assert_eq!(f.fs.unlink(target, b"app2"), Ok(()));
    assert_eq!(f.fs.rmdir(ino(&f, "target"), b"debug"), Ok(()));
    assert_eq!(entry(&f, "target/debug/app"), None);
    assert_eq!(entry(&f, "._a.go"), None);
    assert!(!tree_paths(&f).iter().any(|path| path.starts_with("target")));
    assert_eq!(store_root(&f), root_before, "scratch never moves the store");

    // Authored: still bounded. A derived file cannot be moved to an authored
    // path outside the scope, nor an authored file outside it into scratch.
    assert_eq!(
        f.fs.create(ROOT_INODE, b"other.go", O_RDWR).map(|_| ()),
        Err(Errno::EACCES)
    );
    assert_eq!(
        f.fs.rename(ROOT_INODE, b"._a.go", ROOT_INODE, b"other.go", 0),
        Err(Errno::EACCES)
    );
    let pkg = ino(&f, "pkg");
    assert_eq!(
        f.fs.rename(pkg, b"b.go", ino(&f, "target"), b"b.go", 0),
        Err(Errno::EACCES)
    );
    assert_eq!(store_root(&f), root_before);

    // A grant that names no scope writes nowhere, scratch included.
    let nothing = Scope {
        see: Grant::Whole,
        propose: Grant::from_write_scope(&[]),
    };
    let (f, _parent) = derived_fixture_scoped(nothing, 64 * MIB);
    assert_eq!(
        f.fs.mkdir(ROOT_INODE, b"target").map(|_| ()),
        Err(Errno::EACCES)
    );
}

#[test]
fn the_scratch_is_gone_when_the_filesystem_drops() {
    let (f, parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    write_new(&f, target, "app", "a").unwrap();
    let dir = scratch(&f);
    assert!(dir.starts_with(parent.path()));
    drop(f);
    assert!(!dir.exists());
    assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 0);
}

#[test]
fn without_derived_options_build_output_is_a_proposal_as_before() {
    let f = super::tests::fixture_with(whole(), true, A);
    let target = mkdir_p(&f, "target");
    write_new(&f, target, "out", "o").unwrap();
    assert!(matches!(
        entry(&f, "target/out"),
        Some(StoreEntry::File { .. })
    ));
    assert_eq!(f.fs.scratch_dir(), None);
}

fn chmod(f: &Fixture, inode: u64, mode: u32) -> Attr {
    f.fs.setattr(
        inode,
        None,
        SetAttr {
            mode: Some(mode),
            ..SetAttr::default()
        },
    )
    .unwrap()
    .0
}

fn stored_mode(f: &Fixture, path: &str) -> Option<Mode> {
    match entry(f, path) {
        Some(StoreEntry::File { mode, .. }) => Some(mode),
        _ => None,
    }
}

#[test]
fn readdirplus_resumes_a_derived_listing_at_its_offsets() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    for name in ["a", "b", "c"] {
        write_new(&f, target, name, name).unwrap();
    }
    let all = f.fs.readdirplus(target, 0).unwrap();
    let listed: Vec<(String, u64)> = all
        .iter()
        .map(|(e, _)| (e.name.clone(), e.offset))
        .collect();
    assert_eq!(
        listed,
        vec![("a".into(), 1), ("b".into(), 2), ("c".into(), 3)]
    );
    let rest: Vec<String> =
        f.fs.readdirplus(target, 1)
            .unwrap()
            .into_iter()
            .map(|(e, _)| e.name)
            .collect();
    assert_eq!(rest, vec!["b".to_string(), "c".to_string()]);
    assert_eq!(all[0].1.attr.size, 1);
}

#[test]
fn a_derived_read_starts_at_its_offset_and_stops_at_the_end() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    write_new(&f, target, "x", "12345").unwrap();
    let h = f.fs.open(ino(&f, "target/x"), O_RDONLY).unwrap().handle;
    assert_eq!(f.fs.read(h, 2, 100).unwrap(), b"345");
    assert_eq!(f.fs.read(h, 1, 2).unwrap(), b"23");
    assert_eq!(f.fs.read(h, 5, 10).unwrap(), b"");
    assert_eq!(f.fs.read(h, 9, 10).unwrap(), b"");
}

#[test]
fn a_read_only_derived_handle_neither_writes_nor_truncates() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    let x = write_new(&f, target, "x", "12345").unwrap();
    let h = f.fs.open(x, O_RDONLY).unwrap().handle;
    assert_eq!(f.fs.write(h, 0, b"z"), Err(Errno::EBADF));
    assert_eq!(
        f.fs.setattr(
            x,
            Some(h),
            SetAttr {
                size: Some(1),
                ..SetAttr::default()
            }
        )
        .map(|_| ()),
        Err(Errno::EBADF)
    );
    assert_eq!(read_text(&f, "target/x"), "12345");
}

#[test]
fn a_derived_open_truncates_only_with_o_trunc() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    let x = write_new(&f, target, "x", "12345").unwrap();
    let h = f.fs.open(x, O_RDWR).unwrap().handle;
    f.fs.write(h, 0, b"a").unwrap();
    f.fs.release(h);
    assert_eq!(read_text(&f, "target/x"), "a2345");
    let h = f.fs.open(x, O_RDWR | O_TRUNC).unwrap().handle;
    f.fs.release(h);
    assert_eq!(read_text(&f, "target/x"), "");
}

#[test]
fn a_derived_files_attributes_carry_its_permission_bits() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    let x = write_new(&f, target, "x", "x").unwrap();
    assert_eq!(chmod(&f, x, 0o640).perm, 0o640);
    assert_eq!(f.fs.lookup(target, b"x").unwrap().attr.perm, 0o640);
    let link = f.fs.symlink(target, b"l", b"x").unwrap();
    assert_eq!(link.attr.perm, 0o777);
    assert_eq!(link.attr.kind, Kind::Symlink);
}

#[test]
fn a_file_renamed_out_of_scratch_lands_with_its_mode_and_over_a_stored_file() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    let run = write_new(&f, target, "run", "#!/bin/sh\n").unwrap();
    chmod(&f, run, 0o755);
    write_new(&f, target, "plain", "plain\n").unwrap();
    write_new(&f, target, "new_a", "package a\n").unwrap();
    f.fs.rename(target, b"run", ROOT_INODE, b"run.sh", 0)
        .unwrap();
    f.fs.rename(target, b"plain", ROOT_INODE, b"plain.txt", 0)
        .unwrap();
    f.fs.rename(target, b"new_a", ROOT_INODE, b"a.go", 0)
        .unwrap();
    assert_eq!(stored_mode(&f, "run.sh"), Some(Mode::Executable));
    assert_eq!(stored_mode(&f, "plain.txt"), Some(Mode::Regular));
    assert_eq!(on_disk(&f, "a.go").as_deref(), Some("package a\n"));
}

#[test]
fn a_file_named_like_a_generated_directory_is_authored() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    write_new(&f, target, "venv", "a file, not a directory\n").unwrap();
    f.fs.rename(target, b"venv", ROOT_INODE, b"venv", 0)
        .unwrap();
    assert!(matches!(entry(&f, "venv"), Some(StoreEntry::File { .. })));
}

#[test]
fn a_file_renamed_into_scratch_keeps_its_mode() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let tool = write_new(&f, ROOT_INODE, "tool.sh", "#!/bin/sh\n").unwrap();
    chmod(&f, tool, 0o755);
    assert_eq!(stored_mode(&f, "tool.sh"), Some(Mode::Executable));
    let target = mkdir_p(&f, "target");
    f.fs.rename(ROOT_INODE, b"tool.sh", target, b"tool.sh", 0)
        .unwrap();
    f.fs.rename(ROOT_INODE, b"a.go", target, b"a.go", 0)
        .unwrap();
    assert_eq!(f.fs.lookup(target, b"tool.sh").unwrap().attr.perm, 0o755);
    assert_eq!(f.fs.lookup(target, b"a.go").unwrap().attr.perm, 0o644);
}

/// Whoever has a file open has it open still once it is build output: what
/// they had staged is in it, and what they write next goes to it.
#[test]
fn a_file_renamed_into_scratch_stays_open() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    let (_, made) = f.fs.create(ROOT_INODE, b"new", O_RDWR).unwrap();
    let stored = f.fs.open(ino(&f, "a.go"), O_RDWR | O_TRUNC).unwrap().handle;
    for (writes, name) in [(made, "new"), (stored, "a.go")] {
        assert_eq!(f.fs.write(writes, 0, b"one\n"), Ok(4));
        let reads = f.fs.open(ino(&f, name), O_RDONLY).unwrap().handle;
        let to = name.as_bytes();
        assert_eq!(f.fs.rename(ROOT_INODE, to, target, to, 0), Ok(()));
        let path = format!("target/{name}");
        assert_eq!(read_text(&f, &path), "one\n");
        assert_eq!(f.fs.write(writes, 4, b"two\n"), Ok(4));
        assert_eq!(f.fs.flush(writes), Ok(()));
        assert_eq!(read_text(&f, &path), "one\ntwo\n");
        assert_eq!(f.fs.read(reads, 4, 9).unwrap(), b"two\n");
        assert_eq!(f.fs.write(reads, 0, b"x"), Err(Errno::EBADF));
        let node = ino(&f, &path);
        for handle in [writes, reads] {
            assert_eq!(f.fs.getattr(node, Some(handle)).unwrap().0.size, 8);
        }
        assert_eq!(entry(&f, name), None);
        assert_eq!(entry(&f, &path), None);
        f.fs.release(writes);
        f.fs.release(reads);
    }
}

/// What two writers have staged is merged before the file moves, or the move
/// is refused and nothing is lost.
#[test]
fn a_rename_into_scratch_saves_what_is_staged_or_is_refused() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    let staged = |text: String| {
        let handle = f.fs.open(ino(&f, "a.go"), O_RDWR | O_TRUNC).unwrap().handle;
        f.fs.write(handle, 0, text.as_bytes()).unwrap();
        handle
    };
    let handles = [
        staged(A.replace("1", "2")),
        staged(A.replace("1", "3")),
        staged(format!("// head\n{A}")),
    ];
    let moved = |name: &[u8]| f.fs.rename(ROOT_INODE, b"a.go", target, name, 0);
    assert_eq!(moved(b"a.go"), Err(Errno::ESTALE));
    assert_eq!(names(&f, target), Vec::<String>::new());
    // One of the two that conflict landed; the other's writer gives up.
    let [two, three, head] = handles;
    let refused = [two, three].map(|handle| f.fs.flush(handle).is_err());
    assert_ne!(refused[0], refused[1]);
    f.fs.release(if refused[0] { two } else { three });
    assert_eq!(moved(b"a.go"), Ok(()));
    let text = read_text(&f, "target/a.go");
    let kept = if refused[0] { "3" } else { "2" };
    assert_eq!(text, format!("// head\n{}", A.replace("1", kept)));
    f.fs.release(head);
}

/// A handle on a file removed before it landed is not open on the next one of
/// that name, wherever that one goes.
#[test]
fn a_removed_file_does_not_follow_the_next_one_into_scratch() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    let (_, removed) = f.fs.create(ROOT_INODE, b"tmp", O_RDWR).unwrap();
    f.fs.write(removed, 0, b"removed\n").unwrap();
    assert_eq!(f.fs.unlink(ROOT_INODE, b"tmp"), Ok(()));
    write_new(&f, ROOT_INODE, "tmp", "next\n").unwrap();
    assert_eq!(f.fs.rename(ROOT_INODE, b"tmp", target, b"tmp", 0), Ok(()));
    assert_eq!(f.fs.write(removed, 0, b"REMOVED\n"), Ok(8));
    assert_eq!(f.fs.flush(removed), Ok(()));
    assert_eq!(read_text(&f, "target/tmp"), "next\n");
}

/// The same the other way: a build's file that takes an authored name is
/// saved by whoever has it open as any other is.
#[test]
fn a_file_renamed_out_of_scratch_stays_open() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    let dir = mkdir_p(&f, "target/dir");
    let (_, gone) = f.fs.create(dir, b"tmp", O_RDWR).unwrap();
    f.fs.unlink(dir, b"tmp").unwrap();
    let (_, writes) = f.fs.create(dir, b"tmp", O_RDWR).unwrap();
    assert_eq!(f.fs.write(writes, 0, b"package a\n"), Ok(10));
    // It goes with its directory, and then by itself, before it lands.
    assert_eq!(f.fs.rename(target, b"dir", target, b"d", 0), Ok(()));
    assert_eq!(f.fs.rename(dir, b"tmp", dir, b"t", 0), Ok(()));
    let reads = f.fs.open(ino(&f, "target/d/t"), O_RDONLY).unwrap().handle;
    assert_eq!(f.fs.rename(dir, b"t", ROOT_INODE, b"a.go", 0), Ok(()));
    assert_eq!(on_disk(&f, "a.go").as_deref(), Some("package a\n"));

    count_landed(&f);
    assert_eq!(f.fs.flush(writes), Ok(()));
    assert_eq!(landed(&f), 0, "nothing new to save");
    assert_eq!(f.fs.write(writes, 10, b"// more\n"), Ok(8));
    assert_eq!(f.fs.flush(writes), Ok(()));
    assert_eq!(on_disk(&f, "a.go").as_deref(), Some("package a\n// more\n"));
    assert_eq!(f.fs.read(reads, 0, 99).unwrap(), b"package a\n");
    assert_eq!(f.fs.write(reads, 0, b"x"), Err(Errno::EBADF));
    // The one before it had the name, and not the file.
    assert_eq!(f.fs.write(gone, 0, b"gone"), Ok(4));
    assert_eq!(f.fs.flush(gone), Ok(()));
    assert_eq!(landed(&f), 1);
}

/// A build's log opened for appending still is once it is authored: a line
/// goes at the end, wherever the kernel last saw that, and leaves no gap.
#[test]
fn a_log_renamed_out_of_scratch_is_still_appended_to() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    for (flags, name, text) in [
        (O_RDWR | O_APPEND, "log", "one\ntwo\n"),
        (O_RDWR, "file", "one\n\0\0two\n"),
    ] {
        let to = name.as_bytes();
        let (_, handle) = f.fs.create(target, to, flags).unwrap();
        assert_eq!(f.fs.write(handle, 0, b"one\n"), Ok(4));
        assert_eq!(f.fs.rename(target, to, ROOT_INODE, to, 0), Ok(()));
        assert_eq!(f.fs.write(handle, 6, b"two\n"), Ok(4));
        assert_eq!(f.fs.flush(handle), Ok(()));
        assert_eq!(on_disk(&f, name).as_deref(), Some(text));
    }
}

/// A file the store holds where a build's file is open is another file: what
/// is written through the handle is in the build's.
#[test]
fn a_handle_on_scratch_saves_nothing_over_a_stored_file_of_its_name() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let target = mkdir_p(&f, "target");
    let (_, handle) = f.fs.create(target, b"x", O_RDWR).unwrap();
    f.fs.write(handle, 0, b"built").unwrap();
    let theirs = vec![Proposed::create("target/x", b"theirs\n".to_vec())];
    f.fs.store()
        .with_write(|conn| leyline_cli_lib::source_write::propose(conn, &Grant::Whole, theirs))
        .unwrap();
    let node = ino(&f, "target/x");
    let size = SetAttr {
        size: Some(2),
        ..SetAttr::default()
    };
    assert_eq!(f.fs.setattr(node, Some(handle), size).unwrap().0.size, 2);
    assert_eq!(f.fs.read(handle, 0, 9).unwrap(), b"bu");
    let mode = SetAttr {
        mode: Some(0o755),
        ..SetAttr::default()
    };
    f.fs.setattr(node, Some(handle), mode).unwrap();
    count_landed(&f);
    assert_eq!(f.fs.flush(handle), Ok(()));
    assert_eq!(landed(&f), 0);
    assert_eq!(read_text(&f, "target/x"), "theirs\n");
}

/// A WRITE that comes while the file is on its way to scratch is in the file
/// that arrives.
#[test]
fn a_write_during_a_rename_into_scratch_reaches_the_file() {
    use std::sync::mpsc;
    type Write = fn(&StoreFs<Arc<Counted>>, u64) -> Result<usize, Errno>;
    let writes: [Write; 2] = [
        |fs, handle| fs.write(handle, 0, b"PACKAGE"),
        |fs, handle| fs.write_checked(handle, 0, b"PACKAGE"),
    ];
    for write in writes {
        let (f, _parent) = derived_fixture(64 * MIB);
        let target = mkdir_p(&f, "target");
        let handle = f.fs.open(ino(&f, "a.go"), O_RDWR).unwrap().handle;
        let (reached, stopped) = mpsc::channel();
        let (release, go) = mpsc::channel::<()>();
        *f.fs.store().stop.lock() = Some(Stop {
            landed: false,
            reached,
            go,
        });
        std::thread::scope(|s| {
            let moved = s.spawn(|| f.fs.rename(ROOT_INODE, b"a.go", target, b"a.go", 0));
            stopped.recv_timeout(Duration::from_secs(10)).unwrap();
            let (ended, wait) = mpsc::channel();
            let fs = &f.fs;
            let written = s.spawn(move || {
                let written = write(fs, handle);
                let _ = ended.send(());
                written
            });
            // It waits for the rename. One that is only slow is tested less.
            let _ = wait.recv_timeout(Duration::from_millis(15));
            drop(release);
            assert_eq!(moved.join().unwrap(), Ok(()));
            assert_eq!(written.join().unwrap(), Ok(7));
        });
        assert_eq!(f.fs.flush(handle), Ok(()));
        assert_eq!(
            read_text(&f, "target/a.go"),
            A.replacen("package", "PACKAGE", 1)
        );
    }
}

#[test]
fn renames_touching_scratch_need_the_scope_at_both_ends() {
    let scope = Scope {
        see: Grant::Whole,
        propose: Grant::Paths(["a.go", "target/a", "target/keep"].map(String::from).into()),
    };
    let (f, _parent) = derived_fixture_scoped(scope, 64 * MIB);
    let target = mkdir_p(&f, "target");
    write_new(&f, target, "a", "a").unwrap();
    assert_eq!(
        f.fs.rename(target, b"a", target, b"b", 0),
        Err(Errno::EACCES)
    );
    assert_eq!(
        f.fs.rename(ROOT_INODE, b"a.go", target, b"x", 0),
        Err(Errno::EACCES)
    );
    assert!(matches!(entry(&f, "a.go"), Some(StoreEntry::File { .. })));
}

#[test]
fn a_rename_within_scratch_is_refused_as_rename_2_refuses() {
    let (f, _parent) = derived_fixture(64 * MIB);
    mkdir_p(&f, "target/d/sub");
    mkdir_p(&f, "target/full/child");
    mkdir_p(&f, "target/empty");
    let target = ino(&f, "target");
    write_new(&f, target, "f", "f").unwrap();
    let sub = ino(&f, "target/d/sub");
    assert_eq!(
        f.fs.rename(target, b"d", sub, b"inside", 0),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        f.fs.rename(target, b"d", target, b"f", 0),
        Err(Errno::ENOTDIR)
    );
    assert_eq!(
        f.fs.rename(target, b"f", target, b"d", 0),
        Err(Errno::EISDIR)
    );
    let over_full = f.fs.rename(target, b"empty", target, b"full", 0);
    assert!(
        matches!(over_full, Err(Errno::ENOTEMPTY) | Err(Errno::EEXIST)),
        "{over_full:?}"
    );
}

#[test]
fn a_nested_gitignore_applies_beneath_its_directory_only() {
    let (f, _parent) = derived_fixture(64 * MIB);
    let pkg = ino(&f, "pkg");
    // Anchored: the rule names `gen` directly in `pkg`, so it matches only
    // the path relative to `pkg` exactly.
    write_new(&f, pkg, ".gitignore", "/gen/\n").unwrap();
    let gen_dir = mkdir_p(&f, "pkg/gen");
    write_new(&f, gen_dir, "out.go", "generated\n").unwrap();
    assert_eq!(entry(&f, "pkg/gen"), None);
    assert_eq!(read_text(&f, "pkg/gen/out.go"), "generated\n");
    mkdir_p(&f, "pkg/sub/gen");
    assert_eq!(
        entry(&f, "pkg/sub/gen"),
        Some(StoreEntry::Dir),
        "anchored to pkg"
    );
    mkdir_p(&f, "gen");
    assert_eq!(entry(&f, "gen"), Some(StoreEntry::Dir));
}

/// The rule matcher alone.
#[test]
fn the_rules_name_generated_directories_and_macos_metadata_only() {
    for derived in [
        "target/x",
        "a/target/x",
        "node_modules/p/i.js",
        "__pycache__/m.pyc",
        "__pypackages__/x",
        "venv/bin/python",
        ".venv/bin/python",
        ".git/HEAD",
        "._README.md",
        "pkg/.DS_Store",
    ] {
        assert!(builtin_derived(derived, false), "{derived}");
    }
    for authored in [
        "target",
        "vendor/x.go",
        ".github/workflows/ci.yml",
        ".gitignore",
        "src/target.rs",
        "my_target/x",
        "README.md",
    ] {
        assert!(!builtin_derived(authored, false), "{authored}");
    }
    assert!(builtin_derived("target", true), "a directory named target");
}
