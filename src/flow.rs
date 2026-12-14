//! Starting and finishing a piece of work in one call each.
//!
//! An agent used to need four calls before it could write code (register,
//! publish, claim, start) and three once it had (publish, verify, accept), and
//! every answer returned the whole record it had just sent. These two run the
//! same steps in order, stop where the agent has something to decide, and
//! answer with only what it needs next.
//!
//! They hold no rules of their own. Each step is the same service call the
//! single-step tool makes, so a refusal there is a refusal here.

use crate::cloud;
use crate::git;
use crate::model::*;
use crate::service::Foremerge;
use anyhow::{Result, anyhow, bail};
use std::collections::HashSet;
use std::path::Path;
use tokio::sync::Mutex;

/// One registration at a time in this process, so that two copies of one
/// call, a client's timeout and its retry, find each other instead of both
/// registering.
static REGISTERING: Mutex<()> = Mutex::const_new(());

/// How much of a failed check's output is worth an agent's context.
const CHECK_OUTPUT_CHARACTERS: usize = 2_000;

async fn blocking<T, F>(operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| anyhow!("INTERNAL_ERROR: a Foremerge step stopped: {error}"))?
}

/// Register if needed, publish the plan, claim what it changes, and start,
/// unless another agent's work has to be read first.
pub async fn begin_work(
    service: &Foremerge,
    request: BeginWorkRequest,
) -> Result<BeginWorkOutcome> {
    let store = service.store().clone();
    let agent_id = match request.agent_id.clone() {
        Some(agent_id) => agent_id,
        None => register(service, &request).await?,
    };
    let plan = PublishIntentRequest {
        intent_id: None,
        task_id: None,
        agent_id: agent_id.clone(),
        task: request.task,
        summary: request.summary,
        rationale: request.rationale,
        scopes: request.scopes,
        depends_on: request.depends_on,
        metadata: serde_json::json!({}),
    };
    let publishing = service.clone();
    let attempt = blocking(move || publishing.publish_intent_publish_through(plan))
        .await
        .map_err(|error| {
            anyhow!(
                "{error:#}. You are registered as {agent_id}: pass agent_id when you call begin_work again"
            )
        })?;
    let published = attempt.local.clone();
    let intent_id = published.intent.id.clone();
    cloud::complete_mutation_attempt(&store, attempt, &format!("intent {intent_id}")).await?;

    let starting = service.clone();
    let owner = agent_id.clone();
    blocking(move || starting.claim_and_start(&owner, published))
        .await
        .map_err(|error| {
            anyhow!(
                "{error:#}. Your plan is stored as {intent_id} under {agent_id}, but is not started: call begin_work again with that agent_id and the same plan to continue it"
            )
        })
}

async fn register(service: &Foremerge, request: &BeginWorkRequest) -> Result<String> {
    let (Some(name), Some(worktree)) = (request.name.clone(), request.worktree.clone()) else {
        bail!(
            "INVALID_INPUT: begin_work needs agent_id, or name and worktree to register you as a new agent"
        );
    };
    // A call repeated because its answer was lost must not leave a second
    // agent whose plan then collides with the first one's. Only the same open
    // plan counts: a name alone may belong to another live process.
    let _one_at_a_time = REGISTERING.lock().await;
    let looking = service.clone();
    let (task, summary) = (request.task.clone(), request.summary.clone());
    let (known_name, known_worktree) = (name.clone(), worktree.clone());
    let known = blocking(move || {
        looking.agent_with_open_plan(&known_name, &known_worktree, &task, &summary)
    })
    .await?;
    if let Some(agent_id) = known {
        return Ok(agent_id);
    }
    let registering = service.clone();
    let model = request.model.clone();
    let attempt = blocking(move || {
        registering.register_agent_publish_through(RegisterAgentRequest {
            agent_id: None,
            name,
            model,
            capabilities: Vec::new(),
            worktree: Some(worktree),
        })
    })
    .await?;
    let agent_id = attempt.local.agent.id.clone();
    cloud::complete_mutation_attempt(service.store(), attempt, &format!("agent {agent_id}"))
        .await
        .map_err(|error| {
            anyhow!(
                "{error:#}. You are registered as {agent_id}: pass agent_id when you call begin_work again"
            )
        })?;
    Ok(agent_id)
}

