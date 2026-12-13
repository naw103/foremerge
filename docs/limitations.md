# Limitations and trust model

Foremerge is local coordination software. It makes concurrent agent work
more visible; it does not make untrusted code, commands, agents, or repositories
safe. This document is intentionally direct about the boundary.

## Conflict detection is advisory

Intent and duplicate detection use deterministic semantic scopes and textual
signals. They can miss incompatible plans, especially when agents use different
names for the same concept, and they can warn on work that is actually compatible.
A warning is evidence to coordinate, not a proof that either task is wrong.

Foremerge does not currently provide whole-program semantic analysis. Manual
scopes remain important for APIs, database schemas, configuration, infrastructure,
migrations, tests, and environment variables. Human review and tests remain
authoritative.

Conflict detection also runs when the *later* intent publishes, and there are
no push notifications: an earlier publisher's own publish response
legitimately reported no conflicts. `start_work` and `publish_changeset`
responses include an `open_conflicts` snapshot, but between those boundaries
an agent only learns of new conflicts by re-running `check_conflicts` (or
reading its inbox). Treat an empty conflicts array as "none known yet", not
"none will exist".

## Claims are not locks

Two agents may claim the same scope. Foremerge records the overlap and returns an
advisory warning so the agents can coordinate. It does not serialize work or
prevent an agent from continuing. Lease expiry reduces stale ownership but does
not prove that an agent stopped changing code.

## Local mode is not distributed consensus

The SQLite database is designed for coordination through a local daemon and for
visibility across worktrees belonging to the same Git repository. It does not
replicate across machines, resolve network partitions, or provide multi-host
consensus. Do not put the database on an ad hoc network filesystem and infer
distributed safety from SQLite locking.

The event hash chain makes accidental changes and simple tampering detectable. It
does not make the log immutable against a local user who can replace the database
and recompute the chain.

## Git remains responsible for code history

Foremerge records coordination state and Git refs; Git owns commits, branches,
merges, and repository durability. Accepting a ChangeSet is not the same as
merging, cherry-picking, pushing, or satisfying a hosting provider's protection
rules. Operators must use normal Git review and integration workflows.

The integration commit recorded by `record_commit` is caller-attested. Foremerge
verifies that the recorded commit contains the pinned accepted commit, in its
ancestry or, after a squash or rebase merge, by content, and that some branch or
tag other than the work's own holds it; it does not verify that integration
actually reached any particular branch or remote. Content cannot
tell where a change came from, so a commit that makes exactly the candidate's
changes by another route is accepted as its landing. Because ancestry is reflexive, a fast-forward integration
legitimately records `integration_commit == accepted_commit`, and a dishonest or
confused caller can record a commit that never landed anywhere. Treat the
recorded integration commit as provenance to audit against Git hosting state,
not as proof of landing. The same holds for the `Foremerge-Intent` trailers
`record_commit` reads from that commit, which the opt-in commit hook writes:
anyone writing a commit message can add one, so they are provenance, not
attestation.

Local coordination data stored under Git's common directory is not included in a
normal clone or push. Until export/import or Git-hosted provenance support lands,
back up that state separately if its history matters beyond the machine.

## Validation commands are trusted code

Validation runs with the same operating-system permissions as Foremerge. There
is no command sandbox, container boundary, resource governor, or guarantee that a
test is hermetic. Only run commands from agents and repositories you trust.
Passing Foremerge-executed validation is a gate; agent-reported tests are
provenance only. A passing command is not proof that the chosen validation was
complete or that the software has no defects.

`authoritative` has a precise and limited meaning: the worktree fingerprint was
identical immediately before and immediately after the command, and the
ChangeSet revision and lifecycle state did not change while it ran. It does not
assert that the command observed the fingerprinted tree. A command that mutates
tracked files, tests the mutated tree, and restores it before exiting leaves the
fingerprint unchanged and is recorded as authoritative. Foremerge samples the
endpoints; it does not watch the tree during the run, and it does not sandbox
the command. Named checks over MCP and the HTTP API narrow this because a
caller chooses only which registered check runs, never its argument vector; a
caller using the CLI supplies the command directly and is trusted accordingly.

Every completed command is retained as local audit data even when its result is
stale and non-authoritative. Validation stdout/stderr can contain secrets.
Digest-bound exclusions can hide only explicitly listed untracked generated
paths from fingerprints; they are an operator trust decision, not a sandbox,
and the files must still be removed before acceptance. MCP cannot modify them.

## Agent identity is self-asserted

MCP and local API callers identify themselves with an `agent_id` they supply;
no transport authenticates that the caller is the agent it names. Guards keyed
on the caller's identity, such as the MCP `resolve_conflict` party
restriction, therefore raise the bar against accidental cross-agent actions
by an honest but confused client, not against a client that deliberately
presents another agent's id. Anyone who can reach the local daemon or spawn
the MCP server can act as any registered agent; these checks are not an
authorization boundary. See `SECURITY.md`.

## Provenance is only as accurate as its inputs

