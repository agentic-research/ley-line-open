//! Thin binary wrapper for ley-line (open edition).
//!
//! Shared commands (parse, splice, load, inspect, lsp) live in
//! `leyline_cli_lib::Commands`. The `Daemon` variant is defined here so
//! ley-line (private) can define its own extended Daemon without conflict.

mod execution_author;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use leyline_cli_lib::lifecycle;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum ExecutionBackendKind {
    Native,
    #[value(name = "micro-vm")]
    MicroVm,
}

/// How long a guest may cache what a workspace share tells it (ADR-0044 V3,
/// "Read freshness"; `leyline_storefs::Freshness`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::Args)]
struct WorkspaceFreshness {
    /// Entry and attribute timeout of a path with no recent change.
    #[arg(long, default_value_t = 60_000)]
    workspace_ttl_ms: u64,
    /// Entry and attribute timeout of a recently changed path.
    #[arg(long, default_value_t = 1_000)]
    workspace_changed_ttl_ms: u64,
    /// How long a change keeps a path's timeouts short.
    #[arg(long, default_value_t = 60_000)]
    workspace_change_window_ms: u64,
}

impl WorkspaceFreshness {
    fn freshness(self) -> leyline_storefs::Freshness {
        leyline_storefs::Freshness {
            settled: Duration::from_millis(self.workspace_ttl_ms),
            changed: Duration::from_millis(self.workspace_changed_ttl_ms),
            window: Duration::from_millis(self.workspace_change_window_ms),
        }
    }
}

/// What serves `daemon --mount`: the store's filesystem behind the host's
/// NFS client (bead `ley-line-open-3e73dc`) in a `mount` build, and its FUSE
/// client too in a `fuse` build (bead `ley-line-open-9d4712`).
#[cfg(feature = "mount")]
fn host_mount() -> Option<leyline_cli_lib::cmd_daemon::HostMountRef> {
    Some(leyline_cli_lib::cmd_daemon::HostMountRef(Arc::new(
        leyline_storefs::host::DaemonHostMount::new(leyline_storefs::Freshness::default()),
    )))
}

/// A build without `mount` has nothing to serve `daemon --mount`; the daemon
/// refuses the flag.
#[cfg(not(feature = "mount"))]
fn host_mount() -> Option<leyline_cli_lib::cmd_daemon::HostMountRef> {
    None
}

#[derive(Subcommand)]
enum Cmd {
    #[command(flatten)]
    Shared(leyline_cli_lib::Commands),

    /// Prepare execution/v1 artifacts for an external signer using JSON on stdin.
    #[command(subcommand)]
    ExecutionAuthor(execution_author::Action),

