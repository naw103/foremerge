pub use crate::protocol::ConflictFinding;
use crate::protocol::{Interaction, Operation, Scope, ScopeClaim, ScopeOverlapView};
use regex::Regex;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

static REPLACE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:replace|swap(?:\s+out)?|supersede)\s+([A-Za-z_][A-Za-z0-9_:.-]*)\s+(?:with|for|by)\s+([A-Za-z_][A-Za-z0-9_:.-]*)",
    )
    .expect("valid replace regex")
});
static ADD_SUPPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:add|introduce|implement)\s+([A-Za-z_][A-Za-z0-9_:.-]*)\s+support\s+(?:to|for|in)\s+([A-Za-z_][A-Za-z0-9_:.-]*)",
    )
    .expect("valid support regex")
});
static IDENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)+|[A-Z][A-Za-z0-9_]*)\b")
        .expect("valid identifier regex")
});
static BACKTICK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`([A-Za-z_][A-Za-z0-9_:.-]*)`").expect("valid backtick regex"));

/// English sentence-starters and connectives that IDENT_RE can match at the
/// start of a sentence but that are never code identifiers.
const SUBJECT_STOPLIST: &[&str] = &[
    "a", "add", "after", "all", "also", "an", "and", "any", "as", "at", "before", "both", "but",
    "by", "do", "does", "each", "ensure", "first", "fix", "for", "from", "if", "in", "it", "its",
    "keep", "make", "new", "next", "no", "none", "not", "note", "now", "of", "on", "once", "only",
    "or", "our", "second", "so", "some", "the", "then", "these", "they", "this", "those", "thus",
    "to", "update", "use", "we", "when", "while", "with", "yes",
];

#[derive(Debug, Clone)]
pub struct IntentCandidate {
    pub id: String,
    pub summary: String,
    pub scopes: Vec<ScopeClaim>,
}

#[derive(Debug, Clone)]
struct Inference {
    subject: Option<String>,
    destination: Option<String>,
    added_variant: Option<String>,
}

fn infer(summary: &str, scopes: &[Scope]) -> Inference {
    if let Some(captures) = REPLACE_RE.captures(summary) {
        return Inference {
            subject: captures.get(1).map(|value| value.as_str().to_string()),
            destination: captures.get(2).map(|value| value.as_str().to_string()),
            added_variant: None,
        };
    }
    if let Some(captures) = ADD_SUPPORT_RE.captures(summary) {
        return Inference {
            subject: captures.get(2).map(|value| value.as_str().to_string()),
            destination: None,
            added_variant: captures.get(1).map(|value| value.as_str().to_string()),
        };
    }

    Inference {
        subject: select_subject(summary, scopes),
        destination: None,
        added_variant: None,
    }
}

/// Nouns naming an artefact whose removal or rename never changes the contract
/// of the thing it belongs to. Deleting a test, retiring a feature flag, or
/// dropping a debug counter is not destroying the component the artefact is
/// named after, so a destructive verb governing one of these must not be read
/// as a threat to a shared semantic scope. This list is deliberately small and
/// closed: it names peripheral artefacts, which are a stable category, rather
/// than trying to enumerate destructive verbs, which are not.
const PERIPHERAL_ARTIFACTS: &[&str] = &[
    "test",
    "tests",
    "spec",
    "specs",
    "benchmark",
    "benchmarks",
    "fixture",
    "fixtures",
    "mock",
    "mocks",
    "stub",
    "stubs",
    "flag",
    "flags",
    "counter",
    "counters",
    "metric",
    "metrics",
    "log",
    "logs",
    "logging",
    "comment",
    "comments",
    "docstring",
    "todo",
    "variable",
    "variables",
    "import",
    "imports",
    "dead",
    "unused",
    "lint",
    "typo",
    "whitespace",
];

/// Words that end the phrase a verb governs. Everything after one of these
/// describes where the work happens, not what is being changed, so
/// `drop the unused debug counter from ThumbnailCache` governs the counter
/// and merely mentions the cache.
const OBJECT_BOUNDARY: &[&str] = &[
    "in",
    "into",
    "inside",
    "within",
    "from",
    "to",
    "onto",
    "on",
    "at",
    "for",
    "with",
    "by",
    "under",
    "behind",
    "across",
    "over",
    "around",
    "guarding",
    "protecting",
    "covering",
    "so",
    "then",
    "and",
];

/// Words that name the same entity as the identifier immediately before them,
/// so `the users.email column` and `the PaymentService class` still refer to
/// the scope itself rather than to something merely named after it.
const TRANSPARENT_HEAD: &[&str] = &[
    "class",
    "service",
    "module",
    "struct",
    "type",
    "interface",
    "component",
    "implementation",
    "impl",
    "object",
    "model",
    "entity",
    "record",
    "table",
    "column",
    "field",
    "api",
    "endpoint",
    "abstraction",
    "layer",
];

/// Words that carry no noun of their own and so never end a governed phrase.
const PHRASE_FILLER: &[&str] = &[
    "a",
    "an",
    "the",
    "its",
    "their",
    "our",
    "all",
    "any",
    "some",
    "this",
    "that",
    "these",
    "those",
    "legacy",
    "old",
    "new",
    "existing",
    "current",
    "obsolete",
    "flaky",
    "confusing",
    "local",
    "debug",
];

/// The phrase a destructive verb governs: everything after the first
/// destructive keyword, stopping at a clause boundary or punctuation. Returns
/// words in their original case so scope identifiers stay comparable.
fn governed_phrase(summary: &str, operation: Operation) -> Option<Vec<String>> {
    if !operation.destructive() {
        return None;
    }
    let keywords = OPERATION_BUCKETS
        .iter()
        .find(|(bucket, _)| *bucket == operation)
        .map(|(_, keywords)| *keywords)?;

    let trim = |word: &str| {
        word.trim_matches(|character: char| {
            !character.is_ascii_alphanumeric()
                && character != '.'
                && character != '_'
                && character != ':'
        })
        .to_string()
    };

    let mut phrase = Vec::new();
    let mut seen_verb = false;
    for raw in summary.split_whitespace() {
        let word = trim(raw);
        if word.is_empty() {
            continue;
        }
        let lowered = word.to_ascii_lowercase();
        if !seen_verb {
            seen_verb = keywords.contains(&lowered.as_str());
            continue;
        }
        if OBJECT_BOUNDARY.contains(&lowered.as_str()) {
            break;
        }
        phrase.push(word);
        // A sentence or clause ending closes the phrase.
        if raw.ends_with([',', ';', '.', ')']) {
            break;
        }
    }
    if !seen_verb || phrase.is_empty() {
        return None;
    }
    Some(phrase)
}

/// Infer an operation from prose, for CLI callers who did not declare one.
///
/// A destructive reading is withdrawn when the verb governs only a peripheral
/// artefact, or when the scope is merely a modifier inside the phrase it
/// governs: "Delete the flaky ThumbnailCache benchmark test" destroys a test,
/// not the cache. Such an intent still changes the scope, so it degrades to
/// `Modify` rather than disappearing.
pub fn infer_operation(summary: &str, scope: &Scope) -> Option<Operation> {
    let operation = classify_operation(summary)?;
    if operation.destructive()
        && (destructive_object_is_peripheral(summary, operation)
            || scope_is_modifier_in_object(summary, operation, scope))
    {
        return Some(Operation::Modify);
    }
    Some(operation)
}

/// Does the destructive verb govern only a peripheral artefact?
///
/// `Delete the flaky ThumbnailCache benchmark test` destroys a test, not the
/// cache. Used to hold back the HIGH replace-versus-extend finding without
/// silencing the pair: the caller still reports the overlap at MEDIUM.
fn destructive_object_is_peripheral(summary: &str, operation: Operation) -> bool {
    let Some(phrase) = governed_phrase(summary, operation) else {
        return false;
    };
    phrase
        .iter()
        .any(|word| PERIPHERAL_ARTIFACTS.contains(&word.to_ascii_lowercase().as_str()))
}

/// Is the shared scope only a modifier inside the governed phrase?
///
/// `Move the ThumbnailCache eviction loop into a background task` governs the
/// loop; `ThumbnailCache` qualifies which loop. The scope counts as the real
/// object only when nothing but transparent head nouns follows it.
fn scope_is_modifier_in_object(summary: &str, operation: Operation, scope: &Scope) -> bool {
    let Some(phrase) = governed_phrase(summary, operation) else {
        return false;
    };
    let scope_tokens = tokenize(&scope.key);
    let Some(position) = phrase.iter().rposition(|word| {
        // Require the word to carry the whole key. A partial token hit
        // ("payment" against `PaymentService`) is a topical match, not a
        // naming of the scope, and must not suppress anything.
        !scope_tokens.is_empty() && scope_tokens.is_subset(&tokenize(word))
    }) else {
        // The scope is not inside the governed phrase at all, so this rule
        // does not apply and must not suppress anything.
        return false;
    };
    phrase[position + 1..].iter().any(|word| {
        let lowered = word.to_ascii_lowercase();
        !TRANSPARENT_HEAD.contains(&lowered.as_str()) && !PHRASE_FILLER.contains(&lowered.as_str())
    })
}

/// Operation buckets in destructive-priority order: a destructive keyword
/// anywhere in the summary outranks additive phrasing around it, so "Add a
/// migration to drop the legacy users.email column" classifies as remove.
/// This deliberately errs toward higher severity, because under-flagging
/// destructive work is strictly worse than a cosmetic operation label.
const OPERATION_BUCKETS: &[(Operation, &[&str])] = &[
    (
        Operation::Replace,
        &[
            "replace",
            "rewrite",
            "supersede",
            "swap",
            "consolidate",
            "unify",
            "standardize",
            "standardise",
            "collapse",
            "reimplement",
            "overhaul",
        ],
    ),
    (
        Operation::Remove,
        &[
            "remove",
            "delete",
            "drop",
            "retire",
            "deprecate",
            "sunset",
            "decommission",
            "eliminate",
        ],
    ),
    (Operation::Rename, &["rename", "move"]),
    (Operation::Migrate, &["migrate", "convert"]),
    (
        Operation::Extend,
        &[
            "extend",
            "augment",
            "back",
            "wire",
            "plug",
            "teach",
            "expose",
            "enable",
            "offer",
            "accept",
            "allow",
            "integrate",
            "hook",
        ],
    ),
    (Operation::Add, &["add", "introduce", "implement", "create"]),
    (
        Operation::Modify,
        &["modify", "change", "update", "refactor", "fix"],
    ),
];

fn classify_operation(summary: &str) -> Option<Operation> {
    let lowered = summary.to_lowercase();
    let tokens: HashSet<&str> = lowered
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    for (operation, keywords) in OPERATION_BUCKETS {
        if keywords.iter().any(|keyword| tokens.contains(keyword))
            || (*operation == Operation::Extend && lowered.contains("support"))
        {
            return Some(*operation);
        }
    }
    None
}

