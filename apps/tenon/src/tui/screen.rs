use rustix::{
    fs::{Mode, OFlags, open},
    termios::{self, LocalModes, OptionalActions, Termios},
};
use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Write},
    os::fd::OwnedFd,
};

pub struct Terminal {
    fd: OwnedFd,
    original: Termios,
}
impl Terminal {
    pub fn enter() -> io::Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(io::Error::other(
                "tui requires a terminal; use --batch for piped commands",
            ));
        }
        let fd = open(
            termios::ttyname(io::stdin(), Vec::new())?,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NOFOLLOW,
            Mode::empty(),
        )?;
        let original = termios::tcgetattr(&fd)?;
        let mut raw = original.clone();
        raw.make_raw();
        raw.local_modes.insert(LocalModes::ISIG);
        termios::tcsetattr(&fd, OptionalActions::Now, &raw)?;
        let result = Self { fd, original };
        let mut out = io::stdout().lock();
        out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?2004h")?;
        out.flush()?;
        Ok(result)
    }
    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match rustix::io::read(&self.fd, &mut *buf) {
                Ok(n) => return Ok(n),
                Err(rustix::io::Errno::AGAIN) => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
    pub fn draw(
        &self,
        status: &str,
        lines: &VecDeque<String>,
        preview: &str,
        input: &[u8],
        scroll: usize,
    ) -> io::Result<()> {
        let size = termios::tcgetwinsize(&self.fd)?;
        let w = usize::from(size.ws_col).clamp(30, 200);
        let h = usize::from(size.ws_row).clamp(8, 120);
        let mut out = io::stdout().lock();
        write!(
            out,
            "\x1b[H\x1b[2J\x1b[1mTenon\x1b[0m   {}\r\n{}\r\n",
            clip(status, w - 9),
            "-".repeat(w - 1)
        )?;
        let capacity = h.saturating_sub(5);
        let mut visible = Vec::with_capacity(capacity);
        let mut skipped = 0;
        let mut oldest = VecDeque::with_capacity(capacity);
        let preview = clean(preview);
        'rows: for entry in lines
            .iter()
            .map(String::as_str)
            .chain((!preview.is_empty()).then_some(preview.as_str()))
            .rev()
        {
            for line in entry.lines().rev() {
                let chars: Vec<_> = line.chars().collect();
                for row in chars.chunks(w - 1).rev() {
                    if skipped < scroll {
                        skipped += 1;
                        if oldest.len() == capacity {
                            oldest.pop_front();
                        }
                        oldest.push_back(row.iter().collect::<String>());
                        continue;
                    }
                    visible.push(row.iter().collect::<String>());
                    if visible.len() == capacity {
                        break 'rows;
                    }
                }
            }
        }
        // Clamp an overscroll to the first screenful.
        while visible.len() < capacity {
            let Some(row) = oldest.pop_back() else { break };
            visible.insert(0, row);
        }
        for row in visible.iter().rev() {
            write!(out, "{row}\r\n")?;
        }
        write!(
            out,
            "\x1b[{};1H/help   PgUp/PgDn   Ctrl-D detach\r\n> {}",
            h - 1,
            clip_tail(&String::from_utf8_lossy(input), w - 3)
        )?;
        out.flush()
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(&self.fd, OptionalActions::Now, &self.original);
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[?2004l\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
    }
}
pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| {
            *c == '\n'
                || (!c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        })
        .collect()
}
fn clip(s: &str, n: usize) -> String {
    clean(s).chars().take(n).collect()
}
fn clip_tail(s: &str, n: usize) -> String {
    let mut text: Vec<_> = clean(s).chars().rev().take(n).collect();
    text.reverse();
    text.into_iter().collect()
}
