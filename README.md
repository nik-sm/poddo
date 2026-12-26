# Podly

<p align="center">
  <img src="docs/assets/logo.webp" alt="podly" width="288">
</p>

`podly` is a sandbox for coding agents. Use it to run a single local sandbox (`podly run --help`), or to set up workers on multiple machines (`podly worker --help`) and then schedule jobs to them across a shared filesystem (`podly cluster --help`). The underpinning for the scheduler is a serverless transactional key-value database that lives on the shared filesystem.

The local sandbox runs on Linux and macOS. Workers run only on Linux.

## Install

Download a [release](https://github.com/nik-sm/podly/releases) and put it on your `PATH`, or install from source:

```sh
cargo install --locked --git https://github.com/nik-sm/podly --bin podly
```

Building from source needs Rust 1.89 or later.

The sandbox and workers also need [Podman](https://podman.io/docs/installation) 4.3 or later, without root.

```sh
sudo apt install podman     # Debian, Ubuntu
sudo dnf install podman     # Fedora and relatives
brew install podman         # macOS, then: podman machine init && podman machine start
```

Run `podly` for an overview and add `--help` to any command.

## Sandbox

```sh
cd ~/src/my-app
podly run                      # start this folder's sandbox, or return to it
podly tmp --offline -- whoami  # run one command in a disposable sandbox
podly stop
```

The first sandbox start builds the images, which takes a few minutes. Then run `claude` or `codex` inside.
Leave with `exit`. The sandbox keeps running until `podly stop` or a reboot.

It can reach only the sites on an allowlist, enforced by a squid proxy. This defaults to the minimum needed for claude and codex.

```sh
podly allow docs.rs                # allow a site until podly stop
podly allow docs.rs --save         # allow it from now on
podly info                         # show settings, mounts and blocked sites
```

Run `podly init` to give a project its own allowlist, packages and volumes.
The [sandbox guide](docs/sandbox.md) covers settings, sign-in, local models, offline use and nested containers.

## Jobs

To run jobs across multiple machines, every machine needs the same folder mounted, for example [over NFS](docs/nfs.md).
Start a podly worker on each machine that should run jobs.

```sh
mkdir -p /mnt/cluster/mailbox      # once, in the shared folder
podly worker start --mailbox /mnt/cluster/mailbox --scratch /scratch/podly --gpus auto --save
```

Run `sudo loginctl enable-linger $USER` once on each worker machine, or logging out can stop the worker.

Then submit from any machine that has the folder.

```sh
export PODLY_MAILBOX=/mnt/cluster/mailbox
podly cluster submit --cmd 'echo hello > output/hello.txt' --wait  # block until the job finishes
podly cluster submit --gpus 1 --input data.csv train.py            # schedule a job and provide data and a launch script
podly cluster status           # see jobs and outcomes
podly cluster dashboard        # watch machines and jobs in realtime
```

Jobs run in the image of the project where you start the worker. Add packages in its `.podly/Containerfile`.
A script needs a shebang line such as `#!/usr/bin/env python3`, unless it is a Bash script.
A script works in a folder of its own on a fast local disk. Data written back to `output/` is returned to the shared folder after the job.
**A job starts at most once.** If a machine dies, its jobs are marked as crashed, and you can decide whether to run them again.

To try it on one Linux machine without Podman, run `cargo build --locked && bash examples/demo.sh` in the repo.
The guides to [jobs](docs/jobs.md) and [workers](docs/workers.md) cover setup, daily use, GPUs and what to do when something fails.

## Database

```sh
podly db init ./database
podly db put ./database greeting hello
podly db get ./database greeting
```

Several processes and machines can use the same database at once. A reader sees one consistent version, which may be slightly old.
The database is new and keeps its whole history, so it suits small amounts of important data rather than frequent updates.
Check [whether your filesystem is suitable](docs/database.md#is-the-filesystem-suitable) before you share it.
Use it from the [command line](docs/database.md) or as a [Rust library](crates/podly-db/README.md).

## For coding agents

Add this to your project's `AGENTS.md` or `CLAUDE.md`.

> `podly commands --json` lists all commands and flags. `podly cluster spec` explains job scripts.
> Check `podly cluster nodes --json` and preview with `podly cluster submit --dry-run --json ./run.sh` before submitting.

## Safety and known limits

The sandbox limits what an agent can read and reach. It does not make it safe to run files written by an untrusted agent.
Treat a repo an agent has worked on as you would treat code from a stranger.

**What the sandbox protects**

- Only the current podly project folder is mounted (if a parent directory has a `.podly` dir, that is considered as the project root)
- Network access goes through a second container running a proxy that allows only listed hosts.
- New or changed `.podly/` settings need your approval on the host. An agent can edit them, but Podly keeps using what you last approved. Podly's own settings cannot be changed from inside, unless they are links to files in the project.

**What it does not protect**

- **The project folder.** It is mounted writable. An agent can read and change everything in it, including `.git`, editor settings and any passwords there.
  After an untrusted agent has worked in it, commands you run there on the host can execute code the agent wrote. This includes builds, tests, `git status` and opening the folder in an editor.
- **Data sent to allowed hosts.** An agent can send any file it can read, including `.env`, to a host on the allowlist.
  Web search in Claude and Codex runs on the provider's servers, outside this proxy.
- **Image builds.** Building an image has direct internet access, even with `--offline`. This is why `.podly/` changes need approval.
- **Shared agent state per machine.** Sandboxes share Claude and Codex logins, settings and transcripts across the machine.
  An agent in one project can read conversations from others, and change settings that run commands in their sandboxes.
- **Wider access you grant.** You can add podman options such as `--volume`, `--device`, `--cap-add` and `--security-opt` as needed, but these also weaken isolation.
- **Cluster jobs.** Jobs on a worker can affect each other and the shared folder. Submit only code you trust, and [keep secrets out](docs/jobs.md#what-jobs-share).
- **Failing hardware.** If a GPU drops out without a reboot, the remaining ones can be renumbered, and jobs can fail or share a GPU until you restart the worker.
- **Cloned machines.** Workers on machines with the same `/etc/machine-id` can be mistaken for each other. Give each clone its own.

## Guides

| Topic | Guide | How it works |
|---|---|---|
| Sandbox | [Guide](docs/sandbox.md) · [Example settings](examples/README.md) | [Safety](#safety-and-known-limits) |
| Jobs | [Jobs](docs/jobs.md) · [Workers](docs/workers.md) · [Job scripts](docs/task-spec.md) | [Internals](docs/internals.md) · [What jobs share](docs/jobs.md#what-jobs-share) |
| Database | [Guide](docs/database.md) | [Library](crates/podly-db/README.md) |
| This project | [Development](AGENTS.md) | [Models and tests](verification/README.md) |

## Uninstall

1. Run `podly ls` then `podly stop NAME` for each sandbox, and `podly worker stop` on each worker machine.
2. Delete the `podly` binary, or run `cargo uninstall podly`.
3. Look through `podman ps -a`, `podman volume ls` and `podman images`, and remove anything that starts with `podly-` or `localhost/podly-`.
4. Delete `~/.config/podly` and `~/.local/state/podly` (holds agent logins and transcripts).
