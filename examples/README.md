# Examples

## CLI tour

From the repository root, run the following to view examples of help, tables, JSON, raw logs, and expected error codes.

```sh
cargo build --locked && bash examples/cli-tour.sh
```

The tour demonstrates cluster scheduling directly on the host. It starts `poddo worker run` as a local background process, executing the example tasks as your user. The worker and the cluster commands communicate through the same temporary mailbox, configured via `PODDO_MAILBOX`. The tour also creates a private temporary project, configuration and state directory, then stops the worker and removes the temporary files. The read-only `ls` and `worker doctor` checks can report host Podman errors. The remaining examples work without Podman.

For normal sandboxed cluster usage, follow the [cluster setup guide](../docs/cluster-setup.md). Run `poddo worker register` on each worker host to start a sandboxed worker, and use `poddo --cluster` to open an interactive sandbox with access to the shared mailbox.

## Project configurations

Each folder holds a sample `.poddo/` project configuration:

- `cluster-gpu/`: project-local cluster submission defaults (`cluster_config.toml`) and persistent Python/ML caches (`volumes.txt`).
- `local-llm/`: connect to a LAN LiteLLM server and install the `pi` coding agent.
- `nested-build-single-user/`: build single-user OCI images with rootless Podman inside the sandbox.
- `nested-build-multi-user/`: build and run multi-user OCI images with rootless Podman inside the sandbox.

## Applying an Example to Your Project

Copy the example's files into your project's `.poddo/` directory, review them, and start `poddo`. For example, to apply `nested-build-multi-user`:

```sh
cd ~/src/my-project
mkdir -p .poddo
cp /path/to/poddo/examples/nested-build-multi-user/* .poddo/
poddo describe
poddo --cap-add=SETUID --cap-add=SETGID --cap-add=SYS_CHROOT
```

## Offline image transfer

On the connected host, run the following from a reviewed checkout with a `.poddo/Containerfile`. To use a stable tag across paths, put `gpu-tools` in `.poddo/name` before building. If the checkout directories have different basenames, put the same unique ID in `.poddo/project-id` on both hosts before the first build.

```sh
cd /src/my-project
poddo images export /media/transfer/poddo.tar
```

Transfer the archive and the same project revision to the offline host. Import from its checkout so Poddo can assign the correct local tag even when the path differs. Only load trusted archives. Import replaces the base and proxy tags and checks project and recipe labels before assigning the local project tag.

```sh
cd /srv/my-project
poddo images import /media/transfer/poddo.tar
poddo worker doctor --project "$PWD" --mailbox /mnt/cluster/mailbox --scratch /scratch/poddo
poddo worker register --project "$PWD" --mailbox /mnt/cluster/mailbox --scratch /scratch/poddo --offline --save
```

On the head node with the same mailbox configured, bound the client wait independently of the task runtime.

```sh
poddo cluster submit --cmd 'echo ready' --wait --timeout 300 --json
```

See [waiting on shared mailboxes](../docs/cluster-setup.md#waiting-on-shared-mailboxes) for SSHFS and NFS behavior and exit codes.

## Single-Node GPU Passthrough

GPU devices are passed from the host via NVIDIA CDI (never from `.poddo/`):

```sh
# One-time host setup (requires nvidia-container-toolkit)
sudo nvidia-ctk cdi generate --output=/etc/cdi/nvidia.yaml

# Expose all host GPUs (or nvidia.com/gpu=0 for one GPU) to a standalone sandbox
poddo --device=nvidia.com/gpu=all -- nvidia-smi

# Or enable by default for every sandbox on this host:
echo '--device=nvidia.com/gpu=all' >> ~/.config/poddo/podman-options.txt
```

## Multi-Node Cluster & GPU Workers

Copy `examples/cluster-gpu/*` into `.poddo/`, register your worker nodes on the host, and dispatch jobs from a head node launched with `poddo --cluster` (see [docs/cluster-setup.md](../docs/cluster-setup.md) and [docs/cluster-walkthrough.md](../docs/cluster-walkthrough.md)):

```sh
# On a GPU worker host:
poddo worker register \
  --name gpu01 \
  --mailbox /mnt/cluster/mailbox \
  --shared-data /mnt/cluster/data \
  --scratch /scratch/poddo-scratch \
  --gpus auto \
  --save

# On the head node, set mailbox and shared_data in ~/.config/poddo/worker_config.toml
# to the corresponding local mount paths. Stop any standalone sandbox first.
# From your project directory on the head node:
poddo --cluster

# Inside the sandbox (or directly on the host):
poddo cluster nodes
poddo cluster submit --name gpu-smoke --gpus 1 --cpus 4 --ram-gb 16 --cmd 'nvidia-smi' --wait
```
