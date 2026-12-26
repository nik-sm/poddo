mod freshness;

use std::{
    collections::BTreeMap,
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    iterator::Signals,
};

use crate::{
    assets::materialize,
    cli::App,
    config::{
        ALLOWED_PODMAN_PREFIXES, AppPaths, BASE_IMAGE, NodeConfig, PROXY_IMAGE, ResolvedSettings, VolumeEntry,
        WorkspaceLocation, allowlist_squid_text, hostports_squid_text, init_project, resolve_optional_mailbox,
        resolve_settings, save_allowlist,
    },
    mailbox::{atomic_write_json, generate_instance_id, read_json},
    output::{
        confirm, format_duration, heading, hint, kv, kv_join, kv_opt, notice, plain, print_json, print_table, state,
    },
    runner::{ArgList, HostEnv, Podman, SelinuxMode},
    trust,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionKind<'a> {
    Sandbox,
    SingleUse,
    Worker(&'a str),
}

impl SessionKind<'_> {
    fn label(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::SingleUse => "single-use",
            Self::Worker(_) => "worker",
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
            agent: format!("podly-{id}"),
            proxy: format!("podly-{id}_proxy"),
            net: format!("podly-{id}_net"),
            session_dir: state_dir.join("sessions").join(id),
        }
    }

    fn from_name(paths: &AppPaths, raw: &str) -> Result<Self> {
        let id = raw.strip_prefix("podly-").unwrap_or(raw);
        if id.is_empty() || id.starts_with('.') || id.contains('/') {
            bail!("invalid sandbox name `{raw}`; use a name from `podly ls`");
        }
        Ok(Self::new(&paths.state_dir, id))
    }
}

// Inspect the ID and labels in one snapshot. A separate lookup by the same
// name could already describe a replacement container.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Container {
    pub id: String,
    pub state: ContainerState,
    pub config: ContainerConfig,
    pub mounts: Vec<Mount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ContainerState {
    pub running: bool,
    pub status: String,
}

#[derive(Deserialize)]
pub(crate) struct ContainerConfig {
    #[serde(rename = "Labels")]
    pub labels: BTreeMap<String, String>,
}

impl Container {
    pub(crate) fn label(&self, key: &str) -> Option<&String> {
        self.config.labels.get(key)
    }

    pub(crate) fn has_bind(&self, source: &Path, destination: &str, writable: bool) -> bool {
        self.mounts
            .iter()
            .any(|m| m.kind == "bind" && m.destination == destination && m.source == source && m.writable == writable)
    }

    pub(crate) fn inspect(runner: &dyn Podman, name: &str) -> Result<Option<Self>> {
        let out = runner.output(&["container", "inspect", "-f", "{{json .}}", name])?;
        if !out.success() && runner.output(&["container", "exists", name])?.code == 1 {
            return Ok(None);
        }
        ensure!(out.success(), "cannot inspect {name}: {}", out.stderr.trim());
        let container: Self = serde_json::from_str(&out.stdout).with_context(|| format!("cannot inspect {name}"))?;
        ensure!(
            container.id.len() == 64 && container.id.bytes().all(|b| b.is_ascii_hexdigit()),
            "missing full container ID for {name}"
        );
        Ok(Some(container))
    }

    fn workspace(&self) -> Result<&Path> {
        self.config.labels.get("podly.workspace").map(Path::new).context("missing podly.workspace label")
    }

    fn check_workspace(&self, expected: Option<&Path>) -> Result<()> {
        let owner = self.workspace()?;
        if expected.is_some_and(|ws| ws != owner) {
            bail!("{} belongs to {}. Run `podly stop` in that directory", self.id, owner.display());
        }
        Ok(())
    }

    fn sandbox(runner: &dyn Podman, names: &SessionNames, ws: Option<&Path>) -> Result<Option<Self>> {
        let Some(agent) = Self::inspect(runner, &names.agent)? else { return Ok(None) };
        match agent.config.labels.get("podly.kind").map(String::as_str) {
            Some("sandbox" | "single-use") => agent.check_workspace(ws)?,
            Some("worker") => {
                bail!("{} is a cluster worker container. Run `podly worker stop` to stop it", names.agent)
            }
            _ => bail!("cannot confirm {} is a Podly sandbox", names.agent),
        }
        Ok(Some(agent))
    }

    fn proxy(runner: &dyn Podman, names: &SessionNames) -> Result<Option<Self>> {
        let Some(proxy) = Self::inspect(runner, &names.proxy)? else { return Ok(None) };
        let labels = &proxy.config.labels;
        ensure!(
            !labels.contains_key("podly.kind")
                && labels.get("podly.proxy-for") == Some(&names.id)
                && labels.contains_key("podly.proxy"),
            "proxy ownership unconfirmed for {}",
            names.proxy
        );
        Ok(Some(proxy))
    }

    fn session_proxy(runner: &dyn Podman, names: &SessionNames, ws: Option<&Path>) -> Result<Option<Self>> {
        let Some(proxy) = Self::proxy(runner, names)? else { return Ok(None) };
        proxy.check_workspace(ws)?;
        let token: String = read_json(&names.session_dir.join("network.json"))?;
        ensure!(proxy.config.labels.get("podly.proxy") == Some(&token), "{} belongs to another session", names.proxy);
        Ok(Some(proxy))
    }

    fn remove(&self, runner: &dyn Podman, timeout: &str) -> Result<()> {
        runner.checked(&["rm", "-f", "-t", timeout, &self.id], &format!("cannot remove {}", self.id))?;
        Ok(())
    }
}

#[derive(Debug, Args, Default, Clone, PartialEq)]
pub struct PodmanOptArgs {
    /// Grant a Linux capability (repeatable)
    #[arg(long, value_name = "CAP", help_heading = "Container Options")]
    pub cap_add: Vec<String>,
    /// Pass a Podman --security-opt option (repeatable)
    #[arg(long, value_name = "OPT", help_heading = "Container Options")]
    pub security_opt: Vec<String>,
    /// Bind-mount a host folder (repeatable)
    #[arg(short = 'v', long, value_name = "SRC:DST[:ro]", help_heading = "Container Options")]
    pub volume: Vec<String>,
    /// Pass a host or CDI device (repeatable)
    #[arg(long, value_name = "DEV", help_heading = "Container Options")]
    pub device: Vec<String>,
}

impl PodmanOptArgs {
    fn validated_opts(&self) -> Result<Vec<String>> {
        let mut opts = Vec::new();
        let groups = [&self.cap_add, &self.security_opt, &self.volume, &self.device];
        for (prefix, values) in ALLOWED_PODMAN_PREFIXES.iter().zip(groups) {
            for v in values {
                ensure!(!v.is_empty(), "invalid podman option: '{prefix}' requires a non-empty value");
                // Podman would create an empty volume of that name instead.
                ensure!(
                    prefix != &"--volume=" || v.starts_with('/'),
                    "--volume {v} needs an absolute host path, such as {}",
                    std::env::current_dir().unwrap_or_default().join(v).display()
                );
                opts.push(format!("{prefix}{v}"));
            }
        }
        Ok(opts)
    }
}

#[derive(Debug, Args, Default, PartialEq)]
pub struct SandboxLaunchArgs {
    /// Set or forward a variable (repeatable)
    #[arg(short = 'e', value_name = "VAR[=VALUE]", help_heading = "Sandbox Options")]
    pub envs: Vec<String>,
    /// Turn the network off
    #[arg(long, help_heading = "Sandbox Options")]
    pub offline: bool,
    /// Use new or changed .podly/ settings without asking
    #[arg(long, help_heading = "Sandbox Options")]
    pub trust: bool,
    #[command(flatten)]
    pub podman: PodmanOptArgs,
    /// Mount /mailbox and optional read-only /shared-data
    #[arg(long, help_heading = "Cluster Integration")]
    pub cluster: bool,
    /// Command to run after -- (default: zsh)
    #[arg(last = true, value_name = "CMD")]
    pub cmd: Vec<String>,
}

