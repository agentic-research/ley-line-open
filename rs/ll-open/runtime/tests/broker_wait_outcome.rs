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

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;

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
