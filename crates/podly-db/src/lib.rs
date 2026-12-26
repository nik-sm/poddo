#![doc = include_str!("../README.md")]

use std::{collections::BTreeMap, io, sync::Arc};

mod record;
mod storage;
#[cfg(test)]
mod tests;

/// A fresh, permanent identifier for a database.
pub type DatabaseId = [u8; 16];

/// Identifies an immutable state, even when another state has equal values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Version {
    database: DatabaseId,
    revision: u64,
}

impl Version {
    /// The identity needed to reopen this database.
    pub fn database(self) -> DatabaseId {
        self.database
    }

    /// Number of commits in this version. Only compare within one database.
    pub fn revision(self) -> u64 {
        self.revision
    }

    fn next(self) -> io::Result<u64> {
        self.revision.checked_add(1).ok_or_else(|| invalid("version exhausted"))
    }
}

/// One operation per distinct key. Deleting an absent key is legal.
pub enum Change {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
}

/// A frozen, potentially stale view. Lookups and iteration use the same version.
#[derive(Clone)]
pub struct Snapshot {
    version: Version,
    data: Arc<BTreeMap<Vec<u8>, Vec<u8>>>,
}

impl Snapshot {
    pub fn version(&self) -> Version {
        self.version
    }

    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.data.get(key).map(Vec::as_slice)
    }

    /// Iterate in ascending byte order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&[u8], &[u8])> {
        self.data.iter().map(|(k, v)| (k.as_slice(), v.as_slice()))
    }

    /// Bind a nonempty batch to this snapshot without publishing anything.
    pub fn prepare(&self, changes: impl IntoIterator<Item = Change>) -> io::Result<Attempt> {
        record::prepare(self.version, changes)
    }
}

/// One batch bound to a database, base revision and unique attempt ID.
/// Keep this value for retries. Use [Self::save] before committing if
/// another process may need to recover the result.
#[derive(Clone)]
pub struct Attempt {
    id: [u8; 16],
    base: Version,
    bytes: Vec<u8>,
}

impl Attempt {
    /// Random identifier assigned at preparation and preserved by exact retries.
    /// Useful for naming a saved copy. Resolution requires the complete attempt.
    pub fn id(&self) -> [u8; 16] {
        self.id
    }

    /// The exact snapshot version against which this attempt competes.
    pub fn base(&self) -> Version {
        self.base
    }

    /// Decode the proposed batch in key order, without querying the database.
    /// Applications can check a restored attempt against their original intent.
    /// This proves neither the origin of the bytes nor a commit decision.
    pub fn changes(&self) -> io::Result<Vec<Change>> {
        Ok(record::decode(&self.bytes)?.changes)
    }

    /// Write the serialized attempt to a new file in a trusted private
    /// directory outside any database. Refuses to overwrite existing files.
    /// Requires atomic exclusive hard links in that directory. Publishes
    /// the name only after sync, checked close and read-back. Names starting
    /// with .private- are reserved for staging. An error can leave debris
    /// or a complete copy. Do not submit from a failed save or reuse its name.
    ///
    /// This is for process recovery. The file contains plaintext and must
    /// remain unchanged and accessible to the recovering process.
    pub fn save(&self, path: impl AsRef<std::path::Path>) -> io::Result<()> {
        storage::save_attempt(
            path.as_ref(),
            &self.bytes,
            #[cfg(test)]
            None,
        )
    }

    /// Restore an attempt from a trusted recovery file, validating its
    /// contents without submitting it or checking its outcome.
    /// Use the agreed final name. Private staging names are rejected.
    pub fn load(path: impl AsRef<std::path::Path>) -> io::Result<Self> {
        let bytes = storage::load_attempt(path.as_ref())?;
        let row = record::decode(&bytes)?;
        Ok(Self { id: row.id, base: row.base, bytes })
    }

    /// Borrow the complete serialized attempt for an application-managed store.
    /// Keep these bytes private and outside the database directory.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Restore trusted bytes. Checks framing and integrity, not authenticity.
    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let row = record::decode(bytes)?;
        Ok(Self { id: row.id, base: row.base, bytes: bytes.to_vec() })
    }
}

