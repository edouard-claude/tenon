#!/usr/bin/env python3
# /// script
# requires-python = ">=3.10"
# dependencies = ["playwright==1.65.3"]
# ///
"""Exercise the packaged Tenon binary in an isolated, offline Chromium or Firefox."""
import argparse
import contextlib
import fcntl
import hashlib
import http.server
import json
import os
import pathlib
import secrets
import select
import shutil
import signal
import subprocess
import tempfile
import threading
import time
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[1]


class BrowserControls:
    def wait_for(self, condition):
        end = time.monotonic() + 10
        while time.monotonic() < end:
            if self.observe(condition):
                return
            time.sleep(.05)
        raise AssertionError((condition, self.evaluate("document.body.innerText.slice(0, 800)")))

    def observe(self, condition):
        return self.evaluate(condition)

    def activate(self, selector):
        self.evaluate(f"document.querySelector({json.dumps(selector)}).focus()")
        self.key()

    def value(self, selector, value):
        self.evaluate(f"document.querySelector({json.dumps(selector)}).value={json.dumps(value)}")


class Chromium(BrowserControls):
    """Chrome DevTools pipe, isolated from the user's existing browser and profile."""

    def __init__(self, binary, profile):
        to_browser, self.writer = os.pipe()
        self.reader, from_browser = os.pipe()
        self.stderr_path = pathlib.Path(profile).parent / "chromium.stderr"
        self.messages = b""
        self.serial = 0
        self.ready_documents = set()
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

    def receive(self, operation, deadline):
        while b"\0" not in self.messages:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([self.reader], [], [], remaining)[0]:
                raise TimeoutError(operation)
            chunk = os.read(self.reader, 65536)
            if not chunk:
                diagnostic = self.stderr_path.read_bytes()[-8192:].decode(errors="replace")
                raise RuntimeError(f"Chromium disconnected during {operation}: {diagnostic}")
            self.messages += chunk
        raw, self.messages = self.messages.split(b"\0", 1)
        message = json.loads(raw)
        if message.get("sessionId") == self.session and message.get("method") == "Page.lifecycleEvent":
            event = message["params"]
            if event["name"] == "DOMContentLoaded":
                self.ready_documents.add((event["frameId"], event["loaderId"]))
        return message

    def call(self, method, **params):
        self.serial += 1
        data = {"id": self.serial, "method": method, "params": params}
        if self.session:
            data["sessionId"] = self.session
        os.write(self.writer, json.dumps(data).encode() + b"\0")
        deadline = time.monotonic() + 10
        while True:
            message = self.receive(method, deadline)
            if message.get("id") == self.serial:
                if "error" in message:
                    raise RuntimeError(message["error"])
                return message["result"]

    def evaluate(self, expression):
        reply = self.call("Runtime.evaluate", expression=expression, returnByValue=True)
        if "exceptionDetails" in reply:
            raise RuntimeError(reply["exceptionDetails"])
        return reply["result"].get("value")

    def key(self, key="Enter", code=13):
        for phase in ("keyDown", "keyUp"):
            self.call("Input.dispatchKeyEvent", type=phase, key=key, code=key,
                      text="\r" if phase == "keyDown" else "", windowsVirtualKeyCode=code)

    def navigate(self, url):
        self.ready_documents.clear()
        navigation = self.call("Page.navigate", url=url)
        if navigation.get("errorText"):
            raise RuntimeError(f"Navigation to {url} failed: {navigation['errorText']}")
        if "loaderId" in navigation:  # Fragment-only navigation keeps the current document.
            document = (navigation["frameId"], navigation["loaderId"])
            deadline = time.monotonic() + 10
            while document not in self.ready_documents:
                self.receive(f"DOMContentLoaded for {url}", deadline)

    def start(self):
        target = self.call("Target.createTarget", url="about:blank")["targetId"]
        self.session = self.call("Target.attachToTarget", targetId=target, flatten=True)["sessionId"]
        self.call("Page.enable")
        self.call("Page.setLifecycleEventsEnabled", enabled=True)

    def language(self, preference):
        self.call("Network.enable")
        self.call("Network.setExtraHTTPHeaders", headers={"Accept-Language": preference})

    def block_wasm(self):
        self.call("Network.enable")
        self.call("Network.setBlockedURLs", urls=["*.wasm"])
        self.call("Network.setCacheDisabled", cacheDisabled=True)

    def cookies(self, url):
        return self.call("Network.getCookies", urls=[url])["cookies"]


