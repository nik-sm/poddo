#!/bin/bash
# Lose a real rootless worker in every way a person might, and start it
# again. No job may run twice. Needs PODLY_BIN and the cached base image.
set -euo pipefail
bin=${PODLY_BIN:-"$PWD/target/debug/podly"}
work=$(mktemp -d "${PODLY_PROBE_ROOT:-$PWD}/.recovery-XXXXXXXX")
cd "$work"
node="oak-${work##*-}"
node=${node,,}
export PODLY_MAILBOX="$work/mailbox" PODLY_CONFIG_DIR="$work/config" PODLY_STATE_DIR="$work/state"
mkdir mailbox scratch .podly
start() {
    timeout 75 "$bin" worker start --offline --skip-doctor --name "$node" --mailbox "$work/mailbox" \
        --scratch "$work/scratch" --cpus 2 --ram-gb 4 --gpus none
}
finish() {
    status=$?
    if ((status)); then echo "Inspect $work and podly-worker.$node" >&2; exit 1; fi
    cd /
    rm -rf "$work"
}
trap finish EXIT
submit() {
    timeout 30 "$bin" cluster submit --node "$node" --disk-gb 0 --ram-gb 1 "$@"
}
container() {
    podman ps --all --no-trunc --filter "label=podly.node=$node" --format '{{.ID}}'
}
result() {
    "$bin" cluster status "$1" --json | python3 -c 'import json,sys; print((json.load(sys.stdin)["result"] or {}).get("status"))'
}

# Kill podly right after Podman started the container. A repeat finds it.
real=$(command -v podman)
mkdir wrapper
cat >wrapper/podman <<WRAPPER
#!/bin/bash
"$real" "\$@" || exit
if [[ "\$1" == run ]]; then touch "$work/launched"; sleep 30; fi
WRAPPER
chmod +x wrapper/podman
PATH="$work/wrapper:$PATH" start &
timeout 60 bash -c 'until test -e launched; do sleep .1; done'
pkill -KILL -f "$bin worker start .*--name $node" || true
wait || true
first=$(container)
start 2>&1 | tee repeated
grep 'already running' repeated
test "$(container)" = "$first"

done=$(submit --quiet --cmd 'echo done >output/check')
timeout 15 "$bin" cluster wait "$done" --timeout 12
"$bin" cluster wait "$done" --json >before

busy() {
    rm -f scratch/ready
    submit --quiet --cmd 'echo "$PODLY_TASK_ID" >>/podly-scratch/count
setsid bash -c "exec 9>/podly-scratch/lease; flock 9; touch /podly-scratch/ready; exec sleep 90" &
wait'
}
running() {
    timeout 20 bash -c 'until test -e scratch/ready; do sleep .1; done'
    if flock -n scratch/lease true; then echo "The job does not run" >&2; exit 1; fi
}
# After each loss a start is enough. The job's processes are gone and the
# job is marked as crashed, never repeated.
lose() {
    id=$(busy)
    running
    "$@" >/dev/null
    start
    flock -n scratch/lease true
    test "$(result "$id")" = crashed
    echo "Replaced after: $1 $2"
}
lose podman kill -s KILL "podly-worker.$node"
lose podman rm -f -t 0 "podly-worker.$node"
# Restarting the container by hand must not revive the old worker.
id=$(busy)
running
podman kill -s KILL "podly-worker.$node" >/dev/null
podman start "podly-worker.$node" >/dev/null
timeout 30 bash -c "until podman ps --all --filter name=podly-worker.$node --format '{{.State}}' | grep exited; do sleep .3; done"
podman logs "podly-worker.$node" 2>&1 | grep 'belongs to another worker'
start
test "$(result "$id")" = crashed

# Losing the local state folder, or a clean stop outside podly, is harmless.
id=$(busy)
running
rm -rf state
start 2>&1 | grep 'already running'
podman stop -t 90 "podly-worker.$node" >/dev/null
start
test "$(result "$id")" = canceled
"$bin" cluster wait "$done" --json | cmp before -
test "$(sort scratch/count | uniq -d | wc -l)" = 0
submit --cmd 'echo replaced' --wait --timeout 20

# Podman forgets a worker that still runs. The scratch lock names it.
timeout 110 "$bin" worker stop --name "$node"
exec 8>scratch/.worker.lock
flock 8
if start 2>refused; then exit 1; fi
cat refused
grep 'a worker process still uses' refused
exec 8>&-
start
for _ in 1 2; do timeout 110 "$bin" worker stop --name "$node"; done
test -z "$(container)"
echo "Every loss was repaired by starting the worker again."
