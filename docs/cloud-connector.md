# Cloud connector

Foremerge's first cloud connector gives a local open-source installation a
durable, verifiable view of one Foremerge Cloud project. It combines the
pull/cache connector and a bounded Agent/Intent/Conflict-lifecycle reducer with
publish-through for new agent registrations, intent publications, and the
bounded conflict coordination/approval/resolution vertical. Other mutations
remain local-only.

## Commands

```sh
# Interactive developer login (recommended).
foremerge cloud login --base-url https://cloud.foremerge.com

foremerge cloud status
foremerge cloud flush --max-commands 100 --timeout-seconds 15
foremerge cloud sync --page-size 250 --max-pages 100 --timeout-seconds 15
foremerge cloud logout
foremerge cloud unlink

# Destructive continuity recovery, only for a terminal FIFO blocker.
foremerge cloud abandon-origin \
  --failed-command cmd_... \
  --reason 'project head cannot be reconciled' \
  --acknowledge-local-cloud-divergence

# Explicit hosted/CI mode remains available.
export FOREMERGE_CLOUD_TOKEN='...'
foremerge cloud link \
  --project prj_example \
  --base-url https://cloud.foremerge.com \
  --credential-ref env:FOREMERGE_CLOUD_TOKEN

```

All commands support global JSON output. `link` generates and
persists an origin id unless `--origin` supplies one. Replacing a different
link requires `--force`; replacement does not erase evidence from the previous
project.

The version-2 link file lives at `.git/foremerge/cloud.json` through Git's
common directory, so linked worktrees resolve one configuration. It contains
a durable link-generation id plus the project id, service base URL, origin id,
credential reference, and link time. SQLite mirrors the immutable service,
project, and origin identity for that generation. Device login additionally
binds the server-issued tenant and connector ids exactly once. A stale
file/SQLite/credential pairing disables enqueue and delivery.

Interactive login stores access and refresh material only in the operating
system credential store through the maintained Rust `keyring` facility. The
link file receives a random nonsecret locator such as
`keyring:fmc_0123...`, never the credential. If the OS credential store is
unavailable, login fails; Foremerge has no plaintext fallback. Explicit
`env:VARIABLE` references remain supported for hosted/CI operation. Credential
values are never written to the link file, SQLite, command output, errors, or
logs. Production service URLs must use HTTPS;
loopback HTTP is accepted for local testing.

### Device authorization and logout

`cloud login` posts to the control service's device endpoint, immediately
shows the verification URL and user code, then polls at the server-provided
interval. It handles `authorization_pending`, increases the interval by five
seconds for `slow_down` (capped at 15 seconds), and stops explicitly for
expired, denied, or invalid grants. The device code and all returned tokens are
never printed. The token response is authoritative for `tenant_id`,
`project_id`, `origin_id`, and `connector_id`; a local override cannot silently
replace any of those values.

In `--json` mode login writes two newline-delimited objects so automation does
not have to wait blindly:

```json
{"ok":true,"event":"cloud_device_authorization","data":{"user_code":"ABCD-EFGH","verification_uri":"https://cloud.foremerge.com/device","verification_uri_complete":"https://cloud.foremerge.com/device?user_code=ABCD-EFGH","expires_in":600,"interval":5}}
{"ok":true,"data":{"authenticated":true,"linked":true,"credential_ref":"keyring:fmc_...","connector_id":"conn_...","tenant_id":"ten_...","project_id":"prj_...","origin_id":"orgn_..."}}
```

`cloud logout` first requests no-oracle remote revocation with the current
refresh token and removes the local keyring item only after the control service
accepts it. A remote failure is explicit and preserves the local credential.
Before showing the authorization prompt, login writes the device code and poll
deadline to a keyring-only pending-login record plus a nonsecret
`.git/foremerge/cloud-auth-recovery.json` pointer. A committed exchange whose
first response is truncated, or a process restart while polling, therefore
reuses the same device code instead of minting another grant. After exchange,
the keyring record becomes `pending_revocation` before token validation or link
activation. If validation or linking
fails, Foremerge revokes and cleans up; if both linking and revocation fail,
`cloud status` reports `login_recovery_required` and `cloud logout` retries the
same grant without requiring a completed link. If either prerequisite cannot
be persisted before polling begins, login fails before asking the user to
authorize, so it cannot create an unreachable connector grant.
`cloud logout --local-only` is the deliberately named recovery option when the
service cannot be reached; it removes only the local keyring item and preserves
the repository link and all evidence. It can also remove an undecodable
keyring document without parsing it, but cannot confirm or later retry remote
revocation; the connector grant may remain live until an administrator revokes
it or it expires. Environment credentials are managed by their host and cannot
be removed by this command.

