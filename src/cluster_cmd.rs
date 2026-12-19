use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, IsTerminal, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::Args;
use serde::Serialize;

use crate::{
    config::resolve_submit_defaults,
    mailbox::{
        CancelOutcome, Mailbox, NodeStatus, TaskResources, TaskResult, TaskSpec, TaskStatus, TerminalStatus,
        effective_node_state, heartbeat_age_sec, join_u32, node_matches_static, now_utc_rfc3339, read_json,
        validate_id, validate_task_spec,
    },
    output::{heading, kv, kv_join, kv_opt, kv_state, print_json, print_table, state_style, stderr_state_style},
};

pub const DEFAULT_DEAD_SEC: u64 = 180;

#[derive(Debug, Clone, Default, Args)]
#[command(group(clap::ArgGroup::new("source").required(true).args(["cmd", "script"])))]
pub struct SubmitArgs {
    /// JSON task specification file (optional; CLI flags override fields in the JSON)
    #[arg(long, value_name = "FILE", help_heading = "Task Input")]
    pub spec: Option<PathBuf>,
    /// Inline bash command to run as run.sh
    #[arg(long, value_name = "SHELL_CMD", help_heading = "Task Input")]
    pub cmd: Option<String>,
    /// Path to a shell script to run as run.sh
    #[arg(value_name = "SCRIPT", help_heading = "Task Input")]
    pub script: Option<PathBuf>,
    /// Human-readable task name (default: script filename or `task`)
    #[arg(long, value_name = "NAME", help_heading = "Task Input")]
    pub name: Option<String>,
    /// Local file or directory copied into ./input/<basename> (basename flattened; repeatable)
    #[arg(long = "input", value_name = "PATH", help_heading = "Task Input")]
    pub inputs: Vec<PathBuf>,
    /// Extra environment variable KEY=VALUE for run.sh (repeatable)
    #[arg(short = 'e', long = "env", value_name = "KEY=VALUE", help_heading = "Task Input")]
    pub envs: Vec<String>,
    /// Pin task to a specific worker node
    #[arg(long, value_name = "NODE", help_heading = "Resources & Placement")]
    pub node: Option<String>,
    /// Logical CPUs to reserve on the worker (default: 1)
    #[arg(long, value_name = "N", help_heading = "Resources & Placement")]
    pub cpus: Option<u32>,
    /// RAM in GB to reserve on the worker (default: 4)
    #[arg(long, value_name = "GB", help_heading = "Resources & Placement")]
    pub ram_gb: Option<u64>,
    /// Number of exclusive GPUs to reserve on the worker (default: 0)
    #[arg(long, value_name = "N", help_heading = "Resources & Placement")]
    pub gpus: Option<u32>,
    /// Local scratch disk space in GB to reserve on the worker (default: 1)
    #[arg(long, value_name = "GB", help_heading = "Resources & Placement")]
    pub disk_gb: Option<u64>,
    /// Require exclusive access to the worker node (no concurrent tasks)
    #[arg(long, help_heading = "Resources & Placement")]
    pub exclusive: bool,
    /// Required node capability tag (repeatable)
    #[arg(long = "tag", value_name = "TAG", help_heading = "Resources & Placement")]
    pub tags: Vec<String>,
    /// Relative path under /shared-data to cache locally before running (repeatable)
    #[arg(long, value_name = "REL_PATH", help_heading = "Data & Timeouts")]
    pub shared_data: Vec<String>,
    /// Relative path required in ./output/ for success (repeatable)
    #[arg(long = "require-output", value_name = "REL_PATH", help_heading = "Data & Timeouts")]
    pub required_files: Vec<String>,
    /// Maximum total runtime in seconds before killing the task (default: 14400)
    #[arg(long, value_name = "SEC", help_heading = "Data & Timeouts")]
    pub wall_sec: Option<u64>,
    /// Kill if no stdout/stderr, ./output/ change, or ./tmp/heartbeat touch for N sec (0 disables; default: 1800)
    #[arg(long, value_name = "SEC", help_heading = "Data & Timeouts")]
    pub idle_sec: Option<u64>,
    /// Validate task and matching nodes without enqueuing
    #[arg(long, conflicts_with = "wait", help_heading = "Execution & Output")]
    pub dry_run: bool,
    /// Submit even if no currently online node matches
    #[arg(long, help_heading = "Execution & Output")]
    pub force: bool,
    /// Block until the task finishes (exit 0 ok, 1 failed/timeout, 2 worker dead/canceled, 124 wait timeout)
    #[arg(long, help_heading = "Execution & Output")]
    pub wait: bool,
    /// Stop waiting after SEC seconds without canceling the task
    #[arg(long, requires = "wait", value_name = "SEC")]
    pub timeout: Option<u64>,
    /// Print only the task ID
    #[arg(short = 'q', long, conflicts_with_all = ["wait", "json", "dry_run"], help_heading = "Execution & Output")]
    pub quiet: bool,
    /// Emit structured JSON output
    #[arg(long, help_heading = "Execution & Output")]
    pub json: bool,
}

