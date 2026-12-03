# Schema catalog

OpenAPI 3.1 describes the HTTP baseline. JSON Schema uses draft 2020-12. Resolve sibling schema references locally. Resource representations with server-managed identifiers use the same definition payload plus metadata in a `definition` property and top-level `id`, `revision` and `status`. Lists return those snapshots in `items`. Extra normative semantics live in the transport contract. For PUT creation of a named definition use `If-None-Match: *`; updates require the quoted current revision. HTTP publication of plugins only references an already staged local component digest. Administrative staging is through a local owner command and never accepts a remote URL. Workspace writes use scoped operations inside workflows/runs. Distinguish schema shape from semantic validation and role access.

- openapi.json describes routes, request bodies, SSE and fixed schemas.
- config.schema.json validates the TOML data model after parsing.
- workflow.schema.json and execution-contract.schema.json describe versioned definitions.
- schedule.schema.json and plugin.schema.json describe configuration inputs.
- event.schema.json and effect.schema.json describe versioned journal and seal preimages. See the state and durability contracts for transitions.
- WIT is in the contracts directory.

Persist run events for admissions, attempt opening/closing, effect state transitions, approval decisions, checkpoints, node transitions, verification evidence, final messages and terminal run outcome. Their durable kinds are `run.transition`, `attempt.transition`, `effect.transition`, `approval.decision`, `workspace.checkpoint`, `node.transition`, `verification.result` and `message.finalized`. Transition events carry from/to, reason and relevant subject IDs. Verification carries criterion verdicts and evidence digests. Finalized messages carry role, message ID and payload artifact reference. Replay fixtures must cover every event kind and earliest supported schema version. The event schema discriminates the payload by kind. Schema changes require a compatibility fixture and a versioned upcaster.
