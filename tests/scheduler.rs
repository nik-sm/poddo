//! Logical decisions only. No runtime, scripts, Podman or network.
use std::{collections::BTreeSet, path::Path};

use podly::scheduler::{Request::*, Verdict::*, *};
use podly_db::{Database, DatabaseId, Outcome};
use tempfile::{TempDir, tempdir};

fn worker(e: &str) -> Registration {
    Registration {
        name: "oak".into(),
        execution: e.into(),
        binding: format!("host-{e}"),
        after: None,
        cpus: 3,
        ram_gb: 3,
        scratch_gb: Some(3),
        devices: BTreeSet::from([2, 5]),
        tags: BTreeSet::from(["fast".into()]),
        nested: true,
        data: true,
    }
}

fn job(j: &str) -> Submission {
    Submission {
        id: TaskId { task: j.into(), submission: "1".into() },
        bundle: format!("input-{j}"),
        pin: None,
        tags: BTreeSet::new(),
        data: false,
        nested: false,
        exclusive: false,
        cpus: 1,
        ram_gb: 1,
        disk_gb: 1,
        gpus: 0,
    }
}

fn path(j: &str, e: &str) -> podly::scheduler::Claim {
    podly::scheduler::Claim { id: job(j).id, execution: e.into(), nonce: format!("path-{j}-{e}") }
}

fn finished(j: &str, e: &str) -> Publication {
    Publication {
        claim: path(j, e),
        status: Status::Succeeded,
        started: true,
        selection: format!("sealed-{j}"),
        delivery_complete: true,
    }
}

fn retire(e: &str) -> Retirement {
    Retirement { execution: e.into(), binding: worker(e).binding }
}

fn database() -> (TempDir, DatabaseId, Client) {
    let dir = tempdir().unwrap();
    let db = Database::create(dir.path().join("data")).unwrap();
    (dir, db.id(), Client::new(db))
}

fn reopen(root: &Path, id: DatabaseId) -> Client {
    Client::new(Database::reopen(root.join("data"), id).unwrap())
}

fn prepare(c: &mut Client, r: &Request) -> Pending {
    let Plan::Pending(p) = c.plan(r).unwrap() else { panic!("expected pending {r:?}") };
    p
}

fn apply(c: &mut Client, r: &Request) {
    let p = prepare(c, r);
    assert_eq!(c.commit(&p).unwrap(), Outcome::Committed);
}

fn seed(c: &mut Client, requests: impl IntoIterator<Item = Request>) {
    for r in requests {
        apply(c, &r);
    }
}

fn ready(state: &mut State, req: Request) {
    assert!(matches!(state.apply(&req).unwrap(), Ready(_)), "{req:?}");
}

fn projection(state: &State) -> Vec<u64> {
    let owner = state.last("oak").filter(|w| !w.retired).map_or(0, |w| w.registration.execution.parse().unwrap());
    let first = &state.workers()["1"];
    let mut row = vec![owner, first.stopped.into(), first.retired.into()];
    for j in ["1", "2", "3", "4"] {
        let Some(t) = state.tasks().get(j) else {
            row.extend([0; 6]);
            continue;
        };
        row.extend([
            t.submission.id.submission.parse().unwrap(),
            t.claim.as_ref().map_or(0, |c| c.execution.parse().unwrap()),
            t.authorized.into(),
            t.canceled.into(),
            match &t.result {
                None => 0,
                Some(Terminal::Published(p)) if p.status == Status::Succeeded => 1,
                Some(Terminal::Published(p)) if p.started => 6,
                Some(Terminal::Published(_)) => 2,
                Some(Terminal::CanceledQueued) => 3,
                Some(Terminal::Crashed) => 4,
            },
            u64::from(t.devices.first().copied().unwrap_or_default()),
        ]);
    }
    row
}

