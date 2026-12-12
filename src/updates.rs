//! What changed for an agent's open work, read back from the event log.
//!
//! The ledger already records every change another agent makes: a conflict
//! it creates with your intent, a message it sends you, a conflict of yours
//! it settles, its assessment of your intent, related work it lands or drops.
//! [`collect`] reads those events after a cursor and keeps the ones that
//! touch the subject's open intents and that someone else caused. It writes
//! nothing: the cursor is the caller's to keep, so reading twice from the
//! same cursor returns the same entries.

use crate::conflict;
use crate::model::{Assessment, CoordinationMessage, Scope, ScopeClaim, UpdateEntry, Updates};
use anyhow::{Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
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

/// How far one set of agents has been read for in one ledger's event log.
///
/// The cursor text carries a tag made from the id of the event it stopped at
/// and the agents it was read for, as well as that event's number. Numbers
/// start again in every ledger and every agent has its own updates, so a
/// number alone would pass for a position in another repository's ledger, in
/// one that was reset or restored, or for another agent, and the reader would
/// silently miss what came before it there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Position {
    /// Every entry of every event up to this one has been returned, unless
    /// `within` says where in it the read stopped. Zero is the start of the
    /// log.
    seq: i64,
    tag: String,
    /// Set when the read stopped inside event `seq`: its entries up to this
    /// key have been returned, and the rest have not.
    within: Option<String>,
}

impl Position {
    /// The position after the last event numbered `seq` or lower, or the start
    /// of the log.
    fn after(conn: &Connection, agents: &[String], seq: i64) -> Result<Self> {
        let seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE seq <= ?1",
            [seq],
            |row| row.get(0),
        )?;
        Ok(Self {
            seq,
            tag: position_tag(conn, agents, seq)?
                .ok_or_else(|| anyhow!("event {seq} disappeared while it was read"))?,
            within: None,
        })
    }

    /// Whether this position was taken in the ledger `conn` reads, for these
    /// agents.
    fn belongs_to(&self, conn: &Connection, agents: &[String]) -> Result<bool> {
        Ok(position_tag(conn, agents, self.seq)?.as_ref() == Some(&self.tag))
    }

    pub(crate) fn encode(&self) -> String {
        let (seq, tag) = (self.seq, &self.tag);
        match &self.within {
            Some(key) => format!("{CURSOR_PREFIX}{seq}.{tag}.{key}"),
            None => format!("{CURSOR_PREFIX}{seq}.{tag}"),
        }
    }

    pub(crate) fn decode(cursor: &str) -> Result<Self> {
        let parse = || {
            let mut parts = cursor.strip_prefix(CURSOR_PREFIX)?.splitn(3, '.');
            let seq = parts.next()?.parse::<i64>().ok().filter(|seq| *seq >= 0)?;
            let tag = parts.next().filter(|tag| !tag.is_empty())?;
            let within = parts.next();
            if within.is_some_and(str::is_empty) {
                return None;
            }
            Some(Self {
                seq,
                tag: tag.to_string(),
                within: within.map(str::to_string),
            })
        };
        parse().ok_or_else(|| {
            anyhow!(
                "INVALID_INPUT: after must be a next_cursor value from an earlier read_updates, not {cursor:?}"
            )
        })
    }

    /// Orders positions in one ledger: a read that stopped inside an event is
    /// before the one that finished it.
    pub(crate) fn is_past(&self, other: &Self) -> bool {
        let rank = |position: &Self| {
            (
                position.seq,
                position.within.is_none(),
                position.within.clone().unwrap_or_default(),
            )
        };
        rank(self) > rank(other)
    }
}

/// The tag of the position after event `seq` for these agents, or None when
/// the ledger has no such event.
fn position_tag(conn: &Connection, agents: &[String], seq: i64) -> Result<Option<String>> {
    let event_id = if seq == 0 {
        String::new()
    } else {
        let found: Option<String> = conn
            .query_row("SELECT event_id FROM events WHERE seq = ?1", [seq], |row| {
                row.get(0)
            })
            .optional()?;
        match found {
            Some(event_id) => event_id,
            None => return Ok(None),
        }
    };
    let mut agents = agents.iter().map(String::as_str).collect::<Vec<_>>();
    agents.sort_unstable();
    agents.dedup();
    let digest = Sha256::digest(format!("{event_id}\n{}", agents.join(",")));
    let mut tag = format!("{digest:x}");
    tag.truncate(12);
    Ok(Some(tag))
}

