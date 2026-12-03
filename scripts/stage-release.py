#!/usr/bin/env python3
"""Stage a verified 1.0.0 release from immutable Check and Sign attempts. Never publish or sign."""
import argparse
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile

import conformance
import t10_evidence as t10

REPO = "edouard-claude/tenon"
VERSION = "1.0.0"
ROOT = Path(__file__).resolve().parents[1]
TARGETS = {"aarch64-apple-darwin": "macos-15", "x86_64-unknown-linux-gnu": "ubuntu-24.04"}
CHECK = "check.yml"
SIGN = "sign-packages.yml"
LIMITS = {"admission_p95_ms": 500, "cancel_to_disposition_ms": 2000, "server_peak_rss_mib": 256}
require = t10.require
sha = t10.file_digest


def dump(path, value):
    path.write_text(json.dumps(value, sort_keys=True, indent=2, allow_nan=False) + "\n")


def api(path):
    return json.loads(conformance.api("repos/" + REPO + "/" + path))


class Attempt:
    def __init__(self, workflow, event, run_id, attempt, commit):
        self.id, self.attempt, self.commit = run_id, attempt, commit
        endpoint = f"actions/runs/{run_id}/attempts/{attempt}"
        run = api(endpoint)
        require(run["id"] == run_id and run["run_attempt"] == attempt and run["head_sha"] == commit
                and run["path"] == ".github/workflows/" + workflow and run["event"] == event
                and run["status"] == "completed" and run["conclusion"] == "success" and run["head_branch"] == "main"
                and run["repository"]["full_name"] == run["head_repository"]["full_name"] == REPO,
                f"{workflow} run {run_id}/{attempt} is not a successful main candidate for {commit}")
        self.url = run["html_url"]
        page = api(endpoint + "/jobs?per_page=100")
        require(len(page["jobs"]) == page["total_count"], "incomplete run attempt job inventory")
        self.jobs = page["jobs"]
        page = api(f"actions/runs/{run_id}/artifacts?per_page=100")
        require(len(page["artifacts"]) == page["total_count"], "incomplete run artifact inventory")
        self.artifacts = page["artifacts"]
        self.sources = {}

    def download(self, name, producer, step, dest, target=None):
        expected_job = producer if target is None else f"{producer} ({target})"
        jobs = [j for j in self.jobs if j["conclusion"] == "success" and j["name"] == expected_job]
        require(len(jobs) == 1, f"no unique successful producer for {name}")
        job = jobs[0]
        steps = [s for s in job["steps"] if s["name"] == step and s["conclusion"] == "success"]
        require(len(steps) == 1, f"no successful {step} step for {name}")
        candidates = [a for a in self.artifacts if a["name"] == name and not a["expired"]
                      and a["workflow_run"]["id"] == self.id and a["workflow_run"]["head_sha"] == self.commit
                      and t10.date(job["started_at"]) <= t10.date(a["created_at"]) <= t10.date(job["completed_at"])]
        require(len(candidates) == 1, f"missing, ambiguous or expired artifact {name} in requested attempt")
        artifact = candidates[0]
        require(0 < artifact["size_in_bytes"] <= 512 << 20 and re.fullmatch("sha256:" + t10.HASH, artifact["digest"]),
                f"invalid artifact metadata for {name}")
        with dest.open("xb") as out:
            subprocess.run(["gh", "api", f"repos/{REPO}/actions/artifacts/{artifact['id']}/zip"],
                           stdout=out, check=True, timeout=300)
        require("sha256:" + sha(dest) == artifact["digest"], f"downloaded ZIP digest mismatch: {name}")
        self.sources[name] = {"artifact_id": artifact["id"], "sha256": artifact["digest"][7:],
                              "job_id": job["id"], "job_url": job["html_url"], "step": steps[0]["number"]}
        return dest


def extract(archive, directory, names, maximum=8 << 20):
    directory.mkdir(parents=True, exist_ok=True)
    found = set()
    with zipfile.ZipFile(archive) as z:
        require(len(z.infolist()) <= len(names) + 1 and sum(i.file_size for i in z.infolist()) <= maximum,
                f"unexpected size or count in {archive.name}")
        for entry in z.infolist():
            if entry.is_dir() and any(name.startswith(entry.filename) for name in names):
                continue
            require(entry.filename in names and entry.filename not in found, f"unexpected member in {archive.name}")
            found.add(entry.filename)
            # Only materialize the explicitly selected leaf files.
            dst = directory / Path(entry.filename).name
            with z.open(entry) as src, dst.open("xb") as out:
                shutil.copyfileobj(src, out)
    require(found == set(names), f"incomplete artifact {archive.name}")


