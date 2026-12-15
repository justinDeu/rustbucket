#!/usr/bin/env bash
# Startup timing for the terminal UI, as a user sees it.
#
# Launches the TUI in a detached tmux session on a private tmux server and
# reports, in milliseconds from launch:
#   frame  the first full frame is on screen (the input box border shows)
#   input  a key typed after that frame shows in the input box
# The first run is a cold start (no daemon), the rest are warm starts
# against the daemon the cold start left running.
#
# Usage: startup-probe.sh <rustbucket binary> [warm runs]
#
# The environment passes through to the TUI and the daemon it starts, so a
# caller picks the provider with RUSTBUCKET_CONFIG_DIR, RUSTBUCKET_PROVIDER,
# RUSTBUCKET_MODEL and the provider's key variable. Unset, the TUI runs with an
# empty config dir. Every run uses a fresh data dir under mktemp, and the
# script stops its daemon and its tmux server on exit.
set -euo pipefail

bin=$(realpath "${1:?usage: startup-probe.sh <rustbucket binary> [warm runs]}")
runs=${2:-5}
# Bound the wait for a frame, so a broken build fails instead of hanging.
limit_ms=${RB_PROBE_LIMIT_MS:-10000}

data_dir=$(mktemp -d)
export RUSTBUCKET_DATA_DIR=$data_dir
if [ -z "${RUSTBUCKET_CONFIG_DIR:-}" ]; then
    RUSTBUCKET_CONFIG_DIR=$(mktemp -d)
    export RUSTBUCKET_CONFIG_DIR
fi
work=$(mktemp -d)
tmux_sock="bbprobe-$$"
session=rbtest-probe
tmx() { tmux -L "$tmux_sock" "$@"; }

cleanup() {
    "$bin" server kill --force >/dev/null 2>&1 || true
    tmx kill-server >/dev/null 2>&1 || true
}
trap cleanup EXIT

now_ms() { echo $(($(date +%s%N) / 1000000)); }

# Waits until the pane shows `pattern`; prints the time it was seen.
wait_for() {
    local pattern=$1 deadline=$(($(now_ms) + limit_ms))
    while :; do
        if tmx capture-pane -p -t "$session" 2>/dev/null | grep -q -- "$pattern"; then
            now_ms
            return 0
        fi
        if [ "$(now_ms)" -ge "$deadline" ]; then
            echo "startup-probe: no '$pattern' on screen after ${limit_ms} ms:" >&2
            tmx capture-pane -p -t "$session" >&2 || true
            return 1
        fi
    done
}

# The private server holds an idle session, so each run's session starts on a
# server that is already up and tmux's own start is not counted.
tmx new-session -d -s idle -x 160 -y 48
printf '#!/bin/sh\ncd %q && exec %q\n' "$PWD" "$bin" >"$work/launch"
chmod +x "$work/launch"

probe() {
    local label=$1 start frame input
    start=$(now_ms)
    tmx new-session -d -s "$session" -x 160 -y 48 "$work/launch"
    # The input box's top border is the last thing a full frame draws.
    frame=$(wait_for '╭') || exit 1
    tmx send-keys -t "$session" -l 'zqzq'
    input=$(wait_for 'zqzq') || exit 1
    printf '%-5s frame %5d ms   input %5d ms\n' "$label" $((frame - start)) $((input - start))
    tmx send-keys -t "$session" C-c
    tmx send-keys -t "$session" C-c
    tmx kill-session -t "$session" >/dev/null 2>&1 || true
}

probe cold
for _ in $(seq "$runs"); do
    probe warm
done
