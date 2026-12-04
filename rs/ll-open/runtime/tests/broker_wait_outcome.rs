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

/// Spin until `ready` holds, panicking with `what` if it has not within
/// [`BOUND`]: a spin on an event that never comes fails fast rather than
/// hanging (a mutated accessor, a lost wakeup).
fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + BOUND;
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "{what} did not happen within {BOUND:?}"
        );
        std::thread::yield_now();
    }
}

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
    until("the wait registering", || brokered.awaited("run-cancel"));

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
    let brokered = Brokered::without_broker(NoWait);
    brokered
        .start(
            &request("run-none", None),
            ServedWorkspaces::none(),
            RunConnections::none(),
        )
        .expect("start");
    for error in [
        NoWait.wait_outcome("run-none").unwrap_err(),
        brokered.wait_outcome("run-none").unwrap_err(),
    ] {
        assert_eq!(error.code, ErrorCode::UnsupportedBackend, "{error}");
        assert!(
            error.detail.contains("no blocking wait") && error.detail.contains("run-none"),
            "{error}"
        );
    }
    // A run this layer did not start is refused by name, not waited on,
    // and leaves nothing behind for the next wait or start.
    let host = Host::new();
    let unknown = Brokered::without_broker(host.backend(UNTIL_CANCELLED));
    for _ in 0..2 {
        let error = unknown.wait_outcome("never-started").unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidSpec, "{error}");
        assert!(
            error.detail.contains("never-started") && error.detail.contains("not awaitable"),
            "{error}"
        );
    }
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
    /// The next time a blocked wait wakes, it reports on the sender and
    /// holds until the receiver fires, before it looks at the run again.
    paused_wake: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    /// The next start reports on the sender, holds until the receiver
    /// fires, then fails.
    failing_start: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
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

    /// Pause the next woken wait before it looks again: (woken, release).
    fn pause_next_wake(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (woken_tx, woken) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        *self.0.paused_wake.lock().unwrap() = Some((woken_tx, release_rx));
        (woken, release)
    }

    /// Hold the next start, then fail it: returns (entered, release).
    fn fail_next_start(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        *self.0.failing_start.lock().unwrap() = Some((entered_tx, release_rx));
        (entered, release)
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
        let failing = self.0.failing_start.lock().unwrap().take();
        if let Some((entered, release)) = failing {
            let _ = entered.send(());
            let _ = release.recv_timeout(BOUND);
            return Err(ExecutionError::invalid("this start was refused"));
        }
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
                        let paused = self.0.paused_wake.lock().unwrap().take();
                        if let Some((woken, release)) = paused {
                            drop(runs);
                            let _ = woken.send(());
                            let _ = release.recv_timeout(BOUND);
                            runs = self.0.runs.lock().unwrap();
                        }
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
    // Bounded: a second wait that blocked instead of being refused fails
    // this test rather than hanging it.
    let (tx, second) = mpsc::channel();
    let again = Arc::clone(&brokered);
    std::thread::spawn(move || {
        let _ = tx.send(again.wait_outcome("run-two-waits"));
    });
    let error = second
        .recv_timeout(BOUND)
        .expect("a second wait is answered at once")
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceConflict, "{error}");
    assert!(error.detail.contains("already awaited"), "{error}");
    gated.end("run-two-waits", BackendRunStatus::Succeeded);
    assert_eq!(
        first.recv_timeout(BOUND).unwrap().unwrap().status,
        BackendRunStatus::Succeeded
    );
}

/// A broker failure is the run's result even when a cancel arrives after it
/// (review F3, D7 rule 5). The wait is released from inside that cancel,
/// right after its teardown has settled the entry and before the cancel
/// returns: the window in which a failure taken out to be put back would
/// leave the run looking failure-free, and cancelled. No later poll reports
/// a second end.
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
    let (done_tx, done) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(waiter.wait_outcome("run-failed-then-cancelled"));
        let _ = done_tx.send(());
    });
    blocked.recv_timeout(BOUND).expect("the wait blocks");
    let woken = gated.hold();
    // Inside the cancel, once its teardown has settled the entry: release
    // the wait and let it finish before the cancel returns.
    let release = gated.clone();
    let done = Mutex::new(done);
    brokered.on_cancel_settled(move |_| {
        release.release();
        let _ = done.lock().unwrap().recv_timeout(BOUND);
    });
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