class Firefox(BrowserControls):
    def __init__(self, origin):
        from playwright.sync_api import sync_playwright

        self.runtime = sync_playwright().start()
        try:
            self.browser = self.runtime.firefox.launch(headless=True)
        except BaseException:
            self.runtime.stop()
            raise
        self.origin = origin
        self.without_wasm = False

    def start(self):
        self.context = self.browser.new_context(service_workers="block")
        def local_only(route):
            url = route.request.url
            if url.startswith(self.origin + "/") and not (self.without_wasm and url.endswith(".wasm")):
                route.continue_()
            else:
                route.abort()
        self.context.route("**/*", local_only)
        self.page = self.context.new_page()

    def close(self):
        try:
            self.browser.close()
        finally:
            self.runtime.stop()

    def evaluate(self, expression):
        return self.page.evaluate(expression)

    def observe(self, condition):
        from playwright.sync_api import Error

        try:
            return self.evaluate(condition)
        except Error as error:
            # A navigation replaced the document during this poll. Ask the next one.
            if "Execution context was destroyed" not in str(error):
                raise
            return False

    def navigate(self, url):
        self.page.goto(url, wait_until="domcontentloaded")

    def key(self, key="Enter"):
        self.page.keyboard.press(key)

    def language(self, preference):
        self.context.set_extra_http_headers({"Accept-Language": preference})

    def block_wasm(self):
        self.without_wasm = True

    def cookies(self, url):
        return self.context.cookies([url])


class InferenceFixture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers["content-length"]))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def chunk(text, reason=None):
            part = {"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": reason}]}
            self.wfile.write(f"data: {json.dumps(part)}\n\n".encode())
            self.wfile.flush()

        try:
            chunk("<partial>")
            self.server.finalize.wait(30)
            chunk(" saved <output>", "stop")
            self.wfile.write(b'data: {"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}}\n\ndata: [DONE]\n\n')
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass


def setup_chat(binary, home, directory, cleanup):
    provider = http.server.ThreadingHTTPServer(("127.0.0.1", 0), InferenceFixture)
    provider.finalize = threading.Event()
    threading.Thread(target=provider.serve_forever, daemon=True).start()
    cleanup.callback(provider.server_close)
    cleanup.callback(provider.shutdown)
    cleanup.callback(provider.finalize.set)
    config = directory / "tenon.toml"
    config.write_text(f"""version=1
[models.fixture]
kind="mlx"
model="fixture"
endpoint="http://127.0.0.1:{provider.server_port}/v1"
[models.review]
kind="mlx"
model="review-fixture"
endpoint="http://127.0.0.1:{provider.server_port}/v1"
[agents.z-review]
model="review"
instructions="Review locally."
[agents.z-review.limits]
max_turns=1
max_tokens=4096
wall_seconds=45
[agents.writer]
model="fixture"
instructions="Respond."
[agents.writer.limits]
max_turns=1
max_tokens=4096
wall_seconds=45
""")
    project = directory / "workspace"
    project.mkdir()
    def cli(*args):
        return json.loads(subprocess.check_output([binary, "--home", home, *args]))
    workspace = cli("workspace", "register", project, "--label", "Browser test")["id"]
    return config, provider, workspace


def frame(stream):
    fields = {}
    for raw in stream:
        line = raw.decode().rstrip("\r\n")
        if not line:
            if fields:
                return fields
            continue
        name, _, value = line.partition(":")
        if name:
            fields[name] = value.lstrip()
    return fields


