# Typed operation and event payloads

Apply JSON Schema shape checks before these semantic checks. IDs have distinct types regardless of the wire representation. Per-operation input fields below are required except where marked optional. Reject unknown fields. Artifacts are immutable digests resolved within current workspace/principal scope. Arrays, strings and decoded content have administrator-configured hard maxima.

| Operation | Arguments | Successful receipt result |
|---|---|---|
| inference.request | model profile, context artifact, declared tool-set revision, max output tokens | finalized message artifact, finish code and optional usage |
| workspace.read | workspace-relative path, byte limit | content artifact and bytes read |
| workspace.write | workspace-relative path, content digest, expected prior digest or absent | prior disposition and new digest |
| process.run | configured command ID, argv, relative cwd, timeout milliseconds | exit status, truncated flag, stdout and stderr artifact refs |
| mcp.invoke | connection ID, tool name, tool descriptor digest, input object | result artifact and protocol disposition |
| delegated.turn | backend profile, input artifact, optional opaque existing thread ID | external thread and turn IDs, terminal status, transcript ref |
| plugin.invoke | component digest, operation ID, input artifact | output artifact validated against the pinned schema |
| verifier.invoke | contract revision, verifier revision, candidate and evidence input refs | criterion statuses and typed evidence refs |

Canonicalize capability names into a sorted unique list before sealing. Populate argument fields with the same normalized spelling described by each adapter contract. Receipt includes action result or structured error. A process exit code is a result value, with caller-defined success criteria. A tool argument failure at preflight is definitive and unsent. Record both fields when applicable. A verifier component can request mediated reads but receives no mutating capability. A plugin invocation which permits nested mediated calls tracks both parent and child effects and cannot terminate successfully while its children are unresolved.

| Event kind | Payload |
|---|---|
| run.transition | from nullable state, to state, reason code, pinned revisions on initial creation |
| attempt.transition | from nullable state, to state, reason code, adapter revision, optional opaque runner ref |
| effect.transition | effect ID, from nullable state, to state, seal digest, reason code, optional receipt ref |
| approval.decision | effect and approval IDs, seal digest, decision, principal ID, expiry |
| workspace.checkpoint | workspace ID, revision, checkpoint digest, optional source checkpoint |
| node.transition | workflow revision, node ID, ordinal, from nullable state, to state, optional output artifact |
| verification.result | contract and verifier revisions, candidate digest, correction ordinal, criterion verdicts with evidence refs |
| message.finalized | session and message IDs, role, content artifact, optional tool-call ID |

Use null from only on initial creation. Event body keys are snake_case, references use the representations in the transport contract, and reason codes are stable lowercase identifiers. An effect appearing outside its planning generation must reference the original generation and identify the reconciliation authority in its receipt. Keep recovery decisions and privilege administration in protected audit records even when no runtime event is written. API response views resolve redacted metadata, never unrestricted local artifact paths.
