//! The published JSON Schemas under `docs/schemas/v1`, generated here.
//!
//! This module exists only in the test build, so the shipped binary carries
//! neither the generator nor the validator. Three things keep the files true:
//!
//! - `the_published_schemas_are_current` fails when a file differs from what
//!   the Rust types generate. `FOREMERGE_WRITE_SCHEMAS=1` rewrites them.
//! - [`check_event`] runs inside `append_event`, so every event any unit test
//!   causes is held to its schema.
//! - [`check_tool_result`] runs inside the MCP `call_tool`, so every successful
//!   result any unit test sees is held to its schema.
//!
//! Both checks use a closed copy of the schema, which refuses a field or a
//! value the published file does not name. The published files are open: 1.x
//! may add a field, an event type or a status, and a reader has to accept one
//! it does not know.

use crate::cloud::CloudAuthoritativeMutationOutcome;
use crate::db::EVENT_SCHEMA_VERSION;
use crate::model::{PairFinding, PairMember, PairMerge, PairOverlap, PairValidation};
use crate::protocol::*;
use jsonschema::Validator;
use schemars::{JsonSchema, SchemaGenerator, generate::SchemaSettings};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::OnceLock;

const DIRECTORY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/schemas/v1");
const BASE_URL: &str = "https://raw.githubusercontent.com/naw103/foremerge/main/docs/schemas/v1";

/// Event types only a test writes, to exercise the event log itself.
const FIXTURE_EVENTS: &[&str] = &["audit.fixture", "test.recorded"];

// The payloads `service.rs` writes as literal JSON rather than as a type.

/// Another agent took the intent over after its owner stopped.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct IntentAdopted {
    previous_agent_id: String,
    adopted_by_agent_id: String,
    reason: String,
    /// Set when the intent already had a published ChangeSet and the adopter
    /// passed the flag that allows it.
    #[schemars(default, skip_serializing_if = "Option::is_none")]
    published_changeset_id: Option<String>,
}

/// The owner marked finished work as waiting on a person.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct IntentWaiting {
    reason: String,
    /// The intent's status, which the mark does not change.
    status: String,
}

/// A wait ended.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct IntentResumed {
    /// `resume` or `claim_work` when the owner did it, `human` when a person
    /// did it from the CLI.
    by: String,
}

/// Work went ahead past findings it had not assessed.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct IntentProceededPastFindings {
    /// `start_work` or `accept_changeset`.
    action: String,
    findings: Vec<UnassessedFinding>,
    /// Set for `accept_changeset`.
    #[schemars(default, skip_serializing_if = "Option::is_none")]
    changeset_id: Option<String>,
}

/// The intent moved from one lifecycle state to another.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct LifecycleTransitioned {
    from: String,
    to: String,
}

/// A new ChangeSet revision reset the verification of an earlier one.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ChangeSetRevised {
    supersedes: Option<String>,
    invalidated_state: String,
    new_state: String,
}

/// A dependency acceptance found satisfied.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct SatisfiedDependency {
    intent_id: String,
    changeset_id: String,
    /// Which of its commits this work contains: `accepted_commit` or
    /// `integration_commit`.
    satisfied_by: String,
    commit: String,
}

/// The ChangeSet passed the acceptance gate.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ChangeSetAccepted {
    git_ref: String,
    accepted_commit: String,
    /// The Git ref that pins the accepted commit.
    accepted_ref: String,
    /// What Foremerge knew about the work: `VERIFIED`, `FAILED` or
    /// `UNVERIFIED`.
    verification: String,
    acceptance_reason: Option<String>,
    dependencies: Vec<SatisfiedDependency>,
}

/// The accepted work reached its target branch.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ChangeSetCommitted {
    git_ref: String,
    accepted_commit: String,
    integration_commit: String,
    integration: IntegrationEvidence,
}

/// A validation ran to the end and counts.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ValidationCompleted {
    changeset_id: String,
    passed: bool,
    exit_code: Option<i32>,
    duration_ms: u128,
    fingerprint: String,
    stdout_sha256: String,
    stderr_sha256: String,
}

/// A validation ran, but the work or the worktree changed under it, so its
/// result does not count.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ValidationStale {
    changeset_id: String,
    passed: bool,
    exit_code: Option<i32>,
    duration_ms: u128,
    expected_fingerprint: String,
    observed_fingerprint: Option<String>,
    authoritative: bool,
    stale_reason: Option<String>,
    changed_files: Vec<String>,
    excluded_paths: Vec<String>,
    exclusion_ruleset_digest: String,
    stdout_sha256: String,
    stderr_sha256: String,
}

/// A failed validation took the intent back from VALIDATED.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ValidationInvalidated {
    from: String,
    to: String,
    validation_id: String,
}

/// A conflict was found, for the first time or again.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ConflictObserved {
    /// The conflict as it is stored.
    conflict: Conflict,
    /// This observation of it.
    detection: ConflictDetection,
}

/// The conflict closed because one side's work was discarded.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ConflictDismissed {
    reason: String,
    intent_id: String,
}

/// An operator accepted work past its HIGH conflicts.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ConflictOverridden {
    reason: String,
    decision_id: String,
}

/// The parties settled the conflict.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ConflictResolved {
    resolution: String,
    rationale: String,
    decision_id: String,
}

/// One party approved an exact resolution.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ConflictResolutionApproved {
    approval: ConflictResolutionApproval,
    transition: Option<ConflictStatusTransition>,
}

