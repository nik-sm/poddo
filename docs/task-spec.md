# Job scripts and task.json

This page describes how to write, submit and check a job. `podly cluster submit --help` lists all options. `podly commands --json` lists all commands.
JSON fields and environment variables use the word "task" for a job.

## Quick start

```sh
podly cluster nodes --json                                            # list the machines
podly cluster submit --dry-run --json --cmd 'echo ready'              # check that a machine could run it
id=$(podly cluster submit --quiet --cmd 'echo ready > output/note')   # prints only the ID
podly cluster wait "$id" --timeout 10m --json                         # blocks, then prints the result
podly cluster status "$id" --json | jq -r .output_directory           # where the outputs are
```

An empty directory becomes a mailbox when the first worker starts. Until then, `podly cluster nodes --json` exits with code 1, explains the problem on stderr and leaves stdout empty. An initialized mailbox with no visible workers returns `[]` and exits with code 0.

Exit codes of `wait` and `submit --wait`:

| Code | Meaning |
|---|---|
| 0 | Succeeded |
| 1 | Failed or timed out. For `submit`, also if no machine matches |
| 2 | Canceled, or its worker is lost, crashed or `cleanup_unconfirmed`. Also an invalid option |
| 3 | No such job (`task_not_visible`) or no readable mailbox (`mailbox_unreadable`) for 60 seconds |
| 4 | No live worker could run it for 60 seconds (`no_worker`). It stays queued |
| 124 | Your `--timeout` expired. The job continues |

After an error, look at `podly cluster status ID --json` before you submit again. After 4 or 124 the job still exists.

## The script

Any script works if its first line names a program in the worker's image, such as `#!/usr/bin/env python3`.
Without a shebang line, it runs in Bash. `--cmd` takes a Bash command instead of a script, and runs it with `set -euo pipefail`.

It starts in a new folder on the worker's local disk:

```text
run.sh        your script, always under this name
input/        copies of what you passed with --input
output/       files written here are copied back
data/         copies of what you named with --shared-data
tmp/          the same as /tmp, private to this job
task.json     the job as submitted
runtime.json  node, cpus, ram_gb, gpus, exclusive, started_utc
```

| Variable | Value |
|---|---|
| `PODLY_TASK_ID` | The job's ID |
| `PODLY_CPUS`, `PODLY_RAM_GB` | The CPUs and RAM it reserved |
| `CUDA_VISIBLE_DEVICES` | Its GPUs, such as `0,1`. Empty without `--gpus` |
| `CUDA_DEVICE_ORDER` | `PCI_BUS_ID`, so that numbers match `nvidia-smi` |
| `TMPDIR` | `/tmp` |

Variables from `--env` override these, so do not use these names.

```sh
#!/usr/bin/env bash
set -euo pipefail
my-tool --threads "$PODLY_CPUS" --config input/config.json --data data/datasets/my-data --out output/
```

**Outputs.** If the script exits by itself, all files in `output/` are copied back, whatever the exit code. Empty folders are not copied.
Links are copied as links, so write the files themselves to `output/`.
If a file cannot be read or its name is not UTF-8, the other files are copied, the job fails and the file stays on the worker.
With `--require-output FILE`, the job fails if that file is missing.

**Inputs.** `--input PATH` copies a file or folder to `input/`. Links are replaced by the files they point to. Each input needs a different name.

**Shared data.** `--shared-data PATH` copies a dataset, relative to the worker's shared data folder, to `data/`. The copy counts against the time limit and the scratch disk.
To read a large dataset without copying it, use the path `/shared-data`, and select machines that have it with `--node` or `--tag`.

**Background processes.** End the script with `wait`. Processes still running 30 seconds after the script exits are stopped, and the result has a warning.

