//! The broker's place in a run's lifecycle (ADR-0046 Slice 1, S2, S6, S7, S8;
//! bead `ley-line-open-5308b7`).
//!
//! [`Brokered`] wraps a [`Backend`] and is itself one. It is the single
//! implementation of the start order, the checks before anything is spawned,
//! teardown and receipt assembly. [`crate::ExecutionService`] is built on it,
//! so no service start routes around it, and an embedder that calls
//! [`Backend::start`] with no service wraps its backend in it the same way.
//!
//! Start order, each step refusing the run before the next (S7):
//!
//! 1. (the caller) authorize the grant;
//! 2. the tier check (S6), the delivery check (S2, `127.0.0.1` only), the
//!    cross-document rule against the run's confinement manifest (S2), the
//!    endpoint checks (S4), and registration in the endpoint registry;
//! 3. spawn the broker, and record the run as starting with it before the
//!    ready wait, so a cancel reaches it;
//! 4. send the document and wait a bound for a ready report whose digest is
//!    the document's;
//! 5. start the workload through the wrapped backend, which names its worker
//!    to the broker on the microVM tier.
//!
//! Any failure after step 3 kills the broker, unlinks its endpoints and
//! removes the run from the registry before `start` returns. One exception:
//! when the workload could not be cancelled it may still be alive, so the
//! registry entry stays until a later cancel succeeds.
//!
//! At every terminal state the broker is drained before it is killed, so a
//! connection open for the run's whole life is in the receipt. A broker that
//! exits under a live run fails the run (D7 rule 5): the workload is
//! cancelled and the outcome carries `complete: false`.

use std::collections::HashMap;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};
use std::time::Duration;

use leyline_schema_spec::connections::ConnectionsDocument;
use parking_lot::{Condvar, Mutex};

use super::control::{BrokerProcess, summarize};
use super::registry::{EndpointRegistry, SocketGrant};
use super::relay::PeerPid;
use crate::confinement::{ConfinementManifest, FsGrant};
use crate::connections::{ServedConnections, State, first_name};
use crate::{
    Backend, BackendCapabilities, BackendClass, BackendRun, BackendRunStatus,
    ConnectionsCapability, ConnectionsOutcome, ErrorCode, ExecutionError, ExecutionRequest,
    RunConnections, RunOutcome, ServedWorkspaces, VerifiedConnections,
};

/// How long the broker has to report ready after it is sent the document
/// (S7 step 4).
pub const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the broker has to report every open connection at teardown (S7).
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Where the broker binary is and how long the supervisor waits on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerConfig {
    /// `leyline-conn-broker`.
    pub binary: PathBuf,
    pub ready_timeout: Duration,
    pub drain_timeout: Duration,
    /// Skip the tier check (`test-support` only).
    unverified_delivery: bool,
    /// The host the tier check asks about: this one, outside a test.
    host_os: &'static str,
    /// The microVM tier's confinement/v1 §2 `guestState` root, when the
    /// operator configured one: no endpoint may lie beneath it.
    persistent_state_root: Option<PathBuf>,
}

impl BrokerConfig {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            ready_timeout: READY_TIMEOUT,
            drain_timeout: DRAIN_TIMEOUT,
            unverified_delivery: false,
            host_os: std::env::consts::OS,
            persistent_state_root: None,
        }
    }

    /// Refuse every connection whose endpoint lies beneath `root`, the
    /// operator's `--persistent-state-root`, before the broker binds it
    /// (bead `ley-line-open-e0e595`): any run's guest granted a namespace
    /// there writes its directory through `/data`, and could unlink the
    /// broker's socket and bind its own, which the cross-document rule
    /// refuses for a §2 write grant.
    pub fn with_persistent_state_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.persistent_state_root = Some(root.into());
        self
    }

    /// Run the tier check as on `os`, so the refusal a Linux host gives is
    /// exercised on every host. `test-support` only.
    #[cfg(feature = "test-support")]
    pub fn with_host_os(mut self, os: &'static str) -> Self {
        self.host_os = os;
        self
    }

    /// [`Self::new`] for a path an operator named, refused unless it is an
    /// existing regular file this process may execute (`access(2)` with
    /// `X_OK`, so the permission is the effective one, not any execute bit):
    /// a runtime configured with anything else would report a connections
    /// capability it cannot serve.
    ///
    /// This does not prove the file is `leyline-conn-broker`. The operator
    /// names the binary; the first run's ready report, which must echo the
    /// document's digest within the bound, is the check that it speaks the
    /// broker's protocol, and a binary that does not fails that run by name.
    pub fn executable(binary: impl Into<PathBuf>) -> Result<Self, String> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let binary = binary.into();
        let may_execute = || {
            std::ffi::CString::new(binary.as_os_str().as_bytes()).is_ok_and(|path| {
                // SAFETY: a valid NUL-terminated path.
                unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
            })
        };
        match std::fs::metadata(&binary) {
            Ok(metadata) if metadata.is_file() && may_execute() => Ok(Self::new(binary)),
            Ok(metadata) if metadata.is_file() => Err(format!(
                "{} is not executable by this process (mode {:o})",
                binary.display(),
                metadata.permissions().mode() & 0o7777
            )),
            Ok(_) => Err(format!("{} is not a regular file", binary.display())),
            Err(error) => Err(format!("{}: {error}", binary.display())),
        }
    }

    /// Treat this host as a delivering tier, for a test that drives the
    /// lifecycle with the unconfined test broker where the shipped one
    /// refuses (Linux). `test-support` only: no shipping build can skip the
    /// tier check (tools/feature-ledger.txt).
    #[cfg(feature = "test-support")]
    pub fn with_unverified_delivery(mut self) -> Self {
        self.unverified_delivery = true;
        self
    }
}

/// Whether slice 1 delivers connections on `class` under `os` (S6): the
/// microVM tier and the native tier on macOS. Elsewhere the run is refused by
/// name before anything is spawned.
pub fn tier_delivers(class: BackendClass, os: &str) -> Result<(), String> {
    let tier = match class {
        BackendClass::MicroVm => "microVM",
        BackendClass::Native => "native",
    };
    if os == "macos" {
        return Ok(());
    }
    Err(match class {
        BackendClass::MicroVm => format!(
            "the {tier} tier on {os} does not deliver connections: a §6 guestPort or \
             guestPath is presented on macOS only"
        ),
        BackendClass::Native => format!(
            "the {tier} tier on {os} does not deliver connections: it cannot mediate a \
             §6 UNIX socket grant"
        ),
    })
}

