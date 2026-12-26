#![cfg(target_os = "linux")]

mod support;
#[path = "support/worker.rs"]
mod worker;
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use podly::{
    cluster_cmd::{SubmitArgs, WaitOptions, cluster_submit, cluster_wait},
    mailbox::{
        CancelOutcome, Mailbox, NodeStatus, TaskResources, TaskResult, TaskSpec, TerminalStatus, validate_rel_path,
        validate_task_spec,
    },
    runner::{CmdOutput, Podman},
    worker::{WorkerConfig, run_worker},
};
use support::{Fixture, cli, cluster_cmd, node_status, task_status, temp_mailbox};
use worker::{WorkerProcess, worker};

fn fast_worker_cfg(name: &str, root: &Path) -> WorkerConfig {
    WorkerConfig {
        cpus: 8,
        ram_gb: 32,
        tags: vec!["cpu".into(), "avx2".into()],
        poll_interval: Duration::from_millis(25),
        heartbeat_interval: Duration::from_millis(100),
        status_interval: Duration::from_millis(100),
        sigkill_grace: Duration::from_millis(300),
        supervisor_exe: env!("CARGO_BIN_EXE_podly").into(),
        simulated_engine: true,
        ..WorkerConfig::with_defaults(name.into(), root.join("mb"), root.join(format!("sc-{name}")))
    }
}

fn fast_wait_opts(timeout_sec: u64) -> WaitOptions {
    WaitOptions { poll_interval: Duration::from_millis(30), timeout_sec: Some(timeout_sec), ..WaitOptions::default() }
}

fn wait_until(msg: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {msg}");
}

struct WorkerGuard {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl WorkerGuard {
    fn spawn(cfg: WorkerConfig, runner: Option<Arc<dyn Podman>>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let _ = run_worker(cfg, runner, stop_c);
        });
        Self { stop, handle: Some(handle) }
    }

    fn spawn_online(cfg: WorkerConfig, runner: Option<Arc<dyn Podman>>) -> Self {
        let mb = Mailbox::new(&cfg.mailbox);
        let node = cfg.node.clone();
        let guard = Self::spawn(cfg, runner);
        wait_until(&format!("node {node} online"), || {
            mb.read_node_status(&node).ok().flatten().is_some_and(|ns| ns.state == "online")
        });
        guard
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn worker_fixture() -> (tempfile::TempDir, Mailbox, WorkerConfig) {
    let (tmp, mb) = temp_mailbox("mb");
    let cfg = fast_worker_cfg("n1", tmp.path());
    (tmp, mb, cfg)
}

fn start_single_worker() -> (tempfile::TempDir, Mailbox, WorkerGuard) {
    let (tmp, mb, cfg) = worker_fixture();
    (tmp, mb, WorkerGuard::spawn_online(cfg, None))
}

fn submit(mb: &Mailbox, spec: &TaskSpec, body: &str) -> String {
    let script = format!("#!/usr/bin/env bash\n{body}\n");
    mb.submit_task(spec, script.as_bytes(), &[]).unwrap()
}

fn read_output(mb: &Mailbox, id: &str, rel: &str) -> String {
    fs::read_to_string(mb.output_dir(id).unwrap().unwrap().join(rel)).unwrap()
}

fn wait_one(mb: &Mailbox, id: &str, timeout_sec: u64) -> i32 {
    cluster_wait(mb, &[id.to_string()], fast_wait_opts(timeout_sec)).unwrap()
}

#[track_caller]
fn node(mb: &Mailbox, name: &str) -> NodeStatus {
    mb.read_node_status(name).unwrap().unwrap()
}

fn wait_for_phase(mb: &Mailbox, id: &str, phase: &str) {
    wait_until(&format!("{id} to enter {phase}"), || {
        mb.read_task_status(id).unwrap().is_some_and(|s| s.phase == phase)
    });
}

fn task_result(mb: &Mailbox, id: &str) -> TaskResult {
    mb.read_task_result(id).unwrap().expect("task result")
}

fn job(name: &str) -> TaskSpec {
    job_with_resources(name, 1, 1)
}

fn job_with_resources(name: &str, cpus: u32, ram_gb: u64) -> TaskSpec {
    TaskSpec {
        name: name.into(),
        resources: TaskResources { cpus, ram_gb, disk_gb: 0, ..TaskResources::default() },
        time_limit_sec: 30,
        ..TaskSpec::default()
    }
}

#[test]
fn rel_path_validation_rejects_traversal_and_absolute_paths() {
    assert!(validate_rel_path("datasets/batch-a/").is_ok());
    assert!(validate_rel_path("metrics.jsonl").is_ok());
    for bad in ["", "/etc/passwd", "../secret", "a/../b", "./a", "a/./b", "a/.", "bad\0name"] {
        assert!(validate_rel_path(bad).is_err(), "expected err for `{bad}`");
    }
}

#[test]
fn task_environment_rejects_unusable_entries() {
    let mut spec = TaskSpec::default();
    for (key, value) in [("", "value"), ("K=V", "value"), ("K\0", "v"), ("KEY", "v\0")] {
        spec.env = [(key.into(), value.into())].into();
        assert!(validate_task_spec(&spec).is_err());
    }
    spec.env = [("EMPTY".into(), "".into()), ("EXPR".into(), "a=b".into())].into();
    validate_task_spec(&spec).unwrap();
}

#[test]
fn eight_workers_racing_on_sixty_tasks_run_each_exactly_once() {
    let (tmp, mb) = temp_mailbox("mb");
    mb.ensure_layout().unwrap();

    // Count actual entries independently of write-once results and scratch.
    let script = r#"set -euo pipefail
echo attempt >> "$LEDGER/$PODLY_TASK_ID"
echo "$PODLY_TASK_ID:$PODLY_CPUS:$PODLY_RAM_GB" > ./output/done.txt"#;
    let ledger = tmp.path().join("attempts");
    fs::create_dir(&ledger).unwrap();
    let ids: Vec<String> = (0..60)
        .map(|i| {
            let mut spec = job_with_resources(&format!("job-{i}"), 2, 4);
            spec.env.insert("LEDGER".into(), ledger.display().to_string());
            submit(&mb, &spec, script)
        })
        .collect();

    let workers: Vec<_> =
        (0..8).map(|w| WorkerGuard::spawn(fast_worker_cfg(&format!("w{w}"), tmp.path()), None)).collect();

    assert_eq!(cluster_wait(&mb, &ids, fast_wait_opts(30)).unwrap(), 0);
    for id in &ids {
        assert_eq!(task_result(&mb, id).status, TerminalStatus::Succeeded);
        assert_eq!(read_output(&mb, id, "done.txt").trim(), format!("{id}:2:4"));
    }
    assert!(mb.list_queued_ids().unwrap().is_empty());

    drop(workers);
    for id in &ids {
        assert_eq!(fs::read(ledger.join(id)).unwrap(), b"attempt\n");
    }
    for ns in mb.list_nodes() {
        assert_eq!(ns.cpus_free, ns.cpus_total);
        assert_eq!(ns.ram_gb_free, ns.ram_gb_total);
        assert!(ns.running_tasks.is_empty());
    }
}

#[test]
fn gpu_disjoint_allocation_zero_gpu_masking_and_cpu_first_spill() {
    let (tmp, mb) = temp_mailbox("mb");
    let cfg = WorkerConfig {
        cpus: 16,
        ram_gb: 64,
        gpu_ids: vec![0, 1],
        gpu_model: Some("NVIDIA GPU".into()),
        tags: vec!["gpu".into(), "avx2".into()],
        ..fast_worker_cfg("gpu01", tmp.path())
    };
    let _gpu = WorkerGuard::spawn_online(cfg, None);

    let script = "set -euo pipefail\ntest \"$CUDA_DEVICE_ORDER\" = PCI_BUS_ID\necho \"$CUDA_VISIBLE_DEVICES\" > ./output/gpus.txt\nsleep 0.4";
    let ids: Vec<String> = (0..2)
        .map(|idx| {
            let mut spec = job_with_resources(&format!("gpu-job-{idx}"), 2, 4);
            spec.resources.gpus = 1;
            submit(&mb, &spec, script)
        })
        .collect();

    assert_eq!(cluster_wait(&mb, &ids, fast_wait_opts(15)).unwrap(), 0);

    let mut seen = BTreeSet::new();
    for id in &ids {
        for tok in read_output(&mb, id, "gpus.txt").trim().split(',') {
            let idx: u32 = tok.parse().unwrap();
            assert!(seen.insert(idx), "duplicate GPU assignment {idx}");
        }
    }
    assert_eq!(seen, BTreeSet::from([0, 1]));

    // Untargeted 0-GPU task on a GPU-only cluster runs on gpu01 with CUDA_VISIBLE_DEVICES=""
    let mask_script = "set -euo pipefail\nif [ \"${CUDA_VISIBLE_DEVICES+set}\" = set ] && [ -z \"$CUDA_VISIBLE_DEVICES\" ]; then echo masked > ./output/ok.txt; else exit 1; fi";
    let cid = submit(&mb, &job_with_resources("cpu-on-gpu", 2, 4), mask_script);
    assert_eq!(wait_one(&mb, &cid, 10), 0);
    assert_eq!(read_output(&mb, &cid, "ok.txt").trim(), "masked");

    // Add a CPU-only node: untargeted 0-GPU jobs prefer cpu01 first, and spill to gpu01 when cpu01 is full
    let cpu_cfg = WorkerConfig { cpus: 4, ram_gb: 16, ..fast_worker_cfg("cpu01", tmp.path()) };
    let _cpu = WorkerGuard::spawn_online(cpu_cfg, None);
    let pref_id =
        submit(&mb, &job_with_resources("prefer-cpu", 4, 8), r#"set -eu; test -z "$CUDA_VISIBLE_DEVICES"; sleep 0.5"#);
    wait_until("prefer-cpu claimed", || mb.read_task_status(&pref_id).unwrap().is_some());
    let spill_id = submit(&mb, &job_with_resources("spill-gpu", 4, 8), mask_script);
    assert_eq!(cluster_wait(&mb, &[pref_id.clone(), spill_id.clone()], fast_wait_opts(15)).unwrap(), 0);
    assert_eq!(task_result(&mb, &pref_id).node, "cpu01");
    assert_eq!(task_result(&mb, &spill_id).node, "gpu01");

    // Submission rejects a request beyond the registered capacity.
    let args =
        SubmitArgs { cmd: Some("echo hi".into()), gpus: Some(3), cpus: Some(1), ram_gb: Some(1), ..Default::default() };
    assert!(cluster_submit(&mb, tmp.path(), args).unwrap_err().to_string().contains("gpus 2 < 3"));
}

fn cluster_json(root: &Path, mb: &Mailbox, args: &[&str]) -> serde_json::Value {
    let out = cluster_cmd(root, mb.root()).args(args).arg("--json").output().unwrap();
    support::json(out, 0)
}

#[derive(Default)]
struct Objects {
    container: bool,
    volume: bool,
    refuse_volume: bool,
    stale_monitor: bool,
    removals: Vec<String>,
}

struct LocalPodman {
    root: tempfile::TempDir,
    objects: Mutex<Objects>,
}

impl LocalPodman {
    fn new() -> Arc<Self> {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("volumes")).unwrap();
        fs::create_dir(root.path().join("run")).unwrap();
        Arc::new(Self { root, objects: Mutex::default() })
    }
}

impl Podman for LocalPodman {
    fn output(&self, args: &[&str]) -> anyhow::Result<CmdOutput> {
        let mut objects = self.objects.lock();
        let args = args.strip_prefix(&["--remote=false"]).unwrap();
        let id = "a".repeat(64);
        let root = self.root.path();
        let stdout = match args {
            ["info", "--format", "{{json .Store}}"] => serde_json::to_string(&std::collections::BTreeMap::from([
                ("graphRoot", root.to_owned()),
                ("runRoot", root.join("run")),
                ("volumePath", root.join("volumes")),
            ]))?,
            ["ps", "--all", "--external", "--no-trunc", "--format", "json"] if objects.container => {
                format!(r#"[{{"Id":"{id}"}}]"#)
            }
            ["volume", "ls", "--format", "json"] if objects.volume => r#"[{"Name":"data","Driver":"local"}]"#.into(),
            ["ps", "--all", "--external", "--no-trunc", "--format", "json"] | ["volume", "ls", "--format", "json"] => {
                "[]".into()
            }
            ["rm", "--force", "--time=0", "--", cid] if *cid == id => {
                objects.removals.push(id);
                if std::mem::take(&mut objects.stale_monitor) {
                    return Ok(CmdOutput {
                        code: 125,
                        stdout: String::new(),
                        stderr: "monitor exited prematurely".into(),
                    });
                }
                objects.container = false;
                String::new()
            }
            ["volume", "rm", "--", "data"] => {
                assert!(!objects.container);
                objects.removals.push("data".into());
                // A successful command alone cannot authorize reuse.
                objects.volume = objects.refuse_volume;
                String::new()
            }
            _ => anyhow::bail!("unexpected command {args:?}"),
        };
        Ok(CmdOutput { code: 0, stdout, stderr: String::new() })
    }

    fn status(&self, _: &[&str]) -> anyhow::Result<i32> {
        anyhow::bail!("unexpected interactive command")
    }
    fn available(&self) -> bool {
        true
    }
}

fn registered_worker(root: &Path, node: &str, runner: Arc<LocalPodman>) -> WorkerGuard {
    let mut cfg = fast_worker_cfg(node, root);
    cfg.instance_prefix = Some(format!("registration-{node}:"));
    WorkerGuard::spawn_online(cfg, Some(runner))
}

fn nested_spec() -> TaskSpec {
    let mut spec = job("nested");
    spec.resources.nested_podman = true;
    spec
}

#[test]
fn two_workers_cannot_offer_the_same_nested_store() {
    let (tmp, mb) = temp_mailbox("mb");
    let runner = LocalPodman::new();
    let _first = registered_worker(tmp.path(), "oak", runner.clone());
    let _other = registered_worker(tmp.path(), "elm", runner);
    assert!(node(&mb, "oak").nested_podman);
    assert!(!node(&mb, "elm").nested_podman);
}

#[test]
fn preexisting_objects_block_only_nested_work_and_are_never_removed() {
    let (tmp, mb) = temp_mailbox("mb");
    let runner = LocalPodman::new();
    runner.objects.lock().volume = true;
    let _worker = registered_worker(tmp.path(), "oak", runner.clone());
    let mut spec = nested_spec();
    spec.resources.exclusive = true;
    let id = submit(&mb, &spec, "exit 10");
    let plain = submit(&mb, &job("plain"), "true");
    assert_eq!(wait_one(&mb, &plain, 5), 0);
    assert!(mb.read_claim(&id).unwrap().is_none());
    let snapshot = cluster_json(tmp.path(), &mb, &["status", &id]);
    assert_eq!(snapshot["scheduling"]["blocked_nodes"]["oak"], "nested_podman_blocked");
    assert!(runner.objects.lock().removals.is_empty());
}

#[test]
fn nested_build_temp_cleanup_preserves_delivered_output_and_symlink_targets() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, mb) = temp_mailbox("mb");
    let _worker = registered_worker(tmp.path(), "oak", LocalPodman::new());
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o500)).unwrap();
    let mut spec = nested_spec();
    spec.env.insert("OUTSIDE".into(), outside.display().to_string());
    let id = submit(
        &mb,
        &spec,
        r#"
        set -e
        mkdir -p tmp/buildah1/mnt/rootfs
        ln -s "$OUTSIDE" tmp/buildah1/mnt/link
        chmod 000 tmp/buildah1/mnt/rootfs
        chmod 100 tmp/buildah1/mnt
        echo keep >output/result
    "#,
    );
    assert_eq!(wait_one(&mb, &id, 5), 0);
    wait_until("workspace cleanup", || !tmp.path().join("sc-oak/work").join(&id).exists());
    assert_eq!(outside.metadata().unwrap().permissions().mode() & 0o777, 0o500);
    assert_eq!(read_output(&mb, &id, "result"), "keep\n");
}

