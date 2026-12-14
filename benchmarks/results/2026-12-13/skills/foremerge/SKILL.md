---
name: foremerge
description: Coordinate parallel coding agents with Foremerge's local Git-compatible CLI and MCP server. Use when an agent should publish intent before editing, claim semantic scope, detect duplicate or incompatible work, coordinate on durable conflicts, publish a ChangeSet, run a trusted named verification check, accept validated work, or record its Git integration.
---

# Foremerge

Foremerge tells agents in other worktrees what you are about to change, and tells you what they are changing. Git still owns files and history. Two calls cover most work: `begin_work` before you edit, `finish_work` after you commit.

Use the MCP tools. Load their schemas before the first call, and again after a context summary; do not guess arguments. Without MCP, the CLI does the same steps one at a time (below).

## Coordinate before editing

Call `begin_work` before you create or change any file meant for the repository, documents included. Pass your name, model and worktree, a short task name, one sentence on what you will change, and the scopes. It registers you, publishes the plan, claims it and starts it.

- `started: true`: nothing else needs reading. Write code.
- `started: false`: `others` lists open work your plan touches. Read each one, and the branch of any with `code_published`: that code is finished but maybe not in your base yet, so merge it into your branch and build on it instead of redoing it. If a plan has to change, agree with `coordinate_with_agent`. Then call `record_assessment` once for each, with a verdict and an action, and `start_work`.

Keep the `agent_id` and `intent_id` it returns. Follow `next`.

What other agents do to your work arrives as a second text block on later Foremerge calls. Stop and act on a HIGH conflict or a message before editing further.

Declare every file you will change, and the symbols, interfaces and data in it: two plans collide on what they share. Pick the kind by what the key names:

- A path is always `file`, test and configuration files included.
- `symbol` is one code construct, written `symbol:Class::method`. `component` is a larger unit, `domain` a feature area, `infra` build, CI or deployment, `migration` an ordered data change.
- `api` is an entry point that is called (an HTTP route, RPC method, MCP tool or CLI command); `contract` is what is sent, received or emitted across a boundary (a payload, event, protocol or error code).
- `schema` is stored data (a table, column or persisted format).
- `config` is a setting by its key, `env` an environment variable by its name (never its value), `test` a test by its name.
- The operation never goes in the key: `file:src/app.rs=modify`, not `file:src/app.rs:modify`.
- Declare what your new code calls but does not change as `use`, for example `symbol:PaymentService::charge=use`. If another agent changes it, Git merges both without a conflict and the result is broken; with `use` you hear about it.

While only planning, use `check_conflicts` with the summary and scopes: it stores nothing. Give every subagent, session or worktree you hand work to its own agent and intent, and put the ids in its instructions: work that is not declared is invisible to everyone else. If a file changes under you and `query_work` shows no owner, tell the user before you continue, and do not overwrite it.

After a context summary or a resumed session, read your work back before editing: `query_work` with your `agent_id` and `open: true`, `get_intent` for each, and `read_updates` with no cursor.

## Finish

Commit with ordinary Git, then call `finish_work` with your ids and a summary. It publishes the ChangeSet, runs the registered check and accepts the work, and stops at the first step that fails. Fix what `next` names, commit, and call it again. When it lists `merge_first`, another agent finished first and your branch does not merge with theirs or calls what they changed: merge their branch into yours, make both work, commit, and call it again.

Then stop. Finished work stays open and visible to later agents until somebody merges your branch:

- Accepted work needs nothing more from you.
- If it could not be accepted, for example because no check is registered, call `mark_waiting` with a reason that names your branch.
- Never discard finished work, and never record your own unmerged branch as landed: `NOT_LANDED` means exactly that, and needs no action.
- After a merge, call `record_commit` with the branch it was merged into. Work that reached Git without being accepted is closed with `discard_work` and `landed_ref`.
- Work that will never land is closed with `discard_work` and a reason.

## When something blocks you

- A HIGH conflict blocks acceptance. Agree with the other agent first, then one of you calls `resolve_conflict`, naming the message that agreed it. A conflict shared through Foremerge Cloud between two owners also needs the other's `approve_conflict_resolution`, with the same words; `list_conflict_approvals` finds its id. An `eph_*` finding is a what-if and cannot be resolved.
- Overriding a gate, adding or changing a named check, and changing validation exclusions are the user's decisions. Ask; do not do it yourself.
- Work marked `owner_stopped_since`, and ids in `stopped_work`, have had no activity for two hours. To continue one, take it over with `adopt_work` instead of redoing it. `PUBLISHED_CHANGESET` means it may be finished work waiting on review: find out first.
- If your own intent was adopted, the refusal names who has it. Coordinate with that agent; do not take it back.
- `Foremerge unavailable`, `UNSUPPORTED_SCHEMA`, `MIGRATION_REQUIRED` or `LEDGER_REPLACED`: tell the user the error and its remedy. Never delete, edit, reset or migrate the ledger, and do not assume others can see your work.
- `NOT_INITIALIZED`: this repository has not opted in. Say so and stop. Do not run `foremerge init` yourself. `foremerge --json doctor --client all` is read-only and shows the state.
- Connecting or disconnecting Foremerge Cloud (`foremerge cloud login`, `link`, `logout`, `unlink`, `abandon-origin`) is the user's decision. For `CLOUD_SYNC_PENDING`, run `foremerge cloud sync` and retry.
- An error with `defect_report` may be a defect in Foremerge: tell the user and offer them its issue link. Do not file it yourself.

## Command line

```bash
foremerge --json agent register --name payments-agent --model MODEL
foremerge --json intent publish --agent AGENT_ID --task add-paypal \
  --summary 'Add PayPal support to PaymentService' \
  --scope symbol:PaymentService=extend --scope file:src/payments.rs=modify
foremerge --json assess record --agent-id AGENT_ID --intent-id INTENT_ID \
  --related-intent-id RELATED_INTENT_ID --verdict compatible \
  --rationale 'Why both plans can be true' --action proceeding
foremerge --json work claim --agent AGENT_ID --intent INTENT_ID --scope symbol:PaymentService
foremerge --json work start INTENT_ID --agent AGENT_ID
```

Run `foremerge --help` for the rest, including `changeset` to publish, verify and accept, `work wait` and `checks list`.

## MCP tools

- Most work: `begin_work`, `record_assessment`, `start_work`, `finish_work`
- Waiting and closing: `mark_waiting`, `record_commit`, `discard_work`, `adopt_work`
- Agreeing: `coordinate_with_agent`, `resolve_conflict`, `approve_conflict_resolution`, `list_conflict_approvals`
- Looking: `check_conflicts`, `query_work`, `read_updates`, `get_intent`, `get_changeset`, `list_agents`, `status`
- The single steps behind the first two calls: `register_agent`, `publish_intent`, `claim_work`, `publish_changeset`, `run_verification`, `accept_changeset`
