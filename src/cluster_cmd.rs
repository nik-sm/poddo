use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    fs::{self, File},
    io::{self, IsTerminal, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::Serialize;

use crate::{
    config::resolve_submit_defaults,
    mailbox::{
        Mailbox, NodeStatus, ScheduleBlock, TaskClaim, TaskResources, TaskResult, TaskSpec, TaskStatus, TerminalStatus,
        admission_for_match, drain_target, effective_node_state, heartbeat_age_sec, is_not_found, join_u32,
        node_matches_static, validate_id,
    },
    output::{
        error, format_duration, heading, hint, kv, kv_opt, notice, plain, plain_lines, print_json, print_table,
        shorten, state,
    },
    scheduler::Terminal,
};

mod actions;
mod dashboard;
mod describe;
mod spec;
pub use actions::{
    Age, cluster_cancel, cluster_cleanup, cluster_cleanup_older, cluster_resubmit, parse_age, parse_seconds,
};
pub use dashboard::cluster_dashboard;

pub const DEFAULT_DEAD_SEC: u64 = 180;

#[derive(Debug, Clone, Default, Args)]
#[command(group(clap::ArgGroup::new("source").required(true).args(["cmd", "script"])))]
pub struct SubmitArgs {
    /// JSON overrides for project defaults (flags take priority)
    #[arg(long, value_name = "FILE", help_heading = "Job Input")]
    pub spec: Option<PathBuf>,
    /// Bash command to run
    #[arg(long, value_name = "SHELL_CMD", help_heading = "Job Input")]
    pub cmd: Option<String>,
    /// Script to run. Its #! line names the program (default: bash)
    #[arg(value_name = "SCRIPT", help_heading = "Job Input")]
    pub script: Option<PathBuf>,
    /// Job name (default: from the script or command)
    #[arg(long, value_name = "NAME", help_heading = "Job Input")]
    pub name: Option<String>,
    /// Copy to ./input/<basename> (repeatable)
    #[arg(long = "input", value_name = "PATH", help_heading = "Job Input")]
    pub inputs: Vec<PathBuf>,
    /// Set an environment variable (repeatable)
    #[arg(short = 'e', long = "env", value_name = "KEY=VALUE", help_heading = "Job Input")]
    pub envs: Vec<String>,
    /// Pin job to a specific worker node
    #[arg(long, value_name = "NODE", help_heading = "Resources & Placement")]
    pub node: Option<String>,
    /// Logical CPUs to reserve on the worker (default: 1)
    #[arg(long, value_name = "N", help_heading = "Resources & Placement")]
    pub cpus: Option<u32>,
    /// RAM in GB to reserve on the worker (default: 4)
    #[arg(long, value_name = "GB", help_heading = "Resources & Placement")]
    pub ram_gb: Option<u64>,
    /// Exclusive GPUs to reserve (default: 0)
    #[arg(long, value_name = "N", help_heading = "Resources & Placement")]
    pub gpus: Option<u32>,
    /// Local scratch space to reserve in GB (default: 1)
    #[arg(long, value_name = "GB", help_heading = "Resources & Placement")]
    pub disk_gb: Option<u64>,
    /// Reserve the worker's single nested Podman slot alongside ordinary jobs
    #[arg(long, help_heading = "Resources & Placement")]
    pub nested_podman: bool,
    /// Run alone on the worker
    #[arg(long, help_heading = "Resources & Placement")]
    pub exclusive: bool,
    /// Required node capability tag (repeatable)
    #[arg(long = "tag", value_name = "TAG", help_heading = "Resources & Placement")]
    pub tags: Vec<String>,
    /// Copy a path under /shared-data (repeatable)
    #[arg(long, value_name = "REL_PATH", help_heading = "Data & Limits")]
    pub shared_data: Vec<String>,
    /// Require a file in ./output/ (repeatable)
    #[arg(long = "require-output", value_name = "REL_PATH", help_heading = "Data & Limits")]
    pub required_files: Vec<String>,
    /// Stop the job after this long, such as 90s, 30m or 4h (default: 4h)
    #[arg(long, value_name = "TIME", value_parser = parse_seconds, help_heading = "Data & Limits")]
    pub time_limit: Option<u64>,
    /// Preview matches, availability and reasons to wait. Check only top-level input paths without enqueuing
    #[arg(long, conflicts_with = "wait", help_heading = "Execution & Output")]
    pub dry_run: bool,
    /// Submit even if no currently online node matches
    #[arg(long, help_heading = "Execution & Output")]
    pub force: bool,
    /// Wait for the job to finish
    #[arg(long, help_heading = "Execution & Output")]
    pub wait: bool,
    /// Give up waiting after this long, such as 10m. The job continues
    #[arg(long, requires = "wait", value_name = "TIME", value_parser = parse_seconds, help_heading = "Execution & Output")]
    pub timeout: Option<u64>,
    /// Print only the job ID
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
    pub visibility_timeout: Duration,
    pub poll_interval: Duration,
    pub dead_after: Duration,
    pub starting_stuck_after: Duration,
    pub no_worker_after: Duration,
    pub json: bool,
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            any: false,
            timeout_sec: None,
            visibility_timeout: Duration::from_secs(60),
            poll_interval: Duration::from_secs(1),
            dead_after: Duration::from_secs(DEFAULT_DEAD_SEC),
            starting_stuck_after: Duration::from_secs(30),
            no_worker_after: Duration::from_secs(60),
            json: false,
        }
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

fn age_u64(utc: &str) -> u64 {
    heartbeat_age_sec(utc).and_then(|v| u64::try_from(v).ok()).unwrap_or_default()
}

/// What precedes a command given with --cmd.
const INLINE: &str = "#!/usr/bin/env bash\nset -euo pipefail\n";

fn print_result(result: &TaskResult, output: Option<&Path>) {
    kv("Node", &result.node);
    kv("Exit code", fmt_exit_code(result.exit_code));
    kv("Time", fmt_elapsed(result.status.as_str(), result.elapsed_sec));
    kv_opt("GPUs", (!result.gpus_assigned.is_empty()).then(|| join_u32(&result.gpus_assigned)));
    kv_opt("Error", result.error.as_ref().map(plain));
    if result.output_error != result.error {
        kv_opt("Output error", result.output_error.as_ref().map(plain));
    }
    if let Some(dir) = output {
        kv("Output dir", dir.display());
    } else if !result.output_files.is_empty() {
        kv("Output dir", "unavailable or cleaned up");
    }
    if !result.output_files.is_empty() {
        const SHOWN: usize = 20;
        let (total, tree) = describe::outputs(result);
        kv("Output files", total);
        tree.iter().take(SHOWN).for_each(|line| println!("    {line}"));
        if tree.len() > SHOWN {
            println!("    … {} more", tree.len() - SHOWN);
        }
    }
    for warning in &result.warnings {
        kv("Warning", plain(warning));
    }
    if let Some(path) = &result.local_artifacts_dir {
        kv("Not copied", format_args!("{path} on {}", result.node));
        // Only offer a command that needs no quoting.
        let simple = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
        if simple(path) && simple(&result.node) {
            let copy =
                format!("podly cluster submit --node {} --cmd 'cp -r {path}/output/. output/' --wait", result.node);
            kv("Get outputs", hint(copy));
        }
    }
    if !result.status.is_ok() && !result.stderr_tail.is_empty() {
        println!("  stderr tail:\n{}", plain_lines(&result.stderr_tail));
    }
}

impl ScheduleBlock {
    fn reason(&self) -> &'static str {
        match self {
            Self::DataLost => "its shared data folder is gone",
            Self::ExclusiveJob => "exclusive job",
            Self::Draining => "reserved for an exclusive job",
            Self::NestedPodmanBlocked => "nested Podman store needs inspection on the owning host",
            Self::NestedPodmanBusy => "nested Podman slot occupied",
            Self::OtherJobsRunning => "other jobs running",
            Self::CpuPreferred => "CPU-only worker available",
            Self::CpuAndRam => "insufficient free CPUs and RAM",
            Self::Cpu => "insufficient free CPUs",
            Self::Ram => "insufficient free RAM",
            Self::Gpu => "insufficient free GPUs",
            Self::Scratch => "insufficient scratch space",
        }
    }
}