#[test]
fn nested_preflight_rechecks_ownership_immediately_before_launch() {
    let (tmp, mb) = temp_mailbox("mb");
    let runner = LocalPodman::new();
    let _worker = registered_worker(tmp.path(), "oak", runner.clone());
    runner.objects.lock().container = true;
    let id = submit(&mb, &nested_spec(), "exit 10");
    wait_until("inventory blocked", || node(&mb, "oak").nested_podman_blocked);
    assert!(mb.is_queued(&id).unwrap());
    assert!(!mb.live(&id).unwrap().join("stdout.log").exists());
    assert!(runner.objects.lock().removals.is_empty());
}

fn gated_nested_task(mb: &Mailbox, root: &Path, after: &str) -> (String, std::path::PathBuf) {
    let gate = "touch ready; until test -e finish; do (( SECONDS < 10 )) || exit 1; sleep .03; done";
    let id = submit(mb, &nested_spec(), &format!("{gate}\n{after}"));
    let work = root.join("sc-oak/work").join(&id);
    wait_until("nested script", || work.join("ready").exists());
    (id, work)
}

#[test]
fn replacing_the_volume_directory_at_the_same_path_never_authorizes_cleanup() {
    let (tmp, mb) = temp_mailbox("mb");
    let runner = LocalPodman::new();
    let _worker = registered_worker(tmp.path(), "oak", runner.clone());
    let (id, work) = gated_nested_task(&mb, tmp.path(), "");
    let volumes = runner.root.path().join("volumes");
    fs::rename(&volumes, tmp.path().join("original")).unwrap();
    fs::create_dir(volumes).unwrap();
    runner.objects.lock().volume = true;
    fs::write(work.join("finish"), "").unwrap();
    assert_eq!(wait_one(&mb, &id, 5), 2);
    assert!(mb.read_task_result(&id).unwrap().is_none());
    assert!(runner.objects.lock().removals.is_empty());
}

#[test]
fn nested_cleanup_reconciles_stale_monitor_and_checks_final_inventory() {
    for refuse_volume in [false, true] {
        let (tmp, mb) = temp_mailbox("mb");
        let root = tmp.path();
        let runner = LocalPodman::new();
        let _worker = registered_worker(root, "oak", runner.clone());
        let (first, work) = gated_nested_task(&mb, root, "echo done >output/result");
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(work.join("nested-podman.json")).unwrap()).unwrap();
        assert_eq!(record["claim"]["execution"], mb.read_claim(&first).unwrap().unwrap().instance_id);
        assert_eq!(record["store"]["graphRoot"], runner.root.path().to_str().unwrap());
        *runner.objects.lock() =
            Objects { container: true, volume: true, stale_monitor: true, refuse_volume, ..Objects::default() };
        let next = submit(&mb, &nested_spec(), "true");
        fs::write(work.join("finish"), "").unwrap();
        if refuse_volume {
            assert_eq!(wait_one(&mb, &first, 5), 2);
            assert_eq!(mb.read_task_status(&first).unwrap().unwrap().phase, "cleanup_unconfirmed");
            assert!(mb.read_task_result(&first).unwrap().is_none());
            assert!(work.join("output/result").is_file());
            assert!(!mb.output_dir(&first).unwrap().is_some());
            let plain = submit(&mb, &job("plain"), "true");
            assert_eq!(wait_one(&mb, &plain, 5), 0);
            assert!(mb.read_claim(&next).unwrap().is_none());
            assert_eq!(node(&mb, "oak").nested_podman_task, Some(first));
        } else {
            assert_eq!(wait_one(&mb, &first, 5), 0);
            assert_eq!(read_output(&mb, &first, "result"), "done\n");
            assert_eq!(wait_one(&mb, &next, 5), 0);
        }
        assert_eq!(runner.objects.lock().removals, ["a".repeat(64), "a".repeat(64), "data".into()]);
    }
}

