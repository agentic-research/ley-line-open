use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use nono::{AccessMode, CapabilitySet, Sandbox, UnixSocketMode};

use crate::ExecutionError;
use crate::confinement::{
    CommittedConfinement, ConfinementManifest, Dimensions, FsGrant, GuestSocketEndpoint,
    UnixSocketGrant,
};

use super::plan::{KRUN_TSI_HIJACK_INET, KrunConfig};

/// Host resources required after the worker irreversibly drops ambient
/// authority. Runtime files are read-only; device nodes require read/write
/// access for the virtualization API.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmmHostResources {
    pub runtime_files: Vec<PathBuf>,
    pub devices: Vec<PathBuf>,
}

pub fn build_capabilities(
    config: &KrunConfig,
    resources: &VmmHostResources,
) -> Result<CapabilitySet, ExecutionError> {
    build_process_capabilities(
        &config.rootfs.canonical_path,
        &resources.runtime_files,
        &resources.devices,
    )
}

/// The `confinement/v1` manifest this backend compiles for one worker.
///
/// The common fail-closed policy for a native or VMM worker: the rootfs is
/// the only read/write tree, runtime libraries are read-only, device paths
/// are explicitly read/write, and no network capability is granted. Keeping
/// it independent of libkrun stops a native nono backend from silently
/// widening authority as that backend is built out.
///
/// ADR-0035 §1: the applied `CapabilitySet` and the declared
/// `confinementDigest` must be projections of one object. This is that
/// object. `build_process_capabilities` derives the CapabilitySet *from* it
/// rather than beside it, so a policy change that skipped the manifest would
/// not compile.
///
/// The trailing slash on the rootfs is load-bearing: `confinement/v1` §2
/// distinguishes a directory subtree from a single file by it, and that
/// distinction is exactly nono's `allow_path` vs `allow_file`. Encoding it in
/// the path rather than in a separate flag keeps the manifest self-describing
/// — a reader of the JSON can tell which grant a path is.
/// The path the attested manifest names for the run's writable root.
///
/// Symbolic, and deliberately not the host's realization. The materialized
/// rootfs lives at `<run_root>/rootfs` where `run_root` is a per-run temporary
/// directory, so naming it here would put a fresh random component into every
/// digest — and a digest nobody can predict is a digest no issuer can commit
/// to. `RunGrant.confinementDigest` would then have no satisfying value: the
/// drift check could only ever reject.
///
/// Not a loss of coverage. What matters about the rootfs is its CONTENT, and
/// that is attested independently — `ResolvedRootfs.digest` is verified against
/// the manifest by `verify_ephemeral_rootfs` before anything runs, and reaches
/// the receipt as `inputRoots`. The host path is an implementation detail of
/// where those verified bytes were placed.
///
/// `confinement/v1`'s own pinned vector shows the intended shape — stable,
/// meaningful paths like `/var/lib/bundle-X/`, not tempdirs.
pub const ATTESTED_RUN_ROOTFS: &str = "/run/rootfs/";

/// Which process the calling tier confines — the distinction every per-tier
/// decision in this module derives from.
///
/// On the native tier the confined process IS the workload, so a dimension
/// compiled into the nono profile is a right the workload holds, with
/// workload semantics: §6 `bind` must be refused there because no
/// `UnixSocketMode` withholds `connect(2)`.
///
/// On the microVM tier the confined process is the VMM HOST, and the
/// workload's boundary is the hypervisor: §4 is delivered by the guest port
/// map, §6 by vsock↔UNIX-socket mappings (`add_vsock_port`), and the
/// serve-without-dial clause of §6 `bind` is enforced by the muxer answering
/// a guest-originated `VSOCK_OP_REQUEST` on a `listen=true` port with a
/// reset — a boundary, not a filter. The VMM's own nono profile then needs
/// the HOST half of each channel (dial or bind the UNIX socket for the
/// muxer), which is a different projection of the same attested document,
/// not a different document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// The confined process is the workload; dimensions carry workload
    /// semantics.
    Native,
    /// The confined process is the VMM host; the workload's boundary is the
    /// hypervisor, and the nono profile carries the VMM-side projection.
    MicroVm,
}

pub fn confinement_manifest(
    runtime_files: &[PathBuf],
    devices: &[PathBuf],
    authorized: Option<&ConfinementManifest>,
) -> Result<ConfinementManifest, ExecutionError> {
    // Fallible now that §2 refuses relative and traversing paths at the point
    // the grant is made. A caller handing us a relative `--runtime-file` gets
    // an error naming the path, instead of a manifest that digests cleanly and
    // describes a grant the spec forbids.
    let mut manifest =
        ConfinementManifest::new().with_fs_grant(FsGrant::read_write(ATTESTED_RUN_ROOTFS))?;
    for path in runtime_files {
        manifest = manifest.with_fs_grant(FsGrant::read_only(path.display().to_string()))?;
    }
    for path in devices {
        manifest = manifest.with_fs_grant(FsGrant::read_write(path.display().to_string()))?;
    }
    // §4 is the one dimension a grant can originate, and the ONLY source is the
    // authorized document — never the `ExecutionRequest`, which is caller
    // intent. `authorization.rs` has already refused any grant whose carried
    // document does not digest to the `confinementDigest` it names, so what
    // arrives here has an issuer behind it.
    //
    // Taken INTO the manifest rather than applied beside it, which is what
    // keeps ADR-0035 §1 true: the digest the worker attests is computed over
    // this document, so the listener is inside the object the receipt commits
    // to instead of being a grant nothing describes.
    //
    // The digest therefore changes when a listener is declared, and an issuer
    // has to predict it. That is achievable precisely because the other inputs
    // are stable: the rootfs is symbolic (ATTESTED_RUN_ROOTFS), and runtime
    // files and devices come from `KrunWorkerConfig` — deployment
    // configuration fixed when the backend is constructed, not per-run values.
    // An issuer configured for a deployment can compute this document exactly.
    //
    // §2, §3 and §5 are deliberately NOT merged on any tier. §2 would widen
    // what LLO grants itself, and §3/§5 are refused by the compiler on both
    // tiers — merging a dimension whose tier refuses it would turn a clean
    // refusal into a digest mismatch, a worse diagnostic for the same outcome.
    // Every grant, not the first: a fold that took one listener of N would
    // still be caught by the equality contract below, but as a refusal of a
    // document the tier can deliver.
    if let Some(authorized) = authorized {
        for grant in authorized.dimensions().ports {
            manifest = manifest.with_port_bind(grant.bind(), grant.address())?;
        }
    }
    // §6 folds on both tiers, because both deliver it — through different
    // mechanisms, which is `Tier`'s concern at compile time, not the fold's.
    // The native tier compiles it into the workload's own nono profile
    // (Seatbelt per-path; the named Landlock ABI refusal on Linux); the
    // microVM tier delivers it as vsock↔UNIX-socket mappings
    // (`vsock_unix_mappings`, consumed by `prepare_vm`), where the
    // serve-without-dial clause is held by the muxer's reset rather than by
    // any filter.
    //
    // This is the dimension cloister's macOS shim needs: their
    // harness-sandbox names the exact design ("a connect-only UDS grant IS
    // enforceable where a port is not") because Seatbelt grants network-bind
    // and network-inbound UNQUALIFIED whenever localhost TCP is allowed at
    // all, so their TCP shim channel rides an acknowledged un-enforced hole
    // (CLOISTER_ACCEPT_UNENFORCED_BIND). A §6 connect grant closes that hole
    // FOR A WORKLOAD THAT CAN DIAL A UNIX SOCKET: the compiled capability set
    // then carries no TCP capability at all — `block_network()` with no port.
    //
    // That scoping is load-bearing, and cloister verified its limit: the
    // stock harnesses cannot take this deal. Their API transport is TCP-only
    // — a `unix://` proxy URL has no host:port, so the proxy is discarded and
    // HTTPS rides `net.connect({host, port})`; the binary's `unix://` code is
    // Bun's inspector, a different subsystem — and Codex's UDS support
    // likewise governs its own sandbox map, not its egress. So for harness
    // workloads the TCP shim channel survives, the acknowledgment with it,
    // and the residual problem is nono's Seatbelt emission: outbound-to-
    // localhost cannot be granted without unqualified bind+inbound, though
    // Codex's separate `allow_local_binding` permission is evidence the
    // distinction is expressible (cloister 2d420c — theirs, not ours).
    if let Some(authorized) = authorized {
        for grant in authorized.dimensions().unix_sockets {
            manifest = manifest.with_unix_socket(grant.clone())?;
        }
        if let Some(namespace) = authorized.dimensions().guest_state {
            manifest = manifest.with_guest_state(namespace)?;
        }
    }
    // §3 `connectLocal` — the third dimension a grant may originate, and the
    // first with no platform split between the native tiers: Landlock scopes
    // ConnectTcp per port, and Seatbelt scopes network-outbound per port
    // (measured — ADR-0037, `ley-line-open-e41717`). Refused on the microVM
    // tier, where the workload's egress boundary is the hypervisor.
    if let Some(authorized) = authorized {
        for port in authorized.dimensions().connect_local {
            manifest = manifest.with_connect_local(*port)?;
        }
    }
    // A carried document is a COMMITMENT, not a menu. The folds above take §4
    // and §6 — the two dimensions a grant can originate — and everything
    // else in the compiled document is LLO's own policy, so if the two still
    // differ, some clause the issuer committed to is not the policy this
    // worker would apply. Without this check that surfaced as a bare
    // "confinement drift" digest mismatch from the supervisor: refused, never
    // widened, but an error naming neither the dimension nor the reason —
    // exactly the diagnostic downgrade the comment above warns folding would
    // cause, produced instead by not folding. Found by cloister, whose §6
    // grant for the macOS shim would have hit it first.
    //
    // Equality, not subset: an authorized document carrying an EXTRA §2 grant
    // must also be refused here, because the alternative is a workload running
    // under narrower filesystem authority than its issuer signed for, with the
    // drift check as the only witness. The issuer can always satisfy this —
    // every input to the compiled document is deployment configuration or the
    // symbolic rootfs, none of it per-run.
    if let Some(authorized) = authorized
        && *authorized != manifest
    {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1: the authorized document commits to dimension(s) this \
             tier's compiled policy does not carry ({}). The compiled document is \
             LLO's own policy plus the §4 listener a grant may originate; a carried \
             clause outside that cannot take effect, and proceeding would refuse \
             the run later as a digest mismatch that names no dimension. Narrow \
             the document to what this tier compiles, or drop the dimension.",
            differing_dimensions(authorized, &manifest).join(", ")
        )));
    }
    // No `network` block at all. §3: an omitted block means no egress, which
    // is what `block_network()` enforces — so declaring an empty allow-list
    // would say the same thing twice, in two places that could disagree.
    Ok(manifest)
}

/// Which of the five dimensions differ, by section name, for the refusal
/// above. Exhaustive by the same construction `capabilities_from_manifest`
/// uses: destructuring `Dimensions` means a sixth dimension fails to compile
/// here rather than being silently absent from a diagnostic.
fn differing_dimensions(a: &ConfinementManifest, b: &ConfinementManifest) -> Vec<&'static str> {
    let Dimensions {
        fs_allow: a_fs,
        allow_hosts: a_hosts,
        ports: a_port,
        credential_source: a_cred,
        unix_sockets: a_sockets,
        guest_state: a_state,
        connect_local: a_connect,
    } = a.dimensions();
    let Dimensions {
        fs_allow: b_fs,
        allow_hosts: b_hosts,
        ports: b_port,
        credential_source: b_cred,
        unix_sockets: b_sockets,
        guest_state: b_state,
        connect_local: b_connect,
    } = b.dimensions();
    let mut differing = Vec::new();
    if a_fs != b_fs {
        differing.push("§2 fs.allow");
    }
    if a_hosts != b_hosts {
        differing.push("§3 network.allowHosts");
    }
    if a_port != b_port {
        differing.push("§4 port.bind");
    }
    if a_cred != b_cred {
        differing.push("§5 credentialSource");
    }
    if a_sockets != b_sockets {
        differing.push("§6 unixSocket.allow");
    }
    if a_state != b_state {
        differing.push("§2 guestState");
    }
    if a_connect != b_connect {
        differing.push("§3 network.connectLocal");
    }
    differing
}

pub fn build_process_capabilities(
    rootfs: &Path,
    runtime_files: &[PathBuf],
    devices: &[PathBuf],
) -> Result<CapabilitySet, ExecutionError> {
    capabilities_from_manifest(
        &confinement_manifest(runtime_files, devices, None)?.commit(None)?,
        rootfs,
        Tier::MicroVm,
    )
}

