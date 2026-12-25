//! Real child processes. Only the unit test binary contains the barriers.

use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use super::{Attempt, Change::*, Database, Outcome::*, Snapshot};

fn balances(a: u8, b: u8) -> [super::Change; 2] {
    [Put(b"A".to_vec(), vec![a]), Put(b"B".to_vec(), vec![b])]
}

fn transfer(view: &Snapshot) -> Attempt {
    assert_eq!(view.get(b"A"), Some(&[1][..]));
    assert_eq!(view.get(b"B"), Some(&[0][..]));
    view.prepare(balances(0, 1)).unwrap()
}

fn assert_balances(view: &Snapshot, a: u8, b: u8) {
    assert_eq!(a + b, 1);
    assert_eq!(view.get(b"A"), Some(&[a][..]));
    assert_eq!(view.get(b"B"), Some(&[b][..]));
    let entries: Vec<_> = view.iter().collect();
    assert_eq!(entries[0], (&b"A"[..], &[a][..]));
    assert_eq!(entries[1], (&b"B"[..], &[b][..]));
}

#[test]
fn lost_transfer_restored_then_recovered() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut db = Database::create(root.join("db")).unwrap();
    let extra = || Put(b"X".to_vec(), vec![1]);
    let seed = db.snapshot().unwrap().prepare(balances(1, 0).into_iter().chain([extra()])).unwrap();
    assert_eq!(db.commit(&seed).unwrap(), Committed);
    let initial = db.snapshot().unwrap();
    // Both submitters persist handles from the same guard snapshot.
    let mut first = child(root, "first", "sealed,linked");
    let mut second = child(root, "second", "sealed");
    wait_at(&mut first, "sealed");
    wait_at(&mut second, "sealed");
    assert_balances(&db.snapshot().unwrap(), 1, 0);
    resume(&mut first);
    wait_at(&mut first, "linked");
    kill(first);
    let moved = db.snapshot().unwrap();
    assert_balances(&moved, 0, 1);
    assert_balances(&initial, 1, 0);
    let reverse = moved.prepare(balances(1, 0)).unwrap();
    assert_eq!(db.commit(&reverse).unwrap(), Committed);
    let delete = db.snapshot().unwrap().prepare([Delete(b"X".to_vec())]).unwrap();
    assert_eq!(db.commit(&delete).unwrap(), Committed);
    let deleted = db.snapshot().unwrap();
    assert_eq!(deleted.get(b"X"), None);
    let recreate = deleted.prepare([extra()]).unwrap();
    assert_eq!(db.commit(&recreate).unwrap(), Committed);
    resume(&mut second);
    finish(second);
    let restored = db.snapshot().unwrap();
    assert_ne!(initial.version(), restored.version());
    assert!(initial.iter().eq(restored.iter()));
    assert_balances(&restored, 1, 0);
    finish(child(root, "recover", ""));
    assert_eq!(db.snapshot().unwrap().version(), restored.version());
}

pub(super) fn interested(point: &str) -> bool {
    env::var("PODLY_DB_TEST_PAUSE").is_ok_and(|points| points.split(',').any(|s| s == point))
}

pub(super) fn pause(point: &str) {
    if interested(point) {
        println!("barrier {point}");
        std::io::stdout().flush().unwrap();
        std::io::stdin().read_exact(&mut [0]).unwrap();
    }
}

