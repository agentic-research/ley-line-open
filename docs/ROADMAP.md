# Roadmap — ley-line-open

This file states where LLO is going and in what order. Beads are the work ledger:
each line here names the bead that owns it, and a bead's acceptance criteria are
the definition of done. When a bead closes or the plan changes, update this file
in the same pull request.

Last updated: 2026-12-27, for the v0.33.1 release (cut from the
`integration` commit `9007e66c`).

## v1.0: single host, portable

**v1 is one daemon owning one store on one machine, the same on macOS and
Linux.** Agents work through an ordinary filesystem: a libkrun microVM over the
store-backed share (ADR-0044), or the host mount, which serves the same storefs
core (ADR-0045 T8). Multi-host stores come after v1.

Epic: `ley-line-open-b2e687`. It closes when every blocker below is closed, a
v1.0.0 tag is published with its crates on crates.io, and
`docs/COMPATIBILITY.md` states the semver promise for each frozen contract.

| v1 criterion | What it means | Beads |
|---|---|---|
| Portable, proven | The in-guest end-to-end test gates every release on Apple silicon (a manual run recorded as a per-tree receipt that tagging requires, `16a994`) and runs on Linux/KVM; the released macOS worker carries the hypervisor entitlement (`984acf`) | `5c2040` (`16a994`, `984acf` done in v0.21.0) |
| Stable contracts | The `propose` wire, the projection ABI (`_tree`, `_source`, `_parse_diagnostics`), execution/v1 and the share header are frozen under semver, with fixtures that fail on a breaking change; the governing ADRs have a decided status | `b70e44`, `10075e` |
| Write path for real workloads | Build output stays out of the store; bursts of authored writes commit as one batch; a write is acknowledged after one durable append; a guest write stays under 50 ms | `39998b`, `18bfdd`, `98d0c3` |
| Fail-closed authority | A run writes only inside its grant's write scope; a backend refuses a workspace it cannot serve | done: `204a94` in v0.26.0, `483134` in v0.30.0 |
| Installable | The crates publish to crates.io; a release is a tag, not a git revision | `c3e8c6`, `395e43` |
| Git compatible at the boundary | Real `git` (status, diff, commit, log, blame, push, fetch) behaves in an agent's working tree as in a plain clone; git object ids are an export-only identity domain | `cf8fdb` |
| Limits fixed or documented | Two writers on one NFS mount; `.git` in the mount | `5ec040`, `5ee38a` |

Out of v1: the remote or multi-host store (`a7b9d9`), blob-mapped guest reads
(`e0893c`) unless they prove a small change, construct-aware merge (`5ade64`).

## Order of work

**Now**
v0.34.0 is the next release. Its work:

- ADR-0046 Slice 1, the remainder (epic `e2c5ce`): the broker's path in the
  deployment configuration document, with `52c177`. Shipped in v0.32.0:
  `ExecutionService` owns the broker (`5308b7`): start order, tier and
  delivery checks, the cross-document rule, cancel of a starting run,
  failure teardown, drain and receipt assembly, with the hypervisor
  end-to-end test. A daemon started with `--connection-broker` serves a
  grant's connections and advertises `cloister/execution/v1/connections`; an
  embedder with no daemon gets the same through `Brokered` and the
  `Backend::start` connections argument (cloister's adoption:
  `cloister-f40a86`, `cloister-55424e`). Daemon spawns hand a child exactly
  the descriptors it names (`528525`, PR #598, `posix_spawn` with
  `POSIX_SPAWN_CLOEXEC_DEFAULT`), which closes the window in which a sibling
  can inherit a lifeline's write end. The release attaches the broker as
  `leyline-conn-broker-darwin-arm64` (`caa20b`). The broker binary
  (`52b5b3`), the loopback probe (`52deb4`) and the lifeline (`f963e6`,
  `62e3b1`) shipped in v0.31.0.