/// A definitive answer remains true even if later reads return Unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub enum Outcome {
    /// This exact batch won at the version following its base.
    Committed,
    /// A different proposal permanently won that position.
    Conflict,
    /// No decision was established by this call.
    Unknown,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn fresh() -> io::Result<[u8; 16]> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("random identity unavailable"))?;
    Ok(bytes)
}

const IDENTITY: &str = "identity";

/// Metadata for one validated commit. Counts include no-op changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Commit {
    pub version: Version,
    pub puts: usize,
    pub deletes: usize,
}

/// Reject reserved database names and placement directly inside a visible
/// database, even via a parent alias. For applications accepting paths for
/// new databases or recovery files. Requires a trusted, stable parent outside
/// all databases: a missing marker alone cannot establish that fact.
pub fn check_external_path(path: impl AsRef<std::path::Path>) -> io::Result<()> {
    let path = std::path::absolute(path)?;
    let leaf = path.file_name().ok_or_else(|| invalid("expected a file name"))?.as_encoded_bytes();
    if leaf.iter().all(u8::is_ascii_digit)
        || leaf.eq_ignore_ascii_case(IDENTITY.as_bytes())
        || leaf.to_ascii_lowercase().starts_with(b".private-")
    {
        return Err(invalid("reserved database name"));
    }
    match path.with_file_name(IDENTITY).symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err(invalid("parent contains a database identity")),
    }
}

/// An open database with a process-local, incrementally validated prefix.
pub struct Database {
    directory: storage::Directory,
    latest: Snapshot,
    // Cached revisions known to survive a power cut.
    synced: u64,
}

impl Database {
    /// Reserve a new directory. An interrupted creation may leave it
    /// unusable. Never retry initialization inside an existing directory.
    pub fn create(path: impl AsRef<std::path::Path>) -> io::Result<Self> {
        let directory = storage::Directory::open(path.as_ref(), true)?;
        let id = fresh()?;
        let installed = directory.install(IDENTITY, &record::marker(id), |bytes| record::identity(bytes).map(drop))?;
        if installed != Outcome::Committed {
            return Err(io::Error::other("database initialization unconfirmed"));
        }
        Self::bind(directory, Some(id))
    }

    /// Bind to the current identity. Records are validated lazily on read.
    pub fn open(path: impl AsRef<std::path::Path>) -> io::Result<Self> {
        Self::bind(storage::Directory::open(path.as_ref(), false)?, None)
    }

    /// Require a previously saved identity.
    pub fn reopen(path: impl AsRef<std::path::Path>, expected: DatabaseId) -> io::Result<Self> {
        Self::bind(storage::Directory::open(path.as_ref(), false)?, Some(expected))
    }

    fn identity(directory: &storage::Directory) -> io::Result<DatabaseId> {
        let bytes = directory
            .read(IDENTITY)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing database identity"))?;
        record::identity(&bytes)
    }

    fn bind(directory: storage::Directory, expected: Option<DatabaseId>) -> io::Result<Self> {
        let database = Self::identity(&directory)?;
        #[cfg(test)]
        tests::pause("bound");
        if expected.is_some_and(|id| id != database) {
            return Err(invalid("database identity mismatch"));
        }
        let latest = Snapshot { version: Version { database, revision: 0 }, data: Arc::default() };
        Ok(Self { directory, latest, synced: 0 })
    }

    /// Continue after `revision` without reading the records up to it. For
    /// an application that saved its own state from a snapshot at exactly
    /// that revision of this database. Later snapshots contain only newer
    /// changes. A revision that was never returned by a snapshot breaks
    /// every guarantee, because it can leave a gap in the history.
    #[must_use]
    pub fn skip_to(mut self, revision: u64) -> Self {
        self.latest = Snapshot { version: Version { revision, ..self.latest.version }, data: Arc::default() };
        self.synced = revision;
        self
    }

    /// The permanent database identity to retain across process restarts.
    pub fn id(&self) -> DatabaseId {
        self.latest.version.database
    }

    fn check(&self, database: DatabaseId) -> io::Result<()> {
        self.directory.check_root()?;
        if self.id() != database || Self::identity(&self.directory)? != database {
            return Err(invalid("database identity mismatch"));
        }
        Ok(())
    }

