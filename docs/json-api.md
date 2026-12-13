# JSON API

The Foremerge daemon exposes the coordination service as local HTTP/JSON. It is
intended for scripts, language-independent clients, and debugging the same
operations used by the CLI and MCP adapter.

Set the daemon URL once for the examples:

```bash
export FOREMERGE_URL=http://127.0.0.1:47811
export FOREMERGE_RUNTIME="$(git rev-parse --path-format=absolute --git-common-dir)/foremerge"
export FOREMERGE_TOKEN="$(cat "$FOREMERGE_RUNTIME/token")"
fm_curl() {
  curl --fail --silent \
    -H "authorization: Bearer $FOREMERGE_TOKEN" \
    "$@"
}
```

`47811` is the default; use the address printed by `foremerge daemon` after a
`--bind` override. `foremerge init` or the authenticated daemon creates the
token with owner-only permissions on Unix. The examples below use `fm_curl` to
send it.

## Conventions

- Request and response bodies use UTF-8 JSON.
- IDs are opaque strings with readable prefixes such as `agt_`, `int_`,
  `chg_`, and `cfl_`.
- Timestamps are RFC 3339 strings.
- Lifecycle and severity values are uppercase.
- Scope objects have `kind` and `key` fields.
- Unknown additive response fields should be ignored.
- Successful responses use `{"ok":true,"data":...}`. Failures use
  `{"ok":false,"error":{"code":"...","message":"..."}}`.
- A non-2xx response is an operation failure. Do not infer success from a JSON
  body alone.

The envelope also applies to malformed JSON, missing JSON content type,
request-deserialization failures, unknown routes, and method-not-allowed
responses.

The daemon is local-first, not a hardened public multi-tenant service; the CLI
refuses non-loopback bind addresses. When a daemon token is configured, every
`/v1` route requires `Authorization: Bearer <token>`; `/healthz` and `/readyz`
remain public and expose no coordination data. Bearer credentials are compared
through fixed-length digests. There is no application-level rate limiter.

## Route summary

The machine-readable form of this contract is
[openapi.yaml](openapi.yaml).

| Method | Path | Purpose |
| --- | --- | --- |
| `GET` | `/healthz` | Process health and version |
| `GET` | `/readyz` | Bounded, non-waiting store readiness |
| `GET` | `/v1/audit/event-chain` | Paged verification of a stable event-log prefix |
| `GET` | `/v1/events` | Read append-only events |
| `GET` | `/v1/graph` | Read the semantic graph snapshot |
| `GET` | `/v1/status` | Read one consistent coordinator status snapshot |
| `GET` | `/v1/work` | Query intents with agents, claims, and conflicts |
| `GET` | `/v1/agents` | List registered agents |
| `GET` | `/v1/intents/{id}` | Read one intent with agent and conflicts |
| `GET` | `/v1/conflicts` | List persisted conflicts |
| `GET` | `/v1/conflicts/{id}/detections` | Read immutable detection occurrences |
| `GET` | `/v1/changesets/{id}` | Read one ChangeSet |
| `GET` | `/v1/changesets/{id}/validation-attempts` | Read all validation attempts |
| `GET` | `/v1/agents/{id}/inbox` | Read coordination messages for an agent |
| `GET` | `/v1/agents/{id}/updates` | Read what other agents changed around an agent's open work |
| `POST` | `/v1/agents/register` | Register an agent session |
| `POST` | `/v1/intents` | Publish an intent and detect conflicts |
| `POST` | `/v1/claims` | Make advisory semantic claims |
| `POST` | `/v1/conflicts/check` | Preflight or recheck intent conflicts |
| `POST` | `/v1/conflicts/{id}/resolve` | Resolve a persisted conflict with rationale, optionally citing `coordination_message_ids` and `approval_ids` |
| `GET` | `/v1/conflicts/{id}/approvals` | Read the resolution approvals recorded for a conflict |
| `POST` | `/v1/conflicts/{id}/approvals` | Approve an exact resolution and rationale as one of the conflict's parties |
| `POST` | `/v1/changesets` | Publish implementation and provenance |
| `POST` | `/v1/changesets/{id}/validate` | Execute validation for one fingerprint |
| `POST` | `/v1/changesets/{id}/accept` | Apply the verification/conflict acceptance gate |
| `POST` | `/v1/changesets/{id}/commit` | Record the durable integration Git ref |
| `POST` | `/v1/coordinate` | Store an agent-to-agent coordination message |
| `POST` | `/v1/work/{id}/start` | Mark an intent in progress |
| `POST` | `/v1/work/{id}/wait` | Mark finished work as waiting on a human |
| `POST` | `/v1/work/{id}/resume` | End a wait marked on your own work |
| `POST` | `/v1/work/{id}/adopt` | Take over an intent whose agent has stopped |
| `POST` | `/v1/work/{id}/discard` | Discard speculative work |

