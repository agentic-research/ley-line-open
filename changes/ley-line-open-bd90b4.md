Section: Added

- **`Backend::wait_outcome`: a blocking wait for a run's end, through
  `Brokered` too** (bead `ley-line-open-bd90b4`, for cloister-f40a86). An
  embedder with no `ExecutionService` can now block until a run ends and get
  its `RunOutcome`. Called on `Brokered`, the run's broker is drained and
  stopped, its endpoints released and its connections carried in the outcome
  before the call returns. A broker that ends under the live run ends the
  wait with the run failed; a `cancel` from another thread ends it with the
  run cancelled (`cancelled`) and its connections. The libkrun and native
  backends implement it; a backend that does not refuses by name
  (`unsupportedBackend`).
