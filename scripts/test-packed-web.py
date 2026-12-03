#!/usr/bin/env python3
"""Exercise a packaged Tenon binary in offline Chromium, using only Python's standard library."""
import argparse
import contextlib
import fcntl
import hashlib
import json
import os
import pathlib
import secrets
import select
import shutil
import signal
import subprocess
import tempfile
import time
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[1]


class Browser:
    """Chrome DevTools pipe, isolated from the user's existing browser and profile."""

    def __init__(self, binary, profile):
        to_browser, self.writer = os.pipe()
        self.reader, from_browser = os.pipe()
        self.stderr_path = pathlib.Path(profile).parent / "chromium.stderr"
        self.messages = b""
        self.serial = 0
        self.session = None
        # remap only temporary descriptors; leave the parent's 3 and 4 untouched
        inbound = fcntl.fcntl(to_browser, fcntl.F_DUPFD_CLOEXEC, 10)
        outbound = fcntl.fcntl(from_browser, fcntl.F_DUPFD_CLOEXEC, 10)
        flags = ["--headless", "--disable-gpu", "--no-first-run", "--disable-extensions",
                 "--disable-background-networking", "--remote-debugging-pipe",
                 "--proxy-server=http://127.0.0.1:9", "--proxy-bypass-list=127.0.0.1",
                 f"--user-data-dir={profile}", "about:blank"]
        self.pid = os.posix_spawn(str(binary), [str(binary), *flags], os.environ, file_actions=[
            (os.POSIX_SPAWN_DUP2, inbound, 3), (os.POSIX_SPAWN_DUP2, outbound, 4),
            (os.POSIX_SPAWN_OPEN, 2, str(self.stderr_path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)])
        for fd in (to_browser, from_browser, inbound, outbound):
            os.close(fd)

    def close(self):
        os.close(self.writer)
        os.close(self.reader)
        with contextlib.suppress(ProcessLookupError):
            os.kill(self.pid, signal.SIGTERM)
        os.waitpid(self.pid, 0)

    def call(self, method, **params):
        self.serial += 1
        data = {"id": self.serial, "method": method, "params": params}
        if self.session:
            data["sessionId"] = self.session
        os.write(self.writer, json.dumps(data).encode() + b"\0")
        while True:
            while b"\0" not in self.messages:
                if not select.select([self.reader], [], [], 10)[0]:
                    raise TimeoutError(method)
                chunk = os.read(self.reader, 65536)
                if not chunk:
                    diagnostic = self.stderr_path.read_bytes()[-8192:].decode(errors="replace")
                    raise RuntimeError(f"Chromium disconnected during {method}: {diagnostic}")
                self.messages += chunk
            raw, self.messages = self.messages.split(b"\0", 1)
            message = json.loads(raw)
            if message.get("id") == self.serial:
                if "error" in message:
                    raise RuntimeError(message["error"])
                return message["result"]

    def evaluate(self, expression):
        reply = self.call("Runtime.evaluate", expression=expression, returnByValue=True)
        if "exceptionDetails" in reply:
            raise RuntimeError(reply["exceptionDetails"])
        return reply["result"].get("value")

    def wait_for(self, condition):
        end = time.monotonic() + 10
        while time.monotonic() < end:
            if self.evaluate(condition):
                return
            time.sleep(.05)
        raise AssertionError((condition, self.evaluate("document.body.innerText.slice(0, 800)")))

    def key(self, key="Enter", code=13):
        for phase in ("keyDown", "keyUp"):
            self.call("Input.dispatchKeyEvent", type=phase, key=key, code=key,
                      text="\r" if phase == "keyDown" else "", windowsVirtualKeyCode=code)

    def activate(self, selector):
        self.evaluate(f"document.querySelector({json.dumps(selector)}).focus()")
        self.key()

    def value(self, selector, value):
        self.evaluate(f"document.querySelector({json.dumps(selector)}).value={json.dumps(value)}")


def exercise(binary, chrome, directory):
    token = secrets.token_urlsafe(32)
    home = directory / "home"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with contextlib.ExitStack() as cleanup:
        server = subprocess.Popen([binary, "--home", home, "serve", "--bind", "127.0.0.1:0"],
                                  stderr=subprocess.PIPE, text=True,
                                  env={**os.environ, "TENON_API_TOKEN": token})
        cleanup.callback(server.wait, 5)
        cleanup.callback(server.terminate)
        line = server.stderr.readline().strip()
        assert line.startswith("Listening on http://127.0.0.1:"), line
        origin = line.removeprefix("Listening on ")

        def request(path, body=None, headers=None):
            req = urllib.request.Request(origin + path,
                                         data=json.dumps(body).encode() if body is not None else None,
                                         method="PUT" if body is not None else "GET",
                                         headers={"Authorization": "Bearer " + token,
                                                  "Content-Type": "application/json",
                                                  "Idempotency-Key": secrets.token_urlsafe(24),
                                                  **(headers or {})})
            with opener.open(req, timeout=5) as response:
                return json.load(response), response.headers["etag"]

        route = "/v1/workflows/review"
        example = json.loads((ROOT / "specification/examples/workflow.json").read_text())
        old, etag = request(route, example, {"If-None-Match": "*"})
        browser = Browser(chrome, directory / "profile")
        cleanup.callback(browser.close)
        target = browser.call("Target.createTarget", url="about:blank")["targetId"]
        browser.session = browser.call("Target.attachToTarget", targetId=target, flatten=True)["sessionId"]
        browser.call("Page.navigate", url=origin)
        browser.wait_for("!!document.querySelector('#token')")
        code = subprocess.check_output([binary, "--home", home, "login-code", "--origin", origin], text=True).strip()
        browser.value("#token", code)
        browser.activate("form button")
        browser.wait_for("location.pathname === '/sessions'")
        editor = origin + "/workflows/review"

        def open_graph():
            browser.call("Page.navigate", url=editor)
            browser.wait_for("document.querySelector('#graph-controls')?.hidden === false")

        open_graph()
        resources = browser.evaluate("performance.getEntriesByType('resource').map(e=>e.name)")
        assert resources and all(url.startswith(origin + "/") for url in resources), resources
        assets = [url for url in resources if "/assets/" in url]
        for url in assets:
            with opener.open(url, timeout=5) as asset:
                assert "immutable" in asset.headers["Cache-Control"]
                assert hashlib.sha256(asset.read()).hexdigest() in url
                if url.endswith(".wasm"):
                    assert asset.headers.get_content_type() == "application/wasm"
        assert sum(url.endswith(".js") for url in assets) == 2
        assert sum(url.endswith(".wasm") for url in assets) == 1
        browser.value("#graph-x", "180")
        browser.value("#graph-y", "120")
        browser.activate("#graph-move")
        browser.wait_for("document.querySelector('#graph-status').textContent === 'Position saved.'")
        layout, _ = request(route + "/layout")
        assert layout["positions"]["review"] == {"x": 180, "y": 120}
        assert request(route)[1] == etag

        browser.value("#graph-id", "checkpoint")
        browser.value("#graph-kind", "gate")
        browser.value("#graph-target", "Continue?")
        browser.activate("#graph-add")
        browser.value("#graph-from", "summary")
        browser.value("#graph-to", "checkpoint")
        browser.value("#graph-on", "always")
        browser.activate("#graph-connect")
        browser.activate("button[form=definition-form]")
        browser.wait_for(f"document.querySelector('#graph')?.dataset.revision !== {json.dumps(old['revision'])} && document.querySelector('#graph-controls')?.hidden === false")
        updated, _ = request(route)
        assert {"from": "summary", "to": "checkpoint", "on": "always"} in updated["definition"]["edges"]
        assert request(route + "/layout")[0]["positions"]["review"] == {"x": 180, "y": 120}
        browser.value("#graph-selected", "checkpoint")
        browser.activate("#graph-delete")
        browser.activate("button[form=definition-form]")
        browser.wait_for(f"document.querySelector('#graph')?.dataset.revision === {json.dumps(old['revision'])} && document.querySelector('#graph-controls')?.hidden === false")
        assert request(route)[1] == etag
        changed = dict(example, max_parallel=2)
        request(route, changed, {"If-Match": etag})
        browser.activate("#graph-move")
        browser.wait_for("document.querySelector('#graph-status').textContent.includes('changed')")
        assert request(route + "/layout")[0]["positions"]["review"] == {"x": 180, "y": 120}

        # Block the actual WASM request and check the progressively rendered form.
        browser.call("Network.enable")
        browser.call("Network.setBlockedURLs", urls=["*.wasm"])
        browser.call("Network.setCacheDisabled", cacheDisabled=True)
        browser.call("Page.navigate", url=editor)
        browser.wait_for("!!document.querySelector('#definition')")
        assert browser.evaluate("document.querySelector('#graph-controls').hidden")
        fallback = dict(example, max_parallel=3,
                        nodes=[{"id": "approval", "kind": "gate", "target": "Publish?",
                                "inputs": {"proposal": {"input_pointer": "/proposal"}}}], edges=[])
        browser.value("#definition", json.dumps(fallback))
        browser.activate("#definition-form button")
        browser.wait_for("document.querySelector('#definition') && JSON.parse(document.querySelector('#definition').defaultValue).max_parallel === 3")
        final, revision = request(route)
        assert final["definition"]["max_parallel"] == 3
        # Export through the actual web route and validate/reimport with another home.
        exported = directory / "export.json"
        cookies = browser.call("Network.getCookies", urls=[editor])["cookies"]
        cookie = "; ".join(item["name"] + "=" + item["value"] for item in cookies)
        download = urllib.request.Request(editor + "/export", headers={"Cookie": cookie})
        with opener.open(download, timeout=5) as response:
            assert response.headers["etag"] == revision
            exported.write_bytes(response.read())
        other_home = directory / "import-home"
        result = subprocess.run([binary,"--home",other_home,"workflow","import",exported],
                                check=True, capture_output=True)
        assert json.loads(result.stdout)["revision"] == final["revision"]
        def cli(*args):
            return json.loads(subprocess.check_output([binary, "--home", other_home, *args]))
        workspace = cli("workspace", "register", directory / "workspace", "--label", "Export verification")["id"]
        run = cli("workflow", "run", "review", "--revision", final["revision"], "--workspace", workspace,
                  "--inputs", '{"proposal":"verified"}')
        assert run["state"] == "awaiting_approval"
        done = cli("workflow", "gate", run["run_id"], "approval", "grant", "--ordinal", "1",
                   "--generation", run["generation"])
        assert done["state"] == "succeeded"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", type=pathlib.Path)
    parser.add_argument("--probe-chrome", action="store_true")
    parser.add_argument("--chrome", default=shutil.which("chromium") or shutil.which("google-chrome")
                        or "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="tenon-packed-") as tmp:
        if args.probe_chrome:
            browser = Browser(args.chrome, pathlib.Path(tmp) / "profile")
            try:
                browser.call("Target.createTarget", url="about:blank")
            finally:
                browser.close()
            return
        if args.binary is None:
            parser.error("the packaged binary path is required")
        exercise(args.binary.resolve(), args.chrome, pathlib.Path(tmp))
    print("Packed graph, CLI round trip, streaming chat, event replay, cancellation and offline fallback passed.")


if __name__ == "__main__":
    main()
