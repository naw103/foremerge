- `foremerge export` writes the coordination record of a branch as Markdown
  that a reviewer can read without installing Foremerge, for example in the
  branch's pull request: its intents and scopes, every finding with its
  severity and how it was assessed and settled, the coordination messages about
  those findings and ChangeSets, each ChangeSet with the checks Foremerge ran,
  and the commits recorded. It covers the current worktree's branch unless
  `--branch`, `--task` or `--intent` names something else, and prints to
  standard output or writes `--output <file>`. An unchanged record exports byte
  for byte, and absolute paths on this machine are made relative to the
  repository or withheld.
- `foremerge watch` keeps the `status` screen on a terminal, redrawn every two
  seconds or every `--interval` seconds, until Ctrl-C. `--once` prints one
  frame, and `--json` prints each frame as the `status` envelope on its own
  line.
- Both commands only read. They open the ledger read-only, never create or
  migrate one, and `watch` closes it between frames, so it never delays an
  agent's write.
