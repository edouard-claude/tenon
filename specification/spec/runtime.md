# Runtime and ownership

    CLI / TUI / Web / MCP server / SDK
                   |
             application services
                   |
     agent loop / workflow / scheduler
                   |
       kernel reducer and run coordinator
                   |
     journal port      effect executor ports
          |                     |
        SQLite          first-party adapters,
                        MCP, Wasmtime, Codex

Workspace units: tenon-core for IDs and domain primitives, tenon-protocol for wire types (native and wasm32-unknown-unknown, no system dependencies), tenon-kernel for pure reduction and typed coordination ports, tenon-runtime for Tokio and composition, tenon-store for SQLite, tenon-sdk for in-process and remote handles. Applications host CLI, TUI, Axum, Askama and browser WASM. Adapter crates own upstream schemas. Kernel builds and tests without Tokio, SQLite, HTTP or model-specific types. The composition root validates a static registry with unique stable names and matching interface versions. Each admitted run freezes definition, contract and workspace revisions. Each attempt freezes adapter and policy revisions. Security changes can revoke existing authority immediately.

Session is a conversation and branch identity. Turn is an immutable submitted input plus resulting history. Run is the unit of admission, cancellation and accounting. Child runs have their own attempts and share an ancestor deadline and reserved budget. Runner identities are opaque adapter references. Attempts have increasing generations within a run. Effects have independently assigned IDs and belong to the planning generation. A workspace is a registered root, with a revision and optional content-addressed checkpoint. Allow one active mutating run tree per workspace, including delegated effects. Sequence conflicting child writes through the root's workspace permit. A second runtime on the same home cannot execute. Other frontends connect to the owner or start an embedded owner when none exists.

Use bounded mailboxes and adapter pools. Reject admission before allocating durable work on queue saturation, or leave an already durable item pending. Schedule fairly across runnable roots. Reserve budget before launching children, cap depth and fan-out, and account for calls whose usage is unknown pessimistically against their reservation. Cancellation propagates to descendants. Confirm quiescence or preserve unknown effects and write permits in quarantine. Never make a slow stream subscriber block journal or executor progress.

Context assembly orders system/runtime constraints, profile instructions, user input and referenced history. Tool data and model output remain untrusted content. Record input references and digest, provider/model, tool descriptor versions, budget and content provenance. Complete tool-call/result pairs stay together. Compact when a profile threshold is reached, with a versioned summary, covered range and source refs. Preserve user-visible transcript and branch-local context. If context still exceeds budget, return a typed limit failure. Exports exclude secrets by policy and include schema and lineage versions. Forks capture source session, run/sequence and checkpoint or explicit absence. Fork and replay cannot dispatch historic effects or inherit approvals. Restore is a distinct previewed operation recording partial outcomes. Only restore into a registered workspace.
