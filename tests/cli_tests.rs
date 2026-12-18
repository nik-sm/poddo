use std::{fs, os::unix::fs::PermissionsExt, process::Command};

use clap::{CommandFactory, Parser};
use poddo::{cli::Cli, mailbox::Mailbox};
use serde_json::Value;

fn cli() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_poddo"));
    cmd.env_remove("PODDO_MAILBOX")
        .env_remove("PODDO_STATE_DIR")
        .env_remove("PODDO_CONFIG_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME");
    cmd
}

#[test]
fn discover_commands_without_a_home_or_podman() {
    Cli::command().debug_assert();
    let out = cli().env_remove("HOME").env("PATH", "").args(["commands", "--json"]).output().unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    let index: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    let flags = |command: &str| index.iter().find(|e| e["command"] == command).unwrap()["flags"].as_array().unwrap();
    assert!(flags("poddo").contains(&Value::from("--save")));
    assert!(flags("poddo cluster submit").contains(&Value::from("--mailbox")));
    assert!(flags("poddo worker doctor").contains(&Value::from("--json")));
    assert!(!flags("poddo worker register").contains(&Value::from("--poddo-linux-bin")));
    for entry in index {
        let path = entry["command"].as_str().unwrap();
        assert!(entry["usage"].as_str().unwrap().contains(path));
        let mut args: Vec<_> = path.split_whitespace().collect();
        args.push("--help");
        assert_eq!(Cli::try_parse_from(args).unwrap_err().kind(), clap::error::ErrorKind::DisplayHelp);
    }
}

#[test]
fn command_table_separates_command_groups() {
    let out = cli().args(["commands"]).output().unwrap();
    assert!(out.status.success());
    let table = String::from_utf8(out.stdout).unwrap();
    let groups: Vec<_> = table.split("\n\n").collect();
    assert_eq!(groups.len(), 5);
    assert!(groups[0].starts_with("COMMAND"));
    assert!(groups[1].starts_with("poddo "));
    assert!(groups[2].starts_with("poddo worker "));
    assert!(groups[3].starts_with("poddo cluster "));
    assert!(groups[4].starts_with("Append --help"));
}

#[test]
fn machine_readable_host_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run = |args: &[&str]| {
        let out = cli()
            .env("HOME", root)
            .env("PATH", root)
            .current_dir(root)
            .env_remove("NO_COLOR")
            .env("TERM", "xterm-256color")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.stdout.contains(&0x1b));
        (out.status.code(), serde_json::from_slice::<Value>(&out.stdout).unwrap())
    };
    let (code, desc) = run(&["describe", "--json"]);
    assert_eq!(code, Some(0));
    assert_eq!(desc["allowlist"], root.canonicalize().unwrap().join(".config/poddo/allowlist.txt").to_str().unwrap());
    let (code, report) = run(&["worker", "doctor", "--json"]);
    assert_eq!(code, Some(1));
    assert_eq!(report["checks"][0]["status"], "fail");
    assert!(report["checks"][0]["fix"].is_string());

    let (_, custom) = run(&["worker", "doctor", "--config", "custom.toml", "--json"]);
    for name in ["mailbox", "scratch"] {
        let check = custom["checks"].as_array().unwrap().iter().find(|item| item["name"] == name).unwrap();
        assert!(check["fix"].as_str().unwrap().contains("custom.toml"));
    }

    let podman = root.join("podman");
    fs::write(&podman, "#!/bin/sh\ncase $1 in\nps) echo poddo-demo;;\ncontainer) printf 'sandbox\\tpoddo-demo\\tnow\\t/project dir\\n';;\nesac\n").unwrap();
    fs::set_permissions(&podman, fs::Permissions::from_mode(0o755)).unwrap();
    let (code, boxes) = run(&["ls", "--json"]);
    assert_eq!(code, Some(0));
    assert_eq!(boxes[0]["folder"], "/project dir");
}