#[test]
fn nested_slot_is_local_to_one_worker_and_does_not_block_shell_jobs() {
    let (tmp, mb) = temp_mailbox("mb");
    let root = tmp.path();
    let _oak = registered_worker(root, "oak", LocalPodman::new());
    let _elm = registered_worker(root, "elm", LocalPodman::new());
    let _plain = WorkerGuard::spawn_online(fast_worker_cfg("plain", root), None);
    let cluster = |args: &[&str]| cluster_json(root, &mb, args);
    let running = cluster(&[
        "submit",
        "--node",
        "oak",
        "--nested-podman",
        "--cmd",
        "until test -e finish; do (( SECONDS < 15 )) || exit 1; sleep 0.05; done",
    ]);
    let first = running["task_id"].as_str().unwrap();
    wait_until("oak slot held", || {
        node(&mb, "oak").nested_podman_task.as_deref() == Some(first)
            && mb.read_task_status(first).unwrap().is_some_and(|s| s.phase == "running")
    });
    let spec = mb.read_task_spec(first).unwrap().unwrap();
    assert!(spec.resources.nested_podman && !spec.resources.exclusive);

    fs::write(root.join("nested.json"), r#"{"resources":{"nested_podman":true}}"#).unwrap();
    let pinned = cluster(&["submit", "--node", "oak", "--spec", "nested.json", "--cmd", "true"]);
    assert_eq!(pinned["blocked_nodes"]["oak"], "nested_podman_busy");
    let second = pinned["task_id"].as_str().unwrap();
    let other = cluster(&["submit", "--nested-podman", "--cmd", "true"]);
    assert_eq!(other["available_nodes"], serde_json::Value::from(vec!["elm"]));
    assert_eq!(other["matching_nodes"], serde_json::Value::from(vec!["elm", "oak"]));
    let any = other["task_id"].as_str().unwrap();
    assert_eq!(wait_one(&mb, any, 5), 0);
    assert_eq!(task_result(&mb, any).node, "elm");

    let shell = cluster(&["submit", "--node", "oak", "--cmd", "true"]);
    let ordinary = shell["task_id"].as_str().unwrap();
    assert_eq!(wait_one(&mb, ordinary, 5), 0);
    assert!(mb.read_claim(second).unwrap().is_none());
    assert_eq!(cluster(&["status", second])["scheduling"]["blocked_nodes"]["oak"], "nested_podman_busy");
    fs::write(root.join("sc-oak/work").join(first).join("finish"), "").unwrap();
    assert_eq!(wait_one(&mb, first, 5), 0);
    assert_eq!(wait_one(&mb, second, 5), 0);
    assert_eq!(task_result(&mb, second).node, "oak");
}

#[test]
fn pinned_exclusive_waits_while_unpinned_can_use_another_worker() {
    let (tmp, mb) = temp_mailbox("mb");
    let root = tmp.path();
    let _a = WorkerGuard::spawn_online(fast_worker_cfg("oak", root), None);
    let _b = WorkerGuard::spawn_online(fast_worker_cfg("elm", root), None);
    let mut busy = job("busy");
    busy.target_node = Some("oak".into());
    let first = submit(&mb, &busy, "until test -e finish; do (( SECONDS < 15 )) || exit 1; sleep 0.05; done");
    wait_until("oak busy", || {
        node(&mb, "oak").running_tasks.contains(&first)
            && mb.read_task_status(&first).unwrap().is_some_and(|s| s.phase == "running")
    });
    let cluster = |args: &[&str]| cluster_json(root, &mb, args);
    let pinned = cluster(&["submit", "--node", "oak", "--exclusive", "--cmd", "true", "--dry-run"]);
    assert_eq!(pinned["matching_nodes"], serde_json::Value::from(vec!["oak"]));
    assert_eq!(pinned["available_nodes"], serde_json::Value::Array(Vec::new()));
    assert_eq!(pinned["blocked_nodes"]["oak"], "other_jobs_running");
    assert_eq!(pinned["drain_target"], "oak");
    let exclusive = ["submit", "--node", "oak", "--exclusive", "--cmd", "true"];
    let canceled = cluster(&exclusive);
    wait_until("oak draining", || node(&mb, "oak").draining);
    mb.cancel_task(canceled["task_id"].as_str().unwrap()).unwrap();
    let sibling = submit(&mb, &busy, "true");
    assert_eq!(wait_one(&mb, &sibling, 5), 0);
    assert_eq!(task_result(&mb, &sibling).node, "oak");
    assert!(mb.read_task_result(&first).unwrap().is_none());

    let queued = cluster(&exclusive);
    let id = queued["task_id"].as_str().unwrap();
    let detail = cluster(&["status", id]);
    assert_eq!(detail["queued"], true);
    assert_eq!(detail["scheduling"]["blocked_nodes"], pinned["blocked_nodes"]);
    let free = cluster(&["submit", "--exclusive", "--cmd", "true"]);
    assert_eq!(free["available_nodes"], serde_json::Value::from(vec!["elm"]));
    let other = free["task_id"].as_str().unwrap();
    assert_eq!(wait_one(&mb, other, 5), 0);
    assert_eq!(task_result(&mb, other).node, "elm");
    assert!(mb.read_claim(id).unwrap().is_none());
    fs::write(root.join("sc-oak/work").join(&first).join("finish"), "").unwrap();
    assert_eq!(wait_one(&mb, id, 5), 0);
    assert_eq!(task_result(&mb, id).node, "oak");
}

#[test]
fn exclusive_mode_drains_without_starvation_and_runs_alone() {
    let (tmp, mb, _w) = start_single_worker();

    let marker = tmp.path().join("active.log");
    let mk_script = |tag: &str, sleep: &str| {
        format!("echo {tag}-start >> '{}'\n{sleep}\necho {tag}-end >> '{}'", marker.display(), marker.display())
    };
    let id1 = submit(&mb, &job_with_resources("shared-1", 2, 4), &mk_script("s1", "sleep 0.4"));
    wait_until("the first task", || marker.exists());

    let mut ex = job_with_resources("exclusive-1", 2, 4);
    ex.resources.exclusive = true;
    let id_ex = submit(&mb, &ex, &mk_script("ex", "sleep 0.25"));
    let id2 = submit(&mb, &job_with_resources("shared-2", 2, 4), &mk_script("s2", ""));

    assert_eq!(cluster_wait(&mb, &[id1, id_ex, id2], fast_wait_opts(15)).unwrap(), 0);

    let log = fs::read_to_string(&marker).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    let pos = |x: &str| lines.iter().position(|l| *l == x).unwrap();
    assert!(pos("s1-end") < pos("ex-start"), "log: {lines:?}");
    assert!(pos("ex-end") < pos("s2-start"), "log: {lines:?}");
}

#[test]
fn an_exclusive_job_does_not_overtake_earlier_ones() {
    let (tmp, mb, cfg) = worker_fixture();
    let order = tmp.path().join("order");
    let ids = ["a1", "a2", "x1", "b1", "x2"].map(|name| {
        let mut spec = job(name);
        spec.resources.exclusive = name.starts_with('x');
        submit(&mb, &spec, &format!("echo {name} >>'{}'; sleep .1", order.display()))
    });
    let _worker = WorkerGuard::spawn_online(WorkerConfig { cpus: 1, ..cfg }, None);
    assert_eq!(cluster_wait(&mb, &ids, fast_wait_opts(15)).unwrap(), 0);
    assert_eq!(fs::read_to_string(order).unwrap(), "a1\na2\nx1\nb1\nx2\n");
}

#[test]
fn dataset_copies_are_private_and_cannot_follow_links_outside_the_share() {
    let (tmp, mb) = temp_mailbox("mb");
    let data = tmp.path().join("data");
    fs::create_dir_all(data.join("nested")).unwrap();
    fs::write(data.join("file"), "before").unwrap();
    std::os::unix::fs::symlink("../file", data.join("nested/link")).unwrap();
    let cfg = WorkerConfig { shared_data: Some(data.clone()), ..fast_worker_cfg("oak", tmp.path()) };
    let work = cfg.scratch.join("work");
    let _worker = WorkerGuard::spawn_online(cfg, None);
    let mut spec = job("data");
    spec.shared_data = vec!["nested/link".into(), "nested/".into()];
    let first = submit(&mb, &spec, "while ! test -e tmp/go; do sleep .05; done; cat data/nested/link >output/seen");
    wait_for_phase(&mb, &first, "running");
    let copy = work.join(&first).join("data/nested/link");
    assert!(copy.metadata().unwrap().permissions().readonly());
    fs::write(data.join("file"), "after").unwrap();
    fs::write(work.join(&first).join("tmp/go"), "").unwrap();
    assert_eq!(wait_one(&mb, &first, 5), 0);
    assert_eq!(read_output(&mb, &first, "seen"), "before");

    fs::write(tmp.path().join("secret"), "outside").unwrap();
    std::os::unix::fs::symlink("../../secret", data.join("nested/escape")).unwrap();
    let second = submit(&mb, &spec, "exit 0");
    assert_eq!(wait_one(&mb, &second, 5), 1);
    assert!(task_result(&mb, &second).error.unwrap().contains("escapes"));
}

#[test]
fn dataset_staging_respects_cancellation_and_time_limit_before_spawn() {
    let (tmp, mb) = temp_mailbox("mb");
    let data = tmp.path().join("data");
    fs::create_dir(&data).unwrap();
    // A sparse file reads for far longer than either deadline. Only the part
    // copied before the job stops occupies space.
    fs::File::create(data.join("large")).unwrap().set_len(1 << 40).unwrap();
    let cfg = WorkerConfig { shared_data: Some(data), ..fast_worker_cfg("oak", tmp.path()) };
    let work = cfg.scratch.join("work");
    let _worker = WorkerGuard::spawn_online(cfg, None);
    let mut spec = job("staging");
    spec.shared_data = vec!["large".into()];
    let cancel = submit(&mb, &spec, "echo unexpected");
    wait_for_phase(&mb, &cancel, "staging");
    wait_until("copy started", || work.join(&cancel).join("data/large").exists());
    mb.cancel_task(&cancel).unwrap();
    spec.time_limit_sec = 1;
    let timeout = submit(&mb, &spec, "echo unexpected");
    for (id, status) in [(cancel, TerminalStatus::Canceled), (timeout, TerminalStatus::TimedOut)] {
        wait_until("result during a dataset copy", || mb.read_task_result(&id).unwrap().is_some());
        assert_eq!(task_result(&mb, &id).status, status);
        assert!(!mb.live(&id).unwrap().join("stdout.log").exists());
        wait_until("partial copy removed", || !work.join(&id).exists());
    }
}

#[test]
fn timeouts_grandchild_kill_sigterm_escalation_and_cancel() {
    let (tmp, mb, _w) = start_single_worker();

    // 1. wall_sec timeout kills parent AND grandchild + escalates SIGTERM trap to SIGKILL
    let mut s_wall = job_with_resources("wall-hang", 1, 2);
    s_wall.time_limit_sec = 1;
    let pid_file = tmp.path().join("grandchild.pid");
    let id_wall = submit(&mb, &s_wall, &format!("trap '' TERM\nsleep 60 &\necho $! > '{}'\nwait", pid_file.display()));
    assert_eq!(wait_one(&mb, &id_wall, 10), 1);
    assert_eq!(task_result(&mb, &id_wall).status, TerminalStatus::TimedOut);
    if let Ok(pstr) = fs::read_to_string(&pid_file) {
        let gpid: i32 = pstr.trim().parse().unwrap();
        thread::sleep(Duration::from_millis(100));
        #[allow(unsafe_code)]
        let alive = unsafe { libc::kill(gpid, 0) == 0 };
        assert!(!alive, "grandchild PID {gpid} survived process-group kill");
    }

    // A quiet job can finish within its time limit.
    let quiet: TaskSpec = serde_json::from_str(r#"{"time_limit_sec":10}"#).unwrap();
    let id = submit(&mb, &quiet, "sleep 1.2; echo done > task.log");
    assert_eq!(wait_one(&mb, &id, 5), 0);

    // Cancel running task + cancel queued task
    let id_run = submit(&mb, &job_with_resources("cancel-me", 1, 2), "sleep 30");
    wait_until("cancel-me claimed", || mb.read_task_status(&id_run).unwrap().is_some());
    assert_eq!(mb.cancel_task(&id_run).unwrap(), CancelOutcome::SignaledRunning);
    assert_eq!(wait_one(&mb, &id_run, 10), 2);
    assert_eq!(task_result(&mb, &id_run).status, TerminalStatus::Canceled);

    let mut s_q = job_with_resources("cancel-queued", 1, 2);
    s_q.target_node = Some("nonexistent".into());
    let id_q = submit(&mb, &s_q, "echo no");
    assert_eq!(mb.cancel_task(&id_q).unwrap(), CancelOutcome::CanceledQueued);
    assert_eq!(task_result(&mb, &id_q).status, TerminalStatus::Canceled);
}

#[test]
fn cancel_reaches_a_separate_timeout_process_group() {
    let (tmp, mb, _worker) = start_single_worker();
    let file = tmp.path().join("timeout.pid");
    let script = format!("timeout 30 sh -c 'echo $$ > {}; exec sleep 20' & wait", file.display());
    let id = submit(&mb, &job("timeout"), &script);
    wait_until("timeout child started", || fs::read_to_string(&file).is_ok_and(|s| !s.trim().is_empty()));
    let pid = fs::read_to_string(file).unwrap();
    mb.cancel_task(&id).unwrap();
    assert_eq!(wait_one(&mb, &id, 5), 2);
    wait_until("timeout child exited", || !Path::new("/proc").join(pid.trim()).exists());
}

mod supervision {
    use std::process::Command;

    use super::*;

    #[test]
    fn detached_writer_finishes_before_collection_without_blocking_a_sibling() {
        let (tmp, mb, _worker) = start_single_worker();
        let script = r#"
            setsid bash -c '
                touch ready
                until test -e release; do
                    (( SECONDS < 10 )) || exit 1
                    sleep 0.03
                done
                echo final >output/late
            ' </dev/null >/dev/null 2>&1 &
            exit 0
        "#;
        let id = submit(&mb, &job("writer"), script);
        let work = tmp.path().join("sc-n1/work").join(&id);
        wait_until("detached writer", || work.join("ready").exists());
        let sibling = submit(&mb, &job("sibling"), "true");
        assert_eq!(wait_one(&mb, &sibling, 5), 0);
        assert!(mb.read_task_result(&id).unwrap().is_none());
        fs::File::create_new(work.join("release")).unwrap();
        assert_eq!(wait_one(&mb, &id, 5), 0);
        assert_eq!(read_output(&mb, &id, "late"), "final\n");
    }

    // Observe the lifetime of the process itself even after workspace removal.
    // The lock is held until the detached process closes its last descriptor.
    fn detached_sleeper(mb: &Mailbox, root: &Path, ignore_term: bool) -> (String, fs::File) {
        let mut spec = job("sleeper");
        spec.env.insert("PROBE".into(), root.display().to_string());
        let trap = if ignore_term { r#"trap "" TERM"# } else { "" };
        let script = format!(
            r#"
            setsid bash -ec '
                {trap}
                exec 9>"$PROBE/lease"
                flock 9
                touch "$PROBE/ready"
                exec sleep 15
            ' </dev/null >/dev/null 2>&1 &
            exit 0
        "#
        );
        let id = submit(mb, &spec, &script);
        wait_until("detached sleeper", || root.join("ready").exists());
        let lease = fs::File::open(root.join("lease")).unwrap();
        assert!(matches!(lease.try_lock(), Err(fs::TryLockError::WouldBlock)));
        (id, lease)
    }

    #[test]
    fn grace_expiry_kills_a_detached_sleeper_and_warns() {
        let (tmp, mb) = temp_mailbox("mb");
        let cfg = WorkerConfig { descendant_grace: Duration::from_millis(200), ..fast_worker_cfg("n1", tmp.path()) };
        let _worker = WorkerGuard::spawn_online(cfg, None);
        let (id, lease) = detached_sleeper(&mb, tmp.path(), true);
        assert_eq!(wait_one(&mb, &id, 5), 0);
        lease.try_lock().unwrap();
        let result = task_result(&mb, &id);
        assert_eq!((result.status, result.error), (TerminalStatus::Succeeded, None));
        assert!(matches!(result.warnings.as_slice(), [only] if only.contains("still running")));
    }

    #[test]
    fn cancellation_interrupts_descendant_grace() {
        let (tmp, mb, _worker) = start_single_worker();
        let (id, lease) = detached_sleeper(&mb, tmp.path(), true);
        assert_eq!(mb.cancel_task(&id).unwrap(), CancelOutcome::SignaledRunning);
        assert_eq!(wait_one(&mb, &id, 5), 2);
        lease.try_lock().unwrap();
    }

    #[test]
    fn worker_death_stops_detached_work_but_preserves_ownership() {
        let (tmp, mb) = temp_mailbox("mb");
        // Finish publishing the database identity before polling the worker's heartbeat.
        mb.ensure_layout().unwrap();
        let worker = WorkerProcess::start(tmp.path(), mb.root());
        wait_until("worker online", || mb.read_node_status("n1").unwrap().is_some());
        let (id, lease) = detached_sleeper(&mb, tmp.path(), false);
        drop(worker);
        wait_until("detached process exit", || lease.try_lock().is_ok());
        assert_unresolved(&mb, &id);
    }

    #[test]
    fn lost_supervisor_report_withholds_result_workspace_and_capacity() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, mb, mut cfg) = worker_fixture();
        cfg.supervisor_exe = tmp.path().join("broken-supervisor");
        // Consume the launch request and exit successfully without a report.
        fs::write(&cfg.supervisor_exe, "#!/bin/sh\nread -r request\nexit 0\n").unwrap();
        fs::set_permissions(&cfg.supervisor_exe, fs::Permissions::from_mode(0o700)).unwrap();
        let work = cfg.scratch.join("work");
        let worker = WorkerGuard::spawn_online(cfg, None);
        let id = submit(&mb, &job_with_resources("lost", 8, 1), "true");
        wait_for_phase(&mb, &id, "cleanup_unconfirmed");
        // A live worker can still heartbeat while this task needs intervention.
        let wait = cluster_cmd(tmp.path(), mb.root()).args(["wait", &id, "--timeout", "2", "--json"]).output().unwrap();
        let json = support::json(wait, 2);
        assert_eq!(json["error"], "cleanup_unconfirmed");
        assert_eq!(json["task_id"], id);
        let logs = Command::new("timeout")
            .env("PODLY_MAILBOX", mb.root())
            .args(["2", env!("CARGO_BIN_EXE_podly"), "cluster", "logs", "-f", &id])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&logs.stderr).contains("processes may survive"));
        drop(worker);
        assert_unresolved(&mb, &id);
        assert!(work.join(&id).is_dir());
        assert_eq!(node(&mb, "n1").cpus_free, 0);
    }

    #[test]
    fn issuer_dies_with_a_complete_launch_buffered() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "PODLY_TEST_DELAYED_SUPERVISOR";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = Path::new(&root);
            let mut cfg = fast_worker_cfg("n1", root);
            cfg.supervisor_exe = root.join("delay");
            run_worker(cfg, None, Arc::new(AtomicBool::new(false))).unwrap();
            return;
        }
        let (tmp, mb) = temp_mailbox("mb");
        let shim = tmp.path().join("delay");
        // Keep the pipe unread until the issuer has sent its delimiter and died.
        fs::write(
            &shim,
            r#"#!/bin/bash
            until test -e release; do
                (( SECONDS < 15 )) || exit 1
                sleep .02
            done
            "$PODLY_HELPER" "$@" >report && touch settled
        "#,
        )
        .unwrap();
        fs::set_permissions(shim, fs::Permissions::from_mode(0o700)).unwrap();
        let mut worker = WorkerProcess(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "supervision::issuer_dies_with_a_complete_launch_buffered"])
                .env(CHILD, tmp.path())
                .env("PODLY_HELPER", env!("CARGO_BIN_EXE_podly"))
                .spawn()
                .unwrap(),
        );
        let id = submit(&mb, &job("pending"), "touch started");
        let work = tmp.path().join("sc-n1/work").join(&id);
        wait_for_phase(&mb, &id, "running");
        worker.0.kill().unwrap();
        worker.0.wait().unwrap();
        assert_unresolved(&mb, &id);
        fs::write(work.join("release"), "").unwrap();
        wait_until("delayed helper settled", || work.join("settled").exists());
        assert!(fs::read_to_string(work.join("report")).unwrap().contains("LaunchFailed"));
        assert!(!work.join("started").exists());
        assert_unresolved(&mb, &id);
    }

    fn assert_unresolved(mb: &Mailbox, id: &str) {
        let instance = mb.read_task_status(id).unwrap().unwrap().instance_id;
        assert!(!support::state(mb).unwrap().snapshot().unwrap().1.workers()[&instance].retired);
        assert!(mb.read_task_result(id).unwrap().is_none());
    }
}