#[derive(Debug, Args)]
pub struct TmpArgs {
    /// Also allow this site or host:port. With --offline, only these (repeatable)
    #[arg(long, value_name = "HOST", help_heading = "Sandbox Options")]
    pub allow: Vec<String>,
    #[command(flatten)]
    pub launch: SandboxLaunchArgs,
}

#[derive(Debug, Args)]
pub struct AllowArgs {
    /// A site such as docs.rs, a domain with everything below it such as .crates.io, or host:port
    #[arg(required = true, value_name = "HOST")]
    pub hosts: Vec<String>,
    /// Keep it in the allowlist, also for later sandboxes
    #[arg(long)]
    pub save: bool,
    /// Use new or changed .podly/ settings without asking
    #[arg(long)]
    pub trust: bool,
}

pub struct SessionLock {
    file: fs::File,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        // A concurrent subprocess can hold a copy between fork and exec.
        // Release at the end of this critical section even in that window.
        let _ = self.file.unlock();
    }
}

#[test]
fn a_duplicate_descriptor_does_not_extend_the_session_lock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let names = SessionNames::new(dir.path(), "example");
    let guard = SessionLock::acquire(&names)?;
    let inherited = guard.file.try_clone()?;
    assert!(SessionLock::within(&names, Duration::ZERO).is_err());
    drop(guard);
    let _next = SessionLock::acquire(&names)?;
    drop(inherited);
    assert!(SessionLock::within(&names, Duration::ZERO).is_err());
    Ok(())
}

impl SessionLock {
    /// Commands for one sandbox or worker take turns. Most need a second or two.
    pub fn acquire(names: &SessionNames) -> Result<Self> {
        Self::within(names, Duration::from_secs(20))
    }

    fn within(names: &SessionNames, limit: Duration) -> Result<Self> {
        let file = Self::open(names)?;
        let start = Instant::now();
        let mut told = false;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(fs::TryLockError::WouldBlock) if start.elapsed() < limit => {
                    if !told && start.elapsed() >= Duration::from_secs(1) {
                        notice(format_args!("waiting for another podly command on {}", names.agent));
                        told = true;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => {
                    bail!("cannot lock {} (another podly process may be starting or stopping it): {e}", names.agent)
                }
            }
        }
    }

    fn open(names: &SessionNames) -> Result<fs::File> {
        let dir = names.session_dir.parent().unwrap_or(names.session_dir.as_path());
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("{}.lock", names.id));
        // Keep the inode in place so concurrent opens always lock the same file.
        Ok(fs::File::options().create(true).truncate(false).write(true).open(path)?)
    }
}

