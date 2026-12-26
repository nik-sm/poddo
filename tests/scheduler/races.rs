use std::{sync::Barrier, thread};

use super::*;

#[derive(Clone, Copy)]
enum Order {
    First,
    Second,
    Concurrent,
}

fn race(c: &mut Client, peer: &mut Client, a: Request, b: Request) -> (bool, Verdict) {
    contend(c, peer, a, b, Order::Concurrent)
}

/// Both contenders prepared against the same revision. Race actual
/// installations, then let the loser ask again.
fn contend(c: &mut Client, peer: &mut Client, a: Request, b: Request, order: Order) -> (bool, Verdict) {
    let x = prepare(c, &a);
    let y = prepare(peer, &b);
    assert_eq!(x.attempt().base(), y.attempt().base());
    let gate = Barrier::new(2);
    let (one, two) = match order {
        Order::First => (c.commit(&x).unwrap(), peer.commit(&y).unwrap()),
        Order::Second => {
            let two = peer.commit(&y).unwrap();
            (c.commit(&x).unwrap(), two)
        }
        Order::Concurrent => thread::scope(|scope| {
            let first = scope.spawn(|| {
                gate.wait();
                c.commit(&x).unwrap()
            });
            gate.wait();
            let second = peer.commit(&y).unwrap();
            (first.join().unwrap(), second)
        }),
    };
    assert!(matches!((one, two), (Outcome::Committed, Outcome::Conflict) | (Outcome::Conflict, Outcome::Committed)));
    let a_won = one == Outcome::Committed;
    match order {
        Order::First => assert!(a_won),
        Order::Second => assert!(!a_won),
        Order::Concurrent => {}
    }
    let (lost, request) = if a_won { (&y, b) } else { (&x, a) };
    assert_eq!(c.commit(lost).unwrap(), Outcome::Conflict);
    let verdict = match c.plan(&request).unwrap() {
        Plan::Observed(v) => v,
        Plan::Pending(p) => {
            let v = c.snapshot().unwrap().1.evaluate(&request).unwrap();
            assert_eq!(peer.commit(&p).unwrap(), Outcome::Committed);
            assert_eq!(peer.commit(&p).unwrap(), Outcome::Committed);
            v
        }
    };
    assert_eq!(peer.snapshot().unwrap(), c.snapshot().unwrap());
    (a_won, verdict)
}

#[test]
fn same_name_same_task_and_same_request() {
    let (root, id, mut a) = database();
    let mut b = reopen(root.path(), id);
    let (won, v) = race(&mut a, &mut b, Register(worker("a")), Register(worker("b")));
    assert_eq!(v, Excluded);
    let owner = if won { "a" } else { "b" };
    assert_eq!(a.snapshot().unwrap().1.last("oak").unwrap().registration.execution, owner);
    let mut other = job("x");
    other.id.submission = "2".into();
    let (won, v) = race(&mut a, &mut b, Submit(job("x")), Submit(other));
    assert_eq!(v, Excluded);
    assert_eq!(a.snapshot().unwrap().1.tasks()["x"].submission.id.submission, if won { "1" } else { "2" });
    let same = Submit(job("y"));
    assert_eq!(race(&mut a, &mut b, same.clone(), same).1, Recorded);
    assert_eq!(a.snapshot().unwrap().0.revision(), 3);
}

