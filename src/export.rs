//! `foremerge export`: the coordination record of a branch, a task or one
//! intent, as Markdown a reviewer can read without installing Foremerge.
//!
//! The record is what was declared, what collided with it, how each finding
//! was assessed or settled, the coordination messages about it, what the
//! acceptance gate checked, and which commits were recorded. It is read in one
//! transaction through a read-only connection, so exporting never creates,
//! migrates or changes a ledger.
//!
//! The Markdown depends only on what the ledger holds for the selection. Every
//! list has a fixed order, every section heading is always present, and no
//! wall-clock time or ledger-wide counter appears in it, so an unchanged
//! record regenerates byte for byte. The output may be pasted into a pull
//! request, so absolute paths in ledger text are made relative to the
//! repository, or withheld when they point outside it.

use crate::db::Store;
use crate::model::{DecisionInput, Scope, ScopeClaim, TestEvidence};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Which part of the ledger an export covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Selection {
    /// Intents owned by an agent registered on this branch, and intents with
    /// a ChangeSet published from it.
    Branch(String),
    /// Intents published under this task name, or this task id.
    Task(String),
    /// One intent, by id.
    Intent(String),
}

impl Selection {
    /// A branch given as `refs/heads/NAME` means the same branch as `NAME`,
    /// which is how agents record it.
    pub fn branch(name: &str) -> Self {
        let name = name.trim();
        Self::Branch(name.strip_prefix("refs/heads/").unwrap_or(name).to_string())
    }
}

/// An exported record, with counts a script can check without parsing the
/// Markdown.
#[derive(Debug, Clone, Serialize)]
pub struct Export {
    pub selection: Selection,
    /// The ledger's latest event sequence number when the record was read.
    /// It is reported here and kept out of the Markdown, which would otherwise
    /// change with every unrelated write to the ledger.
    pub as_of_event: i64,
    pub intents: usize,
    pub findings: usize,
    /// Findings still OPEN or COORDINATING.
    pub unsettled_findings: usize,
    pub messages: usize,
    pub changesets: usize,
    pub commits: usize,
    pub markdown: String,
}

/// Read the record for `selection` from `store` and render it.
///
/// `roots` are directories of this repository, typically the current
/// worktree's root. Absolute paths in ledger text that fall under one of them,
/// or under a registered agent's worktree, are shown relative to it. Other
/// absolute paths on this machine are withheld.
pub fn export(store: &Store, selection: &Selection, roots: &[PathBuf]) -> Result<Export> {
    let record = {
        let mut conn = store.lock()?;
        // One read transaction, so every section describes the same moment.
        let tx = conn.transaction()?;
        let record = Record::read(&tx, selection)?;
        tx.commit()?;
        record
    };
    let mut known_roots: Vec<PathBuf> = roots.to_vec();
    known_roots.extend(
        record
            .agents
            .values()
            .filter_map(|agent| agent.worktree.as_deref().map(PathBuf::from)),
    );
    let redactor = Redactor::new(known_roots);
    let markdown = Renderer {
        record: &record,
        redact: &redactor,
    }
    .render(selection);
    Ok(Export {
        selection: selection.clone(),
        as_of_event: record.as_of_event,
        intents: record.intents.len(),
        findings: record.conflicts.len(),
        unsettled_findings: record
            .conflicts
            .iter()
            .filter(|conflict| is_unsettled(&conflict.status))
            .count(),
        messages: record.messages.len(),
        changesets: record.changesets.len(),
        commits: record.commit_count(),
        markdown,
    })
}

fn is_unsettled(status: &str) -> bool {
    matches!(status, "OPEN" | "COORDINATING")
}

struct AgentRow {
    name: String,
    model: Option<String>,
    worktree: Option<String>,
}

struct IntentRow {
    id: String,
    agent_id: String,
    task: String,
    summary: String,
    rationale: Option<String>,
    scopes: Vec<ScopeClaim>,
    depends_on: Vec<String>,
    status: String,
    created_at: String,
}

struct ConflictRow {
    id: String,
    kind: String,
    severity: String,
    source: Option<String>,
    target: String,
    scope: Option<Scope>,
    explanation: String,
    status: String,
    detected_at: String,
}

struct AssessmentRow {
    agent_id: String,
    intent_id: String,
    related_intent_id: String,
    verdict: String,
    action: String,
    rationale: String,
    created_at: String,
}

struct DecisionRow {
    changeset_id: Option<String>,
    intent_id: String,
    title: String,
    rationale: String,
    provenance: Value,
    created_at: String,
}

struct DismissalRow {
    reason: Option<String>,
    intent_id: Option<String>,
    created_at: String,
}

struct MessageRow {
    from: String,
    to: String,
    message: String,
    conflict_id: Option<String>,
    changeset_id: Option<String>,
    created_at: String,
}

struct ChangeSetRow {
    id: String,
    agent_id: String,
    intent_id: String,
    summary: String,
    files: Vec<String>,
    symbols: Vec<String>,
    contracts: Vec<String>,
    dependencies: Vec<String>,
    tests: Vec<TestEvidence>,
    decisions: Vec<DecisionInput>,
    provenance: Value,
    base_ref: Option<String>,
    accepted_commit: Option<String>,
    integration_commit: Option<String>,
    supersedes: Option<String>,
    status: String,
    verification: Option<String>,
    acceptance_reason: Option<String>,
    created_at: String,
    updated_at: String,
}

struct AttemptRow {
    changeset_id: String,
    command: Vec<String>,
    passed: bool,
    exit_code: Option<i64>,
    duration_ms: i64,
    authoritative: bool,
    stale_reason: Option<String>,
    run_at: String,
}

struct LandedRow {
    intent_id: String,
    commit: String,
    changeset_id: Option<String>,
    created_at: String,
}

/// Everything the export shows, read in one transaction.
struct Record {
    agents: HashMap<String, AgentRow>,
    /// The owner of every intent in the ledger, so a finding can name the
    /// other party's agent.
    intent_owner: HashMap<String, String>,
    intents: Vec<IntentRow>,
    selected: HashSet<String>,
    conflicts: Vec<ConflictRow>,
    assessments: Vec<AssessmentRow>,
    decisions: Vec<DecisionRow>,
    dismissals: HashMap<String, DismissalRow>,
    messages: Vec<MessageRow>,
    changesets: Vec<ChangeSetRow>,
    attempts: Vec<AttemptRow>,
    landed: Vec<LandedRow>,
    as_of_event: i64,
}

