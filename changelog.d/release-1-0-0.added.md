- `publish_intent` and `claim_work` (CLI, MCP and HTTP) warn when a scope key
  ends with an operation, such as `file:src/app.rs:modify`. Such a key never
  meets `file:src/app.rs`, and the ChangeSet scope check then reports the path
  as drift and the key as unmet. The warning names the key and the operation
  to declare instead. It reads an operation name, or `create` or `delete`,
  after `=` on any kind or after a single `:` on any kind but `symbol` and
  `api`, so `symbol:Cart::remove` and `api:POST /v1/jobs/{id}:cancel` stay
  silent. Nothing is refused or rewritten.
- The Foremerge Cloud connector is now part of the open-source binary, so a
  Cloud user installs the same `foremerge` as everyone else. `foremerge cloud
  login` links a repository to a Foremerge Cloud project through a browser
  device code and keeps the credential in the operating system keyring; `cloud
  status`, `sync`, `flush`, `watch`, `logout`, `unlink` and `abandon-origin`
  manage the link. Once linked, new agent registrations, intent publications
  and conflict coordination, approval and resolution go to Cloud through a
  durable local outbox, and other machines' agents and intents come back as a
  verified local projection. An MCP server in a linked repository keeps syncing
  while it runs. Every `cloud` command needs a Foremerge Cloud account; an
  unlinked repository sends nothing anywhere and coordinates on this machine
  as before. The wire types and the conflict detector move into two workspace
  crates, `foremerge-protocol` and `foremerge-core`, which the Cloud service
  compiles against too, so local and Cloud detection apply the same rules.
- Two MCP tools, `approve_conflict_resolution` and `list_conflict_approvals`,
  and `resolve_conflict` gains optional `approval_ids` and
  `coordination_message_ids`. One party records an immutable approval of an
  exact resolution and rationale, and the other cites it when resolving. A
  conflict shared through Cloud whose two intents have different owners can
  only be resolved that way. A local conflict keeps the 1.0 rules: a party may
  resolve it over MCP and a human operator from the CLI, with no approval, and
  any registered agent may message about it. Cited evidence on a local
  conflict is checked and recorded but never changes who may resolve. A
  conflict between two Cloud-shared intents that was detected here before
  Cloud's copy arrived refuses local messages, approvals and resolutions with
  `CLOUD_SYNC_PENDING` until `foremerge cloud sync` brings that copy, and so
  do discarding or overriding work over it. An intent shared through Cloud
  cannot be adopted by another agent yet (`CLOUD_SHARED_INTENT`).
- Ledger schema 20. It adds the Cloud tables and the conflict approval tables,
  and sits above both the public schema 10 and the schemas 10 to 19 that the
  pre-1.0 Cloud-enabled builds stamped, so no earlier build of either line
  opens a ledger 1.0 has migrated. `foremerge ledger migrate` brings a ledger
  from either line to 20; a ledger from the Cloud line runs the public
  migrations after schema 9 that it never had. A Cloud-line ledger holding a
  Cloud-linked conflict on a dotted member key is refused with
  `MIGRATION_BLOCKED` and left unchanged. `ledger reset --from` now restores a
  backup that holds Cloud links: the guard triggers are lifted for the bulk
  copy and reinstalled in the same transaction.
- `publish_changeset` (CLI, MCP and `POST /v1/changesets`) now compares what
  the ChangeSet changed with the `file:` scopes its intent declared, and
  records the result as `provenance.scope_check`, which the publish response,
  later reads and the `changeset.published` event all carry. `scope_drift`
  names changed files that no declared `file:` scope covers, where a scope
  covers its own path and everything under it as a directory. `scope_unmet`
  names declared `file:` scopes that nothing changed, the sign of work that
  stopped halfway. `empty_changeset` says the ChangeSet changed no files at
  all. The changed files come from Git, not from the request's `files`: the
  candidate commit's diff against the base `diff_hash` measures, plus
  uncommitted changes, so a ChangeSet published from a clean worktree is
  measured by what it committed, and each path is compared exactly as Git
  reports it, so ` a.txt` is not `a.txt`. All three are findings only. They
  never refuse a publish and never gate acceptance. Symbol and other non-file
  scopes are not compared, since they cannot be mapped to files without a
  language adapter; `not_checked` lists each one, and an intent that declares
  no `file:` scope gets drift reported as not computed rather than every file
  flagged. No schema change.
