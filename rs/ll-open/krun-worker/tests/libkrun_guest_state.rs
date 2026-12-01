//! A microVM service keeps state across runs only through a confinement/v1
//! §2 `guestState` grant (bead `ley-line-open-e0e595`, GitHub #600).
//!
//! The acceptance test of the issue, through `KrunWorkerBackend`, the path a
//! daemon started with `--persistent-state-root` takes: a guest writes a file
//! under `/data`, the run ends and its per-run root is removed, and the next
//! run of the same document reads the file back. Without the operator's root
//! the same document is refused by name before a VM starts, and the rootfs
//! copy keeps nothing between runs.
//!
//! Synchronization is by event: each run's completion is
//! `Backend::wait_outcome`. Durations below only bound a failure.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use leyline_runtime::backends::libkrun::backend::{KrunWorkerBackend, KrunWorkerConfig};
use leyline_runtime::backends::libkrun::confinement::{GuestState, confinement_manifest};
use leyline_runtime::confinement::UnixSocketGrant;
use leyline_runtime::{
    Backend, BackendRunStatus, DigestRef, ErrorCode, ExecutionRequest, ResourceLimits,
};
use tempfile::TempDir;

#[path = "../../runtime/tests/common/mod.rs"]
mod common;
#[path = "../../runtime/tests/conformance/mod.rs"]
mod conformance;
mod hypervisor;

/// With argument `write`, writes and syncs `/data/service.db` and a file in
/// its own root; either way it prints what each holds (or the error kind),
/// then exits 0.
const STATE_GUEST: &str = r#"use std::io::Write;
fn show(path: &str) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => format!("{:?}", error.kind()),
    }
}
fn main() {
    if std::env::args().nth(1).as_deref() == Some("write") {
        for path in ["/data/service.db", "/root-scratch"] {
            let mut file = std::fs::File::create(path).unwrap();
            file.write_all(b"kept").unwrap();
            file.sync_all().unwrap();
        }
    }
    let mount = show("/proc/self/mounts")
        .lines()
        .find(|line| line.split(' ').nth(1) == Some("/data"))
        .map(|line| {
            let options = line.split(' ').nth(3).unwrap_or_default();
            let has = |flag: &str| options.split(',').any(|option| option == flag);
            format!("nosuid={},nodev={}", has("nosuid"), has("nodev"))
        })
        .unwrap_or_else(|| "absent".to_owned());
    println!(
        "state-probe: data={} root={} mount={mount}",
        show("/data/service.db"),
        show("/root-scratch")
    );
}
"#;

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    libkrunfw: PathBuf,
    rootfs: String,
    worker: PathBuf,
    runs: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new(libkrunfw: PathBuf) -> Self {
        let dir = TempDir::new().expect("fixture");
        let root = dir.path().canonicalize().expect("canonical fixture");
        let source = root.join("guest.rs");
        fs::write(&source, STATE_GUEST).expect("guest source");
        let staged = root.join("guest");
        hypervisor::compile_guest(&source, &staged);
        let bytes = fs::read(&staged).expect("guest bytes");
        let rootfs =
            conformance::publish_rootfs(&root.join("cas"), &[("bin/guest", &bytes, 0o755)]);
        let worker = hypervisor::worker_under_test(
            Path::new(env!("CARGO_BIN_EXE_leyline-krun-worker")),
            &root.join("worker"),
        );
        let (library_var, library_dir) = hypervisor::library_path_env(&libkrunfw);
        // SAFETY: the tests here are serialized and nothing else reads the
        // environment concurrently.
        unsafe { std::env::set_var(library_var, library_dir) };
        let runs = root.join("runs");
        fs::create_dir_all(&runs).expect("ephemeral root");
        // The operator provisions the root, owner-only, and the namespace.
        let state = root.join("state");
        fs::create_dir(&state).expect("state root");
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).expect("owner-only");
        fs::create_dir(state.join("service")).expect("the provisioned namespace");
        Self {
            _dir: dir,
            root,
            libkrunfw,
            rootfs,
            worker,
            runs,
            state,
        }
    }

    fn backend(&self, state_root: Option<&Path>) -> KrunWorkerBackend {
        let backend = KrunWorkerBackend::new(KrunWorkerConfig {
            worker: self.worker.clone(),
            cas_root: self.root.join("cas"),
            ephemeral_root: self.runs.clone(),
            runtime_files: vec![self.libkrunfw.clone()],
            devices: Vec::new(),
            ready_timeout: Duration::from_secs(30),
            tsi_hijack_inet: false,
        });
        match state_root {
            Some(root) => backend.with_persistent_state_root(root.to_path_buf()),
            None => backend,
        }
    }

    /// A request carrying the tier's base document plus `guestState`.
    fn request(&self, run_id: &str, arguments: &[&str]) -> ExecutionRequest {
        self.request_with(run_id, arguments, &[])
    }

    /// [`Self::request`] with §6 grants added.
    fn request_with(
        &self,
        run_id: &str,
        arguments: &[&str],
        sockets: &[UnixSocketGrant],
    ) -> ExecutionRequest {
        let manifest = sockets
            .iter()
            .cloned()
            .try_fold(
                confinement_manifest(std::slice::from_ref(&self.libkrunfw), &[], None)
                    .expect("the tier's base document")
                    .with_guest_state("service")
                    .expect("a namespace"),
                |manifest, grant| manifest.with_unix_socket(grant),
            )
            .expect("the run's document");
        // The guest's argv[1..]; argv[0] is its path.
        let argv = arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect();
        ExecutionRequest {
            run_id: run_id.to_owned(),
            replay_key: format!("{run_id}-replay"),
            rootfs: DigestRef {
                algorithm: "blake3-256".into(),
                value: self.rootfs.clone(),
            },
            executable: "bin/guest".into(),
            arguments: argv,
            public_environment: BTreeMap::new(),
            allowed_egress: Vec::new(),
            confinement_digest: manifest.confinement_digest().expect("digest"),
            confinement_manifest: Some(manifest.to_canonical_json().expect("canonical")),
            workspaces: Vec::new(),
            limits: ResourceLimits {
                wall_time_ms: 120_000,
                memory: leyline_runtime::MemoryLimits { limit: 256 << 20 },
                cpu: leyline_runtime::CpuLimits {
                    quota: 100_000,
                    period: 100_000,
                },
                ..ResourceLimits::default()
            },
        }
    }

    /// Run to completion; the guest's report line.
    fn run(&self, backend: &KrunWorkerBackend, run_id: &str, arguments: &[&str]) -> String {
        let request = self.request(run_id, arguments);
        backend
            .start(
                &request,
                leyline_runtime::ServedWorkspaces::none(),
                leyline_runtime::RunConnections::none(),
            )
            .expect("the guest starts");
        let outcome = backend.wait_outcome(run_id).expect("the run completes");
        assert_eq!(outcome.status, BackendRunStatus::Succeeded, "{outcome:?}");
        let output = outcome.output.expect("the run's guest output");
        output
            .stdout_tail
            .lines()
            .find_map(|line| line.split("state-probe: ").nth(1))
            .unwrap_or_else(|| panic!("no report: {output:?}"))
            .trim_end()
            .to_owned()
    }
}