#[derive(Debug, Clone)]
pub struct WaitOptions {
    pub any: bool,
    pub timeout_sec: Option<u64>,
    pub visibility_timeout: Option<Duration>,
    pub poll_interval: Duration,
    pub dead_after: Duration,
    pub starting_stuck_after: Duration,
    pub json: bool,
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            any: false,
            timeout_sec: None,
            visibility_timeout: Some(Duration::from_secs(60)),
            poll_interval: Duration::from_secs(1),
            dead_after: Duration::from_secs(DEFAULT_DEAD_SEC),
            starting_stuck_after: Duration::from_secs(30),
            json: false,
        }
    }
}

pub fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn format_gb(gb: u64) -> String {
    if gb >= 1024 { format!("{:.1}T", gb as f64 / 1024.0) } else { format!("{gb}G") }
}

fn mode_str(exclusive: bool) -> &'static str {
    if exclusive { "exclusive" } else { "shared" }
}

fn fmt_exit_code(code: Option<i32>) -> String {
    code.map_or_else(|| "-".into(), |c| c.to_string())
}

fn age_u64(utc: &str, fallback: u64) -> u64 {
    heartbeat_age_sec(utc).and_then(|v| u64::try_from(v).ok()).unwrap_or(fallback)
}

fn print_stderr_tail(header: &str, indent: &str, tail: &str) {
    if !tail.trim().is_empty() {
        println!("{header}");
        for line in tail.lines() {
            println!("{indent}{line}");
        }
    }
}

fn print_submit_summary(header_line: &str, spec: &TaskSpec, matching: &[String], next: Option<&str>) {
    let r = &spec.resources;
    let tags = if r.require_tags.is_empty() { "-".into() } else { r.require_tags.join(",") };
    let nodes = if matching.is_empty() { "none (--force)".into() } else { matching.join(", ") };
    let style = heading();
    println!("{style}{header_line}{style:#}");
    println!("  reqs:   cpus={} ram={}G gpus={} mode={} tags={tags}", r.cpus, r.ram_gb, r.gpus, mode_str(r.exclusive),);
    println!("  match:  {nodes} ({} online node(s))", matching.len());
    if let Some(cmd) = next {
        println!("  next:   {cmd}");
    }
}

