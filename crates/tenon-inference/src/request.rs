use crate::{Failure, FailureClass, Message, Request, Tool};
use serde::{Serialize, Serializer, ser::SerializeSeq};
use std::io::{self, Write};

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct Wire<'a> {
    model: &'a str,
    messages: &'a [Message],
    max_tokens: u32,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(
        serialize_with = "functions",
        skip_serializing_if = "<[Tool]>::is_empty"
    )]
    tools: &'a [Tool],
}

fn functions<S: Serializer>(tools: &[Tool], serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Descriptor<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        function: &'a Tool,
    }
    let mut seq = serializer.serialize_seq(Some(tools.len()))?;
    for tool in tools {
        seq.serialize_element(&Descriptor {
            kind: "function",
            function: tool,
        })?;
    }
    seq.end()
}

struct LimitedBytes {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for LimitedBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn encode(model: &str, request: &Request, limit: usize) -> Result<Vec<u8>, Failure> {
    let body = Wire {
        model,
        messages: &request.messages,
        max_tokens: request.max_output_tokens,
        stream: true,
        stream_options: StreamOptions {
            include_usage: true,
        },
        tools: &request.tools,
    };
    let mut dst = LimitedBytes {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut dst, &body).map_err(|_| {
        Failure::new(
            FailureClass::InvalidRequest,
            "invalid or oversized inference request",
        )
    })?;
    Ok(dst.bytes)
}