/// Compile a committed policy into the `CapabilitySet` nono applies.
///
/// Takes a [`CommittedConfinement`], not a manifest (bead
/// `ley-line-open-7a3109`): the set is compiled from the policy parsed back
/// from the digested bytes, and holding one means the policy went through
/// [`ConfinementManifest::commit`], which compared it with the run's
/// commitment when the run carries one.
///
/// A trailing slash selects `allow_path` (directory subtree); anything else
/// is `allow_file`. nono rejects a directory passed to `allow_file` and a
/// non-directory passed to `allow_path`, so a manifest that mislabels a path
/// fails here rather than granting the wrong shape.
///
/// This compiles confinement/v1 **directly**, deliberately bypassing nono's own
/// `CapabilityManifest` and its `TryFrom<&CapabilityManifest> for CapabilitySet`.
/// The two manifest shapes diverge structurally — `credentials` alone is an array
/// of objects against confinement/v1's scalar `credentialSource`, so no
/// field-for-field mapping exists — and routing through nono's would put a second
/// shape between the object whose digest is attested and the policy actually
/// applied, which is the drift the single manifest exists to prevent. The full
/// field-by-field mapping and the rationale are ADR-0035's second open question
/// (bead `ley-line-open-c17486`).
pub fn capabilities_from_manifest(
    committed: &CommittedConfinement,
    run_rootfs: &Path,
    tier: Tier,
) -> Result<CapabilitySet, ExecutionError> {
    compile_capabilities(committed, run_rootfs, tier, None)
}

fn compile_capabilities(
    committed: &CommittedConfinement,
    run_rootfs: &Path,
    tier: Tier,
    state: Option<&GuestState>,
) -> Result<CapabilitySet, ExecutionError> {
    let manifest = committed.manifest();
    // Exhaustive by construction: no `..`, so a fifth dimension is a compile
    // error here rather than a clause this function silently ignores. §5 is in
    // this list because it was NOT before — `credential_source` had no accessor
    // at all, so a manifest could declare a vault binding that nothing read and
    // the attested digest still committed to it.
    let Dimensions {
        fs_allow,
        allow_hosts,
        ports,
        credential_source,
        unix_sockets,
        connect_local,
        guest_state,
    } = manifest.dimensions();

    let mut capabilities = CapabilitySet::new();
    if let Some(namespace) = guest_state {
        // §2 `guestState` is a guest mount: the native tier has no guest to
        // mount it in, and the microVM tier grants the VMM only the directory
        // the worker leased for exactly this namespace (§9 condition 6).
        let state = state
            .filter(|state| tier == Tier::MicroVm && state.namespace == namespace)
            .ok_or_else(|| {
                ExecutionError::invalid(format!(
                    "confinement/v1 guestState {namespace:?} is a microVM guest mount at \
                     /data; this {tier:?} tier has no leased state directory for it"
                ))
            })?;
        capabilities = capabilities
            .allow_path(state.path(), AccessMode::ReadWrite)
            .map_err(nono_error)?;
    }
    for grant in fs_allow {
        let (path, mode) = match grant {
            FsGrant::ReadOnly(path) => (path.as_str(), AccessMode::Read),
            FsGrant::ReadWrite { path } => (path.as_str(), AccessMode::ReadWrite),
        };
        // The one substitution: the attested document names the symbolic root,
        // the applied policy names where those verified bytes actually landed.
        // Everything else is a real host path already and passes through.
        let resolved = if path == ATTESTED_RUN_ROOTFS {
            format!("{}/", run_rootfs.display())
        } else {
            path.to_owned()
        };
        let path = resolved.as_str();
        capabilities = if let Some(directory) = path.strip_suffix('/') {
            capabilities
                .allow_path(Path::new(directory), mode)
                .map_err(nono_error)?
        } else {
            capabilities
                .allow_file(Path::new(path), mode)
                .map_err(nono_error)?
        };
    }

    // §6 local channels. Enforceable on Seatbelt, and NOT on Landlock — the
    // exact mirror of §4, which is enforceable on Landlock and not on Seatbelt.
    //
    // I wrote the opposite here first, and it was wrong. Be precise about *why*
    // it is refused, because the imprecise version of this claim expires:
    //
    //   - `AccessNet` is `BindTcp | ConnectTcp` and nothing else, at every ABI
    //     the crate knows (landlock-0.4.5/src/net.rs:45, `from_all` for V4..V7).
    //     No network right ever covers AF_UNIX. That part is durable.
    //   - But pathname-AF_UNIX *is* expressible on Linux as of Landlock ABI 9
    //     (kernel 7.1): `LANDLOCK_ACCESS_FS_RESOLVE_UNIX`, an AccessFs right,
    //     restricts `connect(2)` and `sendmsg(2)`-with-recipient per path.
    //     So "Landlock cannot express §6" is false in general and must not be
    //     written down as if it were a property of the dimension.
    //
    // What is true *here* is narrower and entirely about this stack:
    //   - landlock 0.4.5 tops out at ABI V7 (compat.rs:57-75); it has no
    //     `RESOLVE_UNIX` constant to emit.
    //   - nono targets ABI 5, and reads `unix_socket_capabilities()` in exactly
    //     one enforcement backend — `sandbox/macos.rs:429` — and zero times in
    //     `sandbox/linux.rs`.
    // A §6 grant therefore compiles to nothing on this tier today.
    //
    // So the refusal is not conservatism, it is the §3/§5 rule applied to the
    // dimension I added while fixing that very defect: a clause a tier cannot
    // enforce must be a rejection, never a silent pass-through into an
    // identity-committed digest. Routing a channel through a socket rather than
    // a port does not close the platform gap — it swaps which platform has one.
    // NATIVE tier only: on the microVM tier the workload's §6 boundary is the
    // hypervisor — the guest can only reach vsock ports that have mappings
    // (`vsock_unix_mappings`), and Landlock neither mediates AF_UNIX connect
    // at this ABI nor needs to. What this profile carries under MicroVm is
    // the VMM's HOST half of each channel, below.
    #[cfg(target_os = "linux")]
    if workload_declares_unix_sockets(tier, unix_sockets) {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 unixSocket.allow is not enforceable by the \
             Landlock ABI this build targets, so the {} declared socket \
             grant(s) would compile to nothing while the attested digest \
             committed to them. Per-path AF_UNIX mediation exists upstream as \
             LANDLOCK_ACCESS_FS_RESOLVE_UNIX (ABI 9, kernel 7.1), but the \
             landlock crate here stops at ABI 7 and nono targets ABI 5 and \
             consults unix_socket_capabilities() only in its macOS backend. \
             Use §4 port.bind on this tier, which Landlock does filter per port.",
            unix_sockets.len()
        )));
    }

    for grant in unix_sockets {
        let path = grant.path();
        refuse_guest_endpoint_off_the_guest_tier(tier, grant)?;
        let mode = match tier {
            Tier::Native => unix_socket_mode(grant)?,
            Tier::MicroVm => vmm_unix_socket_mode(grant),
        };

        // Trailing slash is a directory of sockets, exactly as in §2. The
        // spelling is shared on purpose: a reader of the JSON should not have
        // to learn two conventions for "this names a tree, not a leaf".
        capabilities = if let Some(directory) = path.strip_suffix('/') {
            capabilities
                .allow_unix_socket_dir(Path::new(directory), mode)
                .map_err(nono_error)?
        } else {
            capabilities
                .allow_unix_socket(Path::new(path), mode)
                .map_err(nono_error)?
        };
        // On the microVM tier the VMM is the process that binds a `bind`
        // grant's socket: libkrun's muxer creates it at `path` when the vsock
        // device activates. `bind(2)` makes a filesystem node, and Seatbelt
        // checks that as `file-write-create` on the path, separately from the
        // `network-bind` the socket capability emits. nono's library leaves
        // that filesystem half to its caller (`emit_unix_socket_rules`: "the
        // CLI-side sugar in nono-cli auto-registers the fs grant"), so
        // without this rule the bind is denied, libkrun logs a warning, and
        // the declared channel silently never exists — a delivered-in-the-
        // digest, dead-on-the-host grant (bead ley-line-open-7d4d45, found by
        // the live-guest test). One literal leaf, never the parent directory:
        // the VMM may create this socket and nothing beside it.
        #[cfg(target_os = "macos")]
        if vmm_creates_socket(tier, grant) {
            capabilities = capabilities
                .platform_rule(socket_create_rule(Path::new(path))?)
                .map_err(nono_error)?;
        }
    }

    // §3 egress. nono's CapabilitySet filters by PORT, never by hostname —
    // host-based egress is nono's *manifest* `network.allow_domains`, which
    // rides its proxy path, not the `apply_auto` path this compiles to. So a
    // manifest declaring allowHosts describes something this tier cannot
    // enforce, and the answer is to say so rather than to block everything and
    // let the digest attest a policy that never took effect.
    //
    // The failure direction is closed either way — dropping the grant leaves
    // the sandbox stricter than the manifest. That is exactly why it needs an
    // error: a silent over-restriction still means the attested confinement
    // digest commits to a document whose §3 had no effect, which is the drift
    // ADR-0035 exists to prevent, one dimension over.
    if !allow_hosts.is_empty() {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §3 network.allowHosts is not enforceable on this tier: \
             nono filters by port, not by hostname, so the {} declared host(s) \
             would be silently dropped. Route host-scoped egress through the \
             proxy, or omit the dimension.",
            allow_hosts.len()
        )));
    }

    // §5 credential binding. LLO does not route through nono's keystore on the
    // `apply_auto` path, so a declared vault backend has no reader here.
    //
    // This arm is the one the `Dimensions` destructure exists for. Before it,
    // §5 was not merely unenforced — it was unreadable, with no accessor on the
    // manifest at all, so `capabilities_from_manifest` could not have refused it
    // even if someone had thought to. A test file asserting "every dimension is
    // enforced or refused" covered three of four and looked complete.
    if let Some(source) = credential_source {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §5 credentialSource {source:?} is not enforceable on \
             this tier: the apply_auto path compiles to a CapabilitySet, which \
             carries no credential binding, so the vault would be declared and \
             never applied. Vend credentials through the proxy, or omit the \
             dimension."
        )));
    }

    // §4 listeners. On Linux this is exactly the shape cloister-harness runs
    // today — deny everything, then open each declared loopback port. On macOS
    // it cannot be expressed at all; see below.
    //
    // A refusal of any one grant refuses the whole set: compiling the grants
    // that pass and
    // dropping the rest would attest N listeners and deliver fewer — the
    // declared-but-dead class §9 condition 6 forbids, one grant at a time.
    for grant in ports {
        let (bind, address) = (grant.bind(), grant.address());
        // §4 defaults to 127.0.0.1 and requires anything wider to be declared
        // explicitly. That declaration is precisely what cannot be honoured
        // here: with Landlock filtering on port alone, a grant for 0.0.0.0 and
        // a grant for loopback compile to the identical rule, so accepting the
        // wider one would attest an exposure decision nothing enforces.
        let loopback = matches!(
            address,
            None | Some("127.0.0.1") | Some("localhost") | Some("::1")
        );
        if !loopback {
            return Err(ExecutionError::invalid(format!(
                "confinement/v1 §4 port.address {:?} is not enforceable on this tier: \
                 nono filters by port, not by bind address, so a non-loopback \
                 listener compiles to the same rule as a loopback one. §4 requires \
                 exposure beyond loopback to be an explicit declaration, and this \
                 tier cannot honour that declaration.",
                address.unwrap_or_default()
            )));
        }
        // Seatbelt cannot filter bind or inbound by port. nono says so in its
        // own source and then emits the blanket rule anyway, because there is
        // nothing narrower to emit:
        //
        //   // Seatbelt cannot filter bind/inbound by port
        //   (allow network-bind)
        //   (allow network-inbound)
        //     — nono-0.71.0/src/sandbox/macos.rs:838-840, NetworkMode::Blocked
        //       with has_localhost_tcp, which is precisely this configuration.
        //
        // Seatbelt scopes the OUTBOUND direction per port. §4 is about the bind
        // direction, and there it is all-or-nothing: declaring one listener
        // would grant the workload every port on every address.
        //
        // This refusal is the §3/§4 rule applied to itself. An earlier version
        // of this function granted the port here and refused only a non-loopback
        // ADDRESS, on the reasoning that "a non-loopback listener compiles to
        // the same rule as a loopback one, so accepting the wider one would
        // attest an exposure decision nothing enforces". That argument is
        // stronger on the port axis on macOS — `bind: 8443` and `bind: anything`
        // compile identically — and it was applied to the address axis on the
        // platform where the port axis is the broken one.
        // NATIVE tier only: the refusal is about what the WORKLOAD's own
        // profile can express, and under MicroVm the workload's §4 boundary
        // is not this profile at all — it is the guest port map, which
        // exposes exactly the declared ports, on loopback, and nothing else
        // (`worker.rs`). That holds because of LLO libkrun patch 0008: before
        // it the map only renamed ports, and this profile's unqualified bind
        // published every guest listener (bead ley-line-open-7d4d45).
        // What this profile carries under MicroVm is the VMM's host half:
        // with hijacking on, the VMM process is what actually binds, so it
        // needs the TCP capability, and Seatbelt's unqualified bind is
        // latitude granted to the TCB — the same standing the muxer already
        // has — not to the workload.
        #[cfg(target_os = "macos")]
        if matches!(tier, Tier::Native) {
            return Err(ExecutionError::invalid(format!(
                "confinement/v1 §4 port.bind {bind} is not enforceable on Seatbelt: \
                 macOS cannot filter bind by port, so nono emits an unqualified \
                 `(allow network-bind)` and declaring one listener would grant \
                 every listener on every address. Run the listener tier on Linux, \
                 use §6 unixSocket.allow (which Seatbelt filters per path), or \
                 omit the dimension."
            )));
        }
        // Landlock filters per port (`NetPort::new(port, AccessNet::BindTcp)`),
        // so on Linux the grant means what §4 says. Loopback-only is a
        // property of the `block_network()` below rather than of this call —
        // the filter is by port, not by destination IP.
        capabilities = capabilities.allow_localhost_port(bind);
    }

    // §3 `connectLocal` — the workload dials one loopback port and may not
    // bind it. The whole dimension rests on `proxy_only` being the ONE builder
    // that compiles to connect-without-bind on both platforms:
    //
    //   allow_tcp_connect     Linux only — errors on macOS (macos.rs:857)
    //   allow_localhost_port  bidirectional by definition; on macOS its
    //                         bind/inbound is blanket. This is the hole.
    //   proxy_only            macOS: (allow network-outbound (remote tcp
    //                         "localhost:N")) with bind_ports empty, so no
    //                         network-bind and no network-inbound is emitted.
    //                         Linux: a NetPort rule for that port.
    //
    // A third fact, from cloister, that only bites an embedder going through
    // nono's CapabilityManifest rather than its CapabilitySet: the good path
    // is unreachable from that surface at all. `manifest_convert.rs:51` maps
    // NetworkMode::Proxy to `ProxyOnly { port: 0, bind_ports: vec![] }` —
    // "Port 0 is a placeholder, the CLI fills in the actual proxy port" — so
    // a manifest embedder cannot NAME the port and gets pushed onto the
    // bidirectional list to express a unidirectional need. LLO is unaffected
    // because it compiles confinement/v1 straight to a CapabilitySet
    // (`capabilities_from_manifest`, deliberately bypassing nono's manifest),
    // but anyone reading this for the pattern should know the surface they
    // reach for is the broken one.
    //
    // AND THE MODE ALONE IS NOT ENOUGH. The emitter's trigger is the LIST:
    // `if !bind_ports.is_empty() || has_localhost_tcp`. A populated
    // `localhost_ports` re-adds bind and inbound underneath a mode that still
    // reads ProxyOnly — so setting the mode while leaving the bidirectional
    // list populated silently reopens the hole. Cloister hit exactly this
    // fixing 2d420c; both halves were required.
    //
    // Measured rather than assumed, because the claim it rests on ("Seatbelt
    // cannot separate outbound from bind") was believed by both implementers
    // until it was run: connect to the granted port succeeds, bind gets EPERM,
    // connect to an ungranted port gets EPERM, and the control — bind WITH the
    // grant — succeeds. ADR-0037; probes on `ley-line-open-e41717`.
    //
    // Refused on the microVM tier: there the workload is the guest, whose
    // egress crosses the hypervisor, and this profile confines the VMM host.
    // Granting the VMM a dial right the guest cannot use would attest a
    // channel the workload does not have — §9 condition 6.
    if let Some((&connect, further)) = connect_local.split_first() {
        if matches!(tier, Tier::MicroVm) {
            return Err(ExecutionError::invalid(format!(
                "confinement/v1 §3 network.connectLocal {connect_local:?} is not deliverable \
                 on the microVM tier: the workload runs in the guest and reaches the \
                 host only over vsock, which pairs a guest port with a host UNIX \
                 SOCKET and has no TCP analogue. Carrying it would require socket \
                 hijacking, which converts the boundary from channels the guest was \
                 given into the guest's sockets being carried out. Declare §6 \
                 unixSocket.allow instead — this tier delivers it — and bridge to \
                 TCP host-side if the upstream needs it."
            )));
        }
        // ONE port: unchanged from the single-valued dimension. `proxy_only`
        // sets the network MODE, so it replaces the `block_network()` this
        // function otherwise ends with rather than adding to it. Both are
        // closed by default; ProxyOnly is Blocked plus exactly one outbound
        // destination.
        if further.is_empty() {
            let binds: Vec<u16> = ports.iter().map(|grant| grant.bind()).collect();
            capabilities = if binds.is_empty() {
                capabilities.proxy_only(connect)
            } else {
                // §4 and §3 together. Only reachable on Linux, since §4 is
                // refused above on Seatbelt.
                capabilities.proxy_only_with_bind(connect, binds)
            };
            return Ok(capabilities);
        }
        // TWO OR MORE ports (ley-line-open-e2c33f). nono's ProxyOnly mode
        // carries exactly one destination, so the list compiles per platform
        // to the same per-port rule each kernel already enforces:
        //
        //   Linux: deny-all plus one Landlock `ConnectTcp` rule per port
        //     (`allow_tcp_connect`). Deliberately NOT ProxyOnly-plus-extras:
        //     on a kernel without Landlock network rules (ABI < 4) nono falls
        //     back to a seccomp proxy filter that knows only ProxyOnly's one
        //     port and would drop the rest without a word. Blocked mode with
        //     per-port rules has no seccomp fallback, so that kernel refuses
        //     the whole set at apply — loud, never narrower than attested.
        //   macOS: ProxyOnly for the first port, and for each further port the
        //     exact rule ProxyOnly emits for its own — `(allow network-outbound
        //     (remote tcp "localhost:N"))` — as a platform rule. Platform rules
        //     are emitted after the network block, and an `allow` scoped to
        //     one remote port adds that destination and nothing else: no
        //     network-bind, no network-inbound, since `bind_ports` and
        //     `localhost_ports` stay empty.
        #[cfg(target_os = "linux")]
        {
            capabilities = capabilities.block_network();
            for port in connect_local {
                capabilities = capabilities.allow_tcp_connect(*port);
            }
            return Ok(capabilities);
        }
        #[cfg(not(target_os = "linux"))]
        {
            // §4 is refused above on Seatbelt, so there are no binds here.
            capabilities = capabilities.proxy_only(connect);
            for port in further {
                capabilities = capabilities
                    .platform_rule(format!(
                        "(allow network-outbound (remote tcp \"localhost:{port}\"))"
                    ))
                    .map_err(nono_error)?;
            }
            return Ok(capabilities);
        }
    }

    Ok(capabilities.block_network())
}

