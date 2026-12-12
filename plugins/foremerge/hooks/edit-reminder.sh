#!/bin/sh
# Foremerge edit hook: a Claude Code PreToolUse hook on Edit, Write,
# MultiEdit and NotebookEdit.
#
# It hands the hook input to `foremerge hooks edit`, which decodes it as JSON
# and does two things, each added to the agent's context only when there is
# something to say:
#
# - Reminder. Foremerge only sees work an agent declares. Each session and
#   each subagent is reminded once to register its own agent and publish its
#   own intent, worded for whether this worktree has any declared work yet.
# - Updates. When another agent has created a HIGH conflict with this
#   worktree's open work, sent it a message, settled one of its conflicts, or
#   landed or dropped related work since the last edit, it says so. It reads
#   at most once every FOREMERGE_UPDATES_INTERVAL seconds (default 15) per
#   session and per subagent, and keeps its place between edits.
#
# When foremerge is not on PATH, the plugin's MCP server cannot start either,
# and nothing else tells anyone. In a repository that has a Foremerge ledger
# the script then says so itself, once per session and per subagent, to the
# agent and to the user.
#
# It never blocks and never fails the tool call: every path exits 0, and it
# prints nothing unless it has something to add. It stays silent when
# foremerge is too old to have `hooks edit`, when the repository has no
# Foremerge ledger, and when anything else goes wrong.
# FOREMERGE_EDIT_REMINDER=off turns the reminder and this warning off,
# FOREMERGE_UPDATES=off the updates.

if command -v foremerge >/dev/null 2>&1; then
    foremerge hooks edit 2>/dev/null
    exit 0
fi

input=$(cat)
case "${FOREMERGE_EDIT_REMINDER:-}" in off) exit 0 ;; esac
common=$(git rev-parse --git-common-dir 2>/dev/null) || exit 0
[ -f "${FOREMERGE_DB:-$common/foremerge/state.sqlite3}" ] || exit 0

# The string value of one top-level key of the hook input. The tool's own
# input is nested in the same JSON and may hold any key, so it has to be told
# apart. Splitting on quotes makes the records alternate between text inside
# and outside strings, which keeps a large edit cheap to read.
top_level() {
    printf '%s\n' "$input" | LC_ALL=C awk -v want="$1" '
        BEGIN { RS = "\"" }
        inside {
            # An odd number of backslashes escapes the quote that ended this.
            escaped = match($0, /\\+$/) && RLENGTH % 2
            # No id is long, so a file being written is not collected.
            if (length(text) < 200) text = text $0 (escaped ? "\"" : "")
            if (escaped) next
            inside = 0
            next
        }
        {
            if (depth == 1 && key == want && want != "") { print text; exit }
            key = (depth == 1 && $0 ~ /^[ \t\r\n]*:[ \t\r\n]*$/) ? text : ""
            depth += gsub(/[{[]/, "") - gsub(/[]}]/, "")
            inside = 1
            text = ""
        }' 2>/dev/null
}

# One warning per session and per subagent. An id with anything but plain
# characters is not used, so the name cannot leave the directory, and mkdir is
# atomic and never follows a link someone left there. When the warning cannot
# be recorded it is given anyway: repeating it is better than losing it.
session=$(top_level session_id)
agent=$(top_level agent_id)
case "$session" in
'' | *[!A-Za-z0-9_-]*) ;;
*)
    case "$agent" in *[!A-Za-z0-9_-]*) agent=other ;; esac
    marker="${TMPDIR:-/tmp}/foremerge-unavailable-$session-$agent"
    [ -d "$marker" ] && exit 0
    # Two edits at once: the one that loses the race finds the directory.
    mkdir "$marker" 2>/dev/null || { [ -d "$marker" ] && exit 0; }
    ;;
esac

cat <<'JSON'
{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"Foremerge unavailable: this repository coordinates its agents through Foremerge, but `foremerge` is not on the PATH Claude Code runs with, so its plugin could not start the server. Unless you have working Foremerge tools from another configuration, this session is not coordinated: other agents cannot see this work, and you have not been told about theirs. In that case tell the user now, and say it again in your final report. Do not report that there are no conflicts, because nothing was checked. Leave the fix to the user: do not install Foremerge and do not touch its ledger."},"systemMessage":"Foremerge is not on PATH, so its Claude Code plugin cannot coordinate this session. Unless Foremerge also reaches this session through another configuration, other agents cannot see this work. Install it or fix PATH, then restart the session."}
JSON
exit 0
