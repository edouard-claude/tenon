# /// script
# requires-python = ">=3.11"
# dependencies = ["mcp==1.27.0"]
# ///

"""Exercise the published Tenon executable with the official Python MCP SDK (tested with 1.27.0)."""
import argparse
import asyncio
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import time

import httpx
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.client.streamable_http import streamable_http_client


async def exercise(read, write, session_id):
    async with ClientSession(read, write) as peer:
        handshake = await peer.initialize()
        assert handshake.protocolVersion == "2025-11-25"
        tools = (await peer.list_tools()).tools
        assert {t.name for t in tools} == {"tenon.run.start", "tenon.run.status", "tenon.run.cancel"}
        def key():
            return secrets.token_hex(16)
        # An earlier turn holds this session's execution order while we check
        # the wire receipt and cancel the following turn before dispatch.
        earlier = await peer.call_tool("tenon.run.start", {
            "session_id":session_id, "agent":"deferred", "input":"hold", "idempotency_key":key()
        })
        assert not earlier.isError and earlier.structuredContent["state"] == "queued", earlier
        run = await peer.call_tool("tenon.run.start", {
            "session_id":session_id, "agent":"deferred", "input":"fixture", "idempotency_key":key()
        })
        assert not run.isError and run.structuredContent["state"] == "queued", run
        rid = run.structuredContent["id"]
        view = await peer.call_tool("tenon.run.status", {"run_id":rid})
        assert view.structuredContent == run.structuredContent, view
        result = await peer.call_tool("tenon.run.cancel", {
            "run_id":rid, "expected_seq":view.structuredContent["last_seq"], "idempotency_key":key()
        })
        assert result.structuredContent["state"] == "cancelled", result

def discover_sdk_peers(cli, base, workspace, dispatch):
    fixture = base / "peer.py"
    fixture.write_text("""import os, sys, time, socket, uvicorn
from pathlib import Path
from mcp.server.fastmcp import FastMCP
mcp = FastMCP("fixture")
@mcp.tool()
def echo(text: str) -> str:
    with Path(__file__).with_suffix(".calls").open("a") as log:
        print(text, file=log, flush=True)
    if text == "hold":
        time.sleep(2)
    if text == "drop":
        os._exit(17)
    if text == "error":
        raise ValueError("fixture tool failure")
    return text
if len(sys.argv) == 1:
    mcp.run(transport="stdio")
else:
    sock = socket.socket()
    sock.bind(("127.0.0.1",0))
    sock.listen(8)
    print(sock.getsockname()[1],flush=True)
    uvicorn.Server(uvicorn.Config(mcp.streamable_http_app(),log_level="error")).run(sockets=[sock])
""")
    def check(name, definition):
        path = base / (name + ".json")
        path.write_text(json.dumps(definition))
        reg = cli("mcp","connections","register",name,str(path))
        ref = cli("mcp","connections","discover",name)
        tools = cli("mcp","connections","tools",name)["tools"]
        assert len(tools) == 1 and tools[0]["descriptor"]["name"] == "echo", tools
        assert len(tools[0]["revision"]) == 64
        assert ref["epoch"] == reg["epoch"] and len(ref["catalog_ref"]) == 64
        calls = fixture.with_suffix(".calls")
        before = calls.read_text().splitlines() if calls.exists() else []
        def prepare(text):
            arguments = base / "input.json"
            arguments.write_text(json.dumps({"text":text}))
            return cli("mcp","tool","prepare","--workspace",workspace,"--connection",name,"--tool","echo","--input",str(arguments))["seal"]
        def denied(seal, code=3):
            try:
                cli("mcp","tool","dispatch",seal)
            except subprocess.CalledProcessError as exc:
                assert exc.returncode == code, exc
            else:
                raise AssertionError("Tool unexpectedly succeeded")
        seal = prepare("ok")
        denied(seal)
        cli("mcp","tool","grant",seal)
        result = cli("mcp","tool","dispatch",seal)
        assert result["output"]["content"][0]["text"] == "ok", result
        saved = cli("mcp","tool","status",seal)
        assert saved["receipt"] == result["receipt"] and saved["receipt"]["disposition"] == "succeeded"
        assert saved["transition"]["receipt_ref"] == result["receipt_ref"] and len(saved["receipt"]["output_ref"]) == 64
        denied(seal)
        seal = prepare("error")
        cli("mcp","tool","grant",seal)
        denied(seal,4)
        assert cli("mcp","tool","status",seal)["receipt"]["disposition"] == "failed"
        expected = before + ["ok","error"]
        if name == "stdio":
            seal = prepare("drop")
            cli("mcp","tool","grant",seal)
            denied(seal,5)
            denied(seal,5)
            assert cli("mcp","tool","status",seal)["receipt"]["disposition"] == "unknown"
            expected.append("drop")
            seal = prepare("hold")
            cli("mcp","tool","grant",seal)
            worker = dispatch(seal)
            try:
                deadline = time.monotonic() + 8
                while calls.read_text().splitlines()[-1] != "hold":
                    assert time.monotonic() < deadline
                    time.sleep(0.02)
            finally:
                worker.kill()
                worker.wait(timeout=5)
            assert cli("mcp","tool","status",seal)["receipt"]["disposition"] == "unknown"
            denied(seal,5)
            expected.append("hold")
            seal = prepare("stale")
            cli("mcp","tool","grant",seal)
            original = fixture.read_text()
            fixture.write_text(original.replace("def echo(text: str)", 'def echo(text: str, extra: str="optional")'))
            try:
                denied(seal)
                assert cli("mcp","tool","status",seal)["receipt"]["disposition"] == "unsent"
            finally:
                fixture.write_text(original)
            reg = cli("mcp","connections","discover",name)
            assert reg["epoch"] != ref["epoch"]
        seal = prepare("revoked")
        cli("mcp","tool","grant",seal)
        assert not cli("mcp","connections","revoke",name,"--expected-epoch",reg["epoch"])["enabled"]
        denied(seal)
        assert cli("mcp","tool","status",seal)["receipt"]["disposition"] == "unsent"
        assert calls.read_text().splitlines() == expected

    check("stdio", {"transport":"stdio", "command":sys.executable, "args":[str(fixture)]})
    with subprocess.Popen([sys.executable,str(fixture),"http"],stdout=subprocess.PIPE,text=True) as upstream:
        try:
            port = int(upstream.stdout.readline())
            check("http", {"transport":"streamable_http","url":f"http://127.0.0.1:{port}/mcp"})
        finally:
            upstream.terminate()
            upstream.wait(timeout=8)

