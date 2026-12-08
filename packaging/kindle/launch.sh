#!/bin/sh
# The compatibility allowlist is intentionally empty until device acceptance.

set -eu
umask 077
HAS_USLEEP=0
if command -v usleep >/dev/null 2>&1; then HAS_USLEEP=1; fi

WEREAD_HOME=${WEREAD_HOME:-/mnt/us/weread}
DISPLAY=${DISPLAY:-:0.0}
export DISPLAY
APP_DIR=$WEREAD_HOME/app
if [ "${WEREAD_LAUNCHER_MODE:-native}" != "shell" ] && [ -x "$APP_DIR/weread-launcher" ] && [ ! -L "$APP_DIR/weread-launcher" ]; then
    export WEREAD_HOME
    if [ "$#" -eq 0 ]; then
        exec "$APP_DIR/weread-launcher" --detached
    fi
    case "${1:-}" in
        --library|--library-catalog-worker|--detached)
            exec "$APP_DIR/weread-launcher" "$@"
            ;;
    esac
fi
DATA_DIR=$WEREAD_HOME/data
APP_CACHE_DIR=${WEREAD_CACHE_DIR:-/var/local/weread-app-cache}
APP_CACHED_EXE=$APP_CACHE_DIR/weread
PROFILE_FILE=$DATA_DIR/device-profile
ALLOWLIST_FILE=$DATA_DIR/device-allowlist
EXPERIMENTAL_DISPLAY_FILE=$DATA_DIR/experimental-display
LOCK_DIR=/tmp/weread-launcher.lock
LOCK_OWNED=0
MANAGED_LOGS_ACTIVE=0
MANAGED_LOGS_DISABLED=0
LAUNCHER_LOG_LIMIT=65536
CATALOG_NOTIFY_HELPER=''
CATALOG_NOTIFY_SHA256=''
CATALOG_NOTIFY_PENDING=0
# Direct detached diagnostics must not consume a Library handoff.
if [ "$#" -eq 1 ]; then
    case "$1" in
        --library|--library-catalog-worker)
            CATALOG_NOTIFY_HELPER=${WEREAD_CATALOG_NOTIFY_HELPER:-}
            CATALOG_NOTIFY_SHA256=${WEREAD_CATALOG_NOTIFY_SHA256:-}
            if [ -n "$CATALOG_NOTIFY_HELPER" ] && [ -n "$CATALOG_NOTIFY_SHA256" ]; then
                CATALOG_NOTIFY_PENDING=1
            fi
            if [ "$1" = --library-catalog-worker ]; then set -- --detached --managed-logs; fi
            ;;
    esac
fi
unset WEREAD_CATALOG_NOTIFY_HELPER WEREAD_CATALOG_NOTIFY_SHA256

launcher_log() {
    if [ "$MANAGED_LOGS_ACTIVE" -eq 1 ]; then
        [ "$MANAGED_LOGS_DISABLED" -eq 0 ] || return 0
        if ! launcher_log_size=$(wc -c 2>/dev/null <"$DATA_DIR/logs/launcher.log"); then
            MANAGED_LOGS_DISABLED=1
            return 0
        fi
        launcher_log_size=${launcher_log_size#"${launcher_log_size%%[![:space:]]*}"}
        launcher_log_size=${launcher_log_size%"${launcher_log_size##*[![:space:]]}"}
        case "$launcher_log_size" in *[!0-9]*|'') MANAGED_LOGS_DISABLED=1; return 0 ;; esac
        if [ "$launcher_log_size" -ge "$LAUNCHER_LOG_LIMIT" ]; then
            # Keep the inode open on stdout/stderr. Renaming it would leave
            # the supervisor writing an unlinked or archived, unbounded file.
            if ! { : >"$DATA_DIR/logs/launcher.log"; } 2>/dev/null; then
                MANAGED_LOGS_DISABLED=1
                return 0
            fi
        fi
    fi
    printf "$@" >&2 || :
}

fail() {
    launcher_log '%s\n' "weread: $*"
    exit 1
}

catalog_notify_helper_is_current() {
    [ "${#CATALOG_NOTIFY_SHA256}" -eq 64 ] || return 1
    case "$CATALOG_NOTIFY_SHA256" in *[!0-9a-f]*) return 1 ;; esac
    catalog_directory=${CATALOG_NOTIFY_HELPER%/*}
    catalog_version=${catalog_directory##*/}
    [ "${catalog_directory%/*}" = /var/local/kindle-catalog-entry ] || return 1
    case "$catalog_version" in v1-*) ;; *) return 1 ;; esac
    catalog_version=${catalog_version#v1-}
    [ "${#catalog_version}" -eq 64 ] || return 1
    case "$catalog_version" in *[!0-9a-f]*) return 1 ;; esac
    [ "${CATALOG_NOTIFY_HELPER##*/}" = weread-catalog-client ] || return 1
    [ ! -L /var/local/kindle-catalog-entry ] && [ ! -L "$catalog_directory" ] &&
        [ ! -L "$CATALOG_NOTIFY_HELPER" ] && [ -f "$CATALOG_NOTIFY_HELPER" ] &&
        [ -x "$CATALOG_NOTIFY_HELPER" ] || return 1
    catalog_permissions=$(stat -c '%u:%a' /var/local/kindle-catalog-entry "$catalog_directory" "$CATALOG_NOTIFY_HELPER" 2>/dev/null) || return 1
    [ "$catalog_permissions" = "$(printf '0:755\n0:755\n0:755')" ] || return 1
    catalog_digest=$(sha256sum "$CATALOG_NOTIFY_HELPER" 2>/dev/null) || return 1
    [ "${catalog_digest%% *}" = "$CATALOG_NOTIFY_SHA256" ]
}

early_catalog_notification() {
    # A failed client appends a byte that cannot complete the expected record.
    # Inspect one byte beyond the record and drain the pipe until the fixed
    # client exits under its own alarm. Only ten encoded bytes enter the shell.
    catalog_reply_bytes=$(
        { "$CATALOG_NOTIFY_HELPER" --notify-protocol 2>/dev/null || printf '!'; } |
            { od -An -N10 -v -tx1 && cat >/dev/null; } 2>/dev/null
    ) || return 1
    set -- $catalog_reply_bytes
    [ "$*" = '4e 4f 54 49 46 49 45 44 0a' ]
}

finish_catalog_notification() {
    [ "$CATALOG_NOTIFY_PENDING" -eq 1 ] || return 0
    CATALOG_NOTIFY_PENDING=0
    if catalog_notify_helper_is_current; then
        if [ "$1" = owned ]; then
            # Nine bytes, one complete record, successful command status and
            # confirmed group cleanup are all required before accepting this.
            if owned_native_command 9 "$CATALOG_NOTIFY_HELPER" --notify-protocol &&
                single_record_matches "$LOCK_DIR/native-theme-output" NOTIFIED; then
                launcher_log '%s\n' 'weread: Catalog notification completed.'
                return 0
            fi
        elif early_catalog_notification; then
            return 0
        fi
    fi
    launcher_log '%s\n' 'weread: Catalog notification unavailable; using standard reindex recovery.'
    if [ "$1" = owned ]; then
        # An unconfirmed helper retirement must not admit another IPC writer.
        [ "$CLEANUP_FAILED" -eq 0 ] || return 0
        owned_native_command "$NATIVE_QUERY_OUTPUT_LIMIT" sh -c '
            if [ -f /mnt/us/documents/weread.sh ] && [ ! -L /mnt/us/documents/weread.sh ]; then
                touch -c /mnt/us/documents/weread.sh || exit 1
            fi
            lipc-set-prop -i com.lab126.scanner doFullScan 1
        ' || :
    elif [ -f /mnt/us/documents/weread.sh ] && [ ! -L /mnt/us/documents/weread.sh ]; then
        # The original shared handler retains its normal scan request. An early
        # failure owns no launcher directory in which to supervise another IPC.
        touch -c /mnt/us/documents/weread.sh || :
    fi
    return 0
}

if [ "$CATALOG_NOTIFY_PENDING" -eq 1 ]; then
    catalog_early_exit() {
        catalog_early_status=$1
        trap '' HUP INT TERM
        trap - 0
        finish_catalog_notification early
        exit "$catalog_early_status"
    }
    trap 'catalog_early_exit "$?"' 0
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
fi

case "$WEREAD_HOME" in
    /*) ;;
    *) fail 'WEREAD_HOME must be an absolute path.' ;;
esac

[ -x "$APP_DIR/weread" ] || fail 'The application executable is missing.'
[ -r "$PROFILE_FILE" ] || fail 'Configure data/device-profile before launching.'
[ -r "$ALLOWLIST_FILE" ] || fail 'Configure data/device-allowlist before launching.'

CR=$(printf '\r')
PROFILE=''
IFS= read -r PROFILE <"$PROFILE_FILE" || [ -n "$PROFILE" ] || :
PROFILE=${PROFILE%"$CR"}
case "$PROFILE" in
    pw5|pw6|scribe|scribe2025) ;;
    *) fail 'Unknown configured device profile.' ;;
esac

[ -r /etc/prettyversion.txt ] || fail 'Kindle firmware information is unavailable.'
FIRMWARE=''
while IFS= read -r fw_line || [ -n "$fw_line" ]; do
    fw_line=${fw_line%"$CR"}
    case "$fw_line" in
        Kindle*)
            fw_rest=${fw_line#Kindle}
            while :; do
                case "$fw_rest" in
                    ' '*|'	'*) fw_rest=${fw_rest#?} ;;
                    *) break ;;
                esac
            done
            fw_ver=${fw_rest%%[!0-9.]*}
            if [ -n "$fw_ver" ]; then
                FIRMWARE=$fw_ver
                break
            fi
            ;;
    esac
done </etc/prettyversion.txt
[ -n "$FIRMWARE" ] || fail 'The firmware version could not be determined.'

# Match two literal fields; do not evaluate configuration as shell code.
allowlist_matches() {
    while IFS= read -r allow_line || [ -n "$allow_line" ]; do
        allow_line=${allow_line%"$CR"}
        set -f
        # Intentional word splitting on literal allowlist lines with globbing disabled.
        set -- $allow_line
        set +f
        case "${1:-}" in
            ''|'#'*) continue ;;
        esac
        if [ "$#" -eq 2 ] && [ "$1" = "$PROFILE" ] && [ "$2" = "$FIRMWARE" ]; then
            return 0
        fi
    done <"$ALLOWLIST_FILE"
    return 1
}
if ! allowlist_matches; then
    fail "The configured profile/firmware combination has not been accepted: $PROFILE $FIRMWARE."
fi

WEREAD_APPROVED_PROFILE=$PROFILE
WEREAD_APPROVED_FIRMWARE=$FIRMWARE
export WEREAD_APPROVED_PROFILE WEREAD_APPROVED_FIRMWARE

# Experimental display geometry is a named, firmware-bound specification.
# An inherited environment value must not bypass the operator-local file.
unset WEREAD_EXPERIMENTAL_DISPLAY
if [ -e "$EXPERIMENTAL_DISPLAY_FILE" ]; then
    [ -r "$EXPERIMENTAL_DISPLAY_FILE" ] || fail 'The experimental display configuration is unreadable.'
    EXPERIMENTAL_DISPLAY=''
    experimental_extra=''
    {
        IFS= read -r EXPERIMENTAL_DISPLAY || [ -n "$EXPERIMENTAL_DISPLAY" ]
        if IFS= read -r experimental_extra || [ -n "$experimental_extra" ]; then
            EXPERIMENTAL_DISPLAY=''
        fi
    } <"$EXPERIMENTAL_DISPLAY_FILE"
    EXPERIMENTAL_DISPLAY=${EXPERIMENTAL_DISPLAY%"$CR"}
    case "$EXPERIMENTAL_DISPLAY" in
        pw6-5201-emulator)
            [ "$PROFILE" = pw6 ] && [ "$FIRMWARE" = 5.20.1 ] ||
                fail 'The experimental display requires pw6 firmware 5.20.1.'
            ;;
        *) fail 'Unknown experimental display specification.' ;;
    esac
    WEREAD_EXPERIMENTAL_DISPLAY=$EXPERIMENTAL_DISPLAY
    export WEREAD_EXPERIMENTAL_DISPLAY
fi

[ -c /dev/fb0 ] || fail 'The framebuffer is unavailable.'
[ -r /dev/fb0 ] && [ -w /dev/fb0 ] || fail 'Framebuffer read/write access is required.'

if [ ! -d "$DATA_DIR/logs" ] || [ ! -d "$DATA_DIR/fonts" ]; then
    mkdir -p "$DATA_DIR/logs" "$DATA_DIR/fonts"
fi

APP_RUNNER_PID=''
APP_RUNNER_BIRTH=''
APP_CHILD_PID=''
APP_CHILD_BIRTH=''
APP_GENERATION=0
APP_PHASE=none
APP_STATUS=0
APP_RESUME_INTENT=0
APP_NATIVE_RETURN_INTENT=0
APP_NATIVE_RETURN_RESULT=closed
SLEEP_RESUME_INTENT=0
SLEEP_NATIVE_RETURN_INTENT=0
SLEEP_NATIVE_RETURN_RESULT=closed
LAUNCH_TOKEN=''
EVENT_SOURCE_PID=''
EVENT_SOURCE_BIRTH=''
EVENT_SOURCE_REAPED=0
EVENT_SOURCE_CHILD_PID=''
EVENT_SOURCE_CHILD_BIRTH=''
POWER_OWNER_BIRTH=''
LAUNCH_REGISTRATION_ACTIVE=0
LAUNCH_STARTUP_SIGNAL=0
EVENT_FD_OPEN=0
DISPLAY_READY_FD_OPEN=0
CLEANUP_RUNNING=0
CLEANUP_FAILED=0
WAKE_PROBE_PID=''
WAKE_PROBE_BIRTH=''
WAKE_PROBE_CYCLE=0
WAKE_PROBE_REAPED=0
WAKE_PROBE_CHILD_PID=''
WAKE_PROBE_CHILD_BIRTH=''
SLEEP_GENERATION=0
MANAGED_SLEEP_CYCLE=0
MANAGED_FROZEN=0
APP_SLEEP_COVER=0
COVER_SLEEP_SUPPORTED=0
COVER_SLEEP_DEFERRED=0
STARTUP_SNAPSHOT_EARLY=0
NATIVE_THEME_PRESPAWNED=0
TAKE_SNAPSHOT_DEFERRED_FINISH=0
TAKE_SNAPSHOT_DEFERRED_STATUS=''
WAKE_PENDING=0
WAKE_PROBES_REMAINING=0
PAUSED_WM_IDENTITIES=''
WM_STOP_PENDING_IDENTITY=''
STATUSBAR_STOPPED=0
STATUSBAR_RESTORE_REQUIRED=0
DISPLAY_OWNED=0
FRAME_GUARD_PID=''
FRAME_GUARD_BIRTH=''
FRAME_GUARD_WINDOW=''
FRAME_GUARD_SEQUENCE=0
FRAME_GUARD_FD_OPEN=0
FRAME_GUARD_LIFETIME_FD_OPEN=0
FRAME_GUARD_RELAY_PID=''
FRAME_GUARD_RELAY_BIRTH=''
FRAME_GUARD_NEEDS_AWAIT=0
NATIVE_EPDC_MODE=''
NATIVE_PORTRAIT_CALIBRATION=''
NATIVE_WM_QUERY_OK=0
NATIVE_WM_PIDS=''
NATIVE_THEME_COMMAND_PID=''
NATIVE_THEME_COMMAND_BIRTH=''
NATIVE_THEME_COMMAND_SEQUENCE=0
NATIVE_SNAPSHOT_COMMAND_PID=''
NATIVE_SNAPSHOT_COMMAND_BIRTH=''
NATIVE_SNAPSHOT_COMMAND_SEQUENCE=0
NATIVE_SNAPSHOT_EXIT_STATUS=''
NATIVE_SNAPSHOT_FAILURE=''
NATIVE_SNAPSHOT_OUTPUT_LIMIT=4096
NATIVE_THEME_TIMEOUT_TICKS=30
NATIVE_COMMAND_EXIT_STATUS=''
NATIVE_COMMAND_FAILURE=''
NATIVE_QUERY_OUTPUT_LIMIT=4096
NATIVE_WINDOW_OUTPUT_LIMIT=65536
NATIVE_COMMAND_FILE_BLOCKS=256
NATIVE_OBSERVER_PID=''
NATIVE_GENERATION=0
NATIVE_SLEEPING=0
NATIVE_RETURN_PENDING=''
NATIVE_KIND=''
NATIVE_BASELINE_APP=''
NATIVE_BASELINE_VIEW=''
NATIVE_POWER_FAILURES=0

read_single_record() {
    SINGLE_RECORD=''
    single_record_extra=''
    [ -f "$1" ] && [ ! -L "$1" ] || return 1
    # Read one complete line and require EOF, including no unterminated tail.
    # Keep both reads on the same open file when a writer replaces its path.
    if {
        IFS= read -r SINGLE_RECORD &&
            { if IFS= read -r single_record_extra; then false; else [ -z "$single_record_extra" ]; fi; }
    } 2>/dev/null <"$1"; then
        return 0
    fi
    SINGLE_RECORD=''
    return 1
}

single_record_matches() {
    read_single_record "$1" && [ "$SINGLE_RECORD" = "$2" ]
}

read_process_identity() {
    PROCESS_STATE=''
    PROCESS_PARENT=''
    PROCESS_BIRTH=''
    PROCESS_GROUP=''
    PROCESS_SESSION=''
    case "$1" in *[!0-9]*|''|0) return 1 ;; esac
    read_single_record "/proc/$1/stat" || return 1
    [ "${SINGLE_RECORD%% *}" = "$1" ] || return 1
    # The comm field may contain spaces or parentheses. Field 22 is the
    # twentieth field after the final closing parenthesis, including state.
    process_identity_tail=${SINGLE_RECORD##*) }
    [ "$process_identity_tail" != "$SINGLE_RECORD" ] || return 1
    set -- $process_identity_tail
    [ "$#" -ge 20 ] || return 1
    case "$1" in R|S|D|Z|T|t|X|x|K|W|P|I) ;; *) return 1 ;; esac
    PROCESS_STATE=$1
    PROCESS_PARENT=$2
    PROCESS_GROUP=$3
    PROCESS_SESSION=$4
    shift 19
    PROCESS_BIRTH=$1
    case "$PROCESS_PARENT:$PROCESS_BIRTH:$PROCESS_GROUP:$PROCESS_SESSION" in
        *[!0-9:]*|::*|:*|*:) return 1 ;;
    esac
    [ "$PROCESS_BIRTH" != 0 ]
}

process_birth() {
    read_process_identity "$1" || return 1
    printf '%s\n' "$PROCESS_BIRTH"
}

process_parent() {
    read_process_identity "$1" || return 1
    printf '%s\n' "$PROCESS_PARENT"
}

process_matches() {
    case "$1:$2:$3" in *[!0-9:]*|::*|:*|*:) return 1 ;; esac
    read_process_identity "$1" &&
        [ "$PROCESS_BIRTH" = "$2" ] && [ "$PROCESS_PARENT" = "$3" ]
}

application_command_matches() {
    # Native ELF identity is independent of the process's argv spelling.
    if [ "$APP_DIR/weread" -ef "/proc/$1/exe" ] 2>/dev/null ||
        { [ -n "${APP_CACHED_EXE:-}" ] && [ "$APP_CACHED_EXE" -ef "/proc/$1/exe" ] 2>/dev/null; } ||
        [ "$APP_DIR/weread-launcher" -ef "/proc/$1/exe" ] 2>/dev/null; then
        return 0
    fi
    [ -r "/proc/$1/cmdline" ] &&
        tr '\000' '\n' <"/proc/$1/cmdline" |
        grep -F -x -- "$APP_DIR/weread" >/dev/null
}

# Verify a forked subshell child of this launcher without spawning tr/grep on
# the cold startup hot path. Falls back to tr/grep when exe identity differs.
subshell_matches_launcher() {
    [ -r "/proc/$1/cmdline" ] || return 1
    if [ "/proc/$1/exe" -ef "/proc/$$/exe" ] 2>/dev/null; then
        subshell_self_cmd=''
        subshell_child_cmd=''
        IFS= read -r subshell_self_cmd </proc/$$/cmdline 2>/dev/null || :
        IFS= read -r subshell_child_cmd <"/proc/$1/cmdline" 2>/dev/null || :
        [ -n "$subshell_self_cmd" ] && [ "$subshell_child_cmd" = "$subshell_self_cmd" ] && return 0
    fi
    tr '\000' '\n' <"/proc/$1/cmdline" |
        grep -F -x -- "$0" >/dev/null
}

signal_owned_process() {
    process_matches "$1" "$2" "$3" || return 1
    kill "-$4" "$1" 2>/dev/null
}

# Display and input ownership always belong to an independent supervisor.
# Only a Library document keeps its waiting entry alive until recovery ends.
if [ "${1:-}" != '--detached' ]; then
    case "$0" in
        /*) SCRIPT_DIR=${0%/*}; SCRIPT_BASE=${0##*/}; [ -n "$SCRIPT_DIR" ] || SCRIPT_DIR=/ ;;
        */*) SCRIPT_DIR=${0%/*}; SCRIPT_BASE=${0##*/} ;;
        *) SCRIPT_DIR=.; SCRIPT_BASE=$0 ;;
    esac
    SCRIPT_PATH=$(CDPATH= cd "$SCRIPT_DIR" && pwd)/$SCRIPT_BASE
    LIBRARY_WORKER_PID=''
    LIBRARY_WORKER_BIRTH=''
    LIBRARY_REGISTERING=1
    LIBRARY_CANCEL_STATUS=0
    library_cancel() {
        trap '' HUP INT TERM
        if [ "$LIBRARY_CANCEL_STATUS" -eq 0 ]; then LIBRARY_CANCEL_STATUS=$1; fi
        if [ "$LIBRARY_REGISTERING" -eq 1 ]; then
            trap 'library_cancel 129' HUP
            trap 'library_cancel 130' INT
            trap 'library_cancel 143' TERM
            return 0
        fi
        # Never use the mutable launcher lock to choose a cancellation target.
        # An entry can only request cleanup from its directly spawned worker.
        if [ -n "$LIBRARY_WORKER_PID" ] && [ -n "$LIBRARY_WORKER_BIRTH" ]; then
            signal_owned_process "$LIBRARY_WORKER_PID" "$LIBRARY_WORKER_BIRTH" "$$" TERM || :
        fi
        wait "$LIBRARY_WORKER_PID" 2>/dev/null || :
        exit "$LIBRARY_CANCEL_STATUS"
    }
    if [ "${1:-}" = '--library' ]; then
        trap 'library_cancel 129' HUP
        trap 'library_cancel 130' INT
        trap 'library_cancel 143' TERM
    fi
    export WEREAD_HOME
    if command -v setsid >/dev/null 2>&1; then
        library_session=setsid
    else
        library_session=nohup
    fi
    if [ "$CATALOG_NOTIFY_PENDING" -eq 1 ]; then
        WEREAD_CATALOG_NOTIFY_HELPER=$CATALOG_NOTIFY_HELPER WEREAD_CATALOG_NOTIFY_SHA256=$CATALOG_NOTIFY_SHA256 \
            "$library_session" sh "$SCRIPT_PATH" --library-catalog-worker >"$DATA_DIR/logs/last-launch.log" 2>&1 </dev/null &
    else
        "$library_session" sh "$SCRIPT_PATH" --detached --managed-logs >"$DATA_DIR/logs/last-launch.log" 2>&1 </dev/null &
    fi
    LIBRARY_WORKER_PID=$!
    # The independent worker now owns completion, including early startup
    # failure. Retiring this waiting entry must not publish a second notice.
    CATALOG_NOTIFY_PENDING=0
    trap - 0
    if [ "${1:-}" = '--library' ]; then
        if read_process_identity "$LIBRARY_WORKER_PID" && [ "$PROCESS_PARENT" = "$$" ]; then
            LIBRARY_WORKER_BIRTH=$PROCESS_BIRTH
        fi
        LIBRARY_REGISTERING=0
        if [ "$LIBRARY_CANCEL_STATUS" -ne 0 ]; then library_cancel "$LIBRARY_CANCEL_STATUS"; fi
        LIBRARY_STATUS=0
        wait "$LIBRARY_WORKER_PID" || LIBRARY_STATUS=$?
        exit "$LIBRARY_STATUS"
    fi
    exit 0