pub fn cluster_nodes(mailbox: &Mailbox, as_json: bool) -> Result<()> {
    let nodes = mailbox.list_nodes();
    if as_json {
        #[derive(Serialize)]
        struct NodeView<'a> {
            #[serde(flatten)]
            node: &'a NodeStatus,
            effective_state: &'static str,
            age_sec: Option<i64>,
        }
        let views: Vec<NodeView<'_>> = nodes
            .iter()
            .map(|n| NodeView {
                node: n,
                effective_state: effective_node_state(n),
                age_sec: heartbeat_age_sec(&n.heartbeat_utc),
            })
            .collect();
        return print_json(&views);
    }
    if nodes.is_empty() {
        println!("no worker nodes registered in {}", mailbox.root().display());
        return Ok(());
    }
    let rows: Vec<_> = nodes
        .into_iter()
        .map(|n| {
            let gpus = if n.gpus_total == 0 { "-".into() } else { format!("{}/{}", n.gpus_free.len(), n.gpus_total) };
            let exclusive = if n.exclusive_task.is_some() { "*" } else { "" };
            let seen = match heartbeat_age_sec(&n.heartbeat_utc) {
                Some(s) => format!("{}s ago", s.max(0)),
                None => "?".into(),
            };
            let scratch = match n.scratch_total_gb {
                Some(cap) => format!("{}/{}", format_gb(n.scratch_free_gb), format_gb(cap)),
                None => format_gb(n.scratch_free_gb),
            };
            let state = effective_node_state(&n);
            [
                n.node,
                state.into(),
                format!("{}/{}", n.cpus_free, n.cpus_total),
                format!("{}/{}G", n.ram_gb_free, n.ram_gb_total),
                gpus,
                scratch,
                format!("{}{exclusive}", n.running_tasks.len()),
                n.tags.join(","),
                seen,
            ]
        })
        .collect();
    print_table(["NODE", "STATE", "CPUS", "RAM", "GPUS", "SCRATCH", "TASKS", "TAGS", "SEEN"], &rows);
    Ok(())
}

/// Priority: CLI args > `--spec` JSON > local `.poddo/cluster_config.toml` > defaults.
pub fn cluster_submit(mailbox: &Mailbox, cwd: &Path, args: SubmitArgs) -> Result<i32> {
    let mut spec = if let Some(ref sp) = args.spec {
        read_json::<TaskSpec>(sp)?
    } else {
        let mut s = resolve_submit_defaults(cwd)?;
        if let Some(stem) = args.script.as_ref().and_then(|p| p.file_stem()) {
            s.name = stem.to_string_lossy().into_owned();
        }
        s
    };
    let run_sh_bytes = if let Some(ref cmd_str) = args.cmd {
        format!("#!/usr/bin/env bash\nset -euo pipefail\n{cmd_str}\n").into_bytes()
    } else if let Some(ref script_path) = args.script {
        fs::read(script_path).with_context(|| format!("read script {}", script_path.display()))?
    } else {
        bail!("provide a task script (`./run.sh`) or `--cmd '...'`");
    };

    spec.name = args.name.unwrap_or(spec.name);
    if spec.name.is_empty() {
        spec.name = "task".into();
    }
    spec.target_node = args.node.or(spec.target_node);
    spec.resources.cpus = args.cpus.unwrap_or(spec.resources.cpus);
    spec.resources.ram_gb = args.ram_gb.unwrap_or(spec.resources.ram_gb);
    spec.resources.gpus = args.gpus.unwrap_or(spec.resources.gpus);
    spec.resources.disk_gb = args.disk_gb.unwrap_or(spec.resources.disk_gb);
    spec.resources.exclusive |= args.exclusive;
    if !args.tags.is_empty() {
        spec.resources.require_tags = args.tags;
    }
    spec.timeouts.wall_sec = args.wall_sec.unwrap_or(spec.timeouts.wall_sec);
    spec.timeouts.idle_sec = args.idle_sec.unwrap_or(spec.timeouts.idle_sec);
    spec.shared_data.extend(args.shared_data);
    spec.outputs.required_files.extend(args.required_files);
    for pair in args.envs {
        let Some((k, v)) = pair.split_once('=') else {
            bail!("--env expects KEY=VALUE, got `{pair}`");
        };
        spec.env.insert(k.into(), v.into());
    }
    let mut input_pairs = Vec::new();
    let mut basenames = BTreeSet::new();
    for src in &args.inputs {
        let fname = src.file_name().with_context(|| format!("invalid --input path {}", src.display()))?;
        if !src.is_file() && !src.is_dir() {
            bail!("--input must name an existing file or directory: {}", src.display());
        }
        if !basenames.insert(fname) {
            bail!("duplicate --input basename: {}", fname.to_string_lossy());
        }
        input_pairs.push((src.clone(), PathBuf::from(fname)));
    }

    validate_task_spec(&spec)?;

    let (mut matching, mut mismatches) = (Vec::new(), Vec::new());
    for n in mailbox.list_nodes().into_iter().filter(|n| effective_node_state(n) == "online") {
        match node_matches_static(&n, &spec) {
            Ok(()) => matching.push(n.node),
            Err(reason) => mismatches.push(format!("  - {}: {reason}", n.node)),
        }
    }
    if !args.force && matching.is_empty() {
        if mismatches.is_empty() {
            bail!(
                "no online worker nodes found in {} (register a worker or pass --force to queue anyway)",
                mailbox.root().display()
            );
        }
        bail!(
            "no online worker node can satisfy task `{}` (pass --force to queue anyway):\n{}",
            spec.name,
            mismatches.join("\n")
        );
    }

    if args.dry_run {
        if !spec.task_id.is_empty() {
            mailbox.check_task_id_available(&spec.task_id)?;
        }
        if args.json {
            #[derive(Serialize)]
            struct DryRun<'a> {
                dry_run: bool,
                spec: &'a TaskSpec,
                matching_nodes: &'a [String],
            }
            print_json(&DryRun { dry_run: true, spec: &spec, matching_nodes: &matching })?;
        } else {
            print_submit_summary(&format!("dry-run ok ({})", spec.name), &spec, &matching, None);
        }
        return Ok(0);
    }

    let task_id = mailbox.submit_task(&spec, &run_sh_bytes, &input_pairs)?;
    if args.wait {
        if !args.quiet && !args.json {
            eprintln!("submitted {task_id} ({}); waiting...", spec.name);
        }
        return cluster_wait(
            mailbox,
            std::slice::from_ref(&task_id),
            WaitOptions {
                json: args.json,
                timeout_sec: args.timeout,
                visibility_timeout: None,
                ..WaitOptions::default()
            },
        );
    }

    if args.json {
        #[derive(Serialize)]
        struct Submitted<'a> {
            task_id: &'a str,
            name: &'a str,
            matching_nodes: &'a [String],
        }
        print_json(&Submitted { task_id: &task_id, name: &spec.name, matching_nodes: &matching })?;
    } else if args.quiet {
        println!("{task_id}");
    } else {
        print_submit_summary(
            &format!("submitted {task_id} ({})", spec.name),
            &spec,
            &matching,
            Some(&format!("poddo cluster wait {task_id}")),
        );
    }
    Ok(0)
}

