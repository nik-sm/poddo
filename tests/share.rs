//! Opt-in physical mailbox checks. Use verification/README.md for split hosts.
//! The fixture is synthetic. No worker runs and no submitted script is executed.
use std::{
    env,
    fs::{self, File},
    io::Write,
    os::{fd::IntoRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use podly::{
    mailbox::{Mailbox, TaskResult, TaskSpec, TerminalStatus, now_utc_rfc3339},
    scheduler::{Claim, Client, Pending, Plan, Publication, Registration, Request, Retirement, Status, Verdict},
};
use podly_db::{Attempt, Database, DatabaseId, Outcome};

const TASKS: usize = 500;

fn wait_for(description: &str, mut visible: impl FnMut() -> Result<bool>) -> Result<()> {
    let start = Instant::now();
    while !visible()? {
        ensure!(start.elapsed() < Duration::from_secs(90), "timed out waiting for {description}");
        thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

// The fixture stands in for two registered workers. Only the physical
// storage and the client decisions are under test, never host evidence.
fn plan(client: &mut Client, path: &Path, request: Request) -> Result<Pending> {
    let Plan::Pending(p) = client.plan(&request)? else { bail!("expected a fresh attempt for {request:?}") };
    // For the other host to send as well.
    p.attempt().save(path)?;
    Ok(p)
}

fn prepare(root: &Path) -> Result<()> {
    let mb = Mailbox::new(root.join("mailbox"));
    mb.ensure_layout()?;
    let db = Database::open(mb.root().join("schedule-v1"))?;
    fs::write(root.join("database"), db.id())?;
    let mut client = Client::new(db);
    for role in ["head", "peer"] {
        let r = Registration {
            name: role.into(),
            execution: role.into(),
            binding: format!("host-{role}"),
            after: None,
            cpus: 4,
            ram_gb: 16,
            scratch_gb: None,
            devices: Default::default(),
            tags: Default::default(),
            data: false,
            nested: false,
        };
        let p = plan(&mut client, &root.join(format!("{role}-register")), Request::Register(r))?;
        ensure!(client.commit(&p)? == Outcome::Committed);
    }
    for i in 0..TASKS {
        let spec = TaskSpec { task_id: format!("job-{i:03}"), ..Default::default() };
        mb.submit_task(&spec, b"true", &[])?;
    }
    // Death during staging leaves debris, never a visible submission.
    let orphan = mb.root().join("bundles/orphan");
    fs::create_dir(&orphan)?;
    fs::write(orphan.join("task.json"), b"{")?;
    ensure!(mb.cancel_task("orphan").is_err() && !mb.is_queued("orphan")?);
    File::create_new(root.join("head-ready"))?;
    Ok(())
}

// Read and validate every spec on a cold pass. A warm poll reuses the
// scheduler prefix and needs no directory listing or per-job lookup.
fn measure(mb: &Mailbox, role: &str) -> Result<()> {
    // Delivery confirms ambiguous hard links by object identity.
    let source = mb.root().join("delivery").join(format!("{role}-probe"));
    let linked = source.with_extension("linked");
    fs::write(&source, b"identity")?;
    fs::hard_link(&source, &linked)?;
    let a = source.metadata()?;
    let b = linked.metadata()?;
    ensure!((a.dev(), a.ino(), a.len()) == (b.dev(), b.ino(), b.len()), "inconsistent hard link identity");
    let mut elapsed = Duration::ZERO;
    let mut incomplete = 0;
    for pass in 0..=5 {
        wait_for("500 visible submissions", || {
            let start = Instant::now();
            let ids = mb.list_queued_ids()?;
            if ids.len() != TASKS {
                incomplete += 1;
                return Ok(false);
            }
            for (i, id) in ids.iter().enumerate() {
                ensure!(id == &format!("job-{i:03}"));
                if pass == 0 {
                    ensure!(mb.read_task_spec(id)?.is_some_and(|s| s.task_id == *id));
                }
            }
            let duration = start.elapsed();
            if pass == 0 {
                eprintln!("{role}: {TASKS} queued, first pass with specs {duration:?}");
            } else {
                elapsed += duration;
            }
            Ok(true)
        })?;
    }
    eprintln!("{role}: mean of 5 passes without spec reads {:?}, {incomplete} incomplete scans", elapsed / 5);
    Ok(())
}

// Model a definite failure after permission but before launch. Seal the
// synthetic result before saving its exact publication for a peer to relay.
#[allow(unsafe_code)]
fn prepare_close(root: &Path, mb: &Mailbox, client: &mut Client, claim: Claim, name: String) -> Result<Retirement> {
    let p = plan(client, &root.join("authorize"), Request::Authorize(claim.clone()))?;
    ensure!(client.commit(&p)? == Outcome::Committed);
    let role = &claim.execution;
    let result = TaskResult::new(claim.id.task.clone(), name, role.clone(), TerminalStatus::Failed);
    let dir = mb.root().join("delivery/probe");
    fs::create_dir(&dir)?;
    fs::create_dir(dir.join("sealed"))?;
    let path = dir.join("sealed/result.json");
    let data = serde_json::to_vec_pretty(&result)?;
    let mut file = File::create_new(&path)?;
    file.write_all(&data)?;
    file.sync_all()?;
    // SAFETY: consume the sole writer and check the close exactly once.
    ensure!(unsafe { libc::close(file.into_raw_fd()) } == 0);
    ensure!(fs::read(path)? == data);
    let publication = Publication {
        claim: claim.clone(),
        status: Status::Failed,
        started: false,
        selection: "probe:sealed".into(),
        delivery_complete: false,
    };
    let offer = plan(client, &root.join("publish"), Request::Publish(publication))?;
    // The synthetic execution dies here. The original host can now
    // prepare retirement. The only outstanding work is the saved Publish.
    let retirement = Retirement { execution: role.clone(), binding: format!("host-{role}") };
    let retire = plan(client, &root.join("retire"), Request::Retire(retirement.clone()))?;
    ensure!(offer.attempt().base() == retire.attempt().base());
    Ok(retirement)
}

fn participant(root: &Path, role: &str, peer: &str) -> Result<()> {
    wait_for("head fixture", || Ok(root.join("head-ready").try_exists()?))?;
    let barrier = |name: &str| -> Result<()> {
        File::create_new(root.join(format!("{role}-{name}")))?;
        wait_for(name, || Ok(root.join(format!("{peer}-{name}")).try_exists()?))
    };
    let mb = Mailbox::new(root.join("mailbox"));
    let identity: DatabaseId = fs::read(root.join("database"))?.try_into().ok().context("invalid database identity")?;
    let db_path = mb.root().join("schedule-v1");
    let reopen = || Database::reopen(&db_path, identity);
    // Names must be distinct on both hosts, including when a different host created them.
    let names = if role == "head" { ["MiXeD", "é"] } else { ["mixed", "e\u{301}"] };
    for name in names {
        File::create_new(root.join(name)).context("case or Unicode alias on this mount")?;
        fs::write(root.join(name), role)?;
    }
    barrier("names")?;
    for (name, expected) in [("MiXeD", "head"), ("mixed", "peer"), ("é", "head"), ("e\u{301}", "peer")] {
        ensure!(fs::read_to_string(root.join(name))? == expected, "inconsistent filename lookup for {name}");
    }
    measure(&mb, role)?;
    ensure!(mb.read_task_spec("orphan")?.is_none());

    let input = root.join(format!("{role}-input"));
    fs::write(&input, role.repeat(4096))?;
    let id = "orphan";
    let spec = TaskSpec { task_id: id.into(), name: role.into(), ..Default::default() };
    barrier("submit")?;
    let offer = mb.submit_task(&spec, role.as_bytes(), &[(input, "payload".into())]);
    barrier("offered")?;
    let task = mb.bundle_dir(id)?;
    let bundle = mb.read_task_spec(id)?.context("missing winning spec")?;
    if bundle.name == role {
        ensure!(offer? == id);
    } else {
        ensure!(offer.is_err_and(|e| e.to_string().contains("task_already_exists")));
    }
    ensure!(fs::read_to_string(task.join("run.sh"))? == bundle.name);
    ensure!(fs::read_to_string(task.join("input/payload"))? == bundle.name.repeat(4096));

    // Require two genuine proposals at exactly the same revision, even
    // when one side would already see a winner without the barrier.
    let mut client = Client::new(reopen()?);
    let (version, state) = client.snapshot()?;
    ensure!(version.revision() == TASKS as u64 + 3);
    let submission = &state.tasks().get(id).context("missing submission")?.submission;
    ensure!(task == mb.root().join("bundles").join(&submission.bundle));
    let claim =
        Claim { id: submission.id.clone(), execution: role.into(), nonce: format!("{role}@{}", now_utc_rfc3339()) };
    let claim_dir = root.join(format!("{role}-attempt"));
    let p = plan(&mut client, &claim_dir, Request::Claim(claim.clone()))?;
    ensure!(p.attempt().base() == version);
    barrier("claim")?;
    let first = client.commit(&p)?;
    barrier("claimed")?;
    let copy = Attempt::load(claim_dir)?;
    let retry = reopen()?.commit(&copy)?;
    let claimed = retry == Outcome::Committed;
    ensure!(retry != Outcome::Unknown && (first == Outcome::Unknown || first == retry));
    ensure!(reopen()?.resolve(p.attempt())? == retry);
    let (_, state) = client.snapshot()?;
    ensure!(claimed == (state.tasks().get(id).and_then(|t| t.claim.as_ref()) == Some(&claim)));
    ensure!(state.evaluate(&Request::Claim(Claim { nonce: "fresh".into(), ..claim.clone() }))? == Verdict::Excluded);
    ensure!(mb.read_claim(id)?.is_some());
    barrier("observed")?;

    // The claimant supplies both saved attempts. The other participant
    // can relay the exact publication without authority to issue a new one.
    let retirement =
        if claimed { Some(prepare_close(root, &mb, &mut client, claim.clone(), bundle.name.clone())?) } else { None };
    barrier("publish")?;
    let request = Attempt::load(root.join(if claimed { "retire" } else { "publish" }))?;
    let first = reopen()?.commit(&request)?;
    barrier("published")?;
    let receipt = reopen()?.commit(&request)?;
    ensure!(receipt != Outcome::Unknown && (first == Outcome::Unknown || first == receipt));
    let won = receipt == Outcome::Committed;
    if let Some(retirement) = retirement
        && !won
    {
        let Plan::Pending(next) = client.plan(&Request::Retire(retirement))? else { bail!("expected retirement") };
        ensure!(client.commit(&next)? == Outcome::Committed);
    }
    barrier("retired")?;
    let result = mb.read_task_result(id)?.context("missing terminal result")?;
    ensure!(result.node == if claimed { role } else { peer });
    let published = claimed != won;
    ensure!(result.status == if published { TerminalStatus::Failed } else { TerminalStatus::Crashed });
    ensure!(mb.delivery_dir(id)?.is_some() == published);
    let original = serde_json::to_vec(&result)?;
    eprintln!("{role}: offered {}, claimed {claimed}, result {:?}", bundle.name == role, result.status);

    // A split view can make both hosts believe they won. Compare their
    // observations even when all local reads look self-consistent.
    let wins = [bundle.name == role, claimed, won];
    fs::write(root.join(format!("{role}-wins")), serde_json::to_vec(&wins)?)?;
    fs::write(root.join(format!("{role}-result")), &original)?;
    barrier("retried")?;
    let other: [bool; 3] = serde_json::from_slice(&fs::read(root.join(format!("{peer}-wins")))?)?;
    ensure!(wins == other.map(|won| !won), "expected one winner each, observed {wins:?} and {other:?}");
    ensure!(fs::read(root.join(format!("{peer}-result")))? == original);
    let fresh = Mailbox::new(mb.root());
    ensure!(serde_json::to_vec(&fresh.read_task_result(id)?.context("missing result")?)? == original);
    ensure!(fresh.submit_task(&spec, b"replay", &[]).is_err() && !fresh.is_queued(id)?);
    ensure!(reopen()?.resolve(&copy)? == retry && reopen()?.resolve(&request)? == receipt);
    let (version, state) = client.snapshot()?;
    ensure!(version.revision() == TASKS as u64 + 6 + u64::from(published));
    ensure!(state.last(&result.node).is_some_and(|w| w.retired));
    ensure!(state.evaluate(&Request::Claim(Claim { nonce: "late".into(), ..claim }))? == Verdict::Excluded);
    barrier("complete")
}

#[test]
#[ignore = "physical mailbox probe, see verification/README.md"]
#[allow(clippy::exit)]
fn physical_share() -> Result<()> {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(300));
        eprintln!("timed out during shared mailbox probe");
        std::process::exit(1);
    });
    let role = env::var("PODLY_SHARE_ROLE").unwrap_or_else(|_| "local".into());
    if role == "peer" {
        let root = PathBuf::from(env::var_os("PODLY_SHARE_DIR").context("set PODLY_SHARE_DIR to the fixture")?);
        participant(&root, "peer", "head")?;
        File::create_new(root.join("peer-done"))?;
        return Ok(());
    }
    ensure!(role == "head" || role == "local", "PODLY_SHARE_ROLE must be local, head or peer");
    let parent = env::var_os("PODLY_SHARE_ROOT").map(PathBuf::from).unwrap_or_else(env::temp_dir);
    let root = tempfile::Builder::new().prefix("podly-share-").tempdir_in(parent)?.keep();
    eprintln!("Probe fixture {} will be preserved on failure", root.display());
    prepare(&root)?;
    let mut child = if role == "head" {
        eprintln!("Run the peer now with PODLY_SHARE_DIR pointing to {}", root.display());
        None
    } else {
        Some(
            Command::new(env::current_exe()?)
                .args(["--exact", "physical_share", "--ignored", "--nocapture"])
                .env("PODLY_SHARE_ROLE", "peer")
                .env("PODLY_SHARE_DIR", &root)
                .spawn()?,
        )
    };
    let checked = participant(&root, "head", "peer");
    if let Some(child) = child.as_mut() {
        if checked.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        checked?;
        ensure!(status.success(), "peer exited with {status}");
    } else {
        checked?;
    }
    wait_for("peer completion", || Ok(root.join("peer-done").try_exists()?))?;
    fs::remove_dir_all(root)?;
    Ok(())
}
