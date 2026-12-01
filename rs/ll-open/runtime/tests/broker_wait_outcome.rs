//! A blocking wait through `Brokered`, for an embedder with no
//! `ExecutionService` (bead `ley-line-open-bd90b4`, for cloister-f40a86).
//!
//! cloister embeds a backend in `Brokered` and must block until a run ends.
//! The wait it had, the wrapped backend's own, consumed the completion, so
//! `Brokered` never saw the run end: its broker was never drained, its
//! endpoint stayed registered, and the outcome had no connections.
//! `Backend::wait_outcome` on `Brokered` ends the run through this layer:
//!
//! - it blocks until the workload ends, then returns its outcome with the
//!   connections, the broker drained and reaped, and the endpoint released;
//! - a cancel from another thread ends the wait, `cancelled`, with the
//!   connections;
//! - a broker killed under the live run ends the wait with the run failed;
//! - after the wait nothing is left for a poll to collect: the completion
//!   went through this layer's teardown, once;
//! - a wrapped backend with no blocking wait refuses by name.
//!
//! Synchronization is by event: a FIFO the workload reads, bytes echoed back
//! through the endpoint, a process's exit. Timeouts only bound a failure.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};

use leyline_runtime::{
    Backend, BackendCapabilities, BackendClass, BackendRun, BackendRunStatus, Brokered, ErrorCode,
    ExecutionError, ExecutionRequest, RunConnections, RunOutcome, ServedWorkspaces,
};

mod broker_fixture;
mod common;

use broker_fixture::{
    BOUND, Host, channel_dir, connections, echo, endpoint, fifo, manifest, native_grant, request,
};

/// A worker that runs until its supervisor cancels it or is gone.
const UNTIL_CANCELLED: &str = "exec cat > /dev/null";

fn gone(pid: libc::pid_t, what: &str) {
    common::await_exit(pid, BOUND).unwrap_or_else(|error| panic!("{what} is still alive: {error}"));
}

/// Dial the endpoint as the workload would and round-trip `payload`.
fn round_trip(endpoint: &str, payload: &[u8]) -> UnixStream {
    let mut stream = UnixStream::connect(endpoint).expect("dial the broker's endpoint");
    stream.set_read_timeout(Some(BOUND)).expect("read bound");
    stream.write_all(payload).expect("write");
    let mut echoed = vec![0u8; payload.len()];
    stream.read_exact(&mut echoed).expect("the echo");
    assert_eq!(echoed, payload);
    stream
}

/// Start `run_id` on `brokered` with the one connection `api` in `dir`, and
/// wait for its outcome on another thread; the receiver gets it.
fn start_and_wait(
    brokered: &Arc<Brokered<leyline_runtime::backends::native_backend::NativeWorkerBackend>>,
    dir: &Path,
    run_id: &'static str,
) -> mpsc::Receiver<Result<RunOutcome, ExecutionError>> {
    let declared = connections(dir, &["api"], "127.0.0.1", echo());
    let granted = manifest(vec![native_grant(dir, "api")]);
    brokered
        .start(
            &request(run_id, Some(&granted)),
            ServedWorkspaces::none(),
            RunConnections::verified(declared),
        )
        .expect("the run starts with its broker");
    let (tx, rx) = mpsc::channel();
    let waiter = Arc::clone(brokered);
    std::thread::spawn(move || {
        let _ = tx.send(waiter.wait_outcome(run_id));
    });
    rx
}

/// The one connection's record in an outcome: `(accepted, complete)`.
fn api_record(outcome: &RunOutcome) -> (u64, bool) {
    let connections = outcome
        .connections
        .as_ref()
        .expect("a brokered run's outcome carries its connections");
    let [record] = connections.connections.as_slice() else {
        panic!("one connection, got {:?}", connections.connections);
    };
    assert_eq!(record.name, "api");
    (record.accepted, record.complete)
}

