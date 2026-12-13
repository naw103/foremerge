# Conflict detection

Foremerge's headline behavior is detecting incompatible intent before Git has a
textual merge conflict to show. The detector is local, deterministic, and
explainable. It does not call an LLM, compute embeddings, parse a full AST, or
claim to prove that two changes are compatible.

It also does not decide what an overlap means. That judgement belongs to the
calling agent, which records it with `record_assessment`. What this document
describes is the narrower thing Foremerge does on its own authority: comparing
declared operations on declared scopes.

## Inputs

The detector compares two intent candidates:

```text
IntentCandidate {
  id
  summary
  scopes[]   // ScopeClaim: scope + operation
}
```

A `ScopeClaim` is a structured scope such as `symbol:PaymentService`,
`api:POST /payments`, or `schema:payments.status`, together with the operation
the intent performs on it:

| Operation | Preserves what other work depends on? |
| --- | --- |
| `add`, `extend`, `modify` | yes |
| `replace`, `remove`, `rename`, `migrate` | no |

The operation is declared by the agent, not read out of the summary. This is
the load-bearing decision in the whole design. An earlier version inferred it
from keywords in the prose, which cannot work: "consolidate onto Stripe", "cut
over to Stripe" and "replace with Stripe" are one operation written three ways,
and no fixed vocabulary catches every phrasing. Worse, a destructive keyword
anywhere in a sentence was read as destroying the shared scope, so "delete the
flaky ThumbnailCache benchmark test" collided with anything extending
`ThumbnailCache`. Measured on `tests/paraphrase_probe.rs`, inference caught one
of ten real conflicts and raised a false HIGH on nine of nine compatible pairs.

Conflict checks happen in two places:

- when a persisted intent is published, against existing active intents; and
- on demand, using either a persisted intent ID or an unpublished summary and
  scopes.

Claim overlap is a separate deterministic warning.

## What Foremerge asserts, and what it only surfaces

