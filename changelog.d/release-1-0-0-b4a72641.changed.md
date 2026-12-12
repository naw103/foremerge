- A path that is not inside a Git worktree, such as a ChangeSet's
  `worktree`, is refused with `INVALID_INPUT` naming the path. Before, the CLI
  reported it as `ERROR` and MCP without a code.
- A `--json` CLI error for a confirmed Foremerge defect has the code
  `INTERNAL_ERROR`, as MCP and the JSON API already report it, instead of
  `ERROR`. So does a server that could not open its store because of one.
- `query_work` (MCP, `foremerge work query --open`, `GET /v1/work?open=true`)
  takes `open`, which keeps only intents that are neither COMMITTED nor
  DISCARDED and applies before the limit. Without it, an agent with fifty
  newer finished intents got only those back and could not find the one it
  was still working on.
- `get_intent` (and `foremerge intent show`, `GET /v1/intents/{id}`) carries
  `assessments`, the latest assessment the intent recorded of each related
  intent, and `assessed_by`, the latest each other intent recorded of it,
  each omitted when empty. An agent resuming after a context summary could
  not see over MCP that it had recorded `waiting`.
- Each of the twelve scope kinds now has a published definition, fixed from
  1.0: a table in `docs/protocol.md` under "Scope kinds", the MCP `kind`
  description, the OpenAPI spec and the skill. A path is always `file`, test
  and configuration files included, because only `file` scopes are compared
  with what a ChangeSet changed; `test` and `config` name a test or a setting.
  `api` is an entry point that is called and `contract` is what is sent or
  emitted across a boundary; `schema` is stored data. No kind was added,
  removed or renamed, and no stored scope or matching rule changed. A kind may
  be added in a minor release, so a client reading scopes should accept one
  it does not know.
- A `symbol:` key that writes a class member with a dot, such as
  `CheckoutController.checkout`, now keeps its class: it is read as
  `CheckoutController::checkout`, so the two spellings are one scope, a
  replace against an extend on them is an asserted HIGH finding, and claims
  on the two overlap. Before, the dot read as a namespace separator, so the
  key matched as plain `checkout`: it met every other `checkout`, such as
  `Cart.checkout`, and only fuzzily met `CheckoutController::checkout`. The
  dot still reads as a namespace separator everywhere else: in
  `App.Services.Report`, `com.example.Report`, an all-lowercase module path,
  a file name such as `Checkout.ts`, and a member that starts with a capital
  letter, as in `CheckoutController.Checkout`. The key is stored as written.
  The warning that 0.6.0 added for these keys is gone with the defect;
  `claim_work`'s `scope_warnings` now carries only the warning for a key that
  ends with an operation.
- **Ledger migration.** The ledger schema moves from 9 to 10, because stored
  scope identities must be recomputed under the new rule. Run
  `foremerge ledger migrate --yes` once every client is upgraded; it backs up
  the ledger first. The migration recomputes the matching forms of every claim, the
  intent-scope projection and every conflict identity, folds two conflicts on
  the two spellings of one method into one (keeping it open if either was, and
  keeping the strongest severity among the open ones, so an open HIGH still
  blocks acceptance), keeps the destructive operation when an intent declared
  one method under both spellings, and releases the shorter-lived of two live
  claims an intent holds on them. Declared scopes are kept exactly as written.
  Like every schema change, it is one way: an older Foremerge cannot open the
  migrated ledger.
- An MCP tool call with a missing required field, a value outside an enum or a
  value of the wrong type is still refused, and the refusal now says what to
  send: an `INVALID_INPUT` error that names the tool, each field by its path
  (`scopes[1].operation`), what the field takes (its allowed values, or its
  shape with a short example) and a hint to load the tool schema again. It was
  serde's bare message, such as ``missing field `action` ``, which left agents
  that had lost the schema to a context summary guessing again.
- The skill now tells agents to load Foremerge's tool schemas before the first
  call and again after a context summary, instead of rebuilding arguments from
  memory.
- `docs/limitations.md` now says what acceptance does not check about scope
  conformance: the scope check reports drift and unmet scopes without gating
  anything, and symbols, routes and other non-file scopes are not compared.
- Accepted work is compared against new work again. It was left out of every
  comparison, so an intent published while accepted work waited to land got
  no `related_work` entry and no finding for it, not even a HIGH one, although
  its code was not on the trunk yet. A HIGH finding against accepted work now
  gates the later intent's acceptance like any other. A what-if
  `check_conflicts` compares against it too.
- Whether work has stopped is now measured per intent, not per agent, and
  counts more than an agent's own writes. Claims and lease renewals,
  assessments, ChangeSets, and validation runs on an intent keep it live; a
  validation run counts whoever ran it and whether it passed. An agent busy on
  another intent, or one that only sends messages or reads, no longer keeps an
  untouched intent live, and a long check loop no longer reads as stopped. The
  two-hour threshold is unchanged. An intent's `updated_at` now moves with this
  activity, and `owner_stopped_since` is the time the intent was last active
  rather than its agent's last call. Findings skipped against a stopped intent
  are recorded by the next activity on that intent, or an adoption; an agent's
  call about other work no longer records them. `work adopt` applies the same
  test, refuses work active within two hours or waiting on a human, and still
  requires the owning agent itself to be silent. `stranded` in `status` follows
  it.
- `publish_intent` refuses a `depends_on` that names an intent that does not
  exist, with `INVALID_INPUT` naming every unknown id. It used to store any
  string without a word, so an intent could depend on a typo or a package
  name. A `depends_on` naming a DISCARDED intent is kept, with a warning that
  the work will not land. Repeated ids are stored once. Acceptance still does
  not enforce `depends_on`; list an id in the ChangeSet's `dependencies` for
  that.

  Migration: a client that sent a placeholder or package name in `depends_on`
  drops it, or names the intent id it meant.
