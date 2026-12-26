"""Try to reproduce two successful O_EXCL opens on separate Linux NFS clients."""

import os
import socket
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

from run import Guest, HERE, mount

# Keep the shell PID constant. Redirect once, report the outcome over the
# original console, then hold the empty file open until both clients reply.
CLIENT = (
    "su probe -c 'set -C; echo pid=$$; echo READY; while read file; do "
    'if { echo created >&3; echo OPEN >&3; read go; echo NODE; } 3>&1 >"$file"; '
    "then echo DONE 0; else echo OPEN; read go; echo DONE 0; fi; done'"
)


def race(server, clients):
    for vm in clients:
        vm.send(CLIENT.replace("NODE", vm.node))
        print(vm.node, vm.read(b"READY"))
    doubles = 0
    for i in range(180):
        # Sweep the launch skew in both directions, using a fresh name each time.
        delay = (i % 31 - 15) / 1000
        first, last = clients if delay < 0 else reversed(clients)
        first.send(f"/mnt/race{i}")
        time.sleep(abs(delay))
        last.send(f"/mnt/race{i}")
        replies = [vm.read(b"OPEN") for vm in clients]
        for vm in clients:
            vm.send("go")
        for vm in clients:
            vm.read()
        for reply in replies:
            if reply != ["created"] and not (len(reply) == 1 and reply[0].endswith("File exists")):
                raise RuntimeError((i, replies))
        winners = [vm.node for vm, reply in zip(clients, replies) if reply == ["created"]]
        data = server.run(f"cat /export/race{i}")
        if len(data) != 1 or data[0] not in winners:
            raise RuntimeError((i, replies, data))
        if len(winners) == 2:
            print("both opened", i, replies, "server read", data)
            doubles += 1
    print("double opens in 180 races:", doubles)
    if doubles:
        raise SystemExit(1)


def experiment():
    disk = Path("export.raw")
    with disk.open("xb") as f:
        f.truncate(768 * 1024 * 1024)
    subprocess.run(["mkfs.ext4", "-q", disk], check=True)
    with ExitStack() as stack:
        a, b, c, d = [stack.enter_context(s) for _ in range(2) for s in socket.socketpair()]
        server = Guest(stack, "server", [(a, 1), (c, 2)], disk)
        clients = [Guest(stack, "1", [(b, 3)]), Guest(stack, "2", [(d, 4)])]
        for vm in [server, *clients]:
            print(vm.read(b"BOOTED"))
        mount(server, clients, "nfs", "ext4")
        race(server, clients)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="podly-noclobber-") as work:
        os.chdir(work)
        subprocess.run(["bash", HERE / "build.sh"], check=True)
        os.environ["LD_LIBRARY_PATH"] = f"{work}/tools/usr/lib/x86_64-linux-gnu"
        os.environ["PATH"] = f"{work}/tools/usr/bin:{work}/tools/usr/sbin:" + os.environ["PATH"]
        experiment()
