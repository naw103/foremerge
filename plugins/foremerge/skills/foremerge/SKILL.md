---
name: foremerge
description: Coordinate parallel coding agents with Foremerge's local Git-compatible CLI and MCP server. Use when an agent should publish intent before editing, claim semantic scope, detect duplicate or incompatible work, coordinate on durable conflicts, publish a ChangeSet, run a trusted named verification check, accept validated work, or record its Git integration.
---

# Foremerge

Use Foremerge at semantic engineering boundaries. Git owns files and commit history; Foremerge owns shared intent, advisory claims, dependencies, conflicts, validation evidence, decisions, and provenance across isolated worktrees.

## Confirm the integration

Prefer MCP tools when they are available. Use the CLI for setup, diagnostics, event watching, and commands not exposed by the client.

```bash
foremerge --json doctor --client all
foremerge --json checks list
```

Read the answer before going further.

- `git_repository: false` means this directory is not a Git repository, so
  there is nothing to coordinate. Say so and stop.
- `database_ok: false` with `database_error.code` `NOT_INITIALIZED` means this
  repository has never run `foremerge init`, so it has not opted into
  coordination. Say so and stop. Do not run `init` yourself: whether a
  repository coordinates is the operator's decision, and a store created on
  your initiative coordinates nothing while looking as though it does.
- `database_ok: false` with any other `database_error` means the store exists
  but cannot be used, for example `UNSUPPORTED_SCHEMA` after a newer build has
  migrated it. Report the error and `next_step` to the user and stop. Do not
  delete, move, or edit the store, and do not run `foremerge ledger reset` or
  `foremerge ledger migrate`: both are one-way decisions for the user. That
  includes `MIGRATION_REQUIRED`, where migrating would lock out every client
  still on an older build.

`doctor` opens the store read-only: it never creates, initializes or migrates
one, and never writes the ledger itself, though SQLite may make and remove its
own `-wal` and `-shm` sidecars while the connection is open. So a false answer
here is trustworthy. A Foremerge tool that answers `Foremerge unavailable: ...`
is the same situation seen from the MCP server: tell the user the error and its
remedy, leave the store and the MCP configuration alone, and do not assume other
agents can see your work. Once the user says it is fixed, call a Foremerge tool
again: the server retries the store and serves normally once it opens, with no
restart. Fixing, initializing or migrating the ledger stays the user's job. So is a tool that starts failing mid-session with
`UNSUPPORTED_SCHEMA` or `LEDGER_REPLACED`: the ledger changed underneath this
session's server, which stops rather than writing to it.

A Foremerge error that carries `defect_report` is a defect in Foremerge itself
when its `confirmed` is true, and may be one when it is false: tell the user and
offer them its prefilled issue link, and do not file the issue yourself.

If the client integration is missing, run the relevant installer from the repository:

```bash
foremerge --json setup codex
foremerge --json setup claude
foremerge --json setup cursor
```

Setup refuses to replace differing skill or MCP entries unless the human explicitly chooses `--force`. No cloud account or API key is required. The coordination database and named-check registry live under Git's common directory, so linked worktrees share coordination without sharing a working tree.

## Coordinate before editing

1. Register this agent with its actual model and worktree.
2. Query expected scopes for active owners and related work.
3. Publish an outcome-oriented intent with semantic scopes and dependencies.
4. Inspect returned findings; use `check_conflicts` for a provisional preflight.
5. Record what you concluded about each `related_work` entry with `record_assessment`, before you write code: a verdict of `conflicts`, `compatible`, `duplicate`, or `depends_on`, and the action you will take (`proceeding`, `rescoping`, `waiting`, or `abandoning`). Work marked `owner_stopped_since` needs none unless a conflict against it is listed in `conflicts`; assess work marked `waiting_on_human` like live work.
6. Claim the scopes. Claims are leased advice, never locks. Before a long test run or wait, claim again with a longer `lease_seconds`, up to 24 hours.
7. Start the claimed work before implementation.

Load Foremerge's tool schemas before the first call, and again after a context
summary: tools/list, or your client's tool search. Do not rebuild arguments from
memory. `record_assessment` requires `action` and `claim_work` requires `scopes`,
and a guessed call is refused with `INVALID_INPUT`. That error names each field
and what it takes; send what it names instead of guessing again.