## Health

```bash
fm_curl "$FOREMERGE_URL/healthz" | jq .
```

Health confirms only that the HTTP process is serving and deliberately performs
no SQLite, filesystem, Git, count, or event-chain work. Readiness is a separate
non-waiting store probe:

```bash
fm_curl "$FOREMERGE_URL/readyz" | jq .
```

A busy store returns `503 NOT_READY` immediately instead of making a monitoring
request queue behind coordination work. Full event-chain verification is an
authenticated audit operation. It fixes a stable maximum sequence, opens a
separate read-only SQLite connection, and verifies in bounded pages:

```bash
fm_curl --get "$FOREMERGE_URL/v1/audit/event-chain" \
  --data-urlencode 'page_size=1000' | jq .
```

The response reports `valid`, `events_verified`, `last_seq`, and `head_hash`.
`foremerge events audit` provides the same operator surface, while `foremerge
doctor` includes the audit in its broader read-only Git/database/client report.

## Register an agent

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/agents/register" \
  -d "$(jq -n --arg worktree "$PWD" '{
    name: "stripe-agent",
    model: "example-model",
    capabilities: ["rust", "payments"],
    worktree: $worktree
  }')" | jq .
```

Request fields:

| Field | Required | Meaning |
| --- | --- | --- |
| `name` | yes | Human-readable session name |
| `model` | no | Model identifier retained as provenance |
| `capabilities` | no | Free-form capability labels |
| `worktree` | no | Worktree used to derive Git branch/head |

`data` is an agent record including generated `id`, Git context when available,
status, and registration time.

## Publish an intent

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/intents" \
  -d '{
    "agent_id": "agt_REPLACE_ME",
    "task": "modernize-payments",
    "summary": "Replace PaymentService with StripePaymentService",
    "rationale": "Introduce Stripe as a provider implementation",
    "scopes": [
      {"kind": "symbol", "key": "PaymentService", "operation": "replace"},
      {"kind": "contract", "key": "PaymentService", "operation": "replace"}
    ],
    "depends_on": [],
    "metadata": {}
  }' | jq .
```

The response envelope contains:

Each declared scope carries the operation the intent performs on it: `add`,
`extend` or `modify`, which preserve what other work depends on, or `replace`,
`remove`, `rename` or `migrate`, which do not, or `use`, which relies on the scope
without changing it.

The response envelope contains:

```json
{
  "ok": true,
  "data": {
    "intent": {},
    "conflicts": [],
    "related_work": [
      {
        "intent_id": "int_...",
        "agent": "paypal-agent",
        "summary": "Back PaymentService with an additional PayPal gateway",
        "status": "CLAIMED",
        "overlap": [
          {
            "scope": {"kind": "symbol", "key": "PaymentService"},
            "your_operation": "replace",
            "their_operation": "extend",
            "interaction": "destructive_vs_additive",
            "asserted": true
          }
        ],
        "asserted": true
      }
    ],
    "assessment_required": true,
    "next": "Assess each entry in related_work ..."
  }
}
```

Conflict detection is part of publication, so a client does not need a second
request to learn about existing incompatible work.

