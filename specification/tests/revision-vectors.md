# Revision 2 conformance vectors

| Case | Given and action | Expected oracle |
|---|---|---|
| T02.a | Admit at generation 0, claim 1, lose attempt, receive generation 1 output before resuming. Requeue and claim 2. | Both stale callbacks (before and after claim 2) are rejected. Resume itself never allocates an attempt. |
| T04.a | Upstream accepted a write, receipt is lost and opaque adapter has no lookup. Request cancellation while blocked_unknown. | Persist the cancellation latch, perform zero extra writes, retain quarantine across boot. Authorized resolution plus quiescence allows cancelled. |
| T04.b | Repeat with a tested keyed adapter, stable account and documented 24-hour key retention. Recover at 23 hours and again in an independent fixture after expiry. | Same destination/key/bytes only in the first fixture. After expiry require independent lookup or manual evidence. |
| T07.a | Launch the supplied workflow with proposal set to null, then with proposal absent. | Null is delivered to input schema validation. Absence fails binding_missing before inference. Empty pointer selects the entire value. |
| T08.a | Publish zero mandatory criteria, duplicate criterion IDs or verify evidence against an older candidate. | First two publications fail. Stale evidence never yields accepted. |
| T14.a | Replace revision A with B, lose response and retry using same key and If-Match A. Repeat using a fresh key and If-Match A. | First retry reproduces the original success and ETag B; second receives 412. |
| T14.b | Start from snapshot 8, open stream with after=8, disconnect at event 12 then reconnect with after=8 and Last-Event-ID 12. | First durable sequences are 9 and 13 respectively. No duplicate final message in UI. |
| T16.a | Save layout under its own ETag and reread workflow. Race workflow edit against stale layout save. | Moving a node preserves workflow digest; stale workflow reference conflicts. CLI can run the same pinned definition. |

Machine-readable examples in the examples directory are specification fixtures. The seal vector uses ASCII string keys and integer-only values so a compact, sorted JSON serialization produces RFC 8785 bytes for this specific vector. Compare the UTF-8 preimage and SHA-256 with the files provided.
