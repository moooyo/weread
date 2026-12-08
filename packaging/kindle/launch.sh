#!/bin/sh
# Kindle BusyBox ash launcher for WeRead for Kindle.
# Delegates normal execution to the static C11 `weread-launcher` supervisor and
# falls back to the shared POSIX `kindle-launcher-lib.sh` helper library when
# `WEREAD_LAUNCHER_MODE=shell` or the native launcher binary is absent.
set -eu
umask 077

WEREAD_HOME=${WEREAD_HOME:-/mnt/us/weread}
APP_DIR=$WEREAD_HOME/app
DATA_DIR=$WEREAD_HOME/data
APP_BIN=$APP_DIR/weread
LAUNCHER_BIN=$APP_DIR/weread-launcher
CACHE_DIR=${WEREAD_CACHE_DIR:-/var/local/weread-app-cache}
LOCK_DIR=${WEREAD_LOCK_DIR:-/tmp/weread-launcher.lock}
DISPLAY=${DISPLAY:-:0.0}
export DISPLAY WEREAD_HOME

# Prefer the static C11 supervisor (`weread-launcher`), which handles KIPC v2
# SCM_RIGHTS FD passing, D-Bus powerd observation, cover sleep, and FIFO logs.
if [ "${WEREAD_LAUNCHER_MODE:-native}" != "shell" ] && [ -x "$LAUNCHER_BIN" ] && [ ! -L "$LAUNCHER_BIN" ]; then
    if [ "$#" -eq 0 ]; then
        exec "$LAUNCHER_BIN" --detached
    fi
    case "${1:-}" in
        --library|--library-catalog-worker|--detached)
            exec "$LAUNCHER_BIN" "$@"
            ;;
    esac
fi

# Source the shared POSIX launcher helper library when available.
SCRIPT_DIR=$(CDPATH= cd "$(dirname "$0")" && pwd)
for _lib in \
    "$APP_DIR/lib/kindle-launcher-lib.sh" \
    "$WEREAD_HOME/lib/kindle-launcher-lib.sh" \
    "$SCRIPT_DIR/../../third_party/kindle-dev-kit/sh/kindle-launcher-lib.sh"
do
    if [ -r "$_lib" ] && [ ! -L "$_lib" ]; then
        # shellcheck disable=SC1090
        . "$_lib"
        break
    fi
done

PROFILE=scribe
if [ -r "$DATA_DIR/device-profile" ]; then
    if command -v kindle_read_bounded_line >/dev/null 2>&1; then
        if kindle_read_bounded_line "$DATA_DIR/device-profile" 64; then
            PROFILE=$(printf '%s' "$KINDLE_LINE" | tr -d '\r\n ')
        fi
    else
        PROFILE=$(head -n 1 "$DATA_DIR/device-profile" | tr -d '\r\n ')
    fi
fi

mkdir -p "$DATA_DIR/logs" "$DATA_DIR/fonts"

LOCK_OWNER="$$"
if command -v kindle_acquire_lock_dir >/dev/null 2>&1; then
    if ! kindle_acquire_lock_dir "$LOCK_DIR" "$LOCK_OWNER"; then
        exit 0
    fi
elif ! mkdir "$LOCK_DIR" 2>/dev/null; then
    exit 0
fi

PAUSED_PIDS=''
pause_wm() {
    for _proc in awesome KPPMainApp; do
        for _pid in $(pidof "$_proc" 2>/dev/null || true); do
            if kill -STOP "$_pid" 2>/dev/null; then
                PAUSED_PIDS="$PAUSED_PIDS $_pid"
            fi
        done
    done
}

cleanup() {
    for _pid in $PAUSED_PIDS; do
        kill -CONT "$_pid" 2>/dev/null || true
    done
    if command -v kindle_statusbar_restore_owned >/dev/null 2>&1; then
        kindle_statusbar_restore_owned || true
    fi
    if command -v kindle_release_lock_dir >/dev/null 2>&1; then
        kindle_release_lock_dir "$LOCK_DIR" "$LOCK_OWNER" || true
    else
        rm -rf "$LOCK_DIR" 2>/dev/null || true
    fi
}
trap cleanup EXIT INT TERM

if command -v kindle_statusbar_stop_owned >/dev/null 2>&1; then
    kindle_statusbar_stop_owned || true
fi
pause_wm

# Strip supervisor-only launcher flags before invoking the Rust binary directly.
case "${1:-}" in
    --library|--library-catalog-worker|--detached) shift ;;
esac
if [ "${1:-}" = "--managed-logs" ]; then shift; fi

"$APP_BIN" --kindle --device "$PROFILE" --data-dir "$DATA_DIR" "$@"