#[derive(Default, Serialize)]
struct Scheduling {
    matching_nodes: Vec<String>,
    mismatches: BTreeMap<String, String>,
    available_nodes: Vec<String>,
    blocked_nodes: BTreeMap<String, ScheduleBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    drain_target: Option<String>,
}

impl Scheduling {
    // A heartbeat is a snapshot. Only the worker can reserve capacity.
    fn snapshot(mailbox: &Mailbox, spec: &TaskSpec) -> Result<Self> {
        let mut online = mailbox.scan_nodes()?;
        let mut snapshot = Self::default();
        if let Some(target) = &spec.target_node
            && !online.iter().any(|n| n.node == *target)
        {
            snapshot.mismatches.insert(target.clone(), "no heartbeat found".into());
        }
        online.retain(|n| {
            let state = effective_node_state(n);
            if state != "online" && spec.target_node.as_ref().is_none_or(|t| *t == n.node) {
                snapshot.mismatches.insert(n.node.clone(), state.into());
            }
            state == "online"
        });
        for n in &online {
            if spec.target_node.as_ref().is_some_and(|t| *t != n.node) {
                continue;
            }
            if let Err(reason) = node_matches_static(n, spec) {
                snapshot.mismatches.insert(n.node.clone(), reason);
                continue;
            }
            snapshot.matching_nodes.push(n.node.clone());
            match admission_for_match(n, &online, spec) {
                Ok(()) => snapshot.available_nodes.push(n.node.clone()),
                Err(reason) => {
                    snapshot.blocked_nodes.insert(n.node.clone(), reason);
                }
            }
        }
        if spec.resources.exclusive && snapshot.available_nodes.is_empty() {
            snapshot.drain_target = drain_target(&online, spec).map(str::to_owned);
        }
        Ok(snapshot)
    }

    /// Why a queued job has not started, in one line.
    fn waiting_for(&self) -> String {
        let join = |reasons: Vec<String>| reasons.join(", ");
        if !self.available_nodes.is_empty() {
            return format!("about to start on {}", self.available_nodes.join(" or "));
        }
        if !self.blocked_nodes.is_empty() {
            return join(self.blocked_nodes.iter().map(|(n, r)| format!("{n}: {}", r.reason())).collect());
        }
        if self.mismatches.is_empty() {
            return "no worker is online".into();
        }
        join(self.mismatches.iter().map(|(n, r)| format!("{n}: {r}")).collect())
    }

    fn print(&self) {
        let list = |names: &[String]| if names.is_empty() { "none".into() } else { names.join(", ") };
        println!("  match:  {}", list(&self.matching_nodes));
        println!("  available now (snapshot): {}", list(&self.available_nodes));
        if self.matching_nodes.is_empty() {
            for (node, reason) in &self.mismatches {
                println!("  no match on {node}: {reason}");
            }
        }
        for (node, reason) in &self.blocked_nodes {
            println!("  blocked on {node}: {}", reason.reason());
        }
        if let Some(node) = &self.drain_target {
            println!("  would drain: {node}");
        }
    }
}

fn print_submit_summary(header_line: &str, spec: &TaskSpec, scheduling: &Scheduling, next: Option<&str>) {
    let r = &spec.resources;
    let tags = if r.require_tags.is_empty() { "-".into() } else { r.require_tags.join(",") };
    println!("{}", heading(header_line));
    println!("  reqs:   cpus={} ram={}G gpus={} mode={} tags={tags}", r.cpus, r.ram_gb, r.gpus, mode_str(r.exclusive),);
    if r.nested_podman {
        println!("  needs:  nested Podman slot");
    }
    scheduling.print();
    if let Some(cmd) = next {
        println!("  next:   {}", hint(cmd));
    }
}

