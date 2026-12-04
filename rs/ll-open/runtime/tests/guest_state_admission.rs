//! What the operator's guest state root admits (bead `ley-line-open-e0e595`).
//!
//! Its own test binary, on purpose: a `guestState` lease is an `flock` on the
//! namespace directory, and the kernel keeps it while any process holds the
//! descriptor. A test in the same process that forks a child (the library's
//! spawn tests do) lets that child inherit the descriptor until it execs, so
//! a lease dropped here could still be held there. Nothing in this binary
//! forks.

#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use leyline_runtime::ErrorCode;
use leyline_runtime::backends::libkrun::confinement::{
    GuestState, admit_guest_state, refuse_sockets_under_state_root,
};
use leyline_runtime::confinement::{ConfinementManifest, UnixSocketGrant};
use tempfile::TempDir;

/// An owner-only state root holding the namespace `service` and a link
/// `linked` to it.
fn state_root() -> (TempDir, PathBuf) {
    let fixture = TempDir::new().unwrap();
    let root = fixture.path().canonicalize().unwrap().join("state");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(root.join("service")).unwrap();
    std::os::unix::fs::symlink(root.join("service"), root.join("linked")).unwrap();
    (fixture, root)
}

/// Each way the state directory can be wrong is refused by name before
/// anything is mounted, and a held namespace refuses a second lease until
/// its holder drops it.
#[test]
fn a_guest_state_directory_is_leased_once_and_refused_by_name_otherwise() {
    let (_fixture, root) = state_root();

    let error = GuestState::open(None, "service").unwrap_err();
    assert_eq!(error.code, ErrorCode::NotProvisioned);
    assert!(error.detail.contains("--persistent-state-root"), "{error}");
    let error = GuestState::open(Some(&root), "absent").unwrap_err();
    assert_eq!(error.code, ErrorCode::NotProvisioned);
    assert!(error.detail.contains("\"absent\""), "{error}");
    let error = GuestState::open(Some(&root), "linked").unwrap_err();
    assert!(
        error.detail.contains("not a provisioned directory"),
        "{error}"
    );

    let held = GuestState::open(Some(&root), "service").unwrap();
    assert_eq!(held.path(), root.join("service"));
    let busy = GuestState::open(Some(&root), "service").unwrap_err();
    assert_eq!(busy.code, ErrorCode::ResourceConflict);
    assert!(
        busy.retryable && busy.detail.contains("already in use"),
        "{busy}"
    );
    drop(held);
    drop(GuestState::open(Some(&root), "service").expect("free once the holder is gone"));

    fs::set_permissions(&root, fs::Permissions::from_mode(0o770)).unwrap();
    let error = GuestState::open(Some(&root), "service").unwrap_err();
    assert!(error.detail.contains("writable by no one else"), "{error}");
}

fn with_sockets(grants: &[UnixSocketGrant], guest_state: bool) -> ConfinementManifest {
    let base = if guest_state {
        ConfinementManifest::new()
            .with_guest_state("service")
            .unwrap()
    } else {
        ConfinementManifest::new()
    };
    grants
        .iter()
        .cloned()
        .try_fold(base, |manifest, grant| manifest.with_unix_socket(grant))
        .unwrap()
}

/// On a daemon with a state root, no run's §6 socket may lie beneath it,
/// whether or not that run is granted `guestState`: another run's guest
/// could replace it through `/data`. Beneath means as written (a namespace
/// not provisioned yet), through a link, case-folded, or as a directory
/// grant; a sibling of the root with a shared prefix is not beneath it.
#[test]
fn no_run_may_hold_a_socket_beneath_the_state_root() {
    let (fixture, root) = state_root();
    let outside = fixture.path().canonicalize().unwrap().join("elsewhere");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&root, outside.join("to-state")).unwrap();
    let beneath: Vec<String> = vec![
        format!("{}/service/db.sock", root.display()),
        format!("{}/not-yet/db.sock", root.display()),
        format!("{}/to-state/service/db.sock", outside.display()),
        format!("{}/SERVICE/db.sock", root.display()),
        format!("{}/service/", root.display()),
        format!("{}/", root.display()),
    ];
    for guest_state in [false, true] {
        for path in &beneath {
            for grant in [
                UnixSocketGrant::connect(path.as_str()),
                UnixSocketGrant::bind(path.as_str()),
            ] {
                let manifest = with_sockets(std::slice::from_ref(&grant), guest_state);
                let error = admit_guest_state(&manifest, Some(&root))
                    .err()
                    .unwrap_or_else(|| panic!("{path} (guestState {guest_state}) was admitted"));
                assert!(
                    error.detail.contains(path.as_str()) && error.detail.contains("state root"),
                    "{error}"
                );
            }
        }
        let fine = format!("{}/db.sock", outside.display());
        let sibling = format!("{}-other/db.sock", root.display());
        let manifest = with_sockets(
            &[
                UnixSocketGrant::connect(fine.as_str()),
                UnixSocketGrant::connect(sibling.as_str()),
            ],
            guest_state,
        );
        let admitted = admit_guest_state(&manifest, Some(&root)).expect("nothing beneath the root");
        assert_eq!(admitted.is_some(), guest_state);
    }
    // Without a state root there is nothing to be beneath, and a document
    // without guestState takes no lease.
    let manifest = with_sockets(&[UnixSocketGrant::connect(beneath[0].as_str())], false);
    assert!(admit_guest_state(&manifest, None).unwrap().is_none());
    refuse_sockets_under_state_root(Path::new("/nonexistent-root"), &[]).unwrap();
}
