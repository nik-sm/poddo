use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use clap::Parser;
use parking_lot::Mutex;
use poddo::{
    cli::{App, Cli, dispatch},
    config::{
        AppPaths, NodeConfig, WorkspaceLocation, resolve_mailbox_dir, resolve_settings, resolve_submit_defaults,
        validate_podman_option, validate_project_env_file,
    },
    doctor::{CheckStatus, GpuSelection, run_doctor},
    runner::{CmdOutput, GpuInfo, HostEnv, Podman, SelinuxMode},
    sandbox::stop_sandbox,
};

#[derive(Default)]
struct FakePodmanState {
    log: Vec<String>,
    fail_proxy: bool,
    project: Option<String>,
    containers: BTreeMap<String, BTreeMap<String, String>>,
    volumes: BTreeSet<String>,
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

impl Podman for FakePodman {
    fn output(&self, args: &[&str]) -> Result<CmdOutput> {
        let mut st = self.state.lock();
        st.log.push(format!("podman {}", args.join(" ")));
        let ok = |stdout: String| Ok(CmdOutput { code: 0, stdout, stderr: String::new() });
        let status =
            |cond: bool| Ok(CmdOutput { code: i32::from(!cond), stdout: String::new(), stderr: String::new() });
        match args {
            ["container", "exists", name] => status(st.containers.contains_key(*name)),
            ["load", "-i", _] => {
                ok("Loaded image: localhost/poddo-base:latest\nLoaded image: localhost/poddo-transfer-test:latest"
                    .into())
            }
            ["image", "inspect", "-f", fmt, _] if fmt.contains("poddo.project") => {
                ok(st.project.clone().unwrap_or_default())
            }
            ["image", "inspect", "-f", _, _] => ok(format!("{:08x}", crc32fast::hash(b"FROM test"))),
            ["image", "exists", name] => {
                status(st.project.is_some() || matches!(*name, "localhost/poddo-base" | "localhost/poddo-proxy"))
            }
            ["volume", "exists", name] => status(st.volumes.contains(*name)),
            ["volume", "create", name] => {
                st.volumes.insert((*name).to_string());
                ok((*name).to_string())
            }
            ["container", "inspect", "-f", fmt, name] => {
                let Some(labels) = st.containers.get(*name) else {
                    return Ok(CmdOutput { code: 1, stdout: String::new(), stderr: "no such container".into() });
                };
                let out = if fmt.contains("Running") {
                    "true\n".into()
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
            ["run", ..] if st.fail_proxy && !args.iter().any(|arg| arg.starts_with("poddo.kind=")) => status(false),
            ["run", ..] => {
                let (mut cname, mut labels) = (String::new(), BTreeMap::new());
                for pair in args.windows(2) {
                    match pair {
                        ["--name", v] if cname.is_empty() => cname = (*v).to_string(),
                        ["-v", v] if v.ends_with(":/mailbox:rw") => {
                            labels.insert(".Mounts".into(), "yes".into());
                        }
                        ["--label", v] => {
                            let (key, value) = v.split_once('=').unwrap();
                            labels.insert(key.into(), value.into());
                        }
                        _ => {}
                    }
                }
                if !cname.is_empty() {
                    st.containers.insert(cname, labels);
                }
                ok("cid\n".into())
            }
            ["rm", "-f", .., name] => {
                st.containers.remove(*name);
                ok(String::new())
            }
            _ => ok(String::new()),
        }
    }

    fn status(&self, args: &[&str]) -> Result<i32> {
        self.state.lock().log.push(format!("podman {}", args.join(" ")));
        Ok(0)
    }

    fn available(&self) -> bool {
        true
    }
}

#[derive(Default)]
struct FakeHostEnv {
    home: PathBuf,
    selinux: SelinuxMode,
    linger: Option<bool>,
    gpus: Vec<GpuInfo>,
    env: BTreeMap<String, String>,
}

impl HostEnv for FakeHostEnv {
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
        "linux"
    }
}

struct TestCtx {
    env: FakeHostEnv,
    paths: AppPaths,
    runner: Arc<FakePodman>,
}

impl TestCtx {
    fn new(tmp: &Path) -> Self {
        let mut env = FakeHostEnv { home: tmp.join("home"), linger: Some(true), ..Default::default() };
        env.env.insert("PODDO_CONFIG_DIR".into(), tmp.join("cfg").to_string_lossy().into());
        env.env.insert("PODDO_STATE_DIR".into(), tmp.join("state").to_string_lossy().into());
        let paths = AppPaths::resolve(&env).unwrap();
        paths.setup().unwrap();
        Self { env, paths, runner: Arc::new(FakePodman::default()) }
    }

