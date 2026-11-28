# Read completed, bounded launcher records from the same owned startup.
read_driver_startup_log() (
    name=$1; pattern=$2; cap=$3; limit=$4
    single "$name" && exec 5<"$name" && [ "$name" -ef /proc/self/fd/5 ] || return 1
    stamp=$(stat -Lc '%u:%a:%h:%s' /proc/self/fd/5) || return 1
    case "$stamp" in 0:*:1:*) size=${stamp##*:};; *) return 1;; esac
    [ "$size" -gt 0 ] && [ "$size" -le "$cap" ] || return 1
    rows=$(dd if=/proc/self/fd/5 bs="$((cap+1))" count=1 2>/dev/null | LC_ALL=C awk -v pattern="$pattern" -v size="$size" -v limit="$limit" '
        {bytes+=length($0)+1}
        NR>limit || bytes>size || length($0)>79 || $0 !~ pattern {bad=1; exit}
        {print}
        END {if(bad || !NR || bytes!=size) exit 1}
    ') || return 1
    last=$(tail -c 1 /proc/self/fd/5 | od -An -tu1) || return 1
    [ "${last##* }" = 10 ] && [ "${#rows}" -eq "$((size-1))" ] && single "$name" &&
        [ "$name" -ef /proc/self/fd/5 ] && [ "$(stat -Lc '%u:%a:%h:%s' /proc/self/fd/5)" = "$stamp" ] || return 1
    printf '%s\n' "$rows"
)

driver_startup_unavailable() {
    # Report only a fixed category, and only while this submission and GUI
    # still belong to the visit. Never export rejected records or identities.
    portrait_diagnostic_identity && printf 'WEREAD_DRIVER_UNAVAILABLE %s\n' "$1"
}

collect_driver_startup() (
    directory "$lock" && exec 6<"$lock" && portrait_diagnostic_identity || return 1
    if ! rows=$(collect_first_screen); then
        portrait_diagnostic_identity || return 1
        if ! first_screen_direction_path $current >/dev/null; then
            driver_startup_unavailable direction_path_unavailable
        elif ! single "$stage/portrait-notice" || ! notice=$(line "$stage/portrait-notice") ||
            ! printf '%s\n' "$notice" | grep -Eq '^WEREAD_PORTRAIT_NOTICE [0-9]{1,2} [0-9]{1,2} [0-9]{1,2}$'; then
            driver_startup_unavailable launcher_wait_counters_unavailable
        else
            driver_startup_unavailable library_frame_snapshot_unavailable
        fi
        return
    fi
    portrait_diagnostic_identity || return 1
    if ! handoff=$(read_driver_startup_log "$stage/startup-handoff" '^WEREAD_HANDOFF [0-9]+[.][0-9][0-9] [a-z_]+$' 1536 26); then
        driver_startup_unavailable takeover_trace_unavailable; return
    fi
    if ! portrait=$(read_driver_startup_log "$stage/portrait-shell" '^WEREAD_PORTRAIT_SHELL [0-9]+[.][0-9][0-9] [a-z_]+$' 640 8); then
        driver_startup_unavailable portrait_trace_unavailable; return
    fi
    portrait_diagnostic_identity && printf '%s\n' "$rows" "$handoff" "$portrait"
)
