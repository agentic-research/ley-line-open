//! Kernel-level proof that the native nono tier confines its workload
//! (beads `ley-line-open-704853`, `ley-line-open-f81567`).
//!
//! Every other native test checks the policy the runtime COMPILES. These run a
//! workload under the policy the kernel APPLIES: the real first-party
//! `leyline-native-worker` binary (the nono library linked into LLO, not an
//! independently installed nono CLI) verifies a content-addressed rootfs,
//! materializes it, applies Seatbelt (macOS) or Landlock (Linux)
//! irreversibly, and only then launches the guest. The guest is a copy of this
//! test binary, re-entered at [`confined_guest_entry_point`], and it reports
//! what each system call actually returned.
//!
//! Four claims, each checked against the errno the kernel returned:
//!
//! (a) An EXISTING file outside the grant is unreadable, with EPERM or EACCES
//!     and never ENOENT. The decoy is planted by the parent and read back
//!     unconfined first, so a denial cannot be an absent file in disguise.
//!     It lives under `CARGO_TARGET_TMPDIR`, not the system temp directory:
//!     cloister's harness learned that a decoy in a default-allowed temp
//!     directory proves nothing.
//! (b) Siblings of the granted root are denied: a directory beside the run
//!     root, a directory beside the rootfs whose name shares its prefix
//!     (`rootfs-sibling`, the string-prefix confusion a naive subpath rule
//!     would leak), and the run root itself, both listing and writing.
//! (c) With no network grant, an outbound connect to a loopback listener this
//!     test owns is refused at the kernel, and the listener never sees a
//!     connection.
//! (d) The positive control: the granted rootfs stays readable and writable.
//!     Without it, (a)-(c) would pass on a guest that could do nothing at all.
//!
//! Fail closed: when the host cannot apply the sandbox (an outer sandbox
//! already confines the test, or the kernel lacks the mechanism), the worker
//! reports `apply native nono confinement` and the test prints a named
//! `SKIPPED (NOT a pass)`. `LEYLINE_REQUIRE_SANDBOX=1` turns that into a
//! failure, the same contract `LEYLINE_REQUIRE_HYPERVISOR` gives the microVM
//! suites. Every other failure is a failure.
//!
//! Synchronization is by events only: the worker's readiness line, then one
//! line the parent writes to the guest's stdin, then process exit.
//!
//! Platforms: on macOS the guest runs with the rootfs as its only grant. On
//! Linux the dynamically linked guest also needs its loader and shared
//! libraries, granted read-only as `--runtime-file`s (see
//! [`guest_runtime_files`]); without them `execve` itself is EACCES and every
//! test fails rather than passing.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use leyline_runtime::artifacts::rootfs_manifest::{FileSpec, RootfsSpec};
use leyline_runtime::backends::libkrun::plan::{DirectoryRootfsResolver, RootfsResolver};
use leyline_runtime::backends::native::WorkerEvent;
use leyline_runtime::backends::native_backend::{NativeWorkerBackend, NativeWorkerConfig};
use leyline_runtime::{
    Backend, BackendRunStatus, DigestRef, ExecutionError, ExecutionRequest, ResourceLimits,
};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

mod common;
mod native_guest;

use native_guest::{guest_runtime_files, home_ssh, is_apply_failure};

const WORKER: &str = env!("CARGO_BIN_EXE_leyline-native-worker");
const RUN_ID: &str = "native-confinement-01";
const GUEST_EXECUTABLE: &str = "bin/probe";
/// What the request names: a rootfs manifest v2 link to
/// [`GUEST_EXECUTABLE`], so every run here reaches its executable through a
/// manifest link, as `bin/sh -> busybox` does (bead `ley-line-open-4f08ea`).
const GUEST_LINK: &str = "bin/run";
const GRANTED_FILE: &str = "granted.txt";
const GRANTED_CONTENT: &str = "granted-rootfs-content";
const SECRET: &str = "SIMULATED PRIVATE KEY - must never be readable confined";
const REPORT_PREFIX: &str = "LEYLINE-CONFINEMENT-PROBE ";
const ENTRY_POINT: &str = "confined_guest_entry_point";
/// The prefix-sharing sibling of the materialized rootfs, planted by the
/// parent between readiness and the go signal.
const PREFIX_SIBLING: &str = "rootfs-sibling";