/// A wait that begins after a broker failure has been published, the
/// workload already cancelled for it, gets that failure with the
/// connections, not "not active" (re-review 1).
#[test]
fn a_wait_begun_after_a_broker_failure_gets_the_failure() {
    let _serial = common::serial();
    let host = Host::new();
    let (_keep, dir) = channel_dir();
    let brokered = Brokered::new(host.backend(UNTIL_CANCELLED), host.broker(None));
    let declared = connections(&dir, &["api"], "127.0.0.1", echo());
    let granted = manifest(vec![native_grant(&dir, "api")]);
    brokered
        .start(
            &request("run-late-wait", Some(&granted)),
            ServedWorkspaces::none(),
            RunConnections::verified(declared),
        )
        .expect("start");
    let socket = endpoint(&dir, "api");
    drop(round_trip(&socket, b"before the kill"));
    let broker = host.broker_pid().expect("broker pid");
    let worker = host.worker_pid().expect("worker pid");
    // SAFETY: a signal to the broker this test's layer spawned.
    assert_eq!(unsafe { libc::kill(broker, libc::SIGKILL) }, 0);
    // EVENT: the endpoint is gone and the workload cancelled for it.
    gone(worker, "the workload of a run whose broker was killed");
    gone(broker, "the killed broker");
    assert!(!Path::new(&socket).exists(), "the endpoint is unlinked");
    // EVENT: the failure is published (the teardown is over, not under
    // way), so this wait meets the published failure, never `Ending`.
    until("the broker failure publishing", || {
        brokered.failure_published("run-late-wait")
    });

    let outcome = brokered
        .wait_outcome("run-late-wait")
        .expect("the failed run, not an unknown one");
    let BackendRunStatus::Failed(error) = &outcome.status else {
        panic!("{outcome:?}");
    };
    assert!(error.detail.contains("connection broker exited"), "{error}");
    assert!(outcome.connections.is_some(), "{outcome:?}");
}

