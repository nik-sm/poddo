//! This host's worker. `start` and `stop` only need its container and the
//! mailbox. See place.rs for the rule that decides when a worker is dead.
mod place;
mod start;
mod stop;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
pub use start::start_worker;
pub use stop::{StopArgs, stop_worker};

use crate::{
    cli::App,
    config::{NodeConfig, WorkspaceLocation, resolve_optional_mailbox, resolve_settings, slug},
    doctor::{GpuSelection, run_doctor},
    mailbox::{atomic_write_json, join_u32, read_json},
    output::{notice, print_json},
    runner::{ArgList, HostEnv, Podman, cpu_tags, logical_cpus, mem_gb},
    sandbox::{Container, SessionNames, podman_exec},
    worker::WorkerConfig,
};

#[derive(Debug, Clone, Default, Args)]
pub struct WorkerPathGpuArgs {
    /// Folder with .podly/ whose image to use (default: this project, then the saved one)
    #[arg(long, value_name = "DIR")]
    pub project: Option<PathBuf>,
    /// Writable shared mailbox directory
    #[arg(long, value_name = "PATH", help_heading = "Paths & Storage")]
    pub mailbox: Option<PathBuf>,
    /// Read-only datasets to copy on demand
    #[arg(long, value_name = "PATH", help_heading = "Paths & Storage")]
    pub shared_data: Option<PathBuf>,
    /// Fast local folder where jobs run
    #[arg(long, value_name = "PATH", help_heading = "Paths & Storage")]
    pub scratch: Option<PathBuf>,
    /// GPUs: none, auto or indices such as 0,1
    #[arg(long, value_name = "MODE", help_heading = "Resources")]
    pub gpus: Option<String>,
}

