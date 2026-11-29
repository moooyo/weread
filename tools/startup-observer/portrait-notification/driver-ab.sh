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

driver_read_refused() {
    printf 'WEREAD_PORTRAIT_READ %s refused %s\n' "$label" "$1"
}

driver_read_phase() {
    printf 'WEREAD_PORTRAIT_READ %s %s\n' "$label" "$1"
}

driver_read_envelope() {
    # Emit only a checkpoint before proving ownership. Nothing from the
    # device filesystem or the live GUI is disclosed until the proof passes.
    driver_read_phase collector || return 1
    owned || { driver_read_refused stage_owner; return 1; }
    portrait_stage=$(stat -c '%d:%i' "$stage") || { driver_read_refused stage_identity; return 1; }
    driver_read_phase entry_guard || return 1
    entry_guard || { driver_read_refused entry_guard; return 1; }
    system_shell || { driver_read_refused shell_identity; return 1; }
    shell_trusted=1
    driver_read_phase submit_anchor || return 1
    portrait_diagnostic_load_anchor || { driver_read_refused submit_anchor; return 1; }
}

driver_frame_binding() {
    # The parent has already proved current. Tie the intermediate reads to
    # that session and the same pinned launcher directory, without rescanning
    # the process table. The full proof runs again before publishing.
    [ "$(stat -c '%d:%i' "$stage")" = "$portrait_stage" ] && [ "$lock" -ef /proc/self/fd/6 ] &&
        absent "$stage/term-intent" && matches "$stage/session" "$driver_session" &&
        matches "$stage/portrait-diagnostic-submit" "$driver_session $portrait_submitted $portrait_observed"
}

driver_final_binding() {
    portrait_diagnostic_identity && [ "$current" = "$driver_session" ] && driver_frame_binding
}

driver_startup_unavailable() {
    # Report only a fixed category, and only while this submission and GUI
    # still belong to the visit. Never export rejected records or identities.
    driver_final_binding || { driver_read_refused gui_recheck; return 1; }
    printf 'WEREAD_DRIVER_STARTUP_SNAPSHOT %s %s %s\nWEREAD_DRIVER_UNAVAILABLE %s\n' \
        "$label" "$portrait_submitted" "$portrait_observed" "$1"
}

# Keep the wire writer in the watched shell; BusyBox can kill only that PID.
# Subshells may finish their captured reads but cannot publish a late snapshot.
driver_startup_snapshot() {
    driver_read_envelope || return 1
    driver_read_phase gui_binding || return 1
    directory "$lock" && command exec 6<"$lock" && [ "$lock" -ef /proc/self/fd/6 ] ||
        { driver_read_refused lock_identity; return 1; }
    portrait_diagnostic_identity || { driver_read_refused gui_binding; return 1; }
    driver_session=$current
    driver_read_phase frame_snapshot || return 1
    if ! rows=$(collect_first_screen); then
        driver_read_phase frame_recheck || return 1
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
    driver_read_phase frame_recheck || return 1
    driver_frame_binding || { driver_read_refused gui_recheck; return 1; }
    driver_read_phase takeover_trace || return 1
    if ! handoff=$(read_driver_startup_log "$stage/startup-handoff" '^WEREAD_HANDOFF [0-9]+[.][0-9][0-9] [a-z_]+$' 1536 26); then
        driver_startup_unavailable takeover_trace_unavailable; return
    fi
    driver_read_phase portrait_trace || return 1
    if ! portrait=$(read_driver_startup_log "$stage/portrait-shell" '^WEREAD_PORTRAIT_SHELL [0-9]+[.][0-9][0-9] [a-z_]+$' 640 8); then
        driver_startup_unavailable portrait_trace_unavailable; return
    fi
    driver_read_phase final_gui || return 1
    driver_final_binding || { driver_read_refused gui_recheck; return 1; }
    printf 'WEREAD_DRIVER_STARTUP_SNAPSHOT %s %s %s\n%s\n%s\n%s\n' "$label" "$portrait_submitted" "$portrait_observed" "$rows" "$handoff" "$portrait"
}
