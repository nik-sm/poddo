#!/usr/bin/env bash
# Run ./selftest.sh on the host. Set PODLY_BIN to select a prebuilt binary.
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
  if [ -n "${PODLY_BIN:-}" ]; then
    podly_bin="$PODLY_BIN"
  else
    (cd "$self" && cargo build --locked --bin podly --target-dir target) || exit 1
    podly_bin="$self/target/debug/podly"
  fi
  echo "selftest: using $podly_bin"
  [ -x "$podly_bin" ] || { echo "selftest: podly binary not found at $podly_bin (set PODLY_BIN or build it first)" >&2; exit 1; }
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/podly-selftest.XXXXXX")" || exit 1
  tmp="$(cd "$tmp" && pwd -P)"
  # A failed run can leave the folder's sandbox behind; `stop` removes it before the folder goes.
  home_probe=""
  trap 'rm -f "$home_probe"; cd "$tmp/workspace" 2>/dev/null && "$podly_bin" stop >/dev/null 2>&1; rm -rf "$tmp"' EXIT

  # Host and sandbox can have identically named home directories.
  home_probe="$(mktemp "$HOME/.podly-selftest.XXXXXX")" || exit 1

  # Keep saved host options out of the baseline. Each scenario supplies its own flags.
  export PODLY_CONFIG_DIR="$tmp/config" PODLY_STATE_DIR="$tmp/state"
  mkdir -p "$PODLY_CONFIG_DIR"
  printf '%s\n' example.com 192.168.0.1 >"$PODLY_CONFIG_DIR/allowlist.txt"
  printf '%s\n' "$@" >"$PODLY_CONFIG_DIR/podman-options.txt" || exit 1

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
    "$podly_bin" tmp ${@+"$@"} -e "HOST_HOME_PROBE=$home_probe" -e "SELFTEST_COLOR=$SELFTEST_COLOR" \
      -- bash -s inside "$name" <"$self/selftest.sh" 2>"$log" || launched "$name"
  }
  scenario "1 of 5: no network (podly tmp --offline)"
  mkdir -p "$PODLY_CONFIG_DIR/dotfiles"
  ln -s "$home_probe" "$PODLY_CONFIG_DIR/dotfiles/.host-link" || exit 1
  TERM=podly-test-missing one_off offline --offline
  expect "warn about absolute dotfile links" grep -F '.host-link is an absolute symlink' "$log"
  rm "$PODLY_CONFIG_DIR/dotfiles/.host-link"
  scenario "2 of 5: saved allowlist with example.com and a private address (podly tmp)"
  one_off online
  scenario "3 of 5: one entry only (podly tmp --offline --allow example.org:443)"
  one_off narrow --offline --allow example.org:443

  scenario "4 of 5: in the background (podly run, podly stop)"
  "$podly_bin" init || exit 1
  project="$("$podly_bin" info | awk '$1 == "Name" {print $2}')"
  [ -n "$project" ] || exit 1
  echo 'PODLY_SELFTEST_LOCAL=local' >.podly/env.txt
  echo global-only.example >>"$PODLY_CONFIG_DIR/allowlist.txt"   # not for the project
  in_sandbox() {  # SESSION [OPTIONS...]: run the second half of this file in the folder's sandbox
    local name="$1"; shift
    "$podly_bin" run ${@+"$@"} -- env "HOST_HOME_PROBE=$home_probe" "SELFTEST_COLOR=$SELFTEST_COLOR" \
      bash -s inside "$name" <"$self/selftest.sh" 2>"$log" || launched "$name"
  }
  expect_fail "edited project settings need approval" "$podly_bin" run -- true </dev/null
  in_sandbox online --trust
  expect "the local environment reaches the sandbox" "$podly_bin" run -- sh -c 'test "$PODLY_SELFTEST_LOCAL" = local'
  expect "an agent can edit the local settings" "$podly_bin" run -- touch .podly/planted
  expect_fail "but they need approval again" "$podly_bin" run -- true </dev/null
  rm .podly/planted
  expect "the sandbox keeps running" sh -c "podman container inspect -f '{{.State.Running}}' podly-$project | grep -qx true"
  # The project's allowlist replaces the global one; init copied example.com and 192.168.0.1 into it.
  allowlist=".podly/allowlist.txt"
  expect "save a new host without stopping the sandbox" "$podly_bin" allow example.org --save
  expect "the host is saved in the project" grep -Fxq example.org "$allowlist"
  expect_fail "the global allowlist stays unchanged" grep -Fxq example.org "$PODLY_CONFIG_DIR/allowlist.txt"
  in_sandbox reloaded
  expect "a temporary host can be added" "$podly_bin" allow example.net
  in_sandbox added
  expect "a second temporary host can be added" "$podly_bin" allow second.example
  expect_fail "temporary hosts stay out of project settings" grep -E 'example.net|second.example' "$allowlist"
  grep -vx example.org "$allowlist" >"$allowlist.new" && mv "$allowlist.new" "$allowlist"
  in_sandbox removed --trust
  expect "other options on the running sandbox are refused, and say so" \
    sh -c '"$0" run -e FOO=1 -- true </dev/null 2>&1 | grep -q "use .podly stop. first"' "$podly_bin"
  expect "the sandbox kept running without them" "$podly_bin" run -- sh -c 'test -z "${FOO:-}"' </dev/null
  expect "podly stop stops it" sh -c '"$0" stop </dev/null' "$podly_bin"
  expect_fail "nothing of it is left" sh -c "podman ps -aq --filter name=$project | grep -q . ||
    podman network ls -q --filter name=$project | grep -q ."

  mkdir "$tmp/mailbox"
  export PODLY_MAILBOX="$tmp/mailbox"
  expect "cluster launch mounts the mailbox" "$podly_bin" run --cluster -- sh -c 'touch /mailbox/probe /tmp/session-probe'
  expect "cluster re-entry keeps the same sandbox" "$podly_bin" run --cluster -- test -f /tmp/session-probe
  expect "mailbox changes reach the host" test -f "$tmp/mailbox/probe"
  expect "stop the cluster sandbox" "$podly_bin" stop

  scenario "5 of 5: on the host, after the sessions"
  expect "a file written in the sandbox is in the workspace" test -f written-in-sandbox
  expect "a commit made in the sandbox is in the repository" git rev-parse HEAD
  expect_fail "podly added nothing to the project" sh -c 'test -e .vscode || test -e .devcontainer || test -e .git/commondir'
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

