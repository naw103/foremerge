# Changelog fragments

Each user-visible change adds one file here instead of editing
`CHANGELOG.md`: `<words>-<id>.<section>.md`, where `<id>` is eight random
hexadecimal digits and `<section>` is `added`, `changed`, `deprecated`,
`removed`, `fixed`, `security` or `migration`. Create one with
`cargo run --quiet --example changelog -- new <section> <words>`. The file holds
the entries exactly as `CHANGELOG.md` will show them, each starting with `- `.

The release commit folds every fragment into `CHANGELOG.md` and deletes it.
`make changelog` prints what the next release's section would say.
[`CONTRIBUTING.md`](../CONTRIBUTING.md#changelog-entries) has the full format,
and `tests/changelog_fragments.rs` checks it. This file is not a fragment and
stays.