#[test]
fn the_wait_ends_with_the_workload_and_returns_its_connections() {
    let _serial = common::serial();
    let host = Host::new();
    let (_keep, dir) = channel_dir();
    let exit = host.path("exit");
    fifo(&exit);
    let brokered = Arc::new(Brokered::new(
        host.backend(&format!("cat '{}' > /dev/null\nexit 0", exit.display())),
        host.broker(None),
    ));
    let waited = start_and_wait(&brokered, &dir, "run-wait");
    let socket = endpoint(&dir, "api");
    let broker = host.broker_pid().expect("broker pid");
    // Held open across the workload's exit: the drain gives it its final
    // record.
    let held = round_trip(&socket, b"open across exit");
    // The workload is still running, so the wait has not returned.
    assert!(
        matches!(waited.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "the wait returned while the workload was still running"
    );

    // EVENT: the workload reads the FIFO to its end and exits 0.
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&exit)
            .expect("release the workload"),
    );
    let outcome = waited
        .recv_timeout(BOUND)
        .expect("the wait ends with the workload")
        .expect("an outcome");
    assert_eq!(outcome.status, BackendRunStatus::Succeeded);
    assert_eq!(api_record(&outcome), (1, true));
    // Drained and reaped, the endpoint unlinked and released, before the
    // wait returned.
    gone(broker, "the run's broker");
    assert!(!Path::new(&socket).exists(), "the endpoint is unlinked");
    // The completion went through this layer once: nothing is left for a
    // poll, and the connections were taken into the outcome.
    assert_eq!(brokered.poll_outcome("run-wait").expect("poll"), None);
    assert_eq!(brokered.take_connections("run-wait"), None);
    drop(held);

    // Released: a new run reuses the endpoint, and is waited on in turn.
    let exit_again = host.path("exit-again");
    fifo(&exit_again);
    let brokered = Arc::new(Brokered::new(
        host.backend(&format!(
            "cat '{}' > /dev/null\nexit 0",
            exit_again.display()
        )),
        host.broker(None),
    ));
    let waited = start_and_wait(&brokered, &dir, "run-wait-again");
    drop(round_trip(&socket, b"again"));
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&exit_again)
            .unwrap(),
    );
    let outcome = waited.recv_timeout(BOUND).unwrap().unwrap();
    assert_eq!(outcome.status, BackendRunStatus::Succeeded);
    assert_eq!(api_record(&outcome), (1, true));
}

#[test]
fn a_cancel_from_another_thread_ends_the_wait_with_its_connections() {
    let _serial = common::serial();
    let host = Host::new();
    let (_keep, dir) = channel_dir();
    let brokered = Arc::new(Brokered::new(
        host.backend(UNTIL_CANCELLED),
        host.broker(None),
    ));
    let waited = start_and_wait(&brokered, &dir, "run-cancel");
    let socket = endpoint(&dir, "api");
    let held = round_trip(&socket, b"open at the cancel");
    let broker = host.broker_pid().expect("broker pid");
    let worker = host.worker_pid().expect("worker pid");
    // EVENT: the wait is registered before the cancel arrives.
    while !brokered.awaited("run-cancel") {
        std::thread::yield_now();
    }

    assert!(brokered.cancel("run-cancel").expect("cancel"));
    let outcome = waited
        .recv_timeout(BOUND)
        .expect("the cancel ends the wait")
        .expect("an outcome, not an unknown run");
    let BackendRunStatus::Failed(error) = &outcome.status else {
        panic!("a cancelled run is not a success: {outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::Cancelled, "{error}");
    assert_eq!(api_record(&outcome), (1, true));
    gone(worker, "the cancelled workload");
    gone(broker, "the cancelled run's broker");
    assert!(!Path::new(&socket).exists(), "the endpoint is unlinked");
    assert_eq!(brokered.poll_outcome("run-cancel").expect("poll"), None);
    drop(held);
}

#[test]
fn a_broker_killed_under_the_run_ends_the_wait_failed() {
    let _serial = common::serial();
    let host = Host::new();
    let (_keep, dir) = channel_dir();
    let brokered = Arc::new(Brokered::new(
        host.backend(UNTIL_CANCELLED),
        host.broker(None),
    ));
    let waited = start_and_wait(&brokered, &dir, "run-broker-killed");
    let socket = endpoint(&dir, "api");
    drop(round_trip(&socket, b"before the kill"));
    let broker = host.broker_pid().expect("broker pid");
    let worker = host.worker_pid().expect("worker pid");

    // SAFETY: a signal to the broker this test's backend spawned.
    assert_eq!(unsafe { libc::kill(broker, libc::SIGKILL) }, 0);
    let outcome = waited
        .recv_timeout(BOUND)
        .expect("the broker's end ends the wait")
        .expect("an outcome");
    let BackendRunStatus::Failed(error) = &outcome.status else {
        panic!("a run whose broker died is failed: {outcome:?}");
    };
    assert!(error.detail.contains("connection broker exited"), "{error}");
    // Lower bounds: what was reported before the kill, incomplete.
    let (accepted, complete) = api_record(&outcome);
    assert!(accepted <= 1 && !complete, "{outcome:?}");
    gone(worker, "the workload of a run whose broker was killed");
    assert!(!Path::new(&socket).exists(), "the endpoint is unlinked");
    assert_eq!(
        brokered.poll_outcome("run-broker-killed").expect("poll"),
        None
    );
}

/// A backend that serves no blocking wait: everything but `start` and
/// `cancel` is the trait's default.
struct NoWait;

impl Backend for NoWait {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            backend_id: "no-wait/1".into(),
            backend_class: BackendClass::Native,
            available: true,
            unavailable_reason: None,
            enforced: leyline_runtime::EnforcedCeilings::wall_clock_only(),
        }
    }

    fn start(
        &self,
        _request: &ExecutionRequest,
        _workspaces: ServedWorkspaces,
        _connections: RunConnections,
    ) -> Result<BackendRun, ExecutionError> {
        Ok(BackendRun {
            backend_id: "no-wait/1".into(),
            attached: Vec::new(),
        })
    }

    fn cancel(&self, _run_id: &str) -> Result<bool, ExecutionError> {
        Ok(true)
    }
}

