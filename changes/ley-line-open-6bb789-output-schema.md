Section: Changed

- **Each execution/v1 tool names its reply's schema and closes its input**
  (bead `ley-line-open-6bb789`, cloister's ask 3). A tool in
  `execution.tools.json`, and in the daemon's MCP `tools/list`, now carries an
  `outputSchema`, and its `inputSchema` refuses a key it does not declare. A
  successful `tools/call` also returns the reply as `structuredContent`, as MCP
  requires of such a tool; the text is unchanged. schema-bridge writes both for
  any `$Op` that names its `output`, and an op that names none generates the
  same bytes as before. Holding every reply to its schema found two that did
  not conform, now fixed: `status` for no run sends `"runId": ""` where it sent
  nothing, and a receipt carries `outputs`, `workloadIdentityEvidence` and
  `actorProvenanceEvidence`, the last two as the grant named them. In the
  library, `AuthorizedExecution` and `ReceiptContext` have two new fields.
