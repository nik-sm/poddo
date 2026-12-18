use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::{
    mailbox::{
        Mailbox, NodeStatus, RuntimeInfo, TaskResources, TaskResult, TaskSpec, TaskStatus, TaskTimeouts,
        TerminalStatus, atomic_write_json, copy_path_recursive, cpu_node_can_claim_now, ensure_within_root,
        generate_instance_id, join_u32, node_can_claim_now, node_matches_static, now_utc_rfc3339, read_json,
        validate_task_spec,
    },
    runner::{ArgList, Podman, load_1m, mem_gb, statvfs_free_gb},
};

#[derive(Debug, Clone)]
pub struct WorkerConfig {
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
    pub heartbeat_interval: Duration,
    pub status_interval: Duration,
    pub sigkill_grace: Duration,
    pub takeover_wait: Duration,
    pub force_takeover: bool,
}

impl WorkerConfig {
    pub(crate) fn resource_summary(&self) -> String {
        let Self { cpus, ram_gb, gpu_ids, tags, .. } = self;
        format!("cpus={cpus}, ram={ram_gb}G, gpus={}, tags=[{}]", gpu_ids.len(), tags.join(","))
    }

    pub fn with_defaults(node: String, mailbox: PathBuf, scratch: PathBuf) -> Self {
        Self {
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
            heartbeat_interval: Duration::from_secs(15),
            status_interval: Duration::from_secs(15),
            sigkill_grace: Duration::from_secs(15),
            takeover_wait: Duration::from_secs(18),
            force_takeover: false,
        }
    }
}

fn cleanup_nested_containers(runner: &dyn Podman, task_id: &str) {
    if !runner.available() {
        return;
    }
    let filter = format!("label=poddo.task={task_id}");
    let Ok(out) = runner.output_with_timeout(&["ps", "-aq", "--filter", &filter], Duration::from_secs(30)) else {
        return;
    };
    if !out.success() {
        return;
    }
    let ids = out.nonempty_lines();
    if !ids.is_empty() {
        let mut args = ArgList::new();
        args.extend_str(["rm", "-f"]).extend_str(ids);
        let _ = runner.output_with_timeout(&args.refs(), Duration::from_secs(30));
    }
}

struct WorkerState {
    cfg: Arc<WorkerConfig>,
    instance_id: String,
    heartbeat_seq: u64,
    active: BTreeMap<String, (TaskResources, Vec<u32>)>,
    spec_cache: BTreeMap<String, Option<TaskSpec>>,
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
        let scratch_free_gb = match self.cfg.scratch_gb {
            Some(cap) => live_free.min(cap.saturating_sub(used_disk)),
            None => live_free.saturating_sub(used_disk),
        };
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
            ram_gb_avail_live: mem_gb().1,
            gpus_total: u32::try_from(self.cfg.gpu_ids.len()).unwrap_or(u32::MAX),
            gpus_free: free_gpus.into_iter().collect(),
            gpu_model: self.cfg.gpu_model.clone(),
            scratch_total_gb: self.cfg.scratch_gb,
            scratch_free_gb,
            load_1m: load_1m(),
            exclusive_task: self.active.iter().find(|(_, (r, _))| r.exclusive).map(|(id, _)| id.clone()),
            running_tasks: self.active.keys().cloned().collect(),
        }
    }

    fn publish(&mut self, mailbox: &Mailbox, state: &str) -> Result<()> {
        self.heartbeat_seq += 1;
        mailbox.write_node_status(&self.build_status(state))
    }
}

fn check_duplicate_worker(
    mailbox: &Mailbox,
    cfg: &WorkerConfig,
    instance_id: &str,
    stop_flag: &AtomicBool,
) -> Result<()> {
    if cfg.force_takeover {
        return Ok(());
    }
    let Some(existing) = mailbox.read_node_status(&cfg.node)? else {
        return Ok(());
    };
    if existing.state != "online" || existing.instance_id == instance_id {
        return Ok(());
    }
    let first_seq = existing.heartbeat_seq;
    let deadline = Instant::now() + cfg.takeover_wait;
    while Instant::now() < deadline && !stop_flag.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(250).min(cfg.poll_interval));
        match mailbox.read_node_status(&cfg.node)? {
            Some(cur) if cur.state == "online" && cur.heartbeat_seq != first_seq => {
                bail!(
                    "worker `{}` is already active (instance {}); stop it first or pass --force",
                    cfg.node,
                    cur.instance_id
                );
            }
            Some(cur) if cur.state == "online" => {}
            _ => break,
        }
    }
    Ok(())
}