fn child(root: &Path, role: &str, points: &str) -> Child {
    let binary = env::current_exe().unwrap();
    let mut command = if role == "unreadable" {
        // A process-wide umask must never leak into concurrent tests.
        let mut shell = Command::new("sh");
        shell.args(["-c", "umask 0400 && exec \"$@\"", "sh"]).arg(binary);
        shell
    } else {
        Command::new(binary)
    };
    command
        .args(["--exact", "tests::subprocess", "--nocapture"])
        .env("PODLY_DB_TEST_ROOT", root)
        .env("PODLY_DB_TEST_PAUSE", points)
        .env("PODLY_DB_TEST_ROLE", role)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

fn wait_at(child: &mut Child, point: &str) {
    for line in BufReader::new(child.stdout.as_mut().unwrap()).lines() {
        if line.unwrap().ends_with(&format!("barrier {point}")) {
            return;
        }
    }
    panic!("child missed {point}");
}

fn resume(child: &mut Child) {
    child.stdin.as_mut().unwrap().write_all(&[1]).unwrap();
}

fn kill(mut child: Child) {
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
}

fn finish(child: Child) {
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn subprocess() {
    let Some(root) = env::var_os("PODLY_DB_TEST_ROOT") else { return };
    let root = Path::new(&root);
    let path = root.join("db");
    let role = env::var("PODLY_DB_TEST_ROLE").unwrap();
    if role == "full" {
        // A disposable 192 KiB tmpfs in the guest. Leave room for only
        // a prefix, then release the filler and retry the same proposal.
        let mut db = Database::create(&path).unwrap();
        let attempt = db.snapshot().unwrap().prepare([Put(vec![0], vec![1; 120 * 1024])]).unwrap();
        let filler = root.join("filler");
        fs::write(&filler, vec![0; 128 * 1024]).unwrap();
        let err = db.commit(&attempt).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(rustix::io::Errno::NOSPC.raw_os_error()));
        let bytes = fs::read(private_file(&path)).unwrap();
        assert!(!bytes.is_empty() && bytes.len() < attempt.as_bytes().len());
        assert!(attempt.as_bytes().starts_with(&bytes));
        assert!(!path.join("1").exists());
        assert_eq!(db.resolve(&attempt).unwrap(), Unknown);
        fs::remove_file(filler).unwrap();
        assert_eq!(db.commit(&attempt).unwrap(), Committed);
        assert_eq!(db.snapshot().unwrap().version().revision, 1);
        println!("ENOSPC after {} private bytes, exact retry passed", bytes.len());
        return;
    }
    if role == "create" {
        Database::create(path).unwrap();
        return;
    }
    let load = |name: &str| Attempt::load(root.join(name)).unwrap();
    if role == "stale-conflict" {
        let loser = load("saved");
        let mut reader = Database::reopen(path, loser.base().database()).unwrap();
        reader.directory.hidden = Some("1".into());
        assert_eq!(reader.resolve(&loser).unwrap(), Conflict);
        let stale = reader.snapshot().unwrap();
        assert_ne!(stale.version(), loser.base());
        assert_eq!(stale.version().revision, 0);
        assert!(reader.snapshot_through(&loser).unwrap().is_none());
        reader.directory.hidden = Some("2".into());
        assert!(reader.snapshot_through(&loser).unwrap().is_none());
        reader.directory.hidden = None;
        let moved = reader.snapshot_through(&loser).unwrap().unwrap();
        assert_balances(&moved, 0, 1);
        assert_eq!(moved.version().revision, 2);
        let restored = reader.snapshot().unwrap();
        assert_eq!(restored.version().revision, 3);
        assert_eq!(reader.snapshot_through(&loser).unwrap().unwrap().version(), restored.version());
        return;
    }
    if role == "recover" {
        let first = load("first");
        let second = load("second");
        let mut db = Database::reopen(path, first.base().database()).unwrap();
        let restored = db.snapshot().unwrap();
        assert_balances(&restored, 1, 0);
        assert_eq!(restored.get(b"X"), Some(&[1][..]));
        assert_eq!(db.resolve(&first).unwrap(), Committed);
        assert_eq!(db.resolve(&second).unwrap(), Conflict);
        assert_eq!(db.commit(&first).unwrap(), Committed);
        assert_eq!(db.commit(&second).unwrap(), Conflict);
        return;
    }
    let mut db = Database::open(path).unwrap();
    if role == "unreadable" {
        let saved = load("saved");
        let error = saved.save(root.join("unreadable-copy")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        let error = db.commit(&saved).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        return;
    }
    if role == "interrupted" {
        // The share lab breaks this session with an open private file.
        // No rival exists. A separate process verifies the exact receipt.
        let result = db.commit(&load("saved"));
        println!("interrupted submission {result:?}");
        assert!(!matches!(result, Ok(Conflict)));
        return;
    }
    if role == "mismatch-save" || role == "mismatch-commit" {
        let attempt = transfer(&db.snapshot().unwrap());
        let error = if role == "mismatch-save" {
            attempt.save(root.join("saved")).unwrap_err()
        } else {
            db.commit(&attempt).unwrap_err()
        };
        assert_eq!(error.to_string(), "could not verify closed file");
        return;
    }
    if role == "retry" {
        assert_eq!(db.commit(&load("saved")).unwrap(), Committed);
        return;
    }
    let attempt = transfer(&db.snapshot().unwrap());
    attempt.save(root.join(&role)).unwrap();
    assert_eq!(db.commit(&attempt).unwrap(), if role == "first" { Committed } else { Conflict });
}

#[test]
fn saved_attempt_preserves_identity_and_cannot_be_overwritten() -> std::io::Result<()> {
    use std::{
        io::ErrorKind,
        os::unix::fs::{PermissionsExt, symlink},
    };
    let tmp = tempfile::tempdir()?;
    let mut db = Database::create(tmp.path().join("db"))?;
    let view = db.snapshot()?;
    let original = view.prepare(balances(1, 0))?;
    let other = view.prepare(balances(1, 0))?;
    let path = tmp.path().join("pending");
    assert!(matches!(Attempt::load(&path), Err(e) if e.kind() == ErrorKind::NotFound));
    original.save(&path)?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
    assert_eq!(other.save(&path).unwrap_err().kind(), ErrorKind::AlreadyExists);
    assert_eq!(db.resolve(&original)?, Unknown);
    let saved = Attempt::load(&path)?;
    assert_ne!(original.id(), other.id());
    assert_eq!(saved.id(), original.id());
    assert_eq!(Attempt::from_bytes(saved.as_bytes())?.id(), original.id());
    assert_eq!(saved.base(), original.base());
    assert_eq!(saved.as_bytes(), original.as_bytes());
    assert_eq!(db.commit(&saved)?, Committed);
    assert_eq!(db.resolve(&original)?, Committed);
    assert_eq!(db.resolve(&other)?, Conflict);

    let alias = tmp.path().join("alias");
    symlink(&path, &alias)?;
    assert!(Attempt::load(&alias).is_err());
    assert!(other.save(&alias).is_err());
    assert!(Attempt::load(tmp.path()).is_err());
    let mut damaged = fs::read(&path)?;
    damaged[0] ^= 1;
    fs::write(&path, damaged)?;
    assert!(matches!(Attempt::load(&path), Err(e) if e.kind() == ErrorKind::InvalidData));
    fs::File::create(&path)?.set_len(super::record::LIMIT as u64 + 1)?;
    assert!(matches!(Attempt::load(&path), Err(e) if e.kind() == ErrorKind::InvalidData));
    Ok(())
}

#[test]
fn recovery_name_is_invisible_until_verified_and_usable_before_the_reply() {
    for point in ["partial", "dirty", "closed", "save-ready", "save-linked"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut db = Database::create(root.join("db")).unwrap();
        let seed = db.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
        assert_eq!(db.commit(&seed).unwrap(), Committed);
        let mut writer = child(root, "saved", point);
        wait_at(&mut writer, point);
        let path = root.join("saved");
        let private = private_file(root);
        assert!(private.metadata().unwrap().len() > 0);
        assert!(Attempt::load(&private).is_err());
        if point == "save-linked" {
            let copy = Attempt::load(&path).unwrap();
            finish(child(root, "retry", ""));
            assert_eq!(db.resolve(&copy).unwrap(), Committed);
            assert_eq!(seed.save(&path).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(Attempt::load(&path).unwrap().as_bytes(), copy.as_bytes());
        } else {
            assert_eq!(Attempt::load(&path).err().unwrap().kind(), std::io::ErrorKind::NotFound);
            assert!(!path.exists());
        }
        kill(writer);
        if point == "save-linked" {
            finish(child(root, "retry", ""));
            assert_eq!(db.snapshot().unwrap().version().revision(), 2);
        } else {
            assert!(!path.exists());
            assert_eq!(db.snapshot().unwrap().version().revision(), 1);
        }
    }
}

#[test]
fn changed_bytes_after_close_cannot_be_linked() {
    for role in ["mismatch-save", "mismatch-commit"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut db = Database::create(root.join("db")).unwrap();
        let seed = db.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
        assert_eq!(db.commit(&seed).unwrap(), Committed);
        let mut writer = child(root, role, "closed");
        wait_at(&mut writer, "closed");
        let dir = if role == "mismatch-save" { root.to_owned() } else { root.join("db") };
        // Same length and a valid record. Verification must compare every byte.
        let other = transfer(&db.snapshot().unwrap());
        fs::write(private_file(&dir), other.as_bytes()).unwrap();
        resume(&mut writer);
        finish(writer);
        assert!(!root.join("saved").exists());
        assert!(!root.join("db/2").exists());
    }
}

#[test]
fn restrictive_umask_cannot_publish_an_unreadable_row() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("db");
    let mut db = Database::create(&path).unwrap();
    let attempt = db.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
    fs::write(root.join("saved"), attempt.as_bytes()).unwrap();
    finish(child(root, "unreadable", ""));
    assert!(!path.join("1").try_exists().unwrap());
    assert_eq!(db.resolve(&attempt).unwrap(), Unknown);
    finish(child(root, "retry", ""));
    assert_eq!(db.resolve(&attempt).unwrap(), Committed);
    assert_balances(&db.snapshot().unwrap(), 1, 0);
}

#[test]
fn kill_at_each_boundary_then_retransmit() {
    for point in ["bound", "partial", "dirty", "sealed", "linked", "read-back"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut db = Database::create(root.join("db")).unwrap();
        let saved = db.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
        fs::write(root.join("saved"), saved.as_bytes()).unwrap();
        let mut retry = child(root, "retry", point);
        wait_at(&mut retry, point);
        kill(retry);
        let installed = matches!(point, "linked" | "read-back");
        assert_eq!(db.resolve(&saved).unwrap(), if installed { Committed } else { Unknown });
        assert_eq!(db.snapshot().unwrap().iter().len(), if installed { 2 } else { 0 });
        finish(child(root, "retry", ""));
        assert_eq!(db.resolve(&saved).unwrap(), Committed);
        assert_balances(&db.snapshot().unwrap(), 1, 0);
    }
}

#[test]
fn creation_races_and_ambiguous_initialization() {
    for point in ["reserved", "partial", "sealed", "linked"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("db");
        let mut creator = child(tmp.path(), "create", point);
        wait_at(&mut creator, point);
        assert!(Database::create(&path).is_err());
        kill(creator);
        assert!(Database::create(&path).is_err());
        assert_eq!(Database::open(&path).is_ok(), point == "linked");
    }
}

#[test]
fn conflict_recovery_waits_for_the_winning_prefix_without_chasing_the_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut db = Database::create(root.join("db")).unwrap();
    let seed = db.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
    assert!(db.snapshot_through(&seed).unwrap().is_none());
    assert_eq!(db.commit(&seed).unwrap(), Committed);
    let initial = db.snapshot().unwrap();
    fs::write(root.join("saved"), transfer(&initial).as_bytes()).unwrap();
    let winner = transfer(&initial);
    assert_eq!(db.commit(&winner).unwrap(), Committed);
    let reverse = db.snapshot_through(&winner).unwrap().unwrap().prepare(balances(1, 0)).unwrap();
    assert_eq!(db.commit(&reverse).unwrap(), Committed);
    finish(child(root, "stale-conflict", ""));
}

#[test]
fn stale_gap_ambiguous_success_and_future_base() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("db");
    let mut db = Database::create(&path).unwrap();
    let initial = db.snapshot().unwrap();
    let first = initial.prepare(balances(1, 0)).unwrap();
    let other = initial.prepare(balances(1, 0)).unwrap();
    assert_eq!(db.resolve(&first).unwrap(), Unknown);
    assert!(!path.join("1").exists());
    db.directory.hidden = Some("1".into());
    assert_eq!(db.commit(&first).unwrap(), Unknown); // successful link, no read-back
    assert_eq!(db.commit(&other).unwrap(), Unknown); // occupied, no read-back
    let mut fresh = Database::open(&path).unwrap();
    assert_eq!(fresh.resolve(&first).unwrap(), Committed);
    assert_eq!(fresh.resolve(&other).unwrap(), Conflict);
    let moved = transfer(&fresh.snapshot().unwrap());
    assert_eq!(fresh.commit(&moved).unwrap(), Committed);
    assert_eq!(db.snapshot().unwrap().version(), initial.version());
    assert_eq!(db.resolve(&moved).unwrap(), Committed); // direct lookup
    assert_eq!(db.commit(&moved).unwrap(), Unknown); // cannot validate base
    db.directory.hidden = None;
    assert_balances(&db.snapshot().unwrap(), 0, 1);
    assert_eq!(db.commit(&other).unwrap(), Conflict);

    let mut future = initial;
    future.version.revision = 500;
    let handle = future.prepare(balances(1, 0)).unwrap();
    let restored = Attempt::from_bytes(handle.as_bytes()).unwrap();
    assert_eq!(db.commit(&restored).unwrap(), Unknown);
    assert!(!path.join("501").exists());
    future.version.revision = u64::MAX;
    assert!(future.prepare(balances(1, 0)).is_err());
}

