# NekoTerm shell integration for zsh (opt-in: nothing is added to your shell unless you source this).
#
#   source /path/to/nekoterm.zsh         # put this at the END of ~/.zshrc, after your prompt theme
#
# It sends two things the terminal already understands, and nothing else:
#   OSC 7    the current directory, as file://host/path (so a new tab or split can open there)
#   OSC 133  prompt marks: A prompt starts, B command line starts, C output starts, D command ended
#            with its exit status (so the terminal can jump between prompts and copy an output)

# Only in an interactive shell, and only once.
[[ -o interactive ]] || return 0
(( ${+__nekoterm_integrated} )) && return 0
typeset -g __nekoterm_integrated=1

# Percent-encode a path byte by byte (everything but letters, digits and / . _ ~ -).
__nekoterm_urlencode() {
    emulate -L zsh
    local LC_ALL=C s=$1 out= c h i
    for (( i = 1; i <= ${#s}; i++ )); do
        c=${s[i]}
        case $c in
        [a-zA-Z0-9/._~-]) out+=$c ;;
        *) printf -v h '%%%02X' "'$c"; out+=$h ;;
        esac
    done
    print -rn -- "$out"
}

__nekoterm_osc7() {
    print -rn -- $'\e]7;file://'"${HOST}$(__nekoterm_urlencode "$PWD")"$'\a'
}

# Runs first among the precmd functions: it reads $?.
__nekoterm_precmd() {
    local s=$?
    print -rn -- $'\e]133;D;'"$s"$'\a'
    __nekoterm_osc7
    return $s
}

# Runs last: puts the A and B marks around whatever prompt the theme set (%{ %} = takes no room).
__nekoterm_prompt() {
    if [[ $PS1 != *'133;A'* ]]; then
        PS1=$'%{\e]133;A\a%}'"$PS1"$'%{\e]133;B\a%}'
    fi
}

# C: after Enter, before the command runs.
__nekoterm_preexec() {
    print -rn -- $'\e]133;C\a'
}

precmd_functions=(__nekoterm_precmd ${precmd_functions:#__nekoterm_precmd})
precmd_functions+=(__nekoterm_prompt)
preexec_functions+=(__nekoterm_preexec)
chpwd_functions+=(__nekoterm_osc7)