#[test]
fn replay_tlc_observations_in_memory_and_on_disk() {
    let (root, id, mut client) = database();
    let mut state = State::default();
    let mut version = 0;
    for line in include_str!("scheduler/trace.jsonl").lines() {
        let row: Vec<serde_json::Value> = serde_json::from_str(line).unwrap();
        let e = row[1].to_string();
        let j = row[2].to_string();
        let arg = row[3].as_u64().unwrap();
        let mut target = path(&j, &e);
        target.id.submission = arg.to_string();
        let req = match row[0].as_str().unwrap() {
            "Register" => Register(Registration { after: (arg != 0).then(|| arg.to_string()), ..worker(&e) }),
            "Submit" => {
                let mut s = job(&j);
                s.id = target.id;
                s.gpus = 1;
                Submit(s)
            }
            "Claim" => Claim(target),
            "Authorize" => Authorize(path(&j, &e)),
            "Cancel" => Cancel(target.id),
            "Stop" => Stop(e),
            "Retire" => Retire(retire(&e)),
            "Publish" => {
                let mut p = finished(&j, &e);
                if matches!(arg, 2 | 6) {
                    p.status = Status::Failed;
                    p.started = arg == 6;
                    p.delivery_complete = false;
                }
                Publish(p)
            }
            _ => panic!("unknown trace command"),
        };
        let gpu = u32::try_from(row[5].as_u64().unwrap()).unwrap();
        let expected = match row[4].as_str().unwrap() {
            "Ready" => Ready(if gpu == 0 { BTreeSet::new() } else { BTreeSet::from([gpu]) }),
            "Wait" => Wait,
            "Excluded" => Excluded,
            "Recorded" => Recorded,
            _ => panic!("unknown model verdict"),
        };
        assert_eq!(state.apply(&req).unwrap(), expected, "{line}");
        match client.plan(&req).unwrap() {
            Plan::Pending(p) => {
                assert!(matches!(expected, Ready(_)));
                assert_eq!(client.commit(&p).unwrap(), Outcome::Committed);
                version += 1;
            }
            Plan::Observed(v) => assert_eq!(v, expected),
        }
        let (v, s) = client.snapshot().unwrap();
        assert_eq!(v.revision(), version);
        assert_eq!(s, &state);
        assert_eq!(projection(s), row[6..].iter().map(|x| x.as_u64().unwrap()).collect::<Vec<_>>(), "{line}");
        assert_eq!(reopen(root.path(), id).snapshot().unwrap().1, s);
    }
    assert_eq!(version, 18);
}

#[test]
fn resource_vectors_devices_and_capabilities() {
    let mut s = State::default();
    ready(&mut s, Register(worker("a")));
    let mut x = job("x");
    x.pin = Some("oak".into());
    x.tags.insert("fast".into());
    x.nested = true;
    x.data = true;
    x.gpus = 1;
    x.ram_gb = 2;
    ready(&mut s, Submit(x));
    ready(&mut s, Claim(path("x", "a")));
    assert_eq!(s.tasks()["x"].devices, BTreeSet::from([2]));
    for (name, request, expected) in [
        ("pin", Submission { pin: Some("elm".into()), ..job("pin") }, Excluded),
        ("tag", Submission { tags: BTreeSet::from(["slow".into()]), ..job("tag") }, Excluded),
        ("gpu", Submission { gpus: 2, ..job("gpu") }, Wait),
        ("cpu", Submission { cpus: 3, ..job("cpu") }, Wait),
        ("ram", Submission { ram_gb: 2, ..job("ram") }, Wait),
        ("disk", Submission { disk_gb: 3, ..job("disk") }, Wait),
        ("nested", Submission { nested: true, ..job("nested") }, Wait),
        ("alone", Submission { exclusive: true, ..job("alone") }, Wait),
    ] {
        ready(&mut s, Submit(request));
        assert_eq!(s.evaluate(&Claim(path(name, "a"))).unwrap(), expected);
    }
    ready(&mut s, Submit(Submission { gpus: 1, ..job("y") }));
    ready(&mut s, Claim(path("y", "a")));
    assert_eq!(s.tasks()["y"].devices, BTreeSet::from([5]));
    ready(&mut s, Retire(retire("a")));
    ready(&mut s, Register(Registration { nested: false, data: false, after: Some("a".into()), ..worker("b") }));
    ready(&mut s, Submit(Submission { data: true, ..job("data") }));
    for j in ["nested", "data"] {
        assert_eq!(s.evaluate(&Claim(path(j, "b"))).unwrap(), Excluded);
    }
    ready(&mut s, Claim(path("alone", "b")));
    assert_eq!(s.evaluate(&Claim(path("gpu", "b"))).unwrap(), Wait);
}

#[test]
fn finished_and_crashed_jobs_free_their_worker() {
    let mut s = State::default();
    ready(&mut s, Register(worker("1")));
    let full = |j: &str| Submission { cpus: 3, ram_gb: 3, disk_gb: 3, gpus: 2, ..job(j) };
    for j in ["1", "2", "3"] {
        ready(&mut s, Submit(full(j)));
    }
    ready(&mut s, Claim(path("1", "1")));
    assert_eq!(s.evaluate(&Claim(path("2", "1"))).unwrap(), Wait);
    ready(&mut s, Authorize(path("1", "1")));
    ready(&mut s, Publish(finished("1", "1")));
    ready(&mut s, Claim(path("2", "1")));
    ready(&mut s, Retire(retire("1")));
    assert_eq!(s.tasks()["1"].result, Some(Terminal::Published(finished("1", "1"))));
    assert_eq!(s.tasks()["2"].result, Some(Terminal::Crashed));
    ready(&mut s, Register(Registration { after: Some("1".into()), ..worker("2") }));
    ready(&mut s, Claim(path("3", "2")));
    assert!(s.tasks()["3"].result.is_none());
}