#[test]
fn malformed_records_are_never_negative_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("db");
    let mut db = Database::create(&path).unwrap();
    let attempt = db.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
    let foreign =
        Database::create(tmp.path().join("foreign")).unwrap().snapshot().unwrap().prepare(balances(1, 0)).unwrap();
    let slot = path.join("1");
    for bytes in [b"invalid".as_slice(), foreign.as_bytes()] {
        fs::write(&slot, bytes).unwrap();
        assert!(db.commit(&attempt).is_err());
        assert!(db.resolve(&attempt).is_err());
        assert!(db.snapshot_through(&attempt).is_err());
        assert!(db.snapshot().is_err());
    }
    fs::write(&slot, attempt.as_bytes()).unwrap();
    fs::write(path.join("2"), attempt.as_bytes()).unwrap();
    assert!(db.snapshot().is_err());
    assert_eq!(db.resolve(&attempt).unwrap(), Committed);
    fs::write(path.join("identity"), b"incompatible").unwrap();
    assert!(db.snapshot().is_err());
    assert!(Database::open(&path).is_err());
}

#[test]
fn foreign_handles_aliases_and_replacement() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("db");
    let mut original = Database::create(&path).unwrap();
    let handle = original.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
    symlink(&path, root.join("alias")).unwrap();
    assert!(Database::open(root.join("alias/")).is_err());
    fs::rename(&path, root.join("old")).unwrap();
    let mut new = Database::create(&path).unwrap();
    assert!(Database::reopen(&path, original.id()).is_err());
    assert!(original.snapshot().is_err());
    assert!(original.commit(&handle).is_err());
    assert!(new.resolve(&handle).is_err());
    assert!(new.snapshot_through(&handle).is_err());
    assert!(new.commit(&handle).is_err());
    assert!(!path.join("1").exists());
    let candidate = new.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
    fs::write(root.join("trap"), candidate.as_bytes()).unwrap();
    symlink(root.join("trap"), path.join("1")).unwrap();
    assert!(new.snapshot().is_err());
    assert!(new.commit(&candidate).is_err());
    assert!(new.resolve(&candidate).is_err());
    fs::remove_file(path.join("identity")).unwrap();
    symlink(root.join("old/identity"), path.join("identity")).unwrap();
    assert!(Database::open(&path).is_err());
}

