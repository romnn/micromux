#!/usr/bin/env bash
# Render the screenshots of the TUI that the README and the documentation site show, into
# docs/static/images/<name>.png and <name>-light.png.
#
# ghost-shot (https://github.com/romnn/ghost-shot) runs the real micromux on examples/demo in a
# terminal, drives it with each scripts/screenshots/<name>.scenario, and draws the screen in the
# dark and the light variant of its `default` theme, the colors the documentation site shows
# terminal output in, as scripts/ghost-shot.json sets.
# Run `task docs:screenshots`.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mm="$repo/target/debug/micromux"
out="$repo/docs/static/images"
# The guides' scenarios capture at this size: the narrowest width that keeps the footer's key hints
# on one row, so the text renders as large as it can in the README.
size="146x22"

cargo build --quiet -p micromux-cli --manifest-path "$repo/Cargo.toml"

# Stage the demo under a scratch home, at the path of the main checkout, so the screenshots show the
# same directory whichever checkout renders them. micromux shows real paths, so the home must be
# one too, which a temporary directory is not on macOS.
home="$(cd "$(mktemp -d)" && pwd -P)"
demo="$home/dev/micromux/examples/demo"
mkdir -p "$demo"
cp -R "$repo/examples/demo/." "$demo/"

# The demo's sessions, ports and proxy stay apart from the sessions running on this machine.
export HOME="$home" MICROMUX_STATE_DIR="$home/state"
# The TUI shows log timestamps in local time; UTC shows the demo's fixed timestamps everywhere.
export TZ=UTC
# The screenshots need the palette, and the mouse-selection scenario copies, which must not reach
# the desktop's clipboard.
unset NO_COLOR DISPLAY WAYLAND_DISPLAY

pids=()
cleanup() {
  ((${#pids[@]})) && kill "${pids[@]}" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf "$home"
}
trap cleanup EXIT

# Wait up to ten seconds for a command to succeed. Usage: retry <command...>
retry() {
  for _ in $(seq 50); do
    "$@" >/dev/null 2>&1 && return 0
    sleep 0.2
  done
  echo "timed out waiting for: $*" >&2
  return 1
}

# Each session would start a proxy that outlives it by a minute and keeps the next one from binding
# its port, so the demo runs one proxy of its own for all of them, on `proxy.port` of its config.
if (exec 3<>/dev/tcp/127.0.0.1/8480) 2>/dev/null; then
  echo "port 8480 is taken; a proxy of an earlier run exits within a minute" >&2
  exit 1
fi
"$mm" proxy --port 8480 </dev/null >/dev/null 2>&1 &
pids+=($!)
retry bash -c 'exec 3<>/dev/tcp/127.0.0.1/8480'

# Render one scenario. Usage: shoot <name> [<size>]
shoot() {
  ghost-shot --execute "$mm" --cwd "$demo" --size "${2:-$size}" \
    --scenario "$repo/scripts/screenshots/$1.scenario" \
    -c "$repo/scripts/ghost-shot.json" -o "$out/$1.png"
  echo "wrote $out/$1.png and $out/$1-light.png"
}

# The landing page's picture, narrower so that it scales down less in the page's column; its
# footer takes two rows there.
shoot hero 112x18
shoot overview
shoot healthcheck
shoot disable
shoot structured-logs
shoot mouse-selection
shoot service-details
shoot reservation-held

# A session in a neighboring worktree holds the demo's shared `browser`, so the demo queues for it.
neighbor="$home/dev/payments-fix"
mkdir -p "$neighbor"
cat >"$neighbor/micromux.yaml" <<'EOF'
version: 1
services:
  e2e:
    command: ["sleep", "1000000"]
    resource: browser
EOF
(cd "$neighbor" && exec "$mm" serve </dev/null >/dev/null 2>&1) &
pids+=($!)
(cd "$neighbor" && retry "$mm" ctl reserve browser --reason "checkout e2e run" --for 45m)
shoot reservation-queued
(cd "$neighbor" && "$mm" ctl stop >/dev/null)
