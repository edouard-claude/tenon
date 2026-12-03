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