    /// Advance until the first missing position. A never-ending stream
    /// of visible commits can keep this call busy indefinitely.
    pub fn snapshot(&mut self) -> io::Result<Snapshot> {
        self.check(self.id())?;
        self.advance(u64::MAX)?;
        Ok(self.latest.clone())
    }

    /// Read through the position contested by this attempt. After a
    /// conflict, use this to include the winner before rechecking a guard.
    /// Stops at that position, or returns the existing snapshot if ahead.
    /// A missing position gives `None`, even after a definitive receipt.
    /// This never submits the attempt or determines which proposal won.
    pub fn snapshot_through(&mut self, attempt: &Attempt) -> io::Result<Option<Snapshot>> {
        self.check(attempt.base.database)?;
        let target = attempt.base.next()?;
        self.advance(target)?;
        Ok((self.latest.version.revision >= target).then(|| self.latest.clone()))
    }

    /// Validate consecutive commits from the beginning, without building a
    /// map or changing the snapshot cache. Return the last version validated.
    /// The first missing position ends the scan even if later commits exist.
    /// A visitor may have seen earlier commits when an error is returned.
    pub fn inspect(&self, mut visit: impl FnMut(Commit)) -> io::Result<Version> {
        self.check(self.id())?;
        let mut version = Version { database: self.id(), revision: 0 };
        while version.revision < u64::MAX {
            let Some(row) = self.read_next(version)? else { break };
            version.revision = version.next()?;
            let puts = row.changes.iter().filter(|c| matches!(c, Change::Put(..))).count();
            visit(Commit { version, puts, deletes: row.changes.len() - puts });
        }
        Ok(version)
    }

    fn read_next(&self, base: Version) -> io::Result<Option<record::Decoded>> {
        self.directory.read(&base.next()?.to_string())?.map(|bytes| checked(&bytes, base)).transpose()
    }

    fn advance(&mut self, through: u64) -> io::Result<()> {
        while self.latest.version.revision < through {
            let Some(row) = self.read_next(self.latest.version)? else { break };
            let data = Arc::make_mut(&mut self.latest.data);
            for change in row.changes {
                match change {
                    Change::Put(k, v) => {
                        data.insert(k, v);
                    }
                    Change::Delete(k) => {
                        data.remove(&k);
                    }
                }
            }
            self.latest.version.revision = self.latest.version.next()?;
        }
        // Callers act on what they read. A power cut must not undo it.
        if self.synced < self.latest.version.revision {
            self.directory.sync()?;
            self.synced = self.latest.version.revision;
        }
        Ok(())
    }

    /// Submit exactly once at the original base. On Unknown or error
    /// the attempt may still win. Resolve or retry this same handle.
    pub fn commit(&mut self, attempt: &Attempt) -> io::Result<Outcome> {
        let base = attempt.base;
        self.check(base.database)?;
        // A decoded handle alone does not prove that the base exists.
        self.advance(base.revision)?;
        if self.latest.version.revision < base.revision {
            return Ok(Outcome::Unknown);
        }
        self.directory.install(&base.next()?.to_string(), &attempt.bytes, |bytes| checked(bytes, base).map(drop))
    }

    /// Inspect only the fixed target. A stale negative cannot exclude
    /// the proposal. This call never submits it or advances the local
    /// snapshot. Use [Self::snapshot_through] to include the winning row.
    pub fn resolve(&self, attempt: &Attempt) -> io::Result<Outcome> {
        let base = attempt.base;
        self.check(base.database)?;
        let Some(winner) = self.directory.read(&base.next()?.to_string())? else { return Ok(Outcome::Unknown) };
        checked(&winner, base)?;
        self.directory.sync()?;
        Ok(if winner == attempt.bytes { Outcome::Committed } else { Outcome::Conflict })
    }
}

fn checked(bytes: &[u8], base: Version) -> io::Result<record::Decoded> {
    let row = record::decode(bytes)?;
    if row.base != base {
        return Err(invalid("record belongs to a different database or position"));
    }
    Ok(row)
}
