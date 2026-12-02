use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use leyline_runtime::DigestRef;
use leyline_runtime::artifacts::rootfs_manifest::{FileSpec, RootfsSpec, cas_directory_mode};
use leyline_runtime::backends::libkrun::plan::{
    DirectoryRootfsResolver, ResolvedRootfs, RootfsResolver,
};
use leyline_runtime::backends::libkrun::volume::{
    materialize_ephemeral_rootfs, verify_ephemeral_rootfs,
};
use tempfile::TempDir;

mod common;

fn rootfs_fixture(parent: &Path) -> ResolvedRootfs {
    let content = b"probe-v1";
    let content_digest = blake3::hash(content).to_hex().to_string();
    let manifest = format!(
        "{{\"version\":1,\"files\":[{{\"path\":\"usr/bin/probe\",\"mode\":493,\"blake3\":\"{content_digest}\"}}]}}"
    );
    let digest = blake3::hash(manifest.as_bytes()).to_hex().to_string();
    let rootfs = parent.join("immutable-rootfs");
    let bin = rootfs.join("usr/bin");
    fs::create_dir_all(&bin).expect("rootfs directories");
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o750)).expect("bin mode");
    fs::write(bin.join("probe"), content).expect("rootfs executable");
    fs::set_permissions(bin.join("probe"), fs::Permissions::from_mode(0o755))
        .expect("executable mode");
    fs::write(rootfs.join("rootfs.manifest.json"), manifest).expect("rootfs manifest");

    ResolvedRootfs {
        digest: DigestRef {
            algorithm: "blake3-256".into(),
            value: digest,
        },
        canonical_path: rootfs.canonicalize().expect("canonical rootfs"),
    }
}

#[test]
fn guest_writes_are_isolated_from_the_immutable_cas_root() {
    let _serial = common::serial();
    let fixture = TempDir::new().expect("fixture");
    let source = rootfs_fixture(fixture.path());
    let destination = fixture.path().join("run-root");
    fs::create_dir(&destination).expect("run root");

    let materialized =
        materialize_ephemeral_rootfs(&source, &destination).expect("materialize rootfs");

    assert_eq!(
        materialized.canonical_path,
        destination
            .canonicalize()
            .expect("canonical run directory")
            .join("rootfs")
    );
    assert_eq!(
        fs::metadata(&destination)
            .expect("private run directory")
            .permissions()
            .mode()
            & 0o7777,
        0o700
    );
    let executable = materialized.canonical_path.join("usr/bin/probe");
    assert_eq!(fs::read(&executable).expect("read copy"), b"probe-v1");
    assert_eq!(
        fs::metadata(&executable)
            .expect("copy metadata")
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );
    // The CAS entry's `usr/bin` is 0750, but manifest v1 names no directory
    // modes: the guest gets the manifest's implied tree at 0755 (bead
    // `ley-line-open-38ff59`).
    assert_eq!(
        fs::metadata(materialized.canonical_path.join("usr/bin"))
            .expect("directory metadata")
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );

    fs::write(&executable, b"guest-write").expect("write ephemeral rootfs");
    fs::write(
        materialized.canonical_path.join("guest-created"),
        b"scratch",
    )
    .expect("create guest file");

    assert_eq!(
        fs::read(source.canonical_path.join("usr/bin/probe")).expect("read immutable source"),
        b"probe-v1"
    );
    assert!(!source.canonical_path.join("guest-created").exists());
}

/// Rootfs-relative paths with their modes.
type Modes = Vec<(String, u32)>;

/// Every directory of a tree with its mode, rootfs-relative (`""` is the
/// root), and every non-directory's path with its mode.
fn tree_shape(root: &Path) -> (Modes, Modes) {
    fn walk(root: &Path, dir: &Path, dirs: &mut Modes, rest: &mut Modes) {
        let relative = dir
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mode = fs::symlink_metadata(dir).unwrap().permissions().mode() & 0o7777;
        dirs.push((relative, mode));
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.is_dir() {
                walk(root, &path, dirs, rest);
            } else {
                rest.push((
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    metadata.permissions().mode() & 0o7777,
                ));
            }
        }
    }
    let (mut dirs, mut rest) = (Vec::new(), Vec::new());
    walk(root, root, &mut dirs, &mut rest);
    (dirs, rest)
}