#[test]
fn delayed_registration_and_duplicate_grants_never_transfer_authority() {
    let (_root, _, mut c) = database();
    let first = Register(worker("a"));
    let next = Register(Registration { after: Some("a".into()), ..worker("b") });
    seed(&mut c, [first.clone()]);
    let mut old = State::default();
    ready(&mut old, first.clone());
    let later = Register(Registration { after: Some("b".into()), ..worker("c") });
    assert_eq!(old.evaluate(&later).unwrap(), Wait);
    assert_eq!(old.evaluate(&next).unwrap(), Wait);
    seed(&mut c, [Retire(retire("a")), next, Retire(retire("b"))]);
    let (_, state) = c.snapshot().unwrap();
    assert_eq!(state.evaluate(&first).unwrap(), Recorded);
    assert_eq!(state.evaluate(&Register(worker("c"))).unwrap(), Excluded);
    assert_eq!(state.evaluate(&Register(Registration { after: Some("a".into()), ..worker("c") })).unwrap(), Excluded);
    assert_eq!(state.evaluate(&Register(Registration { name: "elm".into(), ..worker("a") })).unwrap(), Excluded);
    let relabeled = Registration { binding: "host-a".into(), after: Some("b".into()), ..worker("c") };
    assert_eq!(state.evaluate(&Register(relabeled)).unwrap(), Excluded);
    apply(&mut c, &later);
    let (_, state) = c.snapshot().unwrap();
    assert_eq!(state.last("oak").unwrap().registration.execution, "c");
    assert_eq!(state.evaluate(&Retire(retire("a"))).unwrap(), Recorded);
    assert_eq!(state.evaluate(&Stop("b".into())).unwrap(), Excluded);
}

#[test]
fn even_maximum_claim_identifiers_leave_space_for_publication() {
    let (_root, _, mut c) = database();
    let e = "e".repeat(4096);
    let j = "j".repeat(4096);
    seed(&mut c, [Register(worker("a")), Submit(job("x"))]);
    // An oversized claim can otherwise fit while a later Authorize or
    // Publish carrying its identity would exceed the Podly DB record limit.
    let mut claim = path("x", "a");
    claim.nonce = "q".repeat(16_777_085);
    assert!(c.plan(&Claim(claim)).is_err());
    let mut r = worker("b");
    r.name = "elm".into();
    r.execution = e.clone();
    let mut s = job("y");
    s.id.task = j.clone();
    s.id.submission = "s".repeat(4096);
    let mut p = finished("y", "b");
    p.claim.id = s.id.clone();
    p.claim.execution = e;
    p.claim.nonce = "\u{1}".repeat(4096);
    p.selection = "f".repeat(4096);
    seed(&mut c, [Register(r), Submit(s), Claim(p.claim.clone()), Authorize(p.claim.clone()), Publish(p)]);
    assert!(c.snapshot().unwrap().1.tasks()[&j].result.is_some());
}

#[test]
fn a_request_can_lose_many_times_before_it_wins() {
    let (root, id, mut c) = database();
    let mut rival = reopen(root.path(), id);
    let r = Submit(job("contested"));
    for i in 0..32 {
        let p = prepare(&mut c, &r);
        apply(&mut rival, &Submit(job(&format!("other-{i}"))));
        assert_eq!(c.commit(&p).unwrap(), Outcome::Conflict);
    }
    apply(&mut c, &r);
    assert_eq!(c.snapshot().unwrap().0.revision(), 33);
}

#[path = "scheduler/races.rs"]
mod races;

#[path = "scheduler/recovery.rs"]
mod recovery;

