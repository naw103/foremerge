use foremerge::engine::{
    plan_conflict_coordination, plan_conflict_resolution, plan_conflict_resolution_approval,
};
use foremerge::protocol::{
    ApproveConflictResolutionRequest, ConflictLifecycleFacts, ConflictLifecyclePlan,
    ConflictLifecycleStatus, ConflictResolutionApprovalFact, CoordinateConflictRequest,
    LinkedCoordinationMessageFact, ResolveConflictSyncRequest,
};

fn sqlite_facts() -> ConflictLifecycleFacts {
    ConflictLifecycleFacts {
        conflict_id: "cfl_contract".into(),
        source_intent_id: Some("int_alpha".into()),
        target_intent_id: "int_beta".into(),
        source_agent_id: Some("agt_alpha".into()),
        target_agent_id: "agt_beta".into(),
        status: ConflictLifecycleStatus::Coordinating,
    }
}

fn postgres_facts() -> ConflictLifecycleFacts {
    // A second adapter projection written independently on purpose.
    ConflictLifecycleFacts {
        conflict_id: String::from("cfl_contract"),
        source_intent_id: Some(String::from("int_alpha")),
        target_intent_id: String::from("int_beta"),
        source_agent_id: Some(String::from("agt_alpha")),
        target_agent_id: String::from("agt_beta"),
        status: ConflictLifecycleStatus::Coordinating,
    }
}

fn messages() -> Vec<LinkedCoordinationMessageFact> {
    vec![
        LinkedCoordinationMessageFact {
            message_id: "msg_alpha".into(),
            conflict_id: "cfl_contract".into(),
            author_agent_id: "agt_alpha".into(),
            recipient_agent_id: "agt_beta".into(),
        },
        LinkedCoordinationMessageFact {
            message_id: "msg_beta".into(),
            conflict_id: "cfl_contract".into(),
            author_agent_id: "agt_beta".into(),
            recipient_agent_id: "agt_alpha".into(),
        },
    ]
}

#[test]
fn sqlite_and_postgres_fact_projections_produce_identical_lifecycle_plans() {
    let coordination = CoordinateConflictRequest {
        message_id: "msg_followup".into(),
        conflict_id: "cfl_contract".into(),
        from_agent_id: "agt_alpha".into(),
        to_agent_id: "agt_beta".into(),
        message: "  Keep the interface stable.  ".into(),
    };
    assert_eq!(
        plan_conflict_coordination(&sqlite_facts(), coordination.clone()).unwrap(),
        plan_conflict_coordination(&postgres_facts(), coordination).unwrap()
    );

    let approval_request = ApproveConflictResolutionRequest {
        approval_id: "apr_alpha".into(),
        conflict_id: "cfl_contract".into(),
        agent_id: "agt_alpha".into(),
        resolution: "  Keep the interface  ".into(),
        rationale: "  Both parties confirmed the boundary.  ".into(),
    };
    let sqlite_approval =
        plan_conflict_resolution_approval(&sqlite_facts(), approval_request.clone()).unwrap();
    let postgres_approval =
        plan_conflict_resolution_approval(&postgres_facts(), approval_request).unwrap();
    assert_eq!(sqlite_approval, postgres_approval);
    let approval = match sqlite_approval {
        ConflictLifecyclePlan::Apply { plan } => ConflictResolutionApprovalFact {
            approval_id: plan.approval_id,
            conflict_id: plan.conflict_id,
            approver_agent_id: plan.approver_agent_id,
            proposal_digest: plan.proposal_digest,
        },
        ConflictLifecyclePlan::NoOp { result } => panic!("unexpected no-op: {result:?}"),
    };

    let resolution = ResolveConflictSyncRequest {
        conflict_id: "cfl_contract".into(),
        agent_id: "agt_beta".into(),
        resolution: "  Keep the interface  ".into(),
        rationale: "  Both parties confirmed the boundary.  ".into(),
        coordination_message_ids: vec!["msg_beta".into(), "msg_alpha".into()],
        approval_ids: vec!["apr_alpha".into()],
    };
    let sqlite_messages = messages();
    let mut postgres_messages = messages();
    postgres_messages.reverse();
    assert_eq!(
        plan_conflict_resolution(
            &sqlite_facts(),
            resolution.clone(),
            &sqlite_messages,
            std::slice::from_ref(&approval)
        )
        .unwrap(),
        plan_conflict_resolution(
            &postgres_facts(),
            resolution,
            &postgres_messages,
            &[approval]
        )
        .unwrap()
    );
}
