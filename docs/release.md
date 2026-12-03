# Distribution and independent verification

Run `cargo fetch --locked` once to populate the Cargo registry. Install the
WASM target and CLI versions specified in `rust-toolchain.toml` and
`docs/workflow-api.md`. Then run `cargo xtask dist`. The build works offline.
The native executable stays in `target/dist/tenon`. Distribution files appear
under `target/dist/packages/release/<target>`. A shared `CARGO_TARGET_DIR`
relocates both paths. The `--dev` option records a debug profile.

| Baseline native target | Model providers | Isolation and delegation |
| --- | --- | --- |
| macOS arm64 | Local chat requires a separate Apple Silicon MLX service. OpenRouter requires HTTPS and an explicitly configured credential. | The adapter pins the inspected macOS Codex executable. Delegation also requires a verified isolation backend. The packaged CLI does not currently configure one. |
| Linux x86_64 GNU | OpenRouter requires HTTPS and an explicitly configured credential. The built-in MLX client uses a separately available service. | The adapter pins the Linux musl Codex app-server executable. The explicit delegation profile uses a read-only container and a local model companion in a network-isolated namespace. Test this profile with the packed binary using `scripts/test-isolated-codex.sh` on a Docker host. G4 requires a successful live turn on the release candidate. |

The archive includes the executable, the project’s MIT LICENSE, operator documentation, example profiles,
Cargo.lock, an internal SHA-256 manifest, the CycloneDX 1.6 SBOM, build
provenance and third-party notices. The SBOM inventories Cargo packages that
actually emitted compiler artifacts in the native and embedded WASM builds,
including build scripts and proc macros. Package hashes refer to registry
source archives. The application component hash refers to the executable.
The standard library is supplied by the toolchain recorded in provenance. Its upstream notice ships under `licenses/rust/`.
External providers, installed tools, operating-system libraries and optional
plugin components depend on the deployment.

Build provenance records the actual package version, target, tool versions,
profile, lockfile and binary hashes. A Git checkout records its commit and
dirty state. A CI source archive records its externally supplied commit and
archive digest. Such a checkout lacks Git's working-tree status, so its dirty
state is recorded as unknown. The notices file preserves packaged upstream
notices plus manifest license declarations. Review packages listed without
notice files and nested native libraries before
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


For an offline RustSec scan, obtain a clean advisory database checkout and
the `cargo-audit` executable in advance. Scan the lockfile shipped inside the
verified archive and retain the resulting report with the candidate.

```sh
python3 scripts/audit-release.py "$package_dir" --db "$rustsec_checkout" \
  --scanner "$cargo_audit" --output "$evidence_dir/rustsec.json"
```

The report identifies the advisory commit and scanner, separates compiled
packages from other lockfile entries, and records warnings alongside
vulnerabilities. A compiled vulnerability exits with status 1. Scanner or
input failures exit with status 2. The offline scan skips yanked-package
checks. It does not cover native system libraries or replace an operator’s
reachability assessment. CI keeps unsigned candidate artifacts for seven days
and verifies them on a separate runner. The executable, notices and SBOM can
be inspected without publishing a release.

On 2026-12-03 the macOS arm64 debug package was scanned with cargo-audit
0.23.0 and RustSec database 469edb06225dcd3108eb63c4280b8818a22af072.
The scan found zero compiled vulnerability advisories after updating
libsqlite3-sys to 0.39.1 (RUSTSEC-2026-0459) and url to 2.5.9
(RUSTSEC-2026-0592). Removing Askama's unused configuration feature also
removed basic-toml from the build. Two unmaintained dependencies remain:
chrono 0.4.45 (RUSTSEC-2026-0543) and chrono-tz 0.10.4 (RUSTSEC-2026-0555).
Both are used by the scheduler; neither advisory lists a patched version.
The release operator must review these findings and record a disposition
for the exact release candidate. CI retains the per-target JSON reports.

### GitHub Actions signing

A maintainer can manually dispatch **Sign checked packages** on main with the
ID of a successful push run of **Check** for that same commit. Both native
packages must still be available. The signing jobs independently recheck each
candidate's release profile, target, recorded commit and contents. Cosign
then signs the exact bytes of each SHA256SUMS manifest with the workflow's
short-lived GitHub OIDC identity. Sigstore records the signing event in its
public transparency log.

Separate read-only jobs download the original packages and signature bundles
to fresh runners. They check the package and verify the GitHub issuer, exact
workflow identity and signing commit. Their job summaries identify the source
run, commit, package and manifest hashes. Retain those summaries, the original
Check artifacts, the RustSec reports and the two Sigstore bundles for the
candidate. Both workflows expire artifacts after seven days. The signing
workflow creates no tag or GitHub Release. A completed signing and verification
run is required for signed-candidate evidence.

To verify a downloaded candidate independently, install Cosign 3.1.6 from a
trusted source and obtain the expected commit and target independently.
Cosign obtains Sigstore's public trust material. Then run:

```sh
cosign verify-blob --bundle "$bundle" \
  --certificate-identity 'https://github.com/edouard-claude/tenon/.github/workflows/sign-packages.yml@refs/heads/main' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-github-workflow-sha "$expected_commit" "$package_dir/SHA256SUMS"
python3 scripts/verify-release.py "$package_dir" --release --target "$target" --commit "$expected_commit"
```

## Runtime measurement

Each baseline CI runner tests its packaged server using a bounded queue and a
loopback streaming fixture. The two pending slots must reject a third admission
with HTTP 429. Timing starts just before the cancellation request and ends
when the inspector reports a final or quarantined disposition. Peak RSS is the
OS high-water mark for the server process over the full test, including shutdown.

| Measurement | CI limit |
| --- | ---: |
| Journal append p95 over 100 events with SQLite synchronous FULL | 250 ms |
| HTTP run admission p95 over 16 completed requests | 500 ms |
| Cancellation to observed disposition | 2,000 ms |
| Peak native server RSS during the fixture | 256 MiB |

The thresholds are regression limits for this workload. Each run stores
`append.json` and `runtime.json` under its runtime-measurements artifact,
including the binary digest, commit, platform, workload and results.

## Clean Linux installation and restore drill

The Check job `clean-install-restore` verifies the GNU release archive and builds
a scratch image from its executable and the exact ELF interpreter and libraries
reported by the runner's `ldd`. Each invocation uses a read-only root filesystem,
a numeric unprivileged user, and Docker's `none` network. A host HTTP client
enters the server's network namespace and requires loopback as its only
interface. The server image contains neither a shell nor a language runtime.

The drill initializes a fresh home, checkpoints a file, imports a workflow and
grants a gate with a bound input. It exchanges a single-use browser code and
retrieves the editor's hashed CSS, bootstrap, bindings and WASM. It backs up
while the server accepts session writes and restores into a separate home that
has no mount for the original home. The restored sessions must form a consistent
prefix of the acknowledged writes. The drill also damages a copy of a packed
artifact and checks that restore rejects it before publishing the database.

The `clean-install-restore-linux` artifact identifies the archive and image,
the rootfs file hashes, the workflow and checkpoint, the observed write boundary,
audit and replay digests, restored artifact digest, local asset responses and
both SIGTERM exit codes. The final CLI replay must match byte for byte after
the restored server exits. The pinned Chromium and Firefox jobs exercise browser
execution and keyboard editing separately. Migration and storage-fault tests
run in the Rust suite.
