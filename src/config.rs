use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{
    assets::{GLOBAL_DEFAULTS, PROJECT_TEMPLATES},
    mailbox::{TaskSpec, atomic_write_bytes},
    output::notice,
    runner::HostEnv,
};

pub const BASE_IMAGE: &str = "localhost/poddo-base";
pub const PROXY_IMAGE: &str = "localhost/poddo-proxy";
pub const ALLOWED_PODMAN_PREFIXES: &[&str] = &["--cap-add=", "--security-opt=", "--volume=", "--device="];
pub const PROTECTED_PATHS: &[&str] = &[".git/config", ".git/hooks", ".vscode", ".devcontainer", ".poddo"];

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub claude_dir: PathBuf,
    pub codex_dir: PathBuf,
    pub worker_config_path: PathBuf,
}

fn env_path(env: &dyn HostEnv, key: &str) -> Option<PathBuf> {
    env.env_var(key).filter(|s| !s.is_empty()).map(PathBuf::from)
}

impl AppPaths {
    pub fn resolve(env: &dyn HostEnv) -> Result<Self> {
        let home = env.home_dir()?;
        let config_dir = env_path(env, "PODDO_CONFIG_DIR")
            .or_else(|| env_path(env, "XDG_CONFIG_HOME").map(|p| p.join("poddo")))
            .unwrap_or_else(|| home.join(".config/poddo"));
        let state_dir = env_path(env, "PODDO_STATE_DIR")
            .or_else(|| env_path(env, "XDG_STATE_HOME").map(|p| p.join("poddo")))
            .unwrap_or_else(|| home.join(".local/state/poddo"));
        Ok(Self {
            claude_dir: state_dir.join("agents/claude"),
            codex_dir: state_dir.join("agents/codex"),
            worker_config_path: config_dir.join("worker_config.toml"),
            config_dir,
            state_dir,
        })
    }

    pub fn setup(&self) -> Result<()> {
        for d in [&self.config_dir, &self.config_dir.join("dotfiles"), &self.claude_dir, &self.codex_dir] {
            fs::create_dir_all(d)?;
        }
        let _ = fs::set_permissions(&self.config_dir, fs::Permissions::from_mode(0o700));
        for (name, body) in GLOBAL_DEFAULTS {
            let p = self.config_dir.join(name);
            if !p.exists() {
                fs::write(&p, body).with_context(|| format!("write {}", p.display()))?;
            }
        }
        Ok(())
    }
}

/// Host-only cluster worker configuration stored in `~/.config/poddo/worker_config.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeConfig {
    pub project: Option<PathBuf>,
    pub name: Option<String>,
    pub mailbox: Option<PathBuf>,
    pub shared_data: Option<PathBuf>,
    pub scratch: Option<PathBuf>,
    pub scratch_gb: Option<u64>,
    pub cpus: Option<u32>,
    pub ram_gb: Option<u64>,
    pub gpus: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub offline: Option<bool>,
    pub auto_mount_cluster: Option<bool>,
}

impl NodeConfig {
    pub fn load(path: &Path) -> Result<Self> {
        load_toml_file(path)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let header = "# Host-only cluster worker configuration for poddo.\n# Priority: CLI arguments > local .poddo/ > this file > defaults.\n\n";
        let body = toml::to_string_pretty(self).context("serialize worker config")?;
        atomic_write_bytes(path, format!("{header}{body}").as_bytes())
    }
}

/// Optional project-local safe cluster submission defaults in `.poddo/cluster_config.toml`.
/// Never contains host paths or device options (`deny_unknown_fields` rejects them).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalClusterConfig {
    pub default_node: Option<String>,
    pub default_cpus: Option<u32>,
    pub default_ram_gb: Option<u64>,
    pub default_gpus: Option<u32>,
    pub default_disk_gb: Option<u64>,
    pub default_wall_sec: Option<u64>,
    pub default_idle_sec: Option<u64>,
    pub default_tags: Vec<String>,
    pub max_return_mb: Option<u64>,
}

fn read_text(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
}

fn load_toml_file<T: Default + for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    if !path.exists() {
        return Ok(T::default());
    }
    let text = read_text(path)?;
    toml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

pub fn is_symlink(path: &Path) -> bool {
    path.is_symlink()
}