/// Resolve one §6 grant to the `UnixSocketMode` it compiles to, or refuse it.
///
/// Split out of `capabilities_from_manifest` because both refusals below are
/// properties of the DIMENSION, not of the tier, while the caller's §6 arm is
/// platform-gated: on Linux it refuses every socket grant for the Landlock ABI
/// reason, so nothing past that arm is reachable there. Inline, that made both
/// conditions dead code on the only platform CI runs — which is exactly what
/// cargo-mutants reported, as surviving mutants that no test driving the public
/// compile path could kill, because on Linux there is no path to drive.
///
/// A free function is the smallest thing that fixes that: the decisions stay
/// where they were, and they become reachable from a test on every platform
/// without either pretending the compile path is portable or relaxing the
/// Linux refusal to make room for a test.
fn unix_socket_mode(grant: &UnixSocketGrant) -> Result<UnixSocketMode, ExecutionError> {
    let path = grant.path();

    // §6 `bind` is serve-without-dial: it grants `bind(2)` and WITHHOLDS
    // `connect(2)`. nono's `UnixSocketMode` has no bind-only member — the
    // pair is `Connect | ConnectBind` — so neither available value carries
    // the mode. `ConnectBind` would add the `connect(2)` the grant exists to
    // withhold, and `Connect` inverts it outright. Widening is the failure
    // this dimension was added while fixing, so refuse.
    //
    // The mode is not unenforceable in general: the hypervisor tier does
    // enforce exactly it, because a `krun_add_vsock_port2` mapping with
    // `listen=true` answers a guest-originated connect with a reset. That is
    // a boundary, not a filter — it enforces by not constructing the dial
    // path at all — which is why it can hold a clause a filter cannot.
    if !grant.permits_connect() {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 unixSocket.allow mode {:?} for {path:?} is not \
             enforceable through a CapabilitySet: the only modes available are \
             connect and connect-bind, and granting connect-bind would add the \
             connect(2) this mode exists to withhold. Serve-without-dial is a \
             hypervisor-tier construction (a listen=true vsock port mapping), \
             not a sandbox filter.",
            grant.mode()
        )));
    }

    let mode = if grant.permits_bind() {
        UnixSocketMode::ConnectBind
    } else {
        UnixSocketMode::Connect
    };

    // §6 `connect` names an endpoint SOMEONE ELSE owns, and nono requires it
    // to exist: `UnixSocketCapability::new_file` canonicalizes the path, and
    // it only tolerates a missing leaf when the mode permits `bind(2)` — its
    // reasoning being that bind will create the file. That reasoning does not
    // cover the case this dimension exists for, where the peer binds and the
    // grantee only dials.
    //
    // The requirement is nonetheless real and must not be papered over. The
    // two ways to "fix" it here are both widenings: granting the parent
    // directory would cover every socket in it, and passing ConnectBind would
    // add the `bind(2)` a connect grant deliberately withholds. Canonicalization
    // is also load-bearing rather than incidental — resolving the leaf is what
    // stops a symlink planted at the path from redirecting the grant to some
    // other endpoint, which is exactly the §6 redirect hazard.
    //
    // So the endpoint must be bound before confinement is applied. That is an
    // ordering contract (README §6), and the deployment satisfies it naturally:
    // the proxy binds, then the confined child is spawned. What was wrong was
    // letting it surface as `BackendFailed: ... Path does not exist`, which
    // reads as an internal fault rather than as the contract it is. Check it
    // here so the diagnostic names the dimension, the path, and the ordering.
    if !grant.permits_bind()
        && let Some(socket) = path.strip_suffix('/').is_none().then_some(path)
        && !Path::new(socket).exists()
    {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 unixSocket.allow grants connect(2) on {socket:?}, \
             but nothing is bound there yet. A connect grant names an endpoint \
             owned by another process, and it is resolved — not merely recorded \
             — when confinement is applied, so that a symlink planted at the \
             path cannot redirect the grant. Bind the endpoint before starting \
             the confined workload. This is an ordering requirement, not a \
             malformed manifest: the same document compiles once the peer is up."
        )));
    }

    Ok(mode)
}

/// The confinement a worker applies for `request`, bound to the grant's
/// commitment before anything is applied (bead `ley-line-open-7a3109`).
///
/// One function for both tiers. It compiles LLO's policy for this deployment
/// (`runtime_files`, `devices`) with the grant-originated dimensions folded in
/// from the carried document, then [`ConfinementManifest::commit`]s it to the
/// request's `confinement_digest`:
///
/// - a digest that does not match is refused by name ("confinement drift"),
///   in the worker, before the rootfs is read, the sandbox applied, the VM
///   built or the child spawned. The supervisor's comparison of the readiness
///   event stays as a second check, but readiness is written immediately
///   before the workload starts, so it could not by itself stop a drifting
///   run from starting;
/// - a carried document with no digest is refused: there would be nothing to
///   hold the folded dimensions to;
/// - no document and no digest is a direct `Backend::start` embedder's run,
///   which binds the deployment policy and attests it.
pub fn committed_confinement(
    request: &crate::ExecutionRequest,
    runtime_files: &[PathBuf],
    devices: &[PathBuf],
) -> Result<CommittedConfinement, ExecutionError> {
    let committed =
        (!request.confinement_digest.is_empty()).then_some(request.confinement_digest.as_str());
    // Re-parsed rather than carried as a value: the worker is a separate
    // process, so the document crosses as JSON either way, and parsing it here
    // means the worker applies the same builder invariants `authorization.rs`
    // did instead of trusting a shape someone else validated.
    let authorized = match &request.confinement_manifest {
        Some(_) if committed.is_none() => {
            return Err(ExecutionError::identity_mismatch(
                "the request carries a confinement/v1 document but no \
                 confinementDigest to hold it to; refusing to fold an \
                 uncommitted document into the applied policy",
            ));
        }
        Some(document) => Some(ConfinementManifest::parse(document).map_err(|error| {
            ExecutionError::invalid(format!(
                "RunGrant.confinementManifest did not survive the worker boundary: {error}"
            ))
        })?),
        None => None,
    };
    confinement_manifest(runtime_files, devices, authorized.as_ref())?.commit(committed)
}

