"""Exercise Podly DB over NFS and SSHFS in three isolated, unprivileged VMs."""

import argparse
import json
import os
import select
import socket
import subprocess
import sys
import tempfile
import time
import traceback
from contextlib import ExitStack
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from probe import distribution


def executable(command, name):
    output = subprocess.check_output(
        ["cargo", *command, "-p", "podly-db", "--locked", "--release",
         "--target", "x86_64-unknown-linux-musl", "--message-format=json-render-diagnostics"])
    for line in output.splitlines():
        obj = json.loads(line)
        if obj.get("executable") and obj["target"]["name"] == name:
            return obj["executable"]
    raise RuntimeError(f"cargo did not produce {name}")


class Guest:
    def __init__(self, stack, node, interfaces, disk=None, memory=1024):
        self.node = node
        self.restart = lambda: Guest(stack, node, interfaces, disk, memory)
        self.buffer = b""
        kernel, = Path("tools/boot").glob("vmlinuz-*")
        kvm = os.getenv("PODLY_VM_KVM") == "1"
        args = ["qemu-system-x86_64", "-accel", "kvm" if kvm else "tcg", "-cpu", "host" if kvm else "max", "-m", str(memory),
                "-nodefaults", "-no-reboot", "-display", "none", "-serial", "stdio",
                "-L", "tools/usr/share/qemu", "-bios", "tools/usr/share/seabios/bios-256k.bin",
                "-kernel", kernel, "-initrd", "image.cpio", "-device", "virtio-rng-pci",
                "-append", f"console=ttyS0 quiet loglevel=3 panic=-1 node={node}"]
        for i, (sock, mac) in enumerate(interfaces):
            args.extend(["-netdev", f"socket,id=n{i},fd={sock.fileno()}", "-device",
                         f"virtio-net-pci,netdev=n{i},mac=52:54:00:99:aa:0{mac},romfile="])
        if disk:
            args.extend(["-drive", f"file={disk},format=raw,if=virtio,cache=none"])
        self.proc = stack.enter_context(subprocess.Popen(
            args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            pass_fds=[sock.fileno() for sock, _ in interfaces]))
        stack.callback(self.proc.terminate)

    def read(self, marker=b"DONE ", timeout=90):
        deadline = time.monotonic() + timeout
        lines = []
        while True:
            if b"\n" not in self.buffer:
                if not select.select([self.proc.stdout], [], [], max(0, deadline - time.monotonic()))[0]:
                    raise TimeoutError((self.node, lines[-8:], self.buffer))
                chunk = os.read(self.proc.stdout.fileno(), 65536)
                if not chunk:
                    raise EOFError((self.node, lines[-8:], self.buffer))
                self.buffer += chunk
                continue
            line, self.buffer = self.buffer.split(b"\n", 1)
            line = line.rstrip(b"\r")
            if line.startswith(b"DONE "):
                if marker != b"DONE " or line != b"DONE 0":
                    raise RuntimeError((self.node, line, lines[-8:]))
            if line.startswith(marker):
                return lines
            lines.append(line.decode(errors="replace"))

    def send(self, command):
        self.proc.stdin.write((command + "\n").encode())
        self.proc.stdin.flush()

    def run(self, command, timeout=90):
        self.send(command)
        return self.read(timeout=timeout)

    def probe(self, root, args):
        return self.run(f"su probe -c 'share_probe {root} {args}'", timeout=300)


def reconnect(server, b, protocol, name):
    # B's interface is down. Keep its mount, replace its protocol session.
    server.run(f"echo {name} >/export/session-{name}")
    if protocol == "nfs":
        print("expired", server.run("expire_b"))
    else:
        print("disconnected ssh", b.run("old=$(pidof ssh) && echo $old && kill -9 $old"))
    b.run("ip link set eth0 up")
    # Reading a brand-new file requires a working connection.
    b.run(f"su probe -c 'grep -qx {name} /mnt/session-{name}'")
    if protocol == "nfs":
        print("new NFS client", server.run("new_client"))
    else:
        print("new ssh", b.run('new=$(pidof ssh) && test "$old" != "$new" && echo "$new"'))


