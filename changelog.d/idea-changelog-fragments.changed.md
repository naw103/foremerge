- Changelog entries for unreleased work are now one file per change under
  `changelog.d/`, which the release commit folds into `CHANGELOG.md`, instead
  of lines under `## [Unreleased]`. Any two pull requests that both added
  entries there conflicted in Git, however independent their changes; separate
  files do not. `cargo test` now fails on a misnamed or malformed fragment and
  on an entry left under `Unreleased`. A branch that already wrote entries
  there moves them with
  `cargo run --quiet --example changelog -- convert <slug>`. See
  `CONTRIBUTING.md` for the format.
