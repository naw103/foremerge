//! Pure publish-intent planning shared by storage adapters.

use crate::engine::conflict::{IntentCandidate, detect_pair, overlap_views};
use crate::protocol::{
    ConflictFinding, ConflictLifecycleIdentity, PlannedConflict, PublishIntentPlan,
    PublishIntentRelatedCandidate, ScopeClaim,
};

/// The intent being published, with the owner and task the same-plan rule
/// reads.
#[derive(Debug, Clone)]
pub struct PublishIntentSource {
    pub candidate: IntentCandidate,
    pub agent_id: String,
    pub task_id: String,
}
use std::collections::BTreeSet;
use std::fmt::{self, Display, Formatter};

/// Accepted work stays a candidate until it lands: its code may not be in the
/// publisher's base yet, and it can still be discarded with a reason.
const TERMINAL_CANDIDATE_STATUSES: &[&str] = &["COMMITTED", "DISCARDED"];

/// One persisted intent projected into the facts publish planning needs.
#[derive(Debug, Clone)]
pub struct PublishIntentCandidateFact {
    pub candidate: IntentCandidate,
    pub status: String,
    /// The candidate's owner and task, for the same-plan rule.
    pub agent_id: String,
    pub task_id: String,
    /// Whether the candidate's owner has stopped, by the adapter's liveness
    /// rule. Only findings that would block acceptance are recorded against
    /// stopped work.
    pub owner_stopped: bool,
}

/// Two intents of one agent on one task are one plan published twice, not two
/// agents colliding, so no conflict is recorded between them.
pub fn is_same_plan(source: &PublishIntentSource, fact: &PublishIntentCandidateFact) -> bool {
    source.agent_id == fact.agent_id && source.task_id == fact.task_id
}

/// Whether a finding is recorded against work whose owner has stopped: only
/// one that would block acceptance, so stopped work does not fill a ledger
/// with findings nobody will act on.
pub fn records_against_stopped_work(finding: &ConflictFinding) -> bool {
    finding.severity == "HIGH"
}

/// A semantic input error found before either adapter writes an intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishIntentPlanError {
    message: String,
}

impl PublishIntentPlanError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl Display for PublishIntentPlanError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PublishIntentPlanError {}

/// Whether a stored intent participates in a new publish decision.
///
/// Unknown future nonterminal states remain eligible, matching the prior
/// adapters' `NOT IN` queries without duplicating that list in SQL.
pub fn is_publish_candidate_active(status: &str) -> bool {
    !TERMINAL_CANDIDATE_STATUSES.contains(&status)
}

/// Normalize scope spelling and fold declarations of the same precise scope.
///
/// A declared operation wins over an identical inferred one. Contradictory
/// operations cannot be decided by a storage adapter and are rejected before
/// either database is mutated.
pub fn normalize_publish_scopes(
    scopes: Vec<ScopeClaim>,
) -> Result<Vec<ScopeClaim>, PublishIntentPlanError> {
    let mut folded: Vec<ScopeClaim> = Vec::new();
    for claim in scopes {
        let claim = claim
            .normalized()
            .map_err(|error| PublishIntentPlanError::new(error.to_string()))?;
        let identity = claim.scope.precise();
        match folded
            .iter_mut()
            .find(|existing| existing.scope.precise() == identity)
        {
            Some(existing) if existing.operation == claim.operation => {
                if existing.inferred && !claim.inferred {
                    *existing = claim;
                }
            }
            Some(existing) => {
                return Err(PublishIntentPlanError::new(format!(
                    "INVALID_INPUT: scope '{}' is declared twice with different operations ({} and {}); it names one scope, so declare it once",
                    claim.scope.key,
                    existing.operation.as_str(),
                    claim.operation.as_str()
                )));
            }
            None => folded.push(claim),
        }
    }
    Ok(folded)
}