    fn cli(&self, cwd: &Path, options: &[&str]) -> Result<i32> {
        let cli = Cli::try_parse_from(std::iter::once("poddo").chain(options.iter().copied())).unwrap();
        dispatch(cli, self.runner.clone(), &self.env, cwd)
    }
}

#[test]
fn cli_parses_distinct_top_level_and_subcommand_shapes() {
    for args in [
        &["poddo"][..],
        &["poddo", "once", "--offline", "--", "true"],
        &["poddo", "uninstall"],
        &["poddo", "cluster", "watch", "-n", "5", "--all"],
    ] {
        assert!(Cli::try_parse_from(args).is_ok(), "failed to parse {args:?}");
    }
}

#[test]
fn security_rules_enforce_env_podman_options_and_proxy_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    fs::create_dir_all(proj.join(".poddo")).unwrap();

    // Bare KEY without = must be rejected in project env.txt
    let bad_env = proj.join(".poddo/env.txt");
    fs::write(&bad_env, "ANTHROPIC_API_KEY\n").unwrap();
    assert!(validate_project_env_file(&bad_env).is_err());
    fs::write(&bad_env, "FOO=bar\n").unwrap();
    assert!(validate_project_env_file(&bad_env).is_ok());

    // --device= is allowed; arbitrary flags are rejected
    assert!(validate_podman_option("--device=nvidia.com/gpu=all", None).is_ok());
    assert!(validate_podman_option("--privileged", None).is_err());

    // Project podman-options.txt and worker_config.toml must be ignored; cluster_config.toml rejects host keys
    fs::write(proj.join(".poddo/podman-options.txt"), "--cap-add=SETUID\n").unwrap();
    fs::write(proj.join(".poddo/worker_config.toml"), "mailbox = \"/etc\"\n").unwrap();
    fs::write(proj.join(".poddo/cluster_config.toml"), "mailbox = \"/etc\"\n").unwrap();

    let ctx = TestCtx::new(tmp.path());
    assert!(resolve_submit_defaults(&proj).is_err());
    fs::remove_file(proj.join(".poddo/cluster_config.toml")).unwrap();

    let loc = WorkspaceLocation::locate(&proj);
    let settings = resolve_settings(&ctx.paths, &loc, false, &[], &["--device=nvidia.com/gpu=all".into()]).unwrap();
    assert!(settings.notices.iter().any(|n| n.contains("podman-options.txt")));
    assert!(settings.notices.iter().any(|n| n.contains("worker_config.toml")));
    assert!(!settings.all_opts.iter().any(|o| o.contains("SETUID")));

    // Proxy must NEVER receive --device, --cap-add, or --volume
    ctx.cli(
        &proj,
        &[
            "--cap-add=SETUID",
            "--volume=/tmp:/example:ro",
            "--device=nvidia.com/gpu=all",
            "--security-opt=label=disable",
            "--",
            "true",
        ],
    )
    .unwrap();

    let logs = ctx.runner.logs();
    let proxy_run =
        logs.iter().find(|l| l.starts_with("podman run") && !l.contains("poddo.kind=")).expect("proxy run command");
    assert!(proxy_run.contains("--security-opt=label=disable"));
    assert!(!proxy_run.contains("--device="));
    assert!(!proxy_run.contains("--cap-add="));
    assert!(!proxy_run.contains("--volume="));

    let agent_run = logs
        .iter()
        .find(|l| l.starts_with("podman run") && l.contains("poddo.kind=sandbox"))
        .expect("agent run command");
    assert!(agent_run.contains("--device=nvidia.com/gpu=all"));
    assert!(agent_run.contains("--cap-add=SETUID"));
    assert!(agent_run.contains("--volume=/tmp:/example:ro"));
}

#[test]
fn failed_proxy_start_cleans_up_partial_session() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = TestCtx::new(tmp.path());
    let proj = tmp.path().join("demo");
    fs::create_dir(&proj).unwrap();
    ctx.runner.state.lock().fail_proxy = true;
    let err = ctx.cli(&proj, &[]).unwrap_err();
    assert!(err.to_string().contains("failed to start proxy"));
    let logs = ctx.runner.logs();
    let last_proxy = logs.iter().rposition(|l| l.starts_with("podman run ")).unwrap();
    assert!(logs.iter().skip(last_proxy + 1).any(|l| l.starts_with("podman network rm -f")));
    assert!(!ctx.paths.state_dir.join("sessions").join(WorkspaceLocation::locate(&proj).name).exists());
}

