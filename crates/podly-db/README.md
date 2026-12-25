# Podly DB

An embedded key-value database for Rust programs that share a directory, on one or more Unix hosts.
It supports transactions over several keys, without a server or lock service.

**It is experimental** and depends on the [operating contract](#operating-contract).

* **Consistent snapshots** show one complete revision, which may not be the latest.
* **Atomic updates** apply all changes together, and only if the revision you read is still current.
* **Safe retries** let you send the same attempt again after a lost reply. It is applied at most once.
* **Monotonic reads:** successive snapshots of one open handle never return an older revision.

`docs/database.md` describes the command-line interface.

## Use it

```rust
use podly_db::{Change, Database, Outcome};

fn main() -> std::io::Result<()> {
    // Create an empty database at a new path.
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("accounts");
    let mut db = Database::create(&path)?;

    // Prepare both opening balances from the same snapshot.
    let empty = db.snapshot()?;
    let opening = empty.prepare([
        Change::Put(b"A".to_vec(), vec![1]),
        Change::Put(b"B".to_vec(), vec![0]),
    ])?;

    // Commit both changes together.
    assert_eq!(db.commit(&opening)?, Outcome::Committed);

    // Read both balances from one frozen view.
    let balances = db.snapshot()?;
    assert_eq!(balances.get(b"A"), Some(&[1][..]));
    assert_eq!(balances.get(b"B"), Some(&[0][..]));

    Ok(())
}
```

* A **snapshot** is a read-only view of one revision. Check all conditions for an update on the same snapshot.
* An **attempt**, from `prepare`, is a proposed batch of changes with the database ID, the revision you read (its **base**) and a random ID. Preparing writes nothing.
* A **commit** applies the whole batch as the next revision, if the base is still current.

| Outcome | Meaning | Next step |
|---|---|---|
| `Committed` | The attempt was applied | None |
| `Conflict` | Another attempt took that revision. This one will never be applied | Read with `snapshot_through`, check your conditions again and prepare a new attempt |
| `Unknown`, or an error | The outcome is not known. The attempt may still be applied later | Keep the attempt. Call `resolve`, or `commit` with the same attempt |

**After a timeout, do not prepare the change again until the first attempt has a definite outcome.** Both attempts could be applied, because the database cannot tell that they represent the same change.

## Recover a lost reply

If another process may need to resolve the outcome, save the attempt **before** sending it.

```rust
use podly_db::{Attempt, Change, Database, Outcome};

fn main() -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("accounts");
    let saved = tmp.path().join("transfer-42");

    {
        // Start with the two accounts from the first example.
        let mut db = Database::create(&path)?;
        let opening = db.snapshot()?.prepare([
            Change::Put(b"A".to_vec(), vec![1]),
            Change::Put(b"B".to_vec(), vec![0]),
        ])?;
        assert_eq!(db.commit(&opening)?, Outcome::Committed);

        // Check both balances on the snapshot we will use for the transfer.
        let balances = db.snapshot()?;
        assert_eq!(balances.get(b"A"), Some(&[1][..]));
        assert_eq!(balances.get(b"B"), Some(&[0][..]));

        // Save the transfer before the filesystem can act on it.
        let transfer = balances.prepare([
            Change::Put(b"A".to_vec(), vec![0]),
            Change::Put(b"B".to_vec(), vec![1]),
        ])?;
        transfer.save(&saved)?;

        // Simulate losing the reply and the writer's in-memory state.
        let _lost_reply = db.commit(&transfer);
    }

    // Recover the original attempt and reopen only the matching database.
    let pending = Attempt::load(&saved)?;
    let mut db = Database::reopen(&path, pending.base().database())?;

    // Check whether this transfer won revision 2.
    assert_eq!(db.resolve(&pending)?, Outcome::Committed);

    // Read a snapshot that includes revision 2 before using the balances.
    let after = db.snapshot_through(&pending)?.expect("both revisions visible locally");
    assert_eq!(after.get(b"A"), Some(&[0][..]));
    assert_eq!(after.get(b"B"), Some(&[1][..]));

    Ok(())
}
```

* Use a new file name for each attempt, in a private directory outside every database. `check_external_path` helps with names from users.
* `save` writes a private file, syncs and verifies it, then links it to the final name. If it reports an error, do not send the attempt and do not reuse the name.
* The file contains keys and values unencrypted. Keep it until every process that needs the outcome has read it.
* `snapshot_through` returns `None` while a needed record is not visible yet. Try again later.

## Operating contract

The guarantees above hold only if the filesystem and its users meet these conditions.

* **Use one shared directory under a trusted, stable parent.**
  All hosts must agree on which writer created each name first.
  Creating a hard link must be atomic and must never replace an existing name.
  Clients may temporarily miss files, but reads must return genuine contents or a detectable error.
* **Create each database at a fresh path.**
  Only one concurrent creator can reserve the directory.
  A failed creation can leave a usable database or an unfinished directory.
  Never assume you own it after an error, initialize an existing directory or repair a missing identity file.
* **Remember which database you opened.**
  `Database::open` cannot detect that a database was replaced by another one at the same path.
  Save the ID from `db.id()` and pass it to `Database::reopen` later. It rejects a database with a different ID.
* **Run clients as the same filesystem user and check access from every host.**
  The database requests mode 0700 for directories and 0600 for files before the umask and access rules apply.
  Clients need to search and write the directory and read its files.
  The writer checks owner read permission and reads back its closed file, but cannot check another host’s access.
* **Give the library exclusive control of the directory.**
  Never edit, remove or replace committed files, abandoned private files or other names for those files.
  Published data must stay immutable even through aliases, writable mappings and delayed writes.
  Protect saved attempts from tampering because the integrity check cannot authenticate their origin.

To check a deployment, run the two-host probe described in `verification/database/shares/README.md`, with the intended mounts and users.
A passing run does not guarantee correct behavior in every failure.

These assumptions allow delay, duplicate requests, lost replies and stalled calls.
They exclude malicious writers, corruption, directory or mount replacement, independent servers accepting conflicting updates, storage rollback and storage that loses synced data.

**Commits reported as `Committed` survive a power failure.**
The database syncs each file before publishing it, and syncs its directory before returning a snapshot or a definitive answer.
On a local filesystem this costs one extra sync per commit.
Linux NFS clients send nothing for it, because the server must store a new name before it replies.
This therefore needs an NFS export with `sync`, not `async`.
If the server restarts while clients keep running, it must not lose names those clients have already read.

## Limits and costs

* 1 to 65,536 distinct keys per attempt, and 16 MiB in total. Keys and values are any bytes, also empty.
* **The history is never compacted.** Each commit adds one permanent file of 84 bytes plus keys and values, which usually takes a 4 KiB block. One commit per minute is about 2 GiB a year. Group changes that belong together.
* The first snapshot of a new handle reads the whole history: about 40 ms for 10,000 commits on a warm local disk, and much more over a network. Later ones read only what is new.
* An application that saves its own state can skip the records before it with `skip_to`.
* `inspect` validates every record from the beginning.

## Why it works

There is one numbered file per commit. To commit an attempt with base *k*, the library writes a private file, syncs, closes and verifies it, then links it to the name *k + 1*. **The link is the commit,** even if the reply is lost.

The library accepts a base *k* only after reading all records up to *k*, so *k* is never beyond the last revision. If *k* is before the last revision, the name *k + 1* already exists and the link fails. So only an attempt based on the last revision can be committed, and a retry always uses the same name.

An attempt gets a definite outcome if a client keeps resolving or resending it, the filesystem keeps serving requests, and written files eventually become visible. There is no time limit, and no writer is guaranteed to win against others.

## File format

Records start with an eight-byte magic and the database ID and end with a SHA-256 checksum. An attempt also has its base revision, random ID, a count, and its keys in ascending order, each with a delete or put tag. Numbers are big-endian, and lengths have 32 bits. A saved attempt has the same bytes as the record it proposes. The checksum detects damage, not forgery. The format may still change.

## Tests

```bash
cargo test --locked -p podly-db
cargo test --locked -p podly-db --example share_probe
./verification/check.sh database                                  # the models
python3 -Bu verification/database/shares/run.py --fs all --rows 8   # NFS and SSHFS in virtual machines
```

`verification/README.md` in the repository describes the models and their limits.
