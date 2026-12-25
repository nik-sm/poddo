use std::{
    fs,
    io::{self, Write},
    path::Path,
};

use anyhow::{Result, bail, ensure};
use clap::builder::styling::AnsiColor;
use serde::Serialize;

use crate::{
    cli::App,
    config::NodeConfig,
    mailbox::Mailbox,
    output::{heading, hint, ink},
    runner::{GpuInfo, username},
    sandbox::selinux_unhandled,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuSelection {
    None,
    Auto,
    Ids(Vec<u32>),
}

impl GpuSelection {
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim().to_ascii_lowercase();
        match s.as_str() {
            "" | "none" => Ok(Self::None),
            "auto" => Ok(Self::Auto),
            _ => {
                let mut ids = Vec::new();
                for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                    let Ok(id) = part.parse::<u32>() else {
                        bail!(
                            "invalid --gpus value `{raw}` (use `none`, `auto`, or comma-separated indices like `0,1,2`)"
                        );
                    };
                    ids.push(id);
                }
                ids.sort_unstable();
                ids.dedup();
                Ok(if ids.is_empty() { Self::None } else { Self::Ids(ids) })
            }
        }
    }

    pub fn is_enabled(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub fn resolve_ids(&self, host_gpus: &[GpuInfo]) -> Vec<u32> {
        match self {
            Self::None => Vec::new(),
            Self::Auto => host_gpus.iter().map(|g| g.index).collect(),
            Self::Ids(ids) => ids.clone(),
        }
    }
}

fn probe_mailbox(mb: &Path) -> Result<()> {
    if !mb.is_dir() {
        bail!("no such folder. Create it, or check that it is mounted");
    }
    use std::os::unix::fs::MetadataExt;

    use podly_db::{Change, Database, Outcome};

    // Validate the mailbox read-only. Exercise the actual backend in
    // a disposable sibling, never against the scheduler's revisions.
    Mailbox::new(mb).list_task_ids()?;
    let tmp = tempfile::Builder::new().prefix(".podly-doctor-").tempdir_in(mb)?;
    let mut db = Database::create(tmp.path().join("data"))?;
    let snapshot = db.snapshot()?;
    let first = snapshot.prepare([Change::Put(b"k".to_vec(), b"first".to_vec())])?;
    let second = snapshot.prepare([Change::Put(b"k".to_vec(), b"second".to_vec())])?;
    first.save(tmp.path().join("first.attempt"))?;
    if db.commit(&first)? != Outcome::Committed
        || db.commit(&second)? != Outcome::Conflict
        || db.resolve(&first)? != Outcome::Committed
    {
        bail!("cannot confirm an exclusive database commit");
    }
    let file = tmp.path().join("first.attempt");
    // Others judge by the time in a heartbeat whether this worker is alive.
    let there = jiff::Timestamp::try_from(file.metadata()?.modified()?)?;
    let ahead = jiff::Timestamp::now().as_second() - there.as_second();
    ensure!(
        ahead.abs() <= 30,
        "the clocks here and on its server differ by {} seconds. Synchronize both, for example with chrony",
        ahead.abs()
    );
    let linked = tmp.path().join("linked");
    fs::hard_link(&file, &linked)?;
    let a = file.metadata()?;
    let b = linked.metadata()?;
    if (a.dev(), a.ino(), a.len()) != (b.dev(), b.ino(), b.len()) {
        bail!("hard link identity mismatch");
    }
    Ok(())
}

fn probe_scratch(path: &Path) -> Result<()> {
    crate::mailbox::check_scratch(path)?;
    fs::create_dir_all(path)?;
    tempfile::NamedTempFile::new_in(path)?.write_all(b"ok")?;
    Ok(())
}

/// The host folder or file of a --volume option. None for a volume in Podman's storage.
pub(crate) fn host_source(option: &str) -> Option<&Path> {
    let source = option.strip_prefix("--volume=")?.split(':').next()?;
    source.starts_with('/').then(|| Path::new(source))
}

/// Podman's own message does not say which line is wrong.
pub(crate) fn check_volume(option: &str) -> Result<()> {
    if let Some(source) = host_source(option) {
        ensure!(source.exists(), "{option}: there is no {}", source.display());
    }
    Ok(())
}

#[derive(Serialize)]
pub struct DoctorReport {
    pub host: String,
    pub issues: Vec<String>,
    /// Worth knowing, but the worker can start.
    pub warnings: Vec<String>,
}

impl DoctorReport {
    pub fn print(&self) {
        let ready = self.issues.is_empty();
        let style = ink(io::stdout(), if ready { AnsiColor::Green } else { AnsiColor::Red });
        println!("{}", heading(format_args!("Worker checks on {}", self.host)));
        for issue in &self.issues {
            println!("  {style}FAIL{style:#}  {}", issue.replace('\n', "\n        "));
        }
        let yellow = ink(io::stdout(), AnsiColor::Yellow);
        for warning in &self.warnings {
            println!("  {yellow}WARN{yellow:#}  {}", warning.replace('\n', "\n        "));
        }
        if ready {
            println!("  {style}PASS{style:#}  Podman, host settings, storage and GPUs");
            println!("Start the worker with {} and the same options", hint("podly worker start"));
        } else {
            println!("Fix the above, then repeat {}", hint("podly worker doctor"));
        }
    }
}

pub fn run_doctor(app: App<'_>, opts: &NodeConfig, gpus: &GpuSelection, podman_opts: &[String]) -> DoctorReport {
    let App { runner, env, paths, .. } = app;
    let (mut issues, mut warnings) = (Vec::new(), Vec::new());
    if let Err(err) = runner.checked(&["info"], "check rootless Podman with `podman info`") {
        issues.push(format!("podman: {err:#}"));
    }
    for opt in podman_opts {
        if let Err(err) = check_volume(opt) {
            issues.push(format!("volume: {err}"));
        }
    }
    let user = username();
    if env.linger_enabled(&user) == Some(false) {
        warnings.push(format!(
            "this worker and its jobs may be stopped when you log out of this machine. \
             To keep them running, run this once:\nsudo loginctl enable-linger {user}"
        ));
    }
    if selinux_unhandled(env, podman_opts) {
        issues.push(format!(
            "SELinux enforcing, add --security-opt=label=disable to {}",
            paths.config_dir.join("podman-options.txt").display()
        ));
    }
    let config = paths.worker_config_path.display();
    match &opts.mailbox {
        None => issues.push(format!("pass --mailbox or set mailbox in {config}")),
        Some(path) => {
            if let Err(err) = probe_mailbox(path) {
                issues.push(format!("mailbox {}: {err:#}", path.display()));
            }
        }
    }
    if let Some(path) = &opts.shared_data
        && let Err(err) = fs::read_dir(path)
    {
        issues.push(format!("shared data {}: {err}", path.display()));
    }
    match &opts.scratch {
        None => issues.push(format!("pass --scratch or set scratch in {config}")),
        Some(path) => {
            if let Err(err) = probe_scratch(path) {
                issues.push(format!("scratch {}: {err:#}", path.display()));
            }
        }
    }
    if gpus.is_enabled() {
        let host = env.host_gpus();
        if gpus.resolve_ids(&host).iter().any(|id| !host.iter().any(|gpu| gpu.index == *id)) {
            issues.push("requested GPUs missing, check nvidia-smi -L or pass --gpus none".into());
        }
    }
    DoctorReport { host: env.hostname(), issues, warnings }
}