/// The directory a README §2 `guestState` grant names, held exclusively for
/// as long as the value lives (bead `ley-line-open-e0e595`).
///
/// The worker opens it before it confines itself and keeps the value until
/// the VMM exits, so the lease is the VM's: a second VM granted the same
/// namespace is refused while this one runs, and admitted once it is gone,
/// however it ended (the kernel drops the lock with the last descriptor).
#[derive(Debug)]
pub struct GuestState {
    namespace: String,
    path: PathBuf,
    _lease: File,
}

impl GuestState {
    /// The namespace's directory, canonical.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Open and lease `namespace` under the operator's state root.
    ///
    /// Refused by name, before anything is mounted, when the operator
    /// configured no state root,
    /// when the root is not a directory only the daemon user can write (a
    /// directory another user could write is one where they could swap a
    /// namespace for a link to elsewhere), when the namespace was not
    /// provisioned or is a link, and when another VM holds it.
    pub fn open(root: Option<&Path>, namespace: &str) -> Result<Self, ExecutionError> {
        let not_provisioned = |detail: String| ExecutionError {
            code: crate::ErrorCode::NotProvisioned,
            retryable: false,
            detail,
        };
        let root = root.ok_or_else(|| {
            not_provisioned(format!(
                "confinement/v1 guestState {namespace:?} needs a state directory, and the \
                 daemon has none (--persistent-state-root, or deployment-config \
                 backend.microVm.persistentStateRoot)"
            ))
        })?;
        let failure = |what: &str, error: std::io::Error| {
            not_provisioned(format!(
                "confinement/v1 guestState {namespace:?}: {what} under the state root {}: \
                 {error}",
                root.display()
            ))
        };
        let root = match check_state_root(root) {
            Ok(root) => root,
            Err(StateRootRefusal::Io(what, error)) => return Err(failure(what, error)),
            Err(refusal @ StateRootRefusal::NotPrivate { .. }) => {
                return Err(not_provisioned(refusal.to_string()));
            }
        };
        let path = root.join(namespace);
        // O_NOFOLLOW: a link at the namespace is refused, never mounted
        // through. The root above admits no other writer, so the directory
        // opened here is the one the VMM later shares.
        let lease = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|error| failure("the namespace is not a provisioned directory", error))?;
        // Lock the directory's inode itself: no lock file inside the share,
        // which the guest could remove, decides admission.
        match rustix::fs::flock(&lease, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(rustix::io::Errno::WOULDBLOCK) => {
                return Err(ExecutionError {
                    code: crate::ErrorCode::ResourceConflict,
                    retryable: true,
                    detail: format!(
                        "confinement/v1 guestState {namespace:?} is already in use by \
                         another running VM; one VM holds a namespace at a time"
                    ),
                });
            }
            Err(error) => return Err(failure("cannot lease the namespace", error.into())),
        }
        Ok(Self {
            namespace: namespace.into(),
            path,
            _lease: lease,
        })
    }
}

/// Why a persistent state root is refused.
#[derive(Debug)]
pub enum StateRootRefusal {
    /// The root cannot be resolved or read: missing, or unreadable.
    Io(&'static str, std::io::Error),
    /// The root is not a directory owned by the daemon user and writable by
    /// no one else.
    NotPrivate {
        /// The resolved root.
        root: PathBuf,
        /// The daemon's effective user ID.
        uid: u32,
    },
}

impl std::fmt::Display for StateRootRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(what, error) => write!(f, "{what}: {error}"),
            Self::NotPrivate { root, uid } => write!(
                f,
                "the persistent state root {} must be a directory owned by the daemon user \
                 (uid {uid}) and writable by no one else",
                root.display()
            ),
        }
    }
}

/// The one rule a persistent state root must meet, wherever it is named
/// (`--persistent-state-root`, or deployment-config
/// `backend.microVm.persistentStateRoot`, bead ley-line-open-94af9f): it
/// resolves, and the directory it resolves to is owned by the daemon's
/// effective user with no group or other write bit. A directory another
/// user could write is one where they could swap a namespace for a link to
/// elsewhere. Returns the resolved root.
pub fn check_state_root(root: &Path) -> Result<PathBuf, StateRootRefusal> {
    let root = root
        .canonicalize()
        .map_err(|error| StateRootRefusal::Io("cannot resolve the state root", error))?;
    let metadata = fs::metadata(&root)
        .map_err(|error| StateRootRefusal::Io("cannot read the state root", error))?;
    // SAFETY: geteuid reads the calling process's effective user ID.
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
        return Err(StateRootRefusal::NotPrivate { root, uid });
    }
    Ok(root)
}

/// Refuse every §6 grant whose host socket lies beneath `root`, the
/// operator's `--persistent-state-root`, for every run on a daemon that has
/// one, with or without `guestState` (bead `ley-line-open-e0e595`). A guest
/// granted any namespace there writes its directory through `/data`, so it
/// could unlink a socket another run, or this run's broker, binds there and
/// bind its own in its place: what the ADR-0046 cross-document rule refuses
/// for a §2 write grant over an endpoint.
pub fn refuse_sockets_under_state_root(
    root: &Path,
    unix_sockets: &[UnixSocketGrant],
) -> Result<(), ExecutionError> {
    for grant in unix_sockets {
        if crate::broker::registry::lies_under(Path::new(grant.path()), root) {
            return Err(ExecutionError::invalid(format!(
                "confinement/v1 §6 socket {:?} lies under the guest state root {}, where a \
                 guest granted guestState could replace it through /data",
                grant.path(),
                root.display()
            )));
        }
    }
    Ok(())
}

/// What the operator's state root means for one run, decided before its
/// rootfs is copied or any file is written into it: every §6 socket is
/// refused beneath the root, and a `guestState` grant is opened and leased
/// ([`GuestState::open`]). The caller holds the lease until the VMM exits.
pub fn admit_guest_state(
    manifest: &ConfinementManifest,
    state_root: Option<&Path>,
) -> Result<Option<GuestState>, ExecutionError> {
    let dimensions = manifest.dimensions();
    if let Some(root) = state_root {
        refuse_sockets_under_state_root(root, dimensions.unix_sockets)?;
    }
    dimensions
        .guest_state
        .map(|namespace| {
            refuse_guest_state_off(std::env::consts::OS, namespace)?;
            GuestState::open(state_root, namespace)
        })
        .transpose()
}

/// The `/data` mount has run live on macOS/HVF only; elsewhere a
/// `guestState` grant is refused by name rather than attested unproven.
fn refuse_guest_state_off(os: &str, namespace: &str) -> Result<(), ExecutionError> {
    if os == "macos" {
        return Ok(());
    }
    Err(ExecutionError::invalid(format!(
        "confinement/v1 guestState {namespace:?} is not deliverable on {os}: the /data \
         mount has run live on macOS/HVF only, and this tier refuses it elsewhere (bead \
         ley-line-open-e0e595)"
    )))
}

/// Apply exactly the committed policy to the current worker process. This is
/// irreversible and must be called only after the worker has loaded libkrun
/// and resolved its rootfs.
///
/// Takes a [`CommittedConfinement`], not a manifest: the only way to hold one
/// is through [`ConfinementManifest::commit`], so this tier cannot apply a
/// policy that was not first compared with the run's commitment.
///
/// Always the microVM projection: this confines the VMM HOST process, which is
/// this module's whole subject. The native worker compiles its own profile
/// through `capabilities_from_manifest(.., Tier::Native)` from the same kind
/// of value.
pub fn apply_manifest(
    committed: &CommittedConfinement,
    run_rootfs: &Path,
) -> Result<(), ExecutionError> {
    apply_manifest_with_state(committed, run_rootfs, None)
}

/// [`apply_manifest`] for a run that may hold a README §2 `guestState`
/// grant: `state` is the lease [`admit_guest_state`] took, and the VMM is
/// granted exactly that directory.
pub(crate) fn apply_manifest_with_state(
    committed: &CommittedConfinement,
    run_rootfs: &Path,
    state: Option<&GuestState>,
) -> Result<(), ExecutionError> {
    let support = Sandbox::support_info();
    if !support.is_supported {
        return Err(ExecutionError::backend(format!(
            "nono sandbox is unavailable on {}: {}",
            support.platform, support.details
        )));
    }
    let capabilities = compile_capabilities(committed, run_rootfs, Tier::MicroVm, state)?;
    crate::backends::sandbox::apply(&capabilities).map_err(|failure| match failure {
        crate::backends::sandbox::SandboxFailure::Nono(error) => nono_error(error),
        incomplete => ExecutionError::backend(format!("apply nono VMM confinement: {incomplete}")),
    })
}

/// The VMM-side [`UnixSocketMode`] for one §6 grant — the HOST half of the
/// channel, on the tier where the workload's half is the vsock boundary.
///
/// `bind` maps to `ConnectBind` here, which `unix_socket_mode` refuses for
/// the workload — and the difference is the whole point of `Tier`. For the
/// WORKLOAD, `bind` withholds `connect(2)`, and no `UnixSocketMode` can
/// express that withhold, so the native tier refuses. On the microVM tier
/// that clause is enforced where it can be: the muxer answers a
/// guest-originated `VSOCK_OP_REQUEST` on a `listen=true` port with a reset
/// (`process_op_request`, libkrun `virtio/vsock/muxer.rs`), so the workload
/// cannot dial regardless of what the VMM's own profile permits. What the
/// VMM process needs is to BIND the host socket for the muxer to serve —
/// and the VMM dialing a socket it binds is TCB latitude, not a workload
/// right.
///
/// Infallible where the workload projection is not: every §6 mode has a
/// well-defined VMM half.
fn vmm_unix_socket_mode(grant: &UnixSocketGrant) -> UnixSocketMode {
    if grant.permits_bind() {
        UnixSocketMode::ConnectBind
    } else {
        UnixSocketMode::Connect
    }
}

/// Whether the confined process is the WORKLOAD and holds §6 grants — the
/// case the Linux tier refuses, since Landlock at this ABI cannot mediate a
/// pathname AF_UNIX socket. Split out for the same reason as
/// [`vmm_creates_socket`]: inline under `cfg(target_os = "linux")` the
/// decision was compiled out on macOS, so a mutation run there could not
/// reach it; the decision is portable, only the refusal is per-platform.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn workload_declares_unix_sockets(tier: Tier, unix_sockets: &[UnixSocketGrant]) -> bool {
    matches!(tier, Tier::Native) && !unix_sockets.is_empty()
}

/// Whether the confined process is the one that creates this §6 grant's
/// socket node: the microVM VMM, for a grant that binds, on a leaf (a
/// directory grant names no single node to create, and the tier refuses it
/// at `vsock_unix_mappings`).
///
/// A free function, not inline in `capabilities_from_manifest`, because the
/// rule it gates is Seatbelt-only: inline under `cfg(target_os = "macos")`,
/// the decision was compiled out on Linux, where cargo-mutants runs, and its
/// mutants survived with no test able to reach them. The decision itself is
/// platform-independent; only the rule it selects is not.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn vmm_creates_socket(tier: Tier, grant: &UnixSocketGrant) -> bool {
    matches!(tier, Tier::MicroVm) && grant.permits_bind() && !grant.path().ends_with('/')
}

/// The Seatbelt rule letting the VMM create the socket node `bind(2)` makes at
/// `path`: `file-write-create` on that one literal, resolved path.
///
/// The socket does not exist yet (libkrun refuses a `listen` mapping whose
/// path exists), so the parent is canonicalized and the leaf re-appended —
/// the same anchoring nono applies to the socket capability itself, so both
/// rules name the path Seatbelt will see (`/private/var/...`, not `/var/...`).
/// A path Seatbelt's string syntax would need escaping for is refused rather
/// than escaped: it cannot come from a canonical host path an issuer would
/// sign, and a mis-escaped literal is a rule naming some other path.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn socket_create_rule(path: &Path) -> Result<String, ExecutionError> {
    let resolved = match path.canonicalize() {
        Ok(resolved) => resolved,
        Err(_) => {
            let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
                return Err(ExecutionError::invalid(format!(
                    "confinement/v1 §6 socket path {} has no parent directory and leaf",
                    path.display()
                )));
            };
            parent
                .canonicalize()
                .map_err(|error| {
                    ExecutionError::invalid(format!(
                        "confinement/v1 §6 socket directory {}: {error}",
                        parent.display()
                    ))
                })?
                .join(leaf)
        }
    };
    let text = resolved.to_str().ok_or_else(|| {
        ExecutionError::invalid(format!(
            "confinement/v1 §6 socket path {} is not UTF-8",
            resolved.display()
        ))
    })?;
    if text.contains(['"', '\\']) {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 socket path {text:?} contains a quote or backslash, \
             which a Seatbelt literal would have to escape"
        )));
    }
    Ok(format!("(allow file-write-create (literal \"{text}\"))"))
}

/// A guest-vsock-port ↔ host-UNIX-socket pairing `prepare_vm` hands to
/// `krun_add_vsock_port2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VsockUnixMapping {
    pub port: u32,
    pub host_path: std::ffi::CString,
    pub listen: bool,
}