#[test]
fn a_backend_without_a_blocking_wait_refuses_by_name() {
    for error in [
        NoWait.wait_outcome("run-none").unwrap_err(),
        Brokered::without_broker(NoWait)
            .wait_outcome("run-none")
            .unwrap_err(),
    ] {
        assert_eq!(error.code, ErrorCode::UnsupportedBackend, "{error}");
        assert!(
            error.detail.contains("no blocking wait") && error.detail.contains("run-none"),
            "{error}"
        );
    }
    // A run the wrapped backend does not know is refused, not waited on.
    let host = Host::new();
    let error = Brokered::without_broker(host.backend(UNTIL_CANCELLED))
        .wait_outcome("never-started")
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidSpec, "{error}");
    assert!(error.detail.contains("never-started"), "{error}");
}

/// A run cancelled before anyone waits on it is still a cancelled run to the
/// wait that comes after: its outcome, with its connections, not a run the
/// wait does not know (review F1).
#[test]
fn a_wait_begun_after_the_cancel_gets_the_cancelled_run() {
    let _serial = common::serial();
    let host = Host::new();
    let (_keep, dir) = channel_dir();
    let brokered = Brokered::new(host.backend(UNTIL_CANCELLED), host.broker(None));
    let declared = connections(&dir, &["api"], "127.0.0.1", echo());
    let granted = manifest(vec![native_grant(&dir, "api")]);
    brokered
        .start(
            &request("run-cancel-first", Some(&granted)),
            ServedWorkspaces::none(),
            RunConnections::verified(declared),
        )
        .expect("start");
    drop(round_trip(&endpoint(&dir, "api"), b"before the cancel"));
    assert!(brokered.cancel("run-cancel-first").expect("cancel"));

    let outcome = brokered
        .wait_outcome("run-cancel-first")
        .expect("the cancelled run, not an unknown one");
    let BackendRunStatus::Failed(error) = &outcome.status else {
        panic!("{outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::Cancelled, "{error}");
    assert_eq!(api_record(&outcome), (1, true));
    // Collected once: a second wait finds no run.
    let again = brokered.wait_outcome("run-cancel-first").unwrap_err();
    assert_eq!(again.code, ErrorCode::InvalidSpec, "{again}");
}

/// A backend whose runs end when the test says, and whose wait can be held
/// after it wakes: the interleavings below are made, not hoped for.
#[derive(Clone, Default)]
struct Gated(Arc<GatedState>);

#[derive(Default)]
struct GatedState {
    /// `None` while running, `Some` once ended with that status.
    runs: Mutex<HashMap<String, Option<BackendRunStatus>>>,
    changed: Condvar,
    /// While true, a woken wait reports on `woken` and holds until opened.
    held: Mutex<bool>,
    released: Condvar,
    woken: Mutex<Option<mpsc::Sender<()>>>,
    /// Reports each time a wait blocks on a running run.
    blocked: Mutex<Option<mpsc::Sender<()>>>,
}

impl Gated {
    fn hold(&self) -> mpsc::Receiver<()> {
        *self.0.held.lock().unwrap() = true;
        let (tx, rx) = mpsc::channel();
        *self.0.woken.lock().unwrap() = Some(tx);
        rx
    }

    fn release(&self) {
        *self.0.held.lock().unwrap() = false;
        self.0.released.notify_all();
    }

    fn on_block(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        *self.0.blocked.lock().unwrap() = Some(tx);
        rx
    }

    fn end(&self, run_id: &str, status: BackendRunStatus) {
        self.0
            .runs
            .lock()
            .unwrap()
            .insert(run_id.to_owned(), Some(status));
        self.0.changed.notify_all();
    }
}

impl Backend for Gated {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            backend_id: "gated/1".into(),
            backend_class: BackendClass::Native,
            available: true,
            unavailable_reason: None,
            enforced: leyline_runtime::EnforcedCeilings::wall_clock_only(),
        }
    }

    fn start(
        &self,
        request: &ExecutionRequest,
        _workspaces: ServedWorkspaces,
        connections: RunConnections,
    ) -> Result<BackendRun, ExecutionError> {
        if let Some(served) = connections.served_for(request, "gated/1")? {
            // This test process connects in the worker's place.
            served.name_worker(std::process::id())?;
        }
        let mut runs = self.0.runs.lock().unwrap();
        if runs.contains_key(&request.run_id) {
            return Err(ExecutionError::invalid("already active"));
        }
        runs.insert(request.run_id.clone(), None);
        Ok(BackendRun {
            backend_id: "gated/1".into(),
            attached: Vec::new(),
        })
    }

    fn poll(&self, run_id: &str) -> Result<Option<BackendRunStatus>, ExecutionError> {
        let mut runs = self.0.runs.lock().unwrap();
        if matches!(runs.get(run_id), Some(Some(_))) {
            return Ok(runs.remove(run_id).flatten());
        }
        Ok(None)
    }

    fn wait_outcome(&self, run_id: &str) -> Result<RunOutcome, ExecutionError> {
        let result = {
            let mut runs = self.0.runs.lock().unwrap();
            loop {
                match runs.get(run_id) {
                    Some(Some(_)) => {
                        break Ok(RunOutcome {
                            status: runs.remove(run_id).flatten().unwrap(),
                            output: None,
                            connections: None,
                        });
                    }
                    None => {
                        break Err(ExecutionError::invalid(format!(
                            "run_id is not active or pending completion: {run_id}"
                        )));
                    }
                    Some(None) => {
                        if let Some(blocked) = self.0.blocked.lock().unwrap().as_ref() {
                            let _ = blocked.send(());
                        }
                        runs = self.0.changed.wait(runs).unwrap();
                    }
                }
            }
        };
        let mut held = self.0.held.lock().unwrap();
        if *held {
            if let Some(woken) = self.0.woken.lock().unwrap().as_ref() {
                let _ = woken.send(());
            }
            while *held {
                held = self.0.released.wait(held).unwrap();
            }
        }
        result
    }

    fn cancel(&self, run_id: &str) -> Result<bool, ExecutionError> {
        let removed = self.0.runs.lock().unwrap().remove(run_id).is_some();
        self.0.changed.notify_all();
        Ok(removed)
    }
}