#[test]
fn delete_recreate_and_noop_still_advance() {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = Database::create(tmp.path().join("db")).unwrap();
    let mut snapshots = vec![db.snapshot().unwrap()];
    let mut receipts = Vec::new();
    for change in [Put(vec![], vec![]), Delete(vec![]), Delete(vec![]), Put(vec![], vec![])] {
        let base = snapshots.last().unwrap();
        let attempt = base.prepare([change]).unwrap();
        assert_eq!(db.commit(&attempt).unwrap(), Committed);
        snapshots.push(db.snapshot().unwrap());
        receipts.push(attempt);
    }
    for (i, view) in snapshots.iter().enumerate() {
        assert_eq!(view.get(&[]), matches!(i, 1 | 4).then_some(&[][..]));
        for old in &snapshots[..i] {
            assert_ne!(old.version(), view.version());
        }
    }
    for attempt in receipts {
        assert_eq!(db.commit(&attempt).unwrap(), Committed);
        assert_eq!(db.resolve(&attempt).unwrap(), Committed);
    }
    assert_eq!(db.snapshot().unwrap().version(), snapshots[4].version());
}

#[test]
fn simulated_late_link_after_death() {
    // This injects the namespace effect locally. It does not hold an RPC
    // at a real server. Only this fixture inspects private file names.
    for rival_first in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = root.join("db");
        let mut db = Database::create(&path).unwrap();
        let view = db.snapshot().unwrap();
        let late = view.prepare(balances(1, 0)).unwrap();
        let rival = view.prepare(balances(1, 0)).unwrap();
        fs::write(root.join("saved"), late.as_bytes()).unwrap();
        let mut writer = child(root, "retry", "sealed");
        wait_at(&mut writer, "sealed");
        let source = private_file(&path);
        kill(writer);
        assert_eq!(db.resolve(&late).unwrap(), Unknown);
        if rival_first {
            assert_eq!(db.commit(&rival).unwrap(), Committed);
        }
        let delivery = fs::hard_link(source, path.join("1"));
        if rival_first {
            assert_eq!(delivery.unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(db.resolve(&late).unwrap(), Conflict);
        } else {
            delivery.unwrap();
            assert_eq!(db.commit(&rival).unwrap(), Conflict);
            assert_eq!(db.resolve(&late).unwrap(), Committed);
        }
        assert_balances(&db.snapshot().unwrap(), 1, 0);
    }
}