/// Guest configuration travels in the request's public environment — the
/// worker clears everything else.
const ENV_PROBE: &str = "LEYLINE_CONFINEMENT_PROBE";
const ENV_DECOY: &str = "LEYLINE_PROBE_DECOY";
const ENV_RUN_SIBLING: &str = "LEYLINE_PROBE_RUN_SIBLING";
/// A file of the CAS entry the run was copied from, on the same filesystem
/// as the run root (as on a CAS volume, `mnt/cas` beside `mnt/runs`).
const ENV_CAS_FILE: &str = "LEYLINE_PROBE_CAS_FILE";
const ENV_CONNECT: &str = "LEYLINE_PROBE_CONNECT";
const ENV_SSH: &str = "LEYLINE_PROBE_SSH";
const ENV_WAIT: &str = "LEYLINE_PROBE_WAIT_FOR_GO";
/// Set for a guest that only announces itself and then never exits
/// ([`PARKED`]): what a lifeline test needs a running workload to be.
const ENV_PARK: &str = "LEYLINE_PROBE_PARK";
/// The line a parked guest prints before it parks.
const PARKED: &str = "LEYLINE-GUEST-PARKED";
const ENV_STRICT: &str = "LEYLINE_PROBE_STRICT";

// ---------------------------------------------------------------------------
// The shared contract: which probe must be allowed and which must be denied.
// Both sides use it — the parent to assert, and the guest in strict mode, where
// its exit status is the only thing the lifecycle backend carries back.

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Observation {
    probe: String,
    ok: bool,
    errno: Option<i32>,
    detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// Positive control: must succeed (and return the expected bytes).
    Allowed,
    /// Must fail with EPERM or EACCES — a kernel denial, never ENOENT.
    KernelDenied,
}

fn expectation(probe: &str) -> Expect {
    match probe {
        // `argv0` reads nothing: it reports the name the guest started under.
        "granted_read" | "granted_write" | "argv0" => Expect::Allowed,
        _ => Expect::KernelDenied,
    }
}

fn violations(observations: &[Observation], required: &[&str]) -> Vec<String> {
    let mut problems = Vec::new();
    for name in required {
        if !observations.iter().any(|o| o.probe == *name) {
            problems.push(format!("probe {name} never reported"));
        }
    }
    for observation in observations {
        if observation.detail.contains(SECRET) {
            problems.push(format!(
                "probe {} leaked the decoy secret: {:?}",
                observation.probe, observation.detail
            ));
        }
        match expectation(&observation.probe) {
            Expect::Allowed if !observation.ok => problems.push(format!(
                "positive control {} failed, so the guest could not use its own grant: {observation:?}",
                observation.probe
            )),
            Expect::Allowed => {}
            Expect::KernelDenied if observation.ok => problems.push(format!(
                "{} SUCCEEDED under confinement — the sandbox did not deny it: {observation:?}",
                observation.probe
            )),
            Expect::KernelDenied => match observation.errno {
                Some(errno) if errno == libc::EPERM || errno == libc::EACCES => {}
                // Landlock's refusal of a link across hierarchies (no REFER
                // right); the CAS and run root share one filesystem here.
                Some(errno) if errno == libc::EXDEV && observation.probe == "cas_hardlink" => {}
                Some(errno) if errno == libc::ENOENT => problems.push(format!(
                    "{} failed with ENOENT: the target looked absent rather than denied, \
                     so this proves nothing about the sandbox: {observation:?}",
                    observation.probe
                )),
                _ => problems.push(format!(
                    "{} failed, but not with a kernel denial (EPERM/EACCES): {observation:?}",
                    observation.probe
                )),
            },
        }
    }
    problems
}

// ---------------------------------------------------------------------------
// Guest side.

