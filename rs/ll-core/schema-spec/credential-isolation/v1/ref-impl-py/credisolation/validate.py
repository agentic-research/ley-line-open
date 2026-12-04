"""Structural validators for the credential-isolation/v1 wire shapes.

Used by both the conformance runner (positive: vector outputs round-trip)
and adversarial vectors (negative: malformed inputs MUST be rejected).
"""

from __future__ import annotations

import re

from .envelope import b64url_decode, b64url_encode

# Interlace 0.1.0 lease envelope. The certificate and cryptographic
# signature are verified by the recipient after this structural check.
B64URL_RE = re.compile(r"[A-Za-z0-9_-]+")
TS_MS_RE = re.compile(r"[1-9][0-9]*")
CERT_RE = re.compile(r"Signet ([A-Za-z0-9_-]+)")

REQUIRED_REQUEST_HEADERS = (
    "Authorization",
    "X-Signet-Sig",
    "X-Signet-Nonce",
    "X-Signet-Ts",
)


def decode_canonical_base64url(value: str) -> bytes:
    if not B64URL_RE.fullmatch(value) or len(value) % 4 == 1:
        return b""
    decoded = b64url_decode(value)
    return decoded if b64url_encode(decoded) == value else b""


class EnvelopeReject(ValueError):
    """A proxy envelope failed structural validation."""

    def __init__(self, kind: str, detail: str):
        super().__init__(f"{kind}: {detail}")
        self.kind = kind
        self.detail = detail


def validate_request_envelope(headers: dict[str, str]) -> None:
    """Reject malformed proxy-envelope request headers.

    Mirrors what cloister-router does pre-signature: parse the lease
    headers, check each is well-formed, then hand to the Interlace
    verifier. A second implementation MUST raise EnvelopeReject (or
    equivalent) for each of the failure modes below.
    """
    # Normalize to lower-case for lookup (HTTP headers are case-insensitive,
    # but the test vectors pin the canonical Pascal-Case form for readability).
    norm = {k.lower(): v for k, v in headers.items()}

    for required in REQUIRED_REQUEST_HEADERS:
        if required.lower() not in norm:
            raise EnvelopeReject("missing_required_header", required)

    if len(decode_canonical_base64url(norm["x-signet-nonce"])) < 16:
        raise EnvelopeReject("malformed_nonce", "requires at least 16 nonce bytes")
    if not TS_MS_RE.fullmatch(norm["x-signet-ts"]):
        raise EnvelopeReject("malformed_ts", "requires a decimal Unix timestamp")
    if len(decode_canonical_base64url(norm["x-signet-sig"])) != 64:
        raise EnvelopeReject("malformed_sig", "requires a 64-byte signature")
    cert = CERT_RE.fullmatch(norm["authorization"])
    if cert is None or not decode_canonical_base64url(cert[1]):
        raise EnvelopeReject("malformed_cert", "requires Signet and a base64url certificate")


# ── service / path parsing ──────────────────────────────────────────────

# `<service>` MUST NOT contain a slash, and is lowercase-only — uppercase
# service names would create lookup hazards against manifest entries.
SERVICE_RE = re.compile(r"^[a-z0-9][a-z0-9._-]{0,62}$")


def parse_vault_proxy_path(path: str) -> tuple[str, str]:
    """Split `/vault/proxy/<service>/<upstream-path>` → (service, upstream-path).

    `upstream-path` includes its leading slash (or empty string for the
    "service root" case `/vault/proxy/<service>`).
    """
    prefix = "/vault/proxy/"
    if not path.startswith(prefix):
        raise EnvelopeReject("malformed_path", f"missing {prefix} prefix")
    rest = path[len(prefix):]
    if "/" not in rest:
        # /vault/proxy/<service> (no trailing slash, no upstream path)
        service, upstream = rest, ""
    else:
        service, upstream = rest.split("/", 1)
        upstream = "/" + upstream
    if not SERVICE_RE.match(service):
        raise EnvelopeReject(
            "malformed_service",
            f"service must match {SERVICE_RE.pattern!r}; got {service!r}",
        )
    return service, upstream


# ── response shape ──────────────────────────────────────────────────────

CONSTANT_TIME_ERROR_STATUSES: frozenset[int] = frozenset({401, 404})
"""401 + 404 are the access-failure status codes in Shape R per
wire/error-responses.md (post-2026-05-18 cycle X-2 unification per
cloister-6eba0a). 403 is INTENTIONALLY ABSENT — historically the
allowedSubs-mismatch path emitted 403, but the route boundary now
collapses that to 404 (cloister-aa9376 + the X-2 wire-shape collapse).
Per the spec a Shape R response on the wire is 401 OR 404; no other
status. The 429 rate-limit path also emits Shape R bodies but with a
distinct status code that legitimately differentiates the operator
signal."""
