# Local text chat

Configure the model endpoint and agent instructions in a TOML file. The sample
profile `reviewer` uses the `local` MLX model. Set its model ID to a model
served by the configured MLX endpoint. Run one turn with the local CLI.

```sh
tenon --config tenon.toml chat --agent reviewer "Review this proposal"
tenon --config tenon.toml sessions list
tenon --config tenon.toml sessions show SESSION_ID
tenon --config tenon.toml chat --agent reviewer --session SESSION_ID "Summarize your review"
```

Plain output streams text and writes the session and run IDs to stderr.
Add `--json` to receive one finalized response with both IDs, the finish
reason and provider-reported token counts if available. Use `--jsonl` to stream provisional `text_delta` records followed by a `final` record containing the committed answer.

For OpenRouter, explicitly select an agent whose model profile has
`kind = "openrouter"`. Supply its bearer through the environment variable
formed from `TENON_SECRET_` plus the uppercased secret reference. The example
reference `openrouter_key` resolves to `TENON_SECRET_OPENROUTER_KEY`.
The [tested inference profiles](inference-profiles.md) include the standard
OpenRouter environment variable and a pinned MLX server and model.

Agents with an empty tool list reserve a single inference effect.
The local owner holds the runtime home lock throughout the turn. Session
history is bounded to 256 turns and 4 MiB. The runtime reserves input tokens
conservatively from the serialized message size and framing, then gives the
remaining profile budget to the provider as its output ceiling.

A truncated stream or ambiguous outcome leaves the run quarantined and
returns exit code 5. Inspect it with `tenon inspect RUN_ID` and
`tenon replay RUN_ID` using the same home. Local HTTP fixtures verify the
protocol path and recovery. The live compatibility matrix is tracked by G4.

## Fork and export

```sh
tenon --config tenon.toml fork SOURCE_SESSION --source-run RUN_ID --source-seq 2
tenon --config tenon.toml sessions export SESSION_ID
```

The fork records the source session, run and inclusive durable sequence. Zero
selects the prefix before the first event of that run. The returned checkpoint
is the last visible checkpoint digest or JSON null. Continue the returned
session with `chat --session SESSION_ID`. Its first turn receives only the
messages visible at the boundary, including an unanswered user message.

The versioned JSON export includes the visible user and assistant text, run IDs,
origin sessions, states, sequence bounds and the fork's lineage. Text a user
submitted remains part of their transcript. Provider credentials, host settings,
local file locations, tool or approval records are outside the export format.

For text chat the runtime reserves a conservative token bound from serialized
UTF-8 bytes plus message framing. History compaction starts at 80% of the
profile's effective input budget. It retains recent complete turns and
summarizes the older prefix using bounded attributed excerpts. The admission
pins a versioned summary artifact with the covered range, source sessions,
run sequences and original content digests. Session export and fork continue
to use the original transcript. If the current input and compacted history
cannot fit, the command fails before provider dispatch.

A managed session starts with `tenon sessions create --workspace <ws_id>`.
`tenon --config tenon.toml run --session <ses_id> --agent writer "text"`
admits a queued turn and prints its run ID. On a local home,
`tenon --config tenon.toml work --run <run_id>` executes that eligible turn.
Omit `--run` to claim the oldest eligible request. The command prints JSON
`null` when there is no eligible work. The runtime worker serves MLX and
OpenRouter profiles whose agent tools list is empty. It respects the configured
active-run limit, processes each session in admission order, and pins its
registered workspace and profile revisions at dispatch.

`tenon cancel <run_id>` records a cancellation request. During provider I/O
the database remains available to the owning server or embedded client. If
cancellation stops an opaque request after dispatch and before its receipt,
the run enters `blocked_unknown` with its cancellation latch set. A process
restart classifies an abandoned dispatch the same way. An interrupted run
with a proven unsent effect can be requeued with
`tenon --config tenon.toml resume <run_id>`.

`tenon doctor` verifies the journal and reports offline configuration
diagnostics, effective limits, declared tool support and missing credentials.
`tenon models probe PROFILE` checks the selected provider's model catalog
with a five-second deadline. The JSON response identifies the configured
model and the provider's declared tool support when supplied. Catalog lookup
does not submit a completion. Live streaming and structured tool-call
compatibility require separate executions.
`tenon tui --origin http://127.0.0.1:7337` connects to a running server
using `TENON_API_TOKEN`. Use `/new ws_…` or `/session ses_…` and select
an agent with `/agent reviewer`. Type a message to admit it. `/models`
lists configured models and `/model NAME` selects its configured agent when
the mapping is unique. `/sessions`, `/agents` and `/next` navigate the
catalogs. `/inspect run_…` follows a run and `/fork SEQ` branches the selected
session at a durable sequence. Page Up and Page Down scroll the transcript.

The terminal displays bounded live provider text, then loads the finalized
assistant message. `/approval` shows the pending plugin request, including
the exact seal, arguments, limits and authority. `/grant SEAL` and
`/deny SEAL` apply to the reviewed sequence. `/quit` or Ctrl-D detaches.
`/cancel` explicitly cancels the selected run.

Fixture and CI sessions can pipe newline-separated commands into
`tenon tui --batch --origin URL --session ID --agent NAME`. Batch waits for
the submitted turn, or returns after admission with `--detach`. A pending
approval reports exit code 3. An ambiguous provider outcome reports 5.

