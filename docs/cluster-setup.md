# Cluster Setup & Verification Guide

This guide covers setting up `poddo` across multiple Linux compute nodes (for example, `head01`, `node01`-`node04`, and `gpu01`) sharing a single file mailbox directory (NFS, SSHFS, SMB, or a local directory for single-machine testing).

## 1. Build and Install

Build a static Linux binary (`x86_64-unknown-linux-musl`) when deploying across hosts with older glibc and newer container images (Debian 13), so the exact same `poddo` binary runs on the host and bind-mounted inside containers:

```sh
# Local build (macOS or Linux)
cargo build --release
cp target/release/poddo ~/.local/bin/poddo

# Static Linux binary (cross-compile or build on Linux with musl target)
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
# Copy target/x86_64-unknown-linux-musl/release/poddo to ~/.local/bin/poddo on each node
```

## 2. Host Prerequisites (Run Once Per Node)

1. **Podman >= 4.3** (rootless):
   ```sh
   sudo dnf install -y podman   # AlmaLinux / RHEL / Fedora
   sudo apt install -y podman   # Ubuntu / Debian
   ```
2. **Keep rootless containers alive after SSH logout:**
   ```sh
   sudo loginctl enable-linger "$USER"
   ```
3. **SELinux (enforcing hosts like RHEL / AlmaLinux / Fedora) and optional capabilities:**
   Pass host Podman flags either per command (for example `poddo --cap-add=SETUID --cap-add=SETGID --cap-add=SYS_CHROOT ...`) or persist them for all sandboxes and workers in `~/.config/poddo/podman-options.txt`:
   ```sh
   mkdir -p ~/.config/poddo
   # Required on SELinux-enforcing hosts:
   echo '--security-opt=label=disable' >> ~/.config/poddo/podman-options.txt

   # Optional: only if tasks run nested rootless Podman (e.g. nested container builds):
   printf '%s\n' --cap-add=SETUID --cap-add=SETGID --cap-add=SYS_CHROOT \
     >> ~/.config/poddo/podman-options.txt
   ```
4. **Shared mailbox & read-only data mount (transport-agnostic):**
   - **NFS:** Mount the shared export on all nodes (e.g. `/mnt/cluster/mailbox` `rw`, `/mnt/cluster/data` `ro`). Ensure your host user can read/write `/mnt/cluster/mailbox` (rootless Podman maps container uid `1000` to your host UID via `--userns keep-id`).
   - **SSHFS:** Any POSIX shared mount supporting atomic cross-directory `rename` works. Mount with `-o cache=no,entry_timeout=1` so workers observe new tasks immediately.
   - **Important:** The shared mailbox must be a single authoritative filesystem (NFS, SSHFS, SMB, Lustre/GPFS, or local dir). Async eventually-consistent mirrors (e.g. Syncthing) cannot guarantee atomic claiming.
5. **Fast node-local scratch directory (`--scratch`):**
   `poddo` never assumes `/scratch` or `/tmp` has enough space, so `--scratch` must be passed explicitly (or set in `worker_config.toml`).
   **Why `--scratch` is separate from `/mailbox`:** `/mailbox` lives on the slow shared network mount used for small control files and returned outputs, whereas `--scratch` lives on each node's fast local disk and holds three node-local things:
   - Live task working directories (`work/<task_id>/` and `TMPDIR=./tmp`) so heavy temporary I/O stays off the shared network mount.
   - Per-node read-only caches of large `--shared-data` datasets (`cache/`) so repeated tasks read at local disk speed.
   - Oversized task outputs exceeding `outputs.max_return_mb` (`artifacts/<task_id>/`) so one huge job never fills the shared mailbox.

   Create a writable directory on fast local storage on each node (for example `/scratch/poddo-scratch` on a dedicated server, or `~/poddo-scratch` on a workstation):
   ```sh
   mkdir -p /scratch/poddo-scratch   # or ~/poddo-scratch
   ```
6. **NVIDIA GPUs (GPU nodes only):**
   Generate the CDI specification once as root:
   ```sh
   sudo nvidia-ctk cdi generate --output=/etc/cdi/nvidia.yaml
   ```