- Conflict detection now matches by containment. A class contains its members:
  `symbol:X` contains `symbol:X::m` when `X` is a strict prefix on a `::`
  boundary. A directory contains its files: `file:src/billing/` contains
  `file:src/billing/ledger.rs` on a `/` boundary, while `file:src/a` does not
  contain `file:src/ab.rs`. Before, an agent deleting `CheckoutController`
  and another changing `CheckoutController::checkout` met only when their
  names happened to share enough tokens, as a MEDIUM candidate, and a
  directory never met a file inside it. The finding's `scope` names the inner
  scope, the member or the file, and its evidence carries `containment` with
  the container; a `related_work` overlap names it as `contained_in`. Severity
  follows the two declared operations as for a direct overlap and never
  exceeds what they would get on one identical scope. It asserts, so it can
  reach HIGH and gate acceptance, only when both operations were declared, the
  full scopes nest, and the container's operation is destructive: deleting a
  class while another agent modifies one of its methods is an asserted HIGH.
  An additive operation on the container, and a class matched only by its
  name without its namespace, give a MEDIUM candidate. A file does not contain
  the symbols in it, and nothing follows dependencies or calls. Findings on
  one identical scope keep their kind, severity and conflict identity.
  Existing conflicts are not rewritten: a class-and-member pair recorded
  before this change through the token match keeps its old conflict, keyed on
  the publishing side's scope, and a new conflict for the pair is keyed on the
  member.
- Finished work waiting on a person, such as a review or a commit a human will
  make, now has a state of its own, `waiting_on_human`, and is never treated as
  stopped work. Left open, it used to read as stopped once its lease lapsed and
  nothing happened on it for two hours: findings below HIGH against it were
  dropped and another agent could adopt it. In one repository's history 43% of
  the findings dropped this way were against work with a published ChangeSet.
  Its owner marks it with `mark_waiting` (CLI: `foremerge work wait`; HTTP:
  `POST /v1/work/{id}/wait`), with a reason, in IN_PROGRESS, PROVISIONAL or
  VALIDATED. The intent keeps its status; the mark is an `intent.waiting`
  event, so the ledger schema is unchanged. An ACCEPTED intent counts as
  waiting with no call, until its landing commit is recorded. Findings against
  waiting work are recorded and it asks for an assessment like live work.
  `related_work`, `get_intent` and `status` show it with where the wait comes
  from, when it began, how long it has waited, the reason and the current
  ChangeSet, and `status` lists it for as long as it lasts. Adoption refuses
  it. The wait ends when the intent is committed or discarded, or when its
  owner resumes it (`mark_waiting` with `waiting: false`; CLI:
  `foremerge work resume`; HTTP: `POST /v1/work/{id}/resume`; or a claim on
  it). Nothing ends it on a timer. A person
  can end a wait whose owner will not return with
  `foremerge work resume INTENT_ID --human`; that records no activity, so
  untouched work then reads as stopped. Every running Foremerge process on a
  ledger, MCP servers and `serve` included, has to be upgraded and restarted
  before relying on this: an older binary does not know the mark and can still
  adopt marked work.
- Accepted work that a person rejects can now be closed. It never lands, so it
  used to wait on its commit for good and block every later candidate that
  conflicted with it. `discard_work` (CLI: `foremerge work discard`; HTTP:
  `POST /v1/work/{id}/discard`) now accepts an ACCEPTED intent with a reason,
  from its owner, or from a person with `foremerge work discard INTENT_ID
  --human --reason TEXT`. The intent becomes DISCARDED with the disposition
  `rejected_after_acceptance` in its `work.discarded` event, its ChangeSet
  keeps its ACCEPTED status and verification as history, and `record_commit`
  refuses that ChangeSet from then on. `--landed` is refused for ACCEPTED work,
  whose landing `record_commit` records.
- A validation run now counts as activity on its intent when it starts, not
  only when it finishes, so work under a running check is never stopped work
  and cannot be adopted mid-run. The validation timeout cap (an hour) stays
  below the two-hour stopped-work threshold.
- An intent now records the commit its plan was made against. Publishing
  stores the publishing agent's worktree `HEAD` as `metadata.base_commit`,
  unless the caller set that key itself, and records nothing when the agent
  has no worktree or no commit yet. `get_intent`, `foremerge intent show` and
  `GET /v1/intents/{id}` then return `base`: that commit, the owner's `HEAD`
  now, whether it `moved`, `commits_since_base`, and
  `commits_touching_scopes`, the commits since the base that change one of the
  intent's declared `file:` scopes. It is advisory and costs two
  `git rev-list --count` calls at most. It counts the agent's own commits too,
  and it is left out for ACCEPTED, COMMITTED and DISCARDED work.