    /// Run the first-party native-nono execution daemon over the control UDS.
    /// All runtime resources are explicit; this command never invokes
    /// krunvm, Taskfile, or a repository helper.
    ExecutionDaemon {
        /// Path to the arena file. Defaults to ~/.mache/execution.arena.
        #[arg(long)]
        arena: Option<PathBuf>,

        /// Path to the controller (.ctrl) file.
        #[arg(long)]
        control: Option<PathBuf>,

        /// Existing immutable content-addressed rootfs directory. Exactly
        /// one of this and `--cas-volume` is required.
        #[arg(
            long,
            required_unless_present = "cas_volume",
            conflicts_with = "cas_volume"
        )]
        cas_root: Option<PathBuf>,

        /// Serve the CAS root of a case-sensitive volume LLO provisions
        /// beneath this state directory (default: `$LEYLINE_STATE_DIR`,
        /// else `$XDG_STATE_HOME/leyline`, else `~/.local/state/leyline`).
        /// On macOS a sparsebundle at `<state>/cas-volume/cas.sparsebundle`
        /// attached at `<state>/cas-volume/mnt`, CAS root
        /// `<state>/cas-volume/mnt/cas`; on Linux `<state>/cas` on a
        /// case-sensitive filesystem; refused elsewhere. Start re-attaches a
        /// volume an earlier provision created and never creates one: the
        /// `llo_execution_provision` operation does, and reports the CAS
        /// root as `casRoot`.
        #[arg(long, num_args = 0..=1, value_name = "STATE_DIR")]
        cas_volume: Option<Option<PathBuf>>,

        /// The logical maximum of a volume `--cas-volume` creates, in GiB
        /// (default 64). The image grows on demand up to it; an existing
        /// image keeps the cap it was created with.
        #[arg(long)]
        cas_volume_size_cap_gib: Option<u64>,

        /// Parent directory for ephemeral per-run rootfs volumes. Required
        /// with `--cas-root`. With `--cas-volume` it defaults to the
        /// volume's own (`<state>/cas-volume/mnt/runs` on macOS,
        /// `<state>/runs` on Linux), and one given must be case-sensitive
        /// like the CAS root, or start (and provision) refuses it: a rootfs
        /// with `Pod/` beside `pod/` is copied there for each run.
        #[arg(long, required_unless_present = "cas_volume")]
        run_root: Option<PathBuf>,

        /// First-party worker executable: leyline-native-worker, or for
        /// `--backend micro-vm` leyline-krun-worker, which links libkrun.
        #[arg(long)]
        worker: PathBuf,

        /// The connection broker executable, leyline-conn-broker (ADR-0046
        /// Slice 1). With it the daemon serves a grant's connections and
        /// advertises `cloister/execution/v1/connections`; without it a grant
        /// with connections is refused by name. It must be an existing
        /// executable file, or the daemon refuses to start.
        #[arg(long, value_name = "PATH")]
        connection_broker: Option<PathBuf>,

        /// Trusted artifact/workspace-to-rootfs catalog JSON document.
        #[arg(long)]
        catalog: PathBuf,

        /// Directory of provisioned confinement/v1 `guestState` namespaces,
        /// owned by the daemon's user and writable by no one else. A microVM
        /// run whose signed document grants `guestState: <name>` sees
        /// `<dir>/<name>` at /data, one VM at a time; without this flag such a
        /// run is refused by name. `--backend micro-vm` only.
        #[arg(long)]
        persistent_state_root: Option<PathBuf>,

        /// Backend to supervise: native nono or embedded libkrun microVM.
        #[arg(long, value_enum, default_value_t = ExecutionBackendKind::Native)]
        backend: ExecutionBackendKind,

        /// Device paths explicitly granted to the libkrun worker.
        #[arg(long = "device")]
        devices: Vec<PathBuf>,

        /// Read-only runtime library/resource paths passed to nono.
        #[arg(long = "runtime-file")]
        runtime_files: Vec<PathBuf>,

        /// Maximum time to wait for the worker readiness handshake.
        #[arg(long, default_value_t = 5_000)]
        ready_timeout_ms: u64,

        /// Carry guest TCP sockets over vsock (libkrun TSI). WEAKENS ISOLATION.
        ///
        /// Off by default. Without it a microVM guest reaches the host only
        /// over vsock ports it was explicitly granted, and an ordinary
        /// `AF_INET` bind inside the guest goes nowhere. With it, the guest's
        /// sockets are transparently carried out, and what the host can reach
        /// is decided by the port map rather than by what the grant authorized.
        ///
        /// Exists for unmodified guests that bind TCP and cannot otherwise be
        /// reached across a vsock-only boundary. Enable deliberately, per
        /// deployment — never as a convenience.
        #[arg(long)]
        tsi_hijack_inet: bool,

        /// A delegated cgroup v2 directory the native backend creates each
        /// run's cgroup in (Linux only).
        ///
        /// With it, the native tier enforces OCI `memory.limit`, `cpu.quota`
        /// /`cpu.period` and `pids.limit` for every controller the directory's
        /// `cgroup.subtree_control` enables. Without it, the native tier
        /// enforces the wall clock only, and a grant carrying any of those
        /// ceilings is refused by name. The daemon must be able to move its
        /// workers into it: a systemd unit with `Delegate=yes`, naming a child
        /// of its own cgroup, satisfies that. Native backend only.
        #[arg(long)]
        cgroup_root: Option<PathBuf>,

        /// Activate or resume the private CDC index over `source_blobs`.
        #[arg(long, default_value_t = false)]
        cdc: bool,

        /// Explicitly accept unverified authority for local fixtures: no
        /// issuer signature on the RunGrant, and metadata-only evidence
        /// validation. Production deployments configure `--trust-key` and
        /// `--evidence-store` instead; this flag refuses to combine with
        /// either.
        #[arg(long, default_value_t = false, conflicts_with_all = ["trust_keys", "evidence_store"])]
        allow_unverified_evidence: bool,

        /// Ed25519 public key trusted to sign RunGrants and their DSSE
        /// evidence; repeatable. Each file holds one key: 64 hex characters,
        /// or a PEM `PUBLIC KEY` block (canonical RFC 8410 SPKI). LLO ships
        /// no trust keys. Requires `--evidence-store`.
        #[arg(long = "trust-key", requires = "evidence_store")]
        trust_keys: Vec<PathBuf>,

        /// Existing CAS blob-store directory holding the DSSE evidence
        /// envelopes grants reference, addressed `blake3-256:<hex>`.
        /// Requires at least one `--trust-key`. Without both, every start is
        /// refused.
        #[arg(long, requires = "trust_keys")]
        evidence_store: Option<PathBuf>,

        /// Source directory the daemon's store is parsed from and its
        /// accepted proposals are written back into. With `--backend
        /// micro-vm`, a run whose grant carries a workspace sees this store
        /// as its `/work` (ADR-0044); without it, such a run is refused.
        #[arg(long)]
        source: Option<PathBuf>,

        /// Language filter for `--source`.
        #[arg(long)]
        language: Option<String>,

        #[command(flatten)]
        workspace: WorkspaceFreshness,
    },

    /// Run the daemon: arena + mount + UDS socket for coordination.
    Daemon {
        /// Path to the arena file. Defaults to ~/.mache/default.arena.
        #[arg(long)]
        arena: Option<PathBuf>,

        /// Arena size in MiB.
        #[arg(long, default_value_t = 64)]
        arena_size_mib: u64,

        /// Path to the controller (.ctrl) file.
        #[arg(long)]
        control: Option<PathBuf>,

        /// Directory to mount the filesystem at. If omitted, no mount (headless mode).
        #[arg(long)]
        mount: Option<PathBuf>,

        /// Filesystem backend: "nfs" or "fuse" ("fuse" needs a build with
        /// the `fuse` feature).
        #[arg(long, default_value_t = lifecycle::default_backend())]
        backend: String,

        /// NFS listen port (0 = auto-assign).
        #[arg(long, default_value_t = 0)]
        nfs_port: u16,

        /// Default language for validation.
        #[arg(long)]
        language: Option<String>,

        /// Timeout before automatic shutdown (e.g. "30s", "5m", "2h").
        #[arg(long)]
        timeout: Option<String>,

        /// Source directory to parse on startup. Creates .db and loads into arena.
        /// If mache is on PATH, also spawns mache as a managed child process.
        #[arg(long)]
        source: Option<PathBuf>,

        /// Expose the daemon's ops as MCP tools over HTTP on this port.
        /// Same dispatch table as the UDS socket — POST /mcp speaks JSON-RPC,
        /// `tools/list` and `tools/call` are wired. cloister gateway routes
        /// `lsp_*` calls here.
        #[arg(long)]
        mcp_port: Option<u16>,

        /// Bind address for the MCP HTTP transport. Defaults to 127.0.0.1.
        ///
        /// Container deployments need 0.0.0.0 so docker `-p HOST_PORT:8384`
        /// port-forwarding can reach the listener (loopback-only binds
        /// are unreachable from the host's docker proxy).
        ///
        /// SECURITY: passing 0.0.0.0 (or any non-loopback address)
        /// requires `--mcp-allow-public` as a deliberate opt-in. The MCP
        /// wire has no auth — it's intended for cloister-mediated
        /// localhost or attested peers only. The two-flag gate prevents
        /// fat-fingering `--mcp-bind 0.0.0.0` on a dev box and quietly
        /// exposing the daemon to every interface. In a container,
        /// 0.0.0.0 binds inside the container's netns; combine with a
        /// loopback host publish such as `docker run -p
        /// 127.0.0.1:18384:8384` to keep host-side exposure on loopback.
        #[arg(long)]
        mcp_bind: Option<std::net::IpAddr>,

        /// Required when `--mcp-bind` is set to a non-loopback address.
        /// Acts as a "yes I really mean to expose MCP off-loopback"
        /// confirmation. See `--mcp-bind` for the security context.
        ///
        /// Container deployments pass this in the image CMD because the
        /// container-side 0.0.0.0 is legitimate plumbing. Outside
        /// containers, only pass this when you control the firewall and
        /// understand the LAN exposure surface. The shared-secret token
        /// gate (ADR-0022) closes the same-machine surface but does not
        /// substitute for network-level controls when binding to a
        /// public address. Bead `ley-line-open-b7dd03`.
        #[arg(long, default_value_t = false)]
        mcp_allow_public: bool,

        /// Disable the shared-secret token gate on `/mcp` (ADR-0022,
        /// bead `ley-line-open-b885d1`). Default behavior: the daemon
        /// auto-generates a 32-byte token at the platform data dir
        /// (XDG `$XDG_DATA_HOME/leyline/daemon.token` on Linux —
        /// typically `~/.local/share/leyline/daemon.token`; or
        /// `~/Library/Application Support/leyline/daemon.token` on
        /// macOS), mode `0600`, and rejects requests without
        /// `x-leyline-token: <hex>`. Pass this flag only for
        /// pre-provisioned containers / CI smokes where no token file
        /// is mounted and the perimeter is enforced elsewhere. Logged
        /// as a warning at startup.
        #[arg(long, default_value_t = false)]
        mcp_no_auth: bool,

        /// Serve MCP over a Unix domain socket at this path (bead
        /// `ley-line-open-6569de`).
        ///
        /// Independent of `--mcp-port`; either, both, or neither. The
        /// socket is created mode `0600` — owner-only — and carries the
        /// SAME ADR-0022 token gate as the TCP listener, so
        /// `--mcp-no-auth` is not required to use it.
        ///
        /// This is what an attested caller dials. `--control` carries the
        /// OPS protocol, not MCP; cloister runs in workerd and reaches
        /// bundles over AF_UNIX through notme-proxy (cloister ADR-0005),
        /// the same way rosary and mache are already reached.
        #[arg(long)]
        mcp_uds: Option<std::path::PathBuf>,

        /// Grant the MCP listeners' callers only these Cloister groups,
        /// comma-separated (the `_meta.art.cloister/v1.groups[].name`s in
        /// `server.json`, e.g. `query,lsp`). Default: every group. A
        /// `tools/call` for a tool outside the grant is refused, and
        /// `tools/list` lists only the granted tools; a name no group has
        /// refuses startup. Bead `ley-line-open-851a65`.
        #[arg(long, value_delimiter = ',')]
        mcp_groups: Option<Vec<String>>,

        /// Drop any existing live-db + zero the controller so this
        /// daemon starts with a cold parse against `--source`,
        /// regardless of what the arena's prior owner left behind.
        ///
        /// Required opt-in when reusing an arena that previously
        /// served a different `--source` (otherwise startup refuses
        /// with a source-root-mismatch error). Bead
        /// `ley-line-open-c7d00f`.
        #[arg(long, default_value_t = false)]
        reset_arena: bool,

        /// Activate or resume the private CDC index over `source_blobs` before
        /// publishing the daemon's first arena snapshot.
        #[arg(long, default_value_t = false)]
        cdc: bool,

        /// The CDC target. `source-blobs` is the only value; the flag is
        /// accepted because mache's daemon spawn passes it (see
        /// [`leyline_cli_lib::CdcTarget`]). Ignored without `--cdc`.
        #[arg(long, value_enum, default_value_t = leyline_cli_lib::CdcTarget::SourceBlobs)]
        cdc_target: leyline_cli_lib::CdcTarget,

        /// Shut down when the process that launched this daemon is gone,
        /// `SIGKILL` included (bead `ley-line-open-f6b525`). The launcher
        /// creates a pipe, keeps the only write end, and hands this daemon
        /// the read end under descriptor number N; it never writes to it.
        /// End-of-file on N runs the same graceful shutdown as SIGTERM:
        /// unmount, final snapshot, socket cleanup. Works on macOS, which
        /// has no parent-death signal. A descriptor that is not open for
        /// reading, or not a pipe or socket, refuses startup. Without the
        /// flag nothing is watched. A launch action, not configuration: it
        /// names a descriptor of this one start (ADR-0049 D3).
        #[arg(long, value_name = "N", allow_hyphen_values = true, value_parser = parse_lifeline_fd)]
        lifeline_fd: Option<i32>,
    },
}

