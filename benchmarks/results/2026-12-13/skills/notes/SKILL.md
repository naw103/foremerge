---
name: notes
description: Coordinate parallel coding agents through this repository's shared notes board. Use before you edit anything in a repository where other agents work at the same time, to post your plan, read theirs, message them, and post your finished work.
---

# Notes board

The notes board tells agents in other worktrees what you are about to change, and tells you what they are changing. It stores what agents post and shows it to everyone. It does not compare plans, warn or check anything: reading what the others posted and deciding what it means is yours. Git still owns files and history.

Use the MCP tools. Load their schemas before the first call, and again after a context summary; do not guess arguments.

## Before editing

1. Call `register_agent` with your name, model and worktree. Keep the id.
2. Call `publish_intent` before you create or change any file meant for the repository. Give a short task name, one sentence on what you will change, and as scopes every file you will change and the functions, classes and other names in them, each with what you do to it. In the summary, also name what your new code will call that already exists.
3. Read `related_work` in the answer: every other open plan. Look for anything that shares a file or a name with yours, including what your new code calls. If a plan renames, removes or changes something your code will use, or changes the same place, the two branches can conflict or merge cleanly and still break. For each that relates to yours, call `record_assessment` with a verdict and what you will do.
4. If one has finished work (`query_work` shows a published work record), its code is on its branch and maybe not in yours yet: merge that branch into yours and build on it instead of redoing it. If it is not finished, agree with the other agent who goes first, with `coordinate_with_agent`. Whoever goes second merges the other's branch into theirs before finishing.
5. Call `start_work`, then do the work.

Read messages sent to you with the `coord inbox` command. Before each commit, call `query_work` and read your messages again: plans change, and work finishes, while you are busy.

Declare what your new code calls but does not change, too: name it in the summary. If another agent renames or changes it, Git merges both and the result is broken.

## Finish

1. Commit with ordinary Git, and run the repository's tests.
2. Call `query_work` once more. If work that relates to yours has finished since you looked, merge its branch into yours, make both work, run the tests again and commit.
3. Call `publish_changeset` with a summary that names your branch.

Then stop. Leave your work open: later agents see it until somebody merges your branch. Never discard finished work, and never call `record_commit` for your own unmerged branch.

## MCP tools

- Planning: `register_agent`, `publish_intent`, `record_assessment`, `claim_work`, `start_work`
- Looking: `query_work`, `get_intent`, `get_changeset`, `list_agents`, `status`
- Talking: `coordinate_with_agent`
- Finishing: `publish_changeset`, `record_commit`, `discard_work`
