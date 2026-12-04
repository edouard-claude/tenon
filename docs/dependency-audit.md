# Dependency maintenance audit

Audit date: 2026-12-04. Scope: the working tree that follows `cab52fd`, after the
Jiff 1.1.0 and jsonschema 0.64.1 updates described below. A different lockfile
needs a new audit.

## Method

Every registry package in `Cargo.lock`, `examples/plugins/echo/Cargo.lock` and the
three `scripts/*.py.lock` files was checked at its exact locked version against:

- the RustSec advisory database through `cargo deny check advisories`
  (cargo-deny 0.20.2, default configuration, both Cargo lockfiles: `advisories ok`),
- the crates.io or PyPI record of the locked version (yanked flag, latest
  version, date of the newest release),
- the declared source repository (GitHub archive flag and last push, maintainer
  notices in the README of every archived repository),
- the published support policy where the locked line is behind the latest one.

Classification:

- **Frozen or abandoned (confirmed)**: an advisory, an archived repository or a
  maintainer statement says so.
- **Maintenance verified**: no such signal, the locked version is not yanked, and
  the maintainers published a release or pushed to the repository after
  2025-12-04.
- **Undetermined**: no negative signal and no activity in the last twelve months.
  Age alone is not treated as abandonment, and a clean RustSec result alone is
  not treated as maintenance.

Limits: PyPI packages have no RustSec equivalent in this audit, so their
vulnerability status was not scanned. Repository activity was read for GitHub
and Codeberg only. Runner images, container images pinned by digest, model
weights and the Go test fixture were not audited beyond what the tool table
states.

## Summary

| Registry | Packages | Verified | Undetermined | Frozen or abandoned |
| --- | --- | --- | --- | --- |
| crates.io | 339 | 312 | 26 | 1 |
| PyPI | 53 | 45 | 7 | 1 |

No locked version is yanked. No RustSec advisory applies to either Cargo lockfile.

## Confirmed findings

| Package | Where | Evidence | Disposition |
| --- | --- | --- | --- |
| cfg-if 1.0.5 | Transitive in both Cargo lockfiles, through most of the graph (getrandom, ahash, crc32fast, encoding_rs and others) | rust-lang archived the repository. The README states that `cfg_select!` (stable since Rust 1.95) replaces the crate and that it will only receive breakage and security fixes. | Cannot be removed without replacing its dependents. Owner decision required: accept the announced security-fix-only freeze or block the release. |
| rfc3987 1.3.8 (PyPI) | `scripts/check-schemas.py.lock`, through `jsonschema[format]`. Development tool, not shipped. | The GitHub repository is archived and its README moves development to Codeberg, where the last activity is 2024-12-03. The last PyPI release is 2018-07-29. | Owner decision required. Dropping the `format` extra or moving to a jsonschema release that uses `rfc3987-syntax` would remove it. |
| chrono 0.4.45, chrono-tz 0.10.4 | Removed | RUSTSEC-2026-0543 and RUSTSEC-2026-0555 (unmaintained). | Replaced by Jiff. |
| jiff 0.2.46 | Removed | Jiff 1.0.0 was released on 2026-11-15 with an indefinite commitment to 1.x. 0.2.46 was published the same day and is the last 0.2 release. Fixes in 1.0.1 to 1.1.0 were not released on 0.2. | Updated to jiff 1.1.0. |
| lazy_static 1.5.1 | Removed | rust-lang-nursery archived the repository. The README states that `std::sync::LazyLock` replaces the crate. It was pulled in by `fraction` through jsonschema 0.33.0. | Removed by updating jsonschema to 0.64.1, which also drops fraction, num, num-complex, num-iter, num-rational and uuid. |

## Direct dependencies behind their latest release

The locked version is not the newest stable one. "Line" says what could be
established about support for the locked line.

| Crate | Locked | Latest | Line |
| --- | --- | --- | --- |
| askama | 0.14.0 | 0.16.1 | 0.14.0 dates from 2025-04-23, latest is 0.16.1. No statement on 0.14. Undetermined. |
| base64 | 0.22.1 | 0.23.1 | 0.22.1 dates from 2024-04-30, latest is 0.23.1 (also locked transitively). Undetermined. |
| getrandom | 0.2.17 | 0.4.3 | 0.2, 0.3 and 0.4 are all locked through different dependents. 0.2.17 was published 2026-01-11, so the old line still receives releases. |
| getrandom | 0.3.4 | 0.4.3 | See above. |
| hmac | 0.12.1 | 0.13.0 | 0.12.1 dates from 2022-02-17, latest is 0.13.0 (RustCrypto). No statement on 0.12. Undetermined. |
| hyper | 1.12.0 | 1.13.0 | Same 1.x line, one minor behind. |
| reqwest | 0.12.28 | 0.13.5 | 0.12.28 dates from 2025-12-22, latest is 0.13.5. No statement on 0.12. Undetermined. |
| rusqlite | 0.41.1 | 0.43.0 | 0.41.1 was published 2026-10-28, after 0.42. The line still receives releases. Verified. |
| ryu-js | 0.2.2 | 1.0.4 | Only through serde_jcs 0.1.0. 0.2.2 dates from 2021-12-16, latest is 1.0.4. Undetermined. |
| serde_jcs | 0.1.0 | 0.4.0 | 0.1.0 dates from 2020-11-13. The repository is active and 0.4.0 was released 2026-11-22. No statement on 0.1. Undetermined. An update changes canonical JSON code that feeds stored digests and needs byte-for-byte checks. |
| sha2 | 0.10.9 | 0.11.3 | 0.10.9 dates from 2025-04-30, latest is 0.11.3 (RustCrypto). No statement on 0.10. Undetermined. |
| toml | 0.9.12+spec-1.1.0 | 1.2.3+spec-1.1.0 | 0.9.12 dates from 2026-02-10, latest is 1.2.3. No statement on 0.9. Undetermined. |
| toml_edit | 0.25.15+spec-1.1.0 | 0.25.21+spec-1.1.0 | Same 0.25 line, patch releases behind. |
| ulid | 1.2.1 | 3.0.0 | 1.2.1 dates from 2025-03-17, latest is 3.0.0. No statement on 1.x. Undetermined. |
| wasm-encoder | 0.247.0 | 0.264.0 | Follows the pinned Wasmtime line. |
| wasm-encoder | 0.254.2 | 0.264.0 | See above. |
| wasmparser | 0.247.0 | 0.264.0 | Follows the pinned Wasmtime line. |
| wasmparser | 0.254.2 | 0.264.0 | See above. |
| wasmtime | 48.0.10 | 51.0.0 | 48 is an LTS release (multiples of 12, supported 24 months per the Wasmtime release policy). 48.0.10 was published 2026-11-19. Verified. |
| wit-bindgen | 0.57.1 | 0.64.0 | Example plugin only. 0.57.1 against 0.64.0. Undetermined. |

serde_urlencoded 0.7.1 (direct, also required by axum and reqwest) and subtle
2.6.1 (direct) are current but have had no release or push in twelve months:
undetermined.

## Undetermined packages

No negative signal, no release and no repository push since 2025-12-04.