/// `--lifeline-fd`: decimal digits only (`leyline_runtime::lifeline::parse_fd`).
fn parse_lifeline_fd(value: &str) -> Result<i32, String> {
    leyline_runtime::lifeline::parse_fd(value)
}

#[derive(Parser)]
#[command(name = "leyline", about = "Pre-bake source code into a .db for mache")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

/// The execution daemon's CAS root: an operator directory that must exist,
/// or a case-sensitive volume (bead `ley-line-open-ba86d3`) re-attached
/// here if an earlier provision created it. Start never creates a volume;
/// `llo_execution_provision` does. Returns the storage and the run root,
/// each run's ephemeral rootfs's parent.
///
/// With a volume, the run root is the volume's own unless `run_root` names
/// one, which must be case-sensitive like the CAS root (bead
/// `ley-line-open-741388`): one off the volume is checked here, before
/// anything else starts, and every provision checks it again.
/// Remove the run directories a gone daemon left beneath `run_root` (a
/// crash, a kill, a reboot), naming each, and return how many (bead
/// `ley-line-open-dac894`). A run root that does not exist yet (an
/// unattached volume's) has none.
fn sweep_run_root(run_root: &std::path::Path) -> anyhow::Result<usize> {
    if !run_root.is_dir() {
        return Ok(0);
    }
    let removed = leyline_runtime::backends::run_root::sweep_stale_runs(run_root)
        .map_err(|error| anyhow::anyhow!("sweep the run root: {}", error.detail))?;
    for path in &removed {
        eprintln!(
            "execution-daemon: removed stale run directory {}",
            path.display()
        );
    }
    Ok(removed.len())
}

