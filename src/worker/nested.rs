//! A registered worker has exclusive use of one local store. Only the
//! declared slot holder may mutate it. Images survive between jobs.
use std::{
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    mailbox::atomic_write_json,
    runner::{CmdOutput, Podman},
    scheduler::Claim,
};

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Store {
    graph_root: PathBuf,
    run_root: PathBuf,
    volume_path: PathBuf,
}

impl Store {
    fn directories(&self) -> [&Path; 3] {
        [&self.graph_root, &self.run_root, &self.volume_path]
    }
}

#[derive(Deserialize)]
struct Container {
    #[serde(rename = "Id", alias = "ID")]
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Volume {
    name: String,
    driver: String,
}

struct Inventory {
    containers: Vec<Container>,
    volumes: Vec<Volume>,
}

impl Inventory {
    fn require_empty(&self) -> Result<()> {
        ensure!(
            self.containers.is_empty() && self.volumes.is_empty(),
            "nested Podman store is not empty (containers={}, volumes={}). Inspect the worker before reusing the slot",
            self.containers.len(),
            self.volumes.len()
        );
        Ok(())
    }
}

pub(super) struct Runtime {
    runner: Arc<dyn Podman>,
    store: Store,
    directories: Vec<File>,
    blocked: AtomicBool,
}

fn run(runner: &dyn Podman, args: &[&str]) -> Result<CmdOutput> {
    let mut cmd = vec!["--remote=false"];
    cmd.extend_from_slice(args);
    runner.output_with_timeout(&cmd, Duration::from_secs(10))
}

fn local(runner: &dyn Podman, args: &[&str]) -> Result<String> {
    let out = run(runner, args)?;
    ensure!(out.success(), "nested podman {} failed: {}", args.join(" "), out.stderr.trim());
    Ok(out.stdout)
}

fn query<T: DeserializeOwned>(runner: &dyn Podman, args: &[&str]) -> Result<T> {
    let text = local(runner, args)?;
    serde_json::from_str(&text).with_context(|| format!("invalid nested podman {} response", args.join(" ")))
}

fn store(runner: &dyn Podman) -> Result<Store> {
    query(runner, &["info", "--format", "{{json .Store}}"])
}

impl Runtime {
    pub(super) fn open(runner: Arc<dyn Podman>) -> Result<Self> {
        let store = store(&*runner)?;
        // A persistent volume can be mounted into two workers. Hold
        // advisory locks across jobs and keep the original inodes open.
        let mut directories = Vec::new();
        for path in store.directories() {
            ensure!(path.is_absolute(), "invalid nested Podman path");
            let dir = File::open(path)?;
            ensure!(dir.metadata()?.is_dir(), "expected a Podman directory");
            dir.try_lock().with_context(|| format!("cannot reserve {}", path.display()))?;
            directories.push(dir);
        }
        let runtime = Self { runner, store, directories, blocked: AtomicBool::new(false) };
        if let Err(error) = runtime.check_empty() {
            eprintln!("podly worker: {error:#}");
        }
        Ok(runtime)
    }

    pub(super) fn blocked(&self) -> bool {
        self.blocked.load(Ordering::Relaxed)
    }

    fn inventory(&self) -> Result<Inventory> {
        let runner = &*self.runner;
        ensure!(store(runner)? == self.store, "nested Podman store changed");
        for (path, directory) in self.store.directories().into_iter().zip(&self.directories) {
            let current = path.metadata()?;
            let original = directory.metadata()?;
            ensure!(
                (current.dev(), current.ino()) == (original.dev(), original.ino()),
                "nested Podman directory replaced: {}",
                path.display()
            );
        }
        // Buildah working containers are missing from ordinary ps. Parse
        // complete JSON so a blank or truncated reply cannot mean empty.
        let containers: Vec<Container> =
            query(runner, &["ps", "--all", "--external", "--no-trunc", "--format", "json"])?;
        let volumes: Vec<Volume> = query(runner, &["volume", "ls", "--format", "json"])?;
        for c in &containers {
            ensure!(c.id.len() == 64 && c.id.bytes().all(|b| b.is_ascii_hexdigit()), "expected full container ID");
        }
        for v in &volumes {
            ensure!(v.driver == "local" && !v.name.is_empty(), "expected named local volume");
        }
        Ok(Inventory { containers, volumes })
    }

    fn check_empty(&self) -> Result<()> {
        self.inventory().and_then(|i| i.require_empty()).inspect_err(|_| self.blocked.store(true, Ordering::Relaxed))
    }

    pub(super) fn preflight(&self) -> Result<()> {
        ensure!(!self.blocked(), "nested Podman store needs inspection");
        self.check_empty()
    }

    pub(super) fn prepare(&self, work: &Path, claim: &Claim) -> Result<()> {
        self.preflight()?;
        // For inspection after a crash. Never authorize deletion from a saved record.
        #[derive(Serialize)]
        struct Record<'a> {
            store: &'a Store,
            claim: &'a Claim,
        }
        let record = Record { store: &self.store, claim };
        atomic_write_json(&work.join("nested-podman.json"), &record)
    }

    // Only after a confirmed empty process tree. No script or local launch
    // can still add objects. An early listing would race the last fork.
    pub(super) fn finish(&self) -> Result<()> {
        self.remove_owned().inspect_err(|_| self.blocked.store(true, Ordering::Relaxed))
    }

    fn remove_owned(&self) -> Result<()> {
        let owned = self.inventory()?;
        if owned.containers.is_empty() && owned.volumes.is_empty() {
            return Ok(());
        }
        let runner = &*self.runner;
        for c in &owned.containers {
            let rm = ["rm", "--force", "--time=0", "--", &c.id];
            // A timeout leaves the operation unresolved. Only reconcile
            // a process which returned a definite failure.
            let out = run(runner, &rm)?;
            if !out.success() {
                // A killed conmon can leave a stale running record. The
                // first rm refreshes it but reports an error. Reconcile the
                // exact ID before retrying, including a lost success reply.
                if self.inventory()?.containers.iter().any(|item| item.id == c.id) {
                    local(runner, &rm).with_context(|| format!("retry after {}", out.stderr.trim()))?;
                }
            }
        }
        for v in &owned.volumes {
            local(runner, &["volume", "rm", "--", &v.name])?;
        }
        self.inventory()?.require_empty()
    }
}