/// Choose the fallback subject. Backticked spans are extracted first and are
/// the strongest candidates: any backticked token, including lowercase and
/// `::`-qualified names, is accepted unless it is a stoplisted English word.
/// Bare tokens must pass `confident_identifier`. Among the surviving
/// candidates, one whose tokens overlap a semantic scope key the intent
/// declared is preferred; only otherwise does the last candidate win.
fn select_subject(summary: &str, scopes: &[Scope]) -> Option<String> {
    let backticked: Vec<&str> = BACKTICK_RE
        .captures_iter(summary)
        .filter_map(|captures| captures.get(1))
        .map(|value| value.as_str())
        .filter(|word| !SUBJECT_STOPLIST.contains(&word.to_ascii_lowercase().as_str()))
        .collect();
    let bare: Vec<&str> = IDENT_RE
        .find_iter(summary)
        .map(|found| found.as_str())
        .filter(|word| confident_identifier(word))
        .collect();
    let scope_keys: Vec<HashSet<String>> =
        scopes.iter().map(|scope| tokenize(&scope.key)).collect();
    let overlaps_scope = |word: &str| {
        let word_tokens = tokenize(word);
        scope_keys
            .iter()
            .any(|keys| !keys.is_disjoint(&word_tokens))
    };
    backticked
        .iter()
        .copied()
        .rev()
        .find(|word| overlaps_scope(word))
        .or_else(|| bare.iter().copied().rev().find(|word| overlaps_scope(word)))
        .or_else(|| backticked.last().copied())
        .or_else(|| bare.last().copied())
        .map(str::to_string)
}

/// A bare fallback subject must look like a code identifier: CamelCase with at
/// least two humps (PaymentService, CreditLedger), containing `_`, or
/// `::`-qualified (billing::Ledger). It must contain at least one lowercase
/// letter, which rejects ticket and version noise such as JIRA_1234 or
/// Q3_2026, and it must not be a stoplisted English sentence-starter such as
/// "No" or "This".
fn confident_identifier(word: &str) -> bool {
    if SUBJECT_STOPLIST.contains(&word.to_ascii_lowercase().as_str()) {
        return false;
    }
    if !word.chars().any(|character| character.is_ascii_lowercase()) {
        return false;
    }
    word.contains("::") || word.contains('_') || camel_humps(word) >= 2
}

fn camel_humps(word: &str) -> usize {
    let mut humps = 0;
    let mut previous_is_lower_or_digit = false;
    for character in word.chars() {
        if character.is_ascii_uppercase() {
            if humps == 0 || previous_is_lower_or_digit {
                humps += 1;
            }
            previous_is_lower_or_digit = false;
        } else {
            previous_is_lower_or_digit =
                character.is_ascii_lowercase() || character.is_ascii_digit();
        }
    }
    humps
}

pub fn tokenize(text: &str) -> HashSet<String> {
    let mut expanded = String::with_capacity(text.len() * 2);
    let mut previous_lower = false;
    for character in text.chars() {
        if character.is_ascii_uppercase() && previous_lower {
            expanded.push(' ');
        }
        if character.is_ascii_alphanumeric() {
            expanded.push(character.to_ascii_lowercase());
            previous_lower = character.is_ascii_lowercase();
        } else {
            expanded.push(' ');
            previous_lower = false;
        }
    }
    const STOP: &[&str] = &[
        "a", "an", "and", "as", "at", "by", "for", "from", "in", "of", "on", "the", "to", "with",
    ];
    expanded
        .split_whitespace()
        .filter(|token| token.len() > 1 && !STOP.contains(token))
        .map(str::to_string)
        .collect()
}

fn jaccard(left: &HashSet<String>, right: &HashSet<String>) -> f64 {
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let intersection = left.intersection(right).count() as f64;
    let union = left.union(right).count() as f64;
    intersection / union
}

/// Scope kinds whose keys are opaque identifiers. Two different keys of one of
/// these kinds name two different things however alike they read:
/// `BILLING_STRIPE_SECRET_KEY_LIVE` and `BILLING_STRIPE_SECRET_KEY_TEST` are
/// two variables, and `2026_12_05_add_voice_flags_to_users` and
/// `2026_12_05_add_voice_flags_to_teams` are two migrations. Two keys of the
/// same opaque kind meet only through the exact and alias tiers. Against a key
/// of another kind the token tier still applies, because there the shared
/// words are the name of the thing one key refers to, such as a migration
/// named after the column it changes.
const OPAQUE_KINDS: &[&str] = &["env", "migration"];

/// Scope kinds whose keys are file-system paths however they are written.
/// Only `file`: a `test` key names a test, its file being a `file` scope (see
/// the scope kinds in `docs/protocol.md`), and one written as a path is still
/// compared as one because it contains `/`.
const PATH_KINDS: &[&str] = &["file"];

/// Whether the token tier compares this key as a path. Keys of the path kinds
/// always are, and so is a key of any other kind written with `/`, except a
/// symbol, whose separators the alias already folds together, and an API
/// route, whose last segment is a parameter or a verb more often than a name.
fn compared_as_path(scope: &Scope) -> bool {
    let kind = scope.kind.to_ascii_lowercase();
    PATH_KINDS.contains(&kind.as_str())
        || (kind != "symbol" && kind != "api" && scope.key.contains('/'))
}

/// The similarity the token tier scores two keys on, `0.0` when the pair may
/// not match through that tier at all.
fn token_similarity(left: &Scope, right: &Scope) -> f64 {
    if left.kind.eq_ignore_ascii_case(&right.kind)
        && OPAQUE_KINDS.contains(&left.kind.to_ascii_lowercase().as_str())
    {
        return 0.0;
    }
    if compared_as_path(left) && compared_as_path(right) {
        return path_similarity(&left.key, &right.key);
    }
    jaccard(&tokenize(&left.key), &tokenize(&right.key))
}

/// Token similarity between two paths, judged on their names.
///
/// A directory is where a file is, not what it is. Compared whole, two files
/// side by side in a deep directory share most of their tokens:
/// `resources/js/views/Knowledge.vue` and `resources/js/views/Conversation.vue`
/// share four of six, and pass the threshold on location alone. So two paths
/// are compared on their last segments. Two paths with the same last segment
/// in different directories are two different files, `src/a/index.ts` and
/// `src/b/index.ts`, and do not match here at all. Paths that are the same, or
/// where one extends the other (`docs/` and `docs/guide.md`, or
/// `project.pbxproj` and `project.pbxproj:VERSION`), are still compared whole,
/// as they always were.
fn path_similarity(left: &str, right: &str) -> f64 {
    let (left_path, right_path) = (comparable_path(left), comparable_path(right));
    if left_path == right_path
        || extends_path(&left_path, &right_path)
        || extends_path(&right_path, &left_path)
    {
        return jaccard(&tokenize(left), &tokenize(right));
    }
    // Names keep their case for tokenizing, which splits CamelCase.
    let name = |path: &str| {
        path.trim()
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_string()
    };
    let (left_name, right_name) = (name(left), name(right));
    if left_name.eq_ignore_ascii_case(&right_name)
        || distinguishing_marks(&left_name) != distinguishing_marks(&right_name)
    {
        return 0.0;
    }
    jaccard(&tokenize(&left_name), &tokenize(&right_name))
}

/// The parts of a file name that [`tokenize`] drops or that only number it:
/// single characters, numbers, and words outside ASCII.
///
/// They are often all that tells two names apart. `a.py` and `b.py`,
/// `chapter-1.md` and `chapter-2.md`, or two names written in Japanese are
/// different files, and without this they would be compared on what is left,
/// an extension or the word a series shares, and match completely.
fn distinguishing_marks(name: &str) -> HashSet<String> {
    let mut spaced = String::with_capacity(name.len() * 2);
    let mut previous_lower = false;
    for character in name.chars() {
        if character.is_uppercase() && previous_lower {
            spaced.push(' ');
        }
        previous_lower = character.is_lowercase();
        spaced.push(if character.is_alphanumeric() {
            character
        } else {
            ' '
        });
    }
    spaced
        .split_whitespace()
        .filter(|word| {
            !word.is_ascii() || word.len() == 1 || word.bytes().all(|byte| byte.is_ascii_digit())
        })
        .map(str::to_lowercase)
        .collect()
}

/// A path as the token tier compares it: `\` read as `/`, as file scopes are
/// read everywhere else, so one Windows path written with either separator is
/// one path; lowercased; without surrounding space, a leading `./` or a
/// trailing `/`. Only the comparison changes, never a stored scope.
fn comparable_path(path: &str) -> String {
    let folded = path.trim().replace('\\', "/").to_lowercase();
    let mut path = folded.as_str();
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    path.trim_end_matches('/').to_string()
}

/// Whether `longer` is `shorter` followed by a separator and more: a path
/// inside a directory, an extension, or a section of a file.
fn extends_path(shorter: &str, longer: &str) -> bool {
    !shorter.is_empty()
        && longer.len() > shorter.len()
        && longer.starts_with(shorter)
        && matches!(longer.as_bytes()[shorter.len()], b'/' | b':' | b'.' | b'#')
}

/// Scope kinds where the right coordination advice is agreeing an explicit
/// migration order rather than introducing a provider abstraction.
const MIGRATION_KINDS: &[&str] = &["schema", "migration", "config"];

fn migration_order_suggestion(scope: &Scope) -> String {
    format!(
        "Agree the migration order first: land both changes to `{}` as one sequenced migration plan, or rebase one intent onto the other's outcome. This is a heuristic suggestion, not an automatic design decision.",
        scope.key
    )
}

/// `scope` must be the destructive side's overlapping scope, so the fallback
/// abstraction is named after the thing actually being destructively changed.
fn provider_suggestion(scope: &Scope, destructive: &Inference, additive: &Inference) -> String {
    let key = destructive.subject.as_deref().unwrap_or(scope.key.as_str());
    let stem = key.strip_suffix("Service").unwrap_or(key);
    let abstraction = if stem.is_empty() {
        format!("{key}Provider")
    } else {
        format!("{stem}Provider")
    };
    let mut implementations = Vec::new();
    if let Some(destination) = &destructive.destination {
        let destination_stem = destination.strip_suffix("Service").unwrap_or(destination);
        implementations.push(format!("{destination_stem}Provider"));
    }
    if let Some(variant) = &additive.added_variant {
        let variant_stem = variant.strip_suffix("Service").unwrap_or(variant);
        if variant_stem.to_lowercase().contains(&stem.to_lowercase()) {
            implementations.push(format!("{variant_stem}Provider"));
        } else {
            implementations.push(format!("{variant_stem}{stem}Provider"));
        }
    }
    let implementations = if implementations.is_empty() {
        "the competing implementations".to_string()
    } else {
        implementations.join(" and ")
    };
    format!(
        "Coordinate on a stable `{abstraction}` contract first, then implement {implementations} behind it and migrate callers deliberately. This is a heuristic suggestion, not an automatic design decision."
    )
}

/// How one declared scope sits inside another.
///
/// A shallow, fixed hierarchy and nothing more: a class contains its members,
/// and a directory contains its files. A file does not contain the symbols
/// written in it, because telling which file holds a symbol needs a language
/// adapter, and nothing here follows dependencies or calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nesting {
    /// The full scopes nest: `symbol:App\Billing\Invoice` contains
    /// `symbol:App\Billing\Invoice::total`, and `file:src/billing/` contains
    /// `file:src/billing/ledger.rs`.
    Full,
    /// Only the canonical aliases nest: the class is named with its namespace
    /// on one side and without it, or under a different one, on the other.
    /// Like a tier 2 match, it is surfaced and never asserted.
    Alias,
}

/// A containment match between the two sides of a [`DeclaredOverlap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Containment {
    pub nesting: Nesting,
    /// True when the source side declared the container and the target side
    /// the scope inside it; false the other way round.
    pub container_is_source: bool,
}

