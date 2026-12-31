"""One call through the proxy: what reaches the upstream, what returns to
the caller, and what is recorded.

Follows wire/proxy-envelope.md ("Request body bound", "The upstream
request", "Response"), wire/error-responses.md and wire/receipt-commitment.md
("Emission ordering") for a caller the gates admitted. The injection itself
is injection.py's.
"""

from __future__ import annotations

from dataclasses import dataclass, replace

from . import envelope, receipt

BODY_BOUND = 4 * 1024 * 1024

# RFC 9110 §7.6.1, with each field `Connection` names.
CONNECTION_FIELDS = frozenset({
    "connection", "keep-alive", "proxy-connection", "te", "transfer-encoding", "upgrade",
})
SESSION_FIELDS = frozenset({"cookie", "set-cookie", "set-cookie2"})

ERROR_HEADERS = {
    "Content-Type": "application/json",
    "Cache-Control": "no-store",
    "X-Content-Type-Options": "nosniff",
    "Server": receipt.CAPABILITY_TAG,
}
SHAPE_U = '{"error":"upstream_unavailable"}'


@dataclass(frozen=True)
class Response:
    status: int
    headers: dict[str, str]
    body: str


@dataclass(frozen=True)
class Outcome:
    """`forwarded` is None when no request was made, `response` when no
    caller is left to read one, and `recorded` when there is no receipt."""
    forwarded: dict[str, str] | None
    response: Response | None
    recorded: receipt.ReceiptFields | None


def _error(status: int, body: str) -> Response:
    return Response(status, dict(ERROR_HEADERS), body)


def _without(headers: dict[str, str], injects: bool) -> dict[str, str]:
    """`headers` less its connection's own fields and, when the proxy injects
    its credential, the cookies of a session."""
    named = {
        option.strip().lower()
        for name, value in headers.items() if name.lower() == "connection"
        for option in value.split(",")
    }
    dropped = CONNECTION_FIELDS | named | (SESSION_FIELDS if injects else frozenset())
    return {name: value for name, value in headers.items() if name.lower() not in dropped}


def proxied_call(
    strategy: str,
    headers: dict[str, str],
    body_bytes: int,
    upstream: dict,
    fields: receipt.ReceiptFields,
    *,
    body_is_json: bool = True,
    bound: int = BODY_BOUND,
) -> Outcome:
    """`upstream` is one of:

      {"answer": {"status", "headers", "body"}}  it answered
      {"unreached": true}                        the connection failed
      {"unknown": true}                          the proxy failed, and cannot
                                                 tell whether it sent a request
      {"caller_left": true}                      the caller went away first

    `fields` gives the receipt's fields the call does not decide.
    """
    if body_bytes > bound:
        return Outcome(None, _error(413, '{"error":"request_too_large"}'), None)
    if strategy == "bodyField" and not body_is_json:
        refusal = '{"error":"bad_request","reason":"the request body is not JSON"}'
        return Outcome(None, _error(400, refusal), None)

    injects = strategy != "passthrough"
    forwarded = _without(headers, injects)

    def recorded(status: int, size: int) -> receipt.ReceiptFields:
        return replace(
            fields,
            upstream_status=status,
            request_size_bytes=body_bytes,
            response_size_bytes=size,
        )

    if "caller_left" in upstream:
        return Outcome(forwarded, None, recorded(0, 0))
    if "answer" not in upstream:
        status = 502 if "unreached" in upstream else 0
        return Outcome(forwarded, _error(502, SHAPE_U), recorded(status, 0))

    answer = upstream["answer"]
    if answer["status"] in (502, 503):
        return Outcome(forwarded, _error(answer["status"], SHAPE_U), recorded(answer["status"], 0))

    returned = {
        name: value for name, value in _without(answer["headers"], injects).items()
        if name.lower() not in envelope.RESERVED_RESPONSE_HEADERS
    }
    lengths = [v for name, v in answer["headers"].items() if name.lower() == "content-length"]
    size = int(lengths[0]) if lengths else (-1 if answer["body"] else 0)
    row = recorded(answer["status"], size)
    returned["Server"] = receipt.CAPABILITY_TAG
    returned[envelope.RECEIPT_HEADER] = receipt.receipt_header_value(row)
    return Outcome(forwarded, Response(answer["status"], returned, answer["body"]), row)