#[test]
fn submit_validates_arguments_and_inputs_before_enqueue() {
    for extra in [&[][..], &["--cmd", "true", "run.sh"], &["--cmd", "true", "--quiet", "--json"]] {
        let args = ["poddo", "cluster", "submit"].iter().chain(extra);
        assert!(Cli::try_parse_from(args).is_err());
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("file"), "a").unwrap();
    fs::write(root.join("sub/file"), "b").unwrap();
    for input in ["missing", "sub/file"] {
        let out = cli()
            .current_dir(root)
            .env("HOME", root)
            .args(["cluster", "submit", "--mailbox", ".", "--cmd", "true", "--force", "--dry-run"])
            .args(["--input", "file", "--input", input])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--input"));
    }
    assert!(!root.join("queue").exists());
}

#[test]
fn submit_rejects_reused_ids_before_and_after_claim() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mb = Mailbox::new(root);
    fs::write(root.join("spec.json"), r#"{"task_id":"example"}"#).unwrap();
    let submit = |extra: &[&str]| {
        cli()
            .current_dir(root)
            .env("HOME", root)
            .env("PODDO_MAILBOX", root)
            .args(["cluster", "submit", "--force", "--spec", "spec.json", "--cmd", "true"])
            .args(extra)
            .output()
            .unwrap()
    };
    let reject_duplicate = || {
        for flags in [&["--dry-run"][..], &[]] {
            let out = submit(flags);
            assert_eq!(out.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&out.stderr).contains("already exists"));
        }
    };
    // Simulate another submitter still copying inputs before publication.
    let staging = root.join("queue/.tmp-example");
    fs::create_dir_all(&staging).unwrap();
    for flags in [&["--dry-run"][..], &[]] {
        assert_eq!(submit(flags).status.code(), Some(1));
        assert!(staging.is_dir());
        assert!(!mb.queued_task_dir("example").exists());
    }
    fs::remove_dir(staging).unwrap();
    assert_eq!(submit(&["--quiet"]).stdout, b"example\n");
    reject_duplicate();
    mb.cancel_task("example").unwrap();
    reject_duplicate();
    assert!(!mb.queued_task_dir("example").exists());
    assert!(mb.read_task_result("example").unwrap().is_some());
}

#[test]
fn logs_preserve_raw_bytes_and_tail_the_selected_stream() {
    let tmp = tempfile::tempdir().unwrap();
    let mb = Mailbox::new(tmp.path());
    let id = mb.submit_task(&Default::default(), b"true", &[]).unwrap();
    mb.cancel_task(&id).unwrap();
    let raw = b"raw\xff\0\r\nno trailing newline";
    fs::write(mb.task_dir(&id).join("stdout.log"), raw).unwrap();
    fs::write(mb.task_dir(&id).join("stderr.log"), "first\r\nlast").unwrap();
    let logs = |flags: &[&str]| {
        let out = cli()
            .env("HOME", tmp.path())
            .env("PODDO_MAILBOX", tmp.path())
            .args(["cluster", "logs", &id])
            .args(flags)
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    };
    assert_eq!(logs(&[]), raw);
    assert_eq!(logs(&["--follow"]), raw);
    assert!(logs(&["--tail", "0"]).is_empty());
    assert_eq!(logs(&["--stderr", "--tail", "1"]), b"last\n");
}

#[test]
fn wait_counts_distinct_ids_and_rejects_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let mb = Mailbox::new(tmp.path());
    let id = mb.submit_task(&Default::default(), b"true", &[]).unwrap();
    mb.cancel_task(&id).unwrap();
    let out = cli()
        .env("HOME", tmp.path())
        .env("PODDO_MAILBOX", tmp.path())
        .args(["cluster", "wait", &id, &id, "--timeout", "0", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["status"], "canceled");
    for invalid in ["", "..", "invalid/id", ".hidden", "/absolute"] {
        assert!(mb.cancel_task(invalid).is_err());
    }
}

