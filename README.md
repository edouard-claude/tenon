# Tenon

Tenon is a local-first runtime for durable agent execution. The development build includes
a crash-recoverable SQLite journal, workspace registration, text chat with
OpenRouter and MLX adapters, immutable workflow and schedule registries,
a Wasmtime component host and MCP transports.

The [implementation epics](specification/IMPLEMENTATION.md) define the full
scope. The [release contract](specification/RELEASE-CONTRACT.md) and
[acceptance matrix](specification/tests/acceptance.md) track the evidence
required for 1.0. Each push check publishes a [T01–T18 evidence report](docs/conformance.md).
The 1.0 release gates are open.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo check -p tenon-protocol --target wasm32-unknown-unknown --locked
uv run --locked --script scripts/check-schemas.py
```

## Local commands

```sh
cargo run --locked -- --home /path/to/tenon-home init
cargo run --locked -- --home /path/to/tenon-home doctor
cargo run --locked -- workflow validate specification/examples/workflow.json
cargo run --locked -- --home /path/to/tenon-home replay RUN_ID --after 0
```

Validation checks the static graph and prints a deterministic topological
order. Replay reads up to 1,000 committed events after the provided sequence.

The journal allocates an attempt generation on each claim. Opening a
format 1 home saves a verified SQLite backup beside the database before
transactionally upcasting its history. Legacy admissions with an empty
revision map reference the original envelope hash. Opening a home and
running `doctor` both verify journal deltas and the persisted read views.

Use `tenon --home HOME backup FILE` to snapshot the database, its
journal deltas and inventoried content-addressed blobs. When the server owns the
home, backup reads a pinned SQLite snapshot while the owner continues writing.
Restore with `tenon --home NEW_HOME restore FILE`. Both commands
verify the staged database before publishing it and refuse to overwrite existing data.

`tenon workflow import FILE` publishes a definition. Replacements require
`--if-match REVISION`. Use `workflow list`, `workflow show` and `workflow export`
to inspect revisions. Layout edits have a separate revision. Upgrading a format
3 home creates an independent backup with its artifact inventory before adding
the workflow tables.

Use `tenon schedule create FILE` with a registered workspace ID and a published
workflow revision. `schedule preview ID` shows candidate slots without claiming
them. `schedule tick ID` processes one bounded batch under the local owner,
records each disposition, and queues each admitted run in the same transaction.
The server polls enabled schedules, admits due slots within queue capacity and
starts queued scheduled workflows under the configured active-run limit. Restarting
the server picks up already-admitted slots. Gates still require an explicit decision.
Inspect committed slots with `schedule fires ID`. Use `schedule enable`,
`disable` or `update` with the current `--if-match` revision.


See [chat and session history](docs/chat.md) for profile selection, forks and
context compaction. The [workflow HTTP API](docs/workflow-api.md) documents
local authentication, conditional writes, pagination and idempotency.
