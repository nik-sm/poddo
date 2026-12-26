pub(crate) mod inputs;
mod names;

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const DEFAULT_STALE_SEC: i64 = 90;
/// Folder in the scratch space of a worker for jobs whose outputs were not copied.
pub(crate) const LEFTOVERS: &str = "lost-and-found";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskResources {
    pub cpus: u32,
    pub ram_gb: u64,
    pub gpus: u32,
    pub disk_gb: u64,
    pub exclusive: bool,
    pub nested_podman: bool,
    pub require_tags: Vec<String>,
}

impl Default for TaskResources {
    fn default() -> Self {
        Self {
            cpus: 1,
            ram_gb: 4,
            gpus: 0,
            disk_gb: 1,
            exclusive: false,
            nested_podman: false,
            require_tags: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskOutputs {
    pub required_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskSpec {
    pub task_id: String,
    pub name: String,
    pub submitted_utc: String,
    pub target_node: Option<String>,
    pub resources: TaskResources,
    pub time_limit_sec: u64,
    pub shared_data: Vec<String>,
    pub outputs: TaskOutputs,
    pub env: BTreeMap<String, String>,
    /// File name of the submitted script, for display. Empty for --cmd. Left
    /// out while empty, because `--spec` accepts only the fields it sees.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub script: String,
}

impl TaskSpec {
    pub(crate) fn prepare_for_submission(&self) -> Result<()> {
        ensure!(!self.task_id.starts_with('-'), "job ID cannot start with '-'");
        ensure!(!self.task_id.contains(char::is_control), "job ID cannot contain control characters");
        validate_task_spec(self)?;
        let mut submission = self.submission("0".repeat(32));
        if submission.id.task.is_empty() {
            submission.id.task = "generated".into();
        }
        let _ = scheduler::State::default().evaluate(&Request::Submit(submission))?;
        Ok(())
    }
}

impl Default for TaskSpec {
    fn default() -> Self {
        Self {
            task_id: String::new(),
            name: "task".into(),
            submitted_utc: String::new(),
            target_node: None,
            resources: TaskResources::default(),
            time_limit_sec: 14_400,
            shared_data: Vec::new(),
            outputs: TaskOutputs::default(),
            env: BTreeMap::new(),
            script: String::new(),
        }
    }
}

/// The latest device reading. `None` means unknown, not idle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GpuUsage {
    pub sm_percent: Option<u64>,
    pub vram_mib: Option<u64>,
    #[serde(default)]
    pub vram_total_mib: Option<u64>,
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
    pub gpus_total: u32,
    pub gpus_free: Vec<u32>,
    pub gpu_model: Option<String>,
    /// Use by the worker and its tasks, as a percentage of its CPU and RAM budget.
    #[serde(default)]
    pub cpu_percent: Option<u64>,
    #[serde(default)]
    pub ram_percent: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gpu_usage: BTreeMap<u32, GpuUsage>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub task_usage: BTreeMap<String, TaskUsage>,
    #[serde(default)]
    pub scratch_total_gb: Option<u64>,
    pub scratch_free_gb: u64,
    /// Folders of finished jobs that `podly cluster cleanup` can delete.
    #[serde(default)]
    pub reclaimable_bytes: u64,
    pub exclusive_task: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_data: bool,
    #[serde(default)]
    pub nested_podman: bool,
    #[serde(default)]
    pub nested_podman_task: Option<String>,
    #[serde(default)]
    pub nested_podman_blocked: bool,
    /// Its shared data folder is gone, so it starts no jobs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub data_lost: bool,
    #[serde(default)]
    pub draining: bool,
    pub running_tasks: Vec<String>,
}

/// Load of a worker and its jobs over the last minutes, for charts. Names are
/// CPU, RAM and GPU0 for the worker, and ID/CPU and ID/RAM for each job.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoadHistory {
    /// Readings since the worker started. A series ends with the latest one.
    pub count: u64,
    pub interval_ms: u64,
    /// One character per reading keeps this small enough for every heartbeat.
    pub series: BTreeMap<String, String>,
}

impl LoadHistory {
    pub(crate) const LENGTH: usize = 300;

    /// `0` is idle and each further character means 2% more, up to `b`.
    pub(crate) fn encode(percent: Option<u64>) -> char {
        percent.map_or(' ', |p| u8::try_from(p.min(100) / 2).map_or(' ', |p| char::from(b'0' + p)))
    }

    pub(crate) fn decode(c: char) -> Option<u64> {
        u64::from(c).checked_sub(u64::from(b'0')).map(|level| (level * 2).min(100))
    }
}

/// What a running job uses, as a percentage of the CPU and RAM it reserved.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskUsage {
    pub cpu_percent: Option<u64>,
    pub ram_percent: Option<u64>,
    pub gpus: Vec<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskStatus {
    pub task_id: String,
    pub node: String,
    pub instance_id: String,
    pub phase: String,
    pub started_utc: String,
    pub updated_utc: String,
    pub gpus_assigned: Vec<u32>,
    pub elapsed_sec: u64,
    /// Where it delivers, so that cleanup finds the files of a crashed job.
    #[serde(default)]
    pub delivery: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalStatus {
    Succeeded,
    Failed,
    TimedOut,
    Canceled,
    Crashed,
}

impl TerminalStatus {
    pub const ALL: [Self; 5] = [Self::Succeeded, Self::Failed, Self::TimedOut, Self::Canceled, Self::Crashed];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Canceled => "canceled",
            Self::Crashed => "crashed",
        }
    }

    pub fn is_ok(self) -> bool {
        self == Self::Succeeded
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    pub task_id: String,
    pub name: String,
    pub node: String,
    pub status: TerminalStatus,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_observed_utc: Option<String>,
    pub submitted_utc: String,
    pub started_utc: String,
    pub finished_utc: String,
    pub elapsed_sec: u64,
    pub gpus_assigned: Vec<u32>,
    pub output_files: Vec<String>,
    /// Bytes of each of them, in the same order.
    #[serde(default)]
    pub output_sizes: Vec<u64>,
    /// What the user should know although it did not decide the outcome.
    #[serde(default)]
    pub warnings: Vec<String>,
    pub local_artifacts_dir: Option<String>,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

impl TaskResult {
    pub fn new(task_id: String, name: String, node: String, status: TerminalStatus) -> Self {
        Self {
            task_id,
            name,
            node,
            status,
            exit_code: None,
            error: None,
            output_error: None,
            cancel_observed_utc: None,
            submitted_utc: String::new(),
            started_utc: String::new(),
            finished_utc: now_utc_rfc3339(),
            elapsed_sec: 0,
            gpus_assigned: Vec::new(),
            output_files: Vec::new(),
            output_sizes: Vec::new(),
            warnings: Vec::new(),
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
        ensure!(spec.task_id.len() <= 255, "job ID exceeds 255 bytes");
    }
    ensure!(!spec.name.trim().is_empty(), "job `name` must not be empty");
    if spec.resources.cpus == 0 || spec.resources.ram_gb == 0 || spec.time_limit_sec == 0 {
        bail!("job `cpus`, `ram_gb` and `time_limit_sec` must all be >= 1");
    }
    for (key, value) in &spec.env {
        if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
            bail!("invalid job environment: expected a non-empty key without `=` and no NUL bytes");
        }
    }
    for p in &spec.shared_data {
        validate_rel_path(p).with_context(|| format!("invalid shared_data entry `{p}`"))?;
    }
    for p in &spec.outputs.required_files {
        if p.contains("//") || p.ends_with('/') {
            bail!("invalid outputs.required_files entry `{p}`: expected a file path without empty components");
        }
        validate_rel_path(p).with_context(|| format!("invalid outputs.required_files entry `{p}`"))?;
    }
    Ok(())
}

pub fn now_utc_rfc3339() -> String {
    Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn generate_instance_id() -> Result<String> {
    // PIDs and timestamps can coincide across hosts and container starts.
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("cannot generate mailbox identity: {e}"))?;
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

pub fn heartbeat_age_sec(heartbeat_utc: &str) -> Option<i64> {
    let dt: Timestamp = heartbeat_utc.parse().ok()?;
    Some(Timestamp::now().as_second() - dt.as_second())
}

pub fn effective_node_state(node: &NodeStatus) -> &'static str {
    if !matches!(node.state.as_str(), "online" | "stopping" | "starting" | "draining") {
        return if node.state == "unreadable" { "unreadable" } else { "offline" };
    }
    match heartbeat_age_sec(&node.heartbeat_utc) {
        Some(age) if age > DEFAULT_STALE_SEC => "STALE",
        _ if node.state == "stopping" => "stopping",
        _ if node.state == "starting" => "starting",
        _ if node.state == "draining" => "draining",
        _ => "online",
    }
}

pub(crate) fn should_claim(node: &NodeStatus, online: &[NodeStatus], spec: &TaskSpec) -> bool {
    node.state == "online" && node_matches_static(node, spec).is_ok() && admission_for_match(node, online, spec).is_ok()
}

/// The worker and CLI use the same rule after checking static requirements.
pub(crate) fn admission_for_match(
    node: &NodeStatus,
    online: &[NodeStatus],
    spec: &TaskSpec,
) -> Result<(), ScheduleBlock> {
    capacity_for(node, &spec.resources)?;
    // Untargeted CPU work spills onto GPUs only when no CPU worker can take it.
    let prefer_cpu = node.gpus_total > 0 && spec.target_node.is_none() && spec.resources.gpus == 0;
    if prefer_cpu && online.iter().any(|n| n.gpus_total == 0 && node_can_claim_now(n, spec)) {
        return Err(ScheduleBlock::CpuPreferred);
    }
    Ok(())
}

// The caller supplies online nodes in name order, which breaks ties.
pub(crate) fn drain_target<'a>(online: &'a [NodeStatus], spec: &TaskSpec) -> Option<&'a str> {
    online
        .iter()
        .filter(|n| {
            if spec.resources.nested_podman && n.nested_podman_blocked {
                return false;
            }
            if n.running_tasks.is_empty() {
                // Draining an idle node cannot free scratch space.
                node_can_claim_now(n, spec)
            } else {
                node_matches_static(n, spec).is_ok()
            }
        })
        .min_by_key(|n| (!n.running_tasks.is_empty(), n.scratch_free_gb < spec.resources.disk_gb, n.gpus_total > 0))
        .map(|n| n.node.as_str())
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
    if !spec.shared_data.is_empty() && !node.shared_data {
        return Err("shared data mount unavailable".into());
    }
    if spec.resources.nested_podman && !node.nested_podman {
        return Err("nested Podman unavailable".into());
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
fn node_can_claim_now(node: &NodeStatus, spec: &TaskSpec) -> bool {
    node.state == "online" && node_matches_static(node, spec).is_ok() && capacity_for(node, &spec.resources).is_ok()
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScheduleBlock {
    DataLost,
    ExclusiveJob,
    Draining,
    OtherJobsRunning,
    NestedPodmanBusy,
    NestedPodmanBlocked,
    CpuPreferred,
    CpuAndRam,
    Cpu,
    Ram,
    Gpu,
    Scratch,
}

pub(crate) fn capacity_for(node: &NodeStatus, request: &TaskResources) -> Result<(), ScheduleBlock> {
    if node.data_lost {
        return Err(ScheduleBlock::DataLost);
    }
    if request.nested_podman && node.nested_podman_blocked {
        return Err(ScheduleBlock::NestedPodmanBlocked);
    }
    if node.exclusive_task.is_some() {
        return Err(ScheduleBlock::ExclusiveJob);
    }
    if node.draining && !request.exclusive {
        return Err(ScheduleBlock::Draining);
    }
    if request.exclusive && !node.running_tasks.is_empty() {
        return Err(ScheduleBlock::OtherJobsRunning);
    }
    if request.nested_podman && node.nested_podman_task.is_some() {
        return Err(ScheduleBlock::NestedPodmanBusy);
    }
    match (node.cpus_free < request.cpus, node.ram_gb_free < request.ram_gb) {
        (true, true) => return Err(ScheduleBlock::CpuAndRam),
        (true, false) => return Err(ScheduleBlock::Cpu),
        (false, true) => return Err(ScheduleBlock::Ram),
        (false, false) => {}
    }
    if u32::try_from(node.gpus_free.len()).unwrap_or(u32::MAX) < request.gpus {
        return Err(ScheduleBlock::Gpu);
    }
    if node.scratch_free_gb < request.disk_gb {
        return Err(ScheduleBlock::Scratch);
    }
    Ok(())
}

pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().with_context(|| format!("path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)?;
    // Match fs::write permissions (subject to umask) for shared mailboxes.
    let mut tmp = tempfile::Builder::new().permissions(fs::Permissions::from_mode(0o666)).tempfile_in(parent)?;
    tmp.write_all(bytes).with_context(|| format!("write temp {}", tmp.path().display()))?;
    // Surface delayed writeback errors before the name becomes authoritative.
    // Directory durability across power loss is outside the protocol.
    tmp.as_file().sync_all()?;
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

pub(crate) fn is_not_found(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn read_optional_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match read_json(path) {
        Ok(value) => Ok(Some(value)),
        Err(err) if is_not_found(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskClaim {
    pub node: String,
    pub instance_id: String,
    pub claimed_utc: String,
}

mod schedule;
pub use schedule::Mailbox;
pub(crate) use schedule::check_scratch;
use schedule::directory;

use crate::scheduler::{self, Request, Submission, TaskId, Terminal, Verdict};

impl TaskSpec {
    /// What scheduling needs to know, without reading any file of the job.
    pub(crate) fn requirements(s: &Submission) -> Self {
        Self {
            target_node: s.pin.clone(),
            shared_data: s.data.then(String::new).into_iter().collect(),
            resources: TaskResources {
                cpus: s.cpus,
                ram_gb: s.ram_gb,
                gpus: s.gpus,
                disk_gb: s.disk_gb,
                exclusive: s.exclusive,
                nested_podman: s.nested,
                require_tags: s.tags.iter().cloned().collect(),
            },
            ..Self::default()
        }
    }

    fn submission(&self, token: String) -> Submission {
        let r = &self.resources;
        Submission {
            id: TaskId { task: self.task_id.clone(), submission: token.clone() },
            bundle: token,
            pin: self.target_node.clone(),
            tags: r.require_tags.iter().cloned().collect(),
            data: !self.shared_data.is_empty(),
            nested: r.nested_podman,
            exclusive: r.exclusive,
            cpus: r.cpus,
            ram_gb: r.ram_gb,
            disk_gb: r.disk_gb,
            gpus: r.gpus,
        }
    }
}

impl TerminalStatus {
    pub(crate) fn scheduled(self) -> Result<scheduler::Status> {
        use scheduler::Status;
        Ok(match self {
            Self::Succeeded => Status::Succeeded,
            Self::Failed => Status::Failed,
            Self::TimedOut => Status::TimedOut,
            Self::Canceled => Status::Canceled,
            _ => bail!("invalid worker outcome"),
        })
    }
}

impl Mailbox {
    fn scoped(&self, parent: &str, token: &str) -> Result<PathBuf> {
        validate_id(token)?;
        let path = self.root().join(parent);
        directory(&path)?;
        Ok(path.join(token))
    }

    pub fn bundle_dir(&self, id: &str) -> Result<PathBuf> {
        let submission = self.task(id)?.context("job not visible")?.submission;
        let path = self.scoped("bundles", &submission.bundle)?;
        directory(&path)?;
        Ok(path)
    }
    pub fn delivery_dir(&self, id: &str) -> Result<Option<PathBuf>> {
        let Some(Terminal::Published(p)) = self.task(id)?.and_then(|t| t.result) else { return Ok(None) };
        let (output, meta) = p.selection.split_once(':').context("invalid selection")?;
        validate_id(meta)?;
        let path = self.scoped("delivery", output)?;
        directory(&path)?;
        let path = path.join(meta);
        directory(&path)?;
        Ok(Some(path))
    }
    pub fn output_dir(&self, id: &str) -> Result<Option<PathBuf>> {
        Ok(self.delivery_dir(id)?.and_then(|path| path.parent().map(|d| d.join("output"))))
    }
    /// Files that a job was delivering when its worker died.
    pub(crate) fn abandoned_output(&self, id: &str) -> Result<Option<PathBuf>> {
        if self.task(id)?.and_then(|t| t.result) != Some(Terminal::Crashed) {
            return Ok(None);
        }
        // The last report of a finished job is otherwise ignored.
        let last = read_optional_json::<TaskStatus>(&self.live_dir(id)?.join("status.json"))?;
        let delivery = last.and_then(|status| status.delivery);
        delivery.map(|name| self.scoped("delivery", &name)).transpose()
    }
    /// Ask the worker that has this finished job's folder to delete it. It
    /// looks from time to time, also after it was away.
    pub(crate) fn request_cleanup(&self, id: &str) -> Result<()> {
        ensure!(self.task(id)?.is_some_and(|t| t.result.is_some()), "job `{id}` has not finished");
        atomic_write_bytes(&self.live_dir(id)?.join("cleanup"), b"")
    }
    pub(crate) fn cleanup_requested(&self, id: &str) -> bool {
        self.live_dir(id).is_ok_and(|dir| dir.join("cleanup").exists())
    }
    pub(crate) fn live_dir(&self, id: &str) -> Result<PathBuf> {
        // Workers ask every second for each job, and the answer never changes.
        let find = |s: &scheduler::State| s.tasks().get(id).map(|t| t.submission.id.submission.clone());
        let token = match self.view_recent(Duration::from_secs(1), find)? {
            Some(token) => token,
            None => self.view(find)?.context("job not visible")?,
        };
        self.scoped("live", &token)
    }

    pub fn write_node_status(&self, status: &NodeStatus) -> Result<()> {
        let path = self.scoped("live", &status.instance_id)?;
        atomic_write_json(&path.join("node.json"), status)
    }
    pub(crate) fn write_load(&self, execution: &str, load: &LoadHistory) -> Result<()> {
        atomic_write_json(&self.scoped("live", execution)?.join("load.json"), load)
    }
    pub(crate) fn read_load(&self, execution: &str) -> Result<Option<LoadHistory>> {
        read_optional_json(&self.scoped("live", execution)?.join("load.json"))
    }
    pub fn read_node_status(&self, node: &str) -> Result<Option<NodeStatus>> {
        validate_id(node)?;
        let Some(w) = self.last_worker(node)? else { return Ok(None) };
        let path = self.scoped("live", &w.registration.execution)?.join("node.json");
        let Some(mut status) = read_optional_json::<NodeStatus>(&path)? else { return Ok(None) };
        ensure!(status.node == node && status.instance_id == w.registration.execution, "heartbeat identity mismatch");
        if w.retired {
            status.state = "offline".into();
            status.running_tasks.clear();
            status.exclusive_task = None;
            status.nested_podman_task = None;
            status.draining = false;
        } else if w.stopped && status.state == "online" {
            status.state = "stopping".into();
        }
        Ok(Some(status))
    }
    /// The last report of every worker. One damaged file must not hide the rest.
    pub(crate) fn scan_nodes(&self) -> Result<Vec<NodeStatus>> {
        let names = self.view(|s| {
            s.workers().values().map(|w| w.registration.name.clone()).collect::<std::collections::BTreeSet<_>>()
        })?;
        let read = |node: String| match self.read_node_status(&node) {
            Ok(found) => found,
            Err(_) => Some(NodeStatus { node, state: "unreadable".into(), ..NodeStatus::default() }),
        };
        Ok(names.into_iter().filter_map(read).collect())
    }
    pub fn list_nodes(&self) -> Vec<NodeStatus> {
        self.scan_nodes().unwrap_or_default()
    }

    pub(crate) fn check_task_id_available(&self, id: &str) -> Result<()> {
        ensure!(
            self.task(id)?.is_none(),
            "task_already_exists: job `{id}` already exists; omit task_id to generate a new ID"
        );
        Ok(())
    }

    pub fn submit_task(&self, spec: &TaskSpec, run_sh: &[u8], inputs: &[(PathBuf, PathBuf)]) -> Result<String> {
        let mut spec = spec.clone();
        if spec.submitted_utc.is_empty() {
            spec.submitted_utc = now_utc_rfc3339();
        }
        spec.prepare_for_submission()?;
        self.ensure_layout()?;
        let generated = spec.task_id.is_empty();
        loop {
            if generated {
                spec.task_id = names::random()?;
                if self.task(&spec.task_id)?.is_some() {
                    continue;
                }
            }
            self.check_task_id_available(&spec.task_id)?;
            let token = generate_instance_id()?;
            let path = self.scoped("bundles", &token)?;
            fs::create_dir(&path)?;
            let json = serde_json::to_vec_pretty(&spec)?;
            let packed = inputs::seal_bytes(&path.join("task.json"), &json)
                .and_then(|()| inputs::seal_bytes(&path.join("run.sh"), run_sh))
                .and_then(|()| inputs::pack(self.root(), &path, inputs, run_sh, &json));
            if let Err(e) = packed {
                // Not submitted yet, so nobody can need these files.
                let _ = fs::remove_dir_all(&path);
                return Err(e.context("cannot copy this job into the mailbox"));
            }
            let id = &spec.task_id;
            match self.decide(&Request::Submit(spec.submission(token.clone()))) {
                Ok(Verdict::Recorded) => return Ok(spec.task_id),
                // Somebody else took this name at the same moment.
                Ok(Verdict::Excluded) if generated => {
                    let _ = fs::remove_dir_all(&path);
                }
                Ok(Verdict::Excluded) => bail!("task_already_exists: job `{id}` already exists"),
                other => bail!("submission_unknown: job `{id}` may have been submitted ({token}): {other:?}"),
            }
        }
    }

    pub fn read_task_spec(&self, id: &str) -> Result<Option<TaskSpec>> {
        let Some(t) = self.task(id)? else { return Ok(None) };
        let dir = self.bundle_dir(id)?;
        let bytes = match fs::read(dir.join("task.json")) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let spec: TaskSpec = serde_json::from_slice(&bytes)?;
        validate_task_spec(&spec)?;
        ensure!(
            bytes == serde_json::to_vec_pretty(&spec)?
                && spec.submission(t.submission.id.submission.clone()) == t.submission,
            "task.json disagrees with scheduler submission"
        );
        Ok(Some(spec))
    }

    pub fn read_claim(&self, id: &str) -> Result<Option<TaskClaim>> {
        let Some(claim) = self.task(id)?.and_then(|t| t.claim) else { return Ok(None) };
        let node = self
            .view(|s| s.workers().get(&claim.execution).map(|w| w.registration.name.clone()))?
            .context("missing worker")?;
        let (_, claimed_utc) = claim.nonce.split_once('@').context("invalid claim nonce")?;
        Ok(Some(TaskClaim { node, instance_id: claim.execution, claimed_utc: claimed_utc.into() }))
    }
    pub fn write_task_status(&self, status: &TaskStatus) -> Result<()> {
        let dir = self.live_dir(&status.task_id)?;
        if status.phase == "cleanup_unconfirmed" {
            atomic_write_json(&dir.join("cleanup_unconfirmed.json"), status)?;
        }
        atomic_write_json(&dir.join("status.json"), status)
    }
    pub fn read_task_status(&self, id: &str) -> Result<Option<TaskStatus>> {
        let Some(t) = self.task(id)? else { return Ok(None) };
        if t.result.is_some() || t.claim.is_none() {
            return Ok(None);
        }
        let dir = self.live_dir(id)?;
        let status: Option<TaskStatus> = match read_optional_json(&dir.join("cleanup_unconfirmed.json"))? {
            None => read_optional_json(&dir.join("status.json"))?,
            some => some,
        };
        ensure!(
            status
                .as_ref()
                .is_none_or(|s| s.task_id == id && t.claim.as_ref().is_some_and(|c| c.execution == s.instance_id)),
            "status identity mismatch"
        );
        Ok(status)
    }

    pub fn read_task_result(&self, id: &str) -> Result<Option<TaskResult>> {
        let Some(t) = self.task(id)? else { return Ok(None) };
        let Some(terminal) = t.result else { return Ok(None) };
        if let Terminal::Published(p) = terminal {
            let dir = self.delivery_dir(id)?.context("missing delivery")?;
            let path = dir.join("result.json");
            ensure!(path.symlink_metadata()?.is_file(), "expected regular result.json");
            let mut r: TaskResult = read_json(&path)?;
            ensure!(
                r.task_id == id && r.status.scheduled()? == p.status && r.gpus_assigned.iter().copied().eq(t.devices),
                "result.json disagrees with scheduler publication"
            );
            if r.local_artifacts_dir.is_some() && self.cleanup_requested(id) {
                r.local_artifacts_dir = None;
            }
            return Ok(Some(r));
        }
        // No mutable timestamps or provisional bytes enter a derived result.
        let spec = self
            .read_task_spec(id)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "selected task.json not visible"))?;
        let mut r = TaskResult::new(id.into(), spec.name, "-".into(), TerminalStatus::Canceled);
        r.submitted_utc = spec.submitted_utc;
        r.finished_utc.clear();
        if terminal == Terminal::Crashed {
            let claim = self.read_claim(id)?.context("missing claim")?;
            r.status = TerminalStatus::Crashed;
            r.node = claim.node;
            r.started_utc = claim.claimed_utc;
            r.gpus_assigned = t.devices.into_iter().collect();
            r.error = Some("the worker died. The script may have run partly".into());
            // The next worker there puts it in this place.
            if t.authorized && !self.cleanup_requested(id) {
                r.local_artifacts_dir = Some(format!("/podly-scratch/{}/{id}", LEFTOVERS));
            }
        } else {
            r.error = Some("canceled while queued".into());
        }
        Ok(Some(r))
    }
    pub fn cancel_task(&self, id: &str) -> Result<CancelOutcome> {
        let task = self.task(id)?.context("no such job in this mailbox")?;
        if task.result.is_some() {
            return Ok(CancelOutcome::AlreadyFinished(self.read_task_result(id)?.context("missing result")?.status));
        }
        let verdict = self.decide(&Request::Cancel(task.submission.id))?;
        let t = self.task(id)?.context("cancellation not visible")?;
        match verdict {
            Verdict::Recorded if t.result == Some(Terminal::CanceledQueued) => Ok(CancelOutcome::CanceledQueued),
            Verdict::Recorded if t.canceled => Ok(CancelOutcome::SignaledRunning),
            Verdict::Excluded => {
                Ok(CancelOutcome::AlreadyFinished(self.read_task_result(id)?.context("missing result")?.status))
            }
            _ => bail!("cancellation unresolved, retry the same job"),
        }
    }
    pub fn is_canceled(&self, id: &str) -> bool {
        self.task(id).ok().flatten().is_some_and(|t| t.canceled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    CanceledQueued,
    SignaledRunning,
    AlreadyFinished(TerminalStatus),
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn idle(name: &str) -> NodeStatus {
        NodeStatus {
            node: name.into(),
            state: "online".into(),
            cpus_total: 4,
            cpus_free: 2,
            ram_gb_total: 8,
            ram_gb_free: 4,
            scratch_total_gb: Some(8),
            scratch_free_gb: 2,
            ..Default::default()
        }
    }

    #[test]
    fn advisory_spill_drain_and_live_scratch() {
        use crate::worker::scratch_available;
        let mut nodes = [
            NodeStatus { nested_podman: true, scratch_total_gb: None, ..idle("elm") },
            NodeStatus { nested_podman: true, gpus_total: 2, gpus_free: vec![2, 5], ..idle("oak") },
        ];
        let shared = TaskSpec::default();
        let mut nested = shared.clone();
        nested.resources.nested_podman = true;
        let candidates = |nodes: &[NodeStatus], spec: &TaskSpec| {
            nodes.iter().filter(|n| should_claim(n, nodes, spec)).map(|n| n.node.clone()).collect::<Vec<_>>()
        };
        assert_eq!(candidates(&nodes, &shared), ["elm"]);
        nodes[0].nested_podman_blocked = true;
        assert_eq!(candidates(&nodes, &nested), ["oak"]);
        nodes[0].running_tasks.push("big".into());
        nodes[0].scratch_free_gb = scratch_available(None, 2, 2);
        assert_eq!(candidates(&nodes, &shared), ["oak"]);
        nodes[0].scratch_free_gb = scratch_available(None, 5, 2);
        let mut solo = TaskSpec { target_node: Some("elm".into()), ..Default::default() };
        solo.resources.exclusive = true;
        assert_eq!(drain_target(&nodes, &solo), Some("elm"));
        nodes[0].draining = true;
        assert_eq!(candidates(&nodes, &shared), ["oak"]);
        nodes[0].draining = false;
        assert_eq!(candidates(&nodes, &shared), ["elm"]);
        assert_eq!(candidates(&nodes[1..], &shared), ["oak"]);
    }

    #[test]
    fn data_jobs_require_a_configured_mount_even_when_pinned() {
        let node = idle("oak");
        let spec =
            TaskSpec { target_node: Some("oak".into()), shared_data: vec!["images".into()], ..Default::default() };
        assert!(!should_claim(&node, &[], &spec));
        assert!(should_claim(&NodeStatus { shared_data: true, ..node }, &[], &spec));
    }

    #[test]
    fn admission_checks_each_remaining_budget() {
        let node = NodeStatus { gpus_total: 2, gpus_free: vec![1], ..idle("gpu") };
        let exact = TaskResources { cpus: 2, ram_gb: 4, disk_gb: 2, gpus: 1, ..Default::default() };
        for (resources, expected) in [
            (exact.clone(), Ok(())),
            (TaskResources { cpus: 3, ..exact.clone() }, Err(ScheduleBlock::Cpu)),
            (TaskResources { ram_gb: 5, ..exact.clone() }, Err(ScheduleBlock::Ram)),
            (TaskResources { gpus: 2, ..exact.clone() }, Err(ScheduleBlock::Gpu)),
            (TaskResources { disk_gb: 3, ..exact }, Err(ScheduleBlock::Scratch)),
        ] {
            assert_eq!(capacity_for(&node, &resources), expected);
            assert_eq!(node_can_claim_now(&node, &TaskSpec { resources, ..Default::default() }), expected.is_ok());
        }
    }

    #[test]
    fn cpu_preference_uses_current_admission() {
        let gpu = NodeStatus { gpus_total: 1, gpus_free: vec![0], ..idle("gpu") };
        let spec = TaskSpec::default();
        for (cpu, spill) in [
            (idle("cpu"), false),
            (NodeStatus { cpus_free: 0, ..idle("cpu") }, true),
            (NodeStatus { draining: true, ..idle("cpu") }, true),
            (NodeStatus { state: "stopping".into(), ..idle("cpu") }, true),
            (NodeStatus { exclusive_task: Some("x".into()), ..idle("cpu") }, true),
        ] {
            assert_eq!(should_claim(&gpu, &[cpu], &spec), spill);
        }
        let pinned = TaskSpec { target_node: Some("gpu".into()), ..spec };
        assert!(should_claim(&gpu, &[idle("cpu")], &pinned));
    }

    #[test]
    fn drain_only_a_matching_worker_and_admit_exclusive_work_when_idle() {
        let mut spec = TaskSpec::default();
        spec.resources.exclusive = true;
        let full = NodeStatus { scratch_free_gb: 0, ..idle("a") };
        let busy = NodeStatus { running_tasks: vec!["task".into()], ..idle("b") };
        assert!(!node_can_claim_now(&busy, &spec));
        assert_eq!(drain_target(&[full, busy.clone()], &spec), Some("b"));
        let ready = NodeStatus { draining: true, ..idle("c") };
        assert!(node_can_claim_now(&ready, &spec));
        assert_eq!(drain_target(&[busy, ready], &spec), Some("c"));
    }
}
