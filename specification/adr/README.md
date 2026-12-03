# Architecture decision records

| ADR and status | Decision and rationale | Consequence and gate |
|---|---|---|
| 001 Confirmed | Stable Rust 2024 microkernel with typed boot composition. Keep agent frameworks above the boundary. | Compile kernel independently and check normal and WASM protocol targets. T01. |
| 002 Confirmed, mechanics proposed | SQLite semantic journal, single runtime per home, serialized run owners and monotonic generations. Durable causal order simplifies recovery. | Advisory home lock plus commit predicates. Fence does not revoke remote work. T02–T04. |
| 003 Confirmed, mechanics proposed | Six phases with sealed typed effects and executor-side authorization. Persist dispatch before crossing the boundary. | Unknown outcomes block automatic duplication. T04–T06. |
| 004 Confirmed | OpenRouter and MLX over inference HTTP. Codex app-server delegates an entire turn. | Codex has distinct capability and recovery semantics. Test three live adapters. T10–T11. |
| 005 Confirmed, ABI scope proposed | Linked trusted native adapters and restricted Wasmtime components with WIT. Version the ABI around tool and verifier actions. | Native code shares host trust. Plugins have no ambient resources. T13. |
| 006 Confirmed | Axum and Askama with progressive HTML/CSS and Rust browser WASM. Supersedes Svelte and handwritten JavaScript proposals. | Cargo and wasm-bindgen distribution with embedded assets. T16. |
| 007 Confirmed, semantics proposed | Workflow DAG, scoped children, scheduler and optional versioned acceptance. | Static bounded graph and correction semantics, per-fire identity. T07–T09. |
| 008 Confirmed, profile proposed | CLI, TUI, HTTP, embeddable SDK and MCP client/server share app services. | Native client contracts, resumable SSE and authenticated remote mode. T12, T14–T16. |
| 009 Proposed baseline | Local single-principal installation with named admin, operator and viewer roles in self-hosted mode. | Workspace scope enforced per request. Shared SQLite filesystem deployments are rejected. T02, T14. |
| 010 Proposed baseline | User-owned registered workspaces, capability-scoped file access, supervised read-only commands and explicit delegated sandbox profiles. | Fail closed when requested confinement cannot be proven. T06, T11, T14. |
