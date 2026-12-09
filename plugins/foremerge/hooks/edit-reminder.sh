#!/bin/sh
# Foremerge edit reminder: a Claude Code PreToolUse hook on Edit, Write,
# MultiEdit and NotebookEdit.
#
# Foremerge only sees work an agent declares. When no agent registered to the
# worktree being edited has an active intent, this adds a short reminder to the
# agent's context naming register_agent and publish_intent, once per session
# and once per subagent. It never blocks and never fails the tool call: every
# path exits 0, and it prints nothing unless it reminds. It stays silent when
# foremerge is not on PATH, when the repository has no Foremerge ledger, and
# when anything else goes wrong. FOREMERGE_EDIT_REMINDER=off turns it off.

case "${FOREMERGE_EDIT_REMINDER:-}" in
  0 | off | OFF | Off | false | no) exit 0 ;;
esac
command -v foremerge >/dev/null 2>&1 || exit 0
# Byte-wise text tools: a multibyte locale makes tr and grep far slower on a
# large write, and nothing here needs one.
LC_ALL=C
export LC_ALL

# The hook input is JSON, read here without a JSON parser. Splitting it at
# commas and braces puts each "name":"value" pair at the start of a line,
# in one linear pass however large the content being written. Text inside a
# string value cannot pass for a field, because its quotes are escaped. A
# value holding a comma, a brace or an escaped quote is cut short or lost,
# which at worst points the query at a parent directory or the session cwd.
fields=$(tr ',{}' '\n\n\n' 2>/dev/null |
  grep -E '^[[:space:]]*"(tool_name|session_id|agent_id|file_path|notebook_path|cwd)"[[:space:]]*:') ||
  exit 0

# The value of the first string field with this name.
field() {
  printf '%s\n' "$fields" |
    sed -n 's/^[[:space:]]*"'"$1"'"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' |
    head -n 1
}

case $(field tool_name) in
  Edit | Write | MultiEdit | NotebookEdit) ;;
  *) exit 0 ;;
esac

session=$(field session_id | tr -cd 'A-Za-z0-9_-')
[ -n "$session" ] || exit 0
agent=$(field agent_id | tr -cd 'A-Za-z0-9_-')
markers="${TMPDIR:-/tmp}"
markers="${markers%/}/foremerge-edit-reminder-$(id -u 2>/dev/null)"
marker="$markers/$session${agent:+-$agent}"
# Already reminded: skip the query, so later edits cost almost nothing.
[ -e "$marker" ] && exit 0

target=$(field file_path)
[ -n "$target" ] || target=$(field notebook_path)
cwd=$(field cwd)

# `intent active` reads the ledger read-only and always exits 0. A foremerge
# too old to have it fails here, and the hook stays silent.
set -- --json
[ -n "$cwd" ] && set -- "$@" --cwd "$cwd"
set -- "$@" intent active
[ -n "$target" ] && set -- "$@" -- "$target"
answer=$(foremerge "$@" 2>/dev/null) || exit 0
case $answer in
  *'"active":false'*) ;;
  *) exit 0 ;;
esac

# Named in the reminder only when it needs no JSON escaping.
worktree=$(printf '%s\n' "$answer" |
  sed -n 's/.*"worktree":"\([^"\\]*\)".*/\1/p')

# One reminder per marker: mkdir is atomic, so parallel edits remind once.
umask 077
mkdir -p "$markers" 2>/dev/null
[ -d "$markers" ] && [ ! -L "$markers" ] && [ -O "$markers" ] || exit 0
mkdir "$marker" 2>/dev/null || exit 0

here="this worktree"
[ -n "$worktree" ] && here="this worktree ($worktree)"
printf '{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"%s"}}\n' \
  "Foremerge: no agent registered for $here has an active intent, so this edit is invisible to every other agent's conflict check. Before changing files meant for the repository, follow the foremerge skill's 'Coordinate before editing' steps: register_agent with this worktree, publish_intent with the scopes you will change, then claim_work and start_work. If you already declared this work, check that your agent was registered with this worktree. This reminder never blocks the edit and appears once per session."
exit 0