fn parse_json<T: DeserializeOwned>(value: &str, what: &str) -> Result<T> {
    serde_json::from_str(value)
        .with_context(|| format!("CORRUPT_STORE: {what} is not the JSON Foremerge writes"))
}

impl Record {
    fn read(conn: &Connection, selection: &Selection) -> Result<Self> {
        let selected = select_intents(conn, selection)?;

        let mut agents = HashMap::new();
        let mut statement = conn.prepare("SELECT id, name, model, worktree FROM agents")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                AgentRow {
                    name: row.get(1)?,
                    model: row.get(2)?,
                    worktree: row.get(3)?,
                },
            ))
        })?;
        for row in rows {
            let (id, agent) = row?;
            agents.insert(id, agent);
        }
        drop(statement);

        let mut intent_owner = HashMap::new();
        let mut intents = Vec::new();
        let mut statement = conn.prepare(
            "SELECT i.id, i.agent_id, t.title, i.summary, i.rationale, i.scopes_json,
             i.depends_on_json, i.status, i.created_at
             FROM intents i JOIN tasks t ON t.id = i.task_id
             ORDER BY i.created_at, i.id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
            ))
        })?;
        for row in rows {
            let (id, agent_id, task, summary, rationale, scopes, depends_on, status, created_at) =
                row?;
            intent_owner.insert(id.clone(), agent_id.clone());
            if !selected.contains(&id) {
                continue;
            }
            intents.push(IntentRow {
                scopes: parse_json(&scopes, "an intent's scopes")?,
                depends_on: parse_json(&depends_on, "an intent's dependencies")?,
                id,
                agent_id,
                task,
                summary,
                rationale,
                status,
                created_at,
            });
        }
        drop(statement);

        let mut conflicts = Vec::new();
        let mut statement = conn.prepare(
            "SELECT id, kind, severity, source_intent_id, target_intent_id, scope_json,
             explanation, status, detected_at FROM conflicts ORDER BY detected_at, id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
            ))
        })?;
        for row in rows {
            let (id, kind, severity, source, target, scope, explanation, status, detected_at) =
                row?;
            let involved = selected.contains(&target)
                || source
                    .as_ref()
                    .is_some_and(|value| selected.contains(value));
            if !involved {
                continue;
            }
            let scope: Option<Scope> = match scope {
                Some(scope) => parse_json(&scope, "a conflict's scope")?,
                None => None,
            };
            conflicts.push(ConflictRow {
                id,
                kind,
                severity,
                source,
                target,
                scope,
                explanation,
                status,
                detected_at,
            });
        }
        drop(statement);

        // Assessments made by this record's intents, and those either party
        // made about a pair this record has a finding for.
        let pairs: HashSet<(String, String)> = conflicts
            .iter()
            .filter_map(|conflict| {
                conflict
                    .source
                    .as_ref()
                    .map(|source| ordered_pair(source, &conflict.target))
            })
            .collect();
        let mut assessments = Vec::new();
        let mut statement = conn.prepare(
            "SELECT agent_id, intent_id, related_intent_id, verdict, action, rationale, created_at
             FROM assessments ORDER BY created_at, id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(AssessmentRow {
                agent_id: row.get(0)?,
                intent_id: row.get(1)?,
                related_intent_id: row.get(2)?,
                verdict: row.get(3)?,
                action: row.get(4)?,
                rationale: row.get(5)?,
                created_at: row.get(6)?,
            })
        })?;
        for row in rows {
            let assessment = row?;
            if selected.contains(&assessment.intent_id)
                || pairs.contains(&ordered_pair(
                    &assessment.intent_id,
                    &assessment.related_intent_id,
                ))
            {
                assessments.push(assessment);
            }
        }
        drop(statement);

        let conflict_ids: HashSet<&str> = conflicts.iter().map(|value| value.id.as_str()).collect();
        let mut decisions = Vec::new();
        let mut statement = conn.prepare(
            "SELECT changeset_id, intent_id, title, rationale, provenance_json, created_at
             FROM decisions ORDER BY created_at, id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        let involved_intents: HashSet<&str> = conflicts
            .iter()
            .flat_map(|conflict| {
                std::iter::once(conflict.target.as_str()).chain(conflict.source.as_deref())
            })
            .collect();
        for row in rows {
            let (changeset_id, intent_id, title, rationale, provenance, created_at) = row?;
            let provenance: Value = parse_json(&provenance, "a decision's provenance")?;
            let settles_a_finding = provenance
                .get("conflict_id")
                .and_then(Value::as_str)
                .is_some_and(|id| conflict_ids.contains(id));
            let overrides = provenance.get("explicit_override").and_then(Value::as_bool)
                == Some(true)
                && involved_intents.contains(intent_id.as_str());
            if settles_a_finding || overrides {
                decisions.push(DecisionRow {
                    changeset_id,
                    intent_id,
                    title,
                    rationale,
                    provenance,
                    created_at,
                });
            }
        }
        drop(statement);

        let mut dismissals = HashMap::new();
        let mut landed = Vec::new();
        let mut statement = conn.prepare(
            "SELECT event_type, entity_id, payload_json, created_at FROM events
             WHERE event_type IN ('conflict.dismissed', 'work.discarded') ORDER BY seq",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (event_type, entity_id, payload, created_at) = row?;
            let wanted = if event_type == "conflict.dismissed" {
                conflict_ids.contains(entity_id.as_str())
            } else {
                selected.contains(&entity_id)
            };
            if !wanted {
                continue;
            }
            let payload: Value = parse_json(&payload, "an event payload")?;
            let text = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_string);
            if event_type == "conflict.dismissed" {
                // The latest dismissal is the one that stands.
                dismissals.insert(
                    entity_id,
                    DismissalRow {
                        reason: text("reason"),
                        intent_id: text("intent_id"),
                        created_at,
                    },
                );
            } else if text("disposition").as_deref() == Some("landed") {
                if let Some(commit) = text("landed_commit") {
                    landed.push(LandedRow {
                        intent_id: entity_id,
                        commit,
                        changeset_id: text("changeset_id"),
                        created_at,
                    });
                }
            }
        }
        drop(statement);

        let mut changesets = Vec::new();
        let mut statement = conn.prepare(
            "SELECT id, agent_id, intent_id, summary, files_json, symbols_json, contracts_json,
             dependencies_json, tests_json, decisions_json, provenance_json, base_ref,
             accepted_commit, integration_commit, supersedes_changeset_id, status,
             acceptance_verification, acceptance_reason, created_at, updated_at
             FROM changesets ORDER BY created_at, id",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let intent_id: String = row.get(2)?;
            if !selected.contains(&intent_id) {
                continue;
            }
            changesets.push(ChangeSetRow {
                id: row.get(0)?,
                agent_id: row.get(1)?,
                intent_id,
                summary: row.get(3)?,
                files: parse_json(&row.get::<_, String>(4)?, "a ChangeSet's files")?,
                symbols: parse_json(&row.get::<_, String>(5)?, "a ChangeSet's symbols")?,
                contracts: parse_json(&row.get::<_, String>(6)?, "a ChangeSet's contracts")?,
                dependencies: parse_json(&row.get::<_, String>(7)?, "a ChangeSet's dependencies")?,
                tests: parse_json(&row.get::<_, String>(8)?, "a ChangeSet's reported tests")?,
                decisions: parse_json(&row.get::<_, String>(9)?, "a ChangeSet's decisions")?,
                provenance: parse_json(&row.get::<_, String>(10)?, "a ChangeSet's provenance")?,
                base_ref: row.get(11)?,
                accepted_commit: row.get(12)?,
                integration_commit: row.get(13)?,
                supersedes: row.get(14)?,
                status: row.get(15)?,
                verification: row.get(16)?,
                acceptance_reason: row.get(17)?,
                created_at: row.get(18)?,
                updated_at: row.get(19)?,
            });
        }
        drop(rows);
        drop(statement);

        let changeset_ids: HashSet<&str> =
            changesets.iter().map(|value| value.id.as_str()).collect();
        let mut attempts = Vec::new();
        let mut statement = conn.prepare(
            "SELECT changeset_id, command_json, passed, exit_code, duration_ms, authoritative,
             stale_reason, run_at FROM validation_attempts ORDER BY run_at, id",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let changeset_id: String = row.get(0)?;
            if !changeset_ids.contains(changeset_id.as_str()) {
                continue;
            }
            attempts.push(AttemptRow {
                changeset_id,
                command: parse_json(&row.get::<_, String>(1)?, "a validation command")?,
                passed: row.get(2)?,
                exit_code: row.get(3)?,
                duration_ms: row.get(4)?,
                authoritative: row.get(5)?,
                stale_reason: row.get(6)?,
                run_at: row.get(7)?,
            });
        }
        drop(rows);
        drop(statement);

        let mut messages = Vec::new();
        let mut statement = conn.prepare(
            "SELECT from_agent_id, to_agent_id, message, conflict_id, changeset_id, created_at
             FROM coordination_messages ORDER BY created_at, id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(MessageRow {
                from: row.get(0)?,
                to: row.get(1)?,
                message: row.get(2)?,
                conflict_id: row.get(3)?,
                changeset_id: row.get(4)?,
                created_at: row.get(5)?,
            })
        })?;
        for row in rows {
            let message = row?;
            // A message belongs to this record when it is about one of its
            // findings or ChangeSets. One linked to neither does not say
            // which work it concerns, so it is left out.
            let about_this = message
                .conflict_id
                .as_deref()
                .is_some_and(|id| conflict_ids.contains(id))
                || message
                    .changeset_id
                    .as_deref()
                    .is_some_and(|id| changeset_ids.contains(id));
            if about_this {
                messages.push(message);
            }
        }
        drop(statement);

        let as_of_event =
            conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |row| {
                row.get(0)
            })?;

        Ok(Self {
            agents,
            intent_owner,
            intents,
            selected,
            conflicts,
            assessments,
            decisions,
            dismissals,
            messages,
            changesets,
            attempts,
            landed,
            as_of_event,
        })
    }

    fn commit_count(&self) -> usize {
        self.changesets
            .iter()
            .filter(|changeset| changeset.integration_commit.is_some())
            .count()
            + self.landed.len()
    }
}