#[test]
fn competing_workers_and_conflicting_allocations() {
    let (root, id, mut a) = database();
    let mut b = reopen(root.path(), id);
    seed(
        &mut a,
        [Register(worker("a")), Register(Registration { name: "elm".into(), ..worker("b") }), Submit(job("x"))],
    );
    let (won, v) = race(&mut a, &mut b, Claim(path("x", "a")), Claim(path("x", "b")));
    assert_eq!(v, Excluded);
    assert_eq!(a.snapshot().unwrap().1.tasks()["x"].claim, Some(path("x", if won { "a" } else { "b" })));
    for kind in ["cpus", "ram", "scratch", "gpu", "exclusive", "nested", "redistribute"] {
        let (root, id, mut c) = database();
        let mut d = reopen(root.path(), id);
        let spec = |j| {
            let mut s = job(j);
            match kind {
                "cpus" => s.cpus = 2,
                "ram" => s.ram_gb = 2,
                "scratch" => s.disk_gb = 2,
                "gpu" => s.gpus = 2,
                "nested" => s.nested = true,
                "exclusive" => s.exclusive = true,
                _ => s.gpus = 1,
            }
            Submit(s)
        };
        seed(&mut c, [Register(worker("a")), spec("x"), spec("y")]);
        let (won, v) = race(&mut c, &mut d, Claim(path("x", "a")), Claim(path("y", "a")));
        let (_, state) = c.snapshot().unwrap();
        if kind == "redistribute" {
            assert_eq!(v, Ready(BTreeSet::from([5])));
            assert_eq!(state.tasks()[if won { "x" } else { "y" }].devices, BTreeSet::from([2]));
            assert_eq!(state.tasks()[if won { "y" } else { "x" }].devices, BTreeSet::from([5]));
        } else {
            assert_eq!(v, Wait, "{kind}");
            assert_eq!(state.tasks().values().filter(|t| t.claim.is_some()).count(), 1);
        }
    }
}

#[test]
fn cancel_or_stop_races_claim_and_permit() {
    for order in [Order::First, Order::Second, Order::Concurrent] {
        for stop in [false, true] {
            for claimed in [false, true] {
                let (root, id, mut c) = database();
                let mut d = reopen(root.path(), id);
                let claim = path("x", "a");
                seed(&mut c, [Register(worker("a")), Submit(job("x"))]);
                if claimed {
                    apply(&mut c, &Claim(claim.clone()));
                }
                let first = if claimed { Authorize(claim.clone()) } else { Claim(claim.clone()) };
                let second = if stop { Stop("a".into()) } else { Cancel(claim.id.clone()) };
                let (won, v) = contend(&mut c, &mut d, first, second, order);
                assert_eq!(v, if won { Ready(BTreeSet::new()) } else { Excluded });
                let (_, s) = c.snapshot().unwrap();
                let t = &s.tasks()["x"];
                assert_eq!(t.claim.is_some(), claimed || won);
                assert_eq!(t.authorized, claimed && won);
                assert_eq!(t.canceled, !stop);
                assert_eq!(t.result, (!stop && !claimed && !won).then_some(Terminal::CanceledQueued));
                assert_eq!(s.workers()["a"].stopped, stop);
                if t.claim.is_some() {
                    assert_eq!(s.evaluate(&Authorize(claim)).unwrap(), if t.authorized { Recorded } else { Excluded });
                    apply(
                        &mut c,
                        &Publish(Publication { started: false, status: Status::Canceled, ..finished("x", "a") }),
                    );
                }
            }
        }
    }
}

#[test]
fn retirement_serializes_with_claim_and_frozen_publication() {
    for order in [Order::First, Order::Second, Order::Concurrent] {
        for publishing in [false, true] {
            let (root, id, mut c) = database();
            let mut d = reopen(root.path(), id);
            seed(&mut c, [Register(worker("a")), Submit(job("x")), Submit(job("y")), Claim(path("y", "a"))]);
            let req = if publishing {
                seed(&mut c, [Claim(path("x", "a")), Authorize(path("x", "a"))]);
                Publish(finished("x", "a"))
            } else {
                Claim(path("x", "a"))
            };
            let (won, v) = contend(&mut c, &mut d, req, Retire(retire("a")), order);
            assert_eq!(v, if won { Ready(BTreeSet::new()) } else { Excluded });
            apply(&mut d, &Register(Registration { after: Some("a".into()), ..worker("b") }));
            let (_, s) = c.snapshot().unwrap();
            assert_eq!(s.tasks()["y"].result, Some(Terminal::Crashed));
            assert_eq!(
                s.tasks()["x"].result,
                match (publishing, won) {
                    (true, true) => Some(Terminal::Published(finished("x", "a"))),
                    (false, false) => None,
                    _ => Some(Terminal::Crashed),
                }
            );
            assert_eq!(s.evaluate(&Authorize(path("y", "a"))).unwrap(), Excluded);
            assert_eq!(s.evaluate(&Retire(retire("a"))).unwrap(), Recorded);
            assert_eq!(s.last("oak").unwrap().registration.execution, "b");
        }
    }
}

