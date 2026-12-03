# Echo component

The tool returns its JSON input and requests no host capabilities. Build from
the repository root with the pinned Rust toolchain and the wasm-tools component
encoder, then compare the SHA-256 to the manifest.

```sh
CARGO_TARGET_DIR=target cargo build --manifest-path examples/plugins/echo/Cargo.toml --target wasm32-unknown-unknown --release --locked
wasm-tools component new target/wasm32-unknown-unknown/release/tenon_echo.wasm -o examples/plugins/echo/component.wasm
```

## Local tool execution

Register a workspace and install the packaged component. Use the workspace ID and manifest revision returned by these commands.

```sh
tenon workspace register /absolute/path/to/workspace --label demo
tenon plugin install examples/plugins/echo
tenon plugin enable echo --revision "$revision"
tenon plugin prepare echo --revision "$revision" --workspace "$workspace" --operation echo --input-json '{"text":"hello"}'
```

Inspect the effect, input, expiry and limits. Supply the exact seal from the proposal to authorize one dispatch as the local owner.

```sh
tenon plugin grant "$seal"
tenon plugin dispatch "$seal"
tenon plugin status "$seal"
```

Use `plugin deny` before a grant or `plugin revoke` after granting and before dispatch. Disabling or replacing a plugin invalidates prior grants, including after reactivation. Restoring a backup closes outstanding tool grants. A lost terminal receipt leaves the run quarantined. Inspect it with `plugin status`. Repeated dispatch commands cannot execute a claimed tool again.

This profile executes WIT tools with an empty capability set. It supplies no host services, filesystem handles, credentials or sockets. It checks both JSON schemas and treats output as untrusted data. The manifest sets guest fuel, linear memory, output and wall-time limits under operator ceilings. Those limits cover guest execution. Wasmtime compilation and host schema validation run locally before dispatch. The single-owner CLI holds the home lock through execution. Revocation applies before claim, and an executing guest quiesces under its configured deadline. This CLI offers no separate in-flight interrupt channel.
