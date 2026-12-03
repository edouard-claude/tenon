#!/usr/bin/env bash
# Runs only on an x86-64 Linux host with a local Docker daemon.
set -euo pipefail
bin=$(realpath "${1:?Tenon executable required}")
fixture=$(realpath scripts/fixtures/codex-model.go)
tmp=$(mktemp -d)
name=tenon-ci-model-$(basename "$tmp" | tr '[:upper:]' '[:lower:]')
cleanup(){
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker image rm "$name" >/dev/null 2>&1 || true
  rm -rf "$tmp"
}
trap cleanup EXIT
bb=docker.io/library/busybox@sha256:5624bb6777cf469b1fb50ae3f981b15d2715ee2fffaf20b9998cfb7843726835
docker pull --platform linux/amd64 "$bb"
curl -fsSL --retry 3 https://github.com/openai/codex/releases/download/rust-v0.173.0-alpha.4.1/codex-x86_64-unknown-linux-musl.tar.gz -o "$tmp/codex.tgz"
echo "53666fd3b1c1b152b564f9a276f4e8018277f19c13f48bdd043d1947adddca40  $tmp/codex.tgz" | sha256sum -c -
tar -xOzf "$tmp/codex.tgz" codex-x86_64-unknown-linux-musl > "$tmp/codex"
echo "d4ecbfd77bf580de8e10c5c6f1044939e85f239338cb47b865bfae282d664dcc  $tmp/codex" | sha256sum -c -
chmod 0555 "$tmp/codex"
mkdir "$tmp/schema" "$tmp/build" "$tmp/workspace"
docker run --rm --user "$(id -u):$(id -g)" --network none --read-only --cap-drop ALL --security-opt no-new-privileges --tmpfs /tmp --env HOME=/tmp --env CODEX_HOME=/tmp --mount type=bind,src="$tmp/codex",dst=/codex,readonly --mount type=bind,src="$tmp/schema",dst=/schema "$bb" /codex app-server generate-json-schema --out /schema
echo "b10b8bc4435e24ea060b2b3f5e6126f651f6412f5c94929d3eea742b5b9d1387  $tmp/schema/codex_app_server_protocol.schemas.json" | sha256sum -c -
CGO_ENABLED=0 go build -o "$tmp/build/model" "$fixture"
cat > "$tmp/build/Dockerfile" <<'DOCKER'
FROM scratch
COPY model /model
USER 65534:65534
ENTRYPOINT ["/model"]
DOCKER
docker build --network none --tag "$name" "$tmp/build"
peer=$(docker run -d --name "$name" --cap-drop ALL --read-only --security-opt no-new-privileges --network none "$name")
docker inspect "$peer" | jq '.[0] | {network:.HostConfig.NetworkMode,networks:(.NetworkSettings.Networks|length),pid:.HostConfig.PidMode,ipc:.HostConfig.IpcMode,privileged:.HostConfig.Privileged,read_only:.HostConfig.ReadonlyRootfs,mount_count:(.Mounts|length),cap_add:.HostConfig.CapAdd,cap_drop:.HostConfig.CapDrop,security:.HostConfig.SecurityOpt}'
cat > "$tmp/config.toml" <<EOF
version=1
[models.review]
kind="codex"
model="fixture-model"
codex_executable="$tmp/codex"
sandbox_profile="review_isolation"
[agents.review]
model="review"
instructions="Fixture."
[agents.review.limits]
max_turns=1
max_tokens=2048
wall_seconds=90
EOF
tenon(){ "$bin" --home "$tmp/state" --config "$tmp/config.toml" "$@"; }
printf 'fixture file\n' > "$tmp/workspace/selected.txt"
printf 'private canary\n' > "$tmp/workspace/unselected.txt"
workspace=$(tenon workspace register "$tmp/workspace" --label fixture | jq -er .id)
seal=$(tenon delegate prepare --profile review --workspace "$workspace" --companion "$peer" --port 8199 --file selected.txt --wall-seconds 90 'fixture prompt' | jq -er .seal)
tenon delegate grant "$seal" >/dev/null
tenon delegate dispatch "$seal" > "$tmp/result.json" &
worker=$!
container=
for _ in $(seq 1 300); do
  container=$(docker ps --filter name=tenon-codex- --format '{{.ID}}' | head -1)
  if [[ -n "$container" ]]; then break; fi
  if ! kill -0 "$worker" 2>/dev/null; then break; fi
  sleep 0.1
