use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use walkdir::WalkDir;

pub const SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_STALE_SEC: i64 = 90;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskResources {
    pub cpus: u32,
    pub ram_gb: u64,
    pub gpus: u32,
    pub disk_gb: u64,
    pub exclusive: bool,
    pub require_tags: Vec<String>,
}

impl Default for TaskResources {
    fn default() -> Self {
        Self { cpus: 1, ram_gb: 4, gpus: 0, disk_gb: 1, exclusive: false, require_tags: Vec::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskTimeouts {
    pub wall_sec: u64,
    pub idle_sec: u64,
}

impl Default for TaskTimeouts {
    fn default() -> Self {
        Self { wall_sec: 14_400, idle_sec: 1_800 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskOutputs {
    pub max_return_mb: u64,
    pub required_files: Vec<String>,
}

impl Default for TaskOutputs {
    fn default() -> Self {
        Self { max_return_mb: 512, required_files: Vec::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskSpec {
    pub schema_version: u32,
    pub task_id: String,
    pub name: String,
    pub submitted_utc: String,
    pub target_node: Option<String>,
    pub resources: TaskResources,
    pub timeouts: TaskTimeouts,
    pub shared_data: Vec<String>,
    pub outputs: TaskOutputs,
    pub env: BTreeMap<String, String>,
}

impl Default for TaskSpec {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            task_id: String::new(),
            name: "task".into(),
            submitted_utc: String::new(),
            target_node: None,
            resources: TaskResources::default(),
            timeouts: TaskTimeouts::default(),
            shared_data: Vec::new(),
            outputs: TaskOutputs::default(),
            env: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeStatus {
    pub node: String,
    pub instance_id: String,
    pub state: String,
    pub heartbeat_seq: u64,
    pub heartbeat_utc: String,
    pub tags: Vec<String>,
    pub cpus_total: u32,
    pub cpus_free: u32,
    pub ram_gb_total: u64,
    pub ram_gb_free: u64,
    pub ram_gb_avail_live: u64,
    pub gpus_total: u32,
    pub gpus_free: Vec<u32>,
    pub gpu_model: Option<String>,
    #[serde(default)]
    pub scratch_total_gb: Option<u64>,
    pub scratch_free_gb: u64,
    pub load_1m: f64,
    pub exclusive_task: Option<String>,
    pub running_tasks: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskStatus {
    pub task_id: String,
    pub node: String,
    pub instance_id: String,
    pub phase: String,
    pub started_utc: String,
    pub updated_utc: String,
    pub heartbeat_seq: u64,
    pub gpus_assigned: Vec<u32>,
    pub elapsed_sec: u64,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalStatus {
    Succeeded,
    Failed,
    WallTimeout,
    IdleTimeout,
    Canceled,
    WorkerCrashed,
}

impl TerminalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::WallTimeout => "wall_timeout",
            Self::IdleTimeout => "idle_timeout",
            Self::Canceled => "canceled",
            Self::WorkerCrashed => "worker_crashed",
        }
    }

    pub fn is_ok(self) -> bool {
        self == Self::Succeeded
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    pub schema_version: u32,
    pub task_id: String,
    pub name: String,
    pub node: String,
    pub status: TerminalStatus,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub submitted_utc: String,
    pub started_utc: String,
    pub finished_utc: String,
    pub wall_sec: u64,
    pub gpus_assigned: Vec<u32>,
    pub output_files: Vec<String>,
    pub omitted_large_files: Vec<String>,
    pub local_artifacts_dir: Option<String>,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

impl TaskResult {
    pub fn new(task_id: String, name: String, node: String, status: TerminalStatus) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            task_id,
            name,
            node,
            status,
            exit_code: None,
            error: None,
            submitted_utc: String::new(),
            started_utc: String::new(),
            finished_utc: now_utc_rfc3339(),
            wall_sec: 0,
            gpus_assigned: Vec::new(),
            output_files: Vec::new(),
            omitted_large_files: Vec::new(),
            local_artifacts_dir: None,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub task_id: String,
    pub node: String,
    pub cpus: u32,
    pub ram_gb: u64,
    pub gpus: Vec<u32>,
    pub exclusive: bool,
    pub started_utc: String,
}

pub fn join_u32(items: &[u32]) -> String {
    items.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

/// Validates a relative path used in `task.json` (`shared_data`, `required_files`).
pub fn validate_rel_path(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.contains('\0') || raw.starts_with('/') {
        bail!("path `{raw}` must be non-empty, relative, and contain no NUL bytes");
    }
    // Path::components normalizes away interior and trailing dots.
    for part in raw.split('/') {
        match part {
            "." => bail!("path `{raw}` must not contain `.` components"),
            ".." => bail!("path `{raw}` must not contain `..` traversal"),
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() || id.starts_with('.') || id.contains(['/', '\0']) {
        bail!("invalid mailbox identifier `{id}`: expected a single non-hidden name");
    }
    Ok(())
}

pub fn validate_task_spec(spec: &TaskSpec) -> Result<()> {
    if !spec.task_id.is_empty() {
        validate_id(&spec.task_id)?;
    }
    if spec.schema_version != SCHEMA_VERSION {
        bail!("unsupported task schema_version {} (expected {SCHEMA_VERSION})", spec.schema_version);
    }
    if spec.name.trim().is_empty() {
        bail!("task `name` must not be empty");
    }
    if spec.resources.cpus == 0 || spec.resources.ram_gb == 0 || spec.timeouts.wall_sec == 0 {
        bail!("task `cpus`, `ram_gb`, and `wall_sec` must all be >= 1");
    }
    for (key, value) in &spec.env {
        if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
            bail!("invalid task environment: expected a non-empty key without `=` and no NUL bytes");
        }
    }
    for p in &spec.shared_data {
        validate_rel_path(p).with_context(|| format!("invalid shared_data entry `{p}`"))?;
    }
    for p in &spec.outputs.required_files {
        validate_rel_path(p).with_context(|| format!("invalid outputs.required_files entry `{p}`"))?;
    }
    Ok(())
}

/// Ensures `path` (after following symlinks) does not escape `root`.
pub fn ensure_within_root(root: &Path, path: &Path) -> Result<PathBuf> {
    let root_c = fs::canonicalize(root).with_context(|| format!("canonicalize root {}", root.display()))?;
    let path_c = fs::canonicalize(path).with_context(|| format!("canonicalize output {}", path.display()))?;
    if !path_c.starts_with(&root_c) {
        bail!("output symlink {} escapes output directory {}", path.display(), root.display());
    }
    Ok(path_c)
}

pub fn now_utc_rfc3339() -> String {
    Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn generate_task_id() -> String {
    let ts = Timestamp::now().strftime("%Y-%m-%d--%H-%M-%S");
    let rand6 = fastrand::u32(..0x0100_0000);
    format!("{ts}--{rand6:06x}")
}

pub fn generate_instance_id() -> String {
    format!("{}-{:08x}", std::process::id(), fastrand::u32(..))
}

pub fn heartbeat_age_sec(heartbeat_utc: &str) -> Option<i64> {
    let dt: Timestamp = heartbeat_utc.parse().ok()?;
    Some(Timestamp::now().as_second() - dt.as_second())
}

pub fn effective_node_state(node: &NodeStatus) -> &'static str {
    if node.state != "online" {
        return "offline";
    }
    match heartbeat_age_sec(&node.heartbeat_utc) {
        Some(age) if age > DEFAULT_STALE_SEC => "STALE",
        _ => "online",
    }
}

/// Returns true if any online CPU-only node can currently claim `spec` right now.
/// Used by GPU workers to prefer CPU nodes for untargeted 0-GPU jobs and spill over only when busy.
pub fn cpu_node_can_claim_now(nodes: &[NodeStatus], spec: &TaskSpec) -> bool {
    nodes.iter().any(|n| n.gpus_total == 0 && effective_node_state(n) == "online" && node_can_claim_now(n, spec))
}

/// Checks whether a worker node's static capabilities can ever satisfy `spec`.
pub fn node_matches_static(node: &NodeStatus, spec: &TaskSpec) -> Result<(), String> {
    if let Some(ref target) = spec.target_node
        && target != &node.node
    {
        return Err(format!("target_node is `{target}`"));
    }
    if node.cpus_total < spec.resources.cpus {
        return Err(format!("cpus {} < {}", node.cpus_total, spec.resources.cpus));
    }
    if node.ram_gb_total < spec.resources.ram_gb {
        return Err(format!("ram {}G < {}G", node.ram_gb_total, spec.resources.ram_gb));
    }
    if node.gpus_total < spec.resources.gpus {
        return Err(format!("gpus {} < {}", node.gpus_total, spec.resources.gpus));
    }
    if let Some(cap) = node.scratch_total_gb
        && cap < spec.resources.disk_gb
    {
        return Err(format!("scratch {cap}G < {}G", spec.resources.disk_gb));
    }
    for tag in &spec.resources.require_tags {
        if !node.tags.contains(tag) {
            return Err(format!("missing tag `{tag}`"));
        }
    }
    Ok(())
}

/// Checks whether a worker node currently has enough free resources to claim `spec`.
pub fn node_can_claim_now(node: &NodeStatus, spec: &TaskSpec) -> bool {
    let free_gpus = u32::try_from(node.gpus_free.len()).unwrap_or(u32::MAX);
    node_matches_static(node, spec).is_ok()
        && node.exclusive_task.is_none()
        && (!spec.resources.exclusive || node.running_tasks.is_empty())
        && node.cpus_free >= spec.resources.cpus
        && node.ram_gb_free >= spec.resources.ram_gb
        && free_gpus >= spec.resources.gpus
        && node.scratch_free_gb >= spec.resources.disk_gb
}

pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().with_context(|| format!("path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)?;
    // Match fs::write permissions (subject to umask) for shared mailboxes.
    let mut tmp = tempfile::Builder::new().permissions(fs::Permissions::from_mode(0o666)).tempfile_in(parent)?;
    tmp.write_all(bytes).with_context(|| format!("write temp {}", tmp.path().display()))?;
    tmp.persist(path).map_err(|e| e.error).with_context(|| format!("atomic rename to {}", path.display()))?;
    Ok(())
}

pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    atomic_write_bytes(path, &serde_json::to_vec_pretty(value)?)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parse JSON {}", path.display()))
}

fn read_optional_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match read_json(path) {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn list_dir_names(dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut ids: Vec<String> =
        rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|s| !s.starts_with('.')).collect();
    ids.sort();
    ids
}

/// Thin wrapper over the 3-directory atomic mailbox layout:
/// `nodes/`, `queue/`, `tasks/`.
#[derive(Debug, Clone)]
pub struct Mailbox {
    root: PathBuf,
}

impl Mailbox {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn queued_task_dir(&self, id: &str) -> PathBuf {
        self.root.join("queue").join(id)
    }

    pub fn task_dir(&self, id: &str) -> PathBuf {
        self.root.join("tasks").join(id)
    }

    pub fn ensure_layout(&self) -> Result<()> {
        for sub in ["nodes", "queue", "tasks"] {
            let d = self.root.join(sub);
            fs::create_dir_all(&d).with_context(|| format!("create {}", d.display()))?;
        }
        Ok(())
    }

    pub fn write_node_status(&self, status: &NodeStatus) -> Result<()> {
        validate_id(&status.node)?;
        atomic_write_json(&self.root.join("nodes").join(format!("{}.json", status.node)), status)
    }

    pub fn read_node_status(&self, node: &str) -> Result<Option<NodeStatus>> {
        validate_id(node)?;
        read_optional_json(&self.root.join("nodes").join(format!("{node}.json")))
    }

    pub fn list_nodes(&self) -> Vec<NodeStatus> {
        let dir = self.root.join("nodes");
        let mut nodes: Vec<NodeStatus> = list_dir_names(&dir)
            .into_iter()
            .filter(|name| name.ends_with(".json"))
            .filter_map(|name| read_json::<NodeStatus>(&dir.join(name)).ok())
            .collect();
        nodes.sort_by(|a, b| a.node.cmp(&b.node));
        nodes
    }

    pub(crate) fn check_task_id_available(&self, id: &str) -> Result<()> {
        if self.queued_task_dir(&format!(".tmp-{id}")).try_exists()? {
            bail!("a submission for task `{id}` is already staged");
        }
        self.check_task_id_unpublished(id)
    }

    fn check_task_id_unpublished(&self, id: &str) -> Result<()> {
        // Check in claim order so a concurrent queue -> tasks rename can't hide the ID.
        if self.queued_task_dir(id).try_exists()? || self.task_dir(id).try_exists()? {
            bail!("task `{id}` already exists; omit task_id to generate a new ID");
        }
        Ok(())
    }

    /// Atomically publishes a task bundle (`task.json`, `run.sh`, optional `input/` files)
    /// into `queue/<task_id>/` via hidden staging directory `queue/.tmp-<task_id>/`.
    pub fn submit_task(&self, spec: &TaskSpec, run_sh: &[u8], inputs: &[(PathBuf, PathBuf)]) -> Result<String> {
        validate_task_spec(spec)?;
        self.ensure_layout()?;
        let mut full_spec = spec.clone();
        if full_spec.task_id.is_empty() {
            full_spec.task_id = generate_task_id();
        }
        let id = &full_spec.task_id;
        if full_spec.submitted_utc.is_empty() {
            full_spec.submitted_utc = now_utc_rfc3339();
        }

        // Exclusive mkdir reserves this ID until publication, even if another submitter
        // races a worker claiming the first bundle.
        let staging = tempfile::Builder::new()
            .prefix(&format!(".tmp-{id}"))
            .rand_bytes(0)
            .tempdir_in(self.root.join("queue"))
            .with_context(|| format!("reserve task `{id}` for submission"))?;
        self.check_task_id_unpublished(id)?;
        let stage = staging.path();
        fs::write(stage.join("task.json"), serde_json::to_vec_pretty(&full_spec)?)?;
        let run_path = stage.join("run.sh");
        fs::write(&run_path, run_sh)?;
        fs::set_permissions(&run_path, fs::Permissions::from_mode(0o755))?;
        for (src, rel_dst) in inputs {
            validate_rel_path(&rel_dst.to_string_lossy())?;
            copy_path_recursive(src, &stage.join("input").join(rel_dst))?;
        }
        let dst = self.queued_task_dir(id);
        fs::rename(stage, &dst).with_context(|| format!("atomic publish to {}", dst.display()))?;
        let _ = staging.keep();
        Ok(full_spec.task_id)
    }

    pub fn list_queued_ids(&self) -> Vec<String> {
        list_dir_names(&self.root.join("queue"))
    }

    pub fn list_task_ids(&self) -> Vec<String> {
        list_dir_names(&self.root.join("tasks"))
    }

    /// Single atomic rename claim: `queue/<id>` -> `tasks/<id>`.
    pub fn try_claim(&self, task_id: &str) -> Result<bool> {
        validate_id(task_id)?;
        let (src, dst) = (self.queued_task_dir(task_id), self.task_dir(task_id));
        match fs::rename(&src, &dst) {
            Ok(()) => Ok(true),
            Err(e)
                if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::AlreadyExists)
                    || matches!(e.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)) =>
            {
                Ok(false)
            }
            Err(e) => Err(e).with_context(|| format!("rename {} -> {}", src.display(), dst.display())),
        }
    }

    pub fn write_task_status(&self, status: &TaskStatus) -> Result<()> {
        validate_id(&status.task_id)?;
        atomic_write_json(&self.task_dir(&status.task_id).join("status.json"), status)
    }

    pub fn read_task_status(&self, task_id: &str) -> Result<Option<TaskStatus>> {
        validate_id(task_id)?;
        read_optional_json(&self.task_dir(task_id).join("status.json"))
    }

    pub fn write_task_result(&self, result: &TaskResult) -> Result<()> {
        validate_id(&result.task_id)?;
        atomic_write_json(&self.task_dir(&result.task_id).join("result.json"), result)
    }

    pub fn read_task_result(&self, task_id: &str) -> Result<Option<TaskResult>> {
        validate_id(task_id)?;
        read_optional_json(&self.task_dir(task_id).join("result.json"))
    }

    pub fn read_task_spec(&self, task_id: &str) -> Result<Option<TaskSpec>> {
        validate_id(task_id)?;
        if let Some(s) = read_optional_json(&self.task_dir(task_id).join("task.json"))? {
            return Ok(Some(s));
        }
        read_optional_json(&self.queued_task_dir(task_id).join("task.json"))
    }

    /// Cancels a queued task immediately by claiming it, or signals a running task via `cancel`.
    pub fn cancel_task(&self, task_id: &str) -> Result<CancelOutcome> {
        if let Some(res) = self.read_task_result(task_id)? {
            return Ok(CancelOutcome::AlreadyFinished(res.status));
        }
        if self.try_claim(task_id)? {
            let now = now_utc_rfc3339();
            let (name, submitted_utc) = match self.read_task_spec(task_id)? {
                Some(s) => (s.name, s.submitted_utc),
                None => (task_id.to_string(), now.clone()),
            };
            let result = TaskResult {
                submitted_utc,
                started_utc: now,
                error: Some("canceled while queued".into()),
                ..TaskResult::new(task_id.to_string(), name, "-".into(), TerminalStatus::Canceled)
            };
            self.write_task_result(&result)?;
            return Ok(CancelOutcome::CanceledQueued);
        }
        let dir = self.task_dir(task_id);
        if !dir.is_dir() {
            bail!("task `{task_id}` not found");
        }
        if let Some(res) = self.read_task_result(task_id)? {
            return Ok(CancelOutcome::AlreadyFinished(res.status));
        }
        atomic_write_bytes(&dir.join("cancel"), b"cancel\n")?;
        Ok(CancelOutcome::SignaledRunning)
    }

    pub fn is_canceled(&self, task_id: &str) -> bool {
        self.task_dir(task_id).join("cancel").exists()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    CanceledQueued,
    SignaledRunning,
    AlreadyFinished(TerminalStatus),
}

pub fn copy_tree(src: &Path, dst: &Path, warn_only: bool) -> Result<()> {
    for entry in WalkDir::new(src).follow_links(true) {
        let entry = match entry {
            Ok(e) => e,
            Err(err) if warn_only => {
                eprintln!("poddo: could not read {} (broken symlink?): {err}", src.display());
                continue;
            }
            Err(err) => return Err(err).with_context(|| format!("walk {}", src.display())),
        };
        let rel = entry.path().strip_prefix(src).unwrap_or(entry.path());
        let target = if rel.as_os_str().is_empty() { dst.to_path_buf() } else { dst.join(rel) };
        let dir = if entry.file_type().is_dir() { Some(target.as_path()) } else { target.parent() };
        if let Some(dir) = dir
            && let Err(e) = fs::create_dir_all(dir)
            && !warn_only
        {
            return Err(e.into());
        }
        if !entry.file_type().is_dir()
            && let Err(err) = fs::copy(entry.path(), &target)
        {
            if !warn_only {
                return Err(err).with_context(|| format!("copy {} -> {}", entry.path().display(), target.display()));
            }
            eprintln!("poddo: could not copy {}: {err}", entry.path().display());
        }
    }
    Ok(())
}

pub fn copy_path_recursive(src: &Path, dst: &Path) -> Result<()> {
    copy_tree(src, dst, false)
}
