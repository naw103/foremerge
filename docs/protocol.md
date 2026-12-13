# Coordination protocol

Foremerge publishes semantic events at useful engineering boundaries. It does
not transmit keystrokes or synchronize working files.

```text
Agent -> Task -> Intent -> Claim -> Scope -> Dependency
      -> ChangeSet -> Test -> Result -> Decision -> Provenance
```

The protocol is transport-neutral. Foremerge presents it through the `foremerge`
CLI, a local JSON API, and an MCP server over standard input/output.

## Protocol principles

1. Git owns code and durable commit history.
2. Agents work in isolated worktrees.
3. Semantic claims are advisory and leased, never file locks.
4. Conflicts should be visible before implementation completes.
5. Tests validate Foremerge's recorded worktree fingerprint, not an intent
   description.
6. Integration decisions retain agent, model, task, rationale, validation, and
   Git provenance.
7. Every mutation produces an append-only semantic event.

## Operation sequence

A normal session uses these domain operations:

```text
register_agent
publish_intent
check_conflicts
claim_work
query_work
coordinate_with_agent as needed
publish_changeset
validate changeset
resolve or explicitly override blocking conflicts
accept changeset
integrate with ordinary Git or a pull request
record the integration commit
```

Over MCP, two tools run most of that sequence. `begin_work` registers,
publishes, claims and starts; `finish_work` publishes the ChangeSet, validates
and accepts. They apply the same rules as the single steps, and stop where one
of those would have stopped the agent: see
[The short path](mcp-setup.md#the-short-path).

The complete lifecycle and core read parity are available through 25 MCP tools:

- `accept_changeset`
- `adopt_work`
- `approve_conflict_resolution`
- `begin_work`
- `check_conflicts`
- `claim_work`
- `coordinate_with_agent`
- `discard_work`
- `finish_work`
- `get_changeset`
- `get_intent`
- `list_agents`
- `list_conflict_approvals`
- `mark_waiting`
- `publish_changeset`
- `publish_intent`
- `query_work`
- `read_updates`
- `record_assessment`
- `record_commit`
- `register_agent`
- `resolve_conflict`
- `run_verification`
- `start_work`
- `status`

The MCP server speaks protocol revisions `2026-07-28` and `2025-11-25` and
decides which applies for each request, so clients of either revision can share
one server process. [MCP setup](mcp-setup.md#transport-smoke-test) describes
how a request is assigned to a revision and what each method returns in each.

`run_verification` accepts only a trusted check name from repository-private
Foremerge configuration, as does the HTTP API's validate operation. Only the
CLI retains direct argv validation. Consult [MCP setup](mcp-setup.md), [agent client setup](agent-clients.md),
and [JSON API](json-api.md) for the exact shipped surfaces.

## CLI surface

The executable has three global options: `--json`, `--database <path>` (also
available as `FOREMERGE_DB`), and `--cwd <directory>`. Global options precede
the command. The command tree is:

```text
foremerge init
foremerge setup codex|claude|cursor|gemini|copilot|opencode|goose|all
foremerge doctor [--client codex|claude|cursor|gemini|copilot|opencode|goose|all]
foremerge daemon [--bind <address>] [--no-auth]
foremerge mcp
foremerge checks set|list|remove
foremerge validation-exclusions show|set
foremerge agent register|list
foremerge intent publish|show|active
foremerge work claim|query|start|adopt|wait|resume|watch|discard
foremerge updates [--agent <id>]... [PATH] [--after <cursor>] [--limit <n>]
foremerge conflicts check|list|detections|resolve
foremerge changeset publish|show|attempts|validate|validate-pair|pairs|accept|commit
foremerge coordinate send|inbox
foremerge events list|audit
foremerge graph
foremerge status
foremerge demo [--keep]
foremerge watch [--interval <seconds>] [--once]
foremerge export [--branch <name> | --task <name> | --intent <id>] [--output <file>]
foremerge worktree create
foremerge hooks install|uninstall|status|edit
foremerge request get|post <path>
```

Use `foremerge <family> <command> --help` for argument spelling. In particular,
actor flags use `--agent` in the domain CLI, while HTTP/MCP JSON uses
`agent_id`. `coordinate inbox` accepts the agent id either positionally or via
`--agent`; if both are given they must agree. `work watch` is polling over the
event query; it is not a streaming transport. `request` is an authenticated
local HTTP escape hatch, not another implementation of the service.

`demo` ignores the global options. It plays the PaymentService example in a
sandbox it creates under the system temporary directory and removes at the
end of a normal run or a handled failure, ignores `--cwd`, `--database` and
`FOREMERGE_DB`, and never reads or writes the repository it is run from.
Every Git command it runs, including the service's, ignores global and system
Git configuration and hooks. The sandbox uses the advisory verification
policy. `--keep` leaves the sandbox for inspection. With `--json` it returns a
summary: `sandbox`, `sandbox_removed`, `database`, `ignored_options`,
`verification_policy`, `finding` (`id`, `kind`, `severity`, `scope`,
`explanation`, `against_agent`), `assessment` (`verdict`, `action`) and
`acceptance` (`changeset_id`, `accepted`, `code`, `message`).

`intent active [PATH]` says whether an agent registered with the worktree
holding `PATH` (default `--cwd`) has an intent that is not ACCEPTED,
COMMITTED or DISCARDED. It reads the ledger read-only, never creates or
migrates one, and always exits 0: when it cannot answer, `active` is null and
`unavailable` gives the code and reason. `updates` and `hooks edit` are
described under [Updates](#updates).

`agent list`, `intent show <INTENT_ID>`, `changeset show <CHANGESET_ID>`, and
`status` have read-only HTTP and MCP equivalents. This keeps agents from
scraping events or graph output merely to recover typed current state.

`status` is also the human overview: one screen listing active agents,
intents grouped by lifecycle status, unexpired claims, OPEN or COORDINATING
conflicts with both parties named, and ChangeSets grouped by status with ids
for the non-terminal ones. All sections come from a single read transaction,
so they describe one consistent moment. The default output is aligned plain
text; `--json` returns the same typed report in the standard envelope.

`status` stays small however long the ledger's history grows. Every count is
complete, but each list holds at most 25 entries and the report says how many
it left out (`agents_omitted`, `claims_omitted`, `conflicts_omitted`, and
`omitted` on each intent and ChangeSet group). The intent groups share one
limit: attended work comes first, then the rest newest first. Work is
attended when something happened on it within two hours, it holds a live
claim, or it is finished work waiting on a human; see
[Conflict detection](conflict-detection.md#work-nobody-is-doing-any-more).
Work waiting on a human carries `waiting_on_human`, with how long it has
waited, and each group counts it. COMMITTED and DISCARDED intents are counted
and not listed. Conflicts are listed when they are HIGH or when an unfinished
party is attended, HIGH ones first, within the same limit; those below HIGH
where no party is attended are only counted, in `conflicts_on_stopped_work`,
and clear when that work is closed with `discard_work`. A listed conflict
names each party's agent and intent and the overlapping scope; `get_intent`
has each party's full scope list.
`wait_cycles` lists open intents that are each waiting on the other, which is
how a stalled negotiation shows up, with `wait_cycles_omitted` past the limit;
the plain-text screen shows that section only when there is a cycle. Use `query_work`, `list_agents`, and
`foremerge conflicts list --status OPEN` and `--status COORDINATING` for the
entries a list left out.

`status` also lists, in `proceeded_past_findings`, open work that started or
was accepted past findings its owner had not assessed, within the same limit
and with `proceeded_past_findings_omitted` for the rest. See
[Notices](#notices). The text screen shows that section only when it has
entries.

`watch` and `export` are views for people, and both only read. They open the
ledger read-only, never create or migrate one, refuse a ledger at another
schema or bound to another repository the way other commands do, and append no
event. Like `doctor`, a read-only reader of the WAL-mode ledger can leave
SQLite's empty `-wal` file and its `-shm` index beside it; they hold no ledger
data, and the next command that writes removes them. Neither has an MCP or
HTTP equivalent. Both show the ledger on this machine: neither asks Foremerge
Cloud for anything, so work recorded elsewhere appears only once this ledger
holds it.

`watch` is the `status` screen redrawn every few seconds (`--interval`, 2 by
default) until Ctrl-C, which exits with success. Each frame opens the ledger,
reads one snapshot and closes it again, so the view holds nothing open between
frames. It redraws with plain ANSI sequences only
when standard output is a terminal; piped output gets one frame after another.
`--once` prints a single frame, and `--json` prints each frame as the `status`
envelope on its own line. It is not `work watch`, which polls the event log.

`export` writes the coordination record of a branch as Markdown that a
reviewer can read without Foremerge, for example in a pull request: the
intents with their scopes and rationale, every finding with its severity, how
each was assessed and settled, the coordination messages about those findings
and ChangeSets, each ChangeSet with the checks Foremerge ran and the tests its
agent reported, and the commits recorded. An intent also shows that it is waiting
on a person, with the reason, and each time it went ahead past findings it had
not assessed.

It covers the current worktree's branch by default: the intents published by an
agent that registered on that branch, and those with a ChangeSet published from
it. An intent another agent adopts stays with the branch it was published on.
`--branch`, `--task` (a task name or id) and `--intent` select something else. The
other party to a finding is named by intent id and agent name only, and a message
linked to neither a finding nor a ChangeSet in the record is left out.

It prints to standard output, or writes `--output <file>`; `--json` returns the
Markdown with counts of what it holds. A file that is already there is replaced
in one step and never written into. The ledger and the files beside it are
refused, also through a symbolic link or, on macOS and Linux, a hard link.

An absolute path in ledger text is shown relative to the repository when it lies
inside one of its worktrees, and replaced with `[path outside the repository]`
otherwise: Unix paths, `~/` paths, Windows drive and network paths, and `file:`
URLs. This is decided from the text alone, so a record reads the same wherever it
is exported, and what could be a path or something else is withheld. A route is
kept where the text shows it is one: after a method, as in `POST /orders`, with a
parameter, as in `/orders/:id`, or as an `api` scope. A path with spaces is
recognized whole only inside quotes or as a file scope; unquoted, the words after
the first space stay.

**Withholding paths is not secret scrubbing.** Summaries, rationales, messages,
reasons and check commands are shown as agents wrote them. Read the record
before you publish it.

Sections and lists have a fixed order and the Markdown carries no clock time or
event number, so an unchanged record exports byte for byte.

## Agent registration

Registration input contains:

```json
{
  "name": "payments-stripe",
  "model": "optional model identifier",
  "capabilities": ["rust", "payments"],
  "worktree": "/absolute/or/relative/path"
}
```

Foremerge records Git branch and head when it can resolve the selected
worktree. The returned agent ID is required for actor-owned operations.

Register once per agent session rather than sharing one identity among multiple
parallel workers.

## Intent publication

An intent is useful before code exists:

```json
{
  "agent_id": "agt_...",
  "task": "payments-provider",
  "summary": "Replace PaymentService with StripePaymentService",
  "rationale": "Move the existing implementation behind Stripe",
  "scopes": [
    {"kind": "symbol", "key": "PaymentService", "operation": "replace"},
    {"kind": "domain", "key": "payments", "operation": "modify"}
  ],
  "depends_on": [],
  "metadata": {}
}
```

Each declared scope carries the operation this intent performs on it. `add`,
`extend` and `modify` preserve what other work depends on; `replace`, `remove`,
`rename` and `migrate` do not. `use` says that this intent's code relies on the
scope and leaves it as it is, so the agent hears when another plan changes it.
The operation is declared rather than inferred
from the summary, because the agent knows which it means and English paraphrase
is not recoverable by keyword matching. An intent commonly treats its scopes
differently, which is why the operation belongs on the scope.

Publication persists the intent, updates the semantic graph, appends an event,
and checks it against active work. The response returns the intent, any
immediately detected conflicts, and `related_work`: other agents' active
intents that touch this one, each overlapping scope carrying both declared
operations and how they interact.

The response also carries `warnings`, advisory notes about the intent
itself, when there is something to say. Two are always checked:

- No scopes declared. No scope-based conflict can be detected for such an
  intent: it can be matched to other work only by summary similarity, which
  can raise a duplicate-work warning but never a HIGH finding, so its
  ChangeSet passes the conflict gate with nothing to compare.
  It is still published, because it may be a planning placeholder.
- A key that ends with an operation, such as `file:src/app.rs:modify`, which
  never meets `file:src/app.rs`. The warning names that key and the operation
  to declare in its own field (see [Scope kinds](#scope-kinds)).

A repository can opt in to a third, for a symbol that appears nowhere in the
agent's worktree. None of them refuses the publish.

`depends_on` takes intent ids. Each must name an intent that exists, or the
publish is refused with `INVALID_INPUT` naming every unknown id, so a typo or
a package name cannot pass for a dependency. One naming a DISCARDED intent is
kept, with a warning that the work it stood for will not land. Repeated ids
are stored once. Acceptance does not enforce `depends_on`: to make acceptance
require another intent's work, list its id in the ChangeSet's `dependencies`
as well.

Publication records the commit the plan was made against: the publishing
agent's worktree `HEAD`, stored as `metadata.base_commit`. A caller that knows
its true base, such as a branch's fork point, can set that key itself, and it
is kept. Nothing is recorded for an agent without a worktree or a commit.

Publishing is idempotent for a retry. When an agent publishes on a task with
the same summary, the same scopes and operations, each declared or inferred as
before, and the same `depends_on` as an intent of its own that is still
active, the response returns that intent
with a warning, stores nothing new, and lists its stored conflicts and its
`related_work` again, for a caller whose first response was lost. Rationale
and metadata are not compared, and the stored ones stand. A `depends_on`
naming that intent itself is refused with `INVALID_INPUT`, because an intent
cannot depend on itself. Any other difference makes the publish new work,
including an operation now written out that was inferred before: declaring
`=replace` is new evidence, so it is compared afresh and can assert a HIGH
finding the inferred intent could not. Matching is by content while the
earlier intent is active, not by a durable key, so a retry after it closes, or
from a newly registered agent, publishes new work.

An agent's own intents on one task are not compared as a pair. Two that
overlap are one plan published twice, not two agents colliding, so nothing is
recorded between them, and the later publish warns that the agent already
published the earlier one on this task and should discard one of the two with
`discard_work`. The same holds for a what-if `check_conflicts` on a published
intent and for the findings recorded when a silent agent returns. A different
agent on the same task, or the same agent on another task, is compared as
usual. Intents on one task with no overlap raise nothing at all, so a task can
still be split into separate intents.

Foremerge states what overlaps. Whether that constitutes a conflict, a
duplicate or a dependency is a judgement about intent, and the agent doing the
work records it:

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "related_intent_id": "int_...",
  "verdict": "conflicts",
  "rationale": "Their replacement removes the extension point this intent needs",
  "action": "rescoping"
}
```

`verdict` is one of `conflicts`, `compatible`, `duplicate`, or `depends_on`.
`action` is one of `proceeding`, `rescoping`, `waiting`, or `abandoning`. The
assessment is stored, linked in the graph, and appended to the event log, so a
later reader sees not only that two intents overlapped but what was decided and
why.

The answer is the stored assessment. When its action is `waiting` and the
intent it waits on is already waiting, directly or through other intents, on
this one, the answer also carries `wait_cycle`: the intents in the loop, the
`waiting` assessments that make it, and a message naming them. `status` lists
every open cycle in `wait_cycles`. See
[Wait cycles](conflict-detection.md#wait-cycles).

### Scope kinds

The CLI string parser, the MCP schema and the HTTP API recognize these scope
kinds. Each one names one sort of thing:

| Kind | What it names |
| --- | --- |
| `symbol` | A named code construct: a type, function, method or member, written Class::method. |
| `api` | An entry point that is called: an HTTP route such as POST /orders, an RPC method, an MCP tool or a CLI command. |
| `schema` | A stored data structure: a table, column, index or persisted document format. |
| `config` | A configuration setting, by its key, such as services.mail.driver. The file that holds it is a file scope. |
| `infra` | Build, CI, deployment or runtime infrastructure: a pipeline, container, server or queue. |
| `test` | A test, suite or fixture, by its name, such as CheckoutTest::refund. The test file is a file scope. |
| `migration` | A named, ordered change between versions of stored data or a format. |
| `env` | An environment variable, by its name and never its value. |
| `file` | A repository-relative file or directory path. Every path is a file scope, tests and configuration files included. |
| `component` | A unit of implementation larger than one symbol: a module, service, UI component or subsystem, by name. |
| `contract` | What is sent, received or emitted across a boundary that both sides depend on: a payload, event, message format, protocol, error code or provider interface. |
| `domain` | A product or feature area that spans components, such as payments. Not a ticket or issue id. |

Where two kinds seem to fit, these rules decide:

- A path is always `file`. The ChangeSet scope check and directory
  containment read only `file` scopes, so a test file or configuration file
  declared under another kind covers nothing: it is reported as drift when the
  intent declares other `file` scopes, and the changed files go unchecked when
  it declares none. Declare the path as `file` and, when it helps, the test or
  setting by name as well.
- `api` is what is called; `contract` is what is sent, received or emitted.
  A desktop app command is `api` and the event it emits is `contract`; a
  webhook's route is `api` and its payload is `contract`.
- `schema` is data at rest; a message in flight is `contract`.
- An environment variable is `env`, never `config`.
- The operation is never part of the key. Send it in its own field, or after
  `=` on the CLI: `file:src/app.rs=modify`, not `file:src/app.rs:modify`.
  `publish_intent` and `claim_work` warn about a key that ends with an
  operation name, or with `create` or `delete`, after `=` or after a single
  `:`. The `:` form is not read on `symbol` or `api` keys, where
  `Cart::remove` and a custom method such as `POST /v1/jobs/{id}:cancel` are
  real names. The key is stored as written.

These meanings are fixed from 1.0. A kind may be added in a minor release; an
existing kind keeps what it names. A client reading scopes from the API should
accept a kind it does not know.

Canonical comparison lowercases both kind and key. The stored key spelling is
retained for display; parsed kinds are normalized to lowercase. CLI, MCP, and
structured HTTP inputs all reject empty or unknown scope kinds.

## Claims

A claim request identifies the owning agent, intent, semantic scopes, optional
reason, and lease duration:

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "scopes": [{"kind": "symbol", "key": "PaymentService"}],
  "reason": "changing the provider boundary",
  "lease_seconds": 3600
}
```

The result includes created claims, overlap warnings, and
`"advisory_only": true`. Overlap never means ownership was acquired exclusively.
A claimed key that ends with an operation adds a `scope_warnings` entry, the
same text `publish_intent` returns; `warnings` holds conflicts, so these live
in their own field.

## Work queries

Work can be filtered by agent, status, scope, `open`, and result limit
(default 50, at most 500). `open` keeps only intents that are neither
COMMITTED nor DISCARDED, and applies before the limit, so an agent's open work
is never crowded out by its finished work; `query_work` with an `agent_id` and
`open` lists an agent's own open intents. The scope filter matches on the canonical alias, not the full name:
an intent matches when one of its declared scopes, or any claim it has ever
held, reduces to the same alias as the queried scope. Kind and key compare
case-insensitively, and a symbol key is reduced to `container::member` with
any namespace or path prefix dropped, so `symbol:Report::render` finds intents
declaring `App\Billing\Report::render` or `App\Admin\Report::render`. Other
kinds compare the whole key. See
[Scope matching](conflict-detection.md#scope-matching).
Each result joins the intent to its agent, recorded claims, latest ChangeSet ID
and object, reverse dependent intent IDs, and count of open or coordinating
conflicts.

This supports questions such as:

- Who is changing this symbol or contract?
- What is about to change?
- Is another agent solving the same task?
- Which work currently has unresolved conflicts?

Dependency and provenance questions can also use the semantic graph snapshot.

## Conflict preflight

`check_conflicts` takes one of three inputs:

| Input | What it returns | Ids |
| --- | --- | --- |
| `intent_id` alone | the stored OPEN or COORDINATING conflicts on that intent | stable `cfl_` ids |
| `intent_id` with non-empty `scopes` | a what-if comparison of that intent's summary with the given scopes in place of its own | new `eph_` ids on every call |
| `intent` text with `scopes` | a what-if comparison of work not yet published | new `eph_` ids on every call |

A what-if check lets an agent ask “will this collide?” before publishing work,
or before changing an intent's scopes. It stores nothing, so its `eph_` ids are
refused by `coordinate_with_agent` and `resolve_conflict`.

Reports include the number of intents examined, structured findings, a blocking
boolean, the active policy, and two markers:

- `ephemeral`: `true` for a what-if comparison, whose ids are valid for that
  response only, and `false` for the stored read, whose ids are durable.
- `as_of_event`: the ledger's latest event sequence number, read in the same
  transaction as the findings. It is the `seq` that `GET /v1/events` and
  `foremerge work watch` use. Every write that changes a conflict, an intent
  or a claim appends an event, so two reads with the same value saw the same
  conflict state, and a larger value is a later state. It is comparable only
  within one ledger: `foremerge ledger reset` starts a new event chain.

Every finding includes evidence and a suggested coordination action. See
[Conflict detection](conflict-detection.md).

An id-shaped value (`int_` followed by 32 hexadecimal characters) passed as
free-form `intent` text is rejected with `INVALID_INPUT` instead of being
compared as prose, because that comparison would silently return a false
all-clear; pass ids as `intent_id` (CLI: `--intent-id`).

Conflicts are detected when the *later* intent publishes, so the earlier
publisher's own publish response legitimately reported no conflicts. Re-run
`check_conflicts` before publishing a ChangeSet and before requesting
verification; `start_work` and `publish_changeset` responses also include an
`open_conflicts` snapshot (count, ids and `as_of_event`) for the acting intent.
On those write responses `as_of_event` already includes the write's own events.
`get_intent` (CLI `intent show`) and `status` carry `as_of_event` too, read in
the same transaction as their conflict lists.

`get_intent` (CLI `intent show`, `GET /v1/intents/{id}`) also returns `base`
when the intent has a recorded base commit and its owner has a worktree:

```json
{
  "base_commit": "4f1c...",
  "head": "9b2e...",
  "moved": true,
  "commits_since_base": 3,
  "commits_touching_scopes": 1
}
```

`commits_since_base` counts the commits on the owner's `HEAD` that are not in
the base, and `commits_touching_scopes` those of them that change one of the
intent's declared `file:` scopes; it is absent when the intent declares none.
Git cannot tell the agent's own commits from anyone else's, so both counts
include them. The field is advisory: it is left out when either commit cannot
be read, and for ACCEPTED, COMMITTED and DISCARDED work.

## ChangeSet publication

A ChangeSet captures a useful semantic boundary rather than every edit:

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "summary": "Introduce PaymentProvider and add Stripe implementation",
  "files": ["src/payments.rs"],
  "symbols": ["PaymentProvider", "StripePaymentProvider"],
  "contracts": ["payment-provider"],
  "dependencies": [],
  "tests": [
    {"command": "cargo test", "status": "passed", "summary": "unit suite"}
  ],
  "decisions": [
    {
      "title": "Use a provider trait",
      "rationale": "Allows Stripe and PayPal to coexist",
      "alternatives": ["replace PaymentService directly"]
    }
  ],
  "provenance": {"prompt_id": "local-task-42"},
  "git_ref": "HEAD",
  "base_ref": "optional true diff base commit",
  "worktree": "/repo/worktrees/stripe"
}
```

Foremerge resolves Git context where possible and stores a fingerprint. The
`tests` array is agent-reported history. An executed validation is a separate
record and is the evidence used by the acceptance gate.

Every completed command also creates an immutable validation-attempt record.
The attempt is marked `authoritative` only when the same ChangeSet revision is
still current, its lifecycle remains validation-eligible, and the post-command
snapshot has the expected fingerprint. Stale attempts retain output, observed
fingerprint, changed-path diagnostics, and policy digest but cannot gate
acceptance. List them with `changeset attempts` or the matching HTTP read.

Generated untracked validation output may be excluded only by an operator-owned
ruleset under Git's common directory. Its normalized digest is part of the
fingerprint, exclusions never apply to tracked changes, and MCP has no mutation
surface. See [ADR 0001](adr/0001-validation-exclusion-rules.md).

The stored `base_ref` is the commit the candidate is diffed against, and
`provenance.git.diff_hash` is a SHA-256 over the actual `git diff <base>
<candidate>` patch bytes. When the caller omits `base_ref` the base is derived
from the candidate commit's first parent (a root commit is diffed against the
empty tree). `provenance.git.base_resolution` records how the base was chosen
(`caller_supplied`, `first_parent`, `root_commit`, `shallow_boundary`, or
`unborn_worktree`), and a caller-supplied base equal to the candidate itself is
rejected, so a non-merge commit with changes never records an empty-diff hash.

A candidate at a shallow clone's boundary is not a root commit even though Git
reports it without parents; Foremerge records `shallow_boundary` and falls
back to the snapshot content hash for `diff_hash` rather than misrecording
`root_commit`. Pass `base_ref` explicitly (after fetching the true base) to
get a real commit-range diff hash from a shallow clone.

### What identifies the code

A ChangeSet records what an agent said it did, and where Git was when it said
so. Only some of that locates the code:

- `provenance.git.candidate` is the full hash of the commit the ChangeSet was
  published against: the one `git_ref` named, or else the worktree's `HEAD`. It
  never changes. It is `null` when the repository had no commit yet.
- `provenance.git.head` is the worktree's `HEAD` at that moment. It differs from
  the candidate when the caller passed another `git_ref`. The worktree facts
  below describe `head`, not the candidate.
- `provenance.git.dirty` says whether Git reported changes in the worktree that
  were not committed. When it is `true`, some of the described work may be in no
  commit. The `fingerprint` covers those changes, so it can show that the
  worktree is unchanged, but nothing can be recovered from it. Such a ChangeSet
  can be published and validated, never accepted or closed as landed.
- `dirty: false` does not count files Git ignores, or untracked files the
  operator's validation exclusions cover. The second kind is listed in
  `provenance.git.excluded_paths`.
- `git_ref` moves: it is what the caller gave at publish, stored as written and
  so possibly the word `HEAD`, or else the worktree's `HEAD` commit; then the
  accepted commit; then the landing commit. Read `provenance.git.candidate`,
  `accepted_commit` or `integration_commit` when you mean one of them.
- `files`, `symbols` and `summary` are the agent's own description. Compare
  them with `provenance.scope_check`, which reads the changed files from Git.

So a published ChangeSet is not by itself proof that a commit contains the
work. An agent that published before it had changed anything, or from the wrong
worktree, names a commit that is not its own, with `dirty: false`. Two things
hint at that, and neither is proof. `scope_check` shows it when that commit
touched files outside the declared scopes. And the candidate can equal the
intent's `metadata.base_commit`, which normally means the commit was there
before the work was declared; a caller may set that field itself, and Foremerge
keeps what it was given without checking it. Foremerge reports neither as an
error, and does not store the patch.

The publish response also carries `open_conflicts` (count and ids of OPEN or
COORDINATING conflicts touching the intent at that moment, and the
`as_of_event` they were read at), so a publisher
learns about conflicts that later publishes created against it.

### Scope check

The ChangeSet's `provenance.scope_check` compares what the ChangeSet changed
with the `file:` scopes its intent declared. It is written at publish, so the
publish response, `get_changeset` and the `changeset.published` event all
carry the same object, in that one place:

```json
"scope_check": {
  "advisory": true,
  "changed_files": ["README.md", "src/payments.rs"],
  "empty_changeset": false,
  "scope_drift": ["README.md"],
  "scope_unmet": ["file:docs/payments.md"],
  "not_checked": [
    {
      "subject": "symbol:PaymentProvider",
      "reason": "only file: scopes are compared with the changed files; a symbol scope cannot be mapped to files without a language adapter"
    }
  ]
}
```

- `changed_files` is derived from Git, never from the request's `files`: every
  path the candidate commit changed against the same base `diff_hash` measures
  (a rename counts as its old and its new path), plus every uncommitted change
  in the worktree, untracked files included and excluded generated files left
  out.
- `scope_drift` lists changed files that no declared `file:` scope covers. A
  scope covers a path when it is that path or a directory above it on a
  path-segment boundary, so `file:src/` and `file:src` cover `src/a.rs` while
  `file:src/a` does not cover `src/ab.rs`. Paths compare case-insensitively, as
  file scopes do everywhere. A declared key has surrounding whitespace trimmed,
  `\` read as `/` and a leading `./` ignored; a changed path is compared
  exactly as Git reports it, so ` a.txt` is not `a.txt` and `a\b.rs` is not
  `a/b.rs`. Glob characters are compared literally.
- `scope_unmet` lists declared `file:` scopes, as `file:KEY`, that no changed
  file falls under: what work that stopped halfway looks like from its
  declaration.
- `empty_changeset` is `true` when the ChangeSet changed no files.
- `not_checked` says what was not compared and why: each non-file scope, since
  symbols, routes and the other kinds cannot be mapped to files without a
  language adapter; `scope_drift` when the intent declares no `file:` scope,
  in which case `scope_drift` and `scope_unmet` are `null` rather than listing
  every file; and `changed_files` when the committed part could not be read,
  such as at a shallow clone boundary without `base_ref`, in which case every
  other field is `null`.

`null` means not computed; an empty list means computed and found nothing. All
three findings are advisory. They never refuse a publish and never gate
validation or acceptance.

Work spread over several commits and published without `base_ref` is measured
against its last commit only, like `diff_hash`, so pass the fork point as
`base_ref` or the earlier commits' files go unseen and their scopes can look
unmet.

On acceptance, the exact validated hash is stored as `accepted_commit` and
mirrored by `refs/foremerge/accepted/<changeset-id>`. Recording a later landing
stores `integration_commit`; it does not overwrite the accepted pin. The landing
must have `accepted_commit` in its history or, after a squash or rebase merge,
hold every change the candidate made; the ChangeSet's `provenance.integration`
and the `changeset.committed` event say which in `method` (`ancestor` or
`content`). See [Git integration](git-integration.md#recording-the-landing-commit).

Two advisory checks follow a recorded landing and never refuse it or change
its state. `provenance.integration.added_lines` counts whether the lines the
ChangeSet added since its recorded base are still in the landing commit,
compared per file as a multiset, ignoring whitespace-only differences and
blank lines. It is a hint: a clean count does not prove the work survived.
`provenance.integration.intent_trailers` lists the landing
commit's `Foremerge-Intent` trailers. The `record_commit` response carries a
`warnings` array when either finds something: `dropped_lines`, naming each
file and how many of its added lines are missing, and
`intent_trailer_mismatch`, when the trailers name only other intents. Lines
can change for good reasons after acceptance and anyone can write a trailer,
so both ask for a look rather than proving a fault. See
[Git integration](git-integration.md#after-the-record-dropped-lines-and-intent-trailers).

`foremerge hooks install` adds an opt-in `prepare-commit-msg` hook that writes
those trailers: one per intent under way in the committing worktree. It is
provenance, not attestation, never blocks a commit, and does nothing in a
repository without a ledger. See
[Git integration](git-integration.md#the-commit-hook-opt-in).

Publishing again after `PROVISIONAL` or `VALIDATED` creates a new ChangeSet with
`supersedes_changeset_id`, marks the previous record `SUPERSEDED`, and returns
the intent to `PROVISIONAL`.

## Pair validation

Two pieces of work can each pass their own check and still be wrong together:
one renames something the other has just started to call. Each ChangeSet's own
validation runs on its own tree, so neither sees it. Pair validation runs a
trusted named check on Git's merge of the two candidates, before either lands:

```console
foremerge changeset validate-pair <CHANGESET_ID> <OTHER_CHANGESET_ID> --check <name>
```

1. Both ChangeSets must be `PROVISIONAL`, `VALIDATED` or `ACCEPTED`, belong to
   different intents, and have been published from a commit. A ChangeSet
   published with uncommitted changes is refused, because no commit holds
   what it published. Each side's candidate is its accepted commit once it has
   one, otherwise the commit it was published from.
2. The two commits are merged with `git merge-tree --write-tree`, which needs
   Git 2.38 or newer. That is Git's own merge, with the repository's merge
   configuration and drivers; Git chooses the merge base as `git merge`
   would. Nothing checked out anywhere changes.
3. If the merge conflicts, that is the result, `MERGE_CONFLICT`, with the
   conflicting paths. The check does not run.
4. Otherwise the merged tree is recorded as a throwaway commit whose parents
   are the two candidates, checked out with hooks disabled in a new private
   directory under the system temporary directory, and the check runs at its
   root.
5. The checkout and its worktree registration are removed, after a failed or
   timed-out check and after an error too, and then the result is recorded. No
   agent's worktree is read or written.

Only Foremerge being killed outright, or the machine stopping, can leave the
checkout behind. It is then a directory named `foremerge-pair-` and a random id
in the system temporary directory, and `git worktree list` shows it. Remove that
one with `git worktree remove --force --force <path>`; nothing refers to it.

Git's own steps run the repository's merge drivers and checkout filters, so each
step is stopped after 10 minutes with `RESOURCE_LIMIT`. A separate checkout
keeps the two pieces of work apart from everyone else's files. It is not a
sandbox: the check and those programs run with your permissions. When
Foremerge runs from a Git hook, the variables that name the hook's repository,
worktree and index are not passed on to Git or to the check.

The check runs under the rules `run_verification` applies. Only a name from
the trusted registry of the repository the store is bound to is accepted; the
command never comes from the caller, on the CLI included. It runs at the root
of the tree it verifies, with the registered timeout, the same bounds on
output, and its whole process group killed on timeout. It must start with no
excluded generated files present and must leave the merged tree's fingerprint
unchanged. A check that changes the tree produces a `STALE` result, kept but
not authoritative, and the command fails with `STALE_CHANGESET`, as
`run_verification` does. The checkout is new, so gitignored dependency
directories and build caches in agents' worktrees are not in it; a check that
needs them fails here, and every pair pays for a full, cold run.

| `outcome` | Meaning |
| --- | --- |
| `PASSED` | The merge is clean and the check passed on it: evidence that the two can coexist, for example behind a `compatible` assessment. |
| `FAILED` | The merge is clean and the check failed on this merged tree. That is all it says: see below. |
| `MERGE_CONFLICT` | Git could not merge the two candidates. The check did not run. |
| `STALE` | The check changed the merged tree while it ran, so its result says nothing about the merge. |

`FAILED` does not say why. Work that was already broken on its own fails merged
too, and so does a check that needs something a new checkout does not have. Call
it an interaction between the two only when the same check passes on each side
alone, under the same conditions. Foremerge does not run those two for you, and
`authoritative` does not stand in for them: it says that the result is about the
merged tree as Git made it, not what caused it.

`PASSED`, `FAILED` and `MERGE_CONFLICT` are all answers, so the command exits 0
and a script has to read `outcome`. `STALE` exits nonzero, and so does a pair
that could not be run.

The result carries its `pvl_` id; both `changesets`, each with its intent,
agent, status and the `commit` that was merged; the `check` name and
`command`; `overlap`, which lists every finding recorded between the two
intents in any status and the `shared_paths` both candidates changed, each
relative to its own diff base; `merge`, with the merge bases, whether it was
`clean`, the merged `tree` the check ran on, the throwaway `commit`, and any
`conflicted_paths`; and `passed`, `exit_code`, the last 16 KiB of `stdout` and
`stderr`, `duration_ms`, `authoritative`, `stale_reason` and `run_at`. For
comparing runs it also carries the check's `timeout_seconds`, the
`exclusion_ruleset_digest` in force and the `excluded_paths` present at the end.

A pair with no finding and no shared path is still run, and its empty `overlap`
says so. When each side passes the same check alone, a failure there is
something conflict detection did not see.

The result is recorded in two places. The event log gets a
`pair_validation.completed` event whose entity is the `PairValidation` result,
with no agent id, carrying the result with SHA-256 digests in place of
`stdout` and `stderr`. The graph gets a `Result` node holding the full result,
linked from both ChangeSet nodes by `PAIR_VALIDATION` edges.
`foremerge changeset pairs <CHANGESET_ID>` lists every result a ChangeSet was
part of, newest first, `STALE` ones included.

Pair validation is evidence and does not gate acceptance. It changes neither
ChangeSet nor intent. A `PASSED` pair does not satisfy either side's
acceptance gate, which reads only that ChangeSet's own validations, and a
`FAILED` pair blocks neither. Act on a failure the way you act on a finding:
assess it, message the other agent, and rescope or resolve. Pair validation is
available on the CLI only; it has no MCP tool or HTTP route yet. Its
end-to-end tests do not cover Windows.

## Coordination messages

Agents can send a durable message referencing a conflict or ChangeSet:

```json
{
  "from_agent_id": "agt_stripe",
  "to_agent_id": "agt_paypal",
  "conflict_id": "cfl_...",
  "message": "Let's introduce PaymentProvider first; I will own the trait."
}
```

This operation records coordination and provenance. It does not interrupt or
control the target process; the target sees the message in its
[updates](#updates).

## Updates

Everything another agent does around your work is already in the event log:
a conflict its publish or claim created with your intent, a message it sent
you, a conflict of yours it resolved or dismissed (over MCP either party may
resolve a conflict alone), its assessment of your intent, related work it
accepted, landed or discarded, and an adoption of your intent. `read_updates`
(MCP), `GET /v1/agents/{id}/updates` and `foremerge updates` read those events
back for one agent's open intents, oldest first, and leave out what that agent
did itself.

```json
{
  "entries": [
    {
      "kind": "conflict",
      "at": "2026-12-11T20:43:10Z",
      "event_id": "evt_...",
      "agent_id": "agt_alpha",
      "intent_id": "int_alpha",
      "other_intent_id": "int_beta",
      "other_agent_id": "agt_beta",
      "conflict_id": "cfl_...",
      "severity": "HIGH",
      "conflict_kind": "destructive_vs_additive",
      "scope": { "kind": "symbol", "key": "Ledger::append" },
      "summary": "HIGH destructive_vs_additive conflict cfl_... on symbol:Ledger::append detected against your intent int_alpha with int_beta (agent agt_beta)."
    }
  ],
  "next_cursor": "u1.2401.5b0e8c41d7f2",
  "more": false
}
```

Entry kinds:

| Kind | From | Concerns your intent when |
| --- | --- | --- |
| `conflict` | `conflict.detected`, and `conflict.redetected` the first time it sees a settled conflict again or an open one as HIGH | it is a party; `status` is set when the conflict was settled, and that decision still stands |
| `conflict_settled` | `conflict.resolved`, `conflict.dismissed`, `conflict.overridden` | it is a party; `status` says which |
| `conflict_approved` | `conflict.resolution_approved` | it is a party and the other owner approved a way to settle a Cloud-shared conflict, which lets you resolve it; `text` is the rationale |
| `message` | `coordination.sent` | the message is addressed to you |
| `assessed` | `intent.assessed` | another owner assessed it; `verdict`, `action` and `text` say what they decided |
| `related_accepted` | `changeset.accepted` | it is related to the accepted intent, as below; `commit` is a candidate that has not landed yet |
| `related_landed` | `changeset.committed`, and `work.discarded` with a `landed_ref` | related in the same way; `commit` is where the work landed |
| `related_discarded` | `work.discarded` | related in the same way |
| `adopted` | `intent.adopted` | it was yours and another agent took it over |

Each entry carries the ids involved and a one-sentence `summary`; `text` holds
any words someone wrote, such as a message or a rationale. A redetection that
only repeats what an earlier one said is not reported. Detection never reopens
a settled conflict.

Your intent is related to another when both are parties to a recorded conflict,
in any status, when either names the other in `depends_on`, or when their
declared scopes overlap by the comparison `related_work` uses. The last one
matters for work that had stopped: below HIGH, an overlap with it is not
recorded as a conflict, so the landing is the only word its owner gets. An
intent published after the event is left out, because the event was there to be
read when it was planned.

An agent is not told what it did itself. What a person does to one of its
intents is reported for its other intents, since the person may have ended work
they rest on.

In a repository linked to Foremerge Cloud, the feed also covers what other
machines did: conflicts with your intents, messages to you, and approvals and
resolutions of your conflicts. These come from the last sync, not from the
local event log, so `at` is when the change arrived here and `event_id` is the
id of the conflict, message or decision. A change made here that comes back
through Cloud is reported once, and what is older than your registration is
left out. Landings, discards, assessments and adoptions on another machine are
not sent to this ledger, so the feed does not have them.

Reading changes nothing. The cursor is the caller's: pass `next_cursor` back
as `after` to read on. Each read answers for the agent's open intents and the
log as they are at that moment, so reading twice from one cursor is not a
replay: closing an intent takes its entries out, and new events are added at
the end. `more` is true when a read stopped at `limit` (default 50, at most
500) or before it reached the end of a long log. A page with no entries and
`more` true means nothing was found yet, so read on. One event can concern many intents, so a
page can end inside one and the next page goes on with the rest. Without a
cursor the read starts where the agent registered. Cursors are opaque strings;
compare them only for equality. A cursor is a place in one ledger for the
agents it was read for. In another repository's ledger, in one that was reset
or restored to before it, or for other agents it is `INVALID_INPUT`; read again
without `after`. An unknown agent is `NOT_FOUND`.

Agents need not remember to read. Over MCP, every successful tool call an agent
makes as itself, with its `agent_id` (or `from_agent_id`), gets the entries
that agent has not yet been shown in this session as a second text block, after the result's
own block, which with `structuredContent` stays exactly as before. At most 10
entries come this way; the block says when there are more, also when none of
what was read so far was for you. The first such call
in a session reads from the agent's registration, so after a restart nothing
is missed. The `agent_id` of `query_work` is a filter that often names someone
else, so that call delivers nothing and marks nothing as shown.

`foremerge updates` without `--agent` reads for every live agent registered
with the worktree holding `PATH`. It opens the ledger read-only, never creates
or migrates one, and adds `agent_ids`, `worktree` and `notice`: the entries
worth interrupting an agent for (HIGH conflicts, messages, settled conflicts,
related work accepted, landed or discarded, adoption) as text an edit hook can
show, or null when there are none and nothing is left to read. Each line names the agent it is for. The
notice lists at most 8 entries, counts the rest, and cuts quoted words at 200
characters; `read_updates` has them in full. A worktree's agents change as they
register, stop and come back, so to page, pass the returned `agent_ids` with
`--agent`.

`foremerge hooks edit` is the Claude Code PreToolUse hook the plugin runs
before Edit, Write, MultiEdit and NotebookEdit. It reads the hook input on
stdin as JSON and adds to the agent's context, each only when there is
something to say: once per session and once per subagent, a reminder to
register its own agent and publish its own intent, worded for whether the
worktree already has declared work, since another agent's intent never covers
yours; and the `updates` notice, read at most once every
`FOREMERGE_UPDATES_INTERVAL` seconds (default 15) from where the session last
read for each agent, so moving to another repository, or an agent coming back,
misses and repeats nothing. It shows what concerns every live agent of the
worktree, a parent's or a subagent's included, because it cannot tell which one
is editing. It never blocks the edit, always exits 0, and prints nothing on any
error. `FOREMERGE_EDIT_REMINDER=off` and `FOREMERGE_UPDATES=off` turn the two
parts off. Context added before an edit reaches the agent with that edit's
result, so it changes what the agent does next, not the edit already sent.
Edits made through a shell command are outside the hook's matcher, and an agent
that neither edits nor calls Foremerge is told nothing until it does.

## Notices

A notice records what an agent did around other work. It is not a gate:
every acceptance decides exactly as it would without it. It is written in the
same transaction as the transition it reports, so it exists only if the
transition does, and under a savepoint, so if it cannot be written the call
still goes ahead and says so in `warnings`.

### Going ahead past an unassessed finding

`publish_intent` asks an agent to assess each related intent before it changes
files. Only HIGH conflicts gate acceptance, so an agent that skips that step
can still start and accept its work. Foremerge keeps a record of it instead.

When `start_work` or `accept_changeset` goes ahead while an OPEN or
COORDINATING conflict on the intent names another intent that this intent has
recorded no assessment of, it:

- appends an `intent.proceeded_past_findings` event on the intent, after the
  transition's own event, with this payload:

  ```json
  {
    "action": "accept_changeset",
    "changeset_id": "chg_...",
    "findings": [
      {
        "conflict_id": "cfl_...",
        "related_intent_id": "int_...",
        "kind": "shared_contract",
        "severity": "MEDIUM",
        "status": "OPEN"
      }
    ]
  }
  ```

  `changeset_id` is present only for `accept_changeset`. Each finding is as
  it was when the call went ahead, so a HIGH conflict that an operator
  override then moves to `OVERRIDDEN` is named as `OPEN`;
- adds a sentence to the response's `warnings` (on the intent `start_work`
  returns, or the ChangeSet `accept_changeset` returns) naming each finding
  and the intent it is against;
- lists the work in `status` under `proceeded_past_findings`, newest first,
  while the intent is neither COMMITTED nor DISCARDED and at least one of
  those findings is still OPEN or COORDINATING with no assessment.

An assessment covers a pair of intents, not one conflict: one
`record_assessment` of the other intent, whatever its verdict, covers every
finding between the two, including any found later. Recording it, or settling
the conflict, takes the entry off `status`; the event stays in the log. A
refused call records nothing. A conflict with no other intent on record is
not counted, because there is nothing to assess.

## Conflict resolution

`resolve_conflict` (CLI: `conflicts resolve`) records an audited decision and
moves a persisted `cfl_*` conflict to `RESOLVED`.

- `resolution` is a free-form decision title describing the agreed outcome; no
  fixed vocabulary is enforced. Short imperative titles work well, for example
  `sequenced: provider abstraction lands first`, `split scopes`, or
  `duplicate: second intent discarded`.
- `rationale` is required and should reference the coordination that produced
  the agreement: name the `msg_*` coordination message ids so the decision is
  auditable against the durable message log.
- Who may resolve: on the trusted CLI and HTTP surfaces, any registered agent
  (typically a human operator or an integrator acting through one). Over MCP,
  resolution is accepted only from an agent whose intent is a party to the
  conflict, after real agreement with the other party; other agents receive
  `FORBIDDEN`. The decision is always recorded under the resolving agent's id.

Resolving is a statement that the parties agreed how the work coexists, not a
merge operation; it unblocks the acceptance gate for both intents.

`resolve_conflict` also takes optional evidence: `coordination_message_ids`,
the `msg_*` ids where the parties agreed, and `approval_ids`, an `apr_*`
approval the other party recorded with `approve_conflict_resolution` for these
exact terms. Each must belong to this conflict, and an approval must match the
resolution and rationale sent, or the call is refused and nothing changes. On a
local conflict evidence is kept as provenance and never changes who may
resolve; `list_conflict_approvals` reads the approvals recorded for a conflict.

A conflict shared through Foremerge Cloud follows Cloud's rules instead,
because Cloud is the authority for it: only an agent that owns one of its
intents may message about it or resolve it, and when its two intents have
different owners the resolver must cite the other owner's approval. Messages,
approvals and resolutions for it go to Cloud through the durable outbox. While
a conflict between two Cloud-shared intents has been detected here but Cloud's
copy of it has not arrived yet, every local write to it is refused with
`CLOUD_SYNC_PENDING`: run `foremerge cloud sync` and retry. See
[Cloud connector](cloud-connector.md).

The `cfl_*` row is a stable lifecycle identity. Every observation is appended
as an immutable detection occurrence. The first emits `conflict.detected`;
later observations emit `conflict.redetected`. Redetection preserves original
evidence and never auto-reopens a settled decision; responses identify that case
with `previously_settled: true`.

## Adapters

An adapter here means something that extracts scopes: it reads code, a schema or
a framework's own description and turns it into protocol facts, namely a scope
(one of the [scope kinds](#scope-kinds) and a key), an operation, and the
evidence for both. None ships today. The rule for any that does: **adapters
canonicalize, they never adjudicate.**

- The same thing gets the same canonical scope, whichever adapter named it and
  whether an adapter or an agent declared it.
- An adapter does not set a severity, add or suppress a finding, judge two
  intents compatible, resolve a conflict, or accept work.
- Conflict rules never see which adapter a fact came from, so no rule can
  treat one adapter's facts differently. Provenance may record it.
- What an adapter cannot determine it leaves out or reports as not checked. An
  operation it guessed is marked inferred, like one read from prose, and so can
  never reach `HIGH`.

Foremerge will not ship an adapter before there is a shared set of conformance
fixtures that every adapter must pass, including that a guessed operation comes
out marked inferred.

The CLI, HTTP and MCP surfaces and the Cloud connector are transports, not
adapters. They do enforce who may do what: MCP, for example, refuses the
operator's acceptance overrides. What a conflict means is not theirs to decide
either. That is the shared conflict rules' job on every surface.

## Event envelope

Semantic mutations append an envelope of this form:

```json
{
  "seq": 12,
  "event_id": "evt_...",
  "schema_version": 1,
  "event_type": "intent.published",
  "entity_type": "Intent",
  "entity_id": "int_...",
  "agent_id": "agt_...",
  "payload": {},
  "created_at": "2026-08-15T12:00:00Z",
  "prev_hash": "...",
  "event_hash": "..."
}
```

Consumers page by `seq`. `schema_version` is the version of the payload formats,
1 for every event so far. It changes only when a payload changes in a way that
is not an addition, so ignore fields you do not know rather than comparing
releases. `payload` depends on `event_type`;
[`events.schema.json`](schemas/v1/events.schema.json) defines each one.

## Published schemas

Three [JSON Schema](https://json-schema.org/draft/2020-12) files describe what
Foremerge writes. They are generated from the code that writes it, and the test
suite holds every event and every MCP result it produces to them:

| File | What it defines |
| --- | --- |
| [`events.schema.json`](schemas/v1/events.schema.json) | the event envelope, and the payload of each event type |
| [`entities.schema.json`](schemas/v1/entities.schema.json) | the stored records: agents, intents, claims, conflicts, assessments, messages, ChangeSets, validations |
| [`mcp-tools.schema.json`](schemas/v1/mcp-tools.schema.json) | for each MCP tool, `<tool>.input` and `<tool>.result` |

The entities are also what the CLI returns under `data` with `--json` and what
the JSON API returns; [`openapi.yaml`](openapi.yaml) describes the API's routes
and requests.

They are open on purpose. A field or an event type that a schema does not name
is not an error, and a field with a fixed vocabulary lists its values under
`x-known-values` instead of `enum`, because a 1.x release may add one. Validate
against the files, but do not refuse what they do not mention. Tool inputs are
the exception: Foremerge refuses an argument it does not know. An event written
before 1.0 can lack a field that was added since.

`v1` is the version of these files' contract. A change that is not an addition
would go to a `v2` beside it.

## Guarantees

Within one database, Foremerge guarantees:

- projection update and event append are atomic;
- event sequence order is total;
- published history cannot be updated or deleted through SQLite;
- a validation refers to one exact ChangeSet fingerprint;
- claims do not prevent another claim;
- conflict findings include deterministic evidence.

Foremerge does not guarantee:

- distributed consensus between separate databases;
- that self-reported provenance is truthful;
- that semantic rules find every design conflict;
- that two Git branches will merge;
- that a passing test proves code correctness;
- delivery of live push notifications.

## Compatibility

The protocol is local and versioned with the Foremerge release, which follows
[Semantic Versioning](https://semver.org/) from 1.0.0. Within 1.x, a release does
not remove, rename or change the meaning of:

- an MCP tool, its parameters or the fields of its result;
- a JSON API route, its request or the fields of its response;
- a CLI command or option, or the fields of its `--json` output;
- an error code, a lifecycle state, a scope kind or an operation;
- an event type or the fields of its payload.

[Published schemas](#published-schemas) define the shapes this covers. A minor
release may add to any of these. It may also migrate the ledger: that happens
only when the operator runs `foremerge ledger migrate`, an older build refuses
the migrated ledger, and the changelog carries a migration note. Not covered: the
text of messages, explanations and suggestions, the human-readable CLI output,
the tables inside the ledger, which pairs of plans a corrected rule flags (see
[Conflict detection](conflict-detection.md)), and the Rust library API, which
exists for the binaries and may change in any release.

Clients should:

- tolerate additive response fields, and values they do not know in a published
  list, such as a new operation, scope kind, event type or error code;
- avoid depending on database tables directly;
- preserve unknown event payload fields when relaying events;
- use stable IDs instead of display labels;
- treat scope comparison and conflict scoring as server behavior rather than
  duplicating it client-side.
