# Agent client setup

Foremerge ships one workflow skill and one stdio MCP server for Codex, Claude
Code, and Cursor. The skill teaches the coordination lifecycle; MCP gives the
client typed operations against the repository's shared Foremerge state.

## Install one client

Run setup from the Git repository the agents will coordinate:

```bash
foremerge setup codex
foremerge setup claude
foremerge setup cursor
```

Or configure all three:

```bash
foremerge setup all
foremerge doctor --client all
```

Setup initializes Foremerge state if needed and reports every file or client
registration it changed. New MCP entries use an absolute binary and repository
path; the installer also accepts an existing entry that is verifiably current:
its command is an absolute path to an existing `foremerge` executable and any
`--cwd` argument points at this repository. A bare or relative command is not
current, because the MCP client would resolve it in its own `PATH` and working
directory rather than this process's. That includes the portable `.mcp.json`
and `.cursor/mcp.json` templates tracked in a source clone, so running setup in
a clone reports its MCP entry as stale and rewrites it with absolute paths under
`--force`. Setup is idempotent when installed content is current.

Setup pins the absolute path of the binary that ran it, and keeps an existing
entry that already names another current `foremerge` binary. Each client report
names the binary that client will launch as `mcp_command`. When `foremerge` on
your shell's `PATH` resolves to a different file, setup warns and names both,
because a shell and the clients would then run different builds, and once a
newer build migrates the ledger an older one cannot open it. Setup compares the
paths only; it never runs the other binary.

Every installed skill file ends with a managed stamp naming the release that
wrote it and a digest of the instructions above it. Upgrading Foremerge
therefore replaces its own unedited skill file in place, with no `--force`:
the digest proves nothing was changed after Foremerge wrote it. A file whose
body no longer matches its own stamp was edited, and is never replaced without
`--force`. A file already carrying this release's instructions is left exactly
as it is, stamped or not, so a source clone's tracked skill files are not
rewritten.

Setup never replaces an edited skill file or a differing `mcpServers.foremerge`
entry by default; a stale entry (moved repository, deleted binary) is refused
rather than reported as configured. Inspect the existing content first; use
`--force` only when replacing it is intentional. Use `--skip-mcp` to install
the skill without changing MCP configuration.

`setup all` attempts every requested client even when one fails: the report
lists each client's result, failed clients carry an `error` field, and the
command exits nonzero if any client failed.

## What each client receives

| Client | Skill | MCP configuration |
| --- | --- | --- |
| Codex | `.codex/skills/foremerge/SKILL.md` | Registered as `foremerge` through `codex mcp add` |
| Claude Code | `.claude/skills/foremerge/SKILL.md` | Project `.mcp.json` |
| Cursor | `.cursor/skills/foremerge/SKILL.md` | Project `.cursor/mcp.json` |

Codex's CLI stores MCP registrations in user-global configuration, not in the
repository, so Foremerge uses the supported `codex mcp` command rather than
editing that file directly. Setup reports this one out-of-repository write as
`Codex user-level configuration (codex mcp)`. If the Codex CLI is unavailable,
setup still installs the repository skill and returns the exact registration
command as its next step.

That one registration serves every repository. It carries no `--cwd`: Codex
spawns stdio MCP servers in the directory it was launched from, so the server
resolves its repository from there, the way git resolves one from the directory
you run it in. Running `foremerge setup codex` in a second repository is a
no-op, and a Codex session started in any repository coordinates that
repository.

Setup replaces an earlier pinned registration, one carrying a `--cwd`, without
`--force`: that form was written by Foremerge and pins Codex to a single
repository. Any other `foremerge` entry, including one an operator disabled,
is refused unless you pass `--force`.

Start Codex inside a repository. Launched anywhere else the server has no
repository to resolve and every tool call fails with `INVALID_INPUT` naming the
directory, rather than coordinating against a store created beside it.

Claude Code and Cursor use project JSON files. Foremerge merges only the
`mcpServers.foremerge` entry and preserves other top-level keys and servers.
The source repository also includes portable project templates. Entries created
in other repositories use an absolute binary and `--cwd` path to avoid
worktree-dependent launch behavior.

## Verify discovery

Run a targeted diagnostic:

```bash
foremerge --json doctor --client claude
foremerge --json doctor --client cursor
foremerge --json doctor --client codex
```

Each client report separates:

- whether the client executable is available;
- whether the skill exists and matches this Foremerge release;
- whether its MCP entry is configured; and
- the next corrective command.

A client can still read a project skill when its desktop or CLI executable is
not on the shell `PATH`; in that case the diagnostic remains not ready because
Foremerge cannot verify the executable.

Restart or reload the client after changing project MCP configuration. Then ask
it to use Foremerge for parallel work. Codex can explicitly invoke
`$foremerge`; Claude Code exposes the project skill as `/foremerge`; Cursor
discovers the project skill from its skills directory and selects it from the
description when the task matches.

## Worktrees and clones

Setup configures only the checkout it runs in. Every linked worktree, and every
other clone, is a separate checkout: a worktree created after you ran setup has
no skill and no project MCP file, so its agents get no Foremerge tools and
nothing reports an error. The ledger itself is shared, because it lives in
Git's common directory, so only the client files need repeating.

- Run `foremerge setup <client>` inside each worktree an agent will work in.
  For Codex this installs the worktree's skill; its MCP registration is
  user-level and already serves every checkout.
- Do not commit the files setup generates (`.mcp.json`, `.cursor/mcp.json`).
  They carry absolute paths to this machine's binary and to this checkout as
  `--cwd`, so every clone and worktree that checks them out starts a server
  bound to the checkout that wrote them, or one that fails to start on another
  machine.

