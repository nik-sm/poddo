//! Run with cargo run --locked --example podly_tasks.
//! All evidence is simulated. This example never starts a job.
use anyhow::{Context, Result, bail, ensure};
use podly::scheduler::{
    Claim, Client, Pending, Plan, Publication, Registration, Request, Status, Submission, TaskId, Verdict,
};
use podly_db::{Database, Outcome};

fn worker(name: &str, execution: &str) -> Registration {
    Registration {
        name: name.into(),
        execution: execution.into(),
        binding: format!("launch-{execution}"),
        after: None,
        cpus: 4,
        ram_gb: 16,
        scratch_gb: Some(20),
        devices: [2, 5].into(),
        tags: Default::default(),
        data: true,
        nested: true,
    }
}

fn job(task: &str) -> Submission {
    Submission {
        id: TaskId { task: task.into(), submission: format!("alice-{task}") },
        bundle: format!("sealed-input-{task}"),
        pin: None,
        tags: Default::default(),
        data: true,
        nested: false,
        exclusive: false,
        cpus: 2,
        ram_gb: 4,
        disk_gb: 1,
        gpus: 1,
    }
}

fn claim(task: &Submission, execution: &str) -> Claim {
    Claim { id: task.id.clone(), execution: execution.into(), nonce: format!("{}-{execution}", task.id.task) }
}

fn prepare(client: &mut Client, request: &Request) -> Result<Pending> {
    let Plan::Pending(p) = client.plan(request)? else { bail!("expected a new decision for {request:?}") };
    Ok(p)
}

fn record(client: &mut Client, request: Request) -> Result<()> {
    let pending = prepare(client, &request)?;
    ensure!(client.commit(&pending)? == Outcome::Committed, "expected an uncontested decision for {request:?}");
    Ok(())
}

fn main() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let db = Database::create(&path)?;
    let mut elm = Client::new(Database::reopen(&path, db.id())?);
    let mut oak = Client::new(db);
    record(&mut oak, Request::Register(worker("oak", "A")))?;
    record(&mut elm, Request::Register(worker("elm", "B")))?;

    let task = job("42");
    record(&mut oak, Request::Submit(task.clone()))?;
    let winner = claim(&task, "A");
    let (ours, theirs) = (Request::Claim(winner.clone()), Request::Claim(claim(&task, "B")));
    let a = prepare(&mut oak, &ours)?;
    let b = prepare(&mut elm, &theirs)?;
    ensure!(a.attempt().base() == b.attempt().base());

    // Choose one order so the example always demonstrates the same conflict.
    let _lost_reply = oak.commit(&a);
    ensure!(matches!(oak.plan(&ours)?, Plan::Observed(Verdict::Recorded)));
    ensure!(elm.commit(&b)? == Outcome::Conflict);
    ensure!(matches!(elm.plan(&theirs)?, Plan::Observed(Verdict::Excluded)));

    let (_, state) = oak.snapshot()?;
    let held = state.tasks().get("42").context("claim isn't visible yet")?;
    ensure!(held.claim.as_ref() == Some(&winner) && held.devices == [2].into());
    println!("Oak claimed 42 on GPU 2. Elm learned it lost.");

    record(&mut oak, Request::Authorize(winner.clone()))?;
    // Only the original continuation could perform the handoff. Simulate
    // a completed run with verified cleanup and sealed output instead.
    let success = Publication {
        claim: winner,
        started: true,
        selection: "sealed-output-42".into(),
        delivery_complete: true,
        status: Status::Succeeded,
    };
    record(&mut oak, Request::Publish(success))?;
    println!("Oak published success and released GPU 2.");

    let next = job("43");
    let held = claim(&next, "A");
    record(&mut oak, Request::Submit(next.clone()))?;
    record(&mut oak, Request::Claim(held.clone()))?;
    record(&mut oak, Request::Cancel(next.id))?;
    ensure!(oak.snapshot()?.1.evaluate(&Request::Authorize(held.clone()))? == Verdict::Excluded);
    let canceled = Publication {
        claim: held,
        status: Status::Canceled,
        started: false,
        selection: "sealed-cancellation-43".into(),
        delivery_complete: true,
    };
    record(&mut oak, Request::Publish(canceled))?;
    println!("Cancellation prevented a permit for 43. Oak confirmed cleanup and released its reservation.");
    Ok(())
}
