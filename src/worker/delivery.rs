//! Publish complete files without replacing a previous delivery. A task
//! succeeds only after all files are present and the final stop check passes.
//! Links are copied as links, wherever they point.
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use walkdir::WalkDir;

use super::TaskRun;
use crate::{
    mailbox::{TaskResult, TerminalStatus, generate_instance_id, inputs::seal_copy, now_utc_rfc3339},
    runner::free_bytes,
};

/// An outstanding link can still change the selection. Even a timeout
/// or cancellation must not result in publication from this directory.
#[derive(Debug)]
pub(super) struct Unconfirmed;

impl std::fmt::Display for Unconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("output link unconfirmed")
    }
}
impl std::error::Error for Unconfirmed {}

fn copy_file(
    src: &Path,
    dst: &Path,
    staging: &Path,
    buffer: &mut [u8],
    check: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    let parent = dst.parent().context("missing output parent")?;
    fs::create_dir_all(parent)?;
    // Failed copies never target selected paths. Keep uncertain names
    // permanently out of output/, even for partially delivered results.
    fs::create_dir_all(staging)?;
    let tmp = staging.join(generate_instance_id()?);
    let result = seal_copy(src, &tmp, buffer, check).and_then(|_| {
        let meta = tmp.symlink_metadata()?;
        check()?;
        confirm_link(&meta, dst, fs::hard_link(&tmp, dst))
    });
    // Free the space of a failed copy. Only an unconfirmed link might
    // still need this name.
    if !result.as_ref().is_err_and(|e| e.is::<Unconfirmed>()) {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// Stop before filling the mailbox for everyone. Leave room for this
/// job's logs and result and for a few more decisions.
fn check_space(output: &Path, logs: [&Path; 2], free: u64) -> Result<()> {
    let size = |path: &Path| path.symlink_metadata().map_or(0, |m| if m.is_file() { m.len() } else { 0 });
    let files = WalkDir::new(output).into_iter().flatten().map(|e| size(e.path()));
    let need = files.chain(logs.map(size)).sum::<u64>() + (16 << 20);
    ensure!(
        need <= free,
        "the mailbox is almost full: this job needs {} MB and {} MB are free. \
         Free space with `podly cluster cleanup --older-than 30d`",
        need / 1_000_000,
        free / 1_000_000
    );
    Ok(())
}

fn confirm_link(meta: &fs::Metadata, dst: &Path, reply: io::Result<()>) -> Result<()> {
    let linked = dst.symlink_metadata();
    let confirmed = linked
        .as_ref()
        .is_ok_and(|m| m.is_file() && (m.dev(), m.ino(), m.len()) == (meta.dev(), meta.ino(), meta.len()));
    if !confirmed {
        if let Err(e) = reply
            && e.kind() == io::ErrorKind::AlreadyExists
            && linked.is_ok_and(|m| (m.dev(), m.ino()) != (meta.dev(), meta.ino()))
        {
            return Err(e).context("output name collision");
        }
        return Err(Unconfirmed).with_context(|| format!("cannot confirm delivery of {}", dst.display()));
    }
    Ok(())
}

fn copy_link(src: &Path, dst: &Path) -> Result<()> {
    let target = fs::read_link(src)?;
    fs::create_dir_all(dst.parent().context("missing output parent")?)?;
    match std::os::unix::fs::symlink(&target, dst) {
        // An earlier try got through, although its reply was lost.
        Err(_) if fs::read_link(dst).is_ok_and(|found| found == target) => Ok(()),
        result => Ok(result?),
    }
}

/// Copy every file and link. Skip special files, such as pipes. Fail after copying the rest if a file cannot be read or named, because the
/// worker then keeps it. After a success it deletes everything.
fn deliver(
    root: &Path,
    dest: &Path,
    files: &mut Vec<(String, u64)>,
    skipped: &mut Vec<String>,
    mut check: impl FnMut() -> Result<()>,
) -> Result<()> {
    ensure!(root.symlink_metadata()?.is_dir(), "job output must be a real directory");
    let staging = dest.parent().context("missing delivery directory")?.join("staging");

    let mut buffer = vec![0; 1024 * 1024];
    let mut kept = Vec::new();
    for entry in WalkDir::new(root).min_depth(1).sort_by_file_name() {
        check()?;
        let name = |path: &Path| path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned();
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                kept.push(format!("{} (cannot be read)", name(e.path().unwrap_or(root))));
                continue;
            }
        };
        let path = entry.path();
        let Some(rel) = path.strip_prefix(root)?.to_str() else {
            kept.push(format!("{} (its name is not UTF-8)", name(path)));
            continue;
        };
        let kind = entry.file_type();
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() && !kind.is_symlink() {
            skipped.push(rel.to_owned());
            continue;
        }
        if kind.is_file() && fs::File::open(path).is_err() {
            kept.push(format!("{rel} (cannot be read)"));
            continue;
        }
        let dst = dest.join(rel);
        let mut copy = |check: &mut _| {
            if kind.is_symlink() { copy_link(path, &dst) } else { copy_file(path, &dst, &staging, &mut buffer, check) }
        };
        let mut retries = [1, 2, 4].into_iter();
        while let Err(e) = copy(&mut check) {
            let retry = e
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() != io::ErrorKind::AlreadyExists || !dst.exists());
            let Some(delay) = retries.next().filter(|_| retry) else {
                return Err(e).with_context(|| format!("copy {} to {}", path.display(), dst.display()));
            };
            for _ in 0..delay * 20 {
                thread::sleep(Duration::from_millis(50));
                check()?;
            }
        }
        files.push((rel.into(), dst.symlink_metadata()?.len()));
    }
    ensure!(kept.is_empty(), "cannot deliver {}", kept.join(", "));
    Ok(())
}