fi

signal_original_application() {
    [ -n "$APP_CHILD_PID" ] && [ -n "$APP_CHILD_BIRTH" ] || return 1
    application_command_matches "$APP_CHILD_PID" || return 1
    signal_owned_process "$APP_CHILD_PID" "$APP_CHILD_BIRTH" "$APP_RUNNER_PID" "$1"
}

captured_orphan_is_alive() {
    # Only the immutable identity already captured from this runner is
    # authoritative here. Mutable application-pid/birth records are ignored.
    [ -n "$APP_CHILD_PID" ] && [ -n "$APP_CHILD_BIRTH" ] &&
        [ -n "$APP_RUNNER_PID" ] && [ -n "$APP_RUNNER_BIRTH" ] || return 1
    process_matches "$APP_CHILD_PID" "$APP_CHILD_BIRTH" 1 &&
        application_command_matches "$APP_CHILD_PID" || return 1
    case "$(sed -n 's/^State:[[:space:]]*//p' "/proc/$APP_CHILD_PID/status" 2>/dev/null || :)" in
        Z*|X*|'') return 1 ;;
    esac
    if process_matches "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$"; then
        case "$(sed -n 's/^State:[[:space:]]*//p' "/proc/$APP_RUNNER_PID/status" 2>/dev/null || :)" in
            Z*|X*|'') ;;
            *) return 1 ;;
        esac
    fi
}

signal_captured_orphan() {
    # Reparenting is a cleanup exception, never permission to suspend or
    # resume an application after its original runner has been lost.
    case "$1" in TERM|CONT|KILL) ;; *) return 1 ;; esac
    captured_orphan_is_alive || return 1
    signal_owned_process "$APP_CHILD_PID" "$APP_CHILD_BIRTH" 1 "$1"
}

cleanup_captured_orphan() {
    captured_orphan_is_alive || return 0
    signal_captured_orphan TERM || :
    signal_captured_orphan CONT || :
    orphan_cleanup_checks=10
    while captured_orphan_is_alive && [ "$orphan_cleanup_checks" -gt 0 ]; do
        sleep 1
        orphan_cleanup_checks=$((orphan_cleanup_checks - 1))
    done
    if captured_orphan_is_alive; then
        signal_captured_orphan KILL || :
    fi
}

capture_application_identity() {
    process_matches "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$" || return 1
    process_matches "$1" "$2" "$APP_RUNNER_PID" || return 1
    application_command_matches "$1" || return 1
    if [ -n "$APP_CHILD_PID" ]; then
        [ "$APP_CHILD_PID:$APP_CHILD_BIRTH" = "$1:$2" ] || return 1
    fi
    APP_CHILD_PID=$1
    APP_CHILD_BIRTH=$2
    printf '%s:%s:%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" "$APP_CHILD_PID" "$APP_CHILD_BIRTH" >"$LOCK_DIR/application-owned"
}

capture_runner_identity() {
    [ -n "$APP_RUNNER_PID" ] || return 1
    [ -z "$APP_RUNNER_BIRTH" ] || return 0
    read_process_identity "$APP_RUNNER_PID" 2>/dev/null && [ "$PROCESS_PARENT" = "$$" ] || return 1
    # A supervisor signal can interrupt the first birth read immediately
    # after fork. Recover it only for this launcher's own shell job.
    subshell_matches_launcher "$APP_RUNNER_PID" || return 1
    capture_wrapper_child_birth "$APP_RUNNER_PID" "$$" 2>/dev/null || return 1
    APP_RUNNER_BIRTH=$WRAPPER_CHILD_BIRTH
    [ -n "$APP_RUNNER_BIRTH" ]
}

managed_application_is_current() {
    [ -n "$APP_CHILD_PID" ] && [ -n "$APP_CHILD_BIRTH" ] || return 1
    single_record_matches "$LOCK_DIR/pid" "$$" &&
        single_record_matches "$LOCK_DIR/nonce" "$LAUNCH_TOKEN" &&
        single_record_matches "$LOCK_DIR/generation" "$APP_GENERATION:$LAUNCH_TOKEN" &&
        single_record_matches "$LOCK_DIR/application-pid" "$APP_CHILD_PID" &&
        single_record_matches "$LOCK_DIR/application-birth" "$APP_CHILD_BIRTH" &&
        process_matches "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$" &&
        process_matches "$APP_CHILD_PID" "$APP_CHILD_BIRTH" "$APP_RUNNER_PID" &&
        application_command_matches "$APP_CHILD_PID"
}

signal_managed_application() {
    managed_application_is_current || return 1
    signal_original_application "$1"
}

managed_marker_matches() {
    single_record_matches "$LOCK_DIR/$1" "$APP_GENERATION:$LAUNCH_TOKEN:$MANAGED_SLEEP_CYCLE"
}

write_managed_request() {
    printf '%s:%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" "$MANAGED_SLEEP_CYCLE" >"$LOCK_DIR/$1.pending" &&
        mv -f "$LOCK_DIR/$1.pending" "$LOCK_DIR/$1"
}

managed_wait_tick() {
    if [ "$HAS_USLEEP" -eq 1 ]; then
        usleep 20000
    else
        sleep 1
    fi
}

managed_wait_fast_tick() {
    if [ "$HAS_USLEEP" -eq 1 ]; then
        usleep 4000
    else
        sleep 1
    fi
}

managed_wait_budget() {
    if [ "$HAS_USLEEP" -eq 1 ]; then
        # Preserve the requested total wait while detecting completion sooner.
        MANAGED_WAIT_BUDGET=$((50 * $1))
    else
        MANAGED_WAIT_BUDGET=$1
    fi
}

# Asynchronous shell functions retain the supervisor's $$ on dash/ash. Read
# procfs with a builtin in the wrapper itself rather than a command substitution.
capture_wrapper_identity() {
    IFS= read -r wrapper_identity_stat </proc/self/stat || return 1
    WRAPPER_PID=${wrapper_identity_stat%% *}
    wrapper_identity_tail=${wrapper_identity_stat##*) }
    set -- $wrapper_identity_tail
    [ "$#" -ge 20 ] || return 1
    shift 19
    WRAPPER_BIRTH=$1
    case "$WRAPPER_PID:$WRAPPER_BIRTH" in *[!0-9:]*|:*|*:) return 1 ;; esac
}

read_wrapper_child_birth() {
    WRAPPER_CHILD_BIRTH=''
    IFS= read -r wrapper_child_stat <"/proc/$1/stat" || return 1
    [ "${wrapper_child_stat%% *}" = "$1" ] || return 1
    wrapper_child_tail=${wrapper_child_stat##*) }
    set -- $wrapper_child_tail
    [ "$#" -ge 20 ] && [ "$2" = "$wrapper_capture_parent" ] || return 1
    shift 19
    case "$1" in *[!0-9]*|'') return 1 ;; esac
    WRAPPER_CHILD_BIRTH=$1
}

capture_wrapper_child_birth() {
    # Keep the original shell job and ancestry in memory across a transient
    # procfs read failure. Never replace them with a mutable published record.
    wrapper_capture_pid=$1
    wrapper_capture_parent=${2:-$WRAPPER_PID}
    managed_wait_budget 1
    wrapper_capture_checks=$MANAGED_WAIT_BUDGET
    while :; do
        if read_wrapper_child_birth "$wrapper_capture_pid"; then
            return 0
        fi
        [ -d "/proc/$wrapper_capture_pid" ] || return 1
        [ "$wrapper_capture_checks" -gt 0 ] || return 1
        managed_wait_tick || :
        wrapper_capture_checks=$((wrapper_capture_checks - 1))
    done
}

owned_child_is_running() {
    process_matches "$1" "$2" "$3" || return 1
    case "$PROCESS_STATE" in
        Z|X|x|'') return 1 ;;
    esac
}

owned_child_has_exited() {
    case "$1" in *[!0-9]*|'') return 1 ;; esac
    # An absent original shell job cannot block wait. A still-present PID must
    # match its captured birth and parent before its exited state is trusted.
    [ ! -d "/proc/$1" ] && return 0
    process_matches "$1" "$2" "$3" || return 1
    case "$PROCESS_STATE" in
        Z|X|x) return 0 ;;
        *) return 1 ;;
    esac
}

# The still-live wrapper keeps the child's identity in memory even if publishing
# a PID file fails. Never wait for a live or unproven process without a deadline.
cleanup_wrapper_child() {
    wrapper_cleanup_pid=$1
    wrapper_cleanup_birth=$2
    wrapper_cleanup_parent=$3
    if [ -n "$wrapper_cleanup_pid" ] && [ -z "$wrapper_cleanup_birth" ]; then
        if capture_wrapper_child_birth "$wrapper_cleanup_pid" "$wrapper_cleanup_parent" 2>/dev/null; then
            wrapper_cleanup_birth=$WRAPPER_CHILD_BIRTH
        fi
    fi
    if owned_child_is_running "$wrapper_cleanup_pid" "$wrapper_cleanup_birth" "$wrapper_cleanup_parent"; then
        signal_owned_process "$wrapper_cleanup_pid" "$wrapper_cleanup_birth" "$wrapper_cleanup_parent" TERM || :
        signal_owned_process "$wrapper_cleanup_pid" "$wrapper_cleanup_birth" "$wrapper_cleanup_parent" CONT || :
        managed_wait_budget 2
        wrapper_cleanup_checks=$MANAGED_WAIT_BUDGET
        while owned_child_is_running "$wrapper_cleanup_pid" "$wrapper_cleanup_birth" "$wrapper_cleanup_parent" &&
            [ "$wrapper_cleanup_checks" -gt 0 ]; do
            managed_wait_tick || :
            wrapper_cleanup_checks=$((wrapper_cleanup_checks - 1))
        done
        if owned_child_is_running "$wrapper_cleanup_pid" "$wrapper_cleanup_birth" "$wrapper_cleanup_parent"; then
            signal_owned_process "$wrapper_cleanup_pid" "$wrapper_cleanup_birth" "$wrapper_cleanup_parent" KILL || :
        fi
        managed_wait_budget 1
        wrapper_cleanup_checks=$MANAGED_WAIT_BUDGET
        while owned_child_is_running "$wrapper_cleanup_pid" "$wrapper_cleanup_birth" "$wrapper_cleanup_parent" &&
            [ "$wrapper_cleanup_checks" -gt 0 ]; do
            managed_wait_tick || :
            wrapper_cleanup_checks=$((wrapper_cleanup_checks - 1))
        done
    fi
    [ -n "$wrapper_cleanup_pid" ] || return 0
    if owned_child_has_exited "$wrapper_cleanup_pid" "$wrapper_cleanup_birth" "$wrapper_cleanup_parent"; then
        wait "$wrapper_cleanup_pid" 2>/dev/null || :
        return 0
    fi
    launcher_log '%s\n' 'weread: Child cleanup could not confirm an exited owned process; blocking wait was refused.'
    return 1
}

frame_guard_command_matches() {
    if [ "$APP_DIR/weread-frame-guard" -ef "/proc/$1/exe" ] 2>/dev/null; then return 0; fi
    [ -r "/proc/$1/cmdline" ] &&
        tr '\000' '\n' <"/proc/$1/cmdline" |
        grep -F -x -- "$APP_DIR/weread-frame-guard" >/dev/null
}

frame_guard_is_current() {
    [ -n "$FRAME_GUARD_PID" ] && [ -n "$FRAME_GUARD_BIRTH" ] &&
        [ "$FRAME_GUARD_FD_OPEN" -eq 1 ] &&
        owned_child_is_running "$FRAME_GUARD_PID" "$FRAME_GUARD_BIRTH" "$$" &&
        frame_guard_command_matches "$FRAME_GUARD_PID" &&
        [ -n "$FRAME_GUARD_RELAY_PID" ] && [ -n "$FRAME_GUARD_RELAY_BIRTH" ] &&
        owned_child_is_running "$FRAME_GUARD_RELAY_PID" "$FRAME_GUARD_RELAY_BIRTH" "$$" &&
        single_record_matches "$LOCK_DIR/pid" "$$" &&
        single_record_matches "$LOCK_DIR/nonce" "$LAUNCH_TOKEN" || return 1
    process_matches "$FRAME_GUARD_PID" "$FRAME_GUARD_BIRTH" "$$" || return 1
    case "$PROCESS_STATE" in
        T|t|Z|X|x|'') return 1 ;;
    esac
}

frame_guard_ready_matches() {
    [ -f "$LOCK_DIR/frame-guard-ready" ] && [ ! -L "$LOCK_DIR/frame-guard-ready" ] || return 1
    single_record_matches "$LOCK_DIR/frame-guard-ready" "$1:$2:$LAUNCH_TOKEN:$FRAME_GUARD_PID:$FRAME_GUARD_BIRTH"
}

capture_frame_guard_window() {
    frame_guard_is_current || return 1
    [ -f "$LOCK_DIR/frame-guard-window" ] && [ ! -L "$LOCK_DIR/frame-guard-window" ] || return 1
    read_single_record "$LOCK_DIR/frame-guard-window" || return 1
    [ "${#SINGLE_RECORD}" -gt 0 ] && [ "${#SINGLE_RECORD}" -lt 128 ] || return 1
    guard_window_prefix="$LAUNCH_TOKEN:$FRAME_GUARD_PID:$FRAME_GUARD_BIRTH:"
    case "$SINGLE_RECORD" in "$guard_window_prefix"*) guard_window_id=${SINGLE_RECORD#"$guard_window_prefix"} ;; *) return 1 ;; esac
    case "$guard_window_id" in 0x*) ;; *) return 1 ;; esac
    guard_window_hex=${guard_window_id#0x}
    case "$guard_window_hex" in *[!0-9a-f]*|'') return 1 ;; esac
    [ "${#guard_window_hex}" -le 8 ] && [ "$guard_window_hex" != 0 ] || return 1
    FRAME_GUARD_WINDOW=$guard_window_id
}

register_frame_guard_processes() {
    [ -x "$APP_DIR/weread-frame-guard" ] && [ -n "$POWER_OWNER_BIRTH" ] || return 1
    rm -f "$LOCK_DIR/frame-guard-ready" "$LOCK_DIR/frame-guard-ready.pending" "$LOCK_DIR/frame-guard-window" "$LOCK_DIR/frame-guard-window.pending" || return 1
    mkfifo "$LOCK_DIR/frame-guard-commands" || return 1
    mkfifo "$LOCK_DIR/frame-guard-lifetime" || return 1
    { exec 6<>"$LOCK_DIR/frame-guard-commands"; } || return 1
    FRAME_GUARD_FD_OPEN=1
    # Inherit an already open descriptor into both children: neither can be
    # stranded in a FIFO open if this supervisor dies before registration.
    { exec 7<>"$LOCK_DIR/frame-guard-lifetime"; } || return 1
    FRAME_GUARD_LIFETIME_FD_OPEN=1
    FRAME_GUARD_SEQUENCE=0
    "$APP_DIR/weread-frame-guard" --context "$LOCK_DIR" --token "$LAUNCH_TOKEN" \
        --owner "$$" --owner-birth "$POWER_OWNER_BIRTH" --profile "$PROFILE" \
        --command-fd 6 >&7 7>&- 2>"$DATA_DIR/logs/frame-guard-bootstrap.log" </dev/null 3>&- 8>&- &
    FRAME_GUARD_PID=$!
    FRAME_GUARD_BIRTH=''
    capture_wrapper_child_birth "$FRAME_GUARD_PID" "$$" 2>/dev/null || return 1
    FRAME_GUARD_BIRTH=$WRAPPER_CHILD_BIRTH
    # A passive, parent-protected reader reports even an uncatchable helper
    # exit. Redirection opens the read side before closing the inherited anchor.
    "$APP_DIR/weread-frame-guard" --context "$LOCK_DIR" --token "$LAUNCH_TOKEN" \
        --owner "$$" --owner-birth "$POWER_OWNER_BIRTH" --watch-helper "$FRAME_GUARD_PID" \
        --helper-birth "$FRAME_GUARD_BIRTH" --lifetime-fd 0 <"$LOCK_DIR/frame-guard-lifetime" 7>&- 6>&- 3>&- 8>&- >/dev/null 2>"$DATA_DIR/logs/frame-guard-watcher.log" &
    FRAME_GUARD_RELAY_PID=$!
    FRAME_GUARD_RELAY_BIRTH=''
    capture_wrapper_child_birth "$FRAME_GUARD_RELAY_PID" "$$" 2>/dev/null || return 1
    FRAME_GUARD_RELAY_BIRTH=$WRAPPER_CHILD_BIRTH
    { exec 7>&-; } || return 1
    FRAME_GUARD_LIFETIME_FD_OPEN=0
    return 0
}

launch_frame_guard() {
    if [ -n "$FRAME_GUARD_PID" ]; then
        if [ "$FRAME_GUARD_NEEDS_AWAIT" -eq 1 ]; then
            owned_child_is_running "$FRAME_GUARD_PID" "$FRAME_GUARD_BIRTH" "$$"
            return $?
        fi
        FRAME_GUARD_NEEDS_AWAIT=0
        frame_guard_is_current
        return $?
    fi
    begin_owned_registration
    guard_start_status=0
    if register_frame_guard_processes; then
        FRAME_GUARD_NEEDS_AWAIT=1
    else
        guard_start_status=$?
        FRAME_GUARD_NEEDS_AWAIT=0
    fi
    finish_owned_registration
    return "$guard_start_status"
}

await_frame_guard() {
    if [ "$FRAME_GUARD_NEEDS_AWAIT" -eq 0 ]; then
        frame_guard_is_current
        return $?
    fi
    [ -n "$FRAME_GUARD_PID" ] || return 1
    managed_wait_budget 5
    guard_start_checks=$MANAGED_WAIT_BUDGET
    guard_fast_checks=50
    while [ "$guard_start_checks" -gt 0 ]; do
        owned_child_is_running "$FRAME_GUARD_PID" "$FRAME_GUARD_BIRTH" "$$" || return 1
        if [ -f "$LOCK_DIR/frame-guard-ready" ] && frame_guard_command_matches "$FRAME_GUARD_PID"; then
            frame_guard_is_current || return 1
            if frame_guard_ready_matches 0 0; then
                capture_frame_guard_window || return 1
                FRAME_GUARD_NEEDS_AWAIT=0
                return 0
            fi
        fi
        if [ "$guard_fast_checks" -gt 0 ] && [ "$HAS_USLEEP" -eq 1 ]; then
            guard_fast_checks=$((guard_fast_checks - 1))
            if [ $((guard_fast_checks % 5)) -eq 0 ]; then
                guard_start_checks=$((guard_start_checks - 1))
            fi
            usleep 4000 || return 1
        else
            managed_wait_tick || return 1
            guard_start_checks=$((guard_start_checks - 1))
        fi
    done
    launcher_log '%s\n' 'weread: Native frame guard admission was not acknowledged.'
    return 1
}

start_frame_guard() {
    launch_frame_guard && await_frame_guard
}

frame_guard_application_is_frozen() {
    managed_application_is_current && frame_guard_is_current &&
        [ "$DISPLAY_OWNED" -eq 1 ] && [ -z "$WM_STOP_PENDING_IDENTITY" ] || return 1
    process_matches "$APP_CHILD_PID" "$APP_CHILD_BIRTH" "$APP_RUNNER_PID" || return 1
    case "$PROCESS_STATE" in
        T|t) ;; *) return 1 ;;
    esac
    for guard_wm_identity in $PAUSED_WM_IDENTITIES; do
        guard_wm_pid=${guard_wm_identity%%:*}
        guard_wm_birth=${guard_wm_identity#*:}
        read_process_identity "$guard_wm_pid" && [ "$PROCESS_BIRTH" = "$guard_wm_birth" ] || return 1
        case "$PROCESS_STATE" in
            T|t) ;; *) return 1 ;;
        esac
    done
}

request_frame_guard() {
    case "$1" in capture|align) ;; *) return 1 ;; esac
    frame_guard_application_is_frozen || return 1
    [ "$FRAME_GUARD_SEQUENCE" -lt 2147483647 ] || return 1
    FRAME_GUARD_SEQUENCE=$((FRAME_GUARD_SEQUENCE + 1))
    printf '%s:%s:%s:%s:%s:%s:%s\n' "$FRAME_GUARD_SEQUENCE" "$APP_GENERATION" "$LAUNCH_TOKEN" "$APP_CHILD_PID" "$APP_CHILD_BIRTH" "$APP_RUNNER_PID" "$1" >&6 || return 1
    managed_wait_budget 5
    guard_frame_checks=$MANAGED_WAIT_BUDGET
    while [ "$guard_frame_checks" -gt 0 ]; do
        frame_guard_application_is_frozen || return 1
        if frame_guard_ready_matches "$FRAME_GUARD_SEQUENCE" "$APP_GENERATION"; then return 0; fi
        managed_wait_tick || return 1
        guard_frame_checks=$((guard_frame_checks - 1))
    done
    launcher_log '%s\n' 'weread: Native frame guard update was not acknowledged.'
    return 1
}

stop_frame_guard() {
    guard_stop_status=0
    if [ "$FRAME_GUARD_LIFETIME_FD_OPEN" -eq 1 ]; then
        if { exec 7>&-; }; then FRAME_GUARD_LIFETIME_FD_OPEN=0; else guard_stop_status=1; fi
    fi
    if [ -n "$FRAME_GUARD_PID" ]; then
        if cleanup_wrapper_child "$FRAME_GUARD_PID" "$FRAME_GUARD_BIRTH" "$$"; then
            FRAME_GUARD_PID=''
            FRAME_GUARD_BIRTH=''
            FRAME_GUARD_WINDOW=''
            FRAME_GUARD_SEQUENCE=0
            FRAME_GUARD_NEEDS_AWAIT=0
        else
            guard_stop_status=1
        fi
    fi
    if [ -n "$FRAME_GUARD_RELAY_PID" ]; then
        if cleanup_wrapper_child "$FRAME_GUARD_RELAY_PID" "$FRAME_GUARD_RELAY_BIRTH" "$$"; then
            FRAME_GUARD_RELAY_PID=''
            FRAME_GUARD_RELAY_BIRTH=''
        else
            guard_stop_status=1
        fi
    fi
    if [ "$FRAME_GUARD_FD_OPEN" -eq 1 ]; then
        if { exec 6>&-; }; then FRAME_GUARD_FD_OPEN=0; else guard_stop_status=1; fi
    fi
    rm -f "$LOCK_DIR/frame-guard-commands" "$LOCK_DIR/frame-guard-lifetime" "$LOCK_DIR/frame-guard-ready" "$LOCK_DIR/frame-guard-ready.pending" "$LOCK_DIR/frame-guard-window" "$LOCK_DIR/frame-guard-window.pending" || guard_stop_status=1
    return "$guard_stop_status"
}

signal_recorded_child() {
    child_record=$1
    child_signal=$2
    recorded_pid=$(sed -n '1p' "$child_record" 2>/dev/null || :)
    case "$recorded_pid" in
        *[!0-9]*|'') return ;;
    esac
    recorded_parent=$(sed -n 's/^PPid:[[:space:]]*//p' "/proc/$recorded_pid/status" 2>/dev/null || :)
    [ "$recorded_parent" = "$3" ] || return 0
    kill "-$child_signal" "$recorded_pid" 2>/dev/null || :
}

native_theme_supported() {
    case "$PROFILE:$FIRMWARE" in
        scribe:5.19.5|scribe:5.20.1) ;;
        *) return 1 ;;
    esac
    command -v lipc-get-prop >/dev/null 2>&1 &&
        command -v setsid >/dev/null 2>&1 &&
        command -v usleep >/dev/null 2>&1 &&
        command -v pidof >/dev/null 2>&1
}