/// The cross-document rule (S2): the connections document against the run's
/// confinement manifest. Each refusal names the connection and the grant.
///
/// - every endpoint has exactly one §6 connect grant on that exact path, in
///   the tier's spelling: the object form carrying a guest address
///   (`guestPort`, or `guestPath` since bead `ley-line-open-db2172`) on the
///   microVM tier, the bare string on the native tier;
/// - no §6 grant that can bind (`bind`, `connect-bind`) names an endpoint or
///   is a directory grant containing one;
/// - no §2 `fs.allow` grant with write access covers an endpoint: its path,
///   its directory or any ancestor of it.
///
/// A §6 connect grant that names no endpoint is legal: it is a peer channel
/// the workload's own peer binds. Whether it reaches another run's endpoint
/// is the registry's to refuse.
pub fn cross_document(
    class: BackendClass,
    document: &ConnectionsDocument,
    manifest: &ConfinementManifest,
) -> Result<(), ExecutionError> {
    for connection in document.connections() {
        let endpoint = connection.endpoint_unix.as_str();
        let refuse = |reason: String| {
            ExecutionError::invalid_grant(format!(
                "connection `{}`: endpoint {endpoint}: {reason}",
                connection.name
            ))
        };
        let connects: Vec<_> = manifest
            .unix_sockets()
            .iter()
            .filter(|grant| grant.path() == endpoint && !grant.permits_bind())
            .collect();
        for grant in manifest.unix_sockets() {
            if grant.permits_bind()
                && SocketGrant(grant.path().to_owned()).covers(Path::new(endpoint))
            {
                return Err(refuse(format!(
                    "the confinement manifest's §6 {} grant {} lets the workload bind the \
                     broker's socket",
                    grant.mode(),
                    grant.path()
                )));
            }
        }
        match connects.as_slice() {
            [] => {
                return Err(refuse(
                    "the confinement manifest has no §6 connect grant on that path".into(),
                ));
            }
            [grant] => match (class, grant.guest_endpoint()) {
                (BackendClass::MicroVm, None) => {
                    return Err(refuse(
                        "its §6 connect grant carries no guestPort or guestPath, and the \
                         microVM tier presents a connection to the guest workload at one"
                            .into(),
                    ));
                }
                (BackendClass::Native, Some(address)) => {
                    return Err(refuse(format!(
                        "its §6 connect grant carries the guest address {address:?}, and the \
                         native tier has no guest; the grant is the bare path there"
                    )));
                }
                _ => {}
            },
            more => {
                return Err(refuse(format!(
                    "the confinement manifest grants §6 connect on that path {} times; \
                     one connection has one grant",
                    more.len()
                )));
            }
        }
        // A write grant on the endpoint path itself, on its directory or on
        // any ancestor of it: each lets the workload replace the socket.
        let resolved = super::registry::resolved(Path::new(endpoint));
        for grant in manifest.fs_grants() {
            let FsGrant::ReadWrite { path } = grant else {
                continue;
            };
            let granted = super::registry::resolved(Path::new(path));
            if Path::new(&resolved).starts_with(Path::new(&granted)) {
                return Err(refuse(format!(
                    "the confinement manifest's §2 read-write grant {path} covers the \
                     endpoint, so the workload could replace the broker's socket"
                )));
            }
        }
    }
    Ok(())
}

/// Every §6 path a manifest names, as the registry compares them.
fn socket_grants(manifest: &ConfinementManifest) -> Vec<SocketGrant> {
    manifest
        .unix_sockets()
        .iter()
        .map(|grant| SocketGrant(grant.path().to_owned()))
        .collect()
}

fn cancelled_during_start() -> ExecutionError {
    ExecutionError {
        code: ErrorCode::Cancelled,
        retryable: false,
        detail: "the run was cancelled while it was starting; its connection broker is gone \
                 and its endpoints are unlinked"
            .into(),
    }
}

/// One run's broker, live.
struct Live {
    broker: Arc<Mutex<BrokerProcess>>,
    connections: VerifiedConnections,
}

enum Entry {
    /// A run with connections, from registration until it is published or
    /// its start has ended. `broker` is the broker's pid while that process
    /// is spawned and certainly unreaped, so a cancel may signal it; it is
    /// cleared, under the lock, before anything that can reap the broker.
    Starting {
        broker: Option<u32>,
        cancelled: bool,
    },
    /// A start that failed, a finish or a broker failure is tearing down.
    Ending,
    Live(Live),
    /// A run with no broker whose §6 grants or endpoints are registered: a
    /// run without connections (its grants are peer channels), or a run
    /// whose broker is gone and whose workload could not be cancelled.
    /// `started` is false while the wrapped backend is still starting it.
    Registered {
        started: bool,
    },
    /// The broker is gone. `failure` is the run's failure when its broker
    /// ended under it, until a poll reports it; `outcome` waits to be taken;
    /// `registered` is true while the workload could not be cancelled, so
    /// its endpoints stay reserved.
    Ended {
        outcome: Option<ConnectionsOutcome>,
        failure: Option<ExecutionError>,
        registered: bool,
    },
}

/// What a teardown knows about the workload, which decides whether the run's
/// registration goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Workload {
    /// It ended, or a cancel stopped it.
    Gone,
    /// The wrapped backend has no such run: it ended, unless it has not
    /// started yet.
    Unknown,
    /// A cancel failed: it may be alive.
    MayLive,
}

struct Shared {
    config: Option<BrokerConfig>,
    registry: EndpointRegistry,
    runs: Mutex<HashMap<String, Entry>>,
    changed: Condvar,
    /// Every run started through this layer whose end nobody has collected
    /// yet: whether a cancel reached it, and whether a
    /// [`Backend::wait_outcome`] is blocked on it. Created at start, replaced
    /// by the next start of the id, and removed once the run's end is
    /// collected (`take_connections`, a wait's outcome), so it holds runs
    /// that are live or uncollected, not runs that ever were.
    instances: Mutex<HashMap<String, Instance>>,
    /// Called inside [`Backend::cancel`] right after its teardown has
    /// settled the run's entry, before it returns. `test-support` only.
    #[cfg(feature = "test-support")]
    cancel_hook: Mutex<Option<CancelHook>>,
    /// Called inside a finish right after a live run's entry turns
    /// `Ending`, before its broker is drained. `test-support` only.
    #[cfg(feature = "test-support")]
    ending_hook: Mutex<Option<CancelHook>>,
    /// How many waits are blocked in `settled` right now. `test-support`
    /// only.
    #[cfg(feature = "test-support")]
    settling: std::sync::atomic::AtomicUsize,
}

