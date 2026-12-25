"""Measure the real Rust library on a disposable path, optionally over SSH."""

import argparse
import math
import select
import shlex
import shutil
import subprocess
import tempfile
import time
from pathlib import Path


class Client:
    def __init__(self, parent, binary, peer=None):
        self.parent, self.binary, self.peer = parent, binary, peer

    def command(self, *args):
        args = list(map(str, args))
        if self.peer:
            return ["ssh", "-T", "-oBatchMode=yes", "--", self.peer, shlex.join(args)]
        return args

    def describe(self):
        for args in [("uname", "-nrm"), ("id",), ("ls", "-ldn", self.parent),
                     ("findmnt", "-T", self.parent, "-n", "-o", "SOURCE,FSTYPE,OPTIONS")]:
            subprocess.run(self.command(*args), check=True, timeout=30)

    def run(self, case, *args):
        cmd = self.command(self.binary, self.parent / case, *args)
        return subprocess.check_output(cmd, text=True, timeout=180).strip()

    def start(self, case, *args):
        cmd = self.command(self.binary, self.parent / case, *args)
        child = subprocess.Popen(cmd, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        if not select.select([child.stdout], [], [], 90)[0] or child.stdout.readline() != "ready\n":
            child.kill()
            child.wait()
            raise RuntimeError(f"barrier failed for {cmd}")
        return child


def release(child):
    child.stdin.write("go\n")
    child.stdin.flush()


def finish(child, expected=0):
    output, _ = child.communicate(timeout=300)
    if child.returncode != expected:
        raise RuntimeError(f"probe exited {child.returncode}, expected {expected}")
    return output


def transfer(a, b):
    name = "transfer"
    identity = a.run(name, "init")
    a.run(name, "seed", identity)
    first = b.start(name, "first", identity)
    second = a.start(name, "second", identity)
    release(first)
    finish(first, 42)
    a.run(name, "reverse", identity)
    release(second)
    finish(second)
    for client in (a, b):
        client.run(name, "recover", identity)
    print("Transfer, lost application reply, reversal, conflict and recovery passed", flush=True)


def distribution(values):
    ordered = sorted(values)
    return "/".join(str(ordered[math.ceil(len(ordered)*q/100)-1]) for q in (50, 95, 99, 100))


def measure(a, b, name, workers, total, delay):
    identity = a.run(name, "init")
    count = total // workers
    clients = [a, b]
    writers = [clients[i % 2].start(name, "write", identity, i, count, delay)
               for i in range(workers)]
    begin = time.monotonic()
    for writer in writers:
        release(writer)
    rows = [list(map(int, line.split())) for writer in writers for line in finish(writer).splitlines()]
    elapsed = time.monotonic() - begin
    if len(rows) != total:
        raise RuntimeError("missing measurements")
    latency, read, conflicts, unknown = zip(*rows)
    opens = [c.run(name, "check", identity, workers, count) for c in clients]
    # Directory listings are diagnostic only. Both full replays above use direct lookup.
    directory = a.parent / name / "db"
    stats = [p.stat() for p in directory.iterdir()]
    print(f"{name} writers={workers} pause_ms={delay} rows={total} elapsed_s={elapsed:.3f} "
          f"conflicts={sum(conflicts)} unknown={sum(unknown)} "
          f"txn_us={distribution(latency)} incremental_us={distribution(read)} "
          f"open_and_replay_us={opens} files={len(stats)} "
          f"bytes={sum(s.st_size for s in stats)} allocated={sum(s.st_blocks*512 for s in stats)} "
          f"directory_mode={directory.stat().st_mode & 0o777:o} file_mode={(directory/'1').stat().st_mode & 0o777:o}",
          flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("parent", type=Path)
    parser.add_argument("--binary", type=Path, default=Path("target/release/examples/share_probe"))
    parser.add_argument("--rows", type=int, default=2000)
    parser.add_argument("--peer")
    parser.add_argument("--peer-parent", type=Path)
    parser.add_argument("--peer-binary", type=Path)
    parser.add_argument("--keep", action="store_true")
    opts = parser.parse_args()
    if not 0 < opts.rows <= 1_000_000 or opts.rows % 8:
        parser.error("rows must be a positive multiple of eight up to 1000000")
    if any((opts.peer, opts.peer_parent, opts.peer_binary)) and not all((
            opts.peer, opts.peer_parent and opts.peer_parent.is_absolute(),
            opts.peer_binary and opts.peer_binary.is_absolute())):
        parser.error("supply --peer and absolute --peer-parent and --peer-binary together")
    root = Path(tempfile.mkdtemp(prefix="podly-probe-", dir=opts.parent.resolve()))
    print(f"disposable fixture {root}", flush=True)
    a = Client(root, opts.binary.resolve())
    b = Client(opts.peer_parent / root.name, opts.peer_binary, opts.peer) if opts.peer else a
    a.describe()
    if opts.peer:
        b.describe()
    else:
        print("Local processes only", flush=True)
    transfer(a, b)
    print("Times in microseconds, p50/p95/p99/max. Each replay pair gives open then open plus replay.")
    for name, workers, delay in [("single", 1, 0), ("paced", 2, 5), ("burst", 8, 0)]:
        measure(a, b, name, workers, opts.rows, delay)
    if not opts.keep and not opts.peer:
        shutil.rmtree(root)


if __name__ == "__main__":
    main()