native_snapshot_group_is_owned() {
    [ -n "$NATIVE_SNAPSHOT_COMMAND_PID" ] && [ -n "$NATIVE_SNAPSHOT_COMMAND_BIRTH" ] || return 1
    process_matches "$NATIVE_SNAPSHOT_COMMAND_PID" "$NATIVE_SNAPSHOT_COMMAND_BIRTH" "$$" || return 1
    [ "$PROCESS_GROUP:$PROCESS_SESSION" = "$NATIVE_SNAPSHOT_COMMAND_PID:$NATIVE_SNAPSHOT_COMMAND_PID" ]
}

stop_startup_snapshot_command() {
    native_snap_stop_status=0
    if native_snapshot_group_is_owned; then
        kill -KILL "-$NATIVE_SNAPSHOT_COMMAND_PID" 2>/dev/null ||
            signal_owned_process "$NATIVE_SNAPSHOT_COMMAND_PID" "$NATIVE_SNAPSHOT_COMMAND_BIRTH" "$$" KILL || :
    fi
    native_snap_reap_checks=10
    native_snap_reap_fast_checks=10
    while native_snapshot_group_is_owned &&
        [ "$native_snap_reap_checks" -gt 0 ]; do
        case "$PROCESS_STATE" in
            Z|X|x|'') break ;;
        esac
        if [ "$native_snap_reap_fast_checks" -gt 0 ]; then
            native_snap_reap_fast_checks=$((native_snap_reap_fast_checks - 1))
            if [ "$native_snap_reap_fast_checks" -eq 0 ]; then
                native_snap_reap_checks=$((native_snap_reap_checks - 1))
            fi
            usleep 2000 || native_snap_stop_status=1
        else
            native_snap_reap_checks=$((native_snap_reap_checks - 1))
            usleep 100000 || native_snap_stop_status=1
        fi
    done
    if [ -n "$NATIVE_SNAPSHOT_COMMAND_PID" ]; then
        if [ ! -d "/proc/$NATIVE_SNAPSHOT_COMMAND_PID" ] ||
            { native_snapshot_group_is_owned &&
              [ "$PROCESS_STATE" = Z ]; }; then
            wait "$NATIVE_SNAPSHOT_COMMAND_PID" 2>/dev/null || :
        fi
    fi
    NATIVE_SNAPSHOT_COMMAND_PID=''
    NATIVE_SNAPSHOT_COMMAND_BIRTH=''
    return "$native_snap_stop_status"
}

start_startup_snapshot_command() {
    NATIVE_SNAPSHOT_EXIT_STATUS=''
    NATIVE_SNAPSHOT_FAILURE=preparation
    NATIVE_SNAPSHOT_OUTPUT_LIMIT=$1
    shift
    case "$NATIVE_SNAPSHOT_OUTPUT_LIMIT" in *[!0-9]*|'') return 1 ;; esac
    [ "$NATIVE_SNAPSHOT_OUTPUT_LIMIT" -gt 0 ] && [ "$NATIVE_SNAPSHOT_OUTPUT_LIMIT" -le "$NATIVE_WINDOW_OUTPUT_LIMIT" ] || return 1
    command -v setsid >/dev/null 2>&1 && command -v usleep >/dev/null 2>&1 || return 1
    if ! rm -f "$LOCK_DIR/native-snapshot-output" "$LOCK_DIR/native-snapshot-done" "$LOCK_DIR/native-snapshot-done.pending" "$LOCK_DIR/native-snapshot-go" "$LOCK_DIR/native-snapshot-go.pending"; then
        return 1
    fi
    NATIVE_SNAPSHOT_COMMAND_SEQUENCE=$((NATIVE_SNAPSHOT_COMMAND_SEQUENCE + 1))
    setsid sh -c '
        completed=$1
        permission=$2
        sequence=$3
        token=$4
        file_blocks=$5
        shift 5
        wrapper_pid=$$
        (
            IFS= read -r watchdog_stat </proc/self/stat || exit 1
            watchdog_pid=${watchdog_stat%% *}
            watchdog_tail=${watchdog_stat##*) }
            set -- $watchdog_tail
            [ "$#" -ge 20 ] && [ "$3:$4" = "$wrapper_pid:$wrapper_pid" ] || exit 1
            shift 19
            watchdog_birth=$1
            sleep 6
            IFS= read -r watchdog_stat </proc/self/stat || exit 1
            [ "${watchdog_stat%% *}" = "$watchdog_pid" ] || exit 1
            watchdog_tail=${watchdog_stat##*) }
            set -- $watchdog_tail
            [ "$#" -ge 20 ] && [ "$3:$4" = "$wrapper_pid:$wrapper_pid" ] || exit 1
            shift 19
            [ "$1" = "$watchdog_birth" ] || exit 1
            kill -KILL "-$wrapper_pid" 2>/dev/null || exit 1
        ) &
        until [ -f "$permission" ] && [ ! -L "$permission" ] && {
            IFS= read -r permission_record &&
                [ "$permission_record" = "$wrapper_pid:$sequence:$token" ] &&
                { permission_tail=""; ! IFS= read -r permission_tail && [ -z "$permission_tail" ]; }
        } <"$permission"; do
            usleep 2000
        done
        if (ulimit -f "$file_blocks" || exit 125; exec "$@"); then
            command_status=0
        else
            command_status=$?
        fi
        printf "%s\n" "$command_status" >"$completed.pending"
        mv -f "$completed.pending" "$completed"
        while :; do sleep 1; done
    ' sh "$LOCK_DIR/native-snapshot-done" "$LOCK_DIR/native-snapshot-go" "$NATIVE_SNAPSHOT_COMMAND_SEQUENCE" "$LAUNCH_TOKEN" "$NATIVE_COMMAND_FILE_BLOCKS" "$@" >"$LOCK_DIR/native-snapshot-output" 2>/dev/null </dev/null 3>&- 6>&- 8>&- &
    NATIVE_SNAPSHOT_COMMAND_PID=$!
    NATIVE_SNAPSHOT_COMMAND_BIRTH=''
    if read_process_identity "$NATIVE_SNAPSHOT_COMMAND_PID"; then
        NATIVE_SNAPSHOT_COMMAND_BIRTH=$PROCESS_BIRTH
    fi
    # Publish permission as soon as the private session leader is verified so
    # the read-only snapshot runs immediately in parallel with frame-guard
    # admission and statusbar takeover.
    snap_release_checks=$NATIVE_THEME_TIMEOUT_TICKS
    snap_release_fast_checks=50
    while [ "$snap_release_checks" -gt 0 ]; do
        if [ -z "$NATIVE_SNAPSHOT_COMMAND_BIRTH" ] &&
            read_process_identity "$NATIVE_SNAPSHOT_COMMAND_PID" && [ "$PROCESS_PARENT" = "$$" ]; then
            NATIVE_SNAPSHOT_COMMAND_BIRTH=$PROCESS_BIRTH
        fi
        if native_snapshot_group_is_owned; then
            if ! printf '%s:%s:%s\n' "$NATIVE_SNAPSHOT_COMMAND_PID" "$NATIVE_SNAPSHOT_COMMAND_SEQUENCE" "$LAUNCH_TOKEN" >"$LOCK_DIR/native-snapshot-go.pending" ||
                ! mv -f "$LOCK_DIR/native-snapshot-go.pending" "$LOCK_DIR/native-snapshot-go"; then
                stop_startup_snapshot_command || :
                return 1
            fi
            return 0
        fi
        if [ "$snap_release_fast_checks" -gt 0 ]; then
            snap_release_fast_checks=$((snap_release_fast_checks - 1))
            if [ "$snap_release_fast_checks" -eq 0 ]; then
                snap_release_checks=$((snap_release_checks - 1))
            fi
            usleep 2000 || break
        else
            snap_release_checks=$((snap_release_checks - 1))
            usleep 100000 || break
        fi
    done
    stop_startup_snapshot_command || :
    return 1
}

await_startup_snapshot_command() {
    native_snap_checks=$NATIVE_THEME_TIMEOUT_TICKS
    native_snap_fast_checks=75
    native_snap_status=1
    NATIVE_SNAPSHOT_FAILURE=unconfirmed
    while [ "$native_snap_checks" -gt 0 ]; do
        if native_snapshot_group_is_owned && [ -r "$LOCK_DIR/native-snapshot-done" ]; then
            native_snap_completed=''
            if read_single_record "$LOCK_DIR/native-snapshot-done"; then native_snap_completed=$SINGLE_RECORD; fi
            case "$native_snap_completed" in
                0) native_snap_status=0; NATIVE_SNAPSHOT_EXIT_STATUS=0; NATIVE_SNAPSHOT_FAILURE='' ;;
                *[!0-9]*|'') NATIVE_SNAPSHOT_FAILURE=invalid-completion ;;
                *)
                    if [ "$native_snap_completed" -le 255 ]; then
                        NATIVE_SNAPSHOT_EXIT_STATUS=$native_snap_completed
                        NATIVE_SNAPSHOT_FAILURE=command-exit
                    else
                        NATIVE_SNAPSHOT_FAILURE=invalid-completion
                    fi
                    ;;
            esac
            break
        fi
        if [ "$native_snap_fast_checks" -gt 0 ]; then
            native_snap_fast_checks=$((native_snap_fast_checks - 1))
            if [ $((native_snap_fast_checks % 25)) -eq 0 ]; then
                native_snap_checks=$((native_snap_checks - 1))
            fi
            usleep 4000
        else
            native_snap_checks=$((native_snap_checks - 1))
            usleep 100000
        fi
    done
    if ! stop_startup_snapshot_command; then
        native_snap_status=1
        NATIVE_SNAPSHOT_EXIT_STATUS=''
        NATIVE_SNAPSHOT_FAILURE=helper-cleanup
    fi
    if [ -n "$NATIVE_SNAPSHOT_EXIT_STATUS" ]; then
        if ! native_snap_size=$(wc -c 2>/dev/null <"$LOCK_DIR/native-snapshot-output"); then
            native_snap_status=1
            NATIVE_SNAPSHOT_FAILURE=output-read
        else
            native_snap_size=${native_snap_size#"${native_snap_size%%[![:space:]]*}"}
            native_snap_size=${native_snap_size%"${native_snap_size##*[![:space:]]}"}
            case "$native_snap_size" in
                *[!0-9]*|'') native_snap_status=1; NATIVE_SNAPSHOT_FAILURE=output-read ;;
                *)
                    if [ "$native_snap_size" -gt "$NATIVE_SNAPSHOT_OUTPUT_LIMIT" ]; then
                        native_snap_status=1
                        NATIVE_SNAPSHOT_FAILURE=output-limit
                    fi
                    ;;
            esac
        fi
    fi
    return "$native_snap_status"
}

native_theme_group_is_owned() {
    # These historically named records belong to the shared bounded command
    # runner used for native snapshots, sleep/wake, and resource restoration.
    [ -n "$NATIVE_THEME_COMMAND_PID" ] && [ -n "$NATIVE_THEME_COMMAND_BIRTH" ] || return 1
    process_matches "$NATIVE_THEME_COMMAND_PID" "$NATIVE_THEME_COMMAND_BIRTH" "$$" || return 1
    [ "$PROCESS_GROUP:$PROCESS_SESSION" = "$NATIVE_THEME_COMMAND_PID:$NATIVE_THEME_COMMAND_PID" ]
}

stop_native_theme_command() {
    native_theme_stop_status=0
    if native_theme_group_is_owned; then
        # The wrapper remains the verified session/group leader until this
        # cleanup, including after the command finishes. Kill the whole
        # private group so a blocked command cannot leave a late writer.
        # An explicit signal already ends option parsing for dash/ash kill;
        # an extra -- is treated as an invalid PID by some shell builtins.
        kill -KILL "-$NATIVE_THEME_COMMAND_PID" 2>/dev/null ||
            signal_owned_process "$NATIVE_THEME_COMMAND_PID" "$NATIVE_THEME_COMMAND_BIRTH" "$$" KILL || :
    fi
    native_theme_reap_checks=10
    native_theme_reap_fast_checks=10
    while native_theme_group_is_owned &&
        [ "$native_theme_reap_checks" -gt 0 ]; do
        case "$PROCESS_STATE" in
            Z|X|x|'') break ;;
        esac
        if [ "$native_theme_reap_fast_checks" -gt 0 ]; then
            native_theme_reap_fast_checks=$((native_theme_reap_fast_checks - 1))
            if [ "$native_theme_reap_fast_checks" -eq 0 ]; then
                native_theme_reap_checks=$((native_theme_reap_checks - 1))
            fi
            usleep 2000 || native_theme_stop_status=1
        else
            native_theme_reap_checks=$((native_theme_reap_checks - 1))
            usleep 100000 || native_theme_stop_status=1
        fi
    done
    if [ -n "$NATIVE_THEME_COMMAND_PID" ]; then
        if [ ! -d "/proc/$NATIVE_THEME_COMMAND_PID" ] ||
            { native_theme_group_is_owned &&
              [ "$PROCESS_STATE" = Z ]; }; then
            wait "$NATIVE_THEME_COMMAND_PID" 2>/dev/null || :
        fi
    fi
    NATIVE_THEME_COMMAND_PID=''
    NATIVE_THEME_COMMAND_BIRTH=''
    NATIVE_THEME_PRESPAWNED=0
    return "$native_theme_stop_status"
}

spawn_native_theme_wrapper() {
    command -v setsid >/dev/null 2>&1 && command -v usleep >/dev/null 2>&1 || return 1
    # This function is also used in conditional callers, which suppress shell
    # errexit. Never launch against stale completion or permission records.
    if ! rm -f "$LOCK_DIR/native-theme-output" "$LOCK_DIR/native-theme-done" "$LOCK_DIR/native-theme-done.pending" "$LOCK_DIR/native-theme-go" "$LOCK_DIR/native-theme-go.pending"; then
        if [ "$CLEANUP_RUNNING" -eq 1 ]; then note_cleanup_failure 'native theme command records'; fi
        return 1
    fi
    NATIVE_THEME_COMMAND_SEQUENCE=$((NATIVE_THEME_COMMAND_SEQUENCE + 1))
    setsid sh -c '
        completed=$1
        permission=$2
        sequence=$3
        token=$4
        file_blocks=$5
        shift 5
        wrapper_pid=$$
        # If the supervisor itself is killed, this private helper group
        # still has a finite lifetime instead of retaining a late IPC writer.
        (
            IFS= read -r watchdog_stat </proc/self/stat || exit 1
            watchdog_pid=${watchdog_stat%% *}
            watchdog_tail=${watchdog_stat##*) }
            set -- $watchdog_tail
            [ "$#" -ge 20 ] && [ "$3:$4" = "$wrapper_pid:$wrapper_pid" ] || exit 1
            shift 19
            watchdog_birth=$1
            sleep 6
            IFS= read -r watchdog_stat </proc/self/stat || exit 1
            [ "${watchdog_stat%% *}" = "$watchdog_pid" ] || exit 1
            watchdog_tail=${watchdog_stat##*) }
            set -- $watchdog_tail
            [ "$#" -ge 20 ] && [ "$3:$4" = "$wrapper_pid:$wrapper_pid" ] || exit 1
            shift 19
            [ "$1" = "$watchdog_birth" ] || exit 1
            # This still-live, same-birth member pins the original private
            # group/session; its numeric group ID cannot have been reused.
            kill -KILL "-$wrapper_pid" 2>/dev/null || exit 1
        ) &
        # No IPC is sent until the parent has verified this session leader.
        # Require the exact PID-bound record and EOF on the same open file.
        until [ -f "$permission" ] && [ ! -L "$permission" ] && {
            IFS= read -r permission_record &&
                [ "$permission_record" = "$wrapper_pid:$sequence:$token" ] &&
                { permission_tail=""; ! IFS= read -r permission_tail && [ -z "$permission_tail" ]; }
        } <"$permission"; do
            usleep 2000
        done
        # Bound capture while the command is running, including a writer that
        # never returns. Keep the small completion records outside this limit.
        # The exact per-query byte quota is checked by the owner before reading.
        if (
            ulimit -f "$file_blocks" || exit 125
            if [ "${1:-}" = --stop-statusbar ]; then
                seen=$2
                output=$3
                status statusbar || exit 1
                IFS= read -r s <"$output" || exit 1
                case "$s" in
                    *start/running*)
                        printf "running\n" >"$seen" || exit 1
                        stop statusbar || exit 3
                        exit 0
                        ;;
                    *stop/waiting*) exit 0 ;;
                    *) exit 2 ;;
                esac
            fi
            exec "$@"
        ); then
            command_status=0
        else
            command_status=$?
        fi
        printf "%s\n" "$command_status" >"$completed.pending"
        mv -f "$completed.pending" "$completed"
        # Retain this private group anchor until its supervisor reaps it.
        while :; do sleep 1; done
    ' sh "$LOCK_DIR/native-theme-done" "$LOCK_DIR/native-theme-go" "$NATIVE_THEME_COMMAND_SEQUENCE" "$LAUNCH_TOKEN" "$NATIVE_COMMAND_FILE_BLOCKS" "$@" >"$LOCK_DIR/native-theme-output" 2>/dev/null </dev/null 3>&- 6>&- 8>&- &
    NATIVE_THEME_COMMAND_PID=$!
    NATIVE_THEME_COMMAND_BIRTH=''
    if read_process_identity "$NATIVE_THEME_COMMAND_PID"; then
        NATIVE_THEME_COMMAND_BIRTH=$PROCESS_BIRTH
    fi
    return 0
}

owned_native_command() {
    NATIVE_COMMAND_EXIT_STATUS=''
    NATIVE_COMMAND_FAILURE=preparation
    native_output_limit=$1
    shift
    case "$native_output_limit" in *[!0-9]*|'')
        if [ "$NATIVE_THEME_PRESPAWNED" -eq 1 ]; then stop_native_theme_command || :; fi
        return 1
        ;;
    esac
    if [ "$native_output_limit" -le 0 ] || [ "$native_output_limit" -gt "$NATIVE_WINDOW_OUTPUT_LIMIT" ]; then
        if [ "$NATIVE_THEME_PRESPAWNED" -eq 1 ]; then stop_native_theme_command || :; fi
        return 1
    fi
    if [ "$NATIVE_THEME_PRESPAWNED" -eq 1 ]; then
        NATIVE_THEME_PRESPAWNED=0
    else
        spawn_native_theme_wrapper "$@" || return 1
    fi
    native_theme_checks=$NATIVE_THEME_TIMEOUT_TICKS
    native_theme_fast_checks=75
    native_theme_status=1
    NATIVE_COMMAND_FAILURE=unconfirmed
    native_theme_released=0
    while [ "$native_theme_checks" -gt 0 ]; do
        if [ -z "$NATIVE_THEME_COMMAND_BIRTH" ] &&
            read_process_identity "$NATIVE_THEME_COMMAND_PID" && [ "$PROCESS_PARENT" = "$$" ]; then
            NATIVE_THEME_COMMAND_BIRTH=$PROCESS_BIRTH
        fi
        if native_theme_group_is_owned; then
            if [ "$native_theme_released" -eq 0 ]; then
                if ! printf '%s:%s:%s\n' "$NATIVE_THEME_COMMAND_PID" "$NATIVE_THEME_COMMAND_SEQUENCE" "$LAUNCH_TOKEN" >"$LOCK_DIR/native-theme-go.pending" ||
                    ! mv -f "$LOCK_DIR/native-theme-go.pending" "$LOCK_DIR/native-theme-go"; then
                    if [ "$CLEANUP_RUNNING" -eq 1 ]; then note_cleanup_failure 'native theme permission publication'; fi
                    stop_native_theme_command || :
                    return 1
                fi
                native_theme_released=1
                if [ "$TAKE_SNAPSHOT_DEFERRED_FINISH" -eq 1 ]; then
                    TAKE_SNAPSHOT_DEFERRED_FINISH=0
                    if finish_startup_snapshot; then
                        TAKE_SNAPSHOT_DEFERRED_STATUS=0
                    else
                        TAKE_SNAPSHOT_DEFERRED_STATUS=$?
                    fi
                fi
            fi
            if [ -r "$LOCK_DIR/native-theme-done" ]; then
                native_completed_status=''
                if read_single_record "$LOCK_DIR/native-theme-done"; then native_completed_status=$SINGLE_RECORD; fi
                case "$native_completed_status" in
                    0) native_theme_status=0; NATIVE_COMMAND_EXIT_STATUS=0; NATIVE_COMMAND_FAILURE='' ;;
                    *[!0-9]*|'') NATIVE_COMMAND_FAILURE=invalid-completion ;;
                    *)
                        if [ "$native_completed_status" -le 255 ]; then
                            NATIVE_COMMAND_EXIT_STATUS=$native_completed_status
                            NATIVE_COMMAND_FAILURE=command-exit
                        else
                            NATIVE_COMMAND_FAILURE=invalid-completion
                        fi
                        ;;
                esac
                break
            fi
        fi
        if [ "$native_theme_fast_checks" -gt 0 ]; then
            native_theme_fast_checks=$((native_theme_fast_checks - 1))
            # Seventy-five 4 ms polls consume the first three 100 ms timeout ticks,
            # avoiding 100 ms quantization delays on normal native queries.
            if [ $((native_theme_fast_checks % 25)) -eq 0 ]; then
                native_theme_checks=$((native_theme_checks - 1))
            fi
            usleep 4000
        else
            native_theme_checks=$((native_theme_checks - 1))
            usleep 100000
        fi
    done
    if ! stop_native_theme_command; then
        native_theme_status=1
        NATIVE_COMMAND_EXIT_STATUS=''
        NATIVE_COMMAND_FAILURE=helper-cleanup
        if [ "$CLEANUP_RUNNING" -eq 1 ]; then note_cleanup_failure 'native theme command helper'; fi
    fi
    if [ -n "$NATIVE_COMMAND_EXIT_STATUS" ]; then
        if ! native_output_size=$(wc -c 2>/dev/null <"$LOCK_DIR/native-theme-output"); then
            native_theme_status=1
            NATIVE_COMMAND_EXIT_STATUS=''
            NATIVE_COMMAND_FAILURE=output-read
        else
            native_output_size=${native_output_size#"${native_output_size%%[![:space:]]*}"}
            native_output_size=${native_output_size%"${native_output_size##*[![:space:]]}"}
            case "$native_output_size" in
                *[!0-9]*|'') native_theme_status=1; NATIVE_COMMAND_EXIT_STATUS=''; NATIVE_COMMAND_FAILURE=output-size ;;
                *)
                    if [ "$native_output_size" -gt "$native_output_limit" ]; then
                        native_theme_status=1
                        NATIVE_COMMAND_EXIT_STATUS=''
                        NATIVE_COMMAND_FAILURE=output-limit
                    fi
                    ;;
            esac
        fi
    fi
    return "$native_theme_status"
}

log_native_command_failure() {
    # Callers supply a fixed step name; paths, tokens and native output remain
    # private. A missing completion is distinct from a proven command exit.
    launcher_log 'weread: Native step failed step=%s exit=%s reason=%s.\n' \
        "$1" "${NATIVE_COMMAND_EXIT_STATUS:-unconfirmed}" "${NATIVE_COMMAND_FAILURE:-unknown}"
}

native_theme_command() {
    owned_native_command "$NATIVE_QUERY_OUTPUT_LIMIT" "$@"
}

query_native_property() {
    NATIVE_PROPERTY_VALUE=''
    # Invoke the owned helper in the supervisor, never a command substitution:
    # signal/EXIT cleanup must retain its live PID, birth, and group identity.
    native_theme_command lipc-get-prop -s "$1" "$2" || return 1
    NATIVE_PROPERTY_VALUE=$(cat "$LOCK_DIR/native-theme-output" 3>&-) || return 1
}

configure_cover_sleep_fallback() {
    # Query the framework once while it is running. Keeping powerd enabled is
    # independent of who supplies its screen-saver image.
    COVER_SLEEP_SUPPORTED=0
    if query_native_property com.lab126.blanket load; then
        case "$NATIVE_PROPERTY_VALUE" in
            ''|*ad_screensaver*) return 0 ;;
        esac
        case "$NATIVE_PROPERTY_VALUE" in
            *[![:space:]]*) ;;
            *) return 0 ;;
        esac
        COVER_SLEEP_SUPPORTED=1
    fi
    return 0
}