#[test]
fn workspace_discovery_and_live_allowlist_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("my project");
    let sub = proj.join("sub");
    fs::create_dir_all(proj.join(".poddo")).unwrap();
    fs::create_dir_all(&sub).unwrap();
    fs::write(proj.join(".poddo/allowlist.txt"), "local.example\n").unwrap();

    // Subdirectory inherits parent .poddo and sets relative workdir
    let sub_loc = WorkspaceLocation::locate(&sub);
    assert_eq!(sub_loc.sub, "sub");
    assert!(sub_loc.workdir.ends_with("/sub"));
    assert_eq!(sub_loc.local_dir, Some(fs::canonicalize(proj.join(".poddo")).unwrap()));

    // Nested .poddo wins over parent; .git boundary stops upward search
    let nested = sub.join("nested");
    fs::create_dir_all(nested.join(".poddo")).unwrap();
    assert_eq!(WorkspaceLocation::locate(&nested).local_dir, Some(fs::canonicalize(nested.join(".poddo")).unwrap()));
    let inner_repo = sub.join("repo");
    fs::create_dir_all(inner_repo.join(".git")).unwrap();
    assert!(WorkspaceLocation::locate(&inner_repo).local_dir.is_none());

    // Running sandbox: --allow without command updates policy without exec; project edits reload
    let ctx = TestCtx::new(tmp.path());
    ctx.cli(&sub, &["--allow", "first.example", "--", "true"]).unwrap();
    let before = ctx.runner.logs().len();
    ctx.cli(&sub, &["--allow", "second.example"]).unwrap();
    assert!(!ctx.runner.logs()[before..].iter().any(|l| l.starts_with("podman exec ")));

    // Project allowlist.txt stays untouched; editing it reloads proxy on next entry
    assert_eq!(fs::read_to_string(proj.join(".poddo/allowlist.txt")).unwrap(), "local.example\n");
    fs::write(proj.join(".poddo/allowlist.txt"), "edited.example\n").unwrap();
    ctx.cli(&sub, &["--", "true"]).unwrap();
    let policy_path = ctx.paths.state_dir.join("sessions").join(&sub_loc.name).join("squid/allowlist.txt");
    let policy = fs::read_to_string(&policy_path).unwrap();
    for host in ["first.example", "second.example", "edited.example"] {
        assert!(policy.contains(host), "missing {host} in {policy}");
    }
    assert!(!policy.contains("local.example"));

    // Stopping clears temporary hosts; offline sandbox refuses adding hosts
    stop_sandbox(ctx.runner.as_ref(), &ctx.paths, &sub, None).unwrap();
    ctx.cli(&sub, &["--offline", "--", "true"]).unwrap();
    assert!(ctx.cli(&sub, &["--allow", "example.org", "--", "true"]).is_err());
}