// util-linux script gives the child a real PTY even on a non-interactive CI runner.
#[cfg(target_os = "linux")]
#[test]
fn wait_progress_uses_stderr_terminal_colors() {
    let tmp = tempfile::tempdir().unwrap();
    let mb = Mailbox::new(tmp.path());
    let queued = mb.submit_task(&Default::default(), b"true", &[]).unwrap();
    let running = mb.submit_task(&Default::default(), b"true", &[]).unwrap();
    assert!(mb.try_claim(&running).unwrap());
    mb.write_task_status(&poddo::mailbox::TaskStatus {
        task_id: running.clone(),
        node: "local".into(),
        phase: "running".into(),
        ..Default::default()
    })
    .unwrap();
    let canceled = mb.submit_task(&Default::default(), b"true", &[]).unwrap();
    mb.cancel_task(&canceled).unwrap();

    for no_color in [false, true] {
        let mut cmd = Command::new("script");
        cmd.args([
            "-qec",
            "exec \"$BIN\" cluster wait \"$QUEUED\" \"$RUNNING\" \"$CANCELED\" --timeout 0 >/dev/null",
            "/dev/null",
        ])
        .env("BIN", env!("CARGO_BIN_EXE_poddo"))
        .env("PODDO_MAILBOX", tmp.path())
        .env("QUEUED", &queued)
        .env("RUNNING", &running)
        .env("CANCELED", &canceled)
        .env("TERM", "xterm-256color")
        .env("SHELL", "/bin/sh")
        .env_remove("NO_COLOR");
        if no_color {
            cmd.env("NO_COLOR", "1");
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(124));
        let progress = String::from_utf8(out.stdout).unwrap();
        for (state, color) in [("queued", 33), ("running", 36), ("canceled", 33)] {
            let expected = if no_color { state.into() } else { format!("\x1b[{color}m{state}\x1b[0m") };
            assert!(progress.contains(&expected), "{progress:?}");
        }
        if no_color {
            assert!(!progress.contains('\x1b'));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn interrupted_interactive_attach_disables_terminal_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let podman = tmp.path().join("podman");
    fs::write(
        &podman,
        r#"#!/bin/sh
case $1 in
    container) echo true ;;
    exec) exit "$TEST_EXIT" ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&podman, fs::Permissions::from_mode(0o755)).unwrap();

    let run = |tty: bool, code: i32, term: &str| {
        let mut cmd = if tty {
            let mut c = Command::new("script");
            c.args(["-qec", "exec \"$BIN\" worker shell --name test", "/dev/null"])
                .env("BIN", env!("CARGO_BIN_EXE_poddo"))
                .env("SHELL", "/bin/sh");
            c
        } else {
            let mut c = cli();
            c.args(["worker", "shell", "--name", "test"]);
            c
        };
        if term.is_empty() {
            cmd.env_remove("TERM");
        } else {
            cmd.env("TERM", term);
        }
        let out = cmd
            .env("PATH", format!("{}:/usr/bin:/bin", tmp.path().display()))
            .env("PODDO_CONFIG_DIR", tmp.path())
            .env("TEST_EXIT", code.to_string())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code));
        String::from_utf8(out.stdout).unwrap()
    };
    // During stop, exec can exit 255 while inspect still reports running.
    for code in [255, 125, 137, 143] {
        let output = run(true, code, "xterm-256color");
        for mode in [1000, 1002, 1003, 1004, 1006, 2004, 1049, 1] {
            assert!(output.contains(&format!("\x1b[?{mode}l")), "{code}: {mode}");
        }
        assert!(output.contains("\x1b[?25h"));
        assert!(output.contains("\x1b[>4;0m"));
        assert!(output.contains("\x1b[=0u"));
    }
    for code in [0, 1, 130] {
        let output = run(true, code, "xterm");
        for mode in [9, 1000, 1001, 1002, 1003, 1005, 1006, 1015, 1016] {
            assert!(output.contains(&format!("\x1b[?{mode}l")), "{code}: {mode}");
        }
        assert!(!output.contains("\x1b[?1049l"));
    }
    let fallback = run(true, 137, "");
    assert!(fallback.contains("\x1b[?1002l"));
    assert!(fallback.contains("\x1b[?1049l"));
    assert!(run(true, 255, "dumb").is_empty());
    assert!(run(false, 255, "xterm").is_empty());
}
