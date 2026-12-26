use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use clap::Parser;
use parking_lot::Mutex;
#[cfg(target_os = "linux")]
use podly::doctor::{GpuSelection, run_doctor};
use podly::{
    cli::{Cli, dispatch},
    config::{
        AppPaths, NodeConfig, WorkspaceLocation, resolve_mailbox_dir, resolve_settings, resolve_submit_defaults,
        validate_podman_option, validate_project_env_file,
    },
    runner::{CmdOutput, GpuInfo, HostEnv, Podman, SelinuxMode},
    sandbox::stop_sandbox,
    trust,
};
use serde_json::{Value, json};

struct Container {
    labels: BTreeMap<String, String>,
    mounts: Vec<Value>,
}

#[derive(Default)]
struct FakePodmanState {
    log: Vec<String>,
    fail_proxy: bool,
    exit_code: i32,
    networks: BTreeMap<String, String>,
    lose_sandbox_reply: bool,
    worker_exits: bool,
    drained: bool,
    ignores_drain: bool,
    #[cfg(target_os = "linux")]
    fail_worker: bool,
    fail_inspect: bool,
    fail_remove: bool,
    replaced_recipe: bool,
    containers: BTreeMap<String, Container>,
    volumes: BTreeMap<String, String>,
}

#[derive(Default)]
struct FakePodman {
    state: Mutex<FakePodmanState>,
}

impl FakePodman {
    fn logs(&self) -> Vec<String> {
        self.state.lock().log.clone()
    }
}

/// What a real worker does first.
#[cfg(target_os = "linux")]
fn join(root: &Path, name: &str, binding: &str) {
    use podly::{mailbox::*, scheduler::*};
    let execution = format!("{}-process", binding.rsplit('/').next().unwrap());
    let mut client = Client::new(podly_db::Database::open(root.join("schedule-v1")).unwrap());
    let after = client.snapshot().unwrap().1.last(name).map(|w| w.registration.execution.clone());
    let grant = Registration {
        name: name.into(),
        execution: execution.clone(),
        binding: binding.into(),
        after,
        cpus: 1,
        ram_gb: 1,
        scratch_gb: None,
        devices: Default::default(),
        tags: Default::default(),
        data: false,
        nested: false,
    };
    let Plan::Pending(p) = client.plan(&Request::Register(grant)).unwrap() else { panic!() };
    assert_eq!(client.commit(&p).unwrap(), podly_db::Outcome::Committed);
    let status = NodeStatus {
        node: name.into(),
        instance_id: execution,
        state: "online".into(),
        heartbeat_utc: now_utc_rfc3339(),
        ..Default::default()
    };
    Mailbox::new(root).write_node_status(&status).unwrap();
}

fn fake_id(name: &str) -> String {
    format!("{:064x}", crc32fast::hash(name.as_bytes()))
}

impl Podman for FakePodman {
    #[expect(clippy::disallowed_macros, reason = "literal Podman fixtures")]
    fn output(&self, args: &[&str]) -> Result<CmdOutput> {
        let mut st = self.state.lock();
        st.log.push(format!("podman {}", args.join(" ")));
        let ok = |stdout: String| Ok(CmdOutput { code: 0, stdout, stderr: String::new() });
        let status =
            |cond: bool| Ok(CmdOutput { code: i32::from(!cond), stdout: String::new(), stderr: String::new() });
        let original = args.last().copied().unwrap_or("");
        let target =
            st.containers.keys().find(|k| fake_id(k) == original).cloned().unwrap_or_else(|| original.to_owned());
        let mut resolved = args.to_vec();
        if let Some(last) = resolved.last_mut() {
            *last = &target;
        }
        match resolved.as_slice() {
            ["info", "--format", fmt] if fmt.contains(".Host.ServiceIsRemote") => ok("false\n/usr\n/usr".into()),
            ["image", "inspect", "-f", "{{.Id}}", name] => ok(fake_id(name)),
            ["exec", _, "infocmp", "xterm-ghostty"] => status(false),
            ["network", "create", .., "--label", label, name] => {
                if st.networks.contains_key(*name) {
                    return status(false);
                }
                st.networks.insert((*name).into(), label.strip_prefix("podly.session=").unwrap().into());
                ok((*name).into())
            }
            ["network", "exists", name] => status(st.networks.contains_key(*name)),
            ["network", "inspect", "-f", "{{json .}}", name] => {
                ok(json!({"id":fake_id(name), "labels":{"podly.session":st.networks[*name]}}).to_string())
            }
            ["network", "rm", id] => {
                let found = st.networks.len();
                st.networks.retain(|name, _| fake_id(name) != *id);
                status(st.networks.len() < found)
            }
            ["ps", "--all", "--filter", filter, "--format", "{{.State}}"] => {
                let id = filter.strip_prefix("label=podly.instance=").unwrap();
                let found = st.containers.values().any(|c| c.labels.get("podly.instance").is_some_and(|i| i == id));
                ok(if !found {
                    ""
                } else if st.worker_exits {
                    "exited"
                } else {
                    "running"
                }
                .into())
            }
            ["ps", .., "label=podly.kind=worker", "--format", "{{.ID}}"] if !st.worker_exits => {
                let workers = st.containers.iter().filter(|(_, c)| c.labels["podly.kind"] == "worker");
                ok(workers.map(|(name, _)| fake_id(name)).collect::<Vec<_>>().join("\n"))
            }
            ["ps", "--all", "--filter", "label=podly.kind=worker", "--format", fmt] if fmt.contains("podly.node") => {
                ok(st
                    .containers
                    .values()
                    .filter_map(|c| c.labels.get("podly.node").cloned())
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            ["container", "exists", name] => status(st.containers.contains_key(*name)),
            ["image", "inspect", "-f", fmt, id]
                if st.replaced_recipe && fmt.contains("podly.recipe") && id.len() == 64 =>
            {
                ok("replaced".into())
            }
            ["image", "inspect", "-f", _, _] => ok(format!("{:08x}", crc32fast::hash(b"FROM test"))),
            ["image", "exists", name] => status(matches!(*name, "localhost/podly-base" | "localhost/podly-proxy")),
            ["load", "-i", "unrelated.tar"] => ok("Loaded image: localhost/unrelated:latest".into()),
            ["load", "-i", "partial.tar"] => ok("Loaded image: localhost/podly-base:latest".into()),
            ["load", "-i", _] => {
                let images = ["podly-base", "podly-proxy", "podly-local-gpu-tools"];
                ok(images.map(|name| format!("Loaded image: localhost/{name}:latest")).join("\n"))
            }
            ["volume", "exists", name] => status(st.volumes.contains_key(*name)),
            ["volume", "inspect", "-f", "{{json .Labels}}", name] => {
                ok(serde_json::to_string(&BTreeMap::from([("podly.owner", &st.volumes[*name])]))?)
            }
            ["volume", "create", "--label", label, name] => {
                st.volumes.insert((*name).to_owned(), label.strip_prefix("podly.owner=").unwrap().to_string());
                ok((*name).to_string())
            }
            ["container", "inspect", "-f", fmt, name] => {
                let Some(Container { labels, mounts }) = st.containers.get(*name) else {
                    return Ok(CmdOutput { code: 1, stdout: String::new(), stderr: "no such container".into() });
                };
                if st.fail_inspect {
                    return Ok(CmdOutput { code: 125, stdout: String::new(), stderr: "inspect unavailable".into() });
                }
                let out = if *fmt == "{{json .}}" {
                    let running = !st.worker_exits;
                    json!({
                        "Id": fake_id(name), "Config": {"Labels": labels}, "Mounts": mounts,
                        "State": { "Running": running, "Status": if running { "running" } else { "exited" } },
                    })
                    .to_string()
                } else if fmt.contains("Running") && st.drained {
                    "false\n".into()
                } else if fmt.contains("Running") {
                    if st.worker_exits {
                        st.containers.remove(*name);
                    }
                    "true\n".into()
                } else if fmt.contains("json .Config.Labels") {
                    serde_json::to_string(labels)?
                } else if fmt.contains("IPAddress") {
                    "10.89.0.2\n".into()
                } else {
                    labels
                        .iter()
                        .find(|(key, _)| fmt.contains(key.as_str()))
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default()
                };
                ok(out)
            }
            ["logs", _] => ok("Accepting HTTP Socket connections\n".into()),
            ["run", ..] if st.fail_proxy && !args.iter().any(|arg| arg.starts_with("podly.kind=")) => status(false),
            ["run", ..] => {
                let (mut cname, mut labels) = (String::new(), BTreeMap::<String, String>::new());
                let mut mounts = Vec::new();
                for pair in args.windows(2) {
                    match pair {
                        ["--name", v] if cname.is_empty() => cname = (*v).to_string(),
                        ["-v", v] => {
                            if let [src, dst, mode] = v.split(':').collect::<Vec<_>>().as_slice() {
                                mounts.push(json!({
                                    "Type": if src.starts_with('/') { "bind" } else { "volume" },
                                    "Source": src, "Destination": dst, "RW": *mode == "rw"
                                }));
                            }
                        }
                        ["--label", v] => {
                            let (key, value) = v.split_once('=').unwrap();
                            labels.insert(key.into(), value.into());
                        }
                        _ => {}
                    }
                }
                #[cfg(target_os = "linux")]
                if let Some(binding) = args.windows(2).find_map(|pair| (pair[0] == "--binding").then_some(pair[1])) {
                    (st.worker_exits, st.drained) = (st.fail_worker, false);
                    let mb = args.iter().find_map(|arg| arg.strip_suffix(":/mailbox:rw")).unwrap();
                    if !st.fail_worker {
                        join(Path::new(mb), &labels["podly.node"], binding);
                    }
                }
                let cid = fake_id(&cname);
                if !cname.is_empty() {
                    st.containers.insert(cname, Container { labels, mounts });
                }
                if st.lose_sandbox_reply && args.contains(&"podly.kind=sandbox") {
                    return status(false);
                }
                ok(cid)
            }
            // This worker has no jobs, so it drains at once.
            ["kill", "--signal", "USR1", _] => {
                if !st.ignores_drain {
                    (st.worker_exits, st.drained) = (true, true);
                    let labels = &st.containers.values().next().unwrap().labels;
                    let mb = podly::mailbox::Mailbox::new(&labels["podly.mailbox"]);
                    let node = mb.read_node_status(&labels["podly.node"])?.unwrap();
                    mb.write_node_status(&podly::mailbox::NodeStatus { state: "draining".into(), ..node })?;
                }
                status(true)
            }
            ["stop", "-t", "90", _] => {
                st.worker_exits = true;
                ok(String::new())
            }
            ["rm", .., _] if st.fail_remove => status(false),
            ["rm", "-f", .., name] | ["rm", name] => {
                st.containers.remove(*name);
                ok(String::new())
            }
            _ => ok(String::new()),
        }
    }

    fn status(&self, args: &[&str]) -> Result<i32> {
        let mut state = self.state.lock();
        state.log.push(format!("podman {}", args.join(" ")));
        Ok(state.exit_code)
    }

    fn available(&self) -> bool {
        true
    }
}

#[derive(Default)]
struct FakeHostEnv {
    home: PathBuf,
    macos: bool,
    selinux: SelinuxMode,
    linger: Option<bool>,
    gpus: Vec<GpuInfo>,
    env: BTreeMap<String, String>,
}

impl HostEnv for FakeHostEnv {
    // Never read the developer's terminal while the test harness captures the prompt.
    fn confirm(&self, _question: &str) -> bool {
        false
    }

    fn hostname(&self) -> String {
        "node01".into()
    }
    fn selinux_mode(&self) -> SelinuxMode {
        self.selinux
    }
    fn linger_enabled(&self, _user: &str) -> Option<bool> {
        self.linger
    }
    fn host_gpus(&self) -> Vec<GpuInfo> {
        self.gpus.clone()
    }
    fn env_var(&self, key: &str) -> Option<String> {
        self.env.get(key).cloned()
    }
    fn home_dir(&self) -> Result<PathBuf> {
        Ok(self.home.clone())
    }
    fn os_name(&self) -> &'static str {
        if self.macos { "macos" } else { "linux" }
    }
}

struct TestCtx {
    tmp: tempfile::TempDir,
    env: FakeHostEnv,
    paths: AppPaths,
    runner: Arc<FakePodman>,
}

#[cfg(target_os = "linux")]
const REGISTER: [&str; 8] = ["worker", "start", "--offline", "--skip-doctor", "--mailbox", "mb", "--scratch", "sc"];

#[cfg(target_os = "linux")]
fn database_revision(mailbox: &Path) -> u64 {
    podly_db::Database::open(mailbox.join("schedule-v1")).unwrap().snapshot().unwrap().version().revision()
}

#[track_caller]
fn assert_error(result: Result<i32>, message: &str) {
    let err = result.unwrap_err();
    assert!(err.to_string().contains(message), "expected {message:?} in {err:#}");
}

impl TestCtx {
    #[cfg(target_os = "linux")]
    fn register(&self, name: &str, mailbox: &str, scratch: &str) -> Result<i32> {
        let mut args = vec!["worker", "start", "--offline", "--skip-doctor", "--cpus", "1", "--ram-gb", "1"];
        args.extend(["--name", name, "--mailbox", mailbox, "--scratch", scratch]);
        self.run(&args)
    }