def large_write(server, a, b, protocol):
    root = "/mnt/large"
    identity, = a.probe(root, "init")
    a.probe(root, f"large {identity}")
    b.run('d=$(mktemp -d) && mkfifo "$d/submit" && exec 3<>"$d/submit" && '
          'submit /mnt/large interrupted chunk chunk')
    # Half a MiB has crossed the wire. The writer still owns the descriptor.
    server.run('test ! -e /export/large/db/1 && '
               'test "$(stat -c %s /export/large/db/.private-*)" = 524288 && '
               'head -c 524288 /export/large/saved | cmp - /export/large/db/.private-*')
    b.run("ip link set eth0 down")
    reconnect(server, b, protocol, "write")
    result, = b.run("printf x >&3 && wait $pid && grep 'interrupted submission' $d/log "
                    "|| { cat $d/log; false; }", timeout=180)
    print(result)
    if "Ok(Committed)" in result:
        server.run("cmp /export/large/saved /export/large/db/1")
    else:
        server.run("test ! -e /export/large/db/1 || cmp /export/large/saved /export/large/db/1")
    for vm in (a, b):
        vm.probe(root, f"recover-large {identity}")
    server.run("cmp /export/large/saved /export/large/db/1 && test ! -e /export/large/db/2")
    print("multi-request write and exact recovery passed")
    return root, f"check-large {identity}"


def late_loser(server, a, b, path, protocol):
    server.run("delay_b")
    print("queued", b.run("printf x >&3 && await_link_rpc && sleep 0.1"),
          server.run("/sbin/tc -s qdisc show dev ifb0 | grep -E 'backlog [1-9]'"))
    b.proc.kill()
    b.proc.wait(timeout=10)
    server.run(f"test ! -e {path}/db/2")
    a.run("go")
    # A has finished. Catch the actual delayed server call at the occupied
    # position. This also rules out accidentally delaying only a lookup.
    server.run("fsfreeze --freeze /export")
    frame = "nfsd4_link" if protocol == "nfs" else "do_linkat"
    try:
        print("late arrival", server.run(f"cmp {path}/first {path}/db/2 && blocked_rpc {frame}"))
    finally:
        server.run("fsfreeze --unfreeze /export")
    server.run(f"while grep -q {frame} /proc/[0-9]*/stack 2>/dev/null; do sleep 0.03; done; "
               f"cmp {path}/first {path}/db/2 && /sbin/tc qdisc del dev eth1 ingress && "
               "/sbin/tc qdisc del dev ifb0 root")


def faults(server, a, b, case, protocol):
    root = f"/mnt/{case}"
    path = f"/export/{case}"
    identity, = a.probe(root, "init")
    a.probe(root, f"seed {identity}")
    # A saves the transfer and waits. B saves a rival and also submits
    # an exact saved handle through the Rust test binary's sealed barrier.
    a.send(f"su probe -c 'share_probe {root} first {identity}'; test $? = 42")
    a.read(b"ready")
    proposal = "second" if case in ("excluded", "late") else "first"
    barrier = "dirty" if case == "write" else "sealed"
    b.run(f"stage {root} {identity} {proposal} {barrier}")
    if case == "excluded":
        a.run("go")  # Occupy the target before the late competitor arrives.

    if case == "late":
        late_loser(server, a, b, path, protocol)
    elif case == "excluded" and protocol != "nfs":
        # A cached positive lookup can exclude B without a server LINK.
        b.run("printf x >&3 && await_log $pid $d/log 'barrier linked' && "
              "kill -9 $pid && { wait $pid; test $? = 137; }")
        server.run(f"cmp {path}/first {path}/db/2")
    else:
        interrupt(server, b, path, case, protocol)

    if case in ("late", "delayed"):
        b = b.restart()
        print("cold client", b.read(b"BOOTED"))
        print(b.run(f"connect {protocol}"))
    if case not in ("excluded", "late"):
        a.run("go")
    if case == "write":
        abandoned, selected = server.run(f"stat -c %i {path}/db/.private-* {path}/db/2")
        if int(abandoned) == int(selected):
            raise RuntimeError("retry published the abandoned private inode")
    a.probe(root, f"reverse {identity}")
    if case not in ("late", "delayed"):
        b.run("echo go >&4 && wait $other || { cat $d/other; false; }")
    for vm in (a, b):
        vm.probe(root, f"recover {identity}")
    server.run(f"cmp {path}/first {path}/db/2 && test ! -e {path}/db/4")
    print(case, "restored balances, exact receipts and duplicate submissions passed", flush=True)
    return b, identity