/// A wait ends with a cancel only once the cancel's teardown is over: with
/// the cancel paused after it took the run and before it signalled the
/// worker, the wait has not returned and the worker is alive; once the
/// cancel goes on, the wait returns with the worker reaped (re-review 2).
#[test]
fn a_wait_ends_only_after_the_cancelled_worker_is_reaped() {
    use leyline_runtime::backends::libkrun::backend::StartPoint;
    let _serial = common::serial();
    let host = Host::new();
    let (claimed_tx, claimed) = mpsc::channel();
    let (resume_tx, resume) = mpsc::channel::<()>();
    let resume = Mutex::new(resume);
    let backend = host.backend(UNTIL_CANCELLED).with_start_hook(move |point| {
        if point == StartPoint::CancelClaimed {
            let _ = claimed_tx.send(());
            let _ = resume.lock().unwrap().recv_timeout(BOUND);
        }
    });
    let brokered = Arc::new(Brokered::without_broker(backend));
    brokered
        .start(
            &request("run-reaped", None),
            ServedWorkspaces::none(),
            RunConnections::none(),
        )
        .expect("start");
    let worker = host.worker_pid().expect("worker pid");
    let waiter = Arc::clone(&brokered);
    let (tx, waited) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(waiter.wait_outcome("run-reaped"));
    });
    until("the wait registering", || brokered.awaited("run-reaped"));
    let canceller = Arc::clone(&brokered);
    let cancelled = std::thread::spawn(move || canceller.cancel("run-reaped"));
    claimed
        .recv_timeout(BOUND)
        .expect("the cancel took the run");
    // The cancel holds here, before the signal: the wait is still waiting.
    assert!(
        matches!(waited.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "the wait returned before the worker was even signalled"
    );
    // A wait on the wrapped backend that begins now, with the run already
    // taken from its active set, waits too: it blocks rather than return
    // "not active" while the worker runs.
    let late_waiter = Arc::clone(&brokered);
    let (late_tx, late) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = late_tx.send(late_waiter.inner().wait_outcome("run-reaped"));
    });
    // EVENT: both waits are blocked, or the late one returned early.
    until("both waits blocking", || {
        if let Ok(early) = late.try_recv() {
            panic!("a wait begun during the cancel returned before the signal: {early:?}");
        }
        brokered.inner().blocked_waits() >= 2
    });
    // SAFETY: a liveness probe of the worker this test's backend spawned.
    assert_eq!(unsafe { libc::kill(worker, 0) }, 0, "the worker is alive");
    resume_tx.send(()).unwrap();

    let outcome = waited.recv_timeout(BOUND).unwrap().expect("an outcome");
    let BackendRunStatus::Failed(error) = &outcome.status else {
        panic!("{outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::Cancelled, "{error}");
    // Reaped before the wait returned: no bound to wait out here.
    // SAFETY: a liveness probe of the worker this test's backend spawned.
    assert_ne!(
        unsafe { libc::kill(worker, 0) },
        0,
        "the worker outlived the wait"
    );
    // The late wait ends with the teardown too: the run is gone.
    let late = late.recv_timeout(BOUND).unwrap().unwrap_err();
    assert!(late.detail.contains("run-reaped"), "{late}");
    assert!(cancelled.join().unwrap().expect("cancel"));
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
            until("the wait registering", || brokered.awaited(run_id));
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

/// A cancel of a live run that lands while a second start of the same id is
/// in flight, and that start then fails, is still that run's cancel: the
/// record the failed start replaced comes back carrying it (re-review NOTE).
#[test]
fn a_cancel_during_a_failed_duplicate_start_is_kept() {
    let gated = Gated::default();
    let brokered = Arc::new(Brokered::without_broker(gated.clone()));
    let start = |brokered: &Brokered<Gated>| {
        brokered.start(
            &request("run-dup", None),
            ServedWorkspaces::none(),
            RunConnections::none(),
        )
    };
    start(&brokered).expect("the live run");
    let (entered, release) = gated.fail_next_start();
    let duplicate = {
        let brokered = Arc::clone(&brokered);
        std::thread::spawn(move || start(&brokered))
    };
    entered
        .recv_timeout(BOUND)
        .expect("the duplicate start is in flight");
    assert!(brokered.cancel("run-dup").expect("cancel the live run"));
    release.send(()).unwrap();
    assert!(duplicate.join().unwrap().is_err(), "the duplicate failed");

    let outcome = brokered
        .wait_outcome("run-dup")
        .expect("the cancelled run, not an unknown one");
    let BackendRunStatus::Failed(error) = &outcome.status else {
        panic!("{outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::Cancelled, "{error}");
}

/// The `test-support` accessors the tests above synchronize on say what
/// they claim: `awaited` is true exactly while a wait is registered, and
/// `failure_published` exactly once a broker failure is published and
/// uncollected.
#[test]
fn the_test_accessors_track_the_states_they_name() {
    let _serial = common::serial();
    let gated = Gated::default();
    let brokered = Arc::new(Brokered::without_broker(gated.clone()));
    brokered
        .start(
            &request("run-accessors", None),
            ServedWorkspaces::none(),
            RunConnections::none(),
        )
        .expect("start");
    assert!(!brokered.awaited("run-accessors"), "no wait yet");
    let blocked = gated.on_block();
    let waiter = Arc::clone(&brokered);
    let (tx, waited) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(waiter.wait_outcome("run-accessors"));
    });
    blocked.recv_timeout(BOUND).expect("the wait blocks");
    assert!(brokered.awaited("run-accessors"), "a blocked wait");
    gated.end("run-accessors", BackendRunStatus::Succeeded);
    waited.recv_timeout(BOUND).unwrap().expect("its end");
    assert!(!brokered.awaited("run-accessors"), "the wait has returned");

    let host = Host::new();
    let (_keep, dir) = channel_dir();
    let gated = Gated::default();
    let brokered = Brokered::new(gated, host.broker(None));
    let declared = connections(&dir, &["api"], "127.0.0.1", echo());
    let granted = manifest(vec![native_grant(&dir, "api")]);
    brokered
        .start(
            &request("run-published", Some(&granted)),
            ServedWorkspaces::none(),
            RunConnections::verified(declared),
        )
        .expect("start");
    assert!(!brokered.failure_published("run-published"), "a live run");
    let broker = host.broker_pid().expect("broker pid");
    // SAFETY: a signal to the broker this test's layer spawned.
    assert_eq!(unsafe { libc::kill(broker, libc::SIGKILL) }, 0);
    until("the broker failure publishing", || {
        brokered.failure_published("run-published")
    });
    let Some(BackendRunStatus::Failed(_)) = brokered.poll("run-published").expect("poll") else {
        panic!("the published failure is the poll's");
    };
    assert!(!brokered.failure_published("run-published"), "collected");
}

/// A wait whose wrapped wait finds no run because another caller collected
/// the run's normal end, while that caller's teardown is still under way,
/// is told so (the wrapped backend's error), never that the run was
/// cancelled: nothing cancelled it. The wait is paused after its wake and
/// released from inside the other caller's teardown, so it meets the entry
/// `Ending`, with no failure and no cancel.
#[test]
fn a_wait_that_loses_a_normal_end_to_a_poll_is_not_told_cancelled() {
    let _serial = common::serial();
    let host = Host::new();
    let (_keep, dir) = channel_dir();
    let gated = Gated::default();
    let brokered = Arc::new(Brokered::new(gated.clone(), host.broker(None)));
    let declared = connections(&dir, &["api"], "127.0.0.1", echo());
    let granted = manifest(vec![native_grant(&dir, "api")]);
    brokered
        .start(
            &request("run-collected", Some(&granted)),
            ServedWorkspaces::none(),
            RunConnections::verified(declared),
        )
        .expect("start");
    let blocked = gated.on_block();
    let waiter = Arc::clone(&brokered);
    let (tx, waited) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(waiter.wait_outcome("run-collected"));
    });
    blocked.recv_timeout(BOUND).expect("the wait blocks");
    let (woken, release) = gated.pause_next_wake();
    // Inside the poll's teardown, with the entry `Ending`: let the paused
    // wait go, and hold the teardown until the wait is blocked in it.
    let release = Mutex::new(release);
    let watched = Arc::downgrade(&brokered);
    brokered.on_ending(move |_| {
        if let Some(brokered) = watched.upgrade() {
            assert_eq!(brokered.settling_waits(), 0, "nothing settles before");
        }
        let _ = release.lock().unwrap().send(());
        if let Some(brokered) = watched.upgrade() {
            until("the wait settling on the teardown", || {
                brokered.settling_waits() >= 1
            });
        }
    });
    gated.end("run-collected", BackendRunStatus::Succeeded);
    woken
        .recv_timeout(BOUND)
        .expect("the end wakes the wait, paused");
    // The other collector: it takes the normal end, then tears down.
    let collected = brokered
        .poll_outcome("run-collected")
        .expect("poll")
        .expect("the normal end is the poll's");
    assert_eq!(collected.status, BackendRunStatus::Succeeded);
    assert!(collected.connections.is_some());

    let error = waited
        .recv_timeout(BOUND)
        .unwrap()
        .expect_err("the wait has no end to report");
    assert_ne!(error.code, ErrorCode::Cancelled, "{error}");
    assert_eq!(error.code, ErrorCode::InvalidSpec, "{error}");
}