/// While a wait holds a run, the run id does not start again: a restart
/// would hand the waiter another run's state (review F2). Once the wait has
/// collected the cancelled run, the id starts afresh, and its next wait
/// gets its own end, not the old cancel.
#[test]
fn a_run_id_restarts_only_after_its_wait_has_collected_it() {
    let gated = Gated::default();
    let brokered = Arc::new(Brokered::without_broker(gated.clone()));
    let start = || {
        brokered.start(
            &request("run-reuse", None),
            ServedWorkspaces::none(),
            RunConnections::none(),
        )
    };
    start().expect("first start");
    let blocked = gated.on_block();
    let waiter = Arc::clone(&brokered);
    let (tx, first) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(waiter.wait_outcome("run-reuse"));
    });
    blocked.recv_timeout(BOUND).expect("the first wait blocks");
    let woken = gated.hold();
    assert!(brokered.cancel("run-reuse").expect("cancel"));
    woken
        .recv_timeout(BOUND)
        .expect("the cancel wakes the wait");

    // Held past the cancel's whole teardown: the id is still the wait's.
    let refused = start().unwrap_err();
    assert_eq!(refused.code, ErrorCode::ResourceConflict, "{refused}");
    assert!(refused.detail.contains("still awaited"), "{refused}");

    gated.release();
    let outcome = first.recv_timeout(BOUND).unwrap().expect("its own outcome");
    let BackendRunStatus::Failed(error) = &outcome.status else {
        panic!("{outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::Cancelled, "{error}");

    start().expect("the id starts again once collected");
    let blocked = gated.on_block();
    let waiter = Arc::clone(&brokered);
    let (tx, second) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(waiter.wait_outcome("run-reuse"));
    });
    blocked.recv_timeout(BOUND).expect("the second wait blocks");
    gated.end("run-reuse", BackendRunStatus::Succeeded);
    let outcome = second
        .recv_timeout(BOUND)
        .unwrap()
        .expect("the new run's end");
    assert_eq!(
        outcome.status,
        BackendRunStatus::Succeeded,
        "no stale cancel"
    );
}

