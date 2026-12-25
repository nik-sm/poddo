# Examples

## Project settings

Each folder contains files for a project's `.podly/`:

| Folder | Purpose |
|---|---|
| `cluster-gpu/` | Defaults for `podly cluster submit`, and volumes for Python and ML caches |
| `local-llm/` | The `pi` coding agent with a LiteLLM server on the local network |
| `nested-build-single-user/` | Build single-user images with Podman inside the sandbox |
| `nested-build-multi-user/` | Build and run multi-user images with Podman inside the sandbox |

Copy the files into your project, review them, and start the sandbox. For example:

```sh
cd ~/src/my-project
mkdir -p .podly
cp /path/to/podly/examples/nested-build-multi-user/* .podly/
podly run --cap-add=SETUID --cap-add=SETGID --cap-add=SYS_CHROOT
```

## Status line for Claude Code

[claude-statusline](claude-statusline) shows the model, context and usage limits.

## Dashboard demo

This runs three small workers and example jobs on one Linux machine, without Podman. The jobs run directly as your user.

```sh
cargo build --locked
bash examples/demo.sh
```

The dashboard opens. One job fails, one is too large for any machine, and one waits for a machine of its own. Press `q` to stop and remove everything.

## Scheduling in Rust

[podly_tasks.rs](podly_tasks.rs) uses the scheduler as a library, with a temporary database. Two workers compete for one job, and one of them loses its reply and recovers. A second job is canceled before it starts.

```sh
cargo run --locked --example podly_tasks
```
