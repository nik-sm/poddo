use std::{
    collections::BTreeMap,
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Result, bail};
use clap::Args;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    assets::materialize,
    cli::App,
    config::{
        ALLOWED_PODMAN_PREFIXES, AppPaths, BASE_IMAGE, NodeConfig, PROTECTED_PATHS, PROXY_IMAGE, ResolvedSettings,
        VolumeEntry, WorkspaceLocation, allowlist_squid_text, hostports_squid_text, init_project, refuse_home,
        resolve_linux_bin, resolve_optional_mailbox, resolve_settings, save_allowlist,
    },
    mailbox::{atomic_write_json, copy_tree, read_json},
    output::{heading, kv, kv_join, kv_opt, kv_state, notice, print_json, print_table},
    runner::{ArgList, HostEnv, Podman, SelinuxMode},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    Sandbox,
    SingleUse,
    Worker,
}

impl SessionKind {
    fn label(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::SingleUse => "single-use",
            Self::Worker => "worker",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionNames {
    pub id: String,
    pub agent: String,
    pub proxy: String,
    pub net: String,
    pub session_dir: PathBuf,
}

impl SessionNames {
    pub fn new(state_dir: &Path, id: &str) -> Self {
        Self {
            id: id.to_string(),
            agent: format!("poddo-{id}"),
            proxy: format!("poddo-{id}_proxy"),
            net: format!("poddo-{id}_net"),
            session_dir: state_dir.join("sessions").join(id),
        }
    }

    fn exists_any(&self, runner: &dyn Podman) -> bool {
        runner.exists("container", &self.agent) || runner.exists("container", &self.proxy) || self.session_dir.exists()
    }

    fn workspace_owner(&self, runner: &dyn Podman) -> Option<(&str, String)> {
        [&self.agent, &self.proxy]
            .into_iter()
            .find_map(|name| runner.container_label(name, "poddo.workspace").map(|owner| (name.as_str(), owner)))
    }
}

#[derive(Debug, Args, Default, Clone)]
pub struct PodmanOptArgs {
    /// Grant a Linux capability to the sandbox container (repeatable)
    #[arg(long, value_name = "CAP", help_heading = "Container Options")]
    pub cap_add: Vec<String>,
    /// Pass a Podman --security-opt option (repeatable)
    #[arg(long, value_name = "OPT", help_heading = "Container Options")]
    pub security_opt: Vec<String>,
    /// Bind-mount an extra host folder SRC:DST[:ro] (repeatable)
    #[arg(long, value_name = "SRC:DST[:ro]", help_heading = "Container Options")]
    pub volume: Vec<String>,
    /// Pass a host device or CDI device (e.g. nvidia.com/gpu=all) into the sandbox (repeatable)
    #[arg(long, value_name = "DEV", help_heading = "Container Options")]
    pub device: Vec<String>,
}

impl PodmanOptArgs {
    pub fn into_validated_opts(self) -> Result<Vec<String>> {
        self.validated_opts()
    }

    fn validated_opts(&self) -> Result<Vec<String>> {
        let mut opts = Vec::new();
        let groups = [&self.cap_add, &self.security_opt, &self.volume, &self.device];
        for (prefix, values) in ALLOWED_PODMAN_PREFIXES.iter().zip(groups) {
            for v in values {
                if v.is_empty() {
                    bail!("invalid podman option: '{prefix}' requires a non-empty value");
                }
                opts.push(format!("{prefix}{v}"));
            }
        }
        Ok(opts)
    }
}

#[derive(Debug, Args, Default)]
pub struct SandboxLaunchArgs {
    /// Allow a domain (.example.com) or host:port until stop (repeatable)
    #[arg(long, value_name = "HOST", help_heading = "Sandbox Options")]
    pub allow: Vec<String>,
    /// Save these --allow hosts to the active allowlist (project file if present, otherwise global)
    #[arg(long, requires = "allow", help_heading = "Sandbox Options")]
    pub save: bool,
    /// Set or forward an environment variable VAR or VAR=VALUE (repeatable)
    #[arg(short = 'e', value_name = "VAR[=VALUE]", help_heading = "Sandbox Options")]
    pub envs: Vec<String>,
    /// Disable sandbox networking (with --allow: allow only those hosts)
    #[arg(long, help_heading = "Sandbox Options")]
    pub offline: bool,
    #[command(flatten)]
    pub podman: PodmanOptArgs,
    /// Start or re-enter with /mailbox and optional read-only /shared-data
    #[arg(long, help_heading = "Cluster Integration")]
    pub cluster: bool,
    /// Command to run inside the sandbox after -- (default: zsh)
    #[arg(last = true, value_name = "CMD")]
    pub cmd: Vec<String>,
}

pub struct SessionLock {
    _file: fs::File,
}

impl SessionLock {
    pub fn acquire(names: &SessionNames) -> Result<Self> {
        Self::acquire_worker(names, false)
    }

    pub fn acquire_worker(names: &SessionNames, force: bool) -> Result<Self> {
        let dir = names.session_dir.parent().unwrap_or(names.session_dir.as_path());
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("{}.lock", names.id));
        if path.is_dir() {
            if !force {
                bail!("legacy lock directory {}; remove it if no operation is active", path.display());
            }
            fs::remove_dir(&path)?;
        }
        // Keep the inode in place so concurrent opens always lock the same file.
        let file = fs::File::options().create(true).truncate(false).write(true).open(path)?;
        file.try_lock().map_err(|err| {
            anyhow::anyhow!("cannot lock {} (another poddo may be starting or stopping it): {err}", names.agent)
        })?;
        Ok(Self { _file: file })
    }
}

fn running_sandbox_names(runner: &dyn Podman) -> Result<Vec<String>> {
    Ok(runner
        .checked(&["ps", "--filter", "label=poddo.kind", "--format", "{{.Names}}"], "failed to list sandboxes")?
        .nonempty_lines())
}

pub fn selinux_unhandled(env: &dyn HostEnv, opts: &[String]) -> bool {
    env.selinux_mode() == SelinuxMode::Enforcing && !opts.iter().any(|o| o.starts_with("--security-opt=label="))
}

pub fn check_selinux(env: &dyn HostEnv, paths: &AppPaths, opts: &[String]) -> Result<()> {
    if selinux_unhandled(env, opts) {
        bail!(
            "SELinux is enforcing here and denies the sandbox its mounts; add this line to {}: --security-opt=label=disable",
            paths.config_dir.join("podman-options.txt").display()
        );
    }
    Ok(())
}

fn recipe_cksum(recipe_dir: &Path) -> Result<String> {
    Ok(format!("{:08x}", crc32fast::hash(&fs::read(recipe_dir.join("Containerfile"))?)))
}

fn project_id(recipe: &Path) -> Result<String> {
    let path = recipe.join("project-id");
    let id = if path.try_exists()? {
        fs::read_to_string(path)?.trim().to_owned()
    } else {
        recipe.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy().into_owned()
    };
    if id.is_empty() || id.lines().count() != 1 {
        bail!("invalid project ID in {}", recipe.display());
    }
    Ok(id)
}

fn check_project(runner: &dyn Podman, tag: &str, recipe: &Path) -> Result<()> {
    let expected = project_id(recipe)?;
    let actual = runner.inspect("image", r#"{{index .Labels "poddo.project"}}"#, tag);
    // Older path-derived tags predate project labels.
    if actual.as_deref() == Some(&expected)
        || (actual.is_none()
            && !recipe.join("name").exists()
            && !recipe.join("project-id").exists()
            && tag
                == format!("localhost/poddo-local-{}", crate::config::folder_name(recipe.parent().unwrap_or(recipe))))
    {
        return Ok(());
    }
    bail!("refusing image {tag}: poddo.project is {:?}, expected {expected}", actual.as_deref().unwrap_or("<missing>"))
}

fn recipe_changed(runner: &dyn Podman, settings: &ResolvedSettings) -> bool {
    let Some(ref recipe_dir) = settings.recipe_dir else {
        return false;
    };
    let built = runner.inspect("image", "{{index .Labels \"poddo.recipe\"}}", &settings.image);
    recipe_cksum(recipe_dir).map(|want| built.as_deref() != Some(want.as_str())).unwrap_or(true)
}

fn build_image(runner: &dyn Podman, tag: &str, ctx_dir: &Path, file: &str, extra: &[&str]) -> Result<()> {
    let mut args = ArgList::new();
    args.push("build")
        .extend_str(extra.iter().copied())
        .kv("-t", tag)
        .kv("-f", ctx_dir.join(file).display())
        .push(ctx_dir.to_string_lossy());
    let code = runner.status(&args.refs())?;
    if code != 0 {
        bail!("failed to build image {tag} (exit {code})");
    }
    Ok(())
}

fn build_project_image(runner: &dyn Podman, tag: &str, recipe_dir: &Path) -> Result<()> {
    let sum = recipe_cksum(recipe_dir)?;
    let label = format!("poddo.recipe={sum}");
    let project = format!("poddo.project={}", project_id(recipe_dir)?);
    let base_arg = format!("BASE={BASE_IMAGE}");
    build_image(
        runner,
        tag,
        recipe_dir,
        "Containerfile",
        &["--label", &label, "--label", &project, "--build-arg", &base_arg],
    )
}

pub fn prepare_images(runner: &dyn Podman, paths: &AppPaths, settings: &ResolvedSettings) -> Result<()> {
    let exists = runner.exists("image", &settings.image);
    if exists && let Some(recipe) = &settings.recipe_dir {
        check_project(runner, &settings.image, recipe)?;
    }
    let need_img = !exists || recipe_changed(runner, settings);
    let need_proxy = settings.uses_proxy && !runner.exists("image", PROXY_IMAGE);
    if !need_img && !need_proxy {
        return Ok(());
    }
    notice("building missing or changed images");
    let assets_dir = materialize(&paths.state_dir)?;
    if need_img && !runner.exists("image", BASE_IMAGE) {
        build_image(runner, BASE_IMAGE, &assets_dir, "Containerfile", &[])?;
    }
    if need_img && let Some(ref recipe_dir) = settings.recipe_dir {
        build_project_image(runner, &settings.image, recipe_dir)?;
    }
    if need_proxy {
        build_image(runner, PROXY_IMAGE, &assets_dir, "Containerfile.proxy", &[])?;
    }
    Ok(())
}

fn write_policy(session_dir: &Path, policy: &[String]) -> Result<()> {
    let dir = session_dir.join("squid");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("allowlist.txt"), allowlist_squid_text(policy))?;
    fs::write(dir.join("hostports.conf"), hostports_squid_text(policy))?;
    Ok(())
}

fn policy_pending(session_dir: &Path, policy: &[String]) -> bool {
    let dir = session_dir.join("squid");
    fs::read_to_string(dir.join("allowlist.txt")).unwrap_or_default() != allowlist_squid_text(policy)
        || fs::read_to_string(dir.join("hostports.conf")).unwrap_or_default() != hostports_squid_text(policy)
}

/// Starts the egress Squid proxy container.
/// Security invariant: forwards ONLY `--security-opt=*` options; NEVER `--device=*`,
/// `--cap-add=*`, or `--volume=*`.
fn start_proxy(
    app: App<'_>,
    names: &SessionNames,
    ws: &Path,
    settings: &ResolvedSettings,
    ip: Option<&str>,
) -> Result<String> {
    let runner = app.runner;
    write_policy(&names.session_dir, &settings.policy)?;
    let assets_dir = materialize(&app.paths.state_dir)?;
    let net_arg = ip.map_or_else(|| names.net.clone(), |addr| format!("{}:ip={addr}", names.net));
    let mut args = ArgList::new();
    args.extend_str(["run", "--pull=never", "-d"])
        .kv("--name", &names.proxy)
        .kv("--label", format!("poddo.workspace={}", ws.display()))
        .kv("--log-driver", "k8s-file")
        .kv("--log-opt", "max-size=10mb")
        .kv("--network", "podman")
        .kv("--network", net_arg)
        .kv("--userns", "keep-id:uid=13,gid=13")
        .kv("--user", "13:13")
        .kv("--cap-drop", "all")
        .kv("--security-opt", "no-new-privileges")
        .extend_str(settings.all_opts.iter().filter(|o| o.starts_with("--security-opt=")).cloned())
        .vol(&assets_dir.join("squid.conf"), "/etc/squid/squid.conf", "ro")
        .vol(&names.session_dir.join("squid"), "/etc/squid/session", "ro")
        .push(PROXY_IMAGE);

    runner.checked(&args.refs(), &format!("failed to start proxy {}", names.proxy))?;

    for i in 0..50 {
        let logs = runner.logs(&names.proxy);
        if logs.contains("Accepting HTTP") {
            break;
        }
        if i == 49 || !runner.running(&names.proxy) {
            eprintln!("{logs}");
            bail!("the proxy did not start (squid output above)");
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let fmt = format!("{{{{(index .NetworkSettings.Networks \"{}\").IPAddress}}}}", names.net);
    runner
        .inspect("container", &fmt, &names.proxy)
        .ok_or_else(|| anyhow::anyhow!("could not determine proxy IP for {}", names.proxy))
}

fn blocked_list(runner: &dyn Podman, proxy_container: &str, max: usize) -> String {
    let logs = runner.logs(proxy_container);
    let mut counts = BTreeMap::<String, usize>::new();
    for line in logs.lines() {
        let mut cols = line.split_whitespace();
        if !cols.nth(3).is_some_and(|result| result.contains("DENIED")) {
            continue;
        }
        let Some(url) = cols.nth(2) else { continue };
        let host = url.split_once("://").map_or(url, |(_, rest)| rest);
        let host = host.split([':', '/']).next().unwrap_or_default();
        let clean: String = host.chars().filter(char::is_ascii_graphic).collect();
        if !clean.is_empty() {
            *counts.entry(clean).or_default() += 1;
        }
    }
    let mut items: Vec<_> = counts.into_iter().collect();
    // Stable sort retains alphabetical order for tied counts.
    items.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    let mut parts: Vec<String> = items.iter().take(max).map(|(h, c)| format!("{h} ({c})")).collect();
    if items.len() > max {
        parts.push(format!("and {} more", items.len() - max));
    }
    parts.join(", ")
}

fn warn_blocked(runner: &dyn Podman, proxy: &str) {
    let blocked = blocked_list(runner, proxy, 20);
    if !blocked.is_empty() {
        notice(format_args!(
            "blocked while it ran: {blocked}. To allow a host: --allow HOST, or add it to an allowlist.txt"
        ));
    }
}

fn save_hosts(hosts: &[String], allow_file: &Path) -> Result<()> {
    save_allowlist(allow_file, hosts)?;
    notice(format_args!("saved {} to {}", hosts.join(", "), allow_file.display()));
    Ok(())
}

fn finish_allow(req: &SandboxLaunchArgs, scope: &str, allow_file: &Path) -> Result<()> {
    if req.save {
        return save_hosts(&req.allow, allow_file);
    }
    for host in &req.allow {
        notice(format_args!(
            "{host} allowed {scope}. Use --allow {host} --save to persist in {}",
            allow_file.display()
        ));
    }
    Ok(())
}

pub fn remove_session(runner: &dyn Podman, names: &SessionNames, ws: Option<&Path>) {
    for args in [
        &["rm", "-f", "-t", "5", &names.agent][..],
        &["rm", "-f", "-t", "2", &names.proxy],
        &["network", "rm", "-f", &names.net],
    ] {
        let _ = runner.output(args);
    }
    if let Some(ws) = ws
        && let Ok(text) = fs::read_to_string(names.session_dir.join("created"))
        && runner.lines(&["ps", "-aq", "--filter", &format!("label=poddo.workspace={}", ws.display())]).is_empty()
    {
        for rel in text.lines() {
            let _ = fs::remove_dir(ws.join(rel));
        }
    }
    let _ = fs::remove_dir_all(&names.session_dir);
}

fn add_persistent_volumes(
    runner: &dyn Podman,
    args: &mut ArgList,
    vol_prefix: &str,
    volumes: &[VolumeEntry],
) -> Result<()> {
    for v in volumes {
        let vol_name = format!("{vol_prefix}-{}", v.name);
        let suffix = if !runner.exists("volume", &vol_name) {
            runner.checked(&["volume", "create", &vol_name], &format!("failed to create podman volume {vol_name}"))?;
            ":U"
        } else {
            ""
        };
        args.kv("-v", format!("{vol_name}:{}{suffix}", v.dest));
    }
    Ok(())
}

/// Owns cleanup from the first session directory write through successful startup.
pub(crate) struct SessionGuard<'a> {
    runner: &'a dyn Podman,
    names: &'a SessionNames,
    ws: Option<&'a Path>,
    persistent: bool,
}

impl SessionGuard<'_> {
    pub fn persist(mut self) {
        self.persistent = true;
    }
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        if !self.persistent {
            remove_session(self.runner, self.names, self.ws);
        }
    }
}