/// Publish the work, run its check and accept it, stopping at the first step
/// that needs the agent or a person.
pub async fn finish_work(
    service: &Foremerge,
    request: FinishWorkRequest,
) -> Result<FinishWorkOutcome> {
    // Settled first, so a misspelled check name stores nothing.
    let naming = service.clone();
    let wanted = request.check.clone();
    let check = blocking(move || naming.check_to_run(wanted.as_deref())).await?;

    // Nothing is published for work that is not committed or does not exist
    // yet: a ChangeSet for it would describe somebody else's last commit.
    let looking = service.clone();
    let (agent_id, intent_id) = (request.agent_id.clone(), request.intent_id.clone());
    let state = blocking(move || looking.finishable(&agent_id, &intent_id)).await?;
    if let Some(early) = state {
        return Ok(early);
    }

    let publishing = service.clone();
    let changeset = blocking(move || {
        // Every commit since the plan was published, not only the last one.
        let base_ref = request.base_ref.or_else(|| {
            let base = publishing.show_intent(&request.intent_id).ok()?.base?;
            let worktree = publishing.agent_worktree(&request.agent_id)?;
            (base.moved && git::is_ancestor(worktree, &base.base_commit, "HEAD").ok()?)
                .then_some(base.base_commit)
        });
        // What the commits changed. A ChangeSet infers its files only from
        // uncommitted changes, and this call is for committed work.
        let files = base_ref
            .as_deref()
            .and_then(|base| {
                let worktree = publishing.agent_worktree(&request.agent_id)?;
                let base = git::verify_ref(&worktree, base).ok()?;
                let branch = git::discover(&worktree).ok()?.branch;
                git::own_changed_paths(&worktree, &base, "HEAD", branch.as_deref()).ok()
            })
            .unwrap_or_default();
        publishing.publish_changeset(PublishChangeSetRequest {
            agent_id: request.agent_id,
            intent_id: request.intent_id,
            summary: request.summary,
            files,
            symbols: Vec::new(),
            contracts: Vec::new(),
            dependencies: request.dependencies,
            tests: Vec::new(),
            decisions: Vec::new(),
            provenance: serde_json::json!({}),
            git_ref: None,
            base_ref,
            worktree: None,
        })
    })
    .await?;
    let mut outcome = FinishWorkOutcome {
        intent_id: changeset.intent_id.clone(),
        changeset_id: changeset.id.clone(),
        status: changeset.status.clone(),
        accepted: false,
        merge_first: Vec::new(),
        check: None,
        warnings: changeset.warnings.clone(),
        next: String::new(),
    };

    let reading = service.clone();
    let candidate = changeset.clone();
    outcome.merge_first = blocking(move || reading.work_to_merge_first(&candidate)).await?;
    if !outcome.merge_first.is_empty() {
        outcome.next = "Not accepted yet: the work in merge_first was finished before yours, and your branch does not merge with it or uses what it changed. Merge its branch into yours with git merge, make both hold together, commit, and call finish_work again. If the branches must stay separate, leave yours open and say so to the user.".to_string();
        return Ok(outcome);
    }

    let checked = check.is_some();
    if let Some(name) = check {
        let validation = service
            .validate_changeset_with_check(
                &changeset.id,
                CheckValidationRequest {
                    check: name.clone(),
                },
            )
            .await;
        let validation = match validation {
            Ok(validation) => validation,
            // The ChangeSet is stored either way, so its id has to reach the
            // agent: this is an answer, not a failed call.
            Err(error) => {
                outcome.next = format!(
                    "The check {name} did not finish: {error:#}. Settle that, then call finish_work again."
                );
                return Ok(outcome);
            }
        };
        outcome.check = Some(FinishWorkCheck {
            name,
            passed: validation.passed,
            exit_code: validation.exit_code,
            output: (!validation.passed).then(|| end_of(&validation.stdout, &validation.stderr)),
        });
        if !validation.passed {
            outcome.next =
                "The check failed. Fix it, commit, and call finish_work again.".to_string();
            return Ok(outcome);
        }
    }

    let accepting = service.clone();
    let changeset_id = changeset.id.clone();
    let accepted = blocking(move || {
        let accepted = accepting.accept_changeset(
            &changeset_id,
            AcceptRequest {
                git_ref: None,
                allow_high_conflicts: false,
                allow_unverified: false,
                override_reason: None,
            },
        );
        let status = accepting.get_changeset(&changeset_id)?.status;
        Ok((accepted, status))
    })
    .await?;
    outcome.status = accepted.1;
    match accepted.0 {
        Ok(accepted) => {
            outcome.accepted = true;
            outcome.warnings.extend(accepted.warnings);
            outcome.next = "Done. Leave it open: later agents see it until somebody merges your branch. Call record_commit only once it is on the branch it was meant for, and never discard finished work.".to_string();
        }
        Err(error) if checked => {
            outcome.next = format!(
                "The check passed, but the work was not accepted: {error:#}. Settle that, then call finish_work again."
            );
        }
        Err(error) => {
            outcome.next = format!(
                "Published, not accepted: this repository has no registered check ({error:#}). Call mark_waiting with a reason that names your branch, and leave it open. Never discard finished work: later agents need to see it until it is merged."
            );
        }
    }
    Ok(outcome)
}

