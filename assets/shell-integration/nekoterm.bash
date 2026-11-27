# NekoTerm shell integration for bash (opt-in: nothing is added to your shell unless you source this).
#
#   source /path/to/nekoterm.bash        # put this at the END of ~/.bashrc
#
# It sends two things the terminal already understands, and nothing else:
#   OSC 7    the current directory, as file://host/path (so a new tab or split can open there)
#   OSC 133  prompt marks: A prompt starts, B command line starts, C output starts, D command ended
#            with its exit status (so the terminal can jump between prompts and copy an output)
# Needs bash 4.4 or newer for the C mark (PS0); older versions still send the other marks.

# Only in an interactive shell, and only once.
case $- in *i*) ;; *) return 0 2>/dev/null || exit 0 ;; esac
[[ -n ${__nekoterm_integrated-} ]] && return 0
__nekoterm_integrated=1

# Percent-encode a path byte by byte (everything but letters, digits and / . _ ~ -).
__nekoterm_urlencode() {
    local LC_ALL=C s=$1 out= c i
    for ((i = 0; i < ${#s}; i++)); do
        c=${s:i:1}
        case $c in
        [a-zA-Z0-9/._~-]) out+=$c ;;
        *) printf -v c '%%%02X' "'$c"; out+=$c ;;
        esac
    done
    printf '%s' "$out"
}

# Runs before every prompt. It must be the first thing PROMPT_COMMAND does: it reads $?.
__nekoterm_precmd() {
    local status=$?
    printf '\e]133;D;%s\a' "$status"
    printf '\e]7;file://%s%s\a' "${HOSTNAME:-}" "$(__nekoterm_urlencode "$PWD")"
    return "$status"
}

if [[ ${PROMPT_COMMAND@a} == *a* ]]; then
    PROMPT_COMMAND=(__nekoterm_precmd "${PROMPT_COMMAND[@]}")
else
    PROMPT_COMMAND="__nekoterm_precmd${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
fi

# \[ \] tell readline the marks take no room on the line. B is added to the end of the prompt, so
# the command line starts right after it.
if [[ $PS1 != *'133;A'* ]]; then
    PS1='\[\e]133;A\a\]'"$PS1"'\[\e]133;B\a\]'
fi

# C: printed after Enter, before the command runs (bash 4.4+; not printed for an empty line).
if [[ $PS0 != *'133;C'* ]]; then
    PS0=$PS0'\e]133;C\a'
fi