pub fn run_worker(
    mut cfg: WorkerConfig,
    nested_runner: Option<Arc<dyn Podman>>,
    stop_flag: Arc<AtomicBool>,
) -> Result<()> {
    // Tasks change cwd, so TMPDIR and cached data symlinks need an absolute scratch root.
    cfg.scratch = std::path::absolute(&cfg.scratch)?;
    let mailbox = Mailbox::new(&cfg.mailbox);
    mailbox.ensure_layout()?;
    for sub in ["work", "cache/.locks", "artifacts"] {
        fs::create_dir_all(cfg.scratch.join(sub))?;
    }

    let instance_id = generate_instance_id();
    check_duplicate_worker(&mailbox, &cfg, &instance_id, &stop_flag)?;
    recover_orphaned_tasks(&mailbox, &cfg.node, &instance_id)?;

    let mut st = WorkerState {
        cfg: Arc::new(cfg),
        instance_id,
        heartbeat_seq: 0,
        active: BTreeMap::new(),
        spec_cache: BTreeMap::new(),
    };
    let (done_tx, done_rx) = mpsc::channel::<String>();
    st.publish(&mailbox, "online")?;
    let mut last_hb = Instant::now();
    eprintln!("poddo worker `{}` online ({})", st.cfg.node, st.cfg.resource_summary());

    while !stop_flag.load(Ordering::Relaxed) {
        let mut state_changed = false;
        while let Ok(task_id) = done_rx.try_recv() {
            state_changed |= st.active.remove(&task_id).is_some();
        }

        let queued_ids = mailbox.list_queued_ids();
        // Mailbox IDs are sorted. Retain cached specs only while still queued.
        st.spec_cache.retain(|id, _| queued_ids.binary_search(id).is_ok());
        for id in &queued_ids {
            st.spec_cache.entry(id.clone()).or_insert_with(|| {
                read_json::<TaskSpec>(&mailbox.queued_task_dir(id).join("task.json"))
                    .ok()
                    .filter(|s| validate_task_spec(s).is_ok())
            });
        }

        let mut cur = st.build_status("online");
        let cluster_nodes =
            if cur.gpus_total > 0 && !queued_ids.is_empty() { mailbox.list_nodes() } else { Vec::new() };
        let exclusive_waiting =
            st.spec_cache.values().flatten().any(|s| s.resources.exclusive && node_matches_static(&cur, s).is_ok());

        for id in queued_ids {
            let Some(Some(spec)) = st.spec_cache.get(&id) else {
                continue;
            };
            if (exclusive_waiting && !spec.resources.exclusive) || !node_can_claim_now(&cur, spec) {
                continue;
            }
            // Prefer CPU-only nodes for untargeted 0-GPU jobs; spill onto GPU nodes when busy.
            if cur.gpus_total > 0
                && spec.target_node.is_none()
                && spec.resources.gpus == 0
                && cpu_node_can_claim_now(&cluster_nodes, spec)
            {
                continue;
            }
            let claimed = match mailbox.try_claim(&id) {
                Ok(claimed) => claimed,
                Err(e) => {
                    eprintln!("poddo worker: claim error for {id}: {e}");
                    continue;
                }
            };
            let Some(Some(spec)) = st.spec_cache.remove(&id) else { continue };
            if !claimed {
                continue;
            }
            let requested = usize::try_from(spec.resources.gpus).unwrap_or(usize::MAX);
            let gpus: Vec<_> = cur.gpus_free.into_iter().take(requested).collect();
            st.active.insert(id.clone(), (spec.resources.clone(), gpus.clone()));
            cur = st.build_status("online");
            state_changed = true;

            let status = TaskStatus {
                task_id: id.clone(),
                node: st.cfg.node.clone(),
                instance_id: st.instance_id.clone(),
                heartbeat_seq: 1,
                gpus_assigned: gpus,
                ..TaskStatus::default()
            };
            let task_dir = mailbox.task_dir(&id);
            let task = TaskRun {
                mailbox: mailbox.clone(),
                cfg: st.cfg.clone(),
                spec,
                nested_runner: nested_runner.clone(),
                stdout: task_dir.join("stdout.log"),
                stderr: task_dir.join("stderr.log"),
                work_dir: st.cfg.scratch.join("work").join(&id),
                task_dir,
                status,
            };
            let tx = done_tx.clone();
            thread::spawn(move || {
                task.execute();
                let _ = tx.send(id);
            });
        }

        if state_changed || last_hb.elapsed() >= st.cfg.heartbeat_interval {
            let _ = st.publish(&mailbox, "online");
            last_hb = Instant::now();
        }
        thread::sleep(st.cfg.poll_interval);
    }

    let drain_deadline = Instant::now() + Duration::from_secs(5);
    while !st.active.is_empty() && Instant::now() < drain_deadline {
        if let Ok(task_id) = done_rx.recv_timeout(Duration::from_millis(100)) {
            st.active.remove(&task_id);
        }
    }
    let _ = st.publish(&mailbox, "offline");
    eprintln!("poddo worker `{}` offline", st.cfg.node);
    Ok(())
}

