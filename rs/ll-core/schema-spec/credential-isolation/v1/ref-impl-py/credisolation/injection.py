"""The five credential-injection strategies.

Each strategy takes (skill_request, credential_value, strategy_param) and
returns the upstream request shape: (upstream_url, upstream_headers,
upstream_body). The proxy materializes that into a real outbound request.

Per cloister-spec/credential-isolation/v1/README.md §"Injection strategies":

| Strategy | Wire transformation |
|---|---|
| authorizationBearer | adds `Authorization: Bearer <secret>` |
| authorizationBasic  | adds `Authorization: Basic <b64(user:secret)>` |
| headerNamed         | adds `<name>: <secret>` |
| queryParam          | appends `?<name>=<urlencoded(secret)>` |
| bodyField           | sets JSON body field at JSONPath to <secret> |

The union is closed. New strategies require a spec extension + a new
conformance vector. No raw shell-out or arbitrary template strategy ever.
"""

from __future__ import annotations

import base64
import json
import urllib.parse
from dataclasses import dataclass


@dataclass(frozen=True)
class SkillRequest:
    """Inputs the skill produced — what the caller sent through cloister."""
    method: str
    upstream_path: str   # e.g. "v1/chat/completions" — no leading slash
    query: str           # raw query string ("a=1&b=2") or "" if none
    headers: dict[str, str]
    body: str            # request body as a UTF-8 string (may be "")


@dataclass(frozen=True)
class UpstreamRequest:
    """Outputs the proxy will send to upstream."""
    method: str
    url: str             # full upstream URL with any added query params
    headers: dict[str, str]
    body: str


def _join_upstream(base_url: str, path: str, query: str) -> str:
    """Join upstream base + path + query into a full URL.

    base_url comes from manifest (e.g. "https://api.openai.com"); path
    is the per-call upstream path (e.g. "v1/chat/completions"). We
    explicitly DO NOT use urljoin — its leading-slash behavior is
    surprising and we want the spec to be operational, not heuristic.
    """
    base = base_url.rstrip("/")
    p = path.lstrip("/")
    sep = "?" if query else ""
    return f"{base}/{p}{sep}{query}"


def _with_header(headers: dict[str, str], name: str, value: str) -> dict[str, str]:
    """`headers` with `name` set, in place of any the caller sent under that
    name in any case."""
    kept = {n: v for n, v in headers.items() if n.lower() != name.lower()}
    return {**kept, name: value}


# ── strategy: authorizationBearer ───────────────────────────────────────

def inject_authorization_bearer(
    req: SkillRequest, credential: str, upstream_base: str,
) -> UpstreamRequest:
    """Adds `Authorization: Bearer <secret>` to the outbound headers."""
    headers = _with_header(req.headers, "Authorization", f"Bearer {credential}")
    return UpstreamRequest(
        method=req.method,
        url=_join_upstream(upstream_base, req.upstream_path, req.query),
        headers=headers,
        body=req.body,
    )


# ── strategy: authorizationBasic ────────────────────────────────────────

def inject_authorization_basic(
    req: SkillRequest, credential: str, upstream_base: str,
    *, basic_user: str,
) -> UpstreamRequest:
    """Adds `Authorization: Basic <b64(user:secret)>`.

    `basic_user` comes from credential metadata; the credential itself is
    the password half. base64 is standard b64 with padding per RFC 7617.
    """
    raw = f"{basic_user}:{credential}".encode("utf-8")
    b64 = base64.b64encode(raw).decode("ascii")
    headers = _with_header(req.headers, "Authorization", f"Basic {b64}")
    return UpstreamRequest(
        method=req.method,
        url=_join_upstream(upstream_base, req.upstream_path, req.query),
        headers=headers,
        body=req.body,
    )


# ── strategy: headerNamed ───────────────────────────────────────────────

def inject_header_named(
    req: SkillRequest, credential: str, upstream_base: str,
    *, header_name: str,
) -> UpstreamRequest:
    """Adds `<header_name>: <secret>` to outbound headers verbatim.

    The header name is taken from the manifest entry; the proxy MUST NOT
    URL-encode or otherwise transform it. Existing skill-supplied headers
    of the same name are overwritten (vault-injected value wins).
    """
    headers = _with_header(req.headers, header_name, credential)
    return UpstreamRequest(
        method=req.method,
        url=_join_upstream(upstream_base, req.upstream_path, req.query),
        headers=headers,
        body=req.body,
    )


# ── strategy: queryParam ────────────────────────────────────────────────

def inject_query_param(
    req: SkillRequest, credential: str, upstream_base: str,
    *, param_name: str,
) -> UpstreamRequest:
    """Appends `?<param_name>=<urlencoded(secret)>` to the upstream URL.

    Existing query string is preserved verbatim; the credential param is
    appended with a `&` separator if a query string already exists.
    A pre-existing pair with the same name remains in the query.
    """
    component_safe = "-_.!~*'()"
    encoded_name = urllib.parse.quote(param_name, safe=component_safe)
    encoded_secret = urllib.parse.quote(credential, safe=component_safe)
    cred_pair = f"{encoded_name}={encoded_secret}"
    if req.query:
        merged_query = f"{req.query}&{cred_pair}"
    else:
        merged_query = cred_pair
    return UpstreamRequest(
        method=req.method,
        url=_join_upstream(upstream_base, req.upstream_path, merged_query),
        headers=dict(req.headers),
        body=req.body,
    )