/// Whether `cursor` can be read on from in the ledger `conn` reads, for these
/// agents. False for text that is no cursor, and for one taken elsewhere.
pub(crate) fn cursor_fits(conn: &Connection, agents: &[String], cursor: &str) -> bool {
    Position::decode(cursor)
        .is_ok_and(|position| position.belongs_to(conn, agents).unwrap_or(false))
}

/// What orders the entries of one event, and what a cursor that stopped
/// inside the event names. An event yields at most one entry per intent and
/// conflict.
fn entry_key(entry: &UpdateEntry) -> String {
    format!(
        "{}:{}",
        entry.intent_id.as_deref().unwrap_or_default(),
        entry.conflict_id.as_deref().unwrap_or_default()
    )
}

/// An open intent of one of the subject agents.
struct SubjectIntent {
    owner: String,
    scopes: Vec<ScopeClaim>,
    depends_on: Vec<String>,
    /// The event that published it. What happened before that was already
    /// there to be read when it was planned.
    published_at: i64,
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
            "SELECT id, scopes_json, depends_on_json,
                    COALESCE((SELECT MIN(seq) FROM events
                              WHERE entity_type = 'Intent' AND entity_id = intents.id), 0)
             FROM intents
             WHERE agent_id = ?1 AND status NOT IN ('COMMITTED', 'DISCARDED')",
        )?;
        for agent in &agents {
            let rows = statement
                .query_map([agent], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (id, scopes, depends_on, published_at) in rows {
                intents.insert(
                    id,
                    SubjectIntent {
                        owner: agent.clone(),
                        scopes: serde_json::from_str(&scopes).unwrap_or_default(),
                        depends_on: serde_json::from_str(&depends_on).unwrap_or_default(),
                        published_at,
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
            next_cursor: Position::after(conn, agent_ids, head)?.encode(),
            more: false,
        });
    }
    let start = match after {
        Some(after) => {
            let position = Position::decode(after)?;
            if !position.belongs_to(conn, agent_ids)? {
                bail!(
                    "INVALID_INPUT: after is not a position in this ledger for this agent: it was issued for another agent or repository, or this ledger was reset or restored since. Read again without after to start from the agent's registration"
                );
            }
            position
        }
        None => Position::after(conn, agent_ids, registered_before(conn, agent_ids)?)?,
    };
    // A read that stopped inside an event reads that event again, for the
    // entries it had no room for.
    let mut cursor = if start.within.is_some() {
        start.seq - 1
    } else {
        start.seq
    };
    let mut within = None;
    let mut lookup = Lookup::default();
    let mut entries: Vec<UpdateEntry> = Vec::new();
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
            scanned += 1;
            let mut found = classify(conn, &subject, &mut lookup, &event)?;
            found.sort_by_key(entry_key);
            if event.seq == start.seq {
                if let Some(returned) = &start.within {
                    found.retain(|entry| entry_key(entry) > *returned);
                }
            }
            // One event can concern many intents, so a page may end inside
            // one: the rest of its entries start the next page.
            let room = limit - entries.len();
            cursor = event.seq;
            if found.len() > room {
                found.truncate(room);
                within = found.last().map(entry_key);
                entries.extend(found);
                more = true;
                break 'scan;
            }
            entries.extend(found);
            if entries.len() == limit || scanned >= SCAN_CAP {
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
    let mut next = Position::after(conn, agent_ids, cursor.max(start.seq))?;
    next.within = within;
    Ok(Updates {
        entries,
        next_cursor: next.encode(),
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
    other_intents: HashMap<String, Option<OtherIntent>>,
    intent_owner: HashMap<String, Option<String>>,
    changeset_intent: HashMap<String, Option<String>>,
}

/// What another intent's landing or discard is compared on.
#[derive(Clone)]
struct OtherIntent {
    owner: String,
    scopes: Vec<ScopeClaim>,
    depends_on: Vec<String>,
}

impl Lookup {
    fn other_intent(&mut self, conn: &Connection, intent_id: &str) -> Result<Option<OtherIntent>> {
        if let Some(found) = self.other_intents.get(intent_id) {
            return Ok(found.clone());
        }
        let found = conn
            .query_row(
                "SELECT agent_id, scopes_json, depends_on_json FROM intents WHERE id = ?1",
                [intent_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?
            .map(|(owner, scopes, depends_on)| OtherIntent {
                owner,
                scopes: serde_json::from_str(&scopes).unwrap_or_default(),
                depends_on: serde_json::from_str(&depends_on).unwrap_or_default(),
            });
        self.other_intents
            .insert(intent_id.to_string(), found.clone());
        Ok(found)
    }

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

/// Why a detection is worth reporting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Detection {
    First,
    /// Seen again after it was settled, for the first time since. The decision
    /// that settled it still stands: detection never reopens a conflict.
    AfterSettlement,
    /// An open conflict seen as HIGH for the first time.
    RoseToHigh,
}

/// What a detection tells a reader who has read every earlier event, or None
/// when it only repeats what one of them said.
fn detection_news(
    conn: &Connection,
    event: &RawEvent,
    settled: bool,
    severity: &str,
) -> Result<Option<Detection>> {
    if event.event_type == "conflict.detected" {
        return Ok(Some(Detection::First));
    }
    if settled {
        // Claims renew and plans are published again, and each repeats the
        // detection, so only the first one after the decision is news.
        let repeated: bool = conn
            .prepare_cached(
                "SELECT EXISTS(
                     SELECT 1 FROM events
                     WHERE entity_type = 'Conflict' AND entity_id = ?1 AND seq < ?2
                     AND event_type = 'conflict.redetected'
                     AND json_extract(payload_json, '$.conflict.previously_settled') = 1
                     AND seq > COALESCE((
                         SELECT MAX(seq) FROM events
                         WHERE entity_type = 'Conflict' AND entity_id = ?1 AND seq < ?2
                         AND event_type IN ('conflict.resolved', 'conflict.dismissed')
                     ), 0)
                 )",
            )?
            .query_row(rusqlite::params![event.entity_id, event.seq], |row| {
                row.get(0)
            })?;
        return Ok((!repeated).then_some(Detection::AfterSettlement));
    }
    if severity != "HIGH" {
        return Ok(None);
    }
    let already_high: bool = conn
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM events
                 WHERE entity_type = 'Conflict' AND entity_id = ?1 AND seq < ?2
                 AND event_type IN ('conflict.detected', 'conflict.redetected')
                 AND json_extract(payload_json, '$.detection.severity') = 'HIGH'
             )",
        )?
        .query_row(rusqlite::params![event.entity_id, event.seq], |row| {
            row.get(0)
        })?;
    Ok((!already_high).then_some(Detection::RoseToHigh))
}

/// A conflict with a subject intent, created by another agent's publish,
/// claim or check. A redetection is reported only when it says something the
/// earlier detections did not.
fn conflict_detected(
    conn: &Connection,
    subject: &Subject,
    lookup: &mut Lookup,
    event: &RawEvent,
    payload: &Value,
) -> Result<Vec<UpdateEntry>> {
    let conflict = &payload["conflict"];
    let settled = conflict["previously_settled"].as_bool().unwrap_or(false);
    let severity = payload["detection"]["severity"]
        .as_str()
        .or_else(|| conflict["severity"].as_str())
        .unwrap_or("UNKNOWN")
        .to_string();
    let Some(news) = detection_news(conn, event, settled, &severity)? else {
        return Ok(Vec::new());
    };
    let status = conflict["status"].as_str().unwrap_or("settled").to_string();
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
        let mut found = entry(
            event,
            "conflict",
            owner,
            match news {
                Detection::First => format!(
                    "{severity} {kind} conflict {}{scope_text} detected against your intent {party}{with}.",
                    event.entity_id
                ),
                Detection::AfterSettlement => format!(
                    "{severity} {kind} conflict {}{scope_text} was seen again against your intent {party}{with}. It was {status} and that decision still stands.",
                    event.entity_id
                ),
                Detection::RoseToHigh => format!(
                    "{kind} conflict {}{scope_text} against your intent {party}{with} is now seen as HIGH.",
                    event.entity_id
                ),
            },
        );
        found.intent_id = Some(party.clone());
        found.other_intent_id = other;
        found.conflict_id = Some(event.entity_id.clone());
        found.severity = Some(severity.clone());
        found.conflict_kind = Some(kind.clone());
        if news == Detection::AfterSettlement {
            found.status = Some(status.clone());
        }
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
/// intent that was already published and that is a party to a recorded
/// conflict with it, in any status, that declared a scope overlapping one of
/// its own, or that names it, or is named by it, in `depends_on`.
///
/// The declared scopes are compared here because not every overlap is a
/// recorded conflict: below HIGH, one against work that had stopped is not
/// stored, and the owner of that work comes back knowing nothing of it.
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
    let other_intent = lookup.other_intent(conn, other)?;
    for (id, intent) in &subject.intents {
        let linked = intent.depends_on.iter().any(|dep| dep == other)
            || other_intent.as_ref().is_some_and(|other| {
                other.depends_on.contains(id)
                    || !conflict::declared_overlaps(&other.scopes, &intent.scopes).is_empty()
            });
        if linked && id != other && !related.contains(id) {
            related.push(id.clone());
        }
    }
    // What happened before an intent was published was there to be read when
    // it was planned.
    related.retain(|id| subject.intents[id].published_at < event.seq);
    let other_owner = other_intent.map(|other| other.owner);
    let text = |key: &str| payload[key].as_str().map(str::to_string);
    // A discard closes work that reached Git without acceptance too, and says
    // so in its disposition. To a related intent that is a landing.
    let (kind, commit, changeset) = match event.event_type.as_str() {
        "changeset.accepted" => (
            "related_accepted",
            text("accepted_commit").or_else(|| text("git_ref")),
            Some(event.entity_id.clone()),
        ),
        "changeset.committed" => (
            "related_landed",
            text("integration_commit").or_else(|| text("git_ref")),
            Some(event.entity_id.clone()),
        ),
        _ if payload["disposition"] == "landed" => (
            "related_landed",
            text("landed_commit"),
            text("changeset_id"),
        ),
        _ => ("related_discarded", None, text("changeset_id")),
    };
    let at = commit
        .as_ref()
        .map(|commit| format!(" at {commit}"))
        .unwrap_or_default();
    let what = match kind {
        "related_accepted" => format!(
            "was accepted{at}. It is ready to land but has not landed yet, so plan against it before you go on."
        ),
        "related_landed" => {
            format!("landed{at}. Refresh what you know of it before relying on the old state.")
        }
        _ => format!(
            "was discarded by {}. Do not count on its changes.",
            by_whom(event)
        ),
    };
    let mut entries = Vec::new();
    for intent_id in related {
        let owner = &subject.intents[&intent_id].owner;
        // Skip what the owner did itself, not what was done to another intent
        // it owns: a person can discard one of two it has under way, and the
        // other may rest on it.
        if caused_by(event, owner) {
            continue;
        }
        let mut changed = entry(
            event,
            kind,
            owner,
            format!("Intent {other}, related to your intent {intent_id}, {what}"),
        );
        changed.intent_id = Some(intent_id);
        changed.other_intent_id = Some(other.to_string());
        changed.other_agent_id = other_owner.clone().or_else(|| event.agent_id.clone());
        changed.changeset_id = changeset.clone();
        changed.commit = commit.clone();
        if kind != "related_accepted" {
            changed.text = text("reason");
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
        let position = |seq: i64, tag: &str, within: Option<&str>| Position {
            seq,
            tag: tag.to_string(),
            within: within.map(str::to_string),
        };
        for good in [
            position(0, "0f3a9c1b22de", None),
            position(42, "0f3a9c1b22de", None),
            position(42, "0f3a9c1b22de", Some("int_1:cfl_2")),
        ] {
            assert_eq!(Position::decode(&good.encode()).unwrap(), good);
        }
        // A number alone names a place in no particular ledger.
        for bad in [
            "",
            "42",
            "u1.",
            "u1.-3",
            "u2.5.ab",
            "u1.x.ab",
            "u1.42",
            "u1.42.",
            "u1.42.ab.",
        ] {
            let error = Position::decode(bad).unwrap_err().to_string();
            assert!(error.starts_with("INVALID_INPUT:"), "{bad}: {error}");
        }
        let inside = position(42, "ab", Some("int_1:"));
        let further = position(42, "ab", Some("int_2:"));
        let finished = position(42, "ab", None);
        assert!(further.is_past(&inside) && finished.is_past(&further));
        assert!(!inside.is_past(&inside) && position(43, "cd", None).is_past(&finished));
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