- Publishing the same intent again is idempotent. When an agent publishes on a
  task with the same summary, scopes and `depends_on` as an intent of its own
  that is still active, the response returns that intent, with a warning, and
  stores nothing new; its findings and `related_work` are returned again for a
  caller whose first response was lost. Whether each operation was declared or
  inferred is compared too, so republishing with `=replace` written out is new
  work, compared afresh, and can assert HIGH. Rationale and metadata are not
  compared. A `depends_on` naming that intent itself is refused with
  `INVALID_INPUT`, because an intent cannot depend on itself. Matching is by
  content while the earlier intent is active, not by a retry key.
- One agent's overlapping intents on one task are no longer compared as a
  pair. Publishing a revised plan used to flag it against the agent's own
  earlier one, as `duplicate_work` MEDIUM and `divergent_rewrite` HIGH in the
  case that was reproduced, and the HIGH finding refused that agent's own
  acceptance. Now nothing is recorded between them, on publish, on a what-if
  `check_conflicts` or when the agent returns from silence, and the publish
  warns that the agent already published that intent on this task and should
  discard one of the two. Different agents on one task, and one agent on two
  tasks, are compared exactly as before. Conflicts an earlier version
  recorded between one agent's own intents stay until one of the intents is
  discarded.
- The token-similarity tier no longer matches different files by where they
  sit. Compared whole, files side by side in one deep directory share most of
  their tokens, so `resources/js/views/Knowledge.vue` surfaced against
  `resources/js/views/Conversation.vue`. Two paths are now compared on their
  file names, and the same file name in two directories does not match at all.
  A path inside a declared directory, a section of a declared file, and the
  same path written two ways, including a Windows path written with `\` and
  with `/`, are still compared whole. Keys of the `file` kind are paths,
  and so is a key of any other kind written with `/`, except a symbol or an
  API route. On one repository whose agents declare deep
  paths, replaying the rule over the stored findings removes 5,269 of 7,387
  token matches, about 46% of all its findings. Conflicts already stored stay
  as they are, and an older binary on the same ledger still records the
  matches this rule drops.
- Two keys of the `env` kind, or two of the `migration` kind, no longer match
  through the token tier: `BILLING_STRIPE_SECRET_KEY_LIVE` and
  `BILLING_STRIPE_SECRET_KEY_TEST` are two variables, however alike they read.
  They still meet through an exact match, and a key of another kind can still
  meet them by its tokens, so a migration named after a column still meets
  that column.
- `foremerge mcp` started without a usable coordination store now recovers
  without a restart. Since 0.4.1 such a server has stayed up and answered every
  tool call with `Foremerge unavailable:` and the reason, but it captured that
  reason once at startup, so a cause that cleared never cleared for the
  session. Another process holding the ledger's write lock past the ten second
  busy timeout at startup left the whole session degraded while
  `foremerge doctor` called the ledger healthy, and `foremerge init` or
  `foremerge ledger migrate --yes` took effect only once the client relaunched
  the server. While unavailable, the server now tries the store again before a
  tool call, `initialize` or `server/discover`, in either MCP revision, at most
  once a second, and the first success serves that request and every later one
  as a server that started ready would. A failed attempt is answered with its
  own code and message, not the startup ones. A retry runs the same steps as
  startup, so it never migrates a ledger and never creates the default
  repository store: that ledger is opened only if it exists, so one moved or
  deleted while the server looks at it is refused with `NOT_INITIALIZED`
  rather than recreated empty. The skill now tells agents to call a Foremerge
  tool again once the user says the ledger is fixed. An attempt queued behind
  another process's lock keeps running in the background, but a call waits for
  it at most two seconds and then answers `ERROR`, saying the attempt is still
  waiting; later calls answer at once, and only one attempt runs at a time. The
  `initialize` instructions and the remedies now say the server recovers on
  the next tool call, except where the fix changes how the client launches it:
  another binary, `--cwd` or `PATH`. A server that has opened its ledger still
  stops with `LEDGER_REPLACED` or `UNSUPPORTED_SCHEMA` when the ledger changes
  under it, and never opens another one.
- Adoption now refuses an intent that has a published ChangeSet, with
  `PUBLISHED_CHANGESET` (HTTP `422`) naming the ChangeSet. Such an intent
  passes the three gates once its lease lapses and its agent goes quiet, which
  is also what finished work waiting on review looks like, because publishing
  ends the owner's ability to renew a claim. Pass `--allow-published-changeset`
  on the CLI, or `allow_published_changeset` over MCP and HTTP, to adopt it
  anyway. The flag waives this refusal alone, and the `intent.adopted` event
  then records the ChangeSet as `published_changeset_id`. A script that adopts
  PROVISIONAL work with `foremerge work adopt` needs the flag now.
- When an intent has been adopted, its previous owner's writes on it (claim,
  start, assess, publish a ChangeSet, discard, and resolving its conflicts over
  MCP) are still refused with `FORBIDDEN`, but the refusal now names the agent
  that adopted it, when, and the reason it gave. The claim refusal used to tell
  the previous owner to adopt the intent, which meant taking its own work back.
  An attempt to adopt it back names the adoption too.
- The `next` hint in `publish_intent` and the duplicate-registration warning
  now point at `adopt_work` as well as `foremerge work adopt`.
- Setup keeps the permissions of a configuration file it replaces, instead of
  giving the new file the default ones.