impl TaskRun {
    pub(super) fn collect_outputs(&self, start: Instant, result: &mut TaskResult) -> Result<()> {
        let mut last = None;
        let mut check = |force: bool| {
            if !force && last.is_some_and(|at: Instant| at.elapsed() < Duration::from_millis(50)) {
                return Ok(());
            }
            last = Some(Instant::now());
            if let Some((status, message)) = self.stop_reason(start) {
                if status == TerminalStatus::Canceled {
                    result.cancel_observed_utc = Some(now_utc_rfc3339());
                }
                if result.status.is_ok() {
                    result.status = status;
                    result.error = Some(message.clone());
                }
                bail!("stopped while copying outputs: {message}");
            }
            Ok(())
        };
        // If the mailbox is away for a moment, let the copy below retry.
        let root = self.mailbox.root();
        if root.is_dir()
            && let Ok(free) = free_bytes(root)
        {
            check_space(&self.work_dir.join("output"), [&self.stdout, &self.stderr], free)?;
        }
        let (mut files, mut skipped) = (Vec::new(), Vec::new());
        let (from, to) = (self.work_dir.join("output"), self.task_dir.join("output"));
        let delivery = deliver(&from, &to, &mut files, &mut skipped, || check(false));
        files.sort();
        (result.output_files, result.output_sizes) = files.into_iter().unzip();
        if !skipped.is_empty() {
            result
                .warnings
                .push(format!("not copied, because they are neither files nor links: {}", skipped.join(", ")));
        }
        if delivery.as_ref().is_err_and(|error| error.is::<Unconfirmed>()) {
            return delivery;
        }
        check(true)?;
        delivery.context("output collection failed")?;
        for req in &self.spec.outputs.required_files {
            ensure!(result.output_files.binary_search(req).is_ok(), "missing required output file `{req}`");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_reply_requires_the_exact_closed_inode() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let src = tmp.path().join("verified");
        let dst = tmp.path().join("output");
        let lost = || Err(io::ErrorKind::TimedOut.into());
        fs::write(&src, b"ok")?;
        let meta = src.metadata()?;
        assert!(confirm_link(&meta, &dst, lost()).unwrap_err().is::<Unconfirmed>());
        assert!(confirm_link(&meta, &dst, Ok(())).unwrap_err().is::<Unconfirmed>());
        // Equal bytes are not evidence of the selected immutable inode.
        fs::write(&dst, b"ok")?;
        assert!(confirm_link(&meta, &dst, lost()).unwrap_err().is::<Unconfirmed>());
        fs::remove_file(&dst)?;
        fs::hard_link(&src, &dst)?;
        confirm_link(&meta, &dst, lost())
    }

    #[test]
    fn a_nearly_full_mailbox_declines_outputs_and_says_what_to_do() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let log = tmp.path().join("log");
        fs::create_dir_all(tmp.path().join("output/dir"))?;
        fs::write(tmp.path().join("output/dir/file"), vec![0; 3_000_000])?;
        fs::write(&log, vec![0; 1_000_000])?;
        let check = |free| check_space(&tmp.path().join("output"), [&log, &tmp.path().join("missing")], free);
        check((16 << 20) + 4_000_000)?;
        let error = check((16 << 20) + 3_999_999).unwrap_err().to_string();
        assert!(error.contains("needs 20 MB") && error.contains("podly cluster cleanup"), "{error}");
        Ok(())
    }

    #[test]
    fn interrupted_between_chunks_never_exposes_a_partial_file() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let src = tmp.path().join("src");
        let dst = tmp.path().join("out/final");
        fs::write(&src, b"contents")?;
        let mut calls = 0;
        let interrupted = copy_file(&src, &dst, tmp.path(), &mut [0; 2], &mut || {
            calls += 1;
            ensure!(calls < 3, "interrupted");
            Ok(())
        });
        assert!(interrupted.is_err());
        assert!(!dst.exists());
        // The partial copy is gone too.
        assert_eq!(fs::read_dir(tmp.path())?.count(), 2);
        copy_file(&src, &dst, tmp.path(), &mut [0; 2], &mut || Ok(()))?;
        fs::write(&src, b"collision")?;
        assert!(copy_file(&src, &dst, tmp.path(), &mut [0; 2], &mut || Ok(())).is_err());
        assert_eq!(fs::read(dst)?, b"contents");
        Ok(())
    }
}