/// Whether `container` contains `inner`, and how.
///
/// A symbol contains another when its key is a strict prefix of the other's
/// on a `::` boundary, so `Invoice` contains `Invoice::total` but not
/// `InvoiceLine::total`; a namespace separator (`\`, `/` or `.`) is not a
/// boundary. A file path contains another when it is a strict prefix on a
/// `/` boundary, so `src/billing` and `src/billing/` contain
/// `src/billing/ledger.rs` but `src/a` does not contain `src/ab.rs`. Both
/// scopes must be the same kind; every other kind never contains anything.
pub fn nesting(container: &Scope, inner: &Scope) -> Option<Nesting> {
    if !container.kind.eq_ignore_ascii_case(&inner.kind) {
        return None;
    }
    if container.kind.eq_ignore_ascii_case("symbol") {
        if segments_nest(&container.precise(), &inner.precise()) {
            Some(Nesting::Full)
        } else if segments_nest(&container.canonical(), &inner.canonical()) {
            Some(Nesting::Alias)
        } else {
            None
        }
    } else if container.kind.eq_ignore_ascii_case("file") {
        path_nests(&container.precise(), &inner.precise()).then_some(Nesting::Full)
    } else {
        None
    }
}

fn contains_either_way(source: &Scope, target: &Scope) -> Option<Containment> {
    if let Some(found) = nesting(source, target) {
        return Some(Containment {
            nesting: found,
            container_is_source: true,
        });
    }
    nesting(target, source).map(|found| Containment {
        nesting: found,
        container_is_source: false,
    })
}

/// The key part of a `kind:key` form produced by [`Scope::precise`] or
/// [`Scope::canonical`]. A kind never contains `:`, so the first one ends it.
fn key_part(form: &str) -> &str {
    form.split_once(':').map_or(form, |(_, key)| key)
}

fn segments_nest(container: &str, inner: &str) -> bool {
    let outer: Vec<&str> = key_part(container).split("::").collect();
    let inner: Vec<&str> = key_part(inner).split("::").collect();
    outer.len() < inner.len()
        && outer.iter().all(|segment| !segment.is_empty())
        && inner.starts_with(&outer)
}

fn path_nests(container: &str, inner: &str) -> bool {
    let outer = key_part(container).trim_end_matches('/');
    let inner = key_part(inner).trim_end_matches('/');
    !outer.is_empty()
        && inner.len() > outer.len()
        && inner.starts_with(outer)
        && inner.as_bytes()[outer.len()] == b'/'
}

/// Every scope both intents declare, paired with what each will do to it.
///
/// Two tiers, and the difference is what Foremerge is entitled to say. An
/// exact canonical match between two *declared* operations is a fact, so the
/// finding is asserted. A fuzzy key match, or an operation inferred from
/// prose, is a candidate: it is surfaced for the calling agent to judge and
/// never asserted, because the ambiguity Foremerge resolved to produce it is
/// exactly the ambiguity it cannot resolve reliably.
///
/// A containment match sits between the two. It asserts only when the full
/// scopes nest, both operations were declared, and the container's operation
/// is destructive: removing, replacing, renaming or migrating a class or a
/// directory does the same to everything inside it, so the member receives
/// that operation as surely as if it had been declared on the member itself.
/// An additive operation on a container (`modify` the class) may never touch
/// the particular member at all, so that pairing is only a candidate.
#[derive(Debug, Clone)]
pub struct DeclaredOverlap {
    pub source: ScopeClaim,
    pub target: ScopeClaim,
    pub interaction: Interaction,
    pub asserted: bool,
    pub score: f64,
    pub reason: String,
    /// Set when one side's scope contains the other's rather than naming it.
    pub containment: Option<Containment>,
}

impl DeclaredOverlap {
    /// The container and the scope inside it, for a containment match.
    fn nested(&self) -> Option<(&ScopeClaim, &ScopeClaim)> {
        self.containment.map(|containment| {
            if containment.container_is_source {
                (&self.source, &self.target)
            } else {
                (&self.target, &self.source)
            }
        })
    }

    /// The declared scope that contains the other, for a containment match.
    pub fn container(&self) -> Option<&Scope> {
        self.nested().map(|(container, _)| &container.scope)
    }

    /// The scope a finding names. For a containment match that is the inner
    /// scope (the member, the file), never the container, so the answer is
    /// always the smallest scope both intents reach. Otherwise it is the
    /// source side's scope, as it always was, which keeps every existing
    /// conflict identity where it is.
    pub fn finding_scope(&self) -> &Scope {
        match self.nested() {
            Some((_, inner)) => &inner.scope,
            None => &self.source.scope,
        }
    }

    /// The changing side and the relying side, when one intent only uses what
    /// the other changes.
    fn reliance(&self) -> Option<(&ScopeClaim, &ScopeClaim)> {
        match (
            self.source.operation.changes(),
            self.target.operation.changes(),
        ) {
            (true, false) => Some((&self.source, &self.target)),
            (false, true) => Some((&self.target, &self.source)),
            _ => None,
        }
    }

    fn keys_differ(&self) -> bool {
        !self
            .source
            .scope
            .key
            .eq_ignore_ascii_case(&self.target.scope.key)
    }

    fn describe(&self) -> String {
        if self.keys_differ() {
            format!(
                "`{}` overlaps `{}` ({})",
                self.source.scope.key, self.target.scope.key, self.reason
            )
        } else {
            format!("both declare {}", self.reason)
        }
    }

    /// Keyed on the precise scope, not the canonical alias.
    ///
    /// Collapsing on the alias would report only the strongest of several
    /// genuinely distinct overlaps: an intent touching both
    /// `App\Billing\Report::render` and `App\Admin\Report::render` shares one
    /// alias across both, so the second asserted finding would be silently
    /// dropped as a duplicate of the first.
    fn pair_key(&self) -> (String, String) {
        let source = self.source.scope.precise();
        let target = self.target.scope.precise();
        if source <= target {
            (source, target)
        } else {
            (target, source)
        }
    }

    fn migration_scope(&self) -> Option<&Scope> {
        let source_qualifies = MIGRATION_KINDS.contains(&self.source.scope.kind.as_str());
        let target_qualifies = MIGRATION_KINDS.contains(&self.target.scope.kind.as_str());
        match (source_qualifies, target_qualifies) {
            (true, true) => {
                if self.source.scope.canonical() <= self.target.scope.canonical() {
                    Some(&self.source.scope)
                } else {
                    Some(&self.target.scope)
                }
            }
            (true, false) => Some(&self.source.scope),
            (false, true) => Some(&self.target.scope),
            (false, false) => None,
        }
    }
}

/// Pair every declared scope on one side with every declared scope on the
/// other, keeping only pairs that overlap, strongest first.
pub fn declared_overlaps(left: &[ScopeClaim], right: &[ScopeClaim]) -> Vec<DeclaredOverlap> {
    let mut found: Vec<DeclaredOverlap> = Vec::new();
    for first in left {
        for second in right {
            let relies = !first.operation.changes() || !second.operation.changes();
            let mut containment = None;
            let (score, reason, exact) = if first.scope.precise() == second.scope.precise() {
                (1.0, "the same semantic scope", true)
            } else if first.scope.canonical() == second.scope.canonical() {
                // The reduced form matched but the full one did not, so these
                // are same-named symbols under different namespaces or paths.
                // Worth surfacing, never worth asserting: `severity_for` caps
                // an unasserted overlap below HIGH so it cannot block.
                (
                    0.9,
                    "the same symbol name under a different namespace or path",
                    false,
                )
            } else if first.scope.key.eq_ignore_ascii_case(&second.scope.key) {
                (0.9, "the same semantic key across scope kinds", false)
            } else if let Some(found) = contains_either_way(&first.scope, &second.scope) {
                // Checked before the token tier, which a class and its own
                // method often also pass (`PaymentService` against
                // `PaymentService::charge`), so that the finding names the
                // member and can assert when the class is being destroyed.
                containment = Some(found);
                match (found.nesting, first.scope.kind.eq_ignore_ascii_case("file")) {
                    (Nesting::Full, true) => (0.9, "a path inside a declared directory", false),
                    (Nesting::Full, false) => (0.9, "a member of a declared class", false),
                    (Nesting::Alias, _) => (
                        0.8,
                        "a member of a same-named class under a different namespace or path",
                        false,
                    ),
                }
            } else if relies {
                // What a plan relies on is compared by name only. A key that
                // merely reads alike names something else, and plans rely on
                // far more than they change, so guessing here would bury the
                // one dependency that matters.
                continue;
            } else {
                let similarity = token_similarity(&first.scope, &second.scope);
                if similarity < 0.66 {
                    continue;
                }
                (
                    0.65 + similarity * 0.2,
                    "overlapping semantic scope tokens",
                    false,
                )
            };
            let Some(interaction) = Interaction::classify(first.operation, second.operation) else {
                continue;
            };
            if relies
                && interaction == Interaction::SharedContract
                && first.scope.kind.eq_ignore_ascii_case("file")
            {
                // A changed file is not a changed dependency: most edits leave
                // what its users need alone. Moving or deleting it does not.
                continue;
            }
            let declared = !first.inferred && !second.inferred;
            // Only an exact scope match between two declared operations is a
            // fact this detector may state on its own authority, plus the one
            // containment that follows from the declarations just as surely:
            // a destructive operation on a container whose full scope holds
            // the other side's.
            let asserted = declared
                && (exact
                    || containment.is_some_and(|found| {
                        let container = if found.container_is_source {
                            first
                        } else {
                            second
                        };
                        found.nesting == Nesting::Full && container.operation.destructive()
                    }));
            found.push(DeclaredOverlap {
                source: first.clone(),
                target: second.clone(),
                interaction,
                asserted,
                score,
                reason: reason.to_string(),
                containment,
            });
        }
    }
    // Callers keep the first overlap per pair key, so within one pair the
    // strongest finding has to come first. Scores alone can tie there: an
    // intent stored before schema 10 may declare one method under two
    // spellings with different operations, and both now match exactly.
    let strength = |overlap: &DeclaredOverlap| (severity_for(overlap) == "HIGH", overlap.asserted);
    found.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.pair_key().cmp(&b.pair_key()))
            .then_with(|| strength(b).cmp(&strength(a)))
    });
    found
}

/// Coordination advice for one overlap. The verdict comes from the declared
/// operations; the prose is read only to name things helpfully, so a bad
/// reading costs a vaguer suggestion rather than a wrong severity.
fn suggestion_for(
    overlap: &DeclaredOverlap,
    source: &IntentCandidate,
    target: &IntentCandidate,
) -> String {
    if let Some((container, inner)) = overlap.nested() {
        if overlap.interaction != Interaction::SharedContract {
            // A provider abstraction named after a method or a file is the
            // wrong advice; what nested changes need is an order.
            return format!(
                "`{}` sits inside `{}`, so the two changes nest. Agree which lands first and rebase the other onto its outcome, or narrow the scopes so they no longer nest. This is a heuristic suggestion, not an automatic design decision.",
                inner.scope.key, container.scope.key
            );
        }
    }
    if let Some((change, _)) = overlap.reliance() {
        return format!(
            "Agree what `{}` will look like afterwards, then build the dependent work on that version: merge or rebase onto the changing branch before finishing, or wait until it lands. This is a heuristic suggestion, not an automatic design decision.",
            change.scope.key
        );
    }
    match overlap.interaction {
        Interaction::DestructiveVsAdditive => {
            if let Some(migration) = overlap.migration_scope() {
                return migration_order_suggestion(migration);
            }
            let (destructive_summary, additive_summary, destructive_scope) =
                if overlap.source.operation.destructive() {
                    (&source.summary, &target.summary, &overlap.source.scope)
                } else {
                    (&target.summary, &source.summary, &overlap.target.scope)
                };
            provider_suggestion(
                destructive_scope,
                &infer(destructive_summary, &[]),
                &infer(additive_summary, &[]),
            )
        }
        Interaction::DivergentRewrite => {
            if let Some(migration) = overlap.migration_scope() {
                migration_order_suggestion(migration)
            } else {
                format!(
                    "Choose one target design for `{}` and record the decision before either agent continues.",
                    overlap.source.scope.key
                )
            }
        }
        Interaction::SharedContract => {
            "Coordinate before publishing ChangeSets: exchange the proposed contract and dependency order. Claims remain advisory and both agents may continue."
                .to_string()
        }
    }
}

