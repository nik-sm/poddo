//! The scheduling rules. A decision here never starts a process by itself.
//! See docs/internals.md for evidence and recovery obligations.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

pub(crate) mod bookmark;
mod client;
pub use client::{Client, Pending, Plan};
mod placement;

/// One immutable, locally inspectable launch. IDs are scoped to one database.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub name: String,
    pub execution: String,
    pub binding: String,
    pub after: Option<String>,
    pub cpus: u32,
    pub ram_gb: u64,
    pub scratch_gb: Option<u64>,
    pub devices: BTreeSet<u32>,
    pub tags: BTreeSet<String>,
    pub data: bool,
    pub nested: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskId {
    pub task: String,
    pub submission: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    pub id: TaskId,
    /// Sealed manifest including the full task specification and inputs.
    pub bundle: String,
    pub pin: Option<String>,
    pub tags: BTreeSet<String>,
    pub data: bool,
    pub nested: bool,
    pub exclusive: bool,
    pub cpus: u32,
    pub ram_gb: u64,
    pub disk_gb: u64,
    pub gpus: u32,
}

/// The nonce identifies the single original continuation for this task.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub id: TaskId,
    pub execution: String,
    pub nonce: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Succeeded,
    Failed,
    TimedOut,
    Canceled,
}

/// Frozen runtime observations for this exact claim. No field is inferred
/// from time, a missing process, or a prior authorization. Issue this only
/// once the task cannot start any more and its processes are gone.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub claim: Claim,
    pub status: Status,
    pub started: bool,
    /// Immutable terminal metadata and any selected, sealed files.
    pub selection: String,
    pub delivery_complete: bool,
}

