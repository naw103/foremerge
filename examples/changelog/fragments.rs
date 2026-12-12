//! Changelog fragments: each user-visible change adds one file under
//! `changelog.d/`, and the release commit folds them into `CHANGELOG.md`.
//! When every branch added its entries under `## [Unreleased]` instead, any
//! two pull requests in flight edited the same lines and conflicted in Git,
//! however independent their changes. Files of their own do not.
//!
//! The format is documented in `CONTRIBUTING.md`. This module is shared by
//! `examples/changelog/main.rs`, which contributors and the release checklist
//! run, and `tests/changelog_fragments.rs`, which `cargo test`, and so
//! `make verify` and CI, run. It uses the standard library only.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

/// Where fragments live, relative to the repository root.
pub const FRAGMENT_DIR: &str = "changelog.d";

/// The sections a fragment may name, as its file-name key and its heading,
/// in the order a release lists them: Keep a Changelog's six, then
/// `Migration`, which this changelog uses for ledger schema notes.
pub const SECTIONS: [(&str, &str); 7] = [
    ("added", "Added"),
    ("changed", "Changed"),
    ("deprecated", "Deprecated"),
    ("removed", "Removed"),
    ("fixed", "Fixed"),
    ("security", "Security"),
    ("migration", "Migration"),
];

const CHANGELOG: &str = "CHANGELOG.md";
const UNRELEASED: &str = "## [Unreleased]";
const UNRELEASED_LINK: &str = "[Unreleased]: ";

/// One fragment file, read and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fragment {
    /// The file name, `<slug>.<section>.md`.
    pub name: String,
    /// Its section, as an index into [`SECTIONS`].
    pub section: usize,
    /// Its entries, with `\n` line endings and no leading or trailing blank
    /// lines.
    pub text: String,
}

/// Checks a fragment's file name and returns its section's index in
/// [`SECTIONS`].
pub fn parse_name(name: &str) -> Result<usize, String> {
    let shape = || format!("{name}: name a fragment `<slug>.<section>.md`");
    let stem = name.strip_suffix(".md").ok_or_else(shape)?;
    let (slug, section) = stem.rsplit_once('.').ok_or_else(shape)?;
    check_slug(slug).map_err(|problem| format!("{name}: {problem}"))?;
    SECTIONS
        .iter()
        .position(|(key, _)| *key == section)
        .ok_or_else(|| {
            let keys: Vec<&str> = SECTIONS.iter().map(|(key, _)| *key).collect();
            format!(
                "{name}: `{section}` is not a changelog section; use one of {}",
                keys.join(", ")
            )
        })
}

/// The words of a slug are lowercase ASCII letters, digits and inner hyphens,
/// so that two names cannot differ only in case on a case-insensitive file
/// system.
pub fn check_words(words: &str) -> Result<(), String> {
    let valid = !words.is_empty()
        && !words.starts_with('-')
        && !words.ends_with('-')
        && words
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "`{words}` must be a few words in lowercase letters, digits and hyphens"
        ))
    }
}

/// How many random hexadecimal digits end a slug.
pub const ID_DIGITS: usize = 8;

/// A slug is a few words and a random id, `<words>-<id>`. The words alone,
/// or a branch name, are not enough: two open pull requests can choose the
/// same ones, and two branches named `fix/a-b` and `fix-a/b` would too.
pub fn check_slug(slug: &str) -> Result<(), String> {
    check_words(slug)?;
    let identified = slug.rsplit_once('-').is_some_and(|(_, id)| {
        id.len() == ID_DIGITS
            && id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    });
    if identified {
        Ok(())
    } else {
        Err(format!(
            "the slug `{slug}` must end in `-` and {ID_DIGITS} random hexadecimal digits, \
             which keep two pull requests from choosing one name; \
             `cargo run --quiet --example changelog -- new <section> <words>` makes one"
        ))
    }
}

/// Checks a fragment's contents and returns them normalized: `\n` line
/// endings, no leading or trailing blank lines. A fragment holds one or more
/// entries exactly as they will appear in `CHANGELOG.md`.
pub fn check_text(name: &str, raw: &str) -> Result<String, Vec<String>> {
    let text = normalize(raw);
    if text.is_empty() {
        return Err(vec![format!(
            "{name}: is empty; write at least one entry starting with `- `"
        )]);
    }
    let mut problems = Vec::new();
    if !text.starts_with("- ") {
        problems.push(format!(
            "{name}: must start with an entry, a line starting with `- `"
        ));
    }
    for (index, line) in raw.lines().enumerate() {
        let number = index + 1;
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with('#') {
            problems.push(format!(
                "{name}:{number}: is a heading; the release writes the headings, \
                 so name the section in the file name instead"
            ));
        } else if !line.starts_with("- ") && !line.starts_with([' ', '\t']) {
            problems.push(format!(
                "{name}:{number}: is outside any entry; start an entry with `- ` \
                 or indent a continuation line by two spaces"
            ));
        }
        if line.contains('\u{2014}') {
            problems.push(format!(
                "{name}:{number}: has an em dash; the changelog uses none"
            ));
        }
    }
    if problems.is_empty() {
        Ok(text)
    } else {
        Err(problems)
    }
}

