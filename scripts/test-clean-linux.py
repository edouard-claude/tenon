#!/usr/bin/env python3
"""Exercise the verified GNU release on an empty Linux rootfs. Requires Docker and sudo nsenter."""
import argparse
import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import platform
import re
import secrets
import shutil
import socket
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time
from urllib.parse import urlencode

TARGET = "x86_64-unknown-linux-gnu"
ORIGIN = "http://127.0.0.1:7337"
VALUE = {"message": "clean-install restore witness"}
SCRIPT = Path(__file__).resolve()


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def file_digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def run(args, **kwargs):
    return subprocess.run(args, check=True, stdout=subprocess.PIPE, timeout=90, **kwargs).stdout


def prepare_image(package, commit, tmp, image, report):
    run([sys.executable, SCRIPT.with_name("verify-release.py"), package, "--target", TARGET,
         "--commit", commit, "--release", "--version", "1.0.0"])
    provenance = json.loads((package / "BUILD-EVIDENCE.json").read_bytes())
    archive = package / f"tenon-{provenance['version']}-{TARGET}-release.tar.gz"
    build = tmp / "build"
    root = build / "rootfs"
    root.mkdir(parents=True)
    binary = root / "tenon"
    with tarfile.open(archive, "r:gz") as bundle, binary.open("wb") as out:
        shutil.copyfileobj(bundle.extractfile("tenon/tenon"), out)
    binary.chmod(0o555)
    require(file_digest(binary) == provenance["executable_sha256"], "extracted binary digest mismatch")
    closure = {"/tenon": file_digest(binary)}
    ldd = run(["ldd", binary], env={**os.environ, "LC_ALL": "C"}).decode()
    for line in ldd.splitlines():
        line = line.strip()
        if line.startswith("linux-vdso.so."):
            continue
        match = re.fullmatch(r"(?:\S+ => )?(/\S+) \(0x[0-9a-f]+\)", line)
        require(match, f"unresolved ldd entry: {line}")
        name = match[1]
        target = root / name.lstrip("/")
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(name, target)
        closure[name] = file_digest(target)
    require(any("ld-linux" in name for name in closure), "missing ELF interpreter")
    (build / "Dockerfile").write_text('FROM scratch\nCOPY rootfs/ /\nENTRYPOINT ["/tenon"]\n')
    run(["docker", "build", "--pull=false", "--network", "none", "--tag", image, build])
    report.update(binary_sha256=closure["/tenon"], archive_sha256=file_digest(archive),
                  manifest_sha256=file_digest(package / "SHA256SUMS"), rootfs_files=closure,
                  image_id=run(["docker", "image", "inspect", "-f", "{{.Id}}", image]).decode().strip())


def request(path, *, method="GET", headers=None, body=None, status=200):
    conn = http.client.HTTPConnection("127.0.0.1", 7337, timeout=5)
    try:
        conn.request(method, path, body=body, headers=headers or {})
        response = conn.getresponse()
        data = response.read(8 << 20)
        require(response.status == status, f"{method} {path}: HTTP {response.status}, expected {status}")
        return response.headers, data
    finally:
        conn.close()


def web_assets(server):
    denied, _ = request("/workflows/review", status=303)
    require(denied["Location"] == "/login", "editor accessible without session")
    login, form = request("/login")
    nonce = re.search(rb'name="csrf" value="([^"]+)"', form)[1].decode()
    code = run(["docker", "exec", server, "/tenon", "--home", "/state", "login-code", "--origin", ORIGIN])
    headers = {"Cookie": login["Set-Cookie"].split(";", 1)[0], "Origin": ORIGIN,
               "Content-Type": "application/x-www-form-urlencoded"}
    session, _ = request("/login", method="POST", headers=headers, status=303,
                         body=urlencode({"csrf": nonce, "token": code.decode().strip()}))
    require(session["Location"] == "/sessions", "browser login failed")
    owner, = [v for v in session.get_all("Set-Cookie") if "Max-Age=3600" in v]
    headers = {"Cookie": owner.split(";", 1)[0]}
    page, html = request("/workflows/review", headers=headers)
    require(b'id="definition-form"' in html and "connect-src 'self'" in page["Content-Security-Policy"],
            "missing local workflow editor")
    css, = re.findall(rb'<link rel="stylesheet" href="(/assets/[^"]+)"', html)
    js, = re.findall(rb'<script type="module" src="(/assets/[^"]+)"', html)
    assets = {}

    def fetch(path, mime):
        fields, data = request(path)
        sha = digest(data)
        require(sha in path and "immutable" in fields["Cache-Control"] and fields.get_content_type() == mime,
                f"invalid embedded asset: {path}")
        assets[path] = {"sha256": sha, "bytes": len(data), "mime": mime}
        return data

    fetch(css.decode(), "text/css")
    bootstrap = fetch(js.decode(), "text/javascript")
    module, = re.findall(rb"'\./([0-9a-f]{64}\.js)'", bootstrap)
    bindings = fetch("/assets/" + module.decode(), "text/javascript")
    wasm, = set(re.findall(rb"([0-9a-f]{64}\.wasm)", bindings))
    require(fetch("/assets/" + wasm.decode(), "application/wasm").startswith(b"\x00asm"), "invalid WASM")
    return assets