- Wait cycles. When two open intents are each waiting on the other, because the
  latest assessment each owner recorded about the other has action `waiting`,
  neither will move, and nothing in the record said so. The
  `record_assessment` answer that closes such a loop now carries `wait_cycle`,
  naming both intents and the two assessments, and `status` (CLI, MCP and
  `GET /v1/status`) lists every open cycle in `wait_cycles`. Longer loops, such
  as three intents each waiting on the next, are found the same way. A cycle
  ends when either owner records another action or either intent is closed.
  It is advisory: it changes no status, and a `waiting` assessment still never
  expires. `Foremerge::record_assessment` now returns an `AssessmentOutcome`,
  which dereferences to the `Assessment` and serializes as the same fields.
- For library users, `foremerge::mcp::run_stdio_recovering` serves MCP without
  a store while retrying it through a function the caller supplies, and
  `StoreUnavailable` has `code()` and `message()`. `run_stdio_unavailable` is
  unchanged: it never retries.
- `adopt_work` over MCP and `POST /v1/work/{id}/adopt` over the JSON API take
  over an intent whose agent has stopped. Adoption was reachable only from the
  CLI, although the MCP setup guide told MCP agents to adopt stopped work
  rather than duplicate it. Both call the same service as
  `foremerge work adopt`, with the same gates (an adoptable state, no live
  claim, two quiet hours on the intent and its owner, and no waiting mark) and
  the same required reason. A state outside the adoptable ones is refused with
  `INVALID_TRANSITION`, the others with `FORBIDDEN` naming the gate.
- `claim_work` now also renews leases on PROVISIONAL and VALIDATED intents,
  without changing their status, so an agent that adopted published work, or
  is revising its own, can claim its scopes before editing. It used to refuse
  them with `INVALID_TRANSITION`, which left adopted published work with no way
  to follow the claim-before-editing step.
- `foremerge demo` shows a finding before anything is set up. It creates a
  sandbox under the system temporary directory, with a Git repository, two
  worktrees and a store of its own, and has two agents publish the README's
  colliding PaymentService plans. It prints the HIGH finding, the
  related_work the second agent receives, the assessment it records, and the
  acceptance gate refusing the unresolved finding. The sandbox has no test
  suite, so it uses the advisory verification policy and says so. The sandbox
  is removed at the end of a normal run and when the demo fails with an
  error; an interrupted run can leave it behind. `--keep` leaves it and prints
  commands to explore it, with the path quoted when the shell needs it.
  `--json` returns a short summary: the sandbox and database paths, the
  verification policy, the finding (id, kind, severity, scope, explanation and
  the agent it was raised against), the assessment's verdict and action, and
  the acceptance gate's answer. It never reads or writes the repository it is
  run from: the global `--cwd` and `--database` options and `FOREMERGE_DB` are
  ignored, it refuses to run while `GIT_DIR` or another variable points Git at
  a repository or when the temporary directory is inside one, and every Git
  command it runs, the service's included, ignores your global and system Git
  configuration and hooks.
- `doctor --client <client>` in a worktree with no configuration for that
  client, while the repository has other worktrees, now says that setup
  configures only the checkout it runs in, names the setup command to run in
  this worktree, and names any other worktree that is configured. Before, a
  worktree created after setup reported the same plain step as a repository
  that had never been set up, though the operator had just run setup in
  another worktree.
- `doctor --client claude` and `--client cursor` warn, in the client's new
  `mcp_config_warnings` and in the top-level `warnings`, when the project MCP
  file's `--cwd` names another checkout. A different repository is reported as
  one whose ledger the server would read and write instead of this one's;
  another worktree of this repository, which shares the ledger, is reported in
  milder terms. They also warn when that file is tracked by Git while its
  entry pins an absolute path, because committing it is how one checkout's
  paths reach every clone and worktree: a pinned `--cwd` binds every copy to
  one checkout's ledger, while a pinned binary alone only fails, or runs
  another build, on a machine where that path differs. The portable templates
  in this repository pin no path and are not reported. Doctor never runs the
  command the file names. These are warnings: setup still writes absolute
  paths and does not stop the file being committed.
