//! Turn the current data into the lines of one screen.
use std::{io, time::Duration};

use clap::builder::styling::{Ansi256Color, AnsiColor, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{Chart, Data, FILES, Item, Level, OpenJob, PANES, Past, STDERR, TaskRow, Ui, live};
use crate::{
    cluster_cmd::{TASK_COLUMNS, count, task_cells},
    mailbox::{LoadHistory, NodeStatus, TerminalStatus, effective_node_state, heartbeat_age_sec, join_u32},
    output::{format_duration, heading, hint, ink, state, table},
};

const SMALLEST: (usize, usize) = (100, 30);

pub(super) fn frame(data: &Data, ui: &Ui, (columns, rows): (usize, usize), interval: Duration) -> Vec<String> {
    if columns < SMALLEST.0 || rows < SMALLEST.1 {
        let (w, h) = SMALLEST;
        return vec![
            "Zoom out or enlarge the window.".into(),
            format!("The dashboard needs {w}x{h}, this is {columns}x{rows}."),
            "q quits".into(),
        ];
    }
    let mut lines = vec![top_line(data, ui, columns), trouble(data, interval)];
    let level = ui.levels.last();
    let space = rows - 4;
    let (body, keys) = match level.and_then(|l| l.item.as_ref()) {
        _ if data.read_at.is_none() => (vec!["Reading the mailbox…".into()], "q quit"),
        None => (overview(data, level, columns, space), "↑↓ move   Tab machines/jobs   → or Enter open   q quit"),
        Some(Item::Node(name)) => {
            (node(data, name, level, columns, space), "↑↓ move   → or Enter open   ← or Esc back   q quit")
        }
        Some(Item::Job(id)) => (
            job(data, id, ui, level, columns, space),
            if level.is_some_and(|l| l.full) {
                "↑↓ scroll   g G start/end   Tab next pane   ← or Esc back   q quit"
            } else {
                "↑↓ scroll   g G start/end   Tab next pane   → or Enter full screen   ← or Esc back   q quit"
            },
        ),
    };
    lines.extend(body);
    lines.resize(rows - 1, String::new());
    lines.push(paint(AnsiColor::Cyan, keys));
    lines.iter().map(|line| fit(line, columns)).collect()
}

fn paint(color: AnsiColor, text: &str) -> String {
    let style = ink(io::stdout(), color);
    format!("{style}{text}{style:#}")
}

/// The way to this page, and a summary of the cluster on the right.
fn top_line(data: &Data, ui: &Ui, columns: usize) -> String {
    let mut path = vec!["Podly"];
    for level in &ui.levels {
        path.extend(level.item.as_ref().map(|(Item::Node(name) | Item::Job(name))| name.as_str()));
        path.extend(level.full.then(|| PANES.get(ui.pane)).flatten());
    }
    let here = path.pop().unwrap_or_default();
    let before: String = path.iter().map(|part| format!("{part} › ")).collect();
    let path = format!("{}{}", paint(AnsiColor::BrightBlack, &before), heading(here));

    let online = data.nodes.iter().filter(|n| live(n)).count();
    let queued = data.jobs.iter().filter(|j| j.state == "queued").count() + data.hidden.queued;
    let running = data.nodes.iter().filter(|n| live(n)).map(|n| n.running_tasks.len()).sum::<usize>();
    let machines = count(online as u64, "machine");
    let summary = format!("{machines} online  ·  {} running  ·  {queued} queued", count(running as u64, "job"));
    let room = columns.saturating_sub(summary.width() + 2);
    format!("{}  {summary}", pad(&path, room))
}

fn trouble(data: &Data, interval: Duration) -> String {
    let age = data.read_at.map(|at| at.elapsed()).unwrap_or_default();
    // A share that hangs reports no error, but the data gets old.
    if data.error.is_none() && age <= interval * 3 + Duration::from_secs(5) {
        return String::new();
    }
    let why = data.error.as_deref().unwrap_or("no answer");
    let text = format!("Mailbox unavailable. Showing data from {} ago ({why})", format_duration(age.as_secs()));
    paint(AnsiColor::Yellow, &text)
}

/// Cut a line at the edge of the screen without breaking its colors.
fn fit(line: &str, columns: usize) -> String {
    let (mut out, mut used) = (String::with_capacity(line.len()), 0);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            out.push(c);
            out.push_str(&escape_end(&mut chars));
            continue;
        }
        used += c.width().unwrap_or(0);
        if used <= columns {
            out.push(c);
        }
    }
    out
}

