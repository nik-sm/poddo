//! A read-only view of the cluster: all machines and jobs, one machine or one
//! job. A thread reads the mailbox, so a slow share never blocks the keys.
use std::{
    cell::Cell,
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use parking_lot::{Condvar, Mutex};

use super::{
    Hidden, Owner, Scheduling, TaskRow, describe, lost_advice, open_log, output_directory, task_argument, task_row,
    task_rows,
};
use crate::{
    mailbox::{LoadHistory, Mailbox, NodeStatus, TaskResources, effective_node_state},
    output::{plain, screen},
    scheduler::Terminal,
    terminal::{FullScreen, Key},
};

mod log;
mod view;

use log::{Log, Span, Update};

/// Finished and queued jobs in the lists. `podly cluster status --all` shows all.
const FINISHED: usize = 50;
const QUEUED: usize = 100;

#[derive(Default)]
struct Data {
    nodes: Vec<NodeStatus>,
    jobs: Vec<TaskRow>,
    hidden: Hidden,
    /// By execution.
    loads: BTreeMap<String, LoadHistory>,
    /// The job on screen, if it has been read already.
    open: Option<OpenJob>,
    read_at: Option<Instant>,
    error: Option<String>,
    changes: u64,
}

struct OpenJob {
    id: String,
    stderr: bool,
    row: TaskRow,
    gpus: Vec<u32>,
    /// Why it waits, failed or is lost, and what to do.
    notes: Vec<String>,
    given: Arc<Given>,
    outputs: Option<Arc<Outputs>>,
    log: Log,
}

/// What was submitted. It never changes.
#[derive(Default)]
struct Given {
    settings: Vec<(&'static str, String)>,
    script: Vec<String>,
    reserved: TaskResources,
}

/// What a finished job delivered.
struct Outputs {
    total: String,
    tree: Vec<String>,
    folder: Vec<String>,
}

const PANES: [&str; 4] = ["stdout", "stderr", "files", "script"];
const STDERR: usize = 1;
const FILES: usize = 2;

/// The job on screen, which of its streams, and how many lines may be needed.
#[derive(Clone, PartialEq, Eq)]
struct Wanted {
    id: String,
    stderr: bool,
    lines: usize,
}

/// Load in percent, now and over the last minutes, and what 100% stands for.
struct Chart<'a> {
    label: String,
    percent: Option<u64>,
    detail: String,
    past: Option<Past<'a>>,
}

#[derive(Clone, Copy)]
struct Past<'a> {
    load: &'a LoadHistory,
    series: &'a str,
}

fn live(n: &NodeStatus) -> bool {
    matches!(effective_node_state(n), "online" | "stopping" | "draining")
}

impl Data {
    fn past(&self, n: &NodeStatus, series: &str) -> Option<Past<'_>> {
        let load = self.loads.get(&n.instance_id).filter(|_| live(n))?;
        Some(Past { load, series: load.series.get(series)? })
    }

    fn charts(&self, n: &NodeStatus) -> Vec<Chart<'_>> {
        let chart = |label: String, percent: Option<u64>, detail| {
            let past = self.past(n, &label);
            Chart { percent: percent.filter(|_| live(n)), past, label, detail }
        };
        let mut charts = vec![
            chart("CPU".into(), n.cpu_percent, format!("of {} CPUs", n.cpus_total)),
            chart("RAM".into(), n.ram_percent, format!("of {} GB", n.ram_gb_total)),
        ];
        for (id, gpu) in &n.gpu_usage {
            let gib = |mib: Option<u64>| mib.map_or_else(|| "?".into(), |m| format!("{:.1}", m as f64 / 1024.0));
            let detail = format!("{} of {} GB", gib(gpu.vram_mib), gib(gpu.vram_total_mib));
            charts.push(chart(format!("GPU{id}"), gpu.sm_percent, detail));
        }
        charts
    }

    fn refresh(&mut self, new: Reading) {
        let Reading { mut nodes, loads, jobs, hidden } = new;
        // Keep the last report of a worker whose heartbeat is briefly
        // invisible and let its age show the delay.
        for old in std::mem::take(&mut self.nodes) {
            if !nodes.iter().any(|n| n.node == old.node) {
                nodes.push(old);
            }
        }
        nodes.sort_by(|a, b| (!live(a), &a.node).cmp(&(!live(b), &b.node)));
        (self.nodes, self.jobs, self.hidden) = (nodes, jobs, hidden);
        self.loads.retain(|execution, _| self.nodes.iter().any(|n| n.instance_id == *execution));
        self.loads.extend(loads);
    }
}

