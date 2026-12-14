use crate::checks;
use crate::cloud::{self, CloudEnqueueRequest, CloudMutationAttempt, RoutedMutationAttempt};
use crate::conflict::{self, IntentCandidate};
use crate::db::Store;
use crate::engine::dependency::{CodeIndex, changed_dependency_finding, uses_of_changed_names};
use crate::engine::{
    MAX_COORDINATION_MESSAGE_IDS, conflict_resolution_proposal_digest, normalize_publish_scopes,
    plan_conflict_coordination, plan_conflict_lifecycle, plan_conflict_resolution,
    plan_conflict_resolution_approval,
};
use crate::git;
use crate::hooks;
use crate::model::*;
use crate::protocol::sync::Command as CloudCommand;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use uuid::Uuid;

const TERMINAL_INTENT_STATES: &[&str] = &["ACCEPTED", "COMMITTED", "DISCARDED"];
/// Intent states that are history rather than work: the status screen counts
/// them and lists none. ACCEPTED is not among them, because accepted work still
/// waits for someone to land it and record the commit.
const FINISHED_INTENT_STATES: &[&str] = &["COMMITTED", "DISCARDED"];
const MAX_OUTPUT_BYTES: usize = 16 * 1024;
/// Lifecycle-ordered intent statuses used to group the status screen.
const INTENT_STATUS_ORDER: &[&str] = &[
    "INTENT",
    "CLAIMED",
    "IN_PROGRESS",
    "PROVISIONAL",
    "VALIDATED",
    "ACCEPTED",
    "COMMITTED",
    "DISCARDED",
];
const CONFLICT_STATUSES: &[&str] = &[
    "OPEN",
    "COORDINATING",
    "RESOLVED",
    "DISMISSED",
    "OVERRIDDEN",
];
/// Lifecycle-ordered ChangeSet statuses used to group the status screen.
const CHANGESET_STATUS_ORDER: &[&str] = &[
    "PROVISIONAL",
    "VALIDATED",
    "ACCEPTED",
    "COMMITTED",
    "SUPERSEDED",
];
/// ChangeSet statuses that still expect further action; the status screen
/// lists individual ids for these.
const NONTERMINAL_CHANGESET_STATES: &[&str] = &["PROVISIONAL", "VALIDATED", "ACCEPTED"];

#[derive(Clone)]
pub struct Foremerge {
    store: Store,
}

/// The three honest answers to "what did Foremerge verify about this work".
pub const VERIFICATION_VERIFIED: &str = "VERIFIED";
pub const VERIFICATION_FAILED: &str = "FAILED";
pub const VERIFICATION_UNVERIFIED: &str = "UNVERIFIED";

/// The repository's acceptance policy, read through a connection the caller
/// already holds. `Foremerge::repository_common_dir` takes the store lock, so
/// calling it from inside a locked block would deadlock.
fn acceptance_policy(conn: &Connection) -> Result<checks::AcceptancePolicy> {
    let common_dir: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'repository_common_dir'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(common_dir
        .map(|dir| checks::acceptance_policy_at(&checks::registry_path(&PathBuf::from(dir))))
        .unwrap_or_default())
}

/// Whether this repository opted in to the symbol-existence advisory.
fn verify_symbol_scopes(conn: &Connection) -> Result<bool> {
    let common_dir: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'repository_common_dir'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(common_dir
        .map(|dir| checks::verify_symbol_scopes_at(&checks::registry_path(&PathBuf::from(dir))))
        .unwrap_or(false))
}

/// Advisory notes for `symbol:` scopes whose name appears nowhere in the
/// worktree. A warning, never a rejection: a scope may legitimately name
/// something the agent is about to create.
fn missing_symbol_warnings(worktree: &Option<String>, scopes: &[Scope]) -> Vec<String> {
    let Some(worktree) = worktree.as_deref().map(PathBuf::from) else {
        return Vec::new();
    };
    scopes
        .iter()
        .filter(|scope| scope.kind.eq_ignore_ascii_case("symbol"))
        .filter_map(|scope| {
            // The member is the part that has to exist; a container name alone
            // is too generic to be evidence either way.
            let member = scope.key.rsplit("::").next().unwrap_or(&scope.key).trim();
            if member.is_empty() || git::tracked_content_contains(&worktree, member) {
                return None;
            }
            Some(format!(
                "scope `symbol:{}` names `{member}`, which appears nowhere in this worktree; if it is not something you are about to create, the symbol you actually edit is still unclaimed",
                scope.key
            ))
        })
        .collect()
}

/// The publish warning for an intent that declares no scopes.
const NO_SCOPES_WARNING: &str = "this intent declares no scopes, so no scope-based conflict can be detected for it: other work can match it only by summary similarity, which can raise a duplicate-work warning but never a HIGH finding, so its ChangeSet will pass the conflict gate with nothing to compare; unless it is only a planning placeholder, publish the work with the scopes it will change";

/// The ledger's latest event sequence number, or 0 for an empty ledger.
///
/// Every write that changes a conflict, an intent or a claim appends an event
/// in the same transaction, so a read that reports this alongside what it
/// read says which ledger state it reflects. Call it on the connection or
/// transaction the rest of the read used.
fn latest_event_seq(conn: &Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |row| {
            row.get(0)
        })?,
    )
}

/// What Foremerge actually knows about a ChangeSet, from the newest validation
/// on record. A check that passed against a different fingerprint says nothing
/// about this tree, so it counts as unverified rather than as evidence.
fn verification_state(
    conn: &Connection,
    changeset_id: &str,
    fingerprint: &str,
) -> Result<(&'static str, Option<&'static str>)> {
    let valid: Option<(bool, String)> = conn
        .query_row(
            "SELECT passed, fingerprint FROM validations WHERE changeset_id = ?1
             ORDER BY run_at DESC LIMIT 1",
            [changeset_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match valid {
        Some((true, recorded)) if recorded == fingerprint => (VERIFICATION_VERIFIED, None),
        Some((false, recorded)) if recorded == fingerprint => (
            VERIFICATION_FAILED,
            Some("the registered check ran against this fingerprint and did not pass"),
        ),
        Some(_) => (
            VERIFICATION_UNVERIFIED,
            Some("the only validation on record was run against a different fingerprint"),
        ),
        None => (
            VERIFICATION_UNVERIFIED,
            Some("no verification check was run against this ChangeSet"),
        ),
    })
}

impl Foremerge {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The Git common directory this store is bound to, if any. Repository
    /// binding happens on the first repository-derived mutation, so a fresh or
    /// repository-less store returns `None`.
    pub fn repository_common_dir(&self) -> Result<Option<PathBuf>> {
        let conn = self.store.lock()?;
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'repository_common_dir'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.map(PathBuf::from))
    }

    /// Resolve a named check from the registry of the repository this store is
    /// bound to. Callers never influence which registry is trusted: neither
    /// the process's working directory nor request fields select it.
    pub fn trusted_check(&self, name: &str) -> Result<checks::NamedCheck> {
        let common_dir = self.repository_common_dir()?.ok_or_else(|| {
            anyhow::anyhow!(
                "INVALID_INPUT: verification checks are repository-scoped and this coordination store is not bound to a Git repository yet; register an agent with a worktree inside the repository first"
            )
        })?;
        checks::get_at(&checks::registry_path(&common_dir), name)
    }

    /// The check a finishing call runs: the one named, or the only one this
    /// repository has. `None` when it has none.
    pub(crate) fn check_to_run(&self, wanted: Option<&str>) -> Result<Option<String>> {
        if let Some(name) = wanted {
            self.trusted_check(name)?;
            return Ok(Some(name.to_string()));
        }
        let Some(common_dir) = self.repository_common_dir()? else {
            return Ok(None);
        };
        let registry = checks::load_at(&checks::registry_path(&common_dir))?;
        let mut names = registry.checks.into_keys().collect::<Vec<_>>();
        if names.len() > 1 {
            bail!(
                "INVALID_INPUT: this repository has several registered checks, so name the one that covers this work in check: {}",
                names.join(", ")
            );
        }
        Ok(names.pop())
    }

    /// The agent that already has this exact plan open from this worktree: the
    /// same name, worktree, task and summary. That is a repeated call whose
    /// first answer was lost, not a second participant.
    pub(crate) fn agent_with_open_plan(
        &self,
        name: &str,
        worktree: &str,
        task: &str,
        summary: &str,
    ) -> Result<Option<String>> {
        let Ok(repository) = git::discover(Path::new(worktree)) else {
            return Ok(None);
        };
        let worktree = canonical_path(&repository.root)
            .to_string_lossy()
            .into_owned();
        let conn = self.store.lock()?;
        Ok(conn
            .query_row(
                "SELECT a.id FROM agents a
                 JOIN intents i ON i.agent_id = a.id
                 JOIN tasks t ON t.id = i.task_id
                 WHERE a.name = ?1 AND a.worktree = ?2 AND a.status = 'ACTIVE'
                 AND t.title = ?3 AND i.summary = ?4
                 AND i.status IN ('INTENT', 'CLAIMED', 'IN_PROGRESS')
                 ORDER BY i.created_at DESC, i.id LIMIT 1",
                params![name.trim(), worktree, task.trim(), summary.trim()],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn agent_worktree(&self, agent_id: &str) -> Option<String> {
        let conn = self.store.lock().ok()?;
        agent_by_id(&conn, agent_id).ok()?.worktree
    }

    /// The id and status of an intent's ChangeSet that has not been
    /// superseded, if it has one.
    pub(crate) fn current_changeset(&self, intent_id: &str) -> Result<Option<(String, String)>> {
        let conn = self.store.lock()?;
        Ok(conn
            .query_row(
                "SELECT id, status FROM changesets WHERE intent_id = ?1 AND status <> 'SUPERSEDED'",
                [intent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub(crate) fn conflicts_by_ids(&self, ids: &[String]) -> Result<Vec<Conflict>> {
        let conn = self.store.lock()?;
        ids.iter().map(|id| conflict_by_id(&conn, id)).collect()
    }

    /// The current code of every other agent's open intent whose first
    /// ChangeSet was published before this intent's first one, oldest first.
    /// Code published with uncommitted changes has no commit to merge, so it
    /// is left out.
    pub(crate) fn earlier_open_code(&self, intent_id: &str) -> Result<Vec<OpenCode>> {
        /// A bound on the Git calls, as in [`Foremerge::code_in_open_work`].
        const MOST_INTENTS: i64 = 40;
        let conn = self.store.lock()?;
        let mut statement = conn.prepare(
            "SELECT i.id, i.agent_id, i.summary, c.provenance_json
             FROM intents i
             JOIN changesets c ON c.intent_id = i.id
                 AND c.status IN ('PROVISIONAL', 'VALIDATED', 'ACCEPTED')
             JOIN intents mine ON mine.id = ?1
             WHERE i.agent_id <> mine.agent_id
             AND i.status NOT IN ('COMMITTED', 'DISCARDED')
             AND (SELECT MIN(rowid) FROM changesets WHERE intent_id = i.id)
                 < (SELECT MIN(rowid) FROM changesets WHERE intent_id = ?1)
             ORDER BY c.created_at DESC, i.id LIMIT ?2",
        )?;
        let rows = statement
            .query_map(params![intent_id, MOST_INTENTS], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .rev()
            .filter_map(|(intent_id, agent_id, summary, provenance)| {
                let provenance: Value = serde_json::from_str(&provenance).ok()?;
                let git = provenance.get("git")?;
                if git["dirty"].as_bool() == Some(true) {
                    return None;
                }
                Some(OpenCode {
                    intent_id,
                    agent_id,
                    summary,
                    commit: git["candidate"].as_str()?.to_string(),
                    branch: git["branch"].as_str().map(str::to_string),
                })
            })
            .collect())
    }

    /// Whether an intent has a published ChangeSet that still stands, and the
    /// branch it was published from when that is known.
    pub(crate) fn published_code(&self, intent_id: &str) -> Result<Option<Option<String>>> {
        let conn = self.store.lock()?;
        let provenance: Option<String> = conn
            .query_row(
                "SELECT provenance_json FROM changesets WHERE intent_id = ?1
                 AND status IN ('PROVISIONAL', 'VALIDATED', 'ACCEPTED')
                 ORDER BY created_at DESC, id LIMIT 1",
                [intent_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(provenance.map(|provenance| {
            serde_json::from_str::<Value>(&provenance)
                .ok()
                .and_then(|value| value["git"]["branch"].as_str().map(str::to_string))
        }))
    }

    /// The agent ids whose intents are parties to a conflict, as of this read.
    ///
    /// This is a view, not a gate: an intent can be adopted as soon as the read
    /// returns, so a surface that restricts resolution to the parties must use
    /// [`Foremerge::resolve_conflict_as_party`], which checks inside the write.
    pub fn conflict_party_agents(&self, conflict_id: &str) -> Result<Vec<String>> {
        let conn = self.store.lock()?;
        conflict_party_agents(&conn, &conflict_by_id(&conn, conflict_id)?)
    }

    pub fn bind_repository_cwd(&self, cwd: &std::path::Path) -> Result<()> {
        let Ok(repo) = git::discover(cwd) else {
            return Ok(());
        };
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        bind_repository(&tx, &repo.common_dir)?;
        tx.commit()?;
        Ok(())
    }

    pub fn register_agent(&self, request: RegisterAgentRequest) -> Result<RegisterAgentOutcome> {
        Ok(self.register_agent_attempt(request, false)?.local)
    }

    pub(crate) fn register_agent_publish_through(
        &self,
        request: RegisterAgentRequest,
    ) -> Result<CloudMutationAttempt<RegisterAgentOutcome>> {
        self.register_agent_attempt(request, true)
    }

    fn register_agent_attempt(
        &self,
        mut request: RegisterAgentRequest,
        publish_through: bool,
    ) -> Result<CloudMutationAttempt<RegisterAgentOutcome>> {
        let name = request.name.trim();
        if name.is_empty() {
            bail!("INVALID_INPUT: agent name cannot be empty");
        }
        let agent_id = entity_id(request.agent_id.take(), "agt", "agent_id")?;
        let worktree = request.worktree.as_deref().map(PathBuf::from);
        let repo = worktree
            .as_deref()
            .map(|path| {
                git::discover(path).with_context(|| {
                    format!(
                        "INVALID_INPUT: registered worktree {} must belong to a Git repository",
                        path.display()
                    )
                })
            })
            .transpose()?;
        let normalized_worktree = repo
            .as_ref()
            .map(|value| canonical_path(&value.root).to_string_lossy().into_owned());
        let now = Utc::now().to_rfc3339();
        let agent = Agent {
            id: agent_id,
            name: name.to_string(),
            model: request.model.clone(),
            capabilities: request.capabilities.clone(),
            worktree: normalized_worktree.clone(),
            git_branch: repo.as_ref().and_then(|value| value.branch.clone()),
            git_head: repo.as_ref().and_then(|value| value.head.clone()),
            status: "ACTIVE".to_string(),
            registered_at: now.clone(),
        };
        let command_request = cloud_register_agent_request(&agent);

        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        if let Some(repo) = &repo {
            bind_repository(&tx, &repo.common_dir)?;
        }

        // Registration deliberately stays insert-always: two genuinely separate
        // processes may share a name, and silently handing a new process an
        // existing record could attach it to work another live process owns.
        // What is not acceptable is doing it invisibly, so the duplicate is
        // reported. Observed in the GPTree dogfood run as 11 agent records for
        // 9 logical roles.
        let mut warnings = Vec::new();
        if let Some(worktree) = agent.worktree.as_deref() {
            let existing: Vec<String> = tx
                .prepare(
                    "SELECT id FROM agents
                     WHERE name = ?1 AND worktree = ?2 AND status = 'ACTIVE'
                     ORDER BY registered_at",
                )?
                .query_map(params![agent.name, worktree], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if !existing.is_empty() {
                warnings.push(format!(
                    "an agent named '{}' is already registered ACTIVE for this worktree ({}). \
                     This registration is a separate participant and cannot claim that agent's \
                     intents. If this is the same agent restarting, adopt the earlier work with \
                     adopt_work (CLI: `foremerge work adopt`) instead of duplicating it.",
                    agent.name,
                    existing.join(", ")
                ));
            }
        }

        tx.execute(
            "INSERT INTO agents(id, name, model, capabilities_json, worktree, git_branch, git_head,
             status, registered_at, last_seen_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                agent.id,
                agent.name,
                agent.model,
                to_json(&agent.capabilities)?,
                agent.worktree,
                agent.git_branch,
                agent.git_head,
                agent.status,
                agent.registered_at,
                now,
            ],
        )?;
        Store::upsert_node(
            &tx,
            "Agent",
            &agent.id,
            &agent.name,
            &serde_json::to_value(&agent)?,
        )?;
        Store::append_event(
            &tx,
            "agent.registered",
            "Agent",
            &agent.id,
            Some(&agent.id),
            &serde_json::to_value(&agent)?,
        )?;
        let enqueued = if publish_through {
            cloud::enqueue_linked_command_tx(
                &tx,
                CloudEnqueueRequest {
                    command: CloudCommand::RegisterAgent(command_request),
                    correlation_id: None,
                    causation_id: None,
                },
            )?
        } else {
            None
        };
        tx.commit()?;
        Ok(CloudMutationAttempt {
            local: RegisterAgentOutcome { agent, warnings },
            enqueued,
        })
    }

    pub fn publish_intent(&self, request: PublishIntentRequest) -> Result<PublishIntentOutcome> {
        Ok(self.publish_intent_attempt(request, false)?.local)
    }

    pub(crate) fn publish_intent_publish_through(
        &self,
        request: PublishIntentRequest,
    ) -> Result<CloudMutationAttempt<PublishIntentOutcome>> {
        self.publish_intent_attempt(request, true)
    }

    fn publish_intent_attempt(
        &self,
        mut request: PublishIntentRequest,
        publish_through: bool,
    ) -> Result<CloudMutationAttempt<PublishIntentOutcome>> {
        if request.task.trim().is_empty() || request.summary.trim().is_empty() {
            bail!("INVALID_INPUT: task and summary are required");
        }
        if !request.metadata.is_object() {
            bail!("INVALID_INPUT: intent metadata must be a JSON object");
        }
        let intent_id = entity_id(request.intent_id.take(), "int", "intent_id")?;
        let requested_task_id = request
            .task_id
            .take()
            .map(|value| entity_id(Some(value), "tsk", "task_id"))
            .transpose()?;
        request.scopes = normalize_scopes(request.scopes)?;
        request.depends_on = normalize_dependencies(request.depends_on);
        // Read before the store lock is taken, because it runs Git.
        let base_commit = self.publishing_head(&request.agent_id);
        // Other agents' code can only use a name this plan changes.
        let written = if changes_a_name(&request.scopes) {
            self.code_in_open_work(&request.agent_id)
        } else {
            Vec::new()
        };
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let agent = agent_by_id(&tx, &request.agent_id)?;
        touch_agent(&tx, &agent.id)?;
        let mut warnings = dependency_warnings(&tx, &request.depends_on)?;
        let now = Utc::now().to_rfc3339();
        let task_key = digest(&request.task);
        let existing_task_id: Option<String> = tx
            .query_row(
                "SELECT id FROM tasks WHERE task_key = ?1",
                [&task_key],
                |row| row.get(0),
            )
            .optional()?;
        // A retry of a publish whose response was lost must not leave the
        // agent with two intents for one plan, flagged against each other.
        let repeat = match existing_task_id.as_deref() {
            Some(task_id) => repeated_intent(&tx, &agent.id, task_id, &request)?,
            None => None,
        };
        let task_id = match existing_task_id {
            Some(value) => {
                if requested_task_id
                    .as_deref()
                    .is_some_and(|requested| requested != value)
                {
                    bail!(
                        "INVALID_INPUT: task_id does not match the existing task with the same title"
                    );
                }
                value
            }
            None => {
                let value = requested_task_id.unwrap_or_else(|| id("tsk"));
                tx.execute(
                    "INSERT INTO tasks(id, task_key, title, created_by_agent_id, created_at)
                     VALUES(?1, ?2, ?3, ?4, ?5)",
                    params![value, task_key, request.task.trim(), agent.id, now],
                )?;
                value
            }
        };
        let intent = match repeat.clone() {
            Some(existing) => {
                warnings.insert(
                    0,
                    format!(
                        "this agent already published this intent on task '{task}' as {id} ({status}), with the same summary, scopes and depends_on, and it is still active, so {id} was returned and nothing new was stored; rationale and metadata sent with this call were not applied. To publish separate work, change the summary or the scopes",
                        task = existing.task,
                        id = existing.id,
                        status = existing.status,
                    ),
                );
                existing
            }
            None => insert_intent(&tx, &agent, &task_id, intent_id, request, base_commit, &now)?,
        };
        // A retry returns the stored intent, which was already enqueued.
        let command_request = repeat
            .is_none()
            .then(|| cloud_publish_intent_request(&intent));

        let source = IntentCandidate {
            id: intent.id.clone(),
            summary: intent.summary.clone(),
            scopes: intent.scopes.clone(),
        };
        let candidates = active_candidates(&tx, Some(&intent.id))?;
        let mut conflicts = Vec::new();
        let mut related_work = Vec::new();
        // Stopped work with nothing recorded against it: listed, but asking
        // nothing of the caller. Stopped work with a HIGH finding is not in
        // here, because that conflict is real until someone settles it.
        let mut set_aside = HashSet::new();
        // Several overlapping scopes can reach one stored conflict, for
        // example one file named directly and through its directory. The row
        // is one finding, so the response lists it once.
        let mut listed = HashSet::new();
        // This agent's other intents on this task that overlap this one.
        let mut same_task = Vec::new();
        for candidate in candidates {
            let detected = conflict::detect_pair(&source, &candidate);
            let overlap = conflict::overlap_views(&source.scopes, &candidate.scopes);
            if detected.is_empty() && overlap.is_empty() {
                continue;
            }
            // Two overlapping intents of one agent on one task are one plan
            // published twice, not two agents colliding. Comparing them as a
            // pair raised a HIGH finding of the agent against itself, which
            // blocked its own acceptance; what it needs is to be told.
            if same_agent_and_task(&tx, &candidate.id, &agent.id, &task_id)? {
                same_task.push(intent_by_id(&tx, &candidate.id)?);
                continue;
            }
            let stopped_since = owner_stopped_since(&tx, &candidate.id)?;
            let owner_stopped = stopped_since.is_some();
            related_work.push(related_work_view(
                &tx,
                &candidate,
                overlap,
                &detected,
                stopped_since,
                waiting_on_human(&tx, &candidate.id)?,
            )?);
            let mut recorded = false;
            for mut detected in detected {
                if owner_stopped && !records_against_stopped_work(&detected) {
                    continue;
                }
                recorded = true;
                // A repeat stores nothing: its findings were recorded when it
                // was first published, and the stored ones are returned below.
                if repeat.is_some() {
                    continue;
                }
                detected.source_intent_id = Some(intent.id.clone());
                let stored = persist_conflict(&tx, &detected, Some(&agent.id))?;
                if listed.insert(stored.id.clone()) {
                    conflicts.push(stored);
                }
            }
            if owner_stopped && !recorded {
                set_aside.insert(candidate.id.clone());
            }
        }
        if repeat.is_none() {
            let found = record_changed_dependencies(&tx, &intent, &agent, None, &written)?;
            conflicts.extend(found.conflicts);
            warnings.extend(found.warnings);
        }
        if repeat.is_some() {
            conflicts = open_conflicts_for_intent(&tx, &intent.id)?
                .ids
                .iter()
                .map(|conflict_id| conflict_by_id(&tx, conflict_id))
                .collect::<Result<Vec<_>>>()?;
        }
        // Live work first, then strongest first, so an agent reading top-down
        // sees asserted collisions before candidates it merely ought to look
        // at, and both before work nobody is doing any more.
        related_work.sort_by(|a, b| {
            set_aside
                .contains(&a.intent_id)
                .cmp(&set_aside.contains(&b.intent_id))
                .then_with(|| b.asserted.cmp(&a.asserted))
                .then_with(|| b.overlap.len().cmp(&a.overlap.len()))
                .then_with(|| a.intent_id.cmp(&b.intent_id))
        });
        for earlier in &same_task {
            warnings.push(same_task_warning(earlier));
        }
        // A scope-less intent is allowed, because it may be a planning
        // placeholder, but it is invisible to every scope comparison, so say so.
        if intent.scopes.is_empty() {
            warnings.push(NO_SCOPES_WARNING.to_string());
        }
        // Opt-in advisory: a scope naming a symbol that exists nowhere protects
        // nothing, because the real symbol stays unclaimed while the agent
        // believes it holds a reservation. Computed before commit so the read
        // uses the same connection, but it never blocks the publish.
        if verify_symbol_scopes(&tx)? {
            warnings.extend(missing_symbol_warnings(
                &agent.worktree,
                &intent
                    .scopes
                    .iter()
                    .map(|claim| claim.scope.clone())
                    .collect::<Vec<_>>(),
            ));
        }
        warnings.extend(operation_in_key_warnings(
            intent.scopes.iter().map(|claim| &claim.scope),
        ));
        let enqueued = match command_request {
            Some(command_request) if publish_through => cloud::enqueue_linked_command_tx(
                &tx,
                CloudEnqueueRequest {
                    command: CloudCommand::PublishIntent(command_request),
                    correlation_id: Some(intent.id.clone()),
                    causation_id: None,
                },
            )?,
            _ => None,
        };
        tx.commit()?;
        let stopped = set_aside.len();
        let assessment_required = related_work.len() > stopped;
        let mut steps = Vec::new();
        if !same_task.is_empty() {
            steps.push(
                "You already have an overlapping intent on this task (see warnings): discard the one you will not carry on with, using discard_work, before you write code.",
            );
        }
        if assessment_required {
            steps.push(
                "Assess each entry in related_work against your own plan and call record_assessment for each before you write code. Foremerge states what overlaps; deciding what it means is yours.",
            );
        }
        if related_work
            .iter()
            .any(|related| related.waiting_on_human.is_some())
        {
            steps.push(
                "Entries with waiting_on_human are finished work waiting on a person, a review or a commit, so their code may not be in your base yet. Assess them like live work, and build on that work or wait for it to land rather than redo it.",
            );
        }
        if stopped > 0 {
            steps.push(
                "Entries with owner_stopped_since are work nobody has touched for two hours. Unless a conflict against one is listed in conflicts, it needs no assessment. If you are continuing that work, take it over with adopt_work (CLI: `foremerge work adopt`) once its agent has stopped calling Foremerge, or ask that agent with coordinate_with_agent, instead of duplicating it.",
            );
        }
        let next = (!steps.is_empty()).then(|| steps.join(" "));
        Ok(CloudMutationAttempt {
            local: PublishIntentOutcome {
                intent,
                conflicts,
                related_work,
                assessment_required,
                next,
                warnings,
            },
            enqueued,
        })
    }

    /// The code in every other agent's open, published ChangeSets, newest
    /// first. Best effort: work whose commits cannot be read is left out, as a
    /// missing finding must never stop a publish.
    fn code_in_open_work(&self, agent_id: &str) -> Vec<WrittenCode> {
        /// Enough for any team on one machine, and a bound on the Git calls.
        const MOST_CHANGESETS: i64 = 40;
        let read = || -> Result<(String, Vec<(String, String)>)> {
            let conn = self.store.lock()?;
            let worktree = agent_by_id(&conn, agent_id)?
                .worktree
                .ok_or_else(|| anyhow::anyhow!("agent has no worktree"))?;
            let mut statement = conn.prepare(
                "SELECT c.intent_id, c.provenance_json FROM changesets c
                 JOIN intents i ON i.id = c.intent_id
                 WHERE c.status IN ('PROVISIONAL', 'VALIDATED', 'ACCEPTED')
                 AND i.status NOT IN ('COMMITTED', 'DISCARDED') AND i.agent_id <> ?1
                 ORDER BY c.created_at DESC LIMIT ?2",
            )?;
            let rows = statement
                .query_map(params![agent_id, MOST_CHANGESETS], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((worktree, rows))
        };
        /// A bound on what all of it may hold in memory at once.
        const MOST_LINES: usize = 40_000;
        let Ok((worktree, rows)) = read() else {
            return Vec::new();
        };
        let mut budget = MOST_LINES;
        rows.into_iter()
            .filter_map(|(intent_id, provenance)| {
                let provenance: Value = serde_json::from_str(&provenance).ok()?;
                let git = provenance.get("git")?;
                let text = |name: &str| git.get(name)?.as_str().map(str::to_string);
                let (base, candidate) = (text("base_ref")?, text("candidate")?);
                let branch = text("branch");
                if budget == 0 {
                    return None;
                }
                let added =
                    git::own_added_lines(&worktree, &base, &candidate, branch.as_deref()).ok()?;
                let added = CodeIndex::new(added);
                budget = budget.saturating_sub(added.len());
                Some(WrittenCode {
                    intent_id,
                    branch,
                    added,
                })
            })
            .collect()
    }

    /// The publishing agent's worktree `HEAD`, recorded as a new intent's base
    /// commit. Read before the store lock is taken, because it runs Git.
    /// `None` when the agent is unknown, has no worktree, or its worktree has
    /// no commit yet; publication then records no base and says nothing.
    fn publishing_head(&self, agent_id: &str) -> Option<String> {
        let worktree = {
            let conn = self.store.lock().ok()?;
            agent_by_id(&conn, agent_id).ok()?.worktree?
        };
        git::verify_ref(&worktree, "HEAD").ok()
    }

    /// Transfer a stranded intent to another agent.
    ///
    /// An agent that dies mid-task leaves its intent owned by an agent that
    /// will never return, and ownership is otherwise permanent, so the work
    /// could only be duplicated. Adoption is deliberately narrow, and requires
    /// what `status` requires before it calls an intent stranded: an eligible
    /// lifecycle state, not waiting on a human, nothing done on the intent for
    /// two hours, no live claim, and an owner that has actually fallen silent.
    ///
    /// The absence of a live claim is not on its own evidence that the owner
    /// stopped — a freshly published intent has never held one — so it cannot
    /// be the only gate. Checking the owner's own silence is what stops a
    /// handover from racing an agent between publishing and claiming.
    ///
    /// An intent with a published ChangeSet passes all three gates once its
    /// lease lapses and its agent goes quiet, which is also exactly what
    /// finished work waiting on a person looks like: publishing moves the
    /// intent to PROVISIONAL, where its owner can no longer renew a claim. So
    /// adoption refuses such an intent with `PUBLISHED_CHANGESET` unless the
    /// adopter passes `allow_published_changeset`. That check runs last, so the
    /// flag waives it alone and never one of the three gates.
    pub fn adopt_intent(
        &self,
        agent_id: &str,
        intent_id: &str,
        reason: &str,
        allow_published_changeset: bool,
    ) -> Result<Intent> {
        let reason = reason.trim();
        if reason.is_empty() {
            bail!("INVALID_INPUT: adopting an intent requires a reason, which is recorded");
        }
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let agent = agent_by_id(&tx, agent_id)?;
        let intent = intent_by_id(&tx, intent_id)?;
        if intent.agent_id == agent.id {
            bail!("INVALID_INPUT: intent {intent_id} already belongs to this agent");
        }
        // A previous owner trying to take its work back meets the gates below,
        // because the adopter is live. Say why the intent is not its own.
        let lost = adoption_from(&tx, intent_id, &agent.id)?
            .map(|adoption| format!(" {}", adoption.sentence()))
            .unwrap_or_default();
        // Cloud records an intent's owner, and has no operation yet for
        // handing one over; changed here, the owner would no longer match the
        // copy Cloud holds or the publication still queued for it.
        if intent_shared_through_cloud(&tx, intent_id)? {
            bail!(
                "CLOUD_SHARED_INTENT: intent {intent_id} is shared through Foremerge Cloud, which cannot hand an intent to another agent yet; discard it and publish the work again under the new agent"
            );
        }
        // `INTENT` is adoptable even though `status` never calls it stranded.
        // The two answer different questions: `stranded` flags work that reads
        // as in progress while nothing holds it, which an unclaimed intent
        // never does, whereas an intent published by an agent that then died is
        // orphaned exactly the same way. The owner-silence gate below is what
        // makes including it safe.
        require_state(
            &intent.status,
            &["INTENT", "CLAIMED", "IN_PROGRESS", "PROVISIONAL"],
            "adopt",
        )?;
        // Finished work waiting on a person has not stopped, however quiet its
        // agent is: taking it over would take it from under its reviewer.
        if let Some(waiting) = waiting_on_human(&tx, intent_id)? {
            bail!(
                "FORBIDDEN: intent {intent_id} is finished work waiting on a person since {}: {}. It has not stopped, so it cannot be adopted. Ask whoever reviews {}'s work whether it still waits; only its owner can end the wait, with `foremerge work resume` (MCP: mark_waiting with waiting false).{lost}",
                waiting.since,
                waiting.reason,
                intent.agent_id
            );
        }
        // Liveness is per intent: a claim, an assessment, a ChangeSet or a
        // validation run on it within the window means somebody is at work on
        // it, whoever ran the check and whatever its agent's last call was.
        if !is_stale(&intent.updated_at) {
            bail!(
                "FORBIDDEN: intent {intent_id} was last active at {}, within two hours, so its work has not stopped. Wait until it falls quiet, or ask {} to discard the work.{lost}",
                intent.updated_at,
                intent.agent_id
            );
        }
        let now = Utc::now().to_rfc3339();
        let live: i64 = tx.query_row(
            "SELECT COUNT(*) FROM claims
             WHERE intent_id = ?1 AND status = 'ACTIVE' AND lease_expires_at > ?2",
            params![intent_id, now],
            |row| row.get(0),
        )?;
        if live > 0 {
            bail!(
                "FORBIDDEN: intent {intent_id} still holds {live} live claim(s); its owner has not stopped. Wait for the leases to expire, or ask that agent to discard the work.{lost}"
            );
        }
        let (owner_status, owner_last_seen): (String, String) = tx.query_row(
            "SELECT status, last_seen_at FROM agents WHERE id = ?1",
            [&intent.agent_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if owner_status == "ACTIVE" && !is_stale(&owner_last_seen) {
            bail!(
                "FORBIDDEN: intent {intent_id} belongs to {}, which last called Foremerge at {owner_last_seen} and is still active; its owner has not stopped. Wait until it falls silent, or ask that agent to discard the work.{lost}",
                intent.agent_id
            );
        }
        // Last, so that the flag can only ever waive this check. A ChangeSet
        // that has not been superseded is the work as its owner left it.
        let published: Option<(String, String, String)> = tx
            .query_row(
                "SELECT id, status, created_at FROM changesets
                 WHERE intent_id = ?1 AND status <> 'SUPERSEDED'
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                [intent_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((changeset_id, changeset_status, published_at)) = published.as_ref() {
            if !allow_published_changeset {
                bail!(
                    "PUBLISHED_CHANGESET: intent {intent_id} has published ChangeSet {changeset_id} ({changeset_status}, at {published_at}), so it may be finished work waiting on a person to review or commit it, not abandoned work: an intent in review cannot renew its claims, so a lapsed lease and a quiet agent look the same either way. Nothing was transferred. Ask whoever reviews {owner}'s work whether {changeset_id} is still pending. If {owner} really stopped and you are taking the work over, adopt again with allow_published_changeset (CLI: --allow-published-changeset); the other checks still apply.",
                    owner = intent.agent_id
                );
            }
        }
        // Adopting is the adopter acting, so it is evidence the adopter is
        // alive. Without this the handover can complete and leave the work
        // reading as stranded again immediately, under a new owner that looks
        // just as absent as the old one.
        touch_agent(&tx, &agent.id)?;
        let previous_owner = intent.agent_id.clone();
        tx.execute(
            "UPDATE intents SET agent_id = ?2, version = version + 1, updated_at = ?4
             WHERE id = ?1 AND agent_id = ?3",
            params![intent_id, agent.id, previous_owner, now],
        )?;
        // Expired claims belong to the agent that is gone. Release them
        // explicitly so the audit trail shows the handover rather than leaving
        // rows that read as another agent's holdings.
        tx.execute(
            "UPDATE claims SET status = 'RELEASED', released_at = ?2
             WHERE intent_id = ?1 AND status = 'ACTIVE'",
            params![intent_id, now],
        )?;
        // The graph is a projection of both, and a handover that updates only
        // the typed tables leaves it naming the previous owner and showing the
        // released claims as still held.
        refresh_intent_node(&tx, intent_id)?;
        refresh_claim_nodes_for_intent(&tx, intent_id)?;
        // While its owner was gone, advisory findings against this intent went
        // unrecorded. The adopter is taking on live work and needs them.
        record_missed_findings(&tx, intent_id, &agent.id)?;
        let mut payload = json!({
            "previous_agent_id": previous_owner,
            "adopted_by_agent_id": agent.id,
            "reason": reason
        });
        // Only reachable with the flag: the record says the adopter was told
        // the work might be waiting on review and took it anyway.
        if let Some((changeset_id, _, _)) = published {
            payload["published_changeset_id"] = json!(changeset_id);
        }
        Store::append_event(
            &tx,
            "intent.adopted",
            "Intent",
            intent_id,
            Some(&agent.id),
            &payload,
        )?;
        let adopted = intent_by_id(&tx, intent_id)?;
        tx.commit()?;
        Ok(adopted)
    }

    /// Record what this agent concluded about one piece of related work.
    ///
    /// Foremerge states which scopes overlap and how the declared operations
    /// relate. Whether that constitutes a conflict, a duplicate, a dependency
    /// or nothing at all is a judgement about intent, and the agent doing the
    /// work is better placed to make it than any rule here. Recording the
    /// judgement turns it into provenance: a later reader sees not only that
    /// two intents overlapped but what the agent decided and why.
    ///
    /// An assessment whose action is `waiting` can close a wait cycle: the
    /// intent it waits on is already waiting, directly or through others, on
    /// this one. The response then carries that cycle in `wait_cycle`. It is
    /// advisory and changes nothing else.
    pub fn record_assessment(&self, request: RecordAssessmentRequest) -> Result<AssessmentOutcome> {
        if request.rationale.trim().is_empty() {
            bail!("INVALID_INPUT: record_assessment requires a rationale");
        }
        if request.intent_id == request.related_intent_id {
            bail!("INVALID_INPUT: an intent cannot be assessed against itself");
        }
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let agent = agent_by_id(&tx, &request.agent_id)?;
        touch_agent(&tx, &agent.id)?;
        let intent = intent_by_id(&tx, &request.intent_id)?;
        let related = intent_by_id(&tx, &request.related_intent_id)?;
        if intent.agent_id != agent.id {
            return Err(ownership_refusal(
                &tx,
                &intent,
                &agent.id,
                "an agent may only assess related work for its own intent",
                None,
            )?);
        }
        // Deciding how this intent relates to other work is work on it.
        note_intent_activity(&tx, &intent.id, &agent.id)?;
        let assessment = Assessment {
            id: id("asm"),
            agent_id: agent.id.clone(),
            intent_id: intent.id.clone(),
            related_intent_id: related.id.clone(),
            verdict: request.verdict,
            rationale: request.rationale.trim().to_string(),
            action: request.action,
            created_at: Utc::now().to_rfc3339(),
        };
        tx.execute(
            "INSERT INTO assessments(id, agent_id, intent_id, related_intent_id, verdict,
                                     rationale, action, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                assessment.id,
                assessment.agent_id,
                assessment.intent_id,
                assessment.related_intent_id,
                assessment.verdict.as_str(),
                assessment.rationale,
                assessment.action.as_str(),
                assessment.created_at,
            ],
        )?;
        let intent_node = Store::upsert_node(
            &tx,
            "Intent",
            &intent.id,
            &intent.summary,
            &serde_json::to_value(&intent)?,
        )?;
        let related_node = Store::upsert_node(
            &tx,
            "Intent",
            &related.id,
            &related.summary,
            &serde_json::to_value(&related)?,
        )?;
        Store::link_nodes(
            &tx,
            &intent_node,
            &related_node,
            "ASSESSED",
            &json!({
                "verdict": assessment.verdict.as_str(),
                "action": assessment.action.as_str(),
            }),
        )?;
        Store::append_event(
            &tx,
            "intent.assessed",
            "Intent",
            &intent.id,
            Some(&agent.id),
            &serde_json::to_value(&assessment)?,
        )?;
        // Read inside the same transaction as the insert, so the cycle is
        // judged on exactly the edges this assessment left behind.
        let wait_cycle = if assessment.action == AssessmentAction::Waiting {
            find_wait_cycles(&tx)?.into_iter().find(|cycle| {
                cycle.intent_ids.contains(&assessment.intent_id)
                    && cycle.intent_ids.contains(&assessment.related_intent_id)
            })
        } else {
            None
        };
        tx.commit()?;
        Ok(AssessmentOutcome {
            assessment,
            wait_cycle,
        })
    }

    /// Every assessment this intent has recorded, oldest first.
    pub fn list_assessments(&self, intent_id: &str) -> Result<Vec<Assessment>> {
        let conn = self.store.lock()?;
        assessments_where(&conn, "intent_id", intent_id)
    }

    pub fn claim_work(&self, mut request: ClaimWorkRequest) -> Result<ClaimOutcome> {
        if request.scopes.is_empty() {
            bail!("INVALID_INPUT: claim_work requires at least one semantic scope");
        }
        request.scopes = normalize_plain_scopes(request.scopes)?;
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let agent = agent_by_id(&tx, &request.agent_id)?;
        touch_agent(&tx, &agent.id)?;
        let intent = intent_by_id(&tx, &request.intent_id)?;
        if intent.agent_id != agent.id {
            // The advice to adopt is for a third agent. The previous owner of
            // adopted work gets the adoption named instead, never a suggestion
            // to take its own work back.
            return Err(ownership_refusal(
                &tx,
                &intent,
                &agent.id,
                "an agent may only claim work for its own intent",
                Some(format!(
                    "an agent may only claim work for its own intent. If {owner} has stopped, adopt the intent first with adopt_work (CLI: `foremerge work adopt`), which is refused while any of its claims are still live.",
                    owner = intent.agent_id
                )),
            )?);
        }
        for scope in &request.scopes {
            if let Some((key, operation)) = restated_operation(scope) {
                // Any intent's declaration proves the name is real, not only
                // this one's. A scope two agents both touch is exactly what a
                // claim exists to surface, so checking only the claiming
                // intent would make the second participant unable to claim a
                // scope the first had declared, and would suppress the overlap
                // warning instead of raising it.
                if !scope_is_declared(&tx, scope)? {
                    return Err(restated_operation_error(scope, key, operation, "a claim"));
                }
            }
        }
        let mut operation_warnings = operation_in_key_warnings(&request.scopes);
        // A claim says "I am changing this". A scope the plan only relies on
        // is not claimed, or two plans that merely call the same function
        // would raise a claim overlap against each other.
        let only_used = |scope: &Scope| {
            let declared: Vec<_> = intent
                .scopes
                .iter()
                .filter(|claim| claim.scope.canonical() == scope.canonical())
                .collect();
            !declared.is_empty() && declared.iter().all(|claim| !claim.operation.changes())
        };
        let (used, claimed): (Vec<_>, Vec<_>) = request.scopes.drain(..).partition(only_used);
        request.scopes = claimed;
        for scope in &used {
            operation_warnings.push(format!(
                "{}:{} is not claimed: this intent only uses it, and claims are for what it changes",
                scope.kind, scope.key
            ));
        }
        if request.scopes.is_empty() {
            bail!(
                "INVALID_INPUT: nothing to claim: this intent only uses these scopes, and claims are for what it changes"
            );
        }
        // IN_PROGRESS is claimable by the owner so that an agent whose work
        // outlasts its lease can renew it. Without this a long task silently
        // loses the very protection it asked for, with no way to hold it.
        // PROVISIONAL and VALIDATED are claimable for the same reason once a
        // ChangeSet is out: an agent revising it, or one that adopted it,
        // must be able to hold its scopes before editing. A claim never moves
        // those states; editing and publishing again is what revises the work.
        require_state(
            &intent.status,
            &[
                "INTENT",
                "CLAIMED",
                "IN_PROGRESS",
                "PROVISIONAL",
                "VALIDATED",
            ],
            "claim work",
        )?;
        // A claim or a renewal is activity on the intent, and claiming again
        // is how an owner picks up work it had marked as waiting on a person.
        let was_waiting = waiting_on_human(&tx, &intent.id)?.is_some();
        note_intent_activity(&tx, &intent.id, &agent.id)?;
        if was_waiting {
            Store::append_event(
                &tx,
                "intent.resumed",
                "Intent",
                &intent.id,
                Some(&agent.id),
                &json!({ "by": "claim_work" }),
            )?;
        }
        let now = Utc::now();
        let expires = now + ChronoDuration::seconds(request.lease_seconds.clamp(60, 86_400) as i64);
        let mut claims = Vec::new();
        let mut warnings = Vec::new();
        for scope in request.scopes {
            let mut statement = tx.prepare(
                // DISTINCT because the alias is deliberately non-unique: one
                // intent may hold several claims that share it, and each
                // duplicate row would otherwise persist and report the same
                // overlap again.
                "SELECT DISTINCT intent_id FROM claims
                 WHERE canonical_scope = ?1 AND status = 'ACTIVE'
                 AND lease_expires_at > ?2 AND intent_id <> ?3",
            )?;
            let existing = statement
                .query_map(
                    params![scope.canonical(), now.to_rfc3339(), intent.id],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            for other_intent in existing {
                let warning = conflict::claim_overlap_conflict(&intent.id, &other_intent, &scope);
                warnings.push(persist_conflict(&tx, &warning, Some(&agent.id))?);
            }
            // Claiming a scope this intent already holds renews the lease in
            // place. Stacking a second row would leave the same scope claimed
            // twice, overstating what is held and making `status` misleading.
            let existing_claim: Option<(String, String)> = tx
                .query_row(
                    "SELECT id, created_at FROM claims
                     WHERE intent_id = ?1 AND precise_scope = ?2 AND status = 'ACTIVE'
                     ORDER BY created_at DESC LIMIT 1",
                    params![intent.id, scope.precise()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let renewed = existing_claim.is_some();
            let claim = Claim {
                id: existing_claim
                    .as_ref()
                    .map(|(claim_id, _)| claim_id.clone())
                    .unwrap_or_else(|| id("clm")),
                agent_id: agent.id.clone(),
                intent_id: intent.id.clone(),
                scope: scope.clone(),
                status: "ACTIVE".to_string(),
                reason: request.reason.clone(),
                lease_expires_at: expires.to_rfc3339(),
                created_at: existing_claim
                    .map(|(_, created_at)| created_at)
                    .unwrap_or_else(|| now.to_rfc3339()),
            };
            if renewed {
                // The scope is rewritten too. Renewal matches on the precise
                // identity, which folds separator and case spellings together,
                // so a renewal can legitimately arrive spelled differently from
                // the row it renews. Leaving the stored spelling alone left the
                // table disagreeing with both the response and the graph, which
                // carry the spelling the caller just used.
                tx.execute(
                    "UPDATE claims SET lease_expires_at = ?2, reason = ?3,
                     scope_kind = ?4, scope_key = ?5, canonical_scope = ?6
                     WHERE id = ?1",
                    params![
                        claim.id,
                        claim.lease_expires_at,
                        claim.reason,
                        claim.scope.kind,
                        claim.scope.key,
                        claim.scope.canonical(),
                    ],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO claims(id, agent_id, intent_id, scope_kind, scope_key,
                     canonical_scope, precise_scope, status, reason, lease_expires_at,
                     created_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        claim.id,
                        claim.agent_id,
                        claim.intent_id,
                        claim.scope.kind,
                        claim.scope.key,
                        claim.scope.canonical(),
                        claim.scope.precise(),
                        claim.status,
                        claim.reason,
                        claim.lease_expires_at,
                        claim.created_at,
                    ],
                )?;
            }
            let intent_node =
                Store::upsert_node(&tx, "Intent", &intent.id, &intent.summary, &json!({}))?;
            let claim_node = Store::upsert_node(
                &tx,
                "Claim",
                &claim.id,
                &scope.canonical(),
                &serde_json::to_value(&claim)?,
            )?;
            let scope_kind = if scope.kind == "symbol" {
                "Symbol"
            } else {
                "Scope"
            };
            let scope_node = Store::upsert_node(
                &tx,
                scope_kind,
                &scope.canonical(),
                &scope.key,
                &serde_json::to_value(&scope)?,
            )?;
            Store::link_nodes(&tx, &intent_node, &claim_node, "MAKES_CLAIM", &json!({}))?;
            Store::link_nodes(&tx, &claim_node, &scope_node, "CLAIMS", &json!({}))?;
            for dependency in &intent.depends_on {
                let dependency_node = Store::upsert_node(
                    &tx,
                    "Dependency",
                    dependency,
                    dependency,
                    &json!({ "target": dependency }),
                )?;
                Store::link_nodes(
                    &tx,
                    &scope_node,
                    &dependency_node,
                    "AFFECTS_DEPENDENCY",
                    &json!({}),
                )?;
            }
            Store::append_event(
                &tx,
                "claim.created",
                "Claim",
                &claim.id,
                Some(&agent.id),
                &serde_json::to_value(&claim)?,
            )?;
            claims.push(claim);
        }
        if intent.status == "INTENT" {
            transition_intent(&tx, &intent.id, &agent.id, "INTENT", "CLAIMED")?;
        }
        tx.commit()?;
        Ok(ClaimOutcome {
            claims,
            warnings,
            advisory_only: true,
            scope_warnings: operation_warnings,
        })
    }

    pub fn start_work(&self, agent_id: &str, intent_id: &str) -> Result<Intent> {
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let intent = intent_by_id(&tx, intent_id)?;
        if intent.agent_id != agent_id {
            return Err(ownership_refusal(
                &tx,
                &intent,
                agent_id,
                "an agent may only start its own intent",
                None,
            )?);
        }
        require_state(&intent.status, &["CLAIMED"], "start work")?;
        touch_agent(&tx, agent_id)?;
        note_intent_activity(&tx, intent_id, agent_id)?;
        transition_intent(&tx, intent_id, agent_id, "CLAIMED", "IN_PROGRESS")?;
        let warnings = record_proceeded_past_findings(
            &tx,
            &intent,
            "start_work",
            None,
            unassessed_findings(&tx, intent_id),
        )?;
        let mut started = intent_by_id(&tx, intent_id)?;
        started.open_conflicts = Some(open_conflicts_for_intent(&tx, intent_id)?);
        started.warnings = warnings;
        tx.commit()?;
        Ok(started)
    }

    /// Mark one of your own intents as finished work waiting on a person: a
    /// review, or a human commit.
    ///
    /// Finished work left open used to read as stopped once its lease lapsed
    /// and its agent went quiet, so findings below HIGH against it were
    /// dropped and another agent could adopt it while it sat in review. Marked
    /// work is never stopped: findings against it are recorded, later agents
    /// see it in `related_work` as waiting, and adoption refuses it. The mark
    /// is an `intent.waiting` event, not a lifecycle state, so the intent keeps
    /// its status. It lasts until the owner resumes the work
    /// ([`Foremerge::resume_work`], or a claim on it), or the intent is
    /// committed or discarded. Once accepted, the intent waits as accepted
    /// work instead.
    /// Marking again replaces the reason and restarts the wait.
    pub fn mark_waiting(
        &self,
        agent_id: &str,
        intent_id: &str,
        reason: &str,
    ) -> Result<IntentDetail> {
        let reason = reason.trim();
        if reason.is_empty() {
            bail!(
                "INVALID_INPUT: marking work as waiting on a human requires a reason, which other agents are shown"
            );
        }
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let agent = agent_by_id(&tx, agent_id)?;
        let intent = intent_by_id(&tx, intent_id)?;
        if intent.agent_id != agent.id {
            bail!("FORBIDDEN: an agent may only mark its own intent as waiting on a human");
        }
        if intent.status == "ACCEPTED" {
            bail!(
                "INVALID_TRANSITION: intent {intent_id} is ACCEPTED, which already counts as waiting on a human until its landing commit is recorded with record_commit; there is nothing to mark"
            );
        }
        require_state(
            &intent.status,
            WAITABLE_INTENT_STATES,
            "mark as waiting on a human",
        )?;
        touch_agent(&tx, &agent.id)?;
        note_intent_activity(&tx, intent_id, &agent.id)?;
        Store::append_event(
            &tx,
            "intent.waiting",
            "Intent",
            intent_id,
            Some(&agent.id),
            &json!({ "reason": reason, "status": intent.status }),
        )?;
        let detail = intent_detail(&tx, intent_id)?;
        tx.commit()?;
        Ok(detail)
    }

    /// End a wait its owner marked with [`Foremerge::mark_waiting`]: the owner
    /// is working on the intent again. Claiming the intent's scopes does the
    /// same for an intent that can still be claimed. Accepted work cannot be
    /// resumed; its wait ends when the landing commit is recorded.
    pub fn resume_work(&self, agent_id: &str, intent_id: &str) -> Result<IntentDetail> {
        self.end_wait(Some(agent_id), intent_id)
    }

    /// End a marked wait as a person at the CLI, for work whose owner will
    /// not come back to resume it. Unlike the owner's resume this records no
    /// activity: the intent is judged from what last happened on it, so work
    /// nobody has touched for two hours becomes stopped work, which another
    /// agent may adopt. The MCP and HTTP surfaces do not offer it.
    pub fn clear_wait_as_human(&self, intent_id: &str) -> Result<IntentDetail> {
        self.end_wait(None, intent_id)
    }

    fn end_wait(&self, actor: Option<&str>, intent_id: &str) -> Result<IntentDetail> {
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let intent = intent_by_id(&tx, intent_id)?;
        if let Some(agent_id) = actor {
            let agent = agent_by_id(&tx, agent_id)?;
            if intent.agent_id != agent.id {
                bail!("FORBIDDEN: an agent may only resume its own intent");
            }
        }
        match waiting_on_human(&tx, intent_id)? {
            None => bail!(
                "INVALID_TRANSITION: intent {intent_id} is not marked as waiting on a human, so there is nothing to resume"
            ),
            Some(waiting) if waiting.source == WaitingSource::Accepted => bail!(
                "INVALID_TRANSITION: intent {intent_id} is ACCEPTED; it waits for its landing commit, which record_commit records, and cannot be resumed"
            ),
            Some(_) => {}
        }
        match actor {
            Some(agent_id) => {
                touch_agent(&tx, agent_id)?;
                note_intent_activity(&tx, intent_id, agent_id)?;
            }
            None => refresh_intent_node(&tx, intent_id)?,
        }
        Store::append_event(
            &tx,
            "intent.resumed",
            "Intent",
            intent_id,
            actor,
            &json!({ "by": if actor.is_some() { "resume" } else { "human" } }),
        )?;
        let detail = intent_detail(&tx, intent_id)?;
        tx.commit()?;
        Ok(detail)
    }

    pub fn query_work(&self, mut query: WorkQuery) -> Result<Vec<WorkItem>> {
        query.scope = query.scope.map(|scope| scope.normalized()).transpose()?;
        // An empty answer reads as "nobody is working on this", so a status
        // no intent can have is refused rather than matched against nothing.
        if let Some(status) = query.status.as_deref() {
            ensure_known_status(status, INTENT_STATUS_ORDER, "an intent")?;
        }
        let conn = self.store.lock()?;
        if let Some(scope) = query.scope.as_ref() {
            if let Some((key, operation)) = restated_operation(scope) {
                if !scope_is_declared(&conn, scope)? {
                    return Err(restated_operation_error(
                        scope,
                        key,
                        operation,
                        "a work query",
                    ));
                }
            }
        }
        let limit = query.limit.clamp(1, 500);
        let mut sql = "SELECT i.id FROM intents i WHERE 1 = 1".to_string();
        let mut bindings = Vec::<rusqlite::types::Value>::new();
        if let Some(agent_id) = query.agent_id {
            bindings.push(agent_id.into());
            sql.push_str(&format!(" AND i.agent_id = ?{}", bindings.len()));
        }
        if let Some(status) = query.status {
            bindings.push(status.to_uppercase().into());
            sql.push_str(&format!(" AND i.status = ?{}", bindings.len()));
        }
        if query.open {
            sql.push_str(" AND i.status NOT IN ('COMMITTED', 'DISCARDED')");
        }
        if let Some(scope) = query.scope {
            bindings.push(scope.canonical().into());
            let parameter = bindings.len();
            sql.push_str(&format!(
                " AND i.id IN (
                   SELECT s.intent_id FROM intent_scopes s
                   WHERE s.canonical_scope = ?{parameter}
                   UNION
                   SELECT c.intent_id FROM claims c
                   WHERE c.canonical_scope = ?{parameter}
                 )"
            ));
        }
        bindings.push((limit as i64).into());
        sql.push_str(&format!(
            " ORDER BY i.created_at DESC, i.id DESC LIMIT ?{}",
            bindings.len()
        ));
        let mut statement = conn.prepare_cached(&sql)?;
        let ids = statement
            .query_map(rusqlite::params_from_iter(bindings.iter()), |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let selected_ids = ids.iter().map(String::as_str).collect::<HashSet<_>>();
        let mut reverse_dependencies = HashMap::<String, Vec<String>>::new();
        let mut dependents_statement =
            conn.prepare_cached("SELECT id, depends_on_json FROM intents ORDER BY created_at, id")?;
        let dependent_rows = dependents_statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in dependent_rows {
            let (candidate_id, dependencies) = row?;
            let dependencies: Vec<String> = serde_json::from_str(&dependencies)
                .context("CORRUPT_STORE: invalid intent dependency JSON")?;
            for dependency in dependencies {
                if selected_ids.contains(dependency.as_str()) {
                    reverse_dependencies
                        .entry(dependency)
                        .or_default()
                        .push(candidate_id.clone());
                }
            }
        }
        drop(dependents_statement);

        let mut items = Vec::new();
        for intent_id in ids {
            let intent = intent_by_id(&conn, &intent_id)?;
            let claims = claims_for_intent(&conn, &intent_id)?;
            let latest_changeset_id: Option<String> = {
                let mut latest = conn.prepare_cached(
                    "SELECT id FROM changesets WHERE intent_id = ?1 AND status <> 'SUPERSEDED'
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                )?;
                latest
                    .query_row([&intent_id], |row| row.get(0))
                    .optional()?
            };
            let latest_changeset = latest_changeset_id
                .as_deref()
                .map(|id| changeset_by_id(&conn, id))
                .transpose()?;
            let dependents = reverse_dependencies.remove(&intent_id).unwrap_or_default();
            let open_conflicts: i64 = {
                let mut conflicts = conn.prepare_cached(
                    "SELECT COUNT(*) FROM conflicts WHERE status IN ('OPEN', 'COORDINATING')
                     AND (source_intent_id = ?1 OR target_intent_id = ?1)",
                )?;
                conflicts.query_row([&intent_id], |row| row.get(0))?
            };
            items.push(WorkItem {
                agent: agent_by_id(&conn, &intent.agent_id)?,
                intent,
                claims,
                latest_changeset_id,
                latest_changeset,
                dependents,
                open_conflicts: open_conflicts as usize,
            });
        }
        Ok(items)
    }

    pub fn check_conflicts(&self, mut request: ConflictCheckRequest) -> Result<ConflictReport> {
        if let Some(text) = request.intent.as_deref() {
            // An intent id passed as free-form intent text would be compared
            // as prose and silently return a false all-clear.
            if looks_like_intent_id(text.trim()) {
                bail!(
                    "INVALID_INPUT: '{}' is an intent id, not free-form intent text; pass it as intent_id (CLI: --intent-id) so the persisted intent is checked",
                    text.trim()
                );
            }
        }
        request.scopes = normalize_scopes(request.scopes)?;
        // One read transaction, so the findings, the candidate count and
        // `as_of_event` all describe the same ledger state even while other
        // processes write to it.
        let mut conn = self.store.lock()?;
        let tx = conn.transaction()?;
        let conn = &tx;
        if let Some(intent_id) = request.intent_id.as_deref() {
            if request.scopes.is_empty() {
                intent_by_id(conn, intent_id)?;
                let checked_intents = active_candidates(conn, Some(intent_id))?.len();
                let mut statement = conn.prepare(
                    "SELECT id FROM conflicts
                     WHERE status IN ('OPEN', 'COORDINATING')
                     AND (source_intent_id = ?1 OR target_intent_id = ?1)
                     ORDER BY detected_at DESC, id",
                )?;
                let ids = statement
                    .query_map([intent_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(statement);
                let conflicts = ids
                    .iter()
                    .map(|id| conflict_by_id(conn, id))
                    .collect::<Result<Vec<_>>>()?;
                let blocking = conflicts.iter().any(|value| value.severity == "HIGH");
                let as_of_event = latest_event_seq(conn)?;
                return Ok(ConflictReport {
                    conflicts,
                    checked_intents,
                    blocking,
                    policy: "Warnings are explainable and advisory during intent/claim; unresolved HIGH conflicts gate acceptance."
                        .to_string(),
                    ephemeral: false,
                    as_of_event,
                    stopped_work: Vec::new(),
                });
            }
        }
        // From here on the comparison runs in memory: an ad-hoc summary, or a
        // persisted intent with replacement scopes. Neither is recorded.
        // A persisted intent's owner and task, for the rule publish_intent
        // applies to an agent's own overlapping intents on one task.
        let mut owner_and_task = None;
        let source = if let Some(intent_id) = request.intent_id.as_deref() {
            let intent = intent_by_id(conn, intent_id)?;
            owner_and_task = Some((intent.agent_id.clone(), intent.task_id.clone()));
            IntentCandidate {
                id: intent.id,
                summary: intent.summary,
                scopes: if request.scopes.is_empty() {
                    intent.scopes
                } else {
                    request.scopes
                },
            }
        } else {
            IntentCandidate {
                id: format!("adhoc_{}", Uuid::new_v4().simple()),
                summary: request.intent.ok_or_else(|| {
                    anyhow::anyhow!("INVALID_INPUT: provide intent_id or intent text")
                })?,
                scopes: request.scopes,
            }
        };
        let candidates = active_candidates(conn, Some(&source.id))?;
        let as_of_event = latest_event_seq(conn)?;
        let checked_intents = candidates.len();
        let mut conflicts = Vec::new();
        let mut stopped_work = Vec::new();
        for candidate in candidates {
            let detected = conflict::detect_pair(&source, &candidate);
            if detected.is_empty() {
                continue;
            }
            // The same rules publish_intent applies, so a what-if check
            // predicts what publishing would record.
            if let Some((agent_id, task_id)) = owner_and_task.as_ref() {
                if same_agent_and_task(conn, &candidate.id, agent_id, task_id)? {
                    continue;
                }
            }
            let owner_stopped = owner_stopped_since(conn, &candidate.id)?.is_some();
            let before = conflicts.len();
            let found = detected.len();
            for mut finding in detected {
                if owner_stopped && !records_against_stopped_work(&finding) {
                    continue;
                }
                finding.id = id("eph");
                if let Some(evidence) = finding.evidence.as_object_mut() {
                    evidence.insert("ephemeral".to_string(), Value::Bool(true));
                }
                conflicts.push(finding);
            }
            if conflicts.len() - before < found {
                stopped_work.push(candidate.id);
            }
        }
        let blocking = conflicts.iter().any(|value| value.severity == "HIGH");
        Ok(ConflictReport {
            conflicts,
            checked_intents,
            blocking,
            policy: "Warnings are explainable and advisory during intent/claim; unresolved HIGH conflicts gate acceptance."
                .to_string(),
            ephemeral: true,
            as_of_event,
            stopped_work,
        })
    }

    pub fn publish_changeset(&self, request: PublishChangeSetRequest) -> Result<ChangeSet> {
        let prepared = self.prepare_changeset(request)?;
        self.commit_changeset(prepared)
    }

    /// Everything publication does before it takes the write lock: the
    /// ownership and state pre-checks, the Git snapshot and the provenance
    /// built from it. None of it is authoritative. The snapshot can take a
    /// long time, and anything read here may have changed by the time
    /// [`Foremerge::commit_changeset`] runs, which is why that phase checks
    /// ownership and state again.
    fn prepare_changeset(&self, mut request: PublishChangeSetRequest) -> Result<PreparedChangeSet> {
        if request.summary.trim().is_empty() {
            bail!("INVALID_INPUT: changeset summary is required");
        }
        if !request.provenance.is_object() {
            bail!("INVALID_INPUT: ChangeSet provenance must be a JSON object");
        }
        let agent;
        let intent;
        {
            let conn = self.store.lock()?;
            agent = agent_by_id(&conn, &request.agent_id)?;
            intent = intent_by_id(&conn, &request.intent_id)?;
            if intent.agent_id != agent.id {
                return Err(ownership_refusal(
                    &conn,
                    &intent,
                    &agent.id,
                    "an agent may only publish a ChangeSet for its own intent",
                    None,
                )?);
            }
        }
        require_state(
            &intent.status,
            &["CLAIMED", "IN_PROGRESS", "PROVISIONAL", "VALIDATED"],
            "publish a ChangeSet revision",
        )?;
        let mut worktree = request
            .worktree
            .clone()
            .or_else(|| agent.worktree.clone())
            .map(PathBuf::from)
            .unwrap_or(std::env::current_dir()?);
        let snapshot = git::snapshot(&worktree).map_err(|error| {
            let context = format!(
                "snapshot worktree {}; ChangeSets require a Git worktree",
                worktree.display()
            );
            // A path that is not a worktree is the caller's to fix, so its
            // code stays in front where agents and the CLI read it.
            match format!("{error:#}").strip_prefix("INVALID_INPUT: ") {
                Some(cause) => anyhow::anyhow!("INVALID_INPUT: {context}: {cause}"),
                None => error.context(context),
            }
        })?;
        worktree = canonical_path(&snapshot.root);
        if let Some(registered_worktree) = agent.worktree.as_deref() {
            let registered = git::discover(registered_worktree)?;
            if canonical_path(&registered.common_dir) != canonical_path(&snapshot.common_dir) {
                bail!(
                    "INVALID_INPUT: ChangeSet worktree must belong to the agent's registered Git repository"
                );
            }
        }
        if request.files.is_empty() {
            request.files = snapshot.changed_files.clone();
        }
        let symbol_inference = if request.symbols.is_empty() {
            match git::infer_symbols_report(&worktree) {
                Ok(report) => {
                    request.symbols = report.symbols.clone();
                    json!({
                        "source": "git_diff",
                        "truncated": report.truncated,
                        "captured_bytes": report.captured_bytes,
                        "total_bytes": report.total_bytes,
                    })
                }
                Err(error) => json!({
                    "source": "git_diff",
                    "error": format!("{error:#}"),
                    "truncated": false,
                }),
            }
        } else {
            json!({ "source": "caller", "truncated": false })
        };
        // Resolve the candidate commit and its true diff base. Recording the
        // candidate itself as base (the pre-0.2.0 behavior for `--git-ref
        // HEAD` on a clean worktree) produced a self-referential base and the
        // hash of an empty diff, which is vacuous provenance.
        let candidate = match request.git_ref.as_deref() {
            Some(reference) => Some(git::verify_ref(&worktree, reference)?),
            None => snapshot.head.clone(),
        };
        let (base_ref, base_resolution, diff_hash) = match (
            candidate.as_deref(),
            request.base_ref.as_deref(),
        ) {
            (None, Some(_)) => bail!(
                "INVALID_INPUT: base_ref requires a candidate commit, and this worktree has no commits yet"
            ),
            (None, None) => (None, "unborn_worktree", snapshot.diff_hash.clone()),
            (Some(commit), Some(base)) => {
                let base = git::verify_ref(&worktree, base)?;
                if base == commit {
                    bail!(
                        "INVALID_INPUT: base_ref must not resolve to the candidate commit itself; the base is the commit the candidate is diffed against (the candidate's first parent is used when base_ref is omitted)"
                    );
                }
                let hash = git::diff_patch_hash(&worktree, &base, commit)?;
                (Some(base), "caller_supplied", hash)
            }
            (Some(commit), None) => match git::first_parent(&worktree, commit)? {
                Some(parent) => {
                    let hash = git::diff_patch_hash(&worktree, &parent, commit)?;
                    (Some(parent), "first_parent", hash)
                }
                None if git::is_shallow(&worktree)? => {
                    // A shallow clone reports its boundary commits without
                    // parents even though the real history has them.
                    // Recording root_commit would be false provenance and an
                    // empty-tree diff would hash the entire tree, so fall
                    // back to the snapshot content hash and say so.
                    (None, "shallow_boundary", snapshot.diff_hash.clone())
                }
                None => {
                    let empty_tree = git::empty_tree_id(&worktree)?;
                    let hash = git::diff_patch_hash(&worktree, &empty_tree, commit)?;
                    (None, "root_commit", hash)
                }
            },
        };
        let scope_check = ScopeCheck::compare(
            &intent.scopes,
            scope_check_changed_files(
                &worktree,
                candidate.as_deref(),
                base_ref.as_deref(),
                base_resolution,
                &snapshot.changed_files,
            ),
        );
        let now = Utc::now().to_rfc3339();
        let provenance = json!({
            "agent": {
                "id": agent.id,
                "name": agent.name,
                "model": agent.model,
                "capabilities": agent.capabilities,
            },
            "task": {
                "id": intent.task_id,
                "title": intent.task,
            },
            "intent": {
                "id": intent.id,
                "summary": intent.summary,
                "rationale": intent.rationale,
                "scopes": intent.scopes,
                "metadata": intent.metadata,
            },
            "git": {
                "worktree": worktree,
                "branch": snapshot.branch,
                "head": snapshot.head,
                "tree": snapshot.tree,
                "candidate": candidate,
                "base_ref": base_ref,
                "base_resolution": base_resolution,
                "diff_hash": diff_hash,
                "dirty": snapshot.dirty,
                "changed_files": snapshot.changed_files,
                "excluded_paths": snapshot.excluded_paths,
                "exclusion_ruleset_digest": snapshot.exclusion_ruleset_digest,
                "symbol_inference": symbol_inference,
            },
            "declared": request.provenance,
            "scope_check": scope_check,
            "captured_at": now,
        });
        let changeset = ChangeSet {
            id: id("chg"),
            agent_id: agent.id.clone(),
            task_id: intent.task_id.clone(),
            intent_id: intent.id.clone(),
            summary: request.summary.trim().to_string(),
            files: request.files,
            symbols: request.symbols,
            contracts: request.contracts,
            dependencies: request.dependencies,
            tests: request.tests,
            decisions: request.decisions,
            provenance,
            base_ref,
            git_ref: request.git_ref.or(snapshot.head.clone()),
            accepted_commit: None,
            integration_commit: None,
            supersedes_changeset_id: None,
            fingerprint: snapshot.fingerprint,
            status: "PROVISIONAL".to_string(),
            acceptance_verification: None,
            acceptance_reason: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            open_conflicts: None,
            warnings: Vec::new(),
        };
        // Uncommitted work is still this ChangeSet's code, so a dirty worktree
        // is compared as it stands.
        let added = changeset
            .base_ref
            .as_deref()
            .and_then(|base| {
                match candidate.as_deref().filter(|_| !snapshot.dirty) {
                    // Only this branch's own commits: code merged in from the
                    // main line or another agent's branch is not this work's.
                    Some(commit) => {
                        git::own_added_lines(&worktree, base, commit, snapshot.branch.as_deref())
                            .ok()
                    }
                    None => git::added_lines_with_places(&worktree, base, None).ok(),
                }
            })
            .map(CodeIndex::new)
            .unwrap_or_default();
        let written = if changes_a_name(&intent.scopes) {
            self.code_in_open_work(&agent.id)
        } else {
            Vec::new()
        };
        Ok(PreparedChangeSet {
            agent,
            intent,
            changeset,
            worktree,
            common_dir: snapshot.common_dir,
            now,
            added,
            written,
        })
    }

    /// The write phase of publication. Ownership is checked again here, inside
    /// the transaction, because the intent can be adopted while the snapshot
    /// runs. The pre-check alone would let an agent whose work was just handed
    /// over record a ChangeSet under its own id against an intent it no longer
    /// owns.
    fn commit_changeset(&self, prepared: PreparedChangeSet) -> Result<ChangeSet> {
        let PreparedChangeSet {
            agent,
            intent,
            mut changeset,
            worktree,
            common_dir,
            now,
            added,
            written,
        } = prepared;
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        bind_repository(&tx, &common_dir)?;
        touch_agent(&tx, &agent.id)?;
        let fresh_intent = intent_by_id(&tx, &intent.id)?;
        if fresh_intent.agent_id != agent.id {
            let reason = adoption_from(&tx, &intent.id, &agent.id)?
                .map(|adoption| format!(" The adopter's reason: \"{}\".", adoption.reason))
                .unwrap_or_default();
            bail!(
                "STATE_RACE: intent {} was adopted by {} while this ChangeSet was being prepared, so {} no longer owns it and nothing was published.{reason} Retrying will not help: coordinate with the new owner, or publish a new intent for this work.",
                intent.id,
                fresh_intent.agent_id,
                agent.id
            );
        }
        require_state(
            &fresh_intent.status,
            &["CLAIMED", "IN_PROGRESS", "PROVISIONAL", "VALIDATED"],
            "publish a ChangeSet revision",
        )?;
        // Publishing does not end a wait on a person: a revision answering a
        // review is still in review.
        note_intent_activity(&tx, &intent.id, &agent.id)?;
        if fresh_intent.status == "CLAIMED" {
            transition_intent(&tx, &intent.id, &agent.id, "CLAIMED", "IN_PROGRESS")?;
        }
        changeset.supersedes_changeset_id = tx
            .query_row(
                "SELECT id FROM changesets WHERE intent_id = ?1 AND status <> 'SUPERSEDED'
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                [&intent.id],
                |row| row.get(0),
            )
            .optional()?;
        if matches!(fresh_intent.status.as_str(), "PROVISIONAL" | "VALIDATED") {
            let previous = changeset
                .supersedes_changeset_id
                .as_deref()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "STATE_RACE: intent {} has no current ChangeSet to supersede",
                        intent.id
                    )
                })?;
            let changed = tx.execute(
                "UPDATE changesets SET status = 'SUPERSEDED', updated_at = ?2
                 WHERE id = ?1 AND status IN ('PROVISIONAL', 'VALIDATED')",
                params![previous, now],
            )?;
            if changed != 1 {
                bail!("STATE_RACE: current ChangeSet changed before revision publication");
            }
            refresh_changeset_node(&tx, previous)?;
        }
        tx.execute(
            "INSERT INTO changesets(id, agent_id, task_id, intent_id, summary, files_json,
             symbols_json, contracts_json, dependencies_json, tests_json, decisions_json,
             provenance_json, base_ref, git_ref, supersedes_changeset_id, worktree, fingerprint,
             status, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
             ?16, ?17, ?18, ?19, ?20)",
            params![
                changeset.id,
                changeset.agent_id,
                changeset.task_id,
                changeset.intent_id,
                changeset.summary,
                to_json(&changeset.files)?,
                to_json(&changeset.symbols)?,
                to_json(&changeset.contracts)?,
                to_json(&changeset.dependencies)?,
                to_json(&changeset.tests)?,
                to_json(&changeset.decisions)?,
                to_json(&changeset.provenance)?,
                changeset.base_ref,
                changeset.git_ref,
                changeset.supersedes_changeset_id,
                worktree.to_string_lossy(),
                changeset.fingerprint,
                changeset.status,
                changeset.created_at,
                changeset.updated_at,
            ],
        )?;
        let intent_node =
            Store::upsert_node(&tx, "Intent", &intent.id, &intent.summary, &json!({}))?;
        let changeset_node = Store::upsert_node(
            &tx,
            "ChangeSet",
            &changeset.id,
            &changeset.summary,
            &serde_json::to_value(&changeset)?,
        )?;
        Store::link_nodes(&tx, &intent_node, &changeset_node, "PRODUCES", &json!({}))?;
        let provenance_node = Store::upsert_node(
            &tx,
            "Provenance",
            &format!("{}:provenance", changeset.id),
            "ChangeSet provenance",
            &changeset.provenance,
        )?;
        Store::link_nodes(
            &tx,
            &changeset_node,
            &provenance_node,
            "HAS_PROVENANCE",
            &json!({}),
        )?;
        for (index, test) in changeset.tests.iter().enumerate() {
            let test_key = format!("{}:reported-test:{index}", changeset.id);
            let test_node = Store::upsert_node(
                &tx,
                "Test",
                &test_key,
                &test.command,
                &serde_json::to_value(test)?,
            )?;
            let result_node = Store::upsert_node(
                &tx,
                "Result",
                &format!("{test_key}:result"),
                &test.status,
                &serde_json::to_value(test)?,
            )?;
            Store::link_nodes(&tx, &changeset_node, &test_node, "REPORTS_TEST", &json!({}))?;
            Store::link_nodes(&tx, &test_node, &result_node, "HAS_RESULT", &json!({}))?;
        }
        for (index, decision) in changeset.decisions.iter().enumerate() {
            let decision_id = id("dec");
            tx.execute(
                "INSERT INTO decisions(id, changeset_id, intent_id, title, rationale,
                 alternatives_json, provenance_json, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    decision_id,
                    changeset.id,
                    changeset.intent_id,
                    decision.title,
                    decision.rationale,
                    to_json(&decision.alternatives)?,
                    to_json(&changeset.provenance)?,
                    now,
                ],
            )?;
            let decision_node = Store::upsert_node(
                &tx,
                "Decision",
                &format!("{}:{index}", changeset.id),
                &decision.title,
                &serde_json::to_value(decision)?,
            )?;
            Store::link_nodes(
                &tx,
                &changeset_node,
                &decision_node,
                "RECORDS_DECISION",
                &json!({}),
            )?;
        }
        match fresh_intent.status.as_str() {
            "CLAIMED" | "IN_PROGRESS" => {
                transition_intent(&tx, &intent.id, &agent.id, "IN_PROGRESS", "PROVISIONAL")?
            }
            "PROVISIONAL" | "VALIDATED" => {
                tx.execute(
                    "UPDATE intents SET status = 'PROVISIONAL', version = version + 1, updated_at = ?2 WHERE id = ?1",
                    params![intent.id, now],
                )?;
                Store::append_event(
                    &tx,
                    "changeset.revised",
                    "ChangeSet",
                    &changeset.id,
                    Some(&agent.id),
                    &json!({
                        "supersedes": changeset.supersedes_changeset_id,
                        "invalidated_state": fresh_intent.status,
                        "new_state": "PROVISIONAL"
                    }),
                )?;
                refresh_intent_node(&tx, &intent.id)?;
            }
            _ => unreachable!("state checked above"),
        }
        Store::append_event(
            &tx,
            "changeset.published",
            "ChangeSet",
            &changeset.id,
            Some(&agent.id),
            &serde_json::to_value(&changeset)?,
        )?;
        let dependencies =
            record_changed_dependencies(&tx, &fresh_intent, &agent, Some(&added), &written)?;
        changeset.warnings = dependencies.warnings;
        // Populate the conflict snapshot after the stored record and event
        // were serialized: it is response-only visibility for the publisher,
        // covering conflicts other agents created since this intent published.
        changeset.open_conflicts = Some(open_conflicts_for_intent(&tx, &intent.id)?);
        tx.commit()?;
        Ok(changeset)
    }

    /// Validate with a check from the trusted registry. This is the entry point
    /// for the MCP and HTTP surfaces, whose callers choose which registered
    /// check runs but never its argument vector.
    pub async fn validate_changeset_with_check(
        &self,
        changeset_id: &str,
        request: CheckValidationRequest,
    ) -> Result<Validation> {
        let service = self.clone();
        let name = request.check;
        let check = blocking(move || service.trusted_check(&name)).await?;
        self.validate_changeset(
            changeset_id,
            ValidationRequest {
                command: check.command,
                worktree: None,
                timeout_seconds: check.timeout_seconds,
            },
        )
        .await
    }

    pub async fn validate_changeset(
        &self,
        changeset_id: &str,
        request: ValidationRequest,
    ) -> Result<Validation> {
        if request.command.is_empty() || request.command[0].trim().is_empty() {
            bail!("INVALID_INPUT: validation command must be a non-empty argv array");
        }
        let service = self.clone();
        let changeset_id_owned = changeset_id.to_string();
        let load_service = service.clone();
        let (changeset, recorded_worktree) = blocking(move || {
            let conn = load_service.store.lock()?;
            let changeset = changeset_by_id(&conn, &changeset_id_owned)?;
            let recorded_worktree = conn.query_row(
                "SELECT worktree FROM changesets WHERE id = ?1",
                [&changeset_id_owned],
                |row| row.get::<_, Option<String>>(0),
            )?;
            Ok((changeset, recorded_worktree))
        })
        .await?;
        require_state(&changeset.status, &["PROVISIONAL", "VALIDATED"], "validate")?;
        let worktree = request
            .worktree
            .or_else(|| recorded_worktree.clone())
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("INVALID_INPUT: validation requires a worktree"))?;
        let snapshot_worktree = worktree.clone();
        let repository_service = service.clone();
        let current = blocking(move || {
            let current = git::snapshot(&snapshot_worktree)?;
            ensure_validation_root(&snapshot_worktree, &current.root)?;
            if let Some(recorded_worktree) = recorded_worktree.as_deref() {
                let recorded_repo = git::discover(recorded_worktree)?;
                if canonical_path(&recorded_repo.common_dir)
                    != canonical_path(&current.common_dir)
                {
                    bail!(
                        "INVALID_INPUT: validation worktree must belong to the ChangeSet's Git repository"
                    );
                }
            }
            let conn = repository_service.store.lock()?;
            ensure_repository_matches(&conn, &current.common_dir)?;
            Ok(current)
        })
        .await?;
        if current.fingerprint != changeset.fingerprint {
            bail!(
                "STALE_CHANGESET: worktree fingerprint changed after ChangeSet publication{}; publish a new ChangeSet",
                fingerprint_diagnostic(&changeset, &current)
            );
        }
        // Exclusions exist so a check may CREATE generated files without
        // invalidating its own fingerprint. A file already present when the
        // command starts is different: the command may consume it, so a pass
        // could depend on content that is not in the candidate commit and is
        // not covered by the fingerprint. Requiring a clean start means every
        // excluded path observed afterwards was produced by this run.
        if !current.excluded_paths.is_empty() {
            bail!(
                "CHECK_FAILED: excluded generated files are already present, so validation could consume content that is not in the candidate commit; remove them and validate again (this does not change the fingerprint): {}",
                current.excluded_paths.join(", ")
            );
        }

        // A run is activity on its intent from the moment it starts, not only
        // once it finishes. Counted only at the end, a long check left its
        // intent looking stopped while it ran, and another agent could adopt
        // the work mid-run. The timeout cap is shorter than the stopped-work
        // threshold (checked at compile time below), so one refresh here
        // covers the whole run. The lock is released before the command runs.
        let activity_service = service.clone();
        let activity_changeset = changeset.id.clone();
        blocking(move || {
            let mut conn = activity_service.store.lock()?;
            let tx = Store::immediate_tx(&mut conn)?;
            let (intent_id, owner): (String, String) = tx.query_row(
                "SELECT i.id, i.agent_id FROM changesets c JOIN intents i ON i.id = c.intent_id
                 WHERE c.id = ?1",
                [&activity_changeset],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            note_intent_activity(&tx, &intent_id, &owner)?;
            tx.commit()?;
            Ok(())
        })
        .await?;

        let run = run_check_command(
            &request.command,
            &current.root,
            request.timeout_seconds,
            &[],
        )
        .await?;
        let validation = Validation {
            id: id("val"),
            changeset_id: changeset.id.clone(),
            command: request.command,
            passed: run.passed,
            exit_code: run.exit_code,
            stdout: run.stdout,
            stderr: run.stderr,
            duration_ms: run.duration_ms,
            fingerprint: changeset.fingerprint.clone(),
            run_at: Utc::now().to_rfc3339(),
        };
        let final_worktree = worktree.clone();
        let final_snapshot = blocking(move || git::snapshot(&final_worktree)).await;
        let final_snapshot = match final_snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let attempt = ValidationAttempt {
                    id: validation.id.clone(),
                    changeset_id: validation.changeset_id.clone(),
                    command: validation.command.clone(),
                    passed: validation.passed,
                    exit_code: validation.exit_code,
                    stdout: validation.stdout.clone(),
                    stderr: validation.stderr.clone(),
                    duration_ms: validation.duration_ms,
                    expected_fingerprint: changeset.fingerprint.clone(),
                    observed_fingerprint: "unavailable".to_string(),
                    authoritative: false,
                    stale_reason: Some(format!("final snapshot failed: {error:#}")),
                    changed_files: current.changed_files.clone(),
                    excluded_paths: current.excluded_paths.clone(),
                    exclusion_ruleset_digest: current.exclusion_ruleset_digest.clone(),
                    run_at: validation.run_at.clone(),
                };
                let record_service = service.clone();
                let agent_id = changeset.agent_id.clone();
                blocking(move || {
                    record_service.record_unapplied_validation_attempt(&attempt, &agent_id)
                })
                .await?;
                bail!(
                    "STALE_CHANGESET: validation command finished but the final worktree snapshot failed; the non-authoritative attempt was retained: {error:#}"
                );
            }
        };
        let attempt = ValidationAttempt {
            id: validation.id.clone(),
            changeset_id: validation.changeset_id.clone(),
            command: validation.command.clone(),
            passed: validation.passed,
            exit_code: validation.exit_code,
            stdout: validation.stdout.clone(),
            stderr: validation.stderr.clone(),
            duration_ms: validation.duration_ms,
            expected_fingerprint: changeset.fingerprint.clone(),
            observed_fingerprint: final_snapshot.fingerprint.clone(),
            authoritative: false,
            stale_reason: None,
            changed_files: final_snapshot.changed_files.clone(),
            excluded_paths: final_snapshot.excluded_paths.clone(),
            exclusion_ruleset_digest: final_snapshot.exclusion_ruleset_digest.clone(),
            run_at: validation.run_at.clone(),
        };
        blocking(move || {
            service.apply_validation_attempt(changeset, validation, attempt, final_snapshot)
        })
        .await
    }

    fn record_unapplied_validation_attempt(
        &self,
        attempt: &ValidationAttempt,
        agent_id: &str,
    ) -> Result<()> {
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        insert_validation_attempt(&tx, attempt)?;
        Store::append_event(
            &tx,
            "validation.stale",
            "Result",
            &attempt.id,
            Some(agent_id),
            &validation_attempt_event(attempt),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn apply_validation_attempt(
        &self,
        changeset: ChangeSet,
        validation: Validation,
        mut attempt: ValidationAttempt,
        final_snapshot: git::GitSnapshot,
    ) -> Result<Validation> {
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let changeset_id = changeset.id.as_str();
        let fresh_changeset = changeset_by_id(&tx, changeset_id)?;
        let fresh_intent = intent_by_id(&tx, &changeset.intent_id)?;
        let latest_changeset_id: Option<String> = tx
            .query_row(
                "SELECT id FROM changesets WHERE intent_id = ?1 AND status <> 'SUPERSEDED'
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                [&changeset.intent_id],
                |row| row.get(0),
            )
            .optional()?;
        let expected_intent_state = match fresh_changeset.status.as_str() {
            "PROVISIONAL" => Some("PROVISIONAL"),
            "VALIDATED" => Some("VALIDATED"),
            _ => None,
        };
        let state_race = if latest_changeset_id.as_deref() != Some(changeset_id) {
            Some("a newer ChangeSet revision is current")
        } else if expected_intent_state.is_none() {
            Some("the ChangeSet left the validation-eligible state")
        } else if expected_intent_state != Some(fresh_intent.status.as_str()) {
            Some("the Intent and ChangeSet lifecycle states no longer agree")
        } else {
            None
        };
        if let Some(reason) = state_race {
            attempt.stale_reason = Some(reason.to_string());
            insert_validation_attempt(&tx, &attempt)?;
            Store::append_event(
                &tx,
                "validation.stale",
                "Result",
                &validation.id,
                Some(&changeset.agent_id),
                &validation_attempt_event(&attempt),
            )?;
            tx.commit()?;
            bail!("STATE_RACE: validation result was not applied because {reason}");
        }
        if final_snapshot.fingerprint != changeset.fingerprint {
            attempt.stale_reason = Some("worktree fingerprint changed while validation ran".into());
            insert_validation_attempt(&tx, &attempt)?;
            Store::append_event(
                &tx,
                "validation.stale",
                "Result",
                &validation.id,
                Some(&changeset.agent_id),
                &validation_attempt_event(&attempt),
            )?;
            tx.commit()?;
            bail!(
                "STALE_CHANGESET: worktree fingerprint changed while validation ran{}; the non-authoritative attempt was retained; clean generated artifacts or publish a new ChangeSet",
                fingerprint_diagnostic(&changeset, &final_snapshot)
            );
        }
        attempt.authoritative = true;
        insert_validation_attempt(&tx, &attempt)?;
        tx.execute(
            "INSERT INTO validations(id, changeset_id, command_json, passed, exit_code, stdout,
             stderr, duration_ms, fingerprint, run_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                validation.id,
                validation.changeset_id,
                to_json(&validation.command)?,
                validation.passed,
                validation.exit_code,
                validation.stdout,
                validation.stderr,
                validation.duration_ms as i64,
                validation.fingerprint,
                validation.run_at,
            ],
        )?;
        let test_node = Store::upsert_node(
            &tx,
            "Test",
            &format!("{}:validation", validation.id),
            &validation.command.join(" "),
            &json!({ "foremerge_executed": true, "argv": validation.command }),
        )?;
        let result_node = Store::upsert_node(
            &tx,
            "Result",
            &validation.id,
            if validation.passed { "PASS" } else { "FAIL" },
            &serde_json::to_value(&validation)?,
        )?;
        let changeset_node = Store::upsert_node(
            &tx,
            "ChangeSet",
            &changeset.id,
            &changeset.summary,
            &json!({}),
        )?;
        Store::link_nodes(&tx, &changeset_node, &test_node, "RUNS_TEST", &json!({}))?;
        Store::link_nodes(&tx, &test_node, &result_node, "HAS_RESULT", &json!({}))?;
        if validation.passed {
            let changed = tx.execute(
                "UPDATE changesets SET status = 'VALIDATED', updated_at = ?2
                 WHERE id = ?1 AND status IN ('PROVISIONAL', 'VALIDATED')",
                params![changeset.id, validation.run_at],
            )?;
            if changed != 1 {
                bail!("STATE_RACE: ChangeSet changed while applying validation");
            }
            if fresh_intent.status == "PROVISIONAL" {
                transition_intent(
                    &tx,
                    &fresh_intent.id,
                    &changeset.agent_id,
                    "PROVISIONAL",
                    "VALIDATED",
                )?;
                // Findings skipped while the intent was stopped were recorded
                // when the run itself was, in `insert_validation_attempt`: any
                // run brings the intent back, and a validated one is never
                // stopped again.
            }
        } else {
            let changed = tx.execute(
                "UPDATE changesets SET status = 'PROVISIONAL', updated_at = ?2
                 WHERE id = ?1 AND status IN ('PROVISIONAL', 'VALIDATED')",
                params![changeset.id, validation.run_at],
            )?;
            if changed != 1 {
                bail!("STATE_RACE: ChangeSet changed while applying validation");
            }
            if fresh_intent.status == "VALIDATED" {
                tx.execute(
                    "UPDATE intents SET status = 'PROVISIONAL', version = version + 1,
                     updated_at = ?2 WHERE id = ?1",
                    params![fresh_intent.id, validation.run_at],
                )?;
                Store::append_event(
                    &tx,
                    "validation.invalidated",
                    "Intent",
                    &fresh_intent.id,
                    Some(&changeset.agent_id),
                    &json!({ "from": "VALIDATED", "to": "PROVISIONAL", "validation_id": validation.id }),
                )?;
                refresh_intent_node(&tx, &fresh_intent.id)?;
            }
        }
        refresh_changeset_node(&tx, &changeset.id)?;
        Store::append_event(
            &tx,
            "validation.completed",
            "Result",
            &validation.id,
            Some(&changeset.agent_id),
            &json!({
                "changeset_id": changeset.id,
                "passed": validation.passed,
                "exit_code": validation.exit_code,
                "duration_ms": validation.duration_ms,
                "fingerprint": validation.fingerprint,
                "stdout_sha256": digest(&validation.stdout),
                "stderr_sha256": digest(&validation.stderr),
            }),
        )?;
        tx.commit()?;
        Ok(validation)
    }

    pub fn accept_changeset(
        &self,
        changeset_id: &str,
        request: AcceptRequest,
    ) -> Result<ChangeSet> {
        let changeset;
        let worktree;
        let dependency_refs;
        let verification: &str;
        let verification_reason: Option<&str>;
        let mut accepted_reason: Option<String> = None;
        {
            let conn = self.store.lock()?;
            changeset = changeset_by_id(&conn, changeset_id)?;
            // PROVISIONAL is accepted here as a *state*; whether it may
            // actually be accepted is decided by the verification rules below,
            // so that "nothing was verified" is a recordable outcome instead of
            // an unreachable one.
            require_state(&changeset.status, &["VALIDATED", "PROVISIONAL"], "accept")?;
            worktree = conn
                .query_row(
                    "SELECT worktree FROM changesets WHERE id = ?1",
                    [changeset_id],
                    |row| row.get::<_, Option<String>>(0),
                )?
                .map(PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("INVALID_INPUT: ChangeSet has no worktree"))?;
            (verification, verification_reason) =
                verification_state(&conn, changeset_id, &changeset.fingerprint)?;
            if verification != VERIFICATION_VERIFIED {
                let operator_reason = request
                    .override_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|reason| !reason.is_empty());
                let policy = acceptance_policy(&conn)?;
                // A failing check is evidence of breakage, not an absence of
                // evidence, so policy alone never clears it.
                let policy_allows = policy == checks::AcceptancePolicy::Advisory
                    && verification == VERIFICATION_UNVERIFIED;
                accepted_reason = match (request.allow_unverified, operator_reason, policy_allows) {
                    (true, Some(reason), _) => Some(reason.to_string()),
                    (true, None, _) => bail!(
                        "INVALID_INPUT: accepting {verification} work requires an explicit reason; pass --override-reason to record why"
                    ),
                    (false, _, true) => verification_reason.map(str::to_string),
                    // A failure and an absence need different advice: advisory
                    // policy is the answer to "nothing to verify" and is never
                    // the answer to "the check said no".
                    (false, _, false) => {
                        let remedy = if verification == VERIFICATION_FAILED {
                            "Fix the failure and re-run the check, or record why it is being accepted anyway with `--allow-unverified --override-reason \"...\"`"
                        } else {
                            "Run a registered check against the current fingerprint, or, if this repository has nothing to verify, allow it once with `--allow-unverified --override-reason \"...\"` or for good with `foremerge checks policy advisory`"
                        };
                        bail!(
                            "CHECK_FAILED: this ChangeSet is {verification} ({reason}). {remedy}",
                            reason = verification_reason.unwrap_or("no validation on record")
                        )
                    }
                };
            }
            let high: i64 = conn.query_row(
                "SELECT COUNT(*) FROM conflicts WHERE severity = 'HIGH'
                 AND status IN ('OPEN', 'COORDINATING')
                 AND (source_intent_id = ?1 OR target_intent_id = ?1)",
                [&changeset.intent_id],
                |row| row.get(0),
            )?;
            if high > 0 && !request.allow_high_conflicts {
                bail!(
                    "BLOCKING_CONFLICT: {high} unresolved HIGH intent conflict(s); coordinate and resolve them before acceptance"
                );
            }
            if high > 0
                && request
                    .override_reason
                    .as_deref()
                    .is_none_or(|reason| reason.trim().is_empty())
            {
                bail!(
                    "INVALID_INPUT: overriding unresolved HIGH conflicts requires an explicit operator override with a recorded reason"
                );
            }
            let mut resolved_dependencies = Vec::new();
            for dependency in &changeset.dependencies {
                resolved_dependencies.push(dependency_commits(&conn, dependency, &worktree)?);
            }
            dependency_refs = resolved_dependencies;
        }
        git::ensure_clean(&worktree)?;
        let current = git::snapshot(&worktree)?;
        if current.fingerprint != changeset.fingerprint {
            bail!("STALE_CHANGESET: worktree changed since validation");
        }
        let candidate_ref = request
            .git_ref
            .as_deref()
            .or(changeset.git_ref.as_deref())
            .or(current.head.as_deref())
            .ok_or_else(|| anyhow::anyhow!("INVALID_INPUT: acceptance requires a Git commit"))?;
        let commit = git::verify_ref(&worktree, candidate_ref)?;
        if current.head.as_deref() != Some(commit.as_str()) {
            bail!(
                "STALE_CHANGESET: accepted git_ref must resolve to the currently validated worktree HEAD"
            );
        }
        for dependency in &dependency_refs {
            require_dependency_ancestry(&worktree, dependency, &commit)?;
        }

        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let fresh = changeset_by_id(&tx, changeset_id)?;
        require_state(&fresh.status, &["VALIDATED", "PROVISIONAL"], "accept")?;
        let fresh_intent = intent_by_id(&tx, &fresh.intent_id)?;
        require_state(
            &fresh_intent.status,
            &["VALIDATED", "PROVISIONAL"],
            "accept",
        )?;
        // Re-evaluated under the lock: the decision above was made before the
        // transaction, so a validation could have landed or been superseded.
        let (fresh_verification, _) = verification_state(&tx, changeset_id, &fresh.fingerprint)?;
        if fresh_verification != verification {
            bail!(
                "CONFLICT: verification changed from {verification} to {fresh_verification} while accepting; retry"
            );
        }
        if fresh_verification != VERIFICATION_VERIFIED && accepted_reason.is_none() {
            bail!("CHECK_FAILED: no passing Foremerge validation for the current fingerprint");
        }
        let high: i64 = tx.query_row(
            "SELECT COUNT(*) FROM conflicts WHERE severity = 'HIGH'
             AND status IN ('OPEN', 'COORDINATING')
             AND (source_intent_id = ?1 OR target_intent_id = ?1)",
            [&fresh.intent_id],
            |row| row.get(0),
        )?;
        if high > 0 && !request.allow_high_conflicts {
            bail!(
                "BLOCKING_CONFLICT: {high} unresolved HIGH intent conflict(s); coordinate and resolve them before acceptance"
            );
        }
        if high > 0
            && request
                .override_reason
                .as_deref()
                .is_none_or(|reason| reason.trim().is_empty())
        {
            bail!(
                "INVALID_INPUT: overriding unresolved HIGH conflicts requires an explicit operator override with a recorded reason"
            );
        }
        let mut satisfied_dependencies = Vec::new();
        for dependency in &fresh.dependencies {
            let dependency = dependency_commits(&tx, dependency, &worktree)?;
            let (satisfied_by, found_commit) =
                require_dependency_ancestry(&worktree, &dependency, &commit)?;
            satisfied_dependencies.push(json!({
                "intent_id": dependency.intent_id,
                "changeset_id": dependency.changeset_id,
                "satisfied_by": satisfied_by,
                "commit": found_commit,
            }));
        }
        // Every gate has passed. Read the unassessed findings before an
        // override below changes any conflict, so the record names what was
        // open when acceptance went ahead. Nothing below reads this to decide.
        let unassessed = unassessed_findings(&tx, &fresh.intent_id);
        let now = Utc::now().to_rfc3339();
        if high > 0 && request.allow_high_conflicts {
            if let Some(reason) = request.override_reason.as_deref() {
                let projected_conflict: Option<String> = tx
                    .query_row(
                        "SELECT alias.local_conflict_id
                         FROM cloud_conflict_aliases alias
                         JOIN conflicts conflict ON conflict.id = alias.local_conflict_id
                         WHERE conflict.severity = 'HIGH'
                           AND conflict.status IN ('OPEN', 'COORDINATING')
                           AND (conflict.source_intent_id = ?1
                                OR conflict.target_intent_id = ?1)
                         ORDER BY alias.local_conflict_id LIMIT 1",
                        [&changeset.intent_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(conflict_id) = projected_conflict {
                    bail!(
                        "CLOUD_UNSUPPORTED_CONFLICT_LIFECYCLE: conflict {conflict_id} is cloud-authoritative; hosted override replay is not implemented"
                    );
                }
                let mut pending_statement = tx.prepare(
                    "SELECT id FROM conflicts WHERE severity = 'HIGH'
                     AND status IN ('OPEN', 'COORDINATING')
                     AND (source_intent_id = ?1 OR target_intent_id = ?1)",
                )?;
                let overridable = pending_statement
                    .query_map([&changeset.intent_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(pending_statement);
                for conflict_id in &overridable {
                    ensure_not_awaiting_cloud_conflict(&tx, &conflict_by_id(&tx, conflict_id)?)?;
                }
                let decision_id = id("dec");
                tx.execute(
                    "INSERT INTO decisions(id, changeset_id, intent_id, title, rationale,
                     alternatives_json, provenance_json, created_at)
                     VALUES(?1, ?2, ?3, 'Override unresolved HIGH conflicts', ?4, '[]', ?5, ?6)",
                    params![
                        decision_id,
                        changeset_id,
                        changeset.intent_id,
                        reason,
                        to_json(
                            &json!({ "agent_id": changeset.agent_id, "explicit_override": true })
                        )?,
                        now,
                    ],
                )?;
                tx.execute(
                    "UPDATE conflicts SET status = 'OVERRIDDEN' WHERE severity = 'HIGH'
                     AND status IN ('OPEN', 'COORDINATING')
                     AND (source_intent_id = ?1 OR target_intent_id = ?1)",
                    [&changeset.intent_id],
                )?;
                let mut overridden_statement = tx.prepare(
                    "SELECT id FROM conflicts WHERE severity = 'HIGH' AND status = 'OVERRIDDEN'
                     AND (source_intent_id = ?1 OR target_intent_id = ?1)",
                )?;
                let overridden_ids = overridden_statement
                    .query_map([&changeset.intent_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(overridden_statement);
                for conflict_id in overridden_ids {
                    refresh_conflict_node(&tx, &conflict_id)?;
                }
                Store::append_event(
                    &tx,
                    "conflict.overridden",
                    "Intent",
                    &changeset.intent_id,
                    Some(&changeset.agent_id),
                    &json!({ "reason": reason, "decision_id": decision_id }),
                )?;
            }
        }
        let accepted_ref = git::create_accepted_ref(&worktree, changeset_id, &commit)?;
        let changed = tx.execute(
            "UPDATE changesets SET status = 'ACCEPTED', git_ref = ?2, accepted_commit = ?2,
             integration_commit = NULL, acceptance_verification = ?4, acceptance_reason = ?5,
             updated_at = ?3
             WHERE id = ?1 AND status IN ('VALIDATED', 'PROVISIONAL')",
            params![
                changeset_id,
                commit,
                now,
                verification,
                accepted_reason.as_deref()
            ],
        )?;
        if changed != 1 {
            bail!("STATE_RACE: ChangeSet changed while accepting it");
        }
        refresh_changeset_node(&tx, changeset_id)?;
        transition_intent(
            &tx,
            &changeset.intent_id,
            &changeset.agent_id,
            &fresh_intent.status,
            "ACCEPTED",
        )?;
        Store::append_event(
            &tx,
            "changeset.accepted",
            "ChangeSet",
            changeset_id,
            Some(&changeset.agent_id),
            // The verification outcome rides in the immutable event too, so the
            // audit trail states plainly what was and was not checked.
            &json!({
                "git_ref": commit,
                "accepted_commit": commit,
                "accepted_ref": accepted_ref,
                "verification": verification,
                "acceptance_reason": accepted_reason,
                "dependencies": satisfied_dependencies,
            }),
        )?;
        let warnings = record_proceeded_past_findings(
            &tx,
            &fresh_intent,
            "accept_changeset",
            Some(changeset_id),
            unassessed,
        )?;
        tx.commit()?;
        drop(conn);
        let mut accepted = self.get_changeset(changeset_id)?;
        accepted.warnings = warnings;
        Ok(accepted)
    }

    /// Record the commit accepted work landed in. Refused with `NOT_LANDED`
    /// while only the branch the work was done on holds that commit: recorded
    /// work is finished, so no later plan is compared with it, and an unmerged
    /// branch is exactly what a later plan must still hear about.
    pub fn record_commit(&self, changeset_id: &str, git_ref: &str) -> Result<ChangeSet> {
        self.record_landing(changeset_id, git_ref, false)
    }

    /// [`Foremerge::record_commit`] for a person at the CLI who knows that the
    /// branch the work was done on is also where it was meant to land. The MCP
    /// and HTTP surfaces do not offer it.
    pub fn record_commit_on_own_branch(
        &self,
        changeset_id: &str,
        git_ref: &str,
    ) -> Result<ChangeSet> {
        self.record_landing(changeset_id, git_ref, true)
    }

    fn record_landing(
        &self,
        changeset_id: &str,
        git_ref: &str,
        allow_own_branch: bool,
    ) -> Result<ChangeSet> {
        let changeset;
        let worktree;
        let unmerged;
        {
            let conn = self.store.lock()?;
            changeset = changeset_by_id(&conn, changeset_id)?;
            unmerged = open_work_locations(&conn, &changeset.intent_id)?;
            require_state(&changeset.status, &["ACCEPTED"], "record commit")?;
            let intent_status: String = conn.query_row(
                "SELECT status FROM intents WHERE id = ?1",
                [&changeset.intent_id],
                |row| row.get(0),
            )?;
            if intent_status == "DISCARDED" {
                bail!(
                    "INVALID_TRANSITION: intent {} was discarded after this ChangeSet was accepted, so it cannot be committed",
                    changeset.intent_id
                );
            }
            let recorded: Option<String> = conn.query_row(
                "SELECT worktree FROM changesets WHERE id = ?1",
                [changeset_id],
                |row| row.get(0),
            )?;
            worktree = directory_to_check_landing_in(&conn, &[recorded], git_ref)?
                .ok_or_else(|| anyhow::anyhow!("ChangeSet has no worktree"))?;
        }
        let commit = git::verify_ref(&worktree, git_ref)?;
        let accepted_commit = changeset.accepted_commit.as_deref().ok_or_else(|| {
            anyhow::anyhow!("INVALID_TRANSITION: accepted ChangeSet has no pinned accepted commit")
        })?;
        let accepted_ref_name = format!("refs/foremerge/accepted/{changeset_id}");
        let accepted_ref = git::verify_ref(&worktree, &accepted_ref_name).map_err(|_| {
            anyhow::anyhow!(
                "CHECK_FAILED: accepted ref {accepted_ref_name} is missing from the ChangeSet repository"
            )
        })?;
        if accepted_ref != accepted_commit {
            bail!("CHECK_FAILED: accepted ref no longer matches the pinned ChangeSet commit");
        }
        // Ancestry is the cheap, exact answer and is always tried first. A
        // squash or rebase merge writes new commits, so when it fails the
        // landing may still hold the accepted work; accept it only when
        // content proves every change the candidate made is there.
        let mut integration = if git::is_ancestor(&worktree, accepted_commit, &commit)? {
            IntegrationEvidence {
                method: "ancestor".to_string(),
                ..IntegrationEvidence::default()
            }
        } else {
            match git::content_containment(&worktree, accepted_commit, &commit)? {
                Ok(contained) => IntegrationEvidence {
                    method: "content".to_string(),
                    merge_bases: contained.merge_bases,
                    paths_checked: Some(contained.paths_checked),
                    paths_with_other_changes: contained.paths_with_other_changes,
                    ..IntegrationEvidence::default()
                },
                Err(refusal) => bail!(
                    "TARGET_DIVERGED: recorded integration commit {commit} does not contain the accepted candidate {accepted_commit}. It is not a descendant of it, and it does not hold the candidate's changes by content: {refusal}. {remedy}",
                    remedy = refusal.remedy()
                ),
            }
        };
        let own: Vec<String> = changeset.provenance["git"]["branch"]
            .as_str()
            .map(str::to_string)
            .into_iter()
            .collect();
        integration.own_branch = require_landed(
            &worktree,
            &commit,
            &own,
            &work_branches(unmerged.clone()),
            allow_own_branch,
            "Nothing else is needed now: the work is accepted, and other agents keep seeing it until it is merged. Do not discard it, which would hide it from them. After the merge, call record_commit with the branch it was merged into. If this branch is itself where the work was meant to land, a person has to record that from the command line",
        )?;
        // Containment is settled; what follows only informs. Neither check can
        // refuse the record or change what it does, and a check that cannot
        // run says so in the evidence instead of failing the call.
        let added_lines = added_lines_check(&worktree, &changeset, accepted_commit, &commit);
        match git::commit_trailers(&worktree, &commit, hooks::TRAILER_KEY) {
            Ok(trailers) => integration.intent_trailers = trailers,
            Err(error) => integration.intent_trailers_skipped = Some(format!("{error:#}")),
        }
        let mut warnings = Vec::new();
        warnings.extend(dropped_lines_warning(&added_lines, &commit));
        warnings.extend(intent_trailer_warning(
            &integration.intent_trailers,
            &changeset.intent_id,
            &commit,
        ));
        integration.added_lines = Some(added_lines);
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let fresh = changeset_by_id(&tx, changeset_id)?;
        require_state(&fresh.status, &["ACCEPTED"], "record commit")?;
        if fresh.accepted_commit.as_deref() != Some(accepted_commit) {
            bail!("STATE_RACE: accepted commit changed while recording integration");
        }
        let final_accepted_ref = git::verify_ref(&worktree, &accepted_ref_name).map_err(|_| {
            anyhow::anyhow!(
                "CHECK_FAILED: accepted ref {accepted_ref_name} is missing from the ChangeSet repository"
            )
        })?;
        if final_accepted_ref != accepted_commit {
            bail!("CHECK_FAILED: accepted ref no longer matches the pinned ChangeSet commit");
        }
        // The evidence is kept on the ChangeSet itself, so every later read
        // shows how containment was established. Provenance is plain JSON that
        // nothing hashes or fingerprints; the event below is the immutable copy.
        let mut provenance = fresh.provenance.clone();
        provenance["integration"] = serde_json::to_value(&integration)?;
        let now = Utc::now().to_rfc3339();
        let changed = tx.execute(
            "UPDATE changesets SET status = 'COMMITTED', git_ref = ?2,
             integration_commit = ?2, provenance_json = ?4, updated_at = ?3
             WHERE id = ?1 AND status = 'ACCEPTED'",
            params![changeset_id, commit, now, to_json(&provenance)?],
        )?;
        if changed != 1 {
            bail!("STATE_RACE: ChangeSet changed while recording integration");
        }
        refresh_changeset_node(&tx, changeset_id)?;
        Store::upsert_node(
            &tx,
            "Provenance",
            &format!("{changeset_id}:provenance"),
            "ChangeSet provenance",
            &provenance,
        )?;
        transition_intent(
            &tx,
            &changeset.intent_id,
            &changeset.agent_id,
            "ACCEPTED",
            "COMMITTED",
        )?;
        tx.execute(
            "UPDATE claims SET status = 'RELEASED', released_at = ?2
             WHERE intent_id = ?1 AND status = 'ACTIVE'",
            params![changeset.intent_id, now],
        )?;
        refresh_claim_nodes_for_intent(&tx, &changeset.intent_id)?;
        Store::append_event(
            &tx,
            "changeset.committed",
            "ChangeSet",
            changeset_id,
            Some(&changeset.agent_id),
            &json!({
                "git_ref": commit,
                "accepted_commit": accepted_commit,
                "integration_commit": commit,
                "integration": integration,
            }),
        )?;
        tx.commit()?;
        drop(conn);
        let mut recorded = self.get_changeset(changeset_id)?;
        recorded.warnings = warnings;
        Ok(recorded)
    }

    /// Close the agent's own work that will not continue. Allowed in every
    /// state but COMMITTED and DISCARDED, ACCEPTED included: accepted work
    /// that a person rejected never lands, and without this it would wait on
    /// its commit, and block work that conflicts with it, for good. Its
    /// ChangeSet keeps its ACCEPTED status and verification as history, and
    /// `record_commit` refuses it from then on.
    pub fn discard_work(&self, agent_id: &str, intent_id: &str, reason: &str) -> Result<Intent> {
        self.close_work(Some(agent_id), intent_id, reason, None)
    }

    /// [`Foremerge::discard_work`] for a person at the CLI rather than an
    /// agent: any intent, owned by anyone, recorded as closed by a human with
    /// the reason given. The MCP and HTTP surfaces do not offer it.
    pub fn discard_work_as_human(&self, intent_id: &str, reason: &str) -> Result<Intent> {
        self.close_work(None, intent_id, reason, None)
    }

    /// Close an intent whose work reached Git without going through
    /// acceptance.
    ///
    /// Acceptance needs a passing named check, and plenty of real work lands
    /// without one: a repository with no checks registered, a suite too slow
    /// to run per change, a human who commits the agents' work in a batch.
    /// Such an intent had no honest way to finish. Discarding it reads as
    /// abandonment, so agents left it open, and open intents are compared
    /// against every later one for good.
    ///
    /// This closes the intent exactly as [`Foremerge::discard_work`] does and
    /// records where the work went. It asserts nothing about verification: the
    /// intent ends `DISCARDED`, never `ACCEPTED` or `COMMITTED`, and its
    /// ChangeSet keeps whatever status it had. What is checked is the claim
    /// itself. `landed_ref` must resolve to a commit in this repository, and
    /// when the intent has published a ChangeSet that commit must contain the
    /// candidate, the same ancestry rule `record_commit` applies. A ChangeSet
    /// that no commit represents, because it was published with uncommitted
    /// changes or before the first commit, is refused.
    ///
    /// Refused with `NOT_LANDED`, as [`Foremerge::record_commit`] is, while only
    /// the branch the work was done on holds the commit.
    pub fn close_landed_work(
        &self,
        agent_id: &str,
        intent_id: &str,
        reason: &str,
        landed_ref: &str,
    ) -> Result<Intent> {
        self.close_landing(agent_id, intent_id, reason, landed_ref, false)
    }

    /// [`Foremerge::close_landed_work`] for a person at the CLI who knows that
    /// the branch the work was done on is also where it was meant to land. The
    /// MCP and HTTP surfaces do not offer it.
    pub fn close_landed_work_on_own_branch(
        &self,
        agent_id: &str,
        intent_id: &str,
        reason: &str,
        landed_ref: &str,
    ) -> Result<Intent> {
        self.close_landing(agent_id, intent_id, reason, landed_ref, true)
    }

    fn close_landing(
        &self,
        agent_id: &str,
        intent_id: &str,
        reason: &str,
        landed_ref: &str,
        allow_own_branch: bool,
    ) -> Result<Intent> {
        if landed_ref.trim().is_empty() {
            bail!("INVALID_INPUT: the landed ref cannot be empty");
        }
        let candidate;
        let git_dir;
        let registered_branch;
        let registered_worktree;
        let unmerged;
        {
            let conn = self.store.lock()?;
            let intent = intent_by_id(&conn, intent_id)?;
            if intent.agent_id != agent_id {
                return Err(ownership_refusal(
                    &conn,
                    &intent,
                    agent_id,
                    "an agent may only discard its own work",
                    None,
                )?);
            }
            if TERMINAL_INTENT_STATES.contains(&intent.status.as_str()) {
                bail!(
                    "INVALID_TRANSITION: cannot discard work in state {}",
                    intent.status
                );
            }
            let agent = agent_by_id(&conn, agent_id)?;
            candidate = current_candidate(&conn, intent_id)?;
            let published_from = candidate
                .as_ref()
                .and_then(|candidate| candidate.worktree.clone());
            registered_branch = agent.git_branch;
            registered_worktree = agent.worktree.clone();
            unmerged = open_work_locations(&conn, intent_id)?;
            git_dir = directory_to_check_landing_in(
                &conn,
                &[published_from, agent.worktree],
                landed_ref,
            )?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "INVALID_INPUT: this coordination store is not bound to a Git repository, so a landed commit cannot be checked; discard with a reason instead"
                )
            })?;
        }
        let landed_commit = git::verify_ref(&git_dir, landed_ref)?;
        // The rule `record_commit` applies: ancestry first, then content, so
        // work that landed through a squash or rebase merge can be closed too.
        let mut integration = match candidate.as_ref() {
            None => None,
            Some(candidate) if candidate.git_ref.is_none() => bail!(
                "STALE_CHANGESET: ChangeSet {} was published before this repository had a commit, so it names no commit and none can show that it landed. Commit the work, publish a ChangeSet revision, then close it as landed.",
                candidate.changeset_id
            ),
            Some(candidate) if candidate.dirty => bail!(
                "STALE_CHANGESET: ChangeSet {} was published with uncommitted changes, so no commit holds what it describes and none can show that it landed. Commit the work, publish a ChangeSet revision, then close it as landed.",
                candidate.changeset_id
            ),
            Some(candidate) => {
                let candidate_ref = candidate
                    .git_ref
                    .as_deref()
                    .expect("a ChangeSet that names no commit is refused above");
                let candidate_commit = git::verify_ref(&git_dir, candidate_ref)?;
                if git::is_ancestor(&git_dir, &candidate_commit, &landed_commit)? {
                    Some(IntegrationEvidence {
                        method: "ancestor".to_string(),
                        ..IntegrationEvidence::default()
                    })
                } else {
                    match git::content_containment(&git_dir, &candidate_commit, &landed_commit)? {
                        Ok(contained) => Some(IntegrationEvidence {
                            method: "content".to_string(),
                            merge_bases: contained.merge_bases,
                            paths_checked: Some(contained.paths_checked),
                            paths_with_other_changes: contained.paths_with_other_changes,
                            ..IntegrationEvidence::default()
                        }),
                        Err(refusal) => bail!(
                            "TARGET_DIVERGED: {landed_ref} ({landed_commit}) does not contain this intent's published candidate {candidate_commit} (ChangeSet {}). It is not a descendant of it, and it does not hold the candidate's changes by content: {refusal}. {remedy}",
                            candidate.changeset_id,
                            remedy = refusal.remedy()
                        ),
                    }
                }
            }
        };
        // Without a ChangeSet nothing records where the work was done, so both
        // the branch the agent registered on and the one its worktree has
        // checked out now are its own.
        let own: Vec<String> = match candidate.as_ref() {
            Some(candidate) => candidate.branch.iter().cloned().collect(),
            None => registered_branch
                .into_iter()
                .chain(
                    registered_worktree
                        .and_then(|worktree| git::discover(worktree).ok())
                        .and_then(|repo| repo.branch),
                )
                .collect(),
        };
        let allowed_branch = require_landed(
            &git_dir,
            &landed_commit,
            &own,
            &work_branches(unmerged.clone()),
            allow_own_branch,
            "Leave the intent open and call mark_waiting with a reason that says what it waits for, so that other agents keep seeing the work; discarding it would hide it from them. Close it after the merge, naming the branch it was merged into. If this branch is itself where the work was meant to land, a person has to record that from the command line",
        )?;
        if let Some(integration) = integration.as_mut() {
            integration.own_branch = allowed_branch;
        }
        self.close_work(
            Some(agent_id),
            intent_id,
            reason,
            Some(LandedWork {
                commit: landed_commit,
                candidate,
                integration,
            }),
        )
    }

    /// Close an intent. `actor` is the agent closing its own work, or `None`
    /// for a person at the CLI, who may close anyone's.
    fn close_work(
        &self,
        actor: Option<&str>,
        intent_id: &str,
        reason: &str,
        landed: Option<LandedWork>,
    ) -> Result<Intent> {
        if reason.trim().is_empty() {
            bail!("INVALID_INPUT: a non-empty --reason is now required to discard work");
        }
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let intent = intent_by_id(&tx, intent_id)?;
        if let Some(agent_id) = actor {
            if intent.agent_id != agent_id {
                return Err(ownership_refusal(
                    &tx,
                    &intent,
                    agent_id,
                    "an agent may only discard its own work",
                    None,
                )?);
            }
        }
        let rejected_after_acceptance = intent.status == "ACCEPTED";
        if rejected_after_acceptance && landed.is_some() {
            bail!(
                "INVALID_TRANSITION: intent {intent_id} is ACCEPTED, so its landing is recorded with record_commit; discard it without --landed only if a person rejected it"
            );
        }
        if TERMINAL_INTENT_STATES.contains(&intent.status.as_str()) && !rejected_after_acceptance {
            bail!(
                "INVALID_TRANSITION: cannot discard work in state {}",
                intent.status
            );
        }
        let accepted_changeset: Option<String> = if rejected_after_acceptance {
            tx.query_row(
                "SELECT id FROM changesets WHERE intent_id = ?1 AND status = 'ACCEPTED'",
                [intent_id],
                |row| row.get(0),
            )
            .optional()?
        } else {
            None
        };
        if let Some(landed) = landed.as_ref() {
            // The ancestry check ran outside this transaction, against the
            // ChangeSet that was current then. A revision published since
            // names a different candidate, which nothing has checked.
            if current_candidate(&tx, intent_id)? != landed.candidate {
                bail!(
                    "STATE_RACE: the intent's ChangeSet changed while its landed commit was being checked; retry"
                );
            }
        }
        if let Some(agent_id) = actor {
            touch_agent(&tx, agent_id)?;
        }
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "UPDATE intents SET status = 'DISCARDED', version = version + 1, updated_at = ?2 WHERE id = ?1",
            params![intent_id, now],
        )?;
        refresh_intent_node(&tx, intent_id)?;
        tx.execute(
            "UPDATE claims SET status = 'RELEASED', released_at = ?2
             WHERE intent_id = ?1 AND status = 'ACTIVE'",
            params![intent_id, now],
        )?;
        refresh_claim_nodes_for_intent(&tx, intent_id)?;
        let mut conflict_statement = tx.prepare(
            "SELECT id FROM conflicts WHERE status IN ('OPEN', 'COORDINATING')
             AND (source_intent_id = ?1 OR target_intent_id = ?1)",
        )?;
        let conflict_ids = conflict_statement
            .query_map([intent_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(conflict_statement);
        for conflict_id in conflict_ids {
            ensure_conflict_lifecycle_locally_mutable(&tx, &conflict_id, "dismiss")?;
            ensure_not_awaiting_cloud_conflict(&tx, &conflict_by_id(&tx, &conflict_id)?)?;
            tx.execute(
                "UPDATE conflicts SET status = 'DISMISSED' WHERE id = ?1",
                [&conflict_id],
            )?;
            refresh_conflict_node(&tx, &conflict_id)?;
            Store::append_event(
                &tx,
                "conflict.dismissed",
                "Conflict",
                &conflict_id,
                actor,
                &json!({ "reason": "linked work was discarded", "intent_id": intent_id }),
            )?;
        }
        let mut payload = json!({ "from": intent.status, "to": "DISCARDED", "reason": reason });
        if actor.is_none() {
            payload["by"] = json!("human");
        }
        if rejected_after_acceptance {
            // Said outright so no reader takes the closed intent for landed
            // work: it was accepted, then rejected, and never committed.
            payload["disposition"] = json!("rejected_after_acceptance");
            payload["changeset_id"] = json!(accepted_changeset);
        }
        if let Some(landed) = landed.as_ref() {
            payload["disposition"] = json!("landed");
            payload["landed_commit"] = json!(landed.commit);
            if let Some(candidate) = landed.candidate.as_ref() {
                payload["changeset_id"] = json!(candidate.changeset_id);
                payload["candidate_commit"] = json!(candidate.git_ref);
            }
            if let Some(integration) = landed.integration.as_ref() {
                payload["integration"] = serde_json::to_value(integration)?;
            }
        }
        Store::append_event(&tx, "work.discarded", "Intent", intent_id, actor, &payload)?;
        tx.commit()?;
        drop(conn);
        self.get_intent(intent_id)
    }

    /// Send a directed message, optionally linked to a conflict or ChangeSet.
    ///
    /// A local conflict keeps the 1.0 rules: any registered agent may send a
    /// message linked to it, and the first one moves it from OPEN to
    /// COORDINATING. A conflict Cloud is authoritative for is refused here;
    /// its messages go through Cloud, whose rules allow only its parties.
    pub fn coordinate_with_agent(&self, request: CoordinateRequest) -> Result<CoordinationMessage> {
        if request.message.trim().is_empty() {
            bail!("INVALID_INPUT: coordination message cannot be empty");
        }
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        agent_by_id(&tx, &request.from_agent_id)?;
        touch_agent(&tx, &request.from_agent_id)?;
        agent_by_id(&tx, &request.to_agent_id)?;
        if let Some(conflict_id) = request.conflict_id.as_deref() {
            let conflict = conflict_by_id(&tx, conflict_id)?;
            ensure_conflict_lifecycle_locally_mutable(&tx, conflict_id, "coordinate")?;
            ensure_not_awaiting_cloud_conflict(&tx, &conflict)?;
            tx.execute(
                "UPDATE conflicts SET status = 'COORDINATING' WHERE id = ?1 AND status = 'OPEN'",
                [conflict_id],
            )?;
            refresh_conflict_node(&tx, conflict_id)?;
        }
        if let Some(changeset_id) = request.changeset_id.as_deref() {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM changesets WHERE id = ?1)",
                [changeset_id],
                |row| row.get(0),
            )?;
            if !exists {
                bail!("NOT_FOUND: ChangeSet {changeset_id}");
            }
        }
        let message = CoordinationMessage {
            id: id("msg"),
            from_agent_id: request.from_agent_id,
            to_agent_id: request.to_agent_id,
            message: request.message.trim().to_string(),
            conflict_id: request.conflict_id,
            changeset_id: request.changeset_id,
            status: "UNREAD".to_string(),
            created_at: Utc::now().to_rfc3339(),
        };
        tx.execute(
            "INSERT INTO coordination_messages(id, from_agent_id, to_agent_id, conflict_id,
             changeset_id, message, status, created_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                message.id,
                message.from_agent_id,
                message.to_agent_id,
                message.conflict_id,
                message.changeset_id,
                message.message,
                message.status,
                message.created_at,
            ],
        )?;
        Store::append_event(
            &tx,
            "coordination.sent",
            "CoordinationMessage",
            &message.id,
            Some(&message.from_agent_id),
            &serde_json::to_value(&message)?,
        )?;
        tx.commit()?;
        Ok(message)
    }

    /// Route a conflict-linked message to the canonical coordinator when the
    /// conflict came from Cloud. Standalone and ChangeSet-only messages retain
    /// the existing local transaction.
    pub(crate) fn coordinate_with_agent_publish_through(
        &self,
        request: CoordinateRequest,
    ) -> Result<RoutedMutationAttempt<CoordinationMessage>> {
        let Some(local_conflict_id) = request.conflict_id.as_deref() else {
            return Ok(RoutedMutationAttempt::Local(
                self.coordinate_with_agent(request)?,
            ));
        };
        let route = {
            let conn = self.store.lock()?;
            cloud_conflict_route(&conn, local_conflict_id)?
        };
        let Some(route) = route else {
            return Ok(RoutedMutationAttempt::Local(
                self.coordinate_with_agent(request)?,
            ));
        };
        if request.changeset_id.is_some() {
            bail!(
                "INVALID_INPUT: a hosted conflict coordination message cannot also reference a local ChangeSet"
            );
        }

        let message_id = id("msg");
        let mut command_request = CoordinateConflictRequest {
            message_id: message_id.clone(),
            conflict_id: route.cloud_conflict_id.clone(),
            from_agent_id: request.from_agent_id,
            to_agent_id: request.to_agent_id,
            message: request.message,
        };
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        agent_by_id(&tx, &command_request.from_agent_id)?;
        agent_by_id(&tx, &command_request.to_agent_id)?;
        let facts =
            cloud_conflict_lifecycle_facts(&tx, local_conflict_id, &route.cloud_conflict_id)?;
        if let ConflictLifecyclePlan::Apply { plan } =
            plan_conflict_coordination(&facts, command_request.clone())
                .map_err(local_conflict_plan_error)?
        {
            command_request = CoordinateConflictRequest {
                message_id: plan.message_id,
                conflict_id: plan.conflict_id,
                from_agent_id: plan.from_agent_id,
                to_agent_id: plan.to_agent_id,
                message: plan.message,
            };
        }
        let enqueued = enqueue_cloud_conflict_command(
            &tx,
            &route,
            CloudCommand::CoordinateConflict(command_request),
        )?;
        tx.commit()?;
        Ok(RoutedMutationAttempt::Cloud {
            enqueued: Box::new(enqueued),
            local_reference: format!(
                "coordination message {message_id} for cloud-authoritative conflict {local_conflict_id}"
            ),
        })
    }

    pub fn resolve_conflict(
        &self,
        conflict_id: &str,
        request: ResolveConflictRequest,
    ) -> Result<Conflict> {
        self.resolve_conflict_checked(conflict_id, request, false)
    }

    /// Record explicit assent by one conflict party to the exact normalized
    /// resolution and rationale. Conversation messages never create approval.
    pub fn approve_conflict_resolution(
        &self,
        conflict_id: &str,
        request: ResolveConflictRequest,
    ) -> Result<ConflictResolutionApproval> {
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        agent_by_id(&tx, &request.agent_id)?;
        touch_agent(&tx, &request.agent_id)?;
        let conflict = conflict_by_id(&tx, conflict_id)?;
        ensure_conflict_lifecycle_locally_mutable(&tx, conflict_id, "approve resolution for")?;
        ensure_not_awaiting_cloud_conflict(&tx, &conflict)?;
        let facts = conflict_lifecycle_facts(&tx, conflict_id)?;
        let decision = plan_conflict_resolution_approval(
            &facts,
            ApproveConflictResolutionRequest {
                approval_id: id("apr"),
                conflict_id: conflict_id.to_string(),
                agent_id: request.agent_id,
                resolution: request.resolution,
                rationale: request.rationale,
            },
        )
        .map_err(local_conflict_plan_error)?;
        let plan = require_local_conflict_plan(decision, &facts)?;
        let approval = ConflictResolutionApproval {
            approval_id: plan.approval_id,
            conflict_id: plan.conflict_id,
            approver_agent_id: plan.approver_agent_id,
            resolution: plan.resolution,
            rationale: plan.rationale,
            proposal_digest: plan.proposal_digest,
            approved_at: Utc::now().to_rfc3339(),
        };
        tx.execute(
            "INSERT INTO conflict_resolution_approvals(
               approval_id, conflict_id, approver_agent_id, resolution, rationale,
               proposal_digest, approved_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                approval.approval_id,
                approval.conflict_id,
                approval.approver_agent_id,
                approval.resolution,
                approval.rationale,
                approval.proposal_digest,
                approval.approved_at,
            ],
        )?;
        apply_local_conflict_transition(&tx, conflict_id, plan.transition)?;
        Store::append_event(
            &tx,
            "conflict.resolution_approved",
            "ConflictResolutionApproval",
            &approval.approval_id,
            Some(&approval.approver_agent_id),
            &json!({
                "approval": approval,
                "transition": plan.transition,
            }),
        )?;
        tx.commit()?;
        Ok(approval)
    }

    /// Route proposal assent for a projected Cloud conflict without
    /// fabricating a local approval from the request or HTTP receipt.
    pub(crate) fn approve_conflict_resolution_publish_through(
        &self,
        conflict_id: &str,
        request: ResolveConflictRequest,
    ) -> Result<RoutedMutationAttempt<ConflictResolutionApproval>> {
        let route = {
            let conn = self.store.lock()?;
            cloud_conflict_route(&conn, conflict_id)?
        };
        let Some(route) = route else {
            return Ok(RoutedMutationAttempt::Local(
                self.approve_conflict_resolution(conflict_id, request)?,
            ));
        };

        let approval_id = id("apr");
        let mut command_request = ApproveConflictResolutionRequest {
            approval_id: approval_id.clone(),
            conflict_id: route.cloud_conflict_id.clone(),
            agent_id: request.agent_id,
            resolution: request.resolution,
            rationale: request.rationale,
        };
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        agent_by_id(&tx, &command_request.agent_id)?;
        let facts = cloud_conflict_lifecycle_facts(&tx, conflict_id, &route.cloud_conflict_id)?;
        if let ConflictLifecyclePlan::Apply { plan } =
            plan_conflict_resolution_approval(&facts, command_request.clone())
                .map_err(local_conflict_plan_error)?
        {
            command_request = ApproveConflictResolutionRequest {
                approval_id: plan.approval_id,
                conflict_id: plan.conflict_id,
                agent_id: plan.approver_agent_id,
                resolution: plan.resolution,
                rationale: plan.rationale,
            };
        }
        let enqueued = enqueue_cloud_conflict_command(
            &tx,
            &route,
            CloudCommand::ApproveConflictResolution(command_request),
        )?;
        tx.commit()?;
        Ok(RoutedMutationAttempt::Cloud {
            enqueued: Box::new(enqueued),
            local_reference: format!(
                "resolution approval {approval_id} for cloud-authoritative conflict {conflict_id}"
            ),
        })
    }

    /// List immutable proposal approvals for one conflict in creation order.
    pub fn conflict_resolution_approvals(
        &self,
        conflict_id: &str,
    ) -> Result<Vec<ConflictResolutionApproval>> {
        let conn = self.store.lock()?;
        conflict_by_id(&conn, conflict_id)?;
        let mut statement = conn.prepare(
            "SELECT approval_id, conflict_id, approver_agent_id, resolution, rationale,
                    proposal_digest, approved_at
             FROM conflict_resolution_approvals
             WHERE conflict_id = ?1 ORDER BY approved_at, approval_id",
        )?;
        let approvals = statement
            .query_map([conflict_id], conflict_resolution_approval_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let mut by_id = approvals
            .into_iter()
            .map(|approval| (approval.approval_id.clone(), approval))
            .collect::<BTreeMap<_, _>>();
        let cloud_conflict_id: Option<String> = conn
            .query_row(
                "SELECT cloud_conflict_id FROM cloud_conflict_aliases
                 WHERE local_conflict_id = ?1",
                [conflict_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(cloud_conflict_id) = cloud_conflict_id {
            let mut cloud_statement = conn.prepare(
                "SELECT canonical_json FROM cloud_conflict_lifecycle_entities
                 WHERE entity_type = 'RESOLUTION_APPROVAL'
                   AND cloud_conflict_id = ?1
                 ORDER BY entity_id",
            )?;
            let canonical = cloud_statement
                .query_map([cloud_conflict_id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(cloud_statement);
            for canonical_json in canonical {
                let approval: ConflictResolutionApproval = serde_json::from_str(&canonical_json)
                    .context("CORRUPT_STORE: cloud resolution approval is invalid")?;
                validate_stored_conflict_resolution_approval(&approval)?;
                if let Some(existing) = by_id.get(&approval.approval_id) {
                    if serde_json::to_value(existing)? != serde_json::to_value(&approval)? {
                        bail!(
                            "CORRUPT_STORE: cloud approval {} collides with a local row",
                            approval.approval_id
                        );
                    }
                } else {
                    by_id.insert(approval.approval_id.clone(), approval);
                }
            }
        }
        let mut approvals = by_id.into_values().collect::<Vec<_>>();
        approvals.sort_by(|left, right| {
            left.approved_at
                .cmp(&right.approved_at)
                .then_with(|| left.approval_id.cmp(&right.approval_id))
        });
        for approval in &approvals {
            validate_stored_conflict_resolution_approval(approval)?;
        }
        Ok(approvals)
    }

    /// Compatibility name for callers already updated to explicit message
    /// evidence before proposal-bound approvals were introduced.
    pub fn resolve_conflict_with_coordination(
        &self,
        conflict_id: &str,
        request: ResolveConflictRequest,
        coordination_message_ids: Vec<String>,
    ) -> Result<Conflict> {
        self.resolve_conflict_with_evidence(
            conflict_id,
            request,
            coordination_message_ids,
            Vec::new(),
        )
    }

    /// Resolve a local conflict citing evidence, as a trusted surface (CLI or
    /// HTTP) would: any registered agent may resolve, and the cited messages
    /// and approval are checked and kept as provenance. A conflict Cloud is
    /// authoritative for is refused; it is resolved through Cloud.
    pub fn resolve_conflict_with_evidence(
        &self,
        conflict_id: &str,
        request: ResolveConflictRequest,
        coordination_message_ids: Vec<String>,
        approval_ids: Vec<String>,
    ) -> Result<Conflict> {
        self.resolve_conflict_local(
            conflict_id,
            request,
            false,
            coordination_message_ids,
            approval_ids,
        )
    }

    /// Route resolution of a projected Cloud conflict through the immutable
    /// outbox. Only canonical Cloud messages and approvals may be cited; local
    /// conversation or approval rows are not visible to the hosted authority.
    pub(crate) fn resolve_conflict_publish_through(
        &self,
        conflict_id: &str,
        request: ResolveConflictRequest,
        coordination_message_ids: Vec<String>,
        approval_ids: Vec<String>,
        parties_only: bool,
    ) -> Result<RoutedMutationAttempt<Conflict>> {
        let route = {
            let conn = self.store.lock()?;
            cloud_conflict_route(&conn, conflict_id)?
        };
        let Some(route) = route else {
            // A local conflict keeps the 1.0 rules whatever evidence is
            // cited: a party may resolve it over MCP, and a trusted surface
            // (CLI or HTTP) any registered agent, with no approval required.
            // Cited messages and approvals are checked and kept as provenance;
            // they never change who may resolve.
            return Ok(RoutedMutationAttempt::Local(self.resolve_conflict_local(
                conflict_id,
                request,
                parties_only,
                coordination_message_ids,
                approval_ids,
            )?));
        };

        let mut command_request = ResolveConflictSyncRequest {
            conflict_id: route.cloud_conflict_id.clone(),
            agent_id: request.agent_id,
            resolution: request.resolution,
            rationale: request.rationale,
            coordination_message_ids,
            approval_ids,
        };
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        agent_by_id(&tx, &command_request.agent_id)?;
        let facts = cloud_conflict_lifecycle_facts(&tx, conflict_id, &route.cloud_conflict_id)?;
        let messages = cloud_coordination_message_facts(
            &tx,
            &route,
            command_request
                .coordination_message_ids
                .iter()
                .take(MAX_COORDINATION_MESSAGE_IDS + 1)
                .map(String::as_str),
        )?;
        let approvals = cloud_resolution_approval_facts(
            &tx,
            &route,
            command_request
                .approval_ids
                .iter()
                .take(2)
                .map(String::as_str),
        )?;
        if let ConflictLifecyclePlan::Apply { plan } =
            plan_conflict_resolution(&facts, command_request.clone(), &messages, &approvals)
                .map_err(local_conflict_plan_error)?
        {
            command_request = ResolveConflictSyncRequest {
                conflict_id: plan.conflict_id,
                agent_id: plan.resolver_agent_id,
                resolution: plan.resolution,
                rationale: plan.rationale,
                coordination_message_ids: plan.coordination_message_ids,
                approval_ids: plan.approval_ids,
            };
        }
        let proposal_digest = conflict_resolution_proposal_digest(
            &command_request.conflict_id,
            &command_request.resolution,
            &command_request.rationale,
        )
        .map_err(local_conflict_plan_error)?;
        let enqueued = enqueue_cloud_conflict_command(
            &tx,
            &route,
            CloudCommand::ResolveConflict(command_request),
        )?;
        tx.commit()?;
        Ok(RoutedMutationAttempt::Cloud {
            enqueued: Box::new(enqueued),
            local_reference: format!(
                "resolution {proposal_digest} for cloud-authoritative conflict {conflict_id}"
            ),
        })
    }

    pub fn resolve_conflict_as_party(
        &self,
        conflict_id: &str,
        request: ResolveConflictRequest,
    ) -> Result<Conflict> {
        self.resolve_conflict_checked(conflict_id, request, true)
    }

    fn resolve_conflict_checked(
        &self,
        conflict_id: &str,
        request: ResolveConflictRequest,
        parties_only: bool,
    ) -> Result<Conflict> {
        self.resolve_conflict_local(conflict_id, request, parties_only, Vec::new(), Vec::new())
    }

    fn resolve_conflict_local(
        &self,
        conflict_id: &str,
        request: ResolveConflictRequest,
        parties_only: bool,
        coordination_message_ids: Vec<String>,
        approval_ids: Vec<String>,
    ) -> Result<Conflict> {
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let mut conflict = conflict_by_id(&tx, conflict_id)?;
        // A conflict Cloud is authoritative for is settled through Cloud,
        // never by a local write that the other machines would not see.
        ensure_conflict_lifecycle_locally_mutable(&tx, conflict_id, "resolve")?;
        ensure_not_awaiting_cloud_conflict(&tx, &conflict)?;
        if parties_only && !conflict_party_agents(&tx, &conflict)?.contains(&request.agent_id) {
            // An agent whose side of the conflict was adopted was a party
            // until then, so it is told why it no longer is.
            for party in [
                conflict.source_intent_id.as_deref(),
                Some(conflict.target_intent_id.as_str()),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(adoption) = adoption_from(&tx, party, &request.agent_id)? {
                    bail!(
                        "FORBIDDEN: over MCP a conflict may be resolved only by an agent whose intent is a party to it, and you no longer are. {} Coordinate with {} (coordinate_with_agent), which owns that side of {conflict_id} now, or ask a human operator to resolve it from the CLI",
                        adoption.sentence(),
                        intent_by_id(&tx, party)?.agent_id
                    );
                }
            }
            bail!(
                "FORBIDDEN: over MCP a conflict may be resolved only by an agent whose intent is a party to it, after real agreement; coordinate with the parties via coordinate_with_agent or ask a human operator to resolve it from the CLI"
            );
        }
        agent_by_id(&tx, &request.agent_id)?;
        touch_agent(&tx, &request.agent_id)?;
        if !matches!(conflict.status.as_str(), "OPEN" | "COORDINATING") {
            bail!(
                "INVALID_TRANSITION: conflict is already {}",
                conflict.status
            );
        }
        if request.resolution.trim().is_empty() || request.rationale.trim().is_empty() {
            bail!("INVALID_INPUT: resolution and rationale are required");
        }
        let evidence = local_resolution_evidence(
            &tx,
            conflict_id,
            &request,
            coordination_message_ids,
            approval_ids,
        )?;
        let decision_id = id("dec");
        let intent_id = conflict
            .source_intent_id
            .clone()
            .unwrap_or_else(|| conflict.target_intent_id.clone());
        tx.execute(
            "INSERT INTO decisions(id, changeset_id, intent_id, title, rationale,
             alternatives_json, provenance_json, created_at)
             VALUES(?1, NULL, ?2, ?3, ?4, '[]', ?5, ?6)",
            params![
                decision_id,
                intent_id,
                request.resolution,
                request.rationale,
                to_json(&{
                    let mut provenance =
                        json!({ "agent_id": request.agent_id, "conflict_id": conflict_id });
                    if let (Some(fields), Some(evidence)) = (provenance.as_object_mut(), evidence) {
                        fields.extend(evidence);
                    }
                    provenance
                })?,
                Utc::now().to_rfc3339(),
            ],
        )?;
        tx.execute(
            "UPDATE conflicts SET status = 'RESOLVED' WHERE id = ?1",
            [conflict_id],
        )?;
        conflict.status = "RESOLVED".to_string();
        let decision_node = Store::upsert_node(
            &tx,
            "Decision",
            &decision_id,
            &request.resolution,
            &json!({ "rationale": request.rationale, "conflict_id": conflict_id }),
        )?;
        let conflict_node = Store::upsert_node(
            &tx,
            "Conflict",
            conflict_id,
            &conflict.explanation,
            &serde_json::to_value(&conflict)?,
        )?;
        Store::link_nodes(
            &tx,
            &conflict_node,
            &decision_node,
            "RESOLVED_BY",
            &json!({}),
        )?;
        Store::append_event(
            &tx,
            "conflict.resolved",
            "Conflict",
            conflict_id,
            Some(&request.agent_id),
            &json!({
                "resolution": request.resolution,
                "rationale": request.rationale,
                "decision_id": decision_id,
            }),
        )?;
        tx.commit()?;
        Ok(conflict)
    }

    pub fn inbox(&self, agent_id: &str) -> Result<Vec<CoordinationMessage>> {
        let conn = self.store.lock()?;
        agent_by_id(&conn, agent_id)?;
        let mut statement = conn.prepare(
            "SELECT id, from_agent_id, to_agent_id, message, conflict_id, changeset_id, status,
             created_at FROM coordination_messages WHERE to_agent_id = ?1 ORDER BY created_at",
        )?;
        let local = statement
            .query_map([agent_id], message_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let mut by_id = local
            .into_iter()
            .map(|message| (message.id.clone(), message))
            .collect::<BTreeMap<_, _>>();
        let mut cloud_statement = conn.prepare(
            "SELECT lifecycle.canonical_json, lifecycle.local_conflict_id
             FROM cloud_conflict_lifecycle_entities lifecycle
             WHERE lifecycle.entity_type = 'COORDINATION_MESSAGE'
               AND lifecycle.recipient_agent_id = ?1
             ORDER BY lifecycle.entity_id",
        )?;
        let cloud_messages = cloud_statement
            .query_map([agent_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(cloud_statement);
        for (canonical_json, local_conflict_id) in cloud_messages {
            let mut message: CoordinationMessage = serde_json::from_str(&canonical_json)
                .context("CORRUPT_STORE: cloud coordination message is invalid")?;
            message.conflict_id = Some(local_conflict_id);
            if let Some(existing) = by_id.get(&message.id) {
                if serde_json::to_value(existing)? != serde_json::to_value(&message)? {
                    bail!(
                        "CORRUPT_STORE: cloud coordination message {} collides with a local row",
                        message.id
                    );
                }
            } else {
                by_id.insert(message.id.clone(), message);
            }
        }
        let mut messages = by_id.into_values().collect::<Vec<_>>();
        messages.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(messages)
    }

    /// What changed for these agents' open intents after `after`, made by
    /// someone else: conflicts, messages, settled conflicts, assessments,
    /// related work landing or dropped, adoption. Read-only: the cursor is
    /// the caller's to keep.
    pub fn read_updates(
        &self,
        agent_ids: &[String],
        after: Option<&str>,
        limit: usize,
    ) -> Result<Updates> {
        let mut conn = self.store.lock()?;
        let tx = conn.transaction()?;
        for agent in agent_ids {
            agent_by_id(&tx, agent)?;
        }
        let updates = crate::updates::collect(&tx, agent_ids, after, limit)?;
        drop(tx);
        Ok(updates)
    }

    pub fn get_intent(&self, intent_id: &str) -> Result<Intent> {
        let conn = self.store.lock()?;
        intent_by_id(&conn, intent_id)
    }

    /// Full read view of one intent: the intent itself, the owning agent, the
    /// ids of open or coordinating conflicts touching it, whether it is
    /// waiting on a human or stopped, and how far the owner's worktree has
    /// moved past the intent's base commit.
    pub fn show_intent(&self, intent_id: &str) -> Result<IntentDetail> {
        let mut detail = {
            let conn = self.store.lock()?;
            intent_detail(&conn, intent_id)?
        };
        // Git runs after the store lock is released.
        detail.base = base_drift(&detail.intent, &detail.agent);
        Ok(detail)
    }

    /// Every registered agent, oldest first.
    pub fn list_agents(&self) -> Result<Vec<Agent>> {
        let conn = self.store.lock()?;
        let mut statement = conn.prepare("SELECT id FROM agents ORDER BY registered_at, id")?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        ids.iter().map(|id| agent_by_id(&conn, id)).collect()
    }

    pub fn get_changeset(&self, changeset_id: &str) -> Result<ChangeSet> {
        let conn = self.store.lock()?;
        changeset_by_id(&conn, changeset_id)
    }

    /// Every validation command invocation for a ChangeSet, including stale
    /// results which were retained as non-authoritative audit evidence.
    pub fn validation_attempts(&self, changeset_id: &str) -> Result<Vec<ValidationAttempt>> {
        let conn = self.store.lock()?;
        changeset_by_id(&conn, changeset_id)?;
        let mut statement = conn.prepare_cached(
            "SELECT id, changeset_id, command_json, passed, exit_code, stdout, stderr,
             duration_ms, expected_fingerprint, observed_fingerprint, authoritative,
             stale_reason, changed_files_json, excluded_paths_json,
             exclusion_ruleset_digest, run_at
             FROM validation_attempts WHERE changeset_id = ?1
             ORDER BY run_at DESC, id DESC",
        )?;
        Ok(statement
            .query_map([changeset_id], |row| {
                Ok(ValidationAttempt {
                    id: row.get(0)?,
                    changeset_id: row.get(1)?,
                    command: from_json(row.get::<_, String>(2)?)?,
                    passed: row.get(3)?,
                    exit_code: row.get(4)?,
                    stdout: row.get(5)?,
                    stderr: row.get(6)?,
                    duration_ms: row.get::<_, i64>(7)? as u128,
                    expected_fingerprint: row.get(8)?,
                    observed_fingerprint: row.get(9)?,
                    authoritative: row.get(10)?,
                    stale_reason: row.get(11)?,
                    changed_files: from_json(row.get::<_, String>(12)?)?,
                    excluded_paths: from_json(row.get::<_, String>(13)?)?,
                    exclusion_ruleset_digest: row.get(14)?,
                    run_at: row.get(15)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn graph(&self) -> Result<Value> {
        let mut graph = self.store.graph_snapshot()?;
        let now = Utc::now().to_rfc3339();
        if let Some(nodes) = graph.get_mut("nodes").and_then(Value::as_array_mut) {
            for node in nodes {
                if node.get("kind").and_then(Value::as_str) != Some("Claim") {
                    continue;
                }
                let Some(data) = node.get_mut("data").and_then(Value::as_object_mut) else {
                    continue;
                };
                if data.get("status").and_then(Value::as_str) == Some("ACTIVE")
                    && data
                        .get("lease_expires_at")
                        .and_then(Value::as_str)
                        .is_some_and(|expires| expires <= now.as_str())
                {
                    data.insert("status".to_string(), Value::String("EXPIRED".to_string()));
                }
            }
        }
        Ok(graph)
    }

    pub fn events(&self, after_seq: i64, limit: usize) -> Result<Vec<Event>> {
        self.store.events(after_seq, limit)
    }

    pub fn list_conflicts(&self, status: Option<&str>) -> Result<Vec<Conflict>> {
        if let Some(status) = status {
            ensure_known_status(status, CONFLICT_STATUSES, "a conflict")?;
        }
        let conn = self.store.lock()?;
        let mut statement = conn.prepare(
            "SELECT id FROM conflicts WHERE (?1 IS NULL OR status = ?1) ORDER BY detected_at DESC",
        )?;
        let ids = statement
            .query_map([status.map(str::to_uppercase)], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.iter()
            .map(|value| conflict_by_id(&conn, value))
            .collect()
    }

    /// Immutable observations for one durable conflict identity, oldest first.
    pub fn conflict_detections(&self, conflict_id: &str) -> Result<Vec<ConflictDetection>> {
        let conn = self.store.lock()?;
        conflict_by_id(&conn, conflict_id)?;
        let mut statement = conn.prepare_cached(
            "SELECT id, conflict_id, severity, score, scope_json, explanation, suggestion,
             evidence_json, previously_settled, detected_at
             FROM conflict_detections WHERE conflict_id = ?1 ORDER BY detected_at, id",
        )?;
        Ok(statement
            .query_map([conflict_id], |row| {
                Ok(ConflictDetection {
                    id: row.get(0)?,
                    conflict_id: row.get(1)?,
                    severity: row.get(2)?,
                    score: row.get(3)?,
                    scope: from_json(row.get::<_, String>(4)?)?,
                    explanation: row.get(5)?,
                    suggestion: row.get(6)?,
                    evidence: from_json(row.get::<_, String>(7)?)?,
                    previously_settled: row.get(8)?,
                    detected_at: row.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// One consistent snapshot answering "what are my agents doing right now":
    /// active agents, intents grouped by lifecycle status, unexpired claims,
    /// actionable OPEN or COORDINATING conflicts with both parties named, and
    /// ChangeSets grouped by status. Every section is read inside a single
    /// transaction so the sections cannot disagree with each other, and every
    /// list is capped at [`STATUS_LIST_LIMIT`] with the remainder counted.
    pub fn status(&self) -> Result<StatusReport> {
        let mut conn = self.store.lock()?;
        let tx = conn.transaction()?;
        let now = Utc::now().to_rfc3339();

        // Agents: one row each, with the liveness every later section needs.
        struct AgentRow {
            agent: StatusAgent,
            active: bool,
        }
        let mut statement = tx.prepare(
            "SELECT id, name, model, worktree, status, last_seen_at
             FROM agents ORDER BY registered_at, id",
        )?;
        let agent_rows = statement
            .query_map([], |row| {
                let last_seen_at: String = row.get(5)?;
                Ok(AgentRow {
                    agent: StatusAgent {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        model: row.get(2)?,
                        worktree: row.get(3)?,
                        stale: is_stale(&last_seen_at),
                        last_seen_at,
                    },
                    active: row.get::<_, String>(4)? == "ACTIVE",
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let agent_names: HashMap<String, String> = agent_rows
            .iter()
            .map(|row| (row.agent.id.clone(), row.agent.name.clone()))
            .collect();
        // Adoption also requires the agent itself to have gone: not ACTIVE,
        // or ACTIVE but silent.
        let gone_agents: HashSet<String> = agent_rows
            .iter()
            .filter(|row| !row.active || row.agent.stale)
            .map(|row| row.agent.id.clone())
            .collect();
        let (mut listed_agents, mut silent_agents): (Vec<StatusAgent>, Vec<StatusAgent>) =
            agent_rows
                .into_iter()
                .filter(|row| row.active)
                .map(|row| row.agent)
                .partition(|agent| !agent.stale);
        silent_agents.sort_by(|a, b| b.last_seen_at.cmp(&a.last_seen_at));
        let stale_agents = silent_agents.len();
        listed_agents.extend(silent_agents);
        let (agents, agents_omitted) = cap(listed_agents);

        let agent_name = |agent_id: &str| {
            agent_names
                .get(agent_id)
                .cloned()
                .unwrap_or_else(|| agent_id.to_string())
        };

        let mut statement = tx.prepare(
            "SELECT DISTINCT intent_id FROM claims
             WHERE status = 'ACTIVE' AND lease_expires_at > ?1",
        )?;
        let intents_with_live_claims: HashSet<String> = statement
            .query_map([&now], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        drop(statement);

        // Intents: only what the report shows. Loading each whole intent, with
        // its scopes and metadata, cost a query apiece and was then discarded.
        struct IntentRow {
            id: String,
            agent_id: String,
            summary: String,
            status: String,
            updated_at: String,
        }
        let mut statement = tx.prepare(
            "SELECT id, agent_id, summary, status, updated_at FROM intents
             ORDER BY created_at, id",
        )?;
        let intent_rows = statement
            .query_map([], |row| {
                Ok(IntentRow {
                    id: row.get(0)?,
                    agent_id: row.get(1)?,
                    summary: row.get(2)?,
                    status: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let waiting = waiting_on_human_by_intent(&tx)?;
        // Whether somebody is still there for this intent, measured per
        // intent as `owner_stopped_since` measures it: something happened on
        // it within the window, it holds a live claim, or it is finished work
        // waiting on a person. Work nobody is present for is history the
        // report counts, whatever state it stopped in.
        let is_attended = |intent: &IntentRow| {
            waiting.contains_key(&intent.id)
                || intents_with_live_claims.contains(&intent.id)
                || !is_stale(&intent.updated_at)
        };
        // Stranded is what `work adopt` accepts, computed in memory: stopped
        // work, as `owner_stopped_since` defines it, whose agent has gone too.
        let is_stranded = |intent: &IntentRow| {
            ADOPTABLE_INTENT_STATES.contains(&intent.status.as_str())
                && !is_attended(intent)
                && gone_agents.contains(&intent.agent_id)
        };
        let live_intents: HashSet<&str> = intent_rows
            .iter()
            .filter(|intent| {
                !FINISHED_INTENT_STATES.contains(&intent.status.as_str()) && is_attended(intent)
            })
            .map(|intent| intent.id.as_str())
            .collect();

        let mut intent_statuses: Vec<String> = INTENT_STATUS_ORDER
            .iter()
            .map(|value| value.to_string())
            .collect();
        for intent in &intent_rows {
            if !intent_statuses.contains(&intent.status) {
                intent_statuses.push(intent.status.clone());
            }
        }
        // One limit for the whole section, not one per group: a ledger whose
        // every session has ended would otherwise still list a full page of
        // stopped work in each of five groups. Attended work is chosen first,
        // in lifecycle order and oldest first, then unattended work newest
        // first: the session that stopped an hour ago is likelier to matter
        // than one from August.
        let status_rank = |status: &str| {
            intent_statuses
                .iter()
                .position(|value| value == status)
                .unwrap_or(usize::MAX)
        };
        let mut candidates: Vec<(usize, &IntentRow)> = intent_rows
            .iter()
            .enumerate()
            .filter(|(_, intent)| !FINISHED_INTENT_STATES.contains(&intent.status.as_str()))
            .collect();
        candidates.sort_by_key(|(position, intent)| {
            if live_intents.contains(intent.id.as_str()) {
                (0, status_rank(&intent.status), *position as isize)
            } else {
                (1, 0, -(*position as isize))
            }
        });
        let listed_ids: HashSet<&str> = candidates
            .iter()
            .take(STATUS_LIST_LIMIT)
            .map(|(_, intent)| intent.id.as_str())
            .collect();

        let mut intents = Vec::new();
        for status in &intent_statuses {
            // Filtering keeps the order the section chose in.
            let members: Vec<(usize, &IntentRow)> = candidates
                .iter()
                .filter(|(_, intent)| intent.status == *status)
                .copied()
                .collect();
            let count = intent_rows
                .iter()
                .filter(|intent| intent.status == *status)
                .count();
            if count == 0 {
                continue;
            }
            let stranded = intent_rows
                .iter()
                .filter(|intent| intent.status == *status && is_stranded(intent))
                .count();
            let waiting_count = intent_rows
                .iter()
                .filter(|intent| intent.status == *status && waiting.contains_key(&intent.id))
                .count();
            let listed: Vec<StatusIntent> = members
                .iter()
                .filter(|(_, intent)| listed_ids.contains(intent.id.as_str()))
                .map(|(_, intent)| StatusIntent {
                    id: intent.id.clone(),
                    agent_id: intent.agent_id.clone(),
                    agent_name: agent_name(&intent.agent_id),
                    summary: intent.summary.clone(),
                    stranded: is_stranded(intent),
                    waiting_on_human: waiting.get(&intent.id).cloned(),
                })
                .collect();
            // Finished groups list nobody and leave nobody out: they are
            // counted, never listed.
            let omitted = members.len() - listed.len();
            intents.push(StatusIntentGroup {
                status: status.clone(),
                count,
                stranded,
                waiting_on_human: waiting_count,
                intents: listed,
                omitted,
            });
        }

        let mut statement = tx.prepare(
            "SELECT id, agent_id, intent_id, scope_kind, scope_key, lease_expires_at
             FROM claims WHERE status = 'ACTIVE' AND lease_expires_at > ?1
             ORDER BY created_at, id",
        )?;
        let claims = statement
            .query_map([&now], |row| {
                Ok(StatusClaim {
                    id: row.get(0)?,
                    agent_id: row.get(1)?,
                    agent_name: String::new(),
                    intent_id: row.get(2)?,
                    scope: Scope::new(row.get::<_, String>(3)?, row.get::<_, String>(4)?),
                    lease_expires_at: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let (mut claims, claims_omitted) = cap(claims);
        for claim in &mut claims {
            claim.agent_name = agent_name(&claim.agent_id);
        }

        let mut statement = tx.prepare(
            "SELECT id, kind, severity, status, scope_json, source_intent_id, target_intent_id
             FROM conflicts WHERE status IN ('OPEN', 'COORDINATING')
             ORDER BY detected_at DESC, id",
        )?;
        let open_conflicts = statement
            .query_map([], |row| {
                Ok(StatusConflict {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    severity: row.get(2)?,
                    status: row.get(3)?,
                    scope: from_json(row.get::<_, String>(4)?)?,
                    source_intent_id: row.get(5)?,
                    source_agent_name: None,
                    target_intent_id: row.get(6)?,
                    target_agent_name: String::new(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        // A conflict below HIGH between pieces of work nobody is there for
        // asks nobody to do anything. HIGH ones gate acceptance, so they are
        // never counted as stopped work, the same line
        // `records_against_stopped_work` draws. They sort first, but the list
        // is still capped: past the limit, HIGH ones are counted in
        // `conflicts_omitted` like the rest.
        let (mut actionable, stopped): (Vec<StatusConflict>, Vec<StatusConflict>) =
            open_conflicts.into_iter().partition(|conflict| {
                conflict.severity == "HIGH"
                    || live_intents.contains(conflict.target_intent_id.as_str())
                    || conflict
                        .source_intent_id
                        .as_deref()
                        .is_some_and(|id| live_intents.contains(id))
            });
        // Stable, so recency order holds within each severity.
        actionable.sort_by_key(|conflict| conflict.severity != "HIGH");
        let (mut conflicts, conflicts_omitted) = cap(actionable);
        let intent_owner: HashMap<&str, &str> = intent_rows
            .iter()
            .map(|intent| (intent.id.as_str(), intent.agent_id.as_str()))
            .collect();
        let owner_name = |intent_id: &str| {
            intent_owner
                .get(intent_id)
                .map(|agent_id| agent_name(agent_id))
                .unwrap_or_else(|| intent_id.to_string())
        };
        for conflict in &mut conflicts {
            conflict.source_agent_name = conflict.source_intent_id.as_deref().map(owner_name);
            conflict.target_agent_name = owner_name(&conflict.target_intent_id);
        }

        let (wait_cycles, wait_cycles_omitted) = cap(find_wait_cycles(&tx)?);

        let mut statement =
            tx.prepare("SELECT id, status FROM changesets ORDER BY created_at DESC, id DESC")?;
        let changeset_rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let mut changeset_statuses: Vec<String> = CHANGESET_STATUS_ORDER
            .iter()
            .map(|value| value.to_string())
            .collect();
        for (_, status) in &changeset_rows {
            if !changeset_statuses.contains(status) {
                changeset_statuses.push(status.clone());
            }
        }
        let mut changesets = Vec::new();
        for status in &changeset_statuses {
            let ids: Vec<String> = changeset_rows
                .iter()
                .filter(|(_, value)| value == status)
                .map(|(id, _)| id.clone())
                .collect();
            if ids.is_empty() {
                continue;
            }
            let count = ids.len();
            let (ids, omitted) = if NONTERMINAL_CHANGESET_STATES.contains(&status.as_str()) {
                cap(ids)
            } else {
                (Vec::new(), 0)
            };
            changesets.push(StatusChangeSetGroup {
                status: status.clone(),
                count,
                ids,
                omitted,
            });
        }

        // Work that went ahead past findings its owner had not assessed, while
        // any of those findings is still open and unassessed. Intents drive
        // the join, so each one's events are found through the entity index
        // instead of by scanning the whole log for one event type.
        let mut statement = tx.prepare(
            "SELECT e.seq, e.entity_id, i.agent_id, e.payload_json, e.created_at
             FROM intents i CROSS JOIN events e
               ON e.entity_type = 'Intent' AND e.entity_id = i.id
             WHERE i.status NOT IN ('COMMITTED', 'DISCARDED') AND e.event_type = ?1
             ORDER BY e.seq DESC",
        )?;
        let proceeded_rows = statement
            .query_map([PROCEEDED_PAST_FINDINGS_EVENT], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let mut still_unassessed = tx.prepare(
            "SELECT severity, status FROM conflicts
             WHERE id = ?1 AND status IN ('OPEN', 'COORDINATING')
             AND NOT EXISTS (
                 SELECT 1 FROM assessments WHERE intent_id = ?2 AND related_intent_id = ?3
             )",
        )?;
        let mut proceeded = Vec::new();
        for (event_seq, intent_id, agent_id, payload, recorded_at) in proceeded_rows {
            let Ok(payload) = serde_json::from_str::<Value>(&payload) else {
                continue;
            };
            let recorded: Vec<UnassessedFinding> =
                serde_json::from_value(payload["findings"].clone()).unwrap_or_default();
            let mut findings = Vec::new();
            for mut finding in recorded {
                let current = still_unassessed
                    .query_row(
                        params![finding.conflict_id, intent_id, finding.related_intent_id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .optional()?;
                if let Some((severity, status)) = current {
                    finding.severity = severity;
                    finding.status = status;
                    findings.push(finding);
                }
            }
            if findings.is_empty() {
                continue;
            }
            proceeded.push(StatusProceededPastFindings {
                intent_id,
                agent_name: agent_name(&agent_id),
                agent_id,
                action: payload["action"].as_str().unwrap_or_default().to_string(),
                changeset_id: payload["changeset_id"].as_str().map(str::to_string),
                findings,
                event_seq,
                recorded_at,
            });
        }
        drop(still_unassessed);
        let (proceeded_past_findings, proceeded_past_findings_omitted) = cap(proceeded);

        let as_of_event = latest_event_seq(&tx)?;
        tx.commit()?;

        Ok(StatusReport {
            agents,
            agents_omitted,
            stale_agents,
            intents,
            claims,
            claims_omitted,
            conflicts,
            conflicts_on_stopped_work: stopped.len(),
            conflicts_omitted,
            wait_cycles,
            wait_cycles_omitted,
            changesets,
            proceeded_past_findings,
            proceeded_past_findings_omitted,
            as_of_event,
        })
    }
}

/// Every wait cycle among open intents, sorted by first intent id.
///
/// An intent waits on another when the latest assessment it recorded about
/// that intent has action `waiting`; a later assessment with any other action
/// takes the edge away. Only open intents take part: an ACCEPTED, COMMITTED
/// or DISCARDED intent is waiting on nothing, and nothing has to wait behind
/// it. A cycle is a set of two or more intents that can each reach every
/// other along those edges, found by intersecting what each one reaches
/// forwards and backwards. The edge count is the number of `waiting`
/// assessments still standing, which stays small, so the quadratic bound does
/// not matter here.
fn find_wait_cycles(conn: &Connection) -> Result<Vec<WaitCycle>> {
    let mut statement = conn.prepare(
        "SELECT a.id, a.agent_id, a.intent_id, a.related_intent_id, a.action, a.created_at,
                waiting.status, awaited.status
         FROM assessments a
         JOIN intents waiting ON waiting.id = a.intent_id
         JOIN intents awaited ON awaited.id = a.related_intent_id
         ORDER BY a.created_at, a.rowid",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                WaitEdge {
                    assessment_id: row.get(0)?,
                    agent_id: row.get(1)?,
                    intent_id: row.get(2)?,
                    waiting_on: row.get(3)?,
                    recorded_at: row.get(5)?,
                },
                row.get::<_, String>(4)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Later rows replace earlier ones, so each pair keeps its latest action.
    let mut latest: HashMap<(String, String), (WaitEdge, String)> = HashMap::new();
    for (edge, action, waiting_status, awaited_status) in rows {
        if TERMINAL_INTENT_STATES.contains(&waiting_status.as_str())
            || TERMINAL_INTENT_STATES.contains(&awaited_status.as_str())
        {
            continue;
        }
        latest.insert(
            (edge.intent_id.clone(), edge.waiting_on.clone()),
            (edge, action),
        );
    }
    let mut edges: Vec<WaitEdge> = latest
        .into_values()
        .filter(|(_, action)| action == AssessmentAction::Waiting.as_str())
        .map(|(edge, _)| edge)
        .collect();
    edges.sort_by(|a, b| (&a.intent_id, &a.waiting_on).cmp(&(&b.intent_id, &b.waiting_on)));

    let mut forward: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut backward: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in &edges {
        forward
            .entry(edge.intent_id.as_str())
            .or_default()
            .push(edge.waiting_on.as_str());
        backward
            .entry(edge.waiting_on.as_str())
            .or_default()
            .push(edge.intent_id.as_str());
    }
    let reach = |start: &str, adjacency: &HashMap<&str, Vec<&str>>| -> BTreeSet<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue = vec![start.to_string()];
        while let Some(node) = queue.pop() {
            for next in adjacency.get(node.as_str()).into_iter().flatten() {
                if seen.insert((*next).to_string()) {
                    queue.push((*next).to_string());
                }
            }
        }
        seen
    };
    let nodes: BTreeSet<&str> = edges.iter().map(|edge| edge.intent_id.as_str()).collect();
    let mut placed: HashSet<String> = HashSet::new();
    let mut cycles = Vec::new();
    for node in nodes {
        if placed.contains(node) {
            continue;
        }
        let ahead = reach(node, &forward);
        if !ahead.contains(node) {
            // Not on any cycle: nothing it waits on waits back on it.
            continue;
        }
        let behind = reach(node, &backward);
        let members: Vec<String> = ahead.intersection(&behind).cloned().collect();
        placed.extend(members.iter().cloned());
        let waits: Vec<WaitEdge> = edges
            .iter()
            .filter(|edge| members.contains(&edge.intent_id) && members.contains(&edge.waiting_on))
            .cloned()
            .collect();
        cycles.push(WaitCycle {
            message: wait_cycle_message(&members),
            intent_ids: members,
            waits,
        });
    }
    Ok(cycles)
}

fn wait_cycle_message(intent_ids: &[String]) -> String {
    let named: Vec<String> = intent_ids.iter().map(|id| format!("`{id}`")).collect();
    let advice = "Record a new assessment with another action to break the cycle: a waiting assessment never expires.";
    match named.as_slice() {
        [first, second] => format!(
            "{first} and {second} are each waiting on the other, so neither will move until one of them proceeds or the conflict between them is resolved. {advice}"
        ),
        [rest @ .., last] => format!(
            "{} and {last} are waiting on one another in a cycle, so none of them will move until one of them proceeds or the conflicts between them are resolved. {advice}",
            rest.join(", ")
        ),
        [] => String::new(),
    }
}

/// Keep the first [`STATUS_LIST_LIMIT`] entries and count the rest.
fn cap<T>(mut entries: Vec<T>) -> (Vec<T>, usize) {
    let omitted = entries.len().saturating_sub(STATUS_LIST_LIMIT);
    entries.truncate(STATUS_LIST_LIMIT);
    (entries, omitted)
}

/// Run synchronous SQLite, filesystem, or Git work away from Tokio's async
/// worker threads. Foremerge keeps these closures bounded and does not use
/// this helper for the long-running validation subprocess itself.
async fn blocking<T, F>(operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .context("blocking Foremerge operation panicked or was cancelled")?
}

/// A ChangeSet built from a snapshot but not yet written. The agent and intent
/// are as they were read before the snapshot, and are rechecked on commit.
struct PreparedChangeSet {
    agent: Agent,
    intent: Intent,
    changeset: ChangeSet,
    worktree: PathBuf,
    common_dir: PathBuf,
    now: String,
    /// The code this ChangeSet adds, indexed.
    added: CodeIndex,
    /// The code other open work has published so far.
    written: Vec<WrittenCode>,
}

/// Whether a plan changes a name that other code could use: a symbol or an
/// environment variable, with an operation that is not additive.
fn changes_a_name(scopes: &[ScopeClaim]) -> bool {
    scopes.iter().any(|claim| {
        matches!(
            claim.scope.kind.to_ascii_lowercase().as_str(),
            "symbol" | "env"
        ) && claim.operation.changes()
            && !matches!(claim.operation, Operation::Add | Operation::Extend)
    })
}

/// One open intent's published code, by the commit that holds it.
pub(crate) struct OpenCode {
    pub(crate) intent_id: String,
    pub(crate) agent_id: String,
    pub(crate) summary: String,
    pub(crate) commit: String,
    pub(crate) branch: Option<String>,
}

/// The lines another intent's current ChangeSet adds, and the branch they are
/// on, read before a write takes the lock because reading them runs Git.
struct WrittenCode {
    intent_id: String,
    branch: Option<String>,
    added: CodeIndex,
}

/// What [`record_changed_dependencies`] stored, and what to tell the caller.
#[derive(Default)]
struct ChangedDependencies {
    conflicts: Vec<Conflict>,
    warnings: Vec<String>,
}

/// ChangeSet statuses whose candidate can be validated as half of a pair:
/// published, and neither replaced by a newer revision nor landed.
const PAIR_VALIDATION_STATES: &[&str] = &["PROVISIONAL", "VALIDATED", "ACCEPTED"];
const PAIR_PASSED: &str = "PASSED";
const PAIR_FAILED: &str = "FAILED";
const PAIR_MERGE_CONFLICT: &str = "MERGE_CONFLICT";
const PAIR_STALE: &str = "STALE";

/// Everything a pair validation reads from the ledger, read in one go before
/// any Git work or command runs.
struct PairInputs {
    check_name: String,
    check: checks::NamedCheck,
    common_dir: PathBuf,
    members: Vec<PairMember>,
    /// Each candidate's recorded diff base, for finding the paths both changed.
    bases: Vec<Option<String>>,
    findings: Vec<PairFinding>,
}

impl Foremerge {
    /// Run a trusted named check on Git's merge of two ChangeSets' candidate
    /// commits, and record the result as evidence naming both.
    ///
    /// The check runs under the rules `run_verification` applies: only a
    /// check from the trusted registry of the repository this store is bound
    /// to, at the root of the tree it verifies, with the same timeout, output
    /// bounds and process-group kill, starting with no excluded generated
    /// files present, and counting only if it leaves the tree's fingerprint
    /// unchanged. The tree is a throwaway checkout of the merge in a private
    /// temporary directory, made with hooks disabled and removed together with
    /// its worktree registration whatever happens. No agent's worktree is read
    /// or written.
    ///
    /// A merge that conflicts is itself the result, and the check does not
    /// run. Neither ChangeSet nor intent is changed, and the result counts
    /// neither towards nor against either one's acceptance.
    pub async fn validate_pair(&self, request: PairValidationRequest) -> Result<PairValidation> {
        let [first_id, second_id] = request.changeset_ids;
        if first_id == second_id {
            bail!("INVALID_INPUT: pair validation needs two different ChangeSets");
        }
        let check_name = request.check;
        let load_service = self.clone();
        let PairInputs {
            check_name,
            check,
            common_dir,
            members,
            bases,
            findings,
        } = blocking(move || load_service.load_pair(&first_id, &second_id, &check_name)).await?;

        let merge_dir = common_dir.clone();
        let commits: Vec<String> = members.iter().map(|member| member.commit.clone()).collect();
        let (merge, shared_paths) = blocking(move || {
            let merge = git::merge_commits(&merge_dir, &commits[0], &commits[1])?;
            let mut shared: Option<BTreeSet<String>> = None;
            for (base, commit) in bases.iter().zip(&commits) {
                let paths: BTreeSet<String> =
                    git::changed_paths_in(&merge_dir, base.as_deref(), commit)?
                        .into_iter()
                        .collect();
                shared = Some(match shared {
                    None => paths,
                    Some(earlier) => earlier.intersection(&paths).cloned().collect(),
                });
            }
            Ok((merge, shared.unwrap_or_default().into_iter().collect()))
        })
        .await?;
        let mut result = PairValidation {
            id: id("pvl"),
            changesets: members,
            check: check_name,
            command: check.command.clone(),
            timeout_seconds: check.timeout_seconds,
            overlap: PairOverlap {
                findings,
                shared_paths,
            },
            merge: PairMerge {
                merge_bases: merge.merge_bases,
                clean: merge.clean,
                tree: merge.tree,
                commit: None,
                conflicted_paths: merge.conflicted_paths,
            },
            outcome: PAIR_MERGE_CONFLICT.to_string(),
            passed: None,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 0,
            authoritative: true,
            stale_reason: None,
            exclusion_ruleset_digest: None,
            excluded_paths: Vec::new(),
            run_at: String::new(),
        };

        let mut cleanup = Ok(());
        if result.merge.clean {
            let checkout_dir = common_dir.clone();
            let tree = result.merge.tree.clone();
            let parents: Vec<String> = result
                .changesets
                .iter()
                .map(|member| member.commit.clone())
                .collect();
            let message = format!(
                "Foremerge pair validation of {} and {}\n\nA throwaway merge made to run a check on; not for integration.\n",
                result.changesets[0].changeset_id, result.changesets[1].changeset_id
            );
            let (commit, worktree, start) = blocking(move || {
                let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
                let commit = git::commit_merged_tree(&checkout_dir, &tree, &parents, &message)?;
                let worktree = git::TemporaryWorktree::create(&checkout_dir, &commit)?;
                let start = git::ignoring_inherited_location(|| git::snapshot(worktree.path()))?;
                ensure_validation_root(worktree.path(), &start.root)?;
                if canonical_path(&start.common_dir) != canonical_path(&checkout_dir) {
                    bail!(
                        "INVALID_INPUT: the temporary checkout does not belong to the repository this coordination store is bound to"
                    );
                }
                // The same clean start `run_verification` requires, so every
                // excluded path seen afterwards was produced by this run.
                if !start.excluded_paths.is_empty() {
                    bail!(
                        "CHECK_FAILED: excluded generated files are already present in the temporary checkout: {}",
                        start.excluded_paths.join(", ")
                    );
                }
                Ok((commit, worktree, start))
            })
            .await?;
            result.merge.commit = Some(commit);
            // If the run itself errors, dropping `worktree` removes the
            // checkout and its registration.
            let run = run_check_command(
                &check.command,
                &start.root,
                check.timeout_seconds,
                git::LOCATION_ENV,
            )
            .await?;
            let (final_snapshot, removed) = blocking(move || {
                let final_snapshot =
                    git::ignoring_inherited_location(|| git::snapshot(worktree.path()));
                Ok((final_snapshot, worktree.remove()))
            })
            .await?;
            cleanup = removed;
            result.outcome = if run.passed { PAIR_PASSED } else { PAIR_FAILED }.to_string();
            result.passed = Some(run.passed);
            result.exit_code = run.exit_code;
            result.stdout = run.stdout;
            result.stderr = run.stderr;
            result.duration_ms = run.duration_ms;
            result.exclusion_ruleset_digest = Some(start.exclusion_ruleset_digest.clone());
            if let Ok(snapshot) = &final_snapshot {
                result.excluded_paths = snapshot.excluded_paths.clone();
            }
            let stale_reason = match final_snapshot {
                Err(error) => Some(format!(
                    "the final snapshot of the merged tree failed: {error:#}"
                )),
                Ok(snapshot) if snapshot.fingerprint != start.fingerprint => {
                    const SHOWN: usize = 10;
                    let mut changed = snapshot
                        .changed_files
                        .iter()
                        .take(SHOWN)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    if snapshot.changed_files.len() > SHOWN {
                        changed.push_str(&format!(
                            ", and {} more",
                            snapshot.changed_files.len() - SHOWN
                        ));
                    }
                    Some(format!(
                        "the check changed the merged tree while it ran ({changed}); ignore its generated output or add validation exclusions for it"
                    ))
                }
                Ok(_) => None,
            };
            if let Some(reason) = stale_reason {
                result.outcome = PAIR_STALE.to_string();
                result.authoritative = false;
                result.stale_reason = Some(reason);
            }
        }
        result.run_at = Utc::now().to_rfc3339();
        let record_service = self.clone();
        let recorded = result.clone();
        blocking(move || record_service.record_pair_validation(&recorded)).await?;
        if let Err(error) = cleanup {
            bail!(
                "{error:#}; the pair result {} ({}) was recorded",
                result.id,
                result.outcome
            );
        }
        if let Some(reason) = result.stale_reason.as_deref() {
            bail!(
                "STALE_CHANGESET: {reason}; the non-authoritative pair result {} was retained",
                result.id
            );
        }
        Ok(result)
    }

    fn load_pair(&self, first_id: &str, second_id: &str, check_name: &str) -> Result<PairInputs> {
        // The same resolution `run_verification` uses: the registry of the
        // repository this store is bound to, never a caller's directory.
        let check = self.trusted_check(check_name)?;
        let common_dir = self.repository_common_dir()?.ok_or_else(|| {
            anyhow::anyhow!(
                "INVALID_INPUT: this coordination store is not bound to a Git repository yet"
            )
        })?;
        let conn = self.store.lock()?;
        let mut members = Vec::with_capacity(2);
        let mut bases = Vec::with_capacity(2);
        for changeset_id in [first_id, second_id] {
            let changeset = changeset_by_id(&conn, changeset_id)?;
            require_state(
                &changeset.status,
                PAIR_VALIDATION_STATES,
                "validate a ChangeSet as part of a pair",
            )?;
            let commit = pair_candidate(&changeset)?;
            bases.push(
                changeset
                    .base_ref
                    .clone()
                    .filter(|base| git::is_object_id(base)),
            );
            members.push(PairMember {
                changeset_id: changeset.id,
                intent_id: changeset.intent_id,
                agent_id: changeset.agent_id,
                summary: changeset.summary,
                status: changeset.status,
                commit,
            });
        }
        if members[0].intent_id == members[1].intent_id {
            bail!(
                "INVALID_INPUT: both ChangeSets belong to intent {}; a pair is two different intents' work",
                members[0].intent_id
            );
        }
        let findings = pair_findings(&conn, &members[0].intent_id, &members[1].intent_id)?;
        Ok(PairInputs {
            check_name: check_name.to_string(),
            check,
            common_dir,
            members,
            bases,
            findings,
        })
    }

    /// Every pair validation a ChangeSet was part of, newest first, including
    /// the non-authoritative ones.
    pub fn pair_validations(&self, changeset_id: &str) -> Result<Vec<PairValidation>> {
        let conn = self.store.lock()?;
        changeset_by_id(&conn, changeset_id)?;
        let mut statement = conn.prepare_cached(
            "SELECT result.data_json
             FROM graph_nodes changeset
             JOIN graph_edges edge ON edge.from_node_id = changeset.id AND edge.kind = 'PAIR_VALIDATION'
             JOIN graph_nodes result ON result.id = edge.to_node_id
             WHERE changeset.kind = 'ChangeSet' AND changeset.node_key = ?1
             ORDER BY result.created_at DESC, result.node_key DESC",
        )?;
        Ok(statement
            .query_map([changeset_id], |row| from_json(row.get::<_, String>(0)?))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Write a pair result to the event log and the graph projection, and
    /// nothing else. No ChangeSet, intent or validation row is read or
    /// written, so a pair result cannot move either side's lifecycle and never
    /// reaches the acceptance gate, which reads only `validations`.
    fn record_pair_validation(&self, result: &PairValidation) -> Result<()> {
        let mut conn = self.store.lock()?;
        let tx = Store::immediate_tx(&mut conn)?;
        let result_node = Store::upsert_node(
            &tx,
            "Result",
            &result.id,
            &result.outcome,
            &serde_json::to_value(result)?,
        )?;
        for member in &result.changesets {
            // An empty object is a placeholder: an existing node keeps its data.
            let changeset_node = Store::upsert_node(
                &tx,
                "ChangeSet",
                &member.changeset_id,
                &member.summary,
                &json!({}),
            )?;
            Store::link_nodes(
                &tx,
                &changeset_node,
                &result_node,
                "PAIR_VALIDATION",
                &json!({}),
            )?;
        }
        Store::append_event(
            &tx,
            "pair_validation.completed",
            "PairValidation",
            &result.id,
            None,
            &json!({
                "changesets": result.changesets,
                "check": result.check,
                "command": result.command,
                "timeout_seconds": result.timeout_seconds,
                "overlap": result.overlap,
                "merge": result.merge,
                "outcome": result.outcome,
                "passed": result.passed,
                "exit_code": result.exit_code,
                "duration_ms": result.duration_ms,
                "authoritative": result.authoritative,
                "stale_reason": result.stale_reason,
                "exclusion_ruleset_digest": result.exclusion_ruleset_digest,
                "excluded_paths": result.excluded_paths,
                "stdout_sha256": digest(&result.stdout),
                "stderr_sha256": digest(&result.stderr),
                "run_at": result.run_at,
            }),
        )?;
        tx.commit()?;
        Ok(())
    }
}

/// The commit a ChangeSet published, for merging with another ChangeSet's.
fn pair_candidate(changeset: &ChangeSet) -> Result<String> {
    let git = changeset.provenance.get("git");
    if git
        .and_then(|git| git.get("dirty"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        bail!(
            "INVALID_INPUT: ChangeSet {} was published from a worktree with uncommitted changes, so no commit holds what it published; publish it again from a commit to validate it as part of a pair",
            changeset.id
        );
    }
    let candidate = changeset
        .accepted_commit
        .clone()
        .or_else(|| {
            git.and_then(|git| git.get("candidate"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "INVALID_INPUT: ChangeSet {} records no candidate commit, so there is nothing to merge",
                changeset.id
            )
        })?;
    if !git::is_object_id(&candidate) {
        bail!(
            "INVALID_INPUT: ChangeSet {} records its candidate as '{candidate}', which is not a commit id",
            changeset.id
        );
    }
    Ok(candidate)
}

/// Every finding recorded between two intents, in either direction and any
/// status, oldest first.
fn pair_findings(conn: &Connection, first: &str, second: &str) -> Result<Vec<PairFinding>> {
    let mut statement = conn.prepare(
        "SELECT id, kind, severity, status FROM conflicts
         WHERE (source_intent_id = ?1 AND target_intent_id = ?2)
            OR (source_intent_id = ?2 AND target_intent_id = ?1)
         ORDER BY detected_at, id",
    )?;
    let findings = statement
        .query_map(params![first, second], |row| {
            Ok(PairFinding {
                conflict_id: row.get(0)?,
                kind: row.get(1)?,
                severity: row.get(2)?,
                status: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(findings)
}

/// Synchronous drop guard for validation cancellation. Axum gives in-flight
/// validations a bounded grace period; if the request future is then dropped,
/// this guard terminates the subprocess tree rather than leaking descendants.
#[cfg(any(unix, windows))]
struct ValidationProcessGuard {
    pid: u32,
    armed: bool,
}

#[cfg(any(unix, windows))]
impl ValidationProcessGuard {
    fn new(pid: u32) -> Self {
        Self { pid, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for ValidationProcessGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::process::Command::new("/bin/kill")
                .args(["-KILL", "--", &format!("-{}", self.pid)])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

#[cfg(windows)]
impl Drop for ValidationProcessGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &self.pid.to_string(), "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn insert_validation_attempt(tx: &Transaction<'_>, attempt: &ValidationAttempt) -> Result<()> {
    // A run is activity on the intent it validates, pass or fail, applied or
    // stale, whoever ran it: a long check loop is work even while its agent
    // makes no call. A validation names no agent, so it refreshes the intent
    // and not any agent's heartbeat.
    let (intent_id, owner): (String, String) = tx.query_row(
        "SELECT i.id, i.agent_id FROM changesets c JOIN intents i ON i.id = c.intent_id
         WHERE c.id = ?1",
        [&attempt.changeset_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    note_intent_activity(tx, &intent_id, &owner)?;
    tx.execute(
        "INSERT INTO validation_attempts(
         id, changeset_id, command_json, passed, exit_code, stdout, stderr, duration_ms,
         expected_fingerprint, observed_fingerprint, authoritative, stale_reason,
         changed_files_json, excluded_paths_json, exclusion_ruleset_digest, run_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            attempt.id,
            attempt.changeset_id,
            to_json(&attempt.command)?,
            attempt.passed,
            attempt.exit_code,
            attempt.stdout,
            attempt.stderr,
            attempt.duration_ms as i64,
            attempt.expected_fingerprint,
            attempt.observed_fingerprint,
            attempt.authoritative,
            attempt.stale_reason,
            to_json(&attempt.changed_files)?,
            to_json(&attempt.excluded_paths)?,
            attempt.exclusion_ruleset_digest,
            attempt.run_at,
        ],
    )?;
    Ok(())
}

fn validation_attempt_event(attempt: &ValidationAttempt) -> Value {
    json!({
        "changeset_id": attempt.changeset_id,
        "passed": attempt.passed,
        "exit_code": attempt.exit_code,
        "duration_ms": attempt.duration_ms,
        "expected_fingerprint": attempt.expected_fingerprint,
        "observed_fingerprint": attempt.observed_fingerprint,
        "authoritative": attempt.authoritative,
        "stale_reason": attempt.stale_reason,
        "changed_files": attempt.changed_files,
        "excluded_paths": attempt.excluded_paths,
        "exclusion_ruleset_digest": attempt.exclusion_ruleset_digest,
        "stdout_sha256": digest(&attempt.stdout),
        "stderr_sha256": digest(&attempt.stderr),
    })
}

fn fingerprint_diagnostic(changeset: &ChangeSet, snapshot: &git::GitSnapshot) -> String {
    let expected: BTreeSet<String> = changeset
        .provenance
        .get("git")
        .and_then(|snapshot| snapshot.get("changed_files"))
        .and_then(Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_else(|| changeset.files.iter().cloned().collect());
    let observed: BTreeSet<String> = snapshot.changed_files.iter().cloned().collect();
    let added = observed.difference(&expected).cloned().collect::<Vec<_>>();
    let removed = expected.difference(&observed).cloned().collect::<Vec<_>>();
    let mut parts = vec![format!(
        "; expected fingerprint {}, observed {}",
        changeset.fingerprint, snapshot.fingerprint
    )];
    if !added.is_empty() {
        parts.push(format!("; newly changed paths: {}", added.join(", ")));
    }
    if !removed.is_empty() {
        parts.push(format!("; no longer changed paths: {}", removed.join(", ")));
    }
    if snapshot.exclusion_ruleset_digest
        != changeset
            .provenance
            .get("git")
            .and_then(|snapshot| snapshot.get("exclusion_ruleset_digest"))
            .and_then(Value::as_str)
            .unwrap_or_default()
    {
        parts.push("; validation exclusion rules changed".to_string());
    }
    if !snapshot.excluded_paths.is_empty() {
        parts.push(format!(
            "; currently excluded untracked paths: {}",
            snapshot.excluded_paths.join(", ")
        ));
    }
    parts.concat()
}

/// True for a string with exactly the shape of a generated intent id:
/// `int_` followed by 32 hexadecimal characters.
fn looks_like_intent_id(value: &str) -> bool {
    value.len() == 36
        && value.starts_with("int_")
        && value.as_bytes()[4..].iter().all(u8::is_ascii_hexdigit)
}

/// A declared dependency resolved for the acceptance gate.
struct DependencyCommits {
    intent_id: String,
    /// The dependency's latest ACCEPTED or COMMITTED ChangeSet.
    changeset_id: String,
    /// Its immutable accepted pin, still matched by its accepted ref.
    accepted_commit: String,
    /// Its recorded landing, present only when both the intent and the
    /// ChangeSet are COMMITTED.
    integration_commit: Option<String>,
}

/// The intent status, then the latest ACCEPTED or COMMITTED ChangeSet's id,
/// status, accepted commit and integration commit.
type DependencyRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Resolve a dependency's accepted pin and, once it is COMMITTED, its recorded
/// integration commit. Used both before and inside the acceptance
/// transaction, so the two checks cannot drift apart.
fn dependency_commits(
    conn: &Connection,
    dependency: &str,
    worktree: &Path,
) -> Result<DependencyCommits> {
    let record: Option<DependencyRow> = conn
        .query_row(
            "SELECT i.status, c.id, c.status, c.accepted_commit, c.integration_commit
             FROM intents i
             LEFT JOIN changesets c ON c.id = (
               SELECT id FROM changesets WHERE intent_id = i.id
               AND status IN ('ACCEPTED', 'COMMITTED')
               ORDER BY created_at DESC, id DESC LIMIT 1
             ) WHERE i.id = ?1",
            [dependency],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((state, changeset_id, changeset_status, accepted_commit, integration_commit)) = record
    else {
        bail!("UNSATISFIED_DEPENDENCY: intent {dependency} does not exist");
    };
    if !matches!(state.as_str(), "ACCEPTED" | "COMMITTED") {
        bail!("UNSATISFIED_DEPENDENCY: intent {dependency} is not accepted or committed");
    }
    let changeset_id = changeset_id.ok_or_else(|| {
        anyhow::anyhow!("UNSATISFIED_DEPENDENCY: intent {dependency} has no accepted ChangeSet")
    })?;
    let accepted_commit = accepted_commit.ok_or_else(|| {
        anyhow::anyhow!("UNSATISFIED_DEPENDENCY: intent {dependency} has no pinned accepted commit")
    })?;
    let accepted_ref = git::verify_ref(
        worktree,
        &format!("refs/foremerge/accepted/{changeset_id}"),
    )
    .map_err(|_| {
        anyhow::anyhow!("UNSATISFIED_DEPENDENCY: intent {dependency} has no accepted Git ref")
    })?;
    if accepted_ref != accepted_commit {
        bail!(
            "UNSATISFIED_DEPENDENCY: accepted ref for {dependency} no longer matches its pinned commit"
        );
    }
    let integration_commit = integration_commit
        .filter(|_| state == "COMMITTED" && changeset_status.as_deref() == Some("COMMITTED"));
    Ok(DependencyCommits {
        intent_id: dependency.to_string(),
        changeset_id,
        accepted_commit,
        integration_commit,
    })
}

/// Where a dependency's work is found in a candidate's history: its accepted
/// commit, or, once it is COMMITTED, the integration commit that
/// `record_commit` verified holds it. The second covers a dependency that
/// landed through a squash or rebase merge, whose accepted commit is on no
/// branch that later work starts from. Returns which one was found and its id.
fn require_dependency_ancestry(
    worktree: &Path,
    dependency: &DependencyCommits,
    commit: &str,
) -> Result<(&'static str, String)> {
    let intent = &dependency.intent_id;
    if git::is_ancestor(worktree, &dependency.accepted_commit, commit)? {
        return Ok(("accepted_commit", dependency.accepted_commit.clone()));
    }
    match dependency.integration_commit.as_deref() {
        Some(integration) if git::is_ancestor(worktree, integration, commit)? => {
            Ok(("integration_commit", integration.to_string()))
        }
        Some(_) => bail!(
            "UNSATISFIED_DEPENDENCY: neither the accepted commit nor the recorded integration commit of {intent} is in the candidate ancestry"
        ),
        None => bail!(
            "UNSATISFIED_DEPENDENCY: accepted ref for {intent} is not in the candidate ancestry; if that work landed through a squash or rebase merge, record its landing commit with record_commit and build on that commit"
        ),
    }
}

/// Assessments whose `column` (`intent_id` or `related_intent_id`) is
/// `intent_id`, oldest first.
fn assessments_where(conn: &Connection, column: &str, intent_id: &str) -> Result<Vec<Assessment>> {
    debug_assert!(matches!(column, "intent_id" | "related_intent_id"));
    let mut statement = conn.prepare(&format!(
        "SELECT id, agent_id, intent_id, related_intent_id, verdict, rationale, action,
                created_at FROM assessments WHERE {column} = ?1 ORDER BY created_at, id"
    ))?;
    let rows = statement
        .query_map([intent_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(
            |(
                id,
                agent_id,
                intent_id,
                related_intent_id,
                verdict,
                rationale,
                action,
                created_at,
            )| {
                Ok(Assessment {
                    id,
                    agent_id,
                    intent_id,
                    related_intent_id,
                    verdict: serde_json::from_value(json!(verdict))?,
                    rationale,
                    action: serde_json::from_value(json!(action))?,
                    created_at,
                })
            },
        )
        .collect()
}

/// Keep the newest assessment for each pair of intents, oldest pair first.
/// Each `record_assessment` appends, so the newest one is what was decided.
fn latest_per_pair(assessments: Vec<Assessment>) -> Vec<Assessment> {
    let mut latest: Vec<Assessment> = Vec::new();
    for assessment in assessments {
        latest.retain(|kept| {
            kept.intent_id != assessment.intent_id
                || kept.related_intent_id != assessment.related_intent_id
        });
        latest.push(assessment);
    }
    latest
}

fn open_conflicts_for_intent(conn: &Connection, intent_id: &str) -> Result<OpenConflicts> {
    // The ids and `as_of_event` must come from one snapshot. Write paths call
    // this inside their own transaction; a bare read gets one of its own.
    let read = if conn.is_autocommit() {
        Some(conn.unchecked_transaction()?)
    } else {
        None
    };
    let mut statement = conn.prepare(
        "SELECT id FROM conflicts WHERE status IN ('OPEN', 'COORDINATING')
         AND (source_intent_id = ?1 OR target_intent_id = ?1)
         ORDER BY detected_at DESC, id",
    )?;
    let ids = statement
        .query_map([intent_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let as_of_event = latest_event_seq(conn)?;
    if let Some(read) = read {
        read.commit()?;
    }
    Ok(OpenConflicts {
        count: ids.len(),
        ids,
        as_of_event,
    })
}

/// The event `start_work` and `accept_changeset` append when they go ahead
/// past findings the intent has not assessed.
const PROCEEDED_PAST_FINDINGS_EVENT: &str = "intent.proceeded_past_findings";

/// The OPEN or COORDINATING conflicts on an intent whose other intent it has
/// recorded no assessment of, oldest first.
///
/// An assessment is of a pair of intents, not of one conflict, which is how
/// `publish_intent` asks for it: one assessment of the other intent covers
/// every finding between the two, including any detected after it. Any
/// verdict counts, because the point is that a decision was recorded, not
/// what it was. A conflict with no other intent on record names nothing an
/// assessment could name, so it is left out.
fn unassessed_findings(conn: &Connection, intent_id: &str) -> Result<Vec<UnassessedFinding>> {
    let mut statement = conn.prepare(
        "SELECT id, related, kind, severity, status FROM (
             SELECT id, kind, severity, status, detected_at,
                    CASE WHEN source_intent_id = ?1 THEN target_intent_id
                         ELSE source_intent_id END AS related
             FROM conflicts
             WHERE status IN ('OPEN', 'COORDINATING')
             AND (source_intent_id = ?1 OR target_intent_id = ?1)
         )
         WHERE related IS NOT NULL AND related <> ?1
         AND NOT EXISTS (
             SELECT 1 FROM assessments
             WHERE assessments.intent_id = ?1 AND assessments.related_intent_id = related
         )
         ORDER BY detected_at, id",
    )?;
    Ok(statement
        .query_map([intent_id], |row| {
            Ok(UnassessedFinding {
                conflict_id: row.get(0)?,
                related_intent_id: row.get(1)?,
                kind: row.get(2)?,
                severity: row.get(3)?,
                status: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Run advisory bookkeeping inside the caller's write transaction without
/// letting it change the call's outcome.
///
/// The work runs under a savepoint. If it fails, everything it wrote is rolled
/// back to that savepoint, the transaction goes on as if it had never run, and
/// the error comes back for the caller to report as a warning. Only a failure
/// to manage the savepoint itself is returned as an error, because the
/// transaction's state is then unknown and the call must not commit.
fn advisory<T>(
    tx: &Transaction<'_>,
    work: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<std::result::Result<T, anyhow::Error>> {
    tx.execute_batch("SAVEPOINT foremerge_advisory")?;
    match work(tx) {
        Ok(value) => {
            tx.execute_batch("RELEASE foremerge_advisory")?;
            Ok(Ok(value))
        }
        Err(error) => {
            tx.execute_batch("ROLLBACK TO foremerge_advisory; RELEASE foremerge_advisory")?;
            Ok(Err(error))
        }
    }
}

fn advisory_failure(what: &str, error: &anyhow::Error) -> String {
    format!("{what} could not be recorded; the call itself went ahead unaffected: {error:#}")
}

/// Record that `action` went ahead past findings the intent has not assessed
/// (I-015), and return what to tell the caller.
///
/// This decides nothing. It runs after every gate has passed, inside the
/// caller's transaction so the record commits or rolls back with the
/// transition, and through [`advisory`] so that failing to write it cannot
/// fail the call. `findings` is passed in rather than read here so a caller
/// that changes conflicts on the way, as an operator override does, can name
/// the findings that were open when it went ahead.
fn record_proceeded_past_findings(
    tx: &Transaction<'_>,
    intent: &Intent,
    action: &str,
    changeset_id: Option<&str>,
    findings: Result<Vec<UnassessedFinding>>,
) -> Result<Vec<String>> {
    let findings = match findings {
        Ok(findings) if findings.is_empty() => return Ok(Vec::new()),
        Ok(findings) => findings,
        Err(error) => return Ok(vec![advisory_failure("Unassessed findings", &error)]),
    };
    let recorded = advisory(tx, |tx| {
        let mut payload = json!({ "action": action, "findings": findings });
        if let Some(changeset_id) = changeset_id {
            payload["changeset_id"] = json!(changeset_id);
        }
        Store::append_event(
            tx,
            PROCEEDED_PAST_FINDINGS_EVENT,
            "Intent",
            &intent.id,
            Some(&intent.agent_id),
            &payload,
        )?;
        Ok(())
    })?;
    let mut warnings = vec![proceeded_warning(action, &findings)];
    if let Err(error) = recorded {
        warnings.push(advisory_failure(
            &format!("The {PROCEEDED_PAST_FINDINGS_EVENT} event"),
            &error,
        ));
    }
    Ok(warnings)
}

fn proceeded_warning(action: &str, findings: &[UnassessedFinding]) -> String {
    let went_ahead = if action == "start_work" {
        "Work started"
    } else {
        "This ChangeSet was accepted"
    };
    let count = findings.len();
    let noun = if count == 1 { "finding" } else { "findings" };
    let listed = findings
        .iter()
        .map(|finding| {
            format!(
                "{} ({} {} with {})",
                finding.conflict_id, finding.severity, finding.kind, finding.related_intent_id
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let gate = if action == "start_work" && findings.iter().any(|f| f.severity == "HIGH") {
        " HIGH findings still block accept_changeset until they are resolved."
    } else {
        ""
    };
    format!(
        "{went_ahead} past {count} open {noun} this intent has not assessed: {listed}. This is recorded as an {PROCEEDED_PAST_FINDINGS_EVENT} event and listed in status until each related intent is assessed: call record_assessment for each to record what you decided.{gate}"
    )
}

/// Record where one side's code uses a name the other side's plan changes,
/// between `intent` and every other live intent.
///
/// `added` is the code `intent` itself is publishing, `None` while it is only
/// a plan. `written` is the code other open work already has. Findings are
/// MEDIUM, so like any other finding below HIGH they are not recorded against
/// stopped work, nor between one agent's intents on one task.
fn record_changed_dependencies(
    tx: &Transaction<'_>,
    intent: &Intent,
    agent: &Agent,
    added: Option<&CodeIndex>,
    written: &[WrittenCode],
) -> Result<ChangedDependencies> {
    let mut result = ChangedDependencies::default();
    let own = IntentCandidate {
        id: intent.id.clone(),
        summary: intent.summary.clone(),
        scopes: intent.scopes.clone(),
    };
    for other in active_candidates(tx, Some(&intent.id))? {
        let theirs = written.iter().find(|work| work.intent_id == other.id);
        let mut pairs = Vec::new();
        if let Some(added) = added {
            for used in uses_of_changed_names(&other.scopes, &own.scopes, added) {
                pairs.push((&other, &own, used));
            }
        }
        if let Some(theirs) = theirs {
            for used in uses_of_changed_names(&own.scopes, &other.scopes, &theirs.added) {
                pairs.push((&own, &other, used));
            }
        }
        if pairs.is_empty()
            || same_agent_and_task(tx, &other.id, &agent.id, &intent.task_id)?
            || owner_stopped_since(tx, &other.id)?.is_some()
        {
            continue;
        }
        let owner = agent_by_id(tx, &intent_by_id(tx, &other.id)?.agent_id)?;
        for (changer, user, used) in pairs {
            let finding = changed_dependency_finding(changer, user, &used);
            let stored =
                persist_conflict(tx, &conflict::materialize_finding(finding), Some(&agent.id))?;
            if stored.previously_settled {
                continue;
            }
            let (operation, name) = (used.change.operation.as_str(), &used.name);
            let place = format!("{}:{}", used.seen.file, used.seen.line);
            let their_branch = theirs.and_then(|work| work.branch.as_deref());
            let what = if changer.id == intent.id {
                format!(
                    "{id} ({agent}) already uses `{name}` at {place}, and this work will {operation} it",
                    id = other.id,
                    agent = owner.name,
                )
            } else {
                format!(
                    "this work uses `{name}` at {place}, and {id} ({agent}) will {operation} it: {summary}",
                    id = other.id,
                    agent = owner.name,
                    summary = other.summary,
                )
            };
            let next = match their_branch {
                Some(branch) => format!(
                    "Their code is on branch `{branch}` and not merged yet. Merge that branch into yours and make both work together before you finish, or agree on another order with coordinate_with_agent"
                ),
                None => "They have not published code yet. Agree with coordinate_with_agent who adapts, and check again before you finish".to_string(),
            };
            result.warnings.push(format!(
                "{what}. The two can merge cleanly and still break. {next}. Conflict {}.",
                stored.id
            ));
            result.conflicts.push(stored);
        }
    }
    Ok(result)
}

/// Every intent new work is compared against: all but COMMITTED and DISCARDED.
///
/// ACCEPTED is included. Accepted work waits for a person to land it and record
/// the commit, and until then its code is in one worktree or branch and not on
/// the trunk, so later work on the same scopes needs to know about it.
fn active_candidates(conn: &Connection, exclude: Option<&str>) -> Result<Vec<IntentCandidate>> {
    let mut statement = conn.prepare(
        "SELECT id, summary, scopes_json FROM intents
         WHERE status NOT IN ('COMMITTED', 'DISCARDED')
         AND (?1 IS NULL OR id <> ?1) ORDER BY created_at",
    )?;
    Ok(statement
        .query_map([exclude], |row| {
            let scopes_json: String = row.get(2)?;
            Ok(IntentCandidate {
                id: row.get(0)?,
                summary: row.get(1)?,
                scopes: from_json(scopes_json)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn persist_conflict(
    tx: &Transaction<'_>,
    conflict: &Conflict,
    agent_id: Option<&str>,
) -> Result<Conflict> {
    let planned = plan_conflict_lifecycle(ConflictFinding {
        kind: conflict.kind.clone(),
        severity: conflict.severity.clone(),
        score: conflict.score,
        source_intent_id: conflict.source_intent_id.clone(),
        target_intent_id: conflict.target_intent_id.clone(),
        scope: conflict.scope.clone(),
        explanation: conflict.explanation.clone(),
        suggestion: conflict.suggestion.clone(),
        evidence: conflict.evidence.clone(),
    });
    let mut normalized = conflict.clone();
    normalized.kind = planned.finding.kind;
    normalized.severity = planned.finding.severity;
    normalized.score = planned.finding.score;
    normalized.source_intent_id = planned.finding.source_intent_id;
    normalized.target_intent_id = planned.finding.target_intent_id;
    normalized.scope = planned.finding.scope;
    normalized.explanation = planned.finding.explanation;
    normalized.suggestion = planned.finding.suggestion;
    normalized.evidence = planned.finding.evidence;
    let scope_json = to_json(&normalized.scope)?;
    // The conflict row's identity is the precise scope, matching `pair_key`.
    // On the canonical alias two distinct overlaps would share one row, and the
    // second would fold into the first as a mere redetection.
    let scope_identity = planned.identity.scope_identity;
    // The conflict row is a stable lifecycle identity. A fresh observation of
    // the same identity must never rewrite its original evidence or silently
    // reopen a settled decision; observations are appended separately below.
    let inserted = tx.execute(
        "INSERT INTO conflicts(id, kind, severity, score, source_intent_id, target_intent_id,
         scope_json, scope_identity, explanation, suggestion, evidence_json, status, detected_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(source_intent_id, target_intent_id, kind, scope_identity)
         DO NOTHING",
        params![
            normalized.id,
            normalized.kind,
            normalized.severity,
            normalized.score,
            normalized.source_intent_id,
            normalized.target_intent_id,
            scope_json,
            scope_identity,
            normalized.explanation,
            normalized.suggestion,
            to_json(&normalized.evidence)?,
            normalized.status,
            normalized.detected_at,
        ],
    )?;
    let canonical_id = if inserted == 1 {
        normalized.id.clone()
    } else {
        tx.query_row(
            "SELECT id FROM conflicts
             WHERE source_intent_id IS ?1 AND target_intent_id = ?2
             AND kind = ?3 AND scope_identity = ?4",
            params![
                normalized.source_intent_id,
                normalized.target_intent_id,
                normalized.kind,
                scope_identity,
            ],
            |row| row.get::<_, String>(0),
        )?
    };
    let mut canonical = conflict_by_id(tx, &canonical_id)?;
    let previously_settled = !matches!(canonical.status.as_str(), "OPEN" | "COORDINATING");
    canonical.previously_settled = previously_settled;
    let detection = ConflictDetection {
        id: id("dtn"),
        conflict_id: canonical.id.clone(),
        severity: normalized.severity.clone(),
        score: normalized.score,
        scope: normalized.scope.clone(),
        explanation: normalized.explanation.clone(),
        suggestion: normalized.suggestion.clone(),
        evidence: normalized.evidence.clone(),
        previously_settled,
        detected_at: normalized.detected_at.clone(),
    };
    tx.execute(
        "INSERT INTO conflict_detections(id, conflict_id, severity, score, scope_json,
         explanation, suggestion, evidence_json, previously_settled, detected_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            detection.id,
            detection.conflict_id,
            detection.severity,
            detection.score,
            to_json(&detection.scope)?,
            detection.explanation,
            detection.suggestion,
            to_json(&detection.evidence)?,
            detection.previously_settled,
            detection.detected_at,
        ],
    )?;
    let mut graph_conflict = canonical.clone();
    graph_conflict.previously_settled = false;
    let conflict_node = Store::upsert_node(
        tx,
        "Conflict",
        &canonical.id,
        &canonical.explanation,
        &serde_json::to_value(&graph_conflict)?,
    )?;
    let detection_node = Store::upsert_node(
        tx,
        "ConflictDetection",
        &detection.id,
        &detection.explanation,
        &serde_json::to_value(&detection)?,
    )?;
    Store::link_nodes(
        tx,
        &detection_node,
        &conflict_node,
        "OCCURRENCE_OF",
        &json!({}),
    )?;
    if let Some(source_intent_id) = canonical.source_intent_id.as_deref() {
        let source_node =
            Store::upsert_node(tx, "Intent", source_intent_id, source_intent_id, &json!({}))?;
        Store::link_nodes(tx, &source_node, &conflict_node, "HAS_CONFLICT", &json!({}))?;
    }
    let target_node = Store::upsert_node(
        tx,
        "Intent",
        &canonical.target_intent_id,
        &canonical.target_intent_id,
        &json!({}),
    )?;
    Store::link_nodes(
        tx,
        &conflict_node,
        &target_node,
        "CONFLICTS_WITH",
        &json!({}),
    )?;
    Store::append_event(
        tx,
        if inserted == 1 {
            "conflict.detected"
        } else {
            "conflict.redetected"
        },
        "Conflict",
        &canonical.id,
        agent_id,
        &json!({
            "conflict": canonical,
            "detection": detection,
        }),
    )?;
    Ok(canonical)
}

fn transition_intent(
    tx: &Transaction<'_>,
    intent_id: &str,
    agent_id: &str,
    from: &str,
    to: &str,
) -> Result<()> {
    validate_transition(from, to)?;
    let now = Utc::now().to_rfc3339();
    let changed = tx.execute(
        "UPDATE intents SET status = ?3, version = version + 1, updated_at = ?4
         WHERE id = ?1 AND status = ?2",
        params![intent_id, from, to, now],
    )?;
    if changed != 1 {
        bail!("STATE_RACE: intent {intent_id} is no longer {from}");
    }
    Store::append_event(
        tx,
        "lifecycle.transitioned",
        "Intent",
        intent_id,
        Some(agent_id),
        &json!({ "from": from, "to": to }),
    )?;
    refresh_intent_node(tx, intent_id)?;
    Ok(())
}

fn refresh_intent_node(tx: &Transaction<'_>, intent_id: &str) -> Result<()> {
    let intent = intent_by_id(tx, intent_id)?;
    Store::upsert_node(
        tx,
        "Intent",
        intent_id,
        &intent.summary,
        &serde_json::to_value(&intent)?,
    )?;
    Ok(())
}

fn refresh_changeset_node(tx: &Transaction<'_>, changeset_id: &str) -> Result<()> {
    let changeset = changeset_by_id(tx, changeset_id)?;
    Store::upsert_node(
        tx,
        "ChangeSet",
        changeset_id,
        &changeset.summary,
        &serde_json::to_value(&changeset)?,
    )?;
    Ok(())
}

fn refresh_conflict_node(tx: &Transaction<'_>, conflict_id: &str) -> Result<()> {
    let conflict = conflict_by_id(tx, conflict_id)?;
    Store::upsert_node(
        tx,
        "Conflict",
        conflict_id,
        &conflict.explanation,
        &serde_json::to_value(&conflict)?,
    )?;
    Ok(())
}

fn refresh_claim_nodes_for_intent(tx: &Transaction<'_>, intent_id: &str) -> Result<()> {
    for claim in claims_for_intent(tx, intent_id)? {
        Store::upsert_node(
            tx,
            "Claim",
            &claim.id,
            &claim.scope.canonical(),
            &serde_json::to_value(&claim)?,
        )?;
    }
    Ok(())
}

pub fn validate_transition(from: &str, to: &str) -> Result<()> {
    let allowed = matches!(
        (from, to),
        ("INTENT", "CLAIMED")
            | ("CLAIMED", "IN_PROGRESS")
            | ("IN_PROGRESS", "PROVISIONAL")
            | ("PROVISIONAL", "VALIDATED")
            | ("VALIDATED", "ACCEPTED")
            // Accepting straight from PROVISIONAL is how work with nothing to
            // verify reaches a terminal state. It is not a way around the gate:
            // acceptance still refuses unless the repository's policy permits
            // unverified work or an operator records a reason, and the outcome
            // is stored on the ChangeSet as UNVERIFIED or FAILED.
            | ("PROVISIONAL", "ACCEPTED")
            | ("ACCEPTED", "COMMITTED")
    );
    if allowed {
        Ok(())
    } else {
        bail!("INVALID_TRANSITION: {from} -> {to}")
    }
}

fn require_state(current: &str, expected: &[&str], action: &str) -> Result<()> {
    if expected.contains(&current) {
        Ok(())
    } else {
        bail!(
            "INVALID_TRANSITION: cannot {action} while state is {current}; expected {}",
            expected.join(" or ")
        )
    }
}

/// Normalize declared scopes and fold the ones that name the same thing.
///
/// `App\Billing\Report::render` and `app/billing/Report::render` are one
/// scope, so a request carrying both is describing a single scope twice. The
/// storage layer keys on that same precise identity, so leaving the duplicate
/// in place surfaced a raw primary-key violation from SQLite instead of an
/// answer. Two entries that agree are collapsed; two that declare different
/// operations on one scope are a contradiction the caller has to resolve,
/// because Foremerge cannot know which one it meant.
fn normalize_scopes(scopes: Vec<ScopeClaim>) -> Result<Vec<ScopeClaim>> {
    normalize_publish_scopes(scopes).map_err(Into::into)
}

/// Claims name a scope without restating what the intent does to it, because
/// the intent already declared that.
///
/// Folded the same way, so claiming one scope under two spellings records one
/// claim rather than returning the same claim id twice.
fn normalize_plain_scopes(scopes: Vec<Scope>) -> Result<Vec<Scope>> {
    let mut folded: Vec<Scope> = Vec::new();
    for scope in scopes {
        let scope = scope.normalized()?;
        if !folded
            .iter()
            .any(|existing| existing.precise() == scope.precise())
        {
            folded.push(scope);
        }
    }
    Ok(folded)
}

/// Whether any intent declares this exact scope, which makes a key that looks
/// like a restated operation a real name instead.
fn scope_is_declared(conn: &Connection, scope: &Scope) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM intent_scopes WHERE precise_scope = ?1)",
        params![scope.precise()],
        |row| row.get(0),
    )?)
}

/// The operation an agent restated inside a scope key, with the key it meant.
///
/// `intent publish` and `conflicts check` take `KIND:KEY=OPERATION`, and an
/// agent that learned that form repeats it where only `KIND:KEY` belongs.
/// Taken literally, `symbol:PaymentService=replace` names a symbol called
/// `PaymentService=replace`, which never overlaps `symbol:PaymentService`, so
/// the overlap warning a claim exists to raise is silently lost.
///
/// Only a suffix that is exactly an [`Operation`] qualifies. Any other `=` is
/// ordinary key text, as in `api:GET /search?q=x` or `config:FEATURE=on`.
fn restated_operation(scope: &Scope) -> Option<(&str, Operation)> {
    scope.key.rsplit_once('=').and_then(|(key, suffix)| {
        Operation::parse(suffix)
            .ok()
            .map(|operation| (key, operation))
    })
}

/// Refuse a scope whose key restates an operation.
///
/// The refusal lives in the service rather than the CLI because MCP and HTTP
/// callers pass the key as a structured field and make the same mistake
/// without any parsing. It is only reached for a key no intent declared: a key
/// that genuinely ends in `=replace` is claimable, because the ledger proves it
/// is a name rather than a mistake.
fn restated_operation_error(
    scope: &Scope,
    key: &str,
    operation: Operation,
    taken_by: &str,
) -> anyhow::Error {
    let meant = key.trim();
    // With nothing left of the key, there is no scope to suggest, and
    // suggesting `symbol:` would be worse than suggesting nothing.
    let suggestion = if meant.is_empty() {
        String::new()
    } else {
        format!(" Use '{kind}:{meant}' here.", kind = scope.kind)
    };
    anyhow::anyhow!(
        "INVALID_INPUT: scope '{kind}:{written}' ends in the operation '{operation}', but {taken_by} takes KIND:KEY with no operation, and no intent declares a scope by that name. Operations are declared on `intent publish` and `conflicts check` (MCP: publish_intent and check_conflicts).{suggestion}",
        kind = scope.kind,
        written = scope.key,
        operation = operation.as_str(),
    )
}

/// Advisory notes for scope keys that end with an operation, such as
/// `file:src/app.rs:modify`. Publish accepts such a key, because it is the
/// declaration that makes a name real, so a mistaken one would otherwise be
/// stored silently: it never meets `file:src/app.rs`, and the ChangeSet scope
/// check then reports the path as drift and the key as unmet. A warning, never
/// a rejection or a rewrite; see [`Scope::trailing_operation`] for what counts.
fn operation_in_key_warnings<'a>(scopes: impl IntoIterator<Item = &'a Scope>) -> Vec<String> {
    scopes
        .into_iter()
        .filter_map(|scope| {
            let (key, operation) = scope.trailing_operation()?;
            Some(format!(
                "scope `{kind}:{written}` ends with an operation, which is read as part of the key, so it never meets `{kind}:{key}`; declare `{kind}:{key}` with the operation `{operation}` in its own field (on the CLI, `{kind}:{key}={operation}`)",
                kind = scope.kind,
                written = scope.key.trim(),
                operation = operation.as_str(),
            ))
        })
        .collect()
}

/// Store a new intent with its scopes, graph nodes and publication event.
///
/// The publishing agent's `HEAD` goes into `metadata.base_commit` unless
/// the caller already put a value there, so a client that knows its true
/// base, such as a branch's fork point, can state it instead.
fn insert_intent(
    tx: &Transaction<'_>,
    agent: &Agent,
    task_id: &str,
    intent_id: String,
    request: PublishIntentRequest,
    base_commit: Option<String>,
    now: &str,
) -> Result<Intent> {
    let mut metadata = request.metadata;
    if let (Some(fields), Some(commit)) = (metadata.as_object_mut(), base_commit) {
        fields
            .entry(BASE_COMMIT_METADATA_KEY)
            .or_insert(Value::String(commit));
    }
    let intent = Intent {
        id: intent_id,
        agent_id: agent.id.clone(),
        task_id: task_id.to_string(),
        task: request.task.trim().to_string(),
        summary: request.summary.trim().to_string(),
        rationale: request.rationale,
        scopes: request.scopes,
        depends_on: request.depends_on,
        metadata,
        status: "INTENT".to_string(),
        created_at: now.to_string(),
        updated_at: now.to_string(),
        open_conflicts: None,
        warnings: Vec::new(),
    };
    tx.execute(
        "INSERT INTO intents(id, agent_id, task_id, summary, rationale, scopes_json,
         depends_on_json, metadata_json, status, created_at, updated_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            intent.id,
            intent.agent_id,
            intent.task_id,
            intent.summary,
            intent.rationale,
            to_json(&intent.scopes)?,
            to_json(&intent.depends_on)?,
            to_json(&intent.metadata)?,
            intent.status,
            intent.created_at,
            intent.updated_at,
        ],
    )?;
    for claim in &intent.scopes {
        tx.execute(
            "INSERT INTO intent_scopes(intent_id, scope_kind, scope_key, canonical_scope,
                                       precise_scope, operation, operation_inferred)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                intent.id,
                claim.scope.kind,
                claim.scope.key,
                claim.scope.canonical(),
                claim.scope.precise(),
                claim.operation.as_str(),
                claim.inferred,
            ],
        )?;
    }

    let agent_node = Store::upsert_node(tx, "Agent", &agent.id, &agent.name, &json!({}))?;
    let task_node = Store::upsert_node(
        tx,
        "Task",
        task_id,
        &intent.task,
        &json!({ "task": intent.task }),
    )?;
    let intent_node = Store::upsert_node(
        tx,
        "Intent",
        &intent.id,
        &intent.summary,
        &serde_json::to_value(&intent)?,
    )?;
    Store::link_nodes(tx, &agent_node, &task_node, "WORKS_ON", &json!({}))?;
    Store::link_nodes(tx, &task_node, &intent_node, "HAS_INTENT", &json!({}))?;
    for dependency in &intent.depends_on {
        let dependency_node = Store::upsert_node(
            tx,
            "Dependency",
            dependency,
            dependency,
            &json!({ "target": dependency }),
        )?;
        Store::link_nodes(tx, &intent_node, &dependency_node, "DEPENDS_ON", &json!({}))?;
    }

    Store::append_event(
        tx,
        "intent.published",
        "Intent",
        &intent.id,
        Some(&agent.id),
        &serde_json::to_value(&intent)?,
    )?;
    Ok(intent)
}

/// Where an intent records the commit it was planned against.
const BASE_COMMIT_METADATA_KEY: &str = "base_commit";

/// Each `depends_on` entry trimmed, keeping the first of any repeats.
fn normalize_dependencies(depends_on: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    depends_on
        .into_iter()
        .map(|dependency| dependency.trim().to_string())
        .filter(|dependency| seen.insert(dependency.clone()))
        .collect()
}

/// Refuse a `depends_on` naming an intent that does not exist, naming every
/// unknown id at once, and return a warning for each one that is DISCARDED.
///
/// A missing id used to be stored without a word, so an intent could depend
/// on work nobody had published, a typo or a package name, and the graph and
/// `query_work` reported a dependency that could never be met. A DISCARDED one
/// did exist and may still explain the plan, so it is kept, but the work it
/// stood for will not land.
fn dependency_warnings(conn: &Connection, depends_on: &[String]) -> Result<Vec<String>> {
    let mut unknown = Vec::new();
    let mut warnings = Vec::new();
    for dependency in depends_on {
        let status: Option<String> = conn
            .query_row(
                "SELECT status FROM intents WHERE id = ?1",
                [dependency],
                |row| row.get(0),
            )
            .optional()?;
        match status.as_deref() {
            None if dependency.is_empty() => unknown.push("\"\"".to_string()),
            None => unknown.push(dependency.clone()),
            Some("DISCARDED") => warnings.push(format!(
                "depends_on names {dependency}, which is DISCARDED: the work it stood for will not land, so nothing waiting on it will arrive; drop it from depends_on unless you are taking that work on yourself"
            )),
            Some(_) => {}
        }
    }
    if !unknown.is_empty() {
        bail!(
            "INVALID_INPUT: depends_on must name intents that exist, and no intent has the id {}; it takes intent ids (int_...) from publish_intent or query_work, not package or task names",
            unknown.join(", ")
        );
    }
    Ok(warnings)
}

/// The agent's active intent on this task that this publish repeats, if any.
///
/// A repeat has the same summary, the same scopes with the same operations,
/// each declared or inferred as before, and the same `depends_on`, which is
/// what a retry sends. Rationale and
/// metadata are not compared: a retry may word its reasons differently, and
/// metadata carries this server's own `base_commit`. A `depends_on` naming the
/// repeated intent itself is refused, because that intent cannot depend on
/// itself. Any other difference makes it new work.
fn repeated_intent(
    conn: &Connection,
    agent_id: &str,
    task_id: &str,
    request: &PublishIntentRequest,
) -> Result<Option<Intent>> {
    // Whether each operation was declared or inferred is part of the request:
    // republishing a plan with `=replace` written out is new evidence, not a
    // retry. Matching it to the earlier inferred intent kept that intent's
    // inferred operation, so a collision the agent had now declared stayed
    // below HIGH and could be accepted.
    let scope_set = |scopes: &[ScopeClaim]| {
        scopes
            .iter()
            .map(|claim| {
                (
                    claim.scope.precise(),
                    claim.operation.as_str(),
                    claim.inferred,
                )
            })
            .collect::<BTreeSet<_>>()
    };
    let summary = request.summary.trim();
    let scopes = scope_set(&request.scopes);
    let depends_on = request.depends_on.iter().collect::<BTreeSet<_>>();
    let mut statement = conn.prepare(
        "SELECT id FROM intents WHERE agent_id = ?1 AND task_id = ?2 AND summary = ?3
         AND status NOT IN ('ACCEPTED', 'COMMITTED', 'DISCARDED')
         ORDER BY created_at, id",
    )?;
    let ids = statement
        .query_map(params![agent_id, task_id, summary], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for id in ids {
        let existing = intent_by_id(conn, &id)?;
        if scope_set(&existing.scopes) != scopes {
            continue;
        }
        if depends_on.contains(&existing.id) {
            bail!(
                "INVALID_INPUT: depends_on names {id}, which is this same intent: this agent already published it on this task with the same summary and scopes, and an intent cannot depend on itself. Publish again without it to get {id} back, or change the summary or the scopes if this is separate work"
            );
        }
        if existing.depends_on.iter().collect::<BTreeSet<_>>() == depends_on {
            return Ok(Some(existing));
        }
    }
    Ok(None)
}

/// Whether an intent belongs to this agent and this task.
fn same_agent_and_task(
    conn: &Connection,
    intent_id: &str,
    agent_id: &str,
    task_id: &str,
) -> Result<bool> {
    let (owner, task): (String, String) = conn.query_row(
        "SELECT agent_id, task_id FROM intents WHERE id = ?1",
        [intent_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(owner == agent_id && task == task_id)
}

/// What an agent is told in place of a finding against its own other intent
/// on the same task.
fn same_task_warning(earlier: &Intent) -> String {
    format!(
        "this agent already published {id} on task '{task}' ({status}): \"{summary}\", and this intent overlaps it. Two overlapping intents of one agent on one task are one plan published twice, so no conflict was recorded between them. If this intent replaces {id}, discard {id} with discard_work; if not, discard this one",
        id = earlier.id,
        task = earlier.task,
        status = earlier.status,
        summary = earlier.summary,
    )
}

/// How far the owning agent's worktree has moved past an intent's base
/// commit, for `get_intent`.
///
/// Advisory, so every failure is silence: no base recorded, a base that is
/// not a commit id, an owner without a worktree, or a commit Git cannot read.
/// Finished work is skipped, because a plan that already landed or was
/// dropped has no base left to go stale.
fn base_drift(intent: &Intent, agent: &Agent) -> Option<BaseDrift> {
    if TERMINAL_INTENT_STATES.contains(&intent.status.as_str()) {
        return None;
    }
    let recorded = intent
        .metadata
        .get(BASE_COMMIT_METADATA_KEY)?
        .as_str()?
        .trim();
    // Only an object id, so a value a client put there can never reach Git as
    // an option or a revision expression.
    if !(4..=64).contains(&recorded.len()) || !recorded.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let worktree = PathBuf::from(agent.worktree.as_deref()?);
    let base_commit = git::verify_ref(&worktree, recorded).ok()?;
    let head = git::verify_ref(&worktree, "HEAD").ok()?;
    let paths = intent
        .scopes
        .iter()
        .filter(|claim| claim.scope.kind == "file")
        .map(|claim| claim.scope.key.as_str())
        .collect::<Vec<_>>();
    let moved = head != base_commit;
    let (commits_since_base, commits_touching_scopes) = if moved {
        let since = git::count_commits_since(&worktree, &base_commit, &head, &[]).ok()?;
        let touching = if paths.is_empty() {
            None
        } else {
            Some(git::count_commits_since(&worktree, &base_commit, &head, &paths).ok()?)
        };
        (since, touching)
    } else {
        (0, (!paths.is_empty()).then_some(0))
    };
    Some(BaseDrift {
        base_commit,
        head,
        moved,
        commits_since_base,
        commits_touching_scopes,
    })
}

/// Build the caller-facing view of one related intent.
///
/// Everything here is either stored fact or a comparison of two declared
/// operations. Nothing in this view interprets what the overlap means: that
/// is the calling agent's job, recorded through `record_assessment`.
fn related_work_view(
    conn: &Connection,
    candidate: &IntentCandidate,
    overlap: Vec<ScopeOverlapView>,
    detected: &[Conflict],
    owner_stopped_since: Option<String>,
    waiting_on_human: Option<WaitingOnHuman>,
) -> Result<RelatedWork> {
    let intent = intent_by_id(conn, &candidate.id)?;
    let agent = agent_by_id(conn, &intent.agent_id)?;
    let asserted = overlap.iter().any(|view| view.asserted);
    let why_surfaced = if asserted {
        None
    } else if detected
        .iter()
        .any(|conflict| conflict.kind == "duplicate_work")
    {
        Some("similar wording, which may indicate the same work twice".to_string())
    } else if overlap.is_empty() {
        Some("related to your intent".to_string())
    } else {
        Some(
            "a related semantic scope, or an operation inferred from prose rather than declared"
                .to_string(),
        )
    };
    Ok(RelatedWork {
        intent_id: intent.id,
        agent_id: agent.id,
        agent: agent.name,
        task: intent.task,
        summary: intent.summary,
        status: intent.status,
        overlap,
        why_surfaced,
        asserted,
        owner_stopped_since,
        waiting_on_human,
    })
}

/// Explicit minimal-data boundary for cloud agent registration.
///
/// A local worktree path is useful local evidence but can disclose usernames,
/// repository layout, and host details, so it never enters the envelope.
fn cloud_register_agent_request(agent: &Agent) -> RegisterAgentRequest {
    RegisterAgentRequest {
        agent_id: Some(agent.id.clone()),
        name: agent.name.clone(),
        model: agent.model.clone(),
        capabilities: agent.capabilities.clone(),
        worktree: None,
    }
}

/// Explicit minimal-data boundary for cloud intent publication.
///
/// Free-form rationale and metadata can contain prompts, chain-of-thought,
/// secrets, environment details, source/diffs, or full command output. They
/// remain in the local attempted record; the coordinator receives only stable
/// identities and structured coordination facts needed for shared planning.
fn cloud_publish_intent_request(intent: &Intent) -> PublishIntentRequest {
    PublishIntentRequest {
        intent_id: Some(intent.id.clone()),
        task_id: Some(intent.task_id.clone()),
        agent_id: intent.agent_id.clone(),
        task: intent.task.clone(),
        summary: intent.summary.clone(),
        rationale: None,
        scopes: intent.scopes.clone(),
        depends_on: intent.depends_on.clone(),
        metadata: json!({}),
    }
}

fn canonical_path(path: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Refuse a validation directory that is not the root of its worktree.
///
/// A fingerprint describes the whole worktree, so it is the same from any
/// directory inside it, while a command's behaviour is not: a root check run
/// inside a nested package can pass where the root fails, and the pass would be
/// recorded against the unchanged fingerprint. Compared canonically, so a
/// symlinked or relative spelling of the same directory is still the root.
fn ensure_validation_root(requested: &std::path::Path, root: &std::path::Path) -> Result<()> {
    if canonical_path(requested) != canonical_path(root) {
        bail!(
            "INVALID_INPUT: validation must run at a worktree root, not inside one; {} is inside {}",
            requested.display(),
            root.display()
        );
    }
    Ok(())
}

/// The post-condition on a recorded integration: whether the lines the
/// accepted ChangeSet added are still in `commit`.
///
/// The lines are measured from the ChangeSet's recorded diff base, the same
/// base its `diff_hash` covers. It never fails: a ChangeSet that records no
/// base, or a Git failure, comes back as `skipped` with the reason, because
/// this check only informs and must not stand between the caller and the
/// record.
fn added_lines_check(
    worktree: &Path,
    changeset: &ChangeSet,
    accepted_commit: &str,
    commit: &str,
) -> AddedLinesCheck {
    let skipped = |base: Option<String>, reason: String| AddedLinesCheck {
        base,
        skipped: Some(reason),
        ..AddedLinesCheck::default()
    };
    let git = &changeset.provenance["git"];
    // The recorded base is the base of the published candidate. Acceptance
    // pins that same commit, so this holds; if it ever did not, the recorded
    // diff would describe some other commit.
    if let Some(candidate) = git["candidate"].as_str() {
        if candidate != accepted_commit {
            return skipped(
                None,
                format!(
                    "the ChangeSet's recorded diff is for {candidate}, not the accepted commit {accepted_commit}"
                ),
            );
        }
    }
    let base = match changeset.base_ref.as_deref() {
        Some(base) => base.to_string(),
        None => match git["base_resolution"].as_str() {
            Some("root_commit") => match git::empty_tree_id(worktree) {
                Ok(tree) => tree,
                Err(error) => {
                    return skipped(
                        None,
                        format!("the empty tree could not be named: {error:#}"),
                    );
                }
            },
            resolution => {
                return skipped(
                    None,
                    format!(
                        "the ChangeSet records no diff base (base_resolution {}), so the lines it added are not known",
                        resolution.unwrap_or("absent")
                    ),
                );
            }
        },
    };
    match git::added_line_survival(worktree, &base, accepted_commit, commit) {
        Ok(survival) => AddedLinesCheck {
            base: Some(base),
            files_checked: survival.files_checked,
            dropped: survival
                .dropped
                .into_iter()
                .map(|file| DroppedLines {
                    path: file.path,
                    lines_added: file.lines_added,
                    lines_missing: file.lines_missing,
                    absent: file.absent,
                })
                .collect(),
            not_compared: survival.not_compared,
            skipped: None,
        },
        Err(error) => skipped(Some(base), format!("the check could not run: {error:#}")),
    }
}

/// The `dropped_lines` warning for a recorded integration, when the check
/// found any.
fn dropped_lines_warning(check: &AddedLinesCheck, commit: &str) -> Option<String> {
    const SHOWN: usize = 10;
    if check.dropped.is_empty() {
        return None;
    }
    let missing: usize = check.dropped.iter().map(|file| file.lines_missing).sum();
    let added: usize = check.dropped.iter().map(|file| file.lines_added).sum();
    let mut files = check
        .dropped
        .iter()
        .take(SHOWN)
        .map(|file| {
            if file.absent {
                format!(
                    "{} ({} of {} missing; the file is absent)",
                    file.path, file.lines_missing, file.lines_added
                )
            } else {
                format!(
                    "{} ({} of {} missing)",
                    file.path, file.lines_missing, file.lines_added
                )
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    if check.dropped.len() > SHOWN {
        files.push_str(&format!(", and {} more", check.dropped.len() - SHOWN));
    }
    Some(format!(
        "dropped_lines: integration commit {commit} seems to lack {missing} of the {added} line(s) this ChangeSet added to {count} file(s): {files}. The integration is recorded and nothing else changed: this is advisory, a hint from counting lines. Lines can change for good reasons between acceptance and integration, such as a later edit, a rename or a reformat, so read those files before treating it as lost work. Whitespace-only differences and blank lines do not count. provenance.integration.added_lines has the detail.",
        count = check.dropped.len(),
    ))
}

/// The `intent_trailer_mismatch` warning, when the integration commit carries
/// `Foremerge-Intent` trailers and none names the intent being recorded.
fn intent_trailer_warning(trailers: &[String], intent_id: &str, commit: &str) -> Option<String> {
    if trailers.is_empty() || trailers.iter().any(|value| value == intent_id) {
        return None;
    }
    Some(format!(
        "intent_trailer_mismatch: integration commit {commit} carries {key}: {named}, and this ChangeSet's intent is {intent_id}. The integration is recorded: the trailer is provenance, not attestation, since anyone writing a commit message can add one, and a commit that lands several intents' work may name only some of them. Check that {commit} is the commit this work landed in rather than a later one that merely contains it.",
        key = hooks::TRAILER_KEY,
        named = trailers.join(", "),
    ))
}

/// Refuse a ledger bound to another repository, reading it without writing to
/// it. Unlike opening it, this also works on a ledger this build would first
/// have to migrate, which is what `setup` meets during an upgrade.
pub(crate) fn ensure_ledger_repository(
    database: &std::path::Path,
    common_dir: &std::path::Path,
) -> Result<()> {
    let store = Store::open_existing_read_only(database)?;
    let conn = store.lock()?;
    ensure_repository_matches(&conn, common_dir)
}

fn ensure_repository_matches(conn: &Connection, common_dir: &std::path::Path) -> Result<()> {
    let expected: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'repository_common_dir'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(expected) = expected {
        if canonical_path(std::path::Path::new(&expected)) != canonical_path(common_dir) {
            bail!(
                "INVALID_INPUT: worktree belongs to a different Git repository than this coordination store"
            );
        }
    }
    Ok(())
}

/// Refuse to filter on a status that nothing can have.
fn ensure_known_status(status: &str, known: &[&str], what: &str) -> Result<()> {
    if !known.iter().any(|name| name.eq_ignore_ascii_case(status)) {
        bail!(
            "INVALID_INPUT: '{status}' is not {what} status; use one of {}",
            known.join(", ")
        );
    }
    Ok(())
}

/// Where to check that a commit holds landed work: the first of `recorded`
/// that is still a worktree of this repository, else the repository itself.
///
/// Work usually lands from another checkout, and its own worktree is often
/// removed straight after, so the check cannot need that worktree. It needs
/// only commits, which every worktree shares. What is lost with the worktree
/// is what a name like `HEAD` meant there: read anywhere else it would name
/// some other checkout's commit, so it is refused. `None` when there is no
/// worktree and the store is bound to no repository.
fn directory_to_check_landing_in(
    conn: &Connection,
    recorded: &[Option<String>],
    git_ref: &str,
) -> Result<Option<PathBuf>> {
    for worktree in recorded.iter().flatten().map(PathBuf::from) {
        let Ok(repo) = git::discover(&worktree) else {
            continue;
        };
        // A removed worktree's path can be reused, by a plain directory inside
        // another checkout or by another repository.
        if canonical_path(&repo.root) == canonical_path(&worktree)
            && ensure_repository_matches(conn, &repo.common_dir).is_ok()
        {
            return Ok(Some(worktree));
        }
    }
    let bound: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'repository_common_dir'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(common_dir) = bound.map(PathBuf::from) else {
        return Ok(None);
    };
    if !common_dir.is_dir() {
        bail!(
            "INVALID_INPUT: the Git repository this coordination store is bound to is no longer at {}, so a landed commit cannot be checked",
            common_dir.display()
        );
    }
    if git::is_worktree_relative(git_ref) {
        bail!(
            "INVALID_INPUT: '{git_ref}' means a different commit in each worktree, and this work has no worktree to read it in (none was registered, or it was removed). Name the branch, tag or commit the work landed in"
        );
    }
    Ok(Some(git::directory_for_commits(&common_dir)))
}

/// Refuse to call work landed while only branches that hold unmerged work hold
/// the commit. `next` says what the caller should do instead.
///
/// Returns those branches when `allow_own_branch` let it through, for the
/// record.
fn require_landed(
    worktree: &Path,
    commit: &str,
    own: &[String],
    unmerged: &[String],
    allow_own_branch: bool,
    next: &str,
) -> Result<Option<String>> {
    match git::commit_reach(worktree, commit, own, unmerged)? {
        git::CommitReach::Unmerged(branches) if allow_own_branch => Ok(Some(branches.join(", "))),
        git::CommitReach::Unmerged(branches) => bail!(
            "NOT_LANDED: commit {commit} is only on {}, which hold{} work that is not merged, so it has not landed. {next}. If it was already merged on a server, run `git fetch` first",
            branches
                .iter()
                .map(|branch| format!("'{branch}'"))
                .collect::<Vec<_>>()
                .join(", "),
            if branches.len() == 1 { "s" } else { "" },
        ),
        git::CommitReach::Unreachable => bail!(
            "NOT_LANDED: no branch or tag holds commit {commit}, so it has not landed anywhere. {next}. If it was already merged on a server, run `git fetch` first"
        ),
        git::CommitReach::Landed => Ok(None),
    }
}

/// Where other open work is being done: the branches its current ChangeSets
/// were published from, the branches its agents registered on, and the
/// worktrees of those agents, whose checked-out branch is read later with
/// [`work_branches`]. A commit only on such branches is in somebody's
/// unmerged work, not landed.
fn open_work_locations(
    conn: &Connection,
    except_intent: &str,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut statement = conn.prepare(
        "SELECT json_extract(c.provenance_json, '$.git.branch') FROM changesets c
         JOIN intents i ON i.id = c.intent_id
         WHERE c.status <> 'SUPERSEDED' AND i.status NOT IN ('COMMITTED', 'DISCARDED')
         AND i.id <> ?1
         UNION SELECT a.git_branch FROM intents i JOIN agents a ON a.id = i.agent_id
         WHERE i.status NOT IN ('COMMITTED', 'DISCARDED') AND i.id <> ?1",
    )?;
    let branches = statement
        .query_map([except_intent], |row| row.get::<_, Option<String>>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    let mut statement = conn.prepare(
        "SELECT DISTINCT a.worktree FROM intents i JOIN agents a ON a.id = i.agent_id
         WHERE i.status NOT IN ('COMMITTED', 'DISCARDED') AND i.id <> ?1
         AND a.worktree IS NOT NULL",
    )?;
    let worktrees = statement
        .query_map([except_intent], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((branches, worktrees))
}

/// The branches from [`open_work_locations`], with each worktree's current
/// branch added. Runs Git, so it is called without the store lock.
fn work_branches((mut branches, worktrees): (Vec<String>, Vec<String>)) -> Vec<String> {
    branches.extend(
        worktrees
            .into_iter()
            .filter_map(|worktree| git::discover(worktree).ok()?.branch),
    );
    branches.sort();
    branches.dedup();
    branches
}

fn bind_repository(tx: &Transaction<'_>, common_dir: &std::path::Path) -> Result<()> {
    ensure_repository_matches(tx, common_dir)?;
    tx.execute(
        "INSERT INTO meta(key, value) VALUES('repository_common_dir', ?1)
         ON CONFLICT(key) DO NOTHING",
        [canonical_path(common_dir).to_string_lossy().into_owned()],
    )?;
    Ok(())
}

/// Record that an agent just acted.
///
/// `last_seen_at` is documented on [`StatusAgent`] as the agent's last
/// Foremerge call. The status report lists agents by it, and adoption requires
/// the owning agent to be silent by it as well as the intent to be stopped.
/// Registration alone cannot maintain it: an agent that registered and then
/// worked for longer than [`AGENT_STALE_AFTER_SECONDS`] would otherwise read as
/// abandoned while it was busy. Only operations the agent itself performs
/// touch this; being named as the recipient of someone else's message is not
/// evidence of life.
///
/// It does not bring the agent's stopped intents back: liveness is per intent
/// (see [`owner_stopped_since`]), so an intent comes back through activity on
/// it, in [`note_intent_activity`].
fn touch_agent(tx: &Transaction<'_>, agent_id: &str) -> Result<()> {
    tx.execute(
        "UPDATE agents SET last_seen_at = ?2 WHERE id = ?1",
        params![agent_id, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

/// An intent's current ChangeSet, as far as closing landed work cares: which
/// commit it offered and where that commit can be looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CurrentCandidate {
    changeset_id: String,
    /// The commit the ChangeSet named when it was published. A ChangeSet may
    /// be published by a symbolic ref such as `HEAD` or a branch, which can
    /// move afterwards, so this is the commit resolved at publication. `None`
    /// when it was published before the repository had a commit.
    git_ref: Option<String>,
    worktree: Option<String>,
    /// The branch the ChangeSet was published from. `None` on a detached HEAD.
    branch: Option<String>,
    /// Whether the published snapshot held uncommitted changes, in which case
    /// no commit represents what was published.
    dirty: bool,
}

/// Where closed work went, verified before the closing transaction opens.
struct LandedWork {
    commit: String,
    candidate: Option<CurrentCandidate>,
    /// How the landed commit was shown to hold the candidate, when there is
    /// one: the same evidence `record_commit` keeps.
    integration: Option<IntegrationEvidence>,
}

/// The one ChangeSet of an intent that has not been superseded, whether or not
/// it names a commit.
fn current_candidate(conn: &Connection, intent_id: &str) -> Result<Option<CurrentCandidate>> {
    Ok(conn
        .query_row(
            "SELECT id, git_ref, worktree, provenance_json FROM changesets
             WHERE intent_id = ?1 AND status <> 'SUPERSEDED'",
            [intent_id],
            |row| {
                let stored_ref: Option<String> = row.get(1)?;
                let provenance: String = row.get(3)?;
                let git = serde_json::from_str::<Value>(&provenance)
                    .ok()
                    .and_then(|value| value.get("git").cloned())
                    .unwrap_or(Value::Null);
                Ok(CurrentCandidate {
                    changeset_id: row.get(0)?,
                    git_ref: git["candidate"].as_str().map(str::to_string).or(stored_ref),
                    worktree: row.get(2)?,
                    branch: git["branch"].as_str().map(str::to_string),
                    dirty: git["dirty"].as_bool().unwrap_or(false),
                })
            },
        )
        .optional()?)
}

/// The states an intent can be left in by an owner that stopped without
/// closing it: the ones `work adopt` accepts.
const ADOPTABLE_INTENT_STATES: &[&str] = &["INTENT", "CLAIMED", "IN_PROGRESS", "PROVISIONAL"];

/// The longest a validation command may run. It must stay below the
/// stopped-work threshold, because a run refreshes its intent's activity only
/// when it starts.
const VALIDATION_TIMEOUT_MAX_SECONDS: u64 = 3600;
const _: () = assert!((VALIDATION_TIMEOUT_MAX_SECONDS as i64) < AGENT_STALE_AFTER_SECONDS);

/// The states an owner can mark as finished work waiting on a person: work
/// exists, and it has not been accepted. ACCEPTED counts as waiting without a
/// mark.
const WAITABLE_INTENT_STATES: &[&str] = &["IN_PROGRESS", "PROVISIONAL", "VALIDATED"];

/// When an intent was last active, if it is stopped work; `None` while
/// somebody is doing it.
///
/// Stopped means: an adoptable state, not waiting on a human, no live claim,
/// and nothing has happened on the intent itself for
/// [`AGENT_STALE_AFTER_SECONDS`]. Liveness is measured per intent, from
/// `updated_at` (see [`Intent::updated_at`]), not from its agent's last call:
/// an agent busy elsewhere does not keep an untouched intent live, and a check
/// running on an intent keeps it live although its agent is quiet.
///
/// A session that ends without closing its intent leaves it in exactly this
/// condition for good, and comparing every later intent against it is how a
/// ledger fills with conflicts between agents that finished long ago.
/// [`Foremerge::adopt_intent`] applies this test and also requires the owning
/// agent itself to have fallen silent.
fn owner_stopped_since(conn: &Connection, intent_id: &str) -> Result<Option<String>> {
    let (status, last_active): (String, String) = conn.query_row(
        "SELECT status, updated_at FROM intents WHERE id = ?1",
        [intent_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if !ADOPTABLE_INTENT_STATES.contains(&status.as_str()) {
        return Ok(None);
    }
    if !is_stale(&last_active) {
        return Ok(None);
    }
    if waiting_on_human(conn, intent_id)?.is_some() {
        return Ok(None);
    }
    let live: i64 = conn.query_row(
        "SELECT COUNT(*) FROM claims
         WHERE intent_id = ?1 AND status = 'ACTIVE' AND lease_expires_at > ?2",
        params![intent_id, Utc::now().to_rfc3339()],
        |row| row.get(0),
    )?;
    Ok((live == 0).then_some(last_active))
}

/// Record that something just happened on an intent.
///
/// Called by every operation that counts as activity on one intent: a claim
/// or a lease renewal, an assessment, a ChangeSet, a validation run, a waiting
/// mark. If the intent was stopped until now, findings skipped against it in
/// the meantime are recorded here, once: later activity finds it live and
/// records nothing. Must run before the operation's own writes, which would
/// otherwise make the intent look live already.
fn note_intent_activity(tx: &Transaction<'_>, intent_id: &str, agent_id: &str) -> Result<()> {
    let was_stopped = owner_stopped_since(tx, intent_id)?.is_some();
    tx.execute(
        "UPDATE intents SET updated_at = ?2 WHERE id = ?1",
        params![intent_id, Utc::now().to_rfc3339()],
    )?;
    refresh_intent_node(tx, intent_id)?;
    if was_stopped {
        record_missed_findings(tx, intent_id, agent_id)?;
    }
    Ok(())
}

/// Whole seconds from an RFC 3339 time to now, never negative. A time that
/// will not parse reads as no wait at all.
fn seconds_since(at: &str) -> i64 {
    DateTime::parse_from_rfc3339(at)
        .map(|at| Utc::now().signed_duration_since(at).num_seconds().max(0))
        .unwrap_or(0)
}

/// The view of accepted work, which waits on a person without being marked.
fn accepted_waiting(changeset_id: String, accepted_at: String) -> WaitingOnHuman {
    WaitingOnHuman {
        source: WaitingSource::Accepted,
        waited_seconds: seconds_since(&accepted_at),
        reason: format!(
            "ChangeSet {changeset_id} was accepted; its landing commit has not been recorded yet (record_commit)"
        ),
        since: accepted_at,
        changeset_id: Some(changeset_id),
    }
}

/// The view of work its owner marked as waiting, from the `intent.waiting`
/// event that marked it.
fn marked_waiting(
    payload: &str,
    marked_at: String,
    changeset_id: Option<String>,
) -> WaitingOnHuman {
    let reason = serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|payload| payload["reason"].as_str().map(str::to_string))
        .unwrap_or_default();
    WaitingOnHuman {
        source: WaitingSource::Marked,
        waited_seconds: seconds_since(&marked_at),
        reason,
        since: marked_at,
        changeset_id,
    }
}

/// Whether an intent is finished work waiting on a person, and since when.
///
/// Derived, so it needs no lifecycle state of its own: an ACCEPTED intent is
/// waiting until its landing commit is recorded, and an intent in
/// [`WAITABLE_INTENT_STATES`] is waiting when its latest `intent.waiting` or
/// `intent.resumed` event is `intent.waiting`. Committing or discarding the
/// intent leaves both sets of states, which ends the wait.
pub(crate) fn waiting_on_human(
    conn: &Connection,
    intent_id: &str,
) -> Result<Option<WaitingOnHuman>> {
    let status: String = conn.query_row(
        "SELECT status FROM intents WHERE id = ?1",
        [intent_id],
        |row| row.get(0),
    )?;
    let current: Option<(String, String, String)> = conn
        .query_row(
            "SELECT id, status, updated_at FROM changesets
             WHERE intent_id = ?1 AND status <> 'SUPERSEDED'",
            [intent_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if status == "ACCEPTED" {
        return Ok(current
            .filter(|(_, changeset_status, _)| changeset_status == "ACCEPTED")
            .map(|(id, _, accepted_at)| accepted_waiting(id, accepted_at)));
    }
    if !WAITABLE_INTENT_STATES.contains(&status.as_str()) {
        return Ok(None);
    }
    let latest: Option<(String, String, String)> = conn
        .query_row(
            "SELECT event_type, payload_json, created_at FROM events
             WHERE entity_type = 'Intent' AND entity_id = ?1
             AND event_type IN ('intent.waiting', 'intent.resumed')
             ORDER BY seq DESC LIMIT 1",
            [intent_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(latest
        .filter(|(event_type, _, _)| event_type == "intent.waiting")
        .map(|(_, payload, marked_at)| {
            marked_waiting(&payload, marked_at, current.map(|(id, _, _)| id))
        }))
}

/// [`waiting_on_human`] for every intent at once, for the status report.
fn waiting_on_human_by_intent(conn: &Connection) -> Result<HashMap<String, WaitingOnHuman>> {
    let mut waiting = HashMap::new();
    let mut statement = conn.prepare(
        "SELECT c.intent_id, c.id, c.updated_at FROM changesets c
         JOIN intents i ON i.id = c.intent_id
         WHERE i.status = 'ACCEPTED' AND c.status = 'ACCEPTED'",
    )?;
    let accepted = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for (intent_id, changeset_id, accepted_at) in accepted {
        waiting.insert(intent_id, accepted_waiting(changeset_id, accepted_at));
    }
    let mut statement =
        conn.prepare("SELECT intent_id, id FROM changesets WHERE status <> 'SUPERSEDED'")?;
    let current: HashMap<String, String> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    drop(statement);
    // Oldest first, so the latest mark or resumption for each intent wins.
    let mut statement = conn.prepare(
        "SELECT e.entity_id, e.event_type, e.payload_json, e.created_at FROM events e
         JOIN intents i ON i.id = e.entity_id
         WHERE e.entity_type = 'Intent'
         AND e.event_type IN ('intent.waiting', 'intent.resumed')
         AND i.status IN ('IN_PROGRESS', 'PROVISIONAL', 'VALIDATED')
         ORDER BY e.seq",
    )?;
    let marks = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut latest: HashMap<String, (String, String, String)> = HashMap::new();
    for (intent_id, event_type, payload, at) in marks {
        latest.insert(intent_id, (event_type, payload, at));
    }
    for (intent_id, (event_type, payload, marked_at)) in latest {
        if event_type == "intent.waiting" {
            let changeset_id = current.get(&intent_id).cloned();
            waiting.insert(intent_id, marked_waiting(&payload, marked_at, changeset_id));
        }
    }
    Ok(waiting)
}

/// Whether a finding is recorded although the other intent's owner has
/// stopped.
///
/// HIGH findings gate acceptance, so they are always recorded: an owner that
/// was merely heads-down must not find that another agent landed over its work
/// because a lease lapsed. Everything below HIGH is advisory, and an advisory
/// against work nobody is doing is the noise that buries a real one. Those are
/// recorded if the work comes back, by [`record_missed_findings`].
fn records_against_stopped_work(finding: &Conflict) -> bool {
    finding.severity == "HIGH"
}

/// Record the findings between one intent and the live work around it that are
/// not on record yet.
///
/// Called when stopped work becomes live again, through activity on it (see
/// [`note_intent_activity`]) or an adoption. Each pair is compared in the direction publication would have
/// used, later intent against earlier, so a finding lands on the same conflict
/// identity either way. Pairs already on record are left alone, settled or
/// not: this fills gaps and never reopens a decision or appends a redetection.
fn record_missed_findings(tx: &Transaction<'_>, intent_id: &str, agent_id: &str) -> Result<()> {
    let intent = intent_by_id(tx, intent_id)?;
    let returning = IntentCandidate {
        id: intent.id.clone(),
        summary: intent.summary.clone(),
        scopes: intent.scopes.clone(),
    };
    for candidate in active_candidates(tx, Some(intent_id))? {
        // publish_intent records nothing between one agent's own intents on
        // one task, so there is no gap here to fill either.
        if same_agent_and_task(tx, &candidate.id, &intent.agent_id, &intent.task_id)? {
            continue;
        }
        let candidate_created_at: String = tx.query_row(
            "SELECT created_at FROM intents WHERE id = ?1",
            [&candidate.id],
            |row| row.get(0),
        )?;
        let candidate_is_later = (candidate_created_at.as_str(), candidate.id.as_str())
            > (intent.created_at.as_str(), intent.id.as_str());
        let (source, target) = if candidate_is_later {
            (&candidate, &returning)
        } else {
            (&returning, &candidate)
        };
        let detected = conflict::detect_pair(source, target);
        if detected.is_empty() {
            continue;
        }
        let other_stopped = owner_stopped_since(tx, &candidate.id)?.is_some();
        for mut finding in detected {
            if other_stopped && !records_against_stopped_work(&finding) {
                continue;
            }
            finding.source_intent_id = Some(source.id.clone());
            if conflict_is_recorded(tx, &finding)? {
                continue;
            }
            persist_conflict(tx, &finding, Some(agent_id))?;
        }
    }
    Ok(())
}

/// Whether a conflict with this finding's identity exists, in either
/// direction and in any status.
fn conflict_is_recorded(conn: &Connection, finding: &Conflict) -> Result<bool> {
    let scope_identity = finding
        .scope
        .as_ref()
        .map(Scope::precise)
        .unwrap_or_else(|| "<none>".to_string());
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM conflicts
         WHERE kind = ?3 AND scope_identity = ?4
         AND ((source_intent_id = ?1 AND target_intent_id = ?2)
           OR (source_intent_id = ?2 AND target_intent_id = ?1)))",
        params![
            finding.source_intent_id,
            finding.target_intent_id,
            finding.kind,
            scope_identity
        ],
        |row| row.get(0),
    )?)
}

/// Whether an agent has been silent long enough to be treated as gone.
///
/// One definition, shared by the `status` report and by [`Foremerge::adopt_intent`],
/// so a handover can never be granted on weaker evidence than the report shows.
/// A timestamp that will not parse reads as *not* stale: refusing a handover on
/// a damaged row costs an operator a message, while granting one takes an
/// agent's work away.
pub(crate) fn is_stale(last_seen_at: &str) -> bool {
    DateTime::parse_from_rfc3339(last_seen_at)
        .map(|seen| {
            Utc::now().signed_duration_since(seen).num_seconds() > AGENT_STALE_AFTER_SECONDS
        })
        .unwrap_or(false)
}

/// The handover that took an intent away from one agent, read from its
/// `intent.adopted` event.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Adoption {
    intent_id: String,
    adopted_by: String,
    at: String,
    reason: String,
}

impl Adoption {
    /// One sentence addressed to the previous owner: who took the work, when,
    /// and the reason the adopter recorded.
    fn sentence(&self) -> String {
        format!(
            "Intent {} was adopted from you by {} at {}, with the reason \"{}\".",
            self.intent_id, self.adopted_by, self.at, self.reason
        )
    }
}

/// The most recent adoption that took `intent_id` from `agent_id`, if one did.
///
/// The event log is the only record of a handover: the intent row names only
/// the current owner. A payload that does not parse is skipped rather than
/// failing the refusal it would have explained.
fn adoption_from(conn: &Connection, intent_id: &str, agent_id: &str) -> Result<Option<Adoption>> {
    let mut statement = conn.prepare(
        "SELECT payload_json, created_at FROM events
         WHERE entity_type = 'Intent' AND entity_id = ?1 AND event_type = 'intent.adopted'
         ORDER BY seq DESC",
    )?;
    let rows = statement
        .query_map([intent_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (payload, at) in rows {
        let Ok(payload) = serde_json::from_str::<Value>(&payload) else {
            continue;
        };
        if payload["previous_agent_id"].as_str() != Some(agent_id) {
            continue;
        }
        return Ok(Some(Adoption {
            intent_id: intent_id.to_string(),
            adopted_by: payload["adopted_by_agent_id"]
                .as_str()
                .unwrap_or("another agent")
                .to_string(),
            at,
            reason: payload["reason"].as_str().unwrap_or_default().to_string(),
        }));
    }
    Ok(None)
}

/// The refusal for a write on an intent the caller does not own.
///
/// After an adoption, the previous owner's next write lands here. A bare
/// ownership error reads to it as a fault, and the claim refusal used to
/// suggest adopting the intent, which to the previous owner says "adopt your
/// own work back". When the caller lost this intent to an adoption, the
/// refusal names the adoption and the agent that owns the work now; otherwise
/// it is `FORBIDDEN: {otherwise}`, or `FORBIDDEN: {rule}` when no other text is
/// given.
fn ownership_refusal(
    conn: &Connection,
    intent: &Intent,
    caller: &str,
    rule: &str,
    otherwise: Option<String>,
) -> Result<anyhow::Error> {
    let Some(adoption) = adoption_from(conn, &intent.id, caller)? else {
        return Ok(anyhow::anyhow!(
            "FORBIDDEN: {}",
            otherwise.as_deref().unwrap_or(rule)
        ));
    };
    let since = if adoption.adopted_by == intent.agent_id {
        String::new()
    } else {
        format!(" It has since passed to {}.", intent.agent_id)
    };
    Ok(anyhow::anyhow!(
        "FORBIDDEN: {rule}, and this one is no longer yours. {}{since} If you were still working on it, coordinate with {} (coordinate_with_agent) before doing more; for other work, publish a new intent.",
        adoption.sentence(),
        intent.agent_id
    ))
}

fn agent_by_id(conn: &Connection, id: &str) -> Result<Agent> {
    conn.query_row(
        "SELECT id, name, model, capabilities_json, worktree, git_branch, git_head, status,
         registered_at FROM agents WHERE id = ?1",
        [id],
        |row| {
            let capabilities: String = row.get(3)?;
            Ok(Agent {
                id: row.get(0)?,
                name: row.get(1)?,
                model: row.get(2)?,
                capabilities: from_json(capabilities)?,
                worktree: row.get(4)?,
                git_branch: row.get(5)?,
                git_head: row.get(6)?,
                status: row.get(7)?,
                registered_at: row.get(8)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| anyhow::anyhow!("NOT_FOUND: agent {id}"))
}

fn intent_by_id(conn: &Connection, id: &str) -> Result<Intent> {
    conn.query_row(
        "SELECT i.id, i.agent_id, i.task_id, t.title, i.summary, i.rationale,
         i.scopes_json, i.depends_on_json, i.metadata_json, i.status, i.created_at, i.updated_at
         FROM intents i JOIN tasks t ON t.id = i.task_id WHERE i.id = ?1",
        [id],
        |row| {
            let scopes: String = row.get(6)?;
            let dependencies: String = row.get(7)?;
            Ok(Intent {
                id: row.get(0)?,
                agent_id: row.get(1)?,
                task_id: row.get(2)?,
                task: row.get(3)?,
                summary: row.get(4)?,
                rationale: row.get(5)?,
                scopes: from_json(scopes)?,
                depends_on: from_json(dependencies)?,
                metadata: from_json(row.get::<_, String>(8)?)?,
                status: row.get(9)?,
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
                open_conflicts: None,
                warnings: Vec::new(),
            })
        },
    )
    .optional()?
    .ok_or_else(|| anyhow::anyhow!("NOT_FOUND: intent {id}"))
}

/// The full read view of one intent, read through a connection the caller
/// already holds.
fn intent_detail(conn: &Connection, intent_id: &str) -> Result<IntentDetail> {
    let intent = intent_by_id(conn, intent_id)?;
    let agent = agent_by_id(conn, &intent.agent_id)?;
    let open_conflicts = open_conflicts_for_intent(conn, intent_id)?;
    Ok(IntentDetail {
        waiting_on_human: waiting_on_human(conn, intent_id)?,
        owner_stopped_since: owner_stopped_since(conn, intent_id)?,
        intent,
        agent,
        open_conflicts,
        // Needs Git, so callers holding the store lock leave it out;
        // `show_intent` fills it in after releasing the lock.
        base: None,
        assessments: latest_per_pair(assessments_where(conn, "intent_id", intent_id)?),
        assessed_by: latest_per_pair(assessments_where(conn, "related_intent_id", intent_id)?),
    })
}

fn claims_for_intent(conn: &Connection, intent_id: &str) -> Result<Vec<Claim>> {
    let mut statement = conn.prepare(
        "SELECT id, agent_id, intent_id, scope_kind, scope_key, status, reason,
         lease_expires_at, created_at FROM claims WHERE intent_id = ?1 ORDER BY created_at",
    )?;
    let mut claims = statement
        .query_map([intent_id], |row| {
            Ok(Claim {
                id: row.get(0)?,
                agent_id: row.get(1)?,
                intent_id: row.get(2)?,
                scope: Scope::new(row.get::<_, String>(3)?, row.get::<_, String>(4)?),
                status: row.get(5)?,
                reason: row.get(6)?,
                lease_expires_at: row.get(7)?,
                created_at: row.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let now = Utc::now().to_rfc3339();
    for claim in &mut claims {
        if claim.status == "ACTIVE" && claim.lease_expires_at <= now {
            claim.status = "EXPIRED".to_string();
        }
    }
    Ok(claims)
}

fn changeset_by_id(conn: &Connection, id: &str) -> Result<ChangeSet> {
    conn.query_row(
        "SELECT id, agent_id, task_id, intent_id, summary, files_json, symbols_json,
         contracts_json, dependencies_json, tests_json, decisions_json, provenance_json,
         base_ref, git_ref, accepted_commit, integration_commit, supersedes_changeset_id,
         fingerprint, status, acceptance_verification, acceptance_reason, created_at, updated_at
         FROM changesets WHERE id = ?1",
        [id],
        |row| {
            Ok(ChangeSet {
                id: row.get(0)?,
                agent_id: row.get(1)?,
                task_id: row.get(2)?,
                intent_id: row.get(3)?,
                summary: row.get(4)?,
                files: from_json(row.get::<_, String>(5)?)?,
                symbols: from_json(row.get::<_, String>(6)?)?,
                contracts: from_json(row.get::<_, String>(7)?)?,
                dependencies: from_json(row.get::<_, String>(8)?)?,
                tests: from_json(row.get::<_, String>(9)?)?,
                decisions: from_json(row.get::<_, String>(10)?)?,
                provenance: from_json(row.get::<_, String>(11)?)?,
                base_ref: row.get(12)?,
                git_ref: row.get(13)?,
                accepted_commit: row.get(14)?,
                integration_commit: row.get(15)?,
                supersedes_changeset_id: row.get(16)?,
                fingerprint: row.get(17)?,
                status: row.get(18)?,
                acceptance_verification: row.get(19)?,
                acceptance_reason: row.get(20)?,
                created_at: row.get(21)?,
                updated_at: row.get(22)?,
                open_conflicts: None,
                warnings: Vec::new(),
            })
        },
    )
    .optional()?
    .ok_or_else(|| anyhow::anyhow!("NOT_FOUND: changeset {id}"))
}

/// The paths a ChangeSet changed, for its advisory [`ScopeCheck`]: the
/// candidate's committed diff against the base `diff_hash` measures, plus the
/// worktree's uncommitted changes, which the fingerprint also covers.
///
/// `snapshot.changed_files` alone is not enough. It holds only uncommitted
/// changes, so a ChangeSet published from a clean worktree, as acceptance
/// requires, would look empty. An `Err` carries the reason the committed part
/// is unknown; it never fails the publish.
fn scope_check_changed_files(
    worktree: &Path,
    candidate: Option<&str>,
    base_ref: Option<&str>,
    base_resolution: &str,
    uncommitted: &[String],
) -> std::result::Result<Vec<String>, String> {
    let committed = match (candidate, base_resolution, base_ref) {
        // No commits yet: everything is in the worktree.
        (None, _, _) => Ok(Vec::new()),
        (Some(commit), "root_commit", _) => git::empty_tree_id(worktree)
            .and_then(|empty_tree| git::changed_paths(worktree, &empty_tree, commit))
            .map_err(|error| format!("the root commit's changed paths could not be listed: {error:#}")),
        (Some(commit), _, Some(base)) => git::changed_paths(worktree, base, commit)
            .map_err(|error| format!("the paths changed between {base} and {commit} could not be listed: {error:#}")),
        (Some(_), "shallow_boundary", None) => Err(
            "the candidate's parent lies outside this shallow clone, so its committed changes are unknown; pass base_ref with a fetched base to have them compared"
                .to_string(),
        ),
        (Some(_), resolution, None) => Err(format!(
            "the candidate has no diff base (base_resolution {resolution}), so its committed changes are unknown"
        )),
    }?;
    let mut paths: BTreeSet<String> = committed.into_iter().collect();
    paths.extend(uncommitted.iter().cloned());
    Ok(paths.into_iter().collect())
}

fn conflict_party_agents(conn: &Connection, conflict: &Conflict) -> Result<Vec<String>> {
    let mut parties = Vec::new();
    if let Some(source_intent_id) = conflict.source_intent_id.as_deref() {
        parties.push(intent_by_id(conn, source_intent_id)?.agent_id);
    }
    let target = intent_by_id(conn, &conflict.target_intent_id)?.agent_id;
    if !parties.contains(&target) {
        parties.push(target);
    }
    Ok(parties)
}

fn conflict_by_id(conn: &Connection, id: &str) -> Result<Conflict> {
    conn.query_row(
        "SELECT id, kind, severity, score, source_intent_id, target_intent_id, scope_json,
         explanation, suggestion, evidence_json, status, detected_at FROM conflicts WHERE id = ?1",
        [id],
        |row| {
            Ok(Conflict {
                id: row.get(0)?,
                kind: row.get(1)?,
                severity: row.get(2)?,
                score: row.get(3)?,
                source_intent_id: row.get(4)?,
                target_intent_id: row.get(5)?,
                scope: from_json(row.get::<_, String>(6)?)?,
                explanation: row.get(7)?,
                suggestion: row.get(8)?,
                evidence: from_json(row.get::<_, String>(9)?)?,
                status: row.get(10)?,
                detected_at: row.get(11)?,
                previously_settled: false,
            })
        },
    )
    .optional()?
    .ok_or_else(|| anyhow::anyhow!("NOT_FOUND: conflict {id}"))
}

fn conflict_lifecycle_facts(
    conn: &Connection,
    conflict_id: &str,
) -> Result<ConflictLifecycleFacts> {
    let stored = conn
        .query_row(
            "SELECT conflict.source_intent_id, conflict.target_intent_id, conflict.status,
                    source.agent_id, target.agent_id
             FROM conflicts conflict
             LEFT JOIN intents source ON source.id = conflict.source_intent_id
             LEFT JOIN intents target ON target.id = conflict.target_intent_id
             WHERE conflict.id = ?1",
            [conflict_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| anyhow::anyhow!("NOT_FOUND: conflict {conflict_id}"))?;
    if stored.0.is_some() != stored.3.is_some() {
        bail!(
            "CORRUPT_STORE: conflict {conflict_id} has inconsistent source intent lifecycle facts"
        );
    }
    let target_agent_id = stored.4.ok_or_else(|| {
        anyhow::anyhow!(
            "CORRUPT_STORE: conflict {conflict_id} references missing target intent {}",
            stored.1
        )
    })?;
    Ok(ConflictLifecycleFacts {
        conflict_id: conflict_id.to_string(),
        source_intent_id: stored.0,
        target_intent_id: stored.1,
        source_agent_id: stored.3,
        target_agent_id,
        status: conflict_lifecycle_status(&stored.2).with_context(|| {
            format!("CORRUPT_STORE: conflict {conflict_id} has unsupported lifecycle state")
        })?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CloudConflictRoute {
    tenant_id: String,
    project_id: String,
    cloud_conflict_id: String,
}

fn cloud_conflict_route(
    conn: &Connection,
    local_conflict_id: &str,
) -> Result<Option<CloudConflictRoute>> {
    conn.query_row(
        "SELECT tenant_id, project_id, cloud_conflict_id
         FROM cloud_conflict_aliases WHERE local_conflict_id = ?1",
        [local_conflict_id],
        |row| {
            Ok(CloudConflictRoute {
                tenant_id: row.get(0)?,
                project_id: row.get(1)?,
                cloud_conflict_id: row.get(2)?,
            })
        },
    )
    .optional()
    .context("load cloud conflict route")
}

fn cloud_conflict_lifecycle_facts(
    conn: &Connection,
    local_conflict_id: &str,
    cloud_conflict_id: &str,
) -> Result<ConflictLifecycleFacts> {
    let mut facts = conflict_lifecycle_facts(conn, local_conflict_id)?;
    if facts.source_intent_id.is_none() || facts.source_agent_id.is_none() {
        bail!(
            "CORRUPT_STORE: cloud-authoritative conflict {local_conflict_id} has no canonical source endpoint"
        );
    }
    facts.conflict_id = cloud_conflict_id.to_string();
    Ok(facts)
}

fn enqueue_cloud_conflict_command(
    tx: &Transaction<'_>,
    route: &CloudConflictRoute,
    command: CloudCommand,
) -> Result<cloud::CloudEnqueueOutcome> {
    let enqueued = cloud::enqueue_linked_command_tx(
        tx,
        CloudEnqueueRequest {
            command,
            correlation_id: None,
            causation_id: None,
        },
    )?
    .ok_or_else(|| {
        anyhow::anyhow!(
            "CLOUD_LINK_REQUIRED: cloud-authoritative conflict {} cannot be mutated without its active linked project",
            route.cloud_conflict_id
        )
    })?;
    if enqueued.tenant_id != route.tenant_id || enqueued.project_id != route.project_id {
        bail!(
            "CLOUD_LINK_CHANGED: cloud-authoritative conflict {} belongs to tenant/project {}/{}, but the active link targets {}/{}",
            route.cloud_conflict_id,
            route.tenant_id,
            route.project_id,
            enqueued.tenant_id,
            enqueued.project_id
        );
    }
    Ok(enqueued)
}

fn cloud_coordination_message_facts<'a>(
    conn: &Connection,
    route: &CloudConflictRoute,
    message_ids: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<LinkedCoordinationMessageFact>> {
    let message_ids = message_ids.into_iter().collect::<BTreeSet<_>>();
    let mut facts = Vec::with_capacity(message_ids.len());
    for message_id in message_ids {
        let stored: Option<(String, String)> = conn
            .query_row(
                "SELECT cloud_conflict_id, canonical_json
                 FROM cloud_conflict_lifecycle_entities
                 WHERE tenant_id = ?1 AND project_id = ?2
                   AND entity_type = 'COORDINATION_MESSAGE' AND entity_id = ?3",
                params![route.tenant_id, route.project_id, message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((stored_conflict_id, canonical_json)) = stored else {
            continue;
        };
        let message: CoordinationMessage = serde_json::from_str(&canonical_json)
            .context("CORRUPT_STORE: cloud coordination message is invalid")?;
        let canonical_conflict_id = message.conflict_id.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "CORRUPT_STORE: cloud coordination message {} has no conflict",
                message.id
            )
        })?;
        if message.id != message_id
            || canonical_conflict_id != stored_conflict_id
            || message.changeset_id.is_some()
            || message.status != "UNREAD"
        {
            bail!(
                "CORRUPT_STORE: cloud coordination message {message_id} disagrees with its canonical lifecycle index"
            );
        }
        facts.push(LinkedCoordinationMessageFact {
            message_id: message.id,
            conflict_id: canonical_conflict_id,
            author_agent_id: message.from_agent_id,
            recipient_agent_id: message.to_agent_id,
        });
    }
    Ok(facts)
}

fn cloud_resolution_approval_facts<'a>(
    conn: &Connection,
    route: &CloudConflictRoute,
    approval_ids: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<ConflictResolutionApprovalFact>> {
    let approval_ids = approval_ids.into_iter().collect::<BTreeSet<_>>();
    let mut facts = Vec::with_capacity(approval_ids.len());
    for approval_id in approval_ids {
        let stored: Option<(String, String)> = conn
            .query_row(
                "SELECT cloud_conflict_id, canonical_json
                 FROM cloud_conflict_lifecycle_entities
                 WHERE tenant_id = ?1 AND project_id = ?2
                   AND entity_type = 'RESOLUTION_APPROVAL' AND entity_id = ?3",
                params![route.tenant_id, route.project_id, approval_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((stored_conflict_id, canonical_json)) = stored else {
            continue;
        };
        let approval: ConflictResolutionApproval = serde_json::from_str(&canonical_json)
            .context("CORRUPT_STORE: cloud resolution approval is invalid")?;
        validate_stored_conflict_resolution_approval(&approval)?;
        if approval.approval_id != approval_id || approval.conflict_id != stored_conflict_id {
            bail!(
                "CORRUPT_STORE: cloud resolution approval {approval_id} disagrees with its canonical lifecycle index"
            );
        }
        facts.push(ConflictResolutionApprovalFact {
            approval_id: approval.approval_id,
            conflict_id: approval.conflict_id,
            approver_agent_id: approval.approver_agent_id,
            proposal_digest: approval.proposal_digest,
        });
    }
    Ok(facts)
}

fn conflict_resolution_approval_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<ConflictResolutionApproval> {
    Ok(ConflictResolutionApproval {
        approval_id: row.get(0)?,
        conflict_id: row.get(1)?,
        approver_agent_id: row.get(2)?,
        resolution: row.get(3)?,
        rationale: row.get(4)?,
        proposal_digest: row.get(5)?,
        approved_at: row.get(6)?,
    })
}

fn validate_stored_conflict_resolution_approval(
    approval: &ConflictResolutionApproval,
) -> Result<()> {
    if approval.resolution.trim() != approval.resolution
        || approval.rationale.trim() != approval.rationale
        || approval.resolution.contains('\r')
        || approval.rationale.contains('\r')
    {
        bail!(
            "CORRUPT_STORE: approval {} proposal terms are not normalized",
            approval.approval_id
        );
    }
    let expected = conflict_resolution_proposal_digest(
        &approval.conflict_id,
        &approval.resolution,
        &approval.rationale,
    )
    .map_err(|error| {
        anyhow::anyhow!(
            "CORRUPT_STORE: approval {} contains invalid normalized proposal terms ({})",
            approval.approval_id,
            error.message()
        )
    })?;
    if expected != approval.proposal_digest {
        bail!(
            "CORRUPT_STORE: approval {} proposal digest does not match its stored terms",
            approval.approval_id
        );
    }
    Ok(())
}

fn conflict_lifecycle_status(status: &str) -> Result<ConflictLifecycleStatus> {
    match status {
        "OPEN" => Ok(ConflictLifecycleStatus::Open),
        "COORDINATING" => Ok(ConflictLifecycleStatus::Coordinating),
        "RESOLVED" => Ok(ConflictLifecycleStatus::Resolved),
        "DISMISSED" => Ok(ConflictLifecycleStatus::Dismissed),
        "OVERRIDDEN" => Ok(ConflictLifecycleStatus::Overridden),
        _ => bail!("unsupported conflict status {status}"),
    }
}

fn conflict_lifecycle_status_str(status: ConflictLifecycleStatus) -> &'static str {
    match status {
        ConflictLifecycleStatus::Open => "OPEN",
        ConflictLifecycleStatus::Coordinating => "COORDINATING",
        ConflictLifecycleStatus::Resolved => "RESOLVED",
        ConflictLifecycleStatus::Dismissed => "DISMISSED",
        ConflictLifecycleStatus::Overridden => "OVERRIDDEN",
    }
}

fn require_local_conflict_plan<T>(
    decision: ConflictLifecyclePlan<T>,
    facts: &ConflictLifecycleFacts,
) -> Result<T> {
    match decision {
        ConflictLifecyclePlan::Apply { plan } => Ok(plan),
        ConflictLifecyclePlan::NoOp { .. } => bail!(
            "INVALID_TRANSITION: conflict is already {}",
            conflict_lifecycle_status_str(facts.status)
        ),
    }
}

fn local_conflict_plan_error(error: crate::engine::ConflictLifecyclePlanError) -> anyhow::Error {
    if error.kind() == crate::engine::ConflictLifecyclePlanErrorKind::InvalidCanonicalFacts {
        anyhow::anyhow!("CORRUPT_STORE: {}", error.message())
    } else {
        anyhow::Error::new(error)
    }
}

fn apply_local_conflict_transition(
    tx: &Transaction<'_>,
    conflict_id: &str,
    transition: ConflictStatusTransition,
) -> Result<()> {
    if transition.from == transition.to {
        return Ok(());
    }
    let changed = tx.execute(
        "UPDATE conflicts SET status = ?2 WHERE id = ?1 AND status = ?3",
        params![
            conflict_id,
            conflict_lifecycle_status_str(transition.to),
            conflict_lifecycle_status_str(transition.from),
        ],
    )?;
    if changed != 1 {
        bail!(
            "STATE_RACE: conflict {conflict_id} is no longer {}",
            conflict_lifecycle_status_str(transition.from)
        );
    }
    refresh_conflict_node(tx, conflict_id)?;
    Ok(())
}

/// Check the messages and approvals cited when resolving a local conflict,
/// and return them for the decision's provenance. They are evidence only:
/// a message must be linked to this conflict, and an approval must approve
/// these exact terms for this conflict, but neither is required and neither
/// changes who may resolve.
fn local_resolution_evidence(
    conn: &Connection,
    conflict_id: &str,
    request: &ResolveConflictRequest,
    coordination_message_ids: Vec<String>,
    approval_ids: Vec<String>,
) -> Result<Option<serde_json::Map<String, Value>>> {
    if coordination_message_ids.is_empty() && approval_ids.is_empty() {
        return Ok(None);
    }
    if coordination_message_ids.len() > MAX_COORDINATION_MESSAGE_IDS {
        bail!("INVALID_INPUT: cite at most {MAX_COORDINATION_MESSAGE_IDS} coordination messages");
    }
    if approval_ids.len() > 1 {
        bail!("INVALID_INPUT: cite at most one approval");
    }
    for message_id in &coordination_message_ids {
        let linked: Option<Option<String>> = conn
            .query_row(
                "SELECT conflict_id FROM coordination_messages WHERE id = ?1",
                [message_id],
                |row| row.get(0),
            )
            .optional()?;
        match linked {
            None => bail!("NOT_FOUND: coordination message {message_id}"),
            Some(linked) if linked.as_deref() != Some(conflict_id) => bail!(
                "INVALID_INPUT: coordination message {message_id} is not linked to conflict {conflict_id}"
            ),
            Some(_) => {}
        }
    }
    if let Some(approval_id) = approval_ids.first() {
        let expected = conflict_resolution_proposal_digest(
            conflict_id,
            &request.resolution,
            &request.rationale,
        )
        .map_err(|error| anyhow::anyhow!("INVALID_INPUT: {}", error.message()))?;
        let approved: Option<(String, String)> = conn
            .query_row(
                "SELECT conflict_id, proposal_digest FROM conflict_resolution_approvals
                 WHERE approval_id = ?1",
                [approval_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match approved {
            None => bail!("NOT_FOUND: approval {approval_id}"),
            Some((approved_conflict, _)) if approved_conflict != conflict_id => {
                bail!("INVALID_INPUT: approval {approval_id} is for another conflict")
            }
            Some((_, digest)) if digest != expected => bail!(
                "APPROVAL_MISMATCH: approval {approval_id} approves different terms; resolve with the resolution and rationale it approved"
            ),
            Some(_) => {}
        }
    }
    let mut evidence = serde_json::Map::new();
    if !coordination_message_ids.is_empty() {
        evidence.insert(
            "coordination_message_ids".to_string(),
            json!(coordination_message_ids),
        );
    }
    if !approval_ids.is_empty() {
        evidence.insert("approval_ids".to_string(), json!(approval_ids));
    }
    Ok(Some(evidence))
}

/// The Foremerge Cloud project an intent is shared through, if any: the
/// project it was projected from, or the one this machine published it to.
fn intent_cloud_project(conn: &Connection, intent_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT project_id FROM cloud_projection_entities
             WHERE entity_type = 'Intent' AND entity_id = ?1
             UNION ALL
             SELECT project_id FROM cloud_outbox
             WHERE json_extract(envelope_json, '$.correlation_id') = ?1
               AND state <> 'FAILED'
             LIMIT 1",
            [intent_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Whether an intent is shared through Foremerge Cloud.
fn intent_shared_through_cloud(conn: &Connection, intent_id: &str) -> Result<bool> {
    Ok(intent_cloud_project(conn, intent_id)?.is_some())
}

/// Refuse a local write to a conflict between two Cloud-shared intents while
/// Cloud's copy of that conflict has not arrived.
///
/// Both sides detect such a conflict. Written locally first, a message would
/// never reach the other machine, and a local status would no longer match
/// the copy Cloud sends, which sync then cannot reconcile. Once the copy has
/// arrived the conflict is Cloud-authoritative and these writes go through
/// Cloud.
fn ensure_not_awaiting_cloud_conflict(conn: &Connection, conflict: &Conflict) -> Result<()> {
    let Some(source) = conflict.source_intent_id.as_deref() else {
        return Ok(());
    };
    // Claims are not published to Cloud, so Cloud never detects a claim
    // overlap. Nor does it receive ChangeSets or their code, so it never finds
    // a changed dependency. Such a conflict stays local.
    if conflict.kind == "overlapping_claim"
        || conflict.kind == crate::engine::dependency::CHANGED_DEPENDENCY
    {
        return Ok(());
    }
    if cloud_conflict_route(conn, &conflict.id)?.is_some() {
        return Ok(());
    }
    // Only one coordinator can produce the conflict: both intents must be
    // shared through the same Cloud project.
    let source_project = intent_cloud_project(conn, source)?;
    if source_project.is_some()
        && source_project == intent_cloud_project(conn, &conflict.target_intent_id)?
    {
        bail!(
            "CLOUD_SYNC_PENDING: conflict {} is between intents shared through Foremerge Cloud, and Cloud's copy of it has not arrived yet; run foremerge cloud sync, then retry, so the other machine sees this",
            conflict.id
        );
    }
    Ok(())
}

fn ensure_conflict_lifecycle_locally_mutable(
    conn: &Connection,
    conflict_id: &str,
    action: &str,
) -> Result<()> {
    let projected: bool = conn.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM cloud_conflict_aliases WHERE local_conflict_id = ?1
         )",
        [conflict_id],
        |row| row.get(0),
    )?;
    if projected {
        bail!(
            "CLOUD_AUTHORITATIVE_CONFLICT: cannot {action} cloud-authoritative conflict {conflict_id} through the local-only library method; use the CLI, loopback API, or MCP linked lifecycle surface"
        );
    }
    Ok(())
}

fn message_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CoordinationMessage> {
    Ok(CoordinationMessage {
        id: row.get(0)?,
        from_agent_id: row.get(1)?,
        to_agent_id: row.get(2)?,
        message: row.get(3)?,
        conflict_id: row.get(4)?,
        changeset_id: row.get(5)?,
        status: row.get(6)?,
        created_at: row.get(7)?,
    })
}

fn id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

fn entity_id(requested: Option<String>, prefix: &str, label: &str) -> Result<String> {
    let Some(value) = requested else {
        return Ok(id(prefix));
    };
    let required_prefix = format!("{prefix}_");
    if value.len() <= required_prefix.len()
        || value.len() > 128
        || !value.starts_with(&required_prefix)
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        bail!(
            "INVALID_INPUT: {label} must start with '{required_prefix}' and contain 1-128 ASCII letters, digits, dots, underscores, or hyphens"
        );
    }
    Ok(value)
}

fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn to_json<T: serde::Serialize + ?Sized>(value: &T) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn from_json<T: DeserializeOwned>(value: String) -> rusqlite::Result<T> {
    serde_json::from_str(&value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            value.len(),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// What one run of a verification command produced.
struct CheckRun {
    passed: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    duration_ms: u128,
}

/// Run a verification command the way every Foremerge-executed check runs:
/// at `root`, in its own process group, keeping the last [`MAX_OUTPUT_BYTES`]
/// of each output stream, and killed together with its descendants when the
/// caller is cancelled or the timeout expires, which is clamped to between 1
/// second and [`VALIDATION_TIMEOUT_MAX_SECONDS`]. `without_env` names inherited
/// variables the command must not see. A command that cannot be started is a
/// failed run, not an error.
async fn run_check_command(
    argv: &[String],
    root: &Path,
    timeout_seconds: u64,
    without_env: &[&str],
) -> Result<CheckRun> {
    if argv.is_empty() || argv[0].trim().is_empty() {
        bail!("INVALID_INPUT: validation command must be a non-empty argv array");
    }
    let started = Instant::now();
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for name in without_env {
        command.env_remove(name);
    }
    #[cfg(unix)]
    command.process_group(0);
    let timeout = Duration::from_secs(timeout_seconds.clamp(1, VALIDATION_TIMEOUT_MAX_SECONDS));
    let (passed, exit_code, stdout, stderr) = match command.spawn() {
        Ok(mut child) => {
            #[cfg(unix)]
            let child_pid = child.id();
            #[cfg(any(unix, windows))]
            let mut process_guard = child.id().map(ValidationProcessGuard::new);
            let child_stdout = child
                .stdout
                .take()
                .ok_or_else(|| anyhow::anyhow!("capture validation stdout"))?;
            let child_stderr = child
                .stderr
                .take()
                .ok_or_else(|| anyhow::anyhow!("capture validation stderr"))?;
            let execution = async {
                let (stdout, stderr, status) = tokio::try_join!(
                    read_bounded_tail(child_stdout),
                    read_bounded_tail(child_stderr),
                    child.wait()
                )?;
                Ok::<_, std::io::Error>((stdout, stderr, status))
            };
            match tokio::time::timeout(timeout, execution).await {
                Ok(Ok((stdout, stderr, status))) => {
                    #[cfg(any(unix, windows))]
                    if let Some(guard) = process_guard.as_mut() {
                        guard.disarm();
                    }
                    (
                        status.success(),
                        status.code(),
                        String::from_utf8_lossy(&stdout).into_owned(),
                        String::from_utf8_lossy(&stderr).into_owned(),
                    )
                }
                Ok(Err(error)) => (
                    false,
                    None,
                    String::new(),
                    format!("failed while running: {error}"),
                ),
                Err(_) => {
                    #[cfg(unix)]
                    if let Some(pid) = child_pid {
                        let _ = Command::new("/bin/kill")
                            .args(["-KILL", "--", &format!("-{pid}")])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .await;
                    }
                    #[cfg(windows)]
                    if let Some(pid) = child.id() {
                        let _ = Command::new("taskkill")
                            .args(["/PID", &pid.to_string(), "/T", "/F"])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .await;
                    }
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    #[cfg(any(unix, windows))]
                    if let Some(guard) = process_guard.as_mut() {
                        guard.disarm();
                    }
                    (
                        false,
                        None,
                        String::new(),
                        format!("timed out after {} seconds", timeout.as_secs()),
                    )
                }
            }
        }
        Err(error) => (
            false,
            None,
            String::new(),
            format!("failed to run: {error}"),
        ),
    };
    Ok(CheckRun {
        passed,
        exit_code,
        stdout,
        stderr,
        duration_ms: started.elapsed().as_millis(),
    })
}

async fn read_bounded_tail(mut input: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut tail = Vec::with_capacity(MAX_OUTPUT_BYTES);
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        let read = input.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        if read >= MAX_OUTPUT_BYTES {
            tail.clear();
            tail.extend_from_slice(&buffer[read - MAX_OUTPUT_BYTES..read]);
            continue;
        }
        let overflow = tail
            .len()
            .saturating_add(read)
            .saturating_sub(MAX_OUTPUT_BYTES);
        if overflow > 0 {
            tail.drain(..overflow);
        }
        tail.extend_from_slice(&buffer[..read]);
    }
    Ok(tail)
}

#[cfg(test)]
mod tests {
    fn conflict_fixture_with_store(
        store: Store,
        single_owner: bool,
    ) -> (Foremerge, Agent, Agent, Conflict) {
        let service = Foremerge::new(store);
        let register = |name: &str| {
            service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent
        };
        let first = register("lifecycle-first");
        let second = if single_owner {
            first.clone()
        } else {
            register("lifecycle-second")
        };
        let publish = |agent: &Agent, task: &str, operation: Operation| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: task.into(),
                    summary: format!("{operation:?} LifecycleService"),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(
                        Scope::new("symbol", "LifecycleService"),
                        operation,
                    )],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
        };
        publish(&first, "replace lifecycle service", Operation::Replace);
        let conflict = publish(&second, "extend lifecycle service", Operation::Extend)
            .conflicts
            .remove(0);
        (service, first, second, conflict)
    }

    fn conflict_fixture(single_owner: bool) -> (Foremerge, Agent, Agent, Conflict) {
        conflict_fixture_with_store(Store::in_memory().unwrap(), single_owner)
    }

    fn outsider(service: &Foremerge, name: &str) -> Agent {
        service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: name.into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent
    }

    fn resolve_locally(
        service: &Foremerge,
        conflict: &Conflict,
        agent: &Agent,
        messages: Vec<String>,
        approvals: Vec<String>,
        parties_only: bool,
    ) -> Result<Conflict> {
        match service.resolve_conflict_publish_through(
            &conflict.id,
            ResolveConflictRequest {
                agent_id: agent.id.clone(),
                resolution: "sequence".into(),
                rationale: "replacement lands first".into(),
            },
            messages,
            approvals,
            parties_only,
        )? {
            RoutedMutationAttempt::Local(resolved) => Ok(resolved),
            _ => panic!("a local conflict resolves locally"),
        }
    }

    fn conflict_status(service: &Foremerge, conflict: &Conflict) -> String {
        service
            .store
            .lock()
            .unwrap()
            .query_row(
                "SELECT status FROM conflicts WHERE id = ?1",
                [&conflict.id],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Citing a message is provenance. It must not change who may resolve a
    /// local conflict: before, a cited message sent a two-owner conflict down
    /// the Cloud planner, which then demanded an approval from a party and
    /// refused a human operator outright.
    #[test]
    fn citing_evidence_never_changes_who_may_resolve_a_local_conflict() {
        let (service, first, second, conflict) = conflict_fixture(false);
        let message = service
            .coordinate_with_agent(CoordinateRequest {
                from_agent_id: second.id.clone(),
                to_agent_id: first.id.clone(),
                message: "agreed: replacement first".into(),
                conflict_id: Some(conflict.id.clone()),
                changeset_id: None,
            })
            .unwrap();
        let resolved = resolve_locally(
            &service,
            &conflict,
            &second,
            vec![message.id.clone()],
            vec![],
            true,
        )
        .expect("a party resolves over MCP citing a message, with no approval");
        assert_eq!(resolved.status, "RESOLVED");
        let provenance: String = service
            .store
            .lock()
            .unwrap()
            .query_row(
                "SELECT provenance_json FROM decisions WHERE json_extract(provenance_json, '$.conflict_id') = ?1",
                [&conflict.id],
                |row| row.get(0),
            )
            .unwrap();
        let provenance: Value = serde_json::from_str(&provenance).unwrap();
        assert_eq!(provenance["coordination_message_ids"], json!([message.id]));

        // A trusted surface (CLI or HTTP) may resolve as any registered agent,
        // with evidence or without.
        let (service, first, _second, conflict) = conflict_fixture(false);
        let operator = outsider(&service, "operator");
        let message = service
            .coordinate_with_agent(CoordinateRequest {
                from_agent_id: operator.id.clone(),
                to_agent_id: first.id.clone(),
                message: "settling this as the operator".into(),
                conflict_id: Some(conflict.id.clone()),
                changeset_id: None,
            })
            .unwrap();
        assert_eq!(
            resolve_locally(
                &service,
                &conflict,
                &operator,
                vec![message.id],
                vec![],
                false
            )
            .expect("an operator resolves citing a message")
            .status,
            "RESOLVED"
        );

        // Over MCP a non-party is refused whatever it cites, and the refusal
        // changes nothing.
        let (service, first, _second, conflict) = conflict_fixture(false);
        let stranger = outsider(&service, "stranger");
        let message = service
            .coordinate_with_agent(CoordinateRequest {
                from_agent_id: stranger.id.clone(),
                to_agent_id: first.id.clone(),
                message: "I would like to settle this".into(),
                conflict_id: Some(conflict.id.clone()),
                changeset_id: None,
            })
            .unwrap();
        let refused = resolve_locally(
            &service,
            &conflict,
            &stranger,
            vec![message.id],
            vec![],
            true,
        )
        .unwrap_err();
        assert!(
            format!("{refused:#}").starts_with("FORBIDDEN:"),
            "{refused:#}"
        );
        assert_eq!(conflict_status(&service, &conflict), "COORDINATING");
    }

    /// Cited evidence must be real evidence for this resolution, and a bad
    /// citation is refused without settling anything.
    #[test]
    fn cited_evidence_must_belong_to_the_conflict_and_its_terms() {
        let (service, first, second, conflict) = conflict_fixture(false);
        let unlinked = service
            .coordinate_with_agent(CoordinateRequest {
                from_agent_id: second.id.clone(),
                to_agent_id: first.id.clone(),
                message: "not about the conflict".into(),
                conflict_id: None,
                changeset_id: None,
            })
            .unwrap();
        let refused = resolve_locally(
            &service,
            &conflict,
            &second,
            vec![unlinked.id],
            vec![],
            true,
        )
        .unwrap_err();
        assert!(
            format!("{refused:#}").starts_with("INVALID_INPUT:"),
            "{refused:#}"
        );
        let missing = resolve_locally(
            &service,
            &conflict,
            &second,
            vec![],
            vec!["apr_missing".into()],
            true,
        )
        .unwrap_err();
        assert!(
            format!("{missing:#}").starts_with("NOT_FOUND:"),
            "{missing:#}"
        );
        let other_terms = service
            .approve_conflict_resolution(
                &conflict.id,
                ResolveConflictRequest {
                    agent_id: first.id.clone(),
                    resolution: "split scopes".into(),
                    rationale: "different plan".into(),
                },
            )
            .unwrap();
        let mismatch = resolve_locally(
            &service,
            &conflict,
            &second,
            vec![],
            vec![other_terms.approval_id.clone()],
            true,
        )
        .unwrap_err();
        assert!(
            format!("{mismatch:#}").starts_with("APPROVAL_MISMATCH:"),
            "{mismatch:#}"
        );
        // Approving moved it to COORDINATING; no refused citation settled it.
        assert_eq!(conflict_status(&service, &conflict), "COORDINATING");

        let matching = service
            .approve_conflict_resolution(
                &conflict.id,
                ResolveConflictRequest {
                    agent_id: first.id.clone(),
                    resolution: "sequence".into(),
                    rationale: "replacement lands first".into(),
                },
            )
            .unwrap();
        assert_eq!(
            resolve_locally(
                &service,
                &conflict,
                &second,
                vec![],
                vec![matching.approval_id],
                true
            )
            .expect("a matching approval is accepted as evidence")
            .status,
            "RESOLVED"
        );
    }

    fn share_through_cloud(service: &Foremerge, intent_id: &str, project: &str) {
        let conn = service.store.lock().unwrap();
        let _guard = service.store.permit_cloud_projection_writes().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO cloud_replication_state(project_id, updated_at)
             VALUES(?1, '2026-12-11T00:00:00Z')",
            [project],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO cloud_projection_state(project_id, updated_at)
             VALUES(?1, '2026-12-11T00:00:00Z')",
            [project],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cloud_projection_entities(
               project_id, tenant_id, entity_type, entity_id, provenance,
               first_applied_seq, last_applied_seq, source_kind, canonical_json,
               first_applied_at, last_applied_at
             ) VALUES(?1, 'ten_test', 'Intent', ?2, 'LOCAL_RECONCILED',
                      1, 1, 'EVENT', '{}', '2026-12-11T00:00:00Z', '2026-12-11T00:00:00Z')",
            params![project, intent_id],
        )
        .unwrap();
    }

    /// Only a conflict one Cloud coordinator can produce is held for Cloud's
    /// copy: not one between intents of two Cloud projects, and not a claim
    /// overlap, since claims are not published to Cloud. Discarding work does
    /// not dismiss a conflict that is held.
    #[test]
    fn only_a_conflict_cloud_will_send_is_held_for_its_copy() {
        let (service, first, second, conflict) = conflict_fixture(false);
        share_through_cloud(
            &service,
            conflict.source_intent_id.as_deref().unwrap(),
            "prj_one",
        );
        share_through_cloud(&service, &conflict.target_intent_id, "prj_two");
        service
            .coordinate_with_agent(CoordinateRequest {
                from_agent_id: second.id.clone(),
                to_agent_id: first.id.clone(),
                message: "two projects".into(),
                conflict_id: Some(conflict.id.clone()),
                changeset_id: None,
            })
            .expect("intents of two Cloud projects meet only locally");

        let (service, _first, second, conflict) = conflict_fixture(false);
        share_through_cloud(
            &service,
            conflict.source_intent_id.as_deref().unwrap(),
            "prj_one",
        );
        share_through_cloud(&service, &conflict.target_intent_id, "prj_one");
        let mut claim_overlap = conflict.clone();
        claim_overlap.kind = "overlapping_claim".into();
        {
            let conn = service.store.lock().unwrap();
            ensure_not_awaiting_cloud_conflict(&conn, &claim_overlap)
                .expect("a claim overlap is never sent by Cloud");
            // Cloud never receives ChangeSets or their code, so it cannot
            // find a changed dependency either. Found in review.
            let mut from_code = conflict.clone();
            from_code.kind = crate::engine::dependency::CHANGED_DEPENDENCY.into();
            ensure_not_awaiting_cloud_conflict(&conn, &from_code)
                .expect("a changed_dependency finding is never sent by Cloud");
            let held = ensure_not_awaiting_cloud_conflict(&conn, &conflict).unwrap_err();
            assert!(
                format!("{held:#}").starts_with("CLOUD_SYNC_PENDING:"),
                "{held:#}"
            );
        }
        let target_owner: String = service
            .store
            .lock()
            .unwrap()
            .query_row(
                "SELECT agent_id FROM intents WHERE id = ?1",
                [&conflict.target_intent_id],
                |row| row.get(0),
            )
            .unwrap();
        let owned_by_second = if target_owner == second.id {
            conflict.target_intent_id.clone()
        } else {
            conflict.source_intent_id.clone().unwrap()
        };
        let refused = service
            .discard_work(&second.id, &owned_by_second, "dropping it")
            .unwrap_err();
        assert!(
            format!("{refused:#}").starts_with("CLOUD_SYNC_PENDING:"),
            "{refused:#}"
        );
        assert_eq!(conflict_status(&service, &conflict), "OPEN");
    }

    /// Cloud has no operation for handing an intent to another agent, so a
    /// Cloud-shared intent is not adopted locally.
    #[test]
    fn a_cloud_shared_intent_is_not_adopted_locally() {
        let (service, first, second, conflict) = conflict_fixture(false);
        let target_owner: String = service
            .store
            .lock()
            .unwrap()
            .query_row(
                "SELECT agent_id FROM intents WHERE id = ?1",
                [&conflict.target_intent_id],
                |row| row.get(0),
            )
            .unwrap();
        let adopter = if target_owner == first.id {
            &second
        } else {
            &first
        };
        share_through_cloud(&service, &conflict.target_intent_id, "prj_one");
        let refused = service
            .adopt_intent(
                &adopter.id,
                &conflict.target_intent_id,
                "its owner stopped",
                false,
            )
            .unwrap_err();
        assert!(
            format!("{refused:#}").starts_with("CLOUD_SHARED_INTENT:"),
            "{refused:#}"
        );
    }

    /// The public evidence method is a trusted-surface call on a local
    /// conflict: no approval is required and any registered agent may resolve.
    #[test]
    fn resolving_with_evidence_keeps_the_local_rules() {
        let (service, _first, second, conflict) = conflict_fixture(false);
        let resolved = service
            .resolve_conflict_with_evidence(
                &conflict.id,
                ResolveConflictRequest {
                    agent_id: second.id.clone(),
                    resolution: "sequence".into(),
                    rationale: "replacement lands first".into(),
                },
                vec![],
                vec![],
            )
            .expect("a party resolves a local two-owner conflict without approval");
        assert_eq!(resolved.status, "RESOLVED");
        let (service, _first, _second, conflict) = conflict_fixture(false);
        let operator = outsider(&service, "evidence-operator");
        assert_eq!(
            service
                .resolve_conflict_with_evidence(
                    &conflict.id,
                    ResolveConflictRequest {
                        agent_id: operator.id,
                        resolution: "sequence".into(),
                        rationale: "settled by the operator".into(),
                    },
                    vec![],
                    vec![],
                )
                .expect("a trusted caller resolves as any registered agent")
                .status,
            "RESOLVED"
        );
    }

    /// A local conflict keeps 1.0's messaging rules: any registered agent may
    /// send a message linked to it, as a reviewer or integrator joining the
    /// conversation does, and the first message moves it to COORDINATING.
    #[test]
    fn any_registered_agent_may_message_about_a_local_conflict() {
        let (service, first, _second, conflict) = conflict_fixture(false);
        let reviewer = outsider(&service, "reviewer");
        service
            .coordinate_with_agent(CoordinateRequest {
                from_agent_id: reviewer.id.clone(),
                to_agent_id: first.id.clone(),
                message: "both of these touch LifecycleService".into(),
                conflict_id: Some(conflict.id.clone()),
                changeset_id: None,
            })
            .expect("a non-party may message about a local conflict");
        assert_eq!(conflict_status(&service, &conflict), "COORDINATING");
    }

    /// The Cloud coordinator plans publications with the engine's
    /// planner while this service stores its own findings, and a conflict
    /// one side records and the other does not can never be reconciled. So
    /// the two must store the same conflicts, across the rules that decide
    /// which: accepted work is still compared, one agent's two intents on one
    /// task are one plan, and stopped work only gets a blocking finding.
    #[test]
    fn local_publication_stores_exactly_what_the_shared_planner_plans() {
        use crate::engine::{PublishIntentCandidateFact, PublishIntentSource, plan_publish_intent};
        let service = Foremerge::new(Store::in_memory().unwrap());
        let register = |name: &str| outsider(&service, name);
        let publish = |agent: &Agent, task: &str, operation: Operation, summary: &str| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: task.into(),
                    summary: summary.into(),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(
                        Scope::new("symbol", "ParityService"),
                        operation,
                    )],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
        };
        let publisher = register("parity-publisher");
        let accepted_owner = register("parity-accepted");
        let stopped_owner = register("parity-stopped");
        let live_owner = register("parity-live");
        let own_earlier = publish(
            &publisher,
            "parity task",
            Operation::Extend,
            "Extend ParityService",
        );
        let accepted = publish(
            &accepted_owner,
            "accepted",
            Operation::Extend,
            "Extend ParityService",
        );
        let stopped = publish(
            &stopped_owner,
            "stopped",
            Operation::Extend,
            "Extend ParityService",
        );
        let live = publish(
            &live_owner,
            "live",
            Operation::Modify,
            "Modify ParityService",
        );
        {
            let conn = service.store.lock().unwrap();
            conn.execute(
                "UPDATE intents SET status = 'ACCEPTED' WHERE id = ?1",
                [&accepted.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE intents SET status = 'IN_PROGRESS', updated_at = '2020-01-01T00:00:00+00:00' WHERE id = ?1",
                [&stopped.id],
            )
            .unwrap();
            assert!(owner_stopped_since(&conn, &stopped.id).unwrap().is_some());
        }

        // Plan from the ledger as it stands, then publish for real.
        let (planned, newest) = {
            let conn = service.store.lock().unwrap();
            let facts = [&own_earlier, &accepted, &stopped, &live]
                .into_iter()
                .map(|intent| {
                    let stored = intent_by_id(&conn, &intent.id).unwrap();
                    PublishIntentCandidateFact {
                        candidate: IntentCandidate {
                            id: stored.id.clone(),
                            summary: stored.summary.clone(),
                            scopes: stored.scopes.clone(),
                        },
                        status: stored.status.clone(),
                        agent_id: stored.agent_id.clone(),
                        task_id: stored.task_id.clone(),
                        owner_stopped: owner_stopped_since(&conn, &stored.id).unwrap().is_some(),
                    }
                })
                .collect::<Vec<_>>();
            (facts, own_earlier.task_id.clone())
        };
        let outcome = service
            .publish_intent(PublishIntentRequest {
                intent_id: Some("int_zz_parity_new".into()),
                task_id: None,
                agent_id: publisher.id.clone(),
                task: "parity task".into(),
                summary: "Replace ParityService".into(),
                rationale: None,
                scopes: vec![ScopeClaim::new(
                    Scope::new("symbol", "ParityService"),
                    Operation::Replace,
                )],
                depends_on: vec![],
                metadata: json!({}),
            })
            .unwrap();
        let plan = plan_publish_intent(
            &PublishIntentSource {
                candidate: IntentCandidate {
                    id: outcome.intent.id.clone(),
                    summary: outcome.intent.summary.clone(),
                    scopes: outcome.intent.scopes.clone(),
                },
                agent_id: publisher.id.clone(),
                task_id: newest,
            },
            &planned,
        );

        let mut stored = outcome
            .conflicts
            .iter()
            .map(plan_conflict_lifecycle_identity)
            .collect::<Vec<_>>();
        stored.sort();
        let mut expected = plan
            .conflicts
            .iter()
            .map(|planned| planned.identity.clone())
            .collect::<Vec<_>>();
        expected.sort();
        assert_eq!(stored, expected);
        assert_eq!(
            plan.same_plan_candidate_ids,
            std::slice::from_ref(&own_earlier.id)
        );
        let involved = |id: &str| {
            expected.iter().any(|identity| {
                identity.source_intent_id.as_deref() == Some(id) || identity.target_intent_id == id
            })
        };
        assert!(
            !involved(&own_earlier.id),
            "no conflict against the same plan"
        );
        assert!(involved(&accepted.id), "accepted work is still compared");
        assert!(involved(&live.id));
        assert!(
            outcome
                .conflicts
                .iter()
                .filter(|conflict| conflict.target_intent_id == stopped.id
                    || conflict.source_intent_id.as_deref() == Some(stopped.id.as_str()))
                .all(|conflict| conflict.severity == "HIGH"),
            "only a blocking finding is stored against stopped work"
        );
    }

    fn plan_conflict_lifecycle_identity(conflict: &Conflict) -> ConflictLifecycleIdentity {
        plan_conflict_lifecycle(ConflictFinding {
            kind: conflict.kind.clone(),
            severity: conflict.severity.clone(),
            score: conflict.score,
            source_intent_id: conflict.source_intent_id.clone(),
            target_intent_id: conflict.target_intent_id.clone(),
            scope: conflict.scope.clone(),
            explanation: conflict.explanation.clone(),
            suggestion: conflict.suggestion.clone(),
            evidence: conflict.evidence.clone(),
        })
        .identity
    }

    /// A conflict between two Cloud-shared intents, detected here before
    /// Cloud's copy arrives, is refused for every local write: a message would
    /// not reach the other machine, and a local status would no longer match
    /// the copy sync later brings. With only one intent shared, the conflict is
    /// local and keeps the 1.0 rules.
    #[test]
    fn a_conflict_awaiting_its_cloud_copy_refuses_local_writes() {
        let (service, first, second, conflict) = conflict_fixture(false);
        let share = |intent_id: &str| {
            let conn = service.store.lock().unwrap();
            let _guard = service.store.permit_cloud_projection_writes().unwrap();
            conn.execute_batch(
                "INSERT OR IGNORE INTO cloud_replication_state(project_id, updated_at)
                   VALUES('prj_test', '2026-12-11T00:00:00Z');
                 INSERT OR IGNORE INTO cloud_projection_state(project_id, updated_at)
                   VALUES('prj_test', '2026-12-11T00:00:00Z');",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cloud_projection_entities(
                   project_id, tenant_id, entity_type, entity_id, provenance,
                   first_applied_seq, last_applied_seq, source_kind, canonical_json,
                   first_applied_at, last_applied_at
                 ) VALUES('prj_test', 'ten_test', 'Intent', ?1, 'LOCAL_RECONCILED',
                          1, 1, 'EVENT', '{}', '2026-12-11T00:00:00Z', '2026-12-11T00:00:00Z')",
                [intent_id],
            )
            .unwrap();
        };
        share(&conflict.target_intent_id);
        // One shared intent: still a local conflict.
        assert_eq!(
            conflict_status(&service, &conflict),
            "OPEN",
            "sharing one intent changes nothing"
        );
        service
            .coordinate_with_agent(CoordinateRequest {
                from_agent_id: second.id.clone(),
                to_agent_id: first.id.clone(),
                message: "one side is shared".into(),
                conflict_id: Some(conflict.id.clone()),
                changeset_id: None,
            })
            .expect("a conflict with one shared intent stays local");

        let (service, first, second, conflict) = conflict_fixture(false);
        let share = |intent_id: &str| {
            let conn = service.store.lock().unwrap();
            let _guard = service.store.permit_cloud_projection_writes().unwrap();
            conn.execute_batch(
                "INSERT OR IGNORE INTO cloud_replication_state(project_id, updated_at)
                   VALUES('prj_test', '2026-12-11T00:00:00Z');
                 INSERT OR IGNORE INTO cloud_projection_state(project_id, updated_at)
                   VALUES('prj_test', '2026-12-11T00:00:00Z');",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cloud_projection_entities(
                   project_id, tenant_id, entity_type, entity_id, provenance,
                   first_applied_seq, last_applied_seq, source_kind, canonical_json,
                   first_applied_at, last_applied_at
                 ) VALUES('prj_test', 'ten_test', 'Intent', ?1, 'LOCAL_RECONCILED',
                          1, 1, 'EVENT', '{}', '2026-12-11T00:00:00Z', '2026-12-11T00:00:00Z')",
                [intent_id],
            )
            .unwrap();
        };
        share(conflict.source_intent_id.as_deref().unwrap());
        share(&conflict.target_intent_id);
        let pending = |error: anyhow::Error| {
            assert!(
                format!("{error:#}").starts_with("CLOUD_SYNC_PENDING:"),
                "{error:#}"
            );
        };
        pending(
            service
                .coordinate_with_agent(CoordinateRequest {
                    from_agent_id: second.id.clone(),
                    to_agent_id: first.id.clone(),
                    message: "agreed?".into(),
                    conflict_id: Some(conflict.id.clone()),
                    changeset_id: None,
                })
                .unwrap_err(),
        );
        pending(resolve_locally(&service, &conflict, &second, vec![], vec![], false).unwrap_err());
        pending(
            service
                .approve_conflict_resolution(
                    &conflict.id,
                    ResolveConflictRequest {
                        agent_id: first.id.clone(),
                        resolution: "sequence".into(),
                        rationale: "replacement lands first".into(),
                    },
                )
                .unwrap_err(),
        );
        assert_eq!(conflict_status(&service, &conflict), "OPEN");
        let messages: i64 = service
            .store
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM coordination_messages", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(messages, 0, "a refused message is not stored");
    }

    #[test]
    fn resolution_rolls_back_every_projection_when_a_late_event_write_fails() {
        let (service, approver, resolver, conflict) = conflict_fixture(false);
        let approval = service
            .approve_conflict_resolution(
                &conflict.id,
                ResolveConflictRequest {
                    agent_id: approver.id,
                    resolution: "sequence".into(),
                    rationale: "preserve both changes".into(),
                },
            )
            .unwrap();
        service
            .store
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_test_resolution_event
                 BEFORE INSERT ON events
                 WHEN NEW.event_type = 'conflict.resolved'
                 BEGIN SELECT RAISE(ABORT, 'injected resolution event failure'); END;",
            )
            .unwrap();
        let generic_decisions_before: i64 = service
            .store
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM decisions", [], |row| row.get(0))
            .unwrap();

        let error = service
            .resolve_conflict_with_evidence(
                &conflict.id,
                ResolveConflictRequest {
                    agent_id: resolver.id,
                    resolution: "sequence".into(),
                    rationale: "preserve both changes".into(),
                },
                vec![],
                vec![approval.approval_id],
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("injected resolution event failure"));

        let conn = service.store.lock().unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM conflicts WHERE id = ?1",
                [&conflict.id],
                |row| row.get(0),
            )
            .unwrap();
        let projections: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM conflict_resolution_decisions
                 WHERE conflict_id = ?1",
                [&conflict.id],
                |row| row.get(0),
            )
            .unwrap();
        let resolution_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events
                 WHERE event_type = 'conflict.resolved' AND entity_id = ?1",
                [&conflict.id],
                |row| row.get(0),
            )
            .unwrap();
        let generic_decisions_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM decisions", [], |row| row.get(0))
            .unwrap();
        let resolved_by_edges: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM graph_edges WHERE kind = 'RESOLVED_BY'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "COORDINATING");
        assert_eq!((projections, resolution_events), (0, 0));
        assert_eq!(generic_decisions_after, generic_decisions_before);
        assert_eq!(resolved_by_edges, 0);
    }

    #[test]
    fn client_chosen_ids_are_honored_and_strictly_prefix_validated() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let agent = service
            .register_agent(RegisterAgentRequest {
                agent_id: Some("agt_client_01".into()),
                name: "client agent".into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent;
        assert_eq!(agent.id, "agt_client_01");

        let intent = service
            .publish_intent(PublishIntentRequest {
                intent_id: Some("int_client_01".into()),
                task_id: Some("tsk_client_01".into()),
                agent_id: agent.id,
                task: "stable task".into(),
                summary: "stable intent".into(),
                rationale: None,
                scopes: vec![],
                depends_on: vec![],
                metadata: json!({}),
            })
            .unwrap()
            .intent;
        assert_eq!(intent.id, "int_client_01");
        assert_eq!(intent.task_id, "tsk_client_01");

        let error = service
            .register_agent(RegisterAgentRequest {
                agent_id: Some("int_wrong_prefix".into()),
                name: "invalid".into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("agent_id must start with 'agt_'"));
    }

    #[test]
    fn cloud_command_builders_enforce_the_minimal_data_boundary() {
        let agent = Agent {
            id: "agt_private_01".into(),
            name: "privacy-agent".into(),
            model: Some("test-model".into()),
            capabilities: vec!["testing".into()],
            worktree: Some("/Users/private/secret-repository".into()),
            git_branch: Some("secret-branch".into()),
            git_head: Some("secret-head".into()),
            status: "ACTIVE".into(),
            registered_at: "2026-08-28T00:00:00Z".into(),
        };
        let register = serde_json::to_value(cloud_register_agent_request(&agent)).unwrap();
        assert_eq!(
            register,
            json!({
                "agent_id": "agt_private_01",
                "name": "privacy-agent",
                "model": "test-model",
                "capabilities": ["testing"],
                "worktree": null
            })
        );
        let register_text = register.to_string();
        for private in ["/Users/private", "secret-branch", "secret-head"] {
            assert!(!register_text.contains(private));
        }

        let intent = Intent {
            id: "int_private_01".into(),
            agent_id: agent.id,
            task_id: "tsk_private_01".into(),
            task: "coordinate privacy boundary".into(),
            summary: "Publish only structured coordination facts".into(),
            rationale: Some("private prompt and chain-of-thought".into()),
            scopes: vec![ScopeClaim::new(
                Scope::new("component", "privacy-boundary"),
                Operation::Modify,
            )],
            depends_on: vec!["int_dependency_01".into()],
            metadata: json!({
                "source": "private source",
                "diff": "private diff",
                "prompt": "private prompt",
                "reasoning": "private reasoning",
                "secret": "private secret",
                "env": "private environment",
                "stdout": "private stdout",
                "stderr": "private stderr"
            }),
            status: "INTENT".into(),
            created_at: "2026-08-28T00:00:00Z".into(),
            updated_at: "2026-08-28T00:00:00Z".into(),
            open_conflicts: None,
            warnings: Vec::new(),
        };
        let publish = serde_json::to_value(cloud_publish_intent_request(&intent)).unwrap();
        assert_eq!(
            publish,
            json!({
                "intent_id": "int_private_01",
                "task_id": "tsk_private_01",
                "agent_id": "agt_private_01",
                "task": "coordinate privacy boundary",
                "summary": "Publish only structured coordination facts",
                "rationale": null,
                "scopes": [{
                    "kind": "component",
                    "key": "privacy-boundary",
                    "operation": "modify"
                }],
                "depends_on": ["int_dependency_01"],
                "metadata": {}
            })
        );
        let publish_text = publish.to_string();
        for private in [
            "chain-of-thought",
            "private source",
            "private diff",
            "private prompt",
            "private reasoning",
            "private secret",
            "private environment",
            "private stdout",
            "private stderr",
        ] {
            assert!(!publish_text.contains(private));
        }
    }

    /// Adoption has to actually rescue the work. The refusal paths are tested
    /// elsewhere; this is the success path, and it asserts the state the
    /// handover leaves behind rather than only its return value. A handover
    /// that completes and leaves the intent reading as stranded under a new
    /// owner, or a graph still naming the old one, has not rescued anything.
    /// Codex review of I-071: an open conflict first seen below HIGH and then
    /// seen as HIGH is news to the other party, once. Controls: seeing it
    /// again at the old severity, or as HIGH a second time, is not.
    #[test]
    fn a_conflict_that_rises_to_high_is_an_update_once() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let register = |name: &str| {
            service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent
        };
        let first = register("first");
        let second = register("second");
        for agent in [&first, &second] {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    agent_id: agent.id.clone(),
                    task_id: None,
                    task: agent.name.clone(),
                    summary: format!("{} edits the file", agent.name),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(
                        Scope::new("file", "src/shared.rs"),
                        Operation::Modify,
                    )],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap();
        }
        let known = service.list_conflicts(Some("OPEN")).unwrap().remove(0);
        assert_eq!(known.severity, "MEDIUM");
        let reader = std::slice::from_ref(&first.id);
        let mut cursor = service.read_updates(reader, None, 50).unwrap().next_cursor;
        let mut see = |severity: &str| {
            let mut conn = service.store.lock().unwrap();
            let tx = conn.transaction().unwrap();
            let again = Conflict {
                severity: severity.into(),
                ..known.clone()
            };
            persist_conflict(&tx, &again, Some(&second.id)).unwrap();
            tx.commit().unwrap();
            drop(conn);
            let read = service.read_updates(reader, Some(&cursor), 50).unwrap();
            cursor = read.next_cursor;
            read.entries
        };
        assert!(see("MEDIUM").is_empty());
        let risen = see("HIGH");
        assert_eq!(risen.len(), 1, "{risen:?}");
        assert_eq!(risen[0].conflict_id.as_deref(), Some(known.id.as_str()));
        assert_eq!(risen[0].severity.as_deref(), Some("HIGH"));
        assert!(risen[0].summary.contains("now seen as HIGH"), "{risen:?}");
        assert!(see("HIGH").is_empty());
    }

    /// The previous owner of adopted work hears that it is no longer its own;
    /// the adopter, who did it, hears nothing.
    #[test]
    fn adoption_is_an_update_for_the_previous_owner_only() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let register = |name: &str| {
            service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent
        };
        let owner = register("owner");
        let rescuer = register("rescuer");
        let intent = service
            .publish_intent(PublishIntentRequest {
                intent_id: None,
                agent_id: owner.id.clone(),
                task_id: None,
                task: "rescue".into(),
                summary: "Add a greeting helper".into(),
                rationale: None,
                scopes: vec![ScopeClaim::new(
                    Scope::new("symbol", "Greeter::greet"),
                    Operation::Modify,
                )],
                depends_on: vec![],
                metadata: json!({}),
            })
            .unwrap()
            .intent;
        let long_ago =
            (Utc::now() - chrono::Duration::seconds(AGENT_STALE_AFTER_SECONDS * 2)).to_rfc3339();
        {
            let conn = service.store.lock().unwrap();
            conn.execute(
                "UPDATE agents SET last_seen_at = ?1 WHERE id = ?2",
                params![long_ago, owner.id],
            )
            .unwrap();
            // Liveness is per intent, so the work itself has to be old too.
            conn.execute(
                "UPDATE intents SET updated_at = ?1 WHERE id = ?2",
                params![long_ago, intent.id],
            )
            .unwrap();
        }
        let before = service
            .read_updates(std::slice::from_ref(&owner.id), None, 50)
            .unwrap();
        assert!(before.entries.is_empty(), "{:?}", before.entries);
        service
            .adopt_intent(&rescuer.id, &intent.id, "owner stopped", false)
            .unwrap();
        let after = service
            .read_updates(
                std::slice::from_ref(&owner.id),
                Some(&before.next_cursor),
                50,
            )
            .unwrap();
        assert_eq!(after.entries.len(), 1, "{:?}", after.entries);
        assert_eq!(after.entries[0].kind, "adopted");
        assert_eq!(
            after.entries[0].intent_id.as_deref(),
            Some(intent.id.as_str())
        );
        assert_eq!(after.entries[0].text.as_deref(), Some("owner stopped"));
        let adopter = service
            .read_updates(std::slice::from_ref(&rescuer.id), None, 50)
            .unwrap();
        assert!(adopter.entries.is_empty(), "{:?}", adopter.entries);
    }

    #[test]
    fn adopting_a_stranded_intent_leaves_it_owned_live_and_projected() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let owner = service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: "owner".into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent;
        let rescuer = service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: "rescuer".into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent;
        let intent = service
            .publish_intent(PublishIntentRequest {
                intent_id: None,
                task_id: None,
                agent_id: owner.id.clone(),
                task: "rescue".into(),
                summary: "Add a greeting helper".into(),
                rationale: None,
                scopes: vec![ScopeClaim::new(
                    Scope::new("symbol", "Greeter::greet"),
                    Operation::Modify,
                )],
                depends_on: vec![],
                metadata: json!({}),
            })
            .unwrap()
            .intent;

        // The owner dies. Backdate its heartbeat well past the stale window,
        // and the rescuer's too, so the adopter starts out looking as absent
        // as the agent it is replacing.
        let long_ago =
            (Utc::now() - chrono::Duration::seconds(AGENT_STALE_AFTER_SECONDS * 2)).to_rfc3339();
        {
            let conn = service.store.lock().unwrap();
            conn.execute("UPDATE agents SET last_seen_at = ?1", params![long_ago])
                .unwrap();
            conn.execute("UPDATE intents SET updated_at = ?1", params![long_ago])
                .unwrap();
        }

        let adopted = service
            .adopt_intent(&rescuer.id, &intent.id, "owner died mid-task", false)
            .expect("a stranded intent must be adoptable");
        assert_eq!(adopted.agent_id, rescuer.id);

        let status = service.status().unwrap();
        let rescuer_entry = status
            .agents
            .iter()
            .find(|entry| entry.id == rescuer.id)
            .expect("the rescuer appears in status");
        assert!(
            !rescuer_entry.stale,
            "adopting is the adopter acting, so it must not still read as absent"
        );
        let adopted_entry = status
            .intents
            .iter()
            .flat_map(|group| group.intents.iter())
            .find(|entry| entry.id == intent.id)
            .expect("the adopted intent appears in status");
        assert!(
            !adopted_entry.stranded,
            "rescued work must not immediately read as stranded again"
        );

        let projected: String = {
            let conn = service.store.lock().unwrap();
            conn.query_row(
                "SELECT json_extract(data_json, '$.agent_id') FROM graph_nodes
                 WHERE kind = 'Intent' AND node_key = ?1",
                [&intent.id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(
            projected, rescuer.id,
            "the graph must name the new owner, not the agent that died"
        );
    }

    /// GPTree's `status` answered with 5.5 MB: every intent it had ever seen,
    /// and thousands of advisory conflicts between agents long gone, each
    /// repeating both parties' scope lists. This builds the same shape in
    /// miniature, one live agent among many stopped ones, and checks what the
    /// report keeps, what it counts, and that the counts add up to the ledger.
    #[test]
    fn status_lists_live_work_first_caps_every_list_and_counts_the_rest() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let publish = |agent: &Agent, summary: &str, scope: Scope, operation: Operation| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: "status-size".into(),
                    summary: summary.into(),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(scope, operation)],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
        };

        // Thirty agents edit one shared file while all of them are live, so
        // every pair records an advisory conflict.
        let shared = Scope::new("file", "src/shared.rs");
        let crowd: Vec<(Agent, Intent)> = (0..30)
            .map(|index| {
                let agent = register(&service, &format!("agent-{index:02}"));
                let intent = publish(
                    &agent,
                    &format!("Edit the shared module, part {index}"),
                    shared.clone(),
                    Operation::Modify,
                );
                (agent, intent)
            })
            .collect();
        // And one HIGH pair, a replacement against an extension.
        let replacer = register(&service, "replacer");
        let replacing = publish(
            &replacer,
            "Replace the Ledger type",
            Scope::new("symbol", "Ledger"),
            Operation::Replace,
        );
        let extender = register(&service, "extender");
        let extending = publish(
            &extender,
            "Extend the Ledger type",
            Scope::new("symbol", "Ledger"),
            Operation::Extend,
        );
        // One piece of work is closed, which dismisses its conflicts.
        let (closer, closed) = &crowd[29];
        service
            .discard_work(&closer.id, &closed.id, "not needed")
            .unwrap();

        // Agent-00 starts its work; everyone else stops calling Foremerge.
        let (live_agent, live_intent) = &crowd[0];
        service
            .claim_work(ClaimWorkRequest {
                agent_id: live_agent.id.clone(),
                intent_id: live_intent.id.clone(),
                scopes: vec![shared.clone()],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        service.start_work(&live_agent.id, &live_intent.id).unwrap();
        let long_ago =
            (Utc::now() - chrono::Duration::seconds(AGENT_STALE_AFTER_SECONDS * 2)).to_rfc3339();
        {
            let conn = service.store.lock().unwrap();
            conn.execute(
                "UPDATE agents SET last_seen_at = ?1 WHERE id != ?2",
                params![long_ago, live_agent.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE intents SET updated_at = ?1 WHERE agent_id != ?2",
                params![long_ago, live_agent.id],
            )
            .unwrap();
        }

        let report = service.status().unwrap();
        let count = |sql: &str, args: &[&str]| -> usize {
            let conn = service.store.lock().unwrap();
            conn.query_row(sql, rusqlite::params_from_iter(args), |row| {
                row.get::<_, i64>(0)
            })
            .unwrap() as usize
        };
        let open_conflicts = count(
            "SELECT COUNT(*) FROM conflicts WHERE status IN ('OPEN', 'COORDINATING')",
            &[],
        );
        let on_live_intent = count(
            "SELECT COUNT(*) FROM conflicts WHERE status IN ('OPEN', 'COORDINATING')
             AND (source_intent_id = ?1 OR target_intent_id = ?1)",
            &[&live_intent.id],
        );
        let active_agents = count("SELECT COUNT(*) FROM agents WHERE status = 'ACTIVE'", &[]);
        // Every pair among the 29 open crowd intents is in conflict, so the
        // live intent meets each of the other 28 at least once, and the two
        // stopped sides of the crowd outnumber it by far.
        assert!(on_live_intent >= 28, "{on_live_intent}");
        assert!(open_conflicts > on_live_intent + 1 + STATUS_LIST_LIMIT);

        assert_eq!(report.claims.len(), 1);
        assert_eq!(report.claims_omitted, 0);

        // Agents: the live one first, the rest counted.
        assert_eq!(report.agents.len(), STATUS_LIST_LIMIT);
        assert_eq!(report.agents[0].id, live_agent.id);
        assert!(!report.agents[0].stale);
        assert_eq!(report.agents.len() + report.agents_omitted, active_agents);
        assert_eq!(report.stale_agents, active_agents - 1);

        // Intents: one limit for the section. The attended intent is listed
        // although its group comes later, the stopped ones fill the rest
        // newest first, and the closed one is counted but not listed.
        let group = |status: &str| {
            report
                .intents
                .iter()
                .find(|group| group.status == status)
                .unwrap_or_else(|| panic!("no {status} group: {report:?}"))
        };
        let working = group("IN_PROGRESS");
        assert_eq!(working.count, 1);
        assert_eq!(working.stranded, 0);
        assert_eq!(working.intents.len(), 1);
        assert_eq!(working.intents[0].id, live_intent.id);
        assert!(!working.intents[0].stranded);
        let open = group("INTENT");
        assert_eq!(open.count, 30);
        assert_eq!(open.stranded, 30, "every silent owner's intent is stranded");
        assert_eq!(open.intents.len(), STATUS_LIST_LIMIT - 1);
        assert_eq!(open.omitted, 30 - (STATUS_LIST_LIMIT - 1));
        assert!(open.intents.iter().all(|intent| intent.stranded));
        assert_eq!(
            open.intents[0].id, extending.id,
            "stopped work is listed newest first"
        );
        let listed: usize = report.intents.iter().map(|g| g.intents.len()).sum();
        assert_eq!(listed, STATUS_LIST_LIMIT, "one limit across all groups");
        let discarded = group("DISCARDED");
        assert_eq!(discarded.count, 1);
        assert!(discarded.intents.is_empty());
        assert_eq!(discarded.omitted, 0);

        // Conflicts: the HIGH pair first although nobody is working on it,
        // then the advisories that involve the live intent, capped. The
        // advisories between two stopped agents are only counted.
        let first = &report.conflicts[0];
        assert_eq!(first.severity, "HIGH");
        let mut parties = [
            first.source_intent_id.clone().unwrap(),
            first.target_intent_id.clone(),
        ];
        parties.sort();
        let mut high_pair = [replacing.id.clone(), extending.id.clone()];
        high_pair.sort();
        assert_eq!(parties, high_pair);
        assert_eq!(report.conflicts.len(), STATUS_LIST_LIMIT);
        for conflict in &report.conflicts[1..] {
            assert_eq!(conflict.severity, "MEDIUM");
            assert!(
                conflict.target_intent_id == live_intent.id
                    || conflict.source_intent_id.as_deref() == Some(live_intent.id.as_str()),
                "a listed advisory must involve live work: {conflict:?}"
            );
        }
        // Listed or omitted: the HIGH pair and everything on the live intent.
        assert_eq!(
            report.conflicts.len() + report.conflicts_omitted,
            1 + on_live_intent
        );
        assert_eq!(
            report.conflicts_on_stopped_work,
            open_conflicts - 1 - on_live_intent
        );
        assert_eq!(
            report.conflicts.len() + report.conflicts_omitted + report.conflicts_on_stopped_work,
            open_conflicts,
            "every open conflict is listed or counted exactly once"
        );

        // The full scope lists stay in get_intent.
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("source_scopes"), "{json}");
        assert!(!json.contains("target_scopes"), "{json}");
    }

    /// The control: when the owners come back, the same ledger lists their
    /// conflicts again and counts none as stopped. Nothing was dismissed.
    #[test]
    fn status_lists_conflicts_again_once_their_agents_are_live() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let first = register(&service, "first");
        let second = register(&service, "second");
        for agent in [&first, &second] {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: "status-size".into(),
                    summary: "Edit the shared module".into(),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(
                        Scope::new("file", "src/shared.rs"),
                        Operation::Modify,
                    )],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap();
        }
        // Liveness is per intent, so coming back means activity on the
        // intents as well as calls from their agents.
        let set_last_seen = |when: String| {
            let conn = service.store.lock().unwrap();
            conn.execute("UPDATE agents SET last_seen_at = ?1", params![when])
                .unwrap();
            conn.execute("UPDATE intents SET updated_at = ?1", params![when])
                .unwrap();
        };

        set_last_seen(
            (Utc::now() - chrono::Duration::seconds(AGENT_STALE_AFTER_SECONDS * 2)).to_rfc3339(),
        );
        let open_conflicts: usize = {
            let conn = service.store.lock().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM conflicts WHERE status = 'OPEN'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap() as usize
        };
        assert!(open_conflicts > 0);
        let stopped = service.status().unwrap();
        assert!(stopped.conflicts.is_empty(), "{stopped:?}");
        assert_eq!(stopped.conflicts_on_stopped_work, open_conflicts);

        set_last_seen(Utc::now().to_rfc3339());
        let live = service.status().unwrap();
        assert_eq!(live.conflicts.len(), open_conflicts, "{live:?}");
        assert_eq!(live.conflicts_on_stopped_work, 0);
        for conflict in &live.conflicts {
            let mut parties = [
                conflict.source_agent_name.clone().unwrap_or_default(),
                conflict.target_agent_name.clone(),
            ];
            parties.sort();
            assert_eq!(parties, ["first", "second"], "both parties are named");
        }
    }

    fn register(service: &Foremerge, name: &str) -> Agent {
        service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: name.into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent
    }

    /// Make every claim expired and every agent silent, which is the state
    /// `adopt_intent` requires before it will hand work over.
    fn strand_everything(service: &Foremerge) {
        let long_ago =
            (Utc::now() - chrono::Duration::seconds(AGENT_STALE_AFTER_SECONDS * 2)).to_rfc3339();
        let conn = service.store.lock().unwrap();
        conn.execute("UPDATE agents SET last_seen_at = ?1", params![long_ago])
            .unwrap();
        conn.execute("UPDATE intents SET updated_at = ?1", params![long_ago])
            .unwrap();
        conn.execute("UPDATE claims SET lease_expires_at = ?1", params![long_ago])
            .unwrap();
    }

    fn committed_repository(root: &std::path::Path) {
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        git(&["init", "--quiet"]);
        std::fs::write(root.join("greeter.rs"), "fn greet() {}\n").unwrap();
        git(&["add", "greeter.rs"]);
        git(&["commit", "--quiet", "-m", "greet"]);
    }

    fn changeset_request(
        agent: &Agent,
        intent: &Intent,
        worktree: &std::path::Path,
    ) -> PublishChangeSetRequest {
        PublishChangeSetRequest {
            agent_id: agent.id.clone(),
            intent_id: intent.id.clone(),
            summary: "Add a greeting helper".into(),
            files: vec![],
            symbols: vec![],
            contracts: vec![],
            dependencies: vec![],
            tests: vec![],
            decisions: vec![],
            provenance: json!({}),
            git_ref: None,
            base_ref: None,
            worktree: Some(worktree.to_string_lossy().into_owned()),
        }
    }

    /// The ownership pre-check in `publish_changeset` runs before the Git
    /// snapshot, outside the write. An intent adopted while the snapshot runs
    /// must stop the stale owner's publish at the write, not let it record a
    /// ChangeSet under its own id against work that is no longer its own.
    #[test]
    fn a_publish_whose_intent_is_adopted_mid_snapshot_is_refused() {
        let temp = tempfile::tempdir().expect("temp dir");
        committed_repository(temp.path());
        let service = Foremerge::new(Store::in_memory().unwrap());
        let owner = register(&service, "owner");
        let rescuer = register(&service, "rescuer");
        let intent = service
            .publish_intent(PublishIntentRequest {
                intent_id: None,
                task_id: None,
                agent_id: owner.id.clone(),
                task: "greet".into(),
                summary: "Add a greeting helper".into(),
                rationale: None,
                scopes: vec![ScopeClaim::new(
                    Scope::new("symbol", "greet"),
                    Operation::Modify,
                )],
                depends_on: vec![],
                metadata: json!({}),
            })
            .unwrap()
            .intent;
        service
            .claim_work(ClaimWorkRequest {
                agent_id: owner.id.clone(),
                intent_id: intent.id.clone(),
                scopes: vec![Scope::new("symbol", "greet")],
                reason: None,
                lease_seconds: 60,
            })
            .unwrap();

        // The owner passes the pre-check and takes its snapshot, then stalls.
        let prepared = service
            .prepare_changeset(changeset_request(&owner, &intent, temp.path()))
            .expect("the owner passes the pre-check");
        // While it is stalled its claim lapses, it falls silent, and the
        // intent is handed over.
        strand_everything(&service);
        service
            .adopt_intent(&rescuer.id, &intent.id, "owner stalled mid-publish", false)
            .expect("a stranded intent must be adoptable");

        let error = service
            .commit_changeset(prepared)
            .expect_err("a stale owner must not publish against an adopted intent");
        let message = format!("{error:#}");
        assert!(message.starts_with("STATE_RACE:"), "{message}");
        assert!(message.contains(&rescuer.id), "{message}");
        assert!(message.contains("adopted"), "{message}");
        assert!(
            message.contains("owner stalled mid-publish"),
            "the refusal carries the adopter's reason: {message}"
        );

        let changesets: i64 = {
            let conn = service.store.lock().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM changesets WHERE intent_id = ?1",
                [&intent.id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(changesets, 0, "the refused publish must write nothing");
        let after = service.get_intent(&intent.id).unwrap();
        assert_eq!(after.agent_id, rescuer.id);
        assert_eq!(
            after.status, "CLAIMED",
            "the refused publish must not advance the adopter's intent"
        );

        // The adopter owns the work now, and its own publish goes through.
        service
            .claim_work(ClaimWorkRequest {
                agent_id: rescuer.id.clone(),
                intent_id: intent.id.clone(),
                scopes: vec![Scope::new("symbol", "greet")],
                reason: None,
                lease_seconds: 60,
            })
            .unwrap();
        let published = service
            .publish_changeset(changeset_request(&rescuer, &intent, temp.path()))
            .expect("the new owner may publish");
        assert_eq!(published.agent_id, rescuer.id);
    }

    /// The MCP party gate for `resolve_conflict` must read ownership when it
    /// writes. An agent whose intent was adopted is no longer a party, and the
    /// adopter is.
    #[test]
    fn only_a_current_party_may_resolve_a_conflict_as_party() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let first = register(&service, "first");
        let second = register(&service, "second");
        let rescuer = register(&service, "rescuer");
        let publish = |agent: &Agent| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: "payments".into(),
                    summary: format!("{} edits payments", agent.name),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(
                        Scope::new("symbol", "PaymentService"),
                        Operation::Modify,
                    )],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
        };
        let claim = |agent: &Agent, intent: &Intent| {
            service
                .claim_work(ClaimWorkRequest {
                    agent_id: agent.id.clone(),
                    intent_id: intent.id.clone(),
                    scopes: vec![Scope::new("symbol", "PaymentService")],
                    reason: None,
                    lease_seconds: 60,
                })
                .unwrap()
        };
        let first_intent = publish(&first);
        let second_intent = publish(&second);
        claim(&first, &first_intent);
        let conflict = claim(&second, &second_intent).warnings.remove(0);

        strand_everything(&service);
        service
            .adopt_intent(&rescuer.id, &second_intent.id, "second stalled", false)
            .unwrap();

        let resolution = |agent: &Agent| ResolveConflictRequest {
            agent_id: agent.id.clone(),
            resolution: "sequence the edits".into(),
            rationale: "agreed with the other party".into(),
        };
        let error = service
            .resolve_conflict_as_party(&conflict.id, resolution(&second))
            .expect_err("an agent whose intent was adopted is no longer a party");
        let message = format!("{error:#}");
        assert!(message.starts_with("FORBIDDEN:"), "{message}");
        assert!(message.contains("you no longer are"), "{message}");
        assert!(message.contains(&rescuer.id), "{message}");
        assert!(message.contains("second stalled"), "{message}");
        // An agent that was never a party gets the plain refusal.
        let outsider = register(&service, "outsider");
        let message = format!(
            "{:#}",
            service
                .resolve_conflict_as_party(&conflict.id, resolution(&outsider))
                .expect_err("an outsider is not a party")
        );
        assert!(message.starts_with("FORBIDDEN:"), "{message}");
        assert!(!message.contains("adopted from you"), "{message}");
        let still_open = service
            .list_conflicts(None)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == conflict.id)
            .unwrap();
        assert_ne!(still_open.status, "RESOLVED");

        let resolved = service
            .resolve_conflict_as_party(&conflict.id, resolution(&rescuer))
            .expect("the adopter is a party now");
        assert_eq!(resolved.status, "RESOLVED");
    }

    /// After an adoption every write the previous owner attempts on that
    /// intent is refused, and the refusal must say it was adopted, by whom,
    /// when and why. The claim refusal used to tell the previous owner to
    /// adopt the intent, that is, to take its own work back. An agent that
    /// never owned the intent still gets the plain refusal and that advice.
    #[test]
    fn a_previous_owners_refused_writes_name_the_adoption() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let owner = register(&service, "owner");
        let rescuer = register(&service, "rescuer");
        let bystander = register(&service, "bystander");
        let publish = |agent: &Agent, symbol: &str| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    agent_id: agent.id.clone(),
                    task_id: None,
                    task: symbol.into(),
                    summary: format!("Change {symbol}"),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(
                        Scope::new("symbol", symbol),
                        Operation::Modify,
                    )],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
        };
        let claim = |agent: &Agent, intent: &Intent| {
            service.claim_work(ClaimWorkRequest {
                agent_id: agent.id.clone(),
                intent_id: intent.id.clone(),
                scopes: vec![Scope::new("symbol", "greet")],
                reason: None,
                lease_seconds: 60,
            })
        };
        let intent = publish(&owner, "greet");
        let elsewhere = publish(&bystander, "farewell");
        claim(&owner, &intent).unwrap();
        strand_everything(&service);
        service
            .adopt_intent(&rescuer.id, &intent.id, "owner went quiet mid-task", false)
            .expect("a stranded intent must be adoptable");

        let names_the_adoption = |what: &str, error: anyhow::Error| {
            let message = format!("{error:#}");
            assert!(message.starts_with("FORBIDDEN:"), "{what}: {message}");
            assert!(
                message.contains(&format!("adopted from you by {}", rescuer.id)),
                "{what}: {message}"
            );
            assert!(
                message.contains("owner went quiet mid-task"),
                "{what}: {message}"
            );
            assert!(
                !message.contains("adopt the intent first"),
                "{what} must not tell the previous owner to take its work back: {message}"
            );
        };
        names_the_adoption("claim", claim(&owner, &intent).unwrap_err());
        names_the_adoption(
            "start",
            service.start_work(&owner.id, &intent.id).unwrap_err(),
        );
        names_the_adoption(
            "assess",
            service
                .record_assessment(RecordAssessmentRequest {
                    agent_id: owner.id.clone(),
                    intent_id: intent.id.clone(),
                    related_intent_id: elsewhere.id.clone(),
                    verdict: AssessmentVerdict::Compatible,
                    rationale: "different symbols".into(),
                    action: AssessmentAction::Proceeding,
                })
                .unwrap_err(),
        );
        names_the_adoption(
            "publish",
            service
                .publish_changeset(changeset_request(
                    &owner,
                    &intent,
                    std::path::Path::new("/nonexistent"),
                ))
                .unwrap_err(),
        );
        names_the_adoption(
            "discard",
            service
                .discard_work(&owner.id, &intent.id, "giving up")
                .unwrap_err(),
        );
        names_the_adoption(
            "discard as landed",
            service
                .close_landed_work(&owner.id, &intent.id, "landed", "HEAD")
                .unwrap_err(),
        );
        // Taking it back is refused by the gates, because the adopter is live,
        // and that refusal names the adoption too.
        let back = format!(
            "{:#}",
            service
                .adopt_intent(&owner.id, &intent.id, "it was mine", false)
                .unwrap_err()
        );
        assert!(back.contains("has not stopped"), "{back}");
        assert!(back.contains("adopted from you by"), "{back}");

        // The negative control: an agent that never owned the intent.
        let plain = format!("{:#}", claim(&bystander, &intent).unwrap_err());
        assert!(plain.starts_with("FORBIDDEN:"), "{plain}");
        assert!(plain.contains("adopt the intent first"), "{plain}");
        assert!(!plain.contains("adopted from you"), "{plain}");
        assert_eq!(
            service.get_intent(&intent.id).unwrap().agent_id,
            rescuer.id,
            "refused writes change nothing"
        );

        // A second handover: the first owner hears who took it from it and
        // who holds it now, and the first adopter hears about the second.
        let heir = register(&service, "heir");
        strand_everything(&service);
        service
            .adopt_intent(&heir.id, &intent.id, "rescuer stopped too", false)
            .unwrap();
        let first = format!(
            "{:#}",
            service.start_work(&owner.id, &intent.id).unwrap_err()
        );
        assert!(
            first.contains(&format!("adopted from you by {}", rescuer.id)),
            "{first}"
        );
        assert!(
            first.contains(&format!("since passed to {}", heir.id)),
            "{first}"
        );
        let second = format!(
            "{:#}",
            service.start_work(&rescuer.id, &intent.id).unwrap_err()
        );
        assert!(
            second.contains(&format!("adopted from you by {}", heir.id)),
            "{second}"
        );
        assert!(second.contains("rescuer stopped too"), "{second}");
    }
    use super::*;

    #[test]
    fn lifecycle_allows_only_forward_canonical_transitions() {
        let allowed = [
            ("INTENT", "CLAIMED"),
            ("CLAIMED", "IN_PROGRESS"),
            ("IN_PROGRESS", "PROVISIONAL"),
            ("PROVISIONAL", "VALIDATED"),
            ("VALIDATED", "ACCEPTED"),
            ("ACCEPTED", "COMMITTED"),
        ];
        for pair in allowed {
            assert!(validate_transition(pair.0, pair.1).is_ok(), "{pair:?}");
        }
        assert!(validate_transition("INTENT", "PROVISIONAL").is_err());
        assert!(validate_transition("VALIDATED", "IN_PROGRESS").is_err());
        assert!(validate_transition("COMMITTED", "ACCEPTED").is_err());
    }

    #[test]
    fn overlapping_claim_is_advisory_and_both_are_stored() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let first = service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: "stripe-agent".into(),
                model: Some("test".into()),
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent;
        let second = service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: "paypal-agent".into(),
                model: Some("test".into()),
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent;
        let make_intent = |agent: &Agent, summary: &str| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: format!("{} task", agent.name),
                    summary: summary.into(),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(
                        Scope::new("symbol", "PaymentService"),
                        Operation::Modify,
                    )],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
        };
        let first_intent = make_intent(&first, "Inspect PaymentService health");
        let second_intent = make_intent(&second, "Document PaymentService behavior");
        let scope = Scope::new("symbol", "PaymentService");
        service
            .claim_work(ClaimWorkRequest {
                agent_id: first.id,
                intent_id: first_intent.id,
                scopes: vec![scope.clone()],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        let outcome = service
            .claim_work(ClaimWorkRequest {
                agent_id: second.id,
                intent_id: second_intent.id,
                scopes: vec![scope],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        assert!(outcome.advisory_only);
        assert_eq!(outcome.claims.len(), 1);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.kind == "overlapping_claim")
        );
    }

    #[test]
    fn structured_scopes_are_validated_at_the_service_boundary() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let agent = service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: "scope-agent".into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent;

        let error = service
            .publish_intent(PublishIntentRequest {
                intent_id: None,
                task_id: None,
                agent_id: agent.id.clone(),
                task: "invalid scope".into(),
                summary: "Exercise the typed API boundary".into(),
                rationale: None,
                scopes: vec![ScopeClaim::new(
                    Scope::new("made-up-kind", "PaymentService"),
                    Operation::Modify,
                )],
                depends_on: vec![],
                metadata: json!({}),
            })
            .unwrap_err();

        assert!(format!("{error:#}").starts_with("INVALID_INPUT:"));

        let error = service
            .publish_intent(PublishIntentRequest {
                intent_id: None,
                task_id: None,
                agent_id: agent.id.clone(),
                task: "scalar metadata".into(),
                summary: "Reject scalar metadata".into(),
                rationale: None,
                scopes: vec![],
                depends_on: vec![],
                metadata: json!("scalar"),
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("metadata must be a JSON object"));

        let error = service
            .publish_changeset(PublishChangeSetRequest {
                agent_id: agent.id,
                intent_id: "int_missing".into(),
                summary: "Reject scalar provenance".into(),
                files: vec![],
                symbols: vec![],
                contracts: vec![],
                dependencies: vec![],
                tests: vec![],
                decisions: vec![],
                provenance: json!(42),
                git_ref: None,
                base_ref: None,
                worktree: None,
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("provenance must be a JSON object"));
    }

    /// The declaration that rescues a key does not have to be the claimant's
    /// own. A scope two agents both touch is exactly what a claim exists to
    /// surface, so the second one must be able to claim what the first
    /// declared, and get the overlap warning rather than a refusal.
    #[test]
    fn a_key_another_intent_declared_is_claimable_by_a_second_intent() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let register = |name: &str| {
            service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent
        };
        let declared = Scope::new("api", "GET /search?action=add");
        let publish = |agent: &Agent, scope: Scope| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: format!("{} task", agent.name),
                    summary: "search".into(),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(scope, Operation::Modify)],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
                .id
        };
        let first = register("first-agent");
        let second = register("second-agent");
        let first_intent = publish(&first, declared.clone());
        // The second intent declares something else entirely, so only the
        // first intent's declaration can justify the key.
        let second_intent = publish(&second, Scope::new("symbol", "Unrelated"));
        let claim = |agent: &Agent, intent_id: &str| {
            service.claim_work(ClaimWorkRequest {
                agent_id: agent.id.clone(),
                intent_id: intent_id.to_string(),
                scopes: vec![declared.clone()],
                reason: None,
                lease_seconds: 3600,
            })
        };
        claim(&first, &first_intent).expect("the declaring intent may claim it");
        let outcome = claim(&second, &second_intent)
            .expect("another intent's declaration proves the name is real");
        assert_eq!(outcome.claims.len(), 1);
        assert!(
            !outcome.warnings.is_empty(),
            "the overlapping claim is what this must surface: {outcome:?}"
        );
    }

    /// A key is allowed to end in something that reads like an operation, as
    /// long as an intent declared that name. `config:MERGE_MODE=replace` is a
    /// configuration key whose value happens to be `replace`, and refusing to
    /// claim it would make a real scope unclaimable to protect against a
    /// mistake the ledger disproves.
    #[test]
    fn a_declared_key_that_ends_in_an_operation_word_is_still_claimable() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let agent = service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: "config-agent".into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent;
        let declared = Scope::new("config", "MERGE_MODE=replace");
        let intent = service
            .publish_intent(PublishIntentRequest {
                intent_id: None,
                task_id: None,
                agent_id: agent.id.clone(),
                task: "merge defaults".into(),
                summary: "Change the default merge mode".into(),
                rationale: None,
                scopes: vec![ScopeClaim::new(declared.clone(), Operation::Modify)],
                depends_on: vec![],
                metadata: json!({}),
            })
            .unwrap()
            .intent;

        let claimed = service
            .claim_work(ClaimWorkRequest {
                agent_id: agent.id.clone(),
                intent_id: intent.id.clone(),
                scopes: vec![declared.clone()],
                reason: None,
                lease_seconds: 3600,
            })
            .expect("a declared key stays claimable");
        assert_eq!(claimed.claims.len(), 1);
        assert_eq!(claimed.claims[0].scope.key, "MERGE_MODE=replace");

        let found = service
            .query_work(WorkQuery {
                scope: Some(declared),
                ..Default::default()
            })
            .expect("a declared key stays queryable");
        assert!(found.iter().any(|item| item.intent.id == intent.id));

        // The same key with nothing declaring it is still the mistake it was.
        let error = service
            .query_work(WorkQuery {
                scope: Some(Scope::new("config", "OTHER_MODE=replace")),
                ..Default::default()
            })
            .expect_err("an undeclared restated operation is still refused");
        assert!(
            format!("{error:#}").starts_with("INVALID_INPUT:"),
            "{error:#}"
        );
    }

    /// `intent publish` and `conflicts check` take `KIND:KEY=OPERATION`, and
    /// an agent that learned that form repeats it when claiming. Stored
    /// literally, `symbol:PaymentService=replace` is a different symbol from
    /// `symbol:PaymentService`, so the overlap warning a claim exists to raise
    /// never fires. MCP and HTTP callers hand the service a structured key the
    /// CLI never parsed, which is why the service is what refuses it.
    #[test]
    fn a_claim_or_work_query_that_restates_an_operation_is_refused() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let register = |name: &str| {
            service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent
        };
        let publish = |agent: &Agent, operation: Operation| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: format!("{} task", agent.name),
                    summary: "Change PaymentService".into(),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(
                        Scope::new("symbol", "PaymentService"),
                        operation,
                    )],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
                .id
        };
        let claim = |agent: &Agent, intent_id: &str, keys: &[&str]| {
            service.claim_work(ClaimWorkRequest {
                agent_id: agent.id.clone(),
                intent_id: intent_id.to_string(),
                scopes: keys.iter().map(|key| Scope::new("symbol", *key)).collect(),
                reason: None,
                lease_seconds: 3600,
            })
        };
        let stripe = register("stripe-agent");
        let paypal = register("paypal-agent");
        let stripe_intent = publish(&stripe, Operation::Replace);
        let paypal_intent = publish(&paypal, Operation::Extend);
        claim(&stripe, &stripe_intent, &["PaymentService"]).unwrap();

        for restated in [
            "PaymentService=replace",
            "PaymentService=Extend",
            "PaymentService = remove",
        ] {
            // A valid scope alongside it must not be claimed on its own.
            let error = claim(&paypal, &paypal_intent, &["Ledger", restated]).unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.starts_with("INVALID_INPUT:"),
                "{restated}: {message}"
            );
            assert!(
                message.contains("`intent publish`") && message.contains("`conflicts check`"),
                "{restated}: the refusal says where operations are declared: {message}"
            );
            assert!(
                message.contains("'symbol:PaymentService'"),
                "{restated}: the refusal names the scope to claim instead: {message}"
            );

            let error = service
                .query_work(WorkQuery {
                    scope: Some(Scope::new("symbol", restated)),
                    ..WorkQuery::default()
                })
                .unwrap_err();
            assert!(
                format!("{error:#}").starts_with("INVALID_INPUT:"),
                "{restated}: {error:#}"
            );
        }
        let held: i64 = service
            .store
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM claims WHERE intent_id = ?1",
                [&paypal_intent],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            held, 0,
            "a refused claim stores nothing, not even its valid scopes"
        );

        // The scope the refusal points to is the one that overlaps.
        let outcome = claim(&paypal, &paypal_intent, &["PaymentService"]).unwrap();
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.kind == "overlapping_claim"),
            "{:?}",
            outcome.warnings
        );
    }

    /// `=` is ordinary key text unless an operation follows the last one, so
    /// these keys claim, match a work query and overlap exactly as written. A
    /// suffix that only resembles an operation, like `modified`, is not one.
    #[test]
    fn keys_containing_an_equals_sign_still_claim_query_and_overlap() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let scopes = [
            Scope::new("config", "FEATURE=on"),
            Scope::new("api", "GET /search?q=x"),
            Scope::new("api", "GET /items?sort=modified"),
        ];
        let mut outcomes = Vec::new();
        for name in ["first-agent", "second-agent"] {
            let agent = service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent;
            let intent = service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: format!("{name} task"),
                    summary: "Adjust search and its feature flag".into(),
                    rationale: None,
                    scopes: scopes
                        .iter()
                        .map(|scope| ScopeClaim::new(scope.clone(), Operation::Modify))
                        .collect(),
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent;
            outcomes.push(
                service
                    .claim_work(ClaimWorkRequest {
                        agent_id: agent.id,
                        intent_id: intent.id,
                        scopes: scopes.to_vec(),
                        reason: None,
                        lease_seconds: 3600,
                    })
                    .unwrap(),
            );
        }

        let claimed: Vec<&str> = outcomes[0]
            .claims
            .iter()
            .map(|claim| claim.scope.key.as_str())
            .collect();
        assert_eq!(
            claimed,
            ["FEATURE=on", "GET /search?q=x", "GET /items?sort=modified"]
        );
        for scope in &scopes {
            assert!(
                outcomes[1].warnings.iter().any(|warning| {
                    warning.kind == "overlapping_claim" && warning.scope.as_ref() == Some(scope)
                }),
                "{} must overlap: {:?}",
                scope.canonical(),
                outcomes[1].warnings
            );
        }

        let owners = service
            .query_work(WorkQuery {
                scope: Some(Scope::new("config", "FEATURE=on")),
                limit: 50,
                ..WorkQuery::default()
            })
            .unwrap();
        assert_eq!(owners.len(), 2);
    }

    #[test]
    fn conflict_identity_uses_canonical_scope_case() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let register = |name: &str| {
            service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent
        };
        let first = register("canonical-a");
        let second = register("canonical-b");
        let publish = |agent: &Agent, scope: Scope| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: format!("{} task", agent.name),
                    summary: format!("{} intent", agent.name),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(scope, Operation::Modify)],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
        };
        let first_intent = publish(&first, Scope::new("symbol", "PaymentService"));
        let second_intent = publish(&second, Scope::new("symbol", "paymentservice"));
        let claim = |agent_id: &str, intent_id: &str, scope: Scope| {
            service
                .claim_work(ClaimWorkRequest {
                    agent_id: agent_id.into(),
                    intent_id: intent_id.into(),
                    scopes: vec![scope],
                    reason: None,
                    lease_seconds: 3600,
                })
                .unwrap()
        };

        claim(
            &first.id,
            &first_intent.id,
            Scope::new("symbol", "PaymentService"),
        );
        let first_warning = claim(
            &second.id,
            &second_intent.id,
            Scope::new("symbol", "paymentservice"),
        );
        let repeated_warning = claim(
            &first.id,
            &first_intent.id,
            Scope::new("symbol", "PAYMENTSERVICE"),
        );

        assert_eq!(first_warning.warnings.len(), 1);
        assert_eq!(repeated_warning.warnings.len(), 1);
        assert_eq!(
            first_warning.warnings[0].id,
            repeated_warning.warnings[0].id
        );
        assert_eq!(
            service
                .list_conflicts(None)
                .unwrap()
                .into_iter()
                .filter(|conflict| conflict.kind == "overlapping_claim")
                .count(),
            1
        );
    }

    #[test]
    fn conflict_redetection_preserves_resolution_and_original_evidence() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let register = |name: &str| {
            service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent
        };
        let first = register("occurrence-a");
        let second = register("occurrence-b");
        let publish = |agent: &Agent, scope: Scope| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: format!("{} task", agent.name),
                    summary: format!("{} intent", agent.name),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(scope, Operation::Modify)],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
        };
        let first_intent = publish(&first, Scope::new("symbol", "PaymentService"));
        let second_intent = publish(&second, Scope::new("symbol", "paymentservice"));
        let claim = |agent: &Agent, intent: &Intent, scope: Scope| {
            service
                .claim_work(ClaimWorkRequest {
                    agent_id: agent.id.clone(),
                    intent_id: intent.id.clone(),
                    scopes: vec![scope],
                    reason: None,
                    lease_seconds: 3600,
                })
                .unwrap()
        };

        claim(
            &first,
            &first_intent,
            Scope::new("symbol", "PaymentService"),
        );
        let initial = claim(
            &second,
            &second_intent,
            Scope::new("symbol", "paymentservice"),
        )
        .warnings
        .remove(0);
        let first_message = service
            .coordinate_with_agent(CoordinateRequest {
                from_agent_id: first.id.clone(),
                to_agent_id: second.id.clone(),
                message: "Keep the shared semantic scope stable".into(),
                conflict_id: Some(initial.id.clone()),
                changeset_id: None,
            })
            .unwrap();
        let second_message = service
            .coordinate_with_agent(CoordinateRequest {
                from_agent_id: second.id.clone(),
                to_agent_id: first.id.clone(),
                message: "Agreed; sequence edits behind that scope".into(),
                conflict_id: Some(initial.id.clone()),
                changeset_id: None,
            })
            .unwrap();
        let approval = service
            .approve_conflict_resolution(
                &initial.id,
                ResolveConflictRequest {
                    agent_id: first.id.clone(),
                    resolution: "share the semantic scope".into(),
                    rationale: "agents agreed to sequence edits".into(),
                },
            )
            .unwrap();
        service
            .resolve_conflict_with_evidence(
                &initial.id,
                ResolveConflictRequest {
                    agent_id: second.id.clone(),
                    resolution: "share the semantic scope".into(),
                    rationale: "agents agreed to sequence edits".into(),
                },
                vec![first_message.id, second_message.id],
                vec![approval.approval_id],
            )
            .unwrap();

        let redetected = claim(
            &first,
            &first_intent,
            Scope::new("symbol", "PAYMENTSERVICE"),
        )
        .warnings
        .remove(0);
        assert_eq!(redetected.id, initial.id);
        assert_eq!(redetected.status, "RESOLVED");
        assert!(redetected.previously_settled);
        assert_eq!(redetected.scope, initial.scope);
        assert_eq!(redetected.evidence, initial.evidence);
        assert_eq!(redetected.detected_at, initial.detected_at);

        let occurrences = service.conflict_detections(&initial.id).unwrap();
        assert_eq!(occurrences.len(), 2);
        assert!(!occurrences[0].previously_settled);
        assert!(occurrences[1].previously_settled);
        assert_eq!(
            occurrences[1].scope,
            Some(Scope::new("symbol", "PAYMENTSERVICE"))
        );
        assert!(
            service
                .store
                .lock()
                .unwrap()
                .execute(
                    "UPDATE conflict_detections SET explanation = 'rewritten' WHERE id = ?1",
                    [&occurrences[0].id],
                )
                .is_err(),
            "conflict occurrence rows must be immutable"
        );
        let events = service.events(0, 1000).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    event.event_type == "conflict.detected" && event.entity_id == initial.id
                })
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    event.event_type == "conflict.redetected" && event.entity_id == initial.id
                })
                .count(),
            1
        );
    }

    #[test]
    fn scoped_query_applies_limit_after_semantic_filtering() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let agent = service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: "query-agent".into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent;
        let publish = |task: String, scope: Scope| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    summary: task.clone(),
                    task,
                    rationale: None,
                    scopes: vec![ScopeClaim::new(scope, Operation::Modify)],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
        };
        let target = publish("target work".into(), Scope::new("symbol", "PaymentService"));
        for index in 0..60 {
            publish(
                format!("unrelated work {index}"),
                Scope::new("symbol", format!("Unrelated{index}")),
            );
        }

        let results = service
            .query_work(WorkQuery {
                scope: Some(Scope::new("symbol", "PaymentService")),
                limit: 50,
                ..WorkQuery::default()
            })
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].intent.id, target.id);
    }

    #[test]
    fn query_work_plans_use_filter_and_scope_indexes() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let conn = service.store.lock().unwrap();
        let plan = |sql: &str, parameters: &[&dyn rusqlite::ToSql]| {
            let mut statement = conn.prepare(sql).unwrap();
            statement
                .query_map(parameters, |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join("\n")
        };
        let filtered = plan(
            "EXPLAIN QUERY PLAN
             SELECT i.id FROM intents i
             WHERE i.agent_id = ?1 AND i.status = ?2
             ORDER BY i.created_at DESC, i.id DESC LIMIT ?3",
            &[&"agt_example", &"IN_PROGRESS", &50_i64],
        );
        assert!(
            filtered.contains("idx_intents_agent_status_created"),
            "{filtered}"
        );

        let scoped = plan(
            "EXPLAIN QUERY PLAN
             SELECT i.id FROM intents i WHERE i.id IN (
               SELECT s.intent_id FROM intent_scopes s WHERE s.canonical_scope = ?1
               UNION
               SELECT c.intent_id FROM claims c WHERE c.canonical_scope = ?1
             ) ORDER BY i.created_at DESC, i.id DESC LIMIT ?2",
            &[&"symbol:paymentservice", &50_i64],
        );
        assert!(scoped.contains("idx_intent_scopes_canonical"), "{scoped}");
        assert!(scoped.contains("idx_claims_scope"), "{scoped}");
    }

    /// The exploit regression needs a shell, so it runs only on Unix. This
    /// exercises the rule it depends on everywhere: validation runs at the
    /// worktree root, and a directory inside the worktree is refused even
    /// though its fingerprint is identical.
    #[test]
    fn only_the_worktree_root_may_run_validation() {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path().join("worktree");
        let nested = root.join("packages").join("inner");
        std::fs::create_dir_all(&nested).expect("create nested directory");

        ensure_validation_root(&root, &root).expect("the root itself is allowed");
        // A relative spelling of the same directory is still the root.
        ensure_validation_root(&root.join("."), &root).expect("a dot segment still names the root");

        for inside in [nested.as_path(), root.join("packages").as_path()] {
            let error = ensure_validation_root(inside, &root)
                .expect_err("a directory inside the worktree must be refused");
            let message = format!("{error:#}");
            assert!(message.starts_with("INVALID_INPUT:"), "{message}");
            assert!(message.contains("worktree root"), "{message}");
        }

        let elsewhere = temp.path().join("other");
        std::fs::create_dir(&elsewhere).expect("create unrelated directory");
        ensure_validation_root(&elsewhere, &root)
            .expect_err("an unrelated directory must be refused");
    }

    fn quickwin_agent(service: &Foremerge, name: &str) -> Agent {
        service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: name.into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent
    }

    fn quickwin_publish(
        service: &Foremerge,
        agent: &Agent,
        summary: &str,
        scopes: Vec<ScopeClaim>,
    ) -> PublishIntentOutcome {
        service
            .publish_intent(PublishIntentRequest {
                intent_id: None,
                task_id: None,
                agent_id: agent.id.clone(),
                task: format!("{summary} task"),
                summary: summary.into(),
                rationale: None,
                scopes,
                depends_on: vec![],
                metadata: json!({}),
            })
            .unwrap()
    }

    /// I-080. A scope-less intent can be a legitimate planning placeholder,
    /// so it is published, but it is invisible to every scope comparison and
    /// the response has to say so. The negative control: one declared scope
    /// silences it.
    #[test]
    fn an_intent_without_scopes_is_published_with_a_warning() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let agent = quickwin_agent(&service, "planner");

        let scopeless = quickwin_publish(&service, &agent, "Plan the checkout rework", vec![]);
        assert_eq!(scopeless.intent.status, "INTENT");
        assert!(scopeless.intent.scopes.is_empty());
        assert_eq!(scopeless.warnings, vec![NO_SCOPES_WARNING.to_string()]);
        service
            .get_intent(&scopeless.intent.id)
            .expect("the scope-less intent is stored, not refused");

        let scoped = quickwin_publish(
            &service,
            &agent,
            "Extend the cart totals",
            vec![ScopeClaim::new(
                Scope::new("symbol", "CartTotals"),
                Operation::Extend,
            )],
        );
        assert!(scoped.warnings.is_empty(), "{:?}", scoped.warnings);

        // The warning says summary matching still applies, and it does: the
        // same summary published again by another agent is a duplicate.
        let other = quickwin_agent(&service, "second-planner");
        let again = quickwin_publish(&service, &other, "Plan the checkout rework", vec![]);
        assert_eq!(again.warnings, vec![NO_SCOPES_WARNING.to_string()]);
        let links_the_first = |conflict: &Conflict| {
            conflict.kind == "duplicate_work"
                && (conflict.target_intent_id == scopeless.intent.id
                    || conflict.source_intent_id.as_deref() == Some(scopeless.intent.id.as_str()))
        };
        assert!(
            again.conflicts.iter().any(links_the_first),
            "{:?}",
            again.conflicts
        );
    }

    /// I-066 and COR-1226. A member written with a dot keeps its class in both
    /// identities, and is the same scope as its `::` spelling; a namespace
    /// path, a module path, a PascalCase member and a file name keep the
    /// reading they always had.
    #[test]
    fn a_dotted_class_member_canonicalizes_as_class_and_member() {
        let canonical = |key: &str| Scope::new("symbol", key).canonical();
        let precise = |key: &str| Scope::new("symbol", key).precise();
        for (dotted, colons) in [
            (
                "CheckoutController.checkout",
                "CheckoutController::checkout",
            ),
            (
                "App.Http.CheckoutController.checkout",
                "App.Http.CheckoutController::checkout",
            ),
            (
                "app/http/CheckoutController.checkout",
                "app/http/CheckoutController::checkout",
            ),
            ("Billing::Report.render", "Billing::Report::render"),
            ("Report._render", "Report::_render"),
        ] {
            assert_eq!(canonical(dotted), canonical(colons), "{dotted}");
            assert_eq!(precise(dotted), precise(colons), "{dotted}");
        }
        assert_eq!(
            canonical("CheckoutController.checkout"),
            "symbol:checkoutcontroller::checkout"
        );
        assert_eq!(
            precise("App.Http.CheckoutController.checkout"),
            "symbol:app.http.checkoutcontroller::checkout"
        );
        assert_ne!(
            canonical("Cart.checkout"),
            canonical("CheckoutController.checkout")
        );
        for (unchanged, expected_canonical, expected_precise) in [
            (
                "App.Services.Report",
                "symbol:report",
                "symbol:app.services.report",
            ),
            (
                "com.example.Report",
                "symbol:report",
                "symbol:com.example.report",
            ),
            (
                "app.services.report",
                "symbol:report",
                "symbol:app.services.report",
            ),
            (
                "App\\Services\\Report::render",
                "symbol:report::render",
                "symbol:app.services.report::render",
            ),
            (
                "Report::render",
                "symbol:report::render",
                "symbol:report::render",
            ),
            (
                "CheckoutController.Checkout",
                "symbol:checkout",
                "symbol:checkoutcontroller.checkout",
            ),
            ("Checkout.ts", "symbol:ts", "symbol:checkout.ts"),
            ("README.md", "symbol:md", "symbol:readme.md"),
            (
                "CheckoutController",
                "symbol:checkoutcontroller",
                "symbol:checkoutcontroller",
            ),
        ] {
            assert_eq!(canonical(unchanged), expected_canonical, "{unchanged}");
            assert_eq!(precise(unchanged), expected_precise, "{unchanged}");
        }
        // Only symbols have members.
        assert_eq!(
            Scope::new("file", "CheckoutController.checkout").canonical(),
            "file:checkoutcontroller.checkout"
        );
    }

    /// The 0.6.0 warning is gone with the defect it described: a dotted
    /// member publishes and claims without a warning, and the key is stored
    /// exactly as written.
    #[test]
    fn a_dotted_member_key_is_stored_as_written_without_a_warning() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let agent = quickwin_agent(&service, "checkout-agent");
        let published = quickwin_publish(
            &service,
            &agent,
            "Modify checkout totals",
            vec![ScopeClaim::new(
                Scope::new("symbol", "CheckoutController.checkout"),
                Operation::Modify,
            )],
        );
        assert!(published.warnings.is_empty(), "{:?}", published.warnings);
        assert_eq!(
            published.intent.scopes[0].scope.key,
            "CheckoutController.checkout"
        );
        let claimed = service
            .claim_work(ClaimWorkRequest {
                agent_id: agent.id.clone(),
                intent_id: published.intent.id.clone(),
                scopes: vec![Scope::new("symbol", "CheckoutController.checkout")],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        assert_eq!(claimed.claims.len(), 1);
        assert_eq!(claimed.claims[0].scope.key, "CheckoutController.checkout");
        assert!(claimed.warnings.is_empty());
    }

    /// COR-1226. `CheckoutController.checkout` and
    /// `CheckoutController::checkout` name one method, so a replace against an
    /// extend on them is an asserted HIGH conflict, and live claims on the two
    /// spellings overlap.
    #[test]
    fn a_dotted_member_key_meets_the_double_colon_spelling_of_the_same_method() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let rewriter = quickwin_agent(&service, "rewriter");
        let extender = quickwin_agent(&service, "extender");
        let replace = quickwin_publish(
            &service,
            &rewriter,
            "Rewrite the checkout flow on the new payment provider",
            vec![ScopeClaim::new(
                Scope::new("symbol", "CheckoutController::checkout"),
                Operation::Replace,
            )],
        );
        let extend = quickwin_publish(
            &service,
            &extender,
            "Add gift card support to order totals",
            vec![ScopeClaim::new(
                Scope::new("symbol", "CheckoutController.checkout"),
                Operation::Extend,
            )],
        );
        let high: Vec<&Conflict> = extend
            .conflicts
            .iter()
            .filter(|conflict| conflict.severity == "HIGH")
            .collect();
        assert_eq!(high.len(), 1, "{:?}", extend.conflicts);
        assert_eq!(high[0].evidence["asserted"], json!(true), "{:?}", high[0]);
        let related = extend
            .related_work
            .iter()
            .find(|work| work.intent_id == replace.intent.id)
            .expect("the replace is related work");
        assert!(related.asserted, "{related:?}");

        service
            .claim_work(ClaimWorkRequest {
                agent_id: rewriter.id.clone(),
                intent_id: replace.intent.id.clone(),
                scopes: vec![Scope::new("symbol", "CheckoutController::checkout")],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        let claimed = service
            .claim_work(ClaimWorkRequest {
                agent_id: extender.id.clone(),
                intent_id: extend.intent.id.clone(),
                scopes: vec![Scope::new("symbol", "CheckoutController.checkout")],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        assert_eq!(claimed.warnings.len(), 1, "{:?}", claimed.warnings);
    }

    /// COR-1226, the independent-intent negative control. `Cart.checkout` and
    /// `CheckoutController.checkout` are different methods that share only
    /// their member name. Reading the dot as a namespace separator reduced both
    /// to `checkout`, so they met; with the class kept they do not.
    #[test]
    fn dotted_members_of_different_classes_do_not_meet_on_the_member_name() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let cart = quickwin_agent(&service, "cart-agent");
        let checkout = quickwin_agent(&service, "checkout-agent");
        let cart_intent = quickwin_publish(
            &service,
            &cart,
            "Rewrite basket persistence on the session store",
            vec![ScopeClaim::new(
                Scope::new("symbol", "Cart.checkout"),
                Operation::Replace,
            )],
        );
        let checkout_intent = quickwin_publish(
            &service,
            &checkout,
            "Add gift card support to order totals",
            vec![ScopeClaim::new(
                Scope::new("symbol", "CheckoutController.checkout"),
                Operation::Extend,
            )],
        );
        assert!(
            checkout_intent.conflicts.is_empty(),
            "{:?}",
            checkout_intent.conflicts
        );
        assert!(
            !checkout_intent
                .related_work
                .iter()
                .any(|work| work.intent_id == cart_intent.intent.id),
            "{:?}",
            checkout_intent.related_work
        );

        service
            .claim_work(ClaimWorkRequest {
                agent_id: cart.id.clone(),
                intent_id: cart_intent.intent.id.clone(),
                scopes: vec![Scope::new("symbol", "Cart.checkout")],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        let claimed = service
            .claim_work(ClaimWorkRequest {
                agent_id: checkout.id.clone(),
                intent_id: checkout_intent.intent.id.clone(),
                scopes: vec![Scope::new("symbol", "CheckoutController.checkout")],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        assert!(claimed.warnings.is_empty(), "{:?}", claimed.warnings);
    }

    /// I-062 and I-020. The persisted read and the what-if comparison say
    /// which they are, and every open-conflict list says which ledger state
    /// it reflects, consistently across check_conflicts, intent show and
    /// status, and moving only when the ledger does.
    #[test]
    fn conflict_reads_say_whether_ids_are_durable_and_which_ledger_state_they_reflect() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let stripe = quickwin_agent(&service, "stripe-agent");
        let paypal = quickwin_agent(&service, "paypal-agent");
        let replace = quickwin_publish(
            &service,
            &stripe,
            "Replace PaymentService with Stripe",
            vec![ScopeClaim::new(
                Scope::new("symbol", "PaymentService"),
                Operation::Replace,
            )],
        );
        let extend = quickwin_publish(
            &service,
            &paypal,
            "Extend PaymentService with PayPal",
            vec![ScopeClaim::new(
                Scope::new("symbol", "PaymentService"),
                Operation::Extend,
            )],
        );
        assert!(!extend.conflicts.is_empty());
        let latest = || -> i64 {
            let conn = service.store.lock().unwrap();
            conn.query_row("SELECT MAX(seq) FROM events", [], |row| row.get(0))
                .unwrap()
        };

        let persisted = service
            .check_conflicts(ConflictCheckRequest {
                agent_id: None,
                intent_id: Some(replace.intent.id.clone()),
                intent: None,
                scopes: vec![],
            })
            .unwrap();
        assert!(!persisted.ephemeral);
        assert!(!persisted.conflicts.is_empty());
        assert!(persisted.conflicts.iter().all(|c| c.id.starts_with("cfl_")));
        assert_eq!(persisted.as_of_event, latest());
        let again = service
            .check_conflicts(ConflictCheckRequest {
                agent_id: None,
                intent_id: Some(replace.intent.id.clone()),
                intent: None,
                scopes: vec![],
            })
            .unwrap();
        assert_eq!(again.as_of_event, persisted.as_of_event);

        let hybrid = service
            .check_conflicts(ConflictCheckRequest {
                agent_id: None,
                intent_id: Some(replace.intent.id.clone()),
                intent: None,
                scopes: vec![ScopeClaim::new(
                    Scope::new("symbol", "PaymentService"),
                    Operation::Remove,
                )],
            })
            .unwrap();
        assert!(hybrid.ephemeral);
        assert!(!hybrid.conflicts.is_empty());
        assert!(hybrid.conflicts.iter().all(|c| c.id.starts_with("eph_")));
        assert_eq!(hybrid.as_of_event, persisted.as_of_event);
        let adhoc = service
            .check_conflicts(ConflictCheckRequest {
                agent_id: None,
                intent_id: None,
                intent: Some("Remove PaymentService".into()),
                scopes: vec![ScopeClaim::new(
                    Scope::new("symbol", "PaymentService"),
                    Operation::Remove,
                )],
            })
            .unwrap();
        assert!(adhoc.ephemeral);

        let shown = service.show_intent(&replace.intent.id).unwrap();
        assert_eq!(shown.open_conflicts.as_of_event, persisted.as_of_event);
        assert_eq!(service.status().unwrap().as_of_event, persisted.as_of_event);

        // A write that changes the conflict state moves the marker, and the
        // write's own response already reflects it.
        service
            .claim_work(ClaimWorkRequest {
                agent_id: stripe.id.clone(),
                intent_id: replace.intent.id.clone(),
                scopes: vec![Scope::new("symbol", "PaymentService")],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        let started = service.start_work(&stripe.id, &replace.intent.id).unwrap();
        let snapshot = started.open_conflicts.expect("start_work snapshot");
        assert_eq!(snapshot.as_of_event, latest());
        assert!(snapshot.as_of_event > persisted.as_of_event);
        let after = service
            .check_conflicts(ConflictCheckRequest {
                agent_id: None,
                intent_id: Some(replace.intent.id.clone()),
                intent: None,
                scopes: vec![],
            })
            .unwrap();
        assert_eq!(after.as_of_event, snapshot.as_of_event);
    }

    fn stopped_work_agent(service: &Foremerge, name: &str) -> Agent {
        service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: name.into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent
    }

    fn stopped_work_publish(
        service: &Foremerge,
        agent: &Agent,
        summary: &str,
        scope: Scope,
        operation: Operation,
    ) -> PublishIntentOutcome {
        service
            .publish_intent(PublishIntentRequest {
                intent_id: None,
                task_id: None,
                agent_id: agent.id.clone(),
                task: summary.into(),
                summary: summary.into(),
                rationale: None,
                scopes: vec![ScopeClaim::new(scope, operation)],
                depends_on: vec![],
                metadata: json!({}),
            })
            .unwrap()
    }

    /// Backdate one agent's heartbeat, and the activity on every intent it
    /// owns, past the stale window: it stopped calling Foremerge without
    /// closing anything, as a finished session does.
    fn stopped_work_silence(service: &Foremerge, agent: &Agent) {
        let long_ago =
            (Utc::now() - chrono::Duration::seconds(AGENT_STALE_AFTER_SECONDS * 2)).to_rfc3339();
        let conn = service.store.lock().unwrap();
        conn.execute(
            "UPDATE agents SET last_seen_at = ?1 WHERE id = ?2",
            params![long_ago, agent.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE intents SET updated_at = ?1 WHERE agent_id = ?2",
            params![long_ago, agent.id],
        )
        .unwrap();
    }

    /// Backdate everything that counts as activity on one intent past the
    /// stale window, leaving its agent's own heartbeat alone: nothing has
    /// happened on this intent for hours, whatever its agent did elsewhere.
    fn stopped_work_idle(service: &Foremerge, intent_id: &str) {
        let long_ago =
            (Utc::now() - chrono::Duration::seconds(AGENT_STALE_AFTER_SECONDS * 2)).to_rfc3339();
        let conn = service.store.lock().unwrap();
        for sql in [
            "UPDATE intents SET updated_at = ?1 WHERE id = ?2",
            "UPDATE claims SET created_at = ?1, lease_expires_at = ?1 WHERE intent_id = ?2",
            "UPDATE assessments SET created_at = ?1 WHERE intent_id = ?2",
            "UPDATE changesets SET created_at = ?1 WHERE intent_id = ?2",
        ] {
            conn.execute(sql, params![long_ago, intent_id]).unwrap();
        }
    }

    /// An agent can stay busy on one intent while another of its intents sits
    /// untouched. Measured per agent, the untouched one read as live for as
    /// long as its agent did anything at all, so every later intent on its
    /// scopes recorded an advisory against work nobody was doing.
    #[test]
    fn an_idle_intent_of_a_busy_agent_is_stopped_work() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let busy = stopped_work_agent(&service, "busy-elsewhere");
        let newcomer = stopped_work_agent(&service, "newcomer");
        let voice = || Scope::new("file", "src/voice.rs");

        let idle = stopped_work_publish(
            &service,
            &busy,
            "Tune the voice loop",
            voice(),
            Operation::Modify,
        )
        .intent;
        stopped_work_idle(&service, &idle.id);
        // The same agent is busy on something else, right now.
        let elsewhere = stopped_work_publish(
            &service,
            &busy,
            "Reword the billing email",
            Scope::new("file", "src/billing_email.rs"),
            Operation::Modify,
        )
        .intent;
        service
            .claim_work(ClaimWorkRequest {
                agent_id: busy.id.clone(),
                intent_id: elsewhere.id.clone(),
                scopes: vec![Scope::new("file", "src/billing_email.rs")],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();

        let published = stopped_work_publish(
            &service,
            &newcomer,
            "Log voice errors",
            voice(),
            Operation::Modify,
        );
        let entry = published
            .related_work
            .iter()
            .find(|related| related.intent_id == idle.id)
            .expect("the idle intent is listed");
        assert!(
            entry.owner_stopped_since.is_some(),
            "an intent nobody has touched for hours is stopped, however busy its agent is elsewhere"
        );
        assert_eq!(
            stopped_work_conflicts_between(&service, &published.intent.id, &idle.id),
            0,
            "an advisory finding against an idle intent is not recorded"
        );
        assert!(!published.assessment_required);

        // Activity on the intent itself is what brings it back.
        service
            .record_assessment(RecordAssessmentRequest {
                agent_id: busy.id.clone(),
                intent_id: idle.id.clone(),
                related_intent_id: published.intent.id.clone(),
                verdict: AssessmentVerdict::Compatible,
                rationale: "different functions in the same file".into(),
                action: AssessmentAction::Proceeding,
            })
            .unwrap();
        assert!(
            stopped_work_conflicts_between(&service, &published.intent.id, &idle.id) > 0,
            "an assessment on the idle intent is activity on it, so the skipped finding is recorded"
        );
    }

    fn stopped_work_conflicts_between(service: &Foremerge, a: &str, b: &str) -> i64 {
        let conn = service.store.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM conflicts
             WHERE (source_intent_id = ?1 AND target_intent_id = ?2)
                OR (source_intent_id = ?2 AND target_intent_id = ?1)",
            params![a, b],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn stopped_work_detections_between(service: &Foremerge, a: &str, b: &str) -> i64 {
        let conn = service.store.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM conflict_detections d JOIN conflicts c ON c.id = d.conflict_id
             WHERE (c.source_intent_id = ?1 AND c.target_intent_id = ?2)
                OR (c.source_intent_id = ?2 AND c.target_intent_id = ?1)",
            params![a, b],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// A session that finishes without closing its intent leaves it reading as
    /// in progress forever. Every later intent on the same file then recorded a
    /// conflict against work nobody was doing, until one repository held 3,896
    /// open conflicts of which 98% had no live agent on either side.
    ///
    /// The positive fixture is the live overlapping intent, which must still
    /// conflict. The negative control is the independent intent, which must
    /// not appear at all.
    #[test]
    fn an_advisory_finding_against_stopped_work_waits_for_its_owner_to_return() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let finished = stopped_work_agent(&service, "finished-session");
        let busy = stopped_work_agent(&service, "busy-session");
        let newcomer = stopped_work_agent(&service, "newcomer");
        let voice = || Scope::new("file", "src/voice.rs");

        let abandoned = stopped_work_publish(
            &service,
            &finished,
            "Tune the voice loop",
            voice(),
            Operation::Modify,
        )
        .intent;
        let independent = stopped_work_publish(
            &service,
            &finished,
            "Reword the billing email",
            Scope::new("file", "src/billing_email.rs"),
            Operation::Modify,
        )
        .intent;
        stopped_work_silence(&service, &finished);
        let live = stopped_work_publish(
            &service,
            &busy,
            "Add a voice timeout",
            voice(),
            Operation::Modify,
        )
        .intent;

        let published = stopped_work_publish(
            &service,
            &newcomer,
            "Log voice errors",
            voice(),
            Operation::Modify,
        );
        let mine = published.intent.id.clone();

        assert!(
            stopped_work_conflicts_between(&service, &mine, &live.id) > 0,
            "overlapping live work must still be recorded as a conflict"
        );
        assert!(
            published
                .conflicts
                .iter()
                .all(|conflict| conflict.severity != "HIGH"),
            "this fixture is the advisory case; HIGH has its own test"
        );
        assert_eq!(
            stopped_work_conflicts_between(&service, &mine, &abandoned.id),
            0,
            "an advisory finding against work whose owner has stopped must not be recorded"
        );
        assert_eq!(
            stopped_work_conflicts_between(&service, &mine, &independent.id),
            0,
            "independent work never conflicts"
        );
        assert!(
            published
                .related_work
                .iter()
                .all(|related| related.intent_id != independent.id),
            "independent work is not related work"
        );
        // Stopped work is still listed, last, so that an agent continuing it
        // adopts it instead of duplicating it. It asks for no assessment.
        let entry = |intent_id: &str| {
            published
                .related_work
                .iter()
                .find(|related| related.intent_id == intent_id)
                .expect("overlapping work is listed")
        };
        assert!(entry(&live.id).owner_stopped_since.is_none());
        assert!(entry(&abandoned.id).owner_stopped_since.is_some());
        assert_eq!(
            published.related_work.last().unwrap().intent_id,
            abandoned.id,
            "stopped work sorts after live work"
        );
        assert!(published.assessment_required, "the live entry needs one");

        // A what-if check predicts what publishing would record.
        let what_if = service
            .check_conflicts(ConflictCheckRequest {
                agent_id: None,
                intent_id: None,
                intent: Some("Rework voice retries".into()),
                scopes: vec![ScopeClaim::new(voice(), Operation::Modify)],
            })
            .unwrap();
        assert!(
            what_if
                .conflicts
                .iter()
                .all(|conflict| conflict.target_intent_id != abandoned.id),
            "{:?}",
            what_if.conflicts
        );
        assert!(
            what_if
                .conflicts
                .iter()
                .any(|conflict| conflict.target_intent_id == live.id)
        );
        assert_eq!(what_if.stopped_work, vec![abandoned.id.clone()]);

        // The owner was only heads-down. Its next call brings the pair back.
        service
            .claim_work(ClaimWorkRequest {
                agent_id: finished.id.clone(),
                intent_id: abandoned.id.clone(),
                scopes: vec![voice()],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        assert!(
            stopped_work_conflicts_between(&service, &mine, &abandoned.id) > 0,
            "a returning owner must learn of the work published while it was silent"
        );
        assert_eq!(
            stopped_work_conflicts_between(&service, &mine, &independent.id),
            0,
            "the return must not invent a conflict for independent work"
        );
        let observed = stopped_work_detections_between(&service, &mine, &abandoned.id);
        service.start_work(&finished.id, &abandoned.id).unwrap();
        assert_eq!(
            stopped_work_detections_between(&service, &mine, &abandoned.id),
            observed,
            "an agent that is already back must not re-detect on every call"
        );
    }

    /// HIGH findings gate acceptance, so they are recorded whoever owns the
    /// other side. Skipping one because its owner fell silent would let the
    /// first agent to finish land over work that was only paused.
    #[test]
    fn a_blocking_finding_against_stopped_work_is_still_recorded() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let finished = stopped_work_agent(&service, "finished-session");
        let newcomer = stopped_work_agent(&service, "newcomer");
        let payments = || Scope::new("symbol", "PaymentService");

        let abandoned = stopped_work_publish(
            &service,
            &finished,
            "Replace PaymentService with StripePaymentService",
            payments(),
            Operation::Replace,
        )
        .intent;
        stopped_work_silence(&service, &finished);

        let published = stopped_work_publish(
            &service,
            &newcomer,
            "Add PayPal support to PaymentService",
            payments(),
            Operation::Extend,
        );
        assert!(
            published
                .conflicts
                .iter()
                .any(|conflict| conflict.severity == "HIGH"
                    && conflict.status == "OPEN"
                    && (conflict.target_intent_id == abandoned.id
                        || conflict.source_intent_id.as_deref() == Some(abandoned.id.as_str()))),
            "a HIGH finding must be recorded even against stopped work: {:?}",
            published.conflicts
        );
        assert!(
            published.assessment_required,
            "a recorded HIGH conflict is real until someone settles it, stopped owner or not"
        );
    }

    /// Adoption is the other way stopped work comes back, and the adopter needs
    /// the same picture a returning owner gets.
    #[test]
    fn adopting_stopped_work_records_the_findings_it_missed() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let finished = stopped_work_agent(&service, "finished-session");
        let newcomer = stopped_work_agent(&service, "newcomer");
        let rescuer = stopped_work_agent(&service, "rescuer");
        let voice = || Scope::new("file", "src/voice.rs");

        let abandoned = stopped_work_publish(
            &service,
            &finished,
            "Tune the voice loop",
            voice(),
            Operation::Modify,
        )
        .intent;
        stopped_work_silence(&service, &finished);
        let mine = stopped_work_publish(
            &service,
            &newcomer,
            "Log voice errors",
            voice(),
            Operation::Modify,
        )
        .intent;
        assert_eq!(
            stopped_work_conflicts_between(&service, &mine.id, &abandoned.id),
            0
        );

        service
            .adopt_intent(
                &rescuer.id,
                &abandoned.id,
                "owner finished without closing",
                false,
            )
            .unwrap();
        assert!(
            stopped_work_conflicts_between(&service, &mine.id, &abandoned.id) > 0,
            "the adopter must see the overlap recorded against the work it took on"
        );
    }

    /// Agents on one repository published sixteen keys as
    /// `file:<path>:modify` and the like, which never meet the path itself.
    /// Publish and claim name the key that was meant without refusing or
    /// rewriting it; a symbol method and a plain path stay silent.
    #[test]
    fn a_key_ending_with_an_operation_warns_on_publish_and_claim_without_being_rewritten() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let agent = quickwin_agent(&service, "extension-agent");
        let expected = "scope `file:ChromeExtension/src/content.js:modify` ends with an operation, which is read as part of the key, so it never meets `file:ChromeExtension/src/content.js`; declare `file:ChromeExtension/src/content.js` with the operation `modify` in its own field (on the CLI, `file:ChromeExtension/src/content.js=modify`)";

        let published = quickwin_publish(
            &service,
            &agent,
            "Change the content script",
            vec![
                ScopeClaim::new(
                    Scope::new("file", "ChromeExtension/src/content.js:modify"),
                    Operation::Modify,
                ),
                ScopeClaim::new(Scope::new("symbol", "Cart::remove"), Operation::Modify),
                ScopeClaim::new(
                    Scope::new("file", "ChromeExtension/src/background.js"),
                    Operation::Modify,
                ),
            ],
        );
        assert_eq!(published.warnings, vec![expected.to_string()]);
        assert_eq!(
            published.intent.scopes[0].scope.key,
            "ChromeExtension/src/content.js:modify"
        );

        let claimed = service
            .claim_work(ClaimWorkRequest {
                agent_id: agent.id.clone(),
                intent_id: published.intent.id.clone(),
                scopes: vec![
                    Scope::new("file", "ChromeExtension/src/content.js:modify"),
                    Scope::new("symbol", "Cart::remove"),
                    Scope::new("file", "ChromeExtension/src/background.js"),
                ],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        assert_eq!(claimed.claims.len(), 3);
        assert_eq!(claimed.scope_warnings, vec![expected.to_string()]);
        assert!(claimed.warnings.is_empty());
    }

    /// Publish, claim and start one intent on `scope`, ready to be marked.
    fn waiting_work_in_progress(
        service: &Foremerge,
        agent: &Agent,
        summary: &str,
        scope: Scope,
    ) -> Intent {
        let intent =
            stopped_work_publish(service, agent, summary, scope.clone(), Operation::Modify).intent;
        service
            .claim_work(ClaimWorkRequest {
                agent_id: agent.id.clone(),
                intent_id: intent.id.clone(),
                scopes: vec![scope],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        service.start_work(&agent.id, &intent.id).unwrap()
    }

    /// Lapse every claim on one intent, as an hour-long lease does.
    fn waiting_work_lapse_claims(service: &Foremerge, intent_id: &str) {
        let long_ago =
            (Utc::now() - chrono::Duration::seconds(AGENT_STALE_AFTER_SECONDS * 2)).to_rfc3339();
        let conn = service.store.lock().unwrap();
        conn.execute(
            "UPDATE claims SET lease_expires_at = ?1 WHERE intent_id = ?2",
            params![long_ago, intent_id],
        )
        .unwrap();
    }

    fn error_text(error: anyhow::Error) -> String {
        format!("{error:#}")
    }

    /// Finished work left open for a person to review read as stopped once
    /// its lease lapsed and its agent went quiet: findings below HIGH against
    /// it were dropped and anyone could adopt it. Marked as waiting, it reads
    /// as finished work instead, and stays that way however long the person
    /// takes. Resuming ends the wait, after which the ordinary rule applies.
    #[test]
    fn work_marked_as_waiting_on_a_human_is_never_stopped_work() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let finished = stopped_work_agent(&service, "finished-session");
        let newcomer = stopped_work_agent(&service, "newcomer");
        let rescuer = stopped_work_agent(&service, "rescuer");
        let voice = || Scope::new("file", "src/voice.rs");

        let waiting = waiting_work_in_progress(&service, &finished, "Tune the voice loop", voice());
        let marked = service
            .mark_waiting(&finished.id, &waiting.id, "  review of pull request 61  ")
            .unwrap();
        let view = marked.waiting_on_human.expect("the mark is shown at once");
        assert_eq!(view.source, WaitingSource::Marked);
        assert_eq!(view.reason, "review of pull request 61");
        assert_eq!(marked.intent.status, "IN_PROGRESS", "the status is kept");

        // The session ends: its lease lapses and nothing happens on the work.
        waiting_work_lapse_claims(&service, &waiting.id);
        stopped_work_silence(&service, &finished);

        let published = stopped_work_publish(
            &service,
            &newcomer,
            "Log voice errors",
            voice(),
            Operation::Modify,
        );
        let entry = published
            .related_work
            .iter()
            .find(|related| related.intent_id == waiting.id)
            .expect("waiting work is listed");
        assert!(entry.owner_stopped_since.is_none(), "{entry:?}");
        assert_eq!(
            entry
                .waiting_on_human
                .as_ref()
                .map(|view| view.reason.as_str()),
            Some("review of pull request 61")
        );
        assert!(
            stopped_work_conflicts_between(&service, &published.intent.id, &waiting.id) > 0,
            "a finding against waiting work is recorded, not dropped"
        );
        assert!(published.assessment_required);
        assert!(
            published
                .next
                .as_deref()
                .is_some_and(|next| next.contains("waiting_on_human")),
            "{:?}",
            published.next
        );

        // Nobody can take it from under its reviewer.
        let refused = error_text(
            service
                .adopt_intent(&rescuer.id, &waiting.id, "looks abandoned", false)
                .unwrap_err(),
        );
        assert!(refused.starts_with("FORBIDDEN:"), "{refused}");
        assert!(refused.contains("waiting on a person"), "{refused}");
        assert!(refused.contains("review of pull request 61"), "{refused}");

        // Status keeps it in view, attended, with how long it has waited.
        let report = service.status().unwrap();
        let group = report
            .intents
            .iter()
            .find(|group| group.status == "IN_PROGRESS")
            .expect("an IN_PROGRESS group");
        assert_eq!(group.waiting_on_human, 1);
        assert_eq!(group.stranded, 0);
        let listed = group
            .intents
            .iter()
            .find(|intent| intent.id == waiting.id)
            .expect("waiting work is listed");
        assert!(!listed.stranded);
        assert!(
            listed
                .waiting_on_human
                .as_ref()
                .is_some_and(|view| view.waited_seconds >= 0)
        );
        assert!(
            report.conflicts.iter().any(|conflict| {
                conflict.target_intent_id == waiting.id
                    || conflict.source_intent_id.as_deref() == Some(waiting.id.as_str())
            }),
            "a conflict with waiting work is listed, not counted as stopped work"
        );

        // Its owner picks it up again. The wait ends; the work is live.
        let resumed = service.resume_work(&finished.id, &waiting.id).unwrap();
        assert!(resumed.waiting_on_human.is_none());
        assert!(resumed.owner_stopped_since.is_none());

        // Left alone after resuming, it is ordinary open work, which can stop
        // and then be adopted.
        stopped_work_silence(&service, &finished);
        let shown = service.show_intent(&waiting.id).unwrap();
        assert!(shown.waiting_on_human.is_none());
        assert!(shown.owner_stopped_since.is_some());
        service
            .adopt_intent(
                &rescuer.id,
                &waiting.id,
                "owner finished without closing",
                false,
            )
            .expect("resumed work that stopped again is adoptable");
    }

    /// The transitions the mark refuses, and the one claim_work makes.
    #[test]
    fn marking_work_as_waiting_is_for_its_owner_and_for_started_work() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let owner = stopped_work_agent(&service, "owner");
        let other = stopped_work_agent(&service, "other");
        let voice = || Scope::new("file", "src/voice.rs");

        let unstarted = stopped_work_publish(
            &service,
            &owner,
            "Plan voice work",
            voice(),
            Operation::Modify,
        )
        .intent;
        let refused = error_text(
            service
                .mark_waiting(&owner.id, &unstarted.id, "review")
                .unwrap_err(),
        );
        assert!(refused.starts_with("INVALID_TRANSITION:"), "{refused}");

        let started = waiting_work_in_progress(&service, &owner, "Tune the voice loop", voice());
        let refused = error_text(
            service
                .mark_waiting(&owner.id, &started.id, "  ")
                .unwrap_err(),
        );
        assert!(refused.starts_with("INVALID_INPUT:"), "{refused}");
        let refused = error_text(
            service
                .mark_waiting(&other.id, &started.id, "review")
                .unwrap_err(),
        );
        assert!(refused.starts_with("FORBIDDEN:"), "{refused}");
        let refused = error_text(service.resume_work(&owner.id, &started.id).unwrap_err());
        assert!(
            refused.starts_with("INVALID_TRANSITION:"),
            "nothing to resume: {refused}"
        );
        assert!(
            service
                .show_intent(&started.id)
                .unwrap()
                .waiting_on_human
                .is_none(),
            "refused marks change nothing"
        );

        service
            .mark_waiting(&owner.id, &started.id, "review")
            .unwrap();
        let refused = error_text(service.resume_work(&other.id, &started.id).unwrap_err());
        assert!(refused.starts_with("FORBIDDEN:"), "{refused}");
        assert!(
            service
                .show_intent(&started.id)
                .unwrap()
                .waiting_on_human
                .is_some()
        );

        // Claiming again is picking the work up again.
        service
            .claim_work(ClaimWorkRequest {
                agent_id: owner.id.clone(),
                intent_id: started.id.clone(),
                scopes: vec![voice()],
                reason: None,
                lease_seconds: 3600,
            })
            .unwrap();
        assert!(
            service
                .show_intent(&started.id)
                .unwrap()
                .waiting_on_human
                .is_none()
        );
        let resumed_by: String = {
            let conn = service.store.lock().unwrap();
            conn.query_row(
                "SELECT payload_json FROM events WHERE entity_id = ?1
                 AND event_type = 'intent.resumed' ORDER BY seq DESC LIMIT 1",
                [&started.id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(resumed_by.contains("claim_work"), "{resumed_by}");

        // A discarded intent is no longer waiting, whatever its last mark.
        service
            .mark_waiting(&owner.id, &started.id, "review")
            .unwrap();
        service
            .discard_work(&owner.id, &started.id, "superseded")
            .unwrap();
        assert!(
            service
                .show_intent(&started.id)
                .unwrap()
                .waiting_on_human
                .is_none()
        );
    }

    /// Liveness is per intent, and the activity that keeps one live is work
    /// on it: claims and renewals, assessments, ChangeSets and validation
    /// runs. Calls about other things are not, so a keepalive loop that only
    /// sends messages, or an agent busy on another intent, lets an untouched
    /// intent stop.
    #[test]
    fn a_renewed_claim_keeps_an_intent_live_and_a_message_does_not() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let owner = stopped_work_agent(&service, "owner");
        let other = stopped_work_agent(&service, "other");
        let voice = || Scope::new("file", "src/voice.rs");
        let intent = waiting_work_in_progress(&service, &owner, "Tune the voice loop", voice());
        let stopped = |service: &Foremerge| {
            let conn = service.store.lock().unwrap();
            owner_stopped_since(&conn, &intent.id).unwrap()
        };
        assert!(stopped(&service).is_none(), "fresh work is live");

        waiting_work_lapse_claims(&service, &intent.id);
        stopped_work_silence(&service, &owner);
        assert!(stopped(&service).is_some());

        // A message keeps the agent's heartbeat, not the intent.
        service
            .coordinate_with_agent(CoordinateRequest {
                from_agent_id: owner.id.clone(),
                to_agent_id: other.id.clone(),
                conflict_id: None,
                changeset_id: None,
                message: "still here".into(),
            })
            .unwrap();
        assert!(
            stopped(&service).is_some(),
            "a keepalive message is not work on the intent"
        );

        // Renewing the claim is, and it outlasts the lease it renews.
        service
            .claim_work(ClaimWorkRequest {
                agent_id: owner.id.clone(),
                intent_id: intent.id.clone(),
                scopes: vec![voice()],
                reason: None,
                lease_seconds: 60,
            })
            .unwrap();
        waiting_work_lapse_claims(&service, &intent.id);
        assert!(
            stopped(&service).is_none(),
            "a renewal is activity even after its own lease has lapsed"
        );
    }

    fn notices_publish(
        service: &Foremerge,
        agent: &Agent,
        summary: &str,
        scopes: Vec<ScopeClaim>,
    ) -> Intent {
        service
            .publish_intent(PublishIntentRequest {
                intent_id: None,
                task_id: None,
                agent_id: agent.id.clone(),
                task: format!("{}-task", agent.name),
                summary: summary.into(),
                rationale: None,
                scopes,
                depends_on: vec![],
                metadata: json!({}),
            })
            .unwrap()
            .intent
    }

    fn notices_claim_and_start(service: &Foremerge, agent: &Agent, intent: &Intent) -> Intent {
        service
            .claim_work(ClaimWorkRequest {
                agent_id: agent.id.clone(),
                intent_id: intent.id.clone(),
                scopes: intent
                    .scopes
                    .iter()
                    .map(|claim| claim.scope.clone())
                    .collect(),
                reason: None,
                lease_seconds: 600,
            })
            .unwrap();
        service.start_work(&agent.id, &intent.id).unwrap()
    }

    fn events_of_type(service: &Foremerge, event_type: &str) -> Vec<Event> {
        service
            .events(0, 100_000)
            .unwrap()
            .into_iter()
            .filter(|event| event.event_type == event_type)
            .collect()
    }

    /// An operator acceptance of work that has no check to run, the path a
    /// repository without registered checks takes.
    fn operator_accept(service: &Foremerge, changeset_id: &str) -> Result<ChangeSet> {
        service.accept_changeset(
            changeset_id,
            AcceptRequest {
                git_ref: None,
                allow_high_conflicts: false,
                allow_unverified: true,
                override_reason: Some("this test repository has no checks".into()),
            },
        )
    }

    fn payments_scope(operation: Operation) -> ScopeClaim {
        ScopeClaim::new(Scope::new("symbol", "PaymentService"), operation)
    }

    /// Before I-015, work that started and was accepted past an open finding
    /// its owner never assessed left no trace. This failed on the 0.7.0 code:
    /// no `intent.proceeded_past_findings` event.
    #[test]
    fn proceeding_past_a_finding_is_on_record() {
        let temp = tempfile::tempdir().unwrap();
        committed_repository(temp.path());
        let service = Foremerge::new(Store::in_memory().unwrap());
        let lander = register(&service, "lander");
        let neighbour = register(&service, "neighbour");
        let theirs = notices_publish(
            &service,
            &neighbour,
            "Log payment retries",
            vec![payments_scope(Operation::Modify)],
        );
        notices_claim_and_start(&service, &neighbour, &theirs);
        let mine = notices_publish(
            &service,
            &lander,
            "Tidy payment errors",
            vec![payments_scope(Operation::Modify)],
        );
        // The lander saw related_work and went ahead without an assessment.
        notices_claim_and_start(&service, &lander, &mine);
        let changeset = service
            .publish_changeset(changeset_request(&lander, &mine, temp.path()))
            .unwrap();
        operator_accept(&service, &changeset.id).unwrap();

        let proceeded = events_of_type(&service, "intent.proceeded_past_findings");
        assert_eq!(
            proceeded.len(),
            2,
            "start_work and accept_changeset each proceeded past the finding: {proceeded:?}"
        );
        assert!(
            service.inbox(&neighbour.id).unwrap().is_empty(),
            "landing writes no coordination message"
        );
    }

    fn assess(service: &Foremerge, agent: &Agent, intent: &Intent, related: &Intent) {
        service
            .record_assessment(RecordAssessmentRequest {
                agent_id: agent.id.clone(),
                intent_id: intent.id.clone(),
                related_intent_id: related.id.clone(),
                verdict: AssessmentVerdict::Compatible,
                rationale: "different methods of the same class".into(),
                action: AssessmentAction::Proceeding,
            })
            .unwrap();
    }

    fn proceeded_events_for(service: &Foremerge, intent_id: &str) -> Vec<Event> {
        events_of_type(service, PROCEEDED_PAST_FINDINGS_EVENT)
            .into_iter()
            .filter(|event| event.entity_id == intent_id)
            .collect()
    }

    fn related_ids(findings: &Value) -> BTreeSet<String> {
        findings
            .as_array()
            .unwrap()
            .iter()
            .map(|finding| finding["related_intent_id"].as_str().unwrap().to_string())
            .collect()
    }

    /// An assessment covers a pair of intents, as `publish_intent` asks for it,
    /// so only findings against an unassessed intent count. Assessing that
    /// intent later takes the entry off `status`, and the event stays.
    #[test]
    fn start_work_records_only_unassessed_findings_and_status_lists_them_until_assessed() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let first = register(&service, "first");
        let second = register(&service, "second");
        let third = register(&service, "third");
        let a = notices_publish(
            &service,
            &first,
            "Add refund method",
            vec![payments_scope(Operation::Modify)],
        );
        let b = notices_publish(
            &service,
            &second,
            "Add capture method",
            vec![payments_scope(Operation::Modify)],
        );
        let c = notices_publish(
            &service,
            &third,
            "Add void method",
            vec![payments_scope(Operation::Modify)],
        );
        // First assessed everything it overlaps; second only the first.
        assess(&service, &first, &a, &b);
        assess(&service, &first, &a, &c);
        assess(&service, &second, &b, &a);

        let started_a = notices_claim_and_start(&service, &first, &a);
        assert_eq!(started_a.status, "IN_PROGRESS");
        assert!(started_a.warnings.is_empty(), "{:?}", started_a.warnings);
        assert!(proceeded_events_for(&service, &a.id).is_empty());

        let started_b = notices_claim_and_start(&service, &second, &b);
        assert_eq!(
            started_b.status, "IN_PROGRESS",
            "the notice must not change the transition"
        );
        assert_eq!(started_b.warnings.len(), 1, "{:?}", started_b.warnings);
        assert!(
            started_b.warnings[0].contains(&c.id) && !started_b.warnings[0].contains(&a.id),
            "{}",
            started_b.warnings[0]
        );
        let events = proceeded_events_for(&service, &b.id);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload["action"], "start_work");
        assert_eq!(events[0].agent_id.as_deref(), Some(second.id.as_str()));
        assert_eq!(
            related_ids(&events[0].payload["findings"]),
            BTreeSet::from([c.id.clone()]),
            "the finding against the assessed intent is not named"
        );

        let status = service.status().unwrap();
        assert_eq!(status.proceeded_past_findings.len(), 1);
        let entry = &status.proceeded_past_findings[0];
        assert_eq!(entry.intent_id, b.id);
        assert_eq!(entry.agent_name, "second");
        assert_eq!(entry.action, "start_work");
        assert!(
            entry
                .findings
                .iter()
                .all(|finding| finding.related_intent_id == c.id)
        );

        assess(&service, &second, &b, &c);
        let status = service.status().unwrap();
        assert!(
            status.proceeded_past_findings.is_empty(),
            "assessing the other intent clears the entry: {:?}",
            status.proceeded_past_findings
        );
        assert_eq!(
            proceeded_events_for(&service, &b.id).len(),
            1,
            "the event log keeps the record"
        );
    }

    /// The acceptance gates decide exactly as they did before the notices:
    /// a refused acceptance records nothing and sends nothing, and an
    /// accepted one is accepted with the same state, plus the record.
    #[test]
    fn accept_records_the_findings_it_went_past_and_every_gate_decides_as_before() {
        let temp = tempfile::tempdir().unwrap();
        committed_repository(temp.path());
        let service = Foremerge::new(Store::in_memory().unwrap());
        let remover = register(&service, "remover");
        let lander = register(&service, "lander");
        let theirs = notices_publish(
            &service,
            &remover,
            "Replace PaymentService with a provider trait",
            vec![payments_scope(Operation::Replace)],
        );
        let mine = notices_publish(
            &service,
            &lander,
            "Extend PaymentService with refunds",
            vec![payments_scope(Operation::Extend)],
        );
        let high = service
            .list_conflicts(None)
            .unwrap()
            .into_iter()
            .find(|conflict| conflict.severity == "HIGH")
            .expect("replace against extend is a HIGH finding");
        assert!(
            high.target_intent_id == theirs.id
                || high.source_intent_id.as_deref() == Some(theirs.id.as_str())
        );
        service
            .claim_work(ClaimWorkRequest {
                agent_id: lander.id.clone(),
                intent_id: mine.id.clone(),
                scopes: vec![Scope::new("symbol", "PaymentService")],
                reason: None,
                lease_seconds: 600,
            })
            .unwrap();
        let changeset = service
            .publish_changeset(changeset_request(&lander, &mine, temp.path()))
            .unwrap();
        let messages_before = |service: &Foremerge| service.inbox(&remover.id).unwrap().len();

        // Refused: nothing verified and no override.
        let error = service
            .accept_changeset(
                &changeset.id,
                AcceptRequest {
                    git_ref: None,
                    allow_high_conflicts: false,
                    allow_unverified: false,
                    override_reason: None,
                },
            )
            .unwrap_err();
        assert!(
            format!("{error:#}").starts_with("CHECK_FAILED:"),
            "{error:#}"
        );
        // Refused: the unresolved HIGH conflict.
        let error = operator_accept(&service, &changeset.id).unwrap_err();
        assert!(
            format!("{error:#}").starts_with("BLOCKING_CONFLICT:"),
            "{error:#}"
        );
        assert_eq!(
            service.get_changeset(&changeset.id).unwrap().status,
            "PROVISIONAL"
        );
        assert_eq!(service.get_intent(&mine.id).unwrap().status, "PROVISIONAL");
        assert!(
            proceeded_events_for(&service, &mine.id).is_empty(),
            "a refused acceptance proceeded past nothing"
        );
        assert_eq!(messages_before(&service), 0, "and landed nothing");

        // Allowed: an operator overrides the HIGH conflict with a reason.
        let accepted = service
            .accept_changeset(
                &changeset.id,
                AcceptRequest {
                    git_ref: None,
                    allow_high_conflicts: true,
                    allow_unverified: true,
                    override_reason: Some("the operator sequenced the two by hand".into()),
                },
            )
            .unwrap();
        assert_eq!(accepted.status, "ACCEPTED");
        assert_eq!(
            accepted.acceptance_verification.as_deref(),
            Some("UNVERIFIED")
        );
        assert_eq!(service.get_intent(&mine.id).unwrap().status, "ACCEPTED");
        assert_eq!(accepted.warnings.len(), 1, "{:?}", accepted.warnings);
        assert!(
            accepted.warnings[0].contains(&high.id),
            "{}",
            accepted.warnings[0]
        );
        let events = proceeded_events_for(&service, &mine.id);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload["action"], "accept_changeset");
        assert_eq!(events[0].payload["changeset_id"], changeset.id.as_str());
        let named = events[0].payload["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["conflict_id"] == high.id.as_str())
            .expect("the overridden HIGH finding is named");
        assert_eq!(
            named["status"], "OPEN",
            "the record names the finding as it was when acceptance went ahead"
        );
        let after = service
            .list_conflicts(None)
            .unwrap()
            .into_iter()
            .find(|conflict| conflict.id == high.id)
            .unwrap();
        assert_eq!(after.status, "OVERRIDDEN");
        assert_eq!(
            messages_before(&service),
            0,
            "acceptance writes no coordination message"
        );
        // A stored read carries no warnings: they belong to the call.
        assert!(
            service
                .get_changeset(&changeset.id)
                .unwrap()
                .warnings
                .is_empty()
        );
        assert!(service.store().verify_event_chain().unwrap());
    }

    /// The record runs after every gate and under a savepoint, so a record
    /// that cannot be written is reported and rolled back while the transition
    /// it belongs to goes ahead exactly as it would have.
    #[test]
    fn notices_that_cannot_be_written_never_change_the_outcome() {
        let temp = tempfile::tempdir().unwrap();
        committed_repository(temp.path());
        let service = Foremerge::new(Store::in_memory().unwrap());
        let lander = register(&service, "lander");
        let neighbour = register(&service, "neighbour");
        notices_publish(
            &service,
            &neighbour,
            "Log payment retries",
            vec![payments_scope(Operation::Modify)],
        );
        let mine = notices_publish(
            &service,
            &lander,
            "Tidy payment errors",
            vec![payments_scope(Operation::Modify)],
        );
        {
            let conn = service.store.lock().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER refuse_proceeded BEFORE INSERT ON events
                 WHEN NEW.event_type = 'intent.proceeded_past_findings'
                 BEGIN SELECT RAISE(ABORT, 'proceeded events refused for this test'); END;",
            )
            .unwrap();
        }

        let started = notices_claim_and_start(&service, &lander, &mine);
        assert_eq!(started.status, "IN_PROGRESS");
        assert_eq!(started.warnings.len(), 2, "{:?}", started.warnings);
        assert!(started.warnings[1].contains("could not be recorded"));
        assert!(started.warnings[1].contains("proceeded events refused for this test"));

        let changeset = service
            .publish_changeset(changeset_request(&lander, &mine, temp.path()))
            .unwrap();
        let accepted = operator_accept(&service, &changeset.id).unwrap();
        assert_eq!(accepted.status, "ACCEPTED");
        assert_eq!(service.get_intent(&mine.id).unwrap().status, "ACCEPTED");
        assert!(
            accepted
                .warnings
                .iter()
                .any(|warning| warning.contains("proceeded events refused for this test")),
            "{:?}",
            accepted.warnings
        );
        assert_eq!(events_of_type(&service, "changeset.accepted").len(), 1);

        let committed = service.record_commit(&changeset.id, "HEAD").unwrap();
        assert_eq!(committed.status, "COMMITTED");
        assert!(committed.warnings.is_empty(), "{:?}", committed.warnings);

        assert!(service.inbox(&neighbour.id).unwrap().is_empty());
        assert!(proceeded_events_for(&service, &mine.id).is_empty());
        assert!(events_of_type(&service, "coordination.sent").is_empty());
        assert!(service.store().verify_event_chain().unwrap());
    }
}

/// `publish_intent` hygiene: `depends_on` must name real intents, a retried
/// publish returns the intent it repeats, and one agent's overlapping intents
/// on one task are not compared as a conflicting pair (I-068, I-070).
#[cfg(test)]
mod publish_hygiene_tests {
    use super::*;

    fn agent(service: &Foremerge, name: &str) -> Agent {
        service
            .register_agent(RegisterAgentRequest {
                agent_id: None,
                name: name.into(),
                model: None,
                capabilities: vec![],
                worktree: None,
            })
            .unwrap()
            .agent
    }

    /// The plan from the Sep 17 scratch run: a replacement, so two copies of
    /// it are a divergent rewrite, and a file both copies modify.
    fn plan(agent: &Agent, task: &str, summary: &str) -> PublishIntentRequest {
        PublishIntentRequest {
            intent_id: None,
            task_id: None,
            agent_id: agent.id.clone(),
            task: task.into(),
            summary: summary.into(),
            rationale: None,
            scopes: vec![
                ScopeClaim::new(Scope::new("symbol", "PaymentService"), Operation::Replace),
                ScopeClaim::new(Scope::new("file", "src/payments.rs"), Operation::Modify),
            ],
            depends_on: vec![],
            metadata: json!({}),
        }
    }

    const SUMMARY: &str = "Replace PaymentService with the Stripe client";

    /// Kind and severity of every stored conflict between two intents.
    fn findings_between(service: &Foremerge, a: &str, b: &str) -> Vec<(String, String)> {
        let conn = service.store.lock().unwrap();
        let mut statement = conn
            .prepare(
                "SELECT kind, severity FROM conflicts
                 WHERE (source_intent_id = ?1 AND target_intent_id = ?2)
                    OR (source_intent_id = ?2 AND target_intent_id = ?1)
                 ORDER BY kind",
            )
            .unwrap();
        statement
            .query_map(params![a, b], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    fn count(service: &Foremerge, sql: &str) -> i64 {
        let conn = service.store.lock().unwrap();
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn silence(service: &Foremerge, agent: &Agent) {
        let long_ago =
            (Utc::now() - chrono::Duration::seconds(AGENT_STALE_AFTER_SECONDS * 2)).to_rfc3339();
        let conn = service.store.lock().unwrap();
        conn.execute(
            "UPDATE agents SET last_seen_at = ?1 WHERE id = ?2",
            params![long_ago, agent.id],
        )
        .unwrap();
    }

    /// The Sep 17 scratch run: one agent publishing the same plan twice got
    /// a second intent flagged against its own first as `duplicate_work`
    /// MEDIUM and `divergent_rewrite` HIGH, which blocked its acceptance.
    /// A repeat now returns the first intent and stores nothing.
    #[test]
    fn one_agent_publishing_one_plan_twice_gets_its_first_intent_back() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let other = agent(&service, "other");
        let theirs = service
            .publish_intent(PublishIntentRequest {
                summary: "Log refunds in the payments module".into(),
                scopes: vec![ScopeClaim::new(
                    Scope::new("file", "src/payments.rs"),
                    Operation::Extend,
                )],
                ..plan(&other, "refunds", "unused")
            })
            .unwrap()
            .intent;
        let worker = agent(&service, "worker");
        let first = service
            .publish_intent(plan(&worker, "payments", SUMMARY))
            .unwrap();
        assert!(first.warnings.is_empty(), "{:?}", first.warnings);
        assert_eq!(first.related_work.len(), 1);
        assert_eq!(first.conflicts.len(), 1, "{:?}", first.conflicts);
        let intents = count(&service, "SELECT COUNT(*) FROM intents");
        let detections = count(&service, "SELECT COUNT(*) FROM conflict_detections");
        let events = count(&service, "SELECT COUNT(*) FROM events");

        // A retry, worded with a different rationale and metadata.
        let again = service
            .publish_intent(PublishIntentRequest {
                rationale: Some("retrying after a timeout".into()),
                metadata: json!({ "attempt": 2 }),
                ..plan(&worker, "payments", &format!("  {SUMMARY} "))
            })
            .unwrap();
        assert_eq!(again.intent.id, first.intent.id);
        assert_eq!(again.intent.metadata, json!({}), "the first record stands");
        assert!(
            again.warnings[0].starts_with("this agent already published this intent")
                && again.warnings[0].contains(&first.intent.id),
            "{:?}",
            again.warnings
        );
        // The response a lost first reply would have carried, read again
        // rather than detected again.
        assert_eq!(again.related_work.len(), 1);
        assert_eq!(again.related_work[0].intent_id, theirs.id);
        assert!(again.assessment_required);
        assert_eq!(
            again.conflicts.iter().map(|c| &c.id).collect::<Vec<_>>(),
            first.conflicts.iter().map(|c| &c.id).collect::<Vec<_>>()
        );
        assert_eq!(count(&service, "SELECT COUNT(*) FROM intents"), intents);
        assert_eq!(
            count(&service, "SELECT COUNT(*) FROM conflict_detections"),
            detections,
            "a repeat records no new detection"
        );
        assert_eq!(
            count(&service, "SELECT COUNT(*) FROM events"),
            events,
            "a repeat appends no event"
        );
        let report = service
            .check_conflicts(ConflictCheckRequest {
                intent: None,
                intent_id: Some(first.intent.id.clone()),
                scopes: vec![],
                agent_id: None,
            })
            .unwrap();
        assert!(!report.blocking, "{:?}", report.conflicts);

        // Once the first is finished, the same plan is new work again.
        service
            .discard_work(&worker.id, &first.intent.id, "superseded")
            .unwrap();
        let later = service
            .publish_intent(plan(&worker, "payments", SUMMARY))
            .unwrap();
        assert_ne!(later.intent.id, first.intent.id);
        assert!(later.warnings.is_empty(), "{:?}", later.warnings);
    }

    /// The positive fixture: the same agent revising its plan on one task.
    /// Today's detector calls the pair a divergent rewrite, HIGH. Nothing is
    /// recorded between them, on publish, on a what-if check, or when the
    /// agent returns from silence, and the agent is told what to do instead.
    #[test]
    fn one_agent_revising_its_plan_on_one_task_is_told_rather_than_flagged() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let worker = agent(&service, "worker");
        let first = service
            .publish_intent(plan(&worker, "payments", SUMMARY))
            .unwrap()
            .intent;
        let revised = service
            .publish_intent(plan(
                &worker,
                "payments",
                "Swap PaymentService for a Stripe-backed client",
            ))
            .unwrap();
        assert_ne!(revised.intent.id, first.id);
        assert!(revised.conflicts.is_empty(), "{:?}", revised.conflicts);
        assert!(
            revised.related_work.is_empty(),
            "{:?}",
            revised.related_work
        );
        assert!(!revised.assessment_required);
        assert_eq!(revised.warnings.len(), 1, "{:?}", revised.warnings);
        let warning = &revised.warnings[0];
        assert!(
            warning.starts_with(&format!("this agent already published {}", first.id))
                && warning.contains("discard_work"),
            "{warning}"
        );
        assert!(revised.next.unwrap().contains("discard_work"));
        assert!(findings_between(&service, &first.id, &revised.intent.id).is_empty());

        // A what-if check on the revision predicts the same.
        let what_if = service
            .check_conflicts(ConflictCheckRequest {
                intent: None,
                intent_id: Some(revised.intent.id.clone()),
                scopes: vec![ScopeClaim::new(
                    Scope::new("symbol", "PaymentService"),
                    Operation::Remove,
                )],
                agent_id: None,
            })
            .unwrap();
        assert!(what_if.conflicts.is_empty(), "{:?}", what_if.conflicts);

        // Returning from silence fills gaps in what was recorded; this pair
        // has none to fill.
        silence(&service, &worker);
        service
            .publish_intent(PublishIntentRequest {
                scopes: vec![],
                ..plan(&worker, "docs", "Document the payments module")
            })
            .unwrap();
        assert!(findings_between(&service, &first.id, &revised.intent.id).is_empty());

        // Separate work on the same task, with nothing in common, is not a
        // second copy of the plan and earns no warning.
        let split = service
            .publish_intent(PublishIntentRequest {
                summary: "Add a receipts page".into(),
                scopes: vec![ScopeClaim::new(
                    Scope::new("file", "web/receipts.html"),
                    Operation::Add,
                )],
                ..plan(&worker, "payments", "unused")
            })
            .unwrap();
        assert!(split.warnings.is_empty(), "{:?}", split.warnings);
    }

    /// The negative controls: a different agent with the same plan on the
    /// same task, and the same agent with it on a different task, are still
    /// compared exactly as before.
    #[test]
    fn another_agent_or_another_task_still_conflicts_with_the_same_plan() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let worker = agent(&service, "worker");
        let first = service
            .publish_intent(plan(&worker, "payments", SUMMARY))
            .unwrap()
            .intent;

        let colleague = agent(&service, "colleague");
        let theirs = service
            .publish_intent(plan(&colleague, "payments", SUMMARY))
            .unwrap();
        assert_ne!(theirs.intent.id, first.id);
        assert!(theirs.warnings.is_empty(), "{:?}", theirs.warnings);
        let findings = findings_between(&service, &first.id, &theirs.intent.id);
        assert!(
            findings.contains(&("divergent_rewrite".into(), "HIGH".into()))
                && findings.contains(&("duplicate_work".into(), "MEDIUM".into())),
            "{findings:?}"
        );

        let elsewhere = service
            .publish_intent(plan(&worker, "payments-v2", SUMMARY))
            .unwrap();
        assert_ne!(elsewhere.intent.id, first.id);
        assert!(elsewhere.warnings.is_empty(), "{:?}", elsewhere.warnings);
        assert!(
            findings_between(&service, &first.id, &elsewhere.intent.id)
                .contains(&("divergent_rewrite".into(), "HIGH".into())),
            "the same agent on another task is still two plans"
        );
    }

    #[test]
    fn depends_on_must_name_intents_that_exist() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let worker = agent(&service, "worker");
        let real = service
            .publish_intent(plan(&worker, "schema", "Add the receipts table"))
            .unwrap()
            .intent;
        let intents = count(&service, "SELECT COUNT(*) FROM intents");

        // Every unknown id is named at once, and nothing is stored.
        let error = service
            .publish_intent(PublishIntentRequest {
                depends_on: vec!["int_missing".into(), real.id.clone(), "serde".into()],
                ..plan(&worker, "payments", SUMMARY)
            })
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("INVALID_INPUT:"), "{error}");
        assert!(error.contains("int_missing, serde"), "{error}");
        assert!(!error.contains(&real.id), "{error}");
        assert_eq!(count(&service, "SELECT COUNT(*) FROM intents"), intents);

        // An existing one is stored once, however it was spelled.
        let depending = service
            .publish_intent(PublishIntentRequest {
                depends_on: vec![format!(" {} ", real.id), real.id.clone()],
                ..plan(&worker, "payments", SUMMARY)
            })
            .unwrap();
        assert_eq!(depending.intent.depends_on, vec![real.id.clone()]);
        assert!(depending.warnings.is_empty(), "{:?}", depending.warnings);

        // The same plan naming itself as its own dependency is refused.
        let error = service
            .publish_intent(PublishIntentRequest {
                depends_on: vec![real.id.clone(), depending.intent.id.clone()],
                ..plan(&worker, "payments", SUMMARY)
            })
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("INVALID_INPUT:") && error.contains("cannot depend on itself"),
            "{error}"
        );

        // A DISCARDED one is kept, with a warning.
        service
            .discard_work(&worker.id, &real.id, "dropped")
            .unwrap();
        let on_discarded = service
            .publish_intent(PublishIntentRequest {
                depends_on: vec![real.id.clone()],
                ..plan(&worker, "billing", "Bill through the receipts table")
            })
            .unwrap();
        assert_eq!(on_discarded.intent.depends_on, vec![real.id.clone()]);
        assert!(
            on_discarded
                .warnings
                .iter()
                .any(|warning| warning.contains(&real.id) && warning.contains("DISCARDED")),
            "{:?}",
            on_discarded.warnings
        );
    }

    /// No worktree, no base: the field is left out rather than guessed. A
    /// base the caller states is kept as written.
    #[test]
    fn the_base_commit_is_recorded_only_when_known_and_never_overwritten() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let worker = agent(&service, "worker");
        let plain = service
            .publish_intent(plan(&worker, "payments", SUMMARY))
            .unwrap()
            .intent;
        assert_eq!(plain.metadata, json!({}));
        let detail = service.show_intent(&plain.id).unwrap();
        assert!(detail.base.is_none());
        let stated = service
            .publish_intent(PublishIntentRequest {
                metadata: json!({ "base_commit": "abc1234" }),
                ..plan(&worker, "billing", SUMMARY)
            })
            .unwrap()
            .intent;
        assert_eq!(stated.metadata, json!({ "base_commit": "abc1234" }));
    }
}
