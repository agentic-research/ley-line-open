Section: Changed

- **Proposals that wait for the writer together land in one pass** (bead
  `ley-line-open-18bfdd`, ADR-0050 W2). Each proposal ran its own transaction,
  parse pass, durable commit and checkout pass, one after another. Now whoever
  takes the writer carries what has queued by then, up to 256 paths or 16 MiB,
  through one of each. There is no timer, so a lone writer waits for nothing.
  On Linux, 32 writers that each create 8 files in a 20,000-file store finish
  in 0.49 s instead of 1.68 s, and one create waits 62 ms instead of 205 ms.
  Each proposal is still checked on its own and answered its own outcome;
  proposals that touch the same path, or one above or below it, still land one
  after the other in the order they came. Proposals that land together answer
  the same `storeRoot`. No request, reply, refusal, table or errno changes. In
  the storefs crate, `Store` gains a provided `propose`.
