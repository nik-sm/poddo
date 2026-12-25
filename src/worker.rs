mod delivery;
mod leftovers;
mod nested;
pub(crate) mod supervisor;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
pub(crate) use leftovers::DIR as LEFTOVERS;

use crate::{
    mailbox::{
        Mailbox, NodeStatus, RuntimeInfo, TaskResources, TaskResult, TaskSpec, TaskStatus, TerminalStatus,
        drain_target, effective_node_state, generate_instance_id, join_u32, now_utc_rfc3339, should_claim,
    },
    runner::{Podman, statvfs_free_gb},
    scheduler::{Claim, Publication, Registration, Request, State, Verdict},
};

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub instance_prefix: Option<String>,
    /// Where a registered worker runs. None for a private unsandboxed test.
    pub binding: Option<String>,
    pub node: String,
    pub mailbox: PathBuf,
    pub scratch: PathBuf,
    pub scratch_gb: Option<u64>,
    pub shared_data: Option<PathBuf>,
    pub cpus: u32,
    pub ram_gb: u64,
    pub gpu_ids: Vec<u32>,
    pub gpu_model: Option<String>,
    pub tags: Vec<String>,
    pub poll_interval: Duration,
    /// Finish the running tasks, take no new ones, then stop.
    pub drain: Arc<AtomicBool>,
    pub heartbeat_interval: Duration,
    pub status_interval: Duration,
    pub sigkill_grace: Duration,
    pub descendant_grace: Duration,
    pub supervisor_exe: PathBuf,
    /// A simulated Podman runner has no rootless engine namespace.
    pub simulated_engine: bool,
}

impl WorkerConfig {
    fn resource_summary(&self) -> String {
        let Self { cpus, ram_gb, gpu_ids, tags, .. } = self;
        format!("cpus={cpus}, ram={ram_gb}G, gpus={}, tags=[{}]", gpu_ids.len(), tags.join(","))
    }

    pub fn with_defaults(node: String, mailbox: PathBuf, scratch: PathBuf) -> Self {
        Self {
            instance_prefix: None,
            binding: None,
            node,
            mailbox,
            scratch,
            scratch_gb: None,
            shared_data: None,
            cpus: 4,
            ram_gb: 16,
            gpu_ids: Vec::new(),
            gpu_model: None,
            tags: Vec::new(),
            poll_interval: Duration::from_secs(1),
            drain: Arc::default(),
            heartbeat_interval: Duration::from_secs(2),
            status_interval: Duration::from_secs(15),
            sigkill_grace: Duration::from_secs(15),
            descendant_grace: Duration::from_secs(30),
            supervisor_exe: PathBuf::from("/proc/self/exe"),
            simulated_engine: false,
        }
    }
}

struct WorkerState {
    cfg: Arc<WorkerConfig>,
    nested: Option<Arc<nested::Runtime>>,
    instance_id: String,
    heartbeat_seq: u64,
    usage: crate::usage::Sampler,
    leftovers: leftovers::Sweeper,
    draining: bool,
    data_lost: bool,
    active: BTreeMap<String, (TaskResources, Vec<u32>)>,
}

pub(crate) fn scratch_available(cap: Option<u64>, live: u64, reserved: u64) -> u64 {
    cap.unwrap_or(live).saturating_sub(reserved).min(live)
}

impl WorkerState {
    fn build_status(&self, state: &str) -> NodeStatus {
        let (mut used_cpus, mut used_ram, mut used_disk) = (0, 0, 0);
        let mut free_gpus: BTreeSet<_> = self.cfg.gpu_ids.iter().copied().collect();
        for (resources, assigned) in self.active.values() {
            used_cpus += resources.cpus;
            used_ram += resources.ram_gb;
            used_disk += resources.disk_gb;
            for gpu in assigned {
                free_gpus.remove(gpu);
            }
        }
        let live_free = statvfs_free_gb(&self.cfg.scratch).unwrap_or(0);
        NodeStatus {
            node: self.cfg.node.clone(),
            instance_id: self.instance_id.clone(),
            state: state.into(),
            heartbeat_seq: self.heartbeat_seq,
            heartbeat_utc: now_utc_rfc3339(),
            tags: self.cfg.tags.clone(),
            cpus_total: self.cfg.cpus,
            cpus_free: self.cfg.cpus.saturating_sub(used_cpus),
            ram_gb_total: self.cfg.ram_gb,
            ram_gb_free: self.cfg.ram_gb.saturating_sub(used_ram),
            gpus_total: u32::try_from(self.cfg.gpu_ids.len()).unwrap_or(u32::MAX),
            gpus_free: free_gpus.into_iter().collect(),
            gpu_model: self.cfg.gpu_model.clone(),
            scratch_total_gb: self.cfg.scratch_gb,
            scratch_free_gb: scratch_available(self.cfg.scratch_gb, live_free, used_disk),
            reclaimable_bytes: self.leftovers.bytes(),
            exclusive_task: self.active.iter().find(|(_, (r, _))| r.exclusive).map(|(id, _)| id.clone()),
            shared_data: self.cfg.shared_data.is_some(),
            nested_podman: self.nested.is_some(),
            nested_podman_blocked: self.nested.as_ref().is_some_and(|runtime| runtime.blocked()),
            nested_podman_task: self.active.iter().find(|(_, (r, _))| r.nested_podman).map(|(id, _)| id.clone()),
            data_lost: self.data_lost,
            draining: self.draining && state == "online",
            running_tasks: self.active.keys().cloned().collect(),
            ..NodeStatus::default()
        }
    }

