# State machines

Each row is an allowed transition plus durable evidence. Reducers reject all other transitions. Terminal state means no further execution under that run identity. A retry after terminal state starts a linked new run. Reconciliation is independently authorized from execution.

| Run origin | Trigger and guard | Target |
|---|---|---|
| none | Validate config, pin revisions, admit once | queued |
| queued | Atomically increment generation, open a new attempt, claim mailbox and reserve limits | running |
| running | Sealed operation or workflow requires human gate | awaiting_approval |
| awaiting_approval | Approval consumed or denied. Denial classifies the operation and follows its failure edge if present | running |
| running | Contract enabled, all required work has runner success and effects settled | verifying |
| verifying | Failed criteria and correction budget available. Persist failed criterion IDs, next correction ordinal and evidence | running |
| verifying | All mandatory criteria pass | succeeded |
| running | Runner complete, all required nodes and effects resolved, no contract | succeeded |
| queued, running, awaiting_approval, verifying, interrupted | Cancel command or deadline. Persist intent and stop new dispatch | cancelling |
| cancelling | All children stopped and all effects classified without uncertainty | cancelled |
| running, awaiting_approval, verifying, cancelling | Runtime loss at a recoverable checkpoint | interrupted |
| running, awaiting_approval, verifying, cancelling, interrupted | Open ambiguous effect or external runner ownership | blocked_unknown |
| blocked_unknown | All uncertainty resolved with receipts, proved non-dispatch or audited adjudication and quiescence | interrupted |
| interrupted | Resume reevaluates authority and checkpoint, then enqueues without allocating a generation. Latched cancellation routes directly to cancelling | queued or cancelling |
| running, awaiting_approval, verifying | Definitive failure or exhausted correction budget with all effects settled | failed |

Attempt lifecycle: created -> active -> completed / aborted / lost. Claim owns one generation. Admission starts at generation zero. Loss closes the active attempt in the interrupt transaction. Each claim allocates the next generation exactly once. Require both the active-attempt flag and an exact generation match for every runner write. Abort only completes once termination is established or loss is recorded. Unstoppable runners remain quarantined. The session's conversation, runner state, terminal run outcome and verifier verdict are independently queryable.

| Effect origin | Trigger and guard | Target |
|---|---|---|
| none | Validate typed arguments, resolve adapter and seal | prepared |
| prepared | Gate evaluated, cancelled or expired | awaiting_approval / authorized / denied / unsent |
| awaiting_approval | Exact grant consumed, denial recorded, deadline or cancellation | authorized / denied / unsent |
| authorized | Commit dispatch intent under current fence or stop | intent_recorded / unsent |
| intent_recorded | Executor repeats fence, policy, deadline and seal checks, atomically claims dispatch | dispatching / unsent |
| dispatching | Record durable receipt or proof of non-dispatch | succeeded / failed / unsent |
| dispatching | Disconnect, process loss, uncertain timeout, ambiguous receipt | unknown |
| unknown | Authoritative reconciliation or privileged audited adjudication | succeeded / failed / unsent |

A definite adapter rejection must establish the relevant side-effect disposition. A partial outcome is recorded with structured evidence and is unknown if unresolved side effects remain. Absence of a reply establishes no effect disposition. Receipt finalization and run progression may be separate commits. Review cannot erase a successful effect. Duplicate identical receipts are idempotent, conflicting receipts quarantine with an audit event. Manual resolution records actor, evidence and risk attribution. It cannot clear a live runner's write permit without establishing quiescence.

Node transitions are pending to ready, skipped or cancelled; ready to running or cancelled; running to succeeded, failed, waiting_gate, blocked_unknown or cancelled. A waiting gate resumes running on grant, fails on denial and cancels on cancellation. An ambiguous active gate enters blocked_unknown. A blocked node can resume running only after reconciliation and fresh authority, or close as failed or cancelled when quiescent. A missing eligible edge skips the downstream node once all its predecessors have resolved. Unknown blocks descendants. Bounded retries use a new node execution ordinal and a new effect ID only after failure is definitive or the original effect is known unsent. Contract corrections have their own ordinal and budget.

When several branches are active, awaiting_approval describes a run for which every runnable branch is waiting on a human decision. An open gate in one branch can coexist with running in another. A blocked_unknown run accepts cancellation by durably latching it and retaining quarantine. Once evidence resolves all uncertainty it enters interrupted, then cancelling and finally cancelled after quiescence. Verify/resume and correction scheduling must check the cancellation latch before dispatch. A repeated cancel returns the current projection. Terminal outcomes remain immutable. A late conflicting receipt opens an independent incident and quarantines the workspace without rewriting a terminal run.
