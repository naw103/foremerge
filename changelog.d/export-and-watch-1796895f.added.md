- `foremerge export` writes the coordination record of a branch as Markdown
  that a reviewer can read without installing Foremerge, for example in the
  branch's pull request: its intents and scopes, every finding with its
  severity and how it was assessed and settled, the coordination messages about
  those findings and ChangeSets, each ChangeSet with the checks Foremerge ran,
  and the commits recorded. It covers the current worktree's branch unless
  `--branch`, `--task` or `--intent` names something else, and prints to
  standard output or writes `--output <file>`, replacing a file that is there
  in one step. An unchanged record exports byte for byte. Absolute paths are
  made relative to the repository or withheld, and nothing else is, so read the
  record before you publish it. An adopted intent stays in the record of the
  branch it was published on.
- `foremerge watch` keeps the `status` screen on a terminal, redrawn every two
  seconds or every `--interval` seconds, until Ctrl-C. `--once` prints one
  frame, and `--json` prints each frame as the `status` envelope on its own
  line.
- Both commands only read. They open this machine's ledger read-only and never
  create or migrate one, and `watch` closes it between frames. Neither asks
  Foremerge Cloud for work recorded elsewhere.
