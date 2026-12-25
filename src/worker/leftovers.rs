//! Folders of jobs whose outputs were not copied. They stay in one place on
//! this worker until somebody runs `podly cluster cleanup`, on any machine.
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use walkdir::WalkDir;

use crate::mailbox::Mailbox;

pub(crate) const DIR: &str = "lost-and-found";
const LOGS: &str = ".logs-";

fn move_to(found: &Path, id: &str, work: &Path) -> io::Result<PathBuf> {
    let dst = found.join(id);
    fs::create_dir_all(found)?;
    if dst.symlink_metadata().is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    // A folder that the job made read-only could not be moved.
    fs::set_permissions(work, fs::Permissions::from_mode(0o700))?;
    fs::rename(work, &dst)?;
    Ok(dst)
}

/// Returns where the folder is now. That is the old place if moving failed.
pub(super) fn keep(scratch: &Path, id: &str, work: &Path) -> PathBuf {
    move_to(&scratch.join(DIR), id, work).unwrap_or_else(|e| {
        eprintln!("podly worker: cannot move the folder of {id}: {e}");
        work.to_owned()
    })
}

/// Take over what an earlier worker here left behind when it died: folders in
/// work/WORKER/JOB and logs in .logs-WORKER/JOB.stdout. Call this only while
/// holding the lock of the scratch folder, before any job starts.
pub(super) fn adopt(scratch: &Path) {
    let list = |dir: &Path| fs::read_dir(dir).into_iter().flatten().flatten().collect::<Vec<_>>();
    let found = scratch.join(DIR);
    for worker in list(&scratch.join("work")) {
        for job in list(&worker.path()) {
            if let Some(id) = job.file_name().to_str() {
                keep(scratch, id, &job.path());
            }
        }
        let _ = fs::remove_dir(worker.path());
    }
    for worker in list(scratch).iter().filter(|e| e.file_name().as_encoded_bytes().starts_with(LOGS.as_bytes())) {
        for log in list(&worker.path()) {
            let name = log.file_name().to_string_lossy().into_owned();
            if let Some((id, stream)) = name.rsplit_once('.')
                && found.join(id).is_dir()
            {
                let _ = fs::rename(log.path(), found.join(id).join(format!("{stream}.log")));
            }
        }
        let _ = fs::remove_dir(worker.path());
    }
}

pub(super) fn logs(scratch: &Path, worker: &str) -> PathBuf {
    scratch.join(format!("{LOGS}{worker}"))
}

type Sizes = BTreeMap<String, u64>;

/// Deletes these folders on request and knows how much space the others take.
#[derive(Default)]
pub(super) struct Sweeper {
    sizes: Sizes,
    running: Option<JoinHandle<Sizes>>,
    last: Option<Instant>,
}

impl Sweeper {
    pub(super) fn bytes(&self) -> u64 {
        self.sizes.values().sum()
    }

    /// Never waits, because deleting a large folder can take minutes.
    pub(super) fn poll(&mut self, mailbox: &Mailbox, scratch: &Path, every: Duration) {
        if let Some(job) = self.running.take_if(|job| job.is_finished())
            && let Ok(sizes) = job.join()
        {
            self.sizes = sizes;
        }
        if self.running.is_some() || self.last.is_some_and(|at| at.elapsed() < every) {
            return;
        }
        self.last = Some(Instant::now());
        let (mailbox, found, known) = (mailbox.clone(), scratch.join(DIR), self.sizes.clone());
        self.running = std::thread::Builder::new().spawn(move || sweep(&mailbox, &found, &known)).ok();
    }
}

fn sweep(mailbox: &Mailbox, found: &Path, known: &Sizes) -> Sizes {
    let mut sizes = Sizes::new();
    for entry in fs::read_dir(found).into_iter().flatten().flatten() {
        let Ok(id) = entry.file_name().into_string() else { continue };
        if mailbox.cleanup_requested(&id) {
            match super::remove_workspace(&entry.path()) {
                Ok(()) => {
                    eprintln!("podly worker: deleted the folder of {id}");
                    continue;
                }
                Err(e) => eprintln!("podly worker: cannot delete the folder of {id}, trying again later: {e}"),
            }
        }
        // Finished jobs do not change, so measure each folder once.
        let size = known.get(&id).copied().unwrap_or_else(|| {
            let files = WalkDir::new(entry.path()).into_iter().flatten().filter_map(|e| e.metadata().ok());
            files.filter(fs::Metadata::is_file).map(|m| m.len()).sum()
        });
        sizes.insert(id, size);
    }
    sizes
}

#[test]
fn a_new_worker_takes_over_what_a_dead_one_left() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let scratch = tmp.path();
    for (path, text) in [
        ("work/dead/job.v2/output/step", "5"),
        (".logs-dead/job.v2.stdout", "log"),
        // Another job of that name is there already. Lose neither.
        ("work/dead/twin/new", ""),
        ("lost-and-found/twin/old", ""),
    ] {
        let path = scratch.join(path);
        fs::create_dir_all(path.parent().unwrap_or(scratch))?;
        fs::write(path, text)?;
    }
    fs::set_permissions(scratch.join("work/dead/job.v2"), fs::Permissions::from_mode(0o500))?;
    adopt(scratch);
    assert_eq!(fs::read_to_string(scratch.join("lost-and-found/job.v2/output/step"))?, "5");
    assert_eq!(fs::read_to_string(scratch.join("lost-and-found/job.v2/stdout.log"))?, "log");
    assert!(!scratch.join(".logs-dead").exists());
    assert!(scratch.join("lost-and-found/twin/old").exists() && scratch.join("work/dead/twin/new").exists());
    Ok(())
}
