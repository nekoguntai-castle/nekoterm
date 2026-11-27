# NekoTerm shell integration for bash (opt-in: nothing is added to your shell unless you source this).
#
#   source /path/to/nekoterm.bash        # put this at the END of ~/.bashrc
#
# It sends two things the terminal already understands, and nothing else:
#   OSC 7    the current directory, as file://host/path (shown in the window title)
#   OSC 133  prompt marks: A prompt starts, B command line starts, C output starts, D command ended
#            with its exit status (so the terminal can jump between prompts and copy an output)
# Needs bash 4.4 or newer for the C mark (PS0); older versions still send the other marks.
#
# How it hooks in: one entry first in PROMPT_COMMAND (reads $? and sends D and the directory) and
# one entry last (puts A and B around whatever PS1 the other entries made, so prompt tools that
# rewrite PS1 on every prompt keep working). Works with PROMPT_COMMAND as a string or as an array
# (bash 5.1+), and under `set -u`.

# Only in an interactive shell, and only once.
case $- in *i*) ;; *) return 0 2>/dev/null || exit 0 ;; esac
[[ -n ${__nekoterm_integrated-} ]] && return 0
__nekoterm_integrated=1

# Percent-encode a path byte by byte (everything but letters, digits and / . _ ~ -) into
# __nekoterm_enc (no subshell: this runs before every prompt).
__nekoterm_urlencode() {
    local LC_ALL=C s=$1 c i
    __nekoterm_enc=
    for ((i = 0; i < ${#s}; i++)); do
        c=${s:i:1}
        case $c in
        [a-zA-Z0-9/._~-]) __nekoterm_enc+=$c ;;
        *) printf -v c '%%%02X' "'$c"; __nekoterm_enc+=$c ;;
        esac
    done
}

# First in PROMPT_COMMAND: it is given the status of the last command.
__nekoterm_precmd() {
    local status=${1:-0}
    printf '\e]133;D;%s\a' "$status"
    __nekoterm_urlencode "${PWD-}"
    printf '\e]7;file://%s%s\a' "${HOSTNAME-}" "$__nekoterm_enc"
    return "$status"
}

# Last in PROMPT_COMMAND: \[ \] tell readline the marks take no room on the line. B is added to
# the end of the prompt, so the command line starts right after it. Done on every prompt because
# a PROMPT_COMMAND that builds PS1 anew drops them.
__nekoterm_marks() {
    local status=$?
    if [[ ${PS1-} != *'133;A'* ]]; then
        PS1='\[\e]133;A\a\]'"${PS1-}"'\[\e]133;B\a\]'
    fi
    return "$status"
}

# PROMPT_COMMAND can reach a child shell through the environment, without these functions: the
# entries ask first, and a shell that lacks them does nothing (and keeps $?).
__nekoterm_first='__nekoterm_s=$?; if declare -F __nekoterm_precmd >/dev/null; then __nekoterm_precmd "$__nekoterm_s"; else (exit "$__nekoterm_s"); fi'
__nekoterm_last='if declare -F __nekoterm_marks >/dev/null; then __nekoterm_marks; fi'

if [[ $(declare -p PROMPT_COMMAND 2>/dev/null) == 'declare -a'* ]]; then
    PROMPT_COMMAND=("$__nekoterm_first" ${PROMPT_COMMAND[@]+"${PROMPT_COMMAND[@]}"} "$__nekoterm_last")
elif [[ -n ${PROMPT_COMMAND-} ]]; then
    # Newlines, not ';': the user's text may end in ';' or '&', or in a comment.
    PROMPT_COMMAND=$__nekoterm_first$'\n'$PROMPT_COMMAND$'\n'$__nekoterm_last
else
    PROMPT_COMMAND=$__nekoterm_first$'\n'$__nekoterm_last
fi

# C: printed after Enter, before the command runs (bash 4.4+; not printed for an empty line).
if [[ ${PS0-} != *'133;C'* ]]; then
    PS0=${PS0-}'\e]133;C\a'
fi