# ── strategy: bodyField ─────────────────────────────────────────────────

def _set_json_path(doc: dict, path: str, value: object) -> dict:
    """Set `value` at a dotted JSONPath (`a.b.c`) on `doc`, creating
    intermediate dicts as needed. Returns the doc for chaining.

    JSONPath subset:
      - dotted keys only ("client_secret", "auth.token")
      - no list indices, no wildcards, no filter expressions
    The closed JSONPath grammar is part of v1's "no shell-out, no
    arbitrary template" property.
    """
    if "." not in path:
        doc[path] = value
        return doc
    head, _, tail = path.partition(".")
    sub = doc.get(head)
    if not isinstance(sub, dict):
        sub = {}
        doc[head] = sub
    _set_json_path(sub, tail, value)
    return doc


MAX_SAFE_INTEGER = 2**53 - 1


class _Number(float):
    """A JSON number as an ECMAScript Number: the double the literal names."""


def _parse_int(literal: str) -> _Number:
    # An integer literal a double cannot hold exactly would reach the upstream
    # as a different number than the caller wrote, so it is refused.
    if abs(int(literal)) > MAX_SAFE_INTEGER:
        raise ValueError("bodyField: the body holds an integer too large to carry exactly")
    return _Number(int(literal))


def _parse_constant(literal: str) -> None:
    raise ValueError(f"bodyField: {literal} is not JSON")


def _es_number(value: float) -> str:
    """ECMAScript Number::toString, which JSON.stringify emits.

    Python's repr is the shortest round-tripping decimal, the same digits
    ECMAScript chooses; only the layout differs. A literal past the double
    range parses to an infinity, which JSON.stringify emits as null.
    """
    if value != value or value in (float("inf"), float("-inf")):
        return "null"
    if value == 0:
        return "0"  # including -0
    sign = "-" if value < 0 else ""
    shortest = repr(abs(value))
    mantissa, _, exp_text = shortest.partition("e")
    whole, _, frac = mantissa.partition(".")
    digits = (whole + frac).lstrip("0")
    point = len(whole.lstrip("0")) if whole.strip("0") else -(len(frac) - len(frac.lstrip("0")))
    n = point + (int(exp_text) if exp_text else 0)
    digits = digits.rstrip("0")
    k = len(digits)
    if k <= n <= 21:
        return sign + digits + "0" * (n - k)
    if 0 < n <= 21:
        return sign + digits[:n] + "." + digits[n:]
    if -6 < n <= 0:
        return sign + "0." + "0" * (-n) + digits
    e = n - 1
    e_text = ("+" if e >= 0 else "-") + str(abs(e))
    if k == 1:
        return sign + digits + "e" + e_text
    return sign + digits[0] + "." + digits[1:] + "e" + e_text


def _es_json(value: object) -> str:
    """JSON text as Cloister's sortedJson writes it: keys sorted by UTF-16
    code unit at every depth, no whitespace, JSON.stringify scalars."""
    if isinstance(value, dict):
        keys = sorted(value, key=lambda key: key.encode("utf-16-be", "surrogatepass"))
        return "{" + ",".join(f"{_es_string(k)}:{_es_json(value[k])}" for k in keys) + "}"
    if isinstance(value, list):
        return "[" + ",".join(_es_json(item) for item in value) + "]"
    if isinstance(value, bool) or value is None:
        return json.dumps(value)
    if isinstance(value, float):
        return _es_number(value)
    return _es_string(value)


def _es_string(value: str) -> str:
    # json.dumps escapes as JSON.stringify does once non-ASCII passes through;
    # a lone surrogate becomes its \uXXXX escape, as well-formed stringify does.
    text = json.dumps(value, ensure_ascii=False)
    return text.encode("utf-8", "backslashreplace").decode("utf-8")


def inject_body_field(
    req: SkillRequest, credential: str, upstream_base: str,
    *, json_path: str,
) -> UpstreamRequest:
    """Merges `<credential>` into the JSON body at the named JSONPath.

    The body MUST be a JSON object, and an empty body is an empty one; the
    proxy refuses any other. The merged JSON is
    re-serialized per wire/injection-strategies.md § bodyField: sorted keys,
    no whitespace, and every number in ECMAScript Number form. An integer
    literal outside the safe-integer range is refused.
    """
    doc = (
        json.loads(
            req.body,
            parse_int=_parse_int,
            parse_float=_Number,
            parse_constant=_parse_constant,
        )
        if req.body.strip()
        else {}
    )
    if not isinstance(doc, dict):
        raise ValueError(
            f"bodyField requires a JSON object body; got {type(doc).__name__}"
        )
    _set_json_path(doc, json_path, credential)
    merged = _es_json(doc)
    return UpstreamRequest(
        method=req.method,
        url=_join_upstream(upstream_base, req.upstream_path, req.query),
        headers=dict(req.headers),
        body=merged,
    )


# ── dispatcher ──────────────────────────────────────────────────────────

STRATEGY_DISPATCH = {
    "authorizationBearer": inject_authorization_bearer,
    "authorizationBasic": inject_authorization_basic,
    "headerNamed": inject_header_named,
    "queryParam": inject_query_param,
    "bodyField": inject_body_field,
}
"""The closed strategy union. Used by the conformance runner to dispatch
test-vector cases by their `strategy` field."""