fn ordered_pair(left: &str, right: &str) -> (String, String) {
    if left <= right {
        (left.to_string(), right.to_string())
    } else {
        (right.to_string(), left.to_string())
    }
}

/// The ids of the intents a selection covers. A task or intent that does not
/// exist is an error; a branch nobody recorded work on is an empty record.
fn select_intents(conn: &Connection, selection: &Selection) -> Result<HashSet<String>> {
    let ids = |sql: &str, value: &str| -> Result<HashSet<String>> {
        let mut statement = conn.prepare(sql)?;
        let ids = statement
            .query_map([value], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(ids)
    };
    match selection {
        Selection::Branch(branch) => ids(
            // The branch an agent registered on, and the branch a ChangeSet
            // was published from, which also covers an agent that registered
            // elsewhere and moved.
            "SELECT i.id FROM intents i JOIN agents a ON a.id = i.agent_id
             WHERE a.git_branch = ?1
             UNION
             SELECT c.intent_id FROM changesets c
             WHERE json_valid(c.provenance_json)
               AND json_extract(c.provenance_json, '$.git.branch') = ?1",
            branch,
        ),
        Selection::Task(task) => {
            let task = task.trim();
            let known: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE title = ?1 OR id = ?1)",
                [task],
                |row| row.get(0),
            )?;
            if !known {
                bail!("NOT_FOUND: no task named {task:?} in this ledger");
            }
            ids(
                "SELECT i.id FROM intents i JOIN tasks t ON t.id = i.task_id
                 WHERE t.title = ?1 OR t.id = ?1",
                task,
            )
        }
        Selection::Intent(intent) => {
            let intent = intent.trim();
            let found: Option<String> = conn
                .query_row("SELECT id FROM intents WHERE id = ?1", [intent], |row| {
                    row.get(0)
                })
                .optional()?;
            match found {
                Some(id) => Ok(HashSet::from([id])),
                None => bail!("NOT_FOUND: intent {intent}"),
            }
        }
    }
}

/// Lifecycle orders for the summary counts; anything else follows in
/// alphabetical order.
const INTENT_ORDER: &[&str] = &[
    "INTENT",
    "CLAIMED",
    "IN_PROGRESS",
    "PROVISIONAL",
    "VALIDATED",
    "ACCEPTED",
    "COMMITTED",
    "DISCARDED",
];
const CHANGESET_ORDER: &[&str] = &[
    "PROVISIONAL",
    "VALIDATED",
    "ACCEPTED",
    "COMMITTED",
    "SUPERSEDED",
];
const SEVERITY_ORDER: &[&str] = &["HIGH", "MEDIUM", "LOW"];