    fn publish(&mut self, mailbox: &Mailbox, state: &str) -> Result<()> {
        self.heartbeat_seq += 1;
        let mut status = self.build_status(state);
        self.usage.sample(&mut status, &self.cfg.gpu_ids, &self.active);
        mailbox.write_node_status(&status)?;
        // Only charts need this.
        let _ = mailbox.write_load(&self.instance_id, self.usage.history());
        Ok(())
    }
}

/// Locked in the scratch folder for as long as its worker lives.
pub(crate) const SCRATCH_LOCK: &str = ".worker.lock";

impl WorkerConfig {
    pub(crate) fn registration(
        &self,
        execution: String,
        binding: String,
        after: Option<String>,
        nested: bool,
    ) -> Registration {
        Registration {
            name: self.node.clone(),
            execution,
            binding,
            after,
            cpus: self.cpus,
            ram_gb: self.ram_gb,
            scratch_gb: self.scratch_gb,
            devices: self.gpu_ids.iter().copied().collect(),
            tags: self.tags.iter().cloned().collect(),
            data: self.shared_data.is_some(),
            nested,
        }
    }

    fn check_resources(&self) -> Result<()> {
        if let Some(data) = &self.shared_data {
            ensure!(data.is_dir(), "data mount unavailable");
        }
        Ok(())
    }

    fn join(&self, mb: &Mailbox, execution: &str, nested: bool, stop: &AtomicBool) -> Result<bool> {
        let Some(binding) = &self.binding else {
            // Private test harness only. Nobody can prove that the last one died.
            mb.ensure_layout()?;
            let after = mb.last_worker(&self.node)?.map(|w| w.registration.execution);
            let grant = self.registration(execution.into(), generate_instance_id()?, after, nested);
            ensure!(mb.decide(&Request::Register(grant))? == Verdict::Recorded, "worker name reserved");
            return Ok(true);
        };
        let mut reported = false;
        while !stop.load(Ordering::Acquire) {
            // An earlier try can still win after an error. Then this finds it.
            let step = mb.last_worker(&self.node).and_then(|last| {
                if let Some(w) = &last
                    && w.registration.execution == execution
                {
                    return Ok(Some(!w.retired && !w.stopped));
                }
                if last.as_ref().is_some_and(|w| !w.retired) {
                    return Ok(Some(false));
                }
                let after = last.map(|w| w.registration.execution);
                let own = self.registration(execution.into(), binding.clone(), after, nested);
                mb.decide(&Request::Register(own)).map(|_| None)
            });
            match step {
                Ok(Some(joined)) => {
                    ensure!(joined, "the name `{}` belongs to another worker", self.node);
                    return Ok(true);
                }
                Ok(None) => continue,
                Err(e) if !reported => {
                    eprintln!("podly worker: cannot register yet, retrying: {e:#}");
                    reported = true;
                }
                Err(_) => {}
            }
            thread::sleep(Duration::from_millis(500));
        }
        Ok(false)
    }
}