## 3. Configuration Files & Priority

Priority is always:

`CLI arguments > local .poddo/ > global ~/.config/poddo/ > built-in defaults`

- **Host-only worker config (`~/.config/poddo/worker_config.toml`, or pass `--config FILE` explicitly):**
  ```toml
  name = "node01"
  project = "/srv/my-project"  # optional directory containing .poddo/
  mailbox = "/mnt/cluster/mailbox"
  shared_data = "/mnt/cluster/data"
  scratch = "/scratch/poddo-scratch"
  scratch_gb = 500             # optional soft scratch storage budget in GB for disk_gb reservations
  cpus = 32
  ram_gb = 128
  gpus = "none"                # "none", "auto", or "0,1"
  tags = ["avx2"]
  offline = false              # true -> worker container runs with --network none
  auto_mount_cluster = false   # head node only: true auto-mounts /mailbox + /shared-data into bare `poddo`
  ```
- **Optional project-local submission defaults (`.poddo/cluster_config.toml`):**
  These are TOML keys inside `.poddo/cluster_config.toml` (not shell environment variables) that set default `poddo cluster submit` limits for a repository. Host paths and device options are rejected here for security.
  ```toml
  default_node = "node01"
  default_cpus = 8
  default_ram_gb = 32
  default_gpus = 0
  default_disk_gb = 20
  default_wall_sec = 14400
  default_idle_sec = 1800
  default_tags = ["avx2"]
  max_return_mb = 512
  ```

## 4. Registering Worker Nodes

Use `--project DIR` on doctor and register to override the saved project. With neither setting, Poddo looks for `.poddo/` above the current directory. Review its Containerfile, allowlist, environment and volumes first. Doctor reports missing bind sources by line in the host's `podman-options.txt`.

```sh
# 1. Verify host prerequisites (Podman, linger, SELinux, mailbox rename, scratch, GPUs)
poddo worker doctor --project /srv/my-project \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch

# 2. Register and start the worker container (persists ~/.config/poddo/worker_config.toml with --save)
poddo worker register --project /srv/my-project \
  --name node01 \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch \
  --cpus 32 --ram-gb 128 --scratch-gb 500 \
  --save

# On a GPU node (gpu01):
poddo worker register \
  --name gpu01 \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch \
  --gpus auto \
  --save
```

After a reboot, re-register explicitly with `--config` (or omit `--config` to reuse `~/.config/poddo/worker_config.toml`):

```sh
poddo worker register --config ~/.config/poddo/worker_config.toml
```

Worker management commands:
```sh
poddo worker logs -f        # stream worker daemon logs
poddo worker shell          # open shell inside worker container
poddo worker unregister     # stop/remove worker container and mark node offline in mailbox (leaves worker_config.toml untouched)
```

If an interrupted older release left an empty lock directory, confirm registration has stopped and use `poddo worker unregister --force --name node01`. This removes the worker and marks it offline. Current file locks release when the process exits.

### Offline workers

