# Tested inference profiles

Create and update model definitions through the [operator settings editor or API](settings.md).

On 3 December 2026, Tenon streamed text and decoded one schema-validated
function call with each profile below. Both services reported token usage.
The test validates the function name and arguments before returning. Its
synthetic echo call never runs a local tool. The [recorded results](evidence/T10-2026-12-03.json)
include the source commit, platform, durations and service identifiers.

| Profile | Endpoint | Model |
| --- | --- | --- |
| MLX on Apple Silicon | Loopback, mlx-lm 0.32.2 | Qwen/Qwen3-0.6B at c1899de289a04d12100db370d81485cdf75e47ca |
| OpenRouter | https://openrouter.ai/api/v1 | liquid/lfm-3-1.7b:free |

For MLX, set `MODEL_SNAPSHOT` to the absolute directory of the pinned model
snapshot. Use the same absolute path as the profile's `model` so that this
server version also advertises it in its model catalog.

```sh
HF_HUB_OFFLINE=1 uvx --python 3.12 --from 'mlx-lm==0.32.2' mlx_lm.server \
  --model "$MODEL_SNAPSHOT" --host 127.0.0.1 --port 8080 \
  --allowed-origins http://127.0.0.1:8080 \
  --chat-template-args '{"enable_thinking":false}'
```

For OpenRouter, select the model ID explicitly. Its deployment, quotas and
availability are managed by OpenRouter. Set `secret_ref = "openrouter_api_key"`
for the official HTTPS endpoint to use an exported `OPENROUTER_API_KEY`.
A scoped `TENON_SECRET_OPENROUTER_API_KEY` takes precedence.

Set `TENON_CONFIG` to your private TOML file. Run each profile separately.
The remote probe submits two short requests against the selected account.

```sh
tenon --config "$TENON_CONFIG" models probe mlx --live
tenon --config "$TENON_CONFIG" models probe openrouter --live
```

Run these commands with the verified executable from the macOS release package to validate the shipped build. The JSON result records the catalog match, model, provider, streamed text check, structured call check, usage availability and elapsed time.

## Candidate evidence outside Git

Use Python 3.11 or later on Apple Silicon and the original Actions artifact ZIP from the candidate's `Check` attempt. Preserve this ZIP alongside the result. The collector checks the Actions digest and upload job, verifies the release manifest, SBOM and executable hash, then extracts the executable to a temporary directory. The operator supplies the actual MLX service version and immutable model revision. A Hugging Face snapshot path is converted to its public model identifier and checked against that revision.

The configuration must select the live loopback MLX endpoint and the official OpenRouter HTTPS endpoint with structured tools enabled. Both probes issue a catalog request and two synthetic inference requests. Capture the selected release with the service already running and its credential in the existing process environment.

```sh
mkdir -p "$PROOF_DIR"
gh api "repos/edouard-claude/tenon/actions/artifacts/$ARTIFACT_ID/zip" > "$PROOF_DIR/distribution.zip"
python3 -B scripts/t10_evidence.py \
  --repository edouard-claude/tenon --run-id "$RUN_ID" --attempt "$ATTEMPT" --commit "$COMMIT" \
  --distribution "$PROOF_DIR/distribution.zip" --output "$PROOF_DIR/T10.json" \
  --config "$TENON_CONFIG" --home "$PROOF_DIR/home" \
  --mlx-profile "$MLX_PROFILE" --openrouter-profile "$OPENROUTER_PROFILE" \
  --mlx-version "$MLX_VERSION" --mlx-revision "$MLX_REVISION"
python3 -B scripts/conformance.py \
  --repository edouard-claude/tenon --run-id "$RUN_ID" --attempt "$ATTEMPT" --expected-commit "$COMMIT" \
  --t10-live "$PROOF_DIR/T10.json" --t10-distribution "$PROOF_DIR/distribution.zip" \
  --output "$PROOF_DIR/acceptance.json"
```

`ARTIFACT_ID` identifies the `unsigned-distribution-macos-15` upload from that attempt. The evidence files remain in the operator’s chosen directory. Each result records a public model identifier, profile, catalog tool capability, streamed-text and schema-validation checks, duration and usage availability. A provider can omit token usage. The operator’s live observations and the GitHub package identity have separate provenance. Reusing a different binary, archive, commit or upload invalidates the binding.
