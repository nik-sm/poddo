"""Exercise slot reuse inside the Podly development sandbox, with a private store."""

import fcntl
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile
import time


IMAGE = "docker.io/library/debian:trixie-slim"
BINARY = Path(os.getenv("PODLY_BIN", "target/debug/podly")).resolve()


def wait(condition, reason, seconds=12):
    deadline = time.monotonic() + seconds
    while not condition():
        if time.monotonic() >= deadline:
            raise TimeoutError(reason)
        time.sleep(0.05)


def setup(root):
    # Reuse the sandbox's rootless namespace and local image layers only.
    podman = shutil.which("podman")
    info = subprocess.check_output(
        [podman, "--remote=false", "info", "--format", "{{json .Store}}"],
        timeout=15, text=True,
    )
    store = json.loads(info)
    runtime = os.getenv("XDG_RUNTIME_DIR", str(Path(store["runRoot"]).parent))
    wrapper = root / "podman"
    args = [podman, "--remote=false", "--root", str(root / "store"),
            "--runroot", str(root / "run"), "--tmpdir", str(root / "tmp"),
            "--storage-driver", "overlay", "--storage-opt", "overlay.imagestore=" + store["graphRoot"]]
    wrapper.write_text("#!/bin/sh\nexec " + shlex.join(args) + ' "$@"\n')
    wrapper.chmod(0o700)
    env = dict(os.environ, PATH=str(root) + ":" + os.environ["PATH"], XDG_RUNTIME_DIR=runtime,
               PODLY_MAILBOX=str(root / "mb"), PODLY_CONFIG_DIR=str(root / "config"),
               PODLY_STATE_DIR=str(root / "state"))
    result = subprocess.check_output(
        [wrapper, "info", "--format", "{{json .Store}}"], timeout=15, env=env, text=True,
    )
    actual = json.loads(result)
    for key, path in [("graphRoot", "store"), ("runRoot", "run"), ("volumePath", "store/volumes")]:
        if actual[key] != str(root / path):
            raise RuntimeError(f"unexpected {key}: {actual[key]}")
    return env


