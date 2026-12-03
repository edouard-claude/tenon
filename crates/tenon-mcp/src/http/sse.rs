use crate::Error;
use serde_json::Value;

/// Ignores comments, priming events and retry metadata. Interrupted calls remain
/// unknown; this profile never resubmits a mutation to recover a missing reply.
pub(super) struct Decoder {
    limit: usize,
    size: usize,
    line: Vec<u8>,
    data: String,
    after_cr: bool,
}
impl Decoder {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            size: 0,
            line: Vec::new(),
            data: String::new(),
            after_cr: false,
        }
    }
    pub(super) fn push(&mut self, b: u8) -> Result<Option<Value>, Error> {
        if self.after_cr && b == b'\n' {
            self.after_cr = false;
            return Ok(None);
        }
        self.after_cr = b == b'\r';
        self.size += 1;
        if self.size > self.limit {
            return Err(Error::Limit);
        }
        if !matches!(b, b'\r' | b'\n') {
            self.line.push(b);
            return Ok(None);
        }
        if self.line.is_empty() {
            self.size = 0;
            let data = std::mem::take(&mut self.data);
            if data.trim().is_empty() {
                return Ok(None);
            }
            return tenon_protocol::json::parse_strict(data.as_bytes())
                .map(Some)
                .map_err(|_| Error::Frame);
        }
        let line = std::str::from_utf8(&self.line).map_err(|_| Error::Frame)?;
        if let Some(value) = line.strip_prefix("data:") {
            self.data.push_str(value.strip_prefix(' ').unwrap_or(value));
            self.data.push('\n');
        }
        self.line.clear();
        Ok(None)
    }
}