**Stopping.** On cancellation or at the time limit, the script receives `SIGTERM`, and `SIGKILL` 15 seconds later. Its outputs stay on the worker. `podly cluster status ID` shows how to get them.
[Stop a job](jobs.md#5-stop-a-job) describes the effect in each state.

**Limits.** Reservations decide which jobs fit on a machine. They are not enforced. A job that uses more RAM than it reserved can cause other jobs to fail.

**Isolation.** Jobs on a machine can read each other's files in the scratch folder. They cannot access the mailbox. They cannot access each other's processes, except with `--nested-podman`.

## Submitting

- `--time-limit` defaults to `4h` and includes copying inputs and outputs.
- `--name` is only a label. Other commands take the ID that `submit` prints.
- `submit` fails if no online machine matches. `--force` queues the job anyway, with the same requirements.
- `--dry-run` copies and queues nothing. It checks only the top level of input folders.
- `submit --json` prints the ID and the matching machines. With `--wait` it prints the result.

Omitted settings come from `.podly/cluster_config.toml` in the project, then from the built-in defaults: 1 CPU, 4 GB RAM, 1 GB scratch, no GPU.
Options override `task.json`, which overrides both.

### task.json

`podly cluster submit --spec task.json ./run.sh` reads settings from a file. All fields are optional. Unknown or repeated fields are errors.

```json
{
  "name": "my-task",
  "target_node": null,
  "resources": {
    "cpus": 16,
    "ram_gb": 64,
    "gpus": 0,
    "disk_gb": 100,
    "exclusive": false,
    "nested_podman": false,
    "require_tags": ["avx2"]
  },
  "time_limit_sec": 14400,
  "shared_data": ["datasets/my-data/"],
  "outputs": {
    "required_files": ["metrics.jsonl"]
  },
  "env": {
    "DATASET_KEY": "my-data"
  }
}
```

- `"target_node": null` clears a project's default machine.
- `--tag` replaces `require_tags`. `--env` changes single variables. `--shared-data` and `--require-output` add to their lists.
- Paths are relative, without `.` or `..`.
- `task_id` is optional. By default each submission gets a new ID. An ID can be used only once. Set it if the submitting program could exit before it reads the ID.

## Will my job have to wait?

Jobs start in submission order when they fit.
Smaller jobs can repeatedly start before a large one. `--exclusive` prevents this, because one machine then stops taking jobs submitted later.

- `--node NAME`: only that machine.
- `--gpus N`: only machines with enough free GPUs. Each GPU goes to one job at a time.
- Without `--gpus`: machines without GPUs first, then the others.
- `--tag TAG`: only machines with that tag. Workers set `x86_64` or `aarch64`, `avx2`, `avx512`, and `cpu` or `gpu` automatically.
- `--exclusive`: no other job runs on the machine at the same time. If all machines are busy, one finishes its jobs first and takes no later ones.
- `--nested-podman`: for jobs that run Podman. Each capable machine runs one of these at a time, alongside ordinary jobs.
  Containers and volumes are removed afterwards. Images are kept. Write results to `output/`, for example with `podman run -v "$PWD/output:/results" …`.
  Use Podman only with this option, and only with its default storage.

The JSON of `submit`, `--dry-run` and, while the job is queued, `status` lists the machines:

| Field | Meaning |
|---|---|
| `matching_nodes` | Online and able to run it at some point |
| `available_nodes` | Could start it now |
| `blocked_nodes` | Match, but cannot start it yet, with the reason, such as `nested_podman_busy` |
| `mismatches` | Cannot run it, with the reason |

In `status ID --json` these are under `scheduling`. These commands reserve nothing.

## Reading the state

Read `state` in `podly cluster status ID --json`.

| `state` | Meaning |
|---|---|
| `queued` | Waiting for a machine |
| `starting`, `staging`, `running`, `finishing`, `publishing` | A worker has it |
| `lost` | Its worker stopped reporting or was replaced. The job may still finish |
| `cleanup_unconfirmed` | Some of its processes may still be running. Check that machine |
| `succeeded`, `failed`, `timed_out`, `canceled` | Finished |
| `crashed` | Its worker died. The script may have run partly |

**A job never runs twice.** To run it again, check what the first run did, then submit a copy with `podly cluster resubmit ID`.

Once `result` is not null, it is final:

| Field | Meaning |
|---|---|
| `status` | `succeeded`, `failed`, `timed_out`, `canceled` or `crashed` |
| `exit_code`, `error` | The script's exit code, and the reason as text |
| `output_files`, `output_sizes` | The files copied back, and their sizes in bytes in the same order |
| `warnings` | Problems that did not change the result |
| `output_error` | Why output files or part of the log could not be copied |
| `local_artifacts_dir` | The folder on the worker with files that were not copied, or null. In the worker, `/podly-scratch` is the scratch folder |
| `stdout_tail`, `stderr_tail` | The last lines of output |
| `elapsed_sec`, `finished_utc` | Empty or zero for a crashed job |

`wait --json` prints one result for one ID and a list for several. `status --json` adds `output_directory`, which is null after a cleanup.

## Other commands

```sh
podly cluster status [--all]                 # running jobs, the next 20 queued and the latest 10 finished
podly cluster logs ID [-f] [--stderr] [--tail 50]
podly cluster wait ID1 ID2 --any             # returns when the first one finishes
podly cluster cancel ID... --json
podly cluster cleanup ID... --dry-run        # delete inputs and outputs, keep logs and results
podly cluster cleanup --older-than 30d --yes # add --logs to delete the logs too
```

To list every job, pass `--all`, also with `--json`. If queued jobs are omitted, a message on stderr says so.

`cancel` and `cleanup` process each ID separately and exit 1 if any fails. With `--json` they print one outcome per ID:
`canceled_queued`, `signaled_running` or `already_finished` for `cancel`, and `would_remove`, `removed` or `nothing_to_remove` for `cleanup`.
Copy the outputs you need before a cleanup. Podly never deletes them automatically.

## Files in the mailbox

Use the commands to read jobs. Folders can be incomplete or unused, and only the schedule records which ones are valid. Do not edit files in the mailbox.

| Path | Purpose |
|---|---|
| `schedule-v1/` | Every decision about jobs and workers, in a [Podly database](database.md) |
| `bookmark/current` | A copy of the current state, so that commands start faster. Safe to delete |
| `bundles/` | Submitted scripts and inputs |
| `live/` | Heartbeats, and logs of jobs that still run |
| `delivery/` | Results, final logs and outputs |