/// Whether `commit` already has `other` in its history. Unreadable counts as
/// yes, so that it asks for nothing.
fn contains(common_dir: &Path, commit: &str, other: &str) -> bool {
    git::is_ancestor(common_dir, other, commit).unwrap_or(true)
}

/// The end of a check's output, where a test runner puts its failures.
fn end_of(stdout: &str, stderr: &str) -> String {
    let text = [stdout.trim_end(), stderr.trim_end()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let skip = text.chars().count().saturating_sub(CHECK_OUTPUT_CHARACTERS);
    text.chars().skip(skip).collect()
}

impl Foremerge {
    /// The answer for an intent that cannot be finished as it stands, or
    /// `None` when it can: accepted already, uncommitted changes, or no commit
    /// since the plan was published.
    fn finishable(&self, agent_id: &str, intent_id: &str) -> Result<Option<FinishWorkOutcome>> {
        let detail = self.show_intent(intent_id)?;
        let answer = |status: &str, accepted: bool, next: &str| {
            Some(FinishWorkOutcome {
                intent_id: intent_id.to_string(),
                changeset_id: String::new(),
                status: status.to_string(),
                accepted,
                merge_first: Vec::new(),
                check: None,
                warnings: Vec::new(),
                next: next.to_string(),
            })
        };
        if detail.intent.agent_id != agent_id {
            return Ok(None); // publish_changeset refuses it, with the reason
        }
        if matches!(detail.intent.status.as_str(), "ACCEPTED" | "COMMITTED") {
            // An answer can be lost, and the retry is how the agent learns
            // which ChangeSet to record once the work is merged.
            let (changeset_id, status) = self
                .current_changeset(intent_id)?
                .unwrap_or_else(|| (String::new(), detail.intent.status.clone()));
            let next = if status == "COMMITTED" {
                "This work is already recorded as landed. For new work, call begin_work."
            } else {
                "This work is already accepted. Nothing more to do until somebody merges it; then call record_commit with changeset_id. For new work, call begin_work."
            };
            let mut done = answer(&status, true, next);
            if let Some(done) = done.as_mut() {
                done.changeset_id = changeset_id;
            }
            return Ok(done);
        }
        let Some(worktree) = self.agent_worktree(agent_id) else {
            return Ok(None);
        };
        let Ok(snapshot) = git::snapshot(&worktree) else {
            return Ok(None);
        };
        if snapshot.dirty {
            return Ok(answer(
                &detail.intent.status,
                false,
                "Commit your changes, then call finish_work again: work that is not committed cannot be accepted. Nothing was published.",
            ));
        }
        if detail.base.as_ref().is_some_and(|base| !base.moved) {
            return Ok(answer(
                &detail.intent.status,
                false,
                "Nothing is committed since you began, so there is nothing to finish. Commit your work and call finish_work again. Nothing was published.",
            ));
        }
        Ok(None)
    }

    /// Finished code this ChangeSet does not go together with.
    ///
    /// Only work whose code was published before this intent's first ChangeSet
    /// counts, so of two agents finishing side by side exactly one adapts. A
    /// conflict is Git's own answer, from a merge that touches no checkout and
    /// runs no repository command. A merge that is clean counts only when a
    /// [`changed_dependency`](crate::engine::dependency) finding says this code
    /// uses what that work changed. Whatever Git cannot read is left out: this
    /// must never be the reason work cannot finish.
    fn work_to_merge_first(&self, changeset: &ChangeSet) -> Result<Vec<MergeFirst>> {
        let Some(mine) = changeset.provenance["git"]["candidate"].as_str() else {
            return Ok(Vec::new());
        };
        let Some(common_dir) = self.repository_common_dir()? else {
            return Ok(Vec::new());
        };
        let open = self.show_intent(&changeset.intent_id)?.open_conflicts.ids;
        let conflicts = self.conflicts_by_ids(&open)?;
        let mut found = Vec::new();
        for theirs in self.earlier_open_code(&changeset.intent_id)? {
            if contains(&common_dir, mine, &theirs.commit) {
                continue;
            }
            let Ok(merge) = git::merge_commits(&common_dir, mine, &theirs.commit) else {
                continue;
            };
            let dependency = conflicts.iter().find(|conflict| {
                conflict.kind == crate::engine::dependency::CHANGED_DEPENDENCY
                    && (conflict.target_intent_id == theirs.intent_id
                        || conflict.source_intent_id.as_deref() == Some(&theirs.intent_id))
            });
            if merge.clean && dependency.is_none() {
                continue;
            }
            found.push(MergeFirst {
                intent_id: theirs.intent_id,
                agent_id: theirs.agent_id,
                summary: theirs.summary,
                branch: theirs.branch,
                commit: theirs.commit,
                conflicted_files: merge.conflicted_paths,
                conflict_id: dependency.map(|conflict| conflict.id.clone()),
            });
        }
        Ok(found)
    }

    /// Claim what a published plan changes and start it, or stop before
    /// starting when another agent's work has to be read first.
    fn claim_and_start(
        &self,
        agent_id: &str,
        published: PublishIntentOutcome,
    ) -> Result<BeginWorkOutcome> {
        let intent = &published.intent;
        let mut warnings = published.warnings.clone();
        // A scope the plan only relies on is not claimed: claiming says
        // "I am changing this".
        let claims: Vec<Scope> = intent
            .scopes
            .iter()
            .filter(|claim| claim.operation.changes())
            .map(|claim| claim.scope.clone())
            .collect();
        let claimed = !claims.is_empty();
        if claimed && ["INTENT", "CLAIMED", "IN_PROGRESS"].contains(&intent.status.as_str()) {
            let outcome = self.claim_work(ClaimWorkRequest {
                agent_id: agent_id.to_string(),
                intent_id: intent.id.clone(),
                scopes: claims,
                reason: None,
                lease_seconds: default_lease_seconds(),
            })?;
            warnings.extend(outcome.scope_warnings);
        }

        // Read after claiming, so a conflict the claim itself recorded counts.
        let mine = self.show_intent(&intent.id)?;
        let mut conflicts = self.conflicts_by_ids(&mine.open_conflicts.ids)?;
        // The one that blocks acceptance is the one to read first.
        conflicts.sort_by_key(|conflict| conflict.severity != "HIGH");
        let parties = |conflict: &Conflict| {
            conflict
                .source_intent_id
                .iter()
                .chain([&conflict.target_intent_id])
                .filter(|id| **id != intent.id)
                .cloned()
                .collect::<Vec<_>>()
        };
        let in_conflict: HashSet<String> = conflicts.iter().flat_map(parties).collect();
        let assessed: HashSet<&str> = mine
            .assessments
            .iter()
            .map(|assessment| assessment.related_intent_id.as_str())
            .collect();
        let mut unread = Vec::new();
        let mut stopped = Vec::new();
        for related in &published.related_work {
            let id = related.intent_id.as_str();
            // Work nobody is doing is a footnote, unless a conflict with it is
            // on record: that one stands until somebody settles it.
            if related.owner_stopped_since.is_some() && !in_conflict.contains(id) {
                stopped.push(id.to_string());
            } else if !assessed.contains(id) {
                unread.push(id.to_string());
            }
        }
        for id in conflicts.iter().flat_map(parties) {
            if !assessed.contains(id.as_str()) && !unread.contains(&id) {
                unread.push(id);
            }
        }
        let others = unread
            .iter()
            .map(|id| self.overlapping_work(&published, &conflicts, id))
            .collect::<Result<Vec<_>>>()?;

        let mut status = mine.intent.status;
        if others.is_empty() && status == "CLAIMED" {
            let started = self.start_work(agent_id, &intent.id)?;
            warnings.extend(started.warnings);
            status = started.status;
        }
        let next = if !others.is_empty() && status == "IN_PROGRESS" {
            "Already started, and others now has work to read. Read it before editing further: merge the branch of any with code_published into yours, agree with coordinate_with_agent if a plan has to change, and call record_assessment for each.".to_string()
        } else if !others.is_empty() {
            "Not started. Read others, and the branch of any with code_published: merge that branch into yours and build on it, do not redo it. If one is not finished yet, or a plan has to change, agree with coordinate_with_agent. Then call record_assessment for each, and start_work.".to_string()
        } else if status == "IN_PROGRESS" {
            "Started: no other open work needs reading. Do the work, commit it, and call finish_work.".to_string()
        } else if !claimed {
            "Not started: you declared nothing you will change, so nobody can see a collision with you. Call begin_work again with this agent_id and the files and symbols you will change.".to_string()
        } else {
            format!("This plan is already {status}. Publish a new one for new work.")
        };
        Ok(BeginWorkOutcome {
            agent_id: agent_id.to_string(),
            intent_id: intent.id.clone(),
            started: status == "IN_PROGRESS",
            status,
            others,
            stopped_work: stopped,
            warnings,
            next,
        })
    }

    fn overlapping_work(
        &self,
        published: &PublishIntentOutcome,
        conflicts: &[Conflict],
        intent_id: &str,
    ) -> Result<OverlappingWork> {
        let detail = self.show_intent(intent_id)?;
        let related = published
            .related_work
            .iter()
            .find(|related| related.intent_id == intent_id);
        let code = self.published_code(intent_id)?;
        Ok(OverlappingWork {
            intent_id: intent_id.to_string(),
            agent_id: detail.agent.id,
            agent: detail.agent.name,
            summary: detail.intent.summary,
            status: detail.intent.status,
            code_published: code.is_some(),
            branch: code.flatten().or(detail.agent.git_branch),
            overlaps: related
                .map(|related| {
                    related
                        .overlap
                        .iter()
                        .map(|overlap| {
                            format!(
                                "{}:{}: you {}, they {}",
                                overlap.scope.kind,
                                overlap.scope.key,
                                overlap.your_operation.as_str(),
                                overlap.their_operation.as_str()
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
            why: related.and_then(|related| related.why_surfaced.clone()),
            conflicts: conflicts
                .iter()
                .filter(|conflict| {
                    conflict.target_intent_id == intent_id
                        || conflict.source_intent_id.as_deref() == Some(intent_id)
                })
                .map(|conflict| WorkConflict {
                    id: conflict.id.clone(),
                    severity: conflict.severity.clone(),
                    explanation: conflict.explanation.clone(),
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::end_of;

    #[test]
    fn a_long_check_output_keeps_its_end_and_both_streams() {
        assert_eq!(end_of("out\n", "err\n"), "out\nerr");
        assert_eq!(end_of("", "err"), "err");
        let long = end_of(&"é".repeat(5_000), "the failure");
        assert_eq!(long.chars().count(), super::CHECK_OUTPUT_CHARACTERS);
        assert!(long.ends_with("the failure"));
    }
}