pub(crate) type Bind = (PathBuf, &'static str, &'static str);

pub(crate) fn build_session_run_args<'a>(
    app: App<'a>,
    loc: &'a WorkspaceLocation,
    settings: &ResolvedSettings,
    names: &'a SessionNames,
    kind: SessionKind,
    envs: &[String],
    extra_binds: &[Bind],
) -> Result<(ArgList, SessionGuard<'a>)> {
    let App { runner, env, paths, .. } = app;
    let guard = SessionGuard { runner, names, ws: (kind != SessionKind::Worker).then_some(&loc.ws), persistent: false };
    fs::create_dir_all(names.session_dir.join("squid"))?;
    let dotfiles_dst = names.session_dir.join("dotfiles");
    let _ = fs::create_dir_all(&dotfiles_dst);
    let _ = copy_tree(&paths.config_dir.join("dotfiles"), &dotfiles_dst, true);

    let mut args = ArgList::new();
    args.extend_str(["run", "--pull=never", "--rm", "--init"])
        .kv("--name", &names.agent)
        .kv("--label", format!("poddo.workspace={}", loc.ws.display()))
        .kv("--label", format!("poddo.kind={}", kind.label()))
        .kv("--userns", "keep-id:uid=1000,gid=1000")
        .kv("--user", "1000:1000")
        .kv("--cap-drop", "all")
        .kv("--security-opt", "no-new-privileges")
        .env("TERM")
        .env("COLORTERM")
        .env("PODDO=1");

    if env.env_var("PODDO").as_deref().unwrap_or("").is_empty() {
        args.kv("--hostname", &names.id);
    }
    args.vol(&dotfiles_dst, "/home/dev/.dotfiles", "ro");
    if kind != SessionKind::Worker {
        args.kv("-w", &loc.workdir).vol(&paths.claude_dir, "/home/dev/.claude", "rw").vol(
            &paths.codex_dir,
            "/home/dev/.codex",
            "rw",
        );
        if let Some(ref hist) = settings.history_path
            && let Some(parent) = hist.parent()
        {
            fs::create_dir_all(parent)?;
            args.vol(parent, "/home/dev/.local/state/poddo", "rw")
                .env("HISTFILE=/home/dev/.local/state/poddo/zsh_history");
        }
        mount_workspace(&loc.ws, &loc.cws, &names.session_dir, &mut args)?;
    }
    if loc.local_dir.is_some() {
        let _ = fs::write(names.session_dir.join("local-settings"), b"");
    }
    if !settings.volumes.is_empty() {
        // Single-use sessions share the project's volumes, workers have their own.
        let prefix = if kind == SessionKind::Worker { names.agent.clone() } else { format!("poddo-{}", loc.name) };
        add_persistent_volumes(runner, &mut args, &prefix, &settings.volumes)?;
    }
    for (src, dst, mode) in extra_binds {
        args.vol(src, dst, mode);
    }
    args.extend_str(settings.all_opts.iter().cloned());
    if settings.env_file.is_file() {
        args.kv("--env-file", settings.env_file.display());
    }
    for e in envs {
        args.env(e);
    }

    if !settings.uses_proxy {
        args.kv("--network", "none");
    } else {
        runner.checked(
            &["network", "create", "--internal", "--disable-dns", &names.net],
            &format!("failed to create internal network {}", names.net),
        )?;
        let proxy_ip = start_proxy(app, names, &loc.ws, settings, None)?;
        fs::write(names.session_dir.join("proxy-ip"), format!("{proxy_ip}\n"))?;
        let url = format!("http://{proxy_ip}:3128");
        args.kv("--network", &names.net)
            .kv("--dns", "none")
            .env(format!("HTTP_PROXY={url}"))
            .env(format!("HTTPS_PROXY={url}"))
            .env(format!("http_proxy={url}"))
            .env(format!("https_proxy={url}"))
            .env("NO_PROXY=localhost,127.0.0.1")
            .env("no_proxy=localhost,127.0.0.1");
    }

    Ok((args, guard))
}

