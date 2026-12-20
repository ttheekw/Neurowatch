#!/usr/bin/env bash
# CI only: open the packaged window on an invisible X11 display (Xvfb) and wait
# until OpenGL draws in it. Usage: smoke_linux_window.sh /opt/neurowatch
set -euo pipefail
[[ -f /.dockerenv ]] || { echo 'Run this check inside Docker' >&2; exit 1; }
app="${1:?the installed program folder}/neurowatch"

home="$(mktemp -d)"
log="$home/window.log"
mkdir -m 700 "$home/run"
export HOME="$home" XDG_RUNTIME_DIR="$home/run" NW_IPC_ENDPOINT="unix:$home/run/nw.sock"
export XDG_CONFIG_HOME="$home/config" XDG_STATE_HOME="$home/state" XDG_DATA_HOME="$home/data"
export NW_UPDATE_CHECK=0 LANG=C.UTF-8 QT_QPA_PLATFORM=xcb DISPLAY=:99

Xvfb "$DISPLAY" -screen 0 1280x800x24 +extension GLX -ac >"$home/xvfb.log" 2>&1 &
xvfb=$!
window=
finish() {
    [[ -z "$window" ]] || kill "$window" 2>/dev/null || true
    "$app" service stop >/dev/null 2>&1 || true
    kill "$xvfb" 2>/dev/null || true
}
trap finish EXIT
for _ in $(seq 100); do
    [[ -S /tmp/.X11-unix/X99 ]] && break
    sleep 0.1
done

"$app" --no-autostart >"$log" 2>&1 &
window=$!
for _ in $(seq 300); do
    if grep 'GPU preview renderer' "$log"; then
        echo 'The window opened and OpenGL draws in it'
        exit 0
    fi
    kill -0 "$window" 2>/dev/null || break
    sleep 0.2
done
echo 'The window did not open with OpenGL:' >&2
tail -40 "$log" >&2
exit 1