fn execution_cas_storage(
    cas_root: Option<PathBuf>,
    cas_volume: Option<Option<PathBuf>>,
    size_cap_gib: Option<u64>,
    run_root: Option<PathBuf>,
) -> Result<(leyline_runtime::cas_volume::CasStorage, PathBuf)> {
    use leyline_runtime::cas_volume::{CasStorage, CasVolume, default_state_dir};
    match (cas_root, cas_volume) {
        (Some(_), None) if size_cap_gib.is_some() => {
            bail!("--cas-volume-size-cap-gib applies to --cas-volume, not --cas-root")
        }
        (Some(cas_root), None) => {
            if !cas_root.is_dir() {
                bail!(
                    "CAS root is not an existing directory: {}",
                    cas_root.display()
                );
            }
            let run_root = run_root.context("--run-root is required with --cas-root")?;
            std::fs::create_dir_all(&run_root)
                .with_context(|| format!("create execution run root {}", run_root.display()))?;
            Ok((CasStorage::Directory(cas_root), run_root))
        }
        (None, Some(state_dir)) => {
            let state_dir = match state_dir {
                Some(state_dir) => state_dir,
                None => default_state_dir()?,
            };
            let size_cap = match size_cap_gib {
                Some(gib) => gib
                    .checked_mul(1 << 30)
                    .context("--cas-volume-size-cap-gib is too large")?,
                None => leyline_runtime::cas_volume::DEFAULT_SIZE_CAP_BYTES,
            };
            let volume = CasVolume::new(state_dir, size_cap)?;
            let volume = match run_root {
                Some(run_root) => {
                    let run_root = std::path::absolute(&run_root).with_context(|| {
                        format!("resolve execution run root {}", run_root.display())
                    })?;
                    volume.with_run_root(run_root)?
                }
                None => volume,
            };
            volume
                .check_run_root()
                .context("check the execution run root")?;
            match volume
                .attach_existing()
                .context("re-attach the CAS volume")?
            {
                Some(attached) => eprintln!(
                    "execution-daemon: CAS root {} ({})",
                    attached.cas_root.display(),
                    if attached.attached {
                        "volume re-attached"
                    } else {
                        "volume already attached"
                    }
                ),
                None => eprintln!(
                    "execution-daemon: no CAS volume yet; llo_execution_provision creates {}",
                    volume.cas_root().display()
                ),
            }
            let run_root = volume.run_root();
            Ok((CasStorage::Volume(volume), run_root))
        }
        _ => bail!("pass exactly one of --cas-root and --cas-volume"),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let version: &'static str = Box::leak(
        format!(
            "{} ({})",
            // Bare `X.Y.Z` only on the tagged release build; every other
            // build is `X.Y.Z-dev+<shortsha>[.dirty]` (ley-line-open-5139a3).
            leyline_cli_lib::daemon::version::BINARY_VERSION,
            leyline_cli_lib::EDITION
        )
        .into_boxed_str(),
    );
    let matches = Cli::command().version(version).get_matches();
    let cli = Cli::from_arg_matches(&matches)?;

    match cli.command {
        Cmd::Shared(cmd) => {
            // Parse is a fire-and-forget terminal command: after
            // cmd_parse returns Ok the work is on disk and the user
            // is staring at the wall clock. Skipping the tokio runtime
            // drop + SQLite Connection drop + libc atexit handlers
            // recovers ~125 ms of pure post-work user-visible wall
            // time on macOS. We use `libc::_exit` (not
            // `std::process::exit`) because std's variant still runs
            // libc cleanup; `_exit` is the immediate kill syscall.
            // Safe: `synchronous=OFF` + DELETE-mode SQLite means no
            // owed fsync, the segments + .db + head + indexes are on
            // disk, and we've already flushed stderr via eprintln in
            // cmd_parse. Other shared commands fall through to the
            // normal return path. See bead `ley-line-open-cbbedf`.
            let is_parse = matches!(cmd, leyline_cli_lib::Commands::Parse { .. });
            let r = leyline_cli_lib::run(cmd).await;
            if is_parse && r.is_ok() {
                // Flush stdout/stderr explicitly before _exit since
                // _exit doesn't flush stdio.
                use std::io::Write;
                let _ = std::io::stdout().flush();
                let _ = std::io::stderr().flush();
                // SAFETY: libc::_exit is a syscall wrapper; it
                // unconditionally exits the process with the given
                // status. No invariants needed.
                unsafe { libc::_exit(0) };
            }
            r
        }
        Cmd::ExecutionAuthor(action) => execution_author::run(action),
        Cmd::ExecutionDaemon {
            arena,
            control,
            cas_root,
            cas_volume,
            cas_volume_size_cap_gib,
            run_root,
            worker,
            connection_broker,
            catalog,
            backend: backend_kind,
            persistent_state_root,
            devices,
            runtime_files,
            ready_timeout_ms,
            tsi_hijack_inet,
            cgroup_root,
            cdc,
            allow_unverified_evidence,
            trust_keys,
            evidence_store,
            source,
            language,
            workspace,
        } => {
            // First, before any filesystem effect: a misconfigured verifier
            // refuses startup (bead ley-line-open-410921).
            let (verifier, _) = leyline_cli_lib::daemon::execution::EvidenceVerifierConfig {
                allow_unverified_evidence,
                trust_keys,
                evidence_store,
            }
            .build()
            .context("configure the execution evidence verifier")?;
            if !worker.is_file() {
                bail!(
                    "native worker is not an executable file: {}",
                    worker.display()
                );
            }
            // A named broker that is missing or not executable is a startup
            // error: the daemon would advertise connections it cannot serve.
            let connection_broker = connection_broker
                .map(|path| {
                    leyline_runtime::BrokerConfig::executable(path).map_err(|reason| {
                        anyhow::anyhow!("--connection-broker is not an executable file: {reason}")
                    })
                })
                .transpose()?;
            // Both tiers materialize each run's rootfs beneath `run_root`.
            let (storage, run_root) =
                execution_cas_storage(cas_root, cas_volume, cas_volume_size_cap_gib, run_root)?;
            sweep_run_root(&run_root)?;
            let cas_root = storage.cas_root();
            let catalog_bytes = std::fs::read(&catalog)
                .with_context(|| format!("read execution catalog {}", catalog.display()))?;
            let resolver = if source.is_some()
                && matches!(backend_kind, ExecutionBackendKind::MicroVm)
            {
                leyline_runtime::CatalogResolver::from_json_with_served_workspace(&catalog_bytes)
            } else {
                leyline_runtime::CatalogResolver::from_json(&catalog_bytes)
            };
            let resolver = Arc::new(resolver.context("parse execution catalog")?);
            let mache_dir = dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".mache");
            std::fs::create_dir_all(&mache_dir)
                .with_context(|| format!("create daemon directory {}", mache_dir.display()))?;
            let config = leyline_cli_lib::cmd_daemon::DaemonConfig {
                arena: arena.unwrap_or_else(|| mache_dir.join("execution.arena")),
                arena_size_mib: 64,
                control,
                mount: None,
                backend: lifecycle::default_backend(),
                nfs_port: 0,
                language,
                timeout: None,
                source: source.clone(),
                mcp_port: None,
                mcp_bind: None,
                mcp_allow_public: false,
                mcp_no_auth: false,
                mcp_uds: None,
                mcp_groups: None,
                reset_arena: false,
            };
            match backend_kind {
                ExecutionBackendKind::Native => {
                    if persistent_state_root.is_some() {
                        bail!("--persistent-state-root requires --backend micro-vm");
                    }
                    if !devices.is_empty() {
                        bail!("--device requires --backend micro-vm");
                    }
                    let backend =
                        leyline_runtime::backends::native_backend::NativeWorkerBackend::new(
                            leyline_runtime::backends::native_backend::NativeWorkerConfig {
                                worker,
                                cas_root,
                                ephemeral_root: run_root,
                                runtime_files,
                                ready_timeout: Duration::from_millis(ready_timeout_ms),
                            },
                        );
                    // A root that is not a cgroup v2 directory is a startup
                    // error, not a silent fall back to wall-clock-only.
                    let backend = match &cgroup_root {
                        Some(path) => backend.with_cgroup_root(
                            leyline_runtime::backends::cgroup::CgroupRoot::open(path).map_err(
                                |error| anyhow::anyhow!("--cgroup-root: {}", error.detail),
                            )?,
                        ),
                        None => backend,
                    };
                    let service =
                        leyline_runtime::ExecutionService::new(backend).with_cas_storage(storage);
                    let service = Arc::new(match connection_broker {
                        Some(config) => service.with_connection_broker(config),
                        None => service,
                    });
                    let policy = leyline_runtime::authorization::AuthorizationPolicy {
                        required_backend: leyline_runtime::BackendClass::Native,
                        ..Default::default()
                    };
                    let handler = Arc::new(
                        leyline_cli_lib::daemon::execution::RuntimeExecutionHandler::new_with_verifier(
                            service, policy, resolver,
                            Arc::clone(&verifier),
                        ),
                    );
                    leyline_cli_lib::cmd_daemon::run_execution_daemon_with_options(
                        config,
                        handler,
                        leyline_cli_lib::cmd_daemon::DaemonOptions {
                            cdc,
                            ..Default::default()
                        },
                    )
                    .await
                }
                ExecutionBackendKind::MicroVm => {
                    if cgroup_root.is_some() {
                        bail!(
                            "--cgroup-root requires --backend native; the microVM's ceilings are the hypervisor's"
                        );
                    }
                    if devices.iter().any(|path| !path.exists()) {
                        bail!("all --device paths must exist");
                    }
                    // The rules backend.microVm.persistentStateRoot meets at
                    // the host check, applied to the flag at start: the root
                    // a run's admission requires, and apart from the CAS,
                    // the run root and the served tree (bead
                    // ley-line-open-94af9f).
                    if let Some(root) = &persistent_state_root {
                        leyline_runtime::backends::libkrun::confinement::check_state_root(root)
                            .map_err(|refusal| {
                                anyhow::anyhow!(
                                    "--persistent-state-root {}: {refusal}",
                                    root.display()
                                )
                            })?;
                        use leyline_runtime::deployment::StateRootRelation::Disjoint;
                        let mut neighbours = vec![
                            ("the CAS root", cas_root.as_path(), Disjoint),
                            ("the run root", run_root.as_path(), Disjoint),
                        ];
                        if let Some(source) = &source {
                            neighbours.push(("the source tree", source.as_path(), Disjoint));
                        }
                        if let Some((name, other)) =
                            leyline_runtime::deployment::state_root_conflict(root, &neighbours)
                        {
                            bail!(
                                "--persistent-state-root {} overlaps {name} {}; a guestState \
                                 namespace there would be writable at a guest's /data",
                                root.display(),
                                other.display()
                            );
                        }
                    }
                    let backend =
                        leyline_runtime::backends::libkrun::backend::KrunWorkerBackend::new(
                            leyline_runtime::backends::libkrun::backend::KrunWorkerConfig {
                                worker,
                                cas_root,
                                ephemeral_root: run_root,
                                runtime_files,
                                devices,
                                ready_timeout: Duration::from_millis(ready_timeout_ms),
                                tsi_hijack_inet,
                            },
                        );
                    // The backend mounts the root's namespaces and the broker
                    // refuses an endpoint beneath it: both get it, or neither.
                    let (backend, connection_broker) =
                        leyline_runtime::deployment::with_persistent_state_root(
                            backend,
                            connection_broker,
                            persistent_state_root.as_deref(),
                        );
                    // With a source tree, a run's granted workspace is that
                    // tree's store, served from this daemon's context: the
                    // share and the socket propose on one writer. The
                    // service opens the share for a verified grant, before
                    // it calls the backend, and hands it over (bead
                    // ley-line-open-1022a8).
                    let context = leyline_cli_lib::daemon::ContextSlot::default();
                    let service =
                        leyline_runtime::ExecutionService::new(backend).with_cas_storage(storage);
                    let service = match connection_broker {
                        Some(config) => service.with_connection_broker(config),
                        None => service,
                    };
                    let service = Arc::new(if source.is_some() {
                        service.with_workspace_shares(Arc::new(leyline_storefs::DaemonShares::new(
                            Arc::clone(&context),
                            workspace.freshness(),
                        )))
                    } else {
                        service
                    });
                    let policy = leyline_runtime::authorization::AuthorizationPolicy {
                        required_backend: leyline_runtime::BackendClass::MicroVm,
                        ..Default::default()
                    };
                    let handler = Arc::new(
                        leyline_cli_lib::daemon::execution::RuntimeExecutionHandler::new_with_verifier(
                            service, policy, resolver,
                            Arc::clone(&verifier),
                        ),
                    );
                    leyline_cli_lib::cmd_daemon::run_execution_daemon_with_context(
                        config,
                        handler,
                        leyline_cli_lib::cmd_daemon::DaemonOptions {
                            cdc,
                            ..Default::default()
                        },
                        context,
                    )
                    .await
                }
            }
        }
        Cmd::Daemon {
            arena,
            arena_size_mib,
            control,
            mount,
            backend,
            nfs_port,
            language,
            timeout,
            source,
            mcp_port,
            mcp_bind,
            mcp_allow_public,
            mcp_no_auth,
            mcp_uds,
            mcp_groups,
            reset_arena,
            cdc,
            cdc_target: leyline_cli_lib::CdcTarget::SourceBlobs,
            lifeline_fd,
        } => {
            // KNOWN scale limitation: arena_size_mib defaults to 64
            // (see Cmd::Daemon { arena_size_mib, default_value_t = 64 }).
            // For registry-scale ingest (helm/charts: 1.1 GB output db
            // for 4.5k YAML files) the user must pass --arena-size-mib
            // explicitly or `op_load` will error with "exceeds arena
            // buffer capacity". A future bump should be deliberate;
            // pinned in tests::default_arena_size_is_64.
            // Default arena/ctrl to ~/.mache/ so mache's path containment check passes.
            let mache_dir = dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".mache");
            let _ = std::fs::create_dir_all(&mache_dir);
            let arena = arena.unwrap_or_else(|| mache_dir.join("default.arena"));

            let config = leyline_cli_lib::cmd_daemon::DaemonConfig {
                arena,
                arena_size_mib,
                control,
                mount,
                backend,
                nfs_port,
                language,
                timeout,
                source,
                mcp_port,
                mcp_bind,
                mcp_allow_public,
                mcp_no_auth,
                mcp_uds,
                mcp_groups,
                reset_arena,
            };
            // With a lifeline, the launcher may be the only reader of this
            // process's standard output and error, and may die first: relay
            // both through pipes this process reads, so no thread's write
            // can ever fail with EPIPE (bead ley-line-open-f6b525).
            let relay = match lifeline_fd {
                Some(_) => Some(
                    leyline_cli_lib::stdio_relay::install(&[
                        libc::STDOUT_FILENO,
                        libc::STDERR_FILENO,
                    ])
                    .context("relay standard output and error")?,
                ),
                None => None,
            };
            let ran = leyline_cli_lib::cmd_daemon::run_daemon_with_options(
                config,
                Arc::new(leyline_cli_lib::daemon::NoExt),
                leyline_cli_lib::cmd_daemon::DaemonOptions {
                    cdc,
                    host_mount: host_mount(),
                    lifeline_fd,
                    ..Default::default()
                },
            )
            .await;
            if let Some(relay) = relay {
                // After a lifeline end, never hand back a descriptor whose
                // only reader may have died with the launcher, written to
                // since or not.
                relay.finish_after_daemon(std::time::Duration::from_secs(2));
            }
            ran
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// At start the daemon removes the run directories a gone daemon left
    /// (bead `ley-line-open-dac894`), keeps a live one's, and starts on a
    /// run root that does not exist yet (an unattached volume's).
    #[test]
    fn execution_daemon_sweeps_a_gone_daemons_runs_at_start() {
        let runs = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let stale = runs.path().join(format!("leyline-run-{dead}-abc123"));
        let live = runs
            .path()
            .join(format!("leyline-native-run-{}-abc123", std::process::id()));
        std::fs::create_dir_all(stale.join("rootfs")).unwrap();
        std::fs::create_dir(&live).unwrap();
        assert_eq!(sweep_run_root(runs.path()).unwrap(), 1);
        assert!(!stale.exists());
        assert!(live.is_dir());
        assert_eq!(sweep_run_root(&runs.path().join("not-yet")).unwrap(), 0);
    }

    #[test]
    fn default_arena_size_is_64_mib_known_scale_limit() {
        // KNOWN scale limit pinned. The CLI's --arena-size-mib defaults
        // to 64 MiB (~32 MiB per buffer after header). At registry-
        // scale (helm/charts 1.1 GB ingest, 50k-file Aports clones) the
        // default is too small and op_load errors with "exceeds arena
        // buffer capacity". This pin makes a future default-bump a
        // deliberate, visible behavior change rather than a silent
        // shift. Update this test alongside any default_value_t change.
        let cli = Cli::try_parse_from(["leyline", "daemon"]).unwrap();
        match cli.command {
            Cmd::Daemon { arena_size_mib, .. } => {
                assert_eq!(
                    arena_size_mib, 64,
                    "default arena size pinned at 64 MiB (registry-scale workflows must pass --arena-size-mib explicitly)",
                );
            }
            _ => panic!("expected Daemon variant"),
        }
    }

    #[test]
    fn default_nfs_port_is_zero() {
        // 0 = "auto-assign". Pin so a refactor doesn't silently bind
        // to a fixed port and break parallel daemon launches.
        let cli = Cli::try_parse_from(["leyline", "daemon"]).unwrap();
        match cli.command {
            Cmd::Daemon { nfs_port, .. } => {
                assert_eq!(nfs_port, 0, "nfs_port=0 means auto-assign");
            }
            _ => panic!("expected Daemon variant"),
        }
    }

    #[test]
    fn daemon_cdc_is_explicit_and_parseable() {
        let default_cli = Cli::try_parse_from(["leyline", "daemon"]).unwrap();
        match default_cli.command {
            Cmd::Daemon { cdc, .. } => assert!(!cdc),
            _ => panic!("expected Daemon variant"),
        }

        let enabled_cli = Cli::try_parse_from(["leyline", "daemon", "--cdc"]).unwrap();
        match enabled_cli.command {
            Cmd::Daemon { cdc, .. } => assert!(cdc),
            _ => panic!("expected Daemon variant"),
        }
    }

    /// mache spawns `leyline daemon --cdc --cdc-target source-blobs`
    /// (`internal/leyline/socket.go`): that argv must keep parsing. The
    /// removed `nodes` target is refused rather than silently mapped.
    #[test]
    fn daemon_accepts_mache_s_cdc_spawn_args_and_refuses_the_nodes_target() {
        let blobs_cli =
            Cli::try_parse_from(["leyline", "daemon", "--cdc", "--cdc-target", "source-blobs"])
                .unwrap();
        match blobs_cli.command {
            Cmd::Daemon { cdc, .. } => assert!(cdc),
            _ => panic!("expected Daemon variant"),
        }

        assert!(
            Cli::try_parse_from(["leyline", "daemon", "--cdc", "--cdc-target", "nodes"]).is_err(),
            "the removed nodes target must be refused"
        );
    }

    /// Without `--cdc` the target flag activates nothing: a target named on
    /// a disabled daemon is inert, never an implicit enable.
    #[test]
    fn cdc_target_without_the_enable_flag_activates_nothing() {
        let cli =
            Cli::try_parse_from(["leyline", "daemon", "--cdc-target", "source-blobs"]).unwrap();
        match cli.command {
            Cmd::Daemon { cdc, .. } => assert!(!cdc, "target alone must not enable CDC"),
            _ => panic!("expected Daemon variant"),
        }
    }

    #[test]
    fn execution_daemon_requires_explicit_runtime_resources() {
        let cli = Cli::try_parse_from([
            "leyline",
            "execution-daemon",
            "--cas-root",
            "/var/lib/leyline/cas",
            "--run-root",
            "/var/lib/leyline/runs",
            "--worker",
            "/usr/libexec/leyline-native-worker",
            "--catalog",
            "/etc/leyline/execution-catalog.json",
        ])
        .unwrap();
        match cli.command {
            Cmd::ExecutionDaemon {
                cas_root,
                run_root,
                worker,
                catalog,
                ..
            } => {
                assert_eq!(cas_root, Some(PathBuf::from("/var/lib/leyline/cas")));
                assert_eq!(run_root, Some(PathBuf::from("/var/lib/leyline/runs")));
                assert_eq!(worker, PathBuf::from("/usr/libexec/leyline-native-worker"));
                assert_eq!(
                    catalog,
                    PathBuf::from("/etc/leyline/execution-catalog.json")
                );
            }
            _ => panic!("expected execution-daemon command"),
        }
    }

    /// `--cas-volume` replaces `--cas-root` (bead ley-line-open-ba86d3):
    /// exactly one is required, the state directory is optional, and the
    /// size cap belongs to the volume.
    #[test]
    fn execution_daemon_takes_exactly_one_of_cas_root_and_cas_volume() {
        let rest = [
            "--run-root",
            "/runs",
            "--worker",
            "/worker",
            "--catalog",
            "/catalog.json",
        ];
        let parse = |head: &[&str]| {
            Cli::try_parse_from(
                ["leyline", "execution-daemon"]
                    .iter()
                    .chain(head)
                    .chain(&rest)
                    .copied(),
            )
        };
        let volume = |head: &[&str]| match parse(head).expect("parses").command {
            Cmd::ExecutionDaemon {
                cas_root,
                cas_volume,
                cas_volume_size_cap_gib,
                ..
            } => (cas_root, cas_volume, cas_volume_size_cap_gib),
            _ => panic!("expected execution-daemon command"),
        };
        assert_eq!(volume(&["--cas-volume"]), (None, Some(None), None));
        assert_eq!(
            volume(&["--cas-volume", "/state", "--cas-volume-size-cap-gib", "8"]),
            (None, Some(Some(PathBuf::from("/state"))), Some(8))
        );
        assert!(parse(&[]).is_err(), "one of the two is required");
        assert!(
            parse(&["--cas-root", "/cas", "--cas-volume", "/state"]).is_err(),
            "not both"
        );
        let cas = tempfile::TempDir::new().unwrap();
        let runs = Some(cas.path().join("runs"));
        let error =
            execution_cas_storage(Some(cas.path().to_path_buf()), None, Some(8), runs.clone())
                .expect_err("the size cap needs a volume");
        assert!(
            error.to_string().contains("applies to --cas-volume"),
            "{error}"
        );
        let (_, run_root) =
            execution_cas_storage(Some(cas.path().to_path_buf()), None, None, runs.clone())
                .unwrap();
        assert!(run_root.is_dir(), "an operator run root is made at start");
        assert!(
            execution_cas_storage(Some(cas.path().join("missing")), None, None, runs).is_err(),
            "an operator CAS root must exist"
        );
        assert!(
            execution_cas_storage(Some(cas.path().to_path_buf()), None, None, None).is_err(),
            "--cas-root needs --run-root"
        );
        // A volume never provisioned: start creates nothing, and each run's
        // rootfs defaults onto the volume (bead ley-line-open-741388).
        let state = tempfile::TempDir::new().unwrap();
        let (storage, run_root) =
            execution_cas_storage(None, Some(Some(state.path().to_path_buf())), Some(1), None)
                .unwrap();
        if cfg!(target_os = "macos") {
            assert_eq!(storage.cas_root(), state.path().join("cas-volume/mnt/cas"));
            assert_eq!(run_root, state.path().join("cas-volume/mnt/runs"));
            assert!(!state.path().join("cas-volume").exists());
        } else {
            assert_eq!(run_root, state.path().join("runs"));
        }
    }

    /// Bead ley-line-open-741388: `--run-root` is optional with
    /// `--cas-volume` and required with `--cas-root`; one given beside a
    /// volume is refused at start, naming both paths, when its filesystem
    /// is case-insensitive, and kept when it is on the volume.
    #[test]
    fn execution_daemon_run_root_follows_the_cas_volume() {
        let tail = ["--worker", "/worker", "--catalog", "/catalog.json"];
        let parse = |head: &[&str]| {
            Cli::try_parse_from(
                ["leyline", "execution-daemon"]
                    .iter()
                    .chain(head)
                    .chain(&tail)
                    .copied(),
            )
        };
        assert!(parse(&["--cas-volume"]).is_ok(), "no --run-root needed");
        assert!(
            parse(&["--cas-root", "/cas"]).is_err(),
            "--cas-root needs --run-root"
        );

        let state = tempfile::TempDir::new().unwrap();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let explicit = elsewhere.path().join("runs");
        let insensitive = !leyline_runtime::cas_volume::probe_sensitivity(elsewhere.path())
            .unwrap()
            .case_sensitive;
        let result = execution_cas_storage(
            None,
            Some(Some(state.path().to_path_buf())),
            Some(1),
            Some(explicit.clone()),
        );
        if insensitive {
            let error = format!("{:#}", result.expect_err("a case-insensitive run root"));
            assert!(
                error.contains(&format!(
                    "the run root {} is case-insensitive",
                    explicit.display()
                )) && error.contains("cas-volume/mnt/cas"),
                "{error}"
            );
        } else {
            assert_eq!(result.unwrap().1, explicit);
        }
        if cfg!(target_os = "macos") {
            // On the volume (Cloister's choice): kept, and left for
            // provisioning to make once the volume is attached.
            let on_volume = state.path().join("cas-volume/mnt/runs-cloister");
            let (_, run_root) = execution_cas_storage(
                None,
                Some(Some(state.path().to_path_buf())),
                Some(1),
                Some(on_volume.clone()),
            )
            .unwrap();
            assert_eq!(run_root, on_volume);
            assert!(!on_volume.exists());
        }
    }

    #[test]
    fn execution_daemon_can_select_embedded_libkrun_without_a_subprocess_provider() {
        let cli = Cli::try_parse_from([
            "leyline",
            "execution-daemon",
            "--backend",
            "micro-vm",
            "--cas-root",
            "/cas",
            "--run-root",
            "/runs",
            "--worker",
            "/worker",
            "--catalog",
            "/catalog.json",
            "--device",
            "/dev/null",
        ])
        .unwrap();
        match cli.command {
            Cmd::ExecutionDaemon {
                backend, devices, ..
            } => {
                assert_eq!(backend, ExecutionBackendKind::MicroVm);
                assert_eq!(devices, vec![PathBuf::from("/dev/null")]);
            }
            _ => panic!("expected execution-daemon command"),
        }
    }

    const EXECUTION_DAEMON: [&str; 10] = [
        "leyline",
        "execution-daemon",
        "--cas-root",
        "/cas",
        "--run-root",
        "/runs",
        "--worker",
        "/worker",
        "--catalog",
        "/catalog.json",
    ];

    /// A source tree is what a run's workspace share serves; without one
    /// the daemon serves none, and the share's timeouts default to
    /// `Freshness::default()`.
    #[test]
    fn execution_daemon_serves_workspaces_from_a_source_tree() {
        let cli = Cli::try_parse_from(EXECUTION_DAEMON).unwrap();
        match cli.command {
            Cmd::ExecutionDaemon {
                source,
                language,
                workspace,
                ..
            } => {
                assert_eq!(source, None);
                assert_eq!(language, None);
                assert_eq!(workspace.freshness(), leyline_storefs::Freshness::default());
            }
            _ => panic!("expected execution-daemon command"),
        }

        let mut arguments = EXECUTION_DAEMON.to_vec();
        arguments.extend([
            "--source",
            "/repo",
            "--language",
            "go",
            "--workspace-ttl-ms",
            "4000",
            "--workspace-changed-ttl-ms",
            "250",
            "--workspace-change-window-ms",
            "9000",
        ]);
        let cli = Cli::try_parse_from(arguments).unwrap();
        match cli.command {
            Cmd::ExecutionDaemon {
                source,
                language,
                workspace,
                ..
            } => {
                assert_eq!(source, Some(PathBuf::from("/repo")));
                assert_eq!(language.as_deref(), Some("go"));
                assert_eq!(
                    workspace.freshness(),
                    leyline_storefs::Freshness {
                        settled: Duration::from_millis(4000),
                        changed: Duration::from_millis(250),
                        window: Duration::from_millis(9000),
                    }
                );
            }
            _ => panic!("expected execution-daemon command"),
        }
    }
}