struct Reading {
    nodes: Vec<NodeStatus>,
    loads: BTreeMap<String, LoadHistory>,
    jobs: Vec<TaskRow>,
    hidden: Hidden,
}

fn read_all(mailbox: &Mailbox, known: Vec<TaskRow>) -> Result<Reading> {
    let nodes = mailbox.scan_nodes()?;
    // A missing chart is no reason to hide everything else.
    let load = |n: &NodeStatus| Some((n.instance_id.clone(), mailbox.read_load(&n.instance_id).ok()??));
    let loads = nodes.iter().filter(|n| live(n)).filter_map(load).collect();
    let (jobs, hidden) = task_rows(mailbox, (QUEUED, FINISHED), known)?;
    Ok(Reading { nodes, loads, jobs, hidden })
}

/// What the reading thread and the screen share.
#[derive(Default)]
struct Shared {
    data: Mutex<Data>,
    wanted: Mutex<Option<Wanted>>,
    changed: Condvar,
}

/// Runs until the program ends. It may hang for as long as the share does.
fn keep_reading(mailbox: &Mailbox, interval: Duration, shared: &Shared) {
    let mut last: Option<Instant> = None;
    loop {
        let wanted = shared.wanted.lock().clone();
        // Show a newly opened job first, then update everything else.
        let mut more = false;
        if let Some(wanted) = &wanted {
            let same = |open: &OpenJob| open.id == wanted.id && open.stderr == wanted.stderr;
            let known = {
                let data = shared.data.lock();
                let open = data.open.as_ref().filter(|open| open.id == wanted.id);
                open.map(|o| (o.given.clone(), o.outputs.clone(), same(o).then(|| o.log.span())))
            };
            let result = read_job(mailbox, wanted, known);
            let mut data = shared.data.lock();
            match result {
                Ok((mut job, update)) => {
                    if let Some(before) = data.open.take().filter(same) {
                        job.log = before.log;
                    }
                    job.log.apply(&update);
                    more = update.more;
                    data.open = Some(job);
                }
                Err(e) => data.error = Some(format!("{e:#}")),
            }
            data.changes += 1;
        }
        if last.is_none_or(|at| at.elapsed() >= interval) {
            last = Some(Instant::now());
            let known = shared.data.lock().jobs.clone();
            let result = read_all(mailbox, known);
            let mut data = shared.data.lock();
            match result {
                Ok(new) => {
                    data.refresh(new);
                    (data.read_at, data.error) = (Some(Instant::now()), None);
                }
                Err(e) => data.error = Some(format!("{e:#}")),
            }
            data.changes += 1;
        }
        let mut now_wanted = shared.wanted.lock();
        if *now_wanted == wanted && !more {
            let mut left = interval.saturating_sub(last.map(|at| at.elapsed()).unwrap_or_default());
            if wanted.is_some() {
                left = left.min(Duration::from_secs(1)); // Workers copy logs this often.
            }
            shared.changed.wait_for(&mut now_wanted, left.max(Duration::from_millis(50)));
        }
    }
}

type Known = (Arc<Given>, Option<Arc<Outputs>>, Option<Span>);