/// The first vsock port §6 grants map onto.
///
/// Above 65535 deliberately: with socket hijacking on, guest TCP rides vsock
/// using the TCP port NUMBER as the vsock port (which is why `port_map` is
/// `N:N`), so every value ≤ 65535 is potentially claimed by §4. vsock ports
/// are u32; starting at 0x1_0000 makes a §6 mapping collision with any TCP
/// port impossible by construction rather than by coordination.
pub const VSOCK_UNIX_BASE_PORT: u32 = 0x1_0000;

/// Compile §6 grants into the vsock mappings that deliver them on the
/// microVM tier.
///
/// The pairing is a PURE FUNCTION of the attested document, and that is the
/// load-bearing property: grant `i` in document order owns the port pair
/// `BASE + 2i` (dial: `listen=false`, a guest connect is muxed to the host
/// socket) and `BASE + 2i + 1` (serve: `listen=true`, a host peer dialing
/// the socket is muxed to a guest listener, and a guest-originated request
/// on that port is answered with a reset). `connect` materializes only the
/// dial port, `bind` only the serve port, `connect-bind` both. Because the
/// mapping derives from the document alone, the digest the worker attests
/// already covers it — the receipt needs no new field — and both the issuer
/// and the guest workload can compute every port from the document they
/// already hold.
///
/// Note what this makes expressible that the native tier cannot: `bind` —
/// serve-without-dial — is deliverable here precisely because the withhold
/// is a boundary (the muxer's reset) rather than a filter.
/// The libkrun guest port map for a manifest's §4 listeners: one `N:N` entry
/// per declared grant, in canonical order, and nothing else.
///
/// Pure, and derived from the attested document alone, so the issuer can
/// compute every published port from what they signed. `N:N` because libkrun
/// exposes a guest listener at its HOST port number; any other mapping would
/// leave the guest's own view of §4 disagreeing with the document.
///
/// Refused without socket hijacking (`tsi_features == 0`): a guest `AF_INET`
/// bind is then carried nowhere, so a declared listener could never receive a
/// connection — a declaration with no effect. An empty map is returned for a
/// manifest declaring no listener, whatever the TSI features, and libkrun is
/// still handed that empty map explicitly (`prepare_vm`), because its NULL
/// default is to publish every listening guest port.
pub fn guest_port_map(
    manifest: &ConfinementManifest,
    tsi_features: u32,
) -> Result<Vec<std::ffi::CString>, ExecutionError> {
    let ports = manifest.dimensions().ports;
    if !ports.is_empty() && tsi_features == 0 {
        let binds: Vec<u16> = ports.iter().map(|grant| grant.bind()).collect();
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §4 port {binds:?} is not deliverable on the microVM \
             tier without socket hijacking: the guest's AF_INET bind is not \
             carried anywhere, so the listener could never be reached. Start the \
             worker with --tsi-hijack-inet, or omit the dimension."
        )));
    }
    ports
        .iter()
        .map(|grant| {
            std::ffi::CString::new(format!("{0}:{0}", grant.bind()))
                .map_err(|_| ExecutionError::invalid("port map entry contains a NUL byte"))
        })
        .collect()
}

pub fn vsock_unix_mappings(
    manifest: &ConfinementManifest,
) -> Result<Vec<VsockUnixMapping>, ExecutionError> {
    let mut mappings = Vec::new();
    for (index, grant) in manifest.dimensions().unix_sockets.iter().enumerate() {
        let path = grant.path();
        // A directory grant names a tree; a vsock mapping needs a leaf. There
        // is no per-member enumeration to do at setup — the members are not
        // known — so the dimension form itself is undeliverable on this tier.
        if path.ends_with('/') {
            return Err(ExecutionError::invalid(format!(
                "confinement/v1 §6 unixSocket.allow {path:?} is a directory grant, \
                 and the microVM tier delivers §6 as one vsock↔socket mapping per \
                 endpoint — a tree has no endpoint to map. Name the socket leaf, \
                 or run this workload on the native tier, where a directory grant \
                 compiles to a per-tree filter."
            )));
        }
        // The §6 ordering contract (README §6), enforced here for the same
        // reason `unix_socket_mode` enforces it on the native tier: a connect
        // grant names an endpoint someone else owns, and a guest dial against
        // a mapping whose socket nobody bound surfaces as an opaque in-guest
        // connection failure rather than as the contract it is.
        if grant.permits_connect() && !grant.permits_bind() && !Path::new(path).exists() {
            return Err(ExecutionError::invalid(format!(
                "confinement/v1 §6 unixSocket.allow grants connect(2) on {path:?}, \
                 but nothing is bound there yet. Bind the endpoint before starting \
                 the confined workload; the same document compiles once the peer \
                 is up."
            )));
        }
        // A path the host cannot bind or dial is a channel that cannot exist.
        // libkrun used to find that out inside a running guest and log it
        // (bead ley-line-open-bb2143); refused here, by name, it never
        // reaches a VMM.
        if path.len() > SUN_PATH_MAX {
            return Err(ExecutionError::invalid(format!(
                "confinement/v1 §6 unixSocket.allow {path:?} (grant {index}) is {} bytes, \
                 and a UNIX socket address holds at most {SUN_PATH_MAX} on this host, so \
                 the channel could never be bound or dialed. Declare a shorter path.",
                path.len()
            )));
        }
        let host_path = std::ffi::CString::new(path)
            .map_err(|_| ExecutionError::invalid("§6 socket path contains a NUL byte"))?;
        let base = VSOCK_UNIX_BASE_PORT + 2 * index as u32;
        if grant.permits_connect() {
            mappings.push(VsockUnixMapping {
                port: base,
                host_path: host_path.clone(),
                listen: false,
            });
        }
        if grant.permits_bind() {
            mappings.push(VsockUnixMapping {
                port: base + 1,
                host_path,
                listen: true,
            });
        }
    }
    Ok(mappings)
}

/// The longest path a UNIX socket address carries on this host: `sun_path`
/// less its terminating NUL (104 bytes on macOS and the BSDs, 108 on Linux).
pub const SUN_PATH_MAX: usize = if cfg!(target_os = "linux") { 107 } else { 103 };

/// Refuse a §6 guest endpoint on a tier whose workload is not in a guest.
///
/// On the native tier the workload is the confined process and dials the
/// socket itself; there is no guest loopback to present the channel on, so
/// the clause would compile to nothing while the digest committed to it
/// (§9 condition 6).
fn refuse_guest_endpoint_off_the_guest_tier(
    tier: Tier,
    grant: &UnixSocketGrant,
) -> Result<(), ExecutionError> {
    if tier == Tier::Native
        && let Some(GuestSocketEndpoint::Unix(path)) = grant.guest_endpoint()
    {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 guestPath {path:?} on {:?} is a guest UNIX-socket \
             presentation, and the native tier's workload is not in a guest: it \
             dials the socket itself. Drop guestPath, or run on the microVM tier.",
            grant.path()
        )));
    }
    match (tier, grant.guest_port()) {
        (Tier::Native, Some(port)) => Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 guestPort {port} on {:?} is a guest-loopback \
             presentation, and the native tier's workload is not in a guest: it \
             dials the socket itself. Drop guestPort, or run on the microVM tier.",
            grant.path()
        ))),
        _ => Ok(()),
    }
}

/// Which way a guest-loopback channel carries the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackDirection {
    /// The workload connects to `127.0.0.1:<guest port>`; the guest init
    /// joins the connection to the grant's dial vsock port.
    Dial,
    /// The host peer connects to the grant's socket; the guest init joins the
    /// connection, arriving on the grant's serve vsock port, to the
    /// workload's listener on `127.0.0.1:<guest port>`.
    Serve,
}

/// One §6 grant presented as TCP on guest loopback or as a guest Unix socket
/// (ADR-0046 Q7, bead `ley-line-open-be3711`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackChannel {
    pub direction: LoopbackDirection,
    pub endpoint: GuestSocketEndpoint,
    pub vsock_port: u32,
}

/// The guest directories the worker mounts from the host: the workspace share
/// and the `guestState` directory. A `guestPath` beneath one is refused.
pub const RESERVED_GUEST_DIRS: [&str; 2] =
    [super::worker::WORKSPACE_DIR, super::worker::GUEST_STATE_DIR];

/// The most channels the guest init presents (`LOOPBACK_CHANNELS_MAX` in
/// LLO libkrun patch 0010).
pub const LOOPBACK_CHANNELS_MAX: usize = 64;

/// The guest init's channel list (LLO libkrun patches 0010 and 0017): the
/// path of the file holding [`loopback_channels_config`]. The worker sets it
/// from [`guest_loopback_channels`], and a workload may not.
pub const LOOPBACK_CHANNELS_ENV: &str = "KRUN_LOOPBACK_CHANNELS";

/// Every channel the guest sees, as a pure function of the attested document:
/// grant `i` carrying a guest endpoint is presented at that address,
/// joined to the vsock port [`vsock_unix_mappings`] gives the same grant
/// (`BASE + 2i` to dial, `BASE + 2i + 1` to serve). Nothing here is chosen:
/// the guest endpoint is the issuer's and the vsock port is the document's order,
/// so the issuer computes the whole guest-visible set from what it signed.
///
/// Refused when it cannot be delivered as declared:
///
/// - a `guestPort` with socket hijacking on (`tsi_features != 0`): the
///   guest's `AF_INET` sockets are carried to the host, so the guest loopback
///   is no longer the guest's alone and the init's listener would be
///   published or refused by the port map instead of serving the workload.
///   A `guestPath` is a guest `AF_UNIX` socket, which `AF_INET` hijacking
///   does not carry, so it is delivered under it; any other TSI feature
///   refuses every presentation;
/// - a `guestPath` under a directory the worker mounts from the host
///   ([`RESERVED_GUEST_DIRS`]), where the socket would be a node in that
///   host directory;
/// - on a platform where the presentation has not been run live (`os` is
///   `std::env::consts::OS`; macOS only, bead `ley-line-open-be3711`);
/// - beyond [`LOOPBACK_CHANNELS_MAX`] channels, which the init refuses.
pub fn guest_loopback_channels(
    manifest: &ConfinementManifest,
    tsi_features: u32,
    os: &str,
) -> Result<Vec<LoopbackChannel>, ExecutionError> {
    let mut channels = Vec::new();
    for (index, grant) in manifest.dimensions().unix_sockets.iter().enumerate() {
        let Some(endpoint) = grant.guest_endpoint() else {
            continue;
        };
        let base = VSOCK_UNIX_BASE_PORT + 2 * index as u32;
        let (direction, vsock_port) = match grant {
            UnixSocketGrant::Connect { .. } => (LoopbackDirection::Dial, base),
            UnixSocketGrant::Bind { .. } => (LoopbackDirection::Serve, base + 1),
            UnixSocketGrant::ConnectBind { path } => {
                return Err(ExecutionError::invalid(format!(
                    "confinement/v1 §6 connect-bind grant {path:?} carries a guest endpoint, \
                     which the manifest builder refuses"
                )));
            }
        };
        channels.push(LoopbackChannel {
            direction,
            endpoint: endpoint.clone(),
            vsock_port,
        });
    }
    if channels.is_empty() {
        return Ok(channels);
    }
    let ports: Vec<u16> = channels
        .iter()
        .filter_map(|channel| match channel.endpoint {
            GuestSocketEndpoint::Tcp(port) => Some(port),
            GuestSocketEndpoint::Unix(_) => None,
        })
        .collect();
    if let Some(path) = channels.iter().find_map(|channel| match &channel.endpoint {
        GuestSocketEndpoint::Unix(path) => RESERVED_GUEST_DIRS
            .iter()
            .any(|dir| {
                path.strip_prefix(dir)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
            .then_some(path),
        GuestSocketEndpoint::Tcp(_) => None,
    }) {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 guestPath {path:?} is under a share the worker mounts \
             ({RESERVED_GUEST_DIRS:?}): a socket bound there would be a node in the \
             host directory behind it. Present it on the guest's own root, under /tmp \
             or /run for example."
        )));
    }
    if tsi_features & !KRUN_TSI_HIJACK_INET != 0 {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 guest presentation is not deliverable with TSI features \
             {tsi_features:#x}: only AF_INET hijacking is an operator choice here, and \
             any other would carry the guest's own sockets out of it"
        )));
    }
    if tsi_features != 0 && !ports.is_empty() {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 guestPort {ports:?} is not deliverable with socket \
             hijacking (--tsi-hijack-inet): hijacking carries the guest's AF_INET \
             sockets to the host, so the guest loopback is not the guest's alone and \
             the presentation would be published or refused by the port map. Run \
             without hijacking, which is the capability-shaped default."
        )));
    }
    if os != "macos" {
        let names: Vec<_> = channels.iter().map(|channel| &channel.endpoint).collect();
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 guest presentations {names:?} are not deliverable on \
             {os}: guestPort and guestPath have run live on macOS/HVF only, and this \
             tier refuses them elsewhere rather than attest a channel no run has \
             shown (beads ley-line-open-be3711, ley-line-open-db2172)."
        )));
    }
    if channels.len() > LOOPBACK_CHANNELS_MAX {
        return Err(ExecutionError::invalid(format!(
            "confinement/v1 §6 declares {} guest-loopback channels; the guest init \
             presents at most {LOOPBACK_CHANNELS_MAX}",
            channels.len()
        )));
    }
    Ok(channels)
}