/// One wait collects a run's end; a second, while the first waits, is
/// refused by name (review N1).
#[test]
fn a_second_wait_on_a_run_is_refused_by_name() {
    let gated = Gated::default();
    let brokered = Arc::new(Brokered::without_broker(gated.clone()));
    brokered
        .start(
            &request("run-two-waits", None),
            ServedWorkspaces::none(),
            RunConnections::none(),
        )
        .expect("start");
    let blocked = gated.on_block();
    let waiter = Arc::clone(&brokered);
    let (tx, first) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(waiter.wait_outcome("run-two-waits"));
    });
    blocked.recv_timeout(BOUND).expect("the first wait blocks");
    let error = brokered.wait_outcome("run-two-waits").unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceConflict, "{error}");
    assert!(error.detail.contains("already awaited"), "{error}");
    gated.end("run-two-waits", BackendRunStatus::Succeeded);
    assert_eq!(
        first.recv_timeout(BOUND).unwrap().unwrap().status,
        BackendRunStatus::Succeeded
    );
}

/// A broker failure is the run's result even when a cancel arrives after
/// it and the wait wakes only after that cancel (review F3, D7 rule 5): the
/// failure is never taken out and put back, so the wait cannot see the run
/// failure-free and call it cancelled. No later poll reports a second end.
#[test]
fn a_broker_failure_outlives_a_later_cancel_for_a_held_wait() {
    let _serial = common::serial();
    let host = Host::new();
    let (_keep, dir) = channel_dir();
    let gated = Gated::default();
    let brokered = Arc::new(Brokered::new(gated.clone(), host.broker(None)));
    let declared = connections(&dir, &["api"], "127.0.0.1", echo());
    let granted = manifest(vec![native_grant(&dir, "api")]);
    brokered
        .start(
            &request("run-failed-then-cancelled", Some(&granted)),
            ServedWorkspaces::none(),
            RunConnections::verified(declared),
        )
        .expect("start");
    let blocked = gated.on_block();
    let waiter = Arc::clone(&brokered);
    let (tx, waited) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(waiter.wait_outcome("run-failed-then-cancelled"));
    });
    blocked.recv_timeout(BOUND).expect("the wait blocks");
    let woken = gated.hold();
    let broker = host.broker_pid().expect("broker pid");
    // SAFETY: a signal to the broker this test's layer spawned.
    assert_eq!(unsafe { libc::kill(broker, libc::SIGKILL) }, 0);
    // EVENT: the broker's end cancels the workload, which wakes the wait,
    // held here.
    woken
        .recv_timeout(BOUND)
        .expect("the broker's end wakes the wait");
    gone(broker, "the killed broker");
    // A cancel after the failure: no active run is left to cancel.
    assert!(
        !brokered
            .cancel("run-failed-then-cancelled")
            .expect("cancel")
    );

    gated.release();
    let outcome = waited.recv_timeout(BOUND).unwrap().expect("an outcome");
    let BackendRunStatus::Failed(error) = &outcome.status else {
        panic!("{outcome:?}");
    };
    assert!(
        error.detail.contains("connection broker exited"),
        "the broker failure, not the cancel: {error}"
    );
    assert!(outcome.connections.is_some());
    assert_eq!(
        brokered.poll("run-failed-then-cancelled").expect("poll"),
        None
    );
}