fn read_job(mailbox: &Mailbox, wanted: &Wanted, known: Option<Known>) -> Result<(OpenJob, Update)> {
    let (id, stderr) = (&wanted.id, wanted.stderr);
    let task = mailbox.task(id)?.with_context(|| format!("job `{id}` is gone"))?;
    let row = task_row(mailbox, id)?;
    let (given, mut outputs, span) = match known {
        Some((given, outputs, span)) => (given, outputs, span),
        None => (Arc::new(read_given(mailbox, id)?), None, None),
    };
    let mut notes = Vec::new();
    let mut gpus = mailbox.read_task_status(id)?.map(|s| s.gpus_assigned).unwrap_or_default();
    if task.is_queued()
        && let Some(spec) = mailbox.read_task_spec(id)?
    {
        notes.push(format!("Waiting for a worker ({})", Scheduling::snapshot(mailbox, &spec)?.waiting_for()));
    }
    if let Some(result) = mailbox.read_task_result(id)? {
        notes.extend(result.error.as_ref().map(plain));
        notes.extend(result.output_error.as_ref().filter(|e| result.error.as_ref() != Some(*e)).map(plain));
        if let Some(folder) = &result.local_artifacts_dir {
            notes.push(format!("Its files are still on {} in {}", result.node, plain(folder)));
        }
        if row.state == "crashed" {
            notes.push(format!("Submit it again with `podly cluster resubmit {}`", task_argument(id)));
        }
        if outputs.is_none() {
            let (total, mut tree) = describe::outputs(&result);
            tree.extend(result.warnings.iter().map(|s| format!("Warning: {}", plain(s))));
            let folder = output_directory(mailbox, id).map(|dir| format!("In {}", dir.display()));
            outputs = Some(Arc::new(Outputs { total, tree, folder: folder.into_iter().collect() }));
        }
        gpus = result.gpus_assigned;
    } else if row.state == "lost"
        && let Some(claim) = mailbox.read_claim(id)?
    {
        notes.push(format!("Lost contact: {}", Owner::of(mailbox, &claim).describe(&claim.node)));
        notes.push(lost_advice(&claim.node));
    }
    let name = if stderr { "stderr.log" } else { "stdout.log" };
    let published = matches!(task.result, Some(Terminal::Published(_)));
    // Before the script starts there is no log.
    let update = open_log(mailbox, id, name, published)
        .and_then(|file| Update::read(file, span, wanted.lines))
        .unwrap_or_default();
    Ok((OpenJob { id: id.clone(), stderr, row, gpus, notes, given, outputs, log: Log::default() }, update))
}

fn read_given(mailbox: &Mailbox, id: &str) -> Result<Given> {
    let spec = mailbox.read_task_spec(id)?.context("task.json is not visible yet")?;
    let (script, inputs) = describe::submitted(mailbox, id);
    let lines = script.lines().map(|line| plain(line.replace('\t', "    "))).collect();
    Ok(Given { settings: describe::settings(&spec, &script, &inputs), script: lines, reserved: spec.resources })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Node(String),
    Job(String),
}

/// One level on the way from the overview to a job.
#[derive(Default)]
struct Level {
    /// None for the overview.
    item: Option<Item>,
    /// The selected line. It stays on its item when the list changes.
    index: usize,
    selected: Option<Item>,
    /// Lines between the end of the log and the bottom of the screen. At 0
    /// the log follows its job, and at the maximum it stays at the start.
    scroll: usize,
    /// The log has the whole screen.
    full: bool,
}

struct Ui {
    levels: Vec<Level>,
    /// Which of PANES a job shows.
    pane: usize,
    quit: bool,
    /// The scroll position that shows the first line, noted while drawing.
    log_top: Cell<usize>,
    /// Lines of the open log that this view has taken into account.
    seen: Option<(String, bool, u64)>,
}

impl Default for Ui {
    fn default() -> Self {
        Self { levels: vec![Level::default()], pane: 0, quit: false, log_top: Cell::new(0), seen: None }
    }
}

impl Ui {
    fn items(data: &Data, item: Option<&Item>) -> Vec<Item> {
        let jobs = |node: Option<&String>| {
            let here = data.jobs.iter().filter(move |j| node.is_none_or(|n| *n == j.node));
            here.map(|j| Item::Job(j.task_id.clone())).collect::<Vec<_>>()
        };
        match item {
            None => data.nodes.iter().map(|n| Item::Node(n.node.clone())).chain(jobs(None)).collect(),
            Some(Item::Node(node)) => jobs(Some(node)),
            Some(Item::Job(_)) => Vec::new(),
        }
    }

    /// Find the selected item again after the lists have changed.
    fn follow(&mut self, data: &Data) {
        for level in &mut self.levels {
            let items = Self::items(data, level.item.as_ref());
            let found = level.selected.as_ref().and_then(|s| items.iter().position(|i| i == s));
            level.index = found.unwrap_or(level.index).min(items.len().saturating_sub(1));
            level.selected = items.get(level.index).cloned();
        }
        let Some(open) = &data.open else { return };
        let now = (open.id.clone(), open.stderr, open.log.added);
        if let (Some(level), Some((id, stderr, added))) = (self.levels.last_mut(), &self.seen)
            && (id, *stderr) == (&now.0, now.1)
            && level.scroll > 0
            && self.pane < FILES
        {
            // Keep the text in place while new lines arrive below it.
            let new = usize::try_from(now.2.saturating_sub(*added)).unwrap_or(0);
            level.scroll = level.scroll.saturating_add(new);
        }
        self.seen = Some(now);
    }