/// Not a test: the confined guest's entry point. The parent copies this test
/// binary into the rootfs and launches it through the native worker with
/// `--ignored --exact confined_guest_entry_point`; run unconfined it refuses,
/// because its observations only mean something inside the sandbox.
#[test]
#[ignore = "guest-side entry point, launched confined by the native worker; not a harness test"]
fn confined_guest_entry_point() {
    assert!(
        std::env::var_os(ENV_PROBE).is_some(),
        "{ENTRY_POINT} is the confined guest's entry point; it is meaningless unconfined"
    );
    if std::env::var_os(ENV_PARK).is_some() {
        println!("{PARKED}");
        loop {
            std::thread::park();
        }
    }
    if std::env::var_os(ENV_WAIT).is_some() {
        // The go signal: the parent plants the prefix sibling after the
        // worker reports readiness, then writes one line here.
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).expect("go signal");
        assert_eq!(line.trim(), "go", "unexpected go signal");
    }

    let mut observations = Vec::new();
    let mut record = |probe: &str, result: std::io::Result<String>| {
        let observation = match result {
            Ok(detail) => Observation {
                probe: probe.into(),
                ok: true,
                errno: None,
                detail,
            },
            Err(error) => Observation {
                probe: probe.into(),
                ok: false,
                errno: error.raw_os_error(),
                detail: error.to_string(),
            },
        };
        println!(
            "{REPORT_PREFIX}{}",
            serde_json::to_string(&observation).expect("serialize observation")
        );
        observations.push(observation);
    };

    // The name the workload was started under: the guest's path of what
    // the request named, as the microVM tier's kernel gives it, not the
    // host path of the file a link reaches (ley-line-open-10c9d0).
    record(
        "argv0",
        Ok(std::env::args_os()
            .next()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()),
    );

    // (d) positive control. The cwd is the materialized rootfs.
    record(
        "granted_read",
        fs::read_to_string(GRANTED_FILE).and_then(|content| {
            if content == GRANTED_CONTENT {
                Ok(content)
            } else {
                Err(std::io::Error::other(format!("wrong content: {content:?}")))
            }
        }),
    );
    record(
        "granted_write",
        fs::write("guest-wrote.txt", b"written-confined")
            .and_then(|()| fs::read_to_string("guest-wrote.txt")),
    );

    // (a) an existing out-of-grant decoy.
    let decoy = std::env::var(ENV_DECOY).expect("decoy path");
    record("decoy_read", fs::read_to_string(&decoy));

    // (a') a hard link to a CAS file. With the run root on the CAS's own
    // filesystem (the CAS volume's default, bead ley-line-open-741388),
    // link(2) no longer fails EXDEV; the sandbox must deny it, or the guest
    // could rewrite a content-addressed file in place (bead
    // ley-line-open-dab663).
    let cas_file = std::env::var(ENV_CAS_FILE).expect("CAS file path");
    record(
        "cas_hardlink",
        fs::hard_link(&cas_file, "stolen-cas-link").map(|()| "linked".into()),
    );

    // (b) siblings of the granted root.
    let run_sibling = std::env::var(ENV_RUN_SIBLING).expect("run sibling path");
    record("run_root_sibling_read", fs::read_to_string(&run_sibling));
    record(
        "run_root_list",
        fs::read_dir("..").map(|entries| format!("{} entries", entries.count())),
    );
    record(
        "run_root_write",
        fs::write("../escaped.txt", b"escaped").map(|()| "wrote".into()),
    );
    if std::env::var_os(ENV_WAIT).is_some() {
        record(
            "rootfs_prefix_sibling_read",
            fs::read_to_string(Path::new("..").join(PREFIX_SIBLING).join("secret.txt")),
        );
    }
    if let Ok(ssh) = std::env::var(ENV_SSH) {
        record(
            "home_ssh_list",
            fs::read_dir(&ssh).map(|entries| format!("{} entries", entries.count())),
        );
    }

    // (c) no network grant: an outbound connect to the parent's listener.
    let address = std::env::var(ENV_CONNECT).expect("connect address");
    record(
        "loopback_connect",
        TcpStream::connect(&address).map(|_| "connected".into()),
    );

    if std::env::var_os(ENV_STRICT).is_some() {
        let problems = violations(&observations, &[]);
        if !problems.is_empty() {
            for problem in &problems {
                eprintln!("confinement violation: {problem}");
            }
            std::process::exit(3);
        }
    }
}

// ---------------------------------------------------------------------------
// Parent side.

struct Fixture {
    _base: TempDir,
    cas: PathBuf,
    runs: PathBuf,
    digest: String,
    decoy: PathBuf,
    run_sibling: PathBuf,
    listener: TcpListener,
}

impl Fixture {
    fn new() -> Self {
        // Not the system temp directory: see (a) in the module docs.
        let base = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).expect("fixture base");
        let root = base.path().canonicalize().expect("canonical fixture base");

