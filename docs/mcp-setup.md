# MCP setup

Foremerge includes a Model Context Protocol server so coding agents can publish
and query semantic coordination state without scripting the HTTP API.

The server uses standard input/output. One JSON-RPC message is read per line;
protocol responses are written to stdout. Human-readable logs must go to stderr
so they do not corrupt the MCP stream.

## Prerequisites

1. Install or build the `foremerge` binary.
2. Make sure `git` is available on `PATH`.
3. Initialize or otherwise open the target repository once with Foremerge.
4. Use an absolute database path or launch the MCP process with the repository
   as its working directory.

Build from a clone:

```bash
cargo build --release
./target/release/foremerge init
./target/release/foremerge doctor
```

## Recommended configuration

For Codex, Claude Code, or Cursor, prefer the safe repository installer and
then inspect the result:

```bash
foremerge setup claude   # or codex, cursor, all
foremerge doctor --client claude
```

See [agent client setup](agent-clients.md) for client-specific discovery paths
and overwrite behavior. The manual forms below remain useful for other MCP
hosts.

The most predictable setup gives each MCP process the same explicit database:

```json
{
  "mcpServers": {
    "foremerge": {
      "command": "/absolute/path/to/foremerge",
      "args": [
        "--database",
        "/absolute/path/to/repository/.git/foremerge/state.sqlite3",
        "mcp"
      ]
    }
  }
}
```

For linked worktrees, do not guess `.git` from the worktree: it may be a file.
Ask Git for the common directory from any worktree:

```bash
git rev-parse --path-format=absolute --git-common-dir
```

The database is `foremerge/state.sqlite3` below that directory.

With an explicit `--database`, the spawn directory of the MCP process does not
matter for trust decisions once the store is bound to a repository: named
verification checks are read from the `checks.json` registry of the repository
the store is bound to, not from the process working directory. Bind the store
explicitly by running `foremerge init` from the repository before wiring MCP
clients: a fresh, never-bound database is bound by the first process that
opens it from inside a Git repository, so for an unbound store the spawn
directory does select the repository. While a store remains unbound, named
verification checks are rejected with `INVALID_INPUT` until an agent registers
a worktree inside the repository, which binds the store.

If the MCP client supports a working-directory setting, repository discovery is
also sufficient:

```json
{
  "mcpServers": {
    "foremerge": {
      "command": "foremerge",
      "args": ["mcp"],
      "cwd": "/absolute/path/to/repository"
    }
  }
}
```

The equivalent configuration without relying on a client-specific `cwd` field
uses Foremerge's global option before the subcommand:

```json
{
  "mcpServers": {
    "foremerge": {
      "command": "foremerge",
      "args": ["--cwd", "/absolute/path/to/repository", "mcp"]
    }
  }
}
```

The MCP command does not start or discover an HTTP daemon. MCP and daemon modes
are separate frontends over the same local storage. Running the daemon is not a
prerequisite for MCP when both are configured for the same database.

## Tool inventory

The complete MCP tool surface is:

| Tool | Purpose |
| --- | --- |
| `begin_work` | Register if needed, publish the plan, claim it and start it, or say what to read first |
| `finish_work` | Publish the ChangeSet, run the registered check and accept it, stopping at the first step that fails |
| `register_agent` | Register agent/model/worktree provenance |
| `publish_intent` | Announce planned work and receive immediate conflicts |
| `record_assessment` | Record your verdict and rationale on one related intent, and what you will do |
| `claim_work` | Make leased advisory semantic claims |
| `query_work` | Find agents, intents, claims, ChangeSets, and open conflicts |
| `check_conflicts` | Preflight or re-evaluate semantic conflicts |
| `publish_changeset` | Record implementation, tests, decisions, and Git provenance |
| `coordinate_with_agent` | Store a durable message for another agent |
| `read_updates` | Read what other agents changed around your open work |
| `start_work` | Advance a claimed intent to `IN_PROGRESS` |
| `resolve_conflict` | Record an audited decision for a durable `cfl_*` finding |
| `approve_conflict_resolution` | Approve an exact resolution, as one party, for the other to cite |
| `list_conflict_approvals` | Read the approvals recorded for one conflict |
| `run_verification` | Execute a trusted repository check by name |
| `accept_changeset` | Apply the final conflict, dependency, validation, and Git gates |
| `record_commit` | Record the actual post-integration Git commit |
| `adopt_work` | Take over an intent whose agent has stopped, under the same gates as `foremerge work adopt` |
| `discard_work` | Close abandoned work, or work that landed without acceptance, releasing claims and linked blockers |
| `mark_waiting` | Mark finished work as waiting on a human (a review or a commit), or resume it |
| `list_agents` | Read registered agent provenance |
| `get_intent` | Read one intent, its agent, current conflicts, and assessments |
| `get_changeset` | Read one ChangeSet and its commit/provenance state |
| `status` | Read one consistent current coordinator snapshot |

Tool names are stable protocol identifiers; CLI command spelling is allowed to
differ. Direct arbitrary validation argv remains a CLI operation; MCP and the
HTTP API are deliberately limited to configured check names, and the check
registry is resolved from the repository the coordination store is bound to,
never from the server process's working directory.

There is intentionally no MCP tool for changing validation exclusions. That
digest-bound trust policy is operator-owned and CLI-only; see
[ADR 0001](adr/0001-validation-exclusion-rules.md).