fn nested_slot(node: &NodeStatus, state: &str) -> &'static str {
    if state != "online" {
        "unknown"
    } else if !node.nested_podman {
        "unavailable"
    } else if node.nested_podman_blocked {
        "blocked"
    } else if node.nested_podman_task.is_some() {
        "busy"
    } else {
        "free"
    }
}

fn require_mailbox(mailbox: &Mailbox) -> Result<()> {
    ensure!(
        !mailbox.is_new()?,
        "{} is not a mailbox yet. Check the shared mount. To initialize a new mailbox, run `podly worker start`",
        mailbox.root().display()
    );
    Ok(())
}

pub fn cluster_nodes(mailbox: &Mailbox, as_json: bool) -> Result<()> {
    require_mailbox(mailbox)?;
    let nodes = mailbox.scan_nodes()?;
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
        println!("no worker heartbeats visible in {}", mailbox.root().display());
        println!("Start one on a Linux host with {}", hint("podly worker start"));
        return Ok(());
    }
    print_table(NODE_COLUMNS, &node_cells(&nodes));
    Ok(())
}

const NODE_COLUMNS: [&str; 11] =
    ["NODE", "STATE", "CPUS FREE", "RAM FREE", "GPUS FREE", "PODMAN", "SCRATCH", "RECLAIMABLE", "JOBS", "SEEN", "TAGS"];

fn node_cells(nodes: &[NodeStatus]) -> Vec<[String; 11]> {
    let mut rows = Vec::new();
    for n in nodes {
        let state = effective_node_state(n);
        let seen = match heartbeat_age_sec(&n.heartbeat_utc) {
            Some(s) => format!("{}s ago", s.max(0)),
            None => "?".into(),
        };
        let gpus = if n.gpus_total == 0 { "-".into() } else { format!("{}/{}", n.gpus_free.len(), n.gpus_total) };
        let mode = if n.exclusive_task.is_some() {
            " exclusive"
        } else if n.draining {
            " reserved"
        } else {
            ""
        };
        let scratch = match n.scratch_total_gb {
            Some(cap) => format!("{}/{}", format_gb(n.scratch_free_gb), format_gb(cap)),
            None => format_gb(n.scratch_free_gb),
        };
        let podman = nested_slot(n, state);
        rows.push([
            n.node.clone(),
            state.into(),
            format!("{}/{}", n.cpus_free, n.cpus_total),
            format!("{}/{}G", n.ram_gb_free, n.ram_gb_total),
            gpus,
            podman.into(),
            scratch,
            if n.reclaimable_bytes == 0 { "-".into() } else { describe::format_bytes(n.reclaimable_bytes) },
            format!("{}{mode}", n.running_tasks.len()),
            seen,
            n.tags.join(","),
        ]);
    }
    rows
}

/// Catch a script that Bash would run by mistake.
fn check_script(path: &Path, script: &[u8]) -> Result<()> {
    let first = script.split(|b| *b == b'\n').next().unwrap_or_default();
    ensure!(
        !first.ends_with(b"\r"),
        "{} has Windows line endings. Convert it, for example with dos2unix",
        path.display()
    );
    let kind = path.extension().and_then(|e| e.to_str()).unwrap_or("sh");
    if !first.starts_with(b"#!") && !matches!(kind, "sh" | "bash") {
        let example = if kind == "py" { "#!/usr/bin/env python3" } else { "#!/usr/bin/env PROGRAM" };
        bail!("{} needs a first line that names its program, such as `{example}`", path.display());
    }
    ensure!(
        !script.contains(&0),
        "{} is a binary, not a script. Use --input for it and --cmd to run it",
        path.display()
    );
    Ok(())
}

