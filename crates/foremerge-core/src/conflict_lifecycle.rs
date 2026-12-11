//! Pure conflict coordination, approval, and resolution planning.

use foremerge_protocol::{
    ApproveConflictResolutionRequest, ConflictCoordinationDecision, ConflictCoordinationPlan,
    ConflictLifecycleFacts, ConflictLifecycleNoOpReason, ConflictLifecyclePlan,
    ConflictResolutionApprovalDecision, ConflictResolutionApprovalFact,
    ConflictResolutionApprovalPlan, ConflictResolutionDecision, ConflictResolutionPlan,
    ConflictSettledNoOp, ConflictStatusTransition, CoordinateConflictRequest,
    LinkedCoordinationMessageFact, ResolveConflictSyncRequest,
};
use sha2::{Digest, Sha256};
use std::fmt::{self, Display, Formatter};

pub const MAX_CONFLICT_MESSAGE_BYTES: usize = 4 * 1024;
pub const MAX_CONFLICT_RESOLUTION_BYTES: usize = 256;
pub const MAX_CONFLICT_RATIONALE_BYTES: usize = 4 * 1024;
pub const MAX_CONFLICT_IDENTIFIER_BYTES: usize = 128;
pub const MAX_COORDINATION_MESSAGE_IDS: usize = 32;

const RESOLUTION_DIGEST_DOMAIN: &[u8] = b"foremerge.conflict-resolution.v1\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictLifecyclePlanErrorKind {
    InvalidRequest,
    ForbiddenActor,
    InvalidCanonicalFacts,
    MissingApproval,
    MismatchedApproval,
}

impl ConflictLifecyclePlanErrorKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "INVALID_INPUT",
            Self::ForbiddenActor => "FORBIDDEN",
            Self::InvalidCanonicalFacts => "INVALID_CANONICAL_FACTS",
            Self::MissingApproval => "APPROVAL_REQUIRED",
            Self::MismatchedApproval => "APPROVAL_MISMATCH",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictLifecyclePlanError {
    kind: ConflictLifecyclePlanErrorKind,
    message: String,
}

impl ConflictLifecyclePlanError {
    fn new(kind: ConflictLifecyclePlanErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(ConflictLifecyclePlanErrorKind::InvalidRequest, message)
    }

    fn forbidden_actor(message: impl Into<String>) -> Self {
        Self::new(ConflictLifecyclePlanErrorKind::ForbiddenActor, message)
    }

    fn invalid_facts(message: impl Into<String>) -> Self {
        Self::new(
            ConflictLifecyclePlanErrorKind::InvalidCanonicalFacts,
            message,
        )
    }

    fn missing_approval(message: impl Into<String>) -> Self {
        Self::new(ConflictLifecyclePlanErrorKind::MissingApproval, message)
    }

    fn mismatched_approval(message: impl Into<String>) -> Self {
        Self::new(ConflictLifecyclePlanErrorKind::MismatchedApproval, message)
    }

    pub fn kind(&self) -> ConflictLifecyclePlanErrorKind {
        self.kind
    }

    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl Display for ConflictLifecyclePlanError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code(), self.message)
    }
}

impl std::error::Error for ConflictLifecyclePlanError {}

/// Plan a conflict-linked conversation message without treating it as assent.
pub fn plan_conflict_coordination(
    facts: &ConflictLifecycleFacts,
    request: CoordinateConflictRequest,
) -> Result<ConflictCoordinationDecision, ConflictLifecyclePlanError> {
    let parties = validate_facts(facts)?;
    validate_request_identifier(&request.message_id, "message_id", "msg_")?;
    validate_request_identifier(&request.conflict_id, "conflict_id", "cfl_")?;
    validate_request_identifier(&request.from_agent_id, "from_agent_id", "agt_")?;
    validate_request_identifier(&request.to_agent_id, "to_agent_id", "agt_")?;
    require_matching_conflict(facts, &request.conflict_id)?;
    parties.require_exchange(&request.from_agent_id, &request.to_agent_id)?;
    let message = normalize_text("message", request.message, MAX_CONFLICT_MESSAGE_BYTES)?;

    if facts.status.is_settled() {
        return Ok(settled_noop(facts));
    }

    Ok(ConflictLifecyclePlan::Apply {
        plan: ConflictCoordinationPlan {
            message_id: request.message_id,
            conflict_id: request.conflict_id,
            linked_intent_id: linked_intent_id(facts).to_string(),
            from_agent_id: request.from_agent_id,
            to_agent_id: request.to_agent_id,
            message,
            transition: coordinating_transition(facts.status),
        },
    })
}

