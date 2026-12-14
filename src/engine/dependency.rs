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
use std::collections::HashSet;

/// The kind of finding this module makes.
pub const CHANGED_DEPENDENCY: &str = "changed_dependency";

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
const PROSE_EXTENSIONS: &[&str] = &[
    "md", "markdown", "rst", "txt", "adoc", "svg", "lock", "log", "json", "csv", "map", "snap",
];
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
    "module",
    "macro_rules!",
];

/// Another ChangeSet's added code, indexed once so that every plan can be
/// looked up in it without scanning it again. Built before a write takes the
/// ledger's lock, and bounded: a file that adds more lines than any person
/// writes is taken for generated and left out, and so is everything past the
/// line budget.
#[derive(Debug, Default, Clone)]
pub struct CodeIndex {
    files: Vec<FileCode>,
}

#[derive(Debug, Clone)]
struct FileCode {
    lines: Vec<AddedLine>,
    words: HashSet<String>,
    defined: HashSet<String>,
    /// Names an import line brings in by name.
    imported: HashSet<String>,
}

impl CodeIndex {
    /// The most code lines one ChangeSet contributes.
    pub const MOST_LINES: usize = 5_000;
    /// A file adding more code lines than this is taken for generated.
    const MOST_FILE_LINES: usize = 2_000;
    /// Longer lines are cut: minified code says nothing a person wrote.
    const MOST_LINE_CHARACTERS: usize = 400;

    pub fn new(added: Vec<AddedLine>) -> Self {
        // One entry per file, however often commit history lists it, so a name
        // a file defines in one place is known wherever the file uses it.
        let mut by_file: std::collections::BTreeMap<String, Vec<AddedLine>> =
            std::collections::BTreeMap::new();
        for mut line in added.into_iter().filter(is_code) {
            if line.text.len() > Self::MOST_LINE_CHARACTERS {
                let cut = (0..=Self::MOST_LINE_CHARACTERS)
                    .rev()
                    .find(|at| line.text.is_char_boundary(*at))
                    .unwrap_or(0);
                line.text.truncate(cut);
            }
            by_file.entry(line.file.clone()).or_default().push(line);
        }
        let mut files = Vec::new();
        let mut budget = Self::MOST_LINES;
        for (_, lines) in by_file {
            if lines.len() > Self::MOST_FILE_LINES || lines.len() > budget {
                continue;
            }
            budget -= lines.len();
            let mut words = HashSet::new();
            let mut defined = HashSet::new();
            let mut imported = HashSet::new();
            for line in &lines {
                let import = is_import(&line.text);
                for word in line
                    .text
                    .split(|character: char| !is_name_character(character))
                    .filter(|word| word.len() >= 3)
                {
                    if !words.contains(word) {
                        words.insert(word.to_string());
                    }
                    if import {
                        imported.insert(word.to_string());
                    } else if defines(&line.text, word) {
                        defined.insert(word.to_string());
                    }
                }
            }
            files.push(FileCode {
                lines,
                words,
                defined,
                imported,
            });
        }
        Self { files }
    }

