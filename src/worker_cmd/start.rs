//! Start this host's worker, or confirm that it already runs.
use std::{
    fs::{self, File, TryLockError},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use super::{
    RegisterArgs, append_worker_run_cmd, inspect_worker, known, make_session_names,
    place::{Place, alive, free_name, retire},
    remember, resolve_worker_config, save_config, worker_location,
};
use crate::{
    cli::App,
    config::{ResolvedSettings, resolve_settings},
    doctor::{GpuSelection, check_volume, host_source, run_doctor},
    mailbox::{Mailbox, effective_node_state, generate_instance_id, join_u32, validate_id},
    output::notice,
    runner::{Podman, logical_cpus, mem_gb},
    sandbox::{
        Bind, Container, SessionKind, SessionLock, SessionNames, SessionOwner, announce_options,
        build_session_run_args, check_selinux, cleanup_session, image_id, prepare_images,
    },
    worker::{SCRATCH_LOCK, WorkerConfig},
};

pub fn start_worker(app: App<'_>, args: RegisterArgs) -> Result<()> {
    let App { runner, env, paths, cwd } = app;
    paths.setup()?;
    runner.check_available()?;

    let (mut wcfg, mut saved, gpus) = resolve_worker_config(app, args.node, None, false)?;
    let offline = args.offline || saved.offline.unwrap_or(false);
    let mut loc = worker_location(cwd, &mut saved)?;
    crate::trust::check(paths, env, &mut loc, args.trust)?;
    let mut settings = resolve_settings(paths, &loc, offline, &[], &[])?;
    if !wcfg.gpu_ids.is_empty() && !settings.all_opts.iter().any(|o| o.starts_with("--device=nvidia.com/gpu")) {
        settings.all_opts.push("--device=nvidia.com/gpu=all".into());
    }
    if let Some(dir) = &loc.local_dir {
        notice(format_args!("using the image and settings of {}", dir.display()));
    }
    announce_options(&settings);
    settings.print_notices();
    validate_id(&wcfg.node)?;
    let preview = wcfg.registration("preview".into(), "preview".into(), None, false);
    let _ = crate::scheduler::State::default().evaluate(&crate::scheduler::Request::Register(preview))?;
    if gpus == GpuSelection::Auto && wcfg.gpu_ids.is_empty() {
        notice("no GPUs found here, so this worker offers none");
    }
    let present = env.host_gpus();
    if let Some(id) = wcfg.gpu_ids.iter().find(|id| !present.iter().any(|g| g.index == **id)) {
        bail!("GPU {id} does not exist here. Run nvidia-smi to list them");
    }
    if !args.skip_doctor {
        let report = run_doctor(app, &saved, &gpus, &settings.all_opts);
        report.warnings.iter().for_each(notice);
        if !report.issues.is_empty() {
            report.print();
            bail!("worker doctor failed ({} issue(s)); fix above or pass --skip-doctor", report.issues.len());
        }
    }

    check_selinux(env, paths, &settings.all_opts)?;
    saved.check_mounts()?;
    crate::mailbox::check_scratch(&wcfg.scratch)?;
    fs::create_dir_all(&wcfg.scratch)?;
    wcfg.mailbox = wcfg.mailbox.canonicalize()?;
    wcfg.scratch = wcfg.scratch.canonicalize()?;
    wcfg.shared_data = wcfg.shared_data.map(fs::canonicalize).transpose()?;
    let state = paths.state_dir.canonicalize()?;
    check_paths(&wcfg, &state, &settings)?;

    let names = make_session_names(&paths.state_dir, &wcfg.node);
    let _lock = SessionLock::acquire(&names)?;
    let mb = Mailbox::new(&wcfg.mailbox);
    let here = Place::here(env, runner)?;
    if let Some(c) = inspect_worker(runner, &names, &wcfg.node)? {
        if alive(&c) {
            ensure!(
                c.label("podly.settings") == Some(&settings_digest(&wcfg, &settings)?),
                "worker `{}` is running with other settings. To change them, stop it first with `podly worker stop`, or add `--drain --wait` to let its jobs finish",
                wcfg.node
            );
            wait_online(runner, &names, &mb, &wcfg.node, &c)?;
            if c.label("podly.software") == Some(&software_digest(runner, &settings)?) {
                notice(format_args!("worker `{}` is already running ({})", wcfg.node, names.agent));
            } else {
                notice(format_args!(
                    "worker `{0}` is already running, with an older podly or image than you have now.\n  To update it, run `podly worker stop --name {0} --drain --wait`, then `podly worker start` again",
                    wcfg.node
                ));
            }
            return save_config(args.save, &mut saved, offline, &paths.worker_config_path, &wcfg.node);
        }
        finish(runner, &names, &wcfg.node, &c)?;
    }
    check_scratch_unused(&wcfg.scratch)?;
    free_name(&mb, &wcfg.node, &here, runner)?;
    if mb.is_new()? {
        ensure!(
            known(&paths.state_dir)?.get(&wcfg.node) != Some(&wcfg.mailbox),
            "the mailbox {} is empty, but worker `{}` has used it before. Check that it is mounted. To start over there, choose a new worker name",
            wcfg.mailbox.display(),
            wcfg.node
        );
        notice(format_args!("creating a new mailbox in {}", wcfg.mailbox.display()));
    }
    prepare_images(runner, paths, &settings)?;

    let c = {
        // Two workers starting at once must not both take the last CPU.
        let _host = SessionLock::acquire(&SessionNames::new(&paths.state_dir, "workers"))?;
        check_budget(runner, &wcfg)?;
        check_scratch_unused(&wcfg.scratch)?;
        mb.ensure_layout()?;
        cleanup_session(runner, &names, SessionOwner::Worker(&wcfg.node))?;
        let (chosen, software) = (settings_digest(&wcfg, &settings)?, software_digest(runner, &settings)?);
        settings.image = image_id(runner, &settings)?;
        let binds = binds(&wcfg)?;
        let (mut run, guard) =
            build_session_run_args(app, &loc, &settings, &names, SessionKind::Worker(&wcfg.node), &[], &binds)?;
        let instance = generate_instance_id()?;
        for (key, value) in [
            ("node", wcfg.node.clone()),
            ("instance", instance.clone()),
            ("mailbox", wcfg.mailbox.display().to_string()),
            ("scratch", wcfg.scratch.display().to_string()),
            ("settings", chosen),
            ("software", software),
            ("cpus", wcfg.cpus.to_string()),
            ("ram_gb", wcfg.ram_gb.to_string()),
            ("gpus", join_u32(&wcfg.gpu_ids)),
        ] {
            run.kv("--label", format!("podly.{key}={value}"));
        }
        append_worker_run_cmd(&mut run, &settings.image, &wcfg);
        run.kv("--binding", here.binding(&instance));
        remember(&paths.state_dir, &names, &wcfg.node, &wcfg.mailbox)?;
        // Podman may still start it after a lost reply. The next command
        // then finds it by name.
        guard.persist();
        runner.checked(&run.refs(), &format!("failed to start worker container {}", names.agent))?;
        inspect_worker(runner, &names, &wcfg.node)?.context("worker container disappeared")?
    };
    wait_online(runner, &names, &mb, &wcfg.node, &c)?;
    notice(format_args!("worker `{}` is running ({})", wcfg.node, names.agent));
    save_config(args.save, &mut saved, offline, &paths.worker_config_path, &wcfg.node)
}

fn binds(cfg: &WorkerConfig) -> Result<Vec<Bind>> {
    let mut binds = vec![
        (cfg.mailbox.clone(), "/mailbox", "rw"),
        (cfg.scratch.clone(), "/podly-scratch", "rw"),
        (std::env::current_exe()?.canonicalize()?, "/usr/local/bin/podly", "ro"),
    ];
    if let Some(data) = &cfg.shared_data {
        binds.push((data.clone(), "/shared-data", "ro"));
    }
    Ok(binds)
}

/// What a repeated start must agree on.
fn settings_digest(cfg: &WorkerConfig, settings: &ResolvedSettings) -> Result<String> {
    let volumes: Vec<_> = settings.volumes.iter().map(|v| (&v.name, &v.dest)).collect();
    let chosen = serde_json::to_vec(&(
        (&settings.all_opts, &settings.policy, settings.offline, volumes),
        cfg.registration(String::new(), String::new(), None, false),
        (&cfg.mailbox, &cfg.scratch, &cfg.shared_data, &cfg.gpu_model),
    ))?;
    Ok(format!("{:x}", Sha256::digest(chosen)))
}

/// The podly program and the image. A running worker keeps the ones it has.
fn software_digest(runner: &dyn Podman, settings: &ResolvedSettings) -> Result<String> {
    let mut digest = Sha256::new();
    digest.update(image_id(runner, settings)?);
    std::io::copy(&mut File::open(std::env::current_exe()?)?, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn check_paths(cfg: &WorkerConfig, state: &Path, settings: &ResolvedSettings) -> Result<()> {
    let mut paths =
        vec![("mailbox", cfg.mailbox.clone()), ("scratch", cfg.scratch.clone()), ("podly state", state.into())];
    paths.extend(cfg.shared_data.iter().map(|p| ("shared data", p.clone())));
    for option in &settings.all_opts {
        check_volume(option)?;
        // Jobs must not reach the mailbox or another job's files this way.
        if let Some(source) = host_source(option) {
            paths.push(("extra volume", source.canonicalize()?));
        }
    }
    for (i, (kind, path)) in paths.iter().enumerate() {
        for (other, second) in paths.iter().skip(i + 1) {
            ensure!(
                *kind == "extra volume" || *kind == "shared data" || !overlap(path, second),
                "overlapping worker paths: {kind} {} and {other} {}",
                path.display(),
                second.display()
            );
        }
    }
    Ok(())
}

/// The kernel holds this lock for as long as a worker process lives. Podman
/// can lose track of a running container, for example after `/run` was cleaned.
fn check_scratch_unused(scratch: &Path) -> Result<()> {
    let path = scratch.join(SCRATCH_LOCK);
    let Ok(file) = File::open(&path) else { return Ok(()) };
    let Err(TryLockError::WouldBlock) = file.try_lock() else { return Ok(()) };
    let inode = format!(":{}", file.metadata()?.ino());
    let locks = fs::read_to_string("/proc/locks").unwrap_or_default();
    let holder = locks.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.get(5).filter(|id| id.ends_with(&inode)).and(fields.get(4)).map(|pid| (*pid).to_owned())
    });
    let end = holder.map_or_else(|| "End it or reboot".into(), |pid| format!("End it with `kill {pid}`"));
    bail!(
        "a worker process still uses {}, although Podman does not show it running. {end}, then repeat this",
        scratch.display()
    )
}

/// All workers of a host share its CPUs, RAM and GPUs.
fn check_budget(runner: &dyn Podman, cfg: &WorkerConfig) -> Result<()> {
    let ids = runner.checked(
        &["ps", "--no-trunc", "--filter", "label=podly.kind=worker", "--format", "{{.ID}}"],
        "cannot list the workers on this machine",
    )?;
    let (mut cpus, mut ram) = (u64::from(cfg.cpus), cfg.ram_gb);
    for id in ids.nonempty_lines() {
        let Some(c) = Container::inspect(runner, &id)? else { continue };
        let node = c.label("podly.node").map_or("?", String::as_str);
        let number = |key| c.label(key).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        cpus = cpus.saturating_add(number("podly.cpus"));
        ram = ram.saturating_add(number("podly.ram_gb"));
        let gpus = c.label("podly.gpus").map_or("", String::as_str);
        if let Some(id) = cfg.gpu_ids.iter().find(|id| gpus.split(',').any(|g| g == id.to_string())) {
            bail!("GPU {id} is already used by worker `{node}`");
        }
        for (key, mine) in
            [("podly.scratch", [&cfg.mailbox, &cfg.scratch].as_slice()), ("podly.mailbox", [&cfg.scratch].as_slice())]
        {
            let Some(theirs) = c.label(key).map(PathBuf::from) else { continue };
            ensure!(
                mine.iter().all(|p| !overlap(p, &theirs)),
                "overlapping worker paths: {} is used by worker `{node}`",
                theirs.display()
            );
        }
    }
    ensure!(
        cpus <= u64::from(logical_cpus()) && ram <= mem_gb(),
        "the workers on this machine would need {cpus} CPUs and {ram}G RAM, but it has {} and {}G. Lower --cpus or --ram-gb",
        logical_cpus(),
        mem_gb()
    );
    Ok(())
}

/// Clean up after a container that has stopped. Repeat it after any failure.
pub(super) fn finish(runner: &dyn Podman, names: &SessionNames, name: &str, c: &Container) -> Result<()> {
    // Before anything calls its jobs crashed or removes its files.
    check_scratch_unused(Path::new(c.label("podly.scratch").context("missing scratch label")?))?;
    let mb = Mailbox::new(c.label("podly.mailbox").context("missing mailbox label")?);
    let instance = c.label("podly.instance").context("missing instance label")?;
    let record = || -> Result<()> {
        // An unmounted folder is empty and knows no workers.
        mb.database_id()?;
        match mb.last_worker(name)? {
            Some(w) if !w.retired && w.registration.execution.starts_with(instance) => retire(&mb, &w),
            _ => Ok(()),
        }
    };
    record().with_context(|| {
        format!(
            "worker `{name}` has stopped, but its mailbox {} is not usable. Its jobs show as running until you repeat this",
            mb.root().display()
        )
    })?;
    runner.checked(
        &["rm", "-f", &c.id],
        &format!("cannot remove the stopped container. Run `podman rm -f {}`, then repeat this", names.agent),
    )?;
    cleanup_session(runner, names, SessionOwner::Worker(name))
}

fn wait_online(runner: &dyn Podman, names: &SessionNames, mb: &Mailbox, name: &str, c: &Container) -> Result<()> {
    let instance = c.label("podly.instance").context("missing instance label")?;
    let start = Instant::now();
    loop {
        let now = Container::inspect(runner, &c.id)?.context("worker container disappeared")?;
        if !alive(&now) {
            let logs = runner.logs(&c.id);
            finish(runner, names, name, &now)?;
            bail!("worker `{name}` exited while starting.\n{logs}");
        }
        if let Ok(Some(node)) = mb.read_node_status(name)
            && node.instance_id.starts_with(instance)
        {
            match effective_node_state(&node) {
                "online" => return Ok(()),
                "draining" => bail!(
                    "worker `{name}` is draining. Wait for it with `podly worker stop --drain --wait`, or end its jobs now with `podly worker stop`. Then start it again"
                ),
                _ => {}
            }
        }
        ensure!(
            start.elapsed() < Duration::from_secs(60),
            "worker `{name}` runs, but has not reported to the mailbox. Check `podly worker logs --name {name}`"
        );
        thread::sleep(Duration::from_millis(200));
    }
}