def check(root):
    env = setup(root)
    (root / "lease").touch()
    env["PROBE"] = str(root / "lease")
    env.update(PODLY_BIN=str(BINARY), PODLY_NESTED_FIXTURE=str(root))
    work = root / "scratch/work"
    (root / "mb").mkdir()

    def cluster(*args):
        return json.loads(subprocess.check_output(
            [BINARY, "cluster", *args, "--json"], cwd=root, env=env, text=True, timeout=10,
        ))

    def submit(script, nested=True):
        flags = ["--nested-podman"] if nested else []
        return cluster("submit", "--ram-gb", "1", "--disk-gb", "0", "--time-limit", "60",
                       *flags, "--cmd", script)["task_id"]

    def result(task, expected):
        wait(lambda: cluster("status", task)["result"], f"result for {task}", 45)
        record = cluster("status", task)["result"]
        if record["status"] != expected:
            raise RuntimeError(record)
        wait(lambda: not (work / task).exists(), f"cleanup for {task}")

    def interrupt(script, holds_lock=False):
        first = submit(script)
        wait(lambda: (work / first / "ready").exists() or cluster("status", first)["result"],
             f"start of {first}")
        if not (work / first / "ready").exists():
            raise RuntimeError(cluster("status", first))
        # Observe the real external container, including Buildah's working container.
        objects = subprocess.check_output(["podman", "ps", "-aq", "--external", "--no-trunc"],
                                          cwd=root, env=env, text=True, timeout=10)
        if not objects.strip():
            raise RuntimeError("missing nested work")
        if holds_lock:
            with (root / "lease").open() as lease:
                try:
                    fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    pass
                else:
                    raise RuntimeError("payload did not acquire lock")
        second = submit(f"""
            flock -n "$PROBE" true
            containers=$(podman ps -aq --external --no-trunc)
            volumes=$(podman volume ls -q)
            test -z "$containers$volumes"
            podman run --network=none --pull=never --name training -v data:/data {IMAGE} echo clean >output/result
        """)
        ordinary = submit("echo ready", nested=False)
        result(ordinary, "succeeded")
        if cluster("status", second)["claim"]:
            raise RuntimeError("second nested job claimed before cancellation")
        cluster("cancel", first)
        result(first, "canceled")
        result(second, "succeeded")
        if (Path(cluster("status", second)["output_directory"]) / "result").read_text() != "clean\n":
            raise RuntimeError("lost output")
        for args in [("ps", "-aq", "--external"), ("volume", "ls", "-q")]:
            if subprocess.check_output(["podman", *args], cwd=root, env=env, timeout=10).strip():
                raise RuntimeError("leftover objects after normal exit")
        return cluster("status", first)["output_directory"]

    # Only this isolated test process injects a real engine without host registration.
    artifacts = subprocess.check_output(
        ["cargo", "test", "--locked", "--test", "nested_worker", "--no-run", "--message-format=json"],
        text=True,
    )
    harness, = [a["executable"] for a in map(json.loads, artifacts.splitlines())
                if a.get("executable") and a["target"]["name"] == "nested_worker"]
    with (root / "worker.log").open("w") as log:
        worker = subprocess.Popen(
            [harness, "--exact", "private_engine", "--ignored", "--nocapture"],
            env=env, cwd=root, stderr=log,
        )
    try:
        wait(lambda: (root / "mb/schedule-v1").exists() and cluster("nodes"), "worker startup")
        build = submit(f"""
            mkdir ctx
            echo 'FROM {IMAGE}
RUN echo built >/answer' >ctx/Containerfile
            podman build --pull=never --network=host --no-cache --iidfile image.id ctx
            image=$(cat image.id)
            podman run --rm --network=none --pull=never "$image" cat /answer >output/result
            podman rmi "$image"
        """)
        result(build, "succeeded")
        if (Path(cluster("status", build)["output_directory"]) / "result").read_text() != "built\n":
            raise RuntimeError("missing output from the built image")
        print("Built a Containerfile, ran the image and delivered its output.")
        interrupt(f"""
            mkdir ctx
            echo 'FROM {IMAGE}
RUN touch /probe/ready && sleep 50' >ctx/Containerfile
            exec podman build --pull=never --network=host --no-cache -v "$PWD:/probe" ctx
        """)
        print("Interrupted build cleaned up. Next job reused the store.")
        late = interrupt(f"""
            podman create --network=none --pull=never --name initial {IMAGE} true
            trap 'podman create --network=none --pull=never --name training {IMAGE} true >output/late; exit' TERM
            touch ready
            sleep 50
        """)
        if len((Path(late) / "late").read_text().strip()) != 64:
            raise RuntimeError("missing container started during cancellation")
        print("Container started by a TERM handler removed before slot reuse.")
        interrupt(f"""
            exec podman run --pull=never --network=none --name training -v data:/data -v "$PWD:/probe" \\
                -v "$PROBE:/lock" {IMAGE} flock -F /lock sh -c 'touch /probe/ready; exec sleep 50'
        """, holds_lock=True)
        print("Canceled payload released its lock. Next job reused the container and volume names.")
    finally:
        worker.terminate()
        try:
            worker.wait(timeout=30)
        except subprocess.TimeoutExpired:
            worker.kill()
            worker.wait()
            raise
    if worker.returncode:
        raise RuntimeError("worker shutdown failed")


if __name__ == "__main__":
    if not os.getenv("PODLY_SANDBOX") or not Path("/run/.containerenv").is_file():
        raise SystemExit("Run inside the Podly development sandbox.")
    directory = Path(tempfile.mkdtemp(prefix="podly-nested-", dir=os.getenv("PODLY_PROBE_ROOT", Path.cwd())))
    try:
        check(directory)
    except Exception:
        print(f"Inspect the private store and worker log in {directory}")
        raise
    shutil.rmtree(directory)