| Registry | Package | Locked | Newest release | Last push | Lockfile |
| --- | --- | --- | --- | --- | --- |
| PyPI | isoduration | 20.11.0 | 2020-11-01 | 2021-11-26 | check-schemas |
| PyPI | rfc3339-validator | 0.1.4 | 2021-05-12 | 2022-12-26 | check-schemas |
| PyPI | uri-template | 1.3.0 | 2023-06-21 | n/a | check-schemas |
| PyPI | h11 | 0.16.0 | 2025-04-24 | 2025-04-24 | test-mcp-sdk |
| PyPI | jsonschema-specifications | 2025.9.1 | 2025-09-08 | n/a | check-schemas,test-mcp-sdk |
| PyPI | referencing | 0.36.2 | 2025-10-13 | n/a | check-schemas |
| PyPI | referencing | 0.37.0 | 2025-10-13 | n/a | test-mcp-sdk |
| crates.io | num-cmp | 0.1.0 | 2017-03-02 | 2020-02-03 | main |
| crates.io | fallible-streaming-iterator | 0.1.9 | 2018-05-02 | 2019-03-10 | main |
| crates.io | fnv | 1.0.7 | 2020-05-14 | 2024-03-20 | main |
| crates.io | core_detect | 1.0.0 | 2021-05-09 | 2022-09-24 | main |
| crates.io | vcpkg | 0.2.15 | 2021-06-19 | 2025-02-01 | main |
| crates.io | untrusted | 0.9.0 | 2021-07-13 | 2023-09-04 | main |
| crates.io | serde_urlencoded (direct) | 0.7.1 | 2022-01-17 | 2024-08-13 | main |
| crates.io | scopeguard | 1.2.0 | 2023-07-17 | 2023-07-17 | main |
| crates.io | httpdate | 1.0.3 | 2023-08-13 | 2024-12-22 | main |
| crates.io | termcolor | 1.4.1 | 2024-01-10 | 2024-12-31 | main |
| crates.io | web-time | 1.1.0 | 2024-03-01 | 2025-01-27 | main |
| crates.io | heck | 0.5.0 | 2024-03-12 | 2025-08-09 | main,echo |
| crates.io | strsim | 0.11.1 | 2024-04-02 | 2025-11-27 | main |
| crates.io | subtle (direct) | 2.6.1 | 2024-06-24 | 2024-08-03 | main |
| crates.io | version_check | 0.9.5 | 2024-07-25 | 2024-07-25 | main |
| crates.io | unicode-xid | 0.2.6 | 2024-09-19 | 2025-09-12 | echo |
| crates.io | sync_wrapper | 1.0.2 | 2024-11-20 | 2024-11-20 | main |
| crates.io | outref | 0.5.2 | 2025-01-15 | 2025-05-22 | main |
| crates.io | ppv-lite86 | 0.2.21 | 2025-03-09 | 2025-11-18 | main |
| crates.io | bytecount | 0.6.9 | 2025-06-03 | 2025-06-03 | main |
| crates.io | adler2 | 2.0.1 | 2025-06-09 | 2025-06-09 | main |
| crates.io | winapi-util | 0.1.11 | 2025-09-07 | 2025-09-07 | main |
| crates.io | unicode-general-category | 1.1.0 | 2025-09-16 | 2025-09-16 | main |
| crates.io | is_terminal_polyfill | 1.70.2 | 2025-10-21 | 2025-10-21 | main |
| crates.io | once_cell_polyfill | 1.70.2 | 2025-10-21 | 2025-10-21 | main |
| crates.io | borrow-or-share | 0.2.4 | 2025-11-02 | 2025-11-02 | main |

## Build, test and release tools

| Tool | Pin | Finding |
| --- | --- | --- |
| Rust toolchain | 1.98.1 (`rust-toolchain.toml`) | Not checked against the Rust release schedule in this audit. |
| actions/upload-artifact | v7.0.2 at `cf430e0` | Latest release, SHA matches the tag, runs on node24. Verified. |
| actions/download-artifact | v8.0.2 at `9000827` | Latest release, SHA matches the tag, runs on node24. Verified. |
| astral-sh/setup-uv | v10.4.2 at `36300ba` | Latest release (2026-12-03), SHA matches the tag, runs on node24. Verified. |
| Swatinem/rust-cache | `d1527c8`, no version comment in the workflow | The SHA is tag v2.9.3, the latest release, runs on node24. Verified. |
| wasm-bindgen CLI | 0.2.130 | Latest release. Verified. |
| cosign | v3.1.6, SHA-256 pinned | Latest release (2026-11-25). Verified. |
| playwright (PyPI) | 1.65.3 | Latest release (2026-12-01). Verified. |
| mlx-lm | 0.32.2 | Latest release (2026-10-16), repository active. Verified. |
| mcp (PyPI) | 1.27.0 | Latest is 2.3.0. Support for 1.x was not established. Undetermined. |
| openapi-spec-validator (PyPI) | 0.7.2 | Latest is 0.9.0. Undetermined. |
| Codex app-server | `rust-v0.173.0-alpha.4.1`, SHA-256 pinned | A pre-release. Stable `rust-v0.174.0` was published 2026-12-04. Pre-releases carry no support statement. Owner decision required. |
| llama.cpp and BusyBox images | Pinned by digest in `scripts/test-isolated-codex.sh` | Upstream repositories are active. The digests were not mapped to a release. Undetermined. |
| uv | Installed by setup-uv, version not pinned in the workflows | Upstream active, latest 0.13.12. |

## Appendix: every locked package

Columns: registry, package, locked version, latest version, date of the newest
release of the package, last repository push, status, lockfile.