    fn press(&mut self, key: Key, data: &Data, page: usize) {
        match key {
            Key::Quit => self.quit = true,
            Key::Back if self.levels.last().is_some_and(|l| l.full) => {
                self.levels.iter_mut().for_each(|level| level.full = false);
            }
            Key::Back if self.levels.len() > 1 => drop(self.levels.pop()),
            Key::Back => {}
            _ => self.move_or_open(key, data, page),
        }
        self.follow(data);
    }

    fn move_or_open(&mut self, key: Key, data: &Data, page: usize) {
        let Some(level) = self.levels.last_mut() else { return };
        if matches!(level.item, Some(Item::Job(_))) {
            let top = self.log_top.get();
            let now = level.scroll.min(top);
            level.scroll = match key {
                Key::Up => now + 1,
                Key::Down => now.saturating_sub(1),
                Key::PageUp => now + page,
                Key::PageDown => now.saturating_sub(page),
                Key::Top => usize::MAX,
                Key::Bottom => 0,
                Key::Open => {
                    level.full = true;
                    now
                }
                Key::Tab => {
                    self.pane = (self.pane + 1) % PANES.len();
                    // Logs open at their end and the others at their start.
                    if self.pane < FILES { 0 } else { usize::MAX }
                }
                _ => now,
            };
            if !matches!(key, Key::Top | Key::Tab) {
                level.scroll = level.scroll.min(top);
            }
            return;
        }
        let items = Self::items(data, level.item.as_ref());
        let jobs_start = items.iter().position(|i| matches!(i, Item::Job(_))).unwrap_or(0);
        level.index = match key {
            Key::Up => level.index.saturating_sub(1),
            Key::Down => level.index + 1,
            Key::PageUp => level.index.saturating_sub(page),
            Key::PageDown => level.index + page,
            Key::Top => 0,
            Key::Bottom => usize::MAX,
            Key::Tab => jobs_start * usize::from(level.index < jobs_start),
            _ => {
                if let Some(item) = level.selected.clone() {
                    self.pane = 0;
                    self.levels.push(Level { item: Some(item), ..Level::default() });
                }
                return;
            }
        }
        .min(items.len().saturating_sub(1));
        level.selected = items.get(level.index).cloned();
    }

    fn wanted(&self) -> Option<Wanted> {
        let level = self.levels.last()?;
        let Some(Item::Job(id)) = &level.item else { return None };
        // Stay ahead, in large steps so that few keys cause a new read.
        let scroll = if self.pane < FILES { level.scroll } else { 0 };
        let lines = scroll.saturating_add(700).checked_next_power_of_two().unwrap_or(usize::MAX);
        Some(Wanted { id: id.clone(), stderr: self.pane == STDERR, lines })
    }
}

