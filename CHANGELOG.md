# Changelog

All notable changes to ley-line-open are recorded here. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and
the project adheres to [Semantic Versioning](https://semver.org/).

Each entry references the bead ID(s) tracking the work in
[rsry](https://github.com/agentic-research/rosary) so the full design
context, scoping notes, and review history are recoverable.

## [Unreleased]

Pending entries live in [`changes/`](changes/README.md), one file per
change. Do not add entries here: `tools/bump_release_version.sh` assembles
the fragments into the next release's section.

## [0.33.1] — 2026-12-27

**The first published release since v0.32.0. It fixes three ways the daemon could
lose or damage stored work, and takes a `serde_json` security update.**
v0.33.0 was merged to `main` but never tagged, so it has no binaries and no Go
module; everything in the [0.33.0] section first ships here. The daemon wire is
unchanged: `wire_format_major` stays 3 and the projection stays
`projection-v13`. `SCHEMA_VERSION` moves to 0.33.1, and the Go module publishes
as `clients/go/leyline-schema/v0.33.1`; no `v0.32.0` or `v0.33.0` schema tag
exists.

Upgrade steps:
- **From v0.32.0: follow the [0.33.0] upgrade steps too.**
- **Resetting a daemon: use `--reset-arena`.** Deleting `<arena>.ctrl` no
  longer discards `live.db`.
- **`--arena-size-mib` sizes a new arena only.** An existing arena keeps its
  length.
- **Execution hosts: keep 1 GiB free on the run root.** Below that a run is
  refused as retryable `resourceExhausted` (`dac894`).

### Security

- **`serde_json` 1.0.157, for RUSTSEC-2026-0649, RUSTSEC-2026-0650 and
  RUSTSEC-2026-0659** (no bead of its own yet). RUSTSEC-2026-0650 lets a
  crafted JSON document get past the parser's nesting limit and overflow the
  stack. RUSTSEC-2026-0649 lets a `RawValue` read from a map hold text that is
  not one JSON value. RUSTSEC-2026-0659 is undefined behavior when a map with
  `bool` keys is read from untrusted JSON; no LLO type has such a key.
  `Cargo.lock` only.

### Fixed

- **A save through a mount no longer loses another writer's edit when a
  FLUSH arrives in the middle of it** (found under epic
  `ley-line-open-b2e687`; no bead of its own yet). When a FLUSH merged a
  save with another writer's change, the open handle silently switched to the
  merged bytes. An `fsync`, or a forked child closing its copy of the
  descriptor, sends a FLUSH before the writer sets the file's length, and
  that length then cut the other writer's lines off the merged bytes; both
  saves reported success. A FUSE or guest handle now keeps its writer's own
  bytes, and its next edit merges from them. The next open serves the merged
  file. An edit that then meets the other writer's lines is `ESTALE`, where
  it used to land over them.
- **Renaming a file no longer hides another writer's edit from a handle
  opened before it.** The rename gave every open handle the current blob as
  its base, so a later save made from older bytes landed as a plain replace
  and undid the edit. A handle now keeps the base it read.
- An `O_APPEND` write through a mount goes at the end of the handle's bytes
  when the kernel's size counts lines another writer landed, instead of
  leaving a gap of NULs.

- **A daemon restart no longer deletes the store when the control block
  reads as never published** (found under epic `ley-line-open-b2e687`; no
  bead of its own yet). `live.db` holds `_tree`, `source_blobs` and every
  accepted proposal, and the control block is published from it. At start
  the daemon unlinked `live.db`, `-wal` and `-shm` as "stale" whenever the
  control block had no published root, which is also what a control file
  that was removed, a publisher killed inside the seqlock, or a daemon
  killed before its first publish looks like. Without `--source` that was
  the only copy of the accepted writes. An existing `live.db` is now always
  reopened and the first publish repairs the control block; only
  `--reset-arena` discards it. A file at that path that will not open is
  refused by name and left as it is, and the refusal suggests
  `--reset-arena` only when SQLite reports that it is not a database.
  Deleting `<arena>.ctrl` therefore no longer resets a daemon: use
  `--reset-arena`.

- **A daemon start no longer cuts a grown arena back to `--arena-size-mib`**
  (found under epic `ley-line-open-b2e687`; no bead of its own yet). A
  snapshot grows the arena when the image outgrows it, and buffer offsets
  derive from the file's length. Every start set the file's length to the
  flag's value (64 MiB by default), so after any growth the next start cut
  or moved the published image while the control block still advertised the
  grown size and root: a reader mapping the advertised size faulted past the
  end of the file, and the arena could no longer restore a lost `live.db`.
  An existing arena now keeps its length; the flag sizes a new arena only. A
  control block whose recorded size disagrees with the file is corrected to
  the file's length, root unchanged.
- **Recovering `live.db` from the arena no longer replays a write-ahead log
  left by the lost file.** SQLite replays any `-wal` it finds beside a
  database, so the recovered store was the published image plus whatever
  pages that log held. The log is now set aside as `<live.db>-wal.orphaned`
  and the recovered store is exactly the published image; the start says so.
- **The refusal of a `live.db` written by another projection version no
  longer reads as "delete the .db" without saying that the file is also the
  store.** It now says what deleting it loses.

- **The execution daemon removes the run directories a crashed daemon left, and refuses a run when the run root is nearly full** (bead `ley-line-open-dac894`).
  - **Directory names.** Each run's directory is now named for the daemon that made it: `leyline-run-<pid>-…` or `leyline-native-run-<pid>-…`.
  - **Sweep at start.** `execution-daemon` removes, at start, each such directory whose daemon is gone, restoring owner permissions first. It names each one. It leaves a live daemon's directories and any other name alone, including earlier releases' pid-less names. `backends::run_root::sweep_stale_runs` does this.
  - **Free-space floor.** A run whose run root has less than `RUN_ROOT_FREE_FLOOR_BYTES` (1 GiB) free is refused as retryable `resourceExhausted`, before anything is created or spawned. `with_run_root_free_floor` on either backend changes the floor. On a CAS volume, runs and the CAS share one size cap.
  - **Not yet bounded.** What a running guest writes is still unbounded; that is `ley-line-open-b1418f`.
  - **Refused run roots.** A run root refused as case-insensitive is no longer left behind. The refusal now reads "check the run root", not "provision the CAS root".
  - **Hard links into the CAS.** The native confinement suite now pins that a guest's hard link to a CAS file on the run root's own filesystem is refused by the sandbox (`ley-line-open-dab663`).

## [0.33.0] — 2026-12-03

> Never tagged or published. Everything in this section first ships in v0.33.1,
> whose Go module is `clients/go/leyline-schema/v0.33.1`.

**A microVM services and issuer-tooling release: a service run keeps state at
`/data` and reaches its channels as guest UNIX sockets, an embedder can block on
a run's end through the broker layer, and an issuer can author and check
execution/v1 messages from JSON.** The daemon wire is unchanged:
`wire_format_major` stays 3 and the projection stays `projection-v13`.
`SCHEMA_VERSION` moves to 0.33.0, and the Go module publishes as
`clients/go/leyline-schema/v0.33.0`; no `v0.32.0` schema tag exists, since
v0.32.0 was a binary-only release.

Upgrade steps:
- **Embedders that waited on a backend: use `Backend::wait_outcome`
  (`bd90b4`).** `KrunWorkerBackend::wait_for_outcome`,
  `KrunWorkerBackend::wait_for_completion` and
  `NativeWorkerBackend::wait_for_completion` are removed. On a `Brokered`
  backend, call `brokered.wait_outcome(run_id)` rather than waiting through
  `brokered.inner()`, and read `.status` where `wait_for_completion` was read.
- **Launchers that pin a microVm `configDigest`: re-pin (`94af9f`).** Every
  resolved `backend.microVm` document now carries `persistentStateRoot`, so
  its canonical bytes and `configDigest` change even when the key is unset.
  Re-pin from this release's `--print-config`; the deployment-config/v1
  vector `cloister-host-runtime-shape` moves to `blake3-256:33909242…`.
- **Consumers of vendored spec files: re-vendor.** The credential-isolation v1
  vectors (`ce6da0`), the confinement/v1 vectors (`manifest-guest-port.json`
  extended, `manifest-guest-state.json` new), the deployment-config/v1
  published schema and vectors (`94af9f`), and `execution.tools.json`
  (`OpInfo.tags`, `d7d914`) all change, each with its `VECTORS.sha256` or
  digest pin.
- **confinement/v1 issuers: two additive keys.** `guestState` (a namespace
  mounted at `/data`, granted only with the daemon's
  `--persistent-state-root` or `backend.microVm.persistentStateRoot`) and the
  §6 object `{guestPath, mode, path}`. A runner without them refuses both by
  name, so a document carrying either fails closed on an older runner.

### Security

- **Refuse small-order Ed25519 keys** (bead `ley-line-open-7bc811`). A
  small-order key, such as the identity point, accepts a forged signature
  over any message under non-strict verification. `--trust-key` now refuses
  one at daemon start, and envelope and RunGrant verification treat a
  signature under one as invalid.

- **curve25519-dalek 5.1.0** (RUSTSEC-2026-0620, bead `ley-line-open-caa5d8`).
  The lockfile moves curve25519-dalek, which ed25519-dalek 3.0.0 pulls in,
  from 5.0.0 to 5.1.0, fixing a scalar multiplication arithmetic bug in the
  AVX-512 backend. No source change.

### Breaking

- **Every resolved microVm `ExecutionDaemonConfig` has a new `configDigest`,
  and `BackendDeployment::MicroVm` has a new field** (bead
  `ley-line-open-94af9f`).
  - The resolved document now always carries
    `backend.microVm.persistentStateRoot` (`null` when unset), so the
    canonical bytes and `configDigest` of every `backend.microVm` document
    change, even one that does not set the field. A launcher that pins a
    digest (`--expect-config-digest`, or a stored `configDigest`) re-pins it
    from this release's `--print-config`. Native documents are unchanged.
  - The deployment-config/v1 vectors `microvm-every-field` and
    `cloister-host-runtime-shape` (`execution-daemon-config-cases.json`) and
    `cloister-host-runtime-shape` (`toml-equivalence.json`) are re-pinned,
    with `VECTORS.sha256`; `cloister-host-runtime-shape` moves to
    `blake3-256:33909242…`.
  - Rust API: `leyline_runtime::deployment::BackendDeployment::MicroVm`
    gains `persistent_state_root: Option<PathBuf>`, and
    `leyline_schema_spec::deployment_config::BackendSettings::MicroVm` gains
    `persistent_state_root: Option<String>`. An embedder that destructures
    either variant without `..` adds the field. The new reason
    `state-root-overlaps` is a new `Reason` variant.

- **`KrunWorkerBackend::wait_for_outcome`, `KrunWorkerBackend::wait_for_completion`
  and `NativeWorkerBackend::wait_for_completion` are removed** (bead
  `ley-line-open-bd90b4`). Use `Backend::wait_outcome(run_id)`, which returns
  the `RunOutcome` (`.status` for what `wait_for_completion` returned). Waiting
  on a backend inside `Brokered` through `Brokered::inner()` consumed the
  completion before the broker layer saw it, leaving the broker running and
  the endpoint registered; wait on the `Brokered` itself.

### Added

- **`backend.microVm.persistentStateRoot` in execution deployment config**
  (bead `ley-line-open-94af9f`). An `ExecutionDaemonConfig` document can name
  the directory of provisioned guestState namespaces, which until now only
  `--persistent-state-root` could set. It defaults to `null` (no persistent
  state) and is fail-closed. A relative path is refused like every path. A
  root that shares a directory with the CAS root, the run root or the source
  tree, or contains the state directory, is refused (`state-root-overlaps`),
  on the spelling and again on the host. The host check also refuses a root
  that is missing, not a directory, or writable by anyone but the daemon
  user: the rule each run's guestState admission already applied. The
  resolved microVm document always carries the key, which changes its
  `configDigest` (see Breaking).

- **`Backend::wait_outcome`: a blocking wait for a run's end, through
  `Brokered` too** (bead `ley-line-open-bd90b4`, for cloister-f40a86). An
  embedder with no `ExecutionService` can now block until a run ends and get
  its `RunOutcome`. Called on `Brokered`, the run's broker is drained and
  stopped, its endpoints released and its connections carried in the outcome
  before the call returns. A broker that ends under the live run ends the
  wait with the run failed; a `cancel`, from another thread during the wait
  or before it began, ends it with the run cancelled (`cancelled`) and its
  connections. One wait per run: a second is refused (`resourceConflict`),
  and the id does not restart until the wait has collected the run. A
  `cancel` on either backend now wakes a blocked wait itself, so a wait
  cannot outlive a supervisor that never publishes. The libkrun and native
  backends implement it; a backend that does not refuses by name
  (`unsupportedBackend`).

- **Construct DSSE envelopes from detached Ed25519 signatures** (bead
  `ley-line-open-cb98b9`, #603). Verify the signature against the statement's
  signing bytes before constructing the envelope.

- **Issue workspace runs after one daemon start** (bead
  `ley-line-open-d13576`, #602). A trusted execution catalog can admit a named
  source-backed workspace. Read the live store address from daemon `status`
  and use it in the signed grant.

- **Project CLI argument, placeholder, and operation tag annotations into
  tooldefs** (bead `ley-line-open-d7d914`, #599). Align optional TypeScript
  properties with Zod validators and name unsupported legal Cap'n Proto
  union constructs in diagnostics. `OpInfo` gains `tags @4`, so the
  published `execution.tools.json` bytes change (`OpInfo.tags` is required
  in its JSON Schema); a consumer that pins that file by digest, such as
  Cloister's `llo-execution-contract.lock.json`, moves its digest.

- **Author execution/v1 messages from JSON through the CLI** (bead
  `ley-line-open-d820db`, #606). Derive run identities, prepare and
  verify detached signatures for grants and evidence, and validate the
  catalog without a Rust caller.

- **A declared channel can reach a guest workload as a UNIX socket**
  (bead `ley-line-open-db2172`, GitHub #601). A confinement/v1 §6
  `connect` or `bind` grant may carry `guestPath` in place of `guestPort`:
  the guest init binds the dial socket at that path (mode 0600) before the
  workload starts, or joins a host peer to the workload's listener there,
  never through a symbolic link. A grant carries one guest address; the
  path is absolute, at most 107 bytes, in POSIX portable filename
  characters. A broker connection's endpoint may be presented either way
  (ADR-0046 cross-document rule, otherwise unchanged). LLO libkrun patch
  `0017`; the init now reads the channel list from a file the worker
  writes, so long paths do not overflow the guest kernel command line.
  Refused by name on the native tier, under `/work` or `/data`, and off
  macOS.

- **Expose allocation and partition addresses in the CAS Wasm release
  asset** (bead `ley-line-open-dbacd2`, #605). The release gate runs the
  substrate's blob and partition vectors against the staged binary.

- **A microVM service can keep state across runs** (bead
  `ley-line-open-e0e595`, GitHub #600). confinement/v1 §2 `guestState`
  names one namespace in the signed document; the operator provisions
  `<dir>/<name>` under the execution daemon's new `--persistent-state-root`,
  and the workload sees it read-write at `/data` on every run granted it,
  one VM at a time (a second is refused `resourceConflict`, retryable).
  Without the flag, with an unprovisioned or linked namespace, or with a
  root another user can write, the run is refused by name before its
  rootfs is copied. On a daemon with a state root, every run's §6 socket
  and every broker endpoint beneath the root is refused, before the
  broker binds it. Every virtio-fs share (`/data`, `/work`) is now mounted
  nosuid and nodev (LLO libkrun patch `0018`). The native tier and
  non-macOS hosts refuse the grant. Vectors in
  `confinement/v1/test-vectors/manifest-guest-state.json`.

### Changed

- **Public schema version 0.33.0** (beads `ley-line-open-caa5d8`,
  `ley-line-open-42f303`). `SCHEMA_VERSION` moves to 0.33.0 for the schema
  surface changed since `clients/go/leyline-schema/v0.31.0`:
  `StatusResponse.storeRoot`, the `_traits.capnp` annotations `position` and
  `valueName` and `OpInfo.tags`, the credential-isolation v1 vectors, the
  confinement/v1 `guestState` and `guestPath` vectors and patterns, and the
  deployment-config `persistentStateRoot` schema and vectors. The Go module
  publishes as `clients/go/leyline-schema/v0.33.0`, with this release; no
  `v0.32.0` schema tag exists.

- **confinement/v1's JSON Schema refuses a path whose first component is
  `..`** (bead `ley-line-open-db2172`). The `AbsolutePath` pattern's
  lookahead missed a leading `..` (`/..`, `/../x`), which every LLO parser
  already refused; its RE2-compatible rewrite, which Go validators can
  compile, refuses it too. `GuestPath` is RE2-compatible as well. A
  document the parser accepted is unaffected; an independent validator
  using the schema now agrees with the parser here. Pinned by the reject
  vector `socket-path-leading-dot-dot` in `manifest-guest-port.json`.

### Fixed

- **A process whose network confinement nono could not complete is refused,
  not run** (bead `ley-line-open-416b14`). On Linux, nono reports how it
  enforced the network clause when Landlock alone could not. The native
  worker, the libkrun worker's VMM and the connection broker discarded that
  report, so a seccomp proxy fallback (`ProxyOnly`), whose filter must be
  installed after a fork that none of them performs, ran with TCP
  unenforced. All three now confine through one helper that accepts only
  `None` and `BlockAll` and refuses `ProxyOnly` by name.

- **`task clippy` lints test, bench and example code** (bead
  `ley-line-open-559d54`). It runs `cargo clippy --workspace --all-targets`,
  so `task ci` lints every target on macOS locally and on Linux in `ci.yml`,
  where Linux-only test code compiles. The lints already present in tests,
  benches and examples on both platforms are fixed.

- **`--persistent-state-root` refuses a root that overlaps the CAS, the run
  root or the source tree** (bead `ley-line-open-94af9f`). A guestState
  namespace beneath the root is mounted writable at a guest's `/data`, so a
  root equal to, inside or above the CAS root let a signed namespace name
  reach CAS objects, and one sharing the run root reached other runs'
  rootfs. The execution daemon now refuses such a root at start, along with
  one that is missing or writable by another user, with the rules the
  deployment-config host check applies. The backend and the connection
  broker are given the root together.

- **`execution-author grant` checks a grant's connections before signing**
  (bead `ley-line-open-bdb202`). A grant's `connectionsDigest`,
  `connectionsDocument` and `credentialBrokerRefs` marker
  `cloister/connections/v1` must follow ADR-0046 S3, as the daemon checks
  after the signature. `grant` now refuses a grant that breaks the rule by
  name, before it emits signing bytes. `leyline_runtime::authorization::check_grant_connections`
  exposes the daemon's own check over unsigned grant bytes.

- **Reconcile credential-isolation v1 prose and vectors** (bead
  `ley-line-open-ce6da0`, #604). The prose now specifies the query append,
  the key-sorted JSON body and the ten-field LF receipt commitment the
  vectors already pinned. The Shape R error body and the lease envelope
  vectors now follow `wire/error-responses.md` and Interlace 0.1.0
  (`Authorization: Signet`, `X-Signet-*`, the full request URL signed).
  `bodyField` emits numbers in ECMAScript Number form and refuses an integer
  literal outside ±(2^53 − 1), pinned by the new `body-field-numbers.json`.
  Six draft vector files change, one is added, and `VECTORS.sha256` is
  re-pinned, so an implementation that vendors the vectors re-vendors
  them.

- **`broker_control` tests no longer fail with ETXTBSY on Linux** (bead
  `ley-line-open-fb9dc6`). Every test in the binary now holds
  `common::serial()`, as every other runtime test binary that writes an
  executable fixture does: a stand-in broker script written on one test
  thread could be inherited, open for writing, by another thread's fork, and
  its exec then failed with "Text file busy". Test-only.

## [0.32.0] — 2026-11-27

**A connections release: the execution service serves a grant's declared
connections through a per-run broker, and the broker ships as a release
asset.** Nothing changes on the daemon wire: `wire_format_major` stays 3,
the projection stays `projection-v13`, and `SCHEMA_VERSION` stays 0.31.0,
because the public schema surface (the Go client, the schema-spec IDL and
vectors) is unchanged since `clients/go/leyline-schema/v0.31.0`.

Upgrade steps:
- **`Backend` implementors: `Backend::start` takes a third argument,
  `RunConnections` (`5308b7`).** A backend that serves no connections passes
  `RunConnections::none()` through and keeps its behavior. `RunOutcome` and
  `RunReceiptData` gained a `connections` field, so a struct literal of
  either needs it. An embedder with no daemon that wants connections wraps
  its backend in `Brokered::new(backend, BrokerConfig::new(path))` and
  passes `RunConnections::verified(..)`.
- **Operators: `execution-daemon --connection-broker <path>`.** The path is
  an executable `leyline-conn-broker`; the daemon refuses to start on a
  path that is not one. With the flag the daemon advertises the capability
  `cloister/execution/v1/connections` and serves a `RunGrant` that carries
  `connectionsDigest` and `connectionsDocument`; without it nothing
  changes, and such a grant is refused by name as before.
- **Download the broker with the release: `leyline-conn-broker-darwin-arm64`
  (new asset, listed in `SHA256SUMS`).** Only a darwin broker ships; the
  broker refuses before ready off macOS in this slice.

Also: every child the runtime starts (workers, brokers, `codesign`,
`hdiutil`) is spawned through one helper that hands it exactly the
descriptors it names (`posix_spawn` with `POSIX_SPAWN_CLOEXEC_DEFAULT` on
macOS, `close_range` on Linux), so no sibling inherits another run's
lifeline write end; `cancel` reaches a run that is still starting.

### Breaking

- **The execution service serves a grant's connections: `Backend::start`
  takes the run's connections, and a daemon with a broker advertises
  `cloister/execution/v1/connections`** (bead `ley-line-open-5308b7`,
  ADR-0046 Slice 1 S2, S6, S7, S8). Start `execution-daemon` with
  `--connection-broker <path to leyline-conn-broker>` (an executable file,
  or the daemon refuses to start): a `RunGrant` carrying
  `connectionsDigest`, `connectionsDocument` and the `credentialBrokerRefs`
  marker then gets one broker for its run, and the workload reaches each
  declared loopback target through it (`127.0.0.1:<guestPort>` in a microVM,
  the endpoint path on the native tier; macOS only in this slice). Without
  the flag the daemon advertises no such capability and refuses the grant by
  name, as before. Before anything is spawned the run is checked and refused
  by connection name: a tier that does not deliver connections, a target
  other than `127.0.0.1`, an endpoint without exactly one confinement/v1 §6
  connect grant in the tier's spelling, a bind-capable §6 grant or a §2
  write grant that reaches an endpoint, an endpoint path that exists or
  whose directory is not private, and an endpoint another live run holds. A
  §6 connect grant with no connection stays legal. The broker is spawned,
  must report ready within 5 s with the document's digest, and only then is
  the workload started; any failure after the spawn kills it and unlinks its
  endpoints. `cancel` now reaches a run that is still starting. A broker
  that exits during a run fails the run and cancels its workload. At every
  terminal state the broker is drained first, so the receipt carries
  `connectionsDigest` and one `connections` outcome per declared connection
  (`complete` false only after a broker crash); a receipt for a run without
  connections is unchanged. **Breaking for embedders:** `Backend::start` has
  a third parameter, `RunConnections` (pass `RunConnections::none()`), and
  `RunOutcome` and `RunReceiptData` gained a `connections` field. An
  embedder with no daemon wraps its backend in `Brokered::new(backend,
  BrokerConfig::new(path))`, passes `RunConnections::verified(..)`, probes
  `Backend::connections()` (absent means refuse), and observes the run's end
  through the wrapper. Limits: the broker's path is a flag until the
  daemons adopt the deployment configuration document
  (`ley-line-open-52c177`). The broker binary ships with this release as
  `leyline-conn-broker-darwin-arm64` (`ley-line-open-caa20b`, below).

### Added

- **The release attaches `leyline-conn-broker-darwin-arm64`** (bead `ley-line-open-caa20b`; ADR-0046 Slice 1).
  A daemon serves a grant's connections only when started with
  `execution-daemon --connection-broker <path>`, and an embedder needs
  `BrokerConfig { binary }`; until now that binary came only from a source
  build. The release's darwin-arm64 leg builds it
  (`task release:conn-broker:target`), stages it with the linker's ad-hoc
  signature and no entitlement, as the `leyline` CLI ships, lists it in
  `SHA256SUMS`, and runs the staged copy's refusals
  (`task release:conn-broker:smoke`): a bad `--lifeline-fd`, a missing
  value, an unknown flag and a descriptor that is not open are each refused
  by name with exit status 2. Only a darwin broker ships, because the broker
  refuses before ready off macOS. The test-only
  `leyline-conn-broker-unconfined` is refused by name by staging, by
  per-target artifact verification and by public release verification, even
  when a manifest and the asset contract both list it.

### Fixed

- **Every child the runtime starts inherits exactly what it names** (bead `ley-line-open-528525`; ADR-0046 Slice 1 S7).
  Native workers, libkrun workers, connection brokers and the `codesign` and
  `hdiutil` runs are now spawned through one helper
  (`leyline_runtime::backends::spawn`). On macOS it is `posix_spawn` with
  `POSIX_SPAWN_CLOEXEC_DEFAULT` and file actions for the standard streams and
  the inherit list. On Linux, where pipes are close-on-exec atomically, the
  child marks every descriptor from 3 up close-on-exec with `close_range`
  before exec, then hands over exactly the named ones; on a kernel without
  `close_range` (before 5.11) it marks the descriptors listed just before the
  spawn instead. Before, a child spawned on one thread at the moment another
  thread had created a lifeline pipe but not yet marked it close-on-exec
  (macOS has no `pipe2`) inherited that run's write end and kept its worker
  or broker alive after its supervisor died. The process group, `SIGPIPE`
  default and empty signal mask are kept. On Linux a spawn forks, and from
  the fork to its exec the new child holds a copy of every descriptor the
  daemon held, another run's lifeline write end among them; the copy closes
  at that exec. A write end closed while children forked before that are
  still between fork and exec is seen at its far end once the last of them
  has exec'd. After every exec, a child holds exactly what it was named, on
  both platforms. In the API, `Spawn::inherit` takes a `BorrowedFd`, so a
  descriptor stays open until the spawn is done with it, and `Spawn::spawn`
  refuses, by name, a program that is no absolute path and an inherit entry
  whose source is a standard stream or another entry's target.

## [0.31.0] — 2026-11-23

**A wire break and a supervision release: the daemon speaks
`wire_format_major` 3, and every worker, the broker and the daemon itself
can be tied to the life of the process that supervises it.** Arenas do not
re-parse: the projection stays `projection-v13`. `SCHEMA_VERSION` is
0.31.0, because `daemon.capnp` changed (`QueryCell`, `QueryTruncation`,
`QueryResponse.rows` @5 and `truncation` @6).

Upgrade steps:
- **Daemon clients: read rows by position (wire major 3, #593).** A
  `query` row is a list of `QueryCell` unions in `columns` order
  (`{"text": "..."}` or `{"null": null}`), not an object keyed by column
  name. A reply cut short carries `truncation: {"limit": N}`.
  `QueryRequest.limit` is a `UInt32`; a value that does not fit is refused
  with `limit_out_of_range` before anything runs, and `limit: 0` now means
  the default of 1000 rows. A major-2 client fails the version handshake
  instead of misreading rows. Go clients move to `wire.QueryCell` and
  `wire.QueryTruncation`.
- **Proposal writers: touching edits now conflict (ADR-0045 T5
  amendment).** An edit on a line adjacent to another writer's change is
  refused `stale`, where it used to merge; edits with an unchanged line
  between them still merge. Read the current bytes and propose again.
- **Upgrade the workers with `leyline-runtime`.** `leyline-krun-worker`
  and `leyline-native-worker` require `--lifeline-fd`: an older worker
  refuses the option, and these workers refuse an older backend that does
  not pass it. An embedder built against `leyline-runtime` 0.31.0 runs
  `leyline-krun-worker-darwin-arm64` from this release and a
  `leyline-native-worker` built from 0.31.0. Anything that spawns a worker
  itself must pass the option.
- **Launchers: `leyline daemon --lifeline-fd N`.** A launcher that keeps
  the only write end of a pipe and passes its read end makes the daemon
  shut down gracefully (unmount, final publish, socket cleanup) when the
  launcher dies, `SIGKILL` included. Without the flag nothing changes.

Also: the connection broker (`leyline-conn-broker`, ADR-0046 Slice 1),
with nothing spawning it until the service integration in v0.32.0, so
grants with connections are still refused at start; the native worker and
the krun worker end with their supervisor, and a starting run can be
cancelled on both tiers; `gix-merge` 0.24, jj-lib 0.47.1, quinn-udp 0.5.16
and url 2.5.9 for published advisories. For contributors, work now lands
on `integration` by the local `task ci` receipt (`task land:integration`);
pull requests into `main` still run the runner.

### Security

- **quinn-udp 0.5.16 (RUSTSEC-2026-0538).** quinn-udp 0.5.15's receive loop could spin after a truncated datagram. It reached `leyline-runtime` through nono, sigstore, reqwest and quinn. The lock moves to the semver-compatible 0.5.16 (`ley-line-open-a76ea7`).

- **`heapless` 0.8 out of the shipped closure, url 2.5.9, and leyline-vcs on jj-lib 0.47.1 (RUSTSEC-2026-0574 to 0582, RUSTSEC-2026-0592, RUSTSEC-2026-0543)** (bead `ley-line-open-ed4736`). `leyline-cli` reached `heapless` 0.8, which has nine soundness advisories, through `gix-merge` 0.17, `gix-hash` 0.25 and `faster-hex` 0.10. The three-way merge of a proposal against a moved base (ADR-0045 T5) moves to `gix-merge` 0.24 (`gix-hash` 0.29, `faster-hex` 2), which merges touching edits differently (see Changed). `url` moves to 2.5.9 in the lock. `leyline-vcs` moves from jj-lib 0.42 to 0.47.1 (gix 0.90), which drops `chrono` from its closure. Its public API is unchanged. jj-lib 0.47.1 still reaches `heapless` 0.8 through gix 0.90's `gix-hash` 0.28, and `chrono` still arrives through witchcraft in the not-shipping `engine-witchcraft` feature. Neither crate ships.
  `deny.toml` carries dated ignores for those two paths (bead `ley-line-open-fd42ee`, expiring 2027-02-22), which `tools/lint_deny_ignores.sh` confirms are off the shipped closure.

### Breaking

- **Wire break, `wire_format_major` 3: `query` rows are lists of typed cells in `columns` order, not objects keyed by column name, and truncation is a declared field** (beads `ley-line-open-0a18bc`, `ley-line-open-47d5c5`). A keyed row lost a value whenever two columns shared a name: `SELECT 1 AS id, 2 AS id` answered `[{"id": "2"}]`. Each row is now a list of `QueryCell` unions, one per column in `columns` order, so that query answers `[[{"text": "1"}, {"text": "2"}]]`. A cell is `{"null": null}` for SQL NULL or `{"text": "..."}` for every other value, so NULL is carried by the schema and stays distinct from `""`. Values keep their text rendering (integers and reals in decimal, blobs as lowercase hex); typed members are the intended additive extension. A client that reads `row[column_name]` must read `row[i]` for the column's index and branch on the cell's member. In `daemon.capnp`, `QueryResponse.rows` is a new field (@5, `List(List(QueryCell))`), and the old @2 is retired as `retiredRows` (`retired_rows`), never emitted. A reply cut short by the row limit now carries `truncation: {"limit": N}` (`QueryResponse.truncation` @6, struct `QueryTruncation`), absent otherwise; the undeclared `truncated: true` and `limit: N` keys are gone. `QueryRequest.limit` is declared as `UInt32`: absent or 0 means the default of 1000, and any other value that is not an integer fitting `UInt32` (wider than `UInt32`, negative, fractional, or not a number) is refused with the new refusal reason `limit_out_of_range` (`action` `limit`, `subject` the requested value as JSON text) before anything runs, never clamped. Before, a value above `UInt32` was accepted, a negative, fractional or non-number value got an untyped `query: invalid value` error, and `limit: 0` answered zero rows marked truncated; a client that sent `limit: 0` to get only `columns` now gets up to 1000 rows and should put `LIMIT 0` in its SQL instead. The daemon encodes the whole `query` success response with the schema's JSON codec and no longer patches its JSON. `wire_format_major` moves from 2 to 3, so a major-2 client fails the version handshake instead of misreading rows; `compat_min_schema_version` stays 0.6.0, because the major does the refusal. In the Go module, `wire.QueryResponse.Rows` is `[][]wire.QueryCell`, `wire.QueryResponse.Truncation` is a `*wire.QueryTruncation`, `wire.QueryRow` is removed, and `wire.QueryCell` refuses anything but exactly one known member, a member repeated under one key included. The Go drift gate no longer skips `query`. A new gate, `task schema:daemon-fixture-codec`, round-trips every daemon protocol fixture through `daemon.capnp` with the reference capnp JSON codec and requires the same JSON types back (`0` is not `0.0`), refuses a `retired_*` key, and looks each fixture's struct up in a declared table pairing every Go binding with its capnp struct, which must match the Go gate's decoders. It found that the `sheaf_invalidate` fixture and the Go test mirror both omitted `prior_generation`, which the daemon sends, and that the `sheaf_defect` and `sheaf_status` fixtures wrote `defect` as `0.0` where the daemon writes `0`; all are fixed. Text cells holding NUL and control characters round-trip through the Rust codec, the reference codec and the Go decode.

- **`leyline-native-worker` now requires `--lifeline-fd`; the worker binary and `leyline-runtime` must be upgraded together** (bead `ley-line-open-62e3b1`).
  A native worker and its workload no longer outlive the process supervising
  them, as the microVM tier's since `ley-line-open-f963e6`. The worker's
  standard input is its lifeline (`--lifeline-fd 0`): `NativeWorkerBackend`
  keeps its write end until the worker is reaped, and when the embedding
  process ends, `SIGKILL` included, the worker kills its workload and its
  process group and exits. Spawning still takes the `posix_spawn` path. The
  worker refuses, by name, a missing or malformed lifeline, standard output
  or error as one, and a descriptor that is not a readable pipe or socket.
  The workload's standard input is `/dev/null` when the worker's is the
  lifeline. In the backend API, `NativeWorkerBackend::cancel` now reaches a
  run from before its spawn until readiness: it returns once the worker is
  reaped and its run root removed, answers `true` (or the cleanup's error),
  and the racing `start` ends `cancelled`; `Ok(false)` means no such run and
  no worker. A cancel queued while a start fails on its own is answered
  `false` when no worker was spawned, or with an error naming a run root that
  could not be removed; the microVM backend answers the same way.
  `ExecutionService::cancel` reaches a starting run separately
  (`ley-line-open-5308b7`). Limits: a descendant that forks and calls
  `setsid` leaves the group and survives (`ley-line-open-492252`); a killed
  embedder leaves the run root behind (`ley-line-open-62f6c9`); and until
  `ley-line-open-528525`, a sibling spawned at the moment the stdin pipe is
  created can briefly inherit its write end.

- **`leyline-krun-worker` now requires `--lifeline-fd`; the worker binary and `leyline-runtime` must be upgraded together** (bead `ley-line-open-f963e6`).
  A libkrun worker and its VM no longer outlive the process supervising
  them. `KrunWorkerBackend` hands each worker the read end of a lifeline pipe
  (`--lifeline-fd`) and keeps its only write end until the worker is reaped.
  When the embedding process ends for any reason, `SIGKILL` included, the
  worker reads end-of-file and exits at once, taking its VM with it; this works
  on macOS, which has no `PR_SET_PDEATHSIG`. The worker refuses, by name, a
  missing or malformed lifeline, a standard stream (0-2), the workspace
  share's descriptor, and a descriptor that is closed, not readable, or not a
  pipe or socket. An older worker given `--lifeline-fd` refuses it as an
  unknown option, and this worker refuses an older backend that does not pass
  it. Anything that spawns `leyline-krun-worker` itself must pass the option
  (`worker::inherit_only_with_lifeline` does so). In the backend API,
  `KrunWorkerBackend::cancel` now reaches a run between spawn and readiness:
  it returns once the worker is reaped and its ephemeral run root removed,
  answers `true` (or the cleanup's error), and the racing `start` ends
  `cancelled`; `Ok(false)` means no such run and no worker.
  `ExecutionService::cancel` reaches a starting run separately
  (`ley-line-open-5308b7`). The lifeline is one module
  (`leyline_runtime::lifeline`), shared with the connection broker.

### Added

- **The connection broker: the `leyline-conn-broker` binary and
  `leyline_runtime::broker`** (bead `ley-line-open-52b5b3`, ADR-0046 Slice 1 S4, S5).
  One broker per run listens on each declared UNIX endpoint and joins every accepted
  connection to that connection's one committed loopback target. It copies bytes with
  every descriptor a client passes closed on arrival: it reads with `recvmsg(2)`,
  because macOS installs an `SCM_RIGHTS` descriptor even on a plain `read(2)`. It has no parser, no
  resolver and no credential.
  - **Peers:** it accepts only the daemon's uid, and on the microVM tier only the run's
    worker pid. Any other peer is closed and counted as foreign.
  - **Hold and cap:** an `ECONNREFUSED` upstream is held with 5–200 ms backoff for at
    most 10 s, ending early when the client hangs up. The run's cap is 256 simultaneous
    connections.
  - **Bind, then confine:** it binds every endpoint, then confines itself on macOS with
    nono's base profile plus denies (exec, fork, all file reads and writes, the
    `mach-lookup`), so name resolution fails, with outbound TCP only to the declared
    ports. The mDNSResponder socket stays reachable, because nono emits its DNS allow
    after every platform rule (`ley-line-open-fb5c4b`).
    Then it reports ready with the `connectionsDigest` it bound, which the supervisor
    compares with the grant's.
  - **Lifecycle:** it exits the moment its lifeline pipe ends, and drains open
    connections into its records on request; an open connection's byte counts there are
    lower bounds.
  - **Supporting pieces:** the endpoint preflight (path absent, parent a private,
    non-symlinked directory owned by the daemon, `sun_path` fits), the endpoint registry
    that refuses whichever of two overlapping runs registers second, the delivered-target
    check (`127.0.0.1` only, others refused as "loopback address not delivered by this
    runtime") and receipt aggregation.
  - **Not wired up yet:** nothing spawns the broker until the service integration
    (`ley-line-open-5308b7`), so grants with connections are still refused at start.

- **The loopback probe, and a macOS CI job for the connection broker** (bead
  `ley-line-open-52deb4`, ADR-0046 Slice 1 S11a). `tests/broker_loopback_probe.rs`
  measures, for `127.0.0.1`, `127.0.0.2`, `127.255.255.254` and `::1` on each platform,
  four things:
  - whether the address is available (an unavailable row is never a pass);
  - whether a child confined by the broker profile for a grant naming that address
    reaches it on the allowed port;
  - whether the profile for another live port on the same address refuses it (a
    wildcard fails the probe);
  - whether the profile for `127.0.0.1` on the same port reaches it, which shows
    whether the filter scopes by address (the `127.0.0.1` row reads `self`).

  It asserts a pinned table per platform. Measured on macOS 27.2: `127.0.0.1` and `::1`
  are scoped-allowed with the port control passing; `127.0.0.2` and `127.255.255.254`
  are unavailable, since lo0 carries only `127.0.0.1`. Neither platform's filter scopes
  by address, so the broker's code alone holds the address. Widening the delivered set
  (`broker::DELIVERED_TARGETS`, still `127.0.0.1`) is a one-commit gate flip once a row
  passes on every delivering platform.

  New tasks: `task runtime:broker-macos` runs the probe and every broker suite with
  `LEYLINE_REQUIRE_SANDBOX=1`, locally and in a new `macos-latest` job in `ci.yml`;
  the job and the probe record the macOS version the table was observed on.
  `task runtime:broker-probe` runs the probe on Linux on the host network and again in
  a network namespace with IPv6 disabled, where the run must pass one test and record
  `::1` unavailable; it is a step in the ubuntu job and records the Landlock ABI.

- **`leyline daemon --lifeline-fd N`: the daemon shuts down when its launcher dies** (bead `ley-line-open-f6b525`).
  A launcher that runs the daemon in its own process group (mache) had no way
  to stop it after a `SIGKILL`. With the flag, the launcher keeps the only write
  end of a pipe and passes the read end as descriptor N; when the launcher is
  gone, the daemon runs the same graceful shutdown as SIGTERM (unmount, final
  publish, socket cleanup). It works on macOS, which has no parent-death signal.
  A descriptor that is not open for reading, or is not a pipe or socket, and a
  value that is not a descriptor number, refuse startup by name. Without the
  flag nothing changes. With the flag, standard output and error are relayed
  through pipes the daemon reads, which forward to the originals and discard
  once their reader is gone, so no thread's write can fail with EPIPE and
  panic when a launcher that read them (mache) dies first. Embedders set `DaemonOptions::lifeline_fd`. ADR-0049
  lists the flag as a launch action (CLI-only), not a configuration key.

### Changed

- **schema-bridge's generated header names the plugin, not a consumer's task.** Zod and Go output used to say "Regenerate with `task cluster:zod`" (or `cluster:go`), a cloister task left over from before the crate moved into LLO. The header now names the plugin binary, `capnpc-schema-bridge-zod` or `capnpc-schema-bridge-go`. Consumers that commit generated files and check them for drift will see this one header line change on their next regenerate (`ley-line-open-016403`).

- **Work lands on `integration` through `task land:integration`, gated on the local `task ci` receipt, and pull requests into `integration` no longer run `ci.yml` or `leyline-schema-go.yml`** (bead `ley-line-open-3a6beb`).
  `tools/land_integration.sh` refuses, each by name, a working tree that differs from HEAD (`dirty-tree`), a branch that does not contain `origin/integration` (`integration-not-in-head`) and a tree with no `task ci` receipt for the current toolchain (`no-receipt`); otherwise it fast-forwards `integration`, never forced. `task ci:land-integration:fixture-test`, run by `task ci`, proves each refusal and the fast-forward. `task ci` now also runs the Go schema module's regen diff and full `go test ./...` (`schema:go:regen-check`, `schema:go:test`, with `deps:capnpc-go` installing the pinned generator), which before ran only in `leyline-schema-go.yml`. The pre-push receipt gate (`tools/pre_push_ci.sh` and its pre-commit hook) is removed: it never ran under the repository's rsry hooks path, so it guarded nothing. `ci.yml` and `leyline-schema-go.yml` run on pull requests into `main` only; their push triggers are unchanged. `ci.yml` gains `workflow_dispatch`: the receipt covers only the platform `task ci` ran on, so a change with platform-specific code asks the runner for Linux evidence on its branch before landing (`gh workflow run ci.yml --ref <branch>`). The receipt is checked against the tree of the exact commit pushed (`tools/ci_attestation.sh check-tree <tree>`), not the worktree, so a write to the worktree during a landing cannot change what lands; the receipt's toolchain contract (now `leyline-task-ci-receipt-v2`) adds `go version`, since `task ci` runs Go. Mutation testing is not gated: landing opens no pull request and `task rs:mutants:pr` writes no receipt, so it is the author's run before landing until per-task receipts exist (`rosary-3a84a9`). Files git ignores are outside the receipt. `task ci` on Linux, `runtime:broker-probe`, `deps:fresh-resolve-check` and `runtime:broker-macos` now first run on the `integration` push, after landing, unless the branch dispatches `ci.yml` first; AGENTS.md lists them. The gate is client-side: `integration` has no required checks.

- **A proposal whose edit only touches the other writer's now conflicts: edits on adjacent lines are refused `stale`, where they used to merge** (bead `ley-line-open-ed4736`, ADR-0045 T5 amendment of 2026-11-22). The merge driver moved from `gix-merge` 0.17 to 0.24, which takes git's rule: two hunks that touch (one side changes a line and the other inserts right before or after it, or both insert at one line) form one region, and a region both sides changed differently is a conflict. Before, the change-plus-adjacent-insertion case merged cleanly. The wire shape is unchanged: the refusal is the existing `stale` with the path's `moved` entry carrying `conflicts`, and every conflict now names at least one base line range (the change plus insertion case names the changed line). Edits with an unchanged line between them still merge. A writer that hits the new refusal reads the current bytes and proposes again. The same rule decides a storefs FLUSH or FSYNC (`ESTALE`) and a host-mount save (`NFS3ERR_STALE`). A false conflict costs one retry, where a false clean merge would land an interleaving neither side wrote; construct-level merge is the intended successor (bead `ley-line-open-067487`).

### Fixed

- **`leyline-runtime` compiles on a downstream consumer's fresh dependency resolve.** The registry client built ureq's `NextTimeout` as a struct literal naming every field. A consumer whose resolve picked ureq 3.5 (which added `per_read` and `per_write`) failed with E0063, although LLO's own lock (ureq 3.3) built. The client now uses struct update, and CI builds `leyline-runtime` against the newest semver-compatible dependencies after `task ci` (`task deps:fresh-resolve-check`, `ley-line-open-d4ba4b`).

- **The Taskfile's pinned sccache runs its own server on port 4231, not the default 4226** (bead `ley-line-open-da5d77`).
  A different-version sccache server left on the default port by another build (for example a Homebrew 0.19 server) answers the pinned 0.15 client in a protocol it cannot read, so every Rust build task failed with `error reading compile response from server`. Tasks now set `SCCACHE_SERVER_PORT` to 4231 when the pinned binary is the wrapper, keep 4226 when a system sccache is, and leave a port set by hand alone.

- **The daemon writes its arena only at an absolute path it registered.** Every publish writes the arena at the path the controller records. A controller with no arena registered recorded an empty path, so a growing publish built `.grow` in the daemon's working directory, which was the caller's source tree. A relative record resolved the same way. `write_grown_arena` now refuses an empty or relative path (`GrowRefused::PathNotAbsolute`), and `snapshot_to_arena` refuses one by name before writing anything. `setup_arena` records the canonical arena path and refuses a controller registered to a relative path or to a different arena (`ley-line-open-f68a3a`).

- **A daemon whose state directory was removed now shuts down at once instead of after 30 s.** The final publish checked out a reader connection, the pool tried to reopen the vanished `live.db`, and r2d2 blocked for its default 30 s `connection_timeout`. Shutdown now skips the final publish with `warn: final snapshot skipped: the live db … no longer exists`, and otherwise bounds its reader checkout to 2 s (`ley-line-open-f69da0`).

- **`leyline daemon --lifeline-fd`: a teardown write cannot meet a dead launcher's pipe** (bead `ley-line-open-f6b525`).
  When the launcher's lifeline has ended, the daemon's output relay now
  finishes onto `/dev/null` whether or not a write had already found the
  launcher's reader gone. Before, a reader that died with nothing written
  through the relay since (or a forward still in flight) left `finish` handing
  the dead pipe back, and a later teardown write failed with EPIPE, turning
  exit 0 into 101. On any stop, a descriptor also finishes onto `/dev/null`
  when a forward already found its reader gone or when the original reports
  its reader hung up (POLLHUP on macOS, POLLERR on Linux), so a SIGTERM whose
  launcher also died is covered. Otherwise the original goes back to a
  reader that is still there. A reader that dies after `finish` checks is not
  seen. `/dev/null` is opened when the relay is installed, so finishing has
  no failure path that falls back to the original.

## [0.30.0] — 2026-11-13

**An execution-boundary release: every image re-imports (rootfs manifest
v2), and writing grants are reissued with a `writeScope`.** Arenas do not
re-parse: the projection stays `projection-v13`. `SCHEMA_VERSION` is 0.30.0,
because `execution/v1` gained `WorkspaceGrant.writeScope`, the `RunGrant`
connection fields and the `RunReceipt` connection fields.

Upgrade steps:
- **Re-import images.** `leyline rootfs import-oci` writes rootfs manifest
  v2 (directories with modes, symbolic links kept by default), so every
  image's rootfs digest changes; v1 manifests stay readable. Cloister
  adopts it under `cloister-b74da4`.
- **Reissue writing grants.** A grant with `mutate` or `commit` must name a
  `writeScope`; `["/"]` keeps the old meaning. Issue a narrower one only to
  a daemon that advertises `cloister/execution/v1/workspace-write-scope`.
- **Embedders of `leyline-runtime`.** `Backend::start` takes the
  `ServedWorkspaces` the service opened, a worker request must carry the
  `confinementDigest` key, and `OciImportError` and `CasVolumeError` gain
  variants.

For microVM users:
- **Fail closed before the workload:** the worker checks the confinement it will
  apply against the grant before anything runs; a run the guest init
  refuses, or a guest that records no exit status, ends `Failed` with exit
  status 125 instead of `Succeeded` (libkrun patches `0015`, `0016`); init
  mounts only over a real directory (`0014`).
- **Argv and environment byte for byte:** they reach the guest in an exec
  config file, not the kernel command line (`0013`), so `--`, quotes and
  control characters survive.
- **Cancellation:** a cancelled run is never recorded as a success, and a
  run has one terminal event.
- **Images:** Nix `dockerTools` images import, a case-sensitive CAS volume
  also holds each run's rootfs, and a registry pull refuses a non-public
  token realm or redirect.

Also: the connection broker's input document (`cloister/connections/v1`)
and its `RunGrant` fields, with no broker serving them yet (ADR-0046 Slice 1
continues in v0.31.0); the deployment configuration specification
(`config.leyline/v1`, ADR-0049) and its library resolver, with the daemons
adopting it in a following release; `tar` 0.4.46 and rustix 1.1.6 for
published advisories.

### Security

- **A worker compares the confinement it will apply with the grant before the workload starts** (bead `ley-line-open-7a3109`). Both tiers used to compare only in the supervisor, on the readiness event, which the worker writes immediately before `krun_start_enter` or the child's spawn, so a drifting run was refused after it had started.
  - **Before anything runs.** The new `committed_confinement` (one function for both tiers) compiles the policy, digests its canonical bytes and compares them with the request's `confinement_digest` before the rootfs is read, the sandbox applied, the VM built or the child spawned. A mismatch is `identity-policy-mismatch`, "confinement drift", naming both digests. The supervisor's comparison stays as a second check.
  - **The applied policy is parsed from the digested bytes.** `ConfinementManifest::commit` returns a `CommittedConfinement` holding the canonical bytes, their digest and the policy parsed back from them. Both tiers compile their capabilities, port map, vsock mappings and loopback channels from it.
  - **Breaking (embedders).** `apply_manifest` and `capabilities_from_manifest` take a `&CommittedConfinement`. `confinement::apply` and `ConfinementManifest::assert_matches` are removed; use `committed_confinement` or `ConfinementManifest::commit`. A worker request must carry the `confinementDigest` key: "no commitment" is the explicit empty string, and a request omitting the key is refused.
  - **The carried document is carried, never chosen.** The service refuses a resolver that changes `confinement_manifest`, as it already did for the digest. A request carrying a document but no digest is refused. A request carrying neither (a direct `Backend::start` embedder) still runs the deployment policy, attested with nothing to compare.
  - ADR-0035 gains the composition rule: one document, LLO's deployment policy plus the grant-originated dimensions, digested whole and held to equality with the grant.

- **A microVM run the guest init refuses now ends as a failure, never a success** (bead `ley-line-open-7164ec`). Before the workload started, init bailed out with `exit()`: PID 1 exiting panicked the guest kernel and libkrun reported exit status 0, so a run init refused (a `/tmp` that is not a directory, a mount target that is a link, a missing exec config, a channel list it could not set up) was recorded as `Succeeded` with an empty console. Init (new LLO libkrun patch `0015`) now prints the reason on the console ports the host reads, reports exit status 125 and ends the VM, so the run ends `Failed` with the status in its detail and the reason in its `GuestOutput`. A refusal made before `/sys` and `/dev` are mounted (a link at `/dev`) reaches the host as exit status 125 without its text. And when the guest stops without recording any status (init died, the kernel panicked, a workload run as PID 1 exited), libkrun (new patch `0016`) exits 125 and says so on its stderr instead of reporting the guest's restart as exit 0. A workload that exits 125 itself looks the same on the host; the reason text is the guest's own output and authenticates nothing.

- **`tar` 0.4.46: OCI layer PAX header desynchronization fixed (GHSA-3pv8-6f4r-ffg2).** `tar` 0.4.45 applied a PAX `x` header to the next header entry, such as a GNU longname, rather than to the next file entry. A crafted layer could use that to desynchronize member boundaries, so `leyline rootfs import-oci` could import a rootfs that differs from what another tar reader sees in the same image. The lockfile now pins `tar` 0.4.46 (`ley-line-open-184dbd`).

- **A microVM guest's init mounts only over a real directory** (bead `ley-line-open-2594af`, defence in depth for `ley-line-open-10b516`). mount(2) follows a link, so a rootfs holding `work -> bin` with a workspace attached at /work had the workspace mounted over /bin, covering the executable the run verified; a link at `dev`, `proc` or `sys` did the same with init's own mounts. Init (new LLO libkrun patch `0014`) now examines /dev, /proc, /sys and every virtio-fs share target without following links, component by component, and refuses anything but a real directory by name ("/work is not a directory, refusing to mount over it"), stopping the guest before the workload runs; a path with a `.` or `..` component is refused too. A rootfs manifest v1 cannot carry a link, so today such a root is only hand-built; the reader's refusal of a link or file at a reserved top-level name lands with manifest v2 (`ley-line-open-4f08ea`), and this is the backstop behind it.

- **A rootfs digest now names one guest tree: the per-run copy holds exactly the directories the manifest implies, each at `0755`** (bead `ley-line-open-38ff59`). Rootfs manifest v1 authenticates files only, yet `materialize_ephemeral_rootfs` copied every directory of the CAS entry with its mode into the guest, so anyone able to write the CAS root could widen a directory (world-writable, setgid, sticky) or plant one and the digest still resolved. The per-run copy is now built from the manifest: the listed files and their parent directories, every directory (the root included) at `0755`, nothing else; a file in a directory the manifest does not imply is refused as undeclared, and `verify_ephemeral_rootfs`, run again before VM entry, refuses a copy whose directories are not exactly that set at `0755`. `DirectoryRootfsResolver` still accepts any directories in a CAS entry, since v1 does not name them. A guest no longer sees an empty directory a hand-built CAS entry carried: an empty `tmp/`, for one, or a git directory's empty `refs/heads` after `git gc`, without which git refuses the directory as a repository (put a file in such a directory, as the guest harness now puts a `.keep`; rootfs manifest v2, bead `ley-line-open-4f08ea`, carries empty directories). The guest init's own mounts (`/dev`, `/proc`, `/sys`, `/tmp`) are unaffected.

- **A registry pull no longer follows a token realm or redirect to a loopback, private or link-local address, and a header trickle is cut at a deadline** (bead `ley-line-open-b1c18d`). A registry chooses its token realm and its redirects, so it could steer `leyline rootfs import-oci --from-registry` into GETs to the host's own or its network's HTTPS services. A connection to any endpoint other than the registry the reference names, or the loopback authority `--insecure-plain-http-registry` names, must now resolve to public addresses only: loopback, RFC 1918 and unique-local, link-local, CGNAT, unspecified, multicast, documentation, benchmarking and reserved ranges (and an IPv4-mapped or NAT64 form of one) are refused before a socket is opened, on the addresses the connection would use, so a name that resolves to one is refused like a literal. The registry itself may be on a private network, but one that has resolved to public addresses may not resolve to a non-public one on a later request of the same pull. The new `OciImportError::NonPublicDestination { url, address }` names the address; an exhaustive `match` on `OciImportError` must add it. Every request's headers, connecting and the TLS handshake included, now end at `2 × connect_timeout + response_timeout`, enforced on every read and write of the connection: ureq waits up to a second per read once its own phase deadline has passed, so a server sending a header byte at a time was bounded only by the 64 KiB header limit.

- **rustix is 1.1.6, past RUSTSEC-2026-0486** (bead `ley-line-open-d68536`): rustix 1.1.4's xattr functions marked unwritten bytes as initialized when given a zero-length buffer.

### Breaking

- **The execution service opens a run's workspace shares and hands them to the backend** (bead `ley-line-open-1022a8`). The libkrun backend used to open the share itself, and the service then compared the shares the backend reported with the grant, after the worker had started.
  - **`Backend::start(request, workspaces: ServedWorkspaces)`.** The service opens each granted workspace before it calls the backend. Only the service can construct a non-empty `ServedWorkspaces`, and only for a run started through `start_authorized`. `ServedWorkspaces::none()` is public: it is what a direct `Backend::start` embedder passes.
  - **`BackendRun.attached` replaces `BackendRun.channels`.** A backend names a share for the receipt only by taking one (`ServedWorkspace::attach` returns the `AttachedWorkspace` proof), so it cannot claim a share the grant never named.
  - **`ExecutionService::with_workspace_shares` replaces `KrunWorkerBackend::with_workspace_shares`.**
  - **Refused earlier.** A service with no share provider, or a store that does not hold the granted graph root, refuses the start before the backend is called. A request that names workspaces without a verified grant (`ExecutionService::start`, or `Backend::start` with no shares) is refused `workspaceUnserved`.
  - **`Backend::workspace_capacity()`** (default 0) says how many workspaces a backend serves one run. The service asks before it opens any share, so a tier that serves none is refused with nothing opened. A backend that serves workspaces must override it; libkrun answers 1.
  - **One assertion remains.** Each share a backend took must have been opened for this run under this run's whole grant (name, graph root, operations, write scope), and must still be held when `start` returns. A backend that dropped, let go of, or swapped a share is cancelled and refused. No first-party tier can reach it. The proof shows the backend took the run's own shares and something is serving them; wiring the worker's descriptor to the share stays each backend's contract with its worker.

- **A workspace grant names where the run may write** (bead `ley-line-open-483134`). `execution/v1` `WorkspaceGrant` gains `writeScope @4 :List(Text)`: exact file paths and `/`-terminated directory trees, relative to the workspace root, or the single entry `/` for the whole workspace. Before, a grant with `mutate` or `commit` could write anywhere in its workspace.
  - **A writing grant must name a scope.** Authorization refuses, as `invalidSpec` naming the workspace, a grant that permits `mutate` or `commit` with an empty `writeScope`, and a grant that names a scope while permitting neither. A grant issued before this field existed is refused; reissue it with `writeScope: ["/"]` to keep its old meaning. The field is additive on the wire, so an older reader ignores it.
  - **A daemon advertises that it enforces the scope.** `llo_execution_capabilities` lists `cloister/execution/v1/workspace-write-scope` at version `1`. A daemon that predates the field ignores it and lets `mutate` write anywhere, so an issuer MUST find that entry before it issues a grant narrower than `/`.
  - **"No scope" has one encoding.** The field is left unset; an explicit empty list is refused, because it signs different bytes than an unset field. `test-vectors/run-grant-signing.json` is a new known-answer vector for a grant's signing bytes and signature, and pins that pair.
  - **Entries are literal.** No leading `/`, no empty, `.` or `..` component, no NUL, and no entry twice.
  - **Enforced by the share.** The store-backed share maps the scope to `source_write::Grant::Scoped`. A write, create, rename or delete outside it is the typed `outside_grant` refusal, `EACCES` in the guest, and lands nothing. A rename needs both names inside the scope. A directory above the scope can be created on the way to a granted path and can never be removed or moved. Reads are unchanged: `read` or `list` shows the whole tree at `graphRoot`.
  - **Derived paths stay in scratch.** The scope bounds authored paths. A path the ignore rules match (`target/`, derived temp names) is never a proposal, so a run with any write scope may write it and none of it reaches the store.
  - `leyline_storefs::scope_for` takes the `WorkspaceGrant`, not its operations. `leyline_runtime::WorkspaceGrant` gains `write_scope`.

- **Rootfs manifest v2 authenticates directories with their modes and symbolic links, and `leyline rootfs import-oci` writes it: every image's rootfs digest changes** (beads `ley-line-open-4f08ea`, `ley-line-open-faba8f`; closes `ley-line-open-18a7a2`). The rootfs digest stays BLAKE3 over `rootfs.manifest.json`'s exact bytes, and those bytes are now `{"version":2,"entries":[…]}`: every directory with its mode, every regular file with its mode and content, and every symbolic link with its target bytes, in component-wise path order, each entry's parent a listed directory.
  - **Canonical bytes only.** A v2 manifest whose bytes are not the ones its content serializes to is refused, so one tree has one digest (`faba8f`).
  - **v1 stays readable.** It is read in any key order or whitespace and keeps its rules: files only, directories implied at `0755`, no links. One narrowing: a path must be relative and `/`-separated without empty, `.` or `..` components, so `a//b`, `a/./b` and `a/` are now refused; no LLO producer wrote them. A reader that does not know a version refuses it.
  - **One escaping.** Strings are escaped one way: `\"`, `\\`, `\b \f \n \r \t`, other characters below U+0020 as lowercase `\u00xx`, everything else raw. The shared vector's `escapes-v2` case pins it.
  - **Mount points.** Only a directory may be at the top-level `dev`, `proc`, `sys`, `tmp` or `work`. This is refused at import and by every v2 reader, because the guest init's `mount(2)` follows a link, so `work -> usr/bin` would put the workspace over the image's executables.
  - **CAS directory modes.** The shared CAS entry holds each directory with group and other write and the sticky bit cleared (`cas_directory_mode`). Each run's copy has the declared mode.
  - **Native argv0.** The native tier runs the manifest-resolved executable with the guest path of what the request named as `argv[0]`, as the microVM does.
  - **Links are kept.** `--symlinks preserve` is the new default. A link's target is never followed at import or on resolve, and each run's copy recreates it, so `open("/etc/mtab")` reaches the guest kernel's `/proc/mounts` instead of failing `ENOENT`, and nothing is dropped as a kernel-mount or dangling link. `refuse` and `resolve` remain.
  - **Directory modes.** Directories keep their modes, setuid and setgid cleared and owner `rwx` always set, and empty directories are kept.
  - **What is refused.** A link or a regular file at a mount point (`dev`, `proc`, `sys`, `tmp`, now `work` too) is refused by name. `/.leyline-exec.json`, which the runtime writes into each run's copy, is reserved: an image holding it at its root is refused as the new `OciImportError::ReservedPath`, and a manifest of either version listing it is refused (`rootfs_manifest::RUN_EXEC_SPEC`). An exhaustive `match` on `OciImportError` must add the new variant.
  - **The executable.** A run's executable is resolved through the manifest's own links as the guest's kernel resolves it (`bin/sh` through `bin -> usr/bin`), never through a host link. The native tier runs the resolved file.
  - **The import JSON** gains `directories` and `symlinks` counts.
  - **New known answers, links kept.**
    - The checked-in fixture: `0848a87a…`.
    - The first-party acceptance images: `llo` `6b217ac0…`, `mache` `644574cf…`, `rosary` `bc4f1fca…`, `hello-world` `6fbd5b6c…`.
    - `dolthub/dolt-sql-server` arm64: `11cf2e25…`. Its 14 dangling links, which `resolve` dropped, are kept.
    - Each is recorded in full in `tests/oci_rootfs.rs` and `tests/oci_registry_pull.rs`. An importer at an earlier version minted different digests for the same images.
  - **Shared vectors.** `execution/v1/test-vectors/rootfs-manifest.json` pins the v2 bytes and digest beside v1's.
  - **Cloister** adopts it under `cloister-b74da4`.

### Added

- **`leyline_runtime::artifacts::oci::Platform` exposes the rule `import-oci` selects a platform with** (bead `ley-line-open-370b41`), so a consumer such as Cloister can pick the lock row this host boots without mirroring the rule.
  - `Platform: FromStr` parses `os/architecture[/variant]` and refuses anything else by name.
  - `Platform::admits(&Platform)` decides whether this platform runs an image for the candidate platform:
    - `os` and `architecture` must match, by OCI's names (`amd64`, never `x86_64`);
    - a platform without a variant admits any variant;
    - `arm64` without a variant is `arm64/v8`;
    - an empty variant is no variant.
  - `Platform::select(&[candidates])` returns the index of the one platform string this platform runs. It refuses none or several as the new `PlatformError::{NoMatch, Ambiguous}`, naming the candidates, and refuses a malformed string as `PlatformError::Malformed`.
  - `PlatformError` is `#[non_exhaustive]`. `Ambiguous` advises naming a variant only to a platform that names none.
  - An empty `variant` is now no variant everywhere: `with_variant("")`, `Display`, and the import's selection and config check.
  - As a result, an index with an `arm64` entry whose variant is `""` beside an `arm64/v8` entry is now refused as `AmbiguousPlatform` under a `--platform`-style `arm64/v8` request, as `arm64` beside `arm64/v8` already was. A config whose variant is `""` is now admitted for `arm64/v8`. `import-oci` requests no variant, so its outcomes are unchanged.

- **`RunGrant` can carry a run's connections: `connectionsDigest @16`,
  `connectionsDocument @17` and the `credentialBrokerRefs` marker
  `cloister/connections/v1`** (bead `ley-line-open-521deb`, ADR-0046 Slice 1 S3).
  Authorization accepts the three only together. It recomputes the BLAKE3-256 digest
  from the document and refuses a document that is not byte-equal to its canonical
  form. Any other combination, or a present but empty field, is `invalidGrant`
  naming what is missing. `credentialBrokerRefs` now means "the broker integrations
  the run requires"; any entry but exactly the marker keeps the refusal every daemon
  has returned since execution/v1 shipped. Daemons that predate the fields refuse
  such a grant: on its signature when they verify, and on the marker when they do
  not. This daemon has no connection broker yet, so it refuses a grant with
  connections at start with `unsupportedBackend`, before the resolver runs. It does
  not advertise `cloister/execution/v1/connections`; that arrives with the broker
  (`ley-line-open-52b5b3`). `RunReceipt` gains `connectionsDigest @15` and
  `connections @16` (`ConnectionOutcome`). Nothing writes them yet, and a receipt
  from a run without connections is byte-identical to before. New pinned vector:
  `execution/v1/test-vectors/connections-grant.json`, the canonical and signing bytes
  produced by the capnp CLI and matched by `grant_signing_bytes`.

- **Deployment configuration documents, `config.leyline/v1` (ADR-0049)**
  (bead `ley-line-open-52c177`). `rs/ll-core/schema-spec/deployment-config/v1/`
  specifies one versioned document per daemon kind (`DaemonConfig`,
  `ExecutionDaemonConfig`, `SignHelperConfig`): JSON Schemas with every
  default stated, a TOML adapter onto the same data model, canonical
  resolved bytes and their `configDigest` (BLAKE3-256; a fingerprint of one
  resolved configuration, never an authority), secrets by `{"file": …}`
  reference only (`keychain` and `vault` reserved), and the published list
  of removed environment variables (`leyline-removed-variables.json`).
  Vectors pin every accept case's bytes and digest and every refusal's field
  and reason; an independent standard-library Python reference reaches the
  same bytes. `leyline_schema_spec::deployment_config` is the parser,
  resolver and file rules (no-follow `openat` walk of the realpath'd parent);
  `leyline_runtime::deployment::resolve_execution_deployment` maps an
  execution document into the exact `NativeWorkerConfig` or
  `KrunWorkerConfig` the execution daemon builds, for embedders such as
  Cloister's host runtime, and `check_removed_environment` gives them the
  binaries' removed-variable refusal. The daemons adopt the documents in a
  following change.

- **`cloister/connections/v1`, the connection broker's input document** (bead
  `ley-line-open-e9d940`, ADR-0046 Slice 1 S2). New spec directory
  `rs/ll-core/schema-spec/connections/v1/`: README, JSON Schema, canonical form,
  `connectionsDigest` (BLAKE3-256 over the canonical bytes) pinned for a one- and a
  three-connection document, 12 accepted cases and 87 refusals, each refusal pinned by
  connection, field and reason code. `leyline_schema_spec::connections` is the
  normative implementation that issuers and runners share instead of reimplementing it:
  `ConnectionsDocument::new` builds a document, `canonical_bytes` and `digest_hex`
  write and digest it, and `parse` reads it. `leyline-schema-spec` now depends on
  `blake3`. An independent Python reference (standard library only, with its own reader
  and BLAKE3) must reach every pinned digest and refusal under
  `cargo test -p leyline-schema-spec`. Slice 1 accepts only `art.tcp` from a UNIX
  endpoint to a loopback IP literal. Credentials, TLS, names and every other D2 member
  are refused by name. Nothing reads the document yet: authorization and the broker
  arrive with `ley-line-open-521deb` and `ley-line-open-52b5b3`.

### Changed

- **The real-`hdiutil` CAS volume tests now run in a recorded gate** (beads `ley-line-open-1665c9` and `ley-line-open-168a65`). `task runtime:test:cas-volume` (macOS) runs `tests/cas_volume.rs` and the CLI's `execution_cas_volume` test with `LEYLINE_CAS_VOLUME_TESTS=1`. `task runtime:test` runs it whenever `LEYLINE_REQUIRE_HYPERVISOR=1` is set, which `task release:hypervisor:record` sets, so the release receipt covers creating, attaching and re-attaching a real volume as well as the fakes. The tests now assert the `nodev` and `nosuid` mount flags. They also pin macOS 27's `hdiutil` deprecation warnings. LLO keeps `hdiutil`, because `diskutil image create blank` cannot make a case-sensitive APFS volume, and the pinning test fails when a warning changes or when `diskutil image` gains that ability.

- **The documentation matches the v0.29.0 code** (bead `ley-line-open-538c5a`).
  `docs/ROADMAP.md` records what shipped in v0.28.0 and v0.29.0, and its
  "Now" is the follow-up gap queue (`ley-line-open-1262af`) and the next
  mache item (`ley-line-open-69305e`). `docs/ARCHITECTURE.md` gains the
  daemon lock (`<stem>.daemon-lock`), the read-only `query` module list, the
  `rootfs` and `--cas-volume` entry points and the microVM worker release
  asset; its ADR table says twelve libkrun patches and that ADR-0046 Q7 is
  implemented. `docs/TECHNICAL_OVERVIEW.md` no longer describes a public
  arena generation and names the execution boundary, the head digest and the
  rootfs digest. `docs/TABLE_CONTRACT.md` states the `node_edge` rule for
  comments as the code has it (the comment's parent writes none; a leaf row
  is shared by kind and text), names `_meta.projection_schema_version`, and
  corrects the `content_chunks` key, the `_checkout_index` columns and the
  Cap'n Proto fixture row. `GETTING-STARTED.md` no longer calls the release
  binary statically linked, names the `find_defs` op, and says which crates
  crates.io holds (0.14.0 of six). `rs/third_party/README.md` gives the
  guest init's size with all twelve patches (89,160 bytes, zig 0.15.2,
  aarch64). The `leyline-cli`, `leyline-cli-lib`, `leyline-schema`,
  `leyline-core` and `leyline-ts` READMEs describe the current subcommands,
  `projection-v13` and extraction epoch 7. `AGENTS.md` lists `task audit`
  and the quiet-host rule for `task release:hypervisor:record`. ADR-0044,
  ADR-0046 and ADR-0047 carry their current status. One specification text
  fix: `confinement.schema.json` cited §9 condition 5 for the `bind`
  refusal, and the README's condition is 6; a consumer that vendors the
  schema file byte for byte re-syncs it. Two code comments are corrected
  (`leyline-schema` `FILE_KEYED_TABLES`, `daemon::mcp`); no behavior moves.

### Fixed

- **CAS volume provisioning bounds each `hdiutil` run, cleans up after a crashed provider, and uses only its own image** (bead `ley-line-open-167b29`). Each `hdiutil` run is killed, with whatever it started, after `DEFAULT_TOOL_TIMEOUT` (120 s, `Hdiutil::with_timeout` to change it) and fails as the new `CasVolumeError::Timeout`, instead of hanging provision while it holds the volume's lock. A `partial-<pid>.sparsebundle` left by a provider that crashed between create and rename is removed once that process is gone. A filesystem mounted at `<state>/cas-volume/mnt` is used only when `hdiutil info -plist` names `cas.sparsebundle` as its image, and is otherwise refused as the new `CasVolumeError::ForeignVolume`; one not mounted `nodev` and `nosuid` is refused too. Provisioning and `detach` take a file lock (`<state>/cas-volume/provision.lock`), so two processes take turns, and a volume detached while it is being provisioned is refused, not replaced by a directory on the host's own disk. `DiskImages` gains `attached_image` (its default refuses) and `mount_flags`. An exhaustive `match` on `CasVolumeError` must add the two new variants.

- **`leyline rootfs import-oci` refuses an image with a regular file where the guest init mounts a kernel filesystem** (bead `ley-line-open-2aa5d3`). A regular file at `dev`, `proc`, `sys` or `tmp`, or under `--symlinks resolve` a link there that resolves to a regular file, imported cleanly before this change. The guest then stopped at boot, because `mount(2)` cannot mount over a file. The import now refuses it by name as the new `OciImportError::KernelMountPointNotDirectory { path }`; an exhaustive `match` on `OciImportError` must add it. A device or FIFO at a mount point was already refused.

- **A microVM guest receives its request's argv and environment byte for byte** (beads `ley-line-open-7410ec`, `ley-line-open-d4b07f`, `ley-line-open-f7f862`). libkrun handed both to the guest on the kernel command line, which the kernel and the guest init re-parse. The workload's environment is the request's plus what the guest init already sets (`HOME`, `TERM` and its `KRUN_` settings), as before.
  - **What broke.** An argument `--` cut the argv there, so an image entrypoint like `tini -- docker-entrypoint.sh` ran with no program. A double quote was consumed or ended its argument (`sh -c 'x="ab"; exit 93'` exited 2). A word inside an environment value, such as `x tsi_hijack y`, could be read as an init token.
  - **The fix.** The worker writes the workload's argv and environment as JSON to `/.leyline-exec.json` in the run's own root. It writes the file after the root's last verification and before the VM exists, exclusively and never through a link. The guest init execs exactly that (new LLO libkrun patch `0013`, `KRUN_CONFIG_ARGV=1`), removes the file, and unsets its own `KRUN_CONFIG` and `KRUN_CONFIG_ARGV` before the workload runs. The kernel command line keeps only worker-chosen tokens.
  - **Only the file's own keys configure anything.** Init reads the file with a strict reader: one object, only `Cmd` and `Env`, each an array of strings. libkrun's general config reader matches its key names against every token without regard to case, so an argument such as `uid`, `GID` or `Entrypoint` would have set the guest's uid or prepended to the argv; with the strict reader those are the workload's data. Any other shape stops the guest rather than run something else.
  - **Every byte arrives.** `"`, `\`, `'`, newlines, tabs, every control character U+0001 to U+001F, `--` and multi-byte UTF-8 arrive byte for byte. Init reads the file until all of it is in.
  - **A reserved path.** `/.leyline-exec.json` is the worker's: a rootfs that holds it is refused (`invalidSpec`) when a microVM run is prepared. A failure to write it for any other reason is the host's (`backendFailed`).
  - **Admission.** An environment key may now be any name an environment can hold (lowercase and dots included). What is still refused by name: a key that is empty or holds `=`, a NUL, any `KRUN_` key (the init's own settings), more than 16,000 strings, a string of 128 KiB or more, or more than 1 MiB in all. The executable still rides the command line, so it stays printable ASCII with no space or quote.
  - The native tier execs argv directly and is unchanged.

- **`leyline execution-daemon --cas-volume` copies each run's rootfs onto the case-sensitive volume, so an image with names differing only by case starts** (bead `ley-line-open-741388`). The CAS root was case-sensitive, but each run's ephemeral rootfs was copied beneath `--run-root` on the host's default APFS, so a Debian image (`usr/share/perl/Pod/` beside `pod/`) imported and then failed at start with "create ephemeral rootfs directory: File exists (os error 17)". With `--cas-volume`, `--run-root` is now optional and defaults to the volume's own run root (`<state>/cas-volume/mnt/runs` on macOS, `<state>/runs` on Linux), which provisioning creates. A `--run-root` given beside a volume must be case-sensitive. One off the volume is refused when the daemon starts, naming the run root and the CAS root; one on the volume's mountpoint, as Cloister passes, is checked by every provision once the volume is attached. One with a `..` component, or inside or holding the CAS root, is refused outright. On the volume, runs share the sparsebundle's size cap with the CAS. Both the native and the microVM tier use it. `--run-root` stays required with `--cas-root`. `CasVolumeError` gains `RunRootCaseInsensitive`, and `CasVolume` gains `with_run_root`, `run_root` and `check_run_root`; an exhaustive `match` on `CasVolumeError` must add the new variant.

- **A cancelled run is never recorded as a success, and a run has one terminal event** (bead `ley-line-open-9c6a8f`). A worker's supervisor returned the same result for a cancel as for a worker that exited 0, so both the libkrun and native backends published `Succeeded` for a cancelled run until the cancel removed it. A status read racing the cancel could record that `Succeeded`, and the cancel then appended `Cancelled` after it: two terminal events, the second overwriting a state a reader had already seen. The supervisor now reports a cancel as its own outcome and publishes no completion for it. `ExecutionService::cancel` re-checks the run's state under its lock and returns a terminal state a concurrent read already projected instead of appending `Cancelled` after it.
  - **Cancel replies.** Cancelling a run that finished while the cancel was in flight (after its first refresh, before the backend saw it) now returns the run's terminal record instead of the error "backend no longer owns the active run", and cancelling a run already cleaned up returns its `cleaned` record without asking the backend. The execution/v1 README now states the lifecycle rule: at most one terminal event, and `CancelOutput.state` is the state after the request (`cancelled`, or the run's own `succeeded`, `failed` or `cleaned`), each a successful reply.

- **Both tiers refuse the same unrepresentable environment, by name, before a worker exists** (bead `ley-line-open-9d75c9`). A `publicEnvironment` key that is empty or holds `=` or NUL, or a value that holds NUL, is refused (`invalidSpec`) by `ExecutionRequest::validate`, so the service, both backends and the plan compiler share one rule. The native tier used to format `KEY=VALUE` and let the platform split at the first `=`, so `{"A=B": "1"}` ran there as `A="B=1"` and an empty key ran too, while the microVM tier refused both. The microVM tier keeps its own refusals on top: `KRUN_` keys, the size bounds, an argument holding NUL, and the executable's character rule (an argument holding NUL is not yet refused before spawn on the native tier, bead `ley-line-open-73b3de`). The rule is stated in the execution/v1 README, "Public environment".
  - **Refusal order.** The check runs early, so a request that also fails a later check now gets `invalidSpec` for its environment: before the `allowedEgress` refusal (`unsupportedBackend`), and on the microVM tier before backend availability. On the microVM tier the refusal now comes from `start` itself, before any run record or worker, instead of from the worker after spawn.

- **`leyline rootfs import-oci` imports layers whose entry names are absolute, as every Nix `dockerTools` image's are** (bead `ley-line-open-cffbb5`). A store-path layer names its entries `/nix/store/...`, and the import refused the first one ("absolute paths are refused"), so no Nix-built image imported. A leading `/` in an entry name or a hard-link target is now the image root, as containerd and Docker read it: `/nix/store/x` is `nix/store/x`, and an absolute-name layer gives the same rootfs digest as the identical relative-name layer. The traversal rules apply unchanged after that: a `..` component (`/../etc/passwd`, `/a/../../x`) is still refused by name, as are an entry through a link and the root's `rootfs.manifest.json`. Nix images hold links, which rootfs manifest v2 (above) keeps by default.

## [0.29.0] — 2026-11-11

**A breaking projection release: arenas must re-parse (`projection-v13`;
v12 is refused).** Comments now appear in `_ast` as occurrence-only rows.
`node_hash` is unchanged, but nid order is no longer document order;
consumers adopt per mache-1e3d11. A function used as a value records a
`node_refs` row (extraction epoch 7). `SCHEMA_VERSION` is 0.29.0, and
`execution/v1` gains `ProvisionOutput.casRoot` and a structured
`executionError` on daemon replies (both additive).

For microVM users:
- **Case-sensitive CAS volume:** `execution-daemon --cas-volume` provisions
  one on macOS, so Debian-based images import on a stock Mac.
- **Registry import:** `import-oci --from-registry name@sha256:…` pulls by
  digest through the same verifier as `--layout`.
- **Early connections:** a serve channel holds a connection that arrives
  before the workload listens, for up to 10 s.
- **`/tmp`:** every guest has a bounded tmpfs `/tmp`.
- **Guest output:** bounded and typed (`GuestOutput`), reaching in-process
  embedders through `poll_outcome` / `wait_for_outcome`.

Also: one daemon per control block, read-only `query` refuses temp-database
access, and release tooling shares one schema-surface definition.

### Security

- **Read-only `query` refuses a statement that opens the reader's temp
  database** (bead `ley-line-open-3befbc`). SQLite reports no read of a
  table joined by `NATURAL` or `USING`, so `… NATURAL JOIN
  temp.sqlite_master` returned rows, and `pragma_table_info('t', 'temp')`
  opened the temp schema before its pragma was denied; either left the
  pooled reader with a second database. Such a statement is now refused as
  `denied_action` / `read` on `sqlite_temp_master` (or its pragma refusal),
  over the control socket and MCP alike, and the reader pool discards a
  reader whose temp database is open when it returns, so every reader again
  holds `main` alone.

### Breaking

- **Comments are `_ast` occurrences; `projection-v13`** (bead
  `ley-line-open-aa1634`). `leyline parse` skipped every tree-sitter `extra`
  node, so `_ast` held no comment and doc comments were unavailable to
  consumers. Every comment is now an `_ast` occurrence and a leaf `nodes` row
  with its grammar kind (`comment`, `line_comment`, `block_comment`, ...;
  match `raw_kind LIKE '%comment%'`) and span, in source order under the
  node tree-sitter attached it to. Its `content_id` names a leaf
  `node_content` row whose `token` is the comment text. Comments stay out of
  every other node's `node_hash`, so a comment-only edit changes no code
  `node_hash`, and they add no def, ref or import rows. Other extras
  (Python's `line_continuation`) still have no row; Swift's member-separator
  `multiline_comment` and Scala's shebang `comment` are not extras and stay
  folded, as before. A doc comment is the comment run directly above a
  definition; `docs/TABLE_CONTRACT.md` gives the query. **Breaking:** no
  table or column moves, but two consumer invariants do: a comment's `_ast`
  row has no `node_edge` from its parent, and `nid` order is no longer
  document order, because a file's comments take the ordinals after its code
  (code `nid`s are unchanged, and a comment edit moves none of them;
  `nodes.ord` counts comment siblings in source order; injected ids sit past
  the comments). `PROJECTION_SCHEMA_VERSION` moves to `projection-v13`, and a
  `projection-v12` arena is refused at parse open: delete it and reparse
  cold. A consumer written against v12 must refuse v13. `EXTRACTION_EPOCH`
  moves 6 → 7. Both move `parserId`. `merkle-ast-v3` and `storeRoot` are
  unchanged; `Head.rootHash` moves for any file with a comment, because the
  comment's `AstNode` record joins the `.ast.capnp` segment it folds.

### Added

- **The rootfs digest is in ADR-0047's identity inventory, with its
  canonical bytes and a known-answer vector** (bead `ley-line-open-39309e`).
  ADR-0047 §3 gains the rootfs digest row: BLAKE3-256 over the exact bytes
  of `rootfs.manifest.json`, whose canonical form (compact JSON, key order,
  decimal permission bits, lowercase hex, entries in component-wise path
  order) is stated there. `execution/v1/test-vectors/rootfs-manifest.json`
  publishes the checked-in OCI fixture's linux/arm64 manifest bytes and
  digest; `leyline-runtime`'s `oci_rootfs` test checks the digest and that
  the importer writes exactly those bytes.

- **`leyline rootfs import-oci --from-registry [registry/]repository@sha256:<hex>`, and `leyline_runtime::artifacts::registry::pull_oci_image`, pull a digest-pinned image from a registry** (bead `ley-line-open-97b636`). Only the host platform's manifest, its config and its layers are fetched; each is checked against its digest and descriptor size before it is parsed, staged as an OCI image layout inside the CAS root, and imported by the unchanged `import_oci_layout`, so a pull and a `--layout` import of one digest publish the same rootfs digest and print the same JSON. HTTPS only (plain HTTP only to the loopback registry `--insecure-plain-http-registry HOST:PORT` names), anonymous bearer tokens for ghcr.io and Docker Hub sent to the registry only, and bounded by `RegistryLimits` (total download, redirects, connect and response timeouts, a minimum transfer rate). Tags are refused. `--layout` and `--image` are now optional flags, exactly one source required. `OciImportError` gains `MalformedReference`, `Registry`, `InsecureTransport`, `TooManyRedirects` and `DownloadTooLarge`: an exhaustive `match` on it must add them. A Zarf package's `images/` directory imports with `--layout` (acceptance test added). HTTP is ureq 3.3 over rustls, already the workspace's pin; no crate is added to `rs/Cargo.lock`.

- **The Go schema module refuses a head digest v2 Head by version** (bead
  `ley-line-open-a46711`). `sigma.ClaimOf(head.Head)` reads a Head's claim as
  LLO's `head_claim::claim_of` does and returns `sigma.ErrRetiredDigestV2`
  (`errors.Is`) for a Head carrying `retiredTreeRoot @7`. Before, a Go
  consumer had no refusal and read such a head as unstamped. A shared vector,
  `sigma/v1` `headMessage` (a v3 Head and the same Head with `@7` set, as
  Cap'n Proto messages), is checked by the Rust tests (`RetiredDigestV2` from
  `claim_of`, `stamp_of` and `digest_of`) and by the Go module
  (`task schema:go-sigma-vectors`).

- **A case-sensitive CAS root on macOS, and a by-name refusal where the CAS
  root would merge image paths** (bead `ley-line-open-ba86d3`). Debian-based
  images (Debian's perl ships `Pod/` and `pod/`) need a CAS root that tells
  case apart, and macOS's default APFS does not.
  - `leyline rootfs import-oci` probes the CAS root's case and normalization
    sensitivity once, before reading any layer, and reports it as
    `casRootFilesystem`. Before writing anything it refuses an image with two
    paths the CAS root would store as one, with the new
    `OciImportError::PathCollision`. The error names both paths and says the
    CAS root is case-insensitive (or normalization-insensitive), so the image
    isn't blamed. Before, the import failed with a bare `AlreadyExists` that
    named no path. Images without such a pair still import on any root, to
    the same digest.
  - `leyline rootfs provision-cas [--state-dir DIR] [--size-cap-gib N]` and
    `leyline_runtime::cas_volume::CasVolume` provide a CAS root on a
    case-sensitive filesystem:
    - **macOS:** a grow-on-demand, case-sensitive APFS sparsebundle, 64 GiB
      cap by default. `hdiutil` creates it once and attaches it at
      `<state>/cas-volume/mnt`, without sudo. The CAS root is
      `<state>/cas-volume/mnt/cas`, under `~/.local/state/leyline` unless
      `$LEYLINE_STATE_DIR` or `$XDG_STATE_HOME` says otherwise. Re-running
      the command reuses the existing volume.
    - **Linux:** checks that `<state>/cas` is case-sensitive.
    - **Other hosts:** refused by name.
  - `leyline execution-daemon --cas-volume [STATE_DIR]` serves that root in
    place of `--cas-root`. It re-attaches the volume at start and never
    creates one there. execution/v1 `ProvisionOutput` gains `casRoot`
    (appended at `@2`), the CAS root the provision made exist.
  - Consumers that validate provision responses against a pinned copy of
    `execution-tools.json` with `additionalProperties: false` must re-sync
    that copy.

- **execution/v1 errors carry a structured `executionError` on the daemon
  and MCP wire** (bead `ley-line-open-e347ae`). A failed `llo_execution_*`
  op answered `{"ok": false, "error": "WorkspaceUnserved: …"}`, so a caller
  could tell the error code only by parsing the text, and `retryable` was
  dropped. The error envelope now also carries `executionError: {"code":
  "workspaceUnserved", "retryable": false, "message": "…"}`: execution/v1's
  `ExecutionError` without the optional `detailRef`, the code spelled as
  execution.capnp's `ErrorCode` (camelCase, as in execution-tools.json), on
  the control socket and in MCP's tool result alike (`daemon.capnp`
  `ErrorResponse.executionError @2`, `ExecutionError`, `ExecutionErrorCode`).
  Every failed execution op carries it: the runtime's own errors, a request
  the op cannot decode (`invalidSpec`), and a daemon with no execution/v1
  service (`unsupportedBackend`, whose text now reads `UnsupportedBackend:
  execution/v1 service is not configured`). Go: regenerated bindings and
  `wire.ExecutionErrorResponse`, checked by the daemon protocol fixture
  gate. Additive: the `error` text otherwise keeps its wording, including
  the `<Code>: ` prefix, and other errors carry no `executionError`.

### Changed

- **The daemon's LSP row mappers no longer carry a bare `nid` in JSON**
  (bead `ley-line-open-765bd5`). `lsp_symbols` and `lsp_diagnostics` rows
  were built as JSON holding the arena-local `nid` as an integer, stripped
  before the reply left. The row's `nid` is now read as a typed `Nid`
  beside the reply fields and rendered as `node_id`; the JSON never holds
  it, and `Nid` has no serde encoding to put it there. `list_children` no
  longer selects a `nid` it discarded. The wire is unchanged.

- **The Go schema workflow runs on pull requests into `integration`**
  (bead `ley-line-open-a4787a`). `leyline-schema-go.yml` triggered on `main`
  only, so a change to `clients/go/leyline-schema` reached `integration`
  without GitHub running its regeneration diff or `go test`, and the first
  GitHub Go run was the promotion PR. Its push and pull-request filters now
  name `integration` as well; the path filters are unchanged.

### Fixed

- **A control block has one daemon** (bead `ley-line-open-1d4003`). Two
  daemons on one `--control` with different `--arena`s were both admitted:
  each took the control lease (`<ctrl>.lock`) shared, the second published
  into the arena the block names while holding only its own arena's lock,
  and its socket bind replaced the first daemon's `<ctrl>.sock`. Every
  daemon now also holds a daemon lock exclusively for its lifetime, keyed
  like the socket and living db it derives from the control path
  (`c.ctrl` -> `c.daemon-lock`, beside `c.sock` and `c.live.db`), and a
  second daemon is refused ("another daemon serves the control block …")
  before it touches the block, the living db or the socket. That covers
  control paths that differ only in extension (`c.ctrl`, `c.other`), which
  share `c.sock` and `c.live.db` (bead `ley-line-open-b0800d`). The lease
  stays shared, so a long-lived reader holding `<ctrl>.lock` `LOCK_SH`
  (mache's mapper) still runs beside the daemon, and `--reset-arena` still
  refuses while any reader or daemon holds it.

- **Two cost tests assert deterministic counts, not wall time** (beads
  `ley-line-open-324f47`, `ley-line-open-40300f`). `leyline-cache`'s
  `restriction_is_cheaper_than_review` compared millisecond timings at its
  largest corpus, and `leyline-sheaf`'s `real_repo_sheaf_bench` compared
  µs of simulated parsing; both failed under `task ci` load while their row
  and eviction counts held. The restriction test now asserts that the
  restriction touches the same substrate rows at every corpus size while the
  review's rows grow (a restriction made O(n) fails it), and the sheaf bench
  asserts the δ⁰ invalidation set is a strict subset of the heuristic's and
  reparses strictly fewer source bytes.

- **`--reset-arena` removes a crashed reset's staging file** (bead
  `ley-line-open-40594e`). A reset stages the fresh control block at
  `.<ctrl>.reinit.<pid>` and renames it into place; a crash between the two
  left the file, and later resets, staging under their own pid, never
  removed it. Every reset now removes `.<ctrl>.reinit.<digits>` siblings
  while it holds the lease exclusively, whatever the block's version
  (`leyline_core::control::remove_stale_reinit_staging`).

- **A microVM run's output and its worker's failure reach the embedder, bounded and typed** (bead `ley-line-open-a26ad0`). `KrunWorkerBackend` used to send the guest's standard output to `/dev/null` and discard the worker's standard error after readiness. A failed guest then left only "libkrun worker exited with exit status: 1", and a serving guest left nothing.
  - **Bounded tails.** The backend now keeps the last 16 KiB of the guest's standard output and the last 8 KiB of the post-readiness standard error, which interleaves the guest's standard error with the worker's diagnostics. Each tail counts the bytes it dropped.
  - **The new `GuestOutput` type.** It is the one shape for guest output: `stdout_tail`, `stdout_dropped_bytes`, `stderr_tail`, `stderr_dropped_bytes`, `untrusted: true` and `reported_failure`, serialized camelCase.
  - **Finished and failed runs.** `KrunWorkerBackend::wait_for_outcome(run_id)` and the new `Backend::poll_outcome(run_id)` return a `RunOutcome { status, output: Option<GuestOutput> }`. The `poll_outcome` default is `poll` with no output.
  - **On failure.** `BackendRunStatus::Failed` also appends both tails to its detail. A reported `failed` event is included only as unverified text, because the guest shares that stream and could forge one. The code and `retryable` stay the supervisor's.
  - **While a run is active.** `Backend::output(run_id)` (default `None`) and `KrunWorkerBackend::wait_for_output` return the tails.
  - **Deny by default.** The bytes reach only the in-process embedder. The service's event log commits to a failure's detail by digest alone, and nothing is written to disk, logged, or sent over the wire. The daemon-socket exposure is `ley-line-open-eea8e1`.
  - **Untrusted bytes.** Invalid UTF-8 and control characters other than newline and tab become U+FFFD.

- **The release bump and the release verifier read one public schema
  surface** (bead `ley-line-open-a4946a`). `tools/bump_release_version.sh`
  decided whether `SCHEMA_VERSION` moves from `clients/go/leyline-schema`
  alone, while `tools/verify_release_version.sh` also refused a release whose
  `rs/ll-core/schema-spec` IDL or vectors had changed, so v0.27.0 and v0.28.0
  (schema-spec vector changes only) were bumped into a state the verifier
  refused and were fixed by hand. The bump, the verifier and
  `tools/tag_release.sh` now decide through `release_schema_surface_unchanged`
  in `tools/release_common.sh`: the Go client plus the schema-spec Cap'n
  Proto IDL, JSON Schema IDL and conformance vectors. `tag_release.sh`, which
  checked only the Go client, now refuses schema-spec drift too.
  `task release:schema-surface:fixture-test` (run by `task ci`) proves a
  vector, IDL or Go change raises `SCHEMA_VERSION` and verifies, a change
  outside the surface leaves it and verifies, and a held-back surface change
  is refused.

- **A serve channel holds a connection that arrives before the workload listens, instead of closing it with no bytes** (bead `ley-line-open-a915e3`, libkrun patch `0010`). Previously, a host peer (or VM B's VMM, dialing the path VM A serves on) that connected before the guest workload bound `127.0.0.1:<guestPort>` was accepted and then closed with zero bytes, which a client cannot tell from a server hanging up. The guest relay now holds the connection and retries the workload's port. Only `ECONNREFUSED` is retried, with backoff from 5 ms to 200 ms, for at most 10 s in all (`SERVE_HOLD_MS`, the MySQL client's default `connect_timeout`). The hold ends early if the peer hangs up, and each connection is held in its own process. A client's first connection now works once the server is up. A workload that never listens, or has died, has the connection closed at the bound. On macOS the peer sees that as end-of-file, because a UNIX stream socket carries no reset. A refusal at `connect` is bead `ley-line-open-b00ae3`.

- **A function used as a value records a `node_refs` row** (bead
  `ley-line-open-a9ff82`). Before, only call targets (plus Go's bare
  argument and keyed-literal identifiers) emitted, so a handler passed by
  value — Go `var h = helper`, `cobra.Command{RunE: run}`,
  `http.HandleFunc("/", s.serve)`, a Python decorator or `target=worker`,
  a JS `onClick={handle}`, a Java `this::handle`, a C function pointer —
  read as dead in mache's `dead_code`. Go, Rust, Python, JavaScript,
  TypeScript, Java, C and C++ now emit a ref for a name in value position
  (assignment and declaration right-hand sides, arguments, returns,
  composite/initializer literals, method values and method references).
  Qualified forms dual-emit like qualified calls (`s.serve` + `serve`
  with qualifier `s`). The rows are additive: every call ref is unchanged.
  A value ref is anchored at its value-position container, so its
  `node_kind` / `kind_id` (`argument_list`, `var_spec`,
  `return_statement`, ...) tells it apart from a call ref
  (`call_expression`, `call`, `method_invocation`). Field reads in the
  same positions are syntactically identical to method values and emit
  too; their tokens stay unbound when no def carries them, so
  `_meta.unbound_facts` rises. `EXTRACTION_EPOCH` moves 5 → 6, which moves
  `parserId` and makes an existing arena re-derive its facts on the next
  parse; `projection-v12` is unchanged (no table or column moves).

- **Comments that contradicted the code now state what it does, and
  `task tier:isolation` builds every ll-core crate** (bead
  `ley-line-open-b42256`). The run-id σ-axiom test names M3 as
  `ley-line-open-ab2093`; the `leyline-cas-ffi` module doc lists
  `leyline_derive_key`'s empty or non-UTF-8 context refusal; the
  `verify_vectors_sha256` doc stops counting two pin files (there are six)
  and a new test fails when a `VECTORS.sha256` file is missing from its
  list; the daemon auth doc names the socket `<ctrl>.sock` beside the
  control file. `tier:isolation` built three of the eight ll-core crates
  (not `leyline-schema-capnp`); it now builds all eight and fails when their
  dependency tree reaches an ll-open crate.

- **A `_tree` directory row that carries a `blob_hash` is refused** (bead
  `ley-line-open-bbd7c8`). `tree::decode` read such a row as a directory
  and silently ignored the hash. It is now refused, as a file row without
  a `blob_hash` already was, with the typed `tree::MalformedRow`
  (`DirectoryWithBlob` / `FileWithoutBlob`, naming the path) by
  `tree::decode`, which every `_tree` reader now goes through, the storefs
  filesystem's lookup and directory listing included (they read rows
  directly and served a directory with a blob as a directory). So
  `storeRoot`, `leyline verify-head`, `leyline rebuild` and the storefs
  share fail closed (EIO for the share) on either row.

- **head.capnp describes `unboundFacts` as the producer counts it** (bead
  `ley-line-open-cc2130`). The schema said it counted `fact_edges` rows
  with a NULL `dst` under a "W5" ratchet gate; the producer counts
  `node_refs` rows whose token has no `node_defs` row, recorded as
  `_meta.unbound_facts`, and no such gate exists. The field's text now says
  that, and that the value depends on the extraction epoch (epoch 6 value
  refs raise it). `identity_docs_test` fails if the description names
  `fact_edges` or a W5 gate again, or if the producer's count or
  TABLE_CONTRACT's definition moves.

- **Every microVM guest has a writable, bounded `/tmp`** (bead `ley-line-open-db5899`, libkrun patch `0012`).
  - **The problem.** Guest init mounted only `/dev`, `/proc` and `/sys`, and an OCI import drops an image's empty `tmp/`, so a guest such as Dolt's `sql-server` failed with "open /tmp: no such file or directory".
  - **The fix.** Init now mounts a tmpfs on `/tmp` before the workload starts: mode 1777, `nosuid` and `nodev`, sized at 25 % of the guest's RAM. A write past that bound fails `ENOSPC`. The tmpfs is per-boot and memory-backed, so nothing written there reaches the host or outlives the run. Init mounts only over a real directory; a `/tmp` that is a link or a file stops the guest.
  - **Import changes.** `leyline rootfs import-oci` now treats `tmp/` like `dev/`, `proc/` and `sys/`, because the tmpfs shadows whatever the image holds there.
    - A device or FIFO beneath `tmp/` is dropped and reported. Such an image was refused before and now imports.
    - Under `--symlinks resolve`, a link into `tmp/` is dropped and reported in `linksDroppedKernelMount`. Before, it was copied, or dropped as dangling.
  - **Rootfs digests.** A digest changes only for an image where such a link resolved to files the image held under `tmp/`. A link that was dangling before, or `var/tmp -> /tmp` over an empty `tmp/`, keeps its digest, and only the report field it appears in changes. Regular files under `tmp/` are still imported, as under `dev/`.

## [0.28.0] — 2026-11-10

**The declared-connections release (ADR-0046 Q7). Arenas from 0.27.0 carry
over (projection unchanged, `projection-v12`); `SCHEMA_VERSION` is 0.28.0
because confinement/v1 §6 gained `guestPort` (additive; existing digests
unchanged).**
- **Guest connections:** a microVM workload reaches its declared connections
  as plain TCP on guest loopback, in both directions, with no AF_VSOCK
  awareness needed. TSI hijack stays off, and guest UDP, raw sockets and
  io_uring are refused.
- **Fail closed:** a declared channel that can't be built refuses the start
  by name.
- **Breaking for microVM requests:** `publicEnvironment` keys must match
  `[A-Z_][A-Z0-9_]*` and must not start with `KRUN_`.
- **Image import:** `leyline rootfs import-oci` imports LLO's, mache's and
  rosary's published images. Unrepresentable entries are dropped and
  reported, never materialized.
- **Read-only `query`:** it now reaches only listed virtual-table modules.
- **Daemon startup:**
  - only the default instance touches `~/.mache/default.sock`;
  - `--reset-arena` recovers an older control block when no other process
    holds `<ctrl>.lock`;
  - shutdown signals are honoured from the moment the daemon reports ready.

### Security

- **The read-only `query` op reaches only listed virtual-table modules** (bead `ley-line-open-a9be1f`).
  The authorizer allowed a read of any table name, so whichever table-valued functions and eponymous virtual tables the build and every `sqlite3_auto_extension` registered were reachable, and a module added later with host reach (`fsdir`, `zipfile`, `csv`) would have been allowed with no failing test. The reader pool now drops every module but `json_each`, `json_tree`, `jsonb_each`, `jsonb_tree`, `dbstat` and sqlite-vec's `vec_each` from each connection it opens (`sqlite3_drop_modules`), because a `USING` or `NATURAL` join reaches a table-valued function without SQLite ever reporting a read of it to the authorizer. A `query` on a connection that still holds another module is refused as `denied_action` with action `module`. The authorizer also refuses a read of a virtual table in the schema, of `sqlite_temp_master`, of a `pragma_` table whose pragma is not allowed, and an allowed pragma on a schema other than `main`. A virtual table built on a dropped module (FTS, R-tree) fails with `no such module` on every reader, whatever the reader ran before (bead `ley-line-open-07237c`). A test fails when the build gains a module that is neither allowed nor denied by name. A refusal after a leading `;` or NUL names the statement's keyword (`vacuum`), and a denial after rows were produced is pinned to return the refusal and no rows over both transports (bead `ley-line-open-a9d50a`).

### Added

- **Declared connections reach an unmodified microVM workload as TCP on the
  guest's loopback, in both directions, and nothing undeclared exists**
  (bead `ley-line-open-be3711`, ADR-0046 Q7, LLO libkrun patches `0010` and
  `0011`). confinement/v1 §6 grants gain an optional `guestPort`, additive
  within v1: `{"path": …, "mode": "connect", "guestPort": N}` lets the
  workload dial `127.0.0.1:N` and reach the peer at the socket, and
  `{"path": …, "mode": "bind", "guestPort": N}` lets the peer at the socket
  reach the workload's listener on `127.0.0.1:N`. The issuer chooses the
  port and `confinementDigest` commits to it; a document without
  `guestPort` digests as before (`test-vectors/manifest-guest-port.json`).
  The `cloister/confinement/v1` string is unchanged, so an issuer must emit
  `guestPort` only to this release or later: an earlier LLO refuses a
  `connect` grant carrying it as a malformed mode, and a `bind` grant
  carrying it as a digest mismatch.
  The worker projects the attested document into the guest init's channel
  list, and the init binds every dial port before the workload starts and
  joins each connection to the grant's vsock port, copying bytes only.
  Refused by name: `guestPort` on the native tiers, on `connect-bind`,
  twice in one document, under `--tsi-hijack-inet`, and off macOS until the
  presentation runs live there. The guest init now also refuses every
  datagram, raw and packet socket in the guest (a seccomp filter every guest
  process inherits), under either boundary. A run
  whose declared socket cannot exist (a path longer than `sun_path`, a
  missing directory, an unbound peer) is refused before readiness, naming
  the grant; libkrun used to start the VM and log the failure (bead
  `ley-line-open-bb2143`). The VMM creates a served socket owner-only (no group or other access).
  On the microVM tier, where libkrun passes the environment and the
  executable on the guest kernel command line, a `publicEnvironment` key
  must be `[A-Z_][A-Z0-9_]*` and not start with `KRUN_`, a value may not
  contain a double quote, and the executable may not contain whitespace or
  a quote: before this, `{"init": "/bin/x"}` replaced the guest init (bead
  `ley-line-open-eb5e4e`). Rust consumers of
  `leyline-runtime`: `UnixSocketGrant::Connect` is now a struct variant
  carrying `guest_port`; the constructors are unchanged.

### Changed

- **The documentation matches the v0.26.0 code** (bead `ley-line-open-a678c2`).
  `GETTING-STARTED.md` names the control socket the daemon binds,
  `~/.mache/default.sock` (it said `default.ctrl.sock`), its `_ast` example
  query joins `kinds` (it read an `_ast.kind` column that does not exist), and
  it lists the default `sheaf` feature and all 28 built-in languages.
  `AGENTS.md` lists every identity LLO ships with its construction: the head
  digest v3, the keyed `node_hash`, `run_id` (v1; v2 is proposed), the rootfs
  digest, and the arena-local locators, which are not identities.
  `docs/TABLE_CONTRACT.md` gives the actual columns of `nodes`, `_source`,
  `_cfg` and the `_lsp*` tables and lists `query_blobs`/`_queries`;
  `docs/ARCHITECTURE.md`'s ADR table gives each ADR's own status; and
  `docs/ROADMAP.md` records what shipped through v0.26.0 and in v0.27.0.

### Fixed

- **The daemon's reader pool has sqlite-vec's modules** (bead
  `ley-line-open-3bf5dc`). With the `vec` feature the daemon registered
  sqlite-vec (a process-wide `sqlite3_auto_extension`, which reaches only
  connections opened afterwards) while building its vector index, after the
  reader pool had opened every connection. A `query` naming `vec_each` or
  another sqlite-vec module failed with "no such table". The daemon now
  registers it before the living database and its readers open.

- **A daemon on an explicit `--arena` no longer takes over
  `~/.mache/default.sock`** (bead `ley-line-open-e7459a`). Every daemon used
  to repoint `default.sock` at its own socket and leave it dangling when it
  exited, so mache's `DiscoverOrStart` reached the wrong daemon or a dead
  path. Only the default instance (`~/.mache/default.arena` with
  `~/.mache/default.ctrl`, which is what mache passes) binds that name, and
  on exit it removes the name only while it still holds the socket it bound.
  Any other daemon serves at its own `<ctrl>.sock` and never creates,
  replaces or removes `default.sock`; reach it with `LEYLINE_SOCKET`. An
  explicit `--arena` with the default `--control` is refused. The execution
  daemon follows the same rule for `~/.mache/execution.sock`. The daemon no
  longer publishes discovery symlinks, and `SocketDiscovery::symlink_name` is
  replaced by `instance_name`. A daemon's exit now removes its own socket only
  while the path still names it, so a newer daemon's socket survives an older
  one's exit. The rule is scoped to `$HOME/.mache`: a `default.ctrl` or
  `default.sock` in any other directory is an ordinary daemon. The daemon now
  installs its SIGINT/SIGTERM handlers before it announces itself; a
  supervisor that sent SIGTERM on `daemon ready` used to kill it with no final
  snapshot and its socket left behind.

- **A microVM run whose executable sits at the rootfs top level runs**
  (bead `ley-line-open-fe130c`). The plan anchored a guest-relative
  executable at `/` only when a workspace was mounted. Without one, libkrun's
  init was handed a bare name such as `hello`, `execvp` searched `PATH`, and
  the run exited 127, which broke most scratch and distroless images
  imported with `leyline rootfs import-oci`. `compile_plan` now anchors every
  executable at `/`, so no run depends on `PATH` to find its own program.

- **`leyline rootfs import-oci` imports LLO's, mache's and rosary's published images** (beads `ley-line-open-fe3d26`, `ley-line-open-391965`).
  Each was refused whole over an entry the rootfs cannot carry faithfully:
  - LLO v0.27.0 over the `dev/console` character device and the mode-`0000` `etc/shadow` in its chainguard base;
  - mache and rosary, under `--symlinks resolve`, over dangling links (`usr/share/doc/apt/NEWS.Debian.gz`, `usr/share/zoneinfo/localtime`).

  The import now drops these entries, writes nothing in their place, and lists each in one of four new JSON fields:
  - `specialEntriesDropped`: device nodes and FIFOs strictly beneath `dev/`, `proc/` or `sys/`. libkrun's guest init mounts kernel filesystems over those directories before the workload runs.
  - `unreadableFilesDropped`: regular files without their owner-read bit. No unprivileged reader can read one, the guest's virtio-fs server included.
  - `linksDroppedKernelMount` (under `--symlinks resolve`): links whose resolution goes beneath, or ends at, `dev`, `proc` or `sys`.
  - `linksDroppedDangling` (under `--symlinks resolve`): links whose target the image does not hold.

  The runtime README's "Dropped entries" section cites the `init.c` lines behind each rule and states what a guest can still observe of each drop.

  Still refused by name:
  - devices elsewhere;
  - link loops;
  - a `..` above the image root, including after a missing component;
  - a directory link that contains itself.

  `--symlinks refuse` stays the default and is unchanged.

  Behavior changes for images that imported before:
  - Under `resolve`, a link into `dev`, `proc` or `sys` whose target the image held (`cpuinfo -> /proc/cpuinfo` beside an image file `proc/cpuinfo`) was a copy of the image's bytes. It is now dropped, which changes that image's rootfs digest.
  - A link that reaches `/work`, where a run's workspace is mounted, is now refused.
  - A directory entry whose owner cannot both read and search it is now refused: directories are written `0755`, so it would expose what it hides.

  The rootfs digest is still BLAKE3 over `rootfs.manifest.json`, and a dropped entry is not in it. An image with nothing to drop or newly refuse keeps its digest: hello-world's is unchanged, as is the test fixture's known answer.

- **`--reset-arena` recovers a control block written by another VERSION**
  (bead `ley-line-open-feabf4`). After the VERSION 2 → 3 change, a daemon on
  a v2 `.ctrl` was refused even with `--reset-arena`, so mache's auto-start
  failed until `~/.mache/default.ctrl` was moved aside by hand. A normal
  start still refuses the mismatch, and the message now names the recovery.
  With `--reset-arena`, the daemon reinitialises the block at the current
  VERSION and logs the old one, but only when no other process holds it:
  every running daemon now holds `<ctrl>.lock` shared for its lifetime, the
  reset needs it exclusively (and keeps it), the `.ctrl` itself must be
  unlocked, and no daemon may still hold the lock of the arena the block
  names. Any holder refuses the reset, by name. The new block replaces the
  old one by rename, so a process still mapping the old block keeps its old
  bytes rather than misreading the new seqlock. The same lease refuses a
  `--reset-arena` against a control block a live daemon serves. The lease
  name (`<ctrl>.lock`, shared by daemons and long-lived readers, exclusive
  for a reset) and the refusal prefix `--reset-arena refused: another
  process holds` are stable contracts (`docs/ARCHITECTURE.md`).

## [0.27.0] — 2026-11-10

**A security and microVM release. Arenas from 0.26.0 carry over (projection
unchanged, `projection-v12`). `SCHEMA_VERSION` is 0.27.0: the execution/v1
schema's documented `inputRoots` order and its vectors changed, though the Go
module's code did not.**
- The bundled SQLite is 3.54.1 (CVE-2026-119375).
- `cargo audit` reports no vulnerability, and `task audit` in `task ci` now
  refuses any advisory on a shipped crate.
- Under `--tsi-hijack-inet` a guest's UDP socket no longer gets a host port
  (libkrun patch 0009). Declared TCP listeners are proven reachable, and
  undeclared ones unreachable, on macOS.
- `leyline rootfs import-oci` turns a digest-pinned OCI image into an
  execution rootfs, proven to boot in a libkrun guest.
- One behaviour change for execution/v1 consumers: a receipt's `inputRoots`
  now lists the rootfs first, so a run with no workspace is no longer `[]`.

The SQLite bump changes the header bytes of a serialized arena, so the same
rows give a different `current_root` than under 0.26.0. Linux guests should
keep TSI hijack off until `ley-line-open-381b1d` (UDP egress) closes.

### Security

- **Under `--tsi-hijack-inet`, a guest UDP socket no longer gets a host
  port that anyone can send to** (bead `ley-line-open-0026d2`, LLO libkrun
  patch `0009`). libkrun's TSI datagram proxy never read the port map. A
  guest `sendto` made the VMM bind a host UDP socket at `0.0.0.0` and an
  ephemeral port before sending anything, and it forwarded every datagram
  that arrived there to the guest, from any source on any host interface.
  That held even though the VMM's sandbox refused to transmit the guest's
  own datagram, which on macOS it always does (a §4 grant opens outbound
  TCP to the declared ports only). Measured on a live guest under a §4
  grant: datagrams from loopback and from the host's LAN address reached
  the guest. With a port map configured (the worker always configures
  one), the proxy binds nothing for the guest, admits a peer only once the
  host has actually sent to it or connected to it, and forwards only
  datagrams from admitted peers; a destination the guest merely names
  admits nothing. Under the worker's profile the VMM now holds no UDP port
  at all. A guest UDP bind to a fixed port was already unpublished, on
  loopback and on the LAN address. `libkrun_guest_listener`'s
  `an_undeclared_guest_udp_port_is_not_reachable_from_the_host` proves both
  in one run, beside a declared TCP listener that answers. The guarantee
  belongs to the `leyline-krun-worker` LLO builds; a stock libkrun does not
  carry the patch.

- **`rs/Cargo.lock` carries no RustSec vulnerability, and `task ci` now
  fails on one** (bead `ley-line-open-3adcf7`). Semver-compatible lockfile
  updates clear the 23 vulnerabilities `cargo audit` reported: in the shipped
  binaries, rustls-webpki 0.103.16 and webpki-roots 1.0.11 stop trusting the
  distrusted emSign intermediates (RUSTSEC-2026-0382, -0381) and
  crossbeam-epoch moves to 0.9.21 (RUSTSEC-2026-0204); outside them, h2,
  pulldown-cmark, quinn-proto, rkyv, webpki-root-certs and zstd/zstd-safe/
  zstd-sys move to their fixed releases, and zip moves to 9.4 (bead
  `ley-line-open-643a35`). The unsound anyhow, faster-hex, lru, memmap2, tokio
  and zstd-safe releases and the yanked chacha20, der and async-executor
  releases are replaced too, and imago 0.2.6 drops the unmaintained bincode
  from `leyline-krun-worker`. A new `task audit` runs
  `cargo deny check advisories` over every feature of the workspace with the
  committed `deny.toml`, and `task ci` runs it. Four unmaintained-crate
  notices in not-shipping features remain ignored (paste, bead
  `ley-line-open-531fc5`; the zbus 4 stack, bead `ley-line-open-275db8`).
  `tools/lint_deny_ignores.sh` fails the audit when an ignore lacks a bead or
  an expiry date, is past its expiry, or names a crate that `leyline-cli` or
  `leyline-krun-worker` ships.

- **The `engine-witchcraft` feature builds candle 0.11.1 and zip 9.4,
  past zip's extraction advisories** (bead `ley-line-open-643a35`).
  witchcraft pins candle at a git revision (0.10.2) that requires zip 7.2,
  which has RUSTSEC-2026-0367, -0368, -0369 and -0429 (SUID bits kept on
  extraction, symlinks written outside the destination, permissions applied
  through symlinks, and a process abort on a symlink entry). A
  `[patch."https://github.com/huggingface/candle"]` in `rs/Cargo.toml`
  serves witchcraft's candle crates from the crates.io release 0.11.1, which
  requires zip ^9.1.3. No release binary enables the feature. Remove the
  patch when witchcraft pins a candle whose zip is 9.0.5 or later.

- **The bundled SQLite is 3.54.1, past CVE-2026-119375
  (RUSTSEC-2026-0459)** (bead `ley-line-open-6ef210`). rusqlite moves from
  0.39 to 0.41 and `libsqlite3-sys` from 0.37 (SQLite 3.51.3) to 0.39.1, and
  r2d2_sqlite from 0.34 to 0.36 with it. SQLite before 3.54.0 can return
  uninitialized page-cache memory when it opens a database whose `-wal` file
  has a different page size. witchcraft (the `engine-witchcraft` feature of
  `leyline-text-search`) still requires rusqlite 0.39; a semver-trick crate,
  `rs/shims/rusqlite-0.39`, serves that requirement from rusqlite 0.41 through
  `[patch.crates-io]`, so the workspace links one SQLite.
  `sqlite_version_floor_test` fails if a later dependency change brings back
  a SQLite older than 3.54.0. The daemon's read-only `query` op allows the two
  JSON functions SQLite 3.54 adds, `json_array_insert` and
  `jsonb_array_insert`, which compute a value from their arguments as
  `json_insert` does; every other action is still denied by default. In the
  Rust API, `snapshot_to_arena`, `activate_cdc_and_snapshot` and
  `SqliteGraph::serialize` take `&mut` because rusqlite 0.41 serializes a
  connection only through an exclusive borrow.

### Added

- **`leyline rootfs import-oci` turns a digest-pinned OCI image into an execution rootfs** (bead `ley-line-open-7736ab`).
  It reads an OCI image layout (written by skopeo, crane, `docker buildx --output type=oci`, buildah or podman, none of which execution needs), selects this host's Linux platform from an index, verifies every blob digest and size and each layer's `diff_id`, applies the layers in order with OCI whiteout and opaque-whiteout semantics, and publishes `<cas-root>/<blake3 hex>/` with its `rootfs.manifest.json`: the rootfs `execution-daemon --cas-root` serves and a catalog entry's `rootfs` names. The digest is deterministic across hosts, runs and archive order. Mutable tags, hostile paths (`..`, absolute, through a link), device nodes and FIFOs are refused; setuid, setgid and sticky bits are cleared; symbolic links, which rootfs manifest v1 cannot express, are refused unless `--symlinks resolve` copies their in-image targets. The library entry point is `leyline_runtime::artifacts::oci::import_oci_layout`.

### Changed

- **An execution receipt's `inputRoots` now names the run's rootfs first, and a replayed start no longer rewrites an existing receipt** (beads `ley-line-open-68a55d`, `ley-line-open-799fbc`).
  `RunReceipt.inputRoots` is documented as the content roots materialized for the run, and the runtime's own comments said the rootfs reached it. In fact `start_authorized` recorded only the workspace graph roots, so a receipt for a run without a workspace named no content at all, and nothing in any receipt identified the rootfs the workload ran in. The list is now the rootfs digest the resolver chose, which both backends verify before the workload runs, followed by each granted workspace's graph root in grant order. The order is stated in `execution.capnp` and the generated tool definitions, and the canonical vector `test-vectors/canonical-run.json` shows it. A consumer that read an empty list as "no workspace" must now skip the first entry. Separately, a start that reused an existing run's replay key under a different spec or grant was answered with the existing run, but it overwrote that run's receipt context with the new caller's spec, grant, confinement and input roots. The receipt context is now recorded once, when the run first starts. Both defects were found by a new hypervisor-suite test that boots a rootfs produced by `leyline rootfs import-oci` in a libkrun guest through execution/v1.

### Fixed

- **`tools/guest_tools.sh` builds again, and a rotted pin fails naming
  itself** (bead `ley-line-open-ae6b99`). Alpine deleted
  `libexpat-2.8.5-r0`; the pin moves to `libexpat-2.10.0-r0` (sha256
  `99144fe0…`). Every pin is now fetched by `tools/fetch_pinned.sh`, which
  tries, in order, this machine's content-addressed store
  (`~/.cache/leyline/pins/<sha256>`, filled with each pin the script has
  verified, so a machine that fetched a pin once no longer depends on
  Alpine keeping it), Alpine, and LLO's content-addressed mirror (the
  `guest-tools-pins` release, assets named by SHA-256, which
  `tools/guest_tools_mirror.sh upload` creates and fills). Every source is
  checked against the same pin. When none has the bytes, the script exits
  naming the pin and what each source answered, instead of curl's bare
  `404`. The pins live in `tools/guest_tools_pins.sh`;
  `task guest-tools:mirror:check` reports which pins the mirror holds.
  `task guest-tools:fixture-test`, run by `task ci`, proves the fallback and
  the failure message without the network.

## [0.26.0] — 2026-11-10

**A breaking identity and correctness release. Arenas do not carry over:
re-parse.** ADR-0047 steps M1 and M2 ship. Every break is versioned, and
the old version is refused at the boundary, never read leniently:
- the store root is parser-free (`storeRoot`, `leyline/store-tree/v1`),
  and the head digest moves to v3 (a head carrying the retired `treeRoot`
  is refused);
- `node_hash` is keyed (`merkle-ast-v3`), so no node hash can equal a blob
  hash;
- `node_content` drops `lang`/`raw_kind`, which now live per occurrence;
- the projection is `projection-v12`, and a v10 or v11 arena is refused at
  open;
- `wire_format_major` is 2, so a pre-0.26 client fails the handshake
  instead of reading `store_root` as absent.

`SCHEMA_VERSION` is 0.26.0, and the Go module moves with the binary: pin
both in one commit.

Correctness and security fixes:
- `query` is read-only by construction;
- MCP serves only advertised, granted tools;
- every write emits exactly one event;
- source-blob reads verify their bytes;
- a run never starts without its granted workspace (`workspaceUnserved`);
- rustls 0.23.46;
- six dead daemon ops are removed.

Consumers adopt through mache-107423, mache-108e26, cloister-83d669,
cloister-dc4a53 and cloister-98c26d.

### Security

- **A run never starts without a workspace its grant names, and the refusal
  has its own execution/v1 code, `workspaceUnserved`** (bead
  `ley-line-open-204a94`). `ErrorCode` gains `workspaceUnserved` at ordinal 12
  (append-only). The native tier, the microVM tier without a source tree, and
  the microVM tier given more than one workspace now refuse with it before
  spawning anything; these were `unsupportedBackend`, the same code as an
  egress grant or an unenforceable ceiling, so a caller could not tell a run
  another tier would serve from one no tier would. `ExecutionService` also
  checks each backend's answer: a start whose reported workspace shares are
  not exactly the granted workspaces (one missing, or one the grant never
  named) is cancelled and refused with `workspaceUnserved`, and the run is
  never recorded; if the cancel fails, the run is recorded `failed` (no
  receipt, its run_id refuses another start, `cleanup` retries the cancel). A `Backend` implementation outside this repository that
  accepts workspace grants must report a `WorkerChannel::WorkspaceShare` for
  each, or its runs are refused. A client matching `unsupportedBackend` for
  these refusals must match `workspaceUnserved` instead.

- **rustls 0.23.46** (bead `ley-line-open-642105`). The binary reaches rustls
  through sigstore verification (`nono` -> `sigstore-rekor` -> `reqwest`).
  0.23.45 carried four advisories, fixed in 0.23.46:
  - `Debug` formatting of a session exposed TLS master secrets and resumption
    PSKs;
  - Brotli certificate decompression could allocate up to 1 GiB before
    authentication;
  - an unauthenticated ServerHello could downgrade later key exchanges to
    classical X25519 only;
  - an ECH rejection could expose buffered application data.

- **MCP dispatches only the tools it advertises, inside the Cloister groups
  the listener grants** (bead `ley-line-open-851a65`). `tools/call` used to
  dispatch any canonical daemon op, so `load` (which replaces the arena),
  `sheaf_update_topology` and `sheaf_reap` were callable over MCP although
  `tools/list` never offered them, and Cloister's group policy, written
  against the advertised tools, did not limit them. Now a name `tools/list`
  does not advertise is refused before dispatch with JSON-RPC error `-32601`
  and `data: {"reason": "not_advertised", "tool"}`. The new
  `--mcp-groups <a,b>` (`DaemonConfig::mcp_groups`, `mcp::McpGrant`) grants a
  daemon's MCP listeners exactly those groups of `server.json`'s
  `_meta.art.cloister/v1.groups[]`: a call outside the grant is refused with
  `-32001` and `data: {"reason": "not_granted", "tool", "group"}`,
  `tools/list` lists only the granted tools, and a name no group has refuses
  startup. Without the flag every group is granted, so advertised tools work
  as before. The `query` tool, which runs any SQL on the writer (`DROP`,
  `ATTACH`, `VACUUM INTO` a host path), moves out of the read-side `query`
  group into its own `sql` group in `server.json`, so a `query` grant is a
  read grant; Cloister configurations that route raw SQL through the `query`
  backend must add `sql` (making `query` itself read-only is
  `ley-line-open-b7e9a3`). Breaking for Rust callers: `mcp::spawn` and `mcp::spawn_uds` take
  the grant as a new last argument.

- **The daemon's `query` op is read-only** (bead `ley-line-open-b7e9a3`).
  It ran its SQL on the living db's writer, so any caller of the control
  socket, or of MCP with the `sql` group, could `DROP` or rewrite tables,
  `ATTACH` a host file, or `VACUUM INTO` a host path (which writes even on a
  `query_only` connection). The statement now runs on a reader-pool
  connection (`query_only=ON`) under a SQLite authorizer that denies by
  default: it allows `SELECT`, reading a table, recursive CTEs, a listed set
  of pure functions (`load_extension`, `sqlite_log` and the connection-state
  functions are not among them) and the table-valued schema-introspection
  pragmas (`pragma_table_info` and kin). The statement must also be a single
  one that SQLite reports as a read-only `SELECT`. An `ATTACH` whose file
  name is an expression, which reaches the authorizer as an action rusqlite
  does not name and which SQLite reports read-only, is refused by the
  deny-by-default rule alone. A refused statement returns `ok: false`, an
  `error` message, and a typed `refusal` (`QueryResponse.refusal` in
  `daemon.capnp`, additive): `reason` is `denied_action`,
  `multiple_statements` or `not_a_query`, `action` names the refused action
  (`insert`, `delete`, `attach`, `pragma`, `function`, ..., or the
  statement's keyword such as `vacuum`), and `subject` what it names. A DROP
  or CREATE TABLE is refused as the schema-table write SQLite asks for first
  (`delete` or `insert` on `sqlite_master`). It is refused before any row is
  returned and changes nothing. Behavior change: `query` no longer writes;
  an empty statement and a bare `PRAGMA` are refused. A `SELECT` returns the
  same rows as before. Go: `wire.QueryResponse` gains `Error` and `Refusal`
  (`wire.QueryRefusal`, `wire.QueryRefusalReason`). The `query` tool stays
  in its own Cloister group, `sql`.

### Breaking

- **`node_hash` is keyed: merkle-ast-v3 replaces merkle-ast-v2 (ADR-0047 M2,
  D-i, bead `ley-line-open-73add7`).** merkle-ast-v2 hashed a node as plain
  BLAKE3 over `"llo/ast/v1" ‖ 0x00 ‖ tag ‖ …`, so a file whose bytes were that
  preimage had a `blob_hash` equal to the node's `node_hash` (the 18-byte file
  `llo/ast/v1\0\0\x02fn\x02fn` named the Rust leaf `fn`). merkle-ast-v3 keys
  the same fields, without the prefix, under
  `derive_key("leyline/ast-node/v3", …)`, a different BLAKE3 mode from plain
  hashing, so no `blob_hash` reaches a `node_hash`. The fold also applies κ
  to named nodes only: an anonymous token hashes and stores its grammar kind
  (JavaScript's and TypeScript's `class` keyword had been stored as κ
  `type`). Every value moves.
  - **What moves:** `node_content.node_hash`, the `v_ast_hash`,
    `v_node_defs_hash` and `v_node_refs_hash` views, `parserId` (it folds
    `IR_SCHEMA_VERSION`, now `merkle-ast-v3`) and the `_meta.derived_from`
    stamp. `storeRoot` and `Head.rootHash` do not move.
  - **Version handshake and `compatibility.json`:** `ir_schema_version` is
    `merkle-ast-v3`. A consumer that memoizes `node_hash` values must treat
    the bump as a lineage boundary and re-key. `wire_format_major` stays 2: no
    wire field is renamed, removed or retyped; `validate`'s `emit_ast` rows
    and sheaf region hashes carry v3 values in the same fields.
  - **Known-answer vectors:** the `astNode` cases of
    `schema-spec/sigma/v1/test-vectors/constructions.json` are v3 (each pins
    its context), and the Go module `clients/go/leyline-schema` package
    `sigma` adds `AstLeafHash`/`AstInternalHash` and reproduces them
    (`task schema:go-sigma-vectors`).
  - **Old arenas:** the bump ships with `projection-v12`, so a v11 arena is
    refused at parse open; delete the `.db` and reparse. Nothing converts old
    hashes.

- **The store identity is parser-free: `treeRoot` is removed and `storeRoot`
  replaces it (ADR-0047 M1, bead `ley-line-open-73c6ee`).** `treeRoot` folded
  `parserId` into its params, so a grammar, epoch or projection bump renamed
  an unchanged store. `storeRoot` is a directory Merkle tree
  (`leyline/store-tree/v1`): one keyed `RowSet` fold per directory, params
  empty, children in name-byte order as `(σ(name), 2i, |name|)` and
  `(child, 2i + 1, git mode)`. One edit refolds only the directories on its
  path (240 entries on a 50,000-file store, where the flat fold refolded
  100,000). The parser stays bound beside it, never inside it:
  - **Head digest v3** (`leyline head digest v3`) binds `storeRoot` and
    `parserId` separately. `Head.storeRoot @10` is new; `Head.treeRoot @7` is
    renamed `retiredTreeRoot` and never written. A head that carries it is a
    v2 head and is refused by every reader with the typed
    `HeadFormatError::RetiredDigestV2`: `leyline verify-head` fails, and a
    parse does not chain onto it. Delete the `.head.capnp` and reparse to
    start a v3 chain. A v2 signature does not verify under v3.
  - **Daemon wire, `wire_format_major` 2:** `read_source` and `propose`
    answer `store_root` (`ReadSourceResponse.storeRoot @6`,
    `ProposeResponse.storeRoot @7`); `tree_root` is retired and never sent.
    The `leyline_version` handshake and `compatibility.json` report wire
    major 2, so a major-1 client refuses the daemon instead of reading the
    missing `tree_root` as "no root recorded". The Go `daemon/wire` mirror's
    `TreeRoot` fields are now `StoreRoot`; a consumer that decodes with
    `DisallowUnknownFields` refuses a pre-M1 `tree_root` response, and a
    lenient decoder drops it. The generated Go accessor `head.Head.TreeRoot`
    is now `RetiredTreeRoot`, and `StoreRoot` is new. The `no_tree_root`
    refusal reason is unchanged.
  - **Projection `projection-v11`.** `_meta.derived_from` is the versioned
    value `v2 <storeRoot> <parserId> <projection>`; `leyline rebuild` refuses
    the retired three-field v1 value, and a v10 arena is refused at parse
    open. `leyline verify-head` prints `valid storeRoot=...`, and it and
    `leyline rebuild` refuse a `_tree` whose directory rows are not closed
    under parents (bead `ley-line-open-835aad`), which would otherwise fold
    to the closed manifest's root.
  - **Rust API:** `leyline_cli_lib::tree_root` is `store_root`
    (`StoreLeaf`, `StoreTree`, `StoreRoot`, `store_root_of`, `store_root`);
    `ParseResult`, `Write` and `Accepted` carry `store_root`;
    `leyline-cache`'s `WholeInput.tree_root` is `store_root`.
  - **Grants:** a workspace grant's `graphRoot` is `blake3-256:<storeRoot>`,
    so a parser upgrade no longer invalidates it.
  - **Cross-runtime vectors:** `sigma/v1` replaces its `treeRoot` cases with
    `storeRoot` cases that pin every directory node, and its `headDigest`
    cases move to v3. The Go module gains package `sigma`, which reproduces
    the `PartitionSpec` fold, `storeRoot` and head digest v3 from those
    vectors.

- **Six dead daemon ops are removed: `flush`, `list_roots`, `sheaf_stalks`,
  `get_schema`, `get_refs_map` and `get_defs_map`** (bead
  `ley-line-open-8523ee`). None has a caller in LLO, mache or ley-line at
  their `origin/main`. `flush` read `current_root`, which `status` returns,
  changed nothing, and still emitted a `daemon.flush` event; `list_roots` was
  `list_children` with `id: ""`; `sheaf_stalks` returned a strict subset of
  `sheaf_status`; `get_schema` returned a hardcoded crate list; mache builds
  its refs and defs maps from its own index. The wire refuses each name as an
  unknown op, the MCP registry and its Cloister groups drop the four that were
  tools, and `daemon.capnp` drops `FlushRequest`/`FlushResponse`,
  `TokenMapEntry`, `GetRefsMap*`, `GetDefsMap*`, `SchemaTier`, `GetSchema*`
  and `SheafStalksResponse`, with the matching Go bindings in
  `clients/go/leyline-schema` (`wire.FlushResponse`, `wire.TokenMapEntry`,
  `wire.GetRefsMapResponse`, `wire.GetDefsMapResponse`, `wire.SchemaTier`,
  `wire.GetSchemaResponse`, `wire.SheafStalksResponse`). Migrate `flush` to
  `status`, `list_roots` to `list_children`, and `sheaf_stalks` to
  `sheaf_status`. `get_db_path` stays: open bead `ley-line-open-cc386f` plans
  mache's `udsGraph` use of it.

- **`node_content` drops `lang` and `raw_kind`: projection-v12 (ADR-0047 M2,
  D-iii, bead `ley-line-open-b5d354`).** Neither is in `node_hash`'s
  preimage, so one row served every file and language holding the same
  subtree, kept whichever occurrence landed first, and kept a replaced file's
  value after a write (a Go and a Rust file sharing the `"` leaf left
  `lang = 'go'` after the Go string was deleted). Every `node_content` column
  is now a function of `node_hash`. Read a node's language and grammar kind
  per occurrence through `_ast.kind_id → kinds(lang, raw_kind)`;
  `docs/TABLE_CONTRACT.md` gives the query for a fielded child's grammar kind
  (an anonymous child's is its `kind`, since the merkle-ast-v3 fold applies
  κ to named nodes only).
  `node_defs` and `node_refs` gain `kind_id` (→ `kinds`), the occurrence's
  own `(lang, raw_kind)` as on `_ast`: equal to the `_ast` row's for a host
  occurrence, and the only carrier for an injected-language occurrence,
  which has no `_ast` row (a Go file's injected `CREATE TABLE users` def
  answers `('sql', 'create_table')`; bead `ley-line-open-cc5c55`).
  `leyline rebuild`'s logical-row gate compares every `node_content` column;
  the exclusion it carried for these two is gone. `PROJECTION_SCHEMA_VERSION`
  is `projection-v12`; a v11 arena is refused at parse open.

### Added

- **The Σ axiom falsification suite and known-answer vectors for every shipped
  construction** (bead `ley-line-open-10d71a`, ADR-0047 step M0). Each axiom
  of the Σ decade is a test named as ADR-0047 §5 names it, in the crate that
  owns the construction: (CA) round trip and tamper refusal over
  `MemBlobStore`, `FsBlobStore`, the chunk pool, blob-manifest reconstruction
  and `source_blobs`; (DET) one checked-in vector per construction in
  `schema-spec/sigma/v1/test-vectors/constructions.json`, with pinned
  preimages, plus a parse on one and on eight rayon threads that names the same
  identities; (IM) a write-sequence property over every address-keyed table and
  a writer SIGKILLed at four deterministic points of a publish; §1.3 Merkle cost
  for `treeRoot` and `node_hash`; and the construction-separation laws. Two
  claims fail on shipped code and stay visible: `treeRoot` is one flat fold (an
  edit refolds 100,000 entries in a 50,000-file store; turned green by M1,
  `ley-line-open-73c6ee`) and `node_hash`/`run_id` put their tag inside a plain
  σ preimage (a file of a leaf's preimage has that leaf's address; M2/M3,
  `ley-line-open-73add7`). Each has an ignored strict test and a measured test
  that runs in CI.
- **`Ref<D>`: construction-indexed addresses in `leyline-core`**
  (`leyline_core::construction`). A `Ref<D>` is `repr(transparent)` over `Hash`,
  minted only by `D`'s fold (`Ref::derive`) or by re-deriving a claimed address
  from a witness (`Ref::verified`); there is no `from_bytes`, no `ZERO` and no
  conversion between constructions, and comparing refs of two constructions
  does not compile. Constructions: `Blob`, `Chunk`, `ArenaImage`, `HeadDigest`
  (core), `Parser`, `TreeRoot`, `AstNode` (cli-lib), `Restriction` (cache).
  `leyline verify-head` and `leyline rebuild` now type the stamps they check.
  Additive: no identity value, schema, projection or wire type changes, and the
  vectors were pinned before the types landed.

- **Arena-local locators are their own types** (bead `ley-line-open-12e252`,
  ADR-0047 step M0). `leyline-schema` defines `Nid`, `FileId`, `DirId`,
  `NameId`, `KindId` and `ContentId`, each a `repr(transparent)` newtype over
  `i64` with SQL impls (`ToSql`/`FromSql`) and nothing else: no `serde` or
  Cap'n Proto impl, and no conversion between locators, from an integer or
  from a content address except the explicit `from_raw`/`get`. The schema
  API (`file_nid`, `dir_nid`, `ensure_file_id`, `intern_name`, `intern_kind`,
  `insert_node`, `node_path`, `resolve_path`, `file_nid_range`, …) and the
  projection writers in `leyline-ts`, `leyline-lsp`, `leyline-fs` and
  `leyline-cli-lib` take and return them, so passing a nid where a `file_id`
  belongs, swapping a `name_id` and a `kind_id`, or serializing a nid onto a
  wire is a compile error (compile-fail doc tests in
  `leyline_schema::locator`). Bead `80f037` F3 refuses a bare nid on the wire
  at runtime; this makes it a type error. Nothing moves: the stored integers,
  the nid encoding and every column are unchanged.
- **`leyline_derive_key` in `leyline-cas-ffi`**, BLAKE3
  `derive_key(context, input)` over the C ABI and in the wasm build, with a C
  header (`rs/ll-open/cas-ffi/include/leyline_cas_ffi.h`). It is the
  prerequisite of run-id v2 (ADR-0047 D-i, M3): cloister derives `run_id`
  through this FFI. It delegates to the new `leyline_core::substrate::derive_key`
  and is pinned by `deriveKey` cases in
  `schema-spec/sigma/v1/test-vectors/constructions.json`, taken from BLAKE3's
  own test vectors and checked from Rust, through the C ABI and against the
  wasm export surface. Additive: `leyline_hash_bytes` and every Σ address are
  unchanged.

### Fixed

- **`source_blobs` reads verify their bytes against their address** (bead
  `ley-line-open-10d71a`). `tree::blob_bytes`, the reader behind `read_source`,
  the store filesystem and `leyline rebuild`, returned whatever bytes a row
  held under a blob hash. A row changed in place is now refused (the store
  filesystem answers `EIO`) instead of being served as the file the hash names:
  Σ (CA) as verify-on-read, the contract `BlobStore::get` already states.

- **Checkout no longer materialises a tampered `source_blobs` row, and every
  `source_blobs` read verifies through one accessor** (bead
  `ley-line-open-12d305`). `checkout`'s materialiser selected `blob_bytes`
  directly and wrote whatever a row held under a blob hash into the working
  directory; a row changed under its key is now refused, the file is left as
  it was, and the reconcile reports the path and the blob hash. The four
  remaining raw readers (`tree::blob_bytes`, checkout, `splice::source_bytes`
  and CDC activation) now read through `leyline_core::source_blob` (new
  `sqlite` feature), which re-derives the key with `Ref<Blob>::verified` and
  refuses a mismatch with a typed `SourceBlobError` naming the blob and, where
  the caller knows it, the path. `task lint:source-blob-reads` (in `task ci`)
  fails on any production `SELECT` of `source_blobs.blob_bytes` outside that
  module.

- **Every op that changes state emits exactly one `daemon.<op>` event, over
  the socket and over MCP, and an op that changes nothing emits none** (bead
  `ley-line-open-851f00`). Only the control socket emitted, and only for a
  hand-kept list of op names, so a `propose`, `reparse` or `enrich` made over
  MCP reached no subscriber; `hdc_calibrate`, a writing `query` and the lazy
  schema installs of `agreement` and the HDC ops wrote without an event; and
  `snapshot` emitted `daemon.snapshot` whether or not anything changed. The
  live db's write boundary (`DaemonContext::with_write`) now compares the
  writer's row-change count and schema version before and after each write,
  and the publish boundary (`with_publish`, used by `snapshot`, `reparse`,
  `enrich` and `load`) compares the published `current_root`;
  `DaemonContext::observe_op`, around the dispatch both transports share,
  emits once per op that crossed a changing boundary. `STATE_CHANGING_OPS`
  is gone. Lazy LSP enrichment, which a `lsp_*` read queues onto the blocking
  pool, stays where it is and runs as its own `enrich` op, so the `_lsp` rows
  it lands emit `daemon.enrich`: moving it off the read path would make the
  first `lsp_*` call on an unenriched file answer nothing instead of
  answering `enriched: true` and filling on the retry. Subscribers see new
  topics (`daemon.query`, `daemon.hdc_calibrate`, `daemon.agreement`, ...)
  with the existing `{"op": <op>}` payload, and no longer see an event for
  a refused proposal or a snapshot of unchanged bytes.

## [0.25.0] — 2026-11-05

**A correctness release for daemon clients. The projection is unchanged
(`projection-v10`), so arenas carry over.** Absence is now stated, never
encoded as zero:
- `current_root` is omitted when nothing is published, with `root_published`
  on every response that carries a root and on the `daemon.sheaf.invalidate`
  event;
- arena-local nids no longer reach the wire;
- sheaf stalk hashes are parsed strictly, and an omitted hash is an explicit
  "changed" that always fires the cascade;
- a content-derived region hash (`leyline/sheaf-region/v1`) is specified, with
  Go vectors.

Clients that read 64 zeros as "no root", send empty or short stalk hashes, or
read the LSP rows' `nid` key must update (mache: `mache-997b7f`,
`mache-1c7038`).

New:
- the `leyline-cache` crate (the restriction-addressed cache, now with a
  lawful key);
- ADR-0047, the Σ amendment, which accepts the identity migrations to come
  (no identity moves in this release);
- builds that are not this tag report `0.25.0-dev+<sha>`.

The CDC `nodes` target is removed; `source-blobs` is unchanged.
`SCHEMA_VERSION` is 0.25.0, with the Go module tagged
`clients/go/leyline-schema/v0.25.0`.

### Breaking

- **Sheaf stalk hashes are parsed strictly, an omitted hash is an explicit
  "changed", and region hashes have a content-derived contract** (bead
  `ley-line-open-1c5d28`).
  - Breaking: `sheaf_set_topology`, `sheaf_update_topology` and
    `sheaf_invalidate` refuse a `hash` or `boundary_hash` that is not exactly
    64 lowercase hex digits, `""` included, with a typed `WireHashError`,
    and apply none of the request. The old parser zero-padded short input,
    truncated long input and skipped non-hex pairs, so `""`, `"aa"` and
    `"zz"` all became hashes. `boundary_hash` is now required.
  - Fixed: an omitted `hash` (or `null`) marks the region
    `StalkDigest::Changed`. Every boundary it touches fires before the XOR
    pre-filter or δ⁰ is consulted, so the cascade proceeds through it and
    nothing under-evicts. It used to become the all-zero hash, which fired
    the XOR only by accident. mache's current omit-the-hash `Invalidate`
    keeps its eviction behavior; in δ⁰ mode it now also fires the region's
    edges, since its stalk data was not refreshed either.
  - Added: the region-hash contract, `leyline/sheaf-region/v1`: a region's
    hash is the `PartitionSpec` `RowSet` fold over its members' `node_hash`
    values with `parserId` as params, and an edge's `boundary_hash` is the
    XOR of its two regions' hashes. Rust: `leyline_sheaf::region::{
    region_hash, boundary_hash, REGION_SCHEME}`; vectors with full
    preimages: `clients/go/leyline-schema/vectors/sheaf-region-v1.json`.
    Documented in `daemon.capnp` and the sheaf README.
  - `leyline_sheaf::cache::StalkHash` now has one method,
    `digest() -> StalkDigest` (`Hash([u8; 32])` or `Changed`), replacing
    `merkle_root() -> [u8; 32]`; `StalkDigest` implements it, and the
    daemon's `HashStalk` is gone (`SheafCache<StalkDigest, ()>`).

- **Arena-local nids no longer reach the daemon wire, and `TreeLeaf.mode`
  is a `GitMode`** (bead `ley-line-open-80f037`, findings F3 and F8).
  - `lsp_symbols` and `lsp_diagnostics` rows no longer carry `nid`. Each
    row carries the display `node_id` it already had; `nid` was the row's
    key inside one arena and named nothing outside it.
  - `find_callers`, `find_defs`, `find_callees`, `get_refs_map`,
    `get_defs_map`, `lsp_hover`, `lsp_symbols` and `lsp_diagnostics` render a node with no
    tree path as `{source_id}#inj@{ordinal}` as before, and now refuse a
    node whose file has no `_source` row instead of emitting its decimal
    nid as `node_id`. `lsp_hover` also propagates a path-render error it
    used to swallow. mache reads `node_id` as a path and never parsed the
    decimal form.
  - `leyline_cli_lib::tree_root::TreeLeaf.mode` is
    `leyline_cli_lib::tree::GitMode` (`Regular`, `Executable`, `Symlink`,
    `Directory`) instead of `u32`; `GitMode::from_git` is the one parse
    from the integer, and the `_tree` and checkout-index reads go through
    it. A mode git does not store can no longer reach the fold, where mode
    `0` folded exactly as a regular file. The SQL column `_tree.mode` is
    unchanged.

- **`current_root` is omitted when no root is published, on every daemon
  wire site, and a controller read error is never sent as a root** (bead
  `ley-line-open-80f037`). One rule, documented on
  `StatusResponse.rootPublished` in `daemon.capnp`, now governs the
  `status`, `reparse`, `snapshot`, `flush`, `enrich` and `load` responses
  and the `daemon.sheaf.invalidate` event: `root_published` is always
  present, and `current_root` is present exactly when it is `true`.
  - Breaking: `current_root` used to be 64 zero hex digits before the first
    publish (and after `--reset-arena`). The key is now absent instead. A
    consumer that read the zero spelling as "no root" tests
    `root_published` or the key's absence.
  - Breaking: the `daemon.sheaf.invalidate` event used to send `""` as
    `current_root` when the controller could not be read. The watcher's
    event now carries `root_error` (text) in place of `root_published` and
    `current_root`, and still delivers the invalidation. The consumer-driven
    `sheaf_invalidate` op reads the root before it touches the cache and
    fails with the controller error, leaving the cache unchanged and
    emitting nothing.
  - Additive: `rootPublished` on `ReparseResponse @9`, `SnapshotResponse
    @3`, `FlushResponse @2`, `EnrichResponse @4` and `LoadResponse @3`. Go:
    `FlushResponse.RootPublished`, `SnapshotResponse.RootPublished`, and
    `SheafInvalidatePayload.{Scope, ChangedFiles, RootPublished,
    CurrentRoot, RootError}`; `DecodeEvent` now types the
    `daemon.sheaf.invalidate` topic as well as `sheaf.invalidate`.
  - `ops::read_root_hex` returns `Option<String>` (`None` = unpublished).

### Added

- **ADR-0047: the Σ amendment** (bead `ley-line-open-619a99`). σ is indexed by
  construction: one value has one address per construction, each construction
  other than plain BLAKE3 over bytes is keyed, and addresses from different
  constructions are never compared. The ADR adds `verify(Ref, Witness)`, four
  edge kinds (Derives, Contains, Attests, Locates), a conformance table of every
  shipped identity, the never-filed axiom falsification suite, and four
  accepted identity migrations (keyed `node_hash` and `run_id`, a parser-free
  Merkle `storeRoot` replacing `treeRoot`, `lang`/`raw_kind` per occurrence,
  blob address unchanged under chunks-primary). Documentation only; no
  identity moves in this release.

- **`leyline-cache`: the restriction-addressed review cache, restored with a
  lawful key** (bead `ley-line-open-754aa1`, ADR-0031 amendment). The
  restriction cache moves from `leyline-sheaf` (`leyline_sheaf::restriction_cache`
  in v0.24.0) to a new crate, `rs/ll-open/cache`, that depends on
  `leyline-core` and `blake3` only; import it from `leyline_cache` now. Its key is now a
  `PartitionSpec` `RowSet` fold over the review's input-closure rows: each
  row is a `derive_key("leyline/restriction/v1")` address over
  length-prefixed fields, the row kind is the entry's framing, the family
  and resolution rule are the scheme
  (`leyline/restriction/call-target/token-eq/v1`,
  `leyline/restriction/public-api/token-eq/v1`), and `parserId` is the
  params. The old key joined fields with U+001F and rows with a newline,
  both of which POSIX paths can hold, and bound no `parserId` (finding
  `80f037` F5); a proptest property shows distinct row sets get distinct
  keys under the new construction and is falsified on a test-only copy of
  the old one. `FactSubstrate::from_rows` takes the `parserId` the rows were
  extracted under, and restriction keys and `whole_object_hash` return a
  `Hash`. `leyline_cache::strategy` adds one `ReviewCache` under pluggable
  `KeyStrategy`s (`NoCache`, `WholeInput`, `RestrictionKey`), the interface
  the daemon wiring (`ley-line-open-69305e`) calls. `task cache:ablation`
  replays recent git history through those arms and through `SheafCache` in
  heuristic and δ⁰ modes. On 60 commits the restriction key hits 94.0% of
  10,464 lookups (an oracle ceiling of 94.26%: 601 answers changed) with 0
  false skips, and the whole-input key hits 0%; the `SheafCache` numbers are
  in its own entry below. A closure-mutation test drops each closure row in
  turn and shows the cache going unsound, which is the evidence the closure
  is complete. The hit rate was measured with a test-layer container
  identity on a narrow review family; `ley-line-open-1b4dee` reruns it on
  production identities and more families.

### Changed

- **A build that is not the tagged release reports `X.Y.Z-dev+<shortsha>`,
  so it can no longer pass for the release** (bead `ley-line-open-5139a3`).
  `leyline --version`, the `leyline_version` op's `binary_version`, MCP
  `serverInfo.version`, the `leyline self` user agent and the arena owner
  record's `leyline_version` all carry `daemon::version::BINARY_VERSION`.
  It is the bare crate version only when `LEYLINE_RELEASE_VERSION` names it,
  which `release.yml` sets from the pushed tag for the binary and image
  builds; a value naming another version fails the build. Every other build
  appends `-dev+<12-hex shortsha>`, plus `.dirty` when tracked files differ
  from `HEAD`, or `-dev+unknown` without git. The suffix comes from git and
  that variable, never the clock, so one revision reports one version.
  - `daemon::version::RELEASE_VERSION` is the bare release line;
    `compatibility.json`, `server.json` and `leyline self update`'s
    downgrade check use it, so the committed artifacts do not vary per
    commit.
  - `tools/cli_smoke.sh` requires the dev form when `EXPECT_VERSION` is
    unset (the `ci` and dry-run smokes) and the exact bare version when it
    is set; `release.yml` sets it to the tag.
  - A consumer pinning an exact version (mache's `leyline --version` check)
    now sees a dev build as unequal to the release.

- **`SheafCache` is documented and tested as advisory: a region it keeps is
  a candidate for reuse, not a valid value** (bead `ley-line-open-f04610`).
  On the 60-commit `task cache:ablation` replay (10,751 lookups, 617 changed
  values) the heuristic mode kept 154 stale values at a 67.9% hit rate, the
  δ⁰ mode kept 201 at 79.3%, and `leyline-cache`'s `RestrictionKey` kept 0
  at 94.0%. Every stale value belongs to a function whose bytes did not
  change and whose value moved through a fact no region owns: a def of a
  called token elsewhere in the corpus, or an import edit. No shipped
  consumer serves a value on the cache's say-so: the daemon's cache holds
  `()`, `sheaf_invalidate` returns regions to recompute, and mache only
  widens its own evictions with the list. The `sheaf_restriction_replay`
  bench's δ⁰ arm now builds stalks with an interface digest in the
  agreement coordinates and a body digest in the projected-away ones, the
  layout mache pushes; its first version derived every coordinate from a
  byte hash and could not separate the two modes. A regression test shrunk
  from the replay pins one stale keep and the restriction key's recompute of
  it, and asserts the advisory statement in the `cache` module doc and the
  sheaf README.

### Fixed

- **Identity hardening: absence is stated, not encoded as zero, and the
  fold laws are checked as properties** (bead `ley-line-open-80f037`,
  findings F3, F8, F9 and F10 of `ley-line-open-619a99`).
  - `status` adds `root_published` (`StatusResponse.rootPublished @12`,
    additive; Go `StatusResponse.RootPublished`). While it is `false`,
    `current_root` is the 64-zero sentinel of the control block, which
    `daemon.capnp` now documents. `Controller::published_root()` returns
    `None` for that sentinel, and the daemon's freshness check uses it.
  - `leyline daemon --reset-arena` fails if it cannot open the controller
    or zero its root. It used to discard the error and could then warm-start
    from the root it was asked to reset.
  - A head that stamps only one of `treeRoot` and `parserId` is malformed:
    `verify-head` and the chaining parse refuse it instead of reading it as
    a pre-ADR-0040 head, and the head writer refuses to produce one.
  - The interning tables (`names`, `kinds`, `dirs`, `files`) are
    append-only in the database: triggers abort any DELETE and any UPDATE
    that changes a row's id, so a `file_id` can no longer be reused to
    re-bind a dead file's nid range. A rename (same id) still works. Arenas
    gain the triggers on their next schema pass.
  - proptest properties cover `PartitionSpec` injectivity (ordered domain)
    and set canonicality (set domains), and `treeRoot` permutation
    invariance and sensitivity to one path byte, one content byte, one mode
    and one path boundary, over paths holding `/`, 0x1f and newline.
  - The malformed-`parentHash`-as-ZERO read (F3, first site) was already
    closed by the v2 head claim (`ley-line-open-b68fa6`), whose test
    `a_malformed_hash_field_is_an_error` covers it.

### Removed

- **The CDC `nodes` target** (bead `ley-line-open-afa952`). CDC indexes
  `source_blobs` only. The per-node target measured +21% database size for
  1.9 MB of dedup on a real mache projection (bead `ley-line-open-baa57f`:
  every leaf sat below the 8 KiB chunking floor). Removed with it:
  `leyline_fs::chunked` (`content_manifest`, `content_manifest_meta`,
  `content_generation`, the `nodes` generation triggers,
  `WITNESS_FRESH_PREDICATE`, chunked graph reads and incremental write
  refresh), `activate_chunked_content*`, `ActivationReport`,
  `ActivationProgress`, `cmd_daemon::CdcActivationReport`,
  `cmd_cdc::*_source_blobs*` (the source_blobs functions now carry the plain
  names), `cdc enable --target`, the execution daemon's `--cdc-target`, the
  `nodes` value of the daemon's `--cdc-target` (now default `source-blobs`;
  `nodes` is refused), `BlobActivationReport::stranded_nodes_manifest_rows`
  and `GcReport::reaped_manifest_rows`/`reaped_manifest_nodes`, and the
  `cdc_storage_bound` and `cdc_churn` examples. `DaemonOptions::cdc` is a
  `bool`. `leyline cdc enable --db x.db` now activates `source_blobs`; mache's
  `daemon --cdc --cdc-target source-blobs` spawn is unchanged.
  `SqliteGraphAdapter` reads always serve `nodes.record`. A database activated
  under the old target keeps its node-manifest tables; nothing reads them,
  `leyline cdc gc` collects the chunks only they referenced, and
  `daemon --reset-arena` rebuilds without them.

## [0.24.0] — 2026-11-04

**Upgrade if you sign heads; reparse every arena.** A signed head now attests
`treeRoot` and `parserId`, so a signature can no longer be carried onto a
rewritten tree. Heads signed by v0.23.0 or earlier must be re-signed. Arenas
move from `projection-v9` to `projection-v10` and need a cold reparse. On
17c271's pinned kibana slice the arena drops from 1,030.1 MiB to 790.4 MiB
(29.8x to 22.8x source), and peak parse RSS from 4.09 GB to 3.88 GB.
`node_hash` and `Head.rootHash` are unchanged. SQL consumers that read
`node_hash` from `_ast`, `node_refs` or `node_defs` read it through the new
`v_*_hash` views or join `node_content` (mache: `mache-99324b`). Empty files
are now handled on every path. `SCHEMA_VERSION` is 0.24.0, and the Go module
is tagged `clients/go/leyline-schema/v0.24.0` (`Head.parentDigest` added).

### Security

- **A signed `Head` now attests its `treeRoot`, `parserId` and the previous
  head's claim** (bead `ley-line-open-b68fa6`). The head digest was
  `BLAKE3_derive_key("leyline head digest v1", generation ‖ rootHash ‖ parentHash)`,
  so a signed head whose `treeRoot` or `parserId` was rewritten after signing
  verified as `Valid`, although ADR-0040 names `treeRoot` as the root that
  signatures cite. The digest is now v2,
  `BLAKE3_derive_key("leyline head digest v2", generation ‖ rootHash ‖ parentHash ‖ treeRoot ‖ parserId ‖ P)`,
  where `P` is `0x00`, or `0x01 ‖ parentDigest` when the new
  `Head.parentDigest` field names the previous head's v2 digest. `parentHash`
  alone names only the previous run's segments, which a no-op rerun makes
  equal across arenas. The digest is computed over a `HeadClaim` that cannot
  be built without a stamped `treeRoot` and `parserId`: a head without them is
  refused rather than signed, and a signature on one verifies as `Invalid`.
  `leyline verify-head` checks the signature before it compares the stamped
  `treeRoot` with the arena. With `LEYLINE_HEAD_TRUSTED_KEYS` set it refuses an
  unsigned head, so stripping the signature and rewriting the head and arena
  together no longer passes. With no trust set it refuses when
  `LEYLINE_HEAD_REQUIRE_SIGNATURE` is set, and otherwise prints
  `signature=not-checked`; its success line now always names the signature
  verdict. `manifestRoot`, `hierarchyId` and `logicalRoot` do not exist yet and
  are not bound.

### Breaking

- **projection-v10: the occurrence tables point at their subtree by
  `content_id`** (bead `ley-line-open-738dd9`). `_ast.node_hash`,
  `node_refs.node_hash` and `node_defs.node_hash` (a 32-byte BLOB on every
  occurrence) become `content_id INTEGER REFERENCES node_content(content_id)`,
  and `idx_ast_node_hash` becomes `idx_ast_content` on `_ast(content_id)`.
  `node_content.node_hash` stays the identity, stored once per distinct
  subtree; `content_id` stays arena-local and never leaves the database. The
  read-only views `v_ast_hash`, `v_node_refs_hash` and `v_node_defs_hash` carry
  the v9 column sets, `node_hash` included, so a v9 read runs unchanged against
  the view; on the right of a `LEFT JOIN`, join `node_content` on `content_id`
  instead (TABLE_CONTRACT gives the rewrites). `_cfg` keeps its `node_hash`
  key. On this repository's `rs/` tree a cold parse goes from 321.19 MiB to
  243.44 MiB (26.2x to 19.9x source): `_ast` 76.75 to 39.88, its hash index
  55.06 to 18.25, `node_refs` 11.13 to 7.81, `node_defs` 2.81 to 2.06. The
  `_ast`, `node_content`, edge, def, ref and def-to-ref join sets are
  unchanged by hash (each `EXCEPT` of the v9 and v10 arenas is empty both
  ways), and `node_hash` and `Head.rootHash` are byte-identical. `treeRoot`
  moves only because `parserId` folds the projection label, as at every bump:
  the v10 arena's `_tree` recomputed under the v9 `parserId` gives the v9
  `treeRoot`. A `projection-v9` arena is refused at parse open.

- **Head digest v1 is removed; heads signed by an earlier release must be
  re-signed** (bead `ley-line-open-b68fa6`). A v1 signature does not verify
  under v2, so with `LEYLINE_HEAD_TRUSTED_KEYS` set a parse refuses to chain
  onto a head signed by v0.23.0 or earlier, and `leyline verify-head` refuses
  it. Delete `${db}.head.capnp` and reparse with `LEYLINE_HEAD_SIGNING_KEY`
  set to write a v2-signed head. Unsigned heads still chain. Rolling back
  fails closed: an older binary with a trust set refuses a v2-signed head,
  because it recomputes the v1 digest. `leyline verify-head` with a trust set
  now refuses an unsigned head, and its success line gains
  `signature=<verified|not-checked (...)>`. In `leyline-core`,
  `head_digest(generation, root, parent)` is now `head_digest(&HeadClaim)` and
  `HEAD_DIGEST_CONTEXT` is `"leyline head digest v2"`; in `leyline-sign`,
  `verify_head(generation, root, parent, signature, kid, trusted)` is now
  `verify_head(Option<&HeadClaim>, signature, kid, trusted)`. `Head` gains the
  additive field `parentDigest @9` (Go bindings regenerated).

### Fixed

- **A range read of the empty blob returns 0 bytes** (bead
  `ley-line-open-bc7df6`). `leyline_fs::blob_chunked::read_blob_range`
  refused BLAKE3("") with "no chunk manifest" although the empty blob tiles as
  zero spans and `has_blob_chunked` already reads it as complete, so an empty
  file in a `source_blobs`-activated arena could not be read through the CDC
  target. It now reads back as 0 bytes for any range; any other blob without
  a manifest is still refused. Empty files are now pinned end to end: propose
  (create, replace to and from empty, delete and recreate), `read_source`
  (`content: ""`, present on the wire), the cold parse and reparse in Go, Rust,
  Python and TypeScript, CDC activation and GC, checkout materialize, ingest
  and conflict, the three-way merge with an empty side, `treeRoot` (an empty
  file and an empty directory at one path give different roots), and the NFS
  host mount (read, `st_size` 0, truncate to empty, a zero-length write, an
  editor's save of an empty buffer).

## [0.23.0] — 2026-11-04

**For Go clients of the daemon, and for anyone building with `mount`.** The
wire change is additive: `status` gains `source_root`, and the Go module
`clients/go/leyline-schema/v0.23.0` ships JSON types for `read_source` and
`propose`, so a client such as mache can drop its own mirror. The projection
is unchanged from v0.22.0 (`projection-v9`); arenas carry over. The breaking
change is build-time only: `--features mount` no longer pulls in FUSE, and a
Linux build that mounts on the default backend needs `--features fuse`.
`SCHEMA_VERSION` is 0.23.0.

### Breaking

- **`mount` is the NFS host mount alone; FUSE is the new `fuse` feature**
  (bead `ley-line-open-9d4712`). `leyline-cli --features mount` (and
  `leyline-storefs --features mount`) now builds the loopback NFS server
  without fuser: the binary links no libfuse-t or libfuse, needs no
  `PKG_CONFIG_PATH`, and launches on a Mac without fuse-t. `--features fuse`
  (which implies `mount`) adds `--backend fuse` and its libfuse link, and
  `full` includes it, so `task install:full+mount` builds what it did. A
  build without `fuse` refuses `--backend fuse` before making the
  mountpoint, naming the feature. The default backend is unchanged: NFS on
  macOS, FUSE elsewhere — so a Linux `mount`-only build mounts only with
  `--backend nfs`; build Linux mounts with `--features fuse` to keep the
  default working.

### Added

- **`status` reports the daemon's `--source` directory as `source_root`**
  (bead `ley-line-open-246526`). A `propose`'s and a `read_source`'s paths
  are relative to that tree, so a client attached to a daemon it did not
  start reads the root from `status` instead of from the arena's owner
  sentinel. The value is canonical (symlinks resolved, the spelling the
  owner sentinel records); the field is absent when the daemon runs without
  `--source`. Additive: Cap'n Proto `StatusResponse.sourceRoot @11`, and the
  Go `daemon/wire` `StatusResponse.SourceRoot`. A JSON decoder that rejects
  unknown fields must allow `source_root`.

- **Go `daemon/wire` types for `read_source` and `propose`** (bead
  `ley-line-open-247489`). `clients/go/leyline-schema/daemon/wire` exports
  `ReadSourceResponse`, `ProposedWrite`, `ProposeResponse`,
  `ProposalRefusal` (with `other`), `StaleRefusal`, `PathHash` and
  `LineRange`, and the `WriteKind` and `RefusalReason` wire spellings as
  constants (`aliases_existing` included), so a Go client decodes the UDS's
  capnp-json without its own mirror. The daemon protocol fixtures decode
  strictly into these types, and a test ties the constants to every
  enumerant of the generated Cap'n Proto enums. A refused proposal carries
  `error` beside `refusal`: decide on `ok` and `refusal`, not on `error`.

## [0.22.0] — 2026-11-04

**Projection-breaking; the wire change is additive.** Arenas move from
`projection-v7` to `projection-v9`: an older arena is refused at parse open,
so rebuild it with a cold reparse. On the kibana slice the arena shrinks
from 66.0x to 29.8x source, and `node_hash` and `Head.rootHash` are
byte-identical across the change. SQL consumers that read `capnp_blobs`,
`_ast_blob`, or `node_child` on the right side of a `LEFT JOIN` must move
(mache: `node_edge`). A daemon with a checkout now refuses a create that its
file system folds onto an existing entry, with the new refusal reason
`aliases_existing`; propose clients should map it. `SCHEMA_VERSION` is
0.22.0 and the Go module is tagged `clients/go/leyline-schema/v0.22.0`.

### Breaking

- **projection-v9: the merkle-AST edges are interned** (bead
  `ley-line-open-9b7d28`). `node_content` gains `content_id INTEGER PRIMARY
  KEY` (arena-local; not an identity) and keeps `node_hash` as `NOT NULL
  UNIQUE`. The edges move to `node_edge (parent_id, ordinal, child_id,
  field)`, `WITHOUT ROWID`, keyed on content ids instead of two 32-byte
  hashes per edge. `node_child` is now a read-only VIEW with the v8
  columns, so v8 reads run unchanged; on the right side of a `LEFT JOIN`,
  read `node_edge` instead (TABLE_CONTRACT gives the SQL). On bead
  `ley-line-open-17c271`'s kibana slice the edges go from 515.2 MB
  (`node_child` + its autoindex) to 72.9 MB, the arena from 1,471.1 MB to
  1,030.1 MB (42.5x to 29.8x source), and peak parse RSS from 4.58 GB to
  4.09 GB; the edge set is unchanged by hash (4,346,013 rows, an `EXCEPT`
  of the two arenas is empty both ways). On this repository's `rs/` tree:
  168.4 MB to 23.7 MB. No identity moves: `node_hash` and `Head.rootHash`
  are byte-identical. A `projection-v8` arena is refused at parse open.

- **projection-v8: the pointer store leaves the projection** (ADR-0040 D5,
  bead `ley-line-open-f30fdf`). `capnp_blobs` (one canonical `AstNodeList`
  blob per file) and `_ast_blob` (`file_id → blob_hash`) are no longer
  created or written. They were the second stored copy of the syntax tree
  and had no reader in LLO or mache. On the kibana slice bead
  `ley-line-open-17c271` pins (8,000 `.ts` files, 36.3 MB of source), a cold
  parse goes from 2,284.6 MB to 1,471.1 MB (66.0x to 42.5x source); peak
  RSS is unchanged (4.53 GB before, 4.58 GB after). A `projection-v7` arena
  is refused at parse open; rebuild it with a cold reparse. No identity
  moves: `Head.rootHash` folds the segment files, and the kibana parse
  writes byte-identical `.ast.capnp` and `.source.capnp` segments and the
  same `rootHash` before and after. `parserId` and `treeRoot` move once
  because `parserId` folds the projection label. Nothing produces the
  `AstNodeList` struct any more; it leaves the published schema at the next
  schema release (bead `ley-line-open-438772`). The dead
  `daemon::granularity_router` (no caller; it recommended reads from
  `capnp_blobs`) and `leyline_schema::FileKey::FileId` (whose only table was
  `_ast_blob`) are removed. ADR-0026 is amended.

### Added

- **A property test gates merge commutativity** (bead
  `ley-line-open-238c85`). Two stale proposals whose edits are disjoint in
  their shared base were suspected of landing different bytes depending on
  arrival order, through Myers re-alignment on repeated lines. Over 10,000
  cases on a two-line alphabet (fixed seed `0x238c85`), both orders always
  agree: the same bytes, or a refusal in both. The test stays as a
  regression gate. ADR-0045 T5 now states the rule over bytes: a merge keeps
  what both sides' bytes determine, so on a repeated line two edits disjoint
  in base coordinates can align to one (for the base `a\na\n`, deleting
  either line proposes `a\n`, and the merge lands `a\n`).

- **The propose wire gains the refusal reason `aliases_existing` and
  `ProposalRefusal.other`** (bead `ley-line-open-23a26c`). A daemon with a
  checkout refuses a create that its file system folds onto another entry.
  `refusal.reason` is `aliases_existing` (Cap'n Proto `RefusalReason`
  ordinal 17), `refusal.path` names the created path, and the new
  `refusal.other` names the entry it aliases. `other` is also set for
  `path_conflict`, where it names the file the created path is under. Propose
  clients (mache's write path among them) should map the new reason. A
  client that does not know it still reads `ok: false`: an unknown ordinal
  or reason string is a refusal, never a success
  (`clients/go/leyline-schema/daemon/aliases_existing_test.go`). A JSON
  decoder that rejects unknown fields fails on `other`, so it must allow it.

### Changed

- **CHANGELOG entries are fragments, one file per change** (bead
  `ley-line-open-465ce2`). A change adds `changes/<bead-id>.md` naming its
  section on the first line instead of editing `CHANGELOG.md`, so two PRs no
  longer conflict on the `[Unreleased]` block and force each other to rebase
  and rerun CI. `tools/bump_release_version.sh` assembles the fragments into
  the release's section, Security first, and deletes them;
  `task lint:changelog-fragments`, run by `task ci`, checks their names,
  sections, and text, and `tools/test_changelog_fragments.sh` proves two
  PRs' fragments merge in either order and assemble identically.
  `task release:hypervisor:record` now builds in `rs/target-hypervisor`, so
  it runs beside `task ci` instead of contending for `rs/target`.

### Fixed

- **A checkout no longer splits from `_tree` through path aliasing** (bead
  `ley-line-open-23a26c`). `_tree` paths are byte-distinct, but the default
  APFS volume folds case and Unicode normalization. Creating `Readme.md`
  beside `README.md`, or NFD `é.txt` beside NFC `é.txt`, was accepted as a
  second store entry for one file on disk: the directory kept the first
  file's bytes, `_tree` held both paths, and `_checkout_conflict` recorded a
  conflict that no edit could clear, across restarts. A daemon (or storefs
  mount) with a checkout now refuses such a create before it commits, with
  the new refusal reason `aliases_existing`, naming the created path
  (`path`) and the entry it aliases (`other`). Folding is probed on the
  checkout's directory, not assumed from the platform, and a case-only
  rename (delete and create in one proposal) still lands. ADR-0043 R3 and
  `docs/TABLE_CONTRACT.md` record the policy. The daemon wire gains the
  `RefusalReason` enumerant `aliasesExisting` and the
  `ProposalRefusal.other` field (also set for `path_conflict`); both are
  additive, the Go bindings are regenerated, and `SCHEMA_VERSION` moves to
  0.22.0.

## [0.21.1] — 2026-11-02

**Security:** on the native tier, a run whose grant named a Graph workspace
started without that workspace, and its receipt still listed the
workspace's `graphRoot` as an input. The native backend now refuses such a
run `UnsupportedBackend` before spawning the worker. Upgrade from v0.21.0 if
you grant workspaces to native runs.

This patch also fixes a completion race that made `cleanup` of a crashed run
report the worker's exit error, adds the execution/v1 conformance matrix
across native nono and embedded libkrun, and adds a `task ci` gate on the
Apache-2.0/AGPL license direction. The public schema is unchanged:
`SCHEMA_VERSION` stays `0.21.0`.

### Security

- **The native tier refuses a workspace grant it cannot serve** (bead
  `ley-line-open-f8ebcf`). `NativeWorkerBackend` has no workspace share, and
  it started a run whose grant named a Graph workspace anyway: the workload
  ran without the workspace while the receipt listed the workspace's
  `graphRoot` as an input. It now refuses the run `UnsupportedBackend`,
  naming the workspace, before the worker is spawned, as the microVM tier
  does when it has no share provider.

### Fixed

- **Cleaning up a failed run no longer reports the run's failure as the
  cleanup's** (bead `ley-line-open-f8ebcf`). Both worker backends published
  a run's completion before dropping it from their active table, so a
  `cleanup` that followed an observed completion could still find the run
  active, collect the supervisor's result, and fail with the worker's own
  exit error. On a loaded Linux host this failed `cleanup` of a crashed run in
  about one run in three.
  The run is now retired and its completion published in one step.

### Added

- `task lint:license-direction`, run by `task ci`, enforces the README's
  Apache-2.0/AGPL carveout: every workspace crate declares `Apache-2.0` or
  `AGPL-3.0-or-later`, and no Apache-2.0 crate reaches an AGPL crate through
  normal or build dependencies, direct or transitive, under any feature.
  `tools/test_license_direction.sh` proves it fails on inverted fixtures
  (`ley-line-open-4392a2`).
- **The execution/v1 conformance matrix** (bead `ley-line-open-f8ebcf`):
  one set of rows run against native nono and embedded libkrun with real
  workers and real guests, covering read-only capabilities and status,
  identical refusal codes, success, failure, cancellation and crash recovery
  with bound receipts, denial of undeclared host paths and the daemon's
  arena, workspace refusal, Graph I/O through the mediated share, and no
  `krunvm` or Taskfile subprocess. Rows the host cannot run print
  `SKIPPED (NOT a pass)`; `LEYLINE_REQUIRE_HYPERVISOR=1` and
  `LEYLINE_REQUIRE_SANDBOX=1` make that a failure. Documented in
  `rs/ll-open/runtime/README.md`.
- **Transport receipt parity** (`cli-lib/tests/execution_transport_parity.rs`):
  one request through the Rust handler, the daemon socket, the `leyline
  execution` command line and MCP gives the same lifecycle and receipt.

### Changed

- **`cmd_execution`** exposes `request`, `respond` and `run` over
  `ExecutionCommands` in place of one function per operation. `run` is what
  `leyline execution` dispatches; `respond` returns the daemon's reply that
  `run` prints.

## [0.21.0] — 2026-10-26

**Security:** on the microVM tier, a grant declaring any `confinement/v1`
§4 listener published every port the guest listened on, on every host
interface. libkrun patch 0008 makes the port map the complete list: an
undeclared listen fails in the guest with `EACCES`, and a declared one is
bound on loopback. Upgrade from any earlier release that grants §4 ports.

Many agents, one store. The store is a git-shaped tree that holds any bytes
with git modes, symlinks and empty directories, and a save whose base moved
merges three ways with what landed since it was read. Agents work through an
ordinary filesystem: a libkrun microVM over the store-backed share, or the
host mount, which now serves the same storefs core. A guest write costs one
coalesced publish and one full flush (~17–22 ms, from ~15 s), and build
output never enters the store. On the host NFS mount, a save made from an
older read is refused `ESTALE` instead of silently replacing another
process's edit.

The execution tier hardens for cloister and notme: `leyline-sign` verifies
notme certificates; `leyline execution-daemon` installs a real evidence
verifier; the native tier's confinement is proven at the kernel;
confinement/v1 `port` and `network.connectLocal` take lists; a run carries
OCI resource limits; the release ships the macOS microVM worker signed with
the hypervisor entitlement, and a hypervisor-suite receipt gates tagging;
the execution/v1 schema is published as release assets.

`SCHEMA_VERSION` moves to 0.21.0 with a
matching `clients/go/leyline-schema/v0.21.0` tag. Crates are not published
to crates.io for this release.

Breaking changes downstream must absorb:

- **Projection v7.** `_tree (path, mode, blob_hash, mtime, size)` lists every
  entry the store holds, explicit directories included; `_source` lists only
  the files the parse projects; `_parse_diagnostics` names each file that did
  not parse cleanly. A v6 arena is refused at parse open and rebuilt cold.
- **The `propose` wire.** `base` is required (a blob hash, `"any"` or
  `"absent"`); `kind` is `replace`, `create`, `delete`, `mkdir` or `rmdir`;
  `mode` is `100644`, `100755` or `120000`. A clean three-way merge answers
  `merged`; overlapping edits refuse `stale` with `conflicts` as 0-based,
  half-open line ranges. New refusal reasons `exists`, `not_empty`,
  `not_a_directory`, `is_a_directory`; `syntax`, `no_language` and
  `no_stored_blob` are never sent.
- **The host mount** serves the store's plain files through storefs; the
  syntax-node directory view and `leyline serve --language` are removed. The
  macOS NFS mount is refused below Tahoe 26.7 and Sequoia 15.8 (Apple
  NFS-client CVE-2026-43686 and CVE-2026-84549).
- **`leyline-runtime`** has no `vmm` feature and links no libkrun; the
  microVM worker is the unpublished `leyline-krun-worker` crate.
- **execution/v1:** a workspace grant whose `expectedGeneration` is nonzero is
  refused before the run starts. `ResourceLimits` is OCI `linux.resources`
  (`memory.limit`, `cpu.quota`/`cpu.period`, `pids.limit`); `memoryBytes` and
  `cpuMillis` are removed and refused by name, and clients check
  `cloister/execution/v1/resource-limits` version `2` before `start`.
- **`treeRoot`** covers modes and empty directories, so a cloister grant whose
  `graphRoot` predates ADR-0045 over such a tree no longer matches; re-derive
  it from the daemon's `read_source` `tree_root`.
- **Derived paths** (`target/`, `node_modules/`, `.venv/`, `.git/`, `._*`,
  `.gitignore` matches) are never proposals; they live in per-run or
  per-mount-session scratch.

### Security

- **The microVM tier publishes exactly the declared §4 listeners, on
  loopback** (bead `ley-line-open-7d4d45`). A grant declaring one or more
  `confinement/v1` §4 listeners on the libkrun tier published EVERY port the
  guest listened on, on every host interface. libkrun's TSI port map renamed
  ports and limited none — an unmapped guest listen was bound at the guest's
  requested address — and on macOS the VMM's Seatbelt profile grants
  `network-bind` for all ports once one is granted, so nothing else stood in
  the way. LLO libkrun patch 0008 makes a configured map the complete list:
  an undeclared listen fails in the guest with `EACCES`, and a declared one
  is bound on `127.0.0.1`/`::1`, which is what §4 means without an
  `address`. Found by the new live-guest test
  `every_declared_guest_listener_is_reachable_and_an_undeclared_one_is_not`.
  Linux confines the VMM per port with Landlock, so the undeclared-port half
  did not reach Linux; the loopback half did.

### Changed

- **Crates are published by hand, never by a tag** (bead
  `ley-line-open-0fadab`). `.github/workflows/publish-crates.yml` runs on
  `workflow_dispatch` with a release tag input instead of on every `v*` tag
  push, so tagging v0.21.0 publishes binaries and the image only. Publishing
  crates resumes as a deliberate run (bead `ley-line-open-c3e8c6`).
- **Breaking: execution/v1 resource limits are OCI `linux.resources`**
  (bead `ley-line-open-da36d2`, ADR-0035 "OCI resources on execution/v1").
  `ResourceLimits` is now `{wallTimeMs @0, outputBytes @1, memory @2
  {limit}, cpu @3 {quota, period}, pids @4 {limit}}`: OCI `memory.limit`
  (bytes), `cpu.quota`/`cpu.period` (microseconds) and `pids.limit`.
  `memoryBytes` and `cpuMillis` are removed; `cpuMillis` was documented as
  cumulative CPU time and read as vCPUs × 1000. Zero means no ceiling. The
  change is in place in v1 (pre-1.0, by decision); the README records the
  exception to its append-only rule. `EnforcedCeilings` is one mechanism per
  field (`wallTime`, `outputBytes`, `memory`, `cpu`, `pids`; `vcpus` is
  gone), and `CeilingMechanism` gains `cgroup`. An old producer is refused,
  never read as "no ceiling": the JSON carrier refuses `memoryBytes`,
  `cpuMillis` and any other unknown key in `requestedLimits` or `limits` by
  name, and a binary `ResourceLimits` in the old layout (four data words, no
  pointers) with a nonzero `memoryBytes`, `cpuMillis` or `outputBytes` is
  refused naming that field, as is any nonzero data word past those the
  reader knows. An old daemon cannot refuse a new client, so
  `llo_execution_capabilities` now advertises
  `cloister/execution/v1/resource-limits` at version `2`, and a client must
  check it before `start`. Consumers that generate from `execution.capnp` or
  vendor `execution-tools.json` and `canonical-run.json` must regenerate.
- **Breaking: every ceiling is enforced or refused by name, per tier**
  (bead `ley-line-open-da36d2`). The microVM tier sizes the guest from
  `memory.limit` (whole MiB) and `cpu.quota / cpu.period` (whole vCPUs) and
  requires both; it refuses `pids.limit`. The native tier on Linux enforces
  memory, CPU bandwidth and pids through a delegated cgroup v2 directory,
  `execution-daemon --cgroup-root <dir>`: each run gets its own cgroup
  (`memory.max` with `memory.swap.max=0` and `memory.oom.group=1`,
  `cpu.max`, `pids.max`), the worker is placed in it before it reads its
  request, and teardown is `cgroup.kill`. Without the flag, and on macOS
  (where `setrlimit(RLIMIT_AS)` fails and is the `RLIMIT_RSS` alias), the
  native tier enforces the wall clock only and refuses the rest.
  `outputBytes` is refused everywhere. Backends check in `start` as well as
  the service, so `NativeWorkerBackend::start` no longer accepts a memory
  ceiling it never applied. Rust API: `SchemaLimits` is removed
  (`SchemaIntent.requested_limits` is `ResourceLimits`); `ResourceLimits`
  replaces `vcpus`/`memory_mib` with `memory`/`cpu`/`pids`/`output_bytes`;
  new `MemoryLimits`, `CpuLimits`, `PidsLimits`, `backends::cgroup`,
  `NativeWorkerBackend::with_cgroup_root`.
- **A run is held to the grant's limits, not the spec's request** (bead
  `ley-line-open-da36d2`). `authorize` checked that `RunGrant.limits`
  narrows `RunSpec.requestedLimits` and the resolver then built the run from
  the request, so a grant narrowing memory from 1 GiB to 512 MiB ran at
  1 GiB. `AuthorizedExecution.limits` carries the grant's ceilings and
  `CatalogResolver` uses them.
- **A binary-only release refuses a changed schema-spec contract**
  (bead `ley-line-open-da36d2`). `tools/verify_release_version.sh` now also
  compares the schema-spec IDL and conformance vectors with the reused
  schema tag, so the release carrying this change must publish a new
  `SCHEMA_VERSION`. `task runtime:test:cgroup` (in `task ci`) runs the
  cgroup tests against a real kernel on Linux, delegating a cgroup with
  sudo; it skips on macOS.
- **The execution/v1 operation names are written once** (bead
  `ley-line-open-6d811a`). `BASE_OP_NAMES` (`daemon::wire`) and the
  `execution` cloister group (`daemon::mcp`) each carried a hand-typed copy
  of the eight `llo_execution_*` names, with `provision` and `status`
  transposed relative to `execution_contract::OP_NAMES` and the generated
  `execution-tools.json`. Both lists are read as sets, so no dispatch or
  routing was wrong. Both are now taken from `execution_contract::OP_NAMES`:
  `BASE_OP_NAMES` splices it at compile time, the cloister group copies it.
  `server.json`'s `execution` group lists `upstreamNames` in the contract's
  order; the field is a set, and consumers resolve it by name.
- **Breaking: build output and tool state are never proposals** (bead
  `ley-line-open-39998b`, ADR-0045 T9). In a guest run's share and on the
  host mount, a path the store does not hold is derived when a directory
  component is `target`, `node_modules`, `__pycache__`, `__pypackages__`,
  `venv`, `.venv` or `.git`, when it is a macOS metadata file (`._*`,
  `.DS_Store`, bead `8d6a8a`), when a `.gitignore` rule matches it, or when
  its parent is derived. Derived paths live in a scratch directory per run
  (per mount session) outside the store, its tree root and the checkout,
  and are removed with it; a path the store holds stays a proposal. A
  `cargo build` in the guest no longer lands its artifacts in the store:
  300 build files took 3.9 ms each through the share, where an accepted
  proposal takes ~47 ms. Scratch is limited (`ENOSPC` past 16 GiB),
  confined (`openat` with `O_NOFOLLOW` beneath its root), and carries no
  durability. A directory renamed between a derived and an authored path is
  `EXDEV`. `storefs::Options` gains `derived`; `leyline-storefs` takes
  `ignore` and an unconditional `libc` dependency.

- **A proposal issues one full flush: its `live.db` commit** (bead
  `ley-line-open-98d0c3`, ADR-0041 amendment 2026-10-23). The daemon's
  `live.db` connection sets `fullfsync` and `checkpoint_fullfsync`, so on
  macOS the commit that acknowledges a proposal reaches past the drive's
  cache (it was plain `fsync(2)`, which stops at it). The checkout file,
  its directory, the Σ head and its directory, each flushed with
  `F_FULLFSYNC` before, are ordered with `F_BARRIERFSYNC`: a file's bytes
  before its rename, the rename before the `_checkout_index` row that
  records it. Reconcile advances the index in one transaction after every
  write, committed without a sync of its own. A power loss can roll the
  checkout or the head back to its predecessor; the next reconcile or
  parse brings it forward from the durable rows.

- **Breaking: a proposal is published by the daemon's publisher, not
  inline** (bead `ley-line-open-8c8ded`, ADR-0041 amendment 2026-10-22).
  `propose` and storefs's FLUSH reply once the proposal is committed to
  `live.db` and request a publish; the publisher coalesces every proposal
  landed before it runs. Out-of-process arena readers see a proposal after
  that publish; `snapshot` publishes on demand. A publish no longer holds
  the writer: it reads one committed state through the reader pool under a
  single-publisher lock, which `load` also takes. `propose` no longer
  reports a publish failure in `post_commit_error`. storefs's
  `Store::publish` is now `Store::request_publish` and cannot fail.
- **The arena keeps its size while the image fits a buffer, and grows
  with a quarter of headroom** (bead `ley-line-open-8c8ded`). Before, any
  growth after a resize rewrote the whole arena; on a 1.3 GB store that
  was a new 2.6 GB file per proposal.
- **A grown arena the image does not justify, or the disk cannot hold, is
  refused** (bead `ley-line-open-8c8ded`). `leyline_core::write_grown_arena`
  returns a typed `GrowRefused` before creating any file when the target
  exceeds `max_grown_arena_size` (two buffers of twice the image plus 1 MiB)
  or the filesystem's free space less 1 GiB. A sizing mutant had made a grow
  test write a 3.8 TB sparse arena (152 GB on disk).
- **`current_root` hashes across cores** (bead `ley-line-open-8c8ded`):
  `blake3::Hasher::update_rayon`, the same bytes as before.
- **Breaking: the microVM worker is its own crate; `leyline-runtime` has no
  libkrun and no `vmm` feature** (bead `ley-line-open-395e43`). The
  `leyline-krun-worker` binary, the libkrun API (`api::LinkedKrunApi`,
  `KrunApi`, `prepare_vm`, `PreparedVm`, `DynFileSystem`, `virtio_fs`), the
  share device (`ShareFs`) and the VM half of the worker
  (`execute_with_ready`) move to the unpublished `leyline-krun-worker` crate
  (`rs/ll-open/krun-worker`), the only one that links the vendored libkrun.
  `leyline-runtime` keeps the worker's options, descriptor checks, events and
  a new `worker::prepare`, which does everything before the VMM and returns a
  `PreparedRun`. The runtime's `vmm` feature is removed: `cargo package -p
  leyline-runtime` no longer fails on libkrun's path-only dependency, and a
  default-features build of the runtime no longer compiles libkrun or needs
  `CC_LINUX`. Build the worker with `cargo build -p leyline-krun-worker`.
  `KRUN_TSI_HIJACK_INET` moves to `backends::libkrun::plan` (re-exported by
  the worker crate's `api`), and `ExecutionError::invalid` and
  `ExecutionError::backend` are public. `worker::execute`, which nothing
  called, is removed; `execute_with_ready` and
  `execute_from_reader_with_events` remain.
- **Breaking: the host mount is storefs — `daemon --mount` presents the
  store's files and writes them by the store's rules** (beads
  `ley-line-open-53d701`, `ley-line-open-3e73dc`, ADR-0045 T8).
  - The FUSE and NFS host mounts serve `leyline_storefs::StoreFs`, the core
    a guest's virtio-fs share serves, behind `storefs::host::fuse::HostFuse`
    and `storefs::host::nfs::HostNfs` (new `leyline-storefs` feature
    `mount`; the CLI's `mount` feature now enables it). A host process sees
    the tree a guest sees — every file of any kind, mode, symlink and
    directory in `_tree` — and each save, create, mkdir, rmdir, rename,
    symlink and `chmod` is the proposal a guest's is: a moved base merges
    three ways, overlapping edits answer `ESTALE`/`NFS3ERR_STALE`, an
    unparseable save lands with its `_parse_diagnostics` row, and every
    landed proposal is written into the daemon's checkout and published.
  - Before, the host mount presented the projection: a parsed file as a
    directory of its syntax nodes, a file of no language not at all, and
    create, mkdir and mode changes refused `EPERM`. Paths under a mount
    change: `util.go` is a file, not `util.go/package_clause/...`.
  - NFS: each WRITE runs the COMMIT's own decision (`source_write::check`)
    and refuses exactly what it refuses, because the macOS client ignores a
    refused COMMIT; a SETATTR of the size stages unchecked (a save truncates
    before it writes); a refused WRITE or COMMIT voids the client's save —
    the handle drops what it staged, keeps its base, and refuses every
    WRITE, size SETATTR and COMMIT until a READ. CREATE lands the empty
    file at once.
  - Writers: the merge and `ESTALE` hold between separate writers (a
    guest's virtio-fs session, a FUSE handle, a socket proposal). Two
    processes through one NFS mount share the host's NFS client and page
    cache, which NFSv3 presents to the server as one client: the second
    save made from an older read is refused `ESTALE`, and their disjoint
    edits do not merge (`ley-line-open-5ec040`).
  - Known: the macOS NFS client's AppleDouble `._*` files (its xattr
    fallback) land in the store (`ley-line-open-8d6a8a`).
  - macOS: the NFS mount refuses Tahoe before 26.7 and Sequoia before 15.8,
    whose NFS client corrupts kernel memory on server replies
    (CVE-2026-43686, CVE-2026-84549; bead `ley-line-open-2d49ce`). The
    client's attribute cache is `actimeo=1`.
  - Embedders: `run_daemon_with_options` mounts only through a provider in
    the new `DaemonOptions::host_mount` (`cmd_daemon::HostMount`;
    `leyline_storefs::host::DaemonHostMount` is LLO's). A daemon asked to
    `--mount` with none is refused before it starts. `DaemonOptions` is no
    longer `Copy`.
  - `leyline-fs` writes no store: every write, create, removal, truncate
    and rename of a store's nodes is refused.
  - Removed: `leyline serve` (use `leyline daemon --mount`);
    `leyline_cli_lib::cmd_serve` (its arena, duration and shutdown helpers
    are `leyline_cli_lib::lifecycle`); `source_write::MountWriter`;
    `daemon::live_graph`; cli-lib's `mount` feature; `leyline-fs`'s `fuse`,
    `nfs` and `splice` features with `leyline_fs::fuse`, `leyline_fs::nfs`,
    `graph::{SourceWriter, Proposal, Refused, RefusalKind, refusal_kind,
    LiveSource, Handle, MOUNT_HANDLE}`, `SqliteGraphAdapter::live` and
    `set_source_writer`, `HotSwapGraph::with_source_writer`, the `Graph`
    methods `note_base`, `note_read`, `flush_node`, `mtime_tracks_entries`,
    `release` and the `*_as` handle variants, `Node::perm`, and the
    `_errors` table; the mount's syntax validation and shadow copies,
    `SqliteGraphAdapter::set_default_language`,
    `HotSwapGraph::with_validation`, `leyline serve --language` and
    `leyline_ts::splice::check_syntax`; the `deps:fuse` and
    `fs:build:nfs-isolated` tasks (leyline-fs links no libfuse).
  - ADR-0045's conflict ranges are documented as `daemon.capnp` defines
    them: 0-based, half-open `[start, end)`.
- **The workspace share's frame header is Cap'n Proto, and the shipped
  share path is measured** (bead `ley-line-open-39d3a4`).
  - Each FUSE request the `leyline-krun-worker` forwards to the daemon, and
    each reply, carries its header as one message of the new internal
    schema `rs/ll-core/public-schema/capnp/share.capnp` instead of JSON.
    The framing (two little-endian `u32` lengths, then the header, then the
    payload) is unchanged. The worker and the daemon ship in one release,
    so the schema has no Go or TypeScript bindings and is not in
    `compatibility.json`; a worker and a daemon from different releases do
    not interoperate.
  - Decoding fails closed: a header that is not exactly one share message,
    a request or reply kind the reader does not know, a time whose
    nanosecond count is a second or more, or a payload on a kind that
    carries none fails the stream, and the guest's request answers `EIO`.
  - `rs/ll-open/cli/tests/share_bench.rs` (ignored; run with `--ignored`)
    measures the shipped path (guest -> worker -> share socket -> daemon
    storefs) against APFS. Results and method:
    `docs/benchmarks/2026-10-20-share-path.md`. It found that every
    accepted write re-snapshots the whole store: one small-file create
    takes seconds on a 2,000-file store (bead `ley-line-open-8c8ded`).
  - The guest-run host harness moves from `tests/agent_in_guest.rs` to
    `tests/guest_harness/`, shared by both tests.
- **The sheaf surface is a cargo feature** (bead `ley-line-open-39e239`).
  `leyline-cli-lib` and `leyline-cli` gain a default-on `sheaf` feature
  that owns the `leyline-sheaf` dependency, the `sheaf_*` and `agreement`
  daemon ops, `ComplexBuildPass`, the granularity router, the topology
  pass and the watcher's `daemon.sheaf.invalidate` emit. Default, `all`
  and `full` builds are unchanged. A build of `leyline-cli-lib` with
  `--no-default-features` no longer links `leyline-sheaf`, and its daemon
  does not dispatch those ops (as with `hdc` and `vec`).
  `task check:all-features` asserts it.
- **Breaking: a workspace grant that claims a generation is refused**
  (bead `ley-line-open-39abfa`). `WorkspaceGrant.expectedGeneration` is
  ADR-0041 S1's commit `seq`, which no store records yet, so the daemon's
  workspace share now refuses a grant whose `expectedGeneration` is nonzero
  with `identityPolicyMismatch` before the run starts. Before, the value
  was carried to the backend and ignored. A grant pinned by `graphRoot`
  alone carries `expectedGeneration` 0 (execution/v1 README "Workspace
  generation").
- **The vendored libkrun moves from v1.19.4 to v1.19.6** (bead
  `ley-line-open-397fa6`). Upstream's virtio-fs and vsock fixes and a GPU
  bounds check; LLO's six patches apply unchanged. The guest kernel
  (libkrunfw) is still an installed library.
- **CI checks the vendored libkrun tree** (bead `ley-line-open-396d77`).
  The new `vendor-libkrun` workflow runs `task vmm:vendor:check` on every
  pull request touching `rs/third_party/` or `tools/vendor_libkrun.sh`, and
  weekly: a hand edit to the vendored tree fails it.
- **Breaking: the store is a git-shaped tree; parsing is a projection over
  it; a proposal whose base moved merges three ways** (bead
  `ley-line-open-bb8aa6`, ADR-0045).
  - The store's manifest is the new table `_tree (path, mode, blob_hash,
    mtime, size)`: every walked file of any language with its git mode
    (`100644`, `100755`, `120000` for a symlink whose blob is its target),
    and every directory, empty ones included. `_source` keeps only the
    files the parse projects. `--language` narrows the projection, not the
    store or the checkout.
  - `treeRoot` folds `_tree`: a tree of regular files, all projected, with
    no empty directory, keeps its root; an executable, a symlink, an empty
    directory or an unprojected file moves it (ADR-0045 T2).
  - A file that does not parse cleanly is stored and diagnosed in the new
    table `_parse_diagnostics`: syntax errors are projected with their
    error nodes; a binary or oversized file is stored with no projection
    rows. `projection-v7`; a v6 arena is refused at parse open and rebuilt
    cold. `leyline splice` follows the same write path: a syntax-breaking
    splice is stored with its diagnostic instead of refused
    (`tools/cli_smoke.sh` asserts the new behavior).
  - `source_write::propose_with(.., Rules::Tree)` takes any bytes at any
    plain path, `Change::Write { bytes, mode }`, `Mkdir`, `Rmdir`, and
    `rename_dir`; a write against a moved base is merged with `gix-merge`
    0.17.0's text driver (new dependency, MIT OR Apache-2.0, sharing gix
    0.84's `gix-*` set) and lands as the write (`Accepted::merged`);
    overlapping hunks refuse with `Refusal::Conflict` naming the base line
    ranges. New refusals `Exists`, `NotEmpty`, `NotADirectory`,
    `IsADirectory`; removed: `Refusal::Syntax`, `Refusal::NoLanguage`,
    `Refusal::NoStoredBlob` (every manifest entry names its blob) and
    `source_write::can_hold`. `Grant::covers_dir` admits a directory
    change under a granted path.
  - **storefs (ADR-0045 phase 4):** every file the guest makes lands in the
    store (no session-only files); MKDIR, RMDIR, a directory RENAME (one
    proposal over every path under it; no more `EXDEV`), SETATTR of the mode
    (`chmod`, `fchmod`) and SYMLINK are proposals, READLINK answers a
    symlink's target, and `Kind::Symlink` is served as `S_IFLNK`/`DT_LNK`.
    WRITE no longer answers `ESTALE` for a moved base (reverses bead
    `e650d7`): it stages, and FLUSH/FSYNC merge; a clean merge lands, the
    handle serves the merged bytes, and the next read-only open drops the
    guest's pages; overlapping edits are `ESTALE`. A half-written file lands
    with a diagnostic. `errno_for` maps the directory refusals to `EEXIST`,
    `ENOTEMPTY`, `ENOTDIR`, `EISDIR`. The share wire gains `Request::Symlink`
    and `Request::Readlink` and `DT_LNK`; libkrun patch `0006` forwards
    READLINK and SYMLINK through `DynFileSystem`. The compatibility mount's
    `MountWriter` proposes under the same rules.
  - `tests/agent_in_guest.rs` adds scenarios (c) merge, (C) conflict, (d)
    half-written file with a diagnostic, and (p) README, a file in no
    projected language, `chmod +x`, a symlink, an empty directory and a
    directory rename, each checked again after the restart (h).
  - A file deleted from the store leaves its directories; the checkout no
    longer removes emptied directories. The checkout materializes modes,
    symlinks and directories, ingests them from the directory, and its
    index records each entry's mode.
  - Daemon wire (`daemon.capnp`, schema 0.20.5 unreleased): `read_source`
    reads any stored file and answers its `mode`; `ProposedWrite` gains
    `mode` and `WriteKind` gains `mkdir` and `rmdir`; `StaleRefusal` gains
    `conflicts` (`LineRange {start, end}`, base lines, 0-based half-open);
    `ProposeResponse` gains `merged`; `RefusalReason` gains `exists`,
    `not_empty`, `not_a_directory`, `is_a_directory`, and retires `syntax`,
    `no_language` and `no_stored_blob` (ordinals kept, renamed
    `retired_*`, never sent). The socket's `propose` no longer refuses a
    file that does not parse or a file in no projected language, and
    merges a moved base. Go bindings regenerated. Move clients of
    `propose` with this release.


- **Breaking: execution/v1 carries workspace grants to the backend**
  (bead `ley-line-open-f210c2`). `AuthorizedExecution.workspaces` and
  `ExecutionRequest.workspaces` hold each RunGrant `WorkspaceGrant` (name,
  graph root, expected generation, operations); the catalog resolver
  carries them, and the service refuses a resolver that changes them
  (`identity-policy-mismatch`). Both structs gained a field: struct
  literals outside this repository need `workspaces`. A microVM run granted
  a workspace is refused (`unsupported-backend`) when the backend has no
  `WorkspaceShares`, and when it is granted more than one.

- **Breaking (`leyline-storefs`): `Options::ttl` is replaced by
  `Options::freshness`, `open` returns `Opened`, and WRITE refuses a stale
  base** (bead `ley-line-open-e650d7`). A WRITE on a handle whose blob base
  is no longer the path's `_source.content_hash` (another writer changed
  or deleted the file) answers `ESTALE` and stages nothing, so `write(2)`
  reports the conflict before any bytes are staged; FLUSH and FSYNC keep
  their checks for changes that land after the WRITE.
- **Breaking: the libkrun worker links libkrun; `--libkrun` is gone**
  (bead `ley-line-open-f1c46f`). `leyline-krun-worker`,
  `KrunWorkerConfig` and `leyline execution-daemon --backend micro-vm`
  no longer take a libkrun library path, and the worker refuses
  `--libkrun`. libkrunfw is still loaded at run time: grant it with
  `--runtime-file`. `DynamicKrunApi` is replaced by `LinkedKrunApi`.
  `leyline-runtime` gains a default `vmm` feature that links the VMM and
  builds the worker; `leyline-cli-lib` and `leyline-cli` turn it off and
  do not compile libkrun. Consumers that keep default features compile
  libkrun and need `CC_LINUX` (or `zig` on macOS through this
  repository's `.cargo/config.toml`). The libkrun guest tests gate on
  `LEYLINE_LIBKRUNFW_PATH` alone. The unused `libloading` workspace
  dependency is removed.

- **Breaking: `propose` requires `base`, and `any` is the explicit "no
  check"** (bead `ley-line-open-5dc3a5`). `ProposedWrite.base` was
  optional, and an agent that omitted it silently got last-writer-wins.
  A write without `base` is now refused as a malformed request; an
  empty or non-hex `base` is refused as `malformed_base`; `any` writes
  whatever the file holds. The MCP `propose` schema lists `base` as
  required.

- **Breaking: every `propose` refusal is typed, and a stale one names
  every file that moved** (bead `ley-line-open-5dc3a5`). The response's
  `stale {path, expected, current}` is replaced by
  `refusal {reason, path, moved}`. `reason` is one of `stale`,
  `outside_grant`, `no_such_file`, `duplicate_path`, `different_roots`,
  `no_tree_root`, `syntax`, `malformed_base`, `no_stored_blob` and
  `empty`; `moved` lists `{path, expected, current}` for each moved
  file, where `stale` named only the first. A response with `ok: false`
  and no `refusal` is an internal error. In Rust,
  `source_write::propose` returns a `Refusal` error for each case. The
  daemon schema (`daemon.capnp`) gains `ProposalRefusal` and the
  `RefusalReason` enum, the Go bindings are regenerated, and
  `SCHEMA_VERSION` moves (0.21.0, with this release's Go client tag). Move
  clients of `propose` with this release.

### Added

- **Real-guest lifecycle and listener proofs** (beads `ley-line-open-f839c1`,
  `ley-line-open-17536d`, `ley-line-open-7d4d45`). `krun-worker/tests/
  libkrun_guest_cancel.rs` starts a blocked guest through
  `ExecutionService::start_authorized` on `KrunWorkerBackend`, cancels it,
  collects a `Cancelled` receipt, and checks the VMM process, its process
  group and the ephemeral rootfs are gone. `libkrun_guest_listener.rs` adds
  the positive §4 case (two declared ports reached with a byte exchange, a
  third refused, no answer off loopback) and the §6 vsock sibling. All run
  under `LEYLINE_REQUIRE_HYPERVISOR=1` against the installed worker and
  synchronize on guest events only.

- **Releases publish the execution/v1 schema** (bead
  `ley-line-open-6d811a`). Two new release assets, listed in `SHA256SUMS`:
  `execution.capnp` (`rs/ll-core/schema-spec/execution/v1/execution.capnp`)
  and `traits.capnp` (`rs/ll-core/schema-spec/_traits.capnp`, the one file it
  imports), byte-identical to the repository files. A consumer without an
  LLO checkout can now generate its own `RunSpec`/`RunGrant`/`RunReceipt`
  types with the same release's `capnpc-schema-bridge-zod` instead of
  stopping at the `execution.tools.json` projection; the layout and command
  are in `execution/v1/README.md` ("Release assets"). The leg that stages
  `execution.tools.json` stages both, so the schema and its tooldefs cannot
  ship apart, and staging refuses an `execution.capnp` that imports a file
  the release does not ship. `tools/test_release_publication.sh` fails on a
  missing or unlisted schema asset; `task schema:execution-asset-consumer-test`
  and the release dry-run compile the staged assets standalone to zod.

- **`leyline-sign` verifies notme certificates, and never reads notme's
  `.1.5` as a peer fingerprint** (bead `ley-line-open-9ac66d`). The
  `1.3.6.1.4.1.99999.1.*` arc carries two allocations: cloister's
  Interlace profile (`.1.5` peer_fp, `.1.6` scope) and the notme / signet
  profile (`.1.5` authMethod or agent name, `.1.6` a 32-byte peer binding
  or scope). A certificate carrying any of `.1.1`, `.1.2`, `.1.3`, `.1.8`,
  `.1.9` is now read as the Signet profile: `.1.4` epoch and `.1.7`
  confinementDigest are read, `.1.5` / `.1.6` are never reported, and a
  critical one rejects. Before this change every notme certificate was
  rejected at its critical BasicConstraints, and the `.1.5` UTF8String
  would have parsed silently as `peer_fp`. BasicConstraints, KeyUsage and
  SubjectAltName are now recognized and enforced (a CA certificate is not
  an end entity; an end-entity KeyUsage must permit digitalSignature);
  duplicate extensions, a non-Ed25519 `tbsCertificate.signature` and a
  negative epoch reject. New `verify_cert_path` and wasm export
  `leyline_verify_cert_path` verify root → Issuing CA → leaf paths (name
  chaining, CA=true + keyCertSign on intermediates, pathLenConstraint,
  validity intersected). On a path the epoch must be on every certificate
  or none, and the reported `ep` is the minimum, so a revocation check
  judges the oldest authority and a leaf stamped with a newer epoch cannot
  carry an older tier forward. `cd` must be identical on every certificate
  or absent from all, so a tier holder cannot add, change or drop it.
  Claims gain `profile` (`CertProfile`); the claims JSON gains
  `"pr":"signet"` for Signet-profile certificates only, so Interlace claims
  serialize to the same bytes as before. Under `"pr":"signet"` an absent
  `pf`/`sc` means "not read", never "unrestricted": consumers check `pr`
  first. A caller that knows which profile an anchor issues binds them:
  `verify_cert_path_expecting(.., Some(profile))`, and the
  `expected_profile` argument of `leyline_verify_cert_path` (`0` either,
  `1` Interlace, `2` Signet, anything else fails). A notme anchor bound to
  Signet then cannot present Interlace claims, and the reverse.
  `leyline_verify_cert_chain` and `verify_cert_path` are unchanged and
  accept either profile. Breaking for Rust callers that build `CertClaims`
  literals or match `ChainError` exhaustively (new `ConstraintViolation`).
  Tested against real notme certificates minted by notme's
  `cert-authority.ts` (`sign/tests/fixtures/notme-certs`, provenance
  alongside; kept apart from the vendored CABundle mirror in
  `tests/fixtures/notme`) and against cloister's committed Interlace
  vectors.

- **`leyline execution-daemon` can install a real evidence verifier** (bead
  `ley-line-open-410921`). `--evidence-store DIR` with one or more
  `--trust-key FILE` installs `CasDsseEvidenceVerifier` over
  `leyline_runtime::cas_evidence::CasEvidenceStore`, an `EvidenceStore` over
  `leyline-core`'s `FsBlobStore` (BLAKE3-addressed, verified on read). It
  checks the `RunGrant` issuer signature and each DSSE evidence envelope
  against exactly the operator's Ed25519 keys; LLO ships none. A key file
  holds 64 hex characters or a canonical RFC 8410 PEM `PUBLIC KEY`, and is
  logged by its ADR-012 canonical kid (SHA-256 over SPKI DER); evidence is
  addressed `blake3-256:<hex>` over the envelope bytes. Startup is refused
  when only one of the two flags is given, when a key is unreadable,
  malformed or repeated, when the store directory does not exist, or when
  `--allow-unverified-evidence` is combined with either. No verifier flags
  still refuses every start. `CasDsseEvidenceVerifier` now reports each
  refusal as an `EvidenceRejection` (`grant-unsigned`, `untrusted-signer`,
  `signature-invalid`, `evidence-missing`, `evidence-integrity`,
  `no-trust-keys`, …): its `ExecutionError.detail` begins with the reason's
  stable token, which `EvidenceRejection::of` recovers on the far side of the
  daemon; the wire `ExecutionError` is unchanged. A trust set's empty-key case
  now refuses the grant signature as `no-trust-keys` rather than as an
  untrusted issuer. `leyline-runtime` takes `anyhow`, `base64` and
  `leyline-sign` (`root-signer`).

- **The native tier's confinement is proven at the kernel** (beads
  `ley-line-open-704853`, `ley-line-open-f81567`).
  `runtime/tests/native_confinement.rs` runs a guest through the compiled
  `leyline-native-worker` (the linked nono library, not a nono CLI) and
  checks the errno each system call returned under Seatbelt or Landlock: an
  existing decoy outside the grant is EPERM/EACCES and never ENOENT; a
  directory beside the run root, a `rootfs-sibling` sharing the rootfs's
  name prefix, and the run root itself (list and write) are denied; with no
  network grant, a connect to a loopback listener the test owns is denied
  and the listener sees no connection; the granted rootfs stays readable
  and writable. A host that cannot apply the sandbox reports a named
  `SKIPPED (NOT a pass)`; `LEYLINE_REQUIRE_SANDBOX=1` makes it fail. The
  0.15.0 entry below listed this port before it existed.

- **confinement/v1 §4 `port` and §3 `network.connectLocal` take lists**
  (bead `ley-line-open-e2c33f`, for cloister ADR-0069's multi-listener
  bundles and broker endpoints). An additive v1 extension, not v2: `port`
  accepts one grant object or a non-empty list of distinct grants, and
  `connectLocal` one integer or a non-empty list of distinct integers. The
  canonical form (README §7 rule 5) emits a one-element list as the scalar,
  so every existing document keeps its `confinementDigest` — the pinned
  `manifest-canonical.json` (`d9b5b727…`) is unchanged, and its one-element
  list form reaches the same digest. Two or more are a sorted list; an empty
  list and a second grant for the same socket are refused. The README
  defines the meet of two documents (set intersection of the two list
  clauses, refused when any other dimension differs), and the new
  `test-vectors/manifest-port-list.json` pins 0/1/2-grant canonicalization,
  meets and refusals with their digests. Enforcement: Linux compiles one
  Landlock `BindTcp`+`ConnectTcp` rule per listener and one `ConnectTcp`
  rule per `connectLocal` port; macOS still refuses §4 by name and dials N
  loopback ports with no bind right (ProxyOnly for the first port, the same
  per-port Seatbelt outbound rule for each further one — measured by
  `confinement_local_connect_probe`, which reports a named `SKIPPED (NOT a
  pass)` on a host that cannot apply the sandbox and fails there under
  `LEYLINE_REQUIRE_SANDBOX=1`); the microVM tier's libkrun port map
  takes one `N:N` entry per listener (`guest_port_map`). **Breaking (Rust
  API):** `Dimensions.port` is now `Dimensions.ports: &[PortGrant]`,
  `Dimensions.connect_local` and `ConfinementManifest::connect_local()`
  return `&[u16]`, and `port_bind()` is replaced by `port_binds()`;
  `with_port_bind` and `with_connect_local` add a grant per call. New:
  `PortGrant`, `ConfinementManifest::meet`.

- **The release ships the macOS microVM worker, signed with the hypervisor
  entitlement** (beads `ley-line-open-984acf`, `ley-line-open-853c07`).
  `leyline-krun-worker-darwin-arm64` is a release asset, listed in
  `tools/release-assets.txt` and `SHA256SUMS`. `entitlements.plist` gains
  `com.apple.security.hypervisor`; without it libkrun reaches
  `krun_start_enter` and fails VM creation with `EINVAL`.
  `tools/sign_krun_worker.sh` is the one signing path (ad hoc, `--sign -`):
  `task krun-worker:build`, `krun-worker:release:target`,
  `krun-worker:install`, release staging, and the real-guest tests call it,
  and it asserts the entitlement after signing. Staging re-checks the
  staged bytes before digesting them, and refuses to stage a darwin worker
  off macOS. Developer ID signing and notarization are not done; a
  quarantined download is refused by Gatekeeper.

- **A hypervisor-suite receipt gates tagging** (bead `ley-line-open-16a994`).
  `task release:hypervisor:record` runs `task runtime:test` with
  `LEYLINE_REQUIRE_HYPERVISOR=1` and records a receipt for the exact tree
  when it passes and the tree did not change during the run.
  `tools/tag_release.sh`, and so `task release:publish`, refuses to tag a
  tree without one and names the command. It is a manual gate: no hosted
  runner can boot a guest. The record task installs the worker with
  `task krun-worker:install` and the guest tests run that installed worker
  (`LEYLINE_KRUN_WORKER`, entitlement-checked first); the receipt records
  its sha256.

- **`leyline-sign` tests consume notme's canonical CABundle fixtures**
  (bead `ley-line-open-0466c0`). notme's ADR-010 fixtures
  (`cabundle-basic`, `cabundle-multikey`) are vendored byte-for-byte
  under `rs/ll-open/sign/tests/fixtures/notme/`. `PROVENANCE` pins them
  to notme commit `e9694201` and records each file's SHA-256, and the
  test re-checks those sums. The test checks that each `.bin` equals the
  decoded `.expected.hex`. An RFC 8949 §4.2.1 reference encoder in the
  test must reproduce every fixture from its `.json`. The multikey
  fixture's unsorted keys must fail to reproduce it. The decoy
  `signature` is excluded, and an unknown field is refused. A 32-byte
  fixture key must sit under its ADR-012 `canonical_kid`. LLO ships no
  CABundle encoder, so the encoding test checks the fixtures and the
  three-way contract, not an LLO producer. No current fixture carries an
  Ed25519 key.

- **The libkrun worker declares its workspace share, holds nothing else,
  and the receipt names it** (bead `ley-line-open-b83347`, ADR-0044 phase
  C). The share descriptor (`--workspace-share-fd`) is a channel the worker
  inherits open, outside its `confinement/v1` manifest and any sandbox
  profile.
  - `leyline_runtime::backends::libkrun::worker::declared_descriptors`
    derives the worker's declared descriptors beyond its standard streams
    from the grant: the share (`InheritedDescriptor { descriptor, channel:
    WorkerChannel::WorkspaceShare { workspace, graphRoot } }`) for a run
    granted a workspace, none otherwise. Before it reads the rootfs the
    worker lists its open descriptors (`/dev/fd`) and refuses to start
    holding any it does not declare (`IdentityPolicyMismatch`, naming
    them; `refuse_undeclared_descriptors`).
  - `worker::inherit_only(command, keep)`: the child marks every
    descriptor its spawner holds above the standard streams close-on-exec,
    except `keep`. `KrunWorkerBackend` spawns the worker through it with
    the declared share, so a descriptor the daemon inherited open from its
    own parent (a build tool's jobserver pipes) does not reach the worker.
  - `WorkerEvent::Ready` carries the declaration (`inherited`);
    `KrunWorkerBackend` refuses a readiness whose declaration differs from
    what it handed the worker, before the run is published.
  - `BackendRun.channels`, `WorkerChannel`, `BackendEvidenceDocument`,
    `RunReceiptData.backend_evidence`. The receipt's `backend.evidence` is
    now the digest of the backend evidence document (media type
    `application/vnd.leyline.execution.backend-evidence+json`, the one the
    canonical vector names; canonical bytes in the execution/v1 README
    "Backend evidence"): the backend id and every channel its worker held.
    It was the event log root under `application/vnd.leyline.backend-evidence`,
    a value the receipt already carries as `eventLogRoot`.
  - `WorkspaceGrant.expectedGeneration` stays carried and unchecked,
    now documented: it is ADR-0041 S1's commit `seq`, which no store
    implements, and the share is pinned by its `graphRoot` check.

- **Agents run in a libkrun guest whose `/work` is the daemon's store**
  (bead `ley-line-open-f210c2`, ADR-0044 phase C). An execution/v1 run
  whose RunGrant carries a `WorkspaceGrant` gets that workspace as a
  virtio-fs share at `/work`, its working directory; the agent uses its
  own file syscalls and no LLO tool.
  - `leyline execution-daemon --backend micro-vm --source <dir>`
    (`--language`, `--workspace-ttl-ms`, `--workspace-changed-ttl-ms`,
    `--workspace-change-window-ms`) serves each run's share from its own
    store: reads on its reader pool, proposals on its one writer, each
    landed proposal written into the source directory and published to the
    arena, as the socket's `propose` op does. The share opens only when the
    store's `treeRoot` (ADR-0040 D1) is the grant's `graphRoot`; `read` and
    `list` let the guest see the tree, `mutate` and `commit` let it propose.
  - `leyline_runtime::backends::libkrun::share`: the FUSE request and
    reply wire between the VMM worker and the daemon (JSON header, READ and
    WRITE bytes as raw payload), `serve`, `RemoteFs`, the `WorkspaceShares`
    seam, and `ShareFs` (`vmm`), libkrun's `DynFileSystem` over any
    `FsService`. `KrunWorkerBackend::with_workspace_shares` hands the
    worker one end of a socket pair (`--workspace-share-fd`); the worker
    checks it is a socket matching the grant and attaches it under tag
    `work`.
  - `leyline-storefs`: `StoreShare` (the README "Adapter" mapping),
    `impl Store for DaemonContext`, `Store::publish`, `DaemonShares`,
    `scope_for`.
  - `leyline-cli-lib`: `DaemonExt::on_context`, `ContextSlot`,
    `ExecutionDaemonExt::with_context_slot`,
    `run_execution_daemon_with_context`.
  - libkrun patch `0005`: the guest init mounts the virtio-fs devices
    `KRUN_VIRTIOFS_MOUNTS` lists (`tag:/dir`, comma-separated) before the
    workload runs and refuses to start it when one does not mount. A
    workload's `publicEnvironment` may not set the variable.
  - `tests/agent_in_guest.rs` (leyline-cli) runs scenarios (a)–(h) inside
    the guest against the real daemon; `tools/guest_tools.sh` fetches the
    guest's git and ripgrep (Alpine aarch64, SHA-256 pinned).

- **storefs read freshness: READDIRPLUS, fresh-at-open page caching,
  adaptive timeouts** (beads `ley-line-open-789e0f`, `e650d7`, decided in
  `e6269a`; ADR-0044 V3 "Read freshness"). libkrun patch `0004` forwards
  READDIRPLUS through `DynFileSystem` (object-safe:
  `&mut dyn FnMut(DirEntry, Entry)`), and `StoreFs::readdirplus` answers
  each entry with its attributes and timeout. `StoreFs::open` returns
  `Opened { handle, keep_cache, direct_io }`: every OPEN reads the current
  blob, a read-only open keeps the guest's pages only when the blob is the
  one the previous (read-only) open of the inode served, and write opens
  are `direct_io`; `StoreFs::opendir` applies the rule to a directory's
  listing. Entry, attribute and negative-entry (`negative_ttl`) timeouts
  are `Freshness::changed` (default 1 s) for a path, and its parent,
  changed within `Freshness::window` (default 60 s) — by a proposal
  storefs landed or a state change it observed — and
  `Freshness::settled` (default 60 s) otherwise; the clock is injected
  (`Clock`, `StoreFs::with_clock`). `docs/benchmarks/2026-10-15-vf3-virtiofs.md`
  records the V-F3 measurements behind it.

- **LLO builds the VMM it runs** (bead `ley-line-open-f1c46f`, ADR-0044
  phase A). `rs/third_party/libkrun` is libkrun v1.19.4 (commit
  `728df812`, Apache-2.0) with three patches from
  `rs/third_party/libkrun-patches/`: the macOS DAX mapping-worker fix,
  `DynFileSystem` (an object-safe virtio-fs backend supplied by the
  embedding process), and `krun_add_virtiofs_backend`.
  `tools/vendor_libkrun.sh check` (`task vmm:vendor:check`) proves the
  tree is the pinned commit plus the patches; provenance and license
  are in `rs/third_party/README.md`. The guest init is compiled from the
  vendored `init.c` (`tools/krun_init_cc.sh`: host `cc` on Linux,
  `zig cc` elsewhere); nothing is read from an installed libkrun.
- **A guest can mount a share the VMM serves from memory.**
  `PreparedVm::add_virtiofs_backend(tag, dax_window, backend)` attaches
  a virtio-fs device whose FUSE requests a `DynFileSystem` in the worker
  process answers; `leyline_runtime::backends::libkrun::api` re-exports
  `DynFileSystem` and `virtio_fs`. Tags are checked against the 36-byte
  virtio-fs config field and the root tag. `libkrun_virtiofs_backend.rs`
  boots a guest that reads a file an in-memory backend serves.

- **`leyline-storefs`: the store-backed filesystem core for the virtio-fs
  device** (bead `ley-line-open-f1ea99`, ADR-0044 V2). A new crate,
  `rs/ll-open/storefs`, whose `StoreFs` answers LOOKUP, GETATTR, READDIR,
  OPEN, READ, WRITE, FLUSH, FSYNC, RELEASE and SETATTR from the store
  (`_source` → `source_blobs`) with Linux errno values. An open for writing
  records the blob it read as its base; WRITE and `ftruncate` stage bytes
  on the handle; FLUSH and FSYNC propose them through
  `source_write::propose` on the store's one writer and, when a checkout is
  attached, bring it up to the accepted bytes. A stale base answers
  `ESTALE` (116), a path outside the grant `EACCES` (13), a syntax refusal
  and every other failure `EIO` (5). `Scope { see, propose }` carries a
  run's `WorkspaceGrant` resolved to paths: unseen paths are `ENOENT`.
  The crate adds no persisted state and no libkrun code; phase C adapts it
  onto libkrun's `DynFileSystem`. The contract is in
  `rs/ll-open/storefs/README.md`.

- **A proposal creates, deletes and renames files** (bead
  `ley-line-open-47fb03`, ADR-0042 P1a, ADR-0044 phase B2). A write is a
  replace, a create (base `absent`: refused `stale` when the path holds a
  file) or a delete (refused `stale` when the file moved or is gone); a
  rename is one proposal deleting the old path and creating or replacing
  the new one. Deleted files' rows leave in the proposal's transaction and
  `treeRoot` covers creates and deletes. A create is refused when its path
  is not plain and relative (`malformed_path`), names no projected
  language (`no_language`, which also covers a language the daemon's
  `--language` excludes), or is under a file or the directory of one
  (`path_conflict`). A replace against a blob base whose file was deleted
  is now `stale` with `current` `absent` (it was `no_such_file`; a `base:
  any` write to a missing file still is). In Rust, `source_write::Proposed` carries a `Change`
  (`Write` or `Delete`), `Base` gains `Absent`, and a `Stale` entry's
  `expected` and `current` are `Option`s. The daemon checkout removes a
  file the store deleted (unlink, `fsync` of its directory), keeps a
  directory edit to one as a conflict, and carries out a delete committed
  before a crash at the next reconcile; `_checkout_conflict.stored_hash` is
  NULL for a deleted file. `daemon.capnp`'s `ProposedWrite` gains `kind
  :WriteKind` (`replace`, `create`, `delete`; omitted reads as `replace`,
  so existing clients behave as before), `base` accepts `absent`,
  `content` is optional for a delete, a stale refusal spells "no file"
  `absent`, and `RefusalReason` gains `no_language`, `malformed_path` and
  `path_conflict`; the Go bindings are regenerated and the MCP `propose`
  tool takes `kind`. `leyline-storefs` answers CREATE (a create at the first
  FLUSH), UNLINK (a delete), RENAME (one proposal; a write-temp-then-rename
  save included), MKDIR and RMDIR (session directories) instead of `EPERM`;
  a created file the store cannot hold (an editor's temp file) lives in the
  session, and errno values are `EEXIST` for a create beaten to its path,
  `ENOENT`, `EXDEV`, `ENOTEMPTY` and `EINVAL` as `rename(2)` and `rmdir(2)`
  answer them.

### Fixed

- **A §6 `bind` grant on the microVM tier creates its socket on macOS**
  (bead `ley-line-open-7d4d45`). The VMM's profile carried the socket's
  `network-bind` but not the `file-write-create` that `bind(2)` needs for
  the socket node, which nono's library leaves to its caller. libkrun's muxer
  failed to create the socket, logged a warning, and the declared channel
  never existed. The VMM now gets `file-write-create` on that one resolved
  leaf. Proven by the live-guest test
  `a_declared_unix_socket_reaches_a_guest_vsock_listener_and_nothing_else_does`,
  which also shows the guest's dial on a `bind` port is reset.

- **The schema-bridge plugins run under their release asset names**
  (bead `ley-line-open-6d811a`). Each plugin picks its output format from
  its argv[0], and a release publishes it as `<bin>-<os>-<arch>`, so the
  downloaded `capnpc-schema-bridge-zod-linux-amd64` failed with
  `unknown output format 'zod-linux-amd64'` unless the consumer renamed it.
  The plugin now strips a trailing release platform (`linux-amd64`,
  `linux-arm64`, `darwin-amd64`, `darwin-arm64`) before matching the
  format. Any other tail is still an unknown format.
  `task schema:execution-asset-consumer-test` runs the plugin under every
  zod asset name `tools/release-assets.txt` lists.

- **A worker that cannot confine itself is refused for that reason** (bead
  `ley-line-open-704853`). A worker's stderr is its event channel, and
  macOS libsandbox writes `sandbox initialization failed: Operation not
  permitted` there before the worker's `failed` event when `sandbox_init`
  is refused (for example under an outer Seatbelt sandbox). The native and
  libkrun backends took that line as the readiness event and refused the
  run as `invalid ... readiness event: expected value`, so the cause was
  lost. The readiness reader now skips lines that are not JSON objects
  (at most 64, and reports them if no event follows); a run still starts
  only on a well-formed `ready` event for its own run id.

- **The microVM backend is unavailable when its worker cannot enter the
  hypervisor** (bead `ley-line-open-831bf1`). On macOS `capabilities()`
  reads the worker binary's signature (`codesign -d --entitlements -`) and
  reports `available: false`, with `unavailable_reason` naming
  `com.apple.security.hypervisor`, when the entitlement is absent; `start`
  and `provision` refuse with the same reason. Before, a worker that passed
  the file checks accepted a run and died inside the VMM.
  `BackendCapabilities` gains `unavailable_reason`. The test hooks that
  bypass or retarget the check exist only under leyline-runtime's
  non-default `test-support` feature, which no shipping build enables
  (`tools/feature-ledger.txt`, enforced by `lint:feature-reachability`).

- **Share file times are the host's wall clock, so a host sleep cannot
  hide an edit from git in the guest** (bead `ley-line-open-2a7d66`).
  storefs reported a path's time as the wall clock at the daemon's start
  plus `Instant` elapsed; on macOS `Instant` reads `CLOCK_UPTIME_RAW`,
  which stops while the host sleeps (a laptop on battery cycles through
  maintenance sleeps), so share times fell behind the wall clock by every
  sleep since the daemon started. The guest's rootfs is host APFS, which
  stamps wall-clock times, so git's index carried a time seconds to a
  minute later than the share's file times; git built without `USE_NSEC`
  compares whole seconds, its racy-clean check trusted a stale
  same-second stat, and a second same-size edit was invisible to `git
  status` (agent_in_guest (m) failed 11 of 20 runs on a host that slept).
  `Clock::wall` gives file times (strictly increasing per path, from the
  clock's origin); freshness timeouts keep the monotonic `Clock::now`. The
  host mount reports the same wall-clock times. The guest's own clock still
  counts on the hypervisor's counter, which also stops while the host
  sleeps, so after a sleep it trails the host: never ahead of a share
  time, which is the direction git's check needs.
- **Two processes on one host NFS mount never lose an edit** (bead
  `ley-line-open-5ec040`). One NFS client serves every process on the host,
  so a process that read a file before another process's save could save
  next, and its WRITE landed as a plain replace of the other's bytes,
  dropping their edit with no error to either. A host-mount handle now keeps
  the base each landed save replaced beside the reads it served (at most 32;
  past that, saves are refused until a READ), and a save lands only when its
  own edit leaves untouched every line the store changed since each of
  those (`StoreFs::agree`, now stated as that loss check over line ranges,
  `leyline_cli_lib::merge::changed_lines`). The stale save is refused
  `ESTALE` at `fsync`/`close` and lands after a reload. One writer's
  successive saves still land; a save reverting a line the store took
  since an earlier read is refused once, and its retry after the READ
  lands. Disjoint edits from two processes on one mount do not merge (that
  needs a session per writer). Guest and FUSE handles are unchanged.
- **A host NFS save can no longer silently undo another writer's change**
  (bead `ley-line-open-4a8953`). The macOS NFS client READs a page again
  before a partial WRITE once it saw the file change, and that READ moved
  the mount handle's base to the other writer's bytes, so a save made from
  the editor's first read checked as a plain replace and landed over their
  change. The handle now keeps the blobs it served since it last landed; a
  save lands only when it means the same against each of them, checked at
  the WRITE and again at the COMMIT, and is `ESTALE` otherwise. An edit next
  to the other writer's line can be refused once although the editor
  reloaded; the READ after the refusal settles it and the retry lands. The
  intermittent `storefs` `host_mount` failure was this.
- **A guest's clock no longer runs ahead of the host's** (bead
  `ley-line-open-f8138d`). The guest kernel took its first time from the
  RTC's whole seconds, set to the middle of the second, so a guest started
  up to half a second ahead of or behind the host. Ahead, git's racy-clean
  check (the index file's mtime on the guest's clock against each entry's
  on the share's host clock) missed a same-size edit made in the same
  second as `git add`, and `agent_in_guest` (m) failed intermittently.
  Vendored libkrun patch `0007` passes the host's wall clock to init
  (`KRUN_REALTIME_NS`), which sets the guest's clock to it plus the time
  since boot: never later than the host's, trailing it by the VMM's setup
  time.
- **`git status` in a guest missed a same-size edit** (bead
  `ley-line-open-b8100d`). The virtio-fs share reported every file time as
  zero, and git decides whether to rehash a file from its stat (size,
  mtime, ctime, inode): after its first run, an edit that kept the file's
  size was invisible to `git status`. Every attribute reply now carries an
  access, modification and change time (one value, since the Unix epoch):
  the clock's origin (the wall-clock time `StoreFs` was created) for a
  path no change was recorded for, then the time of the latest change
  `StoreFs` recorded to it — a proposal it landed, another writer's
  proposal observed when it next serves the path, a change to a file or
  directory only the session holds — strictly increasing per path. A
  directory's time moves when an entry is created, removed or renamed in
  it, or an OPENDIR lists other names than the previous one. No state is
  persisted: a new `StoreFs` reports its own origin, so git rehashes each
  file once per session. The share wire's `Attr` gains `atime`, `mtime`
  and `ctime`, which `ShareFs` transcribes into `stat`. The in-guest
  end-to-end test gains scenario (m): two successive same-size edits are
  each reported by `git status --porcelain`.

- **A guest read a grown file cut to its old size** (bead
  `ley-line-open-f210c2`, found by the in-guest end-to-end test). An OPEN
  reply carries no attributes, and the guest bounds a cached read by the
  size it holds: after another writer grew `g.go` from 37 to 88 bytes the
  guest's next open read the new blob's first 37 bytes. `StoreFs` records
  the size each LOOKUP, GETATTR, SETATTR, READDIRPLUS and CREATE reply
  tells the guest, and answers a read-only open that serves another size
  with `direct_io`.

- **A daemon restart keeps accepted proposals** (bead
  `ley-line-open-60f39f`). `leyline daemon --source <dir>` stored an
  accepted proposal (the `propose` op, or a mount edit) and never wrote
  `<dir>`, and the warm-start reparse then saw the file's disk bytes
  differ from the store and re-ingested them over the proposal; the git
  watcher and `reparse` did the same. The daemon now checks `<dir>` out:
  `_checkout_index` (in `live.db`, LLO-private) records per path the
  blob last written into the directory or read from it. An accepted
  proposal commits, is written into the directory (temp file, `fsync`,
  `rename`), and only then advances the index. Startup, the watcher and
  `reparse` over the checkout compare the directory and the store each
  against the index: the store's moves are written out, the directory's
  edits are ingested, and a path both changed to different bytes is a
  conflict that overwrites neither side, is logged, and is recorded in
  `_checkout_conflict` (readable through the `query` op). A crash
  between the commit and the file write is written out at the next
  start. A materialization that fails rides in `post_commit_error`.
  A daemon without `--source` writes no file. In Rust,
  `source_write::MountWriter` gains `checkout: Option<PathBuf>`.

- **`leyline inspect --query` prints every value** (bead
  `ley-line-open-12c0fa`). It read each column as text and printed
  integers, reals, NULLs and blobs as empty strings, so `SELECT count(*)`
  answered nothing. Numbers print as numbers, NULL as `NULL`, and blobs as
  SQL hex literals (`x'00ff'`).

- **An NFS mount edit made before another writer moved the file is
  refused** (bead `ley-line-open-6116c9`). The mount handle's base was
  taken at the file's first uncommitted WRITE. A macOS client holds
  UNSTABLE writes until `fsync` or close, so after an agent read a node,
  wrote and flushed its buffer, and a socket proposal then moved the
  file, the server first saw the WRITE after the proposal, took the
  base from the moved file, and the `fsync` landed the edit over the
  proposal. Now every NFS READ of a node of a parsed file, while the
  mount has no edit to that file staged, re-takes the file's base
  before the bytes are served (new `Graph::note_read`, forwarded by
  `HotSwapGraph`); a landed COMMIT sets the base to the bytes it wrote;
  a refused edit keeps it, so a retry with no READ in between is
  refused again. A WRITE or truncate to a file that no longer holds the
  base is refused `NFS3ERR_STALE` before it is staged: a macOS client
  reports a failed WRITE as `ESTALE` at `fsync`, and ignores a failed
  COMMIT (measured: `fsync` and `close` returned success on a COMMIT
  answered `NFS3ERR_STALE` or `NFS3ERR_IO`). Checked: an edit is staged
  and lands only if the file holds the bytes of the client's last
  server READ of it (with nothing staged) or of the mount's last landed
  edit to it, whichever is later. Not checked: an edit from a cache
  filled with no READ to this server process and no landed edit through
  it (a previous mount or server process), whose base is still taken at
  its WRITE; and, the base being per file, an edit to one node from a
  cache older than the client's latest READ of another node of the same
  file. A refusal only the COMMIT can make (the file moved between the
  WRITE and the COMMIT, or the edit does not parse) discards the edit
  but is not reported by a macOS client. The mount holds one base per
  file it has served, replaced in place. Behaviour change: after a
  refused edit, the client must READ the file before an edit through
  the mount lands.

- **An applied proposal is reported as applied** (bead
  `ley-line-open-5db28e`). When the head write, an index build or the
  publish failed after `COMMIT`, the daemon answered `{ok: false}` and
  skipped the publish although the bytes had landed, and through the
  mount the edit ran the refusal path. The steps after `COMMIT` now run
  to the end and report their failure beside the result: `propose`
  answers `ok: true` with `post_commit_error`, always publishes, and the
  mount's writer answers `Ok`. `leyline splice` reports that the splice
  landed. A whole-tree parse still fails on a head it cannot advance.

- **The head is replaced atomically** (bead `ley-line-open-5db28e`). It
  was truncated and rewritten in place, so a crash mid-write left a head
  the chain refuses, and every later proposal committed and then failed.
  It is now written to a temp file, synced, renamed over the old head,
  and the directory synced; a failed write leaves the previous head
  readable.

- **A rolled-back proposal leaves the capnp sidecars unchanged** (bead
  `ley-line-open-5db28e`). `ast.capnp` and `source.capnp` were
  truncated inside the transaction and kept the rolled-back rows. They
  are now written beside the old ones and renamed into place after
  `COMMIT`; a pass that rolls back removes its temp files.

- **`read_source` returns the hash `propose` compares** (bead
  `ley-line-open-5dc3a5`). It hashed the bytes it fetched while
  `propose` compared `_source.content_hash`; it now returns the column,
  so the two agree by construction. A file whose `content_hash` is NULL
  is refused as `no_stored_blob` for every blob base: the zero hash used
  to stand in for the missing one, so `Base::Blob(ZERO)` matched it.

- **The protocol gate runs `read_source` and `propose` against a real
  source** (bead `ley-line-open-5dc3a5`). It ran them on an empty
  database and checked only `ok`. It now seeds a file and compares the
  key sets of a real read, a stale refusal, a typed refusal and an
  applied proposal with a post-commit failure against the fixtures,
  which the Go gate decodes into the typed bindings. Comments in the
  schema and `cli-lib` that cited "ADR-0041 P1/P2" for proposals now
  cite ADR-0042.

- **A daemon-published arena opens in an in-memory reader** (bead
  `ley-line-open-2bd77c`). The live database is WAL-mode, and the image
  the daemon published kept the WAL stamp in its header (bytes 18 and 19).
  `sqlite3_deserialize` of a WAL-stamped image fails every query with
  `SQLITE_CANTOPEN`, so `leyline inspect --control-path`,
  `SqliteGraph::from_arena` and the `leyline_fs` FFI could not read a
  daemon's arena. The published image is now stamped rollback-mode, and
  `current_root` hashes exactly the published bytes. `leyline load`
  normalises a WAL-mode `.db` the same way. mache opens images as files
  and was not affected. Found by an end-to-end test of the v0.20.5
  binary.

- **`leyline daemon --mount` fails in a build without the `mount`
  feature** (bead `ley-line-open-2be4a7`). The release binaries are built
  without it, and the daemon ran headless when asked to mount, so the
  caller got no mount and no failure. It now refuses at startup and names
  the feature.

- **A mount edit is checked against the bytes its own writer read, so a
  second writer's edit is refused with `ESTALE`, never landed unchecked or
  lost** (bead `ley-line-open-5da276`). The base of an edit (ADR-0042 P2)
  and its pending bytes were kept per file per mount. When two FUSE opens
  edited one file, the second inherited the first's base, took the file
  after the first's flush as its base once that flush dropped it, and
  shared one overlay with the first. Its edit landed over bytes it never
  read, interleaved with the first's bytes, or was carried away by the
  first flush while its own `close` and `fsync` reported success. Each
  FUSE open is now its own handle with its own base, taken at the open,
  and its own pending bytes: a read through the handle sees its edit,
  every other read sees the stored file, and a node is sized as its
  largest edit in progress. After a handle's flush lands, its base is the
  file it wrote, held until `release`. A handle whose base no longer
  matches the file gets `ESTALE` at `flush` and `fsync`, and every later
  edit through it gets the same until the file is opened again. The mount
  asks the kernel for `FUSE_ATOMIC_O_TRUNC`, so `open(O_TRUNC)` truncates
  the new handle's own edit. A kernel without it sends the truncate as a
  SETATTR naming no handle, which goes to the handles open for writing on
  the file. With none open (`truncate(2)` by path), the truncate lands
  through the write path before it returns and leaves no edit behind.
  NFSv3 has no
  opens and names no client on a WRITE, so an NFS edit is the mount
  handle's: its base is taken when the file's first uncommitted write or
  truncate arrives and held until the COMMIT of the file's last staged
  node lands. A COMMIT whose file moved since then (another mount, a batch
  splice, or the COMMIT of another node of the same file) is refused with
  `NFS3ERR_STALE`, which the client reports as `ESTALE`; before, the first
  COMMIT dropped the base and the second landed unchecked. Two NFS clients
  writing the same node still share its staged bytes, since nothing on the
  wire tells them apart. A batch splice no longer drops edits in progress
  to the nodes it rewrites; their flushes refuse them as stale. `Graph`
  gains `note_base_as`, `write_content_as`, `read_content_as`,
  `truncate_as`, `flush_node_as` and `release`, defaulting to the methods
  that name no handle.

- **An edit that empties a node lands at its flush** (bead
  `ley-line-open-8a26d8`). Its flush returned success without landing,
  and the empty edit stayed pending: the node read and sized as empty
  through the mount while the stored file kept its text, and `: > f`
  over NFS never committed. It now reaches the write path like any other
  edit, which refuses it when the file it makes does not parse.
## [0.20.5] — 2026-10-13

Publication safety. A publisher that dies mid-publish no longer wedges
readers of the control block, and a reader facing an abandoned publish
stays on the last snapshot it read instead of an empty one. Every
publisher now takes a publish lock on the control file; mache's matching
release takes the same lock, so move mache and leyline together. Mount
edits stay out of the database until their flush lands, so a snapshot no
longer publishes half an edit. This also corrects v0.20.4's claim that a
refused mount edit is discarded: through the real write path its text
stayed in the node and was published. Found by a design review of the
proposal stack. The wire stays v1 with `SCHEMA_VERSION` 0.20.4 (no schema
change), the projection stays `projection-v6`, and the control block
stays VERSION 3.

### Fixed

- **An unflushed mount edit no longer reaches the database, so a snapshot
  never publishes half an edit** (beads `ley-line-open-5d8246`,
  `ley-line-open-5d925d`). A write to a node of a parsed file used to
  update `nodes.record` at once, outside any proposal. Any publish before
  the flush (another file's `fsync`, a `propose`, a reparse) handed
  out-of-process readers half-written text beside the old source, and
  after a restart the text stayed, because a reparse skips a file whose
  stored hash has not changed. Pending bytes now stay in the mount until
  the flush lands them through the source writer; reads and sizes of the
  node see them. A refused edit is dropped from the mount and leaves
  nothing to restore: before, the restore re-proposed the stored bytes,
  the parse skipped the file as unchanged, and the refused text stayed in
  the node and was published.

- **A publisher killed mid-publish no longer wedges the control block**
  (bead `ley-line-open-0a8c14`). It left the seqlock counter odd: readers
  spun forever, and the next publish turned the counter even before
  writing, so readers could copy that publish half-written. A publish now
  holds an exclusive lock on the control file for as long as the counter
  is odd; a publish that finds the counter already odd keeps it odd and
  ends even over a whole payload. A reader that finds the counter odd and
  the lock free, unmoved while it holds the lock shared, knows that
  publish will not finish. It answers the last consistent snapshot its
  handle read, so a polling mount stays on its current arena; a handle
  that has read none answers the zero root ("nothing published"), which
  every consumer refuses to load data under, with the path and size
  copied under the lock. It never hangs and never returns a torn root.
  Every publisher must take the lock: one that does not (a publisher
  built before this release, or mache before its matching release) can
  be overlapped by another publisher, and readers treat its odd counter
  as abandoned. Move every process that publishes to one control block
  (mache, and the ley-line receiver through its `leyline_core` pin) to
  this release together.

- **Tests wait on events, not time.** The control block tests hold a
  publish until the reader reports it has found the publish lock held,
  and the writer-monotonicity test advances when the reader reports a
  read, instead of sleeping or polling a deadline. The WAL reader pool's
  p99 latency budget joins its throughput floor in the perf tier
  (`LLO_PERF_GATES=1`): both measured the machine as much as the pool,
  and `task ci` keeps the structural assertion that readers are checked
  out concurrently.
## [0.20.4] — 2026-10-13

Proposals and write safety. A write can now name the bytes its author
read and is refused, with nothing changed, when the file moved since
(ADR-0042): over the daemon (`read_source` / `propose`, also MCP tools)
and through the mount (`ESTALE`). A write is one SQLite transaction and
is synced before it is acknowledged; a refused mount edit is discarded,
not left behind; growing the arena no longer overwrites the published
image. The daemon wire gains two additive ops, so `SCHEMA_VERSION` moves
to 0.20.4 with a new `clients/go/leyline-schema` tag. The projection
stays `projection-v6`, the wire stays v1 and the control block stays
VERSION 3 (control block v4 is ADR-0041, not yet implemented).

### Added

- **A mount edit is refused with `ESTALE` when its file moved since the
  edit began, and a refused edit is discarded** (bead
  `ley-line-open-843e03`). The mount takes an edit's base — the hash of
  the file's stored bytes — when the file is opened for writing (FUSE) or
  at the first write after the last flush (NFS), and proposes the edit
  against it. A file changed by someone else in between is refused:
  FUSE answers `ESTALE`, NFS an I/O error. Any refused edit, stale or
  invalid, is now discarded rather than left behind: the node reads as
  the stored file again and the reason is recorded in `_errors`.
  `SourceWriter::write` takes the base; `Graph::note_base` is new;
  `leyline_fs::graph::StaleWrite` is the typed refusal. A client that
  reads, closes and reopens a file to write takes its base at the reopen;
  for a check against what an agent read, use the daemon's `propose`.

- **Daemon ops `read_source` and `propose`: write source files over the
  socket and MCP, refused if they moved since you read them** (bead
  `ley-line-open-609525`). `read_source {path}` returns a file's
  content, its `blob_hash` and the arena's `tree_root`, read together.
  `propose {writes: [{path, base, content}]}` applies the writes as one
  change on the daemon's single writer and publishes it; when a file
  moved since its `base` was read, nothing is written and the response
  carries `stale {path, expected, current}`. Both are MCP tools;
  `propose` is in its own cloister group, `write`, so a policy can grant
  reads without writes, and it emits `daemon.propose`. The capnp
  additions are additive; `SCHEMA_VERSION` moves to 0.20.3 and the Go
  bindings are regenerated.

- **Proposals: several files written as one change, refused if any moved
  since it was read** (bead `ley-line-open-d25ec4`; ADR-0041 draft P1-P2).
  `source_write::propose(grant, writes)` takes each file's path, the blob
  hash its author read (`Base::Blob`, or `Base::Any` for no check) and its
  new bytes. It is refused whole, with nothing changed, when a path is
  outside the grant, a file no longer holds the blob its author read
  (a typed `Stale` naming the path and both hashes), a file does not
  parse, or a path repeats; otherwise every file lands in one parse pass
  and one transaction. `write` is now its one-file, unchecked case.

### Documentation

- **Three leftover merge markers removed from this file.** Bare
  `||||||| <commit>` lines from an earlier conflict resolution sat in the
  0.20.2 and 0.20.3 sections; the entries around them are unchanged.

- **ADR-0041 (publication) and ADR-0042 (proposals), both Proposed**
  (bead `ley-line-open-d70f99`; ADR-0040 D7). ADR-0042: a write names
  the bytes its author read and is applied whole or refused whole —
  file bases, the daemon's `read_source`/`propose` and the mount's
  `ESTALE` are implemented; node bases and the closure check are open.
  ADR-0041: publication becomes immutable snapshot files of whole
  proposals under control block v4 with `(epoch, seq)` and one
  producer; `current_root` is retired for `treeRoot`; transport carries
  what proposals carry. ADR-0040's D7 points to both, and its citation
  of cloister ADR-0013/0030 is corrected.

### Fixed

- **FUSE `fsync` reports a refused edit** (bead `ley-line-open-843e03`).
  It logged a failed flush and returned success when publishing worked,
  so a client was told a discarded write was durable.

- **A parse or write is one transaction, including its `_meta` stamps**
  (bead `ley-line-open-1360fd`). The pass committed its rows, then swept
  orphaned directories and stamped `_meta` (`derived_from` among them)
  as separate commits, so the mount and socket readers, which read
  `live.db` through the WAL pool, saw the new `_source` under the old
  `derived_from`, and a failure while stamping left the two disagreeing
  for good. COMMIT now follows the sweep and the stamps; only the index
  builds, which change no query result, and the head write run after it.

- **The WAL reader-pool latency gate no longer fails a healthy pool on a
  loaded machine** (bead `ley-line-open-7c88ec`).
  `concurrent_readers_beat_pre_15b_mutex_shape` required p99 read
  latency under 10 ms and failed at 10.14 ms while the pool beat the
  mutex baseline 1.45x with every reader checked out at once. The gate
  guards against a fall back to DELETE-journal latency (120–250 ms p99);
  it is now 50 ms. Readers serializing on a lock stays caught by the
  test's structural checkout assertion. The control block's torn-root
  test (`a_reader_overlapping_a_publish_never_sees_a_torn_root`) asserted
  one completed read per publish, which a correct seqlock does not give
  (one spinning read can span several publishes) and a starved reader
  missed; it now asserts that a read was in flight during every
  half-written root, waiting up to 5 s for the reader to run.

- **A mount write acknowledged at fsync is on disk, not only in the page
  cache** (bead `ley-line-open-0a9931`). `live.db` ran WAL with
  `synchronous=NORMAL`, which does not sync the WAL on COMMIT, so the
  write v0.20.3 reports as stored when the client's fsync, close or NFS
  COMMIT returns survived a daemon crash but could be lost on power loss
  or an OS crash. The writer now runs `synchronous=FULL`: one WAL sync
  per write transaction. The guarantee is `fsync(2)`'s; on macOS that
  does not reach past the drive's cache (`F_FULLFSYNC` is not set).

- **Growing the arena no longer overwrites the published image**
  (bead `ley-line-open-5a0f07`). Buffer offsets derive from the arena's
  file length, so when a snapshot grew the file in place while buffer B
  held the published image, B moved and the write into A covered the
  image readers had verified, before the new root published. A reader
  without the root check (the warm-start fallback) or a crash mid-write
  could lose both images. A growing snapshot now builds the larger arena
  beside the old one (`leyline_core::write_grown_arena`), fsyncs it and
  renames it into place, and advertises the new size together with the
  new root; a reader holding the old arena keeps reading what it
  verified.

- **`task release:publish` waits out the release run without exhausting
  the GitHub API quota** (bead `ley-line-open-b53aec`). It watched the run
  with `gh run watch`, which re-fetches every job each 3 s; publishing
  v0.20.3 hit `HTTP 403: API rate limit exceeded` while the release run was
  still building, so the task failed on a release that then succeeded. It
  now asks for the run's status once per `RELEASE_POLL_SECONDS` (30 s),
  retries a failed query (`RELEASE_RETRY_ATTEMPTS`, 5, at
  `RELEASE_RETRY_DELAY_SECONDS`, 60 s), fails on any conclusion but
  success, and gives up after `RELEASE_MAX_POLLS` (120). `tools/tag_release.sh`
  now says why it refuses a checkout other than `main` instead of exiting 1
  silently.

## [0.20.3] — 2026-10-12

Patch release: a write through an NFS mount is in the stored source when
its fsync or close returns. The projection stays `projection-v6`, the wire
stays v1, the control block stays VERSION 3, and `SCHEMA_VERSION` stays
0.20.2 (no `clients/go/leyline-schema` change, so no new schema tag).

### Fixed

- **An NFS mount write is in the stored source when its fsync or close
  returns** (bead `ley-line-open-3c4893`). The NFS server answered every
  WRITE `FILE_SYNC` and had no COMMIT, so it spliced a write into its file
  200 ms after writes went quiet: fsync returned before `source_blobs` held
  the bytes, a slow multi-chunk writer could be spliced mid-stream, and a
  refused splice was only logged. A WRITE is now answered `UNSTABLE` and
  spliced at the client's COMMIT (sent at fsync and close), a `FILE_SYNC`
  WRITE is spliced before it is answered, and a refused splice fails the
  COMMIT or WRITE with `EIO`. A truncate with no write after it (`: > f`
  sends no COMMIT) is still spliced after 200 ms. The NFS layer is now
  `nessie-nfsserve` 0.3.1, a fork of `nfsserve` 0.11.0 that adds COMMIT
  and stability-aware WRITE replies; it replaces `nfsserve` 0.10.2. The
  release smoke and the mount test read the stored source straight after
  the fsync instead of waiting for it.

## [0.20.2] — 2026-10-11

Patch release: the first rungs of ADR-0040 (the write boundary), a security
fix to the mount, and the defects found by running the built binary end to
end. The projection stays `projection-v6`, the wire stays v1, and the
control block stays VERSION 3. `SCHEMA_VERSION` moves to 0.20.2 because
`Head` gains two additive fields; the matching
`clients/go/leyline-schema/v0.20.2` tag is published with this release.

- **Identity (D1).** `Head.treeRoot` and `Head.parserId` name the parsed
  tree and the derivation that produced it, independent of run, directory
  and mtime; `leyline verify-head` recomputes both.
- **One write path (D3).** Every write — `leyline splice`, the daemon's
  mount, `leyline serve`'s mount — stores the bytes in `source_blobs` and
  re-projects the file exactly as a cold parse would. BREAKING for library
  callers: the `leyline_ts::splice` re-projection functions are removed.
- **Rebuild (D6).** The arena records `_meta.derived_from`, and
  `leyline rebuild` reproduces an arena from `source_blobs` alone.
- **Mount.** The daemon's mount reads and writes `live.db` directly (D4),
  holds its mount while serving and releases it on exit, commits an NFS
  write once, whole, and — SECURITY — listens for NFS on loopback only
  (it listened on `0.0.0.0`, unauthenticated and writable). Unmounting
  commits the last NFS write, a macOS mount reports a source file's own
  mtime, and the mount tests mount the daemon's own backend (our NFS
  server on macOS, not fuse-t).
- **Daemon.** SIGTERM shuts it down gracefully; the `query` op returns
  integers, reals, NULLs and blobs instead of `""`; an over-long socket
  path is an error instead of a panic.
- **SECURITY:** rustls 0.23.45 (GHSA-2mjx-qc3c-rqvc).
- **Release and CI.** The built binary is smoked end to end in every
  `task ci` and before every tag; CI's compiler cache now hits (0.1% →
  100% Rust hits, about 21 → 10 minutes).

### Added

- **`task index:clones` reports exact structural clones** (`tools/clone_index.sh`,
  bead `ley-line-open-6e9f79`, tier 1). It parses `rs/` into a scratch arena
  and groups every `function_item` by `_ast.node_hash`, so a group is a set of
  functions that are the same tree token for token. A copy nested inside
  another reported copy is not counted twice. Groups are ranked by lines x
  copies; `OUT=<file>` writes the markdown report to a file. On this tree it
  finds 44 groups of 6+ lines and 781 duplicated lines. Renamed copies
  (tier 2) and the concept-to-sites map (tier 3) are not part of it.
  `task index:clones:fixture-test` runs in `task ci` and proves an exact pair
  groups while a renamed copy and a nested copy do not.

- **ADR-0040 — The write boundary: source and manifest are the data, the
  arena is a cache** (`docs/adr/0040-the-write-boundary.md`, review bead
  `ley-line-open-e79c0f`). One SQLite arena was serving two products, a
  regenerable index for mache and the system of record for mount, splice and
  cloister edits, and every root tried to name both. The ADR models the fix
  as rings applied to bytes: ring 0 is `source_blobs` plus a manifest with one
  writer and a scheme-tagged `treeRoot` beside the run receipt `Head.rootHash`;
  ring 1 is the arena as a derived, rebuildable cache; ring 2 is a workload
  holding a slice grant whose writes cross one checked API. Decisions D1–D7,
  falsifiers F1–F7, and the sequencing (v0.20.1 first, then `treeRoot`, the
  mount through the WAL pool, the one write API, projection-v7 with one AST
  copy, `derived_from` and rebuild, then the publication ADR with control
  block v4 in lockstep with mache). Work beads `f2df7f`, `f2ee9f`, `f2ffbd`,
  `f30fdf`, `f31efd`, `d70f99`. Proposed; no behavior changes in this entry.

- **`Head.treeRoot` and `Head.parserId`: the tree identity beside the run
  receipt** (ADR-0040 D1, bead `ley-line-open-f2df7f`). `Head.rootHash` folds
  over the capnp segments one run wrote; the segment files are truncated per
  run and unchanged files emit nothing, so an incremental parse's root covers
  only the re-parsed files (bead `0c80c7`), and the source record carries the
  absolute path, mtime and size, so the same bytes in another directory hash
  differently (bead `143002`). It stays what it is: a run receipt. `treeRoot`
  is a tagged fold (`leyline/tree-root/v1`) over every `_source` row as
  (relative path, content hash), computed after COMMIT from the whole table,
  with `parserId` as its params; a cold parse, an incremental parse, a scoped
  reparse, a second directory and a touched mtime of the same bytes yield one
  `treeRoot`, and one changed byte changes it. `parserId` is a tagged fold
  (`leyline/parser-id/v1`) over the IR and projection schema versions, the
  extraction, injection and query-set epochs, and every compiled grammar's
  node-kind and field tables (`TsLanguage::all`, `TsLanguage::grammar_digest`),
  so two arenas with the same source under different derivations never share
  a cache key. Both are additive `Head` fields (ADR-0014 §1; Go bindings
  regenerated); a head written before them reads as not stamped. New command
  `leyline verify-head <db>` recomputes both from the arena and exits non-zero
  on a mismatch, a pre-ADR-0040 head, or an unreadable head. Because the
  public Go schema module changed, `SCHEMA_VERSION` moves 0.18.1 → 0.20.1;
  the matching `clients/go/leyline-schema` tag is published by the next
  release's tag step (the release gate's "schema bumps with this release"
  state). Consumers pinned to `v0.18.1` keep working: the fields are
  additive and a `Head` without them reads as before.

- **Release smoke: the built binary runs end to end before a tag** (bead
  `ley-line-open-7c6b7e`). `tools/cli_smoke.sh` drives one `leyline` binary on
  a two-language fixture: `--version`, `parse` (every source in
  `source_blobs`, every `_ast` row hashed), `verify-head`, a `splice` that is
  stored and restamps the head, a syntax-breaking `splice` that leaves the
  database byte-identical, the over-long socket path error, the daemon's
  `status`, `leyline_version` and `query` ops, and SIGTERM shutdown; with
  `--mount`, a write through the mount that is stored, read back, and the
  mount detaching on SIGTERM. Tasks `cli-lib:smoke`, `cli-lib:smoke:mount`
  and `cli-lib:smoke:bin`. `cli-lib:smoke:dev` runs in `task ci` on every
  PR: one debug build with `mount`, smoked headless and mounted (the smoke
  takes about a second; the build is the cost). Root `release:smoke` smokes
  the shipped release build and `release:publish` runs it before tagging;
  `release.yml` smokes each natively built target and the release dry-run
  smokes its build. Its first runs found the five defects below.

- **`_meta.derived_from` and `leyline rebuild`: the arena says what it was
  derived from, and is rebuilt from it** (ADR-0040 D6, bead
  `ley-line-open-f31efd`). Every parse, including a scoped pass and a write
  through the one write path, stamps `_meta.derived_from` as
  `<treeRoot hex> <parserId hex> <projection_schema_version>`, the same
  `treeRoot` and `parserId` the head carries. New command `leyline rebuild
  <from.db> <into.db> [--path P]...` reads ring 0 alone (the `_source`
  manifest and `source_blobs`, through the fail-closed `source_bytes`) and
  projects it into a new arena through the cold parse, reading nothing from
  disk; the source tree need not exist. It refuses an arena with no
  `derived_from`, one whose `_source` set no longer folds to the stamped
  `treeRoot`, one stamped with another `parserId` (a different derivation:
  reparse the tree with this binary instead), a missing or mismatched blob,
  a file that no longer parses, and a target that already exists. A whole
  rebuild must land the stamped `treeRoot`; `--path` rebuilds a
  sub-manifest. Arena-resident query overrides are carried, since they are
  a `parserId` input. Tests close F3 as stated (cold parse, writes, rebuild
  into a fresh arena: the logical row sets, `treeRoot` and `derived_from`
  agree) and F5 (a sub-manifest rebuild matches the full arena's file images
  modulo `file_id`). The gate found that `node_content.lang` and
  `node_content.raw_kind` are not functions of `node_hash` (first writer
  wins, and a write leaves the replaced value behind); they are excluded
  from the gate by name and tracked as bead `ley-line-open-b5d354` for the
  projection-v7 break.

### Changed

- **CI's compiler cache is refreshed every run and holds a whole `task ci`**
  (bead `ley-line-open-0988f0`). In run 38162088279, test binaries ran for
  about 2 of 26.7 minutes; the rest was compilation, and sccache hit 3 of
  2,198 Rust compiles (0.1%). Two causes:
  - **The cache was frozen.** Its key was one per `Cargo.lock`, and
    `actions/cache` skips the save after an exact-key restore. CI only ran
    on push to `main`, so PRs into `integration` restored the one `main`
    entry ever written for the lockfile, which was saved after `test:perf`
    and held mostly release-profile artifacts.
  - **The cap was too small.** At `SCCACHE_CACHE_SIZE: 2G` the cache filled
    mid-run and evicted the run's own artifacts.

  Now ci.yml also runs on push to `integration`. Restore and save are
  separate steps. Push runs save a fresh entry, keyed by run id and taken
  before `test:perf`; PR runs restore the newest one without spending the
  Actions cache budget. The cap is 6G. `lint:cache-contract` asserts the
  per-run key and the push-only save.
- **`lint:feature-reachability` type-checks instead of building.** Its
  not-shipping rows now run `cargo check --lib --tests`, not
  `cargo test --lib --no-run`, which still catches a break confined to
  `#[cfg(test)]` (proven by planting one). The lint now runs after `check`
  so it reuses that step's dependency metadata. It was the second-slowest
  CI step (297 s).
- **`cli-lib:test:vec` and `cli-lib:test:text-search` are one task**,
  `cli-lib:test:search` (`--features vec,text-search`). Nothing is gated on
  either feature being absent, and `install:full` ships them together. They
  were two full rebuilds of `leyline-cli-lib`.

### Fixed

- **The mount tests mount what the daemon mounts, and an NFS unmount
  commits the last write** (bead `ley-line-open-a384f4`). On macOS
  `mount_round_trip` mounted over FUSE through fuse-t, which the daemon does
  not use there (its macOS default is our NFS server), so the shipped macOS
  mount went untested by it and every flake it had was fuse-t's: each
  fuse-t server listened on port 52100 and outlived its unmount by seconds,
  and the next mount collided with it. The tests now mount through
  `cmd_serve::mount_backend` on `default_backend()` with an ephemeral NFS
  port; the fuse-t process handling (pid scans, orphan reaping) is gone, and
  the wedge falsifier wedges an in-process graph instead of SIGSTOPping a
  fuse-t server. `serve_nfs` now returns an `NfsServer` that the mount
  guard owns: dropping the guard unmounts, then stops the server and
  commits its staged writes before returning. Before, the server task was
  detached, so a write in its last 200 ms idle window was not in the
  daemon's final snapshot.

- **A macOS mount reports a source file's own mtime** (bead
  `ley-line-open-ca51fa`'s NFS half, found by the test above on its first
  NFS run). The NFS server reported the current time for every directory,
  so `stat` on a source file's entry never showed the file's mtime on
  macOS; FUSE was fixed and NFS never was. It reports the current time only
  for directories whose stored mtime does not move with their entries (the
  root and structural directories, whose cached listings an NFSv3 client
  would otherwise reuse), and the stored mtime for the rest. The new
  `Graph::mtime_tracks_entries` says which: in the SQL projection, every
  node of a parsed file (nid >= 0).

- **SECURITY: rustls 0.23.40 → 0.23.45** (bead `ley-line-open-4108fe`,
  GHSA-2mjx-qc3c-rqvc, Dependabot alert #3). Versions from 0.23.13 up to
  0.23.45 accept TLS 1.3 handshake messages across encryption-level
  boundaries. rustls is a transitive dependency; `rs/Cargo.lock` now pins the
  patched release (and rustls-webpki 0.103.13 → 0.103.15 with it).

- **SECURITY: the NFS export listens on loopback only** (bead
  `ley-line-open-95d08b`). `daemon --mount` and `serve` with the NFS backend
  (the macOS default) listened on `0.0.0.0`, though the mount itself
  connects to `127.0.0.1`. The export has no authentication, and since
  ADR-0040 D3 a write through it reaches the arena, so any host that could
  reach the port could read the projected tree and write to it. Both now
  listen on `127.0.0.1` through one `cmd_serve::nfs_listen_addr`.

- **`daemon --mount` keeps its mount while it serves and releases it on
  exit** (bead `ley-line-open-8fbf58`). The daemon bound its FUSE session
  inside the match arm that created it, so the session dropped — and
  unmounted — as soon as the arm ended: on Linux, where FUSE is the default,
  the mount served nothing past startup. On NFS nothing ever ran `umount`,
  so the daemon and `serve` exited leaving the kernel holding a mount whose
  server was gone, and any access to it hung. One `cmd_serve::mount_backend`
  now mounts for both commands and returns a guard (the FUSE session, or an
  NFS mount whose drop runs `umount`, then `umount -f`); the daemon holds it
  until shutdown and drops it before the final snapshot.

- **The daemon's `query` op answered every non-text value with `""`** (bead
  `ley-line-open-7854b8`). Each column was read as a Rust `String` with the
  error defaulted away, and only SQLite TEXT converts, so `SELECT count(*)`
  returned `""`, and so did every integer, real, NULL and blob. Values are
  now rendered by storage class as the wire text the schema (`values:
  List(Text)`) and the protocol fixture (`SELECT 1` → `"1"`) declare:
  integers and reals in decimal, text as itself, blobs as lowercase hex, and
  NULL as JSON `null`, distinct from the empty string.

- **SIGTERM now shuts the daemon and `serve` down gracefully** (bead
  `ley-line-open-7a9498`). Only Ctrl+C was handled; SIGTERM — what `docker
  stop`, launchd and systemd send, and the OCI image runs the daemon — killed
  the process with status 143, skipping the final snapshot and leaving the
  socket, the arena lock and owner files, and any mount behind.
  `ShutdownSignals` installs SIGINT and SIGTERM handlers up front, failing if
  either cannot be registered, and both end the wait.

- **macOS mount builds launch** (bead `ley-line-open-b7ab7f`). A binary built
  with `mount` (`task install:full+mount`, `release:mount`) linked
  `@rpath/libfuse-t.dylib` with no rpath, so dyld refused to start it for any
  command. fuser links fuse-t through the `pkg-config` crate, which drops the
  `-Wl,-rpath` that `rs/pkgconfig/fuse.pc` declares; `cargo test` hid it by
  exporting the link search path to dyld. `leyline-cli`'s build script now
  adds fuse-t's library directory to the binary's rpath on macOS mount
  builds.

- **An NFS write is committed once, whole, not once per chunk** (bead
  `ley-line-open-b6d217`). NFSv3 has no close, and nfsserve hands the server
  neither COMMIT nor a last-chunk mark, so `LeylineNfs::write` spliced every
  WRITE RPC as it arrived: a client writing a file as SETATTR(size), WRITE,
  WRITE published each torn intermediate state (`<p>wor</p>` on the way to
  `<p>world</p>`), re-projected the file once per chunk, and refused chunks
  whose partial bytes did not parse. A WRITE now stages its bytes in the
  node's record (reads of the node see them at once) and the staged nodes
  are committed through the one write path when writes have been quiet for
  200 ms (hf-mount's debounced flush), before any create, remove, rename or
  mkdir, and when the server is dropped. SETATTR to a nonzero size now
  truncates (or zero-extends) to that size; it was ignored and reported as
  done. Covered by in-process tests that replay a client's RPC sequence
  against the real SQLite graph (`nfs::tests::write_sequences`, run by
  `fs:test:cdc`, which now enables `nfs`).

- **A write to a token of a parsed file is no longer validated as a whole
  file** (bead `ley-line-open-b6d217`). With a default language set (the
  daemon's `--language`), a mount write to an AST leaf — which has no file
  extension — was parsed alone as a file of that language and refused:
  `util`, a Go package name, is not a Go file. A node inside a parsed file
  is a fragment, and the write path already validates the whole spliced
  file when it lands (ADR-0040 D3); standalone records keep their
  validation.

- **The macOS mount tests no longer fail in streaks** (bead
  `ley-line-open-e5c8be`). fuse-t serves each mount through a `go-nfsv4`
  server that listens on 127.0.0.1:52100 (52101 if taken), does not exit
  when its mount is unmounted, and lives until its mounting process exits —
  then takes seconds more to go. So each run's servers were still exiting
  when the next run mounted, and fuse-t's log showed the failing mount every
  time was the one reusing 52100 the second the previous 52100 server died:
  reads failed with EIO and the FUSE channel closed under the session
  ("Short read of FUSE request header (0 < 40)"). A failed run's server,
  killed at the deadline, failed the next, hence streaks. fuse-t 1.2.1 cannot
  be moved off the port (`listen_addr` moves the server but not the port it
  mounts). `mount_round_trip` now waits for attachment through the mount
  table instead of spinning reads under the mount, stops each mount's
  server once its session has unmounted, clears stale servers a crashed run
  left (orphaned, serving a test temp dir — nothing else's), surfaces a
  failed call as itself rather than as a wedge, and prints the mount's own
  warnings and errors. Unchanged integration on a clean host: 5 passes then
  5 failures in a row; with these changes 10 of 10.

- **BREAKING: one write path; a written file is stored and projected exactly
  as a cold parse of its bytes** (ADR-0040 D3, beads `ley-line-open-f2ffbd`,
  `0d3b72`, `143f17`). Three writers changed a file's bytes in an arena and
  each left it inconsistent: the splice re-projection set
  `_source.content_hash` to a hash with no `source_blobs` row, wrote `_ast`
  with `node_hash` NULL and no `node_content`, `node_child` or `_ast_blob`
  rows, and the byte reader fell back to the unverified file on disk.
  `leyline_cli_lib::source_write::write(grant, path, bytes)` is now the only
  writer: it refuses a path outside the grant (`Grant::Paths`, ADR-0029's
  sub-manifest) or one the arena does not hold, refuses bytes that do not
  parse, then hands the bytes to the cold parse as that one file's content,
  so the bytes land in `source_blobs`, every IR row a cold parse writes is
  written, and `treeRoot` is recomputed and stamped. `leyline splice`, the
  daemon's mount and `leyline serve`'s mount all call it; `leyline-fs`
  computes an edit's bytes and hands them to an installed
  `graph::SourceWriter`, and refuses the edit when none is installed.
  `leyline_ts::splice::source_bytes` verifies the bytes against
  `content_hash`, fails closed on a hash with no blob, and no longer reads
  the disk. The cold parse opens its transaction before the stale-row sweep,
  so a pass that fails restores the rows it deleted. Removed:
  `leyline_ts::splice::{reproject, reproject_source, splice_and_reproject,
  splice_db_bytes}`. A written file's bytes live in the arena only; a later
  full-tree parse that reads the file from disk replaces them. The cli-lib
  mutation slice now builds with `mount` as well as `vec`, so mount-gated code
  (`cmd_serve`, the mount's writer) is mutated in a build that compiles it.

- **A truncated or unreadable `head.capnp` no longer restarts the signed chain
  at generation 1** (bead `ley-line-open-0c8ee7`). `read_head_for_chain`
  returned "no parent, generation 1" on any read, framing or decode error
  before the trust check ran, so deleting or truncating the head silently
  re-rooted the chain even with `LEYLINE_HEAD_REQUIRE_SIGNATURE` set. Only a
  head that does not exist starts a chain now; an existing head that cannot be
  read fails the parse with an error that names the refusal, and the head is
  not rewritten. Deleting the file is the deliberate way to start over.

- **`leyline daemon` no longer panics when its socket's staging path is too
  long for `sun_path`** (bead `ley-line-open-d923b7`, reported by mache's
  release parity run). The owner-only bind staged the socket at
  `<dir>/.leyline-sock-stage-<pid>/socket`, about 27 bytes longer than the
  final `<dir>/default.sock`; with `HOME` under macOS `TMPDIR` the final path
  fit the 104-byte limit and the staged one did not, so the daemon panicked
  with exit 101 and left the staging directory behind. The staging name is
  now `.s<pid>/s`, no longer than the final socket's own name; a staged path
  that still does not fit is an error naming the limit and both paths; every
  bind failure is returned through `socket::spawn` and the daemon instead of
  panicking, and the staging directory is removed on every path out.
  `socket::spawn` now returns `anyhow::Result<PathBuf>`.

- **A write through the daemon's mount is durable; the mount reads `live.db`
  through the daemon's reader pool instead of a private copy** (ADR-0040 D4,
  bead `ley-line-open-f2ee9f`; closes `192018`). `leyline daemon --mount`
  built a `HotSwapGraph` over a deserialised copy of the arena: a FUSE write
  edited that copy and `fsync` published it from there, `live.db` never saw
  the edit, the daemon's next snapshot republished `live.db`, the mount
  hot-swapped onto it and the edit was gone; a restart warm-started without
  it. Serving the mount from the copy also cost four image-sized copies per
  save (bead `af6c9d`) and a full reserialise per write (bead `af79bb`).
  `SqliteGraphAdapter` now has two backings: the image pool it always had,
  and a `LiveSource` that hands out pooled read connections and the owner's
  single writer. The daemon's mount uses `LiveDbSource` over its own
  `live_db`: reads are the WAL's committed state with zero copies, writes go
  through the one writer every daemon op uses, and `fsync` publishes through
  `snapshot_to_arena`. `HotSwapGraph` is unchanged for `leyline serve` and
  other out-of-process arena readers. Falsifier
  `a_mount_write_survives_a_reparse_of_another_file_and_a_restart`: write
  through the mount, reparse a different file, snapshot, read back through
  the mount and the daemon's readers, drop everything, reopen `live.db`
  cold; every read returns the written bytes.

## [0.20.1] — 2026-10-10

Patch release with one breaking change for control-block consumers: the
arena control block is published under a seqlock and `.ctrl` VERSION moves
2 → 3, so a reader can no longer observe a half-written root. Every process
that shares a control block must move together; mache's `internal/control`
reader pins `Version = 2` and must bump to 3 and adopt the seqlock read loop
(load the sequence; if odd, retry; copy path, size and root; reload; accept
only if both loads agree). A v2 reader refuses a v3 control file by name
rather than mis-reading it. The projection stays `projection-v6`; the wire
stays v1. The remaining entries are the fixes that landed on `integration`
after v0.20.0: scoped LSP symbol positions, the token-map export cost, the
mount's control mmap and cached path lookups, and the mount test's deadline.

### Changed

- **BREAKING: the control block is published under a seqlock; `.ctrl`
  VERSION 2 → 3** (bead `ley-line-open-49a1ef`). The V2 writer stored the
  296-byte payload (arena path, size, `current_root`) and then bumped the
  counter at `[8..16]` once, so a reader that overlapped a publish could
  copy half of the old root and half of the new one and had no way to
  tell. The V3 writer increments the counter to odd (AcqRel) before the
  first payload byte and to even (Release) after the last; the reader
  loads the counter, retries while it is odd, copies the payload with
  volatile loads, fences (Acquire), reloads the counter and keeps the copy
  only when the two loads agree. `current_root`, `arena_path` and
  `arena_size` each return one whole published value. `open_or_create`
  rejects a V2 file with an error naming both versions; the layout
  (offsets, magic, 4096 bytes) is unchanged, only the counter's meaning
  is. Every process sharing a control block must move together: mache's
  `internal/control` reader pins `Version = 2` and must adopt the seqlock
  read loop (odd → retry; before ≠ after → retry) alongside the version
  bump. Closing tests: `a_reader_overlapping_a_publish_never_sees_a_torn_root`
  holds the writer between the two halves of its root write until a read
  that started during the hold has resolved, which the V2 protocol fails
  deterministically; `concurrent_publish_stress_yields_only_published_roots`
  performs 10^5 reads against a publishing writer and accepts zero
  never-published roots.

### Fixed

- **The mount test could hang `task ci` forever** (bead
  `ley-line-open-667b3b`). A read or stat on a FUSE mount whose fuse-t
  server has stopped answering never returns, so the test's between-call
  deadline could not end it, and a killed run left the mount and its
  server behind for the next run to trip on. Every kernel-facing call now
  runs under a deadline enforced from outside the syscall; on timeout, or
  on any failed assertion, the test kills the server, force-unmounts, and
  fails with a diagnosis naming the mountpoint and the pids. A falsifier
  (`LEYLINE_MOUNT_WEDGE=1`) stops the server with SIGSTOP and observes the
  diagnosed failure within the deadline with nothing left mounted.
- **Every mount op re-opened the control file and re-compiled its path
  lookups** (bead `ley-line-open-c6cbb4`, clauses 2 and 3). `HotSwapGraph`
  polled `current_root` by opening, statting and mapping the control file
  on every FUSE/NFS op; it now keeps the mapping for its lifetime and reads
  the root through it (a publish through any other handle is shared
  memory, so it is still seen). `resolve_path`, `resolve_ast_segment`,
  `node_display_name` and `node_path` prepare every statement through the
  connection's statement cache; an op that resolved a path segment by
  segment compiled 10–15 statements before, none now. The quadratic
  per-kind sibling rank in `v_node_name` (clause 1) needs a stored column
  and waits on the projection-v7 decision.
- **The token-map export rendered every node's path in the arena** (bead
  `ley-line-open-c6be90`). `get_refs_map` / `get_defs_map` joined the
  recursive `v_node_path` view; SQLite cannot push the join key into a
  recursive anchor, so any export, however small, materialised the display
  path of every node in the arena and built a temporary index over it. The
  export now selects `(token, nid)` and renders paths in Rust through
  `leyline_schema::PathRenderer`, a memoised ancestor walk that names each
  distinct node and each ancestor once. Measured on a synthetic Go corpus
  (one refs-map call, SQLite memory high-water mark): 500 files 421 ms →
  74 ms and 22 MB → 17 MB; 5 000 files 4.76 s → 0.75 s and 42 MB → 26 MB —
  linear in the export's rows instead of in the arena. The per-token
  ordering of paths on the wire is unchanged.
- **LSP symbols attached to another file's node on multi-file arenas**
  (bead `ley-line-open-2b7066`). `merge_symbol` resolved a symbol's
  position against `_ast` with no file predicate, so on any arena with more
  than one file a symbol at a common position (`package main` at 0:0, `func
  main` at row 2) keyed on whichever file's node had the smallest nid, and
  the last file enriched overwrote the others' `_lsp` rows. There is now one
  position→node resolver in `leyline-lsp`, `ast_node_at(conn, file_id, row,
  col, kinds)`, scoped by the file's nid range (a primary-key range search);
  the symbol merge and both binding-record lookups go through it, and
  `merge_lsp_into_ast` takes the source id (`_source.id`, the arena-relative
  path). With an AST present, a file the projection does not hold is an
  error ("parse it before merging LSP data") instead of a graft onto the
  wrong node; a standalone LSP db with no AST keeps its synthetic
  addresses. `leyline lsp --merge-db` resolves the source id from
  `_source.path`. Symbols now
  key on the node at their selection range (the name identifier) rather
  than the smallest token starting on that row.

## [0.20.0] — 2026-09-17

The projection is **v6** (v0.19.1 shipped v4): node ids are file-scoped
integers, `nid = (file_id << 24) | ordinal`, directories negative, and
`_file_index` is gone. A v0.20.0 binary refuses a v4/v5 arena at parse open
and asks for a cold reparse; there is no in-place migration. Consumers that
join by `nid >> 24` reach the file row directly. mache warns on the new
label and reads none of the removed tables.

### Added

- **The cfg-coverage gate is proven red** (bead `ley-line-open-b23c41`).
  `tools/check_mutants_cfg_coverage.sh` — the guard against phantom MISSED
  mutants in `#[cfg(feature)]` modules a slice compiles out — shipped in
  #379 without a fixture that watches it fail, and its first version had been
  a silent no-op. `tools/test_mutants_cfg_coverage.sh` now runs the real lint
  against a copy of the real inputs with one edit each: a gated module added
  without an exclude (red), the same module enabled (green), excluded
  (green), an existing exclude deleted (red), and a slice naming a package
  with no manifest (red, fail closed). It runs in the `ci` chain as
  `lint:mutants-cfg-coverage:fixture-test`.
- **The mount is tested through the kernel** (bead `ley-line-open-aed167`).
  `mount` shipped via `task install:full+mount` with zero tests at any level;
  two build checks proved the backends link and nothing ever read a byte
  through a mounted projection. `rs/ll-open/cli-lib/tests/mount_round_trip.rs`
  parses a fixture, mounts it over FUSE the way the daemon does, and asserts
  what `read(2)` and `stat(2)` return: a leaf's bytes equal the graph's
  `read_content` and the source token, and the source file's entry carries
  the file's own mtime (proven red by stamping the parse time instead). It
  runs in the `ci` chain as `cli-lib:test:mount`; the `cli-lib/mount`
  `ships-untested` ledger row is gone. What the test established about the
  presentation, now written down: a source file is a DIRECTORY of its syntax
  nodes and the leaves are the files, so no entry serves a source file's
  whole bytes, and FUSE reports the file row's size as 4096 like any
  directory — `nodes.size` on that row (#381, `ley-line-open-ca51fa`) never
  reaches a `stat` through the mount; only its mtime does.

### Changed

- **The mutation slices run as a matrix, and `task ci` gets a ceiling sized
  against its variance** (bead `ley-line-open-908b68`). The promotion gate
  ran 80m16s against a 90-minute ceiling. `plan` (no cargo, seconds) emits
  only the scopes with work; the allowlist arm and one leg per scope run
  concurrently, and the aggregate keeps the name branch protection requires
  and fails closed on every non-success upstream result. Wall clock becomes
  max(allowlist, slowest leg). Scope→package ownership lives in ONE table
  (`MUTATION_SCOPE_PACKAGES`) that the excludes, the enumeration prefix,
  scope validation and the planner all derive from; the pairing assertion
  runs in `list-scopes`, the one place the whole picture exists. `task ci`'s
  ceiling moves 30 → 45: steady state measured ~25 min with a 24% spread on
  one commit, so the old 17% headroom was smaller than the variance.
  The first promotion through the matrix (#386) then found the planner and
  the leg disagreeing on what work is: `plan` emits a scope for any Rust
  change in its package, cargo-mutants never enumerates integration tests,
  and a diff touching `ll-open/runtime` only under `tests/` failed the
  runtime leg as MISCONFIGURED. A scoped leg that enumerates nothing from
  its package now makes the distinction the whole-diff check already made:
  paths that do not resolve are MISCONFIGURED; paths that resolve with
  nothing mutable report NO MUTABLE LINES and exit 0, labelled as not a
  pass. `tools/test_mutants_diff.sh` pins both branches.
  The PR carrying that fix (#387) then ran no mutants workflow at all:
  `mutants.yml`'s `paths:` filter listed `rs/**`, the Taskfile and itself,
  not `tools/mutants_diff.sh` — the script its plan job and every leg run —
  while its own allowlist regex named that file as a trigger. The filter now
  carries it, and `tools/lint_workflow_parity.sh` rule 5 keeps the filter a
  superset of the regex's literal files, in both directions of drift.

- **The fs mutation slice excludes what it compiles out, and a guard keeps
  it that way** (bead `ley-line-open-b23c41`). cargo-mutants never evaluates
  `cfg`, so `fuse.rs`, `nfs.rs` and `verified.rs` were enumerated but never
  compiled under the slice's `--no-default-features` — a phantom MISSED on
  healthy code, indistinguishable in a log from a missing assertion.
  `lint:mutants-cfg-coverage` now fails when a cfg-gated module is neither
  enabled by its slice nor excluded from it.

- **`node_child` is documented as not droppable** (bead
  `ley-line-open-87ff3a`). Its `field` column is the ONLY place a
  tree-sitter field name survives — `trait:` vs `type:` under `impl_item`,
  Go's `receiver:`, Python's `bases:` — which is what mache needs to name
  `AdaptiveRepair.default` instead of `Default.default`. TABLE_CONTRACT now
  carries the join and its two measured traps (do not join on ordinal;
  `(parent_hash, child_hash)` is not a key). No schema change.

- **projection-v5: file-scoped integer node ids** (Phase B of bead
  `ley-line-open-17c271`). The SQL projection's node key is no longer the
  node's own ancestry path — an O(depth) TEXT string that was ~72% of arena
  bytes and made identical content cost 5.3× more at directory depth 96 —
  but `nid = (file_id << 24) | ordinal` (pre-order rank; ordinal 0 is the
  file's own node), with directories at `-dir_id`. `parent_nid` and the
  source-order sibling `ord` are stored; names, directories, files, and
  tree-sitter kinds are interned once in `names`/`dirs`/`files`/`kinds`
  (append-only — a directory rename is ONE row, and `file_id`s are never
  reused); the display path is derived (`v_node_path`/`v_node_name` views,
  `node_path`/`resolve_path` resolvers). Every node-keyed column re-typed:
  `_ast` lost `source_id`/`node_kind`/`blob_ord` (file = `nid >> 24`, kind
  interned, blob ordinal = `nid & 0xFFFFFF`), `node_refs`/`node_defs` carry
  `nid`/`container_nid`, `_lsp*` re-keyed with per-file scoping as a nid
  range SEARCH (the pre-v5 prefix-LIKE planned as a full SCAN, and the
  daemon's variant was unanchored — `remove.go` matched `remove.go.bak`),
  `_ast_blob` re-keyed on `file_id`, `_source` gained `file_id`. The daemon
  boundary still speaks display paths in and out (TABLE_CONTRACT §external
  consumers), so MCP consumers see path strings as before; direct-SQL
  consumers (mache, `mache-93e84b`) migrate with the projection. A pre-v5
  arena is REFUSED at parse open and rebuilt by a cold reparse — the
  projection is derived state, and the in-place `parent_id`/span/qualifier
  ALTER migrations are gone with the shapes they patched. The capnp wire
  surface is untouched (Phase A is what made that possible); the Σ segment
  root does not move for identical content. Gates: shuffled-discovery
  Σ+nid equality (F4c) and scoped-reparse bit-locality (F4d) landed
  red-provable BEFORE this change; F4/F4b hold across it.

- **The locator left the hashed preimages** (Phase A of bead
  `ley-line-open-17c271`). `AstNode.nodeId` is now written EMPTY in both
  capnp preimages — the per-file `AstNodeList` blob behind
  `capnp_blobs.blob_hash`, and the `<db>.ast.capnp` segment log folded into
  the signed head. The field was write-only freight: nothing anywhere read
  it back (a node's address inside a blob is its ordinal — in v6 the low
  24 bits of `_ast.nid`, with `_ast_blob.file_id` naming the blob), while
  its presence bound every blob hash to the locator SCHEME — so re-keying
  the projection to integer node ids (Phase B) would have moved every
  `blob_hash` and the Σ lineage with it. The capnp field keeps its `@0`
  slot because persisted blobs pin ordinals; the SQL projection's node key
  was untouched by this phase. Blob hashes and segment
  roots change once, at the next parse generation — a lineage event, not a
  compatibility break; `_meta.projection_schema_version` stays
  `projection-v4` and the wire format stays v1. The identity end-state this
  enables (file-scoped integer nids, projection-v5/v6) is designed and
  gated on the bead.

### Removed

- **`_file_index` leaves the projection; `projection-v5` → `projection-v6`**
  (bead `ley-line-open-8f37c4`). The table held `(path, mtime, size)` for the
  incremental-reparse stat prefilter — a second copy of what the file's own
  `nodes` row carries since #381 (`size`, `mtime`, stamped from the
  filesystem) keyed by `_source.file_id`. The prefilter now reads that join
  (`leyline_ts::schema::read_file_stats`); `upsert_file_index`,
  `read_file_index` and `FILE_INDEX_DDL` are gone; the "a projection exists
  here" probe that gated incremental mode and the pre-v5 refusal moves to
  `_source`. A v5 arena is refused at parse open with the usual reparse
  message. mache reads neither table and warns, not refuses, on a
  projection label it has not been checked against, so its readers are
  unaffected. #385's freshness tests (touch without edit skips; unchanged
  tree pays no hashing) run unchanged against the new source of the pair.
- **`leyline_schema::NODES_DDL`** (bead `ley-line-open-b23c41`). The constant
  was a hand-maintained copy of `INTERN_TABLES_DDL` + `NODES_TABLE_DDL` +
  `NODES_INDEXES_DDL` — a second source of truth for the same SQL, which
  projection-v5 had to re-sync by hand — and it was documented as materializing
  the schema "in one batch" while omitting the display views. Post-v5 that made
  it a loaded gun: a caller who reached for the one-batch constant got a schema
  whose every path render fails with `no such table: v_node_name`. It had one
  caller (`create_schema`, same module) and a re-export from `leyline-ts` with
  no consumers. `create_schema` is now defined as the two-phase bulk path run
  back to back (`create_nodes_table` then `create_nodes_indexes`), so there is
  one source of truth and no way to obtain a viewless schema. Callers wanting
  the raw DDL should use the three constants directly; callers wanting a usable
  schema should call `create_schema`, which is what they already wanted.

### Fixed

- **A rejected execution worker leaked its children** (bead `rs-a1e8d0`,
  #373, #374). `kill(-pgid, SIGKILL)` is not atomic against a leader inside
  an in-flight `fork()`: the kernel enrolls the child in the group after the
  sweep has enumerated members, so a worker rejected on the readiness path
  could leave a grandchild running. `terminate_process_group` now sweeps,
  waits for the leader to exit without reaping it (a dead leader cannot fork
  and its zombie keeps the pgid from recycling), then sweeps again. The
  runtime's fake workers `exec` their sleeper so the kill reaches the real
  process on every path; the two tests that had leaked one process each for
  18 days leak none across repeated full runs.
- **`publish-crates.yml` died at `task: command not found`** (bead
  `ley-line-open-f88cb5`, #388). The workflow invoked `task deps:ci` on a
  runner that had never installed Task, so the v0.19.0 tag failed about a
  second in, before reaching crates.io. It now installs Task at the same
  pinned action and version every other workflow carries, and the
  workflow-parity gate keeps the pin identical. Whether Trusted Publishing
  then authenticates is a publish attempt, not a CI question; crates.io
  publication is still manual by decision.
- **The docs caught up with projection-v6 and the release surface.**
  `rs/ll-core/schema/README.md` — the crate ARCHITECTURE names as the
  canonical SQLite contract — still documented the pre-v5 `nodes.id TEXT`
  schema, a stored `parent_id`/`name`, an eight-argument `insert_node` and
  `_file_index`; it now describes the integer-nid tables, the interning
  tables, the display views and the file-row owner. `GETTING-STARTED.md`
  no longer lists `_file_index`, and its distribution status matches the
  tag workflow (32 named assets plus `SHA256SUMS`, the multi-arch OCI
  image published to ghcr with an attestation, crates.io manual by
  decision). README and ARCHITECTURE stop saying the image is built with
  krust; it is `cargo zigbuild`. Found by the pre-tag review of this
  release.
- **`task ci` failed on a machine with a global commit-msg hook** (bead
  `ley-line-open-d1697b`). The attestation and release-tag fixtures commit
  in throwaway repos with plain `git commit`, so a global `core.hooksPath`
  whose commit-msg hook enforces a message policy (rosary installs one)
  rejected `git commit -m fixture` and the gate died before any Rust ran;
  the same hook then failed the daemon watcher tests, which commit through
  a Rust helper. Every committing fixture, shell and Rust, now pins
  `core.hooksPath` to `/dev/null` for its own git, and a new fixture test
  runs each of them under a hostile global hook to keep it that way.
- **A splice wiped every other file in the arena** (bead
  `ley-line-open-2b6444`). `reproject` cleared `nodes`, `_ast` and `_source`
  for the whole arena before re-projecting the one edited file, and reached
  users through the shipped `leyline splice` command (and every mount write,
  once `splice` ships). It now removes only that file's rows, through the
  one owner below, re-projects into the file's existing nid range, and keeps
  the daemon's `_source` shape (the absolute `path` carried across, a fresh
  `content_hash`). Proven on a two-file arena parsed by the real parser.
- **A mount `rm` or `mv` moved or dropped `nodes` alone** (bead
  `ley-line-open-af3817`). `_ast`, `node_refs`, `node_defs`, `_lsp*`,
  `_ast_blob`, `_source` and `_imports` kept pointing at the dead or old nid
  range, so a renamed file's joins went empty and a removed file kept
  answering definitions. Both now go through `leyline_schema`'s
  `delete_file_rows` / `move_file_rows`, and a directory rename rewrites the
  rel-path columns of every file beneath it.
- **"A file's rows" has one owner**: `leyline_schema::FILE_KEYED_TABLES`
  lists every table keyed by a file and how (nid range with its extra nid
  columns, `file_id`, or rel-path column); `delete_file_rows`,
  `delete_file_rows_by_id`, `move_file_rows` and
  `refresh_source_paths_under_dir` iterate it. `leyline_ts::schema::
  delete_file_rows` delegates; its private LSP-table list and the
  `_ast_blob` probe are gone. Every crate above reaches the owner without a
  feature flag, which is what the mount lacked.
- **"Which file?" has one resolver and one byte reader** (bead
  `ley-line-open-af4539`). A daemon LSP request keyed by `file:///abs/path`
  had only its scheme stripped, so the still-absolute path went to the
  rel-path lookup and `lsp_symbols` / `lsp_diagnostics` / `lsp_hover` /
  definitions / references answered empty, indistinguishable from an unknown
  file. `resolve_file_key` now turns a `file://` URI, an absolute path or a
  rel path into the arena's rel path (an absolute path outside the tracked
  root is an error the client sees), every file-keyed op uses it, and the
  single-file `parse` op derives its scope through it too. A SQL error in the
  file lookup is now an error, not a "no such file". Separately, a mount
  write (`batch_splice`) read `_source.content`, which the parser never
  writes (it stores the bytes in `source_blobs` behind `_source.content_hash`),
  so every write to a daemon-parsed arena failed with "source not found".
  `leyline_ts::splice::source_bytes` is the one reader — inline content, then
  the blob, then the path — and both `splice` and `batch_splice` go through
  it. Proven on a parser-built arena with the file deleted from disk.
- **Scoped LSP enrichment took a full `_source` scan for any scope over 999
  files** (bead `ley-line-open-35fc5e`). `lsp_pass.rs` carried its own
  bound-parameter ceiling of 999 — the pre-3.32 SQLite default — while
  `cmd_parse.rs` carried the real one, 32 766; a changed-files scope of
  1 000 to 32 766 paths therefore abandoned the `WHERE id IN (...)` lookup
  and filtered a scan of every row in Rust. One constant now lives in
  `leyline_schema::SQLITE_MAX_BOUND_PARAMS`, both callers use it, and a
  leyline-schema test pins it against the SQLite the workspace links: that
  many placeholders prepare, one more is refused with "too many SQL
  variables". Found by the 2026-09-15 duplication review.
- **A FUSE mount could not mount on a stock Linux** (bead
  `ley-line-open-aed167`). `mount_fuse` passed `auto_unmount`, which libfuse 2
  implements by having `fusermount` add `allow_other` — refused unless
  `/etc/fuse.conf` sets `user_allow_other`, so `leyline serve --backend fuse`
  failed with "option allow_other only allowed if 'user_allow_other' is set"
  before serving a byte. Found the first time the mount ran under a test, on
  the CI runner (libfuse 2.9.9 from `deps:ci`). The option is gone; the
  session handle `mount_fuse` returns already unmounts on drop, which is the
  lifetime the daemon and the test both hold it for.
- **A mounted arena reported every file as 0 bytes at one timestamp** (bead
  `ley-line-open-ca51fa`, P0). `fuse.rs` serves `nodes.size` as `st_size`
  and `nodes.mtime` as all four timestamps, and neither column was populated
  for file rows: `parse_file_pure` hardcoded `size: 0` while receiving
  `file_size`, and the writer stamped every row with one parse-run `now()`
  while the file's mtime sat on the same struct. Measured on a 460-file
  parse: 460/460 file rows at size 0 and one distinct mtime before; 0/460
  and 460 distinct after, agreeing 460/460 with the file index of the day.
  What a mount actually showed: a source file is presented as a directory
  of its syntax nodes, so FUSE reports its size as 4096 like any directory
  and `nodes.size` on that row never reaches `stat(2)` — the mount-visible
  defect was the timestamp, one parse-run `mtime` on every entry, which
  defeated every make-style staleness check; the size was wrong in the SQL
  rows and in every query that read them. Established by the kernel-level
  test that #391 added (`ley-line-open-aed167`), which is also what pinned
  the mtime. Write-side only: an arena parsed before this
  keeps its 0-byte rows for every file not reparsed since, because the
  freshness gate skips unchanged files. `leyline daemon --reset-arena`
  (or removing the arena) rebuilds it with real stats.

- **A touched-but-identical file is no longer reparsed** (bead
  `ley-line-open-8f37c4`). The parse freshness gate compared `(mtime, size)`
  only, so a `touch`, a git checkout, a CI fetch or an editor
  save-with-no-edit reparsed and reprojected a file to reproduce byte for
  byte what was already stored — 825 ms for one file (parse 177, insert
  625), now 29 ms. `_source.content_hash` was already written for every
  projected file on the locked σ surface and never consulted; it is now the
  authority whenever the stat pair disagrees, and a fully-unchanged tree
  pays nothing for it (53 ms vs 65 ms before). This is `ley-line-open-b82f56`'s
  conclusion — a freshness witness is a mutation identity, not a stat pair —
  applied to the parse path. Retiring `_file_index`, now redundant with
  `nodes` and `_source`, is the next change on the bead.

- **The runtime's fixture-writing test suites serialize** (bead
  `ley-line-open-cdfaf4`). Seven test binaries write an executable fixture
  and spawn it; with tests running in parallel, another thread's `fork`
  inherits the write descriptor and the exec sees `ETXTBSY` ("Text file
  busy"). #378's claim that publishing the fixture by `rename` closed this
  was false — `rename(2)` preserves the inode, and the race is (a write fd
  open) × (any other thread's fork) — and is retracted. Every such suite
  now takes one per-binary lock from `tests/common/mod.rs`; the unit of
  risk is the binary, because descriptors are inherited within one process
  and cargo runs each test binary as its own.

- **`leyline-vcs`'s graph fixture built an unreadable schema** (Phase B of
  `ley-line-open-17c271`). `writable_graph()` seeded from the removed
  `NODES_DDL` alone, which under projection-v5 omits `v_node_name`; all three
  tests that render a path failed. A regression introduced by Phase B that
  reached a green PR — `task ci` runs `cargo test --workspace`, and the crate's
  `sqlite` feature is off by default, so the code never compiled. Surfaced only
  by `cargo test --workspace --all-features`; see `ley-line-open-b23c41` for
  the argument that the mutation slices should build that configuration by
  construction.

- **`splice_db_bytes` always returned `Err`** in `leyline-ts`. The internal
  `deserialize_read_exact` call passed `read_only = true`, so every splice
  through this entry point failed. Pre-existing, unrelated to projection-v5.

## [0.19.1] — 2026-08-26

### Fixed

- **LSP readiness no longer depends on copies of other projects' prose.**
  `await_ready` decided readiness by substring-matching `$/progress` titles
  against "indexing" / "loading" / "workspace" / "ready" — rust-analyzer's,
  gopls's, and pyright's UI strings, held without a contract, where a
  patch-release rename upstream silently breaks readiness and reads as "cold
  index". It was also loose in the opposite direction: with no per-token
  bookkeeping, the FIRST `end` of any token flipped ready while other work
  was still in flight, and rust-analyzer's `quiescent: false` was ignored
  outright. Readiness is now derived from what the LSP spec itself
  guarantees — the work-done-progress token lifecycle: ready ⇔ at least one
  cycle completed AND no begun token still in flight, for any token under
  any title, with `experimental/serverStatus` quiescence authoritative in
  both directions when the server offers it. Falsified by dropping the
  in-flight conjunct — three tests catch the premature-ready defect
  (bead `ley-line-open-fb7d73`).

- **The LSP enrichment loop got its first observer.** The diff-scoped
  mutation gate proved `enrich_files_with_client` — open, poll symbols,
  await readiness, probe, project into the `_lsp*` tables — could be stubbed
  out entirely and nothing failed. `lsp_enrich_pipeline` (harness = false)
  now drives the REAL pass against a scripted in-process LSP server (the
  test binary re-exec'd via PATH symlink — a symlink, not a shell wrapper,
  because macOS SIP strips `DYLD_*` across `/bin/sh` and the re-exec'd fake
  dies in dyld under the workspace-unified feature set), asserting both the
  reported counts and the written rows. All four surviving mutants die
  (bead `ley-line-open-fb7d73`).

### Changed

- **The perf-sampling technique lives in one crate instead of three
  copies.** `leyline-perf-sample` (publish = false, dev-dependency only)
  owns min-of-N wall sampling with interleaved arms — minimum because
  scheduler load is strictly additive, interleaving because sequential arms
  attribute load drift to whichever arm ran during it. The cold-parse, F2
  concurrent-writers, and sheaf-restriction gates all call it; the next
  perf gate gets the technique by import instead of archaeology
  (bead `ley-line-open-aae1c2`).

- **One feature ledger instead of two lists that drift.**
  `tools/feature-ledger.txt` is now the single record of every non-default
  feature's disposition (ships-optin / not-shipping / ships-untested) and
  its mutation-gate routing (enable / skip / exclude-file), with each row's
  rationale beside it. `tools/mutants_diff.sh` and
  `tools/check_feature_reachability.sh` both parse it, fail closed on a
  missing or unparseable ledger, and claim 1 now fails a `not-shipping` row
  whose feature a shipping configuration actually enables — stale rows
  previously passed silently (bead `ley-line-open-cb1e29`).

## [0.19.0] — 2026-08-21

### Fixed

- **Worker startup could wedge indefinitely, and the cause was a request that
  needed EOF to be considered complete.** `serde_json::from_reader` finishes by
  calling `Deserializer::end()`, which proves nothing but whitespace follows the
  value — and proving that requires reading to EOF. A worker's stdin reaches EOF
  only when EVERY copy of the pipe's write end is closed, and `Stdio::piped()`
  creates the pipe with `libc::pipe()` and marks it CLOEXEC in a SECOND step
  wherever `pipe2` is unavailable (std records macOS as one such platform). A
  process spawned by any other thread inside that two-syscall window inherits
  the write end and holds it for its lifetime, so the worker blocked forever
  holding a COMPLETE request, and the supervisor reported "timed out waiting for
  worker readiness". Raising the readiness timeout could not help: the wait was
  unbounded, not slow. The request is now self-delimiting end to end — workers
  parse with a `StreamDeserializer` that yields at the closing brace, and the
  supervisor terminates the request with a newline. Verified by feeding a
  complete request through a reader that never returns EOF (fails on the old
  parser, passes on the new), and by 60 saturation iterations with zero failures
  against 2-3 before (bead `ley-line-open-cdd5d0`).

- **`leyline-text-search`'s `witchcraft` module had not compiled since
  2026-07-14.** PR #210's `std::sync::{Mutex,RwLock}` -> parking_lot refactor
  rewrote the mutex type and left six `.map_err()` calls on a guard that no
  longer returns a `Result`. The module — 444 lines carrying five tests — was
  behind the non-default `engine-witchcraft` feature, so no CI job built it and
  the mutation gate reported all 28 of its mutants as surviving while testing
  nothing. Its tests pass on the first run they have ever had. Claim 3 in
  `check_feature_reachability.sh` now requires every entry on the not-shipping
  ledger to compile WITH its test targets: not-shipping describes what users
  get, not permission for the tree to stop building
  (bead `ley-line-open-b23c41`).

- **Four CI gates were reporting on code or properties they could not see.**
  Each was found by using the gate, and each fix is verified by making it fail
  on purpose:
  - The mutation gate mutates feature-gated source whether or not the gate is
    on, so a module compiled OUT had every mutant survive. Measured:
    `root_signer.rs` 24/24 missed, `interrupt.rs` 25/25, `witchcraft.rs` 28/28 —
    all testing nothing. Its `--features` list is now derived from the packages
    in the diff, which also fixes a latent break where any diff not touching
    `leyline-ts` failed with "the package does not contain this feature".
  - The mutation gate also read `mutants.out/missed.txt` without clearing it, so
    a slice enumerating zero mutants inherited a previous run's survivors —
    reporting "MISSED: 13" on a diff that had none. Invisible on CI, where a
    fresh checkout has no `mutants.out`, and therefore firing only for whoever
    tried to reproduce a failure locally.
  - The WAL reader-pool gate asserted an absolute throughput floor and failed at
    67389 reads while the pool was beating its serialized baseline by 1.45× —
    the exact regression it claims to detect NOT having happened. It now asserts
    the structural property instead: the maximum number of reader connections
    checked out simultaneously, observed at 10 of 10 against a floor of 2. A
    serialized pool cannot exceed 1 by construction, and the measure sharpens
    under load rather than degrading.
  - `f2_concurrent_writers_throughput` sampled each arm once, and its divisor
    swung 36% on an idle machine; two real measurements minutes apart pair to
    0.98×, under its own 1.0 falsification bar. The sheaf restriction comparison
    averaged a batch at microsecond scale, letting one preemption smear across
    every iteration. Both now take the best of N with the arms interleaved,
    which is the sampling `cold_parse_perf_regression` has always used. Spread
    went 36% -> 5% and 1-in-12 -> stable.

- **Six `bit_name` interrupt bits resolved to `UNKNOWN` under mutation.**
  `bit_names_resolve` asserted two of the eight and stopped, so deleting any of
  the other six match arms changed nothing a test could see. The name is what an
  operator reads out of a control-block dump to decide what a stuck agent is
  waiting on. Replaced with the full table plus a guard that a constant added
  without an arm fails rather than silently reading as `UNKNOWN`
  (bead `ley-line-open-b23c41`).

### Changed

- **The worker process group is set via `posix_spawn` rather than
  `pre_exec`.** `pre_exec` installs a closure, and std refuses `posix_spawn`
  whenever a closure is present, forcing fork+exec and its CLOEXEC error pipe.
  `Command::process_group(0)` carries the same request through
  `POSIX_SPAWN_SETPGROUP`. The injected-`setpgid`-failure test is replaced by
  `a_worker_lands_in_its_own_process_group`, which spawns and asks the OS which
  group the child is in — the guarantee itself rather than a branch that cannot
  fail in production.

### Removed

- **`libkrun::worker::execute_from_reader`**, which had zero callers. It
  survived the mutation gate because it was unreachable; the worker binaries use
  `execute_from_reader_with_events` and the native backend never had an
  equivalent. A surviving mutant in dead code is a delete, not a test.


### Changed

- **`nodes.parent_id` is derived, not stored.** A node's parent is its own `id`
  with the trailing `/<name>` removed, and both `id` and `name` are already on
  the row, so the column was a third copy of what the row could compute. It is
  now a VIRTUAL generated column. Measured on a 3,150,850-node arena: the
  `nodes` table goes 1,577 MB -> 914 MB, a saving of 663 MB (-42%);
  `idx_parent_name` is unchanged at 731 MB because the index still materialises
  the value, which is why `WHERE parent_id = ?` is still an index seek. Verified
  against the stored column on that arena before converting — 3,150,850 of
  3,150,850 rows agree, 0 mismatches. Reads are unaffected, `SELECT *` included,
  and the column keeps its declared position. Writers are not: an INSERT or
  UPDATE naming `parent_id` is rejected at prepare time, which was 58 INSERT
  sites here and is 10 non-test sites in mache (`mache-bc6ca3`). Legacy arenas
  migrate in place on the next parse, rebuilding the table rather than ALTERing
  it so a migrated arena is byte-identical to a fresh one, and refusing outright
  if any stored parent disagrees with the derivation.
  `_meta.projection_schema_version` advances to `projection-v4`
  (bead `ley-line-open-17c271`).

- **`node_defs` and `node_refs` carry their own span and grammar kind, so
  resolving a definition no longer JOINs `_ast`.** `query_definitions` reached
  into the 3.15M-row `_ast` table purely to recover position for a 337k-row
  answer, and that join is why `_ast` had to be materialised eagerly. The range
  now lives on the occurrence row — the shape SCIP uses, and the same
  denormalisation `canonical_kind` already applies on this table to avoid a
  JOIN through `node_content.kind`. Measured on a 2000-file slice: +2.2 MB on
  the occurrence tables against a 209.5 MB `_ast` that becomes optional for the
  primary query path, and `find_definition` returns complete answers with `_ast`
  dropped entirely. NULL spans are preserved and meaningful: injected nodes
  (`ley-line-open-c822a6`) have no `_ast` row and had no span under the old LEFT
  JOIN either. `_meta.projection_schema_version` advances to `projection-v3`
  (bead `ley-line-open-b4509b`).

### Fixed

- **A microsecond wall-clock comparison was reddening CI ~8% of the time.**
  `public_api_restriction_is_cheaper_than_review` asserted that sheaf restriction
  beats the review join in wall time — at a scale where one preemption reverses
  the result (7.6us vs 852us on a quiet run; 649us vs 424us on the loaded run
  that tripped it, an ~85x swing from scheduling alone). Measured 1 failure in
  12 runs on an idle machine. The test's real invariant — `restriction_ops <
  review_ops`, the row count, which is what "cheaper" means structurally — was
  passing every time. The wall-clock half now follows the same convention as the
  F2 throughput ratio (bead `ley-line-open-c6101e`): always measured and
  printed, asserted only under `LLO_PERF_GATES=1`, and enforced by
  `task test:perf`, which now runs it.

### Performance

- **The ADR-0026 pointer store stopped storing pointers.** `_ast_pointer` held one
  row per AST node — 3 150 849 on an 8000-file TypeScript arena — and each row
  carried a `node_id` already on the `_ast` row, a `source_id` already on the
  `_ast` row, a `blob_hash` with only 8000 distinct values across all of them, an
  `offset_in_blob` that was provably the dense array index (0..n-1, no gaps, in
  8000/8000 files), and a `kind` that is a pure function of `_ast.node_kind`. At
  ~294 bytes per row addressing a ~370-byte record, the pointer was 80% the size
  of its referent. It is now `_ast_blob`, one row per FILE (8000 rows, a 394x
  collapse), with the ordinal on `_ast.blob_ord` and the semantic tag exposed as
  `semantic_kind_tag()` for consumers to derive rather than a column ingest
  writes 3.15M times. Measured 8.82 GB -> 7.11 GB (-1.71 GB) with `_ast` and
  `node_defs` row counts unchanged, and ~17% off ingest wall. The ADR-0026 §6.F1
  round-trip capability is unchanged, and the per-file ordinal density it now
  depends on is asserted by that gate rather than assumed (bead
  `ley-line-open-17c271`).

### Added

- **`_meta.projection_schema_version` — a consumer-facing channel for the
  projection SHAPE.** `IR_SCHEMA_VERSION` versions what `node_hash` addresses
  mean and `SCHEMA_VERSION` versions the public schema-client contract, but
  nothing versioned which tables and columns an arena actually has. A consumer
  could only detect a projection change by interrogating `sqlite_master` — which
  is why mache carries a byte-identical DDL pin plus a drift-conformance test.
  This is the same gap `IR_SCHEMA_VERSION` exists to close, one layer down.
  Absent means an arena written before this landed, i.e. one carrying the
  per-node `_ast_pointer` table.

### Fixed

- **Multi-row INSERT batch size is derived instead of asserted in a comment.**
  The 3000-row batch was kept under SQLite's 32 766 bound-parameter ceiling by a
  comment doing the arithmetic ("3000 rows x 9 columns = 27 000 params, ~5 700
  headroom"). Adding one column to `_ast` took it to 33 000 and every parse
  failed with "too many SQL variables". `rows_per_batch(cols)` now derives it, so
  the widest table is correct by construction.

### Performance

- **Cold ingest no longer holds the whole repository in memory.** `parse_into_conn`
  materialised every `ParsedFile` via `par_iter().collect()` and then filled 13 row
  buffers that were only flushed after the last file, so peak memory was O(corpus)
  from two directions at once — 14.2 GB resident to ingest 193 MB of kibana
  TypeScript (32k files, 28.5M rows), enough to swap the machine. Parse and insert
  now run in 1024-file chunks, bounding both. Measured on that corpus: 32k files
  go from 566s / 14.2 GB to 358s / 8.3 GB (−37% wall, −41% peak RSS); 8k files
  from 11.4 GB to 5.0 GB (−56%). Chunks are sequential slices of the sorted
  work-list, so insert order — and the sorted-insert B-tree locality it buys — is
  byte-identical to before, as is the resulting projection (verified per-table on
  counts and content checksums, including the deduped `node_content` and
  `source_blobs`). Small corpora regress slightly (~5% at 2k files) where the
  extra flushes land with no memory benefit to offset them (bead
  `ley-line-open-e9f829`).

### Fixed

- **The cold-parse perf gate could fail CI on a build profile it was never
  calibrated for.** Its sanity test wrote `LLO_PERF_GATES` to the process
  environment while the gate test read it from a parallel thread, so a read
  landing inside that window armed a release-calibrated 500ms ceiling inside
  `cargo test -p leyline-cli-lib --features vec` — a debug build, with the
  variable unset. That is how `task ci` failed on main at 3752ce6 (debug
  `wall=580ms`, against release `wall=131ms` measured on the same machine),
  and PR #304's 635ms failure has the same signature. The predicate is now a
  pure function the sanity test checks directly, so no test mutates the
  environment, and the gate additionally hard-skips under `debug_assertions`
  because both of its ceilings are release numbers. `topology_pass_test.rs`
  carried the identical racy shape with tighter budgets and is fixed the same
  way. Sibling defect: `ley-line-open-d71cf6`.

## [0.18.2] — 2026-08-11

**Terraform files now publish the typed addresses Mache consumes.** HCL had
always produced `_ast` rows, but its extraction dispatcher had no HCL arm, so
valid Terraform produced zero `node_refs`. This binary-only patch release
repairs that existing relational contract; the Cap'n Proto/public-schema and
`SCHEMA_VERSION` remain at v0.18.1.

### Fixed

- Terraform `variable "NAME"` blocks now emit `env:NAME`; literal module
  `source` locators now emit `mod:LOCATOR`. Dynamic sources and unrelated HCL
  blocks remain silent. The extraction epoch advances from 4 to 5 so unchanged
  arenas are reprojected rather than retaining missing HCL rows.
- The mutation gate now enables the optional HCL grammar when testing the
  generic Tree-sitter slice, preventing feature-gated HCL mutations from being
  compiled out and falsely reported as survivors.

### Changed

- Release version tooling now keeps binary and public-schema versions
  independent: binary-only releases update package metadata and generated
  surfaces while retaining the published schema tag when the schema client has
  not changed.

## [0.18.1] — 2026-08-06

**`leyline-sign`'s `host-extras` feature has never compiled on Linux.**
Reported and precisely diagnosed by cloister: `leyline-sign` pinned
`sync-secret-service` in its own `cfg(linux)` block while `nono` 0.71 pins
`async-secret-service` in its; `keyring` refuses both at once. Latent since
at least v0.15.1 — invisible because every development machine here is
macOS, which resolves to `apple-native` and never reaches the guard.

### Fixed

- **Linux `keyring` now aligns on nono's exact async triple**
  (`async-secret-service` + `crypto-rust` + `async-io`,
  `default-features = false`), matching `nono-0.71.0/Cargo.toml:139-147`
  exactly. This is the better direction, not just the available one:
  `sync-secret-service` links libdbus and needs `libdbus-1-dev` +
  `pkg-config` at build time; the async backend goes through `zbus`, pure
  Rust, so this removes a C build dependency rather than trading one.
  Verified independently, not just reviewed: the cited triple was confirmed
  byte-for-byte against the real cached crate source, and the exact failing
  configuration (`leyline-sign --features host-extras`) was built to
  completion inside a real Linux container on this repo's pinned toolchain
  — clean, both with and without `host-extras`.

## [0.18.0] — 2026-08-05

**A sixth confinement dimension, the daemon catches up to the CLI, and
`--reset-arena` finally works.** `network.connectLocal` closes the last
proxy-shaped gap confinement/v1 left in its own refusals; the daemon's
`--cdc-target` selector and its honest accounting for what a target switch
leaves behind close the matching gap on the CDC side; and the flag
`verify_source_root_matches` has always prescribed as its own remedy now
actually works. All three traced from real consumer work — cloister and
mache.

### Added

- **§6 `unixSocket.allow` is deliverable on both tiers** (ADR-0036 O2, both
  halves). A carried §6 grant folds into the compiled document, is admitted by
  the equality contract, and is delivered by the mechanism appropriate to
  which process the tier confines — `Tier::Native` vs `Tier::MicroVm`, the
  distinction every per-tier decision now derives from.

  **Native:** the workload's own nono profile carries the grant — Seatbelt per
  path on macOS; the named Landlock ABI refusal on Linux; `bind` mode refused
  as before, since no `UnixSocketMode` withholds `connect(2)`.

  **microVM:** §6 compiles to vsock↔socket mappings — `add_vsock_port`'s
  first caller. Grant `i` in document order owns ports `0x1_0000 + 2i` (dial)
  and `+ 2i + 1` (serve): a pure function of the attested document, so the
  digest already commits to every mapping, the receipt needs no new field,
  and issuer and guest compute the same ports from the document they hold.
  Serve-without-dial (`bind`) is deliverable HERE and not on native — the
  withhold is the muxer's reset on a `listen=true` port, a boundary rather
  than a filter. Directory grants are refused by name (a tree has no endpoint
  to map); connect grants keep the §6 ordering contract. The base sits above
  every TCP port, so collision with TSI's guest-TCP vsock use is impossible
  by construction.

  The tier projection also fixes a v0.17.0 gap: §4-microVM on a macOS host
  was refused at `apply_manifest` by the native-shaped Seatbelt refusal, even
  though the workload's §4 boundary there is the guest port map. Under
  `Tier::MicroVm` the VMM profile now takes the host half of the channel, and
  the workload-facing refusals stay native-only.

  This is the dimension cloister's macOS shim needs. Their harness-sandbox
  currently rides an acknowledged unenforced hole — Seatbelt grants
  `network-bind`/`network-inbound` unqualified whenever localhost TCP is
  allowed at all, gated behind `CLOISTER_ACCEPT_UNENFORCED_BIND` — and its own
  comment names this design as the fix: "a connect-only UDS grant IS
  enforceable where a port is not." A §6 connect grant closes the hole **for
  a workload that can dial a UNIX socket** — the compiled capability set then
  carries no TCP at all. Cloister verified the scoping's limit: the stock
  harnesses' API transport is TCP-only, so for those workloads the TCP shim
  and its acknowledgment survive, and the residual problem is nono's Seatbelt
  emission (outbound-to-localhost inseparable from bind+inbound — cloister's
  `2d420c`, not a confinement/v1 concern).

- **A sixth confinement/v1 dimension: `network.connectLocal`** (ADR-0037,
  `ley-line-open-e41717`). One loopback TCP port a workload may `connect(2)`
  to and must not bind or listen on — the shape a local proxy client needs,
  which the existing `port.bind`/`allow_localhost_port` grants could not
  express without also handing out the ability to listen. Compiles to
  `proxy_only`/`proxy_only_with_bind`: on macOS, `(allow network-outbound
  (remote tcp "localhost:N"))` with no `network-bind`/`network-inbound`
  emitted; on Linux, a single NetPort `ConnectTcp` rule. Measured, not
  argued — both implementers believed Seatbelt could not separate outbound
  from bind until it was run; the probe table is in ADR-0037. Refused by
  name on the microVM tier (§9 condition 6): a guest's loopback is its own,
  so a host-loopback port is not a channel the guest has. Digest-neutral for
  every existing document — the field is absent-omitted in canonical JSON,
  so the pinned confinement/v1 vector is unmoved.

- **`leyline daemon --cdc` can now select its target.** `--cdc-target
  nodes|source-blobs` (default `nodes`, unchanged) reaches the daemon path,
  not only the standalone `leyline cdc enable` CLI — the daemon previously
  hardcoded the `nodes` walk regardless of what a caller asked for. Filed
  and traced by mache (`ley-line-open-c3d746`) while trying to flip its own
  managed daemon's default to the cost-neutral `source-blobs` target and
  finding no selector reached that code path.

- **A CDC activation report now names the OTHER target's abandoned manifest
  rows.** Switching which target a long-lived arena indexes is additive, not
  a migration: neither activation touches the other target's tables, and
  ordinary GC only reaps a manifest with a stale witness or a deleted source
  row — a manifest whose row is untouched is FRESH, not dead, whether or not
  anything reads it anymore. `ActivationReport::stranded_source_blobs_manifest_rows`
  / `BlobActivationReport::stranded_nodes_manifest_rows` report the count (0
  when that target was never activated on this database) rather than
  carrying it silently; printed by both `leyline cdc enable` forms and the
  daemon's activation log line. `ley-line-open-1869d0`, found reviewing the
  `--cdc-target` PR itself. The reclaim path this does not ship — an
  operator-invoked `--drop-target` — is documented as open work in ADR-0033
  D4, not implied done.

- **The generated `execution/v1` tooldefs document ships as a release asset**
  (`execution.tools.json`), alongside the existing platform binaries.

### Fixed

- **The mutants allowlist gate false-triggered on every release PR.**
  `^rs/ll-open/cdc/` matched the directory, not just `.rs` sources, so a
  `Cargo.toml`-only version bump (every release touches ~20 of them) fired
  the full 17-minute allowlist run for a change the run covered nothing of.
  Now scoped to `cdc`'s actual Rust sources, consistent with the other three
  allowlist entries, which were already exact `.rs` paths.

- **`daemon --reset-arena` never actually worked.** Filed and precisely
  diagnosed by mache (`ley-line-open-e37e03`): the flag failed even on a
  completely fresh arena with no prior state, and it was the PRESCRIBED
  remedy for a cross-source refusal that itself could not be followed. Two
  compounding bugs, both fixed:
  - The reset zeroed the controller's arena PATH along with its root, but
    `setup_arena` (this function's caller, always run first) had already
    stamped the path — so the next `snapshot_to_arena` opened an empty path
    and failed with "open arena file". Fixed by zeroing only the root,
    preserving the path/size the controller was just given.
  - Fixing that alone reopened a second hole the same bead's "Consumer
    impact" section had already anticipated: the arena FILE's own embedded
    header still carries a prior daemon's snapshot content, and the
    arena-recovery fallback wasn't gated on `reset_arena` at all — so a
    reset-requested cross-source startup silently recovered the WRONG
    repo's cached parse instead of cold-starting. Fixed by skipping that
    fallback entirely when `reset_arena` is true, matching what
    `init_living_db`'s own doc comment already promised ("a reset-requested
    startup NEVER warm-starts, regardless of what the prior daemon left
    behind").

  Both regression cases from the bead's acceptance criteria — a fresh
  arena, and a reset across a source switch — verified by falsification:
  each fix reverted independently and confirmed to break exactly the case
  it covers.

### Documentation

- **ADR-0037** — naming the proxy channel: `confinement/v1` told operators to
  use a proxy in two of its own refusals without a way to declare one.
  Cloister-reviewed and accepted; implemented in this release.

## [0.17.0] — 2026-08-05

**§4 reaches the tier that enforces it.** A grant's confinement document now
becomes the policy the worker applies, which makes `port.bind` deliverable
end-to-end for the first time — and makes disagreement between the two a named
refusal instead of a bare digest mismatch.

### Added

- **A grant-carried confinement document is now the applied policy's §4
  source.** `ExecutionRequest` gains `confinement_manifest` (optional,
  additive; absent means exactly the pre-existing behaviour) carrying the
  document `authorization.rs` already parsed and digest-verified — on the same
  rule as the digest beside it: carried, never chosen. Both workers parse it
  and fold a declared §4 listener **into** the document they compile, so the
  digest the worker attests covers the listener and ADR-0035 §1 holds — one
  object, applied and attested. On the microVM tier the folded port becomes
  libkrun's `port_map` (`N:N`, matching guest-sees-host-port semantics), with
  a refusal when socket hijacking is off rather than a listener that silently
  receives nothing.

  An issuer can predict the digest because every other input to the compiled
  document is deployment configuration or the symbolic rootfs — which is why
  this needed one field, not the symbolic-resource vocabulary ADR-0036's first
  draft proposed.

- **The equality contract.** After the fold, a carried document must equal the
  compiled policy, or the run is refused at compile time with the differing
  dimensions named by section — in both directions. A dimension the tier will
  not deliver (§3, §5, §6) is named rather than surfacing later as a digest
  mismatch that names nothing (found by cloister, whose §6 grant for the macOS
  shim would have hit exactly that), and a document *missing* a compiled grant
  is refused rather than run under narrower authority than its issuer signed.

### Fixed

- **The sync workflow treated a missing `integration` branch as "nothing to
  sync"** and exited green — which it did, once, on the first real promotion,
  because merging a promotion PR deletes its head branch
  (`delete_branch_on_merge` is server-side and overrides `--delete-branch=false`).
  It now recreates the branch from `main` and emits a notice. Branch
  protection (`allow_deletions: false`) stops the deletion at the source; the
  workflow arm is the second guard.

- **The worker's §4 comment was stale a second time** — still claiming
  `dimensions().port` is always `None` above the thirty lines that read it.
  Rewritten with both prior wrong versions named and the rule that prevents a
  third: if the code and the comment disagree, trust the code and fix the
  comment in the same commit that changed it.

- **Stale section numbers the §6 insertion left in code comments.** Canonical
  serialization is §7 now, not §6 (three sites); `Dimensions` carries five
  dimensions, not four; and `parse` applies the §2–§6 refusals, not §2–§5.

  v0.16.0's entry claimed these, and they did not ship in it — the edits sat on
  an unmerged branch while the release was cut, and the claim was written from
  the branch rather than from what was being tagged. Corrected there and moved
  here, to the release that actually carries them. Recorded rather than quietly
  deleted because a changelog that has been wrong once is worth being able to
  see: it is the same defect class as §9 condition 5 and as §8 step 2 — a claim
  that reads as current and is not.

### Known boundary

- The fold is verified **executed** (cloister ran grant → parse → equality
  contract → `dimensions().port == Some((8443, None))`). `port_map` delivery
  to a live guest and the tsi refusal are verified **by reading**: macOS has
  no libkrun, CI has no KVM, and `libkrun_guest_listener.rs` self-skips
  without a hypervisor. Run it on Linux hardware before calling the
  guest-listener path proven.

### Documentation

- **ADR-0036 (proposed)** — what a `confinementDigest` covers, cut down to the
  three cases the §4 equality contract leaves open: an issuer that cannot know
  the deployment, §6 delivery (native macOS via the fold; microVM via the
  vsock `listen=true` mapping), and the platform-split digest. Its original
  core case shipped as `ExecutionRequest.confinement_manifest` plus an
  equality contract, with no new wire field — the draft's premise that host
  resources are unknowable to a pre-host issuer was disproved by reading
  `LibkrunBackendConfig`. `confinementDigest` semantics are unchanged.

- **ADR-0035's first open question is answered**, and more strongly than it
  asked: the aarch64 guest has no LSM framework at all (`CONFIG_SECURITY`
  unset), verified against both the libkrunfw config and the shipped 5.5.0
  dylib. Guest-side confinement is seccomp-bpf only, and the
  `/sys/kernel/security/lsm` probe the ADR called authoritative would have
  returned ENOENT and been read as "Landlock absent".

## [0.16.0] — 2026-08-04

**A fifth confinement dimension, and a conformance list that tests the rule it
already stated.** `confinement/v1` gains `unixSocket.allow`; §9 gains the
condition every other section was already pointing at.

### Added

- **`confinement/v1` §6 `unixSocket.allow`** — UNIX socket paths a bundle may
  dial, may serve, or both, in three modes: `connect`, `bind`, `connect-bind`.
  Connect-only is the bare-string form and the bind-capable modes take the
  object form, so the cheaper spelling is the safer one — the shape §2 already
  uses, for the same reason.

  `bind` exists because a mechanism underneath enforces exactly it, not because
  the vocabulary looked symmetric: libkrun's vsock muxer answers a
  guest-originated request against a `listen=true` mapping with a reset rather
  than a connection (`process_op_request`, `virtio/vsock/muxer.rs`). Serve
  -without-dial is a real enforced state, so the manifest must be able to name
  it. A mode refused everywhere is recoverable; a missing mode is a v2 break.

  §4 and §6 are **not** interchangeable, and the asymmetry belongs to the
  kernels rather than to any implementation. Landlock filters TCP `bind(2)` per
  port, so §4 means on Linux what it says; Seatbelt cannot, and refuses §4.
  Seatbelt filters a UNIX socket per path, so §6 means on macOS what it says;
  Landlock at the ABI this stack targets cannot — its network access set is
  `BindTcp | ConnectTcp` and no network right covers AF_UNIX at any ABI — and
  refuses §6. Routing a channel through a socket instead of a port does not
  close the platform gap; it swaps which platform has one.

  Recorded as *unavailable here*, not *impossible*: Landlock ABI 9 (kernel 7.1)
  adds `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` at exactly §6's per-path granularity.
  The refusal rests on three current facts — the `landlock` crate stops at ABI
  V7, nono targets ABI 5, and nono reads its UNIX-socket capabilities only in
  the macOS backend — so it expires on its own when those advance, rather than
  becoming a stale claim.

- **`confinement/v1` §9 conformance condition 6** — a runner MUST refuse any
  declaration its mechanism cannot express at the declared granularity, rather
  than widening or silently dropping it.

  The rule was already normative in §1, §4 and §6, and three of those sections
  cited "§9 condition 5" as its home. Condition 5 is the identity-commit check
  and says nothing of the kind. So the conformance list — the one an implementer
  checks themselves against — never tested for it, and an implementation could
  satisfy all five conditions while widening every declaration it could not
  express. Found by cloister, who followed the cross-reference and correctly
  reported themselves non-conformant against a clause that does not say what
  they were sent there to find.

  Condition 6 also states why the others cannot cover it: a widened or dropped
  grant still hashes correctly, so conditions 2 and 5 are blind to it by
  construction — the bytes are not what went wrong.

### Changed

- **CI is tiered by where a change is going, not by the event.** A PR targeting
  `integration` runs `task ci`; a PR targeting `main` additionally runs the
  release-profile perf gate and the version-consistency check. Selecting on
  `github.base_ref` is the point: perf previously ran only on *push* to `main`,
  where a failure reports a regression instead of preventing one.

- **`integration` is kept current with `main` automatically.** A squash
  promotion records the combined tree as one commit with no second parent, so
  none of `integration`'s commits become ancestors of `main` and the merge base
  never advances — which is how the branch came to be 92 ahead while missing an
  entire correctness chain. A post-promotion workflow now merges `main` back
  with `--no-ff`, and opens a PR rather than resolving conflicts silently.

### Fixed

- **§6's per-grant refusals were unreachable on the platform CI runs.** Both
  conditions sat below the arm that refuses §6 wholesale on Linux, so no test
  driving the compile path could execute them — cargo-mutants reported three
  surviving mutants that were a property of where the logic sat rather than a
  gap a test could close. The decisions are properties of the dimension, not of
  the tier, and now live outside the platform-gated arm where every platform can
  reach them.

- **A stale spec cross-reference the §6 insertion left behind.** §8 step 2 said
  "Canonicalizes per §6" — a section that still exists and now describes UNIX
  socket grants, so the instruction read as valid while pointing at the wrong
  place. Found by cloister, whose own consumer files carried the same stale
  pair. Now cites the number and the title together, because a bare number
  carries no redundancy and cannot be checked against renumbering.

Beads: `ley-line-open-17536d`, `ley-line-open-5de852`, `ley-line-open-368ef3`.

## [0.15.1] — 2026-08-04

**v0.15.0's confinement attestation did not function.** This release makes the
mechanism it advertised actually work, and lets a grant carry the policy it
commits to.

### Fixed

- **The attested digest had no satisfying input.** The confinement manifest
  named the materialized rootfs directly, and that path is
  `<per-run temporary directory>/rootfs` — so every run digested differently and
  no issuer could ever commit to a value the runner would produce. The drift
  check both backends perform could only ever *reject*. Nothing caught it
  because every real-worker test passed an empty digest, which skips the
  comparison entirely.

  The manifest now names the run root symbolically and the realization is
  substituted at compile time. No coverage is lost: the rootfs *content* is
  attested by its own digest, verified before execution, and reaches the receipt
  as `inputRoots`. The host path was only ever where those already-verified
  bytes were placed.

- **A resolver could silently disable the attestation.** `start_authorized`
  verified the resolver preserved `run_id`, `replay_key` and `allowed_egress`,
  but not `confinement_digest` — and both backends gate the drift check on that
  field being non-empty, so *dropping* it turned the check off with no error.
  Adding the check immediately failed six tests across two crates: two
  independent fixtures were dropping it, with nothing failing between them.

- **Three of four confinement dimensions were inert.** `port.bind`,
  `network.allowHosts` and `credentialSource` were declared, digested, and read
  by nothing. §5 had no accessor at all, so the compiler could not have refused
  it even in principle. Each is now enforced or refused; a dimension a tier
  cannot enforce is a rejection, never a silent drop.

- **On macOS, a single-port listener grant meant every port.** Seatbelt cannot
  filter bind or inbound by port, so nono emits an unqualified
  `(allow network-bind)`. §4 is refused on that platform rather than granting
  more than it says.

- **The manifest admitted documents its own schema refuses** — privileged
  ports, port 0 (which compiles to a `localhost:*` wildcard), relative paths,
  `..` traversal, interior-wildcard hosts, unenumerated credential schemes.

### Added

- **`RunGrant.confinementManifest`** — the `confinement/v1` document the digest
  is taken over, as canonical JSON. Carrying the digest alone let an issuer
  commit to a policy the runner could never obtain: a runner could verify that
  what it applied matched, and never learn what was authorized. A carried
  document must digest to `confinementDigest` and must parse under every §2–§5
  refusal, so a grant cannot name one policy and carry another.

- **`ConfinementManifest::parse`** — the wire-form reader. The type was
  write-only, which is why a grant's document could never become the manifest
  LLO compiles.

- **An explicit vsock boundary for the microVM tier**, with socket hijacking
  (`--tsi-hijack-inet`) as an operator opt-in that is never the default.

### Changed

- **`confinementDigest` now commits to the policy, not the run instance.**
  Digests computed against v0.15.0's shape will not match.
- Previously-accepted input now fails: a resolver dropping the digest, `port.bind`
  on macOS, and manifests violating the schema.
- The microVM backend requires a libkrun exporting `krun_add_vsock`,
  `krun_add_vsock_port2` and `krun_set_port_map`. An older one makes the backend
  unavailable rather than running with a weaker boundary than it reports.

## [0.15.0] — 2026-08-04

Execution/v1 stops accepting what it cannot verify. A ceiling the selected
tier cannot enforce is now a rejection rather than a silent acceptance;
confinement is one manifest whose digest the worker attests and both
supervisors check; and the capnp doc comments reach the zod and Go emitters,
so a consumer can generate its types instead of hand-maintaining a mirror
beside them.

### Added

- **Tier ceilings, and the mechanism that backs each one**
  (`ley-line-open-da36d2`). `CeilingMechanism` names what actually applies a
  limit — `Unenforced`, `Supervisor` (LLO's own backend, observing a
  wall-clock deadline), or `Hypervisor` (libkrun, at VM configuration time,
  before the guest runs) — and `EnforcedCeilings::check` refuses a request for
  a ceiling the selected tier cannot apply. The native tier is
  `wall_clock_only`; the microVM tier is `hypervisor_backed`. This closes the
  case where a grant asked for a vCPU or memory bound that nothing on the
  chosen path would have enforced, and nothing said so. ADR-0035 records the
  measurement behind it: nono carries `resource_limits` through serialization
  but enforces them only on `exec_strategy: supervised` via cgroup v2, which
  is not the library path LLO uses, and which has no macOS equivalent at all.

- **The confinement manifest, and its attested digest**
  (`ley-line-open-da36d2`). One manifest is the single object: the
  `CapabilitySet` nono applies is derived *from* it, and the digest attested
  over it describes the same bytes — so the attestation is true by
  construction rather than by discipline. The worker compiles the policy after
  fork, applies it irreversibly, and only then reports the digest on the
  readiness protocol; the supervisor compares that against what the grant
  authorized and refuses the run with `confinement drift` if they disagree.
  Both tiers enforce it. The comparison cannot be made daemon-side — the
  rootfs path is resolved against a materialized tree inside the worker, so
  recomputing it in the daemon would be a second implementation of one
  derivation, which is the drift the single manifest exists to prevent.

- **`cloister/confinement/v1` ships a machine-readable shape**
  (`ley-line-open-41297c`). `confinement.schema.json` encodes the spec's
  *refusals*, not merely its structure, and `verify_confinement_schema` checks
  both that the pinned canonical manifest satisfies it and that each refusal
  §2–§5 states in prose is actually refused. JSON Schema rather than a capnp
  IDL because `confinementDigest` is computed over canonical JSON — the IDL
  format follows the digest definition, not the other way round, a rule now
  written into schema-spec `LAYOUT.md`.

- **Doc comments reach every codegen target** (`ley-line-open-d554a0`). The IR
  has always carried `doc` on structs, fields and enums, and the JSON Schema
  and tool-definitions emitters lowered it; the zod and Go emitters dropped it
  silently. That omission is what forces a consumer to keep a second,
  hand-written copy of every generated type just to hold the documentation —
  and a hand-maintained mirror is a thing that silently disagrees.
  `doc_projection.rs` pins the projection per target.

- **Kernel-confinement assertions ported from harness-sandbox**
  (`ley-line-open-704853`).

### Changed

- **Evidence binding: one trusted envelope no longer satisfies three fields.**
  `EvidenceField` and `EvidenceBinding` bind each evidence field to the run
  and spec digest it was issued for, so an envelope that legitimately proves
  one claim cannot be replayed to prove the other two.

- **The mutation gate stopped reporting healthy code as uncovered**
  (`ley-line-open-368ef3`, `ley-line-open-7675fe`). Two independent
  false-failure classes, both measured rather than assumed. A diff touching
  only `.rs` *test* code correctly enumerates zero mutants and was being
  failed as `MISCONFIGURED`; the guard now decides by asking whether the
  changed paths resolve from cargo-mutants' working directory, which is the
  claim its error message actually makes. And a blanket `-C --lib` meant no
  integration test ever ran, so crates whose assertions live in `tests/` were
  reported as failures — `schema-bridge` has no `#[cfg(test)]` module at all,
  so all 7 of its emitter mutants were called missed while
  `doc_projection.rs` killed every one. Slices are now per package, and the
  lib-only restriction is scoped to the two crates measured to need it
  (`mcp-descriptor` and `leyline-fs`, whose scratch baselines genuinely fail).

### Fixed

- **Worker process trees terminate with the rootfs lifecycle**
  (`ley-line-open-e27f51`).
- **The execution service releases its lock during backend start**, so a slow
  backend no longer serializes unrelated runs.

## [0.14.0] — 2026-07-30

The signing train: the ecosystem's one signing implementation reaches every
runtime (DSSE/in-toto consolidated from rosary, three wasm artifacts in the
verified asset set), the mount proof-verifies what it serves, install/update
becomes product surface, and the whole train paid exactly one runner gate —
every commit was gated by the attested local `task ci` on the integration
branch first.

### Added

- **`leyline-envelope`: DSSE + in-toto Statement v1 attestation in the
  substrate** (`ley-line-open-319a08`). New crate `rs/ll-open/envelope`
  consolidating the ecosystem's only DSSE implementation (rosary's
  `src/dsse.rs`) into ley-line, byte-compatible against rosary's committed
  golden vector (rosary PR #458 / rosary-33670d): their exact payload bytes
  and seed reproduce their exact signature. Signing composes over
  `leyline-sign`'s `Ed25519RootSigner` (new `sign_message` full-message
  surface — the `RootSigner` trait stays digest-only for Σ roots); the
  envelope API never takes raw key bytes. Emission writes the ADR-012
  canonical kid only — rosary's pre-hoist `hex(sha256(pubkey))` keyid
  scheme retired with zero surviving envelopes — and verification is
  keyid-agnostic (the hint is unauthenticated and never consulted).
  `pae`/`sign_payload`/`verify_payload` are standalone primitives so
  consumers with other payload shapes (rosary's planned certificate paths)
  compose the same signing discipline. Parse-don't-validate types
  (`Envelope` refuses empty signatures; the unsigned forensic record is a
  distinct `UnsignedStatement` that structurally cannot grow a
  `signatures` field), PAE prefix-injection falsifiers, an explicit
  falsifier for the compact-payload-vs-pretty-disk-digest gotcha,
  wasm32-unknown-unknown green. The envelope wasm publish artifact ships
  in this release alongside the a2099a wasm assets: `leyline_envelope.wasm`
  (`ley-line-open-be5f86`) exports a verification-only extern-C surface —
  `envelope_verify` returns the authenticated payload bytes exactly as
  signed (plus `envelope_alloc`/`envelope_free` linear-memory helpers) with
  distinct error codes for caller-side input problems (`-1`), malformed
  envelopes (`-2`), and signatures that do not verify (`-3`). Signing is
  deliberately NOT exported over FFI — key material never belongs in the
  browser/edge consumer — and leyline-sign's extern-C exports moved behind
  a new default-ON `ffi` feature so the envelope artifact cannot re-export
  sign's entry points (`#[no_mangle]` symbols from an rlib dependency leak
  into a dependent cdylib's export section; the envelope manifest pins
  `default-features = false`).

- **wasm32 artifacts join the release** (`ley-line-open-a2099a`,
  `ley-line-open-be5f86`). Every release now publishes three
  platform-independent WebAssembly modules in the SHA256SUMS-verified asset
  set: `leyline_sign.wasm` (the CMS/cert-chain verifier surface — built
  `--features root-signer`, `host` off, so signed-Σ root verification is
  reachable from browsers/workerd while the host daemon stays native-only),
  `leyline_cas_ffi.wasm` (the substrate BLAKE3 `leyline_hash_bytes` entry
  point), and `leyline_envelope.wasm` (DSSE envelope verification for
  notme/cloister browser + edge consumers). Consumers bind the exports by
  name: `leyline_sign.wasm` exports `lsign_alloc`/`lsign_free`
  (linear-memory helpers), `leyline_sign_data`,
  `leyline_sign_data_without_attributes`, `leyline_verify`, and
  `leyline_verify_cert_chain`; `leyline_cas_ffi.wasm` exports
  `leyline_hash_bytes`; `leyline_envelope.wasm` exports `envelope_verify`
  plus `envelope_alloc`/`envelope_free` — verification only, no signing
  entry points. That exact surface is enforced at staging time by a
  wasmparser-based export-section parse (`tests/wasm_export_surface.rs` in
  each crate, run via `task sign:wasm:verify` / `task cas-ffi:wasm:verify`
  / `task envelope:wasm:verify` against the staged bytes), and the
  artifacts' integrity by the release SHA256SUMS like every other asset.
  Local builds: `task deps:wasm32`, then `task sign:wasm:build` /
  `task cas-ffi:wasm:build` / `task envelope:wasm:build`.

- **Verify-on-fault arena serving** (`ley-line-open-b6a4dd`, second half —
  the outboard tree primitive shipped in v0.13.0's `leyline_core::outboard`).
  New opt-in `leyline-fs` feature `verify`: `VerifiedArena` keeps the arena
  mapped for the session, builds the outboard BLAKE3 tree at load (refusing a
  root that is not bit-identical to `ctrl.current_root`, and refusing the
  zero-sentinel over data), and gates every 1 KiB page on its way out — a
  page not yet served this session is verified against the trusted root via
  `verify_chunk` (leaf CV recomputed from the live mapping, folded through
  the inclusion proof) BEFORE any byte reaches the caller. A bitmap caches
  verified state so the steady-state cost is zero (asserted on the
  verify-call counter, not narrated); a failed verification is a refused
  read — counted, logged, destination untouched — never silently-served
  bytes. Wired call-sites: `SqliteGraphAdapter::from_arena_verified` /
  `from_arena_writable_verified` pull the mount's arena load through the
  per-page gate, `HotSwapGraph::with_verify_on_fault()` routes every (re)load
  of the FUSE/NFS serving graph through them, and `flush_to_arena` in that
  mode advances `current_root` through `Outboard::update` over the flip's
  dirty span instead of a full re-hash (bit-identical by the outboard's
  pinned root identity; re-checked in tests against the T2.3 flat-hash
  loader as an independent oracle). Default OFF — compiled out of every
  shipping configuration (recorded in the feature-reachability ledger) and
  runtime-inert until a call site opts in; the flag flips in a later bead.

- **`leyline self install|update|where` — install/update as a first-class
  product surface** (`ley-line-open-321ded`). The rustup/uv model: the binary
  owns its own installation instead of every consumer's Taskfile reinventing a
  copy step (motivating failure: mache's `task install` parked leyline in
  `~/.mache`, off PATH). `self install [--bin-dir DIR]` copies the running
  executable into `~/.local/bin` (overridable by `$LEYLINE_INSTALL_DIR`; the
  flag wins), idempotently (byte-identical → reported no-op) and atomically
  (same-dir staging + rename — a crash leaves old bytes or new bytes, never a
  torn binary); if the dir is off PATH it prints the exact export line for
  your shell and never edits rc files. `self update [--version vX.Y.Z]
  [--force]` resolves a GitHub release (latest, or pinned), downloads the
  platform asset (`leyline-{darwin|linux}-{amd64|arm64}`) plus the release's
  `SHA256SUMS`, verifies the digest **before** the installed binary is
  touched, then atomically swaps it in with the previous binary kept as
  `leyline.prev` for rollback; downgrades are refused without `--force`, and
  `$GITHUB_TOKEN` is honored for rate limits (never required — releases are
  public). `self where` prints the resolved install dir, its PATH status, and
  the running binary's path in a grep-stable shape. `leyline doctor` now also
  reports whether the running binary's directory is on PATH (warn-only; the
  exit code is unchanged).

- **A second CDC activation target: `source_blobs`** (`ley-line-open-baa57f`,
  ADR-0033). `leyline cdc enable --target nodes|source-blobs` (default `nodes`
  — unchanged behavior) can now build the chunk index over the whole-file
  `source_blobs` table, where chunking's economics actually work: on a real
  mache projection, 100% of `nodes` rows (395,173 of 395,173) sat below the
  8 KiB chunking floor, so nodes-target activation added +21% database size
  (440 MB of overhead for 1.9 MB of dedup). The new target skips sub-floor
  rows by design and counts them in its report (`skipped_sub_floor_blobs`).
  Because `source_blobs` rows are content-addressed and immutable, blob
  manifests carry **no freshness witness** — existence is freshness; the
  integrity obligation moves to the store path, which refuses a blob whose
  bytes do not hash to its claimed key. The chunk pool is shared across
  targets (cross-target dedup), and `cdc gc` is now two-armed: a chunk is
  unreachable only when neither `content_manifest` nor `blob_manifest`
  references it (without this, GC would have deleted live blob chunks), and
  dead blob manifests — those whose `source_blobs` row is gone — are reaped
  first, reported as `reaped_blob_manifest_rows`/`_blobs`. Internal break:
  `leyline_fs::chunked::CONTENT_CHUNKS_DDL` is no longer exported (the pool
  DDL is split from the nodes-manifest DDL so the blob target can create the
  pool without the witness apparatus).

### Removed

- **The daemon no longer exec-spawns mache** (`ley-line-open-620c3f`).
  `run_daemon` used to launch `mache serve --control <ctrl>` as a child;
  mache removed the `--control` flag (its serve is a self-managed shared
  HTTP daemon now), so every daemon start with mache on PATH spawned a
  child that exited on an unknown flag. The replacement is not
  exec-coupling in either direction: both daemons run as independently
  operational services sharing the IPC surface (the control file + UDS
  ops), with process lifecycle and startup ordering declared at the init
  layer — LaunchAgent/systemd user units (`ley-line-open-4bd5e0` for the
  LLO unit, `mache-be8a08` for mache's twin).

### Documentation

- **ADR-0033 written into its reserved slot** (`ley-line-open-b6653a`): the
  retroactive CDC decision record — the chunk-store/manifest/witness design
  as shipped, D1 (the dual store is permanent; the derived index never
  replaces `nodes.record`), D2 (activation targets are explicit, never
  heuristic), and D3 (witness-free blob manifests + the sub-floor skip
  policy, with baa57f's measurement).

## [0.13.0] — 2026-07-29

The release-hardening train: CI gates that mean what they say, MCP protocol
facts generated from a digest-pinned spec instead of hand-mirrored, and the
three downstream unblocks (mache 0.20's doc-drift rule, cloister's session
semantics, notme's artifact-only descriptor). Also the first release cut
under branch protection — the merge that produced it required a green
`task ci` on an up-to-date, linear main.

### Fixed

- **A small edit no longer re-hashes the entire file** (`ley-line-open-f8ebe7`).
  The incremental re-chunk computed the right answer and the manifest store
  threw the work away: it received a bare chunk list, and a content-addressed
  `put` must hash to derive its key — so a 3-byte edit to a 4 MB body paid a
  full 4 MB BLAKE3 pass while `bytes_scanned` reported the boundary scanner's
  bounded work one layer down. The store now receives the rescan window;
  carried-over rows are verified by existence probe, never re-hashed. Found by
  a type-driven-correctness review; load-bearing for sub-file consumers (LL
  wire CDC, mache dataflow). The trade the old re-hash silently funded —
  it was the only enforcement of edit-coordinate honesty — is carried openly:
  `leyline_cdc::Edit` is a parse type (reversed/out-of-bounds intervals are
  unrepresentable), and the graph write path falls back to a full re-chunk
  whenever its UTF-8-lossy conversion changed the bytes.

- **The release workflow's image job installs capnproto** (`ley-line-open-e44960`).
  v0.12.1's image jobs failed on `capnp codegen failed (is capnp on PATH?)` —
  `leyline-schema-capnp`'s build script shells out to the capnp compiler, and
  the `build` job installed those deps while the `image` job never did.

  `release-dryrun.yml` caught this exact error on a branch first, and the fix
  went into that file only. So the signal was correct and was applied to the
  wrong place: **the OCI image has now failed on two consecutive tags for two
  different reasons** — v0.12.0 on `cargo install krust` resolving to an
  unrelated crates.io package, v0.12.1 on this.

  Nothing enforces that the two workflows keep the same setup; today that was
  verified by counting grep hits by hand. Tracked as `ley-line-open-2bea72`,
  which proposes extending the existing `lint:toolchain-parity` precedent
  rather than inventing a new gate.

- **The workflows can no longer drift apart on setup** (`ley-line-open-2bea72`).
  The durable half of the fix above: every inline package install moved out of
  the five workflows into single-source Taskfile `deps:*` targets — the same
  rule the rest of this repo already follows for build/test commands — and
  `lint:workflow-parity` (wired into `task ci`) asserts what remains
  assertable: no inline installs anywhere, every release-pair job that
  installs Rust calls `task deps:capnp`, every image-building job calls
  `task deps:zig`, and all `setup-task` pins are exact and identical.

  `tools/test_workflow_parity.sh` proves each acceptance mutation fails the
  gate on copies of the REAL workflows, every run. Found while migrating:
  `leyline-schema-go.yml`'s hand-copied capnp block was already missing
  `pkg-config` — exactly the drift class this closes.

- **Filing a bead during `task ci` no longer destroys the run**
  (`ley-line-open-080643`). The attestation snapshot hashed the whole tree,
  and `.beads/beads.jsonl` is tracked, so any rsry write between `begin` and
  `finish` invalidated the receipt — three full runs lost in one session. The
  receipt's claim should be "task ci passed for these INPUTS", and the bead
  export is not an input: nothing `task ci` runs reads `.beads/` (now asserted
  against the real repo by the fixture, so a future subtask that consumes the
  export re-fails the gate). Excluded via one pathspec — that file only, not
  `.beads/`, not a tolerate-churn mode. A source edit in the same window still
  invalidates, even alongside bead churn.

- **`lint:feature-reachability` no longer false-fails under a symlinked
  checkout** (`ley-line-open-db0920`). cargo prints physical manifest paths;
  the script compared them against a logical `pwd`. Entered through the
  `~/github → ~/remotes` alias every comparison missed and all 40+ declared
  features reported unreachable, aborting `task ci`. `pwd -P` canonicalizes,
  and the gate now asserts the CLI crate's own dir appears in cargo's
  reachable set before issuing any verdict — proving the two path universes
  coincide instead of trusting that they do.

### Changed

- **`leyline-cdc`'s read and rechunk APIs take parsed types**
  (`ley-line-open-b86699`, clean pre-1.0 break). `rechunk` takes
  `Edit::parse(offset, old_end, old_len)` instead of three transposable
  `usize`s. `read_range_into` takes a `SelectedRange` — parse-don't-validate;
  the read performs no second validation pass and its arithmetic is total
  under the type. `read_range`/`reconstruct` take a `Manifest`, making the
  previously undocumented complete-tiling precondition a signature. Also from
  the same review: `chunk_into` verifies stored hashes with `ensure!` in
  release builds (was debug-only), GC's byte-accounting balance is enforced
  in-transaction, `chunked_content_len` refuses negative lengths instead of
  wrapping, and `ContentSource::Empty` replaces the fabricated `Record`
  answer for zero-length reads.

### Added

- **`leyline_core::outboard` — incremental BLAKE3 root maintenance and
  per-chunk inclusion proofs** (`ley-line-open-b6a4dd`, the content-address
  half of the sub-file premise). Built on `blake3::hazmat`, so the chaining
  values and merges are the reference implementation's own: `root()` is
  bit-identical to `blake3::hash` of the buffer, pinned across every tree
  boundary shape. In-place edits re-hash only their dirtied 1 KiB chunks and
  refresh only the dirty ancestor path (interior nodes are cached per level —
  restriction-addressed caching at its fixed point, where the cache key IS
  the cached value); `root()` after an edit is O(log n) merges, asserted on a
  live counter. `prove`/`verify_chunk` are the per-page verify-on-fault
  primitive: any chunk verifies against the root alone. Mount wiring is the
  bead's tracked remaining half.

- **MCP wire-protocol facts are generated from a digest-pinned schema**
  (`ley-line-open-60f0d3`). LLO hand-mirrored MCP protocol facts and one went
  stale within days: SEP-2567/SEP-2575 removed sessions and `initialize` from
  the spec, and nothing noticed. `schema/mcp/protocol.2026-07-28.json` is now
  vendored (sha256 `ef70b61f…f40203`), and the new
  `leyline-mcp-protocol-schema` crate's `build.rs` fails COMPILATION on a
  digest mismatch, then derives every exported constant from the verified
  bytes — 21 `METHOD_*` constants plus `METHODS`, enumerated from the schema's
  `method.const` values, not curated. The build refuses to emit a set
  containing `initialize`; the only hand-typed value left is the digest, which
  verifies rather than trusts. The daemon's `tools/list` and `tools/call` arms
  import the generated constants. Found during wiring: the daemon still
  answers `initialize` (hardcoding `protocolVersion: 2024-11-05`) and `ping`,
  neither of which the pinned revision defines — the legacy posture is
  `ley-line-open-1227f2`.

  **cloister needs this**: `4ec276`'s session-semantics work was blocked on
  trustworthy protocol facts; these are generated, not recorded.

- **`mcp-descriptor` can describe an image publisher that serves no MCP**
  (`ley-line-open-0135fa`). notme's `server.json` failed validation because
  `Package.required` includes `transport`, and a placeholder transport would
  make cloister generate backends for tools that do not exist
  (`notme-6e5330`). The registry schema makes `packages[]` optional and
  provides the publisher-provided `_meta` extension, so an artifact-only
  descriptor now emits NO `packages` key and declares
  `…publisher-provided".artifacts` entries (Package shape minus transport,
  same tagless-identifier + version validation). A descriptor may carry
  packages, artifacts, or both; a transport-less `packages[]` entry still
  refuses. LLO's own `server.json` is byte-identical across this change.

  **notme + cloister need this**: the contract is on `cloister-02dd65`;
  notme regenerates after cloister's consumer lands.

- **Markdown inline content parses — doc symbol citations become facts**
  (`ley-line-open-ea1e42`). The block grammar leaves a paragraph as one
  opaque `inline` node: code spans did not exist as nodes at all, so no query
  over a parsed db could find a doc's symbol citations (measured by
  `mache-eb2bf3`). Every `inline` node now reparses under tree-sitter-md's
  `INLINE_LANGUAGE` via the existing injection mechanism, and each
  `code_span` emits a `node_refs` row on the host file with delimiters
  stripped — a backtick span citing a symbol IS a reference. Host `_ast` and
  `node_hash` values are byte-identical with the pass on or off: no κ
  additions, no `ir_schema_version` bump, no forced re-parse downstream.
  Escaped backticks and double-backtick spans behave per the grammar — which
  is the point; hand-rolled backtick scanning is where the precision problem
  came from.

  **mache needs this**: `drift_doc_dead_symbol_reference` (their 0.20)
  becomes writable — refs from `*.md` whose token joins no living def.

## [0.12.1] — 2026-07-29

Cut because three fixes landed on `main` after v0.12.0 was tagged, and two of
them are what downstream is actually waiting on. Telling consumers to pin a git
rev past the tag is exactly the "released is not the same as deliverable" gap
this project spent v0.11.3 and v0.12.0 closing — so it gets a release instead.

### Fixed

- **capnp's native field defaults reach the generated output**
  (`ley-line-open-f72fca`). `loud @0 :Bool = true` generated
  `.default(false)` — the type's zero standing in for the value the schema
  declares. `inputs/capnp.rs` never read `slot.defaultValue`, so a declared
  default never reached any emitter; v0.12.0's implicit-default fill then
  substituted the type zero.

  Precedence is now `$Default` annotation → capnp `= value` → type implicit.
  Covers `Bool`, `Text`, `Int32`, `UInt16` and both emitters — `json_schema.rs`
  had the same blind spot, since both read the one IR field.

  **cloister needs this**: any capnp field carrying a declared default has been
  generating the wrong value since v0.12.0.

### Added

- **`mcp-descriptor` describes multiple packages, each with its own optional
  transport** (`ley-line-open-44cc45`). `ServerMeta` carried a single
  `oci_image`/`oci_version` and required a transport, so it modelled exactly
  one producer — LLO — while claiming to be shared across ART.

  Validation now runs **per package**, so a second entry cannot carry a tagged
  identifier past a check that only looked at the first. The
  `art.cloister/v1` block is omitted entirely when there are no groups rather
  than emitted empty.

  **mache needs this**: two transports are two `packages[]` entries. Their
  original `Vec<Transport>` request would have emitted invalid JSON — the MCP
  schema has `transport` as a single `$ref`, not an array.

  LLO's own `server.json` is byte-identical across this change.

  **notme still cannot adopt it**, and that is a spec limitation rather than a
  gap here: `Package.required` includes `transport`, so the MCP schema cannot
  describe a producer that publishes images and serves no MCP. `render()`
  refuses such a package rather than emit a document that fails its own
  declared `$schema`. Tracked as `notme-6e5330`.

- **Two CI gates now mean what their names say** (`ley-line-open-085dff`,
  `ley-line-open-49da9a`). Omitted from this entry when v0.12.1 was first
  written, and added afterwards — the work shipped in #297, which is in this
  tag.

  `task image:smoke` **could not fail, only hang.** Its readiness probe sent no
  ADR-0022 token, so the gate answered 401, `curl -sf` treated 4xx as failure,
  and the container stayed up — neither loop condition could ever become true,
  and there was no deadline. Observed at 10 minutes against a healthy daemon.
  The step after it was independently vacuous: plain `curl -s`, piped to
  `head`, asserting nothing, then an unconditional `echo "smoke passed"`. It
  now authenticates, bounds every wait at 60s with container logs on failure,
  and asserts `tools/list` returns a **non-empty** array.

  The mutants check was named for the command it ran rather than what it
  covered, so on a PR touching both `Taskfile.yml` and unrelated source it
  rendered as an unqualified green while having mutated only the CDC allowlist.
  It is now named for its coverage, triggers on all of `rs/**` (previously
  `partition.rs` and the schema-bridge emitters got none), keeps the expensive
  allowlist run conditional, and adds diff-scoped mutation whose cost is
  proportional to the change rather than the codebase.

  Both scripts moved to `tools/` so shellcheck can read them, which immediately
  found an `eval` the YAML had been hiding.

- **Partition invariants are asserted across every domain**
  (`ley-line-open-c3916b`). The `b67a73` framing regression survived upstream
  CI because `framing_is_committed_to_the_address` tested `ByteStream` only —
  a universal-sounding name over a one-domain body — leaving the invariant's
  sole detector in a downstream repo. A parametrized harness now covers all
  three domains; reproducing the regression byte-for-byte fails it, while the
  old test still passes under the same mutation.

### Changed

- **The OCI image builds with `cargo-zigbuild` instead of krust**
  (`ley-line-open-e44960`). v0.12.0's image jobs failed and could never have
  succeeded: the workflow ran `cargo install krust --locked`, but the krust in
  use was a local `/tmp` path install while the `krust` on crates.io is an
  unrelated abandoned Vulkan bindings wrapper. Installing by bare name does not
  belong in a release path.

  **v0.12.1 is therefore the first release that publishes an OCI image.**

- **The release path is exercised on PRs** (`release-dryrun.yml`) — build and
  stage only, no publish, no registry credential, no OIDC identity. It found a
  missing `capnproto` dependency on its first run, on a branch rather than on a
  tag, which is the entire argument for it.


## [0.12.0] — 2026-07-28

Minor rather than patch: the partition-address fix below changes set-domain
addresses, and pre-1.0 semver puts a breaking change in the minor position.

> ### ⚠️ Read this before regenerating zod (`ley-line-open-8c00c6`)
>
> **Generated zod validators no longer reject a missing field.** This is a
> consequence of the append-only fix, not a bug in it, and **every** zod
> consumer inherits it silently on upgrade.
>
> capnp has no required fields — `Text` defaults to `""`, `Bool` to `false`,
> numerics to `0`. Emitting `.default("")` is therefore a *faithful* model of
> capnp, and faithfulness is exactly what removes zod's ability to reject an
> absent field. Reported by cloister after regenerating: a `cluster.toml` with
> no `metadata.name` now validates clean and builds unnamed.
>
> ```
> before:  metadata.name absent  ->  ZodError
> after:   metadata.name absent  ->  parses, yields ""
> ```
>
> That is correct for **decoding a wire message**, where absence genuinely means
> the default. It is wrong for a **hand-authored operator surface**, where
> absence usually means a typo — and it is the more dangerous direction, because
> the old behaviour failed loudly and the new one succeeds quietly.
>
> **If you validate hand-authored input with generated zod, you have lost a
> check and nothing will tell you.** The fix is not to re-add `required` to the
> generated schema — that would make it stop modelling capnp, and the next
> appended field would break old documents again. Move required-ness into a
> consumer-side semantic pass, which is what cloister did: *the schema models
> capnp, the consumer models its own surface.*
>
> `$Optional` and `$Default` are now honoured too, so a field a scheme
> genuinely wants optional can say so in the capnp rather than relying on the
> validator's accident.

### Added

- **Generator binaries are published with every release** (`ley-line-open-e44960`).
  LLO ships five code generators that downstream repos *run* — the four capnp
  plugins (`zod`, `go`, `jsonschema`, `tooldefs`) and `leyline-mcp-descriptor` —
  and none of them were ever released. Consumers had to SHA-pin a git dependency
  and `cargo build` a build-tool from source.

  That gap had a concrete cost: v0.11.3 shipped the `8c00c6` zod fix and cloister
  **still could not obtain it from the release** — they had to be told to move a
  git rev from `e8a501ba` (v0.7.9) to the v0.11.3 commit. "Released" and
  "deliverable" were different statements, which is the same shape as the OCI
  address being well-formed but unpullable.

  Now 20 assets (5 binaries × 4 targets) ship alongside the CLI, checksummed into
  the same `SHA256SUMS`. `tools/release-assets.txt` asserts the exact set, so a
  binary that fails to build **fails the release** rather than silently shipping
  a smaller asset set — verified by removing one and confirming staging aborts
  with the missing path named. Build cost is ~6.5s for all five, against ~52s for
  the CLI alone.

  **Not solved by this:** libraries. Consumers still SHA-pin `leyline-core` and
  friends as git dependencies, and cargo cannot unify git deps at differing revs
  — cloister had `leyline-core` resolving three times simultaneously. That needs
  crates.io and is tracked separately (`ley-line-open-c3e8c6`).

- **The OCI image `server.json` advertises is now actually published**
  (`ley-line-open-e44960`, found by cloister reviewing #288). `server.json`
  has named `ghcr.io/agentic-research/ley-line-open` since v0.8.0 and no
  workflow ever pushed it — verified: zero `ghcr` references across
  `.github/workflows/`, no build-push action anywhere.

  That gap was made *quieter* by v0.11.3, not better. cloister derives
  `<identifier>:<version>` (ADR-0038) and, when the address does not resolve,
  does **not** fail — it warns *"could not resolve an OCI digest — pinning by
  MUTABLE TAG"* and proceeds. So correcting the address **shape** converted a
  loud resolve failure into a warning that flows through:

  |          | v0.11.2            | v0.11.3         | now                |
  |----------|--------------------|-----------------|--------------------|
  | address  | derives to nothing | well-formed     | well-formed        |
  | image    | absent             | absent          | **published**      |
  | cloister | fails at resolve   | warns, proceeds | resolves a digest  |

  A `v*` tag now builds the image on native runners per architecture, pushes
  `linux/amd64` + `linux/arm64`, assembles a manifest list so
  `<identifier>:<version>` resolves to the list rather than one arch, and
  records a **build-provenance attestation** against the pushed digest
  (`gh attestation verify oci://…`). That attestation is the supply-chain
  property cloister asked for, and it is the one part that cannot live in the
  Taskfile — its entire value is the runner's OIDC identity, so a locally
  generated one would attest nothing.

- **`task image:verify-published`** — reads the address out of the committed
  `server.json` and proves it resolves to a digest. Schema validation
  (`ley-line-open-891dd5`) proves the address is well-formed; only this proves
  it is pullable, and v0.11.3 shipped well-formed and unpullable. Verified to
  bite: it fails today against the unpublished v0.11.3 image.

### Fixed — BREAKING (set-domain partition addresses)

- **`PartitionSpec::address` commits set-domain framing again**
  (`ley-line-open-b67a73` regression; found by cloister probing at 39e1e9b4,
  where their `address_matches_upstream_fold_for_a_known_spec` — green at the
  older pin — started failing). An earlier revision canonicalized `ChunkSet` /
  `RowSet` folds by sorting entry addresses **and dropping `Entry.a`/`b`**, on
  the theory that framing "carries no defined meaning" in set domains. But
  `Entry` documents those fields as scheme-defined, and downstream schemes
  define them — cloister's `glob-closure/v1` — so the address collided every
  framing variant of one address multiset: materially different declared
  decompositions shared a digest, violating ADR-0032 D2's operator, which
  folds `(addrᵢ, frameᵢ)` pairs.

  Set domains now sort whole entries by `(addr, a, b)` and fold
  `addr ‖ a ‖ b` per entry. Order-insensitivity is **kept** — a set has no
  order, so enumeration order stays erased; only the erasure of framing was
  the bug. A scheme that assigns framing no meaning must canonicalize it
  (e.g. to zero); a garnished sender is rejected by re-derivation from
  `scheme`+`params`, not by the fold guessing which fields matter.

  **Impact:** every persisted `ChunkSet`/`RowSet` address changes (none are
  produced in-repo; cloister's RowSet addresses re-derive under the fixed
  fold). `ByteStream` addresses — including `cmd_parse`'s segment root — are
  **bit-identical**, pinned by a known-answer test computed at the pre-fix
  revision, so `_meta.ir_schema_version` does not bump.

### Fixed — BREAKING (image tag)

- **The image tag is `v`-prefixed everywhere** — `ley-line-open:v0.11.3`, not
  `ley-line-open:0.11.3`, both locally and in the registry.

  cloister's review found ADR-0041's rule is unsatisfiable as written
  (`version` "MUST match the git tag AND the server.json version", where git
  tags carry `v`). The ecosystem had already split, each side self-consistent:

  ```
  rosary:  VERSION="${TAG#v}"   -> image :0.10.0    packages 0.10.0
  mache:   :${{ env.TAG }}      -> image :v0.19.0   packages v0.19.0
  ```

  The load-bearing invariant is that **`version` must match the pushed image
  tag**, because that is what makes `<identifier>:<version>` resolve. LLO emits
  `v0.11.3`, so it pushes `v0.11.3`. One convention, local and published, so
  there is no second rule to get wrong.

  **Impact:** `docker pull …/ley-line-open:0.11.3` was never valid (nothing was
  published); the correct address is `…:v0.11.3`. Anyone scripting against
  `task image`'s local tag should expect `localhost/leyline:v<version>`.

- **The image version is derived, not hardcoded.** `Taskfile.yml` carried the
  literal `0.11.3` in four places, which is exactly how an image gets published
  under a tag that disagrees with `server.json`. It now derives from the CLI
  crate's version — the same value `verify_release_version.sh` asserts across
  every manifest — and `task image:publish` **refuses** a `TAG` that disagrees
  rather than trusting its caller.

## [0.11.3] — 2026-07-28

### Fixed

- **Generated zod no longer contradicts capnp's append-only guarantee**
  (`ley-line-open-8c00c6`, filed from cloister; ADR-0004's ordinal rule).
  Every capnp scalar, enum and list has an *implicit default* — `Text` is `""`,
  `Bool` is `false`, numerics are `0`, an enum is its zeroth variant, a list is
  empty — which is precisely what makes appending a field at a higher ordinal a
  backwards-compatible change. The zod emitter rendered every field as
  unconditionally required, so appending one field broke six pre-existing
  cloister fixtures with `ZodError: expected "string"`. Those fixtures stand in
  for values written against the older schema — exactly the case the
  compatibility rule promises will still parse.

  The emitter also **dropped `$Optional` and `$Default` entirely**, while
  `json_schema.rs` honoured both. One IR produced two artifacts that disagreed
  about which fields may be absent, which is the failure generating both halves
  from one source exists to make unrepresentable.

  ```
  metaNamespace: z.string()              →  z.string().default("")
  tags:          z.array(...).readonly() →  ....readonly().default([])
  tier:          TierSchema              →  TierSchema.default("cluster")
  ```

  **Not covered:** an appended *struct* field. capnp reads an absent struct
  pointer as an all-defaults struct, but zod's `.default(v)` does not re-parse
  `v`, so `.default({})` would hand consumers a value their own TS interface
  says is impossible, and a lazily-parsed equivalent would not terminate for a
  self-referential struct. Appending a struct field remains a break; the carve-
  out is stated in `capnp_implicit_default` rather than left implicit.

  **Impact:** downstream repos should regenerate. Previously-rejected documents
  now validate and yield the value capnp would have.

- **`server.json`'s OCI identifier is resolvable again** (`ley-line-open-04300f`).
  v0.11.2 made the identifier tagless per cloister ADR-0041 but did **not** add
  the sibling `version` field that ADR-0041's shape pairs it with. ADR-0038's
  derive rule builds the image as `<identifier>:<version>`, so an address with
  no version derives to nothing — strictly worse than the tag it replaced.

  mache, the compliant reference, emits both: `"identifier":
  "ghcr.io/agentic-research/mache"` plus `"version": "v0.19.0"`. LLO now does
  the same, `v`-prefixed to match the git tag as ADR-0041 requires.

  `leyline-mcp-descriptor` now **rejects an empty `oci_version`**. Rejecting a
  tagged identifier while permitting an absent version enforced half the rule,
  which is how v0.11.2 shipped a broken shape past a guard that existed to
  prevent exactly this.

  **Impact:** consumers resolving the identifier can derive an image again.
  Anything that read v0.11.2's `server.json` got an address with no version and
  should re-read.

### Added

- **`server.json` is validated against the schema it pins**
  (`ley-line-open-891dd5`). The emitter declared `SCHEMA_URL`, wrote it into
  every descriptor's `$schema` key, and nothing ever read the spec — the crate
  asserted conformance it never checked. The schema is now vendored under
  `schema/mcp/` and both the emitted and the **committed** descriptor are
  validated against it, offline: a gate that fetches its own spec fails open
  the moment the network does.

  Three properties, because each covers a different way this drifts —
  `gen:server-json:check` proves committed == emitted, the new gate proves
  emitted is valid, and a `$id`/`SCHEMA_URL` equality check proves a bumped
  pin cannot keep validating against a stale vendored copy. A negative case
  (a `unix:` transport url) proves the validator reports violations rather
  than passing vacuously.

  **Correction to the record:** this was first filed claiming v0.11.2's
  descriptor was schema-invalid. It was not — `version` is absent from the
  schema's `required` array (`["registryType","identifier","transport"]`).
  What v0.11.2 broke was cloister ADR-0038's derive rule, a consumer contract.
  Both are now enforced, by different mechanisms.

- **Property tests over arbitrary schema-bridge IR** (`ley-line-open-8c00c6`).
  LLO owns the generator but runs no `tsc`, so emitted-TypeScript behaviour is
  not directly observable here — and the existing goldens are substring checks
  (`assert!(emitted.contains("subject: z.string()"))`), which accept any suffix
  appended to the type and so could not have caught the append-only bug. The
  new properties state the rule itself — *the emitted validator accepts absence
  exactly where capnp permits it* — and let proptest search field-type
  combinations no golden enumerates. Both are mutation-verified to fail when
  the fix is reverted.

## [0.11.2] — 2026-07-28

### Fixed

- **Overloaded symbols no longer overwrite each other** (`ley-line-open-5d3cb6`).
  The LSP walk keyed `_lsp` on `{parent_id}/{name}`, so C++ and TypeScript
  overloads — and TS declaration merging — collided by construction and
  `INSERT OR REPLACE` kept only the last. Measured against real servers: clangd
  emitted 3 `DocumentSymbol`s for 3 overloads of `add` and **one row survived**.
  `insert_node` is itself `INSERT OR REPLACE`, so the canonical `nodes`
  projection collapsed them by the same mechanism.

  Addresses are now built in two tiers. **δ** — the server's `detail`, e.g.
  `long (long, long)` — separates *discernible* overloads, so reordering them in
  a file leaves every address unchanged. A **cohort ordinal** applies only where
  δ cannot separate, i.e. byte-identical twins, where an impossibility result
  forces it: inserting an identical copy above or below yields the same file
  byte-for-byte, so no snapshot-local function can distinguish the two positions.

  Singletons keep the bare `{parent}/{name}`; every language that cannot
  overload is untouched.

  **Impact:** consumers reading `_lsp` or `nodes` for an overload-bearing
  language get one row per overload where they previously got one row total.
  The CLI also now reports when symbols collected exceed rows written, rather
  than printing a count of what the *server* returned and writing fewer.

### Added

- **MCP over a Unix domain socket** (`ley-line-open-6569de`) — `--mcp-uds <PATH>`,
  independent of `--mcp-port`. The socket is created mode `0600` and carries the
  same ADR-0022 token gate as the TCP listener, so `--mcp-no-auth` is not
  required to use it. The daemon's `--control` socket carries the ops protocol,
  not MCP, so this is the first MCP surface an attested caller can dial —
  cloister reaches bundles over `AF_UNIX` through notme-proxy.

- **`leyline-mcp-descriptor`** (`ley-line-open-4ec276`) — the `server.json`
  emitter as a shared crate, so producers stop reimplementing it. What it shares
  is the coverage enforcement, not the structs: every registered tool must be
  claimed by exactly one group, and orphans, ghosts, and double-claims are hard
  errors. A manifest advertising a tool the server does not register fails at the
  consumer, not at build.

### Changed — BREAKING for registry consumers

- **`server.json`'s OCI identifier is tagless** (`ley-line-open-04300f`). It read
  `ghcr.io/agentic-research/ley-line-open:<version>` — a tag, for an image LLO
  does not build and never pushes. cloister ADR-0041 requires "the registry path
  with no tag and no digest"; mache complied and asserted it in a test, LLO did
  not. `leyline-mcp-descriptor` now rejects a tagged or digest-pinned identifier
  outright, so no adopter can inherit it.

  **Impact:** anything resolving that identifier expecting a version-pinned tag
  must now resolve the path and select a tag itself. Publishing the image at all
  remains open against ADR-0041's own Opens.

## [0.11.1] — 2026-07-28

### Fixed

- **`ir_schema_version` is published on the version handshake and in
  `compatibility.json`** (`ley-line-open-348de6`). v0.11.0 crossed the
  `merkle-ast-v1` → `merkle-ast-v2` address lineage and **no consumer could
  learn it happened.**

  v0.11.0 made the marker load-bearing *inside* LLO — it joined the
  incremental-reuse guard, so a lineage mismatch forces re-derivation. That
  protects LLO's own parse path and does nothing for a consumer that reads the
  projection and never re-parses. The marker lived only in
  `_meta.ir_schema_version`, readable by someone who already had a projection
  open; neither surface a consumer checks carried it.

  `daemon.capnp` gains `irSchemaVersion @6` — additive, so `wire_format_major`
  stays `1` — and `compatibility.json` gains `ir_schema_version`. The Go
  bindings expose `HasIrSchemaVersion()`, which is the load-bearing accessor: a
  consumer talking to a pre-0.11.1 daemon gets `false`, and that *is* the
  answer — the lineage is unknowable there, so cached `node_hash` values cannot
  be assumed comparable.

  **Impact:** consumers that memoize on `node_hash` should compare this against
  the lineage they cached under and discard on mismatch. `COMPAT_DOC_SCHEMA_VERSION`
  bumps `1` → `2` per its own documented rule (adding a field bumps it).

  **v0.11.0 remains lineage-crossing with no channel.** Upgrading past it is the
  only way to detect the change.

## [0.11.0] — 2026-07-28

### Changed — BREAKING


- **`node_hash` is rewritten for bodyless trait signatures**
  (`ley-line-open-25811f`, ADR-0034 D4). The `node_hash` preimage hashes
  `canonical_kind(raw).unwrap_or(raw)`, and `function_signature_item` had no κ
  arm — so its preimage carried the raw tree-sitter kind. It now carries
  `function`, and every trait-signature `node_hash` changes with it.

  **Impact:** a consumer that cached or pinned `node_hash` for a Rust trait
  signature will see a different address after this release. Nothing else moves:
  the fold, the domain tag `llo/ast/v1`, and every other kind are unchanged, so
  hashes for all other nodes are byte-identical across the boundary.

  `_meta.ir_schema_version` moves `merkle-ast-v1` → `merkle-ast-v2` to record
  the lineage break. **Re-parse to obtain addresses under the new κ map.**

  This is the general rule ADR-0034 D4 now states: `node_hash` durability is
  conditional on the κ map and the tree-sitter grammar version, and any change
  to either is a generation-lineage event rather than a silent reinterpretation.

- **`Head.rootHash` now commits to the segment decomposition, not just to the
  concatenated bytes** (`ley-line-open-b64505`, ADR-0032 D2). The root was
  `BLAKE3(canonical(source) ‖ canonical(ast) ‖ canonical(bindings))` — a hash
  of a concatenation, which does not commit to where the parts divide, so two
  runs that split identical bytes differently shared a root. `segmentBytes`
  guarded only the *total*, catching a torn write but not a re-division.
  Absent and present-but-empty segments also collided, since both contributed
  nothing to the running hash.

  The root is now a tagged fold over the three segment addresses with ordinal
  and length framing, under scheme `leyline/segment-root/v1`, via
  `leyline_core::PartitionSpec`. Absent segments carry the `Hash::ZERO`
  sentinel so they stay distinct from empty ones.

  **Impact:** roots computed before this change are not reproducible after it.
  Chain continuity is unaffected — `parentHash` is copied from the prior head
  rather than recomputed — and existing signatures still verify against their
  stored values, since `head_digest` binds the recorded triple. Go consumers
  read `rootHash` and never recompute it, so no client breaks. Re-parse to
  obtain roots under the new scheme. Clean break per the pre-1.0 policy; the
  scheme tag is what makes any future change to this decomposition a `v2`
  rather than a silent reinterpretation.

### Changed


- **`nodes.record` is declared `TEXT`, not `JSON`** (`ley-line-open-f7966d`).
  SQLite assigns column affinity by substring-matching the *declared* type.
  `JSON` contains no affinity keyword, so it fell through to NUMERIC — and
  NUMERIC coerces any string that looks like a number:

  ```
  '007'  ->  7        typeof = integer     length 3 -> 1
  ```

  Every AST leaf whose text was numeric-looking was silently rewritten on the
  way in, and `leyline cdc enable` aborted on real corpora because of it.
  Changed at all three canonical DDL sites in `leyline-schema`.

  **Impact:** downstream repos pinning `leyline-schema` should move to this
  release together with the binary. Stored values are unaffected for
  non-numeric-looking tokens; numeric-looking tokens were already corrupted
  under the old declaration and are correct after a re-parse.

- **`node_defs` qualifies definitions by their full enclosing named-scope path**
  (`ley-line-open-23377a`, ADR-0034 D1). Definitions were qualified by *receiver*
  (impl type, trait, Go receiver, class) but never by enclosing named lexical
  scope, so five languages emitted colliding bare tokens — seven distinct
  `walk_and_insert` functions in LLO's own `refs.rs` shared one token.

  Qualification now accumulates the whole ancestor chain, in each language's own
  separator:

  ```
  rust    alpha::beta::f,  alpha::Handler::run
  java    Outer1.Builder.build
  cpp     alpha::helper,   geo::Shape::area
  python  Outer1.Helper.run,  deco1.wrapper
  ts      A.walk,  A.C.walk
  go      unchanged — the only language already correct
  ```

  **Impact: additive.** `node_defs` is a many-to-one alias index, so qualified
  rows are *added* and the bare aliases are preserved — every existing
  unqualified `find_definition` keeps working. Consumers wanting a durable
  address should key on `(source_id, qualified token)` per ADR-0034 D1.

  Ruby, PHP, Kotlin, Scala and C# have no def extractor and emit no `node_defs`
  rows at all; they are unaffected because they were never covered.

- **`_meta.ir_schema_version` is now load-bearing, and moves to `merkle-ast-v2`**
  (`ley-line-open-25811f`, ADR-0027 §Consequences, ADR-0034 D4). The marker was
  **write-only** — `cmd_parse` set it and nothing read it, so the lineage break
  it exists to announce was announced to nobody.

  It now participates in the incremental-reuse guard alongside the
  extraction/injection/query-set epochs, with the semantics those already
  document: **any disagreement — including the missing row every pre-marker
  arena has — disables the mtime+size unchanged-skip and forces full
  re-derivation.** Absence reads as stale, not as current.

  **Impact:** the first parse after upgrading re-derives every file, once. That
  is intended — it is how addresses under the previous κ map are replaced rather
  than silently retained. Consumers now have a programmatic way to ask whether
  cached `node_hash` values are comparable, which did not exist before.

  New gate `f8_ir_schema_version_invalidation` pins the behaviour from both
  sides: mutation-verified to fail on under-invalidation (no guard) *and* on
  over-invalidation (a guard that never matches, which would silently disable
  the incremental fast path).

- **ADR-0027 and ADR-0034 move from Proposed to Accepted.** LLO has committed to
  being mache's storage/presentation substrate — LLO is the data plane — and
  consumers pin against these contracts, so they no longer stand as drafts.

### Added


- **ADR-0034 — construct identity is a content/address pair.** `node_hash`
  answers *what is this code* durably; nothing answered *which one do I mean*.
  Records that ADR-0027 deleted the location-keyed `symbol_id` correctly (its
  preimage hashed the whole-file content hash, so any edit anywhere in a file
  rewrote every `symbol_id` in it) but never scoped a replacement. Fixes the
  address as `(source_id, qualified token)`, names the emitter as the single
  canonicalization authority, and states `node_hash`'s durability conditions.

- **`docs/problems/symbol-identity.md`** — the problem decomposition behind
  ADR-0034, with a 38-row evidence matrix. Each claim carries its verification
  method and a ref pinned to a commit, and verdicts distinguish what was
  measured here from what a consumer reported and what remains unverified.

- **`leyline_core::partition`** (`ley-line-open-b67a73`, ADR-0032) — the tagged
  fold over a declared decomposition. Domain separation via `new_derive_key`
  and length-prefixed fields, so an address commits to its decomposition rather
  than to the concatenation of its parts. No hash-algorithm field, deliberately:
  multiformats-style agility is an anti-feature under a locked σ.

- **ADR-0032 — declared decompositions** (`ley-line-open-ef5c1d`). Records that
  the substrate's roots are incommensurable rather than merely unlinked, that no
  root homomorphism can exist, and that cross-structure binding is therefore
  co-attestation with re-derivable consistency.

### Fixed


- **Bodyless trait signatures carry `canonical_kind = 'function'`, not NULL**
  (`ley-line-open-25811f`). `function_signature_item` had no arm in the Rust κ
  match and fell through to `None`. NULL was doubly wrong:
  `idx_defs_canonical_kind` is a *partial* index (`WHERE canonical_kind IS NOT
  NULL`), so those rows left the index entirely; and NULL is also the documented
  pre-migration escape, so a consumer could not distinguish an old projection
  from a trait signature.

  Rust was the outlier, not the precedent — C folds a prototype and its
  definition both to `function`, Java's `abstract void run()` yields `method`,
  and a TS interface's `walk(): void` yields `method`.

- **CDC GC reclaims chunks pinned by dead manifests** (`ley-line-open-b5e56f`)
  — `collect_unreachable_chunks` deleted only from `content_chunks` and read
  `content_manifest` purely as a reachability predicate, so a manifest whose
  freshness witness could not be satisfied kept its chunks reachable forever:
  reads correctly refused it, GC correctly saw a reference, and `leyline cdc
  gc` reported success while reclaiming nothing. Dead manifests are now reaped
  before the reachability pass, in the same transaction, including during a
  dry run so the estimate reflects what is actually reclaimable. `GcReport`
  gains `reaped_manifest_rows` / `reaped_manifest_nodes`.

- **`leyline-sheaf` hashes through σ** (`ley-line-open-b61cd6`, ADR-0032 D5) —
  restriction keys and Merkle roots used SHA-256 in production source, at
  exactly the composition boundary where `substrate.rs` warns that mixing hash
  functions breaks (DET) and (CR). All hashing now routes through
  `leyline_core::ContentAddressed`; `sha2` is no longer a dependency. ADR-0031
  is amended rather than grandfathered. Restriction keys are not persisted
  outside the crate, so this invalidates in-memory cache entries and migrates
  nothing.

## [0.10.4] — 2026-07-26

**Transactional CDC reads and a fail-closed public release contract.**

Patch release. The binary, implementation crates, public schema crates, daemon
`SCHEMA_VERSION`, and Apache-2.0 Go schema module advance together to
`0.10.4`. The typed daemon JSON package at `daemon/wire` already existed in
the v0.10.3 module; v0.10.4 makes that consumer surface explicit,
documentation-visible, and executable through an external-module compilation
gate. `wire_format_major = 1` and `compat_min_schema_version = 0.6.0` remain
unchanged.

### Fixed

- **Transactional BlobStore range reads** (`ley-line-open-ef5c84`) — chunk
  selection, manifest validation, blob fetch, reconstruction, and transaction
  completion now form one fail-closed read. Reversed or out-of-bounds
  intervals, missing chunks, malformed spans, length mismatches, and commit
  failures return without modifying the caller buffer. Fallback offsets use a
  checked conversion on 32-bit targets.

- **Fail-closed release publication** (`ley-line-open-9bfd98`,
  `ley-line-open-ed37c9`) — build jobs remain read-only; the sole credentialed
  publisher is unreachable until every target artifact verifies. It flattens
  the exact eight payloads, generates one aggregate non-self-referential
  `SHA256SUMS`, reverifies it, and only then creates or updates the release.
  The same public verifier recovers the missing v0.10.3 manifest without
  rebuilding or moving either historical tag.

### Changed

- **Supported Apache schema consumer API** (`ley-line-open-efec2d`) —
  `clients/go/leyline-schema/daemon/wire` is now documented as the canonical
  typed JSON response/event package and compiled from a hermetic external Go
  module in CI. Consumers should import it instead of duplicating wire structs.

## [0.10.3] — 2026-07-24

**Consumer-ready CDC: incremental writes, explicit activation, and transactional
reachability GC.**

Patch release. The binary and implementation Rust packages advance to `0.10.3`.
The public schema does not: the `leyline-schema`, `leyline-public-schema`, and
`leyline-schema-capnp` Rust packages, daemon `SCHEMA_VERSION`, and latest Go
module all remain `0.10.2`, because this release changes only private,
rebuildable `content_*` indexes. The content-identical nested
`clients/go/leyline-schema/v0.10.3` module tag was published at release commit
`a4f57673f0f79d0e3dd8808f19a8b6fc9c5b3347` so public Go module consumers
could resolve the release version. `wire_format_major = 1` and
`compat_min_schema_version = 0.6.0` are unchanged.

### Added

- **Transactional CDC reachability GC** (`ley-line-open-035363`) — `leyline
  cdc gc --db <projection.db>` now accounts for and deletes chunk rows that no
  committed manifest references. The reachability decision, deletion, and
  final accounting share one IMMEDIATE transaction; shared chunks survive
  until their final manifest disappears, failed sweeps roll back, repeated
  sweeps are idempotent, and `--dry-run --json` exposes deterministic rows and
  bytes without mutation. This operates only on private `content_*` indexes;
  existing projections receive a private manifest-hash index so reachability
  stays linearithmic instead of quadratic. Byte totals are deduplicated payload
  accounting, not SQLite file shrinkage. There is no `leyline-schema`, wire,
  `SCHEMA_VERSION`, or compatibility bump.

- **Production CDC activation** (`ley-line-open-f16e53`) — `leyline cdc
  enable --db <projection.db>` now creates and resumably backfills the derived
  chunk tables from authoritative readable `nodes.record` leaves. `leyline
  daemon --cdc` performs the same activation before publishing its first arena
  snapshot. Activation is deterministic, bounded by `--batch-size`, reports
  progress, reads and commits each node under an IMMEDIATE transaction for
  safe concurrent-writer exclusion and resume, validates freshness and source
  size witnesses, and is idempotent. Keyset pagination keeps the scan linear
  and stable across deletion of earlier rows. A final writer-excluding
  freshness check repairs a concurrent insert or update that appeared behind
  the cursor, then repeats its bounded scan. A consumer gate parses a
  deterministic 1 MiB fixture, activates CDC, auto-grows and publishes the
  arena, reopens it through the verified reader, and requires a 4 KiB interior
  read to be byte-for-byte equal while touching at most two chunks.
  `nodes.record` remains authoritative; `content_chunks`, `content_manifest`,
  and `content_manifest_meta` remain rebuildable private derived tables. No
  `leyline-schema`, Cap'n Proto wire, `SCHEMA_VERSION`, or compatibility
  version change.

### Changed

- **Incremental CDC writes** (`ley-line-open-bd8d33`) — chunk-backed graph
  writes now capture a freshness-verified old manifest and call
  `rechunk_with_stats`, so a small edit hashes only its bounded resync window
  instead of the whole file. A differential graph harness requires the durable
  manifest and reconstructed bytes to equal a full rechunk after overwrite,
  append, beyond-EOF, boundary, and empty-write cases. No `leyline-schema` or
  wire-format change.

- **Local/CI build parity and reusable release artifacts**
  (`ley-line-open-7c2361`) — Taskfile tasks are the shared execution boundary
  for local and runner stages, Rust 1.97.1 is pinned on both, sccache reuses
  compilation across jobs without bypassing Task's hashed status checks, and
  downstream release jobs consume verified staged artifacts instead of
  rebuilding the same source independently.

- **CDC-capable FFI release assets** (`ley-line-open-048393`) — the
  `libleyline_fs-*` static libraries consumed by mache now build with explicit
  `--features cdc`, matching the v0.10.3 CLI and the materialize-on-read tests.
  A Taskfile contract gate keeps local smoke-test and target release builds on
  the same feature surface.

## [0.10.2] — 2026-07-23

**Chunk-backed content reads, a permissive schema layer, and a high-severity dependency fix.**

Patch release. No wire/schema change — `wire_format_major` and `compat_min_schema_version` (0.6.0) are unchanged, and `SCHEMA_VERSION` tracks the package version to `0.10.2` as usual. Everything new is additive and opt-in: the chunk store lives behind `--features cdc`, and an arena without chunk tables reads exactly as it did before.

This is the release mache and rosary were both blocked on — `leyline-cdc` and the jj multi-workspace API landed after `v0.10.1` and were unavailable to any consumer pinning a release.

### Added

- **Go schema module `clients/go/leyline-schema/v0.10.2`** — first nested-module
  tag since `v0.7.1`, carrying the canonical `leyline-net/v1` bindings, signed
  `Head` fields, and the module-local Apache-2.0 license. The Go module has no
  version file; the nested tag is its release boundary and is cut from the same
  commit as the binary `v0.10.2` tag.

- **Chunk-backed content storage (`leyline-fs --features cdc`)** — bead `ley-line-open-87bf00`.
  `read_content` served a byte range by `SELECT record`, loading the whole file and slicing it: a 4 KiB mount read of a 100 MB file materialized 100 MB. Content is now stored as content-defined chunks (`content_chunks`) plus per-node spans (`content_manifest`), so a range read becomes a `WHERE` clause and only overlapping chunks are read.

  `nodes.record` remains authoritative — it is the cross-runtime contract mache also writes — and the manifest is a derived index. Because a stale manifest would serve wrong bytes, `content_manifest_meta` records the `(size, mtime)` each manifest was built from and reads refuse any manifest whose source moved on. A missed invalidation therefore degrades to slow-but-correct rather than silently wrong, including for writers outside this crate (`leyline-ts`'s reproject re-inserts nodes with a fresh `mtime`).

- **`leyline-cdc`** (`ley-line-open-9989d2`) — content-defined chunking over HuggingFace's `gearhash` with xet's boundary parameters, BLAKE3 chunk identity. Includes `rechunk`, which rescans only an edit's interval and is required to equal a full re-chunk bit-for-bit. In v0.10.2 the chunk-backed write path still rebuilt the full manifest; v0.10.3 wires this primitive into localized writes and pins it byte-for-byte against a full re-chunk oracle.

- **Per-agent jj workspaces over one shared store** (`ley-line-open-99a9fe`) — `add_workspace` / `forget_workspace` / `workspace_names`, driven purely through `jj-lib` with no `jj` subprocess. `leyline-vcs` now enables jj-lib's `git` backend, which `default-features = false` had silently removed.

### Changed

- **Schema and wire-contract crates relicensed to Apache-2.0** (repository remains AGPL-3.0-or-later). The interface layer is now permissive so other runtimes — mache first — can implement and consume the contract without inheriting copyleft:

  - `clients/go/leyline-schema/` (the generated Go bindings mache imports; previously inherited the root AGPL by having no license of its own)
  - `rs/ll-core/schema-capnp`, `rs/ll-core/public-schema`, `rs/ll-core/schema`, `rs/ll-core/schema-spec`

  Effective rather than nominal: none of these crates depend on an AGPL crate in this workspace — only `capnp`, `capnp-json`, `rusqlite`, `anyhow`, all permissive — and the dependency edge runs one way, with AGPL crates consuming the schema crates and never the reverse. Relicensing is clean on authorship as well: every commit touching these paths is from the sole copyright holder.

- **Toolchain pinned to stable 1.97.1 for CI *and* local** (`ley-line-open-75444d`). `rust-toolchain.toml` means rustup gives contributors exactly the compiler the runners use; `task lint:toolchain-parity` stops the two pins drifting. The previous `nightly-2026-07-12` pin existed only to dodge an ICE a later nightly introduced — nothing here needs nightly (no `#![feature(...)]` anywhere in `rs/`), so it was babysitting a problem being on nightly created.

### Security

- **`fuser` 0.15 → 0.16 — GHSA-cvmj-47v9-35m9 (high).** Uninitialized memory read and leak in `fuser` < 0.16.0, reachable through the FUSE mount path (`leyline-fs --features fuse`). No API change on our side.

  fuser 0.16 also changed its **default feature set** from `["libfuse"]` to `[]`, silently switching to a pure-Rust mount implementation that is Linux-only; `features = ["libfuse"]` is now explicit. That is the second dependency in as many days whose default-feature change removed a backend with no call-site signal — the first being `jj-lib`'s `git` feature above.

### Fixed

- **`--features all` did not compile** — `daemon/embed.rs` called
  `.lock().map_err(..)` and `if let Ok(mut q) = queue.lock()` against a
  `parking_lot::Mutex`, whose guard is not a `Result`. Written against
  `std::sync::Mutex`'s API, it had never built under `--features vec`. `task
  ci` only builds DEFAULT features, so it was invisible; it surfaced only when
  this release's binary was validated by hand. That matters because
  `task install:full` uses `--features all` and is the documented install for
  mache and downstream daemon consumers. New `task check:all-features` gate in
  `task ci` stops it recurring.

- **Four writers left a live, stale chunk manifest** — found by adversarial review before release. The worst was not staleness but disclosure: node ids are paths and paths get reused, so an orphaned manifest attached to the next file created at that path, and a brand-new never-written file read back a deleted file's bytes. Fixed structurally via the freshness witness above, with regression tests for `truncate`, `remove_node`, `rename_node`, and `batch_splice`'s non-AST arm.

- **Two wall-clock test gates that failed under CPU load with nothing broken.** `f2_concurrent_writers_throughput`'s parallel-vs-serial ratio moved behind `LLO_PERF_GATES` (measured always, asserted in `task test:perf`), and `fs_concurrent_put_get_interleaved` lost its 50 ms sleep entirely in favour of fixed iteration counts. A new `sleep_in_tests` smell rule holds the line at the remaining 25 occurrences (bead `ley-line-open-c6101e`).

## [0.10.1] — 2026-07-22

**Additive: per-leaf Merkle inclusion proofs on the shared tree primitive.**

Patch release. No wire/schema change; no `SCHEMA_VERSION`-visible behavior change. `leyline-sheaf`'s Merkle primitive (`compute_merkle_root`/`hash_node`) gains `merkle_proof` / `verify_merkle_proof` / `MerkleProof` — per-leaf inclusion proofs on the existing SHA-256, domain-separated (0x00/0x01/0x02), odd-tail-promotion tree. Closes the gap ley-line's BEP-52 progressive verification and LLO's F4/T4 both need, so the wire and at-rest paths share one Merkle convention instead of forking. Bead `ley-line-open-31ec98`.


## [0.10.0] — 2026-07-22

**The at-rest Σ `Head` can now be signed and verified on load, with a substrate-canonical key identifier (workstreams S1 · S2 · S3).**

Minor release. Wire format unchanged (`wire_format_major = 1`, `compat_min_schema_version = 0.6.0`); `SCHEMA_VERSION` tracks the package version to `0.10.0` as usual. The two new `Head` fields (`signature @5`, `signerKid @6`) are additive capnp ordinals — an unsigned head is byte-identical to v0.9.0, so Σ root does not advance for unchanged data and arenas built by v0.9.0 need no re-derivation. Signing and verification are both opt-in and off by default.

### Added

- **Signed at-rest `Head` (workstreams S1 / S2 / S3)** — beads `ley-line-open-f8eda9` (sign + verify) and `ley-line-open-24bd97` (canonical kid).
  The `Head` gains two additive capnp fields, `signature @5` and
  `signerKid @6`. What is signed is not `rootHash` but a domain-separated
  digest binding `(generation, rootHash, parentHash)`, so a signature cannot
  be replayed at another generation or grafted onto a forked chain. Ed25519,
  matching the frozen `leyline-net/v1` manifest so the in-flight manifest and
  the at-rest head share one scheme and one trust root.

  Both sides are opt-in and off by default:

  - `LEYLINE_HEAD_SIGNING_KEY` — hex-encoded 32-byte Ed25519 seed. Absent ⇒
    heads are written unsigned, byte-identical to pre-S1. Malformed ⇒ hard
    error, never a silent fallback to unsigned.
  - `LEYLINE_HEAD_TRUSTED_KEYS` — comma-separated hex Ed25519 public keys.
    When set, a head is verified before it is adopted as chain state; a
    signature that is present and does not verify is always refused. A list
    rather than a single key so rotation has an overlap window.
  - `LEYLINE_HEAD_REQUIRE_SIGNATURE=1` — additionally refuse *unsigned*
    heads. Off by default so existing unsigned arenas keep working.

  Adding these fields does not change canonical bytes for an unsigned head
  (ADR-0014 §1 additive ordinals), so Σ root does not advance for unchanged
  data. Go bindings regenerated.

  `signerKid` is the canonical key identifier signet ratified for the whole
  substrate (signet ADR-012 / bead `signet-248d17`, consumed here per
  `ley-line-open-24bd97`): `lowercasehex(SHA-256(canonical SPKI DER)[:16])`,
  32 hex chars, stored so it is byte-identical to notme's JWKS `kid`. LLO's
  conforming derivation is gated against the ADR's pinned cross-language
  vector. Three normative MUSTs are honored: the kid is canonicalize-then-hash
  by construction (R2), shape-validated `^[0-9a-f]{32}$` at the read boundary
  (R4), and used only as parity — `verify_head` still checks the signature
  against every trusted key, so a spoofed `kid` can neither admit an untrusted
  signer nor exclude a valid one (R1).

  Known scope limit: no `kid`→public-key registry exists yet, so a verifier's
  trust set is still supplied by configuration (`LEYLINE_HEAD_TRUSTED_KEYS`)
  rather than resolved from a JWKS. Resolving the kid against notme's authority
  is the downstream work (`notme-254f03`, `cloister-2508ec`).

## [0.9.0] — 2026-07-20

**The sheaf question resolves: restriction-addressed derived-view caching (ADR-0031 GO) after the embedding-stalk NO-GO (ADR-0030), plus injected-subtree extraction and arena-resident query sets.**

Minor release. Wire format unchanged (`wire_format_major = 1`, `compat_min_schema_version = 0.6.0`, `EXTRACTION_EPOCH = 4`); `SCHEMA_VERSION` tracks the package version to `0.9.0` as usual. No table changes mache reads; arenas built by v0.8.0 need no re-derivation.

### Added

- **Injected-subtree extraction (injections MVP)**. `injections.scm` drives extraction into embedded languages — the first path is `go → sql` (SQL string literals inside Go). Injected subtrees are extracted under the same `@def`/`@ref` capture vocabulary as their host, so a query embedded in host code becomes first-class facts. Bead `ley-line-open-c822a6` (#230).
- **Arena-resident query blobs**. The `.scm` query sets that drive extraction are carried inside the arena rather than only on disk, so an arena is self-describing about the rules that produced its facts. Bead `ley-line-open-e72629` (#231).
- **`leyline-schema-bridge` annotation vocabulary + tool-definitions output**. Annotations on capnp structs drive an MCP tool-definitions emitter (first consumer: rosary's generated MCP registry), on top of the zod/Go/json-schema family. Bead `ley-line-open-beb8bb` (#232).
- **`restriction_cache` — reusable restriction-addressed review cache (ADR-0031)**. `rs/ll-open/sheaf/src/restriction_cache.rs`: a parser-independent module keying an expensive derived-view review (call-target resolution, public-API surface) on a cheap, resolution-free input-closure hash. Two review families ship — call-target (over `node_refs`) and public-API (over `node_defs`) — each with its own restriction, so a helper rename invalidates the call-target review but not the public-API review. Keyed on the ADR-0027 `node_hash` declaration subtree for reflow- and body-invariant stable identity. Beads `ley-line-open-054048` (#242), `ley-line-open-0567e8` (#244).

### Changed

- **ADR-0030 (sheaf over embeddings) — NO-GO, scoped and amended**. A falsification ladder (rungs 1–3: embedding-stalk divergence, AST-structural value, skip-safety invariant) plus a git-replay value experiment found that approximate embedding-stalk distance is not a sound cache-invalidation skip gate — δ⁰ cohomology is decoration over a hash-gated reverse-dependency BFS. The NO-GO is scoped to *approximate distance gating* and amended (not reversed) to point at the exact construction below. Beads `d4e605`, `d53329`, `d50164`, `716c69` (#234–#239, #241).
- **ADR-0031 (restriction-addressed derived-view caching) — GO, the positive construction**. CAS gives exact identity for stored objects; restriction-addressed caching gives exact identity for consumer-observable *derived views*. Verified empirically by git-replay: **0 false-skips over 1786 real region-edits** (682 sound true-skips, 90.7% skip rate, whole-object baseline 0). "Restriction maps earned rent; cohomology did not." Beads `ley-line-open-0505b3`, `055f79` (#240, #243).
- Smell-baseline refresh — dropped ~200 phantom `unwrap` sites and a renamed-tool path. Bead `ley-line-open-4b7a1b` (#233).

### Fixed

- **beads store no longer git-tracks the binary DB**. `.beads/beads.db` (a binary store) was git-tracked, so a `git merge`/`checkout`/`reset` touching it on a binary conflict destroyed uncommitted bead state (observed as data-loss incident `rosary-05fbe0`). The binary is now gitignored and bead state is shared via a git-tracked `.beads/beads.jsonl` export — human-diffable, merge-safe, and reconstructible into the operational store. Bead `ley-line-open-8d47b2` (#245).

## [0.8.0] — 2026-07-15

**Extraction becomes data: one generic query engine, ten languages, and grammar coverage for mache's full registry.**

Minor release. Wire format unchanged (`wire_format_major = 1`, `compat_min_schema_version = 0.6.0`); `node_refs` gains one additive nullable column. `EXTRACTION_EPOCH` is 4 — arenas built by earlier binaries re-derive all facts on first adoption (one full-tree pass; the epoch mechanism below is itself new in this release).

### Added

- **Generic `.scm` query engine — per-language extraction is data, not code**. `rs/ll-open/ts/src/query_engine.rs` interprets tree-sitter query files (`rs/ll-open/ts/queries/<lang>/tags.scm`) into `node_defs`/`node_refs`/`_imports` emissions under a small capture vocabulary (`@def`/`@ref`/`@import`/`@name`/`@qualifier`/`@path`/`@alias`, per-pattern `(#set! qualifier-separator …)`). All five hand-written extractors (go, rust, python, javascript, typescript) are ported behind their unchanged fixture tests — byte-identical emission, including dual-emit (`Receiver.Method`+`Method`), value-position refs, and import alias defaulting. Matching is anchored per node (`set_max_start_depth(0)`), so the content-addressing fold's `node_id`/`container_node_id` threading is untouched. Remaining per-language imperative code is limited to documented ancestor-qualification fixups (queries match downward only). Beads `ley-line-open-206d53`, `42f2b3`, `426dfd`, `451f77`.
- **Tier 1+2 grammar coverage for 16 new languages** — sql, bash, java, c, cpp, toml, dockerfile, ruby, php, kotlin, swift, scala, c-sharp, css, groovy, lua now parse and validate (ERROR/MISSING enumeration via the `validate` op, name/extension/filename resolution incl. `Dockerfile`/`Containerfile`/`Jenkinsfile`). mache's post-CGO registry coverage: 27/28 (cue skipped — no tree-sitter-0.26-compatible crate; documented). Bead `ley-line-open-46ae48` under `e5addb`.
- **Tier 3 extraction for five new languages, authored as queries from day one**: java, c, cpp (bead `ley-line-open-5e21c2` — `extract_c` is a pure engine delegate with zero imperative arms), plus honest PARTIAL algebras for sql and bash (bead `ley-line-open-780821` — CREATE-family defs with schema-qualified dual-emit + relation/invocation/trigger refs for sql; function defs + static command refs + static `source` imports for bash; rejections documented in the `.scm` headers: no index/trigger-name defs, no column refs, no `$VAR` refs, no dynamic source paths).
- **`node_refs.qualifier` column (additive, nullable)**. The bare-token row of a dual-emit pair carries its qualifier (`fmt.Println()` → the `Println` row carries `fmt`; `std::process::exit()` → `exit` carries `std::process`; sql `analytics.events` → `events` carries `analytics`), NULL elsewhere — package-scoped consumer rules filter/GROUP BY structurally instead of string-splitting tokens. Legacy arenas get the column via ALTER on adoption. Discharges the `b9d1d5` plan (referrer half shipped as `container_node_id` in v0.7.4). Beads `ley-line-open-4dde42`, `b9d1d5`.
- **`leyline-schema-bridge` json-schema emitter** (`capnpc-schema-bridge-jsonschema`): JSON Schema draft 2020-12, one MCP-`inputSchema`-compatible `$defs` entry per struct, unions as `oneOf` of strict single-key branches, `additionalProperties: false` mirroring zod's `.strict()`. Cross-emitter agreement gate keeps zod/Go/json-schema outputs structurally aligned. First consumer: rosary's generated MCP tool registry. Bead `ley-line-open-6585aa`.
- **`leyline-schema-bridge` — capnp → zod TS / Go codegen, lifted from `cloister/tools/schema-bridge` (cloister ADR-0036 Phase 2)**. Build-time `capnpc` plugin family at `rs/ll-open/schema-bridge` — `capnpc-schema-bridge-zod` / `capnpc-schema-bridge-go`, output format dispatched by argv[0] basename, same shape as `capnpc-rust` / `capnpc-go`. Fail-fast self-maintenance invariant: any capnp construct without a complete IR-and-emit mapping is a hard error, never a silent `z.unknown()`. No daemon, no port, no SQLite sidecar — same posture as `leyline-cas-ffi`; same lift pattern as the 2026-05-09 `leyline-sign` lift. The hermetic test corpus (34 tests, no capnp CLI needed, + 2 `#[ignore]`d aspirational stubs) moves with it. Changes relative to the cloister copy beyond the rename: capnp 0.24 → the workspace's `=0.25.0` pin (builds clean, zero code change), and the emitters' 94 `write!`-to-`String` `.unwrap()`s become `.expect("write! to String is infallible")` per the `unwrap_without_expect` gate's drawdown discipline — no baseline growth. Cloister deletes its vendored copy and consumes upstream as a follow-up on its side; first planned new consumer after that is rosary (MCP `inputSchema` via a future json-schema output — follow-up bead). Bead `ley-line-open-0806dc`.

### Fixed

- **Extraction-rules changes now invalidate derived facts**. `node_defs` / `node_refs` / `_imports` are keyed on `node_hash` — a fold over source bytes only — so upgrading to a binary with different `extract_*` emission (v0.7.8's keyed_element/argument_list refs did exactly this) left existing arenas serving stale rows until source bytes happened to change; the sheaf saw no change to invalidate. `parse_into_conn` now stamps the extraction epoch that produced the current facts (`_meta.extraction_epoch`; new `EXTRACTION_EPOCH` constant in `leyline-ts::refs`, superseded by the query_set_hash when queries-as-data lands under bead `ley-line-open-206d53`) and disables the mtime+size unchanged-skip for the whole pass when the stored epoch disagrees — including pre-epoch arenas with no row. One full-tree pass re-derives everything; same-epoch incremental skip is unchanged, and the epoch is deliberately not folded into `node_hash` (parse identity stays decoupled from extraction version). New F6 gate `f6_extraction_epoch_invalidation.rs`. No change to the tables mache reads. Bead `ley-line-open-20988a`.

### Added

- **`schemas/net.capnp` — canonical home for the leyline-net generic wire frames**. `Manifest` / `ToolCall` / `ToolResult` (plus `Content` / `BinaryContent`) were spec'd in cloister's `wire/cloister.capnp` (cloister ADR-0005) and hand re-vendored by rosary — a leyline-named protocol whose canonical copy lived in a cloister subdirectory. LLO now holds the canonical schema (`rs/ll-core/schema-capnp/schemas/net.capnp`, new fileId `0xa25bb2a310446125`; fileIds never reach the wire) with a `leyline-net/v1` spec dir (`rs/ll-core/schema-spec/leyline-net/v1/`: README, wire doc, 12 digest-pinned vectors × 2 byte-forms + `digests.json` + `VECTORS.sha256`). Vector bytes were captured from the ORIGINAL cloister schema and are byte-equal to cloister's committed TS fixtures — the split is provably wire-neutral. Drift gates: BLAKE3 pins hardcoded in `tests/leyline_net_vectors.rs` (encode byte-equality, decode field-equality, `capnp eval` cross-schema checks incl. a skip-if-missing live gate against a sibling cloister checkout) + the `VECTORS.sha256` gate in `leyline-schema-spec`. Go bindings at `clients/go/leyline-schema/net`. Downstream repoints are separate beads (cloister wire schema; rosary re-vendor `rosary-086973`, shipped same day as rosary PR #368). Bead `ley-line-open-083344`.

### Changed

- **`task ci` orders compile-free gates first** (`fmt:check`, `lint:blake3`, `readme:version-check` before `check`/`clippy`/`test`): a formatting slip now fails in under a second instead of after minutes of compilation. Bead `ley-line-open-9ca974`.

### Compat matrix

| | value |
|---|---|
| `binary_version` / `schema_version` | 0.8.0 |
| `wire_format_major` | 1 (unchanged) |
| `compat_min_schema_version` | 0.6.0 (unchanged) |
| `EXTRACTION_EPOCH` | 4 (1 → 4 this release; older arenas re-derive facts on adoption) |

### Not shipped this release

- Injections (`injections.scm`, embedded-language blocks) and arena-resident query blobs (content-addressed `.scm` distribution with hash-allowlisted overrides) — the remaining phases of the queries-as-data design; next release.

## [0.7.9] — 2026-07-15

**Fix the `nfs`-only feature build + guard it with a CI regression.**

Patch release. No wire, schema, or API change — `wire_format_major = 1` and `compat_min_schema_version` stay unchanged. Bundles the #214 build fix with a permanent regression rail so an nfs-only consumer can't be broken again.

### Fixed

- **`leyline-fs` `nfs` feature was missing `dep:libc` (PR #214)**. `fs/nfs.rs` calls `libc::getuid()`, but `libc` was declared only under the `fuse` feature. The default build (`fuse` + `nfs`) masked it; a consumer building `--no-default-features --features nfs` — cloister's mediator, which serves NFS on macOS with no macFUSE/kext — hit `E0433: unresolved module libc`. The `nfs` feature now pulls `dep:libc` directly. Bead `ley-line-open-95cd90`.

### Added

- **`build:fs-nfs-isolated` CI regression task**. Builds `leyline-fs --no-default-features --features nfs` in isolation so a dep declared only under `fuse` can never again silently break the nfs-only surface. Runs in the common `ci` gate. Pure Rust (`nfsserve`), no system deps. Bead `ley-line-open-95cd90`.

## [0.7.8] — 2026-07-14

**Mache CGO-removal unblock (validate `emit_ast` + identifier-as-VALUE refs) + substrate-quality wins (`parking_lot` swap, `smell-projector` rename, HDC + sheaf docs).**

Patch release bundling two mache-blocking feature adds with three substrate-quality wins. Wire-additive on the `validate` op JSON response; extractor-additive on the Go refs pipeline. `wire_format_major = 1` unchanged; `compat_min_schema_version` stays at 0.6.0.

### Added

- **`validate` op `emit_ast: true` extension** — mache's writeback linter folds ONE parse into both syntax validation AND `_ast` / `node_defs` / `node_refs` / `_imports` SQL-shaped rows. Kills the interim `go/parser` and unblocks CGO removal on the mache side. New `ast` field on the response (present only when opted in) carries the same row shape `parse_into_conn` produces (BLAKE3-32 `node_hash` per row, caller-supplied `source_id` from `path`). Old callers see the pre-0.7.8 shape unchanged. New public helper `cli-lib::cmd_parse::parse_to_ast_json(content, language, source_id)`. MCP tool schema updated. 3 new tests. Bead `ley-line-open-851f24` follow-up (mache ask).
- **Identifier-as-VALUE refs in Go extractor** — `extract_go` in `leyline-ts::refs` now emits `ExtractedRef::Ref` for identifiers in composite-literal field values (`cobra.Command{RunE: runServe}`) and function-call arguments (`register(handler)`). Pre-fix these were captured only as defs, so mache's `dead_code` rule saw 13 factory-pattern functions as unreferenced. New `keyed_element` + `argument_list` arms; 3 new fixture tests. Collapses mache's grandfathered dead_code false-positives in the same baseline regen the pin bump requires. Bead `ley-line-open-77c13f` (mache ask).

### Changed

- **`parking_lot::{Mutex, RwLock}` replaces `std::sync::{Mutex, RwLock}` workspace-wide (PR #210)**. Internal-only — the daemon's binary API doesn't leak the lock type. Deletes 142 sites of `.expect("mutex poisoned")` noise and ~10 sites of `.unwrap_or_else(|p| p.into_inner())` recovery ceremony. `!Send` guard enforcement (the "no `.await` while holding the lock" compile-time check the daemon depends on for `rusqlite::Connection` correctness at `daemon/mod.rs:135`) is preserved — `parking_lot::MutexGuard<T>` is `!Send` when `T: !Send`, same as std. Three poison-recovery test blocks deleted because the contract they pinned is no longer expressible (parking_lot never poisons). Bead `ley-line-open-77c13f`.
- **`cargo-toml-projector` → `smell-projector` rename (PR #211)**. The old name lied about scope once the `unsafe_sites` + `unwrap_sites` projections landed. Same binary + behavior; matching name. Provenance kept in the crate description + module docs. Bead `ley-line-open-85fb1f`.

### Documentation

- **HDC + sheaf top-of-crate docs surface load-bearing vs proxy split + kill criteria (PR #209)**. `hdc/src/lib.rs` now names the +7.7% weighted-fusion lift as the load-bearing signal and points at ADR-0025's pre-registered falsification thresholds for the compositional query path; `sheaf/src/lib.rs` names Σ‖δ⁰(stalks)‖² as the real H⁰ invariant, the XOR-Merkle + BFS pre-filter as the honest proxy, and the two Claim invariants in `tests/falsifiability_gates.rs` as the kill criteria. Answers "load-bearing or résumé-driven?" from a `cargo doc` read. No API changes.

### Compat matrix

| Field | v0.7.7 | v0.7.8 | Note |
|-------|--------|--------|------|
| `binary_version` | 0.7.7 | 0.7.8 | Bump |
| `schema_version` | 0.7.7 | 0.7.8 | Parity bump (no DB schema change) |
| `wire_format_major` | 1 | 1 | Unchanged |
| `compat_min_schema_version` | 0.6.0 | 0.6.0 | Unchanged |

### Not shipped this release

- **Analysis-substrate decade in-flight** — T1.b3-followup (`ley-line-open-a0fadd`), T1.b4, T2, T3, T4, F5 all still open.
- **`ley-line-open-7826c4`** — nightly-rustc pin (`nightly-2026-07-12`) still in effect; unpin once the upstream `#[serial(<key>)]` ICE rolls out.

## [0.7.7] — 2026-07-14

**`validate` daemon op enumerates every ERROR/MISSING node with byte ranges — unblocks mache draft-mode UX.**

Patch release. Wire-additive on the `validate` op JSON response: new `errors: [{row, col, byte_start, byte_end, message}]` array beside the existing `diagnostics` first-error-only shape. Wire-compat with v0.7.6 (`wire_format_major = 1` unchanged; `compat_min_schema_version` stays at 0.6.0).

### Added

- **`validate` op returns EVERY ERROR/MISSING node** (previously first-error-only per bead `ley-line-open-fa8638`). New `errors: [...]` array in document (pre-order DFS) order with 0-based `row`/`col` + `byte_start`/`byte_end` byte range into the buffer + `message` (`"syntax error"` for ERROR nodes; `"missing <kind>"` for MISSING nodes with zero-width byte range). Legacy `diagnostics: [{line, col, message}]` shape preserved verbatim for wire-compat — callers pinning on `diagnostics[0].message == "syntax error"` still work. New public `leyline_fs::validate::collect_syntax_errors()` fn factored out for direct-library consumers. Unblocks mache write-back draft-mode UX (renders the full list into `_diagnostics/ast-errors`). MCP tool schema description updated. 3 new tests: clean-parse-empty, invalid-single-error-pins-both-shapes, enumerate-all-errors-across-multiple-rows. Bead `ley-line-open-736800` (mache-side ask `mache-36d961` A5 / `mache-37ae8b`); PR #204.

### Compat matrix

| Field | v0.7.6 | v0.7.7 | Note |
|-------|--------|--------|------|
| `binary_version` | 0.7.6 | 0.7.7 | Bump |
| `schema_version` | 0.7.6 | 0.7.7 | Parity bump (no DB schema change; op-level JSON additive) |
| `wire_format_major` | 1 | 1 | Unchanged |
| `compat_min_schema_version` | 0.6.0 | 0.6.0 | Unchanged (additive `errors` field; older clients ignore it, still read the legacy `diagnostics` shape) |

### Not shipped this release

- **Analysis-substrate decade in-flight** — T1.b3-followup (`ley-line-open-a0fadd`), T1.b4, T2, T3, T4, F5 all still open.

## [0.7.6] — 2026-07-13

**`confinementDigest` Interlace cert extension — cloister/confinement/v1 §7 identity commit.**

Patch release. Single-PR delta: adds the fourth Interlace cert extension at OID `1.3.6.1.4.1.99999.1.7`, wire-transporting a 32-byte BLAKE3-256 digest of the §6-canonical `ConfinementManifest` inside `tbs_certificate`. Cert-level, wire-additive; `wire_format_major = 1` unchanged; `compat_min_schema_version` stays at 0.6.0.

### Added

- **`confinementDigest` Interlace cert extension** — `OID 1.3.6.1.4.1.99999.1.7`, DER `OctetString` containing exactly 32 bytes (BLAKE3-256 of the §6-canonical `ConfinementManifest`). Parsed on the verifier path into `CertClaims.confinement_digest: Option<[u8; 32]>` — `None` on legacy certs, `Some` when the workload commits to a manifest. Any length ≠ 32 is a hard-reject rather than silent truncation, so a mis-encoded cert cannot pass identity-commit checks downstream. The digest lives inside the signed span, so a byte-flip attack breaks the Ed25519 signature over `tbs_certificate` (proved by a tampering test). JSON emission via `claims_to_json` uses `"cd":"<base64url-nopad>"`. 4 new integration tests in `sign/tests/confinement_digest_extension_test.rs`: roundtrip-preserves-32-bytes, absent-stays-None, present-alone-without-siblings, tampered-signature-rejects. Unblocks cloister-side §7 verification: a substrate runner enforcing a `ConfinementManifest` whose digest disagrees with this claim MUST refuse to start the bundle. Bead `ley-line-open-c79ea8`; PR #196.

### Non-goals (deferred)

- **Notme minter update** — LLO ships the verifier + test-only minter; production minting lives in notme (`cert-authority.ts`). notme still emits certs without the extension; consumers reading them will surface `confinement_digest = None`, which is the legacy path.
- **Manifest canonicalization spec** — §6 canonical form is owned by cloister; LLO only carries the resulting 32-byte digest opaquely.

### Compat matrix

| Field | v0.7.5 | v0.7.6 | Note |
|-------|--------|--------|------|
| `binary_version` | 0.7.5 | 0.7.6 | Bump |
| `schema_version` | 0.7.5 | 0.7.6 | Parity bump (no DB schema change; cert-level additive) |
| `wire_format_major` | 1 | 1 | Unchanged |
| `compat_min_schema_version` | 0.6.0 | 0.6.0 | Unchanged (extension is additive on the cert wire; older verifiers ignore unknown non-critical extensions per RFC 5280) |

### Not shipped this release

- **Analysis-substrate decade in-flight** — T1.b3-followup (`ley-line-open-a0fadd`), T1.b4, T2, T3, T4, F5 all still open.

## [0.7.5] — 2026-07-13

**Arena-owner sentinel + node_defs.canonical_kind — closes two mache-observed correctness gaps.**

Patch release bundling two independent fixes filed against mache's 2026-07-13 report of non-deterministic parse state on a shared arena AND rule-quality mismatch on the LLO projection. Wire-compatible with v0.7.4 (`wire_format_major = 1` unchanged); `compat_min_schema_version` stays at 0.6.0.

### Added

- **Arena-owner sentinel with source-root warm-start guard** — `daemon/arena_owner.rs` writes a JSON sentinel (`<arena>.owner`) at startup with `{pid, leyline_version, source_root, started_at_secs}`; new daemons check `kill(pid, 0)` for liveness and refuse when a live peer owns the arena (naming the peer PID + source_root + version in the error). Belt+suspenders with the existing `arena_lock` flock — the sentinel catches pre-0cba88 daemon holdovers that hold no flock (the actual failure mode mache observed). Warm-start now reads `_meta.source_root` and refuses when the arena's prior source disagrees with `--source`, closing the cross-repo cached-parse pollution class. New `--reset-arena` CLI flag as the explicit opt-in for reusing an arena across sources. Four F-gates + 10 pin tests. Bead `ley-line-open-c7d00f`; PR #193.

- **`node_defs.canonical_kind TEXT` column** — populated at parse time with the κ canonical kind of the definition (`function`/`method`/`type`/`constant`/`variable`/`field`/`module`/`import`/`parameter`) per `TsLanguage::canonical_kind`. Closes mache's `dead_code = 321 vs 5` parity gap: LLO's `node_defs` emits defs for every module-level named binding, and mache's rule needs to filter by symbol-scope κ kind. With this column, mache's rule adds `WHERE canonical_kind IN ('function', 'method', 'type')` — one-column indexed filter instead of a JOIN through `node_content.kind`. Partial index `idx_defs_canonical_kind` for O(log n). `RefBatch` (5 cols) split from new `DefBatch` (6 cols); `node_refs` doesn't get the column because a ref-site's raw kind isn't a symbol kind. 3 pin tests including the exact mache-shaped filter query. Bead `ley-line-open-f0a939`; PR #194.

### Non-goals (deferred)

- **Cross-machine arena isolation** — NFS flock semantics are advisory; scoping is per-machine only.
- **Windows admission** — `arena_lock.rs` stubs; sentinel falls back to "assume alive".
- **`canonical_kind` on `node_refs`** — semantically unclear (ref-site κ kind is `call_expression`, not a symbol kind). Skipped.
- **Auto-recovery from cross-source arena pollution** — v1 refuses with `--reset-arena` opt-in.
- **Backfill for legacy DBs** — additive columns; older DBs read as NULL, re-parse populates.

### Compat matrix

| Field | v0.7.4 | v0.7.5 | Note |
|-------|--------|--------|------|
| `binary_version` | 0.7.4 | 0.7.5 | Bump |
| `schema_version` | 0.7.4 | 0.7.5 | Parity bump (additive `node_defs.canonical_kind`) |
| `wire_format_major` | 1 | 1 | Unchanged |
| `compat_min_schema_version` | 0.6.0 | 0.6.0 | Unchanged (both new columns are additive) |

### Not shipped this release

- **Analysis-substrate decade in-flight** — T1.b3-followup (`ley-line-open-a0fadd`), T1.b4, T2, T3, T4, F5 all still open.
- **`ley-line-open-c79ea8`** — leyline-sign `confinementDigest` cert extension (cloister ask). Filed for a follow-up release. **→ shipped in 0.7.6.**

## [0.7.4] — 2026-07-13

**`container_node_id` on `node_refs` + `node_defs` — closes mache smell-rule parity.**

Patch release. Single-PR delta: adds an additive column materializing the enclosing κ `function`/`method` at parse time, so downstream consumers can `GROUP BY container_node_id` for per-caller aggregation without a recursive `_ast.parent_id` walk. Wire-compatible with v0.7.3 (`wire_format_major = 1` unchanged); `compat_min_schema_version` stays at 0.6.0.

### Added

- **`container_node_id TEXT` column on `node_refs` and `node_defs`** — populated at parse time with the node_id of the nearest enclosing κ `function`/`method` ancestor (per `TsLanguage::canonical_kind`), `NULL` for top-level refs/defs. Closes the mache smell-rule parity gap: mache's `fan_out_skew`, `untested_function`, `dead_code`, and `god_file` rules assume `referrer_node_id` = ID of the CONTAINING function; LLO's `node_refs.node_id` is the AST-native path to the CALL SITE. Same column name, different semantic → `GROUP BY referrer_node_id` collapsed to n=1 per group → `fan_out_skew` filter `n >= 5` killed all rows (33 findings → 0 pre-fix). Now mache's `v_refs` view can `SELECT COALESCE(container_node_id, node_id) AS referrer_node_id` and the rules recover their tree-sitter counts. Additive column via `create_container_id_columns` migration helper (same pattern as `has_node_hash_column` under ADR-0027); legacy DBs read as NULL. Bead `ley-line-open-6e798d`; PR #191.
  - **`_ast_refs_container` + `_ast_defs_container` partial indexes** for O(log n) `GROUP BY container_node_id` on populated rows.
  - **4 pin tests** (`container_node_id_test.rs`): same-function refs share container, top-level refs are NULL, `method_declaration` counts as κ container, package-level defs carry NULL.
  - **No SQL triggers** — inline emission via `fold_children`'s existing ancestor walk is O(1) per node; a trigger would need recursive `_ast.parent_id` lookup on every insert (exactly the O(depth) cost this column eliminates).

### Non-goals (deferred)

- **Qualifier surfacing** — mache noted their `COALESCE(NULLIF(qualifier, ''), token)` fallback handles empty qualifier gracefully. Follow-up would surface `qualifier` (LHS of `selector_expression`, from `BindingRecord.qualifier` T8.7) as a separate `node_refs.qualifier` column and split compound tokens (`format!("{recv}.{name}")`) into `(token, qualifier)`. Not blocking mache's rule rewrite; can layer on later.
- **Backfill for legacy DBs** — additive column; older DBs read as NULL. Re-parse populates.
- **Nested closure attribution** — `container_node_id` reflects the nearest lexical function/method ancestor, not the enclosing lambda's lexical parent.

### Compat matrix

| Field | v0.7.3 | v0.7.4 | Note |
|-------|--------|--------|------|
| `binary_version` | 0.7.3 | 0.7.4 | Bump |
| `schema_version` | 0.7.3 | 0.7.4 | Parity bump (new additive column) |
| `wire_format_major` | 1 | 1 | Unchanged |
| `compat_min_schema_version` | 0.6.0 | 0.6.0 | Unchanged (additive column; older DBs open cleanly under new binary; older binaries read new DBs but ignore the new column) |

### Not shipped this release

- **Analysis-substrate decade in-flight** — T1.b3-followup (`ley-line-open-a0fadd`), T1.b4, T2, T3, T4, F5 all still open.

## [0.7.3] — 2026-07-13

**confinement/v1 BLAKE3-256 identity digest + docs consolidation.**

Patch release. Fixes a spec correctness bug cloister filed against v0.7.2's confinement/v1 IDL, plus a full non-design MD audit. Wire-compatible with v0.7.2 (`wire_format_major = 1` unchanged); `compat_min_schema_version` stays at 0.6.0. No SQLite schema changes — `schema_version` bumps in parity with `binary_version` per project convention.

### Fixed

- **confinement/v1: BLAKE3-256 `confinementDigest` now pinned separately from SHA-256 integrity.** The v0.7.2 ship conflated two distinct digests: SHA-256 (content integrity, `VECTORS.sha256`, cross-cutting spec-tree convention) with BLAKE3-256 (identity commitment, README §7, substrate Σ hash). §6 and §8 both said the BLAKE3-256 digest was "pinned in VECTORS.sha256" — but that file holds SHA-256. Cloister filed the finding with the correct value computed via `leyline-cas-ffi`.
  - New `CONFINEMENT_DIGESTS.blake3` pin file paralleling `VECTORS.sha256`'s line shape.
  - New `verify_confinement_digest` cargo test that recomputes BLAKE3-256 via the `blake3` crate directly, asserts match on every workspace test run.
  - README Document map, §6, and §8 rewritten to distinguish integrity from identity. §8 conformance criteria split: (2) BLAKE3-256 identity match, (3) SHA-256 integrity match — both required, distinct concerns.
  - Cross-impl conformance proven: cloister's `leyline-cas-ffi` and LLO's direct `blake3` crate compute byte-identical `d9b5b7270bb6e5ec068aec92798dd76b0f71d1fe2640b3a09833b7742d51c617` for `manifest-canonical.json`. Substrate-Σ = direct-blake3 for canonical manifest bytes, as required by §7's identity-commitment claim.
  - Bead `ley-line-open-193170`; PR #189.

### Documentation

- **Non-design MD audit + consolidation.** README §Build now names all three install paths (`install` / `install:full` / `install:full+mount`) with the correct runtime-dep matrix — `libfuse-t` prereq is now scoped to `install:full+mount` only (was previously a blanket claim, which was misleading for the two non-mount paths). GETTING-STARTED.md updated to recommend `install:full` as the default. `docs/ARCHITECTURE.md` bumped from v0.5.0 status to v0.7.3, ADRs 0026-0029 added to the load-bearing table, analysis-substrate decade + `_cfg`/`_cfg_edge` contract addition surfaced, and `leyline-schema-spec` crate now listed in Layer 1. `docs/TABLE_CONTRACT.md` extended with the merkle-AST IR tables (`node_content`, `node_child`; ADR-0027), pointer store (`_ast_pointer`, `capnp_blobs`; ADR-0026), source blobs (`source_blobs`; ADR-0028), and analysis-substrate tables (`_cfg`, `_cfg_edge`; v0.7.2). `rs/README.md` extended with the four crates missing from prior versions (`leyline-schema-spec`, `leyline-cas-ffi`, `leyline-text-search`, `leyline-chat-embed`).

### Not shipped this release

- **Analysis-substrate decade in-flight** — T1.b3-followup (`ley-line-open-a0fadd`), T1.b4, T2, T3, T4, F5 all still open. Next feature-shipping release will bundle at least one of those.

## [0.7.2] — 2026-07-13

**Cloister enablement + gitignore fix + analysis-substrate decade scaffold.**

Patch release covering three coherent workstreams. All wire-compatible with v0.7.1 (wire_format_major = 1 unchanged); `compat_min_schema_version` stays at 0.6.0, so v0.6.x databases open cleanly under a v0.7.2 binary. New schema tables (`_cfg`, `_cfg_edge`) are additive with `CREATE TABLE IF NOT EXISTS`; older binaries reading a v0.7.2 database ignore the unknown tables.

### Added

- **Kernel-confinement IDL: `cloister/confinement/v1`** — vendor-neutral wire contract for the kernel-confinement manifest a substrate runner enforces at bundle-start time. Four dimensions (`fs.allow`, `network.allowHosts`, `port.bind`, `credentialSource`), each fail-closed by default. Canonical serialization + BLAKE3-256 digest committed to lane-2 workload identity. Sibling to `credential-isolation/v1`. Cloister's harness gains a wire contract for its nono `CapabilityManifest`. Bead `ley-line-open-a2f94f`; PR #185.
- **`_cfg` + `_cfg_edge` fact tables** — intra-procedural control-flow-graph schema. `node_hash`-keyed (ADR-0027 merkle-AST content address) with FK to `node_content`, PRIMARY KEY `(node_hash, block_id)`. Additive; not yet populated by `cmd_parse` (T1.b3-followup `ley-line-open-a0fadd` ships the rayon-worker wiring). Bead `ley-line-open-46d46b`; PR #182.
- **CFG builder (`leyline_ts::cfg`)** — post-order walker over function-body subtrees emitting basic blocks + edges. `emit_cfg_for_source` convenience entry point tested against the F1_cfg_reflow_stable gate. Bead `ley-line-open-46f7d1`; PR #183.
- **κ-canonical control-flow kinds** — 10-entry closed set `CFG_CANONICAL_KINDS` in `leyline_ts::languages` (branch, loop_head, loop_back, call, return, throw, try_enter, try_exit, switch, case). `TsLanguage::canonical_cfg_kind` maps raw Go + Rust grammar kinds through κ. Python + JS/TS deferred to T1.b5 gated on `ley-line-open-e76959`. Bead `ley-line-open-46aef2`; PR #181.
- **Three restored schema-spec enforcements** — cloister PR #120 removed these three test disciplines without a companion restore in LLO; this bump restores them:
  - `version_bump_on_vector_change` cargo test — every `<name>/v<n>/test-vectors/*.json` MUST carry a `"version"` field matching the containing spec-version directory.
  - `capability_mapping_coverage` cargo test — every filesystem spec-version dir MUST have a corresponding row in `_capability-mapping.md`'s §4 crosswalk.
  - `conformance:py` Taskfile target — runs the Python reference impl against the pinned credential-isolation/v1 test vectors (34 cases).
  
  Bead `ley-line-open-f47f43`; PR #186.

### Changed

- **Ingest walker honors `.gitignore`** — `cmd_parse::collect_files` and `topology_pass::collect_files` now use `ignore::WalkBuilder` (same primitive `rg` + mache use), honoring `.gitignore`, `.ignore`, `.git/info/exclude`, and global git excludes. `is_bloat_dir` skiplist layered on top via `filter_entry`. `require_git(false)` so `.gitignore` works in plain trees (test fixtures, extracted tarballs). **Behavior change**: users with `.gitignore`d `data/`, `.venv/`, model-checkpoint dirs no longer get them indexed. Downstream: mache can retire its git-archive tracked-tree workaround; rosary substrate ingest works on real repos without a bespoke gitignore layer. Bead `ley-line-open-25685d`; PR #178.

### Fixed

- **`daemon::sheaf_ablation` test flake** — two tests in the same module mutated `LEYLINE_SHEAF_ABLATION_LOG` and raced under Ubuntu-CI's test parallelism, occasionally producing 1 JSON line instead of 2. Decorated both with `#[serial(env_LEYLINE_SHEAF_ABLATION_LOG)]` — same `serial_test` pattern `leyline-sign` uses under cloister-da0f35. Verified 100/100 pass under stress-parallelism. Bead `ley-line-open-d71cf6`; PR #187.

### Documentation

- **`docs/decades/analysis-substrate.md`** — new decade doc scoping the LLO-side producer of `_cfg`/`_dfg`/`_taint` via differential-dataflow driven by the sheaf. Full existing-art survey (differential-dataflow, Datafrog, Soufflé elastic, SCCP, CFL-reachability, CodeQL rule DSL, salsa) with adopt/reject verdicts. Substrate-fit table mapping our primitives to dd's needs. 4 threads (cfg-emission → dfg-ssa → taint-fixpoint → sheaf-cascade-integration) with 20 beads across them. 5 F-gates for falsifiability (F1_cfg_reflow_stable now shipping; F4_edit_locality is the decade-level check). Scoped by theoretical-foundations-analyst (Fable). Bead `ley-line-open-c25128` also names the sub-file staging layer as a decade-level open question to resolve before T3.b3. PRs #180 and #184.

### Removed

- Nothing.

### Non-breaking API additions (Rust)

- `leyline_ts::cfg` module (`build_cfg`, `emit_cfg_for_source`, `CfgBlock`, `CfgEdge`, `CfgOutput`)
- `leyline_ts::languages::{CFG_CANONICAL_KINDS, TsLanguage::canonical_cfg_kind}`
- `leyline_ts::schema::{create_cfg_tables, create_cfg_indexes, create_cfg_schema, CFG_TABLE_DDL, CFG_EDGE_TABLE_DDL, CFG_INDEXES_DDL, CFG_DDL}`
- `leyline_schema_spec` (unchanged crate version at 0.1.0 — vendor-neutral IDL crate ships new content, not new APIs)

## [0.7.1] — 2026-07-10

**Sheaf correctness — math-friend audit fixes + 91× reframing.**

Patch release for correctness bugs surfaced by a theoretical-foundations audit of the sheaf machinery. Three real bugs shipped fixes (orientation-variant H⁰, silent-stale-serve at cascade diameter > 3, δ⁰-threshold unit error), plus rate-normalization root-cause, doc drift cleanup, id-space partition assertions, and guard-quantity corrections. All fixes come with adversarial regression tests that were verified failing pre-fix.

Wire format unchanged — patch bump. Consumers get more accurate invalidation sets and orientation-invariant H⁰ dimension without any client-side changes required.

### Breaking (internal Rust API)

- **`CellComplex::h0_dimension` now returns `Option<usize>` instead of `usize`.** `None` means the active system exceeded `MAX_DENSE_ELEMENTS` and the exact SVD was refused — previously this case returned `0`, which reads as "no globally consistent section exists" (a semantic wrong answer, not a resource condition). Also fixes a sign bug: the active-row filter is now the symmetric `|δ⁰ᵢ| ≤ EPS` (matching `detect_violations`), so `dim H⁰` is invariant under edge-endpoint orientation. Bead `ley-line-open-4e8a8f` (P2); PR #170. External Rust consumers of `leyline-sheaf::complex::CellComplex::h0_dimension` must handle the `Option` — the only known consumer is ley-line (private) which pins by SHA.

### Changed

- **δ⁰-mode cascade runs to per-edge fixed point** (was hardcoded depth-3 cap). Under-invalidation for region graphs of diameter > 3 fixed; mache's Louvain topologies with hundreds of regions now propagate correctly. Instrumented safety-valve budget (default `usize::MAX`, counter fires on truncation). Bead `ley-line-open-4eef8d` (P3); PR #172.
- **δ⁰ threshold moved to norm space** — was comparing `|δ⁰²_current − δ⁰²_baseline|` to `1e-8`, which is not the squared version of `|δ⁰| > ε` (`|a²−b²| = |a−b|·(a+b)`, scale-dependent). Now compares `|√current − √baseline| > 1e-4` — scale-uniform. Bead `ley-line-open-4f3f6e` (P4); PR #171.
- **Sheaf stalks store token-activity rates, not raw counts** — `complex_build_pass.rs::build_complex` now normalizes activity by observation count so stalks are in `[0,1]` per spec. Absolute thresholds now have a defined regime instead of degenerating to zero/nonzero tests under integer-count inputs. Bead `ley-line-open-4e30d5` (P1); PR #173.

### Fixed

- **Id-space partition asserted** — `EDGE_ID_BASE = 1_000_000` was unasserted; silent map-key collision at ≥1M unique tokens. `add_node` / `add_edge` now panic on out-of-range ids. `set_topology` (wire op) was allocating edge ids from `100` against arbitrary wire region ids — worse-than-audited case caught during fixes — unified on `EDGE_ID_BASE`. Similar `AGREEMENT_EDGE_BASE = 1_000` partition guarded in `ops.rs`. Bead `ley-line-open-4fece1` (P6); PR #175.
- **`assert_cochain_complex` silent-skip replaced with warn** — was silently `return`ing above `MAX_DENSE_ELEMENTS = 1e7`, so the δ¹∘δ⁰ = 0 axiom stopped being checked for large complexes. Now logs at warn when skipping. Bead `ley-line-open-504341` (P7a); PR #175.
- **`NEIGHBORHOOD_MAX_DEPTH` guard replaced** — hop cap doesn't bound response size on co-occurrence graphs (radius-1 balls can be O(V) because a k-mention observation creates a k-clique). Replaced with `NEIGHBORHOOD_MAX_CELLS = 1_000` bounding visited-cell count + `truncated` response field. Bead `ley-line-open-504341` (P7b); PR #175.

### Documentation

- **91× ablation reframing** — `docs/research/sheaf-ablation-study.md` clarifies that the 91× over-invalidation ratio validates the **labeling scheme** (label-prefix path in `regions_touching_files`), NOT the sheaf constants under the cascade / δ⁰ threshold path. The measurement path never invokes `on_change`, never evaluates a δ⁰ threshold. Ablation re-run post P1 (rate normalization): 91.02× ≈ 91.01× original — empirically confirms the reframing (path never reads a stalk). Bead `ley-line-open-50c21d`; PR #175.
- **`cache.rs` learned-weight doc drift corrected** — was claiming co-change-learned edge weights weight the cascade frontier; actual behavior is that weights are exported over the wire for external consumers but NOT used in cascade. Doc updated to match code. Also `learn.rs` typo: `O(α^N)` → `O((1−α)^N)`. Bead `ley-line-open-4f9553` (P5); PR #175.

## [0.7.0] — 2026-07-09

**Substrate consolidation + workspace-deps discipline + measurable moat.**

This release closes the "one canonical home for substrate crates" story: `leyline-sign`, `leyline-schema-spec`, and `leyline-cas-ffi` now live in LLO alone; cloister + signet dropped their forks + depend on LLO. The workspace-deps track (`ley-line-open-3b2f55`) landed in three phases with a mache-native drift gate preventing regression. ADR-0028 shipped source_blobs Phase 1 with F-git compat proof independently verified. The sheaf loop got a granularity-dispatcher router (advisory during the ADR-0026 Phase 2 measurement window). Def/ref extraction gained Python, JavaScript, TypeScript symbol production + qualified method tokens + populated `nodes.source_file`.

### Breaking

- `daemon.sheaf.invalidate` payload key rename: `region_ids` → `invalidated`. Consumers that parsed `region_ids` need to update. Mache PR #500 shipped compat by parsing both; other consumers should migrate. Bead `ley-line-open-1104f2` (re-filed as `2191e1`); PR #147.
- `compat_min_schema_version` bumped from `0.4.1` → `0.6.0`. Clients below v0.6.0 don't know the new tables or the unified topic. Semver-honest floor for the wire changes since v0.6.0.

### Added

- **`daemon.sheaf.invalidate` fine-grained region diff** (default when `ComplexBuildPass` has installed a `region_id → token label` map; production path). Payload `scope: "changed-only"` — `region_ids`/`invalidated` contains only regions whose labels match `changed_files` or start with `<file>:sym:`. Coarse-v1 (`scope: "all-known"`) fallback preserved for pre-topology / consumer-pushed cases. Bead `ley-line-open-e40566`; PR #146.

- **ADR-0028 Phase 1 source_blobs dual-store** — `source_blobs(blob_hash BLAKE3, blob_bytes BLOB)` + `_source.content_hash` REFERENCES FK. Additive; existing `_source.source` behavior unchanged. 5 F-gates (F1s round-trip integrity, F4s cross-generation dedup, F5s cross-file dedup, F-rename, **F-git compat proof** — LLO's BLAKE3 of source bytes matches BLAKE3 of `git cat-file blob <sha>`) + 3 adversarial cases (transaction atomicity, large blob, malformed bytes). Bead `ley-line-open-9e4416`; PR #153. F-git independently verified by adversarial agent across 8 edge cases including the wire-format-prefix check that would silently break unified-CAS composition. Bead `ley-line-open-4b19f2`; PR #156.

- **ADR-0029 CAS-backed workspace design doc** — replaces `git worktree add` as the agent-dispatch primitive with a CAS-backed manifest mount. Third leg of the unified-CAS composition (LLO substrate + rosary + cloister). 5 falsifiability gates (F1w startup, F2w storage, F3w isolation, F4w sub-file, F5w commit fidelity). Design-only; implementation phased. Bead `ley-line-open-4b19f2`; PR #154.

- **ADR-0029 F-test measurement harness** — 5 F-tests capturing worktree-flow baselines for future mount-flow comparison. Bead `ley-line-open-5f9829`; PR #163.

- **Workspace-deps discipline in three phases**:
  - Phase 1 (`ley-line-open-3b2f55`, PR #157): `[workspace.dependencies]` block declared with 19 unified entries.
  - Phase 2 (PR #158): 18 crate manifests migrated to `dep = { workspace = true }`.
  - Phase 3 (PR #161): mache-native drift gate. `rs/tools/cargo-toml-projector` walks `rs/**/Cargo.toml`, projects into SQLite (`workspace_deps` + `crate_deps`), and `smell-rules/workspace_deps_drift.json` fires when a crate declares a literal version for a dep already in `[workspace.dependencies]`. Findings diffed against `docs/smell-baseline.json`. Wired into `task ci` + dedicated `find_smells` GitHub workflow (path-filtered).

- **Substrate consolidation from cloister**:
  - `leyline-sign` — cloister's `rs/crates/sign/` fork absorbed as `host` feature + `leyline-sign-helper` bin (ADR-0019). Cloister depends on LLO's canonical crate via git dep. Bead `ley-line-open-7226e3`; PR #160. Cloister-side deletion: cloister PR #119.
  - `leyline-schema-spec` — new crate at `rs/ll-core/schema-spec/` at 0.1.0. cloister's `cloister-spec/` (48 files) moved byte-identically; `verify_vectors_sha256` unit test enforces SHA-256 digest pins. Bead `ley-line-open-729a7e`; PR #159. Cloister-side deletion: cloister PR #120.

- **Substrate consolidation from signet**: signet's stale `rs/crates/sign/` fork retired entirely (whole `rs/` tree deleted); signet is now pure-Go with references pointing at LLO for any future Rust needs. Signet PR #133.

- **`ed25519-dalek` 2 → 3 bump** in leyline-sign. `SigningKey::from_bytes(seed)` replaces `SigningKey::generate(&mut rng)` — decouples `sign` from `rand_core` version drift. All 24 existing signature/verify tests pass unchanged (wire format preserved — RFC 8032 fixed-seed gate). Bead `ley-line-open-474c0a`; PR #155.

- **Def/ref extraction fidelity** — Python, JavaScript, TypeScript now produce non-empty `node_defs` / `node_refs` rows (previously silent-empty despite parsing succeeding). Method tokens emit both qualified (`Type::method`, `Class.method`) and bare (`method`) forms. Rust trait default methods qualified via `trait_item` walker. JS/TS variable bindings to arrow_function / function_expression extract as defs. `nodes.source_file` populated for every AST-derived row. 9 adversarial fidelity tests; all verified failing pre-fix. Bead `ley-line-open-caf423`; PR #165.

- **Sheaf granularity dispatcher router** — pure `route_query(&SheafState, &[u32]) -> GranularityRecommendation` that recommends per-node vs per-file storage based on δ⁰ distribution. Advisory-only during the measurement window; wired via `LEYLINE_PROFILE=1` logging + `ROUTED_PER_NODE`/`ROUTED_PER_FILE` atomics. Consumer wiring waits for ADR-0026 Phase 2 dual-read. Bead `ley-line-open-5b58ff`; PR #162.

- **ADR-0026 Phase 2.0 F2 read-side measurement infrastructure** — `LEYLINE_PROFILE=1` timing wrappers on `op_query` + downstream helpers + criterion bench + baseline JSON. Bead `ley-line-open-335d34`; PR #152.

- **WAL 15b connection pool** — `DaemonContext::live_db` now uses an r2d2 reader pool (default N=`min(10, available_parallelism())`) + dedicated `Mutex<Connection>` writer. 54× throughput improvement, p99=306µs (matches empirical bench target 290-375µs). Caught 2 pre-existing op-misclassification bugs (`op_query`, `op_agreement` were writes disguised as reads — reader pragma's `query_only=ON` fail-loud found them). Bead `ley-line-open-f0239d`; PR #148.

- **WAL 15a file-backed live_db + WAL pragma** — daemon's live db is file-backed at `<ctrl>.live.db` with `journal_mode=WAL`, `synchronous=NORMAL`, `wal_autocheckpoint=1000`. `snapshot_to_arena` composition with WAL verified. Bead `ley-line-open-98fb67`; PR #143.

- **WAL adversarial coverage**: corruption recovery (PR #144), bloat/crash recovery (PR #149), ENOSPC subprocess-isolated fsize quota (PR #150). All three prove daemon fails loud OR recovers cleanly; no silent torn state.

- **ADR-0026 Phase 1 pointer store** — dual-write to `capnp_blobs` (per-file blob) + `_ast_pointer` alongside row-projected `_ast`. F1 round-trip integrity test (~200+ rows byte-identical). Bead `ley-line-open-3e87ad`; PR #145.

- **Sheaf audit gaps 1–4 fully resolved** — watcher enrichment wiring (PR #138), CellComplex persistence (PR #139), coarse-v1 invalidate emit (PR #140), extension seam design docstrings (PR #141), E2E composition test (PR #142). Sheaf loop proven end-to-end + measurably fast.

- **Unified sheaf-invalidate emit** — single `SheafState::emit_invalidate` helper serves both consumer-driven (`op_sheaf_invalidate`) and watcher-driven paths under one canonical topic `daemon.sheaf.invalidate` with one payload contract. Payload drift impossible by construction. Bead `ley-line-open-1104f2` (re-filed as `2191e1`); PR #147.

- **`license = "AGPL-3.0-or-later"`** field added to 12 crate manifests missing the declaration (matches repo LICENSE). Bead `ley-line-open-b04021`; PR #164.

### Changed

- `daemon.sheaf.invalidate` payload from the watcher path is now fine-grained by default (see Added / Breaking above).

### Deprecated

- `region_ids` payload key on `daemon.sheaf.invalidate` — parsers should read `invalidated` going forward. Removed in this release; consumers on <0.7.0 should upgrade.

## [0.6.0] — 2026-07-08

Tagged (`v0.6.0` git tag exists) but never separately documented in CHANGELOG. The 0.7.0 section above supersedes it — 0.7.0 includes all substrate work from 0.6.0 forward.

## [0.5.9] — 2026-07-07

Patch bump. Real monorepo bug: LLO's parse path panicked at `capnp-0.25.x/src/message.rs:565` when a single `AstNode` / `SourceFile` / `Head` / `BindingRecord` canonical form exceeded the default 8 KiB first-segment budget.

### The failure mode

`capnp::message::Builder::set_root_canonical` requires the output builder to be single-segment (asserted at message.rs:565). The default `HeapAllocator` uses `SUGGESTED_FIRST_SEGMENT_WORDS = 1024` (8 KiB). Source messages > 8 KiB force multi-segment allocation and the assertion panics.

Trigger: **generated Go files in monorepos** — `*.pb.go` protobuf stubs, gRPC generated code, wire/mockgen output. LLO's node_id scheme is path-shaped (`pkg/foo.pb.go/function_declaration/block/statement_list/...`) so a 100-deep nested composite literal produces node_id strings >7 KiB, pushing the AstNode canonical form past 8 KiB. `--lang go` filter works correctly; the panic is downstream at per-record serialization.

### Added

- `leyline_schema_capnp::canonical::write_canonical_message<T, W>` — two-pass canonical serialization helper. Measures the source builder's word count and pre-sizes the canonical builder's first segment via `HeapAllocator::first_segment_words(1.5 × source_words + 16)`. `set_root_canonical`'s single-segment assertion now holds for records of any realistic size.
- 3 test pins: 64 KiB regression test (would panic pre-fix), small-message no-regression check, slack-formula pin.

### Changed

- `cmd_parse.rs` Head / SourceFile / AstNode canonical writes now go through the shared helper.
- `lsp/project.rs` BindingRecord canonical write similarly updated.

### Notes

- Two layers stay cleanly separated: CDC chunking (downstream, arena bytes) is unaffected; this fix is upstream at the per-record serialization boundary.
- Follow-up work deferred (own bead cluster): `--include-generated` opt-in policy + max-AST-depth truncation for `_pb.go`/`_gen.go` files. Generated code produces most of the extreme depths + adds little semantic value per node.

## [0.5.8] — 2026-07-07

Version bump. v0.5.7's tag was cut before the keepalive + doctor work landed; this bump republishes the same feature set under a fresh tag so consumers pin to `v0.5.8` and get the working code. Same content as the v0.5.7 changelog entry below (kept for the version-pin trail); no new work in v0.5.8 beyond re-tagging.

## [0.5.7] — 2026-06-26

Two ops-quality fixes surfaced from real-world use post-v0.5.6:

### Bug: mache's Subscribe treated idle connections as dead

Mache's Subscribe goroutine sets a 60s read deadline on the UDS connection to detect a SIGKILLed daemon (`mache/internal/leyline/socket.go:730`). An idle daemon that never emits real events was tripping that deadline and mache logged `"subscribe: read deadline exceeded, treating connection as dead"` — false-positive; the daemon was alive, just quiet.

Fix: **30s keepalive heartbeat** pushed by the daemon's per-connection event-relay task. Emit shape `{"type":"keepalive","ts":<ms>}` — mache filters by `type == "keepalive"` in `runSubscribeLoop` post-v0.5.7. 30s gives 2× headroom against the 60s deadline. Zero cost when real events are flowing (the `tokio::select!` prefers the event branch).

### New: `leyline doctor` command

LLO skips gracefully at runtime when a language server isn't on PATH (v0.5.2+ surfaces the reason via `EnrichmentStats.skipped`), but that's a runtime-only signal — operators + install scripts (mache, cloister) discover the gap only after a query returns empty. `leyline doctor` reports the pre-flight state.

```
$ leyline doctor
Bundled LSP servers (found):
  ✅ rust-analyzer          /Users/j/.cargo/bin/rust-analyzer  (rust)
  ✅ gopls                  /opt/homebrew/bin/gopls            (go)

Bundled LSP servers (missing — tree-sitter-only fallback):
  ❌ pyright-langserver     not on PATH                        (python)
     → npm install -g pyright
```

- `leyline doctor --json` — machine-readable output for install scripts (cloister etc.)
- `leyline doctor --allow-missing` — exit 0 even with gaps (for CI / cloister install scripts that want to WARN)
- Exit code 1 if any bundled server is missing (unless `--allow-missing`)
- Feature-gated behind `lsp` (same feature as the pass itself; default-on)

### Added

- `SUBSCRIBE_KEEPALIVE_INTERVAL = 30s` in `rs/ll-open/cli-lib/src/daemon/socket.rs`. Documented against the concrete mache read-deadline site.
- Per-connection event-relay task now uses `tokio::select!` to emit keepalive events on interval when no real event is pending.
- New `cmd_doctor` module + `Commands::Doctor { json, allow_missing }` subcommand.
- `install_hint_for(server_cmd)` — install commands per bundled server (`rustup component add rust-analyzer`, `go install golang.org/x/tools/gopls@latest`, `npm install -g pyright`, etc.). Test pin defends against a new bundled language being added without a corresponding hint.

### Consumer note

Post-v0.5.7 daemons emit keepalive events on subscribed connections. Consumers (mache, any future subscriber) should filter by `type == "keepalive"` before forwarding to their own subscribers. Mache's follow-up PR bumps the pin + adds the filter; keepalive events without the filter would surface as spurious `{"type":"keepalive"}` map entries in downstream event channels.

## [0.5.6] — 2026-06-26

Patch bump. Closes the gopls cold-start gap mache surfaced after v0.5.5: rust-analyzer worked end-to-end at ~8s with the active-probe path, but **gopls hung the full 50s per-file budget returning 0 hovers and got skipped**. Diagnosed as workspace-init mis-configuration rather than an indexer race: gopls prefers `workspaceFolders` over `rootUri` for Go module detection, and needs `build.expandWorkspaceToModule: true` to analyze the whole module from a subdirectory-rooted workspace.

### Added

- **`workspaceFolders` in initialize handshake** (`rs/ll-open/lsp/src/client.rs`). LSP servers in general prefer this over the deprecated single-folder `rootUri`; gopls treats it as load-bearing for module discovery. Sent alongside `rootUri` so older servers that only consume `rootUri` aren't broken.
- **`workspace.workspaceFolders: true` + `workspace.configuration: true` capabilities** declared in initialize so the server knows we'll handle workspace-change notifications. gopls in particular checks these.
- **`LspClient::start_with_options(cmd, args, root_uri, init_options)`** — new entry point that accepts optional per-server `initializationOptions`. `LspClient::start` is now a wrapper that passes `None`, preserving the existing call shape for callers that don't need per-server tuning.
- **`initialization_options_for_language(lang)`** in `lsp_pass.rs` — per-language init-options table. gopls gets `{build: {expandWorkspaceToModule: true}, ui.completion.usePlaceholders: false, analyses: {}}`. rust-analyzer + other servers return `None` (no tuning needed; workspace-folders alone is enough).
- **3 new test pins** in `lsp_pass::tests`:
  - `gopls_init_options_includes_expand_workspace` — defends against a refactor that drops the load-bearing option
  - `rust_python_no_init_options` — pin the "no tuning needed" expectation for servers that work with just `workspaceFolders`

### Wire effect

gopls's initialize response is unchanged from the client's perspective (same `result` shape), but server-side behavior is now:
- Workspace expansion via `build.expandWorkspaceToModule` → whole module loaded, not just the immediate folder
- `workspaceFolders` array → gopls treats the root as a proper workspace folder for package indexing
- Subsequent `documentSymbol` and `hover` requests resolve against the loaded module, not the empty workspace

### Notes

- v0.5.5's active-probe loop + readiness wait remain unchanged. They're orthogonal — the probe verifies cache-warmness, the workspaceFolders fix ensures there's actually a cache to warm. gopls would never have populated the cache pre-v0.5.6 even with infinite probe retries.
- `LspClient::start` is kept as a thin wrapper for backward compat. All in-tree callers go through `start_with_options` post-v0.5.6; external consumers (if any) keep working unchanged.

## [0.5.5] — 2026-06-26

Patch bump. Fixes two cold-start issues caught after v0.5.4 shipped:

### Bug 1: per-file timeout silently killed the readiness wait

v0.5.4 introduced `await_ready` with rust-analyzer's budget at 30s, but the existing `PASS_FILE_TIMEOUT = 5s` static ceiling wrapped the entire per-file flow. The outer timeout always tripped first; rust-analyzer hover/def/refs never had a chance to answer even after my v0.5.4 fix. This was a latent bug shipped in v0.5.4 — `task ci` passed because no test exercised the rust-analyzer cold-start path end-to-end.

Fix: replace the static constant with `pass_file_timeout_for_language(lang)` — sum of readiness wait + probe budget + per-symbol loop. rust-analyzer's per-file ceiling is now 95s (60 + 5 + 30); gopls 50s; smaller for other languages.

### Bug 2: `quiescent: true` can lie

rust-analyzer's `experimental/serverStatus quiescent: true` notification means "initial analysis cycle finished" — NOT "hover at arbitrary positions returns content." The on-demand query cache for a specific file may still be cold even after quiescence. The symptom on cold-start was the same `25 symbols, 0 hovers/defs/refs` the readiness-wait fix was supposed to solve.

Fix: active-probe verification. After `await_ready` returns true, issue a real hover request at the first DocumentSymbol's selection range; if the response is `Some(content)` the server actually IS ready for semantic queries on this file. If `None`, back off 1s and retry up to 5 times (5s max additional wait). On exhaustion, log + proceed (degrades to v0.5.4 behavior — symbol-loop runs regardless, individual hovers may return empty).

### Added

- `verify_ready_via_probe` (`rs/ll-open/cli-lib/src/daemon/lsp_pass.rs`) — issues a real hover at a known position, retries with 1s back-off up to 5 times. Adds 0-5s on cold-start, costs nothing on warm-pool reuse.
- `pass_file_timeout_for_language(lang)` — replaces the static `PASS_FILE_TIMEOUT` constant. Dynamic sum of readiness + probe + per-symbol budgets.
- `PROBE_MAX_ATTEMPTS = 5`, `PROBE_BACKOFF = 1s`, `PER_SYMBOL_LOOP_BUDGET = 30s` constants. Test pins prevent silent drift.

### Changed

- `ready_timeout_for_language("rust")` bumped 30s → 60s. Empirical from 50-crate cold cargo workspaces on warm-disk Mac. Bump higher only after real-world pressure surfaces — the probe loop is the real safety net.
- Other languages bumped proportionally (gopls 10→15, java 20→30, etc.) to give cold-starts more headroom.

### Removed

- `PASS_FILE_TIMEOUT` static constant. The per-language `pass_file_timeout_for_language` replaces it.

## [0.5.4] — 2026-06-26

Patch bump. Fixes the **rust-analyzer readiness race** that v0.5.3 surfaced via the `skipped: []` reporting — mache observed `lsp: lib.rs — 25 symbols, 0 defs, 0 hovers, 0 refs` and the pass finished in 639ms. That 639ms is the tell: `documentSymbol` is syntactic and returns immediately, but hover/definition/references need the cargo project model loaded. The pre-fix pass fired all three before rust-analyzer finished indexing.

Holistic redesign rather than per-symbol retry: declare the LSP capabilities that opt-in to indexing-progress notifications, parse them as they arrive, and gate the semantic-query loop on a per-language readiness wait.

### Added

- **`window.workDoneProgress: true`** capability declared in `LspClient::start` (`rs/ll-open/lsp/src/client.rs:110-112`). Without this opt-in rust-analyzer (and most servers) don't emit the `$/progress` begin/report/end lifecycle that signals indexing completion.
- **`experimental.serverStatusNotification: true`** capability declared in the same init handshake. rust-analyzer's `experimental/serverStatus` notification signals `quiescent: true` when the server has finished its current analysis sweep — strictly cheaper to consume than parsing `$/progress` titles.
- **`LspClient::await_ready(timeout)`** (`rs/ll-open/lsp/src/client.rs`). Polls the new `server_ready` flag (flipped by either `experimental/serverStatus quiescent: true` or `$/progress` end for an indexing-titled token). Returns `true` on ready signal, `false` on timeout. Callers continue on either — timeout falls back to "issue queries anyway, accept the empty results if the server didn't finish."
- **`is_readiness_token`** helper — recognizes `$/progress` titles whose case-insensitive match contains `indexing`, `loading`, `workspace`, or `ready`. Covers rust-analyzer (`"rust-analyzer/Indexing"`), gopls (`"Setting up workspace"`), pyright (`"Pyright: Indexing"`), and generic fallbacks.
- **`ready_timeout_for_language`** (`rs/ll-open/cli-lib/src/daemon/lsp_pass.rs`) — per-language readiness timeout. rust-analyzer: 30s (cold cargo workspace can take 10-30s); gopls: 10s; pyright/clangd: 8-10s; zls: 5s; fallback: 5s. Returns `Duration::ZERO` to skip the wait entirely for servers without indexing signals (none today; reserved for future bundled servers).
- **`LspEnrichmentPass` readiness gate** — after `documentSymbol` succeeds, the pass now calls `client.await_ready(ready_timeout_for_language(lang))` BEFORE the hover/def/refs loop. Logs a warning when the wait times out so the operator knows the server didn't quiesce in the budget. Bead `ley-line-open-661727`.
- **`handle_notification` covers `$/progress` and `experimental/serverStatus`** in addition to the prior `textDocument/publishDiagnostics` (`rs/ll-open/lsp/src/client.rs`). 6 new unit tests pin: known-title recognition, non-title rejection, `await_ready` returns true on `quiescent: true`, returns true on `$/progress` end-for-indexing, returns false on timeout-without-signals, returns false on `quiescent: false`.

### Behavior change

Cold rust-analyzer enrichment now waits for the indexer to quiesce before issuing hover/def/refs queries. The single-file enrichment-pass latency budget grows from ~600ms (immediate queries against un-indexed server, all empty) to whatever the indexer needs (typically 5-30s on cold cargo workspaces). The trade is correctness — semantic queries actually return real data instead of zero rows. Subsequent enrichments on the same daemon instance reuse the pooled `LspClient` per language and skip the cold-start wait.

### Notes

- The 30s rust-analyzer ceiling is empirical; bump if real-world cargo workspaces routinely exceed it. The pass logs a warning + continues on timeout, so an over-tight ceiling degrades to v0.5.3 behavior rather than blocking.
- No wire-format change. `EnrichmentStats.skipped` (v0.5.3) is still the surface for any per-language enrich skip; v0.5.4 just makes those skip reasons rarer on rust-analyzer because the pass now actually waits for the indexer.

## [0.5.3] — 2026-06-25

Patch bump. Completes the bead `661727` skip-reason surfacing PR (#117 in v0.5.2): the field was populated on the Rust struct + JSON round-trip tested, but **the capnp wire serialization at `op_enrich` dropped it** — Go consumers (mache) read the daemon response via the capnp-Go bindings and never saw the field. Composes with `[[feedback_never_partial_close]]` — discovered while wiring mache's consumer code; fixing upstream rather than working around.

### Added

- **`EnrichmentStats.skipped` to capnp schema** (`rs/ll-core/public-schema/capnp/daemon.capnp` line 51): `skipped @4 :List(Text) $Json.name("skipped");`. Additive ordinal per ADR-0014; backward compatible.
- **`op_enrich` capnp builder populates `skipped`** (`rs/ll-open/cli-lib/src/daemon/ops.rs`). The Rust→capnp marshal loop now copies each pass's `Vec<String>` into the wire response.
- **Regenerated Go bindings** (`clients/go/leyline-schema/daemon/daemon.capnp.go`): `EnrichmentStats.Skipped()`, `HasSkipped()`, `SetSkipped()`, `NewSkipped(n int32)` accessors generated by `capnp compile -ogo` per `clients/go/leyline-schema/regen.sh`.

### Notes

- v0.5.2's `skipped` field was reachable only via the daemon's JSON UDS path (the `serde::Serialize` derive worked end-to-end). The typed-capnp `op_enrich` response dropped it. v0.5.3 fixes the capnp boundary so the field is present in every wire shape.

## [0.5.2] — 2026-06-25

Patch bump. Absorbs three cloister-side primitives into LLO so cloister can de-vendor its `leyline-sign` fork (boundary principle from bead `5e05e6`), surfaces enrichment-pass skip reasons in the daemon's JSON response so consumers can debug what was skipped and why (unblocks mache-303036), and tightens docs + daemon error strings to reflect post-v0.5.0 substrate reality.

### Added

- **`leyline_sign::cert_chain`** (#115, bead `4a9e5a`). Ed25519 cert-chain verifier + claims parsing for ephemeral Signet certs. Supports the Interlace custom-OID arc (`1.3.6.1.4.1.99999.1.{4,5,6}`) for epoch / peer_fp / scope extensions; missing extensions return `None` rather than error. Generic over input cert bytes — works for any Signet-aware CA. Ported from cloister's vendored fork.
- **`leyline_sign::ffi::lsign_alloc` + `lsign_free`** (#115, bead `4ad9da`). wasm32 linear-memory exports for byte-buffer marshalling. Same calling convention as native cdylib (cbindgen); pointers become 32-bit indices into wasm linear memory for workerd / browsers / WASI hosts.
- **`EnrichmentStats.skipped: Vec<String>`** (#117, bead `661727`). Per-language / per-file skip reasons surfaced in the daemon's JSON enrich response. `LspEnrichmentPass` populates four cases that were previously stderr-only: no bundled server for language, server not on PATH, per-language enrich failure, scope-matched-nothing. Field is `#[serde(skip_serializing_if = "Vec::is_empty")]` so the wire shape stays empty when nothing was skipped (backward-compat).

### Changed

- **`leyline_sign::cms::sign_data` omits `signingTime`** (#116, bead-tracked at PR description). RFC 5652 §5.3 lists signingTime as useful-but-unauthenticated, so omission is spec-legal. Previous behavior emitted a hardcoded `250101000000Z` (literal 2025-01-01) — a "fixed time for deterministic output in tests; real usage could use current time" hack that signed a lie. Removing the hack unblocks wasm32 (no per-host time source contract) and matches cloister's vendored fork. Temporal binding moves to `cert.not_before` / `not_after` (signed by the master at mint time) and application-layer attestation rows' server-timestamped `created_at`.
- **`cmd_daemon` off-loopback bind error** (#114, bead `b8c6f2`). Error string now branches on `mcp_no_auth` and reflects ADR-0022 token-gate reality: default mode says "even with the token gate active, off-loopback bind makes the daemon discoverable to every interface"; `--mcp-no-auth` says "with `--mcp-no-auth` the listener is unauthenticated — off-loopback bind is immediately exploitable." Previous string contradicted the code comment 18 lines above ("The MCP wire has no auth" — stale post-ADR-0022).
- **`GETTING-STARTED.md` runtime-deps clarified** (#113, bead `dc6fbf`). macOS default mount is NFS (uses kernel's native NFS client, needs no extra deps); `brew install fuse-t` is OPTIONAL ("only if you want `--backend fuse` on macOS instead of NFS"). Surfaced when verifying `default_backend()` returns NFS on macOS / FUSE on Linux per `cli-lib/src/cmd_serve.rs:17-23`.

### Removed

- **`leyline_sign::cms::encode_utc_time_now`** (#116). Hardcoded-time helper for the now-removed `signingTime` attribute. Re-introduce only with a per-host time-source contract (`js_sys::Date` in V8, `wasi:clocks` in WASI, `SystemTime::now()` native).

### Wire-format break

- CMS signatures produced by `leyline_sign::cms::sign_data` no longer carry the `signingTime` signed attribute. Verifiers that hard-required it will reject these signatures. RFC 5652 §5.3 spec-compliant verifiers treat it as optional and continue to verify. Cloister already emits this shape; signet and mache don't consume LLO's CMS signer directly. Pre-1.0 LLO per `[[feedback_remove_not_deprecate]]` — version is the signal.

### Bead audit (this cycle)

7 LLO beads closed-with-evidence in addition to the work above (`caf9bf`, `d584f1`, `bbb231`, `bc8256`, `5f7100`, `bb0316`, `6263b9`, `9d70b3`, `b93871`, `61d546`, `2f0289`, `4bb8a0`, `b07a79`). Documented via per-bead comments; the LLO open-bead queue is meaningfully smaller post-cycle.

## [0.5.1] — 2026-06-25

Patch bump. Adds protobuf (`.proto`) tree-sitter language support so the LLO daemon parses `.proto` files into the standard `_ast` / `_source` / `nodes` tables. Downstream consumers (mache, anyone querying the projected SQLite) can now register smell rules + run structural queries over proto sources instead of falling back to regex/shell. Plus the documentation + ADR backlog that built up post-v0.5.0.

### Added

- **Protobuf tree-sitter language** (#106). New `proto` feature on `leyline-ts`; `TsLanguage::Proto` variant with `proto` / `protobuf` aliases; canonical extension `.proto`. `tree-sitter-proto = "0.4"` (coder3101/tree-sitter-proto, proto2 + proto3, MIT). `leyline-cli-lib`'s feature list forces `proto` so the daemon registers it out of the box. End-to-end smoke verified against the Sigstore Fulcio `.proto` corpus (20 protos → `_source.language='proto'` + real proto `_ast` node kinds `service` / `rpc` / `message` / etc.).
- **`docs/ARCHITECTURE.md`** (#105). Canonical three-layer overview (infrastructure / projection engine / consumer surface) + Σ snapshot-loop runtime model + cross-runtime consumer pattern + load-bearing ADR table.
- **4 missing crate READMEs** (#105): `cas-ffi`, `chat-embed`, `sheaf`, `text-search`. Filled coverage gap surfaced by the workspace audit.
- **`task readme:version-check`** (#102). CI gate that catches README OCI-tag drift against `rs/ll-open/cli/Cargo.toml`. Wired into `task ci`.
- **ADR-0023 — Agent-first language facts** (#103). Proposes analyzer-as-library ingestion (Go via `go/packages`, Terraform via `hcl/v2`, Rust via `ra_ap_ide`, TypeScript via Compiler API) layered over the existing tree-sitter floor.
- **ADR-0024 — HDC substrate-identity rewrite** (#103). Retrospective for v0.5.0 — documents the four-piece rewrite + Phase 0B-real empirical numbers (score-fusion α=0.20 → +7.3%; kernel-RBF α=0.40 → +7.7% vs vec-alone).
- **ADR-0025 — HDC compositional-vs-distance use modes** (#104). Pre-registers the next research arc: dual-channel encoder (Phase α), archetype codebook (β), sequence-via-permute (γ), compositional query MCP (δ), then Phase ε decision pre-committed to keep / de-feature / remove against the empirical record.
- **Phase 0B-real validation test** (#103). `rs/ll-open/cli-lib/tests/phase_0b_real_ground_truth.rs`. Asserts the substrate value-prop gate: best fusion-sweep recall@10 clears vec-alone by ≥ 0.02. Currently green at +7.7%.

### Changed

- **README HDC blurb + OCI image tags** (#102, #105). Updated to v0.5.0/v0.5.1 + accurate v0.5.0 HDC description (bundle composition + seeded leaves + popcount-Hamming + ADR cross-links).
- **`rs/ll-open/hdc/README.md`** (#105). Full rewrite — old version described pre-v0.5.0 multi-layer codebook architecture; now covers v0.5.0 substrate identity + Phase 0B-real numbers + ADR-0025 forward-link + cost-vs-vec comparison.

### No wire breakage

The proto language addition is purely additive. Existing consumers querying `_ast` / `_source` / `nodes` see new rows where `language='proto'` and node_kinds from the tree-sitter-proto grammar; nothing about existing language ingestion changed. No schema migration needed; HDC encoding is byte-identical (the proto grammar is parse-only — HDC has no proto canonical map yet, so proto nodes flow into HDC as generic AST shapes without language-specific canonicalization. That can land as a separate follow-up if proto-aware HDC search becomes a need).

## [0.5.0] — 2026-06-24

Minor bump: HDC encoder underwent a full substrate-identity rewrite
across four interdependent pieces, and the agent-first semantic
surface (ADR-0016 + ADR-0020) decomposition shipped end-to-end. **All
persisted `_hdc` rows from prior versions are invalid** — encoder
output changed; re-encode on first run. **Wire shape for
`hdc_search` / `hdc_density` changed** — results carry `{score,
matched_stmts, min_distance}` per row plus top-level
`total_query_stmts`, replacing the old `{distance}` shape.

### Substrate-identity rewrite — HDC at function granularity is now graded

Headline: PRs #94 + #98 + #99 + #100 (beads `ley-line-open-7b5086`
and `ley-line-open-98ac42`). Phase 1 retrieval went from "binary
equality oracle, near-similar pairs saturate at D/2" to graded
structural+lexical similarity at function granularity.

Four pieces, all interdependent:

- **Bundle composition** (#98) — replaces XOR-bind composition with
  majority-bundle. XOR-bind was similarity-perfect-transmitting;
  bundle dampens per-level PRG randomness so structural edit distance
  shows up as Hamming distance.
- **Drop `content_role`** (#98) — second fresh-PRG draw per node;
  hurt the same way fingerprint-keyed `base_vector` switching did.
  Retired together with the unbind algebra.
- **fp-quantize `base_vector`** (#99) — drops `child_count +
  sorted_child_discs` from the signature bytes; 35 distinct base
  vectors total. Child-kind info enters via the bundle composition
  over children. `ModuleCodebook` keeps child-kind bytes inline
  because module-level encoding doesn't recurse into bodies.
- **Seeded leaves** (#100) — token-bearing leaves
  (identifiers/literals/primitive types) carry their byte text in
  `EncoderNode::leaf_content`. Encoder produces char-trigram bundle
  HVs at those leaves. `Ref("getName")` measurably closer to
  `Ref("getEmail")` than to `Ref("xyzqqq")`.

Substrate trade-off documented in `phase_1_hdc_retrieval.rs`: the new
encoder blends structural + lexical similarity. Two functions with
shared identifiers can rank closer than two with shared structure but
disjoint identifiers. Real-world blend correctness is the open
Phase 0B question (recall@K vs hand-built ground truth).

#### Retired with the rewrite

- `query::unbind_child_at_position` — no exact-recovery unbind under
  majority bundle without an explicit cleanup-memory codebook.
- `query::explain_cluster_centroid` — depended on unbind algebra.
- Math-friend's Merkle-reversibility property from PR #94 — bundle
  isn't invertible.

#### Math gates re-shaped, not relaxed

`gate_discriminability_near_clones_collapse`: threshold
`median/4 → median × 0.7`. The property is now "near-clones cluster
measurably below random pairs," not "near-clones collapse to identical
HV." Substrate-identity shift, not moved goalpost — the old threshold
was correct for kind-only encoding, not for token-aware encoding.

`validation_gate_full_stack_on_real_go`: identifier-renamed Type-2
clones cluster at d ~885 instead of collapsing to identical HVs. Test
checks the cluster property (d < 2000) rather than exact identity.

### Falsifiability infrastructure — Phase 0 / 0B / 0C / 1 / 1C

Five characterization tests under `rs/ll-open/cli-lib/tests/`, all
`#[ignore]`-gated. Reproduce per each test's docstring.

- **Phase 0** (#91) — synthetic HDC popcount vs vec cosine sim
  throughput. HDC popcount **9.16× faster per pair than naive vec
  cosine** in release at N=10,000 (Apple Silicon).
- **Phase 0B** (#92, re-measured post-rewrite) — Jaccard@K agreement
  on real corpus. **Mean Jaccard@9 went from 0.037 (≈ random under
  old XOR-bind encoder) → 0.234 (partial overlap under the new
  substrate).** The substrate-identity rewrite turned HDC from
  "binary equality oracle that happened to be orthogonal-to-vec
  because both were measuring different unrelated things" to "graded
  similarity that overlaps with vec's lexical signal because seeded
  leaves brought lexical signal into HDC."
- **Phase 0C** (#94, re-measured post-rewrite) — mutual information
  on full rank vectors with closed-form null distribution. **Observed
  MI went from 0.049 nats / 1.2σ above null (degenerate) → 0.072 nats
  / 4.35σ above null (statistically significant signal).** Fraction
  of theoretical max only 3.13% — the agreement is meaningful but
  loose. Neither redundant nor orthogonal: backends order the corpus
  correlatedly but not identically. Whether this means HDC is adding
  value over vec or just being a noisier proxy of it requires ground
  truth (Phase 0B-real, recall@K vs hand-built answers).
- **Phase 1** (#95, updated #100) — load-bearing characterization.
  Originally documented saturation (SUM_A↔SUM_B at d=4115).
  Post-rewrite, assertions inverted: now passes with `SUM_A → top-3
  includes SUM_B at d=6`, `MATCH_A → top-5 includes MATCH_B`.
- **Phase 1C** (#96, obsolete #100) — statement-level set-overlap
  workaround. Bundle composition fixed the underlying problem at the
  encoder level, making the workaround unnecessary.

### Agent-first semantic surface — ADR-0016 + ADR-0020 (L1–L10)

Ten beads shipped end-to-end (#82–#89), closing
`docs/problems/agent-first-semantic-surface.md`.

- **L1 (#82, `c2c4d9`)**: `inspect_symbol(symbol_id) → Bundle` —
  ADR-0016 §2 spine op. Definitions + hover + refs + callers +
  callees + freshness in one round-trip.
- **L2 (#83, `c2e602`)**: `at_position(file, line, col) → {symbol_id, kind}`
  — ADR-0016 §1 editor bridge.
- **L3 (#85, `c77690`)**: `inspect_neighborhood(id, depth,
  edge_kinds, max_bytes)` — ADR-0016 §5. Focal bundle + N-hop
  neighborhood with depth + byte-budget bounds.
- **L4 (#86, `c79953`)**: `search_symbols(pattern, limit, kind?)`
  NDJSON op — ADR-0016 §6 streaming search over `node_defs.token`.
- **L7 (#84, `c3555f`)**: provenance + certainty on inspect_symbol
  bundles — consumers can filter by source-trust.
- **L8 (#87, `c7c79a`)**: `observation` SQL table + SessionObservation
  Pass — ADR-0020 §1 Gate 1. Populates from Claude Code session JSONL.
- **L9 (#88, `c7eae2`)**: ComplexBuildPass — ADR-0020 §2 Gate 2.
  Builds `CellComplex` + drives `CoChangeTracker` over `observation`
  rows. Spy-verified mechanical reach.
- **L10 (#89, `c8090f`)**: `agreement` op via `detect_violations` —
  ADR-0020 §3 Gate 3. Returns `coherence_defect` + per-pair `defects`.

Plus post-merge math-friend hardening (#90, bead `659a39`):
- HIGH: silent dim-mismatch in agreement op — fixed via explicit
  `{ok:false, error:"incompatible_stalk_dims"}` envelope.
- MED: Gate 3 spy counter placement — moved past the algebra so it
  proves math ran, not just function called.
- LOW: Gate 2 vacuous-pass via `nnz(δ⁰) > 0` — tightened with
  `detect_violations().is_empty() == false`.

### Rust defs / refs / imports — extract_rust

**#93 (bead `ley-line-open-117693`)** — closes the gap where
`node_defs` stayed empty for Rust files because `extract_refs` was
Go-only. Mache and other consumers can now treat Rust corpora the same
way they treat Go.

Coverage: `function_item`, `function_signature_item`, `struct_item`,
`enum_item`, `union_item`, `trait_item`, `type_item`, `mod_item`,
`const_item`, `static_item`. Call refs (bare / method / scoped —
scoped emits both qualified and bare). Macro invocations. `use_declaration`
(bare/scoped/aliased/list/nested-list). Wildcards intentionally skipped.

### HDC ops wired + populate pass

- **`hdc_search` / `hdc_density` / `hdc_calibrate` daemon ops** (#79,
  bead `c32596`) — math-friend-reviewed wiring of the HDC retrieval
  surface.
- **`HdcEnrichmentPass`** (#81, bead `641809`) — function-level
  populate pass with math-gate test coverage.

### FastEmbedder for the `vec` backend

**#91** — `fastembed = "5"` (BGESmallENV15 / MiniLM-L6, 384-dim) as a
real `Embedder` impl. Replaces `ZeroEmbedder` for callers opting into
vec retrieval. Three contract tests gated `#[ignore]` (the ONNX model
is a 22MB download).

### Claude Code plugin wrapper

**#78 (bead `cloister-acbf27`)** — Claude Code plugin under
`wrappers/claude-code/` that watches session JSONL transcripts and
emits stale-sync events to the daemon.

### CI optimization

**#74** — Swatinem rust-cache + main-only `test:perf` gate. PR CI
~6.5 min → ~1-2 min on cache hits.

### Version sync fix

All Cargo.toml versions bumped `0.4.5 → 0.5.0`. The version was
drifting in-tree across v0.4.6/v0.4.7/v0.4.8 tags; this release fixes
the drift so `BINARY_VERSION` (read from `CARGO_PKG_VERSION` at build
time) matches the tag.

## [0.4.5] — 2026-05-19

Patch release shipping the mache-bead campaign: typed event payloads,
wire-format handshake, self-maintaining compatibility artifact, and
HCL/Terraform parse support. All four work together — the handshake
op surfaces the same constants the compatibility artifact derives from;
the typed event-payload structs replace mache's hand-rolled
`parseUint64` (which was one of the bugs the handshake exists to
detect at connect time).

### Added — `leyline_version` handshake op (ley-line-open-cb8960)

- New op: `{"op":"leyline_version"}` returns binary_version,
  schema_version, wire_format_major, compat_min, build_date.
- Clients call once at connect to detect version drift up front
  instead of suffering silent `parseUint64`-returns-0 behaviour
  downstream.
- Constants live in `rs/ll-open/cli-lib/src/daemon/version.rs` —
  single source of truth for the substrate's version identity.
- Capnp: new `LeylineVersionResponse` struct in `daemon.capnp`;
  Go bindings regenerated.
- Tests in `version_handshake_blackbox_test.rs`: shape contract,
  idempotency, works-before-other-ops.

### Added — self-maintaining `compatibility.json` (ley-line-open-cbea02)

- New tool `rs/tools/compat-gen/` reads the `version.rs` constants
  and emits `compatibility.json` to stdout. Committed at the repo
  root; `task compat:check` is the CI gate that fails on drift.
- No hand-maintained version matrix. Updating any compat fact is
  exactly one edit in `version.rs`; the live `leyline_version` op
  AND the committed compat artifact both follow automatically.
- Doc `$schema_version: 1` field gates the artifact's own shape
  so future consumers parsing it can detect doc-version drift.

### Added — typed JSON event payload structs (ley-line-open-503971)

- New Go sub-package `clients/go/leyline-schema/daemon/wire/`
  with typed op-response structs (promoted from the previously
  test-internal types in `daemon_protocol_test.go`) and per-topic
  event-payload types: `Event` envelope plus
  `SheafInvalidatePayload`, `SheafTopologyPayload` (covers both
  set-topology and update-topology variants via the `Kind`
  discriminator), `DaemonSnapshotPayload`, `DaemonHeadChanged`,
  `DaemonFilesChanged`, `DaemonReparseComplete`, `DaemonOp`.
- `DecodeEvent(b []byte) (Event, any, error)` — one call to
  dispatch + decode; returns `json.RawMessage` for unknown topics
  so forward-compat is structural.
- Closes the silent-coercion bug class mache hit with hand-rolled
  `parseUint64`. With typed `json.Unmarshal` + `,string` tags,
  malformed input is a typed error the caller sees.
- Schema-client release tag `clients/go/leyline-schema/v0.4.5`
  follows this binary release.

### Added — HCL / Terraform parse support

- `leyline-ts` adds an `hcl` feature gating `tree-sitter-hcl = "1"`.
- `TsLanguage::Hcl` variant + aliases on every dispatch path:
  `from_name` accepts `hcl` / `terraform` / `tf` / `tfvars`
  (case-insensitive); `from_extension` accepts `.tf` / `.tfvars`
  / `.hcl` (case-insensitive).
- Daemon picks up the new language via cli-lib's feature pull —
  no per-consumer enablement needed.
- One grammar covers HCL + Terraform + Nomad + Vault + Packer +
  Consul Template per upstream's coverage.
- Tests: alias-set pins on extension + name paths, plus an
  end-to-end parse of a real Terraform fragment (terraform block
  + variable + resource).

## [0.4.4] — 2026-05-19

First tagged release since v0.4.2. Rolls up the event-bus correctness
work (5caa59 live-push, cb12fa replay-filter, u64 encoding), the
workspace dep audit (rusqlite + others), the unstructured-text
retrieval surface (text_search trait + WitchcraftEngine, opt-in
feature), and the observation-lattice ADR.

> **Note**: a paper v0.4.3 cut shipped in CHANGELOG + workspace
> `Cargo.toml` via PR #34 (`74a1ec5`) but was never tagged in git.
> v0.4.4 supersedes it; the rolled-up entry below preserves the v0.4.3
> content and adds the post-v0.4.3 changes.

**For consumers** (mache, cloister, future LLO clients): the daemon
now actually forwards live pushed events to UDS subscribers AND
filters the replay batch by topic. Pre-v0.4.4 daemons leaked unrelated
events to topic-scoped subscribers via the replay path (cb12fa);
pre-v0.4.3 daemons silently dropped all live-pushed events because
`event_rx` was never drained (5caa59). Mache's PR #384 e2e
(`TestE2E_SheafSubscriber_AgainstLiveDaemon`) flips RED→GREEN against
a v0.4.4 binary with no mache-side code change.

### Fixed — EventLog replay topic-filter leak (ley-line-open-cb12fa)

- `rs/ll-open/cli-lib/src/daemon/events.rs` — `EventRouter::subscribe`
  returned the EventLog slice (`log.since(since)`) as the replay batch
  attached to the subscribe response, without ever applying the new
  subscriber's topic-pattern filter. The live-dispatch path correctly
  invokes `Subscriber::matches()` per event in `assign_and_dispatch`;
  the replay path skipped that filter entirely.
- Symptom: a subscriber on `topics: ["sheaf.invalidate"]` received
  `daemon.snapshot` and any other pre-subscribe event sitting in the
  log — the replay batch was a topic-blind firehose. Surfaced by the
  mache evolve-coverage-trunk campaign + the sheaf-subscribe probe.
- Fix: new helper `EventLog::since_matching(since, predicate)` runs
  the topic-pattern filter inside the iterator (so only matching
  events are cloned out of the log); `EventRouter::subscribe` calls
  it with `|ev| sub.matches(&ev.topic, &ev.source)`. Behaviour now
  symmetric between replay and live-push.
- Regression guard:
  `event_push_blackbox_test.rs::subscribe_filters_events_by_topic_for_replay_and_live_push`
  asserts both replay and live-push only deliver subscribed topics —
  pre-fix the test fails at `replay_count == 1`; post-fix all five
  blackbox tests pass.

### Added — TextSearchEngine trait + Witchcraft engine + op_text_search (PR #31)

- New crate `leyline-text-search` (`rs/ll-open/text-search/`)
  introducing the `TextSearchEngine` trait — an unstructured-text
  retrieval surface alongside the existing single-vector `vec_search`.
- Default `NullEngine` returns `NotImplemented` from every op so the
  daemon op surface compiles and clients see a structured error
  rather than "unknown op" when no real backend is wired.
- `WitchcraftEngine` (feature `engine-witchcraft`, opt-in) wraps the
  upstream `witchcraft` crate's XTR-WARP late-interaction + BM25
  hybrid retrieval. Off by default; private extensions install the
  engine via `DaemonExt::text_search_engine()`.
- New wire op `BaseRequest::TextSearch { query, k }` + `op_text_search`
  handler + registration in both `base_op_names()` and the MCP tool
  registry, with a drift test cross-checking the two lists.
- Black-box gates: four `event_push_blackbox_test.rs` tests landed
  alongside; substrate-non-leak gate over `storage_path()` for every
  engine impl; count-contract tests pinning `len()` exactness across
  open-from-existing-DB, repeated upsert, remove-of-absent.

### Added — ADR-0020 observation flow over a learned CellComplex (PR #35)

- `docs/adr/0020-entity-observation-lattice.md` proposes the
  substrate model for LLO's master-DB direction: one `observation`
  table whose rows reference observer-emitted mention tokens, with a
  periodic `ComplexBuildPass` building a `CellComplex` from mention
  co-occurrence and `CoChangeTracker` learning edge weights from the
  temporal flow. Three query primitives (`neighborhood`, `agreement`,
  `co_changed_with`) replace the prescriptive lens APIs an earlier
  draft proposed.
- Math layer is load-bearing: Gate 2 fails the build if the code
  path doesn't mechanically invoke `leyline-sheaf::CellComplex` —
  proves the substrate honors its math citation rather than dressing
  up the schema with vocabulary.

### Fixed — sheaf.invalidate event push over UDS (ley-line-open-5caa59)

- `rs/ll-open/cli-lib/src/daemon/socket.rs` — `handle_connection` was
  a pure request/response loop that never drained
  `ConnectionState.event_rx`. Live events emitted onto the bus after
  subscribe were `try_send`'d into the per-subscriber `mpsc::Sender`
  and accumulated with no consumer. The bug was masked by the
  EventLog replay batch appended to the subscribe response.
- Fix: per-connection writer task (sole owner of `OwnedWriteHalf`,
  drains a bounded `mpsc<String>` so op responses and events serialise
  without interleaving) plus a per-subscribe event-relay task
  (forwards events from `event_rx` as JSON lines through the writer
  channel). Resubscribe replaces the relay cleanly via the existing
  `remove_subscriber` → `Subscriber.tx`-drop → `recv() = None` chain.
- Regression guard:
  `rs/ll-open/cli-lib/tests/event_push_blackbox_test.rs` — four
  black-box tests over real UDS sockets pinning the core push path,
  emit ordering, resubscribe replacement, and the bead's exact
  `sheaf.invalidate` reproduction. All subscribe BEFORE any emit so
  none rely on replay.
- Verified end-to-end against mache's
  `tools/sheaf-subscribe-probe/main.go`: `sheaf.invalidate event
  received in 19.083µs`.
- Originally shipped as PR #32, included in the paper v0.4.3 cut.

### Fixed — event payload u64 encoding (surfaced during 5caa59 validation)

- Event payloads emitted u64 fields as raw JSON numbers
  (`"generation": 1`) while the matching capnp op responses emitted
  them as quoted strings (`"generation": "1"` — capnp_json's
  convention to dodge JS Number's 2^53 safe-integer ceiling). Consumers
  reading both surfaces (mache's `SheafSubscriber`, cloister's event
  consumers) had to handle two encodings for the same field.
- Fix: stringify u64 fields at the emit site to match capnp_json. Three
  events touched — `sheaf.invalidate` (`generation`,
  `prior_generation`), `sheaf.topology` from `sheaf_update_topology`
  (same), `daemon.reparse.complete` (`parsed`, `deleted`).
- Pinned in `tests/event_push_blackbox_test.rs::sheaf_invalidate_event_reaches_uds_subscriber`
  — asserts both u64 fields are `is_string()` on the wire so a future
  regression to raw numbers fails the gate.

### Changed — workspace dep audit (Witchcraft unblock)

- `rusqlite 0.34 → 0.39` across 8 workspace `Cargo.toml`s. Migration:
  `DatabaseName::Main` → `"main"` (new `Name` trait with blanket
  `&str` impl); `usize`/`u64` SQLite binds and reads cast through
  `i64` (the `ToSql`/`FromSql` blanket impls were dropped). Unblocks
  the optional Witchcraft retrieval feature, which pins `rusqlite
  ^0.39` (`libsqlite3-sys`'s `links = "sqlite3"` allows exactly one
  version per dep graph).
- `dirs 5 → 6` · `which 7 → 8` · `criterion 0.5 → 0.8` (dev) ·
  `lsp-types 0.95 → 0.97` (`Url` → `Uri` newtype around
  `fluent_uri::Uri<String>`). Picked up via `cargo update` (wildcard
  pins): `tokio 1.50 → 1.52` · `clap 4.6.0 → 4.6.1` · `libc 0.2.183
  → 0.2.186` · `sqlite-vec 0.1.7 → 0.1.9` · `tree-sitter 0.26.7 →
  0.26.8`. `capnp =0.25.0` deliberately stays at the ADR-0014 §3
  toolchain triplet — bumping requires the F8.6.4 cross-runtime
  fixture regen, deferred to a dedicated PR.

### Deferred to follow-up PRs

`thiserror 1 → 2`, `nalgebra 0.32 → 0.34` (coupled to sheaf math),
`sha2 0.10 → 0.11`, `der`/`spki`/`const-oid` (signing pipeline),
`jj-lib 0.38 → 0.41`, `fuser 0.15 → 0.17`, `nfsserve 0.10 → 0.11`,
`uv-* 0.0.29 → 0.0.47`, `toml 0.8 → 1.0` — each warrants its own
migration + test review.

## [0.4.2] — 2026-05-17

Feature release shipping the sheaf-driven cache-coherence GC trilogy
plus a CI-enforced cold-parse perf gate and a release-workflow fix.

**For consumers** (mache, cloister, future LLO clients): with v0.4.2
the sheaf surface is structurally complete — `set_topology` to seed,
`update_topology` for incremental deltas, `invalidate` for asserted
changes, `reap` for observational eviction, and `prior_generation`
continuity tags so a consumer can detect missed events between two
generations. The file-system-style "payload-blind GC where the trigger
is structural, not content" idiom is operational.

No public API change from v0.4.1 — all sheaf wire fields are purely
additive (priorGeneration on two responses, new SheafReap{Request,
Response}, new TopologyDelta + UpdateTopology{Request,Response}).
Existing v0.4.1 consumers ignoring unknown fields keep working.

This release should be the first to ship **4 binaries** (linux + macos
× amd64 + arm64) — v0.4.0/v0.4.1 shipped 3-of-4 because the macos-13
runner was perma-queued. PR #23 fixed the matrix to cross-compile
darwin-amd64 from macos-latest.

### Added — sheaf_update_topology (incremental delta op, GC item 2)

- New `op_sheaf_update_topology` (`rs/ll-open/cli-lib/src/daemon/
  sheaf_ops.rs`). Today's `sheaf_set_topology` replaces the whole
  `CellComplex` atomically; this op applies a delta (added/removed
  regions, edge changes, stalk updates) and preserves cached entries
  for untouched regions. Returns `affected_regions` (touched ∪
  radius-1 BFS neighbours) so consumers know exactly which keys to
  evict — every region outside this set is byte-identical to its
  pre-update value.
- New `CellComplex::apply_delta`, `remove_node`, `remove_edge` in
  `sheaf/src/complex.rs` plus `SheafCache::refresh_baseline_subset`,
  `drop_region`, `drop_restriction`, `neighbours`, `complex_mut`,
  `bump_generation` in `sheaf/src/cache.rs`.
- Wire: `TopologyDelta`, `EdgeRef`, `StalkUpdate`,
  `SheafUpdateTopologyRequest`, `SheafUpdateTopologyResponse` in
  `daemon.capnp`. Go bindings regen'd.
- 4 new falsifiability gates (`incremental_update_preserves_untouched_
  cache_entries`, `affected_regions_includes_radius_1_neighbours`,
  `add_region_baseline_matches_set_topology`, `concurrent_updates_
  serialize_correctly`) + 1 black-box UDS gate (`update_topology_over_
  uds_returns_affected_subset_not_whole_graph`). Tracked by bead
  `ley-line-open-9d2302`; merged via PR #25.

### Added — sheaf_reap (δ⁰-driven GC op, GC item 3)

- New `op_sheaf_reap` (`sheaf_ops.rs`). Pure observational query:
  "given today's stalks vs the last baseline, which cached region IDs
  can the consumer safely evict?". Returns `reclaimable`, `count`,
  `generation`, `reaped_at_defect`. Read-only — does NOT bump
  generation so consumers can call repeatedly during one enrichment
  pass without advancing their cursor.
- New `SheafCache::reap` in `sheaf/src/cache.rs`. Walks restriction
  edges, finds those whose ‖δ⁰‖² has moved beyond `DELTA0_EPS_SQUARED`
  from baseline, BFS-expands to radius 3 (same depth as `on_change`).
  Payload-blind by construction — never inspects the consumer's
  cached `V`. NaN defect when no `CellComplex` attached.
- Wire: `SheafReapRequest`, `SheafReapResponse` in `daemon.capnp`.
- 4 new falsifiability gates (`reap_no_false_positives_on_unchanged_
  stalks`, `reap_no_false_negatives_when_stalks_move`, `reap_payload_
  blind_under_different_v_types`, `reap_returns_empty_and_nan_without_
  complex`) + 1 black-box UDS gate (`sheaf_reap_observes_drift_over_
  uds`). Tracked by bead `ley-line-open-9c867f`; merged via PR #26.

### Added — prior_generation continuity tag (GC item 1)

- New `priorGeneration` field on `SheafInvalidateResponse` and
  `SheafUpdateTopologyResponse`. Carries the generation value
  immediately before the op bumped it; consumers verify `their_last_
  seen == response.prior_generation` to detect missed events between
  two generations.
- Intentionally NOT added to `SheafReapResponse` since reap doesn't
  bump generation — `prior_generation == generation` would be useless
  info. Scope trimmed from the bead after implementation insight.
- 2 new black-box UDS gates (`sheaf_invalidate_prior_generation_
  continuity_over_uds`, `sheaf_update_topology_prior_generation_
  continuity_over_uds`). Pins monotonicity + first-call-prior-is-zero
  + cross-op continuity (invalidate → update sequence). Tracked by
  bead `ley-line-open-9d5d7d`; merged via PR #27.

### Added — cold-parse perf regression gate

- `rs/ll-open/cli-lib/tests/cold_parse_perf_regression.rs` —
  synthesizes a deterministic 800-file Go corpus from committed
  fixtures, runs `cmd_parse`, asserts `wall < 500ms` AND `per_row <
  25us`. Per-row budget is the adaptive assertion — catches un-batched
  insert regressions even when corpus shape drifts.
- Gated behind `LLO_PERF_GATES=1` (same convention as `topology_pass_
  test.rs`); `task ci` sets the env via a new `task test:perf` step.
  Plain `cargo test` skips. Per user feedback ("CI is kinda ass in
  GHA lol"), enforcement lives in `task ci` (local pre-push) not GHA.
- Tracked by bead `ley-line-open-a3f254`; merged via PR #24.

### Fixed — release workflow macos-13 perma-queue

- `.github/workflows/release.yml` — `build leyline-darwin-amd64`
  switched from `os: macos-13` to `os: macos-latest` (arm64) with
  `target: x86_64-apple-darwin` cross-compile. The macos-13 hosted
  runner pool was perma-oversubscribed; v0.4.0 and v0.4.1 both saw
  this job sit in `status=queued` indefinitely (never executed),
  shipping 3-of-4 binaries per release. Apple's clang on arm64 macOS
  handles both archs natively. This is v0.4.2's first true 4-binary
  release if the workflow holds. Tracked by bead `ley-line-open-
  392bd7`; merged via PR #23.

## [0.4.1] — 2026-05-17

Patch release. Ships the P0 wire fix that unblocks mache δ⁰ adoption,
a topology pre-pass module that materialises the inputs the future
`sheaf_update_topology` op will consume, a cold-parse perf drill
(5040ms → ~1475ms median wall on a 766-file mache-sized repo), and
two ADRs (0015 lazy-on-access ingestion, 0016 AI-native query surface)
that frame the v0.5 design space.

No public API change relative to v0.4.0; wire shape is identical for
all in-tree ops. Consumers on v0.4.0 should upgrade — the cascade fix
is observable.

### Fixed

- **P0**: `sheaf_invalidate` over UDS now returns the changed roots
  the caller passed in *plus* any δ⁰ / XOR-trigger neighbours, instead
  of an empty array. Prior v0.4.0 release shipped with the cascade
  gated on the daemon's local `SheafCache::entries` map being
  populated — but no daemon op populates `entries`, so UDS / MCP
  consumers (mache included) observed `invalidated: []` for every
  call. Decouples cascade output from cache contents; in-process
  callers see the same answer UDS consumers do. Black-box regression
  test in `cli-lib/tests/sheaf_uds_blackbox_test.rs` (2 tests, both
  modes) and falsifiability gate
  `claim_2c_changed_roots_are_returned_even_when_entries_are_empty`
  pin the contract. Tracked by bead `ley-line-open-d03e7d`; merged
  via PR #19.

### Added — `topology_pass` module

- `rs/ll-open/cli-lib/src/topology_pass.rs` (~1100 LOC) — pre-parse
  pass that walks the workspace, scans for `Cargo.toml` / `go.mod` /
  `pyproject.toml` / `package.json` manifests, sweeps regex
  imports across 4 languages (Rust `use`/`pub use`, Go single + grouped,
  Python `import`/`from`, TypeScript `import`/`export-from` with
  token-boundary `import()`-detection and comment-skip), clusters
  regions by manifest ancestor (`BTreeMap` ancestor-walk, O(n log m)),
  and emits a `TopologyOutput` with the `region_edges` that translate
  into `SheafRestrictionInput` for the future
  `sheaf_update_topology` op. 11 falsifiability gates
  (`tests/topology_pass_test.rs`): empty-file cost lower bound,
  realistic-size cost ceiling, scaling claim, 4-language presence,
  root + subcrate / depth-3 / bloat-dir scenarios, determinism, and
  region-edge → sheaf-input translation spot-check. Gated behind
  `LLO_PERF_GATES` env var. Skeptic-cleared (5 important + 4 nit
  findings addressed) and Copilot-cleared (3 findings addressed).
  Tracked by bead `ley-line-open-9d3208`; merged via PR #20.

### Performance — cold-parse wall

- `rs/ll-open/cli-lib/src/cmd_parse.rs` — three-attack drill on
  the 5040ms baseline for `leyline parse ~mache repo` (766 files,
  535k AST nodes):
  - **Insert phase**: batched VALUES inserts (`BULK_BATCH_ROWS = 3000`
    × 9 columns = 27000 params, under the 32766 SQLite parameter
    cap; ~60 KB per statement). `BufWriter` wraps the capnp dual-
    write path to coalesce syscalls. Indexes deferred until after
    `COMMIT`.
  - **Head-write**: parallel head-write thread runs alongside insert
    instead of after. Cold parse skips the sweep step entirely
    (`sweep_orphaned_dirs` only runs when prior generation existed,
    falsifiability gate
    `sweep_orphaned_dirs_runs_when_files_are_deleted_between_parses`
    pins this). On cold parse: `head_write=0ms sweep_close=0ms`.
  - **Process exit**: `libc::_exit(0)` from `main()` (CLI-only, gated
    on `is_parse && r.is_ok()`) plus `mem::forget(conn)` to avoid
    sqlite's destructor flush — the OS reclaims pages faster than
    the Drop chain. NOT in the daemon path.
  - **Result**: median wall **1475ms** (3 release runs on
    `~/github/art/mache`: 1531ms / 1474ms / 1475ms). 70% reduction.
    Insert phase now dominates (~92% of wall); future drilling
    targets prepared-statement batching or mmap'd staging.
  - Falsifiability gate
    `batched_inserts_preserve_record_content_not_just_row_count`
    verifies the batch optimisation doesn't drop rows.
  - Skeptic-cleared (5 findings addressed including doc accuracy,
    test of the deferred sweep path, lint cleanup, fmt diff).
  - Tracked by bead `ley-line-open-cbbedf`; merged via PR #21.

### Added — ADRs

- `docs/adr/0015-lazy-on-access-ingestion.md` (220 lines) — 7
  decisions × ≥2 alternatives + falsifiability each. POSIX syscall
  partition (read / mmap trigger; stat / access / readdir don't),
  FSEvents vs kqueue, `SheafCache` as on-miss backing. Forwards
  consumer-shape question to ADR-0016.
- `docs/adr/0016-ai-native-query-surface.md` (410 lines) — 8
  decisions × 3 alternatives + falsifiability each. Symbol-keyed,
  bundled, structured, stateless protocol. Worked example: 1
  round-trip / 4.3 KB vs LSP's 12 / 9.8 KB. LSP 3.17 coverage map:
  41 methods placed (14 supported / 13 deferred / 14 unsupported).
- Tracked by beads `ley-line-open-9db858` (0015) and
  `ley-line-open-9f491f` (0016); merged via PR #18.

## [0.4.0] — 2026-05-14

Feature release: lifts the leyline-sheaf Čech cohomology engine from
the private `ley-line` repo into LLO as a first-class OSS crate, wires
it through the daemon's UDS + MCP surfaces (6 ops), and ships the
δ⁰-driven cache invalidation contract as the load-bearing moat claim.
Tracked by bead `ley-line-open-ae7a35`; merged via PR #16.

Paired Go bindings tag: `clients/go/leyline-schema/v0.4.0`. mache
adoption tracked under beads `mache-8e2e92` (typed bindings),
`mache-8e59a5` (δ⁰ mode opt-in), `mache-8e7794` (cross-runtime test).

### Added — new crate `leyline-sheaf`

- `rs/ll-open/sheaf/` — 7 modules (`cache`, `complex`, `learn`,
  `merkle`, `sparse`, `topology`, `lib`), ~2,300 LOC. Domain-
  independent Čech cochain complex with δ⁰/δ¹ coboundary operators,
  per-edge defect (`‖δ⁰‖²`) computation, restriction-map composition,
  SHA-256 Merkle root, sparse matrix ops, and a `SheafCache<S, V>`
  with bounded-BFS invalidation cascade.
- `SheafCache::with_complex(cx)` / `set_complex(cx)` opt-in to
  δ⁰-driven invalidation; `refresh_baseline()` snapshots the current
  per-edge `‖δ⁰‖²` so subsequent `on_change` compares *change* in
  defect, not absolute. Heuristic XOR-Merkle path remains the default.
- `RestrictionMap::project_dim_range(stalk_dim, agreement_dim)` — the
  canonical "shared contract subspace" selector used by both the
  daemon wire-side `agreement_dim` shorthand and the real-repo bench.
- 48 unit tests + 8 falsifiability gates (`tests/falsifiability_
  gates.rs`) pin the math contract: `defect == ‖δ⁰‖²`, BFS
  cascade contract, δ⁰ keeps neighbor valid when projection-image
  unchanged.
- Real-repo bench (`tests/real_repo_sheaf_bench.rs`) builds the sheaf
  over this crate's own 7 source files (parser-derived `use crate::*`
  import edges) and measures simulated parse-time. Result: δ⁰ saves
  **66% parse time** on projected-away noise (3448 µs vs 10108 µs).

### Added — daemon ops (UDS + MCP)

Six new ops over the typed `BaseRequest` dispatch in
`rs/ll-open/cli-lib/src/daemon/sheaf_ops.rs`:

- `sheaf_set_topology` — push regions (with optional f32 stalk
  `data`) + restriction edges (with optional `agreement_dim`) + the
  request's `node_stalk_dim`. When the opt-in conditions are met,
  the handler builds a backing `CellComplex` with implicit
  `project_dim_range` restriction maps, runs `refresh_baseline()`,
  and the response advertises `delta_zero_mode: true`.
- `sheaf_invalidate` — report changed region ids (optionally with
  new stalk hashes + f32 stalk data); runs the bounded BFS cascade
  and returns the invalidated set + cache generation. f32 stalk
  updates push into the complex via `set_stalk_value`.
- `sheaf_defect` — total `Σ‖δ⁰‖²` + cache validity counts.
- `sheaf_stalks` — `generation`, `valid`, `total`.
- `sheaf_status` — combined health snapshot (+ `tracked_edges`).
- `sheaf_learned_weights` — co-change-derived per-edge coupling rates
  from the `CoChangeTracker`.

`SheafState` lives on `DaemonContext` with cache + tracker + event-bus
emitter. Topology + invalidation events emit on the ADR-010 bus
(`sheaf.topology` / `sheaf.invalidate`).

### Added — capnp schema (additive per ADR-0014 §2)

`rs/ll-core/public-schema/capnp/daemon.capnp`:

- `SheafStalk` (with optional `data :List(Float32)`)
- `SheafRestriction` (with optional `agreementDim :UInt32`)
- `SheafSetTopologyRequest` (with `nodeStalkDim`)
- `SheafSetTopologyResponse` (with `deltaZeroMode`)
- `SheafInvalidateRequest`, `SheafInvalidateResponse`
- `SheafDefectResponse`, `SheafStalksResponse`, `SheafStatusResponse`
- `SheafLearnedWeight`, `SheafLearnedWeightsResponse`

Go bindings regenerated; cross-runtime drift gate
(`clients/go/leyline-schema/daemon/daemon_protocol_test.go`) covers
all 6 ops.

### Performance

- Workspace release profile bumped to `lto = "thin"` +
  `codegen-units = 1` so per-edge δ⁰ inlines through nalgebra's
  matrix indexing and the autovectorizer sees contiguous f32 ops
  across the crate boundary.
- `CellComplex::edge_violation_squared` rewritten as an alloc-free
  column-major sweep over the raw restriction-matrix slices;
  `#[inline]` so the cache hot path doesn't pay function-call cost.

### Fixed — math correctness (from the math-friend audit on PR #16)

- `detect_violations` asymmetric check (only flagged negative-margin
  δ⁰): now symmetric on `|val| > EPS`.
- `add_edge` accepting wrong-shape restriction maps: now asserts
  `ncols == node_stalk_dim` and `nrows == agreement_dim`.
- `enforce_transitive_closure` cloning unrelated defaults: now
  composes the actual stored maps along the path via
  `compose_path_maps`; paths whose composition doesn't fit the
  requested agreement dim are skipped (no silent fallback).
- δ¹ orientation hardcoded `+1.0`: now records ±1 signs via
  `signed_lookup` so cycles traversing edges against their natural
  direction contribute correctly. `add_face` panics on garbage
  (empty edges, duplicates, unknown ids, non-cycle).
- `compute_h0` was misnamed (returned a section-dependent partition
  not the cohomology group): renamed to `consistency_analysis`;
  `h0_dimension` documented as the canonical `dim ker(δ⁰)`.
- `compute_merkle_root([])` returned all-zeros (collision risk): now
  returns `H(0x02 || "empty")`, domain-separated.
- HashMap → BTreeMap throughout the cache + complex iteration paths
  for deterministic ordering. Cascade is now genuine BFS (VecDeque +
  pop_front), not the DFS that `Vec::pop` produced.

### Bumped — workspace crate versions

All workspace crates: `0.3.0` → `0.4.0` (and `leyline-sheaf`:
`0.1.0` → `0.4.0` for uniformity, matching the v0.3.0 sync). OCI
image tag: `ley-line-open:0.3.0` → `ley-line-open:0.4.0`.

## [0.3.0] — 2026-05-12

Coordinated breaking release. The daemon UDS + MCP JSON wire migrated
to the capnp-json codec (C++ JsonCodec compatible) via the
`daemon-typed-wire` decade (beads `b5a77b` / `b631c8` / `b69606` /
`b0ea2e`). `daemon.capnp` is now the load-bearing typed contract —
every base-op response flows through capnp builders + `capnp_json::to_json`.

Paired Go bindings tag: `clients/go/leyline-schema/v0.3.0`. mache
adoption tracked under bead `mache-a5ad09`.

**Crate versions bumped uniformly** from `0.1.0` → `0.3.0` across the
workspace. The previous tags (`v0.1.0`, `v0.1.1`, `v0.2.0`) had drifted
from the in-tree Cargo.toml; this release synchronizes them.

### Breaking — wire-shape changes

- **Int64 / UInt64 fields emit as JSON strings.** `"67108864"` not
  `67108864`. C++ JsonCodec convention (avoids JS Number precision
  loss). Inbound (consumer→LLO) still accepts both string and raw-
  number forms; only the outbound direction breaks.
- **Defaulted Int fields always emit `"0"`** because capnp Int defaults
  to 0 and capnp-json has no skip-if-default annotation. `generation`
  reappears as `"0"` on every base-op response (legacy ordinal kept per
  ADR-0014 §2; semantically dead — `current_root` is the canonical
  identity). `last_reparse_at_ms` appears as `"0"` pre-first-reparse.
- **`StatusResponse.enrichment` legacy Text field no longer emitted.**
  Reshaped into typed `enrichment_typed: List(EnrichmentEntry)` —
  each entry is `{name, status: PassStatus { last_run_at_ms, basis,
  error }}`. No double-parse on consumers. Legacy ordinal `@6 :Text`
  stays in the schema per ADR-0014 §2 but the handler leaves it unset
  (capnp-json omits unset Text on the wire).
- **`ErrorResponse` gained `ok @1 :Bool`** (additive) so the canonical
  `{"ok": false, "error": "..."}` envelope keeps shape end-to-end.

### Added

- **A-1 / `ley-line-open-b5a77b`** (#6, 2026-05-11): cross-runtime
  fixture gate for the daemon JSON protocol. Single fixture file
  `rs/ll-open/cli-lib/tests/fixtures/daemon-protocol.json` pins each
  op's request shape, response shape, and required-key set. Consumed
  by a Rust integration test (handler-output) and a Go test
  (typed-decode under strict-unmarshal). Drift between schema,
  handler, and wire is now a CI failure.
- **A-2 / `ley-line-open-b631c8`** (#8 first half, 2026-05-11):
  schema↔reality reconciliation. `daemon.capnp` extended additively
  per ADR-0014 §2 with the fields the handlers were already emitting
  (StatusResponse gained `phase`, `currentRoot`, `enrichment`,
  `headSha`, `lastReparseAtMs`, `error`; ReparseResponse gained the
  flat stats; SnapshotResponse / LoadResponse / EnrichResponse each
  gained `currentRoot`; new FlushRequest/Response,
  FindCalleesRequest/Response, TokenMapEntry, GetRefsMap/Response,
  GetDefsMap/Response, SchemaTier, GetSchema/Response, GetDbPath/Response).
- **A-3 / `ley-line-open-b69606`** (#8 second half, 2026-05-11): typed
  serde response mirror (`daemon/wire.rs`) — `BaseRequest` tagged enum
  + `dispatch_typed` exhaustive match — covering all 23 base ops.
- **b0ea2e / capnp-json adoption** (#11 + #12, 2026-05-12): the
  capnp-json codec is now the response-side encoder; `wire.rs` shrunk
  from 444 → 178 lines (request enum stays; response structs deleted).
  Schema is the load-bearing contract.
- **Five new daemon ops** that mache needed (#7, 2026-05-11):
  `find_callees`, `get_refs_map`, `get_defs_map`, `get_schema`,
  `get_db_path`. Wired through both UDS and MCP HTTP transports.
- **OCI image `ley-line-open:0.3.0`** — distroless, ~20 MB, built via
  krust + cargo-zigbuild. Default CMD `daemon --mcp-port 8384
  --mcp-bind 0.0.0.0`. Previous image label `0.2.1` is superseded.
- **Five new per-crate READMEs** for the previously-undocumented crates
  (`rs/`, `cli-lib`, `cli`, `public-schema`, `hdc`). Format matches the
  existing 8: tagline + "What's here" bullets, no fluff.

### Changed

- **`op_list_children` no longer SELECTs `nodes.record`** (Copilot
  review on PR #8). Directory listings could carry full file contents
  of every child (megabytes per row in some repos). `record` is now
  `Option<String>` with `skip_serializing_if`; listings omit the field.
  Consumers needing record call `op_get_node` or `op_read_content`.
- **Workspace capnp toolchain bumped** to `=0.25.0` (exact-pin per
  ADR-0014 §3) to enable the capnp-json runtime codec.
- **Crate versions** in every `rs/ll-core/*/Cargo.toml` and
  `rs/ll-open/*/Cargo.toml` bumped from `0.1.0` to `0.3.0` to match
  the git tag. Synchronizes in-tree version metadata with the tag
  history that had drifted since `v0.1.0`.

### Notes

- LLO daemon binary tag is now `v0.3.0` — matching the workspace
  Cargo.toml versions, the image label, and the Go bindings module
  tag. One coherent SemVer line going forward.
- mache + cloister + any other Go consumer needs to adopt
  `clients/go/leyline-schema/v0.3.0` with `,string` json tags on
  `*int64`/`*uint64` fields. See `mache-a5ad09` for the canonical
  Go struct definitions.
- Bead `40df83` (dual-codec binary capnp + JSON via magic-byte
  dispatch) is the natural step 4 — when a consumer asks for typed
  end-to-end on the wire (skipping JSON entirely), that's the path.

## [0.2.0] — 2026-05-09

Coordinated breaking release with [mache v0.8.0](https://github.com/agentic-research/mache/releases/tag/v0.8.0)
(paired via mache PR #365 + #366). Cutover wave to a content-addressed
Σ substrate. **Old binaries and new binaries are incompatible by
design.** A v0.1.x binary opening a v0.2.0 control or arena file (or
vice versa) hits an explicit VERSION-mismatch error rather than
silently misreading the byte layout.

### Added
- **Σ substrate type surface** — bead `ley-line-open-9e3a5f`. New
  module `leyline_core::substrate` declaring `Hash`,
  `ContentAddressed`, `BlobStore`, `RootPointer`, `RootSigner`. No
  behavior — implementations land in subsequent threads.
- **`Controller::current_root()`** as the substrate's primary public
  identity field — bead `ley-line-open-baa90a`. Returns the 32-byte
  BLAKE3 root of the active arena payload.
- **`Controller::set_arena_with_root(path, size, root)`** — bead
  `ley-line-open-babf6a`. Atomic publish of `(path, size, root)`
  under a single Release-store on a private sync counter.
- **`ArenaHeader.data_size: u64`** — exact length of the live
  payload in the active buffer. Lets readers hash `buf[..data_size]`
  without parsing format-specific headers (replaces the unreliable
  SQLite `page_count` parse path).
- **Reader-side σ verification before deserialize** — bead
  `ley-line-open-bad8f1`. `SqliteGraph::from_arena` and
  `SqliteGraphAdapter::from_arena_writable` BLAKE3-hash the buffer
  prefix and refuse to load on mismatch.
- **`HotSwapGraph` polls `current_root`** — was `current_gen`.
  Idempotent root semantics: re-snapshot of unchanged db produces
  the same root, no spurious swap.
- **`leyline-vcs` and `leyline-sign` crates** — bead
  `ley-line-open-889173`. Lifted from the (private) ley-line repo
  with license bump Apache → AGPL with NOTICE. `leyline-vcs` is
  migrated to root-polling; `leyline-sign` is unchanged behaviorally.
- **Static-assertions on control-block field alignment**
  (`OFF_GENERATION`, `OFF_ARENA_SIZE` must be 8-byte aligned).
  Compile fails rather than silently producing UB on architectures
  requiring naturally-aligned atomics if a future field reorder
  violates the invariant.
- **`ArenaHeader::validate_header(file_size) -> Result<u64,
  ArenaHeaderError>`** with a typed `ArenaHeaderError` enum so
  callers surface `VersionMismatch` distinctly from `BadMagic`,
  `BadActiveBuffer`, or `TruncatedFile` without parsing error
  strings.
- New tests pinning the closed downgrade hole
  (`t24_reader_rejects_zero_root_with_data`) and the legitimate
  fresh-arena path (`t24_reader_accepts_zero_root_with_empty_data`).

### Changed
- **Wire-format breaking change.** Every state-publishing daemon op
  (`status`, `flush`, `load`, `reparse`, `enrich`, `snapshot`)
  replaces `"generation": <u64>` with
  `"current_root": "<64-char-hex>"`. Fresh controllers emit the
  zero-sentinel `"0000…0000"`. Pin test enforces both presence of
  `current_root` and absence of legacy `generation`. Bead
  `ley-line-open-baee26`.
- **Controller `.ctrl` and ArenaHeader `.arena` VERSION 1 → 2.**
  `Controller::open_or_create` and `ArenaHeader::active_buffer_offset`
  reject the opposite version with a descriptive error pointing at
  the coordinated-cutover requirement.
- **`Controller::generation()` removed from the public API.** The
  byte slot is preserved as a private sync atom (`AtomicU64`) used
  only for Acquire/Release fencing. Callers cannot reach it; all
  polling is by root.
- **`bump_sync_counter_release` uses `fetch_add(1, Release)`** —
  was load-modify-store under a single-writer assumption that the
  file-backed mmap doesn't enforce across processes. The Release
  ordering still gives the happens-before pair with
  `sync_counter_acquire`; the atomic `fetch_add` closes the lost-
  increment window if the assumption is ever violated.
- **`set_arena(path, size)` is now 2-arg** (was 3 with a generation
  parameter). Re-advertises path/size without advancing the root.
- **`verify_arena_root` returns `&buf[..data_size]`** so the
  producer of "what got hashed" is the producer of "what gets
  deserialized." Eliminates the prior asymmetry where the verifier
  hashed a prefix but `sqlite3_deserialize` received the full
  padded buffer.
- **`ArenaHeader::buffer_size` saturates at 0** for files smaller
  than the 4096-byte header, instead of underflowing `u64` and
  producing a near-`u64::MAX` value that panicked on slice indexing.
- **`ArenaHeader::active_buffer_offset`** returns `None` for
  truncated files (`file_size < HEADER_SIZE`).
- **`cmd_daemon::warm_start_from_arena`** now uses `validate_header`
  → operators see "stale VERSION 1 arena, run the cutover"
  distinctly from "torn header" or "truncated file" rather than a
  generic "header invalid" warning.
- **`set_current_root` is `#[cfg(test)]`.** The unfenced direct-
  write setter was previously `pub` but documented as test-only;
  cfg-gating prevents production code from reaching the unfenced
  path even by accident.
- **License: Apache 2.0 → AGPL-3.0-only with NOTICE.** Applies to
  the lifted `vcs` and `sign` crates; the rest of LLO was already
  AGPL.
- Stale doc comments referencing the V1 `generation` API rewritten
  in the substrate's hot-path files: `control.rs`, `cmd_load.rs`,
  `cmd_daemon.rs`, `daemon/ops.rs`, `fs/graph.rs`,
  `lsp/src/project.rs`.
- Operator-facing strings (error messages, log warnings) scrubbed
  of T-shortcodes: `ArenaHeaderError::VersionMismatch` Display,
  `Controller::open_or_create` VERSION-mismatch bail, the
  `cmd_parse::write_head_after_parse` warn line. Substrate
  internals still use `T2.x` / `T8.x` shorthand in dev-facing
  comments paired with the canonical `ley-line-open-…` bead ID
  in adjacent context (full sweep deferred — comment churn).

### Removed
- Public `Controller::generation()` method.
- `"generation"` field from every daemon JSON response.
- `crates/vcs/` and `crates/sign/` from the (private) `ley-line`
  workspace — both moved to `rs/ll-open/{vcs,sign}/` here.
- Zero-root sentinel skip in `verify_arena_root` (see Security).

### Fixed
- BLAKE3-hash recovery from arena bytes no longer relies on parsing
  SQLite's in-header `page_count` (drifted from actual serialized
  byte count under WAL/freelist patterns). Replaced by
  `ArenaHeader.data_size`.
- `sign/src/ffi.rs`: defensive null-pointer checks before every
  `slice::from_raw_parts` call. Per the Rust safety contract,
  `from_raw_parts` requires non-null pointers even when `len == 0`;
  without these checks, a C caller passing `NULL` would invoke UB.
  Mirrors the pattern in `fs/src/lib.rs`.

### Security
- **Removed the zero-root sentinel skip in `verify_arena_root`.**
  Pre-cutover, when `controller.current_root() == [0; 32]`, the
  reader silently bypassed BLAKE3 verification under the rationale
  of "legacy compat with V1 writers." With this release's hard V2
  cutover, no legacy V2 writer can produce data without a published
  root, so the skip became a dead-but-active downgrade path: any
  process able to write 32 bytes to the control block could disable
  content verification while leaving arbitrary bytes in the arena
  buffer for `sqlite3_deserialize`. The new contract:
  - `data_size == 0` → fresh arena, accepted (nothing to verify).
  - `data_size > 0` and `current_root == [0; 32]` → rejected loudly.
  - `data_size > 0` and `current_root != [0; 32]` → BLAKE3 compare.
- `ArenaHeader::validate_header` surfaces `VersionMismatch` as a
  typed error so operators distinguish "stale arena, run the
  cutover" from "disk corruption."

### Migration

Producers and consumers must update simultaneously. There is no
forward-compatibility shim. The recommended migration order:

1. Stop all running v0.1.x daemons and consumers (mache).
2. Delete or archive existing `.ctrl` and `.arena` files; v0.1.x
   files cannot be read by v0.2.0 binaries.
3. Upgrade LLO and mache to v0.2.0.
4. Restart producers; they will create v2 control + arena files.
5. Restart consumers; they will read the new format.

If upgrading produces a startup error like
`control block VERSION mismatch: file has v1, this binary expects v2`,
that is the cutover working as intended — remove the stale file.

## [0.1.1] — pre-changelog

See `git log v0.1.0..v0.1.1` for the commit-level history. This
release predates the structured changelog.

## [0.1.0] — pre-changelog

Initial public release of ley-line-open as the OSS substrate for the
ley-line stack. See `git log v0.1.0` for the initial-commit set.

[Unreleased]: https://github.com/agentic-research/ley-line-open/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/agentic-research/ley-line-open/releases/tag/v0.3.0
[clients/go/leyline-schema/v0.3.0]: https://github.com/agentic-research/ley-line-open/releases/tag/clients%2Fgo%2Fleyline-schema%2Fv0.3.0
[clients/go/leyline-schema/v0.2.3]: https://github.com/agentic-research/ley-line-open/releases/tag/clients%2Fgo%2Fleyline-schema%2Fv0.2.3
[clients/go/leyline-schema/v0.2.2]: https://github.com/agentic-research/ley-line-open/releases/tag/clients%2Fgo%2Fleyline-schema%2Fv0.2.2
[clients/go/leyline-schema/v0.2.1]: https://github.com/agentic-research/ley-line-open/releases/tag/clients%2Fgo%2Fleyline-schema%2Fv0.2.1
[0.2.0]: https://github.com/agentic-research/ley-line-open/releases/tag/v0.2.0
[0.1.1]: https://github.com/agentic-research/ley-line-open/releases/tag/v0.1.1
[0.1.0]: https://github.com/agentic-research/ley-line-open/releases/tag/v0.1.0
