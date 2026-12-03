# Tenon 1.0.0 release contract

A clean installation must support local chat and coding workflows, remote model inference, delegated Codex, inspectable durable runs, contract-verified workflows, the complete operator web surface, CLI/TUI, SDK, MCP and plugins. Ship one native executable per supported target, user and operator docs, profile examples and repeatable recovery steps. Ship no required feature stubs.

| Gate | Evidence required to close |
|---|---|
| G1 Build and quality | Locked macOS arm64 and Linux x86_64 release builds, formatting, Clippy warnings as errors, workspace tests, schema validation and reproducible published dependency inputs. Pin rustc, browser tooling and protocol versions. T01. |
| G2 Safety and recovery | Fault matrix, journal reconstruction, stale runner rejection, seal verification, cancellation and unknown outcome resolution. Demonstrate operator backup/restore drill and safe shutdown. T02–T06, T17–T18. |
| G3 Orchestration | Validated workflow round trip, parallel subruns, approval and bounded contract correction, crash-safe scheduling. T07–T09. |
| G4 Upstream compatibility | Real OpenRouter, MLX on supported Apple Silicon and Codex live checks with pinned service profiles. MCP interop with independent peers, WIT component smoke and limit tests. Record versions, capabilities, date and sanitized evidence. T10–T13. |
| G5 Product surfaces | Isolated fresh-install run, secure self-hosted run, REST/SSE and SDK interoperability, CLI/TUI and accessible browser functionality across Chromium and Firefox. T14–T16. |
| G6 Distribution | Publish platform support matrix including isolation/delegation compatibility, checksums, signatures, SPDX or CycloneDX SBOM, license notices and vulnerability triage. Verify signed package hashes from a separate machine. |

For baseline targets, document which features require external platform-specific services. One verified local MLX profile on Apple Silicon is mandatory. Unsupported credentials, missing executables or disabled isolation profiles fail readiness with repair instructions per feature. No gate may be closed with fixture evidence alone when live evidence is required. Measure bounded queue behavior, peak memory, event append latency and cancellation responsiveness on documented reference hardware. Publish thresholds in CI before setting the release candidate. A recovery regression or authorization bypass blocks release.

Release evidence records commit, dirty state, toolchain, platform, adapter/runtime versions, config profile, test ID and result, fixture provenance, timing and sanitized logs. Outstanding failures are tracked with an owner and block the affected gate. A release candidate must pass all gates in its exact shipped build.