/// Bead `ley-line-open-38ff59`: manifest v1 authenticates files only, so a
/// CAS entry's directory set and modes are not part of the rootfs digest. A
/// directory someone widened (world-writable, setgid, sticky) or planted
/// beside the listed files must not reach the guest: the per-run copy holds
/// exactly the parents of the listed files, each at 0755, the root included.
#[test]
fn a_widened_or_planted_directory_never_reaches_the_guest() {
    let _serial = common::serial();
    let fixture = TempDir::new().expect("fixture");
    let source = rootfs_fixture(fixture.path());
    let cas = &source.canonical_path;
    fs::set_permissions(cas.join("usr"), fs::Permissions::from_mode(0o3777)).unwrap();
    fs::set_permissions(cas.join("usr/bin"), fs::Permissions::from_mode(0o1777)).unwrap();
    for planted in ["etc/cron.d", "opt/x/y", "usr/share"] {
        fs::create_dir_all(cas.join(planted)).unwrap();
        fs::set_permissions(cas.join(planted), fs::Permissions::from_mode(0o777)).unwrap();
    }
    fs::set_permissions(cas, fs::Permissions::from_mode(0o777)).unwrap();
    let destination = fixture.path().join("run-root");
    fs::create_dir(&destination).expect("run root");

    let materialized =
        materialize_ephemeral_rootfs(&source, &destination).expect("materialize rootfs");

    let (dirs, files) = tree_shape(&materialized.canonical_path);
    assert_eq!(
        dirs,
        [
            (String::new(), 0o755),
            ("usr".to_string(), 0o755),
            ("usr/bin".to_string(), 0o755),
        ]
    );
    assert_eq!(
        files,
        [
            ("rootfs.manifest.json".to_string(), 0o644),
            ("usr/bin/probe".to_string(), 0o755)
        ]
    );
    verify_ephemeral_rootfs(&materialized).expect("the normalized copy verifies");
}

/// The manifest file's bytes are the digest; its mode in the CAS entry is
/// not, so the copy's is fixed at 0644 and any other is refused before VM
/// entry (execution-boundary review of 38ff59).
#[test]
fn the_manifest_files_mode_is_normalized_and_verified() {
    let _serial = common::serial();
    for cas_mode in [0o4777, 0o600, 0o1644] {
        let fixture = TempDir::new().expect("fixture");
        let source = rootfs_fixture(fixture.path());
        let manifest = source.canonical_path.join("rootfs.manifest.json");
        fs::set_permissions(&manifest, fs::Permissions::from_mode(cas_mode)).unwrap();
        let destination = fixture.path().join("run-root");
        fs::create_dir(&destination).expect("run root");
        let materialized =
            materialize_ephemeral_rootfs(&source, &destination).expect("materialize rootfs");
        let copied = materialized.canonical_path.join("rootfs.manifest.json");
        assert_eq!(
            fs::metadata(&copied).unwrap().permissions().mode() & 0o7777,
            0o644,
            "{cas_mode:o}"
        );
        fs::set_permissions(&copied, fs::Permissions::from_mode(cas_mode)).unwrap();
        let error = verify_ephemeral_rootfs(&materialized).expect_err("a re-moded manifest");
        assert!(
            error.detail.contains("manifest file mode"),
            "{cas_mode:o}: {error:?}"
        );
    }
}