def interrupt(server, b, path, case, protocol):
    server.run("fsfreeze --freeze /export")
    try:
        b.run("printf x >&3")
        if case == "write":
            print(case, server.run("blocked_rpc nfsd4_write"))
            # Final close may itself wait for writeback. Reap after thaw.
            b.run("kill -9 $pid")
        else:
            frame = "nfsd4_link" if protocol == "nfs" else "do_linkat"
            print(case, server.run(f"blocked_rpc {frame}"), b.run("issuer_link"))
        if case == "lost":
            b.run("ip link set eth0 down")
        elif case == "delayed":
            # Remove the whole machine, including kernel and caches.
            b.proc.kill()
            b.proc.wait(timeout=10)
        elif case != "write":
            b.run("kill -9 $pid && reap_issuer")
        if case == "excluded":
            server.run(f"cmp {path}/first {path}/db/2")
        else:
            server.run(f"test ! -e {path}/db/2")
    finally:
        server.run("fsfreeze --unfreeze /export")

    if case == "write":
        b.run("reap_issuer")
        server.run(f"test ! -e {path}/db/2 && cmp {path}/first {path}/db/.private-*")
    else:
        server.run(f"while [ ! -e {path}/db/2 ]; do sleep 0.03; done; cmp {path}/first {path}/db/2")
    if case == "lost":
        # The winning bytes are installed but the issuer still awaits the RPC.
        b.run("issuer_link && kill -9 $pid")
        reconnect(server, b, protocol, "link")
        b.run("reap_issuer")


def measure(server, a, b, n, total, lag=False):
    root = f"/mnt/run{a.node}-{n}"
    if lag:
        root += "-lag"
    identity, = a.probe(root, "init")
    count = total // n
    clients = [a, b][:n]
    if lag:
        b.run("/sbin/tc qdisc add dev eth0 root netem delay 8ms 2ms")
    for index, vm in enumerate(clients):
        ids = " ".join(map(str, range(index, n, 2)))
        delay = 5 if n == 2 else 0
        vm.send(f"su probe -c 'writers {root} {identity} {count} {delay} {ids}'")
    for vm in clients:
        vm.read(b"ready")
    if lag:
        # Only B's link is impaired. A is free to advance the database.
        server.run("/sbin/tc qdisc add dev eth1 root netem loss 100%")
    begin = time.monotonic()
    for vm in clients:
        vm.send("go")
    if lag:
        time.sleep(0.6)
        print("partition", server.run(
            "/sbin/tc -s qdisc show dev eth1 | grep -E 'dropped [1-9]' && "
            "/sbin/tc qdisc replace dev eth1 root netem delay 8ms 2ms && "
            "/sbin/tc qdisc show dev eth1"))
    rows = [list(map(int, line.split())) for vm in clients for line in vm.read(timeout=900)]
    elapsed = time.monotonic() - begin
    if lag:
        server.run("/sbin/tc qdisc del dev eth1 root")
        print("delayed requests", b.run(
            "/sbin/tc -s qdisc show dev eth0 | grep -E 'Sent [1-9]' && "
            "/sbin/tc qdisc del dev eth0 root"))
    if len(rows) != total:
        raise ValueError(f"expected {total} transactions, got {len(rows)}")
    latency, read, conflicts, unknown = zip(*rows)
    check = f"check {identity} {n} {count}"
    opens = [vm.probe(root, check)[0] for vm in (a, b)]
    server.probe(f"/export/{Path(root).name}", check)
    size, = server.run(f"du -sk /export/{Path(root).name}/db")
    print(f"lag={lag} primary={a.node} writers={n} rows={total} elapsed_s={elapsed:.3f} "
          f"conflicts={sum(conflicts)} unknown={sum(unknown)} "
          f"txn_us={distribution(latency)} incremental_us={distribution(read)} "
          f"open_and_replay_us={opens} disk_KiB={size.split()[0]}", flush=True)
    return root, check


