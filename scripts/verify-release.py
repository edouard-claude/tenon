#!/usr/bin/env python3
"""Verify a Tenon package offline without extracting or executing its contents."""
import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import tarfile
import tempfile

MAX_CONTENT = 2 * 1024**3
MAX_METADATA = 32 * 1024**2
MAX_MEMBERS = 8192
EVIDENCE = "BUILD-EVIDENCE.json"
SBOM = "SBOM.cdx.json"
NOTICES = "THIRD-PARTY-NOTICES.txt"


def fail(message):
    raise ValueError(message)


def checksum(stream):
    h = hashlib.sha256()
    while buf := stream.read(1024 * 1024):
        h.update(buf)
    return h.hexdigest()


def local(directory, name):
    path = directory / name
    if not path.is_file() or path.is_symlink():
        fail(f"Missing regular file: {name}")
    return path


def safe_name(name):
    parts = name.split("/")
    if (not name or "\\" in name or any(x in ("", ".", "..") for x in parts)
            or any(ord(ch) < 32 or ord(ch) == 127 for ch in name)):
        fail(f"Unsafe member name: {name!r}")
    return str(PurePosixPath(name))


def digest_list(text):
    items = {}
    for line in text.splitlines():
        match = re.fullmatch(r"([a-f0-9]{64})  (.+)", line)
        if not match:
            fail("Malformed SHA-256 manifest")
        name = safe_name(match[2])
        if name in items:
            fail(f"Duplicate manifest entry: {name}")
        items[name] = match[1]
    return items


def signature(manifest_bytes, keyring, sig):
    with tempfile.TemporaryDirectory(prefix="tenon-gpgv-") as empty:
        proc = subprocess.run(["gpgv", "--homedir", empty, "--keyring", str(keyring.resolve()),
                               "--status-fd", "1", str(sig.resolve()), "-"],
                              input=manifest_bytes, stdout=subprocess.PIPE, check=True)
    signers = re.findall(r"^\[GNUPG:\] VALIDSIG ([A-F0-9]+) ", proc.stdout.decode(), re.M)
    if not signers:
        fail("gpgv did not report a valid signing fingerprint")
    return signers


def raw_metadata(path):
    if path.stat().st_size > MAX_METADATA:
        fail(f"Oversize metadata: {path.name}")
    return path.read_bytes()


def candidate_identity(evidence, sbom, expected_version, release):
    if evidence["version"] != expected_version or evidence.get("cli_version") != f"tenon {expected_version}":
        fail("Release version mismatch")
    if release and evidence.get("packages_without_notice_files") != []:
        fail("Missing upstream license notices")
    abi = evidence.get("native_abi") or {}
    target = evidence["native_target"]
    if target in ("aarch64-apple-darwin", "x86_64-unknown-linux-gnu"):
        mac = target == "aarch64-apple-darwin"
        minimum = "minimum_macos" if mac else "maximum_required_glibc_symbol_version"
        if (abi.get("format") != ("Mach-O" if mac else "ELF") or not abi.get("needed")
                or not re.fullmatch(r"\d+(?:\.\d+)+", abi.get(minimum, ""))):
            fail("Missing native loader requirements")
    workspace = {p["name"]: p["version"] for p in sbom["components"]
                 if p.get("bom-ref", "").startswith("tenon-workspace:")}
    if not {"tenon", "tenon-web"} <= workspace.keys() or set(workspace.values()) != {expected_version}:
        fail("Workspace component version mismatch")
    if release and evidence["source"].get("dirty") is not False:
        fail("Release candidate requires a verified clean source tree")