/// The guest init's channel list for `channels`, or `None` when there are
/// none: `dial:<address>:<vsock port>` and `serve:<address>:<vsock port>`,
/// comma-separated, in document order. The address is the guest TCP port, or
/// the `guestPath` itself, which starts with `/` and whose portable
/// characters (README §6) hold no `,` or `:`. The worker writes the list to
/// a file in the run's root, since sixty-four 107-byte paths do not fit on
/// the guest kernel command line (LLO libkrun patch 0017).
pub fn loopback_channels_config(channels: &[LoopbackChannel]) -> Option<String> {
    if channels.is_empty() {
        return None;
    }
    let list: Vec<String> = channels
        .iter()
        .map(|channel| {
            let direction = match channel.direction {
                LoopbackDirection::Dial => "dial",
                LoopbackDirection::Serve => "serve",
            };
            let endpoint = match &channel.endpoint {
                GuestSocketEndpoint::Tcp(port) => port.to_string(),
                GuestSocketEndpoint::Unix(path) => path.clone(),
            };
            format!("{direction}:{endpoint}:{}", channel.vsock_port)
        })
        .collect();
    Some(list.join(","))
}

/// Check that every channel's host end can exist before the VMM is asked to
/// build it, and refuse the run naming the grant otherwise (invariant I4,
/// bead `ley-line-open-bb2143`).
///
/// A serve mapping's socket is created by the VMM: its directory must exist,
/// nothing may already be at the path, and a trial bind there must succeed
/// (it is removed at once). A dial mapping's socket must be one a peer has
/// bound. Run before the worker confines itself, so the trial bind is not
/// itself filtered; LLO libkrun patch 0011 refuses the VM if the VMM's own
/// bind then fails.
pub fn check_channel_host_ends(mappings: &[VsockUnixMapping]) -> Result<(), ExecutionError> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileTypeExt;
    for mapping in mappings {
        let path = Path::new(std::ffi::OsStr::from_bytes(mapping.host_path.as_bytes()));
        let refuse = |why: String| {
            Err(ExecutionError::invalid(format!(
                "confinement/v1 §6 unixSocket.allow {} (vsock port {}) cannot be \
                 delivered: {why}. The run is refused rather than started without \
                 a declared channel.",
                path.display(),
                mapping.port
            )))
        };
        if mapping.listen {
            match path.parent().map(Path::is_dir) {
                Some(true) => {}
                _ => return refuse("its directory does not exist".into()),
            }
            if path.symlink_metadata().is_ok() {
                return refuse("something already exists at the path".into());
            }
            match std::os::unix::net::UnixListener::bind(path) {
                Ok(listener) => {
                    drop(listener);
                    std::fs::remove_file(path).map_err(|error| {
                        ExecutionError::backend(format!(
                            "remove the trial socket at {}: {error}",
                            path.display()
                        ))
                    })?;
                }
                Err(error) => return refuse(format!("a trial bind failed: {error}")),
            }
        } else if !mappings
            .iter()
            .any(|other| other.listen && other.host_path == mapping.host_path)
        {
            // A connect-bind grant dials the socket its own serve mapping
            // creates, so only a dial with no serve half needs a peer.
            match path.symlink_metadata() {
                Ok(metadata) if metadata.file_type().is_socket() => {}
                Ok(_) => return refuse("the path is not a socket".into()),
                Err(error) => return refuse(format!("nothing is bound there: {error}")),
            }
        }
    }
    Ok(())
}