#[test]
fn config_priority_is_cli_then_local_then_global_then_defaults() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    fs::create_dir_all(proj.join(".poddo")).unwrap();
    let mut ctx = TestCtx::new(tmp.path());

    // Global worker_config.toml holds host/worker wiring only
    NodeConfig { mailbox: Some(tmp.path().join("global-mb")), cpus: Some(32), ..Default::default() }
        .save(&ctx.paths.worker_config_path)
        .unwrap();

    let reloaded = NodeConfig::load(&ctx.paths.worker_config_path).unwrap();
    assert_eq!(reloaded.cpus, Some(32));
    assert_eq!(reloaded.mailbox, Some(tmp.path().join("global-mb")));

    // Local .poddo/cluster_config.toml sets project submission defaults
    fs::write(
        proj.join(".poddo/cluster_config.toml"),
        "default_cpus = 16\ndefault_ram_gb = 32\ndefault_wall_sec = 7200\ndefault_tags = [\"avx2\"]\n",
    )
    .unwrap();
    let eff = resolve_submit_defaults(&proj).unwrap();
    assert_eq!(eff.resources.cpus, 16);
    assert_eq!(eff.resources.ram_gb, 32);
    assert_eq!(eff.timeouts.wall_sec, 7200);
    assert_eq!(eff.timeouts.idle_sec, 1800);
    assert_eq!(eff.resources.require_tags, vec!["avx2"]);

    // `poddo init` writes cluster_config.toml.example template and reports created files
    let fresh = tmp.path().join("fresh");
    fs::create_dir_all(&fresh).unwrap();
    let (init_dir, created) = poddo::config::init_project(&ctx.paths, &fresh, &ctx.env.home).unwrap();
    assert!(init_dir.join("cluster_config.toml.example").is_file());
    assert!(created.contains(&"cluster_config.toml.example".to_string()));

    // `poddo cluster spec` works without any mailbox configured
    assert_eq!(ctx.cli(&fresh, &["cluster", "spec"]).unwrap(), 0);

    // Mailbox resolution priority: CLI > PODDO_MAILBOX > worker_config.toml
    assert_eq!(resolve_mailbox_dir(None, &ctx.paths, &ctx.env).unwrap(), tmp.path().join("global-mb"));
    ctx.env.env.insert("PODDO_MAILBOX".into(), tmp.path().join("env-mb").to_string_lossy().into());
    assert_eq!(resolve_mailbox_dir(None, &ctx.paths, &ctx.env).unwrap(), tmp.path().join("env-mb"));
    assert_eq!(
        resolve_mailbox_dir(Some(&tmp.path().join("cli-mb")), &ctx.paths, &ctx.env).unwrap(),
        tmp.path().join("cli-mb")
    );
}

#[test]
fn worker_and_interactive_sandbox_coexist_without_volume_collision() {
    let tmp = tempfile::tempdir().unwrap();
    let (proj, mb, sd, sc) = (
        tmp.path().join("my-project"),
        tmp.path().join("mailbox"),
        tmp.path().join("shared-data"),
        tmp.path().join("scratch"),
    );
    for d in [proj.join(".poddo"), mb.clone(), sd.clone(), sc.clone()] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(proj.join(".poddo/volumes.txt"), "containers:/home/dev/.local/share/containers\n").unwrap();

    let ctx = TestCtx::new(tmp.path());
    let mut args = vec!["worker", "register", "--name", "head01", "--mailbox", mb.to_str().unwrap()];
    args.extend(["--shared-data", sd.to_str().unwrap(), "--scratch", sc.to_str().unwrap()]);
    args.extend(["--cpus", "16", "--ram-gb", "64", "--skip-doctor", "--save"]);
    args.extend(["--project", proj.to_str().unwrap()]);
    ctx.cli(tmp.path(), &args).unwrap();
    assert_eq!(NodeConfig::load(&ctx.paths.worker_config_path).unwrap().project, Some(proj.clone()));
    ctx.cli(&proj, &["--cluster", "--", "true"]).unwrap();

    let logs = ctx.runner.logs();
    let sandbox_run = logs.iter().find(|l| l.contains("poddo.kind=sandbox")).unwrap();
    let worker_run = logs.iter().find(|l| l.contains("poddo.kind=worker")).unwrap();
    assert!(sandbox_run.contains("poddo-my-project-"));
    assert!(worker_run.contains("poddo-worker-head01-containers:"));
    assert!(sandbox_run.contains(":/workspaces/"));
    assert!(!worker_run.contains(":/workspaces/"));
    assert!(sandbox_run.contains(":/mailbox:rw"));
    assert!(worker_run.contains(":/mailbox:rw"));
    assert!(worker_run.contains(":/shared-data:ro"));

    let err = stop_sandbox(ctx.runner.as_ref(), &ctx.paths, &proj, Some("poddo-worker-head01")).unwrap_err();
    assert!(err.to_string().contains("poddo worker unregister"));

    let saved = NodeConfig::load(&ctx.paths.worker_config_path).unwrap();
    assert_eq!(saved.name.as_deref(), Some("head01"));
    assert_eq!(saved.cpus, Some(16));
}

