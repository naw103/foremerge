//! Versioned wire envelopes shared by a client and the coordinator it links to.

use crate::{
    Agent, Claim, ClaimWorkRequest, Conflict, ConflictResolution, ConflictResolutionApproval,
    ConflictStatusTransition, CoordinationMessage, Intent, PublishIntentRequest,
    RegisterAgentRequest,
};
#[cfg(feature = "conflict-coordination")]
use crate::{
    ApproveConflictResolutionRequest, CoordinateConflictRequest, ResolveConflictSyncRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SCHEMA_VERSION: u32 = 1;

/// A client command submitted for canonical ordering.
///
/// `command_id` is globally unique and safe to retry. `origin_seq` is strictly
/// monotonic for one durable connector origin. The server recomputes and checks
/// `body_hash`; an existing ID with another hash is rejected rather than
/// ambiguously treated as a retry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandEnvelope {
    pub schema_version: u32,
    pub command_id: String,
    pub origin_id: String,
    pub origin_seq: u64,
    pub body_hash: String,
    #[serde(default)]
    pub expected_project_version: Option<u64>,
    #[serde(default)]
    pub correlation_id: Option<String>,
    #[serde(default)]
    pub causation_id: Option<String>,
    pub command: Command,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Command {
    RegisterAgent(RegisterAgentRequest),
    PublishIntent(PublishIntentRequest),
    ClaimWork(ClaimWorkRequest),
    StartWork(StartWorkCommand),
    Heartbeat(HeartbeatCommand),
    #[cfg(feature = "conflict-coordination")]
    CoordinateConflict(CoordinateConflictRequest),
    #[cfg(feature = "conflict-coordination")]
    ApproveConflictResolution(ApproveConflictResolutionRequest),
    #[cfg(feature = "conflict-coordination")]
    ResolveConflict(ResolveConflictSyncRequest),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartWorkCommand {
    pub agent_id: String,
    pub intent_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatCommand {
    pub agent_id: String,
    #[serde(default)]
    pub git_head: Option<String>,
    #[serde(default)]
    pub git_branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandReceipt {
    pub command_id: String,
    pub project_id: String,
    pub project_version: u64,
    pub first_event_seq: Option<u64>,
    pub last_event_seq: Option<u64>,
    pub replayed: bool,
    pub result: Value,
}

/// One committed authoritative event in a project's gap-free sequence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalEvent {
    pub tenant_id: String,
    pub project_id: String,
    pub seq: u64,
    pub event_id: String,
    pub schema_version: u32,
    pub event_type: String,
    pub entity_type: String,
    pub entity_id: String,
    #[serde(default)]
    pub actor_id: Option<String>,
    pub payload: Value,
    pub created_at: String,
    pub prev_hash: String,
    pub event_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventPage {
    pub events: Vec<CanonicalEvent>,
    pub project_version: u64,
    pub next_after: u64,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncStatus {
    #[serde(default)]
    pub tenant_id: String,
    pub project_id: String,
    #[serde(default)]
    pub project_version: u64,
    pub cloud_head: u64,
    #[serde(default)]
    pub head_hash: String,
    pub earliest_available_seq: u64,
    #[serde(default)]
    pub project_status: String,
    #[serde(default)]
    pub retention_days: u16,
    pub server_time: String,
}

/// A consistent point-in-time projection used to bootstrap a linked client
/// when its durable event cursor is older than retained canonical history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSnapshot {
    pub snapshot_id: String,
    pub schema_version: u32,
    pub tenant_id: String,
    pub project_id: String,
    pub project_version: u64,
    pub head_seq: u64,
    pub head_hash: String,
    pub earliest_available_seq: u64,
    pub created_at: String,
    pub projections: SnapshotProjections,
    pub payload_hash: String,
    pub signature: SnapshotSignature,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotProjections {
    pub agents: Vec<Agent>,
    pub intents: Vec<Intent>,
    pub claims: Vec<Claim>,
    pub conflicts: Vec<Conflict>,
    #[serde(default)]
    pub provider_observations: Vec<ProviderObservation>,
    #[cfg(feature = "conflict-coordination")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coordination_messages: Vec<CoordinationMessage>,
    #[cfg(feature = "conflict-coordination")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_resolution_approvals: Vec<ConflictResolutionApproval>,
    #[cfg(feature = "conflict-coordination")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_resolutions: Vec<ConflictResolution>,
}

/// Canonical payload for a conflict-linked coordination event.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationSentPayload {
    pub message: CoordinationMessage,
    pub transition: ConflictStatusTransition,
}

/// Canonical payload for an explicit proposal approval event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConflictResolutionApprovedPayload {
    pub approval: ConflictResolutionApproval,
    pub transition: ConflictStatusTransition,
}

/// Canonical payload for the one winning conflict resolution event.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConflictResolvedPayload {
    pub conflict: Conflict,
    pub resolution: ConflictResolution,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderObservation {
    pub observation_id: String,
    pub provider: String,
    pub kind: String,
    pub subject: Value,
    pub data: Value,
    pub assurance: String,
    pub observed_at: String,
    pub received_at: String,
    pub event_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotSignature {
    pub algorithm: String,
    pub key_id: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotVerificationKey {
    pub algorithm: String,
    pub key_id: String,
    pub public_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub error: SyncError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Operation, Scope, ScopeClaim};

    #[test]
    fn command_envelope_has_a_stable_tagged_shape() {
        let envelope = CommandEnvelope {
            schema_version: SCHEMA_VERSION,
            command_id: "cmd_01".into(),
            origin_id: "org_01".into(),
            origin_seq: 1,
            body_hash: "sha256:abc".into(),
            expected_project_version: Some(0),
            correlation_id: None,
            causation_id: None,
            command: Command::PublishIntent(PublishIntentRequest {
                intent_id: None,
                task_id: None,
                agent_id: "agt_01".into(),
                task: "add-billing".into(),
                summary: "Add billing".into(),
                rationale: None,
                scopes: vec![ScopeClaim::new(
                    Scope::new("contract", "billing"),
                    Operation::Add,
                )],
                depends_on: vec![],
                metadata: serde_json::json!({}),
            }),
        };

        let value = serde_json::to_value(envelope).expect("serialize command");
        assert_eq!(value["command"]["type"], "publish_intent");
        assert_eq!(value["command"]["data"]["scopes"][0]["kind"], "contract");
        assert!(value["command"]["data"].get("intent_id").is_none());
        assert!(value["command"]["data"].get("task_id").is_none());
    }

    #[test]
    fn client_chosen_entity_ids_are_optional_and_round_trip_when_present() {
        let legacy_register: RegisterAgentRequest = serde_json::from_value(serde_json::json!({
            "name": "legacy-agent"
        }))
        .expect("legacy register request");
        assert_eq!(legacy_register.agent_id, None);
        assert!(
            serde_json::to_value(&legacy_register)
                .expect("serialize legacy register")
                .get("agent_id")
                .is_none()
        );

        let register = RegisterAgentRequest {
            agent_id: Some("agt_client_01".into()),
            name: "linked-agent".into(),
            model: None,
            capabilities: vec![],
            worktree: None,
        };
        let register_value = serde_json::to_value(&register).expect("serialize register");
        assert_eq!(register_value["agent_id"], "agt_client_01");
        let decoded_register: RegisterAgentRequest =
            serde_json::from_value(register_value).expect("decode register");
        assert_eq!(decoded_register.agent_id.as_deref(), Some("agt_client_01"));

        let legacy_publish: PublishIntentRequest = serde_json::from_value(serde_json::json!({
            "agent_id": "agt_01",
            "task": "legacy-task",
            "summary": "Legacy request"
        }))
        .expect("legacy publish request");
        assert_eq!(legacy_publish.intent_id, None);
        assert_eq!(legacy_publish.task_id, None);

        let publish = PublishIntentRequest {
            intent_id: Some("int_client_01".into()),
            task_id: Some("tsk_client_01".into()),
            agent_id: "agt_client_01".into(),
            task: "linked-task".into(),
            summary: "Linked request".into(),
            rationale: None,
            scopes: vec![],
            depends_on: vec![],
            metadata: serde_json::json!({}),
        };
        let publish_value = serde_json::to_value(&publish).expect("serialize publish");
        assert_eq!(publish_value["intent_id"], "int_client_01");
        assert_eq!(publish_value["task_id"], "tsk_client_01");
        let decoded_publish: PublishIntentRequest =
            serde_json::from_value(publish_value).expect("decode publish");
        assert_eq!(decoded_publish.intent_id.as_deref(), Some("int_client_01"));
        assert_eq!(decoded_publish.task_id.as_deref(), Some("tsk_client_01"));
    }

    #[test]
    fn command_envelopes_and_core_command_bodies_reject_unknown_fields() {
        let commands = [
            serde_json::json!({
                "type": "register_agent",
                "data": {"name": "agent", "unexpected": true}
            }),
            serde_json::json!({
                "type": "publish_intent",
                "data": {
                    "agent_id": "agt_01",
                    "task": "task",
                    "summary": "summary",
                    "unexpected": true
                }
            }),
            serde_json::json!({
                "type": "claim_work",
                "data": {
                    "agent_id": "agt_01",
                    "intent_id": "int_01",
                    "scopes": [],
                    "unexpected": true
                }
            }),
            serde_json::json!({
                "type": "start_work",
                "data": {"agent_id": "agt_01", "intent_id": "int_01", "unexpected": true}
            }),
            serde_json::json!({
                "type": "heartbeat",
                "data": {"agent_id": "agt_01", "unexpected": true}
            }),
        ];
        for command in commands {
            assert!(serde_json::from_value::<Command>(command).is_err());
        }

        let envelope = serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "command_id": "cmd_01",
            "origin_id": "org_01",
            "origin_seq": 1,
            "body_hash": "sha256:abc",
            "expected_project_version": null,
            "correlation_id": null,
            "causation_id": null,
            "command": {
                "type": "heartbeat",
                "data": {"agent_id": "agt_01"}
            },
            "unexpected": true
        });
        assert!(serde_json::from_value::<CommandEnvelope>(envelope).is_err());
    }

    #[cfg(feature = "conflict-coordination")]
    #[test]
    fn conflict_lifecycle_commands_have_closed_stable_wire_tags() {
        let commands = [
            Command::CoordinateConflict(CoordinateConflictRequest {
                message_id: "msg_01".into(),
                conflict_id: "cfl_01".into(),
                from_agent_id: "agt_a".into(),
                to_agent_id: "agt_b".into(),
                message: "Can you approve the narrower proposal?".into(),
            }),
            Command::ApproveConflictResolution(ApproveConflictResolutionRequest {
                approval_id: "apr_01".into(),
                conflict_id: "cfl_01".into(),
                agent_id: "agt_b".into(),
                resolution: "Keep the additive contract".into(),
                rationale: "It preserves both callers".into(),
            }),
            Command::ResolveConflict(ResolveConflictSyncRequest {
                conflict_id: "cfl_01".into(),
                agent_id: "agt_a".into(),
                resolution: "Keep the additive contract".into(),
                rationale: "It preserves both callers".into(),
                coordination_message_ids: vec!["msg_01".into()],
                approval_ids: vec!["apr_01".into()],
            }),
        ];
        let expected = [
            "coordinate_conflict",
            "approve_conflict_resolution",
            "resolve_conflict",
        ];
        for (command, expected_tag) in commands.into_iter().zip(expected) {
            let value = serde_json::to_value(&command).expect("serialize lifecycle command");
            assert_eq!(value["type"], expected_tag);
            let decoded: Command = serde_json::from_value(value).expect("decode lifecycle command");
            assert_eq!(
                serde_json::to_value(decoded).expect("reserialize lifecycle command")["type"],
                expected_tag
            );
        }
    }

    #[cfg(feature = "conflict-coordination")]
    #[test]
    fn legacy_snapshot_projections_default_new_lifecycle_arrays() {
        let projections: SnapshotProjections = serde_json::from_value(serde_json::json!({
            "agents": [],
            "intents": [],
            "claims": [],
            "conflicts": [],
            "provider_observations": []
        }))
        .expect("decode pre-lifecycle snapshot projections");
        assert!(projections.coordination_messages.is_empty());
        assert!(projections.conflict_resolution_approvals.is_empty());
        assert!(projections.conflict_resolutions.is_empty());
        let value = serde_json::to_value(projections).expect("serialize projections");
        assert!(value.get("coordination_messages").is_none());
        assert!(value.get("conflict_resolution_approvals").is_none());
        assert!(value.get("conflict_resolutions").is_none());
    }
}
