# Changelog

All notable changes to Foremerge will be documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
from 1.0.0 the project follows [Semantic Versioning](https://semver.org/) for the
interfaces listed under
[Compatibility](docs/protocol.md#compatibility). Releases before 1.0 could
contain breaking changes in a minor version, called out here with a migration
note.

Unreleased changes are not listed here. Each is a fragment in
[`changelog.d/`](changelog.d/) until the release that ships it folds them into a
dated section below, so `Unreleased` stays empty; `make changelog` prints what
that section would say.

## [Unreleased]

## [1.0.0] - 2026-12-13

This is the first stable release. From here the project follows Semantic
Versioning: within 1.x, the MCP tools, the JSON API, the CLI and the event
types gain things but do not break, as
[Compatibility](docs/protocol.md#compatibility) sets out. It needs a ledger
migration from every earlier release; see Migration, and upgrade every
installation that shares a repository together.

Detection now matches a class with its members and a directory with its files,
keeps the class of a method written with a dot, and no longer confuses files
that only share a directory. Agents hear what later work did around theirs
without re-running a check, finished work can wait on a person without being
taken for abandoned, and a ChangeSet reports where it strayed from what was
declared. `foremerge demo`, `upgrade`, `export`, `watch` and
`changeset validate-pair` are new, setup covers four more clients, and the
Foremerge Cloud connector is in the ordinary binary, where it sends nothing
until a repository is linked. Claude Code can call `check_conflicts` again.

### Added

- [Benchmark results](docs/benchmark-results.md), with the raw records, the tasks
  and the analysis. Two coding agents working at once on colliding tasks broke 68
  of 72 merges without coordination and 2 of 72 with Foremerge.
- Two MCP tools take most work through the whole lifecycle, where an agent used
  to make seven calls or more. `begin_work` registers, publishes the plan, claims
  it and starts it; when other open work has to be read first, it says which and
  does not start. `finish_work` publishes the ChangeSet, runs the registered check
  and accepts the work. They add no rules and no overrides, answer with what the
  agent needs next instead of the whole record, and leave every single-step tool
  as it was. Before accepting, `finish_work` also names work that was finished
  first and does not go together with yours, so that the later of two agents takes
  it in while it still can. See [The short path](docs/mcp-setup.md#the-short-path).
- Foremerge reports when one agent changes something another agent's code relies
  on, which Git merges cleanly and leaves broken. A scope can be declared with the
  new operation `use`, and a rename, removal or change of it by another plan is
  then a finding before any code exists. For plans that do not declare it, the
  names other plans change are looked up in the code agents publish, as a `MEDIUM`
  [`changed_dependency`](docs/conflict-detection.md#fm-c006-changed-dependency)
  finding that names the line and the branch to build on.
- JSON Schemas for the event log, the stored records, and the input and result
  of every MCP tool, under [`docs/schemas/v1`](docs/schemas/v1). They are
  generated from the code, and the tests hold every event and result to them.
  They name known values without closing the list, because a 1.x release may add
  one. [Published schemas](docs/protocol.md#published-schemas) says how to use
  them.
- An event now carries `schema_version`, the version of its payload format, in
  `foremerge events list` and `GET /v1/events`. It was stored and hashed but
  never shown.
- The Claude Code plugin's edit hook says when the plugin cannot coordinate a
  session because `foremerge` is not on `PATH`. It used to stay silent there,
  although the plugin's MCP server cannot start then either, so an agent could
  edit a coordinated repository with nobody told. It speaks once per session and
  per subagent, to the agent and the user, only in a repository that has a
  Foremerge ledger, and still never blocks an edit.
- `foremerge setup claude` warns when neither `AGENTS.md` nor `CLAUDE.md`
  mentions Foremerge, with a rule to paste. Setup installs nothing that would
  notice a server that later fails to start.
- The docs now state what 1.x promises about three things. `HIGH` is the only
  conflict severity that blocks acceptance, and a future confidence value will
  not gate by itself. A ChangeSet's `git_ref` moves with its lifecycle, while
  `provenance.git.candidate` never changes, and the docs say what it, `head` and
  `dirty` do and do not show. Adapters that extract scopes canonicalize and
  never adjudicate.
- `foremerge export` writes the coordination record of a branch as Markdown
  that a reviewer can read without installing Foremerge, for example in the
  branch's pull request: its intents and scopes, every finding with its
  severity and how it was assessed and settled, the coordination messages about
  those findings and ChangeSets, each ChangeSet with the checks Foremerge ran,
  and the commits recorded. It covers the current worktree's branch unless
  `--branch`, `--task` or `--intent` names something else, and prints to
  standard output or writes `--output <file>`, replacing a file that is there
  in one step. An unchanged record exports byte for byte. Absolute paths are
  made relative to the repository or withheld, and nothing else is, so read the
  record before you publish it. An adopted intent stays in the record of the
  branch it was published on.
- `foremerge watch` keeps the `status` screen on a terminal, redrawn every two
  seconds or every `--interval` seconds, until Ctrl-C. `--once` prints one
  frame, and `--json` prints each frame as the `status` envelope on its own
  line.
- Both commands only read. They open this machine's ledger read-only and never
  create or migrate one, and `watch` closes it between frames. Neither asks
  Foremerge Cloud for work recorded elsewhere.
- `foremerge upgrade` upgrades the running installation to the latest release,
  or says how. It first works out how the binary was installed. On macOS and
  Linux, a binary from install.sh or a release archive is replaced in place:
  upgrade downloads the platform archive and the `.sha256` file published beside
  it, refuses a mismatch before writing anything, checks that the new binary
  reports the new version, and renames it over the old one. `fmg` beside it is
  replaced too when it is Foremerge's. When nothing in it says so, it is left
  alone and reported in `left_alone`. A `cargo install`, `cargo binstall` or npm
  install gets the command that upgrades it instead, so that tool's own record
  of the install stays right, and Windows gets the download links and steps. A
  development build in a Cargo build directory is refused. Upgrade then reads
  each agent client's MCP entry in the repository it runs in and says which
  clients to restart, and whether `foremerge setup` must run again because an
  entry pins a path that is gone or that the upgrade moves. Before replacing
  anything it also names each process that has the repository's ledger open, in
  `ledger_holders` and a next step, and says to restart every agent client that
  uses the installation, since a running session keeps the version it loaded. It
  checks only that repository's ledger, and does not claim to know what a listed
  process runs. It warns and goes ahead: replacing the binary does not disturb
  those processes, and `foremerge ledger migrate` already refuses while the
  ledger is held. `--check` reports all of this and replaces nothing. Upgrade
  never opens a ledger.
- `foremerge doctor --check-updates`, or `FOREMERGE_CHECK_UPDATES=1`, asks
  GitHub's releases API whether a newer release exists, reports the answer in
  `update_check` and prints one line about it. It is off by default: without it,
  doctor makes no network request. The answer is cached for a day in the user
  cache directory (`~/Library/Caches/foremerge` on macOS,
  `$XDG_CACHE_HOME/foremerge` or `~/.cache/foremerge` elsewhere on Unix,
  `%LOCALAPPDATA%\foremerge` on Windows), never in a ledger. A check that fails
  prints one line, and doctor reports everything else as before. `foremerge
  status --check-updates`, or the same variable, adds the same answer to
  `status`: an `update_check` field with `--json`, and an Update line on the
  screen. The HTTP and MCP status answers do not change.
- `FOREMERGE_RELEASES_URL` points both at a mirror, or a test server, instead of
  GitHub: `{url}/latest` answers as GitHub's latest-release endpoint does, and
  `{url}/download/{tag}/{file}` serves the archives and their checksums. It must
  be an `https` or `file` URL, or `http` for a server on the same machine, and
  may not hold a user name, password, query or fragment.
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
  as before.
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
  new `foremerge hooks edit`. It reminds each session and each subagent once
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
- `foremerge changeset validate-pair <A> <B> --check <name>` runs a registered
  check on Git's merge of two ChangeSets' candidate commits and records the
  result as evidence naming both. Two pieces of work can each pass their own
  check and still be wrong together, for example when one renames something
  the other has just started to call, and neither one's own validation can see
  that. The outcome is `PASSED` or `FAILED` on a clean merge, `MERGE_CONFLICT`
  when the two do not merge, in which case the check does not run, or `STALE`
  when the check changed the tree it ran on. `FAILED` says that the check failed
  on the merged tree, not that the two caused it between them: work already
  broken alone fails there too. The check runs under the same rules as
  `run_verification`, in a throwaway checkout of the merge that is removed
  afterwards, and no agent's worktree is touched. The result changes neither
  ChangeSet and does not gate acceptance. It is recorded as a
  `pair_validation.completed` event and in the graph, and
  `foremerge changeset pairs <ID>` lists a ChangeSet's results. It needs Git
  2.38 or newer, and is on the CLI only for now. See
  [Pair validation](docs/protocol.md#pair-validation).

### Changed

- What agents load to use Foremerge is shorter. The skill is 7 KB instead of 18,
  built around the two new calls, and the descriptions of the single-step tools
  were cut so that 25 tools take no more room than 23 did. Run
  `foremerge setup` again to update an installed copy of the skill.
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
  file names, and the same file name in two directories does not match at all,
  nor do names told apart by a number, a single letter or a word outside ASCII,
  such as `chapter-1.md` and `chapter-2.md`.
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
- Changelog entries for unreleased work are now one file per change under
  `changelog.d/`, which the release commit folds into `CHANGELOG.md`, instead
  of lines under `## [Unreleased]`. Any two pull requests that both added
  entries there conflicted in Git, however independent their changes; files of
  their own do not. `cargo test` now fails on a misnamed or malformed fragment and
  on an entry left under `Unreleased`. A branch that already wrote entries
  there moves them with
  `cargo run --quiet --example changelog -- convert <words>`. See
  `CONTRIBUTING.md` for the format.

### Fixed

- Finished work is no longer recorded as landed while it is only on its own
  branch. `record_commit`, and `discard_work` with `landed_ref`, accepted the
  unmerged branch itself, because every commit on it contains the work. Landed
  work is not compared with later plans, so an agent that started afterwards
  heard nothing about it and could collide with it. Both now refuse with
  `NOT_LANDED` until another branch or a tag holds the commit. Work done
  directly on the main line, or in a repository with one branch, is recorded as
  before. For work done directly on another long-lived branch, a person can pass
  `--allow-own-branch` to `foremerge changeset commit` or
  `foremerge work discard --landed`. See
  [Finished is not landed](docs/git-integration.md#finished-is-not-landed).
- Work can be recorded as landed after its worktree is removed. `record_commit`,
  and `discard_work` with `landed_ref` (CLI `changeset commit` and
  `work discard --landed`), refused with `INVALID_INPUT` once the worktree was
  gone, and closing landed work also refused an agent registered without one, so
  the intent stayed open and kept raising overlaps with later work. The commit
  is now checked in the repository instead, by the same rules. Without the
  worktree, a name like `HEAD` is refused, because it would mean another
  checkout's commit; name the branch, tag or commit.
- `query_work` (CLI `work query`, `GET /v1/work`) and `conflicts list` refuse a
  status that does not exist with `INVALID_INPUT`. They used to answer with an
  empty list, which reads as "nobody is working on this".
- `doctor` and `setup` also read a `cwd` field in a client's entry, which some
  clients start the server in. An entry that starts in another repository is no
  longer reported as configured, and doctor warns that agents would use that
  repository's ledger. This covers Claude Code and Cursor entries too.
- `doctor` and `setup` read a client's `--cwd=PATH` the way the server does,
  the same as `--cwd PATH`. Before, only the separate form counted, so an
  entry written `--cwd=/another/repository` was reported ready with no next
  step, and plain setup kept it as `unchanged`, while the server it started
  read and wrote that repository's ledger. It is now not ready and needs
  `setup --force`, like the separate form. A `--cwd` with no value, or given
  twice, which the server refuses, is never reported ready.
- Claude Code can call `check_conflicts` again. Its input schema had a
  top-level `anyOf` requiring `intent_id` or `intent`, and Claude Code drops any
  tool whose schema has one, so the tool was missing from Claude Code sessions.
  The schema no longer has it; a call with neither field is still refused with
  `INVALID_INPUT`, as before.
- `publish_intent` lists a stored conflict once, however many overlapping
  scopes reach it, and each `related_work` entry states one overlap per scope
  it names, keeping the strongest, instead of one per pair of scopes. An intent
  declaring one skill file, published against an intent declaring five copies
  of it, got the same `cfl_` id five times and five overlaps for the one shared
  file, one asserted and four token matches against the other copies. Storage
  always held one conflict; only the response changes. When several overlaps
  reach one conflict, the strongest is now the one recorded first, so an
  asserted HIGH is never stored only as an observation of a MEDIUM conflict.

### Security

- The bundled SQLite is now 3.54.1, which fixes RUSTSEC-2026-0459: opening a
  database together with a crafted `-wal` file could read stale memory. This is
  the fix 0.7.0 said would follow. Building from source now needs Rust 1.89 or
  newer, up from 1.85. The prebuilt binaries and the npm package need no Rust.
- Updated url to 2.5.9 (RUSTSEC-2026-0592) and rustix to 1.1.6
  (RUSTSEC-2026-0486). The Cloud connector verifies snapshot signatures with
  ed25519-dalek 3 and curve25519-dalek 5.1.0, which carries the fix for
  RUSTSEC-2026-0620.

### Migration

- **The ledger moves to schema 20.** Every release from 0.4.0 through 0.7.0
  writes schema 9. Upgrade every installation that uses the repository, restart
  its agent clients, then run `foremerge ledger migrate --yes` once in each
  repository; it backs the ledger up first. Until then every other command
  refuses with `MIGRATION_REQUIRED` and leaves the ledger untouched. It is one
  way: an older Foremerge refuses the migrated ledger. To go back, restore the
  backup with the older binary's `foremerge ledger reset --yes --from <backup>`.
- Findings already recorded keep the severity they had, and work that is open
  during the migration is not compared again under the 1.0 rules. So a pair that
  1.0 would report as `HIGH` may have a `MEDIUM` finding or none. Land or discard
  open work before migrating, or publish its intent again afterwards.
- The migration recomputes the matching forms of every claim, the intent-scope
  projection and every conflict identity, because a method written with a dot
  now keeps its class. It folds two conflicts on the two spellings of one method
  into one, keeping it open if either was and keeping the strongest severity
  among the open ones, so an open HIGH still blocks acceptance. It keeps the
  destructive operation when an intent declared one method under both spellings,
  and releases the shorter-lived of two live claims an intent holds on them.
  Declared scopes are kept exactly as written. It also adds the tables for
  conflict approvals and the Cloud connector.
- A ledger from a Cloud-enabled build before 1.0, at any of the schemas 10 to 19
  that line used, migrates to 20 as well and gains the public changes it never
  had. One that holds a Cloud-linked conflict on a dotted member key is refused
  with `MIGRATION_BLOCKED` and left unchanged. `ledger reset --from` now restores
  a backup that holds Cloud links.
- A client that sent a placeholder or a package name in `depends_on` drops it, or
  names the intent id it meant.
- A script that adopts work with a published ChangeSet passes
  `--allow-published-changeset` to `foremerge work adopt`.
- Building from source needs Rust 1.89 or newer, up from 1.85. The prebuilt
  binaries and the npm package need no Rust.

## [0.7.0] - 2026-11-12

This is a minor version because a conflict listed in `status` no longer carries
`source_scopes` and `target_scopes`. A client that read them should read each
party's scopes from `get_intent` instead; nothing else in the CLI, the JSON API
or the MCP tool surface changes shape. The ledger schema is unchanged since
0.4.0, so upgrading from 0.4.x, 0.5.x or 0.6.0 needs no migration. This release
also keeps `status` small on a ledger with months of history, answers
`initialize` in the earlier MCP revision a client asked for, accepts JSON-RPC
batches, and updates dependencies to clear every audit advisory a lockfile
update can fix. One advisory remains, in the bundled SQLite; see Security.

### Changed

- `status` (CLI, MCP and `GET /v1/status`) now stays small however much history
  the ledger holds. A repository that had run agents for two months got 5.5 MB
  back, and over MCP that answer travels twice, once as text and once as
  `structuredContent`. Most of it was conflicts between agents that had long
  since stopped, each repeating both intents' full scope lists. Now every count
  is complete, but each list holds at most 25 entries, work whose agent is
  still there first, and says how many it left out. COMMITTED and DISCARDED
  intents are counted, not listed. Conflicts below HIGH where no party's agent
  is still there are counted in `conflicts_on_stopped_work` instead of listed.
  HIGH conflicts are never counted as stopped work and are listed first, but
  the 25-entry limit still applies to them. On that repository's ledger the
  answer is now 24 KB.
- A listed conflict in `status` no longer carries `source_scopes` and
  `target_scopes`. It still names both agents and intents and the overlapping
  `scope`; `get_intent` has each party's scopes. A client that reads those two
  fields needs to read them from `get_intent` instead.
- `stranded` in `status` now uses the same test as `foremerge work adopt`, so
  an intent still in INTENT whose agent has gone silent reads as stranded too.

### Fixed

- `initialize` now answers with the revision the client asked for when the
  server can serve it (`2025-11-25`, `2025-06-18`, `2025-03-26` or
  `2024-11-05`), instead of always answering `2025-11-25`. A client on an older
  revision no longer finds no version in common and disconnects. Any other
  request, `2026-07-28` included, still gets `2025-11-25`. The server now also
  accepts JSON-RPC batches, which `2025-03-26` requires a server to receive.
- A message that is not a valid JSON-RPC 2.0 request, alone or in a batch, is
  answered with `-32600`. One without an `id`, such as `{}`, was dropped
  silently as though it were a notification, and one with `"jsonrpc": "1.0"`
  was served. Only a valid notification goes unanswered now.

### Security

- Updated rustls-webpki to 0.103.16 (RUSTSEC-2026-0382), webpki-roots to
  1.0.11 (RUSTSEC-2026-0381) and tokio to 1.54.1 (RUSTSEC-2026-0386). The
  lockfile's quinn-proto, which no build compiles, is at 0.11.19 so
  `cargo audit` no longer reports its advisories.
- Not fixed in this release: RUSTSEC-2026-0459, in the SQLite that
  libsqlite3-sys 0.35 bundles. A process can read stale memory when it opens a
  database together with a crafted `-wal` file of a different page size, so
  exposure needs a database and its `-wal` file supplied or modified by a less
  trusted party: a ledger named with `--database`, a backup restored with
  `ledger reset --from`, or a repository's own ledger if someone else can
  write to its `.git` directory. The fix is in libsqlite3-sys 0.39, which
  needs Rust 1.88 and comes only with rusqlite 0.41, which needs Rust 1.89,
  above the 1.85 minimum. It will follow with a raised minimum Rust version.

## [0.6.0] - 2026-10-24

This is a minor version because Foremerge no longer migrates a ledger as a side
effect of opening it: a command that meets an older ledger now refuses it with
`MIGRATION_REQUIRED` until `foremerge ledger migrate` runs. The ledger schema is
unchanged since 0.4.0, so upgrading from any 0.4.x or 0.5.x build needs no
migration and both read the same coordination store; only a ledger last opened
by 0.3.x needs the migration step under Changed. This release also speaks MCP
protocol revision `2026-07-28`, records pull requests that landed as a squash
or rebase merge, stops recording advisory conflicts against work whose agent
has stopped, and lets an agent close work that landed without acceptance.

### Added

- `foremerge mcp` now speaks MCP protocol revision `2026-07-28` alongside
  `2025-11-25`, so a client that speaks only the newer revision can use it.
  The revision is decided for each request: one that names
  `io.modelcontextprotocol/protocolVersion` in its `_meta` is served under
  that revision, and one without it is served exactly as before. Under
  `2026-07-28`, `server/discover` returns both supported versions, the
  capabilities, the same instructions `initialize` returns, and the server's
  identity; every result carries `resultType`; `tools/list` and
  `server/discover` carry the `ttlMs` and `cacheScope` caching hints; `ping`
  and `initialize` answer `-32601`; a request missing its client capabilities
  answers `-32602`; and an unknown protocol version answers `-32022` with the
  supported list. A server that cannot open its store answers both revisions
  with the reason, inside a repository or outside one. Clients negotiating
  `2025-11-25` are unaffected. With the official TypeScript client 2.3.1,
  `versionNegotiation` mode `'auto'` now connects on `2026-07-28` instead of
  falling back, and a client pinned to `2026-07-28` now connects at all
  ([#23](https://github.com/naw103/foremerge/issues/23)).
- `publish_intent` warns when an intent declares no scopes. No scope-based
  conflict can be detected for such an intent: it can be matched to other work
  only by summary similarity, which can raise a duplicate-work warning but
  never a HIGH finding, so its ChangeSet passes the conflict gate with nothing
  to compare. It is still published, because it may
  be a planning placeholder.
- `publish_intent` and `claim_work` warn when a `symbol:` key reads as
  `Class.member`, such as `CheckoutController.checkout`. Canonicalization treats
  the dot as a namespace separator, so its matching alias is `symbol:checkout`:
  its claims and work queries never meet `CheckoutController::checkout`, and
  against that spelling an intent is at most an unasserted candidate. The
  warning names the alias and, if the key names a class method, suggests the
  `Class::method` spelling. Keys
  are neither refused nor rewritten, and namespace paths such as
  `App.Services.Report` do not warn. `claim_work` returns it in a new
  `scope_warnings` field, because its `warnings` field holds conflicts.
- Conflict reports from `check_conflicts` carry `ephemeral`: `true` when the
  findings come from an in-memory comparison and their `eph_` ids are new on
  every call and refused by `coordinate_with_agent` and `resolve_conflict`,
  `false` for the stored read of an intent's conflicts. Before, a check with
  `intent_id` plus replacement `scopes` returned per-call ids with the only
  signal buried in each finding's evidence.
- Every list of open conflicts now says which ledger state it reflects:
  `check_conflicts` reports, the `open_conflicts` snapshot on `start_work`,
  `publish_changeset` and `get_intent`, and `status` carry `as_of_event`, the
  ledger's latest event sequence number read in the same transaction as the
  list. Two reads with the same value saw the same conflict state.
- `foremerge work discard --landed REF` (MCP and HTTP: `landed_ref`) closes an
  intent whose work reached Git without going through acceptance, for example
  where no named check is registered or a maintainer commits the agents' work
  in a batch. Until now the only close for such work was a discard that reads
  as abandonment, so agents left it open. The ref must resolve to a commit,
  and when the intent has published a ChangeSet that commit must hold the
  candidate, by ancestry or by content as `record_commit` checks it, so work
  that landed through a squash or rebase merge closes too; otherwise the call
  is refused with `TARGET_DIVERGED`. The candidate is the commit resolved when
  the ChangeSet was published, not wherever a ref such as `HEAD` points later,
  and a ChangeSet published with uncommitted changes, or before the
  repository's first commit, is refused with `STALE_CHANGESET` until the work
  is committed and published again. The event
  records how the landing was shown. The intent ends
  `DISCARDED` and its ChangeSet keeps its status: this records where the work
  went on the `work.discarded` event and never marks anything `ACCEPTED` or
  `COMMITTED`.

### Changed

- **Breaking.** Foremerge no longer migrates a ledger as a side effect of
  opening it. Every command, and every MCP server a client starts, refuses a
  ledger at an older schema with `MIGRATION_REQUIRED` and leaves it untouched.
  `foremerge ledger migrate` performs the migration: it refuses while any other
  process has the ledger open, copies the ledger with its WAL contents into
  `backups/<timestamp>-schema<N>-before-migration/`, checks the copy's
  integrity, then migrates, and prints how to roll back. Each run gets a
  backup directory of its own, even when several run at once, and a run whose
  ledger changes while it is being backed up migrates nothing and keeps no
  backup. Without `--yes` it
  only reports what it would do. A migration is one way, and any command
  reached it, including ones that only read: a `status` run by a newer binary
  from the wrong directory locked every older client out of a real repository.
  The check runs on the connection that opens the ledger, inside the
  transaction that would migrate it, so it waits for a locked ledger as long as
  any other open does, and a refused ledger's file, journal mode included, is
  left exactly as it was. `foremerge setup` leaves an existing ledger alone, so
  clients can be repointed at the new binary before the migration, and warns
  when one is needed. It still refuses a ledger bound to another repository.

  For library users, `foremerge::Store::open` no longer migrates either: it
  refuses an older ledger with `MIGRATION_REQUIRED`. Migrating is available only
  through `foremerge ledger migrate`.

  Migration: after upgrading every client and running `foremerge setup` with
  it, close the sessions in each coordinated repository and run `foremerge
  ledger migrate` to see what it will do, then `foremerge ledger migrate --yes`.
  `foremerge doctor` reports `MIGRATION_REQUIRED` with that step.
- A build whose ledger schema is newer than any published release refuses
  `ledger migrate` and `ledger reset` without `--allow-development-build`, and
  records itself in the ledger as a development build. A ledger it writes would
  open with nothing the operator can install. The test is the schema, not how
  the binary was compiled: a release-profile build of unreleased schema work is
  refused too, and a debug build at the released schema is not.
- When the npm launcher cannot find its platform package, the error names the
  package with the version the launcher pins, such as
  `foremerge-darwin-arm64@0.5.1`, and lists the likely causes: optional
  dependencies omitted, that version not published on npm, npm judging the
  package unsupported on this system, or an unfinished install. It previously
  blamed `--omit=optional` every time. It still points at the install script,
  `cargo install` and the releases page.
- A finding below HIGH against work whose agent has stopped is no longer
  recorded as a conflict. A session that ended without closing its intent left
  it open for good, and every later intent on the same files recorded a
  conflict against it: one repository reached 3,896 open conflicts, 98% of them
  with no live agent on either side, and a new intent on a busy file opened
  with about 40. An intent counts as stopped under the test `work adopt`
  applies: an adoptable state, no live claim, and an agent silent for two
  hours. HIGH findings are recorded as before, so the acceptance gate is
  unchanged. Stopped work is still listed in `related_work`, last and marked
  with `owner_stopped_since`, and needs no assessment. A what-if
  `check_conflicts` applies the same rule and names what it left out under
  `stopped_work`. Conflicts already on record are not touched: close the
  stopped intents to clear them.
- An agent that returns after falling silent, an agent that adopts stopped
  work, and a check that validates it now have the findings that were skipped
  in the meantime recorded on that call. Pairs already on record are left alone, settled or not.
- The skill and the `discard_work` description now tell an agent to close its
  intent before it stops.
- The skill now names the assessment step: record what you concluded about each
  `related_work` entry with `record_assessment` before writing code, with the
  verdicts, the actions, and the CLI form. The skill had never mentioned
  assessments, so an agent coordinating through the CLI guessed at the command.
- The skill now says to write a method scope as `Class::method`. A dot reads as
  a namespace separator, so the matching alias of `Class.method` is `method`
  alone, and its claims and work queries never meet `Class::method`.

### Fixed

- Publishing a ChangeSet checks again, inside its write, that the caller still
  owns the intent. The ownership check ran before the worktree snapshot and was
  not repeated, so an intent adopted while a slow snapshot ran still received
  a ChangeSet recorded under the previous owner's id. That publish is now
  refused with `STATE_RACE`, naming the new owner, and writes nothing.
- Over MCP, `resolve_conflict` checks that the caller's intent is a party to
  the conflict inside the write that resolves it. The check used to be a
  separate read, so an agent whose intent was adopted between the two could
  still resolve a conflict it no longer had a part in.
- `record_commit` (CLI `foremerge changeset commit`) can now record a pull
  request that landed as a squash merge or a GitHub "rebase and merge". Both
  write new commits, so the accepted commit was never in the landed commit's
  history, every call failed with `TARGET_DIVERGED`, and on a repository that
  squashes no ChangeSet could reach `COMMITTED`. Ancestry is still checked
  first. When it fails, the commit is accepted only if every path the
  candidate changed since its merge base with that commit holds the
  candidate's change there: an identical file, or a file whose three-way line
  merge with the candidate's version is clean and changes nothing, so edits
  that reached the target branch first are allowed. Deletions, the kind of
  entry (regular file, symbolic link or submodule) and file modes must match,
  and binary files, symbolic links and submodules must be identical. A commit from before the candidate, a commit missing any part of
  the candidate, and a candidate that changes nothing are refused, and the
  refusal names each missing path, why, and what to do next. A squash that
  also carries other work is accepted, as a merge commit that brings in other
  commits always was. The ChangeSet's `provenance.integration` records the
  method (`ancestor` or `content`) and its evidence, so every later read shows
  it, and the `changeset.committed` event stores the same object. The ledger
  schema is unchanged
  ([#38](https://github.com/naw103/foremerge/issues/38)). Thanks to
  [@sean0407](https://github.com/sean0407), whose independent fix in
  [#47](https://github.com/naw103/foremerge/pull/47) helped test this
  approach.
- The acceptance gate's dependency check now also accepts a `COMMITTED`
  dependency whose recorded `integration_commit` is in the candidate's history,
  so work started after a squash-merged dependency landed can be accepted. A
  dependency that landed that way but has not been recorded is still refused,
  with a message saying to record its landing commit first. The
  `changeset.accepted` event lists how each dependency was satisfied
  ([#38](https://github.com/naw103/foremerge/issues/38)).
- The README lists Windows x64 as an npm platform again, now that
  `foremerge-win32-x64` is published, and drops the note sending Windows users
  to the releases page.
- `docs/conflict-detection.md` said `App\Services\Report::render` and
  `Report::render` were one scope that could assert HIGH. Since 0.4.0 a match
  on the namespace-free alias alone, whether one side omitted the namespace or
  the two namespaces differ, is a candidate capped below HIGH; only the same
  full name on both sides asserts. The worked example's `score` and `overlap`
  values now match what the detector emits.
- `docs/protocol.md` now says how the work query scope filter matches: on the
  canonical alias, against declared scopes and any claim the intent has held.

## [0.5.1] - 2026-10-03

A patch release, compatible with 0.5.0. The ledger schema is unchanged, so the
two read the same coordination store. It fixes `doctor` on Windows
and for anyone who ran setup as `fmg`, keeps `foremerge mcp` answering when it
starts outside a repository, and adds npm as an install channel.

### Changed

- `foremerge mcp` started outside a Git repository, without `--database`, no
  longer exits before the handshake. It answers `initialize` and `tools/list`
  as an unavailable server does: the instructions begin
  `Foremerge unavailable: NOT_A_REPOSITORY:`, and every tool call returns
  `isError: true` with code `NOT_A_REPOSITORY`, a `null` `database`, and a
  remedy naming `--cwd`. It still creates no store. MCP registry and directory
  checkers verify servers with a live handshake from a directory that is not a
  repository, and clients launched from a home directory do the same; both saw
  only a closed connection before. The reason still goes to stderr. A
  repository that is there but cannot be resolved is not reported as missing:
  Git absent from the client's `PATH` answers `GIT_UNAVAILABLE`, and a
  repository Git refuses to open (`safe.directory` ownership, a broken
  gitfile, unreadable metadata) answers `REPOSITORY_UNREADABLE` with Git's own
  error.
- The agent skill, the MCP server's instructions and the MCP tool descriptions
  now say that coordination covers every file meant to land in the repository,
  new files and documents included, not only code. Plans, specs and runbooks
  are rewritten wholesale more often than code is, and two overlapping rewrites
  rarely merge cleanly. `publish_intent` is described as the first write for a
  task the agent is committed to rather than the first call for every task:
  while only planning, the skill and the tool descriptions point to
  `check_conflicts`, which stores nothing and runs the same comparison as
  publishing. The skill notes that `query_work` matches a scope exactly and can
  miss related work on its own. It also tells an agent to stop and
  tell the user when an uncoordinated file changes underneath it rather than
  overwriting the change. Tool names, schemas and behaviour are unchanged.

### Added

- Foremerge is installable from npm: `npm install -g foremerge`. The
  `foremerge` package selects one of five platform packages carrying the
  release binaries unchanged, so nothing is downloaded or compiled at install
  time and there are no install scripts. `foremerge doctor` lists the npm
  launcher on `PATH`, `foremerge.cmd` on Windows, with `npm_launcher: true`
  and does not warn about it as a second installation, since it runs the
  binary it was installed with. On Windows, where npm installs a `foremerge.cmd`
  shim, `doctor` recognises it in a global prefix, a project's
  `node_modules\.bin` and an `npx` run, and warns about any other npm
  installation's shim.

### Fixed

- `foremerge doctor` no longer reports MCP as unconfigured for a registration
  that `foremerge setup` wrote, when the binary is not named exactly
  `foremerge`. On Windows the binary is `foremerge.exe`, so doctor rejected
  every Codex, Claude Code and Cursor registration there, told the user to run
  `setup --force`, and still rejected the registration that command rewrote.
  Rerunning `setup codex` also failed with `ALREADY_EXISTS` on Foremerge's own
  entry. The same happened on every platform after `fmg setup`, because `fmg`
  is the same program under a short name. Doctor now accepts both installed
  names, with `.exe` on Windows (compared without regard to case there). The
  MCP server itself was unaffected.
- A new test runs `setup` followed by `doctor` for every client under both
  binary names on Linux, macOS and Windows, and checks that the command doctor
  recommends for a stale registration actually repairs it. Windows CI
  previously ran none of the setup or doctor tests.

## [0.5.0] - 2026-09-20

This is a minor version because it breaks one HTTP endpoint's request body.
The ledger schema is unchanged, so 0.4.x builds and this one read the same
coordination store, and the CLI and MCP surfaces are unchanged.

### Changed

- **Breaking (HTTP API):** `POST /v1/changesets/{id}/validate` now runs a
  check by name from the repository's trusted registry, the same one MCP's
  `run_verification` uses, instead of executing an argument vector taken from
  the request body. The body is `{"check": "<name>"}`, and the check runs in
  the ChangeSet's recorded worktree. A body carrying `command`,
  `timeout_seconds`, `worktree` or any other field is rejected with
  `INVALID_INPUT` before anything runs, and an
  unconfigured name returns `NOT_FOUND`. Until now any bearer-token holder, or
  any local process when the daemon ran with `--no-auth`, could make the daemon
  execute an arbitrary program; CodeQL reported this as
  `rust/command-line-injection`.

  Migration: register each command once with
  `foremerge checks set <name> [--timeout-seconds N] -- <argv...>` and send its
  name. The CLI's `foremerge changeset validate <id> -- <argv...>` is unchanged
  and still accepts a raw argument vector.
- Validation always runs at the root of the ChangeSet's worktree. A worktree
  path naming a subdirectory, on the CLI's `changeset validate --worktree` or
  anywhere else, is refused with `INVALID_INPUT`. The fingerprint is the same
  from any directory inside a worktree, so running a registered root test
  command in a nested package whose tests pass used to produce a passing,
  verified result for the unchanged fingerprint.

## [0.4.3] - 2026-09-17

This release changes no database schema. It prepares ledgers and installations
for the first release that does, so that upgrading to it is recoverable.

### Added

- `foremerge ledger reset` sets the coordination ledger aside and starts a
  fresh one, or with `--from BACKUP` restores a backup. A ledger migrated by a
  newer build is refused by every older one, and until now the only way out was
  deleting `state.sqlite3` by hand, with no backup and no record of what it
  held. The command moves the ledger and its `-wal` and `-shm` files intact into
  `backups/<timestamp>-schema<N>/`, reports what they held, and refuses with
  `LEDGER_IN_USE`, naming the processes, while anything else has the ledger
  open. Without `--yes` it only reports what it would do.
  ([#19](https://github.com/naw103/foremerge/issues/19))
- `foremerge doctor` lists every `foremerge` binary on `PATH` and in the two
  installer directories (`~/.local/bin`, `~/.cargo/bin`) as `installations`,
  and warns about every one besides the running binary. It does not run them
  to ask their versions, so theirs are reported as unknown: a `foremerge` on
  `PATH` can be a wrapper that ignores `--version` and starts a server, which
  would open the ledger a diagnostic must leave alone. With `--client`, each client reports
  the binary its MCP entry launches as `mcp_command`, with a warning when that
  binary is not the running one. That command is compared, never run: it comes
  from repository content, and a wrapper script that starts a server would open
  the ledger a diagnostic must leave alone. `foremerge setup`
  prints the same installation warnings. Two installers put two binaries in two
  places, and setup pins each client to whichever one ran it, so upgrading one
  way left the shell and the clients on different versions without any sign of
  it.
- An upgrade guide and a recovery guide in `docs/mcp-setup.md`.
  ([#20](https://github.com/naw103/foremerge/issues/20))

### Changed

- Every MCP tool description now says when to use the tool instead of its
  neighbours, what it changes, which states and owners it requires, and what it
  returns, and every input parameter, including nested ones, carries its own
  description. Before, most parameters were undocumented and agents had to
  guess, for example, that `query_work`'s `status` takes an intent lifecycle
  status or that `accept_changeset`'s `git_ref` must resolve to the worktree
  HEAD. A test now fails if a parameter is added without a description. Tool
  names, validation constraints, annotations and behaviour are unchanged; the
  serialized schemas differ only by the added `description` fields, which live
  inside `inputSchema`.

  The descriptions also state plainly several things that were true but easy
  to get wrong: acceptance enforces a ChangeSet's `dependencies`, which must be
  intent ids, and does not check an intent's `depends_on`; a COORDINATING HIGH
  conflict blocks acceptance just as an OPEN one does; `resolve_conflict` over
  MCP checks only that the caller is a party, not that the other party agreed;
  no MCP tool reads coordination messages; and `files` and `symbols` are
  inferred only from uncommitted changes. The catalogue grows from about 13 kB
  to about 31 kB, and a test holds it to a budget.

### Fixed

- An MCP server, daemon, or any other process that already had the ledger open
  kept using it after another build migrated it. The schema was checked only
  when a process opened the ledger, so a long-running server went on writing
  rows in its own schema's shape into a ledger that had moved on. Every call
  now reads the schema stamp again, inside the write transaction for writes,
  and the readiness probe and the event-chain audit check it too. They fail
  with `UNSUPPORTED_SCHEMA`
  once the ledger is newer than the build. A call also fails with
  `LEDGER_REPLACED` when the file at the ledger's path is no longer the one the
  process opened, so a server does not keep writing to a ledger that was moved
  aside.
- `UNSUPPORTED_SCHEMA` said only "upgrade Foremerge to open it", which is not
  actionable when nothing tells you which version to install, and impossible
  when a development build did the migrating. A build now records its version
  in the ledger when it creates or migrates one, marking development builds as
  such, and the refusal names that version, this build's version, and the next
  step: install that version and re-run `foremerge setup`, or, for a
  development build, `foremerge ledger reset`. Ledgers migrated by earlier
  builds carry no record, and the refusal says a newer build migrated them.
  `doctor`'s `next_step` and the MCP server's remedy name the same steps.

- `query_work` and `list_agents` could not be called from a client that
  validates tool results. Both answer with a JSON array, and the MCP server put
  that array in `structuredContent`, which the protocol defines as an object.
  The official MCP TypeScript client rejects the whole response with
  `Invalid result for tools/call: expected record, received array`, and Claude
  Code rejects it too, so two of the read tools were unusable while `status` and
  the rest worked. An array result now travels in the text block alone, as JSON,
  and `structuredContent` is sent only when the result is an object.

- `foremerge ledger reset` refuses anything that is not a regular file where
  the ledger or one of its sidecars should be. Pointed at a directory with
  `--database`, it moved the whole directory, contents included, into
  `backups/` and put a fresh database in its place.
- `foremerge ledger reset --from` no longer installs a backup's own schema. It
  creates a fresh ledger of this build and copies the backup's rows into it, so
  the restored ledger's tables, keys, indexes and append-only triggers are this
  build's by construction, and every row must satisfy them. Before that it
  compares the two and refuses a backup that differs, naming what differs:
  triggers by definition, and every table's columns, indexes, unique
  constraints, foreign keys with their actions, and table-level constraints.
  Each earlier check was bypassed by something it did not look at: a file that
  was intact SQLite with the wrong tables, which was restored and made the next
  command fail; a backup whose `events_no_update` kept its name but did
  nothing, after which an event in the append-only journal could be rewritten;
  and an extra `UNIQUE(model)` that made a second agent unregistrable. Backups
  written by released 0.4.1 and 0.3.1 restore with their event chain intact.
- `foremerge ledger reset` refuses, and puts the ledger back, when a process
  opens it while it is being set aside. It used to warn and carry on, leaving
  that process writing to the backup while the new ledger moved on.
- `foremerge ledger reset --from` refuses a backup that belongs to a different
  Git repository. Restoring one succeeded, and every command then failed with
  `INVALID_INPUT: worktree belongs to a different Git repository`, while
  `doctor`, which the recovery guide tells the operator to run, reported the
  store healthy. It also refuses a ledger path that is a symbolic link, which
  it would otherwise move as a link, leaving the real ledger behind, reporting
  nothing about what it held, and producing a backup that cannot be restored.
- The version a ledger records for the build that migrated it is shown only
  when it is a semantic version, `MAJOR.MINOR.PATCH` with an optional
  pre-release or build label and the exact ` (development build)` marker, and
  it is read at most 65 bytes at a time. It is written by whatever build touched the ledger, and
  `ledger reset --from` now installs ledgers that came from elsewhere, so it is
  untrusted text that reaches operators and, through MCP errors the skill tells
  agents to relay, models. Anything else is reported as an unreadable version.
  The refusal no longer tells an operator to install a release that may never
  have existed: a version recorded by an unreleased build is described as one.

## [0.4.2] - 2026-09-16

### Fixed

- The MCP server advertised protocol revision `2026-07-28` while speaking
  `2025-11-25`. It echoed that version back to any client that asked for it,
  and answered `server/discover`, which belongs to the newer revision, with a
  result carrying none of what that revision requires: no `supportedVersions`,
  no `resultType`, no `ttlMs` or `cacheScope`. Meanwhile `initialize` and
  `ping`, both removed in the newer revision, were the only working path. A
  client that speaks only the newer era had every reason to believe it was
  talking to a modern server.

  The server now answers `initialize` with `2025-11-25` whatever is asked for,
  and refuses `server/discover` with `-32601`. That refusal is what the newer
  revision's own stdio backward-compatibility rule tells a dual-era client to
  fall back from, so such a client reaches the handshake that works. Clients
  negotiating `2025-11-25`, which is every client observed against this server,
  are unaffected.

  Implementing the `2026-07-28` wire contract, rather than declining it
  honestly, is tracked in
  [#23](https://github.com/naw103/foremerge/issues/23).
- JSON-RPC error responses from the MCP server carried a top-level `_meta`
  member beside `error`, which JSON-RPC 2.0 does not allow and MCP never puts
  there. Strict clients reject the envelope. With the official TypeScript
  client negotiating automatically, that made a refused `server/discover` probe
  look unanswered, so the client waited out its whole probe timeout, sixty
  seconds by default, before falling back and connecting. Error responses now
  carry exactly `jsonrpc`, `id` and `error`, and the same client connects in
  about a third of a second. Present since 0.4.0 on every error response; it
  became visible when the probe started being refused.

## [0.4.1] - 2026-09-16

### Added

- The agent skill now ships at `.agents/skills/foremerge/SKILL.md` as well, the
  portable Agent Skills location read by Cursor, the Codex CLI, the Gemini CLI,
  Copilot and OpenClaw. A client that follows the shared convention finds the
  skill in this repository without a client-specific install. Note that
  `foremerge setup` still writes only the three client-specific locations
  (`.claude`, `.codex`, `.cursor`); it does not yet install the portable one
  into your repository.
- A Claude Code plugin under `plugins/foremerge/`, bundling the skill and the
  MCP server so both arrive from one `/plugin install` instead of a separate
  skill copy and MCP registration. The plugin does not install the binary;
  `cargo install --locked foremerge` and `foremerge init` remain prerequisites.
- `.claude-plugin/marketplace.json`, the catalogue that makes the plugin
  installable by name. A plugin directory on its own is not discoverable:
  Claude Code resolves `/plugin install <plugin>@<marketplace>` through a
  marketplace, which must live at the repository root. Installing is
  `/plugin marketplace add naw103/foremerge` followed by
  `/plugin install foremerge@foremerge`.
- `llms-install.md`, setup instructions addressed to an AI assistant rather
  than a human. It states the two things an agent gets wrong unaided: that
  `foremerge init` is the operator's decision and must be asked for, and that
  acceptance needs a human-configured named check.
- `tests/skill_parity.rs` fails if any copy of the skill drifts from the
  canonical `.codex` one, if the plugin's MCP registration diverges from the
  repository's, if the marketplace entry stops pointing at the plugin
  directory, or if the plugin manifest version falls behind the crate.

### Changed

- The repository-resolving MCP server no longer creates coordination state
  before an operator runs `foremerge init`, so an installed plugin starting its
  MCP server does not opt a repository into coordination. The server still
  starts: it reports `NOT_INITIALIZED` in its `initialize` instructions and
  from every tool call, the way it reports any ledger it cannot open, so the
  agent is told Foremerge is inactive here rather than losing the server
  silently. Callers that pass an explicit `--database` keep the existing
  standalone mode.

  **Migration.** Before this release, starting the MCP server in a repository
  with no ledger created one. If you relied on that, run `foremerge init` once
  per repository. Until you do, agents in that repository are uncoordinated and
  now say so.
- The README carries a `### Links` section naming the website, the crate, and
  the MCP registry name. The registry's ownership check reads the rendered
  crates.io README, so the name has to be visible text rather than a comment.

### Fixed

- `foremerge mcp` no longer exits when it cannot open the coordination ledger.
  A client that loses its server reports only a closed connection (Claude Code
  shows `foremerge (CONNECTION_CLOSED)`), the tools never appear, and agents
  carry on without coordination and without saying so. A ledger migrated by a
  newer build, which older builds refuse with `UNSUPPORTED_SCHEMA`, went
  unnoticed that way for days. The server now completes the handshake and
  keeps `tools/list` working, puts the error code, message, and a remedy in the
  `initialize` instructions, and answers every tool call with an `isError`
  result whose `structuredContent` carries the same `code` and `message`. Both
  tell the agent to report the problem and leave the ledger and the client
  configuration to the user. The error is still written to stderr.
- A ledger that exists but cannot be inspected, a permission denial above all,
  made `foremerge mcp` exit before the handshake, the one failure this release
  set out to remove, and made `foremerge doctor` report `NOT_INITIALIZED` and
  offer `foremerge init`, which is refused with the same error. Only an absent
  path is `NOT_INITIALIZED` now; anything else is served through the same
  degraded path with its own message, and doctor names the condition instead of
  offering `init`.
- `work claim` refused a scope whose key ends in an operation even when another
  intent had declared exactly that name, while `work query` allowed it. Two
  agents touching one scope is what a claim exists to surface, so the second
  one was refused, with an error stating that no intent declared the name, at
  the moment the overlap warning should have fired. Both now accept any key the
  ledger can show was declared.
- `foremerge doctor` reported a ledger newer than the running build as healthy.
  It opens the store read-only and never migrates, so it skipped the schema
  check every other command applies. It now reports `database_ok: false` with a
  `database_error` code and message, and is not `ready`. Its next step for a
  ledger that exists but cannot be used is no longer `foremerge init`, which
  would be refused: it names the upgrade for `UNSUPPORTED_SCHEMA` and the error
  to resolve otherwise.

- `work claim` and `work query` reject a scope whose key ends in an operation,
  such as `symbol:PaymentService=replace`, with `INVALID_INPUT`. So do the
  `claim_work` and `query_work` MCP tools, `POST /v1/claims` and
  `GET /v1/work`. `KIND:KEY=OPERATION` is the form `intent publish` and
  `conflicts check` take, and an agent repeating it on a claim used to claim a
  key literally named `PaymentService=replace`, which never overlapped
  `symbol:PaymentService`, so the overlap warning was silently missed. The error
  names the scope to claim instead. Only an exact operation name after the last
  `=` is refused, and only when no intent declares a scope by that literal
  name, so keys such as `config:FEATURE=on`, `api:GET /search?q=x` and a
  genuinely declared `config:MERGE_MODE=replace` claim as before. Claims
  already stored under such a key are left in place and lapse with their lease.
  `--help` for both commands now documents the plain `KIND:KEY` form.
- `--help` for `intent publish --scope` and `conflicts check --scope` now
  documents the `KIND:KEY=OPERATION` form, the twelve kinds and the seven
  operations the parser accepts, and that only a declared operation can produce
  a HIGH finding: an omitted one is inferred and capped below HIGH. A test
  holds that text to the parser.

## [0.4.0] - 2026-08-26

### Changed

- **Breaking.** An intent now declares what it does to each scope. `scopes`
  entries carry an `operation`: `add`, `extend` or `modify`, which preserve
  what other work depends on, or `replace`, `remove`, `rename` or `migrate`,
  which do not. The operation sits on the scope rather than the intent because
  an intent routinely replaces one thing while adding another. Conflict
  detection is then a comparison of two declared operations on one declared
  scope, which is a fact rather than a reading of the summary.

  Detection previously recovered the operation from prose by keyword. That
  cannot work, and the probe added alongside this change measured how badly:
  nine of ten genuine replace-versus-extend conflicts went unreported because
  their phrasing fell outside a 26-word vocabulary, while every one of nine
  compatible pairs raised a HIGH by containing a destructive word somewhere in
  the sentence. "Delete the flaky ThumbnailCache benchmark test" was read as
  destroying `ThumbnailCache`. Widening the vocabulary only moves the boundary,
  and detection needs a known verb on both sides, so coverage was the product
  of two incomplete lists. The agent already knows which operation it means, so
  it now says so. The same ten phrasings all reach the same verdict.

  Migration: MCP and HTTP callers add `"operation"` to each scope object. CLI
  callers write `--scope symbol:PaymentService=replace`. Omitting it at the CLI
  still works, and infers the operation from the summary, but an inferred
  operation never asserts.

- Conflict kinds renamed to match what they describe: `replace_vs_extend` is
  now `destructive_vs_additive`, `divergent_replacement` is
  `divergent_rewrite`, and `shared_semantic_scope` is `shared_contract`.

- Foremerge now distinguishes what it asserts from what it merely surfaces.
  A finding is asserted only when both sides declared an operation on the same
  canonical scope. A fuzzy scope match, or an operation inferred from prose, is
  capped below HIGH and offered as a candidate instead, because the ambiguity
  that had to be resolved to produce it is the ambiguity that cannot be
  resolved reliably. Every finding carries `asserted` in its evidence.

### Added

- Registering an agent now reports when an ACTIVE agent of the same name is
  already registered for the same worktree. Registration deliberately stays
  insert-always, because two genuinely separate processes may share a name and
  silently reusing a record could attach one process to work another still
  owns. What it should not do is hide the duplicate: a dogfood run produced 11
  agent records for 9 logical roles with nothing said about it. The response
  gains a `warnings` entry naming the existing agent and pointing at
  `foremerge work adopt`. Agent fields stay at the top level of the response,
  so callers reading `data.id` are unaffected.

- Test wait bounds scale with `FOREMERGE_TEST_TIMEOUT_SCALE`. Three validation
  tests raced a fixed ten-second deadline and failed on a loaded machine while
  the code was correct, which costs a debugging cycle every time because the
  first hypothesis is always a regression. The bounds are now generous by
  default and raisable, and the failure messages name the variable.
- `publish_intent` returns `related_work` alongside `conflicts`: each other
  active intent that touches this one, with its agent, status, and every
  overlapping scope showing both declared operations and how they interact.
  Foremerge states what overlaps; whether that is a conflict, a duplicate or a
  dependency is a judgement about intent, and the agent doing the work is
  better placed to make it than any rule in the detector.
- `record_assessment` stores that judgement: a verdict of `conflicts`,
  `compatible`, `duplicate` or `depends_on`, a rationale, and the action taken.
  It is available as an MCP tool, as `POST /v1/assessments`, and as
  `foremerge assess record`. `GET /v1/intents/{id}/assessments` and
  `foremerge assess list` read them back. This is better provenance than a
  similarity score, and it is the measurement that matters: whether agents
  engage with what they are shown.
- `tests/paraphrase_probe.rs` runs the same ten pairs through both paths and
  fails the build if a declared verdict ever depends on wording, if compatible
  work reaches HIGH, or if an inferred operation asserts.
- `tests/full_flow_probe.rs` reports everything two agents exchange across
  register, publish, claim and assess, rather than the output of a single
  detector call.


- `foremerge work adopt` transfers an intent whose agent has stopped. An agent
  that died mid-task previously left its intent owned forever by an agent that
  would never return, so the work could only be duplicated. Adoption requires
  the same three things `status` requires before it calls an intent stranded: an
  eligible lifecycle state, no live claim, and an owner that has actually fallen
  silent. No live claim is not on its own evidence that the owner stopped, since
  a freshly published intent has never held one, so checking the owner's silence
  is what stops a handover from racing an agent that is merely busy. The
  handover records the previous owner and a reason.
- `foremerge checks policy <strict|advisory>` sets what acceptance requires when
  Foremerge verified nothing itself. Strict, the default and the previous
  behaviour, accepts only verified work. Advisory accepts work with nothing to
  verify, recorded as `UNVERIFIED` with a reason. A check that ran and *failed*
  is never cleared by policy, because a failure is evidence of breakage rather
  than an absence of evidence.
- `foremerge changeset accept --allow-unverified --override-reason` is the
  operator equivalent, available regardless of policy. Agents cannot reach it
  over MCP, which rejects both overrides; the CLI and the HTTP API are the
  operator surfaces and accept them.
- `foremerge checks verify-symbols true` warns when a published `symbol:` scope
  names something that appears nowhere in the worktree. Off by default, and
  always a warning, because a scope may legitimately name something the agent is
  about to create.
- `foremerge doctor` reports whether the registered checks can actually run
  here, and warns when none are registered under a strict policy.

- `fmg` is a short name for the `foremerge` command. It is the same binary
  installed under a second name, so `fmg status` and `foremerge status` are
  identical, and usage and error text name whichever one you ran. The release
  archives and `cargo install` provide both. The name was chosen after checking
  that nothing else installs a binary called `fmg`; `fm` was rejected because a
  Go terminal file manager already claims it.

- `foremerge mcp` explains itself when it is run in a terminal. It is a stdio
  protocol server, so a person who runs it sees an apparently idle process, and
  typing a tool name such as `list_agents` returns only a parse error. It now
  prints guidance to stderr on startup, and answers a bare tool name with the
  equivalent JSON-RPC line. Both are suppressed when stdin is a pipe, so client
  sessions are byte for byte unchanged.
- `tests/paraphrase_probe.rs`, an adversarial gate over the intent detector. It
  restates one genuine conflict in ten phrasings while holding the declared
  scopes identical, so every miss is a paraphrase failure, and pairs genuinely
  compatible work with destructive keywords on a shared scope, so every HIGH is
  a false alarm. The build fails if compatible work ever raises a HIGH again or
  if paraphrase coverage falls below its recorded floor. Per
  `docs/benchmark-plan.md`, raising that floor by tuning the vocabulary against
  this file does not count as an improvement; held-back phrasings do.
- `tests/full_flow_probe.rs`, which reports every warning two agents actually
  receive across register, publish, and claim, rather than the output of a
  single detector call.

### Fixed

- Symbol scopes are normalized to `container::member`, discarding namespace,
  module and path prefixes, so `App\Services\Report::render` and
  `Report::render` are one scope. Agents describe the same method differently
  and previously never collided at all, which silently defeated overlap
  detection for the case it exists to catch. The deliberate cost is that two
  same-named classes in different namespaces now share a scope and can warn
  about each other: for an advisory system a spurious warning is cheap and a
  missed collision is the failure that matters. Other scope kinds keep their key
  verbatim, because a path or a route is already unambiguous.
- An agent may claim while its intent is `IN_PROGRESS`, which is how a long task
  renews its lease. Previously there was no renew and no re-claim, so work that
  outlasted its lease lost its claims with no way to hold them and no signal
  that it had happened. Re-claiming a scope the intent already holds now extends
  that claim in place instead of stacking a second row for the same scope.
- Acceptance can record that nothing was verified. A repository with no test
  suite could not complete the lifecycle at all, and the only way through was to
  validate a no-op command such as `true`, which wrote a passing validation into
  the append-only, hash-chained log for work that nothing had checked. The gate
  exists so an agent's assertion is never mistaken for evidence, and its only
  workaround was to fabricate evidence. ChangeSets now carry the honest outcome
  (`VERIFIED`, `FAILED` or `UNVERIFIED`) and the reason, on the record and in
  the acceptance event.
- `foremerge status` no longer counts silent agents as active. Registration
  status never expired, so a fleet that died hours earlier still reported as
  fully working; agents unseen for over two hours are now shown as silent and
  excluded from the active count. Claims already expired correctly.
- A destructive verb anywhere in an intent summary no longer implies that the
  destruction applies to a shared semantic scope. The detector previously read
  "Delete the flaky ThumbnailCache benchmark test" as a removal of
  `ThumbnailCache` itself, and paired it with any additive intent on the same
  scope to raise a HIGH replace-versus-extend conflict. The explanation it
  produced was false, and a false HIGH is worse than silence: severity is the
  signal an agent uses to decide what to stop for, so crying wolf at the top
  severity trains agents to ignore it. Two structural checks now gate that
  finding. The verb must not govern only a peripheral artefact, because
  deleting a test, retiring a feature flag, or dropping a debug counter does
  not change the contract of the component it is named after. The scope must
  also be the object of the verb rather than a modifier inside it, because
  "Move the ThumbnailCache eviction loop into a background task" moves the
  loop, not the cache. When either check trips, the pair is still reported, at
  MEDIUM, as a shared semantic scope. Nothing goes unreported; the detector
  simply stops asserting an incompatibility it cannot support.
- Widened the operation vocabulary so that common phrasings of the same
  conflict are classified rather than ignored. Detection requires a known verb
  on both sides, so coverage was the product of two incomplete word lists and a
  single unfamiliar word on either side silenced the pair entirely. This is a
  bounded improvement and not a general solution: a fixed vocabulary cannot
  cover English, and the remaining misses are words that have not been added
  yet rather than a different class of problem. Deciding whether intent
  classification should stay lexical is tracked separately.

### Migration

Opening a store with this release migrates it to database schema 9. Two things
change that an earlier build wrote differently.

Conflict scope identities are recomputed under the rule this build uses and
rows that now share one identity are folded together, carrying their
detections, coordination messages and graph projection onto the survivor. This
repair also runs for stores an affected build already migrated, because that
build filled only blank identities and left stale ones in place.

Intent scope uniqueness moves off the canonical alias and onto the precise
scope, so an intent may declare two symbols whose names differ only by
namespace. `intent_scopes` is rebuilt from `intents.scopes_json`, which is the
source of truth and is untouched, and the alias remains a non-unique search
index. Scopes an older build dropped as alias collisions reappear.

An older Foremerge build will refuse to open a schema 9 store rather than
migrate it backwards, so upgrade every agent on a shared repository together.

Earlier schema notes from this release follow.

Opening a store with an earlier build of this release migrated it to database
schema 6. The `intent_scopes` projection gained `operation` and
`operation_inferred` columns
and an `assessments` table is created. Intents written by an older build
recorded only the scope, so their operation is recovered from the summary and
marked inferred, which is the strongest claim the stored data supports. An
older Foremerge build will refuse to open a schema 6 store rather than migrate
it backwards.


Opening a store with this release migrates it to database schema 5. Symbol
scopes are now normalized, so every canonical form stored under an older schema
is recomputed: the scope projection is rebuilt from `intents.scopes_json`, which
is the source of truth and is untouched, and claims are recomputed in place.
Where normalization makes two live claims on one intent share a scope, the
longest-lived is kept and the others are released. An older Foremerge build will
refuse to open a schema 5 store rather than migrate it backwards.


- Conflict identities written before the scope canonicalization change are
  recomputed on upgrade. The earlier backfill filled only blank identities, so
  a store carrying identities from an older rule kept them; the conflict upsert
  then missed those rows and collided with the legacy uniqueness constraint,
  surfacing a SQLite error where an advisory warning belongs. Conflicts that now
  share one identity are folded into a single row, carrying their detections,
  coordination messages, and graph projection with them, and the survivor keeps
  the least settled status so an open conflict is never hidden behind a
  resolved twin.

  Migration: schema 9. Stores already upgraded by an affected build are
  repaired on open, so no manual step is needed. An older binary will refuse to
  open a schema 9 store, so upgrade every agent on a shared repository together.

- An intent may declare two symbols whose names differ only by namespace, such
  as `App\Billing\Report::render` and `App\Admin\Report::render`. Scope
  uniqueness keyed on the canonical alias, which discards the namespace, so
  publication failed outright with a primary-key error and the reprojection
  quietly dropped the second scope. Uniqueness now keys on the precise scope
  and the alias remains a non-unique search index, so differently qualified
  names still find each other.

- Same-named symbols in different namespaces no longer assert a HIGH conflict.
  The reduced scope name is a search alias, and an overlap found only through it
  is capped below HIGH and offered as a candidate; an asserted finding now
  requires the full name to match. Unrelated code no longer blocks acceptance.

- Adoption establishes that the previous owner actually stopped. It checked
  only for live claims, which a freshly published intent has never had, so a
  handover could race an agent between publishing and claiming. It now requires
  the owner to have fallen silent, and a successful handover touches the
  adopter, advances the intent, and refreshes the graph, so rescued work does
  not immediately read as stranded again under its new owner.

- `last_seen_at` advances when an agent acts. It was written only at
  registration, so every agent read as stale once the staleness window elapsed
  regardless of activity, which made both the status report and the adoption
  gate unreliable.

- Setup no longer overwrites a skill file it did not write. An unstamped file is
  now recognised by matching a body Foremerge actually released; anything else
  unstamped is treated as the operator's own and needs `--force`, as the README
  has always promised.

- A `git grep` that fails to run is no longer read as a missing symbol. Exit 128
  was indistinguishable from the exit 1 that means a clean no-match, so a broken
  search could manufacture the very warning its own contract said it never
  could.

- `foremerge doctor` separates infrastructure readiness from acceptance
  readiness. A healthy installation under a strict policy with no runnable check
  can never accept a ChangeSet, and reporting only `ready` made that look fine;
  the report now also carries `acceptance_ready`. A malformed check registry is
  reported as unreadable rather than defaulted to an empty one, which had sent
  operators to register a check when the file they already had would not parse.

- One scope named twice in a request is folded before storage. Two spellings
  of one symbol reach the same identity, so publishing both surfaced a raw
  SQLite primary-key violation, and claiming both recorded one claim while
  reporting it twice. Entries that agree are collapsed; entries that declare
  different operations on one scope are refused as `INVALID_INPUT`, because
  only the caller knows which was meant.

- A folded conflict's detections carry the survivor's id in their graph payload
  as well as in the row and the edge. The payload kept naming the conflict that
  was folded away, so the graph told two stories about one observation.

- Upgrading no longer drops a live claim. The schema 5 recompute released
  claims that had collapsed onto one scope, keyed on the canonical alias, so
  two same-named symbols in different namespaces looked like duplicates and one
  of them was released. It keys on the precise scope now.

- Renewing a claim with an equivalent spelling updates the stored scope.
  Renewal folds separator and case spellings together, so the stored row kept
  the original spelling while the response and the graph carried the new one.

- One overlapping intent is reported once. The alias is deliberately
  non-unique, so an intent holding several claims that share it was returned
  once per row and the same overlap was persisted and warned about repeatedly.

- Folding a conflict repoints its detections in the graph as well as in the
  table. Their `OCCURRENCE_OF` edges were deleted instead, leaving every
  observation from the folded conflict floating with nothing to occur on.
  Detection nodes whose row is gone are swept, and a missing edge is restored.

- Claims are renewed by their precise scope. Renewal matched on the canonical
  alias, so claiming two symbols whose names differ only by namespace renewed
  the first instead of recording the second: the response carried two claims
  sharing one id, the table kept only the first scope, and the graph showed
  only the second. The alias remains the advisory cross-intent overlap index.

- The conflict graph is reconciled with the conflicts table on upgrade,
  independently of whether anything is folded. A store an earlier build had
  already folded kept a node for the deleted conflict and a survivor whose
  projected status had drifted from its row, and a repair that ran only while
  folding would not have reached it.

- `foremerge doctor` no longer reports `acceptance_ready` outside a repository.
  It defaulted to true when there was no diagnosis to consult, so a directory
  with no store and no repository reported that it was ready to accept work.

- MCP refuses `allow_unverified` by name. The field was absent from the tool's
  request type, so serde discarded it and the acceptance proceeded normally
  while the tool description and the documentation both promised a refusal.

- A Codex registration whose `--cwd` carries no value is diagnosed as malformed
  rather than current. Codex refuses to start it, so reporting it as the
  portable form called a broken registration healthy.

## [0.3.1] - 2026-08-24

Opening a store with this release migrates it to database schema 4. The upgrade
is automatic and one way: it repairs the duplicate detection rows that earlier
schemas could write, completes any partially written scope projection, and
stamps the new version. Schema 4 sweeps stores stamped 1, 2, or 3, because an
interrupted upgrade could leave duplicates behind any of them. Observations that
genuinely differ are preserved. An older Foremerge build will refuse to open a
schema 4 store rather than migrate it backwards.

### Added

- The release workflow refuses a tag that disagrees with the crate version, and
  publication requires an approval in the protected `release` environment.

### Fixed

- Validation now refuses to start when excluded generated files are already
  present. Exclusions exist so a check may create such files without
  invalidating its own fingerprint; a file that exists beforehand is different,
  because the command may consume it, and a pass could then depend on content
  absent from the candidate commit and uncovered by the fingerprint. Requiring a
  clean start means every excluded path seen afterwards was produced by that
  run. Migration: delete generated artifacts between validations.
- Acceptance now enforces the documented requirement that excluded generated
  files be removed first. Excluded paths are deliberately outside the
  fingerprint, so they never made the worktree dirty and `ensure_clean` let a
  candidate through while they were still present. That allowed a ChangeSet to
  be accepted whose validation may have depended on content absent from the
  accepted commit, which is exactly what the fingerprint exists to prevent.
  Removing the files cannot invalidate the ChangeSet, because their presence
  and content were excluded from the fingerprint to begin with.
- Migration now runs in a single immediate transaction. An interrupted upgrade
  previously left the `intent_scopes` projection partially written, and the
  per-intent skip guard then treated the partial intent as done forever, so the
  intent silently disappeared from scope queries with no error. The migration is
  now all or nothing, and the upgrade reprojects every intent once to repair
  stores already damaged this way.
- One-time backfills are gated on the stored schema version instead of running
  on every `Store::open`. Schema 2 re-ran them on every process start, which
  minted a duplicate synthesized detection for every conflict that already had a
  native one: two immutable observations for a single detection, and an
  occurrence table that disagreed with the event log. The upgrade removes those
  duplicates on first open, keeping genuine legacy rows where they are a
  conflict's only observation. Gating also removes a full rescan of `intents`,
  `conflicts`, and `validations` from every CLI invocation.
- The `validations` projection is append-only. It is the table acceptance
  actually reads, and it was the only one of the four record tables with no
  guard, so a rewritten or replaced row could turn a failing gate into a passing
  one while the audit tables looked untouched.
- Reusing the id of an existing `validation_attempts` or `conflict_detections`
  row is rejected by the schema itself. `INSERT OR REPLACE` deletes the
  conflicting row first, and that delete only fires the append-only trigger when
  `recursive_triggers` is on, which is a per-connection setting that any other
  SQLite client can ignore. `PRAGMA recursive_triggers` is now enabled as
  defense in depth rather than as the guarantee.
- The schema version is parsed strictly and a store newer than the running build
  is refused with `UNSUPPORTED_SCHEMA` instead of being migrated backwards and
  restamped. A malformed value is reported as `CORRUPT_STORE` rather than
  silently reading as zero, which would have rerun every one-time backfill.
- The duplicate repair removes only a byte-identical duplicate observation. An
  earlier condition deleted any synthesized row whenever a native one existed
  for the same conflict, which destroyed a genuine earlier observation that a
  later redetection happened to follow.
- The event log rejects `INSERT OR REPLACE`. It had guards against `UPDATE` and
  `DELETE`, but a replace deletes the conflicting row first, and that delete
  only fires the guard when `recursive_triggers` is on, which is a
  per-connection setting any other SQLite client can ignore. Unlike the other
  record tables, `events` has three unique keys, so the guard checks `seq`,
  `event_id`, and `event_hash`.
- The duplicate repair now sweeps every store below the current schema rather
  than only those stamped with the schema that introduced the duplicates. That
  earlier migration was not transactional, so an upgrade interrupted between the
  backfill and the version stamp left duplicates behind an older stamp, and a
  repair keyed to one exact stamp could restamp such a store with its duplicates
  intact.
- The documented daemon shutdown grace is now a process-exit bound. The daemon
  builds and owns its Tokio runtime, so when the 30 second HTTP grace expires it
  abandons the remaining requests (terminating the validation subprocess trees
  it started), waits at most 5 further seconds for blocking work that cannot be
  cancelled, and then exits: 0 after a clean drain, 1 when the bound had to be
  enforced. Previously the runtime was dropped at the end of `main`, which
  blocked forever on an uncancellable blocking task such as a wedged `git`
  child, leaving the daemon alive and swallowing later signals. Documentation
  now also states what still survives the forced exit: a child process started
  outside a validation guard is not killed, and signals sent during the drain
  are ignored.

## [0.3.0] - 2026-08-22

### Added

- `foremerge status`: one human-first screen answering "what are my agents
  doing right now" with active agents, intents grouped by lifecycle status,
  unexpired claims with their scopes, OPEN or COORDINATING conflicts naming
  both parties and both sides' scopes, and ChangeSets grouped by status with
  ids for the non-terminal ones. The default output is readable aligned plain
  text; `--json` returns the typed report in the standard envelope. The whole
  report is read in one transaction, so its sections describe one consistent
  moment.
- Immutable `validation_attempts` retain every completed command with explicit
  authoritative/stale state, expected and observed fingerprints, bounded
  output, changed-path diagnostics, excluded paths, and policy digest.
- Stable conflict lifecycle identities now have immutable detection occurrences,
  `conflict.redetected` events, and `previously_settled` responses.
- Operator-only `validation-exclusions show|set` with exact/prefix untracked
  rules, normalized digest binding, atomic private storage, and ADR 0001. MCP
  intentionally has no policy-mutation tool.
- Authenticated paged event-chain audit over a separate read-only connection,
  exposed through HTTP and `events audit`.
- Read parity across HTTP and MCP for agent list, intent show, ChangeSet show,
  and the consistent status report, bringing the MCP surface to 17 tools.
- An executable five-scenario correctness corpus and an optimized query-work
  microbenchmark harness with JSON output.
- macOS and Windows CI/release test gates, including platform-specific
  validation-timeout cleanup coverage.

### Changed

- Breaking HTTP observability change: `/healthz` now reports process liveness
  only and performs no database or Git work. Use public `/readyz` for bounded
  non-waiting readiness and authenticated `/v1/audit/event-chain` for integrity
  audit. Migration: monitoring that consumed health counts or `event_chain_ok`
  must move to the typed read/audit routes.
- Breaking diagnostic change: `foremerge doctor` is strictly read-only. It no
  longer initializes or migrates a missing database and instead returns
  `database_ok: false` with `foremerge init` as the next step.
- HTTP and MCP dispatch synchronous SQLite/Git service operations through
  Tokio's blocking pool. SIGINT/SIGTERM drain in-flight HTTP requests for at
  most 30 seconds and terminate remaining validation process trees.
- Work queries use dynamic indexed SQL, a normalized `intent_scopes`
  projection, SQL-side limits, cached statements, and one reverse-dependency
  scan per request.
- Validation captures the final Git snapshot before opening its short write
  transaction, then rechecks current revision and lifecycle state atomically.
- Symbol inference provenance reports when the 4 MiB diff capture was
  truncated, with captured and total byte counts.

### Fixed

- A passing check that generated an untracked artifact no longer disappears:
  the stale attempt is queryable and names the path while remaining unable to
  satisfy acceptance.
- Redetecting a resolved, overridden, or dismissed conflict no longer rewrites
  its original evidence or silently reopens it.
- Full event-chain verification no longer holds the coordinator's shared mutex
  or runs through the unauthenticated liveness route.

### Migration

- Opening a tagged 0.1/0.2 database creates and backfills
  `validation_attempts`, `conflict_detections`, and `intent_scopes`, plus the
  order/filter indexes used by the 0.3 query path. Existing authoritative
  validations and conflicts become legacy immutable observations.

## [0.2.0] - 2026-08-21

### Added

- Native Foremerge skills and MCP setup for Codex, Claude Code, and Cursor.
- Safe `foremerge setup codex|claude|cursor|all` installation with explicit
  `--force` replacement and `doctor --client` diagnostics.
- Repository-scoped trusted checks configured through `foremerge checks`.
- Complete 13-tool MCP lifecycle, including start, resolution, named
  verification, acceptance, discard, and integration-commit recording.
- Read commands `foremerge intent show <ID>` and `foremerge agent list`.
- `--base-ref` on `changeset publish`; the diff base defaults to the candidate
  commit's first parent and provenance records a real diff hash and the base
  resolution mode.
- `work start` and `changeset publish` responses report `open_conflicts` for
  the intent, so an earlier publisher learns about conflicts created by later
  publishes.
- `coordinate inbox` accepts `--agent` alongside the positional agent id.

### Changed

- Breaking: `work discard` (CLI, HTTP, and MCP) now rejects an empty reason.
  Migration: pass a non-empty `--reason`/`reason` value.
- Over MCP, `accept_changeset` no longer accepts HIGH-conflict overrides
  (overrides are CLI operator actions) and `resolve_conflict` is limited to
  agents that are parties to the conflict.
- The trusted-check registry requires a real Git repository and is resolved
  from the bound repository, never from the MCP server's process working
  directory or a `.foremerge` fallback directory.
- ChangeSet `base_ref` records the diff base instead of repeating the
  candidate ref.
- `conflicts check --intent` rejects values shaped like intent ids and points
  the caller at `--intent-id`.

### Fixed

- Conflict explanations no longer extract sentence-starting English words as
  subjects (previously producing text like "will migrate `No`"); suggestions
  are scope-kind aware (migration ordering for schema/migration/config scopes,
  coordination-first wording for duplicate work), and conflict evidence names
  the overlapping scope from both sides.
- `setup --force` can repair a stale Foremerge MCP entry, and stale entries
  are no longer reported as configured by setup or `doctor`.
- Codex MCP registration is treated as user-global configuration: setting up a
  second repository now produces an explicit error, or a disclosed repoint
  with `--force`, instead of a false "configured" report or a silent hijack.
- `setup all` attempts every requested client and reports each result instead
  of aborting on the first failure.
- MCP config merges preserve the order of unrelated entries, dangling
  symlinks are refused, and client probes are time- and output-bounded.

## [0.1.0] - 2026-08-20

### Added

- Initial Rust crate and `foremerge` binary package metadata.
- Typed coordination models for agents, intents, semantic claims, conflicts,
  ChangeSets, validation, decisions, messages, and hash-chained events.
- Apache-2.0 licensing, contribution and security policies, CI, release checks,
  limitations, roadmap, and a reproducible benchmark specification.

[Unreleased]: https://github.com/naw103/foremerge/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/naw103/foremerge/compare/v0.7.0...v1.0.0
[0.7.0]: https://github.com/naw103/foremerge/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/naw103/foremerge/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/naw103/foremerge/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/naw103/foremerge/compare/v0.4.3...v0.5.0
[0.4.3]: https://github.com/naw103/foremerge/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/naw103/foremerge/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/naw103/foremerge/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/naw103/foremerge/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/naw103/foremerge/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/naw103/foremerge/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/naw103/foremerge/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/naw103/foremerge/releases/tag/v0.1.0