/// "3 (1 HIGH, 2 MEDIUM)", in the given order.
fn counted<'a>(values: impl Iterator<Item = &'a str>, order: &[&str]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut total = 0;
    for value in values {
        *counts.entry(value).or_default() += 1;
        total += 1;
    }
    if total == 0 {
        return "0".to_string();
    }
    let mut parts = Vec::new();
    for known in order {
        if let Some(count) = counts.remove(known) {
            parts.push(format!("{count} {known}"));
        }
    }
    for (value, count) in counts {
        parts.push(format!("{count} {}", single_line(value)));
    }
    format!("{total} ({})", parts.join(", "))
}

struct Renderer<'a> {
    record: &'a Record,
    redact: &'a Redactor,
}

impl Renderer<'_> {
    fn agent_name(&self, agent_id: &str) -> String {
        self.record
            .agents
            .get(agent_id)
            .map(|agent| self.inline(&agent.name))
            .unwrap_or_else(|| code(agent_id))
    }

    fn owner_name(&self, intent_id: &str) -> String {
        match self.record.intent_owner.get(intent_id) {
            Some(agent_id) => self.agent_name(agent_id),
            None => "an unknown agent".to_string(),
        }
    }

    /// Ledger text on one line, made safe for a pull request.
    fn inline(&self, value: &str) -> String {
        escape(&single_line(&self.redact.text(value)))
    }

    /// Ledger text kept as written, as a quotation under a list item.
    fn quote(&self, out: &mut String, indent: &str, value: &str) {
        let value = self.redact.text(value);
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        for line in value.lines() {
            let line = line.trim_end();
            if line.is_empty() {
                out.push_str(&format!("{indent}>\n"));
            } else {
                out.push_str(&format!("{indent}> {}\n", escape(line)));
            }
        }
    }

    /// Ledger text as code, for scopes, files and commands.
    fn code(&self, value: &str) -> String {
        code(&self.redact.text(value))
    }

    /// A scope as code. The key of an `api` scope is a route, never a path on
    /// this machine, so it is shown as declared.
    fn scope(&self, scope: &Scope) -> String {
        let text = scope_text(scope);
        if scope.kind == "api" {
            code(&text)
        } else {
            self.code(&text)
        }
    }

    fn render(&self, selection: &Selection) -> String {
        let mut out = String::new();
        let subject = match selection {
            Selection::Branch(branch) => format!("branch {}", code(branch)),
            Selection::Task(task) => format!("task {}", self.code(task)),
            Selection::Intent(intent) => format!("intent {}", code(intent)),
        };
        out.push_str(&format!("# Foremerge coordination record: {subject}\n\n"));
        out.push_str(
            "Generated by `foremerge export` from the Foremerge ledger. It shows what was \
             declared, what collided with it, how each finding was assessed or settled, the \
             coordination messages about it, what the acceptance gate checked, and the \
             commits recorded. Regenerate it instead of editing it.\n",
        );
        self.summary(&mut out, selection);
        self.intents(&mut out);
        self.findings(&mut out);
        self.other_assessments(&mut out);
        self.messages(&mut out);
        self.changesets(&mut out);
        self.commits(&mut out);
        out
    }

    fn summary(&self, out: &mut String, selection: &Selection) {
        let record = self.record;
        out.push_str("\n## Summary\n\n");
        if record.intents.is_empty() {
            if let Selection::Branch(branch) = selection {
                out.push_str(&format!(
                    "No intent in this ledger belongs to branch {}. An intent belongs to the \
                     branch its agent registered on, and to every branch a ChangeSet for it \
                     was published from.\n\n",
                    code(branch)
                ));
            }
        }
        out.push_str(&format!(
            "- Intents: {}\n",
            counted(
                record.intents.iter().map(|intent| intent.status.as_str()),
                INTENT_ORDER
            )
        ));
        let unsettled = record
            .conflicts
            .iter()
            .filter(|conflict| is_unsettled(&conflict.status))
            .count();
        let findings = counted(
            record
                .conflicts
                .iter()
                .map(|conflict| conflict.severity.as_str()),
            SEVERITY_ORDER,
        );
        if record.conflicts.is_empty() {
            out.push_str(&format!("- Findings: {findings}\n"));
        } else {
            out.push_str(&format!(
                "- Findings: {findings}, {unsettled} not yet settled\n"
            ));
        }
        out.push_str(&format!(
            "- Coordination messages: {}\n",
            record.messages.len()
        ));
        out.push_str(&format!(
            "- ChangeSets: {}\n",
            counted(
                record
                    .changesets
                    .iter()
                    .map(|changeset| changeset.status.as_str()),
                CHANGESET_ORDER
            )
        ));
        out.push_str(&format!("- Recorded commits: {}\n", record.commit_count()));
    }

    fn intents(&self, out: &mut String) {
        out.push_str("\n## Intents\n");
        if self.record.intents.is_empty() {
            out.push_str("\nNone.\n");
        }
        for intent in &self.record.intents {
            out.push_str(&format!(
                "\n### {}: {}\n\n",
                code(&intent.id),
                self.inline(&intent.summary)
            ));
            out.push_str(&format!("- Status: {}\n", single_line(&intent.status)));
            out.push_str(&format!("- Task: {}\n", self.inline(&intent.task)));
            out.push_str(&format!("- Agent: {}\n", self.agent_line(&intent.agent_id)));
            out.push_str(&format!("- Published: {}\n", when(&intent.created_at)));
            if !intent.depends_on.is_empty() {
                let dependencies: Vec<String> =
                    intent.depends_on.iter().map(|id| code(id)).collect();
                out.push_str(&format!("- Depends on: {}\n", dependencies.join(", ")));
            }
            if intent.scopes.is_empty() {
                out.push_str("- Scopes: none declared\n");
            } else {
                out.push_str("- Scopes:\n");
                for claim in &intent.scopes {
                    out.push_str(&format!(
                        "  - {} {}{}\n",
                        self.scope(&claim.scope),
                        claim.operation.as_str(),
                        if claim.inferred { " (inferred)" } else { "" }
                    ));
                }
            }
            if let Some(rationale) = intent.rationale.as_deref() {
                if !rationale.trim().is_empty() {
                    out.push_str("- Rationale:\n");
                    self.quote(out, "  ", rationale);
                }
            }
        }
    }

    fn agent_line(&self, agent_id: &str) -> String {
        match self.record.agents.get(agent_id) {
            Some(agent) => match agent.model.as_deref() {
                Some(model) if !model.trim().is_empty() => {
                    format!(
                        "{} (model {})",
                        self.inline(&agent.name),
                        self.inline(model)
                    )
                }
                _ => self.inline(&agent.name),
            },
            None => code(agent_id),
        }
    }

    /// One party of a finding: its intent, its agent, and whether the intent
    /// is in this record.
    fn party(&self, intent_id: &str) -> String {
        let outside = if self.record.selected.contains(intent_id) {
            ""
        } else {
            ", not in this record"
        };
        format!(
            "{} ({}{outside})",
            code(intent_id),
            self.owner_name(intent_id)
        )
    }

    fn findings(&self, out: &mut String) {
        out.push_str("\n## Findings\n");
        if self.record.conflicts.is_empty() {
            out.push_str("\nNone.\n");
        }
        for conflict in &self.record.conflicts {
            let scope = conflict
                .scope
                .as_ref()
                .map(|scope| format!(" on {}", self.scope(scope)))
                .unwrap_or_default();
            out.push_str(&format!(
                "\n### {}: {} {}{scope}\n\n",
                code(&conflict.id),
                single_line(&conflict.severity),
                single_line(&conflict.kind),
            ));
            out.push_str(&format!("- Status: {}\n", single_line(&conflict.status)));
            match conflict.source.as_deref() {
                Some(source) => {
                    // This record's own intent first.
                    let (first, second) = if !self.record.selected.contains(source)
                        && self.record.selected.contains(&conflict.target)
                    {
                        (conflict.target.as_str(), source)
                    } else {
                        (source, conflict.target.as_str())
                    };
                    out.push_str(&format!(
                        "- Between: {} and {}\n",
                        self.party(first),
                        self.party(second)
                    ));
                }
                None => out.push_str(&format!("- Intent: {}\n", self.party(&conflict.target))),
            }
            out.push_str(&format!("- Detected: {}\n", when(&conflict.detected_at)));
            if !conflict.explanation.trim().is_empty() {
                out.push_str("- Explanation:\n");
                self.quote(out, "  ", &conflict.explanation);
            }
            let pair = conflict
                .source
                .as_deref()
                .map(|source| ordered_pair(source, &conflict.target));
            let assessed: Vec<&AssessmentRow> = self
                .record
                .assessments
                .iter()
                .filter(|assessment| {
                    pair.as_ref()
                        == Some(&ordered_pair(
                            &assessment.intent_id,
                            &assessment.related_intent_id,
                        ))
                })
                .collect();
            if assessed.is_empty() {
                out.push_str("- Assessments: none recorded\n");
            }
            for assessment in assessed {
                out.push_str(&format!(
                    "- Assessed by {} for {}: {}, {} ({})\n",
                    self.agent_name(&assessment.agent_id),
                    code(&assessment.intent_id),
                    single_line(&assessment.verdict),
                    single_line(&assessment.action),
                    when(&assessment.created_at),
                ));
                self.quote(out, "  ", &assessment.rationale);
            }
            self.settlement(out, conflict);
        }
    }

    /// How a finding was settled, from the decision or event that settled it.
    fn settlement(&self, out: &mut String, conflict: &ConflictRow) {
        match conflict.status.as_str() {
            "OPEN" => out.push_str("- Settled: not yet\n"),
            "COORDINATING" => {
                out.push_str("- Settled: not yet; the parties are coordinating\n");
            }
            "RESOLVED" => {
                let decision = self.record.decisions.iter().rev().find(|decision| {
                    decision
                        .provenance
                        .get("conflict_id")
                        .and_then(Value::as_str)
                        == Some(conflict.id.as_str())
                });
                match decision {
                    Some(decision) => {
                        let by = decision
                            .provenance
                            .get("agent_id")
                            .and_then(Value::as_str)
                            .map(|agent_id| format!(" by {}", self.agent_name(agent_id)))
                            .unwrap_or_default();
                        out.push_str(&format!(
                            "- Resolved{by} ({}): {}\n",
                            when(&decision.created_at),
                            self.inline(&decision.title)
                        ));
                        self.quote(out, "  ", &decision.rationale);
                    }
                    None => out.push_str("- Resolved; no decision is on record\n"),
                }
            }
            "OVERRIDDEN" => {
                let parties: Vec<&str> = std::iter::once(conflict.target.as_str())
                    .chain(conflict.source.as_deref())
                    .collect();
                let overrides: Vec<&DecisionRow> = self
                    .record
                    .decisions
                    .iter()
                    .filter(|decision| {
                        decision
                            .provenance
                            .get("explicit_override")
                            .and_then(Value::as_bool)
                            == Some(true)
                            && parties.contains(&decision.intent_id.as_str())
                    })
                    .collect();
                if overrides.is_empty() {
                    out.push_str("- Overridden at acceptance; no decision is on record\n");
                }
                for decision in overrides {
                    let at = decision
                        .changeset_id
                        .as_deref()
                        .map(|id| format!(" of {}", code(id)))
                        .unwrap_or_default();
                    let by = decision
                        .provenance
                        .get("agent_id")
                        .and_then(Value::as_str)
                        .map(|agent_id| format!(" by {}", self.agent_name(agent_id)))
                        .unwrap_or_default();
                    out.push_str(&format!(
                        "- Overridden at acceptance{at}{by} ({}), with the reason:\n",
                        when(&decision.created_at)
                    ));
                    self.quote(out, "  ", &decision.rationale);
                }
            }
            "DISMISSED" => match self.record.dismissals.get(&conflict.id) {
                Some(dismissal) => {
                    let why = match (dismissal.intent_id.as_deref(), dismissal.reason.as_deref()) {
                        (Some(intent), _) => format!("{} was discarded", code(intent)),
                        (None, Some(reason)) => self.inline(reason),
                        (None, None) => "no reason recorded".to_string(),
                    };
                    out.push_str(&format!(
                        "- Dismissed ({}): {why}\n",
                        when(&dismissal.created_at)
                    ));
                }
                None => out.push_str("- Dismissed\n"),
            },
            other => out.push_str(&format!("- Settled: {}\n", single_line(other))),
        }
    }

    fn other_assessments(&self, out: &mut String) {
        out.push_str("\n## Other assessments\n\n");
        let finding_pairs: HashSet<(String, String)> = self
            .record
            .conflicts
            .iter()
            .filter_map(|conflict| {
                conflict
                    .source
                    .as_deref()
                    .map(|source| ordered_pair(source, &conflict.target))
            })
            .collect();
        let others: Vec<&AssessmentRow> = self
            .record
            .assessments
            .iter()
            .filter(|assessment| {
                self.record.selected.contains(&assessment.intent_id)
                    && !finding_pairs.contains(&ordered_pair(
                        &assessment.intent_id,
                        &assessment.related_intent_id,
                    ))
            })
            .collect();
        if others.is_empty() {
            out.push_str("None.\n");
        }
        for assessment in others {
            out.push_str(&format!(
                "- {} for {} about {}: {}, {} ({})\n",
                self.agent_name(&assessment.agent_id),
                code(&assessment.intent_id),
                self.party(&assessment.related_intent_id),
                single_line(&assessment.verdict),
                single_line(&assessment.action),
                when(&assessment.created_at),
            ));
            self.quote(out, "  ", &assessment.rationale);
        }
    }

    fn messages(&self, out: &mut String) {
        out.push_str("\n## Coordination messages\n\n");
        if self.record.messages.is_empty() {
            out.push_str("None.\n");
        }
        for message in &self.record.messages {
            let about: Vec<String> = message
                .conflict_id
                .iter()
                .chain(message.changeset_id.iter())
                .map(|id| code(id))
                .collect();
            out.push_str(&format!(
                "- {}, {} to {}, about {}:\n",
                when(&message.created_at),
                self.agent_name(&message.from),
                self.agent_name(&message.to),
                about.join(" and "),
            ));
            self.quote(out, "  ", &message.message);
        }
    }

    fn changesets(&self, out: &mut String) {
        out.push_str("\n## ChangeSets\n");
        if self.record.changesets.is_empty() {
            out.push_str("\nNone.\n");
        }
        for changeset in &self.record.changesets {
            out.push_str(&format!(
                "\n### {}: {}\n\n",
                code(&changeset.id),
                self.inline(&changeset.summary)
            ));
            out.push_str(&format!("- Status: {}\n", single_line(&changeset.status)));
            out.push_str(&format!("- Intent: {}\n", code(&changeset.intent_id)));
            out.push_str(&format!(
                "- Agent: {}\n",
                self.agent_name(&changeset.agent_id)
            ));
            out.push_str(&format!("- Published: {}\n", when(&changeset.created_at)));
            if let Some(previous) = changeset.supersedes.as_deref() {
                out.push_str(&format!("- Supersedes: {}\n", code(previous)));
            }
            self.list(out, "Files", &changeset.files);
            self.list(out, "Symbols", &changeset.symbols);
            self.list(out, "Contracts", &changeset.contracts);
            self.list(out, "Dependencies", &changeset.dependencies);
            self.candidate(out, changeset);
            self.checks(out, changeset);
            if !changeset.tests.is_empty() {
                out.push_str(
                    "- Tests the agent reported (not evidence for the acceptance gate):\n",
                );
                for test in &changeset.tests {
                    out.push_str(&format!(
                        "  - {}: {}\n",
                        self.code(&test.command),
                        self.inline(&test.status)
                    ));
                }
            }
            if !changeset.decisions.is_empty() {
                out.push_str("- Decisions:\n");
                for decision in &changeset.decisions {
                    out.push_str(&format!("  - {}\n", self.inline(&decision.title)));
                    self.quote(out, "    ", &decision.rationale);
                }
            }
            self.acceptance(out, changeset);
        }
    }

    fn list(&self, out: &mut String, label: &str, values: &[String]) {
        if values.is_empty() {
            return;
        }
        out.push_str(&format!("- {label}:\n"));
        for value in values {
            out.push_str(&format!("  - {}\n", self.code(value)));
        }
    }

    fn candidate(&self, out: &mut String, changeset: &ChangeSetRow) {
        let git = changeset.provenance.get("git").unwrap_or(&Value::Null);
        let text = |key: &str| git.get(key).and_then(Value::as_str);
        let mut line = match text("candidate") {
            Some(candidate) => format!("- Candidate commit: {}", commit(candidate)),
            None => "- Candidate commit: none, the repository had no commit".to_string(),
        };
        if let Some(branch) = text("branch") {
            line.push_str(&format!(" on branch {}", code(branch)));
        }
        if let Some(base) = changeset.base_ref.as_deref().or_else(|| text("base_ref")) {
            line.push_str(&format!(", base {}", commit(base)));
        }
        if git.get("dirty").and_then(Value::as_bool) == Some(true) {
            line.push_str(", published with uncommitted changes");
        }
        out.push_str(&line);
        out.push('\n');
    }

    fn checks(&self, out: &mut String, changeset: &ChangeSetRow) {
        let attempts: Vec<&AttemptRow> = self
            .record
            .attempts
            .iter()
            .filter(|attempt| attempt.changeset_id == changeset.id)
            .collect();
        if attempts.is_empty() {
            out.push_str("- Checks Foremerge ran: none\n");
            return;
        }
        out.push_str("- Checks Foremerge ran:\n");
        for attempt in attempts {
            let exit = attempt
                .exit_code
                .map(|code| format!("exit {code}"))
                .unwrap_or_else(|| "no exit code".to_string());
            let standing = if attempt.authoritative {
                String::new()
            } else {
                match attempt.stale_reason.as_deref() {
                    Some(reason) => {
                        format!("; not counted, the tree changed: {}", self.inline(reason))
                    }
                    None => "; not counted, the tree changed".to_string(),
                }
            };
            out.push_str(&format!(
                "  - {}: {}, {exit}, {} ({}){standing}\n",
                self.code(&attempt.command.join(" ")),
                if attempt.passed { "passed" } else { "failed" },
                duration(attempt.duration_ms),
                when(&attempt.run_at),
            ));
        }
    }

    fn acceptance(&self, out: &mut String, changeset: &ChangeSetRow) {
        match changeset.accepted_commit.as_deref() {
            Some(accepted) => {
                let verification = changeset
                    .verification
                    .as_deref()
                    .map(single_line)
                    .unwrap_or_else(|| "not recorded".to_string());
                out.push_str(&format!(
                    "- Acceptance: {verification}, accepted commit {}\n",
                    commit(accepted)
                ));
                if let Some(reason) = changeset.acceptance_reason.as_deref() {
                    if !reason.trim().is_empty() {
                        out.push_str("  - Reason given for accepting it:\n");
                        self.quote(out, "    ", reason);
                    }
                }
            }
            None => out.push_str("- Acceptance: not accepted\n"),
        }
    }

    fn commits(&self, out: &mut String) {
        out.push_str("\n## Recorded commits\n\n");
        // Integrations and landed closures in the order they were recorded.
        let mut entries: Vec<(&str, String)> = Vec::new();
        for changeset in &self.record.changesets {
            if let Some(integration) = changeset.integration_commit.as_deref() {
                let holds = match changeset.accepted_commit.as_deref() {
                    Some(accepted) if accepted == integration => {
                        ", the accepted commit itself".to_string()
                    }
                    Some(accepted) => format!(
                        ", which holds accepted commit {}{}",
                        commit(accepted),
                        integration_method(&changeset.provenance)
                    ),
                    None => integration_method(&changeset.provenance),
                };
                entries.push((
                    changeset.updated_at.as_str(),
                    format!(
                        "- {} for {}: integration commit {}{holds} ({})\n",
                        code(&changeset.id),
                        code(&changeset.intent_id),
                        commit(integration),
                        when(&changeset.updated_at),
                    ),
                ));
            }
        }
        for landed in &self.record.landed {
            let candidate = landed
                .changeset_id
                .as_deref()
                .map(|id| format!(" with {}", code(id)))
                .unwrap_or_default();
            entries.push((
                landed.created_at.as_str(),
                format!(
                    "- {}{candidate}: closed as landed in {} without acceptance ({})\n",
                    code(&landed.intent_id),
                    commit(&landed.commit),
                    when(&landed.created_at),
                ),
            ));
        }
        entries.sort();
        if entries.is_empty() {
            out.push_str("None.\n");
        }
        for (_, line) in entries {
            out.push_str(&line);
        }
    }
}

