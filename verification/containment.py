#!/usr/bin/env python3
"""Linux experiments with one child subreaper per task. No Podly changes."""

import argparse
import ctypes
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

PR_SET_CHILD_SUBREAPER = 36
WALL = 0x40000000  # Linux __WALL includes clone children.


def become_subreaper():
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0):
        raise OSError(ctypes.get_errno(), "PR_SET_CHILD_SUBREAPER")


def until(condition, description, seconds=5):
    deadline = time.monotonic() + seconds
    while not condition():
        if time.monotonic() >= deadline:
            raise TimeoutError(description)
        time.sleep(0.01)


def drained():
    """Only ECHILD ends the wait. A zero PID means a child is still alive."""
    while True:
        try:
            pid, _ = os.waitpid(-1, os.WNOHANG | WALL)
        except ChildProcessError:
            return True
        if not pid:
            return False


def namespace_pids(entry):
    for line in Path("/proc", entry, "status").read_text().splitlines():
        if line.startswith("NSpid:"):
            return [int(pid) for pid in line.split()[1:]]
    raise RuntimeError("missing NSpid mapping")


def signal_children(sig):
    # This single-threaded probe is the only reaper. Never signal an
    # unverified PID from /proc, which can also miss children during exit.
    # The development image shares the outer /proc. A grandchild might
    # also live in a deeper namespace, so use the helper's column.
    column = len(namespace_pids("self")) - 1
    for entry in Path("/proc/thread-self/children").read_text().split():
        pid = namespace_pids(entry)[column]
        if pid <= 1:
            raise RuntimeError("unexpected child PID")
        status = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT | WALL)
        if status is None:
            os.kill(pid, sig)


def stop_tree():
    # Killing one generation can expose another. Repeat until wait confirms
    # there are no children. Use this only for our own local shell test.
    if drained():
        return True
    signal_children(signal.SIGKILL)
    return False


# All detached payloads self-expire even if the experiment is interrupted.
LATE_WRITE = """
touch ready
for i in $(seq 1 300); do
    if test -f release; then touch late; exit 0; fi
    sleep 0.05
done
exit 1
"""


def detached(command):
    return ["sh", "-c", f"setsid sh -c '{command}' </dev/null >/dev/null 2>&1 &"]


def helper():
    become_subreaper()
    command = "trap \"\" TERM; sleep 15 & touch ready; wait"
    subprocess.run(detached(command), check=True, timeout=3, start_new_session=True)
    until(Path("ready").exists, "detached task did not start")
    if drained():
        raise RuntimeError("detached task escaped")
    Path("adopted").touch()
    if sys.stdin.buffer.read(1) != b"":
        raise RuntimeError("expected EOF")
    if drained():
        raise RuntimeError("another task's cleanup killed this task")
    signal_children(signal.SIGTERM)
    until(stop_tree, "unconfirmed termination")
    Path("stopped").touch()


def local(root):
    # The launcher keeps a separate control pipe for each task. Closing only
    # A's writer simulates the EOF the helper sees when its worker dies.
    helpers = []
    try:
        for name in ("A", "B"):
            folder = root / name
            folder.mkdir()
            helpers.append(subprocess.Popen(
                [sys.executable, Path(__file__).resolve(), "--helper"],
                cwd=folder, stdin=subprocess.PIPE,
            ))
        for name in ("A", "B"):
            until((root / name / "adopted").exists, f"helper {name} failed")
        for name, proc in zip(("A", "B"), helpers):
            proc.stdin.close()
            if proc.wait(timeout=7) or not (root / name / "stopped").exists():
                raise RuntimeError(f"missing completion report for {name}")
            if name == "A" and helpers[1].poll() is not None:
                raise RuntimeError("helper B exited before its own stop request")
        print("Both helpers adopted detached processes and drained independently.")
    finally:
        for proc in helpers:
            proc.stdin.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()


def lose_helper():
    become_subreaper()
    subprocess.run(detached(LATE_WRITE), check=True, timeout=3)
    until(Path("ready").exists, "detached writer did not start")
    os._exit(31)  # Abrupt exit before cleanup or a completion report.


def helper_exit(folder, namespace):
    # Act as the outside observer, so even an orphan in the control
    # experiment can be reaped here. The writer cannot finish before release.
    become_subreaper()
    folder.mkdir()
    cmd = [sys.executable, Path(__file__).resolve(), "--lose-helper"]
    if namespace:
        cmd = ["unshare", "--user", "--map-current-user", "--pid", "--fork", *cmd]
    result = subprocess.run(cmd, cwd=folder, timeout=10)
    if result.returncode != 31:
        raise RuntimeError(f"helper did not run to the crash point: {result.returncode}")
    already_empty = drained()
    (folder / "release").touch()
    until(drained, "outside observer still has children")
    wrote = (folder / "late").exists()
    expected = (True, False) if namespace else (False, True)
    if (already_empty, wrote) != expected:
        raise RuntimeError(f"unexpected helper exit: empty={already_empty} wrote={wrote}")
    print("PID namespace init exited: no surviving writer" if namespace
          else "subreaper exited: detached writer survived")


def podman_case(folder, image, existing):
    # In the second case the outer launcher owns the long-lived container.
    # Only the exec client runs under the task's subreaper.
    folder.mkdir()
    cidfile = folder.with_suffix(".cid")
    launch = [
        "podman", "run", "--pull=never", "--network=none", "-d",
        "--cidfile", cidfile, "-v", f"{folder}:/probe", "-w", "/probe", image,
    ]
    try:
        if existing:
            subprocess.run(launch + ["sleep", "30"], check=True, timeout=10, stdout=subprocess.DEVNULL)
            cmd = ["podman", "exec", cidfile.read_text().strip(), *detached(LATE_WRITE)]
        else:
            cmd = launch + ["sh", "-c", LATE_WRITE]
        pid = os.fork()
        if pid == 0:
            try:
                become_subreaper()
                subprocess.run(cmd, check=True, timeout=10, stdout=subprocess.DEVNULL)
                until((folder / "ready").exists, "container payload did not start")
                if existing:
                    until(drained, "exec helper still has children")
                elif drained():
                    raise RuntimeError("run helper lost track of a live container")
                (folder / "release").touch()
                until(drained, "container monitor did not exit")
                until((folder / "late").exists, "no late write")
            except Exception as error:
                print(error, file=sys.stderr, flush=True)
                os._exit(1)
            os._exit(0)
        if os.waitpid(pid, 0)[1]:
            raise RuntimeError("Podman outcome differs from the local observation")
        print("exec into existing container: write AFTER ECHILD" if existing
              else "run in new container: child still present until release")
    finally:
        if cidfile.exists():
            cid = cidfile.read_text().strip()
            if len(cid) != 64 or any(c not in "0123456789abcdef" for c in cid):
                raise RuntimeError("missing or malformed container ID")
            subprocess.run(["podman", "rm", "--ignore", "-f", "-t", "0", cid],
                           check=True, timeout=12, stdout=subprocess.DEVNULL)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--helper", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--lose-helper", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--pid-namespace", action="store_true", help="also test unshare with a private PID namespace")
    parser.add_argument("--image", help="also run both Podman probes with this local image")
    args = parser.parse_args()
    if args.lose_helper:
        lose_helper()
    elif args.helper:
        helper()
    else:
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            local(root)
            helper_exit(root / "control", False)
            if args.pid_namespace:
                helper_exit(root / "namespace", True)
            if args.image:
                podman_case(root / "run", args.image, False)
                podman_case(root / "exec", args.image, True)
