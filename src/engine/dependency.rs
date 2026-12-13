//! Finding new code that relies on something another open plan changes.
//!
//! Two plans can break each other without sharing a scope: one renames a
//! function, the other writes a new caller of it. Both merge cleanly and the
//! result does not run. A plan can say what it relies on with the `use`
//! operation; this module covers the plans that do not, by looking for the
//! changed name in the lines the other work added.
//!
//! It matches names as text, never resolves them, and needs no language
//! adapter. So every finding is a candidate: MEDIUM, never asserted, with the
//! line it saw. Where a name is too ordinary to mean anything on its own it
//! stays silent rather than guess.

use super::conflict::{IntentCandidate, nesting};
use crate::protocol::{ConflictFinding, Operation, Scope, ScopeClaim};
use serde_json::json;
use std::collections::{HashMap, HashSet};

/// One line a ChangeSet adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedLine {
    pub file: String,
    pub line: u64,
    pub text: String,
}

/// A changed name seen in another ChangeSet's added code.
#[derive(Debug, Clone, PartialEq)]
pub struct NameUse {
    /// The scope and operation of the plan that changes the name.
    pub change: ScopeClaim,
    pub name: String,
    pub seen: AddedLine,
}

/// Files whose text mentions code without running it.
const PROSE_EXTENSIONS: &[&str] = &["md", "markdown", "rst", "txt", "adoc", "svg", "lock", "log"];
const COMMENT_MARKERS: &[&str] = &["//", "# ", "* ", "/*", "-- ", "<!--", ";;"];
const DEFINING_WORDS: &[&str] = &[
    "def",
    "fn",
    "func",
    "function",
    "class",
    "struct",
    "enum",
    "interface",
    "trait",
    "type",
    "const",
    "let",
    "var",
    "val",
    "module",
    "macro_rules!",
];

/// Where `added` uses a name that `changed` renames, removes, replaces,
/// migrates or modifies, once per changed scope.
///
/// Nothing is reported for a scope `own` also declares: the two plans already
/// meet there and the ordinary rules compare them.
pub fn uses_of_changed_names(
    changed: &[ScopeClaim],
    own: &[ScopeClaim],
    added: &[AddedLine],
) -> Vec<NameUse> {
    let mut by_file: HashMap<&str, Vec<&AddedLine>> = HashMap::new();
    for line in added.iter().filter(|line| is_code(line)) {
        by_file.entry(&line.file).or_default().push(line);
    }
    let mut files: Vec<_> = by_file.into_iter().collect();
    files.sort_by_key(|(file, _)| *file);
    let mut found = Vec::new();
    let mut seen_names = HashSet::new();
    for claim in changed {
        if matches!(
            claim.operation,
            Operation::Use | Operation::Add | Operation::Extend
        ) || own.iter().any(|mine| meets(&mine.scope, &claim.scope))
        {
            continue;
        }
        let Some((name, container)) = changed_name(&claim.scope) else {
            continue;
        };
        if !seen_names.insert(name.clone()) {
            continue;
        }
        let used = files.iter().find_map(|(_, lines)| {
            // A file that defines the name itself means its own.
            if lines.iter().any(|line| defines(&line.text, &name)) {
                return None;
            }
            let told_apart = distinctive(&name)
                || container.as_deref().is_some_and(|container| {
                    lines.iter().any(|line| has_word(&line.text, container))
                });
            if !told_apart {
                return None;
            }
            // The line that runs it says more than the one importing it.
            let uses = || lines.iter().filter(|line| has_word(&line.text, &name));
            uses()
                .find(|line| !is_import(&line.text))
                .or_else(|| uses().next())
        });
        if let Some(line) = used {
            found.push(NameUse {
                change: claim.clone(),
                name,
                seen: (*line).clone(),
            });
        }
    }
    found
}