fn mount_workspace(ws: &Path, cws: &str, session_dir: &Path, args: &mut ArgList) -> Result<()> {
    for rel in std::iter::once(&".git").chain(PROTECTED_PATHS.iter()) {
        if ws.join(rel).is_symlink() {
            bail!(
                "{} is a symbolic link, which poddo cannot protect; make it a real file or folder",
                ws.join(rel).display()
            );
        }
    }
    let mut created = String::new();
    for rel in [".vscode", ".devcontainer"] {
        let p = ws.join(rel);
        if !p.exists() {
            fs::create_dir(&p)?;
            created.push_str(rel);
            created.push('\n');
        }
    }
    if !created.is_empty() {
        fs::write(session_dir.join("created"), created)?;
    }

    args.vol(ws, cws, "rw");
    let git_path = ws.join(".git");
    if git_path.is_dir() {
        fs::create_dir_all(git_path.join("hooks"))?;
        args.vol(&git_path, format!("{cws}/.git"), "rw");
    } else if git_path.exists() {
        args.vol(&git_path, format!("{cws}/.git"), "ro");
    }
    for rel in PROTECTED_PATHS {
        let p = ws.join(rel);
        if p.exists() {
            args.vol(&p, format!("{cws}/{rel}"), "ro");
        }
    }
    Ok(())
}