Two optional fields describe an entry's state. `owner_stopped_since` marks work
nobody has touched for two hours, with the time it was last active; it needs no
assessment unless a HIGH conflict against it is listed. `waiting_on_human`
marks finished work waiting on a person, a review or a commit, and is never
stopped: findings against it are recorded and it is assessed like live work.

```json
"waiting_on_human": {
  "source": "accepted",
  "since": "2026-12-05T16:31:07+00:00",
  "waited_seconds": 5400,
  "reason": "ChangeSet chg_... was accepted; its landing commit has not been recorded yet (record_commit)",
  "changeset_id": "chg_..."
}
```

`source` is `accepted` for an `ACCEPTED` intent whose landing commit is not
recorded yet, and `marked` for work its owner marked with
`POST /v1/work/{id}/wait`. `GET /v1/intents/{id}` carries the same two fields
at the top of `data`, and `GET /v1/status` carries `waiting_on_human` on each
listed intent and a count on each group. See
[Conflict detection](conflict-detection.md#finished-work-waiting-on-a-human).

When there is something to say about the intent itself, `data` also carries
`warnings`, a list of strings. An intent with no scopes is published with a
warning that no scope-based conflict can be detected for it, and a key that
ends with an operation, such as `file:src/app.rs:modify`, is published with a
warning naming `file:src/app.rs` and the operation to declare instead. Neither
refuses the publish. See [Protocol](protocol.md#intent-publication).

`related_work` states what overlaps. Deciding what the overlap means is the
caller's, recorded with `POST /v1/assessments`:

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/assessments" \
  -d '{
    "agent_id": "agt_REPLACE_ME",
    "intent_id": "int_REPLACE_ME",
    "related_intent_id": "int_OTHER",
    "verdict": "conflicts",
    "rationale": "Their replacement removes the extension point this intent needs",
    "action": "rescoping"
  }' | jq .
```

`GET /v1/intents/{id}/assessments` reads them back. When the action is
`waiting` and the other intent is already waiting on this one, the answer also
carries `wait_cycle`; see [Wait cycles](conflict-detection.md#wait-cycles).

## Claim semantic work

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/claims" \
  -d '{
    "agent_id": "agt_REPLACE_ME",
    "intent_id": "int_REPLACE_ME",
    "scopes": [{"kind": "symbol", "key": "PaymentService"}],
    "reason": "Changing the provider boundary",
    "lease_seconds": 3600
  }' | jq .
```

Claims are always advisory. The response contains `claims`, `warnings` (the
overlap conflicts), and `"advisory_only": true`, plus `scope_warnings` when a
claimed key ends with an operation.

A claimed scope carries no operation, because the intent already declared one.
A `key` that ends in `=OPERATION`, such as `PaymentService=replace`, is rejected
with `400 INVALID_INPUT` rather than claimed as a symbol by that name, and so is
a `scope` query parameter on `GET /v1/work` written that way, unless some intent
declares that exact scope, which proves it is a real name. Any other `=` is
part of the key, as in `config:FEATURE=on`.

## Query work

Supported query parameters mirror the `WorkQuery` model:

```bash
fm_curl --get "$FOREMERGE_URL/v1/work" \
  --data-urlencode 'agent_id=agt_REPLACE_ME' \
  --data-urlencode 'status=IN_PROGRESS' \
  --data-urlencode 'scope=symbol:PaymentService' \
  --data-urlencode 'limit=50' | jq .
```

All filters are optional. `open=true` keeps only intents that are neither
COMMITTED nor DISCARDED, applied before the limit. The default limit is 50 and
the service clamps it to 1–500. Each returned item includes the intent, registered agent, recorded
claims, latest ChangeSet ID and object, reverse dependent intent IDs, and number
of open or coordinating conflicts.

Core reads are intentionally available over HTTP, MCP, and CLI with the same
domain shapes:

```bash
fm_curl "$FOREMERGE_URL/v1/agents" | jq .
fm_curl "$FOREMERGE_URL/v1/intents/int_REPLACE_ME" | jq .
fm_curl "$FOREMERGE_URL/v1/changesets/chg_REPLACE_ME" | jq .
fm_curl "$FOREMERGE_URL/v1/status" | jq .
```

`GET /v1/intents/{id}` and `GET /v1/status` each carry an `as_of_event`, the
latest event `seq` read in the same transaction as their open conflicts.

`GET /v1/status` caps each list at 25 entries and counts what it leaves out.
[The protocol](protocol.md) describes which entries each section keeps.

## Check conflicts

Check an existing intent:

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/conflicts/check" \
  -d '{"intent_id":"int_REPLACE_ME"}' | jq .
```

Or preflight unpublished work:

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/conflicts/check" \
  -d '{
    "agent_id": "agt_REPLACE_ME",
    "intent": "Add PayPal support to PaymentService",
    "scopes": [{"kind": "symbol", "key": "PaymentService"}]
  }' | jq .
```

Free-form `intent` text must be prose: an id-shaped value (`int_` followed by
32 hexadecimal characters) is rejected with `INVALID_INPUT` instead of being
compared as text, because that comparison would silently return a false
all-clear. Pass ids as `intent_id`.

An existing intent can also be checked against replacement scopes, for
example before rescoping it:

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/conflicts/check" \
  -d '{
    "intent_id": "int_REPLACE_ME",
    "scopes": [{"kind": "symbol", "key": "PaymentService", "operation": "remove"}]
  }' | jq .
