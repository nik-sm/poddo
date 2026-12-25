# Changelog

<!-- At release time, rename Unreleased to `vA.B.C - YYYY-MM-DD`
     The release workflow copies that section into GitHub Releases. -->

## v0.3.0 - 2026-12-25

- **Sandbox.** `podly run` and `podly tmp` run commands and coding agents in rootless Podman, with network access limited to an allowlist. New or changed `.podly/` project settings need your approval.
- **Cluster.** `podly worker` and `podly cluster` run jobs on Linux machines that share a filesystem, without a server. A job starts at most once.
- **Database.** `podly db` keeps a transactional key-value map in ordinary files.
