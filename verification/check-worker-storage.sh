#!/bin/bash
# Probe a registered worker and a child PID namespace with the same mounts.
set -euo pipefail
bin=${PODLY_BIN:-"$PWD/target/debug/podly"}
work=$(mktemp -d)
node=probe-$(basename "$work" | tr '[:upper:].' '[:lower:]-')
export PODLY_MAILBOX="$work/mailbox" PODLY_CONFIG_DIR="$work/config" PODLY_STATE_DIR="$work/state"
cp verification/containment.py "$work/"
cd "$work"
mkdir -p mailbox scratch/cache
echo dataset-v3 > scratch/cache/probe

finish() {
    touch scratch/finish
    timeout 40 "$bin" worker stop --name "$node" --mailbox "$PODLY_MAILBOX" || {
        echo "Check worker $node and $work" >&2
        return 1
    }
    cd /
    rm -rf "$work"
}
timeout 40 "$bin" worker start --offline --name "$node" --mailbox "$PODLY_MAILBOX" \
    --scratch "$work/scratch" --scratch-gb 10 --cpus 2 --ram-gb 2 --gpus none || {
    echo "Registration uncertain. Check worker $node and $work" >&2
    exit 1
}
trap finish EXIT

expect_free() {
    for ((i=0; i<50; i++)); do
        if timeout 5 "$bin" cluster nodes --json | python3 -c '
import json, sys
node, = json.load(sys.stdin)
sys.exit(node["effective_state"] != "online" or node["scratch_free_gb"] != int(sys.argv[1]))
' "$1"; then
            echo "$1 GB schedulable"
            return
        fi
        sleep 0.1
    done
    timeout 5 "$bin" cluster nodes --json >&2
    exit 1
}

cat >job.sh <<'TASK'
set -eu
python3 input/containment.py --pid-namespace
echo private >"$TMPDIR/note"
test "$TMPDIR" = /tmp
grep -Fx private tmp/note
parent_ns=$(readlink /proc/self/ns/pid)
df -BG /podly-scratch
unshare --user --map-current-user --pid --fork bash -eu -c '
    test "$(readlink /proc/self/ns/pid)" != "$1"
    grep -Fx dataset-v3 /podly-scratch/cache/probe
    df -BG /podly-scratch
' probe "$parent_ns"
touch /podly-scratch/ready
for ((i=0; i<300; i++)); do
    if [[ -e /podly-scratch/finish ]]; then exit 0; fi
    sleep 0.05
done
exit 1
TASK

expect_free 10
id=$(timeout 10 "$bin" cluster submit --node "$node" --quiet --input containment.py \
    --ram-gb 1 --disk-gb 3 --time-limit 45 job.sh)
for ((i=0; i<300; i++)); do
    if [[ -e scratch/ready ]]; then break; fi
    sleep 0.1
done
if [[ ! -e scratch/ready ]]; then timeout 5 "$bin" cluster logs "$id"; exit 1; fi
expect_free 7
touch scratch/finish
timeout 15 "$bin" cluster wait "$id" --timeout 10 --json
expect_free 10

# A worker may see an outer /proc. Verify that cancellation still reaches
# the right detached process in the worker's own PID namespace.
cat >sleeper.sh <<'TASK'
setsid bash -ec '
    exec 9>/podly-scratch/lease
    flock 9
    touch /podly-scratch/sleeping
    exec sleep 20
' </dev/null >/dev/null 2>&1 &
TASK
id=$(timeout 10 "$bin" cluster submit --node "$node" --quiet --ram-gb 1 --disk-gb 0 sleeper.sh)
for ((i=0; i<100; i++)); do
    if [[ -e scratch/sleeping ]]; then break; fi
    sleep 0.1
done
test -f scratch/sleeping
if flock -n scratch/lease true; then echo "Detached process lost its lock early" >&2; exit 1; fi
timeout 5 "$bin" cluster cancel "$id"
code=0
timeout 10 "$bin" cluster wait "$id" --timeout 8 --json >result || code=$?
cat result
test "$code" = 2
python3 -c 'import json,sys; assert json.load(sys.stdin)["status"] == "canceled"' <result
flock -n scratch/lease true
expect_free 10