/// Priority: CLI args > `--spec` JSON > local `.podly/cluster_config.toml` > defaults.
pub fn cluster_submit(mailbox: &Mailbox, cwd: &Path, args: SubmitArgs) -> Result<i32> {
    let mut spec = resolve_submit_defaults(cwd)?;
    spec.name = args.script.as_deref().and_then(Path::file_stem).unwrap_or_default().to_string_lossy().into_owned();
    if let Some(ref sp) = args.spec {
        let json = fs::read(sp).with_context(|| format!("read job spec {}", sp.display()))?;
        spec = spec::apply(spec, &json).with_context(|| format!("invalid job spec {}", sp.display()))?;
    }
    let run_sh_bytes = if let Some(ref cmd_str) = args.cmd {
        ensure!(!cmd_str.trim().is_empty(), "--cmd needs a command");
        format!("{INLINE}{cmd_str}\n").into_bytes()
    } else if let Some(ref script_path) = args.script {
        let script = fs::read(script_path).with_context(|| format!("read script {}", script_path.display()))?;
        check_script(script_path, &script)?;
        spec.script = script_path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        script
    } else {
        bail!("provide a job script (`./run.sh`) or `--cmd '...'`");
    };

    spec.name = args.name.unwrap_or(spec.name);
    if spec.name.is_empty() {
        // Its own first line tells more than a made-up name.
        spec.name =
            args.cmd.iter().flat_map(|c| c.lines()).find(|l| !l.trim().is_empty()).unwrap_or("task").trim().into();
    }
    spec.target_node = args.node.or(spec.target_node);
    spec.resources.cpus = args.cpus.unwrap_or(spec.resources.cpus);
    spec.resources.ram_gb = args.ram_gb.unwrap_or(spec.resources.ram_gb);
    spec.resources.gpus = args.gpus.unwrap_or(spec.resources.gpus);
    spec.resources.disk_gb = args.disk_gb.unwrap_or(spec.resources.disk_gb);
    spec.resources.exclusive |= args.exclusive;
    spec.resources.nested_podman |= args.nested_podman;
    if !args.tags.is_empty() {
        spec.resources.require_tags = args.tags;
    }
    spec.time_limit_sec = args.time_limit.unwrap_or(spec.time_limit_sec);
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
        // Such as `.`, which has a name of its own only as a full path.
        let full = src.canonicalize().unwrap_or_default();
        let fname = src.file_name().or(full.file_name()).map(ToOwned::to_owned);
        let fname = fname.with_context(|| format!("invalid --input path {}", src.display()))?;
        ensure!(src.is_file() || src.is_dir(), "--input must name an existing file or directory: {}", src.display());
        ensure!(basenames.insert(fname.clone()), "duplicate --input basename: {}", fname.to_string_lossy());
        input_pairs.push((src.clone(), PathBuf::from(fname)));
    }

    spec.prepare_for_submission()?;
    require_mailbox(mailbox)?;

    let scheduling = Scheduling::snapshot(mailbox, &spec)?;
    if !args.force && scheduling.matching_nodes.is_empty() {
        if args.json {
            #[derive(Serialize)]
            struct Rejected<'a> {
                error: &'static str,
                scheduling: &'a Scheduling,
            }
            print_json(&Rejected { error: "no_matching_worker", scheduling: &scheduling })?;
        }
        if scheduling.mismatches.is_empty() {
            bail!(
                "no online workers in {}\nStart one with `podly worker start`, or pass --force to queue anyway.",
                mailbox.root().display()
            );
        }
        let reasons = scheduling.mismatches.iter().map(|(n, r)| format!("  - {n}: {r}")).collect::<Vec<_>>();
        bail!("no online worker matches `{}` (use --force to queue anyway):\n{}", spec.name, reasons.join("\n"));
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
                #[serde(flatten)]
                scheduling: Scheduling,
            }
            print_json(&DryRun { dry_run: true, spec: &spec, scheduling })?;
        } else {
            print_submit_summary(&format!("dry-run ok ({})", spec.name), &spec, &scheduling, None);
        }
        return Ok(0);
    }

    let task_id = mailbox.submit_task(&spec, &run_sh_bytes, &input_pairs)?;
    if args.wait {
        if !args.quiet && !args.json {
            eprintln!("submitted {task_id} ({}); waiting...", spec.name);
            if scheduling.available_nodes.is_empty() {
                eprintln!(
                    "No worker available at submission. Check `podly cluster status {}`.",
                    task_argument(&task_id)
                );
                for (node, reason) in &scheduling.blocked_nodes {
                    eprintln!("  blocked on {node}: {}", reason.reason());
                }
            }
        }
        return cluster_wait(
            mailbox,
            std::slice::from_ref(&task_id),
            WaitOptions { json: args.json, timeout_sec: args.timeout, ..WaitOptions::default() },
        );
    }

    if args.json {
        #[derive(Serialize)]
        struct Submitted<'a> {
            task_id: &'a str,
            name: &'a str,
            #[serde(flatten)]
            scheduling: Scheduling,
        }
        print_json(&Submitted { task_id: &task_id, name: &spec.name, scheduling })?;
    } else if args.quiet {
        println!("{task_id}");
    } else {
        print_submit_summary(
            &format!("submitted {task_id} ({})", spec.name),
            &spec,
            &scheduling,
            Some(&format!("podly cluster wait {}", task_argument(&task_id))),
        );
    }
    Ok(0)
}

#[derive(Debug, Clone, Serialize)]
struct TaskRow {
    task_id: String,
    name: String,
    state: String,
    node: String,
    elapsed_sec: u64,
    exit_code: Option<i32>,
    summary: String,
}

fn count(n: impl Into<u64>, thing: &str) -> String {
    let n = n.into();
    format!("{n} {thing}{}", if n == 1 { "" } else { "s" })
}

fn resource_summary(r: &TaskResources) -> String {
    let mut parts = vec![count(r.cpus, "CPU"), format!("{} GB RAM", r.ram_gb), format!("{} GB scratch", r.disk_gb)];
    parts.extend((r.gpus > 0).then(|| count(r.gpus, "GPU")));
    parts.extend(r.exclusive.then(|| "exclusive".into()));
    parts.extend(r.nested_podman.then(|| "nested Podman".into()));
    parts.join(", ")
}

/// Nobody knows how long a crashed job ran.
fn fmt_elapsed(state: &str, sec: u64) -> String {
    if state == TerminalStatus::Crashed.as_str() { "-".into() } else { format_duration(sec) }
}

pub fn cluster_status(mailbox: &Mailbox, task_id: Option<&str>, show_all: bool, as_json: bool) -> Result<()> {
    if let Some(id) = task_id {
        return show_task_detail(mailbox, id, as_json);
    }

    let limits = if show_all { (usize::MAX, usize::MAX) } else { (20, 10) };
    let (active, hidden) = task_rows(mailbox, limits, Vec::new())?;
    if as_json {
        if hidden.queued > 0 {
            notice(hidden.hint("`podly cluster status --all`"));
        }
        return print_json(&active);
    }
    if active.is_empty() {
        println!("no jobs in {}", mailbox.root().display());
        println!("Submit one with {}", hint("podly cluster submit --cmd 'echo ok' --wait"));
        return Ok(());
    }
    print_table(TASK_COLUMNS, &task_cells(&active));
    if hidden.any() {
        println!("{}", hidden.hint(hint("podly cluster status --all")));
    }
    println!("\nInspect a job with {} or {}", hint("podly cluster status ID"), hint("podly cluster logs ID"));
    Ok(())
}

/// Jobs that a list leaves out. Reading 100,000 of them takes minutes over NFS.
#[derive(Default, Clone, Copy)]
struct Hidden {
    queued: usize,
    finished: usize,
}

impl Hidden {
    fn any(self) -> bool {
        self.queued + self.finished > 0
    }

    fn hint(self, command: impl Display) -> String {
        let part = |n: usize, kind| (n > 0).then(|| format!("{n} {kind}"));
        let parts: Vec<_> =
            [part(self.queued, "more queued"), part(self.finished, "older finished")].into_iter().flatten().collect();
        format!("({} jobs hidden. See {})", parts.join(" and "), command)
    }
}

const TASK_COLUMNS: [&str; 7] = ["ID", "NAME", "STATE", "NODE", "ELAPSED", "EXIT", "SUMMARY"];

