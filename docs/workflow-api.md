# Local workflow HTTP API

Run `tenon --home HOME init`, then `tenon --home HOME serve`. The service
holds the home owner lock and listens on `127.0.0.1:7337`. Initialization
creates a random owner credential in `HOME/auth/owner.token` (mode 0600).
An explicit `TENON_API_TOKEN` overrides it for the server process.
Restart the service after rotating the credential.

Programmatic requests use `Authorization: Bearer TOKEN`. This profile grants
the local owner access to the workflow and layout routes. Requests carrying
both a cookie and an Authorization header are rejected. The Host must match the bound IP or localhost at the
bound port. An Origin, when present, must identify the same HTTP origin.

Open the listener URL in a browser. Run `tenon --home HOME login-code --origin ORIGIN`
and enter the one-time code on the sign-in page. Use the exact browser origin,
including port. Each code expires after five minutes and works once. Local
credential material is kept outside journal backups.
The local console displays session transcripts and run journals. The workflow
editor can preview a local JSON file, import pasted definitions, replace a
revision with an ETag precondition, and export the stored definition. All
views and forms work with JavaScript disabled.

The packaged binary also includes a Rust/WASM workflow graph. Add nodes,
connect them by condition or remove them with the labeled controls, then
choose **Save definition** to publish. Select a node and enter coordinates
or drag its box, then choose **Save position**. Positions have an independent
ETag. A stale save reports the conflict and lets you copy edits before reload.

To package a binary, install the pinned Rust toolchain in `rust-toolchain.toml`
(including its WASM target), run `cargo fetch --locked`, and provide
`wasm-bindgen-cli 0.2.130` on PATH or set `WASM_BINDGEN` to its executable.
Run `cargo xtask dist` to build offline into `target/dist/tenon`. For a
debug package use `cargo xtask dist --dev`. The output follows
`CARGO_TARGET_DIR` when configured. On macOS or Linux, run
`python3 scripts/test-packed-web.py target/dist/tenon --chrome PATH`
to exercise the installed Chromium binary in an isolated profile with
external network traffic blocked.

Browser sessions use an HttpOnly, SameSite=Strict cookie. The session ends
after one hour, at sign-out, or on server restart. Browser mutations require
a matching Origin and a synchronizer token. API requests authenticated by
the browser cookie send this value in the X-CSRF-Token header.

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

## Local workflow execution

`tenon workflow run ID --revision DIGEST --workspace WORKSPACE --inputs JSON` admits the exact definition and frozen inputs. It returns a run ID, generation and node states. `tenon workflow advance RUN` advances that same run after restarting the CLI. For schedules, use the run ID in the fire record or run `tenon schedule tick SCHEDULE --execute` to advance new admissions immediately.

A gate waits for `tenon workflow gate RUN NODE grant --generation G --ordinal N` or the equivalent `deny` decision. A granted gate outputs its bound input object. Failure and always edges can route a denial to a recovery path. Decisions from a previous generation or node ordinal fail. Terminal node outputs are immutable JSON artifacts. Read the prompt, bindings and output with `tenon workflow inspect RUN NODE`.

A tool target has the form `PLUGIN/OPERATION@MANIFEST_SHA256`. It must identify an installed capability-free WIT tool. The node returns a `tool_seal`. Inspect it with `tenon plugin status SEAL`, authorize with `tenon plugin grant SEAL`, then run `tenon workflow advance RUN`. The effect is bound to this run and generation. Tool execution uses the node ordinal, the current plugin activation, workspace and expiry. A DAG gate cannot grant a tool effect. Each eligible retry of a failed capability-free guest requires a fresh grant. Ambiguous dispatch blocks the parent run until reconciliation.

Agent nodes run an inference-only child under a pinned model configuration. The local profile uses MLX on loopback. A workflow targeting OpenRouter requires an explicit agent with the `inference_request` capability and a model with a credential reference. Each request uses the selected endpoint. Pass the same `--config` to run, gate and advance commands. Independent agent children run concurrently up to both the workflow’s `max_parallel` and the configured global `limits.max_runs`. Each child has its own session, one inference turn, parent generation and node deadline. Parent cancellation propagates to the child, and an ambiguous provider outcome quarantines both runs. This profile permits 32 children and 65,536 reserved tokens per workflow. The server and `schedule tick` pin the active configuration when admitting a scheduled run. The workflow driver checks that revision again before admitting the agent child. A run has a one-hour deadline from admission. Each node inherits the remaining run budget or its shorter configured timeout. Input bindings and node outputs are limited to 64 KiB and 16 input ports per node. Concurrent pending gates and tool approvals count toward `max_parallel`. Guest execution within one CLI process is serialized.