def mount(server, clients, protocol, fs):
    print(server.run(f"serve {protocol} {fs}"))
    for vm in clients:
        print(vm.run(f"connect {protocol}"))


def preflight(server, a, b):
    # Check exclusive creation and linking independently of the database.
    for vm in (a, b):
        vm.send(f"su probe -c 'set -C; echo {vm.node} >/mnt/unique'; echo result=$?")
    results = [vm.read()[-1] for vm in (a, b)]
    # Preserve both outcomes if either the shell or Rust probe fails.
    shell_file = server.run("cat /export/unique")
    for vm in (a, b):
        vm.send(f"su probe -c 'share_probe /mnt/rust-unique exclusive {vm.node}' || echo failed=$?")
    rust = [vm.read() for vm in (a, b)]
    rust_file = server.run("cat /export/rust-unique")
    print("exclusive creation", results, shell_file, rust, rust_file, flush=True)
    if results.count("result=0") != 1:
        raise RuntimeError(f"exclusive create race: {results}")
    winner = results.index("result=0") + 1
    if shell_file != [str(winner)]:
        raise RuntimeError("exclusive file overwritten")
    if rust.count(["created"]) != 1 or rust_file != [str(1 + rust.index(["created"]))]:
        raise RuntimeError(f"Rust exclusive create race: {rust}, observed {rust_file}")
    # SSHFS can return EPERM to the loser. Keep the strict errno failure,
    # but collect independent link, interruption and replay evidence too.
    unexpected = None
    if sorted(rust) != [["created"], ["exists"]]:
        unexpected = f"unexpected exclusive create response: {rust}"
        print(unexpected, flush=True)

    a.run("su probe -c 'echo A >/mnt/src1 && echo B >/mnt/src2'")
    for vm in (a, b):
        vm.send(f"su probe -c 'ln /mnt/src{vm.node} /mnt/winner'; echo result=$?")
    results = [vm.read()[-1] for vm in (a, b)]
    if results.count("result=0") != 1:
        raise RuntimeError(f"exclusive link race: {results}")
    winner = results.index("result=0") + 1
    server.run(f"cmp /export/src{winner} /export/winner && test $(stat -c %h /export/winner) = 2")
    for vm in (a, b):
        vm.run(f"su probe -c 'cmp /mnt/src{winner} /mnt/winner'")
    print("single winners, hard link and cross-client read checked")
    return unexpected


