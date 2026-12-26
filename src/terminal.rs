//! A full-screen view that reads single keys and always gives the terminal back.
use std::io::{self, Read, Write};

use anyhow::{Result, ensure};

use crate::output::interactive;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    Bottom,
    Tab,
    Open,
    Back,
    Quit,
}

pub(crate) struct FullScreen {
    before: libc::termios,
}

impl FullScreen {
    #[allow(unsafe_code)]
    pub(crate) fn open() -> Result<Self> {
        ensure!(
            interactive(io::stdin()) && interactive(io::stdout()),
            "the dashboard needs a terminal. Use `podly cluster nodes` and `podly cluster status` instead, with --json in scripts"
        );
        // SAFETY: plain C structures, filled in by the first call.
        let (before, set) = unsafe {
            let mut before = std::mem::zeroed::<libc::termios>();
            ensure!(libc::tcgetattr(libc::STDIN_FILENO, &raw mut before) == 0, "cannot read the terminal settings");
            let mut raw = before;
            // Read keys at once and unseen. Ctrl-C still sends its signal.
            raw.c_lflag &= !(libc::ICANON | libc::ECHO);
            // Ctrl-Z would leave the shell with a broken screen.
            if let Some(suspend) = raw.c_cc.get_mut(libc::VSUSP) {
                *suspend = libc::_POSIX_VDISABLE;
            }
            (before, libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw const raw))
        };
        ensure!(set == 0, "cannot change the terminal settings");
        // From here on, dropping this value restores everything.
        let screen = Self { before };
        // Alternate screen, no cursor, no line wrapping.
        print!("\x1b[?1049h\x1b[?25l\x1b[?7l");
        io::stdout().flush()?;
        Ok(screen)
    }

    /// Replace each line in place, and ask the terminal to show the result at
    /// once, so that nothing flickers.
    pub(crate) fn draw(&self, lines: &[String]) -> Result<()> {
        let mut out = io::stdout().lock();
        // Clearing after a line would erase its last column.
        write!(out, "\x1b[?2026h\x1b[H\x1b[K{}\x1b[?2026l", lines.join("\r\n\x1b[K"))?;
        Ok(out.flush()?)
    }

    /// Keys pressed within the next `timeout_ms`. None once the terminal is gone.
    pub(crate) fn keys(&self, timeout_ms: i32) -> Option<Vec<Key>> {
        if !readable(timeout_ms) {
            return Some(Vec::new());
        }
        let mut bytes = [0; 64];
        let mut n = io::stdin().lock().read(&mut bytes).ok().filter(|n| *n > 0)?;
        // Over a slow connection the rest of an arrow key can arrive later.
        if n == 1 && bytes.first() == Some(&0x1b) && readable(30) {
            n += io::stdin().lock().read(bytes.get_mut(1..)?).ok()?;
        }
        Some(parse(bytes.get(..n)?))
    }
}

impl Drop for FullScreen {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        print!("\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
        // SAFETY: the settings came from this terminal.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &raw const self.before) };
    }
}

#[allow(unsafe_code)]
fn readable(timeout_ms: i32) -> bool {
    let mut input = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid descriptor that outlives the call.
    unsafe { libc::poll(&raw mut input, 1, timeout_ms) > 0 }
}

fn parse(mut bytes: &[u8]) -> Vec<Key> {
    const KEYS: &[(&[u8], Key)] = &[
        (b"\x1b[A", Key::Up),
        (b"\x1bOA", Key::Up),
        (b"k", Key::Up),
        (b"\x1b[B", Key::Down),
        (b"\x1bOB", Key::Down),
        (b"j", Key::Down),
        (b"\x1b[5~", Key::PageUp),
        (b"\x1b[6~", Key::PageDown),
        (b"\x1b[H", Key::Top),
        (b"g", Key::Top),
        (b"\x1b[F", Key::Bottom),
        (b"G", Key::Bottom),
        (b"\t", Key::Tab),
        (b"\r", Key::Open),
        (b"\n", Key::Open),
        (b"\x1b[C", Key::Open),
        (b"\x1bOC", Key::Open),
        (b"\x1b[D", Key::Back),
        (b"\x1bOD", Key::Back),
        (b"\x7f", Key::Back),
        (b"q", Key::Quit),
    ];
    let mut found = Vec::new();
    while let Some(first) = bytes.first() {
        let known = KEYS.iter().find(|(code, _)| bytes.starts_with(code));
        let length = match known {
            Some((code, key)) => {
                found.push(*key);
                code.len()
            }
            None if *first != 0x1b => 1,
            // Another special key, up to its final letter or tilde.
            None if bytes.len() > 1 => {
                let end = bytes.iter().skip(2).position(|b| (0x40..0x7f).contains(b));
                end.map_or(bytes.len(), |end| end + 3)
            }
            None => {
                found.push(Key::Back);
                1
            }
        };
        bytes = bytes.get(length..).unwrap_or_default();
    }
    found
}

#[test]
fn keys_survive_unknown_sequences() {
    assert_eq!(parse(b"\x1b[A\x1bOBj\r"), [Key::Up, Key::Down, Key::Down, Key::Open]);
    assert_eq!(parse(b"\x1b"), [Key::Back]);
    // Delete, Shift-F5 and a letter without a meaning.
    assert_eq!(parse(b"\x1b[3~\x1b[15;2~xq"), [Key::Quit]);
}