#[derive(Debug, Serialize)]
struct TaskRow {
    task_id: String,
    name: String,
    state: String,
    node: String,
    elapsed_sec: u64,
    exit_code: Option<i32>,
    summary: String,
}

fn resource_summary(r: &TaskResources) -> String {
    let mode = mode_str(r.exclusive);
    if r.gpus > 0 {
        format!("{}c/{}G {} gpu ({mode})", r.cpus, r.ram_gb, r.gpus)
    } else {
        format!("{}c/{}G ({mode})", r.cpus, r.ram_gb)
    }
}

pub fn cluster_status(mailbox: &Mailbox, task_id: Option<&str>, show_all: bool, as_json: bool) -> Result<()> {
    if let Some(id) = task_id {
        return show_task_detail(mailbox, id, as_json);
    }

    let (mut active, mut finished) = (Vec::new(), Vec::new());
    let active_row = |id: String, spec: Option<TaskSpec>, state: String, node: String, elapsed_sec: u64| {
        let summary = spec.as_ref().map(|s| resource_summary(&s.resources)).unwrap_or_default();
        let name = spec.map_or_else(|| id.clone(), |s| s.name);
        TaskRow { task_id: id, name, state, node, elapsed_sec, exit_code: None, summary }
    };
    for id in mailbox.list_queued_ids() {
        let spec = mailbox.read_task_spec(&id)?;
        let elapsed = spec.as_ref().map_or(0, |s| age_u64(&s.submitted_utc, 0));
        active.push(active_row(id, spec, "queued".into(), "-".into(), elapsed));
    }

    for id in mailbox.list_task_ids() {
        if let Some(res) = mailbox.read_task_result(&id)? {
            let summary = if res.status.is_ok() {
                format!("{} output file(s)", res.output_files.len())
            } else {
                res.error.unwrap_or_else(|| res.status.as_str().into())
            };
            finished.push(TaskRow {
                task_id: id,
                name: res.name,
                state: res.status.as_str().into(),
                node: res.node,
                elapsed_sec: res.wall_sec,
                exit_code: res.exit_code,
                summary,
            });
        } else {
            let spec = mailbox.read_task_spec(&id)?;
            let (state, node, elapsed) = match mailbox.read_task_status(&id)? {
                Some(s) => (s.phase, s.node, age_u64(&s.started_utc, s.elapsed_sec)),
                None => ("starting".into(), "-".into(), 0),
            };
            active.push(active_row(id, spec, state, node, elapsed));
        }
    }

    finished.reverse();
    let hidden = if show_all { 0 } else { finished.len().saturating_sub(10) };
    if hidden > 0 {
        finished.truncate(10);
    }
    active.extend(finished);

    if as_json {
        return print_json(&active);
    }
    if active.is_empty() {
        println!("no tasks in {}", mailbox.root().display());
        return Ok(());
    }
    let table: Vec<_> = active
        .into_iter()
        .map(|r| {
            let elapsed = format_duration(r.elapsed_sec);
            [r.task_id, r.name, r.state, r.node, elapsed, fmt_exit_code(r.exit_code), r.summary]
        })
        .collect();
    print_table(["ID", "NAME", "STATE", "NODE", "ELAPSED", "EXIT", "SUMMARY"], &table);
    if hidden > 0 {
        println!("\n({hidden} older finished task(s) hidden; pass --all to view)");
    }
    Ok(())
}

