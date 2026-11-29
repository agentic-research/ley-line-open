Section: Fixed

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