/// A check ran on the merged tree of two ChangeSets.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct PairValidationCompleted {
    changesets: Vec<PairMember>,
    check: String,
    command: Vec<String>,
    timeout_seconds: u64,
    overlap: PairOverlap,
    merge: PairMerge,
    /// `PASSED`, `FAILED`, `MERGE_CONFLICT` or `STALE`.
    outcome: String,
    passed: Option<bool>,
    exit_code: Option<i32>,
    duration_ms: u128,
    authoritative: bool,
    stale_reason: Option<String>,
    exclusion_ruleset_digest: String,
    excluded_paths: Vec<String>,
    stdout_sha256: String,
    stderr_sha256: String,
    run_at: String,
}

/// The intent closed without being committed through acceptance.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct WorkDiscarded {
    from: String,
    to: String,
    reason: String,
    /// `human` when a person closed it from the CLI; absent otherwise.
    #[schemars(default, skip_serializing_if = "Option::is_none")]
    by: Option<String>,
    /// `landed` when the work reached Git without acceptance, or
    /// `rejected_after_acceptance`. Absent when the work was abandoned.
    #[schemars(default, skip_serializing_if = "Option::is_none")]
    disposition: Option<String>,
    /// The ChangeSet the disposition is about. Null when accepted work had
    /// none on record.
    #[schemars(default, skip_serializing_if = "Option::is_none")]
    changeset_id: Option<String>,
    #[schemars(default, skip_serializing_if = "Option::is_none")]
    landed_commit: Option<String>,
    #[schemars(default, skip_serializing_if = "Option::is_none")]
    candidate_commit: Option<String>,
    #[schemars(default, skip_serializing_if = "Option::is_none")]
    integration: Option<IntegrationEvidence>,
}

/// A tool call Foremerge refused or could not complete.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ToolError {
    /// The code, a colon and what to do, such as `INVALID_INPUT: ...`.
    error: String,
    /// Set to `INTERNAL_ERROR` for a confirmed Foremerge defect.
    #[schemars(default, skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    /// How to report a failure that is or may be Foremerge's own.
    #[schemars(default, skip_serializing_if = "Option::is_none")]
    defect_report: Option<Map<String, Value>>,
}

const INTENT_STATES: &[&str] = &[
    "INTENT",
    "CLAIMED",
    "IN_PROGRESS",
    "PROVISIONAL",
    "VALIDATED",
    "ACCEPTED",
    "COMMITTED",
    "DISCARDED",
];
const CHANGESET_STATES: &[&str] = &[
    "PROVISIONAL",
    "VALIDATED",
    "ACCEPTED",
    "COMMITTED",
    "SUPERSEDED",
];
const CONFLICT_STATES: &[&str] = &[
    "OPEN",
    "COORDINATING",
    "RESOLVED",
    "DISMISSED",
    "OVERRIDDEN",
];
const CONFLICT_KINDS: &[&str] = &[
    "destructive_vs_additive",
    "divergent_rewrite",
    "shared_contract",
    "duplicate_work",
    "overlapping_claim",
    "changed_dependency",
];
const SEVERITIES: &[&str] = &["HIGH", "MEDIUM", "LOW"];
const VERIFICATIONS: &[&str] = &["VERIFIED", "FAILED", "UNVERIFIED"];

/// Fields the Rust types hold as plain strings although Foremerge writes only
/// these values.
const KNOWN_VALUES: &[(&str, &str, &[&str])] = &[
    ("Agent", "status", &["ACTIVE"]),
    ("Claim", "status", &["ACTIVE", "RELEASED"]),
    ("Intent", "status", INTENT_STATES),
    ("RelatedWork", "status", INTENT_STATES),
    ("StatusIntentGroup", "status", INTENT_STATES),
    ("IntentWaiting", "status", INTENT_STATES),
    ("IntentResumed", "by", &["resume", "claim_work", "human"]),
    ("LifecycleTransitioned", "from", INTENT_STATES),
    ("LifecycleTransitioned", "to", INTENT_STATES),
    ("ValidationInvalidated", "from", INTENT_STATES),
    ("ValidationInvalidated", "to", INTENT_STATES),
    ("ChangeSetRevised", "invalidated_state", INTENT_STATES),
    ("ChangeSetRevised", "new_state", INTENT_STATES),
    ("WorkDiscarded", "from", INTENT_STATES),
    ("WorkDiscarded", "to", INTENT_STATES),
    ("WorkDiscarded", "by", &["human"]),
    (
        "WorkDiscarded",
        "disposition",
        &["landed", "rejected_after_acceptance"],
    ),
    ("ChangeSet", "status", CHANGESET_STATES),
    ("ChangeSet", "acceptance_verification", VERIFICATIONS),
    ("ChangeSetAccepted", "verification", VERIFICATIONS),
    ("StatusChangeSetGroup", "status", CHANGESET_STATES),
    ("PairMember", "status", CHANGESET_STATES),
    ("Conflict", "status", CONFLICT_STATES),
    ("Conflict", "severity", SEVERITIES),
    ("Conflict", "kind", CONFLICT_KINDS),
    ("ConflictDetection", "severity", SEVERITIES),
    ("UnassessedFinding", "status", CONFLICT_STATES),
    ("UnassessedFinding", "severity", SEVERITIES),
    ("UnassessedFinding", "kind", CONFLICT_KINDS),
    ("PairFinding", "status", CONFLICT_STATES),
    ("PairFinding", "severity", SEVERITIES),
    ("PairFinding", "kind", CONFLICT_KINDS),
    ("CoordinationMessage", "status", &["UNREAD"]),
    (
        "IntentProceededPastFindings",
        "action",
        &["start_work", "accept_changeset"],
    ),
    ("IntegrationEvidence", "method", &["ancestor", "content"]),
    (
        "PairValidation",
        "outcome",
        &["PASSED", "FAILED", "MERGE_CONFLICT", "STALE"],
    ),
    (
        "PairValidationCompleted",
        "outcome",
        &["PASSED", "FAILED", "MERGE_CONFLICT", "STALE"],
    ),
    (
        "UpdateEntry",
        "kind",
        &[
            "conflict",
            "conflict_settled",
            "conflict_approved",
            "message",
            "assessed",
            "related_accepted",
            "related_landed",
            "related_discarded",
            "adopted",
        ],
    ),
];

