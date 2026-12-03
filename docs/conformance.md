# Acceptance evidence

The Check workflow attaches `conformance-RUN-ATTEMPT/acceptance.json` to completed push checks for 30 days. The report covers each normative T01–T18 row and lists its setup, required outcome, mapped assertions and remaining gaps. The catalog identifies the exact Rust source files and named CI steps. [Acceptance specification](../specification/tests/acceptance.md) · [Assertion catalog](evidence/acceptance-map.json)

Each check identifies the GitHub job, step number and outcome. Rust cases also carry the line number in the full raw job log. Follow the job URL in `jobs` and inspect the named step, or download its full log with `gh api --allow-escape-sequences repos/OWNER/REPO/actions/jobs/JOB_ID/logs`. The report records log SHA-256, source commit, toolchain where observed, runner labels and job times. The scoped Codex and MCP subprocess steps distinguish the two Cargo executables named `subprocess`.

| Assertion or row state | Meaning |
| --- | --- |
| `passed` | Every required check recorded success in the selected attempt on every mapped runner. The reviewed assertion has no open gap. |
| `failed` | At least one required check recorded a failure. |
| `partial` | Some evidence exists. A required result, a platform, current live evidence or an assertion remains open. |
| `not_observed` | No qualifying result was observed. The individual check records skipped, ignored and absent cases where available. |
| `historical` | A prior live report or a CI run outside the catalog’s reviewed source lineage. Its underlying observations are retained. |

For example, the T04 opaque fixture records zero or one external acceptance, preserves the original identity and reopens the store twice at each of six boundaries. The keyed local-admission fixture checks the target admission count, duplicate settlement, retention expiry, conflicting receipts and restore. Each fixture needs its own recorded execution. The T05 race fixture forces both orderings of claim against revoke and cancel, then verifies `unsent` or `unknown` after recovery. Both rows still require observed test results for the reviewed commit. The clean Linux root filesystem supplies independent T16/T17 observations. Its step emits the `clean-install-restore-linux` artifact, while the native jobs run the pinned browsers. Live OpenRouter/MLX and isolated Codex profile records carry their own tested revisions. [T10 record](evidence/T10-2026-12-03.json) · [T11 record](evidence/T11-2026-12-03.json)

Use the checkout that supplied the catalog and collector for each report while GitHub retains the logs. For the example below use catalog revision `992ae7f`. It uses Python’s standard library and authenticated GitHub CLI read access. Run 47094927875 observed the T05 claim/revoke/cancel ordering test on both platforms. Both native jobs then stopped at the T15 terminal-approval test before reaching the T04 opaque fixture. The report retains the successful and failing cases and their full-log line numbers. [Recorded JSON](evidence/acceptance-47094927875.json) · [GitHub execution](https://github.com/edouard-claude/tenon/actions/runs/47094927875)

```sh
python3 -B scripts/test-conformance.py
python3 -B scripts/conformance.py --repository edouard-claude/tenon \
  --run-id 47094927875 --attempt 1 \
  --expected-commit a1e86e6ec64d371a8cef6d3aca2c413580ea13014fe4c5e4c2047c0a00ba1213 \
  --output acceptance.json
cmp acceptance.json docs/evidence/acceptance-47094927875.json
```

An assertion can specify a later source baseline when an existing test name gains new behavior. Earlier executions of that name remain historical. The earlier run predates the reviewed source baseline. Its test names cannot establish assertions introduced later. Use catalog revision `9a8cffb` to reproduce its archived file. [Historical record](evidence/acceptance-47090110596.json)

On commit `9f8626f`, the workflow itself produced an artifact with two passed, fifteen partial and one failed acceptance row. The downloaded ZIP SHA-256 was `3bf704e76ea5f990b883d6405f290df985030115160e3e2728f34f354387a06b`. Recollecting against that checkout reproduced its JSON byte for byte, including the failed macOS journal-reopen case and the successful Linux result. [GitHub job](https://github.com/edouard-claude/tenon/actions/runs/47096034849/job/144220653471)

T10 can consume an operator-captured live record outside Git. Supply both `--t10-live` and `--t10-distribution` to validate its package and Actions attempt. The dated record remains contextual. [Capture instructions](inference-profiles.md#candidate-evidence-outside-git)

For release evaluation, pass `--strict` with the candidate's run ID, attempt and commit. It exits unsuccessfully after writing the report if any T row remains open. Normal CI retains partial reports so failures can be inspected. G1–G6 also require their own release evidence. [Release contract](../specification/RELEASE-CONTRACT.md)

## Release gate evidence

The per-run acceptance report supplies test observations. The release staging command verifies the additional artifacts for the same commit, Check attempt and two shipped packages before writing its gate report. [Release staging and independent verification](release.md)

| Gate | Evidence used for the candidate |
|---|---|
| G1 | T01, including both native release builds, workspace tests, formatting, native/Wasm Clippy and schema validation. The two build inventories identify locked dependency inputs and native targets. |
| G2 | T02–T06 and T17–T18, including real process loss, the clean Linux restore and shutdown drill, plus append latency and runtime thresholds on both hosts. |
| G3 | T07–T09, including packaged keyboard graph edits and CLI export, parallel workflow execution, gates and contract correction, and scheduling across a crash or restore. |
| G4 | T10–T13, including the candidate macOS MLX/OpenRouter capture, isolated Codex live receipts, independent MCP peers and component execution limits. |
| G5 | T14–T16, including the self-hosted HTTPS test, CLI/TUI/SSE/SDK checks, clean Linux install and pinned offline Chromium and Firefox. |
| G6 | Signed manifests and hashes for both packages, independent verification job receipts, local bundle verification, SBOMs, notices, platform compatibility and archive-specific RustSec dispositions. Public release publication is a subsequent operator action. |
