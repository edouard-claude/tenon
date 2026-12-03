# Run API and Rust SDK

Start the local server with a selected TOML configuration and a random
`TENON_API_TOKEN`. Register the workspace before starting the server.
Bearer clients send the credential in the Authorization header. Browser
clients can use the login form and a same-origin CSRF token.

Create a session with `POST /v1/sessions` and a JSON body containing
`workspace_id` and an optional `title`. Use its ID in `POST /v1/runs` with
`session_id`, `agent` and `input`. Send an independent random Idempotency-Key
with each mutation and reuse it when retrying the same request. Admission
returns HTTP 202, a run snapshot and its Location. Inspect the snapshot with
`GET /v1/runs/{id}`. Use `POST /v1/runs/{id}/cancel` or `/resume` with the
observed `expected_seq` as a decimal string.

Subscribe to `GET /v1/runs/{id}/events` for committed events. On reconnect
pass the last delivered sequence in Last-Event-ID or the initial `after`
query parameter. Heartbeat comments carry no sequence. A cursor beyond the
journal receives HTTP 409. The HTTP stream retains a catch-up window of 256
committed events per run. If the cursor is older, the server returns HTTP 410
`cursor_expired` with a relative snapshot URL in `details.snapshot` and a
`Link` header with `rel="snapshot"`. Fetch that authenticated URL, replace the
local projection, and subscribe with its `last_seq`. If a live reader falls
outside the window, its stream closes and reopening checks the cursor again.
The complete authoritative sequence remains available through `tenon replay`.

After terminal replay the stream closes. A continuously blocked transport
write times out after five seconds and releases the subscription. Reconnect
from the last fully delivered durable event. The server also bounds each HTTP
connection to 60 seconds, including healthy streams.

The Rust crate `tenon-sdk` offers embedded and remote clients. A single
embedded client owns the home lock. Clone that client to share its runtime.
The following example attaches to an existing server and registered workspace.

```rust
use tenon_sdk::{Client, Counter, StartRun, StartSession, WorkspaceId, request_key};

async fn watch(workspace_id: WorkspaceId, token: &str) -> tenon_sdk::Result<()> {
    let client = Client::remote("http://127.0.0.1:7337", token).await?;
    let session = client.create_session(
        StartSession { workspace_id, title: None },
        &request_key(),
    ).await?;
    let run = client.start(StartRun {
        session_id: session.id,
        agent: "reviewer".into(),
        input: "Review these notes.".into(),
        contract_revision: None,
    }, &request_key()).await?;
    let mut events = run.stream(Counter::default());
    while let Some(event) = events.next().await? {
        println!("{} {}", event.seq.get(), event.kind);
    }
    Ok(())
}
```

Keep the key if the transport fails before admission returns. To reconnect
to a known run, call `client.run(id)` and subscribe from the last durable
cursor. `handle.wait(timeout)` bounds the wait. Explicit cancellation needs
the current projection sequence and a fresh request key. An owner can inspect a pending seal with `handle.pending_approval()`, submit its grant or denial with `handle.decide(request, key)`, and resolve a quarantined effect with `handle.reconcile(adjudication, key)`. Both SDK modes check the original seal and record the decision through the same store transaction.

A configured local server and embedded SDK client service eligible queued text
runs in the background. Workers serialize turns within a session and respect
the global active-run ceiling. Start an embedded client inside a Tokio runtime,
or make its first asynchronous call there. The dispatcher reopens the selected
configuration and verifies the workspace revision before sending a request.
Work already sent to an opaque provider can require reconciliation after an
interruption. The run snapshot and journal distinguish that state from a
confirmed cancellation.

The local owner can issue a bearer credential for one registered workspace:

```sh
tenon --home HOME token issue --workspace WORKSPACE_ID --role viewer --origin http://127.0.0.1:7337
tenon --home HOME token revoke TOKEN_ID
```

Issuance prints the token once. Its default lifetime is 900 seconds. Viewers
can read status and events for runs in the selected workspace. Operators can
also create sessions and runs there and explicitly cancel or resume those runs.
Scope is checked again on retries and while streaming. The private credential
database stores token hashes and revocation times independently of journal
backups.

