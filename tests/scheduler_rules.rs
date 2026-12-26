//! Visit every state that the real scheduling rules can reach in a small setup:
//! three executions that want one name, two jobs (one submitted twice), two GPUs.
//! Every order of every request is tried, also from workers that are long gone.
use std::{
    collections::{HashSet, VecDeque},
    fmt::Write,
};

use podly::scheduler::*;

fn worker(execution: &str, after: Option<&str>) -> Registration {
    Registration {
        name: "oak".into(),
        execution: execution.into(),
        binding: format!("host-{execution}"),
        after: after.map(Into::into),
        cpus: 2,
        ram_gb: 2,
        scratch_gb: None,
        devices: [2, 5].into(),
        tags: Default::default(),
        data: false,
        nested: false,
    }
}

fn job(task: &str, submission: &str, gpus: u32) -> Submission {
    Submission {
        id: TaskId { task: task.into(), submission: submission.into() },
        bundle: submission.into(),
        pin: None,
        tags: Default::default(),
        data: false,
        nested: false,
        exclusive: false,
        cpus: 1,
        ram_gb: 1,
        disk_gb: 0,
        gpus,
    }
}

fn requests() -> Vec<Request> {
    let jobs = [job("one", "a", 1), job("one", "b", 1), job("two", "c", 2)];
    let mut all = vec![
        Request::Register(worker("e1", None)),
        Request::Register(worker("e2", Some("e1"))),
        Request::Register(worker("e3", None)),
    ];
    for j in &jobs {
        all.extend([Request::Submit(j.clone()), Request::Cancel(j.id.clone())]);
    }
    for e in ["e1", "e2", "e3"] {
        all.push(Request::Stop(e.into()));
        for host in ["e1", e] {
            all.push(Request::Retire(Retirement { execution: e.into(), binding: format!("host-{host}") }));
        }
        for (j, nonce) in jobs.iter().flat_map(|j| [(j, "1"), (j, "2")]) {
            let claim = Claim { id: j.id.clone(), execution: e.into(), nonce: nonce.into() };
            all.extend([Request::Claim(claim.clone()), Request::Authorize(claim.clone())]);
            for (status, started) in [(Status::Succeeded, true), (Status::Failed, false), (Status::Failed, true)] {
                let selection = "files".into();
                let claim = claim.clone();
                all.push(Request::Publish(Publication {
                    claim,
                    status,
                    started,
                    selection,
                    delivery_complete: started,
                }));
            }
        }
    }
    all
}

/// The state without its revision numbers, which only count steps.
fn key(state: &State) -> String {
    let mut text = format!("{:?}", state.last("oak").map(|w| &w.registration.execution));
    for (id, w) in state.workers() {
        write!(text, "{id}{}{} ", w.stopped, w.retired).unwrap();
    }
    for t in state.tasks().values() {
        let Task { submission, claim, devices, canceled, authorized, result, .. } = t;
        write!(text, "{:?}{claim:?}{devices:?}{canceled}{authorized}{result:?} ", submission.id).unwrap();
    }
    text
}

fn check_step(old: &State, request: &Request, new: &State) {
    assert!(new.workers().values().filter(|w| !w.retired).count() <= 1, "two workers own one name");
    for (id, before) in old.tasks() {
        let after = &new.tasks()[id];
        assert_eq!(before.submission, after.submission, "a job was replaced");
        assert!(before.claim.is_none() || before.claim == after.claim, "a job was claimed twice");
        assert!(before.result.is_none() || before.result == after.result, "a result changed");
        assert!(after.authorized >= before.authorized && after.canceled >= before.canceled);
        if after.authorized && !before.authorized {
            let owner = &old.workers()[&before.claim.as_ref().unwrap().execution];
            let open = !before.canceled && before.result.is_none() && !owner.stopped && !owner.retired;
            assert!(open, "start permitted too late: {request:?}");
        }
    }
    let mut used = HashSet::new();
    for task in new.tasks().values() {
        if let Some(Terminal::Published(p)) = &task.result {
            assert!(!p.started || task.authorized, "a job started without a permit");
        }
        let Some(claim) = &task.claim else { continue };
        assert_eq!(task.devices.len(), task.submission.gpus as usize);
        if task.result.is_none() {
            assert!(!new.workers()[&claim.execution].retired, "a dead worker still holds a job");
            assert!(task.devices.iter().all(|gpu| used.insert(gpu)), "two jobs share a GPU");
        }
    }
}

#[test]
fn every_order_of_requests_is_safe_and_none_takes_effect_twice() {
    let all = requests();
    // With each state, remember which requests led there.
    let mut seen = HashSet::from([(key(&State::default()), 0u128)]);
    let mut todo = VecDeque::from([(State::default(), 0u128)]);
    while let Some((old, done)) = todo.pop_front() {
        for (i, request) in all.iter().enumerate() {
            let verdict = old.evaluate(request).unwrap();
            // A client that lost the reply can simply ask again.
            assert!(done >> i & 1 == 0 || verdict == Verdict::Recorded, "{request:?} could happen twice");
            if !matches!(verdict, Verdict::Ready(_)) {
                continue;
            }
            let mut new = old.clone();
            let _ = new.apply(request).unwrap();
            check_step(&old, request, &new);
            let done = done | 1 << i;
            if seen.insert((key(&new), done)) {
                todo.push_back((new, done));
            }
        }
    }
    assert!(all.len() <= 128 && seen.len() > 90_000, "only {} states", seen.len());
}
