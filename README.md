# Tenon

**A local-first Rust runtime for coding agents and durable workflows.**

Start a run in the terminal, review a proposed change in the browser, and inspect the result from Rust. All three clients follow the same run ID. Tenon records inputs, approvals and outcomes in a SQLite journal on the machine you control.

[![Check](https://github.com/edouard-claude/tenon/actions/workflows/check.yml/badge.svg?branch=main)](https://github.com/edouard-claude/tenon/actions/workflows/check.yml) · [Quickstart](#quickstart) · [Example workflow](#a-review-in-three-steps) · [Design credits](#design-credits) · [MIT license](LICENSE)

## Why Tenon?

A coding agent proposes a file edit. You approve it. The machine restarts before you see the result. Did the edit happen, and is it safe to try again?

Tenon records the proposed operation before dispatch and binds approval to its exact contents. After a restart, it can show the recorded receipt or flag an uncertain outcome for reconciliation. Replaying the journal reconstructs the history without repeating the edit.

The same principle applies to a workflow's result. A review can finish, fail a required criterion, and return for a bounded correction. The workflow author decides what counts as accepted.

## A review in three steps

The included review workflow reads the proposal, pauses for a human decision, then passes the reviewer's actual output to the summarizer. You can inspect the execution order without a model or credentials.

```console
$ tenon workflow validate specification/examples/workflow.json
["review","approval","summary"]
```

The definition is ordinary JSON. Edit it in the browser or keep it in Git. Tenon stores graph layout separately, so moving a node leaves the executable definition's digest intact. [Workflow definition](specification/examples/workflow.json) · [Run it against a registered workspace](docs/workflow-api.md)

## Quickstart

From a checkout with Rustup installed, build the native executable and its embedded web interface. The repository pins the Rust toolchain and WebAssembly target. The distribution guide covers macOS arm64 and Linux x86_64, package contents and signature verification. [Distribution guide](docs/release.md) · [Releases](https://github.com/edouard-claude/tenon/releases)

```sh
cargo install --locked --version 0.2.130 wasm-bindgen-cli
cargo fetch --locked
cargo xtask dist
export PATH="$PWD/target/dist:$PATH"
```

Initialize the runtime and start the server. You can use the interface and import the example workflow before configuring inference.

```sh
TENON_DATA="$HOME/.local/share/tenon"
tenon --home "$TENON_DATA" init
tenon --home "$TENON_DATA" doctor
tenon --home "$TENON_DATA" serve
```

In a second terminal, run `./target/dist/tenon --home "$HOME/.local/share/tenon" login-code` from the checkout. Open `http://127.0.0.1:7337`, enter the one-time code and open **Local runtime** → **Settings** to configure a model. Select **New session** to choose a workspace and an agent. The console defaults to English and uses French when preferred by the browser, including regional variants such as `fr-CA`. The conversation shows the proposed diff, its approval controls and the execution journal. Use Cmd/Ctrl+K to switch sessions. On Apple Silicon, MLX LM serves a local model. OpenRouter uses an explicitly configured endpoint, model and credential. [Tested inference profiles](docs/inference-profiles.md)

## What you can build

| Task | How Tenon handles it |
| --- | --- |
| Continue a long coding session | Stream a turn, fork at a committed sequence, or export the transcript with its lineage. [Chat and history](docs/chat.md) |
| Review filesystem changes | Register a workspace, checkpoint its files and inspect a restore plan before applying it. [Workspace guide](docs/workspace-checkpoints.md) |
| Run recurring reviews | Pin a workflow revision, schedule it in an IANA time zone and inspect the disposition of each due slot. [Workflows and schedules](docs/workflow-api.md) |
| Integrate another application | Use the embedded or HTTP Rust client. Subscribe by event sequence, detach, reconnect or explicitly cancel. [Run API and SDK](docs/run-sdk.md) |
| Extend the runtime | Connect an MCP peer, stage a versioned WebAssembly component, or grant a supervised read-only command on supported Linux systems. [MCP](docs/mcp.md) · [WIT interface](specification/contracts/tenon-plugin.wit) · [Process profiles](docs/process.md) |

The CLI and web interface ship in one native executable. A separate model service supplies inference. Isolated Codex delegation uses the documented Linux profile. [Platform and isolation matrix](docs/release.md)

## Design credits

Three projects shaped the design of Tenon. Each influenced a different part of the runtime.

| Project | What we learned from it |
| --- | --- |
| [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) | Its plugin composition made dependencies and lifecycle ownership explicit. Tenon carries that idea into its typed startup registry and versioned component interface. |
| [OpenFox](https://github.com/co-l/openfox) | Its contract-driven workflows inspired Tenon's distinction between finishing a run and accepting its result, including verification and bounded correction. |
| [Rig](https://github.com/0xPlaygrounds/rig) | Its Rust provider abstractions and typed hooks informed the boundary between inference, streaming and tool execution. |

Two upstream projects also run alongside Tenon. MLX LM serves the local Apple Silicon inference profile. OpenAI's Codex app-server supplies the protocol for isolated delegated turns. [MLX LM](https://github.com/ml-explore/mlx-lm) · [Codex app-server](https://github.com/openai/codex/tree/main/codex-rs/app-server)

## Development and release checks

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo check -p tenon-protocol --target wasm32-unknown-unknown --locked
uv run --locked --script scripts/check-schemas.py
```

Each push produces a report for 18 acceptance scenarios, including process loss, stale approvals, independent MCP peers and offline browser use. A release also requires live provider checks against the shipped binaries and independent verification of both signed packages. [Acceptance matrix](specification/tests/acceptance.md) · [Reading the evidence](docs/conformance.md) · [Release contract](specification/RELEASE-CONTRACT.md)

Tenon is distributed under the [MIT license](LICENSE). Packaged third-party components carry their own notices.
