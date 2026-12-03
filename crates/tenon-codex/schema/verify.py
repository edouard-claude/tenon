"""Verify an explicit local Codex executable and regenerate its public bundle."""
import gzip
import hashlib
from pathlib import Path
import subprocess
import sys
import tempfile

EXPECTED_BINARY = "07d2b5b341ca6ec990d603d0ad616dfb7722c59e04bdc8bcce0de254ba089f38"
EXPECTED_SCHEMA = "b10b8bc4435e24ea060b2b3f5e6126f651f6412f5c94929d3eea742b5b9d1387"
VERSION = "codex-cli 0.173.0-alpha.4.1"


def verify(binary):
    with binary.open("rb") as stream:
        digest = hashlib.sha256()
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    if digest.hexdigest() != EXPECTED_BINARY:
        sys.exit("Unrecognized executable digest")
    bundled = gzip.decompress(Path(__file__).with_name("public.json.gz").read_bytes())
    if hashlib.sha256(bundled).hexdigest() != EXPECTED_SCHEMA:
        sys.exit("Bundled schema digest differs")
    with tempfile.TemporaryDirectory(prefix="tenon-codex-schema-") as temp:
        out = Path(temp) / "schema"
        out.mkdir()
        options = dict(cwd=temp, env={"HOME": temp, "CODEX_HOME": temp},
                       timeout=30, stdin=subprocess.DEVNULL, check=True)
        version = subprocess.run([binary, "--version"], stdout=subprocess.PIPE, **options)
        if version.stdout.decode().strip() != VERSION:
            sys.exit("Unexpected version")
        subprocess.run([binary, "app-server", "generate-json-schema", "--out", out], **options)
        if (out / "codex_app_server_protocol.schemas.json").read_bytes() != bundled:
            sys.exit("Generated public schema differs")
        for path in Path(__file__).parent.glob("*RequestApprovalParams.json"):
            if (out / path.name).read_bytes() != path.read_bytes():
                sys.exit(f"Generated approval schema differs: {path.name}")
    print(VERSION, EXPECTED_SCHEMA)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: verify.py /absolute/path/to/codex")
    verify(Path(sys.argv[1]).resolve(strict=True))