def exercise(protocol, fs, rows, restarts=1):
    disk = Path(f"{protocol}-{fs}.raw")
    with disk.open("xb") as file:
        file.truncate(768 * 1024 * 1024)
    subprocess.run([f"mkfs.{fs}", "-q", disk], check=True)
    with ExitStack() as stack:
        # Point-to-point Ethernet via inherited socket pairs. No host
        # interface, forwarded port, external network or shared directory.
        left, right, top, bottom = [stack.enter_context(sock)
                                   for _ in range(2) for sock in socket.socketpair()]
        server = Guest(stack, "server", [(left, 1), (top, 2)], disk)
        a = Guest(stack, "1", [(right, 3)])
        b = Guest(stack, "2", [(bottom, 4)])
        for vm in (server, a, b):
            print(vm.read(b"BOOTED"))
        mount(server, (a, b), protocol, fs)
        unexpected = preflight(server, a, b)
        full = a.run("mkdir /small && mount -t tmpfs -o size=192k,mode=0777 tmpfs /small && "
                     "su probe -c 'PODLY_DB_TEST_ROOT=/small PODLY_DB_TEST_ROLE=full "
                     "testdb --exact tests::subprocess --nocapture' && umount /small")
        if not any("ENOSPC after " in line for line in full):
            raise RuntimeError(full)
        print(full)
        checks = [large_write(server, a, b, protocol)]
        cases = ["write"] if protocol == "nfs" else []
        for case in cases + ["excluded", "lost", "delayed", "late"]:
            b, identity = faults(server, a, b, case, protocol)
            checks.append((f"/mnt/{case}", f"check-transfer {identity}"))
        checks.append(measure(server, a, b, 2, 8, lag=True))
        for first, second in ((a, b), (b, a)):
            for writers in (1, 2, 8):
                checks.append(measure(server, first, second, writers, rows))

        for iteration in range(restarts):
            print("restart", iteration + 1, "of", restarts, flush=True)
            # Restart the storage host with its disk, after an orderly barrier.
            for vm in (a, b):
                vm.run("umount /mnt")
            server.run("sync")
            server.proc.terminate()
            server.proc.wait(timeout=10)
            server = server.restart()
            print("cold server", server.read(b"BOOTED"))
            mount(server, (a, b), protocol, fs)
            # No retransmission may repair the evidence under inspection.
            server.run("cmp /export/large/saved /export/large/db/1")
            for root, check in checks:
                server.probe(f"/export/{Path(root).name}", check)
                for vm in (a, b):
                    vm.probe(root, check)
            print("server restart, read-only receipts and full replay passed")
        if unexpected:
            raise RuntimeError(unexpected)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rows", type=int, default=64,
                        help="transactions per regular workload, multiple of eight (default 64)")
    parser.add_argument("--fs", choices=("ext4", "xfs", "btrfs", "all"),
                        help="server disk format (default all for NFS, ext4 otherwise)")
    parser.add_argument("--protocol", choices=("nfs", "sshfs"),
                        help="limit the run to one protocol (default all)")
    parser.add_argument("--restarts", type=int, default=1,
                        help="server restart and full replay cycles per profile (default 1)")
    args = parser.parse_args()
    if args.restarts < 1:
        parser.error("use at least one restart")
    if not 0 < args.rows <= 8192 or args.rows % 8:
        parser.error("use a positive multiple of eight up to 8192")
    probe = executable(["build", "--example", "share_probe"], "share_probe")
    test = executable(["test", "--lib", "--no-run"], "podly_db")
    with tempfile.TemporaryDirectory(prefix="podly-db-shares-") as work:
        os.chdir(work)
        subprocess.run(["bash", HERE / "build.sh", probe, test], check=True)
        os.environ["LD_LIBRARY_PATH"] = f"{work}/tools/usr/lib/x86_64-linux-gnu"
        os.environ["PATH"] = f"{work}/tools/usr/bin:{work}/tools/usr/sbin:" + os.environ["PATH"]
        matrix(args)


def matrix(args):
    failed = []
    protocols = [args.protocol] if args.protocol else ["nfs", "sshfs"]
    for protocol in protocols:
        selection = args.fs or ("all" if protocol == "nfs" else "ext4")
        filesystems = ["ext4", "xfs", "btrfs"] if selection == "all" else [selection]
        for fs in filesystems:
            print("BEGIN", protocol, fs, flush=True)
            try:
                exercise(protocol, fs, args.rows, args.restarts)
            except Exception:
                failed.append((protocol, fs))
                traceback.print_exc()
                print("FAIL", protocol, fs, flush=True)
            else:
                print("PASS", protocol, fs, flush=True)
    if failed:
        raise SystemExit(f"failed profiles: {failed}")


if __name__ == "__main__":
    main()
