use foremerge::conflict::{IntentCandidate, claim_overlap_conflict, detect_pair};
use foremerge::model::{Conflict, Operation, Scope, ScopeClaim};

fn candidate(id: &str, summary: &str, operation: Operation) -> IntentCandidate {
    IntentCandidate {
        id: id.to_string(),
        summary: summary.to_string(),
        scopes: vec![ScopeClaim::new(
            Scope::parse("symbol:PaymentService").unwrap(),
            operation,
        )],
    }
}

#[test]
fn existing_root_detector_signatures_and_materialized_shape_are_preserved() {
    let detector: fn(&IntentCandidate, &IntentCandidate) -> Vec<Conflict> = detect_pair;
    let claim_detector: fn(&str, &str, &Scope) -> Conflict = claim_overlap_conflict;
    let replace = candidate(
        "int_replace",
        "Replace PaymentService with StripePaymentService",
        Operation::Replace,
    );
    let extend = candidate(
        "int_extend",
        "Add PayPal support to PaymentService",
        Operation::Extend,
    );

    let finding = foremerge::engine::conflict::detect_pair(&replace, &extend)
        .into_iter()
        .next()
        .unwrap();
    let conflict = detector(&replace, &extend).into_iter().next().unwrap();

    assert!(conflict.id.starts_with("cfl_"));
    assert_eq!(conflict.id.len(), 36);
    assert_eq!(conflict.status, "OPEN");
    assert!(!conflict.previously_settled);
    chrono::DateTime::parse_from_rfc3339(&conflict.detected_at).unwrap();
    assert_eq!(conflict.kind, finding.kind);
    assert_eq!(conflict.severity, finding.severity);
    assert_eq!(conflict.score, finding.score);
    assert_eq!(conflict.source_intent_id, finding.source_intent_id);
    assert_eq!(conflict.target_intent_id, finding.target_intent_id);
    assert_eq!(conflict.scope, finding.scope);
    assert_eq!(conflict.explanation, finding.explanation);
    assert_eq!(conflict.suggestion, finding.suggestion);
    assert_eq!(conflict.evidence, finding.evidence);

    let scope = Scope::parse("component:foremerge-core").unwrap();
    let claim = claim_detector("int_source", "int_target", &scope);
    assert!(claim.id.starts_with("cfl_"));
    assert_eq!(claim.kind, "overlapping_claim");
    assert_eq!(claim.status, "OPEN");
    assert!(!claim.previously_settled);
    chrono::DateTime::parse_from_rfc3339(&claim.detected_at).unwrap();
}