pub fn run_worker(
    mut cfg: WorkerConfig,
    nested_runner: Option<Arc<dyn Podman>>,
    stop_flag: Arc<AtomicBool>,
) -> Result<()> {
    cfg.scratch = std::path::absolute(&cfg.scratch)?;
    let mailbox = Mailbox::new(&cfg.mailbox);
    let registered = cfg.instance_prefix.is_some();
    let instance_id = format!("{}{}", cfg.instance_prefix.take().unwrap_or_default(), generate_instance_id()?);
    if stop_flag.load(Ordering::Acquire) {
        return Ok(());
    }
    // Released by the kernel when this process ends, however it ends.
    let _scratch = if cfg.binding.is_some() {
        let file = File::options().create(true).truncate(false).write(true).open(cfg.scratch.join(SCRATCH_LOCK))?;
        file.try_lock().context("another worker still uses this scratch folder")?;
        // An intact mounted podly can still start with a damaged image layer
        // after a power loss. Check the task interpreter before registering.
        let status = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", "exit 0"])
            .env_remove("BASH_ENV")
            .status()
            .context("cannot run bash in the worker image. Check or rebuild the image")?;
        ensure!(status.success(), "bash startup failed in the worker image ({status})");
        Some(file)
    } else {
        None
    };
    let nested_runner = nested_runner.filter(|r| registered && r.available());
    if !cfg.join(&mailbox, &instance_id, nested_runner.is_some(), &stop_flag)? {
        return Ok(());
    }
    crate::mailbox::check_scratch(&cfg.scratch)?;
    cfg.check_resources()?;
    fs::create_dir_all(cfg.scratch.join("work"))?;
    let work =
        if cfg.binding.is_some() { cfg.scratch.join("work").join(&instance_id) } else { cfg.scratch.join("work") };
    if cfg.binding.is_some() {
        leftovers::adopt(&cfg.scratch);
        fs::create_dir(&work)?;
    }
    let logs = leftovers::logs(&cfg.scratch, &instance_id);
    fs::create_dir(&logs)?;
    let nested = nested_runner.and_then(|runner| match nested::Runtime::open(runner) {
        Ok(runtime) => Some(Arc::new(runtime)),
        Err(error) => {
            eprintln!("podly worker: nested Podman unavailable: {error:#}");
            None
        }
    });
    let mut st = WorkerState {
        cfg: Arc::new(cfg),
        nested,
        instance_id,
        heartbeat_seq: 0,
        usage: Default::default(),
        leftovers: Default::default(),
        draining: false,
        data_lost: false,
        active: BTreeMap::new(),
    };
    let (done_tx, done_rx) = mpsc::channel::<String>();
    let drain = st.cfg.drain.clone();
    let phase = || match () {
        () if stop_flag.load(Ordering::Relaxed) => "stopping",
        () if drain.load(Ordering::Relaxed) => "draining",
        () => "online",
    };
    let mut announced = false;
    let mut queue = Vec::new();
    // What each queued job needs. Its files are read only when it is claimed.
    let mut needs = BTreeMap::<String, TaskSpec>::new();
    // Initial heartbeat failure after acquiring the reservation is a
    // connectivity failure too. Preserve this execution and wait for access.
    while !stop_flag.load(Ordering::Relaxed) && st.publish(&mailbox, "online").is_err() {
        thread::sleep(st.cfg.heartbeat_interval);
    }
    // A pause or lost mount must not transfer authority.
    let mut last_hb = Instant::now();
    eprintln!("podly worker `{}` online ({})", st.cfg.node, st.cfg.resource_summary());

    while !stop_flag.load(Ordering::Relaxed) {
        let mut state_changed = false;
        while let Ok(task_id) = done_rx.try_recv() {
            state_changed |= st.active.remove(&task_id).is_some();
        }
        let leaving = drain.load(Ordering::Relaxed);
        if leaving && st.active.is_empty() {
            break;
        }
        if leaving && !announced {
            eprintln!("podly worker: draining. Takes no new jobs and stops after {} running", st.active.len());
            state_changed = true;
            announced = true;
        }

        if leaving {
            queue.clear();
        } else if let Ok(ids) = mailbox.list_queued_ids() {
            // After an error the last known queue stays. Every claim is checked anyway.
            queue = ids;
            let queued: BTreeSet<&String> = queue.iter().collect();
            needs.retain(|id, _| queued.contains(id));
            let _ = mailbox.view(|s| {
                for id in &queue {
                    if !needs.contains_key(id)
                        && let Some(task) = s.tasks().get(id)
                    {
                        needs.insert(id.clone(), TaskSpec::requirements(&task.submission));
                    }
                }
            });
        }
        // Somebody declared this worker dead, for example with `podly worker
        // stop --gone`. Its jobs count as crashed, so stop them and leave.
        if mailbox.given_up(&st.instance_id, st.cfg.poll_interval) {
            eprintln!("podly worker: `{}` was given up as dead, so it stops now", st.cfg.node);
            stop_flag.store(true, Ordering::Release);
            break;
        }
        let lost = st.cfg.check_resources().err();
        if st.data_lost != lost.is_some() {
            let text = lost.as_ref().map_or("data mount is back".into(), |e| format!("{e}, starting no jobs"));
            eprintln!("podly worker: {text}");
            st.data_lost = lost.is_some();
            state_changed = true;
        }

        let exclusive = |id: &String| needs.get(id).filter(|s| s.resources.exclusive);
        let mut online =
            if (!st.cfg.gpu_ids.is_empty() && !queue.is_empty()) || queue.iter().any(|id| exclusive(id).is_some()) {
                mailbox.list_nodes()
            } else {
                Vec::new()
            };
        online.retain(|n| effective_node_state(n) == "online");
        // Keep this machine free for an exclusive job, but only from jobs behind it.
        let reserved = queue
            .iter()
            .position(|id| exclusive(id).is_some_and(|s| drain_target(&online, s) == Some(st.cfg.node.as_str())));
        let was_draining = st.draining;
        st.draining = false;
        let mut cur = st.build_status("online");
        for (place, id) in queue.iter().enumerate() {
            st.draining = reserved.is_some_and(|r| place >= r);
            cur.draining = st.draining;
            if stop_flag.load(Ordering::Relaxed) || drain.load(Ordering::Relaxed) {
                break;
            }
            if !needs.get(id).is_some_and(|need| should_claim(&cur, &online, need)) {
                continue;
            }
            // A shared mount can show a job before its files.
            let Ok(Some(spec)) = mailbox.read_task_spec(id) else { continue };
            let Ok(Some(task)) = mailbox.task(id) else { continue };
            let claimed_utc = now_utc_rfc3339();
            let claim = Claim {
                id: task.submission.id,
                execution: st.instance_id.clone(),
                nonce: format!("{}@{claimed_utc}", generate_instance_id()?),
            };
            let decision = Request::Claim(claim.clone());
            let start = Instant::now();
            let (mut reported, mut sent) = (false, false);
            let claimed = loop {
                let outcome = mailbox.decide_checked(&decision, &mut sent, || {
                    !stop_flag.load(Ordering::Acquire)
                        && !drain.load(Ordering::Acquire)
                        && st.cfg.check_resources().is_ok()
                        && should_claim(&st.build_status("online"), &online, &spec)
                        && (!spec.resources.nested_podman || st.nested.as_ref().is_some_and(|n| n.preflight().is_ok()))
                });
                match outcome {
                    Ok(Verdict::Recorded) => break true,
                    Ok(_) => break false,
                    Err(e) if !reported => {
                        eprintln!("podly worker: claim for {id} unresolved, retrying: {e:#}");
                        reported = true;
                    }
                    _ => {}
                }
                thread::sleep(st.cfg.poll_interval);
            };
            if !claimed {
                continue;
            }
            needs.remove(id);
            let gpus = loop {
                if let Ok(Some(t)) = mailbox.task(id)
                    && t.claim.as_ref() == Some(&claim)
                {
                    ensure!(t.result.is_none(), "claim already closed");
                    break t.devices.into_iter().collect::<Vec<_>>();
                }
                thread::sleep(st.cfg.poll_interval);
            };
            let scratch_available = st.build_status("online").scratch_free_gb >= spec.resources.disk_gb;
            st.active.insert(id.clone(), (spec.resources.clone(), gpus.clone()));
            cur = st.build_status("online");
            state_changed = true;

            let status = TaskStatus {
                task_id: id.clone(),
                node: st.cfg.node.clone(),
                instance_id: st.instance_id.clone(),
                started_utc: claimed_utc,
                gpus_assigned: gpus,
                ..TaskStatus::default()
            };
            let selection = generate_instance_id()?;
            let task_dir = mailbox.root().join("delivery").join(&selection);
            let task = TaskRun {
                mailbox: mailbox.clone(),
                cfg: st.cfg.clone(),
                nested: if spec.resources.nested_podman { st.nested.clone() } else { None },
                spec,
                stop: stop_flag.clone(),
                stdout: logs.join(format!("{id}.stdout")),
                stderr: logs.join(format!("{id}.stderr")),
                selection,
                claim,
                started: false,
                scratch_available,
                work_dir: work.join(id),
                task_dir,
                status,
            };
            let (tx, id) = (done_tx.clone(), id.clone());
            thread::spawn(move || {
                if let Err(error) = task.execute(start) {
                    // Retain this task in active. Even shutdown must leave the
                    // execution reserved if the supervisor lost its evidence.
                    eprintln!("podly worker: cleanup unconfirmed for {id}: {error:#}. Keeping its reservation.");
                    return;
                }
                let _ = tx.send(id);
            });
        }

        st.leftovers.poll(&mailbox, &st.cfg.scratch, st.cfg.status_interval);
        st.draining = reserved.and_then(|r| queue.get(r)).is_some_and(|id| needs.contains_key(id));
        state_changed |= st.draining != was_draining;
        if state_changed || last_hb.elapsed() >= st.cfg.heartbeat_interval {
            let _ = st.publish(&mailbox, phase());
            last_hb = Instant::now();
        }
        thread::sleep(st.cfg.poll_interval);
    }

    // Each task observes the stop flag and reaps its child before reporting completion.
    let _ = st.publish(&mailbox, "stopping");
    let stop = Request::Stop(st.instance_id.clone());
    while !matches!(mailbox.decide(&stop), Ok(Verdict::Recorded | Verdict::Excluded)) {
        thread::sleep(st.cfg.poll_interval);
    }
    drop(done_tx);
    while !st.active.is_empty() {
        match done_rx.recv_timeout(st.cfg.heartbeat_interval) {
            Ok(id) => {
                st.active.remove(&id);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = st.publish(&mailbox, phase());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("job completion unknown. Keeping execution {}", st.instance_id);
            }
        }
    }
    st.publish(&mailbox, "offline")?;
    // Only a later command on this machine can tell that this process ended.
    let _ = fs::remove_dir(logs);
    eprintln!("podly worker `{}` offline", st.cfg.node);
    Ok(())
}

