use foremerge::engine::{
    PublishIntentCandidateFact, PublishIntentSource, conflict::IntentCandidate, plan_publish_intent,
};
use foremerge::protocol::ScopeClaim;
use serde_json::Value;

fn candidate(value: &Value) -> IntentCandidate {
    IntentCandidate {
        id: value["id"].as_str().unwrap().to_string(),
        summary: value["summary"].as_str().unwrap().to_string(),
        scopes: serde_json::from_value::<Vec<ScopeClaim>>(value["scopes"].clone()).unwrap(),
    }
}

fn facts(value: &Value, key: &str) -> Vec<PublishIntentCandidateFact> {
    value[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|fact| PublishIntentCandidateFact {
            candidate: candidate(&fact["candidate"]),
            status: fact["status"].as_str().unwrap().to_string(),
            agent_id: fact["agent_id"].as_str().unwrap_or("agt_other").to_string(),
            task_id: fact["task_id"].as_str().unwrap_or("tsk_other").to_string(),
            owner_stopped: fact["owner_stopped"].as_bool().unwrap_or(false),
        })
        .collect()
}

#[test]
fn sqlite_and_postgres_fact_projections_produce_the_same_golden_plan() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/publish_intent_conformance.json")).unwrap();
    let source = PublishIntentSource {
        candidate: candidate(&fixture["source"]),
        agent_id: "agt_source".to_string(),
        task_id: "tsk_source".to_string(),
    };

    let sqlite = plan_publish_intent(&source, &facts(&fixture, "sqlite_candidates"));
    let postgres = plan_publish_intent(&source, &facts(&fixture, "postgres_candidates"));
    assert_eq!(sqlite, postgres);

    let expected = &fixture["expected"];
    assert_eq!(
        sqlite.active_candidate_ids,
        serde_json::from_value::<Vec<String>>(expected["active_candidate_ids"].clone()).unwrap()
    );
    assert_eq!(sqlite.conflicts.len(), 1);
    let conflict = &sqlite.conflicts[0];
    assert_eq!(conflict.identity.kind, expected["conflict_kind"]);
    assert_eq!(
        conflict.identity.source_intent_id.as_deref(),
        expected["source_intent_id"].as_str()
    );
    assert_eq!(
        conflict.identity.target_intent_id,
        expected["target_intent_id"]
    );
    assert_eq!(conflict.identity.scope_identity, expected["scope_identity"]);
    assert_eq!(
        conflict.finding.evidence["source_operation"],
        expected["source_operation"]
    );
    assert_eq!(
        conflict.finding.evidence["target_operation"],
        expected["target_operation"]
    );
}
