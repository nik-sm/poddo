//! The output of one job. It opens at the end, follows what is added and
//! loads older parts only when somebody scrolls there.
use std::{
    collections::VecDeque,
    fs::File,
    io::{Read, Seek, SeekFrom},
};

use anyhow::Result;

use super::view::without_styles;
use crate::output::plain;

const FIRST: u64 = 128 * 1024;
/// More than anybody reads here. `podly cluster logs` has the rest.
const MOST: u64 = 64 * 1024 * 1024;

#[derive(Debug, Default)]
pub(super) struct Log {
    pub lines: VecDeque<String>,
    /// Lines so far, counted from where the log was opened.
    pub added: u64,
    span: Span,
}

/// The part of the file that has been read.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Span {
    start: u64,
    /// Where to continue. A last line without its end is read again.
    next: u64,
    unfinished: bool,
    lines: usize,
}

/// What a read found. It is applied later, so that a slow share never holds a lock.
#[derive(Debug, Default)]
pub(super) struct Update {
    restart: Option<u64>,
    newer: Vec<u8>,
    older: Vec<u8>,
    /// There is more to read at once.
    pub more: bool,
}

fn read(file: &mut File, from: u64, to: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(from))?;
    file.take(to.saturating_sub(from)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl Update {
    /// Read what is new, and older parts until there are `wanted` lines.
    pub(super) fn read(mut file: File, known: Option<Span>, wanted: usize) -> Result<Self> {
        let length = file.metadata()?.len();
        let Some(span) = known.filter(|s| s.next <= length) else {
            let start = length.saturating_sub(FIRST);
            let newer = read(&mut file, start, length)?;
            return Ok(Self { restart: Some(start), newer, more: start > 0 && wanted > 1024, ..Self::default() });
        };
        let end = length.min(span.next + MOST / 4);
        let mut update = Self { newer: read(&mut file, span.next, end)?, ..Self::default() };
        let loaded = span.next - span.start;
        if span.lines < wanted && span.start > 0 && loaded < MOST {
            // Twice as much each time reaches the start of a long log quickly.
            let from = span.start.saturating_sub(loaded.max(FIRST));
            update.older = read(&mut file, from, span.start)?;
            update.more = from > 0;
        }
        update.more |= end < length;
        Ok(update)
    }
}

impl Log {
    pub(super) fn span(&self) -> Span {
        Span { lines: self.lines.len(), ..self.span }
    }

    /// Older output exists, but is too much to show here.
    pub(super) fn cut_off(&self) -> bool {
        self.span.start > 0 && self.span.next - self.span.start >= MOST
    }

    pub(super) fn apply(&mut self, update: &Update) {
        let mut newer = &update.newer[..];
        if let Some(start) = update.restart {
            *self = Self::default();
            newer = self.skip_partial_line(start, newer);
            self.span.next = self.span.start;
        } else if !update.older.is_empty() {
            let from = self.span.start.saturating_sub(update.older.len() as u64);
            let older = self.skip_partial_line(from, &update.older);
            for line in older.split_inclusive(|b| *b == b'\n').rev() {
                self.lines.push_front(clean(line));
            }
        }
        self.append(newer);
    }

    fn skip_partial_line<'a>(&mut self, from: u64, bytes: &'a [u8]) -> &'a [u8] {
        // A line longer than this piece is shown in parts. Skipping all of it
        // would read the same piece again and again.
        let end = bytes.iter().position(|b| *b == b'\n').filter(|i| from > 0 && i + 1 < bytes.len());
        let skipped = end.map_or(0, |i| i + 1);
        self.span.start = from + skipped as u64;
        bytes.get(skipped..).unwrap_or_default()
    }

    fn append(&mut self, bytes: &[u8]) {
        if self.span.unfinished && !bytes.is_empty() {
            self.lines.pop_back();
            self.added -= 1;
            self.span.unfinished = false;
        }
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            self.lines.push_back(clean(line));
            self.added += 1;
            let mut done = line.len();
            if !line.ends_with(b"\n") {
                self.span.unfinished = true;
                // A progress bar can write for hours without ending its line.
                // Continue after its last complete state.
                let before_last = line.split_last().map_or(&[][..], |(_, rest)| rest);
                done = before_last.iter().rposition(|b| *b == b'\r').map_or(0, |i| i + 1);
                // Show an endless line in parts, or it would be read again and again.
                if (line.len() - done) as u64 >= FIRST {
                    done = line.len();
                    self.span.unfinished = false;
                }
            }
            self.span.next += done as u64;
        }
    }
}