Access tokens refresh proactively within 60 seconds of expiry and once after a
401. Rotation stores a secret `refresh_in_flight` record in the keyring with a
stable `rotation_id`, then sends the same `{refresh_token, rotation_id}` on any
retry. SQLite holds only a short per-link lease, preventing two processes in
one repository from rotating concurrently. The control service retains a
short encrypted exact-response replay, so a lost response or crash can recover
the new refresh generation without reusing the old token for ordinary API
access. If logout encounters an in-flight rotation, it recovers that exact
response before revoking the new token; a generic no-oracle response for the
previous token is not treated as proof that the current grant was revoked.
Every token response carries one authoritative whole-second UTC RFC3339
`issued_at`. Both access and refresh expiry are calculated from that issuance
time, not from when a replay arrives, so a delayed exact response cannot extend
either lifetime locally. Access lifetime is bounded to the 300-second contract,
refresh lifetime to at most 366 days, future issuance beyond a five-minute
clock-skew window is rejected, and checked timestamp arithmetic prevents a
malicious response from overflowing local expiry calculations. If a committed
device exchange arrives with an incomplete or malformed body, the client polls
the same device code again within its original lifetime so the server's exact
exchange replay can recover the response.

After durably storing the initial response, login immediately performs one
crash-safe idempotent refresh before activating the link. That acknowledges the
device exchange and lets the service clear its initial replay marker; pruning
an unacknowledged consumed-device response revokes its connector instead of
leaving an orphan grant. The refresh replay itself is intentionally bounded by
the service (currently about ten minutes). A crash after that rotation commits
but before the returned generation reaches the keyring is recoverable only
inside that window. A distinct rotation acknowledgement or server-side
auto-revocation policy remains a pre-alpha follow-up for eliminating that last
bounded ambiguity.

A version-1 link has no durable generation or tenant binding. It must be
upgraded explicitly with `cloud link`. Any pre-generation outbox row is moved
to immutable `cloud_outbox_legacy_quarantine`; Foremerge never guesses its
destination from the mutable link file. Reusing that legacy origin keeps
sequence allocation quarantined. Relink with a newly provisioned `--origin`
to establish a ready generation.

## Pull protocol

One sync uses these endpoints:

```text
GET /.well-known/foremerge-snapshot-key
GET /sync/v1/projects/{project_id}/status
GET /sync/v1/projects/{project_id}/events?after={cursor}&limit={page_size}
GET /sync/v1/projects/{project_id}/snapshots/latest
```

The snapshot/key endpoints are requested only when the durable cursor predates
retained event history. Requests use bounded timeouts, at most three attempts,
and short exponential backoff for transport failures, HTTP 408/429/5xx, or an
explicit retryable cloud error. Redirects are refused so an origin cannot move
the bearer credential to another endpoint.

For every event page, the connector requires:

- the configured project and one stable tenant;
- supported schema version;
- a contiguous sequence from the durable cursor;
- `prev_hash` equal to the last verified head;
- a bare lowercase SHA-256 `event_hash` over sorted-key canonical JSON of every
  public event field except `event_hash`;
- an RFC3339 UTC timestamp normalized to microseconds;
- page cursor/version consistency; and
- the computed terminal hash to match the status head when the pull reaches
  that advertised head.

The page and verified-cache cursor update commit in one immediate SQLite
transaction. An identical old event is counted as a duplicate; a changed event
at an old sequence, a gap, a tenant change, or a hash mismatch aborts the whole
page and leaves that cursor unchanged. A separate immediate reducer transaction
applies the verified suffix to typed projections and its own cursor. A crash
between those commits is safe: the next sync replays the immutable cached suffix
before requesting anything newer.

## Retention bootstrap

If `cursor + 1` is older than `earliest_available_seq`, sync downloads the
latest snapshot and the server's well-known Ed25519 key. It checks the project,
tenant, schema, retention boundary, key id, `sha256:<hex>` payload hash, and the
signature over sorted-key canonical JSON of every snapshot field except
`payload_hash` and `signature`. The signed material includes projection data,
including provider observations.