fn task_cells<'a>(tasks: impl IntoIterator<Item = &'a TaskRow>) -> Vec<[String; 7]> {
    let cells = |r: &TaskRow| {
        let (elapsed, exit) = (fmt_elapsed(&r.state, r.elapsed_sec), fmt_exit_code(r.exit_code));
        [r.task_id.clone(), shorten(&r.name, 28), r.state.clone(), r.node.clone(), elapsed, exit, r.summary.clone()]
    };
    tasks.into_iter().map(cells).collect()
}

/// How the worker holding a claim last reported.
struct Owner {
    state: &'static str,
    seen_sec: Option<i64>,
}

impl Owner {
    fn of(mailbox: &Mailbox, claim: &TaskClaim) -> Self {
        let unknown = |state| Self { state, seen_sec: None };
        match mailbox.read_node_status(&claim.node) {
            Ok(Some(n)) if n.instance_id == claim.instance_id => {
                Self { state: effective_node_state(&n), seen_sec: heartbeat_age_sec(&n.heartbeat_utc) }
            }
            Ok(Some(_)) => unknown("replaced"),
            Ok(None) => unknown("never reported"),
            Err(_) => unknown("unreadable"),
        }
    }

    // Silence says nothing about the outcome. The worker may come back.
    fn lost(&self) -> bool {
        Self::is_lost(self.state)
    }

    fn is_lost(state: &str) -> bool {
        !matches!(state, "online" | "stopping" | "draining")
    }

    fn describe(&self, node: &str) -> String {
        let seen = self.seen_sec.and_then(|s| u64::try_from(s).ok());
        let seen = seen.map(|s| format!(", last seen {} ago", format_duration(s))).unwrap_or_default();
        format!("worker {node} is {}{seen}", if self.state == "STALE" { "silent" } else { self.state })
    }
}

fn lost_advice(node: &str) -> String {
    format!(
        "Check that the clocks of {node} and this machine agree. If the worker crashed, run `podly worker start` there. Only if that machine is gone for good, run `podly worker stop --gone --name {node}`"
    )
}

fn output_directory(mailbox: &Mailbox, id: &str) -> Option<PathBuf> {
    let path = mailbox.output_dir(id).ok()??;
    path.is_dir().then_some(path)
}

/// Jobs that workers have, the first queued ones and the latest finished ones,
/// up to these two limits. Finished rows that the caller already has are not
/// read again, because they never change.
fn task_rows(
    mailbox: &Mailbox,
    (queued, finished): (usize, usize),
    mut known: Vec<TaskRow>,
) -> Result<(Vec<TaskRow>, Hidden)> {
    // Order by ledger revision, independent of worker clocks. Select
    // jobs before opening any of their files on the shared filesystem.
    let (ids, hidden) = mailbox.view(|state| {
        let (mut open, mut waiting, mut done) = (Vec::new(), Vec::new(), Vec::new());
        for (id, t) in state.tasks() {
            match (t.finished_revision, t.is_queued()) {
                (0, true) => waiting.push((t.submitted_revision, id)),
                (0, false) => open.push((t.submitted_revision, id)),
                (revision, _) => done.push((revision, id)),
            }
        }
        open.sort_unstable();
        waiting.sort_unstable();
        done.sort_unstable_by(|a, b| b.cmp(a));
        let hidden =
            Hidden { queued: waiting.len().saturating_sub(queued), finished: done.len().saturating_sub(finished) };
        let open = open.into_iter().chain(waiting.into_iter().take(queued)).map(|(_, id)| (id.clone(), 0));
        let done = done.into_iter().take(finished).map(|(revision, id)| (id.clone(), revision));
        (open.chain(done).collect::<Vec<_>>(), hidden)
    })?;
    known.retain(|row| TerminalStatus::ALL.iter().any(|s| s.as_str() == row.state));
    let mut known: BTreeMap<_, _> = known.into_iter().map(|row| (row.task_id.clone(), row)).collect();
    let rows = ids.into_iter().map(|(id, revision)| {
        if revision != 0
            && let Some(row) = known.remove(&id)
        {
            return row;
        }
        task_row(mailbox, &id).unwrap_or_else(|e| TaskRow {
            task_id: id,
            name: "-".into(),
            state: "unreadable".into(),
            node: "-".into(),
            elapsed_sec: 0,
            exit_code: None,
            summary: format!("{e:#}"),
        })
    });
    Ok((rows.collect(), hidden))
}

fn task_row(mailbox: &Mailbox, id: &str) -> Result<TaskRow> {
    if let Some(res) = mailbox.read_task_result(id)? {
        let summary = if res.status.is_ok() {
            count(res.output_files.len() as u64, "output file")
        } else {
            res.error.unwrap_or_else(|| res.status.as_str().into())
        };
        return Ok(TaskRow {
            task_id: id.into(),
            name: res.name,
            state: res.status.as_str().into(),
            node: res.node,
            elapsed_sec: res.elapsed_sec,
            exit_code: res.exit_code,
            summary,
        });
    }
    let spec = mailbox.read_task_spec(id)?.context("task.json is not visible yet")?;
    let mut summary = resource_summary(&spec.resources);
    if mailbox.is_canceled(id) {
        summary = format!("cancel requested, {summary}");
    }
    let (state, node, elapsed_sec) = match mailbox.read_claim(id)? {
        None => ("queued".into(), "-".into(), age_u64(&spec.submitted_utc)),
        Some(claim) => {
            let owner = Owner::of(mailbox, &claim);
            let (phase, elapsed) = match mailbox.read_task_status(id)? {
                Some(s) => (s.phase, s.elapsed_sec),
                None => ("starting".into(), age_u64(&claim.claimed_utc)),
            };
            if owner.lost() {
                summary = owner.describe(&claim.node);
            }
            (if owner.lost() { "lost".into() } else { phase }, claim.node, elapsed)
        }
    };
    Ok(TaskRow { task_id: id.into(), name: spec.name, state, node, elapsed_sec, exit_code: None, summary })
}

