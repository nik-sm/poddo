use std::{
    cell::RefCell,
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use super::{Owner, task_argument};
use crate::{
    mailbox::{CancelOutcome, LEFTOVERS, Mailbox, effective_node_state, heartbeat_age_sec, inputs::again, validate_id},
    output::{confirm, error, hint, notice, plain, print_json},
};

#[derive(Serialize)]
struct Report<'a> {
    task_id: &'a str,
    outcome: &'static str,
    detail: String,
}

fn seconds(text: &str) -> Option<u64> {
    let unit = [("s", 1), ("m", 60), ("h", 3600), ("d", 86_400)];
    let (number, factor) = unit.iter().find_map(|(suffix, sec)| Some((text.strip_suffix(suffix)?, *sec)))?;
    number.parse::<u64>().ok()?.checked_mul(factor)
}

/// A length of time. A plain number means seconds.
pub fn parse_seconds(text: &str) -> Result<u64, String> {
    text.parse().ok().or_else(|| seconds(text)).ok_or_else(|| "use a number and a unit, such as 90s, 30m or 4h".into())
}

/// An age as the user wrote it, and in seconds.
#[derive(Clone, Debug)]
pub struct Age(String, i64);

pub fn parse_age(text: &str) -> Result<Age, String> {
    seconds(text)
        .and_then(|sec| i64::try_from(sec).ok())
        .map(|sec| Age(text.into(), sec))
        .ok_or_else(|| "use a number and a unit, such as 30d, 12h or 45m".into())
}

fn for_each_task(ids: &[String], json: bool, action: impl Fn(&str) -> Result<(&'static str, String)>) -> Result<i32> {
    ensure!(!ids.is_empty(), "specify one or more job IDs");
    let mut reports = Vec::new();
    let mut failed = false;
    for task_id in ids {
        let result = validate_id(task_id).and_then(|()| action(task_id));
        let (outcome, detail) = result.unwrap_or_else(|error| {
            failed = true;
            ("error", format!("{error:#}"))
        });
        if json {
            reports.push(Report { task_id, outcome, detail });
        } else {
            let prefix = if outcome == "error" { "error: " } else { "" };
            let line = format!("{task_id}: {prefix}{detail}");
            println!("{}", plain(line));
        }
    }
    if json {
        match reports.as_slice() {
            [only] => print_json(only)?,
            _ => print_json(&reports)?,
        }
    }
    Ok(i32::from(failed))
}

/// Submit a copy of an earlier task, with the same script, settings and inputs.
pub fn cluster_resubmit(mailbox: &Mailbox, id: &str, quiet: bool, json: bool) -> Result<()> {
    validate_id(id)?;
    let mut spec = mailbox.read_task_spec(id)?.with_context(|| format!("job `{id}` not found"))?;
    let (script, inputs) = again(&mailbox.bundle_dir(id)?)?;
    spec.task_id.clear();
    spec.submitted_utc.clear();
    let new = mailbox.submit_task(&spec, &script, &inputs)?;
    if json {
        #[derive(Serialize)]
        struct Resubmitted<'a> {
            task_id: &'a str,
            name: &'a str,
            copy_of: &'a str,
        }
        return print_json(&Resubmitted { task_id: &new, name: &spec.name, copy_of: id });
    }
    if quiet {
        println!("{new}");
    } else {
        println!("submitted {new} ({}), a copy of {id}", spec.name);
        println!("  next:   {}", hint(format_args!("podly cluster wait {new}")));
    }
    Ok(())
}

pub fn cluster_cancel(mailbox: &Mailbox, ids: &[String], json: bool) -> Result<i32> {
    for_each_task(ids, json, |id| {
        let (outcome, detail) = match mailbox.cancel_task(id)? {
            CancelOutcome::CanceledQueued => ("canceled_queued", "canceled while queued"),
            CancelOutcome::SignaledRunning => {
                let phase = mailbox.read_task_status(id).ok().flatten().map(|status| status.phase);
                let late = phase.as_deref() == Some("publishing");
                let detail =
                    if late { "too late, its result is already being saved" } else { "asked its worker to stop it" };
                ("signaled_running", detail)
            }
            CancelOutcome::AlreadyFinished(st) => ("already_finished", st.as_str()),
        };
        Ok((outcome, detail.into()))
    })
}

/// What cleanup deletes, if it still exists.
fn payloads(mailbox: &Mailbox, id: &str, logs: bool) -> Result<Vec<(PathBuf, &'static str)>> {
    let mut dirs = Vec::new();
    let input = mailbox.bundle_dir(id)?.join("input");
    let output = mailbox.output_dir(id)?.map_or_else(|| mailbox.abandoned_output(id), |dir| Ok(Some(dir)))?;
    for (path, name) in [(Some(input), "input"), (output, "output")] {
        let Some(path) = path else { continue };
        match path.symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_dir(), "expected a directory at {name}/");
                dirs.push((path, name));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    if logs {
        // The final logs, and the copies made while the job ran.
        for dir in mailbox.delivery_dir(id)?.into_iter().chain([mailbox.live_dir(id)?]) {
            for name in ["stdout.log", "stderr.log"] {
                let path = dir.join(name);
                if path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                    dirs.push((path, "logs"));
                }
            }
        }
    }
    Ok(dirs)
}

fn size(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in walkdir::WalkDir::new(dir) {
        let meta = entry?.metadata()?;
        total += if meta.is_file() { meta.len() } else { 0 };
    }
    Ok(total)
}

