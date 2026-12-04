# Distribution and independent verification

Run `cargo fetch --locked` once to populate the Cargo registry. Install the
WASM target and CLI versions specified in `rust-toolchain.toml` and
`docs/workflow-api.md`. Then run `cargo xtask dist`. The build works offline.
The native executable stays in `target/dist/tenon`. Distribution files appear
under `target/dist/packages/release/<target>`. The archive carries the versioned schemas, WIT, acceptance contract and recovery documentation. A shared `CARGO_TARGET_DIR`
relocates both paths. The `--dev` option records a debug profile.

| Baseline native target | Model providers | Isolation and delegation |
| --- | --- | --- |
| macOS arm64 | Local chat requires a separate Apple Silicon MLX service. OpenRouter requires HTTPS and an explicitly configured credential. | The adapter pins the macOS Codex executable. Delegation is unavailable because the package has no verified macOS isolation backend. Sealed process dispatch also records an unsent receipt on this target. |
| Linux x86_64 GNU | OpenRouter requires HTTPS and an explicitly configured credential. The built-in MLX client uses a separately available service. | The adapter pins the Linux musl Codex app-server executable. The explicit delegation profile uses a read-only container and a local model companion in a network-isolated namespace. Sealed BusyBox process profiles use the same Docker host with a separately pinned image. Test delegation with the packed binary using `scripts/test-isolated-codex.sh` on a Docker host. G4 requires a successful live turn on the release candidate. |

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
profile, lockfile and binary hashes. The packager runs the native executable
with `--version` and requires it to agree with Cargo. It records the Mach-O
minimum macOS version or highest required ELF glibc symbol version, and the
linked dynamic libraries, in `native_abi`. These are loader requirements of the
actual binary. Baseline test coverage uses GitHub's macOS 15 arm64 and Ubuntu
24.04 x86_64 runners.

A Git checkout records its commit and dirty state. CI records the GitHub
source archive's commit and SHA-256. It compares the extracted source files,
executable bits and additional files to that archive, excluding the root
build and runtime output directories. Candidate verification requires a clean
source tree. The notices file preserves packaged upstream licenses and notices.
For registry crates that omit their repository license, the build matches
Cargo’s upstream revision and SPDX declaration to a vendored upstream file and
records its source URL and SHA-256 in `repository_notices`. Release packaging
fails when a compiled dependency still lacks its notice. Review nested native
libraries and the per-target advisory disposition before signing.

Verify a build's contents on an independent host using an independently
obtained copy of `scripts/verify-release.py` and Python 3.9 or newer.

```sh
python3 scripts/verify-release.py "$package_dir" --release --version 1.0.0 --target "$target" --commit "$expected_commit"
```

For a signed candidate, provision the trusted release public keyring through
an independent channel. Obtain the detached OpenPGP signature over
`SHA256SUMS`, then supply both paths. The verifier invokes `gpgv`, prints
the signing fingerprint, checks every sidecar, streams the archive without
extracting it and compares every member with its manifest.

