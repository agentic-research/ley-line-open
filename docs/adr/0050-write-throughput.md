# ADR-0050 — Write throughput: touch only what changed, batch what waits, accept before projecting

**Status:** Proposed (2026-12-26). W1, W2, W3 and the host half of W4 are built; the guest half of W4
is not.
**Bead:** `ley-line-open-18bfdd` (group commit). Related: `b6c7ce` (parse after the reply), `98d0c3`
(one durable append), `b18099` and `be495a` (cost gates), `bf80bd` (the share's hop)
**Amends:** ADR-0042 P1 (a proposal may share its transaction), ADR-0041 (what a publish waits for),
ADR-0045 T3 (when the projection runs)

______________________________________________________________________

## Thesis

> A write costs what the repository costs, not what the write costs. Fix that first: it speeds up
> one agent writing one file at a time, which batching alone cannot. Then let writes that wait
> together land together, and let a write be accepted before its projection is built. All of it stays
> inside the daemon.

## The rule: nothing outside the daemon changes

Consumers (mache, cloister, an embedder) do not update for any step below.

| Surface | Stays as it is |
|---|---|
| `propose` | Same request, reply and refusals. The reply still means the rows are durable and a later query sees them |
| Projection tables | Same schema. A query never sees a projection older than the writes accepted before it arrived |
| Published arena | Always one state in which the projection matches the manifest, as ADR-0041 S2 step 3 checks |
| Checkout | Its files are written before the reply, as now |
| Mount | Same errnos. `fsync` still means durable; each file keeps its own base, merge and `ESTALE` |

A step that cannot keep a row of this table is not built.

## Evidence

Measured 2026-12-26 on Linux x86-64 (4 vCPU, a virtual disk), release build, small Go files, one
connection, WAL with `synchronous=FULL`, median of 5 (steps: median of 30), before W1. The numbers
after it are under W1. `cargo bench -p leyline-cli-lib --bench write_path` measures them again. macOS
is not measured here. Line numbers are those of v0.33.1.

**One proposal per file against one proposal of all of them** (`source_write::propose`, no checkout):

| Files written | 200-file store: separate / batch | 5,000-file store: separate / batch |
|---|---|---|
| 1 | 4.4 / 4.4 ms | 21 / 24 ms |
| 8 | 35 / 7.2 ms | 179 / 28 ms |
| 32 | 153 / 16 ms | 691 / 46 ms |
| 128 | 943 / 71 ms | 2,834 / 94 ms |

With `synchronous=OFF` the numbers do not improve, so on this disk the flush is not the cost. A bare
transaction that stores one blob and one manifest row durably takes about 0.06 ms here. On the
benchmark Mac one `F_FULLFSYNC` is 4 to 4.7 ms (`docs/benchmarks/2026-10-20-share-path.md`), so there
the flush is a real part of the cost too.

**Where one write goes, by store size:**

| Step | 200 files | 5,000 | 20,000 | Grows because |
|---|---|---|---|---|
| Before `BEGIN` | 0.6 ms | 7.3 ms | 27 ms | reads every file's stat pair and content hash (`cmd_parse.rs:1322`, `:1333`) |
| Tree sync | 0.1 ms | 1.6 ms | 5.3 ms | reads all of `_tree` (`tree_sync.rs:196`) |
| `storeRoot` | 1.5 ms | 7.8 ms | 23 ms | reads all of `_tree` and folds every directory (`store_root.rs:455`) |
| Parse and rows | 1.0 ms | 2.9 ms | 4.5 ms | counts the unresolved references over every reference (`cmd_parse.rs`, `unbound_facts`) |
| Commit, sidecars, head, indexes | 1.6 ms | 2.7 ms | 3.2 ms | |
| **Proposal** | **4.7 ms** | **22 ms** | **64 ms** | |
| Checkout, when there is one | 0.9 ms | 6.2 ms | 21 ms | reads all of `_tree` and all of `_checkout_index` (`checkout.rs:260`, `:269`) |

("Before `BEGIN`" is the measured interval less the checkout that preceded it.) At 20,000 files the
proposal and its checkout take about 84 ms, past the v1 bound of 50 ms before the guest adds
anything.

**Where writes cannot meet.** A batch forms only when requests overlap:

| Path | Requests in flight | |
|---|---|---|
| Guest share | one per run | `RemoteFs::call` holds a mutex across the exchange; libkrun's device has one worker thread and one request queue |
| Host FUSE | one per mount | fuser's session loop dispatches each request before reading the next |
| Host NFS, socket `propose` | many | each is its own task, and they meet at the writer lock |

So a queue at the writer, alone, helps several runs, NFS and socket clients. It does nothing for one
guest, however many processes write in it.

## Decision

### W1 — A write reads only the rows it touches

- A scoped pass reads the stat pair and content hash of the paths in its scope. A whole-tree pass
  still reads all.
- Tree sync and the checkout read `_tree` and `_checkout_index` for the paths in scope and, for a
  removed or renamed directory, what is under it, as a range of the primary key.
- A delete looks for emptied directories above the deleted file, not across the projection.
- The count of unresolved references (`Head.unboundFacts`) moves by what the written files changed. A
  whole-tree pass still counts every row.
- `storeRoot` is folded again only for the directories above a changed entry. The other directories'
  addresses are kept; the construction (`leyline/store-tree/v1`) and every address are unchanged.

**Where the addresses are kept.** In an in-memory database attached to the writer's own connection
(`store_root/cached.rs`), so that they cannot disagree with `_tree`:

| What could make them stale | What happens |
|---|---|
| Any statement on the connection that changes `_tree` | a temporary trigger records the path |
| A rollback | SQLite rolls them back with the rows |
| A commit that fails half way | the main database commits first, and an in-memory one has no write that can fail after it. Temporary tables would: they get a file when they outgrow the page cache |
| A commit by another connection | `PRAGMA data_version` has moved, and they are dropped |
| A whole-tree pass, or `_tree` made again | they are dropped |
| A restart | they end with the connection |

They are not in the database file, so no reader, snapshot or published arena has them. A whole-tree
pass and `leyline verify-head` keep the full fold, which shares no state with this one.

**What is left.** A directory's address covers its direct entries, so a write reads the length of each
directory above it: a directory of 5,000 files costs 5,000 rows per write in it. The first write after
a whole-tree pass folds every directory once.

This needs no decision and changes no behavior.

**Before and after** (`benches/write_path.rs`, the machine above, 2026-12-27; proposal / checkout):

| One write | 200 files | 5,000 | 20,000 |
|---|---|---|---|
| Create, before | 5.0 / 0.9 ms | 18.5 / 4.9 ms | 63.6 / 18.0 ms |
| Create, after | 5.9 / 0.8 ms | 5.0 / 0.8 ms | 5.3 / 0.7 ms |
| Edit, before | 4.7 / 0.8 ms | 18.6 / 4.6 ms | 62.8 / 17.1 ms |
| Edit, after | 5.4 / 0.6 ms | 5.5 / 0.9 ms | 5.1 / 0.7 ms |
| Delete, before | 3.9 / 0.4 ms | 28.0 / 4.4 ms | 108.3 / 18.3 ms |
| Delete, after | 3.5 / 0.3 ms | 4.2 / 0.4 ms | 4.2 / 0.4 ms |
| First write after a whole-tree pass, before | 7.6 / 0.8 ms | 29.3 / 4.9 ms | 68.5 / 17.5 ms |
| First write after a whole-tree pass, after | 10.4 / 1.0 ms | 11.9 / 1.0 ms | 24.0 / 1.1 ms |
| 128 creates, one proposal each, before | 790 ms | 3,148 ms | 11,761 ms |
| 128 creates, one proposal each, after | 721 ms | 884 ms | 736 ms |
| 128 creates in one proposal, after | 93 ms | 154 ms | 115 ms |

A store of 200 files gains nothing, and its first write after a whole-tree pass is slower by the cost
of making the tables. The last two rows are what W2 is for: a batch is still several times cheaper
than its members apart.

### W2 — Proposals that wait together share one pass

Writers queue. Whoever takes the writer lock leads: it takes everything queued, up to a bound, and
runs it as one transaction, one parse pass, one durable commit, one checkout pass and one publish
request. There is no timer. A batch is whatever arrived while the last one was committing, so a lone
writer waits for nothing.

- **Each proposal keeps its own outcome.** Members are checked in arrival order. A refused member
  leaves the batch and gets the refusal it gets today; the others are unaffected. A proposal of
  several paths is still all or nothing.
- **Members do not overlap.** A member that touches a path an earlier one touches, or a path above or
  below one, waits for the next batch. So does one whose name some filesystem folds onto another's
  (`Foo`, `foo`), whichever filesystem the checkout is on. One that waits holds its paths too, so
  proposals that overlap land in the order they came. A proposal based on bytes that an earlier one
  is about to store waits for them. In the next batch its base meets what the
  earlier one landed: two edits of one file merge or refuse exactly as they do today. A member under
  another tree root, or with another checkout, runs after the shared pass.
- **A failure of the shared pass is not shared.** The transaction rolls back and each member runs
  alone, so only the member at fault sees the error. A step that fails or panics after the commit is
  reported beside the result (`post_commit_error`) and never runs a member again.
- **One state.** Every member's reply carries the `storeRoot` of the batch. No state between members
  was ever durable or visible. The head advances once per batch.
- **Bounds.** At most 256 paths and 16 MiB in a batch, unless one proposal alone is larger.

It is built in `source_write/batch.rs`: `land` runs a batch, and `Queue` (one per `LiveDb`) forms it.
The daemon's `propose` op and every mount and share go through it.

**Before and after** (`benches/write_path.rs`, the machine above, 2026-12-27, median of three runs):
several threads each create 8 files, one after another, with the checkout. "In turn" takes the writer
once per proposal, as before.

| Writers at once | 200 files: in turn / queued | 20,000 files: in turn / queued |
|---|---|---|
| 1, all done | 46 / 42 ms | 57 / 54 ms |
| 8, all done | 432 / 158 ms | 431 / 187 ms |
| 32, all done | 1,579 / 326 ms | 1,681 / 488 ms |
| 8, median wait of one create | 52 / 20 ms | 52 / 23 ms |
| 32, median wait of one create | 191 / 40 ms | 205 / 62 ms |

**What a batch does not hide.** The equivalence takes for granted that the source directory holds no
edit the store has not taken up. A checkout pass can take one up, and in a batch the later members
are checked before it does, not after. They then land and the file is recorded as a conflict, where
one at a time they could be refused.

### W3 — A mount write is accepted before it is projected

Acceptance is what needs the writer: check the base, merge, store the blob, set the `_tree` entry and
commit durably. The projection is derived from those rows (ADR-0045), so it follows.

- **FLUSH answers after acceptance and the checkout's files**, not the projection. It is still durable:
  this does not weaken `close`.
- **`propose` waits for the projection as it did**, so its reply keeps its meaning. A batch with one
  such member is projected whole. It gains from W1 and W2.
- **What is owed is written with what is accepted.** The transaction that accepts a write names its
  paths in `_projection_behind`, a table private to the daemon. Whatever commits or rolls back, or
  crashes, the two agree.
- **Every parse pass takes in what is owed** and empties the table in its own transaction, whatever
  else it is for. It is over every owed path, also one whose bytes it has from elsewhere.
  `derived_from` and the head move only with a pass, so they are never stamped over a projection that
  is behind. Several writes are one pass; bytes written and replaced in between are never parsed.
- **The read barrier.** An operation that reads the projection reads one snapshot. If that snapshot is
  behind, it takes the writer, runs the pass and reads again before anything more is accepted. So it
  sees every write accepted before it arrived, and a stream of writes cannot put it off for ever. A
  mount reads `_tree` and the bytes, and does not wait. `read_source` waits: its reply names the
  `storeRoot`, which moves with the projection.
- **The publisher copies only a state in which the projection has caught up**, and refuses any other.
  It wakes on each landed write, so it is also what projects when nobody asks. There is no other
  thread and no timer.
- **Restart.** A daemon that finds paths owed projects them before it publishes or answers.
- **A file the projection cannot take gets a diagnostic**, as an unparseable one does. That now
  includes one the parser panics on, and one with more nodes than a file's ordinals can name, which
  both failed the whole pass. It also includes one nested more than 4,096 levels deep. The fold
  recurses, and overflowed its stack at a smaller depth than that, which ended the daemon. With the
  bytes accepted first, it would have ended every restart too.
- **Waiting is off the runtime.** A reader that waits for the writer gives its async worker away, since
  whoever holds the writer may be waiting for a task that needs one.

It is built in `behind.rs`; `LiveDb::projected` is the barrier.

The proposal this replaces numbered the writes and compared sequence numbers. The table says the same
thing with nothing to keep in step, and says which paths.

**What it does not promise.** The projection's own commit is not flushed: a power cut can lose it, and
the next start finds the paths still owed. If a pass cannot run at all (a full disk), a query fails
rather than answer from the old projection, and the mount goes on. `reparse` does not wait for the
owed paths: a whole one projects the tree as it is, so it is the way out where one of them cannot be
projected. `leyline verify-head` on the store of a daemon that was killed in between says that the
store is behind, and `leyline rebuild` projects what the store holds. A file that takes all the memory
there is while it is parsed still ends the daemon, now after its bytes are accepted: names of nodes
are paths, so their size grows with the square of the nesting.

Measured on Linux (`benches/write_path.rs`, release, one machine, a 200-file store: the range of three
runs; a 20,000-file store: one run). Each writer creates 8 files, through the queue in both columns.

| Writers | 200 files: projected first (W2) | 200 files: accepted first | 20,000 files: W2 | 20,000 files: accepted first |
|---|---|---|---|---|
| 1 | 50–56 ms | 9–14 ms | 60 ms | 11 ms |
| 8 | 169–198 ms | 50–64 ms | 271 ms | 75 ms |
| 32 | 357–436 ms | 161–190 ms | 627 ms | 187 ms |

One create by a lone writer waits 0.9–1.4 ms instead of about 7 ms; 1.6 ms while a publisher runs beside
it. In database steps, which do not vary, an accepted create is 680 against 6,925 for its projection,
the same at 50 files and at 1,000 (`tests/write_cost.rs`). It is not measured on macOS, where the
flush costs more, or through a guest.

### W4 — Requests overlap

A FUSE mount and a guest's share answered one request at a time, so W2 never saw two saves from one.

- **Host FUSE (built):** a request that lands something is answered from one of 16 workers, so the
  session thread reads the next one. Those are FLUSH and FSYNC of a file with staged bytes, RENAME,
  UNLINK, MKDIR, RMDIR, SYMLINK, and a mode or size set by path. The rest are answered at once, as
  before: reads, WRITE (staged), the FLUSH of a file only read, and build output, which never waits
  for the store.
- **Which requests may overlap is `StoreFs`'s rule, not the mount's** (`storefs/src/claims.rs`). Each
  asks what a path is and then acts on the answer, so each claims its paths and waits for the
  requests before it that claimed one of them. Two looks at a path never wait for each other; a
  RENAME or RMDIR claims everything under its paths too, and a listing with attributes each entry of
  its directory. A listing of names alone claims the directory and not what is in it, so one asked
  while a name in it changes to another may show both. Claims are granted in the order they were
  made, so none waits for ever and no two wait for each other. The host's NFS mount needed the rule
  already: its server runs each request as a task of its own on the daemon's runtime. A read of a
  path that is being changed still waits on the session thread, and so does what comes behind it.
- **A request that waits holds up no other work of the daemon.** Whoever has the writer may be waiting
  for a task of the runtime (an enrichment, for its language server), so a request waits for a claim,
  a handle or the writer off the runtime (`off_the_runtime`). Two of them parked on a runtime of two
  threads would otherwise stop the daemon.
- **A batch shares its checkout's flushes.** One pass wrote its files one by one, each with a flush of
  its bytes and one of its directory where the platform has no cheaper barrier (Linux), so a batch of
  32 flushed 65 times. It now stages every file, flushes them together, renames them and orders each
  directory once. The rule is as it was: bytes before the rename, the rename before the index row
  (`durable.rs`).
- **Guest share (not built):** the frame carries a request number, the daemon answers from a small pool
  and the worker completes requests in any order. The share's wire belongs to one release, so this
  breaks no consumer. It needs a patch to the vendored libkrun device, and the hypervisor gate.

This turns parallel work inside one mount (a formatter, `make -j`, several agents) into batches for
W2. Operations on one handle stay ordered by the handle's lock.

**One change a program can see.** A file made and opened a second time before its first save has two
writers. The second save was dropped and answered as done. It is now merged with the first or
answered `ESTALE`, as two edits of any other file are.

A daemon that stops does not wait for the workers. A request it cuts off was not answered, so nothing
was promised for it, and what it left half done is what a crash leaves.

Measured through a real FUSE mount on Linux (release build, the machine above, a 200-file store with
its checkout, the median of 7 runs, and of 3 with the slower flush). Each writer saves 8 files in a
directory of its own: create, write, `fsync`, close; or the same under another name, then a rename.
Both columns share the checkout's flushes. The disk here is virtual and its flush costs almost nothing,
so the last two columns add 5 ms to each `fsync` to show what a disk with a real one gains.

| Writers | Save | One at a time | Overlapping | One at a time, slow flush | Overlapping, slow flush |
|---|---|---|---|---|---|
| 1 | create | 16 ms | 23 ms | 199 ms | 188 ms |
| 8 | create | 88 ms | 52 ms | 1.24 s | 0.33 s |
| 32 | create | 372 ms | 142 ms | 4.74 s | 0.67 s |
| 1 | rename | 34 ms | 46 ms | 349 ms | 349 ms |
| 8 | rename | 204 ms | 118 ms | 2.39 s | 0.65 s |
| 32 | rename | 733 ms | 303 ms | 9.49 s | 1.33 s |

A lone writer gains nothing. Where the flush is nearly free it pays about 1 ms a file for waking a second
thread, on this virtual machine; the runs vary by as much. Not measured on macOS, whose host mount is
NFS by default.

**What a lone write still costs.** On Linux it flushes three times: the store's log, the file in the
checkout and that file's directory. macOS orders the last two with a barrier and flushes once. Taking
Linux to one would mean an index that trails the checkout and a rule for what a start does with a file
the crash left half written. Not proposed here.

## Order

| Step | Helps | Needs |
|---|---|---|
| W1 (built) | every write, a lone writer included | nothing |
| W2 (built) | several runs, NFS, socket clients | W1, so that a batch is not paying for the repository either |
| W3 (built) | every mount write, a lone writer included | W2's batching of the projection |
| W4 (host half built) | parallel writers in one mount | W2; the guest half needs Apple silicon to test |

Each step lands alone, with its before and after numbers at two store sizes.

## Owner decision, not needed for W1 to W4

**May `close` answer before the flush?** After W3 what remains of a mount write on macOS is mostly
one `F_FULLFSYNC`. Local filesystems do not flush at `close`; programs that need durability call
`fsync`. Answering `close` after an unflushed commit would survive a daemon crash and lose at most
the last moments on a power cut. It would change the rule that accepted means durable. Recommended:
keep the rule, and decide with W3's numbers in hand.

## Falsifiers

| # | Claim | Test |
|---|---|---|
| W1a | cost does not grow with the store | SQLite steps taken by one write differ by less than a tenth of the files added, at 50 and at 1,000 files, counted, not timed (`tests/write_cost.rs`) |
| W1b | the incremental root is the root | random creates, edits, deletes, renames, mode changes and rollbacks: the cached root equals the full fold after each (`store_root/cached.rs`). The same for the count of unresolved references (`cmd_parse/unbound.rs`) |
| W2a | a batch equals its members run in order | property test: the final rows, root, checkout and each outcome equal those of the same proposals run one at a time (`source_write/batch/tests.rs`) |
| W2b | a refusal is private | a stale member between two good ones: two land, one is `ESTALE` |
| W2c | a lone writer is not slowed | a batch of one takes the SQLite steps the proposal and its checkout take without a queue (`tests/write_cost.rs`) |
| W3a | no stale answer | a query sent after a FLUSH answered always sees that write; with the projection stalled, it waits (`behind/tests.rs`, and through a share in `storefs/src/daemon_tests.rs`) |
| W3b | an accepted write survives | kill the daemon between acceptance and projection: the bytes are there and the projection catches up before the first query (`behind/tests.rs`) |
| W3c | the arena is whole | no published image has a `derived_from` that differs from its `_tree` root, whatever is accepted while it is made (`behind/tests.rs`) |
| W3d | accepting first changes only when | property test: random proposals, some projected late, by a reader or by a restart, end with the rows, root, checkout and outcomes of the same proposals projected one by one, whatever is done to the source directory meanwhile, and with the rows of a cold parse (`behind/tests.rs`) |
| W4a | overlap changes no outcome | every pair of a save, rename, removal, creation, read and listing, the first stopped before or after its proposal lands while the second is asked: both answers and everything asked after them are those of one of the two orders (`storefs/src/overlap_tests.rs`) |
| W4b | a change that waits keeps no other request waiting | through the kernel, four changes that each wait for the other three all land, with reads and a listing answered in between (`storefs/tests/host_mount.rs`) |
| W4c | a request that waits leaves the runtime running | with the writer held, a rename, a save and a store of bytes, three requests that wait for each, and then a task, all begin on a runtime of two threads (`storefs/src/tests.rs`) |
| — | no consumer changes | the wire fixtures, `consumer_fixture_test.go` and the projection ABI tests pass unedited |

## Prior art

- **Jujutsu** (`docs/technical/concurrency.md`, `docs/working-copy.md`). An operation is
  content-addressed objects written without a lock, then one small pointer that makes it visible.
  Concurrent operations are not excluded; divergent ones are merged three ways from their common
  ancestor. Its index is derived and can be rebuilt (`jj debug reindex`). Many file writes become one
  operation, because jj records the working copy when the next command runs, not at each write.
  - *Taken:* the accepted record is small and everything else follows from it (W3). A burst is one
    unit of work (W2).
  - *Already here:* merging against what the author read, per file (ADR-0045 T5).
  - *Not taken:* jj never refuses; it records a conflict as a value for the user to resolve. A
    filesystem has no way to hand a program a conflicted file it did not write, so `ESTALE` stays.
    Nor is jj's lock-free head needed: one daemon owns one store in v1.
- **PostgreSQL** (`wal.sgml`). With `commit_delay` at zero, a group is the sessions that reach their
  flush while the previous flush runs, and at higher client counts that is enough. W2 has no timer for
  the same reason. Its asynchronous commit is the owner decision above: it can lose recent
  transactions, never corrupt.
- **RocksDB** (*Pipelined Write*). The writer at the head of the queue leads the group, and the log
  write is separated from applying it, so the next group's log write starts sooner. That is W2 and W3.
- **EdenFS** (`eden/fs/docs/Inodes.md`). A virtual filesystem over a source-control store keeps
  changed files in a local overlay, apart from the store's objects.
- **FUSE writeback cache** (`fuse-io.rst`). It would let the kernel absorb writes, but it assumes every
  change goes through that kernel, so another writer's change would be missed. Stays off.

## Not in scope

More than one daemon or host; recorded conflicts; a different database.
