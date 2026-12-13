//! The domain and wire types of the Foremerge protocol.
//!
//! A Cloud coordinator reads and writes the same types, so nothing here
//! depends on the ledger, Git or a client.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub mod sync;

/// Every scope kind Foremerge accepts, with what it names.
///
/// This table is the 1.0 vocabulary. Input is checked against it, the MCP
/// schema's enum is built from it, and a test holds `docs/protocol.md`, the
/// README, the OpenAPI spec and the skill to it. Adding a kind is additive;
/// changing what an existing kind names is a breaking change, because agents
/// that follow the old meaning stop meeting agents that follow the new one.
///
/// A path is always `file`, whatever the file holds: `file` is the only kind
/// the ChangeSet scope check and directory containment read, so a test or
/// configuration path filed under `test` or `config` covers nothing. It shows
/// as drift when the intent declares other `file` scopes, and goes unchecked
/// when it declares none. Those kinds name a test or a setting instead.
pub const SCOPE_KINDS: &[(&str, &str)] = &[
    (
        "symbol",
        "A named code construct: a type, function, method or member, written Class::method.",
    ),
    (
        "api",
        "An entry point that is called: an HTTP route such as POST /orders, an RPC method, an MCP tool or a CLI command.",
    ),
    (
        "schema",
        "A stored data structure: a table, column, index or persisted document format.",
    ),
    (
        "config",
        "A configuration setting, by its key, such as services.mail.driver. The file that holds it is a file scope.",
    ),
    (
        "infra",
        "Build, CI, deployment or runtime infrastructure: a pipeline, container, server or queue.",
    ),
    (
        "test",
        "A test, suite or fixture, by its name, such as CheckoutTest::refund. The test file is a file scope.",
    ),
    (
        "migration",
        "A named, ordered change between versions of stored data or a format.",
    ),
    (
        "env",
        "An environment variable, by its name and never its value.",
    ),
    (
        "file",
        "A repository-relative file or directory path. Every path is a file scope, tests and configuration files included.",
    ),
    (
        "component",
        "A unit of implementation larger than one symbol: a module, service, UI component or subsystem, by name.",
    ),
    (
        "contract",
        "What is sent, received or emitted across a boundary that both sides depend on: a payload, event, message format, protocol, error code or provider interface.",
    ),
    (
        "domain",
        "A product or feature area that spans components, such as payments. Not a ticket or issue id.",
    ),
];

/// The names in [`SCOPE_KINDS`], in its order.
pub fn scope_kind_names() -> Vec<&'static str> {
    SCOPE_KINDS.iter().map(|(name, _)| *name).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Scope {
    pub kind: String,
    pub key: String,
}

impl Scope {
    pub fn new(kind: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            kind: kind.into().to_lowercase(),
            key: key.into(),
        }
    }

    pub fn parse(value: &str) -> anyhow::Result<Self> {
        let (kind, key) = value.split_once(':').ok_or_else(|| {
            anyhow::anyhow!(
                "INVALID_INPUT: invalid scope '{value}'; expected KIND:KEY, for example symbol:PaymentService"
            )
        })?;
        if kind.trim().is_empty() || key.trim().is_empty() {
            anyhow::bail!("INVALID_INPUT: invalid scope '{value}'; kind and key must be non-empty");
        }
        let kind = kind.trim().to_lowercase();
        if !SCOPE_KINDS.iter().any(|(name, _)| *name == kind) {
            anyhow::bail!(
                "INVALID_INPUT: unknown scope kind '{kind}'; use one of {}",
                scope_kind_names().join(", ")
            );
        }
        Ok(Self::new(kind, key.trim()))
    }

    pub fn normalized(&self) -> anyhow::Result<Self> {
        Self::parse(&format!("{}:{}", self.kind, self.key))
    }

    /// The identity two agents must agree on for an overlap to be detected.
    ///
    /// Symbol keys are reduced to their last two `::` segments with any
    /// namespace, module or path prefix removed, so
    /// `App\Services\Report::render` and `Report::render` are one scope rather
    /// than two. Agents describe the same method differently, and before this
    /// they simply never collided. A member written with a dot,
    /// `CheckoutController.checkout`, is first read as
    /// `CheckoutController::checkout` (see `split_dotted_member`), so it keeps
    /// its class instead of reducing to `checkout`.
    ///
    /// The deliberate cost is that two same-named classes in different
    /// namespaces now share a scope and can warn about each other. For an
    /// advisory system that is the right direction to err: a spurious warning
    /// is cheap, and a missed collision is the failure the tool exists to
    /// prevent. Other scope kinds keep their key verbatim, because a path or a
    /// route is already unambiguous and truncating it would lose meaning.
    ///
    /// Ledgers store this value, so changing what it returns for any key
    /// needs a schema bump whose migration recomputes it (see `Store::migrate`).
    pub fn canonical(&self) -> String {
        let key = if self.kind.eq_ignore_ascii_case("symbol") {
            normalize_symbol_key(&symbol_member_key(&self.key))
        } else {
            self.key.to_lowercase()
        };
        format!("{}:{}", self.kind.to_lowercase(), key)
    }

    /// The strictest identity for a scope: everything [`Scope::canonical`]
    /// keeps, plus the namespace or path prefix it discards.
    ///
    /// `canonical` deliberately reduces `App\Billing\Report::render` to
    /// `report::render` so differently qualified names still meet. That is the
    /// right net for *finding* an overlap and the wrong one for *asserting*
    /// one: `App\Billing\Report::render` and `App\Admin\Report::render` reduce
    /// to the same name while naming unrelated code, and an asserted HIGH
    /// finding blocks acceptance rather than merely warning. A detector
    /// stating a conflict on its own authority compares this; a match on
    /// `canonical` alone is a fuzzy alias and stays advisory.
    ///
    /// Separators are still folded together, because `App\Services\Report`,
    /// `app/services/Report` and `app.services.Report` name one thing. Only
    /// the discarding of prefixes is undone. A dotted member is read as
    /// `Class::member` here too, so `CheckoutController.checkout` and
    /// `CheckoutController::checkout` are one precise scope.
    ///
    /// Stored like `canonical`, with the same rule for changing it.
    pub fn precise(&self) -> String {
        let key = if self.kind.eq_ignore_ascii_case("symbol") {
            symbol_member_key(&self.key)
                .split("::")
                .map(str::trim)
                .filter(|segment| !segment.is_empty())
                .map(|segment| segment.replace(['\\', '/'], ".").to_lowercase())
                .collect::<Vec<_>>()
                .join("::")
        } else {
            self.key.to_lowercase()
        };
        format!("{}:{}", self.kind.to_lowercase(), key)
    }

    /// The key without an operation written onto its end, and the operation
    /// that was meant, or `None` when the key ends with no operation word.
    ///
    /// Agents sometimes write `file:src/app.rs:modify`, folding the operation
    /// into the key. The key is then `src/app.rs:modify`, which never meets
    /// `file:src/app.rs` and which the ChangeSet scope check reports as an
    /// unmet scope beside a drifted path. This only recognizes the mistake so
    /// the caller can warn; the key is stored as written.
    ///
    /// After `=` the word is read on any kind, as claim and work query already
    /// read it. After `:` it must follow a single colon, so
    /// `symbol:Cart::remove` is a method and not a mistake, and `symbol` and
    /// `api` keys are never read this way, because a member and a custom
    /// method such as `POST /v1/jobs/{id}:cancel` end in a word legitimately.
    /// Besides the operation names, `create` and `delete` are read as `add`
    /// and `remove`, the two other words agents were seen writing there.
    pub fn trailing_operation(&self) -> Option<(String, Operation)> {
        let key = self.key.trim();
        let separator = key.rfind([':', '='])?;
        if key.as_bytes()[separator] == b':'
            && (self.kind.eq_ignore_ascii_case("symbol") || self.kind.eq_ignore_ascii_case("api"))
        {
            return None;
        }
        let word = key[separator + 1..].trim();
        let operation = match word.to_ascii_lowercase().as_str() {
            "create" => Operation::Add,
            "delete" => Operation::Remove,
            other => Operation::ALL
                .iter()
                .copied()
                .find(|operation| operation.as_str() == other)?,
        };
        let stem = &key[..separator];
        if stem.ends_with(':') {
            return None;
        }
        let stem = stem.trim();
        if stem.is_empty() {
            return None;
        }
        Some((stem.to_string(), operation))
    }
}

/// A symbol key with a dotted member written as `Class::member`, or the key
/// unchanged when it has none.
fn symbol_member_key(key: &str) -> std::borrow::Cow<'_, str> {
    match split_dotted_member(key) {
        Some(split) => std::borrow::Cow::Owned(split),
        None => std::borrow::Cow::Borrowed(key),
    }
}

/// The `Class::member` reading of a symbol key that writes a class member
/// with a dot, or `None` when the key has no such member.
///
/// Python, JavaScript, TypeScript, Java and C# write members with a dot, so
/// agents write `CheckoutController.checkout`. Read as a namespace path, that
/// reduced to `checkout`: it met every other `checkout` (`Cart.checkout`) and
/// at best fuzzily met `CheckoutController::checkout`, the same method
/// (I-066, COR-1226).
///
/// A dot also separates namespaces (`App.Services.Report`,
/// `com.example.Report`), and nothing in the key itself tells the two apart.
/// This is a naming convention, not a proof: a member starting with an ASCII
/// lowercase letter or `_` directly after a name starting with an ASCII
/// uppercase letter is read as a member, and anything else keeps the
/// namespace reading. So `Acme.utils` is read as a member even if `utils` is a
/// namespace, while a PascalCase member (`Controller.Checkout`), an
/// all-lowercase module path (`app.services.report`) and a member named like
/// a file extension in `FILE_EXTENSIONS` (`Checkout.ts`, `Widget.json`) keep
/// the namespace reading. Both lists are part of every stored identity, so
/// changing either one needs a ledger migration. Only the last `::` segment is
/// examined, because only it can hold a member.
fn split_dotted_member(key: &str) -> Option<String> {
    let key = key.trim();
    let segment_start = key.rfind("::").map_or(0, |index| index + 2);
    let segment = &key[segment_start..];
    let dot = segment.rfind(['\\', '/', '.'])?;
    if segment.as_bytes()[dot] != b'.' {
        return None;
    }
    let member = segment[dot + 1..].trim();
    let owner_start = segment[..dot].rfind(['\\', '/', '.']).map_or(0, |i| i + 1);
    let owner = segment[owner_start..dot].trim();
    const FILE_EXTENSIONS: &[&str] = &[
        "c", "cc", "cpp", "cs", "css", "go", "h", "hpp", "html", "java", "js", "json", "jsx", "kt",
        "md", "php", "py", "rb", "rs", "scss", "sql", "swift", "toml", "ts", "tsx", "txt", "vue",
        "xml", "yaml", "yml",
    ];
    let starts_lower = member
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_');
    let owner_is_type = owner
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_uppercase());
    if !starts_lower || !owner_is_type || FILE_EXTENSIONS.contains(&member) {
        return None;
    }
    let dot = segment_start + dot;
    Some(format!("{}::{}", &key[..dot], &key[dot + 1..]))
}

