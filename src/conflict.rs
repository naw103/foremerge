//! Compatibility facade for the reusable Foremerge semantic detector.

use crate::model::{Conflict, Scope};
use chrono::Utc;
pub use foremerge_core::conflict::*;
#[allow(unused_imports)]
pub use foremerge_core::conflict::{
    DeclaredOverlap, IntentCandidate, declared_overlaps, infer_operation, overlap_views, tokenize,
};
use uuid::Uuid;

/// Detect a pair using the shared deterministic engine, then add the local
/// product's persistence-owned conflict identity and lifecycle metadata.
pub fn detect_pair(source: &IntentCandidate, target: &IntentCandidate) -> Vec<Conflict> {
    foremerge_core::conflict::detect_pair(source, target)
        .into_iter()
        .map(materialize_finding)
        .collect()
}

/// Preserve the original local API while keeping claim overlap detection pure
/// in `foremerge-core`.
pub fn claim_overlap_conflict(
    source_intent_id: &str,
    target_intent_id: &str,
    scope: &Scope,
) -> Conflict {
    materialize_finding(foremerge_core::conflict::claim_overlap_finding(
        source_intent_id,
        target_intent_id,
        scope,
    ))
}

pub(crate) fn materialize_finding(finding: foremerge_protocol::ConflictFinding) -> Conflict {
    Conflict {
        id: format!("cfl_{}", Uuid::new_v4().simple()),
        kind: finding.kind,
        severity: finding.severity,
        score: finding.score,
        source_intent_id: finding.source_intent_id,
        target_intent_id: finding.target_intent_id,
        scope: finding.scope,
        explanation: finding.explanation,
        suggestion: finding.suggestion,
        evidence: finding.evidence,
        status: "OPEN".to_string(),
        detected_at: Utc::now().to_rfc3339(),
        previously_settled: false,
    }
}