/// The rest of an escape sequence, up to the letter that ends it.
fn escape_end(chars: &mut std::str::Chars<'_>) -> String {
    let mut rest = String::new();
    for c in chars {
        rest.push(c);
        if c.is_ascii_alphabetic() {
            break;
        }
    }
    rest
}

pub(super) fn without_styles(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            escape_end(&mut chars);
        } else {
            out.push(c);
        }
    }
    out
}

/// Part of a list around its selected line, under its headings.
fn list(title: &str, lines: Vec<String>, selected: Option<usize>, columns: usize, height: usize) -> Vec<String> {
    let total = lines.len().saturating_sub(1);
    let height = height.saturating_sub(2);
    let start = selected.unwrap_or(0).saturating_sub(height / 2).min(total.saturating_sub(height));
    let place = if total > height { format!("  {}–{} of {total}", start + 1, start + height) } else { String::new() };
    let mut lines = lines.into_iter();
    let mut out = vec![format!("{}{place}", heading(title))];
    out.extend(lines.next().map(|header| format!("  {header}")));
    for (i, line) in lines.enumerate().skip(start).take(height) {
        out.push(if selected == Some(i) {
            // Reverse the whole row. Colors inside it would end that early.
            let text = fit(&without_styles(&format!("› {line}")), columns);
            let width: usize = text.chars().filter_map(UnicodeWidthChar::width).sum();
            format!("{}{text}{}\x1b[0m", Style::new().invert(), " ".repeat(columns.saturating_sub(width)))
        } else {
            format!("  {line}")
        });
    }
    out
}

fn table_lines<const N: usize>(headers: [&str; N], rows: &[[String; N]]) -> Vec<String> {
    table(headers, rows, usize::MAX).lines().map(Into::into).collect()
}

fn overview(data: &Data, level: Option<&Level>, columns: usize, space: usize) -> Vec<String> {
    if data.nodes.is_empty() && data.jobs.is_empty() {
        return vec![
            format!("No machines yet. Start a worker with {}", hint("podly worker start")),
            format!("No jobs yet. Submit one with {}", hint("podly cluster submit")),
        ];
    }
    let selected = level.map_or(0, |l| l.index);
    let machines = data.nodes.len();
    // Two headings per list and an empty line between the lists.
    let room = space.saturating_sub(5);
    let jobs = data.jobs.len() + usize::from(data.hidden.any());
    let machine_rows = machines.min((room / 3).max(room.saturating_sub(jobs)));

    let table = |meter| {
        let rows: Vec<_> = data.nodes.iter().map(|n| node_cells(data, n, meter)).collect();
        table_lines(["NODE", "STATE", "CPU", "RAM", "GPU", "FREE", "JOBS", "SEEN"], &rows)
    };
    // Share what the other columns leave between the meters.
    let others = table(0).iter().map(|line| without_styles(line).chars().count()).max().unwrap_or(0);
    let meters = if data.nodes.iter().any(|n| n.gpus_total > 0) { 3 } else { 2 };
    let mut lines = table((columns.saturating_sub(others + 2) / meters).clamp(4, 20));
    lines.iter_mut().skip(1).for_each(|line| *line = color_meters(line));
    let mut out = list("MACHINES", lines, Some(selected).filter(|i| *i < machines), columns, machine_rows + 2);
    out.push(String::new());
    let height = space.saturating_sub(out.len());
    out.extend(job_list(data, data.jobs.iter(), selected.checked_sub(machines), columns, height));
    out
}

fn job_list<'a>(
    data: &Data,
    jobs: impl Iterator<Item = &'a TaskRow>,
    selected: Option<usize>,
    columns: usize,
    height: usize,
) -> Vec<String> {
    let rows = task_cells(jobs);
    let hidden = data.hidden.any();
    let mut out = list("JOBS", table_lines(TASK_COLUMNS, &rows), selected, columns, height - usize::from(hidden));
    if hidden {
        out.push(format!("  {}", data.hidden.hint(hint("podly cluster status --all"))));
    }
    out
}

