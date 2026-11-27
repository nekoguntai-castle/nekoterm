# NekoTerm shell integration for fish (opt-in: nothing is added to your shell unless you source this).
#
#   source /path/to/nekoterm.fish        # put this in ~/.config/fish/config.fish
#
# It sends two things the terminal already understands, and nothing else:
#   OSC 7    the current directory, as file://host/path (so a new tab or split can open there)
#   OSC 133  prompt marks: A prompt starts, B command line starts, C output starts, D command ended
#            with its exit status (so the terminal can jump between prompts and copy an output)
#
# fish 4.0 and newer send both by themselves; this file does nothing there.

status is-interactive; or return 0
set -q __nekoterm_integrated; and return 0
set -g __nekoterm_integrated 1
test (string match -r '^\d+' -- $version) -ge 4 2>/dev/null; and return 0

function __nekoterm_osc7 --on-variable PWD
    printf '\e]7;file://%s%s\a' $hostname (string escape --style=url -- $PWD)
end

function __nekoterm_preexec --on-event fish_preexec
    printf '\e]133;C\a'
end

function __nekoterm_postexec --on-event fish_postexec
    printf '\e]133;D;%s\a' $status
end

# A and B around the prompt the user already has.
if functions -q fish_prompt
    functions -c fish_prompt __nekoterm_orig_prompt
else
    # No prompt function at all: an empty prompt rather than a call to something undefined.
    function __nekoterm_orig_prompt
    end
end
function fish_prompt
    printf '\e]133;A\a'
    __nekoterm_orig_prompt
    printf '\e]133;B\a'
end

__nekoterm_osc7
