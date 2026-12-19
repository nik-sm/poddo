use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

use anyhow::Result;
use clap::{
    Command, CommandFactory, Parser, Subcommand,
    builder::styling::{AnsiColor, Effects, Styles},
};
use serde::Serialize;

use crate::{
    assets::TASK_SPEC_MD,
    cluster_cmd::{
        SubmitArgs, WaitOptions, cluster_cancel, cluster_logs, cluster_nodes, cluster_status, cluster_submit,
        cluster_wait, cluster_watch,
    },
    config::{AppPaths, resolve_mailbox_dir},
    mailbox::Mailbox,
    output::{print_json, print_table},
    runner::{HostEnv, Podman},
    sandbox::{
        SandboxLaunchArgs, build_all_images, describe_sandbox, list_sandboxes, print_uninstall, run_init, run_once,
        run_sandbox, stop_sandbox,
    },
    worker::run_worker,
    worker_cmd::{
        RegisterArgs, WorkerNodeArgs, WorkerPathGpuArgs, register_worker, resolve_worker_config, run_worker_doctor,
        unregister_worker, worker_logs, worker_shell,
    },
};

#[derive(Debug, Subcommand)]
pub enum ImageCommand {
    /// Save base, proxy and current project images to a multi-image archive
    Export { file: PathBuf },
    /// Load a Poddo archive and tag the project image for this checkout
    Import { file: PathBuf },
}

const CLI_STYLES: Styles = Styles::styled()
    .header(AnsiColor::Yellow.on_default().effects(Effects::BOLD))
    .usage(AnsiColor::Yellow.on_default().effects(Effects::BOLD))
    .literal(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .placeholder(AnsiColor::Green.on_default());

#[derive(Debug, Parser)]
#[command(
    name = "poddo",
    version,
    about = "Rootless Podman sandbox and file-mailbox cluster scheduler for coding agents",
    styles = CLI_STYLES,
    after_help = include_str!("../docs/cli/poddo.txt").trim_end(),
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<TopCommand>,

    #[command(flatten)]
    pub launch: SandboxLaunchArgs,
}