Agent identity, model, prompt, decisions, summaries, dependencies, and test
evidence may be supplied by the agent. Foremerge preserves these records but
cannot independently prove every statement. Git refs, process exit status, event
ordering, and database integrity checks are stronger evidence than prose.

Prompts, command output, decisions, and intent summaries may contain secrets or
proprietary source. The local state is not automatically redacted. Inspect and
sanitize it before sharing benchmark data or exports.

## Scope conformance is reported, not enforced

An intent's scopes are what its agent declared before the work existed, and
nothing stops the work from changing more or less than that. `publish_changeset`
compares the two for `file:` scopes and records the result as
`provenance.scope_check` (see [Scope check](protocol.md#scope-check)):
`scope_drift` names changed files
no declared `file:` scope covers, `scope_unmet` names declared `file:` scopes
nothing changed, and `empty_changeset` says the ChangeSet changed no files at
all.

These are findings, not refusals. They never block a publish and never gate
acceptance, so work that strayed outside its declared scopes can still be
validated and accepted, with its undeclared edits inside the validated
fingerprint. Someone has to read the findings and act on them.

What is still not checked:

- Symbol, API, schema, config and every other non-file scope. Mapping one to
  changed files needs a language adapter, which Foremerge does not have, so
  each is listed under `not_checked` instead. The symbol hints Foremerge infers
  from the diff are not used either: a declaration regex cannot say whether a
  change stayed inside a declared symbol.
- Anything about an intent that declares no `file:` scope. Its changed files
  are listed, but drift and unmet scopes are reported as not computed rather
  than flagging every file.
- Changes outside the measured diff. The changed files are the candidate's
  diff against the same base as `provenance.git.diff_hash`, plus uncommitted
  changes. Work spread over several commits and published without `base_ref`
  is measured against its last commit alone, so earlier commits go unseen and
  their scopes can look unmet. At a shallow clone boundary without `base_ref`
  nothing is compared.
- Glob patterns in a `file:` key, which are compared literally.

## Network exposure

Loopback is the only bind mode accepted by the CLI. Removing that guard or
embedding the API on a non-loopback listener can expose repository intent,
paths, validation output, and coordination controls; doing so requires an
explicit authentication, encryption, and network-isolation plan. MCP stdio
clients inherit the permissions of the process that launches them.

In a partial clone, Git may contact the remote you cloned from while Foremerge
reads the repository: publishing a ChangeSet, checking a landing or comparing
versions needs file contents, and Git downloads the ones your clone left out.
Set `GIT_NO_LAZY_FETCH=1` (Git 2.45 or newer) to forbid that; a command that
needs missing contents then fails instead.

## Scale and portability

Foremerge targets small, local agent teams and repository-sized event histories.
Large-scale latency, long-running retention, and hundreds of concurrent writers
have not been established until published benchmark artifacts say otherwise.
Worktree paths and Git status entries are represented in the public protocol as
UTF-8 strings; repositories that depend on non-UTF-8 filenames are not currently
supported.

CI is the authoritative platform-compatibility record. Linux runs MSRV and
stable full gates, macOS runs the complete integration suite, and Windows runs
portable library/binary tests, the executable benchmark corpus, and an explicit
validation-timeout cleanup test before binaries release. A platform absent from
CI should be treated as unverified. What a 1.x release may and may not change in
the CLI, API, MCP, and event shapes is listed under
[Compatibility](protocol.md#compatibility).

The tagged `0.1.0` schema is the first supported database boundary. SQLite files
created by untagged development snapshots before that release may need their
repository-local `foremerge` runtime directory reset; they are not an upgrade
compatibility promise. Tagged-release schema changes will carry migrations and
changelog guidance.

Migrations run only when the operator runs `foremerge ledger migrate`, which
backs the ledger up first; every other command refuses a ledger at an older
schema with `MIGRATION_REQUIRED`. They run in one transaction, and only forward.
Two things the gate does not cover. Creating a ledger is not a migration, so a
build of unreleased schema work run where there is no ledger yet writes a new
one at its own schema, which released builds then refuse. And the gate compares
schema stamps only: a build that changes tables, indexes or triggers without
raising the schema version still applies those statements to a released ledger
on open, so every schema change must raise the version.
A build refuses to open a store stamped with a schema newer than it understands
rather than migrating it backwards, so migrating while another worktree still
runs an older binary will make the older one fail closed. From 0.4.3
a build that already has the ledger open checks again on every call, so an MCP
server that was running when another build migrated the ledger stops instead of
writing to it. Upgrade every agent on a shared repository together, following
[Upgrading Foremerge](mcp-setup.md#upgrading-foremerge). Nothing makes a
migrated ledger readable by an older build again; `foremerge ledger reset` sets
it aside and starts a fresh one or restores a backup, as described in
[Recovering a ledger](mcp-setup.md#recovering-a-ledger).

## What Foremerge does not replace

- code review and architecture ownership;
- tests, static analysis, security scanning, or deployment checks;
- Git hosting permissions and protected branches;
- backups of repositories or coordination state; or
- judgment about whether a suggested abstraction is appropriate.

If a workflow needs any of those controls, keep using it alongside Foremerge.
