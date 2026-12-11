#!/bin/sh
# Foremerge edit hook: a Claude Code PreToolUse hook on Edit, Write,
# MultiEdit and NotebookEdit.
#
# It hands the hook input to `foremerge hook edit`, which decodes it as JSON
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
# It never blocks and never fails the tool call: every path exits 0, and it
# prints nothing unless it has something to add. It stays silent when
# foremerge is not on PATH or is too old to have `hook edit`, when the
# repository has no Foremerge ledger, and when anything else goes wrong.
# FOREMERGE_EDIT_REMINDER=off turns the reminder off, FOREMERGE_UPDATES=off
# the updates.

command -v foremerge >/dev/null 2>&1 || exit 0
foremerge hook edit 2>/dev/null
exit 0