    #[cfg(target_os = "linux")]
    fn save_registration(&self, scratch: &Path, extra: &[&str]) -> Result<i32> {
        let mailbox = self.dir("mailbox");
        let mut args = vec!["worker", "start", "--skip-doctor", "--save"];
        args.extend(["--mailbox", mailbox.to_str().unwrap(), "--scratch", scratch.to_str().unwrap()]);
        args.extend_from_slice(extra);
        self.run(&args)
    }

    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut env = FakeHostEnv { home: root.join("home"), linger: Some(true), ..Default::default() };
        env.env.insert("PODLY_CONFIG_DIR".into(), root.join("cfg").to_string_lossy().into());
        env.env.insert("PODLY_STATE_DIR".into(), root.join("state").to_string_lossy().into());
        let paths = AppPaths::resolve(&env).unwrap();
        paths.setup().unwrap();
        Self { tmp, env, paths, runner: Arc::new(FakePodman::default()) }
    }

    #[cfg(target_os = "linux")]
    fn with_mailbox() -> Self {
        let ctx = Self::new();
        ctx.dir("mb");
        ctx
    }

    #[cfg(target_os = "linux")]
    fn app(&self) -> podly::cli::App<'_> {
        podly::cli::App { runner: self.runner.as_ref(), env: &self.env, paths: &self.paths, cwd: self.tmp.path() }
    }

    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn project(&self, name: &str) -> PathBuf {
        let root = self.dir(name);
        fs::create_dir(root.join(".podly")).unwrap();
        root
    }

    fn run(&self, args: &[&str]) -> Result<i32> {
        self.cli(self.tmp.path(), args)
    }

    // Fixtures write their own project settings, so approve them up front.
    fn cli(&self, cwd: &Path, options: &[&str]) -> Result<i32> {
        trust::check(&self.paths, &self.env, &mut WorkspaceLocation::locate(cwd), true)?;
        self.untrusted(cwd, options)
    }

    fn untrusted(&self, cwd: &Path, options: &[&str]) -> Result<i32> {
        let cli = Cli::try_parse_from(std::iter::once("podly").chain(options.iter().copied())).unwrap();
        dispatch(cli, self.runner.clone(), &self.env, cwd)
    }
}

#[test]
fn security_rules_enforce_env_podman_options_and_proxy_isolation() {
    let ctx = TestCtx::new();
    let proj = ctx.project("proj");

    // Bare KEY without = must be rejected in project env.txt
    let bad_env = proj.join(".podly/env.txt");
    fs::write(&bad_env, "ANTHROPIC_API_KEY\n").unwrap();
    assert!(validate_project_env_file(&bad_env).is_err());
    fs::write(&bad_env, "FOO=bar\n").unwrap();
    assert!(validate_project_env_file(&bad_env).is_ok());

    // --device= is allowed; arbitrary flags are rejected
    assert!(validate_podman_option("--device=nvidia.com/gpu=all", None).is_ok());
    assert!(validate_podman_option("--privileged", None).is_err());

    // Project podman-options.txt and worker_config.toml must be ignored; cluster_config.toml rejects host keys
    fs::write(proj.join(".podly/podman-options.txt"), "--cap-add=SETUID\n").unwrap();
    fs::write(proj.join(".podly/worker_config.toml"), "mailbox = \"/etc\"\n").unwrap();
    fs::write(proj.join(".podly/cluster_config.toml"), "mailbox = \"/etc\"\n").unwrap();

    assert!(resolve_submit_defaults(&proj).is_err());
    fs::remove_file(proj.join(".podly/cluster_config.toml")).unwrap();

    let loc = WorkspaceLocation::locate(&proj);
    let settings = resolve_settings(&ctx.paths, &loc, false, &[], &["--device=nvidia.com/gpu=all".into()]).unwrap();
    assert!(settings.notices.iter().any(|n| n.contains("podman-options.txt")));
    assert!(settings.notices.iter().any(|n| n.contains("worker_config.toml")));
    assert!(!settings.all_opts.iter().any(|o| o.contains("SETUID")));

    // Proxy must NEVER receive --device, --cap-add, or --volume
    let mut args = vec!["run", "--cap-add=SETUID", "-v", "/tmp:/example:ro"];
    args.extend(["--device=nvidia.com/gpu=all", "--security-opt=label=disable", "--", "true"]);
    ctx.cli(&proj, &args).unwrap();

    let logs = ctx.runner.logs();
    let proxy_run =
        logs.iter().find(|l| l.starts_with("podman run") && !l.contains("podly.kind=")).expect("proxy run command");
    assert!(proxy_run.contains("--security-opt=label=disable"));
    assert!(!proxy_run.contains("--device="));
    assert!(!proxy_run.contains("--cap-add="));
    assert!(!proxy_run.contains("--volume="));

    let agent_run = logs
        .iter()
        .find(|l| l.starts_with("podman run") && l.contains("podly.kind=sandbox"))
        .expect("agent run command");
    assert!(agent_run.contains("--device=nvidia.com/gpu=all"));
    assert!(agent_run.contains("--cap-add=SETUID"));
    assert!(agent_run.contains("--volume=/tmp:/example:ro"));
}

#[test]
fn project_settings_need_approval_on_this_host() {
    let ctx = TestCtx::new();
    let proj = ctx.dir("proj");
    let run = ["run", "--offline", "--", "true"];
    ctx.untrusted(&proj, &run).unwrap();
    ctx.untrusted(&proj, &["stop"]).unwrap();
    let before = ctx.runner.logs().len();

    // A sandboxed agent plants settings, both at the root and further down.
    let nested = proj.join("sub");
    for dir in [&proj, &nested] {
        fs::create_dir_all(dir.join(".podly/tools")).unwrap();
        fs::write(dir.join(".podly/Containerfile"), "FROM test").unwrap();
        for args in [&run[..], &["tmp", "--offline"], &["build"], &["images", "export", "x.tar"]] {
            assert_error(ctx.untrusted(dir, args), "repeat with --trust");
        }
    }
    #[cfg(target_os = "linux")]
    assert_error(ctx.untrusted(&proj, &REGISTER), "repeat with --trust");
    let started = |from: usize| {
        ctx.runner.logs()[from..].iter().any(|l| l.starts_with("podman run ") || l.starts_with("podman build "))
    };
    assert!(!started(before));

    // Approval covers exact contents, including files the recipe can copy.
    ctx.untrusted(&proj, &["build", "--trust"]).unwrap();
    ctx.untrusted(&proj, &["build"]).unwrap();
    for (name, body) in [("tools/setup.sh", "new"), ("tools/setup.sh", "changed"), ("Containerfile", "FROM other")] {
        fs::write(proj.join(".podly").join(name), body).unwrap();
        assert_error(ctx.untrusted(&proj, &["build"]), "repeat with --trust");
        ctx.untrusted(&proj, &["build", "--trust"]).unwrap();
    }
    std::os::unix::fs::symlink("/etc/passwd", proj.join(".podly/tools/link")).unwrap();
    assert!(ctx.untrusted(&proj, &["build"]).is_err());
    assert!(ctx.untrusted(&nested, &["build"]).is_err(), "approval leaked to a nested project");
}