/// The last 64 KB of a log.
fn read_tail(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(64 * 1024)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn is_full(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};
    error.downcast_ref::<std::io::Error>().is_some_and(|e| matches!(e.kind(), StorageFull | QuotaExceeded))
}

fn read_tail_lines(path: &Path, max_lines: usize) -> String {
    let buf = read_tail(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().rev().take(max_lines).collect();
    lines.reverse();
    lines.join("\n")
}

/// Delete a job's folder, including directories that it left read-only.
fn remove_workspace(work: &Path) -> std::io::Result<()> {
    let first = fs::remove_dir_all(work);
    if !first.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) {
        return first;
    }
    let mut pending = vec![work.to_owned()];
    while let Some(dir) = pending.pop() {
        // Never follow a link out of the folder.
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() {
            continue;
        }
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode | 0o700))?;
        }
        for entry in fs::read_dir(dir)? {
            pending.push(entry?.path());
        }
    }
    fs::remove_dir_all(work)
}

fn exit_message(code: Option<i32>, signal: Option<i32>) -> String {
    let killed = "often for using too much memory";
    match (code, signal) {
        (_, Some(libc::SIGKILL)) => format!("the script was killed (signal 9), {killed}"),
        (_, Some(n)) => format!("the script was ended by signal {n}"),
        (Some(137), _) => format!("the script exited with code 137: a command was killed, {killed}"),
        (Some(n @ 129..=192), _) => {
            format!("the script exited with code {n}: a command was ended by signal {}", n - 128)
        }
        (code, _) => format!("the script exited with code {}", code.unwrap_or(-1)),
    }
}