/// #600 acceptance: a guest writes a file under `/data`, the run is cleaned
/// up (its per-run root is gone), and the next run of the same document
/// reads it back. The root filesystem keeps nothing, as before, and `/data`
/// is mounted nosuid and nodev (LLO libkrun patch 0018).
#[test]
fn a_file_written_under_data_is_read_back_by_the_next_run() {
    let _serial = common::serial();
    let Some(libkrunfw) = hypervisor::libkrunfw_or_skip() else {
        return;
    };
    if !cfg!(target_os = "macos") {
        return;
    }
    let fixture = Fixture::new(libkrunfw);
    let backend = fixture.backend(Some(&fixture.state));

    assert_eq!(
        fixture.run(&backend, "state-write", &["write"]),
        "data=kept root=kept mount=nosuid=true,nodev=true"
    );
    assert_eq!(
        conformance::run_roots(&fixture.runs),
        0,
        "the first run's root outlived it"
    );
    assert_eq!(
        fixture.run(&backend, "state-read", &[]),
        "data=kept root=NotFound mount=nosuid=true,nodev=true"
    );
    assert_eq!(
        fs::read_to_string(fixture.state.join("service/service.db")).unwrap(),
        "kept"
    );
}

/// Without the operator's state root the same signed document is refused by
/// name before a VM starts, and no run root is left behind.
#[test]
fn guest_state_without_a_state_root_is_refused_by_name() {
    let _serial = common::serial();
    let Some(libkrunfw) = hypervisor::libkrunfw_or_skip() else {
        return;
    };
    if !cfg!(target_os = "macos") {
        return;
    }
    let fixture = Fixture::new(libkrunfw);
    let backend = fixture.backend(None);
    let request = fixture.request("state-unprovisioned", &[]);
    let error = backend
        .start(
            &request,
            leyline_runtime::ServedWorkspaces::none(),
            leyline_runtime::RunConnections::none(),
        )
        .expect_err("a guestState run with no state root must not start");
    assert_eq!(error.code, ErrorCode::NotProvisioned, "{error}");
    assert!(error.detail.contains("--persistent-state-root"), "{error}");
    assert_eq!(conformance::run_roots(&fixture.runs), 0);
}

/// The state root is decided before the run's rootfs is copied: a namespace
/// another VM holds, and a §6 socket beneath the root, are refused by name
/// and leave no run root behind.
#[test]
fn a_refused_guest_state_leaves_no_run_root() {
    let _serial = common::serial();
    let Some(libkrunfw) = hypervisor::libkrunfw_or_skip() else {
        return;
    };
    if !cfg!(target_os = "macos") {
        return;
    }
    let fixture = Fixture::new(libkrunfw);
    let backend = fixture.backend(Some(&fixture.state));
    let none = || {
        (
            leyline_runtime::ServedWorkspaces::none(),
            leyline_runtime::RunConnections::none(),
        )
    };

    // Another VM's lease, held here as its worker would hold it.
    let held = GuestState::open(Some(&fixture.state), "service").expect("the lease");
    let (workspaces, connections) = none();
    let error = backend
        .start(&fixture.request("state-busy", &[]), workspaces, connections)
        .expect_err("a held namespace");
    assert_eq!(error.code, ErrorCode::ResourceConflict, "{error}");
    assert!(error.detail.contains("already in use"), "{error}");
    assert_eq!(conformance::run_roots(&fixture.runs), 0);
    drop(held);

    let beneath = fixture.state.join("service/db.sock");
    let (workspaces, connections) = none();
    let error = backend
        .start(
            &fixture.request_with(
                "state-socket",
                &[],
                &[UnixSocketGrant::bind(beneath.display().to_string())],
            ),
            workspaces,
            connections,
        )
        .expect_err("a socket beneath the state root");
    assert!(error.detail.contains("guest state root"), "{error}");
    assert_eq!(conformance::run_roots(&fixture.runs), 0);
    assert!(
        !beneath.exists(),
        "nothing was bound beneath the state root"
    );
}
