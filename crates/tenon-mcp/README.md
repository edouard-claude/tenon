# Tenon MCP stdio

This library implements the MCP 2025-11-25 stdio tools profile.
The owner binds an authenticated application service and an explicit subset
of `tenon.run.start`, `tenon.run.status` and `tenon.run.cancel` to each
server session. Mutations carry an application idempotency key. Cancellation
of a durable run also supplies its expected sequence. The service enforces
current permissions, scope and deduplication before returning a redacted view.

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
Its mandatory tools capability has a fixed per-session allowlist. Streamable
HTTP, session authentication for HTTP, and live interop evidence use separate
integration profiles.

Protocol references: [lifecycle](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle),
[stdio](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)
and [tools](https://modelcontextprotocol.io/specification/2025-11-25/server/tools).
