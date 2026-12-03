//! MCP 2025-11-25 over bounded newline-delimited UTF-8 JSON-RPC.
#![forbid(unsafe_code)]

mod client;
pub mod http;
mod server;
mod wire;

use std::time::Duration;
use thiserror::Error;

pub use client::{Connection, Peer, RemoteTool};
pub use server::{RunCommand, RunService, Server, ServiceError, Tool};
pub const VERSION: &str = "2025-11-25";

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub frame_bytes: usize,
    pub max_pages: usize,
    pub max_requests: usize,
    pub catalog_bytes: usize,
    pub max_tools: usize,
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            frame_bytes: 512 * 1024,
            max_pages: 64,
            max_requests: 65_536,
            catalog_bytes: 4 * 1024 * 1024,
            max_tools: 512,
            timeout: Duration::from_secs(20),
        }
    }
}

impl Limits {
    fn validate(self) -> Result<Self, Error> {
        if self.frame_bytes == 0
            || self.max_requests == 0
            || self.max_pages == 0
            || self.catalog_bytes == 0
            || self.max_tools == 0
            || self.timeout.is_zero()
        {
            Err(Error::InvalidConfig)
        } else {
            Ok(self)
        }
    }
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid MCP connection configuration")]
    InvalidConfig,
    #[error("MCP frame or catalog exceeds configured bounds")]
    Limit,
    #[error("invalid JSON-RPC frame")]
    Frame,
    #[error("MCP peer violated the protocol")]
    Protocol,
    #[error("MCP HTTP status {0}")]
    Http(u16),
    #[error("MCP peer disconnected")]
    Closed,
    #[error("MCP tool call cancelled before dispatch")]
    Cancelled,
    #[error("MCP request timed out")]
    Timeout,
    #[error("MCP tool outcome unknown after transport failure or cancellation")]
    OutcomeUnknown,
    #[error("MCP descriptor unavailable or revision changed")]
    StaleDescriptor,
    #[error("invalid MCP tool arguments")]
    Arguments,
    #[error("MCP peer returned JSON-RPC error {0}")]
    Peer(i64),
    #[error("MCP transport failed: {0}")]
    Io(#[from] std::io::Error),
}