After a context summary or a resumed session, read your work back before
editing again: `query_work` with your `agent_id` and `open: true`, `get_intent`
for each intent (its `assessments` hold what you decided, such as `waiting`),
and `read_updates` with no cursor for what other agents did since you
registered.

What other agents change around your work arrives as a second text block on
your Foremerge calls, and before your next edit through the Claude Code
plugin's hook: a HIGH conflict their publish created, a message, a conflict of
yours they resolved, related work that landed. Read it, and stop to act on a
HIGH conflict or a message before editing further.

This applies before creating or changing any file meant to land in the
repository, not only code: new files included, build and test output excluded.
Plans, specs, runbooks, and other documents get the same steps, with `file:`
scopes when nothing more semantic fits. Documents are often rewritten wholesale,
and two overlapping rewrites rarely merge cleanly; when they do, the result can
silently contradict itself.

When you are only planning and not yet writing anything, run `check_conflicts`
with the plan's summary and the scopes it would declare, operations included. It
stores nothing, and it runs the same comparison as publishing: overlapping
scopes, not only identical ones, and what each plan does to them. `query_work`
matches a scope exactly, so on its own it can miss related work; use it to read
what is in flight on a scope you already know. Do not publish an intent for a
plan that may never be carried out; publish when you commit to the work or start
writing the plan document itself.

Foremerge only sees agents that coordinate. If a file you have not touched
changes under you and `query_work` shows no owner for it, tell the user before
you continue, and do not overwrite that change.

Delegated work coordinates too. Before you hand work to a subagent, another
session or another worktree, give it its own agent and intent: register and
publish for it, or tell it to, and put the agent and intent ids in its
instructions. One undeclared participant hides its work from everyone else's
publish, so two agents can build the same change at once with neither warned.

Prefer semantic scopes such as `symbol:PaymentService`, `api:POST /payments`, `schema:billing.payments`, or `contract:payments.provider`; file scopes are weaker evidence of a collision, so declare a file scope as well, not instead.

Pick the kind by what the key names:

- A path is always `file`, test and configuration files included. Only `file` scopes are compared with what a ChangeSet changed, so a path under any other kind covers nothing: it shows as drift beside your other `file` scopes, or goes unchecked when you declare none.
- `api` is an entry point that is called (an HTTP route, RPC method, MCP tool or CLI command); `contract` is what is sent, received or emitted across a boundary (a payload, event, protocol or error code). A command is `api`; the event it emits is `contract`.
- `schema` is stored data (a table, column or persisted format); a message in flight is `contract`.
- `config` is a setting by its key, `env` an environment variable by its name (never its value), `test` a test by its name.
- `symbol` is one code construct; `component` a larger unit by name; `domain` a feature area, never a ticket id; `infra` build, CI or deployment; `migration` an ordered data change.
- The operation never goes in the key: `file:src/app.rs=modify`, not `file:src/app.rs:modify`.
- Declare what your new code calls but does not change as `use`, for example `symbol:PaymentService::charge=use`. If another agent renames or changes it, Git merges both and the result is broken; with `use` you hear about it before you write code.

Write a method as `symbol:Class::method`. `symbol:Class.method` is read the same way only when the method name starts with a lowercase letter or `_`; otherwise the dot reads as a namespace separator, so `symbol:Class.Method` matches as `symbol:method` and loses its class.

A durable `cfl_*` conflict can be linked to `coordinate_with_agent` and resolved with `resolve_conflict`. An `eph_*` preflight is intentionally not stored: publish/claim first to obtain a durable finding, or send an unlinked message.

A conflict shared through Foremerge Cloud whose two intents have different owners also needs an approval, and a message never counts as one. One owner calls `approve_conflict_resolution` with the exact resolution and rationale; the other sends the same words to `resolve_conflict` with that `apr_*` id in `approval_ids`. `list_conflict_approvals` finds the id. Without it the call is refused with `APPROVAL_REQUIRED`, and with different words with `APPROVAL_MISMATCH`. A local conflict needs no approval.

