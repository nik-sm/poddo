# Workers

A worker is a container that runs jobs from the mailbox on one machine.

```text
 start ──► online ───────────── stop ────────────────► stopped, running jobs canceled
             │
             ├── stop --drain ──► draining ── last job ends ──► stopped
             │
             └── no report for 90 seconds ──► STALE
                                                ├── worker reports again ──────► online
                                                └── worker is dead: run start or
                                                    stop there, or --gone ─────► its jobs are crashed
```

## 1. Prepare a machine

Do this once per machine.

1. Install Podman 4.3 or later and [`podly`](../README.md#install). The Linux release binary runs on any distribution.
2. Run `sudo loginctl enable-linger "$USER"`. Without it, logging out can stop the worker and its jobs.
3. If `getenforce` prints `Enforcing`, disable SELinux labels for podly containers. This also turns off SELinux's isolation for them.
   ```sh
   mkdir -p ~/.config/podly
   echo '--security-opt=label=disable' >> ~/.config/podly/podman-options.txt
   ```
4. Choose a **scratch** folder on a fast local disk. Jobs run there. Each worker needs its own scratch folder.
5. For GPUs, install NVIDIA's container toolkit and run `sudo nvidia-ctk cdi generate --output=/etc/cdi/nvidia.yaml`.

Then check the setup. `doctor` prints a fix for each problem it finds.

```sh
podly worker doctor --mailbox /mnt/cluster/mailbox --scratch /scratch/podly
```

## 2. Start

The mailbox folder must exist. The first start sets it up and builds the image if needed. The command returns when the worker is online.

```sh
podly worker start --mailbox /mnt/cluster/mailbox --scratch /scratch/podly --gpus auto --save
podly cluster nodes          # list all workers, from any machine
```

`--save` stores the settings, so later starts need no options and work from any folder. If the worker is already running, `start` changes nothing.

```sh
podly worker start
```

**Resources.** By default a worker offers all CPUs but one and 95% of the RAM, leaving at least 2 GB. `--gpus auto` offers all GPUs, if there are any.
You can offer less, but not more than the machine has. Podly uses these numbers to decide which jobs fit. It does not limit what a running job uses.

```sh
podly worker stop
podly worker start --cpus 16 --ram-gb 64
```

**Several workers on one machine** each need their own name and scratch folder. Together they cannot offer more than the machine has.

```sh
podly worker start --name oak-small --scratch /scratch/small --cpus 4 --ram-gb 8
```

**Image and volumes.** Jobs run in the image of the project where you run `podly worker start`, using its `.podly/Containerfile` and `.podly/volumes.txt`.
Outside a project, podly uses the project from the last `--save`. `--project DIR` selects another one. The worker's volumes are separate from your sandbox's volumes.

<details>
<summary>All settings in ~/.config/podly/worker_config.toml</summary>

```toml
name = "oak"                        # default: the hostname
project = "/srv/my-project"         # a folder with .podly/
mailbox = "/mnt/cluster/mailbox"
shared_data = "/mnt/cluster/data"   # datasets, read-only for jobs
scratch = "/scratch/podly"
scratch_gb = 500
cpus = 32
ram_gb = 128
gpus = "auto"                       # or "none", or "0,1"
tags = ["avx2"]
offline = false                     # true: no network for jobs
```

Command-line options override this file. The mailbox is taken from `--mailbox`, `PODLY_MAILBOX`, `/mailbox` in a sandbox, or this file, in that order.
</details>

**Updates.** After you update podly, a running worker keeps using the old version until you restart it.

```sh
podly worker stop --drain --wait
podly worker start
```

### Start at boot

> **TODO: untested.** Podly does not start workers at boot. This `crontab -e` line on the worker machine should do it. It needs `loginctl enable-linger` and settings saved with `--save`.

```text
@reboot sleep 60; $HOME/.local/bin/podly worker start >> $HOME/podly-worker.log 2>&1
```

The delay gives the shared folder time to mount. If it is not mounted, `start` fails.

## 3. Stop

**`stop --drain`** lets running jobs finish and takes no new ones. The command returns immediately unless you add `--wait`.

```sh
podly worker stop --drain
podly worker stop --drain --wait && sudo reboot
```

**`stop`** cancels running jobs and lists them. [Their files stay on the worker](jobs.md#6-get-files-that-stayed-on-a-worker).

```sh
podly worker stop
```

Scripts have 15 seconds to exit after `SIGTERM`. If the worker has not stopped after 90 seconds, podly kills it and its jobs are marked `crashed`.

## 4. When a worker goes silent

After 90 seconds without a report, a worker is shown as `STALE` and its jobs as `lost`. Podly takes no further action, because it cannot tell a dead worker from a network failure.

```sh
podly cluster nodes
podly cluster status
```

**If the machine lost access to the mailbox,** restore access. The jobs keep running and the worker reconnects.

**If the worker crashed or the machine rebooted,** run `start` on that machine.

```sh
podly worker start
```

Podly checks whether the old worker is still running. If it is, nothing changes. If it is dead, its jobs are marked `crashed` and a new worker starts.

**If the machine will never come back,** retire its worker from another machine that has the mailbox and Podman. The command shows the last report and the running jobs, and asks for confirmation.

```sh
podly worker stop --name oak --gone
```

If the machine was in fact still running, its worker stops itself and its jobs as soon as it can read the mailbox again. The jobs stay `crashed`.

**A crashed job may have run partly.** Podly never reruns it automatically. Check what it did, then resubmit it if needed.

```sh
podly cluster status ID      # what happened, and how to get its files
podly cluster resubmit ID    # submit a copy
```

**If podly reports that a worker process still uses the scratch folder,** Podman has lost track of a worker that is still running. Podly changes nothing in this case. Let its jobs finish, or run the `kill` command that podly prints.

[How podly decides that a worker is dead](internals.md#when-a-worker-is-dead)

## 5. Inspect a worker

```sh
podly worker logs -f         # the worker's log
podly worker shell           # a shell in the worker's container
```

## Workers without internet access

Build the images on a connected machine and copy them.

1. For a project with a `.podly/Containerfile`, write a short name such as `gpu-tools` to `.podly/name`. The default name depends on the absolute project path. Use the same name on both machines and a distinct name for each different project image in a Podman store.
2. On the connected machine, run `podly images export podly.tar`.
3. Copy the file and the project to the worker machine.
4. In the project folder there, run `podly images import podly.tar` and `podly worker start --offline`.

Importing replaces images with the same name. Only import files you trust.

## Older Linux systems

Podly needs user namespaces and rootless Podman 4.3 or later. Check both as the user that will run the worker.

```sh
unshare -Urm true && echo "namespaces work"
podman run --rm docker.io/library/debian:stable-slim echo "podman works"
podman unshare cat /proc/self/uid_map
```

- If the first command fails, an administrator must enable user namespaces.
- The last command should print two lines. If it prints one, add a range for your user to `/etc/subuid` and `/etc/subgid`, then run `podman system migrate`.
- Use the release binary. A binary built on a newer system may not start on an older one.
- With cgroups v1, keep Podman's defaults. If `runc` reports a missing devices folder, the devices controller is not mounted.
- A power failure can damage Podman's images. If a worker does not start afterwards, remove the image and rebuild or import it.

## Check a new cluster

Run these on each machine before you rely on it.

```sh
podly cluster nodes
podly cluster submit --node oak --cmd 'hostname > output/name' --require-output name --wait
podly cluster submit --node oak --cmd 'echo oops >&2; exit 42' --wait       # failed, exit code 42
podly cluster submit --node oak --time-limit 5s --cmd 'sleep 60' --wait     # timed_out
```

Then reboot the machine during a job. After `podly worker start`, that job must be `crashed` and new jobs must run.
For storage other than NFS, also run the [two-machine test](../verification/README.md#physical-mailbox-checks-on-one-or-two-hosts).
