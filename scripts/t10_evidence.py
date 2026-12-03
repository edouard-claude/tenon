"""Capture operator-run live probes with the exact macOS release package from Check."""

import argparse
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
import json
import math
import os
from pathlib import Path
import platform
import ipaddress
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from urllib.parse import urlsplit

TARGET = "aarch64-apple-darwin"
ARTIFACT = "unsigned-distribution-macos-15"
FORM = "tenon.live-inference.v1"
VERIFIER = runpy.run_path(str(Path(__file__).with_name("verify-release.py")))
HASH = r"[0-9a-f]{64}"
REVISION = r"(?:[0-9a-f]{40}|[0-9a-f]{64})"
ID = r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}"
MODEL = r"[A-Za-z0-9][A-Za-z0-9_.+-]*(?:/[A-Za-z0-9][A-Za-z0-9_.:+-]*)?"


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def file_digest(path):
    with path.open("rb") as stream:
        return VERIFIER["checksum"](stream)


def read_json(path):
    require(path.stat().st_size <= 32768, "oversize live record")
    def unique(pairs):
        result = dict(pairs)
        require(len(result) == len(pairs), "duplicate live evidence field")
        return result
    return json.loads(path.read_bytes(), object_pairs_hook=unique)


def date(text):
    value = datetime.fromisoformat(text.replace("Z", "+00:00"))
    require(value.utcoffset() is not None, "timestamp lacks a timezone")
    return value


def artifact_id(api, repository, run_id, commit, jobs, distribution_hash):
    job = jobs.get("rust (macos-15)", {})
    require(any(s["name"] == "Retain unsigned package evidence" and s["conclusion"] == "success"
                for s in job.get("steps", [])), "this attempt has no completed macOS package upload")
    page = json.loads(api(f"repos/{repository}/actions/runs/{run_id}/artifacts?name={ARTIFACT}&per_page=100"))
    require(page["total_count"] == len(page["artifacts"]), "incomplete Actions artifact list")
    matches = [a for a in page["artifacts"] if a["name"] == ARTIFACT
               and a["workflow_run"]["id"] == run_id and a["workflow_run"]["head_sha"] == commit
               and a.get("digest") == "sha256:" + distribution_hash
               and date(job["started_at"]) <= date(a["created_at"]) <= date(job["completed_at"])]
    require(len(matches) == 1, "ZIP digest does not match the candidate upload in this attempt")
    return matches[0]["id"]


def checked_source(source):
    dirty = source.get("dirty")
    if source.get("kind") == "git":
        return dirty is False
    # Older Check archives could only attest the archive hash. Never accept a known dirty tree.
    return (source.get("kind") == "source-archive" and (dirty is False or dirty is None)
            and bool(re.fullmatch(HASH, source.get("archive_sha256") or "")))


@contextmanager
def verified_package(distribution, commit, executable=False):
    require(re.fullmatch(HASH, commit), "invalid source commit")
    with tempfile.TemporaryDirectory(prefix="tenon-t10-") as tmp:
        root = Path(tmp)
        with zipfile.ZipFile(distribution) as archive:
            infos = archive.infolist()
            require(len(infos) in (5, 6) and sum(i.file_size for i in infos) <= 512 * 1024**2,
                    "unexpected package contents or size")
            for info in infos:
                if info.is_dir() and info.filename == TARGET + "/":
                    continue
                name = info.filename.removeprefix(TARGET + "/")
                require(info.filename == TARGET + "/" + name and re.fullmatch(r"[A-Za-z0-9_.+-]+", name)
                        and not name.startswith("."), "unexpected package path")
                with archive.open(info) as src, (root / name).open("xb") as dst:
                    shutil.copyfileobj(src, dst)
        name, _ = VERIFIER["verify"](root, expected_target=TARGET, expected_commit=commit, release=True)
        evidence = json.loads((root / "BUILD-EVIDENCE.json").read_bytes())
        source = evidence["source"]
        require(checked_source(source), "unverified source provenance")
        identity = {"source_commit": commit, "target": TARGET, "zip_sha256": file_digest(distribution),
                    "archive": name, "archive_sha256": file_digest(root / name),
                    "binary_sha256": evidence["executable_sha256"], "source": source, "rustc": evidence["rustc"]}
        binary = root / "tenon"
        if executable:
            with tarfile.open(root / name, mode="r|gz") as tar:
                for member in tar:
                    if member.name == "tenon/tenon":
                        with binary.open("xb") as dst:
                            shutil.copyfileobj(tar.extractfile(member), dst)
                        break
            require(file_digest(binary) == identity["binary_sha256"], "probe binary digest mismatch")
            binary.chmod(0o700)
        yield identity, binary


