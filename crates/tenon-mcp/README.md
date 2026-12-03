# Tenon MCP

This library implements MCP 2025-11-25 tools over stdio and Streamable HTTP.
The owner binds an authenticated application service and an explicit subset
of `tenon.run.start`, `tenon.run.status` and `tenon.run.cancel` to each
server session. Mutations carry an application idempotency key. Cancellation
of a durable run also supplies its expected sequence. The service enforces
current permissions, scope and deduplication before returning a redacted view.

## Stdio

The client launches an explicitly configured executable with a clean environment.
It collects bounded discovery pages, identifies tools by `connection:name`, and
compares the canonical descriptor digest again before invocation. The caller
must check the connection revision and acquire a current Gate decision for the
specific arguments. Remote annotations and results are untrusted. Standard MCP
has no atomic remote compare-and-call on a descriptor revision.

The client serializes requests on one process connection. A timeout or transport
loss during a call leaves the outcome unknown and closes the connection. Sending
the optional cancellation signal after dispatch requests transport cancellation;
the peer's side effects still require reconciliation. Dropping an in-flight Rust
future makes the connection unavailable for new calls. Explicit shutdown closes
stdin and reaps the direct child, escalating to kill on timeout. Process sandboxing
and descendant confinement belong to the host.

The server processes one admission at a time, with a host-service timeout.
Its tools capability has a fixed per-session allowlist.

## Streamable HTTP

Mount `http::http_router(config, credentials, factory)` on an explicitly
configured listener. It exposes `/mcp`. The factory receives the authenticated
principal and constructs the same scoped `Server` used by stdio. Provision
operator-generated bearer tokens with at least 128 bits of entropy using
`HttpCredentials::grant`; revoke them through the retained credentials handle.
Tokens are supplied only through Authorization. Cookies are rejected. The
router compares Host and any supplied Origin against its configured public
origin on every request. Non-loopback deployments require HTTPS termination
by the embedding server or a trusted proxy with exclusive backend access.

POST returns a JSON response or 202 for a notification. GET returns 405.
After initialization, requests need the negotiated protocol header and
the cryptographically random, principal-bound session ID. Sessions expire
on an absolute monotonic TTL. DELETE explicitly closes a session. Body
reads, active host services, frame sizes, session count, request history
and service duration are bounded. A lost HTTP connection leaves admitted
work under the service's control. A matching explicit cancellation signal
drops the transport wait; the service remains responsible for durable
effects and current authorization.

`HttpPeer` pins its configured public HTTPS destination to validated DNS
answers or connects explicitly to loopback. It disables proxy use, automatic
redirects and HTTP retries. POST supports both JSON and bounded SSE response
streams. Discovery follows pagination and can renegotiate an expired
session. An interrupted mutation is never resubmitted; a missing reply
requires reconciliation. Standalone server event streams, SSE resumption
and OAuth discovery are outside this operator-provisioned bearer profile.

Local tests cover actual HTTP exchanges, multi-page discovery, foreign
origin and host, duplicate credentials, wrong principal and version,
expired or revoked authority, explicit cancellation and lost SSE responses.
The independent test responder is a local fixture. Release evidence for
external third-party peers remains open.

Protocol references: [lifecycle](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle),
[stdio](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)
and [tools](https://modelcontextprotocol.io/specification/2025-11-25/server/tools).