configure_cover_sleep() {
    COVER_SLEEP_SUPPORTED=0
    COVER_SLEEP_DEFERRED=0
    if [ -x "$APP_DIR/weread-native-query" ]; then
        COVER_SLEEP_DEFERRED=1
        return 0
    fi
    configure_cover_sleep_fallback
}

cover_sleep_can_own_display() {
    [ "$COVER_SLEEP_SUPPORTED" -eq 1 ] && [ "$DISPLAY_OWNED" -eq 1 ] &&
        [ -n "$PAUSED_WM_IDENTITIES" ] && [ -z "$WM_STOP_PENDING_IDENTITY" ] || return 1
    # Never remove a passcode or draw over the native lock. Recheck the file at
    # every transition rather than treating startup permission as permanent.
    [ ! -e /var/local/system/userpasswdenabled ] &&
        [ ! -L /var/local/system/userpasswdenabled ] || return 1
    for cover_wm_identity in $PAUSED_WM_IDENTITIES; do
        cover_wm_pid=${cover_wm_identity%%:*}
        cover_wm_birth=${cover_wm_identity#*:}
        [ "$(process_birth "$cover_wm_pid" 2>/dev/null || :)" = "$cover_wm_birth" ] || return 1
        case "$(sed -n 's/^State:[[:space:]]*//p' "/proc/$cover_wm_pid/status" 2>/dev/null || :)" in
            T*|t*) ;;
            *) return 1 ;;
        esac
    done
}

query_native_processes() {
    NATIVE_PROCESS_IDS=''
    if owned_native_command "$NATIVE_QUERY_OUTPUT_LIMIT" pidof "$@"; then
        NATIVE_PROCESS_IDS=$(cat "$LOCK_DIR/native-theme-output" 3>&-) || return 1
        return 0
    fi
    # pidof's confirmed exit 1 with no bytes is a legitimate empty snapshot.
    # A timeout, failed retirement, or invalid output never publishes exit 1.
    [ "$NATIVE_COMMAND_EXIT_STATUS" = 1 ] && [ ! -s "$LOCK_DIR/native-theme-output" ]
}

capture_native_epdc_mode() {
    NATIVE_EPDC_MODE=''
    NATIVE_PORTRAIT_CALIBRATION=''
    NATIVE_WM_QUERY_OK=0
    NATIVE_WM_PIDS=''
    native_theme_supported || return 0
    native_theme_running_wm=0
    if ! query_native_processes awesome; then
        launcher_log '%s\n' 'weread: Native display mode snapshot is unavailable because the process query failed.'
        return 0
    fi
    NATIVE_WM_QUERY_OK=1
    NATIVE_WM_PIDS=$NATIVE_PROCESS_IDS
    for native_theme_wm in $NATIVE_PROCESS_IDS; do
        case "$native_theme_wm" in *[!0-9]*|'') continue ;; esac
        case "$(sed -n 's/^State:[[:space:]]*//p' "/proc/$native_theme_wm/status" 2>/dev/null || :)" in
            T*|t*)
                launcher_log '%s\n' 'weread: Native display mode snapshot is unavailable because awesome was already stopped.'
                return 0
                ;;
            Z*|X*|'') ;;
            *) native_theme_running_wm=1 ;;
        esac
    done
    if [ "$native_theme_running_wm" -ne 1 ]; then
        launcher_log '%s\n' 'weread: Native display mode snapshot is unavailable because no running awesome was observed.'
        return 0
    fi
    if native_theme_command lipc-get-prop -s com.lab126.winmgr epdcMode; then
        case "$(cat "$LOCK_DIR/native-theme-output" 2>/dev/null || :)" in
            Y8|Y8INV)
                NATIVE_EPDC_MODE=$(cat "$LOCK_DIR/native-theme-output")
                ;;
            *) launcher_log '%s\n' 'weread: Native display mode snapshot returned an unknown mode; no mode is published.' ;;
        esac
    else
        launcher_log '%s\n' 'weread: Native display mode snapshot read did not complete; no mode is published.'
    fi
    capture_native_portrait_calibration
}

capture_native_portrait_calibration() {
    NATIVE_PORTRAIT_CALIBRATION=''
    native_portrait_helper_complete=0
    if [ -x "$APP_DIR/weread-native-query" ]; then
        if native_theme_command "$APP_DIR/weread-native-query" --calibrate-portrait --device "$PROFILE"; then
            native_portrait_helper_complete=1
        elif [ "${NATIVE_COMMAND_EXIT_STATUS:-}" != 69 ] || [ "${NATIVE_COMMAND_FAILURE:-}" != command-exit ]; then
            # A connected or unconfirmed query cannot be mixed with a legacy sample.
            launcher_log '%s\n' 'weread: Native portrait helper did not confirm a complete sample; keeping fixed orientation.'
            return 0
        fi
    fi
    # The caller has confirmed a running native window manager and has not
    # stopped it yet. Pair direction and read-only GETVAR in one owned group,
    # with repeated observations and an active-power check on both sides.
    # A rejected optional calibration preserves the existing fixed mapping.
    if [ "$native_portrait_helper_complete" -eq 0 ] && ! native_theme_command sh -c '
        status_file=$1
        application=$2
        profile=$3
        bounded_value() {
            rm -f "$status_file" "$status_file.pending" || return 1
            snapshot_hex=$(
                (
                    if "$@"; then step_status=0; else step_status=$?; fi
                    printf "%s\n" "$step_status" >"$status_file.pending" || exit 1
                    mv -f "$status_file.pending" "$status_file" || exit 1
                ) | dd bs=1 count=129 2>/dev/null | od -An -v -tx1 | tr -d " \n"
            ) || return 1
            IFS= read -r step_status <"$status_file" || return 1
            [ "$step_status" = 0 ] && [ "${#snapshot_hex}" -gt 0 ] && [ "${#snapshot_hex}" -le 256 ]
        }
        portrait_metadata() {
            case "$snapshot_hex" in
                4155544f3a3[0-3]0a) portrait_kind=AUTO; portrait_rotation_hex=${snapshot_hex#4155544f3a} ;;
                46495845443a3[0-3]0a) portrait_kind=FIXED; portrait_rotation_hex=${snapshot_hex#46495845443a} ;;
                *) return 1 ;;
            esac
            case "$portrait_rotation_hex" in
                300a) portrait_rotation=0 ;;
                310a) portrait_rotation=1 ;;
                320a) portrait_rotation=2 ;;
                330a) portrait_rotation=3 ;;
                *) return 1 ;;
            esac
        }
        portrait_direction() {
            case "$snapshot_hex" in
                55|550a) portrait_orientation=U ;;
                44|440a) portrait_orientation=D ;;
                4c|4c0a) [ "$profile" = scribe ] || return 1; portrait_orientation=U ;;
                52|520a) [ "$profile" = scribe ] || return 1; portrait_orientation=D ;;
                *) return 1 ;;
            esac
        }
        power_is_active() {
            case "$snapshot_hex" in 616374697665|6163746976650a) return 0 ;; esac
            return 1
        }
        bounded_value lipc-get-prop -s com.lab126.powerd state || exit 1
        power_is_active || exit 1
        bounded_value "$application" --kindle --probe-native-portrait-framebuffer --device "$profile" || exit 1
        portrait_metadata || exit 1
        first_metadata=$snapshot_hex
        if [ "$portrait_kind" = AUTO ]; then
            bounded_value lipc-get-prop com.lab126.winmgr accelerometer || exit 1
            portrait_direction || exit 1
            first_orientation=$portrait_orientation
        else
            portrait_orientation=FIXED
        fi
        bounded_value "$application" --kindle --probe-native-portrait-framebuffer --device "$profile" || exit 1
        [ "$snapshot_hex" = "$first_metadata" ] || exit 1
        if [ "$portrait_kind" = AUTO ]; then
            bounded_value lipc-get-prop com.lab126.winmgr accelerometer || exit 1
            portrait_direction || exit 1
            [ "$portrait_orientation" = "$first_orientation" ] || exit 1
        fi
        bounded_value lipc-get-prop -s com.lab126.powerd state || exit 1
        power_is_active || exit 1
        printf "%s:%s\n" "$portrait_orientation" "$portrait_rotation" || exit 1
    ' sh "$LOCK_DIR/native-portrait-step" "$APP_DIR/weread" "$PROFILE"; then
        launcher_log '%s\n' 'weread: Native portrait calibration is unavailable; keeping fixed orientation.'
        return 0
    fi
    native_portrait_hex=$(od -An -v -tx1 "$LOCK_DIR/native-theme-output" | tr -d ' \n') || return 0
    case "$native_portrait_hex" in
        553a3[0-3]0a) native_portrait_direction=U; native_portrait_rotation_hex=${native_portrait_hex#553a} ;;
        443a3[0-3]0a) native_portrait_direction=D; native_portrait_rotation_hex=${native_portrait_hex#443a} ;;
        46495845443a3[0-3]0a) native_portrait_direction=FIXED; native_portrait_rotation_hex=${native_portrait_hex#46495845443a} ;;
        *) return 0 ;;
    esac
    case "$native_portrait_rotation_hex" in
        300a) native_portrait_rotation=0 ;;
        310a) native_portrait_rotation=1 ;;
        320a) native_portrait_rotation=2 ;;
        330a) native_portrait_rotation=3 ;;
        *) return 0 ;;
    esac
    NATIVE_PORTRAIT_CALIBRATION="$native_portrait_direction:$native_portrait_rotation"
    return 0
}

publish_native_portrait_calibration() {
    if ! rm -f "$LOCK_DIR/$1" "$LOCK_DIR/$1.pending"; then return 1; fi
    case "$NATIVE_PORTRAIT_CALIBRATION" in U:[0-3]|D:[0-3]|FIXED:[0-3]) ;; *) return 0 ;; esac
    if [ "$1" = managed-native-portrait-calibration ]; then
        printf '%s:%s:%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" "$MANAGED_SLEEP_CYCLE" "$NATIVE_PORTRAIT_CALIBRATION" >"$LOCK_DIR/$1.pending" || return 1
    else
        printf '%s:%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" "$NATIVE_PORTRAIT_CALIBRATION" >"$LOCK_DIR/$1.pending" || return 1
    fi
    mv -f "$LOCK_DIR/$1.pending" "$LOCK_DIR/$1"
}

publish_native_epdc_mode() {
    rm -f "$LOCK_DIR/$1" "$LOCK_DIR/$1.pending"
    case "$NATIVE_EPDC_MODE" in Y8|Y8INV) ;; *) return 0 ;; esac
    if [ "$1" = managed-native-epdc-mode ]; then
        printf '%s:%s:%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" "$MANAGED_SLEEP_CYCLE" "$NATIVE_EPDC_MODE" >"$LOCK_DIR/$1.pending"
    else
        printf '%s:%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" "$NATIVE_EPDC_MODE" >"$LOCK_DIR/$1.pending"
    fi
    mv -f "$LOCK_DIR/$1.pending" "$LOCK_DIR/$1"
}

release_display() {
    display_release_status=0
    case "${1:-native}" in
        retain-frame) frame_guard_is_current || return 1 ;;
        native) stop_frame_guard || display_release_status=1 ;;
        *) return 1 ;;
    esac
    # A failed stop request may have reached Upstart before its caller timed out.
    # Restore its observed running baseline without claiming App ownership.
    [ "$DISPLAY_OWNED" -eq 1 ] || [ "$STATUSBAR_RESTORE_REQUIRED" -eq 1 ] ||
        [ "$STATUSBAR_STOPPED" -eq 1 ] || [ -n "$PAUSED_WM_IDENTITIES" ] ||
        [ -n "$WM_STOP_PENDING_IDENTITY" ] || return "$display_release_status"
    restore_wm_identities=$PAUSED_WM_IDENTITIES
    if [ -n "$WM_STOP_PENDING_IDENTITY" ]; then
        case " $restore_wm_identities " in
            *" $WM_STOP_PENDING_IDENTITY "*) ;;
            *) restore_wm_identities="$restore_wm_identities $WM_STOP_PENDING_IDENTITY" ;;
        esac
    fi
    remaining_wm_identities=''
    remaining_pending_wm_identity=''
    for wm_identity in $restore_wm_identities; do
        wm_pid=${wm_identity%%:*}
        wm_birth=${wm_identity#*:}
        if [ "$(process_birth "$wm_pid" 2>/dev/null || :)" != "$wm_birth" ]; then
            launcher_log '%s\n' 'weread: Native step failed step=window-manager-identity; the captured identity is no longer current.'
            display_release_status=1
            case " $PAUSED_WM_IDENTITIES " in
                *" $wm_identity "*) remaining_wm_identities="$remaining_wm_identities $wm_identity" ;;
            esac
            if [ "$wm_identity" = "$WM_STOP_PENDING_IDENTITY" ]; then
                remaining_pending_wm_identity=$wm_identity
            fi
        elif kill -CONT "$wm_pid" 2>/dev/null; then
            :
        else
            wm_resume_exit=$?
            launcher_log 'weread: Native step failed step=window-manager-continue exit=%s.\n' "$wm_resume_exit"
            display_release_status=1
            case " $PAUSED_WM_IDENTITIES " in
                *" $wm_identity "*) remaining_wm_identities="$remaining_wm_identities $wm_identity" ;;
            esac
            if [ "$wm_identity" = "$WM_STOP_PENDING_IDENTITY" ]; then
                remaining_pending_wm_identity=$wm_identity
            fi
        fi
    done
    PAUSED_WM_IDENTITIES=$remaining_wm_identities
    WM_STOP_PENDING_IDENTITY=$remaining_pending_wm_identity
    if [ "$STATUSBAR_STOPPED" -eq 1 ] || [ "$STATUSBAR_RESTORE_REQUIRED" -eq 1 ]; then
        if owned_native_command "$NATIVE_QUERY_OUTPUT_LIMIT" start statusbar; then
            STATUSBAR_STOPPED=0
            STATUSBAR_RESTORE_REQUIRED=0
        else
            log_native_command_failure statusbar-start
            display_release_status=1
        fi
    fi
    if command -v xrefresh >/dev/null 2>&1; then
        if ! owned_native_command "$NATIVE_QUERY_OUTPUT_LIMIT" xrefresh; then
            log_native_command_failure native-redraw
            display_release_status=1
        fi
    fi
    if [ "$display_release_status" -eq 0 ]; then DISPLAY_OWNED=0; fi
    return "$display_release_status"
}

read_stoppable_wm_identity() {
    read_process_identity "$1" || return 1
    case "$PROCESS_STATE" in R|S|D|I) ;; *) return 1 ;; esac
}

start_startup_snapshot() {
    # Begin the read-only native startup snapshot in parallel with frame-guard
    # admission and statusbar takeover. Returns 0 when launched, 2 when the
    # helper is unavailable so legacy queries may run, and 1 on failure.
    SNAPSHOT_WM_PIDS=''
    SNAPSHOT_COVER_SLEEP=''
    SNAPSHOT_WITH_COVER=$1
    SNAPSHOT_WITH_THEME=0
    [ -x "$APP_DIR/weread-native-query" ] || return 2
    command -v setsid >/dev/null 2>&1 && command -v usleep >/dev/null 2>&1 || return 2
    if native_theme_supported; then SNAPSHOT_WITH_THEME=1; fi
    set -- "$APP_DIR/weread-native-query" --startup-snapshot --device "$PROFILE"
    if [ "$SNAPSHOT_WITH_COVER" -eq 1 ]; then set -- "$@" --with-cover-sleep; fi
    if [ "$SNAPSHOT_WITH_THEME" -eq 1 ]; then set -- "$@" --with-native-theme; fi
    start_startup_snapshot_command "$NATIVE_QUERY_OUTPUT_LIMIT" "$@"
}

finish_startup_snapshot() {
    if ! await_startup_snapshot_command; then
        if [ "${NATIVE_SNAPSHOT_FAILURE:-}" = command-exit ] &&
            { [ "${NATIVE_SNAPSHOT_EXIT_STATUS:-}" = 64 ] || [ "${NATIVE_SNAPSHOT_EXIT_STATUS:-}" = 69 ]; }; then
            return 2
        fi
        return 1
    fi
    snap_with_cover=$SNAPSHOT_WITH_COVER
    snap_with_theme=$SNAPSHOT_WITH_THEME
    snap_wm_state=''
    snap_wm_pids=''
    snap_cover=''
    snap_epdc=''
    snap_portrait=''
    snap_lines=0
    while IFS= read -r snap_line || [ -n "$snap_line" ]; do
        snap_lines=$((snap_lines + 1))
        case "$snap_lines:$snap_line" in
            1:wm_state=*) snap_wm_state=${snap_line#wm_state=} ;;
            2:wm_pids=*) snap_wm_pids=${snap_line#wm_pids=} ;;
            3:cover_sleep=*) snap_cover=${snap_line#cover_sleep=} ;;
            4:epdc=*) snap_epdc=${snap_line#epdc=} ;;
            5:portrait=*) snap_portrait=${snap_line#portrait=} ;;
            *) return 1 ;;
        esac
    done <"$LOCK_DIR/native-snapshot-output"
    [ "$snap_lines" -eq 5 ] || return 1
    case "$snap_wm_state" in
        running|stopped|none) ;;
        *) return 1 ;;
    esac
    if [ "$snap_wm_pids" = none ]; then
        SNAPSHOT_WM_PIDS=''
    else
        for snap_pid in $snap_wm_pids; do
            case "$snap_pid" in *[!0-9]*|''|0) return 1 ;; esac
        done
        SNAPSHOT_WM_PIDS=$snap_wm_pids
    fi
    if [ "$snap_with_cover" -eq 1 ]; then
        case "$snap_cover" in
            0|1) SNAPSHOT_COVER_SLEEP=$snap_cover ;;
            *) return 1 ;;
        esac
    else
        [ "$snap_cover" = skipped ] || return 1
    fi
    NATIVE_EPDC_MODE=''
    NATIVE_PORTRAIT_CALIBRATION=''
    if [ "$snap_with_theme" -eq 1 ]; then
        case "$snap_wm_state" in
            stopped)
                launcher_log '%s\n' 'weread: Native display mode snapshot is unavailable because awesome was already stopped.'
                ;;
            none)
                launcher_log '%s\n' 'weread: Native display mode snapshot is unavailable because no running awesome was observed.'
                ;;
            running)
                case "$snap_epdc" in
                    Y8|Y8INV) NATIVE_EPDC_MODE=$snap_epdc ;;
                    unknown)
                        launcher_log '%s\n' 'weread: Native display mode snapshot returned an unknown mode; no mode is published.'
                        ;;
                    *)
                        launcher_log '%s\n' 'weread: Native display mode snapshot read did not complete; no mode is published.'
                        ;;
                esac
                case "$snap_portrait" in
                    U:[0-3]|D:[0-3]|FIXED:[0-3])
                        NATIVE_PORTRAIT_CALIBRATION=$snap_portrait
                        ;;
                    *)
                        launcher_log '%s\n' 'weread: Native portrait helper did not confirm a complete sample; keeping fixed orientation.'
                        ;;
                esac
                ;;
        esac
    fi
    return 0
}

take_display() {
    [ -z "$WM_STOP_PENDING_IDENTITY" ] || return 1
    take_is_startup=$COVER_SLEEP_DEFERRED
    COVER_SLEEP_DEFERRED=0
    # Start frame guard and the read-only native startup snapshot together so
    # X11 guard admission and statusbar takeover overlap the LIPC snapshot.
    # Frame-guard admission is still awaited before mutating native services,
    # and the snapshot finishes before awesome (winmgr) is paused.
    launch_frame_guard || return 1

    take_wm_pids=''
    take_snapshot_status=0
    take_snapshot_running=0
    if [ "$STARTUP_SNAPSHOT_EARLY" -eq 1 ]; then
        STARTUP_SNAPSHOT_EARLY=0
        take_snapshot_running=1
    elif start_startup_snapshot "$take_is_startup"; then
        take_snapshot_running=1
    else
        take_snapshot_status=$?
    fi

    take_has_statusbar=0
    if command -v status >/dev/null 2>&1 && command -v stop >/dev/null 2>&1 && command -v start >/dev/null 2>&1; then
        take_has_statusbar=1
        # Pre-spawn the isolated setsid wrapper while awaiting frame-guard
        # admission; no native command runs until native-theme-go is published.
        if rm -f "$LOCK_DIR/native-statusbar-seen" 2>/dev/null &&
            spawn_native_theme_wrapper --stop-statusbar "$LOCK_DIR/native-statusbar-seen" "$LOCK_DIR/native-theme-output"; then
            NATIVE_THEME_PRESPAWNED=1
        fi
    fi

    if ! await_frame_guard; then
        if [ "$NATIVE_THEME_PRESPAWNED" -eq 1 ]; then stop_native_theme_command || :; fi
        if [ "$take_snapshot_running" -eq 1 ]; then stop_startup_snapshot_command || :; fi
        return 1
    fi

    TAKE_SNAPSHOT_DEFERRED_FINISH=0
    TAKE_SNAPSHOT_DEFERRED_STATUS=''
    if [ "$take_snapshot_running" -eq 1 ] && [ -r "$LOCK_DIR/native-snapshot-done" ]; then
        if [ "$take_has_statusbar" -eq 1 ] && read_single_record "$LOCK_DIR/native-snapshot-done" && [ "$SINGLE_RECORD" = 0 ]; then
            # Snapshot succeeded cleanly; defer its reap/parse into statusbar
            # stop so both overlap instead of blocking statusbar release.
            TAKE_SNAPSHOT_DEFERRED_FINISH=1
        else
            if [ "$NATIVE_THEME_PRESPAWNED" -eq 1 ]; then stop_native_theme_command || :; fi
            if finish_startup_snapshot; then
                take_snapshot_status=0
            else
                take_snapshot_status=$?
            fi
            take_snapshot_running=0
        fi
    fi

    if [ "$take_snapshot_running" -eq 0 ] && [ "$take_snapshot_status" -ne 0 ]; then
        if [ "$NATIVE_THEME_PRESPAWNED" -eq 1 ]; then stop_native_theme_command || :; fi
        if [ "$take_snapshot_status" -eq 2 ]; then
            if [ "$take_is_startup" -eq 1 ]; then
                configure_cover_sleep_fallback
            fi
            # winmgr is hosted by awesome, so query it only before this takeover.
            capture_native_epdc_mode
            if [ "$NATIVE_WM_QUERY_OK" -eq 1 ]; then
                take_wm_pids=$NATIVE_WM_PIDS
            elif command -v pidof >/dev/null 2>&1; then
                if ! query_native_processes awesome; then
                    launcher_log '%s\n' 'weread: Display preparation failed because the process query is unavailable.'
                    return 1
                fi
                take_wm_pids=$NATIVE_PROCESS_IDS
            fi
            take_snapshot_status=3
        else
            launcher_log '%s\n' 'weread: Display preparation failed because the startup snapshot is unavailable.'
            return 1
        fi
    fi

    if [ "$take_has_statusbar" -eq 1 ]; then
        if [ "$NATIVE_THEME_PRESPAWNED" -eq 0 ]; then
            if ! rm -f "$LOCK_DIR/native-statusbar-seen"; then
                TAKE_SNAPSHOT_DEFERRED_FINISH=0
                if [ "$take_snapshot_running" -eq 1 ]; then stop_startup_snapshot_command || :; fi
                return 1
            fi
        fi
        take_sb_status=0
        if owned_native_command "$NATIVE_QUERY_OUTPUT_LIMIT" --stop-statusbar "$LOCK_DIR/native-statusbar-seen" "$LOCK_DIR/native-theme-output"; then
            take_sb_status=0
        else
            take_sb_status=$?
        fi
        TAKE_SNAPSHOT_DEFERRED_FINISH=0
        if [ -n "$TAKE_SNAPSHOT_DEFERRED_STATUS" ]; then
            take_snapshot_status=$TAKE_SNAPSHOT_DEFERRED_STATUS
            TAKE_SNAPSHOT_DEFERRED_STATUS=''
            take_snapshot_running=0
        fi
        if single_record_matches "$LOCK_DIR/native-statusbar-seen" running; then
            STATUSBAR_RESTORE_REQUIRED=1
        fi
        rm -f "$LOCK_DIR/native-statusbar-seen" || :
        if [ "$take_sb_status" -eq 0 ]; then
            if [ "$STATUSBAR_RESTORE_REQUIRED" -eq 1 ]; then
                STATUSBAR_STOPPED=1
            fi
        else
            if [ "$take_snapshot_running" -eq 1 ]; then stop_startup_snapshot_command || :; fi
            if [ "$STATUSBAR_RESTORE_REQUIRED" -eq 1 ]; then
                launcher_log '%s\n' 'weread: Display preparation failed because statusbar stop was not confirmed.'
            elif [ "${NATIVE_COMMAND_FAILURE:-}" = command-exit ] && [ "${NATIVE_COMMAND_EXIT_STATUS:-}" = 2 ]; then
                launcher_log '%s\n' 'weread: Display preparation failed because statusbar state is unknown.'
            else
                launcher_log '%s\n' 'weread: Display preparation failed because statusbar state is unavailable.'
            fi
            return 1
        fi
    fi

    if [ "$take_snapshot_running" -eq 1 ]; then
        if finish_startup_snapshot; then
            take_snapshot_status=0
        else
            take_snapshot_status=$?
        fi
    fi
    if [ "$take_snapshot_status" -eq 0 ]; then
        if [ "$take_is_startup" -eq 1 ]; then
            COVER_SLEEP_SUPPORTED=$SNAPSHOT_COVER_SLEEP
        fi
        take_wm_pids=$SNAPSHOT_WM_PIDS
    elif [ "$take_snapshot_status" -eq 2 ]; then
        if [ "$take_is_startup" -eq 1 ]; then
            configure_cover_sleep_fallback
        fi
        # winmgr is hosted by awesome, so query it only before this takeover.
        capture_native_epdc_mode
        if [ "$NATIVE_WM_QUERY_OK" -eq 1 ]; then
            take_wm_pids=$NATIVE_WM_PIDS
        elif command -v pidof >/dev/null 2>&1; then
            if ! query_native_processes awesome; then
                launcher_log '%s\n' 'weread: Display preparation failed because the process query is unavailable.'
                return 1
            fi
            take_wm_pids=$NATIVE_PROCESS_IDS
        fi
    elif [ "$take_snapshot_status" -ne 3 ]; then
        launcher_log '%s\n' 'weread: Display preparation failed because the startup snapshot is unavailable.'
        return 1
    fi

    for wm_pid in $take_wm_pids; do
        # A previously stopped process must remain stopped after exit.
        read_stoppable_wm_identity "$wm_pid" || continue
        wm_birth=$PROCESS_BIRTH
        # Record the original running identity before STOP can make EXIT cleanup
        # responsible for continuing it, even before App ownership is acquired.
        WM_STOP_PENDING_IDENTITY="$wm_pid:$wm_birth"
        if read_stoppable_wm_identity "$wm_pid" && [ "$PROCESS_BIRTH" = "$wm_birth" ] &&
            kill -STOP "$wm_pid" 2>/dev/null; then
            case " $PAUSED_WM_IDENTITIES " in
                *" $WM_STOP_PENDING_IDENTITY "*) ;;
                *) PAUSED_WM_IDENTITIES="$PAUSED_WM_IDENTITIES $WM_STOP_PENDING_IDENTITY" ;;
            esac
            # The list owns the obligation before the pending slot is cleared.
            WM_STOP_PENDING_IDENTITY=''
        else
            WM_STOP_PENDING_IDENTITY=''
            launcher_log '%s\n' 'weread: Display preparation failed because window manager stop was not confirmed.'
            return 1
        fi
    done
    DISPLAY_OWNED=1
    return 0
}