fn nono_error(error: nono::NonoError) -> ExecutionError {
    ExecutionError::backend(format!("apply nono VMM confinement: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A leaf path that exists, standing in for an endpoint a peer has already
    /// bound. The refusal reads `Path::exists`, not "is a socket", so the test
    /// binary itself is a faithful stand-in — and unlike a temp file or a real
    /// `UnixListener` it cannot race, leak, or blow the ~104-byte `sun_path`
    /// limit that `std::env::temp_dir()` risks on macOS.
    fn bound_endpoint() -> String {
        std::env::current_exe()
            .expect("test binary has a path")
            .display()
            .to_string()
    }

    /// A leaf path that does not exist, standing in for an endpoint whose peer
    /// has not bound yet.
    fn unbound_endpoint() -> String {
        let path =
            std::env::temp_dir().join(format!("llo-uds-unbound-{}.sock", std::process::id()));
        assert!(
            !path.exists(),
            "fixture must name a path nothing is bound at"
        );
        path.display().to_string()
    }

    /// `bind` is serve-without-dial, and a `CapabilitySet` has no such member,
    /// so the only correct answer is a refusal. Both widenings are silent
    /// authority changes: `ConnectBind` adds the `connect(2)` the mode exists
    /// to withhold, and `Connect` inverts the mode outright.
    #[test]
    fn bind_mode_is_refused_because_neither_nono_mode_withholds_connect() {
        let error = unix_socket_mode(&UnixSocketGrant::bind("/run/llo/served.sock"))
            .expect_err("bind withholds connect(2), which no UnixSocketMode expresses");
        let message = error.to_string();
        assert!(
            message.contains("§6") && message.contains("bind"),
            "the refusal must name the dimension and the mode: {message}"
        );
    }

    /// The mirror of the above, and the half that catches a refusal widened to
    /// fire on everything: the two modes that legitimately dial must compile.
    #[test]
    fn dialing_modes_compile_to_their_nono_mode() {
        let endpoint = bound_endpoint();

        let connect = unix_socket_mode(&UnixSocketGrant::connect(&endpoint))
            .expect("connect is enforceable and the endpoint is bound");
        assert!(
            matches!(connect, UnixSocketMode::Connect),
            "connect must not silently acquire bind(2)"
        );

        let connect_bind = unix_socket_mode(&UnixSocketGrant::connect_bind(&endpoint))
            .expect("connect-bind is enforceable");
        assert!(
            matches!(connect_bind, UnixSocketMode::ConnectBind),
            "connect-bind must keep the bind(2) it was granted"
        );
    }

    /// The §6 ordering contract: a `connect` grant names an endpoint someone
    /// else owns, and it is resolved when confinement is applied, so the peer
    /// must have bound first. This must surface as a named refusal rather than
    /// as a `BackendFailed: ... Path does not exist` from inside nono.
    #[test]
    fn connect_to_an_unbound_endpoint_names_the_ordering_contract() {
        let error = unix_socket_mode(&UnixSocketGrant::connect(unbound_endpoint()))
            .expect_err("a connect grant cannot resolve an endpoint nothing is bound at");
        let message = error.to_string();
        assert!(
            message.contains("§6") && message.contains("nothing is bound there yet"),
            "the refusal must name the dimension and the ordering: {message}"
        );
    }

    /// The existence requirement is scoped to grants that only dial. A grant
    /// permitting `bind(2)` creates the socket itself, so requiring it to
    /// pre-exist would refuse the very case bind exists to serve — and would
    /// make the ordering contract fire on a manifest that satisfies it.
    #[test]
    fn a_grant_that_binds_need_not_find_the_endpoint_already_there() {
        let mode = unix_socket_mode(&UnixSocketGrant::connect_bind(unbound_endpoint()))
            .expect("connect-bind creates the endpoint; it must not require one");
        assert!(matches!(mode, UnixSocketMode::ConnectBind));
    }

    /// A trailing slash names a tree, not a leaf (§2's spelling, shared on
    /// purpose). The endpoint check applies to leaves only: a directory grant
    /// covers sockets that do not exist yet, which is the point of granting a
    /// directory rather than enumerating its members.
    #[test]
    fn a_directory_grant_is_not_checked_for_a_bound_leaf() {
        let directory = format!("{}/", std::env::temp_dir().join("llo-uds-absent").display());
        let mode = unix_socket_mode(&UnixSocketGrant::connect(directory))
            .expect("a directory grant names a tree, so no leaf is resolved here");
        assert!(matches!(mode, UnixSocketMode::Connect));
    }

    /// Every comparison in `differing_dimensions` is load-bearing for a
    /// diagnostic, and a diagnostic is exactly the kind of output a mutant
    /// survives in: invert one `!=` and no refusal changes, only the message —
    /// which then names a dimension that agrees, or omits the one that
    /// differs. cargo-mutants found the §3 and §5 comparisons unexercised;
    /// this pins all five, both directions, rather than the two the
    /// integration tests happen to walk.
    #[test]
    fn differing_dimensions_names_exactly_the_dimensions_that_differ() {
        let base = || {
            ConfinementManifest::new()
                .with_fs_grant(FsGrant::read_write(ATTESTED_RUN_ROOTFS))
                .expect("rootfs grant")
        };

        assert!(
            differing_dimensions(&base(), &base()).is_empty(),
            "identical manifests must report no differing dimension"
        );

        let cases: Vec<(ConfinementManifest, &str)> = vec![
            (
                base()
                    .with_fs_grant(FsGrant::read_only("/etc/hosts"))
                    .expect("fs grant"),
                "§2 fs.allow",
            ),
            (
                base()
                    .with_allowed_host("api.example.com")
                    .expect("host grant"),
                "§3 network.allowHosts",
            ),
            (
                base().with_port_bind(8443, None).expect("port grant"),
                "§4 port.bind",
            ),
            (
                base()
                    .with_credential_source("keychain://bundle-creds")
                    .expect("credential source"),
                "§5 credentialSource",
            ),
            (
                base()
                    .with_unix_socket(UnixSocketGrant::connect("/run/peer.sock"))
                    .expect("socket grant"),
                "§6 unixSocket.allow",
            ),
        ];

        for (varied, expected) in &cases {
            let named = differing_dimensions(varied, &base());
            assert_eq!(
                named,
                vec![*expected],
                "varying only {expected} must name exactly {expected}"
            );
        }

        // All five at once, in section order — so no comparison can be
        // silently dropped in favour of its neighbours.
        let everything = base()
            .with_fs_grant(FsGrant::read_only("/etc/hosts"))
            .expect("fs grant")
            .with_allowed_host("api.example.com")
            .expect("host grant")
            .with_port_bind(8443, None)
            .expect("port grant")
            .with_credential_source("keychain://bundle-creds")
            .expect("credential source")
            .with_unix_socket(UnixSocketGrant::connect("/run/peer.sock"))
            .expect("socket grant");
        assert_eq!(
            differing_dimensions(&everything, &base()),
            vec![
                "§2 fs.allow",
                "§3 network.allowHosts",
                "§4 port.bind",
                "§5 credentialSource",
                "§6 unixSocket.allow",
            ],
            "every differing dimension must be named, in section order"
        );
    }

    /// `committed_confinement` must surface a manifest-construction failure,
    /// not swallow it. A relative runtime file fails §2 validation inside
    /// `confinement_manifest`, so the error path is reachable without touching
    /// the real sandbox: the failure fires before anything irreversible.
    #[test]
    fn committing_refuses_before_the_sandbox_when_the_manifest_is_invalid() {
        let request = crate::ExecutionRequest {
            run_id: "run-apply-test".into(),
            replay_key: "replay".into(),
            rootfs: crate::DigestRef {
                algorithm: "blake3-256".into(),
                value: "a".repeat(64),
            },
            executable: "bin/true".into(),
            arguments: Vec::new(),
            public_environment: std::collections::BTreeMap::new(),
            allowed_egress: Vec::new(),
            confinement_digest: String::new(),
            confinement_manifest: None,
            workspaces: Vec::new(),
            limits: crate::ResourceLimits::default(),
        };
        // Relative: §2 refuses it at grant time, inside
        // `confinement_manifest`, before anything irreversible.
        let runtime_files = [PathBuf::from("relative/libkrun.dylib")];

        let error = committed_confinement(&request, &runtime_files, &[])
            .expect_err("an invalid runtime file must fail, not be skipped");
        assert!(
            error.to_string().contains("relative/libkrun.dylib"),
            "the failure must name the offending path: {error}"
        );
    }

    /// `apply_manifest` must surface a compile refusal, not swallow it.
    ///
    /// The mutant this kills replaces the body with `Ok(())`: a worker
    /// reporting itself confined having applied nothing. §3 is the
    /// reachable error path on every platform and tier: `allowHosts` rides
    /// the proxy, never `apply_auto`, so the refusal fires inside
    /// `capabilities_from_manifest` before anything irreversible.
    #[test]
    fn apply_manifest_refuses_before_the_sandbox_when_a_dimension_cannot_take_effect() {
        let manifest = ConfinementManifest::new()
            .with_fs_grant(FsGrant::read_write(ATTESTED_RUN_ROOTFS))
            .expect("rootfs grant")
            .with_allowed_host("api.example.com")
            .expect("a legal §3 host");

        let committed = manifest.commit(None).expect("bind the manifest");
        let error = apply_manifest(&committed, &std::env::temp_dir())
            .expect_err("§3 cannot take effect on this path and must refuse");
        assert!(
            error.to_string().contains("allowHosts"),
            "the refusal must name the dimension: {error}"
        );
    }

    /// The rule names the path Seatbelt will see: an existing path resolves
    /// through its symlinks, and a socket not yet bound (the case that
    /// matters: libkrun refuses a listen mapping whose path exists) anchors
    /// its leaf in the canonical parent.
    #[test]
    fn the_socket_create_rule_names_the_resolved_leaf() {
        let directory = tempfile::tempdir().expect("socket directory");
        let canonical = directory
            .path()
            .canonicalize()
            .expect("canonical directory");

        let absent = directory.path().join("s.sock");
        assert_eq!(
            socket_create_rule(&absent).expect("an unbound leaf in a real directory"),
            format!(
                "(allow file-write-create (literal \"{}\"))",
                canonical.join("s.sock").display()
            )
        );

        let present = directory.path().join("present");
        std::fs::write(&present, b"").expect("an existing leaf");
        assert_eq!(
            socket_create_rule(&present).expect("an existing leaf"),
            format!(
                "(allow file-write-create (literal \"{}\"))",
                canonical.join("present").display()
            )
        );
    }

    #[test]
    fn the_socket_create_rule_refuses_what_it_cannot_name_exactly() {
        let directory = tempfile::tempdir().expect("socket directory");

        let error = socket_create_rule(&directory.path().join("absent/s.sock"))
            .expect_err("a leaf in a directory that does not exist");
        assert!(error.to_string().contains("socket directory"), "{error}");

        let error = socket_create_rule(&directory.path().join("a\"b.sock"))
            .expect_err("a quote would end the Seatbelt literal early");
        assert!(error.to_string().contains("quote or backslash"), "{error}");

        let error = socket_create_rule(&directory.path().join("a\\b.sock"))
            .expect_err("a backslash is a Seatbelt escape");
        assert!(error.to_string().contains("quote or backslash"), "{error}");

        let error = socket_create_rule(Path::new("")).expect_err("an empty path names no socket");
        assert!(
            error.to_string().contains("parent directory and leaf"),
            "{error}"
        );
    }

    /// The Linux §6 refusal's decision, on every platform: only a workload
    /// (Native) holding at least one socket grant is refused.
    #[test]
    fn only_a_workload_holding_socket_grants_is_the_linux_refusal_case() {
        let grants = [UnixSocketGrant::connect("/run/llo/s.sock")];
        assert!(workload_declares_unix_sockets(Tier::Native, &grants));
        assert!(!workload_declares_unix_sockets(Tier::Native, &[]));
        assert!(!workload_declares_unix_sockets(Tier::MicroVm, &grants));
        assert!(!workload_declares_unix_sockets(Tier::MicroVm, &[]));
    }

    /// Every branch of the decision, on every platform: the mutation slice
    /// runs on Linux, where the Seatbelt rule it gates is compiled out.
    #[test]
    fn only_the_microvm_vmm_creates_a_bound_leaf_socket() {
        let leaf = "/run/llo/s.sock";
        // MicroVm + bind + leaf: the one case that creates the node.
        assert!(vmm_creates_socket(
            Tier::MicroVm,
            &UnixSocketGrant::bind(leaf)
        ));
        assert!(vmm_creates_socket(
            Tier::MicroVm,
            &UnixSocketGrant::connect_bind(leaf)
        ));
        // Native + bind + leaf: the workload binds, not a VMM.
        assert!(!vmm_creates_socket(
            Tier::Native,
            &UnixSocketGrant::bind(leaf)
        ));
        assert!(!vmm_creates_socket(
            Tier::Native,
            &UnixSocketGrant::connect_bind(leaf)
        ));
        // MicroVm + connect only + leaf: nothing is bound, so nothing created.
        assert!(!vmm_creates_socket(
            Tier::MicroVm,
            &UnixSocketGrant::connect(leaf)
        ));
        // MicroVm + bind + directory: no single node to create.
        assert!(!vmm_creates_socket(
            Tier::MicroVm,
            &UnixSocketGrant::bind("/run/llo/")
        ));
        assert!(!vmm_creates_socket(
            Tier::MicroVm,
            &UnixSocketGrant::connect_bind("/run/llo/")
        ));
        // Native + connect + directory: false on every axis.
        assert!(!vmm_creates_socket(
            Tier::Native,
            &UnixSocketGrant::connect("/run/llo/")
        ));
    }

    /// The microVM VMM binds a `bind` grant's socket, so its profile carries
    /// the filesystem half of that bind — on that one leaf, and for nothing
    /// that only dials. Found by the live-guest §6 test: without the rule
    /// libkrun's muxer could not create the socket and the declared channel
    /// never existed (bead ley-line-open-7d4d45).
    #[cfg(target_os = "macos")]
    #[test]
    fn the_microvm_vmm_may_create_exactly_the_sockets_it_binds() {
        let directory = tempfile::tempdir().expect("socket directory");
        let canonical = directory
            .path()
            .canonicalize()
            .expect("canonical directory");
        let run_rootfs = tempfile::tempdir().expect("run rootfs");
        let creates = |grant: UnixSocketGrant, tier: Tier| -> Vec<String> {
            let manifest = ConfinementManifest::new()
                .with_fs_grant(FsGrant::read_write(ATTESTED_RUN_ROOTFS))
                .and_then(|manifest| manifest.with_unix_socket(grant))
                .expect("a legal §6 document");
            capabilities_from_manifest(
                &manifest.commit(None).expect("bind"),
                run_rootfs.path(),
                tier,
            )
            .expect("compiles on this tier")
            .platform_rules()
            .iter()
            .filter(|rule| rule.contains("file-write-create"))
            .cloned()
            .collect()
        };
        let socket = directory.path().join("s.sock").display().to_string();
        let expected = vec![format!(
            "(allow file-write-create (literal \"{}\"))",
            canonical.join("s.sock").display()
        )];

        assert_eq!(
            creates(UnixSocketGrant::bind(&socket), Tier::MicroVm),
            expected
        );
        assert_eq!(
            creates(UnixSocketGrant::connect_bind(&socket), Tier::MicroVm),
            expected
        );
        assert!(creates(UnixSocketGrant::connect(bound_endpoint()), Tier::MicroVm).is_empty());
        // A directory grant names no leaf to create; the tier refuses it at
        // `vsock_unix_mappings`, and the profile adds nothing for it.
        let tree = format!("{}/", directory.path().display());
        assert!(creates(UnixSocketGrant::connect_bind(tree), Tier::MicroVm).is_empty());
        // On the native tier the confined process is the workload, whose
        // profile is not this projection.
        assert!(creates(UnixSocketGrant::connect_bind(&socket), Tier::Native).is_empty());
    }

    // ADR-0046 Q7 (bead ley-line-open-be3711): the guest-loopback
    // presentation, as pure functions of the attested document.

    fn presented(grants: Vec<UnixSocketGrant>) -> ConfinementManifest {
        grants
            .into_iter()
            .try_fold(ConfinementManifest::new(), |manifest, grant| {
                manifest.with_unix_socket(grant)
            })
            .expect("a well-formed document")
    }

    fn dial(path: &str, port: u16) -> UnixSocketGrant {
        UnixSocketGrant::connect(path)
            .with_guest_port(port)
            .unwrap()
    }

    fn serve(path: &str, port: u16) -> UnixSocketGrant {
        UnixSocketGrant::bind(path).with_guest_port(port).unwrap()
    }

    /// Acceptance test 6: the guest-visible set is computed without a VMM,
    /// from the document alone. Grant `i` keeps the vsock pair `BASE + 2i`
    /// whether or not it is presented, so a grant without a guest port still
    /// occupies its index, and the presented ones keep document order.
    #[test]
    fn the_guest_visible_set_is_a_pure_function_of_the_document() {
        let manifest = presented(vec![
            dial("/run/c/db.sock", 13306),
            UnixSocketGrant::connect("/run/c/raw.sock"),
            serve("/run/c/api.sock", 8080),
        ]);
        let channels = guest_loopback_channels(&manifest, 0, "macos").unwrap();
        assert_eq!(
            channels,
            vec![
                LoopbackChannel {
                    direction: LoopbackDirection::Dial,
                    endpoint: GuestSocketEndpoint::Tcp(13306),
                    vsock_port: VSOCK_UNIX_BASE_PORT,
                },
                LoopbackChannel {
                    direction: LoopbackDirection::Serve,
                    endpoint: GuestSocketEndpoint::Tcp(8080),
                    vsock_port: VSOCK_UNIX_BASE_PORT + 2 * 2 + 1,
                },
            ]
        );
        assert_eq!(
            loopback_channels_config(&channels).unwrap(),
            "dial:13306:65536,serve:8080:65541"
        );
        // Each channel names a vsock port the same document maps, in the
        // direction it is presented.
        // (The dial grants name a short path that exists, which the mapping's
        // own ordering check requires; the indices are what is compared.)
        let mappings = vsock_unix_mappings(&presented(vec![
            dial("/dev/null", 13306),
            UnixSocketGrant::connect("/dev/null"),
            serve("/run/c/api.sock", 8080),
        ]))
        .unwrap();
        for channel in &channels {
            let mapping = mappings
                .iter()
                .find(|mapping| mapping.port == channel.vsock_port)
                .expect("every channel rides a mapped vsock port");
            assert_eq!(
                mapping.listen,
                channel.direction == LoopbackDirection::Serve
            );
        }
    }

    #[test]
    fn nothing_presented_is_nothing_in_the_guest() {
        let manifest = presented(vec![UnixSocketGrant::connect("/run/c/raw.sock")]);
        // Not even refused under hijacking or off macOS: there is nothing to
        // present, so nothing to refuse.
        for (tsi, os) in [(0, "macos"), (1, "macos"), (0, "linux")] {
            let channels = guest_loopback_channels(&manifest, tsi, os).unwrap();
            assert!(channels.is_empty());
            assert!(loopback_channels_config(&channels).is_none());
        }
        assert!(
            guest_loopback_channels(&ConfinementManifest::new(), 0, "macos")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_presentation_is_refused_under_socket_hijacking() {
        let manifest = presented(vec![dial("/run/c/db.sock", 13306)]);
        let error =
            guest_loopback_channels(&manifest, super::super::plan::KRUN_TSI_HIJACK_INET, "macos")
                .unwrap_err();
        assert!(error.detail.contains("hijack"), "{error}");
        assert!(error.detail.contains("13306"), "{error}");
    }

    fn unix_dial(path: &str, guest: &str) -> UnixSocketGrant {
        UnixSocketGrant::connect(path)
            .with_guest_path(guest)
            .unwrap()
    }

    fn unix_serve(path: &str, guest: &str) -> UnixSocketGrant {
        UnixSocketGrant::bind(path).with_guest_path(guest).unwrap()
    }

    /// #601: a `guestPath` is presented at that path, keeps its grant's vsock
    /// port, and reaches the init as the path itself beside the TCP entries.
    #[test]
    fn a_guest_path_is_presented_at_its_path_in_document_order() {
        let manifest = presented(vec![
            unix_dial("/run/c/db.sock", "/run/db.sock"),
            serve("/run/c/api.sock", 8080),
            unix_serve("/run/c/rpc.sock", "/tmp/rpc.sock"),
        ]);
        let channels = guest_loopback_channels(&manifest, 0, "macos").unwrap();
        assert_eq!(
            channels,
            vec![
                LoopbackChannel {
                    direction: LoopbackDirection::Dial,
                    endpoint: GuestSocketEndpoint::Unix("/run/db.sock".into()),
                    vsock_port: VSOCK_UNIX_BASE_PORT,
                },
                LoopbackChannel {
                    direction: LoopbackDirection::Serve,
                    endpoint: GuestSocketEndpoint::Tcp(8080),
                    vsock_port: VSOCK_UNIX_BASE_PORT + 3,
                },
                LoopbackChannel {
                    direction: LoopbackDirection::Serve,
                    endpoint: GuestSocketEndpoint::Unix("/tmp/rpc.sock".into()),
                    vsock_port: VSOCK_UNIX_BASE_PORT + 5,
                },
            ]
        );
        assert_eq!(
            loopback_channels_config(&channels).unwrap(),
            "dial:/run/db.sock:65536,serve:8080:65539,serve:/tmp/rpc.sock:65541"
        );
    }

    /// A guest UNIX socket is not an `AF_INET` socket, so `AF_INET` hijacking
    /// does not take it from the guest and it is delivered; a TSI feature
    /// beyond `AF_INET` refuses every presentation.
    #[test]
    fn a_guest_path_survives_inet_hijacking_and_nothing_wider() {
        let manifest = presented(vec![unix_dial("/run/c/db.sock", "/run/db.sock")]);
        assert_eq!(
            guest_loopback_channels(&manifest, KRUN_TSI_HIJACK_INET, "macos")
                .unwrap()
                .len(),
            1
        );
        let error =
            guest_loopback_channels(&manifest, KRUN_TSI_HIJACK_INET | 1 << 1, "macos").unwrap_err();
        assert!(error.detail.contains("TSI features 0x3"), "{error}");
        let linux = guest_loopback_channels(&manifest, 0, "linux").unwrap_err();
        assert!(
            linux.detail.contains("linux") && linux.detail.contains("guestPath"),
            "{linux}"
        );
    }

    /// A guest socket under a share the worker mounts would be a node in the
    /// host directory behind it, so it is refused by name.
    #[test]
    fn a_guest_path_under_a_host_share_is_refused_by_name() {
        for guest in ["/work/db.sock", "/data/db.sock", "/data", "/work/a/b.sock"] {
            let manifest = presented(vec![unix_dial("/run/c/db.sock", guest)]);
            let error = guest_loopback_channels(&manifest, 0, "macos").unwrap_err();
            assert!(error.detail.contains(guest), "{guest}: {error}");
        }
        for guest in ["/workspace.sock", "/database/db.sock", "/tmp/data/db.sock"] {
            let manifest = presented(vec![unix_dial("/run/c/db.sock", guest)]);
            assert!(
                guest_loopback_channels(&manifest, 0, "macos").is_ok(),
                "{guest}"
            );
        }
    }

    #[test]
    fn the_native_tier_refuses_a_guest_path_by_name() {
        let error = refuse_guest_endpoint_off_the_guest_tier(
            Tier::Native,
            &unix_dial("/run/c/db.sock", "/run/db.sock"),
        )
        .unwrap_err();
        assert!(
            error.detail.contains("/run/db.sock") && error.detail.contains("native"),
            "{error}"
        );
    }

    /// §2 `guestState` compiles only on the microVM tier and only with the
    /// worker's lease for exactly that namespace.
    #[test]
    fn guest_state_compiles_only_with_its_lease_on_the_microvm_tier() {
        let committed = ConfinementManifest::new()
            .with_guest_state("service")
            .unwrap()
            .commit(None)
            .unwrap();
        for tier in [Tier::Native, Tier::MicroVm] {
            let error =
                capabilities_from_manifest(&committed, &std::env::temp_dir(), tier).unwrap_err();
            assert!(error.detail.contains("guestState"), "{tier:?}: {error}");
        }
    }

    /// An owner-only state root with the namespace `service`, a link
    /// `linked` to it, and a regular file `file`.
    fn state_root() -> (tempfile::TempDir, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap().join("state");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(root.join("service")).unwrap();
        std::os::unix::fs::symlink(root.join("service"), root.join("linked")).unwrap();
        fs::write(root.join("file"), b"").unwrap();
        (fixture, root)
    }

    /// Every refusal `GuestState::open` makes, and the lease a second open
    /// meets while the first is held. Releasing a lease is asserted in
    /// `tests/guest_state_admission.rs`, a binary nothing forks in: here a
    /// sibling test's forked child can hold the descriptor until it execs.
    #[test]
    fn guest_state_open_refuses_by_name_and_admits_one_holder() {
        use std::os::unix::fs::PermissionsExt;
        let (_fixture, root) = state_root();
        let error = GuestState::open(None, "service").unwrap_err();
        assert_eq!(error.code, crate::ErrorCode::NotProvisioned);
        assert!(error.detail.contains("--persistent-state-root"), "{error}");
        for (namespace, what) in [
            ("absent", "not a provisioned directory"),
            ("linked", "not a provisioned directory"),
            ("file", "not a provisioned directory"),
        ] {
            let error = GuestState::open(Some(&root), namespace).unwrap_err();
            assert_eq!(error.code, crate::ErrorCode::NotProvisioned, "{namespace}");
            assert!(error.detail.contains(what), "{namespace}: {error}");
        }
        let held = GuestState::open(Some(&root), "service").unwrap();
        assert_eq!(held.path(), root.join("service"));
        let busy = GuestState::open(Some(&root), "service").unwrap_err();
        assert_eq!(busy.code, crate::ErrorCode::ResourceConflict);
        assert!(
            busy.retryable && busy.detail.contains("already in use"),
            "{busy}"
        );
        drop(held);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o770)).unwrap();
        let error = GuestState::open(Some(&root), "service").unwrap_err();
        assert!(error.detail.contains("writable by no one else"), "{error}");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// The VMM is granted the leased directory only on the microVM tier and
    /// only for the namespace the document names.
    #[test]
    fn guest_state_compiles_with_its_own_lease_and_no_other() {
        let (_fixture, root) = state_root();
        fs::create_dir(root.join("other")).unwrap();
        let committed = ConfinementManifest::new()
            .with_guest_state("service")
            .unwrap()
            .commit(None)
            .unwrap();
        let service = GuestState::open(Some(&root), "service").unwrap();
        let other = GuestState::open(Some(&root), "other").unwrap();
        let run_rootfs = std::env::temp_dir();
        compile_capabilities(&committed, &run_rootfs, Tier::MicroVm, Some(&service))
            .expect("its own lease on the microVM tier");
        for (tier, lease) in [(Tier::MicroVm, &other), (Tier::Native, &service)] {
            let error =
                compile_capabilities(&committed, &run_rootfs, tier, Some(lease)).unwrap_err();
            assert!(error.detail.contains("guestState"), "{tier:?}: {error}");
        }
    }

    /// The state root's rules for one run: a socket beneath it is refused
    /// with or without `guestState`; a run granted a namespace leaves with
    /// its lease; without a root nothing is checked or leased. The lease is
    /// macOS's alone: elsewhere the grant is refused by name.
    #[test]
    fn admission_refuses_sockets_beneath_the_root_and_leases_the_namespace() {
        let (_fixture, root) = state_root();
        let beneath = format!("{}/service/db.sock", root.display());
        let elsewhere = "/run/c/db.sock";
        for guest_state in [false, true] {
            let base = if guest_state {
                ConfinementManifest::new()
                    .with_guest_state("service")
                    .unwrap()
            } else {
                ConfinementManifest::new()
            };
            let refused = base
                .clone()
                .with_unix_socket(UnixSocketGrant::connect(beneath.as_str()))
                .unwrap();
            let error = admit_guest_state(&refused, Some(&root)).unwrap_err();
            assert!(error.detail.contains(&beneath), "{error}");
            let fine = base
                .with_unix_socket(UnixSocketGrant::connect(elsewhere))
                .unwrap();
            match admit_guest_state(&fine, Some(&root)) {
                Ok(lease) => {
                    assert!(cfg!(target_os = "macos") || !guest_state);
                    assert_eq!(
                        lease.map(|lease| lease.path().to_path_buf()),
                        guest_state.then(|| root.join("service"))
                    );
                }
                Err(error) => {
                    assert!(!cfg!(target_os = "macos") && guest_state, "{error}");
                    assert!(error.detail.contains(std::env::consts::OS), "{error}");
                }
            }
        }
        for os in ["linux", "freebsd"] {
            let error = refuse_guest_state_off(os, "service").unwrap_err();
            assert!(
                error.detail.contains(os) && error.detail.contains("service"),
                "{error}"
            );
        }
        refuse_guest_state_off("macos", "service").unwrap();
        let unrooted = ConfinementManifest::new()
            .with_unix_socket(UnixSocketGrant::connect(beneath.as_str()))
            .unwrap();
        assert!(admit_guest_state(&unrooted, None).unwrap().is_none());
        let error = refuse_sockets_under_state_root(
            &root,
            &[
                UnixSocketGrant::connect(elsewhere),
                UnixSocketGrant::bind(beneath.as_str()),
            ],
        )
        .unwrap_err();
        assert!(error.detail.contains(&beneath), "{error}");
        refuse_sockets_under_state_root(&root, &[UnixSocketGrant::connect(elsewhere)]).unwrap();
    }

    /// Acceptance test 8: off macOS the presentation is refused by name.
    #[test]
    fn a_presentation_is_refused_by_name_off_macos() {
        let manifest = presented(vec![serve("/run/c/api.sock", 8080)]);
        for os in ["linux", "freebsd"] {
            let error = guest_loopback_channels(&manifest, 0, os).unwrap_err();
            assert!(error.detail.contains(os), "{error}");
            assert!(error.detail.contains("8080"), "{error}");
        }
        assert!(guest_loopback_channels(&manifest, 0, "macos").is_ok());
    }

    #[test]
    fn more_channels_than_the_init_presents_are_refused() {
        let grants = |count: usize| {
            (0..count)
                .map(|index| dial(&format!("/run/c/{index}.sock"), 10_000 + index as u16))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            guest_loopback_channels(&presented(grants(LOOPBACK_CHANNELS_MAX)), 0, "macos")
                .unwrap()
                .len(),
            LOOPBACK_CHANNELS_MAX
        );
        let error =
            guest_loopback_channels(&presented(grants(LOOPBACK_CHANNELS_MAX + 1)), 0, "macos")
                .unwrap_err();
        assert!(error.detail.contains("at most"), "{error}");
    }

    #[test]
    fn the_native_tier_refuses_a_guest_port_by_name() {
        let error =
            refuse_guest_endpoint_off_the_guest_tier(Tier::Native, &dial("/run/c/db.sock", 13306))
                .unwrap_err();
        assert!(error.detail.contains("13306") && error.detail.contains("native"));
        assert!(
            refuse_guest_endpoint_off_the_guest_tier(Tier::MicroVm, &dial("/run/c/db.sock", 13306))
                .is_ok()
        );
        assert!(
            refuse_guest_endpoint_off_the_guest_tier(
                Tier::Native,
                &UnixSocketGrant::connect("/run/c/db.sock")
            )
            .is_ok()
        );
    }

    /// Bead ley-line-open-bb2143: a path no UNIX socket address can carry is
    /// refused before any VMM, naming it.
    #[test]
    fn a_socket_path_longer_than_sun_path_is_refused_by_name() {
        let fits = format!("/{}", "s".repeat(SUN_PATH_MAX - 1));
        assert_eq!(fits.len(), SUN_PATH_MAX);
        assert!(vsock_unix_mappings(&presented(vec![UnixSocketGrant::bind(&fits)])).is_ok());
        let long = format!("/{}", "s".repeat(SUN_PATH_MAX));
        for grant in [
            UnixSocketGrant::bind(&long),
            UnixSocketGrant::connect_bind(&long),
        ] {
            let error = vsock_unix_mappings(&presented(vec![grant])).unwrap_err();
            assert!(error.detail.contains(&long), "{error}");
            assert!(error.detail.contains("grant 0"), "{error}");
        }
    }

    fn mapping(path: &std::path::Path, port: u32, listen: bool) -> VsockUnixMapping {
        VsockUnixMapping {
            port,
            host_path: std::ffi::CString::new(path.display().to_string()).unwrap(),
            listen,
        }
    }

    #[test]
    fn a_channel_host_end_that_cannot_exist_refuses_the_run() {
        let directory = tempfile::tempdir().unwrap();
        // macOS temp paths are long; keep the sockets inside sun_path.
        let root = directory.path().canonicalize().unwrap();

        // Serve: the VMM will bind, so the trial bind must succeed and leave
        // nothing behind.
        let served = root.join("s.sock");
        check_channel_host_ends(&[mapping(&served, 1, true)]).unwrap();
        assert!(!served.exists(), "the trial bind left its socket behind");

        // Serve, refused: a missing directory, and an occupied path.
        let error =
            check_channel_host_ends(&[mapping(&root.join("missing/s.sock"), 1, true)]).unwrap_err();
        assert!(error.detail.contains("directory"), "{error}");
        std::fs::write(&served, b"").unwrap();
        let error = check_channel_host_ends(&[mapping(&served, 1, true)]).unwrap_err();
        assert!(error.detail.contains("already exists"), "{error}");

        // Dial: a peer's socket is required, and a plain file is not one.
        let error = check_channel_host_ends(&[mapping(&served, 2, false)]).unwrap_err();
        assert!(error.detail.contains("not a socket"), "{error}");
        let peer_path = root.join("p.sock");
        let error = check_channel_host_ends(&[mapping(&peer_path, 2, false)]).unwrap_err();
        assert!(error.detail.contains("nothing is bound"), "{error}");
        let _peer = std::os::unix::net::UnixListener::bind(&peer_path).unwrap();
        check_channel_host_ends(&[mapping(&peer_path, 2, false)]).unwrap();

        // connect-bind dials the socket its own serve half creates.
        let both = root.join("b.sock");
        check_channel_host_ends(&[mapping(&both, 2, false), mapping(&both, 3, true)]).unwrap();
    }
}