Two further operations are deliberately narrower over MCP than over the trusted
CLI and HTTP operator surfaces:

- `accept_changeset` rejects `allow_high_conflicts`, `allow_unverified` and
  `override_reason`. Those are operator overrides, accepted on the CLI and the
  HTTP API but never over MCP; an agent that believes an override is justified
  must ask a human operator.
- `resolve_conflict` is accepted only from an agent whose intent is a party to
  the conflict, after real agreement with the other party. The recorded
  decision carries the resolver's agent id. Note that MCP callers
  self-identify: the transport does not authenticate the supplied `agent_id`,
  so this restriction raises the bar against accidental cross-agent
  resolution by an honest but confused client, not against a client that
  deliberately presents another agent's id. It is not an authorization
  boundary; see [Limitations](limitations.md).

## Suggested agent workflow

### The short path

Two calls cover most work:

1. `begin_work`, before editing. With `started: true`, nothing else needs
   reading. With `started: false`, `others` lists each piece of open work the
   plan touches: what it is, what both sides do to the shared scopes, the
   conflicts on record, and the branch to read once `code_published` is true.
   Call `record_assessment` for each, then `start_work`.
2. `finish_work`, after committing. It publishes the ChangeSet, runs the
   registered check and accepts the work. `accepted: false` comes with `next`,
   the one thing to do about it. Fix that, commit, and call it again: each call
   publishes a revision.

Before it runs the check, `finish_work` compares the branch with the code of
other open work published before this intent's first ChangeSet. If Git cannot
merge the two, or a `changed_dependency` finding says this branch calls what
that work changed, it stops and lists that work in `merge_first`, with its
branch and the files Git cannot merge. Of two agents that finish side by side,
only the later one is asked. Git's merge runs without a worktree and no
repository command runs. To keep the branches apart anyway, call
`run_verification` and `accept_changeset` yourself.

The plan is published and claimed even when it is not started, so other agents
see it while you read. `finish_work` stops at acceptance and never records a
landing: accepted work stays visible to later agents until `record_commit`.

Both hold no rules of their own. Each step is the call the single-step tool
makes, so every gate applies and no override is accepted. Repeating a
`begin_work` whose answer was lost finds the same agent and intent, as long as
the name, worktree, task and summary are the same and the intent is still open.
`finish_work` needs `check` only when several checks are registered, and
measures the change from the commit the plan was published on unless you pass
`base_ref`. To record decisions, contracts or your own test runs, use
`publish_changeset`.

### Step by step

At the start of a coding session:

1. Call `register_agent` with a unique session name, actual model identifier,
   and isolated worktree. Registration always creates a new record, so a
   restarted agent is a new participant and cannot claim its previous intents.
   If an ACTIVE agent with the same name already exists for that worktree, the
   response carries a `warnings` entry naming it; treat that as a signal to
   adopt the earlier work with `adopt_work` rather than starting again.
2. Call `query_work` for the task or scopes you expect to touch.
3. Call `publish_intent` before editing files. Read any `warnings`: an intent
   with no scopes can be matched only by its summary. Write a method as
   `symbol:CheckoutController::checkout`.
4. Inspect the returned conflicts or call `check_conflicts` for a provisional
   preflight.
5. Call `claim_work` with semantic scopes.
6. Call `start_work` before implementation.

At a useful implementation boundary:

1. Re-run `check_conflicts` with your `intent_id`: a later publish by another
   agent can create a conflict against your intent after your own publish
   returned `conflicts: []`. `start_work` and `publish_changeset` responses
   include an `open_conflicts` snapshot for the same reason.
2. Call `publish_changeset` with affected files, symbols, contracts,
   dependencies, reported tests, decisions, and provenance.
3. Re-run `check_conflicts`, then call `run_verification` with a trusted check
   name configured by a maintainer.
4. Re-coordinate high conflicts with `coordinate_with_agent`; the reply
   arrives with your next Foremerge call or `read_updates`. Then call
   `resolve_conflict` for the durable decision. Over MCP only a party to the
   conflict may resolve it, after real agreement; name the coordination
   message in the rationale.
5. Call `accept_changeset` only for the validated clean Git state.
6. Integrate through ordinary Git, then call `record_commit` with the commit
   that actually landed. If somebody else merges later, stop after step 5:
   accepted work stays visible to other agents until then.

If the work should not land, call `discard_work` instead of deleting its
coordination record. If it reached Git without a passing check, so that it
cannot be accepted, call `discard_work` with `landed_ref`. Either way, close
the intent before the session ends: an open intent is compared against every
later one.

If the work is finished but waits on a person, such as a review or a commit a
human will make, leave it open and call `mark_waiting` with the reason before
the session ends. Without the mark, open work whose claims have lapsed and that
has seen no activity for two hours reads as stopped: findings below HIGH against
it are not recorded and another agent can adopt it. Accepted work counts as
waiting without a mark until `record_commit`.

Liveness is measured per intent. Claims and renewals, assessments, ChangeSets
and validation runs on an intent keep it live; calls about other work, messages
and reads do not. Before a long test run or wait, renew your claims with a
longer `lease_seconds`, up to 24 hours.

Do not call tools for every keystroke. Foremerge events are semantic boundaries.