/// Plan explicit assent to an exact normalized conflict-resolution proposal.
pub fn plan_conflict_resolution_approval(
    facts: &ConflictLifecycleFacts,
    request: ApproveConflictResolutionRequest,
) -> Result<ConflictResolutionApprovalDecision, ConflictLifecyclePlanError> {
    let parties = validate_facts(facts)?;
    validate_request_identifier(&request.approval_id, "approval_id", "apr_")?;
    validate_request_identifier(&request.conflict_id, "conflict_id", "cfl_")?;
    validate_request_identifier(&request.agent_id, "agent_id", "agt_")?;
    require_matching_conflict(facts, &request.conflict_id)?;
    parties.require_actor(&request.agent_id, "approver")?;
    let proposal = normalize_proposal(&request.conflict_id, request.resolution, request.rationale)?;

    if facts.status.is_settled() {
        return Ok(settled_noop(facts));
    }

    Ok(ConflictLifecyclePlan::Apply {
        plan: ConflictResolutionApprovalPlan {
            approval_id: request.approval_id,
            conflict_id: request.conflict_id,
            linked_intent_id: linked_intent_id(facts).to_string(),
            approver_agent_id: request.agent_id,
            resolution: proposal.resolution,
            rationale: proposal.rationale,
            proposal_digest: proposal.digest,
            transition: coordinating_transition(facts.status),
        },
    })
}

/// Plan a party-approved resolution without consulting storage.
///
/// The resolver's request is its own explicit assent. With two distinct
/// owners, it must cite exactly one approval by the other current owner for the
/// same conflict and exact proposal digest. Conversation ids are bounded
/// provenance only and never participate in authorization.
pub fn plan_conflict_resolution(
    facts: &ConflictLifecycleFacts,
    request: ResolveConflictSyncRequest,
    coordination_messages: &[LinkedCoordinationMessageFact],
    approvals: &[ConflictResolutionApprovalFact],
) -> Result<ConflictResolutionDecision, ConflictLifecyclePlanError> {
    let parties = validate_facts(facts)?;
    validate_request_identifier(&request.conflict_id, "conflict_id", "cfl_")?;
    validate_request_identifier(&request.agent_id, "agent_id", "agt_")?;
    require_matching_conflict(facts, &request.conflict_id)?;
    parties.require_actor(&request.agent_id, "resolver")?;
    let proposal = normalize_proposal(&request.conflict_id, request.resolution, request.rationale)?;

    if request.coordination_message_ids.len() > MAX_COORDINATION_MESSAGE_IDS {
        return Err(ConflictLifecyclePlanError::invalid_request(format!(
            "coordination_message_ids must contain at most {MAX_COORDINATION_MESSAGE_IDS} entries before deduplication"
        )));
    }
    let mut coordination_message_ids = request.coordination_message_ids;
    for message_id in &coordination_message_ids {
        validate_request_identifier(message_id, "coordination_message_id", "msg_")?;
    }
    coordination_message_ids.sort();
    coordination_message_ids.dedup();
    validate_coordination_provenance(
        facts,
        &parties,
        &coordination_message_ids,
        coordination_messages,
    )?;

    let approval_ids = validate_approval_cardinality(&parties, request.approval_ids)?;
    validate_resolution_approval(
        facts,
        &parties,
        &request.agent_id,
        &proposal.digest,
        &approval_ids,
        approvals,
    )?;

    if facts.status.is_settled() {
        return Ok(settled_noop(facts));
    }

    Ok(ConflictLifecyclePlan::Apply {
        plan: ConflictResolutionPlan {
            conflict_id: request.conflict_id,
            linked_intent_id: linked_intent_id(facts).to_string(),
            resolver_agent_id: request.agent_id,
            resolution: proposal.resolution,
            rationale: proposal.rationale,
            coordination_message_ids,
            approval_ids,
            proposal_digest: proposal.digest,
            transition: ConflictStatusTransition {
                from: facts.status,
                to: foremerge_protocol::ConflictLifecycleStatus::Resolved,
            },
        },
    })
}

#[derive(Debug)]
struct PartyFacts<'a> {
    source: Option<&'a str>,
    target: &'a str,
}

impl PartyFacts<'_> {
    fn distinct(&self) -> bool {
        self.source.is_some_and(|source| source != self.target)
    }

    fn require_actor(&self, actor: &str, role: &str) -> Result<(), ConflictLifecyclePlanError> {
        if actor != self.target && self.source != Some(actor) {
            return Err(ConflictLifecyclePlanError::forbidden_actor(format!(
                "{role} must own a current endpoint intent in the conflict"
            )));
        }
        Ok(())
    }

    fn require_exchange(
        &self,
        sender: &str,
        recipient: &str,
    ) -> Result<(), ConflictLifecyclePlanError> {
        self.require_actor(sender, "sender")?;
        self.require_actor(recipient, "recipient")?;
        if self.distinct() {
            if sender == recipient {
                return Err(ConflictLifecyclePlanError::forbidden_actor(
                    "a two-party conflict message must be addressed to the other party",
                ));
            }
        } else if sender != recipient {
            return Err(ConflictLifecyclePlanError::forbidden_actor(
                "a single-owner conflict message must remain with that owner",
            ));
        }
        Ok(())
    }

    fn other_owner(&self, actor: &str) -> Option<&str> {
        if !self.distinct() {
            return None;
        }
        match self.source {
            Some(source) if actor == source => Some(self.target),
            Some(source) if actor == self.target => Some(source),
            _ => None,
        }
    }
}