def report(run, tmp, name, producer, step, file, target=None):
    archive = run.download(name, producer, step, tmp / (name + ".zip"), target)
    location = tmp / name
    extract(archive, location, [file])
    return json.loads((location / file).read_bytes())


def validate_audit(audit, build, name, archive_hash):
    require(audit["archive"] == name and audit["archive_sha256"] == archive_hash
            and audit["target"] == build["native_target"] and audit["lock_sha256"] == build["cargo_lock_sha256"]
            and re.fullmatch(t10.REVISION, audit["database_commit"]) and audit["scanner"],
            "audit is not bound to the candidate archive and lockfile")
    compiled = [f for f in audit["findings"] if f["compiled"]]
    require(len(compiled) == audit["compiled_findings"] and not any(f["category"] == "vulnerability" for f in compiled),
            "compiled vulnerability or inconsistent audit findings")
    return {(f["id"], f["package"], f["version"], f["category"]) for f in compiled}


def validate_triage(document, commit, audits):
    require(set(document) == {"source_commit", "targets"} and document["source_commit"] == commit
            and set(document["targets"]) == set(TARGETS),
            "advisory disposition must cover both candidate archives")
    for target, (archive, database, required) in audits.items():
        row = document["targets"][target]
        require(set(row) == {"archive_sha256", "database_commit", "findings"}
                and row["archive_sha256"] == archive and row["database_commit"] == database,
                "triage refers to another archive or advisory database")
        items = row["findings"]
        reviewed = {(v["id"], v["package"], v["version"], v["category"]) for v in items}
        require(len(reviewed) == len(items) and reviewed == required, "missing or unexpected advisory disposition")
        for v in items:
            require(set(v) == {"id", "package", "version", "category", "owner", "reachability", "decision"}
                    and v["decision"] in ("risk-accepted", "mitigated", "unreachable")
                    and all(isinstance(v[k], str) and 0 < len(v[k].strip()) <= 1024
                            for k in ("owner", "reachability")), "missing or unresolved advisory disposition")


def triage_template(commit, audits):
    targets = {}
    for target, (archive, database, issues) in audits.items():
        findings = [dict(id=i, package=p, version=v, category=c, owner="", reachability="", decision="")
                    for i, p, v, c in sorted(issues)]
        targets[target] = {"archive_sha256": archive, "database_commit": database, "findings": findings}
    return {"source_commit": commit, "targets": targets}


def validate_measurements(append, runtime, commit, target, build):
    require(append["source_commit"] == commit and append["samples"] == 100 and append["test_id"] == "T03"
            and append["os"] == ("macos" if target.startswith("aarch64") else "linux")
            and append["arch"] == target.split("-")[0] and 0 < append["p95_us"] <= append["p95_limit_us"] == 250000,
            "journal measurement did not pass its candidate threshold")
    require(runtime["source_commit"] == commit and runtime["binary_sha256"] == build["executable_sha256"]
            and runtime["architecture"] == ("arm64" if target.startswith("aarch64") else "x86_64")
            and runtime["limits"] == LIMITS and runtime["memory_bytes"] > 0 and runtime["cpu"],
            "runtime measurements are not for the requested release or limits")
    values = runtime["measurements"]
    require(all(isinstance(values[k], (float, int)) and math.isfinite(values[k]) and 0 <= values[k] <= v
                for k, v in LIMITS.items()) and values["admission_samples"] == 16 and values["queue_capacity"] == 2
            and values["saturation_http_status"] == 429 and values["live_attempts_after_shutdown"] == 0
            and values["cancel_disposition"] in ("cancelled", "blocked_unknown"), "runtime limits failed")


def validate_linux(clean, codex, identity, commit):
    require(clean["status"] == "passed" and clean["commit"] == commit and clean["target"] == identity["target"]
            and clean["binary_sha256"] == identity["binary_sha256"] and clean["archive_sha256"] == identity["archive_sha256"]
            and clean["manifest_sha256"] == identity["manifest_sha256"] and clean["doctor"]["journal"] == "verified"
            and clean["sigterm_exit_codes"] == {"original": 0, "restored": 0} and clean["corrupt_restore_exit"] == 4
            and clean["workflow"]["replay_sha256"] == clean["reopened_replay_sha256"]
            and clean["workflow"]["artifact_sha256"] == clean["restored"]["artifact_sha256"],
            "clean install and restored state were not verified on this Linux binary")
    require(codex["test"] == "T11" and codex["source_commit"] == commit and codex["target"] == identity["target"]
            and codex["binary_sha256"] == identity["binary_sha256"] and codex["runner_status"] == "completed"
            and codex["network"] == "loopback-only" and codex["upstream"] and codex["weights"]
            and re.fullmatch(t10.REVISION, codex["weights_revision"]) and "@sha256:" in codex["server"]
            and all(re.fullmatch(t10.HASH, codex[k]) for k in
                    ("codex_sha256", "schema_sha256", "weights_sha256", "receipt_sha256", "fixture_receipt_sha256")),
            "incomplete isolated Codex live or fixture record")


