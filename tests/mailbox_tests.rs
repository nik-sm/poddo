use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use poddo::{
    assets::TASK_SPEC_MD,
    cluster_cmd::{SubmitArgs, WaitOptions, cluster_submit, cluster_wait},
    mailbox::{
        CancelOutcome, Mailbox, NodeStatus, TaskOutputs, TaskResources, TaskResult, TaskSpec, TaskStatus, TaskTimeouts,
        TerminalStatus, node_matches_static, validate_rel_path, validate_task_spec,
    },
    runner::{CmdOutput, Podman},
    worker::{WorkerConfig, run_worker},
};

fn fast_worker_cfg(name: &str, root: &Path) -> WorkerConfig {
    WorkerConfig {
        cpus: 8,
        ram_gb: 32,
        tags: vec!["cpu".into(), "avx2".into()],
        poll_interval: Duration::from_millis(25),
        heartbeat_interval: Duration::from_millis(100),
        status_interval: Duration::from_millis(100),
        sigkill_grace: Duration::from_millis(300),
        takeover_wait: Duration::from_millis(350),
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

    fn spawn_online(mb: &Mailbox, cfg: WorkerConfig, runner: Option<Arc<dyn Podman>>) -> Self {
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

fn start_single_worker() -> (tempfile::TempDir, Mailbox, WorkerGuard) {
    let tmp = tempfile::tempdir().unwrap();
    let mb = Mailbox::new(tmp.path().join("mb"));
    let guard = WorkerGuard::spawn_online(&mb, fast_worker_cfg("n1", tmp.path()), None);
    (tmp, mb, guard)
}

fn submit(mb: &Mailbox, spec: &TaskSpec, body: &str) -> String {
    let script = format!("#!/usr/bin/env bash\n{body}\n");
    mb.submit_task(spec, script.as_bytes(), &[]).unwrap()
}

fn read_output(mb: &Mailbox, id: &str, rel: &str) -> String {
    fs::read_to_string(mb.task_dir(id).join("output").join(rel)).unwrap()
}

fn wait_one(mb: &Mailbox, id: &str, timeout_sec: u64) -> i32 {
    cluster_wait(mb, &[id.to_string()], fast_wait_opts(timeout_sec)).unwrap()
}

fn task_result(mb: &Mailbox, id: &str) -> TaskResult {
    mb.read_task_result(id).unwrap().expect("task result")
}

fn simple_spec(name: &str, cpus: u32, ram_gb: u64) -> TaskSpec {
    TaskSpec {
        name: name.into(),
        resources: TaskResources { cpus, ram_gb, disk_gb: 0, ..TaskResources::default() },
        timeouts: TaskTimeouts { wall_sec: 30, idle_sec: 10 },
        outputs: TaskOutputs { max_return_mb: 16, required_files: Vec::new() },
        ..TaskSpec::default()
    }
}

fn test_node_status(node: &str, instance: &str, seq: u64, utc: &str, task_id: &str) -> NodeStatus {
    NodeStatus {
        node: node.into(),
        instance_id: instance.into(),
        state: "online".into(),
        heartbeat_seq: seq,
        heartbeat_utc: utc.into(),
        tags: vec!["cpu".into()],
        cpus_total: 4,
        cpus_free: 3,
        ram_gb_total: 16,
        ram_gb_free: 14,
        ram_gb_avail_live: 14,
        scratch_free_gb: 100,
        load_1m: 0.1,
        running_tasks: vec![task_id.into()],
        ..NodeStatus::default()
    }
}

fn test_task_status(task_id: &str, node: &str, instance: &str, utc: &str) -> TaskStatus {
    TaskStatus {
        task_id: task_id.into(),
        node: node.into(),
        instance_id: instance.into(),
        phase: "running".into(),
        started_utc: utc.into(),
        updated_utc: utc.into(),
        heartbeat_seq: 1,
        elapsed_sec: 1,
        ..TaskStatus::default()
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
    let tmp = tempfile::tempdir().unwrap();
    let mb = Mailbox::new(tmp.path().join("mb"));
    mb.ensure_layout().unwrap();

    let script = "set -euo pipefail\necho \"$PODDO_TASK_ID:$PODDO_CPUS:$PODDO_RAM_GB\" > ./output/done.txt";
    let ids: Vec<String> = (0..60).map(|i| submit(&mb, &simple_spec(&format!("job-{i}"), 2, 4), script)).collect();

    let workers: Vec<_> =
        (0..8).map(|w| WorkerGuard::spawn(fast_worker_cfg(&format!("w{w}"), tmp.path()), None)).collect();

    assert_eq!(cluster_wait(&mb, &ids, fast_wait_opts(30)).unwrap(), 0);
    for id in &ids {
        assert_eq!(task_result(&mb, id).status, TerminalStatus::Succeeded);
        assert_eq!(read_output(&mb, id, "done.txt").trim(), format!("{id}:2:4"));
    }
    assert!(mb.list_queued_ids().is_empty());

    drop(workers);
    for ns in mb.list_nodes() {
        assert_eq!(ns.cpus_free, ns.cpus_total);
        assert_eq!(ns.ram_gb_free, ns.ram_gb_total);
        assert!(ns.running_tasks.is_empty());
    }
}

#[test]
fn gpu_disjoint_allocation_zero_gpu_masking_and_cpu_first_spill() {
    let tmp = tempfile::tempdir().unwrap();
    let mb = Mailbox::new(tmp.path().join("mb"));
    let cfg = WorkerConfig {
        cpus: 16,
        ram_gb: 64,
        gpu_ids: vec![0, 1],
        gpu_model: Some("NVIDIA GPU".into()),
        tags: vec!["gpu".into(), "avx2".into()],
        ..fast_worker_cfg("gpu01", tmp.path())
    };
    let _gpu = WorkerGuard::spawn_online(&mb, cfg, None);

    let script = "set -euo pipefail\necho \"$CUDA_VISIBLE_DEVICES\" > ./output/gpus.txt\nsleep 0.4";
    let ids: Vec<String> = (0..2)
        .map(|idx| {
            let mut spec = simple_spec(&format!("gpu-job-{idx}"), 2, 4);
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
    let cid = submit(&mb, &simple_spec("cpu-on-gpu", 2, 4), mask_script);
    assert_eq!(wait_one(&mb, &cid, 10), 0);
    assert_eq!(read_output(&mb, &cid, "ok.txt").trim(), "masked");

    // Add a CPU-only node: untargeted 0-GPU jobs prefer cpu01 first, and spill to gpu01 when cpu01 is full
    let cpu_cfg = WorkerConfig { cpus: 4, ram_gb: 16, ..fast_worker_cfg("cpu01", tmp.path()) };
    let _cpu = WorkerGuard::spawn_online(&mb, cpu_cfg, None);

    let pref_id = submit(&mb, &simple_spec("prefer-cpu", 4, 8), "sleep 0.5");
    wait_until("prefer-cpu claimed", || mb.read_task_status(&pref_id).unwrap().is_some());
    let spill_id = submit(&mb, &simple_spec("spill-gpu", 4, 8), mask_script);
    assert_eq!(cluster_wait(&mb, &[pref_id.clone(), spill_id.clone()], fast_wait_opts(15)).unwrap(), 0);
    assert_eq!(task_result(&mb, &pref_id).node, "cpu01");
    assert_eq!(task_result(&mb, &spill_id).node, "gpu01");

    // Submit-time feasibility rejects --gpus 3 and --disk-gb exceeding --scratch-gb
    let res = cluster_submit(
        &mb,
        tmp.path(),
        SubmitArgs {
            cmd: Some("echo hi".into()),
            gpus: Some(3),
            cpus: Some(1),
            ram_gb: Some(1),
            ..SubmitArgs::default()
        },
    );
    assert!(res.unwrap_err().to_string().contains("gpus 2 < 3"));

    let mut cap_node = test_node_status("cap1", "c1", 1, "2026-12-16T00:00:00Z", "");
    cap_node.scratch_total_gb = Some(50);
    cap_node.scratch_free_gb = 50;
    let mut big_disk = simple_spec("big-disk", 1, 1);
    big_disk.resources.disk_gb = 60;
    assert_eq!(node_matches_static(&cap_node, &big_disk).unwrap_err(), "scratch 50G < 60G");
}

#[test]
fn exclusive_mode_drains_without_starvation_and_runs_alone() {
    let (tmp, mb, _w) = start_single_worker();

    let marker = tmp.path().join("active.log");
    let mk_script = |tag: &str, sleep: &str| {
        format!("echo {tag}-start >> '{}'\n{sleep}\necho {tag}-end >> '{}'", marker.display(), marker.display())
    };
    let id1 = submit(&mb, &simple_spec("shared-1", 2, 4), &mk_script("s1", "sleep 0.4"));
    thread::sleep(Duration::from_millis(120));

    let mut ex = simple_spec("exclusive-1", 2, 4);
    ex.resources.exclusive = true;
    let id_ex = submit(&mb, &ex, &mk_script("ex", "sleep 0.25"));
    let id2 = submit(&mb, &simple_spec("shared-2", 2, 4), &mk_script("s2", ""));

    assert_eq!(cluster_wait(&mb, &[id1, id_ex, id2], fast_wait_opts(15)).unwrap(), 0);

    let log = fs::read_to_string(&marker).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    let pos = |x: &str| lines.iter().position(|l| *l == x).unwrap();
    assert!(pos("s1-end") < pos("ex-start"), "log: {lines:?}");
    assert!(pos("ex-end") < pos("s2-start"), "log: {lines:?}");
}

#[test]
fn shared_data_cache_race_readonly_and_staleness_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let mb = Mailbox::new(tmp.path().join("mb"));
    let sd = tmp.path().join("shared_data");
    fs::create_dir_all(sd.join("datasets")).unwrap();
    let data_file = sd.join("datasets/input.txt");
    fs::write(&data_file, "version-1-payload\n").unwrap();

    let cfg = WorkerConfig { shared_data: Some(sd.clone()), ..fast_worker_cfg("n1", tmp.path()) };
    let _w = WorkerGuard::spawn_online(&mb, cfg, None);

    let script = "set -euo pipefail\ncat ./data/datasets/input.txt > ./output/seen.txt\nif (echo mutate >> ./data/datasets/input.txt) 2>/dev/null; then exit 99; fi";
    let ids: Vec<String> = (0..4)
        .map(|i| {
            let mut spec = simple_spec(&format!("cache-{i}"), 2, 4);
            spec.shared_data = vec!["datasets/input.txt".into()];
            submit(&mb, &spec, script)
        })
        .collect();
    assert_eq!(cluster_wait(&mb, &ids, fast_wait_opts(15)).unwrap(), 0);
    for id in &ids {
        assert_eq!(read_output(&mb, id, "seen.txt"), "version-1-payload\n");
    }

    fs::write(&data_file, "version-2-updated-payload\n").unwrap();
    let mut spec2 = simple_spec("cache-refresh", 2, 4);
    spec2.shared_data = vec!["datasets/input.txt".into()];
    let id2 = submit(&mb, &spec2, "set -euo pipefail\ncat ./data/datasets/input.txt > ./output/seen.txt");
    assert_eq!(wait_one(&mb, &id2, 10), 0);
    assert_eq!(read_output(&mb, &id2, "seen.txt"), "version-2-updated-payload\n");

    // Caching parent dir read-only, then a child file under it (and reverse / combined in one task) must not fail with EACCES
    fs::create_dir_all(sd.join("nested")).unwrap();
    fs::write(sd.join("nested/sample.txt"), "nested-payload\n").unwrap();

    for (name, entries) in [
        ("cache-parent-dir", vec!["nested/"]),
        ("cache-child-after-dir", vec!["nested/sample.txt"]),
        ("cache-both-in-one-task", vec!["nested/sample.txt", "nested/"]),
    ] {
        let mut spec = simple_spec(name, 1, 2);
        spec.shared_data = entries.into_iter().map(String::from).collect();
        let id = submit(&mb, &spec, "set -euo pipefail\ncat ./data/nested/sample.txt > ./output/seen.txt");
        assert_eq!(wait_one(&mb, &id, 10), 0, "{name}");
        assert_eq!(read_output(&mb, &id, "seen.txt"), "nested-payload\n", "{name}");
    }
}

#[test]
fn timeouts_grandchild_kill_sigterm_escalation_and_cancel() {
    let (tmp, mb, _w) = start_single_worker();

    // 1. wall_sec timeout kills parent AND grandchild + escalates SIGTERM trap to SIGKILL
    let mut s_wall = simple_spec("wall-hang", 1, 2);
    s_wall.timeouts = TaskTimeouts { wall_sec: 1, idle_sec: 0 };
    let pid_file = tmp.path().join("grandchild.pid");
    let id_wall = submit(&mb, &s_wall, &format!("trap '' TERM\nsleep 60 &\necho $! > '{}'\nwait", pid_file.display()));
    assert_eq!(wait_one(&mb, &id_wall, 10), 1);
    assert_eq!(task_result(&mb, &id_wall).status, TerminalStatus::WallTimeout);
    if let Ok(pstr) = fs::read_to_string(&pid_file) {
        let gpid: i32 = pstr.trim().parse().unwrap();
        thread::sleep(Duration::from_millis(100));
        #[allow(unsafe_code)]
        let alive = unsafe { libc::kill(gpid, 0) == 0 };
        assert!(!alive, "grandchild PID {gpid} survived process-group kill");
    }

    // 2. idle_sec kills silent task, spares noisy task
    let mut s_idle = simple_spec("idle-silent", 1, 2);
    s_idle.timeouts = TaskTimeouts { wall_sec: 20, idle_sec: 1 };
    let id_idle = submit(&mb, &s_idle, "sleep 10");

    let s_noisy = TaskSpec { name: "idle-noisy".into(), ..s_idle };
    let id_noisy = submit(&mb, &s_noisy, "for i in 1 2 3 4 5; do echo tick-$i; sleep 0.3; done");
    let _ = cluster_wait(&mb, &[id_idle.clone(), id_noisy.clone()], fast_wait_opts(15)).unwrap();
    assert_eq!(task_result(&mb, &id_idle).status, TerminalStatus::IdleTimeout);
    assert_eq!(task_result(&mb, &id_noisy).status, TerminalStatus::Succeeded);

    // 3. Cancel running task + cancel queued task
    let id_run = submit(&mb, &simple_spec("cancel-me", 1, 2), "sleep 30");
    wait_until("cancel-me claimed", || mb.read_task_status(&id_run).unwrap().is_some());
    assert_eq!(mb.cancel_task(&id_run).unwrap(), CancelOutcome::SignaledRunning);
    assert_eq!(wait_one(&mb, &id_run, 10), 2);
    assert_eq!(task_result(&mb, &id_run).status, TerminalStatus::Canceled);

    let mut s_q = simple_spec("cancel-queued", 1, 2);
    s_q.target_node = Some("nonexistent".into());
    let id_q = submit(&mb, &s_q, "echo no");
    assert_eq!(mb.cancel_task(&id_q).unwrap(), CancelOutcome::CanceledQueued);
    assert_eq!(task_result(&mb, &id_q).status, TerminalStatus::Canceled);
}

#[test]
fn output_caps_required_files_and_symlink_escape() {
    let (_tmp, mb, _w) = start_single_worker();

    let mut s_cap = simple_spec("cap-test", 1, 2);
    s_cap.outputs.max_return_mb = 1;
    let id_cap = submit(
        &mb,
        &s_cap,
        "set -euo pipefail\necho small > ./output/small.txt\ndd if=/dev/zero of=./output/huge.bin bs=1048576 count=2 2>/dev/null\necho done-line",
    );

    let mut s_req = simple_spec("req-miss", 1, 2);
    s_req.outputs.required_files = vec!["must_exist.json".into()];
    let id_req = submit(&mb, &s_req, "echo ok");

    let id_failed = submit(&mb, &s_req, "echo partial > output/part; exit 9");
    let id_sym = submit(&mb, &simple_spec("sym-escape", 1, 2), "ln -s /etc/hosts ./output/escape.txt");

    let ids = [id_cap.clone(), id_req.clone(), id_sym.clone(), id_failed.clone()];
    assert_eq!(cluster_wait(&mb, &ids, fast_wait_opts(20)).unwrap(), 1);

    let r_cap = task_result(&mb, &id_cap);
    assert_eq!(r_cap.status, TerminalStatus::Succeeded);
    assert_eq!(r_cap.output_files, vec!["small.txt"]);
    assert_eq!(r_cap.omitted_large_files, vec!["huge.bin"]);
    assert!(r_cap.local_artifacts_dir.is_some());
    assert!(r_cap.stdout_tail.contains("done-line"));

    let r_req = task_result(&mb, &id_req);
    assert_eq!(r_req.status, TerminalStatus::Failed);
    assert!(r_req.error.unwrap().contains("missing required output"));

    let failed = task_result(&mb, &id_failed);
    assert_eq!(failed.error.as_deref(), Some("run.sh exited with code 9"));
    assert_eq!(read_output(&mb, &id_failed, "part"), "partial\n");

    let r_sym = task_result(&mb, &id_sym);
    assert_eq!(r_sym.status, TerminalStatus::Failed);
    assert!(r_sym.error.unwrap().contains("escapes output directory"));
    assert!(!mb.task_dir(&id_sym).join("output/escape.txt").exists());
}

#[test]
fn crash_recovery_duplicate_guard_dead_wait_and_clock_skew_immunity() {
    let tmp = tempfile::tempdir().unwrap();
    let mb = Mailbox::new(tmp.path().join("mb"));
    mb.ensure_layout().unwrap();

    // 1. Orphaned running task from dead previous worker instance on `n1`
    let orphan_id = submit(&mb, &simple_spec("orphan", 1, 2), "sleep 1");
    assert!(mb.try_claim(&orphan_id).unwrap());
    mb.write_task_status(&test_task_status(&orphan_id, "n1", "dead-instance-999", "2026-12-16T00:00:00Z")).unwrap();

    let guard = WorkerGuard::spawn_online(&mb, fast_worker_cfg("n1", tmp.path()), None);
    assert_eq!(task_result(&mb, &orphan_id).status, TerminalStatus::WorkerCrashed);

    // 2. Duplicate worker with the same name refuses takeover while heartbeating
    let dup_cfg = WorkerConfig { scratch: tmp.path().join("sc1-dup"), ..fast_worker_cfg("n1", tmp.path()) };
    let dup_err = run_worker(dup_cfg, None, Arc::new(AtomicBool::new(false))).unwrap_err();
    assert!(dup_err.to_string().contains("already active"));
    drop(guard);

    // 3. Dead-worker fail-fast when heartbeat_seq freezes
    let dead_id = submit(&mb, &simple_spec("dead-worker-job", 1, 2), "sleep 1");
    assert!(mb.try_claim(&dead_id).unwrap());
    mb.write_node_status(&test_node_status("ghost", "g1", 42, "2026-12-16T00:00:00Z", &dead_id)).unwrap();
    mb.write_task_status(&test_task_status(&dead_id, "ghost", "g1", "2026-12-16T00:00:00Z")).unwrap();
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

    // 4. Clock-skew immunity: heartbeat_utc years in the past, but heartbeat_seq advances -> succeeds
    let skew_id = submit(&mb, &simple_spec("skew-job", 1, 2), "echo ok");
    assert!(mb.try_claim(&skew_id).unwrap());
    mb.write_task_status(&test_task_status(&skew_id, "skewed", "sk1", "2020-01-01T00:00:00Z")).unwrap();
    let (mb_bg, skew_id_bg) = (mb.clone(), skew_id.clone());
    let bg = thread::spawn(move || {
        for seq in 1..=6u64 {
            let _ =
                mb_bg.write_node_status(&test_node_status("skewed", "sk1", seq, "2020-01-01T00:00:00Z", &skew_id_bg));
            thread::sleep(Duration::from_millis(45));
        }
        let r = TaskResult {
            exit_code: Some(0),
            wall_sec: 1,
            ..TaskResult::new(skew_id_bg, "skew-job".into(), "skewed".into(), TerminalStatus::Succeeded)
        };
        let _ = mb_bg.write_task_result(&r);
    });
    let code_skew = wait_dead(&skew_id, 20, 120);
    bg.join().unwrap();
    assert_eq!(code_skew, 0);
}

#[test]
fn embedded_task_spec_md_json_examples_parse_and_validate() {
    let mut checked = 0usize;
    let mut rest = TASK_SPEC_MD;
    while let Some((_, after_open)) = rest.split_once("```json\n") {
        let (block, after_close) = after_open.split_once("\n```").expect("unterminated json code fence");
        rest = after_close;
        if block.contains("\"schema_version\"") {
            let spec: TaskSpec = serde_json::from_str(block)
                .unwrap_or_else(|e| panic!("invalid TaskSpec JSON in docs/task-spec.md: {e}\n{block}"));
            validate_task_spec(&spec)
                .unwrap_or_else(|e| panic!("TaskSpec in docs/task-spec.md failed validation: {e}\n{block}"));
            checked += 1;
        }
    }
    assert!(checked >= 2, "expected at least 2 task.json examples in docs/task-spec.md, found {checked}");
}

#[test]
fn cli_end_to_end_with_real_worker_subprocess() {
    let bin = env!("CARGO_BIN_EXE_poddo");
    let tmp = tempfile::tempdir().unwrap();
    let (mb, sc, cfg, st) =
        (tmp.path().join("mb"), tmp.path().join("sc"), tmp.path().join("cfg"), tmp.path().join("st"));
    fs::create_dir_all(&mb).unwrap();
    fs::create_dir_all(&sc).unwrap();
    fs::create_dir(tmp.path().join("data")).unwrap();
    fs::write(tmp.path().join("data/suffix"), "-cached").unwrap();
    let mb_s = mb.to_str().unwrap();

    let cli_cmd = |args: &[&str]| {
        let mut c = Command::new(bin);
        c.current_dir(tmp.path()).args(args).env("PODDO_CONFIG_DIR", &cfg).env("PODDO_STATE_DIR", &st);
        c
    };

    let mut worker = cli_cmd(&["worker", "run", "--name", "local1", "--mailbox", mb_s, "--scratch"])
        .args(["sc", "--shared-data", "data"])
        .args(["--cpus", "4", "--ram-gb", "16", "--tag", "testnode"])
        .spawn()
        .unwrap();
    wait_until("local1 online", || {
        Mailbox::new(&mb).read_node_status("local1").ok().flatten().is_some_and(|ns| ns.state == "online")
    });

    let cluster = |args: &[&str]| {
        let out = cli_cmd(&["cluster", "--mailbox", mb_s]).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    let nodes_json: serde_json::Value = serde_json::from_slice(&cluster(&["nodes", "--json"])).unwrap();
    assert_eq!(nodes_json[0]["node"], "local1");

    let in_file = tmp.path().join("msg.txt");
    fs::write(&in_file, "hello-cluster").unwrap();
    let cmd = r#"cat input/msg.txt data/suffix > "$TMPDIR/reply.txt"
        mv "$TMPDIR/reply.txt" output/
        echo ran:$PODDO_TASK_ID:$PODDO_CPUS"#;
    let mut args = vec!["submit", "--name", "e2e-echo", "--cpus", "2", "--ram-gb", "4", "--tag", "testnode"];
    let input = in_file.to_str().unwrap();
    args.extend(["--shared-data", "suffix"]);
    args.extend(["--input", input, "--require-output", "reply.txt", "--cmd", cmd, "--wait", "--json"]);
    let res_json: serde_json::Value = serde_json::from_slice(&cluster(&args)).unwrap();
    assert_eq!(res_json["status"], "succeeded");
    let task_id = res_json["task_id"].as_str().unwrap();
    assert_eq!(read_output(&Mailbox::new(&mb), task_id, "reply.txt"), "hello-cluster-cached");
    let parts: Vec<&str> = task_id.split("--").collect();
    assert_eq!(parts.len(), 3, "unexpected task_id format: {task_id}");
    assert_eq!(parts[0].len(), 10); // YYYY-MM-DD
    assert_eq!(parts[1].len(), 8); // HH-MM-SS
    assert_eq!(parts[2].len(), 6); // 6-char hex hash

    for extra in [&["logs", task_id][..], &["logs", "-f", task_id][..]] {
        assert!(String::from_utf8_lossy(&cluster(extra)).contains(&format!("ran:{task_id}:2")));
    }

    #[allow(unsafe_code)]
    unsafe {
        libc::kill(libc::pid_t::try_from(worker.id()).unwrap(), libc::SIGTERM);
    }
    let _ = worker.wait();
    assert_eq!(Mailbox::new(&mb).read_node_status("local1").unwrap().unwrap().state, "offline");
}

#[test]
fn wait_any_wait_timeout_and_nested_cleaner_invocation() {
    struct RecordingPodman(Mutex<Vec<String>>);
    impl Podman for RecordingPodman {
        fn output(&self, args: &[&str]) -> anyhow::Result<CmdOutput> {
            self.0.lock().push(format!("podman {}", args.join(" ")));
            let stdout = if args.first().copied() == Some("ps") { "nested-cid-1\n".into() } else { String::new() };
            Ok(CmdOutput { code: 0, stdout, stderr: String::new() })
        }
        fn status(&self, _args: &[&str]) -> anyhow::Result<i32> {
            Ok(0)
        }
        fn available(&self) -> bool {
            true
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mb = Mailbox::new(tmp.path().join("mb"));
    let cfg = fast_worker_cfg("n1", tmp.path());
    let rec = Arc::new(RecordingPodman(Mutex::new(Vec::new())));
    let _w = WorkerGuard::spawn_online(&mb, cfg, Some(rec.clone()));

    let id_fast = submit(&mb, &simple_spec("fast", 1, 2), "echo fast");
    let mut slow = simple_spec("slow", 1, 2);
    slow.timeouts.wall_sec = 20;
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
    let calls = rec.0.lock().clone();
    assert!(calls.iter().any(|c| c.contains(&format!("label=poddo.task={id_slow}"))));
    assert!(calls.iter().any(|c| c.contains("rm -f nested-cid-1")));
}

#[test]
fn wait_retries_invisible_task_and_distinguishes_visibility_from_timeout() {
    let (_tmp, mb, _worker) = start_single_worker();
    let ids = ["late-task".to_owned()];
    let opts = WaitOptions { visibility_timeout: Some(Duration::from_millis(40)), ..fast_wait_opts(2) };
    assert_eq!(cluster_wait(&mb, &ids, opts).unwrap(), 3);
    assert_eq!(wait_one(&mb, "late-task", 0), 124);
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(80));
            let mut spec = simple_spec("late", 1, 1);
            spec.task_id = "late-task".into();
            submit(&mb, &spec, "echo ready");
        });
        assert_eq!(wait_one(&mb, "late-task", 5), 0);
    });
}
