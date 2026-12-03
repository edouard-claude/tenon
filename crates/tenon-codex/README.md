# Codex app-server delegation

The inspected Apple Silicon ChatGPT application ships `codex-cli 0.173.0-alpha.4.1`. Tenon pins the executable SHA-256, version and complete default public app-server JSON schema. The Homebrew executable found on the same system reported 0.46.0 and did not provide the schema generator. To verify the pins locally, run the following command. It checks the executable before running it and generates the schema in an empty temporary home.

```sh
python3 crates/tenon-codex/schema/verify.py /Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex
```

## Host contract

`readiness(None)` reports missing confinement. This crate ships no OS isolation backend. An operator must provision an audited backend that binds immutable executable evidence to its launch, enforces a read-only workspace, restricts runtime mounts, subprocesses and network destinations, and terminates descendants on teardown. The backend must protect directories against renames by other users. Upstream authentication, if configured by the operator, belongs to the isolated upstream runtime. Forwarding host environment, authentication tokens, inherited descriptors or user configuration is outside the backend contract.

`delegate` clears the executable environment and sets HOME and CODEX_HOME to a separate runtime directory. It performs the initialization handshake, creates or resumes an authorized thread, checks the returned cwd and read-only policy, and submits one text turn. The read-only profile declines file, command and permission approvals. Unknown requests, account refresh and attestation receive errors. The underlying wire carries no credential relay.

The host supplies durable journal operations for generation fencing, association with the local run, resume authorization, a single-use dispatch claim, acknowledgement and completion. Each child receives a random process-instance identifier. Interruptions require the exact process, thread, turn, generation and run. A terminal notification must match the bound thread and turn on that child's private pipe. An interrupted request remains pending until its terminal notification. Runner completion records only the upstream status. A failure after claiming the dispatch leaves an unknown outcome. The caller must reconcile or adjudicate the durable claim after cancellation or a process crash.

Frames are bounded to 256 KiB including the newline, stdout to 4096 frames and 8 MiB per delegation, and stderr to 8 MiB. The decoder discards all diagnostic content. The maximum prompt size is 32 KiB. The host sets a deadline of at most one hour. Host journal calls and backend construction must be time-bounded independently.

The subprocess fixtures exercise the version gate, handshake, start, resume, denial, fenced interruption, terminal notifications, EOF before acknowledgement, oversize output and timeout. They deliberately run a synthetic local peer. Live upstream authentication, production isolation, durable SQLite integration, reconnect reconciliation and end-to-end model execution require host integration.