def validate_result(row):
    require(set(row) == {"kind", "profile", "model", "service", "model_revision", "checks", "seconds", "tools_executed", "catalog_tools_declared"},
            "unexpected model observation fields")
    kind = row["kind"]
    require(row["catalog_tools_declared"] is None or type(row["catalog_tools_declared"]) is bool, "invalid catalog capabilities")
    require(type(row["tools_executed"]) is int and row["tools_executed"] == 0, "live probe executed a tool")
    require(kind in ("mlx", "openrouter") and re.fullmatch(ID, row["profile"]), "invalid profile")
    require(re.fullmatch(MODEL, row["model"]) and len(row["model"]) <= 256, "invalid public model identifier")
    require(isinstance(row["seconds"], (float, int)) and not isinstance(row["seconds"], bool)
            and math.isfinite(row["seconds"]) and row["seconds"] > 0, "invalid probe duration")
    checks = row["checks"]
    require(set(checks) == {"streamed_text", "structured_tool_call", "schema_validated", "usage_reported"},
            "invalid live check fields")
    require(checks["streamed_text"] == "pass" and checks["structured_tool_call"] == "pass"
            and checks["schema_validated"] is True and type(checks["usage_reported"]) is bool, "incomplete live checks")
    if kind == "mlx":
        require(re.fullmatch(REVISION, row["model_revision"])
                and re.fullmatch(r"mlx-lm [0-9][A-Za-z0-9.+-]{0,63}", row["service"]), "missing pinned MLX service or weights")
    else:
        require(row["service"] == "https://openrouter.ai/api/v1"
                and row["model_revision"] == "provider-managed", "invalid OpenRouter service")


def validate(record, identity):
    require(set(record) == {"format", "test_id", "package", "actions", "tested_at", "host", "results"}
            and set(record["host"]) == {"system", "machine", "release"}, "unexpected T10 record fields")
    require(record["format"] == FORM and record["test_id"] == "T10" and record["package"] == identity,
            "record does not describe the supplied package")
    require(record["host"]["system"] == "Darwin" and record["host"]["machine"] == "arm64"
            and re.fullmatch(r"[0-9.]+", record["host"]["release"]), "MLX requires a macOS arm64 host")
    require(date(record["tested_at"]) <= datetime.now(timezone.utc) + timedelta(minutes=5), "future probe timestamp")
    rows = record["results"]
    require(len(rows) == 2 and {r["kind"] for r in rows} == {"mlx", "openrouter"}
            and len({r["profile"] for r in rows}) == 2, "requires separate MLX and OpenRouter profiles")
    for row in rows:
        validate_result(row)


def clean_result(raw, kind, profile, service, revision):
    require(raw["provider"] == kind and raw["profile"] == profile, "probe returned a different backend or profile")
    model = raw["model"]
    require(raw["catalog"]["model"] == model, "catalog does not contain the probed model")
    if model.startswith("/"):
        match = re.search(r"/models--([^/]+?)--([^/]+)/snapshots/(" + REVISION + r")/?$", model)
        require(kind == "mlx" and match and match[3] == revision, "local model must identify the pinned public snapshot")
        model = f"{match[1]}/{match[2]}"
    fields = ("streamed_text", "structured_tool_call", "schema_validated", "usage_reported")
    result = {"kind": kind, "profile": profile, "model": model, "service": service, "model_revision": revision,
              "checks": {f: raw["checks"][f] for f in fields}, "seconds": raw["seconds"], "tools_executed": raw["tools_executed"],
              "catalog_tools_declared": raw["catalog"]["tools_declared"]}
    validate_result(result)
    return result