#[test]
fn complete_delivery_required_files_and_symlink_escape() {
    let (_tmp, mb, _w) = start_single_worker();

    let s_cap = job_with_resources("all-files", 1, 2);
    let id_cap = submit(
        &mb,
        &s_cap,
        "set -euo pipefail\necho small > ./output/small.txt\ndd if=/dev/zero of=./output/huge.bin bs=1048576 count=2 2>/dev/null\necho done-line",
    );

    // A link counts as the file it stands for. Nobody looks where it points.
    let mut s_link = job("required-link");
    s_link.outputs.required_files = vec!["data".into()];
    let id_link = submit(&mb, &s_link, "ln -s nowhere output/data");

    let mut s_req = job_with_resources("req-miss", 1, 2);
    s_req.outputs.required_files = vec!["must_exist.json".into()];
    let id_req = submit(&mb, &s_req, "echo ok");

    let id_failed = submit(&mb, &s_req, "echo partial > output/part; exit 9");
    let id_sym = submit(
        &mb,
        &job_with_resources("sym-escape", 1, 2),
        "echo keep > output/keep; ln -s /etc/hosts output/escape.txt; mkdir output/real; \
         ln -s real output/folder; ln -s keep output/inside.txt; ln -s ../tmp/gone output/broken; mkfifo output/pipe",
    );

    let root_link = submit(&mb, &job("link"), "echo bad > tmp/metrics; rmdir output; ln -s tmp output");

    let ids = [id_cap.clone(), id_req.clone(), id_sym.clone(), id_failed.clone(), root_link.clone()];
    assert_eq!(cluster_wait(&mb, &ids, fast_wait_opts(20)).unwrap(), 1);

    let r_cap = task_result(&mb, &id_cap);
    assert_eq!(r_cap.status, TerminalStatus::Succeeded);
    assert_eq!(r_cap.output_files, vec!["huge.bin", "small.txt"]);
    assert_eq!(r_cap.output_sizes, [2 << 20, 6]);
    assert!(r_cap.local_artifacts_dir.is_none());
    assert!(r_cap.stdout_tail.contains("done-line"));

    let r_req = task_result(&mb, &id_req);
    assert_eq!(r_req.status, TerminalStatus::Failed);
    assert!(r_req.error.unwrap().contains("missing required output"));

    let failed = task_result(&mb, &id_failed);
    assert_eq!(failed.error.as_deref(), Some("the script exited with code 9"));
    assert_eq!(read_output(&mb, &id_failed, "part"), "partial\n");

    let linked = task_result(&mb, &root_link);
    assert_eq!(linked.status, TerminalStatus::Failed);
    assert!(linked.output_files.is_empty());

    let r_sym = task_result(&mb, &id_sym);
    assert_eq!(r_sym.status, TerminalStatus::Succeeded);
    assert_eq!(r_sym.output_files, ["broken", "escape.txt", "folder", "inside.txt", "keep"]);
    let output = mb.output_dir(&id_sym).unwrap().unwrap();
    for (link, target) in
        [("broken", "../tmp/gone"), ("escape.txt", "/etc/hosts"), ("folder", "real"), ("inside.txt", "keep")]
    {
        assert_eq!(fs::read_link(output.join(link)).unwrap(), Path::new(target));
    }
    assert!(matches!(r_sym.warnings.as_slice(), [only] if only.ends_with("links: pipe")), "{:?}", r_sym.warnings);
    assert_eq!(wait_one(&mb, &id_link, 5), 0);
}

#[test]
fn a_script_runs_with_the_program_it_names() {
    let (tmp, mb, _worker) = start_single_worker();
    let submit = |name: &str, script: &str| mb.submit_task(&job(name), script.as_bytes(), &[]).unwrap();
    let ids = [
        submit("env", "#!/usr/bin/env python3\nimport sys\nprint('from python', sys.argv)\n"),
        submit("argument", "#!/bin/sh -e\nfalse\necho not reached\n"),
        submit("missing", "#!/no/such/program\n"),
        submit("killed", "#!/bin/sh\nkill -9 $$\n"),
        submit("child", "bash -c 'kill -9 $$'"),
    ];
    cluster_wait(&mb, &ids, fast_wait_opts(20)).unwrap();
    let [python, argument, missing, killed, child] = ids.map(|id| task_result(&mb, &id));
    assert_eq!(python.stdout_tail.trim(), "from python ['./run.sh']");
    assert_eq!((argument.exit_code, argument.stdout_tail.trim()), (Some(1), ""));
    assert!(missing.error.unwrap().contains("`/no/such/program`"));
    assert!(killed.error.unwrap().contains("killed (signal 9)"));
    assert!(child.error.unwrap().contains("code 137"));
    // Read-only folders do not keep a finished job's workspace on disk.
    let id = submit("read-only", "mkdir -p tmp/a/b && touch tmp/a/b/c && chmod 500 tmp/a/b tmp/a");
    assert_eq!(wait_one(&mb, &id, 5), 0);
    let work = tmp.path().join("sc-n1/work").join(&id);
    wait_until("workspace removed", || !work.exists());
}

