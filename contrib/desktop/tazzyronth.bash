# Shell functions for Tazzyronth. Add to ~/.bashrc:
#   source /path/to/tazzyronth/contrib/desktop/tazzyronth.bash

export TAZZY_HOME="${TAZZY_HOME:-$HOME/.local/share/tazzyronth}"
export TAZZY_CONFIG="${TAZZY_CONFIG:-$TAZZY_HOME/config.toml}"
_tazzyronth_bin="${TAZZY_BIN:-$HOME/.local/bin/tazzyronth}"

# tz <command...>: run any Tazzyronth command from any directory.
tz() { (cd "$TAZZY_HOME" && "$_tazzyronth_bin" "$@"); }

tzs() { tz status; tz farms; }
tzw() { watch -n 2 -t "cd '$TAZZY_HOME' && '$_tazzyronth_bin' status && echo && '$_tazzyronth_bin' farms && echo && '$_tazzyronth_bin' incidents"; }
tzserver() { tz server "$@"; }
tzlog() { tz log "${1:-30}"; }
tztake() { tz takeover "$1"; }
tzback() { tz release "$@"; }
tzadd() { tz add-account "$@"; }
tzimport() { tz import-prism "$@"; }
tzimport_modrinth() { tz import-modrinth "$@"; }
tzexec() { tz exec "$@"; }
tzdash() { xdg-open "$(tz dashboard)"; }
tzprobe() { tz probe "$@"; }              # tzprobe list | tzprobe run <worker> [--dry-run] | tzprobe stop
tzpin() { tz pin "$1"; }
tzunpin() { tz unpin "$1"; }

_tz_complete() {
    local words="status top server restart shutdown refresh farms routes guard dashboard incidents log forget-egress pause resume takeover release pin unpin probe exec complete sneak locate collect inspect approve accept-route set-route close critical backup run login add-account import-prism import-modrinth"
    if [ "$COMP_CWORD" -eq 1 ]; then
        COMPREPLY=($(compgen -W "$words" -- "${COMP_WORDS[1]}"))
    else
        COMPREPLY=($(compgen -W "$(sed -n 's/^id *= *"\(.*\)"/\1/p' "$TAZZY_CONFIG" 2>/dev/null)" -- "${COMP_WORDS[COMP_CWORD]}"))
    fi
}
complete -F _tz_complete tz tazzy tazzyronth