- Each client in the `setup` report now names the binary its MCP entry
  launches as `mcp_command`. Setup warns when `foremerge` on `PATH` resolves to
  a different file than a configured client launches, and names both, so an
  upgrade that put a newer binary on `PATH` while an existing entry kept the
  older one is no longer silent. It does not assume either is the right one,
  since either may be a different build installed on purpose: it gives the
  step that keeps each, with paths quoted when a shell needs it. That installation is no longer reported a
  second time in the generic warning about other installations. The paths are
  compared; neither binary is run.
- `docs/agent-clients.md` has a worktree section: run setup in each worktree,
  do not commit the generated files, and what doctor reports.
- A failure of Foremerge itself now says how to report it. The error carries a
  `defect_report` with a hint, a prefilled GitHub issue link and `confirmed`,
  in MCP tool results, in `--json` CLI errors (the CLI also prints it to
  stderr), and in the instructions and tool results of a server that could not
  open its store. A confirmed defect (an `INTERNAL_ERROR`, a panic, or a SQL
  statement SQLite refused for a reason that is not the file or the machine)
  has `confirmed: true` and the code `INTERNAL_ERROR` on every one of those
  surfaces. Any other error with no typed code that does not come from the
  machine (a file or permission, a locked, read-only or damaged database) or
  from arguments that did not parse has `confirmed: false`, and its hint says
  it may be a defect rather than asserting one. Refusals and operator states,
  such as `INVALID_INPUT`, `NOT_FOUND` or `MIGRATION_REQUIRED`, get none,
  including when other context wraps them. The link names only the Foremerge
  version, the code, the tool or command, and the OS and architecture, never
  the error message or anything from the ledger. Opening it sends those fields
  to GitHub; submitting the issue publishes it. HTTP API errors, findings
  `doctor` returns as data, and a panic outside a coordinator task do not
  carry a report. Agents met these failures, worked around them or stopped,
  and the defect never reached the issue tracker.
- The skill tells agents to offer their user that link, and not to file the
  issue themselves.
- Agents now hear what other agents change around their work without
  polling. `read_updates` (MCP), `GET /v1/agents/{id}/updates` and
  `foremerge updates` read, from the event log after a cursor, what others
  did around an agent's open intents: a conflict their publish or claim
  created with it, a message, a conflict of its own they resolved or
  dismissed (either party can resolve alone over MCP), a settled conflict
  seen again, an open one that rises to HIGH, their assessment of it, related
  work accepted, landed or discarded, and adoption of its intent. Related
  covers a recorded conflict, a `depends_on` either way, and overlapping
  declared scopes, which below HIGH are not recorded against stopped work.
  "Accepted" and "landed" are separate entries, because accepted work has not
  reached the trunk. In a repository linked to Foremerge Cloud it also covers
  conflicts, messages, approvals and resolutions from other machines, as of
  the last sync. It leaves out the agent's own actions but not what a
  person did to one of its intents, and it writes nothing. A page never holds
  more than its limit, and its opaque `next_cursor` is refused in another
  ledger, in one that was reset or restored, and for another agent, instead
  of skipping what came before. Over MCP the entries an agent has not yet
  been shown in the session also arrive as a second text block on every
  successful call it makes with its `agent_id`; the result's own block and
  `structuredContent` are unchanged. No schema change.
- The Claude Code plugin ships a `PreToolUse` hook on `Edit`, `Write`,
  `MultiEdit` and `NotebookEdit`, which also runs for subagents, through the
  new `foremerge hook edit`. It reminds each session and each subagent once
  to register its own agent and publish its own intent, worded for whether
  the worktree already has declared work, since another agent's intent never
  covers yours: a session that skips declaring hides its own work and its
  subagents' from everyone else. It also shows what changed around the open
  work of each agent in the worktree since the last edit, naming the agent
  each line is for, at most once every 15 seconds. It keeps its place for
  each agent, so a session that moves between repositories misses and repeats
  nothing. It reads the
  hook input as JSON, so paths with quotes, backslashes or `\u` escapes are
  read exactly. It never blocks the edit: it makes no permission decision,
  exits 0 on every path, and stays silent without `foremerge` on `PATH`, in a
  repository without a ledger, or on any error. `FOREMERGE_EDIT_REMINDER=off`
  and `FOREMERGE_UPDATES=off` turn the two parts off. `foremerge setup`
  installs no hooks, so only the plugin carries it.