What other agents do around your work reaches you without polling: every
successful call you make with your `agent_id` carries, in a second text block,
the [updates](protocol.md#updates) you have not been shown yet in this
session, such as a HIGH conflict another agent's publish created with your
intent, a message, or a conflict of yours the other party resolved. The
Claude Code plugin's edit hook also shows them before your next edit.

After a context summary or a resumed session you may no longer remember what
you declared, assessed or agreed, but the ledger does. Before editing again,
read it back: `query_work` with your `agent_id` and `open: true` for your open
intents, `get_intent` for each (its `assessments` hold what you decided, for
example `waiting`, and `assessed_by` what others decided about it), and
`read_updates` with no cursor for everything others did since you registered.
A restarted agent that registered again has a new id and cannot claim its
earlier intents; use `foremerge work adopt` for those.

## Example tool inputs

### `begin_work`

```json
{
  "name": "paypal-agent",
  "model": "actual-model-id",
  "worktree": "/repo/worktrees/paypal",
  "task": "add-paypal",
  "summary": "Add PayPal support to PaymentService",
  "scopes": [
    {"kind": "file", "key": "src/payments.rs", "operation": "modify"},
    {"kind": "symbol", "key": "PaymentService", "operation": "extend"},
    {"kind": "symbol", "key": "Money::round", "operation": "use"}
  ]
}
```

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "started": false,
  "status": "CLAIMED",
  "others": [
    {
      "intent_id": "int_...",
      "agent_id": "agt_...",
      "agent": "rounding-agent",
      "summary": "Make Money::round take a currency",
      "status": "ACCEPTED",
      "code_published": true,
      "branch": "rounding",
      "overlaps": ["symbol:Money::round: you use, they modify"],
      "conflicts": [{"id": "cfl_...", "severity": "MEDIUM", "explanation": "..."}]
    }
  ],
  "next": "Not started. Read others, ..."
}
```

Once you have an `agent_id`, pass it instead of `name`, `model` and `worktree`.

### `finish_work`

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "summary": "PayPal is a second provider behind PaymentService"
}
```

```json
{
  "intent_id": "int_...",
  "changeset_id": "chg_...",
  "status": "ACCEPTED",
  "accepted": true,
  "check": {"name": "test", "passed": true, "exit_code": 0},
  "next": "Done. Leave it open: ..."
}
```

A failed check adds the end of its output as `check.output`.

### `register_agent`

```json
{
  "name": "paypal-agent",
  "model": "actual-model-id",
  "capabilities": ["payments"],
  "worktree": "/repo/worktrees/paypal"
}
```

### `publish_intent`

```json
{
  "agent_id": "agt_...",
  "task": "add-paypal",
  "summary": "Add PayPal support to PaymentService",
  "rationale": "Support an additional provider",
  "scopes": [
    {"kind": "symbol", "key": "PaymentService", "operation": "extend"},
    {"kind": "contract", "key": "PaymentService", "operation": "extend"}
  ],
  "depends_on": [],
  "metadata": {}
}
```

### `claim_work`

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "scopes": [{"kind": "symbol", "key": "PaymentService"}],
  "reason": "Extend provider behavior",
  "lease_seconds": 3600
}
```

`key` names the scope and nothing more. The operation was declared on
`publish_intent`, so a key that ends in one, such as `PaymentService=replace`,
is rejected with `INVALID_INPUT` instead of claiming a symbol by that name,
unless some intent really did declare a scope by that literal name. The same
holds for the `query_work` scope. Any other `=` is part of the key.

`operation` is required on every `publish_intent` and `check_conflicts` scope:
a call that omits it fails with `INVALID_INPUT`, naming the missing field and
the values it takes. Only a declared operation on both sides can produce a HIGH
finding.

### `query_work`

```json
{
  "scope": {"kind": "symbol", "key": "PaymentService"},
  "limit": 50
}
```

`agent_id`, `status` and `open` narrow it further. A `status` that is not an
intent status is refused with `INVALID_INPUT`.

### Core reads

```json
{"id":"int_..."}
```

`get_intent` and `get_changeset` both accept the relevant domain `id`.
`list_agents` and `status` accept `{}`. `read_updates` takes your agent id
and, to read on, the `next_cursor` of the previous read:

```json
{"agent_id":"agt_...","after":"u1.2401.5b0e8c41d7f2","limit":50}
```

It returns `{entries, next_cursor, more}`, the same object as
`foremerge updates --agent` and `GET /v1/agents/{id}/updates`, and refuses
arguments it does not take. All five are marked read-only and idempotent in
MCP annotations and return the same domain shapes as HTTP/CLI.

### `check_conflicts`

Persisted intent:

```json
{"intent_id":"int_..."}
```

Unpublished preflight:

```json
{
  "agent_id": "agt_...",
  "intent": "Replace PaymentService with StripePaymentService",
  "scopes": [{"kind": "symbol", "key": "PaymentService", "operation": "replace"}]
}
```

Persisted intent with replacement scopes, a what-if check before rescoping:

```json
{
  "intent_id": "int_...",
  "scopes": [{"kind": "symbol", "key": "PaymentService", "operation": "remove"}]
}
```

Only the first form returns stored `cfl_` ids. The other two compare in memory
and return fresh `eph_` ids on every call, which `coordinate_with_agent` and
`resolve_conflict` refuse; the report says which with `ephemeral`. Every report
also carries `as_of_event`, the ledger event sequence it was read at, so two
reads can be compared.

### `publish_changeset`

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "summary": "Add PayPalPaymentProvider",
  "files": ["src/payments/paypal.rs"],
  "symbols": ["PayPalPaymentProvider"],
  "contracts": ["payment-provider"],
  "dependencies": ["int_provider_abstraction"],
  "tests": [
    {"command":"cargo test payments","status":"passed","summary":"reported"}
  ],
  "decisions": [],
  "provenance": {"source":"agent"},
  "git_ref": "HEAD",
  "base_ref": "optional true diff base, e.g. the branch fork point",
  "worktree": "/repo/worktrees/paypal"
}
```