#[test]
fn heartbeats_attribute_load_to_each_job() {
    let (_tmp, mb, _worker) = start_single_worker();
    let busy = submit(&mb, &job("busy"), "while :; do :; done");
    let memory = "exec python3 -c 'import time; keep = bytearray(300 << 20); time.sleep(60)'";
    let idle = submit(&mb, &job("idle"), memory);
    wait_until("usage of both jobs", || {
        let usage = node(&mb, "n1").task_usage;
        let of = |id: &String| usage.get(id).map_or((None, None), |u| (u.cpu_percent, u.ram_percent));
        // Each job reserved one CPU and 1 GB.
        let (busy, idle) = (of(&busy), of(&idle));
        busy.0 > Some(20) && busy.1 < Some(10) && idle.0 < Some(20) && (Some(25)..Some(45)).contains(&idle.1)
    });
    mb.cancel_task(&busy).unwrap();
    mb.cancel_task(&idle).unwrap();
}

#[test]
fn opening_dev_stdout_keeps_earlier_output() {
    let (_tmp, mb, _worker) = start_single_worker();
    let script = "echo one; echo two >/dev/stdout; echo three; echo a >&2; echo b >/dev/stderr\n\
                  head -c 3000000 /dev/zero | tr '\\0' x; echo; echo end";
    let id = submit(&mb, &job("streams"), script);
    assert_eq!(wait_one(&mb, &id, 10), 0);
    let log = |args: &[&str]| {
        let out = cluster_cmd(mb.root(), mb.root()).args(["logs", &id]).args(args).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let out = log(&[]);
    assert!(out.starts_with("one\ntwo\nthree\nxxx") && out.ends_with("x\nend\n"));
    assert_eq!(out.len(), 3_000_019);
    assert_eq!(log(&["--stderr"]), "a\nb\n");
}

#[test]
fn a_worker_without_its_data_folder_waits_and_leaves_no_files() {
    let (tmp, mb, mut cfg) = worker_fixture();
    let (data, away) = (tmp.path().join("data"), tmp.path().join("away"));
    fs::create_dir(&data).unwrap();
    cfg.shared_data = Some(data.clone());
    let _worker = WorkerGuard::spawn_online(cfg, None);
    fs::rename(&data, &away).unwrap();
    let id = submit(&mb, &job("waits"), "true");
    let revision =
        || podly_db::Database::open(mb.root().join("schedule-v1")).unwrap().snapshot().unwrap().version().revision();
    let before = revision();
    wait_until("the worker to notice", || node(&mb, "n1").data_lost);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(revision(), before);
    fs::rename(&away, &data).unwrap();
    assert_eq!(wait_one(&mb, &id, 5), 0);
}

#[test]
fn worker_retries_a_temporarily_unreadable_queued_spec() {
    let (_tmp, mb, cfg) = worker_fixture();
    let id = submit(&mb, &job("delayed"), "true");
    let path = mb.bundle_dir(&id).unwrap().join("task.json");
    let spec = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    let _worker = WorkerGuard::spawn_online(cfg, None);
    let other = submit(&mb, &job("visible"), "true");
    assert_eq!(wait_one(&mb, &other, 5), 0);
    fs::write(path, spec).unwrap();
    assert_eq!(wait_one(&mb, &id, 3), 0);
}

#[test]
fn worker_retries_output_and_result_writes_before_cleaning_up() {
    let (_tmp, mb, mut cfg) = worker_fixture();
    cfg.instance_prefix = Some("registration:".into());
    let mut spec = job("retry");
    spec.resources.nested_podman = true;
    let id = submit(&mb, &spec, "echo ok > output/file; until test -f go; do sleep 0.02; done");
    let work = cfg.scratch.join("work").join(&id);
    let _worker = WorkerGuard::spawn_online(cfg, Some(LocalPodman::new()));
    wait_until("running", || work.join("output/file").exists());
    let delivery = fs::read_dir(mb.root().join("delivery")).unwrap().next().unwrap().unwrap().path();
    fs::write(delivery.join("output"), "blocked").unwrap();
    // Readable, but no decision can be recorded.
    let database = mb.root().join("schedule-v1");
    fs::set_permissions(&database, fs::Permissions::from_mode(0o500)).unwrap();
    fs::write(work.join("go"), "").unwrap();
    wait_for_phase(&mb, &id, "finishing");
    fs::remove_file(delivery.join("output")).unwrap();
    wait_until("output copy", || delivery.join("output/file").is_file());
    assert!(work.join("output/file").is_file());
    let snapshot = mb.read_node_status("n1");
    fs::set_permissions(&database, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(snapshot.unwrap().unwrap().nested_podman_task.as_ref(), Some(&id));
    assert_eq!(wait_one(&mb, &id, 5), 0);
    assert_eq!(read_output(&mb, &id, "file"), "ok\n");
    wait_until("scratch cleanup", || !work.exists());
}

#[test]
fn wait_uses_heartbeat_progress_despite_clock_skew() {
    let (_tmp, mb) = temp_mailbox("mb");
    let heartbeat = |node, instance, seq| NodeStatus {
        heartbeat_seq: seq,
        heartbeat_utc: "2020-01-01T00:00:00Z".into(),
        ..node_status(node, instance, "online")
    };
    let dead_id = submit(&mb, &job_with_resources("dead-worker-job", 1, 2), "sleep 1");
    assert!(mb.try_claim(&dead_id, "ghost", "g1").unwrap());
    mb.write_node_status(&heartbeat("ghost", "g1", 42)).unwrap();
    mb.write_task_status(&task_status(&dead_id, "ghost", "g1", "running")).unwrap();
    let wait_dead = |id: &String, poll_ms: u64, dead_ms: u64| {
        cluster_wait(
            &mb,
            std::slice::from_ref(id),
            WaitOptions {
                poll_interval: Duration::from_millis(poll_ms),
                dead_after: Duration::from_millis(dead_ms),
                ..WaitOptions::default()
            },
        )
        .unwrap()
    };
    assert_eq!(wait_dead(&dead_id, 30, 150), 2);

    // Clock-skew immunity: heartbeat_utc years in the past, but heartbeat_seq advances -> succeeds
    let skew_id = submit(&mb, &job_with_resources("skew-job", 1, 2), "echo ok");
    assert!(mb.try_claim(&skew_id, "skewed", "sk1").unwrap());
    mb.write_task_status(&task_status(&skew_id, "skewed", "sk1", "running")).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            // Beat for longer than the limit below, with room for a busy machine.
            for seq in 1..=8u64 {
                mb.write_node_status(&heartbeat("skewed", "sk1", seq)).unwrap();
                thread::sleep(Duration::from_millis(100));
            }
            let r = TaskResult {
                exit_code: Some(0),
                elapsed_sec: 1,
                ..TaskResult::new(skew_id.clone(), "skew-job".into(), "skewed".into(), TerminalStatus::Succeeded)
            };
            mb.write_task_result(&r).unwrap();
        });
        assert_eq!(wait_dead(&skew_id, 20, 600), 0);
    });
}

#[test]
fn cli_stages_inputs_and_delivers_output_with_a_real_worker() {
    let (tmp, mb) = temp_mailbox("mb");
    let root = tmp.path();
    fs::create_dir(root.join("data")).unwrap();
    fs::write(root.join("data/suffix"), "-cluster").unwrap();
    fs::write(root.join("msg"), "hello").unwrap();
    let _worker = WorkerProcess(
        worker(root, mb.root(), "local1")
            .args(["--scratch", "sc", "--shared-data", "data", "--cpus", "2", "--ram-gb", "4"])
            .spawn()
            .unwrap(),
    );
    wait_until("local1 online", || mb.read_node_status("local1").ok().flatten().is_some_and(|s| s.state == "online"));
    let cmd = r#"cat input/msg data/suffix > "$TMPDIR/reply"
        mv "$TMPDIR/reply" output/
        echo ran:$PODLY_TASK_ID:$PODLY_CPUS"#;
    let mut args = vec!["submit", "--cpus", "2", "--shared-data", "suffix", "--input", "msg"];
    args.extend(["--require-output", "reply", "--cmd", cmd, "--wait", "--timeout", "15"]);
    let result = cluster_json(root, &mb, &args);
    let id = result["task_id"].as_str().unwrap();
    assert_eq!(read_output(&mb, id, "reply"), "hello-cluster");
    let logs = cluster_cmd(root, mb.root()).args(["logs", "-f", id]).output().unwrap();
    assert_eq!(String::from_utf8(logs.stdout).unwrap(), format!("ran:{id}:2\n"));
}

#[test]
fn wait_any_timeout_and_cancel_never_touch_host_podman() {
    let (_tmp, mb, cfg) = worker_fixture();
    let rec = LocalPodman::new();
    rec.objects.lock().container = true;
    let _w = WorkerGuard::spawn_online(cfg, Some(rec.clone()));

    let id_fast = submit(&mb, &job_with_resources("fast", 1, 2), "echo fast");
    let mut slow = job_with_resources("slow", 1, 2);
    slow.time_limit_sec = 20;
    let id_slow = submit(&mb, &slow, "sleep 15");

    let rc_any =
        cluster_wait(&mb, &[id_fast.clone(), id_slow.clone()], WaitOptions { any: true, ..fast_wait_opts(10) })
            .unwrap();
    assert_eq!(rc_any, 0);
    assert!(mb.read_task_result(&id_fast).unwrap().is_some());
    assert!(mb.read_task_result(&id_slow).unwrap().is_none());

    assert_eq!(wait_one(&mb, &id_slow, 1), 124);

    mb.cancel_task(&id_slow).unwrap();
    let _ = wait_one(&mb, &id_slow, 10);
    assert!(rec.objects.lock().removals.is_empty());
}

#[test]
fn wait_retries_invisible_task_and_distinguishes_visibility_from_timeout() {
    let (_tmp, mb, _worker) = start_single_worker();
    let ids = ["late-task".to_owned()];
    let opts = WaitOptions { visibility_timeout: Duration::from_millis(40), ..fast_wait_opts(2) };
    assert_eq!(cluster_wait(&mb, &ids, opts).unwrap(), 3);
    assert_eq!(wait_one(&mb, "late-task", 0), 124);
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(80));
            let mut spec = job("late");
            spec.task_id = "late-task".into();
            submit(&mb, &spec, "echo ready");
        });
        assert_eq!(wait_one(&mb, "late-task", 5), 0);
    });
}

#[test]
fn concurrent_starts_allow_only_one_owner_until_shutdown() {
    let (tmp, mb) = temp_mailbox("mb");
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let stop = Arc::new(AtomicBool::new(false));
    let start = |scratch| {
        let mut cfg = fast_worker_cfg("same", tmp.path());
        cfg.scratch = tmp.path().join(scratch);
        let (barrier, stop) = (barrier.clone(), stop.clone());
        thread::spawn(move || {
            barrier.wait();
            run_worker(cfg, None, stop)
        })
    };
    let (a, b) = (start("a"), start("b"));
    let id = submit(&mb, &job("shutdown"), "sleep 30");
    wait_for_phase(&mb, &id, "running");
    wait_until("one startup rejected", || a.is_finished() || b.is_finished());
    stop.store(true, Ordering::Relaxed);
    assert_ne!(a.join().unwrap().is_ok(), b.join().unwrap().is_ok());
    assert_eq!(task_result(&mb, &id).status, TerminalStatus::Canceled);
    assert_eq!(node(&mb, "same").state, "offline");
}