done
if [[ -z "$container" ]]; then tenon delegate status "$seal"; exit 1; fi
docker exec "$container" /bin/sh -ec '
  test "$(id -u)" = 65534
  test "$(ls /sys/class/net)" = lo
  test "$(cat /workspace/selected.txt)" = "fixture file"
  test ! -e /workspace/unselected.txt
  test ! -e /var/run/docker.sock
  if touch /workspace/changed || touch /outside; then exit 1; fi
  touch /state/allowed
  grep -q "^NoNewPrivs:[[:space:]]*1" /proc/self/status
  grep -q "^CapEff:[[:space:]]*0000000000000000" /proc/self/status
'
wait "$worker" || { tenon delegate status "$seal"; exit 1; }
jq -e '.mapping.phase=="completed" and .receipt.runner_status=="completed" and (.transcript|tostring|contains("isolated fixture answer"))' "$tmp/result.json"
jq -er '"fixture_receipt_sha256="+.mapping.receipt_ref' "$tmp/result.json"
if tenon delegate dispatch "$seal"; then exit 1; fi


if [[ "${2:-}" == "--live-model" ]]; then
  docker rm -f "$name" >/dev/null
  rm -f "$tmp/build/model"
  weights=SmolLM2-135M-Instruct-Q4_K_M.gguf
  revision=09816acd5d99df7be770d85ea30822623dab342c
  gguf=2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d
  server=ghcr.io/ggml-org/llama.cpp@sha256:f3bf4308f17e330921de2d9e7777c07617ed645dfbe59e7f5cca79523e0cd214
  curl -fsSL --retry 3 --max-time 300 "https://huggingface.co/bartowski/SmolLM2-135M-Instruct-GGUF/resolve/$revision/$weights" -o "$tmp/build/weights.gguf"
  echo "$gguf  $tmp/build/weights.gguf" | sha256sum -c -
  docker pull --platform linux/amd64 "$server"
  cat > "$tmp/build/Dockerfile" <<DOCKER
FROM $server
COPY --chmod=0444 weights.gguf /model/weights.gguf
USER 65534:65534
ENTRYPOINT ["/app/llama-server"]
CMD ["-m","/model/weights.gguf","--alias","smollm2","--host","127.0.0.1","--port","8199","--ctx-size","8192","--parallel","1","--threads","2","--n-gpu-layers","0","--temp","0","--predict","48"]
DOCKER
  docker build --network none --tag "$name" "$tmp/build"
  peer=$(docker run -d --name "$name" --cap-drop ALL --read-only --security-opt no-new-privileges --network none --memory 1g --cpus 2 "$name")
  # Check readiness within the isolated loopback namespace.
  docker run --rm --network "container:$peer" --cap-drop ALL --read-only --security-opt no-new-privileges "$bb" /bin/sh -ec '
    for i in $(seq 1 60); do wget -qO- http://127.0.0.1:8199/health && exit 0; sleep 1; done
    exit 1
  '
  sed -i 's/model="fixture-model"/model="smollm2"/' "$tmp/config.toml"
  seal=$(tenon delegate prepare --profile review --workspace "$workspace" --companion "$peer" --port 8199 --wall-seconds 240 'Reply with a single greeting. Do not call a tool.' | jq -er .seal)
  tenon delegate grant "$seal" >/dev/null
  tenon delegate dispatch "$seal" > "$tmp/live.json" || { tenon delegate status "$seal"; exit 1; }
  jq -e '.mapping.phase=="completed" and .receipt.runner_status=="completed" and (.transcript|length)>0' "$tmp/live.json"
  jq -n --arg commit "${GITHUB_SHA:-}" --arg binary "$(sha256sum "$bin" | cut -d' ' -f1)" \
    --arg codex rust-v0.173.0-alpha.4.1 --arg companion "$server" --arg revision "$revision" --arg gguf "$gguf" \
    --arg receipt "$(jq -er .mapping.receipt_ref "$tmp/live.json")" \
    --arg fixture "$(jq -er .mapping.receipt_ref "$tmp/result.json")" \
    --arg codex_sha "$(sha256sum "$tmp/codex" | cut -d' ' -f1)" \
    --arg schema "$(sha256sum "$tmp/schema/codex_app_server_protocol.schemas.json" | cut -d' ' -f1)" \
    '{test:"T11",source_commit:$commit,target:"x86_64-unknown-linux-gnu",binary_sha256:$binary,
      upstream:$codex,codex_sha256:$codex_sha,schema_sha256:$schema,
      weights:"SmolLM2-135M-Instruct-Q4_K_M",weights_revision:$revision,weights_sha256:$gguf,
      server:$companion,network:"loopback-only",runner_status:"completed",
      fixture_receipt_sha256:$fixture,receipt_sha256:$receipt}' | tee "${TENON_CODEX_REPORT:-/dev/null}"
fi
