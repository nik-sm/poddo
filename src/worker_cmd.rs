use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use clap::Args;

use crate::{
    cli::App,
    config::{
        AppPaths, NodeConfig, WorkspaceLocation, resolve_linux_bin, resolve_optional_mailbox, resolve_settings, slug,
    },
    doctor::{GpuSelection, print_doctor_report, run_doctor},
    mailbox::{Mailbox, join_u32},
    output::{notice, print_json},
    runner::{ArgList, HostEnv, Podman, cpu_isa, logical_cpus, mem_gb},
    sandbox::{
        SessionKind, SessionLock, SessionNames, build_session_run_args, check_selinux, podman_exec, prepare_images,
        remove_session,
    },
    worker::WorkerConfig,
};

#[derive(Debug, Clone, Default, Args)]
pub struct WorkerPathGpuArgs {
    /// Project root containing .poddo/ (defaults to discovery from the current directory)
    #[arg(long, value_name = "DIR")]
    pub project: Option<PathBuf>,
    /// Shared mailbox directory (rw; e.g. NFS, SSHFS, SMB, or local dir)
    #[arg(long, value_name = "PATH", help_heading = "Paths & Storage")]
    pub mailbox: Option<PathBuf>,
    /// Optional shared read-only dataset directory cached locally on demand
    #[arg(long, value_name = "PATH", help_heading = "Paths & Storage")]
    pub shared_data: Option<PathBuf>,
    /// Fast node-local scratch directory for task workdirs, data cache, and large artifacts
    #[arg(long, value_name = "PATH", help_heading = "Paths & Storage")]
    pub scratch: Option<PathBuf>,
    /// GPU mode: none, auto, or comma-separated indices (e.g. 0,1)
    #[arg(long, value_name = "MODE", help_heading = "Resources")]
    pub gpus: Option<String>,
}

#[derive(Debug, Clone, Default, Args)]
pub struct WorkerNodeArgs {
    /// Worker node name in the cluster (default: host short hostname)
    #[arg(long, value_name = "NAME", help_heading = "Container & Config")]
    pub name: Option<String>,
    #[command(flatten)]
    pub common: WorkerPathGpuArgs,
    /// Soft storage budget in GB for concurrent task disk_gb reservations (default: live free space)
    #[arg(long, value_name = "GB", help_heading = "Paths & Storage")]
    pub scratch_gb: Option<u64>,
    /// Total logical CPUs advertised by this worker (default: host CPUs minus 2)
    #[arg(long, value_name = "N", help_heading = "Resources")]
    pub cpus: Option<u32>,
    /// Total RAM in GB advertised by this worker (default: 90% of host RAM)
    #[arg(long, value_name = "GB", help_heading = "Resources")]
    pub ram_gb: Option<u64>,
    /// Extra node capability tag for scheduling filters (repeatable)
    #[arg(long = "tag", value_name = "TAG", help_heading = "Resources")]
    pub tags: Vec<String>,
    /// Replace an already-running worker with the same name
    #[arg(long, help_heading = "Container & Config")]
    pub force: bool,
}

#[derive(Debug, Clone, Default, Args)]
pub struct RegisterArgs {
    #[command(flatten)]
    pub node: WorkerNodeArgs,
    /// Run worker container with --network none
    #[arg(long, help_heading = "Container & Config")]
    pub offline: bool,
    /// Persist flags to worker_config.toml (or --config FILE)
    #[arg(long, help_heading = "Container & Config")]
    pub save: bool,
    /// Skip preflight doctor checks
    #[arg(long, help_heading = "Container & Config")]
    pub skip_doctor: bool,
    /// Optional static Linux poddo binary path (for macOS containerized tests)
    #[arg(long = "poddo-linux-bin", value_name = "FILE", hide = true)]
    pub linux_bin: Option<PathBuf>,
}

fn resolve_node_name(arg: Option<&str>, saved: &NodeConfig, env: &dyn HostEnv) -> String {
    arg.map(ToOwned::to_owned).or_else(|| saved.name.clone()).unwrap_or_else(|| env.hostname())
}

fn make_session_names(paths: &AppPaths, node: &str) -> SessionNames {
    SessionNames::new(&paths.state_dir, &format!("worker-{}", slug(node)))
}

fn worker_session_names(
    app: App<'_>,
    cfg_file: &Path,
    name_arg: Option<&str>,
) -> Result<(String, NodeConfig, SessionNames)> {
    let App { env, paths, .. } = app;
    let saved = NodeConfig::load(cfg_file)?;
    let name = resolve_node_name(name_arg, &saved, env);
    let names = make_session_names(paths, &name);
    Ok((name, saved, names))
}

