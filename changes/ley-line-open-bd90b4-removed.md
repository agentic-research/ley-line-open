Section: Breaking

- **`KrunWorkerBackend::wait_for_outcome`, `KrunWorkerBackend::wait_for_completion`
  and `NativeWorkerBackend::wait_for_completion` are removed** (bead
  `ley-line-open-bd90b4`). Use `Backend::wait_outcome(run_id)`, which returns
  the `RunOutcome` (`.status` for what `wait_for_completion` returned). Waiting
  on a backend inside `Brokered` through `Brokered::inner()` consumed the
  completion before the broker layer saw it, leaving the broker running and
  the endpoint registered; wait on the `Brokered` itself.