/// Produce one deterministic semantic plan from storage-projected facts.
pub fn plan_publish_intent(
    publisher: &PublishIntentSource,
    candidates: &[PublishIntentCandidateFact],
) -> PublishIntentPlan {
    let source = &publisher.candidate;
    let mut active = candidates
        .iter()
        .filter(|fact| fact.candidate.id != source.id && is_publish_candidate_active(&fact.status))
        .collect::<Vec<_>>();
    active.sort_by(|left, right| left.candidate.id.cmp(&right.candidate.id));

    let mut conflicts = Vec::new();
    let mut related_candidates = Vec::new();
    let mut same_plan_candidate_ids = Vec::new();
    for fact in &active {
        let findings = detect_pair(source, &fact.candidate);
        let overlap = overlap_views(&source.scopes, &fact.candidate.scopes);
        if findings.is_empty() && overlap.is_empty() {
            continue;
        }
        if is_same_plan(publisher, fact) {
            same_plan_candidate_ids.push(fact.candidate.id.clone());
            continue;
        }
        {
            let asserted = overlap.iter().any(|view| view.asserted);
            let why_surfaced = if asserted {
                None
            } else if findings
                .iter()
                .any(|finding| finding.kind == "duplicate_work")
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
            related_candidates.push(PublishIntentRelatedCandidate {
                intent_id: fact.candidate.id.clone(),
                overlap,
                why_surfaced,
                asserted,
            });
        }
        conflicts.extend(
            findings
                .into_iter()
                .filter(|finding| !fact.owner_stopped || records_against_stopped_work(finding))
                .map(plan_conflict_lifecycle),
        );
    }

    conflicts.sort_by(|left, right| left.identity.cmp(&right.identity));
    related_candidates.sort_by(|left, right| {
        right
            .asserted
            .cmp(&left.asserted)
            .then_with(|| right.overlap.len().cmp(&left.overlap.len()))
            .then_with(|| left.intent_id.cmp(&right.intent_id))
    });

    PublishIntentPlan {
        active_candidate_ids: active
            .iter()
            .map(|fact| fact.candidate.id.clone())
            .collect(),
        conflicts,
        related_candidates,
        same_plan_candidate_ids,
    }
}

/// Canonicalize a finding to the stable lifecycle key both adapters persist.
pub fn plan_conflict_lifecycle(mut finding: ConflictFinding) -> PlannedConflict {
    if finding
        .source_intent_id
        .as_ref()
        .is_some_and(|source| source > &finding.target_intent_id)
    {
        let source = finding
            .source_intent_id
            .take()
            .expect("source checked above");
        finding.source_intent_id = Some(std::mem::replace(&mut finding.target_intent_id, source));
        swap_source_target_evidence(&mut finding.evidence);
    }
    let identity = ConflictLifecycleIdentity {
        source_intent_id: finding.source_intent_id.clone(),
        target_intent_id: finding.target_intent_id.clone(),
        kind: finding.kind.clone(),
        scope_identity: finding
            .scope
            .as_ref()
            .map_or_else(|| "<none>".to_string(), |scope| scope.precise()),
    };
    PlannedConflict { identity, finding }
}

