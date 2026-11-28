# Read only the bounded trial markers from the same live, submitted GUI.
first_screen_direction_path() (
    [ "$#" = 9 ] && token "$5" && matches "$lock/generation" "1:$5" || return 1
    record=$lock/native-portrait-calibration
    stock_private_record "$record" && value=$(line "$record") || return 1
    case "$value" in
        "1:$5:"[UD]:[0-3]) printf '%s\n' 'WEREAD_PORTRAIT_PATH direction_reads' ;;
        *) return 1 ;;
    esac
)

collect_first_screen() (
    directory "$lock" && exec 6<"$lock" && portrait_diagnostic_identity || return 1
    frame_log=$trial/data/logs/application-bootstrap.log
    # The user volume can report mount-derived permissions. Check the
    # owned trial path and its pinned inode, not a POSIX 0600 mode there.
    single "$frame_log" && exec 5<"$frame_log" || return 1
    [ "$frame_log" -ef /proc/self/fd/5 ] || return 1
    # The qualifying submission is already proved. Its existing WAIT may
    # still be in progress. Never ask the driver for another wait or refresh.
    found=0
    for tick in $(seq 1 50); do
        [ "$frame_log" -ef /proc/self/fd/5 ] && [ "$lock" -ef /proc/self/fd/6 ] &&
            absent "$stage/term-intent" || return 1
        stamp=$(stat -Lc '%u:%a:%h:%s' /proc/self/fd/5) || return 1
        case "$stamp" in 0:*:1:*) size=${stamp##*:};; *) return 1;; esac
        [ "$size" -le 16384 ] || return 1
        # The producer can emit the entire trace only after the driver returns.
        if [ "$size" = 0 ]; then usleep 100000 || return 1; continue; fi
        status=0
        marks=$(dd if=/proc/self/fd/5 bs=16385 count=1 2>/dev/null | LC_ALL=C awk -v size="$size" '
            {bytes+=length($0)+1; if(bytes>16384){bad=1; exit}}
            $1=="WEREAD_TRIAL_STARTUP" && $3~/^(rotation_0|rotation_180|library_draw_begin|library_draw_end|framebuffer_write_end|library_send_accepted|library_wait_complete)$/ {
                if(length($0)>100 || ++count>6 ||
                    $0 !~ /^WEREAD_TRIAL_STARTUP [1-9][0-9]* [a-z0-9_]+( [1-9][0-9]*)?$/){bad=1; exit}
                print
                if($3=="library_wait_complete") last++
            }
            END{if(bad) exit 2; if(bytes!=size || !last) exit 1; if(last!=1 || count!=6) exit 2}
        ') || status=$?
        case "$status" in
            0) last=$(tail -c 1 /proc/self/fd/5 | od -An -tu1) || return 1
               if [ "${last##* }" = 10 ] && [ "$(stat -Lc '%u:%a:%h:%s' /proc/self/fd/5)" = "$stamp" ]; then
                   found=1; break
               fi;;
            1) ;;
            *) return 1;;
        esac
        usleep 100000 || return 1
    done
    [ "$found" = 1 ] && [ "$frame_log" -ef /proc/self/fd/5 ] && single "$frame_log" &&
        portrait_diagnostic_identity || return 1
    path=$(first_screen_direction_path $current) || return 1
    notice=$stage/portrait-notice
    single "$notice" && result=$(line "$notice") &&
        printf '%s\n' "$result" | grep -Eq '^WEREAD_PORTRAIT_NOTICE [0-9]{1,2} [0-9]{1,2} [0-9]{1,2}$' &&
        portrait_diagnostic_identity && [ "$frame_log" -ef /proc/self/fd/5 ] &&
        [ "$(stat -Lc '%u:%a:%h:%s' /proc/self/fd/5)" = "$stamp" ] || return 1
    printf '%s\n' "$path" "$result" "$marks"
)
