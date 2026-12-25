# Working on Podly

This checkout builds the `podly` Rust CLI. Use `cargo run --locked -- commands --json` to inspect the current command tree. A binary on PATH or under `target/release` may be older. Use `podly run` for a persistent sandbox and `podly tmp` for a disposable one. Bare `podly` shows help.

- Start with `src/cli.rs` for routing and help. Clap derives the command index from these definitions and the argument structs in the command modules.
- Sandbox launch and re-entry live in `src/sandbox.rs`. Project and host settings resolve in `src/config.rs`.
- For cluster work, read `docs/task-spec.md` or run `podly cluster spec`. Use `podly cluster nodes --json` and `podly cluster submit --dry-run --json --cmd 'echo ok'` to check a configured mailbox without submitting. Use a temporary mailbox for tests. Use `worker run --unsandboxed-test` only for a temporary private fixture. It runs as the current user.
- Keep JSON, task IDs and raw logs free of added styling. Human output helpers live in `src/output.rs`.

Run the CI checks from the repository root.

```sh
cargo +nightly fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo test --locked -p podly-db --example share_probe
```

The Rust tests use a simulated Podman runner and a real local worker subprocess. They need neither Podman nor a cluster. [Models and tests](verification/README.md) describes the models and the tests with real Podman, virtual machines and shared storage.

Test sandboxes and networking on a host with rootless Podman and internet access. The script uses temporary settings. Pass any Podman options the host needs, such as `--security-opt=label=disable`.

```sh
./selftest.sh
PODLY_BIN="$PWD/target/release/podly" ./selftest.sh    # an absolute path to a particular binary
```

Before you change one of these areas, read its page and run its tests. `./verification/check.sh` without an argument checks all models.

| Area | Code | Read | Run |
|---|---|---|---|
| Database library | `crates/podly-db` | `crates/podly-db/README.md` | `cargo test --locked -p podly-db`, `./verification/check.sh database` |
| Database commands | `src/db.rs`, `src/db/write.rs` | `docs/database.md` | `cargo test --locked --test db` |
| Scheduling rules | `src/scheduler` | `docs/internals.md` | `cargo test --locked --test scheduler --test scheduler_rules`, `./verification/check.sh scheduler` |
| Workers and jobs | `src/worker.rs`, `src/worker_cmd` | `docs/internals.md`, `docs/workers.md` | `cargo test --locked --test runtime`, `./verification/check.sh runtime` |

- Use a new temporary folder for each test database and mailbox.
- `crates/podly-db` must not depend on the CLI, sandbox or scheduler.
- A worker counts as dead only by the rule in `src/worker_cmd/place.rs`. Never retry a job automatically.
- Before a release, run `cargo package --locked --workspace` in a clean checkout.

## Inside a sandbox

This repository's [`.podly/`](.podly) has an image with Rust and Podman. Run `podly run` for ordinary work.
To run containers inside it, for example to test `podly run`, stop the sandbox and start it on the host with these options.

```sh
podly run --cap-add=SETUID --cap-add=SETGID --cap-add=SYS_CHROOT --device=/dev/net/tun
```

Then test the new binary in a temporary folder. In the repository it would build the development image.

```sh
cargo build --locked
bin="$PWD/target/debug/podly"
(cd "$(mktemp -d)" && "$bin" tmp --offline -- id)
```

Sandboxes with network access may not start there, because the outer sandbox blocks network settings that they need. Test those on the host.

`podly stop` deletes the inner `~/.config/podly`. To keep it, add the line `podly-config:/home/dev/.config/podly` to `.podly/volumes.txt` on the host before you start.