#[test]
fn concurrent_identical_retransmissions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut db = Database::create(root.join("db")).unwrap();
    let proposal = db.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
    fs::write(root.join("saved"), proposal.as_bytes()).unwrap();
    let mut a = child(root, "retry", "sealed");
    let mut b = child(root, "retry", "sealed");
    wait_at(&mut a, "sealed");
    wait_at(&mut b, "sealed");
    resume(&mut a);
    resume(&mut b);
    finish(a);
    finish(b);
    assert_eq!(db.resolve(&proposal).unwrap(), Committed);
    assert_eq!(db.snapshot().unwrap().version().revision, 1);
}

// Substitute reported errors at the syscall boundaries of this handle
// only. Keep the real filesystem effects (including closing the fd).
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Fault {
    Sync,
    Close,
    Link,
    LinkAndRead,
    Directory,
}

impl Fault {
    pub(super) fn inject<T, E: From<rustix::io::Errno>>(
        self,
        fault: Option<Self>,
        result: Result<T, E>,
    ) -> Result<T, E> {
        use rustix::io::Errno;
        if fault == Some(self) || (self == Self::Link && fault == Some(Self::LinkAndRead)) {
            // Distinguish the read failure from the preceding link error.
            let error = if self == Self::LinkAndRead { Errno::STALE } else { Errno::IO };
            result.and(Err(error.into()))
        } else {
            result
        }
    }
}