fn node_cells(data: &Data, n: &NodeStatus, width: usize) -> [String; 8] {
    let charts = data.charts(n);
    let gpus: Vec<_> = charts.iter().skip(2).filter_map(|c| c.percent).collect();
    let average = gpus.iter().sum::<u64>().checked_div(gpus.len() as u64);
    let now = |i: usize| meter(charts.get(i).and_then(|c| c.percent), width);
    let mut free = format!("{} {} GB", count(n.cpus_free, "CPU"), n.ram_gb_free);
    if n.gpus_total > 0 {
        free = format!("{free} {}", count(n.gpus_free.len() as u64, "GPU"));
    }
    let seen = heartbeat_age_sec(&n.heartbeat_utc).and_then(|s| u64::try_from(s).ok());
    let note = if n.exclusive_task.is_some() { " exclusive" } else { "" };
    [
        n.node.clone(),
        effective_node_state(n).into(),
        now(0),
        now(1),
        if n.gpus_total > 0 { meter(average, width) } else { "-".into() },
        free,
        format!("{}{note}", n.running_tasks.len()),
        seen.map_or_else(|| "?".into(), |s| format!("{} ago", format_duration(s))),
    ]
}

fn node(data: &Data, name: &str, level: Option<&Level>, columns: usize, space: usize) -> Vec<String> {
    let Some(n) = data.nodes.iter().find(|n| n.node == name) else {
        return vec![format!("{name} is no longer listed")];
    };
    let seen = heartbeat_age_sec(&n.heartbeat_utc).and_then(|s| u64::try_from(s).ok()).map(format_duration);
    let mut facts = vec![format!("{} CPUs", n.cpus_total), format!("{} GB RAM", n.ram_gb_total)];
    facts.extend((n.gpus_total > 0).then(|| {
        let model = n.gpu_model.as_deref().unwrap_or("GPU");
        format!("{} × {model}", n.gpus_total)
    }));
    facts.push(format!("{} GB scratch free", n.scratch_free_gb));
    if n.reclaimable_bytes > 0 {
        facts.push(format!("{} reclaimable", crate::cluster_cmd::describe::format_bytes(n.reclaimable_bytes)));
    }
    facts.extend((!n.tags.is_empty()).then(|| format!("tags {}", n.tags.join(","))));
    let mut out = vec![
        format!(
            "{}  {}  seen {} ago",
            heading(&n.node),
            state(io::stdout(), effective_node_state(n)),
            seen.unwrap_or_else(|| "?".into())
        ),
        facts.join("  ·  "),
        String::new(),
    ];
    let mut charts = data.charts(n);
    for c in &mut charts {
        let uses = |gpus: &[u32]| gpus.iter().any(|gpu| c.label == format!("GPU{gpu}"));
        if let Some((job, _)) = n.task_usage.iter().find(|(_, usage)| uses(&usage.gpus)) {
            c.detail = format!("{}  {job}", c.detail);
        }
    }
    out.extend(panels(&charts, columns, space / 2));
    out.push(String::new());
    let height = space.saturating_sub(out.len());
    let jobs = data.jobs.iter().filter(|j| j.node == n.node);
    out.extend(job_list(data, jobs, level.map(|l| l.index), columns, height));
    out
}

fn job(data: &Data, id: &str, ui: &Ui, level: Option<&Level>, columns: usize, space: usize) -> Vec<String> {
    let Some(open) = data.open.as_ref().filter(|open| open.id == id) else {
        return vec![heading(id), "Reading…".into()];
    };
    let row = &open.row;
    let mut place = if row.node == "-" { String::new() } else { format!("  on {}", row.node) };
    if !open.gpus.is_empty() {
        place = format!("{place}, GPU {}", join_u32(&open.gpus));
    }
    let exit = row.exit_code.map(|code| format!("  exit code {code}")).unwrap_or_default();
    let time = if row.state == "crashed" { String::new() } else { format!("  {}", format_duration(row.elapsed_sec)) };
    let mut out = vec![format!("{}  {}{place}{time}{exit}", heading(id), state(io::stdout(), &row.state))];
    out.extend(open.notes.iter().cloned());

    if !level.is_some_and(|l| l.full) {
        // The worker reports usage for as long as the job runs.
        let running = data.nodes.iter().filter(|n| live(n)).find_map(|n| Some((n, n.task_usage.get(id)?)));
        // The output below gets at least a third of the screen.
        let upper = (space * 2 / 3).saturating_sub(out.len());
        let facts = facts(open, columns, if running.is_some() { upper / 2 } else { upper });
        let left = upper.saturating_sub(facts.len());
        out.extend(facts);
        if let Some((n, usage)) = running {
            let own = |label: &str, percent, reserved| {
                let past = data.past(n, &format!("{id}/{label}"));
                Chart { label: label.into(), percent, detail: format!("of {reserved}"), past }
            };
            let reserved = &open.given.reserved;
            let mut charts = vec![
                own("CPU", usage.cpu_percent, count(reserved.cpus, "CPU")),
                own("RAM", usage.ram_percent, format!("{} GB", reserved.ram_gb)),
            ];
            let mine = |c: &Chart<'_>| usage.gpus.iter().any(|gpu| c.label == format!("GPU{gpu}"));
            charts.extend(data.charts(n).into_iter().filter(mine));
            out.extend(panels(&charts, columns, left));
        }
    }
    let height = space.saturating_sub(out.len() + 1);
    out.extend(pane(open, ui, level.map_or(0, |l| l.scroll), columns, height));
    out
}

