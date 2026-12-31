# Wire — receipt commitment

The audit receipt a `cloister/credential-isolation/v1` proxy MUST emit
for every call it makes to an upstream (success OR upstream error). Pinned by the route
handler's `ProxyCallReceipt` interface
(`src/routes/vault-proxy.ts:501`).

This document specifies the credential-isolation commitment: the ten
fields, the SHA-256 over them, and the `Credential-Isolation-Receipt`
header that carries them. It does not specify a receipt signature or a
chain over receipts; v1 leaves both unspecified, and no vector pins them.
Interlace 0.1.0 §4 defines a separate receipt-chain protocol, which this
commitment does not claim to follow.

## Receipt shape

Each receipt is exactly these ten fields:

| Field | Type | Source | Notes |
|---|---|---|---|
| `capability` | string (constant) | literal | Always `"cloister/credential-isolation/v1"` — pins the receipt to this spec version |
| `peerFp` | string (64-hex sha256) | `VerifiedLease.peerFp` | The verified caller's cert fingerprint; matches the `subjectFp` the credential was stored under |
| `service` | string | parsed from URL | Logical service name (e.g. `"openai"`); MUST NOT include slashes |
| `upstreamStatus` | integer | upstream `Response.status` | Whatever the upstream returned (200, 4xx, 5xx) — including connection-failed proxied as 502. 0 when no answer is known: the proxy failed after its gates and cannot tell whether the request was sent, or the caller went away before the upstream answered |
| `upstreamUrlPath` | string | parsed from URL | Everything after `<service>/` including leading slash; query string is **dropped** to avoid leaking caller-controlled bytes |
| `requestSizeBytes` | integer | content-length of incoming body | 0 for GET/HEAD; for POST/PUT/PATCH the body's serialized size |
| `responseSizeBytes` | integer | `Content-Length` of the upstream's answer | The size the upstream declared for the body the proxy returns. -1 when it declared none, as for a chunked answer or a stream, even one that turns out empty. 0 when no body of the upstream's can follow: an answer to `HEAD`, a 204 or a 304, whatever length it declares, or one that became Shape U. The method, the status and the headers decide it, since the receipt is complete before a body starts |
| `wallClockMs` | integer | route handler timing | Total proxy-call duration from inbound parse to outbound emit, in ms |
| `tsMs` | integer (unix ms) | `Date.now()` at emit | Receipt emission timestamp |
| `nonceHex` | string (32-hex) | random 16 bytes | Per-receipt nonce; included in the commitment |

## Canonical encoding

The credential-isolation commitment is SHA-256 of the ten fields in the
order listed above, UTF-8 encoded with one LF (0x0A) between fields and
no final LF. Integers use plain decimal, -1 as `-1`. The fingerprint and nonce use
lowercase hexadecimal. The service and percent-encoded path contain no
literal line breaks. The capability tag is the first field and separates
this commitment from other capabilities.

The `Credential-Isolation-Receipt` header is the base64url of those bytes,
without padding (`proxy-envelope.md`, "Response"). Only an answer the proxy
returns as the upstream's carries it. An error the proxy writes never does,
so that its headers say no more than its status.

See `test-vectors/receipt-commitment.json` for the exact input bytes, the
expected digest and the header.

## What receipts MUST NOT carry

Pinned by the no-leak Phase 5 tests (`test/routes/vault-proxy.test.ts`
scenario 2 + scenario 5 + scenario 7):

- **Credential value** (any encoding, any field, any nested location)
- **Request body bytes** (request size is captured; bytes are not)
- **Response body bytes** (response size is captured; bytes are not)
- **Query string** (caller-controlled; could carry secrets or
  enumeration-oracle inputs)
- **Stored allowedSubs list** (revealing the glob list would leak
  authorization shape across peers)
- **Upstream URL fragment** (also caller-controllable)
- **Request or response headers** (other than the metadata derived
  above — the literal header values never appear)

A v2 implementation that adds any field MUST verify its disclosure
under the "what an adversarial caller can correlate across many
receipts" test before shipping.

## What receipts MUST commit to

This commitment names the local credential-isolation receipt fields.
Interlace's receipt chain has its own wire format and hash input.

The `nonceHex` field is what makes two otherwise-identical receipts
(same peer, same service, same status, same sizes, same ms) produce
distinct hashes — so an attacker who replays an exact request cannot
collapse two chain entries into one.

## Emission ordering

A receipt is emitted **exactly once for each call that sent the upstream a
request, or may have**, whatever came of it, and for no other:

- Success (upstream 2xx) → one receipt with `upstreamStatus`=that 2xx
- Upstream 4xx/5xx → one receipt with the upstream status
- Constant-shape 404 (no credential / unauthorized) → **no receipt**
  (the request never reached the upstream; emitting a receipt would
  leak the existence-vs-authorization distinction)
- Lease verification failure (401) → **no receipt** (no verified peerFp
  to attribute to)
- Rate limit 429 → **no receipt** (the request was rejected pre-proxy)
- A request the proxy cannot serve, 400 or 413 → **no receipt** (the
  request never reached the upstream)
- The proxy's own 503, with no lease verifier or no credential store to ask →
  **no receipt** (the same)
- The caller goes away before the upstream answers → one receipt with
  `upstreamStatus` 0. The credential was used and the upstream may have acted
  on the request, so a caller must not be able to avoid the record by hanging
  up.
- The caller goes away while the body is relayed → the receipt already
  emitted, and no second one

The emit happens when the upstream's status and headers arrive, or its
request fails, in the same event-loop turn as the response is returned to
the caller, so before the body is relayed. For a caller that went away
first, it happens when the proxy stops its request to the upstream.
Conformant implementations MUST NOT batch or defer emission beyond that —
silence-is-evidence (ADR-0007 §13.2) breaks otherwise.

## Cross-implementation byte-equality

Two implementations are conformant on receipts iff: given the same
sequence of (request, upstream-response) pairs, they emit a
byte-equal sequence of canonical receipt strings.

The conformance suite verifies this encoding against the checked-in vectors.