/// Fields whose content is not one fixed shape, and where it is described.
const FREE_FORM: &[(&str, &str, &str)] = &[
    (
        "Conflict",
        "evidence",
        "What the rule saw, as an object. Its members depend on the rule; docs/conflict-detection.md describes them.",
    ),
    (
        "ConflictDetection",
        "evidence",
        "What the rule saw at this observation, as an object. Its members depend on the rule; docs/conflict-detection.md describes them.",
    ),
    (
        "Intent",
        "metadata",
        "The publisher's own JSON. Foremerge adds base_commit, the commit the plan was made against, unless the publisher set it.",
    ),
    (
        "ChangeSet",
        "provenance",
        "The publisher's own JSON, to which Foremerge adds git, scope_check and, once the work has landed, integration. docs/protocol.md describes them, and entities.schema.json defines ScopeCheck and IntegrationEvidence.",
    ),
    (
        "Event",
        "payload",
        "What happened. Its shape depends on event_type.",
    ),
    (
        "CloudMutationDelivery",
        "result",
        "The coordinator's own answer to the command.",
    ),
];

/// One event type: what it is about and the definition its payload follows.
struct EventSchema {
    event_type: &'static str,
    entity_type: &'static str,
    payload: String,
}

struct Documents {
    events: Value,
    entities: Value,
    tools: Value,
    event_list: Vec<EventSchema>,
}

fn generator() -> SchemaGenerator {
    SchemaSettings::draft2020_12()
        .for_serialize()
        .into_generator()
}

/// Register `T` and return the name of its definition.
fn define<T: JsonSchema>(generator: &mut SchemaGenerator) -> String {
    let reference = generator.subschema_for::<T>();
    reference.as_value()["$ref"]
        .as_str()
        .and_then(|reference| reference.strip_prefix("#/$defs/"))
        .unwrap_or_else(|| panic!("{} has no definition of its own", T::schema_name()))
        .to_string()
}

fn definitions(mut generator: SchemaGenerator) -> Map<String, Value> {
    let mut defs = generator.take_definitions(true);
    for (name, field, values) in KNOWN_VALUES {
        if let Some(property) = defs
            .get_mut(*name)
            .map(|definition| &mut definition["properties"][*field])
        {
            assert!(property.is_object(), "{name}.{field} is not a property");
            property["x-known-values"] = json!(values);
        }
    }
    for (name, field, description) in FREE_FORM {
        if let Some(definition) = defs.get_mut(*name) {
            definition["properties"][*field] = json!({ "description": description });
        }
    }
    for name in ["Scope", "ScopeClaim"] {
        if let Some(scope) = defs.get_mut(name) {
            scope["properties"]["kind"]["x-known-values"] = json!(scope_kind_names());
        }
    }
    for definition in defs.values_mut() {
        tidy(definition);
    }
    defs.sort_keys();
    defs
}

/// Make a generated schema say what 1.x promises and no more.
///
/// An enum becomes an open string that names its known values, since 1.x may
/// add one. Rust integer widths and doc links mean nothing to a reader, so the
/// first go and the second become plain words.
fn tidy(schema: &mut Value) {
    if let Some(object) = schema.as_object_mut() {
        if let Some(values) = object.remove("enum") {
            object.insert("x-known-values".into(), values);
        }
        let variants = object.get("oneOf").and_then(Value::as_array).map(|list| {
            list.iter()
                .flat_map(|variant| match (&variant["const"], &variant["enum"]) {
                    (Value::String(value), _) => vec![Some(json!(value))],
                    (_, Value::Array(values)) => values.iter().cloned().map(Some).collect(),
                    _ => vec![None],
                })
                .collect::<Option<Vec<_>>>()
        });
        if let Some(Some(values)) = variants {
            object.remove("oneOf");
            object.insert("type".into(), json!("string"));
            object.insert("x-known-values".into(), json!(values));
        }
        if object
            .get("format")
            .and_then(Value::as_str)
            .is_some_and(|format| {
                format.starts_with("int")
                    || format.starts_with("uint")
                    || ["double", "float"].contains(&format)
            })
        {
            object.remove("format");
        }
        // Some types refuse unknown fields when Foremerge reads them. That is
        // its rule for requests, not a promise about what it writes.
        object.remove("additionalProperties");
        if let Some(Value::String(text)) = object.get_mut("description") {
            *text = plain(text);
        }
        if let Some(Value::Object(properties)) = object.get_mut("properties") {
            for (name, property) in properties.iter_mut() {
                let is_time = name.ends_with("_at") || name == "at" || name.ends_with("_since");
                if is_time && property["type"].to_string().contains("string") {
                    property["format"] = json!("date-time");
                }
            }
        }
        for (key, value) in object.iter_mut() {
            if key != "x-known-values" && key != "default" {
                tidy(value);
            }
        }
    } else if let Some(list) = schema.as_array_mut() {
        list.iter_mut().for_each(tidy);
    }
}

