# Contributing to Foremerge

Foremerge is an early-stage coordination protocol for autonomous software
engineering. Contributions that make the local workflow easier to understand,
safer to operate, or simpler to integrate with Git are especially welcome.

## Before you start

- Use an issue to discuss protocol changes, database migrations, or new public
  interfaces before investing in a large implementation.
- Keep Git as the durable compatibility layer. A proposal to replace Git or to
  require one shared worktree is outside the current project direction.
- Claims are advisory. New behavior must warn and help agents coordinate rather
  than introduce hard locks.
- Do not add a network service, hosted dependency, or model API requirement to
  the default local workflow.

Small fixes can go directly to a pull request.

## Development setup

Prerequisites:

- Rust 1.89 or newer
- a recent Git release with worktree support

From your clone of the repository, run the verification suite:

```console
cd foremerge
make verify
```

The equivalent Cargo commands are:

```console
cargo fmt --all -- --check
cargo check --workspace --all-targets --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps
```

Run `cargo run -- --help` to inspect the current command-line interface. Tests
that create repositories must use temporary directories and set repository-local
Git identity; they must not depend on a contributor's global Git configuration.

### The repository dogfoods its own coordination

This repository ships its own Foremerge client integration: `.mcp.json` (Claude
Code), `.cursor/mcp.json` (Cursor), and five copies of the agent skill. If you
open the repository with one of those coding-agent clients, the client will
offer to enable the Foremerge MCP server and skill; clients prompt before
enabling project-level configuration, so nothing runs without your consent.

`.codex/skills/foremerge/SKILL.md` is the canonical copy. `src/integrations.rs`
embeds it at compile time and `foremerge setup` installs it for each native
client it supports, so edit that file and copy it byte-for-byte to the four
twins:

| Copy | Why it exists |
| --- | --- |
| `.claude/skills/foremerge/SKILL.md` | Claude Code's own convention |
| `.cursor/skills/foremerge/SKILL.md` | Cursor's own convention |
| `.agents/skills/foremerge/SKILL.md` | The portable Agent Skills location, read by Cursor, Codex CLI, Gemini CLI, Copilot and OpenClaw |
| `plugins/foremerge/skills/foremerge/SKILL.md` | The Claude Code plugin, distributed as a `git-subdir` checkout that cannot reference paths outside itself |

`tests/skill_parity.rs` fails if any copy drifts, if the plugin's `.mcp.json`
diverges from the repository's, if `.claude-plugin/marketplace.json` stops
pointing at the plugin directory, or if the plugin manifest version falls
behind the crate version. Bump
`plugins/foremerge/.claude-plugin/plugin.json` with every release.

Expect the skill to appear more than once in some clients while you work in
this repository. Cursor reads `.cursor/skills/` and `.agents/skills/` and also
scans `.claude/skills/` and `.codex/skills/` for compatibility, so all four
copies are discoverable at once. Cursor currently surfaces those copies
separately rather than deduplicating them by skill name. The parity test keeps
their instructions byte-identical, but the duplicate discovery can still spend
context and clutter skill selection. The copies are kept rather than collapsed
because each one is some client's own documented convention, and a repository
that dogfoods its integration should carry the layout its users will have. If a
client ever resolves two copies to *different* instructions, that is the parity
test failing, not a client bug.

### Guidance for coding agents

[`AGENTS.md`](AGENTS.md) is the short guide an agent reads before it works
here: the rules, the commands, and the conventions agents most often get wrong.
`CLAUDE.md` imports it, so Claude Code, Codex and Cursor read the same text.
Changes to either, like changes to `.github/`, need the maintainer's review;
[`.github/CODEOWNERS`](.github/CODEOWNERS) lists the paths.

### The plugin is catalogued separately from the plugin directory

`plugins/foremerge/` is the plugin; `.claude-plugin/marketplace.json` at the
repository root is what makes it installable. Claude Code resolves
`/plugin install <plugin>@<marketplace>` through a marketplace catalogue, so a
valid plugin directory with no catalogue entry cannot be installed by name. The
two are edited together and the parity test ties them.

## What a good change includes

1. A focused problem statement and the reason the change belongs in Foremerge.
2. Tests at the narrowest useful level, plus an integration test when behavior
   crosses SQLite, MCP, HTTP, process, or Git boundaries.
3. Documentation for any public command, protocol field, state transition, or
   operational limitation that changes.
4. No generated databases, worktrees, credentials, build output, or benchmark
   results without their run metadata.

For conflict-detection changes, include at least one positive fixture and one
independent-intent negative control. A detector that only makes the headline demo
pass is not sufficient.