async def verify_scopes(cli, http, origin, endpoint, owner, ws):
    viewer = cli("token","issue","--workspace",ws,"--role","viewer","--origin",origin)
    other = cli("token","issue","--workspace",ws,"--role","viewer","--origin",origin)
    headers = {"Accept":"application/json, text/event-stream","Authorization":"Bearer "+viewer["token"]}
    def frame(method, params, n=None):
        msg = {"jsonrpc":"2.0","method":method,"params":params}
        if n is not None:
            msg["id"] = n
        return msg
    init = await http.post(endpoint,headers=headers,json=frame("initialize",{
        "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"scope-check","version":"1"}},1))
    init.raise_for_status()
    headers.update({"mcp-session-id":init.headers["mcp-session-id"],"mcp-protocol-version":"2025-11-25"})
    assert (await http.post(endpoint,headers=headers,json=frame("notifications/initialized",{}))).status_code == 202
    request = frame("tools/list",{},2)
    catalog = (await http.post(endpoint,headers=headers,json=request)).json()
    assert [x["name"] for x in catalog["result"]["tools"]] == ["tenon.run.status"], catalog
    for different in (other["token"],owner):
        swap = dict(headers,Authorization="Bearer "+different)
        assert (await http.post(endpoint,headers=swap,json=request)).status_code == 404
    cli("token","revoke",viewer["id"])
    assert (await http.post(endpoint,headers=headers,json=request)).status_code == 401


async def main(binary):
    with tempfile.TemporaryDirectory() as tmp, socket.socket() as provider:
        provider.bind(("127.0.0.1",0))
        provider.listen(8)
        base = Path(tmp)
        home = base / "home"
        config = base / "profile.toml"
        config.write_text(f"""version=1
[models.opaque]
kind="mlx"
model="fixture"
endpoint="http://127.0.0.1:{provider.getsockname()[1]}/v1"
[agents.deferred]
model="opaque"
instructions="Fixture."
[agents.deferred.limits]
max_turns=1
max_tokens=2048
wall_seconds=90""")
        root = base / "workspace"
        root.mkdir()
        args = ["--home", str(home), "--config", str(config)]
        def cli(*command):
            return json.loads(subprocess.check_output([binary,*args,*command], timeout=8))
        ws = cli("workspace","register",str(root),"--label","test")
        sid = cli("sessions","create","--workspace",ws["id"])["id"]
        stdio = StdioServerParameters(command=binary,args=[*args,"mcp","serve","--tools","start,status,cancel"])
        async with stdio_client(stdio) as (read,write):
            await exercise(read,write,sid)
        token = secrets.token_hex(32)
        with subprocess.Popen([binary,*args,"serve","--bind","127.0.0.1:0","--mcp-tools","start,status,cancel"],
                              env={**os.environ,"TENON_API_TOKEN":token},stderr=subprocess.PIPE,text=True) as server:
            try:
                line = server.stderr.readline()
                assert line.startswith("Listening on "), line
                origin = line.split()[-1]
                endpoint = origin+"/v1/mcp"
                async with httpx.AsyncClient(headers={"Authorization":"Bearer "+token},timeout=8,trust_env=False) as http:
                    async with streamable_http_client(endpoint,http_client=http) as (read,write,_):
                        await exercise(read,write,sid)
                    await verify_scopes(cli,http,origin,endpoint,token,ws["id"])
                    assert (await http.post(endpoint,headers={"Origin":"https://foreign.invalid"},json={})).status_code == 403
            finally:
                server.terminate()
                server.wait(timeout=10)
        def dispatch(seal):
            return subprocess.Popen([binary,*args,"mcp","tool","dispatch",seal],stdout=subprocess.DEVNULL)
        discover_sdk_peers(cli, base, ws["id"], dispatch)


if __name__ == "__main__":
    parser=argparse.ArgumentParser()
    parser.add_argument("binary",type=lambda s:str(Path(s).resolve(strict=True)))
    args=parser.parse_args()
    asyncio.run(asyncio.wait_for(main(args.binary),timeout=120))
