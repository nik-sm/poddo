# Working on Poddo

This checkout builds the `poddo` Rust CLI. Use `cargo run --locked -- commands --json` to inspect the current command tree. A binary on PATH or under `target/release` may be older. Running the CLI without arguments starts or attaches to a sandbox.

- Start with `src/cli.rs` for routing and help. Clap derives the command index from these definitions and the argument structs in the command modules.
- Sandbox launch and re-entry live in `src/sandbox.rs`. Project and host settings resolve in `src/config.rs`.
- For cluster work, read `docs/task-spec.md` or run `poddo cluster spec`. Use `poddo cluster nodes --json` and `poddo cluster submit --dry-run --json --cmd 'echo ok'` to check a configured mailbox without submitting. Use a temporary mailbox for tests. Direct `worker run` executes tasks in the current environment.
- Keep JSON, task IDs and raw logs free of added styling. Human output helpers live in `src/output.rs`.

Run the CI checks from the repository root.

```sh
cargo +nightly fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The Rust tests use a simulated Podman runner and a real local worker subprocess. For nested Podman in this checkout, see [Developing Poddo inside Poddo](README.md#developing-poddo-inside-poddo). Run the offline smoke test in a temporary workspace. The full `selftest.sh` needs a host with Podman. Set `PODDO_BIN` to the absolute path of the freshly built binary so the script tests this checkout.
