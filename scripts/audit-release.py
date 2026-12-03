#!/usr/bin/env python3
"""Inventory RustSec findings for one verified archive and a supplied advisory DB checkout."""
import argparse
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("verify", Path(__file__).with_name("verify-release.py"))
verify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--db", required=True, type=Path, help="Clean local RustSec Git checkout")
    parser.add_argument("--scanner", default="cargo-audit")
    parser.add_argument("--output", required=True, type=Path)
    options = parser.parse_args()
    directory, db = options.directory.resolve(), options.db.resolve()
    archive, _ = verify.verify(directory)
    if options.output.resolve().parent == directory:
        raise ValueError("Write the scan report outside the package's checksum directory")
    def git(*args):
        return subprocess.check_output(["git", "-C", db, *args], text=True).strip()
    if git("status", "--porcelain"):
        raise ValueError("Advisory database checkout is dirty")
    revision = git("rev-parse", "HEAD")
    date = git("log", "-1", "--format=%cI")
    sbom = json.loads((directory / verify.SBOM).read_bytes())
    components = {(c["name"], c["version"]): c for c in sbom["components"]}
    scanner = subprocess.check_output([options.scanner, "audit", "--version"], text=True).strip()
    with tempfile.TemporaryDirectory(prefix="tenon-audit-") as tmp:
        with tarfile.open(directory / archive, mode="r:gz") as package:
            lock = package.extractfile("tenon/Cargo.lock").read()
        evidence = json.loads((directory / verify.EVIDENCE).read_bytes())
        if hashlib.sha256(lock).hexdigest() != evidence["cargo_lock_sha256"]:
            raise ValueError("Lockfile changed after verification")
        proc = subprocess.run([options.scanner, "audit", "--no-fetch", "--no-yanked", "--json",
                               "--db", str(db), "--file", "-"], input=lock, stdout=subprocess.PIPE, cwd=tmp)
    if proc.returncode not in (0, 1):
        raise ValueError(f"Scanner failed with status {proc.returncode}")
    raw = json.loads(proc.stdout)
    if raw.get("settings", {}).get("ignore"):
        raise ValueError("Advisory exclusions are not permitted for this inventory")
    findings = []
    def finding(entry, category):
        p, a = entry["package"], entry.get("advisory") or {}
        component = components.get((p["name"], p["version"]))
        return {"package": p["name"], "version": p["version"], "category": category,
                "id": a.get("id"), "title": a.get("title"), "url": a.get("url"),
                "versions": entry.get("versions"), "compiled": component is not None}
    findings.extend(finding(v, "vulnerability") for v in raw["vulnerabilities"]["list"])
    for category, entries in raw.get("warnings", {}).items():
        findings.extend(finding(w, category) for w in entries)
    if proc.returncode and not findings:
        raise ValueError("Scanner failed without reporting advisory findings")
    if raw.get("database", {}).get("last-commit") not in (None, revision):
        raise ValueError("Scanner used a different advisory revision")
    affected = [f for f in findings if f["compiled"]]
    report = {"archive": archive, "archive_sha256": verify.digest_list((directory / "SHA256SUMS").read_text())[archive],
              "target": evidence["native_target"], "lock_sha256": evidence["cargo_lock_sha256"],
              "scanner": scanner, "database_commit": revision, "database_commit_time": date,
              "scope": "Cargo advisories against packaged compiler inputs; yanked and system packages are outside this offline scan",
              "compiled_findings": len(affected), "findings": findings,
              "review_status": "operator review required" if affected else "no compiled RustSec findings in this snapshot"}
    with options.output.open("x", encoding="utf-8") as output:
        json.dump(report, output, ensure_ascii=False, indent=2)
        output.write("\n")
    print(f"{len(affected)} compiled findings; report written to {options.output}")
    return int(any(f["category"] == "vulnerability" for f in affected))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f"Audit failed: {error}", file=sys.stderr)
        sys.exit(2)