#[test]
fn reused_task_ids_preserve_prior_work_and_artifacts() {
    let (_tmp, mb, cfg) = worker_fixture();
    let scratch = cfg.scratch.clone();
    let _worker = WorkerGuard::spawn_online(cfg, None);
    for dir in ["work", "artifacts"] {
        let prior = scratch.join(dir).join(dir).join("output");
        fs::create_dir_all(&prior).unwrap();
        fs::write(prior.join("answer"), "recover me").unwrap();
        let mut spec = job(dir);
        spec.task_id = dir.into();
        let id = submit(&mb, &spec, "echo replacement > output/answer");
        assert_eq!(wait_one(&mb, &id, 5), i32::from(dir == "work"));
        assert_eq!(fs::read_to_string(prior.join("answer")).unwrap(), "recover me");
    }
}

#[test]
fn undeliverable_files_are_kept_and_do_not_stop_the_others() {
    let (_tmp, mb, _worker) = start_single_worker();
    let script = r"cd output; echo 1 >a; echo 2 >$'data\x80'; echo 3 >secret; chmod 0 secret; mkdir no; chmod 0 no; echo 4 >z
          mkdir list; echo 5 >list/only; ln -s list/only link; chmod 600 list";
    let id = submit(&mb, &job("bytes"), script);
    assert_eq!(wait_one(&mb, &id, 5), 1);
    let result = task_result(&mb, &id);
    assert_eq!(result.output_files, ["a", "link", "z"]);
    let error = result.error.unwrap();
    for part in ["data", "UTF-8", "secret (cannot be read)", "no (cannot be read)", "list/only ("] {
        assert!(error.contains(part), "{error}");
    }
    let output = Path::new(&result.local_artifacts_dir.unwrap()).join("output");
    assert_eq!(fs::read_dir(output).unwrap().count(), 7);
}

#[test]
fn cleanup_removes_what_a_crashed_job_was_delivering() {
    let (_tmp, mb) = temp_mailbox("mb");
    let id = submit(&mb, &job("crash"), "true");
    assert!(mb.try_claim(&id, "oak", "i1").unwrap());
    let status =
        podly::mailbox::TaskStatus { delivery: Some("part".into()), ..task_status(&id, "oak", "i1", "finishing") };
    mb.write_task_status(&status).unwrap();
    let partial = mb.root().join("delivery/part/output");
    fs::create_dir_all(&partial).unwrap();
    fs::write(partial.join("file"), "x").unwrap();
    let cleanup = || cluster_cmd(mb.root(), mb.root()).args(["cleanup", &id]).output().unwrap();
    assert!(!cleanup().status.success() && partial.exists());
    let binding = support::state(&mb).unwrap().snapshot().unwrap().1.last("oak").unwrap().registration.clone();
    let retire = podly::scheduler::Retirement { execution: binding.execution, binding: binding.binding };
    assert!(support::issue(&mb, podly::scheduler::Request::Retire(retire)).unwrap());
    assert!(cleanup().status.success() && !partial.exists());
}

impl WorkerProcess {
    fn start(root: &Path, mailbox: &Path) -> Self {
        let child = worker(root, mailbox, "n1")
            .args(["--cpus", "1", "--ram-gb", "1", "--scratch", "scratch"])
            .stderr(fs::File::create(root.join("worker.log")).unwrap())
            .spawn()
            .unwrap();
        Self(child)
    }

    #[allow(unsafe_code)]
    fn pause(&self) {
        let pid = libc::pid_t::try_from(self.0.id()).unwrap();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        wait_until("worker stopped", || {
            let mut status = 0;
            let observed = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WUNTRACED) };
            observed == pid && libc::WIFSTOPPED(status)
        });
    }

    #[allow(unsafe_code)]
    fn resume(&self) {
        let pid = libc::pid_t::try_from(self.0.id()).unwrap();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    }
}