Follow the [image transfer example](../examples/README.md#offline-image-transfer) before registration. Export and import discover the current checkout independently of the worker configuration. Copy the project files separately and keep the project ID and Containerfile consistent across hosts.

### Waiting on shared mailboxes

The same lookup retries apply to SSHFS, NFS, SMB and local directories. A missing ID is checked again after 0.5, 1, 2 and then 4 seconds at a time. Standalone `wait` exits with code 3 and JSON error `task_not_visible` after 60 seconds of continuous absence. `submit --wait` knows the submission succeeded and has no visibility cutoff. Both accept `--timeout SEC` to stop waiting with code 124 while leaving the task in place. Permission failures and disconnected mounts can still produce I/O errors. Check the mailbox before resubmitting.

## 5. Interactive Orchestrator Session (`head01`)

By default, a new `poddo` sandbox has no cluster access. Start it with `poddo --cluster` or set `auto_mount_cluster = true` on the head node to mount `/mailbox` (read/write), `/usr/local/bin/poddo` (read-only) and, when configured, `/shared-data` (read-only). Stop an existing standalone sandbox first so the new mounts take effect.

```sh
cd ~/src/my-project
poddo --cluster
# Or set `auto_mount_cluster = true` in ~/.config/poddo/worker_config.toml
# on head01 so bare `poddo` mounts /mailbox and /shared-data automatically.
```

`head01` can also run `poddo worker register` alongside the interactive sandbox -- worker containers use distinct names (`poddo-worker-<name>`) and distinct persistent volume prefixes (`poddo-worker-<name>-<vol>`) so nested Podman storage never collides.

---

## 6. Step-by-Step Verification Checklist

### Phase 1: Laptop / Single-Node Smoke Test (No Podman Needed, ~5 min)

```sh
# 1. Automated Rust unit, sandbox, concurrency, race, and fault suite
cargo test

# 2. Simulate a 2-node cluster (1 CPU node + 1 GPU node) locally
# Local workers execute tasks as your user. Stop here if the private directory already exists.
mkdir -m 700 /tmp/ab-test || exit 1
mkdir /tmp/ab-test/{mailbox,shared_data,s1,s2}
echo "test-payload" > /tmp/ab-test/shared_data/test.txt

# Terminal 1 (CPU worker):
poddo worker run --name cpu1 --mailbox /tmp/ab-test/mailbox --scratch /tmp/ab-test/s1 \
  --shared-data /tmp/ab-test/shared_data --cpus 4 --ram-gb 16 --scratch-gb 50 --tag avx512

# Terminal 2 (simulated 2-GPU worker):
poddo worker run --name gpu1 --mailbox /tmp/ab-test/mailbox --scratch /tmp/ab-test/s2 \
  --shared-data /tmp/ab-test/shared_data --cpus 4 --ram-gb 16 --gpus 0,1 --tag gpu

# Terminal 3 (client checks):
export PODDO_MAILBOX=/tmp/ab-test/mailbox
poddo cluster nodes
poddo cluster submit --name ok-test --cpus 2 --ram-gb 4 --shared-data test.txt \
  --require-output out.txt --cmd 'cat ./data/test.txt > ./output/out.txt && echo $PODDO_TASK_ID:$PODDO_CPUS' --wait
poddo cluster submit --name gpu-test --cpus 1 --ram-gb 2 --gpus 1 \
  --cmd 'echo "gpus=$CUDA_VISIBLE_DEVICES"' --wait
poddo cluster submit --name excl-test --cpus 2 --ram-gb 4 --exclusive --cmd 'sleep 2 && echo done' --wait
poddo cluster submit --name fail-test --cpus 1 --ram-gb 2 --cmd 'echo boom >&2; exit 42' --wait || echo "expected exit $?"
poddo cluster submit --name hang-test --cpus 1 --ram-gb 2 --wall-sec 2 --cmd 'sleep 30' --wait || echo "expected exit $?"
ID=$(poddo cluster submit -q --name cancel-test --cpus 1 --ram-gb 2 --cmd 'sleep 30')
sleep 1 && poddo cluster cancel "$ID" && poddo cluster wait "$ID" || echo "expected exit $?"
poddo cluster status
poddo cluster watch            # live nodes + tasks dashboard (Ctrl-C to exit)
```

### Phase 2: Two Cluster CPU Nodes Over Real NFS (`head01` + `node01`, ~10 min)

First copy the static Linux `poddo` binary to `~/.local/bin/poddo` on both `head01` and `node01`.

**On `node01` (host shell):**
```sh
cd ~/src/my-project

# Check prerequisites and resolve any FAIL lines using the printed `fix:` commands
poddo worker doctor --project "$PWD" \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch

# Register worker container and save ~/.config/poddo/worker_config.toml
poddo worker register --project "$PWD" \
  --name node01 \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch \
  --save
```

**On `head01` (host shell):**
```sh
cd ~/src/my-project

# Register head01 as a worker alongside your interactive sandbox (leave headroom for local work)
poddo worker register \
  --name head01 \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch \
  --cpus 16 --ram-gb 64 \
  --save

# Launch the interactive orchestrator sandbox with /mailbox and /shared-data mounted
poddo --cluster
```

**Inside the `head01` sandbox:**
```sh
# Confirm both head01 and node01 are online
poddo cluster nodes

# Run twice against --shared-data to confirm fast local cache hit on the second run
poddo cluster submit --name cache-test --node node01 --cpus 2 --ram-gb 4 \
  --shared-data test.txt --cmd 'wc -c ./data/test.txt > ./output/bytes.txt' --wait

# Verify exclusive mode drains active jobs and shows `1*` in TASKS
ID_S=$(poddo cluster submit -q --name shared --node node01 --cpus 2 --ram-gb 4 --cmd 'sleep 10')
ID_E=$(poddo cluster submit -q --name excl --node node01 --cpus 2 --ram-gb 4 --exclusive --cmd 'sleep 5')
poddo cluster nodes
poddo cluster wait "$ID_S" "$ID_E"

# Launch a long task to test crash recovery (next block kills node01's container)
CRASH_ID=$(poddo cluster submit -q --name crash-test --node node01 --cpus 1 --ram-gb 2 --cmd 'sleep 60')
```

**Back on `node01` (host shell) -- test hard crash recovery and clean unregister:**
```sh
# Simulate an abrupt worker crash, then restart -> orphaned task transitions to worker_crashed
podman kill poddo-worker-node01
poddo worker register --config ~/.config/poddo/worker_config.toml

# Clean teardown -> confirm zero leftover containers/networks
poddo worker unregister
podman ps -a --filter name=poddo-worker-node01
```

**Inside the `head01` sandbox:**
```sh
# Confirm the orphaned task reported worker_crashed in status
poddo cluster status "$CRASH_ID"
```

### Phase 3: GPU Node (`gpu01`, e.g. 2x NVIDIA GPU, ~10 min)

**On `gpu01` (host shell):**
```sh
cd ~/src/my-project

# Verify NVIDIA CDI and in-container `nvidia-smi -L` (run printed `nvidia-ctk cdi generate` fix if needed)
poddo worker doctor \
  --gpus auto \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch

# Register GPU worker (untargeted 0-GPU jobs prefer CPU nodes first and spill onto gpu01 when CPU nodes are full)
poddo worker register \
  --name gpu01 \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch \
  --gpus auto \
  --save
```

**Inside the `head01` sandbox:**
```sh
# Confirm gpu01 is online with 2/2 GPUs free
poddo cluster nodes

# Submit 2 concurrent GPU tasks (1 + 1 = 2 GPUs) -> verify disjoint CUDA_VISIBLE_DEVICES covering 0,1
ID1=$(poddo cluster submit -q --gpus 1 --cpus 4 --ram-gb 16 --cmd 'echo "$CUDA_VISIBLE_DEVICES" > ./output/g; nvidia-smi -L >> ./output/g; sleep 10')
ID2=$(poddo cluster submit -q --gpus 1 --cpus 4 --ram-gb 16 --cmd 'echo "$CUDA_VISIBLE_DEVICES" > ./output/g; nvidia-smi -L >> ./output/g; sleep 10')
poddo cluster nodes        # should show 0/2 GPUs free while running
poddo cluster wait "$ID1" "$ID2"
head -n 1 "/mailbox/tasks/$ID1/output/g" "/mailbox/tasks/$ID2/output/g"

# Confirm 0-GPU task pinned to gpu01 gets CUDA_VISIBLE_DEVICES="" (masked)
poddo cluster submit --node gpu01 --gpus 0 --cpus 1 --ram-gb 2 \
  --cmd 'echo "CUDA=[$CUDA_VISIBLE_DEVICES]"' --wait

# Confirm impossible GPU count fails immediately at submit time (gpus 2 < 3)
poddo cluster submit --gpus 3 --cpus 1 --ram-gb 2 --cmd 'true' || echo "rejected as expected"
```

**On `gpu01` (host shell):**
```sh
# Clean teardown (leaves ~/.config/poddo/worker_config.toml intact)
poddo worker unregister
```
