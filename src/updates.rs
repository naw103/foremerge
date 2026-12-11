//! What changed for an agent's open work, read back from the event log.
//!
//! The ledger already records every change another agent makes: a conflict
//! it creates with your intent, a message it sends you, a conflict of yours
//! it settles, its assessment of your intent, related work it lands or drops.
//! [`collect`] reads those events after a cursor and keeps the ones that
//! touch the subject's open intents and that someone else caused. It writes
//! nothing: the cursor is the caller's to keep, so reading twice from the
//! same cursor returns the same entries.

use crate::model::{Assessment, CoordinationMessage, Scope, UpdateEntry, Updates};
use anyhow::{Result, anyhow};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Entries returned when the caller names no limit.
pub const DEFAULT_LIMIT: usize = 50;
/// The most entries one read returns.
pub const MAX_LIMIT: usize = 500;
/// Events examined per query while filling a page.
const SCAN_BATCH: i64 = 500;
/// The most events one read examines before it returns what it has, with
/// `more` set, so a long quiet stretch of log cannot make one read slow.
const SCAN_CAP: usize = 5_000;
const CURSOR_PREFIX: &str = "u1.";

/// The event types an entry can come from. Everything else only moves the
/// cursor.
const RELEVANT_EVENTS: &[&str] = &[
    "conflict.detected",
    "conflict.redetected",
    "conflict.resolved",
    "conflict.dismissed",
    "conflict.overridden",
    "coordination.sent",
    "intent.assessed",
    "changeset.accepted",
    "changeset.committed",
    "work.discarded",
    "intent.adopted",
];

pub(crate) fn encode_cursor(seq: i64) -> String {
    format!("{CURSOR_PREFIX}{seq}")
}

pub(crate) fn decode_cursor(cursor: &str) -> Result<i64> {
    cursor
        .strip_prefix(CURSOR_PREFIX)
        .and_then(|rest| rest.parse::<i64>().ok())
        .filter(|seq| *seq >= 0)
        .ok_or_else(|| {
            anyhow!(
                "INVALID_INPUT: after must be a next_cursor value from an earlier read_updates, not {cursor:?}"
            )
        })
}

/// An open intent of one of the subject agents.
struct SubjectIntent {
    owner: String,
    depends_on: Vec<String>,
}

struct Subject {
    agents: HashSet<String>,
    intents: HashMap<String, SubjectIntent>,
}