/// A line as a terminal shows it once it is complete.
fn clean(line: &[u8]) -> String {
    let line = String::from_utf8_lossy(line);
    // A progress bar rewrites its line. Only the last state counts.
    let line = line.trim_end_matches(['\n', '\r']);
    let line = line.rsplit('\r').next().unwrap_or_default();
    plain(without_styles(line).replace('\t', "    "))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn lines_show_what_a_terminal_would() {
        assert_eq!(clean(b"10%\r50%\r100%\r\n"), "100%");
        assert_eq!(clean(b"\x1b[32mok\x1b[0m\tdone\x07"), "ok    done ");
    }

    #[test]
    fn following_and_scrolling_back_show_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let mut writer = File::create(&path).unwrap();
        // Pieces that end anywhere, also inside a line or a progress bar.
        let text: String = (0..60_000).map(|i| format!("line {i} é\r\n10%\r{i}%\r\nlast {i}\n")).collect();
        let (before, after) = text.as_bytes().split_at(1_000_001);
        writer.write_all(before).unwrap();
        let mut log = Log::default();
        let step = |log: &mut Log, known: bool, wanted| {
            let update = Update::read(File::open(&path).unwrap(), known.then(|| log.span()), wanted).unwrap();
            log.apply(&update);
            update.more
        };
        assert!(!step(&mut log, false, 1000));
        let opened = log.lines.len();
        assert!(opened > 1000 && log.lines.len() < 20_000);
        for piece in after.chunks(77_777) {
            writer.write_all(piece).unwrap();
            step(&mut log, true, 1000);
        }
        assert_eq!(log.added, log.lines.len() as u64);
        let added = log.added;
        while step(&mut log, true, usize::MAX) {}
        // Older lines do not count as added, so the view can stay in place.
        assert_eq!(log.added, added);
        let all: Vec<_> = text.lines().map(|l| clean(l.as_bytes())).collect();
        assert!(log.lines == all, "{} of {} lines", log.lines.len(), all.len());
        // A long line right before the part that was read first.
        std::fs::write(&path, [vec![b'a'; 600_000], vec![b'\n'], vec![b'b'; 131_071], vec![b'\n']].concat()).unwrap();
        let mut long = Log::default();
        step(&mut long, false, 1000);
        let steps = (0..20).take_while(|_| step(&mut long, true, usize::MAX)).count();
        assert!(steps < 10 && long.lines.iter().map(String::len).sum::<usize>() == 600_000 + 131_071);
        std::fs::write(&path, text.as_bytes()).unwrap();
        // A line without an end is shown, and then replaced.
        for (piece, last) in [("5", "5"), ("0%\r", "50%"), ("60%\r7", "7"), ("0%", "70%"), ("\n", "70%"), ("x", "x")] {
            writer.write_all(piece.as_bytes()).unwrap();
            step(&mut log, true, 1000);
            assert_eq!(log.lines.back().unwrap(), last);
        }
        assert_eq!(log.lines.len(), all.len() + 2);
        // A line without an end is not read again as a whole.
        std::fs::write(&path, "").unwrap();
        let mut endless = Log::default();
        for _ in 0..4 {
            writer = File::options().append(true).open(&path).unwrap();
            writer.write_all(&vec![b'c'; 150_000]).unwrap();
            step(&mut endless, true, 1000);
        }
        assert_eq!((endless.span.next, endless.lines.len()), (600_000, 4));
        // Another file under the same name starts again.
        std::fs::write(&path, "new\n").unwrap();
        let update = Update::read(File::open(&path).unwrap(), Some(log.span()), 1000).unwrap();
        log.apply(&update);
        assert_eq!(log.lines, ["new"]);
    }
}