struct TaskRun {
    stop: Arc<AtomicBool>,
    mailbox: Mailbox,
    cfg: Arc<WorkerConfig>,
    spec: TaskSpec,
    nested: Option<Arc<nested::Runtime>>,
    claim: Claim,
    selection: String,
    started: bool,
    scratch_available: bool,
    task_dir: PathBuf,
    work_dir: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
    status: TaskStatus,
}

impl TaskRun {
    fn spawn(&self, start: Instant, check: &mut impl FnMut() -> Result<()>) -> Result<Child> {
        let log = |path: &Path| File::create(path).with_context(|| format!("create {}", path.display()));
        let mut cmd = supervisor::command(&self.cfg, self.nested.is_some())?;
        cmd.current_dir(&self.work_dir)
            .stderr(log(&self.stderr)?)
            .env("PODLY_TASK_ID", &self.status.task_id)
            .env("PODLY_CPUS", self.spec.resources.cpus.to_string())
            .env("PODLY_RAM_GB", self.spec.resources.ram_gb.to_string())
            .env("TMPDIR", if self.cfg.binding.is_some() { "/tmp".into() } else { self.work_dir.join("tmp") });
        // A global CDI option can expose devices even on a CPU-only
        // worker. Default every zero-GPU assignment to an empty mask.
        cmd.env("CUDA_VISIBLE_DEVICES", join_u32(&self.status.gpus_assigned));
        // Number GPUs as nvidia-smi does. CUDA would otherwise put the
        // fastest first, and a job could use a GPU assigned to another.
        cmd.env("CUDA_DEVICE_ORDER", "PCI_BUS_ID");
        let left = Duration::from_secs(self.spec.time_limit_sec).saturating_sub(start.elapsed());
        let deadline = supervisor::monotonic()?.saturating_add(left);
        let nested = self.nested.is_some();
        supervisor::spawn(&self.cfg, nested, &mut cmd, &self.stdout, &self.spec.env, deadline, check)
    }

    fn stage(&self, check: &mut impl FnMut() -> Result<()>) -> Result<()> {
        let Self { work_dir, cfg, spec, status, .. } = self;
        for sub in ["input", "output", "tmp", "data"] {
            fs::create_dir_all(work_dir.join(sub))?;
        }
        let bundle = self.mailbox.bundle_dir(&spec.task_id)?;
        crate::mailbox::inputs::stage(&bundle, work_dir, check)?;
        ensure!(fs::read(work_dir.join("task.json"))? == serde_json::to_vec_pretty(spec)?, "staged task changed");
        crate::mailbox::atomic_write_json(
            &work_dir.join("runtime.json"),
            &RuntimeInfo {
                task_id: status.task_id.clone(),
                node: cfg.node.clone(),
                cpus: spec.resources.cpus,
                ram_gb: spec.resources.ram_gb,
                gpus: status.gpus_assigned.clone(),
                exclusive: spec.resources.exclusive,
                started_utc: status.started_utc.clone(),
            },
        )?;
        if !spec.shared_data.is_empty() {
            let Some(ref sd_root) = cfg.shared_data else {
                bail!("job requested shared_data, but worker has no --shared-data directory configured");
            };
            crate::mailbox::inputs::stage_data(sd_root, work_dir, &spec.shared_data, check)?;
        }
        Ok(())
    }

