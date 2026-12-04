"""Collect T01–T18 evidence for one immutable attempt of the Check push workflow."""

import argparse
import collections
from functools import cache
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
RUST = ("rust (macos-15)", "rust (ubuntu-24.04)")
CARGO = "Run cargo test --workspace --locked"
IDS = [f"T{i:02}" for i in range(1, 19)]
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
CARGO_GROUP = re.compile(re.escape("##[group]" + CARGO) + r"(?: --no-fail-fast)?(?: 2>&1)?")
BINARY = re.compile(r"\s*Running (?:unittests|tests/)\s*.* \([^)]*/([^/()]+)-[0-9a-f]+\)")
CASE = re.compile(r"test (\S+) \.\.\. (ok|FAILED|ignored)(?:,.*)?")
RESULTS = {"ok": "passed", "FAILED": "failed", "ignored": "ignored"}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def read_tests(raw):
    active, target = False, None
    observed = {}
    for number, raw_line in enumerate(raw.decode("utf-8-sig", "replace").splitlines(), 1):
        line = ANSI.sub("", raw_line).partition("Z ")[2]
        if line.startswith("##[group]Run "):
            active = CARGO_GROUP.fullmatch(line) is not None
            target = None
        if not active:
            continue
        binary = BINARY.fullmatch(line)
        if binary:
            target = binary[1]
        elif line.lstrip().startswith(("Running ", "Doc-tests ")):
            target = None
        elif target and (case := CASE.fullmatch(line)):
            key = f"rust:{target}/{case[1]}"
            result = RESULTS[case[2]]
            previous = observed.get(key)
            if previous:
                if previous["status"] == result:
                    continue
                result = "failed" if "failed" in (result, previous["status"]) else "ambiguous"
            observed[key] = {"status": result, "log_line": number}
    return observed


def aggregate(statuses, gap=False):
    if "failed" in statuses:
        return "failed"
    if statuses and all(s == "passed" for s in statuses) and not gap:
        return "passed"
    if any(s in ("passed", "partial", "historical") for s in statuses):
        return "partial"
    return "not_observed"


def api(path, logs=False):
    args = ["gh", "api"]
    if logs:
        # New gh releases sanitize terminal control characters by default.
        if "--allow-escape-sequences" in subprocess.check_output(["gh", "api", "--help"], text=True):
            args.append("--allow-escape-sequences")
    return subprocess.check_output([*args, path])


def metadata(job):
    return {k: job[k] for k in ("id", "conclusion", "html_url", "labels", "started_at", "completed_at")}


def check_results(key, jobs, cases, references):
    if key.startswith("external:"):
        ref = key.split(":", 1)[1]
        if not re.fullmatch(r"docs/evidence/T\d\d-\d{4}-\d\d-\d\d\.json", ref):
            raise ValueError(f"invalid evidence path {ref}")
        data = (ROOT / ref).read_bytes()
        info = json.loads(data)
        references[ref] = {"sha256": digest(data), "source_commit": info["source_commit"],
                           "scope": info["scope"], "platform": info["platform"]}
        return {"status": "historical", "record": ref}
    if key.startswith("rust:"):
        runners, step_name = RUST, CARGO
    elif key.startswith("step:"):
        group, step_name = key[5:].split("|", 1)
        runners = RUST if group == "rust" else (group,)
    else:
        raise ValueError(f"unknown evidence selector {key}")
    observations = {}
    for runner in runners:
        job = jobs.get(runner, {})
        steps = [s for s in job.get("steps", []) if s["name"] == step_name]
        if len(steps) != 1:
            observations[runner] = {"status": "not_observed"}
            continue
        step = steps[0]
        result = {"step": step["number"], "step_conclusion": step["conclusion"]}
        if key.startswith("rust:"):
            result.update(cases.get(runner, {}).get(key, {"status": "not_observed"}))
        else:
            result["status"] = {"success": "passed", "failure": "failed"}.get(step["conclusion"], "not_observed")
        observations[runner] = result
    return {"status": aggregate([v["status"] for v in observations.values()]), "jobs": observations}


@cache
def lineage(repository, baseline, tested):
    if not re.fullmatch(r"[0-9a-f]{64}", baseline):
        raise ValueError("invalid mapping baseline")
    if baseline == tested:
        return "identical"
    return json.loads(api(f"repos/{repository}/compare/{baseline}...{tested}?per_page=1"))["status"]