For the official OpenRouter `https://openrouter.ai/api/v1` endpoint, set
`secret_ref = "openrouter_api_key"` to use an existing `OPENROUTER_API_KEY`
from the invoking shell. A profile-specific `TENON_SECRET_OPENROUTER_API_KEY`
takes precedence. Other endpoint origins require their own explicit Tenon
secret reference.

## Workspace reads in an agent turn

Register a workspace, enable tool support on its model, and select the read tool and its capabilities on the agent. The following profile uses a local MLX endpoint.

```toml
[models.local]
kind = "mlx"
model = "fixture"
endpoint = "http://127.0.0.1:8080/v1"
tools = true

[agents.reader]
model = "local"
instructions = "Read the requested file and summarize it."
tools = ["workspace_read"]
capabilities = ["inference_request", "workspace_read"]

[agents.reader.limits]
max_turns = 2
max_effects = 3
max_tokens = 8192
wall_seconds = 30
```

Run `tenon --config tenon.toml chat --workspace WORKSPACE_ID --agent reader --json "Summarize README.md"`. An API session created in that workspace uses the same worker. The selected model receives the read result as untrusted tool content. Select a loopback model to keep those bytes local.

Each inference round and each read consumes a separate effect. A read takes a relative file path and a limit of 1 to 16,384 bytes. Oversized files, links, protected metadata and non-UTF-8 input return a structured error. The runtime checks the workspace, config, generation, deadline and remaining authority before continuing. Each result references its originating provider receipt and call ID, and the next inference seal covers the new message history.

The runtime allows up to 32 model rounds, 128 total effects and eight calls per provider response, within the smaller profile limits. It divides the total token budget across the selected rounds, accounts conservatively for prompt and tool configuration bytes, and reserves the full allocation even when a provider omits usage. A missing receipt after a dispatch requires reconciliation. Per-effect receipts carry provider usage when available. The final response carries the last inference round’s usage. The CLI streams text-only turns and emits the final response for tool-enabled profiles.

For conditional edits, add `workspace_write` to both the agent's tools and
capabilities. The model proposes one UTF-8 file of at most 16 KiB in a write
round. Its expected digest must match the current bytes. A JSON null requires
the path to be absent. Inspect the path, replacement and content digest in
the run inspector. The owner can approve or deny that exact seal. A grant
applies to one run, effect, generation, workspace revision and deadline.

The worker rechecks authority and the file precondition before publication.
It records a receipt, returns the resulting digest to the model and continues
within the original limits. Restart preserves a pending review or grant. A
durable result can resume inference without another write. Losing the
runtime after dispatch and before its receipt requires reconciliation.

For an installed tool, explicitly select its alias and invocation capability
in the agent profile. For example, a tool-enabled model can use
`tools = ["plugin_echo__echo", "mcp_peer__tenon_run_status"]` with
`capabilities = ["inference_request", "plugin_invoke", "mcp_invoke"]`.
The first alias selects the active echo component and its echo operation.
The second selects `tenon.run.status` from the registered peer's most recent
operator-published catalog. Run `tenon mcp connections discover peer` to
publish the catalog before starting the agent. Profile resolution reads the
local catalog. Each MCP call uses its registered endpoint or stdio executable.

Aliases use `plugin_<plugin>__<operation>` or `mcp_<connection>__<tool>`.
The double underscore separates the adapter name from its operation.
In MCP aliases, periods in the upstream name become underscores. Ambiguous
aliases fail admission. Aliases must fit the profile's 64-character lowercase
identifier grammar. The complete selection is bounded to 32 tools and 128 KiB
of descriptors. Native profiles support object input schemas up to 32 KiB,
capability-free plugin tool operations, and up to 64 KiB of arguments per call.

The first inference turn freezes the tool selection, component or connection
revision, activation or catalog revision and schema. A proposed installed call
pauses the same run for review. One grant covers those exact arguments in that
workspace and generation. A changed catalog, reactivated plugin or changed
configuration prevents dispatch. The worker passes a successful receipt and
the untrusted result into the next model turn within its remaining budget.
A lost dispatch receipt quarantines the run. Each proposal takes a separate
round. Select a local model when remote services should not receive the chosen
tool's schema or result.

Attach to an existing run with `tenon tui --run RUN_ID` or use `/inspect RUN_ID` inside the terminal. `/inspect` refreshes the selected run and displays its admission timestamp and pinned revisions. `/history` shows each visible chat turn’s run ID and the last journal sequence included in its transcript. Use `/fork SEQ` to branch the selected run at that sequence.

Before granting or denying an effect, run `/approval` to display its input, limits and exact seal. Supply that seal to `/grant` or `/deny`. The service checks the displayed approval and sequence again before accepting the decision.
The browser composer accepts up to four explicitly selected UTF-8 text
attachments, 16 KiB per file and 32 KiB combined. The message and all file
contents share the configured input limit. The selected model receives
the message and file texts in a user-role JSON envelope. Each attachment
has a display name, SHA-256 digest and upload provenance. Files carry no
tool or filesystem permissions. Their immutable manifest is bound to the
owner, session, run and workspace revision at admission. Session history
lists the files and preserves the operator's original message.
