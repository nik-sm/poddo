//! Disposable CLI and mailbox fixtures for client presentation and race tests.
//! Actual workers use the process and host checks in the runtime tests.
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result, ensure};
use podly::{
    mailbox::{Mailbox, NodeStatus, TaskResult, TaskStatus, generate_instance_id, now_utc_rfc3339},
    scheduler::*,
};
use podly_db::{Database, Outcome};

pub fn temp_mailbox(relative: &str) -> (tempfile::TempDir, Mailbox) {
    let tmp = tempfile::tempdir().unwrap();
    let mb = Mailbox::new(tmp.path().join(relative));
    (tmp, mb)
}

pub fn cli() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_podly"));
    cmd.env_remove("PODLY_MAILBOX")
        .env_remove("PODLY_STATE_DIR")
        .env_remove("PODLY_CONFIG_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME");
    cmd
}

pub fn cluster_cmd(home: &Path, mailbox: &Path) -> Command {
    let _ = std::fs::create_dir(mailbox);
    let mut cmd = cli();
    cmd.current_dir(home).env("HOME", home).env("PODLY_MAILBOX", mailbox).arg("cluster");
    cmd
}

#[track_caller]
pub fn json(out: Output, code: i32) -> serde_json::Value {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    assert!(!out.stdout.contains(&0x1b), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

pub fn state(mb: &Mailbox) -> Result<Client> {
    Ok(Client::new(Database::open(mb.root().join("schedule-v1"))?))
}
pub fn issue(mb: &Mailbox, r: Request) -> Result<bool> {
    let mut client = state(mb)?;
    loop {
        match client.plan(&r)? {
            Plan::Pending(p) => {
                if client.commit(&p)? == Outcome::Committed {
                    return Ok(true);
                }
            }
            Plan::Observed(v) => return Ok(v == Verdict::Recorded),
        }
    }
}

pub fn node_status(node: &str, instance: &str, state: &str) -> NodeStatus {
    NodeStatus { node: node.into(), instance_id: instance.into(), state: state.into(), ..Default::default() }
}

pub fn task_status(id: &str, node: &str, instance: &str, phase: &str) -> TaskStatus {
    TaskStatus {
        task_id: id.into(),
        node: node.into(),
        instance_id: instance.into(),
        phase: phase.into(),
        ..Default::default()
    }
}

pub trait Fixture {
    fn try_claim(&self, id: &str, node: &str, instance_id: &str) -> Result<bool>;
    fn write_task_result(&self, r: &TaskResult) -> Result<()>;
    fn live(&self, id: &str) -> Result<PathBuf>;
}

impl Fixture for Mailbox {
    fn try_claim(&self, id: &str, node: &str, instance_id: &str) -> Result<bool> {
        let grant = Registration {
            name: node.into(),
            execution: instance_id.into(),
            binding: instance_id.into(),
            after: None,
            cpus: 32,
            ram_gb: 128,
            scratch_gb: None,
            devices: Default::default(),
            tags: Default::default(),
            data: false,
            nested: false,
        };
        ensure!(issue(self, Request::Register(grant))?, "test registration failed");
        let id = state(self)?.snapshot()?.1.tasks().get(id).context("missing submission")?.submission.id.clone();
        let nonce = format!("{}@{}", generate_instance_id()?, now_utc_rfc3339());
        issue(self, Request::Claim(Claim { id, execution: instance_id.into(), nonce }))
    }
    fn write_task_result(&self, r: &TaskResult) -> Result<()> {
        if self.read_claim(&r.task_id)?.is_none() {
            ensure!(self.try_claim(&r.task_id, &r.node, "test")?);
        }
        let mut client = state(self)?;
        let claim =
            client.snapshot()?.1.tasks().get(&r.task_id).and_then(|t| t.claim.clone()).context("missing claim")?;
        ensure!(issue(self, Request::Authorize(claim.clone()))?);
        let token = generate_instance_id()?;
        let dir = self.root().join("delivery").join(&token).join("meta");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("result.json"), serde_json::to_vec(r)?)?;
        let status = serde_json::from_value(serde_json::to_value(r.status)?)?;
        ensure!(issue(
            self,
            Request::Publish(Publication {
                claim,
                status,
                started: true,
                selection: format!("{token}:meta"),
                delivery_complete: true
            })
        )?);
        Ok(())
    }
    fn live(&self, id: &str) -> Result<PathBuf> {
        let mut c = state(self)?;
        let token = &c.snapshot()?.1.tasks().get(id).context("missing task")?.submission.id.submission;
        let dir = self.root().join("live").join(token);
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}