Only after verification does one transaction cache the immutable snapshot,
apply its supported Agent, Intent, and fresh OPEN Conflict projections, and
advance both heads to the snapshot head. Sync then verifies, stores, and reduces
the retained event tail. Claims and provider observations remain in the signed
cached snapshot but are not materialized by this bounded reducer.

## Bounded inbound reducer

Schema 12 distinguishes the immutable verified-cache head from the applied
projection head. The reducer currently accepts exactly:

- `agent.registered`, with entity type Agent/agent, matching `entity_id` and
  `actor_id`, and a payload containing exactly a full shared `Agent` plus
  `assurance: "authenticated_client_reported"`; and
- `intent.published`, with entity type Intent/intent, matching `entity_id` and
  its agent actor, and a direct full shared `Intent` payload; and
- `conflict.detected`, with entity type Conflict/conflict, a bare full shared
  `Conflict` payload, a matching entity id, and an initiating actor that owns
  one of its two project-bound intents. The current reducer accepts only the
  coordinator's fresh `OPEN`, non-settled lifecycle shape, known detector kinds
  and severities, normalized scope, canonical intent-pair orientation, and
  object evidence.
- `coordination.sent`, with a closed `{message, transition}` payload;
- `conflict.resolution_approved`, with a closed proposal-bound
  `{approval, transition}` payload; and
- `conflict.resolved`, with the complete terminal conflict post-image and its
  one immutable resolution record.

It writes ordinary `agents`, `tasks`, `intents`, `intent_scopes`, `conflicts`,
and graph projections directly inside the reducer transaction. It never calls
the normal mutation service, runs conflict detection, creates a synthetic
`conflict_detection`, or appends to the local `events` journal. Stable
client-chosen agent and intent ids reconcile a pending local attempt with its
canonical event as one user-visible row. Local-only worktree/Git fields and
private intent rationale/metadata remain local. So does what became of the work
here: claiming, starting, finishing and discarding are not published to Cloud,
so a replayed event or snapshot never moves a local status or activity time
backwards. A cloud projection provenance
sidecar records `CLOUD_ONLY` versus `LOCAL_RECONCILED` and retains the canonical
remote JSON.

Conflict ids require an additional schema-16 alias boundary. A linked local
publish may already have materialized an equivalent lifecycle under a local
random `cfl_*` id before the coordinator independently chose its canonical
`cfl_*` id. Foremerge requires exact semantic equivalence, preserves the local
id and its immutable audit/detection history, and records a durable bijective
cloud-id-to-local-id alias. When no equivalent local lifecycle exists, the
typed row uses the cloud id directly. It never renames or deletes the local row,
relaxes lifecycle uniqueness, or fabricates an observation. Canonical hosted
coordination, proposal approvals, and resolution advance that alias through a
schema-18 projection store. CLI, MCP, and loopback API writes for an aliased
conflict are remote-first: they enqueue the canonical Cloud id and do not create
a local message, approval, decision, event, or status transition from either
the request or receipt. Direct local-only library mutation remains guarded with
`CLOUD_AUTHORITATIVE_CONFLICT`. Dismissal and override remain unsupported until
their terminal evidence records are defined.

Conflict projection is separable from claims in the data model, but not from a
claim command's complete replay suffix: the coordinator emits its overlap
conflict immediately before the still-unsupported claim event. The reducer
therefore rolls that transaction back and leaves both events unapplied. A
publish-intent conflict has no such unsupported follower and is replay-complete.
A snapshot containing conflicts applies when claims and provider observations
are empty and every COORDINATING/RESOLVED status is justified by the complete
message/approval/resolution graph. Missing, cross-conflict, or digest-mismatched
evidence rolls the typed projection back while retaining the verified snapshot.

An unsupported event kind or malformed supported payload fails closed and
rolls back every typed change in that reducer transaction. Its cryptographically
verified cache row remains durable, while `applied_projection_cursor` does not
advance. `verified_cache_cursor`, `verified_cache_head_hash`,
`applied_projection_cursor`, `applied_projection_head_hash`,
`projection_lag_events`, `projection_last_error_code`, and
`coverage.remote_projection_applied` make that distinction explicit. Replaying
the same cached suffix or restarting after projection commit is idempotent.
The same rule applies to retention bootstrap: a signed snapshot is cached, but
its applied head does not advance if `claims` or `provider_observations` is
non-empty, or if a conflict has an unsupported lifecycle shape. Status exposes
`CLOUD_UNSUPPORTED_SNAPSHOT_PROJECTION` until a reducer that understands the
whole signed state can apply it; the client never reports a partial snapshot as
the remote projection.

