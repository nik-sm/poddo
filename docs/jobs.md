# Jobs

A job is a script or command that runs on one of your [worker machines](workers.md). The machines communicate only through a shared folder, the **mailbox**. There is no server.

```text
 submit          a worker        the script       the script        all processes     outputs are       logs and result
                 claims the job  starts           exits             have exited       copied            are saved
     │               │               │                │                 │                 │                 │
     └─── queued ────┴─── staging ───┴─── running ────┴─── running ─────┴─── finishing ───┴─── publishing ──┘
                      copies inputs                    up to 30 s for    copies output/    copies the logs
                      to the worker                    background        to the mailbox
                                                       processes
                      │                                                                   │
                      └──────────────────────── time limit ───────────────────────────────┘
```

## 1. Requirements

- **Trusted code.** Jobs on a machine can affect each other. See [what jobs share](#what-jobs-share).
- **A mailbox** in a new, empty folder that every machine can write to. NFS works: see the [setup example](nfs.md). SMB and SSHFS do not work.
  For other filesystems, check the [storage requirements](../crates/podly-db/README.md#operating-contract) and [run the test](../verification/README.md#physical-mailbox-checks-on-one-or-two-hosts).
- **The same numeric user ID** on all machines.
- **Synchronized clocks.** If clocks differ by more than about a minute, running workers can be shown as `STALE`.
- **Linux.** On macOS, use `ssh HOST podly cluster status`.

[Start a worker](workers.md) on each machine, then set the mailbox in your shell.

```sh
export PODLY_MAILBOX=/mnt/cluster/mailbox
podly cluster nodes
```

## 2. Submit

`submit` copies the script and inputs to the mailbox, queues the job and prints its ID.

```sh
podly cluster submit --cmd 'make test'         # submitted brisk-fern-482
podly cluster submit --input data.csv ./run.sh
```

A script needs a shebang line unless it is a Bash script. It runs in the worker's project image, in a new folder on the worker's local disk.

```sh
#!/usr/bin/env bash
set -euo pipefail
my-tool --threads "$PODLY_CPUS" --in input/data.csv --out output/result.json
```

- `input/` contains copies of the files passed with `--input`.
- Files written to `output/` are copied back. Links are copied as links, so write the files themselves there.
- `/tmp` is private to the job.

**Resources.** The defaults are 1 CPU, 4 GB RAM, no GPU and a time limit of 4 hours. The time limit includes copying inputs and outputs.

```sh
podly cluster submit --cpus 16 --ram-gb 64 --time-limit 12h ./run.sh
podly cluster submit --gpus 1 train.py
```

`submit` fails if no online machine could run the job. `--dry-run` checks this without submitting. `--force` queues the job anyway.

```sh
podly cluster submit --dry-run --cpus 64 ./run.sh
```

The [job script reference](task-spec.md) lists everything else. `podly cluster spec` prints the same text. Project defaults go in `.podly/cluster_config.toml`.

## 3. Monitor

Jobs start in submission order when they fit. A smaller job can start before a larger one that is waiting for resources.

```sh
podly cluster status                           # running, queued and recent jobs
podly cluster status brisk-fern-482            # one job, including why it is waiting
podly cluster logs -f brisk-fern-482           # follow its output
podly cluster dashboard                        # live view of machines and jobs
```

**In scripts,** wait for the job and check the exit code. 0 means that the job succeeded. The other codes are listed in the [reference](task-spec.md#quick-start).

```sh
podly cluster submit --cmd 'make test' --wait
podly cluster wait brisk-fern-482
```

## 4. How a job ends

**If the script exits by itself, its outputs are copied back, whatever the exit code. If podly stops the job, copying stops and the job's folder stays on the worker.**

| What happened | Result | Outputs |
|---|---|---|
| The script exited with 0 | `succeeded` | Copied back |
| The script exited with another code or was killed | `failed` | Copied back |
| An output could not be copied, or a `--require-output` file is missing | `failed` | The rest is copied back. The folder stays on the worker |
| The job could not start, for example because an input is missing | `failed` | None |
| You canceled the job or stopped its worker | `canceled` | Stay on the worker |
| The job reached its time limit | `timed_out` | Stay on the worker |
| The worker died | `crashed` | Stay on the worker |

```sh
podly cluster status brisk-fern-482            # the result, the reason and what to do next
podly cluster logs brisk-fern-482 --stderr
```

- **Logs** are always copied back. The log of a crashed job can be incomplete.
- **Background processes** that are still running 30 seconds after the script exits are stopped. The result then has a warning, because files they were writing may be incomplete.
- **Exit code 137** or signal 9 often means that the job ran out of memory. Reserve more with `--ram-gb`.
- **Results are final.** A job never runs twice. To run it again, submit a copy:

```sh
podly cluster resubmit brisk-fern-482
```

## 5. Stop a job

```sh
podly cluster cancel brisk-fern-482
```

The effect depends on the job's state. The time limit and `podly worker stop` work the same way.

| State | `podly cluster cancel` | Time limit | `podly worker stop` |
|---|---|---|---|
| queued | Canceled immediately. Never starts | Not counted yet | No effect. Another worker can run it |
| staging | Canceled. Never starts | Timed out. Never starts | Like cancel |
| running | `SIGTERM`, then `SIGKILL` after 15 seconds | Same | Like cancel |
| finishing | Copying stops. Files already copied stay | Same | Like cancel |
| publishing | No effect | No effect | No effect |

- If the script had already failed when you stopped the copying, the result stays `failed`.
- `podly worker stop --drain` lets running jobs finish.
- A `lost` job is on a worker that stopped reporting. It may still finish. See [when a worker goes silent](workers.md#4-when-a-worker-goes-silent).

## 6. Get files that stayed on a worker

`status` shows the folder and a command that copies its outputs to the mailbox.

```text
  Not copied       /podly-scratch/lost-and-found/brisk-fern-482 on oak
  Get outputs      `podly cluster submit --node oak --cmd 'cp -r /podly-scratch/lost-and-found/brisk-fern-482/output/. output/' --wait`
```

This command is an ordinary job. You can list the folder the same way.

```sh
podly cluster submit --node oak --wait --cmd 'ls -lR /podly-scratch/lost-and-found/brisk-fern-482'
```

The folder contains all of the job's files, including copies of its inputs. After a crash, it appears there once you start a worker on that machine again.

## 7. Free space

Podly never deletes job files automatically. `cleanup` deletes them in the mailbox and on all workers.

```sh
podly cluster nodes                            # RECLAIMABLE: space each worker could free
podly cluster cleanup --older-than 30d --dry-run
podly cluster cleanup --older-than 30d         # inputs and outputs
podly cluster cleanup --older-than 30d --logs  # logs too
podly cluster cleanup brisk-fern-482           # a single job
```

- Scripts, results and the last lines of the logs are kept.
- Unfinished jobs are never deleted.
- Workers delete their folders within a minute. An unreachable worker is listed and deletes them when it is back.
- If a machine never comes back, or its worker now uses another scratch folder, delete the old `lost-and-found/` by hand.

## More

### The dashboard

`podly cluster dashboard` shows all machines and jobs. The bottom line lists the keys. The terminal must be at least 100x30 characters.

- A machine shows its load, its jobs and what it offers.
- A job shows its settings, load, output and files, and why it is waiting or failed.
- 100% is what the worker offers or the job reserved. Usage can exceed that.
- Charts cover the last ten minutes. A gap means that nothing was measured. GPU usage includes programs outside podly.

The dashboard is read-only. `podly cluster nodes`, `status` and `logs` print the same information as text. `nodes` and `status` also accept `--json`.

### What jobs share

Use workers for your own jobs or within a group that trusts each other. The container protects the machine from jobs. Jobs are only protected from each other's mistakes.

| | Protected from jobs? |
|---|---|
| The machine's files and programs | Yes, except folders you mount into the worker |
| The mailbox | It is hidden from scripts |
| Processes of the worker and other jobs | Yes, except from jobs with `--nested-podman` |
| Other jobs' files in the scratch folder | No |
| CPU, RAM, disk and GPUs | No. Reservations are not enforced |

- Keep passwords out of images, volumes, `--env` and the mailbox. Workers do not receive your dotfiles or agent logins.
- Do not start services or containers that outlive the job. Podly cannot detect or stop them.
- Never mount the machine's Podman socket into a worker. It gives jobs full control of your user account.

### Submit jobs from a sandbox

`podly run --cluster` mounts the mailbox and `podly` in the sandbox, so that an agent can submit jobs.
Set `mailbox` in `~/.config/podly/worker_config.toml` first. If the sandbox is already running without `--cluster`, run `podly stop`.
The agent can then write to the mailbox. Use this only for projects you trust with the cluster.

### GPU jobs

Each GPU is assigned to one job at a time. `CUDA_VISIBLE_DEVICES` contains its number, which matches `nvidia-smi`. It is empty for jobs without `--gpus`.
This is not enforced: a job can use another GPU by changing the variable. Jobs without `--gpus` go to machines without GPUs first.

To check the setup, submit two jobs and compare the GPUs they print.

```sh
for i in 1 2; do podly cluster submit --gpus 1 --cmd 'nvidia-smi -L; echo "using $CUDA_VISIBLE_DEVICES"; sleep 10' --wait & done; wait
```

### Jobs that run Podman

Submit them with `--nested-podman`. The worker needs the settings from [this example](../examples/nested-build-multi-user).
Each worker runs one such job at a time and [removes its containers afterwards](task-spec.md#will-my-job-have-to-wait).

**With a GPU,** the worker also needs a CDI specification. The host's file often fails inside the worker because it lists graphics files that the worker does not have.
Create one with only the compute devices and CUDA libraries, and mount it with a line in `~/.config/podly/podman-options.txt`:

```text
--volume=/srv/cdi/cuda.yaml:/etc/cdi/nvidia.yaml:ro
```

The file must be in `/etc/cdi` or `/var/run/cdi`. Podman 5.4 ignores `cdi_spec_dirs` in `containers.conf`.
If the file uses `nvidia-cdi-hook`, install that program in the worker image. In the job, run `podman run --device=nvidia.com/gpu=N`, where `N` is the assigned GPU.
