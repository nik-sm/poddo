"""Two independent registered workers and an NFS server in disposable Debian guests."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
LAB = HERE / "database/shares"
sys.path.insert(0, str(LAB))
from run import Guest, mount

ROOTFS = os.getenv("PODLY_VM_ROOTFS_TAR")


def user(script):
    return "su probe -c " + shlex.quote(
        "cd /tmp/project && export HOME=/tmp/home XDG_RUNTIME_DIR=/tmp/run PODLY_MAILBOX=/mnt/box "
        "PODMAN_IGNORE_CGROUPSV1_WARNING=1 && " + script)


def together(clients, script):
    for vm in clients:
        vm.send(user(script(vm)))
    return [vm.read(timeout=210) for vm in clients]


def initialize(vm, reboot=False):
    vm.run("mkdir -p /dev/shm /dev/pts /sys/fs/cgroup && mount -t devpts devpts /dev/pts && "
           "mount -t tmpfs tmpfs /dev/shm && mount -t tmpfs tmpfs /tmp && mount --make-rshared / && "
           "chmod 1777 /tmp && mkdir /tmp/project /tmp/run /tmp/home /tmp/sc && "
           "chown -R 1000:1000 /tmp && chmod 700 /tmp/run && "
           "chmod 4755 /bin/newuidmap /bin/newgidmap")
    if ROOTFS:
        vm.run("mount -t tmpfs none /sys/fs/cgroup && "
               "for c in devices pids cpu,cpuacct; do mkdir /sys/fs/cgroup/$c && "
               "mount -t cgroup -o $c none /sys/fs/cgroup/$c || break; done; "
               "grep /sys/fs/cgroup/cpu,cpuacct /proc/mounts")
        print(vm.run("runc --version && grep ' cgroup ' /proc/mounts"))
    else:
        vm.run("mount -t cgroup2 none /sys/fs/cgroup")
    if vm.node == "1":
        vm.run("mount -t ext4 /dev/vda /tmp/home && chown 1000:1000 /tmp/home && "
               "echo deadd00d111122223333000000000001 >/etc/machine-id")
    if reboot:
        print(vm.run(user("podman ps -a")))
        return
    print(vm.run(user("podman --version && podman import /test.tar localhost/podly-base:latest")))
    # VFS creates a shifted copy of the image on first keep-id use. Finish
    # provisioning that layer before the experiment. No sync after registration.
    vm.run(user("podman run --rm --network none --userns keep-id:uid=1000,gid=1000 "
                "--user 1000:1000 localhost/podly-base bash -c true"))
    vm.run("sync")


def register(vm):
    return ("podly worker start --offline --skip-doctor --cpus 1 --ram-gb 1 "
            f"--scratch /tmp/sc --name w{vm.node} --gpus none")


def submit(vm):
    other = "2" if vm.node == "1" else "1"
    return f"podly cluster submit --force --quiet --node w{other} --ram-gb 1 --disk-gb 0"


def batch(vm):
    return ("set -e; echo test >/tmp/input; for n in 1 2 3; do " + submit(vm) +
            """ --input /tmp/input --require-output ok --cmd 'echo "$PODLY_TASK_ID" >>/podly-scratch/starts; """
            "cat input/input >output/ok' >>/tmp/tasks; done; podly cluster wait $(cat /tmp/tasks) --json --timeout 150")