    fn publish(&mut self, phase: &str, elapsed: Option<Duration>) {
        self.mirror_logs();
        let st = &mut self.status;
        st.phase = phase.into();
        st.delivery = self.task_dir.file_name().map(|name| name.to_string_lossy().into_owned());
        st.updated_utc = now_utc_rfc3339();
        st.elapsed_sec = elapsed.unwrap_or_default().as_secs();
        // Other phases get another update or a result. This diagnostic is
        // the only way waiters can tell that a live worker lost its helper.
        while let Err(error) = self.mailbox.write_task_status(st) {
            if phase != "cleanup_unconfirmed" || self.stop.load(Ordering::Relaxed) {
                break;
            }
            eprintln!("podly worker: cannot report unresolved cleanup for {}: {error:#}", st.task_id);
            thread::sleep(Duration::from_secs(1));
        }
    }

    // Children inherit only local streams. Live copies are advisory.
    fn mirror_logs(&self) {
        if let Ok(dir) = self.mailbox.live_dir(&self.status.task_id) {
            for (path, name) in [(&self.stdout, "stdout.log"), (&self.stderr, "stderr.log")] {
                if let Ok(mut file) = File::open(path)
                    && let Ok(mut dest) = File::options().create(true).truncate(false).write(true).open(dir.join(name))
                    && let Ok(meta) = dest.metadata()
                    && file.seek(SeekFrom::Start(meta.len())).is_ok()
                    && dest.seek(SeekFrom::Start(meta.len())).is_ok()
                {
                    let _ = std::io::copy(&mut file.take(1024 * 1024), &mut dest);
                }
            }
        }
    }
    // All tasks of a worker share one lookup per poll interval.
    fn canceled(&self) -> bool {
        let canceled = |s: &State| s.tasks().get(&self.status.task_id).is_some_and(|t| t.canceled);
        self.mailbox.view_recent(self.cfg.poll_interval, canceled).unwrap_or_default()
    }

    fn stop_reason(&self, start: Instant) -> Option<(TerminalStatus, String)> {
        // The mailbox lookup can block through a shutdown signal.
        let canceled = !self.stop.load(Ordering::Relaxed) && self.canceled();
        self.interruption(start, canceled)
    }

    fn wall_limit(&self) -> (TerminalStatus, String) {
        (TerminalStatus::TimedOut, format!("exceeded the time limit ({}s)", self.spec.time_limit_sec))
    }

    fn interruption(&self, start: Instant, canceled: bool) -> Option<(TerminalStatus, String)> {
        if self.stop.load(Ordering::Acquire) {
            Some((TerminalStatus::Canceled, "worker stopped".into()))
        } else if canceled {
            Some((TerminalStatus::Canceled, "canceled by user".into()))
        } else if start.elapsed() >= Duration::from_secs(self.spec.time_limit_sec) {
            Some(self.wall_limit())
        } else {
            None
        }
    }

    /// Wait for the end. True if podly stopped the job, false if the script ended by itself.
    fn monitor(&mut self, child: &mut Child, wall_start: Instant, result: &mut TaskResult) -> Result<bool> {
        let mut last_status = Instant::now();
        let mut stopped = None;
        let status = loop {
            if stopped.is_none()
                && let Some(reason) = self.stop_reason(wall_start)
            {
                if reason.0 == TerminalStatus::Canceled {
                    result.cancel_observed_utc = Some(now_utc_rfc3339());
                }
                stopped = Some(reason);
                drop(child.stdin.take());
            }
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if last_status.elapsed() >= self.cfg.status_interval.min(Duration::from_secs(1)) {
                self.publish("running", Some(wall_start.elapsed()));
                last_status = Instant::now();
            }
            thread::sleep(Duration::from_millis(50));
        };

        let (code, signal, exceeded_grace) = match supervisor::report(child, status)? {
            supervisor::Report::Exited { code, signal, exceeded_grace, timed_out, lost_output } => {
                result.output_error = lost_output.map(|e| format!("part of the job's output is missing: {e}"));
                stopped = stopped.or_else(|| timed_out.then(|| self.wall_limit()));
                (code, signal, exceeded_grace)
            }
            supervisor::Report::LaunchFailed(error) => {
                let (status, message) = stopped.unwrap_or((TerminalStatus::Failed, error));
                result.status = status;
                result.error = Some(message);
                return Ok(false);
            }
        };

        self.started = true;
        if let Some(runtime) = &self.nested {
            runtime.finish()?;
            stopped = stopped.or_else(|| self.stop_reason(wall_start));
        }
        result.exit_code = code;
        if let Some((reason, message)) = stopped {
            result.status = reason;
            result.error = Some(message);
            return Ok(true);
        }
        if exceeded_grace {
            let grace = self.cfg.descendant_grace.as_secs();
            result.warnings.push(format!(
                "processes were still running {grace}s after the script ended and were stopped. Files they were writing may be incomplete"
            ));
        }
        if code != Some(0) {
            result.error = Some(exit_message(code, signal));
        } else if result.output_error.is_some() {
            result.error.clone_from(&result.output_error);
        } else {
            result.status = TerminalStatus::Succeeded;
        }
        Ok(false)
    }