def stage(args, work, out):
    commit = args.commit
    check = Attempt(CHECK, "push", args.check_run, args.check_attempt, commit)
    sign = Attempt(SIGN, "workflow_dispatch", args.sign_run, args.sign_attempt, commit)
    proofs = work / "proofs"
    proofs.mkdir()
    packages, audits = {}, {}
    for target, runner in TARGETS.items():
        prefix = f"tenon-{VERSION}-{target}"
        native = prefix + "-release.tar.gz"
        archive = check.download("unsigned-distribution-" + runner, f"rust ({runner})", "Retain unsigned package evidence",
                                 out / (prefix + "-distribution.zip"))
        directory = work / target
        extract(archive, directory, [target + "/" + n for n in
                (native, "BUILD-EVIDENCE.json", "SBOM.cdx.json", "THIRD-PARTY-NOTICES.txt", "SHA256SUMS")], 512 << 20)
        t10.VERIFIER["verify"](directory, expected_target=target, expected_commit=commit, release=True, expected_version=VERSION)
        build = json.loads((directory / "BUILD-EVIDENCE.json").read_bytes())
        manifest = directory / "SHA256SUMS"
        identity = {"target": target, "manifest_sha256": sha(manifest), "archive_sha256": sha(directory / native),
                    "binary_sha256": build["executable_sha256"], "native_abi": build["native_abi"]}
        packages[target] = identity
        bundle_zip = sign.download("sigstore-" + target, "sign", "Retain the public verification bundle",
                                   work / (prefix + "-sigstore.zip"), target)
        extract(bundle_zip, directory, ["SHA256SUMS.sigstore.json"])
        bundle = directory / "SHA256SUMS.sigstore.json"
        receipt = report(sign, work, "verification-" + target, "verify", "Retain independent signature verification receipt",
                         "independent-verification.json", target)
        require(receipt == {"repository":REPO, "source_commit":commit, "target":target, "check_run":check.id,
                            "check_attempt":check.attempt, "sign_run":sign.id, "sign_attempt":sign.attempt,
                            "manifest_sha256":identity["manifest_sha256"], "bundle_sha256":sha(bundle),
                            "verifier":"cosign 3.1.6"}, "independent signature receipt does not match selected runs")
        subprocess.run([args.cosign, "verify-blob", "--bundle", bundle, "--certificate-identity",
                        f"https://github.com/{REPO}/.github/workflows/{SIGN}@refs/heads/main", "--certificate-oidc-issuer",
                        "https://token.actions.githubusercontent.com", "--certificate-github-workflow-sha", commit, manifest],
                       check=True, timeout=90)
        shutil.move(directory / native, out / native)
        shutil.move(bundle, out / (prefix + "-SHA256SUMS.sigstore.json"))
        dump(proofs / (target + "-independent-verification.json"), receipt)

        audit = report(check, work, "rustsec-" + runner, "verify-distribution", "Retain advisory findings", "rustsec.json", target)
        required = validate_audit(audit, build, native, identity["archive_sha256"])
        audits[target] = (identity["archive_sha256"], audit["database_commit"], required)
        dump(proofs / (target + "-rustsec.json"), audit)
        perf = check.download("runtime-measurements-" + runner, f"rust ({runner})", "Retain runtime measurements",
                              work / (target + "-runtime.zip"))
        extract(perf, directory, ["runtime.json", "append.json"])
        runtime, append = (json.loads((directory / n).read_bytes()) for n in ("runtime.json", "append.json"))
        validate_measurements(append, runtime, commit, target, build)
        for name in ("runtime.json", "append.json"):
            shutil.move(directory / name, proofs / (target + "-" + name))

    if args.triage:
        triage = t10.read_json(args.triage)
        validate_triage(triage, commit, audits)
        dump(proofs / "advisory-dispositions.json", triage)
    elif any(issues for _, _, issues in audits.values()):
        example = json.dumps(triage_template(commit, audits), indent=2)
        raise ValueError("compiled advisory warnings need --triage. Complete this public template:\n" + example)

    linux = "x86_64-unknown-linux-gnu"
    clean = report(check, work, "clean-install-restore-linux", "clean-install-restore",
                   "Retain Linux clean-install and restore evidence", "clean-install-restore.json")
    codex = report(check, work, "codex-live-linux", "isolated-codex", "Retain live isolated Codex evidence", "codex-live-linux.json")
    validate_linux(clean, codex, packages[linux], commit)
    dump(proofs / "clean-install-restore.json", clean)
    dump(proofs / "T11-codex.json", codex)

    distribution = out / f"tenon-{VERSION}-{t10.TARGET}-distribution.zip"
    live = proofs / "T10-live.json"
    require(args.t10.is_file() and args.t10.stat().st_size <= 32768, "invalid T10 file")
    shutil.copyfile(args.t10, live)
    result = conformance.collect(REPO, check.id, check.attempt, commit, live, distribution)
    require(result["counts"] == {"passed":len(conformance.IDS)} and result["checks"]["live:T10"]["status"] == "passed",
            f"strict acceptance is incomplete: {result['counts']}")
    dump(proofs / "acceptance.json", result)
    gates = {
        "G1": (["T01"], ["sources.json", "distribution ZIPs: BUILD-EVIDENCE.json"]),
        "G2": (["T02", "T03", "T04", "T05", "T06", "T17", "T18"],
               ["clean-install-restore.json", *[f"{t}-{m}.json" for t in TARGETS for m in ("append", "runtime")]]),
        "G3": (["T07", "T08", "T09"], []),
        "G4": (["T10", "T11", "T12", "T13"], ["T10-live.json", "T11-codex.json"]),
        "G5": (["T14", "T15", "T16"], ["clean-install-restore.json"]),
        "G6": ([], ["distribution ZIPs: SHA256SUMS, SBOM.cdx.json, THIRD-PARTY-NOTICES.txt",
                    "platform compatibility: docs/release.md in each native archive",
                    *[f"{t}-{m}.json" for t in TARGETS for m in ("independent-verification", "rustsec")],
                    *(["advisory-dispositions.json"] if args.triage else [])]),
    }
    dump(proofs / "gates.json", {"source_commit": commit, "packages": packages, "acceptance": "acceptance.json",
         "gates": {g: {"status": "passed", "acceptance_rows": rows, "supplements": supplements}
                   for g, (rows, supplements) in gates.items()}})
    dump(proofs / "sources.json", {"source_commit":commit, "packages":packages, "check":{"run":check.id,
         "attempt":check.attempt, "url":check.url, "artifacts":check.sources}, "sign":{"run":sign.id,
         "attempt":sign.attempt, "url":sign.url, "artifacts":sign.sources}})
    with zipfile.ZipFile(out / f"tenon-{VERSION}-release-evidence.zip", "x", zipfile.ZIP_DEFLATED) as z:
        for p in sorted(proofs.iterdir()):
            z.write(p, p.name)
    inventory = {p.name: {"sha256":sha(p), "bytes":p.stat().st_size} for p in sorted(out.iterdir())}
    dump(out / "release-inventory.json", {"version":VERSION, "source_commit":commit, "files":inventory,
         "check_run":check.id, "check_attempt":check.attempt, "sign_run":sign.id, "sign_attempt":sign.attempt})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("check-run", "check-attempt", "sign-run", "sign-attempt"):
        parser.add_argument("--" + key, required=True, type=int)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--t10", required=True, type=Path)
    parser.add_argument("--triage", type=Path, help="Operator dispositions for compiled advisory findings")
    parser.add_argument("--cosign", default="cosign", help="Trusted local Cosign verifier")
    parser.add_argument("--output", required=True, type=Path, help="New directory in an existing parent")
    args = parser.parse_args()
    require(re.fullmatch(t10.HASH, args.commit) and min(args.check_run, args.check_attempt, args.sign_run, args.sign_attempt) > 0,
            "invalid candidate commit, run or attempt")
    require(subprocess.check_output(["git", "-C", ROOT, "rev-parse", "HEAD"], text=True).strip() == args.commit
            and subprocess.run(["git", "-C", ROOT, "diff", "--quiet", "HEAD", "--"]).returncode == 0,
            "use the clean tracked checkout of the candidate for its collector, mappings and test locators")
    output = args.output.absolute()
    require(output.parent.is_dir() and not os.path.lexists(output), "output must be a new directory in an existing parent")
    with tempfile.TemporaryDirectory(prefix=".tenon-stage-", dir=output.parent) as tmp:
        directory = Path(tmp)
        flat = directory / "assets"
        flat.mkdir()
        stage(args, directory, flat)
        require(not os.path.lexists(output), "output was created during staging")
        flat.rename(output)
    print(output / "release-inventory.json")


if __name__ == "__main__":
    try:
        main()
    except (KeyError, ValueError, TypeError, OSError, zipfile.BadZipFile, subprocess.SubprocessError) as error:
        sys.exit(f"Staging failed: {error}")