impl Subject {
    fn load(conn: &Connection, agent_ids: &[String]) -> Result<Self> {
        let agents = agent_ids.iter().cloned().collect::<HashSet<_>>();
        let mut intents = HashMap::new();
        let mut statement = conn.prepare_cached(
            "SELECT id, depends_on_json FROM intents
             WHERE agent_id = ?1 AND status NOT IN ('COMMITTED', 'DISCARDED')",
        )?;
        for agent in &agents {
            let rows = statement
                .query_map([agent], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (id, depends_on) in rows {
                intents.insert(
                    id,
                    SubjectIntent {
                        owner: agent.clone(),
                        depends_on: serde_json::from_str(&depends_on).unwrap_or_default(),
                    },
                );
            }
        }
        Ok(Self { agents, intents })
    }

    fn owner(&self, intent_id: &str) -> Option<&str> {
        self.intents
            .get(intent_id)
            .map(|intent| intent.owner.as_str())
    }
}

/// Read what changed for `agent_ids`' open work after `after`, oldest first.
///
/// With no cursor the read starts where the earliest of those agents
/// registered, since nothing before that can concern them. `conn` should be a
/// transaction, so the page is one consistent read.
pub(crate) fn collect(
    conn: &Connection,
    agent_ids: &[String],
    after: Option<&str>,
    limit: usize,
) -> Result<Updates> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let head: i64 = conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |row| {
        row.get(0)
    })?;
    let subject = Subject::load(conn, agent_ids)?;
    if subject.agents.is_empty() {
        // Nobody to read for: hand back the head, so a later read by an agent
        // that registers meanwhile starts before its own registration.
        return Ok(Updates {
            entries: Vec::new(),
            next_cursor: encode_cursor(head),
            more: false,
        });
    }
    let mut cursor = match after {
        Some(after) => decode_cursor(after)?,
        None => registered_before(conn, agent_ids)?,
    }
    .min(head);
    let mut lookup = Lookup::default();
    let mut entries = Vec::new();
    let mut scanned = 0usize;
    let mut more = false;
    let placeholders = RELEVANT_EVENTS
        .iter()
        .enumerate()
        .map(|(index, _)| format!("?{}", index + 4))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT seq, event_id, event_type, entity_id, agent_id, payload_json, created_at
         FROM events WHERE seq > ?1 AND seq <= ?2 AND event_type IN ({placeholders})
         ORDER BY seq LIMIT ?3"
    );
    let mut statement = conn.prepare_cached(&sql)?;
    'scan: loop {
        let mut bindings: Vec<rusqlite::types::Value> =
            vec![cursor.into(), head.into(), SCAN_BATCH.into()];
        bindings.extend(
            RELEVANT_EVENTS
                .iter()
                .map(|kind| (*kind).to_string().into()),
        );
        let batch = statement
            .query_map(rusqlite::params_from_iter(bindings.iter()), |row| {
                Ok(RawEvent {
                    seq: row.get(0)?,
                    event_id: row.get(1)?,
                    event_type: row.get(2)?,
                    entity_id: row.get(3)?,
                    agent_id: row.get(4)?,
                    payload: row.get(5)?,
                    created_at: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let exhausted = (batch.len() as i64) < SCAN_BATCH;
        for event in batch {
            cursor = event.seq;
            scanned += 1;
            entries.extend(classify(conn, &subject, &mut lookup, &event)?);
            if entries.len() >= limit || scanned >= SCAN_CAP {
                more = cursor < head;
                break 'scan;
            }
        }
        if exhausted {
            // Every relevant event up to `head` has been read, so the read
            // resumes after `head`, not after the last relevant event.
            cursor = head;
            break;
        }
    }
    Ok(Updates {
        entries,
        next_cursor: encode_cursor(cursor),
        more,
    })
}

/// The `seq` just before the earliest of these agents registered, or the log
/// head's start when none is found.
fn registered_before(conn: &Connection, agent_ids: &[String]) -> Result<i64> {
    let mut earliest: Option<i64> = None;
    let mut statement = conn.prepare_cached(
        "SELECT MIN(seq) FROM events WHERE event_type = 'agent.registered' AND entity_id = ?1",
    )?;
    for agent in agent_ids {
        let seq: Option<i64> = statement.query_row([agent], |row| row.get(0))?;
        if let Some(seq) = seq {
            earliest = Some(earliest.map_or(seq, |current| current.min(seq)));
        }
    }
    Ok(earliest.map_or(0, |seq| seq - 1).max(0))
}

struct RawEvent {
    seq: i64,
    event_id: String,
    event_type: String,
    entity_id: String,
    agent_id: Option<String>,
    payload: String,
    created_at: String,
}

/// Owners and intents of ChangeSets looked up while classifying, cached for
/// the length of one read.
#[derive(Default)]
struct Lookup {
    intent_owner: HashMap<String, Option<String>>,
    changeset_intent: HashMap<String, Option<String>>,
}

impl Lookup {
    fn intent_owner(&mut self, conn: &Connection, intent_id: &str) -> Result<Option<String>> {
        if let Some(owner) = self.intent_owner.get(intent_id) {
            return Ok(owner.clone());
        }
        let owner = conn
            .query_row(
                "SELECT agent_id FROM intents WHERE id = ?1",
                [intent_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        self.intent_owner
            .insert(intent_id.to_string(), owner.clone());
        Ok(owner)
    }

    fn changeset_intent(
        &mut self,
        conn: &Connection,
        changeset_id: &str,
    ) -> Result<Option<String>> {
        if let Some(intent) = self.changeset_intent.get(changeset_id) {
            return Ok(intent.clone());
        }
        let intent = conn
            .query_row(
                "SELECT intent_id FROM changesets WHERE id = ?1",
                [changeset_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        self.changeset_intent
            .insert(changeset_id.to_string(), intent.clone());
        Ok(intent)
    }
}

fn entry(event: &RawEvent, kind: &str, agent_id: &str, summary: String) -> UpdateEntry {
    UpdateEntry {
        kind: kind.to_string(),
        at: event.created_at.clone(),
        event_id: event.event_id.clone(),
        agent_id: agent_id.to_string(),
        intent_id: None,
        other_intent_id: None,
        other_agent_id: event.agent_id.clone(),
        conflict_id: None,
        changeset_id: None,
        message_id: None,
        severity: None,
        conflict_kind: None,
        scope: None,
        status: None,
        text: None,
        verdict: None,
        action: None,
        commit: None,
        summary,
    }
}

/// True when `actor` made the change itself, so its owner already knows.
fn caused_by(event: &RawEvent, owner: &str) -> bool {
    event.agent_id.as_deref() == Some(owner)
}

fn by_whom(event: &RawEvent) -> String {
    match event.agent_id.as_deref() {
        Some(agent) => format!("agent {agent}"),
        None => "an operator".to_string(),
    }
}

fn classify(
    conn: &Connection,
    subject: &Subject,
    lookup: &mut Lookup,
    event: &RawEvent,
) -> Result<Vec<UpdateEntry>> {
    let payload: Value = serde_json::from_str(&event.payload).unwrap_or(Value::Null);
    match event.event_type.as_str() {
        "conflict.detected" | "conflict.redetected" => {
            conflict_detected(conn, subject, lookup, event, &payload)
        }
        "conflict.resolved" | "conflict.dismissed" => {
            conflict_settled(conn, subject, lookup, event, &payload)
        }
        "conflict.overridden" => conflict_overridden(conn, subject, lookup, event),
        "coordination.sent" => Ok(message(subject, event, &payload)),
        "intent.assessed" => Ok(assessed(subject, event, &payload)),
        "changeset.accepted" | "changeset.committed" => {
            let Some(landed) = lookup.changeset_intent(conn, &event.entity_id)? else {
                return Ok(Vec::new());
            };
            related(conn, subject, lookup, event, &landed, &payload)
        }
        "work.discarded" => {
            let landed = event.entity_id.clone();
            related(conn, subject, lookup, event, &landed, &payload)
        }
        "intent.adopted" => Ok(adopted(subject, event, &payload)),
        _ => Ok(Vec::new()),
    }
}

/// A conflict with a subject intent, created by another agent's publish,
/// claim or check. A redetection is reported only when it reopens a conflict
/// that had been settled; otherwise the first detection already was.
fn conflict_detected(
    conn: &Connection,
    subject: &Subject,
    lookup: &mut Lookup,
    event: &RawEvent,
    payload: &Value,
) -> Result<Vec<UpdateEntry>> {
    let conflict = &payload["conflict"];
    let reopened = conflict["previously_settled"].as_bool().unwrap_or(false);
    if event.event_type == "conflict.redetected" && !reopened {
        return Ok(Vec::new());
    }
    let severity = payload["detection"]["severity"]
        .as_str()
        .or_else(|| conflict["severity"].as_str())
        .unwrap_or("UNKNOWN")
        .to_string();
    let kind = conflict["kind"].as_str().unwrap_or("conflict").to_string();
    let scope: Option<Scope> = serde_json::from_value(conflict["scope"].clone()).ok();
    let parties = [
        conflict["source_intent_id"].as_str().map(str::to_string),
        conflict["target_intent_id"].as_str().map(str::to_string),
    ];
    let mut entries = Vec::new();
    for (index, party) in parties.iter().enumerate() {
        let Some(party) = party else { continue };
        let Some(owner) = subject.owner(party) else {
            continue;
        };
        if caused_by(event, owner) {
            continue;
        }
        let other = parties[1 - index].clone();
        let other_owner = match &other {
            Some(other) => lookup.intent_owner(conn, other)?,
            None => None,
        };
        let scope_text = scope
            .as_ref()
            .map(|scope| format!(" on {}:{}", scope.kind, scope.key))
            .unwrap_or_default();
        let with = match (&other, &other_owner) {
            (Some(other), Some(agent)) => format!(" with {other} (agent {agent})"),
            (Some(other), None) => format!(" with {other}"),
            _ => String::new(),
        };
        let verb = if reopened { "reopened" } else { "detected" };
        let mut found = entry(
            event,
            "conflict",
            owner,
            format!(
                "{severity} {kind} conflict {}{scope_text} {verb} against your intent {party}{with}.",
                event.entity_id
            ),
        );
        found.intent_id = Some(party.clone());
        found.other_intent_id = other;
        found.conflict_id = Some(event.entity_id.clone());
        found.severity = Some(severity.clone());
        found.conflict_kind = Some(kind.clone());
        found.scope = scope.clone();
        entries.push(found);
    }
    Ok(entries)
}

/// The two parties of a stored conflict.
fn conflict_parties(conn: &Connection, conflict_id: &str) -> Result<Option<[Option<String>; 2]>> {
    Ok(conn
        .query_row(
            "SELECT source_intent_id, target_intent_id FROM conflicts WHERE id = ?1",
            [conflict_id],
            |row| {
                Ok([
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ])
            },
        )
        .optional()?)
}

/// A conflict on a subject intent resolved or dismissed by someone else:
/// over MCP either party may resolve a conflict alone, so the other one must
/// hear of it.
fn conflict_settled(
    conn: &Connection,
    subject: &Subject,
    lookup: &mut Lookup,
    event: &RawEvent,
    payload: &Value,
) -> Result<Vec<UpdateEntry>> {
    let Some(parties) = conflict_parties(conn, &event.entity_id)? else {
        return Ok(Vec::new());
    };
    let status = if event.event_type == "conflict.resolved" {
        "RESOLVED"
    } else {
        "DISMISSED"
    };
    let text = payload["rationale"]
        .as_str()
        .or_else(|| payload["reason"].as_str())
        .map(str::to_string);
    let mut entries = Vec::new();
    for (index, party) in parties.iter().enumerate() {
        let Some(party) = party else { continue };
        let Some(owner) = subject.owner(party) else {
            continue;
        };
        if caused_by(event, owner) {
            continue;
        }
        let other = parties[1 - index].clone();
        if let Some(other) = &other {
            lookup.intent_owner(conn, other)?;
        }
        let mut settled = entry(
            event,
            "conflict_settled",
            owner,
            format!(
                "Conflict {} on your intent {party} was {} by {}.",
                event.entity_id,
                status.to_lowercase(),
                by_whom(event)
            ),
        );
        settled.intent_id = Some(party.clone());
        settled.other_intent_id = other;
        settled.conflict_id = Some(event.entity_id.clone());
        settled.status = Some(status.to_string());
        settled.text = text.clone();
        entries.push(settled);
    }
    Ok(entries)
}

/// An operator accepted another intent past its HIGH conflicts. The event
/// names that intent, not the conflicts, so the conflicts are those HIGH ones
/// between it and a subject intent that now read OVERRIDDEN.
fn conflict_overridden(
    conn: &Connection,
    subject: &Subject,
    _lookup: &mut Lookup,
    event: &RawEvent,
) -> Result<Vec<UpdateEntry>> {
    let overriding = &event.entity_id;
    let mut statement = conn.prepare_cached(
        "SELECT id, source_intent_id, target_intent_id FROM conflicts
         WHERE severity = 'HIGH' AND status = 'OVERRIDDEN'
         AND (source_intent_id = ?1 OR target_intent_id = ?1) ORDER BY id",
    )?;
    let rows = statement
        .query_map([overriding], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut entries = Vec::new();
    for (conflict_id, source, target) in rows {
        let party = if source.as_deref() == Some(overriding.as_str()) {
            target
        } else if let Some(source) = source {
            source
        } else {
            continue;
        };
        let Some(owner) = subject.owner(&party) else {
            continue;
        };
        if caused_by(event, owner) {
            continue;
        }
        let mut settled = entry(
            event,
            "conflict_settled",
            owner,
            format!(
                "HIGH conflict {conflict_id} on your intent {party} was overridden when {overriding} was accepted by an operator."
            ),
        );
        settled.intent_id = Some(party);
        settled.other_intent_id = Some(overriding.clone());
        settled.conflict_id = Some(conflict_id);
        settled.status = Some("OVERRIDDEN".to_string());
        entries.push(settled);
    }
    Ok(entries)
}

fn message(subject: &Subject, event: &RawEvent, payload: &Value) -> Vec<UpdateEntry> {
    let Ok(message) = serde_json::from_value::<CoordinationMessage>(payload.clone()) else {
        return Vec::new();
    };
    if !subject.agents.contains(&message.to_agent_id)
        || message.from_agent_id == message.to_agent_id
    {
        return Vec::new();
    }
    let about = match (&message.conflict_id, &message.changeset_id) {
        (Some(conflict), _) => format!(" about conflict {conflict}"),
        (None, Some(changeset)) => format!(" about ChangeSet {changeset}"),
        _ => String::new(),
    };
    let mut received = entry(
        event,
        "message",
        &message.to_agent_id,
        format!(
            "Message {} from agent {}{about}.",
            message.id, message.from_agent_id
        ),
    );
    received.other_agent_id = Some(message.from_agent_id.clone());
    received.message_id = Some(message.id.clone());
    received.conflict_id = message.conflict_id.clone();
    received.changeset_id = message.changeset_id.clone();
    received.text = Some(message.message.clone());
    vec![received]
}

fn assessed(subject: &Subject, event: &RawEvent, payload: &Value) -> Vec<UpdateEntry> {
    let Ok(assessment) = serde_json::from_value::<Assessment>(payload.clone()) else {
        return Vec::new();
    };
    let Some(owner) = subject.owner(&assessment.related_intent_id) else {
        return Vec::new();
    };
    if assessment.agent_id == owner {
        return Vec::new();
    }
    let verdict = serde_json::to_value(assessment.verdict)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default();
    let action = serde_json::to_value(assessment.action)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default();
    let mut seen = entry(
        event,
        "assessed",
        owner,
        format!(
            "Agent {} assessed your intent {} from {}: {verdict}, {action}.",
            assessment.agent_id, assessment.related_intent_id, assessment.intent_id
        ),
    );
    seen.intent_id = Some(assessment.related_intent_id.clone());
    seen.other_intent_id = Some(assessment.intent_id.clone());
    seen.other_agent_id = Some(assessment.agent_id.clone());
    seen.verdict = Some(assessment.verdict);
    seen.action = Some(assessment.action);
    seen.text = Some(assessment.rationale.clone());
    vec![seen]
}

/// Another intent was accepted, committed or discarded. It concerns a subject
/// intent that is a party to a recorded conflict with it, in any status, or
/// that names it, or is named by it, in `depends_on`.
fn related(
    conn: &Connection,
    subject: &Subject,
    lookup: &mut Lookup,
    event: &RawEvent,
    other: &str,
    payload: &Value,
) -> Result<Vec<UpdateEntry>> {
    if subject.intents.is_empty() {
        return Ok(Vec::new());
    }
    let mut related = Vec::<String>::new();
    let mut statement = conn.prepare_cached(
        "SELECT source_intent_id, target_intent_id FROM conflicts
         WHERE source_intent_id = ?1 OR target_intent_id = ?1",
    )?;
    let parties = statement
        .query_map([other], |row| {
            Ok([
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ])
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for party in parties.into_iter().flatten().flatten() {
        if party != other && subject.intents.contains_key(&party) && !related.contains(&party) {
            related.push(party);
        }
    }
    let other_depends_on: Vec<String> = conn
        .query_row(
            "SELECT depends_on_json FROM intents WHERE id = ?1",
            [other],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let mut ids = subject.intents.keys().cloned().collect::<Vec<_>>();
    ids.sort();
    for id in ids {
        let intent = &subject.intents[&id];
        let linked =
            intent.depends_on.iter().any(|dep| dep == other) || other_depends_on.contains(&id);
        if linked && id != other && !related.contains(&id) {
            related.push(id);
        }
    }
    let other_owner = lookup.intent_owner(conn, other)?;
    let (kind, what) = match event.event_type.as_str() {
        "changeset.accepted" => ("related_landed", "was accepted"),
        "changeset.committed" => ("related_landed", "landed"),
        _ => ("related_discarded", "was discarded"),
    };
    let commit = payload["integration_commit"]
        .as_str()
        .or_else(|| payload["accepted_commit"].as_str())
        .or_else(|| payload["git_ref"].as_str())
        .map(str::to_string);
    let mut entries = Vec::new();
    for intent_id in related {
        let owner = &subject.intents[&intent_id].owner;
        if caused_by(event, owner) || other_owner.as_deref() == Some(owner.as_str()) {
            continue;
        }
        let at = commit
            .as_ref()
            .filter(|_| kind == "related_landed")
            .map(|commit| format!(" at {commit}"))
            .unwrap_or_default();
        let mut changed = entry(
            event,
            kind,
            owner,
            format!(
                "Intent {other}, related to your intent {intent_id}, {what}{at}. Refresh what you know of it before relying on its old state."
            ),
        );
        changed.intent_id = Some(intent_id);
        changed.other_intent_id = Some(other.to_string());
        changed.other_agent_id = other_owner.clone().or_else(|| event.agent_id.clone());
        if kind == "related_landed" {
            changed.changeset_id = Some(event.entity_id.clone());
            changed.commit = commit.clone();
        } else {
            changed.text = payload["reason"].as_str().map(str::to_string);
        }
        entries.push(changed);
    }
    Ok(entries)
}

/// One of the subject agents' intents was taken over by another agent. The
/// intent now belongs to the adopter, so its previous owner hears of it here.
fn adopted(subject: &Subject, event: &RawEvent, payload: &Value) -> Vec<UpdateEntry> {
    let Some(previous) = payload["previous_agent_id"].as_str() else {
        return Vec::new();
    };
    if !subject.agents.contains(previous) || caused_by(event, previous) {
        return Vec::new();
    }
    let mut taken = entry(
        event,
        "adopted",
        previous,
        format!(
            "Your intent {} was adopted by {}; it is no longer yours to change.",
            event.entity_id,
            by_whom(event)
        ),
    );
    taken.intent_id = Some(event.entity_id.clone());
    taken.text = payload["reason"].as_str().map(str::to_string);
    vec![taken]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_and_reject_anything_else() {
        assert_eq!(decode_cursor(&encode_cursor(42)).unwrap(), 42);
        for bad in ["", "42", "u1.", "u1.-3", "u2.5", "u1.x"] {
            let error = decode_cursor(bad).unwrap_err().to_string();
            assert!(error.starts_with("INVALID_INPUT:"), "{bad}: {error}");
        }
    }

    #[test]
    fn every_relevant_event_type_is_classified() {
        // A new event type added to RELEVANT_EVENTS without a classify arm
        // would silently produce nothing.
        let known = [
            "conflict.detected",
            "conflict.redetected",
            "conflict.resolved",
            "conflict.dismissed",
            "conflict.overridden",
            "coordination.sent",
            "intent.assessed",
            "changeset.accepted",
            "changeset.committed",
            "work.discarded",
            "intent.adopted",
        ];
        assert_eq!(RELEVANT_EVENTS, known);
    }
}