`CLOUD_SYNC_PENDING` means Cloud's copy of a shared conflict has not arrived yet: run `foremerge cloud sync`, then retry. Connecting or disconnecting a repository is the user's decision, so never run `foremerge cloud login`, `link`, `logout`, `unlink` or `abandon-origin` yourself.

CLI equivalent:

```bash
foremerge --json agent register --name payments-agent --model MODEL
foremerge --json intent publish --agent AGENT_ID --task add-paypal \
  --summary 'Add PayPal support to PaymentService' \
  --scope symbol:PaymentService=extend \
  --scope contract:payments.provider=extend
foremerge --json assess record --agent-id AGENT_ID --intent-id INTENT_ID \
  --related-intent-id RELATED_INTENT_ID --verdict compatible \
  --rationale 'Why both plans can be true' --action proceeding
foremerge --json work claim --agent AGENT_ID --intent INTENT_ID \
  --scope symbol:PaymentService
foremerge --json work start INTENT_ID --agent AGENT_ID
```

## Publish, verify, and accept

Conflicts are not delivered as push notifications: a later publish by another agent can create a conflict against your intent after your own publish returned `conflicts: []`. Re-run `check_conflicts` (CLI: `foremerge --json conflicts check --intent-id INTENT_ID`) before publishing a ChangeSet and again before requesting verification. `start_work` and `publish_changeset` responses also include an `open_conflicts` snapshot for your intent. Pass an intent id only via `intent_id`/`--intent-id`; the free-form `intent` text field rejects id-shaped input.

Commit a clean candidate with ordinary Git, then:

1. Call `publish_changeset` with implementation, dependency, decision, and provenance evidence. Pass `base_ref` when you know the true diff base (for example your branch's fork point); otherwise Foremerge derives it from the candidate commit's first parent.
2. Call `run_verification` with a configured check name such as `test`.
3. Resolve any persisted HIGH conflict you are a party to, only after real agreement with the other party; name the agreeing coordination message in the rationale. A Cloud-shared conflict may also need the other owner's approval, as described above. Acceptance overrides are operator actions, available on the CLI and the HTTP API and rejected over MCP: ask a human operator instead of overriding yourself.
4. Call `accept_changeset`; it must match the clean Git commit and passing fingerprint.
5. Land the accepted commit through ordinary Git or a pull request.
6. After the merge, call `record_commit` with the branch it was merged into. If somebody else merges later, stop after step 4: accepted work stays visible to other agents until then.

Every completed validation is retained. A result made stale by a concurrent
revision or generated untracked output is non-authoritative and cannot satisfy
acceptance; inspect it with `foremerge --json changeset attempts CHANGESET_ID`.
Only a human/operator may configure `validation-exclusions`. Never add or widen
those rules from an agent workflow; there is deliberately no MCP mutation tool.

`run_verification` deliberately accepts a check name, not raw argv. Named checks are trusted local code configured outside the MCP call, for example by a repository maintainer:

```bash
foremerge checks set test -- cargo test --all-targets
foremerge checks set lint -- cargo clippy --all-targets -- -D warnings
```

Do not add or replace named checks unless the user has authorized that repository configuration. If a check you need is not configured, ask a human operator to configure it rather than provisioning it yourself. Checks are repository-scoped: the registry lives under Git's common directory and the commands refuse to run outside a Git repository. Agent-reported tests on `publish_changeset` are provenance only and never satisfy acceptance.

Acceptance creates `refs/foremerge/accepted/<changeset-id>`; it does not merge code. `record_commit` refuses your own unmerged branch with `NOT_LANDED`, because recorded work disappears from what later agents are told. That refusal needs no action: leave the work accepted, and do not discard it.

## Close, abandon, or inspect work

Close every intent before you stop, unless its work is finished and waiting to merge. An intent never closes itself: one left open keeps reading as work in progress and is compared against every later intent on the same scopes. `record_commit` closes accepted work. Close anything else with `discard_work`:

- Work that should not land: pass a reason.
- Work that reached Git without passing a named check, so it cannot be accepted (the repository has no check registered, or a human committed it for you): pass `landed_ref` as well (CLI: `--landed REF`), naming the commit or branch it landed in. Foremerge refuses a ref that does not contain your published candidate, or that only your own branch holds (`NOT_LANDED`: use `mark_waiting` until it is merged), and records one that landed. The intent still ends `DISCARDED`: this says where the work went, not that it was verified.

Either way it preserves history, releases claims, and dismisses linked blockers; it does not delete a worktree or reset Git.

Work that is finished but not yet in Git, such as a branch waiting for review or work a human will commit, stays open. Publish a ChangeSet for it and name the branch in its summary, then, before your session ends, mark it with `mark_waiting` and a reason saying what it waits for (CLI: `foremerge work wait INTENT_ID --agent AGENT_ID --reason TEXT`). Marked work is never treated as stopped: later agents find it in `related_work` with `waiting_on_human`, findings against it are recorded, and nobody can adopt it. Unmarked, it reads as stopped once its claims lapse and nothing happens on it for two hours, and then records no conflicts below HIGH. Accepted work counts as waiting without a mark. Close it when it lands, with `record_commit` or with `discard_work` and `landed_ref`. If you published the ChangeSet before the work was committed, publish a revision from the clean, committed worktree first: a ChangeSet published with uncommitted changes can be neither accepted nor closed as landed, even after someone commits those changes. Discarding it earlier hides it from every later agent while the code still sits on the branch. If you pick it up again, pass `waiting: false` to `mark_waiting` (CLI: `foremerge work resume`); claiming it resumes it too. If a person rejects accepted work, close it with `discard_work` and a reason: it will never land, and until then it blocks work that conflicts with it.

`publish_intent` marks related work that nobody has touched for two hours with `owner_stopped_since`. Liveness is per intent: claims and renewals, assessments, ChangeSets and validation runs on it count, and calls about other work do not. That work needs no assessment unless a conflict against it is listed in `conflicts`, and findings below HIGH against it are not recorded as conflicts unless there is activity on it again. If you are continuing it, take it over with `adopt_work` (CLI: `foremerge work adopt`) instead of duplicating it, giving a reason. Adoption is refused while the intent holds a live claim, while its agent is still calling Foremerge, and while it is marked as waiting on a human. It is also refused with `PUBLISHED_CHANGESET` when the intent has a published ChangeSet, because that may be finished work waiting on review: find out first, and pass `allow_published_changeset` (CLI: `--allow-published-changeset`) only if its agent really stopped. That flag waives nothing else. Work shared through Foremerge Cloud cannot be adopted yet (`CLOUD_SHARED_INTENT`): publish a new intent for it instead. Adopted work keeps its status but not its claims, so claim again before editing.

If one of your own writes is refused because your intent was adopted, the refusal names the agent that took it, when, and its reason. Do not try to take it back: coordinate with that agent, or publish a new intent for other work.

Use `query_work` for current semantic state, `coordinate_with_agent` for durable proposals, and these CLI commands when needed:

```bash
foremerge --json agent list
foremerge --json intent show INTENT_ID
foremerge --json changeset show CHANGESET_ID
foremerge --json changeset attempts CHANGESET_ID
foremerge --json conflicts detections CONFLICT_ID
foremerge --json coordinate inbox --agent AGENT_ID
foremerge --json updates --agent AGENT_ID
foremerge --json events list
foremerge --json events audit
foremerge --json graph
foremerge --json status
foremerge work watch
```

The corresponding MCP reads are `list_agents`, `get_intent`, `get_changeset`,
`read_updates` and `status`; prefer them when available.

## MCP tools

The complete lifecycle surface is:

- `register_agent`, `query_work`, `publish_intent`, `check_conflicts`
- `record_assessment`, `claim_work`, `start_work`, `coordinate_with_agent`
- `resolve_conflict`, `approve_conflict_resolution`, `list_conflict_approvals`
- `publish_changeset`, `run_verification`, `accept_changeset`
- `record_commit`, `discard_work`, `mark_waiting`, `adopt_work`
- `list_agents`, `get_intent`, `get_changeset`, `read_updates`, `status`

Do not expose the optional HTTP daemon beyond loopback, treat heuristic suggestions as authoritative architecture, accept stale evidence, delete coordination state, or use Foremerge to bypass ordinary Git review and integration.