// Keep generated IDs easy to read and preserve explicit IDs as one shell word.
fn task_argument(id: &str) -> String {
    if !id.starts_with('-') && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return id.to_owned();
    }
    let end_options = if id.starts_with('-') { "-- " } else { "" };
    format!("{end_options}'{}'", id.replace('\'', "'\\''"))
}

fn show_task_detail(mailbox: &Mailbox, id: &str, as_json: bool) -> Result<()> {
    let spec = mailbox.read_task_spec(id)?;
    let result = mailbox.read_task_result(id)?;
    let status = if result.is_none() { mailbox.read_task_status(id)? } else { None };
    let claim = mailbox.read_claim(id)?;
    let task = mailbox.task(id)?.with_context(|| format!("job `{id}` not found"))?;
    let queued = task.is_queued();
    let scheduling = spec.as_ref().filter(|_| queued).map(|s| Scheduling::snapshot(mailbox, s)).transpose()?;
    let owner = claim.as_ref().filter(|_| result.is_none()).map(|c| (c, Owner::of(mailbox, c)));
    let cancel_requested = result.is_none() && task.canceled;
    let output_directory = result.as_ref().and_then(|_| output_directory(mailbox, id));
    let phase = if let Some(r) = &result {
        r.status.as_str()
    } else if owner.as_ref().is_some_and(|(_, o)| o.lost()) {
        "lost"
    } else if let Some(s) = &status {
        &s.phase
    } else if queued {
        "queued"
    } else if claim.is_some() {
        "starting"
    } else {
        "unresolved"
    };
    if as_json {
        #[derive(Serialize)]
        struct Detail {
            state: String,
            owner_state: Option<&'static str>,
            cancel_requested: bool,
            output_directory: Option<PathBuf>,
            task_id: String,
            queued: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            scheduling: Option<Scheduling>,
            claim: Option<TaskClaim>,
            spec: Option<TaskSpec>,
            status: Option<TaskStatus>,
            result: Option<TaskResult>,
        }
        return print_json(&Detail {
            state: phase.into(),
            owner_state: owner.as_ref().map(|(_, o)| o.state),
            cancel_requested,
            output_directory,
            task_id: id.into(),
            queued,
            scheduling,
            claim,
            spec,
            status,
            result,
        });
    }

    println!("{}", heading(format_args!("Job {id}")));
    if let Some(spec) = &spec {
        let (script, inputs) = describe::submitted(mailbox, id);
        for (name, value) in describe::settings(spec, &script, &inputs) {
            kv(name, value);
        }
    }
    kv("State", state(io::stdout(), phase));
    if cancel_requested {
        kv("Cancellation", "requested, awaiting outcome");
    }
    if let Some(ref r) = result {
        print_result(r, output_directory.as_deref());
        print_next(id, r);
    } else if let Some((claim, owner)) = &owner {
        kv("Node", &claim.node);
        if owner.lost() {
            kv("Lost contact", owner.describe(&claim.node));
            kv("What to do", lost_advice(&claim.node));
        }
        kv("Claimed", &claim.claimed_utc);
        if let Some(st) = &status {
            if st.phase == "cleanup_unconfirmed" {
                kv(
                    "Action",
                    format_args!("some of its processes may survive. Run `podly worker logs` on {}", claim.node),
                );
            }
            kv("Last update", &st.updated_utc);
            kv("Elapsed then", format_duration(st.elapsed_sec));
            kv_opt("GPUs", (!st.gpus_assigned.is_empty()).then(|| join_u32(&st.gpus_assigned)));
        }
    } else if let Some(snapshot) = scheduling {
        snapshot.print();
    }
    Ok(())
}

fn print_next(id: &str, r: &TaskResult) {
    let quoted = task_argument(id);
    if r.status == TerminalStatus::Crashed {
        kv("Submit it again", hint(format_args!("podly cluster resubmit {quoted}")));
    }
    // Without a claim it never started, so it has no logs.
    if !r.started_utc.is_empty() {
        kv("Full log", hint(format_args!("podly cluster logs {quoted} [--stderr]")));
    }
}

#[derive(Serialize)]
struct WaitErrorOut<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasons: Option<&'a BTreeMap<String, String>>,
    finished: &'a BTreeMap<String, TaskResult>,
}

#[derive(Default)]
struct WaitTracker {
    show_changes: bool,
    states: BTreeMap<String, String>,
    finished: BTreeMap<String, TaskResult>,
    node_seq_watch: BTreeMap<String, (u64, Instant)>,
    /// Since when a job cannot be seen, and the error if the mailbox is at fault.
    missing: BTreeMap<String, (Instant, Option<String>)>,
    starting_since: BTreeMap<String, Instant>,
    lost: BTreeMap<String, String>,
    cleanup_unconfirmed: Option<(String, String)>,
    // Queued tasks that no live worker could run, and since when.
    stranded: BTreeMap<String, (Instant, String)>,
    checked: BTreeMap<String, Instant>,
}

impl WaitTracker {
    fn report(&mut self, id: &str, phase: &str, node: &str) {
        if self.states.insert(id.into(), phase.into()).as_deref() != Some(phase) && self.show_changes {
            let node = if node.is_empty() { String::new() } else { format!("  node={node}") };
            eprintln!("{id}  {}{node}", state(io::stderr(), phase));
        }
    }

    fn poll_task(&mut self, mailbox: &Mailbox, opts: &WaitOptions, id: &str) -> Result<()> {
        if self.finished.contains_key(id) {
            return Ok(());
        }
        let error = match self.observe(mailbox, opts, id) {
            Ok(()) => {
                self.missing.remove(id);
                return Ok(());
            }
            // The index, a decision and its immutable selection can appear in any order.
            Err(e) if is_not_found(&e) => None,
            // This says nothing about the job, so it must not look like a failure.
            Err(e) => Some(format!("{e:#}")),
        };
        if let Some(e) = &error
            && self.missing.values().all(|(_, known)| known.is_none())
        {
            notice(format_args!("cannot read the mailbox, trying again: {e}"));
        }
        self.missing.entry(id.into()).or_insert_with(|| (Instant::now(), None)).1 = error;
        Ok(())
    }