## Durable command delivery

`cloud flush` sends only version-1 command envelopes already committed to
`cloud_outbox`, in ascending origin sequence. It never derives commands from
the local event journal and never calls a local mutation command. Each request
uses the linked credential as a bearer token and posts to:

```text
POST /sync/v1/projects/{project_id}/commands
```

Before any network attempt, one immediate SQLite transaction verifies the
active link generation and tenant, changes the row to `IN_FLIGHT`, increments
its durable attempt count, and records a lease. The worker validates
link/tenant/project/origin scope, envelope/column equality, any optional
expected project version, schema and identifier rules, the 256 KiB request limit, and
`sha256:<lowercase hex>` over recursively sorted compact JSON of the typed
`command` value. The hash deliberately excludes envelope metadata, matching
the coordinator's idempotency contract. A second immutable hash covers the
exact compact envelope bytes, including correlation and causation metadata;
delivery posts those stored bytes without reserializing them.

Agent registration and intent publication omit `expected_project_version`.
Those identity-based commands are re-evaluated against the coordinator's
authoritative state, so two origins that observed the same head can both remain
valid and idempotent; origin sequencing still orders commands within each
origin. The nullable field and durable column preserve compare-and-swap support
for future state-sensitive commands, whose receipts must advance their stated
version by exactly one.

The coordinator accepts the exact next sequence for an origin. It checks an
existing `command_id` before sequence/version preconditions, so retrying the
identical envelope after an ambiguous disconnect returns the original receipt
with `replayed: true`; reusing that id with a different hash is a terminal
`IDEMPOTENCY_COLLISION`. The client requires the receipt's command, project,
next project version, and optional event range to match. It inserts the
immutable receipt and moves
the outbox row to `ACKNOWLEDGED` in one transaction.

Transport failures, truncated responses, HTTP 408/429/5xx, and server errors
explicitly marked retryable move the row back to `PENDING` with a bounded,
capped backoff. One invocation makes at most three immediate attempts at the
same serialized envelope; subsequent invocations can safely continue until a
receipt is recovered. Protocol, authorization, sequence, version, body-hash,
or receipt failures move the row to `FAILED` with a machine-readable code. A
later explicit flush may retry failures repaired outside the command, such as
refreshed credentials or a reactivated project. Sequence/version conflicts and
invalid command/receipt evidence remain blocked for reconciliation rather than
being blindly replayed. An unexpired lease prevents a second worker from
sending the same row; an expired lease is reclaimed after a crash. A stale
worker's failure cannot overwrite a newer attempt, while any valid receipt can
finish the command safely.

### Publish-through mutation adapters

When a verified version-2 link is active, the CLI, MCP, and loopback JSON API
use the same adapter for `register_agent` and `publish_intent`. It allocates the
local entity ids first, writes the local attempted mutation/event, allocates the
per-link `origin_seq`, and inserts the exact `CommandEnvelope` in one
`BEGIN IMMEDIATE` transaction. Any validation, link-generation, sequence, or
outbox insert failure rolls back all of those writes together.

The same CLI, MCP, and loopback API surfaces route `coordinate_with_agent`,
`approve_conflict_resolution`, and `resolve_conflict` to Cloud only when the
target is a durable cloud-conflict alias. The adapter converts the preserved
local id back to the canonical Cloud id, runs the shared lifecycle planner over
the current verified projection, and accepts only canonical Cloud message and
approval ids as resolution evidence. The outbox command is the durable local
attempt record. A matching receipt returns
`local_projection_state: "AWAITING_VERIFIED_SYNC"`; it never authorizes a local
projection write. Event or signed-snapshot replay is the sole route by which
the local lifecycle changes.

After commit, the adapter drives the ordered outbox until the exact command has
an immutable matching receipt. Only then does the response gain:

```json
{
  "cloud": {
    "delivery_state": "ACKNOWLEDGED",
    "canonical": true,
    "command_id": "cmd_...",
    "origin_seq": 1,
    "project_version": 1
  }
}
```

