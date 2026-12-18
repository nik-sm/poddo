//! Shared human-readable output. Keep styling out of data and width calculations.
use std::{
    fmt::Display,
    io::{self, IsTerminal},
};

use anyhow::Result;
use clap::builder::styling::{AnsiColor, Effects, Style};
use serde::Serialize;

pub(crate) fn print_json<T: Serialize + ?Sized>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn color_enabled(stream: impl IsTerminal) -> bool {
    stream.is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        && std::env::var_os("TERM").as_deref() != Some("dumb".as_ref())
}

pub fn error(message: impl Display) {
    diagnostic(AnsiColor::Red, message);
}

pub(crate) fn notice(message: impl Display) {
    diagnostic(AnsiColor::Cyan, message);
}

fn diagnostic(color: AnsiColor, message: impl Display) {
    let style = if color_enabled(io::stderr()) { color.on_default().effects(Effects::BOLD) } else { Style::new() };
    eprintln!("{style}poddo:{style:#} {message}");
}

pub(crate) fn heading() -> Style {
    if color_enabled(io::stdout()) { AnsiColor::Yellow.on_default().effects(Effects::BOLD) } else { Style::new() }
}

pub(crate) fn state_style(state: &str) -> Style {
    state_style_for(io::stdout(), state)
}

pub(crate) fn stderr_state_style(state: &str) -> Style {
    state_style_for(io::stderr(), state)
}

fn state_style_for(stream: impl IsTerminal, state: &str) -> Style {
    if !color_enabled(stream) {
        return Style::new();
    }
    match state {
        "online" | "succeeded" | "PASS" => AnsiColor::Green,
        "running" | "staging" | "finishing" => AnsiColor::Cyan,
        "queued" | "starting" | "STALE" | "canceled" => AnsiColor::Yellow,
        "offline" => AnsiColor::BrightBlack,
        "failed" | "wall_timeout" | "idle_timeout" | "worker_crashed" | "FAIL" => AnsiColor::Red,
        _ => return Style::new(),
    }
    .on_default()
}

pub(crate) fn kv(k: &str, v: impl Display) {
    let label = if color_enabled(io::stdout()) { AnsiColor::Cyan.on_default() } else { Style::new() };
    println!("  {label}{k:<22}{label:#} {v}");
}

pub(crate) fn kv_state(key: &str, value: &str) {
    let style = state_style(value);
    kv(key, format_args!("{style}{value}{style:#}"));
}

pub(crate) fn kv_opt(k: &str, v: Option<impl Display>) {
    if let Some(val) = v {
        kv(k, val);
    }
}

pub(crate) fn kv_join(k: &str, items: &[String], sep: &str) {
    if !items.is_empty() {
        kv(k, items.join(sep));
    }
}

pub(crate) fn print_table<const N: usize>(headers: [&str; N], rows: &[[String; N]]) {
    let mut widths = headers.map(str::len);
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let print_row = |cells: [&str; N], header: bool| {
        for (i, ((cell, label), width)) in cells.into_iter().zip(headers).zip(widths).enumerate() {
            let style = if header {
                heading()
            } else if label == "STATE" {
                state_style(cell)
            } else {
                Style::new()
            };
            if i + 1 == N {
                println!("{style}{cell}{style:#}");
            } else {
                print!("{style}{cell:<width$}{style:#}  ");
            }
        }
    };
    print_row(headers, true);
    for row in rows {
        if row.iter().all(String::is_empty) {
            println!();
        } else {
            print_row(row.each_ref().map(String::as_str), false);
        }
    }
}
