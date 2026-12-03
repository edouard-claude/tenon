use crate::Error;
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin},
    sync::mpsc,
    task::JoinHandle,
};

pub(crate) const FRAME: usize = 256 * 1024;
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FRAMES: usize = 4096;
pub(crate) struct Wire {
    child: Child,
    input: ChildStdin,
    pub events: mpsc::Receiver<Result<Value, Error>>,
    readers: [JoinHandle<()>; 2],
}
impl Wire {
    pub fn new(mut child: Child) -> Result<Self, Error> {
        let input = child.stdin.take().ok_or(Error::Transport)?;
        let stdout = child.stdout.take().ok_or(Error::Transport)?;
        let stderr = child.stderr.take().ok_or(Error::Transport)?;
        let (tx, events) = mpsc::channel(4);
        let faults = tx.clone();
        let output = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut total = 0;
            for _ in 0..MAX_FRAMES {
                let mut line = Vec::new();
                match (&mut reader)
                    .take(FRAME as u64 + 1)
                    .read_until(b'\n', &mut line)
                    .await
                {
                    Ok(n) if n > 0 && n <= FRAME && line.pop() == Some(b'\n') => {
                        total += n as u64;
                        if total > MAX_BYTES {
                            break;
                        }
                        if let Ok(msg) = tenon_protocol::json::parse_strict(&line) {
                            if tx.send(Ok(msg)).await.is_err() {
                                return;
                            }
                            continue;
                        }
                    }
                    _ => {}
                }
                let _ = tx.send(Err(Error::Transport)).await;
                return;
            }
            let _ = tx.send(Err(Error::Limit)).await;
        });
        // Discard all diagnostic bytes. No upstream strings enter logs or errors.
        let diagnostics = tokio::spawn(async move {
            let count =
                tokio::io::copy(&mut stderr.take(MAX_BYTES + 1), &mut tokio::io::sink()).await;
            if !matches!(count, Ok(n) if n<=MAX_BYTES) {
                let _ = faults.send(Err(Error::Limit)).await;
            }
        });
        Ok(Self {
            child,
            input,
            events,
            readers: [output, diagnostics],
        })
    }
    pub async fn send(&mut self, msg: Value) -> Result<(), Error> {
        let mut data = serde_json::to_vec(&msg).map_err(|_| Error::Transport)?;
        if data.len() >= FRAME {
            return Err(Error::Limit);
        }
        data.push(b'\n');
        self.input
            .write_all(&data)
            .await
            .map_err(|_| Error::Transport)?;
        self.input.flush().await.map_err(|_| Error::Transport)
    }
    pub async fn stop(&mut self) {
        for reader in &self.readers {
            reader.abort()
        }
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.child.wait()).await;
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        for reader in &self.readers {
            reader.abort();
        }
        // The Tokio child also has kill_on_drop set by Launch.
    }
}
