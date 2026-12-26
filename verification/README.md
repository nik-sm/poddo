# Models and tests

The models and tests check two properties: a transaction is committed at most once, and a job starts at most once.
They cover small configurations exhaustively. **They do not prove the properties for every size.**

| Check | Coverage |
|---|---|
| Models in TLA+, checked with TLC | Every order of crashes, delays and lost replies, for a few workers and jobs |
| [One test of the real scheduling rules](../tests/scheduler_rules.rs) | Every order of every request for two jobs and three workers, in the Rust code that podly runs |
| Other tests | The rest of the Rust code, traces replayed against the models, real processes and real Podman |

The models describe the rules, not the Rust code. We compare the two by review and with replayed traces.
They assume that the filesystem meets the [storage requirements](../crates/podly-db/README.md#operating-contract), that the kernel and Podman report correct information, and that everyone with write access to the mailbox is trusted.

## The models

Run this from the repository root on Linux x86-64. The script downloads its tools to a temporary directory and verifies their checksums.

```sh
./verification/check.sh                       # everything, about five minutes
./verification/check.sh scheduler             # or database, runtime, foundations
```

The `.sh` file in each folder lists all cases. Some cases are expected to fail: they remove one rule, or claim that a rare event cannot happen, and TLC must find a counterexample.

**Database.** Compare with [lib.rs](../crates/podly-db/src/lib.rs) and [storage.rs](../crates/podly-db/src/storage.rs).

| Model | Question |
|---|---|
| [AtomicMap](database/AtomicMap.tla) | Specification of a correct database. The other models are checked against it |
| [Publication](database/Publication.tla), [Copies](database/Copies.tla), [FilesToMap](database/FilesToMap.tla) | Does one hard link per revision implement the specification? |
| [Transfer](database/Transfer.tla) | Do two attempts with equal changes get separate outcomes? |
| [Recovery](database/Recovery.tla) | Can another process safely use a saved attempt? |
| [Progress](database/Progress.tla) | When does an attempt get a definite outcome? |
| [Bookmark](database/Bookmark.tla) | Can a reader start from a saved state, even after a power failure? |
| [Binding](database/Binding.tla) | Is a replaced or twice-created database detected? |

**Scheduler.** Compare with [mod.rs](../src/scheduler/mod.rs) and [client.rs](../src/scheduler/client.rs).

| Model | Question |
|---|---|
| [Rules](scheduler/Rules.tla), [Scheduler](scheduler/Scheduler.tla) | Can two workers own one name? Can a job be claimed or authorized twice? Do reservations fit? |
| [Client](scheduler/Client.tla) | Can a late or repeated request take effect twice, or bypass a newer decision? |
| [Replay](scheduler/Replay.tla) | Prints a trace that the Rust tests must reproduce |

**Workers and jobs.** Compare with [worker.rs](../src/worker.rs), [supervisor.rs](../src/worker/supervisor.rs) and [place.rs](../src/worker_cmd/place.rs).

| Model | Question |
|---|---|
| [Runtime](runtime/Runtime.tla), [RuntimeTrace](runtime/RuntimeTrace.tla) | Can delays cause a job to start twice, or a worker to be replaced too early? |
| [Replace](runtime/Replace.tla) | When may a new worker take over a name? |
| [Descendants](runtime/Descendants.tla), [NestedCleanup](runtime/NestedCleanup.tla) | Are all processes and containers gone before a job is reported as finished? |
| [Selection](runtime/Selection.tla), [Cleanup](runtime/Cleanup.tla) | Can a late write or a cleanup change a result? |

`foundations/` contains modules that these models share.

## Tests with real Podman

These need rootless Podman on Linux. Each script creates its own workers. Do not run two scripts at once in the same Podman store.

```sh
cargo build --locked
export PODLY_BIN="$PWD/target/debug/podly"
./selftest.sh                                  # sandbox isolation and network rules
python3 verification/check-registration.py     # launch, cancellation and slow cleanup
./verification/check-image-volume.sh           # an image volume inside the mailbox
./verification/check-recovery.sh               # recovery after a worker is lost
./verification/check-drain.sh                  # worker stop --drain
./verification/check-worker-storage.sh         # scratch and process limits
python3 verification/check-batch.py            # 500 jobs, no Podman needed
python3 verification/check-nested.py           # nested Podman, inside the development sandbox
```

If a script fails, it prints a directory to inspect. Check that no worker is still running before you delete it.
GPUs are not covered by any script. [Test them](../docs/jobs.md#gpu-jobs) on your own machine.

## Physical mailbox checks on one or two hosts

[This test](../tests/share.rs) checks whether a shared filesystem works for a mailbox. Both hosts compete to submit and claim jobs, resend requests and read each other's files. It starts no worker and runs no script.
To test only the database, use the [database test](database/shares/README.md#test-an-actual-share).

On one host, set `PODLY_SHARE_ROOT` to an empty folder on the share:

```sh
PODLY_SHARE_ROOT=/mnt/share/test cargo test --locked --test share -- --ignored --nocapture
```

For two hosts, build the same revision on both, as the user that will run podly.

```sh
cargo test --locked --test share --no-run
```

Start the first host. It prints the path of a new folder, `podly-share-…`.

```sh
PODLY_SHARE_ROLE=head PODLY_SHARE_ROOT=/mnt/share/test \
  cargo test --locked --test share -- --ignored --nocapture
```

Within 90 seconds, start the second host with its path to that folder.

```sh
PODLY_SHARE_ROLE=peer PODLY_SHARE_DIR=/mnt/share/test/podly-share-Abc123 \
  cargo test --locked --test share -- --ignored --nocapture
```

The test must pass on both hosts. Then swap the hosts and repeat. The folder is deleted on success and kept on failure.

## Two workers on NFS in virtual machines

`check-cluster-vms.py` runs two workers and an NFSv4.2 server in three virtual machines. The workers run each other's jobs. The script cancels jobs, kills a worker, cuts the power of a machine during a job, and checks that recovery works.

```sh
python3 -Bu verification/check-cluster-vms.py
```

It needs Debian 13 amd64, the [VM lab requirements](database/shares/README.md#run-the-vm-lab), and the Debian packages for Podman, crun, conmon, catatonit, netavark, passt, uidmap and Bash. Set `PODLY_VM_KVM=1` to use KVM.

To test the worker with runc and cgroups v1 on an older distribution, install runc and pass that distribution's root filesystem. This needs 9 GiB of RAM. The kernel and Podman are still Debian's.

```sh
cid=$(podman create IMAGE true)
podman export -o "$PWD/rootfs.tar" "$cid"
podman rm "$cid"
PODLY_VM_ROOTFS_TAR="$PWD/rootfs.tar" python3 -Bu verification/check-cluster-vms.py
```
