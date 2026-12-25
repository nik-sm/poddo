//! Disposable fixture driver for the local, two-host and VM share probes.
use std::{
    env, fs,
    io::{self, Write},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use podly_db::{
    Attempt, Change, Database,
    Outcome::{self, *},
    Snapshot,
};

fn gate() {
    println!("ready");
    io::stdout().flush().unwrap();
    let mut line = String::new();
    io::stdin().read_line(&mut line).unwrap();
    assert_eq!(line, "go\n");
}

// A deadline fails the measurement. It never supplies a decision.
fn poll<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(result) = f() {
            return result;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "visibility deadline, outcome unknown");
        thread::sleep(Duration::from_millis(5));
    }
}

// Retry negative lookups only. A later good read must never hide a
// rejected database identity, a malformed record or a hard I/O error.
fn wait_for_file<T>(mut read: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    poll(|| match read() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        result => Some(result),
    })
}

fn submit(db: &mut Database, attempt: &Attempt) -> (Outcome, usize) {
    let mut unknown = 0;
    let result = poll(|| match db.commit(attempt).unwrap() {
        Unknown => {
            unknown += 1;
            None
        }
        decision => Some(decision),
    });
    (result, unknown)
}

fn pair(a: u8, b: u8) -> [Change; 2] {
    [Change::Put(vec![0], vec![a]), Change::Put(vec![1], vec![b])]
}

fn balances(db: &mut Database, a: u8, b: u8) -> Snapshot {
    poll(|| {
        let view = db.snapshot().unwrap();
        if view.iter().len() == 0 {
            return None;
        }
        assert_eq!(view.iter().len(), 2);
        let left = view.get(&[0]).unwrap();
        let right = view.get(&[1]).unwrap();
        assert!((left == [1] && right == [0]) || (left == [0] && right == [1]));
        (left == [a] && right == [b]).then_some(view)
    })
}

// Fixture check after writers have stopped. A map alone cannot detect
// an extra commit that sets a key to its existing value. The VM lab
// repeats this check on the authority to avoid stale client negatives.
fn check_positions(root: &Path, expected: u32) -> io::Result<()> {
    let path = root.join("db");
    let last = fs::metadata(path.join(expected.to_string()))?;
    if !last.is_file() || path.join((expected + 1).to_string()).try_exists()? {
        return Err(io::Error::other(format!("expected exactly {expected} selected positions")));
    }
    Ok(())
}

fn check_large(root: &Path, db: &mut Database, saved: &Attempt) -> io::Result<()> {
    check_positions(root, 1)?;
    assert_eq!(db.resolve(saved)?, Committed);
    let view = db.snapshot_through(saved)?.expect("missing large selection");
    assert_eq!(view.iter().len(), 1);
    assert_eq!(view.get(&[2]).unwrap(), vec![0x5a; 1024 * 1024]);
    Ok(())
}

fn transfer(root: &Path, db: &mut Database, role: &str) {
    let load = |name: &str| wait_for_file(|| Attempt::load(root.join(name))).unwrap();
    match role {
        "seed" => {
            let attempt = db.snapshot().unwrap().prepare(pair(1, 0)).unwrap();
            assert_eq!(submit(db, &attempt).0, Committed);
        }
        "large" => {
            let attempt = db.snapshot().unwrap().prepare([Change::Put(vec![2], vec![0x5a; 1024 * 1024])]).unwrap();
            attempt.save(root.join("saved")).unwrap();
        }
        "recover-large" | "check-large" => {
            let saved = load("saved");
            if role == "recover-large" {
                assert_eq!(submit(db, &saved).0, Committed);
            }
            check_large(root, db, &saved).unwrap();
        }
        "first" | "second" => {
            let attempt = balances(db, 1, 0).prepare(pair(0, 1)).unwrap();
            attempt.save(root.join(role)).unwrap();
            gate();
            let result = submit(db, &attempt).0;
            if role == "first" {
                assert_eq!(result, Committed);
                // Discard the answer after the library read-back. No client cleanup.
                std::process::exit(42);
            }
            assert_eq!(result, Conflict);
        }
        "reverse" => {
            let attempt = balances(db, 0, 1).prepare(pair(1, 0)).unwrap();
            assert_eq!(submit(db, &attempt).0, Committed);
        }
        "recover" | "check-transfer" => {
            let first = load("first");
            let second = load("second");
            for (attempt, expected) in [(&first, Committed), (&second, Conflict)] {
                let decision = poll(|| match db.resolve(attempt).unwrap() {
                    Unknown => None,
                    known => Some(known),
                });
                assert_eq!(decision, expected);
                if role == "recover" {
                    assert_eq!(submit(db, attempt).0, expected);
                }
            }
            // Include the contested position before looking for reversal.
            poll(|| db.snapshot_through(&second).unwrap());
            balances(db, 1, 0);
            check_positions(root, 3).unwrap();
        }
        _ => panic!("invalid transfer role"),
    }
}