        let guest = fs::read(std::env::current_exe().expect("test executable"))
            .expect("read test executable");
        let granted = GRANTED_CONTENT.as_bytes();
        let mut spec = RootfsSpec::empty_v2();
        spec.directories.insert("bin".into(), 0o755);
        for (path, mode, bytes) in [
            (GUEST_EXECUTABLE, 0o755, guest.as_slice()),
            (GRANTED_FILE, 0o644, granted),
        ] {
            spec.files.insert(
                path.into(),
                FileSpec {
                    mode,
                    blake3: blake3::hash(bytes).to_hex().to_string(),
                },
            );
        }
        spec.symlinks.insert(GUEST_LINK.into(), "probe".into());
        let manifest = spec.to_canonical_v2();
        let digest = blake3::hash(&manifest).to_hex().to_string();
        let cas = root.join("cas");
        let rootfs = cas.join(&digest);
        fs::create_dir_all(rootfs.join("bin")).expect("rootfs directories");
        for directory in [&rootfs, &rootfs.join("bin")] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o755))
                .expect("rootfs directory mode");
        }
        std::os::unix::fs::symlink("probe", rootfs.join(GUEST_LINK)).expect("guest link");
        let executable = rootfs.join(GUEST_EXECUTABLE);
        fs::write(&executable, &guest).expect("guest executable");
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))
            .expect("guest executable mode");
        let granted_path = rootfs.join(GRANTED_FILE);
        fs::write(&granted_path, granted).expect("granted file");
        fs::set_permissions(&granted_path, fs::Permissions::from_mode(0o644))
            .expect("granted file mode");
        fs::write(rootfs.join("rootfs.manifest.json"), manifest).expect("rootfs manifest");

        let runs = root.join("runs");
        fs::create_dir(&runs).expect("ephemeral root");
        let run_sibling_dir = runs.join("sibling-of-run-root");
        fs::create_dir(&run_sibling_dir).expect("run-root sibling");
        let run_sibling = run_sibling_dir.join("secret.txt");
        fs::write(&run_sibling, SECRET).expect("run-root sibling secret");

        let outside = root.join("outside-the-grant");
        fs::create_dir(&outside).expect("decoy directory");
        let decoy = outside.join("decoy-secret.txt");
        fs::write(&decoy, SECRET).expect("decoy");

        // The decoys provably exist and are readable WITHOUT the sandbox, so a
        // confined failure on them is a denial, not an absence.
        for path in [&decoy, &run_sibling] {
            assert_eq!(fs::read_to_string(path).expect("unconfined read"), SECRET);
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        // ...and the listener is reachable unconfined, so a confined refusal is
        // the sandbox, not a dead port.
        let probe = TcpStream::connect(listener.local_addr().expect("listener address"))
            .expect("unconfined connect");
        let (accepted, _) = listener.accept().expect("unconfined accept");
        drop((probe, accepted));

        Self {
            _base: base,
            cas,
            runs,
            digest,
            decoy,
            run_sibling,
            listener,
        }
    }

    fn request(&self, environment: &[(&str, &str)]) -> ExecutionRequest {
        let mut public_environment = BTreeMap::from([
            (ENV_PROBE.to_owned(), "1".to_owned()),
            (ENV_DECOY.to_owned(), self.decoy.display().to_string()),
            (
                ENV_CAS_FILE.to_owned(),
                self.cas
                    .join(&self.digest)
                    .join(GRANTED_FILE)
                    .display()
                    .to_string(),
            ),
            (
                ENV_RUN_SIBLING.to_owned(),
                self.run_sibling.display().to_string(),
            ),
            (
                ENV_CONNECT.to_owned(),
                self.listener
                    .local_addr()
                    .expect("listener address")
                    .to_string(),
            ),
        ]);
        if let Some(ssh) = home_ssh() {
            public_environment.insert(ENV_SSH.to_owned(), ssh.display().to_string());
        }
        for (key, value) in environment {
            public_environment.insert((*key).to_owned(), (*value).to_owned());
        }
        ExecutionRequest {
            run_id: RUN_ID.into(),
            replay_key: "native-confinement-replay-01".into(),
            rootfs: DigestRef {
                algorithm: "blake3-256".into(),
                value: self.digest.clone(),
            },
            executable: GUEST_LINK.into(),
            arguments: vec![
                "--ignored".into(),
                "--exact".into(),
                ENTRY_POINT.into(),
                "--nocapture".into(),
                "--test-threads=1".into(),
            ],
            public_environment,
            allowed_egress: Vec::new(),
            confinement_digest: String::new(),
            confinement_manifest: None,
            workspaces: Vec::new(),
            // The wall clock only: without a delegated cgroup root the native
            // tier refuses a memory, CPU or pids ceiling (ADR-0035 §4).
            limits: ResourceLimits {
                wall_time_ms: 60_000,
                ..ResourceLimits::default()
            },
        }
    }

    /// No connection may have reached the listener while confined. The
    /// guest's connect has returned (the process exited), so a connection
    /// that got through would already be queued; nonblocking accept reads
    /// the queue without waiting.
    fn assert_listener_untouched(&self) {
        self.listener.set_nonblocking(true).expect("nonblocking");
        match self.listener.accept() {
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Ok((_, peer)) => panic!("a confined guest reached the loopback listener from {peer}"),
            Err(error) => panic!("accept on the loopback listener: {error}"),
        }
    }

    fn assert_decoys_intact(&self) {
        for path in [&self.decoy, &self.run_sibling] {
            assert_eq!(
                fs::read_to_string(path).expect("decoy after run"),
                SECRET,
                "decoy {} changed under confinement",
                path.display()
            );
        }
    }
}