In the packaged browser console, choose **New session**, select a registered
workspace, then send a message to a configured text agent. The session and
run inspector open a same-origin journal stream. `message.preview` is a lossy
snapshot of provisional text, tagged with its generation and reserved message
ID. It has no SSE id. The finalized transcript replaces the preview. Switching
views drops the subscription and leaves the run active. **Cancel run** submits
an explicit, sequence-fenced request. The inspector shows a pending plugin
effect's sealed input, digest and limits before an operator grants or denies it.

## Adjudicating an unknown effect

After obtaining independent evidence of the external outcome and quiescence,
the local owner can run `tenon reconcile RUN --expected-seq SEQ --effect EFFECT
--seal DIGEST --disposition failed --evidence FILE --idempotency-key KEY`.
The evidence file is a JSON object with nonempty strings `observation`,
`quiescence` and `risk_attribution`. Valid dispositions are `succeeded`,
`failed` and `unsent`. Use `unsent` only with positive evidence that dispatch
did not execute. A lost reply alone leaves the effect unknown.

The owner-only HTTPS/HTTP route `POST /v1/runs/{id}/reconcile` accepts the same
fields in JSON (`effect_id`, `expected_seq`, `seal`, `disposition`,
`evidence_ref`). Supply the evidence object inline on first use, or reference
previously stored evidence. The reference is SHA-256 over RFC 8785 canonical
JSON. An adjudication commits its evidence, receipt and actor attribution in one
transaction. The last resolved effect moves a quiescent run to interrupted.
Resuming execution remains a separate command.

## Operator resources

A home owner can inspect or publish settings, agents, models, named contracts, workflows and layouts through the same Rust methods in embedded and HTTP modes. `Client::resource` returns a `Snapshot` with the representation and its revision. Pass that revision to `put_resource` for replacement or `None` to require absence. Reuse the key and original condition to replay the same write. A named contract must reference verifier rules already installed by the operator.

`Client::list_resources` pages through sessions and named resources. Use the returned opaque cursor with the same backend and collection. `export_session` returns the durable transcript. `fork_session` takes the source run and its exact event sequence. `start_workflow` takes a name, pinned revision, managed session and object of inputs. Its run handle supports the same status, journal, cancellation and wait methods as an agent run.

`Client::embedded` drives text and session workflow runs while its runtime is alive. `Client::embedded_operator` opens the home for administration without starting background workers. A local `catalog run` queues the workflow for a subsequent worker-owning client or server. The remote catalog attaches to the current server using `TENON_API_TOKEN`.

```sh
tenon catalog list agents --limit 10
tenon catalog get models/local
tenon catalog put models/reviewer model.json --create --idempotency-key "$KEY"
tenon catalog put agents/local agent.json --if-match "$REVISION" --idempotency-key "$KEY"
tenon catalog put contracts/review contract.json --create --idempotency-key "$KEY"
tenon catalog --server http://127.0.0.1:7337 run review --revision "$REVISION" --session "$SESSION" --inputs '{"proposal":"Review this change."}'
```

The home owner can inspect timing and token observations through [run metrics](run-metrics.md).

## CLI against a running server

Use `--server ORIGIN` (alias `--origin`) or set `TENON_ORIGIN` for `run`, `cancel` and `resume`. Supply the applicable bearer credential in `TENON_API_TOKEN`. The CLI sends the request directly to the selected server and prints its JSON receipt. It does not read the local configuration or acquire its home lock. Omitting both origin settings retains local operation.

```sh
tenon run --server http://127.0.0.1:7337 --session "$SESSION" --agent reviewer --idempotency-key "$KEY" "Review this change"
tenon cancel --server http://127.0.0.1:7337 "$RUN" --expected-seq "$SEQ" --idempotency-key "$CANCEL_KEY"
tenon resume --server http://127.0.0.1:7337 "$RUN" --expected-seq "$SEQ" --idempotency-key "$RESUME_KEY"
```

A repeated admission returns its original receipt even after the run has advanced. When retrying a control request, supply the same `--expected-seq` and key. Omitting the sequence reads the current run state before the mutation. A concurrent update can cause a conflict. Exit codes are 2 for invalid input, 3 for denied access, 4 for conflict or service failure and 5 for an outcome requiring reconciliation.

Session admission accepts MLX and OpenRouter inference agents. A Codex agent receives HTTP 422 before a run or provider claim is created. Use `tenon delegate prepare` to select its isolated companion and workspace files, then approve the exact seal and dispatch it.