#[derive(Debug, Subcommand)]
pub enum TopCommand {
    /// List all commands, including nested worker and cluster commands
    Commands {
        /// Include flag names in a machine-readable command index
        #[arg(long)]
        json: bool,
    },
    /// Start a single-use sandbox that cleans up when the command exits
    Once(SandboxLaunchArgs),
    /// Stop this folder's sandbox, or the one named NAME
    Stop {
        /// Optional sandbox name (from `poddo ls`)
        name: Option<String>,
    },
    /// List running sandboxes
    Ls {
        /// Emit running sandboxes as JSON
        #[arg(long)]
        json: bool,
    },
    /// Create .poddo/ templates in the current directory
    Init,
    /// Show selected settings, mounts, and blocked hosts for this folder
    Describe {
        /// Emit resolved settings and sandbox status as JSON
        #[arg(long)]
        json: bool,
    },
    /// Rebuild base, proxy, and project container images
    Build,
    /// Transfer local images between online and offline hosts
    Images {
        #[command(subcommand)]
        cmd: ImageCommand,
    },
    /// Print cleanup commands for containers, networks, images, volumes, and settings
    Uninstall,
    /// Run on the host to verify prerequisites and manage this machine's worker container
    #[command(after_help = include_str!("../docs/cli/worker.txt").trim_end())]
    Worker {
        /// Path to worker config TOML (default: ~/.config/poddo/worker_config.toml)
        #[arg(long, global = true, value_name = "FILE")]
        config: Option<PathBuf>,
        #[command(subcommand)]
        cmd: WorkerSubcommand,
    },
    /// Run inside a sandbox or on the host to inspect nodes and dispatch/monitor cluster tasks
    #[command(after_help = include_str!("../docs/cli/cluster.txt").trim_end())]
    Cluster {
        /// Shared mailbox directory (overrides PODDO_MAILBOX and worker_config.toml)
        #[arg(long, global = true, value_name = "PATH")]
        mailbox: Option<PathBuf>,
        #[command(subcommand)]
        cmd: ClusterSubcommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorkerSubcommand {
    /// Verify host prerequisites (Podman, linger, SELinux, mailbox, scratch, GPUs)
    Doctor {
        #[command(flatten)]
        args: WorkerPathGpuArgs,
        /// Emit checks and suggested fixes as JSON (exit 1 if any check fails)
        #[arg(long)]
        json: bool,
    },
    /// Register and start this machine's sandboxed worker container
    Register(Box<RegisterArgs>),
    /// Stop and remove this machine's worker container and mark it offline (leaves config untouched)
    Unregister {
        /// Remove a stale legacy lock directory before locking
        #[arg(long)]
        force: bool,
        /// Worker node name to unregister (default: config or hostname)
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Shared mailbox directory where node status is marked offline
        #[arg(long, value_name = "PATH")]
        mailbox: Option<PathBuf>,
    },
    /// Show logs of this machine's worker container
    Logs {
        /// Worker node name (default: config or hostname)
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Follow live container log output
        #[arg(short = 'f', long)]
        follow: bool,
        /// Show only the last N lines
        #[arg(long, value_name = "N")]
        tail: Option<usize>,
    },
    /// Open a shell (or run a command) inside this machine's running worker container
    Shell {
        /// Worker node name (default: config or hostname)
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Command to run inside the worker container after -- (default: zsh)
        #[arg(last = true, value_name = "CMD")]
        cmd: Vec<String>,
    },
    /// Run the worker directly here, without creating a sandbox (container entrypoint or trusted tests)
    Run {
        #[command(flatten)]
        node: Box<WorkerNodeArgs>,
        /// GPU model string reported in node status (e.g. "NVIDIA GPU")
        #[arg(long, value_name = "MODEL", hide = true)]
        gpu_model: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ClusterSubcommand {
    /// List registered worker nodes, available resources, and health
    Nodes {
        /// Emit node list as JSON
        #[arg(long)]
        json: bool,
    },
    /// Submit a task to the cluster mailbox
    #[command(after_help = include_str!("../docs/cli/submit.txt").trim_end())]
    Submit(Box<SubmitArgs>),
    /// Show overview of queued/running/recent tasks, or full details of one task
    Status {
        /// Optional task ID to inspect in full detail
        task_id: Option<String>,
        /// Include all finished tasks (default hides finished tasks beyond the 10 most recent)
        #[arg(long)]
        all: bool,
        /// Emit task status as JSON
        #[arg(long)]
        json: bool,
    },
    /// Block until one or more tasks finish (exit 0 ok, 1 failed, 2 worker dead/canceled, 3 not visible, 124 timeout)
    Wait {
        /// One or more task IDs to wait for
        #[arg(required = true)]
        task_ids: Vec<String>,
        /// Return as soon as any single listed task finishes
        #[arg(long)]
        any: bool,
        /// Maximum seconds to wait before exiting 124
        #[arg(long, value_name = "SEC")]
        timeout: Option<u64>,
        /// Emit completed TaskResult(s) as JSON
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued or running task
    Cancel {
        /// Task ID to cancel
        task_id: String,
        /// Emit cancel outcome as JSON
        #[arg(long)]
        json: bool,
    },
    /// Print or follow stdout (or --stderr) logs for a task
    Logs {
        /// Task ID whose logs to view
        task_id: String,
        /// Show stderr.log instead of stdout.log
        #[arg(long)]
        stderr: bool,
        /// Follow log output until the task finishes
        #[arg(short = 'f', long)]
        follow: bool,
        /// Show only the last N lines
        #[arg(long, value_name = "N")]
        tail: Option<usize>,
    },
    /// Live-refreshing dashboard of cluster nodes and active/recent tasks (Ctrl-C to exit)
    Watch {
        /// Refresh interval in seconds (default: 2)
        #[arg(short = 'n', long, default_value_t = 2, value_name = "SEC")]
        interval: u64,
        /// Include all finished tasks (default hides finished tasks beyond the 10 most recent)
        #[arg(long)]
        all: bool,
    },
    /// Print the built-in task specification and task.json schema
    Spec,
}

#[derive(Serialize)]
struct CommandInfo {
    command: String,
    about: String,
    usage: String,
    flags: Vec<String>,
}

fn collect_commands(cmd: &mut Command, entries: &mut Vec<CommandInfo>) {
    let mut flags = Vec::new();
    for arg in cmd.get_arguments().filter(|a| !a.is_hide_set()) {
        if let Some(short) = arg.get_short() {
            flags.push(format!("-{short}"));
        }
        if let Some(long) = arg.get_long() {
            flags.push(format!("--{long}"));
        }
    }
    entries.push(CommandInfo {
        command: cmd.get_bin_name().unwrap_or(cmd.get_name()).into(),
        usage: cmd.render_usage().to_string(),
        about: cmd.get_about().map(ToString::to_string).unwrap_or_default(),
        flags,
    });
    for sub in cmd.get_subcommands_mut() {
        if !sub.is_hide_set() && sub.get_name() != "help" {
            collect_commands(sub, entries);
        }
    }
}

fn list_commands(json: bool) -> Result<()> {
    let mut cmd = Cli::command();
    cmd.build(); // Propagate inherited flags such as --mailbox to each subcommand.
    let mut entries = Vec::new();
    collect_commands(&mut cmd, &mut entries);
    if json {
        return print_json(&entries);
    }
    let mut rows = Vec::new();
    for entry in entries {
        if matches!(entry.command.as_str(), "poddo" | "poddo worker" | "poddo cluster") {
            rows.push([String::new(), String::new()]);
        }
        rows.push([entry.command, entry.about]);
    }
    print_table(["COMMAND", "DESCRIPTION"], &rows);
    println!("\nAppend --help to any command for usage and options.");
    Ok(())
}

#[derive(Clone, Copy)]
pub struct App<'a> {
    pub runner: &'a dyn Podman,
    pub env: &'a dyn HostEnv,
    pub paths: &'a AppPaths,
    pub cwd: &'a Path,
}

pub fn dispatch(cli: Cli, runner: Arc<dyn Podman>, env: &dyn HostEnv, cwd: &Path) -> Result<i32> {
    let r = runner.as_ref();
    let paths = || AppPaths::resolve(env);
    let app = |paths| App { runner: r, env, paths, cwd };
    match cli.command {
        Some(TopCommand::Commands { json }) => list_commands(json)?,
        None => return run_sandbox(app(&paths()?), cli.launch),
        Some(TopCommand::Once(a)) => return run_once(app(&paths()?), a),
        Some(TopCommand::Stop { name }) => stop_sandbox(r, &paths()?, cwd, name.as_deref())?,
        Some(TopCommand::Ls { json }) => list_sandboxes(r, json)?,
        Some(TopCommand::Init) => run_init(&paths()?, env, cwd)?,
        Some(TopCommand::Describe { json }) => describe_sandbox(app(&paths()?), json)?,
        Some(TopCommand::Images { cmd }) => crate::sandbox::transfer_images(app(&paths()?), cmd)?,
        Some(TopCommand::Build) => build_all_images(r, &paths()?, cwd)?,
        Some(TopCommand::Uninstall) => print_uninstall(r, &paths()?),
        Some(TopCommand::Worker { config, cmd }) => {
            let mut paths = paths()?;
            if let Some(config) = config {
                paths.worker_config_path = config;
            }
            let app = app(&paths);
            let config = &paths.worker_config_path;
            match cmd {
                WorkerSubcommand::Doctor { args, json } => return run_worker_doctor(app, config, args, json),
                WorkerSubcommand::Register(args) => register_worker(app, config, *args)?,
                WorkerSubcommand::Unregister { name, mailbox, force } => {
                    unregister_worker(app, config, name.as_deref(), mailbox.as_deref(), force)?
                }
                WorkerSubcommand::Logs { name, follow, tail } => {
                    return worker_logs(app, config, name.as_deref(), follow, tail);
                }
                WorkerSubcommand::Shell { name, cmd } => return worker_shell(app, config, name.as_deref(), &cmd),
                WorkerSubcommand::Run { node, gpu_model } => {
                    let cfg = resolve_worker_config(app, *node, config, gpu_model, true)?.0;
                    run_worker(cfg, Some(runner), install_stop_flag())?
                }
            }
        }
        Some(TopCommand::Cluster { mailbox, cmd }) => return dispatch_cluster(cmd, mailbox.as_deref(), env, cwd),
    }
    Ok(0)
}

fn install_stop_flag() -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        let _ = signal_hook::flag::register(sig, Arc::clone(&stop));
    }
    stop
}

fn dispatch_cluster(cmd: ClusterSubcommand, mailbox: Option<&Path>, env: &dyn HostEnv, cwd: &Path) -> Result<i32> {
    let mb = || resolve_mailbox_dir(mailbox, &AppPaths::resolve(env)?, env).map(Mailbox::new);
    match cmd {
        ClusterSubcommand::Spec => print!("{TASK_SPEC_MD}"),
        ClusterSubcommand::Nodes { json } => cluster_nodes(&mb()?, json)?,
        ClusterSubcommand::Submit(sub) => return cluster_submit(&mb()?, cwd, *sub),
        ClusterSubcommand::Status { task_id, all, json } => cluster_status(&mb()?, task_id.as_deref(), all, json)?,
        ClusterSubcommand::Wait { task_ids, any, timeout, json } => {
            let opts = WaitOptions { any, timeout_sec: timeout, json, ..WaitOptions::default() };
            return cluster_wait(&mb()?, &task_ids, opts);
        }
        ClusterSubcommand::Cancel { task_id, json } => cluster_cancel(&mb()?, &task_id, json)?,
        ClusterSubcommand::Logs { task_id, stderr, follow, tail } => {
            cluster_logs(&mb()?, &task_id, stderr, tail, follow)?
        }
        ClusterSubcommand::Watch { interval, all } => cluster_watch(&mb()?, interval, all, &install_stop_flag())?,
    }
    Ok(0)
}
