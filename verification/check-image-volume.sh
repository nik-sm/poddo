#!/bin/bash
# Verify that a volume declared in an image never appears inside the mailbox.
# Leave failed probes intact for diagnosis.
set -euo pipefail
bin=${PODLY_BIN:-"$PWD/target/debug/podly"}
work=$(mktemp -d)
cd "$work"
node=vol-${work##*.}
node=${node,,}
export PODLY_MAILBOX="$work/mailbox" PODLY_CONFIG_DIR="$work/config" PODLY_STATE_DIR="$work/state"
mkdir mailbox scratch .podly
echo "Checking $work, worker $node"
printf '%s\n' "$node" >.podly/name
printf 'FROM localhost/podly-base\nVOLUME ["/mailbox/unexpected"]\n' >.podly/Containerfile
# The built-in volume must be ignored. Even an empty mount point here
# would be an unwanted write inside the mailbox.
timeout 75 "$bin" tmp --trust --offline --cluster -- test ! -d /mailbox/unexpected
test ! -e mailbox/unexpected

# The same must hold for a worker and its jobs.
timeout 75 "$bin" worker start --offline --skip-doctor --name "$node" --mailbox "$work/mailbox" \
    --scratch "$work/scratch" --cpus 2 --ram-gb 4 --gpus none
image="localhost/podly-local-$node"
test "$(podman inspect --format '{{.Image}}' "podly-worker.$node")" = "$(podman image inspect --format '{{.Id}}' "$image")"
test -z "$(podman inspect --format '{{range .Mounts}}{{if eq .Destination "/mailbox/unexpected"}}{{.Name}}{{end}}{{end}}' "podly-worker.$node")"
task=$("$bin" cluster submit --node "$node" --cmd 'touch /podly-scratch/launch' --quiet)
timeout 30 "$bin" cluster wait "$task" --timeout 20
test -e scratch/launch
test ! -e mailbox/unexpected
timeout 110 "$bin" worker stop --name "$node" --mailbox "$work/mailbox"
podman rmi "$image"
cd /
rm -rf "$work"