```

That call, like the preflight, compares in memory and stores nothing: its
findings carry fresh `eph_` ids on every call, which `coordinate` and `resolve`
refuse. Only `intent_id` alone reads the stored `cfl_` conflicts.

The response includes `conflicts`, `checked_intents`, `blocking`, `policy`,
`ephemeral` and `as_of_event`. `ephemeral` is `true` when the ids are per-call
`eph_` ids and `false` for the stored read. `as_of_event` is the ledger's latest
event `seq` (the one [Events](#events) pages by), read in the same transaction
as the findings: two responses with the same value saw the same conflict state.
See [Conflict detection](conflict-detection.md) for rule evidence and limits.

Persisted conflicts can be listed with:

```bash
fm_curl "$FOREMERGE_URL/v1/conflicts" | jq .
```

Use `?status=OPEN`, `COORDINATING`, `RESOLVED`, `OVERRIDDEN`, or `DISMISSED` to
filter the list. `DISMISSED` means one of the linked intents was explicitly
discarded; the original evidence and event history remain.

A `cfl_*` row is a stable lifecycle identity. Each observation is retained
separately, so redetection cannot rewrite evidence attached to a resolution or
silently reopen `RESOLVED`, `OVERRIDDEN`, or `DISMISSED` work:

```bash
fm_curl "$FOREMERGE_URL/v1/conflicts/cfl_REPLACE_ME/detections" | jq .
```

The first observation emits `conflict.detected`; later observations emit
`conflict.redetected` and return `previously_settled: true` when the identity is
already terminal.

Resolve a conflict by recording both the agreed outcome and its rationale:

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/conflicts/cfl_REPLACE_ME/resolve" \
  -d '{
    "agent_id":"agt_REPLACE_ME",
    "resolution":"Introduce PaymentProvider first",
    "rationale":"Both provider implementations can depend on one contract"
  }' | jq .
```

## Start or discard work

Lifecycle operations act on an intent ID in the path:

```bash
fm_curl -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/work/int_REPLACE_ME/start" \
  -d '{"agent_id":"agt_REPLACE_ME"}' | jq .

fm_curl -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/work/int_REPLACE_ME/discard" \
  -d '{"agent_id":"agt_REPLACE_ME","reason":"superseded by shared provider work"}' | jq .
```

