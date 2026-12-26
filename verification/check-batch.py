"""Exercise five clients, eight direct test workers and 500 short tasks on a private local mailbox."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time


BIN = Path(os.environ.get("PODLY_BIN", "target/debug/podly")).resolve()


def check(root):
    mailbox = root / "mailbox"
    attempts = root / "attempts"
    mailbox.mkdir()
    attempts.mkdir()
    env = dict(os.environ, PODLY_MAILBOX=str(mailbox), PODLY_STATE_DIR=str(root / "state"),
               PODLY_CONFIG_DIR=str(root / "config"))

    def cluster(*args, code=0):
        proc = subprocess.run([BIN, "cluster", *args], env=env, cwd=root, capture_output=True,
                              text=True, timeout=100)
        if proc.returncode != code:
            raise RuntimeError(proc)
        return proc.stdout

    def submit(i):
        # Each script appends outside the bundle. A second launch could
        # otherwise disappear behind an immutable result from the first.
        name = f"item-{i:03}"
        script = 'echo "$PODLY_TASK_ID" >> "$ATTEMPTS/$PODLY_TASK_ID"; echo "$ITEM" > output/metric'
        task = cluster("submit", "--quiet", "--force", "--name", name, "--ram-gb", "1", "--disk-gb", "0",
                       "--env", f"ATTEMPTS={attempts}", "--env", f"ITEM={name}", "--cmd", script).strip()
        return task, name

    # Only a worker creates a mailbox. Let one start and leave before the jobs come.
    first = subprocess.Popen([BIN, "worker", "run", "--unsandboxed-test", "--name", "first", "--scratch", root / "first"],
                             cwd=root, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    while not (mailbox / "schedule-v1").exists() or '"online"' not in cluster("nodes", "--json"):
        if first.poll() is not None:
            raise RuntimeError("initial worker exited before registration")
        time.sleep(0.1)
    first.terminate()
    first.wait(timeout=30)

    with ThreadPoolExecutor(5) as clients:
        jobs = dict(clients.map(submit, range(500)))
    assert len(jobs) == 500
    queued = json.loads(cluster("status", "--all", "--json"))
    assert {row["task_id"] for row in queued if row["state"] == "queued"} == jobs.keys()
    # Cancel before starting the pollers, keeping the inert scripts in place.
    canceled = set(sorted(jobs)[::10])
    cluster("cancel", *sorted(canceled))
    workers = []
    try:
        for i in range(8):
            with (root / f"worker-{i}.log").open("w") as log:
                workers.append(subprocess.Popen(
                    [BIN, "worker", "run", "--unsandboxed-test", "--name", f"w{i}", "--scratch", root / f"sc{i}",
                     "--cpus", "2", "--ram-gb", "2", "--gpus", "none"],
                    cwd=root, env=env, stdout=log, stderr=log))
        start = time.monotonic()
        results = json.loads(cluster("wait", *jobs, "--timeout", "90", "--json", code=2))
        print(f"Wait returned in {time.monotonic() - start:.1f}s", flush=True)
    finally:
        for proc in workers:
            proc.terminate()
        for proc in workers:
            try:
                proc.wait(timeout=30)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
    assert all(p.returncode == 0 for p in workers)
    rows = json.loads(cluster("status", "--all", "--json"))
    assert len(rows) == len(results) == 500
    assert {r["task_id"] for r in rows} == {r["task_id"] for r in results} == jobs.keys()
    selected = {}
    for path in (mailbox / "delivery").glob("*/*/result.json"):
        selected[json.loads(path.read_text())["task_id"]] = path
    assert len(selected) == 450
    for r in results:
        task = r["task_id"]
        if task in canceled:
            assert r["status"] == "canceled" and not (attempts / task).exists()
        else:
            assert r["status"] == "succeeded" and r["name"] == jobs[task], r
            assert (attempts / task).read_text().splitlines() == [task]
            assert json.loads(selected[task].read_text()) == r
            assert (selected[task].parents[1] / "output/metric").read_text().strip() == jobs[task]
    print("Verified all 500 records, 450 distinct metrics, 450 single starts and 50 unlaunched cancellations.")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Enable Python assertions")
    directory = Path(tempfile.mkdtemp(prefix="podly-batch-")).resolve()
    print(directory, flush=True)
    check(directory)
    shutil.rmtree(directory)
