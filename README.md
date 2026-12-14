<h1>Foremerge</h1>

<p align="center">
  <img src="docs/assets/foremerge-readme-banner.png" alt="Foremerge: Catch intent conflicts before code conflicts" width="100%">
</p>

[![CI](https://github.com/naw103/foremerge/actions/workflows/ci.yml/badge.svg)](https://github.com/naw103/foremerge/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/foremerge.svg)](https://crates.io/crates/foremerge)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

<a href="https://www.producthunt.com/products/foremerge?embed=true&utm_source=badge-featured&utm_medium=badge&utm_campaign=badge-foremerge-github" target="_blank" rel="noopener noreferrer"><img alt="Foremerge - Catch intent conflicts before code conflicts | Product Hunt" width="250" height="54" src="https://api.producthunt.com/widgets/embed-image/v1/featured.svg?post_id=1285937&theme=light"></a>

**Catch intent conflicts before code conflicts.** Foremerge is the open-source
coordination protocol for coding agents, built above Git.

Two agents can each be correct and jointly wrong. Git catches conflicts after
your agents write code. Foremerge catches them before: each agent says what it
is about to change, and Foremerge flags the plans that clash while they are
still plans.

It is one local binary, with no daemon to run and no model of its own. It warns
and never locks. It compares only what agents declare, so it can miss a conflict
or flag work that turns out to be compatible. If you only ever run one coding
agent, you do not need it.

| [**Tell your agent to install**](#quickstart-first-conflict-in-under-five-minutes) | → | **Done** | → | **See collisions before they land** |
| :---: | :---: | :---: | :---: | :---: |
| Paste one line into Claude Code, Codex, or Cursor | | It installs Foremerge and wires itself up | | Every agent sees what the others are about to change, even in separate worktrees |

> **Status:** Foremerge `1.0.0` is the first stable release: within 1.x, its
> [public interfaces](docs/protocol.md#compatibility) gain things but do not
> break. In the project's own [benchmark](docs/benchmark-results.md), two coding
> agents working at once on colliding tasks broke 68 of 72 merges without
> coordination and 2 of 72 with Foremerge. Coordination is between agents on one
> machine; across machines it needs
> [Foremerge Cloud](docs/cloud-connector.md), a paid service.

## How it works

1. **Each agent says what it is about to touch.** Not the code, just the
   target and what it will do to it, like "I am going to replace
   `PaymentService`."
2. **Every agent reads from one shared list.** It is a small database in the
   Git directory that all your worktrees share, so every agent on your machine
   sees the same picture, whether it is Claude, Codex, or Cursor.
3. **Foremerge compares the plans right away.** When two clash, it names the two
   agents, explains why, and suggests how to split the work.

Two things it deliberately does not do. It never locks a file or stops an agent
from editing, because a single crashed agent would then stall the whole fleet.
And it never asks a model to judge conflicts, so the same inputs always produce
the same answer.

## The conflict Git cannot see yet

```text
Agent A: Replace PaymentService with StripePaymentService
Agent B: Add PayPal support to PaymentService
```

Agent A moves every caller onto the new class. Agent B adds PayPal to the old
one. They edit different files, so Git merges both without complaint, and the
PayPal work is left on a class nothing calls any more.

With Foremerge, both agents declare `symbol:PaymentService` before they write
code, one to `replace` it and the other to `extend` it. One is about to replace
what the other is about to build on, so Foremerge raises a `HIGH` finding and
suggests agreeing on a stable abstraction such as `PaymentProvider` first. The
suggestion comes from a rule you can read, and the decision stays with you and
your agents. The wording of either plan does not matter, because the operation
is declared rather than read out of the summary.

![Terminal rendering of an actual Foremerge release demo detecting the PaymentService conflict before either worktree changed](https://raw.githubusercontent.com/naw103/foremerge/main/docs/assets/foremerge-terminal-demo.png)

_Rendered from the actual conflict fields captured from a release
build of `1.0.0` in
[`examples/terminal-session.txt`](examples/terminal-session.txt). The displayed
command uses the shown `jq` filter; output is abridged for readability._

## Quickstart: first conflict in under five minutes

Once it is installed, `foremerge demo` plays the PaymentService example in a
throwaway sandbox, so you can see a finding before setting anything up.

### Let your coding agent do it

Paste this into Claude Code, Codex, or Cursor from inside the repository you
want to coordinate:

```text
Set up Foremerge in this repository so we can coordinate parallel agents.

1. Install it:      curl -fsSL https://foremerge.com/install.sh | sh
2. Initialize:      foremerge init
3. Wire this client and any others in use: foremerge setup all
4. Register the check I should be validated against, for example:
                    foremerge checks set test -- cargo test --all-targets
5. Confirm:         foremerge doctor --client all

Then read the Foremerge skill that step 3 installed for this client and follow
it from now on: publish your intent with semantic scopes before editing, claim
the scope, and check for conflicts before you start.
```

Adjust step 4 to whatever this repository's real test command is. Step 3 asks
the client to enable an MCP server, so it will prompt you before doing so. The
Codex registration is user level, but one registration serves every repository:
start Codex inside the repository you want it to coordinate.

### Or do it yourself

You need a recent Git and `jq`. Install a prebuilt, checksum-verified release
binary (macOS and Linux; the script installs to `~/.local/bin`):

```sh
curl -fsSL https://foremerge.com/install.sh | sh
```

> [!TIP]
> **Two commands, one program.** This installs `foremerge` and `fmg`, the same
> binary under a shorter name, so `fmg status` and `foremerge status` do the
> same thing. Examples below spell out `foremerge`; type whichever you prefer.

Or install from npm (macOS, Linux with glibc, Windows x64). The package
carries the same release binaries, so nothing is compiled or downloaded at
install time:

```sh
npm install -g foremerge
```

Or build from source with Rust 1.89+: `cargo install --locked --git
https://github.com/naw103/foremerge foremerge`, or `cargo install --locked
--path .` from a checkout. Windows binaries are on the
[releases page](https://github.com/naw103/foremerge/releases).

To update later, run `foremerge upgrade`. On macOS and Linux it replaces a
binary from the install script or a release archive in place, once the archive
matches the SHA-256 published beside it. A cargo or npm install gets the
command that upgrades it instead, and Windows gets the download link and steps.
It then names the agent clients to restart, says whether `foremerge setup`
needs to run again, and lists any process that still has this repository's
ledger open; `foremerge upgrade --check` reports all of that and replaces
nothing. [Upgrading Foremerge](docs/mcp-setup.md#upgrading-foremerge) explains
why each step matters. `foremerge doctor --check-updates` and
`foremerge status --check-updates` say whether a newer release exists; without
that flag, neither makes a network request.

Then, inside the repository you want to coordinate:

```sh
foremerge init
foremerge doctor
```

The installer, the release archives and `cargo install` all carry both names
from 0.4.0 onward. If something else on your PATH already answers to `fmg`, the
installer leaves it alone and says so rather than shadowing it.

Install the native skill and MCP entry for any clients used in this repository,
then define the trusted checks agents may request by name:

```sh
foremerge setup all
foremerge checks set test -- cargo test --all-targets
foremerge doctor --client all
```

Acceptance is verification-gated: Foremerge runs the check itself rather than
taking an agent's word for it. Pick a check that is fast and that would actually
catch a broken handoff, such as a build or a typecheck, rather than a full CI
suite; this gate decides whether other agents may treat the work as done, and it
does not replace CI. If this repository has nothing meaningful to verify, say so
once rather than registering a check that always passes:

```sh
foremerge checks policy advisory
```

Work accepted that way is recorded as `UNVERIFIED` with the reason, so the audit
trail never implies a check ran when none did. `foremerge doctor` reports
whether the registered checks can actually run here, which matters in agent
worktrees, because dependency directories are usually gitignored and
`git worktree add` will not create them.

Use `setup codex`, `setup claude`, or `setup cursor` for one client, and
`setup gemini`, `setup copilot`, `setup opencode`, or `setup goose` for Gemini
CLI, GitHub Copilot CLI, OpenCode, or Goose; `setup all` covers the first
three. Setup preserves unrelated configuration (including key order in project
MCP JSON). It does not edit Goose's user configuration: it prints the entry to
add.
Upgrading Foremerge refreshes its own unedited skill file in place, but a skill
file you edited, or a differing Foremerge MCP entry, is never replaced unless
you explicitly pass `--force`. `setup all` attempts every client and reports each
result, exiting nonzero if any failed. The Codex MCP registration and the Goose
extension entry are user-level and serve every repository, resolved from the
directory the client is started in; see [agent client setup](docs/agent-clients.md).

`init` creates local coordination state under the repository's Git common
directory. It does not change tracked files. The following no-worktree sessions
are enough to exercise pre-code detection; real coding agents should register
their isolated worktrees and actual model identifiers.

```sh
STRIPE_AGENT=$(
  foremerge --json agent register \
    --name stripe-agent \
    --no-worktree |
  jq -er '.data.id'
)

STRIPE_RESULT=$(
  foremerge --json intent publish \
    --agent "$STRIPE_AGENT" \
    --task "modernize-payments" \
    --summary "Replace PaymentService with StripePaymentService" \
    --scope symbol:PaymentService=replace
)
STRIPE_INTENT=$(printf '%s\n' "$STRIPE_RESULT" | jq -er '.data.intent.id')

PAYPAL_AGENT=$(
  foremerge --json agent register \
    --name paypal-agent \
    --no-worktree |
  jq -er '.data.id'
)

PAYPAL_RESULT=$(
  foremerge --json intent publish \
    --agent "$PAYPAL_AGENT" \
    --task "add-paypal" \
    --summary "Add PayPal support to PaymentService" \
    --scope symbol:PaymentService=extend
)
PAYPAL_INTENT=$(printf '%s\n' "$PAYPAL_RESULT" | jq -er '.data.intent.id')

printf '%s\n' "$PAYPAL_RESULT" |
  jq '.data.conflicts[] | {kind, severity, scope, explanation, suggestion}'

printf '%s\n' "$PAYPAL_RESULT" |
  jq '.data.related_work[] | {agent, summary, asserted, overlap}'
```

The first command prints the live finding from your local run. The second
prints `related_work`: the other agent's intent and every overlapping scope
with both declared operations. Foremerge states what overlaps; you decide what
it means and record that with `foremerge assess record`. No files need to
change first. Inspect the captured, clearly labeled transcript in
[`examples/terminal-session.txt`](examples/terminal-session.txt).

Claims add ownership context without blocking either agent:

```sh
foremerge --json work claim \
  --agent "$STRIPE_AGENT" \
  --intent "$STRIPE_INTENT" \
  --scope symbol:PaymentService \
  --reason "Changing the provider boundary" >/dev/null

foremerge --json work claim \
  --agent "$PAYPAL_AGENT" \
  --intent "$PAYPAL_INTENT" \
  --scope symbol:PaymentService \
  --reason "Adding another provider" |
  jq '.data | {advisory_only, warnings}'

foremerge --json work query --scope symbol:PaymentService |
  jq '.data[] | {agent: .agent.name, intent: .intent.summary, open_conflicts}'
```

Both claims succeed. The second response includes an overlap warning because a
claim is a leased advisory, never exclusive ownership.

![Real terminal recording: two agents declare intents on symbol:PaymentService and Foremerge raises the HIGH destructive_vs_additive finding before either writes code](docs/assets/foremerge-demo.gif)

_Recorded against a release build of 1.0.0; every command and its output is real._

## What does "above Git" mean, concretely?

Git stays the repository. Foremerge calls the `git` you already have, and this
is what it adds to your repository:

| What | Where | When |
| --- | --- | --- |
| Its database and settings | `foremerge/` in the Git directory your worktrees share, which is `.git` in the main checkout | `foremerge init` |
| One ref for each accepted ChangeSet | `refs/foremerge/accepted/`, which an ordinary `git push` does not send | You or an agent accepts work |
| The agent skill and MCP entry | Each client's own files, such as `.claude/skills/` and `.mcp.json` | `foremerge setup` |
| A hook that adds an intent trailer to commit messages | Your Git hooks directory | Only `foremerge hooks install` |

Two commands also make a checkout: `foremerge worktree create` runs
`git worktree add` for you, and `foremerge changeset validate-pair` checks a
merge in a temporary directory and removes it afterwards. The merge's objects
stay unreferenced in your repository until `git gc` prunes them.

It never commits to your branches, merges into them or rebases them, and it
never fetches or pushes. In a partial clone (`git clone --filter`), Git itself
downloads a file's contents when Foremerge reads a version you do not have yet,
as it would for your own `git diff`. Foremerge adds no merge driver and changes no Git
configuration. Nothing it does stops a Git command: if you ignore every finding,
Git behaves exactly as it did before.

## How it fits above Git

```text
  coding agent A                                  coding agent B
        |                                               |
  isolated worktree A                            isolated worktree B
        |                                               |
        +--------- semantic events, not edits ----------+
                              |
                    CLI / MCP / JSON API
                              |
                     Foremerge service
                    /        |        \
       SQLite coordination   git CLI   validation argv
       in <git-common-dir>       |           |
                    \         Git repository /
                     durable commits and refs
```

Every frontend uses the same service and store. The semantic graph is:

```text
Agent → Task → Intent → Claim → Symbol → Dependency
      → ChangeSet → Test → Result → Decision → Provenance
```

Mutations update typed SQLite projections, materialize graph edges, and append a
hash-chained semantic event in one transaction. The log is useful tamper
evidence; it is not a remote identity signature or distributed consensus.

## Git worktrees: isolated files, shared awareness

Foremerge resolves the Git common directory and stores its default database at:

```text
<git-common-dir>/foremerge/state.sqlite3
```

Linked worktrees share that common directory even though their checked-out
files are separate. Create a worktree with Foremerge's thin wrapper around
stock Git:

```sh
foremerge worktree create \
  --branch agent/paypal \
  --path ../payments-paypal \
  --base HEAD

foremerge --cwd ../payments-paypal --json agent register \
  --name paypal-agent \
  --model "$ACTUAL_MODEL_ID"
```

Another worktree in the same repository sees the registered agent and its
intents immediately. You can override storage with `--database PATH` or
`FOREMERGE_DB`, but every local agent must point at the same database to share
state. Foremerge does not replicate SQLite across machines; do not infer
distributed safety from a network-mounted database.

Foremerge snapshots Git state for ChangeSet fingerprints and accepted refs. It
does not automatically merge, rebase, cherry-pick, push, or update a target
branch.

## Semantic workflow

```text
INTENT ─claim→ CLAIMED ─start→ IN_PROGRESS ─publish→ PROVISIONAL
       ─validate current fingerprint→ VALIDATED
       ─accept gates→ ACCEPTED ─record Git ref→ COMMITTED
```

Supported scope kinds are:

```text
symbol api schema config infra test migration env file component contract domain
```

[Scope kinds](docs/protocol.md#scope-kinds) defines what each one names. A
path is always `file`, test and configuration files included; `api` is what is
called and `contract` is what is sent or emitted across a boundary.

Publish the narrowest useful semantic scope. File paths alone miss API,
configuration, schema, infrastructure, and cross-language collisions.

Common commands:

| Boundary | Command |
| --- | --- |
| Register provenance | `foremerge agent register --name NAME --model MODEL` |
| Publish intent | `foremerge intent publish --agent ID --task TASK --summary TEXT --scope KIND:KEY=OPERATION` |
| Claim scope | `foremerge work claim --agent ID --intent ID --scope KIND:KEY` |
| Start implementation | `foremerge work start INTENT_ID --agent AGENT_ID` |
| Ask who is changing it | `foremerge work query --scope KIND:KEY` |
| See what every agent is doing | `foremerge status` |
| Keep that view on screen, live | `foremerge watch` |
| Export a branch's record for its pull request | `foremerge export --output coordination.md` |
| Preflight a plan | `foremerge conflicts check --intent TEXT --scope KIND:KEY=OPERATION` |
| Record what you concluded | `foremerge assess record --agent ID --intent ID --related-intent-id ID --verdict V --rationale TEXT --action A` |
| Send coordination | `foremerge coordinate send --from ID --to ID --message TEXT` |
| Watch semantic events | `foremerge work watch --after-seq 0` |

Run `foremerge <command> --help` for the complete current flags. Global flags
such as `--json`, `--cwd`, and `--database` may appear before or after
subcommands.

## ChangeSets and the verification gate

A ChangeSet captures the agent/model, task and intent, affected
files/symbols/contracts, dependencies, implementation summary, reported tests,
decisions, provenance, worktree, fingerprint, status, and Git ref.
The accepted candidate and its later landing commit are retained separately as
`accepted_commit` and `integration_commit`.

The honest integration order is:

1. Publish intent, claim semantic scope, and mark implementation in progress.
2. Work and commit on the isolated agent branch.
3. Publish a ChangeSet for that clean candidate.
4. Ask Foremerge to execute validation against its exact fingerprint.
5. Resolve high conflicts, then accept the still-clean, still-validated ref.
6. Integrate with ordinary Git or a pull request.
7. Record the durable integration commit in Foremerge.

```sh
foremerge work claim \
  --agent "$AGENT_ID" \
  --intent "$INTENT_ID" \
  --scope component:payments
foremerge work start "$INTENT_ID" --agent "$AGENT_ID"

# Implement the change and commit it on this isolated branch before publishing.
CHANGESET_ID=$(
  foremerge --json changeset publish \
    --agent "$AGENT_ID" \
    --intent "$INTENT_ID" \
    --summary "Introduce PaymentProvider and StripePaymentProvider" \
    --file src/payments.rs \
    --symbol PaymentProvider \
    --symbol StripePaymentProvider \
    --contract payment-provider \
    --provenance-json '{"source":"coding-agent"}' \
    --git-ref HEAD \
    --worktree "$PWD" |
  jq -er '.data.id'
)

foremerge changeset validate "$CHANGESET_ID" \
  --worktree "$PWD" \
  -- cargo test --all-targets

foremerge changeset accept "$CHANGESET_ID" --git-ref HEAD

# Integrate with ordinary Git, then record the commit that actually landed.
foremerge changeset commit "$CHANGESET_ID" --git-ref main
```

Agent-reported `--reported-test COMMAND=STATUS` values are provenance only.
They do not satisfy acceptance. Foremerge-owned validation records the command
argument vector, exit status, output, duration, and candidate fingerprint. Any
detected change after validation makes that attempt non-authoritative, but its
output and changed-path diagnostic remain queryable with `changeset attempts`.

For trusted checks that generate disposable untracked output, an operator may
set exact or directory-prefix rules without changing tracked files:

```sh
foremerge validation-exclusions set \
  --path coverage.log \
  --path target/validation-reports/
```

The normalized policy digest is part of the candidate fingerprint, tracked
changes are never excludable, MCP cannot change the policy, and generated files
must still be removed before acceptance. See
[ADR 0001](docs/adr/0001-validation-exclusion-rules.md).

Acceptance also requires a clean worktree and no unresolved `HIGH` conflict,
unless the caller deliberately uses the visible `--allow-high-conflicts`
override together with `--override-reason "..."`. Prefer resolving a conflict
with an explicit rationale. Acceptance creates
`refs/foremerge/accepted/<changeset-id>`; it does not merge code.

Validation commands run as trusted local code with your operating-system
permissions. Foremerge does not sandbox them.

## Agent clients and MCP: complete lifecycle tools

Run `foremerge mcp` over stdio. MCP does not require the HTTP daemon; both are
adapters over the same database.

| Tool | Purpose |
| --- | --- |
| `begin_work` | Register if needed, publish the plan, claim it and start it, or say what to read first |
| `finish_work` | Publish the ChangeSet, run the registered check and accept it, stopping at the first step that fails |
| `register_agent` | Record agent, model, capabilities, and worktree provenance |
| `publish_intent` | Announce planned work, declare what it does to each scope, and receive conflicts plus related work to assess |
| `record_assessment` | Record what you concluded about one related intent and what you will do |
| `claim_work` | Create leased advisory claims on semantic scopes |
| `query_work` | Find agents, intents, claims, ChangeSets, and conflicts |
| `check_conflicts` | Check a published or provisional intent before code changes |
| `publish_changeset` | Record implementation, tests, decisions, and Git provenance |
| `coordinate_with_agent` | Send a durable message linked to a conflict or ChangeSet |
| `read_updates` | Read what other agents changed around your open work since a cursor |
| `start_work` | Advance claimed work into implementation |
| `resolve_conflict` | Record an audited resolution for a durable conflict |
| `approve_conflict_resolution` | Approve an exact resolution, as one party, for the other to cite |
| `list_conflict_approvals` | Read the approvals recorded for one conflict |
| `run_verification` | Run a trusted repository check by name, never raw MCP argv |
| `accept_changeset` | Apply final conflict, dependency, validation, and Git gates |
| `record_commit` | Record the actual Git integration commit |
| `adopt_work` | Take over an intent whose agent has stopped, under the same gates as `foremerge work adopt` |
| `discard_work` | Close abandoned work, or work that landed without acceptance, releasing claims and blockers |
| `mark_waiting` | Mark finished work as waiting on a human (a review or a commit), or resume it |
| `list_agents` | Read registered agent provenance |
| `get_intent` | Read one intent, its current conflicts, and the assessments recorded on it |
| `get_changeset` | Read one ChangeSet and Git/provenance state |
| `status` | Read one consistent coordinator status snapshot |

Start from the valid minimal config in
[`examples/mcp-config.json`](examples/mcp-config.json). It assumes the client
launches `foremerge` with the repository as its working directory. Clients
without a repository working-directory setting should pass an absolute
`--database` before `mcp`; derive the Git common directory instead of assuming
that a linked worktree's `.git` is a directory.

See [agent client setup](docs/agent-clients.md) for the installer, native skill
locations, client-specific MCP files, diagnostics, and safe replacement rules.
See [MCP setup](docs/mcp-setup.md) for transport behavior, schemas, named checks,
example inputs, and multi-worktree configuration.

Source clones include equivalent skills in `.codex/skills`, `.claude/skills`,
`.cursor/skills`, the portable `.agents/skills` location, and the Claude Code
plugin, plus portable Claude and Cursor MCP templates. A Cargo installation
embeds the canonical skill so `foremerge setup` can install it into another
repository without copying this source tree.

## Local JSON API

The daemon defaults to authenticated loopback HTTP on
`http://127.0.0.1:47811`. `init` creates a bearer token with private file
permissions where the platform supports them.

In one terminal:

```sh
foremerge daemon
```

In another terminal, read the token path from Foremerge rather than guessing
it:

```sh
export FOREMERGE_URL=http://127.0.0.1:47811
TOKEN_FILE=$(foremerge --json init | jq -er '.data.token_file')
FOREMERGE_TOKEN=$(tr -d '\r\n' < "$TOKEN_FILE")

curl --fail --silent --show-error \
  --header "Authorization: Bearer $FOREMERGE_TOKEN" \
  --get "$FOREMERGE_URL/v1/work" \
  --data-urlencode 'scope=symbol:PaymentService' |
  jq .
```

Do not print, commit, or share the token. `/healthz` is database-free process
liveness and `/readyz` is a bounded non-waiting store probe; both are public.
Every `/v1` route, including the paged event-chain audit, requires the token unless
the daemon was deliberately started with `--no-auth` for a trusted local test.
Foremerge refuses non-loopback binds and is not a hardened multi-tenant service.

The CLI escape hatch `foremerge request` reads local auth automatically. A
runnable curl walkthrough is in
[`examples/api-requests.sh`](examples/api-requests.sh); the full route and error
reference is [JSON API](docs/json-api.md).

## What Foremerge deliberately does not claim

- Conflict detection is deterministic and explainable, but heuristic. It can
  miss synonymous concepts and warn on compatible work.
- Claims warn; they never lock files, symbols, or agents.
- Passing validation proves only that the recorded command passed for the
  recorded fingerprint, not that the test plan was complete.
- Git refs and process results are stronger evidence than self-reported model,
  prompt, or test prose.
- The event chain detects changes inside the retained chain; it is not a
  signature, remote attestation, or external checkpoint.
- Local SQLite is not shared-mode consensus, and the loopback bearer token is
  not a public deployment security model.
- The only comparative results are from one small [benchmark](docs/benchmark-results.md)
  run by the project itself, with two agents at a time on tasks from one Python
  library. The larger study in the benchmark plan has not been run.
- Foremerge does not replace code review, architecture ownership, CI, security
  scanning, Git hosting rules, or backups.

Read the complete [limitations and trust model](docs/limitations.md) before
using Foremerge as an integration gate.

Coordination across machines, people and CI is Foremerge Cloud, a paid
service. The same binary connects to it: `foremerge cloud login` links a
repository to a Cloud project, after which new agents, intents and conflict
coordination go to Cloud and other machines' work comes back as a verified
local view. Every `cloud` command needs a Foremerge Cloud account. Until a
repository is linked nothing is sent anywhere. See the
[Cloud connector](docs/cloud-connector.md).

## Documentation

| Document | What it answers |
| --- | --- |
| [Architecture](docs/architecture.md) | Why one Rust binary, SQLite, Git CLI, and shared common-dir state? |
| [Protocol](docs/protocol.md) | What do agents publish and when? |
| [State model](docs/state-model.md) | Which transitions and invariants gate work? |
| [Conflict detection](docs/conflict-detection.md) | Which deterministic rules produce findings and suggestions? |
| [Git integration](docs/git-integration.md) | How do fingerprints, worktrees, and accepted refs behave? |
| [Agent clients](docs/agent-clients.md) | How do Codex, Claude Code, Cursor, Gemini CLI, Copilot CLI, OpenCode, and Goose discover the skill and MCP server? |
| [MCP setup](docs/mcp-setup.md) | How do clients configure and call the 25 lifecycle/read tools? |
| [Cloud connector](docs/cloud-connector.md) | How does a repository link to Foremerge Cloud to coordinate across machines? |
| [JSON API](docs/json-api.md) | Which routes, request bodies, auth, and errors are shipped? |
| [OpenAPI schema](docs/openapi.yaml) | What is the machine-readable HTTP contract? |
| [JSON Schemas](docs/schemas/v1) | What shape are the events, records and MCP results? |
| [Benchmark plan](docs/benchmark-plan.md) | How will coordinated and uncoordinated runs be compared? |
| [Benchmark results](docs/benchmark-results.md) | What happened when coordinated and uncoordinated agents were compared? |
| [Validation exclusion ADR](docs/adr/0001-validation-exclusion-rules.md) | Which generated paths may validation ignore, and why? |
| [Roadmap](docs/roadmap.md) | What is current, next, later, or a non-goal? |
| [Limitations](docs/limitations.md) | What does Foremerge not guarantee? |
| [Brand](docs/brand.md) | Which mark, colors, type, icons, and CLI output rules apply to any Foremerge surface? |

Also see the [changelog](CHANGELOG.md), [security policy](SECURITY.md), and
[code of conduct](CODE_OF_CONDUCT.md).

### Links

- Website: [foremerge.com](https://foremerge.com)
- Crate: [crates.io/crates/foremerge](https://crates.io/crates/foremerge)
- MCP Registry name: mcp-name: io.github.naw103/foremerge

## Contributing and license

Contributions are welcome, especially protocol feedback on scope vocabulary,
conflict evidence, ChangeSet provenance, and verification policy. Read
[CONTRIBUTING.md](CONTRIBUTING.md), then run the complete local gate:

```sh
make verify
```

Foremerge is licensed under the [Apache License 2.0](LICENSE).