expect "git settings can be changed" git config selftest.changed yes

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
    expect "missing terminfo falls back to xterm-256color" test "$TERM" = xterm-256color
    expect "Zsh word navigation and deletion" zsh -ic '
      for mod in 3 5; do
        [[ $(bindkey "^[[1;${mod}D") == *backward-word ]] || exit 1
        [[ $(bindkey "^[[1;${mod}C") == *forward-word ]] || exit 1
      done
      [[ $(bindkey "^[^?") == *backward-kill-word && $(bindkey "^[^H") == *backward-kill-word ]]
    '
    expect "Neovim has vim.pack" nvim --headless -u NONE -l - <<< 'assert(type(vim.pack.add) == "function")'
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
  reloaded)   # example.org added to the project's allowlist, then podly run
    expect "an allowlist entry added while the sandbox runs is reachable" fetch https://example.org/
    expect "hosts not on the allowlist stay blocked after the restart" proxy_denies https://example.net/
    expect "a project's allowlist replaces the global one" proxy_denies https://global-only.example/
    ;;
  added)      # podly allow example.net
    expect "a host allowed for the running sandbox is reachable" fetch https://example.net/
    expect "the allowlist entry added before is still reachable" fetch https://example.org/
    expect "other hosts stay blocked" proxy_denies https://blocked.example/
    ;;
  removed)    # example.org removed from the project's allowlist, then podly run
    expect "an allowlist entry removed while the sandbox runs is blocked again" proxy_denies https://example.org/
    expect "a temporary host stays until podly stop" fetch https://example.net/
    ;;
  narrow)   # --offline --allow example.org:443
    expect "the --allow entry is reachable" fetch https://example.org/
    expect "the entry's other ports are blocked" proxy_denies http://example.org/
    expect "the saved allowlist is ignored" proxy_denies https://example.com/
    ;;
esac
exit "$fail"