fn explain(overlap: &DeclaredOverlap) -> String {
    if let Some((change, used)) = overlap.reliance() {
        return format!(
            "One intent will {} `{}` while the other relies on `{}` as it is today ({}).",
            change.operation.as_str(),
            change.scope.key,
            used.scope.key,
            overlap.reason,
        );
    }
    if let Some((container, inner)) = overlap.nested() {
        let consequence = match overlap.interaction {
            Interaction::DestructiveVsAdditive => {
                "; one of them removes or relocates what the other builds on"
            }
            Interaction::DivergentRewrite => ", so they point toward different outcomes",
            Interaction::SharedContract => {
                "; their implementations may depend on the same contract"
            }
        };
        return format!(
            "One intent will {} `{}` while the other will {} `{}` inside it ({}){consequence}.",
            container.operation.as_str(),
            container.scope.key,
            inner.operation.as_str(),
            inner.scope.key,
            overlap.reason,
        );
    }
    let source_operation = overlap.source.operation.as_str();
    let target_operation = overlap.target.operation.as_str();
    let key = &overlap.source.scope.key;
    match overlap.interaction {
        Interaction::DestructiveVsAdditive => {
            let (destructive, additive) = if overlap.source.operation.destructive() {
                (source_operation, target_operation)
            } else {
                (target_operation, source_operation)
            };
            format!(
                "One intent will {destructive} `{key}` while the other will {additive} it; {}.",
                overlap.describe()
            )
        }
        Interaction::DivergentRewrite => format!(
            "Both intents will {source_operation} `{key}` ({}), so they point toward different outcomes.",
            overlap.describe()
        ),
        Interaction::SharedContract => format!(
            "Both intents change `{key}` ({}); their implementations may depend on the same contract.",
            overlap.describe()
        ),
    }
}

/// Severity for one overlap.
///
/// An asserted overlap takes the interaction's own severity, because both
/// agents declared what they will do and the collision follows from those
/// declarations. Anything unasserted is capped below HIGH: a fuzzy scope match
/// or a prose-inferred operation is a reason to look, not a reason to stop.
fn severity_for(overlap: &DeclaredOverlap) -> &'static str {
    let declared = overlap.interaction.severity();
    if overlap.asserted || declared != "HIGH" {
        declared
    } else {
        "MEDIUM"
    }
}

/// How strongly one overlap should be reported, for choosing between overlaps
/// that share a scope pair: a HIGH it would store first, then whether it is
/// asserted, then its severity and score. The direction of the pair breaks a
/// tie, so the choice never depends on input order.
fn overlap_strength(overlap: &DeclaredOverlap) -> (u8, bool, u8, u64, String, String) {
    let rank = |severity: &str| match severity {
        "HIGH" => 2,
        "MEDIUM" => 1,
        _ => 0,
    };
    let severity = severity_for(overlap);
    (
        u8::from(severity == "HIGH"),
        overlap.asserted,
        rank(severity),
        (overlap.score.clamp(0.0, 1.0) * 1_000_000.0).round() as u64,
        overlap.source.scope.precise(),
        overlap.target.scope.precise(),
    )
}

pub fn detect_pair(source: &IntentCandidate, target: &IntentCandidate) -> Vec<ConflictFinding> {
    let mut results = Vec::new();
    let overlaps = declared_overlaps(&source.scopes, &target.scopes);

    // Report the strongest interaction per canonical scope pair, so an intent
    // declaring several related scopes does not produce a wall of findings.
    // The strongest, not the first: two containment overlaps seen from
    // opposite sides (this intent's class over the other's method, and the
    // other's class over this one's method) share a pair key, and only one may
    // be asserted. Taking the first made the stored severity, and so
    // acceptance, depend on the order the scopes were listed in.
    let mut kept: Vec<&DeclaredOverlap> = Vec::new();
    let mut kept_at: HashMap<(String, String), usize> = HashMap::new();
    for overlap in &overlaps {
        match kept_at.get(&overlap.pair_key()) {
            None => {
                kept_at.insert(overlap.pair_key(), kept.len());
                kept.push(overlap);
            }
            Some(&index) => {
                if overlap_strength(overlap) > overlap_strength(kept[index]) {
                    kept[index] = overlap;
                }
            }
        }
    }
    for overlap in kept {
        let rule = match overlap.interaction {
            Interaction::DestructiveVsAdditive => "FM-C001",
            Interaction::DivergentRewrite => "FM-C002",
            Interaction::SharedContract => "FM-C003",
        };
        let mut evidence = json!({
            "rule": rule,
            "source_operation": overlap.source.operation.as_str(),
            "target_operation": overlap.target.operation.as_str(),
            "source_scope": overlap.source.scope.canonical(),
            "target_scope": overlap.target.scope.canonical(),
            "source_operation_inferred": overlap.source.inferred,
            "target_operation_inferred": overlap.target.inferred,
            "asserted": overlap.asserted,
            "overlap": overlap.reason,
            "detected_before_code": true,
        });
        if let (Some(container), Some(object)) = (overlap.container(), evidence.as_object_mut()) {
            // Named by role rather than by side, so it reads the same however
            // the stored pair is ordered.
            object.insert(
                "containment".to_string(),
                json!({ "container": container, "contained": overlap.finding_scope() }),
            );
        }
        results.push(make_finding(
            overlap.interaction.as_str(),
            severity_for(overlap),
            (overlap.score * 0.97).min(0.99),
            source,
            target,
            Some(overlap.finding_scope().clone()),
            explain(overlap),
            suggestion_for(overlap, source, target),
            evidence,
        ));
    }
    strongest_first_per_identity(&mut results);

    // Duplicated work is never asserted: whether two intents are the same work
    // is a judgement about goals, which is the caller's to make.
    let summary_similarity = jaccard(&tokenize(&source.summary), &tokenize(&target.summary));
    let same_operation = overlaps
        .first()
        .is_some_and(|overlap| overlap.source.operation == overlap.target.operation);
    if summary_similarity >= 0.62
        || (same_operation && !overlaps.is_empty() && summary_similarity > 0.42)
    {
        results.push(make_finding(
            "duplicate_work",
            "MEDIUM",
            (0.55 + summary_similarity * 0.4).min(0.96),
            source,
            target,
            overlaps.first().map(|overlap| overlap.finding_scope().clone()),
            "The two intents have substantially similar goals and may be solving the same work twice."
                .to_string(),
            "Coordinate ownership: compare intended outcomes and either split the scope or pick one implementation owner."
                .to_string(),
            json!({
                "rule": "FM-C004",
                "summary_jaccard": summary_similarity,
                "asserted": false,
                "source_scope": overlaps.first().map(|overlap| overlap.source.scope.canonical()),
                "target_scope": overlaps.first().map(|overlap| overlap.target.scope.canonical()),
            }),
        ));
    }
    results
}

/// Move the strongest finding for each stored identity to where that identity
/// first appears, and move nothing else.
///
/// Storage keeps one conflict per intent pair, kind and scope: the first
/// finding recorded for an identity writes the row, severity included, and
/// later ones are only appended as observations of it. Several overlaps can
/// reach one identity, for example a class and a same-named class elsewhere
/// both overlapping one method. Before containment the strongest always came
/// first, because only an exact match could assert and exact matches sort
/// first. A containment match can assert while sorting below an exact match
/// that does not (one whose operation was inferred), and without this its
/// HIGH would be recorded only as an observation of a MEDIUM row that never
/// gates acceptance.
fn strongest_first_per_identity(findings: &mut [ConflictFinding]) {
    let strength = |finding: &ConflictFinding| {
        (
            finding.severity == "HIGH",
            finding.evidence["asserted"] == true,
            finding.score,
        )
    };
    let mut first_at: HashMap<(String, Option<String>), usize> = HashMap::new();
    for index in 0..findings.len() {
        let identity = (
            findings[index].kind.clone(),
            findings[index].scope.as_ref().map(Scope::precise),
        );
        match first_at.get(&identity) {
            None => {
                first_at.insert(identity, index);
            }
            Some(&first) => {
                if strength(&findings[index]) > strength(&findings[first]) {
                    findings.swap(first, index);
                }
            }
        }
    }
}

/// The factual view of each overlap, for the `related_work` response.
///
/// One view per scope it names, keeping the strongest (asserted first, then
/// HIGH, then the closer match). The caller sees only that scope and the two
/// operations, so several views naming one scope read as several findings
/// when they are one: an intent declaring one skill file against another
/// declaring five copies of it got five views of the one shared file, one
/// asserted and four token matches against the other copies. Containment
/// adds more of the same, since a file is reached both by name and through
/// its directory. Keeping an asserted view whenever there is one means the
/// entry's own `asserted` never changes.
pub fn overlap_views(source: &[ScopeClaim], target: &[ScopeClaim]) -> Vec<ScopeOverlapView> {
    let strength = |overlap: &DeclaredOverlap| {
        (
            overlap.asserted,
            severity_for(overlap) == "HIGH",
            overlap.score,
        )
    };
    let mut kept: Vec<DeclaredOverlap> = Vec::new();
    let mut position: HashMap<String, usize> = HashMap::new();
    for overlap in declared_overlaps(source, target) {
        let scope = overlap.finding_scope().precise();
        match position.get(&scope) {
            None => {
                position.insert(scope, kept.len());
                kept.push(overlap);
            }
            Some(&at) => {
                if strength(&overlap) > strength(&kept[at]) {
                    kept[at] = overlap;
                }
            }
        }
    }
    kept.into_iter()
        .map(|overlap| ScopeOverlapView {
            scope: overlap.finding_scope().clone(),
            your_operation: overlap.source.operation,
            their_operation: overlap.target.operation,
            interaction: overlap.interaction,
            asserted: overlap.asserted,
            contained_in: overlap.container().cloned(),
        })
        .collect()
}

pub fn claim_overlap_finding(
    source_intent_id: &str,
    target_intent_id: &str,
    scope: &Scope,
) -> ConflictFinding {
    let source = IntentCandidate {
        id: source_intent_id.to_string(),
        summary: "semantic claim".to_string(),
        scopes: vec![ScopeClaim::new(scope.clone(), Operation::Modify)],
    };
    let target = IntentCandidate {
        id: target_intent_id.to_string(),
        summary: "existing semantic claim".to_string(),
        scopes: vec![ScopeClaim::new(scope.clone(), Operation::Modify)],
    };
    make_finding(
        "overlapping_claim",
        "MEDIUM",
        0.88,
        &source,
        &target,
        Some(scope.clone()),
        format!("Another active agent already claims `{}`.", scope.canonical()),
        "Coordinate ownership or split the semantic scope. This warning is advisory; Foremerge does not hard-lock work."
            .to_string(),
        json!({
            "rule": "FM-C005",
            "soft_claim": true,
            "source_scope": scope.canonical(),
            "target_scope": scope.canonical(),
        }),
    )
}

/// Backwards-compatible name for callers of the first extracted core API.
/// The returned value is still a pure finding; storage adapters own conflict
/// ids and lifecycle metadata.
pub fn claim_overlap_conflict(
    source_intent_id: &str,
    target_intent_id: &str,
    scope: &Scope,
) -> ConflictFinding {
    claim_overlap_finding(source_intent_id, target_intent_id, scope)
}

