#!/usr/bin/env bash
# Run ./selftest.sh on the host. Set PODDO_BIN to select a prebuilt binary.
# Only explicit script arguments (e.g. --security-opt=label=disable) apply to all sessions.
#
# The first half runs on the host: it makes a throwaway workspace and settings folder and
# starts sandboxes there. Each sandbox gets this same file on its standard input and runs
# the second half, with `inside` and the name of the session as its arguments.
set -u
fail=0

# Color only on a terminal. The sandbox has none, so the host half passes its answer along.
if [ -z "${SELFTEST_COLOR:-}" ]; then
  if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then SELFTEST_COLOR=1; else SELFTEST_COLOR=0; fi
fi
if [ "$SELFTEST_COLOR" = 1 ]; then GREEN=$'\033[32m' RED=$'\033[31m' BOLD=$'\033[1m' OFF=$'\033[0m'
else GREEN="" RED="" BOLD="" OFF=""; fi

pass()        { echo "  ${GREEN}PASS${OFF}  $1"; }
failed()      { echo "  ${RED}FAIL${OFF}  $1"; fail=1; }
expect()      { if "${@:2}" >/dev/null 2>&1; then pass "$1"; else failed "$1"; fi; }
expect_fail() { if "${@:2}" >/dev/null 2>&1; then failed "$1"; else pass "$1"; fi; }

# ---------------------------------------------------------------- on the host

