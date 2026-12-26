//! The database is the only index. Keep one monotone reader per mailbox,
//! including across a worker's polling and task threads.
use std::{sync::Arc, thread};

use anyhow::ensure;
use parking_lot::Mutex;
use podly_db::{Database, Outcome};

use super::*;
use crate::{
    output::notice,
    scheduler::{Client, Plan, Request, State, Task, Verdict, Worker, bookmark},
};

const DB: &str = "schedule-v1";
const DIRS: [&str; 4] = ["bundles", "live", "delivery", "bookmark"];
// Reading this many records takes well under a second on ordinary NFS.
const BOOKMARK_EVERY: u64 = 1000;

#[derive(Clone)]
pub struct Mailbox {
    root: PathBuf,
    connection: Arc<Mutex<Option<(String, Client)>>>,
}

fn create_directory(path: &Path) -> Result<()> {
    if let Err(e) = fs::create_dir(path)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    directory(path)
}

pub(super) fn directory(path: &Path) -> Result<()> {
    ensure!(path.symlink_metadata()?.is_dir(), "expected a plain directory at {}", path.display());
    Ok(())
}

// Never initialize inside a database, including through a symlink to
// its root or a chain of as yet missing ancestors.
pub(crate) fn check_destination(path: &Path) -> std::io::Result<()> {
    for dir in std::path::absolute(path)?.ancestors() {
        if dir.try_exists()? {
            return podly_db::check_external_path(dir.join("directory"));
        }
        // mkdir -p would first create the missing component, then follow
        // ".." and potentially enter a different, protected directory.
        if dir.ends_with("..") {
            return Err(std::io::Error::other("parent traversal through a missing directory"));
        }
    }
    Ok(())
}

// Reject accidental reuse even after a worker stopped, before a doctor probe
// or mkdir can modify the old deployment.
pub(crate) fn check_scratch(path: &Path) -> std::io::Result<()> {
    check_destination(path)?;
    for dir in std::path::absolute(path)?.ancestors() {
        if dir.try_exists()? {
            for parent in dir.canonicalize()?.ancestors() {
                if parent.join(DB).try_exists()? {
                    return Err(std::io::Error::other("overlapping worker paths: scratch inside a mailbox"));
                }
            }
            break;
        }
    }
    Ok(())
}

