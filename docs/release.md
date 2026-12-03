# Distribution and independent verification

Run `cargo fetch --locked` once to populate the Cargo registry. Install the
WASM target and CLI versions specified in `rust-toolchain.toml` and
`docs/workflow-api.md`. Then run `cargo xtask dist`. The build works offline.
The native executable stays in `target/dist/tenon`. Distribution files appear
under `target/dist/packages/release/<target>`. A shared `CARGO_TARGET_DIR`
relocates both paths. The `--dev` option records a debug profile.

| Baseline native target | Model providers | Isolation and delegation |
| --- | --- | --- |
| macOS arm64 | Local chat requires a separate Apple Silicon MLX service. OpenRouter requires HTTPS and an explicitly configured credential. | Delegated Codex requires a compatible pinned executable and a verified containment backend for the selected operation. |
| Linux x86_64 GNU | OpenRouter requires HTTPS and an explicitly configured credential. The built-in MLX client uses a separately available service. | Delegated Codex requires a compatible pinned executable and a verified containment backend for the selected operation. |

The archive includes the executable, operator documentation, example profiles,
Cargo.lock, an internal SHA-256 manifest, the CycloneDX 1.6 SBOM, build
provenance and third-party notices. The SBOM inventories Cargo packages that
actually emitted compiler artifacts in the native and embedded WASM builds,
including build scripts and proc macros. Package hashes refer to registry
source archives. The application component hash refers to the executable.
Rust's standard library is supplied by the toolchain recorded in provenance.
External providers, installed tools, operating-system libraries and optional
plugin components depend on the deployment.

Build provenance records the actual package version, target, tool versions,
profile, lockfile and binary hashes. A Git checkout records its commit and
dirty state. A CI source archive records its externally supplied commit and
archive digest. Such a checkout lacks Git's working-tree status, so its dirty
state is recorded as unknown. The notices file preserves packaged upstream
notices plus manifest license declarations. Review packages listed without
notice files, nested native libraries and the project's own license before
signing a candidate.

Verify a build's contents on an independent host using an independently
obtained copy of `scripts/verify-release.py` and Python 3.9 or newer.

```sh
python3 scripts/verify-release.py "$package_dir" --target "$target" --commit "$expected_commit"
```

For a signed candidate, provision the trusted release public keyring through
an independent channel. Obtain the detached OpenPGP signature over
`SHA256SUMS`, then supply both paths. The verifier invokes `gpgv`, prints
the signing fingerprint, checks every sidecar, streams the archive without
extracting it and compares every member with its manifest.

```sh
python3 scripts/verify-release.py "$package_dir" --target "$target" --commit "$expected_commit" \
  --keyring "$trusted_keyring" --signature "$package_dir/SHA256SUMS.sig"
```

G6 requires a separately recorded signed verification on another machine
and vulnerability triage for the exact candidate. Record the advisory
database revision, scanner version, affected package versions,
reachability, decisions and owners alongside the signed candidate hash.
The build emits unsigned evidence. Live provider, isolation, performance
and recovery gates have separate acceptance requirements in the release
contract.