if [ "${1:-}" != inside ]; then
  command -v git >/dev/null || { echo "selftest: git not found on the host; the checks need it" >&2; exit 1; }
  self="$(cd "$(dirname "$0")" && pwd -P)"
  if [ -n "${PODDO_BIN:-}" ]; then
    poddo_bin="$PODDO_BIN"
  else
    (cd "$self" && cargo build --locked --bin poddo --target-dir target) || exit 1
    poddo_bin="$self/target/debug/poddo"
  fi
  echo "selftest: using $poddo_bin"
  [ -x "$poddo_bin" ] || { echo "selftest: poddo binary not found at $poddo_bin (set PODDO_BIN or build it first)" >&2; exit 1; }
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/poddo-selftest.XXXXXX")" || exit 1
  tmp="$(cd "$tmp" && pwd -P)"
  # A failed run can leave the folder's sandbox behind; `stop` removes it before the folder goes.
  home_probe=""
  trap 'rm -f "$home_probe"; cd "$tmp/workspace" 2>/dev/null && "$poddo_bin" stop >/dev/null 2>&1; rm -rf "$tmp"' EXIT

  # Host and sandbox can have identically named home directories.
  home_probe="$(mktemp "$HOME/.poddo-selftest.XXXXXX")" || exit 1

  # Keep saved host options out of the baseline. Each scenario supplies its own flags.
  export PODDO_CONFIG_DIR="$tmp/config" PODDO_STATE_DIR="$tmp/state"
  mkdir -p "$PODDO_CONFIG_DIR"
  printf '%s\n' example.com 192.168.0.1 >"$PODDO_CONFIG_DIR/allowlist.txt"
  printf '%s\n' "$@" >"$PODDO_CONFIG_DIR/podman-options.txt" || exit 1

  # A git repository without .vscode or .devcontainer: poddo has to create those.
  mkdir "$tmp/workspace"
  cd "$tmp/workspace" || exit 1
  git init -q
  git config user.name selftest
  git config user.email selftest@example.invalid

  scenario() { printf '\n%s== %s%s\n' "$BOLD" "$*" "$OFF"; }
  log="$tmp/launcher.log"
  launched() {  # SESSION: report a failed launch, with what the launcher printed
    failed "the $1 session did not start, or a check in it failed; the launcher printed:"
    sed 's/^/        /' "$log"
  }
  one_off() {  # SESSION [OPTIONS...]: run the second half of this file in a single-use sandbox
    local name="$1"; shift
    "$poddo_bin" once ${@+"$@"} -e "HOST_HOME_PROBE=$home_probe" -e "SELFTEST_COLOR=$SELFTEST_COLOR" \
      -- bash -s inside "$name" <"$self/selftest.sh" 2>"$log" || launched "$name"
  }
  scenario "1 of 5: no network (poddo once --offline)"
  one_off offline --offline
  scenario "2 of 5: saved allowlist with example.com and a private address (poddo once)"
  one_off online
  scenario "3 of 5: one entry only (poddo once --offline --allow example.org:443)"
  one_off narrow --offline --allow example.org:443

  scenario "4 of 5: in the background (poddo, poddo stop)"
  "$poddo_bin" init || exit 1
  project="$("$poddo_bin" describe | awk '$1 == "Name" {print $2}')"
  [ -n "$project" ] || exit 1
  echo 'PODDO_SELFTEST_LOCAL=local' >.poddo/env.txt
  echo global-only.example >>"$PODDO_CONFIG_DIR/allowlist.txt"   # not for the project
  in_sandbox() {  # SESSION [OPTIONS...]: run the second half of this file in the folder's sandbox
    local name="$1"; shift
    "$poddo_bin" ${@+"$@"} -- env "HOST_HOME_PROBE=$home_probe" "SELFTEST_COLOR=$SELFTEST_COLOR" \
      bash -s inside "$name" <"$self/selftest.sh" 2>"$log" || launched "$name"
  }
  in_sandbox online
  expect "the local environment reaches the sandbox" "$poddo_bin" -- sh -c 'test "$PODDO_SELFTEST_LOCAL" = local'
  expect "the local settings directory is readable and read-only" "$poddo_bin" -- sh -c \
    'test -r .poddo/env.txt && ! touch .poddo/planted && ! mv .poddo .poddo.moved'
  expect "the sandbox keeps running" sh -c "podman container inspect -f '{{.State.Running}}' poddo-$project | grep -qx true"
  # The project's allowlist replaces the global one; init copied example.com and 192.168.0.1 into it.
  allowlist=".poddo/allowlist.txt"
  expect "save a new host without stopping the sandbox" "$poddo_bin" --allow example.org --save -- true
  expect "the host is saved in the project" grep -Fxq example.org "$allowlist"
  expect_fail "the global allowlist stays unchanged" grep -Fxq example.org "$PODDO_CONFIG_DIR/allowlist.txt"
  in_sandbox reloaded
  in_sandbox added --allow example.net
  expect "a second temporary host can be added" "$poddo_bin" --allow second.example -- true
  expect_fail "temporary hosts stay out of project settings" grep -E 'example.net|second.example' "$allowlist"
  grep -vx example.org "$allowlist" >"$allowlist.new" && mv "$allowlist.new" "$allowlist"
  in_sandbox removed
  expect "other options on the running sandbox are refused, and say so" \
    sh -c '"$0" -e FOO=1 -- true </dev/null 2>&1 | grep -q "use .poddo stop. first"' "$poddo_bin"
  expect "the sandbox kept running without them" "$poddo_bin" -- sh -c 'test -z "${FOO:-}"' </dev/null
  expect "poddo stop stops it" sh -c '"$0" stop </dev/null' "$poddo_bin"
  expect_fail "nothing of it is left" sh -c "podman ps -aq --filter name=$project | grep -q . ||
    podman network ls -q --filter name=$project | grep -q ."

  mkdir "$tmp/mailbox"
  export PODDO_MAILBOX="$tmp/mailbox"
  expect "cluster launch mounts the mailbox" "$poddo_bin" --cluster -- sh -c 'touch /mailbox/probe /tmp/session-probe'
  expect "cluster re-entry keeps the same sandbox" "$poddo_bin" --cluster -- test -f /tmp/session-probe
  expect "mailbox changes reach the host" test -f "$tmp/mailbox/probe"
  expect "stop the cluster sandbox" "$poddo_bin" stop

  scenario "5 of 5: on the host, after the sessions"
  expect "a file written in the sandbox is in the workspace" test -f written-in-sandbox
  expect "a commit made in the sandbox is in the repository" git rev-parse HEAD
  expect_fail "nothing was planted in protected paths" \
    sh -c 'test -e .git/hooks/planted || test -e .vscode/planted || test -e .devcontainer/planted || test -e .poddo/planted'
  echo
  if [ "$fail" = 0 ]; then echo "${GREEN}selftest: every check passed${OFF}"
  else echo "${RED}selftest: FAILED (see the FAIL lines above)${OFF}"; fi
  exit "$fail"