fn check_owner(runner: &dyn Podman, names: &SessionNames, ws: &Path) -> Result<()> {
    let ws_s = ws.to_string_lossy();
    if let Some((c, by)) = names.workspace_owner(runner)
        && by != ws_s
    {
        bail!("{c} belongs to {by} (stop it there: cd {by} && poddo stop)");
    }
    Ok(())
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedOptions {
    allow: Vec<String>,
    podman_opts: Vec<String>,
    offline: bool,
}

fn read_saved_options(session_dir: &Path) -> SavedOptions {
    read_json(&session_dir.join("options.json")).unwrap_or_default()
}

fn write_saved_options(session_dir: &Path, mut normalized: SavedOptions) -> Result<()> {
    normalized.allow.sort_unstable();
    normalized.allow.dedup();
    atomic_write_json(&session_dir.join("options.json"), &normalized)
}

fn cluster_extra_binds(cluster: bool, paths: &AppPaths, env: &dyn HostEnv) -> Result<Vec<Bind>> {
    let node_cfg = NodeConfig::load(&paths.worker_config_path)?;
    if !cluster && !node_cfg.auto_mount_cluster.unwrap_or(false) {
        return Ok(Vec::new());
    }
    let mut binds = Vec::new();
    if let Some(mb) = resolve_optional_mailbox(None, &node_cfg, env, false) {
        if !mb.exists() {
            bail!("mailbox directory does not exist: {}", mb.display());
        }
        binds.push((mb, "/mailbox", "rw"));
    } else if cluster {
        bail!(
            "--cluster requested, but no mailbox configured; set PODDO_MAILBOX or configure `mailbox` in {}",
            paths.worker_config_path.display()
        );
    }
    if let Some(sd) = node_cfg.shared_data
        && sd.exists()
    {
        binds.push((sd, "/shared-data", "ro"));
    }
    if let Some(exe) = resolve_linux_bin(env, None) {
        binds.push((exe, "/usr/local/bin/poddo", "ro"));
    }
    Ok(binds)
}

fn init_launch(app: App<'_>) -> Result<WorkspaceLocation> {
    let App { runner, env, paths, cwd } = app;
    paths.setup()?;
    let loc = WorkspaceLocation::locate(cwd);
    refuse_home(&loc.ws, &env.home_dir()?)?;
    runner.check_available()?;
    Ok(loc)
}

fn has_cluster_mount(runner: &dyn Podman, container: &str) -> bool {
    let template = r#"{{range .Mounts}}{{if and (eq .Destination "/mailbox") .RW}}yes{{end}}{{end}}"#;
    runner.inspect("container", template, container).as_deref() == Some("yes")
}

fn reenter_sandbox(
    app: App<'_>,
    loc: &WorkspaceLocation,
    names: &SessionNames,
    req: &SandboxLaunchArgs,
) -> Result<bool> {
    let App { runner, paths, .. } = app;
    let podman_opts = req.podman.validated_opts()?;
    if !req.envs.is_empty() || !podman_opts.is_empty() || req.offline {
        bail!("{} is currently running; use 'poddo stop' first to start it with these options", names.agent);
    }
    if req.cluster && !has_cluster_mount(runner, &names.agent) {
        bail!("{} is running without a writable /mailbox mount; run `poddo stop` then `poddo --cluster`", names.agent);
    }
    if names.session_dir.join("local-settings").is_file() != loc.local_dir.is_some() {
        bail!("project directory changed; run poddo stop then poddo to refresh mounts");
    }
    let mut saved = read_saved_options(&names.session_dir);
    saved.allow.extend(req.allow.iter().cloned());
    let settings = resolve_settings(paths, loc, saved.offline, &saved.allow, &saved.podman_opts)?;
    settings.print_notices();
    if recipe_changed(runner, &settings) {
        notice("Containerfile changed; run poddo stop then poddo to rebuild");
    }
    if settings.uses_proxy {
        let ip_path = names.session_dir.join("proxy-ip");
        if !ip_path.is_file() {
            bail!("this sandbox started offline; run poddo stop before adding hosts");
        }
        // A failed save must not grant new access to a running sandbox.
        if req.save {
            save_hosts(&req.allow, &settings.allow_file)?;
        }
        if !runner.running(&names.proxy) || policy_pending(&names.session_dir, &settings.policy) {
            warn_blocked(runner, &names.proxy);
            let _ = runner.output(&["rm", "-f", "-t", "2", &names.proxy]);
            let saved_ip = fs::read_to_string(&ip_path)?.trim().to_string();
            start_proxy(app, names, &loc.ws, &settings, Some(&saved_ip))?;
            notice("updated network access");
        }
    }
    if !req.allow.is_empty() {
        if !req.save {
            finish_allow(req, "until 'poddo stop'", &settings.allow_file)?;
        } else if !saved.offline {
            saved.allow.retain(|host| !req.allow.contains(host));
        }
        write_saved_options(&names.session_dir, saved)?;
        if req.cmd.is_empty() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn wait_sandbox_ready(runner: &dyn Podman, agent: &str) -> Result<()> {
    for _ in 0..50 {
        if runner.output(&["exec", agent, "test", "-e", "/tmp/poddo-ready"])?.success() {
            return Ok(());
        }
        if !runner.running(agent) {
            bail!("the sandbox stopped right after it started; 'poddo once' starts the same setup in the foreground");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

pub fn run_sandbox(app: App<'_>, req: SandboxLaunchArgs) -> Result<i32> {
    let App { runner, env, paths, .. } = app;
    let loc = init_launch(app)?;
    let names = SessionNames::new(&paths.state_dir, &loc.name);
    check_owner(runner, &names, &loc.ws)?;
    let lock = SessionLock::acquire(&names)?;

    if runner.running(&names.agent) {
        if !reenter_sandbox(app, &loc, &names, &req)? {
            return Ok(0);
        }
    } else {
        launch_fresh_session(app, &loc, &names, SessionKind::Sandbox, &req)?;
    }

    drop(lock);
    attach(runner, env, &names.agent, &loc.workdir, &req.cmd)
}

pub fn run_once(app: App<'_>, req: SandboxLaunchArgs) -> Result<i32> {
    let paths = app.paths;
    let loc = init_launch(app)?;
    let ts = Timestamp::now().as_second();
    let names = SessionNames::new(&paths.state_dir, &format!("{}-{ts}-{}", loc.name, std::process::id()));
    launch_fresh_session(app, &loc, &names, SessionKind::SingleUse, &req)
}

fn launch_fresh_session(
    app: App<'_>,
    loc: &WorkspaceLocation,
    names: &SessionNames,
    kind: SessionKind,
    req: &SandboxLaunchArgs,
) -> Result<i32> {
    let App { runner, env, paths, .. } = app;
    let podman_opts = req.podman.validated_opts()?;
    let settings = resolve_settings(paths, loc, req.offline, &req.allow, &podman_opts)?;
    settings.print_notices();
    check_selinux(env, paths, &settings.all_opts)?;
    if kind == SessionKind::Sandbox {
        notice(format_args!("starting {} in the background", names.agent));
        remove_session(runner, names, Some(&loc.ws));
    }
    prepare_images(runner, paths, &settings)?;
    let extra_binds = cluster_extra_binds(req.cluster, paths, env)?;
    let (mut args, guard) = build_session_run_args(app, loc, &settings, names, kind, &req.envs, &extra_binds)?;
    if kind == SessionKind::Sandbox {
        write_saved_options(
            &names.session_dir,
            SavedOptions {
                allow: if req.save && !req.offline { Vec::new() } else { req.allow.clone() },
                podman_opts,
                offline: req.offline,
            },
        )?;
        args.extend_str(["-d", &settings.image, "sleep", "infinity"]);
        runner.checked(&args.refs(), &format!("failed to start {}", names.agent))?;
        wait_sandbox_ready(runner, &names.agent)?;
        finish_allow(req, "until 'poddo stop'", &settings.allow_file)?;
        guard.persist();
        return Ok(0);
    }
    finish_allow(req, "for this single-use sandbox", &settings.allow_file)?;
    if is_tty() {
        args.push("-t");
    }
    args.push("-i").push(&settings.image).extend_str(req.cmd.iter().cloned());
    let res = run_attached(runner, args);

    if settings.uses_proxy {
        warn_blocked(runner, &names.proxy);
    }
    res
}

fn is_tty() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

fn run_attached(runner: &dyn Podman, args: ArgList) -> Result<i32> {
    let code = runner.status(&args.refs())?;
    // Attach falls back to xterm when TERM is missing. Only an explicit dumb
    // terminal opts out. Podman's exit code doesn't tell us if mouse mode was left on.
    if is_tty() && std::env::var_os("TERM").as_deref() != Some("dumb".as_ref()) {
        let mut out = io::stdout().lock();
        let interrupted = matches!(code, 125 | 137 | 143 | 255);
        if interrupted {
            let _ = out.write_all(b"\x1b[?1049l"); // Leave the alternate screen first.
        }
        // Disable tracking and extended mouse encodings before returning to the shell.
        let _ = out.write_all(
            b"\x1b[?9l\x1b[?1000l\x1b[?1001l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l",
        );
        if interrupted {
            const RESTORE: &str = concat!(
                "\x1b[?1004l\x1b[?2004l",          // Focus and bracketed paste
                "\x1b[?1l\x1b>\x1b[>4;0m\x1b[=0u", // Cursor keys, keypad, xterm and kitty keys
                "\x1b[0m\x1b[?25h",                // Normal text and visible cursor
            );
            let _ = out.write_all(RESTORE.as_bytes());
        }
        let _ = out.flush();
    }
    Ok(code)
}

pub fn podman_exec(
    runner: &dyn Podman,
    container: &str,
    workdir: Option<&str>,
    extra_envs: &[String],
    cmd: &[String],
) -> Result<i32> {
    let mut args = ArgList::new();
    args.extend_str(["exec", if is_tty() { "-it" } else { "-i" }]);
    if let Some(wd) = workdir {
        args.kv("-w", wd);
    }
    for e in extra_envs {
        args.env(e);
    }
    args.push(container);
    if cmd.is_empty() {
        args.push("zsh");
    } else {
        args.extend_str(cmd.iter().cloned());
    }
    run_attached(runner, args)
}

fn attach(runner: &dyn Podman, env: &dyn HostEnv, agent: &str, workdir: &str, cmd: &[String]) -> Result<i32> {
    let mut term = env.env_var("TERM").filter(|s| !s.is_empty()).unwrap_or_else(|| "xterm-256color".into());
    if !runner.output(&["exec", agent, "infocmp", &term])?.success() {
        term = "xterm-256color".into();
    }
    podman_exec(runner, agent, Some(workdir), &[format!("TERM={term}"), "COLORTERM".into()], cmd)
}

pub fn stop_sandbox(runner: &dyn Podman, paths: &AppPaths, cwd: &Path, name_arg: Option<&str>) -> Result<()> {
    paths.setup()?;
    runner.check_available()?;

    let (names, ws) = if let Some(raw) = name_arg {
        let id = raw.strip_prefix("poddo-").unwrap_or(raw);
        if id.is_empty() || id.starts_with('.') || id.contains('/') {
            bail!("invalid sandbox name `{raw}`; use a name from `poddo ls`");
        }
        let names = SessionNames::new(&paths.state_dir, id);
        if !names.exists_any(runner) {
            bail!("no sandbox named {}; 'poddo ls' lists the running ones", names.agent);
        }
        let ws = names.workspace_owner(runner).map(|(_, p)| PathBuf::from(p));
        (names, ws)
    } else {
        let loc = WorkspaceLocation::locate(cwd);
        let names = SessionNames::new(&paths.state_dir, &loc.name);
        check_owner(runner, &names, &loc.ws)?;
        if !names.exists_any(runner) {
            notice("no sandbox is running for this folder");
            return Ok(());
        }
        (names, Some(loc.ws))
    };

    if runner.container_label(&names.agent, "poddo.kind").as_deref() == Some("worker") {
        bail!(
            "{} is a cluster worker container; run `poddo worker unregister` to drain and stop it cleanly",
            names.agent
        );
    }

    if io::stdin().is_terminal() && runner.running(&names.agent) {
        let windows = runner.lines(&["exec", &names.agent, "tmux", "list-windows", "-a"]).len();
        if windows > 0 {
            eprint!("poddo: stop {}? It ends everything that runs in it (tmux windows: {windows}) [y/N] ", names.agent);
            let _ = io::stderr().flush();
            let mut ans = String::new();
            let _ = io::stdin().read_line(&mut ans);
            if !ans.trim().starts_with(['y', 'Y']) {
                notice(format_args!("kept {} running", names.agent));
                return Ok(());
            }
        }
    }

    let _lock = SessionLock::acquire(&names)?;
    warn_blocked(runner, &names.proxy);
    remove_session(runner, &names, ws.as_deref());
    notice(format_args!("stopped {}", names.agent));
    Ok(())
}

pub fn list_sandboxes(runner: &dyn Podman, json: bool) -> Result<()> {
    runner.check_available()?;
    let names = running_sandbox_names(runner)?;
    if names.is_empty() {
        if json {
            return print_json(&[] as &[String]);
        }
        println!("poddo: no sandbox is running");
        return Ok(());
    }
    let mut args = ArgList::new();
    args.extend_str([
        "container",
        "inspect",
        "--format",
        "{{index .Config.Labels \"poddo.kind\"}}\t{{.Name}}\t{{.State.StartedAt}}\t{{index .Config.Labels \"poddo.workspace\"}}",
    ])
    .extend_str(names);
    let info = runner.checked(&args.refs(), "failed to inspect sandboxes")?;
    #[derive(Serialize)]
    struct SandboxRow<'a> {
        kind: &'a str,
        name: &'a str,
        started: &'a str,
        folder: &'a str,
    }
    let mut boxes = Vec::new();
    for line in info.stdout.lines().filter(|line| !line.is_empty()) {
        let fields: Vec<_> = line.splitn(4, '\t').collect();
        let [kind, name, started, folder] = fields.as_slice() else {
            bail!("unexpected Podman inspect output: {line}");
        };
        boxes.push(SandboxRow { kind, name, started, folder });
    }
    if json {
        return print_json(&boxes);
    }
    let rows: Vec<_> =
        boxes.into_iter().map(|b| [b.kind.into(), b.name.into(), b.started.into(), b.folder.into()]).collect();
    print_table(["KIND", "NAME", "STARTED", "FOLDER"], &rows);
    println!("\npoddo: To stop a sandbox: poddo stop NAME (or poddo worker unregister for workers).");
    Ok(())
}

pub fn describe_sandbox(app: App<'_>, json: bool) -> Result<()> {
    let App { runner, env, paths, cwd } = app;
    paths.setup()?;
    let loc = WorkspaceLocation::locate(cwd);
    let names = SessionNames::new(&paths.state_dir, &loc.name);
    let podman_ok = runner.check_available().is_ok();
    let up = podman_ok && runner.running(&names.agent);
    let status = if !podman_ok {
        "unknown (Podman unavailable)"
    } else if up {
        check_owner(runner, &names, &loc.ws)?;
        "running"
    } else {
        "stopped"
    };
    let saved = if up { read_saved_options(&names.session_dir) } else { SavedOptions::default() };
    let settings = resolve_settings(paths, &loc, saved.offline, &saved.allow, &saved.podman_opts)?;
    let mode = if !settings.uses_proxy {
        "offline"
    } else if settings.offline {
        "temporary hosts only"
    } else {
        "allowlist"
    };

    let worker_cfg = NodeConfig::load(&paths.worker_config_path)?;
    let project_cluster_cfg = loc.local_dir.as_ref().map(|d| d.join("cluster_config.toml")).filter(|p| p.is_file());
    let active_mailbox = resolve_optional_mailbox(None, &worker_cfg, env, true);
    let cluster_mounted = up && has_cluster_mount(runner, &names.agent);
    let blocked = (up && settings.uses_proxy).then(|| blocked_list(runner, &names.proxy, 10)).filter(|s| !s.is_empty());
    if json {
        #[derive(Serialize)]
        struct Description<'a> {
            name: &'a str,
            status: &'a str,
            host_path: &'a Path,
            sandbox_path: &'a str,
            workdir: &'a str,
            image: &'a str,
            recipe_dir: Option<&'a Path>,
            network: &'a str,
            allowlist: &'a Path,
            temporary_allow: &'a [String],
            blocked: Option<&'a str>,
            env_file: &'a Path,
            config_dir: &'a Path,
            project_dir: Option<&'a Path>,
            podman_options: &'a [String],
            volumes: &'a [VolumeEntry],
            cluster_mounted: bool,
            mailbox: Option<&'a Path>,
            shared_data: Option<&'a Path>,
            cluster_defaults: Option<&'a Path>,
        }
        return print_json(&Description {
            name: &loc.name,
            status,
            host_path: &loc.ws,
            sandbox_path: &loc.cws,
            workdir: &loc.workdir,
            image: &settings.image,
            recipe_dir: settings.recipe_dir.as_deref(),
            network: mode,
            allowlist: &settings.allow_file,
            temporary_allow: &saved.allow,
            blocked: blocked.as_deref(),
            env_file: &settings.env_file,
            config_dir: &paths.config_dir,
            project_dir: loc.local_dir.as_deref(),
            podman_options: &settings.all_opts,
            volumes: &settings.volumes,
            cluster_mounted,
            mailbox: active_mailbox.as_deref(),
            shared_data: worker_cfg.shared_data.as_deref(),
            cluster_defaults: project_cluster_cfg.as_deref(),
        });
    }

    kv("Name", &loc.name);
    kv_state("Status", status);
    kv("Host path", loc.ws.display());
    kv("Sandbox path", &loc.cws);
    if !loc.sub.is_empty() {
        kv("Workdir", &loc.workdir);
    }
    kv("Image", &settings.image);
    kv(
        "Recipe",
        settings
            .recipe_dir
            .as_ref()
            .map_or_else(|| "embedded base Containerfile".into(), |r| r.join("Containerfile").display().to_string()),
    );
    kv("Network", format!("{mode} ({} entries)", settings.policy.len()));
    if !settings.offline {
        kv("Allowlist", settings.allow_file.display());
    }
    kv_join("Temporary allow", &saved.allow, " ");
    kv_opt("Blocked", blocked);
    kv("Environment", settings.env_file.display());
    kv("Config dir", paths.config_dir.display());
    kv_opt("Project dir", loc.local_dir.as_deref().map(Path::display));
    kv_join("Podman options", &settings.all_opts, " ");
    let vols: Vec<String> = settings.volumes.iter().map(|v| format!("{}:{}", v.name, v.dest)).collect();
    kv_join("Volumes", &vols, ", ");

    if paths.worker_config_path.is_file()
        || project_cluster_cfg.is_some()
        || active_mailbox.is_some()
        || cluster_mounted
    {
        let style = heading();
        println!("\n{style}Cluster{style:#}");
        kv_opt("Worker config", paths.worker_config_path.is_file().then(|| paths.worker_config_path.display()));
        kv_opt("Project defaults", project_cluster_cfg.as_deref().map(Path::display));
        kv_opt("Mailbox", active_mailbox.as_deref().map(Path::display));
        if up {
            kv("Mailbox mounted", if cluster_mounted { "yes" } else { "no" });
        }
        kv_opt("Shared data", worker_cfg.shared_data.as_deref().map(Path::display));
        if worker_cfg.auto_mount_cluster == Some(true) {
            kv("Auto-mount", "yes (auto_mount_cluster = true)");
        }
    }
    Ok(())
}

pub fn build_all_images(runner: &dyn Podman, paths: &AppPaths, cwd: &Path) -> Result<()> {
    runner.check_available()?;
    paths.setup()?;
    let loc = WorkspaceLocation::locate(cwd);
    let settings = resolve_settings(paths, &loc, false, &[], &[])?;
    let assets_dir = materialize(&paths.state_dir)?;
    if let Some(recipe) = &settings.recipe_dir
        && runner.exists("image", &settings.image)
    {
        check_project(runner, &settings.image, recipe)?;
    }
    let bust_arg = format!("AGENTS_BUST={}", Timestamp::now().as_second());
    build_image(runner, PROXY_IMAGE, &assets_dir, "Containerfile.proxy", &["--pull=newer"])?;
    build_image(runner, BASE_IMAGE, &assets_dir, "Containerfile", &["--pull=newer", "--build-arg", &bust_arg])?;
    if let Some(ref recipe_dir) = settings.recipe_dir {
        build_project_image(runner, &settings.image, recipe_dir)?;
    }
    notice("images ready; restart any running sandbox to use them");
    Ok(())
}

pub fn run_init(paths: &AppPaths, env: &dyn HostEnv, cwd: &Path) -> Result<()> {
    let (dir, created) = init_project(paths, cwd, &env.home_dir()?)?;
    notice(format_args!("project settings: {}", dir.display()));
    if created.is_empty() {
        notice("all template files already exist");
    } else {
        notice(format_args!("created {}", created.join(", ")));
    }
    notice(
        "edit allowlist.txt or volumes.txt directly; remove .example to enable other files (run `poddo describe` to inspect)",
    );
    Ok(())
}

pub fn print_uninstall(runner: &dyn Podman, paths: &AppPaths) {
    println!("poddo: Cleanup commands for this machine (nothing is removed automatically):");
    if runner.check_available().is_ok() {
        let running_boxes = running_sandbox_names(runner).unwrap_or_default();
        if !running_boxes.is_empty() {
            println!("\n[stop running sandboxes / workers]");
            for b in &running_boxes {
                if let Some(worker) = b.strip_prefix("poddo-worker-") {
                    println!("poddo worker unregister --name {worker}");
                } else {
                    println!("poddo stop {b}");
                }
            }
        }
        let list = |args: &[&str], prefix: &str| -> Vec<String> {
            runner.lines(args).into_iter().filter(|name| name.starts_with(prefix)).collect()
        };
        let show = |label: &str, command: &str, names: Vec<String>| {
            if !names.is_empty() {
                println!("\n[remove {label}]\npodman {command} {}", names.join(" "));
            }
        };
        let containers = list(&["ps", "-a", "--format", "{{.Names}}"], "poddo-");
        show("all poddo containers (sandboxes, workers, proxies)", "rm -f", containers);
        let nets = list(&["network", "ls", "--format", "{{.Name}}"], "poddo-");
        show("poddo networks", "network rm -f", nets);
        let mut imgs = list(&["images", "--format", "{{.Repository}}"], "localhost/poddo-");
        imgs.sort();
        imgs.dedup();
        show("images", "rmi", imgs);
        let vols = list(&["volume", "ls", "--format", "{{.Name}}"], "poddo-");
        show("volumes", "volume rm", vols);
    } else {
        println!(
            "\n[podman unavailable -- if installed, check for poddo-* containers/networks/volumes and localhost/poddo-* images]"
        );
    }
    println!("\n[remove global settings and worker_config.toml]\nrm -rf {}", paths.config_dir.display());
    println!(
        "\n[remove state, assets, history, and agent auth dirs ({}, {})]\nrm -rf {}",
        paths.claude_dir.display(),
        paths.codex_dir.display(),
        paths.state_dir.display()
    );
    if let Ok(cfg) = NodeConfig::load(&paths.worker_config_path)
        && let Some(sc) = cfg.scratch
    {
        println!("\n[remove worker scratch directory (task workdirs, data cache, artifacts)]\nrm -rf {}", sc.display());
    }
    println!(
        "\n[note] Per-project .poddo/ folders in your repositories and shared cluster mailbox directories are left untouched."
    );
}

pub fn transfer_images(app: App<'_>, cmd: crate::cli::ImageCommand) -> Result<()> {
    use crate::cli::ImageCommand;
    let App { runner, paths, cwd, .. } = app;
    runner.check_available()?;
    paths.setup()?;
    let settings = resolve_settings(paths, &WorkspaceLocation::locate(cwd), false, &[], &[])?;
    let recipe = settings.recipe_dir.as_deref();
    let tag = settings.image.as_str();
    match cmd {
        ImageCommand::Export { file } => {
            if !runner.exists("image", BASE_IMAGE) {
                build_image(runner, BASE_IMAGE, &materialize(&paths.state_dir)?, "Containerfile", &[])?;
            }
            // Upgrade pre-label project images before sending them to another host.
            if let Some(dir) = recipe
                && runner.exists("image", tag)
                && runner.inspect("image", r#"{{index .Labels "poddo.project"}}"#, tag).is_none()
            {
                check_project(runner, tag, dir)?;
                build_project_image(runner, tag, dir)?;
            }
            prepare_images(runner, paths, &settings)?;
            let mut args = ArgList::new();
            args.extend_str(["save", "-m"]).kv("-o", file.display()).extend_str([BASE_IMAGE, PROXY_IMAGE]);
            // Load must never overwrite the destination project tag before we check the labels.
            let transport = format!("localhost/poddo-transfer-{:032x}", fastrand::u128(..));
            if recipe.is_some() {
                runner.checked(&["tag", tag, &transport], "cannot tag project for export")?;
                args.push(&transport);
            }
            let saved = runner.checked(&args.refs(), "cannot save images");
            if recipe.is_some() {
                runner.checked(&["untag", tag, &transport], "cannot remove export tag")?;
            }
            saved?;
        }
        ImageCommand::Import { file } => {
            if let Some(dir) = recipe
                && runner.exists("image", tag)
            {
                check_project(runner, tag, dir)?;
            }
            let loaded = runner.checked(&["load", "-i", &file.to_string_lossy()], "cannot load images")?;
            if let Some(dir) = recipe {
                let source = loaded
                    .stdout
                    .split_whitespace()
                    .find(|s| s.starts_with("localhost/poddo-transfer-"))
                    .ok_or_else(|| anyhow::anyhow!("no project image found in archive"))?;
                check_project(runner, source, dir)?;
                let sum = recipe_cksum(dir)?;
                if runner.inspect("image", r#"{{index .Labels "poddo.recipe"}}"#, source).as_deref() != Some(&sum) {
                    bail!("archive recipe does not match {}", dir.display());
                }
                runner.checked(&["tag", source, tag], "cannot tag imported project")?;
                runner.checked(&["untag", tag, source], "cannot remove import tag")?;
            }
        }
    }
    Ok(())
}
