# Poddo Cluster Task Specification

Concise reference for orchestrators and subagents dispatching compute jobs with `poddo cluster`.

## 1. Quick CLI Cheatsheet

Use `poddo commands --json` for the command index and `poddo cluster submit --help` for all task options. Supply exactly one script or `--cmd`. Each `--input` needs a distinct basename.

By default, `submit` limits a task to `--wall-sec 14400` (4 hours total) and `--idle-sec 1800` (30 minutes without activity). Use `--idle-sec 0` to disable the idle limit. Both `submit --wait --timeout SEC` and `wait ID --timeout SEC` limit only the client wait. Without `--timeout`, `submit --wait` keeps waiting through mailbox visibility delays. A separate `wait` retries a missing ID for up to 60 seconds.

For automation, preview the task, capture its ID, then bound how long the client waits.

```sh
poddo cluster nodes --json
poddo cluster submit --cmd 'echo ready' --dry-run --json &&
  id=$(poddo cluster submit --cmd 'echo ready' --quiet) &&
  poddo cluster wait "$id" --timeout 300 --json
```

A dry run checks the spec, input paths and matching online nodes without copying inputs or queuing work. `submit --json` returns the ID, name and matching nodes. `submit --wait --json` returns the final result. `wait --json` returns one result for a single distinct ID or an array for multiple IDs. Exit 0 means success, 1 means task failure or task timeout, 2 means worker loss or cancellation, 3 means an ID remained invisible (`task_not_visible`), and 124 means the client stopped waiting. A wait timeout leaves the task in place. Inspect `poddo cluster status "$id" --json` before resubmitting. Invalid arguments and setup errors can also exit nonzero, with diagnostics on stderr.

Omit `task_id` in a reusable spec so each submission gets a fresh ID. An explicit ID must be unique across queued, running and finished tasks, even with `--force`.

### More examples

```sh
# Discover available nodes, CPUs, RAM, GPUs, tags, and stale status
poddo cluster nodes
poddo cluster nodes --json

# Submit an inline command or script
poddo cluster submit \
  --name my-task \
  --cpus 16 --ram-gb 64 \
  --tag avx2 \
  --shared-data datasets/my-data/ \
  --input ./config.json \
  --require-output metrics.jsonl \
  ./run.sh

# Submit using a task.json spec + script (CLI flags override JSON fields)
poddo cluster submit --spec ./task.json --input ./config.json ./run.sh

# Validate without submitting
poddo cluster submit --dry-run --cpus 16 --ram-gb 64 --cmd 'echo test'

# Wait for completion (exit 0 ok, 1 failed/timeout, 2 worker dead/canceled, 3 not visible, 124 wait timeout)
poddo cluster wait <task_id>
poddo cluster wait <id1> <id2> --any     # wake up as soon as any task completes

# Inspect queue, running tasks, live dashboard, and logs (works on host or inside sandbox)
poddo cluster status
poddo cluster status <task_id> --json
poddo cluster watch                     # live nodes + tasks dashboard (Ctrl-C to exit)
poddo cluster logs <task_id> [-f] [--stderr] [--tail 50]
poddo cluster cancel <task_id>

# Print this built-in specification from any machine with `poddo` installed
poddo cluster spec
```

### Example `--spec task.json` Submission

Write a `task.json` spec and a `run.sh` entrypoint (plus any optional `--input` files):

`task.json`:
```json
{
  "schema_version": 1,
  "name": "my-task",
  "resources": {
    "cpus": 8,
    "ram_gb": 32,
    "gpus": 0,
    "disk_gb": 20,
    "require_tags": ["avx2"]
  },
  "timeouts": {
    "wall_sec": 3600,
    "idle_sec": 600
  },
  "shared_data": ["datasets/my-data/"],
  "outputs": {
    "max_return_mb": 512,
    "required_files": ["metrics.jsonl"]
  }
}
```

`run.sh`:
```bash
#!/usr/bin/env bash
set -euo pipefail

my-tool run \
  --threads "$PODDO_CPUS" \
  --config ./input/config.json \
  --data ./data/datasets/my-data/input.tar.gz \
  --out ./output/
```

`config.json`:
```json
{
  "mode": "fast"
}
```

Submit with `--spec` (optional CLI flags override fields in `task.json`, useful for parameter sweeps):
```sh
poddo cluster submit --spec ./task.json --input ./config.json ./run.sh --wait
```

## 2. Task Execution Contract (`run.sh`)

Every task executes `bash ./run.sh` inside a fresh local working directory on the worker's fast scratch disk (`cwd` = work directory):

```text
./
  task.json        # immutable task spec
  runtime.json     # assigned node, cpus, ram_gb, gpus, exclusive, started_utc
  run.sh           # executable entrypoint
  input/           # bundled task inputs (copied locally)
  output/          # write returnable outputs here
  tmp/             # local scratch space (never copied to mailbox)
  data/            # read-only links to locally cached `shared_data` entries
```

