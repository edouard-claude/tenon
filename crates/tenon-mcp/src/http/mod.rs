//! Operator-authenticated single-endpoint MCP HTTP transport.
mod peer;
mod server;
mod sse;
pub use peer::{HttpConnection, HttpPeer};
pub use server::{HostIdentity, HttpConfig, HttpCredentials, hosted_router, http_router};

const SESSION: &str = "mcp-session-id";
const PROTOCOL: &str = "mcp-protocol-version";
const ACCEPT: &str = "application/json, text/event-stream";