`foremerge doctor --client <client>` reports these cases:

- In a worktree with no configuration for the client, while the repository has
  other worktrees, the client's `next_step` names the setup command to run in
  this worktree and any other worktree that is configured.
- When a project MCP file's `--cwd` (written `--cwd PATH` or `--cwd=PATH`)
  names a different repository, the client's `mcp_config_warnings` says its
  server would read and write that repository's ledger. When it names another
  worktree of this repository, which shares the ledger, the warning says so in
  those terms.
- When a project MCP file whose entry pins an absolute path is tracked by Git,
  `mcp_config_warnings` says to stop tracking it. A pinned `--cwd` binds every
  clone and worktree to one checkout's ledger; a pinned binary alone binds
  only the machine, so the warning says which. The portable templates in this
  source repository pin no path and are not reported.

Every one of these warnings also appears in the report's top-level `warnings`.
They are warnings only: setup still writes absolute paths, and nothing stops
the generated files being committed.

## Configure verification policy

MCP does not accept an arbitrary command from an agent. A trusted maintainer
defines named argv checks in repository-private Foremerge state:

```bash
foremerge checks set test --timeout-seconds 600 -- cargo test --all-targets
foremerge checks set lint -- cargo clippy --all-targets -- -D warnings
foremerge checks list
```

Agents call `run_verification` with `{"changeset_id":"chg_...","check":"test"}`.
The command, timeout, output, exit status, duration, and exact candidate
fingerprint are recorded by Foremerge. The registry is shared across linked
worktrees through Git's common directory and is not committed to source.

Named checks are an interface boundary, not a sandbox. They execute with the
Foremerge process's local permissions. Review them like any other repository
automation.

## The Claude Code edit hook

Foremerge only sees work that an agent declares, and one agent that skips it
hides its work from everyone else's conflict check. And an agent that is busy
editing does not call Foremerge, so it can miss a conflict another agent just
created with its work. The Claude Code plugin in `plugins/foremerge` ships a
`PreToolUse` hook on `Edit`, `Write`, `MultiEdit` and `NotebookEdit` for both.
Hooks run for subagents too. Before an edit, the hook runs:

```bash
foremerge hook edit
```

which reads Claude Code's hook input on stdin as JSON and adds to the agent's
context, each only when there is something to say:

- **A reminder**, once per session and once per subagent, to register its own
  agent and publish its own intent. When no agent registered with the edited
  file's worktree has an active intent, it says the edit is invisible to every
  other agent. When some agent has, it says that another agent's intent does
  not cover this session's or this subagent's work, because Foremerge cannot
  tell which agent a session is.
- **Updates**: what changed around the open work of every live agent in this
  worktree since the last edit, such as a HIGH conflict another agent's publish
  created, a message, a conflict they resolved, or related work they landed or
  dropped. Each line names the agent it is for, because the hook cannot tell
  which of them is editing. It reads them with `foremerge updates` (see
  [Updates](protocol.md#updates)) at most once every
  `FOREMERGE_UPDATES_INTERVAL` seconds (default 15) per session and per
  subagent, and keeps its place for each agent between edits, also when the
  session moves between repositories. It shows at most 8 entries and counts the
  rest.

Both read the ledger read-only and never create or migrate one. A linked
worktree and the main checkout are different worktrees, and an agent
registered without a worktree counts for none.

The hook never blocks an edit. It makes no permission decision and exits 0 on
every path. It prints nothing when `foremerge` is not on `PATH`, when the
installed release has no `hook edit`, when the repository has no Foremerge
ledger, or on any other error. Context added before an edit reaches the agent
with that edit's result, so it changes what the agent does next, not the edit
already sent. Edits made through a shell command are outside its matcher, and
a reminder is not proof that the agent declared anything.

Each edit costs one `foremerge` process, which runs one `git` process and
reads the ledger when it has something to check. Its markers and read
positions live in a private directory under `$TMPDIR/foremerge-edit-hook-<uid>/`.

To turn a part off, set `FOREMERGE_EDIT_REMINDER=off` or `FOREMERGE_UPDATES=off`
in the environment Claude Code runs hooks with, for example under `env` in
`.claude/settings.json`. Disabling the plugin removes the hook along with its
MCP server and skill, and `"disableAllHooks": true` turns off every hook.
`foremerge setup` installs no hooks, so Codex, Cursor and a Claude Code
configured by `foremerge setup claude` get neither; agents there still receive
updates with their Foremerge MCP calls.

## Source clone versus installed binary

A source clone contains native skill and MCP template files so its own agents
can coordinate immediately. The Rust package embeds the canonical skill, so a
binary installed through Cargo can install the same content into any other
repository with `foremerge setup`.

The generated MCP command runs `foremerge --cwd /absolute/repository mcp`.
MCP is a direct stdio adapter over the shared SQLite store and does not require
the optional HTTP daemon.

## Repair or remove

If a diagnostic reports stale content, rerun the matching setup command. The
diagnostic's `next_step` names `--force` only when setup would otherwise refuse,
which for a skill file means it was edited after Foremerge wrote it. Inspect the
diff before forcing in that case.

To remove an integration:

- remove only the client's `skills/foremerge` directory;
- remove only `mcpServers.foremerge` from Claude or Cursor JSON; and
- run `codex mcp remove foremerge` for Codex.

Do not delete the complete shared client configuration file. Removing client
integration does not delete Foremerge's SQLite state, accepted Git refs, or
event history.
