Section: Changed

- **credential-isolation/v1 says what a proxied call does around the
  injection** (bead `ley-line-open-ce6da0`, cloister's asks 10 to 15 and 23). A
  proxy follows no redirect. No strategy sends an upstream the lease, `Host`,
  or a field of the caller's connection; the page had said so of `passthrough`
  alone. When a proxy injects its own credential it forwards no `Cookie`,
  `DPoP` or `X-Harness-Authorization` and returns no `Set-Cookie`; under
  `passthrough` all pass. It reads at most 4 MiB of a request body, one bound
  for every service, and answers 413 past it. Its own 400 and 413 have named
  bodies and no receipt, and Shape U carries none of the upstream's headers. A
  receipt is emitted when the upstream answers, so an answer with no
  `Content-Length` records -1, and a call whose caller left first is recorded
  with status 0 rather than not at all. A malformed path is the 404 an
  undeclared service gets, and an empty `bodyField` body is an empty object.
  The new `proxied-calls.json` pins 22 calls.
- **The receipt's header is `Credential-Isolation-Receipt`**, the base64url of
  the receipt's ten fields. v1 had named it `Interlace-Receipt` with no
  encoding, and Interlace uses that name for a signed receipt over the response
  body, which a proxy that streams cannot send. A proxy now sends no
  `Interlace-Receipt`. Re-vendor `reserved-response-headers.json` and
  `receipt-commitment.json`: the reserved set grew by one name, `Set-Cookie`
  moved to `proxied-calls.json`, and `Transfer-Encoding`, which ends at each
  connection, left the pass-through case.
