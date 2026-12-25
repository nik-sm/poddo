#!/usr/bin/env bash
# Drain a real rootless worker. Needs PODLY_BIN and cached worker images.
set -euo pipefail
bin=${PODLY_BIN:?Set PODLY_BIN to the absolute path of the podly binary to test}
work=$(mktemp -d)
node="drain-${work##*.}"
export PODLY_MAILBOX="$work/mailbox" PODLY_CONFIG_DIR="$work/config" PODLY_STATE_DIR="$work/state"
cleanup() {
    timeout 110 "$bin" worker stop --name "$node" || {
        echo "Worker remains. Inspect $work" >&2
        exit 1
    }
    rm -rf "$work"
}
trap cleanup EXIT
mkdir -p "$PODLY_MAILBOX" "$PODLY_CONFIG_DIR" "$work/scratch"
cd "$work"
start() {
    timeout 90 "$bin" worker start --offline --skip-doctor --name "$node" --cpus 1 --ram-gb 2 --gpus none --scratch "$work/scratch"
}
submit() {
    "$bin" cluster submit --quiet --force --node "$node" --ram-gb 1 --disk-gb 0 --cmd "$1"
}
stop() {
    "$bin" worker stop --name "$node" "$@" 2>&1
}

start
first=$(submit 'touch /podly-scratch/up; until test -e /podly-scratch/finish; do sleep 0.1; done')
until test -e scratch/up; do sleep 0.1; done
second=$(submit 'echo second')
# Both return at once and can be repeated.
for _ in 1 2; do
    text=$(timeout 10 "$bin" worker stop --name "$node" --drain 2>&1)
    echo "$text"
    grep -q '1 job is still running, for at most [34]h' <<<"$text"
done
until "$bin" cluster nodes | grep draining >/dev/null; do sleep 0.2; done
if start 2>refused; then exit 1; fi
grep -q 'is draining' refused

# Two people wait. Both succeed once the job has finished.
stop --drain --wait >wait1 & one=$!
stop --drain --wait >wait2 & two=$!
sleep 2
kill -0 "$one" && kill -0 "$two"
touch scratch/finish
wait "$one"
wait "$two"
grep -q 'is stopped' wait1 && grep -q 'is stopped' wait2
"$bin" cluster wait "$first" --timeout 5
stop | grep 'is stopped'
"$bin" cluster status "$second" --json | grep '"queued": true' >/dev/null

# The waiting job runs after a restart.
start
"$bin" cluster wait "$second" --timeout 30
echo "Drained without losing or canceling a job."