| Registry | Package | Locked | Latest | Newest release | Last push | Status | Lockfile |
| --- | --- | --- | --- | --- | --- | --- | --- |
| PyPI | annotated-types | 0.8.0 | 0.8.0 | 2026-07-23 | 2026-10-27 | verified | test-mcp-sdk |
| PyPI | anyio | 4.16.0 | 4.16.0 | 2026-11-01 | 2026-12-02 | verified | test-mcp-sdk |
| PyPI | arrow | 1.4.0 | 1.4.0 | 2025-10-18 | 2026-06-22 | verified | check-schemas |
| PyPI | attrs | 26.1.0 | 26.1.0 | 2026-03-19 | n/a | verified | check-schemas,test-mcp-sdk |
| PyPI | certifi | 2026.11.20 | 2026.11.20 | 2026-11-20 | 2026-11-20 | verified | check-schemas,test-mcp-sdk |
| PyPI | cffi | 2.1.1 | 2.1.1 | 2026-08-03 | 2026-12-03 | verified | test-mcp-sdk |
| PyPI | charset-normalizer | 3.5.3 | 3.5.3 | 2026-11-23 | 2026-12-01 | verified | check-schemas |
| PyPI | click | 8.5.1 | 8.5.1 | 2026-11-06 | 2026-11-16 | verified | test-mcp-sdk |
| PyPI | cryptography | 51.0.0 | 51.0.1 | 2026-12-04 | 2026-12-04 | verified | test-mcp-sdk |
| PyPI | fqdn | 1.6.0 | 1.6.0 | 2026-09-28 | 2026-12-01 | verified | check-schemas |
| PyPI | greenlet | 3.5.6 | 3.5.6 | 2026-09-14 | 2026-11-01 | verified | test-packed-web |
| PyPI | h11 | 0.16.0 | 0.16.0 | 2025-04-24 | 2025-04-24 | undetermined | test-mcp-sdk |
| PyPI | httpcore | 1.0.9 | 1.0.9 | 2025-04-24 | 2026-01-08 | verified | test-mcp-sdk |
| PyPI | httpx | 0.29.0 | 0.29.0 | 2026-11-26 | 2026-11-26 | verified | test-mcp-sdk |
| PyPI | httpx-sse | 0.4.3 | 0.4.3 | 2025-10-10 | 2025-12-13 | verified | test-mcp-sdk |
| PyPI | idna | 3.20 | 3.21 | 2026-12-04 | 2026-12-04 | verified | check-schemas,test-mcp-sdk |
| PyPI | isoduration | 20.11.0 | 20.11.0 | 2020-11-01 | 2021-11-26 | undetermined | check-schemas |
| PyPI | jsonpointer | 3.12 | 3.12 | 2026-11-11 | 2026-11-28 | verified | check-schemas |
| PyPI | jsonschema (direct) | 4.26.0 | 4.26.0 | 2026-01-07 | 2026-11-30 | verified | check-schemas,test-mcp-sdk |
| PyPI | jsonschema-path | 0.3.4 | 0.5.0 | 2026-05-19 | 2026-07-27 | verified | check-schemas |
| PyPI | jsonschema-specifications | 2025.9.1 | 2025.9.1 | 2025-09-08 | n/a | undetermined | check-schemas,test-mcp-sdk |
| PyPI | lazy-object-proxy | 1.13.0 | 1.13.0 | 2026-10-20 | 2026-10-17 | verified | check-schemas |
| PyPI | mcp (direct) | 1.27.0 | 2.3.0 | 2026-10-02 | 2026-12-01 | verified | test-mcp-sdk |
| PyPI | openapi-schema-validator | 0.6.3 | 0.9.0 | 2026-04-27 | 2026-11-09 | verified | check-schemas |
| PyPI | openapi-spec-validator (direct) | 0.7.2 | 0.9.0 | 2026-05-20 | 2026-08-17 | verified | check-schemas |
| PyPI | pathable | 0.4.4 | 0.6.0 | 2026-05-19 | 2026-08-17 | verified | check-schemas |
| PyPI | playwright (direct) | 1.65.3 | 1.65.3 | 2026-12-01 | 2026-12-04 | verified | test-packed-web |
| PyPI | pycparser | 3.12 | 3.12 | 2026-10-22 | 2026-12-02 | verified | test-mcp-sdk |
| PyPI | pydantic | 2.14.4 | 2.14.4 | 2026-11-19 | n/a | verified | test-mcp-sdk |
| PyPI | pydantic-core | 2.50.5 | 2.50.5 | 2026-11-19 | n/a | verified | test-mcp-sdk |
| PyPI | pydantic-settings | 2.16.4 | 2.16.4 | 2026-12-03 | 2026-12-03 | verified | test-mcp-sdk |
| PyPI | pyjwt | 2.15.1 | 2.15.1 | 2026-09-28 | 2026-11-30 | verified | test-mcp-sdk |
| PyPI | python-dateutil | 4.0.0 | 4.0.0 | 2026-11-01 | 2026-12-01 | verified | check-schemas |
| PyPI | python-dotenv | 1.2.4 | 1.2.4 | 2026-10-01 | 2026-11-09 | verified | test-mcp-sdk |
| PyPI | python-multipart | 0.0.34 | 0.0.34 | 2026-11-16 | 2026-12-03 | verified | test-mcp-sdk |
| PyPI | pywin32 | 312 | 312 | 2026-06-04 | 2026-12-01 | verified | test-mcp-sdk |
| PyPI | pyyaml | 6.0.4 | 6.0.4 | 2026-11-20 | 2026-11-20 | verified | check-schemas |
| PyPI | referencing | 0.36.2 | 0.37.0 | 2025-10-13 | n/a | undetermined | check-schemas |
| PyPI | referencing | 0.37.0 | 0.37.0 | 2025-10-13 | n/a | undetermined | test-mcp-sdk |
| PyPI | requests | 2.34.2 | 2.34.2 | 2026-05-14 | 2026-12-03 | verified | check-schemas |
| PyPI | rfc3339-validator | 0.1.4 | 0.1.4 | 2021-05-12 | 2022-12-26 | undetermined | check-schemas |
| PyPI | rfc3987 | 1.3.8 | 1.3.8 | 2018-07-29 | 2024-01-11 | frozen | check-schemas |
| PyPI | rpds-py | 2026.9.1 | 2026.9.1 | 2026-10-04 | n/a | verified | check-schemas,test-mcp-sdk |
| PyPI | six | 1.17.0 | 1.17.0 | 2024-12-04 | 2026-02-23 | verified | check-schemas |
| PyPI | sse-starlette | 3.7.1 | 3.7.1 | 2026-11-22 | 2026-11-22 | verified | test-mcp-sdk |
| PyPI | starlette | 1.10.0 | 1.10.0 | 2026-10-24 | n/a | verified | test-mcp-sdk |
| PyPI | typing-extensions | 4.16.0 | 4.16.0 | 2026-07-02 | 2026-12-01 | verified | check-schemas,test-mcp-sdk |
| PyPI | typing-inspection | 0.4.5 | 0.4.5 | 2026-11-04 | 2026-12-01 | verified | test-mcp-sdk |
| PyPI | tzdata | 2026.6 | 2026.6 | 2026-10-28 | 2026-12-02 | verified | check-schemas |
| PyPI | uri-template | 1.3.0 | 1.3.0 | 2023-06-21 | n/a | undetermined | check-schemas |
| PyPI | urllib3 | 2.8.0 | 2.8.0 | 2026-09-15 | 2026-12-02 | verified | check-schemas |
| PyPI | uvicorn | 0.55.0 | 0.55.0 | 2026-11-28 | 2026-12-03 | verified | test-mcp-sdk |
| PyPI | webcolors | 25.10.0 | 25.10.0 | 2025-10-31 | 2026-10-17 | verified | check-schemas |
| crates.io | addr2line | 0.26.1 | 0.27.1 | 2026-08-01 | 2026-12-02 | verified | main |
| crates.io | adler2 | 2.0.1 | 2.0.1 | 2025-06-09 | 2025-06-09 | undetermined | main |
| crates.io | ahash | 0.8.15 | 0.8.15 | 2026-11-28 | 2026-12-04 | verified | main |
| crates.io | aho-corasick | 1.1.5 | 1.1.5 | 2026-08-03 | 2026-08-10 | verified | main |
| crates.io | allocator-api2 | 0.2.22 | 0.4.0 | 2026-11-26 | 2026-11-26 | verified | main |
| crates.io | anstream | 1.0.1 | 1.0.1 | 2026-12-02 | 2026-12-02 | verified | main |
| crates.io | anstyle | 1.0.15 | 1.0.15 | 2026-12-02 | 2026-12-02 | verified | main |
| crates.io | anstyle-parse | 1.0.1 | 1.0.1 | 2026-12-02 | 2026-12-02 | verified | main |
| crates.io | anstyle-query | 1.1.6 | 1.1.6 | 2026-12-02 | 2026-12-02 | verified | main |
| crates.io | anstyle-wincon | 3.0.11 | 3.0.12 | 2026-12-02 | 2026-12-02 | verified | main |
| crates.io | anyhow | 1.0.105 | 1.0.105 | 2026-11-23 | 2026-11-23 | verified | main,echo |
| crates.io | arbitrary | 1.5.0 | 1.5.0 | 2026-10-06 | 2026-10-06 | verified | main |
| crates.io | askama (direct) | 0.14.0 | 0.16.1 | 2026-09-04 | 2026-12-03 | verified | main |
| crates.io | askama_derive | 0.14.0 | 0.16.1 | 2026-09-04 | 2026-12-03 | verified | main |
| crates.io | askama_parser | 0.14.0 | 0.16.1 | 2026-09-04 | 2026-12-03 | verified | main |
| crates.io | async-trait | 0.1.92 | 0.1.92 | 2026-08-08 | 2026-11-16 | verified | main |
| crates.io | atomic-waker | 1.1.2 | 1.1.2 | 2023-09-25 | 2026-02-15 | verified | main |
| crates.io | autocfg | 1.5.1 | 1.5.1 | 2026-05-22 | 2026-11-18 | verified | main |
| crates.io | axum (direct) | 0.8.9 | 0.8.9 | 2026-04-14 | 2026-12-03 | verified | main |
| crates.io | axum-core | 0.5.6 | 0.5.6 | 2025-12-27 | 2026-12-03 | verified | main |
| crates.io | base64 (direct) | 0.22.1 | 0.23.1 | 2026-08-04 | 2026-11-19 | verified | main |
| crates.io | base64 (direct) | 0.23.1 | 0.23.1 | 2026-08-04 | 2026-11-19 | verified | main |
| crates.io | bit-set | 0.8.0 | 0.11.1 | 2026-07-10 | 2026-11-10 | verified | main |
| crates.io | bit-vec | 0.8.0 | 0.10.2 | 2026-11-10 | 2026-11-10 | verified | main |
| crates.io | bitflags | 2.13.2 | 2.13.2 | 2026-09-10 | 2026-10-17 | verified | main,echo |
| crates.io | block-buffer | 0.10.4 | 0.12.1 | 2026-06-11 | 2026-12-01 | verified | main |
| crates.io | borrow-or-share | 0.2.4 | 0.2.4 | 2025-11-02 | 2025-11-02 | undetermined | main |
| crates.io | bumpalo | 3.20.3 | 3.20.4 | 2026-11-13 | 2026-11-13 | verified | main |
| crates.io | bytecount | 0.6.9 | 0.6.9 | 2025-06-03 | 2025-06-03 | undetermined | main |
| crates.io | bytes | 1.12.1 | 1.12.2 | 2026-11-17 | 2026-11-17 | verified | main |
| crates.io | cc | 1.12.0 | 1.12.0 | 2026-11-27 | 2026-12-04 | verified | main |
| crates.io | cfg-if | 1.0.5 | 1.0.5 | 2026-10-13 | 2026-09-16 | frozen | main |
| crates.io | cfg_aliases | 0.2.2 | 0.2.2 | 2026-07-16 | 2026-07-16 | verified | main |
| crates.io | chacha20 | 0.10.2 | 0.10.2 | 2026-08-27 | 2026-11-16 | verified | main |
| crates.io | clap (direct) | 4.6.10 | 4.6.10 | 2026-11-24 | 2026-12-01 | verified | main |
| crates.io | clap_builder | 4.6.10 | 4.6.10 | 2026-11-24 | 2026-12-01 | verified | main |
| crates.io | clap_derive | 4.6.9 | 4.6.9 | 2026-11-20 | 2026-12-01 | verified | main |
| crates.io | clap_lex | 1.1.2 | 1.1.2 | 2026-11-16 | 2026-12-01 | verified | main |
| crates.io | cobs | 0.3.0 | 0.5.1 | 2026-03-03 | 2026-11-22 | verified | main |
| crates.io | colorchoice | 1.0.6 | 1.0.6 | 2026-12-02 | 2026-12-02 | verified | main |
| crates.io | core_detect | 1.0.0 | 1.0.0 | 2021-05-09 | 2022-09-24 | undetermined | main |
| crates.io | cpp_demangle | 0.5.1 | 0.6.0 | 2026-11-15 | 2026-11-15 | verified | main |
| crates.io | cpufeatures | 0.2.17 | 0.3.1 | 2026-08-26 | 2026-12-01 | verified | main |
| crates.io | cpufeatures | 0.3.1 | 0.3.1 | 2026-08-26 | 2026-12-01 | verified | main |
| crates.io | cranelift-assembler-x64 | 0.135.10 | 0.138.0 | 2026-11-20 | n/a | verified | main |
| crates.io | cranelift-assembler-x64-meta | 0.135.10 | 0.138.0 | 2026-11-20 | n/a | verified | main |
| crates.io | cranelift-bforest | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | cranelift-bitset | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | cranelift-codegen | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | cranelift-codegen-meta | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | cranelift-codegen-shared | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | cranelift-control | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | cranelift-entity | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | cranelift-frontend | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | cranelift-isle | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | cranelift-native | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | cranelift-srcgen | 0.135.10 | 0.138.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | crc32fast | 1.5.6 | 1.5.6 | 2026-11-24 | 2026-12-02 | verified | main |
| crates.io | crypto-common | 0.1.7 | 0.2.2 | 2026-05-19 | 2026-11-23 | verified | main |
| crates.io | data-encoding | 2.11.1 | 2.11.1 | 2026-08-03 | 2026-11-25 | verified | main |
| crates.io | digest | 0.10.7 | 0.11.3 | 2026-05-03 | 2026-11-23 | verified | main |
| crates.io | displaydoc | 0.2.7 | 0.2.7 | 2026-07-28 | 2026-10-22 | verified | main |
| crates.io | either | 1.19.0 | 1.19.0 | 2026-10-06 | 2026-10-06 | verified | main |
| crates.io | email_address | 0.2.10 | 0.2.10 | 2026-11-16 | 2026-11-16 | verified | main |
| crates.io | embedded-io | 0.4.0 | 0.7.1 | 2025-10-01 | 2026-05-26 | verified | main |
| crates.io | embedded-io | 0.6.1 | 0.7.1 | 2025-10-01 | 2026-05-26 | verified | main |
| crates.io | encoding_rs | 0.8.44 | 0.8.44 | 2026-10-30 | 2026-11-18 | verified | main |
| crates.io | equivalent | 1.0.3 | 1.0.3 | 2026-10-13 | 2026-10-13 | verified | main,echo |
| crates.io | errno | 0.3.15 | 0.3.15 | 2026-11-12 | 2026-12-01 | verified | main |
| crates.io | fallible-iterator | 0.3.0 | 0.3.0 | 2023-05-22 | 2026-09-09 | verified | main |
| crates.io | fallible-streaming-iterator | 0.1.9 | 0.1.9 | 2018-05-02 | 2019-03-10 | undetermined | main |
| crates.io | fancy-regex | 0.20.2 | 0.21.0 | 2026-12-03 | 2026-12-04 | verified | main |
| crates.io | fastrand | 2.5.0 | 2.5.0 | 2026-07-19 | 2026-12-01 | verified | main |
| crates.io | filetime | 0.2.30 | 0.2.30 | 2026-11-16 | 2026-11-16 | verified | main |
| crates.io | find-msvc-tools | 0.1.16 | 0.1.16 | 2026-11-27 | 2026-12-04 | verified | main |
| crates.io | flate2 (direct) | 1.1.11 | 1.1.11 | 2026-11-06 | 2026-11-21 | verified | main |
| crates.io | fluent-uri | 0.4.1 | 0.4.1 | 2025-11-04 | 2026-05-20 | verified | main |
| crates.io | fnv | 1.0.7 | 1.0.7 | 2020-05-14 | 2024-03-20 | undetermined | main |
| crates.io | foldhash | 0.2.0 | 0.2.0 | 2025-08-23 | 2026-07-03 | verified | main,echo |
| crates.io | form_urlencoded | 1.2.3 | 1.2.3 | 2026-11-20 | 2026-12-03 | verified | main |
| crates.io | futures | 0.3.34 | 0.3.34 | 2026-11-02 | 2026-12-01 | verified | main |
| crates.io | futures-channel | 0.3.34 | 0.3.34 | 2026-11-02 | 2026-12-01 | verified | main |
| crates.io | futures-core | 0.3.34 | 0.3.34 | 2026-11-02 | 2026-12-01 | verified | main |
| crates.io | futures-io | 0.3.34 | 0.3.34 | 2026-11-02 | 2026-12-01 | verified | main |
| crates.io | futures-macro | 0.3.34 | 0.3.34 | 2026-11-02 | 2026-12-01 | verified | main |
| crates.io | futures-sink | 0.3.34 | 0.3.34 | 2026-11-02 | 2026-12-01 | verified | main |
| crates.io | futures-task | 0.3.34 | 0.3.34 | 2026-11-02 | 2026-12-01 | verified | main |
| crates.io | futures-util (direct) | 0.3.34 | 0.3.34 | 2026-11-02 | 2026-12-01 | verified | main |
| crates.io | generic-array | 0.14.7 | 1.4.5 | 2026-08-13 | 2026-08-13 | verified | main |
| crates.io | getrandom (direct) | 0.2.17 | 0.4.3 | 2026-06-17 | 2026-11-30 | verified | main |
| crates.io | getrandom (direct) | 0.3.4 | 0.4.3 | 2026-06-17 | 2026-11-30 | verified | main |
| crates.io | getrandom (direct) | 0.4.3 | 0.4.3 | 2026-06-17 | 2026-11-30 | verified | main |
| crates.io | gimli | 0.33.0 | 0.34.0 | 2026-06-25 | 2026-12-02 | verified | main |
| crates.io | hashbrown | 0.16.1 | 0.17.2 | 2026-11-22 | 2026-11-28 | verified | main |
| crates.io | hashbrown | 0.17.2 | 0.17.2 | 2026-11-22 | 2026-11-28 | verified | main,echo |
| crates.io | hashlink | 0.12.2 | 0.12.2 | 2026-09-07 | 2026-09-07 | verified | main |
| crates.io | heck | 0.5.0 | 0.5.0 | 2024-03-12 | 2025-08-09 | undetermined | main,echo |
| crates.io | hmac (direct) | 0.12.1 | 0.13.0 | 2026-03-29 | 2026-11-17 | verified | main |
| crates.io | http | 1.5.0 | 1.6.0 | 2026-12-01 | 2026-12-01 | verified | main |
| crates.io | http-body | 1.1.0 | 1.1.0 | 2026-07-13 | 2026-11-13 | verified | main |
| crates.io | http-body-util (direct) | 0.1.5 | 0.1.5 | 2026-08-12 | 2026-11-13 | verified | main |
| crates.io | httparse | 1.10.1 | 1.10.1 | 2025-03-03 | 2026-06-30 | verified | main |
| crates.io | httpdate | 1.0.3 | 1.0.3 | 2023-08-13 | 2024-12-22 | undetermined | main |
| crates.io | hyper (direct) | 1.12.0 | 1.13.0 | 2026-11-23 | 2026-12-02 | verified | main |
| crates.io | hyper-rustls | 0.27.10 | 0.27.10 | 2026-09-20 | 2026-11-29 | verified | main |
| crates.io | hyper-util (direct) | 0.1.21 | 0.1.21 | 2026-09-24 | 2026-12-01 | verified | main |
| crates.io | icu_collections | 2.4.0 | 2.4.0 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | icu_locale_core | 2.4.0 | 2.4.0 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | icu_normalizer | 2.4.0 | 2.4.0 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | icu_normalizer_data | 2.4.0 | 2.4.0 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | icu_properties | 2.4.0 | 2.4.0 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | icu_properties_data | 2.4.0 | 2.4.0 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | icu_provider | 2.4.0 | 2.4.0 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | id-arena | 2.3.0 | 2.3.0 | 2026-01-14 | 2026-01-14 | verified | main,echo |
| crates.io | idna | 1.1.0 | 1.1.0 | 2025-08-21 | 2026-12-03 | verified | main |
| crates.io | idna_adapter | 1.2.2 | 1.2.2 | 2026-04-27 | 2026-04-27 | verified | main |
| crates.io | indexmap | 2.14.2 | 2.14.2 | 2026-09-05 | 2026-09-05 | verified | main,echo |
| crates.io | ipnet | 2.12.2 | 2.12.3 | 2026-11-29 | 2026-11-29 | verified | main |
| crates.io | is_terminal_polyfill | 1.70.2 | 1.70.2 | 2025-10-21 | 2025-10-21 | undetermined | main |
| crates.io | itertools | 0.14.0 | 0.15.0 | 2026-06-16 | 2026-12-03 | verified | main |
| crates.io | itoa | 1.0.19 | 1.0.19 | 2026-11-09 | 2026-11-09 | verified | main,echo |
| crates.io | jiff (direct) | 1.1.0 | 1.1.0 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | jiff-core | 1.1.0 | 1.1.0 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | jiff-static | 1.1.0 | 1.1.0 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | jiff-tzdb | 1.0.0 | 1.0.0 | 2026-11-18 | 2026-12-04 | verified | main |
| crates.io | js-sys | 0.3.107 | 0.3.107 | 2026-10-30 | 2026-12-04 | verified | main |
| crates.io | jsonschema (direct) | 0.64.1 | 0.64.1 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | jsonschema-regex | 0.64.1 | 0.64.1 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | jsonschema-value | 0.64.1 | 0.64.1 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | leb128fmt | 0.1.0 | 0.1.0 | 2023-10-02 | 2026-06-22 | verified | main,echo |
| crates.io | libc | 0.2.191 | 0.2.191 | 2026-10-16 | 2026-12-03 | verified | main |
| crates.io | libm | 0.2.16 | 0.2.16 | 2026-03-17 | 2026-12-03 | verified | main |
| crates.io | libsqlite3-sys | 0.39.1 | 0.40.0 | 2026-11-11 | 2026-12-03 | verified | main |
| crates.io | linux-raw-sys | 0.12.1 | 0.12.1 | 2025-12-23 | 2026-03-30 | verified | main |
| crates.io | litemap | 0.8.3 | 0.8.3 | 2026-08-13 | 2026-12-03 | verified | main |
| crates.io | lock_api | 0.4.14 | 0.5.0 | 2026-10-21 | 2026-10-21 | verified | main |
| crates.io | log | 0.4.35 | 0.4.35 | 2026-10-30 | 2026-11-30 | verified | main,echo |
| crates.io | lru-slab | 0.1.3 | 0.1.3 | 2026-09-13 | 2026-09-13 | verified | main |
| crates.io | mach2 | 0.6.0 | 0.8.0 | 2026-12-01 | 2026-12-01 | verified | main |
| crates.io | macro-string | 0.2.0 | 0.3.0 | 2026-07-18 | 2026-11-16 | verified | echo |
| crates.io | matchit | 0.8.4 | 0.9.2 | 2026-04-08 | 2026-04-08 | verified | main |
| crates.io | memchr | 2.8.3 | 2.8.3 | 2026-07-08 | 2026-08-10 | verified | main,echo |
| crates.io | memfd | 0.6.5 | 0.6.6 | 2026-09-01 | 2026-09-01 | verified | main |
| crates.io | micromap | 0.3.0 | 0.3.0 | 2026-03-11 | 2026-12-03 | verified | main |
| crates.io | mime | 0.3.18 | 0.3.18 | 2026-11-05 | 2026-11-05 | verified | main |
| crates.io | miniz_oxide | 0.9.1 | 0.9.1 | 2026-03-13 | 2026-11-02 | verified | main |
| crates.io | mio | 1.2.4 | 1.2.5 | 2026-11-13 | 2026-11-13 | verified | main |
| crates.io | multer | 3.1.0 | 3.1.0 | 2026-11-24 | 2026-11-24 | verified | main |
| crates.io | multiversion_no_op | 1.0.0 | 1.0.0 | 2026-07-30 | 2026-07-30 | verified | main |
| crates.io | num-bigint | 0.4.8 | 0.5.1 | 2026-07-05 | 2026-08-21 | verified | main |
| crates.io | num-cmp | 0.1.0 | 0.1.0 | 2017-03-02 | 2020-02-03 | undetermined | main |
| crates.io | num-integer | 0.1.47 | 0.1.47 | 2026-08-12 | 2026-08-12 | verified | main |
| crates.io | num-traits | 0.2.19 | 0.2.19 | 2024-05-03 | 2026-07-07 | verified | main |
| crates.io | object | 0.39.1 | 0.41.0 | 2026-11-10 | 2026-11-27 | verified | main |
| crates.io | once_cell | 1.21.4 | 1.21.4 | 2026-03-12 | 2026-03-12 | verified | main |
| crates.io | once_cell_polyfill | 1.70.2 | 1.70.2 | 2025-10-21 | 2025-10-21 | undetermined | main |
| crates.io | outref | 0.5.2 | 0.5.2 | 2025-01-15 | 2025-05-22 | undetermined | main |
| crates.io | parking_lot | 0.12.5 | 0.13.0 | 2026-10-21 | 2026-10-21 | verified | main |
| crates.io | parking_lot_core | 0.9.12 | 0.10.0 | 2026-10-21 | 2026-10-21 | verified | main |
| crates.io | percent-encoding | 2.3.2 | 2.3.2 | 2025-08-21 | 2026-12-03 | verified | main |
| crates.io | pin-project-lite | 0.2.19 | 0.2.19 | 2026-12-02 | 2026-12-02 | verified | main |
| crates.io | pkg-config | 0.3.34 | 0.3.34 | 2026-11-10 | 2026-11-10 | verified | main |
| crates.io | portable-atomic | 1.15.0 | 1.15.0 | 2026-08-09 | 2026-12-02 | verified | main |
| crates.io | portable-atomic-util | 0.2.8 | 0.2.8 | 2026-09-04 | 2026-12-01 | verified | main |
| crates.io | postcard | 1.2.0 | 1.2.0 | 2026-11-29 | 2026-11-29 | verified | main |
| crates.io | potential_utf | 0.1.6 | 0.1.6 | 2026-08-13 | 2026-12-03 | verified | main |
| crates.io | ppv-lite86 | 0.2.21 | 0.2.21 | 2025-03-09 | 2025-11-18 | undetermined | main |
| crates.io | prettyplease | 0.2.37 | 0.3.0 | 2026-07-18 | 2026-07-18 | verified | echo |
| crates.io | proc-macro2 | 1.0.107 | 1.0.107 | 2026-07-19 | 2026-11-28 | verified | main,echo |
| crates.io | pulley-interpreter | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | pulley-macros | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | quinn | 0.11.12 | 0.11.12 | 2026-09-14 | 2026-12-03 | verified | main |
| crates.io | quinn-proto | 0.11.19 | 0.11.19 | 2026-09-30 | 2026-12-03 | verified | main |
| crates.io | quinn-udp | 0.5.16 | 0.6.3 | 2026-09-30 | 2026-12-03 | verified | main |
| crates.io | quote | 1.0.47 | 1.0.47 | 2026-07-19 | 2026-11-23 | verified | main,echo |
| crates.io | r-efi | 5.3.0 | 7.2.0 | 2026-11-13 | 2026-11-13 | verified | main |
| crates.io | r-efi | 6.0.0 | 7.2.0 | 2026-11-13 | 2026-11-13 | verified | main |
| crates.io | rand | 0.10.3 | 0.10.4 | 2026-11-15 | 2026-11-15 | verified | main |
| crates.io | rand | 0.9.5 | 0.10.4 | 2026-11-15 | 2026-11-15 | verified | main |
| crates.io | rand_chacha | 0.9.0 | 0.10.0 | 2026-11-18 | 2026-11-15 | verified | main |
| crates.io | rand_core | 0.10.1 | 0.10.1 | 2026-09-02 | 2026-11-15 | verified | main |
| crates.io | rand_core | 0.9.5 | 0.10.1 | 2026-09-02 | 2026-11-15 | verified | main |
| crates.io | rand_pcg | 0.10.2 | 0.10.3 | 2026-11-18 | 2026-11-18 | verified | main |
| crates.io | redox_syscall | 0.5.18 | 0.10.0 | 2026-11-21 | n/a | verified | main |
| crates.io | ref-cast | 1.0.27 | 1.0.27 | 2026-08-19 | 2026-11-16 | verified | main |
| crates.io | ref-cast-impl | 1.0.27 | 1.0.27 | 2026-08-19 | 2026-11-16 | verified | main |
| crates.io | referencing | 0.64.1 | 0.64.1 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | regalloc2 | 0.15.4 | 0.15.4 | 2026-12-01 | 2026-12-03 | verified | main |
| crates.io | regex | 1.13.2 | 1.13.2 | 2026-11-19 | 2026-11-18 | verified | main |
| crates.io | regex-automata | 0.4.19 | 0.4.19 | 2026-11-19 | 2026-11-18 | verified | main |
| crates.io | regex-syntax | 0.8.12 | 0.8.12 | 2026-11-19 | 2026-11-18 | verified | main |
| crates.io | reqwest (direct) | 0.12.28 | 0.13.5 | 2026-09-08 | 2026-11-23 | verified | main |
| crates.io | ring | 0.17.14 | 0.17.14 | 2025-03-11 | 2026-11-07 | verified | main |
| crates.io | rsqlite-vfs | 0.1.1 | 0.2.0 | 2026-09-20 | 2026-12-02 | verified | main |
| crates.io | rusqlite (direct) | 0.41.1 | 0.43.0 | 2026-11-15 | 2026-12-03 | verified | main |
| crates.io | rustc-demangle | 0.1.28 | 0.1.28 | 2026-10-11 | 2026-11-30 | verified | main |
| crates.io | rustc-hash | 2.1.3 | 2.1.3 | 2026-07-03 | 2026-11-26 | verified | main |
| crates.io | rustix (direct) | 1.1.6 | 1.1.6 | 2026-10-27 | 2026-11-30 | verified | main |
| crates.io | rustls | 0.23.46 | 0.23.48 | 2026-12-03 | 2026-12-03 | verified | main |
| crates.io | rustls-pki-types | 1.15.1 | 1.16.0 | 2026-11-10 | 2026-11-10 | verified | main |
| crates.io | rustls-webpki | 0.103.16 | 0.103.17 | 2026-11-29 | 2026-12-02 | verified | main |
| crates.io | rustversion | 1.0.23 | 1.0.23 | 2026-07-07 | 2026-08-03 | verified | main |
| crates.io | ryu | 1.0.23 | 1.0.23 | 2026-02-08 | 2026-08-06 | verified | main |
| crates.io | ryu-js (direct) | 0.2.2 | 1.0.4 | 2026-11-22 | 2026-11-22 | verified | main |
| crates.io | scopeguard | 1.2.0 | 1.2.0 | 2023-07-17 | 2023-07-17 | undetermined | main |
| crates.io | semver | 1.0.28 | 1.0.28 | 2026-04-04 | 2026-06-24 | verified | main,echo |
| crates.io | serde (direct) | 1.0.229 | 1.0.229 | 2026-07-18 | 2026-11-24 | verified | main,echo |
| crates.io | serde_core | 1.0.229 | 1.0.229 | 2026-07-18 | 2026-11-24 | verified | main,echo |
| crates.io | serde_derive | 1.0.229 | 1.0.229 | 2026-07-18 | 2026-11-24 | verified | main,echo |
| crates.io | serde_jcs (direct) | 0.1.0 | 0.4.0 | 2026-11-22 | 2026-11-23 | verified | main |
| crates.io | serde_json (direct) | 1.0.154 | 1.0.154 | 2026-10-11 | 2026-11-16 | verified | main,echo |
| crates.io | serde_path_to_error | 0.1.20 | 0.1.20 | 2025-09-15 | 2026-06-24 | verified | main |
| crates.io | serde_spanned | 1.1.3 | 1.1.3 | 2026-11-06 | 2026-12-01 | verified | main |
| crates.io | serde_urlencoded (direct) | 0.7.1 | 0.7.1 | 2022-01-17 | 2024-08-13 | undetermined | main |
| crates.io | sha2 (direct) | 0.10.9 | 0.11.3 | 2026-11-30 | 2026-12-01 | verified | main |
| crates.io | shlex | 2.0.1 | 2.0.1 | 2026-05-17 | 2026-06-12 | verified | main |
| crates.io | signal-hook-registry | 1.4.8 | 1.4.8 | 2025-12-25 | 2026-10-31 | verified | main |
| crates.io | simd-adler32 | 0.3.10 | 0.3.10 | 2026-07-14 | 2026-07-14 | verified | main |
| crates.io | simdutf8 | 0.1.5 | 0.1.5 | 2024-09-22 | 2026-06-22 | verified | main |
| crates.io | slab | 0.4.12 | 0.4.12 | 2026-01-31 | 2026-11-22 | verified | main |
| crates.io | smallvec | 1.16.6 | 1.16.6 | 2026-11-29 | 2026-11-29 | verified | main |
| crates.io | socket2 | 0.6.5 | 0.6.5 | 2026-11-24 | 2026-11-23 | verified | main |
| crates.io | spin | 0.9.9 | 0.12.3 | 2026-08-17 | n/a | verified | main |
| crates.io | sqlite-wasm-rs | 0.5.5 | 0.7.0 | 2026-12-02 | 2026-12-02 | verified | main |
| crates.io | stable_deref_trait | 1.2.1 | 1.2.1 | 2025-10-09 | 2026-07-21 | verified | main |
| crates.io | strsim | 0.11.1 | 0.11.1 | 2024-04-02 | 2025-11-27 | undetermined | main |
| crates.io | strum | 0.28.0 | 0.28.0 | 2026-02-22 | 2026-10-25 | verified | main |
| crates.io | strum_macros | 0.28.0 | 0.28.0 | 2026-02-22 | 2026-10-25 | verified | main |
| crates.io | subtle (direct) | 2.6.1 | 2.6.1 | 2024-06-24 | 2024-08-03 | undetermined | main |
| crates.io | syn | 2.0.119 | 3.0.10 | 2026-11-09 | 2026-11-28 | verified | main,echo |
| crates.io | syn | 3.0.10 | 3.0.10 | 2026-11-09 | 2026-11-28 | verified | main,echo |
| crates.io | sync_wrapper | 1.0.2 | 1.0.2 | 2024-11-20 | 2024-11-20 | undetermined | main |
| crates.io | synstructure | 0.14.0 | 0.14.0 | 2026-07-30 | 2026-07-30 | verified | main |
| crates.io | tar (direct) | 0.4.46 | 0.4.46 | 2026-05-18 | 2026-12-01 | verified | main |
| crates.io | target-lexicon | 0.13.6 | 0.13.6 | 2026-11-13 | 2026-11-13 | verified | main |
| crates.io | tempfile (direct) | 3.27.0 | 3.27.0 | 2026-03-11 | 2026-12-04 | verified | main |
| crates.io | termcolor | 1.4.1 | 1.4.1 | 2024-01-10 | 2024-12-31 | undetermined | main |
| crates.io | thiserror (direct) | 2.0.21 | 2.0.21 | 2026-09-23 | 2026-11-23 | verified | main |
| crates.io | thiserror-impl | 2.0.21 | 2.0.21 | 2026-09-23 | 2026-11-23 | verified | main |
| crates.io | tinystr | 0.8.5 | 0.8.5 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | tinyvec | 1.13.3 | 1.13.3 | 2026-09-13 | 2026-11-29 | verified | main |
| crates.io | tokio (direct) | 1.54.1 | 1.54.1 | 2026-10-21 | 2026-12-03 | verified | main |
| crates.io | tokio-macros | 2.7.2 | 2.7.2 | 2026-07-29 | 2026-12-03 | verified | main |
| crates.io | tokio-rustls (direct) | 0.26.6 | 0.26.6 | 2026-09-28 | 2026-11-16 | verified | main |
| crates.io | tokio-util | 0.7.20 | 0.7.20 | 2026-10-09 | 2026-12-03 | verified | main |
| crates.io | toml (direct) | 0.9.12+spec-1.1.0 | 1.2.3+spec-1.1.0 | 2026-11-25 | 2026-12-01 | verified | main |
| crates.io | toml_datetime | 0.7.5+spec-1.1.0 | 1.1.3+spec-1.1.0 | 2026-11-06 | 2026-12-01 | verified | main |
| crates.io | toml_datetime | 1.1.1+spec-1.1.0 | 1.1.3+spec-1.1.0 | 2026-11-06 | 2026-12-01 | verified | main |
| crates.io | toml_edit (direct) | 0.25.15+spec-1.1.0 | 0.25.21+spec-1.1.0 | 2026-11-25 | 2026-12-01 | verified | main |
| crates.io | toml_parser | 1.1.7+spec-1.1.0 | 1.1.7+spec-1.1.0 | 2026-11-25 | 2026-12-01 | verified | main |
| crates.io | toml_writer | 1.2.0+spec-1.1.0 | 1.2.0+spec-1.1.0 | 2026-11-04 | 2026-12-01 | verified | main |
| crates.io | tower (direct) | 0.5.3 | 0.5.3 | 2026-01-12 | 2026-06-22 | verified | main |
| crates.io | tower-http | 0.6.11 | 0.7.1 | 2026-08-31 | 2026-11-28 | verified | main |
| crates.io | tower-layer | 0.3.3 | 0.3.3 | 2024-08-13 | 2026-06-22 | verified | main |
| crates.io | tower-service | 0.3.3 | 0.3.3 | 2024-08-13 | 2026-06-22 | verified | main |
| crates.io | tracing | 0.1.44 | 0.1.44 | 2025-12-18 | 2026-11-12 | verified | main |
| crates.io | tracing-core | 0.1.36 | 0.1.36 | 2025-12-18 | 2026-11-12 | verified | main |
| crates.io | try-lock | 0.2.5 | 0.2.5 | 2023-12-07 | 2026-01-20 | verified | main |
| crates.io | typenum | 1.20.1 | 1.20.1 | 2026-05-29 | 2026-11-16 | verified | main |
| crates.io | ulid (direct) | 1.2.1 | 3.0.0 | 2026-07-16 | 2026-07-16 | verified | main |
| crates.io | unicode-general-category | 1.1.0 | 1.1.0 | 2025-09-16 | 2025-09-16 | undetermined | main |
| crates.io | unicode-ident | 1.0.27 | 1.0.27 | 2026-10-12 | 2026-10-30 | verified | main,echo |
| crates.io | unicode-xid | 0.2.6 | 0.2.6 | 2024-09-19 | 2025-09-12 | undetermined | echo |
| crates.io | untrusted | 0.9.0 | 0.9.0 | 2021-07-13 | 2023-09-04 | undetermined | main |
| crates.io | url (direct) | 2.5.9 | 2.5.9 | 2026-11-20 | 2026-12-03 | verified | main |
| crates.io | utf8_iter | 1.1.0 | 1.1.0 | 2026-10-29 | 2026-10-29 | verified | main |
| crates.io | utf8parse | 0.2.2 | 0.2.2 | 2024-06-08 | 2026-12-02 | verified | main |
| crates.io | utf_types | 1.0.0 | 1.0.0 | 2026-10-29 | 2026-10-29 | verified | main |
| crates.io | uuid-simd | 0.8.0 | 0.8.0 | 2022-12-28 | 2026-08-30 | verified | main |
| crates.io | vcpkg | 0.2.15 | 0.2.15 | 2021-06-19 | 2025-02-01 | undetermined | main |
| crates.io | version_check | 0.9.5 | 0.9.5 | 2024-07-25 | 2024-07-25 | undetermined | main |
| crates.io | vsimd | 0.8.0 | 0.8.0 | 2022-12-28 | 2026-08-30 | verified | main |
| crates.io | want | 0.3.2 | 0.3.2 | 2026-10-05 | 2026-10-05 | verified | main |
| crates.io | wasi | 0.11.1+wasi-snapshot-preview1 | 0.14.7+wasi-0.2.4 | 2025-09-15 | 2026-12-03 | verified | main |
| crates.io | wasip2 | 1.0.4+wasi-0.2.12 | 2.0.2+wasi-0.2.12 | 2026-12-03 | 2026-12-03 | verified | main |
| crates.io | wasm-bindgen (direct) | 0.2.130 | 0.2.130 | 2026-10-30 | 2026-12-04 | verified | main |
| crates.io | wasm-bindgen-futures (direct) | 0.4.80 | 0.4.80 | 2026-10-30 | 2026-12-04 | verified | main |
| crates.io | wasm-bindgen-macro | 0.2.130 | 0.2.130 | 2026-10-30 | 2026-12-04 | verified | main |
| crates.io | wasm-bindgen-macro-support | 0.2.130 | 0.2.130 | 2026-10-30 | 2026-12-04 | verified | main |
| crates.io | wasm-bindgen-shared | 0.2.130 | 0.2.130 | 2026-10-30 | 2026-12-04 | verified | main |
| crates.io | wasm-encoder (direct) | 0.247.0 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | echo |
| crates.io | wasm-encoder (direct) | 0.254.2 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | wasm-metadata | 0.247.0 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | echo |
| crates.io | wasm-metadata | 0.254.2 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | wasm-streams | 0.4.2 | 0.7.1 | 2026-11-08 | 2026-11-14 | verified | main |
| crates.io | wasmparser (direct) | 0.247.0 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | echo |
| crates.io | wasmparser (direct) | 0.254.2 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | wasmprinter | 0.254.2 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | wasmtime (direct) | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | wasmtime-environ | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | wasmtime-internal-component-macro | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | wasmtime-internal-component-util | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | wasmtime-internal-core | 48.0.10 | 51.0.0 | 2026-11-20 | n/a | verified | main |
| crates.io | wasmtime-internal-cranelift | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | wasmtime-internal-fiber | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | wasmtime-internal-jit-debug | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | wasmtime-internal-jit-icache-coherence | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | wasmtime-internal-unwinder | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | wasmtime-internal-versioned-export-macros | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | wasmtime-internal-wit-bindgen | 48.0.10 | 51.0.0 | 2026-11-20 | 2026-12-04 | verified | main |
| crates.io | web-sys (direct) | 0.3.107 | 0.3.107 | 2026-10-30 | 2026-12-04 | verified | main |
| crates.io | web-time | 1.1.0 | 1.1.0 | 2024-03-01 | 2025-01-27 | undetermined | main |
| crates.io | webpki-roots | 1.0.10 | 1.0.12 | 2026-11-10 | 2026-11-25 | verified | main |
| crates.io | winapi-util | 0.1.11 | 0.1.11 | 2025-09-07 | 2025-09-07 | undetermined | main |
| crates.io | windows-link | 0.2.1 | 0.101.0 | 2026-11-30 | 2026-12-04 | verified | main |
| crates.io | windows-sys | 0.52.0 | 0.101.0 | 2026-11-30 | 2026-12-04 | verified | main |
| crates.io | windows-sys | 0.61.2 | 0.101.0 | 2026-11-30 | 2026-12-04 | verified | main |
| crates.io | windows-targets | 0.52.6 | 0.53.5 | 2025-10-06 | 2026-12-04 | verified | main |
| crates.io | windows_aarch64_gnullvm | 0.52.6 | 0.53.1 | 2025-10-06 | 2026-12-04 | verified | main |
| crates.io | windows_aarch64_msvc | 0.52.6 | 0.53.1 | 2025-10-06 | 2026-12-04 | verified | main |
| crates.io | windows_i686_gnu | 0.52.6 | 0.53.1 | 2025-10-06 | 2026-12-04 | verified | main |
| crates.io | windows_i686_gnullvm | 0.52.6 | 0.53.1 | 2025-10-06 | 2026-12-04 | verified | main |
| crates.io | windows_i686_msvc | 0.52.6 | 0.53.1 | 2025-10-06 | 2026-12-04 | verified | main |
| crates.io | windows_x86_64_gnu | 0.52.6 | 0.53.1 | 2025-10-06 | 2026-12-04 | verified | main |
| crates.io | windows_x86_64_gnullvm | 0.52.6 | 0.53.1 | 2025-10-06 | 2026-12-04 | verified | main |
| crates.io | windows_x86_64_msvc | 0.52.6 | 0.53.1 | 2025-10-06 | 2026-12-04 | verified | main |
| crates.io | winnow | 0.7.15 | 1.0.5 | 2026-11-05 | 2026-12-01 | verified | main |
| crates.io | winnow | 1.0.5 | 1.0.5 | 2026-11-05 | 2026-12-01 | verified | main |
| crates.io | wit-bindgen (direct) | 0.57.1 | 0.64.0 | 2026-12-02 | 2026-12-03 | verified | main,echo |
| crates.io | wit-bindgen-core | 0.57.1 | 0.64.0 | 2026-12-02 | 2026-12-03 | verified | echo |
| crates.io | wit-bindgen-rust | 0.57.1 | 0.64.0 | 2026-12-02 | 2026-12-03 | verified | echo |
| crates.io | wit-bindgen-rust-macro | 0.57.1 | 0.64.0 | 2026-12-02 | 2026-12-03 | verified | echo |
| crates.io | wit-component | 0.247.0 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | echo |
| crates.io | wit-component | 0.254.2 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | wit-parser | 0.247.0 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | echo |
| crates.io | wit-parser | 0.254.2 | 0.264.0 | 2026-12-02 | 2026-12-04 | verified | main |
| crates.io | writeable | 0.6.4 | 0.6.4 | 2026-08-13 | 2026-12-03 | verified | main |
| crates.io | yoke | 0.8.4 | 0.8.4 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | yoke-derive | 0.8.4 | 0.8.4 | 2026-09-30 | 2026-12-03 | verified | main |
| crates.io | zerocopy | 0.8.66 | 0.8.66 | 2026-11-25 | 2026-12-03 | verified | main |
| crates.io | zerocopy-derive | 0.8.66 | 0.8.66 | 2026-11-25 | 2026-12-03 | verified | main |
| crates.io | zerofrom | 0.1.8 | 0.1.8 | 2026-05-12 | 2026-12-03 | verified | main |
| crates.io | zerofrom-derive | 0.1.8 | 0.1.8 | 2026-09-15 | 2026-12-03 | verified | main |
| crates.io | zeroize | 1.9.1 | 1.9.2 | 2026-11-17 | 2026-12-01 | verified | main |
| crates.io | zerotrie | 0.2.5 | 0.2.5 | 2026-08-13 | 2026-12-03 | verified | main |
| crates.io | zerovec | 0.11.9 | 0.11.9 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | zerovec-derive | 0.11.7 | 0.11.7 | 2026-10-22 | 2026-12-03 | verified | main |
| crates.io | zlib-rs | 0.6.9 | 0.6.9 | 2026-11-24 | 2026-12-03 | verified | main |
| crates.io | zmij | 1.0.23 | 1.0.23 | 2026-07-13 | 2026-08-06 | verified | main,echo |