**Environment variables injected into `run.sh`**

Task environment entries (`--env` or `env` in the spec) take precedence. Leave these names unset to use the worker-provided values.
- `PODDO_TASK_ID` -- unique task ID (`YYYY-MM-DD--HH-MM-SS--<hash>`; pass `--label poddo.task=$PODDO_TASK_ID` to nested Podman runs for automatic cleanup on cancel/timeout)
- `PODDO_CPUS` -- allocated CPU count
- `PODDO_RAM_GB` -- allocated RAM budget in GB
- `TMPDIR` -- points to `./tmp`
- `CUDA_VISIBLE_DEVICES` -- assigned GPU indices (e.g. `0,1`), or `""` when `gpus = 0` on a GPU node

Example `run.sh`:
```bash
#!/usr/bin/env bash
set -euo pipefail

my-tool run \
  --threads "$PODDO_CPUS" \
  --config ./input/config.json \
  --data ./data/datasets/my-data/input.tar.gz \
  --out ./output/results/
```

## 3. Strict `task.json` Schema (v1)

All paths (`shared_data`, `outputs.required_files`) MUST be relative (no leading `/`, no `.` or `..` traversal). Symlinks in `./output/` pointing outside `./output/` are rejected.

```json
{
  "schema_version": 1,
  "name": "my-task",
  "target_node": null,
  "resources": {
    "cpus": 16,
    "ram_gb": 64,
    "gpus": 0,
    "disk_gb": 100,
    "exclusive": false,
    "require_tags": ["avx2"]
  },
  "timeouts": {
    "wall_sec": 14400,
    "idle_sec": 1800
  },
  "shared_data": ["datasets/my-data/"],
  "outputs": {
    "max_return_mb": 512,
    "required_files": ["metrics.jsonl", "summary.json"]
  },
  "env": {
    "DATASET_KEY": "my-data"
  }
}
```

- **`timeouts.idle_sec`**: starts after `shared_data` staging finishes. Resets on stdout/stderr writes, `./output/` updates, or `touch ./tmp/heartbeat`. Set to `0` to disable.
- **`outputs.max_return_mb`**: small files are returned first up to the cap; oversized files stay on the worker under `<scratch>/artifacts/<task_id>/` (mounted at `/poddo-scratch/artifacts/<task_id>/` inside the worker container) and are listed in `result.json` (`omitted_large_files` + `local_artifacts_dir`).

## 4. Shared Mailbox Layout (3 Directories)

```text
/mailbox/
  nodes/<node>.json          # worker heartbeat_seq, live capacity, running_tasks
  queue/<task_id>/           # waiting tasks (staged via .tmp-<id>, atomic rename)
  tasks/<task_id>/           # claimed, running, and completed tasks
    task.json, run.sh, input/
    status.json              # live phase (staging/running/finishing) + log tails
    cancel                   # sentinel written by `poddo cluster cancel`
    stdout.log, stderr.log   # live task stdout/stderr redirected directly to mailbox
    output/                  # returned outputs (copied before result.json)
    result.json              # written atomically LAST; existence == finished
```

Terminal `status` values in `result.json`: `succeeded`, `failed`, `wall_timeout`, `idle_timeout`, `canceled`, `worker_crashed`.

## 5. Scheduling Priority & Placement

Workers poll `/mailbox/queue/` and claim matching tasks atomically (`queue/<id>` -> `tasks/<id>`). A node is considered a **GPU node** when it is registered with `--gpus auto` or `--gpus 0,1,...` (`gpus_total > 0`), not via `--tag` (registering GPUs also auto-adds the `gpu` tag).

1. **Pinned node (`--node NAME`):** only the named worker claims the task.
2. **GPU tasks (`--gpus > 0`):** only GPU nodes (`gpus_total > 0`) with enough free GPUs claim the task, assigning disjoint `CUDA_VISIBLE_DEVICES`.
3. **Non-GPU tasks (`--gpus 0`, untargeted):** prefer CPU-only nodes (`gpus_total == 0`) first. A GPU worker skips an untargeted 0-GPU task while any online CPU-only node currently has free capacity to claim it; if all CPU nodes are full (or only GPU nodes are online), the task spills onto the GPU node with `CUDA_VISIBLE_DEVICES=""`.
4. **Exclusive tasks (`--exclusive`):** while a matching exclusive task is queued, eligible workers stop claiming new shared tasks until running tasks drain, then execute the exclusive task alone.
5. **Other resources & tags (`cpus`, `ram_gb`, `disk_gb`, `--tag`):** exact capacity/tag match with no special ordering.