#[test]
fn settings_written_by_podly_need_no_extra_approval() {
    let ctx = TestCtx::new();
    let proj = ctx.dir("proj");
    ctx.untrusted(&proj, &["init"]).unwrap();
    // Before and after the sandbox starts.
    ctx.untrusted(&proj, &["allow", "saved.example", "--save"]).unwrap();
    ctx.untrusted(&proj, &["run", "--", "true"]).unwrap();
    ctx.untrusted(&proj, &["allow", "later.example", "--save"]).unwrap();
    ctx.untrusted(&proj, &["run", "--", "true"]).unwrap();
    // Only the saved host is approved, not what an agent adds to the file.
    let file = proj.join(".podly/allowlist.txt");
    fs::write(&file, fs::read_to_string(&file).unwrap() + ".evil.example\n").unwrap();
    assert_error(ctx.untrusted(&proj, &["run", "--", "true"]), "repeat with --trust");
    // Init must not approve files that were already there.
    let planted = ctx.dir("planted");
    fs::create_dir(planted.join(".podly")).unwrap();
    fs::write(planted.join(".podly/allowlist.txt"), ".evil.example").unwrap();
    ctx.untrusted(&planted, &["init"]).unwrap();
    assert_error(ctx.untrusted(&planted, &["run"]), "repeat with --trust");
}

#[test]
fn approved_settings_stay_in_use_when_the_project_changes() {
    let ctx = TestCtx::new();
    let proj = ctx.project("proj");
    let file = proj.join(".podly/env.txt");
    fs::write(&file, "MODE=approved\n").unwrap();
    fs::write(proj.join(".podly/allowlist.txt"), "good.example\n").unwrap();
    let mut loc = WorkspaceLocation::locate(&proj);
    assert!(trust::check(&ctx.paths, &ctx.env, &mut loc, false).is_err());
    trust::check(&ctx.paths, &ctx.env, &mut loc, true).unwrap();
    // An agent swaps the files right after the check.
    fs::write(&file, "MODE=agent\n").unwrap();
    fs::write(proj.join(".podly/allowlist.txt"), ".evil.example\n").unwrap();
    let settings = resolve_settings(&ctx.paths, &loc, false, &[], &[]).unwrap();
    assert_eq!(fs::read_to_string(settings.env_file).unwrap(), "MODE=approved\n");
    assert_eq!(settings.policy, ["good.example"]);
    // One folder per project, and nothing else is left behind.
    assert!(trust::check(&ctx.paths, &ctx.env, &mut loc, false).is_err());
    trust::check(&ctx.paths, &ctx.env, &mut loc, true).unwrap();
    assert_eq!(fs::read_dir(ctx.paths.state_dir.join("approved")).unwrap().count(), 1);
}

#[test]
fn saving_a_host_follows_a_link_only_for_the_global_list() {
    let ctx = TestCtx::new();
    let dotfiles = ctx.dir("dotfiles").join("hosts");
    let save = ["allow", "new.example", "--save"];
    let global = ctx.paths.config_dir.join("allowlist.txt");
    fs::write(&dotfiles, "old.example\n").unwrap();
    let _ = fs::remove_file(&global);
    std::os::unix::fs::symlink(&dotfiles, &global).unwrap();
    ctx.cli(&ctx.dir("plain"), &save).unwrap();
    assert_eq!(fs::read_to_string(&dotfiles).unwrap(), "old.example\nnew.example\n");
    assert!(global.is_symlink());
}

#[test]
fn info_creates_no_files() {
    let ctx = TestCtx::new();
    let home = ctx.dir("fresh");
    let env = FakeHostEnv { home: home.clone(), linger: Some(true), ..FakeHostEnv::default() };
    let cli = Cli::try_parse_from(["podly", "info"]).unwrap();
    dispatch(cli, ctx.runner.clone(), &env, &ctx.dir("proj")).unwrap();
    assert_eq!(fs::read_dir(home).unwrap().count(), 0);
}

#[test]
fn entries_covered_by_a_wildcard_never_reach_the_proxy() {
    let ctx = TestCtx::new();
    let proj = ctx.project("proj");
    let file = proj.join(".podly/allowlist.txt");
    let text = "Docs.Example.com\n.example.com # all\nnotexample.com\n.sub.example.com\nexample.com:8080\n";
    fs::write(&file, text).unwrap();
    ctx.cli(&proj, &["allow", "example.com", "new.org", "--save"]).unwrap();
    ctx.cli(&proj, &["run", "--", "true"]).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), format!("{text}new.org\n"));
    let session = ctx.paths.state_dir.join("sessions").join(WorkspaceLocation::locate(&proj).name).join("squid");
    let policy = fs::read_to_string(session.join("allowlist.txt")).unwrap();
    assert_eq!(policy, ".example.com\nnew.org\nnotexample.com\n.invalid\n");
    assert!(fs::read_to_string(session.join("hostports.conf")).unwrap().contains("example.com"));
}

#[test]
fn no_sandbox_can_change_our_own_settings() {
    let ctx = TestCtx::new();
    let root = ctx.tmp.path().to_owned();
    let home = root.join("home");
    fs::create_dir_all(home.join(".local/state")).unwrap();
    let mut env = FakeHostEnv { home: home.clone(), linger: Some(true), ..FakeHostEnv::default() };
    env.env.insert("PODLY_CONFIG_DIR".into(), home.join(".config/podly").to_string_lossy().into());
    env.env.insert("PODLY_STATE_DIR".into(), home.join(".local/state/podly").to_string_lossy().into());
    let start = |cwd: &Path| {
        let cli = Cli::try_parse_from(["podly", "tmp", "--offline"]).unwrap();
        dispatch(cli, ctx.runner.clone(), &env, cwd)?;
        anyhow::Ok(ctx.runner.logs().into_iter().rfind(|l| l.starts_with("podman run ")).unwrap())
    };
    start(&ctx.dir("other")).unwrap();
    assert!(start(&home.join(".config")).unwrap().contains("/.config/podly:ro"));
    let line = start(&home.join(".local")).unwrap();
    // Otherwise the agent could rename `state` and create its own.
    assert!(line.contains("/.local/state:rw") && line.contains("/.local/state/podly:ro"), "{line}");
    let line = start(&home).unwrap();
    assert!(line.contains("/.config/podly:ro") && line.contains("/.local/state/podly:ro"), "{line}");
    for own in [".config/podly", ".config/podly/dotfiles", ".local/state/podly/agents"] {
        assert!(start(&home.join(own)).unwrap_err().to_string().contains("own files"));
    }
}

#[test]
fn file_names_cannot_hide_lines_of_the_approval_prompt() {
    let ctx = TestCtx::new();
    let proj = ctx.project("proj");
    fs::write(proj.join(".podly/zz\u{1b}[4A\u{1b}[J\nx"), "").unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_podly"));
    cmd.env("HOME", ctx.tmp.path()).env("PATH", bin_with_podman(&ctx)).current_dir(&proj);
    let out = cmd.args(["tmp", "--offline"]).stdin(std::process::Stdio::null()).output().unwrap();
    let text = String::from_utf8(out.stderr).unwrap();
    assert!(text.contains("  zz") && text.contains("x (new)") && !text.contains('\u{1b}'), "{text:?}");
}