impl WorkerPathGpuArgs {
    fn resolve(self, path: &Path, env: &dyn HostEnv, in_container: bool) -> Result<NodeConfig> {
        let mut cfg = NodeConfig::load(path)?;
        cfg.project = self.project.or(cfg.project);
        cfg.mailbox = resolve_optional_mailbox(self.mailbox.as_deref(), &cfg, env, in_container);
        cfg.shared_data = self
            .shared_data
            .or(cfg.shared_data)
            .or_else(|| (in_container && Path::new("/shared-data").is_dir()).then(|| PathBuf::from("/shared-data")));
        cfg.scratch = self.scratch.or(cfg.scratch);
        cfg.gpus = self.gpus.or(cfg.gpus);
        Ok(cfg)
    }
}

pub(crate) fn resolve_worker_config(
    app: App<'_>,
    n: WorkerNodeArgs,
    cfg_file: &Path,
    gpu_model_override: Option<String>,
    in_container_fallback: bool,
) -> Result<(WorkerConfig, NodeConfig, GpuSelection)> {
    let env = app.env;
    let mut saved = n.common.resolve(cfg_file, env, in_container_fallback)?;
    let name = resolve_node_name(n.name.as_deref(), &saved, env);
    let mailbox = saved
        .mailbox
        .clone()
        .ok_or_else(|| anyhow::anyhow!("missing --mailbox PATH (or set `mailbox` in {})", cfg_file.display()))?;
    let scratch = saved.scratch.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "missing --scratch PATH (fast node-local directory for task workdirs and data cache, e.g. /scratch/poddo-scratch or ~/poddo-scratch; or set `scratch` in {})",
            cfg_file.display()
        )
    })?;
    let detected = logical_cpus();
    let def_cpus = if detected > 2 { detected - 2 } else { detected.max(1) };
    let def_ram = ((mem_gb().0 * 90) / 100).max(1);

    let gpus = GpuSelection::parse(saved.gpus.as_deref().unwrap_or("none"))?;
    let host_gpus = if gpus.is_enabled() { env.host_gpus() } else { Vec::new() };
    let gpu_ids = gpus.resolve_ids(&host_gpus);
    let gpu_model = gpu_model_override.or_else(|| host_gpus.first().map(|g| g.name.clone()));

    if !n.tags.is_empty() {
        saved.tags = n.tags;
    }
    let user_tags = &saved.tags;
    let tags = if in_container_fallback && !user_tags.is_empty() {
        user_tags.clone()
    } else {
        let kind = if gpu_ids.is_empty() { "cpu" } else { "gpu" };
        let mut tag_set = BTreeSet::from([cpu_isa(), kind.into()]);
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
        force_takeover: n.force,
        ..WorkerConfig::with_defaults(name, mailbox, scratch)
    };
    // Keep user tags and GPU selection in the file, detected capabilities in the runtime config.
    saved.name = Some(cfg.node.clone());
    saved.scratch_gb = cfg.scratch_gb;
    saved.cpus = Some(cfg.cpus);
    saved.ram_gb = Some(cfg.ram_gb);
    Ok((cfg, saved, gpus))
}

fn worker_location(cwd: &Path, saved: &mut NodeConfig) -> Result<WorkspaceLocation> {
    let Some(project) = &mut saved.project else { return Ok(WorkspaceLocation::locate(cwd)) };
    let root = cwd.join(&*project);
    if !root.join(".poddo").is_dir() {
        bail!("expected a .poddo directory in {}", root.display());
    }
    *project = root.canonicalize()?;
    Ok(WorkspaceLocation::locate(project))
}

pub fn run_worker_doctor(app: App<'_>, cfg_file: &Path, args: WorkerPathGpuArgs, json: bool) -> Result<i32> {
    let App { env, paths, cwd, .. } = app;
    paths.setup()?;
    let mut saved = args.resolve(cfg_file, env, false)?;
    let loc = worker_location(cwd, &mut saved)?;
    let settings = resolve_settings(paths, &loc, false, &[], &[])?;

    let gpus = GpuSelection::parse(saved.gpus.as_deref().unwrap_or("none"))?;
    let report = run_doctor(app, &saved, &gpus, &settings.all_opts);
    if json {
        print_json(&report)?;
    } else {
        print_doctor_report(&report);
    }
    Ok(i32::from(report.failed > 0))
}

fn append_worker_run_cmd(args: &mut ArgList, image: &str, container_bin: &str, wcfg: &WorkerConfig) {
    args.extend_str(["-d", image, container_bin, "worker", "run"])
        .kv("--name", &wcfg.node)
        .kv("--mailbox", "/mailbox")
        .kv("--scratch", "/poddo-scratch")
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
            args.kv("--gpu-model", model);
        }
    }
    for t in &wcfg.tags {
        args.kv("--tag", t);
    }
    if wcfg.force_takeover {
        args.push("--force");
    }
}

