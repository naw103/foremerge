# Foremerge plugin for Claude Code

Coordinate parallel coding agents, above Git.

Agents publish intent and claim semantic scopes before writing code, so two
plans that cannot both be true collide in a queryable store instead of in your
merge. Local-first, deterministic, no cloud account and no API key.

## What this plugin adds

- The `foremerge` skill, which teaches the agent when to coordinate and what
  the lifecycle boundaries are.
- The Foremerge MCP server, exposing the coordination lifecycle as tools:
  `register_agent`, `publish_intent`, `claim_work`, `check_conflicts`,
  `publish_changeset`, `run_verification`, `accept_changeset`, `record_commit`,
  and the read tools.
- An edit hook: before an edit it reminds each session and subagent once to
  declare its own work, and shows what other agents changed around this
  worktree's open work since the last edit. It never blocks the edit. See
  [Edit hook](#edit-hook).

## Installing

The plugin is catalogued by the marketplace at the root of this repository, so
add the marketplace first and then install by name:

```
/plugin marketplace add naw103/foremerge
```

```
/plugin install foremerge@foremerge
```

The first command registers the catalogue; the second installs the plugin from
it. `foremerge@foremerge` is `<plugin>@<marketplace>`, and both are named
`foremerge` here because this repository publishes one plugin.

## Prerequisites

The plugin does not install the binary, and it does not initialise the
repository. Install the binary first:

```bash
cargo install --locked foremerge
```

Or use the install script:

```bash
curl -fsSL https://foremerge.com/install.sh | sh
```

Then opt the repository into coordination, once per repository:

```bash
foremerge init
```

Foremerge deliberately will not create its store on an agent's initiative.
Whether a repository coordinates is the operator's decision.

## Named verification checks

Acceptance requires a passing run of a check that a human configured. Agents
can run a named check but cannot invent one, which is what keeps agent-reported
test results out of the acceptance path.

```bash
foremerge checks set test -- cargo test --all-targets
foremerge checks set lint -- cargo clippy --all-targets -- -D warnings
```

Substitute your own project's commands. Without at least one named check,
`run_verification` has nothing to run and a ChangeSet cannot be accepted.

## Verifying the setup

```bash
foremerge --json doctor --client claude
```

`git_repository: false` means this is not a Git repository. `database_ok: false`
means the repository cannot coordinate: `database_error` says why, and its code
is `NOT_INITIALIZED` when the repository has simply never run `foremerge init`.
The MCP server starts either way and reports the same reason, so a plugin that
connects is not by itself proof that coordination is active.

## Edit hook

Before every `Edit`, `Write`, `MultiEdit` or `NotebookEdit`, the plugin's
`hooks/edit-reminder.sh` hands the hook input to `foremerge hooks edit`, which
reads the ledger read-only and adds to the agent's context, only when there is
something to say:

- once per session and once per subagent, a reminder to register its own
  agent and publish its own intent with `register_agent` and `publish_intent`;
- what changed around the open work of each agent in this worktree since the
  last edit, such as a HIGH conflict, a message, or related work that landed,
  read at most once every 15 seconds. Each line names the agent it is for.

When `foremerge` is not on `PATH`, the MCP server cannot start either. In a
repository that has run `foremerge init`, the hook then tells the agent and you,
once per session and per subagent, that the plugin cannot coordinate the
session. It does not notice a server that fails for another reason.

It never blocks or fails an edit. It stays silent when the installed release has
no `hooks edit`, when the repository has not run `foremerge init`, and when
anything else goes wrong.

To turn a part off, set `FOREMERGE_EDIT_REMINDER=off` (the reminder and that
warning) or `FOREMERGE_UPDATES=off` in the environment Claude Code runs hooks with, for
example:

```json
{ "env": { "FOREMERGE_UPDATES": "off" } }
```

in `.claude/settings.json`. `FOREMERGE_UPDATES_INTERVAL` sets the seconds
between update reads. Disabling the plugin also removes it.

## Links

- Website: https://foremerge.com
- Repository: https://github.com/naw103/foremerge
- Documentation: https://github.com/naw103/foremerge#readme

Apache-2.0.