def backup_under_writes(info, bearer):
    def write():
        _, body = request("/v1/sessions", method="POST", status=201,
                          headers={**bearer, "Content-Type": "application/json",
                                   "Idempotency-Key": secrets.token_hex(24)},
                          body=json.dumps({"workspace_id": info["workspace"], "title": "snapshot boundary"}))
        return json.loads(body)["id"]

    before = write()
    writes = []
    acknowledged_in_flight = 0
    with subprocess.Popen(["docker", "exec", info["server"], "/tenon", "--home", "/state",
                           "backup", "/snapshots/online.sqlite"]) as backup:
        deadline = time.monotonic() + 60
        while backup.poll() is None and len(writes) < 80 and time.monotonic() < deadline:
            writes.append(write())
            if backup.poll() is None:
                acknowledged_in_flight += 1
            time.sleep(0.01)
        require(backup.wait(timeout=10) == 0, "online backup failed")
    require(acknowledged_in_flight, "no write acknowledged during backup invocation")
    return {"before": before, "around_backup": writes, "acknowledged_in_flight": acknowledged_in_flight,
            "after": write()}


def probe():
    """Host-side client, entering only the server's network namespace."""
    info = json.load(sys.stdin)
    require([n for _, n in socket.if_nameindex()] == ["lo"], "expected loopback-only network")
    for attempt in range(100):
        try:
            request("/login")
            break
        except OSError:
            if attempt == 99:
                raise
            time.sleep(0.05)
    bearer = {"Authorization": "Bearer " + info["token"]}
    assets = web_assets(info["server"])
    if not info.get("boundary"):
        return {"assets": assets, "boundary": backup_under_writes(info, bearer)}
    _, audit = request("/v1/audit?limit=100", headers=bearer)
    events = [e for e in json.loads(audit)["items"] if e["run_id"] == info["run"]]
    def signature(event):
        return event["seq"], event["kind"], event["generation"], event["at"]

    require(list(map(signature, events)) == list(map(signature, info["events"])), "restored audit differs from replay")
    _, body = request("/v1/runs/{run}/events/{seq}/artifacts/{artifact}".format(**info), headers=bearer)
    require(digest(body) == info["artifact"] and json.loads(body) == VALUE, "restored artifact mismatch")
    _, listing = request("/v1/sessions?limit=100", headers=bearer)
    listing = json.loads(listing)
    require(not listing.get("next_cursor"), "session listing incomplete")
    sessions = {row["id"] for row in listing["items"]}
    boundary = info["boundary"]
    ordered = [boundary["before"], *boundary["around_backup"], boundary["after"]]
    observed = [sid for sid in ordered if sid in sessions]
    require(0 < len(observed) < len(ordered) and ordered[:len(observed)] == observed,
            "snapshot omitted a pre-backup write or included writes past its consistent boundary")
    require(len(observed) <= boundary["acknowledged_in_flight"], "no concurrent acknowledged write after snapshot boundary")
    return {"network_interfaces": ["lo"], "assets": assets, "audit_events": len(events),
            "audit_sha256": digest(audit), "restored_boundary_prefix": observed,
            "artifact_sha256": digest(body), "browser_login": "single-use code"}


