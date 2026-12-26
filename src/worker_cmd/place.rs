//! Where a worker runs, and when it is certainly dead.
//!
//! The container is the only record on the host. It never restarts, and all
//! processes of a worker end with it. So a worker is dead if its machine has
//! booted since, or if its container no longer runs there. Nobody can tell
//! from another machine, and silence proves nothing.
//! See verification/runtime/Replace.tla.
use std::fs;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::{
    mailbox::Mailbox,
    runner::{HostEnv, Podman},
    sandbox::Container,
    scheduler::{Request, Retirement, Verdict, Worker},
};

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Place {
    host: String,
    /// Survives a reboot, but some systems have none.
    machine: Option<String>,
    boot: String,
    /// Another user, or another Podman storage, does not see our containers.
    account: String,
}

/// What this machine can tell about a worker from its registration.
#[derive(Debug, PartialEq)]
pub(super) enum Fate {
    Dead,
    Running,
    /// Only somebody there can tell. Holds a description of the place.
    Elsewhere(String),
}

impl Place {
    #[allow(unsafe_code)]
    pub(super) fn here(env: &dyn HostEnv, runner: &dyn Podman) -> Result<Self> {
        let info = runner.checked(
            &["info", "--format", "{{.Host.ServiceIsRemote}}\n{{.Store.GraphRoot}}"],
            "cannot verify Podman service",
        )?;
        let (remote, store) = info.stdout.trim().split_once('\n').context("incomplete Podman info")?;
        ensure!(remote == "false", "workers require local Podman");
        let machine = fs::read_to_string("/etc/machine-id").unwrap_or_default().trim().to_owned();
        let usable = machine.len() == 32 && machine.bytes().all(|b| b.is_ascii_hexdigit()) && machine != "0".repeat(32);
        let user = unsafe { libc::getuid() };
        Ok(Self {
            host: env.hostname().replace('/', "_"),
            machine: usable.then_some(machine),
            boot: fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().to_owned(),
            account: format!("{:.12}", format!("{:x}", Sha256::digest(format!("{user} {store}")))),
        })
    }

    /// Stored with the registration. Names this one container forever.
    pub(super) fn binding(&self, instance: &str) -> String {
        let machine = self.machine.as_deref().unwrap_or("-");
        [&self.host, machine, &self.boot, &self.account, instance].join("/")
    }

    fn parse(binding: &str) -> Option<(Self, &str)> {
        let [host, machine, boot, account, instance] = *binding.split('/').collect::<Vec<_>>().as_slice() else {
            return None;
        };
        let machine = (machine != "-").then(|| machine.to_owned());
        Some((Self { host: host.into(), machine, boot: boot.into(), account: account.into() }, instance))
    }

    pub(super) fn judge(&self, runner: &dyn Podman, binding: &str) -> Result<Fate> {
        let Some((old, instance)) = Self::parse(binding) else {
            return Ok(Fate::Elsewhere("an unknown machine".into()));
        };
        // System containers on one host share its boot ID, but not its machine ID.
        let same = old.machine == self.machine && (old.machine.is_some() || old.host == self.host);
        if !same || (old.boot != self.boot && old.machine.is_none()) {
            return Ok(Fate::Elsewhere(old.host));
        }
        if old.boot != self.boot {
            return Ok(Fate::Dead);
        }
        if old.account != self.account {
            return Ok(Fate::Elsewhere(format!("{} under another user or Podman storage", old.host)));
        }
        let filter = format!("label=podly.instance={instance}");
        let found = runner.checked(
            &["ps", "--all", "--filter", &filter, "--format", "{{.State}}"],
            "cannot tell whether the worker still runs",
        )?;
        let alive = found.nonempty_lines().iter().any(|state| !ended(state));
        Ok(if alive { Fate::Running } else { Fate::Dead })
    }
}