fn private_file(path: &Path) -> PathBuf {
    let mut names = fs::read_dir(path)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with(".private-"));
    let only = names.next().unwrap();
    assert!(names.next().is_none());
    only
}

pub(super) fn write_prefix<'a>(file: &mut fs::File, bytes: &'a [u8]) -> std::io::Result<&'a [u8]> {
    if interested("partial") {
        file.write_all(&bytes[..bytes.len() / 2])?;
        pause("partial");
        return Err(std::io::Error::other("abandoned test preparation"));
    }
    if interested("chunk") {
        let (prefix, rest) = bytes.split_at(512 * 1024);
        file.write_all(prefix)?;
        file.sync_data()?;
        pause("chunk");
        return Ok(rest);
    }
    Ok(bytes)
}

#[test]
fn recovery_save_can_fail_before_or_after_the_name_appears() {
    for fault in [Fault::Sync, Fault::Close, Fault::Link] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("receipt");
        let mut db = Database::create(tmp.path().join("db")).unwrap();
        let attempt = db.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
        let error = super::storage::save_attempt(&path, attempt.as_bytes(), Some(fault)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(rustix::io::Errno::IO.raw_os_error()));
        assert_eq!(db.resolve(&attempt).unwrap(), Unknown);
        if fault == Fault::Link {
            let restored = Attempt::load(&path).unwrap();
            assert_eq!(restored.as_bytes(), attempt.as_bytes());
            assert_eq!(db.commit(&restored).unwrap(), Committed);
            assert_eq!(db.commit(&attempt).unwrap(), Committed);
            assert_eq!(db.snapshot().unwrap().version().revision(), 1);
        } else {
            assert_eq!(Attempt::load(&path).err().unwrap().kind(), std::io::ErrorKind::NotFound);
        }
    }
}

