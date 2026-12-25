"""Offline rootless Linux Podman, a cached Podly base image and a fresh debug binary."""
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import tempfile
import time


BINARY = Path(os.getenv("PODLY_BIN", "target/debug/podly")).resolve()

# Only the nested inventory is simulated. Each command must complete within
# ten seconds. The total cleanup outlasts the old 25-second outer deadline.
INVENTORY = """#!/bin/sh
set -eu
test "$1" = --remote=false
if test "$2" = unshare; then
    shift 2
    exec unshare --user --map-root-user "$@"
fi
cd /podly-scratch
if test -f slow; then
    echo "$2" >>steps
    sleep 9
fi
case "$2" in
    info) echo '{"graphRoot":"/podly-scratch/graph","runRoot":"/podly-scratch/run","volumePath":"/podly-scratch/volumes"}';;
    ps|volume) echo '[]';;
    *) exit 1;;
esac
"""


def wait(predicate, reason):
    deadline = time.monotonic() + 16
    while not predicate():
        if time.monotonic() >= deadline:
            raise TimeoutError(reason)
        time.sleep(0.1)


def check(root):
    node = "probe-" + secrets.token_hex(6)
    mb, config, scratch = (root / name for name in ("mb", "config", "scratch"))
    wrong = root / "other-mailbox"
    for directory in [mb, config, scratch, wrong, *(scratch / d for d in ("graph", "run", "volumes"))]:
        directory.mkdir()
    env = dict(os.environ, PODLY_MAILBOX=str(mb), PODLY_CONFIG_DIR=str(config), PODLY_STATE_DIR=str(root / "state"))
    register = ["worker", "start", "--offline", "--skip-doctor", "--save", "--name", node,
                "--cpus", "2", "--ram-gb", "4", "--gpus", "none", "--scratch", scratch]
    stop_args = ["worker", "stop", "--name", node]

    def podly(*args, code=0, timeout=15):
        out = subprocess.run([BINARY, *args], env=env, cwd=root, text=True, capture_output=True, timeout=timeout)
        if out.returncode != code:
            raise RuntimeError(out)
        return out

    def cluster(*args, code=0):
        return json.loads(podly("cluster", *args, "--json", code=code).stdout)

    def start(command, *flags):
        task = cluster("submit", "--node", node, "--ram-gb", "1", "--disk-gb", "0",
                       "--cmd", command, *flags)["task_id"]
        wait(lambda: (cluster("status", task)["status"] or {}).get("phase") == "running", task)
        return task

    def canceled(task):
        result = cluster("wait", task, "--timeout", "10", code=2)
        assert result["task_id"] == task and result["status"] == "canceled", result

    early = root / "early"
    early.write_text("#!/bin/sh\necho early-probe-41 >&2\nexit 41\n")
    early.chmod(0o755)
    shim = root / "inventory"
    shim.write_text(INVENTORY)
    shim.chmod(0o755)
    # The mounted worker binary can run even when a power loss damaged Bash.
    broken = root / "broken-bash"
    broken.write_bytes(b"\0" * 32)
    broken.chmod(0o755)
    (config / "podman-options.txt").write_text(f"--volume={broken}:/usr/local/bin/bash:ro\n")
    failure = podly(*register, code=1, timeout=65)
    assert "cannot run bash" in failure.stderr, failure
    assert cluster("nodes") == [] and not (config / "worker_config.toml").exists()
    podly(*stop_args)
    def worker():
        text = subprocess.run(["podman", "container", "inspect", f"podly-worker.{node}"], text=True, capture_output=True)
        return json.loads(text.stdout)[0] if text.returncode == 0 else None

    try:
        options = config / "podman-options.txt"
        options.write_text(f"--volume={early}:/usr/local/bin/podly-entrypoint:ro\n")
        failure = podly(*register, code=1, timeout=65)
        assert "early-probe-41" in failure.stderr, failure
        assert not (config / "worker_config.toml").exists()
        podly(*stop_args)
        print("Early exit retained its diagnostic and saved no settings.", flush=True)

        options.write_text(f"--volume={shim}:/usr/local/bin/podman:ro\n")
        podly(*register, timeout=65)
        view, = cluster("nodes")
        execution = view["instance_id"]
        assert execution.startswith(worker()["Config"]["Labels"]["podly.instance"]) and view["nested_podman"], view
        refusal = podly(*stop_args, "--mailbox", wrong, code=1)
        assert "different mailbox" in refusal.stderr, refusal
        assert worker()["State"]["Running"] and not any(wrong.iterdir())
        task = start("echo active; exec sleep 50")
        wait(lambda: podly("cluster", "logs", task).stdout == "active\n", "stdout")
        assert cluster("cancel", task)["outcome"] == "signaled_running"
        canceled(task)
        assert podly("cluster", "logs", "-f", task).stdout == "active\n"
        print("Wrong mailbox refused. Running job canceled and logs drained.", flush=True)

        task = start("touch /podly-scratch/slow; exec sleep 60", "--nested-podman")
        wait((scratch / "slow").exists, "nested job")
        with subprocess.Popen([BINARY, *stop_args], env=env, cwd=root) as stop:
            try:
                heartbeat = mb / "live" / execution / "node.json"
                wait(lambda: json.loads(heartbeat.read_text())["state"] == "stopping", "stopping")
                assert cluster("status", task)["result"] is None
                preview = cluster("submit", "--dry-run", "--force", "--node", node, "--cmd", "true")
                assert preview["available_nodes"] == [], preview
                assert stop.wait(timeout=100) == 0
            finally:
                if stop.poll() is None:
                    stop.kill()
        assert (scratch / "steps").read_text().splitlines() == ["info", "ps", "volume"]
        canceled(task)
        assert json.loads(heartbeat.read_text())["state"] == "offline"
        assert worker() is None
        print("Stop waited for 27 seconds of simulated inventory inside the real container.")

        # Force the container down before the worker can clean up. A missing
        # container cannot have processes left, so its jobs have crashed.
        (scratch / "slow").unlink()
        (scratch / "steps").unlink()
        podly(*register, timeout=65)
        cid = worker()["Id"]
        execution = cluster("nodes")[0]["instance_id"]
        task = start("touch /podly-scratch/slow; exec sleep 60", "--nested-podman")
        wait((scratch / "slow").exists, "forced-removal target")
        subprocess.run(["podman", "rm", "-f", "-t", "3", cid], timeout=30, check=True)
        assert cluster("status", task)["result"] is None
        podly(*stop_args)
        crashed = cluster("status", task)
        assert crashed["claim"]["instance_id"] == execution
        assert crashed["result"]["status"] == "crashed"
        assert (scratch / "work" / execution / task).exists()
        print("Forced removal marked the job as crashed and kept its workspace.")
    finally:
        if worker():
            try:
                subprocess.run([BINARY, "worker", "logs", "--name", node], env=env, cwd=root, timeout=15)
            finally:
                podly(*stop_args, timeout=105)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Enable Python assertions for the registration checks")
    directory = Path(tempfile.mkdtemp(prefix="podly-registration-")).resolve()
    try:
        check(directory)
    except BaseException:
        print("Inspect", directory, flush=True)
        raise
    shutil.rmtree(directory)
