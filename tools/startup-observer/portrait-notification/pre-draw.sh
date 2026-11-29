# Sourced only into disposable launchers by pre_draw.py.
weread_predraw_mark() (
    path=$weread_handoff_stage/startup-predraw-$1
    [ ! -e "$path" ] && [ ! -L "$path" ] || return 0
    stamp=$("$weread_handoff_stage/render-observer" --monotonic-ns 3>&- 6>&- 2>/dev/null) || return 0
    case "$stamp" in ''|0*|*[!0-9]*) return 0;; esac
    [ "${#stamp}" -le 19 ] || return 0
    set -C
    printf 'WEREAD_SHELL %s %s\n' "$stamp" "$1" >"$path" || :
) 2>/dev/null