/// Reduce a symbol key to `container::member`, or `member` when it has no
/// container, discarding namespace and path prefixes in either part.
fn normalize_symbol_key(key: &str) -> String {
    let segments: Vec<&str> = key
        .split("::")
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.is_empty() {
        return key.trim().to_lowercase();
    }
    let start = segments.len().saturating_sub(2);
    segments[start..]
        .iter()
        .map(|segment| {
            // Whatever separator the language uses, only the final name
            // identifies the thing: `App\Services\Report`, `app/services/Report`
            // and `app.services.Report` all name `Report`.
            segment
                .rsplit(['\\', '/', '.'])
                .next()
                .unwrap_or(segment)
                .trim()
                .to_lowercase()
        })
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("::")
}

/// What an intent will do to one semantic scope.
///
/// Declared by the agent rather than inferred from its prose. The agent
/// already knows which it means, and English paraphrase is not recoverable by
/// keyword matching: "consolidate onto Stripe", "cut over to Stripe" and
/// "replace with Stripe" are one operation written three ways, and a fixed
/// vocabulary will always be one phrasing behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    /// Introduce something that did not exist.
    Add,
    /// Widen an existing thing while preserving what depends on it.
    Extend,
    /// Change behaviour without removing an extension point.
    Modify,
    /// Substitute a different implementation for this one.
    Replace,
    /// Delete this thing.
    Remove,
    /// Change this thing's name or address.
    Rename,
    /// Move this thing to a new representation, ordered against its readers.
    Migrate,
    /// Rely on this thing without changing it: call it, import it, read it.
    Use,
}

impl Operation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Extend => "extend",
            Self::Modify => "modify",
            Self::Replace => "replace",
            Self::Remove => "remove",
            Self::Rename => "rename",
            Self::Migrate => "migrate",
            Self::Use => "use",
        }
    }

    pub const ALL: &'static [Operation] = &[
        Self::Add,
        Self::Extend,
        Self::Modify,
        Self::Replace,
        Self::Remove,
        Self::Rename,
        Self::Migrate,
        Self::Use,
    ];

    /// Removes or relocates what other work may depend on.
    pub fn destructive(self) -> bool {
        matches!(
            self,
            Self::Replace | Self::Remove | Self::Rename | Self::Migrate
        )
    }

    /// Changes this thing in any way. Only `use` does not.
    pub fn changes(self) -> bool {
        self != Self::Use
    }

    /// Preserves what other work depends on.
    pub fn additive(self) -> bool {
        matches!(self, Self::Add | Self::Extend | Self::Modify)
    }

    pub fn parse(value: &str) -> anyhow::Result<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|operation| operation.as_str().eq_ignore_ascii_case(value.trim()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "INVALID_INPUT: unknown operation '{value}'; use one of {}",
                    Self::ALL
                        .iter()
                        .map(|operation| operation.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    }
}

/// A semantic scope together with what the declaring intent will do to it.
///
/// An intent commonly treats its scopes differently, replacing one while
/// adding another, so the operation belongs here rather than on the intent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ScopeClaim {
    #[serde(flatten)]
    pub scope: Scope,
    pub operation: Operation,
    /// True when the operation was inferred from prose instead of declared,
    /// which happens only for CLI callers who write a `--scope` without the
    /// `=OPERATION` suffix. An inferred operation never produces an asserted
    /// conflict.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inferred: bool,
}

impl ScopeClaim {
    pub fn new(scope: Scope, operation: Operation) -> Self {
        Self {
            scope,
            operation,
            inferred: false,
        }
    }

    pub fn inferred(scope: Scope, operation: Operation) -> Self {
        Self {
            scope,
            operation,
            inferred: true,
        }
    }

    pub fn normalized(&self) -> anyhow::Result<Self> {
        Ok(Self {
            scope: self.scope.normalized()?,
            operation: self.operation,
            inferred: self.inferred,
        })
    }
}

/// How two declared operations on the same scope relate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Interaction {
    /// One intent removes or relocates what the other is building on.
    DestructiveVsAdditive,
    /// Both intents replace the same thing, toward different designs.
    DivergentRewrite,
    /// Both intents grow the same thing and must agree on its shape.
    SharedContract,
}

impl Interaction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DestructiveVsAdditive => "destructive_vs_additive",
            Self::DivergentRewrite => "divergent_rewrite",
            Self::SharedContract => "shared_contract",
        }
    }

    /// The factual relationship between two declared operations. Returns
    /// `None` when the pair implies no interaction worth surfacing.
    ///
    /// Relying on a thing meets another intent only when that intent changes
    /// what is relied on: not another use, and not an `add` or `extend`,
    /// which leave what is already there as it was.
    pub fn classify(left: Operation, right: Operation) -> Option<Self> {
        let change = match (left, right) {
            (Operation::Use, other) | (other, Operation::Use) => Some(other),
            _ => None,
        };
        if let Some(change) = change {
            return match change {
                Operation::Use | Operation::Add | Operation::Extend => None,
                Operation::Modify => Some(Self::SharedContract),
                Operation::Replace | Operation::Remove | Operation::Rename | Operation::Migrate => {
                    Some(Self::DestructiveVsAdditive)
                }
            };
        }
        if (left.destructive() && right.additive()) || (right.destructive() && left.additive()) {
            return Some(Self::DestructiveVsAdditive);
        }
        if left.destructive() && right.destructive() {
            return Some(Self::DivergentRewrite);
        }
        Some(Self::SharedContract)
    }

    /// Severity for an interaction both sides declared. Inferred operations
    /// are capped separately by the detector and never reach HIGH.
    pub fn severity(self) -> &'static str {
        match self {
            Self::DestructiveVsAdditive | Self::DivergentRewrite => "HIGH",
            Self::SharedContract => "MEDIUM",
        }
    }
}

/// One overlapping scope between two intents, stated as fact.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ScopeOverlapView {
    /// Your declared scope, or for a containment match the scope inside the
    /// container (the member, the file), whichever side declared it.
    pub scope: Scope,
    pub your_operation: Operation,
    pub their_operation: Operation,
    pub interaction: Interaction,
    /// False when either side's operation was inferred from prose, when the
    /// scopes matched loosely, or when a containment match's container is
    /// not being destroyed.
    pub asserted: bool,
    /// Set for a containment match: the declared class or directory that
    /// contains `scope`. Either side may have declared it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contained_in: Option<Scope>,
}

/// Another agent's active intent surfaced for the caller to assess.
///
/// Foremerge retrieves candidates and states what overlaps; the calling agent
/// decides what it means and records that decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct RelatedWork {
    pub intent_id: String,
    pub agent_id: String,
    pub agent: String,
    pub task: String,
    pub summary: String,
    pub status: String,
    pub overlap: Vec<ScopeOverlapView>,
    /// Why this intent was surfaced when no operation pair asserts a conflict,
    /// for example similar wording that may indicate duplicated work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why_surfaced: Option<String>,
    /// True when at least one overlap is a declared operation pair, so
    /// Foremerge is stating a conflict rather than offering a candidate.
    pub asserted: bool,
    /// Set when nobody is doing this work any more: it is in INTENT, CLAIMED,
    /// IN_PROGRESS or PROVISIONAL, holds no live claim, is not waiting on a
    /// human, and nothing has happened on it for longer than
    /// [`AGENT_STALE_AFTER_SECONDS`]. The value is when it was last active (see
    /// [`Intent::updated_at`]). Findings below HIGH against such an intent are
    /// not recorded as conflicts, and unless a HIGH one was recorded it needs
    /// no assessment; it is listed so that an agent continuing the same work
    /// adopts it instead of duplicating it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_stopped_since: Option<String>,
    /// Set when this is finished work waiting on a person: a review, or a
    /// commit that is not in Git yet. It is never stopped work, so findings
    /// against it are recorded and it asks for an assessment like live work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on_human: Option<WaitingOnHuman>,
}

/// Why a piece of finished work counts as waiting on a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WaitingSource {
    /// Its owner said so, with `mark_waiting` (CLI: `work wait`).
    Marked,
    /// Its ChangeSet was accepted and no landing commit has been recorded yet.
    /// Derived from the lifecycle, with no call needed.
    Accepted,
}

/// Finished work that waits on a person: a review, or a commit.
///
/// Work in this state is never treated as stopped, whatever its agent is
/// doing, and adoption refuses it. It ends when the intent is committed or
/// discarded, or when its owner resumes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct WaitingOnHuman {
    pub source: WaitingSource,
    /// When the wait began: when the owner marked the intent, or when its
    /// ChangeSet was accepted.
    pub since: String,
    /// Whole seconds from `since` to when this view was read.
    pub waited_seconds: i64,
    /// What it waits for: the owner's reason, or for accepted work, the
    /// landing commit.
    pub reason: String,
    /// The intent's current ChangeSet, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changeset_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct RecordAssessmentRequest {
    pub agent_id: String,
    pub intent_id: String,
    pub related_intent_id: String,
    pub verdict: AssessmentVerdict,
    pub rationale: String,
    pub action: AssessmentAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AssessmentVerdict {
    Conflicts,
    Compatible,
    Duplicate,
    DependsOn,
}

impl AssessmentVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conflicts => "conflicts",
            Self::Compatible => "compatible",
            Self::Duplicate => "duplicate",
            Self::DependsOn => "depends_on",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AssessmentAction {
    Proceeding,
    Rescoping,
    Waiting,
    Abandoning,
}

impl AssessmentAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proceeding => "proceeding",
            Self::Rescoping => "rescoping",
            Self::Waiting => "waiting",
            Self::Abandoning => "abandoning",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Assessment {
    pub id: String,
    pub agent_id: String,
    pub intent_id: String,
    pub related_intent_id: String,
    pub verdict: AssessmentVerdict,
    pub rationale: String,
    pub action: AssessmentAction,
    pub created_at: String,
}

/// What `record_assessment` returns: the stored assessment, plus the wait
/// cycle it closed, if it closed one.
///
/// It dereferences to the [`Assessment`], and serializes as the assessment's
/// own fields with `wait_cycle` beside them only when there is one, so a
/// caller that reads the assessment sees no difference.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AssessmentOutcome {
    #[serde(flatten)]
    pub assessment: Assessment,
    /// Set when this assessment's action is `waiting` and the intent it waits
    /// on is already waiting, directly or through other intents, on this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_cycle: Option<WaitCycle>,
}

impl std::ops::Deref for AssessmentOutcome {
    type Target = Assessment;

    fn deref(&self) -> &Assessment {
        &self.assessment
    }
}

/// Open intents that are waiting on one another, so that none of them will
/// move on its own.
///
/// An intent waits on another when the latest assessment its owner recorded
/// about that intent has action `waiting`. Every intent here waits, directly
/// or through the others, on every other one. Two intents each waiting on the
/// other is the common case; longer cycles are reported the same way. Nothing
/// expires a `waiting` assessment, so this is how a negotiation that stalled
/// shows up. It is advisory: it changes no status and blocks nothing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct WaitCycle {
    /// The intents in the cycle, sorted by id.
    pub intent_ids: Vec<String>,
    /// The `waiting` assessments between them that make the cycle.
    pub waits: Vec<WaitEdge>,
    /// One sentence naming the intents and what breaks the cycle.
    pub message: String,
}