def exercise(server, a, b):
    clients = (a, b)
    for vm in (server, a, b):
        print(vm.read(b"BOOTED"))
    mount(server, clients, "nfs", "ext4")
    for vm in clients:
        initialize(vm)
    a.run(user("mkdir /mnt/box"))
    print(together(clients, register))
    a.run(user('podly cluster submit -q --force --node nobody --cmd false >task && podly cluster cancel "$(cat task)"'))
    results = together(clients, batch)
    for owner, lines in zip((b, a), results):
        tasks = json.loads("\n".join(lines))
        assert len(tasks) == 3 and all(t["status"] == "succeeded" and t["node"] == "w" + owner.node
                                       for t in tasks), tasks
        assert sorted(owner.run("cat /tmp/sc/starts")) == sorted(t["task_id"] for t in tasks)
    server.run('test "$(cat /export/box/delivery/*/output/ok |grep -cx test)" = 6')
    print("Six cross-host deliveries and start records checked")

    # A job sees only itself and cannot harm its worker. The next jobs run
    # on the same worker.
    b.run(user(submit(b).replace(" --quiet", "") + " --wait --timeout 60 --cmd "
               "'set -- /proc/[0-9]*; test \"$*\" = \"/proc/1 /proc/2\"; kill -9 1; kill -9 -1 || true; test $$ = 2'"))
    print("A job is confined to its own processes")

    (cancel,), (crash,) = together(clients, lambda vm: submit(vm) +
                                  """ --cmd 'echo "$PODLY_TASK_ID" >>/podly-scratch/marker; sleep 240'""")
    together(clients, lambda vm: "for n in $(seq 1 150); do test -s /tmp/sc/marker && break; sleep .25; done; "
             "test -s /tmp/sc/marker")
    cid, = a.run(user('podman inspect -f "{{.Id}}" podly-worker.w1'))
    assert len(cid) == 64 and all(c in "0123456789abcdef" for c in cid)
    a.run(user(f"podman kill {cid} && podly cluster cancel {cancel}"))
    a.run(user(f"podly cluster wait {cancel} --timeout 80 --json >result; test $? = 2 && grep canceled result"))
    b.run(user("podly cluster submit --force --node w2 --ram-gb 1 --disk-gb 0 --wait --timeout 60 --cmd true"))
    print(a.run(user(register(a))))
    b.run(user(f"podly cluster wait {crash} --timeout 80 --json >result; test $? = 2 && grep crashed result"))
    assert a.run("cat /tmp/sc/marker") == [crash]
    assert b.run("cat /tmp/sc/marker") == [cancel]
    # Power off a whole worker during a second job. The server and
    # submitter survive, as do the local engine store and launch ledger.
    job, = b.run(user(submit(b) + " --cmd '"
                      "touch /podly-scratch/power; sleep 240'"))
    a.run("for i in $(seq 1 150); do test -f /tmp/sc/power && break; sleep .2; done; "
          "test -f /tmp/sc/power")
    a.proc.kill()
    a.proc.wait()
    a = a.restart()
    print(a.read(b"BOOTED"))
    print(a.run("connect nfs"))
    initialize(a, reboot=True)
    print(a.run(user(register(a)), timeout=150))
    b.run(user(f"podly cluster wait {job} --timeout 80 --json >power; test $? = 2 && grep crashed power"))
    print(b.run(user("podly cluster submit --force --node w1 --ram-gb 1 --disk-gb 0 --wait --timeout 60 --cmd true")))
    print("Cold restart and delivery passed")
    clients = (a, b)
    job, = b.run(user(submit(b) + " --cmd 'touch /podly-scratch/last; sleep 5; echo ok >output/ok'"))
    a.run("for i in $(seq 1 150); do test -f /tmp/sc/last && break; sleep .2; done")
    print(together(clients, lambda vm: f"podly worker stop --drain --wait --name w{vm.node}"))
    b.run(user(f"podly cluster wait {job} --timeout 5"))
    # The second machine never comes back. Only a person can say so.
    print(b.run(user("podly worker start --offline --skip-doctor --cpus 1 --ram-gb 1 --scratch /tmp/sc --name w2 --gpus none")))
    lost, = a.run(user(submit(a) + " --cmd 'touch /podly-scratch/never; sleep 240'"))
    b.run("for i in $(seq 1 150); do test -f /tmp/sc/never && break; sleep .2; done; test -f /tmp/sc/never")
    b.proc.kill()
    b.proc.wait()
    a.run(user("! podly worker stop --name w2 2>refused && grep 'runs on' refused"))
    print(a.run(user("podly worker stop --name w2 --gone --yes; podly worker stop --name w2 --gone --yes")))
    a.run(user(f"podly cluster wait {lost} --timeout 20 --json >lost; test $? = 2 && grep crashed lost"))
    print("Cancellation, independent progress, replacement and a lost machine passed")


def main():
    if not __debug__:
        raise RuntimeError("Enable Python assertions")
    if ROOTFS and not (Path(ROOTFS).is_absolute() and Path(ROOTFS).is_file()):
        raise SystemExit("Set PODLY_VM_ROOTFS_TAR to an absolute path to a worker rootfs tar file")
    target = "x86_64-unknown-linux-musl"
    with tempfile.TemporaryDirectory(prefix="podly-cluster-") as work:
        subprocess.run(["cargo", "build", "--locked", "--release", "--target", target,
                        "--target-dir", f"{work}/target"], check=True)
        os.chdir(work)
        subprocess.run(["bash", LAB / "build.sh"], check=True)
        os.environ["PATH"] = f"{work}/tools/usr/bin:{work}/tools/usr/sbin:" + os.environ["PATH"]
        subprocess.run(["bash", HERE / "cluster-guest.sh", f"target/{target}/release/podly"], check=True)
        os.environ["LD_LIBRARY_PATH"] = f"{work}/tools/usr/lib/x86_64-linux-gnu"
        memory = 3072 if ROOTFS else 1024
        disk = Path("cluster.raw")
        with disk.open("xb") as file:
            file.truncate(768 * 1024 * 1024)
        subprocess.run(["mkfs.ext4", "-q", disk], check=True)
        local = Path("worker.raw")
        with local.open("xb") as file:
            file.truncate((2048 if ROOTFS else 768) * 1024 * 1024)
        subprocess.run(["mkfs.ext4", "-q", local], check=True)
        with ExitStack() as stack:
            left, right, top, bottom = [stack.enter_context(sock) for _ in range(2) for sock in socket.socketpair()]
            exercise(Guest(stack, "server", [(left, 1), (top, 2)], disk, memory),
                     Guest(stack, "1", [(right, 3)], local, memory), Guest(stack, "2", [(bottom, 4)], memory=memory))


if __name__ == "__main__":
    main()