- ADR-0049 PR2 and PR3 (`52c177`), the daemons adopt the deployment
  configuration: each daemon is configured by one versioned document
  (`apiVersion` `config.leyline/v1`) with `--check-config` and
  `--print-config`; runtime `LEYLINE_*`/`LLO_*` configuration is removed;
  `configDigest` is recorded in `status`, the `RunReceipt` and
  `RunOutcome`; the sign helper adopts its document, which first gains the
  unix socket and per-caller resolve list the helper has; release binaries carry
  the NFS `mount`, so a release download can run the leyline-fs mount
  (consumers `cloister-55e6cd`, `cloister-0bc3d5`, `mache-0be425`). PR1, the
  specification, vectors, Python reference and the `leyline-runtime`
  library entry, shipped in v0.30.0.
- ADR-0048 (accepted, #573), its first slice: non-structural content gains an
  address and a hash domain (`projection-v14`, extraction epoch 8: `1b5f3c`,
  `8bcfa7`, `cdb2a3`, `81c06c`), with mache's adoption bead filed before it
  merges.
- Construct-level proposal merge, as design (`067487`): an ADR that keeps
  text at the interface and construct identity underneath (identity,
  conflict rule, wire payload, fallback). v0.31.0's line merge refuses
  touching edits (ADR-0045 T5 amendment); a construct merge is the intended
  successor that lets two edits to different functions on adjacent lines
  merge. Design only in v0.34.0; the implementation follows the ADR.
- Gap queue group C: `e6b1bb` (a service run with no wall-time ceiling),
  `ee5747` (cleanup checks `Cleaned` under the write lock), `73b3de` (the
  native tier refuses an argument holding NUL before spawn) and C3.
- Gap queue group D: `b1418f` (a per-run write bound on the run root).
  `dab663` and `dac894` shipped in v0.33.1.
- The follow-up gap queue (epic `ley-line-open-1262af`): every open design or
  correctness follow-up from the v0.26 to v0.29 releases is worked to zero, in
  groups whose files do not overlap. A pull request files a follow-up only for
  work outside its scope, and schedules it into this queue the same day.
  - **A (tooling, daemon, identity documents and Go): done** in v0.29.0
    (#558, #563, #564; see below).
  - **C (execution service).** Shipped in v0.30.0: `7a3109` (#566),
    `1022a8` and `483134` (#569), `9c6a8f` (#578), `9d75c9` (#580). Open for
    v0.34.0: `e6b1bb`, `ee5747`, `73b3de` and C3 (above), then `e32a50`
    (duplicate `workspaceInputs`), `e592ef` (cancel of a finished run),
    `f7bcb3` (a worker-event channel the guest cannot write) and `eea8e1` (a
    run's `GuestOutput` on the execution-daemon socket).
  - **D (image import and storage).** Shipped in v0.30.0: `38ff59` (#562),
    D1 (#568), `741388` (#571) and rootfs manifest v2 (#575: `4f08ea`,
    `faba8f`, `18a7a2`). Shipped in v0.33.1:
    `dab663`, `dac894`. Open for v0.34.0: `b1418f`.
  - **B (guest and libkrun).** Shipped in v0.30.0 (#577): `7410ec`,
    `d4b07f` and `f7f862`, argv and the environment reach the guest init in an
    exec config file (libkrun patch `0013`); `2594af`, init mounts only over a
    real directory (`0014`); and `7164ec`, a boot init refuses, or a guest
    that records no exit status, ends `Failed` with exit status 125 (`0015`,
    `0016`). Next: the loopback relay
    (`ebc78e`, `bb3395`, `156d83`, `b00ae3`), the evidence gaps (`eba800`,
    `3839c9`, `eb8d81`) and `eb3411`.
  - **E (parse and identity).** `cc56e6`, `0ed720`, `1e64c4`, `1e76ba`,
    `1b5f3c`, `fa9ec8`, `ff385b`, and ADR-0047 M3 (`ab2093`, breaking: the
    cloister issue is filed first).
  - Waiting for a Linux/KVM host: `381b1d` (guest UDP egress under TSI hijack
    on Linux). Until then Linux keeps TSI hijack off, and nothing claims Linux
    microVM evidence.
- For mache: `69305e`, `view(family, target, at)`. The daemon computes a
  restriction-addressed key for a derived view from a dependency predicate the
  consumer sends (names, import sites, a file), so a view is recomputed only
  when a row it read changes. `leyline-cache` (v0.25.0) holds the key
  construction; `1b4dee` reruns its measurement on the production identity
  (`node_hash` containers, the real fact tables) before the daemon operation
  claims a benefit. mache-6f92d0 is blocked on it. mache adopts
  `projection-v13` under mache-1e3d11.

**Next**
- `18bfdd` — group commit: writes that land close together become one proposal,
  one parse pass, one durable flush and one publish, with each file keeping its
  own base, merge and `ESTALE`. ADR-0050 (Proposed) measures the write path and
  orders the work. Built: a write's cost no longer grows with the repository
  (W1), proposals that wait for the writer together land in one pass (W2), a
  mount's write is accepted before it is projected (W3), and the requests of a
  host mount overlap (W4). Left is the guest half of W4, without which one
  guest's writers never wait together: it changes the share's frame and the
  vendored libkrun device, so it needs the hypervisor gate.
- `5c2040` — VM tests on Linux/KVM. Apple silicon is a manual release gate
  instead of CI (hosted macOS runners lack nested Hypervisor.framework):
  `task release:hypervisor:record` writes the receipt `tools/tag_release.sh`
  requires (`16a994`). The release ships `leyline-krun-worker-darwin-arm64`,
  ad-hoc signed with `com.apple.security.hypervisor`, and the microVM backend
  reports itself unavailable for a worker without it (`984acf`, `831bf1`).
  Developer ID signing and notarization follow.

**Measure, then cut operations**
- `be495a` — count operations per workload (FUSE requests, guest exits, socket
  round trips, flushes, bytes copied, parse passes) against the native minimum.
  Counts are deterministic, so `b18099`'s regression gate asserts on them as
  well as on timings, at two store sizes (per-write cost must not grow with the
  store).
- `b6c7ce` — parse after the reply: built as ADR-0050 W3 for a mount's write.
  A query still sees every write accepted before it. What is left is to measure
  the guest's write on Apple silicon (~17 ms after `98d0c3`), and the owner's
  decision ADR-0050 names, whether `close` may answer before the flush.
- `bf80bd` — collapse the worker-to-daemon hop on the share's hot path.

**Then**
- ADR-0047's remaining identity migrations, before the contract freeze because
  each moves a wire or projection identity: M3 run-id v2 (`ab2093`, scheduled in
  group E above; `derive_key`
  context `cloister/execution/v1/run-id/v2`, rendered `run-v2-…`; cloister
  derives it through the cas-ffi `leyline_derive_key` export that shipped in
  v0.26.0) and M4 rooted blob manifests (`58cf9a`). Each is one versioned
  bump; its mache or cloister issue is filed before its PR merges. M0, M1 and
  M2 shipped in v0.26.0 (see below).
- `b70e44`, `10075e` — the contract freeze, after the ADR status decisions.
- `cf8fdb` — the git conformance suite.
- `c3e8c6` — publish the crates in dependency order (unblocks `395e43`).
- `5ec040`, `5ee38a` — fix or document the host-mount limits.

## Performance

Measured on the shipped path (macOS 27.0.1, Apple M3 Max, APFS and a libkrun
guest only; `docs/benchmarks/2026-10-20-share-path.md`):

| Operation | VM share | APFS | Target |
|---|---|---|---|
| Small-file write in the guest | 17 ms on a quiet machine, 22 ms median of five interleaved runs (47 ms after `8c8ded`, ~15 s before) | 0.07 ms | < 50 ms (v1); `18bfdd` lands writes that wait together in one pass and answers a mount before the projection |
| Build-output write in the guest (`target/`, derived, `39998b`) | 7.06 ms (loaded machine, before `98d0c3`; an authored write measured 56.6 ms in the same run) | 0.41 ms | near APFS after `2354c3` (scratch inside the guest) |
| open, read, close | 200–280 µs | ~20 µs | within 2× of APFS after `e0893c` (post-v1) |
| `git status`, warm | 163–182 ms | 32–90 ms | |
| `rg`, warm | ~310 ms | ~60 ms | |

Each guest request crosses the worker-to-daemon share socket (120–280 µs); the
header encoding is not the cost. Re-run the benchmark on an idle machine before
quoting a single figure.

## Known limits (documented behavior today)

- Two writers through one host NFS mount are one client to the server. No edit
  is lost: the second save made from an older read is refused `ESTALE` and
  lands after a reload. Their disjoint edits do not merge; per-writer merging
  holds across separate sessions (the VM path) — `5ec040`.
- The store excludes `.git`, so git does not run inside the mount or the share —
  `5ee38a`.
- A load-driven pre-console stall: a macOS guest intermittently stalls before
  its program prints anything, and the stall fails closed as a timeout. The
  quiet-host rule for the release hypervisor gate mitigates it; the root cause
  is open — `c4480a`.
- The host NFS mount is refused on every macOS release below Sequoia 15.8, and
  on Tahoe below 26.7
  (Apple NFS-client CVE-2026-43686 and CVE-2026-84549; `2d49ce`).

## Design direction: one control plane, n data planes

Native filesystems are among the most optimized code there is, and every cost
LLO has paid sits where it deviates from them: no page cache, one flush per
write instead of a group-committed journal, semantic work on the write path,
O(volume) work on a write, build output through the store. The direction
(`d4f424`) is a control plane (the store of record: `storeRoot`, proposals,
merge, grants, projection) over several data planes that hold or serve the same
bytes, each with its own identity domain and an adapter that turns its writes
into proposals:

| Data plane | Addresses bytes by | Bead |
|---|---|---|
| Store-backed share | blob hash (BLAKE3) | shipped |
| Native copy-on-write checkout (APFS `clonefile`, Linux reflink or overlayfs), passthrough virtio-fs | path | `c739e3` |
| Scratch for derived paths | path, never stored | shipped (`39998b`); guest-local `2354c3` |
| `.git` object database served from the store (gix ODB backend) | git object id | `cf8fdb` |
| Object store (R2/S3), ordered by compare-and-swap | key | `a7b9d9` |

Identities never cross planes by inference: a mapping such as "blob X is git
object Y" is a row the control plane records and attests (ADR-0032). Git
compatibility is a boundary contract: internals are free, and the end state is
an ordinary repository to git, CI, review, editors and build tools.

## After v1

- **Remote and multi-host store** (`a7b9d9`): blobs in object storage, an ordered
  log advanced by compare-and-swap, every host a revalidating cache (prior art:
  Cursor's Continuity). The identity question comes first: which root is
  authoritative across hosts.
- **Blob-mapped guest reads** (`e0893c`): map immutable blobs, not paths, from
  shared memory on unified-memory hosts; revalidate by root or generation at open.
- **Merge gate for the shared tree** (`39c0fc`, `6bbeea`): a clean line merge can
  still break the build; the gate is the owner's design decision.
- **Upstream libkrun** (`10feaa`): submit LLO's twelve patches to
  containers/libkrun, on the owner's go-ahead.

## Shipped in v0.33.1 (2026-12-27)

The first published release since v0.32.0: v0.33.0 was never tagged, so its
changes ship here. The daemon wire stays `wire_format_major` 3;
`SCHEMA_VERSION` moves to 0.33.1 with the Go module
`clients/go/leyline-schema/v0.33.1`. These landed on `integration` without a
pull request.

| Commit | Change | Bead |
|---|---|---|
| `bbb23d12` | A daemon restart reopens `live.db` whatever the control block reads; only `--reset-arena` discards it | `b2e687` |
| `1bf46eae`, `97d58334` | A start keeps a grown arena's length; recovery from the arena replays no orphan write-ahead log | `b2e687` |
| `ea861e3a` | A native guest's hard link to a CAS file is denied, pinned by a test | `dab663` |
| `11b87368`, `e42a1990`, `9e3624cc` | The execution daemon sweeps a gone daemon's run directories and refuses a run below 1 GiB free | `dac894` |
| `c5cc6331` | `serde_json` 1.0.157 (RUSTSEC-2026-0649, 0650, 0659) | `b2e687` |
| `59731bfd`, `9007e66c` | A merged flush keeps the writer's own bytes, so a save no longer drops another writer's edit | `b2e687` |

## Shipped in v0.33.0 (2026-12-03; never tagged, published as v0.33.1)

A microVM service keeps state at `/data` and reaches its channels as guest
UNIX sockets; an embedder blocks on a run's end through `Brokered`; an issuer
authors and checks execution/v1 messages from JSON. The daemon wire stays
`wire_format_major` 3; `SCHEMA_VERSION` moves to 0.33.0 with the Go module
`clients/go/leyline-schema/v0.33.0`. `Backend::wait_outcome` replaces the
backends' inherent waits, and every resolved microVm `configDigest` changes.

| PR | Change | Bead |
|---|---|---|
| #617 | `execution-author` CLI (`spec`, `evidence`, `grant`, `catalog`); workspace runs after one daemon start; CLI traits in tool definitions; DSSE from detached signatures; small-order Ed25519 keys refused; credential-isolation v1 vectors reconciled; the CAS Wasm asset exports `leyline_cas_alloc`, `leyline_cas_free` and `leyline_partition_address`; curve25519-dalek 5.1.0 | `d820db`, `d13576`, `d7d914`, `cb98b9`, `7bc811`, `ce6da0`, `dbacd2`, `caa5d8` |
| #618 | confinement/v1 `guestState` (one operator-provisioned namespace at `/data`, one VM at a time) and §6 `guestPath` (a channel as a guest UNIX socket); libkrun patches `0017` and `0018`; nono's network fallback refused unless complete | `e0e595`, `db2172`, `416b14` |
| #619 | `execution-author grant` checks a grant's connections before signing | `bdb202` |
| #620 | `Backend::wait_outcome`: a blocking wait that ends a run through `Brokered` (broker drained, endpoint released, connections returned) | `bd90b4` |
| #621 | `backend.microVm.persistentStateRoot` in the execution deployment configuration | `94af9f` |
| #623 | Every `broker_control` test holds the shared serial lock, ending its Linux `Text file busy` flake | `fb9dc6` |
| #622 | `task clippy` lints test, bench and example code (`--all-targets`), so `task ci` lints every target on macOS and Linux | `559d54` |

## Shipped in v0.32.0 (2026-11-27)

The execution service serves a grant's connections through a per-run broker,
and the broker ships as a release asset. `Backend::start` takes a third
argument, `RunConnections`, which breaks `Backend` implementors; the daemon
wire stays `wire_format_major` 3 and `SCHEMA_VERSION` stays 0.31.0.

| PR | Change | Bead |
|---|---|---|
| #613 | `ExecutionService` owns the broker: start order, tier and delivery checks, the cross-document rule, cancel of a starting run, teardown, drain and receipt assembly; `execution-daemon --connection-broker <path>` advertises `cloister/execution/v1/connections`; `Brokered` for embedders; hypervisor end-to-end through the broker | `5308b7` |
| #598 | Every runtime child is spawned through `backends::spawn` and inherits exactly what it names (`posix_spawn` with `POSIX_SPAWN_CLOEXEC_DEFAULT` on macOS, `close_range` on Linux) | `528525` |
| #614 | The release attaches `leyline-conn-broker-darwin-arm64`, smoke-tested at staging | `caa20b` |

## Shipped in v0.31.0 (2026-11-23)

The daemon wire moves to `wire_format_major` 3 (`query` rows are
`QueryCell` lists), touching proposal edits conflict, and the workers and
the daemon take a lifeline; arenas do not re-parse (`projection-v13`).

| PR | Change | Bead |
|---|---|---|
| #593 | Wire major 3: `query` rows are lists of `QueryCell` unions in `columns` order, a short reply carries `truncation`, `QueryRequest.limit` is a `UInt32` refused with `limit_out_of_range` when out of range; `task schema:daemon-fixture-codec` round-trips every daemon fixture through `daemon.capnp` | `0a18bc`, `47d5c5` |
| — (landed by receipt) | `gix-merge` 0.24: touching edits conflict (ADR-0045 T5 amendment); `heapless` 0.8 out of the shipped closure; jj-lib 0.47.1, url 2.5.9 | `ed4736` |
| #591 | quinn-udp 0.5.16 for RUSTSEC-2026-0538 | `a76ea7` |
| #594 | `leyline-krun-worker` ends with its supervisor (`--lifeline-fd`); a starting microVM run can be cancelled | `f963e6` |
| #597 | `leyline-native-worker` ends with its supervisor (`--lifeline-fd 0`); a starting native run can be cancelled | `62e3b1` |
| #595, — (landed by receipt) | `leyline daemon --lifeline-fd N`: the daemon shuts down gracefully when its launcher dies; the output relay finishes onto `/dev/null` once the launcher's reader is gone | `f6b525` |
| #582 | The connection broker, `leyline-conn-broker` and `leyline_runtime::broker` (ADR-0046 Slice 1 S4, S5); nothing spawns it until `5308b7` | `52b5b3` |
| #589 | The loopback probe with the measured macOS table, and a macOS CI job for the broker (Slice 1 S11a) | `52deb4` |
| — (landed by receipt) | Work lands on `integration` through `task land:integration`, gated on the local `task ci` receipt; pull requests into `main` run the runner | `3a6beb` |
| #588 | The daemon writes its arena only at the absolute path it registered | `f68a3a` |
| #590 | A daemon whose state directory was removed shuts down at once | `f69da0` |
| #587 | `leyline-runtime` compiles on a downstream fresh resolve (ureq `NextTimeout`); `task deps:fresh-resolve-check` | `d4ba4b` |
| #596 | The pinned sccache runs its own server on port 4231 | `da5d77` |
| #592 | schema-bridge's generated header names the plugin | `016403` |

## Shipped in v0.30.0 (2026-11-13)

Images re-import (rootfs manifest v2 changes every rootfs digest), and a
writing grant names a `writeScope`; arenas do not re-parse
(`projection-v13`).

| PR | Change | Bead |
|---|---|---|
| #566 | A worker compares the confinement it will apply with the grant before the workload starts, on both tiers (`committed_confinement`); the applied policy is parsed from the digested bytes | `7a3109` |
| #577 | A microVM guest receives argv and environment byte for byte from an exec config file (libkrun patch `0013`); init mounts only over a real directory (`0014`); a run init refuses, or a guest that records no exit status, ends `Failed` with exit status 125 (`0015`, `0016`) | `7410ec`, `d4b07f`, `f7f862`, `2594af`, `7164ec` |
| #584 | `tar` 0.4.46 for GHSA-3pv8-6f4r-ffg2 (OCI layer PAX header desynchronization) | `184dbd` |
| #568 | Gap queue D1: a registry pull refuses a token realm or redirect to a non-public address and bounds every request's headers; CAS volume `hdiutil` runs are bounded, a crashed provider's partial image is cleaned and only its own image is used, and the real-`hdiutil` tests run in a recorded gate; an image with a regular file at a kernel mount point is refused at import; absolute tar entry names (Nix `dockerTools`) import from the image root; rustix 1.1.6 for RUSTSEC-2026-0486 | `b1c18d`, `167b29`, `1665c9`, `168a65`, `2aa5d3`, `cffbb5`, `d68536` |
| #562 | Gap queue D2: the per-run rootfs copy is built from the manifest, holding exactly the directories the files imply, each at `0755`, so a rootfs digest names one guest tree | `38ff59` |
| #575 | Rootfs manifest v2: directories with modes and symbolic links, canonical bytes only; `import-oci` keeps links by default; every image's rootfs digest changes | `4f08ea`, `faba8f`, `18a7a2` |
| #569 | The execution service opens a run's workspace shares and hands them to the backend; `WorkspaceGrant.writeScope`, enforced by the store-backed share | `1022a8`, `483134` |
| #571 | `--cas-volume` puts each run's rootfs on the case-sensitive volume | `741388` |
| #578 | A cancelled run is never recorded as a success; one terminal event per run | `9c6a8f` |
| #580 | Both tiers refuse the same unrepresentable environment, by name, before a worker exists | `9d75c9` |
| #581 | `leyline_runtime::artifacts::oci::Platform` exposes `import-oci`'s platform rule (`FromStr`, `admits`, `select`) | `370b41` |
| #574 | `cloister/connections/v1`, the connection broker's input document, with vectors and a Python reference (ADR-0046 Slice 1 S2) | `e9d940` |
| #576 | `RunGrant.connectionsDigest`/`connectionsDocument` and the `RunReceipt` connection fields; a grant with connections is refused at start until the broker lands (Slice 1 S3/S8) | `521deb` |
| #579, #583 | ADR-0049 accepted; `config.leyline/v1` specification, vectors, Python reference and the `leyline-runtime` library resolver (PR1) | `52c177` |
| #573 | ADR-0048 accepted: non-structural content | `1b5f3c` |
| #570 | The documentation matches the v0.29.0 code | `538c5a` |

## Shipped in v0.29.0 (2026-11-11)

Arenas re-parse: `projection-v13`, and a `projection-v12` arena is refused.

| PR | Change | Bead |
|---|---|---|
| #555 | A function used as a value records a `node_refs` row (`EXTRACTION_EPOCH` 6) | `a9ff82` |
| #556 | `leyline rootfs import-oci --from-registry name@sha256:…` pulls a digest-pinned image through the `--layout` verifier | `97b636` |
| #554 | A serve channel holds a connection that arrives before the workload listens, for at most 10 s (libkrun patch 0010) | `a915e3` |
| #560 | A case-sensitive CAS root: `leyline rootfs provision-cas`, `execution-daemon --cas-volume`, `ProvisionOutput.casRoot`; an image with two paths the CAS root would merge is refused by name | `ba86d3` |
| #561 | `projection-v13`: comments are `_ast` occurrences, and `nid` order is no longer document order (`EXTRACTION_EPOCH` 7) | `aa1634` |
| #557 | A microVM run's output reaches the in-process embedder, bounded and typed (`GuestOutput`, `RunOutcome`) | `a26ad0` |
| #559 | Every microVM guest has a bounded tmpfs `/tmp` (libkrun patch 0012) | `db5899` |
| #558 | Gap queue A1: the release bump, verifier and tagger read one schema surface; two cost tests assert counts, not wall time; the Go workflow runs on pull requests into `integration` | `a4946a`, `324f47`, `40300f`, `a4787a`, `b42256` |
| #563 | Gap queue A2: one daemon per control block (`<ctrl>.daemon-lock`); `--reset-arena` removes a crashed reset's staging file; read-only `query` refuses the temp database; a structured `executionError` on the daemon and MCP wire | `1d4003`, `b0800d`, `40594e`, `3befbc`, `765bd5`, `e347ae` |
| #564 | Gap queue A3: Go `sigma.ClaimOf` refuses a head digest v2 `Head`; `head.capnp` describes `unboundFacts` as the producer counts it; a `_tree` directory row with a `blob_hash` is refused; the rootfs digest has a known-answer vector | `a46711`, `cc2130`, `bbd7c8`, `39309e` |

## Shipped in v0.28.0 (2026-11-10)

| PR | Change | Bead |
|---|---|---|
| #546 | The documentation matches the v0.26.0 code | `a678c2` |
| #548 | ADR-0046 Q7: declared connections reach an unmodified microVM workload as TCP on guest loopback, in both directions (confinement/v1 §6 `guestPort`, libkrun patches 0010 and 0011); guest UDP, raw and packet sockets are refused; a declared channel that can't be built refuses the start; `publicEnvironment` keys are `[A-Z_][A-Z0-9_]*` and never `KRUN_…` (since #577 and `9d75c9`: any key an environment can hold, refused on every tier only when empty or holding `=` or NUL; never `KRUN_…` on the microVM tier; execution/v1 README "Public environment"); every executable is anchored at the guest's `/` | `be3711`, `bb2143`, `eb5e4e`, `fe130c` |
| #549 | `import-oci` drops and reports what a rootfs cannot carry (devices beneath kernel mounts, owner-unreadable files, dangling and kernel-mount links under `--symlinks resolve`) | `fe3d26`, `391965` |
| #550 | Read-only `query` reaches only listed virtual-table modules; sqlite-vec is registered before the reader pool opens | `a9be1f`, `07237c`, `a9d50a`, `3bf5dc` |
| #551 | Only the default instance binds `~/.mache/default.sock`, with no discovery symlinks; every daemon holds the `<ctrl>.lock` lease, and `--reset-arena` recovers a control block of another VERSION when nothing else holds it; signal handlers are installed before `daemon ready` | `e7459a`, `feabf4` |

## Shipped in v0.27.0 (2026-11-10)

| PR | Change | Bead |
|---|---|---|
| #540 | rusqlite 0.41, bundled SQLite 3.54.1 (RUSTSEC-2026-0459); a shim serves witchcraft's rusqlite 0.39 requirement from 0.41 | `6ef210` |
| #541 | `leyline rootfs import-oci`: a digest-pinned OCI image layout becomes a content-addressed execution rootfs | `7736ab` |
| #542 | libkrun patch 0009: with a port map, a TSI datagram socket carries replies only; guest-tools pins are fetched by digest | `0026d2`, `ae6b99` |
| #543 | No RustSec vulnerability in `rs/Cargo.lock`; `task audit` (`cargo deny`, `deny.toml`) runs in `task ci` | `3adcf7`, `643a35` |
| #544 | An OCI-imported rootfs boots in a libkrun guest; a receipt's `inputRoots` names the rootfs first; a replayed start never rewrites a receipt | `68a55d`, `799fbc` |

## Shipped in v0.21.1 to v0.26.0

| Release | Change | Bead |
|---|---|---|
| v0.21.1 | The native tier refuses a run whose grant names a Graph workspace; execution/v1 conformance matrix across native nono and libkrun | `204a94` (part), `f8ebcf` |
| v0.22.0 | `projection-v8` retires `capnp_blobs`/`_ast_blob`; `projection-v9` interns `node_child` into `node_edge` | `f30fdf`, `9b7d28` |
| v0.23.0 | `status` reports `source_root`; Go types for `read_source` and `propose`; `mount` builds NFS without FUSE | `246526`, `247489`, `9d4712` |
| v0.24.0 | `projection-v10` (occurrence tables point at `node_content` by `content_id`); head digest v2 | `738dd9`, `b68fa6` |
| v0.25.0 | Root absence is stated, never zero; arena-local nids leave the wire; `leyline-cache`; ADR-0047 accepted | `80f037`, `754aa1`, `619a99` |
| v0.26.0 | ADR-0047 M0 (axiom suite, `Ref<D>`, locator newtypes, cas-ffi `leyline_derive_key`), M1 (parser-free `storeRoot`, head digest v3, `projection-v11`, wire format major 2) and M2 (keyed `node_hash` merkle-ast-v3, `lang`/`raw_kind` per occurrence, `projection-v12`); verify-on-read for `source_blobs`; MCP serves only advertised, granted tools; read-only `query`; `workspaceUnserved` | `10d71a`, `12e252`, `73c6ee`, `73add7`, `b5d354`, `12d305`, `851a65`, `b7e9a3`, `204a94` |

## Shipped in v0.21.0 (crates not published)

| PR | Change | Bead |
|---|---|---|
| #470 | Git-shaped store and three-way merge (ADR-0045) | `bb8aa6` |
| #471 | Vendored libkrun v1.19.6; CI checks the vendored tree | `397fa6`, `396d77` |
| #472 | A workspace grant claiming a generation is refused | `39abfa` |
| #473 | The host FUSE/NFS mount serves storefs; macOS NFS version gate | `3e73dc`, `53d701` |
| #474 | `leyline-sheaf` is an optional, default-on feature | `39e239` |
| #475 | The share header is Cap'n Proto; the shipped share path is benchmarked | `39d3a4` |
| #476 | The microVM worker is its own unpublished crate | `395e43` (open on `c3e8c6`) |
| #477 | The guest clock comes from the host (libkrun patch 0007) | `f8138d` |
| #478 | A proposal costs one coalesced publish, not O(store); arena growth fails closed | `8c8ded` |
| #479 | A host NFS save agrees with every read it may have been made from | `4a8953` |
| #480 | The guest-listener probe is event-driven | `bbfa52` |
| #482 | A proposal's one full flush is its `live.db` commit; the checkout and head writes are ordered | `98d0c3` |
| #483 | Derived paths (build output, tool state, macOS metadata) live in per-run scratch, never in the store | `39998b`, `8d6a8a` |