Add `"landed_ref":"main"` to the discard body for work that reached Git
without going through acceptance. The ref must resolve to a commit that holds
the intent's published ChangeSet commit, if it has published one, by ancestry
or by content as `record_commit` checks it, so a squash or rebase landing
qualifies. The candidate is the commit resolved at publication, and a ChangeSet
published with uncommitted changes, or before the repository's first commit,
is refused with `STALE_CHANGESET`. While only the branch the work was done on
holds the commit, the request is refused with `NOT_LANDED`.
The intent still ends `DISCARDED`; the commit and how it was shown are recorded
on the `work.discarded` event.

The start response is the updated intent and includes an `open_conflicts`
snapshot (count and ids of OPEN or COORDINATING conflicts touching it, and the
`as_of_event` they were read at, which includes the start itself),
because a later publish by another agent can create a conflict after your own
publish returned none.

Discarding records the speculative outcome; it does not delete history or Git
objects. The `reason` must be non-empty: an empty or whitespace-only reason is
rejected with `INVALID_INPUT` (a breaking change in 0.2.0).

## Mark finished work as waiting on a human

Finished work that waits on a review or a human commit stays open, and its
owner marks it so that it is never treated as stopped work, as
`foremerge work wait` and the `mark_waiting` MCP tool do:

```bash
fm_curl -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/work/int_REPLACE_ME/wait" \
  -d '{"agent_id":"agt_REPLACE_ME","reason":"review of pull request 61"}' | jq .

fm_curl -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/work/int_REPLACE_ME/resume" \
  -d '{"agent_id":"agt_REPLACE_ME"}' | jq .
```

Only the owner may mark or resume (`403` with `FORBIDDEN` otherwise). Marking
is allowed in `IN_PROGRESS`, `PROVISIONAL` and `VALIDATED` and keeps the
intent's status; any other state returns `422` with `INVALID_TRANSITION`,
including `ACCEPTED`, which already counts as waiting. An empty `reason`
returns `400` with `INVALID_INPUT`. Marking again replaces the reason and
restarts the wait. Resuming work that is not marked returns `422` with
`INVALID_TRANSITION`. A claim on the intent also resumes it, and committing or
discarding it ends the wait; publishing a ChangeSet revision does not. Both
responses are the intent view `GET /v1/intents/{id}` returns.

## Adopt stopped work

Adoption hands an intent whose agent has stopped to the calling agent, as
`foremerge work adopt` and the `adopt_work` MCP tool do:

```bash
fm_curl -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/work/int_REPLACE_ME/adopt" \
  -d '{"agent_id":"agt_REPLACE_ME","reason":"the owning session ended mid-task"}' | jq .
```

The gates apply and none can be waived. The intent must be `INTENT`,
`CLAIMED`, `IN_PROGRESS` or `PROVISIONAL`, or the call returns `422` with
`INVALID_TRANSITION`. It must hold no live claim, nothing may have happened on
it for two hours, its owner must have made no Foremerge call for two hours,
and it must not be marked as waiting on a human, or the call returns `403`
with `FORBIDDEN` naming the gate. An empty `reason` returns `400` with
`INVALID_INPUT`.

An intent with a published ChangeSet returns `422` with `PUBLISHED_CHANGESET`
even when the gates pass, because finished work waiting on review looks the
same as abandoned work once its lease lapses. The message names the
ChangeSet. Add `"allow_published_changeset":true` to adopt it anyway; that
waives this refusal and nothing else, and the `intent.adopted` event records
the ChangeSet as `published_changeset_id`.

The response is the updated intent, owned by the caller in the status it had.
Its expired claims are released, so claim again before editing; claiming
works in `PROVISIONAL` and `VALIDATED` too, and leaves the status as it is. A later write
by the previous owner on that intent returns `403` with `FORBIDDEN`, and the
message names the adopting agent, the time and the reason.

