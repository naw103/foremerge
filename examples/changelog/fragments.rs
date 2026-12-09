//! Changelog fragments: each user-visible change adds one file under
//! `changelog.d/`, and the release commit folds them into `CHANGELOG.md`.
//! When every branch added its entries under `## [Unreleased]` instead, any
//! two pull requests in flight edited the same lines and conflicted in Git,
//! however independent their changes. Separate files cannot.
//!
//! The format is documented in `CONTRIBUTING.md`. This module is shared by
//! `examples/changelog/main.rs`, which contributors and the release checklist
//! run, and `tests/changelog_fragments.rs`, which `cargo test`, and so
//! `make verify` and CI, run. It uses the standard library only.

use std::fs;
use std::io::ErrorKind;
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

/// A slug is lowercase ASCII letters, digits and inner hyphens, so that two
/// branches cannot pick names that differ only in case on a case-insensitive
/// file system.
pub fn check_slug(slug: &str) -> Result<(), String> {
    let valid = !slug.is_empty()
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "the slug `{slug}` must be lowercase letters, digits and hyphens: \
             your branch name with `/` replaced by `-`"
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
        if !path.is_file() {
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
             CONTRIBUTING.md). Move these with \
             `cargo run --quiet --example changelog -- convert <slug>`, where <slug> \
             is your branch name with `/` replaced by `-`.",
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

/// The release step: folds every fragment into `CHANGELOG.md` under
/// `## [<version>] - <date>` and then deletes the fragments, keeping
/// `README.md`. Nothing is written unless every check passes. Returns the
/// names of the fragments it folded.
pub fn release(root: &Path, version: &str, date: &str) -> Result<Vec<String>, String> {
    let dir = root.join(FRAGMENT_DIR);
    let fragments = read_fragments(&dir).map_err(|problems| problems.join("\n"))?;
    let path = root.join(CHANGELOG);
    let changelog =
        fs::read_to_string(&path).map_err(|error| format!("read {CHANGELOG}: {error}"))?;
    let folded = fold(&changelog, &fragments, version, date)?;
    fs::write(&path, folded).map_err(|error| format!("write {CHANGELOG}: {error}"))?;
    let mut names = Vec::new();
    for fragment in fragments {
        fs::remove_file(dir.join(&fragment.name))
            .map_err(|error| format!("remove {FRAGMENT_DIR}/{}: {error}", fragment.name))?;
        names.push(fragment.name);
    }
    Ok(names)
}

/// Moves the entries under `## [Unreleased]` in `CHANGELOG.md` into
/// fragments named after `slug` and empties that section. Refuses, writing
/// nothing, if a fragment of that name already exists. Returns the names of
/// the fragments it wrote.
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
    for (name, text) in &files {
        fs::write(dir.join(name), text)
            .map_err(|error| format!("write {FRAGMENT_DIR}/{name}: {error}"))?;
    }
    fs::write(&path, emptied).map_err(|error| format!("write {CHANGELOG}: {error}"))?;
    Ok(files.into_iter().map(|(name, _)| name).collect())
}

/// `MAJOR.MINOR.PATCH`, with an optional `-<pre-release>`.
fn check_version(version: &str) -> Result<(), String> {
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    let core_ok = parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    let pre_ok = pre.is_none_or(|pre| {
        !pre.is_empty()
            && pre
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
    });
    if core_ok && pre_ok {
        Ok(())
    } else {
        Err(format!(
            "`{version}` is not a version; use MAJOR.MINOR.PATCH, such as 0.7.1"
        ))
    }
}

/// `YYYY-MM-DD`.
fn check_date(date: &str) -> Result<(), String> {
    let bytes = date.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    let shaped = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && digits(0..4)
        && digits(5..7)
        && digits(8..10);
    let in_range = shaped
        && matches!(date[5..7].parse::<u8>(), Ok(1..=12))
        && matches!(date[8..10].parse::<u8>(), Ok(1..=31));
    if in_range {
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
