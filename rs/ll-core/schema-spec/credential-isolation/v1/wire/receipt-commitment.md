# Wire — receipt commitment

The audit receipt a `cloister/credential-isolation/v1` proxy MUST emit
for every proxy call (success OR upstream error). Pinned by the route
handler's `ProxyCallReceipt` interface
(`src/routes/vault-proxy.ts:501`).

This document specifies the credential-isolation commitment: the ten
fields and the SHA-256 over them. It does not specify a receipt
signature, a chain over receipts, or the encoding of the
`Interlace-Receipt` response header; v1 leaves all three unspecified,
and no vector pins them. Interlace 0.1.0 §4 defines a separate
receipt-chain protocol, which this commitment does not claim to follow.

## Receipt shape

Each receipt is exactly these ten fields:

| Field | Type | Source | Notes |
|---|---|---|---|
| `capability` | string (constant) | literal | Always `"cloister/credential-isolation/v1"` — pins the receipt to this spec version |
| `peerFp` | string (64-hex sha256) | `VerifiedLease.peerFp` | The verified caller's cert fingerprint; matches the `subjectFp` the credential was stored under |
| `service` | string | parsed from URL | Logical service name (e.g. `"openai"`); MUST NOT include slashes |
| `upstreamStatus` | integer | upstream `Response.status` | Whatever the upstream returned (200, 4xx, 5xx) — including connection-failed proxied as 502 |
| `upstreamUrlPath` | string | parsed from URL | Everything after `<service>/` including leading slash; query string is **dropped** to avoid leaking caller-controlled bytes |
| `requestSizeBytes` | integer | content-length of incoming body | 0 for GET/HEAD; for POST/PUT/PATCH the body's serialized size |
| `responseSizeBytes` | integer | content-length of upstream response body | The proxied response size; 0 on error paths that returned no body |
| `wallClockMs` | integer | route handler timing | Total proxy-call duration from inbound parse to outbound emit, in ms |
| `tsMs` | integer (unix ms) | `Date.now()` at emit | Receipt emission timestamp |
| `nonceHex` | string (32-hex) | random 16 bytes | Per-receipt nonce; included in the commitment |

## Canonical encoding

The credential-isolation commitment is SHA-256 of the ten fields in the
order listed above, UTF-8 encoded with one LF (0x0A) between fields and
no final LF. Integers use plain decimal. The fingerprint and nonce use
lowercase hexadecimal. The service and percent-encoded path contain no
literal line breaks. The capability tag is the first field and separates
this commitment from other capabilities.

See `test-vectors/receipt-commitment.json` for the exact input bytes and expected
digest.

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

Receipts are emitted **exactly once per `POST /vault/proxy/...`
request**, regardless of outcome:

- Success (upstream 2xx) → one receipt with `upstreamStatus`=that 2xx
- Upstream 4xx/5xx → one receipt with the upstream status
- Constant-shape 404 (no credential / unauthorized) → **no receipt**
  (the request never reached the upstream; emitting a receipt would
  leak the existence-vs-authorization distinction)
- Lease verification failure (401) → **no receipt** (no verified peerFp
  to attribute to)
- Rate limit 429 → **no receipt** (the request was rejected pre-proxy)

The emit happens **after** the upstream call completes, in the same
event-loop turn as the response is returned to the caller. Conformant
implementations MUST NOT batch or defer emission beyond the request's
lifetime — silence-is-evidence (ADR-0007 §13.2) breaks otherwise.

## Cross-implementation byte-equality

Two implementations are conformant on receipts iff: given the same
sequence of (request, upstream-response) pairs, they emit a
byte-equal sequence of canonical receipt strings.

The conformance suite verifies this encoding against the checked-in vectors.
