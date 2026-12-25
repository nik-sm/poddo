#!/bin/bash
# A focused Linux release check. Run from the checkout after cargo build --locked.
set -euo pipefail
bin=${PODLY_BIN:-"$PWD/target/debug/podly"}
work=$(mktemp -d)
worker=
finish() {
    if [[ -n $worker ]]; then
        kill -KILL "$worker" 2>/dev/null || true
        wait "$worker" 2>/dev/null || true
    fi
    rm -rf "$work"
}
trap finish EXIT
export PODLY_MAILBOX="$work/mailbox" PODLY_CONFIG_DIR="$work/config" PODLY_STATE_DIR="$work/state"
mkdir "$PODLY_MAILBOX"
cd "$work"
"$bin" worker run --unsandboxed-test --name oak --mailbox "$PODLY_MAILBOX" --scratch "$work/scratch" \
    --cpus 1 --ram-gb 1 --gpus none >worker.log 2>&1 &
worker=$!

# The detached process outlives the script, even if the workspace is removed.
# Both waits are bounded. The trigger is outside the task's scratch directory.
cat >job.sh <<'TASK'
#!/bin/bash
set -eu
setsid bash -c '
    touch "$PROBE/ready"
    for ((i=0; i<200; i++)); do
        if [[ -e $PROBE/trigger ]]; then
            echo late > "$PROBE/late"
            exit 0
        fi
        sleep 0.05
    done
' </dev/null >/dev/null 2>&1 &
for ((i=0; i<100; i++)); do
    if [[ -e $PROBE/ready ]]; then exit 0; fi
    sleep 0.05
done
exit 1
TASK
until timeout 10 "$bin" cluster nodes --json | grep -q '"online"'; do sleep 0.1; done
id=$(timeout 10 "$bin" cluster submit --force --quiet --cpus 1 --ram-gb 1 --disk-gb 0 \
    --env "PROBE=$work" ./job.sh)
for ((i=0; i<100; i++)); do
    if [[ -e ready ]]; then break; fi
    sleep 0.05
done
if [[ ! -e ready ]]; then cat worker.log >&2; echo "probe did not start" >&2; exit 2; fi

# A healthy worker waits for the descendant. Let it finish within grace.
code=0
timeout 5 "$bin" cluster wait "$id" --timeout 2 --json >result || code=$?
if [[ $code == 124 ]] && grep -q wait_timeout result; then
    touch trigger
    timeout 8 "$bin" cluster wait "$id" --timeout 6 --json
    test -f late
    echo "descendant completed before task success"
    exit 0
elif [[ $code != 0 ]]; then
    cat result worker.log >&2
    exit 2
fi

# On premature success, try a clean shutdown before releasing the child.
kill -TERM "$worker"
timeout 5 tail --pid="$worker" -f /dev/null
wait "$worker"
worker=
touch trigger
for ((i=0; i<40; i++)); do
    if [[ -e late ]]; then
        echo "FAIL: task $id succeeded and worker exited before a detached process wrote its file" >&2
        exit 1
    fi
    sleep 0.05
done
echo "FAIL: task $id reported success before the detached process could finish" >&2
exit 1
