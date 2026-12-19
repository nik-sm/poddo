#!/usr/bin/env bash
# From the repository root, run cargo build --locked && bash examples/cli-tour.sh
# worker run executes the small example commands directly as your current user.
set -euo pipefail
bin=${PODDO_BIN:-"$PWD/target/debug/poddo"}
[[ $bin = /* && -x $bin ]] || { echo "Build poddo or set PODDO_BIN to its absolute path." >&2; exit 1; }

root=$(mktemp -d /tmp/poddo-tour.XXXXXXXX)
worker=
watcher=
cleanup() {
    for pid in "$watcher" "$worker"; do
        if [[ -n $pid ]]; then
            kill -TERM "$pid" 2>/dev/null || true
            wait "$pid" || true
        fi
    done
    cd /
    rm -r -- "$root"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
export PODDO_CONFIG_DIR="$root/config" PODDO_STATE_DIR="$root/state" PODDO_MAILBOX="$root/mailbox"
mkdir "$root/project" "$PODDO_MAILBOX"
cd "$root/project"

section() {
    printf '\n\n# ============================================================\n# %s\n# ============================================================\n' "$1" >&2
}

show() {
    printf '\n$ poddo' >&2
    printf ' %q' "$@" >&2
    printf '\n' >&2
    "$bin" "$@"
}
both() {
    show "$@"
    show "$@" --json
}
expect_code() {
    local expected=$1 rc=0
    shift
    show "$@" || rc=$?
    printf 'Exit %s (expected %s)\n' "$rc" "$expected"
    [[ $rc == "$expected" ]]
}

section 'Discover commands and options'
show --help
both commands
show images export --help
show images import --help
show worker --help
show worker run --help
show cluster --help
show cluster submit --help

section 'Project configuration and host diagnostics'
show init
both describe
# These read-only checks may fail on hosts without a working Podman installation.
show ls || true
show ls --json || true
show worker doctor --project "$PWD" --scratch scratch || true
show worker doctor --project "$PWD" --scratch scratch --json || true
both cluster nodes

section 'Start a local worker and preview task placement'
printf '\nStarting a local test worker in %s\n' "$root"
"$bin" worker run --name local --cpus 2 --ram-gb 8 --tag demo --scratch scratch &
worker=$!
for ((i=0; i<100; i++)); do
    [[ -f "$PODDO_MAILBOX/nodes/local.json" ]] && break
    kill -0 "$worker"
    sleep 0.1
done
[[ -f "$PODDO_MAILBOX/nodes/local.json" ]] || { echo "Worker startup timed out" >&2; exit 1; }
both cluster nodes
both cluster submit --dry-run --name preview --tag demo --cmd 'echo ready'
expect_code 1 cluster submit --dry-run --cpus 3 --cmd true

section 'Queue a task, time out while waiting, and cancel'
# Pin this task to an absent node so it stays queued until canceled.
queued=$(show cluster submit --force --node absent --name queued --quiet --cmd true)
printf '%s\n' "$queued"
both cluster status "$queued"
expect_code 124 cluster wait "$queued" --timeout 0 --json
show cluster cancel "$queued" --json
expect_code 2 cluster wait "$queued" --timeout 5

section 'Submit tasks with inputs and outputs'
echo 'Hello from the input file' > message.txt
id=$(show cluster submit --name greeting --input message.txt --require-output reply.txt --quiet \
    --cmd 'echo starting; sleep 2; tee output/reply.txt < input/message.txt; echo done')
printf '%s\n' "$id"
for ((i=0; i<100; i++)); do
    [[ -s "$PODDO_MAILBOX/tasks/$id/stdout.log" ]] && break
    sleep 0.1
done
show cluster status "$id"
show cluster submit --name second --cmd 'echo another' --json
show cluster submit --name third --cmd 'echo hello' --wait --timeout 20

section 'Monitor the cluster, follow logs, and retrieve results'
# Capture the dashboard once without clearing the terminal or requiring Ctrl-C.
printf '\n$ poddo cluster watch --interval 5 (one refresh)\n' >&2
"$bin" cluster watch --interval 5 > dashboard.txt &
watcher=$!
for ((i=0; i<50; i++)); do
    [[ -s dashboard.txt ]] && break
    sleep 0.1
done
kill -TERM "$watcher"
wait "$watcher"
watcher=
cat dashboard.txt
show cluster wait "$id" --timeout 20
show cluster logs "$id" --tail 2 --follow
show cluster logs "$id"
both cluster status "$id"
show cluster wait "$id" --json
cat "$PODDO_MAILBOX/tasks/$id/output/reply.txt"

section 'Inspect a failed task and wait for multiple tasks'
failed=$(show cluster submit --quiet --name failure --cmd 'echo "example failure" >&2; exit 7')
printf '%s\n' "$failed"
expect_code 1 cluster wait "$failed" --timeout 20
show cluster logs "$failed" --stderr
expect_code 1 cluster wait "$id" "$failed" --json
both cluster status --all

section 'Stop the local worker and check its final state'
kill -TERM "$worker"
wait "$worker"
worker=
show cluster nodes