/// One `waiting` assessment inside a [`WaitCycle`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct WaitEdge {
    /// The intent that is waiting.
    pub intent_id: String,
    /// The agent that recorded the assessment.
    pub agent_id: String,
    /// The intent it is waiting on.
    pub waiting_on: String,
    /// The `asm_` id of the latest assessment between the two.
    pub assessment_id: String,
    pub recorded_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RegisterAgentRequest {
    /// Stable client-chosen identity used by linked clients so the local and
    /// canonical records name the same agent. Standalone/older callers may
    /// omit it and let the receiving adapter allocate an id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub worktree: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Agent {
    pub id: String,
    pub name: String,
    pub model: Option<String>,
    pub capabilities: Vec<String>,
    pub worktree: Option<String>,
    pub git_branch: Option<String>,
    pub git_head: Option<String>,
    pub status: String,
    pub registered_at: String,
}

/// A registration, plus anything the caller should know about it.
///
/// The agent is flattened, so the response keeps the shape callers already
/// depend on and gains `warnings` only when there is something to say.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct RegisterAgentOutcome {
    #[serde(flatten)]
    pub agent: Agent,
    /// Advisory notes about the registration itself. Empty in the normal case.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PublishIntentRequest {
    /// Stable client-chosen intent identity. Linked clients supply their local
    /// id; standalone/older callers may omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_id: Option<String>,
    /// Stable client-chosen task identity. Linked clients supply the local
    /// task id (including an already-existing task); older callers may omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub agent_id: String,
    pub task: String,
    pub summary: String,
    #[serde(default)]
    pub rationale: Option<String>,
    #[serde(default)]
    pub scopes: Vec<ScopeClaim>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default = "empty_object")]
    pub metadata: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Intent {
    pub id: String,
    pub agent_id: String,
    pub task_id: String,
    pub task: String,
    pub summary: String,
    pub rationale: Option<String>,
    pub scopes: Vec<ScopeClaim>,
    pub depends_on: Vec<String>,
    pub metadata: Value,
    pub status: String,
    pub created_at: String,
    /// When something last happened on this intent: a lifecycle change, a
    /// claim or a lease renewal, a ChangeSet, a validation run (pass or fail,
    /// whoever ran it), a waiting mark, or an adoption. Assessments are kept
    /// in their own table and count too. Liveness is measured from this, per
    /// intent, rather than from the owning agent's last call.
    pub updated_at: String,
    /// Open or coordinating conflicts touching this intent at the moment the
    /// response was produced. Populated on `start_work` responses; absent on
    /// stored records and other reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_conflicts: Option<OpenConflicts>,
    /// Advisory notes about the call that returned this intent. On
    /// `start_work`, set when work started past an OPEN or COORDINATING
    /// finding whose other intent this intent has not assessed. Never a
    /// refusal, and absent on stored records and other reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// An OPEN or COORDINATING conflict on an intent whose other intent it has
/// recorded no assessment of. `start_work` and `accept_changeset` name these
/// in an `intent.proceeded_past_findings` event when they go ahead anyway.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct UnassessedFinding {
    pub conflict_id: String,
    /// The other party to the conflict: the intent an assessment would name.
    pub related_intent_id: String,
    pub kind: String,
    pub severity: String,
    pub status: String,
}

/// Full read view of one intent for the CLI `intent show` convenience.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct IntentDetail {
    pub intent: Intent,
    pub agent: Agent,
    pub open_conflicts: OpenConflicts,
    /// Set when the intent is finished work waiting on a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on_human: Option<WaitingOnHuman>,
    /// Set when the intent is stopped work, as on a `related_work` entry: the
    /// time it was last active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_stopped_since: Option<String>,
    /// How far the owning agent's worktree has moved since the intent was
    /// published. Absent when the intent has no recorded base commit, its
    /// owner has no worktree, either commit cannot be read, or the intent is
    /// already ACCEPTED, COMMITTED or DISCARDED.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<BaseDrift>,
    /// The latest assessment this intent recorded of each related intent,
    /// with its verdict, action and rationale: what its owner decided, for
    /// example `waiting`, read back after a context summary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assessments: Vec<Assessment>,
    /// The latest assessment each other intent recorded of this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assessed_by: Vec<Assessment>,
}

/// An intent's recorded base commit against its owner's worktree `HEAD` now.
///
/// Advisory and cheap: two `git rev-list --count` calls at most. The agent's
/// own commits count as well as anyone else's, because Git cannot tell them
/// apart; what it answers is whether the tree the plan was made against has
/// changed under the scopes the plan declared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct BaseDrift {
    /// The commit the intent was planned against: its `metadata.base_commit`.
    pub base_commit: String,
    /// The owning agent's worktree `HEAD` at the time of this read.
    pub head: String,
    /// True when `head` is no longer `base_commit`.
    pub moved: bool,
    /// Commits reachable from `head` and not from `base_commit`.
    pub commits_since_base: usize,
    /// Of those, the commits that change a declared `file:` scope. Absent
    /// when the intent declares no `file:` scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commits_touching_scopes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PublishIntentOutcome {
    pub intent: Intent,
    pub conflicts: Vec<Conflict>,
    /// Other active intents that touch this one, with the overlap stated as
    /// fact. The caller is expected to assess each and record what it decided.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_work: Vec<RelatedWork>,
    /// True while any surfaced item has not yet been assessed by this agent.
    #[serde(default)]
    pub assessment_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// Advisory notes about the intent itself, as opposed to conflicts with
    /// other agents: no scopes declared, a `symbol:` key whose class the
    /// matching alias drops, and, when a repository opts in, a symbol that
    /// appears nowhere in the worktree. Never a refusal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ClaimWorkRequest {
    pub agent_id: String,
    pub intent_id: String,
    pub scopes: Vec<Scope>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default = "default_lease_seconds")]
    pub lease_seconds: u64,
}

pub(crate) fn default_lease_seconds() -> u64 {
    3600
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Claim {
    pub id: String,
    pub agent_id: String,
    pub intent_id: String,
    pub scope: Scope,
    pub status: String,
    pub reason: Option<String>,
    pub lease_expires_at: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ClaimOutcome {
    pub claims: Vec<Claim>,
    pub warnings: Vec<Conflict>,
    pub advisory_only: bool,
    /// Advisory notes about the claimed scopes themselves, as opposed to
    /// overlaps with other claims, such as a key that ends with an operation
    /// (`file:src/app.rs:modify`). `warnings` holds conflicts, so these live
    /// apart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct WorkQuery {
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub scope: Option<Scope>,
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Only intents that are neither COMMITTED nor DISCARDED, applied before
    /// `limit`, so finished work cannot crowd open work out of the result.
    #[serde(default)]
    pub open: bool,
}

fn default_limit() -> usize {
    50
}

/// What changed for an agent's open work since a cursor: `read_updates`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Updates {
    /// Oldest first.
    pub entries: Vec<UpdateEntry>,
    /// Pass back as `after` to read on from here. Opaque: compare it only for
    /// equality.
    pub next_cursor: String,
    /// True when the read stopped at `limit` or its scan bound before reaching
    /// the end of the log; read again from `next_cursor`.
    pub more: bool,
}

/// One change that touches an agent's open work, made by someone else.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct UpdateEntry {
    /// `conflict`, `conflict_settled`, `conflict_approved`, `message`,
    /// `assessed`,
    /// `related_accepted`, `related_landed`, `related_discarded` or `adopted`.
    pub kind: String,
    pub at: String,
    pub event_id: String,
    /// The agent this entry is for.
    pub agent_id: String,
    /// That agent's intent it concerns, when it concerns one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_id: Option<String>,
    /// The other intent involved: the other party, the landed or discarded
    /// intent, or the intent whose owner assessed this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_intent_id: Option<String>,
    /// Who made the change, when one agent did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changeset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// For a conflict: its severity as detected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    /// For a conflict: its kind, such as `shared_contract`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    /// For `conflict_settled`: RESOLVED, DISMISSED or OVERRIDDEN. For a
    /// `conflict` seen again after it was settled: that same decision, which
    /// still stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The words someone wrote: a message, an assessment's or resolution's
    /// rationale, or a discard reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// For `assessed`: the verdict and action the other owner recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<AssessmentVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<AssessmentAction>,
    /// For `related_accepted`, the accepted commit, which has not landed; for
    /// `related_landed`, the commit it landed in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// One sentence saying what changed, for a person or a context window.
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct WorkItem {
    pub intent: Intent,
    pub agent: Agent,
    pub claims: Vec<Claim>,
    pub latest_changeset_id: Option<String>,
    pub latest_changeset: Option<ChangeSet>,
    pub dependents: Vec<String>,
    pub open_conflicts: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictCheckRequest {
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub intent_id: Option<String>,
    #[serde(default)]
    pub intent: Option<String>,
    #[serde(default)]
    pub scopes: Vec<ScopeClaim>,
}

/// A deterministic semantic conflict produced by the shared detector.
///
/// Findings deliberately exclude persistence-owned identity and lifecycle
/// metadata. A coordinator materializes a [`Conflict`] by
/// adding its own id, status, detection time, and settlement state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictFinding {
    pub kind: String,
    pub severity: String,
    pub score: f64,
    pub source_intent_id: Option<String>,
    pub target_intent_id: String,
    pub scope: Option<Scope>,
    pub explanation: String,
    pub suggestion: String,
    pub evidence: Value,
}

/// The most entries `status` lists in any one section or ChangeSet group. The
/// intent groups share one limit between them.
///
/// `status` is the orientation call an agent makes at the start of a session,
/// so its answer has to fit in that agent's context. Without a bound it grows
/// with the ledger's whole history: a repository that had run agents for two
/// months returned 5.5 MB, nearly all of it conflicts between agents that had
/// long since stopped. Counts are never capped, and every section that leaves
/// entries out says how many, so nothing disappears without a trace.
pub const STATUS_LIST_LIMIT: usize = 25;

/// Stable storage identity for one conflict lifecycle.
///
/// Detection observations may change as intent wording evolves, but a
/// conflict between the same ordered intent pair, rule kind, and precise scope
/// remains one lifecycle. Persistence adapters own ids and timestamps; this
/// key is the storage-agnostic fact they agree on before writing either.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictLifecycleIdentity {
    pub source_intent_id: Option<String>,
    pub target_intent_id: String,
    pub kind: String,
    pub scope_identity: String,
}

/// A detector finding normalized to its stable lifecycle orientation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PlannedConflict {
    pub identity: ConflictLifecycleIdentity,
    pub finding: ConflictFinding,
}

/// Storage-free related-work facts for one eligible candidate.
///
/// Adapters enrich this with agent names, tasks, and current stored status.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PublishIntentRelatedCandidate {
    pub intent_id: String,
    pub overlap: Vec<ScopeOverlapView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why_surfaced: Option<String>,
    pub asserted: bool,
}

