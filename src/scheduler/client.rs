//! One committed fact per revision. Only Podly DB decides which one.
use std::{
    collections::BTreeSet,
    io,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use podly_db::{Attempt, Change, Database, Outcome, Snapshot, Version};
use serde::{Deserialize, Serialize};

use super::{Request, State, Verdict, bookmark};

fn key(revision: u64) -> Vec<u8> {
    format!("scheduler/1/{revision}").into_bytes()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fact {
    request: Request,
    devices: BTreeSet<u32>,
}

impl Fact {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let fact: Self = serde_json::from_slice(bytes).context("invalid scheduler record")?;
        // Also reject ambiguous sets, missing optional fields and noncanonical numbers.
        ensure!(serde_json::to_vec(&fact)? == bytes, "noncanonical scheduler record");
        Ok(fact)
    }
}

/// One request, checked against one exact revision and not yet sent.
pub struct Pending(Attempt);

impl Pending {
    pub fn attempt(&self) -> &Attempt {
        &self.0
    }
}

#[must_use]
pub enum Plan {
    /// The visible history already answers this, or it has to wait.
    Observed(Verdict),
    /// Legal at this revision. Send it with [Client::commit].
    Pending(Pending),
}

pub struct Client {
    db: Database,
    state: State,
    polled: Option<Instant>,
    // Revision of the bookmark this client started from, or zero.
    start: u64,
}

impl Client {
    /// Use Database::reopen with the retained ID on every restart.
    pub fn new(db: Database) -> Self {
        Self { db, state: State::default(), polled: None, start: 0 }
    }

    /// Start from this bookmark if it is usable, else from the first record.
    pub(crate) fn resume(db: Database, file: &Path) -> Self {
        match bookmark::load(file, db.id()) {
            Ok(state) => Self { start: state.through, db: db.skip_to(state.through), state, polled: None },
            Err(_) => Self::new(db),
        }
    }

    /// The current state, encoded for [bookmark::save]. It contains only
    /// records already committed and synced.
    pub(crate) fn bookmark(&mut self) -> Result<Vec<u8>> {
        self.snapshot()?;
        bookmark::encode(self.db.id(), &self.state)
    }

    fn advance(&mut self, snapshot: &Snapshot) -> Result<()> {
        let revision = snapshot.version().revision();
        ensure!(
            revision >= self.state.through && snapshot.iter().len() as u64 == revision - self.start,
            "incompatible scheduler map"
        );
        while self.state.through < revision {
            let next = self.state.through + 1;
            let fact = Fact::decode(snapshot.get(&key(next)).context("missing scheduler decision")?)?;
            ensure!(
                self.state.evaluate(&fact.request)? == Verdict::Ready(fact.devices.clone()),
                "illegal scheduler decision at {next}"
            );
            self.state.install(&fact.request, &fact.devices)?;
        }
        Ok(())
    }

    pub fn snapshot(&mut self) -> Result<(Version, &State)> {
        let snapshot = self.db.snapshot();
        self.polled = Some(Instant::now());
        let snapshot = snapshot?;
        self.advance(&snapshot)?;
        Ok((snapshot.version(), &self.state))
    }

    /// The state from at most this long ago, so that many tasks can share
    /// one lookup. Keeps the last known state while the mailbox is away.
    pub(crate) fn recent(&mut self, age: Duration) -> &State {
        if self.polled.is_none_or(|at| at.elapsed() >= age) {
            let _ = self.snapshot();
        }
        &self.state
    }

    /// Check a request against the latest visible history.
    ///
    /// After a lost reply, plan the same request again. If it took effect,
    /// the history says so with [Verdict::Recorded]. If not, this prepares a
    /// new proposal. An older one still on its way cannot take effect as well:
    /// each is valid for one revision only, and a request that is recorded is
    /// never legal again. This needs requests that name one intent forever,
    /// such as a submission with its own token. Equal jobs are not one request.
    ///
    /// ```
    /// use podly::scheduler::{Client, Plan, Request, Submission, TaskId, Verdict};
    /// use podly_db::Database;
    /// # fn main() -> anyhow::Result<()> {
    /// let root = tempfile::tempdir()?;
    /// let path = root.path().join("db");
    /// let request = Request::Submit(Submission {
    ///     id: TaskId { task: "42".into(), submission: "alice-42".into() },
    ///     bundle: "sealed-input-42".into(),
    ///     cpus: 2, ram_gb: 4, disk_gb: 1, gpus: 1,
    ///     pin: None, tags: Default::default(), data: false, nested: false, exclusive: false,
    /// });
    /// let mut client = Client::new(Database::create(&path)?);
    /// let Plan::Pending(p) = client.plan(&request)? else { anyhow::bail!("expected a new submission") };
    /// let _lost_reply = client.commit(&p);
    ///
    /// let mut other = Client::new(Database::open(&path)?);
    /// assert!(matches!(other.plan(&request)?, Plan::Observed(Verdict::Recorded)));
    /// # Ok(())
    /// # }
    /// ```
    pub fn plan(&mut self, request: &Request) -> Result<Plan> {
        let snapshot = self.db.snapshot()?;
        self.advance(&snapshot)?;
        let verdict = self.state.evaluate(request)?;
        let Verdict::Ready(devices) = verdict else { return Ok(Plan::Observed(verdict)) };
        let fact = Fact { request: request.clone(), devices };
        let target = self.state.through.checked_add(1).context("revision exhausted")?;
        Ok(Plan::Pending(Pending(snapshot.prepare([Change::Put(key(target), serde_json::to_vec(&fact)?)])?)))
    }

    /// Send it once. On Unknown or an error it may still take effect later.
    pub fn commit(&mut self, pending: &Pending) -> io::Result<Outcome> {
        self.db.commit(&pending.0)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::scheduler::{Registration, Retirement};

    #[test]
    fn a_stale_view_cannot_grant_what_history_rules_out() -> Result<()> {
        let root = tempdir()?;
        let path = root.path().join("db");
        let mut db = Database::create(&path)?;
        let id = db.id();
        let old = db.snapshot()?;
        let mut writer = Client::new(db);
        let first = Registration {
            name: "oak".into(),
            execution: "a".into(),
            binding: "host-a".into(),
            after: None,
            cpus: 1,
            ram_gb: 1,
            scratch_gb: None,
            devices: BTreeSet::new(),
            tags: BTreeSet::new(),
            data: false,
            nested: false,
        };
        let replacement =
            Registration { execution: "b".into(), binding: "host-b".into(), after: Some("a".into()), ..first.clone() };
        let grant = Request::Register(first.clone());
        let successor = Request::Register(replacement);
        let death = Request::Retire(Retirement { execution: "a".into(), binding: "host-a".into() });
        for r in [&grant, &death, &successor] {
            let Plan::Pending(p) = writer.plan(r)? else { panic!() };
            assert_eq!(writer.commit(&p)?, Outcome::Committed);
        }
        let mut reader = Client::new(Database::reopen(&path, id)?);
        // Inject a genuine earlier Snapshot at the public Podly DB boundary.
        reader.advance(&old)?;
        assert_eq!(reader.state.evaluate(&successor)?, Verdict::Wait);
        assert_eq!(reader.state.evaluate(&death)?, Verdict::Wait);
        let delayed = Request::Register(Registration { execution: "c".into(), binding: "host-c".into(), ..first });
        let Verdict::Ready(devices) = reader.state.evaluate(&delayed)? else { panic!() };
        let bytes = serde_json::to_vec(&Fact { request: delayed.clone(), devices })?;
        let attempt = old.prepare([Change::Put(key(1), bytes)])?;
        assert_eq!(reader.db.commit(&attempt)?, Outcome::Conflict);
        let (_, state) = reader.snapshot()?;
        assert_eq!(state.evaluate(&delayed)?, Verdict::Excluded);
        assert_eq!(state.evaluate(&grant)?, Verdict::Recorded);
        assert_eq!(state.evaluate(&successor)?, Verdict::Recorded);
        Ok(())
    }
}