    /// How many code lines are indexed.
    pub fn len(&self) -> usize {
        self.files.iter().map(|file| file.lines.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Where `code` uses a name that `changed` renames, removes, replaces,
/// migrates or modifies, once per changed scope.
///
/// Scopes `own` meets are skipped: work changing the same thing is a
/// same-scope collision, which the scope comparison already reports. A file
/// that defines the name itself is taken to mean its own. A name is counted
/// only where it can be told apart: the file imports it by name, names its
/// module or class, or the name is distinctive on its own.
pub fn uses_of_changed_names(
    changed: &[ScopeClaim],
    own: &[ScopeClaim],
    code: &CodeIndex,
) -> Vec<NameUse> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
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
        if !seen.insert((name.clone(), container.clone())) {
            continue;
        }
        let used = code.files.iter().find_map(|file| {
            if !file.words.contains(&name) || file.defined.contains(&name) {
                return None;
            }
            let told_apart = distinctive(&name)
                || file.imported.contains(&name)
                || container
                    .as_deref()
                    .is_some_and(|container| file.words.contains(container));
            if !told_apart {
                return None;
            }
            // The line that runs it says more than the one importing it.
            let uses = || file.lines.iter().filter(|line| has_word(&line.text, &name));
            uses()
                .find(|line| !is_import(&line.text))
                .or_else(|| uses().next())
        });
        if let Some(line) = used {
            found.push(NameUse {
                change: claim.clone(),
                name,
                seen: line.clone(),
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
        kind: CHANGED_DEPENDENCY.to_string(),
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

/// Names made of several words that nearly every codebase has.
const COMMON_NAMES: &[&str] = &[
    "to_string",
    "to_dict",
    "to_json",
    "to_list",
    "from_dict",
    "from_json",
    "as_dict",
    "as_str",
    "created_at",
    "updated_at",
    "deleted_at",
    "get_name",
    "set_name",
    "get_value",
    "set_value",
    "get_data",
    "is_valid",
    "is_empty",
    "set_up",
    "tear_down",
    "setup_method",
    "teardown_method",
    "setup_class",
    "teardown_class",
    "toString",
    "hashCode",
    "getName",
    "setName",
    "getValue",
    "setValue",
    "getData",
    "isEmpty",
    "isValid",
    "getId",
    "setId",
    "valueOf",
    "toJSON",
    "fromJSON",
    "forEach",
    "addEventListener",
    "componentDidMount",
    "getElementById",
    "querySelector",
];

/// Whether a name says what it refers to without its module or class:
/// `get_quantile` and `PaymentService` do; `first`, `setUp`, `constructor`
/// and `to_string` do not.
fn distinctive(name: &str) -> bool {
    let inner = name.trim_matches('_');
    let humps = inner
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase());
    (inner.contains('_') || humps) && inner.len() >= 8 && !COMMON_NAMES.contains(&inner)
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

/// Whether a line defines `name`, as opposed to using it: after a defining
/// word, `def total(` or `class Cart`; bound to a value that does not mention
/// it, `let total = 0`; or as a method head that opens a block,
/// `public String total() {`. An import is a use.
fn defines(text: &str, name: &str) -> bool {
    if is_import(text) {
        return false;
    }
    word_positions(text, name).any(|at| {
        let before = &text[..at];
        let after = text[at + name.len()..].trim_start();
        match before.split_whitespace().next_back() {
            Some(word) if BINDING_WORDS.contains(&word) => after
                .strip_prefix('=')
                .is_some_and(|value| !value.starts_with('=') && !has_word(value, name)),
            Some(word) if DEFINING_WORDS.contains(&word) => true,
            previous => {
                let opens_block = text.trim_end().ends_with('{') && !text.contains('=');
                let head = previous.is_none_or(|word| {
                    !CONTROL_WORDS.contains(&word)
                        && word
                            .chars()
                            .next_back()
                            .is_some_and(|last| is_name_character(last) || ")*>]".contains(last))
                });
                after.starts_with('(') && opens_block && head && !before.ends_with('.')
            }
        }
    })
}

/// Words that bind a name to a value; whether that defines it depends on the
/// value.
const BINDING_WORDS: &[&str] = &["const", "let", "var", "val", "mut"];
const CONTROL_WORDS: &[&str] = &[
    "if", "while", "for", "return", "else", "switch", "match", "new", "await", "case", "elif",
    "and", "or", "not", "in",
];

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
        uses_of_changed_names(changed, own, &CodeIndex::new(added.to_vec()))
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
        let added = lines(
            "report.py",
            "from strutils import cardinalize\nx = cardinalize('item', 2)\n",
        );
        let used = uses_of_changed_names(
            &changer.scopes,
            &user.scopes,
            &CodeIndex::new(added.clone()),
        );
        let finding = changed_dependency_finding(&changer, &user, &used[0]);
        assert_eq!(finding.severity, "MEDIUM");
        assert_eq!(finding.evidence["asserted"], false);
        assert_eq!(finding.evidence["used_in"]["file"], "report.py");
        assert!(finding.explanation.contains("report.py:2"));
    }

    /// Found in review. Commit history can list one file in several places,
    /// and a function the work defines there is its own however far apart
    /// the definition and the call are.
    #[test]
    fn a_file_listed_in_several_places_is_one_file() {
        let changed = [claim("symbol:stats.get_quantile", Operation::Rename)];
        let mut added = lines("report.py", "def get_quantile(q):\n    return q\n");
        added.extend(lines("other.py", "x = 1\n"));
        added.extend(lines("report.py", "y = get_quantile(5)\n"));
        assert!(names(&changed, &[], &added).is_empty());
    }

    /// Names every codebase has are not taken for a use of the one that
    /// changes, unless the file names its class or imports it.
    #[test]
    fn ordinary_names_need_their_class_or_an_import() {
        for (key, file, text) in [
            (
                "symbol:Money::to_string",
                "app.rs",
                "let s = addr.to_string();",
            ),
            (
                "symbol:Cart::constructor",
                "cart.js",
                "  constructor(items) {\n    this.items = items;",
            ),
            (
                "symbol:Report::description",
                "app.py",
                "print(item.description)",
            ),
            (
                "symbol:CartTest::setUp",
                "other_test.py",
                "    def run(self):\n        self.setUp()",
            ),
            (
                "symbol:User::created_at",
                "invoice.rb",
                "puts invoice.created_at",
            ),
        ] {
            assert!(
                names(&[claim(key, Operation::Rename)], &[], &lines(file, text)).is_empty(),
                "{key} matched {text}"
            );
        }
        let with_class = lines(
            "pay.rs",
            "use crate::money::Money;\nlet s = Money::new(1).to_string();",
        );
        assert_eq!(
            names(
                &[claim("symbol:Money::to_string", Operation::Rename)],
                &[],
                &with_class
            ),
            ["to_string:2"]
        );
    }

    /// A line that binds the result of calling the name uses it; a method head
    /// that opens a block defines it.
    #[test]
    fn bindings_and_method_heads_are_told_apart() {
        for text in [
            "const getQuantile = require('./stats').getQuantile;\ngetQuantile(5);",
            "let total_price = cart.total_price();",
        ] {
            let name = if text.contains("getQuantile") {
                "getQuantile"
            } else {
                "total_price"
            };
            let key = format!("symbol:Stats::{name}");
            assert_eq!(
                names(
                    &[claim(&key, Operation::Rename)],
                    &[],
                    &lines("use.js", text)
                )
                .len(),
                1,
                "{text}"
            );
        }
        for text in [
            "public String getQuantile(int q) {",
            "func (s *Stats) getQuantile(q int) float64 {",
            "  getQuantile(q) {",
        ] {
            assert!(
                names(
                    &[claim("symbol:Stats::getQuantile", Operation::Rename)],
                    &[],
                    &lines("own.java", text)
                )
                .is_empty(),
                "{text}"
            );
        }
    }

    /// A ChangeSet's code is bounded: generated files and minified lines are
    /// left out, so one large publish cannot hold the ledger for long.
    #[test]
    fn the_index_is_bounded() {
        let mut added = lines("big.py", &"x = 1\n".repeat(CodeIndex::MOST_FILE_LINES + 1));
        added.extend(lines("small.py", "y = get_quantile(2)"));
        let index = CodeIndex::new(added);
        assert_eq!(index.len(), 1);
        let long = lines("long.js", &format!("{}get_quantile(1)", "a".repeat(10_000)));
        assert!(CodeIndex::new(long).files[0].lines[0].text.len() <= 400);
    }
}