/// Pure semantic plan produced before a publish-intent adapter writes state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PublishIntentPlan {
    /// Eligible candidate ids in the deterministic order used for planning.
    pub active_candidate_ids: Vec<String>,
    pub conflicts: Vec<PlannedConflict>,
    pub related_candidates: Vec<PublishIntentRelatedCandidate>,
    /// The publisher's own other intents on the same task that overlap this
    /// one. No conflict is planned against them; the publisher is told.
    #[serde(default)]
    pub same_plan_candidate_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Conflict {
    pub id: String,
    pub kind: String,
    pub severity: String,
    pub score: f64,
    pub source_intent_id: Option<String>,
    pub target_intent_id: String,
    pub scope: Option<Scope>,
    pub explanation: String,
    pub suggestion: String,
    pub evidence: Value,
    pub status: String,
    pub detected_at: String,
    /// True when this response came from a new detection of an identity whose
    /// lifecycle was already settled. Redetection never silently reopens a
    /// resolved, dismissed, or operator-overridden conflict.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub previously_settled: bool,
}

/// One immutable observation of a stable conflict identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictDetection {
    pub id: String,
    pub conflict_id: String,
    pub severity: String,
    pub score: f64,
    pub scope: Option<Scope>,
    pub explanation: String,
    pub suggestion: String,
    pub evidence: Value,
    pub previously_settled: bool,
    pub detected_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictReport {
    pub conflicts: Vec<Conflict>,
    pub checked_intents: usize,
    pub blocking: bool,
    pub policy: String,
    /// True when the findings came from an in-memory what-if comparison
    /// rather than the stored conflicts: their `eph_` ids are new on every
    /// call, are not recorded, and are refused by `coordinate_with_agent`
    /// and `resolve_conflict`. False for the persisted read of an intent's
    /// OPEN or COORDINATING conflicts, whose `cfl_` ids are stable.
    #[serde(default)]
    pub ephemeral: bool,
    /// The ledger's latest event sequence number, read in the same
    /// transaction as the findings, so two reports can be compared: equal
    /// values saw the same conflict state.
    #[serde(default)]
    pub as_of_event: i64,
    /// Intents whose owner has stopped and whose findings below HIGH were
    /// therefore left out of `conflicts`. Present only on a what-if check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stopped_work: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TestEvidence {
    pub command: String,
    pub status: String,
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct DecisionInput {
    pub title: String,
    pub rationale: String,
    #[serde(default)]
    pub alternatives: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PublishChangeSetRequest {
    pub agent_id: String,
    pub intent_id: String,
    pub summary: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default)]
    pub contracts: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub tests: Vec<TestEvidence>,
    #[serde(default)]
    pub decisions: Vec<DecisionInput>,
    #[serde(default = "empty_object")]
    pub provenance: Value,
    #[serde(default)]
    pub git_ref: Option<String>,
    /// Optional true diff base for callers that know it (for example the fork
    /// point of the agent branch). When absent, Foremerge derives the base
    /// from the candidate commit's first parent.
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub worktree: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ChangeSet {
    pub id: String,
    pub agent_id: String,
    pub task_id: String,
    pub intent_id: String,
    pub summary: String,
    pub files: Vec<String>,
    pub symbols: Vec<String>,
    pub contracts: Vec<String>,
    pub dependencies: Vec<String>,
    pub tests: Vec<TestEvidence>,
    pub decisions: Vec<DecisionInput>,
    pub provenance: Value,
    pub base_ref: Option<String>,
    pub git_ref: Option<String>,
    #[serde(default)]
    pub accepted_commit: Option<String>,
    #[serde(default)]
    pub integration_commit: Option<String>,
    pub supersedes_changeset_id: Option<String>,
    pub fingerprint: String,
    pub status: String,
    /// What Foremerge actually knew about this work when it was accepted:
    /// `VERIFIED`, `FAILED` or `UNVERIFIED`. `None` until acceptance.
    #[serde(default)]
    pub acceptance_verification: Option<String>,
    /// Why unverified or failing work was accepted anyway. Recorded so the
    /// audit trail never has to imply a check ran when none did.
    #[serde(default)]
    pub acceptance_reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Open or coordinating conflicts touching this ChangeSet's intent at the
    /// moment the response was produced. Populated on `publish_changeset`
    /// responses so an earlier publisher learns about conflicts created by
    /// later publishes; absent on stored records and other reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_conflicts: Option<OpenConflicts>,
    /// Advisory notes about the call that returned this ChangeSet. On
    /// `accept_changeset`, set when the intent was accepted past an OPEN or
    /// COORDINATING finding it has not assessed. On `record_commit`, entries
    /// starting `dropped_lines` when the commit seems to lack lines the
    /// accepted ChangeSet added, and `intent_trailer_mismatch` when its
    /// `Foremerge-Intent` trailers name only other intents; the evidence
    /// behind them stays in `provenance.integration`. Never a refusal: the
    /// gates decide exactly as they would without it. Absent on stored records
    /// and other reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// The advisory comparison, made at `publish_changeset`, of the paths a
/// ChangeSet changed with the scopes its intent declared.
///
/// Only `file:` scopes are compared. A symbol, an API route or any other kind
/// cannot be mapped to changed files without a language adapter, so each one
/// is listed in `not_checked` instead of being guessed at. The diff-derived
/// symbol hints are deliberately not used: a declaration regex is the wrong
/// tool for deciding whether work stayed inside its scopes.
///
/// A `null` field means that part was not computed, and `not_checked` says
/// why. An empty list means it was computed and found nothing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ScopeCheck {
    /// Always `true`: these are findings, never refusals.
    pub advisory: bool,
    /// The paths compared, as Git reports them: the candidate's committed
    /// diff against the same base `provenance.git.diff_hash` measures, plus
    /// whatever was still uncommitted in the worktree. Independent of any
    /// caller-supplied `files`.
    pub changed_files: Option<Vec<String>>,
    /// `true` when the ChangeSet changed no files at all.
    pub empty_changeset: Option<bool>,
    /// Changed files that no declared `file:` scope covers. `null` when the
    /// intent declared no `file:` scope, since every file would otherwise be
    /// reported.
    pub scope_drift: Option<Vec<String>>,
    /// Declared `file:` scopes, as `file:KEY`, that no changed file falls
    /// under.
    pub scope_unmet: Option<Vec<String>>,
    /// What was not compared, and why.
    pub not_checked: Vec<ScopeNotChecked>,
}

/// One part of a [`ScopeCheck`] that was not computed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ScopeNotChecked {
    /// A check name (`changed_files`, `scope_drift`) or a declared scope as
    /// `kind:key`.
    pub subject: String,
    pub reason: String,
}

impl ScopeCheck {
    /// Compare `changed_files` with the `file:` scopes among `scopes`.
    /// `changed_files` is `Err` with a reason when the changed paths could not
    /// be derived, in which case nothing is compared.
    pub fn compare(
        scopes: &[ScopeClaim],
        changed_files: std::result::Result<Vec<String>, String>,
    ) -> Self {
        let mut not_checked = Vec::new();
        let mut declared: Vec<(&str, String)> = Vec::new();
        for claim in scopes {
            let scope = &claim.scope;
            if !claim.operation.changes() {
                // Relying on a file does not say the work will change it, so
                // it neither covers a change nor goes unmet.
                continue;
            }
            if scope.kind.eq_ignore_ascii_case("file") {
                let normalized = normalize_file_path(&scope.key);
                if !declared.iter().any(|(_, seen)| *seen == normalized) {
                    declared.push((scope.key.as_str(), normalized));
                }
            } else {
                not_checked.push(ScopeNotChecked {
                    subject: format!("{}:{}", scope.kind, scope.key),
                    reason: format!(
                        "only file: scopes are compared with the changed files; a {} scope cannot be mapped to files without a language adapter",
                        scope.kind
                    ),
                });
            }
        }
        let changed = match changed_files {
            Ok(mut changed) => {
                changed.sort();
                changed.dedup();
                changed
            }
            Err(reason) => {
                not_checked.insert(
                    0,
                    ScopeNotChecked {
                        subject: "changed_files".to_string(),
                        reason: format!("{reason}; nothing was compared"),
                    },
                );
                return Self {
                    advisory: true,
                    changed_files: None,
                    empty_changeset: None,
                    scope_drift: None,
                    scope_unmet: None,
                    not_checked,
                };
            }
        };
        let (scope_drift, scope_unmet) = if declared.is_empty() {
            not_checked.insert(
                0,
                ScopeNotChecked {
                    subject: "scope_drift".to_string(),
                    reason: "the intent declares no file: scope, so the changed files were not compared with anything and neither scope_drift nor scope_unmet was computed".to_string(),
                },
            );
            (None, None)
        } else {
            let normalized_changed: Vec<String> = changed
                .iter()
                .map(|path| normalize_git_path(path))
                .collect();
            let drift = changed
                .iter()
                .zip(&normalized_changed)
                .filter(|(_, path)| !declared.iter().any(|(_, key)| file_scope_covers(key, path)))
                .map(|(path, _)| path.clone())
                .collect();
            let unmet = declared
                .iter()
                .filter(|(_, key)| {
                    !normalized_changed
                        .iter()
                        .any(|path| file_scope_covers(key, path))
                })
                .map(|(key, _)| format!("file:{key}"))
                .collect();
            (Some(drift), Some(unmet))
        };
        Self {
            advisory: true,
            empty_changeset: Some(changed.is_empty()),
            changed_files: Some(changed),
            scope_drift,
            scope_unmet,
            not_checked,
        }
    }
}

/// A path Git reported as changed, in the form the scope check compares: only
/// lowercased, to match file scopes' case folding. Git already reports every
/// path from the repository root with `/` separators and no `./` prefix, so
/// nothing else is rewritten. Whitespace and backslashes are part of the file
/// name here, so ` a.txt` stays a different file from `a.txt`, and `a\b.rs`
/// is not `a/b.rs`.
pub fn normalize_git_path(path: &str) -> String {
    path.to_lowercase()
}

/// A `file:` scope key, as an agent declared it, in the form the scope check
/// compares.
/// Lowercased, because file scopes compare case-insensitively everywhere (see
/// [`Scope::canonical`]); `\` read as `/`; leading `./` and `/` and trailing
/// `/` removed. The repository root (`.` or `/`) becomes the empty string.
pub fn normalize_file_path(path: &str) -> String {
    let mut path = path.trim().replace('\\', "/").to_lowercase();
    loop {
        if let Some(rest) = path.strip_prefix("./") {
            path = rest.to_string();
        } else if let Some(rest) = path.strip_prefix('/') {
            path = rest.to_string();
        } else {
            break;
        }
    }
    let path = path.trim_end_matches('/');
    if path == "." {
        String::new()
    } else {
        path.to_string()
    }
}

