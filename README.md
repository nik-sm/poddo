<p align="center">
  <img src="docs/assets/logo.webp" alt="Poddo logo" width="320">
</p>

# Poddo: A simple, secure sandbox for AI agents

Run AI coding agents in a rootless Podman sandbox.
Use plain `poddo` to work on a single machine.
Browse the [built-in command examples](docs/cli/) or run `poddo --help`. For a hands-on introduction, try the [CLI tour and sample project configurations](examples/README.md).

To work on multiple nodes, register sandboxed workers (`poddo worker --help`), check cluster status (`poddo cluster --help`), and launch a head node with `poddo --cluster` to dispatch tasks via a shared file mailbox.

## Quickstart

Install Podman 4.3 or later:

```sh
sudo apt install podman               # Ubuntu 24.04+
sudo dnf install podman               # Fedora, RHEL, AlmaLinux
brew install podman                   # macOS, then run podman machine init and podman machine start
```

Install the single self-contained `poddo` binary (embedded containerfiles and defaults are compiled in). Either download a precompiled binary from [GitHub Releases](https://github.com/nik-sm/poddo/releases) (static Linux `x86_64-unknown-linux-musl` or macOS), or install from the repository root with Rust (`cargo`). Make sure Cargo's binary directory (usually `~/.cargo/bin`) is on your `PATH`.

```sh
cargo install --locked --path .

# launch in a project
cd ~/src/my-app
poddo describe
poddo
```

Review any `.poddo/` in the checkout before launching. The first start builds missing images and can take a few minutes. Inside the shell, run `claude` or `codex`. Use `exit` to leave and `poddo` to return. The sandbox keeps running until you `poddo stop` it or shut down the host (`reboot`) or Podman machine (`podman machine stop`).

On Linux, `loginctl enable-linger` keeps the sandbox running after logout. On hosts enforcing SELinux, add `--security-opt=label=disable` to `~/.config/poddo/podman-options.txt`. This disables SELinux label isolation for the sandbox and proxy.

## Usage

### Discover commands and automate Poddo

Run `poddo commands` for a one-page list, or append `--help` to any command. For coding agents, add a short pointer to your project's `AGENTS.md` or `CLAUDE.md` when the CLI is available.

> Start with `poddo commands --json` to discover commands, usage and flags. Check `poddo cluster spec` for the task contract. Before submitting, check `poddo cluster nodes --json` and preview the task with `poddo cluster submit --dry-run --json ./run.sh`.

The command index and task spec work without Podman or a mailbox. On the host, use `poddo describe --json` to find this project's settings, `poddo ls --json` to list running sandboxes and `poddo worker doctor --json` for checks and suggested fixes. Doctor exits 1 when checks fail, so read its report even on failure.

Poddo colors interactive output. Set `NO_COLOR=1` for plain text. Redirected output, JSON, task IDs from `submit -q` and raw logs get no added styling. Check the exit code and stderr for errors.

### Single-Node Sandbox

| Command | Purpose |
| --- | --- |
| `poddo` | Start or re-enter the sandbox and apply allowlist edits. |
| `poddo -- COMMAND` | Run a command in that sandbox and leave it running. |
| `poddo once -- COMMAND` | Run a throwaway sandbox that ends when the command exits. Omit the command for a disposable shell. |
| `poddo --allow docs.rs` | Allow a site until stop. Starts and enters a stopped sandbox, or updates a running one and returns to the host shell. |
| `poddo --allow docs.rs --save` | Also save the specified hosts in the active allowlist for future online sessions. |
| `poddo --device=nvidia.com/gpu=all` | Pass a host or CDI device into the sandbox (also accepted in `~/.config/poddo/podman-options.txt`). |
| `poddo --cluster` | Start or re-enter with a writable `/mailbox` and optional read-only `/shared-data`. |
| `poddo describe` | Show resolved settings, network mode, volumes, blocked hosts, and cluster config paths for this folder. |
| `poddo init` | Create optional project settings in the current directory. |
| `poddo ls` | List running sandboxes. |
| `poddo stop [NAME]` | Stop this sandbox or one from the list. Poddo asks before ending tmux windows in an interactive terminal. |
| `poddo build` | Prepare images before going offline, refresh Claude and Codex, or rebuild after changing files copied by a Containerfile. Starts no sandbox. |

### Multi-Node Worker & Cluster Scheduling

- **`poddo worker <doctor|register|unregister|logs|shell|run>`**: verify host prerequisites, register/manage this machine as a sandboxed worker node, or run the worker daemon locally for testing. See [docs/cluster-setup.md](docs/cluster-setup.md).
- **`poddo cluster <nodes|submit|status|watch|wait|cancel|logs|spec>`**: discover cluster capacity/GPUs, enqueue tasks (`run.sh` + `./input` + `./output` + `./data`), follow logs, watch a live node/task dashboard, block until done, cancel hung tasks, or print the built-in task spec (`poddo cluster spec`). Works both inside an `poddo --cluster` sandbox and directly on the host.
- **Head node as worker:** a head node can run `poddo worker register` and `poddo --cluster` at the same time; worker and interactive containers use separate names, networks, and persistent volumes.
- **Full walkthrough:** see [docs/cluster-walkthrough.md](docs/cluster-walkthrough.md) for a step-by-step multi-node demo, per-project `.poddo/` configuration, `/mailbox/` filesystem states, and failure-mode examples. See [docs/task-spec.md](docs/task-spec.md) for the `task.json` schema reference.

Use `poddo --cluster` again to re-enter a running cluster sandbox. The existing mounts stay in place. To add a mailbox to a running standalone sandbox or switch paths, stop it first. On a dedicated head node, `auto_mount_cluster = true` in `~/.config/poddo/worker_config.toml` gives every new sandbox access to the configured mailbox, including write access. Leave it off when working across projects with different trust levels.

### Worker projects and offline images

Use `poddo worker register --project /srv/research --save` with your usual worker flags to select a project from any directory. The directory must contain `.poddo/`. Both register and doctor accept `--project DIR` and read `project = "/srv/research"` from the host's `worker_config.toml`. Without either setting they discover the project from the current directory. If an older Poddo left an empty lock directory after interruption, run `poddo worker unregister --force` after checking that registration has stopped. A live file lock still blocks unregister.

For projects with a `.poddo/Containerfile`, put a short name such as `gpu-tools` in `.poddo/name` to use `localhost/poddo-local-gpu-tools` on every host. Use lowercase letters, digits and single hyphens. Without that file the image name includes a hash of the checkout path. Poddo checks the `poddo.project` label before reusing a tag and the `poddo.recipe` checksum to detect Containerfile changes. The project ID defaults to the checkout directory's basename. Set a unique single line in `.poddo/project-id` on both hosts if checkout names differ or unrelated projects share a basename.

Run these commands from the respective project roots. Use a trusted archive because loading replaces local base and proxy tags.

```sh
# Online host
poddo images export /media/transfer/poddo.tar

# Offline host with the same project recipe
poddo images import /media/transfer/poddo.tar
poddo worker register --offline
```

Export prepares missing images and saves base, proxy and the optional project image together. Import checks the project and recipe labels before tagging the project image for the local path.

### Nested GPU containers

A worker registered with `--gpus` still needs an NVIDIA CDI specification **inside the worker** for nested Podman. The host's full graphics spec can fail there when hooks try to create `/dev/dri` symlinks or mount EGL and Vulkan files that the worker lacks.

Prepare a CUDA-only CDI YAML for the devices and driver libraries visible inside the worker. Keep the compute device nodes, CUDA libraries and required compute hooks. Omit graphics mounts and the corresponding `create-symlinks` hooks. Mount that file read-only by adding this line to the host's `~/.config/poddo/podman-options.txt` before registration.

```text
--volume=/srv/cdi/cuda.yaml:/etc/cdi/nvidia.yaml:ro
```

Alternatively, generate the CUDA-only spec in the task using the worker's visible paths and set `cdi_spec_dirs` under `[engine]` in the task’s containers.conf to the absolute directory containing it. Start the nested container with `podman run --device=nvidia.com/gpu=0 …`. Substitute the device allocated to the task. Check that the inner container can run `nvidia-smi` and a CUDA workload.

### Configuration Priority

Every setting (single-node sandbox, worker registration, and cluster submission) follows one consistent priority order:

`CLI arguments > local .poddo/ > global ~/.config/poddo/ (including worker_config.toml) > built-in defaults`

Host-privileged files (`podman-options.txt`, `worker_config.toml`) are always ignored inside a project's `.poddo/` directory.

Use `tmux` inside a sandbox to keep programs running across terminal sessions. Detach with Ctrl-b d and return with `poddo -- tmux attach`. A one-off sandbox shares workspace files, named volumes and agent data. Its processes and temporary permissions end with the command.

## Model Provider Sign-in

- **Claude Code** — Run `claude` in the sandbox, open the link in a browser and paste the code back into the terminal.
- **Codex** — Run `codex login --device-auth` inside the sandbox. For API key login, start with `poddo -e OPENAI_API_KEY` and run `printenv OPENAI_API_KEY | codex login --with-api-key` inside.

Poddo shares logins, agent settings and transcripts across sandboxes in `~/.local/state/poddo/agents/`. A sandbox can read these transcripts and change settings used by other sandboxes. Use `claude --continue` or `codex resume` to return to a conversation.

> Caution: the agent can see anything in the sandbox; do not include secrets in files or in the shell environment unless the agent may view them.

### Local LLM with Ollama

Run Ollama on the host and choose either Codex or Claude Code inside Poddo. The sandbox uses `host.containers.internal` to reach your machine. Inside the sandbox, `localhost` points back to the sandbox itself.

On Linux, Ollama's default `127.0.0.1` listener usually can't accept connections from Podman's network. The Linux command below listens on all IPv4 interfaces, so restrict port 11434 to trusted clients with your firewall. If Ollama already runs as a service, [set OLLAMA_HOST in the service and restart it](https://docs.ollama.com/faq#how-do-i-configure-ollama-server) instead of starting a second copy.

```sh
# Terminal 1 on the host, choose one
OLLAMA_HOST=0.0.0.0:11434 ollama serve   # Linux, allow connections from Podman
ollama serve                            # macOS, skip if the Ollama app is running

# Terminal 2 on the host, download the model and open your project
ollama pull qwen3-coder:latest
cd ~/src/my-app

# Check that the sandbox can list the model
poddo once --offline --allow host.containers.internal:11434 \
  -- curl -fsS http://host.containers.internal:11434/api/tags

# Choose Codex ...
poddo once --offline --allow host.containers.internal:11434 \
  -e CODEX_OSS_BASE_URL=http://host.containers.internal:11434/v1 \
  -- codex --oss --local-provider ollama --model qwen3-coder:latest

# ... or Claude Code
poddo once --offline --allow host.containers.internal:11434 \
  -e ANTHROPIC_BASE_URL=http://host.containers.internal:11434 \
  -e ANTHROPIC_AUTH_TOKEN=ollama \
  -- claude --model qwen3-coder:latest
```

The token `ollama` is a placeholder for [Ollama's Anthropic-compatible API](https://docs.ollama.com/api/anthropic-compatibility). For a LiteLLM or vLLM server with an Anthropic-compatible endpoint, change the host, port and model in the Claude Code command. Pass `-e ANTHROPIC_AUTH_TOKEN` to forward a token already set in your host shell.

## Project settings

Run `poddo` anywhere without setup. By default it mounts the current folder. If Poddo finds a `.poddo/` directory, it mounts that project and opens the shell in the corresponding subfolder. The nearest project wins. Discovery includes the Git worktree root and stops there.

To customize a project, run `poddo init` at its root on the host. It fills in missing templates and preserves existing files. Review the copied allowlist for private addresses before committing it.

| File in `.poddo/` | Purpose |
| --- | --- |
| `allowlist.txt` | The full list of allowed sites. `poddo init` starts it with a copy of your global allowlist. |
| `env.txt` | Environment variables, one literal `KEY=value` per line. Rename `env.txt.example` to enable it. Even an empty file replaces the global environment defaults. Keep secrets out of Git. |
| `volumes.txt` | Persistent Podman volumes such as `cargo:/home/dev/.cargo`. Use one name and absolute destination per line outside `/workspaces`. |
| `name` | Optional stable local image name for a project with a Containerfile. See [offline images](#worker-projects-and-offline-images). |
| `project-id` | Optional portable identity for the image's `poddo.project` label. Defaults to the checkout basename. |
| `Containerfile` | Project tools and dependencies. Rename `Containerfile.example` to enable it. Start with `ARG BASE` and `FROM $BASE`. The build context is `.poddo/`. |
| `cluster_config.toml` | Optional safe default limits for `poddo cluster submit` (`default_cpus`, `default_ram_gb`, `default_tags`, `max_return_mb`, etc.). Rename `cluster_config.toml.example` to enable it. |

The project allowlist and environment file each replace their global counterpart in full. Delete an override to inherit the global setting again. Volumes are project-specific, so `init` can create an empty `volumes.txt` without overriding any defaults.

Shell history for projects lives under `~/.local/state/poddo/projects/`. Sandbox names include a hash of the host path, so moving a project gives it a new name, history and volume names.

### When edits take effect

- **Allowlist** — Run `poddo` again. Poddo refreshes the proxy while your programs keep running. Use `poddo -- true` to apply the change without opening another shell.
- **Project Containerfile** — Poddo automatically builds the image on the next start after you create or edit `.poddo/Containerfile`. If the sandbox is running, use `poddo stop` then `poddo`.
- **Other image inputs** — Use `poddo build` for changes to files used by `COPY`, the base image or the proxy recipe. Restart a running sandbox to use rebuilt images.
- **Environment, volumes, dotfiles and Podman options** — Stop and start the sandbox. Do the same when adding or removing the project directory.

### Network access

The default allowlist covers Claude and Codex. Each `--allow` adds to the running sandbox's temporary list. Poddo combines that list with the current file whenever it refreshes the proxy. It saves temporary entries in session state and removes them on stop. To keep specific entries, repeat them with `--save` on the host.

```sh
poddo describe    # Check the Allowlist path first
poddo --allow sh.rustup.rs --allow static.rust-lang.org --allow .crates.io --save
```

On a running sandbox, `--allow` with or without `--save` updates the proxy and returns to your host shell. If the sandbox is stopped, it starts and opens a shell. Append `-- true` only if you want to start it without entering.

`--save` appends only the hosts passed in that invocation, preserving comments and skipping duplicates. It updates the project's `.poddo/allowlist.txt` if present. **Otherwise it updates the global allowlist**, affecting all projects that inherit it. Run `poddo init` first to create a project override. Review project entries before committing them. The sandbox flag saves no environment variables, Podman options or cluster settings. To revoke a saved entry, remove it from the file and run `poddo -- true`.

Allowlist entries use these forms.

```text
docs.rs                   # exact host, HTTP and HTTPS
.crates.io                # domain and all subdomains
192.168.1.10:4000         # explicit host and port, including private addresses
```

### "Airplane mode"

`poddo --offline` disables sandbox networking. Adding `--allow` ignores saved allowlists and permits only the hosts you specify.

Before disconnecting, download the model and build the sandbox images. The commands below open a shell with access to Ollama. See [Local LLM with Ollama](#local-llm-with-ollama) to launch either client directly.

```sh
# build images once while on network
poddo build

# After disconnecting from the internet, choose one. Stop any running sandbox first.
poddo once --offline --allow host.containers.internal:11434   # temporary sandbox
poddo --offline --allow host.containers.internal:11434        # durable sandbox
```

## Changing default config

The first run creates these files under `~/.config/poddo/` and preserves your edits. Run `poddo describe` to see active config paths; see [Containerfile](Containerfile) and [examples](examples) in this repo for the base and sample recipes.

| Path | Purpose |
| --- | --- |
| `allowlist.txt` | Add default sites for projects that inherit network settings. |
| `env.txt` | Add default environment. Pass `-e NAME` to copy one host variable or `-e NAME=value` to set one for a sandbox. |
| `dotfiles/` | Poddo follows symlinks and copies all files and subdirectories into `/home/dev/` at startup. Each program reads its usual files, including `.zshrc` for the default shell, `.bashrc` for interactive Bash and `.config/nvim/` for Neovim. |
| `podman-options.txt` | Host-only Podman options for every sandbox. |
| `worker_config.toml` | Host-only cluster worker paths and resources (written by `poddo worker register --save`). |

For example, set a Git identity just for Poddo from the host.

```sh
git config -f ~/.config/poddo/dotfiles/.gitconfig user.name "$(git config user.name)"
git config -f ~/.config/poddo/dotfiles/.gitconfig user.email "$(git config user.email)"
```

The image supplies [zsh and tmux defaults](defaults). The shell exposes `PODDO=1`. Poddo honors `XDG_CONFIG_HOME` and `XDG_STATE_HOME` for its settings and state directories.

## Warnings and Isolation

- The workspace is writable. Poddo mounts existing root `.poddo`, `.git/config`, `.git/hooks`, `.vscode` and `.devcontainer` paths read-only. It creates missing editor directories temporarily. Git worktrees and submodules whose Git metadata lives outside the mount need the main checkout for Git operations.
- Review the checkout before use. Image builds have direct internet access. Inside the sandbox, an internal network routes outbound HTTP and HTTPS through Squid. An agent can send readable files, including `.env`, to allowed sites. Provider-side tools like claude and codex "web search" tool run on a provider server, operate outside this proxy.
- Review changes before running host tasks, hooks, build scripts or editor settings. Other Git metadata stays writable, including `.git/commondir`, which can redirect host Git configuration.
- Pass `--cap-add=CAP`, `--volume=SRC:DST:ro` or `--security-opt=OPT` on the host at startup for a single sandbox. Each can widen sandbox access. Security options also apply to the proxy. For all sandboxes, put one option per line in `~/.config/poddo/podman-options.txt`. Poddo ignores `.poddo/podman-options.txt` so a project cannot grant itself host privileges.
- Workers started with `poddo worker register` run tasks inside a sandbox with write access to `/mailbox`. Keep host secrets out of the mailbox. Running `poddo worker run` directly on the host executes tasks as your user. Use a private mailbox for local tests.

## Nested Containers

For nested Podman builds, start with the [single-user recipe](examples/nested-build-single-user/Containerfile) in `.poddo/Containerfile` and use `podman build --network host` inside.

For images that create or switch Unix users, use the [multi-user example](examples/nested-build-multi-user). Copy its `Containerfile` and `volumes.txt` into `.poddo/`, then start the sandbox from the host with the capabilities needed to map user and group IDs and unpack image layers.

```sh
poddo --cap-add=SETUID --cap-add=SETGID --cap-add=SYS_CHROOT
```

### Developing Poddo inside Poddo

This repository includes a [development image](.poddo/Containerfile) with Rust, Clippy, nightly rustfmt and rootless Podman. Its [project allowlist](.poddo/allowlist.txt) replaces your global list for this checkout and includes Cargo, Docker Hub and the download hosts used by the nested builds. The [project volumes](.poddo/volumes.txt) retain the Cargo registry and inner Podman images across restarts.

For Rust development, start with plain `poddo`. Inside the checkout, `cargo poddo commands --json` runs the working tree CLI. Use `cargo poddo-test`, `cargo poddo-lint` and `cargo +nightly fmt --check` for the repository checks. Running `cargo poddo` without arguments launches a nested sandbox.

The inner CLI's `~/.config/poddo` belongs to the development container. To keep that directory across recreation, run `git apply examples/poddo-dev.patch` once **on the host** before starting a fresh sandbox. Back up any existing inner configuration before stopping the old one. The patch adds a project volume and leaves the image recipe alone.

Agent preferences use separate host mounts. For a missing status line, check `~/.local/state/poddo/agents/codex/config.toml` or `~/.local/state/poddo/agents/claude/settings.json` on the host, adjusting for `PODDO_STATE_DIR` or `XDG_STATE_HOME`. Check any referenced script is available inside the new container. Startup copies host Poddo dotfiles into the home directory, so a stale copy there can overwrite a mounted setting.

For nested builds, review the checkout and run the three-capability launch command above from the repository root on the host. Stop an existing sandbox first. The recipe assumes the standard 65,536 subordinate UIDs and GIDs. It uses a separate image store and needs no host Podman socket. Keep the extra capabilities local to this launch.

Inside the new sandbox, verify the mapping and test the current binary in a temporary workspace. This avoids recursively building the development image.

```sh
podman info
podman unshare cat /proc/self/uid_map
cargo test --locked
cargo build --locked
bin="$PWD/target/debug/poddo"
work=$(mktemp -d)
(cd "$work" && "$bin" once --offline -- id)
```

The first nested launch builds the base image through the outer proxy. The command runs offline after the build. Run the full isolation and network tests on the **host** so they can exercise independent networks, DNS and the proxy. The Linux CI job runs the same integration test with a freshly built binary and no saved Podman options. It requires rootless Podman and internet access, so the regular test suite skips it.

```sh
cargo test --locked --test podman -- --ignored
```

Running `./selftest.sh` directly builds this checkout in debug mode. Both entry points use temporary settings and ignore your saved `podman-options.txt`. Each scenario sets its own launch flags. If your host requires an option such as `--security-opt=label=disable`, pass it explicitly to the script. It applies to every session, including the checks for zero effective capabilities.

To test a specific release build, set `PODDO_BIN` to its absolute path.

```sh
cargo build --release --locked
PODDO_BIN="$PWD/target/release/poddo" ./selftest.sh
```

Run `poddo uninstall` to print cleanup commands for containers, networks, images, volumes, settings, state and worker scratch data.