def exercise_schedule(browser, origin, workspace, revision):
    browser.navigate(origin + "/schedules/-/new")
    browser.wait_for("!!document.querySelector('#schedule-definition')")
    definition = {
        "workflow_revision": revision, "workspace_id": workspace,
        "trigger": {"at": "2099-01-01T12:00:00Z"}, "inputs": {"proposal": "review"},
        "misfire": "latest", "lookback_seconds": 60, "enabled": False,
    }
    browser.value("#schedule-definition", json.dumps(definition))
    browser.activate("button[value=save]")
    browser.wait_for("!!document.querySelector('button[value=enable]')")
    detail = browser.evaluate("location.pathname")
    assert detail.startswith("/schedules/sch_")
    prior = browser.evaluate("document.querySelector('input[name=revision]').value")
    browser.activate("button[value=enable]")
    browser.wait_for("!!document.querySelector('button[value=disable]')")
    assert browser.evaluate("JSON.parse(document.querySelector('#schedule-definition').value).enabled")
    browser.value("input[name=revision]", prior)
    browser.activate("button[value=disable]")
    browser.wait_for("document.body.textContent.includes('stale_revision')")
    browser.navigate(origin + detail)
    browser.wait_for("!!document.querySelector('button[value=disable]')")
    browser.activate("button[value=disable]")
    browser.wait_for("!!document.querySelector('button[value=enable]')")
    browser.navigate(origin + "/schedules")
    browser.wait_for(f"!!document.querySelector('a[href={json.dumps(detail)}]')")


def translated_graph(browser, editor):
    # Both representations use the same browser, login cookie and immutable workflow.
    for preference, lang, ready, refreshed, search, empty, gate in [
        ("de-DE", "en", "Select a node to inspect or move it.", "Graph updated from the definition JSON.",
         "Search commands and sessions", "No results", "Approval gate"),
        ("fr-CA, en;q=0.7", "fr", "Sélectionnez un nœud pour l’inspecter ou le déplacer.", "Graphe actualisé à partir de la définition JSON.",
         "Rechercher une commande ou une session", "Aucun résultat", "Approbation"),
    ]:
        browser.language(preference)
        browser.navigate(editor)
        browser.wait_for(f"document.documentElement.lang === '{lang}' && document.querySelector('#graph-status')?.textContent === {json.dumps(ready)}")
        browser.activate("#graph-refresh")
        browser.wait_for(f"document.querySelector('#graph-status').textContent === {json.dumps(refreshed)}")
        browser.evaluate("document.dispatchEvent(new KeyboardEvent('keydown',{key:'k',metaKey:true,bubbles:true,cancelable:true}))")
        browser.wait_for("document.querySelector('#atelier-dialog')?.open")
        assert browser.evaluate("document.querySelector('#atelier-command-filter').getAttribute('aria-label')") == search
        browser.evaluate("document.activeElement.value = 'unmatched-command-304398'; document.activeElement.dispatchEvent(new Event('input',{bubbles:true}))")
        assert browser.evaluate("document.querySelector('#atelier-commands [role=status]').textContent") == empty
        browser.activate("#atelier-dialog [data-atelier-close]")
        browser.wait_for("!document.querySelector('#atelier-dialog').open")
        # The dialog restores focus from its queued close event. Let that task run
        # before another control takes the focus.
        browser.evaluate("window.tenonSettled = false; setTimeout(() => { window.tenonSettled = true; }, 0)")
        browser.wait_for("window.tenonSettled === true")
        browser.value("#graph-id", "translated_gate")
        browser.value("#graph-kind", "gate")
        browser.value("#graph-target", "Keep original user content")
        browser.activate("#graph-add")
        browser.wait_for(f"document.querySelector('g[data-node=translated_gate] .kind')?.textContent === {json.dumps(gate)}")
        assert browser.evaluate("JSON.parse(document.querySelector('#definition').value).nodes.find(n=>n.id==='translated_gate').target") == "Keep original user content"
    browser.language("en-US, fr;q=0.5")