def exercise(tmp, image, report):
    for area in ("original", "restored", "damaged", "workspace", "snapshots"):
        (tmp / area).mkdir(mode=0o700)
    definition = {"version": 1, "id": "review", "max_parallel": 1, "edges": [], "nodes": [
        {"id": "approval", "kind": "gate", "target": "Approve candidate",
         "inputs": {"message": {"input_pointer": "/message"}}}]}
    (tmp / "workspace" / "workflow.json").write_text(json.dumps(definition))
    # A checkpoint puts a real 8 MiB artifact into the online backup workload.
    (tmp / "workspace" / "payload.bin").write_bytes(bytes(range(256)) * (1 << 15))
    options = ["--network", "none", "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
               "--user", f"{os.getuid()}:{os.getgid()}", "--env", "HOME=/state",
               "--tmpfs", "/tmp:rw,nosuid,nodev,noexec,size=128m"]
    env = {**os.environ, "TENON_API_TOKEN": secrets.token_urlsafe(32)}

    def container(home, *args, flags=(), check=True):
        mounts = ["-v", f"{tmp / home}:/state", "-v", f"{tmp / 'workspace'}:/workspace:ro",
                  "-v", f"{tmp / 'snapshots'}:/snapshots" + ("" if home == "original" else ":ro")]
        return subprocess.run(["docker", "run", *flags, *options, *mounts, image, "--home", "/state", *args],
                              stdout=subprocess.PIPE, check=check, timeout=60, env=env)

    def cli(home, *args):
        return container(home, *args, flags=["--rm"]).stdout

    @contextlib.contextmanager
    def server(home):
        name = f"{image}-{home}"
        container(home, "serve", "--bind", "127.0.0.1:7337", flags=["-d", "--name", name, "-e", "TENON_API_TOKEN"])
        try:
            yield name
            run(["docker", "kill", "--signal=TERM", name])
            code = run(["docker", "wait", name]).decode().strip()
            require(code == "0", f"server exit after SIGTERM: {code}")
            report.setdefault("sigterm_exit_codes", {})[home] = int(code)
        finally:
            subprocess.run(["docker", "rm", "-f", name], stdout=subprocess.DEVNULL, check=False, timeout=20)

    def network(name, **kwargs):
        pid = run(["docker", "inspect", "-f", "{{.State.Pid}}", name]).decode().strip()
        return json.loads(run(["sudo", "-n", "nsenter", "--target", pid, "--net", "--",
                               sys.executable, "-B", SCRIPT, "--probe"],
                              input=json.dumps({"server": name, "token": env["TENON_API_TOKEN"], **kwargs}).encode()))

    cli("original", "init")
    workspace = json.loads(cli("original", "workspace", "register", "/workspace", "--label", "clean"))["id"]
    report["checkpoint"] = json.loads(cli("original", "workspace", "checkpoint", workspace, "payload.bin"))
    revision = json.loads(cli("original", "workflow", "import", "/workspace/workflow.json"))["revision"]
    pending = json.loads(cli("original", "workflow", "run", "review", "--revision", revision,
                             "--workspace", workspace, "--inputs", json.dumps(VALUE)))
    require(pending["state"] == "awaiting_approval", "workflow did not stop at gate")
    rid = pending["run_id"]
    done = json.loads(cli("original", "workflow", "gate", rid, "approval", "grant",
                          "--ordinal", "1", "--generation", pending["generation"]))
    require(done["state"] == "succeeded", "gate did not complete")
    artifact = done["nodes"]["approval"]["output_ref"]
    journal = cli("original", "replay", rid)
    events = [json.loads(line) for line in journal.splitlines()]
    seq = next(e["seq"] for e in events if e["kind"] == "node.transition" and e["data"].get("output_ref") == artifact)
    report["workflow"] = {"run": rid, "state": done["state"], "revision": revision,
                          "artifact_sha256": artifact, "replay_sha256": digest(journal)}
    with server("original") as original:
        source = network(original, workspace=workspace)
        boundary = source["boundary"]
        report["clean_install_assets"] = source["assets"]
    snapshot = tmp / "snapshots" / "online.sqlite"
    report["backup"] = {"sha256": file_digest(snapshot), "bytes": snapshot.stat().st_size, **boundary}
    corrupt = snapshot.with_name("corrupt.sqlite")
    shutil.copyfile(snapshot, corrupt)
    with contextlib.closing(sqlite3.connect(corrupt)) as db:
        affected = db.execute("UPDATE backup_artifacts SET bytes=zeroblob(length(bytes)) WHERE digest=?", (artifact,))
        require(affected.rowcount == 1, "output artifact missing in backup inventory")
        db.commit()
    rc = container("damaged", "restore", "/snapshots/corrupt.sqlite", flags=["--rm"], check=False).returncode
    require(rc == 4 and not (tmp / "damaged" / "tenon.sqlite").exists(), "published corrupted snapshot")
    report["corrupt_restore_exit"] = rc
    cli("restored", "restore", "/snapshots/online.sqlite")
    doctor = json.loads(cli("restored", "doctor"))
    require(doctor["journal"] == "verified", "restored journal did not verify")
    report["doctor"] = {"journal": doctor["journal"], "store_version": doctor["store_version"]}
    with server("restored") as restored:
        report["restored"] = network(restored, boundary=boundary, run=rid, seq=seq, artifact=artifact, events=events)
    require(report["restored"]["assets"] == report["clean_install_assets"], "changed embedded assets")
    reopened = cli("restored", "replay", rid)
    require(reopened == journal, "reopened journal differs after shutdown")
    require(json.loads(cli("restored", "workflow", "inspect", rid, "approval"))["output"] == VALUE,
            "reopened workflow result differs")
    report["reopened_replay_sha256"] = digest(reopened)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", type=Path)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    report = {"schema_version": 1, "status": "failed", "target": TARGET, "commit": args.commit,
              "scope": ["T16 clean Linux release installation and local assets",
                        "T17 online backup, corrupt artifact rejection and fresh-home restore"]}
    try:
        require(platform.system() == "Linux" and platform.machine() == "x86_64", "requires x86_64 Linux")
        require(os.getuid() != 0, "run the drill as an unprivileged Docker user with sudo nsenter")
        with tempfile.TemporaryDirectory(prefix="tenon-clean-") as work:
            image = "tenon-clean-" + secrets.token_hex(8)
            try:
                prepare_image(args.package, args.commit, Path(work), image, report)
                exercise(Path(work), image, report)
            finally:
                subprocess.run(["docker", "image", "rm", image], stdout=subprocess.DEVNULL, check=False, timeout=20)
        report["status"] = "passed"
    finally:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    if sys.argv[1:] == ["--probe"]:
        print(json.dumps(probe()))
    else:
        main()