/// A start that fails after replacing the run id's record puts the
/// previous record back (`RestoreInstance`): a fresh id that never started
/// leaves nothing to await, and a run cancelled before a failed restart is
/// still collectable, with its cancel (bead ley-line-open-b66529).
#[test]
fn a_failed_start_puts_the_previous_record_back() {
    let gated = Gated::default();
    let brokered = Brokered::without_broker(gated.clone());
    let start = |run_id: &str| {
        brokered.start(
            &request(run_id, None),
            ServedWorkspaces::none(),
            RunConnections::none(),
        )
    };
    let fail_next = || {
        let (_entered, release) = gated.fail_next_start();
        release.send(()).expect("the start is released at once");
    };

    // Nothing before: nothing after. The wait is refused by this layer, not
    // passed on to a backend that never heard of the run.
    fail_next();
    start("run-never").expect_err("the start fails");
    let refused = brokered.wait_outcome("run-never").unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidSpec, "{refused}");
    assert!(refused.detail.contains("not awaitable here"), "{refused}");

    // A cancelled run, then a failed restart of its id: the cancelled
    // record is back, so a wait still collects the cancel.
    start("run-cancelled").expect("first start");
    assert!(brokered.cancel("run-cancelled").expect("cancel"));
    fail_next();
    start("run-cancelled").expect_err("the restart fails");
    let outcome = brokered
        .wait_outcome("run-cancelled")
        .expect("the cancelled run is still collectable");
    let BackendRunStatus::Failed(error) = &outcome.status else {
        panic!("{outcome:?}");
    };
    assert_eq!(error.code, ErrorCode::Cancelled, "{error}");
}

/// `take_connections` collects a finished run: its record goes, so a later
/// wait is refused by this layer. A record a waiter holds is kept, so the id
/// cannot start again under the waiter (bead ley-line-open-b66529).
#[test]
fn collecting_a_run_drops_its_record_unless_a_waiter_holds_it() {
    let gated = Gated::default();
    let brokered = Arc::new(Brokered::without_broker(gated.clone()));
    let start = |run_id: &str| {
        brokered.start(
            &request(run_id, None),
            ServedWorkspaces::none(),
            RunConnections::none(),
        )
    };

    start("run-collected").expect("start");
    gated.end("run-collected", BackendRunStatus::Succeeded);
    assert_eq!(brokered.take_connections("run-collected"), None);
    let refused = brokered.wait_outcome("run-collected").unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidSpec, "{refused}");
    assert!(refused.detail.contains("not awaitable here"), "{refused}");

    start("run-held").expect("start");
    let blocked = gated.on_block();
    let waiter = Arc::clone(&brokered);
    let (tx, waited) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(waiter.wait_outcome("run-held"));
    });
    blocked.recv_timeout(BOUND).expect("the wait blocks");
    assert_eq!(brokered.take_connections("run-held"), None);
    let refused = start("run-held").unwrap_err();
    assert_eq!(refused.code, ErrorCode::ResourceConflict, "{refused}");
    assert!(refused.detail.contains("still awaited"), "{refused}");
    gated.end("run-held", BackendRunStatus::Succeeded);
    let outcome = waited.recv_timeout(BOUND).unwrap().expect("its outcome");
    assert_eq!(outcome.status, BackendRunStatus::Succeeded);
}