def atelier_keyboard(browser, origin, session, workspace):
    browser.wait_for("!!document.querySelector('[data-atelier-ready]')")
    browser.evaluate("document.querySelector('#input').focus()")
    browser.evaluate("document.activeElement.dispatchEvent(new KeyboardEvent('keydown', {key:'k',ctrlKey:true,bubbles:true,cancelable:true}))")
    browser.wait_for("document.activeElement?.id === 'atelier-command-filter'")
    browser.evaluate("document.activeElement.value = 'no-match-command-298832'; document.activeElement.dispatchEvent(new Event('input',{bubbles:true}))")
    assert browser.evaluate("document.querySelectorAll('#atelier-command-list li:not([hidden])').length === 0")
    browser.evaluate("document.activeElement.value = ''; document.activeElement.dispatchEvent(new Event('input',{bubbles:true}))")
    browser.evaluate("document.activeElement.dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowDown',bubbles:true,cancelable:true}))")
    browser.wait_for("!!document.activeElement.closest('#atelier-command-list a')")
    browser.evaluate("document.activeElement.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}))")
    browser.wait_for("!document.querySelector('#atelier-dialog').open && document.activeElement?.id === 'input'")

    for section in ("navigation", "execution"):
        trigger = f"[data-atelier-open={section}]"
        panel = f"[data-atelier-panel={section}]"
        browser.evaluate(f"document.querySelector('{trigger}').click()")
        browser.wait_for(f"!!document.querySelector('#atelier-dialog[open] {panel}')")
        browser.activate('#atelier-dialog [data-atelier-close]')
        browser.wait_for(f"!document.querySelector('#atelier-dialog').open && !!document.querySelector('[data-atelier] {panel}')")

    browser.evaluate("document.querySelector('#input').value='draft from this session'; document.querySelector('#input').dispatchEvent(new Event('input',{bubbles:true}))")
    browser.navigate(origin + "/sessions/-/new")
    browser.wait_for("!!document.querySelector('#workspace')")
    browser.value("#workspace", workspace)
    browser.activate("main button")
    browser.wait_for("document.querySelector('[data-atelier-ready]') && !!document.querySelector('#composer')")
    assert browser.evaluate("location.pathname") != session
    assert browser.evaluate("document.querySelector('#input').value") == ""
    browser.evaluate("document.querySelector('#input').value='other session draft'; document.querySelector('#input').dispatchEvent(new Event('input',{bubbles:true}))")
    browser.navigate(origin + session)
    browser.wait_for("document.querySelector('[data-atelier-ready]') && document.querySelector('#input').value === 'draft from this session'")
    for flags in ("shiftKey:true", "isComposing:true", "keyCode:229"):
        unhandled = browser.evaluate(f"document.querySelector('#input').dispatchEvent(new KeyboardEvent('keydown',{{key:'Enter',bubbles:true,cancelable:true,{flags}}}))")
        assert unhandled, f"composer intercepted modified/IME Enter ({flags})"
    assert browser.evaluate("location.pathname") == session


