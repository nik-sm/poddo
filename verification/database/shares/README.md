# Test Podly DB on shared filesystems

| Test | Purpose |
|---|---|
| [Two-machine test](#test-an-actual-share) | Tests your own share, without changing its network, mounts or services |
| [Lab with three virtual machines](#run-the-vm-lab) | Interrupts filesystem requests at chosen points, without touching a real share |

Results in the lab. The database was tested on ext4, XFS and Btrfs servers, the mailbox on ext4:

| Filesystem | Database | Mailbox |
|---|---|---|
| NFSv4.2 with `sync` | Passes | Passes |
| SSHFS | Passes | Does not work. Clients see [different inodes](https://man7.org/linux/man-pages/man1/sshfs.1.html) for two links to one file, so podly cannot confirm that outputs were delivered |
| SMB | Does not work. Creating a file can report an error after it succeeded | Does not work |

A passing test does not guarantee the [storage requirements](../../../crates/podly-db/README.md#operating-contract). It cannot cover every failure, and it does not test a power failure of your server.

## Test an actual share

You need two Linux machines with the share mounted, the same user ID, `findmnt`, and SSH from A to B without a password prompt. Machine A also needs Python 3.9 or later.
Build the same revision on both machines.

```sh
cargo build --locked --release -p podly-db --example share_probe
```

Run the test on A. In this example, A sees the share at `/share/scratch` and B sees the same folder at `/mnt/scratch`.

```sh
python3 verification/database/probe.py /share/scratch --rows 2000 \
  --peer host-b --peer-parent /mnt/scratch \
  --peer-binary /work/podly/target/release/examples/share_probe
```

The test makes both machines compete for the same revision, loses a reply and recovers it, then runs up to eight writers at once and compares the contents on both machines.
Run it three times, then swap the machines and repeat.

- The output lists conflicts, unknown outcomes, latency in microseconds and disk usage. It also contains mount options, so review it before you share it.
- Each run creates a new folder. Two-machine runs and failed runs leave it in place. Delete it when no client uses it any more.

To test one machine only, run `python3 verification/database/probe.py . --rows 2000`.

## Run the VM lab

You need Debian 13 amd64, Python 3, the Rust build tools, about 3 GiB of free RAM and several GiB of temporary storage. It does not need root or KVM.

```sh
rustup target add x86_64-unknown-linux-musl
python3 -Bu verification/database/shares/run.py --protocol nfs --fs ext4 --rows 8    # short
python3 -Bu verification/database/shares/run.py --fs all --rows 32                   # everything
```

Two client VMs and one server VM run under QEMU on a private network. The script downloads current Debian packages, so keep the log with the package versions. It deletes the VMs and disks when it ends.

It tests these cases:

- **Interrupted writes.** The disk fills up, the connection drops or the writer is killed during a write. No partial record may become visible.
- **Competing commits.** A client dies or loses its connection before, during and after the hard link is created. Exactly one writer may win, and every saved attempt must get the correct outcome.
- **Load.** Up to eight writers run at once, with delayed and dropped packets. No commit may be lost or applied twice.
- **Restart.** The server is stopped cleanly and restarted with the same disk. All commits must still be there.

## Linux NFS exclusive-create race

On NFS, two clients can both succeed in creating the **same file** with `O_EXCL`. This happened in 13 of 480 trials where both clients used the same process ID, and in none of 240 trials with different IDs (Linux 6.12, NFSv4.2, ext4). The trials were timed to provoke it.

The [Linux client](https://github.com/torvalds/linux/blob/v6.12/fs/nfs/nfs4proc.c#L3118-L3121) identifies a create request by a clock value and the process ID. If both are equal on two machines, the [server](https://github.com/torvalds/linux/blob/v6.12/fs/nfsd/nfs4proc.c#L268-L321) treats the second request as a [retry](https://www.rfc-editor.org/rfc/rfc8881.html#section-18.16.3) of the first.

**Do not use `O_EXCL` on a shared name to choose a writer.** Podly DB writes each record to a file with a random name, then creates a hard link to the shared name. In 500 link races there was always exactly one winner.

To try to reproduce the race in the lab:

```sh
python3 -Bu verification/database/shares/noclobber.py
```