    fn observe(&mut self, mailbox: &Mailbox, opts: &WaitOptions, id: &str) -> Result<()> {
        if let Some(res) = mailbox.read_task_result(id)? {
            self.report(id, res.status.as_str(), &res.node);
            self.finished.insert(id.into(), res);
            return Ok(());
        }
        if mailbox.is_queued(id)? {
            self.report(id, "queued", "");
            return self.check_workers(mailbox, opts, id);
        }
        self.stranded.remove(id);
        let status = mailbox.read_task_status(id)?;
        let Some(st) = status else {
            if mailbox.task(id)?.is_none() {
                return Err(io::Error::from(io::ErrorKind::NotFound).into());
            }
            let first = *self.starting_since.entry(id.into()).or_insert_with(Instant::now);
            if first.elapsed() >= opts.starting_stuck_after
                && let Some(claim) = mailbox.read_claim(id)?
            {
                self.lose(id, &claim.node, "has not started this job");
            }
            return Ok(());
        };
        self.starting_since.remove(id);
        self.report(id, &st.phase, &st.node);
        if st.phase == "cleanup_unconfirmed" {
            let reason = format!("some of its processes may survive. Run `podly worker logs` on {}", st.node);
            self.cleanup_unconfirmed = Some((id.into(), reason));
            return Ok(());
        }
        let Some(ns) = mailbox.read_node_status(&st.node)? else {
            let (_, since) = self.node_seq_watch.entry(st.node.clone()).or_insert((0, Instant::now()));
            if since.elapsed() >= opts.dead_after {
                self.lose(id, &st.node, "does not report");
            }
            return Ok(());
        };
        if !matches!(ns.state.as_str(), "online" | "stopping" | "draining")
            || (!st.instance_id.is_empty() && ns.instance_id != st.instance_id)
        {
            if let Some(res) = mailbox.read_task_result(id)? {
                self.finished.insert(id.into(), res);
            } else {
                self.lose(id, &st.node, "went offline");
            }
            return Ok(());
        }
        let now = Instant::now();
        let entry = self.node_seq_watch.entry(st.node.clone()).or_insert((ns.heartbeat_seq, now));
        if ns.heartbeat_seq != entry.0 {
            *entry = (ns.heartbeat_seq, now);
        } else if now.saturating_duration_since(entry.1) >= opts.dead_after {
            self.lose(id, &st.node, &format!("has been silent for {}", format_duration(opts.dead_after.as_secs())));
        }
        Ok(())
    }

    fn lose(&mut self, id: &str, node: &str, what: &str) {
        self.lost.insert(id.into(), format!("worker {node} {what}. {}", lost_advice(node)));
    }

    /// Tell people and agents early if nothing can run a queued task. A busy
    /// worker still counts, since it becomes free.
    fn check_workers(&mut self, mailbox: &Mailbox, opts: &WaitOptions, id: &str) -> Result<()> {
        let pause = opts.no_worker_after.min(Duration::from_secs(10)) / 2;
        if self.checked.get(id).is_some_and(|at| at.elapsed() < pause) {
            return Ok(());
        }
        self.checked.insert(id.into(), Instant::now());
        let Some(spec) = mailbox.read_task_spec(id)? else { return Ok(()) };
        let found = Scheduling::snapshot(mailbox, &spec)?;
        if !found.matching_nodes.is_empty() {
            self.stranded.remove(id);
            return Ok(());
        }
        let reason = found.waiting_for();
        if !self.stranded.contains_key(id) {
            notice(format_args!("no live worker can run {id} ({reason})"));
        }
        self.stranded.entry(id.into()).or_insert_with(|| (Instant::now(), String::new())).1 = reason;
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

        println!("{id}  {}", state(io::stdout(), r.status.as_str()));
        print_result(r, output_directory(mailbox, id).as_deref());
        print_next(id, r);
        if !r.stdout_tail.is_empty() {
            println!("  last lines of output:\n{}", plain_lines(&r.stdout_tail));
        }
    }
    Ok(())
}