#[test]
fn doctor_catches_linger_selinux_missing_scratch_and_missing_gpus() {
    let tmp = tempfile::tempdir().unwrap();
    let (mb, sd, sc) = (tmp.path().join("mb"), tmp.path().join("sd"), tmp.path().join("sc"));
    for d in [&mb, &sd, &sc] {
        fs::create_dir_all(d).unwrap();
    }

    let mut ctx = TestCtx::new(tmp.path());
    ctx.env.selinux = SelinuxMode::Enforcing;
    ctx.env.linger = Some(false);

    let mut opts = NodeConfig { mailbox: Some(mb), shared_data: Some(sd), ..Default::default() };
    let doctor = |ctx: &TestCtx, opts: &NodeConfig, flags: &[String]| {
        let app = App { runner: ctx.runner.as_ref(), env: &ctx.env, paths: &ctx.paths, cwd: tmp.path() };
        run_doctor(app, opts, &GpuSelection::Auto, flags)
    };
    let rep = doctor(&ctx, &opts, &[]);
    use CheckStatus::{Fail, Pass};
    for (name, expected) in
        [("podman", Pass), ("linger", Fail), ("selinux", Fail), ("mailbox", Pass), ("scratch", Fail), ("gpu", Fail)]
    {
        let check = rep.checks.iter().find(|c| c.name == name).unwrap();
        assert_eq!(check.status, expected, "{name}");
    }

    // Fix all conditions -> all PASS
    ctx.env.linger = Some(true);
    ctx.env.gpus = vec![GpuInfo { index: 0, name: "NVIDIA GPU".into() }];
    opts.scratch = Some(sc);
    let rep_ok = doctor(&ctx, &opts, &["--security-opt=label=disable".into()]);
    assert_eq!(rep_ok.failed, 0);
}

#[test]
fn cluster_reentry_depends_on_running_mounts() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    fs::create_dir(&proj).unwrap();
    let ctx = TestCtx::new(tmp.path());
    let cluster = &["--cluster", "--", "true"];
    ctx.cli(&proj, &["--", "true"]).unwrap();
    let config =
        NodeConfig { mailbox: Some(tmp.path().to_path_buf()), auto_mount_cluster: Some(true), ..Default::default() };
    config.save(&ctx.paths.worker_config_path).unwrap();
    let err = ctx.cli(&proj, cluster).unwrap_err();
    assert!(err.to_string().contains("poddo stop"));

    for launch in [&["--", "true"][..], cluster.as_slice()] {
        ctx.cli(&proj, &["stop"]).unwrap();
        ctx.cli(&proj, launch).unwrap();
        let before = ctx.runner.logs().len();
        ctx.cli(&proj, &["--cluster"]).unwrap();
        ctx.cli(&proj, cluster).unwrap();
        let logs = ctx.runner.logs();
        let new = &logs[before..];
        assert_eq!(new.iter().filter(|s| s.starts_with("podman exec -i")).count(), 2);
        assert!(!new.iter().any(|s| s.starts_with("podman run ")));
        assert!(ctx.cli(&proj, &["--cluster", "--offline"]).is_err());
    }
}

#[test]
fn save_only_requested_hosts_to_the_active_allowlist() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let sub = proj.join("src");
    fs::create_dir_all(&sub).unwrap();
    let ctx = TestCtx::new(tmp.path());
    let global = ctx.paths.config_dir.join("allowlist.txt");
    let local = proj.join(".poddo/allowlist.txt");
    fs::create_dir(proj.join(".poddo")).unwrap();
    let initial = "# team policy\nkeep.example  # keep this";
    fs::write(&local, initial).unwrap();
    let original = fs::read_to_string(&global).unwrap();

    assert!(Cli::try_parse_from(["poddo", "--save"]).is_err());
    ctx.cli(&sub, &["--allow", "temp.example", "--", "true"]).unwrap();
    ctx.cli(&sub, &["--allow", "new.example"]).unwrap();
    for _ in 0..2 {
        ctx.cli(&sub, &["--allow", "new.example", "--allow", "keep.example", "--allow", ".crates.io", "--save"])
            .unwrap();
    }
    assert_eq!(fs::read_to_string(&local).unwrap(), format!("{initial}\nnew.example\n.crates.io\n"));
    assert_eq!(fs::read_to_string(&global).unwrap(), original);
    fs::write(&local, initial).unwrap();
    ctx.cli(&sub, &["--", "true"]).unwrap();
    let session = ctx.paths.state_dir.join("sessions").join(WorkspaceLocation::locate(&sub).name);
    let policy = fs::read_to_string(session.join("squid/allowlist.txt")).unwrap();
    assert!(policy.contains("temp.example"));
    assert!(!policy.contains("new.example"));

    ctx.cli(&sub, &["stop"]).unwrap();
    fs::remove_file(&local).unwrap();
    ctx.cli(&sub, &["--allow", "global.example", "--save", "--", "true"]).unwrap();
    assert_eq!(fs::read_to_string(&global).unwrap(), format!("{original}global.example\n"));
    assert!(!local.exists());
}

