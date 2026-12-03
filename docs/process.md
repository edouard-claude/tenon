# Supervised commands

A local operator registers a named profile and approves a single sealed invocation. Linux x86_64 requires the local Docker Unix socket and the pinned BusyBox image. The macOS arm64 package records an approved dispatch as `unsent` before claiming it and exposes the receipt through `process status`. Install the image once on the Linux runner.

```sh
docker pull --platform linux/amd64 docker.io/library/busybox@sha256:5624bb6777cf469b1fb50ae3f981b15d2715ee2fffaf20b9998cfb7843726835
printf '%s\n' '{"program":"word_count","max_timeout_ms":5000,"max_output_bytes":4096}' > count.json
tenon process register count count.json
workspace=$(tenon workspace register ./project --label project | jq -r .id)
proposal=$(tenon process prepare --workspace "$workspace" --command count -- -l README.md)
printf '%s\n' "$proposal" | jq .
seal=$(printf '%s\n' "$proposal" | jq -r .seal)
tenon process grant "$seal"
tenon process dispatch "$seal"
tenon process status "$seal"
```

The available programs are BusyBox `wc` (`word_count`, optional `-c`, `-l` or `-w`), `sha256sum` (`sha256`) and `sleep` (1 to 60 seconds). File operands are captured before approval, relative to the registered workspace and optional `--cwd`. The seal pins the profile revision, registration epoch, executable image, workspace revision, file digests, arguments, timeout and expiry. Each invocation sees only its selected snapshot, mounted read-only.

Use `tenon process show NAME` to read the current epoch. Updating a profile requires `register NAME FILE --expected-epoch EPOCH`. Disabling it uses `disable NAME --expected-epoch EPOCH`. Both actions invalidate existing grants. Dispatch captures stdout and stderr in separate content-addressed artifacts. The receipt records truncation, exit status and observed descendant quiescence. Ctrl-C requests cancellation and waits for container cleanup.

Following supervisor loss, `tenon recover` marks an unclaimed invocation unsent. A dispatch claim with no terminal receipt becomes unknown and the run enters quarantine. The receipt identifies the specific container as `tenon-command-<seal>` for operator inspection. Automatic replay is disabled.
