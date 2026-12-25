//! Replay the observations exported by verification/runtime/RuntimeTrace.tla.
//! The scripts count their own starts independently of all scheduler decisions.
#![cfg(target_os = "linux")]

#[path = "support/worker.rs"]
mod worker;
use std::{
    fs,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use podly::{
    mailbox::Mailbox,
    scheduler::{Client, Terminal},
};
use podly_db::Database;
use serde_json::Value;
use worker::{WorkerProcess, command, worker};

fn wait_until(worker: &mut WorkerProcess, ready: impl Fn() -> bool) -> Result<()> {
    let start = Instant::now();
    while !ready() {
        ensure!(worker.0.try_wait()?.is_none(), "worker exited before observation");
        ensure!(start.elapsed() < Duration::from_secs(20), "worker observation timed out");
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

#[test]
fn real_starts_and_terminal_decisions_match_runtime_trace() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let mailbox = dir.join("mailbox");
    let scratch = dir.join("scratch");
    fs::create_dir(&mailbox)?;
    Mailbox::new(&mailbox).ensure_layout()?;
    fs::create_dir(&scratch)?;
    let cluster = |args: &[&str], expected| -> Result<Value> {
        let out = command(dir).args(["cluster", "--mailbox"]).arg(&mailbox).args(args).arg("--json").output()?;
        ensure!(out.status.code() == Some(expected), "{args:?} failed: {out:?}");
        Ok(serde_json::from_slice(&out.stdout)?)
    };
    let submit = |case: &str, suffix: &str| -> Result<String> {
        let command = format!("echo start >> \"$MARKERS/{case}\" || exit 30\n{suffix}");
        let marker = format!("MARKERS={}", scratch.display());
        let reply = cluster(&["submit", "--force", "--name", case, "--env", &marker, "--cmd", &command], 0)?;
        Ok(reply["task_id"].as_str().context("missing id")?.to_owned())
    };

    // Make cancellation win before any worker could take this job.
    let queued = submit("queued", "exit 0")?;
    cluster(&["cancel", &queued], 0)?;
    let mut worker = WorkerProcess(
        worker(dir, &mailbox, "oak").args(["--cpus", "1", "--ram-gb", "4", "--scratch"]).arg(&scratch).spawn()?,
    );
    let mb = Mailbox::new(&mailbox);
    wait_until(&mut worker, || mb.read_node_status("oak").ok().flatten().is_some_and(|s| s.state == "online"))?;

    let running = submit("running", "sleep 40")?;
    wait_until(&mut worker, || scratch.join("running").exists())?;
    cluster(&["cancel", &running], 0)?;
    let success = submit("success", "echo OK > output/message")?;
    let failure = submit("failure", "exit 7")?;
    let mut observations = Vec::new();
    for (case, id, code) in
        [("failure", failure, 1), ("queued", queued, 2), ("running", running, 2), ("success", success, 0)]
    {
        let reply = cluster(&["wait", &id, "--timeout", "30"], code)?;
        let mut client = Client::new(Database::open(mailbox.join("schedule-v1"))?);
        let task = client.snapshot()?.1.tasks().get(&id).context("missing task")?;
        let path = scratch.join(case);
        let starts = if path.try_exists()? { fs::read_to_string(path)?.lines().count() } else { 0 };
        let selected = if let Some(Terminal::Published(p)) = &task.result {
            assert_eq!(task.claim.as_ref(), Some(&p.claim));
            assert_eq!(p.started, starts == 1);
            assert!(!p.selection.is_empty());
            assert_eq!(serde_json::to_value(p.status)?, reply["status"]);
            if case == "success" {
                assert!(p.delivery_complete);
                assert_eq!(reply["output_files"], serde_json::to_value(["message"])?);
            }
            true
        } else {
            assert_eq!(task.result, Some(Terminal::CanceledQueued));
            false
        };
        observations.push(serde_json::to_value((
            case,
            u8::from(task.claim.is_some()),
            u8::from(task.authorized),
            u8::from(task.canceled),
            starts,
            u8::from(selected),
            &reply["status"],
        ))?);
    }
    let expected = include_str!("runtime/trace.jsonl")
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(observations, expected);
    Ok(())
}