fn validate_facts(
    facts: &ConflictLifecycleFacts,
) -> Result<PartyFacts<'_>, ConflictLifecyclePlanError> {
    validate_fact_identifier(&facts.conflict_id, "conflict_id", "cfl_")?;
    validate_fact_identifier(&facts.target_intent_id, "target_intent_id", "int_")?;
    validate_fact_identifier(&facts.target_agent_id, "target_agent_id", "agt_")?;

    match (&facts.source_intent_id, &facts.source_agent_id) {
        (None, None) => Ok(PartyFacts {
            source: None,
            target: &facts.target_agent_id,
        }),
        (Some(source_intent_id), Some(source_agent_id)) => {
            validate_fact_identifier(source_intent_id, "source_intent_id", "int_")?;
            validate_fact_identifier(source_agent_id, "source_agent_id", "agt_")?;
            if source_intent_id >= &facts.target_intent_id {
                return Err(ConflictLifecyclePlanError::invalid_facts(
                    "conflict intent endpoints must be distinct and ordered source before target",
                ));
            }
            Ok(PartyFacts {
                source: Some(source_agent_id),
                target: &facts.target_agent_id,
            })
        }
        _ => Err(ConflictLifecyclePlanError::invalid_facts(
            "source_intent_id and source_agent_id must either both be present or both be absent",
        )),
    }
}

fn linked_intent_id(facts: &ConflictLifecycleFacts) -> &str {
    facts
        .source_intent_id
        .as_deref()
        .unwrap_or(&facts.target_intent_id)
}

fn require_matching_conflict(
    facts: &ConflictLifecycleFacts,
    conflict_id: &str,
) -> Result<(), ConflictLifecyclePlanError> {
    if conflict_id != facts.conflict_id {
        return Err(ConflictLifecyclePlanError::invalid_request(
            "request conflict_id does not match the canonical conflict",
        ));
    }
    Ok(())
}

fn validate_approval_cardinality(
    parties: &PartyFacts<'_>,
    approval_ids: Vec<String>,
) -> Result<Vec<String>, ConflictLifecyclePlanError> {
    let expected = usize::from(parties.distinct());
    if approval_ids.len() != expected {
        if expected == 1 && approval_ids.is_empty() {
            return Err(ConflictLifecyclePlanError::missing_approval(
                "two-party resolution requires exactly one approval by the other current owner",
            ));
        }
        return Err(ConflictLifecyclePlanError::mismatched_approval(
            if expected == 1 {
                "two-party resolution must cite exactly one approval"
            } else {
                "single-owner resolution must not cite an approval"
            },
        ));
    }
    for approval_id in &approval_ids {
        validate_request_identifier(approval_id, "approval_id", "apr_")?;
    }
    Ok(approval_ids)
}

fn validate_coordination_provenance(
    facts: &ConflictLifecycleFacts,
    parties: &PartyFacts<'_>,
    cited_ids: &[String],
    messages: &[LinkedCoordinationMessageFact],
) -> Result<(), ConflictLifecyclePlanError> {
    for message_id in cited_ids {
        let matches = messages
            .iter()
            .filter(|message| message.message_id == *message_id)
            .collect::<Vec<_>>();
        let message = match matches.as_slice() {
            [] => {
                return Err(ConflictLifecyclePlanError::invalid_request(format!(
                    "cited coordination message {message_id} does not exist"
                )));
            }
            [message] => *message,
            _ => {
                return Err(ConflictLifecyclePlanError::invalid_request(format!(
                    "cited coordination message {message_id} is not unique"
                )));
            }
        };
        validate_identifier(
            &message.message_id,
            "stored message_id",
            "msg_",
            ConflictLifecyclePlanError::invalid_request,
        )?;
        validate_identifier(
            &message.conflict_id,
            "stored message conflict_id",
            "cfl_",
            ConflictLifecyclePlanError::invalid_request,
        )?;
        validate_identifier(
            &message.author_agent_id,
            "stored message author_agent_id",
            "agt_",
            ConflictLifecyclePlanError::invalid_request,
        )?;
        validate_identifier(
            &message.recipient_agent_id,
            "stored message recipient_agent_id",
            "agt_",
            ConflictLifecyclePlanError::invalid_request,
        )?;
        if message.conflict_id != facts.conflict_id {
            return Err(ConflictLifecyclePlanError::invalid_request(format!(
                "cited coordination message {message_id} belongs to another conflict"
            )));
        }
        parties
            .require_exchange(&message.author_agent_id, &message.recipient_agent_id)
            .map_err(|_| {
                ConflictLifecyclePlanError::invalid_request(format!(
                    "cited coordination message {message_id} is not a valid party-to-party exchange"
                ))
            })?;
    }
    Ok(())
}