native_theme_power_epoch_is_current() {
    # The observer publishes SS/USB epochs before relaying FIFO events. Real
    # resident wake must reject an event that Main has not consumed yet.
    owned_child_is_running "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" &&
        owned_child_is_running "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" "$EVENT_SOURCE_PID" || return 1
    single_record_matches "$LOCK_DIR/native-theme-power-epoch" "$LAUNCH_TOKEN:$SLEEP_GENERATION"
}

latch_native_theme_interrupt() {
    printf '%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" >"$LOCK_DIR/native-theme-interrupt.pending" &&
        mv -f "$LOCK_DIR/native-theme-interrupt.pending" "$LOCK_DIR/native-theme-interrupt"
}

clear_native_theme_power_interrupt() {
    # The observer counts both SS and USB before relaying them. Main counts SS
    # only after consuming them. A queued/new event cannot become a wake base.
    if ! native_theme_power_epoch_is_current; then
        latch_native_theme_interrupt || :
        return 1
    fi
    if ! query_native_property com.lab126.powerd state; then
        log_native_command_failure wake-power-state
        return 1
    fi
    [ "$NATIVE_PROPERTY_VALUE" = active ] && native_theme_power_epoch_is_current || return 1
    rm -f "$LOCK_DIR/native-theme-interrupt" "$LOCK_DIR/native-theme-interrupt.pending" || return 1
    if ! native_theme_power_epoch_is_current; then
        latch_native_theme_interrupt || :
        return 1
    fi
}

run_application() {
    trap - 0 HUP INT TERM
    WRAPPER_PID=''
    WRAPPER_BIRTH=''
    runner_child=''
    runner_child_birth=''
    runner_child_parent=''
    runner_child_termination_sent=0
    runner_stopping=0
    runner_interrupted=0
    runner_generation=$1
    runner_exit_reported=0
    finish_runner() {
        runner_exit_status=$1
        trap - 0
        trap '' HUP INT TERM
        if ! cleanup_wrapper_child "$runner_child" "$runner_child_birth" "$WRAPPER_PID"; then
            runner_exit_status=1
        fi
        if [ "$runner_exit_reported" -eq 0 ]; then
            printf '_weread_app_exit %s %s\n' "$runner_generation" "$runner_exit_status" >&3 || :
        fi
        exit "$runner_exit_status"
    }
    trap 'finish_runner "$?"' 0
    terminate_runner_child() {
        if [ -n "$runner_child" ] && [ "$runner_child_termination_sent" -eq 0 ]; then
            runner_child_termination_sent=1
            if signal_owned_process "$runner_child" "$runner_child_birth" "$runner_child_parent" TERM; then
                # TERM must also reach an ELF frozen for resident sleep.
                signal_owned_process "$runner_child" "$runner_child_birth" "$runner_child_parent" CONT || :
            else
                runner_child_termination_sent=0
            fi
        fi
    }
    stop_runner() {
        runner_stopping=1
        runner_interrupted=1
        terminate_runner_child
    }
    trap stop_runner HUP INT TERM
    capture_wrapper_identity || exit 1
    # Do not let an inherited resume variable turn an ordinary start into a
    # recovery. Only this supervisor's completed sleep cycle can request one.
    if [ -x "$APP_DIR/weread-launcher" ]; then
        WEREAD_LAUNCH_CONTEXT_DIR=$LOCK_DIR WEREAD_LAUNCH_GENERATION=$1 WEREAD_LAUNCH_TOKEN=$LAUNCH_TOKEN WEREAD_RESUME_SESSION=$2 WEREAD_NATIVE_RETURN=$3 WEREAD_NATIVE_RETURN_RESULT=$4 WEREAD_DISPLAY_READY_WAIT=${5:-0} "$APP_DIR/weread-launcher" --cache-dir "$APP_CACHE_DIR" --data-dir "$DATA_DIR" -- "$APP_DIR/weread" --kindle --device "$PROFILE" --data-dir "$DATA_DIR" >"$DATA_DIR/logs/application-bootstrap.log" 2>&1 3>&- 6>&- 8>&- &
    else
        WEREAD_LAUNCH_CONTEXT_DIR=$LOCK_DIR WEREAD_LAUNCH_GENERATION=$1 WEREAD_LAUNCH_TOKEN=$LAUNCH_TOKEN WEREAD_RESUME_SESSION=$2 WEREAD_NATIVE_RETURN=$3 WEREAD_NATIVE_RETURN_RESULT=$4 WEREAD_DISPLAY_READY_WAIT=${5:-0} "$APP_DIR/weread" --kindle --device "$PROFILE" --data-dir "$DATA_DIR" >"$DATA_DIR/logs/application-bootstrap.log" 2>&1 3>&- 6>&- 8>&- &
    fi
    runner_child=$!
    runner_child_parent=$WRAPPER_PID
    if capture_wrapper_child_birth "$runner_child" 2>/dev/null; then
        runner_child_birth=$WRAPPER_CHILD_BIRTH
    elif ! owned_child_has_exited "$runner_child" '' "$WRAPPER_PID"; then
        launcher_log '%s\n' 'weread: Application identity could not be captured before publication.'
        exit 1
    fi
    if [ -n "$runner_child_birth" ]; then
        if ! printf '%s\n' "$runner_child" >"$LOCK_DIR/application-pid" ||
            ! printf '%s\n' "$runner_child_birth" >"$LOCK_DIR/application-birth"; then
            exit 1
        fi
        printf '_weread_app_started %s %s %s\n' "$1" "$runner_child" "$runner_child_birth" >&3
    fi
    if [ "$runner_stopping" -eq 1 ]; then
        terminate_runner_child
    fi
    while :; do
        runner_interrupted=0
        if wait "$runner_child"; then
            runner_status=0
        else
            runner_status=$?
        fi
        [ "$runner_interrupted" -eq 1 ] || break
    done
    runner_child=''
    runner_child_birth=''
    runner_child_parent=''
    printf '_weread_app_exit %s %s\n' "$1" "$runner_status" >&3
    runner_exit_reported=1
    exit "$runner_status"
}

close_display_ready_signal() {
    if [ "$DISPLAY_READY_FD_OPEN" -eq 1 ]; then
        if { exec 8>&-; }; then
            DISPLAY_READY_FD_OPEN=0
        else
            return 1
        fi
    fi
    return 0
}

spawn_application_runner() {
    begin_owned_registration
    run_application "$APP_GENERATION" "$1" "$2" "$3" "$4" 6>&- 8>&- &
    APP_RUNNER_PID=$!
    APP_RUNNER_BIRTH=''
    if read_process_identity "$APP_RUNNER_PID" 2>/dev/null && [ "$PROCESS_PARENT" = "$$" ]; then
        APP_RUNNER_BIRTH=$PROCESS_BIRTH
    fi
    if [ -z "$APP_RUNNER_BIRTH" ]; then capture_runner_identity || :; fi
    finish_owned_registration
}

prewarm_application() {
    APP_GENERATION=$((APP_GENERATION + 1))
    APP_PHASE=prewarming
    APP_RESUME_INTENT=$1
    APP_NATIVE_RETURN_INTENT=0
    APP_NATIVE_RETURN_RESULT=closed
    APP_CHILD_PID=''
    APP_CHILD_BIRTH=''
    MANAGED_FROZEN=0
    MANAGED_SLEEP_CYCLE=0
    APP_SLEEP_COVER=0
    close_display_ready_signal || return 1
    rm -f "$LOCK_DIR/application-pid" "$LOCK_DIR/application-birth" "$LOCK_DIR/application-owned" "$LOCK_DIR/sleep-request" "$LOCK_DIR/resume-ready" "$LOCK_DIR/ordinary-exit" "$LOCK_DIR/state-open" "$LOCK_DIR/state-open.pending" "$LOCK_DIR/native-wifi-request" "$LOCK_DIR/native-quick-request" "$LOCK_DIR/native-return" "$LOCK_DIR/native-wifi-available" "$LOCK_DIR/native-quick-available" "$LOCK_DIR/managed-sleep-available" "$LOCK_DIR/managed-sleep-available.pending" "$LOCK_DIR/managed-sleep-request" "$LOCK_DIR/managed-sleep-request.pending" "$LOCK_DIR/managed-sleep-ready" "$LOCK_DIR/managed-sleep-ready.pending" "$LOCK_DIR/managed-cover-request" "$LOCK_DIR/managed-cover-request.pending" "$LOCK_DIR/managed-cover-ready" "$LOCK_DIR/managed-cover-ready.pending" "$LOCK_DIR/managed-wake-request" "$LOCK_DIR/managed-wake-request.pending" "$LOCK_DIR/managed-wake-ready" "$LOCK_DIR/managed-wake-ready.pending" "$LOCK_DIR/native-epdc-mode" "$LOCK_DIR/native-epdc-mode.pending" "$LOCK_DIR/native-portrait-calibration" "$LOCK_DIR/native-portrait-calibration.pending" "$LOCK_DIR/managed-native-epdc-mode" "$LOCK_DIR/managed-native-epdc-mode.pending" "$LOCK_DIR/managed-native-portrait-calibration" "$LOCK_DIR/managed-native-portrait-calibration.pending" "$LOCK_DIR/native-dark-target" "$LOCK_DIR/native-dark-target.pending" "$LOCK_DIR/display-ready" "$LOCK_DIR/display-ready.pending" "$LOCK_DIR/display-ready-signal"
    # Retire the former system-theme handshake on every normal/cold start.
    # App night mode never grants native IPC or window-manager ownership.
    rm -f "$LOCK_DIR/native-theme-available" "$LOCK_DIR/native-theme-available.pending" "$LOCK_DIR/native-theme-request" "$LOCK_DIR/native-theme-request.pending" "$LOCK_DIR/native-theme-result" "$LOCK_DIR/native-theme-result.pending" "$LOCK_DIR/native-theme-ready" "$LOCK_DIR/native-theme-ready.pending" "$LOCK_DIR/native-theme-interrupt" "$LOCK_DIR/native-theme-interrupt.pending" "$LOCK_DIR/native-theme-portrait-calibration" "$LOCK_DIR/native-theme-portrait-calibration.pending"
    printf '%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" >"$LOCK_DIR/generation"
    mkfifo "$LOCK_DIR/display-ready-signal" || return 1
    { exec 8<>"$LOCK_DIR/display-ready-signal"; } || return 1
    DISPLAY_READY_FD_OPEN=1
    spawn_application_runner "$1" 0 closed 1
}

grant_application_display() {
    [ "$APP_PHASE" = prewarming ] && [ -n "$APP_RUNNER_PID" ] || return 1
    owned_child_is_running "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$" || return 1
    publish_native_epdc_mode native-epdc-mode
    if ! publish_native_portrait_calibration native-portrait-calibration; then
        launcher_log '%s\n' 'weread: Native portrait record publication failed; keeping fixed orientation.'
    fi
    printf '%s:%s:ready\n' "$APP_GENERATION" "$LAUNCH_TOKEN" >"$LOCK_DIR/display-ready.pending" || return 1
    mv -f "$LOCK_DIR/display-ready.pending" "$LOCK_DIR/display-ready" || return 1
    if [ "$DISPLAY_READY_FD_OPEN" -eq 1 ]; then
        printf '1\n' >&8 2>/dev/null || :
        close_display_ready_signal || :
    fi
    APP_PHASE=running
    return 0
}

start_application() {
    APP_GENERATION=$((APP_GENERATION + 1))
    APP_PHASE=running
    APP_RESUME_INTENT=$1
    APP_NATIVE_RETURN_INTENT=${2:-0}
    APP_NATIVE_RETURN_RESULT=${3:-closed}
    APP_CHILD_PID=''
    APP_CHILD_BIRTH=''
    MANAGED_FROZEN=0
    MANAGED_SLEEP_CYCLE=0
    APP_SLEEP_COVER=0
    close_display_ready_signal || :
    rm -f "$LOCK_DIR/application-pid" "$LOCK_DIR/application-birth" "$LOCK_DIR/application-owned" "$LOCK_DIR/sleep-request" "$LOCK_DIR/resume-ready" "$LOCK_DIR/ordinary-exit" "$LOCK_DIR/state-open" "$LOCK_DIR/state-open.pending" "$LOCK_DIR/native-wifi-request" "$LOCK_DIR/native-quick-request" "$LOCK_DIR/native-return" "$LOCK_DIR/native-wifi-available" "$LOCK_DIR/native-quick-available" "$LOCK_DIR/managed-sleep-available" "$LOCK_DIR/managed-sleep-available.pending" "$LOCK_DIR/managed-sleep-request" "$LOCK_DIR/managed-sleep-request.pending" "$LOCK_DIR/managed-sleep-ready" "$LOCK_DIR/managed-sleep-ready.pending" "$LOCK_DIR/managed-cover-request" "$LOCK_DIR/managed-cover-request.pending" "$LOCK_DIR/managed-cover-ready" "$LOCK_DIR/managed-cover-ready.pending" "$LOCK_DIR/managed-wake-request" "$LOCK_DIR/managed-wake-request.pending" "$LOCK_DIR/managed-wake-ready" "$LOCK_DIR/managed-wake-ready.pending" "$LOCK_DIR/native-epdc-mode" "$LOCK_DIR/native-epdc-mode.pending" "$LOCK_DIR/native-portrait-calibration" "$LOCK_DIR/native-portrait-calibration.pending" "$LOCK_DIR/managed-native-epdc-mode" "$LOCK_DIR/managed-native-epdc-mode.pending" "$LOCK_DIR/managed-native-portrait-calibration" "$LOCK_DIR/managed-native-portrait-calibration.pending" "$LOCK_DIR/native-dark-target" "$LOCK_DIR/native-dark-target.pending" "$LOCK_DIR/display-ready" "$LOCK_DIR/display-ready.pending" "$LOCK_DIR/display-ready-signal"
    printf '%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" >"$LOCK_DIR/generation"
    publish_native_epdc_mode native-epdc-mode
    # Retire the former system-theme handshake on every normal/cold start.
    # App night mode never grants native IPC or window-manager ownership.
    rm -f "$LOCK_DIR/native-theme-available" "$LOCK_DIR/native-theme-available.pending" "$LOCK_DIR/native-theme-request" "$LOCK_DIR/native-theme-request.pending" "$LOCK_DIR/native-theme-result" "$LOCK_DIR/native-theme-result.pending" "$LOCK_DIR/native-theme-ready" "$LOCK_DIR/native-theme-ready.pending" "$LOCK_DIR/native-theme-interrupt" "$LOCK_DIR/native-theme-interrupt.pending" "$LOCK_DIR/native-theme-portrait-calibration" "$LOCK_DIR/native-theme-portrait-calibration.pending"
    if ! publish_native_portrait_calibration native-portrait-calibration; then
        launcher_log '%s\n' 'weread: Native portrait record publication failed; keeping fixed orientation.'
    fi
    if [ "$APP_NATIVE_RETURN_INTENT" -eq 1 ]; then
        printf '%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" >"$LOCK_DIR/native-return"
    fi
    spawn_application_runner "$1" "$APP_NATIVE_RETURN_INTENT" "$APP_NATIVE_RETURN_RESULT" 0
}

stop_application() {
    application_stop_status=0
    APP_STATUS=0
    if [ -n "$APP_RUNNER_PID" ]; then
        capture_runner_identity || :
        if [ -z "$APP_CHILD_PID" ]; then
            capture_application_identity \
                "$(cat "$LOCK_DIR/application-pid" 2>/dev/null || :)" \
                "$(cat "$LOCK_DIR/application-birth" 2>/dev/null || :)" || :
        fi
        # The runner queues one TERM and then CONT to its own child. Sending
        # a second immediate TERM here can interrupt a nonreentrant save.
        if ! signal_owned_process "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$" TERM; then
            signal_original_application TERM || :
            signal_original_application CONT || :
        fi
        remaining=10
        while owned_child_is_running "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$" &&
            [ "$remaining" -gt 0 ]; do
            sleep 1 || application_stop_status=1
            remaining=$((remaining - 1))
        done
        if ! owned_child_has_exited "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$"; then
            if [ -z "$APP_CHILD_PID" ]; then
                capture_application_identity \
                    "$(cat "$LOCK_DIR/application-pid" 2>/dev/null || :)" \
                    "$(cat "$LOCK_DIR/application-birth" 2>/dev/null || :)" || :
            fi
            signal_original_application KILL || :
            sleep 1 || application_stop_status=1
            signal_owned_process "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$" KILL || :
            managed_wait_budget 1
            runner_cleanup_checks=$MANAGED_WAIT_BUDGET
            while ! owned_child_has_exited "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$" &&
                [ "$runner_cleanup_checks" -gt 0 ]; do
                managed_wait_tick || :
                runner_cleanup_checks=$((runner_cleanup_checks - 1))
            done
        fi
        if owned_child_has_exited "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$"; then
            if wait "$APP_RUNNER_PID"; then
                APP_STATUS=0
            else
                APP_STATUS=$?
            fi
        else
            APP_STATUS=1
            launcher_log '%s\n' 'weread: Application runner cleanup could not confirm exit; blocking wait was refused.'
        fi
        cleanup_captured_orphan || application_stop_status=1
        APP_RUNNER_PID=''
    fi
    APP_RUNNER_BIRTH=''
    APP_CHILD_PID=''
    APP_CHILD_BIRTH=''
    MANAGED_FROZEN=0
    rm -f "$LOCK_DIR/application-pid" "$LOCK_DIR/application-birth" "$LOCK_DIR/application-owned" || application_stop_status=1
    return "$application_stop_status"
}

power_subscriber() {
    trap - 0 HUP INT TERM
    trap 'exit 1' HUP INT TERM
    subscriber_owner=$1
    subscriber_owner_birth=$2
    subscriber_wrapper=$3
    subscriber_wrapper_birth=$4
    capture_wrapper_identity || exit 1
    subscriber_pid=$WRAPPER_PID
    subscriber_birth=$WRAPPER_BIRTH
    subscriber_permission="$LAUNCH_TOKEN:$subscriber_owner:$subscriber_owner_birth:$subscriber_wrapper:$subscriber_wrapper_birth:$subscriber_pid:$subscriber_birth"
    managed_wait_budget 5
    subscriber_checks=$MANAGED_WAIT_BUDGET
    subscriber_fast=25
    while :; do
        # The wrapper must remain under the original supervisor until permission
        # is committed. An orphaned pre-exec helper never starts a subscription.
        read_process_identity "$subscriber_owner" &&
            [ "$PROCESS_BIRTH" = "$subscriber_owner_birth" ] &&
            process_matches "$subscriber_wrapper" "$subscriber_wrapper_birth" "$subscriber_owner" &&
            process_matches "$subscriber_pid" "$subscriber_birth" "$subscriber_wrapper" || exit 1
        if [ -f "$LOCK_DIR/observer-go" ] && [ ! -L "$LOCK_DIR/observer-go" ]; then
            IFS= read -r subscriber_go <"$LOCK_DIR/observer-go" || exit 1
            [ "$subscriber_go" = "$subscriber_permission" ] || exit 1
            # Recheck after reading the mutable permission record. Identity was
            # already captured by Main and does not change when this shell execs.
            process_matches "$subscriber_wrapper" "$subscriber_wrapper_birth" "$subscriber_owner" &&
                process_matches "$subscriber_pid" "$subscriber_birth" "$subscriber_wrapper" || exit 1
            # The output FIFO was opened before this function started. Publish
            # that proof without changing the PID that will exec liblipc.
            printf '%s\n' "$subscriber_permission" >"$LOCK_DIR/observer-stream-ready.pending" &&
                mv -f "$LOCK_DIR/observer-stream-ready.pending" "$LOCK_DIR/observer-stream-ready" || exit 1
            exec lipc-wait-event -m -s 0 com.lab126.powerd goingToScreenSaver,outOfScreenSaver,exitingScreenSaver,usbConfigured
        fi
        [ "$subscriber_checks" -gt 0 ] || exit 1
        if [ "$subscriber_fast" -gt 0 ]; then
            subscriber_fast=$((subscriber_fast - 1))
            managed_wait_fast_tick >/dev/null 2>&1 || exit 1
        else
            managed_wait_tick >/dev/null 2>&1 || exit 1
            subscriber_checks=$((subscriber_checks - 1))
        fi
    done
}