fn show_task_detail(mailbox: &Mailbox, id: &str, as_json: bool) -> Result<()> {
    let spec = mailbox.read_task_spec(id)?;
    let status = mailbox.read_task_status(id)?;
    let result = mailbox.read_task_result(id)?;
    let queued = mailbox.queued_task_dir(id).is_dir();
    if spec.is_none() && status.is_none() && result.is_none() && !queued {
        bail!("task `{id}` not found");
    }
    if as_json {
        #[derive(Serialize)]
        struct Detail {
            task_id: String,
            queued: bool,
            spec: Option<TaskSpec>,
            status: Option<TaskStatus>,
            result: Option<TaskResult>,
        }
        return print_json(&Detail { task_id: id.into(), queued, spec, status, result });
    }

    let style = heading();
    println!("{style}Task {id}{style:#}");
    if let Some(ref s) = spec {
        kv("Name", &s.name);
        let r = &s.resources;
        kv(
            "Resources",
            format_args!(
                "cpus={} ram={}G gpus={} disk={}G mode={}",
                r.cpus,
                r.ram_gb,
                r.gpus,
                r.disk_gb,
                mode_str(r.exclusive)
            ),
        );
        kv_join("Tags", &r.require_tags, ", ");
        kv("Submitted", &s.submitted_utc);
    }
    if let Some(ref r) = result {
        kv_state("State", r.status.as_str());
        kv("Node", &r.node);
        kv("Exit code", fmt_exit_code(r.exit_code));
        kv("Wall time", format_duration(r.wall_sec));
        kv_opt("GPUs", (!r.gpus_assigned.is_empty()).then(|| join_u32(&r.gpus_assigned)));
        kv_opt("Error", r.error.as_deref());
        kv("Output dir", mailbox.task_dir(id).join("output").display());
        kv_join("Output files", &r.output_files, ", ");
        kv_join("Oversized files", &r.omitted_large_files, ", ");
        kv_opt("Local artifacts", r.local_artifacts_dir.as_deref().map(|art| format!("{}:{art}", r.node)));
        if !r.status.is_ok() {
            print_stderr_tail("\nstderr tail:", "  ", &r.stderr_tail);
        }
    } else if let Some(ref st) = status {
        kv_state("State", &st.phase);
        kv("Node", &st.node);
        kv("Started", &st.started_utc);
        kv("Elapsed", format_duration(st.elapsed_sec));
        kv_opt("GPUs", (!st.gpus_assigned.is_empty()).then(|| join_u32(&st.gpus_assigned)));
    } else {
        kv_state("State", if queued { "queued" } else { "starting" });
    }
    Ok(())
}

#[derive(Serialize)]
struct WaitErrorOut<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dead: Option<&'a [(String, String)]>,
    finished: &'a BTreeMap<String, TaskResult>,
}