fn running_sandbox_names(runner: &dyn Podman) -> Result<Vec<String>> {
    Ok(runner
        .checked(&["ps", "--filter", "label=podly.kind", "--format", "{{.Names}}"], "failed to list sandboxes")?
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

fn recipe_changed(runner: &dyn Podman, settings: &ResolvedSettings) -> bool {
    let Some(ref recipe_dir) = settings.recipe_dir else {
        return false;
    };
    let built = runner.inspect("image", "{{index .Labels \"podly.recipe\"}}", &settings.image);
    recipe_cksum(recipe_dir).map(|want| built.as_deref() != Some(want.as_str())).unwrap_or(true)
}

fn build_image(runner: &dyn Podman, tag: &str, dir: &Path, reason: &str, extra: &[&str]) -> Result<()> {
    let mut args = ArgList::new();
    args.push("build").extend_str(extra.iter().copied());
    let (kind, file) = match tag {
        BASE_IMAGE => ("base", "Containerfile"),
        PROXY_IMAGE => ("proxy", "Containerfile.proxy"),
        _ => ("project", "Containerfile"),
    };
    notice(format_args!("building {kind} image {tag} ({reason})"));
    if !matches!(tag, BASE_IMAGE | PROXY_IMAGE) {
        args.kv("--label", format!("podly.recipe={}", recipe_cksum(dir)?));
        args.kv("--build-arg", format!("BASE={BASE_IMAGE}"));
    }
    for (name, value) in freshness::inputs(runner, tag, dir)? {
        args.kv("--label", format!("{name}={value}"));
    }
    args.kv("-t", tag).kv("-f", dir.join(file).display()).push(dir.to_string_lossy());
    let code = runner.status(&args.refs())?;
    ensure!(code == 0, "failed to build image {tag} (exit {code})");
    Ok(())
}

pub fn prepare_images(runner: &dyn Podman, paths: &AppPaths, settings: &ResolvedSettings) -> Result<()> {
    let reason = if !runner.exists("image", &settings.image) {
        Some("missing")
    } else if recipe_changed(runner, settings) {
        Some("Containerfile changed")
    } else {
        None
    };
    if let Some(reason) = reason {
        if settings.recipe_dir.is_none() || !runner.exists("image", BASE_IMAGE) {
            build_image(runner, BASE_IMAGE, &materialize(&paths.state_dir)?, "missing", &[])?;
        } else {
            freshness::warn(runner, BASE_IMAGE, None);
        }
        if let Some(dir) = &settings.recipe_dir {
            build_image(runner, &settings.image, dir, reason, &[])?;
        }
    } else {
        freshness::warn(runner, &settings.image, settings.recipe_dir.as_deref());
    }
    if settings.uses_proxy {
        if runner.exists("image", PROXY_IMAGE) {
            freshness::warn(runner, PROXY_IMAGE, None);
        } else {
            build_image(runner, PROXY_IMAGE, &materialize(&paths.state_dir)?, "missing", &[])?;
        }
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
    let session: String = read_json(&names.session_dir.join("network.json"))?;
    args.extend_str(["run", "--pull=never", "--http-proxy=false", "-d"])
        .kv("--label", format!("podly.proxy-for={}", names.id))
        .kv("--label", format!("podly.proxy={session}"))
        .kv("--name", &names.proxy)
        .kv("--label", format!("podly.workspace={}", ws.display()))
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
            let lines: Vec<_> = logs.lines().collect();
            bail!(
                "the network proxy did not start. Its last messages:\n  {}\nCheck the entries in {} and any sites you allowed",
                lines.get(lines.len().saturating_sub(8)..).unwrap_or_default().join("\n  "),
                settings.allow_file.display()
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let fmt = format!("{{{{(index .NetworkSettings.Networks \"{}\").IPAddress}}}}", names.net);
    runner
        .inspect("container", &fmt, &names.proxy)
        .with_context(|| format!("could not determine proxy IP for {}", names.proxy))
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
        notice(format_args!("blocked requests to {blocked}. Allow a host with `podly allow HOST --save`"));
    }
}

fn save_hosts(loc: &WorkspaceLocation, hosts: &[String], allow_file: &Path) -> Result<()> {
    let in_project = loc.local_dir.as_deref().is_some_and(|dir| allow_file.starts_with(dir));
    let covered = save_allowlist(allow_file, hosts, !in_project)?;
    // Approve just these hosts, not what else the project's file may say by now.
    if in_project && let Some(copy) = &loc.approved {
        save_allowlist(&copy.join("allowlist.txt"), hosts, false)?;
    }
    for note in &covered {
        notice(note);
    }
    if covered.len() < hosts.len() {
        notice(format_args!("saved to {}", allow_file.display()));
    }
    Ok(())
}

// A named stop can find an orphaned sandbox with no remaining workspace
// label. It can clear that session, but must not touch a checkout.
#[derive(Clone, Copy)]
pub(crate) enum SessionOwner<'a> {
    Sandbox(Option<&'a Path>),
    Worker(&'a str),
}

impl SessionOwner<'_> {
    fn label(self) -> Option<String> {
        match self {
            Self::Worker(node) => Some(format!("worker:{node}")),
            Self::Sandbox(ws) => ws.map(|path| {
                let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
                format!("sandbox:{digest:x}")
            }),
        }
    }
}

// Call only after removing the original agent or confirming its absence.
// Never use network rm -f: it would also kill attached containers.
pub(crate) fn cleanup_session(runner: &dyn Podman, names: &SessionNames, owner: SessionOwner<'_>) -> Result<()> {
    ensure!(runner.output(&["container", "exists", &names.agent])?.code == 1, "cannot confirm {} is gone", names.agent);
    let ws = match owner {
        SessionOwner::Sandbox(ws) => ws,
        SessionOwner::Worker(_) => None,
    };
    let contents =
        names.session_dir.try_exists()?.then(|| session_contents(names, owner)).transpose().with_context(|| {
            format!("check ownership and contents of {} before retrying", names.session_dir.display())
        })?;
    if let Some(proxy) = Container::session_proxy(runner, names, ws)? {
        ensure!(
            names.session_dir.join("owner.json").try_exists()?,
            "cannot confirm proxy ownership for {}",
            names.agent
        );
        proxy.remove(runner, "2")?;
    }
    let Some(contents) = contents else { return Ok(()) };
    cleanup_network(runner, names)?;
    for entry in contents {
        if entry.file_type().is_dir() {
            fs::remove_dir(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    fs::remove_dir(&names.session_dir)?;
    Ok(())
}

fn cleanup_network(runner: &dyn Podman, names: &SessionNames) -> Result<()> {
    let receipt = names.session_dir.join("network.json");
    if !receipt.try_exists()? {
        return Ok(());
    }
    let owner: String = read_json(&receipt)?;
    remove_network(runner, names, "podly.session", &owner)
}

fn remove_network(runner: &dyn Podman, names: &SessionNames, key: &str, owner: &str) -> Result<()> {
    match runner.output(&["network", "exists", &names.net])?.code {
        1 => return Ok(()),
        0 => {}
        _ => bail!("cannot inspect network {}", names.net),
    }
    #[derive(Deserialize)]
    struct Network {
        id: String,
        labels: Option<BTreeMap<String, String>>,
    }
    let raw = runner.inspect("network", "{{json .}}", &names.net).context("cannot identify sandbox network")?;
    let network: Network = serde_json::from_str(&raw)?;
    if network.labels.as_ref().and_then(|labels| labels.get(key)).map(String::as_str) != Some(owner) {
        notice(format_args!("left unrelated network {} in place", names.net));
        return Ok(());
    }
    ensure!(network.id.len() == 64 && network.id.bytes().all(|b| b.is_ascii_hexdigit()), "missing network ID");
    runner.checked(&["network", "rm", &network.id], "cannot remove sandbox network")?;
    Ok(())
}

// Check the whole session before removing anything. A sandbox name alone
// is not evidence that we own an options file, or policy.
fn session_contents(names: &SessionNames, owner: SessionOwner<'_>) -> Result<Vec<walkdir::DirEntry>> {
    let dir = &names.session_dir;
    ensure!(dir.symlink_metadata()?.is_dir(), "expected a plain session directory");
    let marker_path = dir.join("owner.json");
    let marked = marker_path.try_exists()?;
    if marked {
        let stored: String = read_json(&marker_path)?;
        let matches = match owner.label() {
            Some(label) => stored == label,
            None => stored.starts_with("sandbox:"),
        };
        ensure!(matches, "{} belongs to a different workspace or worker", names.agent);
    }
    let mut entries = Vec::new();
    let mut marker = None;
    for entry in walkdir::WalkDir::new(dir).follow_root_links(false).min_depth(1).contents_first(true) {
        let entry = entry?;
        let path = entry.path();
        let relative = path.strip_prefix(dir)?;
        let kind = entry.file_type();
        let known = match relative.to_str() {
            Some("owner.json") if kind.is_file() => {
                marker = Some(entry);
                continue;
            }
            Some("network.json" | "options.json" | "squid/allowlist.txt" | "squid/hostports.conf") => {
                marked && kind.is_file()
            }
            Some("squid") => kind.is_dir(),
            _ => false,
        };
        ensure!(known, "unrecognized session entry {}", path.display());
        entries.push(entry);
    }
    // Leave the owner marker until the other files are gone so stop can resume.
    entries.extend(marker);
    Ok(entries)
}

fn add_persistent_volumes(
    runner: &dyn Podman,
    args: &mut ArgList,
    vol_prefix: &str,
    owner: &str,
    volumes: &[VolumeEntry],
) -> Result<()> {
    // Separate local volume identity from portable image tags. Check the full label too.
    let digest = format!("{:x}", Sha256::digest(owner.as_bytes()));
    for v in volumes {
        let vol_name = format!("{vol_prefix}-{}-{digest:.16}", v.name);
        let suffix = if !runner.exists("volume", &vol_name) {
            runner.checked(
                &["volume", "create", "--label", &format!("podly.owner={owner}"), &vol_name],
                &format!("failed to create podman volume {vol_name}"),
            )?;
            ":U"
        } else {
            let raw = runner
                .inspect("volume", "{{json .Labels}}", &vol_name)
                .with_context(|| format!("cannot inspect volume {vol_name}"))?;
            let labels: Option<BTreeMap<String, String>> = serde_json::from_str(&raw)?;
            let recorded = labels.as_ref().and_then(|l| l.get("podly.owner"));
            ensure!(
                recorded.map(String::as_str) == Some(owner),
                "cannot confirm ownership of volume {vol_name} for {owner}. Preserve it and choose a distinct checkout path, worker or volume name"
            );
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
    owner: SessionOwner<'a>,
    persistent: bool,
}

impl SessionGuard<'_> {
    pub fn persist(mut self) {
        self.persistent = true;
    }
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        if !self.persistent
            && let Err(err) = cleanup_session(self.runner, self.names, self.owner)
        {
            notice(format_args!("retained session {}: {err:#}", self.names.agent));
        }
    }
}

// Preparing a tag does not reserve it. Another checkout can rebuild the
// same named image before launch. Verify the ID we will actually run.
pub(crate) fn image_id(runner: &dyn Podman, settings: &ResolvedSettings) -> Result<String> {
    let image = &settings.image;
    let id = runner.inspect("image", "{{.Id}}", image).with_context(|| format!("cannot inspect image {image}"))?;
    ensure!(id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()), "missing image ID for {image}");
    if let Some(recipe) = &settings.recipe_dir {
        let built = runner.inspect("image", r#"{{index .Labels "podly.recipe"}}"#, &id);
        ensure!(
            built.as_deref() == Some(&recipe_cksum(recipe)?),
            "recipe for {image} changed during launch. Check for concurrent builds"
        );
    }
    Ok(id)
}

pub(crate) type Bind = (PathBuf, &'static str, &'static str);

// Even a valid root bind can be hidden in part by a later volume.
fn check_extra_destinations(settings: &ResolvedSettings, binds: &[Bind]) -> Result<()> {
    let options = settings.all_opts.iter().filter_map(|v| {
        let spec = v.strip_prefix("--volume=").or_else(|| v.strip_prefix("--device="))?;
        Some(
            spec.split(':')
                .nth(1)
                .filter(|p| p.starts_with('/'))
                .unwrap_or_else(|| spec.split(':').next().unwrap_or(spec)),
        )
    });
    for dest in settings.volumes.iter().map(|v| v.dest.as_str()).chain(options) {
        let path = Path::new(dest);
        ensure!(!path.components().any(|p| p == std::path::Component::ParentDir), "ambiguous mount destination {dest}");
        for (_, root, _) in binds {
            ensure!(
                !path.starts_with(root) && !Path::new(root).starts_with(path),
                "mount at {dest} conflicts with Podly's cluster mount at {root}"
            );
        }
    }
    Ok(())
}

pub(crate) fn build_session_run_args<'a>(
    app: App<'a>,
    loc: &'a WorkspaceLocation,
    settings: &ResolvedSettings,
    names: &'a SessionNames,
    kind: SessionKind<'a>,
    envs: &[String],
    extra_binds: &[Bind],
) -> Result<(ArgList, SessionGuard<'a>)> {
    let App { runner, paths, .. } = app;
    if !extra_binds.is_empty() {
        check_extra_destinations(settings, extra_binds)?;
    }
    fs::create_dir_all(paths.state_dir.join("sessions"))?;
    fs::create_dir(&names.session_dir)?;
    let guard = SessionGuard {
        runner,
        names,
        owner: match kind {
            SessionKind::Worker(node) => SessionOwner::Worker(node),
            _ => SessionOwner::Sandbox(Some(&loc.ws)),
        },
        persistent: false,
    };
    fs::create_dir_all(names.session_dir.join("squid"))?;
    let worker = matches!(kind, SessionKind::Worker(_));
    let owner = guard.owner.label().context("missing session owner")?;
    atomic_write_json(&names.session_dir.join("owner.json"), &owner)?;

    let mut args = ArgList::new();
    // Podman would otherwise copy the host's proxy variables, which can hold a password.
    args.extend_str(["run", "--pull=never", "--init", "--http-proxy=false"]);
    // Do not let image VOLUME directives create mounts inside cluster binds.
    if !extra_binds.is_empty() {
        args.push("--image-volume=ignore");
    }
    if worker {
        // Keep the original container and logs for inspection even on early exit.
        // Jobs get a fresh /proc of their own, which the kernel allows only
        // if this one hides nothing. File permissions still protect it.
        args.extend_str(["--pid=private", "--restart=no", "--security-opt=unmask=ALL"]);
    } else {
        args.push("--rm");
    }
    args.kv("--name", &names.agent)
        .kv("--label", format!("podly.workspace={}", loc.ws.display()))
        .kv("--label", format!("podly.kind={}", kind.label()))
        .kv("--userns", "keep-id:uid=1000,gid=1000")
        .kv("--user", "1000:1000")
        .kv("--cap-drop", "all")
        .kv("--security-opt", "no-new-privileges")
        .env("TERM")
        .env("COLORTERM")
        .env("PODLY_SANDBOX=1");

    if !worker {
        let dotfiles = paths.config_dir.join("dotfiles");
        for entry in walkdir::WalkDir::new(&dotfiles).min_depth(1).into_iter().flatten() {
            if entry.path_is_symlink() && entry.path().read_link().is_ok_and(|path| path.is_absolute()) {
                notice(format_args!(
                    "{} is an absolute symlink. Use a regular file if the target is only on the host",
                    entry.path().display()
                ));
            }
        }
        args.vol(&dotfiles, "/home/dev/.dotfiles", "ro");
        args.kv("-w", &loc.workdir).vol(&paths.claude_dir, "/home/dev/.claude", "rw").vol(
            &paths.codex_dir,
            "/home/dev/.codex",
            "rw",
        );
        if let Some(parent) = settings.history_path.parent() {
            fs::create_dir_all(parent)?;
            args.vol(parent, "/home/dev/.local/state/podly", "rw")
                .env("HISTFILE=/home/dev/.local/state/podly/zsh_history");
        }
        mount_workspace(loc, &mut args);
        for dir in [&paths.config_dir, &paths.state_dir] {
            protect_own_files(dir, loc, &mut args)?;
        }
    }
    if !settings.volumes.is_empty() {
        let prefix = if worker { names.agent.clone() } else { format!("podly-{}", loc.name) };
        add_persistent_volumes(runner, &mut args, &prefix, &owner, &settings.volumes)?;
    }
    for (src, dst, mode) in extra_binds {
        args.vol(src, dst, mode);
    }
    args.extend_str(settings.all_opts.iter().cloned());
    if !worker && settings.env_file.is_file() {
        args.kv("--env-file", settings.env_file.display());
    }
    for e in envs {
        args.env(e);
    }

    // Re-entry needs the address originally given to the agent, even if the proxy died.
    // Override any inherited image label in both modes.
    if !settings.uses_proxy {
        args.kv("--network", "none").kv("--label", "podly.proxy-ip=none");
    } else {
        let owner = generate_instance_id()?;
        atomic_write_json(&names.session_dir.join("network.json"), &owner)?;
        runner.checked(
            &[
                "network",
                "create",
                "--internal",
                "--disable-dns",
                "--label",
                &format!("podly.network-for={}", names.id),
                "--label",
                &format!("podly.session={owner}"),
                &names.net,
            ],
            &format!("failed to create internal network {}", names.net),
        )?;
        let proxy_ip = start_proxy(app, names, &loc.ws, settings, None)?;
        args.kv("--label", format!("podly.proxy-ip={proxy_ip}"));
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

/// Our settings and approvals can lie inside the project, for example when it
/// is ~/.config. Changing them could give the next sandbox any host folder.
fn protect_own_files(dir: &Path, loc: &WorkspaceLocation, args: &mut ArgList) -> Result<()> {
    let dir = dir.canonicalize()?;
    ensure!(!loc.ws.starts_with(&dir), "{} holds Podly's own files. Change them on the host", dir.display());
    let Ok(inside) = dir.strip_prefix(&loc.ws) else { return Ok(()) };
    // Make every folder on the way a mount, so that none can be swapped.
    let steps: Vec<_> = inside.ancestors().filter(|step| !step.as_os_str().is_empty()).collect();
    for step in steps.into_iter().rev() {
        let mode = if step == inside { "ro" } else { "rw" };
        args.vol(&loc.ws.join(step), format!("{}/{}", loc.cws, step.display()), mode);
    }
    Ok(())
}

/// Say first what the agent will see, so that a wrong folder is noticed.
fn announce(loc: &WorkspaceLocation, paths: &AppPaths) {
    let settings = loc.local_dir.as_ref().unwrap_or(&paths.config_dir);
    notice(format_args!("project folder: {}", loc.ws.display()));
    notice(format_args!("settings: {}", settings.display()));
    if let Some(repository) = loc.repository_above() {
        notice(format_args!(
            "Git metadata is outside the sandbox. For the full repository, run `podly run` in {}",
            repository.display()
        ));
    }
}

/// What the user added to every sandbox and worker, as `podly info` shows it.
pub(crate) fn announce_options(settings: &ResolvedSettings) {
    if !settings.all_opts.is_empty() {
        notice(format_args!("Podman options: {}", settings.all_opts.join(" ")));
    }
}

fn mount_workspace(loc: &WorkspaceLocation, args: &mut ArgList) {
    let ws = &loc.ws;
    args.vol(ws, &loc.cws, "rw");
    if ws.join(".git").is_file() {
        notice(
            "Git does not work in this sandbox, because the repository of this worktree or submodule is elsewhere. \
             Start podly in the main checkout, and create worktrees inside it",
        );
    }
}

#[derive(Default, Serialize, Deserialize)]
struct SavedOptions {
    allow: Vec<String>,
    podman_opts: Vec<String>,
    offline: bool,
    // A bind can still refer to the old inode after a directory swap or
    // an atomic upgrade at the same path. Podman reports the path only.
    sources: SourceIds,
}

type SourceIds = BTreeMap<PathBuf, (u64, u64)>;

fn source_identity(path: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).with_context(|| format!("inspect mount source {}", path.display()))?;
    Ok((meta.dev(), meta.ino()))
}

fn read_saved_options(session_dir: &Path) -> Result<SavedOptions> {
    read_json(&session_dir.join("options.json"))
        .context("cannot confirm sandbox startup settings. Run `podly stop` and restart")
}

fn write_saved_options(session_dir: &Path, mut normalized: SavedOptions) -> Result<()> {
    normalized.allow.sort_unstable();
    normalized.allow.dedup();
    atomic_write_json(&session_dir.join("options.json"), &normalized)
}

fn requested_cluster(app: App<'_>, requested: bool) -> Result<Option<NodeConfig>> {
    if !requested {
        return Ok(None);
    }
    ensure!(app.env.os_name() == "linux", "--cluster needs a Linux host. Run podly there, for example over SSH");
    let cfg = resolve_cluster_config(app, NodeConfig::load(&app.paths.worker_config_path)?)?;
    cfg.check_mounts()?;
    Ok(Some(cfg))
}

fn resolve_cluster_config(app: App<'_>, mut cfg: NodeConfig) -> Result<NodeConfig> {
    cfg.mailbox = resolve_optional_mailbox(None, &cfg, app.env, false);
    cfg.resolve_storage(app.cwd)?;
    // Podman may report the original source spelling even after a symlink
    // points somewhere else. Save the actual target in the bind arguments.
    for path in [&mut cfg.mailbox, &mut cfg.shared_data].into_iter().flatten() {
        if path.is_dir() {
            *path = path.canonicalize()?;
        }
    }
    Ok(cfg)
}

fn cluster_extra_binds(app: App<'_>, cluster: bool) -> Result<Vec<Bind>> {
    let paths = app.paths;
    let Some(node_cfg) = requested_cluster(app, cluster)? else { return Ok(Vec::new()) };
    let mb = node_cfg.mailbox.with_context(|| {
        format!(
            "cluster mount requested, but no mailbox configured; set PODLY_MAILBOX or configure `mailbox` in {}",
            paths.worker_config_path.display()
        )
    })?;
    let exe = std::env::current_exe().context("cannot locate podly for --cluster")?;
    let mut binds = vec![(mb, "/mailbox", "rw"), (exe, "/usr/local/bin/podly", "ro")];
    if let Some(sd) = node_cfg.shared_data {
        binds.push((sd, "/shared-data", "ro"));
    }
    Ok(binds)
}

fn init_launch(app: App<'_>, trust: bool) -> Result<WorkspaceLocation> {
    let App { runner, paths, cwd, .. } = app;
    paths.setup()?;
    let mut loc = WorkspaceLocation::locate(cwd);
    ensure!(!loc.ws.to_string_lossy().contains(':'), "Podman cannot mount {}, because of the colon", loc.ws.display());
    runner.check_available()?;
    trust::check(paths, app.env, &mut loc, trust)?;
    Ok(loc)
}

#[derive(Default)]
struct ClusterMounts {
    mailbox: Option<PathBuf>,
    shared_data: Option<PathBuf>,
    client: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Mount {
    #[serde(rename = "Type")]
    pub kind: String,
    pub source: PathBuf,
    pub destination: String,
    #[serde(rename = "RW")]
    pub writable: bool,
}

fn cluster_mounts(agent: &Container) -> Result<ClusterMounts> {
    let mut mounts = ClusterMounts::default();
    for m in &agent.mounts {
        let (target, writable) = match m.destination.as_str() {
            "/mailbox" => (&mut mounts.mailbox, true),
            "/shared-data" => (&mut mounts.shared_data, false),
            "/usr/local/bin/podly" => (&mut mounts.client, false),
            dest if Path::new(dest).starts_with("/mailbox") || Path::new(dest).starts_with("/shared-data") => {
                bail!("unexpected cluster mount at {dest}. Run `podly stop` then `podly run --cluster`");
            }
            _ => continue,
        };
        if m.kind != "bind" || m.writable != writable || target.replace(m.source.clone()).is_some() {
            bail!("unexpected cluster mount at {}. Run `podly stop` then `podly run --cluster`", m.destination);
        }
    }
    Ok(mounts)
}

fn check_cluster_mounts(app: App<'_>, agent: &Container, sources: &SourceIds, requested: bool) -> Result<()> {
    let Some(cfg) = requested_cluster(app, requested)? else { return Ok(()) };
    let mounts = cluster_mounts(agent)?;
    if mounts.mailbox.is_none() || mounts.mailbox != cfg.mailbox || mounts.shared_data != cfg.shared_data {
        bail!("cluster mounts missing or changed. Run `podly stop` then `podly run --cluster`");
    }
    let client = std::env::current_exe()?;
    if mounts.client.as_ref() != Some(&client) || sources.get(&client) != Some(&source_identity(&client)?) {
        notice(
            "podly was updated since this sandbox started, which still has the old version inside. `podly stop` and `podly run --cluster` bring in the new one",
        );
    }
    for path in [mounts.mailbox, mounts.shared_data].into_iter().flatten() {
        ensure!(
            sources.get(&path) == Some(&source_identity(&path)?),
            "cannot confirm original cluster mount at {}. Run `podly stop` then `podly run --cluster`",
            path.display()
        );
    }
    Ok(())
}

fn reenter_sandbox(
    app: App<'_>,
    loc: &WorkspaceLocation,
    names: &SessionNames,
    agent: &Container,
    req: &SandboxLaunchArgs,
) -> Result<()> {
    let podman_opts = req.podman.validated_opts()?;
    let saved = read_saved_options(&names.session_dir)?;
    if !req.envs.is_empty() || !podman_opts.is_empty() || (req.offline && !saved.offline) {
        bail!("{} is currently running; use `podly stop` first to start it with these options", names.agent);
    }
    check_cluster_mounts(app, agent, &saved.sources, req.cluster)?;
    if saved.sources.get(&loc.ws) != Some(&source_identity(&loc.ws)?) || !agent.has_bind(&loc.ws, &loc.cws, true) {
        bail!("the project folder was replaced. Run `podly stop` then `podly run` to refresh mounts");
    }
    let settings = resolve_settings(app.paths, loc, saved.offline, &saved.allow, &saved.podman_opts)?;
    announce(loc, app.paths);
    settings.print_notices();
    if recipe_changed(app.runner, &settings) {
        notice("Containerfile changed. Run `podly stop` then `podly run` to rebuild");
    } else {
        freshness::warn(app.runner, &settings.image, settings.recipe_dir.as_deref());
    }
    if settings.uses_proxy {
        freshness::warn(app.runner, PROXY_IMAGE, None);
    }
    update_network(app, loc, names, agent, &settings, || Ok(()))
}

/// Give a running sandbox the network access in these settings. `commit` runs
/// once it is clear that this can work, and before anything is granted.
fn update_network(
    app: App<'_>,
    loc: &WorkspaceLocation,
    names: &SessionNames,
    agent: &Container,
    settings: &ResolvedSettings,
    commit: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if !settings.uses_proxy {
        return commit();
    }
    let ip = agent
        .label("podly.proxy-ip")
        .filter(|v| *v != "none")
        .context("this sandbox started offline. To allow sites, run `podly stop`, then `podly run`")?;
    let proxy = Container::session_proxy(app.runner, names, Some(&loc.ws))?;
    commit()?;
    if !proxy.as_ref().is_some_and(|p| p.state.running) || policy_pending(&names.session_dir, &settings.policy) {
        if let Some(proxy) = proxy {
            warn_blocked(app.runner, &proxy.id);
            proxy.remove(app.runner, "2")?;
        }
        start_proxy(app, names, &loc.ws, settings, Some(ip))?;
        notice("updated network access");
    }
    Ok(())
}

/// Allow sites for this folder's running sandbox, or from now on.
pub fn allow_hosts(app: App<'_>, args: AllowArgs) -> Result<()> {
    let App { runner, paths, .. } = app;
    let loc = init_launch(app, args.trust)?;
    let names = SessionNames::new(&paths.state_dir, &loc.name);
    let _lock = SessionLock::acquire(&names)?;
    let Some(agent) = Container::sandbox(runner, &names, Some(&loc.ws))?.filter(|c| c.state.running) else {
        ensure!(
            args.save,
            "no sandbox runs for this folder. Start it with `podly run`, or add --save to allow this from now on"
        );
        let settings = resolve_settings(paths, &loc, false, &[], &[])?;
        return save_hosts(&loc, &args.hosts, &settings.allow_file);
    };
    let mut saved = read_saved_options(&names.session_dir)?;
    saved.allow.extend(args.hosts.iter().cloned());
    let settings = resolve_settings(paths, &loc, saved.offline, &saved.allow, &saved.podman_opts)?;
    // A failed save must not grant new access to a running sandbox.
    update_network(app, &loc, &names, &agent, &settings, || {
        if args.save { save_hosts(&loc, &args.hosts, &settings.allow_file) } else { Ok(()) }
    })?;
    if args.save {
        // The file now grants these, so a later edit can also revoke them.
        saved.allow.retain(|host| !args.hosts.contains(host));
    } else {
        notice(format_args!("allowed until `podly stop`: {}. Add --save to keep it", args.hosts.join(", ")));
    }
    write_saved_options(&names.session_dir, saved)
}

fn wait_sandbox_ready(runner: &dyn Podman, agent: &str) -> Result<()> {
    for _ in 0..50 {
        if runner.output(&["exec", agent, "test", "-e", "/tmp/podly-ready"])?.success() {
            return Ok(());
        }
        if !runner.check_running(agent)? {
            bail!("the sandbox stopped right after it started. Run `podly tmp` to see it start in the foreground");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("sandbox {agent} has not confirmed readiness. Inspect the container before `podly stop`")
}

pub fn run_sandbox(app: App<'_>, req: SandboxLaunchArgs) -> Result<i32> {
    let App { runner, paths, .. } = app;
    let loc = init_launch(app, req.trust)?;
    let names = SessionNames::new(&paths.state_dir, &loc.name);
    let lock = SessionLock::acquire(&names)?;
    let agent = Container::sandbox(runner, &names, Some(&loc.ws))?;
    let id = match agent {
        Some(agent) if agent.state.running => {
            reenter_sandbox(app, &loc, &names, &agent, &req)?;
            agent.id
        }
        stopped => {
            if let Some(agent) = stopped {
                agent.remove(runner, "5")?;
            }
            return launch_fresh_session(app, &loc, &names, Some(lock), &req, &[]);
        }
    };

    drop(lock);
    podman_exec(app, &id, Some(&loc.workdir), &req.cmd)
}

pub fn run_once(app: App<'_>, TmpArgs { allow, launch: req }: TmpArgs) -> Result<i32> {
    let paths = app.paths;
    let loc = init_launch(app, req.trust)?;
    let ts = Timestamp::now().as_second();
    let names = SessionNames::new(&paths.state_dir, &format!("{}-{ts}-{}", loc.name, std::process::id()));
    launch_fresh_session(app, &loc, &names, None, &req, &allow)
}

fn launch_fresh_session(
    app: App<'_>,
    loc: &WorkspaceLocation,
    names: &SessionNames,
    lock: Option<SessionLock>,
    req: &SandboxLaunchArgs,
    allow: &[String],
) -> Result<i32> {
    let kind = if lock.is_some() { SessionKind::Sandbox } else { SessionKind::SingleUse };
    let App { runner, env, paths, .. } = app;
    let podman_opts = req.podman.validated_opts()?;
    let mut settings = resolve_settings(paths, loc, req.offline, allow, &podman_opts)?;
    announce(loc, app.paths);
    announce_options(&settings);
    settings.print_notices();
    check_selinux(env, paths, &settings.all_opts)?;
    if kind == SessionKind::Sandbox {
        notice(format_args!("starting {} in the background", names.agent));
    }
    prepare_images(runner, paths, &settings)?;
    if req.cluster || settings.recipe_dir.is_some() {
        settings.image = image_id(runner, &settings)?;
    }
    let extra_binds = cluster_extra_binds(app, req.cluster)?;
    let sessions = paths.state_dir.join("sessions");
    if sessions.try_exists()? {
        let root = sessions.canonicalize()?;
        for (path, _, _) in &extra_binds {
            ensure!(!path.canonicalize()?.starts_with(&root), "keep cluster mounts outside {}", root.display());
        }
    }
    if kind == SessionKind::Sandbox {
        cleanup_session(runner, names, SessionOwner::Sandbox(Some(&loc.ws)))?;
    }
    let sources = extra_binds
        .iter()
        .map(|(src, _, _)| src)
        .chain([&loc.ws])
        .map(|src| Ok((src.clone(), source_identity(src)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let signals = (kind == SessionKind::SingleUse).then(|| Signals::new([SIGINT, SIGTERM, SIGHUP])).transpose()?;
    let (mut args, guard) = build_session_run_args(app, loc, &settings, names, kind, &req.envs, &extra_binds)?;
    if let Some(lock) = lock {
        args.extend_str(["-d", &settings.image, "sleep", "infinity"]);
        // Losing the launch response may leave the sandbox running. Preserve
        // the proxy and session for explicit inspection and stop.
        guard.persist();
        let launch = runner
            .checked(&args.refs(), &format!("failed to start {}. Check `podly ls` before retrying", names.agent))?;
        let agent = Container::sandbox(runner, names, Some(&loc.ws))?.context("sandbox disappeared during startup")?;
        ensure!(agent.id == launch.stdout.trim(), "sandbox changed during startup");
        wait_sandbox_ready(runner, &agent.id)?;
        if !extra_binds.is_empty() {
            check_cluster_mounts(app, &agent, &sources, true)?;
        }
        let allow = allow.to_vec();
        write_saved_options(&names.session_dir, SavedOptions { allow, podman_opts, offline: req.offline, sources })?;

        drop(lock);
        return podman_exec(app, &agent.id, Some(&loc.workdir), &req.cmd);
    }
    if is_tty() {
        args.push("-t");
    }
    args.push("-i").push(&settings.image).extend_str(req.cmd.iter().cloned());
    let res = match signals {
        Some(signals) => stop_on_signal(runner, &names.agent, signals, || run_attached(runner, args)),
        None => run_attached(runner, args),
    };
    if settings.uses_proxy {
        warn_blocked(runner, &names.proxy);
    }
    res
}

/// Stay alive after a signal, to remove the session once the command ends.
/// Podman passes signals on to the command, except those sent only to us.
fn stop_on_signal<T>(runner: &dyn Podman, agent: &str, mut signals: Signals, work: impl FnOnce() -> T) -> T {
    let handle = signals.handle();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            if !signals.forever().any(|signal| signal != SIGINT) {
                return;
            }
            // Repeat in case the container does not exist yet.
            while !handle.is_closed() {
                let _ = runner.output(&["stop", "--ignore", "-t", "5", agent]);
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let result = work();
        handle.close();
        result
    })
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

pub fn podman_exec(app: App<'_>, container: &str, workdir: Option<&str>, cmd: &[String]) -> Result<i32> {
    let App { runner, env, .. } = app;
    let mut term = env.env_var("TERM").filter(|s| !s.is_empty()).unwrap_or_else(|| "xterm-256color".into());
    if !runner.output(&["exec", container, "infocmp", &term])?.success() {
        term = "xterm-256color".into();
    }
    let mut args = ArgList::new();
    args.extend_str(["exec", if is_tty() { "-it" } else { "-i" }]);
    if let Some(wd) = workdir {
        args.kv("-w", wd);
    }
    args.env(format!("TERM={term}")).env("COLORTERM").push(container);
    if cmd.is_empty() {
        args.push("zsh");
    } else {
        args.extend_str(cmd.iter().cloned());
    }
    run_attached(runner, args)
}

pub fn attach_sandbox(app: App<'_>, name: &str, cmd: &[String]) -> Result<i32> {
    let runner = app.runner;
    runner.check_available()?;
    let names = SessionNames::from_name(app.paths, name)?;
    let agent = Container::sandbox(runner, &names, None)?
        .filter(|c| c.state.running && c.config.labels.get("podly.kind").is_some_and(|v| v == "sandbox"))
        .with_context(|| format!("no running sandbox named {name}. Use `podly ls`"))?;
    podman_exec(app, &agent.id, None, cmd)
}

pub fn stop_sandbox(runner: &dyn Podman, paths: &AppPaths, cwd: &Path, name_arg: Option<&str>) -> Result<()> {
    paths.setup()?;
    runner.check_available()?;

    let (names, expected) = if let Some(raw) = name_arg {
        (SessionNames::from_name(paths, raw)?, None)
    } else {
        let loc = WorkspaceLocation::locate(cwd);
        (SessionNames::new(&paths.state_dir, &loc.name), Some(loc.ws))
    };
    let _lock = SessionLock::acquire(&names)?;
    let agent = Container::sandbox(runner, &names, expected.as_deref())?;
    let ws = agent.as_ref().map(Container::workspace).transpose()?.or(expected.as_deref());
    let proxy = Container::session_proxy(runner, &names, ws)?;
    if agent.is_none() && proxy.is_none() && !names.session_dir.try_exists()? {
        ensure!(name_arg.is_none(), "no sandbox named {}. Run `podly ls` to see running sandboxes", names.agent);
        notice("no sandbox is running for this folder");
        return Ok(());
    }
    if let Some(agent) = &agent
        && io::stdin().is_terminal()
        && agent.state.running
    {
        let windows = runner.lines(&["exec", &agent.id, "tmux", "list-windows", "-a"]).len();
        if windows > 0
            && !confirm(&format!("stop {}? It ends everything that runs in it (tmux windows: {windows})", names.agent))
        {
            notice(format_args!("kept {} running", names.agent));
            return Ok(());
        }
    }

    if let Some(agent) = &agent {
        agent.remove(runner, "5")?;
    }
    if let Some(proxy) = proxy {
        warn_blocked(runner, &proxy.id);
    }
    cleanup_session(runner, &names, SessionOwner::Sandbox(ws))?;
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
        println!("No sandbox is running. Start one here with {}", hint("podly run"));
        return Ok(());
    }
    let mut args = ArgList::new();
    args.extend_str([
        "container",
        "inspect",
        "--format",
        "{{index .Config.Labels \"podly.kind\"}}\t{{.Name}}\t{{.State.StartedAt}}\t{{index .Config.Labels \"podly.workspace\"}}",
    ])
    .extend_str(names);
    let info = runner.checked(&args.refs(), "failed to inspect sandboxes")?;
    #[derive(Serialize)]
    struct SandboxRow<'a> {
        kind: &'a str,
        name: &'a str,
        started: Timestamp,
        folder: &'a str,
    }
    // Podman prints Go's format, such as 2026-01-31 12:00:00.123 -0700 MST.
    let parse = |started: &str| {
        let text = started.split(' ').take(3).collect::<Vec<_>>().join(" ");
        Timestamp::strptime("%Y-%m-%d %H:%M:%S%.f %z", text).with_context(|| format!("unexpected start time {started}"))
    };
    let mut boxes = Vec::new();
    for line in info.stdout.lines().filter(|line| !line.is_empty()) {
        let fields: Vec<_> = line.splitn(4, '\t').collect();
        let [kind, name, started, folder] = fields.as_slice() else {
            bail!("unexpected Podman inspect output: {line}");
        };
        boxes.push(SandboxRow { kind, name, started: parse(started)?, folder });
    }
    if json {
        return print_json(&boxes);
    }
    let ago = |t: Timestamp| {
        format!("{} ago", format_duration(t.duration_until(Timestamp::now()).as_secs().try_into().unwrap_or(0)))
    };
    let rows: Vec<_> =
        boxes.into_iter().map(|b| [b.kind.into(), b.name.into(), ago(b.started), b.folder.into()]).collect();
    print_table(["KIND", "NAME", "STARTED", "FOLDER"], &rows);
    println!("\nSandbox   {} or {}", hint("podly attach NAME"), hint("podly stop NAME"));
    println!("Worker    {} or {}", hint("podly worker shell"), hint("podly worker stop"));
    Ok(())
}

pub fn describe_sandbox(app: App<'_>, json: bool) -> Result<()> {
    let App { runner, env, paths, cwd } = app;
    let loc = WorkspaceLocation::locate(cwd);
    let names = SessionNames::new(&paths.state_dir, &loc.name);
    let (status, running) = if runner.check_available().is_err() {
        ("unknown (Podman unavailable)", None)
    } else {
        match Container::sandbox(runner, &names, Some(&loc.ws)) {
            Err(e) => {
                notice(format_args!("cannot inspect sandbox: {e:#}"));
                ("unknown (inspection failed)", None)
            }
            Ok(Some(c)) if c.state.running => ("running", Some(c)),
            _ => ("stopped", None),
        }
    };
    let unapproved = trust::unapproved(paths, &loc)?;
    let up = running.is_some();
    let saved = if up { read_saved_options(&names.session_dir)? } else { SavedOptions::default() };
    let settings = resolve_settings(paths, &loc, saved.offline, &saved.allow, &saved.podman_opts)?;
    let mode = if !settings.uses_proxy {
        "offline"
    } else if settings.offline {
        "temporary hosts only"
    } else {
        "allowlist"
    };

    let worker_cfg = resolve_cluster_config(app, NodeConfig::load(&paths.worker_config_path)?)?;
    let project_cluster_cfg = loc.local_dir.as_ref().map(|d| d.join("cluster_config.toml")).filter(|p| p.is_file());
    let codex_config = paths.codex_dir.join("config.toml");
    let claude_config = paths.claude_dir.join("settings.json");
    let mounts = running.as_ref().map(cluster_mounts).transpose()?.unwrap_or_default();
    let cluster_mounted = mounts.mailbox.is_some();
    let active_mailbox = mounts.mailbox.or_else(|| resolve_optional_mailbox(None, &worker_cfg, env, true));
    let shared_data = if cluster_mounted { mounts.shared_data } else { worker_cfg.shared_data };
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
            codex_config: &'a Path,
            claude_config: &'a Path,
            project_dir: Option<&'a Path>,
            unapproved: &'a [String],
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
            codex_config: &codex_config,
            claude_config: &claude_config,
            project_dir: loc.local_dir.as_deref(),
            unapproved: &unapproved,
            podman_options: &settings.all_opts,
            volumes: &settings.volumes,
            cluster_mounted,
            mailbox: active_mailbox.as_deref(),
            shared_data: shared_data.as_deref(),
            cluster_defaults: project_cluster_cfg.as_deref(),
        });
    }

    println!("{}", heading("Sandbox"));
    kv("Name", &loc.name);
    kv("Status", state(io::stdout(), status));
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
    kv("Podly config", paths.config_dir.display());
    kv("Codex config", codex_config.display());
    kv("Claude config", claude_config.display());
    kv_opt("Project dir", loc.local_dir.as_deref().map(Path::display));
    kv_join("Not yet approved", &unapproved.iter().map(plain).collect::<Vec<_>>(), ", ");
    kv_join("Podman options", &settings.all_opts, " ");
    let vols: Vec<String> = settings.volumes.iter().map(|v| format!("{}:{}", v.name, v.dest)).collect();
    kv_join("Volumes", &vols, ", ");

    let worker_config = paths.worker_config_path.is_file().then_some(&paths.worker_config_path);
    if worker_config.is_some() || project_cluster_cfg.is_some() || active_mailbox.is_some() {
        println!("\n{}", heading("Cluster"));
        kv_opt("Worker config", worker_config.map(|p| p.display()));
        kv_opt("Project defaults", project_cluster_cfg.as_deref().map(Path::display));
        kv_opt("Mailbox", active_mailbox.as_deref().map(Path::display));
        if up {
            kv("Mailbox mounted", if cluster_mounted { "yes" } else { "no" });
        }
        kv_opt("Shared data", shared_data.as_deref().map(Path::display));
    }
    Ok(())
}

fn image_settings(app: App<'_>, trust: bool) -> Result<ResolvedSettings> {
    let App { runner, paths, cwd, .. } = app;
    runner.check_available()?;
    paths.setup()?;
    let mut loc = WorkspaceLocation::locate(cwd);
    trust::check(paths, app.env, &mut loc, trust)?;
    resolve_settings(paths, &loc, false, &[], &[])
}

/// Archive every image an offline host needs to run this project.
pub fn export_images(app: App<'_>, file: &Path, trust: bool) -> Result<()> {
    let App { runner, paths, .. } = app;
    let settings = image_settings(app, trust)?;
    if let Some(dir) = &settings.recipe_dir
        && !dir.join("name").is_file()
    {
        notice(format_args!(
            "{} depends on the project path. For a different checkout path, set a unique .podly/name before export",
            settings.image
        ));
    }
    prepare_images(runner, paths, &settings)?;
    if !runner.exists("image", BASE_IMAGE) {
        build_image(runner, BASE_IMAGE, &materialize(&paths.state_dir)?, "missing", &[])?;
    }
    let mut args = ArgList::new();
    // Without -m Podman treats the other names as tags of the first image.
    args.extend_str(["save", "-m"]).kv("-o", file.display()).extend_str([BASE_IMAGE, PROXY_IMAGE]);
    if settings.recipe_dir.is_some() {
        args.push(&settings.image);
    }
    runner.checked(&args.refs(), "cannot save images")?;
    notice(format_args!(
        "exported to {}. Copy it and this project's .podly/ to the other host, then run `podly images import FILE` there",
        file.display()
    ));
    Ok(())
}

/// Load an archive and confirm that it can start this checkout without a build.
pub fn import_images(app: App<'_>, file: &Path, trust: bool) -> Result<()> {
    let settings = image_settings(app, trust)?;
    let loaded = app.runner.checked(&["load", "-i", &file.to_string_lossy()], "cannot load images")?;
    let imported =
        |tag: &str| loaded.stdout.split_whitespace().any(|word| word.strip_suffix(":latest").unwrap_or(word) == tag);
    for tag in [BASE_IMAGE, PROXY_IMAGE] {
        ensure!(imported(tag), "no {tag} in the archive. Run `podly images export FILE` on the source host");
    }
    if settings.recipe_dir.is_some() {
        ensure!(
            imported(&settings.image),
            "no {} in the archive. Set the same .podly/name on both hosts, then export again",
            settings.image
        );
        ensure!(
            !recipe_changed(app.runner, &settings),
            "the archive was built from a different Containerfile. Copy the same .podly/ to both hosts"
        );
    }
    notice(format_args!("imported images from {}. Restart any running sandbox to use them", file.display()));
    Ok(())
}

pub fn build_all_images(app: App<'_>, trust: bool) -> Result<()> {
    let App { runner, paths, .. } = app;
    let settings = image_settings(app, trust)?;
    let assets_dir = materialize(&paths.state_dir)?;
    let bust_arg = format!("AGENTS_BUST={}", Timestamp::now().as_second());
    build_image(runner, PROXY_IMAGE, &assets_dir, "requested", &["--pull=newer"])?;
    build_image(runner, BASE_IMAGE, &assets_dir, "requested", &["--pull=newer", "--build-arg", &bust_arg])?;
    if let Some(ref recipe_dir) = settings.recipe_dir {
        build_image(runner, &settings.image, recipe_dir, "requested", &[])?;
    }
    notice("images ready; restart any running sandbox to use them");
    Ok(())
}

pub fn run_init(runner: &dyn Podman, paths: &AppPaths, cwd: &Path) -> Result<()> {
    let (dir, created) = init_project(paths, cwd)?;
    let loc = WorkspaceLocation::locate(cwd);
    notice(format_args!("project settings: {}", dir.display()));
    if created.is_empty() {
        notice("all template files already exist");
    } else {
        let names: Vec<_> = created.iter().map(|(name, _)| name.as_str()).collect();
        notice(format_args!("created\n  {}", names.join("\n  ")));
        trust::approve(paths, &loc, created)?;
    }
    notice("remove .example to enable a template.\n  Inspect the settings with `podly info`.");
    if runner.running(&SessionNames::new(&paths.state_dir, &loc.name).agent) {
        notice("a sandbox is already running here. To use the new settings, run `podly stop`, then `podly run`");
    } else {
        notice("start the sandbox with `podly run`");
    }
    Ok(())
}

#[test]
fn a_stop_signal_ends_the_command_so_that_its_session_is_removed() {
    struct Stopped(std::sync::mpsc::SyncSender<String>);
    impl Podman for Stopped {
        fn output(&self, args: &[&str]) -> Result<crate::runner::CmdOutput> {
            let _ = self.0.try_send(args.join(" "));
            Ok(crate::runner::CmdOutput { code: 0, stdout: String::new(), stderr: String::new() })
        }
        fn status(&self, _: &[&str]) -> Result<i32> {
            Ok(0)
        }
        fn available(&self) -> bool {
            true
        }
    }
    let (sender, stopped) = std::sync::mpsc::sync_channel(1);
    let signals = Signals::new([SIGTERM]).unwrap();
    let wait = || {
        signal_hook::low_level::raise(SIGTERM).unwrap();
        stopped.recv_timeout(Duration::from_secs(10))
    };
    assert_eq!(stop_on_signal(&Stopped(sender), "podly-x", signals, wait).unwrap(), "stop --ignore -t 5 podly-x");
}