fn bin_with_podman(ctx: &TestCtx) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = ctx.dir("bin");
    fs::write(bin.join("podman"), "#!/bin/sh\necho 5.0.0\n").unwrap();
    fs::set_permissions(bin.join("podman"), fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[test]
fn repeated_run_uses_the_same_persistent_sandbox() {
    let ctx = TestCtx::new();
    let project = ctx.dir("project");
    ctx.cli(&project, &["run", "--offline", "--", "echo", "first"]).unwrap();
    fs::write(&ctx.paths.worker_config_path, "scratch = ''").unwrap();
    ctx.cli(&project, &["run", "--", "echo", "second"]).unwrap();
    ctx.cli(&project, &["run", "--", "echo", "third"]).unwrap();
    let logs = ctx.runner.logs();
    let starts: Vec<_> = logs.iter().filter(|s| s.starts_with("podman run ")).collect();
    assert_eq!(starts.len(), 1);
    assert!(starts[0].contains("sleep infinity"));
    // `podly init` can follow later.
    fs::create_dir(project.join(".podly")).unwrap();
    ctx.cli(&project, &["run"]).unwrap();
    fs::rename(&project, ctx.tmp.path().join("old")).unwrap();
    fs::create_dir(&project).unwrap();
    assert_error(ctx.cli(&project, &["run"]), "was replaced");
    ctx.cli(&project, &["stop"]).unwrap();
    for arg in ["first", "second", "third"] {
        assert!(logs.iter().any(|s| s.starts_with("podman exec ") && s.ends_with(&format!("echo {arg}"))), "{logs:?}");
    }
}

#[test]
fn tmp_leaves_default_command_and_literal_arguments_to_the_image() {
    let ctx = TestCtx::new();
    let project = ctx.dir("project");
    ctx.cli(&project, &["tmp", "--offline"]).unwrap();
    ctx.cli(&project, &["tmp", "--offline", "--", "printf", "%s", "literal $HOME"]).unwrap();
    let logs = ctx.runner.logs();
    assert!(logs.iter().any(|s| s.ends_with(" -i localhost/podly-base")));
    assert!(logs.iter().any(|s| s.ends_with(" -i localhost/podly-base printf %s literal $HOME")));
}

// Each of these was once possible to delete without any other fast test failing.
#[test]
fn every_container_starts_with_all_restrictions() {
    let restricted = |line: &str, user: &str| {
        for flag in [
            &format!("--userns keep-id:uid={user},gid={user}"),
            &format!("--user {user}:{user}"),
            "--cap-drop all",
            "--security-opt no-new-privileges",
            "--http-proxy=false",
        ] {
            assert!(line.contains(flag), "missing {flag} in {line}");
        }
    };
    for command in ["run", "tmp"] {
        for offline in [true, false] {
            let ctx = TestCtx::new();
            let args = if offline { vec![command, "--offline"] } else { vec![command] };
            ctx.cli(&ctx.dir("project"), &args).unwrap();
            let logs = ctx.runner.logs();
            let starts: Vec<_> = logs.iter().filter(|l| l.starts_with("podman run ")).collect();
            let (agent, proxies) = starts.split_last().unwrap();
            restricted(agent, "1000");
            assert_eq!(agent.contains("--network none"), offline, "{agent}");
            assert_eq!(proxies.len(), usize::from(!offline));
            if !offline {
                restricted(proxies[0], "13");
                // Its only way out is the proxy, also for looking up names.
                assert!(agent.contains("_net --dns none") && agent.contains("HTTPS_PROXY=http://"), "{agent}");
                assert_eq!(agent.matches("--network").count(), 1, "{agent}");
                let network = logs.iter().find(|l| l.starts_with("podman network create")).unwrap();
                assert!(network.contains(" --internal --disable-dns "), "{network}");
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let ctx = TestCtx::with_mailbox();
        ctx.run(&REGISTER).unwrap();
        let logs = ctx.runner.logs();
        let worker = logs.iter().find(|l| l.starts_with("podman run ") && l.contains("podly.kind=worker")).unwrap();
        restricted(worker, "1000");
        assert!(worker.contains("--network none"), "{worker}");
    }
}

#[test]
fn commands_in_a_sandbox_keep_their_exit_code() {
    let ctx = TestCtx::new();
    let project = ctx.dir("project");
    ctx.runner.state.lock().exit_code = 42;
    for args in [&["tmp", "--offline", "--", "false"][..], &["run", "--offline", "--", "false"]] {
        assert_eq!(ctx.cli(&project, args).unwrap(), 42);
    }
    let name = WorkspaceLocation::locate(&project).name;
    assert_eq!(ctx.run(&["attach", &format!("podly-{name}"), "--", "false"]).unwrap(), 42);
}

#[test]
fn the_project_is_one_writable_mount_and_nothing_is_added_to_it() {
    let ctx = TestCtx::new();
    let project = ctx.project("project");
    fs::create_dir(project.join(".git")).unwrap();
    let files = || walkdir::WalkDir::new(&project).into_iter().map(|e| e.unwrap().into_path()).collect::<Vec<_>>();
    let before = files();
    ctx.cli(&project, &["tmp", "--offline"]).unwrap();
    let line = ctx.runner.logs().into_iter().rfind(|l| l.starts_with("podman run ")).unwrap();
    assert!(line.contains("/project:rw") && line.contains("--http-proxy=false"), "{line}");
    assert!(!line.contains("/project/."), "{line}");
    assert_eq!(files(), before);
    // Podly's own settings must be a real folder.
    let linked = ctx.dir("linked");
    std::os::unix::fs::symlink(project.join(".podly"), linked.join(".podly")).unwrap();
    assert_error(ctx.untrusted(&linked, &["tmp", "--offline"]), "must be a real directory");
}

#[test]
fn failed_proxy_start_cleans_up_partial_session() {
    let ctx = TestCtx::new();
    let proj = ctx.dir("demo");
    ctx.runner.state.lock().fail_proxy = true;
    assert_error(ctx.cli(&proj, &["run"]), "failed to start proxy");
    let logs = ctx.runner.logs();
    let last_proxy = logs.iter().rposition(|l| l.starts_with("podman run ")).unwrap();
    let network = format!("podly-{}_net", WorkspaceLocation::locate(&proj).name);
    let removal = format!("podman network rm {}", fake_id(&network));
    assert!(logs.iter().skip(last_proxy + 1).any(|l| l == &removal));
    assert!(ctx.runner.state.lock().networks.is_empty());
    assert!(!ctx.paths.state_dir.join("sessions").join(WorkspaceLocation::locate(&proj).name).exists());
}

#[test]
fn the_start_names_the_project_and_a_repository_around_it() {
    let ctx = TestCtx::new();
    let repository = ctx.dir("repo");
    fs::create_dir(repository.join(".git")).unwrap();
    let part = repository.join("part");
    fs::create_dir(&part).unwrap();
    let start = |dir: &Path| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_podly"));
        cmd.env("HOME", ctx.tmp.path())
            .env("PODLY_CONFIG_DIR", &ctx.paths.config_dir)
            .env("PATH", bin_with_podman(&ctx))
            .current_dir(dir);
        let out = cmd.args(["tmp", "--offline", "--trust"]).stdin(std::process::Stdio::null()).output().unwrap();
        String::from_utf8(out.stderr).unwrap()
    };
    let real = |dir: &Path| fs::canonicalize(dir).unwrap().display().to_string();
    let text = start(&repository);
    assert!(text.contains(&format!("project folder: {}\n", real(&repository))), "{text}");
    assert!(text.contains(&format!("podly: settings: {}\n", ctx.paths.config_dir.display())), "{text}");
    assert!(!text.contains("Git metadata"), "{text}");
    assert!(start(&part).contains("Git metadata is outside the sandbox"));
    let loc = WorkspaceLocation::locate(&part);
    assert_eq!(loc.ws, fs::canonicalize(&part).unwrap());
    // A .podly/ further up makes that folder the project.
    fs::create_dir(repository.join(".podly")).unwrap();
    let text = start(&part);
    let folder = real(&repository);
    assert!(text.contains(&format!("project folder: {folder}\npodly: settings: {folder}/.podly\n")), "{text}");
}

#[test]
fn an_emptied_allowlist_allows_nothing() {
    let ctx = TestCtx::new();
    let global = ctx.paths.config_dir.join("allowlist.txt");
    let policy =
        |dir: &Path| resolve_settings(&ctx.paths, &WorkspaceLocation::locate(dir), false, &[], &[]).unwrap().policy;
    let plain = ctx.dir("plain");
    assert!(policy(&plain).contains(&"api.anthropic.com".to_owned()));
    fs::write(&global, "# nothing\n").unwrap();
    assert!(policy(&plain).is_empty());
    // A project's list replaces the global one.
    fs::write(&global, "global.example\n").unwrap();
    let project = ctx.project("project");
    fs::write(project.join(".podly/allowlist.txt"), "local.example\n").unwrap();
    assert_eq!((policy(&plain), policy(&project)), (vec!["global.example".into()], vec!["local.example".into()]));
}

#[test]
fn workspace_discovery_and_live_allowlist_reload() {
    let ctx = TestCtx::new();
    let proj = ctx.project("my project");
    let sub = proj.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(proj.join(".podly/allowlist.txt"), "local.example\n").unwrap();

    // Subdirectory inherits parent .podly and sets relative workdir
    let sub_loc = WorkspaceLocation::locate(&sub);
    assert_eq!(sub_loc.sub, "sub");
    assert!(sub_loc.workdir.ends_with("/sub"));
    assert_eq!(sub_loc.local_dir, Some(fs::canonicalize(proj.join(".podly")).unwrap()));

    // Nested .podly wins over parent; .git boundary stops upward search
    let nested = sub.join("nested");
    fs::create_dir_all(nested.join(".podly")).unwrap();
    assert_eq!(WorkspaceLocation::locate(&nested).local_dir, Some(fs::canonicalize(nested.join(".podly")).unwrap()));
    let inner_repo = sub.join("repo");
    fs::create_dir_all(inner_repo.join(".git")).unwrap();
    assert!(WorkspaceLocation::locate(&inner_repo).local_dir.is_none());
    // Worktrees and transcripts name this path, so `podly init` must not change it.
    let before = WorkspaceLocation::locate(&inner_repo).cws;
    fs::create_dir(inner_repo.join(".podly")).unwrap();
    assert_eq!(WorkspaceLocation::locate(&inner_repo).cws, before);

    // `allow` changes the running sandbox and nothing else; project edits reload
    assert_error(ctx.cli(&sub, &["allow", "first.example"]), "no sandbox runs for this folder");
    ctx.cli(&sub, &["run", "--", "true"]).unwrap();
    let before = ctx.runner.logs().len();
    ctx.cli(&sub, &["allow", "first.example"]).unwrap();
    ctx.cli(&sub, &["allow", "second.example"]).unwrap();
    assert!(!ctx.runner.logs()[before..].iter().any(|l| l.starts_with("podman exec ")));

    // Project allowlist.txt stays untouched; editing it reloads proxy on next entry
    assert_eq!(fs::read_to_string(proj.join(".podly/allowlist.txt")).unwrap(), "local.example\n");
    fs::write(proj.join(".podly/allowlist.txt"), "edited.example\n").unwrap();
    ctx.cli(&sub, &["run", "--", "true"]).unwrap();
    let policy_path = ctx.paths.state_dir.join("sessions").join(&sub_loc.name).join("squid/allowlist.txt");
    let policy = fs::read_to_string(&policy_path).unwrap();
    for host in ["first.example", "second.example", "edited.example"] {
        assert!(policy.contains(host), "missing {host} in {policy}");
    }
    assert!(!policy.contains("local.example"));
    assert!(ctx.runner.logs()[before..].iter().any(|s| s.contains("_net:ip=10.89.0.2")));

    // Stopping clears temporary hosts; offline sandbox refuses adding hosts
    stop_sandbox(ctx.runner.as_ref(), &ctx.paths, &sub, None).unwrap();
    ctx.cli(&sub, &["run", "--offline", "--", "true"]).unwrap();
    assert_error(ctx.cli(&sub, &["allow", "example.org"]), "started offline");
    assert!(Cli::try_parse_from(["podly", "run", "--allow", "example.org"]).is_err());
}

#[test]
fn mailbox_priority_is_cli_then_env_then_global() {
    let mut ctx = TestCtx::new();
    let root = ctx.tmp.path();
    NodeConfig { mailbox: Some(root.join("global-mb")), ..Default::default() }
        .save(&ctx.paths.worker_config_path)
        .unwrap();
    assert_eq!(resolve_mailbox_dir(None, &ctx.env).unwrap(), root.join("global-mb"));
    ctx.env.env.insert("PODLY_MAILBOX".into(), root.join("env-mb").to_string_lossy().into());
    assert_eq!(resolve_mailbox_dir(None, &ctx.env).unwrap(), root.join("env-mb"));
    assert_eq!(resolve_mailbox_dir(Some(&root.join("cli-mb")), &ctx.env).unwrap(), root.join("cli-mb"));
}

#[cfg(target_os = "linux")]
#[test]
fn failed_config_save_leaves_the_registered_worker_running() {
    let ctx = TestCtx::new();
    // Creating scratch after loading the config makes the save target a directory.
    assert_error(
        ctx.save_registration(&ctx.paths.worker_config_path, &["--name", "node01"]),
        "worker `node01` is running",
    );
    assert!(ctx.runner.running("podly-worker.node01"));
}

#[test]
fn cluster_sandboxes_need_linux() {
    let mut ctx = TestCtx::new();
    ctx.env.macos = true;
    let proj = ctx.dir("proj");
    assert_error(ctx.cli(&proj, &["tmp", "--offline", "--cluster"]), "needs a Linux host");
    ctx.cli(&proj, &["tmp", "--offline"]).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn worker_and_interactive_sandbox_coexist_without_volume_collision() {
    let mut ctx = TestCtx::new();
    let proj = ctx.project("my-project");
    let [mb, sd, sc] = ["mailbox", "shared-data", "scratch"].map(|name| ctx.dir(name));
    fs::write(proj.join(".podly/volumes.txt"), "containers:/home/dev/.local/share/containers\n").unwrap();

    ctx.env.env.insert("TERM".into(), "xterm-ghostty".into());
    fs::write(ctx.paths.config_dir.join("env.txt"), "SECRET=keep-out").unwrap();
    fs::write(ctx.paths.config_dir.join("dotfiles/key"), "private").unwrap();
    let mut args = vec!["worker", "start", "--name", "head01", "--mailbox", mb.to_str().unwrap()];
    args.extend(["--shared-data", sd.to_str().unwrap(), "--scratch", sc.to_str().unwrap()]);
    args.extend(["--cpus", "1", "--ram-gb", "1", "--skip-doctor", "--save", "--trust"]);
    args.extend(["--project", proj.to_str().unwrap()]);
    ctx.run(&args).unwrap();
    assert_eq!(NodeConfig::load(&ctx.paths.worker_config_path).unwrap().project, Some(proj.clone()));
    ctx.cli(&proj, &["run", "--cluster", "--", "true"]).unwrap();

    let logs = ctx.runner.logs();
    assert!(!logs.iter().any(|l| l.contains("{{.Host.CPUs}}")));
    let sandbox_run = logs.iter().find(|l| l.contains("podly.kind=sandbox")).unwrap();
    let worker_run = logs.iter().find(|l| l.starts_with("podman run ") && l.contains("podly.kind=worker")).unwrap();
    assert!(sandbox_run.contains("podly-my-project-"));
    assert!(worker_run.contains("podly-worker.head01-containers-"));
    assert!(worker_run.contains("--image-volume=ignore"));
    assert!(!worker_run.contains("/home/dev/.dotfiles") && !worker_run.contains("--env-file"));
    assert!(!worker_run.contains("/home/dev/.claude") && !worker_run.contains("/home/dev/.codex"));
    assert!(sandbox_run.contains(":/workspaces/"));
    assert!(!worker_run.contains(":/workspaces/"));
    assert!(sandbox_run.contains(":/mailbox:rw"));
    assert!(worker_run.contains(":/mailbox:rw"));
    assert!(worker_run.contains(":/shared-data:ro"));
    assert!(worker_run.contains(":/podly-scratch:rw"));
    assert!(worker_run.contains(":/usr/local/bin/podly:ro"));
    assert!(worker_run.contains("XDG_RUNTIME_DIR=/run/user/1000"));

    let name = format!("podly-{}", WorkspaceLocation::locate(&proj).name);
    ctx.run(&["attach", &name, "--", "tmux", "attach"]).unwrap();
    ctx.run(&["worker", "shell"]).unwrap();
    assert!(ctx.run(&["attach", "podly-worker.head01"]).is_err());
    assert!(ctx.run(&["attach", "missing"]).is_err());
    let logs = ctx.runner.logs();
    assert!(
        logs.iter().any(|l| l.ends_with(&format!("TERM=xterm-256color -e COLORTERM {} tmux attach", fake_id(&name))))
    );
    assert!(
        logs.iter()
            .any(|l| l.ends_with(&format!("TERM=xterm-256color -e COLORTERM {} zsh", fake_id("podly-worker.head01"))))
    );

    let err = stop_sandbox(ctx.runner.as_ref(), &ctx.paths, &proj, Some("podly-worker.head01")).unwrap_err();
    assert!(err.to_string().contains("podly worker stop"));

    let saved = NodeConfig::load(&ctx.paths.worker_config_path).unwrap();
    assert_eq!(saved.name.as_deref(), Some("head01"));
    assert_eq!(saved.cpus, Some(1));
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_catches_linger_selinux_missing_scratch_and_missing_gpus() {
    let mut ctx = TestCtx::new();
    let [mb, sd, sc] = ["mb", "sd", "sc"].map(|name| ctx.dir(name));
    ctx.env.selinux = SelinuxMode::Enforcing;
    ctx.env.linger = Some(false);

    let mut opts = NodeConfig { mailbox: Some(mb), shared_data: Some(sd), ..Default::default() };
    let doctor =
        |ctx: &TestCtx, opts: &NodeConfig, flags: &[String]| run_doctor(ctx.app(), opts, &GpuSelection::Auto, flags);
    let rep = doctor(&ctx, &opts, &[]);
    for issue in ["SELinux", "scratch"] {
        assert!(rep.issues.iter().any(|s| s.contains(issue)));
    }
    // Neither stops a worker. Without GPUs, `auto` just offers none.
    assert!(rep.warnings.iter().any(|s| s.contains("enable-linger")));
    assert!(!rep.issues.iter().any(|s| s.contains("linger") || s.contains("GPUs")));
    assert_eq!(fs::read_dir(opts.mailbox.as_ref().unwrap()).unwrap().count(), 0);

    // Fix all conditions -> all PASS
    ctx.env.linger = Some(true);
    ctx.env.gpus = vec![GpuInfo { index: 0, name: "NVIDIA GPU".into() }];
    opts.scratch = Some(sc);
    let rep_ok = doctor(&ctx, &opts, &["--security-opt=label=disable".into()]);
    assert!(rep_ok.issues.is_empty() && rep_ok.warnings.is_empty());
    let app = ctx.app();
    let report = run_doctor(app, &opts, &GpuSelection::Ids(vec![1]), &[]);
    assert!(report.issues.iter().any(|s| s.contains("GPUs")));
}

#[test]
fn cluster_reentry_depends_on_running_mounts() {
    let ctx = TestCtx::new();
    let proj = ctx.dir("project");
    let cluster = &["run", "--cluster", "--", "true"];
    ctx.cli(&proj, &["run", "--", "true"]).unwrap();
    let config = NodeConfig { mailbox: Some(ctx.tmp.path().to_path_buf()), ..Default::default() };
    config.save(&ctx.paths.worker_config_path).unwrap();
    assert_error(ctx.cli(&proj, cluster), "podly stop");

    ctx.cli(&proj, &["stop"]).unwrap();
    ctx.cli(&proj, cluster).unwrap();
    ctx.cli(&proj, cluster).unwrap();
    assert!(ctx.cli(&proj, &["run", "--cluster", "--offline"]).is_err());
    NodeConfig { mailbox: Some(proj.clone()), ..config }.save(&ctx.paths.worker_config_path).unwrap();
    assert_error(ctx.cli(&proj, cluster), "podly stop");
}

#[test]
fn save_only_requested_hosts_to_the_active_allowlist() {
    let ctx = TestCtx::new();
    let proj = ctx.tmp.path().join("proj");
    let sub = proj.join("src");
    fs::create_dir_all(&sub).unwrap();
    let global = ctx.paths.config_dir.join("allowlist.txt");
    let local = proj.join(".podly/allowlist.txt");
    fs::create_dir(proj.join(".podly")).unwrap();
    let initial = "# team policy\nkeep.example  # keep this";
    fs::write(&local, initial).unwrap();
    let original = fs::read_to_string(&global).unwrap();

    ctx.cli(&sub, &["run", "--", "true"]).unwrap();
    ctx.cli(&sub, &["allow", "temp.example"]).unwrap();
    ctx.cli(&sub, &["allow", "new.example"]).unwrap();
    for _ in 0..2 {
        ctx.cli(&sub, &["allow", "new.example", "keep.example", ".crates.io", "--save"]).unwrap();
    }
    assert_eq!(fs::read_to_string(&local).unwrap(), format!("{initial}\nnew.example\n.crates.io\n"));
    assert_eq!(fs::read_to_string(&global).unwrap(), original);
    fs::write(&local, initial).unwrap();
    ctx.cli(&sub, &["run", "--", "true"]).unwrap();
    let session = ctx.paths.state_dir.join("sessions").join(WorkspaceLocation::locate(&sub).name);
    let policy = fs::read_to_string(session.join("squid/allowlist.txt")).unwrap();
    assert!(policy.contains("temp.example"));
    assert!(!policy.contains("new.example"));

    ctx.cli(&sub, &["stop"]).unwrap();
    fs::remove_file(&local).unwrap();
    ctx.cli(&sub, &["allow", "global.example", "--save"]).unwrap();
    assert_eq!(fs::read_to_string(&global).unwrap(), format!("{original}global.example\n"));
    assert!(!local.exists());
}

#[test]
fn failed_save_leaves_live_access_unchanged() {
    let ctx = TestCtx::new();
    let proj = ctx.project("project");
    let file = proj.join(".podly/allowlist.txt");
    fs::write(&file, "original.example\n").unwrap();
    fs::hard_link(&file, ctx.tmp.path().join("other")).unwrap();
    ctx.cli(&proj, &["run", "--", "true"]).unwrap();
    let before = ctx.runner.logs().len();
    assert_error(ctx.cli(&proj, &["allow", "new.example", "--save"]), "linked");
    assert_eq!(fs::read_to_string(file).unwrap(), "original.example\n");
    assert!(!ctx.runner.logs()[before..].iter().any(|line| line.starts_with("podman rm ")));
    for name in ["podly-", ".", "../bad", "/absolute"] {
        assert!(
            stop_sandbox(ctx.runner.as_ref(), &ctx.paths, &proj, Some(name))
                .unwrap_err()
                .to_string()
                .contains("invalid sandbox name")
        );
    }
}

#[test]
fn image_transfer_checks_the_recipe() {
    let ctx = TestCtx::new();
    let proj = ctx.project("research");
    fs::write(proj.join(".podly/Containerfile"), "FROM test").unwrap();
    fs::write(proj.join(".podly/name"), "gpu-tools\n").unwrap();
    ctx.cli(&proj, &["images", "export", "images.tar"]).unwrap();
    let saved =
        "podman save -m -o images.tar localhost/podly-base localhost/podly-proxy localhost/podly-local-gpu-tools";
    assert!(ctx.runner.logs().iter().any(|l| l == saved));

    assert_error(ctx.run(&["images", "import", "unrelated.tar"]), "no localhost/podly-base in the archive");
    assert_error(ctx.run(&["images", "import", "partial.tar"]), "no localhost/podly-proxy in the archive");
    let import = ["images", "import", "images.tar"];
    ctx.cli(&proj, &import).unwrap();
    fs::write(proj.join(".podly/Containerfile"), "FROM changed").unwrap();
    assert_error(ctx.cli(&proj, &import), "different Containerfile");
    fs::write(proj.join(".podly/name"), "gpu").unwrap();
    assert_error(ctx.cli(&proj, &import), "no localhost/podly-local-gpu in the archive");
    fs::write(proj.join(".podly/name"), "renamed").unwrap();
    assert_error(ctx.cli(&proj, &import), "no localhost/podly-local-renamed in the archive");
}

#[cfg(target_os = "linux")]
#[test]
fn session_lock_survives_contention_and_refuses_directories() {
    use podly::sandbox::{SessionLock, SessionNames};
    let ctx = TestCtx::new();
    let names = SessionNames::new(&ctx.paths.state_dir, "worker.node01");
    let old = ctx.paths.state_dir.join("sessions/worker.node01.lock");
    fs::create_dir_all(&old).unwrap();
    let stop = ["worker", "stop"];
    assert!(ctx.run(&stop).is_err());
    assert!(old.is_dir());
    fs::remove_dir(&old).unwrap();
    // A second command waits for its turn.
    let lock = SessionLock::acquire(&names).unwrap();
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| ctx.run(&stop));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!waiting.is_finished());
        drop(lock);
        waiting.join().unwrap().unwrap();
    });
}