/// Whether a normalized `file:` scope key covers a normalized path: it is the
/// path itself or a directory above it, on a path-segment boundary, so `src`
/// covers `src/a.rs` and `src/a` does not cover `src/ab.rs`. The repository
/// root covers everything.
pub fn file_scope_covers(key: &str, path: &str) -> bool {
    key.is_empty()
        || path == key
        || path
            .strip_prefix(key)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// How a recorded integration commit was shown to contain an accepted
/// candidate. `record_commit` stores it in the ChangeSet's
/// `provenance.integration`, so every later read returns it, and in the
/// `changeset.committed` event, which is the immutable copy.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct IntegrationEvidence {
    /// `ancestor` when the accepted commit is in the integration commit's
    /// history. `content` when it is not, because a squash or rebase merge
    /// rewrote it, and every path the candidate changed since its merge base
    /// with the integration commit was found holding the candidate's change.
    pub method: String,
    /// For `content`: the merge bases the candidate's changes were measured
    /// against.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merge_bases: Vec<String>,
    /// For `content`: how many paths the candidate changed, all found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths_checked: Option<usize>,
    /// For `content`: paths that hold the candidate's change together with
    /// other changes, such as edits that reached the target branch first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths_with_other_changes: Vec<String>,
    /// Whether the lines the accepted ChangeSet added are still in the
    /// integration commit. Recorded by `record_commit`, whichever `method`
    /// showed containment; absent on records made before it existed and on
    /// work closed as landed. Advisory: what it finds is a warning, never a
    /// refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_lines: Option<AddedLinesCheck>,
    /// The values of the integration commit's `Foremerge-Intent` trailers, in
    /// order. Provenance, not attestation: anyone who writes a commit message
    /// can write one, the opt-in `prepare-commit-msg` hook included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intent_trailers: Vec<String>,
    /// Why the trailers could not be read, when they could not. Without it an
    /// empty `intent_trailers` means the commit carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_trailers_skipped: Option<String>,
    /// The branch the work was done on, when the landing was recorded while
    /// only that branch held the commit. A person allows that at the CLI, for
    /// work done directly on a long-lived branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_branch: Option<String>,
}

/// A hint `record_commit` gives about an integration commit: whether the lines
/// the accepted ChangeSet added seem to be there. It counts lines, so a clean
/// result does not prove that all of the work survived.
///
/// A line counts as added when the accepted commit holds more copies of it
/// than the ChangeSet's recorded base did, and as present when the
/// integration commit's version of the file holds at least that many copies
/// (a multiset comparison per file). Lines are compared with leading and
/// trailing whitespace removed and every inner run of whitespace read as one
/// space, so re-indenting or re-spacing a line is not a drop; blank lines are
/// not counted at all. Lines are matched within the same path, so a file
/// renamed after acceptance reads as dropped.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AddedLinesCheck {
    /// The commit, or for a root commit the empty tree, that the added lines
    /// were measured from: the ChangeSet's recorded diff base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// How many files the ChangeSet changed and left as regular files. Each
    /// one holds every line it added unless `dropped` or `not_compared`
    /// lists it.
    pub files_checked: usize,
    /// Files whose added lines are not all in the integration commit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<DroppedLines>,
    /// Files that were not compared line by line: binary, over a comparison
    /// budget, or no longer a regular file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_compared: Vec<String>,
    /// Set when the check could not run at all, with the reason. The
    /// integration is recorded regardless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

/// One file in which the integration commit lacks lines the ChangeSet added.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct DroppedLines {
    pub path: String,
    /// Lines the ChangeSet added to this file, blank lines not counted.
    pub lines_added: usize,
    /// How many of them the integration commit's version does not hold.
    pub lines_missing: usize,
    /// The path is absent from the integration commit, so every added line
    /// is missing. A rename after acceptance looks like this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub absent: bool,
}

/// A snapshot of the OPEN or COORDINATING conflicts touching one intent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct OpenConflicts {
    pub count: usize,
    pub ids: Vec<String>,
    /// The ledger's latest event sequence number, read in the same
    /// transaction as `ids`. On a write response it includes that write's
    /// own events.
    #[serde(default)]
    pub as_of_event: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ValidationRequest {
    pub command: Vec<String>,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u64,
}

/// Validation by name from the repository's trusted check registry. The
/// command that runs comes from the registry, never from the request, and it
/// runs in the ChangeSet's recorded worktree, never in a directory the caller
/// names. A caller-chosen directory would leave the fingerprint unchanged while
/// changing what a registered command does, for example running a root test
/// command inside a nested package whose tests pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CheckValidationRequest {
    pub check: String,
}

fn default_timeout_seconds() -> u64 {
    300
}

/// Start a piece of work in one call: register if needed, publish the plan,
/// claim what it changes, and start unless other work has to be read first.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BeginWorkRequest {
    /// Who is doing the work. Without it, `name` and `worktree` register a new
    /// agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    pub task: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    #[serde(default)]
    pub scopes: Vec<ScopeClaim>,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct BeginWorkOutcome {
    pub agent_id: String,
    pub intent_id: String,
    /// True when the intent is IN_PROGRESS and the agent may write code. False
    /// when something in `others` has to be read and assessed first.
    pub started: bool,
    pub status: String,
    /// Other work this plan touches that this intent has not assessed yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<OverlappingWork>,
    /// Intents this plan touches that nobody is working on any more, and that
    /// have no conflict on record. They need no assessment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stopped_work: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The one thing to do now.
    pub next: String,
}

/// Another agent's open work, as much of it as deciding needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct OverlappingWork {
    pub intent_id: String,
    pub agent_id: String,
    pub agent: String,
    pub summary: String,
    pub status: String,
    /// True once a ChangeSet is published, so there is code to read on
    /// `branch`.
    pub code_published: bool,
    /// The branch the code was published from, or before that, the one its
    /// agent registered on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Each shared scope with what both sides do to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlaps: Vec<String>,
    /// Why it is listed when no declared scope is shared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The open conflicts on record with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<WorkConflict>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct WorkConflict {
    pub id: String,
    pub severity: String,
    pub explanation: String,
}

/// Finish a piece of work in one call: publish the ChangeSet, run its check,
/// and accept it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FinishWorkRequest {
    pub agent_id: String,
    pub intent_id: String,
    pub summary: String,
    /// The registered check to run. Optional when exactly one is registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// The diff base. Defaults to the commit the intent was published from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct FinishWorkOutcome {
    pub intent_id: String,
    pub changeset_id: String,
    /// The ChangeSet's status after the last step that ran.
    pub status: String,
    pub accepted: bool,
    /// Work that was finished first and that this branch does not go together
    /// with. When it is not empty, nothing was checked or accepted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merge_first: Vec<MergeFirst>,
    /// Absent when no check ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<FinishWorkCheck>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The one thing to do now.
    pub next: String,
}

/// Another agent's finished code that has to be merged into a branch before
/// the work on it can be called finished.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct MergeFirst {
    pub intent_id: String,
    pub agent_id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub commit: String,
    /// The files Git cannot merge by itself. Empty when the merge is clean and
    /// the problem is the one `conflict_id` describes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicted_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct FinishWorkCheck {
    pub name: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The end of what a failed check printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Validation {
    pub id: String,
    pub changeset_id: String,
    pub command: Vec<String>,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u128,
    pub fingerprint: String,
    pub run_at: String,
}

/// Every Foremerge-executed validation is retained, including results that
/// could not authoritatively update lifecycle state because the candidate or
/// worktree changed while the command ran.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ValidationAttempt {
    pub id: String,
    pub changeset_id: String,
    pub command: Vec<String>,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u128,
    pub expected_fingerprint: String,
    pub observed_fingerprint: String,
    pub authoritative: bool,
    pub stale_reason: Option<String>,
    pub changed_files: Vec<String>,
    pub excluded_paths: Vec<String>,
    pub exclusion_ruleset_digest: String,
    pub run_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct EventChainAudit {
    pub valid: bool,
    pub events_verified: usize,
    pub last_seq: Option<i64>,
    pub head_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AcceptRequest {
    #[serde(default)]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub allow_high_conflicts: bool,
    /// Accept work that Foremerge did not verify, or verified as failing.
    /// Requires `override_reason`, and the outcome is recorded on the
    /// ChangeSet rather than being disguised as a passing check.
    #[serde(default)]
    pub allow_unverified: bool,
    #[serde(default)]
    pub override_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CoordinateRequest {
    pub from_agent_id: String,
    pub to_agent_id: String,
    pub message: String,
    #[serde(default)]
    pub conflict_id: Option<String>,
    #[serde(default)]
    pub changeset_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CoordinationMessage {
    pub id: String,
    pub from_agent_id: String,
    pub to_agent_id: String,
    pub message: String,
    pub conflict_id: Option<String>,
    pub changeset_id: Option<String>,
    pub status: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ResolveConflictRequest {
    pub agent_id: String,
    pub resolution: String,
    pub rationale: String,
}

/// The canonical lifecycle states understood by the shared conflict kernel.
///
/// This is purpose-built for storage adapters. Existing public read models
/// retain their string statuses so adding the coordination lifecycle does not break
/// downstream Rust construction of those records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConflictLifecycleStatus {
    Open,
    Coordinating,
    Resolved,
    Dismissed,
    Overridden,
}

impl ConflictLifecycleStatus {
    pub fn is_settled(self) -> bool {
        matches!(self, Self::Resolved | Self::Dismissed | Self::Overridden)
    }
}

/// Canonical facts an adapter projects into a conflict lifecycle decision.
///
/// The source/target orientation is already canonical. A legacy single-ended
/// conflict has both source fields absent; otherwise both must be present.
/// Keeping endpoint owners explicit makes party authorization deterministic
/// without a database lookup inside the shared kernel. Remote adapters may
/// impose the stricter invariant that a source endpoint is always present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictLifecycleFacts {
    pub conflict_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_intent_id: Option<String>,
    pub target_intent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_agent_id: Option<String>,
    pub target_agent_id: String,
    pub status: ConflictLifecycleStatus,
}

/// Minimal sync-facing request for one conflict-linked coordination message.
///
/// `message_id` is chosen by the client and must be reserved idempotently by
/// the adapter before mutation. This is conversation only: messages can help
/// people coordinate, but never prove assent to a resolution proposal. No
/// transcript, prompt, source, patch, environment, or execution output belongs
/// in this command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CoordinateConflictRequest {
    pub message_id: String,
    pub conflict_id: String,
    pub from_agent_id: String,
    pub to_agent_id: String,
    pub message: String,
}

/// Explicit assent to one normalized resolution proposal.
///
/// The client chooses `approval_id`; the adapter must reserve it against the
/// exact request and origin before any lifecycle mutation. The shared planner
/// binds the approval to a domain-separated digest of the conflict id,
/// normalized resolution, and normalized rationale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ApproveConflictResolutionRequest {
    pub approval_id: String,
    pub conflict_id: String,
    pub agent_id: String,
    pub resolution: String,
    pub rationale: String,
}

/// Minimal sync-facing request for party-approved conflict resolution.
///
/// The coordinator, not the client, supplies the decision id and timestamp
/// after this request has passed the shared planner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ResolveConflictSyncRequest {
    pub conflict_id: String,
    pub agent_id: String,
    pub resolution: String,
    pub rationale: String,
    /// Conversation references retained only as non-authoritative provenance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coordination_message_ids: Vec<String>,
    /// Explicit proposal-bound approvals used as authoritative assent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approval_ids: Vec<String>,
}

/// Storage-projected facts for one cited proposal approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictResolutionApprovalFact {
    pub approval_id: String,
    pub conflict_id: String,
    pub approver_agent_id: String,
    pub proposal_digest: String,
}