If the cloud cannot acknowledge the command, the surface returns
`CLOUD_MUTATION_DEGRADED` (HTTP 503 on the loopback API). The error says that
the local attempt and command id are durable; it never presents offline work as
canonical success. Automatic CLI, MCP, and loopback API delivery share one
two-second wall-clock deadline across all HTTP attempts and retry backoff. A
deadline releases any claimed lease back to immediately retryable `PENDING`
state. If cancellation interrupts credential rotation, it also releases only
that process's SQLite refresh lease while retaining the keyring's stable
`refresh_in_flight` marker, so an immediate flush can replay the same rotation
pair safely. `cloud flush` remains an explicit operator action with its
independently configured timeout (15 seconds by default) and safely resumes the
exact stored
bytes after a crash, ambiguous response, or temporary outage. Unlinked calls
keep their pre-cloud response shape and do not create outbox rows.

The client enforces a minimal-data boundary before hashing or persistence. The
exact non-empty transmitted fields are:

- registration: `agent_id`, trimmed `name`, optional `model`, and
  `capabilities`; `worktree` is forced to null, so no local path is sent;
- intent publication: `intent_id`, `task_id`, `agent_id`, trimmed `task` and
  `summary`, normalized structured `scopes`, and `depends_on` ids;
  `rationale` is forced to null and `metadata` to an empty object;
- conflict coordination: canonical conflict id, client-chosen message id,
  endpoint agent ids, and the normalized message;
- proposal approval: canonical conflict id, client-chosen approval id,
  approver agent id, and normalized resolution/rationale; and
- conflict resolution: canonical conflict id, resolver agent id, normalized
  resolution/rationale, and bounded canonical message/approval citation ids.

Therefore source, diffs, prompts/reasoning, secrets, environment data, and full
stdout/stderr held in free-form local fields cannot enter these envelopes. The
local attempted record still retains the user's worktree, intent rationale,
and intent metadata. Lifecycle message, resolution, and rationale text is
deliberately shared coordination content and is not value-level secret-scanned;
users must keep credentials and private source out of it.

## Durable state and status

Cloud-prefixed SQLite tables keep replication state, immutable inbound events,
immutable snapshots, an idempotent command-receipt mapping, durable link
generations, immutable legacy quarantine, and a generation-scoped outbox with
pending/in-flight/acknowledged/failed state plus attempt, lease, and retry
timestamps. Schema 15 adds an append-only failure ledger with HTTP status,
effective retryability, a bounded token-scrubbed message, bounded structured
details, and a validated `Retry-After` value. These records survive a later
successful retry. A typed enqueue primitive allocates `origin_seq`,
binds an optional `expected_project_version`, stores the exact envelope and both hashes,
and advances the generation counter in one immediate transaction. Agent
registration, intent publication, and the bounded hosted conflict lifecycle
invoke it with no project-version precondition from their CLI/MCP/JSON
adapters. Other mutations remain local-only.

`cloud status` reports, among other fields:

- link-generation id/state, tenant-binding and sequence-quarantine state,
  configured project, tenant, connector id, service origin, connector origin,
  credential kind/state/expiry, refresh-in-flight state, and credential
  availability;
- verified-cache cursor/hash, applied-projection cursor/hash and lag, cloud
  head/hash, project version/status, retention boundary, and remote lag;
- freshness and a machine-readable stale reason;
- coverage kind/start/through sequence and snapshot id;
- cached event, immutable receipt, per-state current-generation outbox,
  inactive unresolved and legacy-quarantine counts, enqueue readiness/reason,
  ready-to-retry and invariant-violation counts, preserved project/local event
  counts, the next retry time, latest delivery error code, and the complete
  structured diagnostic for the FIFO-blocking failed command;
- `recovery_required`, `continuity_state`, `local_cloud_divergence`, and
  abandoned-generation/unresolved counts; and
- the explicit boundary
  `mutation_mode: "agent_intent_and_conflict_lifecycle_publish_through"` and
  `local_history_queued: false`.

`foremerge doctor` includes the same recovery state and structured blocker.
An acknowledged row without its immutable receipt is reported as an invariant
violation and blocks delivery, unlink, and forced relink.

### Terminal command recovery

Foremerge never offers a command-level skip. Repairable failures remain bound
to their original FIFO stream and must be retried with `cloud flush`. When the
coordinator has returned a completed, non-retryable error (for example a 409
`PROJECT_VERSION_CONFLICT`) and that immutable command can no longer be
reconciled, `cloud abandon-origin` is the explicit escape hatch. It requires
the exact lowest-sequence failed command id, an audit reason, and the long-form
divergence acknowledgement flag. It refuses pending/in-flight commands,
receipt-bearing rows, retryable or externally repairable failures, local
invariant failures, stale command ids, and live leases.