def chat_browser(browser, origin, provider, workspace, request, open_events):
    browser.navigate(origin + "/profiles/agents/z-review/edit")
    browser.wait_for("!!document.querySelector('#instructions')")
    browser.value("#instructions", "Vérifier les modifications.")
    browser.activate("#profile-fields button")
    browser.wait_for("location.pathname === '/agents/z-review'")
    agent = request("/v1/agents/z-review")[0]["definition"]
    assert agent["instructions"] == "Vérifier les modifications." and agent["model"] == "review"
    browser.navigate(origin + "/profiles/models/review/edit")
    browser.wait_for("!!document.querySelector('#profile-model')")
    browser.value("#profile-model","review-fixture-edited")
    browser.activate("#profile-fields button")
    browser.wait_for("location.pathname === '/models/review'")
    model = request("/v1/models/review")[0]["definition"]
    assert model["model"] == "review-fixture-edited" and model["kind"] == "mlx"
    browser.navigate(origin + "/sessions/-/new")
    browser.wait_for("!!document.querySelector('#workspace')")
    browser.wait_for("!!document.querySelector('[data-atelier-ready]')")
    browser.value("#session-model", "review")
    browser.evaluate("document.querySelector('#session-model').dispatchEvent(new Event('change'))")
    assert browser.evaluate("document.querySelector('#session-profile').value") == "z-review"
    browser.value("#session-profile", "writer")
    browser.evaluate("document.querySelector('#session-profile').dispatchEvent(new Event('change'))")
    assert browser.evaluate("document.querySelector('#session-model').value") == "fixture"
    browser.value("#workspace", workspace)
    browser.activate("main button")
    browser.wait_for("!!document.querySelector('#composer')")
    session = browser.evaluate("location.pathname")
    atelier_keyboard(browser, origin, session, workspace)
    assert browser.evaluate("document.querySelector('#composer').dataset.atelierSession") == session.split("/")[-1]
    assert browser.evaluate("document.querySelector('#execution').getAttribute('aria-label')") == "Exécution"
    browser.value("#input", "Read <user> input")
    browser.activate("#input")
    browser.wait_for("document.querySelector('#live-answer')?.textContent === '<partial>'")
    browser.wait_for("document.querySelector('#composer[data-atelier-sent]') && document.querySelector('#input').value === ''")
    run = browser.evaluate("document.querySelector('#live-run').dataset.run")
    cursor = request("/v1/runs/" + run)[0]["last_seq"]
    with open_events(run, cursor) as stream:
        partial = frame(stream)
        assert partial["event"] == "message.preview" and "id" not in partial, partial
        preview_id = json.loads(partial["data"])["message_id"]
    assert not browser.evaluate("!!document.querySelector('#live-answer partial')")
    # Switching views detaches the subscriber; the worker keeps its fenced run.
    browser.navigate(origin + "/runs/" + run)
    browser.wait_for("document.querySelector('#live-status')?.textContent.includes('Réponse en cours')")
    assert request("/v1/runs/" + run)[0]["state"] == "running"
    browser.language("en-GB, fr;q=0.5")
    browser.navigate(origin + session + "?run=" + run)
    browser.wait_for("document.documentElement.lang === 'en' && document.querySelector('#live-status')?.textContent.includes('Response in progress')")
    assert browser.evaluate("document.querySelector('#live-user').textContent") == "Read <user> input"
    browser.language("fr-FR")
    browser.navigate(origin + session + "?run=" + run)
    browser.wait_for("document.querySelector('#live-answer')?.textContent === '<partial>'")
    provider.finalize.set()
    browser.wait_for("document.querySelector('#live-answer')?.textContent === '<partial> saved <output>' && document.querySelector('#live-state').dataset.state === 'succeeded'")
    assert browser.evaluate("document.querySelector('#live-user').textContent") == "Read <user> input"
    assert not browser.evaluate("!!document.querySelector('#live-answer output')")
    browser.wait_for("document.querySelector('#execution-state')?.dataset.state === 'succeeded'")
    assert browser.evaluate("document.querySelector('#live-timeline').children.length") > 0
    assert browser.evaluate("document.querySelector('#execution .journal a').getAttribute('href')") == "/runs/" + run + "#journal"
    with open_events(run, cursor) as stream:
        replay = []
        while packet := frame(stream):
            replay.append(packet)
    assert [int(packet["id"]) for packet in replay] == list(range(int(cursor)+1, int(replay[-1]["id"])+1))
    assert any(json.loads(packet["data"])["data"].get("message_id") == preview_id
               for packet in replay if packet["event"] == "message.finalized")
    assert json.loads(replay[-1]["data"])["data"]["to"] == "succeeded"
    # Reopen the finalized inspector, then exercise an explicit cancellation on a fresh run.
    browser.navigate(origin + "/runs/" + run)
    browser.wait_for("document.querySelector('#summary-state')?.dataset.state==='succeeded'")
    assert not browser.evaluate("!!document.querySelector('#cancel-form')")
    provider.finalize.clear()
    browser.navigate(origin + session)
    browser.wait_for("!!document.querySelector('#input')")
    browser.value("#input", "Cancel this turn")
    browser.activate("#composer button")
    browser.wait_for("document.querySelector('#live-answer')?.textContent === '<partial>'")
    cancelled = browser.evaluate("document.querySelector('#live-run').dataset.run")
    browser.activate("#cancel-form button")
    browser.wait_for("location.pathname.startsWith('/runs/') && ['cancelling','blocked_unknown','cancelled'].includes(document.querySelector('#summary-state')?.dataset.state)")
    assert request("/v1/runs/" + cancelled)[0]["state"] in ("cancelling", "blocked_unknown", "cancelled")
    provider.finalize.set()



