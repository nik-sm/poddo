use std::{
    env, fs,
    io::{self, BufRead, BufReader, Write},
    process::{Command, Stdio},
};

use podly_db::Change;

use super::*;

#[test]
fn child() {
    if env::var_os("SCHEDULER_CHILD").is_none() {
        return;
    }
    let id = serde_json::from_str(&env::var("DB_ID").unwrap()).unwrap();
    let mut client = reopen(&env::current_dir().unwrap(), id);
    let p = prepare(&mut client, &Authorize(path("x", "a")));
    let _reply = client.commit(&p).unwrap();
    println!("sent");
    io::stdout().flush().unwrap();
    let _ = io::stdin().read_line(&mut String::new());
}

#[test]
fn an_issuer_killed_before_it_reports_leaves_a_clear_answer() {
    let (root, id, mut c) = database();
    seed(&mut c, [Register(worker("a")), Submit(job("x")), Claim(path("x", "a"))]);
    let mut issuer = Command::new(env::current_exe().unwrap())
        .current_dir(root.path())
        .env("SCHEDULER_CHILD", "1")
        .env("DB_ID", serde_json::to_string(&id).unwrap())
        .args(["--exact", "recovery::child", "--nocapture"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(issuer.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("sent") {
        assert_ne!(lines.read_line(&mut line).unwrap(), 0);
    }
    issuer.kill().unwrap();
    assert!(!issuer.wait().unwrap().success());
    let permit = Authorize(path("x", "a"));
    let mut next = reopen(root.path(), id);
    assert!(matches!(next.plan(&permit).unwrap(), Plan::Observed(Recorded)));
    seed(&mut c, [Retire(retire("a")), Register(Registration { after: Some("a".into()), ..worker("b") })]);
    // Still true after a replacement, and never a reason to start again.
    assert!(matches!(next.plan(&permit).unwrap(), Plan::Observed(Recorded)));
    let (version, state) = next.snapshot().unwrap();
    assert_eq!((version.revision(), &state.tasks()["x"].result), (6, &Some(Terminal::Crashed)));
}

#[test]
fn a_pending_permit_cannot_revive_a_discarded_continuation() {
    for delayed_wins in [false, true] {
        let (_root, _, mut c) = database();
        seed(&mut c, [Register(worker("a")), Submit(job("x")), Claim(path("x", "a"))]);
        let pending = prepare(&mut c, &Authorize(path("x", "a")));
        let failure = Publish(Publication { status: Status::Failed, started: false, ..finished("x", "a") });
        let proposed = prepare(&mut c, &failure);
        if delayed_wins {
            assert_eq!(c.commit(&pending).unwrap(), Outcome::Committed);
            assert_eq!(c.commit(&proposed).unwrap(), Outcome::Conflict);
            apply(&mut c, &failure);
        } else {
            assert_eq!(c.commit(&proposed).unwrap(), Outcome::Committed);
            assert_eq!(c.commit(&pending).unwrap(), Outcome::Conflict);
        }
        let (_, state) = c.snapshot().unwrap();
        let t = &state.tasks()["x"];
        assert_eq!(t.authorized, delayed_wins);
        assert_eq!(state.evaluate(&failure).unwrap(), Recorded);
        assert_eq!(state.evaluate(&Publish(finished("x", "a"))).unwrap(), Excluded);
    }
}

#[test]
fn lost_contact_with_one_owner_does_not_block_others() {
    let (root, id, mut c) = database();
    seed(
        &mut c,
        [
            Register(worker("a")),
            Register(Registration { name: "elm".into(), ..worker("b") }),
            Submit(Submission { exclusive: true, ..job("x") }),
            Claim(path("x", "a")),
            Authorize(path("x", "a")),
            Submit(job("y")),
        ],
    );
    let pending = prepare(&mut c, &Publish(finished("x", "a")));
    let mut peer = reopen(root.path(), id);
    assert_eq!(peer.snapshot().unwrap().1.evaluate(&Claim(path("y", "a"))).unwrap(), Wait);
    // Interrupt access and let the call fail. Restore the same database.
    let data = root.path().join("data");
    let hidden = root.path().join("hidden");
    fs::rename(&data, &hidden).unwrap();
    assert!(c.commit(&pending).is_err());
    fs::rename(hidden, &data).unwrap();
    seed(&mut peer, [Claim(path("y", "b")), Authorize(path("y", "b")), Publish(finished("y", "b"))]);
    assert_eq!(peer.snapshot().unwrap().1.tasks()["x"].result, None);
    assert_eq!(c.commit(&pending).unwrap(), Outcome::Conflict);
    apply(&mut c, &Publish(finished("x", "a")));
    assert_eq!(peer.snapshot().unwrap().1.tasks().values().filter(|t| t.result.is_some()).count(), 2);
}

#[test]
fn reject_incomplete_unrelated_and_incompatible_records() {
    let (root, id, mut c) = database();
    let pending = prepare(&mut c, &Register(worker("a")));
    let Change::Put(k, good) = pending.attempt().changes().unwrap().remove(0) else { panic!() };
    // Preserve the field order so the malformed facts reach semantic validation.
    let canonical = std::str::from_utf8(&good).unwrap();
    let zero = canonical.replace(r#""cpus":3"#, r#""cpus":0"#);
    let devices = canonical.replace(r#""devices":[]"#, r#""devices":[2]"#);
    for (change, error) in [
        (Change::Put(k.clone(), vec![255]), "invalid scheduler record"),
        (Change::Put(b"scheduler/2/1".to_vec(), good.clone()), "missing scheduler decision"),
        (Change::Put(k.clone(), zero.into_bytes()), "invalid registration"),
        (Change::Put(k.clone(), devices.into_bytes()), "illegal scheduler decision at 1"),
        (Change::Put(k.clone(), [good.as_slice(), b" "].concat()), "noncanonical scheduler record"),
        (Change::Delete(k.clone()), "incompatible scheduler map"),
    ] {
        let (tmp, id, _) = database();
        let mut db = Database::reopen(tmp.path().join("data"), id).unwrap();
        let p = db.snapshot().unwrap().prepare([change]).unwrap();
        assert_eq!(db.commit(&p).unwrap(), Outcome::Committed);
        assert_eq!(Client::new(db).snapshot().unwrap_err().to_string(), error);
    }
    // Syntactically valid, but the registered execution cannot win twice.
    assert_eq!(c.commit(&pending).unwrap(), Outcome::Committed);
    let mut db = Database::reopen(root.path().join("data"), id).unwrap();
    let illegal = db.snapshot().unwrap().prepare([Change::Put(b"scheduler/1/2".to_vec(), good)]).unwrap();
    assert_eq!(db.commit(&illegal).unwrap(), Outcome::Committed);
    assert!(c.snapshot().is_err());
    assert!(c.snapshot().is_err());
    assert!(reopen(root.path(), id).snapshot().is_err());
}