fn validate_resolution_approval(
    facts: &ConflictLifecycleFacts,
    parties: &PartyFacts<'_>,
    resolver_agent_id: &str,
    proposal_digest: &str,
    approval_ids: &[String],
    approvals: &[ConflictResolutionApprovalFact],
) -> Result<(), ConflictLifecyclePlanError> {
    let Some(approval_id) = approval_ids.first() else {
        return Ok(());
    };
    let matches = approvals
        .iter()
        .filter(|approval| approval.approval_id == *approval_id)
        .collect::<Vec<_>>();
    let approval = match matches.as_slice() {
        [] => {
            return Err(ConflictLifecyclePlanError::missing_approval(format!(
                "cited approval {approval_id} does not exist"
            )));
        }
        [approval] => *approval,
        _ => {
            return Err(ConflictLifecyclePlanError::mismatched_approval(format!(
                "cited approval {approval_id} is not unique"
            )));
        }
    };

    validate_approval_fact(approval)?;
    let expected_approver = parties
        .other_owner(resolver_agent_id)
        .expect("approval exists only for distinct valid parties");
    if approval.conflict_id != facts.conflict_id {
        return Err(ConflictLifecyclePlanError::mismatched_approval(format!(
            "cited approval {approval_id} belongs to another conflict"
        )));
    }
    if approval.approver_agent_id != expected_approver {
        return Err(ConflictLifecyclePlanError::mismatched_approval(format!(
            "cited approval {approval_id} is not by the other current owner"
        )));
    }
    if approval.proposal_digest != proposal_digest {
        return Err(ConflictLifecyclePlanError::mismatched_approval(format!(
            "cited approval {approval_id} is for another resolution proposal"
        )));
    }
    Ok(())
}

fn validate_approval_fact(
    approval: &ConflictResolutionApprovalFact,
) -> Result<(), ConflictLifecyclePlanError> {
    validate_identifier(
        &approval.approval_id,
        "stored approval_id",
        "apr_",
        ConflictLifecyclePlanError::mismatched_approval,
    )?;
    validate_identifier(
        &approval.conflict_id,
        "stored approval conflict_id",
        "cfl_",
        ConflictLifecyclePlanError::mismatched_approval,
    )?;
    validate_identifier(
        &approval.approver_agent_id,
        "stored approver_agent_id",
        "agt_",
        ConflictLifecyclePlanError::mismatched_approval,
    )?;
    let digest = approval
        .proposal_digest
        .strip_prefix("sha256:")
        .filter(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
    if digest.is_none() {
        return Err(ConflictLifecyclePlanError::mismatched_approval(
            "stored proposal_digest must be sha256 followed by 64 lowercase hexadecimal digits",
        ));
    }
    Ok(())
}

struct NormalizedProposal {
    resolution: String,
    rationale: String,
    digest: String,
}

fn normalize_proposal(
    conflict_id: &str,
    resolution: String,
    rationale: String,
) -> Result<NormalizedProposal, ConflictLifecyclePlanError> {
    let resolution = normalize_text("resolution", resolution, MAX_CONFLICT_RESOLUTION_BYTES)?;
    let rationale = normalize_text("rationale", rationale, MAX_CONFLICT_RATIONALE_BYTES)?;
    let digest = proposal_digest(conflict_id, &resolution, &rationale);
    Ok(NormalizedProposal {
        resolution,
        rationale,
        digest,
    })
}

/// Normalize a proposal and compute its canonical domain-separated digest.
///
/// Adapters use this when checking persisted approvals or snapshots without
/// reimplementing newline, control-character, length, or framing rules.
pub fn conflict_resolution_proposal_digest(
    conflict_id: &str,
    resolution: &str,
    rationale: &str,
) -> Result<String, ConflictLifecyclePlanError> {
    validate_request_identifier(conflict_id, "conflict_id", "cfl_")?;
    Ok(normalize_proposal(conflict_id, resolution.into(), rationale.into())?.digest)
}

fn proposal_digest(conflict_id: &str, resolution: &str, rationale: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(RESOLUTION_DIGEST_DOMAIN);
    for value in [conflict_id, resolution, rationale] {
        let length = u32::try_from(value.len()).expect("validated proposal fields fit in u32");
        digest.update(length.to_be_bytes());
        digest.update(value.as_bytes());
    }
    format!("sha256:{:x}", digest.finalize())
}

fn normalize_text(
    label: &str,
    value: String,
    maximum_bytes: usize,
) -> Result<String, ConflictLifecyclePlanError> {
    let value = normalize_newlines(&value);
    let value = value.trim();
    if value.is_empty() {
        return Err(ConflictLifecyclePlanError::invalid_request(format!(
            "{label} is required"
        )));
    }
    if value.chars().any(is_unsafe_control) {
        return Err(ConflictLifecyclePlanError::invalid_request(format!(
            "{label} contains an unsafe control character"
        )));
    }
    if value.len() > maximum_bytes {
        return Err(ConflictLifecyclePlanError::invalid_request(format!(
            "{label} must not exceed {maximum_bytes} bytes"
        )));
    }
    Ok(value.to_string())
}

fn normalize_newlines(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\r' {
            if characters.peek() == Some(&'\n') {
                characters.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(character);
        }
    }
    normalized
}

fn is_unsafe_control(character: char) -> bool {
    matches!(
        character,
        '\0'..='\u{0008}' | '\u{000B}'..='\u{001F}' | '\u{007F}'..='\u{009F}'
    )
}

fn validate_request_identifier(
    value: &str,
    label: &str,
    required_prefix: &str,
) -> Result<(), ConflictLifecyclePlanError> {
    validate_identifier(
        value,
        label,
        required_prefix,
        ConflictLifecyclePlanError::invalid_request,
    )
}