- `foremerge intent active [PATH]` says whether an agent registered with the
  worktree holding `PATH` (default `--cwd`) has an intent that is not
  ACCEPTED, COMMITTED or DISCARDED, and lists those intents and the
  worktree's agents. `PATH` may name a file that does not exist yet. It reads
  the ledger read-only, never creates or migrates one, and always exits 0 with
  JSON: when it cannot answer, `active` is null and `unavailable` gives the
  code and reason, such as `NOT_INITIALIZED`, `NOT_A_REPOSITORY` or
  `UNSUPPORTED_SCHEMA`.
- Work that goes ahead past a finding it never assessed is now on record.
  When `start_work` or `accept_changeset` proceeds while an OPEN or
  COORDINATING conflict on the intent names another intent it has recorded no
  assessment of, Foremerge appends an `intent.proceeded_past_findings` event
  naming each finding, says so in a new `warnings` field on the response, and
  lists the work in `status` under `proceeded_past_findings` until the other
  intent is assessed or the conflict is settled. Until now only HIGH
  conflicts gated acceptance, so an agent that saw a MEDIUM overlap, skipped
  the assessment and accepted its work left no trace of that. Nothing is
  refused: every gate decides exactly as before, and a refused call records
  nothing. One assessment of the other intent covers every finding between
  the two, so an entry means no assessment was recorded, not that each
  finding was weighed.
- If that record cannot be written, the transition still goes ahead and
  the response's `warnings` says what was not recorded.
- `record_commit` now gives a hint when lines the accepted ChangeSet added seem
  to be missing from the recorded commit. A merge whose conflict resolution quietly
  dropped one of them still contains the accepted commit, so the record used
  to succeed with nothing said. It still succeeds, and nothing about what it
  stores or which state it moves to changes, but the response now carries a
  `dropped_lines` warning naming each file and how many of its added lines are
  missing, and `provenance.integration.added_lines` keeps the detail. Lines
  are compared per file as a multiset from the ChangeSet's recorded base;
  whitespace-only differences and blank lines do not count. Lines can change
  for good reasons between acceptance and integration, so this is a warning
  and not a refusal, and because it only counts lines, no warning does not
  prove that all of the work survived.
- `foremerge hooks install` installs an opt-in `prepare-commit-msg` hook that
  adds a `Foremerge-Intent: <intent id>` trailer for each intent under way in
  the committing worktree, so `git log` shows which intent a commit belongs
  to without Foremerge. The trailer is provenance, not attestation: anyone can
  write one. The hook never blocks a commit, reads the ledger read-only, does
  nothing in a repository without one, and leaves merge commits, templates,
  empty messages and messages that already name an intent alone. It writes the
  trailer by Git's own rules, so a `---` line, a configured separator and a
  subject that starts with `#` are all handled as Git handles them. It reads
  the repository's own ledger: `install` refuses a custom one. It goes where
  Git runs hooks from, `core.hooksPath` included, and never replaces a hook it
  did not write: `install` refuses and prints the line to add to that hook
  instead. `foremerge hooks status`, which also finds a hook Git would ignore
  because it is not executable, and `foremerge hooks uninstall` complete it; `setup` never installs it. `record_commit` keeps the recorded commit's
  trailers in `provenance.integration.intent_trailers` and warns with
  `intent_trailer_mismatch` when they name only other intents.
- `foremerge setup` and `foremerge doctor --client` now cover Gemini CLI
  (`gemini`), GitHub Copilot CLI (`copilot`), OpenCode (`opencode`) and Goose
  (`goose`), each with its own MCP format and skill directory:
  `.gemini/settings.json` and `.gemini/skills/`, `.github/mcp.json` and
  `.github/skills/`, `opencode.json` and `.opencode/skills/`, and Goose's
  user-level `config.yaml` with `.agents/skills/`. Setup writes only the
  `foremerge` entry and keeps everything else, leaves a current entry alone,
  replaces a differing one only with `--force`, and never rewrites a file it
  cannot parse. These clients read JSON with comments; setup reads such a file
  but will not rewrite it, and prints the entry to add by hand instead. It
  never edits Goose's configuration: it prints the entry, and doctor confirms
  it once you have added it. Setup and doctor judge the entry the client
  launches, following each client's order of preference from the directory
  they are run in, and name the file it is in. `setup all` still means Codex,
  Claude Code and Cursor. See [Agent client setup](docs/agent-clients.md).