/// Storage-projected facts used to validate cited conversation provenance.
///
/// These facts never establish assent; only a proposal-bound approval does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct LinkedCoordinationMessageFact {
    pub message_id: String,
    pub conflict_id: String,
    pub author_agent_id: String,
    pub recipient_agent_id: String,
}

/// A lifecycle transition draft. Persistence adapters add no identity or time
/// to it, so independent implementations can compare it directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictStatusTransition {
    pub from: ConflictLifecycleStatus,
    pub to: ConflictLifecycleStatus,
}

/// Normalized, storage-free draft for a canonical coordination message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictCoordinationPlan {
    pub message_id: String,
    pub conflict_id: String,
    pub linked_intent_id: String,
    pub from_agent_id: String,
    pub to_agent_id: String,
    pub message: String,
    pub transition: ConflictStatusTransition,
}

/// Normalized, storage-free draft for one explicit proposal approval.
///
/// The adapter must reserve `approval_id` idempotently before materializing
/// this plan. It supplies the approval timestamp after the shared decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictResolutionApprovalPlan {
    pub approval_id: String,
    pub conflict_id: String,
    pub linked_intent_id: String,
    pub approver_agent_id: String,
    pub resolution: String,
    pub rationale: String,
    pub proposal_digest: String,
    pub transition: ConflictStatusTransition,
}

/// Normalized, storage-free draft for a conflict resolution decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictResolutionPlan {
    pub conflict_id: String,
    pub linked_intent_id: String,
    pub resolver_agent_id: String,
    pub resolution: String,
    pub rationale: String,
    pub coordination_message_ids: Vec<String>,
    pub approval_ids: Vec<String>,
    pub proposal_digest: String,
    pub transition: ConflictStatusTransition,
}

/// Typed result for a valid command that reached an already-settled conflict.
///
/// Adapters acknowledge this result without appending an event, which prevents
/// a harmless lifecycle race from permanently blocking an origin FIFO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictSettledNoOp {
    pub conflict_id: String,
    pub status: ConflictLifecycleStatus,
    pub reason: ConflictLifecycleNoOpReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ConflictLifecycleNoOpReason {
    ConflictSettled,
}

/// Shared result of conflict lifecycle planning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ConflictLifecyclePlan<T> {
    Apply { plan: T },
    NoOp { result: ConflictSettledNoOp },
}

pub type ConflictCoordinationDecision = ConflictLifecyclePlan<ConflictCoordinationPlan>;
pub type ConflictResolutionApprovalDecision = ConflictLifecyclePlan<ConflictResolutionApprovalPlan>;
pub type ConflictResolutionDecision = ConflictLifecyclePlan<ConflictResolutionPlan>;

/// Canonical outcome returned by a conflict-coordination adapter.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CoordinateConflictOutcome {
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ConflictLifecycleNoOpReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<CoordinationMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<ConflictStatusTransition>,
}

/// A materialized canonical approval bound to one exact proposal digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictResolutionApproval {
    pub approval_id: String,
    pub conflict_id: String,
    pub approver_agent_id: String,
    pub resolution: String,
    pub rationale: String,
    pub proposal_digest: String,
    pub approved_at: String,
}

/// Canonical outcome returned by a conflict-approval adapter.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ApproveConflictResolutionOutcome {
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ConflictLifecycleNoOpReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ConflictResolutionApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<ConflictStatusTransition>,
}

/// A materialized canonical conflict-resolution record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ConflictResolution {
    pub decision_id: String,
    pub conflict_id: String,
    pub intent_id: String,
    pub resolver_agent_id: String,
    pub resolution: String,
    pub rationale: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coordination_message_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approval_ids: Vec<String>,
    pub proposal_digest: String,
    pub resolved_at: String,
}

/// Canonical outcome returned by a resolution adapter.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ResolveConflictOutcome {
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ConflictLifecycleNoOpReason>,
    pub conflict: Conflict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<ConflictResolution>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct RecordCommitRequest {
    pub git_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Event {
    pub seq: i64,
    pub event_id: String,
    /// The version of the payload formats in `docs/schemas/`. It changes only
    /// when a payload changes in a way that is not an addition.
    pub schema_version: i64,
    pub event_type: String,
    pub entity_type: String,
    pub entity_id: String,
    pub agent_id: Option<String>,
    pub payload: Value,
    pub created_at: String,
    pub prev_hash: String,
    pub event_hash: String,
}

/// One consistent snapshot answering "what are my agents doing right now".
/// Produced by `foremerge status`; every section comes from the same read
/// transaction so the sections cannot disagree with each other. Each list is
/// capped at [`STATUS_LIST_LIMIT`]; `query_work`, `list_agents` and the
/// conflict list give the rest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatusReport {
    /// Registered agents whose status is ACTIVE: those still calling
    /// Foremerge first, oldest first, then silent ones, most recently seen
    /// first.
    pub agents: Vec<StatusAgent>,
    /// ACTIVE agents left out of `agents` by the limit.
    #[serde(default)]
    pub agents_omitted: usize,
    /// ACTIVE agents silent for longer than [`AGENT_STALE_AFTER_SECONDS`],
    /// listed or not.
    #[serde(default)]
    pub stale_agents: usize,
    /// All intents grouped by lifecycle status in lifecycle order; empty
    /// groups are omitted. COMMITTED and DISCARDED groups carry the count only.
    pub intents: Vec<StatusIntentGroup>,
    /// ACTIVE claims whose lease has not expired, oldest first.
    pub claims: Vec<StatusClaim>,
    /// Live claims left out of `claims` by the limit.
    #[serde(default)]
    pub claims_omitted: usize,
    /// OPEN or COORDINATING conflicts that someone can act on: HIGH ones,
    /// which gate acceptance, and any with an attended unfinished party: work
    /// active within two hours, holding a live claim, or waiting on a human.
    /// HIGH first, then most recently detected first.
    pub conflicts: Vec<StatusConflict>,
    /// OPEN or COORDINATING conflicts below HIGH where no party is attended:
    /// nothing has happened on each one's intent for two hours and it holds no
    /// live claim and is not waiting on a human, or its work is finished.
    /// Nobody is there to act on them, so they are counted, not listed. They
    /// clear when that work is closed with `discard_work`, and come back into
    /// the list when there is activity on it again or someone adopts it.
    #[serde(default)]
    pub conflicts_on_stopped_work: usize,
    /// Actionable conflicts left out of `conflicts` by the limit, HIGH ones
    /// included when there are more of them than the limit.
    #[serde(default)]
    pub conflicts_omitted: usize,
    /// Open intents waiting on one another, each a stalled negotiation that
    /// will not move until one of them records another action. Listed
    /// whether or not their agents are still calling Foremerge, sorted by
    /// their first intent id.
    #[serde(default)]
    pub wait_cycles: Vec<WaitCycle>,
    /// Wait cycles left out of `wait_cycles` by the limit.
    #[serde(default)]
    pub wait_cycles_omitted: usize,
    /// All ChangeSets grouped by status in lifecycle order; empty groups are
    /// omitted.
    pub changesets: Vec<StatusChangeSetGroup>,
    /// The ledger's latest event sequence number, read in the same
    /// transaction as every section above.
    #[serde(default)]
    pub as_of_event: i64,
    /// Each time an intent still open (not COMMITTED or DISCARDED) started
    /// work or was accepted past findings it had not assessed, newest first,
    /// listed while at least one of those findings is still OPEN or
    /// COORDINATING with no assessment. Assessing the other intent, or
    /// settling the conflict, takes an entry off the list; the event stays in
    /// the log.
    #[serde(default)]
    pub proceeded_past_findings: Vec<StatusProceededPastFindings>,
    /// Entries left out of `proceeded_past_findings` by the limit.
    #[serde(default)]
    pub proceeded_past_findings_omitted: usize,
}

/// One `intent.proceeded_past_findings` event whose findings are still
/// unassessed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatusProceededPastFindings {
    pub intent_id: String,
    pub agent_id: String,
    pub agent_name: String,
    /// The call that went ahead: `start_work` or `accept_changeset`.
    pub action: String,
    /// The ChangeSet accepted, for `accept_changeset`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changeset_id: Option<String>,
    /// The findings the event named that are still OPEN or COORDINATING and
    /// unassessed, with their current severity and status.
    pub findings: Vec<UnassessedFinding>,
    /// The event's sequence number and time.
    pub event_seq: i64,
    pub recorded_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatusAgent {
    pub id: String,
    pub name: String,
    pub model: Option<String>,
    pub worktree: Option<String>,
    /// When this agent last called Foremerge.
    #[serde(default)]
    pub last_seen_at: String,
    /// Whether it has been silent for longer than [`AGENT_STALE_AFTER_SECONDS`].
    /// Registration status alone never expires, so without this a fleet that
    /// died hours ago still reports as fully active.
    #[serde(default)]
    pub stale: bool,
}