    fn launch(&mut self, start: Instant, result: &mut TaskResult) -> Result<Child> {
        let mut check = || {
            if let Some((status, message)) = self.stop_reason(start) {
                result.status = status;
                bail!("{message}");
            }
            Ok(())
        };
        check()?;
        ensure!(self.scratch_available, "insufficient live scratch after claim");
        self.cfg.check_resources()?;
        // Limit mailbox traffic when staging a tree with many small files.
        let mut last = Instant::now();
        self.stage(&mut || {
            if last.elapsed() >= Duration::from_millis(50) {
                check()?;
                last = Instant::now();
            }
            Ok(())
        })
        .context("staging failed")?;
        check()?;
        if self.spec.resources.nested_podman {
            let runtime = self.nested.as_ref().context("no nested Podman runtime")?;
            runtime.prepare(&self.work_dir, &self.claim)?;
            check()?;
        }
        self.cfg.check_resources()?;
        let permit = Request::Authorize(self.claim.clone());
        loop {
            check()?;
            match self.mailbox.decide(&permit) {
                Ok(Verdict::Recorded) => break,
                Ok(Verdict::Excluded) => {
                    check()?;
                    result.status = TerminalStatus::Canceled;
                    bail!("authorization excluded")
                }
                _ => thread::sleep(self.cfg.poll_interval),
            }
        }
        self.cfg.check_resources()?;
        if let Some(nested) = &self.nested {
            nested.preflight()?;
        }
        // A receipt alone never starts a job. Require a positive view at
        // each handoff check, including after writing the inert request.
        let mut before_send = || loop {
            let task = self.mailbox.task(&self.spec.task_id).ok().flatten();
            if let Some((status, message)) = self.interruption(start, task.as_ref().is_some_and(|t| t.canceled)) {
                result.status = status;
                bail!("{message}");
            }
            if let Some(t) = task
                && t.claim.as_ref() == Some(&self.claim)
                && t.authorized
                && t.result.is_none()
            {
                return Ok(());
            }
            thread::sleep(self.cfg.poll_interval);
        };
        before_send()?;
        let child = self.spawn(start, &mut before_send)?;
        self.publish("running", Some(start.elapsed()));
        Ok(child)
    }

