"""Exercise declared process capabilities of a packaged binary on the CI target."""
import argparse
import hashlib
import json
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

IMAGE = "docker.io/library/busybox@sha256:5624bb6777cf469b1fb50ae3f981b15d2715ee2fffaf20b9998cfb7843726835"
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("binary", type=Path)
parser.add_argument("--unsupported-macos", action="store_true")
args = parser.parse_args()
binary = args.binary.resolve(strict=True)
if args.unsupported_macos:
    if sys.platform != "darwin":
        raise RuntimeError("the unsupported macOS fixture must run on macOS")
else:
    subprocess.run(["docker", "pull", "--platform", "linux/amd64", IMAGE], check=True)

with tempfile.TemporaryDirectory() as temporary:
    root = Path(temporary)
    home = root / "home"
    workspace = root / "workspace"
    (workspace / "nested").mkdir(parents=True)
    source = workspace / "nested" / "input.txt"
    source.write_bytes(b"abc\n")
    (workspace / "private").write_text("private canary")
    (workspace / "linked").symlink_to(source)
    base = [str(binary), "--home", str(home)]

    def call(*args, success=True):
        p = subprocess.run([*base, *args], capture_output=True, text=True, timeout=40)
        if (p.returncode == 0) != success:
            raise AssertionError((args, p.returncode, p.stdout, p.stderr))
        return json.loads(p.stdout) if success else p.returncode

    def register(name, program, output=1024):
        profile = root / (name + ".json")
        profile.write_text(json.dumps(dict(program=program, max_timeout_ms=40000,
                                          max_output_bytes=output)))
        return call("process", "register", name, str(profile))

    ws = call("workspace", "register", str(workspace), "--label", "test")["id"]

    def prepare(profile, *argv, cwd=".", timeout="15000", success=True):
        result = call("process", "prepare", "--command", profile, "--workspace", ws,
                      "--cwd", cwd, "--timeout-ms", timeout, "--", *argv, success=success)
        return result["seal"] if success else result

    def blob(digest):
        content = (home / "artifacts" / digest).read_bytes()
        assert hashlib.sha256(content).hexdigest() == digest
        return content

    count = register("count", "word_count")
    if args.unsupported_macos:
        seal = prepare("count", "-c", "input.txt", cwd="nested")
        call("process", "grant", seal)
        assert call("process", "dispatch", seal, success=False) == 3
        observed = call("process", "status", seal)
        transition, receipt = observed["transition"], observed["receipt"]
        assert transition["from"] == "authorized" and transition["to"] == "unsent"
        assert receipt["reason"] == "profile_unavailable_or_revoked" and receipt["quiescent"]
        assert receipt["seal"] == seal and receipt["exit_status"] is None
        assert receipt["stdout_ref"] is None and receipt["stderr_ref"] is None
        assert call("process", "dispatch", seal, success=False) == 3
        assert call("process", "status", seal) == observed
        sys.exit(0)
    register("digest", "sha256", 16)
    register("pause", "sleep")
    for bad in ("-o", "../private", "/etc/passwd", "./input.txt", "nested//input.txt", "linked"):
        prepare("count", bad, success=False)
    prepare("unknown", "nested/input.txt", success=False)

    seal = prepare("count", "-c", "input.txt", cwd="nested")
    call("process", "dispatch", seal, success=False)
    call("process", "grant", seal)
    source.write_text("newer working copy")
    result = call("process", "dispatch", seal)
    receipt = json.loads(blob(result["receipt_ref"]))
    assert receipt["seal"] == seal and receipt["quiescent"] and receipt["exit_status"] == 0
    assert blob(receipt["stdout_ref"]).split() == [b"4", b"input.txt"]
    assert blob(receipt["stderr_ref"]) == b"" and not receipt["truncated"]
    call("process", "dispatch", seal, success=False)

    seal = prepare("digest", "nested/input.txt")
    call("process", "grant", seal)
    result = call("process", "dispatch", seal)["receipt"]
    assert result["truncated"] and len(blob(result["stdout_ref"])) == 16

    seal = prepare("count", "nested/input.txt")
    call("process", "grant", seal)
    call("process", "disable", "count", "--expected-epoch", count["epoch"])
    call("process", "dispatch", seal, success=False)
    assert call("process", "status", seal)["receipt"]["disposition"] == "unsent"

    seal = prepare("pause", "30", timeout="900")
    call("process", "grant", seal)
    call("process", "dispatch", seal, success=False)
    receipt = call("process", "status", seal)["receipt"]
    assert receipt["reason"] == "timeout" and receipt["quiescent"]

    for interrupt in (signal.SIGINT, signal.SIGKILL):
        seal = prepare("pause", "30", timeout="20000")
        call("process", "grant", seal)
        name = "tenon-command-" + seal
        supervisor = subprocess.Popen([*base, "process", "dispatch", seal])
        try:
            for _ in range(100):
                probe = subprocess.run(["docker", "inspect", "--format", "{{.State.Running}}", name],
                                       capture_output=True, text=True)
                if probe.returncode == 0 and probe.stdout.strip() == "true":
                    break
                assert supervisor.poll() is None
                time.sleep(0.1)
            else:
                raise AssertionError("container did not start")
            subprocess.run(["docker", "exec", name, "/bin/sh", "-ec", """
                test "$(id -u)" = 65534
                test "$(ls /sys/class/net)" = lo
                test ! -e /workspace/private
                test ! -e /var/run/docker.sock
                if touch /workspace/denied || touch /denied; then exit 1; fi
                grep -q '^NoNewPrivs:[[:space:]]*1' /proc/self/status
                grep -q '^CapEff:[[:space:]]*0000000000000000' /proc/self/status
            """], check=True)
            subprocess.run(["docker", "exec", "-d", name, "/bin/sleep", "30"], check=True)
            supervisor.send_signal(interrupt)
            assert supervisor.wait(timeout=20) != 0
            if interrupt == signal.SIGINT:
                receipt = call("process", "status", seal)["receipt"]
                assert receipt["quiescent"] and receipt["reason"] == "cancelled_or_expired"
                assert subprocess.run(["docker", "inspect", name], capture_output=True).returncode != 0
            else:
                assert call("recover", success=False) == 5
                receipt = call("process", "status", seal)["receipt"]
                assert receipt["disposition"] == "unknown" and not receipt["quiescent"]
                call("process", "dispatch", seal, success=False)
        finally:
            if supervisor.poll() is None:
                supervisor.kill()
                supervisor.wait()
            subprocess.run(["docker", "rm", "-f", name], capture_output=True)