## Publish a ChangeSet

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/changesets" \
  -d "$(jq -n --arg worktree "$PWD" '{
    agent_id: "agt_REPLACE_ME",
    intent_id: "int_REPLACE_ME",
    summary: "Introduce PaymentProvider and StripePaymentProvider",
    files: ["src/payments.rs"],
    symbols: ["PaymentProvider", "StripePaymentProvider"],
    contracts: ["payment-provider"],
    dependencies: [],
    tests: [{command:"cargo test",status:"passed",summary:"reported by agent"}],
    decisions: [{
      title:"Use a provider trait",
      rationale:"Keep Stripe and PayPal compatible",
      alternatives:["replace PaymentService directly"]
    }],
    provenance: {source:"agent"},
    git_ref: "HEAD",
    worktree: $worktree
  }')" | jq .
```

Foremerge derives available Git context and returns the persisted ChangeSet,
including its fingerprint, status, and `supersedes_changeset_id` when it is a
revision. Publishing a revision after validation invalidates the prior gate and
returns the intent to `PROVISIONAL`.

The request also accepts an optional `base_ref` naming the true diff base
commit; a base equal to the candidate itself is rejected with `INVALID_INPUT`.
When omitted, the base is derived from the candidate commit's first parent.
The response's `provenance.git` object records the resolved `candidate`,
`base_ref`, `base_resolution` (`caller_supplied`, `first_parent`,
`root_commit`, `shallow_boundary`, or `unborn_worktree`), and `diff_hash` over
the actual `git diff <base> <candidate>` patch bytes.

The response also carries an `open_conflicts` snapshot (count and ids of OPEN
or COORDINATING conflicts touching the intent at that moment), so an earlier
publisher learns about conflicts that later publishes created against it.

Its `provenance.scope_check` is an advisory comparison of the files the
ChangeSet changed, derived from Git, with the intent's declared `file:` scopes:
`changed_files`, `empty_changeset`, `scope_drift` (changed files no declared
scope covers), `scope_unmet` (declared scopes nothing changed) and
`not_checked` (what was not compared, and why). It never refuses the publish or
gates acceptance, and later reads return the same object. See
[Scope check](protocol.md#scope-check).

## Validate a ChangeSet

Validation over HTTP runs a check by name from the repository's trusted
registry, the same registry MCP's `run_verification` uses. Configure the check
once from the CLI, where its argument vector and timeout are set:

```bash
foremerge checks set test -- cargo test --all-targets
```

Then name it in the request:

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/changesets/chg_REPLACE_ME/validate" \
  -d '{"check":"test"}' | jq .
```

The check runs in the ChangeSet's recorded worktree, at its root; the request
cannot name another directory, because the fingerprint is the same from anywhere
inside a worktree while a command's behaviour is not. The registry is resolved
from the repository the coordination store is bound to, never from the request
or the daemon's working directory. A body carrying a raw `command` array, a
`worktree`, or any field other than `check`, is rejected with `INVALID_INPUT`
before anything runs, and an unconfigured name
returns `NOT_FOUND`. To run an arbitrary argument vector, use
`foremerge changeset validate <id> -- <argv...>` on the CLI.

The immediate result includes pass/fail, exit code, stdout, stderr, duration,
fingerprint, and run time. Stdout and stderr are each limited to their final
16 KiB. Treat captured output as potentially sensitive.

Every completed command is immutable audit evidence, including a passing run
whose final snapshot became stale before it could update lifecycle state:

```bash
fm_curl \
  "$FOREMERGE_URL/v1/changesets/chg_REPLACE_ME/validation-attempts" | jq .
```

An attempt records `authoritative`, `stale_reason`, expected and observed
fingerprints, changed paths, excluded untracked paths, and the exclusion-ruleset
digest. Acceptance consults only an authoritative passing validation for the
current fingerprint. A stale error names newly changed and removed paths.

Checks that intentionally create generated output can use operator-owned,
digest-bound exclusions configured only through `foremerge
validation-exclusions`. See [ADR 0001](adr/0001-validation-exclusion-rules.md).
Excluded paths are untracked-only and must still be removed before acceptance's
strict clean-worktree check.

