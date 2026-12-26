# Changelog

<!-- At release time, rename Unreleased to `vA.B.C - YYYY-MM-DD`
     The release workflow copies that section into GitHub Releases. -->

## v0.3.0 - 2026-12-25

- **Sandbox.** `podly run` and `podly tmp` run commands and coding agents in rootless Podman, with network access limited to an allowlist. New or changed `.podly/` project settings need your approval.
- **Cluster.** `podly worker` and `podly cluster` run jobs on Linux machines that share a filesystem, without a server. A job starts at most once.
- **Database.** `podly db` keeps a transactional key-value map in ordinary files.

**Upgrading from v0.2.0.** Poddo is now Podly. Rename each project's `.poddo/` folder to `.podly/`. Under `~/.config/` and `~/.local/state/`, rename `poddo/` to `podly/` or merge the folders if both exist. Review your settings with `podly info` (formerly `poddo describe`). Use `podly run` for persistent sandboxes and `podly tmp` for disposable ones. Start cluster workers with a fresh mailbox.