/// The finding for one [`NameUse`]. `changer` is the plan changing the name,
/// `user` the one whose code relies on it.
pub fn changed_dependency_finding(
    changer: &IntentCandidate,
    user: &IntentCandidate,
    used: &NameUse,
) -> ConflictFinding {
    let operation = used.change.operation.as_str();
    ConflictFinding {
        kind: "changed_dependency".to_string(),
        severity: "MEDIUM".to_string(),
        score: 0.8,
        source_intent_id: Some(changer.id.clone()),
        target_intent_id: user.id.clone(),
        scope: Some(used.change.scope.clone()),
        explanation: format!(
            "One intent will {operation} `{}`, and code the other added uses `{}` at {}:{}. They can merge without a Git conflict and still break.",
            used.change.scope.key, used.name, used.seen.file, used.seen.line
        ),
        suggestion: format!(
            "Agree what `{}` will look like afterwards, then build the code that uses it on that version: merge or rebase onto the changing branch before finishing, or wait until it lands. This is a heuristic suggestion, not an automatic design decision.",
            used.change.scope.key
        ),
        evidence: json!({
            "rule": "FM-C006",
            "asserted": false,
            "detected_before_code": false,
            "operation": operation,
            "name": used.name,
            "used_in": { "file": used.seen.file, "line": used.seen.line, "text": excerpt(&used.seen.text) },
        }),
    }
}

/// The name a scope changes, and the module or class it belongs to. `None`
/// for kinds whose keys are not names found in code.
fn changed_name(scope: &Scope) -> Option<(String, Option<String>)> {
    let key = scope.key.trim().trim_end_matches("()");
    match scope.kind.to_ascii_lowercase().as_str() {
        "env" => is_name(key).then(|| (key.to_string(), None)),
        "symbol" => {
            let mut parts = key
                .rsplit([':', '.', '\\', '/', '#'])
                .filter(|part| !part.is_empty());
            let name = parts.next().filter(|name| is_name(name))?;
            let container = parts.next().filter(|part| is_name(part));
            Some((name.to_string(), container.map(str::to_string)))
        }
        _ => None,
    }
}

fn is_name(text: &str) -> bool {
    text.len() >= 3
        && !text.starts_with(|character: char| character.is_ascii_digit())
        && text.chars().all(is_name_character)
}

fn is_name_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Whether a name says what it refers to without its module: `get_quantile`
/// and `PaymentService` do, `first` and `update` do not.
fn distinctive(name: &str) -> bool {
    let inner = name.trim_matches('_');
    let humps = inner
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase());
    inner.contains('_') || humps || inner.len() >= 10
}

fn meets(mine: &Scope, changed: &Scope) -> bool {
    mine.canonical() == changed.canonical()
        || nesting(mine, changed).is_some()
        || nesting(changed, mine).is_some()
}

fn is_code(line: &AddedLine) -> bool {
    let extension = line.file.rsplit_once('.').map_or("", |(_, end)| end);
    let text = line.text.trim_start();
    !PROSE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        && !COMMENT_MARKERS
            .iter()
            .any(|marker| text.starts_with(marker))
}

fn is_import(text: &str) -> bool {
    let text = text.trim_start();
    ["import ", "from ", "use ", "#include", "require"]
        .iter()
        .any(|start| text.starts_with(start))
}

fn has_word(text: &str, word: &str) -> bool {
    word_positions(text, word).next().is_some()
}

fn word_positions<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(word).filter_map(move |(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        (!before.is_some_and(is_name_character) && !after.is_some_and(is_name_character))
            .then_some(at)
    })
}

fn defines(text: &str, name: &str) -> bool {
    word_positions(text, name).any(|at| {
        text[..at]
            .split_whitespace()
            .next_back()
            .is_some_and(|word| DEFINING_WORDS.contains(&word))
    })
}

