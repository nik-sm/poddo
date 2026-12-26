//! Project settings choose an image recipe, network access and environment.
//! A coding agent can create or edit a `.podly/` from inside a sandbox.
//! So Podly keeps a copy of what the user approved on this host, and uses
//! only that copy.
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::{
    config::{AppPaths, WorkspaceLocation, Written},
    output::{notice, plain},
    runner::HostEnv,
};

#[derive(PartialEq)]
enum Item {
    Link(PathBuf),
    File { bytes: Vec<u8>, executable: bool },
}

/// Everything in a settings folder, by relative name. Read once, so that
/// what is shown, compared and used is the same.
type Files = BTreeMap<String, Item>;

/// One folder per project, replaced at each approval.
fn copy_of(paths: &AppPaths, loc: &WorkspaceLocation) -> PathBuf {
    paths.state_dir.join("approved").join(&loc.name)
}

// Include every file, since a Containerfile can copy any of them.
fn read(dir: &Path) -> Result<Files> {
    let mut files = Files::new();
    if !dir.try_exists()? {
        return Ok(files);
    }
    for entry in WalkDir::new(dir).min_depth(1) {
        let entry = entry?;
        let path = entry.path();
        let name = path.strip_prefix(dir)?.to_str().context("expected UTF-8 file names in .podly")?;
        let item = if entry.path_is_symlink() {
            Item::Link(fs::read_link(path)?)
        } else if entry.file_type().is_dir() {
            continue;
        } else {
            ensure!(entry.file_type().is_file(), "{} must be a regular file", path.display());
            let executable = entry.metadata()?.permissions().mode() & 0o100 != 0;
            Item::File { bytes: fs::read(path)?, executable }
        };
        files.insert(name.into(), item);
    }
    Ok(files)
}

/// Stable across checkouts, including executable bits and symlink targets.
pub(crate) fn context_digest(dir: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    for (name, item) in read(dir)? {
        hash.update(name.as_bytes());
        hash.update([0]);
        match item {
            Item::Link(target) => {
                hash.update([2]);
                hash.update(Sha256::digest(target.as_os_str().as_encoded_bytes()));
            }
            Item::File { bytes, executable } => {
                hash.update([u8::from(executable)]);
                hash.update(Sha256::digest(bytes));
            }
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Replace the approved copy. Interrupted halfway, Podly asks again.
fn write(dir: &Path, files: &Files) -> Result<()> {
    let parent = dir.parent().context("missing approvals directory")?;
    fs::create_dir_all(parent)?;
    let staging = tempfile::tempdir_in(parent)?;
    let new = staging.path().join("new");
    fs::create_dir(&new)?;
    for (name, item) in files {
        let path = new.join(name);
        fs::create_dir_all(path.parent().context("missing settings directory")?)?;
        match item {
            Item::Link(target) => std::os::unix::fs::symlink(target, path)?,
            Item::File { bytes, executable } => {
                fs::write(&path, bytes)?;
                fs::set_permissions(path, fs::Permissions::from_mode(if *executable { 0o755 } else { 0o644 }))?;
            }
        }
    }
    if dir.try_exists()? {
        fs::rename(dir, staging.path().join("old"))?;
    }
    fs::rename(new, dir).with_context(|| format!("save approved settings in {}", dir.display()))
}

fn changes(old: &Files, new: &Files) -> Vec<String> {
    let added = new.iter().filter_map(|(name, item)| match old.get(name) {
        None => Some(format!("{name} (new)")),
        Some(previous) if previous != item => Some(format!("{name} (changed)")),
        Some(_) => None,
    });
    added.chain(old.keys().filter(|name| !new.contains_key(*name)).map(|name| format!("{name} (removed)"))).collect()
}

/// Files in `.podly/` that differ from what was approved on this host.
pub(crate) fn unapproved(paths: &AppPaths, loc: &WorkspaceLocation) -> Result<Vec<String>> {
    let Some(dir) = &loc.local_dir else { return Ok(Vec::new()) };
    Ok(changes(&read(&copy_of(paths, loc))?, &read(dir)?))
}

/// Ask before using new or changed project settings. Afterwards settings are
/// read from the approved copy, whatever happens to the project meanwhile.
pub fn check(paths: &AppPaths, env: &dyn HostEnv, loc: &mut WorkspaceLocation, trust: bool) -> Result<()> {
    let Some(dir) = &loc.local_dir else { return Ok(()) };
    ensure!(!dir.is_symlink(), "{} must be a real directory", dir.display());
    let copy = copy_of(paths, loc);
    let files = read(dir)?;
    let changes = changes(&read(&copy)?, &files);
    if !changes.is_empty() && !trust {
        notice(format_args!(
            "{} has project settings you have not approved on this host:\n  {}\nThey can change the image, network access and environment. A coding agent may have written them.",
            dir.display(),
            changes.iter().map(plain).collect::<Vec<_>>().join("\n  ")
        ));
        ensure!(env.confirm("Use these settings?"), "review {}, then repeat with --trust to use it", dir.display());
    }
    if !changes.is_empty() || !copy.try_exists()? {
        write(&copy, &files)?;
    }
    loc.approved = Some(copy);
    Ok(())
}

/// Approve files that podly itself just wrote at the user's request.
pub(crate) fn approve(paths: &AppPaths, loc: &WorkspaceLocation, written: Written) -> Result<()> {
    let copy = copy_of(paths, loc);
    let mut files = read(&copy)?;
    files.extend(written.into_iter().map(|(name, bytes)| (name, Item::File { bytes, executable: false })));
    write(&copy, &files)
}
