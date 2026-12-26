# Future work

These are ideas, not commitments.

- **Enforce CPU and RAM reservations.** Today they only decide which jobs fit. Enforcement without root needs cgroups v2 with delegated controllers. Older systems lack these and must keep working without enforcement.
- **Start workers at boot.** Podly leaves this to cron or systemd. The [cron example](workers.md#start-at-boot) is untested.
- **Machine-checked proofs for any number of jobs and workers,** probably in Lean. The current [models and tests](../verification/README.md) cover only small configurations. The first proofs would show that a transaction is committed at most once and that a job starts at most once. They would cover the design, not the Rust code.