fn excerpt(text: &str) -> String {
    text.trim().chars().take(160).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(value: &str, operation: Operation) -> ScopeClaim {
        ScopeClaim::new(Scope::parse(value).unwrap(), operation)
    }

    fn lines(file: &str, text: &str) -> Vec<AddedLine> {
        text.lines()
            .enumerate()
            .map(|(index, text)| AddedLine {
                file: file.to_string(),
                line: index as u64 + 1,
                text: text.to_string(),
            })
            .collect()
    }

    fn names(changed: &[ScopeClaim], own: &[ScopeClaim], added: &[AddedLine]) -> Vec<String> {
        uses_of_changed_names(changed, own, added)
            .into_iter()
            .map(|used| format!("{}:{}", used.name, used.seen.line))
            .collect()
    }

    #[test]
    fn a_new_caller_of_a_renamed_function_is_found_at_the_line_that_calls_it() {
        let added = lines(
            "pkg/report.py",
            "from pkg.strutils import cardinalize\n\ndef describe(n):\n    return cardinalize('item', n)\n",
        );
        for operation in [
            Operation::Rename,
            Operation::Remove,
            Operation::Replace,
            Operation::Migrate,
            Operation::Modify,
        ] {
            for key in [
                "symbol:cardinalize",
                "symbol:pkg.strutils.cardinalize",
                "symbol:pkg.strutils::cardinalize",
                "symbol:strutils.cardinalize()",
            ] {
                assert_eq!(
                    names(&[claim(key, operation)], &[], &added),
                    ["cardinalize:4"],
                    "{key} {}",
                    operation.as_str()
                );
            }
        }
    }

    #[test]
    fn work_that_leaves_the_name_as_it_was_is_not_reported() {
        let added = lines("a.py", "total = get_quantile(5)\n");
        for operation in [Operation::Add, Operation::Extend, Operation::Use] {
            assert!(
                names(
                    &[claim("symbol:Stats::get_quantile", operation)],
                    &[],
                    &added
                )
                .is_empty()
            );
        }
    }

    #[test]
    fn independent_work_is_not_reported() {
        let changed = [
            claim("symbol:strutils.slugify", Operation::Modify),
            claim("symbol:PaymentService::charge", Operation::Rename),
            claim("file:src/payments.py", Operation::Remove),
        ];
        let added = lines(
            "src/orders.py",
            "def total(order):\n    return sum(order.lines)\n",
        );
        assert!(names(&changed, &[], &added).is_empty());
        // A longer word that contains the name is another name.
        let added = lines("a.py", "my_slugify_all(x)\nslugifyer(y)\n");
        assert!(names(&changed, &[], &added).is_empty());
    }

    #[test]
    fn an_ordinary_name_needs_its_module_beside_it() {
        let changed = [claim("symbol:mathutils.ceil", Operation::Modify)];
        let alone = lines("a.py", "size = ceil(x)\n");
        assert!(names(&changed, &[], &alone).is_empty());
        let imported = lines("a.py", "from pkg.mathutils import ceil\nsize = ceil(x)\n");
        assert_eq!(names(&changed, &[], &imported), ["ceil:2"]);
        // The module in another file says nothing about this one.
        let mut apart = lines("b.py", "import mathutils\n");
        apart.extend(lines("a.py", "size = ceil(x)\n"));
        assert!(names(&changed, &[], &apart).is_empty());
    }

    #[test]
    fn prose_comments_and_own_definitions_are_not_uses() {
        let changed = [claim("symbol:strutils.cardinalize", Operation::Rename)];
        for (file, text) in [
            ("README.md", "Call cardinalize(x).\n"),
            ("a.py", "# cardinalize used to do this\n"),
            ("a.rs", "// see cardinalize\n"),
            (
                "a.py",
                "def cardinalize(n):\n    return n\nx = cardinalize(2)\n",
            ),
        ] {
            assert!(
                names(&changed, &[], &lines(file, text)).is_empty(),
                "{text}"
            );
        }
    }

    #[test]
    fn a_scope_both_plans_declare_is_left_to_the_ordinary_rules() {
        let changed = [claim("symbol:Stats::get_quantile", Operation::Rename)];
        let added = lines("a.py", "stats.get_quantile(5)\n");
        for own in ["symbol:Stats::get_quantile", "symbol:Stats"] {
            for operation in [Operation::Use, Operation::Modify] {
                assert!(names(&changed, &[claim(own, operation)], &added).is_empty());
            }
        }
        assert_eq!(
            names(&changed, &[claim("symbol:Report", Operation::Add)], &added),
            ["get_quantile:1"]
        );
    }

    #[test]
    fn a_finding_is_a_candidate_that_shows_the_line_it_saw() {
        let changer = IntentCandidate {
            id: "int_a".into(),
            summary: "Rename".into(),
            scopes: vec![claim("symbol:strutils.cardinalize", Operation::Rename)],
        };
        let user = IntentCandidate {
            id: "int_b".into(),
            summary: "Report".into(),
            scopes: vec![],
        };
        let added = lines("report.py", "x = cardinalize('item', 2)\n");
        let used = uses_of_changed_names(&changer.scopes, &user.scopes, &added);
        let finding = changed_dependency_finding(&changer, &user, &used[0]);
        assert_eq!(finding.severity, "MEDIUM");
        assert_eq!(finding.evidence["asserted"], false);
        assert_eq!(finding.evidence["used_in"]["file"], "report.py");
        assert!(finding.explanation.contains("report.py:1"));
    }
}