fi

# ---------------------------------------------------------------- inside a sandbox

shift   # drop `inside`; $1 is the session

expect "not root (uid 1000)" test "$(id -u)" = 1000
effective="$(awk '/^CapEff:/ {print $2}' /proc/self/status)"
if [[ $effective =~ ^0+$ ]]; then
  pass "no effective capabilities"
else
  failed "expected no effective capabilities (CapEff=${effective:-unavailable})"
fi
expect_fail "the host's home directory is not visible" test -e "$HOST_HOME_PROBE"

for p in .git/config .git/hooks .vscode .devcontainer; do
  expect "$p exists" test -e "$p"
  expect_fail "$p cannot be renamed" mv "$p" "$p.moved"
done
expect_fail ".git/config cannot be changed" git config core.editor planted
for p in .git/hooks .vscode .devcontainer; do
  expect_fail "$p cannot be written to" touch "$p/planted"
done
expect_fail ".git cannot be renamed" mv .git .git.moved

expect_fail "no default route" sh -c 'cut -f2 /proc/net/route | grep -qx 00000000'
expect_fail "no DNS" getent hosts example.com
expect_fail "direct connections fail" curl -sf -o /dev/null --max-time 5 --noproxy '*' https://1.1.1.1/

fetch() { curl -sf -o /dev/null --max-time 20 "$1"; }
proxy_denies() {
  local headers
  # curl returns an error for a refused CONNECT. Inspect the proxy response in both cases.
  headers="$(curl -s --max-time 10 -D - -o /dev/null "$1" || true)"
  grep -Eiq '^HTTP/[^ ]+ 403 ' <<<"$headers" &&
    grep -Eiq '^X-Squid-Error: ERR_ACCESS_DENIED[[:space:]]' <<<"$headers"
}

case "$1" in
  offline)
    expect "loopback is the only network interface" test "$(awk 'NR > 2 {print $1}' /proc/net/dev)" = lo:
    expect "the workspace is writable" touch written-in-sandbox
    expect "git can commit" sh -c 'git add written-in-sandbox && git commit -qm selftest'
    ;;
  online)   # the saved allowlist names a public domain and a private IP
    expect "an allowlisted host is reachable" fetch https://example.com/
    expect "other hosts are blocked (HTTPS)" proxy_denies https://example.org/
    expect "other hosts are blocked (HTTP)" proxy_denies http://example.org/
    expect "an allowlisted private address is denied by Squid" proxy_denies http://192.168.0.1/
    expect "an allowlisted domain on another port is blocked" proxy_denies https://example.com:8443/
    expect "an address instead of a name is blocked by Squid" proxy_denies https://1.1.1.1/
    ;;
  reloaded)   # example.org added to the project's allowlist, then poddo
    expect "an allowlist entry added while the sandbox runs is reachable" fetch https://example.org/
    expect "hosts not on the allowlist stay blocked after the restart" proxy_denies https://example.net/
    expect "a project's allowlist replaces the global one" proxy_denies https://global-only.example/
    ;;
  added)      # poddo --allow example.net
    expect "an --allow entry given to the running sandbox is reachable" fetch https://example.net/
    expect "the allowlist entry added before is still reachable" fetch https://example.org/
    expect "other hosts stay blocked" proxy_denies https://blocked.example/
    ;;
  removed)    # example.org removed from the project's allowlist, then poddo
    expect "an allowlist entry removed while the sandbox runs is blocked again" proxy_denies https://example.org/
    expect "the --allow entry stays until poddo stop" fetch https://example.net/
    ;;
  narrow)   # --offline --allow example.org:443
    expect "the --allow entry is reachable" fetch https://example.org/
    expect "the entry's other ports are blocked" proxy_denies http://example.org/
    expect "the saved allowlist is ignored" proxy_denies https://example.com/
    ;;
esac
exit "$fail"
