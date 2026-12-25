#!/usr/bin/env bash
# Try the dashboard on one Linux machine, without Podman or a cluster:
#   cargo build --locked && bash examples/demo.sh
# Three small workers run harmless example jobs directly as your user.
# Everything lives in a temporary folder and is removed when you press q.
set -euo pipefail
podly=${PODLY_BIN:-"$PWD/target/debug/podly"}
[[ $podly = /* && -x $podly ]] || { echo "Build podly or set PODLY_BIN to its absolute path." >&2; exit 1; }

root=$(mktemp -d /tmp/podly-demo.XXXXXXXX)
cleanup() {
    trap '' INT TERM HUP # Finish even if the window closes.
    echo "Stopping the demo..." || true
    # shellcheck disable=SC2046
    kill $(jobs -p) 2>/dev/null || true
    wait
    cd / && rm -rf -- "$root"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
export PODLY_CONFIG_DIR="$root/config" PODLY_STATE_DIR="$root/state" PODLY_MAILBOX="$root/mailbox"
mkdir "$PODLY_MAILBOX"
cd "$root"

worker() {
    "$podly" worker run --unsandboxed-test --scratch "$root/$1" --name "$@" >>workers.log 2>&1 &
}
submit() { "$podly" cluster submit --quiet --force --disk-gb 0 "$@" >/dev/null; }

gpus=none
nvidia-smi -L >/dev/null 2>&1 && gpus=auto
worker oak --cpus 6 --ram-gb 8 --gpus "$gpus"
worker elm --cpus 2 --ram-gb 4 --gpus none
worker ash --cpus 2 --ram-gb 4 --gpus none
until (($("$podly" cluster nodes --json 2>/dev/null | grep -c '"effective_state": "online"') == 3)); do sleep 0.1; done

# Load and memory that rise and fall, to give the charts something to show.
cat >train.sh <<'JOB'
for epoch in $(seq 1000); do
    data=$(head -c $((epoch % 8 * 80000000)) /dev/zero | tr '\0' x)
    for batch in 1 2 3 4 5 6; do
        for ((i = 0; i < 150000 * (1 + epoch % 4); i++)); do :; done
        sleep 0.4
    done
    echo "epoch $epoch  loss 0.$((RANDOM % 900 + 100))  $((${#data} / 1000000)) MB"
done
JOB
cat >report.sh <<'JOB'
echo "report $REPORT"
sleep $((RANDOM % 9 + 3))
mkdir -p output/plots/daily
for day in mon tue wed; do head -c $((RANDOM * 9)) /dev/zero >output/plots/daily/$day.png; done
head -c 1234567 /dev/zero >output/plots/overview.png
echo ok >output/summary.txt
JOB
echo '{"batch_size": 32}' >config.json
# Several jobs share one machine.
for seed in 7 8; do
    submit --name "train-seed-$seed" --node oak --ram-gb 1 --input config.json --env "SEED=$seed" --time-limit 1h train.sh
done
submit --name evaluate --node oak --cpus 2 --ram-gb 2 --cmd 'for i in $(seq 1000); do echo "batch $i ok"; for ((k = 0; k < 90000; k++)); do :; done; [ $((i % 10)) != 0 ] || echo "batch $i was slow" >&2; sleep 0.5; done'
submit --name download --node oak --ram-gb 1 --cmd 'for i in $(seq 1000); do printf "\r%d%%" $((i / 10)); sleep 2; done; echo'
submit --name prepare-data --node elm --cmd 'for i in $(seq 1000); do echo "chunk $i"; sleep 1; done'
submit --name bad-input --cmd 'echo "missing column: price" >&2; exit 7'
submit --name needs-64-cpus --cpus 64 --cmd true
sleep 2
submit --name whole-machine --node elm --exclusive --cmd true
# Keep something happening.
n=0
while sleep 6; do
    n=$((n + 1))
    submit --name "report-$n" --ram-gb 1 --input config.json --env "REPORT=$n" --require-output summary.txt report.sh
done &

"$podly" cluster dashboard