/// Bytes to free in the mailbox if this job finished long enough ago and still
/// has files, there or on its worker.
fn reclaimable(mailbox: &Mailbox, id: &str, age: &Age, logs: bool) -> Result<Option<u64>> {
    let dirs = payloads(mailbox, id, logs)?;
    let Some(r) = mailbox.read_task_result(id)? else { return Ok(None) };
    if dirs.is_empty() && r.local_artifacts_dir.is_none() {
        return Ok(None);
    }
    // A crashed or never started task has no end time. Use the latest one known.
    let end = [&r.finished_utc, &r.started_utc, &r.submitted_utc].into_iter().find(|t| !t.is_empty());
    let elapsed = end.and_then(|t| heartbeat_age_sec(t)).context("no usable end time")?;
    if elapsed < age.1 {
        return Ok(None);
    }
    dirs.iter().map(|(path, _)| size(path)).sum::<Result<_>>().map(Some)
}

pub fn cluster_cleanup_older(
    mailbox: &Mailbox,
    age: &Age,
    logs: bool,
    dry_run: bool,
    yes: bool,
    json: bool,
) -> Result<i32> {
    let finished: Vec<String> =
        mailbox.view(|s| s.tasks().iter().filter(|(_, t)| t.result.is_some()).map(|(id, _)| id.clone()).collect())?;
    let (mut ids, mut bytes, mut failed) = (Vec::new(), 0, false);
    for id in finished {
        match reclaimable(mailbox, &id, age, logs) {
            Ok(Some(n)) => {
                bytes += n;
                ids.push(id);
            }
            Ok(None) => {}
            Err(e) => {
                failed = true;
                error(format_args!("skipping {id:?}: {e:#}"));
            }
        }
    }
    // Finished jobs only. Say so if somebody might expect more.
    let running = mailbox.view(|s| {
        let claims = s.tasks().values().filter(|t| t.result.is_none()).filter_map(|t| t.claim.as_ref());
        claims.filter_map(|c| heartbeat_age_sec(c.nonce.split_once('@')?.1)).filter(|sec| *sec >= age.1).count()
    })?;
    if running > 0 {
        let jobs = if running == 1 { "job" } else { "jobs" };
        notice(format_args!("skipping {running} running or lost {jobs}. Cleanup only applies to finished jobs"));
    }
    let count = ids.len();
    let tasks = if count == 1 { "job" } else { "jobs" };
    let found =
        format!("{count} {tasks} finished at least {} ago, holding {:.1} MB in the mailbox", age.0, bytes as f64 / 1e6);
    if ids.is_empty() {
        let what = if logs { "inputs, outputs or logs" } else { "inputs or outputs" };
        notice(format_args!("no {what} left from jobs that finished at least {} ago", age.0));
        if json {
            print_json(&ids)?;
        }
        return Ok(i32::from(failed));
    }
    notice(&found);
    if !dry_run && !yes {
        ensure!(
            confirm(if logs {
                "Delete their inputs, outputs and logs, here and on the workers? Scripts and results stay"
            } else {
                "Delete their inputs and outputs, here and on the workers? Scripts, logs and results stay"
            }),
            "nothing deleted. Add --yes to delete without asking, or --dry-run to list the jobs"
        );
    }
    Ok(cluster_cleanup(mailbox, &ids, logs, dry_run, json)?.max(failed.into()))
}

pub fn cluster_cleanup(mailbox: &Mailbox, ids: &[String], logs: bool, dry_run: bool, json: bool) -> Result<i32> {
    let online: BTreeSet<String> = mailbox
        .list_nodes()
        .iter()
        .filter(|n| !Owner::is_lost(effective_node_state(n)))
        .map(|n| n.node.clone())
        .collect();
    let away = RefCell::new(BTreeSet::new());
    let code = for_each_task(ids, json, |id| {
        ensure!(mailbox.task(id)?.is_some(), "no such job");
        let result = mailbox.read_task_result(id)?.with_context(|| {
            format!(
                "it has not finished, so nothing was deleted. To stop it, run `podly cluster cancel {}`",
                task_argument(id)
            )
        })?;
        let dirs = payloads(mailbox, id, logs)?;
        let worker = result.local_artifacts_dir.map(|_| result.node);
        if dirs.is_empty() && worker.is_none() {
            return Ok(("nothing_to_remove", "nothing left to remove".into()));
        }
        let shown = |name: &str| if name == "logs" { name.into() } else { format!("{name}/") };
        let mut names: Vec<_> = dirs.iter().map(|(_, name)| shown(name)).collect();
        names.dedup();
        let mut parts = Vec::new();
        if !names.is_empty() {
            parts.push(format!("{} {}", if dry_run { "would remove" } else { "removed" }, names.join(" and ")));
        }
        if let Some(node) = worker {
            parts.push(match (online.contains(&node), dry_run) {
                (_, true) => format!("would ask {node} to delete the files left there"),
                (true, _) => format!("{node} deletes the files left there within a minute"),
                (false, _) => format!("{node} is not reachable and deletes the files left there once it is back"),
            });
            if !online.contains(&node) {
                away.borrow_mut().insert(node);
            }
            if !dry_run {
                mailbox.request_cleanup(id)?;
            }
        }
        let detail = parts.join(". ");
        if dry_run {
            return Ok(("would_remove", detail));
        }
        for (path, name) in dirs {
            let removed = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
            removed.with_context(|| format!("remove {name}"))?;
        }
        Ok(("removed", detail))
    })?;
    let away = away.into_inner();
    if !away.is_empty() {
        notice(format_args!(
            "not reachable: {}. If a machine never comes back or its worker now uses another scratch folder, delete {LEFTOVERS}/ in the old one by hand",
            away.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(code)
}