pub fn recover_orphaned_tasks(mailbox: &Mailbox, node: &str, new_instance_id: &str) -> Result<usize> {
    let mut recovered = 0;
    for id in mailbox.list_task_ids() {
        if mailbox.read_task_result(&id)?.is_some() {
            continue;
        }
        let Some(st) = mailbox.read_task_status(&id)? else {
            continue;
        };
        if st.node == node && st.instance_id != new_instance_id {
            let spec = mailbox.read_task_spec(&id)?;
            let name = spec.as_ref().map_or_else(|| id.clone(), |s| s.name.clone());
            let submitted_utc = spec.as_ref().map_or_else(|| st.started_utc.clone(), |s| s.submitted_utc.clone());
            let result = TaskResult {
                submitted_utc,
                started_utc: st.started_utc,
                error: Some(format!(
                    "worker `{node}` restarted; previous instance {} died before task completed",
                    st.instance_id
                )),
                wall_sec: st.elapsed_sec,
                gpus_assigned: st.gpus_assigned,
                stdout_tail: st.stdout_tail,
                stderr_tail: st.stderr_tail,
                ..TaskResult::new(id, name, node.into(), TerminalStatus::WorkerCrashed)
            };
            mailbox.write_task_result(&result)?;
            recovered += 1;
        }
    }
    Ok(recovered)
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct CacheMeta {
    source_size: u64,
    source_mtime_sec: u64,
}

fn tree_size_and_mtime(path: &Path) -> Result<CacheMeta> {
    let (mut total, mut latest) = (0u64, 0u64);
    for entry in WalkDir::new(path).follow_links(true) {
        let meta = entry?.metadata()?;
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        latest = latest.max(mtime);
        if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(CacheMeta { source_size: total, source_mtime_sec: latest })
}

fn set_mode_recursive(path: &Path, writable: bool) {
    for entry in WalkDir::new(path).contents_first(!writable).into_iter().flatten() {
        if entry.file_type().is_symlink() {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let cur = meta.permissions().mode();
            let next = if writable { cur | if meta.is_dir() { 0o700 } else { 0o600 } } else { cur & !0o222 };
            let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(next));
        }
    }
}

fn remove_path_force(path: &Path) {
    if path.exists() {
        set_mode_recursive(path, true);
        let _ = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    }
}

fn stage_shared_data_item(shared_root: &Path, cache_root: &Path, work_data_dir: &Path, rel: &str) -> Result<()> {
    let clean_rel = rel.trim_end_matches('/');
    let link_path = work_data_dir.join(clean_rel);
    if link_path.exists() {
        return Ok(());
    }
    let src = shared_root.join(clean_rel);
    if !src.exists() {
        bail!("shared_data entry `{rel}` not found under {}", shared_root.display());
    }
    let source = tree_size_and_mtime(&src).with_context(|| format!("inspect shared_data {}", src.display()))?;

    let slot_key = format!("{:08x}", crc32fast::hash(clean_rel.as_bytes()));
    let lock_dir = cache_root.join(".locks");
    fs::create_dir_all(&lock_dir)?;
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_dir.join(format!("{slot_key}.lock")))?;
    lock_file.lock().context("acquire local cache lock")?;

    let slot_dir = cache_root.join("entries").join(&slot_key);
    let payload_dir = slot_dir.join("payload");
    let base_name = Path::new(clean_rel).file_name().and_then(|s| s.to_str()).unwrap_or("data");
    let dst = payload_dir.join(base_name);
    let meta_path = slot_dir.join("meta.json");
    if !dst.exists() || read_json::<CacheMeta>(&meta_path).ok().as_ref() != Some(&source) {
        let free_gb = statvfs_free_gb(cache_root).unwrap_or(0);
        let need_gb = source.source_size / (1024 * 1024 * 1024);
        if free_gb < need_gb.saturating_add(1) {
            bail!("insufficient local scratch free space ({free_gb} GB) to cache `{rel}` ({need_gb} GB)");
        }
        fs::create_dir_all(&payload_dir)?;
        let tmp = payload_dir.join(format!(".tmp-{base_name}-{}", std::process::id()));
        remove_path_force(&tmp);
        copy_path_recursive(&src, &tmp)?;
        set_mode_recursive(&tmp, false);
        remove_path_force(&dst);
        fs::rename(&tmp, &dst)?;
        atomic_write_json(&meta_path, &source)?;
    }
    drop(lock_file);

    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)?;
    }
    std::os::unix::fs::symlink(&dst, &link_path)?;
    Ok(())
}