fn validate_fact_identifier(
    value: &str,
    label: &str,
    required_prefix: &str,
) -> Result<(), ConflictLifecyclePlanError> {
    validate_identifier(
        value,
        label,
        required_prefix,
        ConflictLifecyclePlanError::invalid_facts,
    )
}

fn validate_identifier(
    value: &str,
    label: &str,
    required_prefix: &str,
    error: impl FnOnce(String) -> ConflictLifecyclePlanError,
) -> Result<(), ConflictLifecyclePlanError> {
    if value.len() <= required_prefix.len()
        || value.len() > MAX_CONFLICT_IDENTIFIER_BYTES
        || !value.starts_with(required_prefix)
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(error(format!(
            "{label} must start with '{required_prefix}' and contain 1-{MAX_CONFLICT_IDENTIFIER_BYTES} ASCII letters, digits, dots, underscores, or hyphens"
        )));
    }
    Ok(())
}

fn coordinating_transition(
    from: foremerge_protocol::ConflictLifecycleStatus,
) -> ConflictStatusTransition {
    ConflictStatusTransition {
        from,
        to: foremerge_protocol::ConflictLifecycleStatus::Coordinating,
    }
}

fn settled_noop<T>(facts: &ConflictLifecycleFacts) -> ConflictLifecyclePlan<T> {
    ConflictLifecyclePlan::NoOp {
        result: ConflictSettledNoOp {
            conflict_id: facts.conflict_id.clone(),
            status: facts.status,
            reason: ConflictLifecycleNoOpReason::ConflictSettled,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foremerge_protocol::ConflictLifecycleStatus;

    fn facts(status: ConflictLifecycleStatus) -> ConflictLifecycleFacts {
        ConflictLifecycleFacts {
            conflict_id: "cfl_payments".into(),
            source_intent_id: Some("int_alpha".into()),
            target_intent_id: "int_beta".into(),
            source_agent_id: Some("agt_alpha".into()),
            target_agent_id: "agt_beta".into(),
            status,
        }
    }

    fn legacy_facts(status: ConflictLifecycleStatus) -> ConflictLifecycleFacts {
        ConflictLifecycleFacts {
            conflict_id: "cfl_legacy".into(),
            source_intent_id: None,
            target_intent_id: "int_target".into(),
            source_agent_id: None,
            target_agent_id: "agt_owner".into(),
            status,
        }
    }

    fn coordinate() -> CoordinateConflictRequest {
        CoordinateConflictRequest {
            message_id: "msg_alpha".into(),
            conflict_id: "cfl_payments".into(),
            from_agent_id: "agt_alpha".into(),
            to_agent_id: "agt_beta".into(),
            message: "  Keep the current provider contract.  ".into(),
        }
    }

    fn approval_request(agent_id: &str) -> ApproveConflictResolutionRequest {
        ApproveConflictResolutionRequest {
            approval_id: "apr_beta".into(),
            conflict_id: "cfl_payments".into(),
            agent_id: agent_id.into(),
            resolution: "  Preserve\r\nthe interface  ".into(),
            rationale: "  Both parties agreed.\rRecord the boundary.  ".into(),
        }
    }

    fn resolve_request(agent_id: &str) -> ResolveConflictSyncRequest {
        ResolveConflictSyncRequest {
            conflict_id: "cfl_payments".into(),
            agent_id: agent_id.into(),
            resolution: "Preserve\nthe interface".into(),
            rationale: "Both parties agreed.\nRecord the boundary.".into(),
            coordination_message_ids: vec!["msg_beta".into(), "msg_alpha".into()],
            approval_ids: vec!["apr_beta".into()],
        }
    }

    fn approval_fact(plan: &ConflictResolutionApprovalPlan) -> ConflictResolutionApprovalFact {
        ConflictResolutionApprovalFact {
            approval_id: plan.approval_id.clone(),
            conflict_id: plan.conflict_id.clone(),
            approver_agent_id: plan.approver_agent_id.clone(),
            proposal_digest: plan.proposal_digest.clone(),
        }
    }

    fn coordination_facts() -> Vec<LinkedCoordinationMessageFact> {
        vec![
            LinkedCoordinationMessageFact {
                message_id: "msg_alpha".into(),
                conflict_id: "cfl_payments".into(),
                author_agent_id: "agt_alpha".into(),
                recipient_agent_id: "agt_beta".into(),
            },
            LinkedCoordinationMessageFact {
                message_id: "msg_beta".into(),
                conflict_id: "cfl_payments".into(),
                author_agent_id: "agt_beta".into(),
                recipient_agent_id: "agt_alpha".into(),
            },
        ]
    }

    fn apply<T>(decision: ConflictLifecyclePlan<T>) -> T {
        match decision {
            ConflictLifecyclePlan::Apply { plan } => plan,
            ConflictLifecyclePlan::NoOp { result } => panic!("unexpected no-op: {result:?}"),
        }
    }

    #[test]
    fn coordination_is_conversation_only_and_normalizes_safe_text() {
        let plan = apply(
            plan_conflict_coordination(&facts(ConflictLifecycleStatus::Open), coordinate())
                .unwrap(),
        );
        assert_eq!(plan.message, "Keep the current provider contract.");
        assert_eq!(plan.linked_intent_id, "int_alpha");
        assert_eq!(plan.transition.from, ConflictLifecycleStatus::Open);
        assert_eq!(plan.transition.to, ConflictLifecycleStatus::Coordinating);
    }

    #[test]
    fn approval_normalizes_and_binds_the_exact_proposal() {
        let plan = apply(
            plan_conflict_resolution_approval(
                &facts(ConflictLifecycleStatus::Open),
                approval_request("agt_beta"),
            )
            .unwrap(),
        );
        assert_eq!(plan.resolution, "Preserve\nthe interface");
        assert_eq!(plan.rationale, "Both parties agreed.\nRecord the boundary.");
        assert_eq!(
            plan.proposal_digest,
            "sha256:bd7b4baf06409c35dcd09fe98f62b68fdfff3ac1eb46e5d841c3de1f24acfd7c"
        );
        assert_eq!(plan.transition.to, ConflictLifecycleStatus::Coordinating);
    }

    #[test]
    fn two_owner_resolution_requires_other_owners_exact_approval() {
        let approval = apply(
            plan_conflict_resolution_approval(
                &facts(ConflictLifecycleStatus::Coordinating),
                approval_request("agt_beta"),
            )
            .unwrap(),
        );
        let plan = apply(
            plan_conflict_resolution(
                &facts(ConflictLifecycleStatus::Coordinating),
                resolve_request("agt_alpha"),
                &coordination_facts(),
                &[approval_fact(&approval)],
            )
            .unwrap(),
        );
        assert_eq!(plan.approval_ids, ["apr_beta"]);
        assert_eq!(plan.proposal_digest, approval.proposal_digest);
        assert_eq!(plan.coordination_message_ids, ["msg_alpha", "msg_beta"]);
        assert_eq!(plan.transition.to, ConflictLifecycleStatus::Resolved);
    }

    #[test]
    fn coordination_messages_cannot_substitute_for_approval() {
        let mut request = resolve_request("agt_alpha");
        request.approval_ids.clear();
        let error = plan_conflict_resolution(
            &facts(ConflictLifecycleStatus::Coordinating),
            request,
            &coordination_facts(),
            &[],
        )
        .unwrap_err();
        assert_eq!(
            error.kind(),
            ConflictLifecyclePlanErrorKind::MissingApproval
        );
    }

    #[test]
    fn wrong_approver_conflict_or_digest_is_rejected_distinctly() {
        let approval = apply(
            plan_conflict_resolution_approval(
                &facts(ConflictLifecycleStatus::Coordinating),
                approval_request("agt_beta"),
            )
            .unwrap(),
        );
        for mutate in 0..3 {
            let mut fact = approval_fact(&approval);
            match mutate {
                0 => fact.approver_agent_id = "agt_alpha".into(),
                1 => fact.conflict_id = "cfl_other".into(),
                _ => fact.proposal_digest = format!("sha256:{}", "0".repeat(64)),
            }
            let error = plan_conflict_resolution(
                &facts(ConflictLifecycleStatus::Coordinating),
                resolve_request("agt_alpha"),
                &coordination_facts(),
                &[fact],
            )
            .unwrap_err();
            assert_eq!(
                error.kind(),
                ConflictLifecyclePlanErrorKind::MismatchedApproval
            );
        }
    }

    #[test]
    fn missing_or_duplicate_approval_fact_is_distinguished() {
        let error = plan_conflict_resolution(
            &facts(ConflictLifecycleStatus::Coordinating),
            resolve_request("agt_alpha"),
            &coordination_facts(),
            &[],
        )
        .unwrap_err();
        assert_eq!(
            error.kind(),
            ConflictLifecyclePlanErrorKind::MissingApproval
        );

        let approval = apply(
            plan_conflict_resolution_approval(
                &facts(ConflictLifecycleStatus::Coordinating),
                approval_request("agt_beta"),
            )
            .unwrap(),
        );
        let fact = approval_fact(&approval);
        let error = plan_conflict_resolution(
            &facts(ConflictLifecycleStatus::Coordinating),
            resolve_request("agt_alpha"),
            &coordination_facts(),
            &[fact.clone(), fact],
        )
        .unwrap_err();
        assert_eq!(
            error.kind(),
            ConflictLifecyclePlanErrorKind::MismatchedApproval
        );
    }

    #[test]
    fn a_different_proposal_cannot_reuse_an_approval() {
        let approval = apply(
            plan_conflict_resolution_approval(
                &facts(ConflictLifecycleStatus::Coordinating),
                approval_request("agt_beta"),
            )
            .unwrap(),
        );
        let mut request = resolve_request("agt_alpha");
        request.rationale.push_str(" Changed.");
        let error = plan_conflict_resolution(
            &facts(ConflictLifecycleStatus::Coordinating),
            request,
            &coordination_facts(),
            &[approval_fact(&approval)],
        )
        .unwrap_err();
        assert_eq!(
            error.kind(),
            ConflictLifecyclePlanErrorKind::MismatchedApproval
        );
    }

    #[test]
    fn legacy_single_endpoint_and_same_owner_conflicts_need_no_approval() {
        let mut request = ResolveConflictSyncRequest {
            conflict_id: "cfl_legacy".into(),
            agent_id: "agt_owner".into(),
            resolution: "Keep the target".into(),
            rationale: "Only one endpoint owner exists.".into(),
            coordination_message_ids: vec![],
            approval_ids: vec![],
        };
        let plan = apply(
            plan_conflict_resolution(
                &legacy_facts(ConflictLifecycleStatus::Open),
                request.clone(),
                &[],
                &[],
            )
            .unwrap(),
        );
        assert_eq!(plan.linked_intent_id, "int_target");

        let mut same_owner = facts(ConflictLifecycleStatus::Open);
        same_owner.target_agent_id = "agt_alpha".into();
        request.conflict_id = "cfl_payments".into();
        request.agent_id = "agt_alpha".into();
        assert!(plan_conflict_resolution(&same_owner, request, &[], &[]).is_ok());
    }

    #[test]
    fn single_owner_resolution_rejects_approval_ids() {
        let mut request = ResolveConflictSyncRequest {
            conflict_id: "cfl_legacy".into(),
            agent_id: "agt_owner".into(),
            resolution: "Keep the target".into(),
            rationale: "Only one endpoint owner exists.".into(),
            coordination_message_ids: vec![],
            approval_ids: vec!["apr_unneeded".into()],
        };
        let error = plan_conflict_resolution(
            &legacy_facts(ConflictLifecycleStatus::Open),
            request.clone(),
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(
            error.kind(),
            ConflictLifecyclePlanErrorKind::MismatchedApproval
        );
        request.approval_ids.clear();
        assert!(
            plan_conflict_resolution(
                &legacy_facts(ConflictLifecycleStatus::Open),
                request,
                &[],
                &[]
            )
            .is_ok()
        );
    }

    #[test]
    fn optional_source_facts_are_all_or_none_and_canonical() {
        let mut invalid = facts(ConflictLifecycleStatus::Open);
        invalid.source_agent_id = None;
        let error = plan_conflict_coordination(&invalid, coordinate()).unwrap_err();
        assert_eq!(
            error.kind(),
            ConflictLifecyclePlanErrorKind::InvalidCanonicalFacts
        );

        let mut invalid = facts(ConflictLifecycleStatus::Open);
        invalid.source_intent_id = Some("int_zeta".into());
        let error = plan_conflict_coordination(&invalid, coordinate()).unwrap_err();
        assert_eq!(
            error.kind(),
            ConflictLifecyclePlanErrorKind::InvalidCanonicalFacts
        );
    }

    #[test]
    fn actor_errors_are_distinct_from_invalid_requests() {
        let mut request = approval_request("agt_intruder");
        let error = plan_conflict_resolution_approval(
            &facts(ConflictLifecycleStatus::Open),
            request.clone(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ConflictLifecyclePlanErrorKind::ForbiddenActor);

        request.conflict_id = "cfl_other".into();
        let error =
            plan_conflict_resolution_approval(&facts(ConflictLifecycleStatus::Open), request)
                .unwrap_err();
        assert_eq!(error.kind(), ConflictLifecyclePlanErrorKind::InvalidRequest);
    }

    #[test]
    fn normalization_rejects_unsafe_controls_and_allows_lf_and_tab() {
        let mut request = coordinate();
        request.message = "line one\r\n\tline two\rline three".into();
        let plan = apply(
            plan_conflict_coordination(&facts(ConflictLifecycleStatus::Open), request).unwrap(),
        );
        assert_eq!(plan.message, "line one\n\tline two\nline three");

        for unsafe_text in ["nul\0byte", "escape\u{001b}code", "c1\u{0085}code"] {
            let mut request = coordinate();
            request.message = unsafe_text.into();
            assert!(
                plan_conflict_coordination(&facts(ConflictLifecycleStatus::Open), request).is_err()
            );
        }
    }

    #[test]
    fn text_limits_are_utf8_bytes_after_normalization_and_trim() {
        let mut request = coordinate();
        request.message = format!(" {} ", "x".repeat(MAX_CONFLICT_MESSAGE_BYTES));
        assert!(plan_conflict_coordination(&facts(ConflictLifecycleStatus::Open), request).is_ok());
        let mut request = coordinate();
        request.message = "é".repeat(MAX_CONFLICT_MESSAGE_BYTES / 2 + 1);
        assert!(
            plan_conflict_coordination(&facts(ConflictLifecycleStatus::Open), request).is_err()
        );

        let mut request = approval_request("agt_beta");
        request.resolution = "x".repeat(MAX_CONFLICT_RESOLUTION_BYTES + 1);
        assert!(
            plan_conflict_resolution_approval(&facts(ConflictLifecycleStatus::Open), request)
                .is_err()
        );
        let mut request = approval_request("agt_beta");
        request.rationale = "x".repeat(MAX_CONFLICT_RATIONALE_BYTES + 1);
        assert!(
            plan_conflict_resolution_approval(&facts(ConflictLifecycleStatus::Open), request)
                .is_err()
        );
    }

    #[test]
    fn coordination_provenance_is_bounded_before_deduplication() {
        let approval = apply(
            plan_conflict_resolution_approval(
                &facts(ConflictLifecycleStatus::Coordinating),
                approval_request("agt_beta"),
            )
            .unwrap(),
        );
        let mut request = resolve_request("agt_alpha");
        request.coordination_message_ids = vec!["msg_same".into(); MAX_COORDINATION_MESSAGE_IDS];
        let plan = apply(
            plan_conflict_resolution(
                &facts(ConflictLifecycleStatus::Coordinating),
                request.clone(),
                &[LinkedCoordinationMessageFact {
                    message_id: "msg_same".into(),
                    conflict_id: "cfl_payments".into(),
                    author_agent_id: "agt_alpha".into(),
                    recipient_agent_id: "agt_beta".into(),
                }],
                &[approval_fact(&approval)],
            )
            .unwrap(),
        );
        assert_eq!(plan.coordination_message_ids, ["msg_same"]);

        request.coordination_message_ids.push("msg_same".into());
        let error = plan_conflict_resolution(
            &facts(ConflictLifecycleStatus::Coordinating),
            request,
            &[],
            &[approval_fact(&approval)],
        )
        .unwrap_err();
        assert_eq!(error.kind(), ConflictLifecyclePlanErrorKind::InvalidRequest);
    }

    #[test]
    fn cited_coordination_provenance_must_be_real_and_same_conflict() {
        let approval = apply(
            plan_conflict_resolution_approval(
                &facts(ConflictLifecycleStatus::Coordinating),
                approval_request("agt_beta"),
            )
            .unwrap(),
        );
        let error = plan_conflict_resolution(
            &facts(ConflictLifecycleStatus::Coordinating),
            resolve_request("agt_alpha"),
            &[],
            &[approval_fact(&approval)],
        )
        .unwrap_err();
        assert_eq!(error.kind(), ConflictLifecyclePlanErrorKind::InvalidRequest);

        let mut messages = coordination_facts();
        messages[1].conflict_id = "cfl_other".into();
        let error = plan_conflict_resolution(
            &facts(ConflictLifecycleStatus::Coordinating),
            resolve_request("agt_alpha"),
            &messages,
            &[approval_fact(&approval)],
        )
        .unwrap_err();
        assert_eq!(error.kind(), ConflictLifecyclePlanErrorKind::InvalidRequest);
    }

    #[test]
    fn digest_helper_uses_the_same_normalization_and_length_framing() {
        assert_eq!(
            conflict_resolution_proposal_digest(
                "cfl_payments",
                "  Preserve\r\nthe interface  ",
                "  Both parties agreed.\rRecord the boundary.  "
            )
            .unwrap(),
            "sha256:bd7b4baf06409c35dcd09fe98f62b68fdfff3ac1eb46e5d841c3de1f24acfd7c"
        );
        assert_ne!(
            conflict_resolution_proposal_digest("cfl_ab", "c", "d").unwrap(),
            conflict_resolution_proposal_digest("cfl_a", "bc", "d").unwrap()
        );
    }

    #[test]
    fn identifiers_enforce_prefix_alphabet_and_128_byte_limit() {
        let mut request = approval_request("agt_beta");
        request.approval_id = format!("apr_{}", "x".repeat(124));
        assert_eq!(request.approval_id.len(), MAX_CONFLICT_IDENTIFIER_BYTES);
        assert!(
            plan_conflict_resolution_approval(&facts(ConflictLifecycleStatus::Open), request)
                .is_ok()
        );
        let mut request = approval_request("agt_beta");
        request.approval_id = format!("apr_{}", "x".repeat(125));
        assert!(
            plan_conflict_resolution_approval(&facts(ConflictLifecycleStatus::Open), request)
                .is_err()
        );
    }

    #[test]
    fn only_well_formed_authorized_terminal_commands_are_noops() {
        let terminal = facts(ConflictLifecycleStatus::Resolved);
        let approval = apply(
            plan_conflict_resolution_approval(
                &facts(ConflictLifecycleStatus::Coordinating),
                approval_request("agt_beta"),
            )
            .unwrap(),
        );
        let decision = plan_conflict_resolution(
            &terminal,
            resolve_request("agt_alpha"),
            &coordination_facts(),
            &[approval_fact(&approval)],
        )
        .unwrap();
        assert!(matches!(decision, ConflictLifecyclePlan::NoOp { .. }));

        let mut malformed = resolve_request("agt_alpha");
        malformed.resolution = "bad\0proposal".into();
        assert_eq!(
            plan_conflict_resolution(
                &terminal,
                malformed,
                &coordination_facts(),
                &[approval_fact(&approval)]
            )
            .unwrap_err()
            .kind(),
            ConflictLifecyclePlanErrorKind::InvalidRequest
        );
        let mut unauthorized = resolve_request("agt_intruder");
        unauthorized.approval_ids = vec!["apr_beta".into()];
        assert_eq!(
            plan_conflict_resolution(
                &terminal,
                unauthorized,
                &coordination_facts(),
                &[approval_fact(&approval)]
            )
            .unwrap_err()
            .kind(),
            ConflictLifecyclePlanErrorKind::ForbiddenActor
        );
    }
}