Omit `base_ref` unless you know the true base: Foremerge then derives it from
the candidate commit's first parent and records the actual `git diff` patch
hash in provenance (`provenance.git.base_resolution` says which one happened).

### `coordinate_with_agent`

```json
{
  "from_agent_id": "agt_paypal",
  "to_agent_id": "agt_stripe",
  "conflict_id": "cfl_...",
  "message": "Let's depend on a shared PaymentProvider contract."
}
```

### `start_work`

```json
{"agent_id":"agt_...","intent_id":"int_..."}
```

### `resolve_conflict`

```json
{
  "conflict_id": "cfl_...",
  "agent_id": "agt_...",
  "resolution": "Introduce PaymentProvider first",
  "rationale": "Both provider changes can depend on the stable contract"
}
```

`agent_id` must be a party to the conflict (the agent behind its source or
target intent); other agents are rejected. Resolve only after real agreement,
and name the agreeing coordination message in the rationale.

Two optional fields carry evidence: `coordination_message_ids` (up to 32
`msg_*` ids linked to this conflict) and `approval_ids` (one `apr_*` approval
of these exact terms by the other party). On a local conflict they are
recorded as provenance and never required. On a conflict shared through
Foremerge Cloud whose intents have different owners, the other owner's
approval is required.

### `approve_conflict_resolution`

```json
{
  "conflict_id": "cfl_...",
  "agent_id": "agt_...",
  "resolution": "Introduce PaymentProvider first",
  "rationale": "Both provider changes can depend on the stable contract"
}
```

The approver must own one of the conflict's intents. The approval is
immutable and bound to the resolution and rationale after normalization, so the
resolving party must send the same terms. `list_conflict_approvals` takes a
`conflict_id` and returns the approvals recorded for it.

### `run_verification`

Configure trusted argv outside the MCP request:

```bash
foremerge checks set test -- cargo test --all-targets
foremerge checks list
```

The agent then sends only:

```json
{"changeset_id":"chg_...","check":"test"}
```

Be honest about a stdio consequence: the MCP server processes one message at a
time, and `run_verification` runs the named check inline, so the serial stdio
loop is blocked until the check finishes or its configured timeout (up to 3600
seconds) expires. Every queued client request, including `ping` liveness
probes, waits behind it, and clients with their own tool timeouts may report
the call failed or kill the server while Foremerge is still recording the
validation. Mitigations: keep named check commands short, configure realistic
`timeout_seconds` on the check, and run long validation through the CLI
(`foremerge changeset validate`) or the HTTP daemon instead of MCP.

### `accept_changeset`

```json
{"changeset_id":"chg_...","git_ref":"HEAD"}
```

MCP acceptance always applies the full HIGH-conflict gate:
`allow_high_conflicts` and `override_reason` are rejected over MCP. Explicit
overrides are operator actions, available on the CLI
(`foremerge changeset accept ... --allow-high-conflicts --override-reason`) and
on the HTTP API, so ask a human operator instead of overriding.

### `record_commit`

```json
{"changeset_id":"chg_...","git_ref":"main"}
```

Call this only after ordinary Git or pull-request integration. A merge commit,
a fast-forward, a squash merge, and a rebase merge can all be recorded: the
commit must have the accepted commit in its history or hold every change the
candidate made. The result's `provenance.integration.method` says which
(`ancestor` or `content`).