pub fn slug(input: &str) -> String {
    input
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

pub fn folder_name(ws: &Path) -> String {
    let base = ws.file_name().map(|s| slug(&s.to_string_lossy())).unwrap_or_default();
    let prefix = if base.is_empty() { "folder" } else { &base };
    let crc = crc32fast::hash(ws.to_string_lossy().as_bytes());
    format!("{prefix}-{:06x}", crc & 0xff_ffff)
}

#[derive(Debug, Clone)]
pub struct WorkspaceLocation {
    pub ws: PathBuf,
    pub local_dir: Option<PathBuf>,
    pub name: String,
    pub sub: String,
    pub cws: String,
    pub workdir: String,
}

impl WorkspaceLocation {
    pub fn locate(cwd: &Path) -> Self {
        let here = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let (mut ws, mut local_dir) = (here.clone(), None);
        for dir in here.ancestors() {
            let candidate = dir.join(".poddo");
            if candidate.is_dir() || candidate.is_symlink() {
                ws = dir.to_path_buf();
                local_dir = Some(candidate);
                break;
            }
            if dir.join(".git").exists() {
                break;
            }
        }

        let name = folder_name(&ws);
        let sub = here
            .strip_prefix(&ws)
            .ok()
            .map(|p| p.to_string_lossy().trim_start_matches('/').to_string())
            .unwrap_or_default();
        let cws = if local_dir.is_some() {
            format!("/workspaces/{name}")
        } else {
            format!("/workspaces/by-path{}", ws.to_string_lossy())
        };
        let workdir = if sub.is_empty() { cws.clone() } else { format!("{cws}/{sub}") };
        Self { ws, local_dir, name, sub, cws, workdir }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VolumeEntry {
    pub name: String,
    pub dest: String,
}

#[derive(Debug, Clone)]
pub struct ResolvedSettings {
    pub image: String,
    pub recipe_dir: Option<PathBuf>,
    pub allow_file: PathBuf,
    pub env_file: PathBuf,
    pub volumes: Vec<VolumeEntry>,
    pub history_path: Option<PathBuf>,
    pub all_opts: Vec<String>,
    pub policy: Vec<String>,
    pub offline: bool,
    pub uses_proxy: bool,
    pub notices: Vec<String>,
}

impl ResolvedSettings {
    pub fn print_notices(&self) {
        for n in &self.notices {
            notice(n);
        }
    }
}

pub fn resolve_settings(
    paths: &AppPaths,
    loc: &WorkspaceLocation,
    offline: bool,
    cli_allow: &[String],
    cli_podman_opts: &[String],
) -> Result<ResolvedSettings> {
    let mut image = BASE_IMAGE.to_string();
    let mut recipe_dir = None;
    let mut allow_file = paths.config_dir.join("allowlist.txt");
    let mut env_file = paths.config_dir.join("env.txt");
    let mut volumes = Vec::new();
    let mut history_path = None;
    let mut notices = Vec::new();

    if let Some(ref local) = loc.local_dir {
        notices.push(format!("using {} (review checkout settings before use)", local.display()));
        if local.is_symlink() {
            bail!("{} must be a real directory", local.display());
        }
        for name in
            ["Containerfile", "name", "project-id", "allowlist.txt", "env.txt", "volumes.txt", "cluster_config.toml"]
        {
            let f = local.join(name);
            if f.is_symlink() {
                bail!("{} must not be a symlink", f.display());
            }
            if f.exists() && !f.is_file() {
                bail!("{} must be a file", f.display());
            }
        }
        for forbidden in ["podman-options.txt", "worker_config.toml"] {
            let f = local.join(forbidden);
            if f.exists() || f.is_symlink() {
                notices.push(format!("ignoring {} (host settings only)", f.display()));
            }
        }

        let local_file = |n: &str| {
            let p = local.join(n);
            p.is_file().then_some(p)
        };
        if let Some(p) = local_file("env.txt") {
            validate_project_env_file(&p)?;
            env_file = p;
        }
        if local_file("Containerfile").is_some() {
            recipe_dir = Some(local.clone());
            let name = if let Some(path) = local_file("name") {
                let value = read_text(&path)?;
                let name = value.trim();
                if name.is_empty() || name.len() > 200 || slug(name) != name {
                    bail!(
                        "{} must contain a lowercase image name with letters, digits and single hyphens",
                        path.display()
                    );
                }
                name.to_owned()
            } else {
                loc.name.clone()
            };
            image = format!("localhost/poddo-local-{name}");
        }
        if let Some(p) = local_file("allowlist.txt") {
            allow_file = p;
        }
        if let Some(p) = local_file("volumes.txt") {
            volumes = parse_volumes_file(&p)?;
        }
        history_path = Some(paths.state_dir.join("projects").join(&loc.name).join("zsh_history"));
    }

    let optfile = paths.config_dir.join("podman-options.txt");
    let mut all_opts = if optfile.is_file() { read_podman_options(&optfile)? } else { Vec::new() };
    all_opts.extend(cli_podman_opts.iter().cloned());

    let policy = resolve_policy((!offline).then_some(allow_file.as_path()), cli_allow)?;

    Ok(ResolvedSettings {
        image,
        recipe_dir,
        allow_file,
        env_file,
        volumes,
        history_path,
        all_opts,
        policy,
        offline,
        uses_proxy: !offline || !cli_allow.is_empty(),
        notices,
    })
}

pub(crate) fn strip_comment(line: &str) -> &str {
    line.split('#').next().unwrap_or("").trim()
}

pub fn validate_project_env_file(path: &Path) -> Result<()> {
    let text = read_text(path)?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let valid = line.split_once('=').is_some_and(|(key, _)| {
            key.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if !valid {
            bail!("{} requires KEY=value assignments", path.display());
        }
    }
    Ok(())
}

pub fn read_podman_options(path: &Path) -> Result<Vec<String>> {
    let text = read_text(path)?;
    text.lines()
        .map(strip_comment)
        .filter(|line| !line.is_empty())
        .map(|line| {
            validate_podman_option(line, Some(path))?;
            Ok(line.to_string())
        })
        .collect()
}

pub fn validate_podman_option(opt: &str, source: Option<&Path>) -> Result<()> {
    if ALLOWED_PODMAN_PREFIXES.iter().any(|p| opt.strip_prefix(p).is_some_and(|v| !v.is_empty())) {
        return Ok(());
    }
    let loc = source.map(|p| format!(" in {}", p.display())).unwrap_or_default();
    bail!("invalid podman option{loc}: '{opt}' (use --cap-add=, --security-opt=, --volume=, or --device=)")
}

pub fn parse_volumes_file(path: &Path) -> Result<Vec<VolumeEntry>> {
    let text = read_text(path)?;
    let mut out = Vec::new();
    for raw in text.lines() {
        let compact: String = strip_comment(raw).chars().filter(|c| !c.is_whitespace()).collect();
        if compact.is_empty() {
            continue;
        }
        let parsed = compact.split_once(':').filter(|(name, dest)| {
            let name_ok = name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
            let dest_slash = format!("{dest}/");
            let dest_ok = dest.starts_with('/')
                && dest.len() > 1
                && dest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
                && !["//", "/./", "/../"].iter().any(|b| dest_slash.contains(b))
                && !dest_slash.starts_with("/workspaces/");
            name_ok && dest_ok
        });
        let Some((name, dest)) = parsed else {
            bail!("{} requires name:/container/path outside /workspaces", path.display());
        };
        out.push(VolumeEntry { name: name.into(), dest: dest.into() });
    }
    Ok(out)
}

pub fn resolve_policy(allow_file: Option<&Path>, extra: &[String]) -> Result<Vec<String>> {
    let mut entries = BTreeSet::new();
    let text = allow_file.filter(|p| p.is_file()).map(read_text).transpose()?.unwrap_or_default();
    let hosts = text.lines().map(strip_comment).filter(|h| !h.is_empty());
    for host in hosts.chain(extra.iter().map(String::as_str)) {
        validate_allowlist_entry(host)?;
        entries.insert(host.to_owned());
    }
    Ok(entries.into_iter().collect())
}

/// Append only the requested hosts, retaining comments, order and permissions.
pub(crate) fn save_allowlist(path: &Path, hosts: &[String]) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("open {} to save hosts", path.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        bail!("refusing to update linked or non-regular file {}", path.display());
    }
    // Different projects can share one global file.
    file.lock()?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let mut seen: BTreeSet<_> = text.lines().map(strip_comment).collect();
    let mut additions = String::new();
    for host in hosts {
        validate_allowlist_entry(host)?;
        if seen.insert(host) {
            if additions.is_empty() && !text.is_empty() && !text.ends_with('\n') {
                additions.push('\n');
            }
            additions.push_str(host);
            additions.push('\n');
        }
    }
    file.write_all(additions.as_bytes()).with_context(|| format!("save hosts to {}", path.display()))
}

pub fn validate_allowlist_entry(entry: &str) -> Result<()> {
    let valid_domain =
        |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
    let ok = match entry.split_once(':') {
        Some((host, port)) => valid_domain(host) && port.parse::<u16>().is_ok_and(|p| p >= 1),
        None => valid_domain(entry),
    };
    if !ok {
        bail!(
            "invalid allowlist entry '{entry}' (write a domain like .example.com or host:port without scheme or path)"
        );
    }
    Ok(())
}

pub(crate) fn allowlist_squid_text(policy: &[String]) -> String {
    let mut out: String = policy.iter().filter(|e| !e.contains(':')).map(|e| format!("{e}\n")).collect();
    out.push_str(".invalid\n");
    out
}

pub(crate) fn hostports_squid_text(policy: &[String]) -> String {
    policy
        .iter()
        .filter_map(|e| e.split_once(':'))
        .enumerate()
        .map(|(i, (host, port))| {
            let n = i + 1;
            format!("acl hp{n} dstdomain -n {host}\nacl hp{n}_port port {port}\nhttp_access allow hp{n}_port hp{n}\n")
        })
        .collect()
}

pub fn init_project(paths: &AppPaths, cwd: &Path, home: &Path) -> Result<(PathBuf, Vec<String>)> {
    paths.setup()?;
    let ws = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    refuse_home(&ws, home)?;
    let dir = ws.join(".poddo");
    if dir.is_symlink() {
        bail!("{} must be a real directory", dir.display());
    }
    fs::create_dir_all(&dir)?;

    let mut created = Vec::new();
    let allow = dir.join("allowlist.txt");
    if !allow.exists() && !allow.is_symlink() {
        fs::copy(paths.config_dir.join("allowlist.txt"), &allow)?;
        created.push("allowlist.txt".into());
    }
    for (name, body) in PROJECT_TEMPLATES {
        let dst = dir.join(name);
        if !dst.exists() && !dst.is_symlink() {
            fs::write(&dst, body)?;
            created.push((*name).into());
        }
    }
    Ok((dir, created))
}

pub fn refuse_home(ws: &Path, home: &Path) -> Result<()> {
    let home_c = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let ws_c = fs::canonicalize(ws).unwrap_or_else(|_| ws.to_path_buf());
    if home_c.starts_with(&ws_c) {
        bail!(
            "poddo mounts the current folder, and {} holds your home folder (keys, settings); cd into a project folder",
            ws.display()
        );
    }
    Ok(())
}

/// Resolves the Linux `poddo` binary to bind-mount into containers.
pub fn resolve_linux_bin(env: &dyn HostEnv, explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .map(PathBuf::from)
        .or_else(|| (env.os_name() == "linux").then(|| std::env::current_exe().ok()).flatten().filter(|p| p.is_file()))
}

/// Resolves an optional mailbox path using priority:
/// CLI `--mailbox` > `PODDO_MAILBOX` > `/mailbox` (when `in_container_fallback`) > `saved.mailbox`.
pub fn resolve_optional_mailbox(
    cli_mailbox: Option<&Path>,
    saved: &NodeConfig,
    env: &dyn HostEnv,
    in_container_fallback: bool,
) -> Option<PathBuf> {
    let container_mb = || (in_container_fallback && Path::new("/mailbox").is_dir()).then(|| PathBuf::from("/mailbox"));
    cli_mailbox
        .map(PathBuf::from)
        .or_else(|| env_path(env, "PODDO_MAILBOX"))
        .or_else(|| (env.env_var("PODDO").as_deref() == Some("1")).then(container_mb).flatten())
        .or_else(|| saved.mailbox.clone())
        .or_else(container_mb)
}

/// Resolves mailbox directory using priority:
/// CLI `--mailbox` > `PODDO_MAILBOX` > `/mailbox` (in sandbox) > `worker_config.toml` > `/mailbox`.
pub fn resolve_mailbox_dir(cli_mailbox: Option<&Path>, paths: &AppPaths, env: &dyn HostEnv) -> Result<PathBuf> {
    let saved = NodeConfig::load(&paths.worker_config_path)?;
    resolve_optional_mailbox(cli_mailbox, &saved, env, true).ok_or_else(|| {
        anyhow::anyhow!(
            "no mailbox path configured; pass --mailbox PATH, set PODDO_MAILBOX, or configure `mailbox` in {}",
            paths.worker_config_path.display()
        )
    })
}

/// Resolves a baseline `TaskSpec` with priority: local `.poddo/cluster_config.toml` > defaults.
pub fn resolve_submit_defaults(cwd: &Path) -> Result<TaskSpec> {
    let local: LocalClusterConfig = match WorkspaceLocation::locate(cwd).local_dir {
        Some(dir) => load_toml_file(&dir.join("cluster_config.toml"))?,
        None => LocalClusterConfig::default(),
    };
    let mut spec = TaskSpec { target_node: local.default_node, ..TaskSpec::default() };
    spec.resources.cpus = local.default_cpus.unwrap_or(spec.resources.cpus);
    spec.resources.ram_gb = local.default_ram_gb.unwrap_or(spec.resources.ram_gb);
    spec.resources.gpus = local.default_gpus.unwrap_or(spec.resources.gpus);
    spec.resources.disk_gb = local.default_disk_gb.unwrap_or(spec.resources.disk_gb);
    spec.resources.require_tags = local.default_tags;
    spec.timeouts.wall_sec = local.default_wall_sec.unwrap_or(spec.timeouts.wall_sec);
    spec.timeouts.idle_sec = local.default_idle_sec.unwrap_or(spec.timeouts.idle_sec);
    spec.outputs.max_return_mb = local.max_return_mb.unwrap_or(spec.outputs.max_return_mb);
    Ok(spec)
}