def collect(repository, run_id, attempt, expected_commit=None, t10_live=None, t10_distribution=None):
    if not re.fullmatch(r"[\w.-]+/[\w.-]+", repository) or min(run_id, attempt) < 1:
        raise ValueError("invalid GitHub repository or run attempt")
    endpoint = f"repos/{repository}/actions/runs/{run_id}/attempts/{attempt}"
    run = json.loads(api(endpoint))
    if (run["repository"]["full_name"] != repository or run["path"] != ".github/workflows/check.yml"
            or run["run_attempt"] != attempt or run["id"] != run_id or run["event"] != "push"
            or (expected_commit and run["head_sha"] != expected_commit)):
        raise ValueError("workflow, event, repository, attempt or commit does not match")
    page = json.loads(api(endpoint + "/jobs?per_page=100"))
    if len(page["jobs"]) != page["total_count"]:
        raise ValueError("job inventory is incomplete")
    jobs, sources, cases = {}, {}, {}
    for job in page["jobs"]:
        name = job["name"]
        if name not in (*RUST, "schemas", "isolated-codex", "clean-install-restore"):
            continue
        if name in jobs:
            raise ValueError(f"duplicate job {name}")
        jobs[name] = job
        sources[name] = metadata(job)
        if name in RUST and any(s["name"] == CARGO and s["status"] == "completed"
                                and s["conclusion"] != "skipped" for s in job["steps"]):
            raw = api(f"repos/{repository}/actions/jobs/{job['id']}/logs", logs=True)
            cases[name] = read_tests(raw)
            sources[name]["log_sha256"] = digest(raw)
            toolchain = re.search(rb"Z name: ([A-Za-z0-9_.-]+)\s*$", raw, re.MULTILINE)
            if toolchain:
                sources[name]["rust_toolchain"] = toolchain[1].decode()

    spec = (ROOT / "specification/tests/acceptance.md").read_bytes()
    scope = {}
    for line in spec.decode().splitlines():
        if re.match(r"^\| T\d\d \|", line):
            identifier, setup, required = [s.strip() for s in line.strip("|").split("|")]
            scope[identifier] = {"setup": setup, "required": required}
    mapping = (ROOT / "docs/evidence/acceptance-map.json").read_bytes()
    catalog_info = json.loads(mapping)
    catalog = catalog_info["cases"]
    baseline = catalog_info["reviewed_from"]
    comparison = lineage(repository, baseline, run["head_sha"])
    current_scope = comparison in ("ahead", "identical")
    if list(scope) != IDS or list(catalog) != IDS:
        raise ValueError("specification and mapping must cover exactly T01 to T18")
    checks, references = {}, {}
    live = {"status": "not_observed"}
    if bool(t10_live) != bool(t10_distribution):
        raise ValueError("supply --t10-live and --t10-distribution together")
    if t10_live:
        import t10_evidence as t10
        with t10.verified_package(t10_distribution, run["head_sha"]) as (identity, _):
            aid = t10.artifact_id(api, repository, run_id, run["head_sha"], jobs, identity["zip_sha256"])
            record = t10.read_json(t10_live)
            t10.validate(record, identity)
            coordinates = {"repository": repository, "run_id": run_id, "attempt": attempt, "artifact_id": aid}
            if t10.date(record["tested_at"]) < t10.date(jobs["rust (macos-15)"]["started_at"]):
                raise ValueError("live probe predates the candidate build")
            if record["actions"] != coordinates:
                raise ValueError("live probes refer to a different Check artifact or attempt")
            live = {"status": "passed", "record_sha256": t10.file_digest(t10_live),
                    "actions": coordinates, "package": identity, "tested_at": record["tested_at"],
                    "host": record["host"], "results": record["results"]}
    for identifier, assertions in catalog.items():
        for a in assertions:
            for key in a["checks"]:
                if key not in checks:
                    checks[key] = live if key == "live:T10" else check_results(key, jobs, cases, references)
                    if key.startswith("rust:"):
                        path = catalog_info["test_sources"][key]
                        name = key.split("/")[-1].split("::")[-1]
                        if not re.search(r"\bfn " + re.escape(name) + r"\s*\(", (ROOT / path).read_text()):
                            raise ValueError(f"test locator does not resolve: {key} in {path}")
                        checks[key]["source_path"] = path
            a["status"] = aggregate([checks[k]["status"] for k in a["checks"]], a.get("gap"))
            within_scope = current_scope
            if "reviewed_from" in a:
                relation = lineage(repository, a["reviewed_from"], run["head_sha"])
                a["tested_commit_relative_to_assertion"] = relation
                within_scope = within_scope and relation in ("ahead", "identical")
            if not within_scope and a["status"] in ("passed", "partial", "failed"):
                a["status"] = "historical"
        scope[identifier]["assertions"] = assertions
        statuses = [a["status"] for a in assertions if not a.get("context_only")]
        scope[identifier]["status"] = aggregate(statuses)
        if not current_scope and "historical" in statuses:
            scope[identifier]["status"] = "historical"
    counts = collections.Counter(v["status"] for v in scope.values())
    return {"format": 1, "repository": repository, "run_id": run_id, "attempt": attempt,
            "tested_commit": run["head_sha"], "mapping_baseline": baseline,
            "tested_commit_relative_to_baseline": comparison, "run_url": run["html_url"],
            "collector_sha256": digest(Path(__file__).read_bytes()), "spec_sha256": digest(spec),
            "map_sha256": digest(mapping), "jobs": sources, "counts": dict(counts),
            "acceptance": scope, "checks": checks, "external_records": references}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--run-id", type=int, required=True)
    parser.add_argument("--attempt", type=int, required=True)
    parser.add_argument("--expected-commit")
    parser.add_argument("--t10-live", type=Path, help="operator-captured results for this exact candidate")
    parser.add_argument("--t10-distribution", type=Path, help="original macOS Actions artifact ZIP")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--strict", action="store_true", help="fail unless every acceptance row passed")
    args = parser.parse_args()
    report = collect(args.repository, args.run_id, args.attempt, args.expected_commit, args.t10_live, args.t10_distribution)
    args.output.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
    print(f"{report['tested_commit']} {report['counts']}")
    return int(args.strict and report["counts"].get("passed", 0) != len(IDS))


if __name__ == "__main__":
    sys.exit(main())