/// Turn rustdoc links such as [`Intent::updated_at`] into `updated_at`.
fn plain(text: &str) -> String {
    let link = regex::Regex::new(r"\[`([^`\]]+)`\](?:\([^)]*\))?").unwrap();
    let mut text = link
        .replace_all(text, |found: &regex::Captures<'_>| {
            let name = found[1].rsplit("::").next().unwrap();
            format!("`{name}`")
        })
        .into_owned();
    text = text.trim().to_string();
    text
}

fn document(file: &str, title: &str, description: &str, defs: Map<String, Value>) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": format!("{BASE_URL}/{file}"),
        "title": title,
        "description": description,
        "$defs": defs,
    })
}

const OPEN: &str = "Within 1.x a release may add a field, and a value to a field that lists x-known-values, so accept ones you do not know.";

fn build() -> Documents {
    let mut generator_ = generator();
    let mut event_list = Vec::new();
    macro_rules! event {
        ($event:literal, $entity:literal, $payload:ty) => {
            event_list.push(EventSchema {
                event_type: $event,
                entity_type: $entity,
                payload: define::<$payload>(&mut generator_),
            })
        };
    }
    event!("agent.registered", "Agent", Agent);
    event!("intent.published", "Intent", Intent);
    event!("intent.assessed", "Intent", Assessment);
    event!("intent.waiting", "Intent", IntentWaiting);
    event!("intent.resumed", "Intent", IntentResumed);
    event!("intent.adopted", "Intent", IntentAdopted);
    event!(
        "intent.proceeded_past_findings",
        "Intent",
        IntentProceededPastFindings
    );
    event!("lifecycle.transitioned", "Intent", LifecycleTransitioned);
    event!("work.discarded", "Intent", WorkDiscarded);
    event!("claim.created", "Claim", Claim);
    event!("conflict.detected", "Conflict", ConflictObserved);
    event!("conflict.redetected", "Conflict", ConflictObserved);
    event!("conflict.resolved", "Conflict", ConflictResolved);
    event!("conflict.dismissed", "Conflict", ConflictDismissed);
    event!("conflict.overridden", "Intent", ConflictOverridden);
    event!(
        "conflict.resolution_approved",
        "ConflictResolutionApproval",
        ConflictResolutionApproved
    );
    event!(
        "coordination.sent",
        "CoordinationMessage",
        CoordinationMessage
    );
    event!("changeset.published", "ChangeSet", ChangeSet);
    event!("changeset.revised", "ChangeSet", ChangeSetRevised);
    event!("changeset.accepted", "ChangeSet", ChangeSetAccepted);
    event!("changeset.committed", "ChangeSet", ChangeSetCommitted);
    event!("validation.completed", "Result", ValidationCompleted);
    event!("validation.stale", "Result", ValidationStale);
    event!("validation.invalidated", "Intent", ValidationInvalidated);
    event!(
        "pair_validation.completed",
        "PairValidation",
        PairValidationCompleted
    );
    define::<Event>(&mut generator_);
    let mut events = document(
        "events.schema.json",
        "Foremerge event",
        &format!(
            "One entry of the append-only event log, as `foremerge --json events list` and GET /v1/events return it. `payload` depends on `event_type`. {OPEN} Accept an event type you do not know, too. The schemas describe what 1.0 writes: an event an earlier release wrote can lack a field that was added since."
        ),
        definitions(generator_),
    );
    events["$defs"]["Event"]["properties"]["event_type"]["x-known-values"] =
        event_list.iter().map(|event| event.event_type).collect();
    events["$ref"] = json!("#/$defs/Event");
    events["allOf"] = event_list
        .iter()
        .map(|event| {
            json!({
                "if": {
                    "properties": {
                        "event_type": { "const": event.event_type },
                        "schema_version": { "const": EVENT_SCHEMA_VERSION }
                    },
                    "required": ["event_type", "schema_version"]
                },
                "then": {
                    "properties": {
                        "entity_type": { "const": event.entity_type },
                        "payload": { "$ref": format!("#/$defs/{}", event.payload) }
                    }
                }
            })
        })
        .collect();

    let mut generator_ = generator();
    define::<Agent>(&mut generator_);
    define::<Intent>(&mut generator_);
    define::<IntentDetail>(&mut generator_);
    define::<Claim>(&mut generator_);
    define::<Assessment>(&mut generator_);
    define::<Conflict>(&mut generator_);
    define::<ConflictDetection>(&mut generator_);
    define::<ConflictResolutionApproval>(&mut generator_);
    define::<CoordinationMessage>(&mut generator_);
    define::<ChangeSet>(&mut generator_);
    define::<ScopeCheck>(&mut generator_);
    define::<IntegrationEvidence>(&mut generator_);
    define::<Validation>(&mut generator_);
    define::<ValidationAttempt>(&mut generator_);
    define::<PairValidation>(&mut generator_);
    define::<PairFinding>(&mut generator_);
    let entities = document(
        "entities.schema.json",
        "Foremerge entities",
        &format!(
            "The records Foremerge stores, as its CLI, JSON API and MCP tools return them. Refer to one as entities.schema.json#/$defs/Intent. ScopeCheck and IntegrationEvidence are what Foremerge writes to a ChangeSet's provenance.scope_check and provenance.integration. {OPEN}"
        ),
        definitions(generator_),
    );

    let mut generator_ = generator();
    let mut results: Vec<(&str, Value)> = Vec::new();
    macro_rules! tool {
        ($name:literal, $result:ty) => {{
            let name = define::<$result>(&mut generator_);
            results.push(($name, json!({ "$ref": format!("#/$defs/{name}") })));
        }};
        ($name:literal, list $result:ty) => {{
            let name = define::<$result>(&mut generator_);
            results.push((
                $name,
                json!({ "type": "array", "items": { "$ref": format!("#/$defs/{name}") } }),
            ));
        }};
        // In a repository linked to Foremerge Cloud, the coordinator decides
        // the mutation and the result is its receipt.
        ($name:literal, routed $result:ty) => {{
            let name = define::<$result>(&mut generator_);
            let cloud = define::<CloudAuthoritativeMutationOutcome>(&mut generator_);
            results.push((
                $name,
                json!({ "anyOf": [
                    { "$ref": format!("#/$defs/{name}") },
                    { "$ref": format!("#/$defs/{cloud}") }
                ] }),
            ));
        }};
    }
    tool!("accept_changeset", ChangeSet);
    tool!("adopt_work", Intent);
    tool!("approve_conflict_resolution", routed ConflictResolutionApproval);
    tool!("begin_work", BeginWorkOutcome);
    tool!("check_conflicts", ConflictReport);
    tool!("claim_work", ClaimOutcome);
    tool!("coordinate_with_agent", routed CoordinationMessage);
    tool!("discard_work", Intent);
    tool!("finish_work", FinishWorkOutcome);
    tool!("get_changeset", ChangeSet);
    tool!("get_intent", IntentDetail);
    tool!("list_agents", list Agent);
    tool!("list_conflict_approvals", list ConflictResolutionApproval);
    tool!("mark_waiting", IntentDetail);
    tool!("publish_changeset", ChangeSet);
    tool!("publish_intent", PublishIntentOutcome);
    tool!("query_work", list WorkItem);
    tool!("read_updates", Updates);
    tool!("record_assessment", AssessmentOutcome);
    tool!("record_commit", ChangeSet);
    tool!("register_agent", RegisterAgentOutcome);
    tool!("resolve_conflict", routed Conflict);
    tool!("run_verification", Validation);
    tool!("start_work", Intent);
    tool!("status", StatusReport);
    define::<ToolError>(&mut generator_);
    let mut defs = definitions(generator_);
    // Publish-through results keep their local shape and gain the receipt.
    for name in ["PublishIntentOutcome", "RegisterAgentOutcome"] {
        defs[name]["properties"]["cloud"] = json!({
            "$ref": "#/$defs/CloudMutationDelivery",
            "description": "Set only in a repository linked to Foremerge Cloud: the coordinator's receipt."
        });
    }
    let mut named = Map::new();
    for tool in crate::mcp::tool_catalog() {
        let name = tool["name"].as_str().unwrap();
        let result = results
            .iter()
            .find(|(tool, _)| *tool == name)
            .unwrap_or_else(|| panic!("{name} has no result schema"))
            .1
            .clone();
        named.insert(format!("{name}.input"), tool["inputSchema"].clone());
        named.insert(format!("{name}.result"), result);
    }
    assert_eq!(
        named.len(),
        results.len() * 2,
        "a tool here is not in the catalogue"
    );
    named.extend(defs);
    let tools = document(
        "mcp-tools.schema.json",
        "Foremerge MCP tools",
        &format!(
            "For each MCP tool, <tool>.input is the input schema tools/list advertises and <tool>.result is the JSON a successful call returns, as the first text block and, when it is an object, as structuredContent. A failed call returns ToolError with isError set. {OPEN}"
        ),
        named,
    );
    Documents {
        events,
        entities,
        tools,
        event_list,
    }
}

