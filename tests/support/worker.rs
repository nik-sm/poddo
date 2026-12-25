//! A private podly environment and a child reaped even if a test panics while it is paused.
use std::{
    path::Path,
    process::{Child, Command},
};

pub fn command(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_podly"));
    cmd.current_dir(root)
        .env("HOME", root)
        .env_remove("PODLY_MAILBOX")
        .env("PODLY_CONFIG_DIR", root.join("config"))
        .env("PODLY_STATE_DIR", root.join("state"));
    cmd
}

pub fn worker(root: &Path, mailbox: &Path, name: &str) -> Command {
    let mut cmd = command(root);
    cmd.args(["worker", "run", "--unsandboxed-test", "--name", name, "--mailbox"]).arg(mailbox);
    cmd
}

pub struct WorkerProcess(pub Child);

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