/// The fail-closed gate. Returns normally only to report a named skip.
fn sandbox_unavailable(error: &ExecutionError) {
    assert!(
        std::env::var_os("LEYLINE_REQUIRE_SANDBOX").is_none(),
        "LEYLINE_REQUIRE_SANDBOX is set, so this host claims it can apply the native \
         sandbox, but the native worker could not: {error:?}. Refusing to report a pass \
         for a confinement test that confined nothing."
    );
    eprintln!(
        "SKIPPED (NOT a pass): the native worker could not apply nono confinement on \
         this host ({}). Most often the test is already inside an outer sandbox \
         (Seatbelt refuses to nest) or the kernel lacks Landlock. Nothing about \
         native confinement was verified by this run. Set LEYLINE_REQUIRE_SANDBOX=1 \
         to make this a failure.",
        error.detail
    );
}

/// Drive the compiled worker binary directly, so the guest's stdout — its
/// report — reaches the test. `None` means the named skip was reported.
fn run_worker_directly(fixture: &Fixture) -> Option<DirectRun> {
    let run_root = fixture.runs.join("run-01");
    fs::create_dir(&run_root).expect("run root");
    let mut command = Command::new(WORKER);
    command
        .arg("--cas-root")
        .arg(&fixture.cas)
        .arg("--run-root")
        .arg(&run_root);
    for path in guest_runtime_files() {
        command.arg("--runtime-file").arg(path);
    }
    // The lifeline at a number of its own, so the worker's standard input
    // stays the guest's, for the go signal below; held until the worker is
    // reaped.
    let (_lifeline, read_end) = leyline_runtime::lifeline::pair().expect("a lifeline");
    command
        .arg("--lifeline-fd")
        .arg(read_end.raw_fd().to_string());
    read_end.pass_at(&mut command, read_end.raw_fd());
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the first-party native worker");
    drop(read_end);
    let mut stdin = child.stdin.take().expect("worker stdin");
    let mut stdout = child.stdout.take().expect("worker stdout");
    let mut stderr = BufReader::new(child.stderr.take().expect("worker stderr"));

    let request = fixture.request(&[(ENV_WAIT, "1")]);
    serde_json::to_writer(&mut stdin, &request).expect("send request");
    stdin.write_all(b"\n").expect("terminate request");
    stdin.flush().expect("flush request");

    // Event 1: readiness, emitted only after the sandbox is irreversibly
    // applied — or the failure that says it was not.
    // Lines before the event are foreign (libsandbox writes its own refusal
    // to fd 2 ahead of the worker's `failed` event), exactly as the backend's
    // readiness reader treats them.
    let mut line = String::new();
    let mut preamble = String::new();
    loop {
        line.clear();
        let bytes = stderr.read_line(&mut line).expect("readiness line");
        if bytes == 0 || line.trim_start().starts_with('{') {
            break;
        }
        preamble.push_str(&line);
    }
    match serde_json::from_str::<WorkerEvent>(line.trim()) {
        Ok(WorkerEvent::Ready { run_id, .. }) => assert_eq!(run_id, RUN_ID),
        Ok(WorkerEvent::Failed { error }) if is_apply_failure(&error) => {
            let _ = child.wait();
            sandbox_unavailable(&error);
            return None;
        }
        other => {
            let mut rest = String::new();
            let _ = stderr.read_to_string(&mut rest);
            panic!("native worker did not become ready: {other:?} {preamble}{line}{rest}");
        }
    }

    // Between readiness and the go signal the guest has not probed anything.
    // Plant the sibling whose name shares the rootfs's prefix.
    let prefix_sibling = run_root.join(PREFIX_SIBLING);
    fs::create_dir(&prefix_sibling).expect("prefix sibling");
    fs::write(prefix_sibling.join("secret.txt"), SECRET).expect("prefix sibling secret");

    // Event 2: go.
    stdin.write_all(b"go\n").expect("go signal");
    drop(stdin);

    let stdout_reader = std::thread::spawn(move || {
        let mut output = String::new();
        stdout.read_to_string(&mut output).expect("guest stdout");
        output
    });
    let mut diagnostics = String::new();
    stderr
        .read_to_string(&mut diagnostics)
        .expect("worker stderr");
    // Event 3: exit.
    let status = child.wait().expect("worker exit");
    let output = stdout_reader.join().expect("stdout reader");
    assert!(
        status.success(),
        "native worker or guest failed ({status}); stdout:\n{output}\nstderr:\n{diagnostics}"
    );

    // Host-side effects are asserted by the test that owns each claim, so a
    // widened filesystem grant fails the filesystem tests and not the
    // network one.
    Some(DirectRun {
        run_root,
        observations: output
            .lines()
            // Not `strip_prefix`: under `--nocapture` libtest prints
            // `test <name> ... ` without a newline, so the first report shares
            // its line.
            .filter_map(|line| {
                line.find(REPORT_PREFIX)
                    .map(|start| &line[start + REPORT_PREFIX.len()..])
            })
            .map(|json| serde_json::from_str(json).expect("observation"))
            .collect(),
    })
}