def check_profiles(config, local, remote):
    import tomllib
    profiles = tomllib.loads(config.read_text())["models"]
    mlx = profiles[local]
    router = profiles[remote]
    require(mlx["kind"] == "mlx" and router["kind"] == "openrouter"
            and router["endpoint"].rstrip("/") == "https://openrouter.ai/api/v1", "invalid OpenRouter or MLX profile")
    endpoint = urlsplit(mlx["endpoint"])
    host = endpoint.hostname
    require(endpoint.scheme in ("http", "https") and not endpoint.username and not endpoint.password
            and not endpoint.query and not endpoint.fragment and host
            and (host == "localhost" or ipaddress.ip_address(host).is_loopback), "MLX service must be loopback")
    return {local: mlx["model"], remote: router["model"]}


def main():
    from conformance import api
    p = argparse.ArgumentParser(description=__doc__)
    for name in ("repository", "commit", "mlx-profile", "openrouter-profile", "mlx-version", "mlx-revision"):
        p.add_argument("--" + name, required=True)
    for name in ("distribution", "config", "home", "output"):
        p.add_argument("--" + name, type=Path, required=True)
    for name in ("run-id", "attempt"):
        p.add_argument("--" + name, type=int, required=True)
    args = p.parse_args()
    require(platform.system() == "Darwin" and platform.machine() == "arm64", "run live capture on Apple Silicon")
    require(re.fullmatch(r"[\w.-]+/[\w.-]+", args.repository) and min(args.run_id, args.attempt) > 0
            and re.fullmatch(HASH, args.commit), "invalid run coordinates")
    require(args.mlx_profile != args.openrouter_profile and all(re.fullmatch(ID, x) for x in (args.mlx_profile, args.openrouter_profile))
            and re.fullmatch(REVISION, args.mlx_revision) and re.fullmatch(r"[0-9][A-Za-z0-9.+-]{0,63}", args.mlx_version),
            "invalid profile or MLX provenance")
    endpoint = f"repos/{args.repository}/actions/runs/{args.run_id}/attempts/{args.attempt}"
    run = json.loads(api(endpoint))
    require(run["head_sha"] == args.commit and run["path"] == ".github/workflows/check.yml"
            and run["event"] == "push" and run["run_attempt"] == args.attempt, "invalid Check candidate")
    jobs = {j["name"]: j for j in json.loads(api(endpoint + "/jobs?per_page=100"))["jobs"]}
    config_hash = file_digest(args.config)
    models = check_profiles(args.config, args.mlx_profile, args.openrouter_profile)
    require(not args.output.exists() and args.output.parent.is_dir(), "supply a new file in an existing output directory")
    with verified_package(args.distribution, args.commit, executable=True) as (identity, binary):
        aid = artifact_id(api, args.repository, args.run_id, args.commit, jobs, identity["zip_sha256"])
        rows = []
        for kind, profile, service, revision in [
            ("mlx", args.mlx_profile, "mlx-lm " + args.mlx_version, args.mlx_revision),
            ("openrouter", args.openrouter_profile, "https://openrouter.ai/api/v1", "provider-managed"),
        ]:
            require(file_digest(args.config) == config_hash, "probe configuration changed")
            out = subprocess.run([binary, "--home", args.home, "--config", args.config, "models", "probe", profile, "--live"],
                                 capture_output=True, timeout=180)
            require(out.returncode == 0 and len(out.stdout) < 32768, f"{kind} live probe did not complete")
            raw = json.loads(out.stdout)
            require(raw["model"] == models[profile], "live probe selected a different configured model")
            rows.append(clean_result(raw, kind, profile, service, revision))
        require(file_digest(args.config) == config_hash, "probe configuration changed")
        record = {"format": FORM, "test_id": "T10", "package": identity,
                  "actions": {"repository": args.repository, "run_id": args.run_id, "attempt": args.attempt, "artifact_id": aid},
                  "tested_at": datetime.now(timezone.utc).isoformat(), "results": rows,
                  "host": {"system": platform.system(), "machine": platform.machine(), "release": platform.mac_ver()[0]}}
        validate(record, identity)
        with tempfile.NamedTemporaryFile(mode="w", dir=args.output.parent) as dst:
            json.dump(record, dst, indent=2, sort_keys=True)
            dst.write("\n")
            dst.flush()
            os.link(dst.name, args.output)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, TypeError, OSError, zipfile.BadZipFile, tarfile.TarError, subprocess.SubprocessError) as exc:
        sys.exit(f"T10 capture failed: {exc}")