#[test]
fn seal_errors_abandon_the_private_inode() {
    use std::os::unix::fs::MetadataExt;
    for fault in [Fault::Sync, Fault::Close] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("db");
        let mut db = Database::create(&path).unwrap();
        let attempt = db.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
        db.directory.fault = Some(fault);
        let error = db.commit(&attempt).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(rustix::io::Errno::IO.raw_os_error()));
        assert!(!path.join("1").exists());
        assert_eq!(db.resolve(&attempt).unwrap(), Unknown);
        let source = private_file(&path);
        assert_eq!(fs::read(&source).unwrap(), attempt.as_bytes());
        let mut fresh = Database::reopen(&path, db.id()).unwrap();
        assert_eq!(fresh.commit(&attempt).unwrap(), Committed);
        assert_ne!(source.metadata().unwrap().ino(), path.join("1").metadata().unwrap().ino());
    }
}

#[test]
fn no_answer_or_snapshot_before_the_directory_is_synced() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("db");
    let mut db = Database::create(&path).unwrap();
    let attempt = db.snapshot().unwrap().prepare(balances(1, 0)).unwrap();
    db.directory.fault = Some(Fault::Directory);
    // The record is visible, but a power cut could still remove it.
    assert!(db.commit(&attempt).is_err());
    assert!(path.join("1").exists());
    assert!(db.resolve(&attempt).is_err());
    for _ in 0..2 {
        assert!(db.snapshot().is_err());
        assert!(db.snapshot_through(&attempt).is_err());
    }
    db.directory.fault = None;
    assert_eq!(db.snapshot().unwrap().version().revision(), 1);
    assert_eq!(db.resolve(&attempt).unwrap(), Committed);
    assert_eq!(db.commit(&attempt).unwrap(), Committed);
    // Without new records there is nothing more to sync.
    db.directory.fault = Some(Fault::Directory);
    assert_eq!(db.snapshot().unwrap().version().revision(), 1);
}

#[test]
fn skipping_records_keeps_positions_and_outcomes() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("db");
    let mut db = Database::create(&path).unwrap();
    let stale = db.snapshot().unwrap().prepare([super::Change::Put(b"late".to_vec(), vec![])]).unwrap();
    for key in [b"a", b"b", b"c"] {
        let next = db.snapshot().unwrap().prepare([super::Change::Put(key.to_vec(), vec![])]).unwrap();
        assert_eq!(db.commit(&next).unwrap(), Committed);
    }
    let mut later = Database::open(&path).unwrap().skip_to(2);
    let view = later.snapshot().unwrap();
    assert_eq!(view.version(), db.snapshot().unwrap().version());
    assert_eq!(view.iter().map(|(k, _)| k).collect::<Vec<_>>(), [b"c"]);
    assert_eq!(later.commit(&stale).unwrap(), Conflict);
    let next = view.prepare([super::Change::Delete(b"a".to_vec())]).unwrap();
    assert_eq!(later.commit(&next).unwrap(), Committed);
    assert_eq!(db.snapshot().unwrap().version().revision(), 4);
}

