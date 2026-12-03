# Implementation epics

Milestones are merge units. The release requires all epics. Each epic must include negative tests, operator-facing diagnostics, and an end-to-end case through its normal entry point.

| Epic | Depends on | Stories and concrete outputs | Acceptance |
|---|---|---|---|
| E01 Workspace and boundaries | none | Pin toolchain and dependency lock. Set package dependency rules. Implement IDs, protocol and operation schemas. Add deterministic fake clock, fixture harness and schema checks. Compile native and browser protocol targets. | T01 |
| E02 Durable runtime | E01 | Build pure reducers, bounded admission and actor mailboxes. Implement local home lock, transaction compare-and-append, projection rebuild and event upcasters. Crash-test event publication and stale fencing. Add startup and readiness commands. | T02, T03, T17 |
| E03 Effect supervisor | E02 | Implement adapter capability descriptors, typed seal construction and executor validation. Add approval records and dispatch claims. Implement receipts, quarantine, reconciliation and explicit cancellation. Build capability file handlers and supervised process profile. | T04–T06 |
| E04 Agent execution | E03 | Add revisioned profiles, context assembly, streaming and compaction. Add budget reservation, child runs and workspace checkpoints. Verify local branch/fork/export with fixtures. Drive feature through CLI and SDK. | T07, T15, T18 |
| E05 Workflow and scheduler | E04 | Parse and validate typed graph. Interpret bound inputs and failure/approval branches. Persist node transitions and evidence, correction counters, schedule cursor and fire dedupe. Add restart, DST and overlapping-fire tests. | T07–T09 |
| E06 Providers and delegation | E03, E04 | Implement OpenRouter and MLX contract adapters with capability discovery/probes and normalized responses. Implement pinned Codex app-server subprocess supervision, approval routing, interrupt, quarantine and recovery. Add doctor output and live compatibility matrix. | T10, T11 |
| E07 MCP and plugin host | E03, E04 | Implement MCP client discovery/revision and server allowlisted commands over stdio and HTTP. Implement native composition, local component staging, WIT validation, quotas, revocation and audit. Publish a minimal test component and MCP journal fixtures in implementation repo. | T12, T13 |
| E08 Server and clients | E04–E07 | Implement scoped HTTP mutation/read services, idempotency and SSE. Provide SDK modes and CLI/TUI parity as applicable. Add cookie/bearer separation, CSRF, protected admin and artifact surfaces. | T14, T15 |
| E09 Web and visual editor | E08 | Serve progressive Askama pages. Add WASM chat and inspector, keyboard-operable workflow graph, validation/conflict handling and semantic import/export. Build hashed embedded assets with Cargo. | T16 |
| E10 Operational release | E01–E09 | Prove backup/restore, process shutdown, migrations, resource bounds and live matrix. Produce SBOM, checksums, signed packages, user/operator guides, support matrix and evidence bundle. Run clean-install acceptance from release binaries. | T01–T18 |

Suggested vertical path: fixture chat with status and journal, then recovery and effects, then workflow and external adapters, then the full operator interfaces. Each merge keeps earlier entry points operational. Do not expose preview commands in the final package as completed features. Record the approved design and updated conformance cases if the proposed baseline changes.