/// Issue only after proving that this execution, its descendants and any
/// work it delegated have ended for good.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retirement {
    pub execution: String,
    pub binding: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Request {
    Register(Registration),
    Submit(Submission),
    Claim(Claim),
    Cancel(TaskId),
    Authorize(Claim),
    Stop(String),
    Publish(Publication),
    Retire(Retirement),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Terminal {
    CanceledQueued,
    Published(Publication),
    Crashed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub submission: Submission,
    pub claim: Option<Claim>,
    pub devices: BTreeSet<u32>,
    pub canceled: bool,
    pub authorized: bool,
    pub result: Option<Terminal>,
    // Derived during replay. Never stored in a fact or used for admission.
    pub(crate) submitted_revision: u64,
    pub(crate) finished_revision: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Worker {
    pub registration: Registration,
    pub stopped: bool,
    pub retired: bool,
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    through: u64,
    workers: BTreeMap<String, Worker>,
    last: BTreeMap<String, String>,
    tasks: BTreeMap<String, Task>,
    // Tasks each execution still holds. Derived, so that placing a job
    // looks only at running work and not at every task ever submitted.
    held: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[must_use]
pub enum Verdict {
    /// Legal on this snapshot. Devices are fixed by a winning Claim only.
    Ready(BTreeSet<u32>),
    /// The identical decision is in permanent history. Never a launch right.
    Recorded,
    /// A permanent fact precludes this request.
    Excluded,
    /// Missing history or temporary ineligibility. No binding decision.
    Wait,
}

use Verdict::*;

fn historical(same: bool) -> Verdict {
    if same { Recorded } else { Excluded }
}

fn ready() -> Verdict {
    Ready(BTreeSet::new())
}

fn valid(s: &str) -> bool {
    // Leave ample room for all subsequent decisions including Publish.
    s.len() <= 4096 && !s.trim().is_empty() && !s.contains('\0')
}

impl TaskId {
    fn valid(&self) -> bool {
        valid(&self.task) && valid(&self.submission)
    }
}

impl State {
    /// The last revision included.
    pub fn through(&self) -> u64 {
        self.through
    }

    pub fn workers(&self) -> &BTreeMap<String, Worker> {
        &self.workers
    }

    pub fn tasks(&self) -> &BTreeMap<String, Task> {
        &self.tasks
    }

    /// Includes retired grants, so callers can name the exact predecessor.
    pub fn last(&self, name: &str) -> Option<&Worker> {
        self.workers.get(self.last.get(name)?)
    }

    /// Tasks this execution has claimed and not finished, in ID order.
    pub(crate) fn held(&self, execution: &str) -> impl Iterator<Item = &Task> {
        self.held.get(execution).into_iter().flatten().filter_map(|id| self.tasks.get(id))
    }

    fn binding_used(&self, binding: &str) -> bool {
        self.workers.values().any(|w| w.registration.binding == binding)
    }

    fn register(&self, r: &Registration) -> Result<Verdict> {
        ensure!(
            valid(&r.name)
                && valid(&r.execution)
                && valid(&r.binding)
                && r.after.as_deref().is_none_or(valid)
                && r.after.as_ref() != Some(&r.execution)
                && r.devices.len() <= 65536
                && r.tags.len() <= 256
                && r.tags.iter().all(|s| valid(s))
                && r.cpus > 0
                && r.ram_gb > 0,
            "invalid registration"
        );
        if let Some(w) = self.workers.get(&r.execution) {
            return Ok(historical(w.registration == *r));
        }
        // A retained launch binding denotes one execution forever.
        if self.binding_used(&r.binding) {
            return Ok(Excluded);
        }
        if let Some(prev) = &r.after {
            let Some(w) = self.workers.get(prev) else { return Ok(Wait) };
            if w.registration.name != r.name {
                return Ok(Excluded);
            }
            if !w.retired {
                return Ok(Wait);
            }
        }
        Ok(if self.last.get(&r.name) == r.after.as_ref() { ready() } else { Excluded })
    }

    // For an existing claim, even a stopped or retired worker can have a
    // historical answer. Without that claim, closing admission is definitive.
    fn for_claim(&self, c: &Claim, decide: impl FnOnce(&Task, &Worker) -> Verdict) -> Result<Verdict> {
        ensure!(c.id.valid() && valid(&c.nonce) && valid(&c.execution), "invalid claim");
        let worker = self.workers.get(&c.execution);
        let task = self.tasks.get(&c.id.task);
        if let Some(t) = task {
            if t.submission.id != c.id || t.claim.as_ref().is_some_and(|old| old != c) {
                return Ok(Excluded);
            }
            if t.claim.is_some() {
                return Ok(decide(t, worker.context("claim without worker")?));
            }
            if t.result.is_some() {
                return Ok(Excluded);
            }
        }
        let Some(w) = worker else { return Ok(Wait) };
        if w.retired || w.stopped {
            return Ok(Excluded);
        }
        let Some(t) = task else { return Ok(Wait) };
        if !w.registration.matches(&t.submission) {
            return Ok(Excluded);
        }
        Ok(decide(t, w))
    }

    /// Check one frozen view, including all outstanding reservations.
    pub fn evaluate(&self, request: &Request) -> Result<Verdict> {
        Ok(match request {
            Request::Register(r) => self.register(r)?,
            Request::Submit(s) => {
                ensure!(
                    s.id.valid()
                        && valid(&s.bundle)
                        && s.pin.as_deref().is_none_or(valid)
                        && s.gpus <= 65536
                        && s.tags.len() <= 256
                        && s.tags.iter().all(|s| valid(s))
                        && s.cpus > 0
                        && s.ram_gb > 0,
                    "invalid submission"
                );
                self.tasks.get(&s.id.task).map_or_else(ready, |t| historical(t.submission == *s))
            }
            Request::Claim(c) => self.for_claim(c, |t, w| {
                if t.claim.is_some() {
                    Recorded
                } else {
                    self.allocate(&w.registration, &t.submission).map_or(Wait, Ready)
                }
            })?,
            Request::Cancel(id) => {
                ensure!(id.valid(), "invalid task identity");
                match self.tasks.get(&id.task) {
                    None => Wait,
                    Some(t) if t.submission.id != *id => Excluded,
                    Some(t) if t.canceled => Recorded,
                    Some(t) if t.result.is_some() => Excluded,
                    Some(_) => ready(),
                }
            }
            Request::Authorize(c) => self.for_claim(c, |t, w| {
                if t.claim.is_none() {
                    Wait
                } else if t.authorized {
                    Recorded
                } else if t.canceled || t.result.is_some() || w.stopped || w.retired {
                    Excluded
                } else {
                    ready()
                }
            })?,
            Request::Stop(e) => {
                ensure!(valid(e), "invalid execution");
                match self.workers.get(e) {
                    None => Wait,
                    Some(w) if w.stopped => Recorded,
                    Some(w) if w.retired => Excluded,
                    Some(_) => ready(),
                }
            }
            Request::Publish(p) => {
                ensure!(
                    valid(&p.selection) && (p.status != Status::Succeeded || (p.started && p.delivery_complete)),
                    "insufficient publication evidence"
                );
                self.for_claim(&p.claim, |t, w| {
                    if t.claim.is_none() {
                        return Wait;
                    }
                    if let Some(result) = &t.result {
                        return historical(matches!(result, Terminal::Published(old) if old == p));
                    }
                    if w.retired {
                        Excluded
                    } else if p.started && !t.authorized {
                        if t.canceled || w.stopped { Excluded } else { Wait }
                    } else {
                        ready()
                    }
                })?
            }
            Request::Retire(r) => {
                ensure!(valid(&r.execution) && valid(&r.binding), "invalid retirement identity");
                match self.workers.get(&r.execution) {
                    None if self.binding_used(&r.binding) => Excluded,
                    None => Wait,
                    Some(w) if w.registration.binding != r.binding => Excluded,
                    Some(w) if w.retired => Recorded,
                    Some(_) => ready(),
                }
            }
        })
    }

    /// Execute a logical step in memory. Only Ready changes the state.
    pub fn apply(&mut self, request: &Request) -> Result<Verdict> {
        let verdict = self.evaluate(request)?;
        if let Ready(devices) = &verdict {
            self.install(request, devices)?;
        }
        Ok(verdict)
    }

    fn task_mut(&mut self, id: &TaskId) -> Result<&mut Task> {
        self.tasks.get_mut(&id.task).ok_or_else(|| anyhow::anyhow!("missing task"))
    }

    fn install(&mut self, request: &Request, devices: &BTreeSet<u32>) -> Result<()> {
        let next = self.through.checked_add(1).context("revision exhausted")?;
        match request {
            Request::Register(r) => {
                self.last.insert(r.name.clone(), r.execution.clone());
                self.workers
                    .insert(r.execution.clone(), Worker { registration: r.clone(), stopped: false, retired: false });
            }
            Request::Submit(s) => {
                self.tasks.insert(
                    s.id.task.clone(),
                    Task {
                        submission: s.clone(),
                        claim: None,
                        devices: BTreeSet::new(),
                        canceled: false,
                        authorized: false,
                        result: None,
                        submitted_revision: next,
                        finished_revision: 0,
                    },
                );
            }
            Request::Claim(c) => {
                let t = self.task_mut(&c.id)?;
                t.claim = Some(c.clone());
                t.devices.clone_from(devices);
                self.held.entry(c.execution.clone()).or_default().insert(c.id.task.clone());
            }
            Request::Cancel(id) => {
                let t = self.task_mut(id)?;
                t.canceled = true;
                if t.claim.is_none() {
                    t.finish(next, Terminal::CanceledQueued);
                }
            }
            Request::Authorize(c) => self.task_mut(&c.id)?.authorized = true,
            Request::Stop(e) => self.workers.get_mut(e).context("missing worker")?.stopped = true,
            Request::Publish(p) => {
                self.task_mut(&p.claim.id)?.finish(next, Terminal::Published(p.clone()));
                if let Some(held) = self.held.get_mut(&p.claim.execution) {
                    held.remove(&p.claim.id.task);
                }
            }
            Request::Retire(r) => {
                self.workers.get_mut(&r.execution).context("missing worker")?.retired = true;
                for id in self.held.remove(&r.execution).unwrap_or_default() {
                    self.tasks.get_mut(&id).context("missing task")?.finish(next, Terminal::Crashed);
                }
            }
        }
        self.through = next;
        Ok(())
    }
}

impl Task {
    fn finish(&mut self, revision: u64, result: Terminal) {
        self.finished_revision = revision;
        self.result = Some(result);
    }

    pub(crate) fn is_queued(&self) -> bool {
        self.claim.is_none() && self.result.is_none()
    }
}