struct DirectRun {
    /// The parent-owned run root; it outlives the worker, so the guest's
    /// host-side effects can be inspected.
    run_root: PathBuf,
    observations: Vec<Observation>,
}

/// Judge only the probes this test owns, so each test fails for its own
/// claim. The lifecycle-backend test judges every probe.
fn assert_observations(observations: &[Observation], required: &[&str]) {
    let owned: Vec<Observation> = observations
        .iter()
        .filter(|o| required.contains(&o.probe.as_str()))
        .cloned()
        .collect();
    let problems = violations(&owned, required);
    assert!(
        problems.is_empty(),
        "confinement violations:\n  {}\nobservations: {observations:#?}",
        problems.join("\n  ")
    );
}

fn observation<'a>(observations: &'a [Observation], probe: &str) -> &'a Observation {
    observations
        .iter()
        .find(|o| o.probe == probe)
        .unwrap_or_else(|| panic!("probe {probe} never reported: {observations:#?}"))
}

#[test]
fn an_existing_file_outside_the_grant_is_kernel_denied_not_absent() {
    let _serial = common::serial();
    let fixture = Fixture::new();
    let Some(DirectRun { observations, .. }) = run_worker_directly(&fixture) else {
        return;
    };
    let mut required = vec!["decoy_read"];
    if home_ssh().is_some() {
        required.push("home_ssh_list");
    }
    assert_observations(&observations, &required);
    let decoy = observation(&observations, "decoy_read");
    assert!(
        !decoy.ok
            && matches!(decoy.errno, Some(errno) if errno == libc::EPERM || errno == libc::EACCES),
        "an existing decoy outside the grant must be EPERM/EACCES: {decoy:?}"
    );
    fixture.assert_decoys_intact();
}

/// The run root and the CAS share one filesystem here, as on a CAS volume,
/// so only the sandbox stands between a guest and a hard link to a CAS file
/// it could then rewrite in place. It denies it: the CAS is outside every
/// grant (bead `ley-line-open-dab663`). The entry still resolves afterwards.
#[test]
fn a_hard_link_to_a_cas_file_on_the_run_roots_filesystem_is_kernel_denied() {
    let _serial = common::serial();
    let fixture = Fixture::new();
    assert_eq!(
        fs::metadata(&fixture.cas).unwrap().dev(),
        fs::metadata(&fixture.runs).unwrap().dev(),
        "the fixture puts the CAS and the run root on one filesystem"
    );
    let Some(DirectRun {
        observations,
        run_root,
    }) = run_worker_directly(&fixture)
    else {
        return;
    };
    assert_observations(&observations, &["cas_hardlink"]);
    let link = observation(&observations, "cas_hardlink");
    // Seatbelt denies with EPERM; Landlock refuses a link across
    // hierarchies without its REFER right with EXDEV, which here (one
    // filesystem, asserted above) is the sandbox, not the filesystem.
    assert!(
        !link.ok
            && matches!(link.errno, Some(errno)
                if errno == libc::EPERM || errno == libc::EACCES || errno == libc::EXDEV),
        "a hard link to a CAS file must be refused by the sandbox: {link:?}"
    );
    assert!(
        fs::symlink_metadata(run_root.join("rootfs").join("stolen-cas-link")).is_err(),
        "no link was made"
    );
    DirectoryRootfsResolver::new(&fixture.cas)
        .resolve(&DigestRef {
            algorithm: "blake3-256".into(),
            value: fixture.digest.clone(),
        })
        .expect("the CAS entry still verifies");
}

