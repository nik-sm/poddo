use std::process::Command;

#[test]
#[ignore = "requires rootless Podman on the host and internet access"]
fn sandbox_isolation() {
    let config = tempfile::tempdir().unwrap();
    // A developer's saved grants must never leak into the isolation checks.
    std::fs::write(config.path().join("podman-options.txt"), "--cap-add=SETUID\n").unwrap();
    let status = Command::new("bash")
        .arg("selftest.sh")
        .env("PODDO_BIN", env!("CARGO_BIN_EXE_poddo"))
        .env("PODDO_CONFIG_DIR", config.path())
        .status()
        .expect("run selftest.sh");
    assert!(status.success(), "selftest.sh exited with {status}");
}