def verify(directory, keyring=None, sig=None, expected_target=None, expected_commit=None, release=False, expected_version=None):
    manifest = local(directory, "SHA256SUMS")
    if bool(keyring) != bool(sig):
        fail("Supply both --keyring and --signature for signature verification")
    before = raw_metadata(manifest)
    signers = signature(before, keyring, sig) if sig else []
    sums = digest_list(before.decode())
    archives = [n for n in sums if re.fullmatch(r"tenon-[a-zA-Z0-9_.+-]+\.tar\.gz", n)]
    if len(archives) != 1 or set(sums) != {archives[0], EVIDENCE, SBOM, NOTICES}:
        fail("Incomplete distribution manifest")
    archive = archives[0]
    for name, expected in sums.items():
        with local(directory, name).open("rb") as f:
            if checksum(f) != expected:
                fail(f"Checksum mismatch: {name}")
    evidence = json.loads(raw_metadata(local(directory, EVIDENCE)))
    sbom = json.loads(raw_metadata(local(directory, SBOM)))
    expected_name = f"tenon-{evidence['version']}-{evidence['native_target']}-{evidence['profile']}.tar.gz"
    if archive != expected_name or evidence.get("package") != "tenon" or evidence.get("schema_version") != 1:
        fail("Evidence does not describe this distribution")
    if expected_version is not None:
        candidate_identity(evidence, sbom, expected_version, release)
    if release and evidence.get("profile") != "release":
        fail("Release profile required")
    if expected_target and expected_target != evidence["native_target"]:
        fail("Target mismatch")
    source = evidence["source"]
    commit = source.get("commit") or source.get("reported_commit")
    if expected_commit and expected_commit != commit:
        fail("Source commit mismatch")
    component = sbom["metadata"]["component"]
    binary_hash = evidence["executable_sha256"]
    if (sbom["bomFormat"] != "CycloneDX" or not sbom["components"]
            or component["version"] != evidence["version"] or component["name"] != "tenon"
            or {"alg": "SHA-256", "content": binary_hash} not in component["hashes"]):
        fail("SBOM does not identify the binary")

    actual, internal, count, size, manifest_count = {}, None, 0, 0, 0
    with tarfile.open(local(directory, archive), mode="r|gz") as tar:
        for item in tar:
            count += 1
            size += item.size
            if (not item.isreg() or item.size < 0 or size > MAX_CONTENT or count > MAX_MEMBERS
                    or not item.name.startswith("tenon/")):
                fail("Archive contains an unexpected entry or exceeds its limits")
            name = safe_name(item.name[len("tenon/"):])
            if name in actual or item.mode != (0o755 if name == "tenon" else 0o644):
                fail(f"Duplicate member or unexpected permissions: {name}")
            reader = tar.extractfile(item)
            if name == "FILES.sha256":
                manifest_count += 1
                if item.size > MAX_METADATA or manifest_count > 1:
                    fail("Invalid internal manifest")
                internal = digest_list(reader.read().decode())
            else:
                actual[name] = checksum(reader)
    if internal != actual:
        fail("Archive contents differ from FILES.sha256")
    for name in (EVIDENCE, SBOM, NOTICES):
        if actual.get(name) != sums[name]:
            fail(f"Archive metadata does not match sidecar: {name}")
    if actual.get("tenon") != binary_hash or actual.get("Cargo.lock") != evidence["cargo_lock_sha256"]:
        fail("Binary or dependency lock differs from recorded provenance")
    if not {"LICENSE", "README.md", "docs/release.md", "licenses/rust/COPYRIGHT-library.html",
            "examples/contracts/output.contract.json", "specification/examples/tenon.toml"}.issubset(actual):
        fail("Missing documentation or configuration example")
    if expected_version and not {
            "specification/schemas/openapi.json", "specification/contracts/tenon-plugin.wit",
            "specification/tests/acceptance.md", "specification/IMPLEMENTATION.md",
            "specification/RELEASE-CONTRACT.md", "docs/run-sdk.md", "docs/process.md",
            "docs/workspace-checkpoints.md", "docs/inference-profiles.md"}.issubset(actual):
        fail("Missing release contracts or operator documentation")
    return archive, signers


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--release", action="store_true", help="Require a release build profile")
    parser.add_argument("--target")
    parser.add_argument("--commit")
    parser.add_argument("--version", help="Require this candidate version in provenance, CLI and workspace SBOM")
    parser.add_argument("--keyring", type=Path)
    parser.add_argument("--signature", type=Path)
    args = parser.parse_args()
    try:
        name, signers = verify(args.directory, args.keyring, args.signature, args.target, args.commit, args.release, args.version)
    except (ValueError, KeyError, TypeError, OSError, EOFError, tarfile.TarError, subprocess.CalledProcessError) as error:
        print(f"Verification failed: {error}", file=sys.stderr)
        return 1
    print(f"Verified archive and metadata: {name}")
    print("Signature fingerprints: " + ", ".join(signers) if signers else "Integrity only. No signature supplied.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