#[test]
fn link_takes_effect_despite_io_error() {
    for fault in [Fault::Link, Fault::LinkAndRead] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("db");
        let mut db = Database::create(&path).unwrap();
        let view = db.snapshot().unwrap();
        let attempt = view.prepare(balances(1, 0)).unwrap();
        let rival = view.prepare(balances(1, 0)).unwrap();
        let saved = attempt.as_bytes().to_vec();
        db.directory.fault = Some(fault);
        let result = db.commit(&attempt);
        if fault == Fault::Link {
            assert_eq!(result.unwrap(), Committed);
        } else {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(rustix::io::Errno::STALE.raw_os_error()));
        }
        drop(db);
        assert_eq!(fs::read(path.join("1")).unwrap(), saved);
        let restored = Attempt::from_bytes(&saved).unwrap();
        let mut fresh = Database::reopen(&path, restored.base().database()).unwrap();
        assert_eq!(fresh.resolve(&restored).unwrap(), Committed);
        assert_eq!(fresh.resolve(&rival).unwrap(), Conflict);
        assert_eq!(fresh.commit(&restored).unwrap(), Committed);
        assert_eq!(fresh.snapshot().unwrap().version().revision, 1);
        assert!(!path.join("2").exists());
    }
}

#[test]
fn inspect_validates_only_the_visible_prefix_independently_of_cached_reads() -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let mut db = Database::create(&path)?;
    let seed = db.snapshot()?.prepare(balances(1, 0))?;
    assert_eq!(db.commit(&seed)?, Committed);
    let remove = db.snapshot()?.prepare([Delete(vec![]), Put(b"A".to_vec(), vec![1])])?;
    assert_eq!(db.commit(&remove)?, Committed);
    let end = db.snapshot()?.version();
    let mut rows = vec![];
    assert_eq!(db.inspect(|r| rows.push((r.version.revision(), r.puts, r.deletes)))?, end);
    assert_eq!(rows, [(1, 2, 0), (2, 1, 1)]);
    db.directory.hidden = Some("1".into());
    assert_eq!(db.inspect(|_| panic!("gap"))?.revision(), 0);
    assert_eq!(db.snapshot()?.version(), end);
    db.directory.hidden = None;
    fs::write(path.join("1"), remove.as_bytes())?;
    assert!(db.inspect(|_| panic!("wrong position")).is_err());
    Ok(())
}

#[test]
fn external_paths_reject_reserved_names_and_visible_databases() -> std::io::Result<()> {
    use super::check_external_path;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    for name in ["1", "012", "identity", "Identity", ".private-x"] {
        assert!(check_external_path(root.join(name)).is_err());
    }
    check_external_path(root.join("safe.attempt"))?;
    Database::create(root.join("store"))?;
    std::os::unix::fs::symlink(root.join("store"), root.join("alias"))?;
    assert!(check_external_path(root.join("alias/nested")).is_err());
    Ok(())
}

#[test]
fn restored_batch_can_be_inspected_before_submission() {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = Database::create(tmp.path().join("db")).unwrap();
    let attempt = db.snapshot().unwrap().prepare([Delete(vec![3]), Put(vec![0], vec![1])]).unwrap();
    let copy = Attempt::from_bytes(attempt.as_bytes()).unwrap();
    assert!(matches!(copy.changes().unwrap().as_slice(),
        [Put(k, v), Delete(d)] if k == &[0] && v == &[1] && d == &[3]));
    assert_eq!(db.resolve(&copy).unwrap(), Unknown);
}