#[test]
fn eight_writers_under_continuous_contention() {
    let (root, id, mut observer) = database();
    let gate = Barrier::new(8);
    let start = std::time::Instant::now();
    let losses = thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let gate = &gate;
                let mut c = reopen(root.path(), id);
                scope.spawn(move || {
                    let e = i.to_string();
                    let mut lost = 0;
                    let mut run = |r, first| {
                        let mut pending = prepare(&mut c, &r);
                        if first {
                            gate.wait();
                        }
                        loop {
                            match c.commit(&pending).unwrap() {
                                Outcome::Committed => break,
                                Outcome::Unknown => continue,
                                Outcome::Conflict => {
                                    lost += 1;
                                    pending = prepare(&mut c, &r);
                                }
                            }
                        }
                    };
                    run(Register(Registration { name: format!("worker-{i}"), ..worker(&e) }), true);
                    for j in 0..16 {
                        let task = format!("{i}-{j}");
                        for req in [
                            Submit(job(&task)),
                            Claim(path(&task, &e)),
                            Authorize(path(&task, &e)),
                            Publish(finished(&task, &e)),
                        ] {
                            run(req, false);
                        }
                    }
                    lost
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
    });
    let (v, s) = observer.snapshot().unwrap();
    assert_eq!(v.revision(), 520);
    assert_eq!(s.workers().len(), 8);
    assert_eq!(s.tasks().len(), 128);
    for (id, t) in s.tasks() {
        let (e, _) = id.split_once('-').unwrap();
        assert_eq!(t.result, Some(Terminal::Published(finished(id, e))));
    }
    assert!(losses.iter().sum::<usize>() >= 7);
    eprintln!("520 decisions in {:?}, conflicts by writer {losses:?}", start.elapsed());
}

#[test]
fn a_lost_reply_never_makes_a_request_happen_twice() {
    // Two processes want the same requests, as after a restart. Half of all
    // replies get lost, and some proposals arrive long after a newer one.
    let (root, id, mut observer) = database();
    let mut requests = vec![Register(worker("a"))];
    for i in 0..60 {
        let j = i.to_string();
        requests.extend([Submit(job(&j)), Claim(path(&j, "a")), Authorize(path(&j, "a")), Publish(finished(&j, "a"))]);
    }
    let lost: usize = thread::scope(|scope| {
        let issue = |seed| {
            let (requests, mut c) = (&requests, reopen(root.path(), id));
            scope.spawn(move || {
                let mut rng = fastrand::Rng::with_seed(seed);
                let (mut delayed, mut lost) = (Vec::new(), 0);
                for r in requests {
                    loop {
                        match c.plan(r).unwrap() {
                            Plan::Observed(v) => break assert_eq!(v, Recorded, "{r:?}"),
                            Plan::Pending(p) if rng.u8(..4) == 0 => delayed.push(p),
                            Plan::Pending(p) => {
                                let reply = c.commit(&p).unwrap();
                                if rng.bool() && reply == Outcome::Committed {
                                    break;
                                }
                                lost += 1;
                                delayed.push(p);
                            }
                        }
                    }
                    if !delayed.is_empty() && rng.bool() {
                        let _ = c.commit(&delayed.swap_remove(rng.usize(..delayed.len()))).unwrap();
                    }
                }
                lost
            })
        };
        [issue(1), issue(2)].map(|h| h.join().unwrap()).iter().sum()
    });
    // Every request once, and none twice.
    let (version, state) = observer.snapshot().unwrap();
    assert_eq!(version.revision(), requests.len() as u64);
    assert!(state.tasks().values().all(|t| matches!(t.result, Some(Terminal::Published(_)))));
    assert!(lost > 30, "{lost}");
}