/// Reads and checks every fragment in `dir`, sorted by section and then by
/// file name, so the order never depends on the file system. A missing
/// directory holds no fragments. Every problem is reported, not just the
/// first. `README.md` and dotfiles are not fragments and are skipped.
pub fn read_fragments(dir: &Path) -> Result<Vec<Fragment>, Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(vec![format!("read {}: {error}", dir.display())]),
    };
    let mut fragments = Vec::new();
    let mut problems = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                problems.push(format!("read {}: {error}", dir.display()));
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "README.md" || name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        // Not followed: a link would put a file from outside the directory,
        // which a reviewer does not see, into the release.
        if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
            problems.push(format!(
                "{name}: only fragment files belong in {FRAGMENT_DIR}/"
            ));
            continue;
        }
        let section = match parse_name(&name) {
            Ok(section) => section,
            Err(problem) => {
                problems.push(problem);
                continue;
            }
        };
        match fs::read_to_string(&path) {
            Ok(raw) => match check_text(&name, &raw) {
                Ok(text) => fragments.push(Fragment {
                    name,
                    section,
                    text,
                }),
                Err(mut found) => problems.append(&mut found),
            },
            Err(error) => problems.push(format!("{name}: {error}")),
        }
    }
    if !problems.is_empty() {
        problems.sort();
        return Err(problems);
    }
    fragments.sort_by(|a, b| (a.section, &a.name).cmp(&(b.section, &b.name)));
    Ok(fragments)
}

/// Renders fragments as `### <Section>` blocks in [`SECTIONS`] order, each
/// followed by a blank line. Within a section, entries keep the order given,
/// which [`read_fragments`] makes file-name order, one directly under another
/// as the changelog lists them.
pub fn render_sections(fragments: &[Fragment]) -> String {
    let mut out = String::new();
    for (index, (_, heading)) in SECTIONS.iter().enumerate() {
        let entries: Vec<&str> = fragments
            .iter()
            .filter(|fragment| fragment.section == index)
            .map(|fragment| fragment.text.as_str())
            .collect();
        if !entries.is_empty() {
            out.push_str(&format!("### {heading}\n\n{}\n\n", entries.join("\n")));
        }
    }
    out
}

/// Checks the invariant `CHANGELOG.md` keeps between releases: nothing under
/// `## [Unreleased]`, and an `[Unreleased]` compare link the release step can
/// move forward.
pub fn check_changelog(changelog: &str) -> Result<(), String> {
    let lines: Vec<&str> = changelog.lines().collect();
    let (start, end) = unreleased_body(&lines)?;
    if let Some(offset) = lines[start..end]
        .iter()
        .position(|line| !line.trim().is_empty())
    {
        let index = start + offset;
        return Err(format!(
            "{CHANGELOG}:{}: `{}` is under `{UNRELEASED}`, which stays empty between \
             releases. Unreleased changes are fragments in {FRAGMENT_DIR}/ (see \
             CONTRIBUTING.md). Move your own entries with \
             `cargo run --quiet --example changelog -- convert <words>`, where <words> \
             says what your change is, such as `doctor-names-the-ledger`.",
            index + 1,
            lines[index]
        ));
    }
    unreleased_link(&lines).map(|_| ())
}