/// A wrapped backend that cannot wait refuses by name even when the run
/// was cancelled first (review N2): the refusal is not turned into an end.
#[test]
fn the_refusal_by_name_survives_a_cancel() {
    let brokered = Brokered::without_broker(NoWait);
    brokered
        .start(
            &request("run-nowait", None),
            ServedWorkspaces::none(),
            RunConnections::none(),
        )
        .expect("start");
    assert!(brokered.cancel("run-nowait").expect("cancel"));
    let error = brokered.wait_outcome("run-nowait").unwrap_err();
    assert_eq!(error.code, ErrorCode::UnsupportedBackend, "{error}");
}

/// cloister's configuration: the microVM backend, over a fake worker that
/// speaks the worker protocol, inside `Brokered` with a broker (review F4).
/// The wait ends with the workload and with a cancel, each time with the
/// broker reaped, the endpoint released and the connections in the outcome.
#[test]
fn brokered_krun_waits_end_the_run_through_the_broker() {
    use leyline_runtime::backends::libkrun::backend::{KrunWorkerBackend, KrunWorkerConfig};
    use leyline_runtime::confinement::UnixSocketGrant;
    let _serial = common::serial();
    let host = Host::new();
    for (run_id, tail) in [
        ("run-krun-exit", "exit 0"),
        ("run-krun-cancel", "exec /usr/bin/tail -f /dev/null"),
    ] {
        let (_keep, dir) = channel_dir();
        let worker = host.path(&format!("{run_id}-worker"));
        std::fs::write(
            &worker,
            format!(
                "#!/bin/sh\n\
                 IFS= read -r request\n\
                 digest=$(printf '%s' \"$request\" | sed 's/.*\"confinementDigest\":\"\\([^\"]*\\)\".*/\\1/')\n\
                 printf '{{\"type\":\"ready\",\"run_id\":\"{run_id}\",\"confinement_digest\":\"%s\"}}\\n' \"$digest\" >&2\n\
                 {tail}\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let roots = host.path(&format!("{run_id}-roots"));
        for name in ["cas", "runs"] {
            std::fs::create_dir_all(roots.join(name)).unwrap();
        }
        let krun = KrunWorkerBackend::new(KrunWorkerConfig {
            worker,
            cas_root: roots.join("cas"),
            ephemeral_root: roots.join("runs"),
            runtime_files: Vec::new(),
            devices: Vec::new(),
            ready_timeout: BOUND,
            tsi_hijack_inet: false,
        })
        .with_unverified_hypervisor_access();
        let brokered = Arc::new(Brokered::new(krun, host.broker(None)));
        let declared = connections(&dir, &["api"], "127.0.0.1", echo());
        let granted = manifest(vec![
            UnixSocketGrant::connect(endpoint(&dir, "api"))
                .with_guest_port(13306)
                .unwrap(),
        ]);
        // The microVM tier sizes the guest from the memory and CPU grants.
        let mut krun_request = request(run_id, Some(&granted));
        krun_request.limits.memory = leyline_runtime::MemoryLimits { limit: 256 << 20 };
        krun_request.limits.cpu = leyline_runtime::CpuLimits {
            quota: 100_000,
            period: 100_000,
        };
        brokered
            .start(
                &krun_request,
                ServedWorkspaces::none(),
                RunConnections::verified(declared),
            )
            .unwrap_or_else(|error| panic!("{run_id}: {error}"));
        let broker = host.broker_pid().expect("broker pid");
        let socket = endpoint(&dir, "api");
        let waiter = Arc::clone(&brokered);
        let (tx, waited) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(waiter.wait_outcome(run_id));
        });
        if run_id == "run-krun-cancel" {
            while !brokered.awaited(run_id) {
                std::thread::yield_now();
            }
            assert!(brokered.cancel(run_id).expect("cancel"));
        }
        let outcome = waited
            .recv_timeout(BOUND)
            .expect("the wait ends")
            .unwrap_or_else(|error| panic!("{run_id}: {error}"));
        match (run_id, &outcome.status) {
            ("run-krun-exit", BackendRunStatus::Succeeded) => {}
            ("run-krun-cancel", BackendRunStatus::Failed(error))
                if error.code == ErrorCode::Cancelled => {}
            other => panic!("{other:?}"),
        }
        let connections = outcome.connections.as_ref().expect("connections");
        assert_eq!(connections.connections.len(), 1, "{run_id}");
        assert!(connections.connections[0].complete, "{run_id}: drained");
        gone(broker, "the run's broker");
        assert!(!Path::new(&socket).exists(), "{run_id}: endpoint unlinked");
        assert_eq!(brokered.poll_outcome(run_id).expect("poll"), None);
    }
}