pub fn cluster_dashboard(mailbox: Mailbox, interval: u64, stop: &AtomicBool) -> Result<()> {
    let terminal = FullScreen::open()?;
    let interval = Duration::from_secs(interval.max(1));
    let shared = Arc::new(Shared::default());
    let reader = Arc::clone(&shared);
    // Never joined. It might be waiting for a share that does not answer.
    thread::Builder::new().spawn(move || keep_reading(&mailbox, interval, &reader))?;

    let mut ui = Ui::default();
    let mut drawn = None;
    while !stop.load(Ordering::Relaxed) && !ui.quit {
        let size = screen().unwrap_or((0, 0));
        {
            let data = shared.data.lock();
            // Without any data this is more likely a wrong path than an outage.
            if let (None, Some(error)) = (data.read_at, &data.error) {
                bail!("{error}");
            }
            let seconds = data.read_at.map_or(0, |at| at.elapsed().as_secs());
            let now = (data.changes, seconds, size);
            if drawn != Some(now) {
                ui.follow(&data);
                let frame = view::frame(&data, &ui, size, interval);
                drop(data);
                terminal.draw(&frame)?;
                drawn = Some(now);
            }
        }
        let Some(keys) = terminal.keys(100) else { break };
        if !keys.is_empty() {
            let data = shared.data.lock();
            for key in keys {
                ui.press(key, &data, size.1 / 2);
            }
            drawn = None;
        }
        let mut wanted = shared.wanted.lock();
        if *wanted != ui.wanted() {
            *wanted = ui.wanted();
            shared.changed.notify_one();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mailbox::{GpuUsage, TaskUsage, now_utc_rfc3339};

    fn job(id: usize, node: &str, state: &str) -> TaskRow {
        TaskRow {
            task_id: format!("job{id}"),
            name: "train".into(),
            state: state.into(),
            node: node.into(),
            elapsed_sec: 5,
            exit_code: None,
            summary: "ok".into(),
        }
    }

    fn machine(name: &str, gpus: u32) -> NodeStatus {
        let gpu = GpuUsage { sm_percent: Some(100), vram_mib: Some(2048), vram_total_mib: None };
        NodeStatus {
            node: name.into(),
            instance_id: name.into(),
            state: "online".into(),
            heartbeat_utc: now_utc_rfc3339(),
            cpus_total: 8,
            cpu_percent: Some(50),
            gpus_total: gpus,
            gpu_usage: (0..gpus).map(|id| (id, gpu.clone())).collect(),
            task_usage: BTreeMap::from([("job0".into(), TaskUsage { gpus: vec![0], ..TaskUsage::default() })]),
            ..NodeStatus::default()
        }
    }

    fn data(machines: usize, jobs: usize, gpus: u32) -> Data {
        let mut data = Data { read_at: Some(Instant::now()), ..Data::default() };
        let nodes: Vec<_> = (0..machines).map(|i| machine(&format!("oak{i:03}"), gpus)).collect();
        let mut load = LoadHistory { count: 1000, interval_ms: 2000, ..LoadHistory::default() };
        load.series.insert("CPU".into(), "I".repeat(200)); // 50%
        load.series.insert("GPU0".into(), format!("{}{}", " ".repeat(100), "b".repeat(200)));
        load.series.insert("job0/CPU".into(), "0".repeat(20));
        let loads = nodes.iter().map(|n| (n.instance_id.clone(), load.clone())).collect();
        let jobs = (0..jobs).map(|i| job(i, "oak000", "running")).collect();
        data.refresh(Reading { nodes, loads, jobs, hidden: Hidden { queued: 0, finished: 7 } });
        let mut log = Log::default();
        log.lines = (0..500).map(|i| format!("line {i} {}", "x".repeat(i % 300))).collect();
        let settings = (0..12).map(|i| ("Name", format!("setting {i} {}", "y".repeat(i * 9)))).collect();
        let script = (0..90).map(|i| format!("command {i}")).collect();
        let given = Arc::new(Given { settings, script, reserved: TaskResources::default() });
        let tree = (0..200).map(|i| format!("file {i}")).collect();
        let outputs = Some(Arc::new(Outputs { total: "200 files".into(), tree, folder: vec!["In /mb".into()] }));
        let row = job(0, "oak000", "running");
        let (id, notes) = ("job0".into(), vec!["why".into()]);
        data.open = Some(OpenJob { id, stderr: false, row, gpus: vec![], notes, given, outputs, log });
        data
    }

    fn text(data: &Data, ui: &Ui, size: (usize, usize)) -> String {
        let lines = view::frame(data, ui, size, Duration::from_secs(2));
        assert!(lines.len() <= size.1, "{size:?}");
        for line in &lines {
            assert!(size.0 < 100 || view::without_styles(line).chars().count() <= size.0, "{size:?} {line}");
        }
        view::without_styles(&lines.join("\n"))
    }

    #[test]
    fn every_view_fits_and_keeps_the_selection_visible() {
        for size in [(100, 30), (120, 40), (300, 90)] {
            for (machines, jobs, gpus) in [(1, 1, 0), (2, 70, 1), (150, 70, 8), (150, 1, 16)] {
                let data = data(machines, jobs, gpus);
                let mut ui = Ui::default();
                ui.follow(&data);
                assert!(text(&data, &ui, size).contains("› oak000"));
                ui.press(Key::Tab, &data, 10);
                assert!(text(&data, &ui, size).contains("› job0"));
                ui.press(Key::Bottom, &data, 10);
                let last = format!("› job{} ", jobs - 1);
                assert!(text(&data, &ui, size).contains(&last));
                ui.press(Key::Top, &data, 10);
                ui.press(Key::Open, &data, 10);
                assert!(text(&data, &ui, size).contains("› job0"), "{}", text(&data, &ui, size));
                ui.press(Key::Open, &data, 10);
                assert!(ui.wanted().is_some_and(|w| w.id == "job0" && !w.stderr));
                assert!(text(&data, &ui, size).contains("line 499"));
                ui.press(Key::PageUp, &data, 10);
                assert!(text(&data, &ui, size).contains("10 newer lines"));
                ui.press(Key::Top, &data, 10);
                assert!(text(&data, &ui, size).contains("line 0 "));
                assert_eq!(ui.wanted().unwrap().lines, usize::MAX);
                ui.press(Key::Open, &data, 10);
                let full = text(&data, &ui, size);
                assert!(full.starts_with("Podly › oak000 › job0 › stdout  "), "{full}");
                assert!(full.contains("line 0 ") && full.contains("line 15 ") && !full.contains("CPU"), "{full}");
                ui.press(Key::Down, &data, 10);
                assert!(!text(&data, &ui, size).contains("line 0 "));
                (0..2).for_each(|_| ui.press(Key::Tab, &data, 10));
                let files = text(&data, &ui, size);
                assert!(files.contains("In /mb") && files.contains("file 15"), "{files}");
                ui.press(Key::Bottom, &data, 10);
                assert!(text(&data, &ui, size).contains("file 199"));
                ui.press(Key::Tab, &data, 10);
                assert!(text(&data, &ui, size).contains("command 0"));
                (0..4).for_each(|_| ui.press(Key::Back, &data, 10));
                assert!(ui.levels.len() == 1 && ui.wanted().is_none() && !ui.quit);
            }
        }
        assert!(text(&data(1, 1, 0), &Ui::default(), (80, 24)).contains("Zoom out"));
    }

    #[test]
    fn the_selection_stays_on_its_job_when_the_list_changes() {
        let mut data = data(1, 5, 0);
        let mut ui = Ui::default();
        (0..3).for_each(|_| ui.press(Key::Down, &data, 10));
        assert_eq!(ui.levels.last().unwrap().selected, Some(Item::Job("job2".into())));
        data.jobs.remove(0);
        data.jobs.insert(0, job(8, "-", "queued"));
        data.jobs.insert(0, job(9, "-", "queued"));
        ui.follow(&data);
        assert!(text(&data, &ui, (100, 30)).contains("› job2"));
        data.jobs.clear();
        ui.follow(&data);
        assert!(text(&data, &ui, (100, 30)).contains("› oak000"));
    }

    #[test]
    fn old_or_missing_readings_are_not_shown_as_idle() {
        let mut data = data(2, 1, 1);
        let shown = text(&data, &Ui::default(), (100, 30));
        assert!(shown.contains("━╾────  50%"), "{shown}");
        assert!(shown.contains("━━ 100%  0 CPUs 0 GB 0 GPUs"), "{shown}");
        let mut ui = Ui::default();
        ui.follow(&data);
        ui.press(Key::Open, &data, 10);
        let machine = text(&data, &ui, (100, 30));
        // Half of the frame is filled, except where nothing was reported.
        assert!(machine.contains("│ 50 ") && machine.contains("⣿⣿⣿⣿│") && machine.contains("ago"), "{machine}");
        assert!(!machine.contains("│100 ⣿"), "{machine}");
        // RAM was never reported.
        assert!(shown.contains("         -  "), "{shown}");
        data.nodes.iter_mut().for_each(|n| n.state = "offline".into());
        assert!(!text(&data, &Ui::default(), (100, 30)).contains("50%"));
        data.read_at = Instant::now().checked_sub(Duration::from_secs(60));
        assert!(text(&data, &Ui::default(), (100, 30)).contains("data from 1m00s ago (no answer)"));
    }

    #[test]
    fn a_log_stays_in_place_while_somebody_reads_it() {
        let mut data = data(1, 1, 0);
        let mut ui = Ui::default();
        [Key::Down, Key::Open].into_iter().for_each(|key| ui.press(key, &data, 10));
        let add = |data: &mut Data, i: usize| {
            let log = &mut data.open.as_mut().unwrap().log;
            log.lines.push_back(format!("new {i}"));
            log.added += 1;
        };
        let shown = |data: &Data, ui: &mut Ui| {
            ui.follow(data);
            text(data, ui, (100, 30))
        };
        add(&mut data, 0);
        assert!(shown(&data, &mut ui).contains("new 0"));
        ui.press(Key::PageUp, &data, 10);
        let before = shown(&data, &mut ui);
        (1..5).for_each(|i| add(&mut data, i));
        let after = shown(&data, &mut ui);
        let text = |s: &str| s.lines().filter(|l| l.starts_with("line")).map(Into::into).collect::<Vec<String>>();
        assert!(!text(&before).is_empty() && text(&before) == text(&after) && after.contains("14 newer lines"));
        ui.press(Key::Bottom, &data, 10);
        assert!(shown(&data, &mut ui).contains("new 4"));
    }
}