/// A `test-support` hook called inside [`Backend::cancel`].
#[cfg(feature = "test-support")]
type CancelHook = Arc<dyn Fn(&str) + Send + Sync>;

/// One start of a run id, as a waiter sees it.
#[derive(Default)]
struct Instance {
    /// A cancel reached this run. Set before the cancel touches the
    /// workload, so a wait woken by it, or begun after it, knows.
    cancelled: bool,
    /// A wait is blocked on this run. One at a time: the completion is one
    /// value, and a second waiter could only be refused after the first
    /// took it.
    awaited: bool,
}

/// Puts back the record a start replaced when the start does not happen,
/// on an error or an unwind out of it alike. A cancel that reached the
/// replacement meant the run still live under the id, so it carries over.
struct RestoreInstance<'a> {
    shared: &'a Shared,
    run_id: &'a str,
    /// `Some` until the start is accepted: what to put back.
    previous: Option<Option<Instance>>,
}

impl Drop for RestoreInstance<'_> {
    fn drop(&mut self) {
        let Some(previous) = self.previous.take() else {
            return;
        };
        let mut instances = self.shared.instances.lock();
        let Some(replacement) = instances.get(self.run_id) else {
            return;
        };
        if replacement.awaited {
            return;
        }
        let cancelled = replacement.cancelled;
        match previous {
            Some(mut previous) => {
                previous.cancelled |= cancelled;
                instances.insert(self.run_id.to_owned(), previous);
            }
            None => {
                instances.remove(self.run_id);
            }
        }
    }
}

/// The one waiter of a run, registered for as long as it waits.
struct Waiting<'a> {
    shared: &'a Shared,
    run_id: &'a str,
    /// The run's end went to this waiter: its record goes with it.
    collected: bool,
}

impl<'a> Waiting<'a> {
    /// Register the run's one waiter. Refused by name for a run this layer
    /// did not start or whose end was already collected, and for a second
    /// waiter.
    fn register(shared: &'a Shared, run_id: &'a str) -> Result<Self, ExecutionError> {
        let mut instances = shared.instances.lock();
        let Some(instance) = instances.get_mut(run_id) else {
            return Err(ExecutionError::invalid(format!(
                "run {run_id} is not awaitable here: it was not started through this \
                 layer, or its end was already collected"
            )));
        };
        if instance.awaited {
            return Err(ExecutionError::resource_conflict(format!(
                "run {run_id} is already awaited; one wait collects a run's end"
            )));
        }
        instance.awaited = true;
        Ok(Self {
            shared,
            run_id,
            collected: false,
        })
    }

    /// Whether a cancel reached the run, before this wait or during it.
    fn cancelled(&self) -> bool {
        self.shared
            .instances
            .lock()
            .get(self.run_id)
            .is_some_and(|instance| instance.cancelled)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut instances = self.shared.instances.lock();
        if self.collected {
            instances.remove(self.run_id);
        } else if let Some(instance) = instances.get_mut(self.run_id) {
            instance.awaited = false;
        }
    }
}

/// A backend with its runs' connections served around it. See the module
/// documentation.
pub struct Brokered<B> {
    inner: Arc<B>,
    shared: Arc<Shared>,
}

/// Why a start was refused. `workload_may_live` is the failed-cancel path
/// (S7): the workload started and could not be cancelled, so its endpoints
/// stay reserved and the caller keeps the run addressable for a later cancel.
pub(crate) struct StartRefusal {
    pub(crate) error: ExecutionError,
    pub(crate) workload_may_live: bool,
}

impl From<ExecutionError> for StartRefusal {
    fn from(error: ExecutionError) -> Self {
        Self {
            error,
            workload_may_live: false,
        }
    }
}

/// A run id is free for a new start only when this layer holds nothing live
/// for it: no start, no teardown in progress, no broker, no registration. An
/// outcome nobody took is not in the way.
fn refuse_busy(run_id: &str, entry: Option<&Entry>) -> Result<(), ExecutionError> {
    match entry {
        None
        | Some(Entry::Ended {
            registered: false, ..
        }) => Ok(()),
        Some(_) => Err(ExecutionError::resource_conflict(format!(
            "run {run_id} already holds endpoints or a connection broker, or its teardown is \
             in progress"
        ))),
    }
}

/// Dropped only by an unwind out of the wrapped backend's `start` for a run
/// without connections: marks the run's registration as a started run's, so
/// a cancel the backend answers "no such run" releases it.
struct MarkStarted<'a> {
    shared: &'a Shared,
    run_id: &'a str,
    armed: bool,
}

impl Drop for MarkStarted<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Some(Entry::Registered { started }) =
                self.shared.runs.lock().get_mut(self.run_id)
        {
            *started = true;
        }
    }
}

/// Tears down a start with connections that did not publish its run, on an
/// error and on a panic alike, so no `Starting` entry outlives its start.
struct Abandon<'a, B: Backend> {
    brokered: &'a Brokered<B>,
    run_id: &'a str,
    connections: &'a VerifiedConnections,
    broker: Option<Arc<Mutex<BrokerProcess>>>,
    /// Whether the workload may be alive. True while the wrapped backend's
    /// `start` is running, so a panic in it reserves the endpoints too.
    workload_may_live: bool,
    armed: bool,
}

impl<B: Backend> Drop for Abandon<'_, B> {
    fn drop(&mut self) {
        if self.armed {
            self.brokered.abandon(
                self.run_id,
                self.connections,
                self.broker.take(),
                self.workload_may_live,
            );
        }
    }
}

impl<B: Backend> Brokered<B> {
    /// Serve connections for `backend`'s runs with the broker `config` names.
    pub fn new(backend: B, config: BrokerConfig) -> Self {
        Self::build(Arc::new(backend), Some(config))
    }

    /// `backend` with no broker: a run that declares connections is refused
    /// by name, and no capability is reported.
    pub fn without_broker(backend: B) -> Self {
        Self::build(Arc::new(backend), None)
    }

    /// The same backend, serving connections with the broker `config` names.
    pub fn with_broker(self, config: BrokerConfig) -> Self {
        Self::build(self.inner, Some(config))
    }