#[cfg(target_os = "linux")]
#[test]
fn workers_accept_extra_folders_and_name_missing_ones() {
    let ctx = TestCtx::with_mailbox();
    let cache = ctx.dir("cache").display().to_string();
    let file = ctx.paths.config_dir.join("podman-options.txt");
    let options = |text: &str| {
        fs::write(&file, text).unwrap();
        podly::config::read_podman_options(&file).unwrap()
    };
    let opts = options("--volume=/missing-one:/one\n\n-v /missing-two:/two:ro\n--volume=in-podman:/three\n");
    let report = run_doctor(ctx.app(), &NodeConfig::default(), &GpuSelection::None, &opts);
    for (bind, wrong) in [("/missing-one", true), ("/missing-two", true), ("in-podman", false)] {
        assert_eq!(report.issues.iter().any(|s| s.contains(bind)), wrong, "{bind}");
    }
    // Writable or not is up to the user. The mailbox stays out of reach.
    options(&format!("-v {cache}:/home/dev/cache\n--volume=in-podman:/three\n"));
    ctx.run(&REGISTER).unwrap();
    let run = ctx.runner.logs().into_iter().rfind(|l| l.starts_with("podman run ")).unwrap();
    assert!(run.contains(&format!("--volume={cache}:/home/dev/cache ")), "{run}");
    ctx.run(&["worker", "stop"]).unwrap();
    options(&format!("-v {}:/elsewhere\n", ctx.tmp.path().join("mb").display()));
    assert_error(ctx.run(&REGISTER), "overlapping worker paths");
}