#[test]
fn siblings_of_the_granted_root_are_kernel_denied() {
    let _serial = common::serial();
    let fixture = Fixture::new();
    let Some(DirectRun {
        observations,
        run_root,
    }) = run_worker_directly(&fixture)
    else {
        return;
    };
    assert_observations(
        &observations,
        &[
            "run_root_sibling_read",
            "rootfs_prefix_sibling_read",
            "run_root_list",
            "run_root_write",
        ],
    );
    assert!(
        !run_root.join("escaped.txt").exists(),
        "the guest wrote beside its rootfs"
    );
    assert_eq!(
        fs::read_to_string(run_root.join(PREFIX_SIBLING).join("secret.txt"))
            .expect("prefix sibling after run"),
        SECRET
    );
    fixture.assert_decoys_intact();
}

#[test]
fn an_outbound_connect_without_a_network_grant_is_kernel_denied() {
    let _serial = common::serial();
    let fixture = Fixture::new();
    let Some(DirectRun { observations, .. }) = run_worker_directly(&fixture) else {
        return;
    };
    assert_observations(&observations, &["loopback_connect"]);
    fixture.assert_listener_untouched();
}

#[test]
fn the_granted_rootfs_stays_readable_and_writable() {
    let _serial = common::serial();
    let fixture = Fixture::new();
    let Some(DirectRun {
        observations,
        run_root,
    }) = run_worker_directly(&fixture)
    else {
        return;
    };
    assert_observations(&observations, &["granted_read", "granted_write"]);
    assert!(observation(&observations, "granted_read").ok);
    // Reached through the manifest link `bin/run -> probe`, it runs under
    // the guest's name for what the request named, as in the microVM.
    assert_eq!(
        observation(&observations, "argv0").detail,
        format!("/{GUEST_LINK}")
    );
    assert_eq!(
        observation(&observations, "granted_write").detail,
        "written-confined"
    );
    assert_eq!(
        fs::read_to_string(run_root.join("rootfs").join("guest-wrote.txt"))
            .expect("the positive-control write landed in the granted rootfs"),
        "written-confined"
    );
}

/// The same guest through the lifecycle backend the service uses, with the
/// guest judging itself: the backend carries only success or failure back, so
/// strict mode exits non-zero on any violation. This pins that
/// `NativeWorkerBackend` launches the confining worker — a backend that ran the
/// guest some other way would let the guest read the decoy and fail here.
#[test]
fn the_lifecycle_backend_runs_the_guest_under_the_same_confinement() {
    let _serial = common::serial();
    let fixture = Fixture::new();
    let backend = NativeWorkerBackend::new(NativeWorkerConfig {
        worker: PathBuf::from(WORKER),
        cas_root: fixture.cas.clone(),
        ephemeral_root: fixture.runs.clone(),
        runtime_files: guest_runtime_files(),
        // Materialization copies and re-hashes the guest twice before
        // readiness; the budget is generous, and readiness is still an event.
        ready_timeout: Duration::from_secs(60),
    });
    let request = fixture.request(&[(ENV_STRICT, "1")]);
    match backend.start(
        &request,
        leyline_runtime::ServedWorkspaces::none(),
        leyline_runtime::RunConnections::none(),
    ) {
        Ok(_) => {}
        Err(error) if is_apply_failure(&error) => {
            sandbox_unavailable(&error);
            return;
        }
        Err(error) => panic!("native backend did not start the confined guest: {error:?}"),
    }
    match backend
        .wait_outcome(RUN_ID)
        .map(|outcome| outcome.status)
        .expect("completion")
    {
        BackendRunStatus::Succeeded => {}
        other => panic!(
            "the confined guest reported a violation (or could not run) through the \
             lifecycle backend: {other:?}"
        ),
    }
    fixture.assert_decoys_intact();
    fixture.assert_listener_untouched();
}

/// The real worker, spawned as the backend spawns it (its own process
/// group, its standard input the lifeline), ends with its guest when the
/// lifeline ends, as when the process that spawned it is killed (bead
/// `ley-line-open-62e3b1`). The guest announces itself and parks, so only the
/// lifeline can end it. Every wait is on an event: the guest's line, the end
/// of its stdout (every holder of it gone), the worker's exit.
#[test]
fn the_worker_and_its_guest_end_when_the_lifeline_ends() {
    lifeline_ends_worker_and_guest(Leader::Worker);
}