fn wait_worker_online(runner: &dyn Podman, names: &SessionNames, wcfg: &WorkerConfig) -> Result<()> {
    let mb = Mailbox::new(&wcfg.mailbox);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !runner.running(&names.agent) {
            let logs = runner.logs(&names.agent);
            bail!("worker container exited immediately:\n{logs}");
        }
        if mb.read_node_status(&wcfg.node).ok().flatten().is_some_and(|ns| ns.state == "online") {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

pub fn register_worker(app: App<'_>, cfg_file: &Path, args: RegisterArgs) -> Result<()> {
    let App { runner, env, paths, cwd } = app;
    paths.setup()?;
    runner.check_available()?;

    let (wcfg, mut saved, gpus) = resolve_worker_config(app, args.node, cfg_file, None, false)?;
    let offline = args.offline || saved.offline.unwrap_or(false);
    let loc = worker_location(cwd, &mut saved)?;
    let mut settings = resolve_settings(paths, &loc, offline, &[], &[])?;
    if !wcfg.gpu_ids.is_empty() && !settings.all_opts.iter().any(|o| o.starts_with("--device=nvidia.com/gpu")) {
        settings.all_opts.push("--device=nvidia.com/gpu=all".into());
    }
    settings.print_notices();

    if !args.skip_doctor {
        let report = run_doctor(app, &saved, &gpus, &settings.all_opts);
        if report.failed > 0 {
            print_doctor_report(&report);
            bail!("worker doctor failed ({} issue(s)); fix above or pass --skip-doctor", report.failed);
        }
    }

    if args.save {
        saved.offline = Some(offline);
        saved.gpus.get_or_insert_with(|| "none".into());
        saved.save(cfg_file)?;
        notice(format_args!("saved worker configuration to {}", cfg_file.display()));
    }

    check_selinux(env, paths, &settings.all_opts)?;
    fs::create_dir_all(&wcfg.scratch)?;

    let names = make_session_names(paths, &wcfg.node);
    let _lock = SessionLock::acquire(&names)?;

    if runner.running(&names.agent) && !wcfg.force_takeover {
        bail!(
            "worker container {} is already running; run `poddo worker unregister` first (or pass --force)",
            names.agent
        );
    }
    remove_session(runner, &names, None);
    prepare_images(runner, paths, &settings)?;

    let mut extra_binds =
        vec![(wcfg.mailbox.clone(), "/mailbox", "rw"), (wcfg.scratch.clone(), "/poddo-scratch", "rw")];
    if let Some(ref sd) = wcfg.shared_data {
        extra_binds.push((sd.clone(), "/shared-data", "ro"));
    }
    let container_bin = if let Some(bin) = resolve_linux_bin(env, args.linux_bin.as_deref()) {
        extra_binds.push((bin, "/usr/local/bin/poddo", "ro"));
        "/usr/local/bin/poddo"
    } else {
        "poddo"
    };

    let (mut podman_args, guard) =
        build_session_run_args(app, &loc, &settings, &names, SessionKind::Worker, &[], &extra_binds)?;
    append_worker_run_cmd(&mut podman_args, &settings.image, container_bin, &wcfg);

    runner.checked(&podman_args.refs(), &format!("failed to start worker container {}", names.agent))?;
    wait_worker_online(runner, &names, &wcfg)?;
    guard.persist();

    notice(format_args!("registered worker `{}` (container {}, {})", wcfg.node, names.agent, wcfg.resource_summary()));
    Ok(())
}

pub fn unregister_worker(
    app: App<'_>,
    cfg_file: &Path,
    name_arg: Option<&str>,
    mailbox_arg: Option<&Path>,
    force: bool,
) -> Result<()> {
    let App { runner, env, paths, .. } = app;
    paths.setup()?;
    runner.check_available()?;
    let (name, saved, names) = worker_session_names(app, cfg_file, name_arg)?;
    let _lock = SessionLock::acquire_worker(&names, force)?;
    remove_session(runner, &names, None);

    if let Some(p) = resolve_optional_mailbox(mailbox_arg, &saved, env, false) {
        let mb = Mailbox::new(p);
        if let Ok(Some(mut ns)) = mb.read_node_status(&name) {
            ns.state = "offline".into();
            ns.running_tasks.clear();
            ns.exclusive_task = None;
            let _ = mb.write_node_status(&ns);
        }
    }
    notice(format_args!("unregistered worker `{name}` (removed {})", names.agent));
    Ok(())
}

pub fn worker_logs(
    app: App<'_>,
    cfg_file: &Path,
    name_arg: Option<&str>,
    follow: bool,
    tail: Option<usize>,
) -> Result<i32> {
    let runner = app.runner;
    runner.check_available()?;
    let (_, _, names) = worker_session_names(app, cfg_file, name_arg)?;
    let mut args = ArgList::new();
    args.push("logs");
    if follow {
        args.push("-f");
    }
    if let Some(n) = tail {
        args.kv("--tail", n);
    }
    args.push(names.agent);
    runner.status(&args.refs())
}

pub fn worker_shell(app: App<'_>, cfg_file: &Path, name_arg: Option<&str>, cmd: &[String]) -> Result<i32> {
    let runner = app.runner;
    runner.check_available()?;
    let (_, _, names) = worker_session_names(app, cfg_file, name_arg)?;
    if !runner.running(&names.agent) {
        bail!("worker container {} is not running", names.agent);
    }
    podman_exec(runner, &names.agent, None, &[], cmd)
}
