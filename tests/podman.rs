use std::process::Command;

#[test]
#[ignore = "requires rootless Podman on the host and internet access"]
fn sandbox_isolation() {
    let config = tempfile::tempdir().unwrap();
    // A developer's saved grants must never leak into the isolation checks.
    std::fs::write(config.path().join("podman-options.txt"), "--cap-add=SETUID\n").unwrap();
    let status = Command::new("bash")
        .arg("selftest.sh")
        .env("PODLY_BIN", env!("CARGO_BIN_EXE_podly"))
        .env("PODLY_CONFIG_DIR", config.path())
        .status()
        .expect("run selftest.sh");
    assert!(status.success(), "selftest.sh exited with {status}");
}

// Also runs inside the nested development sandbox. Use a private workspace
// and verify the data visible to the command, independently of inspect output.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires rootless Podman and the Podly base image"]
fn retargeted_mailbox_requires_restart() {
    use std::{fs, os::unix::fs::symlink};
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir(&project).unwrap();
    let link = root.path().join("current");
    let point_to = |name: &str| {
        let dir = root.path().join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("marker"), name).unwrap();
        symlink(dir, &link).unwrap();
    };
    let run = |args: &[&str]| {
        Command::new("timeout")
            .args(["-k", "5", "120", env!("CARGO_BIN_EXE_podly")])
            .args(args)
            .env("PODLY_MAILBOX", &link)
            .env("PODLY_CONFIG_DIR", root.path().join("config"))
            .env("PODLY_STATE_DIR", root.path().join("state"))
            .current_dir(&project)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    let start = || run(&["run", "--offline", "--cluster", "--", "cat", "/mailbox/marker"]);
    point_to("first");
    let first = start();
    let client = run(&["run", "--cluster", "--", "podly", "--version"]);
    fs::remove_file(&link).unwrap();
    point_to("second");
    let changed = run(&["run", "--cluster", "--", "cat", "/mailbox/marker"]);
    let original = run(&["run", "--", "cat", "/mailbox/marker"]);
    let stopped = run(&["stop"]);
    assert!(first.status.success(), "{first:?}");
    assert_eq!(first.stdout, b"first");
    assert!(client.status.success(), "{client:?}");
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(!changed.status.success(), "{changed:?}");
    assert!(String::from_utf8_lossy(&changed.stderr).contains("podly stop"), "{changed:?}");
    assert_eq!(original.stdout, b"first");
    let second = start();
    let stopped = run(&["stop"]);
    assert!(second.status.success(), "{second:?}");
    assert_eq!(second.stdout, b"second");
    assert!(stopped.status.success(), "{stopped:?}");
}