publish_native_theme_power_interrupt() {
    case "$1" in goingToScreenSaver*|usbConfigured*) ;; *) return 0 ;; esac
    observer_power_epoch=$((observer_power_epoch + 1))
    printf '%s:%s\n' "$LAUNCH_TOKEN" "$observer_power_epoch" >"$LOCK_DIR/native-theme-power-epoch.pending" &&
        mv -f "$LOCK_DIR/native-theme-power-epoch.pending" "$LOCK_DIR/native-theme-power-epoch" || return 1
    # This observer predates the first App generation. Read the current private
    # generation instead of publishing its inherited startup value.
    [ -f "$LOCK_DIR/generation" ] && [ ! -L "$LOCK_DIR/generation" ] || return 0
    if ! IFS=: read -r interrupt_generation interrupt_token interrupt_extra <"$LOCK_DIR/generation"; then
        return 1
    fi
    case "$interrupt_generation" in *[!0-9]*|''|0) return 0 ;; esac
    [ "$interrupt_token" = "$LAUNCH_TOKEN" ] && [ -z "$interrupt_extra" ] || return 0
    printf '%s:%s\n' "$interrupt_generation" "$interrupt_token" >"$LOCK_DIR/native-theme-interrupt.pending" &&
        mv -f "$LOCK_DIR/native-theme-interrupt.pending" "$LOCK_DIR/native-theme-interrupt"
}

observe_power() {
    trap - 0 HUP INT TERM
    WRAPPER_PID=''
    WRAPPER_BIRTH=''
    observer_child=''
    observer_child_birth=''
    observer_stopping=0
    observer_interrupted=0
    observer_read_open=0
    observer_anchor_open=0
    observer_relay_running=0
    observer_power_epoch=0
    observer_owner=$1
    observer_owner_birth=$2
    finish_power_observer() {
        observer_exit_status=$1
        trap - 0
        trap '' HUP INT TERM
        if ! cleanup_wrapper_child "$observer_child" "$observer_child_birth" "$WRAPPER_PID"; then
            observer_exit_status=1
        fi
        if [ "$observer_read_open" -eq 1 ]; then exec 4<&-; fi
        if [ "$observer_anchor_open" -eq 1 ]; then exec 5>&-; fi
        if [ "$observer_stopping" -eq 0 ]; then
            printf '_weread_observer_exit %s\n' "$observer_exit_status" >&3 || :
        fi
        exit "$observer_exit_status"
    }
    trap 'finish_power_observer "$?"' 0
    stop_observer_child() {
        observer_stopping=1
        observer_interrupted=1
        if [ -n "$observer_child" ]; then
            # liblipc handles INT; cleanup also bounds an unresponsive helper.
            signal_owned_process "$observer_child" "$observer_child_birth" "$WRAPPER_PID" INT || :
            signal_owned_process "$observer_child" "$observer_child_birth" "$WRAPPER_PID" CONT || :
        fi
        # The relay has already captured its original child and committed the
        # subscription proof. Enter bounded cleanup even if read is restarted
        # after the signal or the subscriber ignores both INT and TERM.
        if [ "$observer_relay_running" -eq 1 ]; then exit 0; fi
    }
    trap stop_observer_child HUP INT TERM
    capture_wrapper_identity || exit 1
    [ "$observer_stopping" -eq 0 ] || exit 0
    printf '%s:0\n' "$LAUNCH_TOKEN" >"$LOCK_DIR/native-theme-power-epoch.pending" &&
        mv -f "$LOCK_DIR/native-theme-power-epoch.pending" "$LOCK_DIR/native-theme-power-epoch" || exit 1
    # The temporary write anchor prevents an open from blocking if the child
    # cannot redirect its output. It is closed after that exact child's proof.
    exec 5<>"$LOCK_DIR/observer-events"
    observer_anchor_open=1
    exec 4<"$LOCK_DIR/observer-events"
    observer_read_open=1
    # These are actual powerd events used by the reviewed KOReader input code.
    # OutOfSS requests native screen-saver dismissal; ExitingSS completes it.
    # The child closes the duplicate FIFO descriptor and cannot exec liblipc
    # until Main has captured its original birth and live wrapper ancestry.
    power_subscriber "$observer_owner" "$observer_owner_birth" "$WRAPPER_PID" "$WRAPPER_BIRTH" >"$LOCK_DIR/observer-events" 2>/dev/null 3>&- 4<&- 5>&- 8>&- &
    observer_child=$!
    if capture_wrapper_child_birth "$observer_child" 2>/dev/null; then
        observer_child_birth=$WRAPPER_CHILD_BIRTH
    elif ! owned_child_has_exited "$observer_child" '' "$WRAPPER_PID"; then
        launcher_log '%s\n' 'weread: Power observer identity could not be captured before publication.'
        exit 1
    fi
    [ "$observer_stopping" -eq 0 ] || exit 0
    if [ -n "$observer_child_birth" ]; then
        # The bare PID remains a diagnostic compatibility record only. Main
        # authorizes cleanup from the typed record captured before permission.
        if ! printf '%s\n' "$observer_child" >"$LOCK_DIR/observer-pid" ||
            ! printf '%s:%s:%s:%s:%s:%s:%s\n' "$LAUNCH_TOKEN" "$observer_owner" "$observer_owner_birth" "$WRAPPER_PID" "$WRAPPER_BIRTH" "$observer_child" "$observer_child_birth" >"$LOCK_DIR/observer-owned.pending" ||
            ! mv -f "$LOCK_DIR/observer-owned.pending" "$LOCK_DIR/observer-owned"; then
            exit 1
        fi
    fi
    if [ "$observer_stopping" -eq 1 ]; then
        signal_owned_process "$observer_child" "$observer_child_birth" "$WRAPPER_PID" INT || :
        signal_owned_process "$observer_child" "$observer_child_birth" "$WRAPPER_PID" CONT || :
    fi
    managed_wait_budget 5
    observer_stream_checks=$MANAGED_WAIT_BUDGET
    observer_stream_fast=25
    observer_stream_permission="$LAUNCH_TOKEN:$observer_owner:$observer_owner_birth:$WRAPPER_PID:$WRAPPER_BIRTH:$observer_child:$observer_child_birth"
    observer_stream_ready=0
    while [ "$observer_stream_checks" -gt 0 ] && [ "$observer_stopping" -eq 0 ]; do
        process_matches "$observer_child" "$observer_child_birth" "$WRAPPER_PID" || exit 1
        if [ -f "$LOCK_DIR/observer-stream-ready" ] && [ ! -L "$LOCK_DIR/observer-stream-ready" ] &&
            IFS= read -r observer_stream_record <"$LOCK_DIR/observer-stream-ready" &&
            [ "$observer_stream_record" = "$observer_stream_permission" ]; then
            observer_stream_ready=1
            break
        fi
        if [ "$observer_stream_fast" -gt 0 ]; then
            observer_stream_fast=$((observer_stream_fast - 1))
            managed_wait_fast_tick || exit 1
        else
            managed_wait_tick || exit 1
            observer_stream_checks=$((observer_stream_checks - 1))
        fi
    done
    [ "$observer_stopping" -eq 0 ] || exit 0
    [ "$observer_stream_ready" -eq 1 ] || exit 1
    exec 5>&-
    observer_anchor_open=0
    # Keep liblipc's original identity while the owning wrapper relays events.
    # Interruption reaches a resident wake before its queued FIFO hint.
    observer_relay_running=1
    while IFS= read -r observer_power_event <&4; do
        [ "$observer_stopping" -eq 0 ] || break
        read_process_identity "$observer_owner" 2>/dev/null && [ "$PROCESS_BIRTH" = "$observer_owner_birth" ] || exit 1
        publish_native_theme_power_interrupt "$observer_power_event" || exit 1
        printf '%s\n' "$observer_power_event" >&3 || exit 1
    done
    exec 4<&-
    observer_read_open=0
    observer_relay_running=0
    while :; do
        [ "$observer_stopping" -eq 0 ] || exit 0
        observer_interrupted=0
        if wait "$observer_child"; then
            observer_status=0
        else
            observer_status=$?
        fi
        [ "$observer_stopping" -eq 0 ] || exit 0
        [ "$observer_interrupted" -eq 1 ] || break
    done
    observer_child=''
    observer_child_birth=''
    exit "$observer_status"
}

capture_power_observer_identity() {
    [ -n "$EVENT_SOURCE_PID" ] || return 1
    if [ -n "$EVENT_SOURCE_BIRTH" ]; then
        process_matches "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$"
        return $?
    fi
    # Called only during startup, before Main can create any replacement work.
    # The fork's original shell job and live parent pin this first birth sample.
    subshell_matches_launcher "$EVENT_SOURCE_PID" || return 1
    capture_wrapper_child_birth "$EVENT_SOURCE_PID" "$$" 2>/dev/null || return 1
    EVENT_SOURCE_BIRTH=$WRAPPER_CHILD_BIRTH
}

capture_power_observer_child() {
    [ -n "$EVENT_SOURCE_BIRTH" ] || return 1
    process_matches "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" || return 1
    [ -f "$LOCK_DIR/observer-owned" ] && [ ! -L "$LOCK_DIR/observer-owned" ] || return 1
    if ! IFS=: read -r power_record_token power_record_owner power_record_owner_birth power_record_wrapper power_record_wrapper_birth power_record_child power_record_child_birth power_record_extra 2>/dev/null <"$LOCK_DIR/observer-owned"; then
        return 1
    fi
    [ -z "$power_record_extra" ] || return 1
    [ "$power_record_token:$power_record_owner:$power_record_owner_birth:$power_record_wrapper:$power_record_wrapper_birth" = "$LAUNCH_TOKEN:$$:$POWER_OWNER_BIRTH:$EVENT_SOURCE_PID:$EVENT_SOURCE_BIRTH" ] || return 1
    process_matches "$power_record_child" "$power_record_child_birth" "$EVENT_SOURCE_PID" || return 1
    if [ -n "$EVENT_SOURCE_CHILD_PID" ]; then
        [ "$EVENT_SOURCE_CHILD_PID:$EVENT_SOURCE_CHILD_BIRTH" = "$power_record_child:$power_record_child_birth" ] || return 1
    fi
    EVENT_SOURCE_CHILD_PID=$power_record_child
    EVENT_SOURCE_CHILD_BIRTH=$power_record_child_birth
}

start_power_observer() {
    begin_owned_registration
    power_start_status=1
    # Signal traps defer exit across fork/$! registration and finite ownership
    # capture. They preserve the first signal's original exit status.
    if capture_wrapper_identity && [ "$WRAPPER_PID" = "$$" ]; then
        POWER_OWNER_BIRTH=$WRAPPER_BIRTH
        observe_power "$$" "$POWER_OWNER_BIRTH" 8>&- &
        EVENT_SOURCE_PID=$!
        if capture_power_observer_identity; then
            managed_wait_budget 3
            power_start_checks=$MANAGED_WAIT_BUDGET
            power_start_fast=25
            while [ "$power_start_checks" -gt 0 ] && [ "$LAUNCH_STARTUP_SIGNAL" -eq 0 ]; do
                if capture_power_observer_child; then
                    # Store the complete original identity before committing
                    # permission. A pending signal can now clean both processes.
                    if process_matches "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" &&
                        process_matches "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" "$EVENT_SOURCE_PID" &&
                        printf '%s:%s:%s:%s:%s:%s:%s\n' "$LAUNCH_TOKEN" "$$" "$POWER_OWNER_BIRTH" "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" >"$LOCK_DIR/observer-go.pending" &&
                        mv -f "$LOCK_DIR/observer-go.pending" "$LOCK_DIR/observer-go"; then
                        managed_wait_budget 5
                        power_stream_checks=$MANAGED_WAIT_BUDGET
                        power_stream_fast=25
                        power_stream_permission="$LAUNCH_TOKEN:$$:$POWER_OWNER_BIRTH:$EVENT_SOURCE_PID:$EVENT_SOURCE_BIRTH:$EVENT_SOURCE_CHILD_PID:$EVENT_SOURCE_CHILD_BIRTH"
                        # Now that observer-go has released power_subscriber,
                        # start frame guard and the read-only startup snapshot
                        # so X11 admission and D-Bus queries overlap stream-ready.
                        if [ "$LAUNCH_STARTUP_SIGNAL" -eq 0 ] && [ -z "$FRAME_GUARD_PID" ] &&
                            [ -x "$APP_DIR/weread-frame-guard" ]; then
                            if register_frame_guard_processes; then
                                FRAME_GUARD_NEEDS_AWAIT=1
                            else
                                FRAME_GUARD_NEEDS_AWAIT=0
                            fi
                        fi
                        if [ "$LAUNCH_STARTUP_SIGNAL" -eq 0 ] && [ -z "$NATIVE_SNAPSHOT_COMMAND_PID" ] &&
                            [ -x "$APP_DIR/weread-native-query" ]; then
                            if start_startup_snapshot 1; then
                                STARTUP_SNAPSHOT_EARLY=1
                            else
                                STARTUP_SNAPSHOT_EARLY=0
                            fi
                        fi
                        while [ "$power_stream_checks" -gt 0 ] && [ "$LAUNCH_STARTUP_SIGNAL" -eq 0 ]; do
                            process_matches "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" &&
                                process_matches "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" "$EVENT_SOURCE_PID" || break
                            if [ -f "$LOCK_DIR/observer-stream-ready" ] && [ ! -L "$LOCK_DIR/observer-stream-ready" ] &&
                                IFS= read -r power_stream_record <"$LOCK_DIR/observer-stream-ready" &&
                                [ "$power_stream_record" = "$power_stream_permission" ]; then
                                power_start_status=0
                                break
                            fi
                            if [ "$power_stream_fast" -gt 0 ]; then
                                power_stream_fast=$((power_stream_fast - 1))
                                managed_wait_fast_tick || break
                            else
                                managed_wait_tick || break
                                power_stream_checks=$((power_stream_checks - 1))
                            fi
                        done
                    fi
                    break
                fi
                owned_child_has_exited "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" && break
                process_matches "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" || break
                if [ "$power_start_fast" -gt 0 ]; then
                    power_start_fast=$((power_start_fast - 1))
                    managed_wait_fast_tick || break
                else
                    managed_wait_tick || break
                    power_start_checks=$((power_start_checks - 1))
                fi
            done
        fi
    fi
    finish_owned_registration
    return "$power_start_status"
}

power_observer_has_exited() {
    [ "$EVENT_SOURCE_REAPED" -eq 1 ] ||
        owned_child_has_exited "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$"
}

cleanup_power_observer_child() {
    [ -n "$EVENT_SOURCE_CHILD_PID" ] || return 0
    if process_matches "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" &&
        process_matches "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" "$EVENT_SOURCE_PID"; then
        signal_owned_process "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" "$EVENT_SOURCE_PID" INT || :
        signal_owned_process "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" "$EVENT_SOURCE_PID" CONT || :
        cleanup_wrapper_child "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" "$EVENT_SOURCE_PID"
        return $?
    fi
    # Only Main's already-proven original child can be retired under PID 1.
    # Mutable PID/owned/go records and a newly sampled wrapper birth are ignored.
    if ! owned_child_is_running "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" &&
        process_matches "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" 1; then
        signal_owned_process "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" 1 INT || :
        signal_owned_process "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" 1 CONT || :
        cleanup_wrapper_child "$EVENT_SOURCE_CHILD_PID" "$EVENT_SOURCE_CHILD_BIRTH" 1
        return $?
    fi
    [ ! -d "/proc/$EVENT_SOURCE_CHILD_PID" ]
}

stop_observer() {
    observer_stop_status=0
    if [ -n "$EVENT_SOURCE_PID" ]; then
        signal_owned_process "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" TERM || :
        signal_owned_process "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" CONT || :
        # Allow the wrapper's own bounded identity retry, TERM grace, and reap.
        # An unregistered pre-exec child cannot start liblipc without permission.
        managed_wait_budget 6
        observer_stop_checks=$MANAGED_WAIT_BUDGET
        while owned_child_is_running "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" &&
            [ "$observer_stop_checks" -gt 0 ]; do
            managed_wait_tick || observer_stop_status=1
            observer_stop_checks=$((observer_stop_checks - 1))
        done
        cleanup_power_observer_child || observer_stop_status=1
        # Main can signal a proven grandchild but cannot wait/reap it. Give its
        # original wrapper a bounded opportunity to reap before retiring that
        # wrapper; otherwise a killed child can be stranded under PID 1.
        managed_wait_budget 2
        observer_reap_checks=$MANAGED_WAIT_BUDGET
        while owned_child_is_running "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" &&
            [ "$observer_reap_checks" -gt 0 ]; do
            managed_wait_tick || observer_stop_status=1
            observer_reap_checks=$((observer_reap_checks - 1))
        done
        if owned_child_is_running "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$"; then
            signal_owned_process "$EVENT_SOURCE_PID" "$EVENT_SOURCE_BIRTH" "$$" KILL || observer_stop_status=1
        fi
        managed_wait_budget 1
        observer_stop_checks=$MANAGED_WAIT_BUDGET
        while ! power_observer_has_exited && [ "$observer_stop_checks" -gt 0 ]; do
            managed_wait_tick || observer_stop_status=1
            observer_stop_checks=$((observer_stop_checks - 1))
        done
        if power_observer_has_exited; then
            if [ "$EVENT_SOURCE_REAPED" -eq 0 ]; then
                if wait "$EVENT_SOURCE_PID" 2>/dev/null; then
                    observer_wait_status=0
                else
                    observer_wait_status=$?
                fi
                EVENT_SOURCE_REAPED=1
                # Startup failures without a captured descendant cannot prove
                # that an unknown child was retired by the wrapper itself.
                if [ -z "$EVENT_SOURCE_CHILD_PID" ] && [ "$observer_wait_status" -ne 0 ]; then
                    observer_stop_status=1
                fi
            fi
            if cleanup_power_observer_child; then
                EVENT_SOURCE_PID=''
                EVENT_SOURCE_BIRTH=''
                EVENT_SOURCE_REAPED=0
                EVENT_SOURCE_CHILD_PID=''
                EVENT_SOURCE_CHILD_BIRTH=''
            else
                observer_stop_status=1
            fi
        else
            observer_stop_status=1
            launcher_log '%s\n' 'weread: Power observer cleanup could not confirm the original identity exited; blocking wait was refused.'
        fi
    fi
    rm -f "$LOCK_DIR/observer-pid" "$LOCK_DIR/observer-owned" "$LOCK_DIR/observer-owned.pending" "$LOCK_DIR/observer-go" "$LOCK_DIR/observer-go.pending" "$LOCK_DIR/observer-stream-ready" "$LOCK_DIR/observer-stream-ready.pending" "$LOCK_DIR/observer-events" || observer_stop_status=1
    return "$observer_stop_status"
}

probe_wake_later() {
    trap - 0 HUP INT TERM
    WRAPPER_PID=''
    WRAPPER_BIRTH=''
    probe_child=''
    probe_child_birth=''
    probe_cycle=$1
    probe_stopping=0
    probe_interrupted=0
    probe_exit_reported=0
    finish_wake_probe() {
        probe_exit_status=$1
        trap - 0
        trap '' HUP INT TERM
        if ! cleanup_wrapper_child "$probe_child" "$probe_child_birth" "$WRAPPER_PID"; then
            probe_exit_status=1
        fi
        if [ "$probe_stopping" -eq 0 ] && [ "$probe_exit_reported" -eq 0 ]; then
            printf '_weread_wake_probe_error %s %s %s\n' "$probe_cycle" "$WRAPPER_PID" "$WRAPPER_BIRTH" >&3 || :
        fi
        exit "$probe_exit_status"
    }
    trap 'finish_wake_probe "$?"' 0
    stop_probe_child() {
        probe_stopping=1
        probe_interrupted=1
        if [ -n "$probe_child" ]; then
            signal_owned_process "$probe_child" "$probe_child_birth" "$WRAPPER_PID" TERM || :
            signal_owned_process "$probe_child" "$probe_child_birth" "$WRAPPER_PID" CONT || :
        fi
    }
    trap stop_probe_child HUP INT TERM
    capture_wrapper_identity || exit 1
    [ "$probe_stopping" -eq 0 ] || exit 0
    # Only the wrapper publishes events. A stopped or orphaned timer must not
    # keep the power FIFO's read/write descriptor alive after supervisor exit.
    # The signal handler latches stop until this fork's PID and birth are
    # captured, so the EXIT cleanup still owns an unpublished timer child.
    sleep "$2" 3>&- 6>&- &
    probe_child=$!
    if capture_wrapper_child_birth "$probe_child" 2>/dev/null; then
        probe_child_birth=$WRAPPER_CHILD_BIRTH
    elif ! owned_child_has_exited "$probe_child" '' "$WRAPPER_PID"; then
        launcher_log '%s\n' 'weread: Wake probe child identity could not be captured before publication.'
        exit 1
    fi
    [ "$probe_stopping" -eq 0 ] || exit 0
    if [ -n "$probe_child_birth" ]; then
        if ! printf '%s:%s:%s:%s:%s:%s\n' "$probe_cycle" "$LAUNCH_TOKEN" "$WRAPPER_PID" "$WRAPPER_BIRTH" "$probe_child" "$probe_child_birth" >"$LOCK_DIR/wake-probe-child.pending" ||
            ! mv -f "$LOCK_DIR/wake-probe-child.pending" "$LOCK_DIR/wake-probe-child"; then
            exit 1
        fi
    fi
    while :; do
        probe_interrupted=0
        if wait "$probe_child"; then
            probe_status=0
        else
            probe_status=$?
        fi
        # A trap-interrupted wait is not evidence that the child exited. Keep
        # its identity for the EXIT trap's bounded TERM/CONT/KILL cleanup.
        [ "$probe_stopping" -eq 0 ] || exit 0
        [ "$probe_interrupted" -eq 1 ] || break
    done
    probe_child=''
    probe_child_birth=''
    [ "$probe_status" -eq 0 ] || exit "$probe_status"
    printf '_weread_wake_check %s %s %s\n' "$probe_cycle" "$WRAPPER_PID" "$WRAPPER_BIRTH" >&3
    probe_exit_reported=1
    exit 0
}

capture_wake_probe_identity() {
    [ -n "$WAKE_PROBE_PID" ] || return 1
    [ -z "$WAKE_PROBE_BIRTH" ] || return 0
    read_process_identity "$WAKE_PROBE_PID" 2>/dev/null && [ "$PROCESS_PARENT" = "$$" ] || return 1
    subshell_matches_launcher "$WAKE_PROBE_PID" || return 1
    capture_wrapper_child_birth "$WAKE_PROBE_PID" "$$" 2>/dev/null || return 1
    WAKE_PROBE_BIRTH=$WRAPPER_CHILD_BIRTH
}

capture_wake_probe_child() {
    [ -n "$WAKE_PROBE_BIRTH" ] || return 1
    process_matches "$WAKE_PROBE_PID" "$WAKE_PROBE_BIRTH" "$$" || return 1
    [ -r "$LOCK_DIR/wake-probe-child" ] || return 1
    if ! IFS=: read -r probe_record_cycle probe_record_token probe_record_wrapper probe_record_wrapper_birth probe_record_child probe_record_child_birth probe_record_extra 2>/dev/null <"$LOCK_DIR/wake-probe-child"; then
        return 1
    fi
    [ -z "$probe_record_extra" ] || return 1
    [ "$probe_record_cycle:$probe_record_token:$probe_record_wrapper:$probe_record_wrapper_birth" = "$WAKE_PROBE_CYCLE:$LAUNCH_TOKEN:$WAKE_PROBE_PID:$WAKE_PROBE_BIRTH" ] || return 1
    process_matches "$probe_record_child" "$probe_record_child_birth" "$WAKE_PROBE_PID" || return 1
    if [ -n "$WAKE_PROBE_CHILD_PID" ]; then
        [ "$WAKE_PROBE_CHILD_PID:$WAKE_PROBE_CHILD_BIRTH" = "$probe_record_child:$probe_record_child_birth" ] || return 1
    fi
    WAKE_PROBE_CHILD_PID=$probe_record_child
    WAKE_PROBE_CHILD_BIRTH=$probe_record_child_birth
}

