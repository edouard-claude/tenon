# Tenon

Tenon runs local chat and coding workflows with a durable SQLite journal. The CLI, terminal UI, web interface and Rust SDK share run IDs, approvals and recovery state. The native executable embeds the web interface. Model inference uses an explicitly configured MLX or OpenRouter service.

## Start locally

Use the executable for macOS arm64 or Linux x86_64. Download the platform archive and verification files from the [release page](https://github.com/edouard-claude/tenon/releases), verify the package, and put its `tenon/tenon` executable on your path. The [distribution guide](docs/release.md) covers signature verification, system requirements and building from source.

Initialize a private home and start the web server:

```sh
TENON_DATA="$HOME/.local/share/tenon"
tenon --home "$TENON_DATA" init
tenon --home "$TENON_DATA" doctor
tenon --home "$TENON_DATA" serve
```

In a second terminal run `tenon --home "$HOME/.local/share/tenon" login-code`. Open `http://127.0.0.1:7337` and enter the one-time code. Configure your model in Settings. The default agent uses a separate MLX server on loopback. The [profile guide](docs/inference-profiles.md) documents the tested MLX model and the OpenRouter credential.

For a terminal-only first turn, stop the server, then run:

```sh
tenon --home "$TENON_DATA" chat --agent local --jsonl "Say hello."
```

See the guides for [chat and forks](docs/chat.md), [workspace checkpoints](docs/workspace-checkpoints.md), [workflows and schedules](docs/workflow-api.md), [SDK clients](docs/run-sdk.md), [MCP](docs/mcp.md) and [supervised commands](docs/process.md). The [release contract](specification/RELEASE-CONTRACT.md) defines the six gates. Each push check publishes its own [T01–T18 evidence report](docs/conformance.md).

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