fn open_existing(path: &Path) -> Result<Database> {
    // mkdir can be visible before identity publication. Do not reinitialize.
    for _ in 0..20 {
        if let Ok(db) = Database::open(path) {
            return Ok(db);
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(Database::open(path)?)
}

impl Mailbox {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into(), connection: Default::default() }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn open(&self, create: bool) -> Result<Option<Database>> {
        let path = self.root.join(DB);
        if path.try_exists()? {
            return open_existing(&path).map(Some);
        }
        if create {
            check_destination(&self.root)?;
            fs::create_dir_all(&self.root)?;
        } else if !self.root.try_exists()? {
            return Ok(None);
        }
        let mut entries = fs::read_dir(&self.root)?.peekable();
        if entries.peek().is_some() {
            // A concurrent creator may have reserved the path since our first lookup.
            if path.try_exists()? {
                return open_existing(&path).map(Some);
            }
            if !create
                && entries.all(|entry| {
                    entry.is_ok_and(|entry| {
                        let name = entry.file_name();
                        name == DB
                            || name.as_encoded_bytes().starts_with(b".podly-doctor-")
                            || DIRS.iter().any(|dir| name == *dir)
                    })
                })
            {
                return Err(io::Error::new(io::ErrorKind::NotFound, "schedule-v1 not visible in this mailbox").into());
            }
            bail!("{} is not a mailbox and is not empty. Use a new, dedicated directory", self.root.display());
        }
        if !create {
            return Ok(None);
        }
        match Database::create(&path) {
            Ok(db) => Ok(Some(db)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => open_existing(&path).map(Some),
            Err(e) => Err(e.into()),
        }
    }

    fn connect<T>(&self, create: bool, f: impl FnOnce(Option<&mut (String, Client)>) -> Result<T>) -> Result<T> {
        let mut slot = self.connection.lock();
        if slot.is_none()
            && let Some(db) = self.open(create)?
        {
            let id = format!("{:032x}", u128::from_be_bytes(db.id()));
            *slot = Some((id, Client::resume(db, &self.bookmark())));
        }
        f(slot.as_mut())
    }

    fn bookmark(&self) -> PathBuf {
        self.root.join("bookmark/current")
    }

    // Only one client can commit each revision, so whoever commits every
    // thousandth one writes the bookmark. If it dies first, readers start
    // from the previous one until the next is due.
    fn save_bookmark(&self) {
        let encoded = self.connect(false, |slot| slot.context("missing database")?.1.bookmark());
        if let Err(e) = encoded.and_then(|bytes| bookmark::save(&self.bookmark(), &bytes)) {
            notice(format_args!("cannot save the mailbox bookmark, so commands may start slower: {e:#}"));
        }
    }

    pub fn ensure_layout(&self) -> Result<()> {
        self.connect(true, |slot| {
            slot.context("missing database")?.1.snapshot()?;
            Ok(())
        })?;
        for name in DIRS {
            let path = self.root.join(name);
            create_directory(&path)?;
        }
        Ok(())
    }

    pub(crate) fn database_id(&self) -> Result<String> {
        let missing = || format!("no mailbox at {}. Check that it is mounted", self.root.display());
        self.connect(false, |slot| Ok(slot.with_context(missing)?.0.clone()))
    }

    /// The folder is empty, so a worker would create a mailbox there.
    pub(crate) fn is_new(&self) -> Result<bool> {
        self.connect(false, |slot| Ok(slot.is_none()))
    }

    pub(crate) fn view<T>(&self, f: impl FnOnce(&State) -> T) -> Result<T> {
        self.connect(false, |slot| match slot {
            None => Ok(f(&State::default())),
            Some((_, client)) => Ok(f(client.snapshot()?.1)),
        })
    }
    /// Like [Self::view], but at most `age` old and shared by all callers.
    pub(crate) fn view_recent<T>(&self, age: Duration, f: impl FnOnce(&State) -> T) -> Result<T> {
        self.connect(false, |slot| match slot {
            None => Ok(f(&State::default())),
            Some((_, client)) => Ok(f(client.recent(age))),
        })
    }
    /// Somebody declared this worker dead, for example with `podly worker stop
    /// --gone`. While the mailbox is away, the last view counts.
    pub(crate) fn given_up(&self, execution: &str, age: Duration) -> bool {
        self.view_recent(age, |s| s.workers().get(execution).is_some_and(|w| w.retired)).unwrap_or(false)
    }
    pub(crate) fn last_worker(&self, name: &str) -> Result<Option<Worker>> {
        self.view(|s| s.last(name).cloned())
    }
    pub(crate) fn open_claims(&self, execution: &str) -> Result<Vec<String>> {
        self.view(|s| s.held(execution).map(|t| t.submission.id.task.clone()).collect())
    }
    pub(crate) fn task(&self, id: &str) -> Result<Option<Task>> {
        validate_id(id)?;
        self.view(|s| s.tasks().get(id).cloned())
    }
    pub fn list_task_ids(&self) -> Result<Vec<String>> {
        self.view(|s| s.tasks().keys().cloned().collect())
    }
    /// Queued tasks in the order they were submitted, whatever their IDs.
    pub fn list_queued_ids(&self) -> Result<Vec<String>> {
        let queued = |s: &State| {
            let mut tasks: Vec<_> = s.tasks().values().filter(|t| t.is_queued()).collect();
            tasks.sort_by_key(|t| t.submitted_revision);
            tasks.into_iter().map(|t| t.submission.id.task.clone()).collect()
        };
        self.view(queued)
    }
    pub fn is_queued(&self, id: &str) -> Result<bool> {
        Ok(self.task(id)?.is_some_and(|t| t.is_queued()))
    }

    pub(crate) fn decide(&self, request: &Request) -> Result<Verdict> {
        self.decide_checked(request, &mut false, || true)
    }

    /// Record a request, or find out that it is recorded already. After an
    /// error it may still take effect, so ask again with the same `sent`.
    /// Once something was sent, `eligible` can no longer withdraw it.
    pub(crate) fn decide_checked(
        &self,
        request: &Request,
        sent: &mut bool,
        mut eligible: impl FnMut() -> bool,
    ) -> Result<Verdict> {
        let start = Instant::now();
        loop {
            let available = eligible();
            let mut due = false;
            let result = self.connect(false, |slot| {
                let (_, client) = slot.context("missing database")?;
                let pending = match client.plan(request)? {
                    Plan::Observed(verdict) => return Ok(Some(verdict)),
                    Plan::Pending(_) if !available && !*sent => return Ok(Some(Verdict::Wait)),
                    Plan::Pending(pending) => pending,
                };
                let base = pending.attempt().base().revision();
                *sent = true;
                match client.commit(&pending)? {
                    Outcome::Committed => {
                        due = (base + 1).is_multiple_of(BOOKMARK_EVERY);
                        Ok(Some(Verdict::Recorded))
                    }
                    Outcome::Conflict => Ok(None),
                    Outcome::Unknown => bail!("decision unknown at base {base}"),
                }
            })?;
            if let Some(v) = result {
                if due {
                    self.save_bookmark();
                }
                return Ok(v);
            }
            ensure!(start.elapsed() < Duration::from_secs(10), "scheduler contention, retry the request");
            thread::sleep(Duration::from_micros(fastrand::u64(100..2000)));
        }
    }
}

#[cfg(test)]
#[test]
fn tasks_share_one_recent_lookup() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (worker, person) = (Mailbox::new(tmp.path()), Mailbox::new(tmp.path()));
    let spec = |id: &str| TaskSpec { task_id: id.into(), ..Default::default() };
    person.submit_task(&spec("a"), b"true", &[])?;
    person.submit_task(&spec("b"), b"true", &[])?;
    let canceled =
        |id: &str, age| worker.view_recent(age, |s| s.tasks().get(id).is_some_and(|t| t.canceled)).unwrap_or_default();
    let hour = Duration::from_secs(3600);
    assert!(!canceled("a", hour));
    person.cancel_task("a")?;
    person.cancel_task("b")?;
    assert!(!canceled("a", hour));
    // One lookup for either task, or for anything else, serves both.
    assert!(canceled("b", Duration::ZERO));
    assert!(canceled("a", hour));
    // A job newer than the shared view is looked up again, not missing.
    person.submit_task(&spec("c"), b"true", &[])?;
    assert_eq!(worker.live_dir("c")?, person.live_dir("c")?);
    fs::rename(tmp.path().join(DB), tmp.path().join("away"))?;
    assert!(canceled("a", Duration::ZERO));
    Ok(())
}

#[cfg(test)]
#[test]
fn a_bookmark_replaces_reading_old_records_but_never_changes_the_state() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mb = Mailbox::new(tmp.path());
    mb.ensure_layout()?;
    let spec = TaskSpec { task_id: "job".into(), ..Default::default() };
    mb.submit_task(&spec, b"true", &[])?;
    let decide = |mb: &Mailbox| -> Result<()> {
        let spec = TaskSpec { task_id: generate_instance_id()?, ..Default::default() };
        ensure!(mb.decide(&Request::Submit(spec.submission("x".into())))? == Verdict::Recorded, "not recorded");
        Ok(())
    };
    while mb.view(State::through)? < BOOKMARK_EVERY - 1 {
        decide(&mb)?;
    }
    let file = mb.bookmark();
    assert!(!file.exists());
    let old = file.with_file_name(".tmpold");
    let recent = file.with_file_name(".tmprecent");
    fs::write(&recent, "")?;
    fs::File::create(&old)?.set_modified(std::time::SystemTime::now() - Duration::from_secs(7200))?;
    decide(&mb)?;
    assert!(recent.exists() && !old.exists());
    let saved = fs::read(&file)?;
    mb.cancel_task("job")?;

    let db = || Database::open(tmp.path().join(DB));
    let state = |mut c: Client| c.bookmark();
    let full = state(Client::new(db()?))?;
    assert_eq!(state(Client::resume(db()?, &file))?, full);

    // Hide the first record to tell which start a client used.
    let (first, hidden) = (tmp.path().join(DB).join("1"), tmp.path().join("first"));
    let replays = |bytes: &[u8]| -> Result<bool> {
        fs::write(&file, bytes)?;
        fs::rename(&first, &hidden)?;
        let same = state(Client::resume(db()?, &file))? == full;
        fs::rename(&hidden, &first)?;
        assert_eq!(state(Client::resume(db()?, &file))?, full);
        Ok(!same)
    };
    assert!(!replays(&saved)?);
    // Read everything if the file is cut off, damaged, or from elsewhere.
    let mut flipped = saved.clone();
    if let Some(byte) = flipped.get_mut(saved.len() / 2) {
        *byte ^= 1;
    }
    let other = tempfile::tempdir()?;
    let foreign = Client::new(Database::create(other.path().join(DB))?).bookmark()?;
    bookmark::save(&file, &foreign)?;
    let foreign = fs::read(&file)?;
    for bad in [&b""[..], saved.get(..saved.len() / 2).context("short")?, &flipped, &foreign] {
        assert!(replays(bad)?);
    }

    // A client that began at the bookmark commits after the real end, and
    // cannot repeat an old decision.
    fs::write(&file, &saved)?;
    let late = Mailbox::new(tmp.path());
    assert!(late.submit_task(&spec, b"true", &[]).is_err());
    decide(&late)?;
    assert_eq!(late.view(State::through)?, BOOKMARK_EVERY + 2);
    assert_eq!(mb.view(State::through)?, BOOKMARK_EVERY + 2);
    Ok(())
}
