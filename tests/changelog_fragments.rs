//! Unreleased changelog entries live as fragments under `changelog.d/`, one
//! file per change, and the release commit folds them into `CHANGELOG.md`.
//! Every branch used to add its entries under `## [Unreleased]`, so any two
//! pull requests in flight conflicted there in Git.
//!
//! The first test is the repository check `make verify` relies on: every
//! fragment is well-formed and names a known section, and `CHANGELOG.md` has
//! nothing under `## [Unreleased]`. The rest pin the format, the release
//! fold, and the conversion of entries a branch already wrote, against
//! synthetic changelogs in temporary directories and against the released
//! history in `CHANGELOG.md`.

#[path = "../examples/changelog/fragments.rs"]
mod fragments;

use fragments::{FRAGMENT_DIR, Fragment, SECTIONS};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// A changelog in the repository's shape, between releases.
const BASE: &str = "\
# Changelog

Intro.

## [Unreleased]

## [0.1.0] - 2026-08-20

### Added

- Initial release.

[Unreleased]: https://github.com/naw103/foremerge/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/naw103/foremerge/releases/tag/v0.1.0
";

fn repo_with(changelog: &str, files: &[(&str, &str)]) -> TempDir {
    let repo = TempDir::new().expect("temporary directory");
    fs::write(repo.path().join("CHANGELOG.md"), changelog).expect("write CHANGELOG.md");
    let dir = repo.path().join(FRAGMENT_DIR);
    fs::create_dir(&dir).expect("create the fragment directory");
    for (name, text) in files {
        fs::write(dir.join(name), text).expect("write a fragment");
    }
    repo
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn section_index(title: &str) -> usize {
    SECTIONS
        .iter()
        .position(|(_, heading)| *heading == title)
        .unwrap_or_else(|| panic!("`### {title}` is not a known section"))
}

/// The repository's own check: what a pull request must pass.
#[test]
fn the_repository_changelog_and_fragments_are_well_formed() {
    if let Err(problems) = fragments::check(&repo_root()) {
        panic!(
            "changelog fragments need fixing (see CONTRIBUTING.md, \"Changelog entries\"):\n{}",
            problems.join("\n")
        );
    }
}

#[test]
fn a_fragment_is_named_after_a_slug_and_a_known_section() {
    let fixed = section_index("Fixed");
    assert_eq!(
        fragments::parse_name("fix-check-conflicts-schema.fixed.md"),
        Ok(fixed)
    );
    assert_eq!(
        fragments::parse_name("idea-changelog-fragments.changed.md"),
        Ok(section_index("Changed"))
    );
    assert_eq!(
        fragments::parse_name("schema-10.migration.md"),
        Ok(section_index("Migration"))
    );
    for (name, expected) in [
        ("notes.md", "<slug>.<section>.md"),
        ("fix.fixed.txt", "<slug>.<section>.md"),
        ("fix.bugfix.md", "`bugfix` is not a changelog section"),
        ("fix.Fixed.md", "`Fixed` is not a changelog section"),
        ("Fix-Thing.fixed.md", "lowercase"),
        ("fix_thing.fixed.md", "lowercase"),
        ("fix.thing.fixed.md", "lowercase"),
        ("-fix.fixed.md", "lowercase"),
        (".fixed.md", "lowercase"),
    ] {
        let problem = fragments::parse_name(name).expect_err(name);
        assert!(
            problem.starts_with(name) && problem.contains(expected),
            "{name}: {problem}"
        );
    }
}

#[test]
fn a_fragment_holds_entries_in_the_changelog_style() {
    let entry = "\
- `status` now stays small however much history the ledger holds. A
  repository that had run agents for two months got 5.5 MB back.

  Migration: none. A client that read `source_scopes` reads `get_intent`.

  ```console
  foremerge status
  ```
- A second entry in the same file.";
    assert_eq!(
        fragments::check_text("a.changed.md", &format!("\n\n{entry}\n\n\n")),
        Ok(entry.to_string()),
        "leading and trailing blank lines are dropped and the rest kept as written"
    );
    assert_eq!(
        fragments::check_text("a.changed.md", &entry.replace('\n', "\r\n")),
        Ok(entry.to_string()),
        "a CRLF checkout reads the same"
    );

    for (text, expected) in [
        ("", "is empty"),
        ("  \n\n", "is empty"),
        ("### Fixed\n\n- An entry.\n", "a.fixed.md:1: is a heading"),
        ("- An entry.\n\n#### Detail\n", "a.fixed.md:3: is a heading"),
        ("An entry without a bullet.\n", "must start with an entry"),
        (
            "- An entry\nwith a lazy continuation.\n",
            "a.fixed.md:2: is outside any entry",
        ),
        (
            "- An entry \u{2014} with an em dash.\n",
            "a.fixed.md:1: has an em dash",
        ),
    ] {
        let problems = fragments::check_text("a.fixed.md", text).expect_err(text);
        assert!(
            problems.iter().any(|problem| problem.contains(expected)),
            "{text:?}: expected {expected:?} in {problems:?}"
        );
    }
}

#[test]
fn the_check_reports_every_bad_fragment_and_skips_what_is_not_a_fragment() {
    let repo = repo_with(
        BASE,
        &[
            ("README.md", "# Not a fragment\n"),
            (".DS_Store", "\0"),
            ("good.fixed.md", "- Fine.\n"),
            ("bad.notes.md", "- Unknown section.\n"),
            ("worse.fixed.md", "Prose.\n"),
        ],
    );
    fs::create_dir(repo.path().join(FRAGMENT_DIR).join("nested")).expect("create a directory");
    let problems = fragments::check(repo.path()).expect_err("bad fragments fail the check");
    let joined = problems.join("\n");
    for expected in [
        "bad.notes.md: `notes` is not a changelog section",
        "worse.fixed.md: must start with an entry",
        "nested: only fragment files belong in changelog.d/",
    ] {
        assert!(
            joined.contains(expected),
            "expected {expected:?} in:\n{joined}"
        );
    }
    assert!(!joined.contains("good.fixed.md"), "{joined}");
    assert!(!joined.contains("README.md"), "{joined}");

    let empty = repo_with(BASE, &[]);
    fs::remove_dir(empty.path().join(FRAGMENT_DIR)).expect("remove the fragment directory");
    assert_eq!(
        fragments::check(empty.path()),
        Ok(0),
        "no directory means no fragments"
    );
}

#[test]
fn an_entry_under_unreleased_fails_the_check_and_names_the_convert_command() {
    assert_eq!(fragments::check_changelog(BASE), Ok(()));

    let with_entry = BASE.replace(
        "## [Unreleased]\n",
        "## [Unreleased]\n\n### Fixed\n\n- Written the old way.\n",
    );
    let problem = fragments::check_changelog(&with_entry).expect_err("an Unreleased entry");
    assert!(
        problem.starts_with("CHANGELOG.md:7: `### Fixed` is under `## [Unreleased]`"),
        "{problem}"
    );
    assert!(
        problem.contains("cargo run --quiet --example changelog -- convert <slug>"),
        "{problem}"
    );

    let no_link = BASE.replace("[Unreleased]: ", "[Next]: ");
    assert!(
        fragments::check_changelog(&no_link)
            .expect_err("no compare link")
            .contains("needs a `[Unreleased]: ")
    );
    let twice = BASE.replace("## [0.1.0]", "## [Unreleased]\n\n## [0.1.0]");
    assert!(
        fragments::check_changelog(&twice)
            .expect_err("two Unreleased headings")
            .contains("more than one")
    );
    let none = BASE.replace("## [Unreleased]\n\n", "");
    assert!(
        fragments::check_changelog(&none)
            .expect_err("no Unreleased heading")
            .contains("has no `## [Unreleased]` heading")
    );
}

#[test]
fn a_release_folds_fragments_in_section_order_then_name_order_and_deletes_them() {
    // Written in an order the result must not depend on.
    let repo = repo_with(
        BASE,
        &[
            ("zeta.fixed.md", "- Zeta fixed, which takes\n  two lines.\n"),
            ("gamma.security.md", "- Gamma.\r\n"),
            ("delta.changed.md", "- Delta one.\n- Delta two.\n"),
            ("alpha.fixed.md", "\n- Alpha fixed.\n\n"),
            ("beta.added.md", "- Beta added.\n"),
            ("README.md", "# Changelog fragments\n"),
            (".DS_Store", "\0"),
        ],
    );
    let preview = fragments::preview(repo.path()).expect("preview");
    assert!(
        preview.starts_with("## [Unreleased]\n\n### Added\n\n- Beta added.\n\n### Changed"),
        "{preview}"
    );

    let folded = fragments::release(repo.path(), "0.2.0", "2026-12-05").expect("the release folds");
    assert_eq!(
        folded,
        [
            "beta.added.md",
            "delta.changed.md",
            "alpha.fixed.md",
            "zeta.fixed.md",
            "gamma.security.md"
        ]
    );
    assert_eq!(
        read(&repo.path().join("CHANGELOG.md")),
        "\
# Changelog

Intro.

## [Unreleased]

## [0.2.0] - 2026-12-05

### Added

- Beta added.

### Changed

- Delta one.
- Delta two.

### Fixed

- Alpha fixed.
- Zeta fixed, which takes
  two lines.

### Security

- Gamma.

## [0.1.0] - 2026-08-20

### Added

- Initial release.

[Unreleased]: https://github.com/naw103/foremerge/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/naw103/foremerge/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/naw103/foremerge/releases/tag/v0.1.0
"
    );
    let mut left: Vec<String> = fs::read_dir(repo.path().join(FRAGMENT_DIR))
        .expect("list the fragment directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    left.sort();
    assert_eq!(left, [".DS_Store", "README.md"]);
    assert_eq!(
        fragments::check(repo.path()),
        Ok(0),
        "a released tree passes the check"
    );
    assert_eq!(
        fragments::preview(repo.path()),
        Ok("changelog.d/ holds no fragments.".to_string())
    );
}

#[test]
fn a_release_refuses_and_changes_nothing() {
    let good = ("good.fixed.md", "- Fine.\n");
    let old_way = BASE.replace(
        "## [Unreleased]\n",
        "## [Unreleased]\n\n### Fixed\n\n- Old way.\n",
    );
    let cases = [
        (
            BASE,
            vec![good, ("bad.fixed.md", "Prose.\n")],
            "0.2.0",
            "2026-12-05",
            "bad.fixed.md: must start with an entry",
        ),
        (BASE, vec![], "0.2.0", "2026-12-05", "holds no fragments"),
        (
            BASE,
            vec![good],
            "0.1.0",
            "2026-12-05",
            "already has a `## [0.1.0]` section",
        ),
        (BASE, vec![good], "v0.2", "2026-12-05", "is not a version"),
        (BASE, vec![good], "0.2.0", "2026-13-01", "is not a date"),
        (BASE, vec![good], "0.2.0", "5 Dec 2026", "is not a date"),
        (
            old_way.as_str(),
            vec![good],
            "0.2.0",
            "2026-12-05",
            "is under `## [Unreleased]`",
        ),
    ];
    for (changelog, files, version, date, expected) in cases {
        let repo = repo_with(changelog, &files);
        let problem =
            fragments::release(repo.path(), version, date).expect_err("the release must refuse");
        assert!(
            problem.contains(expected),
            "expected {expected:?} in {problem:?}"
        );
        assert_eq!(read(&repo.path().join("CHANGELOG.md")), changelog);
        for (name, text) in &files {
            assert_eq!(
                read(&repo.path().join(FRAGMENT_DIR).join(name)),
                *text,
                "{name} must survive a refused release"
            );
        }
    }
    let missing = repo_with(BASE, &[good]);
    assert!(
        fragments::release(&missing.path().join("missing"), "0.2.0", "2026-12-05").is_err(),
        "a root with no CHANGELOG.md is refused"
    );
    let candidate = repo_with(BASE, &[good]);
    assert!(
        fragments::release(candidate.path(), "0.2.0-rc.1", "2026-12-05").is_ok(),
        "a pre-release version is a version"
    );
}

/// The real 0.7.0 release, written as fragments, folds back into the text
/// that shipped, byte for byte, apart from the summary paragraph under the
/// version heading, which the release commit writes by hand.
#[test]
fn the_0_7_0_release_is_reproduced_from_its_entries() {
    let changelog = read(&repo_root().join("CHANGELOG.md"));
    let lines: Vec<&str> = changelog.lines().collect();
    let start = lines
        .iter()
        .position(|line| *line == "## [0.7.0] - 2026-11-12")
        .expect("CHANGELOG.md has the 0.7.0 release");
    let end = start
        + 1
        + lines[start + 1..]
            .iter()
            .position(|line| line.starts_with("## ["))
            .expect("a release follows 0.7.0");
    let first_section = start
        + lines[start..end]
            .iter()
            .position(|line| line.starts_with("### "))
            .expect("0.7.0 has sections");
    let shipped = format!(
        "{}\n\n{}\n",
        lines[start],
        lines[first_section..end].join("\n")
    );

    let mut files = Vec::new();
    let mut section: Option<&str> = None;
    let mut body: Vec<&str> = Vec::new();
    for line in lines[first_section..end].iter().chain(["### End"].iter()) {
        if let Some(title) = line.strip_prefix("### ") {
            if let Some(previous) = section {
                let key = SECTIONS[section_index(previous)].0;
                let entries = fragments::split_entries(&body.join("\n")).expect("0.7.0 is entries");
                for (number, entry) in entries.iter().enumerate() {
                    files.push((format!("entry-{number:02}.{key}.md"), format!("{entry}\n")));
                }
            }
            section = Some(title);
            body.clear();
        } else {
            body.push(*line);
        }
    }
    assert!(files.len() >= 5, "0.7.0 has at least five entries");

    let before = "\
# Changelog

## [Unreleased]

## [0.6.0] - 2026-10-24

### Added

- Earlier.

[Unreleased]: https://github.com/naw103/foremerge/compare/v0.6.0...HEAD
[0.6.0]: https://github.com/naw103/foremerge/compare/v0.5.1...v0.6.0
";
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    let repo = repo_with(before, &borrowed);
    fragments::release(repo.path(), "0.7.0", "2026-11-12").expect("the release folds");
    assert_eq!(
        read(&repo.path().join("CHANGELOG.md")),
        format!(
            "\
# Changelog

## [Unreleased]

{shipped}## [0.6.0] - 2026-10-24

### Added

- Earlier.

[Unreleased]: https://github.com/naw103/foremerge/compare/v0.7.0...HEAD
[0.7.0]: https://github.com/naw103/foremerge/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/naw103/foremerge/compare/v0.5.1...v0.6.0
"
        )
    );
}

/// Every entry any release has shipped is a valid fragment as written, so
/// the format takes the changelog's existing style, multi-paragraph entries
/// and indented code included, and folding keeps each entry's text and order.
#[test]
fn every_released_entry_is_a_valid_fragment_and_folds_back_unchanged() {
    let changelog = read(&repo_root().join("CHANGELOG.md"));
    let mut sections: Vec<(String, String, Vec<&str>)> = Vec::new();
    let mut version: Option<String> = None;
    // Whether lines belong to the last section, rather than to a release's
    // summary paragraph or the file's introduction.
    let mut in_section = false;
    for line in changelog.lines() {
        if line.starts_with("[Unreleased]: ") {
            break;
        }
        if let Some(heading) = line.strip_prefix("## [") {
            version = heading
                .split_once(']')
                .map(|(version, _)| version.to_string())
                .filter(|version| version != "Unreleased");
            in_section = false;
        } else if let Some(title) = line.strip_prefix("### ") {
            if let Some(version) = &version {
                sections.push((version.clone(), title.to_string(), Vec::new()));
                in_section = true;
            }
        } else if in_section {
            if let Some((_, _, body)) = sections.last_mut() {
                body.push(line);
            }
        }
    }
    assert!(
        sections.len() >= 30,
        "found {} released sections",
        sections.len()
    );

    let mut prose_sections = Vec::new();
    let mut entries_checked = 0;
    for (version, title, body) in &sections {
        let body = body.join("\n");
        if !body.trim_start().starts_with("- ") {
            prose_sections.push(format!("{version} {title}"));
            continue;
        }
        let section = section_index(title);
        let entries = fragments::split_entries(&body).expect("a bullet section splits");
        let mut folded = Vec::new();
        for (number, entry) in entries.iter().enumerate() {
            let name = format!("entry-{number:03}.{}.md", SECTIONS[section].0);
            let text = fragments::check_text(&name, entry).unwrap_or_else(|problems| {
                panic!("{version} {title}, entry {number}: {problems:?}")
            });
            folded.push(Fragment {
                name,
                section,
                text,
            });
        }
        let rendered = fragments::render_sections(&folded);
        let rendered_body = rendered
            .strip_prefix(&format!("### {title}\n\n"))
            .expect("one section is rendered");
        assert_eq!(
            fragments::split_entries(rendered_body).expect("rendered entries split"),
            entries,
            "{version} {title}"
        );
        entries_checked += entries.len();
    }
    // Every `- ` entry through 0.7.0 except the 19 inside 0.4.0's Migration.
    assert!(entries_checked >= 137, "checked {entries_checked} entries");
    assert_eq!(
        prose_sections,
        ["0.4.0 Migration"],
        "a released section that opens with prose instead of `- ` entries cannot be \
         written as fragments; only 0.4.0's migration notes predate them"
    );
}

/// A branch that wrote its entries under `## [Unreleased]` the old way moves
/// them with `convert`, and the release folds them back to the same text.
#[test]
fn convert_moves_unreleased_entries_into_fragments_that_fold_back_to_the_same_text() {
    let written = "\
### Fixed

- First fix, which
  takes two lines.

### Added

- First addition.
- Second addition.

### Fixed

- Second fix, under a heading a merge duplicated.
";
    let changelog = BASE.replace(
        "## [Unreleased]\n",
        &format!("## [Unreleased]\n\n{written}"),
    );
    let repo = repo_with(&changelog, &[]);

    assert_eq!(
        fragments::convert_unreleased(repo.path(), "idea-thing"),
        Ok(vec![
            "idea-thing.fixed.md".to_string(),
            "idea-thing.added.md".to_string()
        ])
    );
    let dir = repo.path().join(FRAGMENT_DIR);
    assert_eq!(
        read(&dir.join("idea-thing.fixed.md")),
        "- First fix, which\n  takes two lines.\n- Second fix, under a heading a merge duplicated.\n"
    );
    assert_eq!(
        read(&dir.join("idea-thing.added.md")),
        "- First addition.\n- Second addition.\n"
    );
    assert_eq!(read(&repo.path().join("CHANGELOG.md")), BASE);
    assert_eq!(fragments::check(repo.path()), Ok(2));

    fragments::release(repo.path(), "0.2.0", "2026-12-05").expect("the release folds");
    let released = read(&repo.path().join("CHANGELOG.md"));
    assert!(
        released.contains(
            "## [0.2.0] - 2026-12-05\n\n### Added\n\n- First addition.\n- Second addition.\n\n\
             ### Fixed\n\n- First fix, which\n  takes two lines.\n\
             - Second fix, under a heading a merge duplicated.\n\n## [0.1.0]"
        ),
        "{released}"
    );
}

#[test]
fn convert_refuses_and_changes_nothing() {
    let with =
        |text: &str| BASE.replace("## [Unreleased]\n", &format!("## [Unreleased]\n\n{text}"));
    let cases = [
        (with("### Fixed\n\n- A fix.\n"), "Idea/Thing", "lowercase"),
        (
            BASE.to_string(),
            "idea-thing",
            "nothing under `## [Unreleased]`",
        ),
        (
            with("### Notes\n\n- A note.\n"),
            "idea-thing",
            "`### Notes`",
        ),
        (
            with("A paragraph.\n"),
            "idea-thing",
            "outside any `###` section",
        ),
        (
            with("### Fixed\n\n- A fix \u{2014} with an em dash.\n"),
            "idea-thing",
            "em dash",
        ),
    ];
    for (changelog, slug, expected) in cases {
        let repo = repo_with(&changelog, &[]);
        let problem =
            fragments::convert_unreleased(repo.path(), slug).expect_err("convert must refuse");
        assert!(
            problem.contains(expected),
            "expected {expected:?} in {problem:?}"
        );
        assert_eq!(read(&repo.path().join("CHANGELOG.md")), changelog);
        assert_eq!(
            fs::read_dir(repo.path().join(FRAGMENT_DIR))
                .expect("list")
                .count(),
            0
        );
    }

    let changelog = with("### Fixed\n\n- A fix.\n");
    let repo = repo_with(&changelog, &[("idea-thing.fixed.md", "- Already here.\n")]);
    let problem =
        fragments::convert_unreleased(repo.path(), "idea-thing").expect_err("an existing file");
    assert!(problem.contains("already exists"), "{problem}");
    assert_eq!(read(&repo.path().join("CHANGELOG.md")), changelog);
    assert_eq!(
        read(&repo.path().join(FRAGMENT_DIR).join("idea-thing.fixed.md")),
        "- Already here.\n"
    );
}
