use crate::Error;
use serde_json::{Value, json};
use std::io::{self, Write};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

pub async fn read<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> Result<Option<Value>, Error> {
    let mut frame = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Err(Error::Frame)
            };
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let count = newline.unwrap_or(available.len());
        if count > limit - frame.len() {
            return Err(Error::Limit);
        }
        frame.extend_from_slice(&available[..count]);
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            return tenon_protocol::json::parse_strict(&frame)
                .map(Some)
                .map_err(|_| Error::Frame);
        }
    }
}

struct Bounded {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit - self.bytes.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn encode(msg: &Value, limit: usize) -> Result<Vec<u8>, Error> {
    let mut buffer = Bounded {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut buffer, msg).map_err(|_| Error::Limit)?;
    Ok(buffer.bytes)
}

pub async fn send_bytes<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut bytes: Vec<u8>,
) -> Result<(), Error> {
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn write<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &Value,
    limit: usize,
) -> Result<(), Error> {
    send_bytes(writer, encode(msg, limit)?).await
}

pub fn fault(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