## Accept a ChangeSet

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/changesets/chg_REPLACE_ME/accept" \
  -d '{
    "git_ref":"HEAD",
    "allow_high_conflicts":false,
    "allow_unverified":false,
    "override_reason":null
  }' | jq .
```

Acceptance requires fresh passing validation and a clean resolvable Git ref.
Open high-severity conflicts fail the gate unless the caller explicitly opts
into the override and supplies a non-empty `override_reason`; Foremerge stores
that reason as a decision and marks those findings `OVERRIDDEN`.

`allow_unverified` is the second operator override. It accepts work Foremerge
did not verify, or verified as failing, regardless of the configured acceptance
policy, and it also requires a non-empty `override_reason`. The outcome is
recorded on the ChangeSet as `UNVERIFIED` with that reason rather than being
presented as a check that passed.

Both overrides are operator actions. This API and the CLI are the operator
surfaces and accept them; MCP is the agent surface and rejects them outright,
so an agent that believes an override is justified has to ask a person. That
split is a guardrail against a confused agent, not an authorization boundary:
the daemon token is what separates an operator from anyone else, and anyone
holding it can act on either surface. See [`SECURITY.md`](../SECURITY.md) and
[limitations](limitations.md).

Declared
ChangeSet dependencies must already be accepted or committed; each dependency's
stored `accepted_commit` must remain matched by its namespaced ref and be present
in the candidate's Git ancestry, or, for a `COMMITTED` dependency, its recorded
`integration_commit` must be. The selected ref must resolve to the validated
worktree `HEAD`. Successful acceptance records both that immutable hash and the
accepted namespaced Git ref; it does not merge a branch.

## Record a commit

After integration through ordinary Git or a pull request, record the durable
commit against the ChangeSet:

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/changesets/chg_REPLACE_ME/commit" \
  -d '{"git_ref":"main"}' | jq .
```