wake_probe_has_exited() {
    [ "$WAKE_PROBE_REAPED" -eq 1 ] ||
        owned_child_has_exited "$WAKE_PROBE_PID" "$WAKE_PROBE_BIRTH" "$$"
}

cleanup_wake_probe_child() {
    [ -n "$WAKE_PROBE_CHILD_PID" ] || return 0
    if process_matches "$WAKE_PROBE_CHILD_PID" "$WAKE_PROBE_CHILD_BIRTH" "$WAKE_PROBE_PID"; then
        cleanup_wrapper_child "$WAKE_PROBE_CHILD_PID" "$WAKE_PROBE_CHILD_BIRTH" "$WAKE_PROBE_PID"
        return $?
    fi
    # Only the identity captured with live ancestry above permits orphan
    # cleanup. Never extend this exception to a newly read mutable record.
    if wake_probe_has_exited &&
        process_matches "$WAKE_PROBE_CHILD_PID" "$WAKE_PROBE_CHILD_BIRTH" 1; then
        cleanup_wrapper_child "$WAKE_PROBE_CHILD_PID" "$WAKE_PROBE_CHILD_BIRTH" 1
        return $?
    fi
    [ ! -d "/proc/$WAKE_PROBE_CHILD_PID" ]
}

start_wake_probe() {
    stop_wake_probe || return 1
    # A terminal signal must not lose the fork's original shell job before its
    # PID, birth, and timer child have a bounded in-memory registration owner.
    begin_owned_registration
    wake_probe_registration_status=0
    if register_wake_probe "$1" "$2"; then :; else wake_probe_registration_status=$?; fi
    finish_owned_registration
    return "$wake_probe_registration_status"
}

register_wake_probe() {
    WAKE_PROBE_CYCLE=$1
    probe_wake_later "$1" "$2" 6>&- &
    WAKE_PROBE_PID=$!
    WAKE_PROBE_BIRTH=''
    WAKE_PROBE_REAPED=0
    WAKE_PROBE_CHILD_PID=''
    WAKE_PROBE_CHILD_BIRTH=''
    capture_wake_probe_identity || return 1
    # A wrapper that cannot identify itself cannot send a fenced error event.
    # Bind startup to its proven child record so that an early exit or failed
    # publication is visible before relying on this timer for a real wake.
    wake_probe_start_checks=2
    wake_probe_fast_start=0
    if command -v usleep >/dev/null 2>&1; then
        wake_probe_start_checks=200
        wake_probe_fast_start=1
    fi
    while [ "$wake_probe_start_checks" -gt 0 ]; do
        if capture_wake_probe_child; then
            return 0
        fi
        if wake_probe_has_exited ||
            ! process_matches "$WAKE_PROBE_PID" "$WAKE_PROBE_BIRTH" "$$"; then
            return 1
        fi
        if [ "$wake_probe_fast_start" -eq 1 ]; then
            usleep 10000 || return 1
        else
            sleep 1 || return 1
        fi
        wake_probe_start_checks=$((wake_probe_start_checks - 1))
    done
    return 1
}

stop_wake_probe() {
    wake_probe_stop_status=0
    if [ -n "$WAKE_PROBE_PID" ]; then
        capture_wake_probe_identity || :
        capture_wake_probe_child || :
        signal_owned_process "$WAKE_PROBE_PID" "$WAKE_PROBE_BIRTH" "$$" TERM || :
        signal_owned_process "$WAKE_PROBE_PID" "$WAKE_PROBE_BIRTH" "$$" CONT || :
        # Healthy timers normally finish immediately after TERM/CONT. Observe
        # them at 10 ms before using the longer exceptional cleanup allowance.
        if command -v usleep >/dev/null 2>&1; then
            wake_probe_quick_checks=10
            while owned_child_is_running "$WAKE_PROBE_PID" "$WAKE_PROBE_BIRTH" "$$" &&
                [ "$wake_probe_quick_checks" -gt 0 ]; do
                capture_wake_probe_child || :
                usleep 10000 || wake_probe_stop_status=1
                wake_probe_quick_checks=$((wake_probe_quick_checks - 1))
            done
        fi
        # Allow the original birth attempt, an EXIT retry, TERM grace, and
        # post-KILL reap, plus one second of margin. A cancelled wrapper can
        # still lack a published record, so it must finish that owned cleanup.
        managed_wait_budget 6
        wake_probe_checks=$MANAGED_WAIT_BUDGET
        while owned_child_is_running "$WAKE_PROBE_PID" "$WAKE_PROBE_BIRTH" "$$" &&
            [ "$wake_probe_checks" -gt 0 ]; do
            capture_wake_probe_child || :
            managed_wait_tick || wake_probe_stop_status=1
            wake_probe_checks=$((wake_probe_checks - 1))
        done
        cleanup_wake_probe_child || wake_probe_stop_status=1
        if owned_child_is_running "$WAKE_PROBE_PID" "$WAKE_PROBE_BIRTH" "$$"; then
            signal_owned_process "$WAKE_PROBE_PID" "$WAKE_PROBE_BIRTH" "$$" KILL || wake_probe_stop_status=1
        fi
        managed_wait_budget 1
        wake_probe_checks=$MANAGED_WAIT_BUDGET
        while ! wake_probe_has_exited &&
            [ "$wake_probe_checks" -gt 0 ]; do
            managed_wait_tick || wake_probe_stop_status=1
            wake_probe_checks=$((wake_probe_checks - 1))
        done
        if wake_probe_has_exited; then
            if [ "$WAKE_PROBE_REAPED" -eq 0 ]; then
                if wait "$WAKE_PROBE_PID" 2>/dev/null; then :; else wake_probe_stop_status=1; fi
                WAKE_PROBE_REAPED=1
            fi
            if cleanup_wake_probe_child; then
                WAKE_PROBE_PID=''
                WAKE_PROBE_BIRTH=''
                WAKE_PROBE_CYCLE=0
                WAKE_PROBE_REAPED=0
                WAKE_PROBE_CHILD_PID=''
                WAKE_PROBE_CHILD_BIRTH=''
            else
                # Preserve the already-proven descendant identity for a later
                # EXIT cleanup retry; a reaped wrapper must never be waited twice.
                wake_probe_stop_status=1
            fi
        else
            wake_probe_stop_status=1
            launcher_log '%s\n' 'weread: Wake probe cleanup could not confirm exit; blocking wait was refused.'
        fi
    fi
    rm -f "$LOCK_DIR/wake-probe-child" "$LOCK_DIR/wake-probe-child.pending" || wake_probe_stop_status=1
    return "$wake_probe_stop_status"
}

resume_application() {
    stop_wake_probe
    WAKE_PENDING=0
    if [ "$APP_PHASE" = native ]; then
        NATIVE_SLEEPING=0
        if [ -n "$NATIVE_RETURN_PENDING" ]; then
            resume_from_native "$NATIVE_RETURN_PENDING"
        fi
        return 0
    fi
    if [ "$APP_PHASE" = suspended ]; then
        if resume_managed_application; then
            return 0
        fi
        launcher_log '%s\n' 'weread: Resident wake was not acknowledged; restoring native ownership before cold recovery.'
        cold_sleep_application
    fi
    take_display || return 1
    start_application "$SLEEP_RESUME_INTENT" "$SLEEP_NATIVE_RETURN_INTENT" "$SLEEP_NATIVE_RETURN_RESULT"
}

marker_matches_application() {
    single_record_matches "$LOCK_DIR/$1" "$APP_GENERATION:$LAUNCH_TOKEN"
}

attempt_managed_sleep() {
    marker_matches_application managed-sleep-available || return 1
    if [ -z "$APP_CHILD_PID" ]; then
        # A very fast application can advertise support before its started
        # event has been read from the FIFO. Its recorded identity is usable
        # only after the same ancestry, birth and executable checks.
        capture_application_identity \
            "$(cat "$LOCK_DIR/application-pid" 2>/dev/null || :)" \
            "$(cat "$LOCK_DIR/application-birth" 2>/dev/null || :)" || return 1
    fi
    managed_application_is_current || return 1
    MANAGED_SLEEP_CYCLE=$SLEEP_GENERATION
    APP_SLEEP_COVER=0
    if cover_sleep_can_own_display; then
        write_managed_request managed-cover-request || return 1
    fi
    write_managed_request managed-sleep-request || return 1
    signal_managed_application USR1 || return 1
    managed_wait_budget 8
    managed_sleep_checks=$MANAGED_WAIT_BUDGET
    while [ "$managed_sleep_checks" -gt 0 ]; do
        marker_matches_application ordinary-exit && return 1
        managed_application_is_current || return 1
        if managed_marker_matches managed-sleep-ready; then
            # A resident acknowledgment is never a substitute for the
            # persistent checkpoint needed by a possible cold fallback.
            marker_matches_application resume-ready || return 1
            signal_managed_application STOP || return 1
            MANAGED_FROZEN=1
            managed_wait_budget 1
            managed_stop_checks=$MANAGED_WAIT_BUDGET
            while [ "$managed_stop_checks" -gt 0 ]; do
                managed_application_is_current || return 1
                case "$(sed -n 's/^State:[[:space:]]*//p' "/proc/$APP_CHILD_PID/status" 2>/dev/null || :)" in
                    T*|t*)
                        APP_PHASE=suspended
                        SLEEP_RESUME_INTENT=1
                        SLEEP_NATIVE_RETURN_INTENT=0
                        SLEEP_NATIVE_RETURN_RESULT=closed
                        if managed_marker_matches managed-cover-request &&
                            managed_marker_matches managed-cover-ready &&
                            cover_sleep_can_own_display; then
                            APP_SLEEP_COVER=1
                            # The acknowledged cover is already on the panel.
                            # Keep native drawing paused and avoid another full
                            # capture/upload before powerd completes suspension.
                            return 0
                        fi
                        request_frame_guard capture || return 1
                        return 0
                        ;;
                esac
                managed_stop_checks=$((managed_stop_checks - 1))
                managed_wait_tick
            done
            return 1
        fi
        managed_sleep_checks=$((managed_sleep_checks - 1))
        managed_wait_tick
    done
    launcher_log '%s\n' 'weread: Resident sleep preparation timed out; using saved-exit recovery.'
    return 1
}

resume_managed_application() {
    managed_application_is_current || return 1
    marker_matches_application ordinary-exit && return 1
    if [ "$APP_SLEEP_COVER" -eq 1 ]; then
        managed_marker_matches managed-cover-request &&
            managed_marker_matches managed-cover-ready && cover_sleep_can_own_display ||
            fail 'Custom sleep display permission changed; restoring native ownership.'
        # Native drawing never resumed, so there is no takeover, native WM
        # query, or frame-guard alignment to perform. The backend still observes
        # actual framebuffer metadata before repainting the original route.
        clear_native_theme_power_interrupt ||
            fail 'Custom sleep wake was superseded by a power event or an unconfirmed active state.'
    else
        take_display || return 1
        clear_native_theme_power_interrupt || fail 'Resident wake was superseded by a power event or an unconfirmed active state.'
        publish_native_epdc_mode managed-native-epdc-mode
        if ! publish_native_portrait_calibration managed-native-portrait-calibration; then
            launcher_log '%s\n' 'weread: Native wake portrait record publication failed; keeping the previous calibration.'
        fi
        request_frame_guard align || return 1
        clear_native_theme_power_interrupt || fail 'Resident wake alignment was superseded by a power event or an unconfirmed active state.'
    fi
    write_managed_request managed-wake-request || return 1
    # SIGUSR2 is queued while the process is stopped and becomes visible
    # before its next application timer can perform ordinary work.
    signal_managed_application USR2 || return 1
    signal_managed_application CONT || return 1
    MANAGED_FROZEN=0
    managed_wait_budget 5
    managed_wake_checks=$MANAGED_WAIT_BUDGET
    while [ "$managed_wake_checks" -gt 0 ]; do
        marker_matches_application ordinary-exit && return 1
        managed_application_is_current || return 1
        if managed_marker_matches managed-wake-ready; then
            case "$(sed -n 's/^State:[[:space:]]*//p' "/proc/$APP_CHILD_PID/status" 2>/dev/null || :)" in
                T*|t*|'') return 1 ;;
            esac
            if marker_matches_application sleep-request; then
                rm -f "$LOCK_DIR/sleep-request" || return 1
            fi
            APP_PHASE=running
            APP_SLEEP_COVER=0
            return 0
        fi
        managed_wake_checks=$((managed_wake_checks - 1))
        managed_wait_tick
    done
    return 1
}

cold_sleep_application() {
    APP_PHASE=stopping
    APP_SLEEP_COVER=0
    if marker_matches_application ordinary-exit; then
        # A committed UI exit may already be unwinding. Observe the captured
        # runner briefly before the existing bounded stop path can signal it.
        managed_wait_budget 1
        ordinary_exit_checks=$MANAGED_WAIT_BUDGET
        while owned_child_is_running "$APP_RUNNER_PID" "$APP_RUNNER_BIRTH" "$$" &&
            [ "$ordinary_exit_checks" -gt 0 ]; do
            managed_wait_tick || break
            ordinary_exit_checks=$((ordinary_exit_checks - 1))
        done
    fi
    stop_application
    release_display
    if marker_matches_application ordinary-exit; then
        exit "$APP_STATUS"
    fi
    if marker_matches_application state-open; then
        # A failed save or forced termination must not reopen an older
        # checkpoint as if this sleep cycle had saved it successfully.
        [ "$APP_STATUS" -eq 0 ] || exit "$APP_STATUS"
        marker_matches_application resume-ready ||
            fail 'The application did not acknowledge a saved sleep session.'
        SLEEP_RESUME_INTENT=1
        SLEEP_NATIVE_RETURN_INTENT=0
        SLEEP_NATIVE_RETURN_RESULT=closed
        if native_request_kind; then
            SLEEP_NATIVE_RETURN_INTENT=1
            SLEEP_NATIVE_RETURN_RESULT=failed
        fi
    else
        marker_matches_application sleep-request ||
            fail 'The initialization interruption has no matching sleep request.'
        case "$APP_STATUS" in
            0|143) ;;
            *) exit "$APP_STATUS" ;;
        esac
        SLEEP_RESUME_INTENT=$APP_RESUME_INTENT
        SLEEP_NATIVE_RETURN_INTENT=$APP_NATIVE_RETURN_INTENT
        SLEEP_NATIVE_RETURN_RESULT=$APP_NATIVE_RETURN_RESULT
        launcher_log '%s\n' 'weread: Initialization interrupted; the next wake will retry its original startup intent.'
    fi
    APP_PHASE=sleeping
}

native_request_kind() {
    native_requested_kind=''
    if marker_matches_application native-wifi-request; then
        native_requested_kind=wifi
    fi
    if marker_matches_application native-quick-request; then
        [ -z "$native_requested_kind" ] || return 1
        native_requested_kind=quick
    fi
    [ -n "$native_requested_kind" ]
}

native_window_tree() {
    owned_native_command "$NATIVE_WINDOW_OUTPUT_LIMIT" env DISPLAY=:0 xwininfo -root -tree || return 1
    cat "$LOCK_DIR/native-theme-output" 3>&-
}

native_settings_tools_available() {
    # These interfaces were reviewed in the Scribe 5.20.1 stock firmware.
    # A matching 5.19.5 exported interface is an experimental device gate,
    # not a claim that static firmware review verifies physical behavior.
    case "$PROFILE:$FIRMWARE" in
        scribe:5.19.5|scribe:5.20.1) ;;
        *) return 1 ;;
    esac
    command -v lipc-set-prop >/dev/null 2>&1 &&
        command -v lipc-get-prop >/dev/null 2>&1 &&
        command -v xwininfo >/dev/null 2>&1 &&
        command -v usleep >/dev/null 2>&1
}

observe_native_settings() {
    trap - 0 HUP INT TERM
    WRAPPER_PID=''
    WRAPPER_BIRTH=''
    native_kind=$1
    native_cycle=$2
    native_baseline_app=$3
    native_baseline_view=$4
    native_child=''
    native_child_birth=''
    native_stopping=0
    native_interrupted=0
    native_exit_reported=0
    finish_native_observer() {
        native_exit_status=$1
        trap - 0
        trap '' HUP INT TERM
        if ! cleanup_wrapper_child "$native_child" "$native_child_birth" "$WRAPPER_PID"; then
            native_exit_status=1
        fi
        if [ "$native_stopping" -eq 0 ] && [ "$native_exit_reported" -eq 0 ]; then
            printf '_weread_native_error %s\n' "$native_cycle" >&3 || :
        fi
        exit "$native_exit_status"
    }
    trap 'finish_native_observer "$?"' 0
    stop_native_child() {
        native_stopping=1
        native_interrupted=1
        if [ -n "$native_child" ]; then
            signal_owned_process "$native_child" "$native_child_birth" "$WRAPPER_PID" TERM || :
        fi
    }
    trap stop_native_child HUP INT TERM
    capture_wrapper_identity || exit 1
    native_command() {
        "$@" 3>&- 6>&- &
        native_child=$!
        if capture_wrapper_child_birth "$native_child" 2>/dev/null; then
            native_child_birth=$WRAPPER_CHILD_BIRTH
        elif ! owned_child_has_exited "$native_child" '' "$WRAPPER_PID"; then
            launcher_log '%s\n' 'weread: Native observer child identity could not be captured before publication.'
            report_native_error
            native_stopping=1
            return 1
        fi
        if [ -n "$native_child_birth" ] &&
            ! printf '%s\n' "$native_child" >"$LOCK_DIR/native-child-pid"; then
            if cleanup_wrapper_child "$native_child" "$native_child_birth" "$WRAPPER_PID"; then
                native_child=''
                native_child_birth=''
            fi
            report_native_error
            native_stopping=1
            return 1
        fi
        if [ "$native_stopping" -eq 1 ]; then
            signal_owned_process "$native_child" "$native_child_birth" "$WRAPPER_PID" TERM || :
        fi
        while :; do
            native_interrupted=0
            if wait "$native_child"; then
                native_command_status=0
            else
                native_command_status=$?
            fi
            [ "$native_interrupted" -eq 1 ] || break
        done
        native_child=''
        native_child_birth=''
        [ "$native_stopping" -eq 0 ] && [ "$native_command_status" -eq 0 ]
    }
    report_native_error() {
        [ "$native_exit_reported" -eq 0 ] || return 0
        printf '%s:%s\n' "$native_cycle" "$LAUNCH_TOKEN" >"$LOCK_DIR/native-observer-finished" || :
        printf '_weread_native_error %s\n' "$native_cycle" >&3 || :
        native_exit_reported=1
    }
    native_result=closed
    native_seen=0
    if [ "${5:-open}" = monitor ]; then
        native_seen=1
        native_result=${6:-closed}
    fi
    native_open_checks=100
    native_quiet_checks=0
    native_query_errors=0
    native_navigation_errors=0
    # The stock search module opens this exact Wi-Fi dialog. The stock status
    # bar sends openedByTap; neither setter waits for the user's interaction.
    if [ "${5:-open}" = monitor ]; then
        :
    elif [ "$native_kind" = wifi ]; then
        if ! native_command lipc-set-prop -s com.lab126.pillow customDialog '{"name":"wifi_wizard_dialog","clientParams":{"show":true}}'; then
            report_native_error
            return 0
        fi
    elif ! native_command lipc-set-prop -s com.lab126.kppchromebar configurePillState openedByTap; then
        report_native_error
        return 0
    fi
    while [ "$native_stopping" -eq 0 ]; do
        if native_command env DISPLAY=:0 xwininfo -root -tree >"$LOCK_DIR/native-current" 2>/dev/null &&
            grep -q 'MapState=' "$LOCK_DIR/native-current"; then
            native_query_errors=0
        else
            native_query_errors=$((native_query_errors + 1))
            if [ "$native_query_errors" -ge 3 ]; then
                report_native_error
                return 0
            fi
            native_command usleep 100000 || :
            continue
        fi
        if [ "$native_kind" = wifi ]; then
            native_target='pillow-wifi-wizard-dialog'
        else
            native_target='com.lab126.kppQuickSettings'
        fi
        if awk -v target="$native_target" '
            /MapState=IsViewable/ && index($0, target) { found = 1 }
            END { exit !found }
        ' "$LOCK_DIR/native-current"; then
            native_seen=1
            native_quiet_checks=0
        fi
        if [ "$native_seen" -eq 0 ]; then
            native_open_checks=$((native_open_checks - 1))
            if [ "$native_open_checks" -eq 0 ]; then
                # An unobserved open may still be delayed. No supported cancel
                # interface is known, so leave native display and input alone.
                report_native_error
                return 0
            fi
        fi
        if [ "$native_seen" -eq 1 ] &&
            native_windows_are_closed "$LOCK_DIR/native-current"; then
            # Window visibility is sufficient while native UI owns the screen.
            # Query navigation only to validate a possible return to the App.
            native_active_app=''
            native_active_view=''
            if native_command lipc-get-prop -s com.lab126.appmgrd activeApp >"$LOCK_DIR/native-active-app" &&
                native_command lipc-get-prop -s com.lab126.appmgrd activeView >"$LOCK_DIR/native-active-view"; then
                native_navigation_errors=0
                native_active_app=$(cat "$LOCK_DIR/native-active-app")
                native_active_view=$(cat "$LOCK_DIR/native-active-view")
            else
                native_navigation_errors=$((native_navigation_errors + 1))
                if [ "$native_navigation_errors" -ge 3 ]; then
                    report_native_error
                    return 0
                fi
            fi
            if [ "$native_active_app" = "$native_baseline_app" ] &&
                [ "$native_active_view" = "$native_baseline_view" ]; then
                native_quiet_checks=$((native_quiet_checks + 1))
                if [ "$native_quiet_checks" -ge 5 ]; then
                    printf '%s:%s\n' "$native_cycle" "$LAUNCH_TOKEN" >"$LOCK_DIR/native-observer-finished"
                    printf '_weread_native_closed %s %s\n' "$native_cycle" "$native_result" >&3
                    native_exit_reported=1
                    return 0
                fi
            else
                native_quiet_checks=0
            fi
        else
            native_quiet_checks=0
            native_navigation_errors=0
        fi
        native_command usleep 100000 || :
    done
    printf '%s:%s\n' "$native_cycle" "$LAUNCH_TOKEN" >"$LOCK_DIR/native-observer-finished"
}