fn read_tail_lines(path: &Path, max_lines: usize) -> String {
    const TAIL_READ_BYTES: u64 = 64 * 1024;
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > TAIL_READ_BYTES {
        let _ = f.seek(SeekFrom::Start(len - TAIL_READ_BYTES));
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().rev().take(max_lines).collect();
    lines.reverse();
    lines.join("\n")
}

fn file_activity(path: &Path) -> (u64, Option<SystemTime>) {
    fs::metadata(path).map(|m| (m.len(), m.modified().ok())).unwrap_or((0, None))
}

fn newest_mtime(path: &Path) -> Option<SystemTime> {
    WalkDir::new(path).into_iter().flatten().filter_map(|e| e.metadata().ok()?.modified().ok()).max()
}

#[allow(unsafe_code)]
fn kill_process_group(child: &mut Child, grace: Duration) {
    let Ok(pgid) = libc::pid_t::try_from(child.id()).map(|p| -p) else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    unsafe { libc::kill(pgid, libc::SIGTERM) };
    let mut reaped = false;
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if !reaped && matches!(child.try_wait(), Ok(Some(_))) {
            reaped = true;
        }
        if reaped && unsafe { libc::kill(pgid, 0) } != 0 {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    unsafe { libc::kill(pgid, libc::SIGKILL) };
    if !reaped {
        let _ = child.wait();
    }
}

struct TaskRun {
    mailbox: Mailbox,
    cfg: Arc<WorkerConfig>,
    spec: TaskSpec,
    nested_runner: Option<Arc<dyn Podman>>,
    task_dir: PathBuf,
    work_dir: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
    status: TaskStatus,
}

impl TaskRun {
    #[allow(unsafe_code)]
    fn spawn(&self) -> Result<Child> {
        let log = |path: &Path| File::create(path).with_context(|| format!("create {}", path.display()));
        let mut cmd = Command::new("bash");
        cmd.arg("./run.sh")
            .current_dir(&self.work_dir)
            .stdin(Stdio::null())
            .stdout(log(&self.stdout)?)
            .stderr(log(&self.stderr)?)
            .env("PODDO_TASK_ID", &self.status.task_id)
            .env("PODDO_CPUS", self.spec.resources.cpus.to_string())
            .env("PODDO_RAM_GB", self.spec.resources.ram_gb.to_string())
            .env("TMPDIR", self.work_dir.join("tmp"));
        if !self.cfg.gpu_ids.is_empty() {
            cmd.env("CUDA_VISIBLE_DEVICES", join_u32(&self.status.gpus_assigned));
        }
        cmd.envs(&self.spec.env);
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().context("failed to spawn run.sh")
    }

    fn stage(&self) -> Result<()> {
        let Self { task_dir, work_dir, cfg, spec, status, .. } = self;
        let _ = fs::remove_dir_all(work_dir);
        for sub in ["input", "output", "tmp", "data"] {
            fs::create_dir_all(work_dir.join(sub))?;
        }
        fs::copy(task_dir.join("task.json"), work_dir.join("task.json"))?;
        fs::copy(task_dir.join("run.sh"), work_dir.join("run.sh"))?;
        fs::set_permissions(work_dir.join("run.sh"), fs::Permissions::from_mode(0o755))?;
        if task_dir.join("input").is_dir() {
            copy_path_recursive(&task_dir.join("input"), &work_dir.join("input"))?;
        }
        fs::write(
            work_dir.join("runtime.json"),
            serde_json::to_vec_pretty(&RuntimeInfo {
                task_id: status.task_id.clone(),
                node: cfg.node.clone(),
                cpus: spec.resources.cpus,
                ram_gb: spec.resources.ram_gb,
                gpus: status.gpus_assigned.clone(),
                exclusive: spec.resources.exclusive,
                started_utc: status.started_utc.clone(),
            })?,
        )?;
        if !spec.shared_data.is_empty() {
            let Some(ref sd_root) = cfg.shared_data else {
                bail!("task requested shared_data, but worker has no --shared-data directory configured");
            };
            let cache_root = cfg.scratch.join("cache");
            let mut items: Vec<&str> = spec.shared_data.iter().map(String::as_str).collect();
            items.sort_by_key(|r| r.trim_end_matches('/').len());
            for rel in items {
                stage_shared_data_item(sd_root, &cache_root, &work_dir.join("data"), rel)?;
            }
        }
        Ok(())
    }

    fn publish(&mut self, phase: &str, elapsed: Option<Duration>) {
        let st = &mut self.status;
        st.phase = phase.into();
        st.updated_utc = now_utc_rfc3339();
        st.heartbeat_seq += 1;
        st.elapsed_sec = elapsed.unwrap_or_default().as_secs();
        if elapsed.is_some() {
            st.stdout_tail = read_tail_lines(&self.stdout, 20);
            st.stderr_tail = read_tail_lines(&self.stderr, 20);
        }
        let _ = self.mailbox.write_task_status(st);
    }

    fn monitor(&mut self, child: &mut Child, wall_start: Instant) -> (TerminalStatus, Option<i32>, Option<String>) {
        let TaskTimeouts { wall_sec, idle_sec } = self.spec.timeouts;
        let (mut last_status, mut last_activity) = (Instant::now(), Instant::now());
        let sample_activity = |task: &Self| {
            (
                file_activity(&task.stdout),
                file_activity(&task.stderr),
                newest_mtime(&task.work_dir.join("output")),
                newest_mtime(&task.work_dir.join("tmp/heartbeat")),
            )
        };
        let mut prev_activity = sample_activity(self);
        let (reason, message) = loop {
            if let Ok(Some(st)) = child.try_wait() {
                let code = st.code();
                return if st.success() {
                    (TerminalStatus::Succeeded, code, None)
                } else {
                    (TerminalStatus::Failed, code, Some(format!("run.sh exited with code {}", code.unwrap_or(-1))))
                };
            }
            if self.mailbox.is_canceled(&self.status.task_id) {
                break (TerminalStatus::Canceled, "canceled by user".into());
            }
            let elapsed = wall_start.elapsed();
            if elapsed >= Duration::from_secs(wall_sec) {
                break (TerminalStatus::WallTimeout, format!("exceeded wall_sec limit ({wall_sec}s)"));
            }
            if idle_sec > 0 {
                let cur = sample_activity(self);
                if cur != prev_activity {
                    (prev_activity, last_activity) = (cur, Instant::now());
                }
                if last_activity.elapsed() >= Duration::from_secs(idle_sec) {
                    break (TerminalStatus::IdleTimeout, format!("no output or activity for {idle_sec}s"));
                }
            }
            if last_status.elapsed() >= self.cfg.status_interval {
                self.publish("running", Some(elapsed));
                last_status = Instant::now();
            }
            thread::sleep(Duration::from_millis(50));
        };
        kill_process_group(child, self.cfg.sigkill_grace);
        if let Some(runner) = self.nested_runner.as_deref() {
            cleanup_nested_containers(runner, &self.status.task_id);
        }
        (reason, None, Some(message))
    }

    fn launch(&mut self) -> Result<Child> {
        self.stage().context("staging failed")?;
        self.publish("running", None);
        self.spawn()
    }

    fn execute(mut self) {
        self.status.started_utc = now_utc_rfc3339();
        self.publish("staging", None);
        let start = Instant::now();
        let id = self.status.task_id.clone();
        let mut result = TaskResult::new(id, self.spec.name.clone(), self.cfg.node.clone(), TerminalStatus::Failed);
        let started = match self.launch() {
            Ok(mut child) => {
                (result.status, result.exit_code, result.error) = self.monitor(&mut child, start);
                self.publish("finishing", Some(start.elapsed()));
                // Collect partial outputs on failure without masking the process error.
                if let Err(e) = self.collect_outputs(&mut result)
                    && result.status.is_ok()
                {
                    result.status = TerminalStatus::Failed;
                    result.error = Some(format!("{e:#}"));
                }
                true
            }
            Err(e) => {
                let _ = fs::remove_dir_all(&self.work_dir);
                result.error = Some(format!("{e:#}"));
                false
            }
        };
        result.started_utc = self.status.started_utc;
        result.gpus_assigned = self.status.gpus_assigned;
        result.stdout_tail = self.status.stdout_tail;
        result.stderr_tail = self.status.stderr_tail;
        result.wall_sec = self.status.elapsed_sec;
        result.submitted_utc = self.spec.submitted_utc;
        result.finished_utc = now_utc_rfc3339();
        let _ = self.mailbox.write_task_result(&result);
        if started {
            let _ = fs::remove_dir_all(self.work_dir);
        }
    }

    fn collect_outputs(&self, result: &mut TaskResult) -> Result<()> {
        self.copy_outputs(result).context("output collection failed")?;
        for req in &self.spec.outputs.required_files {
            if !result.output_files.contains(req) && !result.omitted_large_files.contains(req) {
                bail!("missing required output file `{req}`");
            }
        }
        Ok(())
    }

    fn copy_outputs(&self, result: &mut TaskResult) -> Result<()> {
        let src_root = &self.work_dir.join("output");
        let mb_out_root = self.task_dir.join("output");
        let artifacts_root = self.cfg.scratch.join("artifacts").join(&self.status.task_id);
        let max_bytes = self.spec.outputs.max_return_mb.saturating_mul(1024 * 1024);
        let mut files = Vec::new();
        if src_root.is_dir() {
            for entry in WalkDir::new(src_root).min_depth(1) {
                let p = entry?.into_path();
                let resolved = ensure_within_root(src_root, &p)?;
                let meta = fs::metadata(&resolved)?;
                if meta.is_file() {
                    let rel = p.strip_prefix(src_root).unwrap_or(&p).to_string_lossy().into_owned();
                    files.push((rel, resolved, meta.len()));
                }
            }
        }
        files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));

        let mut used = 0u64;
        for (rel, resolved, size) in files {
            let dst = if used.saturating_add(size) <= max_bytes {
                used = used.saturating_add(size);
                let dst = mb_out_root.join(&rel);
                result.output_files.push(rel);
                dst
            } else {
                result.local_artifacts_dir.get_or_insert_with(|| artifacts_root.to_string_lossy().into_owned());
                let dst = artifacts_root.join("output").join(&rel);
                result.omitted_large_files.push(rel);
                dst
            };
            if let Some(p) = dst.parent() {
                fs::create_dir_all(p)?;
            }
            fs::copy(&resolved, &dst)?;
        }
        result.output_files.sort();
        result.omitted_large_files.sort();
        Ok(())
    }
}