/// Blocks until specified task(s) reach a terminal state.
///
/// Uses the waiter's own monotonic `Instant` against worker `heartbeat_seq` so
/// cross-node clock skew never triggers false worker-dead exits.
///
/// Exit codes: `0` ok, `1` failed, `2` worker lost or canceled, `3` job or mailbox not readable,
/// `4` no live worker can run it, `124` wait timeout.
pub fn cluster_wait(mailbox: &Mailbox, task_ids: &[String], opts: WaitOptions) -> Result<i32> {
    ensure!(!task_ids.is_empty(), "specify at least one job ID to wait for");
    // Each result is keyed by ID, so count and poll each requested task only once.
    let task_ids: BTreeSet<_> = task_ids.iter().collect();
    let start = Instant::now();
    let mut last_report = start;
    let mut tracker = WaitTracker { show_changes: io::stderr().is_terminal() && !opts.json, ..WaitTracker::default() };
    loop {
        for id in &task_ids {
            tracker.poll_task(mailbox, &opts, id)?;
        }
        let report_error = |error, task_id, reasons| {
            print_json(&WaitErrorOut { error, task_id, reasons, finished: &tracker.finished })
        };
        if let Some((id, reason)) = &tracker.cleanup_unconfirmed {
            if opts.json {
                report_error("cleanup_unconfirmed", Some(id), None)?;
            } else {
                error(format_args!("{id}: {reason}"));
            }
            return Ok(2);
        }
        if !tracker.lost.is_empty() {
            if opts.json {
                report_error("worker_lost", None, Some(&tracker.lost))?;
            } else {
                for (id, reason) in &tracker.lost {
                    error(format_args!("{id}: {reason}"));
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
                report_error(
                    "wait_timeout",
                    task_ids.first().filter(|_| task_ids.len() == 1).map(|id| id.as_str()),
                    None,
                )?;
            } else {
                eprintln!("wait timed out after {limit}s ({}/{} finished)", tracker.finished.len(), task_ids.len());
            }
            return Ok(124);
        }
        if !opts.json && last_report.elapsed() >= Duration::from_secs(30) {
            let elapsed = format_duration(start.elapsed().as_secs());
            let queued = tracker.states.values().filter(|s| *s == "queued").count();
            eprintln!("waiting {elapsed}  {}/{} finished  {queued} queued", tracker.finished.len(), task_ids.len());
            last_report = Instant::now();
        }
        // Give up once nothing that is left could run. The tasks stay queued.
        let open = task_ids.iter().filter(|id| !tracker.finished.contains_key(id.as_str()));
        let stranded =
            |id: &&String| tracker.stranded.get(*id).is_some_and(|(since, _)| since.elapsed() >= opts.no_worker_after);
        if open.clone().all(stranded) {
            let reasons = tracker.stranded.iter().map(|(id, (_, reason))| (id.clone(), reason.clone())).collect();
            if opts.json {
                report_error("no_worker", None, Some(&reasons))?;
            } else {
                error("stopped waiting. Everything stays queued and runs once a suitable worker starts");
            }
            return Ok(4);
        }
        let mut sleep = opts.poll_interval;
        for (id, (since, unreadable)) in &tracker.missing {
            if since.elapsed() < opts.visibility_timeout {
                continue;
            }
            if let Some(reason) = unreadable {
                if opts.json {
                    report_error("mailbox_unreadable", Some(id), None)?;
                }
                error(format_args!("stopped waiting, because the mailbox cannot be read: {reason}"));
            } else if opts.json {
                report_error("task_not_visible", Some(id), None)?;
            } else {
                let limit = opts.visibility_timeout.as_secs();
                error(format_args!("no job `{id}` in {} for {limit}s. Is it mounted?", mailbox.root().display()));
            }
            return Ok(3);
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
            TerminalStatus::Canceled | TerminalStatus::Crashed => code = 2,
            TerminalStatus::Failed | TerminalStatus::TimedOut => return Ok(1),
        }
    }
    Ok(code)
}

// Search backwards in bounded blocks. Tail preserves the original bytes
// and leaves a partial final line open for the next follow poll.
fn tail_offset(file: &mut File, mut lines: usize) -> Result<u64> {
    let end = file.metadata()?.len();
    if lines == 0 {
        return Ok(end);
    }
    let mut buffer = [0; 8192];
    let mut pos = end;
    while pos > 0 {
        let count = pos.min(buffer.len() as u64);
        pos -= count;
        file.seek(SeekFrom::Start(pos))?;
        let chunk = buffer.get_mut(..usize::try_from(count)?).context("invalid log block length")?;
        file.read_exact(chunk)?;
        for (i, &byte) in chunk.iter().enumerate().rev() {
            let next = pos + i as u64 + 1;
            if byte == b'\n' && next != end {
                lines -= 1;
                if lines == 0 {
                    return Ok(next);
                }
            }
        }
    }
    Ok(0)
}

fn open_log(mailbox: &Mailbox, id: &str, name: &str, published: bool) -> Result<File> {
    let dir = if published { mailbox.delivery_dir(id)?.context("missing selection")? } else { mailbox.live_dir(id)? };
    Ok(File::open(dir.join(name))?)
}

pub fn cluster_logs(mailbox: &Mailbox, task_id: &str, stderr: bool, tail: Option<usize>, follow: bool) -> Result<()> {
    validate_id(task_id)?;
    let fname = if stderr { "stderr.log" } else { "stdout.log" };
    ensure!(mailbox.task(task_id)?.is_some(), "job `{task_id}` not found");
    let mut out = io::stdout().lock();
    let mut offset = 0;
    let mut tail = tail;
    let mut tracker = WaitTracker::default();
    let mut stream_missing = None;
    loop {
        // Use the same read-only liveness checks as wait, then drain the logs.
        if follow {
            let opts = WaitOptions::default();
            tracker.poll_task(mailbox, &opts, task_id)?;
            if tracker.missing.get(task_id).is_some_and(|(since, _)| since.elapsed() >= opts.visibility_timeout) {
                bail!("job `{task_id}` no longer visible. Check the mailbox before retrying");
            }
        }
        let done = !follow || tracker.finished.contains_key(task_id);
        if tracker.missing.contains_key(task_id) {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        let task = mailbox.task(task_id)?.context("job no longer visible")?;
        let selected = matches!(task.result, Some(Terminal::Published(_)));
        if task.result == Some(Terminal::Crashed) && offset == 0 {
            notice("the worker died, so this log may be incomplete");
        }
        if task.result == Some(Terminal::CanceledQueued) {
            notice(format_args!("{task_id} was canceled before it started, so it has no logs"));
            return Ok(());
        }
        let stream = match open_log(mailbox, task_id, fname, selected) {
            Ok(file) => Some(file),
            Err(e) if is_not_found(&e) => {
                if selected {
                    let since = stream_missing.get_or_insert_with(Instant::now);
                    if !follow || since.elapsed() >= Duration::from_secs(60) {
                        bail!(
                            "the {fname} of job `{task_id}` is not there. Maybe `podly cluster cleanup --logs` deleted it"
                        );
                    }
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
                None
            }
            Err(e) => return Err(e),
        };
        if let Some(mut file) = stream {
            if let Some(n) = tail.take() {
                offset = tail_offset(&mut file, n)?;
            }
            file.seek(SeekFrom::Start(offset))?;
            offset += io::copy(&mut file, &mut out)?;
            out.flush()?;
        } else if !follow {
            ensure!(!mailbox.is_queued(task_id)?, "job `{task_id}` is still queued (no {fname} yet)");
            notice(format_args!("no {fname} available for {task_id}"));
        }
        if let Some((id, reason)) =
            tracker.cleanup_unconfirmed.as_ref().map(|(id, r)| (id, r)).or_else(|| tracker.lost.iter().next())
        {
            bail!("{id}: {reason}");
        }
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}