#[allow(clippy::too_many_arguments)]
fn make_finding(
    kind: &str,
    severity: &str,
    score: f64,
    source: &IntentCandidate,
    target: &IntentCandidate,
    scope: Option<Scope>,
    explanation: String,
    suggestion: String,
    evidence: serde_json::Value,
) -> ConflictFinding {
    ConflictFinding {
        kind: kind.to_string(),
        severity: severity.to_string(),
        score: (score * 1000.0).round() / 1000.0,
        source_intent_id: Some(source.id.clone()),
        target_intent_id: target.id.clone(),
        scope,
        explanation,
        suggestion,
        evidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(value: &str, operation: Operation) -> ScopeClaim {
        ScopeClaim::new(Scope::parse(value).unwrap(), operation)
    }

    fn candidate(id: &str, summary: &str, scopes: Vec<ScopeClaim>) -> IntentCandidate {
        IntentCandidate {
            id: id.to_string(),
            summary: summary.to_string(),
            scopes,
        }
    }

    #[test]
    fn declared_replace_against_declared_extend_is_asserted_high() {
        let replace = candidate(
            "a",
            "Replace PaymentService with StripePaymentService",
            vec![claim("symbol:PaymentService", Operation::Replace)],
        );
        let extend = candidate(
            "b",
            "Add PayPal support to PaymentService",
            vec![claim("symbol:PaymentService", Operation::Extend)],
        );
        let conflicts = detect_pair(&extend, &replace);
        assert_eq!(conflicts[0].severity, "HIGH");
        assert_eq!(conflicts[0].kind, "destructive_vs_additive");
        assert_eq!(conflicts[0].evidence["asserted"], true);
        assert!(conflicts[0].suggestion.contains("PaymentProvider"));
    }

    /// An intent stored before schema 10 can declare one method under both
    /// spellings with different operations, and both now match the other side
    /// exactly, on one scope pair. The strongest interaction must be the one
    /// reported, whichever spelling the intent listed first: a MEDIUM
    /// duplicate that wins the tie hides the HIGH finding that blocks
    /// acceptance.
    #[test]
    fn a_tie_on_one_scope_pair_reports_the_strongest_interaction() {
        for legacy_order in [
            vec![
                claim("symbol:CheckoutController.checkout", Operation::Extend),
                claim("symbol:CheckoutController::checkout", Operation::Replace),
            ],
            vec![
                claim("symbol:CheckoutController::checkout", Operation::Replace),
                claim("symbol:CheckoutController.checkout", Operation::Extend),
            ],
        ] {
            let legacy = candidate("a", "Rewrite checkout", legacy_order);
            let extend = candidate(
                "b",
                "Add gift cards to order totals",
                vec![claim(
                    "symbol:CheckoutController::checkout",
                    Operation::Extend,
                )],
            );
            for conflicts in [detect_pair(&extend, &legacy), detect_pair(&legacy, &extend)] {
                assert_eq!(conflicts.len(), 1, "{conflicts:?}");
                assert_eq!(conflicts[0].severity, "HIGH", "{conflicts:?}");
                assert_eq!(conflicts[0].kind, "destructive_vs_additive");
                assert_eq!(conflicts[0].evidence["asserted"], true);
            }
        }
    }

    /// Two same-named classes in different namespaces are unrelated code. The
    /// reduced scope name brings them together so the overlap is still
    /// surfaced, but asserting it would block acceptance on a collision that
    /// does not exist, so it stays advisory.
    #[test]
    fn same_name_under_different_namespaces_warns_without_asserting() {
        let replace = candidate(
            "a",
            "Rewrite billing report rendering",
            vec![claim(
                "symbol:App\\Billing\\Report::render",
                Operation::Replace,
            )],
        );
        let extend = candidate(
            "b",
            "Add a column to the admin report",
            vec![claim(
                "symbol:App\\Admin\\Report::render",
                Operation::Extend,
            )],
        );
        let conflicts = detect_pair(&extend, &replace);
        assert_eq!(
            conflicts[0].evidence["asserted"], false,
            "different namespaces are not an exact scope match"
        );
        assert_eq!(
            conflicts[0].severity, "MEDIUM",
            "an unasserted overlap must be capped below HIGH so it cannot block acceptance"
        );
    }

    /// The reduction still has to do its job: the same symbol written with and
    /// without its namespace is one scope, and an exact match on the full name
    /// is still asserted.
    #[test]
    fn the_same_symbol_written_with_either_separator_is_still_asserted() {
        let replace = candidate(
            "a",
            "Replace the report renderer",
            vec![claim(
                "symbol:App\\Billing\\Report::render",
                Operation::Replace,
            )],
        );
        let extend = candidate(
            "b",
            "Extend the report renderer",
            vec![claim(
                "symbol:app/billing/Report::render",
                Operation::Extend,
            )],
        );
        let conflicts = detect_pair(&extend, &replace);
        assert_eq!(conflicts[0].evidence["asserted"], true);
        assert_eq!(conflicts[0].severity, "HIGH");
    }

    /// The point of the redesign: wording carries no weight once the operation
    /// is declared, so a phrasing no keyword list knows still collides.
    #[test]
    fn paraphrased_wording_does_not_change_a_declared_verdict() {
        let replace = candidate(
            "a",
            "Consolidate all payment handling onto Stripe",
            vec![claim("symbol:PaymentService", Operation::Replace)],
        );
        let extend = candidate(
            "b",
            "Back PaymentService with an additional PayPal gateway",
            vec![claim("symbol:PaymentService", Operation::Extend)],
        );
        let conflicts = detect_pair(&replace, &extend);
        assert_eq!(conflicts[0].severity, "HIGH");
        assert_eq!(conflicts[0].kind, "destructive_vs_additive");
    }

    /// An operation Foremerge guessed is never allowed to stop an agent.
    #[test]
    fn an_inferred_operation_is_capped_below_high() {
        let inferred = candidate(
            "a",
            "Delete the flaky ThumbnailCache benchmark test",
            vec![ScopeClaim::inferred(
                Scope::parse("component:ThumbnailCache").unwrap(),
                Operation::Remove,
            )],
        );
        let extend = candidate(
            "b",
            "Add TTL-based expiry to ThumbnailCache",
            vec![claim("component:ThumbnailCache", Operation::Extend)],
        );
        let conflicts = detect_pair(&inferred, &extend);
        assert_eq!(conflicts[0].severity, "MEDIUM");
        assert_eq!(conflicts[0].evidence["asserted"], false);
    }

    /// A fuzzy scope match is a reason to look, not a reason to stop.
    #[test]
    fn a_fuzzy_scope_match_is_never_asserted() {
        let replace = candidate(
            "a",
            "Replace the ledger service",
            vec![claim("symbol:CreditLedgerService", Operation::Replace)],
        );
        let extend = candidate(
            "b",
            "Extend the credit ledger with promotional credits",
            vec![claim("symbol:CreditLedger", Operation::Extend)],
        );
        let conflicts = detect_pair(&replace, &extend);
        assert_eq!(conflicts[0].kind, "destructive_vs_additive");
        assert_eq!(conflicts[0].severity, "MEDIUM");
        assert_eq!(conflicts[0].evidence["asserted"], false);
    }

    /// Overlaps between two single-scope intents, both declaring `modify`.
    fn overlaps_between(left: &str, right: &str) -> Vec<DeclaredOverlap> {
        declared_overlaps(
            &[claim(left, Operation::Modify)],
            &[claim(right, Operation::Modify)],
        )
    }

    /// The whole-key token score the tier used before opaque kinds and
    /// path names, so each negative case below proves it used to surface.
    fn whole_key_similarity(left: &str, right: &str) -> f64 {
        let (left, right) = (Scope::parse(left).unwrap(), Scope::parse(right).unwrap());
        jaccard(&tokenize(&left.key), &tokenize(&right.key))
    }

    /// Two environment variables, or two migrations, are two different
    /// things however alike their names read.
    #[test]
    fn keys_of_one_opaque_kind_never_match_through_tokens() {
        for (left, right) in [
            (
                "env:BILLING_STRIPE_SECRET_KEY_LIVE",
                "env:BILLING_STRIPE_SECRET_KEY_TEST",
            ),
            (
                "migration:2026_12_05_add_voice_flags_to_users",
                "migration:2026_12_05_add_voice_flags_to_teams",
            ),
        ] {
            assert!(
                whole_key_similarity(left, right) >= 0.66,
                "{left} and {right} must have matched on whole-key tokens"
            );
            assert!(
                overlaps_between(left, right).is_empty(),
                "{left} and {right} name two different things"
            );
        }
        // The exact tier is untouched: the same variable still meets itself.
        let same = overlaps_between("env:STRIPE_SECRET_KEY", "env:stripe_secret_key");
        assert_eq!(same.len(), 1);
        assert_eq!(same[0].score, 1.0);
    }

    /// Across kinds the shared words name the referenced thing, so a
    /// migration still meets the column it is named after.
    #[test]
    fn an_opaque_key_still_meets_another_kind_through_tokens() {
        let overlaps = overlaps_between("migration:users-email-unique", "schema:users.email");
        assert_eq!(overlaps.len(), 1);
        assert_eq!(overlaps[0].reason, "overlapping semantic scope tokens");
        assert!(!overlaps[0].asserted);
    }

    /// Files side by side in one deep directory share its tokens, and two
    /// files with one name in different directories share all of theirs.
    /// Neither is a reason to look.
    #[test]
    fn paths_that_share_only_a_directory_or_a_file_name_do_not_match() {
        for (left, right) in [
            (
                "file:resources/js/views/Knowledge.vue",
                "file:resources/js/views/Conversation.vue",
            ),
            (
                "file:app/Voice/Services/VoiceTranscripts.php",
                "file:app/Voice/Services/VoicePreferences.php",
            ),
            (
                "test:tests/frontend/voice/realtimeVoice.test.js",
                "test:tests/frontend/voice/realtimeTranscripts.test.js",
            ),
            (
                "file:resources/js/components/MobileChat.vue",
                "file:resources/js/components/mobile/MobileChat.vue",
            ),
            (
                "file:.claude/skills/foremerge/SKILL.md",
                "file:.codex/skills/foremerge/SKILL.md",
            ),
            (
                "file:resources/js/views/Billing.vue",
                "component:resources/js/views/Admin.vue",
            ),
            // Folding separators does not merge two directories.
            ("file:src\\api\\v1\\index.ts", "file:src/api/v2/index.ts"),
        ] {
            assert!(
                whole_key_similarity(left, right) >= 0.66,
                "{left} and {right} must have matched on whole-key tokens"
            );
            assert!(
                overlaps_between(left, right).is_empty(),
                "{left} and {right} are different files"
            );
        }
    }

    /// Review of 1.0.0: 0.7.0 told these apart by their directories. Compared
    /// on names alone, all that was left of each was an extension or the word
    /// a series shares.
    #[test]
    fn file_names_told_apart_by_a_letter_a_number_or_another_script_do_not_match() {
        for (left, right) in [
            ("file:src/a.py", "file:lib/b.py"),
            ("file:docs/日本語.md", "file:notes/中文.md"),
            ("file:docs/руководство.md", "file:notes/заметки.md"),
            ("file:book/chapter-1.md", "file:slides/chapter-2.md"),
            ("file:book/chapterA.md", "file:slides/chapterB.md"),
            (
                "file:reports/annual-sales-report-2025.md",
                "file:archive/annual-sales-report-2026.md",
            ),
        ] {
            assert!(
                overlaps_between(left, right).is_empty(),
                "{left} and {right} are different files"
            );
        }
        // The same mark on both sides says nothing against a match.
        for (left, right) in [
            (
                "file:app/step2-message-sending.js",
                "file:lib/step2-message-sending-queue.js",
            ),
            (
                "file:docs/2026-message-sending.md",
                "file:docs/2026-message-sending-queue.md",
            ),
        ] {
            assert_eq!(overlaps_between(left, right).len(), 1, "{left} and {right}");
        }
    }

    /// What still matches: alike file names, a path inside a declared
    /// directory, a section of a declared file, and one path written two
    /// ways. None of it is asserted.
    #[test]
    fn paths_with_alike_names_or_one_inside_the_other_still_match() {
        for (left, right) in [
            ("file:package.json", "file:package-lock.json"),
            (
                "file:resources/js/composables/useMessageSending.js",
                "file:resources/js/composables/usePaneMessageSending.js",
            ),
            (
                "file:resources/js/voice/",
                "file:resources/js/voice/effects.js",
            ),
            (
                "config:apps/ios/App.xcodeproj/project.pbxproj",
                "config:apps/ios/App.xcodeproj/project.pbxproj:MARKETING_VERSION",
            ),
            ("file:tests/frontend/voice/", "file:./tests/frontend/voice"),
            // One Windows path written with either separator (Codex review).
            (
                "file:src\\payments\\billing\\Invoice.rs",
                "file:src/payments/billing/Invoice.rs",
            ),
            (
                "file:resources\\js\\voice",
                "file:resources/js/voice/effects.js",
            ),
            (
                "file:resources\\js\\voice",
                "file:resources\\js\\voice\\effects.js",
            ),
        ] {
            let overlaps = overlaps_between(left, right);
            assert_eq!(overlaps.len(), 1, "{left} and {right} should still meet");
            assert!(!overlaps[0].asserted);
        }
    }

    /// The path rule leaves the other kinds alone: a file still meets the
    /// class it defines, and symbols keep the whole-key comparison.
    #[test]
    fn the_path_rule_does_not_touch_symbols() {
        let overlaps = overlaps_between(
            "file:app/Services/Billing/InvoiceTotals.php",
            "symbol:App\\Services\\Billing\\InvoiceTotals",
        );
        assert_eq!(overlaps.len(), 1);
        assert_eq!(overlaps[0].reason, "overlapping semantic scope tokens");
        let overlaps = overlaps_between(
            "file:resources/js/components/ConversationPane.vue",
            "symbol:resources/js/components/ConversationPane.vue::resendMessage",
        );
        assert_eq!(overlaps.len(), 1);
    }

    /// Independent-intent negative control: two agents editing sibling views
    /// for unrelated reasons get no finding of any kind.
    #[test]
    fn sibling_files_in_independent_intents_produce_no_finding() {
        let first = candidate(
            "a",
            "Add a usage chart to the billing page",
            vec![claim(
                "file:resources/js/views/Billing.vue",
                Operation::Modify,
            )],
        );
        let second = candidate(
            "b",
            "Show connector health on the knowledge page",
            vec![claim(
                "file:resources/js/views/Knowledge.vue",
                Operation::Modify,
            )],
        );
        assert!(detect_pair(&first, &second).is_empty());
        assert!(detect_pair(&second, &first).is_empty());
    }

    #[test]
    fn independent_scopes_do_not_conflict() {
        let first = candidate(
            "a",
            "Add PayPal support to PaymentService",
            vec![claim("symbol:PaymentService", Operation::Extend)],
        );
        let second = candidate(
            "b",
            "Add avatar upload to UserProfile",
            vec![claim("api:POST /avatar", Operation::Add)],
        );
        assert!(detect_pair(&first, &second).is_empty());
    }

    #[test]
    fn two_destructive_operations_are_a_divergent_rewrite() {
        let first = candidate(
            "a",
            "Rewrite PaymentService on Stripe",
            vec![claim("symbol:PaymentService", Operation::Replace)],
        );
        let second = candidate(
            "b",
            "Rewrite PaymentService on Adyen",
            vec![claim("symbol:PaymentService", Operation::Replace)],
        );
        let conflicts = detect_pair(&first, &second);
        assert_eq!(conflicts[0].kind, "divergent_rewrite");
        assert_eq!(conflicts[0].severity, "HIGH");
    }

    #[test]
    fn two_additive_operations_share_a_contract() {
        let first = candidate(
            "a",
            "Add promotional credits",
            vec![claim("symbol:CreditLedger", Operation::Extend)],
        );
        let second = candidate(
            "b",
            "Add referral credits",
            vec![claim("symbol:CreditLedger", Operation::Extend)],
        );
        let conflicts = detect_pair(&first, &second);
        assert_eq!(conflicts[0].kind, "shared_contract");
        assert_eq!(conflicts[0].severity, "MEDIUM");
    }

    #[test]
    fn a_migration_scope_gets_ordering_advice_rather_than_a_provider() {
        let drop_column = candidate(
            "a",
            "Drop the legacy users.email column",
            vec![claim("schema:users.email", Operation::Remove)],
        );
        let extend = candidate(
            "b",
            "Extend users.email validation with stricter normalization",
            vec![claim("schema:users.email", Operation::Extend)],
        );
        let conflicts = detect_pair(&drop_column, &extend);
        assert_eq!(conflicts[0].kind, "destructive_vs_additive");
        assert_eq!(conflicts[0].severity, "HIGH");
        assert!(conflicts[0].suggestion.contains("migration order"));
        assert!(!conflicts[0].suggestion.contains("Provider"));
    }

    #[test]
    fn similar_work_is_reported_as_duplicate() {
        let first = candidate(
            "a",
            "Add retry support to BillingClient",
            vec![claim("symbol:BillingClient", Operation::Extend)],
        );
        let second = candidate(
            "b",
            "Implement retry support for BillingClient",
            vec![claim("symbol:BillingClient", Operation::Extend)],
        );
        let conflicts = detect_pair(&first, &second);
        let duplicate = conflicts
            .iter()
            .find(|conflict| conflict.kind == "duplicate_work")
            .expect("duplicate_work finding");
        assert_eq!(duplicate.evidence["asserted"], false);
        assert!(duplicate.suggestion.to_lowercase().contains("coordinate"));
    }

    #[test]
    fn pair_detection_is_repeatable_down_to_serialized_bytes() {
        let replace = candidate(
            "int_replace",
            "Replace PaymentService with StripePaymentService",
            vec![claim("symbol:PaymentService", Operation::Replace)],
        );
        let extend = candidate(
            "int_extend",
            "Add PayPal support to PaymentService",
            vec![claim("symbol:PaymentService", Operation::Extend)],
        );

        let expected = detect_pair(&replace, &extend);
        let expected_json = serde_json::to_vec(&expected).unwrap();
        for _ in 0..32 {
            let actual = detect_pair(&replace, &extend);
            assert_eq!(actual, expected);
            assert_eq!(serde_json::to_vec(&actual).unwrap(), expected_json);
        }

        let value = serde_json::to_value(&expected[0]).unwrap();
        for persistence_field in ["id", "status", "detected_at", "previously_settled"] {
            assert!(
                value.get(persistence_field).is_none(),
                "{persistence_field}"
            );
        }
    }

    #[test]
    fn claim_overlap_finding_is_repeatable_and_has_no_lifecycle_metadata() {
        let scope = Scope::parse("component:foremerge-core").unwrap();
        let first = claim_overlap_finding("int_source", "int_target", &scope);
        let second = claim_overlap_finding("int_source", "int_target", &scope);

        assert_eq!(first, second);
        let value = serde_json::to_value(first).unwrap();
        for persistence_field in ["id", "status", "detected_at", "previously_settled"] {
            assert!(
                value.get(persistence_field).is_none(),
                "{persistence_field}"
            );
        }
    }

    #[test]
    fn overlap_views_state_both_declared_operations() {
        let views = overlap_views(
            &[claim("symbol:PaymentService", Operation::Extend)],
            &[claim("symbol:PaymentService", Operation::Replace)],
        );
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].your_operation, Operation::Extend);
        assert_eq!(views[0].their_operation, Operation::Replace);
        assert_eq!(views[0].interaction, Interaction::DestructiveVsAdditive);
        assert!(views[0].asserted);
    }

    // --- prose inference, which now only serves CLI callers ---

    #[test]
    fn inference_withdraws_a_destructive_reading_of_a_peripheral_artefact() {
        let cache = Scope::parse("component:ThumbnailCache").unwrap();
        assert_eq!(
            infer_operation("Delete the flaky ThumbnailCache benchmark test", &cache),
            Some(Operation::Modify)
        );
        assert_eq!(
            infer_operation(
                "Retire the obsolete feature flag guarding ThumbnailCache",
                &cache
            ),
            Some(Operation::Modify)
        );
    }

    #[test]
    fn inference_withdraws_a_destructive_reading_when_the_scope_is_a_modifier() {
        let cache = Scope::parse("component:ThumbnailCache").unwrap();
        assert_eq!(
            infer_operation(
                "Move the ThumbnailCache eviction loop into a background task",
                &cache
            ),
            Some(Operation::Modify)
        );
    }

    #[test]
    fn inference_keeps_a_destructive_reading_that_governs_the_scope() {
        assert_eq!(
            infer_operation(
                "Add a migration to drop the legacy users.email column",
                &Scope::parse("schema:users.email").unwrap()
            ),
            Some(Operation::Remove)
        );
        assert_eq!(
            infer_operation(
                "Replace PaymentService with StripePaymentService",
                &Scope::parse("symbol:PaymentService").unwrap()
            ),
            Some(Operation::Replace)
        );
    }

    #[test]
    fn inference_returns_nothing_for_wording_it_does_not_know() {
        // "cut over" is ordinary English for a replacement and is not in the
        // vocabulary. Widening the list would only move the boundary, which is
        // why the declared operation exists.
        assert_eq!(
            infer_operation(
                "Cut PaymentService over to Stripe exclusively",
                &Scope::parse("symbol:PaymentService").unwrap()
            ),
            None
        );
    }

    #[test]
    fn subject_selection_still_names_things_for_suggestions() {
        assert_eq!(
            infer("Update PaymentService for the new flow", &[])
                .subject
                .as_deref(),
            Some("PaymentService")
        );
        assert_eq!(
            infer("No schema changes; behavior preserved.", &[]).subject,
            None
        );
        assert_eq!(
            infer("Rework billing::Ledger rounding", &[])
                .subject
                .as_deref(),
            Some("billing::Ledger")
        );
        assert_eq!(
            infer("Update the `invoice_totals` rollup logic", &[])
                .subject
                .as_deref(),
            Some("invoice_totals")
        );
        assert_eq!(
            infer(
                "Migrate rate limiting into the new GatewayService (tracked in JIRA_1234)",
                &[]
            )
            .subject
            .as_deref(),
            Some("GatewayService")
        );
    }

    // --- containment (I-002) ---

    fn scope(value: &str) -> Scope {
        Scope::parse(value).unwrap()
    }

    #[test]
    fn a_class_contains_its_members_on_a_double_colon_boundary() {
        for (container, inner) in [
            ("symbol:Invoice", "symbol:Invoice::total"),
            ("symbol:Outer", "symbol:Outer::Inner::run"),
            ("symbol:Outer::Inner", "symbol:Outer::Inner::run"),
            // Separators fold together in the full scope, as for an exact match.
            (
                "symbol:App\\Billing\\Invoice",
                "symbol:app/billing/Invoice::total",
            ),
            ("symbol:INVOICE", "symbol:invoice::Total"),
            // A dotted member reads as `::` (I-066), so its class contains it.
            (
                "symbol:CheckoutController",
                "symbol:CheckoutController.checkout",
            ),
        ] {
            assert_eq!(
                nesting(&scope(container), &scope(inner)),
                Some(Nesting::Full),
                "{container} should contain {inner}"
            );
        }
    }

    #[test]
    fn a_class_does_not_contain_a_longer_name_or_a_namespace_member() {
        for (container, inner) in [
            // A shared string prefix is not a segment boundary.
            ("symbol:Invoice", "symbol:InvoiceLine::total"),
            ("symbol:Invoice::to", "symbol:Invoice::total"),
            // A namespace separator is not a containment boundary.
            ("symbol:App\\Billing", "symbol:App\\Billing\\Invoice"),
            // A dot before a capitalized member stays a namespace separator.
            (
                "symbol:CheckoutController",
                "symbol:CheckoutController.Checkout",
            ),
            // Containment is strict and one way.
            ("symbol:Invoice::total", "symbol:Invoice"),
            ("symbol:Invoice", "symbol:Invoice"),
            ("symbol:Invoice::total", "symbol:Invoice::total"),
        ] {
            assert_eq!(
                nesting(&scope(container), &scope(inner)),
                None,
                "{container} must not contain {inner}"
            );
        }
    }

    #[test]
    fn a_class_named_with_and_without_its_namespace_nests_only_by_alias() {
        for (container, inner) in [
            (
                "symbol:App\\Services\\ConversationContextService",
                "symbol:ConversationContextService::buildContext",
            ),
            ("symbol:Report", "symbol:App\\Admin\\Report::render"),
            (
                "symbol:App\\Billing\\Report",
                "symbol:App\\Admin\\Report::render",
            ),
        ] {
            assert_eq!(
                nesting(&scope(container), &scope(inner)),
                Some(Nesting::Alias),
                "{container} should contain {inner} only by alias"
            );
        }
    }

    #[test]
    fn a_directory_contains_its_files_on_a_path_boundary() {
        for (container, inner) in [
            ("file:src/billing", "file:src/billing/ledger.rs"),
            ("file:src/billing/", "file:src/billing/ledger.rs"),
            ("file:src", "file:src/billing/ledger.rs"),
            ("file:src", "file:src/billing/"),
            ("file:SRC/Billing", "file:src/billing/Ledger.rs"),
        ] {
            assert_eq!(
                nesting(&scope(container), &scope(inner)),
                Some(Nesting::Full),
                "{container} should contain {inner}"
            );
        }
        for (container, inner) in [
            ("file:src/a", "file:src/ab.rs"),
            ("file:src/billing", "file:src/billing.rs"),
            ("file:src/billing/ledger.rs", "file:src/billing"),
            ("file:src/billing", "file:src/billing"),
            ("file:src/billing/", "file:src/billing"),
            ("file:/", "file:/etc/hosts"),
        ] {
            assert_eq!(
                nesting(&scope(container), &scope(inner)),
                None,
                "{container} must not contain {inner}"
            );
        }
    }

    /// File contains symbol needs a language adapter, and no other kind has
    /// a hierarchy Foremerge can read from the key alone.
    #[test]
    fn containment_never_crosses_kinds_or_reaches_other_kinds() {
        for (container, inner) in [
            ("file:src/billing.rs", "symbol:src/billing.rs::Ledger"),
            ("file:src/billing", "symbol:src/billing::Ledger"),
            ("symbol:Billing", "component:Billing::Ledger"),
            ("component:Billing", "component:Billing::Ledger"),
            ("api:/orders", "api:/orders/refunds"),
            ("schema:users", "schema:users::email"),
            ("test:tests/billing", "test:tests/billing/ledger.rs"),
        ] {
            assert_eq!(
                nesting(&scope(container), &scope(inner)),
                None,
                "{container} must not contain {inner}"
            );
        }
    }

    /// The case that most matters: one agent deletes a class while another
    /// changes one of its methods. The finding names the method whichever
    /// side published first, and asserts.
    #[test]
    fn removing_a_class_against_modifying_its_method_is_asserted_on_the_method() {
        let remove_class = candidate(
            "a",
            "Delete the checkout controller",
            vec![claim("symbol:CheckoutController", Operation::Remove)],
        );
        let modify_method = candidate(
            "b",
            "Validate the basket before checkout",
            vec![claim(
                "symbol:CheckoutController::checkout",
                Operation::Modify,
            )],
        );
        for (source, target) in [
            (&remove_class, &modify_method),
            (&modify_method, &remove_class),
        ] {
            let conflicts = detect_pair(source, target);
            assert_eq!(conflicts.len(), 1, "{conflicts:?}");
            let finding = &conflicts[0];
            assert_eq!(finding.kind, "destructive_vs_additive");
            assert_eq!(finding.severity, "HIGH");
            assert_eq!(finding.evidence["asserted"], true);
            assert_eq!(finding.evidence["overlap"], "a member of a declared class");
            assert_eq!(
                finding.scope.as_ref().unwrap().precise(),
                "symbol:checkoutcontroller::checkout",
                "the finding names the inner scope"
            );
            assert_eq!(
                finding.evidence["containment"]["container"]["key"],
                "CheckoutController"
            );
            assert_eq!(
                finding.evidence["containment"]["contained"]["key"],
                "CheckoutController::checkout"
            );
            assert!(finding.explanation.contains("inside it"), "{finding:?}");
            assert!(!finding.suggestion.contains("Provider"), "{finding:?}");
        }
    }

    #[test]
    fn removing_a_directory_against_modifying_a_file_in_it_is_asserted_on_the_file() {
        let conflicts = detect_pair(
            &candidate(
                "a",
                "Retire the billing module",
                vec![claim("file:src/billing/", Operation::Remove)],
            ),
            &candidate(
                "b",
                "Round ledger totals",
                vec![claim("file:src/billing/ledger.rs", Operation::Modify)],
            ),
        );
        assert_eq!(conflicts.len(), 1, "{conflicts:?}");
        assert_eq!(conflicts[0].severity, "HIGH");
        assert_eq!(conflicts[0].evidence["asserted"], true);
        assert_eq!(
            conflicts[0].scope.as_ref().unwrap().key,
            "src/billing/ledger.rs"
        );
        assert_eq!(
            conflicts[0].evidence["overlap"],
            "a path inside a declared directory"
        );
    }

    /// Changing a class need not touch the one method another agent removes,
    /// so the pair is surfaced, never asserted.
    #[test]
    fn an_additive_operation_on_the_container_is_only_a_candidate() {
        for (container_operation, inner_operation, kind) in [
            (
                Operation::Modify,
                Operation::Remove,
                "destructive_vs_additive",
            ),
            (
                Operation::Extend,
                Operation::Rename,
                "destructive_vs_additive",
            ),
            (Operation::Modify, Operation::Modify, "shared_contract"),
        ] {
            let conflicts = detect_pair(
                &candidate(
                    "a",
                    "Rework PaymentService",
                    vec![claim("symbol:PaymentService", container_operation)],
                ),
                &candidate(
                    "b",
                    "Change charging",
                    vec![claim("symbol:PaymentService::charge", inner_operation)],
                ),
            );
            assert_eq!(conflicts[0].kind, kind);
            assert_eq!(conflicts[0].severity, "MEDIUM");
            assert_eq!(conflicts[0].evidence["asserted"], false);
            assert_eq!(
                conflicts[0].scope.as_ref().unwrap().key,
                "PaymentService::charge"
            );
        }
    }

    /// The class named with its namespace on one side and without on the
    /// other is the outside readers' example. Like a tier 2 match it is
    /// surfaced and capped, even when the class is being deleted.
    #[test]
    fn a_containment_found_only_through_the_alias_is_capped_below_high() {
        let conflicts = detect_pair(
            &candidate(
                "a",
                "Remove the context service",
                vec![claim(
                    "symbol:App\\Services\\ConversationContextService",
                    Operation::Remove,
                )],
            ),
            &candidate(
                "b",
                "Trim history in buildContext",
                vec![claim(
                    "symbol:ConversationContextService::buildContext",
                    Operation::Modify,
                )],
            ),
        );
        assert_eq!(conflicts.len(), 1, "{conflicts:?}");
        assert_eq!(conflicts[0].kind, "destructive_vs_additive");
        assert_eq!(conflicts[0].severity, "MEDIUM");
        assert_eq!(conflicts[0].evidence["asserted"], false);
        assert_eq!(
            conflicts[0].scope.as_ref().unwrap().key,
            "ConversationContextService::buildContext"
        );
        assert!(conflicts[0].evidence["containment"].is_object());
    }

    #[test]
    fn an_inferred_operation_on_a_container_is_capped_below_high() {
        let conflicts = detect_pair(
            &candidate(
                "a",
                "Delete the checkout controller",
                vec![ScopeClaim::inferred(
                    scope("symbol:CheckoutController"),
                    Operation::Remove,
                )],
            ),
            &candidate(
                "b",
                "Validate the basket",
                vec![claim(
                    "symbol:CheckoutController::checkout",
                    Operation::Modify,
                )],
            ),
        );
        assert_eq!(conflicts[0].severity, "MEDIUM");
        assert_eq!(conflicts[0].evidence["asserted"], false);
    }

    /// Negative controls: names that share a string prefix but not a segment.
    #[test]
    fn unrelated_classes_and_sibling_paths_do_not_collide() {
        assert!(
            detect_pair(
                &candidate(
                    "a",
                    "Remove invoices",
                    vec![claim("symbol:Invoice", Operation::Remove)]
                ),
                &candidate(
                    "b",
                    "Change line totals",
                    vec![claim("symbol:InvoiceLine::total", Operation::Modify)]
                ),
            )
            .is_empty()
        );
        assert!(
            detect_pair(
                &candidate(
                    "a",
                    "Remove module a",
                    vec![claim("file:src/a", Operation::Remove)]
                ),
                &candidate(
                    "b",
                    "Change ab",
                    vec![claim("file:src/ab.rs", Operation::Modify)]
                ),
            )
            .is_empty()
        );
    }

    #[test]
    fn relying_on_what_another_plan_changes_is_found_before_any_code() {
        let uses = candidate(
            "a",
            "Add a report module",
            vec![
                claim("file:pkg/report.py", Operation::Add),
                claim("symbol:strutils::cardinalize", Operation::Use),
            ],
        );
        for (operation, severity, kind) in [
            (Operation::Rename, "HIGH", "destructive_vs_additive"),
            (Operation::Remove, "HIGH", "destructive_vs_additive"),
            (Operation::Replace, "HIGH", "destructive_vs_additive"),
            (Operation::Migrate, "HIGH", "destructive_vs_additive"),
            (Operation::Modify, "MEDIUM", "shared_contract"),
        ] {
            let changes = candidate(
                "b",
                "Tidy the string helpers",
                vec![claim("symbol:strutils::cardinalize", operation)],
            );
            for conflicts in [detect_pair(&uses, &changes), detect_pair(&changes, &uses)] {
                assert_eq!(conflicts.len(), 1, "{operation:?}");
                assert_eq!(conflicts[0].severity, severity);
                assert_eq!(conflicts[0].kind, kind);
                assert!(conflicts[0].explanation.contains("relies on"));
                assert!(conflicts[0].suggestion.contains("changing branch"));
            }
        }
    }

    #[test]
    fn relying_on_something_nobody_changes_is_not_a_finding() {
        let uses = |scope: &str| candidate("a", "Add a report", vec![claim(scope, Operation::Use)]);
        for other in [
            claim("symbol:strutils::cardinalize", Operation::Use),
            claim("symbol:strutils::cardinalize", Operation::Add),
            claim("symbol:strutils::cardinalize", Operation::Extend),
            // Close in wording, but another name.
            claim("symbol:strutils::cardinalize_all", Operation::Remove),
            claim("symbol:cardinalize_strutils", Operation::Remove),
        ] {
            let other = candidate("b", "Other work", vec![other]);
            assert!(detect_pair(&uses("symbol:strutils::cardinalize"), &other).is_empty());
        }
        // An edited file is not a changed dependency; a deleted one is.
        let edit = candidate(
            "b",
            "Other",
            vec![claim("file:src/a.py", Operation::Modify)],
        );
        let delete = candidate(
            "b",
            "Other",
            vec![claim("file:src/a.py", Operation::Remove)],
        );
        assert!(detect_pair(&uses("file:src/a.py"), &edit).is_empty());
        assert_eq!(
            detect_pair(&uses("file:src/a.py"), &delete)[0].severity,
            "HIGH"
        );
    }

    /// Containment never rates a pair above what the same two declared
    /// operations on one identical scope would get.
    #[test]
    fn containment_is_never_more_severe_than_the_identical_scope() {
        let rank = |severity: &str| if severity == "HIGH" { 2 } else { 1 };
        for &container_operation in Operation::ALL {
            for &inner_operation in Operation::ALL {
                for (container, inner) in [
                    ("symbol:Ledger", "symbol:Ledger::post"),
                    ("file:src/ledger", "file:src/ledger/post.rs"),
                ] {
                    let nested = detect_pair(
                        &candidate("a", "first", vec![claim(container, container_operation)]),
                        &candidate("b", "second", vec![claim(inner, inner_operation)]),
                    );
                    let identical = detect_pair(
                        &candidate("a", "first", vec![claim(inner, container_operation)]),
                        &candidate("b", "second", vec![claim(inner, inner_operation)]),
                    );
                    if identical.is_empty() {
                        assert!(nested.is_empty());
                        continue;
                    }
                    if nested.is_empty() {
                        // A file that only changes is no finding for work
                        // that relies on its directory, or the reverse.
                        assert!(
                            !container_operation.changes() || !inner_operation.changes(),
                            "{container_operation:?} {container} against {inner_operation:?}"
                        );
                        continue;
                    }
                    assert_eq!(nested[0].kind, identical[0].kind);
                    assert!(
                        rank(&nested[0].severity) <= rank(&identical[0].severity),
                        "{container_operation:?} {container} against {inner_operation:?} {inner}"
                    );
                    assert_eq!(
                        nested[0].severity == "HIGH",
                        container_operation.destructive() && identical[0].severity == "HIGH",
                        "only a destroyed container reaches HIGH"
                    );
                }
            }
        }
    }

    /// Regression: a pair on one identical scope keeps the kind, severity and
    /// scope identity it had before containment existed, and its evidence
    /// carries no containment.
    #[test]
    fn an_identical_scope_pair_keeps_its_kind_severity_and_identity() {
        for value in [
            "symbol:PaymentService",
            "symbol:App\\Billing\\Report::render",
            "file:src/billing/ledger.rs",
            "file:src/billing/",
        ] {
            for &first in Operation::ALL {
                for &second in Operation::ALL {
                    let conflicts = detect_pair(
                        &candidate("a", "first plan", vec![claim(value, first)]),
                        &candidate("b", "other plan", vec![claim(value, second)]),
                    );
                    let relies = !first.changes() || !second.changes();
                    let Some(interaction) = Interaction::classify(first, second).filter(|kind| {
                        !(relies
                            && *kind == Interaction::SharedContract
                            && value.starts_with("file:"))
                    }) else {
                        assert!(relies && conflicts.is_empty(), "{first:?} {second:?}");
                        continue;
                    };
                    assert_eq!(conflicts[0].kind, interaction.as_str());
                    assert_eq!(conflicts[0].severity, interaction.severity());
                    assert_eq!(conflicts[0].evidence["asserted"], true);
                    assert_eq!(conflicts[0].evidence["overlap"], "the same semantic scope");
                    assert!(conflicts[0].evidence.get("containment").is_none());
                    assert_eq!(conflicts[0].scope, Some(scope(value)));
                }
            }
        }
        // The exact pair keeps its identity when a containment pair sits
        // beside it in the same two intents.
        let conflicts = detect_pair(
            &candidate(
                "a",
                "Replace PaymentService",
                vec![claim("symbol:PaymentService", Operation::Replace)],
            ),
            &candidate(
                "b",
                "Extend PaymentService",
                vec![
                    claim("symbol:PaymentService", Operation::Extend),
                    claim("symbol:PaymentService::charge", Operation::Modify),
                ],
            ),
        );
        let exact = conflicts
            .iter()
            .find(|conflict| conflict.scope == Some(scope("symbol:PaymentService")))
            .expect("the exact finding");
        assert_eq!(exact.kind, "destructive_vs_additive");
        assert_eq!(exact.severity, "HIGH");
        assert!(exact.evidence.get("containment").is_none());
        assert!(conflicts.iter().any(|conflict| {
            conflict.scope == Some(scope("symbol:PaymentService::charge"))
                && conflict.evidence["containment"].is_object()
        }));
    }

    /// Storage keeps the first finding for an identity, so a HIGH containment
    /// that sorts below a MEDIUM exact match on the same member and kind must
    /// be moved ahead of it, or it would never gate acceptance.
    #[test]
    fn the_strongest_finding_for_one_identity_is_recorded_first() {
        let conflicts = detect_pair(
            &candidate(
                "a",
                "Delete the ledger",
                vec![
                    claim("symbol:Ledger", Operation::Remove),
                    ScopeClaim::inferred(scope("symbol:Ledger::post"), Operation::Remove),
                ],
            ),
            &candidate(
                "b",
                "Post in batches",
                vec![claim("symbol:Ledger::post", Operation::Extend)],
            ),
        );
        let on_post: Vec<_> = conflicts
            .iter()
            .filter(|conflict| {
                conflict.kind == "destructive_vs_additive"
                    && conflict.scope.as_ref().map(Scope::precise)
                        == Some("symbol:ledger::post".to_string())
            })
            .collect();
        assert_eq!(on_post.len(), 2, "{conflicts:?}");
        assert_eq!(on_post[0].severity, "HIGH");
        assert_eq!(on_post[0].evidence["asserted"], true);
        assert_eq!(on_post[1].severity, "MEDIUM");
    }

    /// Two containment overlaps seen from opposite sides, A's class over B's
    /// method and B's class over A's method, share one scope pair. When only
    /// the second is asserted, it must win whatever order either intent listed
    /// its scopes in, and whichever intent publishes first: picking by order
    /// once stored MEDIUM for one permutation and let acceptance through.
    #[test]
    fn an_asserted_containment_survives_every_scope_order() {
        let a_scopes = [
            ScopeClaim::inferred(scope("symbol:Ledger"), Operation::Modify),
            claim("symbol:Ledger::post", Operation::Modify),
        ];
        let b_scopes = [
            ScopeClaim::inferred(scope("symbol:Ledger::post"), Operation::Modify),
            claim("symbol:Ledger", Operation::Remove),
        ];
        let orders = |scopes: &[ScopeClaim; 2]| {
            [
                vec![scopes[0].clone(), scopes[1].clone()],
                vec![scopes[1].clone(), scopes[0].clone()],
            ]
        };
        for a_order in orders(&a_scopes) {
            for b_order in orders(&b_scopes) {
                let a = candidate("a", "Post entries", a_order.clone());
                let b = candidate("b", "Retire the old type", b_order.clone());
                for (source, target) in [(&a, &b), (&b, &a)] {
                    let conflicts = detect_pair(source, target);
                    let first_on_post = conflicts
                        .iter()
                        .find(|conflict| {
                            conflict.kind == "destructive_vs_additive"
                                && conflict.scope.as_ref().map(Scope::precise)
                                    == Some("symbol:ledger::post".to_string())
                        })
                        .unwrap_or_else(|| {
                            panic!(
                                "no destructive finding on the method for {} then {}: {conflicts:?}",
                                source.id, target.id
                            )
                        });
                    assert_eq!(
                        (
                            first_on_post.severity.as_str(),
                            &first_on_post.evidence["asserted"]
                        ),
                        ("HIGH", &json!(true)),
                        "{} then {}, scopes {a_order:?} / {b_order:?}",
                        source.id,
                        target.id
                    );
                }
            }
        }
    }

    /// Control: the same shapes against an unrelated class never reach HIGH,
    /// in any order.
    #[test]
    fn an_unrelated_class_stays_below_high_in_every_scope_order() {
        let a_scopes = [
            ScopeClaim::inferred(scope("symbol:Ledger"), Operation::Modify),
            claim("symbol:Ledger::post", Operation::Modify),
        ];
        let b_scopes = [
            ScopeClaim::inferred(scope("symbol:Journal::post"), Operation::Modify),
            claim("symbol:Journal", Operation::Remove),
        ];
        for a_order in [a_scopes.to_vec(), a_scopes.iter().rev().cloned().collect()] {
            for b_order in [b_scopes.to_vec(), b_scopes.iter().rev().cloned().collect()] {
                let a = candidate("a", "Post entries", a_order.clone());
                let b = candidate("b", "Retire the old type", b_order);
                for (source, target) in [(&a, &b), (&b, &a)] {
                    let conflicts = detect_pair(source, target);
                    assert!(
                        conflicts.iter().all(|conflict| conflict.severity != "HIGH"),
                        "{conflicts:?}"
                    );
                }
            }
        }
    }

    /// I-095: one shared file against five copies of it is one view, the
    /// asserted one, not one per copy.
    #[test]
    fn overlap_views_list_one_view_per_scope_keeping_the_strongest() {
        let copies: Vec<ScopeClaim> = [
            ".codex/skills/foremerge/SKILL.md",
            ".claude/skills/foremerge/SKILL.md",
            ".agents/skills/foremerge/SKILL.md",
            ".cursor/skills/foremerge/SKILL.md",
            "plugins/foremerge/skills/foremerge/SKILL.md",
        ]
        .iter()
        .map(|path| claim(&format!("file:{path}"), Operation::Modify))
        .collect();
        let one = [claim(
            "file:.codex/skills/foremerge/SKILL.md",
            Operation::Modify,
        )];
        let views = overlap_views(&one, &copies);
        assert_eq!(views.len(), 1, "{views:?}");
        assert!(views[0].asserted);
        assert_eq!(views[0].scope.key, ".codex/skills/foremerge/SKILL.md");
        // From the other side only the copy that is the same file meets it:
        // the four other copies share its name in different directories,
        // which the path rule no longer reads as an overlap (I-004).
        assert_eq!(overlap_views(&copies, &one).len(), 1);

        // A file reached both by name and through its directory is one view:
        // the destroyed directory's, which is stronger than a shared edit.
        let views = overlap_views(
            &[
                claim("file:src/billing/", Operation::Remove),
                claim("file:src/billing/ledger.rs", Operation::Modify),
            ],
            &[claim("file:src/billing/ledger.rs", Operation::Modify)],
        );
        assert_eq!(views.len(), 1, "{views:?}");
        assert_eq!(views[0].scope.key, "src/billing/ledger.rs");
        assert_eq!(views[0].interaction, Interaction::DestructiveVsAdditive);
        assert_eq!(views[0].your_operation, Operation::Remove);
        assert_eq!(
            views[0]
                .contained_in
                .as_ref()
                .map(|container| container.key.as_str()),
            Some("src/billing/")
        );
        assert!(views[0].asserted);
    }
}
