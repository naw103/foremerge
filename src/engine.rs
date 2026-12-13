//! The conflict rules: pure functions over the [`protocol`](crate::protocol)
//! types, with no ledger, clock or network, so a Cloud coordinator that runs
//! them reaches the same findings as the local product.

pub mod conflict;
pub mod conflict_lifecycle;
pub mod dependency;
pub mod publish_intent;

pub use conflict::ConflictFinding;
pub use conflict_lifecycle::{
    ConflictLifecyclePlanError, ConflictLifecyclePlanErrorKind, MAX_CONFLICT_IDENTIFIER_BYTES,
    MAX_CONFLICT_MESSAGE_BYTES, MAX_CONFLICT_RATIONALE_BYTES, MAX_CONFLICT_RESOLUTION_BYTES,
    MAX_COORDINATION_MESSAGE_IDS, conflict_resolution_proposal_digest, plan_conflict_coordination,
    plan_conflict_resolution, plan_conflict_resolution_approval,
};
pub use publish_intent::{
    PublishIntentCandidateFact, PublishIntentPlanError, PublishIntentSource,
    is_publish_candidate_active, is_same_plan, normalize_publish_scopes, plan_conflict_lifecycle,
    plan_publish_intent, records_against_stopped_work,
};
