# NFS setup for two machines

This example uses two Debian or Ubuntu machines on a private network.

| Machine | Address | Path of the share |
|---|---|---|
| Server, which also submits jobs | `192.168.1.10` | `/srv/podly` |
| Worker | `192.168.1.11` | `/mnt/podly` |

Before you start:

- The server must have no other NFS exports, because `fsid=0` makes this folder the root of the NFSv4 namespace.
- `/srv/podly` must be on a local ext4 or XFS disk.
- `id -u` and `id -g` must print the same numbers on both machines.
- NFS trusts the user IDs that clients send. Allow only the worker to reach TCP port 2049, and never expose it to the internet.

## 1. Server

Run this as the user who will use podly.

```sh
sudo apt install nfs-kernel-server
sudo mkdir -m 0700 /srv/podly && sudo chown "$(id -u):$(id -g)" /srv/podly
sudoedit /etc/exports
```

Add this line, without a space before the parenthesis:

```text
/srv/podly 192.168.1.11(rw,sync,root_squash,no_subtree_check,fsid=0)
```

`sync` is required. With `async`, a power failure on the server can lose data that workers have already used.

```sh
sudo systemctl enable --now nfs-kernel-server
sudo exportfs -ra
sudo exportfs -v
```

## 2. Worker

The mount point is owned by root, so that nothing can be written there while the share is not mounted.

```sh
sudo apt install nfs-common
sudo mkdir -m 0755 /mnt/podly
sudo mount -t nfs -o vers=4.2,proto=tcp,hard 192.168.1.10:/ /mnt/podly
findmnt --mountpoint /mnt/podly
```

To mount it at boot, add this line to `/etc/fstab`:

```text
192.168.1.10:/ /mnt/podly nfs vers=4.2,proto=tcp,hard,_netdev 0 0
```

With `hard`, programs that use the share wait while the server is down, and continue when it is back.

## 3. Check

Run this on the worker as the user who will use podly.

```sh
cd /mnt/podly && mkdir check && echo hello > check/original
ln check/original check/link
stat -c '%d %i %h' check/original check/link
```

The two lines must be identical and end in 2. For a full check, run the [two-machine test](../verification/database/shares/README.md#test-an-actual-share).

Then create the mailbox and [start the worker](workers.md). Use `/srv/podly/mailbox` on the server and `/mnt/podly/mailbox` on the worker.

```sh
mkdir /mnt/podly/mailbox
```

More on NFS: [Ubuntu's guide](https://ubuntu.com/server/docs/how-to/networking/install-nfs/) and [exports(5)](https://man7.org/linux/man-pages/man5/exports.5.html).