/// The settings and the delivered files, side by side in at most `budget` lines.
fn facts(open: &OpenJob, columns: usize, budget: usize) -> Vec<String> {
    const LABEL: usize = 14;
    let left = columns / 2;
    let mut settings = Vec::new();
    for (name, value) in &open.given.settings {
        for (i, part) in wrap(value, left.saturating_sub(LABEL + 4)).into_iter().enumerate() {
            let name = if i == 0 { *name } else { "" };
            settings.push(format!("{}{part}", paint(AnsiColor::Cyan, &format!("{name:LABEL$}"))));
        }
    }
    let budget = budget.saturating_sub(2).max(1);
    let Some(outputs) = &open.outputs else {
        // Until there are files, the settings get both halves.
        let (first, second) = settings.split_at(settings.len().div_ceil(2));
        let second = second.iter().map(String::as_str).chain(std::iter::repeat(""));
        let lines: Vec<_> = first.iter().zip(second).map(|(a, b)| pad(a, left - 1) + b).collect();
        return boxed("Settings", &lines, columns, lines.len().min(budget));
    };
    let (title, files) = if outputs.tree.is_empty() {
        ("Output files".into(), &vec!["None".into()])
    } else {
        (format!("Output files  {}", outputs.total), &outputs.tree)
    };
    let height = settings.len().max(files.len()).min(budget);
    let left = boxed("Settings", &settings, left, height);
    let right = boxed(&title, files, columns - columns / 2, height);
    left.into_iter().zip(right).map(|(a, b)| a + &b).collect()
}

fn pad(line: &str, width: usize) -> String {
    let line = fit(line, width);
    let missing = width.saturating_sub(without_styles(&line).width());
    line + &" ".repeat(missing)
}

fn boxed(title: &str, lines: &[String], width: usize, height: usize) -> Vec<String> {
    let frame = |text: &str| paint(AnsiColor::BrightBlack, text);
    let inside = width.saturating_sub(4);
    let title = fit(title, inside.saturating_sub(1));
    let rule = "─".repeat(inside.saturating_sub(title.width() + 1));
    let mut out = vec![format!("{} {} {}", frame("╭─"), paint(AnsiColor::Cyan, &title), frame(&format!("{rule}╮")))];
    for i in 0..height {
        let line = match lines.get(i) {
            Some(_) if i + 1 == height && lines.len() > height => format!("… {} more", lines.len() + 1 - height),
            line => line.cloned().unwrap_or_default(),
        };
        out.push(format!("{} {} {}", frame("│"), pad(&line, inside), frame("│")));
    }
    out.push(frame(&format!("╰{}╯", "─".repeat(width.saturating_sub(2)))));
    out
}