/// Folds `fragments` into `changelog` as `## [<version>] - <date>`, directly
/// under an empty `## [Unreleased]`, and moves the compare links forward.
/// Refuses, changing nothing, when there is nothing to fold, the changelog
/// breaks its invariant, or the version already has a section.
pub fn fold(
    changelog: &str,
    fragments: &[Fragment],
    version: &str,
    date: &str,
) -> Result<String, String> {
    check_version(version)?;
    check_date(date)?;
    if fragments.is_empty() {
        return Err(format!(
            "{FRAGMENT_DIR}/ holds no fragments, so there is nothing to release"
        ));
    }
    check_changelog(changelog)?;
    let lines: Vec<&str> = changelog.lines().collect();
    let heading = format!("## [{version}]");
    if lines
        .iter()
        .any(|line| line.trim_end() == heading || line.starts_with(&format!("{heading} ")))
    {
        return Err(format!("{CHANGELOG} already has a `{heading}` section"));
    }
    let (start, end) = unreleased_body(&lines)?;
    let (link, base, previous) = unreleased_link(&lines)?;

    let mut out = String::new();
    for line in &lines[..start] {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&format!("\n{heading} - {date}\n\n"));
    out.push_str(&render_sections(fragments));
    for (offset, line) in lines[end..].iter().enumerate() {
        if end + offset == link {
            out.push_str(&format!(
                "{UNRELEASED_LINK}{base}/compare/v{version}...HEAD\n\
                 [{version}]: {base}/compare/v{previous}...v{version}\n"
            ));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    Ok(out)
}

/// Splits a section body into entries, each starting at a `- ` line at the
/// start of a line and keeping its continuation lines, with trailing blank
/// lines dropped.
pub fn split_entries(body: &str) -> Result<Vec<String>, String> {
    let mut entries: Vec<Vec<&str>> = Vec::new();
    for line in body.lines() {
        if line.starts_with("- ") {
            entries.push(vec![line]);
        } else if let Some(entry) = entries.last_mut() {
            entry.push(line);
        } else if !line.trim().is_empty() {
            return Err(format!("`{line}` comes before the first `- ` entry"));
        }
    }
    Ok(entries
        .iter()
        .map(|entry| normalize(&entry.join("\n")))
        .collect())
}

/// Moves the entries under `## [Unreleased]` into fragments named after
/// `slug`, one per section. Returns the changelog with that section emptied
/// and the fragments to write, as `(file name, contents)`. Two headings for
/// the same section are merged into one fragment, in order.
pub fn convert(changelog: &str, slug: &str) -> Result<(String, Vec<(String, String)>), String> {
    check_slug(slug)?;
    let lines: Vec<&str> = changelog.lines().collect();
    let (start, end) = unreleased_body(&lines)?;

    let mut sections: Vec<(usize, Vec<&str>)> = Vec::new();
    for line in &lines[start..end] {
        if let Some(title) = line.strip_prefix("### ") {
            let title = title.trim();
            let index = SECTIONS
                .iter()
                .position(|(_, heading)| heading.eq_ignore_ascii_case(title))
                .ok_or_else(|| {
                    format!("`### {title}` under `{UNRELEASED}` is not a changelog section")
                })?;
            sections.push((index, Vec::new()));
        } else if let Some((_, body)) = sections.last_mut() {
            body.push(line);
        } else if !line.trim().is_empty() {
            return Err(format!(
                "`{line}` under `{UNRELEASED}` is outside any `###` section"
            ));
        }
    }
    if sections.is_empty() {
        return Err(format!("nothing under `{UNRELEASED}` to convert"));
    }

    let mut files: Vec<(String, String)> = Vec::new();
    for (index, body) in sections {
        let entries = split_entries(&body.join("\n"))?;
        if entries.is_empty() {
            continue;
        }
        let name = format!("{slug}.{}.md", SECTIONS[index].0);
        let text = entries.join("\n");
        match files.iter_mut().find(|(existing, _)| *existing == name) {
            Some((_, existing)) => {
                existing.push_str(&text);
                existing.push('\n');
            }
            None => files.push((name, format!("{text}\n"))),
        }
    }
    for (name, text) in &files {
        check_text(name, text).map_err(|problems| problems.join("\n"))?;
    }

    let mut out = String::new();
    for line in &lines[..start] {
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
    for line in &lines[end..] {
        out.push_str(line);
        out.push('\n');
    }
    Ok((out, files))
}

/// Checks the repository at `root` as `cargo test` does and returns how many
/// fragments it holds.
pub fn check(root: &Path) -> Result<usize, Vec<String>> {
    let mut problems = Vec::new();
    let count = match read_fragments(&root.join(FRAGMENT_DIR)) {
        Ok(fragments) => fragments.len(),
        Err(mut found) => {
            problems.append(&mut found);
            0
        }
    };
    match fs::read_to_string(root.join(CHANGELOG)) {
        Ok(changelog) => {
            if let Err(problem) = check_changelog(&changelog) {
                problems.push(problem);
            }
        }
        Err(error) => problems.push(format!("read {CHANGELOG}: {error}")),
    }
    if problems.is_empty() {
        Ok(count)
    } else {
        Err(problems)
    }
}

/// Renders what the next release's sections would be, from the fragments as
/// they stand.
pub fn preview(root: &Path) -> Result<String, String> {
    let fragments =
        read_fragments(&root.join(FRAGMENT_DIR)).map_err(|problems| problems.join("\n"))?;
    if fragments.is_empty() {
        return Ok(format!("{FRAGMENT_DIR}/ holds no fragments."));
    }
    Ok(format!(
        "{UNRELEASED}\n\n{}",
        render_sections(&fragments).trim_end()
    ))
}

/// Writes a fragment's empty file for its author to fill in, and returns its
/// name. The check fails until it holds an entry.
pub fn create(root: &Path, section: &str, slug: &str) -> Result<String, String> {
    let name = format!("{slug}.{section}.md");
    parse_name(&name)?;
    let dir = root.join(FRAGMENT_DIR);
    fs::create_dir_all(&dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(&name))
        .map_err(|error| format!("create {FRAGMENT_DIR}/{name}: {error}"))?;
    Ok(name)
}

/// Replaces `path` with `contents` in one step. They are written to a file
/// beside it and renamed over it only once complete, so a write that fails
/// leaves `path` as it was.
fn replace(path: &Path, contents: &str) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // A dotfile, which is never read as a fragment.
    let staged = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let written = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        if let Ok(metadata) = fs::metadata(path) {
            fs::set_permissions(&staged, metadata.permissions())?;
        }
        fs::rename(&staged, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&staged);
    }
    written
}

/// Whether `changelog`'s section for `version` already holds every entry of
/// `fragments`, each under its own heading: what a fold that could not delete
/// its fragments leaves.
fn already_folded(changelog: &str, fragments: &[Fragment], version: &str) -> bool {
    let heading = format!("## [{version}] ");
    let body = changelog
        .lines()
        .skip_while(|line| !line.starts_with(&heading))
        .skip(1)
        .take_while(|line| !line.starts_with("## "))
        .collect::<Vec<_>>();
    !fragments.is_empty()
        && fragments.iter().all(|fragment| {
            let title = format!("### {}", SECTIONS[fragment.section].1);
            let section = body
                .iter()
                .skip_while(|line| line.trim_end() != title)
                .skip(1)
                .take_while(|line| !line.starts_with("### "))
                .copied()
                .collect::<Vec<_>>()
                .join("\n");
            let released = split_entries(&section).unwrap_or_default();
            split_entries(&fragment.text)
                .is_ok_and(|entries| entries.iter().all(|entry| released.contains(entry)))
        })
}

/// The release step: folds every fragment into `CHANGELOG.md` under
/// `## [<version>] - <date>` and then deletes the fragments, keeping
/// `README.md`. Nothing is written unless every check passes, and no fragment
/// is deleted before the changelog holds it. If some could not be deleted,
/// running the same release again deletes the rest and leaves the changelog
/// alone. Returns the names of the fragments it folded, or only deleted.
pub fn release(root: &Path, version: &str, date: &str) -> Result<Vec<String>, String> {
    let dir = root.join(FRAGMENT_DIR);
    let fragments = read_fragments(&dir).map_err(|problems| problems.join("\n"))?;
    let path = root.join(CHANGELOG);
    let changelog =
        fs::read_to_string(&path).map_err(|error| format!("read {CHANGELOG}: {error}"))?;
    check_version(version)?;
    if !already_folded(&changelog, &fragments, version) {
        let folded = fold(&changelog, &fragments, version, date)?;
        replace(&path, &folded)
            .map_err(|error| format!("write {CHANGELOG}: {error}; nothing was changed"))?;
    }
    let mut names = Vec::new();
    let mut kept = Vec::new();
    for fragment in fragments {
        match fs::remove_file(dir.join(&fragment.name)) {
            Ok(()) => names.push(fragment.name),
            Err(error) => kept.push(format!("{FRAGMENT_DIR}/{}: {error}", fragment.name)),
        }
    }
    if kept.is_empty() {
        Ok(names)
    } else {
        Err(format!(
            "{CHANGELOG} has the {version} section, but these fragments could not be deleted. \
             Run the same release again to delete them, before you edit that section:\n{}",
            kept.join("\n")
        ))
    }
}

/// Moves the entries under `## [Unreleased]` in `CHANGELOG.md` into
/// fragments named after `slug` and empties that section. Refuses, writing
/// nothing, if a fragment of that name already exists. If a write fails, the
/// fragments it wrote are removed again, so the entries are never in both
/// places. Returns the names of the fragments it wrote.
pub fn convert_unreleased(root: &Path, slug: &str) -> Result<Vec<String>, String> {
    let path = root.join(CHANGELOG);
    let changelog =
        fs::read_to_string(&path).map_err(|error| format!("read {CHANGELOG}: {error}"))?;
    let (emptied, files) = convert(&changelog, slug)?;
    let dir = root.join(FRAGMENT_DIR);
    if let Some((name, _)) = files.iter().find(|(name, _)| dir.join(name).exists()) {
        return Err(format!(
            "{FRAGMENT_DIR}/{name} already exists; move these entries into it by hand"
        ));
    }
    fs::create_dir_all(&dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    let mut written: Vec<&str> = Vec::new();
    let result = files
        .iter()
        .try_for_each(|(name, text)| {
            replace(&dir.join(name), text)
                .map_err(|error| format!("write {FRAGMENT_DIR}/{name}: {error}"))?;
            written.push(name);
            Ok(())
        })
        .and_then(|()| {
            replace(&path, &emptied).map_err(|error| format!("write {CHANGELOG}: {error}"))
        });
    if let Err(problem) = result {
        let left: Vec<String> = written
            .iter()
            .filter(|name| fs::remove_file(dir.join(name)).is_err())
            .map(|name| format!("{FRAGMENT_DIR}/{name}"))
            .collect();
        return Err(if left.is_empty() {
            format!("{problem}; nothing was changed")
        } else {
            format!(
                "{problem}; {CHANGELOG} is unchanged, so delete {} before you try again",
                left.join(", ")
            )
        });
    }
    Ok(files.into_iter().map(|(name, _)| name).collect())
}

/// `MAJOR.MINOR.PATCH`, with an optional `-<pre-release>`, as Semantic
/// Versioning writes them: no leading zeros and no empty identifier.
fn check_version(version: &str) -> Result<(), String> {
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let number = |part: &str| digits(part) && (part == "0" || !part.starts_with('0'));
    let core_ok = core.split('.').count() == 3 && core.split('.').all(number);
    let pre_ok = pre.is_none_or(|pre| {
        pre.split('.').all(|part| {
            number(part)
                || (!digits(part)
                    && !part.is_empty()
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
        })
    });
    if core_ok && pre_ok {
        Ok(())
    } else {
        Err(format!(
            "`{version}` is not a version; use MAJOR.MINOR.PATCH, such as 0.7.1"
        ))
    }
}

/// `YYYY-MM-DD`, and a day that exists.
fn check_date(date: &str) -> Result<(), String> {
    let bytes = date.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    let exists = shaped && {
        let number = |range: std::ops::Range<usize>| date[range].parse::<u32>().unwrap_or(0);
        let (year, month, day) = (number(0..4), number(5..7), number(8..10));
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => 0,
        };
        (1..=days).contains(&day)
    };
    if exists {
        Ok(())
    } else {
        Err(format!("`{date}` is not a date; use YYYY-MM-DD"))
    }
}

/// The line range of the Unreleased section's body: from the line after its
/// heading up to the next `## ` heading, or the link block if no release
/// follows.
fn unreleased_body(lines: &[&str]) -> Result<(usize, usize), String> {
    let mut headings = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.trim_end() == UNRELEASED)
        .map(|(index, _)| index);
    let heading = headings
        .next()
        .ok_or_else(|| format!("{CHANGELOG} has no `{UNRELEASED}` heading"))?;
    if headings.next().is_some() {
        return Err(format!(
            "{CHANGELOG} has more than one `{UNRELEASED}` heading"
        ));
    }
    let start = heading + 1;
    let end = lines[start..]
        .iter()
        .position(|line| line.starts_with("## ") || line.starts_with(UNRELEASED_LINK))
        .map_or(lines.len(), |offset| start + offset);
    Ok((start, end))
}

/// Finds `[Unreleased]: <base>/compare/v<previous>...HEAD` and returns its
/// line index, `<base>` and `<previous>`.
fn unreleased_link(lines: &[&str]) -> Result<(usize, String, String), String> {
    let missing = || {
        format!(
            "{CHANGELOG} needs a `{UNRELEASED_LINK}<repository>/compare/v<previous>...HEAD` link"
        )
    };
    let index = lines
        .iter()
        .position(|line| line.starts_with(UNRELEASED_LINK))
        .ok_or_else(missing)?;
    let url = lines[index][UNRELEASED_LINK.len()..].trim();
    let (base, range) = url.split_once("/compare/v").ok_or_else(missing)?;
    let previous = range.strip_suffix("...HEAD").ok_or_else(missing)?;
    Ok((index, base.to_string(), previous.to_string()))
}

/// `\n` line endings, with leading and trailing blank lines removed.
fn normalize(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let first = lines.iter().position(|line| !line.trim().is_empty());
    let last = lines.iter().rposition(|line| !line.trim().is_empty());
    match (first, last) {
        (Some(first), Some(last)) => lines[first..=last].join("\n"),
        _ => String::new(),
    }
}