## Self-hosted HTTPS

Select `server.mode = "self_hosted"` and configure `bind`, an exact HTTPS
`public_origin`, a PEM certificate chain in `tls_cert`, and a process secret
name in `tls_key_ref`. For example, the key reference `server_key` reads the
PEM private key from `TENON_SECRET_SERVER_KEY`. Initialize the home first.
The listener terminates TLS directly and accepts requests addressed to the
configured authority. It ignores forwarding headers. Browser cookies on this
profile use Secure, HttpOnly, SameSite=Strict and the __Host- prefix. Bind
login codes and scoped tokens to the HTTPS origin used by clients.


## Execution contracts

Publish a rule set and a contract with `tenon contract publish examples/contracts/output.contract.json --rules examples/contracts/output.rules.json`. The returned contract revision pins the contract and, transitively, its verifier. When authoring rules, `tenon contract verifier-revision RULES` computes their canonical digest. The runtime checks the pin again on every evaluation.

A contracted DAG has one terminal `verify` node. Its target is the contract's verifier name and its sole input binding is `candidate`. The `json_pointer_equals` verifier compares selected JSON values with a literal. The `json_schema` verifier recognizes a bounded offline structural JSON Schema subset comprising types, required properties, property schemas, boolean additionalProperties, items, numeric and length bounds, const and enum. Their evidence schema identifiers are `tenon.pointer-equality-evidence.v1` and `tenon.json-schema-evidence.v1`. An absent pointer produces an inconclusive criterion. JSON null is a present value.

Use `workflow inspect RUN NODE` to inspect the candidate digest, verifier seal and current checkpoint. Authorize the exact candidate with `workflow verify RUN NODE --checkpoint DIGEST --generation G --ordinal N`. `workflow evidence RUN` exposes the latest report and its content-addressed criterion evidence. A contract accepts the candidate only when every mandatory criterion passes with evidence for this candidate and correction ordinal.

If the correction budget permits another candidate, the node waits with the outstanding criterion IDs and evidence references. Submit a replacement using `workflow correct RUN NODE --checkpoint DIGEST --generation G --ordinal N --candidate-json JSON` and authorize its fresh verification checkpoint. The old candidate, criteria and proofs remain immutable. This correction path accepts an operator-supplied replacement. A lost verification receipt requires reconciliation.

## Schedule API

The authenticated operator can page through `GET /v1/schedules` and read
`GET /v1/schedules/{id}`. Create a schedule with `POST /v1/schedules` and a
fresh `Idempotency-Key`. Replace it with `PUT /v1/schedules/{id}`, the ETag
in `If-Match`, and a new key. Replaying an identical keyed request returns
the original representation even after a later edit.

The browser console can create, edit, pause and enable schedules, and displays
their recorded fires. The server executes enabled schedules under its queue
and active-run limits. `GET /v1/audit` pages through journal metadata and
`GET /v1/doctor` verifies projections and reports configured feature readiness.

Open a contract-backed run in the authenticated web inspector to review its verifier, criteria, candidate and seal. **Run pinned verifier** authorizes that exact checkpoint and evaluates the candidate using the registered read-only verifier. **Latest verification report and evidence** shows criterion verdicts and the immutable evidence hashes. A requested correction accepts a strict JSON candidate and prepares a new seal. Review and approve the new checkpoint to run the verifier again. A stale generation, node ordinal, checkpoint or displayed journal sequence returns HTTP 409. An expired seal or revoked authority prevents verification. The server remains the sole owner of the home throughout.

A snapshot import closes historical queued workflows and text requests in the restored home. A claimed effect with an unproved outcome keeps its workflow quarantined and continues to block overlapping scheduled runs. Import advances each older schedule cursor to the import time and records the elapsed interval in a content-addressed receipt. Inspect these intervals with `tenon schedule restore-history`. Future trigger instants, schedule definitions, existing UTC fire identities and immutable workflow revisions are preserved. Ordinary restarts continue to apply the schedule’s configured misfire policy.