    fn execute(mut self, start: Instant) -> Result<()> {
        self.publish("staging", None);
        while let Err(e) = fs::create_dir(&self.task_dir) {
            eprintln!("podly worker: delivery allocation unresolved: {e}");
            self.selection = generate_instance_id()?;
            self.task_dir = self.mailbox.root().join("delivery").join(&self.selection);
            thread::sleep(self.cfg.poll_interval);
        }
        let id = self.status.task_id.clone();
        let mut result = TaskResult::new(id, self.spec.name.clone(), self.cfg.node.clone(), TerminalStatus::Failed);
        // IDs are unique only within a mailbox. Never clear another run's scratch.
        let created = fs::create_dir(&self.work_dir)
            .with_context(|| format!("cannot create job workspace {}", self.work_dir.display()));
        let mut keep_work = created.is_err();
        match created.and_then(|()| self.launch(start, &mut result)) {
            Ok(mut child) => {
                let stopped = self.monitor(&mut child, start, &mut result).inspect_err(|_| {
                    self.publish("cleanup_unconfirmed", Some(start.elapsed()));
                })?;
                // A script that ended by itself gets its outputs copied, whatever
                // its exit code. After a stop they wait here for whoever needs them.
                if stopped {
                    keep_work = true;
                    self.keep_folder(&mut result);
                } else if let Err(e) = {
                    self.publish("finishing", Some(start.elapsed()));
                    self.collect_outputs(start, &mut result)
                } {
                    if e.is::<delivery::Unconfirmed>() {
                        self.publish("cleanup_unconfirmed", Some(start.elapsed()));
                        return Err(e);
                    }
                    keep_work = true;
                    self.keep_folder(&mut result);
                    result.output_error = Some(format!("{e:#}"));
                    eprintln!("podly worker: {}: {e:#}", result.task_id);
                    if result.status.is_ok() {
                        result.status = TerminalStatus::Failed;
                        result.error = Some(format!("{e:#}"));
                    }
                }
            }
            Err(e) => {
                if e.is::<supervisor::HandoffUnconfirmed>() {
                    self.publish("cleanup_unconfirmed", Some(start.elapsed()));
                    return Err(e);
                }
                result.error = Some(format!("{e:#}"));
            }
        }
        result.started_utc = self.status.started_utc.clone();
        result.gpus_assigned = self.status.gpus_assigned.clone();
        result.stdout_tail = read_tail_lines(&self.stdout, 20);
        result.stderr_tail = read_tail_lines(&self.stderr, 20);
        if result.status == TerminalStatus::Canceled && result.cancel_observed_utc.is_none() {
            result.cancel_observed_utc = Some(now_utc_rfc3339());
        }
        result.elapsed_sec = start.elapsed().as_secs();
        result.submitted_utc = self.spec.submitted_utc.clone();
        result.finished_utc = now_utc_rfc3339();
        self.publish("publishing", Some(start.elapsed()));
        // Freeze once. Failed metadata writes never target the next selection.
        let mut full = 0;
        let selection = loop {
            match self.seal_result(&result, full > 1) {
                Ok(selection) => break selection,
                Err(e) if is_full(&e) && full < 2 => {
                    full += 1;
                    if full == 1 {
                        // The copies made while it ran take as much space again.
                        self.drop_live_logs();
                        continue;
                    }
                    let why = result.output_error.take().unwrap_or_else(|| "the mailbox is full".into());
                    let error = format!(
                        "{why}. Only the end of the log was saved. All of it is in {} and .stderr",
                        self.stdout.display()
                    );
                    if result.status.is_ok() {
                        result.status = TerminalStatus::Failed;
                        result.error = Some(error.clone());
                    }
                    result.output_error = Some(error);
                }
                Err(e) => {
                    eprintln!("podly worker: sealing result: {e:#}");
                    thread::sleep(Duration::from_secs(1));
                }
            }
        };
        let publication = Request::Publish(Publication {
            claim: self.claim.clone(),
            status: result.status.scheduled()?,
            started: self.started,
            selection,
            delivery_complete: self.started && result.output_error.is_none() && result.local_artifacts_dir.is_none(),
        });
        loop {
            match self.mailbox.decide(&publication) {
                Ok(Verdict::Recorded) => break,
                Ok(Verdict::Excluded) => {
                    let given_up = self.mailbox.given_up(&self.claim.execution, self.cfg.poll_interval);
                    ensure!(given_up, "publication excluded; preserving workspace");
                    // The job counts as crashed. Keep its folder and log, as after a crash.
                    if !keep_work {
                        self.keep_folder(&mut result);
                    }
                    eprintln!("podly worker: {} stays crashed, because this worker was given up", result.task_id);
                    return Ok(());
                }
                answer => {
                    eprintln!("podly worker: publication unresolved: {answer:?}");
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }
        if !keep_work && let Err(e) = remove_workspace(&self.work_dir) {
            eprintln!("podly worker: cannot remove job workspace {}: {e}", self.work_dir.display());
        }
        if full < 2 {
            for log in [&self.stdout, &self.stderr] {
                let _ = fs::remove_file(log);
            }
        }
        Ok(())
    }

    fn keep_folder(&self, result: &mut TaskResult) {
        let folder = leftovers::keep(&self.cfg.scratch, &self.status.task_id, &self.work_dir);
        result.local_artifacts_dir = Some(folder.display().to_string());
    }

    fn drop_live_logs(&self) {
        if let Ok(dir) = self.mailbox.live_dir(&self.status.task_id) {
            for name in ["stdout.log", "stderr.log"] {
                let _ = fs::remove_file(dir.join(name));
            }
        }
    }

    fn seal_result(&self, result: &TaskResult, shorten: bool) -> Result<String> {
        let metadata = generate_instance_id()?;
        let dir = self.task_dir.join(&metadata);
        fs::create_dir(&dir)?;
        if let Err(e) = self.seal_files(&dir, result, shorten) {
            // This name was never published. The caller tries a fresh one.
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
        Ok(format!("{}:{metadata}", self.selection))
    }

    fn seal_files(&self, dir: &Path, result: &TaskResult, shorten: bool) -> Result<()> {
        let mut buf = vec![0; 128 * 1024];
        for (path, name) in [(&self.stdout, "stdout.log"), (&self.stderr, "stderr.log")] {
            if shorten {
                crate::mailbox::inputs::seal_bytes(&dir.join(name), &read_tail(path).unwrap_or_default())?;
            } else if path.try_exists()? {
                crate::mailbox::inputs::seal_copy(path, &dir.join(name), &mut buf, &mut || Ok(()))?;
            } else {
                ensure!(!self.started, "missing job stream {name}");
                crate::mailbox::inputs::seal_bytes(&dir.join(name), b"")?;
            }
        }
        crate::mailbox::inputs::seal_bytes(&dir.join("result.json"), &serde_json::to_vec_pretty(result)?)
    }
}