A finding is **asserted** when both sides *declared* an operation on the *same
full scope*. That is a fact derived from two declarations, so Foremerge states
it and may reach HIGH. One containment match is asserted too: a destructive
operation on a class or directory whose full scope contains the other side's
scope (see [Containment](#containment)).

Everything else is **surfaced**: reported for the agent to judge and capped
below HIGH. Three cases qualify:

- the scopes matched loosely rather than exactly, including a symbol matched
  only by its name without its namespace;
- one scope contains the other but the container's operation preserves what
  is inside it; or
- either operation was inferred from prose rather than declared.

The reasoning is the same in both: the ambiguity that had to be resolved to
produce the finding is exactly the ambiguity that cannot be resolved reliably,
so it must not carry the severity that stops an agent.

Every finding carries `asserted` in its evidence, along with
`source_operation_inferred` and `target_operation_inferred`.

### What severity promises

`severity` says what a finding does, not how sure Foremerge is of it. The
detector produces two values:

| Value | What it means |
| --- | --- |
| `HIGH` | The finding is [asserted](#what-foremerge-asserts-and-what-it-only-surfaces), and at least one of the two operations does not preserve what the other relies on. An `OPEN` or `COORDINATING` one blocks acceptance. |
| `MEDIUM` | Worth reading. It does not block acceptance. |

This is about conflicts only. Acceptance can still refuse work with no conflict
at all, for example because its check failed or a dependency has not landed.

For all of 1.x:

- `HIGH` is the only severity that blocks acceptance. If another value is ever
  added it will not block, so treat any value but `HIGH` as advisory. The
  `blocking` field of a conflict report says the same thing directly.
- The first detection of a conflict is history and is kept as it was stored.
  Later detections are appended beside it and never rewrite it.
- `score` ranks findings within the ruleset and does not gate. If a confidence
  field is added it will be descriptive in the same way, and will not gate by
  itself.
- Which pairs reach `HIGH` can change when a rule is corrected. The changelog
  says so when it does.

One consequence today, which is not a promise: acceptance reads the stored
severity. If a newer build detects an old `MEDIUM` conflict as `HIGH`, the
[updates](protocol.md#updates) say so, but that conflict does not start to
block.

`MEDIUM` covers two different things: an asserted overlap whose operations can
coexist, and an unasserted one that could be serious, because anything
unasserted is capped there. `evidence.asserted` tells them apart. It is more
than both operations being declared, since the scopes must also match closely
enough: replacing `api:POST /payments` against extending
`contract:POST /payments` declares both operations and is still unasserted.

## Prose inference

Prose inference survives for one caller: a person at a terminal who writes
`--scope KIND:KEY` on `foremerge intent publish` or `foremerge conflicts check`
without the `=OPERATION` suffix. The operation is then guessed from the summary
or intent text. Agents always declare.

Inference is deliberately conservative. A destructive reading is withdrawn, and
degraded to `modify`, when the verb governs only a peripheral artefact (a test,
a flag, a counter, dead code) or when the scope is merely a modifier inside the
phrase the verb governs. `Delete the flaky ThumbnailCache benchmark test`
destroys a test; `Move the ThumbnailCache eviction loop into a background task`
moves a loop. Neither threatens the cache.

Anything inferred is marked `inferred: true` and can never assert.

## Scope matching

Foremerge scores every declared scope pair:

1. The same full scope, such as `symbol:PaymentService` on both sides:
   overlap score `1.0`. Asserted whenever both operations were declared.
2. The same symbol name under a different namespace or path, where only the
   canonical alias matches: overlap score `0.9`.
3. Same key across different kinds: overlap score `0.9`.
4. One scope contains the other, a class its member or a directory a path
   inside it: overlap score `0.9` when the full scopes nest, `0.8` when only
   the canonical aliases do. Asserted only in the case described under
   [Containment](#containment).
5. Scope-key token Jaccard similarity of at least `0.66`: overlap score between
   `0.782` and `0.85`. Opaque identifiers and paths are narrower; see
   [What the token tier leaves out](#what-the-token-tier-leaves-out).

Each pair of declared scopes takes the first tier it meets. Containment comes
before the token tier because a class and its own method often pass both
(`PaymentService` against `PaymentService::charge`); matched by containment,
the finding names the method and can assert when the class is destroyed.

Every symbol scope has two forms, and both compare case-insensitively with the
kind included:

- The **full scope** keeps the whole key and treats `\` and `/` as `.`, so
  `App\Services\Report::render`, `app/services/Report::render` and
  `app.services.Report::render` are one full scope.
- The **canonical alias** keeps only `container::member`, or `member` when
  there is no container, and drops every namespace and path prefix. So
  `App\Services\Report::render`, `Report::render` and
  `App\Admin\Report::render` all share the alias `report::render`.

The alias is how differently qualified names find each other. A match found
only through it is tier 2: surfaced as a candidate and capped below HIGH,
whether the two sides name the same method with and without its namespace or
two same-named classes in different namespaces. Foremerge cannot tell those
apart from the names alone, so it asserts neither. Declare the fully qualified
name on both sides to reach HIGH. Other scope kinds keep their whole key,
lowercased, in both forms.

A dot usually counts as a namespace separator, so `App.Services.Report`,
`app/services/Report` and `App\Services\Report` all have the alias
`symbol:report`. A member written with a dot is the exception: when the last
part of the key is a name starting with a lowercase letter or `_` right after
a name starting with an uppercase letter, the dot is read as `::`. So
`symbol:CheckoutController.checkout` has the alias
`symbol:checkoutcontroller::checkout` and the same full name as
`symbol:CheckoutController::checkout`: the two spellings are one scope, a
collision between them can be asserted, and neither meets `Cart.checkout`.
The key itself is stored as written. Python, JavaScript, TypeScript, Java and
C# write members with a dot, which is why this case is handled.

The two readings are told apart only by naming convention, so anything
outside that shape keeps the namespace reading: `com.example.Report`, the
all-lowercase `app.services.report`, a file name such as `Checkout.ts`, and a
member that starts with a capital letter, as C# and Go methods do.
`symbol:CheckoutController.Checkout` therefore still has the alias
`symbol:checkout`. Write `Class::Method` for those. Because the reading
follows the member's first letter, `Report.render` and a mis-cased
`Report.Render` are not one scope: they meet only through the
case-insensitive comparison below, which is never asserted.

Tier 3 compares keys case-insensitively. Tier 5 splits CamelCase before token
comparison.

### What the token tier leaves out

Tier 4 exists for one thing named two ways, such as `CreditLedgerService` and
`CreditLedger`. Two kinds of key need a narrower rule, because for them alike
tokens do not mean the same thing.

**Opaque identifiers.** Two keys of the `env` kind, or two of the `migration`
kind, never match through tier 4. `BILLING_STRIPE_SECRET_KEY_LIVE` and
`BILLING_STRIPE_SECRET_KEY_TEST` share four of six tokens and are two
variables; `2026_12_05_add_voice_flags_to_users` and
`2026_12_05_add_voice_flags_to_teams` are two migrations. They still meet
through tiers 1 to 3. Against a key of another kind, tier 4 still applies,
because there the shared words are the name of the thing one key refers to:
`migration:users-email-unique` still meets `schema:users.email`.

**Paths.** Keys of the `file` kind are paths, and so is a key of any other
kind written with `/`, a `test` key written as a path included, except a
symbol, whose separators the alias already folds together, and an API route,
whose last segment is more often a parameter or a verb than a name. Compared
whole, two files side by side in a deep directory share most of their tokens:
`resources/js/views/Knowledge.vue` and `resources/js/views/Conversation.vue`
share four of six, and passed the threshold on location alone. So two paths
are compared on their last segments:

- Different names are compared on their own tokens. `package.json` and
  `package-lock.json`, or `useMessageSending.js` and
  `usePaneMessageSending.js`, still match; `Knowledge.vue` and
  `Conversation.vue` do not.
- Names told apart by a number, a single letter or a word outside ASCII are
  different files and do not match: `chapter-1.md` and `chapter-2.md`, `a.py`
  and `b.py`, or `日本語.md` and `中文.md`.
- The same name in two directories is two files and does not match:
  `src/billing/index.ts` and `src/orders/index.ts`, or two copies of one
  `SKILL.md`.
- Paths where one is the other followed by `/`, `:`, `.` or `#` are compared
  whole, as before: `resources/js/voice/` and `resources/js/voice/effects.js`,
  or `project.pbxproj` and `project.pbxproj:MARKETING_VERSION`. So is one path
  written two ways, such as `tests/voice/` and `./tests/voice`, or a Windows
  path written with `\` and with `/`: separators are folded together for this
  comparison, so `src\billing\Invoice.rs` and `src/billing/Invoice.rs` still
  meet. The stored scopes keep their spelling, and a match found this way is
  never asserted. Containment, by contrast, compares paths as written.

A path against a key that is not one, such as `file:app/Billing/Invoice.php`
against `symbol:App\Billing\Invoice`, keeps the whole-key comparison. That is
how a file still meets the class it defines.

Measured on one repository whose agents declare deep framework paths (3.7
segments on average, against 1.9 to 2.4 in the others measured), token matches
were 64% of all findings, and agents called 0.6% of the pairs they assessed on
a token match alone anything but compatible. Replaying the stored findings
under these rules keeps 2,118 of its 7,387 token matches. Of the 46 pairs where
an agent recorded anything other than compatible and proceeding and every
finding was a token match, 14 lose their findings: 8 the agent called
compatible and rescoped anyway, 5 `depends_on`, and one `duplicate`. None was
called a conflict. On another repository with shallower paths, 36 of 341 token
matches go.

The strongest interaction is reported once per pair of full scopes, so an
intent declaring several related scopes does not produce a wall of findings.
Several pairs can still reach one stored conflict, which is keyed on the
intent pair, the kind and the scope the finding names. `publish_intent` lists
such a conflict once in `conflicts`, and each `related_work` entry states one
overlap per scope it names, the strongest: asserted first, then HIGH, then the
closer match. Declaring one skill file against an intent that declares five
copies of it gives one conflict and one overlap, not five of each.

### Containment

A shallow, fixed hierarchy, and nothing more:

- A class contains its members. `symbol:X` contains `symbol:X::m` when `X` is
  a strict prefix of the other key on a `::` boundary, so `Invoice` contains
  `Invoice::total` and `Outer` contains `Outer::Inner::run`, but `Invoice` does
  not contain `InvoiceLine::total`. A namespace separator (`\`, `/` or `.`) is
  not a boundary, so `App\Billing` does not contain `App\Billing\Invoice`.
  A dotted member that reads as `::` (see above) is a member, so
  `CheckoutController` contains `CheckoutController.checkout`, while
  `CheckoutController.Checkout` keeps the namespace reading and is not
  contained; write `CheckoutController::Checkout` for it.
- A directory contains its files. `file:src/billing` and `file:src/billing/`
  contain `file:src/billing/ledger.rs` and `file:src/billing/tax/`, compared
  case-insensitively on a `/` boundary, so `file:src/a` does not contain
  `file:src/ab.rs`.

Both scopes must be the same kind. A file does not contain the symbols written
in it, because telling which file holds a symbol needs a language adapter.
Nothing follows dependencies, imports or calls, and no other kind has a
hierarchy.

The full scopes nest when the class or path is written the same way on both
sides, after separators fold together. When only the canonical aliases nest,
for example `App\Services\ConversationContextService` against
`ConversationContextService::buildContext`, the match is surfaced like a
tier 2 match and never asserted.

Severity comes from the two declared operations, exactly as for a direct
overlap, and is never higher than the same two operations on one identical
scope would get. The finding is asserted, and so may reach HIGH, only when the
full scopes nest, both operations were declared, and the container's
operation is destructive. Removing, replacing, renaming or migrating a class or
a directory does the same to everything inside it, so a member receives that
operation as surely as if it had been declared on the member. An additive
operation on the container (`modify` the class) may never touch the particular
member at all, so that pairing is surfaced and capped at MEDIUM. Deleting a
class while another agent modifies one of its methods is therefore an asserted
HIGH `destructive_vs_additive`; modifying the class while another agent
removes one method is a MEDIUM candidate.

The finding's `scope` names the inner scope, the member or the file, never the
container, so it is always the smallest scope both intents reach, and its
conflict identity is keyed on it. The evidence says it was a containment match
and names the container:

```json
"overlap": "a member of a declared class",
"containment": {
  "container": {"kind": "symbol", "key": "CheckoutController"},
  "contained": {"kind": "symbol", "key": "CheckoutController::checkout"}
}
```

In `related_work`, the overlap's `scope` is likewise the inner scope and
`contained_in` names the container, which either side may have declared.

Claims do not use containment. A claim overlap (FM-C005) still needs the same
canonical scope.

The detector does not inspect changed files, dependency reachability, or call
graphs. Agents improve precision by declaring the narrowest useful scopes.

## Rules

### FM-C001: destructive versus additive

If one declared operation is destructive (`replace`, `remove`, `rename`, or
`migrate`) and the other is additive (`add`, `extend`, or `modify`) on an
overlapping scope, Foremerge emits:

```text
kind: destructive_vs_additive
severity: HIGH   (MEDIUM unless asserted)
```

One intent removes or relocates the extension point the other is building on.
This is the strongest and most actionable finding.

The suggestion is scope-kind-aware. When **either** side’s overlapping scope
kind is `schema`, `migration`, or `config`, regardless of which intent was
published first or ran the check, Foremerge suggests agreeing the migration
order explicitly: sequencing both changes as one migration plan or rebasing
one intent onto the other’s outcome. A provider abstraction is the wrong
advice for a schema change. When neither side has such a kind (for example
`symbol`, `contract`, `component`, and `api`) it keeps the
provider-abstraction suggestion described below, named after the destructive
side’s subject or overlapping scope key. Both are heuristic advice, not
automatic design decisions.

### FM-C002: divergent rewrite

If both declared operations are destructive on an overlapping scope, Foremerge
emits:

```text
kind: divergent_rewrite
severity: HIGH   (MEDIUM unless asserted)
```

The suggestion asks agents to choose and record one target design before
continuing. When either side’s overlapping scope kind is `schema`,
`migration`, or `config`, it instead suggests agreeing the migration order
explicitly, as in FM-C001.

### FM-C003: shared contract

If both declared operations are additive, Foremerge emits:

```text
kind: shared_contract
severity: MEDIUM
```

This is a coordination warning. The changes may be compatible after agents
agree on a contract or dependency order.

### FM-C004: duplicate work

Whether two intents are the same work is a judgement about goals, so this
finding is never asserted. Foremerge tokenizes both summaries, splits CamelCase,
removes a small stop-word set, and calculates Jaccard similarity. It emits a
medium `duplicate_work` finding when:

- summary similarity is at least `0.62`; or
- the declared operations match, scopes overlap, and summary similarity is
  above `0.42`.

One pair can receive both shared-scope and duplicate-work findings. The
suggestion asks the agents to coordinate ownership: compare intended outcomes
and either split the scope or pick one implementation owner.

### FM-C005: overlapping claim

When an active claim already exists for the same canonical semantic scope,
Foremerge emits:

```text
kind: overlapping_claim
severity: MEDIUM
score: 0.88
```

The new claim is still created. This is the concrete meaning of “soft claim”.

### What a plan relies on

A plan can declare `use` on something its code calls, imports or reads and does
not change. It meets another plan only when that plan changes the same scope:

| The other operation | Finding |
| --- | --- |
| `replace`, `remove`, `rename`, `migrate` | FM-C001, `HIGH` when [asserted](#what-foremerge-asserts-and-what-it-only-surfaces) |
| `modify` | FM-C003, `MEDIUM` |
| `add`, `extend`, `use` | None: what the plan relies on stays as it was |

`use` scopes are compared by name and containment, never by alike wording, and a
file that is only modified is not a changed dependency.

### FM-C006: changed dependency

One plan renames a function and another writes a new caller of it. Their scopes
do not overlap and Git merges both cleanly, yet the result is broken. When the
second plan did not declare `use`, Foremerge looks for the changed name in the
code. It compares `symbol` and `env` scopes whose operation is `modify`,
`replace`, `remove`, `rename` or `migrate` with the lines other open work adds:

- when a plan is published, with the ChangeSets other agents have published and
  nobody has merged; and
- when a ChangeSet is published, in both directions.

```text
kind: changed_dependency
severity: MEDIUM
```

The evidence carries the file, the line and its text. The response also says in
`warnings` which plan is involved and, when its code is published, which branch
to merge before finishing.

This is a text search, not a call graph, so it is never asserted. Documentation,
comments, JSON, and files that define the same name themselves are left out. Only
the branch's own commits count, not code merged into it from elsewhere. A name
counts where the file imports it by name, names its module or class, or the name
is distinctive on its own (several words and at least eight characters, and not
one every codebase has, such as `to_string` or `created_at`). A scope both plans
declare is left to the rules above.

`modify` counts as a change here. That catches a changed meaning, error or return
type, which the other operations do not, at the price of noise: the commonest
`modify` is a body edit that keeps the signature, and callers of such a function
are reported too. That is why the finding stays `MEDIUM`.

The search is bounded so that it never holds the ledger for long: it runs only
when the plan changes a `symbol` or `env` scope, reads at most 40 published
ChangeSets, indexes their code before taking the lock, and leaves out a file that
adds more than 2,000 lines (taken for generated) and anything past 5,000 lines per
ChangeSet. A plan's `use` scopes are not claimed, so two plans that only call the
same function raise no claim overlap.

## Headline example

Agent A publishes:

```text
Consolidate all payment handling onto Stripe
scope: symbol:PaymentService  operation: replace
```

Agent B preflights or publishes:

```text
Back PaymentService with an additional PayPal gateway
scope: symbol:PaymentService  operation: extend
```

Both declared an operation on the same full scope, so FM-C001 asserts a
high-severity conflict before either agent needs to modify a file.

Note that neither summary contains the word "replace" or "add". Under the old
prose inference this pair produced nothing at all. The verdict now follows from
the declarations, so how either agent phrased its plan is irrelevant.

The suggestion generator strips a `Service` suffix and proposes a stable
provider contract:

```text
PaymentProvider
StripePaymentProvider
PayPalPaymentProvider
```

The response explicitly calls this a heuristic suggestion, not an automatic
architecture decision.

## Finding format

Each finding contains:

```json
{
  "id": "cfl_...",
  "kind": "destructive_vs_additive",
  "severity": "HIGH",
  "score": 0.97,
  "source_intent_id": "int_...",
  "target_intent_id": "int_...",
  "scope": {"kind": "symbol", "key": "PaymentService"},
  "explanation": "...",
  "suggestion": "...",
  "evidence": {
    "rule": "FM-C001",
    "asserted": true,
    "source_operation": "extend",
    "target_operation": "replace",
    "overlap": "the same semantic scope",
    "source_scope": "symbol:paymentservice",
    "target_scope": "symbol:paymentservice",
    "detected_before_code": true
  },
  "status": "OPEN",
  "previously_settled": false,
  "detected_at": "..."
}
```

Scores are rounded to three decimal places. They rank evidence inside the
ruleset; they are not calibrated probabilities.

The top-level `scope` names the source intent’s best-overlapping scope, or for
a containment match the inner scope from either side, but the evidence records the canonical best-overlapping scope from **each** side as
`source_scope` and `target_scope` (or `null` when no scope overlap was
determinable, as in a purely summary-based duplicate-work finding). When the
two keys differ (for example a token-based overlap between
`symbol:CreditLedgerService` and `symbol:CreditLedger`), the explanation names
both, so each agent can match the conflict against a scope it actually
declared. A tier 2 match shows the same alias on both sides, and its `overlap`
reads `the same symbol name under a different namespace or path`.

## Persistence and gating

Findings discovered while an intent is published, and warnings created by
overlapping claims, are stored with a canonical unordered intent pair plus
kind and scope. A check for a persisted intent returns those canonical stored
findings. An ad-hoc `check_conflicts` preflight, or a check of a persisted
intent with replacement `scopes`, returns `eph_`-prefixed findings whose
evidence contains `ephemeral: true`, and the report itself carries
`ephemeral: true`; they are not valid durable links for coordination messages.
Conflict reports set `blocking` when they contain a high-severity result, and
carry `as_of_event`, the ledger event sequence the read reflects.

The canonical `cfl_*` row owns lifecycle state and the evidence from its first
detection. Every observation is also appended to immutable
`conflict_detections`. Redetection emits `conflict.redetected`, preserves the
canonical evidence and `RESOLVED`/`OVERRIDDEN`/`DISMISSED` state, and returns
`previously_settled: true` when a decision already exists. Foremerge
intentionally does not auto-reopen: a lease renewal after two agents agreed to
share a scope must not resurrect their settled warning. Operators can inspect
the observation history with `foremerge conflicts detections <cfl_id>` or the
matching authenticated HTTP read.

Claims never fail because of a finding. Acceptance evaluates high-severity
conflicts separately. Foremerge permits an explicit `allow_high_conflicts`
override only with a non-empty reason. Foremerge records that reason as a
decision, appends `conflict.overridden`, and changes affected high findings to
`OVERRIDDEN`. Explicitly discarded work changes linked open findings to
`DISMISSED`, so abandoned speculation cannot block the surviving intent.

### Work nobody is doing any more

A session that ends without closing its intent leaves it open for good. Such
an intent is treated as stopped when all of these hold:

- it is in `INTENT`, `CLAIMED`, `IN_PROGRESS` or `PROVISIONAL`;
- it is not finished work waiting on a human (below);
- it holds no live claim;
- nothing has happened on the intent itself for two hours.

Liveness is measured per intent, not per agent. What counts as activity on an
intent is work on it: a lifecycle change, a claim or a lease renewal, an
assessment recorded for it, a ChangeSet, and a validation run on its ChangeSet,
passing or failing, whoever ran it. The intent's `updated_at` is the time of the
latest. Calls about anything else do not count, so an agent busy on another
intent, or one that only sends messages or reads, does not keep an untouched
intent live. Reads never count. A renewal keeps the intent live for two hours
after the renewal itself, even once the lease it set has run out. Before a long
run or wait, renew your claims with a longer lease, up to 24 hours.

`work adopt` applies this test and also requires the owning agent itself to
have made no call for two hours, so it never takes work from an agent that is
still around; ask that agent with `coordinate_with_agent` instead.

A finding below `HIGH` against stopped work is not recorded as a conflict.
The stopped intent is still listed in `related_work`, marked with
`owner_stopped_since` (the time it was last active), and a what-if check names
it under `stopped_work`. `HIGH` findings are recorded as before, because they
gate acceptance and work that was only quiet must not lose that protection.

The findings skipped while an intent was stopped, between it and the live work
around it, are recorded by the first activity on it, or by another agent
adopting it. A pair stays unrecorded while the other side is also stopped.

If neither happens, those findings are never recorded, and nothing records that
they were skipped. The stopped intent stays listed in `related_work`, but
nothing requires anyone to act on it. The rule relies on severity: everything
below `HIGH` counts as safe to skip, so a finding rated too low is skipped with
the rest.

### Finished work waiting on a human

Finished work often waits on a person: a review, or a commit a human will make.
Left open, it used to read as stopped once its lease ran out, so findings
against it were dropped and another agent could adopt it. Two kinds of intent
now count as waiting on a human, and neither is ever stopped work:

- An `ACCEPTED` intent, until its landing commit is recorded with
  `record_commit`. This needs no call. Accepted work is also compared against
  new work again: it used to be left out of every comparison, although its
  code is not on the trunk until it lands.
- An intent in `IN_PROGRESS`, `PROVISIONAL` or `VALIDATED` whose owner marked it
  with `mark_waiting` (CLI: `foremerge work wait`), with a reason. The intent
  keeps its status; the mark is an `intent.waiting` event.

Findings against waiting work are recorded like findings against live work, and
it asks for an assessment like live work. `related_work`, `get_intent` and
`status` show it with `waiting_on_human`: where the wait comes from (`marked`
or `accepted`), when it began, how long it has waited, the reason, and the
current ChangeSet. `status` lists it for as long as the wait lasts. Adoption
refuses it.

The wait ends when the intent is committed or discarded, or when its owner
resumes it: `mark_waiting` with `waiting: false` (CLI: `foremerge work
resume`), or a claim on it. Publishing a ChangeSet revision does not end it,
because a revision answering a review is still in review. Nothing ends it on a
timer: work whose human never acts stays listed as waiting, with its age.

## Wait cycles

An assessment's `action` says what its agent will do next, and `waiting` means
holding until the other work lands. An intent waits on another while the latest
assessment its owner recorded about that intent says `waiting`; a later
assessment with any other action ends the wait. Only open intents take part:
ACCEPTED, COMMITTED and DISCARDED work waits on nothing, and nothing has to
wait behind it.

When two open intents each wait on the other, neither will move. Foremerge
finds this from the assessments already stored, with no new declaration:

- The `record_assessment` answer that closes the loop carries `wait_cycle`,
  with `intent_ids`, the `waits` (each the waiting intent, the agent that
  recorded it, the intent it waits on, and the `asm_` id), and a `message`
  naming both intents.
- `status` lists every open cycle in `wait_cycles`, under the same 25-entry
  limit as its other lists, and the CLI screen shows a `Wait cycles` section
  when there is one.

A longer loop, such as three intents each waiting on the next, is found the
same way: a cycle is every intent that can reach every other along waiting
edges, so each one waits, directly or through the others, on all of them.

A cycle ends when either owner records a new assessment with another action,
or either intent is closed. Resolving the conflict between them does not end
it by itself, because the assessments still say `waiting`; the agents record
what they will do once they agree. It is advisory, like every finding here: it
changes no status and blocks nothing.

A `waiting` assessment has no expiry, and none is added here. A timeout would
bound a stalled wait without naming it, and would be safe only if expiry meant
no rather than go ahead. A wait cycle is how a stalled negotiation shows up
instead: named, with both sides, for as long as it lasts.

## Known limitations

- A declared operation is only as good as the declaration. An agent that
  declares `extend` and then rewrites the thing is not detectable here, and no
  rule in this document claims otherwise.
- Scope hierarchy goes no further than a class containing its members and a
  directory its files. A file does not contain its symbols, and
  `domain:payments` does not automatically imply every payment symbol.
- What code depends on is known only from `use` scopes and from names seen in added
  lines ([FM-C006](#fm-c006-changed-dependency)). A call through an alias, a string
  or another function is not found. Schema compatibility is not evaluated.
- File overlap and AST ownership are not conflict signals in this release.
- Prose inference, used only by CLI callers who omit the `=OPERATION` suffix
  on `--scope`, remains English-only and misses phrasings outside its lexicon.
  That is why it never asserts.
- Broad or inaccurate agent-declared scopes cause false positives or negatives.
- A missing finding never proves semantic compatibility.

These limitations are why Foremerge returns evidence and suggestions rather
than silently blocking work at claim time.

## Extension path

Additional analyzers should preserve the same finding contract, remain
optional, and respect the same boundary: assert only what follows from
declarations, and surface everything else for the agent to judge. Candidates
include deeper scope hierarchies, dependency reachability, tree-sitter symbol
extraction, and API/schema compatibility rules. Deterministic rules should
remain available as the offline baseline and test oracle.

An adapter that supplies scopes is not an analyzer and gets no say in a
finding; see [Adapters](protocol.md#adapters).

Foremerge deliberately ships no model of its own. The clients driving it are
already models, and asking the calling agent to judge an overlap costs no
inference, no API key, and no network round trip, while producing better
provenance than a similarity score: `record_assessment` stores what the agent
concluded and why.