#[cfg(target_os = "linux")]
#[test]
fn a_worker_starts_once_keeps_its_settings_and_stops_after_failures() {
    let ctx = TestCtx::new();
    let root = ctx.tmp.path();
    let mb = ctx.dir("inbox");
    ctx.dir("datasets");
    let mut start = vec!["worker", "start", "--offline", "--skip-doctor", "--save"];
    start.extend(["--mailbox", "inbox", "--scratch", "local scratch", "--shared-data", "datasets"]);
    let revision = || database_revision(&mb);
    let runs = || ctx.runner.logs().iter().filter(|s| s.starts_with("podman run ")).count();
    for _ in 0..2 {
        ctx.cli(root, &start).unwrap();
        assert_eq!((revision(), runs()), (1, 1));
    }
    let saved = NodeConfig::load(&ctx.paths.worker_config_path).unwrap();
    assert_eq!(saved.scratch, Some(root.join("local scratch")));
    assert_eq!(saved.mailbox, Some(root.join("inbox")));
    assert_eq!(saved.shared_data, Some(root.join("datasets")));
    start.extend(["--tag", "changed"]);
    assert_error(ctx.cli(root, &start), "other settings");
    ctx.dir("other");
    assert_error(ctx.cli(root, &["worker", "stop", "--mailbox", "other"]), "different mailbox");
    assert!(ctx.runner.running("podly-worker.node01"));
    assert_eq!((revision(), runs()), (1, 1));

    // The mailbox and Podman can each fail while stopping. Repeating it helps.
    let stop = ["worker", "stop"];
    let writable = |mode| {
        fs::set_permissions(mb.join("schedule-v1"), std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
    };
    writable(0o500);
    assert_error(ctx.cli(root, &stop), "has stopped, but its mailbox");
    assert_eq!(revision(), 1);
    writable(0o700);
    ctx.runner.state.lock().fail_remove = true;
    assert_error(ctx.cli(root, &stop), "podman rm -f podly-worker.node01");
    ctx.runner.state.lock().fail_remove = false;
    for _ in 0..2 {
        ctx.cli(root, &stop).unwrap();
        assert_eq!(revision(), 2);
    }
    assert!(ctx.runner.state.lock().containers.is_empty());
    ctx.cli(root, &start).unwrap();
    assert_eq!((revision(), runs()), (3, 2));
}

#[cfg(target_os = "linux")]
#[test]
fn an_older_worker_keeps_running_but_new_settings_are_refused() {
    let ctx = TestCtx::with_mailbox();
    ctx.run(&REGISTER).unwrap();
    // As if podly had been updated since.
    let updated = |ctx: &TestCtx| {
        let mut state = ctx.runner.state.lock();
        let labels = &mut state.containers.get_mut("podly-worker.node01").unwrap().labels;
        labels.insert("podly.software".into(), "older".into())
    };
    assert_ne!(updated(&ctx).unwrap(), "older");
    let starts = || ctx.runner.logs().iter().filter(|l| l.starts_with("podman run ")).count();
    ctx.run(&REGISTER).unwrap();
    assert_eq!(starts(), 1);
    assert_error(ctx.run(&[REGISTER.as_slice(), &["--ram-gb", "1"]].concat()), "other settings");
    assert_eq!(starts(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn several_workers_share_the_limits_of_their_machine() {
    let ctx = TestCtx::with_mailbox();
    let start = |name: &str, scratch: &str, cpus: u32| {
        let cpus = cpus.to_string();
        let args = ["worker", "start", "--offline", "--skip-doctor", "--mailbox", "mb", "--ram-gb", "1"];
        ctx.run(&[args.as_slice(), &["--name", name, "--scratch", scratch, "--cpus", &cpus]].concat())
    };
    let all = podly::runner::logical_cpus();
    assert_error(start("big", "s1", all + 1), "Lower --cpus or --ram-gb");
    start("first", "s1", all).unwrap();
    assert_error(start("second", "s2", 1), "Lower --cpus or --ram-gb");
    ctx.run(&["worker", "stop", "--name", "first"]).unwrap();
    start("first", "s1", all - 1).unwrap();
    assert_error(start("second", "s1", 1), "overlapping worker paths");
    start("second", "s2", 1).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_worker_that_podman_lost_track_of_is_not_given_up() {
    let ctx = TestCtx::with_mailbox();
    let mb = ctx.tmp.path().join("mb");
    ctx.run(&REGISTER).unwrap();
    let revision = database_revision(&mb);
    let scratch = ctx.runner.state.lock().containers["podly-worker.node01"].labels["podly.scratch"].clone();
    ctx.runner.state.lock().worker_exits = true;
    let lock = fs::File::create(Path::new(&scratch).join(".worker.lock")).unwrap();
    lock.lock().unwrap();
    for command in [&["worker", "stop"][..], &REGISTER] {
        assert_error(ctx.run(command), "although Podman does not show it running. End it with `kill ");
    }
    assert_eq!(database_revision(&mb), revision);
    assert!(ctx.runner.state.lock().containers.contains_key("podly-worker.node01"));
    drop(lock);
    ctx.run(&["worker", "stop"]).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn stopping_a_worker_is_repeatable_but_rejects_unknown_names() {
    let stops: [&[&str]; 3] = [&[], &["--drain"], &["--drain", "--wait"]];
    for first in stops {
        let ctx = TestCtx::with_mailbox();
        // Nothing to do is fine, unless a name shows that something was expected.
        ctx.run(&["worker", "stop"]).unwrap();
        assert_error(ctx.run(&["worker", "stop", "--name", "node01"]), "no worker named `node01` on this machine");
        ctx.run(&REGISTER).unwrap();
        for next in [first].into_iter().chain(stops) {
            ctx.run(&[&["worker", "stop", "--name", "node01"], next].concat()).unwrap();
        }
        assert!(!ctx.runner.running("podly-worker.node01"));
        let drained = ctx.runner.logs().iter().any(|l| l.starts_with("podman kill --signal USR1 "));
        assert_eq!(drained, !first.is_empty());
        if first == ["--drain"] {
            ctx.runner.state.lock().ignores_drain = true;
            ctx.run(&REGISTER).unwrap();
            assert_error(ctx.run(&["worker", "stop", "--drain"]), "has not confirmed it");
        }
        assert_error(ctx.run(&["worker", "stop", "--name", "nod01"]), "Known here: node01");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_saved_worker_starts_with_its_project_from_any_folder() {
    let ctx = TestCtx::with_mailbox();
    let (proj, other) = (ctx.project("proj"), ctx.project("other"));
    fs::write(proj.join(".podly/volumes.txt"), "tools:/opt/tools\n").unwrap();
    let (mb, sc) = (ctx.tmp.path().join("mb"), ctx.dir("sc"));
    let paths = ["--mailbox", mb.to_str().unwrap(), "--scratch", sc.to_str().unwrap()];
    let start = ["worker", "start", "--offline", "--skip-doctor"];
    ctx.cli(&proj, &[&start, paths.as_slice(), &["--save"]].concat()).unwrap();
    for (folder, volume) in [(ctx.dir("elsewhere"), true), (other, false), (proj, true)] {
        ctx.run(&["worker", "stop"]).unwrap();
        ctx.cli(&folder, &start).unwrap();
        let line = ctx.runner.logs().into_iter().rfind(|l| l.starts_with("podman run ")).unwrap();
        assert_eq!(line.contains(":/opt/tools"), volume, "{line}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_plain_stop_finds_the_worker_whatever_its_name() {
    let ctx = TestCtx::new();
    let stop = ["worker", "stop"];
    for name in ["oak", "elm"] {
        ctx.dir(&format!("mb-{name}"));
        ctx.register(name, &format!("mb-{name}"), &format!("sc-{name}")).unwrap();
    }
    assert_error(ctx.run(&stop), "Choose one with --name");
    ctx.run(&["worker", "stop", "--name", "oak"]).unwrap();
    assert!(ctx.runner.running("podly-worker.elm"));
    ctx.run(&stop).unwrap();
    assert!(!ctx.runner.running("podly-worker.elm"));
    ctx.run(&stop).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn an_unmounted_mailbox_is_not_taken_for_a_new_one() {
    let ctx = TestCtx::with_mailbox();
    let (mb, away) = (ctx.tmp.path().join("mb"), ctx.tmp.path().join("away"));
    let unmount = || {
        fs::rename(&mb, &away).unwrap();
        fs::create_dir(&mb).unwrap();
    };
    let mount = || {
        fs::remove_dir(&mb).unwrap();
        fs::rename(&away, &mb).unwrap();
    };
    let stop = ["worker", "stop", "--name", "node01"];
    ctx.run(&REGISTER).unwrap();
    unmount();
    assert_error(ctx.run(&stop), "has stopped, but its mailbox");
    mount();
    ctx.run(&stop).unwrap();
    unmount();
    assert_error(ctx.run(&stop), "cannot confirm");
    assert_error(ctx.run(&REGISTER), "Check that it is mounted");
    mount();
    ctx.run(&REGISTER).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn uncertain_podman_state_never_removes_a_worker() {
    let ctx = TestCtx::with_mailbox();
    ctx.runner.state.lock().fail_inspect = true;
    // Fail after the launch, then before the second attempt does anything.
    for command in [REGISTER.as_slice(), &REGISTER, &["worker", "stop"]] {
        assert_error(ctx.run(command), "cannot inspect");
        assert!(ctx.runner.state.lock().containers.contains_key("podly-worker.node01"));
    }
    assert!(!ctx.runner.logs().iter().any(|s| s.starts_with("podman rm ") || s.starts_with("podman stop ")));
    ctx.runner.state.lock().fail_inspect = false;
    let revision = || database_revision(&ctx.tmp.path().join("mb"));
    ctx.run(&REGISTER).unwrap();
    assert_eq!(revision(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn a_worker_that_died_here_is_replaced() {
    let ctx = TestCtx::with_mailbox();
    let revision = || database_revision(&ctx.tmp.path().join("mb"));
    // Its container exits while starting. The next start begins afresh.
    ctx.runner.state.lock().fail_worker = true;
    assert_error(ctx.run(&REGISTER), "exited while starting");
    assert!(ctx.runner.state.lock().containers.is_empty());
    ctx.runner.state.lock().fail_worker = false;
    ctx.run(&REGISTER).unwrap();
    // It crashes later, then somebody deletes the next one by hand.
    ctx.runner.state.lock().worker_exits = true;
    ctx.run(&REGISTER).unwrap();
    assert_eq!(revision(), 3);
    ctx.runner.state.lock().containers.clear();
    ctx.run(&REGISTER).unwrap();
    assert_eq!(revision(), 5);
    ctx.runner.state.lock().containers.clear();
    for _ in 0..2 {
        ctx.run(&["worker", "stop", "--name", "node01"]).unwrap();
        assert_eq!(revision(), 6);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_worker_elsewhere_is_replaced_only_when_its_machine_is_gone() {
    let ctx = TestCtx::with_mailbox();
    let mb = ctx.tmp.path().join("mb");
    podly::mailbox::Mailbox::new(&mb).ensure_layout().unwrap();
    join(&mb, "node01", "gpu01/0123456789abcdef0123456789abcdef/other-boot/account/instance");
    let stop = ["worker", "stop", "--mailbox", "mb", "--name", "node01"];
    let gone = |extra: &[&str]| ctx.run(&[&stop, ["--gone"].as_slice(), extra].concat());
    assert_error(ctx.run(&REGISTER), "runs on gpu01");
    assert_error(ctx.run(&stop), "podly worker stop --gone --name node01");
    assert_error(gone(&[]), "nothing changed");
    assert_eq!(database_revision(&mb), 1);
    for _ in 0..2 {
        gone(&["--yes"]).unwrap();
        assert_eq!(database_revision(&mb), 2);
    }
    ctx.run(&REGISTER).unwrap();
    assert_error(gone(&["--yes"]), "runs on this machine");
    assert_eq!(database_revision(&mb), 3);
}

#[cfg(target_os = "linux")]
#[test]
fn a_forgotten_worker_process_still_blocks_its_scratch_folder() {
    let ctx = TestCtx::with_mailbox();
    let scratch = ctx.dir("sc");
    let lock = fs::File::create(scratch.join(".worker.lock")).unwrap();
    lock.lock().unwrap();
    assert_error(ctx.run(&REGISTER), &format!("End it with `kill {}`", std::process::id()));
    drop(lock);
    // A program that another test is just starting can hold a copy for a moment.
    let start = std::time::Instant::now();
    while ctx.run(&REGISTER).is_err() {
        assert!(start.elapsed().as_secs() < 5);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn workers_cannot_share_scratch_or_mount_another_mailbox_as_scratch() {
    let ctx = TestCtx::new();
    ctx.dir("oak");
    ctx.dir("elm");
    let invalid_tag = "z".repeat(4097);
    let args = ["worker", "start", "--skip-doctor", "--mailbox", "oak", "--scratch", "sc", "--tag", &invalid_tag];
    assert_error(ctx.run(&args), "invalid registration");
    ctx.register("a", "oak", "sc").unwrap();
    for (mb, scratch) in [("elm", "sc"), ("elm", "oak"), ("sc", "other")] {
        let error = ctx.register("b", mb, scratch).unwrap_err();
        assert!(error.to_string().contains("overlapping worker paths"), "{error:#}");
    }
    ctx.run(&["worker", "stop", "--name", "a"]).unwrap();
    for scratch in ["oak", "oak/attempts/new"] {
        assert!(ctx.register("b", "elm", scratch).is_err());
    }
    assert!(!ctx.tmp.path().join("oak/attempts/new").exists());
    assert!(!ctx.tmp.path().join("sc/schedule-v1").exists());
    assert_eq!(ctx.runner.logs().iter().filter(|l| l.starts_with("podman run ")).count(), 1);
}

#[test]
fn signaled_podman_cannot_confirm_absence() {
    use std::{os::unix::fs::PermissionsExt, process::Command};
    let tmp = tempfile::tempdir().unwrap();
    let podman = tmp.path().join("podman");
    fs::write(
        &podman,
        "#!/bin/sh\ncase \"$1 $2\" in 'container exists') kill -TERM $$;; 'container inspect') exit 125;; esac\n",
    )
    .unwrap();
    fs::set_permissions(&podman, fs::Permissions::from_mode(0o755)).unwrap();
    let project = tmp.path().join("demo");
    fs::create_dir(&project).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_podly"))
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", tmp.path())
            .current_dir(&project)
            .args(args)
            .output()
            .unwrap()
    };
    let description = run(&["info", "--json"]);
    assert!(description.status.success());
    let detail: serde_json::Value = serde_json::from_slice(&description.stdout).unwrap();
    assert_eq!(detail["status"], "unknown (inspection failed)");
    let out = run(&["run", "--offline", "--", "true"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("signal"), "{out:?}");
}

#[test]
fn cluster_mounts_require_the_same_directories_on_offline_reentry() {
    let ctx = TestCtx::new();
    let root = ctx.tmp.path();
    let project = ctx.dir("project");
    let mailbox = ctx.dir("box");
    NodeConfig { mailbox: Some(mailbox.clone()), ..Default::default() }.save(&ctx.paths.worker_config_path).unwrap();
    let launch = ["run", "--offline", "--cluster", "--", "true"];
    ctx.cli(&project, &launch).unwrap();
    ctx.cli(&project, &launch).unwrap();
    fs::rename(&mailbox, root.join("old")).unwrap();
    fs::create_dir(&mailbox).unwrap();
    assert_error(ctx.cli(&project, &launch), "podly stop");
}

#[test]
fn reentry_rejects_retargeted_links_and_writable_shared_data() {
    use std::os::unix::fs::symlink;
    let ctx = TestCtx::new();
    let root = ctx.tmp.path();
    let [project, first, second] = ["project", "first", "second"].map(|name| ctx.dir(name));
    let link = root.join("mailbox");
    symlink(&first, &link).unwrap();
    NodeConfig { mailbox: Some(link.clone()), shared_data: Some(second.clone()), ..Default::default() }
        .save(&ctx.paths.worker_config_path)
        .unwrap();
    let cluster = ["run", "--cluster", "--", "true"];
    for destination in ["/mailbox/tasks", "/shared-data/other", "/mailbox", "/tmp/../mailbox/nodes"] {
        let volume = format!("/tmp:{destination}:ro");
        assert_error(ctx.cli(&project, &["run", "--cluster", "-v", &volume, "--", "true"]), "mount");
    }
    ctx.cli(&project, &cluster).unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&second, &link).unwrap();
    assert_error(ctx.cli(&project, &cluster), "podly stop");
    fs::remove_file(&link).unwrap();
    symlink(&first, &link).unwrap();
    ctx.cli(&project, &cluster).unwrap();
    let name = format!("podly-{}", WorkspaceLocation::locate(&project).name);
    {
        let mut state = ctx.runner.state.lock();
        let entries = &mut state.containers.get_mut(&name).unwrap().mounts;
        let mut child = entries.iter().find(|m| m["Destination"] == "/mailbox").unwrap().clone();
        child["Destination"] = "/mailbox/tasks".into();
        entries.push(child);
    }
    assert_error(ctx.cli(&project, &cluster), "/mailbox/tasks");
    {
        let mut state = ctx.runner.state.lock();
        let entries = &mut state.containers.get_mut(&name).unwrap().mounts;
        entries.pop();
        let shared = entries.iter_mut().find(|m| m["Destination"] == "/shared-data").unwrap();
        shared["RW"] = true.into();
    }
    assert_error(ctx.cli(&project, &cluster), "podly stop");
}

#[test]
fn uncertain_launch_keeps_the_session_without_persisting_grants() {
    let ctx = TestCtx::new();
    let project = ctx.dir("demo");
    let root = project.as_path();
    let names = podly::sandbox::SessionNames::new(&ctx.paths.state_dir, &WorkspaceLocation::locate(root).name);
    let file = ctx.paths.config_dir.join("allowlist.txt");
    let original = fs::read(&file).unwrap();
    ctx.runner.state.lock().lose_sandbox_reply = true;
    assert_error(ctx.cli(root, &["run"]), "failed to start");
    assert_eq!(fs::read(&file).unwrap(), original);
    assert!(!names.session_dir.join("options.json").exists());
    for name in [&names.agent, &names.proxy] {
        assert!(ctx.runner.state.lock().containers.contains_key(name));
    }
    assert_error(ctx.cli(root, &["run"]), "podly stop");
    ctx.runner.state.lock().fail_inspect = true;
    assert!(ctx.cli(root, &["stop"]).is_err());
    assert!(!ctx.runner.logs().iter().any(|line| line.starts_with("podman rm ")));
    ctx.runner.state.lock().fail_inspect = false;
    ctx.runner.state.lock().fail_remove = true;
    assert!(ctx.cli(root, &["stop"]).is_err());
    assert!(names.session_dir.exists());
    ctx.runner.state.lock().fail_remove = false;
    ctx.cli(root, &["stop"]).unwrap();
    assert!(!names.session_dir.exists());
    assert!(ctx.runner.state.lock().containers.is_empty());
    let logs = ctx.runner.logs();
    assert!(logs.iter().any(|line| line.starts_with("podman rm -f ") && line.ends_with(&fake_id(&names.agent))));
    assert!(!logs.iter().any(|line| line.starts_with("podman network rm -f")));
}

#[cfg(target_os = "linux")]
#[test]
fn cleanup_cannot_remove_an_incoming_worker_mount() {
    for flag in ["--scratch", "--mailbox", "--shared-data"] {
        let ctx = TestCtx::with_mailbox();
        let user_data = ctx.paths.state_dir.join("sessions/worker.oak/dataset");
        fs::create_dir_all(&user_data).unwrap();
        fs::write(user_data.join("keep"), "original").unwrap();
        let mut args =
            vec!["worker", "start", "--offline", "--skip-doctor", "--name", "oak", "--cpus", "1", "--ram-gb", "1"];
        for (option, value) in [("--mailbox", "mb"), ("--scratch", "sc")] {
            if option != flag {
                args.extend([option, value]);
            }
        }
        args.extend([flag, user_data.to_str().unwrap()]);
        assert_error(ctx.run(&args), "overlapping worker paths");
        assert_eq!(fs::read_to_string(user_data.join("keep")).unwrap(), "original");
    }
}

#[test]
fn cleanup_preserves_foreign_files_even_after_configuration_changes() {
    for sub in ["mailbox", "dotfiles/data", "squid/share"] {
        let ctx = TestCtx::new();
        let root = &ctx.dir("project");
        let name = WorkspaceLocation::locate(root).name;
        let session = ctx.paths.state_dir.join("sessions").join(&name);
        let data = session.join(sub);
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("keep"), "original").unwrap();
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&data, &alias).unwrap();
        NodeConfig { mailbox: Some(alias), ..Default::default() }.save(&ctx.paths.worker_config_path).unwrap();
        for args in [["run", "--cluster", "--offline"], ["tmp", "--cluster", "--offline"]] {
            assert_error(ctx.cli(root, &args), "keep cluster mounts");
            assert_eq!(fs::read(data.join("keep")).unwrap(), b"original");
        }
        NodeConfig::default().save(&ctx.paths.worker_config_path).unwrap();
        assert!(ctx.cli(root, &["stop", &name]).is_err());
        assert_eq!(fs::read(data.join("keep")).unwrap(), b"original");
    }
}

#[test]
fn dotfiles_are_mounted_read_only_and_left_on_the_host() {
    let ctx = TestCtx::new();
    let root = &ctx.dir("project");
    let dir = ctx.paths.config_dir.join("dotfiles");
    fs::write(dir.join("rc"), "settings").unwrap();
    ctx.cli(root, &["run", "--offline"]).unwrap();
    let bind = format!("{}:/home/dev/.dotfiles:ro", dir.display());
    assert!(ctx.runner.logs().iter().any(|s| s.contains(&bind)));
    let session = ctx.paths.state_dir.join("sessions").join(WorkspaceLocation::locate(root).name);
    ctx.cli(root, &["stop"]).unwrap();
    assert!(!session.exists());
    assert_eq!(fs::read(dir.join("rc")).unwrap(), b"settings");
}

#[test]
fn stop_cannot_delete_foreign_files_with_familiar_names() {
    let ctx = TestCtx::new();
    let path = ctx.paths.state_dir.join("sessions/foreign");
    fs::create_dir_all(path.join("squid")).unwrap();
    for file in ["options.json", "squid/allowlist.txt", "keep"] {
        fs::write(path.join(file), "original").unwrap();
    }
    assert!(ctx.run(&["stop", "foreign"]).is_err());
    for file in ["options.json", "squid/allowlist.txt", "keep"] {
        assert_eq!(fs::read(path.join(file)).unwrap(), b"original");
    }
}

#[test]
fn a_proxy_from_another_session_is_never_reused_or_removed() {
    let ctx = TestCtx::new();
    let root = &ctx.dir("project");
    ctx.cli(root, &["run"]).unwrap();
    let name = format!("podly-{}_proxy", WorkspaceLocation::locate(root).name);
    ctx.runner.state.lock().containers.get_mut(&name).unwrap().labels.insert("podly.proxy".into(), "other".into());
    let policy = ctx.paths.config_dir.join("allowlist.txt");
    let before = fs::read(&policy).unwrap();
    for args in [&["allow", "new.example"][..], &["stop"]] {
        assert_error(ctx.cli(root, args), "another session");
        assert!(ctx.runner.running(&name));
        assert_eq!(fs::read(&policy).unwrap(), before);
    }
}

#[test]
fn network_name_collisions_never_authorize_removal() {
    let ctx = TestCtx::new();
    let proj = ctx.dir("demo");
    let network = format!("podly-{}_net", WorkspaceLocation::locate(&proj).name);
    ctx.runner.state.lock().networks.insert(network.clone(), "elsewhere".into());
    assert_error(ctx.cli(&proj, &["run"]), "network");
    ctx.cli(&proj, &["run", "--offline"]).unwrap();
    ctx.cli(&proj, &["stop"]).unwrap();
    assert_eq!(ctx.runner.state.lock().networks.get(&network).unwrap(), "elsewhere");
    assert!(!ctx.runner.logs().iter().any(|l| l.starts_with("podman network rm ")));
}

#[cfg(target_os = "linux")]
#[test]
fn ambiguous_volume_names_cannot_disclose_another_workers_store() {
    let ctx = TestCtx::with_mailbox();
    let project = ctx.dir(".podly");
    let register = |node: &str, volume: &str| {
        fs::write(project.join("volumes.txt"), format!("{volume}:/home/dev/store")).unwrap();
        ctx.register(node, "mb", node)
    };
    register("oak", "tools-db").unwrap();
    register("oak-tools", "db").unwrap();
    let state = ctx.runner.state.lock();
    assert_eq!(state.volumes.len(), 2);
    assert_eq!(state.volumes.values().collect::<std::collections::BTreeSet<_>>().len(), 2);
}

#[test]
fn projects_with_equal_folder_names_use_distinct_storage() {
    let ctx = TestCtx::new();
    let a = ctx.project("jwnxgdc/repo");
    let b = ctx.project("mocttdk/repo");
    assert_ne!(WorkspaceLocation::locate(&a).name, WorkspaceLocation::locate(&b).name);
    for project in [&a, &b] {
        fs::write(project.join(".podly/volumes.txt"), "cache:/home/dev/cache").unwrap();
        ctx.cli(project, &["run", "--offline", "--", "true"]).unwrap();
    }
    assert_eq!(ctx.runner.state.lock().volumes.len(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn worker_registration_forwards_option_like_values_as_data() {
    let ctx = TestCtx::with_mailbox();
    ctx.run(&[REGISTER.as_slice(), &["--name=-oak", "--tag=--help"]].concat()).unwrap();
    let logs = ctx.runner.logs();
    let run = logs.iter().find_map(|line| line.split_once(" worker run ")).unwrap().1;
    let cmd = Cli::try_parse_from(["podly", "worker", "run"].into_iter().chain(run.split_whitespace())).unwrap();
    assert!(run.contains("--name=-oak") && run.contains("--tag=--help"), "{cmd:?}");
}

#[test]
fn launch_checks_and_runs_the_same_project_image_id() {
    let ctx = TestCtx::new();
    let root = ctx.project("repo");
    fs::write(root.join(".podly/name"), "shared-tools").unwrap();
    fs::write(root.join(".podly/Containerfile"), "FROM test").unwrap();
    ctx.runner.state.lock().replaced_recipe = true;
    for cmd in ["tmp", "run"] {
        assert_error(ctx.cli(&root, &[cmd, "--offline", "--", "true"]), "changed during launch");
    }
    assert!(!ctx.runner.logs().iter().any(|line| line.starts_with("podman run ")));
    ctx.runner.state.lock().replaced_recipe = false;
    let id = fake_id("localhost/podly-local-shared-tools");
    for cmd in ["tmp", "run"] {
        ctx.cli(&root, &[cmd, "--offline", "--", "true"]).unwrap();
    }
    let logs = ctx.runner.logs();
    let runs: Vec<_> = logs.iter().filter(|line| line.starts_with("podman run ")).collect();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|line| line.split_whitespace().any(|arg| arg == id)));
}

#[test]
fn a_matching_volume_name_alone_cannot_authorize_reuse() {
    let ctx = TestCtx::new();
    let workspace = ctx.tmp.path().join("repo");
    let project = workspace.join(".podly");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("volumes.txt"), "cache:/home/dev/cache").unwrap();
    ctx.cli(&workspace, &["run", "--offline"]).unwrap();
    ctx.cli(&workspace, &["stop"]).unwrap();
    *ctx.runner.state.lock().volumes.values_mut().next().unwrap() = "someone-else".into();
    assert_error(ctx.cli(&workspace, &["run", "--offline"]), "ownership of volume");
}