struct VisibilityRetry {
    since: Instant,
    delay: Duration,
    next: Instant,
}

impl VisibilityRetry {
    fn new() -> Self {
        let now = Instant::now();
        Self { since: now, delay: Duration::from_millis(500), next: now }
    }

    fn schedule(&mut self, timeout: Option<Duration>) {
        let remaining = timeout.map_or(Duration::MAX, |limit| limit.saturating_sub(self.since.elapsed()));
        self.next = Instant::now() + self.delay.min(remaining);
        self.delay = (self.delay * 2).min(Duration::from_secs(4));
    }
}

#[derive(Default)]
struct WaitTracker {
    is_tty: bool,
    multi_wait: bool,
    finished: BTreeMap<String, TaskResult>,
    last_state: BTreeMap<String, String>,
    node_seq_watch: BTreeMap<String, (u64, Instant)>,
    missing: BTreeMap<String, VisibilityRetry>,
    starting_since: BTreeMap<String, Instant>,
    dead_errors: Vec<(String, String)>,
}

impl WaitTracker {
    fn poll_task(&mut self, mailbox: &Mailbox, opts: &WaitOptions, id: &str) -> Result<()> {
        if self.finished.contains_key(id) {
            return Ok(());
        }
        if let Some(res) = mailbox.read_task_result(id)? {
            if self.is_tty && self.multi_wait {
                let state = res.status.as_str();
                let style = stderr_state_style(state);
                eprintln!("{id}  {style}{state}{style:#}  node={}  wall={}", res.node, format_duration(res.wall_sec));
            }
            self.missing.remove(id);
            self.finished.insert(id.into(), res);
            return Ok(());
        }
        if mailbox.queued_task_dir(id).join("task.json").try_exists()?
            || mailbox.root().join("queue").join(format!("{id}.json")).try_exists()?
        {
            self.missing.remove(id);
            if self.is_tty && self.last_state.get(id).map(String::as_str) != Some("queued") {
                let style = stderr_state_style("queued");
                eprintln!("{id}  {style}queued{style:#}");
                self.last_state.insert(id.into(), "queued".into());
            }
            return Ok(());
        }
        let status = mailbox.read_task_status(id)?;
        if status.is_none() && !mailbox.task_dir(id).try_exists()? {
            self.missing.entry(id.into()).or_insert_with(VisibilityRetry::new).schedule(opts.visibility_timeout);
            return Ok(());
        }
        self.missing.remove(id);
        let Some(st) = status else {
            let first = *self.starting_since.entry(id.into()).or_insert_with(Instant::now);
            if first.elapsed() >= opts.starting_stuck_after {
                self.dead_errors.push((
                    id.into(),
                    format!(
                        "task claimed into tasks/{id} with no status.json for {}s",
                        opts.starting_stuck_after.as_secs()
                    ),
                ));
            }
            return Ok(());
        };
        self.starting_since.remove(id);
        let cur_label = format!("{}:{}", st.phase, st.node);
        if self.is_tty && self.last_state.get(id) != Some(&cur_label) {
            let style = stderr_state_style(&st.phase);
            eprintln!("{id}  {style}{}{style:#}  node={}", st.phase, st.node);
            self.last_state.insert(id.into(), cur_label);
        }
        let Some(ns) = mailbox.read_node_status(&st.node)? else {
            return Ok(());
        };
        if ns.state != "online" {
            if let Some(res) = mailbox.read_task_result(id)? {
                self.missing.remove(id);
                self.finished.insert(id.into(), res);
            } else {
                self.dead_errors.push((id.into(), format!("worker `{}` is offline while task was running", st.node)));
            }
            return Ok(());
        }
        let now = Instant::now();
        let entry = self.node_seq_watch.entry(st.node.clone()).or_insert((ns.heartbeat_seq, now));
        if ns.heartbeat_seq != entry.0 {
            *entry = (ns.heartbeat_seq, now);
        } else if now.saturating_duration_since(entry.1) >= opts.dead_after {
            self.dead_errors.push((
                id.into(),
                format!(
                    "worker `{}` heartbeat frozen for {}s (seq={})",
                    st.node,
                    opts.dead_after.as_secs(),
                    ns.heartbeat_seq
                ),
            ));
        }
        Ok(())
    }
}