For lifecycle changes, demonstrate both the allowed transition and rejection of
an invalid transition. Failed validation must never move a ChangeSet into an
accepted or committed state.

## Pull requests

- Keep changes small enough to review and explain noteworthy design choices.
- Run `make verify` from a clean checkout.
- Run `make msrv` before pushing. CI lints on the pinned minimum supported Rust
  version as well as stable, and Clippy's lint set differs between them, so a
  clean `make verify` on a newer toolchain does not guarantee a green CI run.
- Add a changelog fragment for user-visible behavior, as
  [Changelog entries](#changelog-entries) describes. Do not edit
  `CHANGELOG.md` itself.
- Call out migrations, compatibility implications, and security considerations.
- Do not rewrite unrelated work or commit generated `.foremerge` state.

Maintainers may ask for an architecture decision to be documented before merging
a protocol or storage change. Within 1.x, a change may add to the public
interfaces but not break them; [Compatibility](docs/protocol.md#compatibility)
lists what that covers. When a change adds to an event, a stored record or an MCP
result, run `FOREMERGE_WRITE_SCHEMAS=1 cargo test --lib schemas` and commit the
files it rewrites under `docs/schemas/`. A line it removes from them is a
breaking change.

## Changelog entries

A user-visible change adds one small file under [`changelog.d/`](changelog.d/)
in the same pull request, and leaves `CHANGELOG.md` alone. When every branch
added its entries under `## [Unreleased]`, any two pull requests in flight
edited the same lines and conflicted in Git, however independent their changes.
Files of their own do not. The release commit folds the fragments into
`CHANGELOG.md` and deletes them, so between releases `Unreleased` stays empty.

Create the file with:

```console
cargo run --quiet --example changelog -- new <section> <words>
```

- `<section>` is `added`, `changed`, `deprecated`, `removed`, `fixed`,
  `security` or `migration`. A change with entries in two sections adds two
  files.
- `<words>` says what the change is, in lowercase letters, digits and hyphens,
  such as `doctor-names-the-ledger`.

It creates `changelog.d/<words>-<id>.<section>.md`, where `<id>` is eight random
hexadecimal digits, and prints its path. You can also name the file yourself in
that form. The id is what keeps two open pull requests from adding the same
file: a branch name would not, because `fix/a-b` and `fix-a/b` come out alike
and two forks can use the same one.

The file holds the entries exactly as `CHANGELOG.md` will show them, in the
style the changelog already uses: each entry starts with `- ` at the start of a
line, continuation lines and further paragraphs are indented by two spaces, and
lines wrap at 80 columns. Write for someone using Foremerge: what changed, why
it matters, and what they need to do, such as a migration note. Use no headings,
because the release writes them, and no em dashes.

```markdown
- `foremerge doctor` now names the ledger it checked, so a report from a
  worktree says which repository's coordination state it describes.
```

`make changelog` prints the next release's sections as the fragments stand. The
release lists sections in the order above and, within a section, fragments in
file-name order; the maintainer may reorder or edit entries in the release
commit, and writes the release's summary paragraph there by hand.

`tests/changelog_fragments.rs`, which `cargo test` and so `make verify` run,
fails when a fragment is misnamed or names an unknown section, when its text
has a heading, a line outside any entry or an em dash, or when `CHANGELOG.md`
has anything under `## [Unreleased]`. A branch that wrote its entries there the
old way moves them into fragments with:

```console
cargo run --quiet --example changelog -- convert <words>
```

It writes one fragment per section and empties `Unreleased` again. It moves
everything that is there, so rebase first onto a `main` that uses fragments:
entries your branch only inherited would otherwise be released twice. The tool is
a Cargo example rather than a script so it needs nothing beyond the Rust
toolchain, behaves the same on every platform, and shares its parser with the
test that checks the format.

## Benchmark contributions

The benchmark corpus lives in `benchmarks/scenarios`. Scenario files describe
ground truth; they are not performance results. See
[`benchmarks/README.md`](benchmarks/README.md) and
[`docs/benchmark-plan.md`](docs/benchmark-plan.md) before adding a fixture or
publishing a comparative claim.

## Reporting security and conduct concerns

Do not disclose vulnerabilities in a public issue. Follow `SECURITY.md` for a
private report. Conduct concerns are handled under `CODE_OF_CONDUCT.md`.

## License

By submitting a contribution, you agree that it is licensed under the
[Apache License 2.0](LICENSE), without additional terms unless agreed in writing
by the project maintainers.
