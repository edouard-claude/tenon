#!/usr/bin/env python3
"""Measure one isolated Tenon owner against a local streaming fixture."""
import argparse
import contextlib
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import runpy
import secrets
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

SETUP = runpy.run_path(str(Path(__file__).with_name("test-packed-web.py")))["setup_chat"]
# CI acceptance limits apply to the release binary on both baseline targets.
LIMITS = {"admission_p95_ms": 500, "cancel_to_disposition_ms": 2000, "server_peak_rss_mib": 256}


def measure(binary):
    token = secrets.token_urlsafe(32)
    with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as cleanup:
        directory = Path(tmp)
        home = directory / "home"
        config, provider, workspace = SETUP(binary, home, directory, cleanup)
        with config.open("a") as f:
            f.write("\n[limits]\nmax_runs=1\nmax_queued=2\n")
        server = subprocess.Popen(
            [binary, "--home", home, "--config", config, "serve", "--bind", "127.0.0.1:0"],
            env={**os.environ, "TENON_API_TOKEN": token}, stderr=subprocess.PIPE, text=True,
        )
        def reap():
            server.terminate()
            _, status, usage = os.wait4(server.pid, 0)
            server.returncode = os.waitstatus_to_exitcode(status)
            server.stderr.close()
            return usage.ru_maxrss / (2**20 if sys.platform == "darwin" else 1024)

        try:
            line = server.stderr.readline().strip()
            if not line.startswith("Listening on http://127.0.0.1:"):
                raise RuntimeError("fixture server failed to start")
            origin = line.removeprefix("Listening on ")
            http = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            def api(path, data=None):
                headers = {"Authorization": "Bearer " + token}
                if data is not None:
                    headers.update({"Content-Type": "application/json", "Idempotency-Key": secrets.token_urlsafe(24)})
                req = urllib.request.Request(origin + "/v1/" + path, headers=headers,
                                             data=json.dumps(data).encode() if data is not None else None)
                with http.open(req, timeout=5) as response:
                    return json.load(response)
            def start():
                session = api("sessions", {"workspace_id": workspace})
                return api("runs", {"session_id": session["id"], "agent": "writer", "input": "synthetic fixture"})
            def wait_for(path, predicate):
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    view = api(path)
                    if predicate(view):
                        return view
                    time.sleep(.01)
                raise TimeoutError(path)

            provider.finalize.set()
            measurements = []
            # Separate each admission from session creation and the provider.
            for _ in range(16):
                session = api("sessions", {"workspace_id": workspace})
                started = time.perf_counter()
                run = api("runs", {"session_id": session["id"], "agent": "writer", "input": "measure admission"})
                measurements.append((time.perf_counter() - started) * 1000)
                wait_for("runs/" + run["id"], lambda v: v["state"] == "succeeded")
            provider.finalize.clear()

            # The preview proves adapter acceptance before testing cancellation.
            active = start()
            path = "runs/" + active["id"]
            wait_for(path + "/preview", lambda v: "<partial>" in (v.get("preview") or {}).get("text", ""))
            queued = [start() for _ in range(2)]
            assert all(item["state"] == "queued" for item in queued)
            try:
                start()
            except urllib.error.HTTPError as error:
                if error.code != 429:
                    raise
                error.close()
            else:
                raise AssertionError("queue admitted a third pending run")
            live = api(path)
            started = time.perf_counter()
            api(path + "/cancel", {"expected_seq": live["last_seq"]})
            final = wait_for(path, lambda v: v["state"] in ("blocked_unknown", "cancelled"))
            cancel_ms = (time.perf_counter() - started) * 1000
        finally:
            try:
                peak = reap()
            finally:
                provider.finalize.set()
        if server.returncode:
            raise AssertionError(f"server shutdown returned {server.returncode}")
        # Observe SQLite before any Tenon command can run startup recovery.
        with sqlite3.connect(f"file:{home / 'tenon.sqlite'}?mode=ro", uri=True) as db:
            live_attempts, = db.execute(
                "SELECT count(*) FROM views WHERE collection='run' AND key=run_id "
                "AND json_extract(value,'$.attempt_active')=1"
            ).fetchone()
        if live_attempts:
            raise AssertionError(f"{live_attempts} synthetic inference attempts escaped shutdown fencing")

    return {
        "queue_capacity": 2, "saturation_http_status": 429, "cancel_disposition": final["state"],
        "admission_samples": len(measurements), "live_attempts_after_shutdown": live_attempts,
        "admission_p95_ms": round(sorted(measurements)[math.ceil(len(measurements)*.95)-1], 2),
        "cancel_to_disposition_ms": round(cancel_ms, 2), "server_peak_rss_mib": round(peak, 2),
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    digest = hashlib.sha256()
    with args.binary.open("rb") as binary:
        for block in iter(lambda: binary.read(1 << 20), b""):
            digest.update(block)
    if sys.platform == "darwin":
        chip = subprocess.check_output(["sysctl", "-n", "machdep.cpu.brand_string"], text=True).strip()
        memory = int(subprocess.check_output(["sysctl", "-n", "hw.memsize"], text=True))
    else:
        chip = next((line.split(":", 1)[1].strip() for line in Path("/proc/cpuinfo").read_text().splitlines()
                     if line.startswith("model name")), platform.machine())
        memory = int(next(line for line in Path("/proc/meminfo").read_text().splitlines()
                          if line.startswith("MemTotal:")).split()[1]) * 1024
    values = measure(args.binary.resolve())
    record = {"test_ids":["T02","T18"],"binary_sha256":digest.hexdigest(),"source_commit":os.getenv("GITHUB_SHA"),
              "platform":platform.platform(),"cpu":chip,"architecture":platform.machine(),"memory_bytes":memory,"logical_cpus":os.cpu_count(),
              "fixture":"loopback streaming peer","measurements":values,"limits":LIMITS}
    data = json.dumps(record, indent=2) + "\n"
    print(data, end="")
    if args.output:
        args.output.write_text(data)
    if any(values[k] > maximum for k, maximum in LIMITS.items()):
        raise SystemExit("runtime exceeded a published CI threshold")