fn print_wait_results(mailbox: &Mailbox, results: &[&TaskResult], single_task: bool, as_json: bool) -> Result<()> {
    if as_json {
        return match results {
            [only] if single_task => print_json(only),
            _ => print_json(results),
        };
    }
    for r in results {
        let id = &r.task_id;
        let task_dir = mailbox.task_dir(id);
        let style = state_style(r.status.as_str());
        println!(
            "{}  {style}{}{style:#}  node={}  wall={}  outputs={}",
            r.task_id,
            r.status.as_str(),
            r.node,
            format_duration(r.wall_sec),
            r.output_files.len()
        );
        if !r.status.is_ok() {
            if let Some(ref e) = r.error {
                println!("  error:    {e}");
            }
            print_stderr_tail("  stderr tail:", "    ", &r.stderr_tail);
        }
        if !r.output_files.is_empty() {
            println!("  output:   {}", task_dir.join("output").display());
        }
        if let Some(ref art) = r.local_artifacts_dir {
            println!("  artifacts: {}:{art}", r.node);
        }
        println!("  result:   {}", task_dir.join("result.json").display());
        println!("  next:     poddo cluster logs {id} [--stderr]  |  poddo cluster status {id}");
    }
    Ok(())
}

/// Blocks until specified task(s) reach a terminal state.
///
/// Uses the waiter's own monotonic `Instant` against worker `heartbeat_seq` so
/// cross-node clock skew never triggers false worker-dead exits.
///
/// Exit codes: `0` ok, `1` failed/timeout, `2` worker dead/canceled, `124` wait timeout.
pub fn cluster_wait(mailbox: &Mailbox, task_ids: &[String], opts: WaitOptions) -> Result<i32> {
    if task_ids.is_empty() {
        bail!("specify at least one task ID to wait for");
    }
    // Each result is keyed by ID, so count and poll each requested task only once.
    let task_ids: BTreeSet<_> = task_ids.iter().collect();
    let start = Instant::now();
    let mut tracker = WaitTracker {
        is_tty: io::stderr().is_terminal() && !opts.json,
        multi_wait: task_ids.len() > 1 && !opts.any,
        ..WaitTracker::default()
    };

    loop {
        for id in &task_ids {
            if tracker.missing.get(*id).is_none_or(|retry| Instant::now() >= retry.next) {
                tracker.poll_task(mailbox, &opts, id)?;
            }
        }
        if !tracker.dead_errors.is_empty() {
            if opts.json {
                print_json(&WaitErrorOut {
                    error: "worker_dead",
                    task_id: None,
                    dead: Some(&tracker.dead_errors),
                    finished: &tracker.finished,
                })?;
            } else {
                for (id, msg) in &tracker.dead_errors {
                    eprintln!("error: {id}: {msg}");
                }
            }
            return Ok(2);
        }
        let done = if opts.any { !tracker.finished.is_empty() } else { tracker.finished.len() == task_ids.len() };
        if done {
            break;
        }
        if let Some(limit) = opts.timeout_sec
            && start.elapsed() >= Duration::from_secs(limit)
        {
            if opts.json {
                print_json(&WaitErrorOut {
                    error: "wait_timeout",
                    task_id: None,
                    dead: None,
                    finished: &tracker.finished,
                })?;
            } else {
                eprintln!("wait timed out after {limit}s ({}/{} finished)", tracker.finished.len(), task_ids.len());
            }
            return Ok(124);
        }
        let mut sleep = if tracker.finished.len() + tracker.missing.len() == task_ids.len() {
            Duration::MAX
        } else {
            opts.poll_interval
        };
        for (id, retry) in &tracker.missing {
            if let Some(limit) = opts.visibility_timeout
                && retry.since.elapsed() >= limit
            {
                if opts.json {
                    print_json(&WaitErrorOut {
                        error: "task_not_visible",
                        task_id: Some(id),
                        dead: None,
                        finished: &tracker.finished,
                    })?;
                } else {
                    eprintln!("task `{id}` still not visible in queue or tasks after {}s", limit.as_secs());
                }
                return Ok(3);
            }
            sleep = sleep.min(retry.next.saturating_duration_since(Instant::now()));
        }
        if let Some(limit) = opts.timeout_sec {
            sleep = sleep.min(Duration::from_secs(limit).saturating_sub(start.elapsed()));
        }
        std::thread::sleep(sleep);
    }

    let results: Vec<&TaskResult> = tracker.finished.values().collect();
    print_wait_results(mailbox, &results, task_ids.len() == 1, opts.json)?;

    let mut code = 0;
    for result in results {
        match result.status {
            TerminalStatus::Succeeded => {}
            TerminalStatus::Canceled | TerminalStatus::WorkerCrashed => code = 2,
            TerminalStatus::Failed | TerminalStatus::WallTimeout | TerminalStatus::IdleTimeout => return Ok(1),
        }
    }
    Ok(code)
}