native_windows_are_closed() {
    guard_owned_window=''
    if frame_guard_is_current; then guard_owned_window=$FRAME_GUARD_WINDOW; fi
    awk -v owned_guard="$guard_owned_window" '
        owned_guard != "" && $1 == owned_guard { next }
        NR == FNR { if (/MapState=IsViewable/) baseline[$1] = 1; next }
        /MapState=IsViewable/ {
            if (index($0, "pillow-wifi-wizard-dialog") || index($0, "com.lab126.kppQuickSettings")) busy = 1
            if (!baseline[$1] && ($0 ~ /"L:(D|AD|SD|KB)_/ || $0 ~ /_N:dialog_/)) busy = 1
        }
        END { exit busy }
    ' "$LOCK_DIR/native-baseline" "$1"
}

native_return_is_closed() {
    query_native_property com.lab126.appmgrd activeApp || return 1
    [ "$NATIVE_PROPERTY_VALUE" = "$NATIVE_BASELINE_APP" ] || return 1
    query_native_property com.lab126.appmgrd activeView || return 1
    [ "$NATIVE_PROPERTY_VALUE" = "$NATIVE_BASELINE_VIEW" ] &&
        native_window_tree >"$LOCK_DIR/native-return-check" &&
        grep -q 'MapState=' "$LOCK_DIR/native-return-check" &&
        native_windows_are_closed "$LOCK_DIR/native-return-check"
}

stop_native_observer() {
    native_observer_stop_status=0
    if [ -n "$NATIVE_OBSERVER_PID" ]; then
        native_wrapper_birth=$(process_birth "$NATIVE_OBSERVER_PID" 2>/dev/null || :)
        signal_owned_process "$NATIVE_OBSERVER_PID" "$native_wrapper_birth" "$$" TERM || :
        sleep 1 || native_observer_stop_status=1
        signal_recorded_child "$LOCK_DIR/native-child-pid" KILL "$NATIVE_OBSERVER_PID"
        cleanup_wrapper_child "$NATIVE_OBSERVER_PID" "$native_wrapper_birth" "$$" || native_observer_stop_status=1
        NATIVE_OBSERVER_PID=''
    fi
    rm -f "$LOCK_DIR/native-child-pid" "$LOCK_DIR/native-observer-finished" || native_observer_stop_status=1
    return "$native_observer_stop_status"
}

monitor_native_settings() {
    native_monitor_result=$1
    NATIVE_GENERATION=$((NATIVE_GENERATION + 1))
    NATIVE_RETURN_PENDING=''
    rm -f "$LOCK_DIR/native-observer-finished" "$LOCK_DIR/native-child-pid"
    observe_native_settings "$NATIVE_KIND" "$NATIVE_GENERATION" "$NATIVE_BASELINE_APP" "$NATIVE_BASELINE_VIEW" monitor "$native_monitor_result" 6>&- &
    NATIVE_OBSERVER_PID=$!
}

resume_from_native() {
    native_resume_result=$1
    stop_native_observer
    NATIVE_RETURN_PENDING=''
    NATIVE_SLEEPING=0
    if ! native_return_is_closed; then
        monitor_native_settings "$native_resume_result"
        return 0
    fi
    take_display || return 1
    # A pending close can predate a sleep or native navigation. Recheck after
    # suspending native input dispatch and before any App process can draw.
    if ! native_return_is_closed; then
        release_display
        monitor_native_settings "$native_resume_result"
        return 0
    fi
    start_application 1 1 "$native_resume_result"
}

begin_native_settings() {
    native_open_kind=$1
    native_settings_tools_available || fail 'Native settings have no supported window-observation interface.'
    release_display || return 1
    native_baseline_app=''
    native_baseline_view=''
    if query_native_property com.lab126.appmgrd activeApp; then native_baseline_app=$NATIVE_PROPERTY_VALUE; fi
    if query_native_property com.lab126.appmgrd activeView; then native_baseline_view=$NATIVE_PROPERTY_VALUE; fi
    if [ -z "$native_baseline_app" ] || [ -z "$native_baseline_view" ] ||
        ! native_window_tree >"$LOCK_DIR/native-baseline" ||
        ! grep -q 'MapState=' "$LOCK_DIR/native-baseline"; then
        # Native UI was never opened. Reacquire a fresh guard before starting
        # the saved App generation after this intentional native handback.
        take_display || return 1
        start_application 1 1 failed
        return 0
    fi
    APP_PHASE=native
    NATIVE_KIND=$native_open_kind
    NATIVE_BASELINE_APP=$native_baseline_app
    NATIVE_BASELINE_VIEW=$native_baseline_view
    NATIVE_GENERATION=$((NATIVE_GENERATION + 1))
    NATIVE_SLEEPING=0
    NATIVE_RETURN_PENDING=''
    NATIVE_POWER_FAILURES=0
    rm -f "$LOCK_DIR/native-observer-finished" "$LOCK_DIR/native-child-pid"
    observe_native_settings "$native_open_kind" "$NATIVE_GENERATION" "$native_baseline_app" "$native_baseline_view" 6>&- &
    NATIVE_OBSERVER_PID=$!
}

note_cleanup_failure() {
    CLEANUP_FAILED=1
    # Each call names one fixed cleanup step. Diagnostics cannot grow with an
    # untrusted pathname or prevent the remaining resources from being released.
    launcher_log 'weread: Cleanup failed for %s; continuing remaining resources.\n' "$1"
}

cleanup() {
    trap '' HUP INT TERM
    trap - 0
    saved_status=$1
    if [ "$LAUNCH_STARTUP_SIGNAL" -ne 0 ]; then saved_status=$LAUNCH_STARTUP_SIGNAL; fi
    # Failure to acquire the lock owns no records, descriptors, or services.
    # Never use this cleanup path to repair another launcher's private state.
    if [ "$LOCK_OWNED" -ne 1 ]; then
        finish_catalog_notification early
        exit "$saved_status"
    fi
    CLEANUP_RUNNING=1
    CLEANUP_FAILED=0
    # Conditional calls suppress POSIX errexit inside a function. These helpers
    # use explicit ownership/permission gates, and each reports its own failure
    # after attempting independent child and record cleanup.
    if ! close_display_ready_signal; then note_cleanup_failure 'display ready descriptor'; fi
    if ! stop_startup_snapshot_command; then note_cleanup_failure 'native snapshot helper'; fi
    if ! stop_native_theme_command; then note_cleanup_failure 'native theme helper'; fi
    if ! stop_wake_probe; then note_cleanup_failure 'wake probe'; fi
    if ! stop_native_observer; then note_cleanup_failure 'native observer'; fi
    if ! stop_observer; then note_cleanup_failure 'power observer'; fi
    if ! stop_application; then note_cleanup_failure 'application'; fi
    if [ "$APP_STATUS" -ne 0 ] && [ "$saved_status" -eq 0 ]; then
        saved_status=$APP_STATUS
    fi
    if ! release_display; then note_cleanup_failure 'native display'; fi
    if [ "$CLEANUP_FAILED" -eq 0 ]; then
        finish_catalog_notification owned
    elif [ "$CATALOG_NOTIFY_PENDING" -eq 1 ]; then
        CATALOG_NOTIFY_PENDING=0
        launcher_log '%s\n' 'weread: Catalog notification withheld because native recovery is unconfirmed.'
    fi
    if [ "$EVENT_FD_OPEN" -eq 1 ]; then
        if { exec 3>&-; }; then
            EVENT_FD_OPEN=0
        else
            note_cleanup_failure 'power event descriptor'
        fi
    fi
    if ! rm -f "$LOCK_DIR/pid" "$LOCK_DIR/power-events" "$LOCK_DIR/nonce" "$LOCK_DIR/generation" "$LOCK_DIR/sleep-request" "$LOCK_DIR/resume-ready" "$LOCK_DIR/ordinary-exit" "$LOCK_DIR/state-open" "$LOCK_DIR/resume-ready.pending" "$LOCK_DIR/ordinary-exit.pending" "$LOCK_DIR/state-open.pending" "$LOCK_DIR/state-open.pending" "$LOCK_DIR/native-wifi-request" "$LOCK_DIR/native-quick-request" "$LOCK_DIR/native-wifi-request.pending" "$LOCK_DIR/native-quick-request.pending" "$LOCK_DIR/native-return" "$LOCK_DIR/native-wifi-available" "$LOCK_DIR/native-quick-available" "$LOCK_DIR/native-baseline" "$LOCK_DIR/native-current" "$LOCK_DIR/native-active-app" "$LOCK_DIR/native-active-view" "$LOCK_DIR/native-return-check" "$LOCK_DIR/application-birth" "$LOCK_DIR/application-owned" "$LOCK_DIR/managed-sleep-available" "$LOCK_DIR/managed-sleep-available.pending" "$LOCK_DIR/managed-sleep-request" "$LOCK_DIR/managed-sleep-request.pending" "$LOCK_DIR/managed-sleep-ready" "$LOCK_DIR/managed-sleep-ready.pending" "$LOCK_DIR/managed-cover-request" "$LOCK_DIR/managed-cover-request.pending" "$LOCK_DIR/managed-cover-ready" "$LOCK_DIR/managed-cover-ready.pending" "$LOCK_DIR/managed-wake-request" "$LOCK_DIR/managed-wake-request.pending" "$LOCK_DIR/managed-wake-ready" "$LOCK_DIR/managed-wake-ready.pending" "$LOCK_DIR/native-epdc-mode" "$LOCK_DIR/native-epdc-mode.pending" "$LOCK_DIR/native-portrait-calibration" "$LOCK_DIR/native-portrait-calibration.pending" "$LOCK_DIR/managed-native-epdc-mode" "$LOCK_DIR/managed-native-epdc-mode.pending" "$LOCK_DIR/managed-native-portrait-calibration" "$LOCK_DIR/managed-native-portrait-calibration.pending" "$LOCK_DIR/native-dark-target" "$LOCK_DIR/native-dark-target.pending" "$LOCK_DIR/native-theme-output" "$LOCK_DIR/native-theme-done" "$LOCK_DIR/native-theme-done.pending"; then
        note_cleanup_failure 'launcher records'
    fi
    if ! rm -f "$LOCK_DIR/native-theme-go" "$LOCK_DIR/native-theme-go.pending" "$LOCK_DIR/native-portrait-step" "$LOCK_DIR/native-portrait-step.pending" "$LOCK_DIR/native-statusbar-seen" "$LOCK_DIR/native-snapshot-output" "$LOCK_DIR/native-snapshot-done" "$LOCK_DIR/native-snapshot-done.pending" "$LOCK_DIR/native-snapshot-go" "$LOCK_DIR/native-snapshot-go.pending" "$LOCK_DIR/display-ready" "$LOCK_DIR/display-ready.pending" "$LOCK_DIR/display-ready-signal"; then note_cleanup_failure 'native theme permission records'; fi
    if ! rm -f "$LOCK_DIR/wake-probe-child" "$LOCK_DIR/wake-probe-child.pending"; then note_cleanup_failure 'wake probe records'; fi
    if ! rm -f "$LOCK_DIR/native-theme-available" "$LOCK_DIR/native-theme-available.pending" "$LOCK_DIR/native-theme-request" "$LOCK_DIR/native-theme-request.pending" "$LOCK_DIR/native-theme-result" "$LOCK_DIR/native-theme-result.pending" "$LOCK_DIR/native-theme-ready" "$LOCK_DIR/native-theme-ready.pending" "$LOCK_DIR/native-theme-interrupt" "$LOCK_DIR/native-theme-interrupt.pending" "$LOCK_DIR/native-theme-power-epoch" "$LOCK_DIR/native-theme-power-epoch.pending" "$LOCK_DIR/native-theme-portrait-calibration" "$LOCK_DIR/native-theme-portrait-calibration.pending"; then note_cleanup_failure 'native theme handshake records'; fi
    if rmdir "$LOCK_DIR" 2>/dev/null; then
        LOCK_OWNED=0
    else
        note_cleanup_failure 'launcher lock directory'
    fi
    if [ "$CLEANUP_FAILED" -ne 0 ] && [ "$saved_status" -eq 0 ]; then saved_status=1; fi
    exit "$saved_status"
}

begin_owned_registration() {
    # Clear before enabling deferral: a signal in between exits before any fork.
    LAUNCH_STARTUP_SIGNAL=0
    LAUNCH_REGISTRATION_ACTIVE=1
}

finish_owned_registration() {
    LAUNCH_REGISTRATION_ACTIVE=0
    # The handler also preserves this latch after deferral ends, so a second
    # terminal signal cannot override the first code at this command boundary.
    if [ "$LAUNCH_STARTUP_SIGNAL" -ne 0 ]; then exit "$LAUNCH_STARTUP_SIGNAL"; fi
}

launcher_signal_exit() {
    # Do not permit a different nested signal to replace the first terminal
    # intent while the shell is installing its in-memory latch.
    trap '' HUP INT TERM
    if [ "$LAUNCH_STARTUP_SIGNAL" -eq 0 ]; then LAUNCH_STARTUP_SIGNAL=$1; fi
    if [ "$LAUNCH_REGISTRATION_ACTIVE" -eq 1 ]; then
        trap 'launcher_signal_exit 129' HUP
        trap 'launcher_signal_exit 130' INT
        trap 'launcher_signal_exit 143' TERM
        return 0
    fi
    exit "$LAUNCH_STARTUP_SIGNAL"
}

trap 'cleanup "$?"' 0
trap 'launcher_signal_exit 129' HUP
trap 'launcher_signal_exit 130' INT
trap 'launcher_signal_exit 143' TERM

# Acquire ownership only after all state, helpers, and cleanup traps exist.
# A catchable signal between mkdir and registration retains its first status
# until the newly created directory has an explicit cleanup owner.
begin_owned_registration
if mkdir "$LOCK_DIR" 2>/dev/null; then
    LOCK_OWNED=1
else
    finish_owned_registration
    fail 'Another launcher owns the display lock.'
fi
finish_owned_registration

if [ "${2:-}" = --managed-logs ]; then
    # Only the normal detached entry redirects itself. Direct --detached callers
    # retain their capture descriptors, including the isolated lifecycle fixtures.
    exec >>"$DATA_DIR/logs/launcher.log" 2>&1
    MANAGED_LOGS_ACTIVE=1
    launcher_log '%s' ''
fi

# Even an initial state write can fail when temporary storage is exhausted.
# Install owned-resource cleanup before publishing the supervisor identity.
printf '%s\n' "$$" >"$LOCK_DIR/pid"
command -v lipc-wait-event >/dev/null 2>&1 || fail 'Power event observation is required.'
LAUNCH_TOKEN=''
if [ -r /proc/sys/kernel/random/uuid ]; then
    lt_a='' lt_b='' lt_c='' lt_d='' lt_e='' lt_extra=''
    if IFS=- read -r lt_a lt_b lt_c lt_d lt_e lt_extra </proc/sys/kernel/random/uuid 2>/dev/null && [ -z "$lt_extra" ]; then
        case "$lt_a$lt_b$lt_c$lt_d$lt_e" in
            *[!0-9a-f]*) ;;
            *) [ "${#lt_a}${#lt_b}${#lt_c}${#lt_d}${#lt_e}" = 844412 ] && LAUNCH_TOKEN="$lt_a$lt_b$lt_c$lt_d$lt_e" ;;
        esac
    fi
fi
if [ "${#LAUNCH_TOKEN}" -ne 32 ]; then
    LAUNCH_TOKEN=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
fi
[ "${#LAUNCH_TOKEN}" -eq 32 ] || fail 'The launcher context token could not be generated.'
printf '%s\n' "$LAUNCH_TOKEN" >"$LOCK_DIR/nonce"
mkfifo "$LOCK_DIR/power-events"
mkfifo "$LOCK_DIR/observer-events"
# Keep one descriptor open across cycles. Wake events remain queued even while
# the supervisor waits for a successful, persistent application shutdown.
exec 3<>"$LOCK_DIR/power-events"
EVENT_FD_OPEN=1
export WEREAD_HOME
prewarm_application 0 || fail 'Application pre-display startup failed before display takeover.'
start_power_observer || fail 'Power observer startup failed before a proven subscription was permitted.'
configure_cover_sleep
take_display
grant_application_display || fail 'The application exited before display ownership was ready.'

while IFS= read -r power_event <&3; do
    # A full event FIFO can reject the watcher's nonblocking notification;
    # any already queued event must still detect the retired original helper.
    if [ -n "$FRAME_GUARD_PID" ]; then
        frame_guard_is_current || fail 'The retained frame helper exited; restoring native ownership.'
    fi
    case "$power_event" in
        goingToScreenSaver*)
            SLEEP_GENERATION=$((SLEEP_GENERATION + 1))
            WAKE_PENDING=0
            stop_wake_probe
            if [ "$APP_PHASE" = running ]; then
                APP_PHASE=stopping
                # The application generation stays constant for resident
                # cycles, so every durable and volatile acknowledgment must
                # be refreshed rather than inherited from the last sleep.
                rm -f "$LOCK_DIR/resume-ready" "$LOCK_DIR/resume-ready.pending" "$LOCK_DIR/managed-sleep-request" "$LOCK_DIR/managed-sleep-request.pending" "$LOCK_DIR/managed-sleep-ready" "$LOCK_DIR/managed-sleep-ready.pending" "$LOCK_DIR/managed-cover-request" "$LOCK_DIR/managed-cover-request.pending" "$LOCK_DIR/managed-cover-ready" "$LOCK_DIR/managed-cover-ready.pending" "$LOCK_DIR/managed-wake-request" "$LOCK_DIR/managed-wake-request.pending" "$LOCK_DIR/managed-wake-ready" "$LOCK_DIR/managed-wake-ready.pending" "$LOCK_DIR/managed-native-epdc-mode" "$LOCK_DIR/managed-native-epdc-mode.pending" "$LOCK_DIR/managed-native-portrait-calibration" "$LOCK_DIR/managed-native-portrait-calibration.pending"
                printf '%s:%s\n' "$APP_GENERATION" "$LAUNCH_TOKEN" >"$LOCK_DIR/sleep-request"
                if attempt_managed_sleep; then
                    if [ "$APP_SLEEP_COVER" -ne 1 ]; then
                        release_display retain-frame
                    fi
                else
                    cold_sleep_application
                fi
            elif [ "$APP_PHASE" = native ]; then
                NATIVE_SLEEPING=1
            fi
            ;;
        outOfScreenSaver*)
            if { [ "$APP_PHASE" = sleeping ] || [ "$APP_PHASE" = suspended ] || { [ "$APP_PHASE" = native ] && [ "$NATIVE_SLEEPING" -eq 1 ]; }; } && [ "$WAKE_PENDING" -eq 0 ]; then
                WAKE_PENDING=1
                WAKE_PROBES_REMAINING=3
                if [ "$APP_PHASE" = suspended ] && [ "$APP_SLEEP_COVER" -eq 1 ]; then
                    managed_marker_matches managed-cover-request &&
                        managed_marker_matches managed-cover-ready && cover_sleep_can_own_display ||
                        fail 'Custom sleep display permission changed before wake; restoring native ownership.'
                    # Most custom-screen wakes can resume immediately. Do not
                    # require an ExitingSS event from a framework we kept paused.
                    if clear_native_theme_power_interrupt; then
                        resume_application
                        continue
                    fi
                    native_theme_power_epoch_is_current ||
                        fail 'Custom sleep wake was superseded before active confirmation.'
                fi
                start_wake_probe "$SLEEP_GENERATION" 2 || fail 'Wake probe startup failed; native ownership is preserved.'
            fi
            ;;
        exitingScreenSaver*)
            if { [ "$APP_PHASE" = sleeping ] || [ "$APP_PHASE" = suspended ] || { [ "$APP_PHASE" = native ] && [ "$NATIVE_SLEEPING" -eq 1 ]; }; } && [ "$WAKE_PENDING" -eq 1 ]; then
                resume_application
            fi
            ;;
        usbConfigured*)
            # USB ownership ends this launch, including a pending wake.
            exit 143
            ;;
        '_weread_frame_guard_exit '*)
            set -- $power_event
            if [ "$#" -eq 5 ] && [ "$2" = "$LAUNCH_TOKEN" ] &&
                [ "$3:$4" = "$FRAME_GUARD_PID:$FRAME_GUARD_BIRTH" ]; then
                fail 'The retained frame helper exited; restoring native ownership.'
            fi
            ;;
        '_weread_app_started '*)
            set -- $power_event
            if [ "$#" -eq 4 ] && [ "$2" = "$APP_GENERATION" ]; then
                capture_application_identity "$3" "$4" || :
            fi
            ;;
        '_weread_app_exit '*)
            set -- $power_event
            if [ "$2" = "$APP_GENERATION" ] && { [ "$APP_PHASE" = running ] || [ "$APP_PHASE" = suspended ]; }; then
                if wait "$APP_RUNNER_PID" 2>/dev/null; then
                    APP_STATUS=0
                else
                    APP_STATUS=$?
                fi
                APP_RUNNER_PID=''
                if marker_matches_application ordinary-exit; then
                    exit "$APP_STATUS"
                fi
                if native_request_kind; then
                    [ "$APP_STATUS" -eq 0 ] || exit "$APP_STATUS"
                    marker_matches_application state-open || fail 'The native settings request has no initialized application state.'
                    marker_matches_application resume-ready || fail 'The application did not acknowledge a saved native return session.'
                    begin_native_settings "$native_requested_kind"
                else
                    exit "$APP_STATUS"
                fi
            fi
            ;;
        '_weread_native_closed '*)
            set -- $power_event
            if [ "$2" = "$NATIVE_GENERATION" ] && [ "$APP_PHASE" = native ]; then
                case "$3" in closed|failed) ;; *) fail 'The native return result is invalid.' ;; esac
                wait "$NATIVE_OBSERVER_PID" 2>/dev/null || :
                NATIVE_OBSERVER_PID=''
                rm -f "$LOCK_DIR/native-child-pid" "$LOCK_DIR/native-observer-finished"
                NATIVE_RETURN_PENDING=$3
                if [ "$NATIVE_SLEEPING" -eq 0 ]; then
                    native_return_power=''
                    if query_native_property com.lab126.powerd state; then native_return_power=$NATIVE_PROPERTY_VALUE; fi
                    case "$native_return_power" in
                        active)
                            NATIVE_POWER_FAILURES=0
                            resume_from_native "$NATIVE_RETURN_PENDING"
                            ;;
                        '')
                            NATIVE_POWER_FAILURES=$((NATIVE_POWER_FAILURES + 1))
                            [ "$NATIVE_POWER_FAILURES" -lt 3 ] ||
                                fail 'Native return power state is unavailable; native ownership is preserved.'
                            monitor_native_settings "$NATIVE_RETURN_PENDING"
                            ;;
                        *) NATIVE_SLEEPING=1 ;;
                    esac
                fi
            fi
            ;;
        '_weread_native_error '*)
            set -- $power_event
            if [ "$2" = "$NATIVE_GENERATION" ] && [ "$APP_PHASE" = native ]; then
                fail 'Native window observation failed; native display and input ownership are preserved.'
            fi
            ;;
        '_weread_wake_check '*)
            set -- $power_event
            if [ "$#" -eq 4 ] && [ "$2" = "$SLEEP_GENERATION" ] &&
                [ "$3:$4" = "$WAKE_PROBE_PID:$WAKE_PROBE_BIRTH" ] &&
                { [ "$APP_PHASE" = sleeping ] || [ "$APP_PHASE" = suspended ] || { [ "$APP_PHASE" = native ] && [ "$NATIVE_SLEEPING" -eq 1 ]; }; } && [ "$WAKE_PENDING" -eq 1 ]; then
                stop_wake_probe || fail 'Wake probe completion could not be cleaned up; native ownership is preserved.'
                # Some firmware paths omit ExitingSS. A timer or RTC wake is
                # never sufficient: require OutOfSS plus an explicit active
                # powerd state before reclaiming native display or input.
                power_state=''
                if command -v lipc-get-prop >/dev/null 2>&1; then
                    if query_native_property com.lab126.powerd state; then power_state=$NATIVE_PROPERTY_VALUE; fi
                fi
                if [ "$power_state" = active ]; then
                    resume_application
                else
                    probe_delay=2
                    if [ "$WAKE_PROBES_REMAINING" -gt 0 ]; then
                        WAKE_PROBES_REMAINING=$((WAKE_PROBES_REMAINING - 1))
                        if [ "$WAKE_PROBES_REMAINING" -eq 0 ]; then
                            if [ "$APP_SLEEP_COVER" -eq 1 ]; then
                                fail 'Custom sleep wake did not confirm an active power state; restoring native ownership.'
                            fi
                            launcher_log '%s\n' 'weread: Waiting for native unlock or screen-saver dismissal.'
                        fi
                    fi
                    if [ "$WAKE_PROBES_REMAINING" -eq 0 ]; then
                        probe_delay=10
                    fi
                    # Preserve a real wake intent even when native dismissal
                    # takes longer than the first few checks. A later sleep,
                    # USB takeover or launcher signal cancels this observer.
                    start_wake_probe "$SLEEP_GENERATION" "$probe_delay" || fail 'Wake probe replacement failed; native ownership is preserved.'
                fi
            fi
            ;;
        '_weread_wake_probe_error '*)
            set -- $power_event
            if [ "$#" -eq 4 ] && [ "$2" = "$SLEEP_GENERATION" ] &&
                [ "$3:$4" = "$WAKE_PROBE_PID:$WAKE_PROBE_BIRTH" ] &&
                { [ "$APP_PHASE" = sleeping ] || [ "$APP_PHASE" = suspended ] || { [ "$APP_PHASE" = native ] && [ "$NATIVE_SLEEPING" -eq 1 ]; }; } && [ "$WAKE_PENDING" -eq 1 ]; then
                fail 'Wake probe failed; native ownership is preserved.'
            fi
            ;;
        '_weread_observer_exit '*)
            fail 'Power event observation ended unexpectedly.'
            ;;
    esac
done

fail 'The power event channel closed unexpectedly.'