/// One digest names one guest tree: two CAS entries with the same manifest
/// but different directory modes and planted directories give per-run
/// copies of the same shape.
#[test]
fn one_digest_materializes_one_guest_tree() {
    let _serial = common::serial();
    let shape = |widen: bool| {
        let fixture = TempDir::new().expect("fixture");
        let source = rootfs_fixture(fixture.path());
        if widen {
            fs::set_permissions(
                source.canonical_path.join("usr"),
                fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            fs::create_dir(source.canonical_path.join("tmp")).unwrap();
        }
        let destination = fixture.path().join("run-root");
        fs::create_dir(&destination).expect("run root");
        let materialized =
            materialize_ephemeral_rootfs(&source, &destination).expect("materialize rootfs");
        (
            source.digest.clone(),
            tree_shape(&materialized.canonical_path),
        )
    };
    let (plain_digest, plain) = shape(false);
    let (widened_digest, widened) = shape(true);
    assert_eq!(plain_digest, widened_digest);
    assert_eq!(plain, widened);
}

/// The per-run copy is re-verified before VM entry with its directories:
/// one planted or widened after materialization is refused by name.
#[test]
fn a_directory_changed_in_the_copy_is_refused_before_vm_entry() {
    let _serial = common::serial();
    for change in ["plant", "widen", "narrow-root"] {
        let fixture = TempDir::new().expect("fixture");
        let source = rootfs_fixture(fixture.path());
        let destination = fixture.path().join("run-root");
        fs::create_dir(&destination).expect("run root");
        let materialized =
            materialize_ephemeral_rootfs(&source, &destination).expect("materialize rootfs");
        let root = &materialized.canonical_path;
        match change {
            "plant" => fs::create_dir(root.join("usr/lib")).unwrap(),
            "widen" => {
                fs::set_permissions(root.join("usr"), fs::Permissions::from_mode(0o777)).unwrap()
            }
            _ => fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap(),
        }
        let error = verify_ephemeral_rootfs(&materialized).expect_err(change);
        assert!(
            error.detail.contains("directory"),
            "{change}: unexpected error: {error:?}"
        );
    }
}

/// A file the manifest does not list, in a directory it does not imply, is
/// still refused (not silently left out), as `DirectoryRootfsResolver`
/// refuses it.
#[test]
fn an_undeclared_file_in_a_planted_directory_is_refused() {
    let _serial = common::serial();
    let fixture = TempDir::new().expect("fixture");
    let source = rootfs_fixture(fixture.path());
    fs::create_dir_all(source.canonical_path.join("opt/x")).unwrap();
    fs::write(source.canonical_path.join("opt/x/payload"), b"undeclared").unwrap();
    let destination = fixture.path().join("run-root");
    fs::create_dir(&destination).expect("run root");

    let error = materialize_ephemeral_rootfs(&source, &destination)
        .expect_err("an undeclared file must be refused");
    assert!(
        error.detail.contains("opt/x/payload"),
        "unexpected error: {error:?}"
    );
}

#[test]
fn copied_bytes_are_reverified_against_the_requested_identity() {
    let _serial = common::serial();
    let fixture = TempDir::new().expect("fixture");
    let source = rootfs_fixture(fixture.path());
    fs::write(source.canonical_path.join("usr/bin/probe"), b"tampered")
        .expect("tamper source after resolution");
    let destination = fixture.path().join("run-root");
    fs::create_dir(&destination).expect("run root");

    let error = materialize_ephemeral_rootfs(&source, &destination)
        .expect_err("tampered copy must be rejected");

    assert!(
        error
            .detail
            .contains("rootfs content digest differs from manifest"),
        "unexpected error: {error:?}"
    );
}

#[test]
fn destination_tampering_is_rejected_before_vm_entry() {
    let _serial = common::serial();
    let fixture = TempDir::new().expect("fixture");
    let source = rootfs_fixture(fixture.path());
    let destination = fixture.path().join("run-root");
    fs::create_dir(&destination).expect("run root");
    let materialized =
        materialize_ephemeral_rootfs(&source, &destination).expect("materialize rootfs");
    fs::write(
        materialized.canonical_path.join("usr/bin/probe"),
        b"tampered-after-copy",
    )
    .expect("tamper copied rootfs");

    let error = verify_ephemeral_rootfs(&materialized)
        .expect_err("destination tampering must be rejected before VM entry");

    assert!(
        error
            .detail
            .contains("rootfs content digest differs from manifest"),
        "unexpected error: {error:?}"
    );
}

#[test]
fn materializer_rejects_symlinks_even_when_given_a_pre_resolved_path() {
    let _serial = common::serial();
    let fixture = TempDir::new().expect("fixture");
    let source = rootfs_fixture(fixture.path());
    symlink(
        source.canonical_path.join("usr/bin/probe"),
        source.canonical_path.join("usr/bin/probe-link"),
    )
    .expect("symlink fixture");
    let destination = fixture.path().join("run-root");
    fs::create_dir(&destination).expect("run root");

    let error =
        materialize_ephemeral_rootfs(&source, &destination).expect_err("symlink must be rejected");

    assert!(
        error.detail.contains("symbolic links are not supported"),
        "unexpected error: {error:?}"
    );
}

#[test]
fn materializer_requires_an_empty_destination() {
    let _serial = common::serial();
    let fixture = TempDir::new().expect("fixture");
    let source = rootfs_fixture(fixture.path());
    let destination = fixture.path().join("run-root");
    fs::create_dir(&destination).expect("run root");
    fs::write(destination.join("ambient"), b"must not survive").expect("destination fixture");

    let error = materialize_ephemeral_rootfs(&source, &destination)
        .expect_err("non-empty destination must be rejected");

    assert!(
        error
            .detail
            .contains("ephemeral rootfs destination must be empty"),
        "unexpected error: {error:?}"
    );
}

#[test]
fn materializer_rejects_special_files_without_blocking() {
    let _serial = common::serial();
    let fixture = TempDir::new().expect("fixture");
    let source = rootfs_fixture(fixture.path());
    let fifo = source.canonical_path.join("guest.fifo");
    let status = Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo failed: {status}");
    let destination = fixture.path().join("run-root");
    fs::create_dir(&destination).expect("run root");

    let error = materialize_ephemeral_rootfs(&source, &destination)
        .expect_err("socket must be rejected without blocking");

    assert!(
        error.detail.contains("non-regular filesystem entry"),
        "unexpected error: {error:?}"
    );
}

/// The links of the v2 fixture: an absolute one naming a host file, one
/// climbing far above the root, and a directory link the executable is
/// reached through.
const V2_LINKS: [(&str, &str); 3] = [
    ("bin", "usr/bin"),
    ("etc/passwd", "/etc/passwd"),
    ("etc/up", "../../../../../../.."),
];

/// A rootfs manifest v2 CAS entry (bead `ley-line-open-4f08ea`): `etc`,
/// `usr`, `usr/bin` (sticky, world-writable, as declared), the file
/// `usr/bin/probe`, and [`V2_LINKS`].
fn rootfs_fixture_v2(parent: &Path) -> ResolvedRootfs {
    let content = b"probe-v2";
    let mut spec = RootfsSpec::empty_v2();
    for (path, mode) in [("etc", 0o755), ("usr", 0o755), ("usr/bin", 0o1777)] {
        spec.directories.insert(path.into(), mode);
    }
    spec.files.insert(
        "usr/bin/probe".into(),
        FileSpec {
            mode: 0o755,
            blake3: blake3::hash(content).to_hex().to_string(),
        },
    );
    for (path, target) in V2_LINKS {
        spec.symlinks.insert(path.into(), target.into());
    }
    let manifest = spec.to_canonical_v2();
    let rootfs = parent.join("immutable-rootfs-v2");
    fs::create_dir_all(rootfs.join("usr/bin")).expect("rootfs directories");
    fs::create_dir(rootfs.join("etc")).expect("etc");
    fs::write(rootfs.join("usr/bin/probe"), content).expect("rootfs executable");
    fs::set_permissions(
        rootfs.join("usr/bin/probe"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("executable mode");
    for (path, target) in V2_LINKS {
        symlink(target, rootfs.join(path)).expect("rootfs link");
    }
    for (path, mode) in spec.directories.iter().rev() {
        fs::set_permissions(
            rootfs.join(path),
            fs::Permissions::from_mode(cas_directory_mode(*mode)),
        )
        .expect("directory mode");
    }
    fs::write(rootfs.join("rootfs.manifest.json"), &manifest).expect("rootfs manifest");
    ResolvedRootfs {
        digest: DigestRef {
            algorithm: "blake3-256".into(),
            value: blake3::hash(&manifest).to_hex().to_string(),
        },
        canonical_path: rootfs.canonicalize().expect("canonical rootfs"),
    }
}

/// Each run's copy recreates every link from the manifest's bytes and
/// follows none on the host: `etc/passwd` stays a link to `/etc/passwd`
/// (the host's file is never read into the copy), `etc/up` climbs nowhere,
/// and the declared directory modes, sticky included, are the copy's.
#[test]
fn links_are_recreated_verbatim_and_never_followed_on_the_host() {
    let _serial = common::serial();
    let fixture = TempDir::new().expect("fixture");
    let source = rootfs_fixture_v2(fixture.path());
    let destination = fixture.path().join("run-root");
    fs::create_dir(&destination).expect("run root");
    let materialized =
        materialize_ephemeral_rootfs(&source, &destination).expect("materialize rootfs");
    let root = &materialized.canonical_path;
    for (path, target) in V2_LINKS {
        let metadata = fs::symlink_metadata(root.join(path)).expect(path);
        assert!(metadata.file_type().is_symlink(), "{path} is a link");
        assert_eq!(
            fs::read_link(root.join(path)).unwrap(),
            Path::new(target),
            "{path}"
        );
    }
    let (directories, files) = tree_shape(root);
    assert!(
        directories.contains(&("usr/bin".to_string(), 0o1777)),
        "{directories:?}"
    );
    let names: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        names,
        [
            "bin",
            "etc/passwd",
            "etc/up",
            "rootfs.manifest.json",
            "usr/bin/probe"
        ],
        "the links, the manifest and the one file; nothing reached through a link"
    );
    verify_ephemeral_rootfs(&materialized).expect("the copy verifies");
}

/// A link changed in a run's copy after materialization is refused before
/// VM entry: retargeted, planted, turned into a file, or a file turned into
/// a link.
#[test]
fn a_link_changed_in_the_copy_is_refused_before_vm_entry() {
    let _serial = common::serial();
    for change in ["retarget", "plant", "link-to-file", "file-to-link"] {
        let fixture = TempDir::new().expect("fixture");
        let source = rootfs_fixture_v2(fixture.path());
        let destination = fixture.path().join("run-root");
        fs::create_dir(&destination).expect("run root");
        let materialized =
            materialize_ephemeral_rootfs(&source, &destination).expect("materialize rootfs");
        let root = &materialized.canonical_path;
        match change {
            "retarget" => {
                fs::remove_file(root.join("bin")).unwrap();
                symlink("/usr/bin", root.join("bin")).unwrap();
            }
            "plant" => symlink("/", root.join("etc/root")).unwrap(),
            "link-to-file" => {
                fs::remove_file(root.join("etc/passwd")).unwrap();
                fs::write(root.join("etc/passwd"), b"root::0:0::/:/bin/sh\n").unwrap();
            }
            _ => {
                fs::remove_file(root.join("usr/bin/probe")).unwrap();
                symlink("/bin/sh", root.join("usr/bin/probe")).unwrap();
            }
        }
        verify_ephemeral_rootfs(&materialized).expect_err(change);
    }
}

/// libkrun's macOS virtiofs (`LinuxComplete`) lets a host file's
/// `user.containers.override_stat` xattr decide the owner, mode and type
/// the guest sees, and no rootfs digest covers xattrs. The copy is made
/// with fresh files, directories and links, so an override planted on a
/// CAS entry never reaches a run (identity review of `ley-line-open-4f08ea`,
/// F7): this pins it against a change to a copy that carries xattrs
/// (`fs::copy`, `clonefile`).
#[test]
fn a_cas_entrys_extended_attributes_never_reach_the_copy() {
    let _serial = common::serial();
    let fixture = TempDir::new().expect("fixture");
    let source = rootfs_fixture_v2(fixture.path());
    const OVERRIDE: &str = "user.containers.override_stat";
    let planted = [
        source.canonical_path.join("usr/bin/probe"),
        source.canonical_path.join("usr/bin"),
    ];
    for path in &planted {
        match rustix::fs::setxattr(
            path,
            OVERRIDE,
            b"0:0:04755",
            rustix::fs::XattrFlags::empty(),
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::NOTSUP) => {
                eprintln!(
                    "SKIPPED (NOT a pass): {} holds no user extended attributes",
                    fixture.path().display()
                );
                return;
            }
            Err(error) => panic!("set {OVERRIDE} on {}: {error}", path.display()),
        }
        let mut names = [0_u8; 4096];
        let length = rustix::fs::listxattr(path, &mut names[..]).expect("list xattrs");
        assert!(String::from_utf8_lossy(&names[..length]).contains(OVERRIDE));
    }
    let destination = fixture.path().join("run-root");
    fs::create_dir(&destination).expect("run root");
    let materialized =
        materialize_ephemeral_rootfs(&source, &destination).expect("materialize rootfs");
    for relative in ["usr/bin/probe", "usr/bin", "usr", ""] {
        let path = materialized.canonical_path.join(relative);
        let mut names = [0_u8; 4096];
        let length = rustix::fs::listxattr(&path, &mut names[..]).expect("list xattrs");
        let names = String::from_utf8_lossy(&names[..length]);
        assert!(
            !names.contains(OVERRIDE),
            "/{relative} carries {OVERRIDE}: {names:?}"
        );
    }
}

/// A CAS entry built by anything but the importer, whose own manifest puts
/// a link at a guest mount point (`work -> usr/bin`, `proc -> etc`), is
/// refused by the resolver and by the materializer, so it never reaches a
/// VM (bead `ley-line-open-10b516`).
#[test]
fn a_hand_built_entry_with_a_link_at_a_mount_point_never_resolves() {
    let _serial = common::serial();
    for name in ["work", "proc"] {
        let fixture = TempDir::new().expect("fixture");
        let mut spec = RootfsSpec::empty_v2();
        spec.directories.insert("usr".into(), 0o755);
        spec.symlinks.insert(name.into(), "usr".into());
        let manifest = spec.to_canonical_v2();
        let digest = blake3::hash(&manifest).to_hex().to_string();
        let cas = fixture.path().join("cas");
        let root = cas.join(&digest);
        fs::create_dir_all(root.join("usr")).unwrap();
        symlink("usr", root.join(name)).unwrap();
        fs::write(root.join("rootfs.manifest.json"), &manifest).unwrap();
        let digest = DigestRef {
            algorithm: "blake3-256".into(),
            value: digest,
        };
        let error = DirectoryRootfsResolver::new(&cas)
            .resolve(&digest)
            .expect_err(name);
        assert!(
            error.detail.contains(&format!("/{name}")),
            "{name}: {error:?}"
        );
        let source = ResolvedRootfs {
            digest,
            canonical_path: root.canonicalize().unwrap(),
        };
        let destination = fixture.path().join("run-root");
        fs::create_dir(&destination).unwrap();
        materialize_ephemeral_rootfs(&source, &destination).expect_err(name);
    }
}

/// A CAS entry whose link was retargeted, or that holds a link the manifest
/// does not, never verifies, so it is never copied for a run.
#[test]
fn a_cas_entry_with_a_changed_link_is_never_materialized() {
    let _serial = common::serial();
    for change in ["retarget", "plant"] {
        let fixture = TempDir::new().expect("fixture");
        let source = rootfs_fixture_v2(fixture.path());
        let etc = source.canonical_path.join("etc");
        match change {
            "retarget" => {
                fs::remove_file(etc.join("passwd")).unwrap();
                symlink("/etc/master.passwd", etc.join("passwd")).unwrap();
            }
            _ => symlink("/", etc.join("root")).unwrap(),
        }
        let destination = fixture.path().join("run-root");
        fs::create_dir(&destination).expect("run root");
        let error = materialize_ephemeral_rootfs(&source, &destination).expect_err(change);
        assert!(error.detail.contains("link"), "{change}: {error:?}");
    }
}
