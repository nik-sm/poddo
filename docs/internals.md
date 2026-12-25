# Internals

This page is for people who change podly. The guides to [sandboxes](sandbox.md), [jobs](jobs.md) and [workers](workers.md) describe the behavior for users.

```text
 podly cluster ──┐                                        ┌── worker: one admission loop
                 ├──► schedule (a Podly database) ◄───────┤     └── one thread per job
 podly worker ───┘    one record per decision             └──         └── supervisor ──► script
```

There is no server. Each client and worker reads the schedule and adds one record per decision. [Podly DB](../crates/podly-db/README.md) accepts a record only if it is based on the latest revision. Each decision is therefore checked against the exact state it applies to.

## Decisions

| Request | Sent by | Effect |
|---|---|---|
| `Register` | Worker | Assigns the worker name, if the previous holder is retired |
| `Submit` | Client | Creates the job with a random token, its requirements and the checksums of its inputs |
| `Claim` | Worker | Assigns the job to the worker and reserves CPUs, RAM, scratch and GPUs |
| `Authorize` | Same worker | Permits the worker to start the script, once |
| `Publish` | Same worker | Records the result and the list of valid files. Releases the reservation |
| `Cancel` | Client | Queued: ends the job. Claimed but not authorized: the job can no longer start. Authorized: asks the worker to stop it |
| `Stop` | Worker | Ends claims and authorizations by this worker. It can still publish |
| `Retire` | A command that has established that the worker is dead | Marks the worker's open jobs as `crashed` and frees the name |

The rules are in [scheduler/mod.rs](../src/scheduler/mod.rs) and [placement.rs](../src/scheduler/placement.rs). They are pure functions of the state, without clocks or side effects. [mailbox.rs](../src/mailbox.rs) uses heartbeats to choose which job a worker tries to claim. This affects only the order, not correctness.

**Claim and Authorize are separate** because copying inputs can take a long time. A job canceled during the copy must not start.

**Late requests are safe.** A claim prepared before the worker was retired is based on an old revision, so the database rejects it. If the claim was recorded first, the retirement includes it.

## Lost replies

If a client does not know whether a request was recorded, it sends the **same request** again. Each request has its own token, so two identical jobs remain distinct.

- If the first request was recorded, the schedule returns `Recorded`.
- If not, the request is sent again. If the first one arrives late, only one of the two is recorded, because the other is then based on an old revision.

`State::evaluate` returns `Ready` (allowed now), `Recorded` (already done), `Excluded` (can never happen) or `Wait` (not possible now, or this view is too old).

```sh
cargo run --locked --example podly_tasks     # two workers compete, one loses its reply
cargo test --locked -p podly --doc           # the example on Client::plan
```

A worker can drop a claim that it has not sent. After sending it, the worker must resolve the outcome.

## Starting a script

Only the thread that made the claim can start the script, and only once. If it cannot determine whether the script started, it treats it as started.

1. The thread copies the inputs and verifies their checksums.
2. It records `Authorize`, then checks for cancellation, the time limit and a worker stop again.
3. It sends the job to a [supervisor](../src/worker/supervisor.rs) process over a pipe. The last byte starts the script. Closing the pipe stops it.
4. The supervisor adopts all processes that the script leaves behind, enforces the time limit, and reports only when none are left.
5. The thread [copies the outputs](../src/worker/delivery.rs) to new names, verifies them and links them into place. It records `Publish` last.

If the supervisor does not report, the worker keeps the job's files and reservation and shows `cleanup_unconfirmed`.

**Isolation.** Each job has its own `/tmp` and process ID namespace, and an empty `/mailbox`. If this cannot be set up, the job does not start.
Jobs with `--nested-podman` share the worker's process ID namespace, because Podman stores process IDs in files that the worker needs for cleanup. A worker runs one such job at a time. Its Podman storage must contain nothing but images before and after the job.

## When a worker is dead

A worker registers its machine ID, boot ID and container. It is dead if either is true:

- The machine has booted since.
- Its container is not running, and no process holds the lock in its scratch folder.

The container never restarts, so no process outlives it. The rule is in [place.rs](../src/worker_cmd/place.rs), and the [Replace model](../verification/runtime/Replace.tla) checks it. It has these requirements:

- Each machine has its own `/etc/machine-id`. Without one, a reboot looks like a different machine, and the worker must be retired with `--gone`.
- The check runs on the same machine, as the same user and with the same Podman storage. Other users are told where the worker runs.
- Nobody restarts the container with Podman. If someone does, the worker detects that its name is taken and exits.

**Never retry a job automatically.** If a live worker is retired by mistake, its job still starts only once, because no other worker receives it. A retry would break this. A worker that reads its own retirement stops its jobs and exits.

## Files in the mailbox

The [reference](task-spec.md#files-in-the-mailbox) lists the folders. File names are random and never reused, so a late write cannot change a file that a decision refers to. Heartbeats and live logs do not affect decisions.
Every 1,000 decisions, podly writes a bookmark: a copy of the state from which readers can start. Records are never deleted.

The mailbox needs the same [storage guarantees](../crates/podly-db/README.md#operating-contract) as the database. Everyone with write access is trusted. Podly validates records but cannot detect a well-formed false one.

[Models and tests](../verification/README.md) describes what is checked.
