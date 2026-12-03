# Echo component

The tool returns its JSON input and requests no host capabilities. Build from
the repository root with the pinned Rust toolchain and the wasm-tools component
encoder, then compare the SHA-256 to the manifest.

```sh
CARGO_TARGET_DIR=target cargo build --manifest-path examples/plugins/echo/Cargo.toml --target wasm32-unknown-unknown --release --locked
wasm-tools component new target/wasm32-unknown-unknown/release/tenon_echo.wasm -o examples/plugins/echo/component.wasm
```