def exercise(binary, browser_factory, directory):
    token = secrets.token_urlsafe(32)
    home = directory / "home"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with contextlib.ExitStack() as cleanup:
        config, provider, workspace = setup_chat(binary, home, directory, cleanup)
        server = subprocess.Popen([binary, "--home", home, "--config", config, "serve", "--bind", "127.0.0.1:0"],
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
                return json.load(response), response.headers.get("etag")

        route = "/v1/workflows/review"
        example = json.loads((ROOT / "specification/examples/workflow.json").read_text())
        old, etag = request(route, example, {"If-None-Match": "*"})
        browser = browser_factory(origin, directory / "profile")
        cleanup.callback(browser.close)
        browser.start()
        browser.language("en-US")
        browser.navigate(origin)
        browser.wait_for("!!document.querySelector('#token')")
        code = subprocess.check_output([binary, "--home", home, "login-code", "--origin", origin], text=True).strip()
        browser.value("#token", code)
        browser.activate("form button")
        browser.wait_for("location.pathname === '/sessions'")
        exercise_schedule(browser, origin, workspace, old["revision"])
        editor = origin + "/workflows/review"

        def open_graph():
            browser.navigate(editor)
            browser.wait_for("document.querySelector('#graph-controls')?.hidden === false")

        translated_graph(browser, editor)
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

        def open_events(run, cursor):
            # The reconnect header supersedes the initial query cursor.
            req = urllib.request.Request(origin + "/v1/runs/" + run + "/events?after=0",
                                         headers={"Last-Event-ID": cursor, "Authorization": "Bearer " + token})
            return opener.open(req, timeout=5)
        browser.language("fr-FR, en;q=0.8")
        chat_browser(browser, origin, provider, workspace, request, open_events)

        # Block the actual WASM request and check the progressively rendered form.
        browser.block_wasm()
        browser.navigate(editor)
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
        cookies = browser.cookies(editor)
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
    parser.add_argument("--firefox", action="store_true", help="use the Firefox revision bundled with pinned Playwright")
    parser.add_argument("--probe-chrome", action="store_true")
    parser.add_argument("--chrome", default=shutil.which("chromium") or shutil.which("google-chrome")
                        or "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="tenon-packed-") as tmp:
        if args.probe_chrome:
            browser = Chromium(args.chrome, pathlib.Path(tmp) / "profile")
            try:
                browser.call("Target.createTarget", url="about:blank")
            finally:
                browser.close()
            return
        if args.binary is None:
            parser.error("the packaged binary path is required")
        def browser_factory(origin, profile):
            return Firefox(origin) if args.firefox else Chromium(args.chrome, profile)
        exercise(args.binary.resolve(), browser_factory, pathlib.Path(tmp))
    print("Packed graph, CLI round trip, streaming chat, event replay, cancellation and offline fallback passed.")


if __name__ == "__main__":
    main()