#[test]
fn frozen_evidence_and_identity_are_required() {
    let (_root, _, mut c) = database();
    seed(&mut c, [Register(worker("a")), Submit(job("t")), Claim(path("t", "a"))]);
    let p = finished("t", "a");
    let r = retire("a");
    for invalid in [
        Publish(Publication { started: false, ..p.clone() }),
        Publish(Publication { selection: String::new(), ..p.clone() }),
        Publish(Publication { delivery_complete: false, ..p.clone() }),
    ] {
        assert!(c.plan(&invalid).is_err());
        assert_eq!(c.snapshot().unwrap().0.revision(), 3);
    }
    let forged = podly::scheduler::Claim { nonce: "other".into(), ..p.claim.clone() };
    let (_, s) = c.snapshot().unwrap();
    assert_eq!(s.evaluate(&Publish(p.clone())).unwrap(), Wait);
    assert_eq!(s.evaluate(&Claim(forged.clone())).unwrap(), Excluded);
    assert_eq!(s.evaluate(&Authorize(forged.clone())).unwrap(), Excluded);
    assert_eq!(s.evaluate(&Publish(Publication { claim: forged, ..p.clone() })).unwrap(), Excluded);
    assert_eq!(s.evaluate(&Retire(Retirement { binding: "other".into(), ..r })).unwrap(), Excluded);
    let permission = Authorize(p.claim.clone());
    seed(&mut c, [permission.clone(), Cancel(p.claim.id.clone()), Stop("a".into()), Publish(p.clone())]);
    let (_, s) = c.snapshot().unwrap();
    assert_eq!(s.evaluate(&permission).unwrap(), Recorded);
    assert_eq!(s.evaluate(&Publish(Publication { selection: "different".into(), ..p })).unwrap(), Excluded);
}

#[test]
fn historical_answers_survive_arbitrary_later_commands() {
    let mut requests = Vec::new();
    for e in ["a", "b", "c"] {
        for after in [None, Some("a".into()), Some("b".into())] {
            if after.as_deref() != Some(e) {
                requests.push(Register(Registration { after, ..worker(e) }));
            }
        }
        requests.extend([Stop(e.into()), Retire(retire(e))]);
        for j in ["x", "y"] {
            requests.extend([
                Submit(job(j)),
                Cancel(job(j).id),
                Claim(path(j, e)),
                Authorize(path(j, e)),
                Publish(finished(j, e)),
            ]);
        }
    }
    let mut rival = job("x");
    rival.id.submission = "2".into();
    requests.extend([Cancel(rival.id.clone()), Submit(rival)]);
    let mut rng = fastrand::Rng::with_seed(327);
    for _ in 0..300 {
        let mut state = State::default();
        let mut previous = vec![Wait; requests.len()];
        loop {
            let mut legal = Vec::new();
            for (old, r) in previous.iter_mut().zip(&requests) {
                let next = state.evaluate(r).unwrap();
                if matches!(old, Recorded | Excluded) {
                    assert_eq!(*old, next, "{r:?}");
                }
                if matches!(next, Ready(_)) {
                    legal.push(r);
                }
                *old = next;
            }
            if legal.is_empty() {
                break;
            }
            let r = legal[rng.usize(..legal.len())];
            assert!(matches!(state.apply(r).unwrap(), Ready(_)));
            assert_eq!(state.evaluate(r).unwrap(), Recorded);
        }
    }
}

#[test]
fn reject_malformed_references_before_waiting_for_history() {
    let (_root, _, mut client) = database();
    let mut malformed = finished("x", "a");
    malformed.claim.nonce = "n".repeat(4097);
    for request in [
        Cancel(job("").id),
        Claim(path("x\0", "a")),
        Authorize(path("x", "  ")),
        Publish(malformed),
        Stop(String::new()),
        Retire(Retirement { binding: String::new(), ..retire("a") }),
        Retire(retire("")),
    ] {
        assert!(State::default().evaluate(&request).is_err(), "{request:?}");
        assert!(client.plan(&request).is_err());
    }
}

#[test]
fn stopped_or_retired_workers_can_never_obtain_missing_claims() {
    for close in [Stop("a".into()), Retire(retire("a"))] {
        let (_root, _, mut client) = database();
        let claim = Claim(path("held", "a"));
        let prelaunch = |j| Publish(Publication { started: false, status: Status::Failed, ..finished(j, "a") });
        seed(&mut client, [Register(worker("a")), Submit(job("held")), claim.clone(), Submit(job("queued"))]);
        assert_eq!(client.snapshot().unwrap().1.evaluate(&prelaunch("queued")).unwrap(), Wait);
        apply(&mut client, &close);
        let (_, s) = client.snapshot().unwrap();
        assert_eq!(s.evaluate(&claim).unwrap(), Recorded);
        for j in ["queued", "missing"] {
            for request in [Claim(path(j, "a")), Authorize(path(j, "a")), prelaunch(j)] {
                assert_eq!(s.evaluate(&request).unwrap(), Excluded, "{request:?}");
            }
        }
        if matches!(close, Stop(_)) {
            apply(&mut client, &prelaunch("held"));
        } else {
            assert_eq!(s.evaluate(&prelaunch("held")).unwrap(), Excluded);
        }
    }
}

