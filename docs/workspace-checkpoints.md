# Local file checkpoints

Register a workspace with `tenon workspace register ROOT --label LABEL`.
Capture up to 128 named regular files with
`tenon workspace checkpoint ID path/to/file other/file`. The response includes
the source run and checkpoint digest. The file set and its original contents
are immutable artifacts included in journal backups. The ceiling is 16 MiB per
file and 64 MiB for the selection.

Use `tenon workspace diff ID --source-run RUN` to compare the captured files.
For a restore, run `tenon workspace restore preview ID --source-run RUN`.
Review its paths and both the observed and target digests. Approve that exact
five-minute plan with `tenon workspace restore apply ID --run PREVIEW_RUN
--approve-plan PLAN_DIGEST`. A changed observation requires a new preview.

An approved plan replaces modified files and recreates missing files within
existing parent directories. It preserves files outside the selection.
Each published file gets its own receipt. Inspect the restore run after an
interruption to see completed writes and unresolved effects. A successful
restore records filesystem results independently of any external provider or
tool outcome. These commands require exclusive Tenon home ownership and the
registered workspace root.

### Owner REST API

Start `tenon serve --workspace-root /absolute/project` to permit HTTP registration of that directory. Repeat the flag for additional directories. The default allowlist is empty. Registration checks the canonical path and the directory identity pinned at startup. Submit the canonical root and its label with `POST /v1/workspaces`. Read its
registered revision with `GET /v1/workspaces/{id}`. The list accepts
`limit` and its returned opaque `cursor`. All POSTs require an
`Idempotency-Key`. Browser sessions also require the CSRF header.

`POST /v1/workspaces/{id}/checkpoint` with `{}` or an optional string
`label` snapshots regular files below the registered directory handle.
The inventory allows 128 files, 4,096 directory entries and 32 levels.
It excludes protected VCS/hook metadata and temporary write names.
Links, special entries, filesystem crossings and oversized inventories
reject the checkpoint. Explicit CLI file selections remain available.
The response identifies the run, checkpoint digest and workspace revision.
`GET /v1/workspaces/{id}/diff` compares the latest checkpoint, or a
specific source via `?source_run=RUN_ID`.

For `POST /v1/workspaces/{id}/restore`, provide the checkpoint digest,
`"mode":"preview"` and the registered workspace digest as
`expected_revision`. Review the returned changes and `plan` digest.
Submit `"mode":"execute"` with a new key, the same checkpoint and that
exact plan digest as `expected_revision`. Execution checks the pinned
workspace, operator, file observations and plan expiry. Retrying the
successful execute request with its original key returns the original
receipt without rewriting any files.

The Rust SDK exposes `register_workspace`, `workspace`, `workspace_diff`, `checkpoint` and `restore` on both client modes. The HTTP server checks its startup allowlist. The embedded owner selects the local directory directly. Both modes use the same revision, request-key and restore-plan checks.