This stores the supplied hash as `integration_commit` without replacing
`accepted_commit`, updates protocol provenance, and releases active claims.
Foremerge verifies that the supplied ref resolves to a commit that contains the
accepted candidate: either as an ancestor, or, after a squash or rebase merge,
by holding every change the candidate made (see
[Git integration](git-integration.md#recording-the-landing-commit)). Otherwise
it fails with `TARGET_DIVERGED`, names what is missing and says what to do
next. It fails with `NOT_LANDED` while only the branch the work was done on
holds the commit (see
[Finished is not landed](git-integration.md#finished-is-not-landed)). The committed ChangeSet records how containment was shown in
`provenance.integration`:

```json
{"method":"content","merge_bases":["<sha>"],"paths_checked":2,"paths_with_other_changes":["CHANGELOG.md"],"added_lines":{"base":"<sha>","files_checked":2},"intent_trailers":["int_..."]}
```

`method` is `ancestor` or `content`; `merge_bases`, `paths_checked` and
`paths_with_other_changes` appear only for `content`. `added_lines` and
`intent_trailers` come from two advisory checks that run for both and never
refuse the record: a line count that hints whether what the ChangeSet added is
still in the commit, and which `Foremerge-Intent` trailers it carries. When either finds
something, the response carries a `warnings` array (`dropped_lines`,
`intent_trailer_mismatch`); see
[Git integration](git-integration.md#after-the-record-dropped-lines-and-intent-trailers).
Every later read of the ChangeSet returns it, and the
`changeset.committed` event stores the same object as the immutable copy. The
caller
remains responsible for supplying the intended target ref; Foremerge does not
perform the merge.

## Coordinate and read the inbox

```bash
fm_curl \
  -H 'content-type: application/json' \
  -X POST "$FOREMERGE_URL/v1/coordinate" \
  -d '{
    "from_agent_id":"agt_STRIPE",
    "to_agent_id":"agt_PAYPAL",
    "conflict_id":"cfl_REPLACE_ME",
    "message":"I will extract PaymentProvider first; please depend on that intent."
  }' | jq .

fm_curl \
  "$FOREMERGE_URL/v1/agents/agt_PAYPAL/inbox" | jq .
```

Messages are durable state, and reading them changes nothing. An agent also
sees them, with everything else other agents did around its open work, in its
updates:

```bash
fm_curl --get "$FOREMERGE_URL/v1/agents/agt_PAYPAL/updates" \
  --data-urlencode 'after=u1.2401.5b0e8c41d7f2' \
  --data-urlencode 'limit=50' | jq .
```

It returns `{entries, next_cursor, more}`; pass `next_cursor` back as `after`
to read on. A cursor from another agent or ledger, or from before a reset or
restore, is refused with `INVALID_INPUT`. Unknown query parameters are refused. See
[Updates](protocol.md#updates) for the entry kinds.

## Events

Read events after a known sequence:

```bash
fm_curl --get "$FOREMERGE_URL/v1/events" \
  --data-urlencode 'after_seq=0' \
  --data-urlencode 'limit=100' | jq .
```

Store the last consumed `seq` and request later events. The endpoint returns
ordinary JSON; it is not SSE or a long-lived stream.

## Graph

```bash
fm_curl "$FOREMERGE_URL/v1/graph" | jq .
```

The response has `nodes` and `edges` arrays. Use typed endpoints for lifecycle
automation; the graph is intended for exploration, dependency inspection, and
visualization.

## Errors and retries

Invalid scopes handled inside an operation, missing entities, ownership
violations, illegal state transitions, stale validation, and acceptance
failures return non-2xx responses with an explanatory error. A validation
command that exits nonzero, times out, or cannot start is still a completed
validation operation: it returns `200` with `passed: false`, records the
evidence, and leaves the ChangeSet unvalidated.
Malformed JSON can be rejected earlier by Axum as described above.

The current status mapping is:

| Error code | HTTP status |
| --- | --- |
| `INVALID_INPUT` | `400` |
| `UNAUTHORIZED` | `401` |
| `FORBIDDEN` | `403` |
| `RESOURCE_LIMIT` | `413` |
| `NOT_FOUND` | `404` |
| `METHOD_NOT_ALLOWED` | `405` |
| `STATE_RACE` | `409` |
| `NOT_READY` | `503` |
| `INVALID_TRANSITION`, `CHECK_FAILED`, `STALE_CHANGESET`, `BLOCKING_CONFLICT`, `UNSATISFIED_DEPENDENCY`, `TARGET_DIVERGED`, `NOT_LANDED`, `PUBLISHED_CHANGESET` | `422` |
| unclassified failure | `500` |

Before retrying a mutation after a transport failure, query current state. The
API does not promise general HTTP idempotency keys. Generated IDs and the
append-only event log make duplicate semantic actions visible, but clients
should not assume a repeated POST is deduplicated.

`POST /v1/intents` is the one exception, and a narrow one. A publish that
repeats an intent the same agent still has active on the same task, with the
same summary, scopes, operations (each declared or inferred as before) and
`depends_on`, returns that intent instead of storing a second. It is matched
by content, not by a key: once the earlier intent is accepted, committed or
discarded, or under a newly registered agent, the same request publishes new
work. See [Protocol](protocol.md#intent-publication).

### Shutdown

On SIGINT or SIGTERM the daemon stops accepting new connections and gives
in-flight operations, including validation, up to 30 seconds to finish. If the
drain completes the daemon exits 0.

If the grace expires with requests still in flight, the daemon does not wait for
them. It abandons the remaining request futures (which terminates the validation
subprocess trees Foremerge started itself), then allows up to 5 more seconds for
blocking work that cannot be cancelled, and then exits 1. The process therefore
exits within roughly 35 seconds of the signal.

Two things survive that forced exit:

- A child process Foremerge did not start under a validation guard, such as a
  wedged `git` invocation inside a request, is not killed and can outlive the
  daemon. Foremerge stops waiting for it; it does not reap it.
- Further signals sent during the drain are ignored. The first SIGINT or SIGTERM
  starts the bounded sequence above and the daemon exits on its own; SIGKILL is
  the only way to end it sooner.