/// Podman states in which no process of a container is left.
fn ended(status: &str) -> bool {
    matches!(status.to_ascii_lowercase().as_str(), "exited" | "stopped" | "created" | "configured" | "dead")
}

pub(super) fn alive(c: &Container) -> bool {
    !ended(&c.state.status)
}

/// Give up the name of a dead worker. Its open jobs become crashed.
pub(super) fn retire(mb: &Mailbox, w: &Worker) -> Result<()> {
    let r = &w.registration;
    let request = Request::Retire(Retirement { execution: r.execution.clone(), binding: r.binding.clone() });
    ensure!(mb.decide(&request)? == Verdict::Recorded, "cannot record that worker `{}` stopped. Repeat this", r.name);
    Ok(())
}

/// Make the name available if its last worker is certainly dead.
pub(super) fn free_name(mb: &Mailbox, name: &str, here: &Place, runner: &dyn Podman) -> Result<()> {
    let Some(w) = mb.last_worker(name)?.filter(|w| !w.retired) else { return Ok(()) };
    match here.judge(runner, &w.registration.binding)? {
        Fate::Dead => retire(mb, &w),
        Fate::Running => bail!("worker `{name}` still runs on this machine in another container"),
        Fate::Elsewhere(place) => bail!(
            "worker `{name}` runs on {place}. Stop it there. If that machine is gone for good, run `podly worker stop --gone --name {name}`"
        ),
    }
}

#[test]
fn only_the_same_machine_can_tell_that_a_worker_is_dead() -> Result<()> {
    struct Containers(&'static str);
    impl Podman for Containers {
        fn output(&self, _: &[&str]) -> Result<crate::runner::CmdOutput> {
            Ok(crate::runner::CmdOutput { code: 0, stdout: self.0.into(), stderr: String::new() })
        }
        fn status(&self, _: &[&str]) -> Result<i32> {
            bail!("unexpected")
        }
        fn available(&self) -> bool {
            true
        }
    }
    let here = Place { host: "oak".into(), machine: Some("m1".into()), boot: "b1".into(), account: "a".into() };
    let fate = |place: &Place, states| here.judge(&Containers(states), &place.binding("i"));
    for state in ["running", "Paused", "stopping", "initialized", "unknown", "exited\nrunning"] {
        assert_eq!(fate(&here, state)?, Fate::Running, "{state}");
    }
    for state in ["", "exited", "Created"] {
        assert_eq!(fate(&here, state)?, Fate::Dead, "{state}");
    }
    let reboot = Place { boot: "b0".into(), ..here.clone() };
    assert_eq!(fate(&reboot, "running")?, Fate::Dead);
    assert_eq!(fate(&Place { account: "b".into(), ..reboot.clone() }, "")?, Fate::Dead);
    for other in [
        Place { machine: Some("m2".into()), ..reboot.clone() },
        Place { machine: None, ..reboot },
        Place { account: "b".into(), ..here.clone() },
        // A system container on the same host.
        Place { machine: Some("m2".into()), ..here.clone() },
        Place { machine: None, ..here.clone() },
    ] {
        assert!(matches!(fate(&other, "")?, Fate::Elsewhere(_)), "{other:?}");
    }
    // Without a machine ID, a different boot can be another machine.
    let anonymous = Place { machine: None, ..here.clone() };
    let later = Place { boot: "b2".into(), ..anonymous.clone() };
    assert!(matches!(later.judge(&Containers(""), &anonymous.binding("i"))?, Fate::Elsewhere(_)));
    let neighbor = Place { host: "elm".into(), ..anonymous.clone() };
    assert!(matches!(neighbor.judge(&Containers(""), &anonymous.binding("i"))?, Fate::Elsewhere(_)));
    assert_eq!(anonymous.judge(&Containers(""), &anonymous.binding("i"))?, Fate::Dead);
    assert!(matches!(here.judge(&Containers(""), "damaged")?, Fate::Elsewhere(_)));
    Ok(())
}