fn integration_method(provenance: &Value) -> String {
    let integration = provenance.get("integration").unwrap_or(&Value::Null);
    match integration.get("method").and_then(Value::as_str) {
        Some("ancestor") => ", shown by ancestry".to_string(),
        Some("content") => match integration.get("paths_checked").and_then(Value::as_u64) {
            Some(paths) => format!(", shown by content across {paths} paths"),
            None => ", shown by content".to_string(),
        },
        Some(other) => format!(", shown by {}", single_line(other)),
        None => String::new(),
    }
}

fn scope_text(scope: &Scope) -> String {
    format!("{}:{}", scope.kind, scope.key)
}

/// Collapse every run of whitespace, line breaks included, to one space.
fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// GitHub drops what looks like an HTML tag, so `Option<T>` in a summary
/// would lose its `<T>`. Code spans the text already has are left alone,
/// because inside one an entity is shown as written.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find(['<', '`']) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        if rest.starts_with('<') {
            out.push_str("&lt;");
            rest = &rest[1..];
            continue;
        }
        let fence_len = rest.len() - rest.trim_start_matches('`').len();
        let fence = &rest[..fence_len];
        let after = &rest[fence_len..];
        // A span closes at the next run of exactly as many backticks.
        let mut search = 0;
        let mut close = None;
        while let Some(found) = after[search..].find(fence) {
            let at = search + found;
            let run = after[at..].len() - after[at..].trim_start_matches('`').len();
            let preceded = at > 0 && after.as_bytes()[at - 1] == b'`';
            if run == fence_len && !preceded {
                close = Some(at);
                break;
            }
            search = at + run;
        }
        match close {
            Some(at) => {
                let end = fence_len + at + fence_len;
                out.push_str(&rest[..end]);
                rest = &rest[end..];
            }
            None => {
                out.push_str(fence);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// An inline code span that holds any text, backticks included.
fn code(value: &str) -> String {
    let value = single_line(value);
    if value.is_empty() {
        return "(empty)".to_string();
    }
    let mut longest = 0;
    let mut run = 0;
    for character in value.chars() {
        if character == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(longest + 1);
    let pad = if value.starts_with('`') || value.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{value}{pad}{fence}")
}

/// A commit, abbreviated the way Git abbreviates for people.
fn commit(value: &str) -> String {
    let value = value.trim();
    if value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        code(&value[..12])
    } else {
        code(value)
    }
}

fn when(value: &str) -> String {
    DateTime::parse_from_rfc3339(value)
        .map(|time| {
            time.with_timezone(&Utc)
                .format("%Y-%m-%d %H:%M:%S UTC")
                .to_string()
        })
        .unwrap_or_else(|_| single_line(value))
}

fn duration(milliseconds: i64) -> String {
    if milliseconds < 1000 {
        format!("{milliseconds} ms")
    } else {
        format!("{:.1} s", milliseconds as f64 / 1000.0)
    }
}

/// Text that names a path outside the repository says so instead.
const OUTSIDE: &str = "[path outside the repository]";

/// Keeps absolute paths on this machine out of an export.
///
/// A path under one of the repository's worktrees is shown relative to it. A
/// Windows drive path is withheld, and so is a Unix path of two or more
/// components whose first one is, letter for letter, a directory at the root
/// of this machine (`/Users/...`, `/home/...`, `/tmp/...` and so on). Anything
/// else that starts with a slash, such as the route in `GET /users/:id` or
/// `POST /orders`, is not a local path and is kept.
struct Redactor {
    /// Worktree roots, longest first so a nested root wins.
    roots: Vec<String>,
    /// The names at the root of this machine's filesystem, compared exactly:
    /// a case-insensitive filesystem would otherwise say `/users` exists.
    top_level: BTreeSet<String>,
}

impl Redactor {
    fn new(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut forms = BTreeSet::new();
        for root in roots {
            let canonical = std::fs::canonicalize(&root).ok();
            for form in std::iter::once(root).chain(canonical) {
                let text = form.to_string_lossy();
                let text = text.trim_end_matches(['/', '\\']);
                if !text.is_empty() && is_absolute_text(text) {
                    forms.insert(text.to_string());
                }
            }
        }
        let mut roots: Vec<String> = forms.into_iter().collect();
        roots.sort_by(|left, right| right.len().cmp(&left.len()).then(left.cmp(right)));
        let top_level = std::fs::read_dir("/")
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        Self { roots, top_level }
    }

    fn text(&self, value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut previous: Option<char> = None;
        let mut index = 0;
        while index < value.len() {
            let rest = &value[index..];
            if path_starts(previous, rest) {
                let end = rest
                    .find(|character: char| {
                        character.is_whitespace()
                            || matches!(
                                character,
                                '"' | '\''
                                    | '`'
                                    | '('
                                    | ')'
                                    | '['
                                    | ']'
                                    | '{'
                                    | '}'
                                    | '<'
                                    | '>'
                                    | ','
                                    | ';'
                            )
                    })
                    .unwrap_or(rest.len());
                let token = &rest[..end];
                let trimmed = token.trim_end_matches(['.', ':', '!', '?']);
                out.push_str(&self.path(trimmed));
                out.push_str(&token[trimmed.len()..]);
                previous = token.chars().last();
                index += end;
                continue;
            }
            let character = rest.chars().next().expect("index is inside the string");
            out.push(character);
            previous = Some(character);
            index += character.len_utf8();
        }
        out
    }

    fn path(&self, token: &str) -> String {
        if let Some(relative) = self.relative(token) {
            return relative;
        }
        // The same directory reached another way, such as `/var` for
        // `/private/var` on macOS, is still inside the repository.
        if let Some(relative) = canonical_form(token).and_then(|form| self.relative(&form)) {
            return relative;
        }
        if is_drive_path(token) {
            return OUTSIDE.to_string();
        }
        let components: Vec<&str> = token.split('/').filter(|part| !part.is_empty()).collect();
        if components.len() >= 2 && self.top_level.contains(components[0]) {
            return OUTSIDE.to_string();
        }
        token.to_string()
    }

    /// The token relative to the root it is under, if it is under one.
    fn relative(&self, token: &str) -> Option<String> {
        for root in &self.roots {
            let Some(rest) = token.strip_prefix(root.as_str()) else {
                continue;
            };
            if rest.is_empty() {
                return Some(".".to_string());
            }
            if rest.starts_with(['/', '\\']) {
                let relative = rest.trim_start_matches(['/', '\\']);
                return Some(if relative.is_empty() {
                    ".".to_string()
                } else {
                    relative.to_string()
                });
            }
        }
        None
    }
}

/// The path with its longest existing ancestor resolved, which may not exist
/// itself: a file named in a rationale can have been deleted since.
fn canonical_form(token: &str) -> Option<String> {
    let path = Path::new(token);
    let mut ancestor = path;
    loop {
        if let Ok(resolved) = std::fs::canonicalize(ancestor) {
            let rest = path.strip_prefix(ancestor).ok()?;
            let joined = if rest.as_os_str().is_empty() {
                resolved
            } else {
                resolved.join(rest)
            };
            return Some(joined.to_string_lossy().into_owned());
        }
        ancestor = ancestor.parent()?;
    }
}

fn is_absolute_text(value: &str) -> bool {
    value.starts_with('/') || is_drive_path(value)
}

fn is_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

/// Whether an absolute path begins here: after a boundary, a slash or a drive
/// letter. `https://host/path` is a URL, not a path.
fn path_starts(previous: Option<char>, rest: &str) -> bool {
    let boundary = previous.is_none_or(|character| {
        character.is_whitespace()
            || matches!(
                character,
                '"' | '\'' | '`' | '(' | '[' | '{' | '<' | '=' | ',' | ':'
            )
    });
    if !boundary {
        return false;
    }
    if rest.starts_with('/') {
        return !(previous == Some(':') && rest.starts_with("//"));
    }
    is_drive_path(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor(roots: &[&str]) -> Redactor {
        Redactor::new(roots.iter().map(PathBuf::from))
    }

    #[test]
    fn paths_inside_a_worktree_become_relative_and_others_are_withheld() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let redact = Redactor::new([root.clone()]);
        let inside = format!("edited {}/src/cli.rs.", root.display());
        assert_eq!(redact.text(&inside), "edited src/cli.rs.");
        assert_eq!(redact.text(&root.display().to_string()), ".");
        let sibling = format!("see ({}/other/notes.txt)", temp.path().display());
        assert_eq!(redact.text(&sibling), format!("see ({OUTSIDE})"));
        assert_eq!(redact.text(r"C:\Users\someone\x"), OUTSIDE);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_reached_through_a_symlink_is_still_inside_the_repository() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let redact = Redactor::new([root.canonicalize().unwrap()]);
        let text = format!("see {}/src/deleted.rs", link.display());
        assert_eq!(redact.text(&text), "see src/deleted.rs");
    }

    #[test]
    fn routes_urls_and_relative_paths_are_kept() {
        let redact = redactor(&[]);
        for text in [
            "POST /orders",
            "GET /users/:id/orders",
            "GET /v1/status?x=1",
            "wrote it to /tmp",
            "see https://foremerge.com/docs/protocol",
            "src/cli.rs and ./tests/e2e.rs",
            "a/b",
            "// comment",
        ] {
            assert_eq!(redact.text(text), text, "{text}");
        }
    }

    #[test]
    fn a_nested_worktree_wins_over_its_parent() {
        let redact = redactor(&["/nonexistent-root", "/nonexistent-root/wt"]);
        assert_eq!(redact.text("/nonexistent-root/wt/a.rs"), "a.rs");
        assert_eq!(redact.text("/nonexistent-root/b.rs"), "b.rs");
        assert_eq!(redact.text("file:/nonexistent-root/b.rs"), "file:b.rs");
    }

    #[test]
    fn code_spans_hold_backticks_and_markdown_is_escaped() {
        assert_eq!(code("plain"), "`plain`");
        assert_eq!(code("a`b"), "``a`b``");
        assert_eq!(code("`x`"), "`` `x` ``");
        assert_eq!(code("two\nlines"), "`two lines`");
        assert_eq!(escape("Option<T>"), "Option&lt;T>");
        assert_eq!(
            escape("use `Option<T>` or Vec<u8>"),
            "use `Option<T>` or Vec&lt;u8>"
        );
        assert_eq!(escape("a ` b <c>"), "a ` b &lt;c>");
        assert_eq!(escape("``a`b`` <x>"), "``a`b`` &lt;x>");
        assert_eq!(escape("``a` <x>"), "``a` &lt;x>");
        assert_eq!(
            commit("0123456789abcdef0123456789abcdef01234567"),
            "`0123456789ab`"
        );
        assert_eq!(commit("HEAD"), "`HEAD`");
    }

    #[test]
    fn counts_follow_the_lifecycle_and_then_the_alphabet() {
        assert_eq!(counted(std::iter::empty(), INTENT_ORDER), "0");
        assert_eq!(
            counted(
                ["COMMITTED", "WAITING", "INTENT", "COMMITTED"].into_iter(),
                INTENT_ORDER
            ),
            "4 (1 INTENT, 2 COMMITTED, 1 WAITING)"
        );
    }

    #[test]
    fn times_and_durations_read_the_same_everywhere() {
        assert_eq!(
            when("2026-12-05T16:16:12.914920+00:00"),
            "2026-12-05 16:16:12 UTC"
        );
        assert_eq!(when("not a time"), "not a time");
        assert_eq!(duration(250), "250 ms");
        assert_eq!(duration(12_345), "12.3 s");
    }

    #[test]
    fn branch_selection_accepts_a_full_ref() {
        assert_eq!(
            Selection::branch("refs/heads/idea/views"),
            Selection::Branch("idea/views".to_string())
        );
    }
}
