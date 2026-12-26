//! Drive the real helper protocol. Keep the worker control pipe open until
//! the report arrives. The child receives a writable descriptor deliberately.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

#[allow(unsafe_code)]
fn monotonic() -> Duration {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) }, 0);
    Duration::new(now.tv_sec.try_into().unwrap(), now.tv_nsec.try_into().unwrap())
}

fn helper(cmd: &mut Command, mailbox: &Path, registered: bool, limit: Option<Duration>) -> Result<Value> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut input = child.stdin.take().context("missing input")?;
    let mut request: Value = serde_json::from_str(
        r#"{
        "nested":false,
        "env":{"BASH_ENV":"before-script"},
        "descendant_grace":{"secs":2,"nanos":0},
        "sigkill_grace":{"secs":2,"nanos":0},
        "deadline":{"secs":1000000000000,"nanos":0}
    }"#,
    )?;
    if let Some(limit) = limit {
        request["deadline"] = serde_json::to_value(monotonic() + limit)?;
    }
    request["mailbox"] = serde_json::to_value(mailbox)?;
    request["registered"] = registered.into();
    writeln!(input, "{request}")?;
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() > Duration::from_secs(30) {
            child.kill()?;
            child.wait()?;
            anyhow::bail!("helper timed out");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "helper failed: {out:?}");
    Ok(serde_json::from_slice(&out.stdout)?)
}

// Only run this where the job has process IDs of its own.
const HARMFUL: &str = r#"
echo "ran $$ $PPID"
if test $$ != 2; then echo "no namespace"; exit 0; fi
sleep 1000 &
kill -9 1
kill -9 -1
echo "still here"
"#;

#[test]
fn a_job_cannot_signal_anything_outside_itself() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("mailbox"))?;
    fs::write(dir.path().join("before-script"), "")?;
    fs::write(dir.path().join("run.sh"), HARMFUL)?;
    let mut neighbour = Command::new("sleep").arg("1000").spawn()?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_podly"));
    cmd.current_dir(dir.path()).args(["worker", "supervise", "log"]);
    let report = helper(&mut cmd, &dir.path().join("mailbox"), false, None);
    let survived = neighbour.try_wait()?.is_none();
    neighbour.kill()?;
    neighbour.wait()?;
    assert!(survived);
    assert_eq!(report?["Exited"]["code"], 0);
    let log = fs::read_to_string(dir.path().join("log"))?;
    assert!(log == "ran 2 1\nstill here\n" || log.ends_with("no namespace\n"), "{log}");
    Ok(())
}

#[test]
fn the_helper_alone_enforces_the_time_limit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("mailbox"))?;
    fs::write(dir.path().join("before-script"), "")?;
    fs::write(dir.path().join("run.sh"), "trap 'echo stopping; exit 3' TERM\necho up\nsleep 60 & wait")?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_podly"));
    cmd.current_dir(dir.path()).args(["worker", "supervise", "log"]);
    // The control pipe stays open throughout. Nobody asks it to stop.
    let start = Instant::now();
    let report = helper(&mut cmd, &dir.path().join("mailbox"), false, Some(Duration::from_secs(1)))?;
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(report["Exited"]["timed_out"], true);
    assert_eq!(report["Exited"]["code"], 3);
    assert_eq!(fs::read(dir.path().join("log"))?, b"up\nstopping\n");
    Ok(())
}

#[test]
fn output_that_cannot_be_written_is_reported_and_blocks_nobody() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("mailbox"))?;
    fs::write(dir.path().join("before-script"), "")?;
    fs::write(dir.path().join("run.sh"), "head -c 1000000 /dev/zero; echo end >&2")?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_podly"));
    // Every write to this device fails as on a full disk.
    cmd.current_dir(dir.path()).args(["worker", "supervise", "/dev/full"]);
    let report = helper(&mut cmd, &dir.path().join("mailbox"), false, None)?;
    assert_eq!(report["Exited"]["code"], 0);
    assert!(report["Exited"]["lost_output"].as_str().is_some_and(|e| e.contains("No space")), "{report}");
    Ok(())
}

#[test]
fn supervisor_does_not_forward_inherited_writer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mailbox = root.join("mailbox");
    fs::create_dir(&mailbox)?;
    fs::write(mailbox.join("attempt"), "sealed")?;
    fs::write(root.join("before-script"), "if [[ -e /proc/self/fd/9 ]]; then echo bad >&9; exit 13; fi\n")?;
    fs::write(root.join("run.sh"), "echo ran\n")?;
    let mut cmd = Command::new("sh");
    cmd.current_dir(root).args([
        "-ec",
        r#"exec 9>> mailbox/attempt; exec "$@""#,
        "sh",
        env!("CARGO_BIN_EXE_podly"),
        "worker",
        "supervise",
        "log",
    ]);
    let report = helper(&mut cmd, &mailbox, false, None)?;
    assert_eq!(report["Exited"]["code"], 0);
    assert_eq!(report["Exited"]["exceeded_grace"], false);
    assert_eq!(fs::read(mailbox.join("attempt"))?, b"sealed");
    assert_eq!(fs::read(root.join("log"))?, b"ran\n");
    Ok(())
}

#[test]
#[ignore = "requires local rootless Podman, user namespaces and localhost/podly-base"]
fn registered_task_cannot_write_scheduler_or_result_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let scratch = root.join("scratch");
    fs::create_dir_all(scratch.join("tmp"))?;
    let files = ["mailbox/schedule-v1/1", "mailbox/delivery/job/result.json"];
    for name in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().context("no parent")?)?;
        fs::write(&path, b"sealed")?;
    }
    std::os::unix::fs::symlink("/mailbox", scratch.join("alias"))?;
    fs::write(
        scratch.join("before-script"),
        r#"
        for path in /mailbox/schedule-v1/1 alias/delivery/job/result.json; do
            if test -e "$path" || echo bad > "$path"; then exit 14; fi
        done
        if [[ -e /proc/self/fd/9 ]]; then exit 15; fi
        echo private >/tmp/note
        grep -qx private tmp/note
        echo isolated
    "#,
    )?;
    fs::write(scratch.join("run.sh"), HARMFUL)?;
    let mut cmd = Command::new("podman");
    cmd.args([
        "run",
        "--rm",
        "--network=none",
        "--pull=never",
        "-i",
        "--userns=keep-id:uid=1000,gid=1000",
        "--user=1000:1000",
        "--cap-drop=all",
        "--security-opt=no-new-privileges",
        "--security-opt=unmask=ALL",
        "--entrypoint=/bin/sh",
        "-w",
        "/scratch",
    ]);
    for name in ["mailbox", "scratch"] {
        cmd.arg("-v").arg(format!("{}/{name}:/{name}:rw", root.display()));
    }
    cmd.arg("-v").arg(format!("{}:/usr/local/bin/podly:ro", env!("CARGO_BIN_EXE_podly"))).args([
        "localhost/podly-base",
        "-ec",
        "exec 9>>/mailbox/delivery/job/result.json; exec /usr/local/bin/podly worker supervise log",
    ]);
    let report = helper(&mut cmd, Path::new("/mailbox"), true, None)?;
    assert_eq!(report["Exited"]["code"], 0);
    assert_eq!(report["Exited"]["exceeded_grace"], false);
    let log = fs::read_to_string(scratch.join("log"))?;
    assert!(log.starts_with("isolated\nran 2 1\nstill here\n"), "{log}");
    for name in files {
        assert_eq!(fs::read(root.join(name))?, b"sealed");
    }
    Ok(())
}
