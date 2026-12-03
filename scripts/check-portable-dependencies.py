"""Check the production Cargo graph of the pure kernel and browser protocol."""
import json
import subprocess

# These crates implement data models, wire formats, errors and their derive macros.
# Review new transitive dependencies here before they enter either portable layer.
wire = {
    "tenon-core", "tenon-protocol", "itoa", "memchr", "proc-macro2", "quote",
    "ryu-js", "serde", "serde_core", "serde_derive", "serde_json", "syn",
    "unicode-ident", "zmij",
}
kernel = wire | {"tenon-kernel", "thiserror", "thiserror-impl"}
checks = [
    ("tenon-kernel", None, kernel),
    ("tenon-protocol", "wasm32-unknown-unknown", wire),
]

for package, target, allowed in checks:
    command = ["cargo", "tree", "--locked", "-p", package, "--edges", "normal",
               "--prefix", "none", "--format", "{p}"]
    if target:
        command.extend(["--target", target])
    graph = subprocess.check_output(command, text=True)
    packages = {line.split()[0] for line in graph.splitlines() if line.strip()}
    unexpected = sorted(packages - allowed)
    print(json.dumps({"test": "T01", "check": "dependency_graph", "package": package,
                      "target": target or "host", "dependencies": sorted(packages),
                      "unexpected": unexpected}), flush=True)
    if unexpected:
        raise SystemExit(f"Review the new dependencies of {package}: {', '.join(unexpected)}")
