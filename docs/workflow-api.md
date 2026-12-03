# Local workflow HTTP API

Set `TENON_API_TOKEN` to a random bearer credential with at least 128 bits of
entropy, then run `tenon --home HOME serve`. The service holds the home owner
lock and listens on `127.0.0.1:7337`. Select another loopback socket with
`serve --bind IP:PORT`. Restart the service after rotating the credential.

Programmatic requests use `Authorization: Bearer TOKEN`. This profile grants
the local owner access to the workflow and layout routes. Requests carrying
cookies are rejected. The Host must match the bound IP or localhost at the
bound port. An Origin, when present, must identify the same HTTP origin.

| Method | Route | Operation |
| --- | --- | --- |
| GET | `/v1/workflows` | List workflows in name order with optional `limit` and opaque `cursor` |
| GET | `/v1/workflows/{name}` | Read the named workflow and its quoted ETag |
| PUT | `/v1/workflows/{name}` | Create or replace a workflow |
| GET | `/v1/workflows/{name}/layout` | Read positions and the layout's quoted ETag |
| PUT | `/v1/workflows/{name}/layout` | Replace positions for a workflow revision |

Send JSON mutations with `Content-Type: application/json` and a random
`Idempotency-Key`. Use `If-None-Match: *` for creation. For replacement,
send `If-Match` with the quoted ETag from the corresponding GET. A layout
body contains `workflow_revision` and `positions`. A successful PUT returns
the new representation and ETag. On a lost reply or timeout, retry with the
original body, precondition and idempotency key.

Missing preconditions return 428, stale ETags return 412, and reuse of a key
for a different request returns 409. A changed workflow reference on a layout
also returns 409. Errors carry a stable code, a message and a request ID.

Listings default to 50 entries and accept a maximum of 100. Follow
`next_cursor` until it disappears, including on short pages. The service
also limits serialized page size, concurrent connections, database work,
header size and request duration. Body size defaults to 4 MiB and respects
a smaller `limits.max_input_bytes` in the selected configuration.
