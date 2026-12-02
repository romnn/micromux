#!/usr/bin/env bash
# Capture micromux's colored CLI output for the documentation site.
#
# Each capture is the real output of `micromux ctl` against a headless `micromux serve` session of
# examples/demo, written as the raw session to docs/assets/terminals/<name>.ansi: a `$ micromux …`
# line, then what it printed with its color escapes. A page shows it with {{< terminal "<name>" >}},
# and illumine colors it on the built site.
# Run `task docs:terminals`.
set -euo pipefail

# Output is captured through a pipe, not a terminal, so color has to be forced, also where CI sets
# TERM=dumb or the caller sets NO_COLOR.
export CLICOLOR_FORCE=1 TERM=xterm-256color
unset NO_COLOR
# Times print in local time; UTC shows the demo's fixed log timestamps everywhere.
export TZ=UTC

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mm="$repo/target/debug/micromux"
out="$repo/docs/assets/terminals"

cargo build --quiet -p micromux-cli --manifest-path "$repo/Cargo.toml"
mkdir -p "$out"

# The demo's session, ports and proxy stay apart from the sessions running on this machine.
state="$(mktemp -d)"
export MICROMUX_STATE_DIR="$state"

pids=()
cleanup() {
  (cd "$repo/examples/demo" && "$mm" ctl stop >/dev/null 2>&1) || true
  ((${#pids[@]})) && kill "${pids[@]}" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf "$state"
}
trap cleanup EXIT

# A session would start a proxy that outlives it by a minute, so the demo runs its own, on
# `proxy.port` of its config, and stops it with the session.
if (exec 3<>/dev/tcp/127.0.0.1/8480) 2>/dev/null; then
  echo "port 8480 is taken; a proxy of an earlier run exits within a minute" >&2
  exit 1
fi
"$mm" proxy --port 8480 </dev/null >/dev/null 2>&1 &
pids+=($!)

# Run from the demo's directory, so `serve` finds examples/demo/micromux.yaml and `ctl` that
# session's endpoint.
cd "$repo/examples/demo"
"$mm" serve </dev/null >/dev/null 2>&1 &
pids+=($!)

ready=""
for _ in $(seq 50); do
  if "$mm" ctl describe >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 0.2
done
[[ -n "$ready" ]] || {
  echo "the demo session did not answer in time" >&2
  exit 1
}
# The demo settles within about a second: every healthcheck resolves on its first probe, `migrate`
# exits and `payments` fails at once, which keeps `checkout` blocked behind it.
sleep 2

# Capture one command's output. Usage: capture <name> <micromux args...>
# The checkout's path reads as the main checkout's, and the clock times of a reservation as noon,
# so a capture changes only when micromux's output does.
capture() {
  local name="$1"
  shift
  {
    printf '$ micromux %s\n' "$*"
    "$mm" "$@" 2>&1 | sed -E \
      -e "s|$repo/|~/dev/micromux/|g" \
      -e 's/\(at [0-9]{2}:[0-9]{2} /(at 12:00 /' -e 's/\(by ([0-9-]{10} )?[0-9]{2}:[0-9]{2} /(by 13:00 /'
  } >"$out/$name.ansi"
  echo "wrote $out/$name.ansi"
}

capture services ctl ls
capture health ctl health payments
capture logs ctl logs api --tail 8