While only the branch the work was done on holds the commit, the call is
refused with `NOT_LANDED` and changes nothing. Leave the accepted work as it
is: other agents keep seeing it until it is merged. See
[Finished is not landed](git-integration.md#finished-is-not-landed).

Two advisory checks follow, and neither can refuse the record or change what
it does. One counts the lines the ChangeSet added in the recorded commit, as a
hint (`provenance.integration.added_lines`); the other reads the commit's
`Foremerge-Intent` trailers (`provenance.integration.intent_trailers`). A
finding comes back in the result's `warnings`, as `dropped_lines` or
`intent_trailer_mismatch`. See
[Git integration](git-integration.md#after-the-record-dropped-lines-and-intent-trailers).

### `mark_waiting`

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "reason": "Review of pull request 61"
}
```

Allowed for your own intent in `IN_PROGRESS`, `PROVISIONAL` or `VALIDATED`;
the intent keeps its status. Pass `"waiting": false` to resume the work, which
a claim on it also does. The result is the intent view `get_intent` returns,
with `waiting_on_human`.

### `discard_work`

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "reason": "The experiment will not land"
}
```

For work that reached Git without going through acceptance, add the commit or
branch it landed in:

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "reason": "Committed by the maintainer with the weekly batch",
  "landed_ref": "main"
}
```

The ref must resolve to a commit, and when the intent has published a
ChangeSet that commit must hold the candidate, by ancestry or by content as
`record_commit` checks it, or the call fails with `TARGET_DIVERGED` and changes
nothing. The candidate is the commit resolved when the ChangeSet was published,
whatever its ref points at now. While only the branch the work was done on
holds the commit, the call is refused with `NOT_LANDED`: call `mark_waiting`,
and close the work after the merge. The work's own worktree may be gone by then:
the commit is checked in the repository. Name a branch, tag or commit in that
case, because `HEAD` means a different commit in each worktree and is refused
with `INVALID_INPUT`. A ChangeSet published with uncommitted
changes, or before the repository's first commit, is refused with
`STALE_CHANGESET`: commit the work and publish a revision first. The intent
ends `DISCARDED` in both forms. `landed_ref` records where the work went. It does not say the work was
verified, and it never moves a ChangeSet to `ACCEPTED` or `COMMITTED`.

### `adopt_work`

```json
{
  "agent_id": "agt_...",
  "intent_id": "int_...",
  "reason": "The owning session ended mid-task; continuing its work"
}
```

Adoption hands a stopped agent's intent to you, so its work continues
instead of being duplicated. It calls the same service as
`foremerge work adopt` and applies the same three gates, none of which can be
waived: the intent is `INTENT`, `CLAIMED`, `IN_PROGRESS` or `PROVISIONAL`, it
holds no live claim, and its owner has made no Foremerge call for two hours.
A failed gate returns `FORBIDDEN` and changes nothing. `reason` is required
and recorded on the `intent.adopted` event.

An intent with a published ChangeSet is refused with `PUBLISHED_CHANGESET`
even when all three gates pass. Publishing moves an intent to `PROVISIONAL`,
where its owner can no longer renew a claim, so finished work waiting on a
person to review or commit it looks exactly like abandoned work. The refusal
names the ChangeSet. If you know its owner really stopped, adopt again with
`"allow_published_changeset": true`; that waives this refusal alone, and the
event records the ChangeSet you took over.

On success the intent is yours in the status it had, its expired claims are
released, so call `claim_work` before you edit, and findings that were not
recorded while it was stopped are recorded now. The previous owner's later
writes on it, such as `claim_work`, `start_work`, `publish_changeset`,
`record_assessment` and `discard_work`, are refused with `FORBIDDEN`, and the
refusal says who adopted it, when, and the reason you gave.

## Transport smoke test

For protocol debugging, run `foremerge mcp` directly and send one compact JSON
object per line. A `2025-11-25` client begins with `initialize`, followed by the
initialized notification and `tools/list`. A `2026-07-28` client sends no
handshake: it may begin with `server/discover` or go straight to `tools/list`,
with the per-request `_meta` on every request.

Tool names such as `list_agents` are not commands, so typing one on its own
returns a `-32700` parse error. When stdin is a terminal the server prints
guidance to stderr, and typing a bare tool name prints the equivalent JSON-RPC
line. That guidance is suppressed when stdin is a pipe, so client sessions are
unaffected. To read coordination state as a person, use the CLI instead, for
example `foremerge status` or `foremerge agent list`.

A line that parses but is not a JSON-RPC 2.0 request, such as `{}` or a message
with `"jsonrpc": "1.0"`, is answered with `-32600`, alone or inside a batch.
Only a valid notification gets no reply.

The server implements MCP protocol revisions `2026-07-28` and `2025-11-25`, and
decides which one applies for each request rather than for the whole process.
Notifications have no response in either.

A request whose `params._meta` names `io.modelcontextprotocol/protocolVersion`
is served under the revision it names. A request without it is a `2025-11-25`
request. A `2026-07-28` request must also carry
`io.modelcontextprotocol/clientCapabilities`, and `clientInfo` when present
must have a string `name` and `version`:

```json
{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"probe","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}}
```

Under `2026-07-28`:

- `server/discover` returns `supportedVersions` (`["2026-07-28", "2025-11-25"]`),
  `capabilities`, the same `instructions` that `initialize` returns, and the
  server's identity in `_meta`. It is cacheable with `cacheScope` `private`, and
  `ttlMs` is one hour, or `0` when the store is unavailable, because that answer
  should not outlive the operator's fix.
- `tools/list` returns the catalog with `ttlMs` of one hour and `cacheScope`
  `public`. The catalog is compiled into the binary and is the same for every
  caller.
- Every result carries `resultType: "complete"` and the server's identity in
  `_meta`.
- `initialize` and `ping` do not exist and answer `-32601`.
- A request missing `clientCapabilities`, or with a malformed protocol version
  or `clientInfo`, answers `-32602`. `server/discover` without the protocol
  version answers `-32602` too, since it exists only in this revision.
- A protocol version the server does not speak answers `-32022` with
  `error.data` naming `supported` and `requested`.

Under `2025-11-25`, the server behaves as it always has: it answers
`initialize` with the client's revision when that is `2025-11-25`, `2025-06-18`,
`2025-03-26` or `2024-11-05`, and with `2025-11-25` for anything else,
`2026-07-28` included. It responds to `ping`, accepts JSON-RPC batches, and its
results carry no `resultType` or caching hints. `initialize`
stays the legacy handshake unless it carries a complete `2026-07-28` envelope,
in which case it answers `-32601`.

A dual-era client, one that speaks both revisions, probes `server/discover`
first and gets a result, so it stays on `2026-07-28`. A `2025-11-25` client never
sends the probe. Both can share one server process.

JSON-RPC error responses carry exactly `jsonrpc`, `id` and `error`, in both
revisions. Strict clients validate that envelope, and the official TypeScript
client treats any other member as an unrecognized response, so a refused probe
with an extra member reads as no answer at all. The only error with `data`
inside `error` is the unsupported-version error.

Successful tool calls return both text content and `structuredContent`. Domain
failures are returned as a tool result with `isError: true`; malformed JSON-RPC,
unknown methods, and invalid tool names use JSON-RPC errors.

If the server cannot open its coordination store, or was started outside a Git
repository and so has none, it still answers both revisions: `initialize`,
`ping`, `server/discover`, and `tools/list`. The instructions in the
`initialize` and `server/discover` results start with `Foremerge unavailable:`
and give the reason, and every
tool call returns `isError: true` with `code`, `message`, `guidance` for the
agent, and `remedy` for the operator in `structuredContent`. While it is
unavailable, the server tries the store again before answering a tool call,
`initialize` or `server/discover`, at most once a second, in either revision.
Once the store opens, that request and every later one are served as by a
server that started ready. See
[Tools answer "Foremerge unavailable"](#tools-answer-foremerge-unavailable).

Do not use pretty-printed multi-line JSON on stdin because newline framing is
significant. Do not write banners or shell prompts into the process.

## Multiple worktrees and agents

Each agent may run its own MCP process. Configure every process to the same
database under the Git common directory, while registering the agent's distinct
worktree path. SQLite serializes semantic writes; Git worktrees preserve file
isolation.

Agent IDs are session identities. Do not copy one registered ID into all MCP
clients, because that erases ownership and model provenance.

## Troubleshooting

### The client shows no tools

- Run `foremerge mcp --help` in a terminal.
- Confirm the configured binary path is absolute or on the client's `PATH`.
- Ensure global flags such as `--database` appear before the `mcp` subcommand.
- Check the MCP client's stderr log for Git discovery errors.

### The tools are missing and nothing says why

If the client cannot start the server at all, for example because the
configured binary was moved or removed, Foremerge never runs and cannot report
anything. What you see then depends on the client. Claude Code tells its agent
that the server failed, but the agent may edit without mentioning it. Codex CLI
0.165.0 starts the session without the tools and tells neither you nor its
agent.

A rule in the repository that says to stop depends on neither the client nor
the cause. See [Make coordination a rule of the
repository](agent-clients.md#make-coordination-a-rule-of-the-repository). The
Claude Code plugin's [edit hook](agent-clients.md#the-claude-code-edit-hook)
also says so, only for the plugin, and only when `foremerge` is not on `PATH`.

To fix it, run `foremerge doctor --client all`, check the binary path it reports
for that client, run `foremerge setup` again if it is wrong, and restart the
session.

### Tools answer "Foremerge unavailable"

The server started but could not open the coordination ledger, or there was
none to open. It stays up so
the reason reaches the agent: the `initialize` instructions and every tool
result carry the error code, the message, and a remedy, and the error is also
written to the server's stderr log. The instructions ask the agent to tell you
and to leave the ledger and the client configuration alone. Until it is fixed,
the session is not coordinated with other agents.

Most fixes need no restart. While the store is unavailable, the server tries it
again when a Foremerge tool is called, at most once a second, the same way it
tried at startup, and the first eligible call that finds it open is served
normally, as is every call after it; a call within a second of the last attempt
still gets that attempt's answer. The stderr log records the recovery. A retry
never migrates the store, and never creates the repository's default ledger: it
is opened only if it exists, so one moved or deleted while the server looks at
it is refused, never recreated empty, and the server only finds what
`foremerge init` or `foremerge ledger migrate --yes` has left there. A server
started with an explicit `--database` opens that path as other commands do. Each refusal carries
the reason from the newest attempt, so the code can change as the cause does.
An attempt queued behind another process's write lock can wait up to ten
seconds; a call waits for it at most two, then answers `ERROR` with a message
saying the attempt is still waiting, and calls after that answer at once while
the attempt carries on. Only one attempt runs at a time.

A fix that changes how the client launches the server, such as a new binary,
another `--cwd`, or a different `PATH`, still needs the client session
restarted.

- `NOT_A_REPOSITORY` means the client started the server outside a Git
  repository, so there is nothing to coordinate. Start the client inside the
  repository, or register the server with `--cwd /absolute/path/to/repository`
  before `mcp` for clients that do not spawn servers in the workspace. No store
  is created, so `structuredContent.database` is `null`. Registry and directory
  checkers start servers this way to read the handshake and tool list, which
  both still work.
- `GIT_UNAVAILABLE` means the server could not run `git`. Clients started from
  a desktop launcher do not inherit your shell's `PATH`, so Git can be
  installed and still missing for them. Make it available on the client's
  `PATH`, then restart the client. The server looks for Git again on each
  retry, but with the `PATH` it started with, so Git installed into a
  directory already on that `PATH` is found without a restart.
- `REPOSITORY_UNREADABLE` means there is a repository but Git refused to open
  it. The message carries Git's own error. Run `git status` there as the user
  the client runs as: common causes are `safe.directory` ownership protection,
  a `.git` file pointing at a worktree that no longer exists, and metadata that
  user cannot read.
- `MIGRATION_REQUIRED` means the ledger is at an older schema than this build
  uses, and this build will not migrate it on its own. Follow
  [Upgrading Foremerge](#upgrading-foremerge): upgrade every client, close the
  sessions, run `foremerge ledger migrate` to see what it will do, then
  `foremerge ledger migrate --yes`, and restart them. A session whose server
  already runs this build and is still open opens the migrated ledger on its
  next tool call.
- `UNSUPPORTED_SCHEMA` means a newer Foremerge build has already migrated the
  ledger. From 0.4.3 the message names that build's version when the ledger
  recorded it. Upgrade the binary the client launches to that version or newer,
  run `foremerge setup` with it, then restart the client session so it
  relaunches `foremerge mcp`. The remedy names the binary the client launched,
  which can differ from the `foremerge` on your `PATH`. If no release supports
  the schema, a development build migrated the ledger: see
  [Recovering a ledger](#recovering-a-ledger).
- For any other code, run `foremerge doctor` in the repository. Its
  `database_error` field reports why the store cannot be used. A transient
  cause, such as another process holding the database lock, clears on its
  own: the first tool call after it clears is served.

### Tools answer `UNSUPPORTED_SCHEMA` or `LEDGER_REPLACED` mid-session

The server opened the ledger normally, and the ledger changed afterwards. Every
call rechecks, so the server stops rather than writing into a ledger it no
longer understands. Unlike a server that has not opened its ledger yet, it does
not try again: a server that has opened one ledger never opens another, so a
session cannot move onto a different ledger without a restart. That holds for
a server that recovered from an unavailable start, too.

- `UNSUPPORTED_SCHEMA` means another Foremerge build migrated the ledger while
  this server was running, typically `foremerge ledger migrate` run by a newer
  build.
  Follow [Upgrading Foremerge](#upgrading-foremerge) so every client launches
  that build, then restart the session.
- `LEDGER_REPLACED` means the ledger file was moved or replaced, for example by
  `foremerge ledger reset`. Restart the session so the server opens the
  current ledger.

### An error carries `defect_report`

Foremerge failed, or may have. A tool result carries `defect_report`, a
`--json` CLI error carries it in `error`, and a server that could not open its
store for such a reason adds it to every tool result and its report to its
instructions. `defect_report` holds a `hint`, a `url` and `confirmed`; the CLI
also prints the hint and link to stderr.

- `confirmed: true` is Foremerge's own failure: an `INTERNAL_ERROR`, a panic,
  or a SQL statement SQLite refused for a reason that is not the database file
  or the machine. Its code is `INTERNAL_ERROR` in the tool result, the CLI
  error and the unavailable server alike.
- `confirmed: false` is an error with no typed code that does not trace back
  to the machine (a file or permission, a locked, read-only or damaged
  database, an unreachable daemon) or to arguments that did not parse. Nothing
  anticipated it, which does not prove it is Foremerge's, so check the input
  and the machine first.

A refusal with a typed code, such as `INVALID_INPUT` for a path that is not
inside a Git worktree, never carries a report.

The `url` opens a prefilled `naw103/foremerge` issue whose title and body name
only the Foremerge version, the code (none for an unconfirmed report), the MCP
tool or CLI command name, and the OS and architecture. The error message,
paths, repository names, ids, scope keys, summaries and everything else from
the ledger stay out of it. Opening the link sends those fields to GitHub in
its address, and submitting the issue publishes it; the skill tells agents to
offer you the link rather than file it. The error text itself is not cleaned
and can name paths and ledger content, so read it before pasting any of it
into a public issue.

HTTP API errors (`500` with `INTERNAL_ERROR`), findings `doctor` returns as
data, and a panic outside a coordinator task do not carry a report.

### Agents cannot see each other's work

- Confirm both clients use the same absolute database path.
- In linked worktrees, compare
  `git rev-parse --path-format=absolute --git-common-dir`.
- Check that neither client accidentally fell back to a worktree-local
  `.foremerge/state.sqlite3`.

### JSON-RPC parsing fails

- Ensure no logs are being written to stdout.
- Send one compact request per line.
- Verify request IDs are valid JSON-RPC IDs.

### Verification reports that a check is not configured

- Run `foremerge checks list` from the same Git repository. The checks
  commands are repository-scoped and refuse to run outside a Git repository.
- Ask a trusted maintainer to add the intended argv with `foremerge checks set`.
- Do not work around the named-check boundary by accepting agent-reported tests;
  they are provenance only.

### Validation fails to start through the CLI or API

- Pass a non-empty argv array rather than a shell command string.
- Use an absolute worktree path visible to the MCP process.
- Remember that validation commands run with the MCP process's permissions and
  environment.

### The HTTP daemon is not running

That does not prevent the stdio MCP mode from using its configured SQLite
database. There is no daemon autostart or automatic endpoint discovery.

## Upgrading Foremerge

A release that changes the database schema has to migrate the coordination
ledger, and a migration only goes forward: older builds refuse the migrated
ledger with `UNSUPPORTED_SCHEMA`. So Foremerge never migrates a ledger as a
side effect. Every command, and every MCP server a client starts, refuses a
ledger at an older schema with `MIGRATION_REQUIRED` and leaves it untouched,
until you run `foremerge ledger migrate`.

`foremerge setup` writes the absolute path of the binary that ran it into each
client's MCP configuration, because clients started from a desktop launcher do
not inherit your shell's `PATH`. The installers put that binary in different
places: `install.sh` in `~/.local/bin`, `cargo install` in `~/.cargo/bin`, and
`npm install -g` in the platform package under npm's global `node_modules`.
Upgrading with a different method than you installed with leaves two binaries,
your shell on the new one and your clients on the old one.

To upgrade:

1. Upgrade with the method you installed with. `foremerge upgrade` does this
   for a binary from install.sh or a release archive on macOS and Linux, and
   prints the command for any other install; `foremerge upgrade --check` says
   which and replaces nothing. If you have used both, remove one copy.
   `foremerge doctor` lists every installation it finds in
   `installations` and warns about each one besides the running binary. The
   npm launcher on `PATH` (`foremerge.cmd` on Windows) is listed with
   `npm_launcher: true` and no warning,
   because it runs the binary it was installed with rather than another one. It
   does not run them to check their versions, so run `<path> --version`
   yourself for any installation you mean to keep.
2. Close the agent client sessions in each coordinated repository.
3. Run `foremerge setup all` (or the clients you use) from each repository with
   the upgraded binary, so every client configuration launches it. Setup only
   writes client configuration and leaves an existing ledger alone, so it works
   before the migration; when the ledger needs one, its `warnings` say so.
4. Run `foremerge doctor --client all`. Each client's `mcp_command` should be
   the binary you upgraded, with no `warnings`. If `database_error` is
   `MIGRATION_REQUIRED`, run `foremerge ledger migrate` to see what it will do,
   then `foremerge ledger migrate --yes`. It refuses while any other process
   has the ledger open, and copies the ledger into
   `backups/<timestamp>-schema<N>-before-migration/` before migrating.
5. Restart the client sessions.

### What `foremerge upgrade` does and where it looks

- It replaces files only for an install from install.sh or a release archive on
  macOS and Linux, and only after the archive matches its published SHA-256.
  `fmg` beside `foremerge` is replaced when it is Foremerge's own. One that does
  not say so, which includes an `fmg` from before 1.0, is left alone and named in
  `left_alone` and a warning.
- Each file is replaced in one step, so a path never holds half a binary. The
  two files are two steps: if the second cannot be replaced, the first already
  has been, and the error names it. Nothing is rolled back, so unpack the release
  archive over both once the cause is fixed.
- It asks for the latest release, with `--check` too, and keeps the answer for a
  day in `foremerge/latest-release.json` in your user cache directory:
  `~/Library/Caches` on macOS, `$XDG_CACHE_HOME` or `~/.cache` elsewhere on Unix,
  and `%LOCALAPPDATA%` on Windows. It never opens a ledger.

`foremerge doctor` and `foremerge status` ask only with `--check-updates`, or
when `FOREMERGE_CHECK_UPDATES` is set to `1` or `true`, which turns the check on
for every run that sees it.

`FOREMERGE_RELEASES_URL` points all three at a mirror instead of GitHub.
`{url}/latest` must answer as GitHub's latest-release endpoint does, and
`{url}/download/{tag}/{file}` must serve the archives and their `.sha256` files.
Use an `https` or `file` URL. `http` works only for a server on the same machine:
the checksum comes from the same place as the archive, so over plain HTTP it
proves nothing. The URL appears in reports and errors, so one with a user name,
password, query or fragment is refused.

### Roll back

To roll back after migrating, install the previous release (0.4.3 or later) and
restore the backup `ledger migrate` printed with
`foremerge ledger reset --yes --from BACKUP`. Work recorded after the migration
is not in the backup.

## Recovering a ledger

`foremerge ledger reset` is the supported way out when no build you can install
opens a ledger, typically after a development build migrated it, or when you
want to go back to a backup.

```sh
foremerge ledger reset                        # report what it would do
foremerge ledger reset --yes                  # set the ledger aside, start fresh
foremerge ledger reset --yes --from BACKUP    # set it aside, restore BACKUP
```

- Nothing is deleted. The ledger and its `-wal` and `-shm` files move intact
  into `backups/<timestamp>-schema<N>/` beside it, where a build that supports
  that schema can still open them.
- It refuses with `LEDGER_IN_USE`, naming the processes, while anything else
  has the ledger open. Close every agent client session using the repository
  first. The check uses `/proc` on Linux and `lsof` on macOS; where neither is
  available the command warns instead, so close the sessions yourself.
- `--from` copies the backup rather than moving it, checks its integrity, and
  refuses a backup whose schema is newer than the running build.
- A build whose schema is newer than the latest published release refuses
  both `ledger reset` and `ledger migrate` unless given
  `--allow-development-build`: a ledger it writes would open with nothing you
  can install. A build at the published schema needs no flag.
- The repository's trusted checks (`checks.json`) and API token are separate
  files and are not touched.

The history in the set-aside ledger is not merged into the new one. Restart the
client sessions afterwards so their MCP servers open the new ledger.

## Security notes

- MCP can execute only named checks from the trusted registry under the bound
  repository's Git common directory. The registry requires a real Git
  repository, is never read from a plain `.foremerge` fallback directory or
  the server's spawn directory, and the check argv is trusted local code that
  is not sandboxed.
- HIGH-conflict and unverified overrides on `accept_changeset` are operator
  actions and are rejected over MCP; `resolve_conflict` over MCP is limited to agents
  that are parties to the conflict. Agent ids are self-asserted over MCP, so
  the party limit guards against accidental cross-agent resolution, not
  against a deliberately lying client.
- `publish_changeset` inspects the supplied local worktree through Git. Only
  connect clients you trust with local path access.
- Test output and caller-provided provenance are stored locally in SQLite.
- The event hash chain detects history modification but does not authenticate
  the model or user behind an agent ID.