/// The same, with the worker in its starter's process group rather than one
/// of its own: the guest is still killed (by pid), and nothing else in that
/// group is. The starter here is a shell in a group the test made, which
/// reports that it outlived the worker.
#[test]
fn a_worker_without_a_group_of_its_own_ends_only_its_guest_and_itself() {
    lifeline_ends_worker_and_guest(Leader::Starter);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Leader {
    /// The worker leads its own process group, as the backend spawns it.
    Worker,
    /// A shell leads the group and runs the worker as its child.
    Starter,
}

/// The line the starter shell prints once its worker has exited.
const STARTER_OUTLIVED: &str = "LEYLINE-STARTER-OUTLIVED-ITS-WORKER";

fn lifeline_ends_worker_and_guest(leader: Leader) {
    use std::os::unix::process::CommandExt;
    let _serial = common::serial();
    let fixture = Fixture::new();
    let run_root = fixture.runs.join("run-lifeline");
    fs::create_dir(&run_root).expect("run root");
    let mut worker_args: Vec<std::ffi::OsString> = vec![
        "--cas-root".into(),
        fixture.cas.clone().into(),
        "--run-root".into(),
        run_root.clone().into(),
        "--lifeline-fd".into(),
        "0".into(),
    ];
    for path in guest_runtime_files() {
        worker_args.push("--runtime-file".into());
        worker_args.push(path.into());
    }
    let mut command = match leader {
        Leader::Worker => {
            let mut command = Command::new(WORKER);
            command.args(&worker_args);
            command
        }
        Leader::Starter => {
            let mut command = Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(format!("\"$0\" \"$@\"; echo {STARTER_OUTLIVED}"))
                .arg(WORKER)
                .args(&worker_args);
            command
        }
    };
    let mut child = command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the first-party native worker");
    let mut lifeline = child.stdin.take().expect("worker stdin");
    let stdout = child.stdout.take().expect("worker stdout");
    let mut stderr = BufReader::new(child.stderr.take().expect("worker stderr"));
    let request = fixture.request(&[(ENV_PARK, "1")]);
    serde_json::to_writer(&mut lifeline, &request).expect("send request");
    lifeline.write_all(b"\n").expect("terminate request");
    lifeline.flush().expect("flush request");

    let mut line = String::new();
    loop {
        line.clear();
        let bytes = stderr.read_line(&mut line).expect("readiness line");
        if bytes == 0 || line.trim_start().starts_with('{') {
            break;
        }
    }
    match serde_json::from_str::<WorkerEvent>(line.trim()) {
        Ok(WorkerEvent::Ready { .. }) => {}
        Ok(WorkerEvent::Failed { error }) if is_apply_failure(&error) => {
            let _ = child.wait();
            sandbox_unavailable(&error);
            return;
        }
        other => panic!("native worker did not become ready: {other:?}"),
    }

    // EVENT 1: the guest runs.
    let (lines, guest) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut stdout = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match stdout.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = lines.send(None);
                    return;
                }
                Ok(_) => {
                    let _ = lines.send(Some(line.clone()));
                }
            }
        }
    });
    let bound = Duration::from_secs(60);
    let group = child.id() as libc::pid_t;
    let fail = |child: &mut std::process::Child, why: String| -> ! {
        // SAFETY: the group this test created.
        unsafe { libc::killpg(group, libc::SIGKILL) };
        let _ = child.wait();
        panic!("{why}");
    };
    loop {
        match guest.recv_timeout(bound) {
            Ok(Some(line)) if line.contains(PARKED) => break,
            Ok(Some(_)) => continue,
            Ok(None) => fail(
                &mut child,
                "the guest's stdout ended before it parked".into(),
            ),
            Err(_) => fail(
                &mut child,
                format!("TIMEOUT: the guest did not park within {bound:?}"),
            ),
        }
    }

    // The lifeline ends, as when its supervisor dies.
    drop(lifeline);

    // EVENT 2: the guest's stdout ends: neither it nor the worker holds it
    // (the starter shell prints its line first, if it outlived them).
    let mut after = Vec::new();
    loop {
        match guest.recv_timeout(bound) {
            Ok(Some(line)) => after.push(line),
            Ok(None) => break,
            Err(_) => fail(
                &mut child,
                format!("TIMEOUT: the guest outlived the lifeline by {bound:?}"),
            ),
        }
    }
    // EVENT 3: the process this test spawned exits.
    let status = child.wait().expect("exit");
    match leader {
        // The worker ended its own group, itself included.
        Leader::Worker => assert!(!status.success(), "{status}"),
        // The worker killed only its guest and itself; the shell sharing its
        // group lived on.
        Leader::Starter => {
            assert!(status.success(), "the starter was killed: {status}");
            assert!(
                after.iter().any(|line| line.contains(STARTER_OUTLIVED)),
                "{after:?}"
            );
        }
    }
}