#[test]
fn maximum_budgets_and_partial_delivery_on_timeout() {
    for scratch_gb in [None, Some(u64::MAX)] {
        let (_root, _, mut client) = database();
        let worker = Registration { cpus: u32::MAX, ram_gb: u64::MAX, scratch_gb, ..worker("a") };
        let large = Submission {
            cpus: u32::MAX - 1,
            ram_gb: u64::MAX - 1,
            disk_gb: u64::MAX - 1,
            gpus: 2,
            nested: true,
            ..job("large")
        };
        seed(&mut client, [Register(worker), Submit(large), Claim(path("large", "a")), Authorize(path("large", "a"))]);
        let mut waiting = Vec::new();
        for job in [
            Submission { cpus: 2, ..job("cpu") },
            Submission { ram_gb: 2, ..job("ram") },
            Submission { disk_gb: 2, ..job("disk") },
            Submission { gpus: 2, nested: true, ..job("next") },
        ] {
            let req = Claim(path(&job.id.task, "a"));
            apply(&mut client, &Submit(job));
            assert_eq!(client.snapshot().unwrap().1.evaluate(&req).unwrap(), Wait);
            waiting.push(req);
        }
        let timeout =
            Publish(Publication { status: Status::TimedOut, delivery_complete: false, ..finished("large", "a") });
        apply(&mut client, &timeout);
        let (_, state) = client.snapshot().unwrap();
        assert_eq!(state.evaluate(&timeout).unwrap(), Recorded);
        for req in waiting {
            assert!(matches!(state.evaluate(&req).unwrap(), Ready(_)));
        }
        apply(&mut client, &Claim(path("next", "a")));
        assert_eq!(client.snapshot().unwrap().1.tasks()["next"].devices, BTreeSet::from([2, 5]));
    }
}

#[test]
fn a_consumed_launch_binding_rules_out_retiring_an_unseen_execution() {
    let (_root, _, mut client) = database();
    let wrong = Retire(Retirement { binding: worker("a").binding, ..retire("b") });
    assert_eq!(client.snapshot().unwrap().1.evaluate(&wrong).unwrap(), Wait);
    for step in [Register(worker("a")), Retire(retire("a"))] {
        apply(&mut client, &step);
        assert!(matches!(client.plan(&wrong).unwrap(), Plan::Observed(Excluded)));
        assert_eq!(client.snapshot().unwrap().1.evaluate(&Retire(retire("b"))).unwrap(), Wait);
    }
}

#[test]
fn wrong_submission_cannot_claim_or_cancel_a_queued_task() {
    let (_root, _, mut client) = database();
    seed(&mut client, [Register(worker("a")), Submit(job("x"))]);
    let mut wrong = path("x", "a");
    wrong.id.submission = "2".into();
    for req in [
        Cancel(wrong.id.clone()),
        Claim(wrong.clone()),
        Authorize(wrong.clone()),
        Publish(Publication { claim: wrong, ..finished("x", "a") }),
    ] {
        assert!(matches!(client.plan(&req).unwrap(), Plan::Observed(Excluded)));
        assert_eq!(client.snapshot().unwrap().0.revision(), 2);
    }
}

#[test]
fn any_started_job_requires_a_permit_even_on_failure_or_partial_delivery() {
    for status in [Status::Failed, Status::Canceled, Status::TimedOut] {
        for step in [Cancel(job("x").id), Stop("a".into()), Authorize(path("x", "a"))] {
            let (_root, _, mut client) = database();
            seed(&mut client, [Register(worker("a")), Submit(job("x")), Claim(path("x", "a"))]);
            let publish = Publish(Publication { status, delivery_complete: false, ..finished("x", "a") });
            assert!(matches!(client.plan(&publish).unwrap(), Plan::Observed(Wait)));
            apply(&mut client, &step);
            if matches!(step, Authorize(_)) {
                let pending = prepare(&mut client, &publish);
                assert_eq!(client.commit(&pending).unwrap(), Outcome::Committed);
                assert_eq!(client.snapshot().unwrap().1.evaluate(&publish).unwrap(), Recorded);
            } else {
                assert!(matches!(client.plan(&publish).unwrap(), Plan::Observed(Excluded)));
                assert!(client.snapshot().unwrap().1.tasks()["x"].result.is_none());
            }
        }
    }
}
