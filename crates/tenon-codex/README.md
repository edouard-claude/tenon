# Codex app-server delegation

The inspected Apple Silicon ChatGPT application ships `codex-cli 0.173.0-alpha.4.1`. Tenon pins the executable SHA-256, version and complete default public app-server JSON schema. The Homebrew executable found on the same system reported 0.46.0 and did not provide the schema generator. To verify the pins locally, run the following command. It checks the executable before running it and generates the schema in an empty temporary home.

```sh
python3 crates/tenon-codex/schema/verify.py /Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex
```

## Host contract

`readiness(None)` reports missing confinement. The Linux x86-64 container profile requires an explicit local model companion and the pinned Linux Codex binary. The CLI stages only files named in the sealed proposal. Other platforms require their own verified backend. The backend must protect directories against renames by other users. Upstream authentication, if configured by the operator, belongs to the isolated upstream runtime. Forwarding host environment, authentication tokens, inherited descriptors or user configuration is outside the backend contract.

`delegate` clears the executable environment and sets HOME and CODEX_HOME to a separate runtime directory. It performs the initialization handshake, creates or resumes an authorized thread, checks the returned cwd and read-only policy, and submits one text turn. The read-only profile declines file, command and permission approvals. Unknown requests, account refresh and attestation receive errors. The underlying wire carries no credential relay.

The host supplies durable journal operations for generation fencing, association with the local run, resume authorization, a single-use dispatch claim, acknowledgement and completion. Each child receives a random process-instance identifier. Interruptions require the exact process, thread, turn, generation and run. A terminal notification must match the bound thread and turn on that child's private pipe. An interrupted request remains pending until its terminal notification. Runner completion records only the upstream status. A failure after claiming the dispatch leaves an unknown outcome. The caller must reconcile or adjudicate the durable claim after cancellation or a process crash.

Frames are bounded to 256 KiB including the newline, stdout to 4096 frames and 8 MiB per delegation, and stderr to 8 MiB. The decoder discards all diagnostic content. The maximum prompt size is 32 KiB. The host sets a deadline of at most one hour. Host journal calls and backend construction must be time-bounded independently.

The subprocess fixtures exercise the version gate, handshake, start, resume, denial, fenced interruption, terminal notifications, EOF before acknowledgement, oversize output and timeout. They deliberately run a synthetic local peer. The SQLite journal persists the process, thread, turn, identity binding, receipt and claim. Recovery closes a preclaim mapping as unsent and quarantines a claimed turn whose terminal result is missing. The Linux integration test uses the release-pinned app-server and a deterministic local Responses peer. It exercises the container boundary and does not attest a hosted account or live model.

## Linux operator commands

Set `kind="codex"`, `sandbox_profile="review_isolation"`, an absolute
`codex_executable` and the model name in the selected configuration profile.
The Linux x86-64 executable comes from release `rust-v0.173.0-alpha.4.1`.
Tenon verifies its SHA-256 before permitting execution. Provision the exact
BusyBox image printed below and a local model container with a Responses API
listening on its own loopback interface. Start the companion with
`--network none --cap-drop ALL --security-opt no-new-privileges --read-only`
and no mounted volumes. Bake any model weights into its image.

```sh
docker pull --platform linux/amd64 docker.io/library/busybox@sha256:5624bb6777cf469b1fb50ae3f981b15d2715ee2fffaf20b9998cfb7843726835
tenon --config profile.toml delegate prepare --profile review --workspace "$workspace" --companion "$container_id" --port 8199 --file README.md 'Summarize README.md'
tenon delegate grant "$seal"
tenon --config profile.toml delegate dispatch "$seal"
tenon delegate status "$seal"
```

The dedicated turn container shares the companion's loopback namespace. It
runs as uid 65534 with capabilities removed, a read-only root, bounded writable
tmpfs, process, CPU and memory limits, and a deadline inside the container.
The host mounts only the pinned executable and selected file snapshots. The
profile starts with an empty upstream home for each turn. The journal permits
authenticated thread continuation only for a settled, matching original
mapping with a stable upstream identity. New CLI proposals start new threads.
Use `tenon recover` after supervisor loss and inspect the receipt before
adjudicating an unknown outcome. A model completion is upstream runner evidence.

A macOS Seatbelt probe on Apple Silicon completed the upstream initialization
handshake. The stock app-server rejected thread creation because it could not
synchronize its managed preferences. The CLI does not enable native macOS
delegation from that result.

On Linux, `bash scripts/test-isolated-codex.sh /path/to/tenon --live-model`
also builds a companion containing the pinned 105 MB SmolLM2 135M Q4_K_M
weights and a pinned llama.cpp Responses server. The downloads occur before
the isolated containers start. The test requires a nonempty assistant
transcript and prints the SHA-256 of the completion receipt.

The journal's process instance identifies the delegated OCI container as
`tenon-codex-<process_instance>`. This lets the operator check the original
runner's existence and quiescence when investigating a lost supervisor.
