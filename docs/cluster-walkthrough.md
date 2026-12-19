# Poddo Cluster Walkthrough

End-to-end guide covering multi-node setup, project `.poddo/` configuration, submitting and monitoring jobs, inspecting `/mailbox/` state transitions, and diagnosing failing tasks.

In `poddo`, nodes coordinate through a shared directory acting as an asynchronous **file mailbox** (over NFS, SSHFS, SMB, or a local directory): agents drop task jobs into `queue/`, workers atomically claim them into `tasks/`, and results land in `tasks/<id>/result.json`.

## Table of Contents

- [1. Configuring Nodes and Per-Project Settings](#1-configuring-nodes-and-per-project-settings)
  - [Per-Project Settings (`.poddo/` in Your Repo)](#per-project-settings-poddo-in-your-repo)
  - [Registering Real Nodes (One-Liner per Node)](#registering-real-nodes-one-liner-per-node)
- [2. Local 2-Node Walkthrough (No Cluster Required)](#2-local-2-node-walkthrough-no-cluster-required)
  - [Step A: Start Two Workers with Different Resources](#step-a-start-two-workers-with-different-resources)
  - [Step B: Discover Nodes](#step-b-discover-nodes)
  - [Step C: Submit Tasks (Dry-Run, Script, Shared Data, GPUs)](#step-c-submit-tasks-dry-run-script-shared-data-gpus)
  - [Step D: Check Status, Follow Logs, and Wait](#step-d-check-status-follow-logs-and-wait)
  - [Step E: Cancel a Running or Queued Task](#step-e-cancel-a-running-or-queued-task)
  - [Step F: Live Cluster Dashboard (`watch`)](#step-f-live-cluster-dashboard-watch)
- [3. How `/mailbox/` Looks Across Task States](#3-how-mailbox-looks-across-task-states)
- [4. Failure Modes and How to Diagnose Them](#4-failure-modes-and-how-to-diagnose-them)
  - [A. Non-Zero Exit Code (`failed`, wait exit `1`)](#a-non-zero-exit-code-failed-wait-exit-1)
  - [B. Missing Required Output (`failed`, wait exit `1`)](#b-missing-required-output-failed-wait-exit-1)
  - [C. Wall-Clock Timeout (`wall_timeout`, wait exit `1`)](#c-wall-clock-timeout-wall_timeout-wait-exit-1)
  - [D. Idle / Hung Process Timeout (`idle_timeout`, wait exit `1`)](#d-idle--hung-process-timeout-idle_timeout-wait-exit-1)
  - [E. Submit-Time Feasibility Rejection (Rejected Before Queueing)](#e-submit-time-feasibility-rejection-rejected-before-queueing)
  - [F. Oversized Output Files (Spilled to Local Scratch)](#f-oversized-output-files-spilled-to-local-scratch)
  - [G. Graceful vs Hard Worker Exit](#g-graceful-vs-hard-worker-exit)

## 1. Configuring Nodes and Per-Project Settings

### Per-Project Settings (`.poddo/` in Your Repo)

Workers launched from a project checkout use the same `.poddo/` directory as single-node `poddo`:

```text
my-project/
  .poddo/
    Containerfile    # optional custom image (extends localhost/poddo-base)
    allowlist.txt    # egress allowlist (replaces global allowlist)
    volumes.txt      # named persistent volumes (auto-prefixed per worker)
    cluster_config.toml  # optional safe default submission limits (cpus, ram, tags)
```

Host-privileged files (`podman-options.txt`, `worker_config.toml`) are always ignored inside `.poddo/` and live only in `~/.config/poddo/` on each host.

Example `.poddo/cluster_config.toml` (committed to the repo so all agents share sensible defaults):

```toml
default_cpus = 8
default_ram_gb = 32
default_wall_sec = 14400
default_idle_sec = 1800
default_tags = ["avx2"]
```

To apply custom project configuration on every worker node, clone or pull the repo onto each node and run `poddo worker register` from inside that checkout. Each worker automatically gets isolated persistent volumes (`poddo-worker-<name>-<vol>`), so an interactive `poddo` session and a worker container can safely coexist on the same node.

### Registering Real Nodes (One-Liner per Node)

`poddo worker register` auto-detects hostname, logical CPUs (`N - 2`), RAM (`90%`), CPU ISA (`avx512`/`avx2`), and live free scratch space. On CPU nodes, the registration command is identical; GPU nodes add `--gpus auto`.

```sh
# On every CPU node (e.g. head01, node01, node02, node03):
cd ~/src/my-project
poddo worker register \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch \
  --save

# On the GPU node (e.g. gpu01):
cd ~/src/my-project
poddo worker register \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch \
  --gpus auto \
  --save
```

Passing `--save` writes `~/.config/poddo/worker_config.toml` on that host (for example, `cpus = 32`, `ram_gb = 128`, `gpus = "auto"`) and prints the saved path. Subsequent restarts after a reboot can pass `--config ~/.config/poddo/worker_config.toml` (or omit `--config` to reuse that default path). Override auto-detected resources on any node with `--cpus`, `--ram-gb`, `--scratch-gb`, `--name`, or `--tag`.

**Scheduling priority:** A node becomes a GPU node by registering GPUs (`--gpus auto` or `--gpus 0,1`), not via `--tag`. Untargeted 0-GPU jobs prefer CPU-only nodes while any CPU node has free capacity, and automatically spill onto GPU nodes (with `CUDA_VISIBLE_DEVICES=""` masked) when CPU nodes are full or none are online. GPU jobs (`--gpus > 0`) run only on GPU nodes with disjoint GPU assignment. See `poddo cluster spec` for the full rules.

Note: `--scratch` is required explicitly (so `poddo` never silently fills `/tmp` or a missing `/scratch` mount) and should point to fast node-local storage rather than the shared mailbox mount; it holds task workdirs, local read-only `shared_data` caches, and oversized artifacts.

On a Linux head node, start the sandbox with `--cluster` to mount the writable `/mailbox`, optional read-only `/shared-data` and the `poddo` CLI. Repeat the command to re-enter. If the sandbox is already running without a mailbox, run `poddo stop` first.

```sh
cd ~/src/my-project
poddo --cluster
```

## 2. Local 2-Node Walkthrough (No Cluster Required)

You can exercise the entire cluster workflow on a single laptop using `poddo worker run` in two terminals.

### Step A: Start Two Workers with Different Resources

```sh
# Local workers execute tasks as your user. Stop here if the private directory already exists.
mkdir -m 700 /tmp/ab-demo || exit 1
mkdir /tmp/ab-demo/{mailbox,data,s1,s2}
echo "reference-dataset-v1" > /tmp/ab-demo/data/ref.txt
```

Terminal 1 (4-CPU node, AVX-512):

```sh
poddo worker run \
  --name cpu1 \
  --mailbox /tmp/ab-demo/mailbox \
  --scratch /tmp/ab-demo/s1 \
  --shared-data /tmp/ab-demo/data \
  --cpus 4 --ram-gb 16 --tag avx512
```

Terminal 2 (8-CPU + 2-GPU node):

```sh
poddo worker run \
  --name gpu1 \
  --mailbox /tmp/ab-demo/mailbox \
  --scratch /tmp/ab-demo/s2 \
  --shared-data /tmp/ab-demo/data \
  --cpus 8 --ram-gb 32 \
  --gpus 0,1
```

### Step B: Discover Nodes

Terminal 3:

```sh
export PODDO_MAILBOX=/tmp/ab-demo/mailbox
poddo cluster nodes
```

```text
NODE  STATE   CPUS  RAM      GPUS  SCRATCH  TASKS  TAGS             SEEN
cpu1  online  4/4   16/16G   -     420G     0      avx512           1s ago
gpu1  online  8/8   32/32G   2/2   420G     0      gpu,avx2         1s ago
```

The `nodes`, `submit`, `status`, `wait` and `cancel` commands support `--json`. Use `poddo commands --json` to discover their options. You can run all `poddo cluster` commands either inside an `poddo --cluster` sandbox or directly from the native host shell.

### Step C: Submit Tasks (Dry-Run, Script, Shared Data, GPUs)

```sh
# 1. Dry-run to verify matching nodes before enqueueing
poddo cluster submit --name cpu-check --cpus 2 --ram-gb 4 --cmd 'echo ok' --dry-run
# -> match: cpu1, gpu1 (2 online node(s))   [cpu1 is preferred while it has capacity; spills to gpu1 when busy]

# 2. Submit a real script with bundled input and read-only shared_data cache
cat > /tmp/ab-demo/params.json <<'EOF'
{"mode": "fast"}
EOF

cat > /tmp/ab-demo/job.sh <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "starting $PODDO_TASK_ID on $PODDO_CPUS cpus"
echo "diagnostic line" >&2
cat ./data/ref.txt ./input/params.json > ./output/summary.txt
sleep 3
echo "finished"
EOF

ID=$(poddo cluster submit -q \
  --name demo-job \
  --cpus 2 --ram-gb 4 \
  --shared-data ref.txt \
  --input /tmp/ab-demo/params.json \
  --require-output summary.txt \
  /tmp/ab-demo/job.sh)
echo "submitted: $ID"
```

Task IDs have the sortable format `YYYY-MM-DD--HH-MM-SS--<6hex>` (for example `2026-12-17--12-30-45--a1b2c3`).

### Step D: Check Status, Follow Logs, and Wait

```sh
# Cluster-wide overview (active tasks + 10 most recent finished; --all for full history)
poddo cluster status

# Detailed view for one task
poddo cluster status "$ID"

# Follow stdout live until the task finishes (use --stderr for stderr.log, --tail N for last N lines)
poddo cluster logs -f "$ID"
poddo cluster logs "$ID" --stderr

# Block until one or more tasks complete (or pass --wait directly to submit)
poddo cluster wait "$ID" --timeout 300
# Exit codes: 0 = succeeded, 1 = failed/task timeout, 2 = worker dead/canceled
# 3 = ID invisible for 60 seconds, 124 = client timeout
```

### Step E: Cancel a Running or Queued Task

```sh
SLOW_ID=$(poddo cluster submit -q --name slow-job --cpus 2 --ram-gb 4 --cmd 'echo working; sleep 300')
poddo cluster status
poddo cluster cancel "$SLOW_ID"
poddo cluster wait "$SLOW_ID"
echo "wait exit code: $?"   # -> 2 (canceled)
```

For a queued task, `cancel` claims it immediately and writes `status: "canceled"`. For a running task, `cancel` writes a `cancel` sentinel; the worker sends `SIGTERM` to the task's entire process group, escalates to `SIGKILL` after the grace window, and cleans up any nested containers labeled `poddo.task=$PODDO_TASK_ID`.

### Step F: Live Cluster Dashboard (`watch`)

Keep a live view of node capacity and active/recent tasks open in a host tmux pane:

```sh
poddo cluster watch            # refreshes nodes + tasks every 2s (Ctrl-C to exit)
poddo cluster watch -n 5 --all # 5s refresh, include all finished tasks
```

## 3. How `/mailbox/` Looks Across Task States

Every state transition uses atomic file/directory renames so no NFS locks are needed.

**1. Queued** (published atomically from `queue/.tmp-<id>` -> `queue/<id>`):

```text
/tmp/ab-demo/mailbox/
  nodes/
    cpu1.json
    gpu1.json
  queue/
    2026-12-17--12-30-45--a1b2c3/
      task.json
      run.sh
      input/params.json
  tasks/
```

**2. Running** (worker claimed via single atomic rename `queue/<id>` -> `tasks/<id>`):

```text
/tmp/ab-demo/mailbox/
  nodes/
    cpu1.json                         # cpus_free: 2, running_tasks: ["2026-12-17--12-30-45--a1b2c3"]
    gpu1.json
  queue/
  tasks/
    2026-12-17--12-30-45--a1b2c3/
      task.json
      run.sh
      input/params.json
      status.json                     # phase: "running", elapsed_sec, stdout_tail, stderr_tail
      stdout.log                      # flushed periodically
      stderr.log
```

**3. Finished** (`output/` copied first, `result.json` written atomically last):

```text
/tmp/ab-demo/mailbox/
  nodes/
    cpu1.json                         # cpus_free: 4, running_tasks: []
  tasks/
    2026-12-17--12-30-45--a1b2c3/
      task.json
      run.sh
      input/params.json
      status.json
      stdout.log
      stderr.log
      output/
        summary.txt
      result.json                     # authoritative terminal summary
```

Inspecting `result.json` and outputs directly:

```sh
cat "/tmp/ab-demo/mailbox/tasks/$ID/result.json"
cat "/tmp/ab-demo/mailbox/tasks/$ID/output/summary.txt"
```

## 4. Failure Modes and How to Diagnose Them

Every failing task still writes `stdout.log`, `stderr.log`, any partial `output/` files, and a `result.json` with `status`, `exit_code`, `error`, and `stderr_tail`.

### A. Non-Zero Exit Code (`failed`, wait exit `1`)

```sh
poddo cluster submit --name bad-exit --cpus 1 --ram-gb 1 \
  --cmd 'echo "before crash"; echo "fatal: missing input column" >&2; exit 7' --wait
```

`cluster wait` prints the status, error, and `stderr_tail` inline:

```text
2026-12-17--12-35-01--9f4c12  failed  node=cpu1  wall=0s  outputs=0
  error:    run.sh exited with code 7
  stderr tail:
    fatal: missing input column
  result:   /tmp/ab-demo/mailbox/tasks/2026-12-17--12-35-01--9f4c12/result.json
  next:     poddo cluster logs 2026-12-17--12-35-01--9f4c12 [--stderr]  |  poddo cluster status 2026-12-17--12-35-01--9f4c12
```

Inspect full logs afterward with:

```sh
poddo cluster status <TASK_ID>
poddo cluster logs <TASK_ID>
poddo cluster logs <TASK_ID> --stderr
```

### B. Missing Required Output (`failed`, wait exit `1`)

Even when `run.sh` exits `0`, omitting a `--require-output` file marks the task `failed`:

```sh
poddo cluster submit --name missing-out --cpus 1 --ram-gb 1 \
  --require-output metrics.json \
  --cmd 'echo "ran ok, forgot to write metrics.json"' --wait
# -> failed  error: missing required output file `metrics.json`
```

### C. Wall-Clock Timeout (`wall_timeout`, wait exit `1`)

```sh
poddo cluster submit --name wall-hang --cpus 1 --ram-gb 1 \
  --wall-sec 3 --idle-sec 0 \
  --cmd 'echo "working forever"; sleep 60' --wait
# -> wall_timeout  error: exceeded wall_sec limit (3s)
```

The worker kills the entire process group (including forked grandchildren) and cleans up labeled nested containers.

### D. Idle / Hung Process Timeout (`idle_timeout`, wait exit `1`)

```sh
poddo cluster submit --name silent-hang --cpus 1 --ram-gb 1 \
  --wall-sec 60 --idle-sec 3 \
  --cmd 'sleep 30' --wait
# -> idle_timeout  error: no output or activity for 3s
```

Any stdout/stderr write, file update under `./output/`, or `touch ./tmp/heartbeat` resets the idle timer.

### E. Submit-Time Feasibility Rejection (Rejected Before Queueing)

```sh
poddo cluster submit --name impossible --gpus 4 --cpus 1 --ram-gb 1 --cmd 'true'
```

```text
poddo: no online worker node can satisfy task `impossible` (pass --force to queue anyway):
  - cpu1: gpus 0 < 4
  - gpu1: gpus 2 < 4
```

### F. Oversized Output Files (Spilled to Local Scratch)

When outputs exceed `outputs.max_return_mb` (default `512` MB, configurable in `task.json` or `.poddo/cluster_config.toml`), small files are copied to `/mailbox/tasks/<id>/output/` first; oversized files remain on the worker under `<scratch>/artifacts/<id>/output/` and are reported in `poddo cluster status <id>` and `result.json`:

```sh
cat > /tmp/ab-demo/small_cap.json <<'EOF'
{
  "schema_version": 1,
  "name": "big-out",
  "resources": { "cpus": 1, "ram_gb": 1 },
  "outputs": { "max_return_mb": 1 }
}
EOF
poddo cluster submit --spec /tmp/ab-demo/small_cap.json \
  --cmd 'echo small > ./output/small.txt && dd if=/dev/zero of=./output/huge.bin bs=1048576 count=2 2>/dev/null' \
  --wait
poddo cluster status <TASK_ID>
# Output files:     small.txt
# Oversized files:  huge.bin
# Local artifacts:  cpu1:/tmp/ab-demo/s1/artifacts/<TASK_ID>
```

### G. Graceful vs Hard Worker Exit

- **Graceful stop (`Ctrl-C` / `SIGTERM` / `poddo worker unregister`):** the worker immediately writes `state: "offline"` to `nodes/<name>.json`, so `cluster nodes` reflects `offline` right away.
- **Hard crash (`SIGKILL` / host reboot):** `cluster nodes` flags the node `STALE` after 90s; `cluster wait` fails fast (exit `2`) if `heartbeat_seq` freezes for 180s; when the worker restarts, it marks orphaned running tasks `worker_crashed` so nothing hangs silently.