Abandonment appends one immutable generation-wide record and changes only the
generation's sequence status to `QUARANTINED`. It does not delete, rewrite,
renumber, acknowledge, replay, or copy the failed command or any later command.
Delivery and enqueue fail closed for that origin. The repository stays linked
long enough to revoke a keyring connector with `cloud logout`; then
`cloud unlink` is allowed despite the preserved unresolved evidence. An
environment-backed operator must revoke the host-managed credential before
unlinking. A later login/link must receive a genuinely new origin; Foremerge
rejects every attempt to reactivate the abandoned project/origin pair. Status
continues to report `local_cloud_divergence: true` after a fresh link while any
abandoned unresolved evidence remains.

`cloud unlink` retires the active generation and deletes only the versioned
link file. It deliberately preserves the local product, inbound evidence,
snapshots, receipts, outbox rows, quarantine, and cursor state. A keyring-backed
link must complete `cloud logout` first, preventing unlink from deleting the
only locator for a live grant; environment-managed links may unlink normally.
Unlink and forced relink also refuse to proceed while the active generation has
pending, in-flight, failed, or receipt-missing acknowledged commands. The only
exception is unlink after the explicit whole-origin abandonment above; every
row remains immutable evidence.

## Remaining publish-through boundary

True shared cloud operation still requires adapting claims, work-start,
heartbeats, assessments, ChangeSets, validation,
acceptance, and later lifecycle mutations through the same atomic attempt and
receipt boundary. Claims, changesets, validations, provider observations,
dismissal, and override still stop the applied cursor even though verification
and immutable caching remain valid. Coordination messages, explicit approvals,
and resolutions are the bounded replay-complete lifecycle set.

There is no coordinator handshake yet for discovering the next sequence of a
previously used, user-supplied origin. Such an origin must be known fresh;
otherwise provision a new origin. Until the remaining adapters, handshake, and
reducers exist, only new registrations, intent publications, and the bounded
conflict coordination/approval/resolution vertical use publish-through and
inbound reduction. No existing local history is silently replayed to the
service.

### Conflicts detected before Cloud's copy arrives

When two Cloud-shared intents conflict, both this machine and Cloud detect it,
and Cloud's copy reaches this ledger with the next sync. Until it arrives,
every local write to that conflict (a linked message, an approval or a
resolution) is refused with `CLOUD_SYNC_PENDING`. Written locally, a message
would never reach the other machine, and a local status would no longer match
Cloud's copy, which sync could then not reconcile. Run `foremerge cloud sync`
and retry; the write then goes to Cloud. A conflict where only one intent is
Cloud-shared stays local and keeps the local rules. A local conflict that was
already coordinated or resolved before this rule existed, and that Cloud later
reports for the same two intents, is refused by sync with
`CLOUD_CONFLICT_SEMANTIC_MISMATCH` and needs to be reconciled by hand.

Discarding work whose conflicts are held this way, or accepting it over them,
is refused the same way until sync. Only a conflict Cloud can send is held:
both intents must be shared through the same Cloud project, and a claim
overlap never is, since claims stay local. An intent shared through Cloud
cannot be adopted by another agent (`CLOUD_SHARED_INTENT`), because Cloud has
no operation for handing an intent over yet; discard it and publish the work
again under the new agent.

A ledger written by a pre-1.0 Cloud-enabled build migrates to schema 20 with
`foremerge ledger migrate`, unless it holds a Cloud-linked conflict on a dotted
member key, whose identity schema 20 changes. That migration is refused with
`MIGRATION_BLOCKED` and changes nothing: back up the ledger, run
`foremerge ledger reset`, and link the repository again.


## Continuous delivery in the Cloud release

Cloud-linked MCP stdio sessions run verified background sync for their lifetime.
A tool result includes an additional Cloud attention block when HIGH conflicts,
a partial projection, or a synchronization error needs attention. The operator
can instead run `foremerge cloud watch` in a terminal, or use `--once` for one
bounded delivery cycle. Network failures use bounded backoff; stopping the MCP
session or watcher leaves the durable outbox intact. A later conflict must reach
the first publisher without requiring a manual sync.

The connector ships in the ordinary open-source binary from 1.0 on, so there is
no separate Cloud build to install. Every `foremerge cloud` command needs a
Foremerge Cloud account: until `foremerge cloud login` links this repository to
a Cloud project, nothing is sent anywhere and coordination stays on this
machine.