/// One of the two logs, all files or the script, with the names of all four.
fn pane(open: &OpenJob, ui: &Ui, scroll: usize, columns: usize, height: usize) -> Vec<String> {
    let name = |(i, name): (usize, &&str)| {
        if i == ui.pane { heading(name.to_uppercase()) } else { paint(AnsiColor::BrightBlack, name) }
    };
    let title = PANES.iter().enumerate().map(name).collect::<Vec<_>>().join("  ");
    let is_log = ui.pane < FILES;
    if is_log && open.stderr != (ui.pane == STDERR) {
        return vec![title, "Reading…".into()];
    }
    let files = open.outputs.iter().flat_map(|o| o.folder.iter().chain(&o.tree));
    let lines: Vec<&String> = match ui.pane {
        FILES => files.collect(),
        _ if is_log => open.log.lines.iter().collect(),
        _ => open.given.script.iter().collect(),
    };
    // Lines wrap, so count how many of the first ones fill the screen.
    let mut room = height;
    let fits = |line: &&&String| {
        let rows = wrap(line, columns).len();
        let fits = rows <= room;
        room = room.saturating_sub(rows);
        fits
    };
    let first = lines.iter().take_while(fits).count().max(1);
    let top = lines.len().saturating_sub(first);
    ui.log_top.set(top);
    let below = scroll.min(top);

    let mut rows = Vec::new();
    for line in lines.iter().rev().skip(below) {
        if rows.len() >= height {
            break;
        }
        rows.extend(wrap(line, columns).into_iter().rev());
    }
    rows.truncate(height);
    rows.reverse();
    let ended = TerminalStatus::ALL.iter().any(|s| s.as_str() == open.row.state);
    if rows.is_empty() {
        rows.push(if ended { "(empty)" } else { "(nothing yet)" }.into());
    }
    let place = match below {
        _ if is_log && below == top && open.log.cut_off() => "  earlier output: podly cluster logs".into(),
        0 if is_log && !ended => "  following".into(),
        0 => String::new(),
        n if is_log => format!("  {} below, G to follow", count(n as u64, "newer line")),
        n => format!("  {} below", count(n as u64, "more line")),
    };
    rows.insert(0, format!("{title}  {place}"));
    rows
}

