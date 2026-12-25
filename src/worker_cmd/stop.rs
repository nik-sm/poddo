//! Stop a worker now, let it finish its jobs first, or give up on one whose
//! machine is gone. Every form is safe to repeat.
use std::{
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;

use super::{
    inspect_worker, known,
    place::{Fate, Place, alive, free_name, retire},
    start::finish,
    worker_session_names,
};
use crate::{
    cli::App,
    config::resolve_optional_mailbox,
    mailbox::{Mailbox, effective_node_state, heartbeat_age_sec},
    output::{confirm, format_duration, notice},
    sandbox::SessionLock,
};

/// Then Podman kills the worker, and its jobs count as crashed. Scripts have
/// 15 seconds to end, and the worker needs a moment to save logs and results.
const STOP_SEC: u32 = 90;

#[derive(Debug, Args)]
pub struct StopArgs {
    /// Worker name (default: the one on this machine)
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// Take no new jobs, let the running ones finish, then stop. Returns at once
    #[arg(long)]
    drain: bool,
    /// Wait until the worker has drained and stopped
    #[arg(long, requires = "drain")]
    wait: bool,
    /// Its machine is gone for good. Free the name and mark its open jobs as crashed
    #[arg(long, conflicts_with = "drain")]
    gone: bool,
    /// Do not ask before giving up a worker with --gone
    #[arg(long, requires = "gone")]
    yes: bool,
    /// Mailbox of the worker (default: where it was last started)
    #[arg(long, value_name = "PATH")]
    mailbox: Option<PathBuf>,
}

pub fn stop_worker(app: App<'_>, args: StopArgs) -> Result<()> {
    let App { runner, env, paths, cwd } = app;
    paths.setup()?;
    runner.check_available()?;
    let (name, saved, names) = worker_session_names(app, args.name.as_deref())?;
    let mut lock = SessionLock::acquire(&names)?;
    let here = Place::here(env, runner)?;
    let known = known(&paths.state_dir)?;
    let mut container = inspect_worker(runner, &names, &name)?;

    let requested = args.mailbox.map(|path| cwd.join(path).canonicalize()).transpose()?;
    let used = container.as_ref().and_then(|c| c.label("podly.mailbox")).map(PathBuf::from);
    if let (Some(requested), Some(used)) = (&requested, &used) {
        ensure!(requested == used, "worker `{name}` uses a different mailbox: {}", used.display());
    }
    let configured = || resolve_optional_mailbox(None, &saved, env, false).map(|path| cwd.join(path));
    let mb = requested.or(used).or_else(|| known.get(&name).cloned()).or_else(configured).map(Mailbox::new);

    if args.gone {
        let mb = mb.context("add --mailbox PATH, the mailbox that the worker used")?;
        ensure!(
            !container.as_ref().is_some_and(alive),
            "worker `{name}` runs on this machine. Stop it with `podly worker stop`"
        );
        return give_up(&mb, &name, &here, runner, args.yes);
    }

    let mut waited_for = None;
    if args.drain
        && let Some(c) = container.as_ref().filter(|c| alive(c))
        && let Some(mb) = &mb
    {
        runner.checked(&["kill", "--signal", "USR1", &c.id], "cannot ask the worker to drain")?;
        // Return only once others see it, or a `start` right after this would
        // still take the worker for a running one.
        let since = Instant::now();
        while mb.read_node_status(&name).ok().flatten().is_some_and(|n| effective_node_state(&n) == "online") {
            ensure!(
                since.elapsed() < Duration::from_secs(10),
                "worker `{name}` got the request to drain but has not confirmed it. Repeat this"
            );
            thread::sleep(Duration::from_millis(200));
        }
        notice(format_args!("worker `{name}` takes no new jobs. {}", remaining(mb, &name)));
        if !args.wait {
            let option = args.name.as_ref().map(|n| format!(" --name {n}")).unwrap_or_default();
            notice(format_args!("to wait for that, run `podly worker stop --drain --wait{option}`"));
            return Ok(());
        }
        let id = c.id.clone();
        // Let others stop it at once in the meantime.
        drop(lock);
        while runner.check_running(&id)? {
            thread::sleep(Duration::from_secs(1));
        }
        lock = SessionLock::acquire(&names)?;
        // Leave a worker alone that somebody started since.
        container = inspect_worker(runner, &names, &name)?.filter(|c| c.id == id);
        waited_for = Some(id);
    }
    let _lock = lock;

    if let Some(mut c) = container {
        let last = mb.as_ref().map(|mb| mb.last_worker(&name)).transpose().ok().flatten().flatten();
        let jobs = mb.as_ref().zip(last).and_then(|(mb, w)| mb.open_claims(&w.registration.execution).ok());
        if alive(&c) {
            let jobs = match jobs.as_ref().map_or(0, Vec::len) {
                0 => String::new(),
                1 => " and its running job".into(),
                n => format!(" and its {n} running jobs"),
            };
            notice(format_args!(
                "stopping worker `{name}`{jobs}. Scripts get 15 seconds to end. This can take up to {STOP_SEC} seconds"
            ));
            runner.checked(&["stop", "-t", &STOP_SEC.to_string(), &c.id], "cannot stop the worker")?;
            c = inspect_worker(runner, &names, &name)?.context("worker container disappeared")?;
            ensure!(!alive(&c), "worker `{name}` is still {}. Repeat this", c.state.status);
        }
        finish(runner, &names, &name, &c)?;
        // Which jobs this interrupted, and which just made it.
        for id in jobs.iter().flatten() {
            let ended = mb.as_ref().and_then(|mb| mb.read_task_result(id).ok().flatten());
            notice(format_args!("job {id}: {}", ended.map_or("unknown", |r| r.status.as_str())));
        }
    } else if waited_for.is_none() {
        if let Some(mb) = known.get(&name).and(mb.as_ref()) {
            mb.database_id().with_context(|| format!("cannot confirm that worker `{name}` is stopped"))?;
        }
        let last = mb.as_ref().map(|mb| mb.last_worker(&name)).transpose()?.flatten();
        if let (Some(mb), Some(w)) = (&mb, &last)
            && !w.retired
        {
            free_name(mb, &name, &here, runner)?;
        } else if last.is_none() && !known.contains_key(&name) {
            if args.name.is_none() {
                notice("no worker runs on this machine");
                return Ok(());
            }
            let known = known.into_keys().collect::<Vec<_>>().join(", ");
            ensure!(!known.is_empty(), "no worker named `{name}` on this machine");
            bail!("no worker named `{name}` on this machine. Known here: {known}");
        }
    }
    notice(format_args!("worker `{name}` is stopped"));
    Ok(())
}

fn give_up(mb: &Mailbox, name: &str, here: &Place, runner: &dyn crate::runner::Podman, yes: bool) -> Result<()> {
    let w = mb.last_worker(name)?.with_context(|| format!("no worker named `{name}` in {}", mb.root().display()))?;
    if w.retired {
        notice(format_args!("worker `{name}` is stopped"));
        return Ok(());
    }
    let jobs = mb.open_claims(&w.registration.execution)?;
    if let Fate::Elsewhere(place) = here.judge(runner, &w.registration.binding)? {
        let seen = mb.read_node_status(name).ok().flatten().and_then(|n| heartbeat_age_sec(&n.heartbeat_utc));
        let seen = seen
            .and_then(|sec| u64::try_from(sec).ok())
            .map_or_else(|| "never reported".into(), |sec| format!("last reported {} ago", format_duration(sec)));
        notice(format_args!("worker `{name}` on {place} {seen}. Running jobs: {}", list(&jobs)));
        ensure!(
            yes || confirm(
                "Is that machine gone for good? Its jobs count as crashed, and if it comes back, its worker stops"
            ),
            "nothing changed. Add --yes to skip this question"
        );
    } else {
        ensure!(
            here.judge(runner, &w.registration.binding)? == Fate::Dead,
            "worker `{name}` runs on this machine. Stop it with `podly worker stop`"
        );
    }
    retire(mb, &w)?;
    notice(format_args!("worker `{name}` is given up. Jobs marked as crashed: {}", list(&jobs)));
    Ok(())
}

fn list(jobs: &[String]) -> String {
    if jobs.is_empty() { "none".into() } else { jobs.join(", ") }
}

/// What a draining worker still has to do, as far as the mailbox shows.
fn remaining(mb: &Mailbox, name: &str) -> String {
    let left = |id: &String| -> Result<u64> {
        let limit = mb.read_task_spec(id)?.context("no job")?.time_limit_sec;
        let claimed = mb.read_claim(id)?.context("no claim")?.claimed_utc;
        let elapsed = heartbeat_age_sec(&claimed).context("no claim time")?;
        Ok(limit.saturating_sub(elapsed.try_into().unwrap_or(0)))
    };
    let jobs =
        mb.last_worker(name).and_then(|w| w.map_or(Ok(Vec::new()), |w| mb.open_claims(&w.registration.execution)));
    let Ok(jobs) = jobs else {
        return "It stops by itself when its running jobs finish. The mailbox is unreachable, so they cannot be listed"
            .into();
    };
    let are = match jobs.len() {
        0 => return "None are running, so it stops now".into(),
        1 => "1 job is".to_owned(),
        n => format!("{n} jobs are"),
    };
    let most = jobs.iter().map(left).collect::<Result<Vec<_>>>().ok().and_then(|all| all.into_iter().max());
    let most = most.map(|sec| format!(", for at most {}", format_duration(sec))).unwrap_or_default();
    format!("{are} still running{most}. The worker stops by itself after that")
}