pub fn cluster_cancel(mailbox: &Mailbox, task_id: &str, as_json: bool) -> Result<()> {
    let (outcome, detail) = match mailbox.cancel_task(task_id)? {
        CancelOutcome::CanceledQueued => ("canceled_queued", "canceled while queued"),
        CancelOutcome::SignaledRunning => ("signaled_running", "cancel signal sent to running task"),
        CancelOutcome::AlreadyFinished(st) => ("already_finished", st.as_str()),
    };
    if as_json {
        #[derive(Serialize)]
        struct Out<'a> {
            task_id: &'a str,
            outcome: &'a str,
            detail: &'a str,
        }
        return print_json(&Out { task_id, outcome, detail });
    }
    println!("{task_id}: {detail}");
    Ok(())
}

pub fn cluster_logs(mailbox: &Mailbox, task_id: &str, stderr: bool, tail: Option<usize>, follow: bool) -> Result<()> {
    validate_id(task_id)?;
    let fname = if stderr { "stderr.log" } else { "stdout.log" };
    let path = mailbox.task_dir(task_id).join(fname);
    if !mailbox.task_dir(task_id).is_dir() && !mailbox.queued_task_dir(task_id).is_dir() {
        bail!("task `{task_id}` not found");
    }
    let mut out = io::stdout().lock();
    let mut offset = 0;
    let mut tail = tail;
    loop {
        // Check completion BEFORE reading so the final pass drains all flushed bytes.
        let done = !follow || mailbox.read_task_result(task_id)?.is_some();
        if path.is_file() {
            if let Some(n) = tail.take() {
                let bytes = fs::read(&path)?;
                offset = u64::try_from(bytes.len())?;
                let text = String::from_utf8_lossy(&bytes);
                let lines: Vec<_> = text.lines().collect();
                for line in lines.iter().skip(lines.len().saturating_sub(n)) {
                    writeln!(out, "{line}")?;
                }
            } else {
                let mut file = File::open(&path)?;
                file.seek(SeekFrom::Start(offset))?;
                offset += io::copy(&mut file, &mut out)?;
            }
            out.flush()?;
        } else if !follow {
            if mailbox.queued_task_dir(task_id).is_dir() {
                bail!("task `{task_id}` is still queued (no {fname} yet)");
            }
            writeln!(out, "(no {fname} output yet)")?;
        }
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

pub fn cluster_watch(mailbox: &Mailbox, interval_sec: u64, show_all: bool, stop: &AtomicBool) -> Result<()> {
    let interval = Duration::from_secs(interval_sec.max(1));
    let is_tty = io::stdout().is_terminal();
    while !stop.load(Ordering::Relaxed) {
        if is_tty {
            print!("\x1b[2J\x1b[H");
        }
        let style = heading();
        println!(
            "{style}poddo cluster watch{style:#}  {}  (every {}s, Ctrl-C to exit)\n",
            now_utc_rfc3339(),
            interval.as_secs()
        );
        println!("{style}Nodes{style:#}");
        cluster_nodes(mailbox, false)?;
        println!("\n{style}Tasks{style:#}");
        cluster_status(mailbox, None, show_all, false)?;
        let _ = io::stdout().flush();

        let deadline = Instant::now() + interval;
        while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}