/// Break a line at the edge of the screen.
fn wrap(line: &str, columns: usize) -> Vec<String> {
    let (mut rows, mut row, mut used) = (Vec::new(), String::new(), 0);
    for c in line.chars() {
        let width = c.width().unwrap_or(0);
        if used + width > columns {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        used += width;
        row.push(c);
    }
    rows.push(row);
    rows
}

/// Framed charts side by side, in at most `budget` lines if they can be that small.
fn panels(charts: &[Chart<'_>], columns: usize, budget: usize) -> Vec<String> {
    let across = |width: usize| (columns / width).clamp(1, charts.len().max(1));
    // Narrow charts are better than none at all for a machine with many GPUs.
    let fits = |n: &usize| charts.len().div_ceil(*n) * 3 <= budget;
    let across = (across(50)..=across(25)).find(fits).unwrap_or(across(25));
    let height = (budget / charts.len().div_ceil(across).max(1)).saturating_sub(2).clamp(1, 8);
    // All charts share the time axis of the first. It covers the whole past,
    // so it shows a new job in detail and shrinks as the job goes on.
    let recorded = charts.first().and_then(|c| c.past).map_or(0, |p| p.series.len());
    let mut out = Vec::new();
    for group in charts.chunks(across) {
        let mut lines = vec![String::new(); height + 2];
        for (i, chart) in group.iter().enumerate() {
            // The last frame ends at the edge of the screen.
            let width = columns * (i + 1) / across - columns * i / across;
            for (line, part) in lines.iter_mut().zip(panel(chart, width, height, recorded)) {
                line.push_str(&part);
            }
        }
        out.extend(lines);
    }
    out
}

fn panel(chart: &Chart<'_>, width: usize, height: usize, recorded: usize) -> Vec<String> {
    let inside = width.saturating_sub(2);
    let frame = |text: &str| paint(AnsiColor::BrightBlack, text);
    let percent = chart.percent.map_or_else(|| "-".into(), |v| gradient(v, &format!("{v}%")));
    let title = fit(&format!(" {} {percent} {} ", paint(AnsiColor::Cyan, &chart.label), chart.detail), inside - 1);
    let used = without_styles(&title).chars().count();
    let mut out = vec![format!("{}{title}{}", frame("╭─"), frame(&format!("{}╮", "─".repeat(inside - 1 - used))))];

    let axis = if height >= 3 { 4 } else { 0 };
    let cells = inside.saturating_sub(axis);
    // Two readings per cell. Average them until all of the past fits.
    let each = recorded.div_ceil((cells * 2).max(1)).max(1);
    let values = averages(chart.past, cells * 2, each);
    for row in (0..height).rev() {
        let label = match row {
            _ if axis == 0 => "",
            0 => "  0 ",
            _ if row == height - 1 => "100 ",
            _ if row == height / 2 => " 50 ",
            _ => "    ",
        };
        let line: String = values.chunks(2).map(|pair| dots(pair, row, height)).collect();
        let line = gradient(((row + 1) * 100 / height) as u64, &line);
        out.push(format!("{}{line}{}", frame(&format!("│{label}")), frame("│")));
    }
    let seconds = chart.past.map_or(0, |p| p.load.interval_ms * (cells * 2 * each) as u64 / 1000);
    let from = match seconds {
        0 => String::new(),
        1..120 => format!(" {seconds}s ago "),
        _ => format!(" {}m ago ", (seconds + 30) / 60),
    };
    let line = "─".repeat(inside.saturating_sub(from.chars().count() + 7));
    out.push(frame(&format!("╰─{from}{line} now ─╯")));
    out
}

/// The newest readings, with `each` of them averaged into one value.
fn averages(past: Option<Past<'_>>, width: usize, each: usize) -> Vec<Option<u64>> {
    let mut out = vec![None; width];
    let Some(Past { load, series }) = past else { return out };
    // Count from the worker's start, so that a value keeps its readings while
    // it moves to the left. Otherwise the curve would flicker.
    let group = |age: u64| load.count.saturating_sub(age) / each as u64;
    let mut sums = vec![(0, 0); width];
    for (c, age) in series.chars().rev().zip(1..) {
        let back = usize::try_from(group(1) - group(age)).unwrap_or(usize::MAX);
        let Some(slot) = width.checked_sub(back + 1).and_then(|i| sums.get_mut(i)) else { break };
        if let Some(percent) = LoadHistory::decode(c) {
            *slot = (slot.0 + percent, slot.1 + 1);
        }
    }
    for (value, (sum, n)) in out.iter_mut().zip(sums) {
        *value = (sum + n / 2).checked_div(n);
    }
    out
}

/// One line of a braille chart, two values wide, counted from the bottom.
/// Even an idle machine gets a line of dots, unlike one that did not report.
fn dots(pair: &[Option<u64>], row: usize, height: usize) -> char {
    const COLUMNS: [[u32; 4]; 2] = [[0x40, 0x04, 0x02, 0x01], [0x80, 0x20, 0x10, 0x08]];
    let mut code = 0x2800;
    for (value, column) in pair.iter().zip(COLUMNS) {
        let Some(percent) = value else { continue };
        let filled = (percent.min(&100) * height as u64 * 4).div_ceil(100).max(1);
        code += column.iter().zip(row as u64 * 4..).filter(|(_, dot)| *dot < filled).map(|(bit, _)| bit).sum::<u32>();
    }
    char::from_u32(code).unwrap_or(' ')
}

/// A line that is thick up to the current load, in steps of half a character.
fn meter(percent: Option<u64>, width: usize) -> String {
    let Some(percent) = percent else { return format!("{:width$}    -", "") };
    let halves = usize::try_from(percent.min(100)).unwrap_or(100) * width * 2;
    let halves = halves.div_ceil(100);
    let half = if halves % 2 == 1 { "╾" } else { "" };
    let rest = "─".repeat(width - halves.div_ceil(2));
    format!("{}{half}{rest} {:>4}", "━".repeat(halves / 2), format!("{percent}%"))
}

/// From green through yellow to red.
fn gradient(percent: u64, text: &str) -> String {
    const COLORS: [u8; 7] = [35, 71, 107, 143, 179, 173, 167];
    if ink(io::stdout(), AnsiColor::Green).is_plain() {
        return text.into();
    }
    let index = usize::try_from(percent.min(100) * COLORS.len() as u64 / 101).unwrap_or(0);
    let color = COLORS.get(index).map(|c| Ansi256Color(*c).into());
    let style = Style::new().fg_color(color);
    format!("{style}{text}{style:#}")
}

/// Color each meter by its load. This comes after aligning the columns.
fn color_meters(line: &str) -> String {
    let is_meter = |c: char| "━╾─".contains(c);
    let mut out = String::new();
    let mut rest = line;
    while let Some(start) = rest.find(is_meter) {
        let (before, from) = rest.split_at(start);
        let (meter, after) = from.split_at(from.find(|c| !is_meter(c)).unwrap_or(from.len()));
        let (load, track) = meter.split_at(meter.find('─').unwrap_or(meter.len()));
        let percent = load.chars().count() * 100 / meter.chars().count().max(1);
        out.extend([before, &gradient(percent as u64, load), &paint(AnsiColor::BrightBlack, track)]);
        rest = after;
    }
    out + rest
}