#[test]
fn failed_save_leaves_live_access_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    fs::create_dir_all(proj.join(".poddo")).unwrap();
    let file = proj.join(".poddo/allowlist.txt");
    fs::write(&file, "original.example\n").unwrap();
    fs::hard_link(&file, tmp.path().join("other")).unwrap();
    let ctx = TestCtx::new(tmp.path());
    ctx.cli(&proj, &["--", "true"]).unwrap();
    let before = ctx.runner.logs().len();
    let err = ctx.cli(&proj, &["--allow", "new.example", "--save"]).unwrap_err();
    assert!(err.to_string().contains("linked"));
    assert_eq!(fs::read_to_string(file).unwrap(), "original.example\n");
    assert!(!ctx.runner.logs()[before..].iter().any(|line| line.starts_with("podman rm ")));
    for name in ["poddo-", ".", "../bad", "/absolute"] {
        assert!(
            stop_sandbox(ctx.runner.as_ref(), &ctx.paths, &proj, Some(name))
                .unwrap_err()
                .to_string()
                .contains("invalid sandbox name")
        );
    }
}

#[test]
fn session_lock_survives_contention_and_force_clears_only_legacy_directories() {
    use poddo::sandbox::{SessionLock, SessionNames};
    let tmp = tempfile::tempdir().unwrap();
    let ctx = TestCtx::new(tmp.path());
    let names = SessionNames::new(&ctx.paths.state_dir, "worker-node01");
    let old = ctx.paths.state_dir.join("sessions/worker-node01.lock");
    fs::create_dir_all(&old).unwrap();
    let force = ["worker", "unregister", "--force"];
    ctx.cli(tmp.path(), &force).unwrap();
    assert!(old.is_file());
    let lock = SessionLock::acquire(&names).unwrap();
    assert!(ctx.cli(tmp.path(), &force).is_err());
    drop(lock);
    SessionLock::acquire(&names).unwrap();
}

#[test]
fn image_transfer_checks_labels_and_retags() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = TestCtx::new(tmp.path());
    let proj = tmp.path().join("research");
    let local = proj.join(".poddo");
    fs::create_dir_all(&local).unwrap();
    fs::write(local.join("Containerfile"), "FROM test").unwrap();
    fs::write(local.join("name"), "gpu-tools\n").unwrap();
    ctx.cli(&proj, &["images", "export", "images.tar"]).unwrap();
    let logs = ctx.runner.logs();
    assert!(logs.iter().any(|l| l.contains("--label poddo.project=research")));
    assert!(logs.iter().any(|l| l.starts_with(
        "podman save -m -o images.tar localhost/poddo-base localhost/poddo-proxy localhost/poddo-transfer-"
    )));
    ctx.runner.state.lock().project = Some("other".into());
    let import = ["images", "import", "images.tar"];
    assert!(ctx.cli(&proj, &import).unwrap_err().to_string().contains("poddo.project"));
    assert!(!ctx.runner.logs().iter().any(|l| l.starts_with("podman load")));
    ctx.runner.state.lock().project = Some("research".into());
    ctx.cli(&proj, &import).unwrap();
    assert!(
        ctx.runner
            .logs()
            .contains(&"podman tag localhost/poddo-transfer-test:latest localhost/poddo-local-gpu-tools".to_owned())
    );
}

#[test]
fn doctor_reports_each_missing_bind_by_line() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = TestCtx::new(tmp.path());
    let file = ctx.paths.config_dir.join("podman-options.txt");
    fs::write(&file, "# mounts\n--volume=/missing-one:/one\n\n--volume=/missing-two:/two:ro\n--volume=cache:/cache\n")
        .unwrap();
    let opts = poddo::config::read_podman_options(&file).unwrap();
    let app = App { runner: ctx.runner.as_ref(), env: &ctx.env, paths: &ctx.paths, cwd: tmp.path() };
    let report = run_doctor(app, &NodeConfig::default(), &GpuSelection::None, &opts);
    let details: Vec<_> = report.checks.iter().filter(|c| c.name == "volume").map(|c| &c.detail).collect();
    assert_eq!(details.len(), 2);
    assert!(details.iter().any(|s| s.contains("podman-options.txt:2: --volume=/missing-one")));
    assert!(details.iter().any(|s| s.contains("podman-options.txt:4: --volume=/missing-two")));
}
