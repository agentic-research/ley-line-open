Section: Changed

- **A write through a mount is answered before it is parsed** (bead
  `ley-line-open-18bfdd`, ADR-0050 W3). `close` waited for the parse and every
  table derived from it. It now waits for what makes the write accepted: the
  base check, one durable commit of the bytes and their `_tree` entry, and the
  file in the checkout. The projection follows, in one pass for whatever
  landed meanwhile. On Linux, one
  create waits 1.2 ms instead of 7 ms, and 32 writers that each create 8 files
  in a 20,000-file store finish in 0.19 s instead of 0.63 s. Nothing outside the daemon changes. A query, a
  published arena and a `propose` reply still cover every write accepted
  before them: a query that arrives while the projection is behind waits for
  it. A daemon killed in between projects what it owes when it starts again.
  In the library crates, `Proposal` gains `ahead`, `Accepted::store_root` is
  an `Option`, and `store_root::Verification` gains `Behind`, which
  `leyline verify-head` reports for the store of a daemon that was killed
  before it projected. `leyline rebuild` accepts such a store.
