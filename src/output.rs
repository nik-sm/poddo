//! Shared human-readable output. Style only terminals, and never JSON, task IDs or raw logs.
use std::{
    fmt::{Display, Write as _},
    io::{self, IsTerminal, Write as _},
};

use anyhow::Result;
use clap::builder::styling::{AnsiColor, Style};
use serde::Serialize;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) fn print_json<T: Serialize + ?Sized>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// A terminal that understands cursor movement and other escape sequences.
pub(crate) fn interactive(stream: impl IsTerminal) -> bool {
    stream.is_terminal() && std::env::var_os("TERM").as_deref() != Some("dumb".as_ref())
}

pub(crate) fn ink(stream: impl IsTerminal, color: AnsiColor) -> Style {
    let plain = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    if interactive(stream) && !plain { color.on_default() } else { Style::new() }
}

/// The terminal's width and height, or None when stdout is redirected.
pub(crate) fn screen() -> Option<(usize, usize)> {
    terminal_size::terminal_size_of(io::stdout()).map(|(w, h)| (w.0.into(), h.0.into()))
}

pub fn error(message: impl Display) {
    diagnostic(AnsiColor::Red, message);
}

pub(crate) fn notice(message: impl Display) {
    diagnostic(AnsiColor::Cyan, message);
}

/// Ask on the terminal. Without one the answer is no.
pub(crate) fn confirm(question: &str) -> bool {
    if !io::stdin().is_terminal() {
        return false;
    }
    eprint!("podly: {question} [y/N] ");
    let _ = io::stderr().flush();
    let mut answer = String::new();
    io::stdin().read_line(&mut answer).is_ok() && answer.trim().starts_with(['y', 'Y'])
}

fn diagnostic(color: AnsiColor, message: impl Display) {
    let style = ink(io::stderr(), color);
    eprintln!("{style}podly:{style:#} {}", plain_lines(&message.to_string()));
}

pub(crate) fn heading(text: impl Display) -> String {
    let style = ink(io::stdout(), AnsiColor::Yellow);
    let style = if style.is_plain() { style } else { style.bold() };
    format!("{style}{text}{style:#}")
}

/// A command to try next. Use backticks when color cannot set it apart.
pub(crate) fn hint(command: impl Display) -> String {
    let style = ink(io::stdout(), AnsiColor::Cyan);
    if style.is_plain() { format!("`{command}`") } else { format!("{style}{command}{style:#}") }
}

pub(crate) fn state(stream: impl IsTerminal, state: &str) -> String {
    let color = match state {
        "online" | "succeeded" => AnsiColor::Green,
        "running" | "staging" | "finishing" => AnsiColor::Cyan,
        "queued" | "starting" | "stopping" | "draining" | "STALE" | "canceled" => AnsiColor::Yellow,
        "failed" | "timed_out" | "crashed" | "lost" | "unreadable" | "cleanup_unconfirmed" => AnsiColor::Red,
        "offline" | "stopped" => AnsiColor::BrightBlack,
        _ => return state.into(),
    };
    let style = ink(stream, color);
    format!("{style}{state}{style:#}")
}

pub(crate) fn kv(key: &str, value: impl Display) {
    let style = ink(io::stdout(), AnsiColor::Cyan);
    println!("  {style}{key:<16}{style:#} {value}");
}

pub(crate) fn kv_opt(key: &str, value: Option<impl Display>) {
    if let Some(value) = value {
        kv(key, value);
    }
}

pub(crate) fn kv_join(key: &str, items: &[String], separator: &str) {
    if !items.is_empty() {
        kv(key, items.iter().map(plain).collect::<Vec<_>>().join(separator));
    }
}

pub(crate) fn print_table<const N: usize>(headers: [&str; N], rows: &[[String; N]]) {
    // Continue on an indented line where a row outgrows the terminal.
    print!("{}", table(headers, rows, screen().map_or(usize::MAX, |(columns, _)| columns)));
}

pub(crate) fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Cut a long name to at most `width` columns.
pub(crate) fn shorten(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.into();
    }
    let mut used = 1;
    let fits = |c: &char| {
        used += c.width().unwrap_or(0);
        used <= width
    };
    text.chars().take_while(fits).chain(['…']).collect()
}

/// Names and errors can contain anything a script or a worker reported.
/// Keep escape sequences, line breaks and invisible characters that reverse
/// the direction of text from changing what the screen shows.
pub(crate) fn plain(text: impl Display) -> String {
    let turns =
        |c| matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    text.to_string().replace(|c: char| c.is_control() || turns(c), " ")
}

pub(crate) fn plain_lines(text: &str) -> String {
    text.split('\n').map(plain).collect::<Vec<_>>().join("\n")
}

/// Align columns and fold rows wider than `columns`.
pub(crate) fn table<const N: usize>(headers: [&str; N], rows: &[[String; N]], columns: usize) -> String {
    let rows: Vec<[String; N]> = rows.iter().map(|row| row.each_ref().map(plain)).collect();
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    let mut out = String::new();
    let mut add_row = |cells: [&str; N], header: bool| {
        let (mut used, mut gap) = (0, 0);
        for ((cell, label), width) in cells.into_iter().zip(headers).zip(widths) {
            if cell.is_empty() {
                gap += width + 2; // Leave no trailing spaces.
                continue;
            }
            if gap > 0 && used + gap + cell.width() > columns {
                out.push('\n');
                (used, gap) = (0, 4);
            }
            let styled = match label {
                _ if header => heading(cell),
                "STATE" => state(io::stdout(), cell),
                _ => cell.into(),
            };
            let _ = write!(out, "{:gap$}{styled}", "");
            used += gap + cell.width();
            gap = width - cell.width() + 2;
        }
        out.push('\n');
    };
    add_row(headers, true);
    for row in &rows {
        add_row(row.each_ref().map(String::as_str), false);
    }
    out
}

#[test]
fn names_cannot_break_the_layout() {
    assert_eq!(shorten("brisk-fern", 10), "brisk-fern");
    assert_eq!(shorten("brisk-fern-1", 10), "brisk-fer…");
    assert_eq!(shorten("日本語日本語", 6), "日本…");
    let out = table(["NAME", "X"], &[["a\u{1b}[31m\nb".into(), "1".into()]], usize::MAX);
    assert_eq!(out.lines().count(), 2);
    // Headings can contain terminal styling. Check the sanitized data row.
    assert_eq!(out.lines().nth(1), Some("a [31m b  1"));
    assert_eq!(plain("a\u{202e}b\u{2066}é"), "a b é");
}