fn documents() -> &'static Documents {
    static DOCUMENTS: OnceLock<Documents> = OnceLock::new();
    DOCUMENTS.get_or_init(build)
}

/// Refuse any field or value the schema does not name.
fn close(schema: &mut Value) {
    if let Some(object) = schema.as_object_mut() {
        if object.contains_key("properties") && !object.contains_key("additionalProperties") {
            object.insert("additionalProperties".into(), json!(false));
        }
        if let Some(Value::Array(mut values)) = object.remove("x-known-values") {
            if object
                .get("type")
                .and_then(Value::as_array)
                .is_some_and(|types| types.contains(&json!("null")))
            {
                values.push(Value::Null);
            }
            object.insert("enum".into(), Value::Array(values));
        }
        object.values_mut().for_each(close);
    } else if let Some(list) = schema.as_array_mut() {
        list.iter_mut().for_each(close);
    }
}

fn compile(schema: &Value) -> Validator {
    jsonschema::options()
        .should_validate_formats(true)
        .build(schema)
        .expect("the schema compiles")
}

/// A validator for one definition of a document, closed.
fn closed_definition(document: &Value, name: &str) -> Validator {
    let mut defs = document["$defs"].clone();
    close(&mut defs);
    compile(&json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$ref": format!("#/$defs/{name}"),
        "$defs": defs,
    }))
}

fn explain(validator: &Validator, value: &Value) -> Option<String> {
    let errors = validator
        .iter_errors(value)
        .map(|error| format!("  {}: {error}", error.instance_path()))
        .collect::<Vec<_>>();
    (!errors.is_empty()).then(|| errors.join("\n"))
}