fn swap_source_target_evidence(evidence: &mut serde_json::Value) {
    let Some(object) = evidence.as_object_mut() else {
        return;
    };
    let suffixes = object
        .keys()
        .filter_map(|key| {
            key.strip_prefix("source_")
                .or_else(|| key.strip_prefix("target_"))
                .map(str::to_string)
        })
        .collect::<BTreeSet<_>>();
    for suffix in suffixes {
        let source_key = format!("source_{suffix}");
        let target_key = format!("target_{suffix}");
        let source = object.remove(&source_key);
        let target = object.remove(&target_key);
        if let Some(value) = target {
            object.insert(source_key, value);
        }
        if let Some(value) = source {
            object.insert(target_key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Operation, Scope, ScopeClaim};

    fn candidate(id: &str, operation: Operation) -> IntentCandidate {
        IntentCandidate {
            id: id.to_string(),
            summary: format!("{operation:?} PaymentService"),
            scopes: vec![ScopeClaim::new(
                Scope::parse("symbol:PaymentService").unwrap(),
                operation,
            )],
        }
    }

    #[test]
    fn active_candidate_eligibility_has_one_shared_definition() {
        for status in [
            "INTENT",
            "CLAIMED",
            "IN_PROGRESS",
            "PROVISIONAL",
            "VALIDATED",
            "FUTURE",
        ] {
            assert!(is_publish_candidate_active(status), "{status}");
        }
        for status in TERMINAL_CANDIDATE_STATUSES {
            assert!(!is_publish_candidate_active(status), "{status}");
        }
    }

    #[test]
    fn scope_normalization_folds_aliases_and_rejects_contradictions() {
        let inferred = ScopeClaim::inferred(
            Scope::parse("symbol:App\\Services\\Report::render").unwrap(),
            Operation::Modify,
        );
        let declared = ScopeClaim::new(
            Scope::parse("symbol:app/services/Report::render").unwrap(),
            Operation::Modify,
        );
        assert_eq!(
            normalize_publish_scopes(vec![inferred.clone(), declared.clone()]).unwrap(),
            vec![declared]
        );
        let contradictory = ScopeClaim::new(inferred.scope, Operation::Replace);
        assert!(
            normalize_publish_scopes(vec![
                contradictory,
                ScopeClaim::new(
                    Scope::parse("symbol:app/services/Report::render").unwrap(),
                    Operation::Extend,
                )
            ])
            .unwrap_err()
            .to_string()
            .contains("declared twice")
        );
    }

    #[test]
    fn lifecycle_identity_orders_ids_and_swaps_directional_evidence() {
        let replace = candidate("int_z", Operation::Replace);
        let extend = candidate("int_a", Operation::Extend);
        let planned = plan_conflict_lifecycle(detect_pair(&replace, &extend).remove(0));
        let reverse = plan_conflict_lifecycle(detect_pair(&extend, &replace).remove(0));
        assert_eq!(planned.identity.source_intent_id.as_deref(), Some("int_a"));
        assert_eq!(planned.identity.target_intent_id, "int_z");
        assert_eq!(planned.identity.scope_identity, "symbol:paymentservice");
        assert_eq!(planned.identity, reverse.identity);
        assert_eq!(planned.finding.evidence["source_operation"], "extend");
        assert_eq!(planned.finding.evidence["target_operation"], "replace");
        assert_eq!(planned.finding.evidence, reverse.finding.evidence);
    }

    fn publisher(id: &str, operation: Operation) -> PublishIntentSource {
        PublishIntentSource {
            candidate: candidate(id, operation),
            agent_id: "agt_publisher".to_string(),
            task_id: "tsk_publisher".to_string(),
        }
    }

    fn fact(id: &str, operation: Operation, status: &str) -> PublishIntentCandidateFact {
        PublishIntentCandidateFact {
            candidate: candidate(id, operation),
            status: status.to_string(),
            agent_id: "agt_other".to_string(),
            task_id: "tsk_other".to_string(),
            owner_stopped: false,
        }
    }

    #[test]
    fn plan_is_independent_of_adapter_row_order_and_filters_terminal_facts() {
        let source = publisher("int_new", Operation::Replace);
        let active = fact("int_active", Operation::Extend, "IN_PROGRESS");
        let terminal = fact("int_terminal", Operation::Extend, "COMMITTED");
        let first = plan_publish_intent(&source, &[terminal.clone(), active.clone()]);
        let second = plan_publish_intent(&source, &[active, terminal]);
        assert_eq!(first, second);
        assert_eq!(first.active_candidate_ids, ["int_active"]);
        assert_eq!(first.conflicts.len(), 1);
        assert_eq!(first.related_candidates.len(), 1);
    }

    /// Accepted work has not landed, so its code may not be in the
    /// publisher's base yet: it is still compared, as the local service does.
    #[test]
    fn accepted_work_is_still_a_candidate_until_it_lands() {
        let source = publisher("int_new", Operation::Replace);
        let plan = plan_publish_intent(
            &source,
            &[fact("int_accepted", Operation::Extend, "ACCEPTED")],
        );
        assert_eq!(plan.active_candidate_ids, ["int_accepted"]);
        assert_eq!(plan.conflicts.len(), 1);
    }

    /// The publisher's own other intent on the same task is the same plan:
    /// no conflict and no related entry, only the id to warn about. Another
    /// task of the same agent, or the same task of another agent, is compared
    /// as usual.
    #[test]
    fn the_same_agent_on_the_same_task_plans_no_conflict_against_itself() {
        let source = publisher("int_new", Operation::Replace);
        let mut own = fact("int_own", Operation::Extend, "IN_PROGRESS");
        own.agent_id = "agt_publisher".to_string();
        own.task_id = "tsk_publisher".to_string();
        let plan = plan_publish_intent(&source, std::slice::from_ref(&own));
        assert!(plan.conflicts.is_empty(), "{:?}", plan.conflicts);
        assert!(plan.related_candidates.is_empty());
        assert_eq!(plan.same_plan_candidate_ids, ["int_own"]);

        let mut other_task = own.clone();
        other_task.task_id = "tsk_elsewhere".to_string();
        assert_eq!(
            plan_publish_intent(&source, &[other_task]).conflicts.len(),
            1
        );
        let mut other_agent = own;
        other_agent.agent_id = "agt_elsewhere".to_string();
        assert_eq!(
            plan_publish_intent(&source, &[other_agent]).conflicts.len(),
            1
        );
    }

    /// Against stopped work only a finding that would block acceptance is
    /// recorded; the candidate is still listed as related.
    #[test]
    fn stopped_work_records_only_a_blocking_finding() {
        let duplicate = publisher("int_new", Operation::Extend);
        let mut stopped = fact("int_stopped", Operation::Extend, "IN_PROGRESS");
        stopped.owner_stopped = true;
        let plan = plan_publish_intent(&duplicate, std::slice::from_ref(&stopped));
        assert!(
            plan.conflicts
                .iter()
                .all(|planned| planned.finding.severity == "HIGH"),
            "{:?}",
            plan.conflicts
        );
        assert_eq!(plan.related_candidates.len(), 1);

        let replacement = publisher("int_new", Operation::Replace);
        let plan = plan_publish_intent(&replacement, &[stopped]);
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.conflicts[0].finding.severity, "HIGH");
    }
}