#[test]
fn worker_reports_scratch_cleanup_failure_after_publication() {
    let (tmp, mb) = temp_mailbox("mb");
    let root = tmp.path();
    mb.ensure_layout().unwrap();
    let id = submit(&mb, &job("cleanup"), "echo delivered > output/value; until test -e go; do sleep 0.02; done");
    let _worker = WorkerProcess::start(root, mb.root());
    let gate = root.join("scratch/work").join(&id);
    wait_until("started", || gate.join("output/value").exists());
    // Outputs can still be delivered, but no result can be added next to them.
    let delivery = fs::read_dir(mb.root().join("delivery")).unwrap().next().unwrap().unwrap().path();
    for dir in ["output", "staging"] {
        fs::create_dir(delivery.join(dir)).unwrap();
    }
    fs::set_permissions(&delivery, fs::Permissions::from_mode(0o500)).unwrap();
    fs::write(gate.join("go"), "").unwrap();
    wait_for_phase(&mb, &id, "publishing");
    // Only after delivery, replace the work path and send a late cancellation.
    let work = root.canonicalize().unwrap().join("scratch/work").join(&id);
    fs::rename(&work, work.with_extension("moved")).unwrap();
    fs::write(&work, "keep\n").unwrap();
    let cancel = cluster_cmd(root, mb.root()).args(["cancel", &id]).output().unwrap();
    assert!(String::from_utf8_lossy(&cancel.stdout).contains("too late"), "{cancel:?}");
    fs::set_permissions(&delivery, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(wait_one(&mb, &id, 5), 0);
    assert_eq!(read_output(&mb, &id, "value"), "delivered\n");
    assert!(task_result(&mb, &id).cancel_observed_utc.is_none());
    wait_until("scratch cleanup diagnostic", || {
        let log = fs::read_to_string(root.join("worker.log")).unwrap();
        log.contains(&format!("cannot remove job workspace {}:", work.display()))
    });
    assert_eq!(fs::read_to_string(work).unwrap(), "keep\n");
    assert_eq!(task_result(&mb, &id).status, TerminalStatus::Succeeded);
}

#[test]
fn worker_rejoins_after_mailbox_outage_and_runs_another_task() {
    let (tmp, mb) = temp_mailbox("mb");
    let root = tmp.path();
    mb.ensure_layout().unwrap();

    // Only the worker loses access. Atomically switch its path to a non-directory
    // so even a privileged test process cannot recreate the missing mailbox.
    let mount = root.join("mount");
    let switch_mount = |target: &Path| {
        let next = root.join("next");
        std::os::unix::fs::symlink(target, &next).unwrap();
        fs::rename(next, &mount).unwrap();
    };
    switch_mount(mb.root());
    let _worker = WorkerProcess::start(root, &mount);
    let mut spec = job("rejoin");
    spec.target_node = Some("n1".into());
    let first = submit(&mb, &spec, "touch up; until test -e finish; do (( SECONDS < 10 )) || exit 1; sleep 0.05; done");
    wait_for_phase(&mb, &first, "running");
    // The phase is published just before the script starts.
    wait_until("the script", || root.join("scratch/work").join(&first).join("up").exists());
    let owner = node(&mb, "n1");

    let log = root.join("worker.log");
    switch_mount(&log);
    fs::write(root.join("scratch/work").join(&first).join("finish"), "").unwrap();
    wait_until("result publication failed", || fs::read_to_string(&log).unwrap().contains("sealing result"));
    assert!(mb.read_task_result(&first).unwrap().is_none());
    let next = submit(&mb, &spec, "echo rejoined > output/message");
    switch_mount(mb.root());

    let code = wait_one(&mb, &first, 5);
    assert_eq!(code, 0, "{:?}\n{}", mb.read_task_result(&first), fs::read_to_string(&log).unwrap());
    assert_eq!(wait_one(&mb, &next, 5), 0);
    assert_eq!(read_output(&mb, &next, "message"), "rejoined\n");
    assert_eq!(mb.read_claim(&next).unwrap().unwrap().instance_id, owner.instance_id);
    wait_until("same worker reporting free capacity", || {
        mb.read_node_status("n1").unwrap().is_some_and(|s| {
            s.instance_id == owner.instance_id && s.heartbeat_seq > owner.heartbeat_seq && s.cpus_free == 1
        })
    });
}

#[test]
fn wait_gives_up_when_no_live_worker_can_run_what_is_left() {
    let (_tmp, mb, cfg) = worker_fixture();
    let worker = WorkerGuard::spawn_online(cfg, None);
    let small = submit(&mb, &job("small"), "sleep 0.3");
    let large = submit(&mb, &job_with_resources("large", 500, 1), "true");
    let opts = WaitOptions { no_worker_after: Duration::from_millis(100), ..fast_wait_opts(10) };
    // The other task still finishes first, and nothing is canceled.
    assert_eq!(cluster_wait(&mb, &[small.clone(), large.clone()], opts.clone()).unwrap(), 4);
    assert!(mb.read_task_result(&small).unwrap().unwrap().status.is_ok());
    assert!(mb.is_queued(&large).unwrap());
    // A busy worker is only a reason to wait longer.
    let busy = submit(&mb, &job_with_resources("busy", 8, 1), "sleep 0.5");
    let next = submit(&mb, &job_with_resources("next", 8, 1), "true");
    assert_eq!(cluster_wait(&mb, &[busy, next], opts.clone()).unwrap(), 0);
    drop(worker);
    let late = submit(&mb, &job("late"), "true");
    assert_eq!(cluster_wait(&mb, &[late], opts).unwrap(), 4);
}

#[test]
fn tasks_run_in_the_order_they_were_submitted() {
    let (_tmp, mb, cfg) = worker_fixture();
    let ids: Vec<String> = ["zinc", "mint", "acorn", "birch"]
        .iter()
        .map(|id| submit(&mb, &TaskSpec { task_id: (*id).into(), ..job("order") }, "true"))
        .collect();
    assert_eq!(mb.list_queued_ids().unwrap(), ids);
    let _worker = WorkerGuard::spawn_online(WorkerConfig { cpus: 1, ..cfg }, None);
    assert_eq!(cluster_wait(&mb, &ids, fast_wait_opts(10)).unwrap(), 0);
    let mut started: Vec<_> = ids.iter().map(|id| (mb.read_claim(id).unwrap().unwrap(), id.clone())).collect();
    started.sort_by_key(|(_, id)| {
        let path = mb.delivery_dir(id).unwrap().unwrap().join("result.json");
        path.metadata().unwrap().modified().unwrap()
    });
    assert_eq!(started.into_iter().map(|(_, id)| id).collect::<Vec<_>>(), ids);
}

#[test]
fn a_draining_worker_finishes_its_task_takes_no_other_and_stops() {
    let (_tmp, mb, cfg) = worker_fixture();
    let drain = cfg.drain.clone();
    let first = submit(&mb, &job("first"), "touch up; until test -e finish; do sleep 0.02; done; echo done > output/x");
    let work = cfg.scratch.join("work").join(&first);
    let mut worker = WorkerGuard::spawn_online(cfg, None);
    wait_until("the script", || work.join("up").exists());
    drain.store(true, Ordering::Relaxed);
    wait_until("draining", || node(&mb, "n1").state == "draining");
    let second = submit(&mb, &job("second"), "true");
    // Long enough for many polls. The first task runs undisturbed.
    thread::sleep(Duration::from_millis(300));
    assert!(mb.is_queued(&second).unwrap() && mb.read_task_result(&first).unwrap().is_none());
    fs::write(work.join("finish"), "").unwrap();
    worker.handle.take().unwrap().join().unwrap();
    assert_eq!(wait_one(&mb, &first, 5), 0);
    assert_eq!(read_output(&mb, &first, "x"), "done\n");
    assert_eq!(node(&mb, "n1").state, "offline");
    assert!(mb.is_queued(&second).unwrap());
}

#[test]
fn a_stuck_worker_cannot_extend_the_time_limit() {
    let (tmp, mb, _cfg) = worker_fixture();
    let mut spec = job("limited");
    spec.time_limit_sec = 2;
    let id = submit(&mb, &spec, "trap 'touch ended; exit' TERM; touch up; sleep 60 & wait");
    let work = tmp.path().join("scratch/work").join(&id);
    let worker = WorkerProcess::start(tmp.path(), mb.root());
    wait_until("the script", || work.join("up").exists());
    worker.pause();
    wait_until("the limit", || work.join("ended").exists());
    worker.resume();
    assert_ne!(wait_one(&mb, &id, 10), 0);
    let result = mb.read_task_result(&id).unwrap().unwrap();
    assert_eq!(result.status, TerminalStatus::TimedOut);
    assert_eq!(result.error.as_deref(), Some("exceeded the time limit (2s)"));
}

#[test]
fn paused_owner_survives_duplicate_start() {
    let (tmp, mb, cfg) = worker_fixture();
    let id = submit(&mb, &job("paused"), "until test -e finish; do (( SECONDS < 10 )) || exit 1; sleep 0.05; done");
    let worker = WorkerProcess::start(tmp.path(), mb.root());
    wait_for_phase(&mb, &id, "running");
    let owner = node(&mb, "n1");
    worker.pause();

    // B has separate scratch. Observe rejection or admission before resuming A.
    let stop = Arc::new(AtomicBool::new(false));
    let other_stop = stop.clone();
    let duplicate = thread::spawn(move || run_worker(cfg, None, other_stop));
    wait_until("duplicate decision", || {
        duplicate.is_finished()
            || mb.read_node_status("n1").unwrap().is_some_and(|s| s.instance_id != owner.instance_id)
    });
    stop.store(true, Ordering::Relaxed);
    let decision = duplicate.join().unwrap();
    let premature = mb.read_task_result(&id).unwrap();

    fs::write(tmp.path().join("scratch/work").join(&id).join("finish"), "").unwrap();
    worker.resume();
    wait_until("original completed", || mb.read_task_result(&id).unwrap().is_some_and(|r| r.status.is_ok()));
    assert!(decision.unwrap_err().to_string().contains("reserved"));
    assert!(premature.is_none(), "duplicate published {premature:?}");
    assert_eq!(node(&mb, "n1").instance_id, owner.instance_id);
}

#[test]
fn stale_hints_cannot_create_or_relaunch_a_task() {
    let (tmp, mb, cfg) = worker_fixture();
    mb.ensure_layout().unwrap();
    fs::write(mb.root().join("live/missing"), "").unwrap();
    assert!(mb.cancel_task("missing").is_err());
    assert!(mb.read_task_spec("missing").unwrap().is_none());
    let _worker = WorkerGuard::spawn_online(cfg, None);
    let id = submit(&mb, &job("once"), "echo launch >> ../../launches");
    assert_eq!(wait_one(&mb, &id, 5), 0);
    let winner = mb.read_claim(&id).unwrap();
    fs::write(mb.live(&id).unwrap().join("status.json"), b"stale").unwrap();
    assert!(mb.read_task_status(&id).unwrap().is_none());
    assert!(!mb.is_queued(&id).unwrap());
    assert_eq!(mb.read_claim(&id).unwrap(), winner);
    assert_eq!(fs::read_to_string(tmp.path().join("sc-n1/launches")).unwrap(), "launch\n");
}

#[test]
fn concurrent_submissions_keep_one_complete_bundle_and_one_id() {
    let (_tmp, mb) = temp_mailbox("");
    let start = std::sync::Barrier::new(2);
    let submit_one = |name: &str| {
        let spec = TaskSpec { task_id: "shared".into(), name: name.into(), ..Default::default() };
        start.wait();
        mb.submit_task(&spec, name.as_bytes(), &[])
    };
    thread::scope(|scope| {
        let a = scope.spawn(|| submit_one("first"));
        let b = scope.spawn(|| submit_one("second"));
        let results = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(results.iter().any(|r| r.as_ref().is_err_and(|e| e.to_string().contains("task_already_exists"))));
    });
    let spec = mb.read_task_spec("shared").unwrap().unwrap();
    assert_eq!(fs::read_to_string(mb.bundle_dir("shared").unwrap().join("run.sh")).unwrap(), spec.name);
    mb.cancel_task("shared").unwrap();
    assert!(mb.submit_task(&spec, b"reused", &[]).is_err());
}

#[test]
fn interrupted_claim_recovers_only_the_exact_retired_execution() {
    let (tmp, mb, cfg) = worker_fixture();
    let claim = |node, instance| {
        let id = submit(&mb, &job("interrupted"), "exit 1");
        assert!(mb.try_claim(&id, node, instance).unwrap());
        assert!(mb.read_task_status(&id).unwrap().is_none());
        id
    };
    let mine = claim("n1", "reg:A");
    let other = claim("n3", "reg:B");
    let elsewhere = claim("n2", "reg:C");
    // Even a conflicting status must not override the immutable claim.
    mb.write_task_status(&task_status(&other, "n1", "reg:A", "running")).unwrap();
    mb.write_node_status(&node_status("n1", "reg:A", "offline")).unwrap();
    // A matching offline record alone does not prove the claim can be finished.
    let helper = WorkerGuard::spawn_online(fast_worker_cfg("helper", tmp.path()), None);
    let next = submit(&mb, &job("other work"), "true");
    assert_eq!(wait_one(&mb, &next, 5), 0);
    assert!(mb.read_task_result(&mine).unwrap().is_none());
    drop(helper);
    record_test_retirement(&mb, "reg:A");
    let _worker = WorkerGuard::spawn_online(cfg, None);
    wait_until("retired claim", || mb.read_task_result(&mine).unwrap().is_some());
    assert_eq!(task_result(&mb, &mine).status, TerminalStatus::Crashed);
    assert!(!mb.live(&mine).unwrap().join("stdout.log").exists());
    for id in [other, elsewhere] {
        assert!(mb.read_task_result(&id).unwrap().is_none());
    }
}

fn record_test_retirement(mb: &Mailbox, instance: &str) {
    let r = podly::scheduler::Retirement { execution: instance.into(), binding: instance.into() };
    assert!(support::issue(mb, podly::scheduler::Request::Retire(r)).unwrap());
}

#[test]
fn hidden_bundle_does_not_prevent_retirement_or_allow_replay() {
    let (tmp, mb) = temp_mailbox("mb");
    let id = submit(&mb, &job("late"), "exit 99");
    assert!(mb.try_claim(&id, "n1", "old").unwrap());
    let bundle = mb.bundle_dir(&id).unwrap();
    let hidden = tmp.path().join("hidden");
    fs::rename(&bundle, &hidden).unwrap();
    thread::scope(|s| {
        s.spawn(|| record_test_retirement(&mb, "old"));
        s.spawn(|| record_test_retirement(&mb, "old"));
    });
    let _successor = WorkerGuard::spawn_online(fast_worker_cfg("n1", tmp.path()), None);
    fs::rename(hidden, bundle).unwrap();
    assert_eq!(task_result(&mb, &id).status, TerminalStatus::Crashed);
    assert!(mb.delivery_dir(&id).unwrap().is_none());
}

#[test]
fn stopping_heartbeats_through_publication_without_another_claim() {
    let (tmp, mb, worker) = start_single_worker();
    let id = submit(&mb, &job_with_resources("stop", 8, 1), "while ! test -e ../go; do sleep 0.02; done");
    wait_for_phase(&mb, &id, "running");
    let lock = mb.root().join("delivery");
    fs::rename(&lock, tmp.path().join("held")).unwrap();
    let queued = submit(&mb, &job("later"), "exit 42");
    fs::remove_dir(&lock).unwrap();
    worker.stop.store(true, Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut beats = BTreeSet::new();
    while beats.len() < 2 && Instant::now() < deadline {
        if let Ok(Some(ns)) = mb.read_node_status("n1")
            && ns.state == "stopping"
        {
            beats.insert(ns.heartbeat_seq);
        }
        thread::sleep(Duration::from_millis(20));
    }
    fs::rename(tmp.path().join("held"), lock).unwrap();
    assert_eq!(beats.len(), 2);
    assert_eq!(wait_one(&mb, &id, 4), 2);
    drop(worker);
    assert_eq!(task_result(&mb, &id).status, TerminalStatus::Canceled);
    assert!(mb.read_claim(&queued).unwrap().is_none());
    assert!(!tmp.path().join("sc-n1/work").join(queued).exists());
}

#[test]
fn outputs_come_back_only_if_the_script_ended_by_itself() {
    let (tmp, mb) = temp_mailbox("mb");
    mb.ensure_layout().unwrap();
    let worker = WorkerProcess::start(tmp.path(), mb.root());
    let script = |end: &str| format!("echo 5 > output/step; echo log; {end}");
    let run = |limit, end: &str| submit(&mb, &TaskSpec { time_limit_sec: limit, ..job("stopped") }, &script(end));
    let started = |id: &str| tmp.path().join("scratch/work").join(id).join("output/step");
    for (how, status) in [
        ("exit 0", TerminalStatus::Succeeded),
        ("exit 3", TerminalStatus::Failed),
        ("limit", TerminalStatus::TimedOut),
        ("cancel", TerminalStatus::Canceled),
        ("cancel while a process is left", TerminalStatus::Canceled),
        ("worker stop", TerminalStatus::Canceled),
    ] {
        let id = match how {
            "limit" => run(1, "sleep 60"),
            "cancel while a process is left" => run(60, "sleep 60 & exit 0"),
            "cancel" | "worker stop" => run(60, "sleep 60"),
            _ => run(60, how),
        };
        if how.starts_with("cancel") || how == "worker stop" {
            wait_until(how, || started(&id).exists());
            thread::sleep(Duration::from_millis(200));
        }
        if how.starts_with("cancel") {
            mb.cancel_task(&id).unwrap();
        } else if how == "worker stop" {
            // As `podly worker stop` does.
            #[allow(unsafe_code)]
            let sent = unsafe { libc::kill(worker.0.id().try_into().unwrap(), libc::SIGTERM) };
            assert_eq!(sent, 0);
        }
        wait_one(&mb, &id, 10);
        let result = task_result(&mb, &id);
        assert_eq!(result.status, status, "{how}");
        let copied = how.starts_with("exit");
        assert_eq!(result.output_files, if copied { vec!["step"] } else { vec![] }, "{how}");
        // The log always comes back, and what was not copied can still be read.
        assert_eq!(result.stdout_tail, "log", "{how}");
        assert!(!started(&id).exists(), "{how}");
        let kept = tmp.path().canonicalize().unwrap().join("scratch/lost-and-found").join(&id);
        assert_eq!(kept.join("output/step").exists(), !copied, "{how}");
        assert_eq!(result.local_artifacts_dir, (!copied).then(|| kept.display().to_string()), "{how}");
        if how == "limit" {
            // Anybody can get the files later with an ordinary job on that machine.
            let shown = cluster_cmd(tmp.path(), mb.root()).args(["status", &id]).output().unwrap();
            let shown = String::from_utf8(shown.stdout).unwrap();
            let command = shown.split_once("--cmd '").unwrap().1.split_once('\'').unwrap().0;
            let copy = submit(&mb, &job("fetch"), command);
            assert_eq!(wait_one(&mb, &copy, 5), 0);
            assert_eq!(read_output(&mb, &copy, "step"), "5\n");
        }
    }
}

#[test]
fn cleanup_from_anywhere_reaches_workers_even_later() {
    let (tmp, mb) = temp_mailbox("mb");
    mb.ensure_layout().unwrap();
    let cfg = || WorkerConfig { status_interval: Duration::from_millis(100), ..fast_worker_cfg("oak", tmp.path()) };
    let scratch = cfg().scratch;
    let start = || WorkerGuard::spawn_online(cfg(), None);
    let cleanup = |args: &[&str]| {
        let out = cluster_cmd(tmp.path(), mb.root()).arg("cleanup").args(args).output().unwrap();
        (out.status.code().unwrap(), String::from_utf8([out.stdout, out.stderr].concat()).unwrap())
    };
    let kept = |id: &str| scratch.join("lost-and-found").join(id);
    let mut worker = Some(start());
    let stopped = || {
        let id = submit(&mb, &job("stopped"), "echo 5 > output/step; sleep 60");
        wait_until("running", || scratch.join("work").join(&id).join("output/step").exists());
        id
    };
    // A job that still runs is safe, whichever way somebody asks.
    let first = stopped();
    let (code, text) = cleanup(&[&first]);
    assert!(code == 1 && text.contains("has not finished, so nothing was deleted"), "{text}");
    assert!(text.contains(&format!("podly cluster cancel {first}")), "{text}");
    let (code, text) = cleanup(&["--older-than", "0s", "--yes"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("skipping 1 running or lost job. Cleanup only applies to finished jobs"), "{text}");
    mb.cancel_task(&first).unwrap();
    wait_one(&mb, &first, 10);
    assert!(kept(&first).exists());
    wait_until("size", || node(&mb, "oak").reclaimable_bytes > 0);

    let (_, text) = cleanup(&[&first, "--dry-run"]);
    assert!(text.contains("would ask oak to delete the files left there"), "{text}");
    let (code, text) = cleanup(&["--older-than", "0s", "--yes"]);
    assert!(code == 0 && text.contains("oak deletes the files left there within a minute"), "{text}");
    wait_until("deletion", || !kept(&first).exists());
    wait_until("size", || node(&mb, "oak").reclaimable_bytes == 0);
    assert!(task_result(&mb, &first).local_artifacts_dir.is_none());
    assert!(cleanup(&[&first]).1.contains("nothing left to remove"));

    // A worker that is away does it when it comes back.
    let second = stopped();
    mb.cancel_task(&second).unwrap();
    wait_one(&mb, &second, 10);
    worker.take();
    let old = support::state(&mb).unwrap().snapshot().unwrap().1.last("oak").unwrap().registration.clone();
    let gone = podly::scheduler::Retirement { execution: old.execution, binding: old.binding };
    assert!(support::issue(&mb, podly::scheduler::Request::Retire(gone)).unwrap());
    let (code, text) = cleanup(&[&second]);
    assert!(
        code == 0 && text.contains("oak is not reachable and deletes the files left there once it is back"),
        "{text}"
    );
    assert!(text.contains("not reachable: oak. If a machine never comes back"), "{text}");
    assert!(kept(&second).exists());
    let _worker = start();
    wait_until("later deletion", || !kept(&second).exists());
}

#[test]
fn a_worker_that_was_given_up_stops_itself_and_its_jobs() {
    let (tmp, mb) = temp_mailbox("mb");
    let go = tmp.path().join("go");
    let mut workers: std::collections::BTreeMap<_, _> =
        ["n1", "n2"].map(|name| (name, WorkerGuard::spawn_online(fast_worker_cfg(name, tmp.path()), None))).into();
    // The job fills its worker, so that a copy has to run on the other one.
    let script = format!("echo 5 > output/step; until test -e {}; do sleep 0.05; done", go.display());
    let id = submit(&mb, &job_with_resources("given up", 8, 1), &script);
    wait_for_phase(&mb, &id, "running");
    let name = mb.read_claim(&id).unwrap().unwrap().node;
    let scratch = tmp.path().join(format!("sc-{name}"));
    wait_until("output", || scratch.join("work").join(&id).join("output/step").exists());
    let out = cluster_cmd(tmp.path(), mb.root()).args(["resubmit", &id, "--quiet"]).output().unwrap();
    let copy = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    wait_for_phase(&mb, &copy, "running");

    // What `podly worker stop --gone` records, although the worker is alive.
    let old = support::state(&mb).unwrap().snapshot().unwrap().1.last(&name).unwrap().registration.clone();
    let execution = old.execution.clone();
    let gone = podly::scheduler::Retirement { execution: old.execution, binding: old.binding };
    assert!(support::issue(&mb, podly::scheduler::Request::Retire(gone)).unwrap());
    assert_eq!(task_result(&mb, &id).status, TerminalStatus::Crashed);

    let worker = workers.remove(name.as_str()).unwrap();
    wait_until("the worker to stop itself", || worker.handle.as_ref().is_some_and(|h| h.is_finished()));
    // Like `podly worker stop`: the script is stopped and its folder kept.
    let last: NodeStatus =
        podly::mailbox::read_json(&mb.root().join("live").join(execution).join("node.json")).unwrap();
    assert_eq!((last.state.as_str(), last.running_tasks.len()), ("offline", 0));
    assert_eq!(fs::read_to_string(scratch.join("lost-and-found").join(&id).join("output/step")).unwrap(), "5\n");
    assert!(!scratch.join("work").join(&id).exists());

    // The copy is a job of its own on the other worker.
    assert_eq!(mb.read_task_status(&copy).unwrap().unwrap().phase, "running");
    fs::write(&go, "").unwrap();
    assert_eq!(wait_one(&mb, &copy, 10), 0);
    assert_eq!(read_output(&mb, &copy, "step"), "5\n");
    assert_eq!(task_result(&mb, &id).status, TerminalStatus::Crashed);
}

#[test]
fn stopping_a_job_while_its_outputs_are_copied() {
    for (stop, code, expected) in [
        ("cancel", 0, TerminalStatus::Canceled),
        ("limit", 0, TerminalStatus::TimedOut),
        ("worker", 0, TerminalStatus::Canceled),
        // It had already failed by itself.
        ("cancel", 3, TerminalStatus::Failed),
    ] {
        let (tmp, mb) = temp_mailbox("mb");
        let cfg = fast_worker_cfg("oak", tmp.path());
        let mut spec = job("interrupted");
        spec.time_limit_sec = if stop == "limit" { 1 } else { 10 };
        let script = format!("echo kept >output/file; until test -e go; do sleep 0.02; done; exit {code}");
        let id = submit(&mb, &spec, &script);
        let gate = cfg.scratch.join("work").join(&id);
        let worker = WorkerGuard::spawn_online(cfg, None);
        wait_until("gate", || gate.join("output/file").exists());
        let delivery = fs::read_dir(mb.root().join("delivery")).unwrap().next().unwrap().unwrap().path();
        fs::write(delivery.join("output"), "blocked").unwrap();
        fs::write(gate.join("go"), "").unwrap();
        wait_for_phase(&mb, &id, "finishing");
        match stop {
            "cancel" => drop(mb.cancel_task(&id).unwrap()),
            "worker" => drop(worker),
            _ => {}
        }
        wait_one(&mb, &id, 5);
        let result = task_result(&mb, &id);
        assert_eq!((result.status, result.exit_code), (expected, Some(code)), "{stop}");
        assert_eq!(result.cancel_observed_utc.is_some(), stop != "limit");
        assert!(result.output_error.unwrap().contains("stopped while copying outputs"));
        let retained = Path::new(&result.local_artifacts_dir.unwrap()).join("output/file");
        assert_eq!(fs::read_to_string(retained).unwrap(), "kept\n");
    }
}

#[test]
#[ignore = "writes over 512 MiB to a temporary mailbox"]
fn delivery_above_the_old_default_cap() {
    let (_tmp, mb, _worker) = start_single_worker();
    let id = submit(&mb, &job("large"), "truncate -s 537919488 output/full");
    assert_eq!(wait_one(&mb, &id, 60), 0);
    assert_eq!(mb.output_dir(&id).unwrap().unwrap().join("full").metadata().unwrap().len(), 537919488);
    assert!(task_result(&mb, &id).local_artifacts_dir.is_none());
}

#[test]
fn worker_run_never_silently_bypasses_the_sandbox() {
    let tmp = tempfile::tempdir().unwrap();
    let out = cli()
        .current_dir(tmp.path())
        .env_remove("PODLY_SANDBOX")
        .args(["worker", "run", "--mailbox", "mb", "--scratch", "scratch"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("worker start"));
    assert!(!tmp.path().join("mb").exists());
}

#[test]
fn alias_cannot_cancel_a_different_task() {
    let (_tmp, mb) = temp_mailbox("");
    let id = submit(&mb, &job("identity"), "true");
    // Simulate the same lookup under two spellings, as on a folding share.
    std::os::unix::fs::symlink(mb.bundle_dir(&id).unwrap(), mb.root().join("bundles/alias")).unwrap();
    assert!(mb.cancel_task("alias").is_err());
    assert!(mb.read_claim(&id).unwrap().is_none());
    assert!(mb.is_queued(&id).unwrap());
}

#[test]
fn delayed_running_status_cannot_hide_lost_cleanup() {
    let (_tmp, mb) = temp_mailbox("");
    let id = submit(&mb, &job("late"), "true");
    assert!(mb.try_claim(&id, "oak", "a").unwrap());
    let mut st = task_status(&id, "oak", "a", "cleanup_unconfirmed");
    mb.write_task_status(&st).unwrap();
    st.phase = "running".into();
    mb.write_task_status(&st).unwrap();
    assert_eq!(mb.read_task_status(&id).unwrap().unwrap().phase, "cleanup_unconfirmed");
}

#[test]
fn required_outputs_use_the_same_spelling_as_delivered_files() {
    let mut spec = TaskSpec { shared_data: vec!["shared/".into()], ..Default::default() };
    for path in ["sub//file", "directory/", "sub/file"] {
        spec.outputs.required_files = vec![path.into()];
        assert_eq!(podly::mailbox::validate_task_spec(&spec).is_ok(), path == "sub/file");
    }
}

#[test]
fn inputs_follow_links_but_reject_cycles_and_mailbox_recursion() {
    let (tmp, mb) = temp_mailbox("mb");
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(tmp.path().join("outside"), "private").unwrap();
    fs::write(src.join("data"), "ok").unwrap();
    let link = src.join("link");
    let send = || mb.submit_task(&TaskSpec::default(), b"true", &[(src.clone(), "src".into())]);
    std::os::unix::fs::symlink("../mb", &link).unwrap();
    assert!(format!("{:#}", send().unwrap_err()).contains("own mailbox"));
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(".", &link).unwrap();
    assert!(send().is_err());
    assert!(mb.list_task_ids().unwrap().is_empty());
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("../outside", &link).unwrap();
    let copy = mb.bundle_dir(&send().unwrap()).unwrap().join("input/src/link");
    fs::remove_file(tmp.path().join("outside")).unwrap();
    assert_eq!(fs::read(copy).unwrap(), b"private");
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("data", &link).unwrap();
    assert_eq!(fs::read(mb.bundle_dir(&send().unwrap()).unwrap().join("input/src/link")).unwrap(), b"ok");
}
