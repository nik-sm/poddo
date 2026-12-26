//! The directory is pinned. Even a path change between validation and link
//! cannot direct an old proposal into a different database.

use std::{
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, IntoRawFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

use rustix::fs::{self, AtFlags, Mode, OFlags};

#[cfg(test)]
use super::tests::Fault;
use super::{Outcome, fresh, invalid, record};

pub struct Directory {
    root: File,
    path: PathBuf,
    #[cfg(test)]
    pub hidden: Option<String>,
    #[cfg(test)]
    pub fault: Option<Fault>,
}

const READ: OFlags = OFlags::RDONLY.union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

fn open_root(path: &Path) -> io::Result<File> {
    Ok(fs::open(path, READ | OFlags::DIRECTORY, Mode::empty())?.into())
}

fn private_name() -> io::Result<String> {
    Ok(format!(".private-{:032x}", u128::from_be_bytes(fresh()?)))
}

fn recovery_name(path: &Path) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| invalid("expected a recovery file name"))?;
    if name.as_encoded_bytes().to_ascii_lowercase().starts_with(b".private-") {
        return Err(invalid("reserved private file name"));
    }
    Ok(())
}

pub fn load_attempt(path: &Path) -> io::Result<Vec<u8>> {
    recovery_name(path)?;
    read_at(fs::CWD, path)?.ok_or_else(|| io::ErrorKind::NotFound.into())
}

pub fn save_attempt(path: &Path, bytes: &[u8], #[cfg(test)] fault: Option<Fault>) -> io::Result<()> {
    recovery_name(path)?;
    // A helper can already know the destination and race this save.
    // Only expose the verified, closed inode under the recovery name.
    let source = path.with_file_name(private_name()?);
    write_verified(
        fs::CWD,
        &source,
        bytes,
        #[cfg(test)]
        fault,
    )?;
    #[cfg(test)]
    super::tests::pause("save-ready");
    let result = std::fs::hard_link(&source, path);
    #[cfg(test)]
    let result = Fault::Link.inject(fault, result);
    #[cfg(test)]
    super::tests::pause("save-linked");
    // Never unlink the destination, even after an ambiguous link error.
    // Only a successful link allows this invocation to proceed to commit.
    let _ = std::fs::remove_file(source);
    result?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    // Follow links here. The caller chose this trusted parent.
    Ok(fs::fsync(File::open(parent)?)?)
}

fn read_at(dir: impl AsFd, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match fs::openat(dir, path, READ | OFlags::NONBLOCK, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > record::LIMIT as u64 {
        return Err(invalid("expected bounded regular file"));
    }
    let mut bytes = Vec::new();
    file.take(record::LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(invalid("incomplete record"));
    }
    Ok(Some(bytes))
}

// Use the same exclusive creation, checked close and read-back for
// application recovery files and private sources for database links.
fn write_verified(dir: impl AsFd, path: &Path, bytes: &[u8], #[cfg(test)] fault: Option<Fault>) -> io::Result<()> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut file = File::from(fs::openat(&dir, path, flags, Mode::RUSR | Mode::WUSR)?);
    // Creation can succeed with a write-only mode after umask. Even
    // a privileged writer must leave the owner able to replay the row.
    if file.metadata()?.mode() & 0o400 == 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "private file lacks owner read permission"));
    }
    #[cfg(test)]
    let remaining = super::tests::write_prefix(&mut file, bytes)?;
    #[cfg(not(test))]
    let remaining = bytes;
    file.write_all(remaining)?;
    #[cfg(test)]
    super::tests::pause("dirty");
    let sync = file.sync_all();
    #[cfg(test)]
    let sync = Fault::Sync.inject(fault, sync);
    sync?;
    // SAFETY: consume the only owner, never reuse or retry the fd.
    // Drop would discard a close error. Never publish after such an error.
    let close = unsafe { rustix::io::try_close(file.into_raw_fd()) };
    #[cfg(test)]
    let close = Fault::Close.inject(fault, close);
    close?;
    #[cfg(test)]
    super::tests::pause("closed");
    if read_at(dir, path)?.as_deref() != Some(bytes) {
        return Err(invalid("could not verify closed file"));
    }
    Ok(())
}

impl Directory {
    pub fn open(path: &Path, create: bool) -> io::Result<Self> {
        // Normalize trailing separators before applying NOFOLLOW. The
        // caller supplies a trusted, stable parent directory.
        let mut path = std::path::absolute(path)?;
        let leaf = path.file_name().ok_or_else(|| invalid("expected database directory name"))?.to_owned();
        path.set_file_name(leaf);
        if create {
            fs::mkdir(&path, Mode::RWXU)?;
            #[cfg(test)]
            super::tests::pause("reserved");
            if let Some(parent) = path.parent() {
                fs::fsync(File::open(parent)?)?;
            }
        }
        let root = open_root(&path)?;
        Ok(Self {
            root,
            path,
            #[cfg(test)]
            hidden: None,
            #[cfg(test)]
            fault: None,
        })
    }

    pub fn check_root(&self) -> io::Result<()> {
        let old = self.root.metadata()?;
        let now = open_root(&self.path)?.metadata()?;
        if (old.dev(), old.ino()) != (now.dev(), now.ino()) {
            return Err(invalid("database directory replaced"));
        }
        Ok(())
    }

    /// Make every name read so far survive a power cut. NFS clients have
    /// nothing to send here, because the server syncs each new name.
    pub fn sync(&self) -> io::Result<()> {
        let result = fs::fsync(&self.root);
        #[cfg(test)]
        let result = Fault::Directory.inject(self.fault, result);
        Ok(result?)
    }

    pub fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        #[cfg(test)]
        if self.hidden.as_deref() == Some(name) {
            return Ok(None);
        }
        read_at(&self.root, Path::new(name))
    }

    pub fn install(
        &self,
        name: &str,
        bytes: &[u8],
        validate: impl FnOnce(&[u8]) -> io::Result<()>,
    ) -> io::Result<Outcome> {
        // Every retry gets a new physical source, including exact duplicates.
        let source = private_name()?;
        write_verified(
            &self.root,
            Path::new(&source),
            bytes,
            #[cfg(test)]
            self.fault,
        )?;
        #[cfg(test)]
        super::tests::pause("sealed");
        let link = fs::linkat(&self.root, &source, &self.root, name, AtFlags::empty());
        #[cfg(test)]
        let link = Fault::Link.inject(self.fault, link);
        #[cfg(test)]
        super::tests::pause("linked");
        // Reconcile even on error. Neither errno nor link count decides.
        let read = self.read(name);
        #[cfg(test)]
        let read = Fault::LinkAndRead.inject(self.fault, read);
        let Some(winner) = read? else {
            if let Err(e) = link
                && e != rustix::io::Errno::EXIST
            {
                return Err(e.into());
            }
            return Ok(Outcome::Unknown);
        };
        validate(&winner)?;
        self.sync()?;
        #[cfg(test)]
        super::tests::pause("read-back");
        // Only now is losing the private name harmless. Debris is inert.
        let _ = fs::unlinkat(&self.root, &source, AtFlags::empty());
        Ok(if winner == bytes { Outcome::Committed } else { Outcome::Conflict })
    }
}