/// How long an agent may be silent before `status` stops calling it active.
///
/// Agents go quiet for legitimate reasons: one drafting a long document can
/// easily run forty minutes between tool calls. Two hours is well beyond that
/// while still being far short of "yesterday". This marks agents rather than
/// hiding them, so nothing is ever silently dropped from view.
pub const AGENT_STALE_AFTER_SECONDS: i64 = 2 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatusIntentGroup {
    pub status: String,
    /// Every intent in this status, listed or not.
    pub count: usize,
    /// How many of them are stranded.
    #[serde(default)]
    pub stranded: usize,
    /// How many of them are finished work waiting on a person.
    #[serde(default)]
    pub waiting_on_human: usize,
    /// At most [`STATUS_LIST_LIMIT`] across all groups together, chosen with
    /// attended work first (active within two hours, a live claim, or waiting
    /// on a human), in lifecycle order and oldest first, then the rest newest
    /// first.
    /// Empty for COMMITTED and DISCARDED, which are history rather than work.
    pub intents: Vec<StatusIntent>,
    /// Intents left out of `intents` by the limit. Zero for COMMITTED and
    /// DISCARDED, whose members are never listed.
    #[serde(default)]
    pub omitted: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatusIntent {
    pub id: String,
    pub agent_id: String,
    pub agent_name: String,
    pub summary: String,
    /// Set when this intent is open but nothing is holding it: it is in a
    /// state `foremerge work adopt` accepts, every claim has lapsed, nothing
    /// has happened on it for two hours, it is not waiting on a human, and its
    /// agent has gone silent. The work is not progressing and can be taken
    /// over. It is the same test adoption applies.
    #[serde(default)]
    pub stranded: bool,
    /// Set when this intent is finished work waiting on a person, with how
    /// long it has waited. Listed for as long as the wait lasts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on_human: Option<WaitingOnHuman>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatusClaim {
    pub id: String,
    pub agent_id: String,
    pub agent_name: String,
    pub intent_id: String,
    pub scope: Scope,
    pub lease_expires_at: String,
}

/// A durable conflict that still needs coordination, with both parties named
/// so a human can act without further lookups.
///
/// Each party's full scope list is not repeated here: an intent in many
/// conflicts would carry it into every one of them, which is how most of a
/// 5.5 MB status answer was made. `scope` is the overlap; `get_intent` has the
/// rest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatusConflict {
    pub id: String,
    pub kind: String,
    pub severity: String,
    pub status: String,
    /// The overlapping scope recorded on the conflict, when one exists.
    pub scope: Option<Scope>,
    /// Absent when the conflict has no recorded source intent.
    pub source_intent_id: Option<String>,
    pub source_agent_name: Option<String>,
    pub target_intent_id: String,
    pub target_agent_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatusChangeSetGroup {
    pub status: String,
    pub count: usize,
    /// Populated for non-terminal statuses (PROVISIONAL, VALIDATED, and
    /// ACCEPTED), newest first; terminal groups carry the count only.
    pub ids: Vec<String>,
    /// Ids left out of `ids` by the limit. Zero for terminal groups.
    #[serde(default)]
    pub omitted: usize,
}

pub fn empty_object() -> Value {
    json!({})
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    /// Keys of the form agents really published, and the real names that
    /// end in the same words and must not be mistaken for them.
    #[test]
    fn an_operation_written_onto_a_key_is_recognized_and_real_names_are_not() {
        let found = |kind: &str, key: &str| Scope::new(kind, key).trailing_operation();
        let meant = |key: &str, operation: Operation| Some((key.to_string(), operation));

        assert_eq!(
            found("file", "ChromeExtension/src/content.js:modify"),
            meant("ChromeExtension/src/content.js", Operation::Modify)
        );
        assert_eq!(
            found("config", "ChromeExtension/manifest.json:modify"),
            meant("ChromeExtension/manifest.json", Operation::Modify)
        );
        assert_eq!(
            found("file", "docs/plans/Branch_Any_Page.md:create"),
            meant("docs/plans/Branch_Any_Page.md", Operation::Add)
        );
        assert_eq!(
            found("file", "ChromeExtension/src/utils/api.js:delete"),
            meant("ChromeExtension/src/utils/api.js", Operation::Remove)
        );
        assert_eq!(
            found("file", " src/app.rs : REPLACE "),
            meant("src/app.rs", Operation::Replace)
        );
        // `=` is read on every kind, as claim and work query read it.
        assert_eq!(
            found("symbol", "PaymentService=replace"),
            meant("PaymentService", Operation::Replace)
        );
        assert_eq!(
            found("file", "src/app.rs=extend"),
            meant("src/app.rs", Operation::Extend)
        );

        // A method, a custom API method and a route are names, not mistakes.
        assert_eq!(found("symbol", "Cart::remove"), None);
        assert_eq!(found("symbol", "Cart:remove"), None);
        assert_eq!(found("api", "POST /v1/jobs/{id}:cancel"), None);
        assert_eq!(found("api", "POST /v1/files:delete"), None);
        assert_eq!(found("file", "src/cart::remove"), None);
        // Words that are not operations, and keys with nothing before them.
        assert_eq!(found("contract", "tauri-event:graft:state"), None);
        assert_eq!(found("config", "FEATURE=on"), None);
        assert_eq!(
            found("domain", "faqs:branching-comparing-and-merging"),
            None
        );
        assert_eq!(found("file", ":modify"), None);
        assert_eq!(found("file", "src/app.rs"), None);
    }

    /// The kind list is frozen at 1.0, so the order and set are pinned: a kind
    /// added later goes on the end and an existing one is never renamed.
    #[test]
    fn the_scope_kinds_are_the_frozen_twelve() {
        assert_eq!(
            scope_kind_names(),
            [
                "symbol",
                "api",
                "schema",
                "config",
                "infra",
                "test",
                "migration",
                "env",
                "file",
                "component",
                "contract",
                "domain",
            ]
        );
    }

    #[test]
    fn every_scope_kind_parses_and_an_unknown_one_names_them_all() {
        for name in scope_kind_names() {
            let scope = Scope::parse(&format!("{}:key", name.to_uppercase())).unwrap();
            assert_eq!(scope.kind, name);
        }
        let rejected = Scope::parse("event:order.created").unwrap_err().to_string();
        assert!(
            rejected.contains("unknown scope kind 'event'"),
            "{rejected}"
        );
        assert!(
            rejected.contains(&scope_kind_names().join(", ")),
            "{rejected}"
        );
    }

    #[test]
    fn a_namespaced_symbol_and_a_bare_one_are_the_same_scope() {
        // The GPTree dogfood run: two agents named one method two ways and so
        // never collided.
        let namespaced = Scope::new(
            "symbol",
            "App\\Services\\ConversationContextService::buildContext",
        );
        let bare = Scope::new("symbol", "ConversationContextService::buildContext");
        assert_eq!(namespaced.canonical(), bare.canonical());
        assert_eq!(
            bare.canonical(),
            "symbol:conversationcontextservice::buildcontext"
        );
    }

    #[test]
    fn every_language_separator_is_reduced_to_the_final_name() {
        for key in [
            "App\\Services\\Report::render",
            "app/services/Report::render",
            "app.services.Report::render",
            "crate::app::services::Report::render",
            "Report::render",
        ] {
            assert_eq!(
                Scope::new("symbol", key).canonical(),
                "symbol:report::render",
                "{key} did not normalize"
            );
        }
    }

    #[test]
    fn a_symbol_without_a_container_keeps_its_own_name() {
        assert_eq!(
            Scope::new("symbol", "App\\Services\\Report").canonical(),
            "symbol:report"
        );
        assert_eq!(Scope::new("symbol", "render").canonical(), "symbol:render");
    }

    #[test]
    fn non_symbol_scopes_keep_their_key_verbatim() {
        // A path or a route is already unambiguous, and truncating it would
        // merge genuinely different files.
        assert_eq!(
            Scope::new("file", "app/Services/Report.php").canonical(),
            "file:app/services/report.php"
        );
        assert_eq!(
            Scope::new("api", "/api/admin/reports/{id}").canonical(),
            "api:/api/admin/reports/{id}"
        );
        assert_ne!(
            Scope::new("file", "a/Report.php").canonical(),
            Scope::new("file", "b/Report.php").canonical()
        );
    }

    #[test]
    fn normalization_is_idempotent() {
        // Canonical forms are stored, so a second pass must not shift them
        // again or a later migration would keep chasing its own output.
        for key in ["App\\Services\\Report::render", "Report::render", "render"] {
            let once = Scope::new("symbol", key).canonical();
            let stripped = once.strip_prefix("symbol:").unwrap();
            assert_eq!(Scope::new("symbol", stripped).canonical(), once);
        }
    }

    #[test]
    fn conflict_findings_round_trip_without_persistence_metadata() {
        let finding = ConflictFinding {
            kind: "shared_contract".to_string(),
            severity: "MEDIUM".to_string(),
            score: 0.97,
            source_intent_id: Some("int_source".to_string()),
            target_intent_id: "int_target".to_string(),
            scope: Some(Scope::new("contract", "payments.provider")),
            explanation: "Both intents change the provider contract.".to_string(),
            suggestion: "Coordinate the contract before implementation.".to_string(),
            evidence: json!({"asserted": true, "rule": "FM-C003"}),
        };

        let value = serde_json::to_value(&finding).unwrap();
        assert_eq!(
            value,
            json!({
                "kind": "shared_contract",
                "severity": "MEDIUM",
                "score": 0.97,
                "source_intent_id": "int_source",
                "target_intent_id": "int_target",
                "scope": {"kind": "contract", "key": "payments.provider"},
                "explanation": "Both intents change the provider contract.",
                "suggestion": "Coordinate the contract before implementation.",
                "evidence": {"asserted": true, "rule": "FM-C003"},
            })
        );
        assert_eq!(
            serde_json::from_value::<ConflictFinding>(value).unwrap(),
            finding
        );
    }

    #[test]
    fn conflict_coordination_request_has_a_minimal_stable_wire_shape() {
        let request = CoordinateConflictRequest {
            message_id: "msg_alpha".into(),
            conflict_id: "cfl_payments".into(),
            from_agent_id: "agt_alpha".into(),
            to_agent_id: "agt_beta".into(),
            message: "Preserve the provider contract.".into(),
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(
            value,
            json!({
                "message_id": "msg_alpha",
                "conflict_id": "cfl_payments",
                "from_agent_id": "agt_alpha",
                "to_agent_id": "agt_beta",
                "message": "Preserve the provider contract."
            })
        );
        assert_eq!(
            serde_json::from_value::<CoordinateConflictRequest>(value).unwrap(),
            request
        );
    }

    #[test]
    fn resolution_request_defaults_legacy_missing_citations_to_empty() {
        let value = json!({
            "conflict_id": "cfl_payments",
            "agent_id": "agt_alpha",
            "resolution": "Preserve the interface",
            "rationale": "One owner controls both endpoint intents"
        });
        let request: ResolveConflictSyncRequest = serde_json::from_value(value).unwrap();
        assert!(request.coordination_message_ids.is_empty());
        assert!(request.approval_ids.is_empty());
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({
                "conflict_id": "cfl_payments",
                "agent_id": "agt_alpha",
                "resolution": "Preserve the interface",
                "rationale": "One owner controls both endpoint intents"
            })
        );
    }

    #[test]
    fn apply_and_noop_plans_have_explicit_tagged_outcomes() {
        let apply: ConflictCoordinationDecision = ConflictLifecyclePlan::Apply {
            plan: ConflictCoordinationPlan {
                message_id: "msg_alpha".into(),
                conflict_id: "cfl_payments".into(),
                linked_intent_id: "int_alpha".into(),
                from_agent_id: "agt_alpha".into(),
                to_agent_id: "agt_beta".into(),
                message: "Coordinate first.".into(),
                transition: ConflictStatusTransition {
                    from: ConflictLifecycleStatus::Open,
                    to: ConflictLifecycleStatus::Coordinating,
                },
            },
        };
        assert_eq!(
            serde_json::to_value(&apply).unwrap(),
            json!({
                "outcome": "apply",
                "plan": {
                    "message_id": "msg_alpha",
                    "conflict_id": "cfl_payments",
                    "linked_intent_id": "int_alpha",
                    "from_agent_id": "agt_alpha",
                    "to_agent_id": "agt_beta",
                    "message": "Coordinate first.",
                    "transition": {"from": "OPEN", "to": "COORDINATING"}
                }
            })
        );

        let no_op: ConflictResolutionDecision = ConflictLifecyclePlan::NoOp {
            result: ConflictSettledNoOp {
                conflict_id: "cfl_payments".into(),
                status: ConflictLifecycleStatus::Resolved,
                reason: ConflictLifecycleNoOpReason::ConflictSettled,
            },
        };
        let value = serde_json::to_value(&no_op).unwrap();
        assert_eq!(
            value,
            json!({
                "outcome": "no_op",
                "result": {
                    "conflict_id": "cfl_payments",
                    "status": "RESOLVED",
                    "reason": "conflict_settled"
                }
            })
        );
        assert_eq!(
            serde_json::from_value::<ConflictResolutionDecision>(value).unwrap(),
            no_op
        );
    }

    #[test]
    fn materialized_resolution_round_trips_without_hidden_payloads() {
        let resolution = ConflictResolution {
            decision_id: "dec_resolution".into(),
            conflict_id: "cfl_payments".into(),
            intent_id: "int_alpha".into(),
            resolver_agent_id: "agt_alpha".into(),
            resolution: "Preserve the interface".into(),
            rationale: "Both parties agreed.".into(),
            coordination_message_ids: vec!["msg_alpha".into(), "msg_beta".into()],
            approval_ids: vec!["apr_beta".into()],
            proposal_digest: format!("sha256:{}", "a".repeat(64)),
            resolved_at: "2026-09-04T00:00:00Z".into(),
        };
        let value = serde_json::to_value(&resolution).unwrap();
        assert_eq!(
            value,
            json!({
                "decision_id": "dec_resolution",
                "conflict_id": "cfl_payments",
                "intent_id": "int_alpha",
                "resolver_agent_id": "agt_alpha",
                "resolution": "Preserve the interface",
                "rationale": "Both parties agreed.",
                "coordination_message_ids": ["msg_alpha", "msg_beta"],
                "approval_ids": ["apr_beta"],
                "proposal_digest": format!("sha256:{}", "a".repeat(64)),
                "resolved_at": "2026-09-04T00:00:00Z"
            })
        );
        assert_eq!(
            serde_json::from_value::<ConflictResolution>(value).unwrap(),
            resolution
        );
    }

    #[test]
    fn coordinate_noop_outcome_omits_absent_projection_data() {
        let outcome = CoordinateConflictOutcome {
            applied: false,
            reason: Some(ConflictLifecycleNoOpReason::ConflictSettled),
            message: None,
            transition: None,
        };
        assert_eq!(
            serde_json::to_value(outcome).unwrap(),
            json!({"applied": false, "reason": "conflict_settled"})
        );
        assert!(ConflictLifecycleStatus::Resolved.is_settled());
        assert!(!ConflictLifecycleStatus::Coordinating.is_settled());
    }

    #[test]
    fn explicit_approval_has_a_minimal_stable_wire_shape() {
        let request = ApproveConflictResolutionRequest {
            approval_id: "apr_beta".into(),
            conflict_id: "cfl_payments".into(),
            agent_id: "agt_beta".into(),
            resolution: "Preserve the interface".into(),
            rationale: "Keep both implementations compatible.".into(),
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(
            value,
            json!({
                "approval_id": "apr_beta",
                "conflict_id": "cfl_payments",
                "agent_id": "agt_beta",
                "resolution": "Preserve the interface",
                "rationale": "Keep both implementations compatible."
            })
        );
        assert_eq!(
            serde_json::from_value::<ApproveConflictResolutionRequest>(value).unwrap(),
            request
        );
    }

    #[test]
    fn materialized_approval_and_noop_outcome_round_trip() {
        let approval = ConflictResolutionApproval {
            approval_id: "apr_beta".into(),
            conflict_id: "cfl_payments".into(),
            approver_agent_id: "agt_beta".into(),
            resolution: "Preserve the interface".into(),
            rationale: "Keep both implementations compatible.".into(),
            proposal_digest: format!("sha256:{}", "b".repeat(64)),
            approved_at: "2026-09-04T00:00:00Z".into(),
        };
        let value = serde_json::to_value(&approval).unwrap();
        assert_eq!(
            serde_json::from_value::<ConflictResolutionApproval>(value).unwrap(),
            approval
        );

        let outcome = ApproveConflictResolutionOutcome {
            applied: false,
            reason: Some(ConflictLifecycleNoOpReason::ConflictSettled),
            approval: None,
            transition: None,
        };
        assert_eq!(
            serde_json::to_value(outcome).unwrap(),
            json!({"applied": false, "reason": "conflict_settled"})
        );
    }

    #[test]
    fn lifecycle_requests_reject_unknown_or_forbidden_data_classes() {
        let coordinate = json!({
            "message_id": "msg_alpha",
            "conflict_id": "cfl_payments",
            "from_agent_id": "agt_alpha",
            "to_agent_id": "agt_beta",
            "message": "Coordinate",
            "prompt": "must not be silently dropped"
        });
        assert!(serde_json::from_value::<CoordinateConflictRequest>(coordinate).is_err());

        let approve = json!({
            "approval_id": "apr_beta",
            "conflict_id": "cfl_payments",
            "agent_id": "agt_beta",
            "resolution": "Preserve the interface",
            "rationale": "Agreed",
            "source": "must not be silently dropped"
        });
        assert!(serde_json::from_value::<ApproveConflictResolutionRequest>(approve).is_err());

        let resolve = json!({
            "conflict_id": "cfl_payments",
            "agent_id": "agt_alpha",
            "resolution": "Preserve the interface",
            "rationale": "Agreed",
            "approval_ids": ["apr_beta"],
            "reasoning": "must not be silently dropped"
        });
        assert!(serde_json::from_value::<ResolveConflictSyncRequest>(resolve).is_err());
    }
}

#[cfg(test)]
mod scope_check_tests {
    use super::*;

    fn claims(scopes: &[(&str, &str)]) -> Vec<ScopeClaim> {
        scopes
            .iter()
            .map(|(kind, key)| ScopeClaim::new(Scope::new(*kind, *key), Operation::Modify))
            .collect()
    }

    fn files(paths: &[&str]) -> std::result::Result<Vec<String>, String> {
        Ok(paths.iter().map(|path| path.to_string()).collect())
    }

    #[test]
    fn a_directory_scope_covers_only_on_a_segment_boundary() {
        assert!(file_scope_covers("src", "src/a.rs"));
        assert!(file_scope_covers("src/a", "src/a/b.rs"));
        assert!(file_scope_covers("src/a.rs", "src/a.rs"));
        assert!(!file_scope_covers("src/a", "src/ab.rs"));
        assert!(!file_scope_covers("src/a.rs", "src"));
        assert!(file_scope_covers("", "anything/at/all.rs"));
    }

    #[test]
    fn paths_normalize_like_file_scopes() {
        assert_eq!(normalize_file_path("src/"), "src");
        assert_eq!(normalize_file_path("./Src\\Lib.rs"), "src/lib.rs");
        assert_eq!(normalize_file_path("/docs/"), "docs");
        assert_eq!(normalize_file_path("."), "");
        assert_eq!(normalize_file_path("./"), "");
        // The same case folding Scope::canonical applies to file keys.
        assert_eq!(
            Scope::new("file", "Src/Lib.rs").canonical(),
            format!("file:{}", normalize_file_path("Src/Lib.rs"))
        );
    }

    #[test]
    fn drift_and_unmet_are_computed_from_file_scopes() {
        let check = ScopeCheck::compare(
            &claims(&[("file", "src/"), ("file", "docs/guide.md")]),
            files(&["src/lib.rs", "README.md"]),
        );
        assert!(check.advisory);
        assert_eq!(check.empty_changeset, Some(false));
        assert_eq!(check.scope_drift, Some(vec!["README.md".to_string()]));
        assert_eq!(
            check.scope_unmet,
            Some(vec!["file:docs/guide.md".to_string()])
        );
        assert!(check.not_checked.is_empty());
    }

    #[test]
    fn a_case_or_separator_difference_is_not_drift() {
        let check = ScopeCheck::compare(
            &claims(&[("file", "./Src\\Lib.rs")]),
            files(&["src/lib.rs"]),
        );
        assert_eq!(check.scope_drift, Some(Vec::new()));
        assert_eq!(check.scope_unmet, Some(Vec::new()));
    }

    #[test]
    fn git_paths_keep_their_whitespace_and_backslashes() {
        assert_eq!(normalize_git_path(" Allowed.txt"), " allowed.txt");
        assert_eq!(normalize_git_path("allowed.txt "), "allowed.txt ");
        assert_eq!(normalize_git_path("src\\lib.rs"), "src\\lib.rs");
        assert_eq!(normalize_git_path("Src/Lib.rs"), "src/lib.rs");
    }

    /// Regression: a changed file whose name differs from a declared one only
    /// by surrounding whitespace is a different file, so it is drift and the
    /// declared scope stays unmet. Trimming Git's paths used to hide both.
    #[test]
    fn a_whitespace_difference_in_a_changed_file_is_drift() {
        for changed in [" allowed.txt", "allowed.txt ", "\tallowed.txt"] {
            let check = ScopeCheck::compare(&claims(&[("file", "allowed.txt")]), files(&[changed]));
            assert_eq!(
                check.scope_drift,
                Some(vec![changed.to_string()]),
                "{changed:?}"
            );
            assert_eq!(
                check.scope_unmet,
                Some(vec!["file:allowed.txt".to_string()]),
                "{changed:?}"
            );
        }
        // A backslash in a Git path is part of the name, not a separator.
        let check = ScopeCheck::compare(&claims(&[("file", "src/")]), files(&["src\\lib.rs"]));
        assert_eq!(check.scope_drift, Some(vec!["src\\lib.rs".to_string()]));
        // Control: the ordinary path is covered and meets the scope.
        let check = ScopeCheck::compare(
            &claims(&[("file", " Allowed.txt ")]),
            files(&["allowed.txt"]),
        );
        assert_eq!(check.scope_drift, Some(Vec::new()));
        assert_eq!(check.scope_unmet, Some(Vec::new()));
    }

    #[test]
    fn without_file_scopes_drift_is_not_checked_rather_than_everything() {
        let check = ScopeCheck::compare(
            &claims(&[("symbol", "Billing::charge"), ("api", "POST /charges")]),
            files(&["src/billing.rs"]),
        );
        assert_eq!(check.scope_drift, None);
        assert_eq!(check.scope_unmet, None);
        assert_eq!(check.empty_changeset, Some(false));
        let subjects: Vec<&str> = check
            .not_checked
            .iter()
            .map(|entry| entry.subject.as_str())
            .collect();
        assert_eq!(
            subjects,
            ["scope_drift", "symbol:Billing::charge", "api:POST /charges"]
        );
    }

    #[test]
    fn an_empty_changeset_meets_no_file_scope() {
        let check = ScopeCheck::compare(&claims(&[("file", "src/lib.rs")]), files(&[]));
        assert_eq!(check.empty_changeset, Some(true));
        assert_eq!(check.scope_drift, Some(Vec::new()));
        assert_eq!(check.scope_unmet, Some(vec!["file:src/lib.rs".to_string()]));
    }

    #[test]
    fn unknown_changed_files_compare_nothing() {
        let check = ScopeCheck::compare(
            &claims(&[("file", "src/lib.rs"), ("symbol", "Thing")]),
            Err("the base is unknown".to_string()),
        );
        assert_eq!(check.changed_files, None);
        assert_eq!(check.empty_changeset, None);
        assert_eq!(check.scope_drift, None);
        assert_eq!(check.scope_unmet, None);
        assert_eq!(check.not_checked[0].subject, "changed_files");
        assert_eq!(check.not_checked[1].subject, "symbol:Thing");
    }

    #[test]
    fn duplicate_file_scopes_are_reported_once() {
        let check = ScopeCheck::compare(
            &claims(&[("file", "docs/"), ("file", "Docs")]),
            files(&["src/lib.rs"]),
        );
        assert_eq!(check.scope_unmet, Some(vec!["file:docs/".to_string()]));
    }
}