#[derive(Debug, Clone, Default, Args)]
pub struct WorkerNodeArgs {
    /// Worker name (default: short hostname)
    #[arg(long, value_name = "NAME", help_heading = "Container & Config")]
    pub name: Option<String>,
    #[command(flatten)]
    pub common: WorkerPathGpuArgs,
    /// Scratch budget in GB (default: live free space)
    #[arg(long, value_name = "GB", help_heading = "Paths & Storage")]
    pub scratch_gb: Option<u64>,
    /// Logical CPUs (default: all but one)
    #[arg(long, value_name = "N", help_heading = "Resources")]
    pub cpus: Option<u32>,
    /// RAM in GB to schedule (default: 95%, leaving at least 2 GB)
    #[arg(long, value_name = "GB", help_heading = "Resources")]
    pub ram_gb: Option<u64>,
    /// Add a scheduling tag (repeatable)
    #[arg(long = "tag", value_name = "TAG", help_heading = "Resources")]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Default, Args)]
pub struct RegisterArgs {
    #[command(flatten)]
    pub node: WorkerNodeArgs,
    /// Run worker container with --network none
    #[arg(long, help_heading = "Container & Config")]
    pub offline: bool,
    /// Save settings to the worker config after startup
    #[arg(long, help_heading = "Container & Config")]
    pub save: bool,
    /// Skip preflight doctor checks
    #[arg(long, help_heading = "Container & Config")]
    pub skip_doctor: bool,
    /// Use new or changed .podly/ settings without asking
    #[arg(long, help_heading = "Container & Config")]
    pub trust: bool,
}

fn resolve_node_name(arg: Option<&str>, saved: &NodeConfig, env: &dyn HostEnv) -> String {
    arg.map(ToOwned::to_owned).or_else(|| saved.name.clone()).unwrap_or_else(|| env.hostname())
}

fn make_session_names(state: &Path, node: &str) -> SessionNames {
    use sha2::{Digest, Sha256};
    let mut id = slug(node);
    if id != node || id.len() > 128 {
        id.truncate(128);
        id.push_str(&format!(".{:x}", Sha256::digest(node.as_bytes())));
    }
    SessionNames::new(state, &format!("worker.{id}"))
}

/// Without a name, take the only worker on this machine, whatever it is called.
fn worker_session_names(app: App<'_>, name_arg: Option<&str>) -> Result<(String, NodeConfig, SessionNames)> {
    let App { env, paths, runner, .. } = app;
    let saved = NodeConfig::load(&paths.worker_config_path)?;
    let mut name = resolve_node_name(name_arg, &saved, env);
    if name_arg.is_none() {
        let found = runner.checked(
            &["ps", "--all", "--filter", "label=podly.kind=worker", "--format", r#"{{index .Labels "podly.node"}}"#],
            "cannot list the workers on this machine",
        )?;
        let mut here = found.nonempty_lines();
        if here.is_empty() {
            // None is left. Repeat a stop of the only one that ever ran here.
            here = known(&paths.state_dir)?.into_keys().collect();
            if here.len() > 1 || here.contains(&name) {
                here.clear();
            }
        }
        match here.as_slice() {
            [only] => name.clone_from(only),
            [] => {}
            several => bail!("several workers run on this machine: {}. Choose one with --name", several.join(", ")),
        }
    }
    let names = make_session_names(&paths.state_dir, &name);
    Ok((name, saved, names))
}

impl WorkerPathGpuArgs {
    fn resolve(self, app: App<'_>, in_container: bool) -> Result<NodeConfig> {
        let mut cfg = NodeConfig::load(&app.paths.worker_config_path)?;
        // The project of this folder comes before the saved one, which serves a start after a reboot.
        let here = WorkspaceLocation::locate(app.cwd);
        cfg.project = self.project.or_else(|| here.local_dir.is_some().then_some(here.ws)).or(cfg.project);
        cfg.mailbox = resolve_optional_mailbox(self.mailbox.as_deref(), &cfg, app.env, in_container);
        cfg.shared_data = self
            .shared_data
            .or(cfg.shared_data)
            .or_else(|| (in_container && Path::new("/shared-data").is_dir()).then(|| PathBuf::from("/shared-data")));
        cfg.scratch = self.scratch.or(cfg.scratch);
        cfg.gpus = self.gpus.or(cfg.gpus);
        cfg.resolve_storage(app.cwd)?;
        Ok(cfg)
    }
}

pub(crate) fn resolve_worker_config(
    app: App<'_>,
    n: WorkerNodeArgs,
    gpu_model_override: Option<String>,
    in_container_fallback: bool,
) -> Result<(WorkerConfig, NodeConfig, GpuSelection)> {
    let env = app.env;
    let cfg_file = &app.paths.worker_config_path;
    let mut saved = n.common.resolve(app, in_container_fallback)?;
    let name = resolve_node_name(n.name.as_deref(), &saved, env);
    let mailbox = saved
        .mailbox
        .clone()
        .with_context(|| format!("missing --mailbox PATH (or set `mailbox` in {})", cfg_file.display()))?;
    let scratch = saved.scratch.clone().with_context(|| {
        format!(
            "missing --scratch PATH (fast node-local directory for job workdirs, e.g. /scratch/podly-scratch or ~/podly-scratch; or set `scratch` in {})",
            cfg_file.display()
        )
    })?;
    let (detected, ram) = (logical_cpus(), mem_gb());
    let (def_cpus, def_ram) = default_budget(detected, ram);

    let gpus = GpuSelection::parse(saved.gpus.as_deref().unwrap_or("none"))?;
    let host_gpus = if gpus.is_enabled() { env.host_gpus() } else { Vec::new() };
    let gpu_ids = gpus.resolve_ids(&host_gpus);
    let gpu_model = gpu_model_override.or_else(|| selected_model(&gpu_ids, &host_gpus));

    if !n.tags.is_empty() {
        saved.tags = n.tags;
    }
    let user_tags = &saved.tags;
    let tags = if in_container_fallback && !user_tags.is_empty() {
        user_tags.clone()
    } else {
        let kind = if gpu_ids.is_empty() { "cpu" } else { "gpu" };
        let mut tag_set: BTreeSet<_> = cpu_tags().into_iter().chain([kind.into()]).collect();
        if !gpu_ids.is_empty()
            && let Some(model) = gpu_model.as_deref().map(slug).filter(|s| !s.is_empty())
        {
            tag_set.insert(model);
        }
        tag_set.extend(user_tags.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).map(ToOwned::to_owned));
        tag_set.into_iter().collect()
    };

    let cfg = WorkerConfig {
        scratch_gb: n.scratch_gb.or(saved.scratch_gb),
        shared_data: saved.shared_data.clone(),
        cpus: n.cpus.or(saved.cpus).unwrap_or(def_cpus),
        ram_gb: n.ram_gb.or(saved.ram_gb).unwrap_or(def_ram),
        gpu_ids,
        gpu_model,
        tags,
        ..WorkerConfig::with_defaults(name, mailbox, scratch)
    };
    if !in_container_fallback {
        eprintln!("                  CPUs    RAM");
        eprintln!("  Host            {detected:>4}  {ram:>4}G");
        eprintln!("  Worker budget   {:>4}  {:>4}G", cfg.cpus, cfg.ram_gb);
        if cfg.cpus > detected || cfg.ram_gb > ram {
            notice("Worker budget exceeds detected capacity. Check --cpus and --ram-gb.");
        }
    }
    // Keep user tags and GPU selection in the file, detected capabilities in the runtime config.
    saved.name = Some(cfg.node.clone());
    saved.scratch_gb = cfg.scratch_gb;
    saved.cpus = Some(cfg.cpus);
    saved.ram_gb = Some(cfg.ram_gb);
    Ok((cfg, saved, gpus))
}

/// Leave a little for the system and for the worker itself.
fn default_budget(cpus: u32, ram_gb: u64) -> (u32, u64) {
    let reserve = ram_gb.div_ceil(20).max(2);
    (cpus.saturating_sub(1).max(1), ram_gb.saturating_sub(reserve).max(1))
}

#[test]
fn default_budgets_leave_room_for_the_system() {
    for ((cpus, ram), expected) in
        [((1, 1), (1, 1)), ((2, 4), (1, 2)), ((8, 16), (7, 14)), ((32, 64), (31, 60)), ((128, 1000), (127, 950))]
    {
        assert_eq!(default_budget(cpus, ram), expected);
    }
}

fn worker_location(cwd: &Path, saved: &mut NodeConfig) -> Result<WorkspaceLocation> {
    let Some(project) = &mut saved.project else { return Ok(WorkspaceLocation::locate(cwd)) };
    let root = cwd.join(&*project);
    ensure!(root.join(".podly").is_dir(), "expected a .podly directory in {}", root.display());
    *project = root.canonicalize()?;
    Ok(WorkspaceLocation::locate(project))
}

pub fn run_worker_doctor(app: App<'_>, args: WorkerPathGpuArgs, json: bool) -> Result<i32> {
    let App { paths, cwd, .. } = app;
    paths.setup()?;
    let mut saved = args.resolve(app, false)?;
    let loc = worker_location(cwd, &mut saved)?;
    let settings = resolve_settings(paths, &loc, false, &[], &[])?;

    let gpus = GpuSelection::parse(saved.gpus.as_deref().unwrap_or("none"))?;
    let report = run_doctor(app, &saved, &gpus, &settings.all_opts);
    if json {
        print_json(&report)?;
    } else {
        report.print();
    }
    Ok(i32::from(!report.issues.is_empty()))
}

fn append_worker_run_cmd(args: &mut ArgList, image: &str, wcfg: &WorkerConfig) {
    // Otherwise rootless Podman can start a separate pause process for each task's TMPDIR.
    args.kv("--tmpfs", "/run/user/1000:rw,mode=0700,U")
        .env("XDG_RUNTIME_DIR=/run/user/1000")
        .extend_str(["-d", image, "/usr/local/bin/podly", "worker", "run"])
        .push(format!("--name={}", wcfg.node))
        .kv("--mailbox", "/mailbox")
        .kv("--scratch", "/podly-scratch")
        .kv("--cpus", wcfg.cpus)
        .kv("--ram-gb", wcfg.ram_gb);
    if let Some(cap) = wcfg.scratch_gb {
        args.kv("--scratch-gb", cap);
    }
    if wcfg.shared_data.is_some() {
        args.kv("--shared-data", "/shared-data");
    }
    if wcfg.gpu_ids.is_empty() {
        args.kv("--gpus", "none");
    } else {
        args.kv("--gpus", join_u32(&wcfg.gpu_ids));
        if let Some(ref model) = wcfg.gpu_model {
            args.push(format!("--gpu-model={model}"));
        }
    }
    for t in &wcfg.tags {
        args.push(format!("--tag={t}"));
    }
}

fn save_config(save: bool, saved: &mut NodeConfig, offline: bool, cfg_file: &Path, node: &str) -> Result<()> {
    if save {
        saved.offline = Some(offline);
        saved.gpus.get_or_insert_with(|| "none".into());
        saved
            .save(cfg_file)
            .with_context(|| format!("worker `{node}` is running, but could not save {}", cfg_file.display()))?;
        notice(format_args!("saved worker config to {}", cfg_file.display()));
    }
    Ok(())
}

/// The worker container, running or not. Never one of somebody else.
fn inspect_worker(runner: &dyn Podman, names: &SessionNames, name: &str) -> Result<Option<Container>> {
    let Some(c) = Container::inspect(runner, &names.agent)? else { return Ok(None) };
    ensure!(
        c.label("podly.kind").is_some_and(|k| k == "worker") && c.label("podly.node").is_some_and(|n| n == name),
        "container {} is not worker `{name}`",
        names.agent
    );
    Ok(Some(c))
}

// The mailbox of every worker ever started here, so that `podly worker stop`
// can be repeated and can tell a typo from a stopped worker.
fn remember(state: &Path, names: &SessionNames, name: &str, mailbox: &Path) -> Result<()> {
    atomic_write_json(&state.join("workers").join(format!("{}.json", names.id)), &(name, mailbox))
}

fn known(state: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let dir = state.join("workers");
    if !dir.try_exists()? {
        return Ok(BTreeMap::new());
    }
    Ok(fs::read_dir(dir)?.flatten().filter_map(|entry| read_json(&entry.path()).ok()).collect())
}

fn worker_id(app: App<'_>, name_arg: Option<&str>) -> Result<String> {
    app.runner.check_available()?;
    let (name, _, names) = worker_session_names(app, name_arg)?;
    let c = inspect_worker(app.runner, &names, &name)?;
    Ok(c.with_context(|| format!("no worker named `{name}` runs on this machine"))?.id)
}

pub fn worker_logs(app: App<'_>, name_arg: Option<&str>, follow: bool, tail: Option<usize>) -> Result<i32> {
    let runner = app.runner;
    let cid = worker_id(app, name_arg)?;
    let mut args = ArgList::new();
    args.push("logs");
    if follow {
        args.push("-f");
    }
    if let Some(n) = tail {
        args.kv("--tail", n);
    }
    args.push(cid);
    runner.status(&args.refs())
}

pub fn worker_shell(app: App<'_>, name_arg: Option<&str>, cmd: &[String]) -> Result<i32> {
    let runner = app.runner;
    let cid = worker_id(app, name_arg)?;
    ensure!(runner.check_running(&cid)?, "worker container {cid} is not running");
    podman_exec(app, &cid, None, cmd)
}

fn selected_model(ids: &[u32], inventory: &[crate::runner::GpuInfo]) -> Option<String> {
    let lookup = |id: &u32| inventory.iter().find(|g| g.index == *id).map(|g| g.name.as_str());
    let model = lookup(ids.first()?)?;
    ids.iter().all(|id| lookup(id) == Some(model)).then(|| model.to_owned())
}

#[test]
fn only_tag_models_shared_by_all_selected_devices() {
    use crate::runner::GpuInfo;
    let devices = [GpuInfo { index: 0, name: "A".into() }, GpuInfo { index: 1, name: "B".into() }];
    assert_eq!(selected_model(&[1], &devices).as_deref(), Some("B"));
    assert_eq!(selected_model(&[0, 1], &devices), None);
    assert_eq!(selected_model(&[0, 2], &devices), None);
}