```sh
python3 scripts/verify-release.py "$package_dir" --release --version 1.0.0 --target "$target" --commit "$expected_commit" \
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
removed basic-toml from the build. The scan also flagged
chrono 0.4.45 (RUSTSEC-2026-0543) and chrono-tz 0.10.4 (RUSTSEC-2026-0555)
as unmaintained. The scheduler and runtime now use Jiff with bundled IANA
time zone data. CI retains a new RustSec report for each release target.
[The dependency maintenance audit](dependency-audit.md) records the status
of every locked package on 2026-12-04 and the findings left to the release
operator.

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
run, commit, package and manifest hashes. Each runner uploads a verification
receipt tying both run attempts to the manifest and bundle digests. Retain those receipts, the original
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
python3 scripts/verify-release.py "$package_dir" --release --version 1.0.0 --target "$target" --commit "$expected_commit"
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

## Evaluating a 1.0.0 candidate

Keep the candidate commit, both package manifests, binary hashes, Check run and
attempt together. Run the acceptance collector in strict mode for that revision.
Check each row against the release contract before publishing. A successful
unsigned build or a successful signing workflow establishes only its own checks.

| Gate | Evidence for the exact candidate | Owner of outstanding evidence |
| --- | --- | --- |
| G1 | Successful locked Check on both baseline targets, schema validation, clean provenance, compiled CLI version and target-specific package verification. | Build maintainer |
| G2 | Passing T02–T06 and T17–T18, clean-install/restore JSON, successful recovery after shutdown and passing queue, latency and memory reports from both runners. | Runtime maintainer |
| G3 | Passing T07–T09 including the workflow, contract correction and restart scheduling cases. | Workflow maintainer |
| G4 | Passing T10–T13. Capture the real OpenRouter and pinned Apple Silicon MLX text and tool checks on the candidate, isolated Linux Codex receipts, independent MCP interop and WIT component limits. The dated live JSON files identify their original source revisions. | Integration maintainer |
| G5 | Passing T14–T16, clean Linux install, authenticated self-hosting/TLS tests, Chromium/Firefox with keyboard and fallback, CLI/TUI/SDK interoperability. | Client maintainer |
| G6 | Both manifests verified against their signature bundles on fresh runners, platform matrix and ABI records, per-target SBOM and notices, dated RustSec database/scanner and explicit disposition of each finding. | Release maintainer |

Each release copy should retain the acceptance JSON, restore and runtime
measurements, per-target archive and sidecars, vulnerability reports and
signature bundles beyond the Actions artifact expiry. Run the live checks
and record their sanitized output before citing a shipped binary as verified.
The component, process and delegation capabilities depend on the target and
operator-selected profiles described above.

### Stage the flat release assets

Use a clean checkout of the exact candidate, Python 3.9+, the GitHub CLI
with read access to Actions, and a separately obtained Cosign 3.1.6.
Record the full Git SHA-256 and both run IDs and attempt numbers.
The Check and Sign runs must have succeeded for this commit on main.
Capture T10 with the original macOS Actions ZIP as described in
`docs/inference-profiles.md`. Stage the assets before the seven-day artifact expiry.

```sh
python3 -B scripts/stage-release.py \
  --commit "$candidate" --check-run "$check_run" --check-attempt "$check_attempt" \
  --sign-run "$sign_run" --sign-attempt "$sign_attempt" \
  --t10 "$records/T10-live.json" --triage "$records/advisory-dispositions.json" \
  --cosign "$trusted_cosign" --output "$records/tenon-1.0.0-assets"
```

Omit `--triage` on the first pass. When compiled warnings exist, the tool
prints a template bound to both archive hashes and the exact database revisions.
The release owner fills in the public `owner` and `reachability` fields and a
`decision` of `risk-accepted`, `mitigated` or `unreachable` for each finding.
Save the completed template as the file passed to `--triage`. An unresolved
finding blocks staging. A compiled vulnerability always blocks staging.

The tool validates each artifact's Actions digest and producing job in the
selected attempt. It independently verifies both signed manifests and requires
the corresponding fresh-runner receipts. It reruns strict T01–T18 acceptance
with the original T10 package and capture. It checks the two RustSec reports,
four measurement files, Linux scratch installation and restore, and live isolated
Codex receipts. It writes a new flat directory only after every check passes.

Each target has its directly downloadable release tarball, its original
`-distribution.zip`, and a target-qualified `-SHA256SUMS.sigstore.json`.
The ZIP retains `<target>/SHA256SUMS` and all matching sidecars under their
signed names. Unzip the distribution, set `package_dir` to that target
directory and `bundle` to its target-qualified Sigstore file, then run the
two independent verification commands above. The tarball is byte-identical to
the copy in the distribution ZIP.

The evidence ZIP contains `gates.json`, the strict acceptance report,
the candidate-bound live records, scans, reviews, measurements, signature
receipts and `sources.json` with Actions job URLs, artifact IDs and ZIP hashes.
The unsigned `release-inventory.json` lists hashes and byte counts of all
other staged files for the publisher's transfer check. The signed manifests
authenticate the actual packages.