/// Hold an event to its published schema. Called by `append_event`.
pub(crate) fn check_event(event_type: &str, entity_type: &str, payload: &Value) {
    static VALIDATORS: OnceLock<HashMap<&'static str, (&'static str, Validator)>> = OnceLock::new();
    if FIXTURE_EVENTS.contains(&event_type) {
        return;
    }
    let validators = VALIDATORS.get_or_init(|| {
        let documents = documents();
        documents
            .event_list
            .iter()
            .map(|event| {
                (
                    event.event_type,
                    (
                        event.entity_type,
                        closed_definition(&documents.events, &event.payload),
                    ),
                )
            })
            .collect()
    });
    let (entity, validator) = validators.get(event_type).unwrap_or_else(|| {
        panic!("event {event_type} has no published schema; add it to src/schemas.rs")
    });
    assert_eq!(
        entity_type, *entity,
        "{event_type} names another entity type"
    );
    if let Some(errors) = explain(validator, payload) {
        panic!("{event_type} does not match its published schema:\n{errors}\n{payload:#}");
    }
}

/// Hold a successful tool result to its published schema. Called by the MCP
/// `call_tool`.
pub(crate) fn check_tool_result(tool: &str, value: &Value) {
    static VALIDATORS: OnceLock<HashMap<String, Validator>> = OnceLock::new();
    let validators = VALIDATORS.get_or_init(|| {
        crate::mcp::tool_catalog()
            .iter()
            .map(|entry| {
                let name = entry["name"].as_str().unwrap().to_string();
                let validator = closed_definition(&documents().tools, &format!("{name}.result"));
                (name, validator)
            })
            .collect()
    });
    if let Some(errors) = explain(&validators[tool], value) {
        panic!(
            "{tool} returned a result its published schema does not describe:\n{errors}\n{value:#}"
        );
    }
}

mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn the_published_schemas_are_current() {
        let documents = documents();
        let write = std::env::var_os("FOREMERGE_WRITE_SCHEMAS").is_some();
        let mut stale = Vec::new();
        for (name, schema) in [
            ("events.schema.json", &documents.events),
            ("entities.schema.json", &documents.entities),
            ("mcp-tools.schema.json", &documents.tools),
        ] {
            let path = Path::new(DIRECTORY).join(name);
            let expected = format!("{}\n", serde_json::to_string_pretty(schema).unwrap());
            if write {
                std::fs::create_dir_all(DIRECTORY).unwrap();
                std::fs::write(&path, &expected).unwrap();
            }
            // A Windows checkout may hold CRLF line endings.
            let published = std::fs::read_to_string(&path)
                .unwrap_or_default()
                .replace("\r\n", "\n");
            if published != expected {
                stale.push(name);
            }
        }
        assert!(
            stale.is_empty(),
            "docs/schemas/v1 does not match the code: {stale:?}. If the change only adds to the format, run `FOREMERGE_WRITE_SCHEMAS=1 cargo test --lib schemas` and commit the files. If it removes or changes something, 1.x may not ship it: see Compatibility in docs/protocol.md."
        );
    }

    #[test]
    fn every_published_schema_is_itself_valid() {
        for schema in [
            &documents().events,
            &documents().entities,
            &documents().tools,
        ] {
            assert!(jsonschema::meta::is_valid(schema), "{}", schema["$id"]);
        }
    }

    /// A reader that validates against these files must not start failing when
    /// a 1.x release adds a field or a value.
    #[test]
    fn nothing_foremerge_writes_is_described_as_closed() {
        fn closed_parts(path: &str, schema: &Value, found: &mut Vec<String>) {
            if let Some(object) = schema.as_object() {
                for (key, value) in object {
                    if key == "enum" || (key == "additionalProperties" && value == false) {
                        found.push(format!("{path}/{key}"));
                    }
                    closed_parts(&format!("{path}/{key}"), value, found);
                }
            } else if let Some(list) = schema.as_array() {
                for value in list {
                    closed_parts(path, value, found);
                }
            }
        }
        let mut found = Vec::new();
        for document in [
            &documents().events,
            &documents().entities,
            &documents().tools,
        ] {
            for (name, definition) in document["$defs"].as_object().unwrap() {
                // What a tool accepts is closed: it refuses anything else.
                if !name.ends_with(".input") {
                    closed_parts(name, definition, &mut found);
                }
            }
        }
        assert!(found.is_empty(), "{found:#?}");
    }

    /// The published files are open and the checks are closed, so a check that
    /// passes is worth something only if the closed copy does refuse.
    #[test]
    fn a_closed_schema_refuses_what_an_open_one_accepts() {
        let moved = |extra: Value| {
            let mut payload = json!({ "from": "INTENT", "to": "CLAIMED" });
            payload
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            payload
        };
        let closed = closed_definition(&documents().events, "LifecycleTransitioned");
        assert!(closed.is_valid(&moved(json!({}))));
        assert!(!closed.is_valid(&moved(json!({ "added_later": 1 }))));
        assert!(!closed.is_valid(&moved(json!({ "to": "ADDED_LATER" }))));
        assert!(!closed.is_valid(&json!({ "from": "INTENT" })));

        let published = compile(&documents().events);
        let event = |event_type: &str, payload: Value| {
            json!({
                "seq": 1, "event_id": "evt_1", "schema_version": EVENT_SCHEMA_VERSION,
                "event_type": event_type, "entity_type": "Intent", "entity_id": "int_1",
                "agent_id": null, "payload": payload, "created_at": "2026-12-12T08:00:00Z",
                "prev_hash": "GENESIS", "event_hash": "00"
            })
        };
        let transitioned = "lifecycle.transitioned";
        assert!(published.is_valid(&event(transitioned, moved(json!({ "added_later": 1 })))));
        assert!(published.is_valid(&event(transitioned, moved(json!({ "to": "ADDED_LATER" })))));
        assert!(published.is_valid(&event("added.later", json!({}))));
        assert!(!published.is_valid(&event(transitioned, json!({ "from": "INTENT" }))));
        assert!(!published.is_valid(&event(transitioned, moved(json!({ "to": 7 })))));
    }

    /// Two agents' work from registration to landing, so that every event type
    /// and every tool result is held to its schema by something real. The
    /// other unit tests are held to them too, but nothing made sure that
    /// between them they reach everything that is published.
    #[test]
    fn every_event_type_and_every_tool_result_is_exercised() {
        // One future holds the whole lifecycle, which in a debug build is more
        // than a test thread's stack takes.
        std::thread::Builder::new()
            .stack_size(32 << 20)
            .spawn(|| {
                tokio::runtime::Runtime::new()
                    .unwrap()
                    .block_on(one_full_lifecycle());
            })
            .unwrap()
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    }

    async fn one_full_lifecycle() {
        use crate::checks::{self, NamedCheck};
        use crate::protocol::{AGENT_STALE_AFTER_SECONDS, AcceptRequest};
        use crate::{Foremerge, Store, model::PairValidationRequest};
        use std::cell::RefCell;
        use std::collections::BTreeSet;
        use std::process::Command;

        fn git(cwd: &Path, args: &[&str]) {
            let output = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        }
        fn commit(worktree: &Path, file: &str, text: &str) {
            std::fs::write(worktree.join(file), text).unwrap();
            git(worktree, &["add", file]);
            git(worktree, &["commit", "-q", "--no-gpg-sign", "-m", file]);
        }

        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        let left = temp.path().join("left");
        let right = temp.path().join("right");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        commit(&repo, "seed.txt", "seed\n");
        for (branch, path) in [("left", &left), ("right", &right)] {
            let path = path.to_str().unwrap();
            git(&repo, &["worktree", "add", "-q", "-b", branch, path]);
        }
        // Git itself is the one command every platform running this has.
        for (name, command) in [
            ("pass", vec!["git", "--version"]),
            ("fail", vec!["git", "no-such-command"]),
            ("messy", vec!["git", "archive", "-o", "made.zip", "HEAD"]),
        ] {
            let command = command.into_iter().map(str::to_string).collect();
            let timeout_seconds = 60;
            checks::set(
                &repo,
                name,
                NamedCheck {
                    command,
                    timeout_seconds,
                },
            )
            .unwrap();
        }
        let service = Foremerge::new(Store::in_memory().unwrap());
        service.bind_repository_cwd(&repo).unwrap();

        let called = RefCell::new(BTreeSet::new());
        let attempt = async |tool: &str, arguments: Value| {
            let response = crate::mcp::handle_message(
                &service,
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": { "name": tool, "arguments": arguments }
                }),
            )
            .await
            .unwrap();
            let result = &response["result"];
            let text = result["content"][0]["text"].as_str().unwrap();
            let value: Value = serde_json::from_str(text).unwrap();
            (result["isError"] == false, value)
        };
        let call = async |tool: &str, arguments: Value| {
            let (ok, value) = attempt(tool, arguments).await;
            assert!(ok, "{tool}: {value:#}");
            called.borrow_mut().insert(tool.to_string());
            value
        };
        let id = |value: &Value| value["id"].as_str().unwrap().to_string();

        let mut agents = Vec::new();
        for (name, worktree) in [("a", Some(&left)), ("b", Some(&right)), ("c", None)] {
            let agent = call(
                "register_agent",
                json!({ "name": name, "model": "test", "worktree": worktree }),
            )
            .await;
            agents.push(id(&agent));
        }
        let [a, b, c] = [&agents[0], &agents[1], &agents[2]];
        let publish = async |agent: &str, summary: &str, operation: &str| {
            let published = call(
                "publish_intent",
                json!({
                    "agent_id": agent, "task": summary, "summary": summary,
                    "scopes": [
                        { "kind": "symbol", "key": "PaymentService", "operation": operation },
                        { "kind": "file", "key": format!("{summary}.txt"), "operation": "add" }
                    ]
                }),
            )
            .await;
            let conflicts = published["conflicts"].as_array().unwrap();
            let conflict = conflicts.first().map(id).unwrap_or_default();
            (id(&published["intent"]), conflict)
        };
        let scope = json!([{ "kind": "symbol", "key": "PaymentService" }]);

        let (ours, _) = publish(a, "stripe", "replace").await;
        let (theirs, conflict) = publish(b, "paypal", "extend").await;
        call(
            "record_assessment",
            json!({
                "agent_id": b, "intent_id": theirs, "related_intent_id": ours,
                "verdict": "conflicts", "action": "waiting", "rationale": "both change it"
            }),
        )
        .await;
        call("check_conflicts", json!({ "intent_id": theirs })).await;
        for (agent, intent) in [(a, &ours), (b, &theirs), (b, &theirs)] {
            call(
                "claim_work",
                json!({ "agent_id": agent, "intent_id": intent, "scopes": scope }),
            )
            .await;
        }
        for (agent, intent) in [(a, &ours), (b, &theirs)] {
            call(
                "start_work",
                json!({ "agent_id": agent, "intent_id": intent }),
            )
            .await;
        }
        call(
            "coordinate_with_agent",
            json!({
                "from_agent_id": b, "to_agent_id": a, "conflict_id": conflict,
                "message": "Agree on PaymentProvider first"
            }),
        )
        .await;
        let settled = json!({
            "agent_id": a, "conflict_id": conflict,
            "resolution": "PaymentProvider first", "rationale": "both sides fit behind it"
        });
        call("approve_conflict_resolution", settled.clone()).await;
        call(
            "list_conflict_approvals",
            json!({ "conflict_id": conflict }),
        )
        .await;
        let mut settled = settled;
        settled["agent_id"] = json!(b);
        call("resolve_conflict", settled).await;

        // The short path, on a plan of its own in a worktree of its own.
        let short = temp.path().join("short");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "short",
                short.to_str().unwrap(),
            ],
        );
        let begun = call(
            "begin_work",
            json!({
                "name": "short", "worktree": short, "task": "short", "summary": "Note the date",
                "scopes": [{ "kind": "symbol", "key": "PaymentService", "operation": "modify" }]
            }),
        )
        .await;
        commit(&short, "date.txt", "date\n");
        call(
            "finish_work",
            json!({
                "agent_id": begun["agent_id"], "intent_id": begun["intent_id"],
                "summary": "Noted", "check": "fail"
            }),
        )
        .await;

        call(
            "discard_work",
            json!({
                "agent_id": begun["agent_id"], "intent_id": begun["intent_id"],
                "reason": "only here for its results"
            }),
        )
        .await;

        commit(&left, "stripe.txt", "stripe\n");
        commit(&right, "paypal.txt", "paypal\n");
        let changeset = async |agent: &str, intent: &str| {
            let published = call(
                "publish_changeset",
                json!({ "agent_id": agent, "intent_id": intent, "summary": "done" }),
            )
            .await;
            id(&published)
        };
        let verify = async |changeset: &str, check: &str| {
            call(
                "run_verification",
                json!({ "changeset_id": changeset, "check": check }),
            )
            .await
        };
        let first = changeset(a, &ours).await;
        verify(&first, "pass").await;
        verify(&first, "fail").await;
        let (ok, refused) = attempt(
            "run_verification",
            json!({ "changeset_id": first, "check": "messy" }),
        )
        .await;
        assert!(!ok, "a check that changes the worktree proves nothing");
        assert!(closed_definition(&documents().tools, "ToolError").is_valid(&refused));
        std::fs::remove_file(left.join("made.zip")).unwrap();
        let left_changeset = changeset(a, &ours).await;
        verify(&left_changeset, "pass").await;
        let right_changeset = changeset(b, &theirs).await;
        verify(&right_changeset, "pass").await;
        service
            .validate_pair(PairValidationRequest {
                changeset_ids: [left_changeset.clone(), right_changeset.clone()],
                check: "pass".into(),
            })
            .await
            .unwrap();
        call(
            "accept_changeset",
            json!({ "changeset_id": left_changeset }),
        )
        .await;
        git(&repo, &["merge", "-q", "--ff-only", "left"]);
        call(
            "record_commit",
            json!({ "changeset_id": left_changeset, "git_ref": "main" }),
        )
        .await;

        for waiting in [true, false] {
            call(
                "mark_waiting",
                json!({
                    "agent_id": b, "intent_id": theirs,
                    "waiting": waiting, "reason": "review"
                }),
            )
            .await;
        }
        let (blocking, _) = publish(c, "removal", "remove").await;
        service
            .accept_changeset(
                &right_changeset,
                AcceptRequest {
                    git_ref: None,
                    allow_high_conflicts: true,
                    allow_unverified: false,
                    override_reason: Some("the removal is not going ahead".into()),
                },
            )
            .unwrap();
        call(
            "discard_work",
            json!({ "agent_id": c, "intent_id": blocking, "reason": "not going ahead" }),
        )
        .await;

        // Discarding one side of an open conflict dismisses it.
        let (first, _) = publish(b, "rewrite", "replace").await;
        let (dropped, conflict) = publish(c, "dropped", "extend").await;
        assert!(!conflict.is_empty(), "{first} and {dropped} collide");
        call(
            "discard_work",
            json!({ "agent_id": c, "intent_id": dropped, "reason": "not needed" }),
        )
        .await;

        let (abandoned, _) = publish(c, "abandoned", "modify").await;
        {
            let long_ago =
                chrono::Utc::now() - chrono::Duration::seconds(AGENT_STALE_AFTER_SECONDS * 2);
            let conn = service.store().lock().unwrap();
            let long_ago = long_ago.to_rfc3339();
            conn.execute(
                "UPDATE intents SET updated_at = ?1 WHERE id = ?2",
                [&long_ago, &abandoned],
            )
            .unwrap();
            conn.execute(
                "UPDATE agents SET last_seen_at = ?1 WHERE id = ?2",
                [&long_ago, c],
            )
            .unwrap();
        }
        call(
            "adopt_work",
            json!({ "agent_id": a, "intent_id": abandoned, "reason": "its agent stopped" }),
        )
        .await;

        call("get_intent", json!({ "id": theirs })).await;
        call("get_changeset", json!({ "id": left_changeset })).await;
        call("query_work", json!({})).await;
        call("list_agents", json!({})).await;
        call("read_updates", json!({ "agent_id": a })).await;
        call("status", json!({})).await;

        let written = service.store().events(0, 1000).unwrap();
        let published = compile(&documents().events);
        for event in &written {
            let event = serde_json::to_value(event).unwrap();
            assert_eq!(explain(&published, &event), None, "{event:#}");
        }
        let written = written
            .iter()
            .map(|event| event.event_type.as_str())
            .collect::<BTreeSet<_>>();
        let described = documents()
            .event_list
            .iter()
            .map(|event| event.event_type)
            .collect::<BTreeSet<_>>();
        assert_eq!(written, described, "left: written here, right: published");
        let catalog = crate::mcp::tool_catalog()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect::<BTreeSet<_>>();
        assert_eq!(called.into_inner(), catalog);
    }
}
