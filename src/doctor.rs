use std::{fs, io::Write, path::Path};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::{
    cli::App,
    config::{AppPaths, NodeConfig},
    output::{heading, state_style},
    runner::{GpuInfo, Podman, SelinuxMode, statvfs_free_gb, username},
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckItem {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
    pub fix: Option<String>,
}

impl CheckItem {
    fn pass(name: &str, detail: impl Into<String>) -> Self {
        Self { name: name.into(), status: CheckStatus::Pass, detail: detail.into(), fix: None }
    }

    fn fail(name: &str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self { name: name.into(), status: CheckStatus::Fail, detail: detail.into(), fix: Some(fix.into()) }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub host: String,
    pub checks: Vec<CheckItem>,
    pub passed: usize,
    pub failed: usize,
}

fn check_podman(runner: &dyn Podman) -> CheckItem {
    if !runner.available() {
        return CheckItem::fail(
            "podman",
            "podman not found on PATH",
            "sudo dnf install podman   # or apt install podman / brew install podman",
        );
    }
    if runner.output(&["info"]).is_ok_and(|o| o.success()) {
        CheckItem::pass("podman", "ready")
    } else {
        CheckItem::fail(
            "podman",
            "`podman info` failed",
            "on macOS run `podman machine start`; on Linux check rootless subuid/subgid",
        )
    }
}

fn check_scratch(paths: &AppPaths, scratch: Option<&Path>) -> CheckItem {
    let Some(sc) = scratch else {
        return CheckItem::fail(
            "scratch",
            "no local scratch path configured",
            format!(
                "pass --scratch PATH (e.g. /scratch/poddo-scratch or ~/poddo-scratch) or set `scratch` in {}",
                paths.worker_config_path.display()
            ),
        );
    };
    let writable = fs::create_dir_all(sc).and_then(|()| {
        let mut probe = tempfile::NamedTempFile::new_in(sc)?;
        probe.write_all(b"ok")
    });
    if writable.is_err() {
        return CheckItem::fail(
            "scratch",
            format!("{} is not writable", sc.display()),
            format!("mkdir -p {} && chmod u+rwx {}", sc.display(), sc.display()),
        );
    }
    let free = statvfs_free_gb(sc).map(|gb| format!(", {gb} GB free")).unwrap_or_default();
    CheckItem::pass("scratch", format!("{} (writable{free})", sc.display()))
}

fn probe_mailbox(mb: &Path) -> CheckItem {
    if !mb.is_dir() {
        return CheckItem::fail(
            "mailbox",
            format!("{} does not exist or is not a directory", mb.display()),
            format!("mount shared mailbox at {} or pass --mailbox PATH", mb.display()),
        );
    }
    let probe = (|| -> Result<()> {
        let dir_a = tempfile::tempdir_in(mb)?;
        let dir_b = tempfile::tempdir_in(mb)?;
        let (item_a, item_b) = (dir_a.path().join("item"), dir_b.path().join("item"));
        fs::create_dir(&item_a)?;
        fs::write(item_a.join("probe.txt"), b"probe\n")?;
        fs::rename(&item_a, &item_b)?;
        if fs::read_to_string(item_b.join("probe.txt"))? != "probe\n" {
            bail!("unexpected content after cross-dir rename");
        }
        Ok(())
    })();

    match probe {
        Ok(()) => CheckItem::pass("mailbox", format!("{} (rw, rename ok)", mb.display())),
        Err(e) => CheckItem::fail(
            "mailbox",
            format!("{} failed write/cross-dir rename probe: {e}", mb.display()),
            "verify write permissions and POSIX cross-directory rename support on the shared mount",
        ),
    }
}

pub fn run_doctor(app: App<'_>, opts: &NodeConfig, gpus: &GpuSelection, podman_opts: &[String]) -> DoctorReport {
    let App { runner, env, paths, .. } = app;
    let user = username();
    let mut checks = vec![check_podman(runner)];
    let file = paths.config_dir.join("podman-options.txt");
    let text = fs::read_to_string(&file).unwrap_or_default();
    let mut lines = text.lines().enumerate().filter(|(_, s)| !crate::config::strip_comment(s).is_empty());
    for opt in podman_opts {
        let line = lines.next();
        let Some((src, _)) = opt.strip_prefix("--volume=").and_then(|v| v.split_once(':')) else { continue };
        // Bare names are Podman-managed volumes, not host bind paths.
        if !src.starts_with(['/', '.']) {
            continue;
        }
        if let Err(err) = fs::metadata(app.cwd.join(src)) {
            let origin = line.map_or_else(|| "podman option".into(), |(i, _)| format!("{}:{}", file.display(), i + 1));
            checks.push(CheckItem::fail(
                "volume",
                format!("{origin}: {opt}: {err}"),
                format!("create {src} or correct the mount source"),
            ));
        }
    }

    if let Some(enabled) = env.linger_enabled(&user) {
        checks.push(if enabled {
            CheckItem::pass("linger", format!("enabled for {user}"))
        } else {
            CheckItem::fail(
                "linger",
                format!("disabled for {user} (worker stops when SSH closes)"),
                format!("sudo loginctl enable-linger {user}"),
            )
        });
    }

    match env.selinux_mode() {
        SelinuxMode::Enforcing if selinux_unhandled(env, podman_opts) => {
            checks.push(CheckItem::fail(
                "selinux",
                "Enforcing, but --security-opt=label=disable is missing",
                format!(
                    "echo --security-opt=label=disable >> {}",
                    paths.config_dir.join("podman-options.txt").display()
                ),
            ));
        }
        SelinuxMode::Enforcing => {
            checks.push(CheckItem::pass("selinux", "Enforcing, --security-opt=label=disable configured"))
        }
        SelinuxMode::Permissive => checks.push(CheckItem::pass("selinux", "Permissive")),
        SelinuxMode::Disabled => {}
    }

    checks.push(match opts.mailbox {
        Some(ref mb) => probe_mailbox(mb),
        None => CheckItem::fail(
            "mailbox",
            "no mailbox path configured",
            format!("pass --mailbox PATH or set `mailbox` in {}", paths.worker_config_path.display()),
        ),
    });

    if let Some(ref sd) = opts.shared_data {
        checks.push(if sd.is_dir() && fs::read_dir(sd).is_ok() {
            CheckItem::pass("shared_data", format!("{} (readable)", sd.display()))
        } else {
            CheckItem::fail(
                "shared_data",
                format!("{} does not exist or is not readable", sd.display()),
                format!("verify mount and permissions on {}", sd.display()),
            )
        });
    }

    checks.push(check_scratch(paths, opts.scratch.as_deref()));

    if gpus.is_enabled() {
        let host_gpus = env.host_gpus();
        checks.push(match host_gpus.first() {
            Some(first) => CheckItem::pass("gpu", format!("{}x {} detected on host", host_gpus.len(), first.name)),
            None => CheckItem::fail(
                "gpu",
                "GPUs requested, but `nvidia-smi` reported no GPUs on host",
                "pass --gpus none to register as a CPU-only worker",
            ),
        });
    }

    let failed = checks.iter().filter(|c| c.status == CheckStatus::Fail).count();
    DoctorReport { host: env.hostname(), passed: checks.len().saturating_sub(failed), failed, checks }
}

pub fn print_doctor_report(report: &DoctorReport) {
    let title = heading();
    println!("{title}poddo worker doctor{title:#} (host: {})\n", report.host);
    for c in &report.checks {
        let tag = match c.status {
            CheckStatus::Pass => "PASS",
            CheckStatus::Fail => "FAIL",
        };
        let style = state_style(tag);
        println!("  {style}{tag:<4}{style:#}  {:<14}  {}", c.name, c.detail);
        if let Some(ref fix) = c.fix {
            println!("        fix: {fix}");
        }
    }
    println!("\ndoctor: {} passed, {} failed", report.passed, report.failed);
}