fn entry(worker: u32, i: u32) -> (Vec<u8>, Vec<u8>) {
    let key = [worker.to_be_bytes(), i.to_be_bytes()].concat();
    let mut value = key.clone();
    value.resize(411, 0xab);
    (key, value)
}

fn write(db: &mut Database, worker: u32, count: u32, pause: u32) {
    let mut rows = Vec::new();
    gate();
    for i in 0..count {
        let start = Instant::now();
        let mut conflicts = 0;
        let mut unknown = 0;
        let mut read_time = Duration::ZERO;
        let mut previous = None;
        loop {
            let reading = Instant::now();
            let view = poll(|| {
                let v = db.snapshot().unwrap();
                (Some(v.version()) != previous).then_some(v)
            });
            read_time += reading.elapsed();
            let (key, value) = entry(worker, i);
            assert!(view.get(&key).is_none());
            let attempt = view.prepare([Change::Put(key, value)]).unwrap();
            assert_eq!(attempt.as_bytes().len(), 512);
            let (decision, misses) = submit(db, &attempt);
            unknown += misses;
            if decision == Committed {
                break;
            }
            assert_eq!(decision, Conflict);
            conflicts += 1;
            previous = Some(view.version());
        }
        rows.push((start.elapsed().as_micros(), read_time.as_micros(), conflicts, unknown));
        thread::sleep(Duration::from_millis(pause.into()));
    }
    for (latency, read, conflicts, unknown) in rows {
        println!("{latency} {read} {conflicts} {unknown}");
    }
}

fn main() {
    let args: Vec<_> = env::args().collect();
    let root = Path::new(&args[1]);
    let role = args[2].as_str();
    if role == "exclusive" {
        // Distinguish an actual O_EXCL race from shell noclobber behavior.
        match fs::File::create_new(root) {
            Ok(mut file) => {
                writeln!(file, "{}", args[3]).unwrap();
                file.sync_all().unwrap();
                println!("created");
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => println!("exists"),
            Err(e) => panic!("exclusive creation failed: {e}"),
        }
        return;
    }
    let path = root.join("db");
    if role == "init" {
        fs::create_dir(root).unwrap();
        let db = Database::create(path).unwrap();
        println!("{}", u128::from_be_bytes(db.id()));
        return;
    }
    let id = args[3].parse::<u128>().unwrap().to_be_bytes();
    let start = Instant::now();
    let mut db = wait_for_file(|| Database::reopen(&path, id)).unwrap();
    let open = start.elapsed().as_micros();
    let number = |i: usize| args[i].parse::<u32>().unwrap();
    match role {
        "write" => write(&mut db, number(4), number(5), number(6)),
        "check" => {
            let (workers, count) = (number(4), number(5));
            let view = poll(|| {
                let v = db.snapshot().unwrap();
                let size = v.iter().len();
                (size >= (workers * count) as usize).then_some(v)
            });
            let replay = start.elapsed().as_micros();
            check_positions(root, workers * count).unwrap();
            assert_eq!(view.iter().len(), (workers * count) as usize);
            for worker in 0..workers {
                for i in 0..count {
                    let (key, value) = entry(worker, i);
                    assert_eq!(view.get(&key), Some(value.as_slice()));
                }
            }
            println!("{open} {replay}");
        }
        _ => transfer(root, &mut db, role),
    }
}

#[test]
fn restart_check_cannot_repair_a_missing_selection() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let path = root.join("db");
    let mut db = Database::create(&path)?;
    transfer(root, &mut db, "large");
    transfer(root, &mut db, "recover-large");
    let saved = Attempt::load(root.join("saved"))?;
    fs::rename(path.join("1"), root.join("removed"))?;
    let mut restarted = Database::reopen(&path, db.id())?;
    assert_eq!(check_large(root, &mut restarted, &saved).unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(restarted.resolve(&saved)?, Unknown);
    Ok(())
}

#[test]
fn extra_commit_with_identical_contents_fails_the_workload_check() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let mut db = Database::create(root.join("db"))?;
    for _ in 0..2 {
        let (key, value) = entry(0, 0);
        let attempt = db.snapshot()?.prepare([Change::Put(key, value)])?;
        assert_eq!(db.commit(&attempt)?, Committed);
    }
    assert_eq!(db.snapshot()?.iter().len(), 1);
    assert!(check_positions(root, 1).is_err());
    check_positions(root, 2)
}

#[test]
fn visibility_retry_preserves_errors() {
    use io::ErrorKind::{InvalidData, NotFound, PermissionDenied};
    for kind in [NotFound, InvalidData, PermissionDenied] {
        let mut first = Some(kind);
        let result = wait_for_file(|| match first.take() {
            Some(error) => Err(io::Error::from(error)),
            None => Ok(()),
        });
        if kind == NotFound {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().kind(), kind);
        }
    }
}
