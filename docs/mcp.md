# MCP connections

Tenon serves the MCP 2025-11-25 profile. Start an independent stdio connection
with `tenon --config profile.toml mcp serve --tools status,cancel,start`. The
server uses the local home owner and accepts an optional `--workspace ws_…`
scope. Start the HTTP service with
`tenon --config profile.toml serve --mcp-tools status,cancel,start`. Its MCP
endpoint is `/v1/mcp` on the configured public origin. Both transports default
to status. Explicitly enabling start requires an agent configuration.

Send the owner's bearer credential or a token issued for the endpoint origin
and workspace. The server checks Host and Origin before opening the protocol
session. Each session is bound to its credential and negotiated version, with
a 15-minute lifetime. The viewer role can discover and call status within
its workspace. Operators can use enabled start and cancel tools within their
workspace. DELETE releases the protocol session. The HTTP server returns
JSON replies for requests and HTTP 202 for accepted notifications. GET returns
405 because this profile has no unsolicited server messages.

The CLI registers upstream peers using JSON definitions. For example:

```json
{"transport":"stdio","command":"/opt/tenon/bin/example-peer","args":["serve"]}
```

```json
{"transport":"streamable_http","url":"https://example.org/mcp","secret_ref":"example_mcp"}
```

Absolute stdio commands start in a fresh temporary directory with an empty
environment. HTTP connections resolve an optional secret reference from the
process environment, here `TENON_SECRET_EXAMPLE_MCP`. Secret values never
enter the registry. Local HTTP requires a loopback endpoint. External HTTPS
connections use Tenon's pinned-address client.

```sh
tenon mcp connections register example peer.json
tenon mcp connections discover example
tenon mcp connections tools example
tenon mcp connections list
tenon mcp connections show example
tenon mcp connections revoke example --expected-epoch "$epoch"
tenon mcp connections register example updated.json --expected-epoch "$revoked_epoch"
```

The registration response includes its immutable definition revision and its
current authority epoch. Copy the epoch from `show` for a replacement or
revocation. Discovery records a complete bounded catalog containing qualified
names, untrusted descriptors and their revisions. A failed refresh preserves
the previous catalog. Revocation rotates the authority epoch, removes the active reference and rejects a
late discovery for that epoch. Each replacement starts a distinct epoch.
Registration and discovery grant no permission to execute an upstream tool.

With the Python MCP SDK 1.27.0 installed, run
`python scripts/test-mcp-sdk.py /absolute/path/to/tenon` to exercise both
roles against independent SDK peers over stdio and Streamable HTTP, including
scoped token revocation and protocol-session isolation.

For an upstream call, put its JSON argument object in a local file. Review the
prepared effect and pass its exact seal to the owner commands.

```sh
tenon mcp tool prepare --workspace "$workspace" --connection example --tool echo --input arguments.json
tenon mcp tool grant "$seal"
tenon mcp tool dispatch "$seal"
tenon mcp tool status "$seal"
```

Use `deny` for a pending proposal and `revoke` for an unused grant. Each grant
pins the owner, workspace root revision, registry epoch and catalog, tool
descriptor, arguments and expiry. Dispatch refreshes the descriptor, validates
the arguments and commits the intent and single-use claim before submitting
`tools/call`. A returned tool error records a failed protocol result. A lost
reply records an unknown outcome and quarantines the run. Receipts reference
the bounded protocol result in the artifact store. A repeat dispatch cannot
send the call again.

The owner console lists registered connections at `/mcp-connections` and
staged and active plugin revisions at `/plugins`. The connection page shows
its transport, revision, epoch and catalog digest. Revoking clears the
catalog and changes the epoch. Reactivating the stored definition starts a
fresh epoch and requires fresh discovery. Plugin activation selects the
inspected staged manifest. Disabling targets the active manifest, even
when a newer revision has already been staged. A stale form returns 409.

Owner status endpoints are `GET /v1/plugins`, `GET /v1/plugins/{name}`
and `GET /v1/mcp/{name}`. The plugin list supports `limit` and an opaque
`cursor`. Status responses carry an `X-Tenon-Redacted` header. They omit
plugin operation schema contents, MCP command arguments, endpoint paths
and secret references. A stdio command is shown as `[redacted]`.
The JSON-RPC transport remains at `/v1/mcp`.

The first-party `mcp local-admission` adapter admits a run into a managed session in the same home. It calls the same idempotent admission service as `tenon.run.start`. Its seal pins the account, workspace, configuration, canonical request and key. Use `prepare --workspace ID --session ID --agent NAME INPUT`, inspect its output, then `grant SEAL` and `dispatch SEAL`. A successful receipt identifies the queued target run.

After interruption, `mcp local-admission probe SEAL` compares the acceptance journal, immutable receipt and original 24-hour idempotency response. Pass `--receipt DIGEST` to check a received receipt against the adapter’s copy. The probe requires current owner authority and the pinned configuration. A duplicate returns the original receipt. An absent acceptance, expired retention window or conflicting receipt leaves the source quarantined for manual adjudication. The probe performs zero new admissions. Registered upstream MCP tools retain their opaque disposition.
