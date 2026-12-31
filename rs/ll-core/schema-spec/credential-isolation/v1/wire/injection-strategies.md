# Wire — injection strategies

The strategies a `cloister/credential-isolation/v1` proxy MUST support,
with their wire shapes — five that inject a stored credential, plus
`passthrough` (ADR-0040 amendment) which injects **none** and forwards the
caller's own auth for audit. Pinned by the route handler's discriminated-union
`InjectionStrategy` type (`src/routes/vault-proxy.ts:19`).

The strategy is declared per-service in the substrate's manifest. The
caller does NOT pick the strategy; the operator binds one per service
at deploy time. The credential bytes are stored separately
(`putCredential` time) and never appear in the request body or URL.

## Discriminated union shape

Each strategy is one variant of:

```
InjectionStrategy =
  | { kind: "authorizationBearer" }
  | { kind: "authorizationBasic" }
  | { kind: "headerNamed", name: string }
  | { kind: "queryParam",  name: string }
  | { kind: "bodyField",   path:  string }
  | { kind: "passthrough" }
```

A second implementation MUST emit byte-equal upstream requests for
every (strategy, input request) pair.

## Strategy details

### `authorizationBearer`

Sets `Authorization: Bearer <credential>` on the upstream request.
Any existing `Authorization` header on the incoming request is
**dropped**. Most common for modern API-key shapes.

```
Upstream-Authorization: Bearer <credential-bytes-verbatim>
```

The credential bytes are appended after a single ASCII space; no
encoding, no quoting. Operators MUST ensure the stored credential
does not contain CR/LF.

### `authorizationBasic`

Sets `Authorization: Basic base64(<username>:<credential>)` on the
upstream request. Username defaults to the service name when the
stored credential lacks an explicit `storedUsername`.

```
Upstream-Authorization: Basic <base64(username + ":" + credential)>
```

Base64 is RFC 4648 §4 (standard alphabet, padded). Empty usernames
are permitted (`base64(":" + credential)`); operators may use this
for token-only Basic auth.

### `headerNamed`

Sets an arbitrary named header to the credential bytes verbatim. The
header name is declared in the manifest config (`name`).

```
Upstream-<name>: <credential-bytes-verbatim>
```

Header name MUST match RFC 7230 `tchar` grammar
(`/^[!#$%&'*+\-.^_\`|~0-9A-Za-z]+$/`) — enforced at manifest-load
time. Examples: `X-API-Key`, `Apikey`, `X-Anthropic-Api-Key`.

### `queryParam`

Appends the credential as a query parameter to the upstream URL. The
parameter name is declared in the manifest config (`name`).

```
Upstream-URL: <base>/<path>?<existing-query>&<name>=<urlencode(credential)>
```

Encode the parameter name and credential value as UTF-8 components using
the `encodeURIComponent` character set. Preserve the existing query bytes and
append the credential pair even when the query already contains the same
name. Choose this strategy only for services that accept the resulting
duplicate-parameter semantics.

### `bodyField`

Injects the credential into a JSON body field. The path is a
dot-separated path into the JSON document (e.g. `"auth.api_key"`).
The body decides, whatever `Content-Type` says: a body that is not a JSON
object is refused with a 400 (`error-responses.md`), and so is a `GET` or a
`HEAD`, which has no body to carry the credential. An empty body is an empty
object.

```
Upstream body: parse JSON → set path to credential → re-serialize
```

Path traversal:
- `"api_key"` → top-level field
- `"auth.api_key"` → nested object; intermediate objects are created if missing
- Empty path segments (`"auth..api_key"`) are rejected at manifest-load time

Serialize the resulting JSON compactly, with object keys sorted
lexicographically by UTF-16 code unit at every depth. Preserve array
order and unrelated JSON values. Emit strings as UTF-8, escaping as in
JSON.stringify. Emit every number as JSON.stringify emits an
ECMAScript Number: the shortest decimal that round-trips the double the
literal names, so `1.0` becomes `1`, `1e2` becomes `100`, `-0.0` becomes
`0` and `1E-7` becomes `1e-7`. Refuse a body that holds an integer literal
outside ±(2^53 − 1), which no double carries exactly, rather than send the
upstream a different number than the caller wrote. A literal beyond the
double range becomes `null`, as JSON.stringify writes an infinity. The
injection fixtures and `test-vectors/body-field-numbers.json` pin body
bytes for the cases they cover.

### `passthrough` (ADR-0040 amendment — audit, not custody)

The odd one out: it injects **nothing**. The proxy forwards the caller's
**own** request + auth headers to the upstream and emits the receipt, looking
up no stored credential. It runs after the lease + service-declaration +
`allowedSubs` gates, so cloister's access control still applies, but the
upstream credential is the caller's, not the vault's.

- **Use case:** OAuth-subscription harnesses (Claude Code Max) where there is
  no key to vault. cloister provides **audit** (receipts), not custody.
- **Lease hygiene (MUST):** the lease reaches no upstream, under this strategy
  as under every other (`proxy-envelope.md`, "The upstream request"). A
  harness's own `Authorization`, whose name the lease holds on the inbound hop,
  is carried in `X-Harness-Authorization` and restored to `Authorization`
  before forwarding.
- **No credential-required 404:** the `storedCredential === null → 404` gate is
  skipped for this kind (there is intentionally no stored credential).

## Closed-by-design

Adding a further strategy is a spec extension (new v1.x or v2). v1
implementations MUST reject manifests declaring unknown strategy
kinds at load time, not at request time. `passthrough` was added by the
ADR-0040 amendment (2026-07-07) as the audit/no-injection variant.

## What strategies do NOT cover

- **Multi-credential injection** — one strategy, one credential, one
  service. A service needing two credentials (e.g. API key + secret)
  declares two services and the skill calls both.
- **OAuth flows** — strategies inject a credential the proxy already
  holds. Acquiring tokens (refresh, exchange, device-flow) is the
  responsibility of whichever process populated the vault. v1 does
  not define a refresh hook.
- **Per-request mutation** — the credential is the same for every
  request to a given `(peerFp, service)` row. Per-request signatures
  (e.g. AWS SigV4) are a v2 surface.