    fn build(inner: Arc<B>, config: Option<BrokerConfig>) -> Self {
        Self {
            inner,
            shared: Arc::new(Shared {
                config,
                registry: EndpointRegistry::new(),
                runs: Mutex::new(HashMap::new()),
                changed: Condvar::new(),
                instances: Mutex::new(HashMap::new()),
                #[cfg(feature = "test-support")]
                cancel_hook: Mutex::new(None),
                #[cfg(feature = "test-support")]
                ending_hook: Mutex::new(None),
                #[cfg(feature = "test-support")]
                settling: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    /// The wrapped backend, for what the [`Backend`] trait does not carry.
    ///
    /// A run started through this reference is outside this layer: it has no
    /// broker, and its §6 grants are not in the endpoint registry, so nothing
    /// keeps it from another run's endpoint. Start runs through `Brokered`.
    /// A run's end must also be observed through `Brokered` (`poll`,
    /// `poll_outcome`, `wait_outcome`, `cancel`): that is where its broker is
    /// drained and its registration released. Waiting through this reference
    /// consumes the completion before this layer sees it.
    pub fn inner(&self) -> &B {
        &self.inner
    }

    /// Take what a finished run's connections carried. `None` for a run
    /// without connections, one still live, or one already taken.
    ///
    /// The outcome waits here until it is taken. A new run started under the
    /// same run id replaces an outcome nobody took.
    pub fn take_connections(&self, run_id: &str) -> Option<ConnectionsOutcome> {
        // Collected: the run's record goes, unless a waiter still holds it.
        {
            let mut instances = self.shared.instances.lock();
            if instances
                .get(run_id)
                .is_some_and(|instance| !instance.awaited)
            {
                instances.remove(run_id);
            }
        }
        let mut runs = self.shared.runs.lock();
        match runs.get_mut(run_id) {
            // Kept while it still holds the run's registration.
            Some(Entry::Ended {
                failure: None,
                registered: true,
                outcome,
            }) => outcome.take(),
            Some(Entry::Ended { failure: None, .. }) => match runs.remove(run_id) {
                Some(Entry::Ended { outcome, .. }) => outcome,
                _ => None,
            },
            _ => None,
        }
    }

    /// Call `hook` inside every [`Backend::cancel`], right after the cancel's
    /// teardown has settled the run's entry and before it returns, so a test
    /// can act in that window. `test-support` only.
    #[cfg(feature = "test-support")]
    pub fn on_cancel_settled(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        *self.shared.cancel_hook.lock() = Some(Arc::new(hook));
    }

    /// Call `hook` inside every finish of a live run, right after its entry
    /// turns `Ending` and before its broker is drained, so a test can act
    /// while a teardown is under way. `test-support` only.
    #[cfg(feature = "test-support")]
    pub fn on_ending(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        *self.shared.ending_hook.lock() = Some(Arc::new(hook));
    }

    /// How many [`Backend::wait_outcome`] calls are blocked waiting for a
    /// teardown to settle right now. `test-support` only.
    #[cfg(feature = "test-support")]
    pub fn settling_waits(&self) -> usize {
        self.shared
            .settling
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether `run_id`'s broker failure is published and not yet collected:
    /// its teardown is over and a poll or wait would report it. Lets a test
    /// act once that has happened instead of guessing when it has.
    /// `test-support` only.
    #[cfg(feature = "test-support")]
    pub fn failure_published(&self, run_id: &str) -> bool {
        matches!(
            self.shared.runs.lock().get(run_id),
            Some(Entry::Ended {
                failure: Some(_),
                ..
            })
        )
    }

    /// Whether a [`Backend::wait_outcome`] is registered on `run_id`, so a
    /// test can act once a wait has begun instead of guessing when it has.
    /// `test-support` only.
    #[cfg(feature = "test-support")]
    pub fn awaited(&self, run_id: &str) -> bool {
        self.shared
            .instances
            .lock()
            .get(run_id)
            .is_some_and(|instance| instance.awaited)
    }

    /// Whether a cancel of `run_id` has been seen: by this layer, for a run
    /// it has registered, or by the caller, through `external`.
    fn cancel_seen(&self, run_id: &str, external: &AtomicBool) -> bool {
        external.load(std::sync::atomic::Ordering::SeqCst)
            || matches!(
                self.shared.runs.lock().get(run_id),
                Some(Entry::Starting {
                    cancelled: true,
                    ..
                })
            )
    }

    /// [`Backend::start`], with a cancel the caller may raise before this
    /// layer has registered the run (`ExecutionService` marks a starting run
    /// this way), and with the failed-cancel path told apart.
    pub(crate) fn start_cancellable(
        &self,
        request: &ExecutionRequest,
        workspaces: ServedWorkspaces,
        connections: RunConnections,
        cancel: &AtomicBool,
    ) -> Result<BackendRun, StartRefusal> {
        let run_id = request.run_id.as_str();
        let previous = {
            let mut instances = self.shared.instances.lock();
            if instances
                .get(run_id)
                .is_some_and(|instance| instance.awaited)
            {
                return Err(ExecutionError::resource_conflict(format!(
                    "run {run_id} is still awaited; it starts again once its wait has \
                     collected its end"
                ))
                .into());
            }
            instances.insert(run_id.to_owned(), Instance::default())
        };
        let mut restore = RestoreInstance {
            shared: &self.shared,
            run_id,
            previous: Some(previous),
        };
        let started = self.start_instance(request, workspaces, connections, cancel);
        if started.is_ok() {
            restore.previous = None;
        }
        started
    }

    /// [`Self::start_cancellable`] once the run has its record.
    fn start_instance(
        &self,
        request: &ExecutionRequest,
        workspaces: ServedWorkspaces,
        connections: RunConnections,
        cancel: &AtomicBool,
    ) -> Result<BackendRun, StartRefusal> {
        let cancelled = || cancel.load(std::sync::atomic::Ordering::SeqCst);
        let connections = match connections.into_state() {
            State::None => None,
            State::Verified(connections) => Some(connections),
            State::Served(served) => {
                return Err(ExecutionError::invalid(format!(
                    "run {:?}: its connections are already served; a run has one broker",
                    served.run_id
                ))
                .into());
            }
        };
        let Some(config) = &self.shared.config else {
            if let Some(connections) = &connections {
                return Err(ExecutionError::unsupported(format!(
                    "connection `{}`: the run declares connections \
                     (cloister/connections/v1), and this runtime has no connection broker",
                    first_name(connections.document())
                ))
                .into());
            }
            if cancelled() {
                return Err(cancelled_during_start().into());
            }
            return Ok(self
                .inner
                .start(request, workspaces, RunConnections::none())?);
        };
        let run_id = request.run_id.as_str();
        let manifest = request
            .confinement_manifest
            .as_deref()
            .map(ConfinementManifest::parse);
        let Some(connections) = connections else {
            // No broker, but the run's §6 grants are registered all the same,
            // so it cannot reach another run's endpoint and no later endpoint
            // lands under one of its grants (S4). A manifest that does not
            // parse is the worker's to refuse.
            let grants = match &manifest {
                Some(Ok(manifest)) => socket_grants(manifest),
                _ => Vec::new(),
            };
            if !grants.is_empty() {
                let mut runs = self.shared.runs.lock();
                refuse_busy(run_id, runs.get(run_id))?;
                self.shared.registry.register(run_id, &[], &grants)?;
                // Replaces an untaken outcome of an earlier run of this id.
                runs.insert(run_id.to_owned(), Entry::Registered { started: false });
            }
            let started = if cancelled() {
                Err(cancelled_during_start())
            } else {
                // A panic in the wrapped start leaves the workload's state
                // unknown: the registration stays, marked started, so that
                // one cancel releases it.
                let unwinding = MarkStarted {
                    shared: &self.shared,
                    run_id,
                    armed: !grants.is_empty(),
                };
                let started = self
                    .inner
                    .start(request, workspaces, RunConnections::none());
                std::mem::forget(unwinding);
                started
            };
            if !grants.is_empty() {
                let mut runs = self.shared.runs.lock();
                match &started {
                    Ok(_) => {
                        if let Some(Entry::Registered { started }) = runs.get_mut(run_id) {
                            *started = true;
                        }
                    }
                    Err(_) => {
                        if matches!(runs.get(run_id), Some(Entry::Registered { .. })) {
                            runs.remove(run_id);
                        }
                        self.shared.registry.remove(run_id);
                    }
                }
            }
            return Ok(started?);
        };

        // Step 2: every check, before anything is spawned.
        let document = connections.document();
        let class = self.inner.capabilities().backend_class;
        if !config.unverified_delivery
            && let Err(reason) = tier_delivers(class, config.host_os)
        {
            return Err(ExecutionError::unsupported(format!(
                "connection `{}`: {reason}",
                first_name(document)
            ))
            .into());
        }
        super::check_delivered(document)?;
        let manifest = match manifest {
            Some(Ok(manifest)) => manifest,
            Some(Err(error)) => {
                return Err(ExecutionError::invalid_grant(format!(
                    "connection `{}`: the run's confinement manifest does not parse, so its \
                     endpoint has no §6 grant: {}",
                    first_name(document),
                    error.detail
                ))
                .into());
            }
            None => {
                return Err(ExecutionError::invalid_grant(format!(
                    "connection `{}`: the run carries no confinement manifest, so its \
                     endpoint has no §6 connect grant",
                    first_name(document)
                ))
                .into());
            }
        };
        cross_document(class, document, &manifest)?;
        if let Some(root) = &config.persistent_state_root {
            for connection in document.connections() {
                if super::registry::lies_under(Path::new(&connection.endpoint_unix), root) {
                    return Err(ExecutionError::invalid_grant(format!(
                        "connection `{}`: endpoint {} lies under the guest state root {}, \
                         where a guest granted guestState could replace the broker's socket",
                        connection.name,
                        connection.endpoint_unix,
                        root.display()
                    ))
                    .into());
                }
            }
        }
        // SAFETY: geteuid cannot fail.
        let euid = unsafe { libc::geteuid() };
        for connection in document.connections() {
            super::preflight::check_endpoint(
                &connection.name,
                Path::new(&connection.endpoint_unix),
                euid,
            )?;
        }
        let endpoints: Vec<PathBuf> = document
            .connections()
            .iter()
            .map(|connection| PathBuf::from(&connection.endpoint_unix))
            .collect();
        {
            let mut runs = self.shared.runs.lock();
            refuse_busy(run_id, runs.get(run_id))?;
            self.shared
                .registry
                .register(run_id, &endpoints, &socket_grants(&manifest))?;
            runs.insert(
                run_id.to_owned(),
                Entry::Starting {
                    broker: None,
                    cancelled: false,
                },
            );
        }

        // Steps 3 to 5, torn down by `teardown` unless the run is published.
        let mut teardown = Abandon {
            brokered: self,
            run_id,
            connections: &connections,
            broker: None,
            workload_may_live: false,
            armed: true,
        };
        match self.start_brokered(config, request, workspaces, class, cancel, &mut teardown) {
            Ok(run) => {
                teardown.armed = false;
                Ok(run)
            }
            Err(failure) => {
                // A cancel that killed the broker mid-wait surfaces as the
                // wait's own error; the run's answer is that it was cancelled.
                let was_cancelled = self.cancel_seen(run_id, cancel);
                teardown.workload_may_live = failure.workload_may_live;
                drop(teardown);
                let error = if was_cancelled && failure.error.code != ErrorCode::Cancelled {
                    ExecutionError {
                        detail: format!(
                            "{} ({})",
                            cancelled_during_start().detail,
                            failure.error.detail
                        ),
                        ..cancelled_during_start()
                    }
                } else {
                    failure.error
                };
                Err(StartRefusal {
                    error,
                    workload_may_live: failure.workload_may_live,
                })
            }
        }
    }

    /// Steps 3 to 5. `teardown` holds the broker from its spawn, so any
    /// return but `Ok`, a panic included, tears it down.
    fn start_brokered(
        &self,
        config: &BrokerConfig,
        request: &ExecutionRequest,
        workspaces: ServedWorkspaces,
        class: BackendClass,
        cancel: &AtomicBool,
        teardown: &mut Abandon<'_, B>,
    ) -> Result<BackendRun, StartRefusal> {
        let run_id = request.run_id.as_str();
        let connections = teardown.connections;
        // A cancel already seen: nothing is spawned.
        if self.cancel_seen(run_id, cancel) {
            return Err(cancelled_during_start().into());
        }
        // On the microVM tier the one peer is the worker, which does not
        // exist yet: the broker refuses every peer until it is named.
        let awaits_worker = class == BackendClass::MicroVm;
        let peer = if awaits_worker {
            PeerPid::Awaiting
        } else {
            PeerPid::Any
        };
        let on_end = {
            let shared = Arc::downgrade(&self.shared);
            let inner = Arc::downgrade(&self.inner);
            let run_id = run_id.to_owned();
            move || broker_ended(&shared, &inner, &run_id)
        };
        let broker = BrokerProcess::spawn_watched(&config.binary, peer, on_end)?;
        let pid = broker.pid();
        let broker = Arc::new(Mutex::new(broker));
        teardown.broker = Some(Arc::clone(&broker));
        // Step 3: recorded as starting with its broker before the ready wait.
        match self.shared.runs.lock().get_mut(run_id) {
            Some(Entry::Starting {
                broker: spawned, ..
            }) => *spawned = Some(pid),
            _ => {
                return Err(
                    ExecutionError::internal("a starting run lost its broker entry").into(),
                );
            }
        }
        // Step 4.
        broker.lock().start(
            connections.document(),
            connections.digest(),
            config.ready_timeout,
        )?;
        // A cancel seen during the ready wait: the workload is never started.
        if self.cancel_seen(run_id, cancel) {
            return Err(cancelled_during_start().into());
        }
        // Step 5.
        let named = Arc::new(AtomicBool::new(false));
        let served = ServedConnections {
            run_id: run_id.to_owned(),
            digest: connections.digest().to_owned(),
            broker: Arc::clone(&broker),
            awaits_worker,
            named: Arc::clone(&named),
        };
        // From here a workload may exist: a panic in the wrapped start keeps
        // the run's endpoints reserved until a cancel succeeds.
        teardown.workload_may_live = true;
        let run = self
            .inner
            .start(request, workspaces, RunConnections::served(served));
        teardown.workload_may_live = false;
        let run = run?;
        // A started workload from here on: a refusal cancels it.
        let refusal = if awaits_worker && !named.load(std::sync::atomic::Ordering::SeqCst) {
            Some(ExecutionError::backend(format!(
                "backend {} started the run without naming its worker to the connection \
                 broker, which would refuse every connection",
                run.backend_id
            )))
        } else {
            let mut runs = self.shared.runs.lock();
            let marked = matches!(
                runs.get(run_id),
                Some(Entry::Starting {
                    cancelled: true,
                    ..
                })
            );
            // The exit check below reaps a broker that has ended. From here
            // the entry names no pid, so no cancel can signal a reaped one.
            if let Some(Entry::Starting {
                broker: spawned, ..
            }) = runs.get_mut(run_id)
            {
                *spawned = None;
            }
            if marked || cancel.load(std::sync::atomic::Ordering::SeqCst) {
                Some(cancelled_during_start())
            } else if broker.lock().exited() {
                // A broker that ended while the workload started serves
                // nothing. Checked under the lock the end hook takes, so a
                // broker that ends after this is the hook's to fail.
                Some(ExecutionError::backend(
                    "the run's connection broker exited while its workload was starting",
                ))
            } else {
                runs.insert(
                    run_id.to_owned(),
                    Entry::Live(Live {
                        broker: Arc::clone(&broker),
                        connections: connections.clone(),
                    }),
                );
                None
            }
        };
        match refusal {
            None => Ok(run),
            Some(error) => Err(match self.inner.cancel(run_id) {
                Ok(_) => error.into(),
                // The workload may still be running: its endpoints stay
                // reserved until a cancel succeeds (S7).
                Err(cancel) => StartRefusal {
                    error: ExecutionError {
                        detail: format!(
                            "{}; cancelling the workload also failed, so its endpoints stay \
                             reserved until a cancel succeeds: {}",
                            error.detail, cancel.detail
                        ),
                        ..error
                    },
                    workload_may_live: true,
                },
            }),
        }
    }

    /// Tear down a start that failed after registration. With
    /// `workload_may_live` the registration stays, under an entry a later
    /// cancel releases.
    fn abandon(
        &self,
        run_id: &str,
        connections: &VerifiedConnections,
        broker: Option<Arc<Mutex<BrokerProcess>>>,
        workload_may_live: bool,
    ) {
        // No cancel signals the broker from here: it is about to be reaped.
        self.shared
            .runs
            .lock()
            .insert(run_id.to_owned(), Entry::Ending);
        if let Some(broker) = broker {
            let mut broker = broker.lock();
            let reported = broker.reported();
            broker.shutdown();
            if !reported {
                unlink_unreported(connections.document());
            }
        }
        let mut runs = self.shared.runs.lock();
        if workload_may_live {
            runs.insert(run_id.to_owned(), Entry::Registered { started: true });
        } else {
            self.shared.registry.remove(run_id);
            runs.remove(run_id);
        }
        drop(runs);
        self.shared.changed.notify_all();
    }

    /// End what this layer holds for a run whose workload is `workload`:
    /// drain and stop a live broker and keep its outcome, and release the
    /// run's registration unless the workload may still be alive. Returns the
    /// run's failure when its broker had ended under it.
    fn finish(&self, run_id: &str, workload: Workload) -> Option<ExecutionError> {
        self.finish_with(run_id, workload, true)
    }

    /// [`Self::finish`]. With `take` false a failure the broker left is
    /// reported and kept in place, under the same lock, for the next poll or
    /// wait to collect: a cancel of a run whose broker had already failed it
    /// answers that, and must not leave a window in which the run looks
    /// failure-free.
    fn finish_with(&self, run_id: &str, workload: Workload, take: bool) -> Option<ExecutionError> {
        let live = {
            let mut runs = self.shared.runs.lock();
            loop {
                match runs.get_mut(run_id) {
                    Some(Entry::Ending) => self.shared.changed.wait(&mut runs),
                    Some(Entry::Live(_)) => {
                        let Some(Entry::Live(live)) = runs.insert(run_id.to_owned(), Entry::Ending)
                        else {
                            unreachable!("matched a live entry under the lock");
                        };
                        break live;
                    }
                    Some(Entry::Ended {
                        failure,
                        registered,
                        ..
                    }) => {
                        let failure = if take {
                            failure.take()
                        } else {
                            failure.clone()
                        };
                        if *registered && workload != Workload::MayLive {
                            *registered = false;
                            self.shared.registry.remove(run_id);
                        }
                        return failure;
                    }
                    Some(Entry::Registered { started }) => {
                        // A run the wrapped backend does not know and has
                        // not finished starting keeps its registration: it
                        // may yet go live.
                        let release = match workload {
                            Workload::Gone => true,
                            Workload::Unknown => *started,
                            Workload::MayLive => false,
                        };
                        if release {
                            runs.remove(run_id);
                            self.shared.registry.remove(run_id);
                        }
                        return None;
                    }
                    // A start owns its own registration until it publishes,
                    // and a run this layer holds nothing for has none.
                    Some(Entry::Starting { .. }) | None => return None,
                }
            }
        };
        #[cfg(feature = "test-support")]
        if let Some(hook) = self.shared.ending_hook.lock().clone() {
            hook(run_id);
        }
        let drain = self
            .shared
            .config
            .as_ref()
            .map_or(DRAIN_TIMEOUT, |config| config.drain_timeout);
        let outcome = end_broker(&live, Some(drain));
        let registered = workload == Workload::MayLive;
        if !registered {
            self.shared.registry.remove(run_id);
        }
        self.shared.runs.lock().insert(
            run_id.to_owned(),
            Entry::Ended {
                outcome: Some(outcome),
                failure: None,
                registered,
            },
        );
        self.shared.changed.notify_all();
        None
    }

    /// Wait until no teardown of `run_id` is in progress here: a cancel or a
    /// broker failure that has begun has published what it ends with.
    fn settled(&self, run_id: &str) {
        let mut runs = self.shared.runs.lock();
        while matches!(
            runs.get(run_id),
            Some(Entry::Live(_) | Entry::Ending | Entry::Starting { .. })
        ) {
            #[cfg(feature = "test-support")]
            self.shared
                .settling
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.shared.changed.wait(&mut runs);
            #[cfg(feature = "test-support")]
            self.shared
                .settling
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// The failure a poll reports for a run whose broker ended under it.
    fn pending_failure(&self, run_id: &str) -> Option<ExecutionError> {
        let mut runs = self.shared.runs.lock();
        loop {
            match runs.get_mut(run_id) {
                Some(Entry::Ending) => self.shared.changed.wait(&mut runs),
                Some(Entry::Ended { failure, .. }) => return failure.take(),
                _ => return None,
            }
        }
    }
}

/// Stop one broker and summarize what it reported. `drain` asks it first for
/// a final record of every open connection; without it (the broker is
/// already gone) every count is a lower bound and `complete` is false.
fn end_broker(live: &Live, drain: Option<Duration>) -> ConnectionsOutcome {
    let mut broker = live.broker.lock();
    let complete = drain.is_some_and(|bound| broker.drain(bound));
    let connections = summarize(live.connections.document(), broker.events(), complete);
    broker.shutdown();
    ConnectionsOutcome {
        digest: live.connections.digest().to_owned(),
        connections,
    }
}

/// For a broker that was stopped having reported NOTHING: no ready report
/// (which names each socket it bound, by device and inode) and no error
/// report (before which it unlinks what it bound itself). That is a broker
/// killed by a cancel or by the ready bound while it was binding or
/// confining itself. It may have bound some or all of its endpoints, and the
/// supervisor was never told which.
///
/// Each declared endpoint path that now holds a socket node is unlinked.
/// What that can remove: this broker's socket, which is the usual case (the
/// preflight saw the path absent, and the registry holds the path for this
/// run alone); or a socket another process running as the daemon's uid bound
/// at that path after the preflight, in the run's private 0700 directory,
/// which is indistinguishable here and is the same-uid residual of ADR-0046
/// S10. What it cannot remove: anything that is not a socket, anything at a
/// path the document does not declare, and anything at all once the broker
/// has reported (a ready broker's sockets go by device and inode, and after
/// an error report the supervisor unlinks nothing).
fn unlink_unreported(document: &ConnectionsDocument) {
    for connection in document.connections() {
        let path = Path::new(&connection.endpoint_unix);
        if std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The broker of `run_id` closed its side of the control pipe. Under a live
/// run that is the run's failure (D7 rule 5): the workload is cancelled, the
/// endpoints are unlinked, and the outcome keeps every record reported before
/// the end with `complete: false`. In any other state it is that state's own
/// teardown, and nothing happens here.
fn broker_ended<B: Backend>(shared: &Weak<Shared>, inner: &Weak<B>, run_id: &str) {
    let (Some(shared), Some(inner)) = (shared.upgrade(), inner.upgrade()) else {
        return;
    };
    let live = {
        let mut runs = shared.runs.lock();
        match runs.get(run_id) {
            Some(Entry::Live(_)) => match runs.insert(run_id.to_owned(), Entry::Ending) {
                Some(Entry::Live(live)) => live,
                _ => unreachable!("matched a live entry under the lock"),
            },
            _ => return,
        }
    };
    let outcome = end_broker(&live, None);
    let mut failure = ExecutionError::backend(
        "the run's connection broker exited while the run was live, so the run is failed \
         and its workload cancelled",
    );
    let registered = match inner.cancel(run_id) {
        Ok(_) => {
            shared.registry.remove(run_id);
            false
        }
        // The workload may be alive: its endpoints stay reserved until a
        // cancel succeeds.
        Err(cancel) => {
            failure.detail = format!(
                "{}; cancelling the workload failed: {}",
                failure.detail, cancel.detail
            );
            true
        }
    };
    shared.runs.lock().insert(
        run_id.to_owned(),
        Entry::Ended {
            outcome: Some(outcome),
            failure: Some(failure),
            registered,
        },
    );
    shared.changed.notify_all();
}

impl<B: Backend> Backend for Brokered<B> {
    fn capabilities(&self) -> BackendCapabilities {
        self.inner.capabilities()
    }

    fn provision(&self) -> Result<BackendCapabilities, ExecutionError> {
        self.inner.provision()
    }

    /// A runtime with a broker serves connections, whatever its tier; a tier
    /// that cannot deliver one refuses the run at start by name (S3, S6).
    fn connections(&self) -> Option<ConnectionsCapability> {
        self.shared
            .config
            .as_ref()
            .map(|_| ConnectionsCapability::current())
    }

    fn start(
        &self,
        request: &ExecutionRequest,
        workspaces: ServedWorkspaces,
        connections: RunConnections,
    ) -> Result<BackendRun, ExecutionError> {
        self.start_cancellable(request, workspaces, connections, &AtomicBool::new(false))
            .map_err(|refusal| refusal.error)
    }

    fn workspace_capacity(&self) -> usize {
        self.inner.workspace_capacity()
    }

    fn poll(&self, run_id: &str) -> Result<Option<BackendRunStatus>, ExecutionError> {
        if let Some(failure) = self.pending_failure(run_id) {
            // The workload was cancelled when its broker ended; a completion
            // it published first is not this run's result.
            let _ = self.inner.poll(run_id);
            return Ok(Some(BackendRunStatus::Failed(failure)));
        }
        let Some(status) = self.inner.poll(run_id)? else {
            return Ok(None);
        };
        Ok(Some(match self.finish(run_id, Workload::Gone) {
            Some(failure) => BackendRunStatus::Failed(failure),
            None => status,
        }))
    }

    fn output(&self, run_id: &str) -> Option<crate::GuestOutput> {
        self.inner.output(run_id)
    }

    /// As [`Backend::poll`], and the finished run's connections are taken
    /// into the outcome.
    fn poll_outcome(&self, run_id: &str) -> Result<Option<RunOutcome>, ExecutionError> {
        if let Some(failure) = self.pending_failure(run_id) {
            let output = self
                .inner
                .poll_outcome(run_id)
                .ok()
                .flatten()
                .and_then(|outcome| outcome.output);
            return Ok(Some(RunOutcome {
                status: BackendRunStatus::Failed(failure),
                output,
                connections: self.take_connections(run_id),
            }));
        }
        let Some(mut outcome) = self.inner.poll_outcome(run_id)? else {
            return Ok(None);
        };
        if let Some(failure) = self.finish(run_id, Workload::Gone) {
            outcome.status = BackendRunStatus::Failed(failure);
        }
        outcome.connections = self.take_connections(run_id);
        Ok(Some(outcome))
    }

    /// Block until the run ends: [`Backend::wait_outcome`] on the wrapped
    /// backend, then what [`Self::poll_outcome`] does with its completion.
    /// The broker is drained and stopped, the run's registration released,
    /// and its connections taken into the outcome before this returns, so
    /// nothing consumes the completion ahead of this layer's teardown.
    ///
    /// The wait ends with the run failed when its broker ends under it: that
    /// teardown cancels the workload, which wakes the wrapped wait. It ends
    /// with the run cancelled (`cancelled`) when a [`Backend::cancel`]
    /// stops it, from another thread during the wait or before the wait
    /// began, once that cancel's teardown has finished, so the outcome still
    /// carries the connections. A broker failure stays the run's result when
    /// a cancel follows it.
    ///
    /// One wait per run: a second, while the first waits, is refused
    /// (`resourceConflict`), and the run id does not start again until the
    /// wait has collected its end.
    ///
    /// A cancel is recorded against the run id's current start. One that
    /// lands after the previous run under the id ended, while a new start of
    /// the id is being accepted, can be recorded against the new run. It
    /// shows only on this wait's error path, where the wrapped backend
    /// reports no completion and no run, which means someone else collected
    /// the new run's end through [`Self::inner`]. A wrapped backend with no blocking wait
    /// refuses by name (`unsupportedBackend`), whatever has happened to the
    /// run.
    fn wait_outcome(&self, run_id: &str) -> Result<RunOutcome, ExecutionError> {
        let mut waiting = Waiting::register(&self.shared, run_id)?;
        let waited = self.inner.wait_outcome(run_id);
        if let Err(error) = &waited
            && error.code == crate::ErrorCode::UnsupportedBackend
        {
            // The wrapped backend cannot wait at all: that refusal is the
            // answer, whatever else has happened to the run.
            return waited;
        }
        let mut outcome = match waited {
            Ok(mut outcome) => {
                if let Some(failure) = self.pending_failure(run_id) {
                    // The workload was cancelled because its broker ended; a
                    // completion it published first is not this run's result.
                    outcome.status = BackendRunStatus::Failed(failure);
                } else if let Some(failure) = self.finish(run_id, Workload::Gone) {
                    outcome.status = BackendRunStatus::Failed(failure);
                }
                outcome
            }
            Err(error) => {
                // The wrapped backend has no completion and no such run. A
                // teardown here (a broker failure, under way or published; a
                // cancel) is why: wait for it to publish what it ended with.
                // Anything else is a run this wait does not know.
                let ending = matches!(
                    self.shared.runs.lock().get(run_id),
                    Some(
                        Entry::Ending
                            | Entry::Ended {
                                failure: Some(_),
                                ..
                            }
                    )
                );
                if !(ending || waiting.cancelled()) {
                    return Err(error);
                }
                self.settled(run_id);
                let status = match self.pending_failure(run_id) {
                    Some(failure) => failure,
                    None if waiting.cancelled() => ExecutionError {
                        code: crate::ErrorCode::Cancelled,
                        retryable: false,
                        detail: format!("run {run_id} was cancelled"),
                    },
                    None => return Err(error),
                };
                RunOutcome {
                    status: BackendRunStatus::Failed(status),
                    output: None,
                    connections: None,
                }
            }
        };
        outcome.connections = self.take_connections(run_id);
        waiting.collected = true;
        Ok(outcome)
    }

    /// Cancel the run, a starting one included: its broker is killed where it
    /// stands and the call returns once the start has torn down.
    ///
    /// A cancel for a run this layer has not registered yet reaches the
    /// wrapped backend and nothing else; `ExecutionService` covers that
    /// window with its own mark.
    fn cancel(&self, run_id: &str) -> Result<bool, ExecutionError> {
        // Before the workload is touched: a wait woken by this cancel, or
        // begun after it, learns that it was a cancel, not a run it does not
        // know.
        if let Some(instance) = self.shared.instances.lock().get_mut(run_id) {
            instance.cancelled = true;
        }
        let starting = match self.shared.runs.lock().get_mut(run_id) {
            Some(Entry::Starting { broker, cancelled }) => {
                *cancelled = true;
                if let Some(pid) = broker.and_then(crate::backends::spawn::child_pid) {
                    // SAFETY: the broker is this process's own child, and
                    // the entry names its pid only while it is unreaped,
                    // which the lock held here guarantees it still is.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                true
            }
            _ => false,
        };
        if starting {
            // Reaches a worker the wrapped backend has spawned and not yet
            // published; the start itself cancels one published after this.
            let interrupted = self.inner.cancel(run_id);
            let mut runs = self.shared.runs.lock();
            while matches!(
                runs.get(run_id),
                Some(Entry::Starting { .. } | Entry::Ending)
            ) {
                self.shared.changed.wait(&mut runs);
            }
            return interrupted.map(|_| true);
        }
        // The workload first, then the drain, so a connection that was open
        // when the workload ended has its final record.
        let cancelled = self.inner.cancel(run_id);
        let failed = self.finish_with(
            run_id,
            match &cancelled {
                Ok(true) => Workload::Gone,
                Ok(false) => Workload::Unknown,
                Err(_) => Workload::MayLive,
            },
            false,
        );
        #[cfg(feature = "test-support")]
        if let Some(hook) = self.shared.cancel_hook.lock().clone() {
            hook(run_id);
        }
        // A run whose broker ended under it had already failed when this
        // cancel arrived (D7 rule 5): the workload was cancelled for that,
        // not for this. The failure stays, never taken, for the next poll or
        // wait to report, and the answer here is that no active run was left
        // to cancel.
        if failed.is_some() {
            return cancelled.map(|_| false);
        }
        cancelled
    }
}
