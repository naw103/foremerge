//! Secure connector for a Foremerge Cloud project.
//!
//! Pull-side verification and projection application use separate durable
//! cursors. The bounded reducer understands agent registration, intent
//! publication, and conflict detection, materializes those canonical records
//! without minting local audit events, and stops before every unsupported event
//! kind.

use crate::cloud_auth::{
    ActiveCredential, ConnectorTokenResponse, DeviceAuthorizationPendingCredential,
    DeviceAuthorizationResponse, OAuthErrorResponse, PendingRevocationCredential, StoredCredential,
};
use crate::engine::{
    normalize_publish_scopes, plan_conflict_coordination, plan_conflict_lifecycle,
    plan_conflict_resolution, plan_conflict_resolution_approval,
};
use crate::protocol::sync::{
    CanonicalEvent, Command, CommandEnvelope, CommandReceipt, ConflictResolutionApprovedPayload,
    ConflictResolvedPayload, CoordinationSentPayload, ErrorEnvelope, EventPage, ProjectSnapshot,
    SCHEMA_VERSION, SnapshotVerificationKey, SyncStatus,
};
use crate::protocol::{
    Agent, ApproveConflictResolutionRequest, Conflict, ConflictFinding, ConflictLifecycleFacts,
    ConflictLifecyclePlan, ConflictLifecycleStatus, ConflictResolution, ConflictResolutionApproval,
    ConflictResolutionApprovalFact, CoordinateConflictRequest, CoordinationMessage, Intent,
    LinkedCoordinationMessageFact, ResolveConflictSyncRequest,
};
use crate::{Store, git};
use anyhow::{Context, Result, bail};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use reqwest::{Client, StatusCode, Url};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

pub use crate::cloud_auth::{CloudSecretStore, DeviceAuthorizationPrompt, OsKeyringSecretStore};

pub const CONFIG_VERSION: u32 = 2;
pub const DEFAULT_CREDENTIAL_REF: &str = "env:FOREMERGE_CLOUD_TOKEN";
pub const STALE_AFTER_SECONDS: i64 = 300;

const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_EVENT_PAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
const MAX_STATUS_BYTES: usize = 256 * 1024;
const MAX_KEY_BYTES: usize = 64 * 1024;
const MAX_COMMAND_ENVELOPE_BYTES: usize = 256 * 1024;
const MAX_COMMAND_RECEIPT_BYTES: usize = 2 * 1024 * 1024;
const MAX_COMMAND_ERROR_MESSAGE_BYTES: usize = 2 * 1024;
const MAX_COMMAND_ERROR_DETAILS_BYTES: usize = 16 * 1024;
const MAX_RETRY_AFTER_BYTES: usize = 128;
const MAX_ABANDON_REASON_BYTES: usize = 2 * 1024;
const MAX_HTTP_ATTEMPTS: usize = 3;
const AUTOMATIC_MUTATION_DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);
const OUTBOX_LEASE_SECONDS: i64 = 130;
const REFRESH_LEASE_SECONDS: i64 = 120;
const MAX_AUTH_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_DEVICE_POLL_SECONDS: u64 = 900;
const AUTH_RECOVERY_VERSION: u32 = 1;
const AUTH_RECOVERY_FILE: &str = "cloud-auth-recovery.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CloudLinkConfig {
    pub version: u32,
    pub link_id: String,
    pub project_id: String,
    pub base_url: String,
    pub origin_id: String,
    /// A reference such as `env:FOREMERGE_CLOUD_TOKEN`, never a credential.
    pub credential_ref: String,
    pub linked_at: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct LegacyCloudLinkConfig {
    version: u32,
    project_id: String,
    base_url: String,
    origin_id: String,
    credential_ref: String,
    linked_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StoredCloudLinkConfig {
    Current(CloudLinkConfig),
    Legacy(LegacyCloudLinkConfig),
}

/// Nonsecret crash/recovery pointer written before a newly issued connector
/// credential is put in the keyring. It lets `cloud logout` revoke a grant
/// even if durable link activation fails after authentication succeeds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CloudAuthRecovery {
    version: u32,
    credential_ref: String,
    base_url: String,
    connector_id: Option<String>,
    tenant_id: Option<String>,
    project_id: Option<String>,
    origin_id: Option<String>,
    created_at: String,
}

#[derive(Debug, Clone)]
pub struct CloudLinkRequest {
    pub project_id: String,
    pub base_url: String,
    pub origin_id: Option<String>,
    pub credential_ref: String,
    pub force: bool,
}

#[derive(Debug, Clone)]
pub struct CloudLoginRequest {
    pub base_url: String,
    pub client_name: String,
    pub scopes: Vec<String>,
    pub force: bool,
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudLoginOutcome {
    pub authenticated: bool,
    pub linked: bool,
    pub credential_ref: String,
    pub connector_id: String,
    pub tenant_id: String,
    pub project_id: String,
    pub origin_id: String,
    pub scope: String,
    pub access_expires_at: String,
    pub refresh_expires_at: String,
    pub status: CloudStatus,
}

#[derive(Debug, Clone, Copy)]
pub struct CloudLogoutOptions {
    pub local_only: bool,
    pub timeout_seconds: u64,
}

impl Default for CloudLogoutOptions {
    fn default() -> Self {
        Self {
            local_only: false,
            timeout_seconds: 15,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudLogoutOutcome {
    pub logged_out: bool,
    pub remote_revocation_requested: bool,
    pub remote_revocation_accepted: bool,
    pub local_secret_removed: bool,
    pub link_preserved: bool,
    pub credential_ref: String,
}

#[derive(Debug, Clone, Copy)]
pub struct SyncOptions {
    pub page_size: usize,
    pub max_pages: usize,
    pub timeout_seconds: u64,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            page_size: 250,
            max_pages: 100,
            timeout_seconds: 15,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DeliveryOptions {
    pub max_commands: usize,
    pub timeout_seconds: u64,
}

impl Default for DeliveryOptions {
    fn default() -> Self {
        Self {
            max_commands: 100,
            timeout_seconds: 15,
        }
    }
}

/// Typed input shared by publish-through mutation adapters and explicit
/// low-level enqueue callers.
#[derive(Debug, Clone)]
pub struct CloudEnqueueRequest {
    pub command: Command,
    pub correlation_id: Option<String>,
    pub causation_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudEnqueueOutcome {
    pub link_id: String,
    pub tenant_id: String,
    pub project_id: String,
    pub envelope: CommandEnvelope,
    pub enqueued_at: String,
}

/// One local attempted mutation and, only for an active verified link, the
/// immutable command committed in the same SQLite transaction.
#[derive(Debug)]
pub(crate) struct CloudMutationAttempt<T> {
    pub local: T,
    pub enqueued: Option<CloudEnqueueOutcome>,
}

/// One mutation routed either to the standalone SQLite lifecycle or to the
/// canonical linked coordinator.
///
/// Linked conflict lifecycle commands are deliberately remote-first. The
/// durable outbox row is the local attempted-operation record; canonical
/// entities and aggregate transitions are installed only by verified event or
/// snapshot replay.
#[derive(Debug)]
pub(crate) enum RoutedMutationAttempt<T> {
    Local(T),
    Cloud {
        enqueued: Box<CloudEnqueueOutcome>,
        local_reference: String,
    },
}

/// Evidence returned by the delivery barrier after the coordinator has
/// durably accepted the exact immutable command.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CloudMutationDelivery {
    pub delivery_state: String,
    pub canonical: bool,
    pub link_id: String,
    pub tenant_id: String,
    pub command_id: String,
    pub origin_id: String,
    pub origin_seq: u64,
    pub project_id: String,
    pub project_version: u64,
    pub first_event_seq: Option<u64>,
    pub last_event_seq: Option<u64>,
    pub replayed: bool,
    pub result: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CloudAuthoritativeMutationOutcome {
    pub local_projection_state: String,
    pub cloud: CloudMutationDelivery,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudDeliveryOutcome {
    pub http_attempts: usize,
    pub acknowledged_commands: usize,
    pub recovered_receipts: usize,
    pub replayed_receipts: usize,
    pub complete: bool,
    pub next_attempt_at: Option<String>,
}

/// Bounded, token-scrubbed evidence for the latest failed delivery attempt of
/// the FIFO-blocking command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudCommandFailureDiagnostic {
    pub command_id: String,
    pub origin_seq: u64,
    pub attempt_count: u64,
    pub error_code: String,
    pub http_status: Option<u16>,
    pub retryable: bool,
    pub message: String,
    pub details: Option<Value>,
    pub retry_after: Option<String>,
    pub occurred_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudAbandonOriginRequest {
    pub failed_command_id: String,
    pub reason: String,
    pub acknowledge_local_cloud_divergence: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudAbandonOriginOutcome {
    pub abandoned: bool,
    pub link_id: String,
    pub project_id: String,
    pub origin_id: String,
    pub failed_command_id: String,
    pub failed_origin_seq: u64,
    pub failure_code: String,
    pub unresolved_commands_preserved: u64,
    pub local_cloud_divergence: bool,
    pub continuity_state: String,
    pub next_step: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudCoverage {
    pub kind: String,
    pub starts_at_seq: Option<u64>,
    pub through_seq: u64,
    /// True when every verified event through `through_seq` has also reached
    /// the currently supported typed projection boundary.
    pub remote_projection_applied: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudStatus {
    pub linked: bool,
    pub config_version: Option<u32>,
    pub config_path: String,
    pub link_id: Option<String>,
    pub link_generation_status: Option<String>,
    pub link_sequence_status: Option<String>,
    pub link_tenant_bound: bool,
    pub last_enqueued_origin_seq: Option<u64>,
    pub enqueue_ready: bool,
    pub enqueue_blocked_reason: Option<String>,
    pub project_id: Option<String>,
    pub tenant_id: Option<String>,
    pub connector_id: Option<String>,
    pub base_url: Option<String>,
    pub origin_id: Option<String>,
    pub credential_ref: Option<String>,
    pub credential_available: bool,
    pub credential_kind: Option<String>,
    pub credential_state: String,
    pub credential_error_code: Option<String>,
    pub credential_access_expires_at: Option<String>,
    pub credential_refresh_expires_at: Option<String>,
    pub credential_refresh_in_flight: bool,
    /// Backward-compatible name for [`Self::verified_cache_cursor`].
    pub cursor: u64,
    pub verified_cache_cursor: u64,
    pub verified_cache_head_hash: String,
    pub applied_projection_cursor: u64,
    pub applied_projection_head_hash: String,
    pub projection_lag_events: u64,
    pub projection_last_error_code: Option<String>,
    pub cloud_head: Option<u64>,
    pub project_version: Option<u64>,
    pub cloud_head_hash: Option<String>,
    pub project_status: Option<String>,
    pub retention_days: Option<u16>,
    pub earliest_available_seq: Option<u64>,
    pub lag_events: Option<u64>,
    pub stale: bool,
    pub stale_reason: Option<String>,
    pub stale_after_seconds: i64,
    pub coverage: CloudCoverage,
    pub snapshot_id: Option<String>,
    pub last_server_time: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_error_code: Option<String>,
    pub inbound_events: u64,
    pub command_receipts: u64,
    pub outbox_pending_or_in_flight: u64,
    pub outbox_pending: u64,
    pub outbox_in_flight: u64,
    pub outbox_acknowledged: u64,
    pub outbox_failed: u64,
    pub outbox_invariant_violations: u64,
    pub outbox_ready: u64,
    pub outbox_next_attempt_at: Option<String>,
    pub outbox_last_error_code: Option<String>,
    pub outbox_blocking_failure: Option<CloudCommandFailureDiagnostic>,
    pub command_failure_records: u64,
    pub outbox_delivery_ready: bool,
    pub inactive_outbox_unresolved: u64,
    pub recovery_required: bool,
    pub continuity_state: String,
    pub local_cloud_divergence: bool,
    pub abandoned_generations: u64,
    pub abandoned_unresolved_commands: u64,
    pub legacy_quarantined_outbox: u64,
    pub legacy_quarantined_unresolved: u64,
    pub preserved_projects: u64,
    pub local_events: u64,
    pub local_history_queued: bool,
    pub mutation_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudDoctorDiagnostic {
    pub linked: bool,
    pub mutation_mode: String,
    pub link_id: Option<String>,
    pub link_generation_status: Option<String>,
    pub link_sequence_status: Option<String>,
    pub link_tenant_bound: bool,
    pub connector_id: Option<String>,
    pub enqueue_ready: bool,
    pub enqueue_blocked_reason: Option<String>,
    pub credential_available: bool,
    pub credential_state: String,
    pub credential_error_code: Option<String>,
    pub credential_refresh_in_flight: bool,
    pub outbox_delivery_ready: bool,
    pub command_receipts: u64,
    pub outbox_pending: u64,
    pub outbox_in_flight: u64,
    pub outbox_acknowledged: u64,
    pub outbox_failed: u64,
    pub outbox_invariant_violations: u64,
    pub outbox_ready: u64,
    pub outbox_last_error_code: Option<String>,
    pub outbox_blocking_failure: Option<CloudCommandFailureDiagnostic>,
    pub command_failure_records: u64,
    pub inactive_outbox_unresolved: u64,
    pub recovery_required: bool,
    pub continuity_state: String,
    pub local_cloud_divergence: bool,
    pub abandoned_generations: u64,
    pub abandoned_unresolved_commands: u64,
    pub legacy_quarantined_outbox: u64,
    pub legacy_quarantined_unresolved: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_error_code: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudSyncOutcome {
    pub snapshot_bootstrapped: bool,
    pub pages_fetched: usize,
    pub events_stored: usize,
    pub duplicates_ignored: usize,
    pub complete: bool,
    pub status: CloudStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudUnlinkOutcome {
    pub unlinked: bool,
    pub config_path: String,
    pub preserved_projects: u64,
    pub preserved_inbound_events: u64,
    pub preserved_command_receipts: u64,
    pub preserved_outbox_rows: u64,
    pub preserved_legacy_quarantine_rows: u64,
    pub local_state_preserved: bool,
}

#[derive(Debug, Clone)]
struct LinkGeneration {
    link_id: String,
    base_url: String,
    tenant_id: Option<String>,
    connector_id: Option<String>,
    project_id: String,
    origin_id: String,
    state: String,
    sequence_status: String,
    last_origin_seq: u64,
    observed_project_version: Option<u64>,
    linked_at: String,
}

#[derive(Clone)]
struct CredentialBinding {
    tenant_id: String,
    connector_id: String,
    project_id: String,
    origin_id: String,
}

#[derive(Debug, Clone)]
struct ReplicationState {
    project_id: String,
    tenant_id: Option<String>,
    cursor: u64,
    head_hash: String,
    cloud_head: Option<u64>,
    project_version: Option<u64>,
    status_head_hash: Option<String>,
    project_status: Option<String>,
    retention_days: Option<u16>,
    earliest_available_seq: Option<u64>,
    last_server_time: Option<String>,
    last_sync_at: Option<String>,
    last_error_code: Option<String>,
    snapshot_id: Option<String>,
    coverage_kind: String,
    coverage_start_seq: Option<u64>,
}

#[derive(Debug, Clone)]
struct ProjectionState {
    project_id: String,
    tenant_id: Option<String>,
    applied_cursor: u64,
    applied_head_hash: String,
    snapshot_id: Option<String>,
    last_error_code: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct StoredCounts {
    projects: u64,
    inbound_events: u64,
    receipts: u64,
    outbox_rows: u64,
    outbox_pending: u64,
    outbox_pending_only: u64,
    outbox_in_flight: u64,
    outbox_acknowledged: u64,
    outbox_failed: u64,
    outbox_invariant_violations: u64,
    outbox_ready: u64,
    outbox_next_attempt_at: Option<String>,
    outbox_last_error_code: Option<String>,
    command_failure_records: u64,
    inactive_outbox_unresolved: u64,
    abandoned_generations: u64,
    abandoned_unresolved_commands: u64,
    legacy_quarantined_outbox: u64,
    legacy_quarantined_unresolved: u64,
    local_events: u64,
}

#[derive(Debug)]
struct ClaimedCommand {
    envelope: CommandEnvelope,
    envelope_json: String,
    attempt_count: u64,
}

#[derive(Debug)]
struct StoredOutboxRow {
    command_id: String,
    link_id: String,
    tenant_id: String,
    project_id: String,
    origin_id: String,
    origin_seq: i64,
    schema_version: i64,
    body_hash: String,
    expected_project_version: Option<i64>,
    envelope_hash: String,
    envelope_json: String,
    state: String,
    attempt_count: i64,
    lease_expires_at: Option<String>,
    next_attempt_at: Option<String>,
    last_error_code: Option<String>,
}

#[derive(Debug)]
enum OutboxClaim {
    None,
    Claimed(Box<ClaimedCommand>),
    RecoveredReceipt { replayed: bool },
    Blocked { command_id: String, code: String },
}

#[derive(Debug)]
struct CommandPostError {
    code: String,
    message: String,
    retryable: bool,
    http_status: Option<u16>,
    details: Option<Box<Value>>,
    retry_after: Option<String>,
}

impl std::fmt::Display for CommandPostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for CommandPostError {}

impl CommandPostError {
    fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        let message = message.into();
        Self {
            code: code.into(),
            message: bounded_text(&message, MAX_COMMAND_ERROR_MESSAGE_BYTES),
            retryable,
            http_status: None,
            details: None,
            retry_after: None,
        }
    }

    fn with_response(
        mut self,
        status: StatusCode,
        details: Option<Value>,
        retry_after: Option<String>,
    ) -> Self {
        self.http_status = Some(status.as_u16());
        self.details = bounded_error_details(details).map(Box::new);
        self.retry_after = retry_after.and_then(|value| bounded_retry_after(&value));
        self
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ApplyOutcome {
    events_stored: usize,
    duplicates_ignored: usize,
    cursor: u64,
}

pub fn config_path(cwd: &Path) -> Result<PathBuf> {
    let repo = git::discover(cwd)
        .context("INVALID_INPUT: cloud linking must run inside a Git repository")?;
    Ok(repo.common_dir.join("foremerge").join("cloud.json"))
}

pub async fn login<F>(
    store: &Store,
    cwd: &Path,
    request: CloudLoginRequest,
    on_prompt: F,
) -> Result<CloudLoginOutcome>
where
    F: FnMut(&DeviceAuthorizationPrompt) -> Result<()>,
{
    login_with_secret_store(store, cwd, request, &OsKeyringSecretStore, on_prompt).await
}

pub async fn login_with_secret_store<F>(
    store: &Store,
    cwd: &Path,
    request: CloudLoginRequest,
    secrets: &dyn CloudSecretStore,
    mut on_prompt: F,
) -> Result<CloudLoginOutcome>
where
    F: FnMut(&DeviceAuthorizationPrompt) -> Result<()>,
{
    let base_url = normalize_base_url(&request.base_url)?;
    if !(1..=120).contains(&request.timeout_seconds) {
        bail!("INVALID_INPUT: --timeout-seconds must be between 1 and 120");
    }
    let client_name = request.client_name.trim();
    if !(2..=100).contains(&client_name.len()) {
        bail!("INVALID_INPUT: --client-name must be between 2 and 100 bytes");
    }
    let scopes = validate_login_scopes(&request.scopes)?;
    let path = config_path(cwd)?;
    if let Some(existing) = load_stored_config_optional_at(&path)? {
        if keyring_locator(stored_config_credential_ref(&existing)).is_some() {
            bail!(
                "CLOUD_LOGIN_REPLACEMENT_REQUIRES_LOGOUT: revoke the existing keyring grant with `foremerge cloud logout`, then run `cloud unlink` before logging in again"
            );
        }
        if !request.force {
            bail!(
                "ALREADY_LINKED: this repository is already linked; pass --force only to replace an environment-managed link"
            );
        }
    }
    let client = build_http_client(request.timeout_seconds)?;
    let (reference, mut pending_device) = match load_auth_recovery_optional_at(&path)? {
        Some(recovery) => {
            if recovery.base_url != base_url {
                bail!(
                    "CLOUD_LOGIN_RECOVERY_REQUIRED: pending device authorization belongs to another cloud origin; run `foremerge cloud logout --local-only` to cancel it"
                );
            }
            match load_stored_credential(&recovery.credential_ref, secrets)? {
                StoredCredential::DeviceAuthorizationPending(pending) => {
                    pending.validate()?;
                    if pending.base_url != base_url
                        || !scopes_equal(&pending.scope, &scopes.join(" "))
                    {
                        bail!(
                            "CLOUD_LOGIN_RECOVERY_REQUIRED: retry the pending device authorization with its original cloud origin and scopes, or cancel it with `cloud logout --local-only`"
                        );
                    }
                    (recovery.credential_ref, pending)
                }
                StoredCredential::RefreshInFlight(marker) => {
                    marker.validate()?;
                    if marker.base_url != base_url
                        || !scopes_equal(&marker.scope, &scopes.join(" "))
                    {
                        bail!(
                            "CLOUD_LOGIN_RECOVERY_REQUIRED: retry the in-flight login acknowledgement with its original cloud origin and scopes, or cancel it with `cloud logout --local-only`"
                        );
                    }
                    let active = refresh_connector_credential(&client, &marker)
                            .await
                            .context(
                                "CLOUD_LOGIN_RECOVERY_REQUIRED: initial connector acknowledgement refresh remains in flight; rerun `cloud login` with the same origin and scopes",
                            )?;
                    store_initial_pending_credential(
                            &recovery.credential_ref,
                            &StoredCredential::Active(active.clone()),
                            secrets,
                        )
                        .await
                        .context(
                            "CLOUD_LOGIN_RECOVERY_REQUIRED: recovered connector acknowledgement could not be committed to the keyring; rerun `cloud login`",
                        )?;
                    return finish_cloud_login(
                        store,
                        cwd,
                        &path,
                        &client,
                        &base_url,
                        recovery.credential_ref,
                        active,
                        request.force,
                        request.timeout_seconds,
                        secrets,
                    )
                    .await;
                }
                _ => bail!(
                    "CLOUD_LOGIN_RECOVERY_REQUIRED: an earlier connector grant still needs cleanup; run `foremerge cloud logout` before starting another login"
                ),
            }
        }
        None => {
            let authorization =
                begin_device_authorization(&client, &base_url, client_name, &scopes).await?;
            let reference = new_keyring_reference();
            let created_at = Utc::now();
            let expires_at = created_at
                .checked_add_signed(ChronoDuration::seconds(
                    i64::try_from(authorization.expires_in)
                        .context("CLOUD_PROTOCOL_ERROR: device lifetime is too large")?,
                ))
                .context("CLOUD_PROTOCOL_ERROR: device expiry is out of range")?;
            let recovery = CloudAuthRecovery {
                version: AUTH_RECOVERY_VERSION,
                credential_ref: reference.clone(),
                base_url: base_url.clone(),
                connector_id: None,
                tenant_id: None,
                project_id: None,
                origin_id: None,
                created_at: created_at.to_rfc3339_opts(SecondsFormat::Micros, true),
            };
            save_auth_recovery_at(&path, &recovery)?;
            let pending = DeviceAuthorizationPendingCredential {
                device_code: authorization.device_code,
                user_code: authorization.user_code,
                verification_uri: authorization.verification_uri,
                verification_uri_complete: authorization.verification_uri_complete,
                interval: authorization.interval,
                expires_at: expires_at.to_rfc3339_opts(SecondsFormat::Micros, true),
                scope: scopes.join(" "),
                base_url: base_url.clone(),
            };
            pending.validate()?;
            if let Err(error) = store_initial_pending_credential(
                &reference,
                &StoredCredential::DeviceAuthorizationPending(pending.clone()),
                secrets,
            )
            .await
            {
                let _ = remove_auth_recovery_at(&path, &reference);
                return Err(error.context(
                        "CLOUD_KEYRING_UNAVAILABLE: device authorization was not shown because its recovery secret could not be persisted",
                    ));
            }
            (reference, pending)
        }
    };
    let authorization = match pending_device_authorization(&pending_device, &base_url) {
        Ok(value) => value,
        Err(error) if error_code(&error) == "CLOUD_DEVICE_CODE_EXPIRED" => {
            let _ = delete_stored_credential(&reference, secrets);
            let _ = remove_auth_recovery_at(&path, &reference);
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let prompt = authorization.prompt();
    on_prompt(&prompt)?;
    let token = match poll_device_authorization(
        &client,
        &base_url,
        &authorization,
        &reference,
        &mut pending_device,
        secrets,
    )
    .await
    {
        Ok(token) => token,
        Err(error)
            if matches!(
                error_code(&error).as_str(),
                "CLOUD_DEVICE_CODE_EXPIRED"
                    | "CLOUD_DEVICE_ACCESS_DENIED"
                    | "CLOUD_DEVICE_GRANT_INVALID"
            ) =>
        {
            let _ = delete_stored_credential(&reference, secrets);
            let _ = remove_auth_recovery_at(&path, &reference);
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let refresh_token = token.refresh_token.clone();
    let created_at = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let pending = PendingRevocationCredential {
        refresh_token: refresh_token.clone(),
        base_url: base_url.clone(),
        created_at,
    };
    if let Err(error) = pending.validate() {
        let _ = remove_auth_recovery_at(&path, &reference);
        return Err(error.context(
            "CLOUD_PROTOCOL_ERROR: connector token cannot be retained for safe revocation",
        ));
    }
    if let Err(error) = store_initial_pending_credential(
        &reference,
        &StoredCredential::PendingRevocation(pending),
        secrets,
    )
    .await
    {
        match cleanup_failed_login_grant(
            &client,
            &base_url,
            &refresh_token,
            request.timeout_seconds,
            &path,
            &reference,
            secrets,
        )
        .await
        {
            Ok(()) => return Err(error),
            Err(revoke_error) => {
                return Err(anyhow::anyhow!(
                    "CLOUD_GRANT_RECOVERY_UNAVAILABLE: keyring persistence failed with {}; remote revocation failed with {}; no plaintext fallback was used and administrative revocation or server-side expiry is required; the nonsecret incident pointer was retained",
                    error_code(&error),
                    error_code(&revoke_error)
                ));
            }
        }
    }
    let active_result = (|| -> Result<ActiveCredential> {
        if !scopes_equal(&token.scope, &scopes.join(" ")) {
            bail!("CLOUD_CREDENTIAL_IDENTITY_MISMATCH: granted scope differs from requested scope");
        }
        for (label, value) in [
            ("connector id", token.connector_id.as_str()),
            ("tenant id", token.tenant_id.as_str()),
            ("project id", token.project_id.as_str()),
            ("origin id", token.origin_id.as_str()),
        ] {
            validate_identifier(value, label)
                .context("CLOUD_PROTOCOL_ERROR: connector token identity is invalid")?;
        }
        token.into_active(base_url.clone())
    })();
    let initial_active = match active_result {
        Ok(active) => active,
        Err(error) => {
            return match cleanup_failed_login_grant(
                &client,
                &base_url,
                &refresh_token,
                request.timeout_seconds,
                &path,
                &reference,
                secrets,
            )
            .await
            {
                Ok(()) => Err(error),
                Err(revoke_error) => Err(anyhow::anyhow!(
                    "CLOUD_LOGIN_RECOVERY_REQUIRED: connector response validation failed with {}; remote revocation failed with {}; the pending-revocation credential and recovery pointer were retained for `foremerge cloud logout`",
                    error_code(&error),
                    error_code(&revoke_error)
                )),
            };
        }
    };
    let marker = initial_active.marker(Utc::now());
    if let Err(error) = store_initial_pending_credential(&reference, &marker, secrets).await {
        return match cleanup_failed_login_grant(
            &client,
            &base_url,
            &refresh_token,
            request.timeout_seconds,
            &path,
            &reference,
            secrets,
        )
        .await
        {
            Ok(()) => Err(error),
            Err(revoke_error) => Err(anyhow::anyhow!(
                "CLOUD_LOGIN_RECOVERY_REQUIRED: initial acknowledgement marker persistence failed with {}; remote revocation failed with {}; the pending-revocation credential and recovery pointer were retained",
                error_code(&error),
                error_code(&revoke_error)
            )),
        };
    }
    let StoredCredential::RefreshInFlight(marker) = marker else {
        unreachable!("active credential always creates a refresh marker")
    };
    let active = refresh_connector_credential(&client, &marker)
        .await
        .context(
            "CLOUD_LOGIN_RECOVERY_REQUIRED: initial connector acknowledgement refresh remains in flight; rerun `cloud login` with the same origin and scopes",
        )?;
    if let Err(error) = store_initial_pending_credential(
        &reference,
        &StoredCredential::Active(active.clone()),
        secrets,
    )
    .await
    {
        return match cleanup_failed_login_grant(
            &client,
            &base_url,
            &active.refresh_token,
            request.timeout_seconds,
            &path,
            &reference,
            secrets,
        )
        .await
        {
            Ok(()) => Err(error),
            Err(revoke_error) => Err(anyhow::anyhow!(
                "CLOUD_LOGIN_RECOVERY_REQUIRED: acknowledged credential keyring commit failed with {}; remote revocation failed with {}; the stable refresh marker and recovery pointer were retained",
                error_code(&error),
                error_code(&revoke_error)
            )),
        };
    }
    finish_cloud_login(
        store,
        cwd,
        &path,
        &client,
        &base_url,
        reference,
        active,
        request.force,
        request.timeout_seconds,
        secrets,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_cloud_login(
    store: &Store,
    cwd: &Path,
    path: &Path,
    client: &Client,
    base_url: &str,
    reference: String,
    active: ActiveCredential,
    force: bool,
    timeout_seconds: u64,
    secrets: &dyn CloudSecretStore,
) -> Result<CloudLoginOutcome> {
    let linked = link_with_secret_store(
        store,
        cwd,
        CloudLinkRequest {
            project_id: active.project_id.clone(),
            base_url: base_url.to_string(),
            origin_id: Some(active.origin_id.clone()),
            credential_ref: reference.clone(),
            force,
        },
        secrets,
    );
    let status = match linked {
        Ok(value) => value,
        Err(error) => {
            match cleanup_failed_login_grant(
                client,
                base_url,
                &active.refresh_token,
                timeout_seconds,
                path,
                &reference,
                secrets,
            )
            .await
            {
                Ok(()) => return Err(error),
                Err(revoke_error) => {
                    return Err(anyhow::anyhow!(
                        "CLOUD_LOGIN_RECOVERY_REQUIRED: link activation failed with {}; remote revocation failed with {}; the keyring credential and recovery pointer were retained for `foremerge cloud logout`",
                        error_code(&error),
                        error_code(&revoke_error)
                    ));
                }
            }
        }
    };
    let _ = remove_auth_recovery_at(path, &reference);
    Ok(CloudLoginOutcome {
        authenticated: true,
        linked: true,
        credential_ref: reference,
        connector_id: active.connector_id,
        tenant_id: active.tenant_id,
        project_id: active.project_id,
        origin_id: active.origin_id,
        scope: active.scope,
        access_expires_at: active.access_expires_at,
        refresh_expires_at: active.refresh_expires_at,
        status,
    })
}

pub async fn logout(
    store: &Store,
    cwd: &Path,
    options: CloudLogoutOptions,
) -> Result<CloudLogoutOutcome> {
    logout_with_secret_store(store, cwd, options, &OsKeyringSecretStore).await
}

pub async fn logout_with_secret_store(
    store: &Store,
    cwd: &Path,
    options: CloudLogoutOptions,
    secrets: &dyn CloudSecretStore,
) -> Result<CloudLogoutOutcome> {
    if !(1..=120).contains(&options.timeout_seconds) {
        bail!("INVALID_INPUT: --timeout-seconds must be between 1 and 120");
    }
    let path = config_path(cwd)?;
    let Some(config) = load_config_optional_at(&path)? else {
        return logout_auth_recovery(&path, options, secrets).await;
    };
    validate_current_link(store, &path, &config)?;
    if config.credential_ref.starts_with("env:") {
        bail!(
            "CLOUD_LOGOUT_ENV_CREDENTIAL: environment credentials are managed by the host; unset the configured variable instead"
        );
    }
    if options.local_only {
        // Deliberate local-only cleanup must remain available even when the
        // keyring document is corrupt and therefore cannot be decoded.
        let local_secret_removed = delete_stored_credential(&config.credential_ref, secrets)?;
        return Ok(CloudLogoutOutcome {
            logged_out: true,
            remote_revocation_requested: false,
            remote_revocation_accepted: false,
            local_secret_removed,
            link_preserved: true,
            credential_ref: config.credential_ref,
        });
    }
    let stored = match load_stored_credential(&config.credential_ref, secrets) {
        Ok(value) => Some(value),
        Err(error) if error_code(&error) == "CLOUD_CREDENTIAL_MISSING" => None,
        Err(error) => return Err(error),
    };
    let Some(stored) = stored else {
        return Ok(CloudLogoutOutcome {
            logged_out: true,
            remote_revocation_requested: false,
            remote_revocation_accepted: false,
            local_secret_removed: false,
            link_preserved: true,
            credential_ref: config.credential_ref,
        });
    };
    let client = build_http_client(options.timeout_seconds)?;
    let active = match stored {
        StoredCredential::Active(active) => active,
        StoredCredential::PendingRevocation(_) => bail!(
            "CLOUD_CREDENTIAL_INCOMPLETE: active link contains a pending-revocation credential; local credential was retained"
        ),
        StoredCredential::DeviceAuthorizationPending(_) => bail!(
            "CLOUD_CREDENTIAL_INCOMPLETE: active link contains a pending device authorization; local credential was retained"
        ),
        StoredCredential::RefreshInFlight(marker) => {
            marker.validate()?;
            // A no-oracle revoke of the previous generation can say 200 after
            // rotation without revoking the new grant. Recover the exact
            // idempotent rotation response first, then revoke the returned
            // current refresh token. Logout does not require the recovered
            // credential to be written back: a read-only or failing keyring
            // must not prevent revocation while the current token is in
            // memory. Failure deliberately retains the original marker.
            let active = refresh_connector_credential(&client, &marker)
                .await
                .context(
                    "CLOUD_REVOKE_UNCONFIRMED: refresh rotation could not be recovered; local credential was retained",
                )?;
            let _ = store_credential(
                &config.credential_ref,
                &StoredCredential::Active(active.clone()),
                secrets,
            );
            active
        }
    };
    active.validate()?;
    if active.base_url != config.base_url {
        bail!(
            "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: stored credential service origin differs from the active link"
        );
    }
    let remote_revocation_accepted = {
        revoke_connector_token(
            &client,
            &config.base_url,
            &active.refresh_token,
            options.timeout_seconds,
        )
        .await?;
        true
    };
    clear_refresh_lease_after_logout(store, &path, &config)?;
    let local_secret_removed = delete_stored_credential(&config.credential_ref, secrets)?;
    let _ = remove_auth_recovery_at(&path, &config.credential_ref);
    Ok(CloudLogoutOutcome {
        logged_out: true,
        remote_revocation_requested: true,
        remote_revocation_accepted,
        local_secret_removed,
        link_preserved: true,
        credential_ref: config.credential_ref,
    })
}

async fn logout_auth_recovery(
    config_path: &Path,
    options: CloudLogoutOptions,
    secrets: &dyn CloudSecretStore,
) -> Result<CloudLogoutOutcome> {
    let recovery = load_auth_recovery_optional_at(config_path)?.ok_or_else(|| {
        anyhow::anyhow!(
            "NOT_LINKED: repository has no cloud link or pending connector-login recovery"
        )
    })?;
    if options.local_only {
        let local_secret_removed = delete_stored_credential(&recovery.credential_ref, secrets)?;
        remove_auth_recovery_at(config_path, &recovery.credential_ref)?;
        return Ok(CloudLogoutOutcome {
            logged_out: true,
            remote_revocation_requested: false,
            remote_revocation_accepted: false,
            local_secret_removed,
            link_preserved: false,
            credential_ref: recovery.credential_ref,
        });
    }
    let stored = match load_stored_credential(&recovery.credential_ref, secrets) {
        Ok(value) => value,
        Err(error) if error_code(&error) == "CLOUD_CREDENTIAL_MISSING" => {
            bail!(
                "CLOUD_LOGIN_RECOVERY_CREDENTIAL_MISSING: the pending connector grant cannot be revoked because its keyring credential is unavailable; the recovery pointer was retained"
            )
        }
        Err(error) => return Err(error),
    };
    let client = build_http_client(options.timeout_seconds)?;
    let refresh_token = match stored {
        StoredCredential::Active(active) => {
            active.validate()?;
            if active.base_url != recovery.base_url
                || recovery
                    .connector_id
                    .as_deref()
                    .is_some_and(|value| value != active.connector_id)
                || recovery
                    .tenant_id
                    .as_deref()
                    .is_some_and(|value| value != active.tenant_id)
                || recovery
                    .project_id
                    .as_deref()
                    .is_some_and(|value| value != active.project_id)
                || recovery
                    .origin_id
                    .as_deref()
                    .is_some_and(|value| value != active.origin_id)
            {
                bail!(
                    "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: pending login recovery does not match its keyring credential"
                );
            }
            active.refresh_token
        }
        StoredCredential::PendingRevocation(pending) => {
            pending.validate()?;
            if pending.base_url != recovery.base_url {
                bail!(
                    "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: pending revocation service origin differs from its recovery pointer"
                );
            }
            pending.refresh_token
        }
        StoredCredential::RefreshInFlight(marker) => {
            marker.validate()?;
            if marker.base_url != recovery.base_url {
                bail!(
                    "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: in-flight login acknowledgement belongs to another cloud origin"
                );
            }
            let active = refresh_connector_credential(&client, &marker)
                .await
                .context(
                    "CLOUD_REVOKE_UNCONFIRMED: in-flight login acknowledgement could not be recovered; local marker was retained",
                )?;
            let _ = store_credential(
                &recovery.credential_ref,
                &StoredCredential::Active(active.clone()),
                secrets,
            );
            active.refresh_token
        }
        StoredCredential::DeviceAuthorizationPending(_) => bail!(
            "CLOUD_DEVICE_AUTHORIZATION_PENDING: resume with `foremerge cloud login` or cancel with `foremerge cloud logout --local-only`"
        ),
    };
    // Failure returns before either local artifact is removed, so this exact
    // credential remains available for a later no-oracle revoke retry.
    revoke_connector_token(
        &client,
        &recovery.base_url,
        &refresh_token,
        options.timeout_seconds,
    )
    .await?;
    let local_secret_removed = delete_stored_credential(&recovery.credential_ref, secrets)?;
    remove_auth_recovery_at(config_path, &recovery.credential_ref)?;
    Ok(CloudLogoutOutcome {
        logged_out: true,
        remote_revocation_requested: true,
        remote_revocation_accepted: true,
        local_secret_removed,
        link_preserved: false,
        credential_ref: recovery.credential_ref,
    })
}

fn validate_login_scopes(scopes: &[String]) -> Result<Vec<String>> {
    let scopes = if scopes.is_empty() {
        vec![
            "sync:read".to_string(),
            "sync:write".to_string(),
            "analysis:read".to_string(),
        ]
    } else {
        scopes.to_vec()
    };
    if !(1..=3).contains(&scopes.len()) {
        bail!("INVALID_INPUT: --scope may be supplied between 1 and 3 times");
    }
    let mut unique = std::collections::BTreeSet::new();
    for scope in &scopes {
        if !matches!(scope.as_str(), "sync:read" | "sync:write" | "analysis:read") {
            bail!("INVALID_INPUT: unsupported connector scope {scope}");
        }
        if !unique.insert(scope.as_str()) {
            bail!("INVALID_INPUT: connector scopes must be unique");
        }
    }
    Ok(scopes)
}

fn pending_device_authorization(
    pending: &DeviceAuthorizationPendingCredential,
    base_url: &str,
) -> Result<DeviceAuthorizationResponse> {
    pending.validate()?;
    if pending.base_url != base_url {
        bail!("CLOUD_CREDENTIAL_IDENTITY_MISMATCH: pending device origin changed");
    }
    let expires_at = DateTime::parse_from_rfc3339(&pending.expires_at)
        .context("CLOUD_CREDENTIAL_CORRUPT: pending device expiry is not RFC3339")?
        .with_timezone(&Utc);
    let remaining = expires_at.signed_duration_since(Utc::now()).num_seconds();
    if remaining <= 0 {
        bail!("CLOUD_DEVICE_CODE_EXPIRED: pending device authorization expired");
    }
    let authorization = DeviceAuthorizationResponse {
        device_code: pending.device_code.clone(),
        user_code: pending.user_code.clone(),
        verification_uri: pending.verification_uri.clone(),
        verification_uri_complete: pending.verification_uri_complete.clone(),
        expires_in: u64::try_from(remaining)
            .context("CLOUD_CREDENTIAL_CORRUPT: pending device lifetime is invalid")?,
        interval: pending.interval,
    };
    validate_device_authorization_response(&authorization, base_url)?;
    Ok(authorization)
}

#[derive(Serialize)]
struct DeviceAuthorizationRequest<'a> {
    client_name: &'a str,
    scopes: &'a [String],
}

#[derive(Serialize)]
struct DeviceTokenPollRequest<'a> {
    device_code: &'a str,
}

#[derive(Serialize)]
struct DeviceRevokeRequest<'a> {
    refresh_token: &'a str,
}

fn build_http_client(timeout_seconds: u64) -> Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(timeout_seconds.min(5)))
        .timeout(Duration::from_secs(timeout_seconds))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("foremerge/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(Into::into)
}

enum BodyError {
    TooLarge,
    Interrupted(reqwest::Error),
}

/// Reads a response body, holding no more than `max_bytes` of it.
///
/// A chunked response does not say how long it is, so the limit has to be
/// checked as the body arrives: `Response::bytes` would hold all of it first.
async fn read_body_within(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, BodyError> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(BodyError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(BodyError::Interrupted)? {
        if chunk.len() > max_bytes - body.len() {
            return Err(BodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn read_bounded_response(response: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    read_body_within(response, max_bytes)
        .await
        .map_err(|error| match error {
            BodyError::TooLarge => anyhow::anyhow!(
                "RESOURCE_LIMIT: cloud authentication response exceeds {max_bytes} bytes"
            ),
            BodyError::Interrupted(error) => error.into(),
        })
}

async fn begin_device_authorization(
    client: &Client,
    base_url: &str,
    client_name: &str,
    scopes: &[String],
) -> Result<DeviceAuthorizationResponse> {
    let url = auth_endpoint(base_url, &[])?;
    let response = client
        .post(url)
        .header("Accept", "application/json")
        .json(&DeviceAuthorizationRequest {
            client_name,
            scopes,
        })
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("CLOUD_UNAVAILABLE: device authorization request failed"))?;
    let status = response.status();
    let bytes = read_bounded_response(response, MAX_AUTH_RESPONSE_BYTES).await?;
    if !status.is_success() {
        let code = if status == StatusCode::TOO_MANY_REQUESTS {
            "CLOUD_RATE_LIMITED"
        } else {
            "CLOUD_AUTH_DEVICE_FAILED"
        };
        bail!("{code}: control service rejected device authorization");
    }
    let authorization: DeviceAuthorizationResponse = serde_json::from_slice(&bytes)
        .context("CLOUD_PROTOCOL_ERROR: decode device authorization response")?;
    validate_device_authorization_response(&authorization, base_url)?;
    Ok(authorization)
}

fn validate_device_authorization_response(
    authorization: &DeviceAuthorizationResponse,
    base_url: &str,
) -> Result<()> {
    if !authorization.device_code.starts_with("fmd_")
        || authorization.device_code.len() != 68
        || !authorization
            .device_code
            .bytes()
            .skip(4)
            .all(|byte| byte.is_ascii_alphanumeric())
        || authorization.user_code.len() != 9
        || authorization
            .user_code
            .bytes()
            .enumerate()
            .any(|(index, byte)| {
                index == 4 && byte != b'-'
                    || index != 4 && !(byte.is_ascii_uppercase() || byte.is_ascii_digit())
            })
        || authorization.expires_in == 0
        || authorization.expires_in > MAX_DEVICE_POLL_SECONDS
        || !(1..=15).contains(&authorization.interval)
    {
        bail!("CLOUD_PROTOCOL_ERROR: device authorization response has invalid fields");
    }
    let configured_origin = Url::parse(base_url).expect("normalized base URL parses");
    for (label, value, allow_query) in [
        (
            "verification_uri",
            authorization.verification_uri.as_str(),
            false,
        ),
        (
            "verification_uri_complete",
            authorization.verification_uri_complete.as_str(),
            true,
        ),
    ] {
        if value.chars().any(char::is_control) {
            bail!("CLOUD_PROTOCOL_ERROR: {label} contains control characters");
        }
        let url = Url::parse(value)
            .context("CLOUD_PROTOCOL_ERROR: verification URI is not an absolute URL")?;
        if url.scheme() != configured_origin.scheme()
            || url.host_str().map(str::to_ascii_lowercase)
                != configured_origin.host_str().map(str::to_ascii_lowercase)
            || url.port_or_known_default() != configured_origin.port_or_known_default()
        {
            bail!("CLOUD_PROTOCOL_ERROR: {label} must use the configured cloud origin");
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || !allow_query && url.query().is_some()
        {
            bail!(
                "CLOUD_PROTOCOL_ERROR: {label} cannot contain credentials or a fragment, and the base verification URI cannot contain a query"
            );
        }
    }
    Ok(())
}

async fn poll_device_authorization(
    client: &Client,
    base_url: &str,
    authorization: &DeviceAuthorizationResponse,
    reference: &str,
    pending: &mut DeviceAuthorizationPendingCredential,
    secrets: &dyn CloudSecretStore,
) -> Result<ConnectorTokenResponse> {
    let url = auth_endpoint(base_url, &["token"])?;
    let started = tokio::time::Instant::now();
    let lifetime = Duration::from_secs(authorization.expires_in.min(MAX_DEVICE_POLL_SECONDS));
    let mut interval = authorization.interval;
    let mut transient_failures = 0_usize;
    loop {
        if started.elapsed() + Duration::from_secs(interval) >= lifetime {
            bail!("CLOUD_DEVICE_CODE_EXPIRED: device authorization expired before approval");
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let response = match client
            .post(url.clone())
            .header("Accept", "application/json")
            .json(&DeviceTokenPollRequest {
                device_code: &authorization.device_code,
            })
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) => {
                transient_failures += 1;
                if transient_failures >= MAX_HTTP_ATTEMPTS {
                    bail!("CLOUD_UNAVAILABLE: device token polling failed after bounded retries");
                }
                interval = (interval.saturating_mul(2)).min(15);
                persist_device_poll_interval(reference, pending, interval, secrets)?;
                continue;
            }
        };
        let status = response.status();
        let bytes = match read_bounded_response(response, MAX_AUTH_RESPONSE_BYTES).await {
            Ok(bytes) => bytes,
            Err(error) if error_code(&error) != "RESOURCE_LIMIT" => {
                transient_failures += 1;
                if transient_failures >= MAX_HTTP_ATTEMPTS {
                    bail!(
                        "CLOUD_UNAVAILABLE: device token response ended before a complete body; retrying the same device code did not recover it"
                    );
                }
                interval = (interval.saturating_mul(2)).min(15);
                persist_device_poll_interval(reference, pending, interval, secrets)?;
                continue;
            }
            Err(error) => return Err(error),
        };
        if status.is_success() {
            match serde_json::from_slice(&bytes) {
                Ok(token) => return Ok(token),
                Err(_) => {
                    // The server may already have committed the grant. Polling
                    // the identical device code is safe because the control
                    // contract replays its exact consumed response until the
                    // first refresh or revoke.
                    transient_failures += 1;
                    if transient_failures >= MAX_HTTP_ATTEMPTS {
                        bail!(
                            "CLOUD_PROTOCOL_ERROR: connector token response remained malformed after bounded same-code replay"
                        );
                    }
                    interval = (interval.saturating_mul(2)).min(15);
                    persist_device_poll_interval(reference, pending, interval, secrets)?;
                    continue;
                }
            }
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            transient_failures = 0;
            interval = (interval + 5).min(15);
            persist_device_poll_interval(reference, pending, interval, secrets)?;
            continue;
        }
        if retryable_status(status) {
            transient_failures += 1;
            if transient_failures >= MAX_HTTP_ATTEMPTS {
                bail!("CLOUD_UNAVAILABLE: device token polling failed after bounded retries");
            }
            interval = (interval.saturating_mul(2)).min(15);
            persist_device_poll_interval(reference, pending, interval, secrets)?;
            continue;
        }
        transient_failures = 0;
        let oauth = serde_json::from_slice::<OAuthErrorResponse>(&bytes)
            .context("CLOUD_PROTOCOL_ERROR: decode device authorization error")?;
        match oauth.error.as_str() {
            "authorization_pending" => {}
            "slow_down" => {
                interval = (interval + 5).min(15);
                persist_device_poll_interval(reference, pending, interval, secrets)?;
            }
            "expired_token" => {
                bail!("CLOUD_DEVICE_CODE_EXPIRED: device authorization expired")
            }
            "access_denied" => bail!("CLOUD_DEVICE_ACCESS_DENIED: device authorization was denied"),
            "invalid_grant" => bail!("CLOUD_DEVICE_GRANT_INVALID: device authorization is invalid"),
            _ => bail!("CLOUD_PROTOCOL_ERROR: unknown device authorization error"),
        }
    }
}

fn persist_device_poll_interval(
    reference: &str,
    pending: &mut DeviceAuthorizationPendingCredential,
    interval: u64,
    secrets: &dyn CloudSecretStore,
) -> Result<()> {
    pending.interval = interval;
    store_credential(
        reference,
        &StoredCredential::DeviceAuthorizationPending(pending.clone()),
        secrets,
    )
    .context("CLOUD_KEYRING_UNAVAILABLE: persist pending device polling interval")
}

async fn revoke_connector_token(
    client: &Client,
    base_url: &str,
    refresh_token: &str,
    _timeout_seconds: u64,
) -> Result<()> {
    let url = auth_endpoint(base_url, &["revoke"])?;
    for attempt in 0..MAX_HTTP_ATTEMPTS {
        let response = match client
            .post(url.clone())
            .header("Accept", "application/json")
            .json(&DeviceRevokeRequest { refresh_token })
            .send()
            .await
        {
            Ok(value) => value,
            Err(_) if attempt + 1 < MAX_HTTP_ATTEMPTS => {
                tokio::time::sleep(retry_delay(attempt)).await;
                continue;
            }
            Err(_) => bail!(
                "CLOUD_REVOKE_UNAVAILABLE: remote revocation failed; local credential was retained"
            ),
        };
        let status = response.status();
        let _bytes = read_bounded_response(response, MAX_AUTH_RESPONSE_BYTES).await?;
        if status.is_success() {
            return Ok(());
        }
        if retryable_status(status) && attempt + 1 < MAX_HTTP_ATTEMPTS {
            tokio::time::sleep(retry_delay(attempt)).await;
            continue;
        }
        bail!(
            "CLOUD_REVOKE_REJECTED: remote revocation was not accepted; local credential was retained"
        );
    }
    bail!("CLOUD_REVOKE_UNAVAILABLE: remote revocation failed; local credential was retained")
}

async fn cleanup_failed_login_grant(
    client: &Client,
    base_url: &str,
    refresh_token: &str,
    timeout_seconds: u64,
    config_path: &Path,
    credential_ref: &str,
    secrets: &dyn CloudSecretStore,
) -> Result<()> {
    // Nothing local is removed until the no-oracle control endpoint confirms
    // revocation. On failure, the keyring record and nonsecret recovery
    // pointer remain an exact retry path for `cloud logout`.
    revoke_connector_token(client, base_url, refresh_token, timeout_seconds).await?;
    let _ = delete_stored_credential(credential_ref, secrets);
    let _ = remove_auth_recovery_at(config_path, credential_ref);
    Ok(())
}

async fn store_initial_pending_credential(
    reference: &str,
    credential: &StoredCredential,
    secrets: &dyn CloudSecretStore,
) -> Result<()> {
    let mut last_error = None;
    for attempt in 0..MAX_HTTP_ATTEMPTS {
        match store_credential(reference, credential, secrets) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt + 1 < MAX_HTTP_ATTEMPTS {
                    tokio::time::sleep(retry_delay(attempt)).await;
                }
            }
        }
    }
    Err(last_error.expect("at least one keyring persistence attempt"))
}

pub fn link(store: &Store, cwd: &Path, request: CloudLinkRequest) -> Result<CloudStatus> {
    link_with_secret_store(store, cwd, request, &OsKeyringSecretStore)
}

pub fn link_with_secret_store(
    store: &Store,
    cwd: &Path,
    mut request: CloudLinkRequest,
    secrets: &dyn CloudSecretStore,
) -> Result<CloudStatus> {
    validate_identifier(&request.project_id, "--project")?;
    let base_url = normalize_base_url(&request.base_url)?;
    validate_credential_ref(&request.credential_ref)?;
    let credential_binding = credential_binding_for_link(&request, secrets)?;
    if let Some(binding) = credential_binding.as_ref() {
        if request.project_id != binding.project_id {
            bail!(
                "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: authenticated project does not match --project"
            );
        }
        if let Some(origin_id) = request.origin_id.as_deref() {
            if origin_id != binding.origin_id {
                bail!(
                    "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: authenticated origin does not match --origin"
                );
            }
        }
        request.origin_id = Some(binding.origin_id.clone());
    }
    let path = config_path(cwd)?;
    let existing = load_stored_config_optional_at(&path)?;
    let reusable_hint = if existing.is_none() && request.origin_id.is_none() {
        find_reusable_link_generation(store, &request.project_id, &base_url, None)?
    } else {
        None
    };
    let origin_id = match request.origin_id {
        Some(value) => {
            validate_identifier(&value, "--origin")?;
            value
        }
        None => existing
            .as_ref()
            .and_then(stored_config_identity)
            .filter(|(_, project_id, existing_base_url, _)| {
                project_id == &request.project_id && existing_base_url == &base_url
            })
            .map(|(_, _, _, origin_id)| origin_id.to_string())
            .or_else(|| reusable_hint.as_ref().map(|value| value.origin_id.clone()))
            .unwrap_or_else(|| format!("orgn_{}", Uuid::new_v4().simple())),
    };
    reject_abandoned_origin_reuse(store, &request.project_id, &origin_id)?;
    let reusable =
        find_reusable_link_generation(store, &request.project_id, &base_url, Some(&origin_id))?;

    let same_config = existing.as_ref().is_some_and(|value| {
        let (_, project_id, existing_base_url, existing_origin_id) =
            stored_config_identity(value).expect("stored config has identity");
        project_id == request.project_id
            && existing_base_url == base_url
            && existing_origin_id == origin_id
            && stored_config_credential_ref(value) == request.credential_ref
    });
    if existing.is_some() && !same_config && !request.force {
        bail!(
            "ALREADY_LINKED: this repository already has a different cloud link; inspect `foremerge cloud status` and pass --force only if replacing it is intentional"
        );
    }
    if let Some((_, previous_project, previous_base_url, previous_origin)) =
        existing.as_ref().and_then(stored_config_identity)
    {
        if previous_project == request.project_id
            && previous_origin == origin_id
            && previous_base_url != base_url
        {
            bail!(
                "CLOUD_ORIGIN_REUSE_AMBIGUOUS: changing service origin for the same project requires a new connector --origin so origin_seq cannot be reset against an unknown server history"
            );
        }
    }

    let same_generation = existing.as_ref().and_then(|value| match value {
        StoredCloudLinkConfig::Current(config)
            if config.project_id == request.project_id
                && config.base_url == base_url
                && config.origin_id == origin_id =>
        {
            Some((config.link_id.clone(), config.linked_at.clone()))
        }
        _ => None,
    });
    let (link_id, linked_at) = same_generation
        .or_else(|| {
            reusable
                .as_ref()
                .map(|value| (value.link_id.clone(), value.linked_at.clone()))
        })
        .unwrap_or_else(|| {
            (
                format!("lnk_{}", Uuid::new_v4().simple()),
                Utc::now().to_rfc3339(),
            )
        });
    let legacy_origin_reused = existing.as_ref().is_some_and(|value| {
        matches!(value, StoredCloudLinkConfig::Legacy(config)
            if config.project_id == request.project_id
                && config.base_url == base_url
                && config.origin_id == origin_id)
    });
    let config = CloudLinkConfig {
        version: CONFIG_VERSION,
        link_id,
        project_id: request.project_id.clone(),
        base_url,
        origin_id,
        credential_ref: request.credential_ref,
        linked_at,
    };
    activate_link_generation_and_save_config(
        store,
        &path,
        &config,
        legacy_origin_reused,
        credential_binding.as_ref(),
    )?;
    ensure_replication_state(store, &request.project_id)?;
    status_with_secret_store(store, cwd, secrets)
}

fn find_reusable_link_generation(
    store: &Store,
    project_id: &str,
    base_url: &str,
    origin_id: Option<&str>,
) -> Result<Option<LinkGeneration>> {
    let conn = store.lock()?;
    let mut statement = conn.prepare(
        "SELECT link_id, base_url, tenant_id, connector_id, project_id, origin_id, state,
                sequence_status, last_origin_seq, observed_project_version, linked_at
         FROM cloud_link_generations
         WHERE project_id = ?1 AND base_url = ?2
           AND (?3 IS NULL OR origin_id = ?3)
           AND NOT EXISTS(
             SELECT 1 FROM cloud_origin_abandonments abandonment
             WHERE abandonment.link_id = cloud_link_generations.link_id
           )
         ORDER BY CASE state WHEN 'ACTIVE' THEN 0 WHEN 'UNLINKED' THEN 1 ELSE 2 END,
                  updated_at DESC
         LIMIT 2",
    )?;
    let generations = statement
        .query_map(
            params![project_id, base_url, origin_id],
            link_generation_from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if generations.len() > 1 {
        bail!(
            "CLOUD_ORIGIN_REUSE_AMBIGUOUS: more than one durable generation exists for this service, project, and origin"
        );
    }
    Ok(generations.into_iter().next())
}

fn reject_abandoned_origin_reuse(store: &Store, project_id: &str, origin_id: &str) -> Result<()> {
    let conn = store.lock()?;
    let abandoned: bool = conn.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM cloud_origin_abandonments abandonment
           JOIN cloud_link_generations generation ON generation.link_id = abandonment.link_id
           WHERE generation.project_id = ?1 AND generation.origin_id = ?2
         )",
        params![project_id, origin_id],
        |row| row.get(0),
    )?;
    if abandoned {
        bail!(
            "CLOUD_ABANDONED_ORIGIN_REUSE: this project/origin stream was permanently retired; authenticate or link with a new origin"
        );
    }
    Ok(())
}

fn activate_link_generation_and_save_config(
    store: &Store,
    path: &Path,
    config: &CloudLinkConfig,
    legacy_upgrade: bool,
    credential_binding: Option<&CredentialBinding>,
) -> Result<()> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let abandoned_origin: bool = tx.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM cloud_origin_abandonments abandonment
           JOIN cloud_link_generations generation ON generation.link_id = abandonment.link_id
           WHERE generation.project_id = ?1 AND generation.origin_id = ?2
         )",
        params![config.project_id, config.origin_id],
        |row| row.get(0),
    )?;
    if abandoned_origin {
        bail!(
            "CLOUD_ABANDONED_ORIGIN_REUSE: this project/origin stream was permanently retired; authenticate or link with a new origin"
        );
    }
    let active_link_id: Option<String> = tx
        .query_row(
            "SELECT link_id FROM cloud_link_generations WHERE state = 'ACTIVE'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(active_link_id) = active_link_id.as_deref() {
        if active_link_id != config.link_id {
            clear_expired_or_reject_live_refresh_lease(&tx, active_link_id)?;
            let unresolved: i64 = tx.query_row(
                "SELECT COUNT(*) FROM cloud_outbox outbox
                 WHERE link_id = ?1
                   AND (state <> 'ACKNOWLEDGED' OR NOT EXISTS(
                     SELECT 1 FROM cloud_command_receipts receipt
                     WHERE receipt.command_id = outbox.command_id
                   ))",
                [active_link_id],
                |row| row.get(0),
            )?;
            if unresolved > 0 {
                bail!(
                    "CLOUD_OUTBOX_RELINK_BLOCKED: active link generation has {unresolved} unresolved commands; reconcile them before replacing the link"
                );
            }
            tx.execute(
                "UPDATE cloud_link_generations
                 SET state = 'SUPERSEDED', superseded_at = ?2, updated_at = ?2
                 WHERE link_id = ?1 AND state = 'ACTIVE'",
                params![active_link_id, now],
            )?;
        }
    }

    if let Some(existing) = load_link_generation_conn(&tx, &config.link_id)? {
        let abandoned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_origin_abandonments WHERE link_id = ?1)",
            [&config.link_id],
            |row| row.get(0),
        )?;
        if abandoned {
            bail!(
                "CLOUD_ABANDONED_ORIGIN_REUSE: an abandoned link generation cannot be reactivated"
            );
        }
        if existing.base_url != config.base_url
            || existing.project_id != config.project_id
            || existing.origin_id != config.origin_id
            || existing.linked_at != config.linked_at
        {
            bail!(
                "CLOUD_LINK_GENERATION_MISMATCH: config attempts to reuse a durable link id with different identity"
            );
        }
        if let Some(binding) = credential_binding {
            validate_generation_credential_binding(&existing, binding)?;
        }
        tx.execute(
            "UPDATE cloud_link_generations
             SET state = 'ACTIVE',
                 tenant_id = COALESCE(tenant_id, ?3),
                 connector_id = COALESCE(connector_id, ?4),
                 tenant_bound_at = CASE
                   WHEN tenant_id IS NULL AND ?3 IS NOT NULL THEN ?2
                   ELSE tenant_bound_at
                 END,
                 superseded_at = NULL, updated_at = ?2
             WHERE link_id = ?1",
            params![
                config.link_id,
                now,
                credential_binding.map(|value| value.tenant_id.as_str()),
                credential_binding.map(|value| value.connector_id.as_str()),
            ],
        )?;
    } else {
        let quarantined: i64 = tx.query_row(
            "SELECT COUNT(*) FROM cloud_outbox_legacy_quarantine
             WHERE project_id = ?1 AND origin_id = ?2",
            params![config.project_id, config.origin_id],
            |row| row.get(0),
        )?;
        let sequence_status = if legacy_upgrade || quarantined > 0 {
            "QUARANTINED"
        } else {
            "READY"
        };
        tx.execute(
            "INSERT INTO cloud_link_generations(
               link_id, config_version, base_url, tenant_id, connector_id, project_id, origin_id,
               state, sequence_status, last_origin_seq, observed_project_version,
               linked_at, tenant_bound_at, superseded_at, created_at, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 'ACTIVE', ?8, 0, NULL,
                      ?9, ?10, NULL, ?11, ?11)",
            params![
                config.link_id,
                i64::from(config.version),
                config.base_url,
                credential_binding.map(|value| value.tenant_id.as_str()),
                credential_binding.map(|value| value.connector_id.as_str()),
                config.project_id,
                config.origin_id,
                sequence_status,
                config.linked_at,
                credential_binding.map(|_| now.as_str()),
                now,
            ],
        )?;
    }
    // Filesystem and SQLite cannot share a native transaction. Rename the
    // prepared config while holding SQLite's writer lock, then commit the DB
    // generation. A crash on either side leaves a detectable mismatch and all
    // send/enqueue paths fail closed.
    save_config_at(path, config)?;
    tx.commit()?;
    Ok(())
}

fn load_link_generation(store: &Store, link_id: &str) -> Result<Option<LinkGeneration>> {
    let conn = store.lock()?;
    load_link_generation_conn(&conn, link_id)
}

fn clear_expired_or_reject_live_refresh_lease(
    conn: &rusqlite::Connection,
    link_id: &str,
) -> Result<()> {
    let lease: (Option<String>, Option<String>) = conn.query_row(
        "SELECT credential_refresh_lease_id, credential_refresh_lease_expires_at
         FROM cloud_link_generations WHERE link_id = ?1",
        [link_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    match lease {
        (None, None) => Ok(()),
        (Some(_), Some(expires_at)) => {
            let expires = DateTime::parse_from_rfc3339(&expires_at)
                .context("CORRUPT_STORE: credential refresh lease expiry is not RFC3339")?
                .with_timezone(&Utc);
            if expires > Utc::now() {
                bail!(
                    "CLOUD_CREDENTIAL_REFRESH_IN_PROGRESS: wait for credential refresh before relinking or unlinking"
                );
            }
            conn.execute(
                "UPDATE cloud_link_generations
                 SET credential_refresh_lease_id = NULL,
                     credential_refresh_lease_expires_at = NULL
                 WHERE link_id = ?1",
                [link_id],
            )?;
            Ok(())
        }
        _ => bail!("CORRUPT_STORE: credential refresh lease fields are incoherent"),
    }
}

fn clear_refresh_lease_after_logout(
    store: &Store,
    path: &Path,
    config: &CloudLinkConfig,
) -> Result<()> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let current = load_config_optional_at(path)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link was removed during logout")
    })?;
    if current != *config {
        bail!("CLOUD_LINK_CHANGED: cloud link changed during logout");
    }
    let generation = load_link_generation_conn(&tx, &config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    validate_active_link_generation(&generation, config)?;
    tx.execute(
        "UPDATE cloud_link_generations
         SET credential_refresh_lease_id = NULL,
             credential_refresh_lease_expires_at = NULL,
             updated_at = ?2
         WHERE link_id = ?1 AND state = 'ACTIVE'",
        params![config.link_id, now],
    )?;
    tx.commit()?;
    Ok(())
}

fn load_link_generation_conn(
    conn: &rusqlite::Connection,
    link_id: &str,
) -> Result<Option<LinkGeneration>> {
    conn.query_row(
        "SELECT link_id, base_url, tenant_id, connector_id, project_id, origin_id, state,
                sequence_status, last_origin_seq, observed_project_version, linked_at
         FROM cloud_link_generations WHERE link_id = ?1",
        [link_id],
        link_generation_from_row,
    )
    .optional()
    .map_err(Into::into)
}

fn link_generation_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LinkGeneration> {
    Ok(LinkGeneration {
        link_id: row.get(0)?,
        base_url: row.get(1)?,
        tenant_id: row.get(2)?,
        connector_id: row.get(3)?,
        project_id: row.get(4)?,
        origin_id: row.get(5)?,
        state: row.get(6)?,
        sequence_status: row.get(7)?,
        last_origin_seq: sqlite_u64(row.get(8)?, "link origin sequence")?,
        observed_project_version: row
            .get::<_, Option<i64>>(9)?
            .map(|value| sqlite_u64(value, "link observed project version"))
            .transpose()?,
        linked_at: row.get(10)?,
    })
}

fn link_generation_matches_config(generation: &LinkGeneration, config: &CloudLinkConfig) -> bool {
    generation.link_id == config.link_id
        && generation.base_url == config.base_url
        && generation.project_id == config.project_id
        && generation.origin_id == config.origin_id
}

fn validate_active_link_generation(
    generation: &LinkGeneration,
    config: &CloudLinkConfig,
) -> Result<()> {
    if !link_generation_matches_config(generation, config) {
        bail!("CLOUD_LINK_GENERATION_MISMATCH: config does not match its durable link generation");
    }
    if generation.state != "ACTIVE" {
        bail!(
            "CLOUD_LINK_STALE: configured link generation is {}; rerun `foremerge cloud link`",
            generation.state.to_lowercase()
        );
    }
    Ok(())
}

fn validate_generation_credential_binding(
    generation: &LinkGeneration,
    binding: &CredentialBinding,
) -> Result<()> {
    if generation.project_id != binding.project_id || generation.origin_id != binding.origin_id {
        bail!(
            "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: authenticated project/origin differs from the durable link generation"
        );
    }
    if let Some(tenant_id) = generation.tenant_id.as_deref() {
        if tenant_id != binding.tenant_id {
            bail!(
                "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: authenticated tenant differs from the durable link generation"
            );
        }
    }
    if let Some(connector_id) = generation.connector_id.as_deref() {
        if connector_id != binding.connector_id {
            bail!(
                "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: authenticated connector differs from the durable link generation"
            );
        }
    }
    Ok(())
}

fn validate_current_link(
    store: &Store,
    path: &Path,
    expected_config: &CloudLinkConfig,
) -> Result<LinkGeneration> {
    let current_config = load_config_optional_at(path)?
        .ok_or_else(|| anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link was removed"))?;
    if &current_config != expected_config {
        bail!("CLOUD_LINK_CHANGED: cloud link changed while the operation was in progress");
    }
    let generation = load_link_generation(store, &expected_config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    validate_active_link_generation(&generation, expected_config)?;
    Ok(generation)
}

fn bind_link_tenant(
    store: &Store,
    path: &Path,
    config: &CloudLinkConfig,
    remote: &SyncStatus,
) -> Result<()> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let current_config = load_config_optional_at(path)?
        .ok_or_else(|| anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link was removed during sync"))?;
    if current_config != *config {
        bail!("CLOUD_LINK_CHANGED: cloud link changed during sync");
    }
    let generation = load_link_generation_conn(&tx, &config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    validate_active_link_generation(&generation, config)?;
    if let Some(tenant_id) = generation.tenant_id.as_deref() {
        if tenant_id != remote.tenant_id {
            bail!(
                "CLOUD_TENANT_MISMATCH: authenticated project tenant differs from the durable link binding"
            );
        }
    }
    let updated = tx.execute(
        "UPDATE cloud_link_generations
         SET tenant_id = COALESCE(tenant_id, ?2),
             tenant_bound_at = COALESCE(tenant_bound_at, ?3),
             observed_project_version = CASE
               WHEN observed_project_version = ?4 THEN observed_project_version
               ELSE NULL
             END,
             updated_at = ?3
         WHERE link_id = ?1 AND state = 'ACTIVE'
           AND (tenant_id IS NULL OR tenant_id = ?2)",
        params![
            config.link_id,
            remote.tenant_id,
            now,
            sqlite_i64(remote.project_version, "project version")?
        ],
    )?;
    if updated != 1 {
        bail!("CLOUD_LINK_CHANGED: link generation changed while binding its tenant");
    }
    tx.commit()?;
    Ok(())
}

fn finish_link_sync(
    store: &Store,
    path: &Path,
    config: &CloudLinkConfig,
    remote: &SyncStatus,
    cursor: u64,
    observed_head: u64,
) -> Result<()> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let current_config = load_config_optional_at(path)?
        .ok_or_else(|| anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link was removed during sync"))?;
    if current_config != *config {
        bail!("CLOUD_LINK_CHANGED: cloud link changed during sync");
    }
    let generation = load_link_generation_conn(&tx, &config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    validate_active_link_generation(&generation, config)?;
    if generation.tenant_id.as_deref() != Some(remote.tenant_id.as_str()) {
        bail!("CLOUD_TENANT_MISMATCH: sync tenant does not match the durable link binding");
    }
    let replication_updated = tx.execute(
        "UPDATE cloud_replication_state
         SET cloud_head = ?2, last_server_time = ?3, last_sync_at = ?4,
             last_error_code = NULL, last_error_at = NULL, updated_at = ?4
         WHERE project_id = ?1",
        params![
            config.project_id,
            sqlite_i64(observed_head, "cloud head")?,
            remote.server_time,
            now
        ],
    )?;
    if replication_updated != 1 {
        bail!("CORRUPT_STORE: cloud replication state disappeared while finishing sync");
    }
    if cursor == remote.cloud_head {
        let generation_updated = tx.execute(
            "UPDATE cloud_link_generations
             SET observed_project_version = ?2, updated_at = ?3
             WHERE link_id = ?1 AND state = 'ACTIVE' AND tenant_id = ?4",
            params![
                config.link_id,
                sqlite_i64(remote.project_version, "project version")?,
                now,
                remote.tenant_id
            ],
        )?;
        if generation_updated != 1 {
            bail!("CLOUD_LINK_CHANGED: link generation changed while finishing sync");
        }
    }
    tx.commit()?;
    Ok(())
}

fn enqueue_blocked_reason(
    generation: Option<&LinkGeneration>,
    generation_matches: bool,
    counts: &StoredCounts,
) -> Option<String> {
    let Some(generation) = generation else {
        return Some("link_generation_missing".to_string());
    };
    if !generation_matches {
        return Some("link_generation_mismatch".to_string());
    }
    if generation.state != "ACTIVE" {
        return Some(format!(
            "link_generation_is_{}",
            generation.state.to_ascii_lowercase()
        ));
    }
    if generation.sequence_status != "READY" {
        return Some("origin_sequence_is_quarantined".to_string());
    }
    if generation.tenant_id.is_none() {
        return Some("tenant_not_verified".to_string());
    }
    if generation.observed_project_version.is_none() {
        return Some("project_version_not_synchronized".to_string());
    }
    if counts.outbox_failed > 0 {
        return Some("outbox_has_failed_command".to_string());
    }
    if counts.outbox_invariant_violations > 0 {
        return Some("outbox_invariant_violation".to_string());
    }
    None
}

pub fn status(store: &Store, cwd: &Path) -> Result<CloudStatus> {
    status_with_secret_store(store, cwd, &OsKeyringSecretStore)
}

pub fn status_with_secret_store(
    store: &Store,
    cwd: &Path,
    secrets: &dyn CloudSecretStore,
) -> Result<CloudStatus> {
    let path = config_path(cwd)?;
    let config = load_config_optional_at(&path)?;
    let counts = stored_counts(store, config.as_ref())?;
    let Some(config) = config else {
        let outbox_blocking_failure = load_blocking_failure(store, None)?;
        let continuity_state = if counts.abandoned_unresolved_commands > 0 {
            "diverged"
        } else if outbox_blocking_failure.is_some() {
            "blocked"
        } else {
            "continuous"
        };
        let recovery = load_auth_recovery_optional_at(&path)?;
        let recovery_health = recovery
            .as_ref()
            .map(|value| credential_health(&value.credential_ref, secrets));
        return Ok(CloudStatus {
            linked: false,
            config_version: None,
            config_path: path.to_string_lossy().into_owned(),
            link_id: None,
            link_generation_status: None,
            link_sequence_status: None,
            link_tenant_bound: false,
            last_enqueued_origin_seq: None,
            enqueue_ready: false,
            enqueue_blocked_reason: Some(
                if recovery.is_some() {
                    "connector_login_recovery_required"
                } else {
                    "repository_is_not_linked"
                }
                .to_string(),
            ),
            project_id: recovery.as_ref().and_then(|value| value.project_id.clone()),
            tenant_id: recovery.as_ref().and_then(|value| value.tenant_id.clone()),
            connector_id: recovery
                .as_ref()
                .and_then(|value| value.connector_id.clone()),
            base_url: recovery.as_ref().map(|value| value.base_url.clone()),
            origin_id: recovery.as_ref().and_then(|value| value.origin_id.clone()),
            credential_ref: recovery.as_ref().map(|value| value.credential_ref.clone()),
            credential_available: recovery_health
                .as_ref()
                .is_some_and(|value| value.available),
            credential_kind: recovery_health.as_ref().map(|value| value.kind.clone()),
            credential_state: match recovery_health.as_ref().map(|value| value.state.as_str()) {
                Some("ready") | Some("pending_revocation") => "login_recovery_required".to_string(),
                Some(state) => state.to_string(),
                None => "not_configured".to_string(),
            },
            credential_error_code: recovery_health
                .as_ref()
                .and_then(|value| value.error_code.clone())
                .or_else(|| {
                    recovery.as_ref().map(|_| {
                        if recovery_health
                            .as_ref()
                            .is_some_and(|value| value.state == "device_authorization_pending")
                        {
                            "CLOUD_DEVICE_AUTHORIZATION_PENDING".to_string()
                        } else {
                            "CLOUD_LOGIN_RECOVERY_REQUIRED".to_string()
                        }
                    })
                }),
            credential_access_expires_at: recovery_health
                .as_ref()
                .and_then(|value| value.access_expires_at.clone()),
            credential_refresh_expires_at: recovery_health
                .as_ref()
                .and_then(|value| value.refresh_expires_at.clone()),
            credential_refresh_in_flight: recovery_health
                .as_ref()
                .is_some_and(|value| value.refresh_in_flight),
            cursor: 0,
            verified_cache_cursor: 0,
            verified_cache_head_hash: "GENESIS".to_string(),
            applied_projection_cursor: 0,
            applied_projection_head_hash: "GENESIS".to_string(),
            projection_lag_events: 0,
            projection_last_error_code: None,
            cloud_head: None,
            project_version: None,
            cloud_head_hash: None,
            project_status: None,
            retention_days: None,
            earliest_available_seq: None,
            lag_events: None,
            stale: true,
            stale_reason: Some(
                if recovery.is_some() {
                    "connector_login_recovery_required"
                } else {
                    "repository_is_not_linked"
                }
                .to_string(),
            ),
            stale_after_seconds: STALE_AFTER_SECONDS,
            coverage: CloudCoverage {
                kind: "none".to_string(),
                starts_at_seq: None,
                through_seq: 0,
                remote_projection_applied: false,
            },
            snapshot_id: None,
            last_server_time: None,
            last_sync_at: None,
            last_error_code: None,
            inbound_events: counts.inbound_events,
            command_receipts: counts.receipts,
            outbox_pending_or_in_flight: counts.outbox_pending,
            outbox_pending: counts.outbox_pending_only,
            outbox_in_flight: counts.outbox_in_flight,
            outbox_acknowledged: counts.outbox_acknowledged,
            outbox_failed: counts.outbox_failed,
            outbox_invariant_violations: counts.outbox_invariant_violations,
            outbox_ready: counts.outbox_ready,
            outbox_next_attempt_at: counts.outbox_next_attempt_at,
            outbox_last_error_code: counts.outbox_last_error_code,
            outbox_blocking_failure,
            command_failure_records: counts.command_failure_records,
            outbox_delivery_ready: false,
            inactive_outbox_unresolved: counts.inactive_outbox_unresolved,
            recovery_required: recovery.is_some() || continuity_state != "continuous",
            continuity_state: continuity_state.to_string(),
            local_cloud_divergence: counts.abandoned_unresolved_commands > 0,
            abandoned_generations: counts.abandoned_generations,
            abandoned_unresolved_commands: counts.abandoned_unresolved_commands,
            legacy_quarantined_outbox: counts.legacy_quarantined_outbox,
            legacy_quarantined_unresolved: counts.legacy_quarantined_unresolved,
            preserved_projects: counts.projects,
            local_events: counts.local_events,
            local_history_queued: false,
            mutation_mode: "local_only".to_string(),
        });
    };
    let state =
        load_replication_state(store, &config.project_id)?.unwrap_or_else(|| ReplicationState {
            project_id: config.project_id.clone(),
            tenant_id: None,
            cursor: 0,
            head_hash: "GENESIS".to_string(),
            cloud_head: None,
            project_version: None,
            status_head_hash: None,
            project_status: None,
            retention_days: None,
            earliest_available_seq: None,
            last_server_time: None,
            last_sync_at: None,
            last_error_code: None,
            snapshot_id: None,
            coverage_kind: "none".to_string(),
            coverage_start_seq: None,
        });
    let lag_events = state
        .cloud_head
        .map(|cloud_head| cloud_head.saturating_sub(state.cursor));
    let projection =
        load_projection_state(store, &config.project_id)?.unwrap_or_else(|| ProjectionState {
            project_id: config.project_id.clone(),
            tenant_id: state.tenant_id.clone(),
            applied_cursor: 0,
            applied_head_hash: "GENESIS".to_string(),
            snapshot_id: None,
            last_error_code: None,
        });
    validate_projection_scope(&projection, &state)?;
    let projection_lag_events = state.cursor.saturating_sub(projection.applied_cursor);
    let (stale, stale_reason) = freshness(&state, lag_events);
    let credential = credential_health(&config.credential_ref, secrets);
    let credential_available = credential.available;
    let generation = load_link_generation(store, &config.link_id)?;
    let origin_abandoned = link_is_abandoned(store, &config.link_id)?;
    let outbox_blocking_failure = load_blocking_failure(store, Some(&config.link_id))?;
    let continuity_state = if origin_abandoned {
        "abandoned"
    } else if outbox_blocking_failure.is_some() {
        "blocked"
    } else if counts.abandoned_unresolved_commands > 0 {
        "diverged"
    } else {
        "continuous"
    };
    let generation_matches = generation
        .as_ref()
        .is_some_and(|value| link_generation_matches_config(value, &config));
    let link_generation_status = match generation.as_ref() {
        None => "MISSING".to_string(),
        Some(_) if !generation_matches => "MISMATCH".to_string(),
        Some(_) if origin_abandoned => "ABANDONED".to_string(),
        Some(value) => value.state.clone(),
    };
    let link_sequence_status = generation
        .as_ref()
        .map(|value| value.sequence_status.clone());
    let link_tenant_bound = generation
        .as_ref()
        .filter(|value| generation_matches && value.state == "ACTIVE")
        .and_then(|value| value.tenant_id.as_ref())
        .is_some();
    let enqueue_blocked_reason = if origin_abandoned {
        Some("origin_stream_abandoned".to_string())
    } else {
        enqueue_blocked_reason(generation.as_ref(), generation_matches, &counts)
    };
    let enqueue_ready = enqueue_blocked_reason.is_none();
    let tenant_id = generation
        .as_ref()
        .filter(|_| generation_matches)
        .and_then(|value| value.tenant_id.clone())
        .or(state.tenant_id);
    Ok(CloudStatus {
        linked: true,
        config_version: Some(config.version),
        config_path: path.to_string_lossy().into_owned(),
        link_id: Some(config.link_id),
        link_generation_status: Some(link_generation_status),
        link_sequence_status,
        link_tenant_bound,
        last_enqueued_origin_seq: generation
            .as_ref()
            .filter(|_| generation_matches)
            .map(|value| value.last_origin_seq),
        enqueue_ready,
        enqueue_blocked_reason,
        project_id: Some(state.project_id),
        tenant_id,
        connector_id: generation
            .as_ref()
            .filter(|_| generation_matches)
            .and_then(|value| value.connector_id.clone()),
        base_url: Some(config.base_url),
        origin_id: Some(config.origin_id),
        credential_ref: Some(config.credential_ref.clone()),
        credential_available,
        credential_kind: Some(credential.kind),
        credential_state: credential.state,
        credential_error_code: credential.error_code,
        credential_access_expires_at: credential.access_expires_at,
        credential_refresh_expires_at: credential.refresh_expires_at,
        credential_refresh_in_flight: credential.refresh_in_flight,
        cursor: state.cursor,
        verified_cache_cursor: state.cursor,
        verified_cache_head_hash: state.head_hash.clone(),
        applied_projection_cursor: projection.applied_cursor,
        applied_projection_head_hash: projection.applied_head_hash,
        projection_lag_events,
        projection_last_error_code: projection.last_error_code,
        cloud_head: state.cloud_head,
        project_version: state.project_version,
        cloud_head_hash: state.status_head_hash,
        project_status: state.project_status,
        retention_days: state.retention_days,
        earliest_available_seq: state.earliest_available_seq,
        lag_events,
        stale,
        stale_reason,
        stale_after_seconds: STALE_AFTER_SECONDS,
        coverage: CloudCoverage {
            kind: state.coverage_kind,
            starts_at_seq: state.coverage_start_seq,
            through_seq: state.cursor,
            remote_projection_applied: projection_lag_events == 0,
        },
        snapshot_id: state.snapshot_id,
        last_server_time: state.last_server_time,
        last_sync_at: state.last_sync_at,
        last_error_code: state.last_error_code,
        inbound_events: counts.inbound_events,
        command_receipts: counts.receipts,
        outbox_pending_or_in_flight: counts.outbox_pending,
        outbox_pending: counts.outbox_pending_only,
        outbox_in_flight: counts.outbox_in_flight,
        outbox_acknowledged: counts.outbox_acknowledged,
        outbox_failed: counts.outbox_failed,
        outbox_invariant_violations: counts.outbox_invariant_violations,
        outbox_ready: counts.outbox_ready,
        outbox_next_attempt_at: counts.outbox_next_attempt_at,
        outbox_last_error_code: counts.outbox_last_error_code,
        outbox_blocking_failure,
        command_failure_records: counts.command_failure_records,
        outbox_delivery_ready: credential_available
            && generation_matches
            && link_tenant_bound
            && generation
                .as_ref()
                .is_some_and(|value| value.state == "ACTIVE" && value.sequence_status == "READY")
            && counts.outbox_failed == 0
            && counts.outbox_invariant_violations == 0,
        inactive_outbox_unresolved: counts.inactive_outbox_unresolved,
        recovery_required: origin_abandoned || continuity_state == "blocked",
        continuity_state: continuity_state.to_string(),
        local_cloud_divergence: counts.abandoned_unresolved_commands > 0,
        abandoned_generations: counts.abandoned_generations,
        abandoned_unresolved_commands: counts.abandoned_unresolved_commands,
        legacy_quarantined_outbox: counts.legacy_quarantined_outbox,
        legacy_quarantined_unresolved: counts.legacy_quarantined_unresolved,
        preserved_projects: counts.projects,
        local_events: counts.local_events,
        local_history_queued: false,
        mutation_mode: if origin_abandoned {
            "cloud_origin_abandoned"
        } else {
            "agent_intent_and_conflict_lifecycle_publish_through"
        }
        .to_string(),
    })
}

pub fn diagnose(store: Option<&Store>, cwd: &Path) -> CloudDoctorDiagnostic {
    let Some(store) = store else {
        let linked = config_path(cwd).is_ok_and(|path| path.is_file());
        return CloudDoctorDiagnostic {
            linked,
            mutation_mode: if linked {
                "unknown".to_string()
            } else {
                "local_only".to_string()
            },
            link_id: None,
            link_generation_status: None,
            link_sequence_status: None,
            link_tenant_bound: false,
            connector_id: None,
            enqueue_ready: false,
            enqueue_blocked_reason: Some("cloud_store_unavailable".to_string()),
            credential_available: false,
            credential_state: "unavailable".to_string(),
            credential_error_code: Some("CLOUD_STORE_UNAVAILABLE".to_string()),
            credential_refresh_in_flight: false,
            outbox_delivery_ready: false,
            command_receipts: 0,
            outbox_pending: 0,
            outbox_in_flight: 0,
            outbox_acknowledged: 0,
            outbox_failed: 0,
            outbox_invariant_violations: 0,
            outbox_ready: 0,
            outbox_last_error_code: None,
            outbox_blocking_failure: None,
            command_failure_records: 0,
            inactive_outbox_unresolved: 0,
            recovery_required: false,
            continuity_state: "unknown".to_string(),
            local_cloud_divergence: false,
            abandoned_generations: 0,
            abandoned_unresolved_commands: 0,
            legacy_quarantined_outbox: 0,
            legacy_quarantined_unresolved: 0,
            diagnostic_error_code: Some("CLOUD_STORE_UNAVAILABLE".to_string()),
        };
    };
    match status(store, cwd) {
        Ok(status) => CloudDoctorDiagnostic {
            linked: status.linked,
            mutation_mode: status.mutation_mode,
            link_id: status.link_id,
            link_generation_status: status.link_generation_status,
            link_sequence_status: status.link_sequence_status,
            link_tenant_bound: status.link_tenant_bound,
            connector_id: status.connector_id,
            enqueue_ready: status.enqueue_ready,
            enqueue_blocked_reason: status.enqueue_blocked_reason,
            credential_available: status.credential_available,
            credential_state: status.credential_state,
            credential_error_code: status.credential_error_code,
            credential_refresh_in_flight: status.credential_refresh_in_flight,
            outbox_delivery_ready: status.outbox_delivery_ready,
            command_receipts: status.command_receipts,
            outbox_pending: status.outbox_pending,
            outbox_in_flight: status.outbox_in_flight,
            outbox_acknowledged: status.outbox_acknowledged,
            outbox_failed: status.outbox_failed,
            outbox_invariant_violations: status.outbox_invariant_violations,
            outbox_ready: status.outbox_ready,
            outbox_last_error_code: status.outbox_last_error_code,
            outbox_blocking_failure: status.outbox_blocking_failure,
            command_failure_records: status.command_failure_records,
            inactive_outbox_unresolved: status.inactive_outbox_unresolved,
            recovery_required: status.recovery_required,
            continuity_state: status.continuity_state,
            local_cloud_divergence: status.local_cloud_divergence,
            abandoned_generations: status.abandoned_generations,
            abandoned_unresolved_commands: status.abandoned_unresolved_commands,
            legacy_quarantined_outbox: status.legacy_quarantined_outbox,
            legacy_quarantined_unresolved: status.legacy_quarantined_unresolved,
            diagnostic_error_code: None,
        },
        Err(error) => {
            let linked = config_path(cwd).is_ok_and(|path| path.is_file());
            CloudDoctorDiagnostic {
                linked,
                mutation_mode: if linked {
                    "unknown".to_string()
                } else {
                    "local_only".to_string()
                },
                link_id: None,
                link_generation_status: None,
                link_sequence_status: None,
                link_tenant_bound: false,
                connector_id: None,
                enqueue_ready: false,
                enqueue_blocked_reason: Some("cloud_diagnostic_failed".to_string()),
                credential_available: false,
                credential_state: "unavailable".to_string(),
                credential_error_code: Some(error_code(&error)),
                credential_refresh_in_flight: false,
                outbox_delivery_ready: false,
                command_receipts: 0,
                outbox_pending: 0,
                outbox_in_flight: 0,
                outbox_acknowledged: 0,
                outbox_failed: 0,
                outbox_invariant_violations: 0,
                outbox_ready: 0,
                outbox_last_error_code: None,
                outbox_blocking_failure: None,
                command_failure_records: 0,
                inactive_outbox_unresolved: 0,
                recovery_required: false,
                continuity_state: "unknown".to_string(),
                local_cloud_divergence: false,
                abandoned_generations: 0,
                abandoned_unresolved_commands: 0,
                legacy_quarantined_outbox: 0,
                legacy_quarantined_unresolved: 0,
                diagnostic_error_code: Some(error_code(&error)),
            }
        }
    }
}

/// Atomically allocate one origin sequence and persist its immutable typed
/// command envelope for the currently active link generation.
///
/// This standalone library primitive is useful to integrations that already
/// own their mutation transaction. Agent/intent surface adapters instead call
/// the private transactional enqueue helper inside their local attempted-mutation
/// boundary.
pub fn enqueue_command(
    store: &Store,
    cwd: &Path,
    request: CloudEnqueueRequest,
) -> Result<CloudEnqueueOutcome> {
    let path = config_path(cwd)?;
    let config = load_config_optional_at(&path)?
        .ok_or_else(|| anyhow::anyhow!("NOT_LINKED: run `foremerge cloud link` first"))?;

    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    // The filesystem pointer is read again after acquiring SQLite's writer
    // lock. If relink completed first, its generation is authoritative and
    // this stale caller fails. If relink is still waiting on this transaction,
    // enqueue linearizes before that relink completes.
    let current_config = load_config_optional_at(&path)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link was removed during enqueue")
    })?;
    if current_config != config {
        bail!("CLOUD_LINK_CHANGED: cloud link changed during command enqueue");
    }
    let outcome = enqueue_command_tx(&tx, &config, request)?;
    tx.commit()?;
    Ok(outcome)
}

/// Pair a caller's local attempted mutation with a command only when this
/// store is bound to a repository that has an active version-2 link.
///
/// The caller already holds an `IMMEDIATE` transaction. Reading the filesystem
/// pointer while that writer lock is held linearizes this decision with link,
/// relink, and unlink, which use the same SQLite writer boundary. A missing
/// config is treated as standalone only when SQLite also has no active link;
/// half-completed/manual link changes fail closed.
pub(crate) fn enqueue_linked_command_tx(
    tx: &Transaction<'_>,
    request: CloudEnqueueRequest,
) -> Result<Option<CloudEnqueueOutcome>> {
    let common_dir: Option<String> = tx
        .query_row(
            "SELECT value FROM meta WHERE key = 'repository_common_dir'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let active_links: i64 = tx.query_row(
        "SELECT COUNT(*) FROM cloud_link_generations WHERE state = 'ACTIVE'",
        [],
        |row| row.get(0),
    )?;
    let Some(common_dir) = common_dir else {
        if active_links > 0 {
            bail!(
                "CLOUD_REPOSITORY_UNBOUND: an active cloud link exists but this store has no repository binding"
            );
        }
        return Ok(None);
    };
    let path = PathBuf::from(common_dir)
        .join("foremerge")
        .join("cloud.json");
    let config = load_config_optional_at(&path)?;
    let Some(config) = config else {
        if active_links > 0 {
            bail!("CLOUD_LINK_CHANGED: the active durable link has no matching repository config");
        }
        return Ok(None);
    };
    if active_links != 1 {
        bail!(
            "CLOUD_LINK_GENERATION_MISMATCH: repository config does not name exactly one active durable link"
        );
    }
    enqueue_command_tx(tx, &config, request).map(Some)
}

/// Transaction-scoped enqueue kernel shared by local mutation adapters.
///
/// The caller must acquire an `IMMEDIATE` transaction and verify the config
/// pointer against `config` while holding that transaction, as
/// [`enqueue_command`] does. Keeping the local attempted-operation write and
/// this call in the same transaction makes both the origin counter and command
/// envelope roll back together.
pub(crate) fn enqueue_command_tx(
    tx: &Transaction<'_>,
    config: &CloudLinkConfig,
    request: CloudEnqueueRequest,
) -> Result<CloudEnqueueOutcome> {
    if let Some(value) = request.correlation_id.as_deref() {
        validate_wire_identifier(value, "correlation_id")?;
    }
    if let Some(value) = request.causation_id.as_deref() {
        validate_wire_identifier(value, "causation_id")?;
    }
    validate_cloud_command_payload(
        &serde_json::to_value(&request.command)
            .context("serialize command for the client privacy boundary")?,
    )?;
    let command_id = format!("cmd_{}", Uuid::new_v4().simple());
    let enqueued_at = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let body_hash = command_body_hash(&request.command)?;
    let generation = load_link_generation_conn(tx, &config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    validate_active_link_generation(&generation, config)?;
    if generation.sequence_status != "READY" {
        let abandoned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_origin_abandonments WHERE link_id = ?1)",
            [&config.link_id],
            |row| row.get(0),
        )?;
        if abandoned {
            bail!(
                "CLOUD_ORIGIN_ABANDONED: this origin was retired and cannot accept another command; complete logout/unlink and use a fresh origin"
            );
        }
        bail!(
            "CLOUD_LEGACY_OUTBOX_QUARANTINED: this link's origin sequence is ambiguous; relink with a new --origin before enqueueing commands"
        );
    }
    let tenant_id = generation.tenant_id.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "CLOUD_TENANT_UNBOUND: run `foremerge cloud sync` successfully before enqueueing commands"
        )
    })?;
    let observed_project_version = generation.observed_project_version.ok_or_else(|| {
        anyhow::anyhow!(
            "CLOUD_PROJECT_VERSION_UNOBSERVED: complete `foremerge cloud sync` before enqueueing commands"
        )
    })?;
    let blocking: Option<String> = tx
        .query_row(
            "SELECT command_id FROM cloud_outbox
             WHERE link_id = ?1 AND state = 'FAILED'
             ORDER BY origin_seq LIMIT 1",
            [&config.link_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(command_id) = blocking {
        bail!(
            "CLOUD_OUTBOX_BLOCKED: failed command {command_id} must be reconciled before allocating another origin sequence"
        );
    }
    let max_origin_seq: Option<i64> = tx.query_row(
        "SELECT MAX(origin_seq) FROM cloud_outbox WHERE link_id = ?1",
        [&config.link_id],
        |row| row.get(0),
    )?;
    let max_origin_seq = max_origin_seq
        .map(|value| sqlite_u64(value, "outbox origin sequence"))
        .transpose()?
        .unwrap_or(0);
    if max_origin_seq != generation.last_origin_seq {
        bail!(
            "CORRUPT_STORE: link generation origin counter {} does not match durable outbox head {}",
            generation.last_origin_seq,
            max_origin_seq
        );
    }
    let origin_seq = generation
        .last_origin_seq
        .checked_add(1)
        .context("RESOURCE_LIMIT: cloud origin sequence overflow")?;
    let expected_project_version = match &request.command {
        // The coordinator re-evaluates these identity-based commands against
        // its authoritative head. Sealing a cached project version would make
        // two independent origins racing from the same observed head turn one
        // otherwise valid immutable command into a permanent CAS failure.
        Command::RegisterAgent(_)
        | Command::PublishIntent(_)
        | Command::CoordinateConflict(_)
        | Command::ApproveConflictResolution(_)
        | Command::ResolveConflict(_) => None,
        // Keep CAS available for future state-sensitive command adapters.
        Command::ClaimWork(_) | Command::StartWork(_) | Command::Heartbeat(_) => {
            let max_expected_project_version: Option<i64> = tx.query_row(
                "SELECT MAX(expected_project_version) FROM cloud_outbox WHERE link_id = ?1",
                [&config.link_id],
                |row| row.get(0),
            )?;
            let expected = match max_expected_project_version {
                Some(value) => sqlite_u64(value, "outbox expected project version")?
                    .checked_add(1)
                    .context("RESOURCE_LIMIT: expected cloud project version overflow")?
                    .max(observed_project_version),
                None => observed_project_version,
            };
            Some(expected)
        }
    };
    let envelope = CommandEnvelope {
        schema_version: SCHEMA_VERSION,
        command_id: command_id.clone(),
        origin_id: config.origin_id.clone(),
        origin_seq,
        body_hash: body_hash.clone(),
        expected_project_version,
        correlation_id: request.correlation_id,
        causation_id: request.causation_id,
        command: request.command,
    };
    let envelope_json = serde_json::to_string(&envelope)?;
    if envelope_json.len() > MAX_COMMAND_ENVELOPE_BYTES {
        bail!("RESOURCE_LIMIT: cloud command envelope exceeds 256 KiB");
    }
    let envelope_hash = format!("sha256:{:x}", Sha256::digest(envelope_json.as_bytes()));
    tx.execute(
        "INSERT INTO cloud_outbox(
           command_id, link_id, tenant_id, project_id, origin_id, origin_seq,
           schema_version, body_hash, expected_project_version, envelope_hash, envelope_json, state,
           attempt_count, created_at, updated_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'PENDING', 0, ?12, ?12)",
        params![
            command_id,
            config.link_id,
            tenant_id,
            config.project_id,
            config.origin_id,
            sqlite_i64(origin_seq, "origin sequence")?,
            i64::from(SCHEMA_VERSION),
            body_hash,
            expected_project_version
                .map(|value| sqlite_i64(value, "expected project version"))
                .transpose()?,
            envelope_hash,
            envelope_json,
            enqueued_at,
        ],
    )?;
    let updated = tx.execute(
        "UPDATE cloud_link_generations
         SET last_origin_seq = ?2, updated_at = ?3
         WHERE link_id = ?1 AND state = 'ACTIVE' AND last_origin_seq = ?4",
        params![
            config.link_id,
            sqlite_i64(origin_seq, "origin sequence")?,
            enqueued_at,
            sqlite_i64(generation.last_origin_seq, "prior origin sequence")?,
        ],
    )?;
    if updated != 1 {
        bail!("CLOUD_LINK_CHANGED: link generation changed during command enqueue");
    }
    Ok(CloudEnqueueOutcome {
        link_id: config.link_id.clone(),
        tenant_id,
        project_id: config.project_id.clone(),
        envelope,
        enqueued_at,
    })
}

/// Deliver commands already committed to the durable outbox. This function
/// never derives or enqueues commands from local history.
pub async fn flush_outbox(
    store: &Store,
    cwd: &Path,
    options: DeliveryOptions,
) -> Result<CloudDeliveryOutcome> {
    flush_outbox_with_secret_store(store, cwd, options, &OsKeyringSecretStore).await
}

pub async fn flush_outbox_with_secret_store(
    store: &Store,
    cwd: &Path,
    options: DeliveryOptions,
    secrets: &dyn CloudSecretStore,
) -> Result<CloudDeliveryOutcome> {
    let path = config_path(cwd)?;
    flush_outbox_at(store, &path, options, secrets).await
}

async fn flush_outbox_at(
    store: &Store,
    path: &Path,
    options: DeliveryOptions,
    secrets: &dyn CloudSecretStore,
) -> Result<CloudDeliveryOutcome> {
    flush_outbox_at_with_deadline(store, path, options, secrets, None).await
}

async fn flush_outbox_at_with_deadline(
    store: &Store,
    path: &Path,
    options: DeliveryOptions,
    secrets: &dyn CloudSecretStore,
    deadline: Option<tokio::time::Instant>,
) -> Result<CloudDeliveryOutcome> {
    if !(1..=1_000).contains(&options.max_commands) {
        bail!("INVALID_INPUT: --max-commands must be between 1 and 1000");
    }
    if !(1..=120).contains(&options.timeout_seconds) {
        bail!("INVALID_INPUT: --timeout-seconds must be between 1 and 120");
    }
    let config = load_config_optional_at(path)?
        .ok_or_else(|| anyhow::anyhow!("NOT_LINKED: run `foremerge cloud link` first"))?;
    let client = CloudHttp::new(store, path, &config, secrets, options.timeout_seconds)?;
    let url = project_endpoint(&config.base_url, &config.project_id, &["commands"])?;
    let mut outcome = CloudDeliveryOutcome {
        http_attempts: 0,
        acknowledged_commands: 0,
        recovered_receipts: 0,
        replayed_receipts: 0,
        complete: false,
        next_attempt_at: None,
    };
    let mut retrying_command = None::<String>;
    let mut consecutive_attempts = 0_usize;

    while outcome.acknowledged_commands < options.max_commands {
        match claim_next_outbox(store, &config)? {
            OutboxClaim::None => break,
            OutboxClaim::RecoveredReceipt { replayed } => {
                outcome.acknowledged_commands += 1;
                outcome.recovered_receipts += 1;
                outcome.replayed_receipts += usize::from(replayed);
                retrying_command = None;
                consecutive_attempts = 0;
            }
            OutboxClaim::Blocked { command_id, code } => {
                bail!(
                    "CLOUD_OUTBOX_BLOCKED: command {command_id} cannot advance its origin sequence ({code}); inspect `foremerge cloud status`"
                );
            }
            OutboxClaim::Claimed(claimed) => {
                if retrying_command.as_deref() == Some(&claimed.envelope.command_id) {
                    consecutive_attempts += 1;
                } else {
                    retrying_command = Some(claimed.envelope.command_id.clone());
                    consecutive_attempts = 1;
                }
                outcome.http_attempts += 1;
                let post_result = if let Some(deadline) = deadline {
                    match tokio::time::timeout_at(
                        deadline,
                        client.post_command(
                            url.clone(),
                            &claimed.envelope_json,
                            MAX_COMMAND_RECEIPT_BYTES,
                        ),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => {
                            release_outbox_after_automatic_deadline(
                                store,
                                &claimed.envelope.command_id,
                                claimed.attempt_count,
                            )?;
                            return Err(automatic_mutation_deadline_error(
                                &claimed.envelope.command_id,
                            ));
                        }
                    }
                } else {
                    client
                        .post_command(
                            url.clone(),
                            &claimed.envelope_json,
                            MAX_COMMAND_RECEIPT_BYTES,
                        )
                        .await
                };
                match post_result {
                    Ok(receipt) => {
                        if let Err(error) = validate_receipt(&receipt, &claimed.envelope, &config) {
                            let failure = CommandPostError::new(
                                "CLOUD_RECEIPT_MISMATCH",
                                "cloud returned a receipt that does not match the immutable command",
                                false,
                            );
                            mark_outbox_failed(
                                store,
                                &claimed.envelope.command_id,
                                &failure,
                                claimed.attempt_count,
                            )?;
                            return Err(error);
                        }
                        let replayed = receipt.replayed;
                        persist_command_receipt(store, &config, &claimed.envelope, &receipt)?;
                        outcome.acknowledged_commands += 1;
                        outcome.replayed_receipts += usize::from(replayed);
                        retrying_command = None;
                        consecutive_attempts = 0;
                    }
                    Err(failure) => {
                        if failure.retryable {
                            let delay = retry_delay_for_failure(
                                &failure,
                                usize::try_from(claimed.attempt_count.saturating_sub(1))
                                    .unwrap_or(usize::MAX),
                            );
                            schedule_outbox_retry(
                                store,
                                &claimed.envelope.command_id,
                                &failure,
                                delay,
                                claimed.attempt_count,
                            )?;
                            if consecutive_attempts < MAX_HTTP_ATTEMPTS {
                                if let Some(deadline) = deadline {
                                    tokio::select! {
                                        biased;
                                        _ = tokio::time::sleep_until(deadline) => {
                                            release_outbox_after_automatic_deadline(
                                                store,
                                                &claimed.envelope.command_id,
                                                claimed.attempt_count,
                                            )?;
                                            return Err(automatic_mutation_deadline_error(
                                                &claimed.envelope.command_id,
                                            ));
                                        }
                                        _ = tokio::time::sleep(delay) => {}
                                    }
                                } else {
                                    tokio::time::sleep(delay).await;
                                }
                                continue;
                            }
                            bail!(
                                "{}: command {} remains durably queued after {} bounded attempts; retry after its next_attempt_at",
                                failure.code,
                                claimed.envelope.command_id,
                                consecutive_attempts
                            );
                        }
                        mark_outbox_failed(
                            store,
                            &claimed.envelope.command_id,
                            &failure,
                            claimed.attempt_count,
                        )?;
                        return Err(failure.into());
                    }
                }
            }
        }
    }

    let (remaining, next_attempt_at) = outbox_queue_summary(store, &config)?;
    outcome.complete = remaining == 0;
    outcome.next_attempt_at = next_attempt_at;
    Ok(outcome)
}

/// Complete the publish-through barrier for one attempted mutation.
///
/// Standalone calls retain their exact pre-cloud JSON shape. A linked call
/// receives an added `cloud` object only after an immutable matching receipt
/// exists. Failure is deliberately an error even though the local attempt and
/// outbox command remain durable: callers must not mistake it for canonical
/// cloud success.
pub(crate) async fn complete_mutation_attempt<T: Serialize>(
    store: &Store,
    attempt: CloudMutationAttempt<T>,
    local_reference: &str,
) -> Result<Value> {
    let mut value = serde_json::to_value(&attempt.local)?;
    let Some(enqueued) = attempt.enqueued else {
        return Ok(value);
    };
    let delivery = await_mutation_delivery(store, &enqueued)
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "CLOUD_MUTATION_DEGRADED: local attempted mutation {local_reference} and command {} are durable, but no canonical cloud acknowledgement is available ({error:#}); retry with `foremerge cloud flush` and inspect `foremerge cloud status`",
                enqueued.envelope.command_id
            )
        })?;
    let object = value.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!("INTERNAL_ERROR: mutation outcome must serialize as a JSON object")
    })?;
    object.insert("cloud".to_string(), serde_json::to_value(delivery)?);
    Ok(value)
}

/// Complete a mutation that may have stayed standalone or been routed to the
/// canonical linked lifecycle.
///
/// A linked receipt proves the coordinator accepted the exact command. It is
/// not itself projection input, so the local state remains explicitly pending
/// until a signed/hash-verified sync applies the resulting canonical event.
pub(crate) async fn complete_routed_mutation<T: Serialize>(
    store: &Store,
    attempt: RoutedMutationAttempt<T>,
) -> Result<Value> {
    match attempt {
        RoutedMutationAttempt::Local(local) => Ok(serde_json::to_value(local)?),
        RoutedMutationAttempt::Cloud {
            enqueued,
            local_reference,
        } => {
            let delivery = await_mutation_delivery(store, &enqueued)
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "CLOUD_MUTATION_DEGRADED: attempted mutation {local_reference} and command {} are durable, but no canonical cloud acknowledgement is available ({error:#}); retry with `foremerge cloud flush` and inspect `foremerge cloud status`",
                        enqueued.envelope.command_id
                    )
                })?;
            Ok(serde_json::to_value(CloudAuthoritativeMutationOutcome {
                local_projection_state: "AWAITING_VERIFIED_SYNC".to_string(),
                cloud: delivery,
            })?)
        }
    }
}

async fn await_mutation_delivery(
    store: &Store,
    enqueued: &CloudEnqueueOutcome,
) -> Result<CloudMutationDelivery> {
    let deadline = tokio::time::Instant::now() + AUTOMATIC_MUTATION_DELIVERY_TIMEOUT;
    let path = bound_config_path(store)?;
    let config = load_config_optional_at(&path)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link disappeared after command commit")
    })?;
    if config.link_id != enqueued.link_id
        || config.origin_id != enqueued.envelope.origin_id
        || enqueued.tenant_id.is_empty()
    {
        bail!("CLOUD_LINK_CHANGED: committed command no longer matches the active cloud link");
    }

    if let Some(receipt) = load_mutation_receipt(store, &config, enqueued)? {
        return mutation_delivery(enqueued, receipt);
    }

    flush_outbox_at_with_deadline(
        store,
        &path,
        DeliveryOptions {
            max_commands: 1_000,
            timeout_seconds: 15,
        },
        &OsKeyringSecretStore,
        Some(deadline),
    )
    .await?;

    let receipt = load_mutation_receipt(store, &config, enqueued)?.ok_or_else(|| {
        anyhow::anyhow!(
            "CLOUD_ACK_UNAVAILABLE: command {} remains queued behind an earlier command or retry deadline",
            enqueued.envelope.command_id
        )
    })?;
    mutation_delivery(enqueued, receipt)
}

fn bound_config_path(store: &Store) -> Result<PathBuf> {
    let conn = store.lock()?;
    let common_dir: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'repository_common_dir'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let common_dir = common_dir.ok_or_else(|| {
        anyhow::anyhow!(
            "CLOUD_REPOSITORY_UNBOUND: cloud delivery requires a repository-bound coordination store"
        )
    })?;
    Ok(PathBuf::from(common_dir)
        .join("foremerge")
        .join("cloud.json"))
}

fn load_mutation_receipt(
    store: &Store,
    config: &CloudLinkConfig,
    enqueued: &CloudEnqueueOutcome,
) -> Result<Option<CommandReceipt>> {
    let conn = store.lock()?;
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT o.state, r.receipt_json
             FROM cloud_outbox o
             JOIN cloud_command_receipts r ON r.command_id = o.command_id
             WHERE o.command_id = ?1 AND o.link_id = ?2 AND o.tenant_id = ?3
               AND o.project_id = ?4 AND o.origin_id = ?5",
            params![
                enqueued.envelope.command_id,
                enqueued.link_id,
                enqueued.tenant_id,
                config.project_id,
                config.origin_id
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((state, receipt_json)) = row else {
        return Ok(None);
    };
    if state != "ACKNOWLEDGED" {
        bail!(
            "CORRUPT_STORE: command {} has a receipt without acknowledged outbox state",
            enqueued.envelope.command_id
        );
    }
    let receipt: CommandReceipt = serde_json::from_str(&receipt_json).with_context(|| {
        format!(
            "CORRUPT_STORE: parse immutable receipt for cloud command {}",
            enqueued.envelope.command_id
        )
    })?;
    validate_receipt(&receipt, &enqueued.envelope, config)?;
    Ok(Some(receipt))
}

fn mutation_delivery(
    enqueued: &CloudEnqueueOutcome,
    receipt: CommandReceipt,
) -> Result<CloudMutationDelivery> {
    Ok(CloudMutationDelivery {
        delivery_state: "ACKNOWLEDGED".to_string(),
        canonical: true,
        link_id: enqueued.link_id.clone(),
        tenant_id: enqueued.tenant_id.clone(),
        command_id: enqueued.envelope.command_id.clone(),
        origin_id: enqueued.envelope.origin_id.clone(),
        origin_seq: enqueued.envelope.origin_seq,
        project_id: receipt.project_id,
        project_version: receipt.project_version,
        first_event_seq: receipt.first_event_seq,
        last_event_seq: receipt.last_event_seq,
        replayed: receipt.replayed,
        result: receipt.result,
    })
}

/// Server-compatible command body hash: SHA-256 over sorted-key canonical JSON
/// of the tagged `command` value, not of the surrounding envelope.
pub fn command_body_hash(command: &Command) -> Result<String> {
    let value = serde_json::to_value(command)?;
    Ok(format!(
        "sha256:{:x}",
        Sha256::digest(canonical_json_bytes(&value)?)
    ))
}

fn claim_next_outbox(store: &Store, config: &CloudLinkConfig) -> Result<OutboxClaim> {
    let now = Utc::now();
    let now_text = now.to_rfc3339_opts(SecondsFormat::Micros, true);
    let lease_expires_at = (now + ChronoDuration::seconds(OUTBOX_LEASE_SECONDS))
        .to_rfc3339_opts(SecondsFormat::Micros, true);
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let generation = load_link_generation_conn(&tx, &config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    validate_active_link_generation(&generation, config)?;
    if generation.sequence_status != "READY" {
        let abandoned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_origin_abandonments WHERE link_id = ?1)",
            [&config.link_id],
            |row| row.get(0),
        )?;
        if abandoned {
            bail!(
                "CLOUD_ORIGIN_ABANDONED: this origin was retired; no failed or later command will be delivered"
            );
        }
        bail!(
            "CLOUD_LEGACY_OUTBOX_QUARANTINED: this link's origin sequence is ambiguous; relink with a new --origin before delivering commands"
        );
    }
    let tenant_id = generation.tenant_id.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "CLOUD_TENANT_UNBOUND: run `foremerge cloud sync` successfully before delivering commands"
        )
    })?;

    let acknowledged_without_receipt: Option<String> = tx
        .query_row(
            "SELECT o.command_id FROM cloud_outbox o
             WHERE o.link_id = ?1 AND o.tenant_id = ?2 AND o.project_id = ?3
               AND o.origin_id = ?4 AND o.state = 'ACKNOWLEDGED'
               AND NOT EXISTS(
                 SELECT 1 FROM cloud_command_receipts r WHERE r.command_id = o.command_id
               )
             ORDER BY o.origin_seq LIMIT 1",
            params![
                config.link_id,
                tenant_id,
                config.project_id,
                config.origin_id
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(command_id) = acknowledged_without_receipt {
        bail!("CORRUPT_STORE: acknowledged cloud command {command_id} has no immutable receipt");
    }

    let row = tx
        .query_row(
            "SELECT command_id, link_id, tenant_id, project_id, origin_id, origin_seq,
                    schema_version, body_hash, expected_project_version, envelope_hash,
                    envelope_json, state, attempt_count, lease_expires_at, next_attempt_at,
                    last_error_code
             FROM cloud_outbox
             WHERE link_id = ?1 AND tenant_id = ?2 AND project_id = ?3
               AND origin_id = ?4 AND state <> 'ACKNOWLEDGED'
             ORDER BY origin_seq LIMIT 1",
            params![
                config.link_id,
                tenant_id,
                config.project_id,
                config.origin_id
            ],
            |row| {
                Ok(StoredOutboxRow {
                    command_id: row.get(0)?,
                    link_id: row.get(1)?,
                    tenant_id: row.get(2)?,
                    project_id: row.get(3)?,
                    origin_id: row.get(4)?,
                    origin_seq: row.get(5)?,
                    schema_version: row.get(6)?,
                    body_hash: row.get(7)?,
                    expected_project_version: row.get(8)?,
                    envelope_hash: row.get(9)?,
                    envelope_json: row.get(10)?,
                    state: row.get(11)?,
                    attempt_count: row.get(12)?,
                    lease_expires_at: row.get(13)?,
                    next_attempt_at: row.get(14)?,
                    last_error_code: row.get(15)?,
                })
            },
        )
        .optional()?;
    let Some(row) = row else {
        tx.commit()?;
        return Ok(OutboxClaim::None);
    };

    let envelope = match validate_outbox_row(&row, config, &generation) {
        Ok(envelope) => envelope,
        Err(error) => {
            let code = error_code(&error);
            let failure = CommandPostError::new(
                &code,
                format!("durable outbox validation failed: {error:#}"),
                false,
            );
            fail_outbox_tx(
                &tx,
                &row.command_id,
                &failure,
                u64::try_from(row.attempt_count)
                    .context("CORRUPT_STORE: cloud outbox attempt count is negative")?,
                &now_text,
            )?;
            tx.commit()?;
            return Ok(OutboxClaim::Blocked {
                command_id: row.command_id,
                code,
            });
        }
    };

    let receipt_json: Option<String> = tx
        .query_row(
            "SELECT receipt_json FROM cloud_command_receipts WHERE command_id = ?1",
            [&row.command_id],
            |receipt| receipt.get(0),
        )
        .optional()?;
    if let Some(receipt_json) = receipt_json {
        let receipt: CommandReceipt = serde_json::from_str(&receipt_json).with_context(|| {
            format!(
                "CORRUPT_STORE: parse immutable receipt for cloud command {}",
                row.command_id
            )
        })?;
        validate_receipt(&receipt, &envelope, config)?;
        tx.execute(
            "UPDATE cloud_outbox
             SET state = 'ACKNOWLEDGED', lease_expires_at = NULL, next_attempt_at = NULL,
                 last_error_code = NULL, updated_at = ?2
             WHERE command_id = ?1",
            params![row.command_id, now_text],
        )?;
        tx.commit()?;
        return Ok(OutboxClaim::RecoveredReceipt {
            replayed: receipt.replayed,
        });
    }

    if row.state == "FAILED" {
        let code = row
            .last_error_code
            .filter(|code| valid_error_code(code))
            .unwrap_or_else(|| "CLOUD_COMMAND_FAILED".to_string());
        if !retryable_on_explicit_flush(&code) {
            tx.commit()?;
            return Ok(OutboxClaim::Blocked {
                command_id: row.command_id,
                code,
            });
        }
    }
    if row.state == "PENDING"
        && timestamp_is_future(row.next_attempt_at.as_deref(), &now, "next_attempt_at")?
    {
        tx.commit()?;
        return Ok(OutboxClaim::None);
    }
    if row.state == "IN_FLIGHT"
        && timestamp_is_future(row.lease_expires_at.as_deref(), &now, "lease_expires_at")?
    {
        tx.commit()?;
        return Ok(OutboxClaim::None);
    }
    if !matches!(row.state.as_str(), "PENDING" | "IN_FLIGHT" | "FAILED") {
        bail!(
            "CORRUPT_STORE: cloud command {} has unknown outbox state {}",
            row.command_id,
            row.state
        );
    }

    let attempt_count = u64::try_from(row.attempt_count)
        .context("CORRUPT_STORE: cloud outbox attempt count is negative")?
        .checked_add(1)
        .context("RESOURCE_LIMIT: cloud outbox attempt count overflow")?;
    let updated = tx.execute(
        "UPDATE cloud_outbox
         SET state = 'IN_FLIGHT', attempt_count = ?2, last_attempt_at = ?3,
             in_flight_at = ?3, lease_expires_at = ?4, next_attempt_at = NULL,
             updated_at = ?3
         WHERE command_id = ?1",
        params![
            row.command_id,
            sqlite_i64(attempt_count, "outbox attempt count")?,
            now_text,
            lease_expires_at
        ],
    )?;
    if updated != 1 {
        bail!(
            "CORRUPT_STORE: cloud command {} disappeared while claiming its durable lease",
            row.command_id
        );
    }
    tx.commit()?;
    Ok(OutboxClaim::Claimed(Box::new(ClaimedCommand {
        envelope,
        envelope_json: row.envelope_json,
        attempt_count,
    })))
}

fn validate_outbox_row(
    row: &StoredOutboxRow,
    config: &CloudLinkConfig,
    generation: &LinkGeneration,
) -> Result<CommandEnvelope> {
    if row.envelope_json.len() > MAX_COMMAND_ENVELOPE_BYTES {
        bail!("RESOURCE_LIMIT: cloud command envelope exceeds 256 KiB");
    }
    let envelope: CommandEnvelope =
        serde_json::from_str(&row.envelope_json).with_context(|| {
            format!(
                "CLOUD_OUTBOX_ENVELOPE_MISMATCH: parse envelope for command {}",
                row.command_id
            )
        })?;
    validate_wire_identifier(&row.command_id, "outbox command_id")?;
    validate_wire_identifier(&row.link_id, "outbox link_id")?;
    validate_wire_identifier(&row.tenant_id, "outbox tenant_id")?;
    validate_wire_identifier(&row.project_id, "outbox project_id")?;
    validate_wire_identifier(&row.origin_id, "outbox origin_id")?;
    validate_wire_identifier(&envelope.command_id, "envelope command_id")?;
    validate_wire_identifier(&envelope.origin_id, "envelope origin_id")?;
    let row_origin_seq = u64::try_from(row.origin_seq)
        .context("CLOUD_OUTBOX_ENVELOPE_MISMATCH: origin_seq is not positive")?;
    let row_schema_version = u32::try_from(row.schema_version)
        .context("CLOUD_OUTBOX_ENVELOPE_MISMATCH: schema_version is outside u32")?;
    let row_expected_project_version = row
        .expected_project_version
        .map(|value| {
            u64::try_from(value)
                .context("CLOUD_OUTBOX_ENVELOPE_MISMATCH: expected_project_version is negative")
        })
        .transpose()?;
    if row.command_id != envelope.command_id
        || row.link_id != config.link_id
        || row.link_id != generation.link_id
        || generation.tenant_id.as_deref() != Some(row.tenant_id.as_str())
        || row.project_id != config.project_id
        || row.project_id != generation.project_id
        || row.origin_id != config.origin_id
        || row.origin_id != generation.origin_id
        || row.origin_id != envelope.origin_id
        || row_origin_seq != envelope.origin_seq
        || row_schema_version != envelope.schema_version
        || envelope.expected_project_version != row_expected_project_version
    {
        bail!("CLOUD_OUTBOX_ENVELOPE_MISMATCH: durable columns do not match the command envelope");
    }
    if envelope.schema_version != SCHEMA_VERSION {
        bail!(
            "UNSUPPORTED_SCHEMA: command schema {} is unsupported; expected {}",
            envelope.schema_version,
            SCHEMA_VERSION
        );
    }
    let computed = command_body_hash(&envelope.command)?;
    if row.body_hash != envelope.body_hash || envelope.body_hash != computed {
        bail!(
            "CLOUD_OUTBOX_BODY_HASH_MISMATCH: durable command body hash does not match its canonical command"
        );
    }
    let computed_envelope_hash =
        format!("sha256:{:x}", Sha256::digest(row.envelope_json.as_bytes()));
    if row.envelope_hash != computed_envelope_hash {
        bail!(
            "CLOUD_OUTBOX_ENVELOPE_HASH_MISMATCH: durable envelope bytes do not match their immutable hash"
        );
    }
    Ok(envelope)
}

fn validate_receipt(
    receipt: &CommandReceipt,
    envelope: &CommandEnvelope,
    config: &CloudLinkConfig,
) -> Result<()> {
    if receipt.command_id != envelope.command_id || receipt.project_id != config.project_id {
        bail!(
            "CLOUD_RECEIPT_MISMATCH: command receipt does not match the submitted command and project"
        );
    }
    if let Some(expected_version) = envelope.expected_project_version {
        let next_version = expected_version
            .checked_add(1)
            .context("CLOUD_RECEIPT_MISMATCH: expected project version cannot advance")?;
        if receipt.project_version != next_version {
            bail!(
                "CLOUD_RECEIPT_MISMATCH: receipt project version {} does not follow expected version {}",
                receipt.project_version,
                expected_version
            );
        }
    }
    if receipt.first_event_seq.is_some() != receipt.last_event_seq.is_some()
        || receipt
            .first_event_seq
            .zip(receipt.last_event_seq)
            .is_some_and(|(first, last)| first > last)
    {
        bail!("CLOUD_RECEIPT_MISMATCH: command receipt event range is invalid");
    }
    Ok(())
}

fn persist_command_receipt(
    store: &Store,
    config: &CloudLinkConfig,
    envelope: &CommandEnvelope,
    receipt: &CommandReceipt,
) -> Result<()> {
    let received_at = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let receipt_json = serde_json::to_string(receipt)?;
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let generation = load_link_generation_conn(&tx, &config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    validate_active_link_generation(&generation, config)?;
    if generation.sequence_status != "READY" {
        let abandoned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_origin_abandonments WHERE link_id = ?1)",
            [&config.link_id],
            |row| row.get(0),
        )?;
        if abandoned {
            bail!("CLOUD_ORIGIN_ABANDONED: a late response cannot acknowledge a retired origin");
        }
        bail!("CLOUD_LEGACY_OUTBOX_QUARANTINED: a quarantined origin cannot accept a receipt");
    }
    if generation.tenant_id.is_none() {
        bail!("CLOUD_TENANT_UNBOUND: cloud link lost its verified tenant binding");
    }
    let outbox_link_id: String = tx.query_row(
        "SELECT link_id FROM cloud_outbox WHERE command_id = ?1",
        [&envelope.command_id],
        |row| row.get(0),
    )?;
    if outbox_link_id != config.link_id {
        bail!("CLOUD_LINK_CHANGED: command receipt belongs to a different link generation");
    }
    let existing: Option<String> = tx
        .query_row(
            "SELECT receipt_json FROM cloud_command_receipts WHERE command_id = ?1",
            [&envelope.command_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        let existing: CommandReceipt = serde_json::from_str(&existing).with_context(|| {
            format!(
                "CORRUPT_STORE: parse immutable receipt for cloud command {}",
                envelope.command_id
            )
        })?;
        if !receipts_equivalent(&existing, receipt) {
            bail!(
                "CLOUD_RECEIPT_MISMATCH: cloud returned different receipts for command {}",
                envelope.command_id
            );
        }
    } else {
        tx.execute(
            "INSERT INTO cloud_command_receipts(
               command_id, project_id, project_version, first_event_seq, last_event_seq,
               replayed, receipt_json, received_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                receipt.command_id,
                receipt.project_id,
                sqlite_i64(receipt.project_version, "receipt project version")?,
                receipt
                    .first_event_seq
                    .map(|value| sqlite_i64(value, "receipt first event sequence"))
                    .transpose()?,
                receipt
                    .last_event_seq
                    .map(|value| sqlite_i64(value, "receipt last event sequence"))
                    .transpose()?,
                receipt.replayed,
                receipt_json,
                received_at,
            ],
        )?;
    }
    let updated = tx.execute(
        "UPDATE cloud_outbox
         SET state = 'ACKNOWLEDGED', lease_expires_at = NULL, next_attempt_at = NULL,
             last_error_code = NULL, updated_at = ?2
         WHERE command_id = ?1",
        params![envelope.command_id, received_at],
    )?;
    if updated != 1 {
        bail!(
            "CORRUPT_STORE: cloud command {} disappeared while persisting its receipt",
            envelope.command_id
        );
    }
    tx.execute(
        "UPDATE cloud_link_generations
         SET observed_project_version = CASE
               WHEN observed_project_version IS NULL OR observed_project_version < ?2 THEN ?2
               ELSE observed_project_version
             END,
             updated_at = ?3
         WHERE link_id = ?1 AND state = 'ACTIVE'",
        params![
            config.link_id,
            sqlite_i64(receipt.project_version, "receipt project version")?,
            received_at
        ],
    )?;
    tx.commit()?;
    Ok(())
}

fn receipts_equivalent(left: &CommandReceipt, right: &CommandReceipt) -> bool {
    left.command_id == right.command_id
        && left.project_id == right.project_id
        && left.project_version == right.project_version
        && left.first_event_seq == right.first_event_seq
        && left.last_event_seq == right.last_event_seq
        && left.result == right.result
}

fn schedule_outbox_retry(
    store: &Store,
    command_id: &str,
    failure: &CommandPostError,
    delay: Duration,
    expected_attempt_count: u64,
) -> Result<()> {
    let now = Utc::now();
    let next_attempt_at =
        (now + ChronoDuration::from_std(delay)?).to_rfc3339_opts(SecondsFormat::Micros, true);
    let now = now.to_rfc3339_opts(SecondsFormat::Micros, true);
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    record_command_failure_tx(&tx, command_id, expected_attempt_count, failure, &now)?;
    let updated = tx.execute(
        "UPDATE cloud_outbox
         SET state = 'PENDING', lease_expires_at = NULL, next_attempt_at = ?2,
             last_error_code = ?3, updated_at = ?4
         WHERE command_id = ?1 AND state = 'IN_FLIGHT' AND attempt_count = ?5",
        params![
            command_id,
            next_attempt_at,
            failure.code,
            now,
            sqlite_i64(expected_attempt_count, "outbox attempt count")?
        ],
    )?;
    if updated != 1 {
        bail!(
            "CLOUD_OUTBOX_LEASE_LOST: command {command_id} was reclaimed while an older delivery attempt was still running"
        );
    }
    tx.commit()?;
    Ok(())
}

fn release_outbox_after_automatic_deadline(
    store: &Store,
    command_id: &str,
    expected_attempt_count: u64,
) -> Result<()> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let failure = CommandPostError::new(
        "CLOUD_MUTATION_DEADLINE",
        "automatic cloud receipt barrier exceeded its two-second wall-clock budget",
        true,
    );
    record_command_failure_tx(&tx, command_id, expected_attempt_count, &failure, &now)?;
    tx.execute(
        "UPDATE cloud_outbox
         SET state = 'PENDING', in_flight_at = NULL, lease_expires_at = NULL,
             next_attempt_at = NULL, last_error_code = 'CLOUD_MUTATION_DEADLINE',
             updated_at = ?2
         WHERE command_id = ?1 AND state IN ('PENDING', 'IN_FLIGHT')
           AND attempt_count = ?3",
        params![
            command_id,
            now,
            sqlite_i64(expected_attempt_count, "outbox attempt count")?
        ],
    )?;
    tx.commit()?;
    Ok(())
}

fn automatic_mutation_deadline_error(command_id: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "CLOUD_MUTATION_DEADLINE: automatic cloud receipt barrier for command {command_id} exceeded its two-second wall-clock budget; the immutable command remains durably queued for `foremerge cloud flush`"
    )
}

fn mark_outbox_failed(
    store: &Store,
    command_id: &str,
    failure: &CommandPostError,
    expected_attempt_count: u64,
) -> Result<()> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    record_command_failure_tx(&tx, command_id, expected_attempt_count, failure, &now)?;
    let updated = tx.execute(
        "UPDATE cloud_outbox
         SET state = 'FAILED', lease_expires_at = NULL, next_attempt_at = NULL,
             last_error_code = ?2, updated_at = ?3
         WHERE command_id = ?1 AND state = 'IN_FLIGHT' AND attempt_count = ?4",
        params![
            command_id,
            failure.code,
            now,
            sqlite_i64(expected_attempt_count, "outbox attempt count")?
        ],
    )?;
    if updated != 1 {
        bail!(
            "CLOUD_OUTBOX_LEASE_LOST: command {command_id} was reclaimed while an older delivery attempt was still running"
        );
    }
    tx.commit()?;
    Ok(())
}

fn fail_outbox_tx(
    conn: &rusqlite::Connection,
    command_id: &str,
    failure: &CommandPostError,
    attempt_count: u64,
    now: &str,
) -> Result<()> {
    record_command_failure_tx(conn, command_id, attempt_count, failure, now)?;
    conn.execute(
        "UPDATE cloud_outbox
         SET state = 'FAILED', lease_expires_at = NULL, next_attempt_at = NULL,
             last_error_code = ?2, updated_at = ?3
         WHERE command_id = ?1",
        params![command_id, failure.code, now],
    )?;
    Ok(())
}

fn record_command_failure_tx(
    conn: &rusqlite::Connection,
    command_id: &str,
    attempt_count: u64,
    failure: &CommandPostError,
    occurred_at: &str,
) -> Result<()> {
    let error_code = if valid_error_code(&failure.code) {
        failure.code.as_str()
    } else {
        "CLOUD_API_ERROR"
    };
    let message = bounded_text(&failure.message, MAX_COMMAND_ERROR_MESSAGE_BYTES);
    let details_json = failure
        .details
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?
        .filter(|value| value.len() <= MAX_COMMAND_ERROR_DETAILS_BYTES);
    let retry_after = failure.retry_after.as_deref().and_then(bounded_retry_after);
    conn.execute(
        "INSERT INTO cloud_command_failures(
           failure_id, command_id, attempt_count, error_code, http_status, retryable,
           message, details_json, retry_after, occurred_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            format!("cmdf_{}", Uuid::new_v4().simple()),
            command_id,
            sqlite_i64(attempt_count, "outbox failure attempt count")?,
            error_code,
            failure.http_status.map(i64::from),
            failure.retryable,
            message,
            details_json,
            retry_after,
            occurred_at,
        ],
    )?;
    Ok(())
}

fn timestamp_is_future(value: Option<&str>, now: &DateTime<Utc>, label: &str) -> Result<bool> {
    let Some(value) = value else {
        return Ok(false);
    };
    let parsed = DateTime::parse_from_rfc3339(value)
        .with_context(|| format!("CORRUPT_STORE: cloud outbox {label} is not RFC3339"))?;
    Ok(parsed.with_timezone(&Utc) > *now)
}

fn outbox_queue_summary(store: &Store, config: &CloudLinkConfig) -> Result<(u64, Option<String>)> {
    let conn = store.lock()?;
    let remaining: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cloud_outbox
         WHERE link_id = ?1 AND state <> 'ACKNOWLEDGED'",
        [&config.link_id],
        |row| row.get(0),
    )?;
    let next_attempt_at = conn.query_row(
        "SELECT MIN(CASE
           WHEN state = 'PENDING' THEN next_attempt_at
           WHEN state = 'IN_FLIGHT' THEN lease_expires_at
         END) FROM cloud_outbox
         WHERE link_id = ?1",
        [&config.link_id],
        |row| row.get(0),
    )?;
    Ok((
        sqlite_u64(remaining, "outbox remaining count")?,
        next_attempt_at,
    ))
}

fn validate_wire_identifier(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        bail!(
            "CLOUD_OUTBOX_ENVELOPE_MISMATCH: {label} must satisfy the coordinator identifier contract"
        );
    }
    Ok(())
}

/// Client-side minimal-data enforcement. This runs before hashing or outbox
/// persistence; the hosted coordinator repeats similar checks, but is not the
/// trust boundary for data leaving the local repository.
fn validate_cloud_command_payload(value: &Value) -> Result<()> {
    let allows_resolution_rationale = matches!(
        value.get("type").and_then(Value::as_str),
        Some("approve_conflict_resolution" | "resolve_conflict")
    );
    validate_cloud_command_payload_inner(value, allows_resolution_rationale)
}

fn validate_cloud_command_payload_inner(
    value: &Value,
    allows_resolution_rationale: bool,
) -> Result<()> {
    const FORBIDDEN_KEYS: &[&str] = &[
        "source",
        "source_code",
        "patch",
        "diff",
        "prompt",
        "reasoning",
        "stdout",
        "stderr",
        "raw_stdout",
        "raw_stderr",
        "secret",
        "secrets",
        "credential",
        "credentials",
        "access_token",
        "private_key",
        "env",
        "environment",
    ];
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                let normalized = key.to_ascii_lowercase();
                let disallowed = FORBIDDEN_KEYS.contains(&normalized.as_str())
                    || normalized == "rationale"
                        && !allows_resolution_rationale
                        && !child.is_null()
                    || normalized == "reason" && !child.is_null()
                    || normalized == "metadata"
                        && !matches!(child, Value::Object(values) if values.is_empty())
                    || normalized == "worktree" && !child.is_null();
                if disallowed {
                    bail!(
                        "DISALLOWED_DATA_CLASS: field '{key}' is excluded from the default cloud command payload"
                    );
                }
                validate_cloud_command_payload_inner(child, allows_resolution_rationale)?;
            }
        }
        Value::Array(values) => {
            for child in values {
                validate_cloud_command_payload_inner(child, allows_resolution_rationale)?;
            }
        }
        Value::String(text) if text.len() > 32_768 => {
            bail!("FIELD_TOO_LARGE: a text field exceeds the 32 KiB cloud limit");
        }
        _ => {}
    }
    Ok(())
}

pub async fn sync(store: &Store, cwd: &Path, options: SyncOptions) -> Result<CloudSyncOutcome> {
    sync_with_secret_store(store, cwd, options, &OsKeyringSecretStore).await
}

pub async fn sync_with_secret_store(
    store: &Store,
    cwd: &Path,
    options: SyncOptions,
    secrets: &dyn CloudSecretStore,
) -> Result<CloudSyncOutcome> {
    if !(1..=1000).contains(&options.page_size) {
        bail!("INVALID_INPUT: --page-size must be between 1 and 1000");
    }
    if !(1..=10_000).contains(&options.max_pages) {
        bail!("INVALID_INPUT: --max-pages must be between 1 and 10000");
    }
    if !(1..=120).contains(&options.timeout_seconds) {
        bail!("INVALID_INPUT: --timeout-seconds must be between 1 and 120");
    }
    let path = config_path(cwd)?;
    let config = load_config_optional_at(&path)?
        .ok_or_else(|| anyhow::anyhow!("NOT_LINKED: run `foremerge cloud link` first"))?;
    validate_current_link(store, &path, &config)?;
    ensure_replication_state(store, &config.project_id)?;
    let client = CloudHttp::new(store, &path, &config, secrets, options.timeout_seconds)?;

    match sync_inner(store, cwd, &path, &config, &client, options, secrets).await {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            let code = error_code(&error);
            if validate_current_link(store, &path, &config).is_ok() {
                let _ = record_sync_error(store, &config.project_id, &code);
            }
            Err(error)
        }
    }
}

async fn sync_inner(
    store: &Store,
    cwd: &Path,
    path: &Path,
    config: &CloudLinkConfig,
    client: &CloudHttp<'_>,
    options: SyncOptions,
    secrets: &dyn CloudSecretStore,
) -> Result<CloudSyncOutcome> {
    let status_url = project_endpoint(&config.base_url, &config.project_id, &["status"])?;
    let remote: SyncStatus = client.get_json(status_url, MAX_STATUS_BYTES).await?;
    validate_remote_status(&remote, &config.project_id)?;
    validate_current_link(store, path, config)?;
    let mut state = load_replication_state(store, &config.project_id)?
        .context("CORRUPT_STORE: cloud replication state disappeared")?;
    validate_remote_against_state(&remote, &state)?;
    bind_link_tenant(store, path, config, &remote)?;
    record_remote_status(store, &remote)?;
    state = load_replication_state(store, &config.project_id)?
        .context("CORRUPT_STORE: cloud replication state disappeared after status update")?;
    if state.cursor > remote.cloud_head {
        bail!(
            "CLOUD_ROLLBACK: local cursor {} is ahead of cloud head {}; unlinking never discards this evidence",
            state.cursor,
            remote.cloud_head
        );
    }

    let mut snapshot_bootstrapped = false;
    if needs_snapshot(&state, &remote) {
        let snapshot_url = project_endpoint(
            &config.base_url,
            &config.project_id,
            &["snapshots", "latest"],
        )?;
        let key_url = well_known_key_url(&config.base_url)?;
        let snapshot: ProjectSnapshot = client.get_json(snapshot_url, MAX_SNAPSHOT_BYTES).await?;
        let key: SnapshotVerificationKey = client.get_json(key_url, MAX_KEY_BYTES).await?;
        validate_current_link(store, path, config)?;
        verify_snapshot(
            &snapshot,
            &key,
            &config.project_id,
            state.tenant_id.as_deref(),
        )?;
        cache_and_apply_snapshot(store, &snapshot, remote.cloud_head)?;
        snapshot_bootstrapped = true;
        state = load_replication_state(store, &config.project_id)?
            .context("CORRUPT_STORE: snapshot bootstrap lost replication state")?;
    } else {
        // A prior process may have committed the immutable cache page and then
        // exited before its projection transaction completed. Replay that
        // durable tail before asking the server for anything newer.
        apply_cached_projection_tail(store, &config.project_id)?;
    }

    let mut pages_fetched = 0_usize;
    let mut events_stored = 0_usize;
    let mut duplicates_ignored = 0_usize;
    let observed_head = remote.cloud_head.max(state.cloud_head.unwrap_or(0));

    while state.cursor < observed_head && pages_fetched < options.max_pages {
        let mut events_url = project_endpoint(&config.base_url, &config.project_id, &["events"])?;
        events_url
            .query_pairs_mut()
            .append_pair("after", &state.cursor.to_string());
        events_url
            .query_pairs_mut()
            .append_pair("limit", &options.page_size.to_string());
        let page: EventPage = client.get_json(events_url, MAX_EVENT_PAGE_BYTES).await?;
        validate_current_link(store, path, config)?;
        validate_event_page_envelope(&page, state.cursor)?;
        let applied = cache_event_page(store, &config.project_id, &page)?;
        apply_cached_projection_tail(store, &config.project_id)?;
        pages_fetched += 1;
        events_stored += applied.events_stored;
        duplicates_ignored += applied.duplicates_ignored;
        if applied.cursor <= state.cursor && state.cursor < observed_head {
            bail!(
                "CLOUD_PROTOCOL_ERROR: event page made no cursor progress from {} while cloud head is {}",
                state.cursor,
                observed_head
            );
        }
        state = load_replication_state(store, &config.project_id)?
            .context("CORRUPT_STORE: event apply lost replication state")?;

        if !page.has_more && state.cursor >= observed_head {
            break;
        }
    }

    if state.cursor == remote.cloud_head
        && !remote.head_hash.is_empty()
        && state.head_hash != remote.head_hash
    {
        bail!("CLOUD_HASH_MISMATCH: pulled event chain does not match the advertised cloud head");
    }

    if remote.cloud_head == 0 && state.cursor == 0 {
        mark_empty_project_coverage(store, &config.project_id)?;
    }
    finish_link_sync(store, path, config, &remote, state.cursor, observed_head)?;
    let final_status = status_with_secret_store(store, cwd, secrets)?;
    Ok(CloudSyncOutcome {
        snapshot_bootstrapped,
        pages_fetched,
        events_stored,
        duplicates_ignored,
        complete: final_status.lag_events == Some(0),
        status: final_status,
    })
}

/// Permanently retire a blocked origin stream while retaining every command,
/// receipt, sequence number, and failure record as local evidence.
///
/// This does not unlink or revoke credentials. The repository stays linked in
/// a quarantined state so the operator can complete `cloud logout` and then
/// `cloud unlink`; no command from this generation can be sent meanwhile.
pub fn abandon_origin(
    store: &Store,
    cwd: &Path,
    request: CloudAbandonOriginRequest,
) -> Result<CloudAbandonOriginOutcome> {
    if !request.acknowledge_local_cloud_divergence {
        bail!(
            "CONFIRMATION_REQUIRED: pass --acknowledge-local-cloud-divergence to retire the entire origin; no failed or later command will be copied or sent"
        );
    }
    validate_wire_identifier(&request.failed_command_id, "failed command id")?;
    let reason = request.reason.trim();
    if reason.is_empty()
        || reason.len() > MAX_ABANDON_REASON_BYTES
        || reason.chars().any(char::is_control)
    {
        bail!(
            "INVALID_INPUT: --reason must contain 1 to {MAX_ABANDON_REASON_BYTES} bytes without control characters"
        );
    }

    let path = config_path(cwd)?;
    let config = load_config_optional_at(&path)?
        .ok_or_else(|| anyhow::anyhow!("NOT_LINKED: no active cloud origin can be abandoned"))?;
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let current = load_config_optional_at(&path)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link was removed during origin abandonment")
    })?;
    if current != config {
        bail!("CLOUD_LINK_CHANGED: cloud link changed during origin abandonment");
    }
    let generation = load_link_generation_conn(&tx, &config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    validate_active_link_generation(&generation, &config)?;
    clear_expired_or_reject_live_refresh_lease(&tx, &config.link_id)?;
    let already_abandoned: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM cloud_origin_abandonments WHERE link_id = ?1)",
        [&config.link_id],
        |row| row.get(0),
    )?;
    if already_abandoned {
        bail!(
            "CLOUD_ORIGIN_ALREADY_ABANDONED: this link generation is already retired; complete `foremerge cloud logout` and `foremerge cloud unlink`"
        );
    }
    if generation.sequence_status != "READY" {
        bail!(
            "CLOUD_ORIGIN_NOT_ABANDONABLE: only a verified READY origin with a durable failed FIFO head can be abandoned"
        );
    }
    let live_outbox_lease: bool = tx.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM cloud_outbox
           WHERE link_id = ?1 AND state = 'IN_FLIGHT'
             AND lease_expires_at IS NOT NULL
             AND julianday(lease_expires_at) > julianday('now')
         )",
        [&config.link_id],
        |row| row.get(0),
    )?;
    if live_outbox_lease {
        bail!(
            "CLOUD_OUTBOX_IN_FLIGHT: wait for the active command delivery lease to finish before abandoning this origin"
        );
    }

    let head: Option<(String, i64, String, Option<String>, i64)> = tx
        .query_row(
            "SELECT outbox.command_id, outbox.origin_seq, outbox.state,
                    outbox.last_error_code,
                    EXISTS(
                      SELECT 1 FROM cloud_command_receipts receipt
                      WHERE receipt.command_id = outbox.command_id
                    )
             FROM cloud_outbox outbox
             WHERE outbox.link_id = ?1
               AND (outbox.state <> 'ACKNOWLEDGED' OR NOT EXISTS(
                 SELECT 1 FROM cloud_command_receipts receipt
                 WHERE receipt.command_id = outbox.command_id
               ))
             ORDER BY outbox.origin_seq LIMIT 1",
            [&config.link_id],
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
    let Some((command_id, origin_seq, state, last_error_code, has_receipt)) = head else {
        bail!("CLOUD_ORIGIN_NOT_BLOCKED: this origin has no unresolved command to abandon");
    };
    if command_id != request.failed_command_id {
        bail!(
            "CLOUD_ABANDON_COMMAND_MISMATCH: the FIFO-blocking command is {command_id}; pass that exact id from `foremerge cloud status`"
        );
    }
    if state != "FAILED" || has_receipt != 0 {
        bail!(
            "CLOUD_ORIGIN_NOT_ABANDONABLE: command {command_id} is not an unacknowledged terminal failure; Foremerge will not skip pending, in-flight, or receipt-bearing commands"
        );
    }
    let failure: Option<(String, Option<i64>, i64)> = tx
        .query_row(
            "SELECT error_code, http_status, retryable
             FROM cloud_command_failures
             WHERE command_id = ?1
             ORDER BY occurred_at DESC, rowid DESC LIMIT 1",
            [&command_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((failure_code, http_status, retryable)) = failure else {
        bail!(
            "CLOUD_FAILURE_DIAGNOSTIC_MISSING: the failed command predates structured failure evidence; repair it explicitly instead of abandoning an ambiguous origin"
        );
    };
    if last_error_code.as_deref() != Some(failure_code.as_str()) {
        bail!("CORRUPT_STORE: outbox failure code does not match its latest immutable diagnostic");
    }
    if retryable != 0 || retryable_on_explicit_flush(&failure_code) {
        bail!(
            "CLOUD_FAILURE_RETRYABLE: command {command_id} is retryable; repair connectivity or credentials and run `foremerge cloud flush`"
        );
    }
    if http_status.is_none() {
        bail!(
            "CLOUD_FAILURE_LOCAL_INVARIANT: command {command_id} has no completed coordinator error response; repair the local invariant instead of abandoning its origin"
        );
    }
    let unresolved: i64 = tx.query_row(
        "SELECT COUNT(*) FROM cloud_outbox outbox
         WHERE outbox.link_id = ?1
           AND (outbox.state <> 'ACKNOWLEDGED' OR NOT EXISTS(
             SELECT 1 FROM cloud_command_receipts receipt
             WHERE receipt.command_id = outbox.command_id
           ))",
        [&config.link_id],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO cloud_origin_abandonments(
           link_id, failed_command_id, failed_origin_seq, failure_code,
           unresolved_count, reason, abandoned_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            config.link_id,
            command_id,
            origin_seq,
            failure_code,
            unresolved,
            reason,
            now,
        ],
    )?;
    let updated = tx.execute(
        "UPDATE cloud_link_generations
         SET sequence_status = 'QUARANTINED', updated_at = ?2
         WHERE link_id = ?1 AND state = 'ACTIVE' AND sequence_status = 'READY'",
        params![config.link_id, now],
    )?;
    if updated != 1 {
        bail!("CLOUD_LINK_CHANGED: link generation changed during origin abandonment");
    }
    tx.commit()?;

    let next_step = if keyring_locator(&config.credential_ref).is_some() {
        "Run `foremerge cloud logout`, then `foremerge cloud unlink`; a future login must use a new connector origin."
    } else {
        "Revoke the host-managed environment credential, then run `foremerge cloud unlink`; a future link must use a new origin."
    };
    Ok(CloudAbandonOriginOutcome {
        abandoned: true,
        link_id: config.link_id,
        project_id: config.project_id,
        origin_id: config.origin_id,
        failed_command_id: command_id,
        failed_origin_seq: sqlite_u64(origin_seq, "abandoned failed origin sequence")?,
        failure_code,
        unresolved_commands_preserved: sqlite_u64(
            unresolved,
            "abandoned unresolved command count",
        )?,
        local_cloud_divergence: true,
        continuity_state: "abandoned".to_string(),
        next_step: next_step.to_string(),
    })
}

pub fn unlink(store: &Store, cwd: &Path) -> Result<CloudUnlinkOutcome> {
    unlink_with_secret_store(store, cwd, &OsKeyringSecretStore)
}

pub fn unlink_with_secret_store(
    store: &Store,
    cwd: &Path,
    secrets: &dyn CloudSecretStore,
) -> Result<CloudUnlinkOutcome> {
    let path = config_path(cwd)?;
    let stored_config = load_stored_config_optional_at(&path)?;
    if let Some(config) = stored_config.as_ref() {
        require_keyring_logout_before_unlink(stored_config_credential_ref(config), secrets)?;
    }
    let unlinked = match stored_config {
        None => false,
        Some(StoredCloudLinkConfig::Legacy(config)) => {
            let mut conn = store.lock()?;
            let tx = Store::immediate_tx(&mut conn)?;
            let current_config = load_stored_config_optional_at(&path)?.ok_or_else(|| {
                anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link was removed during unlink")
            })?;
            if current_config != StoredCloudLinkConfig::Legacy(config.clone()) {
                bail!("CLOUD_LINK_CHANGED: cloud link changed during unlink");
            }
            let active = tx
                .query_row(
                    "SELECT link_id, base_url, tenant_id, connector_id, project_id, origin_id, state,
                            sequence_status, last_origin_seq, observed_project_version, linked_at
                     FROM cloud_link_generations WHERE state = 'ACTIVE'",
                    [],
                    link_generation_from_row,
                )
                .optional()?;
            if let Some(generation) = active.as_ref() {
                if generation.base_url != config.base_url
                    || generation.project_id != config.project_id
                    || generation.origin_id != config.origin_id
                {
                    bail!(
                        "CLOUD_LINK_GENERATION_MISMATCH: legacy link file does not match the active durable generation"
                    );
                }
                let unresolved: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM cloud_outbox outbox
                     WHERE link_id = ?1
                       AND (state <> 'ACKNOWLEDGED' OR NOT EXISTS(
                         SELECT 1 FROM cloud_command_receipts receipt
                         WHERE receipt.command_id = outbox.command_id
                       ))",
                    [&generation.link_id],
                    |row| row.get(0),
                )?;
                let abandoned: bool = tx.query_row(
                    "SELECT EXISTS(
                       SELECT 1 FROM cloud_origin_abandonments WHERE link_id = ?1
                     )",
                    [&generation.link_id],
                    |row| row.get(0),
                )?;
                if unresolved > 0 && !abandoned {
                    bail!(
                        "CLOUD_OUTBOX_UNLINK_BLOCKED: active link generation has {unresolved} unresolved commands; reconcile them before unlinking"
                    );
                }
            }
            if let Some(generation) = active.as_ref() {
                clear_expired_or_reject_live_refresh_lease(&tx, &generation.link_id)?;
            }
            fs::remove_file(&path)
                .with_context(|| format!("remove cloud config {}", path.display()))?;
            if let Some(generation) = active {
                let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
                let updated = tx.execute(
                    "UPDATE cloud_link_generations
                     SET state = 'UNLINKED', updated_at = ?2
                     WHERE link_id = ?1 AND state = 'ACTIVE'",
                    params![generation.link_id, now],
                )?;
                if updated != 1 {
                    bail!("CLOUD_LINK_CHANGED: link generation changed during unlink");
                }
            }
            tx.commit()?;
            true
        }
        Some(StoredCloudLinkConfig::Current(config)) => {
            let mut conn = store.lock()?;
            let tx = Store::immediate_tx(&mut conn)?;
            let current_config = load_config_optional_at(&path)?.ok_or_else(|| {
                anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link was removed during unlink")
            })?;
            if current_config != config {
                bail!("CLOUD_LINK_CHANGED: cloud link changed during unlink");
            }
            let generation = load_link_generation_conn(&tx, &config.link_id)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable"
                )
            })?;
            validate_active_link_generation(&generation, &config)?;
            clear_expired_or_reject_live_refresh_lease(&tx, &config.link_id)?;
            let unresolved: i64 = tx.query_row(
                "SELECT COUNT(*) FROM cloud_outbox outbox
                 WHERE link_id = ?1
                   AND (state <> 'ACKNOWLEDGED' OR NOT EXISTS(
                     SELECT 1 FROM cloud_command_receipts receipt
                     WHERE receipt.command_id = outbox.command_id
                   ))",
                [&config.link_id],
                |row| row.get(0),
            )?;
            let abandoned: bool = tx.query_row(
                "SELECT EXISTS(
                   SELECT 1 FROM cloud_origin_abandonments WHERE link_id = ?1
                 )",
                [&config.link_id],
                |row| row.get(0),
            )?;
            if unresolved > 0 && !abandoned {
                bail!(
                    "CLOUD_OUTBOX_UNLINK_BLOCKED: active link generation has {unresolved} unresolved commands; reconcile them before unlinking"
                );
            }
            fs::remove_file(&path)
                .with_context(|| format!("remove cloud config {}", path.display()))?;
            let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
            let updated = tx.execute(
                "UPDATE cloud_link_generations
                 SET state = 'UNLINKED', updated_at = ?2
                 WHERE link_id = ?1 AND state = 'ACTIVE'",
                params![config.link_id, now],
            )?;
            if updated != 1 {
                bail!("CLOUD_LINK_CHANGED: link generation changed during unlink");
            }
            tx.commit()?;
            true
        }
    };
    let counts = stored_counts(store, None)?;
    Ok(CloudUnlinkOutcome {
        unlinked,
        config_path: path.to_string_lossy().into_owned(),
        preserved_projects: counts.projects,
        preserved_inbound_events: counts.inbound_events,
        preserved_command_receipts: counts.receipts,
        preserved_outbox_rows: counts.outbox_rows,
        preserved_legacy_quarantine_rows: counts.legacy_quarantined_outbox,
        local_state_preserved: true,
    })
}

fn require_keyring_logout_before_unlink(
    credential_ref: &str,
    secrets: &dyn CloudSecretStore,
) -> Result<()> {
    if keyring_locator(credential_ref).is_none() {
        return Ok(());
    }
    match load_stored_credential(credential_ref, secrets) {
        Ok(_) => bail!(
            "CLOUD_LOGOUT_REQUIRED: revoke and remove the keyring-managed connector with `foremerge cloud logout` before unlinking"
        ),
        Err(error) if error_code(&error) == "CLOUD_CREDENTIAL_MISSING" => Ok(()),
        Err(error) => Err(error),
    }
}

/// Compute the server-defined event hash: lowercase bare SHA-256 over
/// sorted-key canonical JSON of every public event field except `event_hash`.
pub fn canonical_event_hash(event: &CanonicalEvent) -> Result<String> {
    #[derive(Serialize)]
    struct EventHashMaterial<'a> {
        tenant_id: &'a str,
        project_id: &'a str,
        seq: u64,
        event_id: &'a str,
        schema_version: u32,
        event_type: &'a str,
        entity_type: &'a str,
        entity_id: &'a str,
        actor_id: &'a Option<String>,
        payload: &'a Value,
        created_at: &'a str,
        prev_hash: &'a str,
    }
    let value = serde_json::to_value(EventHashMaterial {
        tenant_id: &event.tenant_id,
        project_id: &event.project_id,
        seq: event.seq,
        event_id: &event.event_id,
        schema_version: event.schema_version,
        event_type: &event.event_type,
        entity_type: &event.entity_type,
        entity_id: &event.entity_id,
        actor_id: &event.actor_id,
        payload: &event.payload,
        created_at: &event.created_at,
        prev_hash: &event.prev_hash,
    })?;
    Ok(format!(
        "{:x}",
        Sha256::digest(canonical_json_bytes(&value)?)
    ))
}

/// Canonical bytes signed by snapshot producers. The payload includes every
/// snapshot field except `payload_hash` and `signature`.
pub fn snapshot_canonical_bytes(snapshot: &ProjectSnapshot) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct SnapshotMaterial<'a> {
        snapshot_id: &'a str,
        schema_version: u32,
        tenant_id: &'a str,
        project_id: &'a str,
        project_version: u64,
        head_seq: u64,
        head_hash: &'a str,
        earliest_available_seq: u64,
        created_at: &'a str,
        projections: &'a crate::protocol::sync::SnapshotProjections,
    }
    let value = serde_json::to_value(SnapshotMaterial {
        snapshot_id: &snapshot.snapshot_id,
        schema_version: snapshot.schema_version,
        tenant_id: &snapshot.tenant_id,
        project_id: &snapshot.project_id,
        project_version: snapshot.project_version,
        head_seq: snapshot.head_seq,
        head_hash: &snapshot.head_hash,
        earliest_available_seq: snapshot.earliest_available_seq,
        created_at: &snapshot.created_at,
        projections: &snapshot.projections,
    })?;
    canonical_json_bytes(&value)
}

pub fn canonical_json_bytes(value: &Value) -> Result<Vec<u8>> {
    serde_json::to_vec(&canonicalize_json(value)).context("serialize Foremerge canonical JSON")
}

fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.iter().map(canonicalize_json).collect()),
        Value::Object(values) => {
            let mut keys = values.keys().collect::<Vec<_>>();
            keys.sort_unstable();
            let mut canonical = serde_json::Map::new();
            for key in keys {
                canonical.insert(key.clone(), canonicalize_json(&values[key]));
            }
            Value::Object(canonical)
        }
        _ => value.clone(),
    }
}

fn verify_snapshot(
    snapshot: &ProjectSnapshot,
    key: &SnapshotVerificationKey,
    project_id: &str,
    expected_tenant_id: Option<&str>,
) -> Result<()> {
    if snapshot.schema_version != SCHEMA_VERSION {
        bail!(
            "UNSUPPORTED_SCHEMA: snapshot schema {} is unsupported; expected {}",
            snapshot.schema_version,
            SCHEMA_VERSION
        );
    }
    if snapshot.project_id != project_id {
        bail!("CLOUD_PROTOCOL_ERROR: snapshot project does not match the configured project");
    }
    validate_identifier(&snapshot.tenant_id, "snapshot tenant")?;
    if expected_tenant_id.is_some_and(|tenant_id| tenant_id != snapshot.tenant_id) {
        bail!("CLOUD_TENANT_MISMATCH: snapshot tenant does not match the linked project");
    }
    if snapshot.earliest_available_seq > snapshot.head_seq.saturating_add(1) {
        bail!("CLOUD_PROTOCOL_ERROR: snapshot retention boundary is beyond its head");
    }
    DateTime::parse_from_rfc3339(&snapshot.created_at)
        .context("CLOUD_PROTOCOL_ERROR: snapshot created_at is not RFC3339")?;
    if snapshot.head_seq == 0 {
        if snapshot.head_hash != "GENESIS" {
            bail!("CLOUD_HASH_MISMATCH: an empty snapshot must use the GENESIS head hash");
        }
    } else {
        validate_hash(&snapshot.head_hash, "snapshot head hash")?;
    }
    if !key.algorithm.eq_ignore_ascii_case("ed25519")
        || !snapshot.signature.algorithm.eq_ignore_ascii_case("ed25519")
    {
        bail!("UNSUPPORTED_SCHEMA: snapshot signing algorithm must be Ed25519");
    }
    if key.key_id != snapshot.signature.key_id {
        bail!("CLOUD_SIGNATURE_INVALID: snapshot signing key id does not match well-known key");
    }

    let canonical = snapshot_canonical_bytes(snapshot)?;
    let expected_hash = format!("sha256:{:x}", Sha256::digest(&canonical));
    if snapshot.payload_hash != expected_hash {
        bail!("CLOUD_HASH_MISMATCH: snapshot payload hash does not match its canonical payload");
    }
    let public_key = decode_base64(&key.public_key, "snapshot public key")?;
    let public_key: [u8; 32] = public_key.try_into().map_err(|_| {
        anyhow::anyhow!("CLOUD_SIGNATURE_INVALID: Ed25519 public key must be 32 bytes")
    })?;
    let signature = decode_base64(&snapshot.signature.value, "snapshot signature")?;
    let signature: [u8; 64] = signature.try_into().map_err(|_| {
        anyhow::anyhow!("CLOUD_SIGNATURE_INVALID: Ed25519 signature must be 64 bytes")
    })?;
    let verifying_key = VerifyingKey::from_bytes(&public_key)
        .map_err(|_| anyhow::anyhow!("CLOUD_SIGNATURE_INVALID: invalid Ed25519 public key"))?;
    verifying_key
        .verify(&canonical, &Signature::from_bytes(&signature))
        .map_err(|_| {
            anyhow::anyhow!("CLOUD_SIGNATURE_INVALID: snapshot signature verification failed")
        })?;
    Ok(())
}

fn decode_base64(value: &str, label: &str) -> Result<Vec<u8>> {
    let value = value.strip_prefix("base64:").unwrap_or(value);
    for engine in [&URL_SAFE_NO_PAD, &STANDARD_NO_PAD, &URL_SAFE, &STANDARD] {
        if let Ok(decoded) = engine.decode(value) {
            return Ok(decoded);
        }
    }
    bail!("CLOUD_SIGNATURE_INVALID: {label} is not valid base64")
}

fn validate_event_page_envelope(page: &EventPage, cursor: u64) -> Result<()> {
    let last = page.events.last().map(|event| event.seq).unwrap_or(cursor);
    if page.next_after != last {
        bail!("CLOUD_PROTOCOL_ERROR: event page next_after does not match its final event");
    }
    if page.has_more && page.events.is_empty() {
        bail!("CLOUD_PROTOCOL_ERROR: an empty event page cannot claim more results");
    }
    Ok(())
}

fn cache_event_page(store: &Store, project_id: &str, page: &EventPage) -> Result<ApplyOutcome> {
    let received_at = Utc::now().to_rfc3339();
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let mut state = load_replication_state_tx(&tx, project_id)?
        .context("CORRUPT_STORE: cloud replication state is missing")?;
    let mut outcome = ApplyOutcome {
        cursor: state.cursor,
        ..ApplyOutcome::default()
    };

    for event in &page.events {
        if event.project_id != project_id {
            bail!("CLOUD_PROTOCOL_ERROR: inbound event belongs to another project");
        }
        if event.schema_version != SCHEMA_VERSION {
            bail!(
                "UNSUPPORTED_SCHEMA: event schema {} is unsupported; expected {}",
                event.schema_version,
                SCHEMA_VERSION
            );
        }
        let created_at = DateTime::parse_from_rfc3339(&event.created_at)
            .context("CLOUD_PROTOCOL_ERROR: event created_at is not RFC3339")?;
        if created_at
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Micros, true)
            != event.created_at
        {
            bail!(
                "CLOUD_PROTOCOL_ERROR: event created_at must be normalized to RFC3339 UTC microseconds"
            );
        }
        validate_hash(&event.event_hash, "event hash")?;
        if canonical_event_hash(event)? != event.event_hash {
            bail!(
                "CLOUD_HASH_MISMATCH: event {} content does not match its hash",
                event.event_id
            );
        }

        if event.seq <= state.cursor {
            let existing: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT event_id, event_hash, tenant_id FROM cloud_inbound_events
                     WHERE project_id = ?1 AND seq = ?2",
                    params![project_id, sqlite_i64(event.seq, "event sequence")?],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if existing
                .as_ref()
                .is_some_and(|(event_id, event_hash, tenant_id)| {
                    event_id == &event.event_id
                        && event_hash == &event.event_hash
                        && tenant_id == &event.tenant_id
                })
            {
                outcome.duplicates_ignored += 1;
                continue;
            }
            bail!(
                "CLOUD_REPLAY_MISMATCH: old event sequence does not match cached canonical event"
            );
        }

        let expected_seq = state.cursor.saturating_add(1);
        if event.seq != expected_seq {
            bail!(
                "CLOUD_GAP: expected event sequence {expected_seq}, received {}",
                event.seq
            );
        }
        if event.prev_hash != state.head_hash {
            bail!(
                "CLOUD_HASH_MISMATCH: event {} does not extend the verified head",
                event.event_id
            );
        }
        if let Some(tenant_id) = state.tenant_id.as_deref() {
            if tenant_id != event.tenant_id {
                bail!("CLOUD_TENANT_MISMATCH: event tenant changed within one linked project");
            }
        } else {
            validate_identifier(&event.tenant_id, "event tenant")?;
            state.tenant_id = Some(event.tenant_id.clone());
        }

        tx.execute(
            "INSERT INTO cloud_inbound_events(
               project_id, tenant_id, seq, event_id, schema_version, event_type, entity_type,
               entity_id, actor_id, payload_json, created_at, prev_hash, event_hash, received_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                event.project_id,
                event.tenant_id,
                sqlite_i64(event.seq, "event sequence")?,
                event.event_id,
                i64::from(event.schema_version),
                event.event_type,
                event.entity_type,
                event.entity_id,
                event.actor_id,
                serde_json::to_string(&event.payload)?,
                event.created_at,
                event.prev_hash,
                event.event_hash,
                received_at,
            ],
        )?;
        state.cursor = event.seq;
        state.head_hash = event.event_hash.clone();
        outcome.events_stored += 1;
        outcome.cursor = event.seq;
    }

    let coverage_kind = if state.coverage_kind == "none" && state.cursor > 0 {
        "verified_genesis_tail"
    } else {
        state.coverage_kind.as_str()
    };
    let coverage_start = if state.coverage_start_seq.is_none() && state.cursor > 0 {
        Some(1)
    } else {
        state.coverage_start_seq
    };
    tx.execute(
        "UPDATE cloud_replication_state
         SET tenant_id = ?2, cursor = ?3, head_hash = ?4,
             project_version = MAX(COALESCE(project_version, 0), ?5),
             coverage_kind = ?6, coverage_start_seq = ?7, updated_at = ?8
         WHERE project_id = ?1",
        params![
            project_id,
            state.tenant_id,
            sqlite_i64(state.cursor, "cloud cursor")?,
            state.head_hash,
            sqlite_i64(page.project_version, "project version")?,
            coverage_kind,
            coverage_start
                .map(|value| sqlite_i64(value, "coverage start"))
                .transpose()?,
            received_at,
        ],
    )?;
    tx.commit()?;
    Ok(outcome)
}

/// Reduce every verified-but-unapplied event in one transaction.
///
/// The immutable cache commits independently, so an unsupported event can be
/// retained as evidence while this transaction rolls back every typed row and
/// leaves the applied cursor unchanged. Retrying after a crash is idempotent:
/// the durable cursor selects only the unapplied suffix.
fn apply_cached_projection_tail(store: &Store, project_id: &str) -> Result<()> {
    match apply_cached_projection_tail_inner(store, project_id) {
        Ok(()) => Ok(()),
        Err(error) => {
            let code = error_code(&error);
            let _ = record_projection_error(store, project_id, &code);
            Err(error)
        }
    }
}

fn apply_cached_projection_tail_inner(store: &Store, project_id: &str) -> Result<()> {
    let applied_at = Utc::now().to_rfc3339();
    let mut conn = store.lock()?;
    // The connection is locked before this capability is enabled, so only
    // this signed-cache reducer transaction can cross the cloud-authoritative
    // lifecycle trigger. Raw SQLite clients do not have the connection-local
    // function and fail closed.
    let _projection_write = store.permit_cloud_projection_writes()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let replication = load_replication_state_tx(&tx, project_id)?
        .context("CORRUPT_STORE: cloud replication state is missing")?;
    ensure_projection_state_tx(
        &tx,
        project_id,
        replication.tenant_id.as_deref(),
        &applied_at,
    )?;
    let mut projection = load_projection_state_tx(&tx, project_id)?
        .context("CORRUPT_STORE: cloud projection state is missing")?;
    validate_projection_scope(&projection, &replication)?;

    // A schema-11 store can already contain a verified snapshot. It was never
    // safe to infer that its projections were applied, so schema 12 starts at
    // GENESIS and replays the immutable signed payload here before its tail.
    if projection.applied_cursor < replication.cursor {
        if let Some(snapshot_id) = replication.snapshot_id.as_deref() {
            let snapshot_json: Option<String> = tx
                .query_row(
                    "SELECT payload_json FROM cloud_snapshots
                     WHERE project_id = ?1 AND snapshot_id = ?2",
                    params![project_id, snapshot_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(snapshot_json) = snapshot_json {
                let snapshot: ProjectSnapshot = serde_json::from_str(&snapshot_json)
                    .context("CORRUPT_STORE: decode cached verified snapshot")?;
                if snapshot.head_seq > projection.applied_cursor {
                    validate_cached_snapshot_material(&snapshot, &replication)?;
                    apply_snapshot_projection_entities(&tx, &snapshot, &applied_at)?;
                    projection.applied_cursor = snapshot.head_seq;
                    projection.applied_head_hash = snapshot.head_hash.clone();
                    projection.snapshot_id = Some(snapshot.snapshot_id.clone());
                }
            }
        }
    }

    let mut statement = tx.prepare(
        "SELECT tenant_id, project_id, seq, event_id, schema_version, event_type,
                entity_type, entity_id, actor_id, payload_json, created_at,
                prev_hash, event_hash
         FROM cloud_inbound_events
         WHERE project_id = ?1 AND seq > ?2 AND seq <= ?3
         ORDER BY seq",
    )?;
    let events = statement
        .query_map(
            params![
                project_id,
                sqlite_i64(projection.applied_cursor, "applied projection cursor")?,
                sqlite_i64(replication.cursor, "verified cache cursor")?
            ],
            |row| {
                let schema_version = u32::try_from(row.get::<_, i64>(4)?).map_err(|_| {
                    rusqlite::Error::IntegralValueOutOfRange(4, row.get::<_, i64>(4).unwrap_or(-1))
                })?;
                let payload_json: String = row.get(9)?;
                let payload = serde_json::from_str(&payload_json).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        9,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
                let seq = sqlite_u64(row.get(2)?, "cached event sequence")?;
                Ok(CanonicalEvent {
                    tenant_id: row.get(0)?,
                    project_id: row.get(1)?,
                    seq,
                    event_id: row.get(3)?,
                    schema_version,
                    event_type: row.get(5)?,
                    entity_type: row.get(6)?,
                    entity_id: row.get(7)?,
                    actor_id: row.get(8)?,
                    payload,
                    created_at: row.get(10)?,
                    prev_hash: row.get(11)?,
                    event_hash: row.get(12)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);

    for event in &events {
        validate_projection_event(
            event,
            &replication,
            projection.applied_cursor.saturating_add(1),
            &projection.applied_head_hash,
        )?;
        apply_projection_event(&tx, event, &applied_at)?;
        projection.applied_cursor = event.seq;
        projection.applied_head_hash = event.event_hash.clone();
    }

    if projection.applied_cursor != replication.cursor {
        bail!(
            "CLOUD_PROJECTION_GAP: applied cursor {} cannot reach verified cache cursor {}",
            projection.applied_cursor,
            replication.cursor
        );
    }
    if projection.applied_head_hash != replication.head_hash {
        bail!(
            "CLOUD_PROJECTION_HASH_MISMATCH: applied projection head does not match verified cache head"
        );
    }
    tx.execute(
        "UPDATE cloud_projection_state
         SET tenant_id = ?2, applied_cursor = ?3, applied_head_hash = ?4,
             snapshot_id = ?5, last_applied_at = ?6,
             last_error_code = NULL, last_error_seq = NULL,
             last_error_event_type = NULL, updated_at = ?6
         WHERE project_id = ?1",
        params![
            project_id,
            replication.tenant_id,
            sqlite_i64(projection.applied_cursor, "applied projection cursor")?,
            projection.applied_head_hash,
            projection.snapshot_id,
            applied_at,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

fn validate_projection_scope(
    projection: &ProjectionState,
    replication: &ReplicationState,
) -> Result<()> {
    if projection.project_id != replication.project_id {
        bail!("CORRUPT_STORE: cloud projection state belongs to another project");
    }
    if projection.applied_cursor > replication.cursor {
        bail!(
            "CLOUD_PROJECTION_ROLLBACK: applied cursor {} is ahead of verified cache cursor {}",
            projection.applied_cursor,
            replication.cursor
        );
    }
    if projection
        .tenant_id
        .as_deref()
        .zip(replication.tenant_id.as_deref())
        .is_some_and(|(applied, verified)| applied != verified)
    {
        bail!("CLOUD_TENANT_MISMATCH: applied projection tenant differs from verified cache");
    }
    if projection.applied_cursor == 0 && projection.applied_head_hash != "GENESIS" {
        bail!("CORRUPT_STORE: empty applied projection must use GENESIS");
    }
    if projection.applied_cursor == replication.cursor
        && projection.applied_head_hash != replication.head_hash
    {
        bail!(
            "CLOUD_PROJECTION_HASH_MISMATCH: applied projection head does not match verified cache head"
        );
    }
    Ok(())
}

fn validate_cached_snapshot_material(
    snapshot: &ProjectSnapshot,
    replication: &ReplicationState,
) -> Result<()> {
    if snapshot.schema_version != SCHEMA_VERSION {
        bail!("UNSUPPORTED_SCHEMA: cached snapshot schema is unsupported");
    }
    if snapshot.project_id != replication.project_id {
        bail!("CORRUPT_STORE: cached snapshot belongs to another project");
    }
    if replication
        .tenant_id
        .as_deref()
        .is_some_and(|tenant_id| tenant_id != snapshot.tenant_id)
    {
        bail!("CLOUD_TENANT_MISMATCH: cached snapshot tenant differs from verified cache");
    }
    if snapshot.head_seq > replication.cursor {
        bail!("CORRUPT_STORE: cached snapshot is ahead of the verified cache cursor");
    }
    let expected_hash = format!(
        "sha256:{:x}",
        Sha256::digest(snapshot_canonical_bytes(snapshot)?)
    );
    if snapshot.payload_hash != expected_hash {
        bail!("CLOUD_HASH_MISMATCH: cached snapshot payload no longer matches its hash");
    }
    Ok(())
}

fn validate_projection_event(
    event: &CanonicalEvent,
    replication: &ReplicationState,
    expected_seq: u64,
    expected_prev_hash: &str,
) -> Result<()> {
    if event.project_id != replication.project_id {
        bail!("CLOUD_PROTOCOL_ERROR: cached event belongs to another project");
    }
    if event.schema_version != SCHEMA_VERSION {
        bail!(
            "UNSUPPORTED_SCHEMA: event schema {} is unsupported; expected {}",
            event.schema_version,
            SCHEMA_VERSION
        );
    }
    if event.seq != expected_seq {
        bail!(
            "CLOUD_PROJECTION_GAP: expected cached event sequence {expected_seq}, received {}",
            event.seq
        );
    }
    if event.prev_hash != expected_prev_hash {
        bail!("CLOUD_PROJECTION_HASH_MISMATCH: cached event does not extend applied head");
    }
    if replication
        .tenant_id
        .as_deref()
        .is_some_and(|tenant_id| tenant_id != event.tenant_id)
    {
        bail!("CLOUD_TENANT_MISMATCH: cached event tenant differs from verified cache");
    }
    if canonical_event_hash(event)? != event.event_hash {
        bail!("CLOUD_HASH_MISMATCH: cached event content no longer matches its hash");
    }
    Ok(())
}

fn apply_projection_event(
    tx: &Transaction<'_>,
    event: &CanonicalEvent,
    applied_at: &str,
) -> Result<()> {
    match event.event_type.as_str() {
        "agent.registered" => {
            if !matches!(event.entity_type.as_str(), "agent" | "Agent") {
                bail!("CLOUD_PROJECTION_INVALID: agent.registered has the wrong entity_type");
            }
            let object = event.payload.as_object().ok_or_else(|| {
                anyhow::anyhow!(
                    "CLOUD_PROJECTION_INVALID: agent.registered payload is not an object"
                )
            })?;
            if object.len() != 2
                || !object.contains_key("agent")
                || !object.contains_key("assurance")
            {
                bail!(
                    "CLOUD_PROJECTION_INVALID: agent.registered payload must contain exactly agent and assurance"
                );
            }
            if object.get("assurance").and_then(Value::as_str)
                != Some("authenticated_client_reported")
            {
                bail!(
                    "CLOUD_PROJECTION_INVALID: agent.registered assurance must be authenticated_client_reported"
                );
            }
            let agent: Agent = decode_projection_value(
                object.get("agent").cloned().unwrap_or(Value::Null),
                "agent.registered agent",
            )?;
            if event.entity_id != agent.id || event.actor_id.as_deref() != Some(agent.id.as_str()) {
                bail!(
                    "CLOUD_PROJECTION_INVALID: agent.registered entity_id and actor_id must match the agent"
                );
            }
            project_agent(
                tx,
                &event.project_id,
                &event.tenant_id,
                &agent,
                event.seq,
                "EVENT",
                applied_at,
            )
        }
        "intent.published" => {
            if !matches!(event.entity_type.as_str(), "intent" | "Intent") {
                bail!("CLOUD_PROJECTION_INVALID: intent.published has the wrong entity_type");
            }
            let intent: Intent =
                decode_projection_value(event.payload.clone(), "intent.published")?;
            if event.entity_id != intent.id
                || event.actor_id.as_deref() != Some(intent.agent_id.as_str())
            {
                bail!(
                    "CLOUD_PROJECTION_INVALID: intent.published entity_id and actor_id must match the intent"
                );
            }
            project_intent(
                tx,
                &event.project_id,
                &event.tenant_id,
                &intent,
                event.seq,
                "EVENT",
                applied_at,
            )
        }
        "conflict.detected" => {
            if !matches!(event.entity_type.as_str(), "conflict" | "Conflict") {
                bail!("CLOUD_PROJECTION_INVALID: conflict.detected has the wrong entity_type");
            }
            let conflict = decode_conflict_event_payload(&event.payload)?;
            if event.entity_id != conflict.id {
                bail!(
                    "CLOUD_PROJECTION_INVALID: conflict.detected entity_id must match the conflict"
                );
            }
            let actor_id = event.actor_id.as_deref().ok_or_else(|| {
                anyhow::anyhow!(
                    "CLOUD_PROJECTION_INVALID: conflict.detected must name its initiating actor"
                )
            })?;
            project_conflict(
                tx,
                &event.project_id,
                &event.tenant_id,
                &conflict,
                Some(actor_id),
                event.seq,
                "EVENT",
                applied_at,
            )
        }
        "provider.observed" => {
            if event.entity_type != "provider_observation" || event.actor_id.is_some() {
                bail!(
                    "CLOUD_PROJECTION_INVALID: provider.observed must name provider evidence without an agent actor"
                );
            }
            let observation: ProjectedProviderObservation =
                decode_projection_value(event.payload.clone(), "provider.observed")?;
            if observation.observation_id != event.entity_id {
                bail!(
                    "CLOUD_PROJECTION_INVALID: provider observation identity does not match its event"
                );
            }
            project_provider_observation(
                tx,
                &event.tenant_id,
                &event.project_id,
                &observation,
                event.seq,
                event.seq,
                "EVENT",
                applied_at,
            )
        }
        "coordination.sent" => project_coordination_sent(tx, event, applied_at),
        "conflict.resolution_approved" => {
            project_conflict_resolution_approved(tx, event, applied_at)
        }
        "conflict.resolved" => project_conflict_resolved(tx, event, applied_at),
        unsupported => bail!(
            "CLOUD_UNSUPPORTED_EVENT: canonical event kind {unsupported:?} is verified but this client cannot apply it"
        ),
    }
}

// Provider evidence is retained separately from agent declarations. It cannot
// publish intent, approve a proposal, or change a conflict's lifecycle.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct ProjectedProviderObservation {
    observation_id: String,
    provider: String,
    kind: String,
    subject: Value,
    data: Value,
    assurance: String,
    observed_at: String,
}

#[allow(clippy::too_many_arguments)]
fn project_provider_observation(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    observation: &ProjectedProviderObservation,
    event_seq: u64,
    applied_seq: u64,
    source_kind: &str,
    applied_at: &str,
) -> Result<()> {
    for (value, label) in [
        (&observation.observation_id, "observation id"),
        (&observation.provider, "provider"),
        (&observation.kind, "observation kind"),
    ] {
        validate_identifier(value, label)
            .context("CLOUD_PROJECTION_INVALID: invalid provider observation identifier")?;
    }
    validate_projection_timestamp(&observation.observed_at, "provider observed_at")?;
    if observation.assurance != "provider-verified" || event_seq == 0 || event_seq > applied_seq {
        bail!("CLOUD_PROJECTION_INVALID: invalid provider observation assurance or event sequence");
    }
    // Events and PostgreSQL snapshots use different RFC3339 formatting for the
    // same instant. Compare normalized immutable facts, preserving raw signed
    // material in the inbound event/snapshot cache.
    let mut normalized = serde_json::to_value(observation)?;
    normalized["observed_at"] = json!(
        DateTime::parse_from_rfc3339(&observation.observed_at)?
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Micros, true)
    );
    let canonical = json!({"observation": normalized, "event_seq": event_seq});
    let previous: Option<(String, String)> = tx
        .query_row(
            "SELECT tenant_id, canonical_json FROM cloud_provider_observations
         WHERE project_id = ?1 AND observation_id = ?2",
            params![project_id, observation.observation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((previous_tenant, previous_json)) = previous {
        let previous: Value = serde_json::from_str(&previous_json)
            .context("CORRUPT_STORE: invalid provider observation projection")?;
        if previous_tenant != tenant_id
            || canonical_json_bytes(&previous)? != canonical_json_bytes(&canonical)?
        {
            bail!("CLOUD_REPLAY_MISMATCH: immutable provider observation changed");
        }
    }
    tx.execute(
        "INSERT INTO cloud_provider_observations(
             project_id, tenant_id, observation_id, event_seq, last_applied_seq,
             source_kind, canonical_json, last_applied_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(project_id, observation_id) DO UPDATE SET
             last_applied_seq = excluded.last_applied_seq,
             source_kind = excluded.source_kind, last_applied_at = excluded.last_applied_at
         WHERE cloud_provider_observations.last_applied_seq <= excluded.last_applied_seq",
        params![
            project_id,
            tenant_id,
            observation.observation_id,
            sqlite_i64(event_seq, "provider event sequence")?,
            sqlite_i64(applied_seq, "provider applied sequence")?,
            source_kind,
            serde_json::to_string(&canonical)?,
            applied_at
        ],
    )?;
    Ok(())
}

fn decode_projection_value<T: DeserializeOwned>(value: Value, label: &str) -> Result<T> {
    serde_json::from_value(value)
        .with_context(|| format!("CLOUD_PROJECTION_INVALID: decode {label} payload"))
}

fn decode_conflict_event_payload(payload: &Value) -> Result<Conflict> {
    let object = payload.as_object().ok_or_else(|| {
        anyhow::anyhow!("CLOUD_PROJECTION_INVALID: conflict.detected payload is not an object")
    })?;
    const REQUIRED: &[&str] = &[
        "id",
        "kind",
        "severity",
        "score",
        "source_intent_id",
        "target_intent_id",
        "scope",
        "explanation",
        "suggestion",
        "evidence",
        "status",
        "detected_at",
    ];
    const OPTIONAL: &[&str] = &["previously_settled"];
    if REQUIRED.iter().any(|key| !object.contains_key(*key))
        || object
            .keys()
            .any(|key| !REQUIRED.contains(&key.as_str()) && !OPTIONAL.contains(&key.as_str()))
    {
        bail!("CLOUD_PROJECTION_INVALID: conflict.detected payload has an unsupported shape");
    }
    decode_projection_value(payload.clone(), "conflict.detected")
}

#[derive(Debug)]
struct ProjectedConflictLifecycle {
    alias: ConflictAliasRow,
    local: Conflict,
    facts: ConflictLifecycleFacts,
}

#[derive(Debug, PartialEq, Eq)]
struct LocalCoordinationMessageRow {
    from_agent_id: String,
    to_agent_id: String,
    message: String,
    conflict_id: Option<String>,
    changeset_id: Option<String>,
    status: String,
    created_at: String,
}

fn projected_conflict_lifecycle(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    cloud_conflict_id: &str,
) -> Result<ProjectedConflictLifecycle> {
    let alias = load_conflict_alias_by_cloud_id(tx, cloud_conflict_id)?.ok_or_else(|| {
        anyhow::anyhow!(
            "CLOUD_PROJECTION_MISSING_DEPENDENCY: lifecycle references unapplied conflict {cloud_conflict_id}"
        )
    })?;
    if alias.tenant_id != tenant_id || alias.project_id != project_id {
        bail!(
            "CLOUD_ENTITY_COLLISION: conflict {cloud_conflict_id} belongs to another cloud project"
        );
    }
    let local = load_conflict_by_id(tx, &alias.local_conflict_id)?
        .context("CORRUPT_STORE: cloud conflict alias has no local lifecycle")?;
    let source_agent_id =
        projected_intent_agent(tx, project_id, tenant_id, &alias.source_intent_id)?;
    let target_agent_id =
        projected_intent_agent(tx, project_id, tenant_id, &alias.target_intent_id)?;
    let status = conflict_lifecycle_status(&local.status)?;
    let facts = ConflictLifecycleFacts {
        conflict_id: cloud_conflict_id.to_string(),
        source_intent_id: Some(alias.source_intent_id.clone()),
        target_intent_id: alias.target_intent_id.clone(),
        source_agent_id: Some(source_agent_id),
        target_agent_id,
        status,
    };
    Ok(ProjectedConflictLifecycle {
        alias,
        local,
        facts,
    })
}

fn conflict_lifecycle_status(value: &str) -> Result<ConflictLifecycleStatus> {
    match value {
        "OPEN" => Ok(ConflictLifecycleStatus::Open),
        "COORDINATING" => Ok(ConflictLifecycleStatus::Coordinating),
        "RESOLVED" => Ok(ConflictLifecycleStatus::Resolved),
        "DISMISSED" => Ok(ConflictLifecycleStatus::Dismissed),
        "OVERRIDDEN" => Ok(ConflictLifecycleStatus::Overridden),
        _ => bail!("CLOUD_PROJECTION_INVALID: unsupported conflict lifecycle status {value:?}"),
    }
}

fn conflict_lifecycle_status_text(value: ConflictLifecycleStatus) -> &'static str {
    match value {
        ConflictLifecycleStatus::Open => "OPEN",
        ConflictLifecycleStatus::Coordinating => "COORDINATING",
        ConflictLifecycleStatus::Resolved => "RESOLVED",
        ConflictLifecycleStatus::Dismissed => "DISMISSED",
        ConflictLifecycleStatus::Overridden => "OVERRIDDEN",
    }
}

fn project_coordination_sent(
    tx: &Transaction<'_>,
    event: &CanonicalEvent,
    applied_at: &str,
) -> Result<()> {
    if event.entity_type != "coordination_message" {
        bail!("CLOUD_PROJECTION_INVALID: coordination.sent has the wrong entity_type");
    }
    let payload: CoordinationSentPayload =
        decode_projection_value(event.payload.clone(), "coordination.sent")?;
    if event.entity_id != payload.message.id
        || event.actor_id.as_deref() != Some(payload.message.from_agent_id.as_str())
    {
        bail!(
            "CLOUD_PROJECTION_INVALID: coordination.sent identity and actor must match its message"
        );
    }
    project_coordination_message(
        tx,
        &event.tenant_id,
        &event.project_id,
        &payload.message,
        Some(payload.transition),
        event.seq,
        "EVENT",
        applied_at,
    )
}

#[allow(clippy::too_many_arguments)]
fn project_coordination_message(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    message: &CoordinationMessage,
    expected_transition: Option<crate::protocol::ConflictStatusTransition>,
    applied_seq: u64,
    source_kind: &str,
    applied_at: &str,
) -> Result<()> {
    validate_projection_entity_id(&message.id, "msg_", "coordination message id")?;
    validate_projection_entity_id(&message.from_agent_id, "agt_", "coordination sender id")?;
    validate_projection_entity_id(&message.to_agent_id, "agt_", "coordination recipient id")?;
    validate_projection_timestamp(&message.created_at, "coordination message created_at")?;
    let cloud_conflict_id = message.conflict_id.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "CLOUD_PROJECTION_INVALID: hosted coordination message must name a conflict"
        )
    })?;
    if message.changeset_id.is_some() || message.status != "UNREAD" {
        bail!(
            "CLOUD_PROJECTION_INVALID: hosted coordination message must be conflict-only and UNREAD"
        );
    }
    let context = projected_conflict_lifecycle(tx, tenant_id, project_id, cloud_conflict_id)?;
    if context.facts.status.is_settled() {
        if expected_transition.is_some() {
            bail!("CLOUD_PROJECTION_INVALID: settled conflict cannot receive a coordination event");
        }
        require_cloud_lifecycle_entity(
            tx,
            tenant_id,
            project_id,
            "COORDINATION_MESSAGE",
            &message.id,
        )?;
        record_cloud_lifecycle_entity(
            tx,
            tenant_id,
            project_id,
            "COORDINATION_MESSAGE",
            &message.id,
            cloud_conflict_id,
            &context.alias.local_conflict_id,
            &message.from_agent_id,
            Some(&message.to_agent_id),
            &serde_json::to_value(message)?,
            applied_seq,
            source_kind,
            applied_at,
        )?;
        return apply_cloud_conflict_transition(
            tx,
            &context,
            crate::protocol::ConflictStatusTransition {
                from: context.facts.status,
                to: context.facts.status,
            },
            applied_seq,
            source_kind,
            applied_at,
        );
    }
    let decision = plan_conflict_coordination(
        &context.facts,
        CoordinateConflictRequest {
            message_id: message.id.clone(),
            conflict_id: cloud_conflict_id.to_string(),
            from_agent_id: message.from_agent_id.clone(),
            to_agent_id: message.to_agent_id.clone(),
            message: message.message.clone(),
        },
    )
    .map_err(|error| anyhow::anyhow!("CLOUD_PROJECTION_INVALID: {}", error.message()))?;
    let plan = match decision {
        ConflictLifecyclePlan::Apply { plan } => plan,
        ConflictLifecyclePlan::NoOp { .. } => {
            bail!("CLOUD_PROJECTION_INVALID: settled conflict cannot receive a coordination event")
        }
    };
    if plan.message != message.message {
        bail!("CLOUD_PROJECTION_INVALID: coordination message is not normalized");
    }
    if expected_transition.is_some_and(|transition| transition != plan.transition) {
        bail!("CLOUD_PROJECTION_INVALID: coordination transition does not match lifecycle facts");
    }
    let local_message: Option<LocalCoordinationMessageRow> = tx
        .query_row(
            "SELECT from_agent_id, to_agent_id, message, conflict_id, changeset_id,
                    status, created_at
             FROM coordination_messages WHERE id = ?1",
            [&message.id],
            |row| {
                Ok(LocalCoordinationMessageRow {
                    from_agent_id: row.get(0)?,
                    to_agent_id: row.get(1)?,
                    message: row.get(2)?,
                    conflict_id: row.get(3)?,
                    changeset_id: row.get(4)?,
                    status: row.get(5)?,
                    created_at: row.get(6)?,
                })
            },
        )
        .optional()?;
    if let Some(local) = local_message {
        let expected = LocalCoordinationMessageRow {
            from_agent_id: message.from_agent_id.clone(),
            to_agent_id: message.to_agent_id.clone(),
            message: message.message.clone(),
            conflict_id: Some(context.alias.local_conflict_id.clone()),
            changeset_id: None,
            status: message.status.clone(),
            created_at: message.created_at.clone(),
        };
        if local != expected {
            bail!(
                "CLOUD_ENTITY_COLLISION: canonical coordination message {} conflicts with a local row",
                message.id
            );
        }
    }
    record_cloud_lifecycle_entity(
        tx,
        tenant_id,
        project_id,
        "COORDINATION_MESSAGE",
        &message.id,
        cloud_conflict_id,
        &context.alias.local_conflict_id,
        &message.from_agent_id,
        Some(&message.to_agent_id),
        &serde_json::to_value(message)?,
        applied_seq,
        source_kind,
        applied_at,
    )?;
    apply_cloud_conflict_transition(
        tx,
        &context,
        plan.transition,
        applied_seq,
        source_kind,
        applied_at,
    )
}

fn project_conflict_resolution_approved(
    tx: &Transaction<'_>,
    event: &CanonicalEvent,
    applied_at: &str,
) -> Result<()> {
    if event.entity_type != "conflict_resolution_approval" {
        bail!("CLOUD_PROJECTION_INVALID: conflict.resolution_approved has the wrong entity_type");
    }
    let payload: ConflictResolutionApprovedPayload =
        decode_projection_value(event.payload.clone(), "conflict.resolution_approved")?;
    if event.entity_id != payload.approval.approval_id
        || event.actor_id.as_deref() != Some(payload.approval.approver_agent_id.as_str())
    {
        bail!(
            "CLOUD_PROJECTION_INVALID: approval event identity and actor must match its approval"
        );
    }
    project_conflict_resolution_approval(
        tx,
        &event.tenant_id,
        &event.project_id,
        &payload.approval,
        Some(payload.transition),
        event.seq,
        "EVENT",
        applied_at,
    )
}

#[allow(clippy::too_many_arguments)]
fn project_conflict_resolution_approval(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    approval: &ConflictResolutionApproval,
    expected_transition: Option<crate::protocol::ConflictStatusTransition>,
    applied_seq: u64,
    source_kind: &str,
    applied_at: &str,
) -> Result<()> {
    validate_projection_entity_id(&approval.approval_id, "apr_", "resolution approval id")?;
    validate_projection_entity_id(
        &approval.approver_agent_id,
        "agt_",
        "resolution approver id",
    )?;
    validate_projection_timestamp(&approval.approved_at, "resolution approved_at")?;
    let context = projected_conflict_lifecycle(tx, tenant_id, project_id, &approval.conflict_id)?;
    if context.facts.status.is_settled() {
        if expected_transition.is_some() {
            bail!("CLOUD_PROJECTION_INVALID: settled conflict cannot receive an approval event");
        }
        require_cloud_lifecycle_entity(
            tx,
            tenant_id,
            project_id,
            "RESOLUTION_APPROVAL",
            &approval.approval_id,
        )?;
        record_cloud_lifecycle_entity(
            tx,
            tenant_id,
            project_id,
            "RESOLUTION_APPROVAL",
            &approval.approval_id,
            &approval.conflict_id,
            &context.alias.local_conflict_id,
            &approval.approver_agent_id,
            None,
            &serde_json::to_value(approval)?,
            applied_seq,
            source_kind,
            applied_at,
        )?;
        return apply_cloud_conflict_transition(
            tx,
            &context,
            crate::protocol::ConflictStatusTransition {
                from: context.facts.status,
                to: context.facts.status,
            },
            applied_seq,
            source_kind,
            applied_at,
        );
    }
    let decision = plan_conflict_resolution_approval(
        &context.facts,
        ApproveConflictResolutionRequest {
            approval_id: approval.approval_id.clone(),
            conflict_id: approval.conflict_id.clone(),
            agent_id: approval.approver_agent_id.clone(),
            resolution: approval.resolution.clone(),
            rationale: approval.rationale.clone(),
        },
    )
    .map_err(|error| anyhow::anyhow!("CLOUD_PROJECTION_INVALID: {}", error.message()))?;
    let plan = match decision {
        ConflictLifecyclePlan::Apply { plan } => plan,
        ConflictLifecyclePlan::NoOp { .. } => {
            bail!("CLOUD_PROJECTION_INVALID: settled conflict cannot receive an approval event")
        }
    };
    if plan.proposal_digest != approval.proposal_digest
        || plan.resolution != approval.resolution
        || plan.rationale != approval.rationale
    {
        bail!("CLOUD_PROJECTION_INVALID: approval terms or proposal digest do not match");
    }
    if expected_transition.is_some_and(|transition| transition != plan.transition) {
        bail!("CLOUD_PROJECTION_INVALID: approval transition does not match lifecycle facts");
    }
    let local_approval: Option<(String, String, String, String, String, String)> = tx
        .query_row(
            "SELECT conflict_id, approver_agent_id, resolution, rationale,
                    proposal_digest, approved_at
             FROM conflict_resolution_approvals WHERE approval_id = ?1",
            [&approval.approval_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    if local_approval.is_some_and(|local| {
        local
            != (
                approval.conflict_id.clone(),
                approval.approver_agent_id.clone(),
                approval.resolution.clone(),
                approval.rationale.clone(),
                approval.proposal_digest.clone(),
                approval.approved_at.clone(),
            )
    }) {
        bail!(
            "CLOUD_ENTITY_COLLISION: canonical approval {} conflicts with a local row",
            approval.approval_id
        );
    }
    record_cloud_lifecycle_entity(
        tx,
        tenant_id,
        project_id,
        "RESOLUTION_APPROVAL",
        &approval.approval_id,
        &approval.conflict_id,
        &context.alias.local_conflict_id,
        &approval.approver_agent_id,
        None,
        &serde_json::to_value(approval)?,
        applied_seq,
        source_kind,
        applied_at,
    )?;
    apply_cloud_conflict_transition(
        tx,
        &context,
        plan.transition,
        applied_seq,
        source_kind,
        applied_at,
    )
}

fn project_conflict_resolved(
    tx: &Transaction<'_>,
    event: &CanonicalEvent,
    applied_at: &str,
) -> Result<()> {
    if event.entity_type != "conflict" {
        bail!("CLOUD_PROJECTION_INVALID: conflict.resolved has the wrong entity_type");
    }
    let payload: ConflictResolvedPayload =
        decode_projection_value(event.payload.clone(), "conflict.resolved")?;
    if event.entity_id != payload.conflict.id
        || event.actor_id.as_deref() != Some(payload.resolution.resolver_agent_id.as_str())
        || payload.resolution.conflict_id != payload.conflict.id
    {
        bail!("CLOUD_PROJECTION_INVALID: resolved event identity and actor are inconsistent");
    }
    project_conflict_resolution(
        tx,
        &event.tenant_id,
        &event.project_id,
        &payload.conflict,
        &payload.resolution,
        event.seq,
        "EVENT",
        applied_at,
    )
}

#[allow(clippy::too_many_arguments)]
fn project_conflict_resolution(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    conflict: &Conflict,
    resolution: &ConflictResolution,
    applied_seq: u64,
    source_kind: &str,
    applied_at: &str,
) -> Result<()> {
    validate_projection_entity_id(&resolution.decision_id, "dec_", "resolution decision id")?;
    validate_projection_entity_id(
        &resolution.resolver_agent_id,
        "agt_",
        "resolution resolver id",
    )?;
    validate_projection_timestamp(&resolution.resolved_at, "resolution resolved_at")?;
    if conflict.id != resolution.conflict_id
        || conflict.status != "RESOLVED"
        || conflict.previously_settled
    {
        bail!("CLOUD_PROJECTION_INVALID: resolved event has an invalid conflict post-image");
    }
    let context = projected_conflict_lifecycle(tx, tenant_id, project_id, &conflict.id)?;
    let mut expected_conflict: Conflict = serde_json::from_str(&context.alias.canonical_json)
        .context("CORRUPT_STORE: cloud conflict alias canonical payload is invalid")?;
    expected_conflict.status = "RESOLVED".to_string();
    if canonical_json_bytes(&serde_json::to_value(&expected_conflict)?)?
        != canonical_json_bytes(&serde_json::to_value(conflict)?)?
    {
        bail!("CLOUD_REPLAY_MISMATCH: resolved conflict changed its canonical finding fields");
    }
    if context.facts.status == ConflictLifecycleStatus::Resolved {
        let exists: bool = tx.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM cloud_conflict_lifecycle_entities
               WHERE tenant_id = ?1 AND project_id = ?2
                 AND entity_type = 'RESOLUTION' AND entity_id = ?3
             )",
            params![tenant_id, project_id, resolution.decision_id],
            |row| row.get(0),
        )?;
        if !exists {
            bail!("CORRUPT_STORE: resolved cloud conflict has no canonical resolution projection");
        }
        record_cloud_lifecycle_entity(
            tx,
            tenant_id,
            project_id,
            "RESOLUTION",
            &resolution.decision_id,
            &resolution.conflict_id,
            &context.alias.local_conflict_id,
            &resolution.resolver_agent_id,
            None,
            &serde_json::to_value(resolution)?,
            applied_seq,
            source_kind,
            applied_at,
        )?;
        return apply_cloud_conflict_transition(
            tx,
            &context,
            crate::protocol::ConflictStatusTransition {
                from: ConflictLifecycleStatus::Resolved,
                to: ConflictLifecycleStatus::Resolved,
            },
            applied_seq,
            source_kind,
            applied_at,
        );
    }
    let local_decision_exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM decisions WHERE id = ?1)",
        [&resolution.decision_id],
        |row| row.get(0),
    )?;
    if local_decision_exists {
        bail!(
            "CLOUD_ENTITY_COLLISION: canonical resolution {} conflicts with a local decision",
            resolution.decision_id
        );
    }
    let message_facts = load_cloud_coordination_message_facts(
        tx,
        tenant_id,
        project_id,
        &resolution.coordination_message_ids,
    )?;
    let approval_facts =
        load_cloud_resolution_approval_facts(tx, tenant_id, project_id, &resolution.approval_ids)?;
    let decision = plan_conflict_resolution(
        &context.facts,
        ResolveConflictSyncRequest {
            conflict_id: resolution.conflict_id.clone(),
            agent_id: resolution.resolver_agent_id.clone(),
            resolution: resolution.resolution.clone(),
            rationale: resolution.rationale.clone(),
            coordination_message_ids: resolution.coordination_message_ids.clone(),
            approval_ids: resolution.approval_ids.clone(),
        },
        &message_facts,
        &approval_facts,
    )
    .map_err(|error| anyhow::anyhow!("CLOUD_PROJECTION_INVALID: {}", error.message()))?;
    let plan = match decision {
        ConflictLifecyclePlan::Apply { plan } => plan,
        ConflictLifecyclePlan::NoOp { .. } => {
            bail!("CLOUD_PROJECTION_INVALID: duplicate resolution event reached a settled conflict")
        }
    };
    if plan.linked_intent_id != resolution.intent_id
        || plan.proposal_digest != resolution.proposal_digest
        || plan.resolution != resolution.resolution
        || plan.rationale != resolution.rationale
        || plan.coordination_message_ids != resolution.coordination_message_ids
        || plan.approval_ids != resolution.approval_ids
    {
        bail!("CLOUD_PROJECTION_INVALID: resolution does not match the shared lifecycle plan");
    }
    record_cloud_lifecycle_entity(
        tx,
        tenant_id,
        project_id,
        "RESOLUTION",
        &resolution.decision_id,
        &resolution.conflict_id,
        &context.alias.local_conflict_id,
        &resolution.resolver_agent_id,
        None,
        &serde_json::to_value(resolution)?,
        applied_seq,
        source_kind,
        applied_at,
    )?;
    apply_cloud_conflict_transition(
        tx,
        &context,
        plan.transition,
        applied_seq,
        source_kind,
        applied_at,
    )
}

fn load_cloud_coordination_message_facts(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    ids: &[String],
) -> Result<Vec<LinkedCoordinationMessageFact>> {
    ids.iter()
        .map(|id| {
            let canonical_json: String = tx
                .query_row(
                    "SELECT canonical_json FROM cloud_conflict_lifecycle_entities
                     WHERE tenant_id = ?1 AND project_id = ?2
                       AND entity_type = 'COORDINATION_MESSAGE' AND entity_id = ?3",
                    params![tenant_id, project_id, id],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "CLOUD_PROJECTION_MISSING_DEPENDENCY: resolution cites unknown message {id}"
                    )
                })?;
            let message: CoordinationMessage = serde_json::from_str(&canonical_json)
                .context("CORRUPT_STORE: cloud coordination projection is invalid")?;
            Ok(LinkedCoordinationMessageFact {
                message_id: message.id,
                conflict_id: message
                    .conflict_id
                    .context("CORRUPT_STORE: cloud coordination projection lost its conflict")?,
                author_agent_id: message.from_agent_id,
                recipient_agent_id: message.to_agent_id,
            })
        })
        .collect()
}

fn load_cloud_resolution_approval_facts(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    ids: &[String],
) -> Result<Vec<ConflictResolutionApprovalFact>> {
    ids.iter()
        .map(|id| {
            let canonical_json: String = tx
                .query_row(
                    "SELECT canonical_json FROM cloud_conflict_lifecycle_entities
                     WHERE tenant_id = ?1 AND project_id = ?2
                       AND entity_type = 'RESOLUTION_APPROVAL' AND entity_id = ?3",
                    params![tenant_id, project_id, id],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "CLOUD_PROJECTION_MISSING_DEPENDENCY: resolution cites unknown approval {id}"
                    )
                })?;
            let approval: ConflictResolutionApproval = serde_json::from_str(&canonical_json)
                .context("CORRUPT_STORE: cloud approval projection is invalid")?;
            Ok(ConflictResolutionApprovalFact {
                approval_id: approval.approval_id,
                conflict_id: approval.conflict_id,
                approver_agent_id: approval.approver_agent_id,
                proposal_digest: approval.proposal_digest,
            })
        })
        .collect()
}

fn require_cloud_lifecycle_entity(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    entity_type: &str,
    entity_id: &str,
) -> Result<()> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM cloud_conflict_lifecycle_entities
           WHERE tenant_id = ?1 AND project_id = ?2
             AND entity_type = ?3 AND entity_id = ?4
         )",
        params![tenant_id, project_id, entity_type, entity_id],
        |row| row.get(0),
    )?;
    if !exists {
        bail!(
            "CLOUD_PROJECTION_INVALID: settled conflict snapshot introduced unknown lifecycle entity {entity_id}"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_cloud_lifecycle_entity(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    entity_type: &str,
    entity_id: &str,
    cloud_conflict_id: &str,
    local_conflict_id: &str,
    actor_agent_id: &str,
    recipient_agent_id: Option<&str>,
    canonical: &Value,
    applied_seq: u64,
    source_kind: &str,
    applied_at: &str,
) -> Result<()> {
    let canonical_json = String::from_utf8(canonical_json_bytes(canonical)?)
        .context("serialize canonical cloud conflict lifecycle projection")?;
    type LifecycleEntityIdentity = (
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        u64,
    );
    let previous: Option<LifecycleEntityIdentity> = tx
        .query_row(
            "SELECT tenant_id, project_id, cloud_conflict_id, local_conflict_id,
                    actor_agent_id, recipient_agent_id, canonical_json, last_applied_seq
             FROM cloud_conflict_lifecycle_entities
             WHERE entity_type = ?1 AND entity_id = ?2",
            params![entity_type, entity_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    sqlite_u64(row.get(7)?, "lifecycle entity applied sequence")?,
                ))
            },
        )
        .optional()?;
    if let Some((
        previous_tenant,
        previous_project,
        previous_conflict,
        previous_local_conflict,
        previous_actor,
        previous_recipient,
        previous_json,
        previous_seq,
    )) = previous
    {
        if previous_tenant != tenant_id
            || previous_project != project_id
            || previous_conflict != cloud_conflict_id
            || previous_local_conflict != local_conflict_id
            || previous_actor != actor_agent_id
            || previous_recipient.as_deref() != recipient_agent_id
        {
            bail!("CLOUD_ENTITY_COLLISION: lifecycle entity {entity_id} belongs elsewhere");
        }
        if previous_json != canonical_json {
            bail!("CLOUD_REPLAY_MISMATCH: lifecycle entity {entity_id} changed after projection");
        }
        if previous_seq > applied_seq {
            bail!("CLOUD_PROJECTION_ROLLBACK: lifecycle entity projection moved backwards");
        }
        tx.execute(
            "UPDATE cloud_conflict_lifecycle_entities
             SET last_applied_seq = ?3, source_kind = ?4, last_applied_at = ?5
             WHERE entity_type = ?1 AND entity_id = ?2",
            params![
                entity_type,
                entity_id,
                sqlite_i64(applied_seq, "lifecycle applied sequence")?,
                source_kind,
                applied_at,
            ],
        )?;
        return Ok(());
    }
    tx.execute(
        "INSERT INTO cloud_conflict_lifecycle_entities(
           tenant_id, project_id, entity_type, entity_id, cloud_conflict_id,
           local_conflict_id, actor_agent_id, recipient_agent_id, canonical_json,
           first_applied_seq, last_applied_seq, source_kind, first_applied_at,
           last_applied_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12, ?12)",
        params![
            tenant_id,
            project_id,
            entity_type,
            entity_id,
            cloud_conflict_id,
            local_conflict_id,
            actor_agent_id,
            recipient_agent_id,
            canonical_json,
            sqlite_i64(applied_seq, "lifecycle applied sequence")?,
            source_kind,
            applied_at,
        ],
    )?;
    Ok(())
}

fn apply_cloud_conflict_transition(
    tx: &Transaction<'_>,
    context: &ProjectedConflictLifecycle,
    transition: crate::protocol::ConflictStatusTransition,
    applied_seq: u64,
    source_kind: &str,
    applied_at: &str,
) -> Result<()> {
    if context.facts.status != transition.from {
        bail!("CLOUD_PROJECTION_INVALID: conflict transition does not start at local state");
    }
    if transition.from != transition.to {
        let changed = tx.execute(
            "UPDATE conflicts SET status = ?2 WHERE id = ?1 AND status = ?3",
            params![
                context.alias.local_conflict_id,
                conflict_lifecycle_status_text(transition.to),
                conflict_lifecycle_status_text(transition.from),
            ],
        )?;
        if changed != 1 {
            bail!("CLOUD_PROJECTION_STATE_RACE: conflict lifecycle changed during projection");
        }
        let mut projected = context.local.clone();
        projected.status = conflict_lifecycle_status_text(transition.to).to_string();
        Store::upsert_node(
            tx,
            "Conflict",
            &projected.id,
            &projected.explanation,
            &serde_json::to_value(&projected)?,
        )?;
    }
    if context.alias.last_applied_seq > applied_seq {
        bail!("CLOUD_PROJECTION_ROLLBACK: conflict lifecycle projection moved backwards");
    }
    tx.execute(
        "UPDATE cloud_conflict_aliases
         SET last_applied_seq = ?4, source_kind = ?5, last_applied_at = ?6
         WHERE tenant_id = ?1 AND project_id = ?2 AND cloud_conflict_id = ?3",
        params![
            context.alias.tenant_id,
            context.alias.project_id,
            context.alias.cloud_conflict_id,
            sqlite_i64(applied_seq, "conflict lifecycle applied sequence")?,
            source_kind,
            applied_at,
        ],
    )?;
    Ok(())
}

fn apply_snapshot_projection_entities(
    tx: &Transaction<'_>,
    snapshot: &ProjectSnapshot,
    applied_at: &str,
) -> Result<()> {
    let mut unsupported = Vec::new();
    if !snapshot.projections.claims.is_empty() {
        unsupported.push("claims");
    }
    if !unsupported.is_empty() {
        bail!(
            "CLOUD_UNSUPPORTED_SNAPSHOT_PROJECTION: signed snapshot contains unsupported nonempty projection classes: {}",
            unsupported.join(", ")
        );
    }
    for observation in &snapshot.projections.provider_observations {
        validate_projection_timestamp(&observation.received_at, "provider received_at")?;
        let observation_payload = ProjectedProviderObservation {
            observation_id: observation.observation_id.clone(),
            provider: observation.provider.clone(),
            kind: observation.kind.clone(),
            subject: observation.subject.clone(),
            data: observation.data.clone(),
            assurance: observation.assurance.clone(),
            observed_at: observation.observed_at.clone(),
        };
        project_provider_observation(
            tx,
            &snapshot.tenant_id,
            &snapshot.project_id,
            &observation_payload,
            observation.event_seq,
            snapshot.head_seq,
            "SNAPSHOT",
            applied_at,
        )?;
    }
    for agent in &snapshot.projections.agents {
        project_agent(
            tx,
            &snapshot.project_id,
            &snapshot.tenant_id,
            agent,
            snapshot.head_seq,
            "SNAPSHOT",
            applied_at,
        )?;
    }
    for intent in &snapshot.projections.intents {
        project_intent(
            tx,
            &snapshot.project_id,
            &snapshot.tenant_id,
            intent,
            snapshot.head_seq,
            "SNAPSHOT",
            applied_at,
        )?;
    }
    for conflict in &snapshot.projections.conflicts {
        if !matches!(
            conflict.status.as_str(),
            "OPEN" | "COORDINATING" | "RESOLVED"
        ) {
            bail!(
                "CLOUD_UNSUPPORTED_CONFLICT_LIFECYCLE: snapshot conflict {} has no portable terminal evidence",
                conflict.id
            );
        }
        if conflict.previously_settled {
            bail!(
                "CLOUD_UNSUPPORTED_CONFLICT_LIFECYCLE: snapshot conflict {} contains unsupported prior-settlement history",
                conflict.id
            );
        }
        let mut identity = conflict.clone();
        identity.status = "OPEN".to_string();
        if let Some(alias) = load_conflict_alias_by_cloud_id(tx, &identity.id)? {
            if alias.tenant_id != snapshot.tenant_id || alias.project_id != snapshot.project_id {
                bail!("CLOUD_ENTITY_COLLISION: snapshot conflict belongs to another project");
            }
            let stored: Conflict = serde_json::from_str(&alias.canonical_json)
                .context("CORRUPT_STORE: cloud conflict alias canonical payload is invalid")?;
            if canonical_json_bytes(&serde_json::to_value(stored)?)?
                != canonical_json_bytes(&serde_json::to_value(&identity)?)?
            {
                bail!("CLOUD_REPLAY_MISMATCH: snapshot changed a conflict's finding identity");
            }
        } else {
            project_conflict(
                tx,
                &snapshot.project_id,
                &snapshot.tenant_id,
                &identity,
                None,
                snapshot.head_seq,
                "SNAPSHOT",
                applied_at,
            )?;
        }
    }
    for message in &snapshot.projections.coordination_messages {
        project_coordination_message(
            tx,
            &snapshot.tenant_id,
            &snapshot.project_id,
            message,
            None,
            snapshot.head_seq,
            "SNAPSHOT",
            applied_at,
        )?;
    }
    for approval in &snapshot.projections.conflict_resolution_approvals {
        project_conflict_resolution_approval(
            tx,
            &snapshot.tenant_id,
            &snapshot.project_id,
            approval,
            None,
            snapshot.head_seq,
            "SNAPSHOT",
            applied_at,
        )?;
    }
    for resolution in &snapshot.projections.conflict_resolutions {
        let conflict = snapshot
            .projections
            .conflicts
            .iter()
            .find(|conflict| conflict.id == resolution.conflict_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "CLOUD_PROJECTION_MISSING_DEPENDENCY: resolution references a conflict absent from its snapshot"
                )
            })?;
        project_conflict_resolution(
            tx,
            &snapshot.tenant_id,
            &snapshot.project_id,
            conflict,
            resolution,
            snapshot.head_seq,
            "SNAPSHOT",
            applied_at,
        )?;
    }
    for conflict in &snapshot.projections.conflicts {
        let projected = projected_conflict_lifecycle(
            tx,
            &snapshot.tenant_id,
            &snapshot.project_id,
            &conflict.id,
        )?;
        if projected.local.status != conflict.status {
            bail!(
                "CLOUD_PROJECTION_INVALID: snapshot conflict {} status lacks matching lifecycle evidence",
                conflict.id
            );
        }
    }
    Ok(())
}

fn project_agent(
    tx: &Transaction<'_>,
    project_id: &str,
    tenant_id: &str,
    agent: &Agent,
    applied_seq: u64,
    source_kind: &str,
    applied_at: &str,
) -> Result<()> {
    validate_projection_entity_id(&agent.id, "agt_", "agent id")?;
    if agent.name.trim().is_empty() || agent.name.trim() != agent.name {
        bail!("CLOUD_PROJECTION_INVALID: canonical agent name must be non-empty and trimmed");
    }
    validate_projection_timestamp(&agent.registered_at, "agent registered_at")?;
    validate_projection_entity_scope(tx, project_id, "Agent", &agent.id)?;
    let existing: Option<(String, Option<String>, String)> = tx
        .query_row(
            "SELECT name, model, capabilities_json FROM agents WHERE id = ?1",
            [&agent.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let previous_provenance = projection_provenance(tx, project_id, "Agent", &agent.id)?;
    let provenance = match (&existing, previous_provenance.as_deref()) {
        (None, Some(_)) => bail!("CORRUPT_STORE: projected agent provenance has no typed row"),
        (Some(_), Some(value)) => value.to_string(),
        (Some(_), None) => "LOCAL_RECONCILED".to_string(),
        (None, None) => "CLOUD_ONLY".to_string(),
    };
    if let Some((name, model, capabilities_json)) = &existing {
        let capabilities: Vec<String> = serde_json::from_str(capabilities_json)
            .context("CORRUPT_STORE: decode local agent capabilities")?;
        if name != &agent.name || model != &agent.model || capabilities != agent.capabilities {
            bail!(
                "CLOUD_ENTITY_COLLISION: canonical agent {} conflicts with an existing local row",
                agent.id
            );
        }
        tx.execute(
            "UPDATE agents
             SET name = ?2, model = ?3, capabilities_json = ?4,
                 worktree = COALESCE(worktree, ?5),
                 git_branch = COALESCE(git_branch, ?6),
                 git_head = COALESCE(git_head, ?7),
                 status = ?8, registered_at = ?9
             WHERE id = ?1",
            params![
                agent.id,
                agent.name,
                agent.model,
                serde_json::to_string(&agent.capabilities)?,
                agent.worktree,
                agent.git_branch,
                agent.git_head,
                agent.status,
                agent.registered_at,
            ],
        )?;
    } else {
        tx.execute(
            "INSERT INTO agents(
               id, name, model, capabilities_json, worktree, git_branch, git_head,
               status, registered_at, last_seen_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            params![
                agent.id,
                agent.name,
                agent.model,
                serde_json::to_string(&agent.capabilities)?,
                agent.worktree,
                agent.git_branch,
                agent.git_head,
                agent.status,
                agent.registered_at,
            ],
        )?;
    }
    let graph_data = if provenance == "CLOUD_ONLY" {
        serde_json::to_value(agent)?
    } else {
        json!({})
    };
    Store::upsert_node(tx, "Agent", &agent.id, &agent.name, &graph_data)?;
    record_projection_entity(
        tx,
        project_id,
        tenant_id,
        "Agent",
        &agent.id,
        &provenance,
        applied_seq,
        source_kind,
        &serde_json::to_value(agent)?,
        applied_at,
    )
}

fn project_intent(
    tx: &Transaction<'_>,
    project_id: &str,
    tenant_id: &str,
    intent: &Intent,
    applied_seq: u64,
    source_kind: &str,
    applied_at: &str,
) -> Result<()> {
    validate_projection_entity_id(&intent.id, "int_", "intent id")?;
    validate_projection_entity_id(&intent.agent_id, "agt_", "intent agent id")?;
    validate_projection_entity_id(&intent.task_id, "tsk_", "intent task id")?;
    if intent.task.trim().is_empty()
        || intent.task.trim() != intent.task
        || intent.summary.trim().is_empty()
        || intent.summary.trim() != intent.summary
    {
        bail!("CLOUD_PROJECTION_INVALID: canonical task and summary must be non-empty and trimmed");
    }
    if !intent.metadata.is_object() || intent.open_conflicts.is_some() {
        bail!(
            "CLOUD_PROJECTION_INVALID: canonical intent metadata must be an object and open_conflicts must be absent"
        );
    }
    validate_projection_timestamp(&intent.created_at, "intent created_at")?;
    validate_projection_timestamp(&intent.updated_at, "intent updated_at")?;
    let normalized_scopes = normalize_publish_scopes(intent.scopes.clone())
        .context("CLOUD_PROJECTION_INVALID: canonical intent scopes are invalid")?;
    if serde_json::to_value(&normalized_scopes)? != serde_json::to_value(&intent.scopes)? {
        bail!("CLOUD_PROJECTION_INVALID: canonical intent scopes are not normalized");
    }
    let agent_exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ?1)",
        [&intent.agent_id],
        |row| row.get(0),
    )?;
    if !agent_exists {
        bail!(
            "CLOUD_PROJECTION_MISSING_DEPENDENCY: intent {} references unapplied agent {}",
            intent.id,
            intent.agent_id
        );
    }
    project_task(
        tx,
        project_id,
        tenant_id,
        intent,
        applied_seq,
        source_kind,
        applied_at,
    )?;
    validate_projection_entity_scope(tx, project_id, "Intent", &intent.id)?;
    let existing: Option<(String, String, String, String, String)> = tx
        .query_row(
            "SELECT agent_id, task_id, summary, scopes_json, depends_on_json
             FROM intents WHERE id = ?1",
            [&intent.id],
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
    let (status, updated_at) = reconciled_intent_lifecycle(tx, project_id, intent)?;
    let previous_provenance = projection_provenance(tx, project_id, "Intent", &intent.id)?;
    let provenance = match (&existing, previous_provenance.as_deref()) {
        (None, Some(_)) => bail!("CORRUPT_STORE: projected intent provenance has no typed row"),
        (Some(_), Some(value)) => value.to_string(),
        (Some(_), None) => "LOCAL_RECONCILED".to_string(),
        (None, None) => "CLOUD_ONLY".to_string(),
    };
    if let Some((agent_id, task_id, summary, scopes_json, depends_on_json)) = &existing {
        let local_scopes: Value = serde_json::from_str(scopes_json)
            .context("CORRUPT_STORE: decode local intent scopes")?;
        let local_depends_on: Value = serde_json::from_str(depends_on_json)
            .context("CORRUPT_STORE: decode local intent dependencies")?;
        if agent_id != &intent.agent_id
            || task_id != &intent.task_id
            || summary != &intent.summary
            || local_scopes != serde_json::to_value(&intent.scopes)?
            || local_depends_on != serde_json::to_value(&intent.depends_on)?
        {
            bail!(
                "CLOUD_ENTITY_COLLISION: canonical intent {} conflicts with an existing local row",
                intent.id
            );
        }
        if provenance == "CLOUD_ONLY" {
            tx.execute(
                "UPDATE intents
                 SET summary = ?2, rationale = ?3, scopes_json = ?4,
                     depends_on_json = ?5, metadata_json = ?6, status = ?7,
                     created_at = ?8, updated_at = ?9
                 WHERE id = ?1",
                params![
                    intent.id,
                    intent.summary,
                    intent.rationale,
                    serde_json::to_string(&intent.scopes)?,
                    serde_json::to_string(&intent.depends_on)?,
                    serde_json::to_string(&intent.metadata)?,
                    status,
                    intent.created_at,
                    updated_at,
                ],
            )?;
        } else {
            // The public canonical fields advance while local-only private
            // rationale and metadata remain in the reconciled attempted row.
            tx.execute(
                "UPDATE intents
                 SET summary = ?2, status = ?3, created_at = ?4, updated_at = ?5
                 WHERE id = ?1",
                params![
                    intent.id,
                    intent.summary,
                    status,
                    intent.created_at,
                    updated_at,
                ],
            )?;
        }
    } else {
        tx.execute(
            "INSERT INTO intents(
               id, agent_id, task_id, summary, rationale, scopes_json,
               depends_on_json, metadata_json, status, created_at, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                intent.id,
                intent.agent_id,
                intent.task_id,
                intent.summary,
                intent.rationale,
                serde_json::to_string(&intent.scopes)?,
                serde_json::to_string(&intent.depends_on)?,
                serde_json::to_string(&intent.metadata)?,
                intent.status,
                intent.created_at,
                intent.updated_at,
            ],
        )?;
        for scope in &intent.scopes {
            tx.execute(
                "INSERT INTO intent_scopes(
                   intent_id, scope_kind, scope_key, canonical_scope, precise_scope,
                   operation, operation_inferred
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    intent.id,
                    scope.scope.kind,
                    scope.scope.key,
                    scope.scope.canonical(),
                    scope.scope.precise(),
                    scope.operation.as_str(),
                    scope.inferred,
                ],
            )?;
        }
    }
    let graph_data = if provenance == "CLOUD_ONLY" {
        serde_json::to_value(intent)?
    } else {
        json!({})
    };
    let agent_node =
        Store::upsert_node(tx, "Agent", &intent.agent_id, &intent.agent_id, &json!({}))?;
    let task_node = Store::upsert_node(
        tx,
        "Task",
        &intent.task_id,
        &intent.task,
        &json!({
            "task": intent.task
        }),
    )?;
    let intent_node = Store::upsert_node(tx, "Intent", &intent.id, &intent.summary, &graph_data)?;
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
    record_projection_entity(
        tx,
        project_id,
        tenant_id,
        "Intent",
        &intent.id,
        &provenance,
        applied_seq,
        source_kind,
        &serde_json::to_value(intent)?,
        applied_at,
    )
}

/// The status and activity time an intent has once Cloud's copy is applied.
///
/// Claiming, starting, finishing and discarding work are not published to
/// Cloud, so its copy can be older than the row here: replaying a publication
/// must not turn discarded or finished work back into a fresh intent. Cloud's
/// status is taken only where nothing here has changed the one Cloud last
/// gave, which for an intent not yet synced is the `INTENT` it was published
/// with. Activity never moves backwards, because how long work has been quiet
/// decides whether it counts as stopped.
fn reconciled_intent_lifecycle(
    tx: &Transaction<'_>,
    project_id: &str,
    canonical: &Intent,
) -> Result<(String, String)> {
    let local: Option<(String, String, String)> = tx
        .query_row(
            "SELECT i.status, i.updated_at,
                    COALESCE(json_extract(e.canonical_json, '$.status'), 'INTENT')
             FROM intents i
             LEFT JOIN cloud_projection_entities e
               ON e.project_id = ?2 AND e.entity_type = 'Intent' AND e.entity_id = i.id
             WHERE i.id = ?1",
            params![canonical.id, project_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((status, updated_at, last_from_cloud)) = local else {
        return Ok((canonical.status.clone(), canonical.updated_at.clone()));
    };
    if status != last_from_cloud {
        return Ok((status, updated_at));
    }
    let local_is_later = DateTime::parse_from_rfc3339(&updated_at)
        .context("CORRUPT_STORE: local intent updated_at is not RFC3339")?
        > DateTime::parse_from_rfc3339(&canonical.updated_at)
            .context("CLOUD_PROJECTION_INVALID: intent updated_at is not RFC3339")?;
    let updated_at = if local_is_later {
        updated_at
    } else {
        canonical.updated_at.clone()
    };
    Ok((canonical.status.clone(), updated_at))
}

#[derive(Debug)]
struct ConflictAliasRow {
    tenant_id: String,
    project_id: String,
    cloud_conflict_id: String,
    local_conflict_id: String,
    provenance: String,
    source_intent_id: String,
    target_intent_id: String,
    kind: String,
    scope_identity: String,
    last_applied_seq: u64,
    canonical_json: String,
}

#[allow(clippy::too_many_arguments)]
fn project_conflict(
    tx: &Transaction<'_>,
    project_id: &str,
    tenant_id: &str,
    conflict: &Conflict,
    actor_id: Option<&str>,
    applied_seq: u64,
    source_kind: &str,
    applied_at: &str,
) -> Result<()> {
    validate_projection_entity_id(&conflict.id, "cfl_", "conflict id")?;
    if !matches!(
        conflict.kind.as_str(),
        "destructive_vs_additive"
            | "divergent_rewrite"
            | "shared_contract"
            | "duplicate_work"
            | "overlapping_claim"
            | "changed_dependency"
    ) {
        bail!(
            "CLOUD_PROJECTION_INVALID: conflict {} has an unsupported kind",
            conflict.id
        );
    }
    if !matches!(conflict.severity.as_str(), "MEDIUM" | "HIGH") {
        bail!(
            "CLOUD_PROJECTION_INVALID: conflict {} has an unsupported severity",
            conflict.id
        );
    }
    if !conflict.score.is_finite() || !(0.0..=1.0).contains(&conflict.score) {
        bail!(
            "CLOUD_PROJECTION_INVALID: conflict {} score must be finite and between zero and one",
            conflict.id
        );
    }
    if conflict.status != "OPEN" || conflict.previously_settled {
        bail!(
            "CLOUD_UNSUPPORTED_CONFLICT_LIFECYCLE: conflict {} is not a fresh OPEN lifecycle",
            conflict.id
        );
    }
    if conflict.explanation.trim().is_empty()
        || conflict.explanation.trim() != conflict.explanation
        || conflict.suggestion.trim().is_empty()
        || conflict.suggestion.trim() != conflict.suggestion
        || !conflict.evidence.is_object()
    {
        bail!(
            "CLOUD_PROJECTION_INVALID: conflict {} has invalid explanation, suggestion, or evidence",
            conflict.id
        );
    }
    validate_projection_timestamp(&conflict.detected_at, "conflict detected_at")?;
    let source_intent_id = conflict.source_intent_id.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "CLOUD_PROJECTION_INVALID: conflict {} must name a source intent",
            conflict.id
        )
    })?;
    validate_projection_entity_id(source_intent_id, "int_", "conflict source intent id")?;
    validate_projection_entity_id(
        &conflict.target_intent_id,
        "int_",
        "conflict target intent id",
    )?;
    if source_intent_id == conflict.target_intent_id {
        bail!(
            "CLOUD_PROJECTION_INVALID: conflict {} cannot reference the same intent twice",
            conflict.id
        );
    }
    if let Some(scope) = conflict.scope.as_ref() {
        let normalized = scope
            .normalized()
            .context("CLOUD_PROJECTION_INVALID: conflict scope is invalid")?;
        if &normalized != scope {
            bail!(
                "CLOUD_PROJECTION_INVALID: conflict {} scope is not normalized",
                conflict.id
            );
        }
    }

    let finding = ConflictFinding {
        kind: conflict.kind.clone(),
        severity: conflict.severity.clone(),
        score: conflict.score,
        source_intent_id: conflict.source_intent_id.clone(),
        target_intent_id: conflict.target_intent_id.clone(),
        scope: conflict.scope.clone(),
        explanation: conflict.explanation.clone(),
        suggestion: conflict.suggestion.clone(),
        evidence: conflict.evidence.clone(),
    };
    let planned = plan_conflict_lifecycle(finding.clone());
    if planned.finding != finding {
        bail!(
            "CLOUD_PROJECTION_INVALID: conflict {} lifecycle orientation is not canonical",
            conflict.id
        );
    }
    let scope_identity = planned.identity.scope_identity;

    let source_agent = projected_intent_agent(tx, project_id, tenant_id, source_intent_id)?;
    let target_agent =
        projected_intent_agent(tx, project_id, tenant_id, &conflict.target_intent_id)?;
    if let Some(actor_id) = actor_id {
        validate_projection_entity_id(actor_id, "agt_", "conflict actor id")?;
        if actor_id != source_agent && actor_id != target_agent {
            bail!(
                "CLOUD_PROJECTION_INVALID: conflict.detected actor must own one referenced intent"
            );
        }
    }

    let canonical = serde_json::to_value(conflict)?;
    let canonical_json = String::from_utf8(canonical_json_bytes(&canonical)?)
        .context("serialize canonical conflict projection")?;
    let by_cloud_id = load_conflict_alias_by_cloud_id(tx, &conflict.id)?;
    if let Some(alias) = by_cloud_id.as_ref() {
        validate_conflict_alias_scope(
            alias,
            tenant_id,
            project_id,
            source_intent_id,
            &conflict.target_intent_id,
            &conflict.kind,
            &scope_identity,
        )?;
    }
    let by_lifecycle = load_conflict_alias_by_lifecycle(
        tx,
        tenant_id,
        project_id,
        source_intent_id,
        &conflict.target_intent_id,
        &conflict.kind,
        &scope_identity,
    )?;
    if let Some(alias) = by_lifecycle.as_ref() {
        if alias.cloud_conflict_id != conflict.id {
            bail!(
                "CLOUD_CONFLICT_IDENTITY_COLLISION: lifecycle is already bound to cloud conflict {} instead of {}",
                alias.cloud_conflict_id,
                conflict.id
            );
        }
    }

    let local_by_lifecycle = load_conflict_by_lifecycle(
        tx,
        source_intent_id,
        &conflict.target_intent_id,
        &conflict.kind,
        &scope_identity,
    )?;
    let (local_conflict_id, provenance) = match (by_cloud_id.as_ref(), local_by_lifecycle) {
        (Some(alias), Some(local)) => {
            if alias.local_conflict_id != local.id {
                bail!("CORRUPT_STORE: cloud conflict alias points away from its local lifecycle");
            }
            ensure_conflict_semantic_equivalence(&local, conflict, alias.provenance.as_str())?;
            (alias.local_conflict_id.clone(), alias.provenance.clone())
        }
        (Some(_), None) => {
            bail!("CORRUPT_STORE: cloud conflict alias has no matching local lifecycle")
        }
        (None, Some(local)) => {
            if let Some(colliding) = load_conflict_by_id(tx, &conflict.id)? {
                if colliding.id != local.id {
                    bail!(
                        "CLOUD_ENTITY_COLLISION: canonical conflict {} names a different local lifecycle",
                        conflict.id
                    );
                }
            }
            ensure_conflict_semantic_equivalence(&local, conflict, "LOCAL_RECONCILED")?;
            (local.id, "LOCAL_RECONCILED".to_string())
        }
        (None, None) => {
            if load_conflict_by_id(tx, &conflict.id)?.is_some() {
                bail!(
                    "CLOUD_ENTITY_COLLISION: canonical conflict {} conflicts with an existing local row",
                    conflict.id
                );
            }
            tx.execute(
                "INSERT INTO conflicts(
                   id, kind, severity, score, source_intent_id, target_intent_id,
                   scope_json, scope_identity, explanation, suggestion, evidence_json,
                   status, detected_at
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    conflict.id,
                    conflict.kind,
                    conflict.severity,
                    conflict.score,
                    conflict.source_intent_id,
                    conflict.target_intent_id,
                    serde_json::to_string(&conflict.scope)?,
                    scope_identity,
                    conflict.explanation,
                    conflict.suggestion,
                    serde_json::to_string(&conflict.evidence)?,
                    conflict.status,
                    conflict.detected_at,
                ],
            )?;
            (conflict.id.clone(), "CLOUD_ONLY".to_string())
        }
    };

    let local = load_conflict_by_id(tx, &local_conflict_id)?
        .context("CORRUPT_STORE: projected conflict row disappeared")?;
    let mut graph_conflict = local.clone();
    graph_conflict.previously_settled = false;
    let conflict_node = Store::upsert_node(
        tx,
        "Conflict",
        &local.id,
        &local.explanation,
        &serde_json::to_value(&graph_conflict)?,
    )?;
    let source_node =
        Store::upsert_node(tx, "Intent", source_intent_id, source_intent_id, &json!({}))?;
    Store::link_nodes(tx, &source_node, &conflict_node, "HAS_CONFLICT", &json!({}))?;
    let target_node = Store::upsert_node(
        tx,
        "Intent",
        &conflict.target_intent_id,
        &conflict.target_intent_id,
        &json!({}),
    )?;
    Store::link_nodes(
        tx,
        &conflict_node,
        &target_node,
        "CONFLICTS_WITH",
        &json!({}),
    )?;

    record_conflict_alias(
        tx,
        tenant_id,
        project_id,
        &conflict.id,
        &local_conflict_id,
        &provenance,
        source_intent_id,
        &conflict.target_intent_id,
        &conflict.kind,
        &scope_identity,
        applied_seq,
        source_kind,
        &canonical_json,
        applied_at,
    )
}

fn projected_intent_agent(
    tx: &Transaction<'_>,
    project_id: &str,
    tenant_id: &str,
    intent_id: &str,
) -> Result<String> {
    tx.query_row(
        "SELECT intent.agent_id
         FROM intents intent
         JOIN cloud_projection_entities projected
           ON projected.entity_type = 'Intent'
          AND projected.entity_id = intent.id
          AND projected.project_id = ?1
          AND projected.tenant_id = ?2
         WHERE intent.id = ?3",
        params![project_id, tenant_id, intent_id],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| {
        anyhow::anyhow!(
            "CLOUD_PROJECTION_MISSING_DEPENDENCY: conflict references unapplied intent {intent_id}"
        )
    })
}

fn load_conflict_by_id(tx: &Transaction<'_>, id: &str) -> Result<Option<Conflict>> {
    tx.query_row(
        "SELECT id, kind, severity, score, source_intent_id, target_intent_id,
                scope_json, explanation, suggestion, evidence_json, status, detected_at
         FROM conflicts WHERE id = ?1",
        [id],
        conflict_from_row,
    )
    .optional()
    .map_err(Into::into)
}

fn load_conflict_by_lifecycle(
    tx: &Transaction<'_>,
    source_intent_id: &str,
    target_intent_id: &str,
    kind: &str,
    scope_identity: &str,
) -> Result<Option<Conflict>> {
    tx.query_row(
        "SELECT id, kind, severity, score, source_intent_id, target_intent_id,
                scope_json, explanation, suggestion, evidence_json, status, detected_at
         FROM conflicts
         WHERE source_intent_id = ?1 AND target_intent_id = ?2
           AND kind = ?3 AND scope_identity = ?4",
        params![source_intent_id, target_intent_id, kind, scope_identity],
        conflict_from_row,
    )
    .optional()
    .map_err(Into::into)
}

fn conflict_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Conflict> {
    let scope_json: Option<String> = row.get(6)?;
    let scope = scope_json
        .map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?
        .flatten();
    let evidence_json: String = row.get(9)?;
    let evidence = serde_json::from_str(&evidence_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(Conflict {
        id: row.get(0)?,
        kind: row.get(1)?,
        severity: row.get(2)?,
        score: row.get(3)?,
        source_intent_id: row.get(4)?,
        target_intent_id: row.get(5)?,
        scope,
        explanation: row.get(7)?,
        suggestion: row.get(8)?,
        evidence,
        status: row.get(10)?,
        detected_at: row.get(11)?,
        previously_settled: false,
    })
}

fn ensure_conflict_semantic_equivalence(
    local: &Conflict,
    canonical: &Conflict,
    provenance: &str,
) -> Result<()> {
    let equivalent = local.kind == canonical.kind
        && local.severity == canonical.severity
        && local.score == canonical.score
        && local.source_intent_id == canonical.source_intent_id
        && local.target_intent_id == canonical.target_intent_id
        && local.scope == canonical.scope
        && local.explanation == canonical.explanation
        && local.suggestion == canonical.suggestion
        && local.evidence == canonical.evidence
        && local.status == canonical.status
        && (provenance == "LOCAL_RECONCILED" || local.detected_at == canonical.detected_at);
    if !equivalent {
        bail!(
            "CLOUD_CONFLICT_SEMANTIC_MISMATCH: canonical conflict {} does not match local lifecycle {}",
            canonical.id,
            local.id
        );
    }
    Ok(())
}

fn load_conflict_alias_by_cloud_id(
    tx: &Transaction<'_>,
    cloud_conflict_id: &str,
) -> Result<Option<ConflictAliasRow>> {
    tx.query_row(
        "SELECT tenant_id, project_id, cloud_conflict_id, local_conflict_id, provenance,
                source_intent_id, target_intent_id, kind, scope_identity,
                last_applied_seq, canonical_json
         FROM cloud_conflict_aliases WHERE cloud_conflict_id = ?1",
        [cloud_conflict_id],
        conflict_alias_from_row,
    )
    .optional()
    .map_err(Into::into)
}

fn load_conflict_alias_by_lifecycle(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    source_intent_id: &str,
    target_intent_id: &str,
    kind: &str,
    scope_identity: &str,
) -> Result<Option<ConflictAliasRow>> {
    tx.query_row(
        "SELECT tenant_id, project_id, cloud_conflict_id, local_conflict_id, provenance,
                source_intent_id, target_intent_id, kind, scope_identity,
                last_applied_seq, canonical_json
         FROM cloud_conflict_aliases
         WHERE tenant_id = ?1 AND project_id = ?2 AND source_intent_id = ?3
           AND target_intent_id = ?4 AND kind = ?5 AND scope_identity = ?6",
        params![
            tenant_id,
            project_id,
            source_intent_id,
            target_intent_id,
            kind,
            scope_identity
        ],
        conflict_alias_from_row,
    )
    .optional()
    .map_err(Into::into)
}

fn conflict_alias_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConflictAliasRow> {
    Ok(ConflictAliasRow {
        tenant_id: row.get(0)?,
        project_id: row.get(1)?,
        cloud_conflict_id: row.get(2)?,
        local_conflict_id: row.get(3)?,
        provenance: row.get(4)?,
        source_intent_id: row.get::<_, Option<String>>(5)?.ok_or_else(|| {
            rusqlite::Error::InvalidColumnType(
                5,
                "source_intent_id".to_string(),
                rusqlite::types::Type::Null,
            )
        })?,
        target_intent_id: row.get(6)?,
        kind: row.get(7)?,
        scope_identity: row.get(8)?,
        last_applied_seq: sqlite_u64(row.get(9)?, "conflict alias applied sequence")?,
        canonical_json: row.get(10)?,
    })
}

#[allow(clippy::too_many_arguments)]
fn validate_conflict_alias_scope(
    alias: &ConflictAliasRow,
    tenant_id: &str,
    project_id: &str,
    source_intent_id: &str,
    target_intent_id: &str,
    kind: &str,
    scope_identity: &str,
) -> Result<()> {
    if alias.tenant_id != tenant_id || alias.project_id != project_id {
        bail!(
            "CLOUD_ENTITY_COLLISION: conflict {} is already bound to another cloud project",
            alias.cloud_conflict_id
        );
    }
    if alias.source_intent_id != source_intent_id
        || alias.target_intent_id != target_intent_id
        || alias.kind != kind
        || alias.scope_identity != scope_identity
    {
        bail!(
            "CLOUD_REPLAY_MISMATCH: conflict {} changed its stable lifecycle identity",
            alias.cloud_conflict_id
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_conflict_alias(
    tx: &Transaction<'_>,
    tenant_id: &str,
    project_id: &str,
    cloud_conflict_id: &str,
    local_conflict_id: &str,
    provenance: &str,
    source_intent_id: &str,
    target_intent_id: &str,
    kind: &str,
    scope_identity: &str,
    applied_seq: u64,
    source_kind: &str,
    canonical_json: &str,
    applied_at: &str,
) -> Result<()> {
    let previous = load_conflict_alias_by_cloud_id(tx, cloud_conflict_id)?;
    if let Some(previous) = previous {
        validate_conflict_alias_scope(
            &previous,
            tenant_id,
            project_id,
            source_intent_id,
            target_intent_id,
            kind,
            scope_identity,
        )?;
        if previous.local_conflict_id != local_conflict_id || previous.provenance != provenance {
            bail!("CORRUPT_STORE: cloud conflict alias binding changed");
        }
        if previous.last_applied_seq > applied_seq {
            bail!("CLOUD_PROJECTION_ROLLBACK: conflict projection moved backwards");
        }
        if previous.canonical_json != canonical_json {
            bail!(
                "CLOUD_REPLAY_MISMATCH: canonical conflict changed after its lifecycle was projected"
            );
        }
        tx.execute(
            "UPDATE cloud_conflict_aliases
             SET last_applied_seq = ?4, source_kind = ?5, last_applied_at = ?6
             WHERE tenant_id = ?1 AND project_id = ?2 AND cloud_conflict_id = ?3",
            params![
                tenant_id,
                project_id,
                cloud_conflict_id,
                sqlite_i64(applied_seq, "conflict applied sequence")?,
                source_kind,
                applied_at,
            ],
        )?;
        return Ok(());
    }
    tx.execute(
        "INSERT INTO cloud_conflict_aliases(
           tenant_id, project_id, cloud_conflict_id, local_conflict_id, provenance,
           source_intent_id, target_intent_id, kind, scope_identity,
           first_applied_seq, last_applied_seq, source_kind, canonical_json,
           first_applied_at, last_applied_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12, ?13, ?13)",
        params![
            tenant_id,
            project_id,
            cloud_conflict_id,
            local_conflict_id,
            provenance,
            source_intent_id,
            target_intent_id,
            kind,
            scope_identity,
            sqlite_i64(applied_seq, "conflict applied sequence")?,
            source_kind,
            canonical_json,
            applied_at,
        ],
    )?;
    Ok(())
}

fn project_task(
    tx: &Transaction<'_>,
    project_id: &str,
    tenant_id: &str,
    intent: &Intent,
    applied_seq: u64,
    source_kind: &str,
    applied_at: &str,
) -> Result<()> {
    validate_projection_entity_scope(tx, project_id, "Task", &intent.task_id)?;
    let task_key = format!("{:x}", Sha256::digest(intent.task.as_bytes()));
    let existing: Option<(String, String)> = tx
        .query_row(
            "SELECT task_key, title FROM tasks WHERE id = ?1",
            [&intent.task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let conflicting_id: Option<String> = tx
        .query_row(
            "SELECT id FROM tasks WHERE task_key = ?1 AND id <> ?2",
            params![task_key, intent.task_id],
            |row| row.get(0),
        )
        .optional()?;
    if conflicting_id.is_some() {
        bail!(
            "CLOUD_ENTITY_COLLISION: canonical task {} conflicts with another local task identity",
            intent.task_id
        );
    }
    let previous_provenance = projection_provenance(tx, project_id, "Task", &intent.task_id)?;
    let provenance = match (&existing, previous_provenance.as_deref()) {
        (None, Some(_)) => bail!("CORRUPT_STORE: projected task provenance has no typed row"),
        (Some(_), Some(value)) => value.to_string(),
        (Some(_), None) => "LOCAL_RECONCILED".to_string(),
        (None, None) => "CLOUD_ONLY".to_string(),
    };
    match existing {
        Some((existing_key, title)) if existing_key == task_key && title == intent.task => {}
        Some(_) => bail!(
            "CLOUD_ENTITY_COLLISION: canonical task {} conflicts with an existing local row",
            intent.task_id
        ),
        None => {
            tx.execute(
                "INSERT INTO tasks(id, task_key, title, created_by_agent_id, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![
                    intent.task_id,
                    task_key,
                    intent.task,
                    intent.agent_id,
                    intent.created_at,
                ],
            )?;
        }
    }
    record_projection_entity(
        tx,
        project_id,
        tenant_id,
        "Task",
        &intent.task_id,
        &provenance,
        applied_seq,
        source_kind,
        &json!({
            "id": intent.task_id,
            "title": intent.task,
            "created_by_agent_id": intent.agent_id,
        }),
        applied_at,
    )
}

fn validate_projection_entity_id(value: &str, prefix: &str, label: &str) -> Result<()> {
    validate_identifier(value, label)?;
    if value.len() <= prefix.len() || !value.starts_with(prefix) {
        bail!("CLOUD_PROJECTION_INVALID: {label} must start with {prefix:?}");
    }
    Ok(())
}

fn validate_projection_timestamp(value: &str, label: &str) -> Result<()> {
    DateTime::parse_from_rfc3339(value)
        .with_context(|| format!("CLOUD_PROJECTION_INVALID: {label} is not RFC3339"))?;
    Ok(())
}

fn validate_projection_entity_scope(
    tx: &Transaction<'_>,
    project_id: &str,
    entity_type: &str,
    entity_id: &str,
) -> Result<()> {
    let other_project: Option<String> = tx
        .query_row(
            "SELECT project_id FROM cloud_projection_entities
             WHERE entity_type = ?1 AND entity_id = ?2 AND project_id <> ?3
             ORDER BY project_id LIMIT 1",
            params![entity_type, entity_id, project_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(other_project) = other_project {
        bail!(
            "CLOUD_ENTITY_COLLISION: {entity_type} {entity_id} is already bound to preserved project {other_project}"
        );
    }
    Ok(())
}

fn projection_provenance(
    tx: &Transaction<'_>,
    project_id: &str,
    entity_type: &str,
    entity_id: &str,
) -> Result<Option<String>> {
    tx.query_row(
        "SELECT provenance FROM cloud_projection_entities
         WHERE project_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
        params![project_id, entity_type, entity_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

#[allow(clippy::too_many_arguments)]
fn record_projection_entity(
    tx: &Transaction<'_>,
    project_id: &str,
    tenant_id: &str,
    entity_type: &str,
    entity_id: &str,
    provenance: &str,
    applied_seq: u64,
    source_kind: &str,
    canonical: &Value,
    applied_at: &str,
) -> Result<()> {
    let canonical_json = serde_json::to_string(canonical)?;
    let previous: Option<(u64, String, String)> = tx
        .query_row(
            "SELECT last_applied_seq, canonical_json, provenance
             FROM cloud_projection_entities
             WHERE project_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
            params![project_id, entity_type, entity_id],
            |row| {
                Ok((
                    sqlite_u64(row.get(0)?, "entity applied sequence")?,
                    row.get(1)?,
                    row.get(2)?,
                ))
            },
        )
        .optional()?;
    if let Some((previous_seq, previous_json, previous_provenance)) = previous.as_ref() {
        if *previous_seq > applied_seq {
            bail!("CLOUD_PROJECTION_ROLLBACK: entity projection moved backwards");
        }
        if *previous_seq == applied_seq && previous_json != &canonical_json {
            bail!("CLOUD_REPLAY_MISMATCH: entity projection changed at the same sequence");
        }
        if previous_provenance != provenance {
            bail!("CORRUPT_STORE: entity projection provenance changed");
        }
    }
    tx.execute(
        "INSERT INTO cloud_projection_entities(
           project_id, tenant_id, entity_type, entity_id, provenance,
           first_applied_seq, last_applied_seq, source_kind, canonical_json,
           first_applied_at, last_applied_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, ?9)
         ON CONFLICT(project_id, entity_type, entity_id) DO UPDATE SET
           tenant_id = excluded.tenant_id,
           last_applied_seq = excluded.last_applied_seq,
           source_kind = excluded.source_kind,
           canonical_json = excluded.canonical_json,
           last_applied_at = excluded.last_applied_at",
        params![
            project_id,
            tenant_id,
            entity_type,
            entity_id,
            provenance,
            sqlite_i64(applied_seq, "entity applied sequence")?,
            source_kind,
            canonical_json,
            applied_at,
        ],
    )?;
    Ok(())
}

fn record_projection_error(store: &Store, project_id: &str, code: &str) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let projection = load_projection_state_tx(&tx, project_id)?;
    let next = projection
        .as_ref()
        .map(|state| state.applied_cursor)
        .map(|cursor| {
            tx.query_row(
                "SELECT seq, event_type FROM cloud_inbound_events
                 WHERE project_id = ?1 AND seq > ?2 ORDER BY seq LIMIT 1",
                params![
                    project_id,
                    sqlite_i64(cursor, "applied projection cursor").unwrap_or(i64::MAX)
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
        })
        .transpose()?
        .flatten();
    tx.execute(
        "UPDATE cloud_projection_state
         SET last_error_code = ?2, last_error_seq = ?3,
             last_error_event_type = ?4, updated_at = ?5
         WHERE project_id = ?1",
        params![
            project_id,
            code,
            next.as_ref().map(|value| value.0),
            next.as_ref().map(|value| value.1.as_str()),
            now,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

fn cache_and_apply_snapshot(
    store: &Store,
    snapshot: &ProjectSnapshot,
    observed_head: u64,
) -> Result<()> {
    let verified_at = Utc::now().to_rfc3339();
    let payload_json = serde_json::to_string(snapshot)?;
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let state = load_replication_state_tx(&tx, &snapshot.project_id)?
        .context("CORRUPT_STORE: cloud replication state is missing")?;
    ensure_projection_state_tx(
        &tx,
        &snapshot.project_id,
        Some(&snapshot.tenant_id),
        &verified_at,
    )?;
    let projection = load_projection_state_tx(&tx, &snapshot.project_id)?
        .context("CORRUPT_STORE: cloud projection state is missing")?;
    validate_projection_scope(&projection, &state)?;
    if state
        .tenant_id
        .as_deref()
        .is_some_and(|tenant_id| tenant_id != snapshot.tenant_id)
    {
        bail!("CLOUD_TENANT_MISMATCH: snapshot tenant changed within one linked project");
    }
    if snapshot.head_seq < state.cursor {
        bail!("CLOUD_ROLLBACK: snapshot head is behind the verified local cursor");
    }
    if snapshot.head_seq < projection.applied_cursor {
        bail!("CLOUD_PROJECTION_ROLLBACK: snapshot head is behind the applied projection");
    }

    let existing: Option<String> = tx
        .query_row(
            "SELECT payload_hash FROM cloud_snapshots WHERE project_id = ?1 AND snapshot_id = ?2",
            params![snapshot.project_id, snapshot.snapshot_id],
            |row| row.get(0),
        )
        .optional()?;
    match existing {
        Some(payload_hash) if payload_hash == snapshot.payload_hash => {}
        Some(_) => bail!("CLOUD_REPLAY_MISMATCH: snapshot id was reused with another payload"),
        None => {
            tx.execute(
                "INSERT INTO cloud_snapshots(
                   project_id, tenant_id, snapshot_id, schema_version, project_version, head_seq, head_hash,
                   earliest_available_seq, created_at, payload_json, payload_hash, key_id,
                   signature, verified_at
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    snapshot.project_id,
                    snapshot.tenant_id,
                    snapshot.snapshot_id,
                    i64::from(snapshot.schema_version),
                    sqlite_i64(snapshot.project_version, "snapshot project version")?,
                    sqlite_i64(snapshot.head_seq, "snapshot head")?,
                    snapshot.head_hash,
                    sqlite_i64(
                        snapshot.earliest_available_seq,
                        "snapshot retention boundary"
                    )?,
                    snapshot.created_at,
                    payload_json,
                    snapshot.payload_hash,
                    snapshot.signature.key_id,
                    snapshot.signature.value,
                    verified_at,
                ],
            )?;
        }
    }
    tx.execute(
        "UPDATE cloud_replication_state
         SET tenant_id = ?2, cursor = ?3, head_hash = ?4,
             cloud_head = MAX(COALESCE(cloud_head, 0), ?5),
             project_version = MAX(COALESCE(project_version, 0), ?6),
             earliest_available_seq = ?7, snapshot_id = ?8,
             snapshot_head_seq = ?3, snapshot_verified_at = ?9,
             coverage_kind = 'verified_snapshot_tail', coverage_start_seq = ?3,
             updated_at = ?9
         WHERE project_id = ?1",
        params![
            snapshot.project_id,
            snapshot.tenant_id,
            sqlite_i64(snapshot.head_seq, "snapshot head")?,
            snapshot.head_hash,
            sqlite_i64(observed_head, "cloud head")?,
            sqlite_i64(snapshot.project_version, "snapshot project version")?,
            sqlite_i64(
                snapshot.earliest_available_seq,
                "snapshot retention boundary"
            )?,
            snapshot.snapshot_id,
            verified_at,
        ],
    )?;
    tx.commit()?;
    drop(conn);
    // Cache verification and projection application are deliberately separate
    // commits. An unsupported signed snapshot remains durable evidence and
    // advances only the verified cache; the reducer transaction below rolls
    // back every typed write and leaves its applied head unchanged.
    apply_cached_projection_tail(store, &snapshot.project_id)
}

fn validate_remote_status(status: &SyncStatus, project_id: &str) -> Result<()> {
    if status.project_id != project_id {
        bail!("CLOUD_PROTOCOL_ERROR: sync status belongs to another project");
    }
    if status.earliest_available_seq > status.cloud_head.saturating_add(1) {
        bail!("CLOUD_PROTOCOL_ERROR: retention boundary is beyond the cloud head");
    }
    if !status.tenant_id.is_empty() {
        validate_identifier(&status.tenant_id, "status tenant")?;
    }
    if status.cloud_head == 0 {
        if !status.head_hash.is_empty() && status.head_hash != "GENESIS" {
            bail!("CLOUD_HASH_MISMATCH: an empty cloud project must use the GENESIS head hash");
        }
    } else if !status.head_hash.is_empty() {
        validate_hash(&status.head_hash, "status head hash")?;
    }
    if status.project_status.len() > 64 || status.project_status.chars().any(char::is_control) {
        bail!("CLOUD_PROTOCOL_ERROR: project status is invalid");
    }
    DateTime::parse_from_rfc3339(&status.server_time)
        .context("CLOUD_PROTOCOL_ERROR: server_time is not RFC3339")?;
    sqlite_i64(status.cloud_head, "cloud head")?;
    sqlite_i64(status.earliest_available_seq, "retention boundary")?;
    Ok(())
}

fn validate_remote_against_state(status: &SyncStatus, state: &ReplicationState) -> Result<()> {
    if state.cursor > status.cloud_head {
        bail!(
            "CLOUD_ROLLBACK: local cursor {} is ahead of cloud head {}; unlinking never discards this evidence",
            state.cursor,
            status.cloud_head
        );
    }
    if !status.tenant_id.is_empty()
        && state
            .tenant_id
            .as_deref()
            .is_some_and(|tenant_id| tenant_id != status.tenant_id)
    {
        bail!("CLOUD_TENANT_MISMATCH: status tenant changed within one linked project");
    }
    if state.cursor == status.cloud_head
        && !status.head_hash.is_empty()
        && state.head_hash != status.head_hash
    {
        bail!("CLOUD_HASH_MISMATCH: status head does not match the verified local cursor");
    }
    Ok(())
}

fn needs_snapshot(state: &ReplicationState, remote: &SyncStatus) -> bool {
    (state.cursor > 0 && state.head_hash == "GENESIS")
        || state.cursor.saturating_add(1) < remote.earliest_available_seq
}

fn validate_hash(value: &str, label: &str) -> Result<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        bail!("CLOUD_PROTOCOL_ERROR: {label} must be a lowercase 64-character SHA-256 hex value");
    }
    Ok(())
}

fn ensure_replication_state(store: &Store, project_id: &str) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    tx.execute(
        "INSERT INTO cloud_replication_state(project_id, updated_at)
         VALUES(?1, ?2) ON CONFLICT(project_id) DO NOTHING",
        params![project_id, now],
    )?;
    ensure_projection_state_tx(&tx, project_id, None, &now)?;
    tx.commit()?;
    Ok(())
}

fn ensure_projection_state_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    tenant_id: Option<&str>,
    now: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO cloud_projection_state(
           project_id, tenant_id, applied_cursor, applied_head_hash, updated_at
         ) VALUES(?1, ?2, 0, 'GENESIS', ?3)
         ON CONFLICT(project_id) DO NOTHING",
        params![project_id, tenant_id, now],
    )?;
    Ok(())
}

fn load_replication_state(store: &Store, project_id: &str) -> Result<Option<ReplicationState>> {
    let conn = store.lock()?;
    load_replication_state_conn(&conn, project_id)
}

fn load_replication_state_tx(
    tx: &Transaction<'_>,
    project_id: &str,
) -> Result<Option<ReplicationState>> {
    load_replication_state_conn(tx, project_id)
}

fn load_replication_state_conn(
    conn: &rusqlite::Connection,
    project_id: &str,
) -> Result<Option<ReplicationState>> {
    conn.query_row(
        "SELECT project_id, tenant_id, cursor, head_hash, cloud_head,
                project_version, status_head_hash, project_status, retention_days,
                earliest_available_seq, last_server_time, last_sync_at, last_error_code,
                snapshot_id, coverage_kind, coverage_start_seq
         FROM cloud_replication_state WHERE project_id = ?1",
        [project_id],
        |row| {
            Ok(ReplicationState {
                project_id: row.get(0)?,
                tenant_id: row.get(1)?,
                cursor: sqlite_u64(row.get(2)?, "cloud cursor")?,
                head_hash: row.get(3)?,
                cloud_head: row
                    .get::<_, Option<i64>>(4)?
                    .map(|value| sqlite_u64(value, "cloud head"))
                    .transpose()?,
                project_version: row
                    .get::<_, Option<i64>>(5)?
                    .map(|value| sqlite_u64(value, "project version"))
                    .transpose()?,
                status_head_hash: row.get(6)?,
                project_status: row.get(7)?,
                retention_days: row
                    .get::<_, Option<i64>>(8)?
                    .map(|value| {
                        u16::try_from(value)
                            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(8, value))
                    })
                    .transpose()?,
                earliest_available_seq: row
                    .get::<_, Option<i64>>(9)?
                    .map(|value| sqlite_u64(value, "retention boundary"))
                    .transpose()?,
                last_server_time: row.get(10)?,
                last_sync_at: row.get(11)?,
                last_error_code: row.get(12)?,
                snapshot_id: row.get(13)?,
                coverage_kind: row.get(14)?,
                coverage_start_seq: row
                    .get::<_, Option<i64>>(15)?
                    .map(|value| sqlite_u64(value, "coverage start"))
                    .transpose()?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn load_projection_state(store: &Store, project_id: &str) -> Result<Option<ProjectionState>> {
    let conn = store.lock()?;
    load_projection_state_conn(&conn, project_id)
}

fn load_projection_state_tx(
    tx: &Transaction<'_>,
    project_id: &str,
) -> Result<Option<ProjectionState>> {
    load_projection_state_conn(tx, project_id)
}

fn load_projection_state_conn(
    conn: &rusqlite::Connection,
    project_id: &str,
) -> Result<Option<ProjectionState>> {
    conn.query_row(
        "SELECT project_id, tenant_id, applied_cursor, applied_head_hash,
                snapshot_id, last_error_code
         FROM cloud_projection_state WHERE project_id = ?1",
        [project_id],
        |row| {
            Ok(ProjectionState {
                project_id: row.get(0)?,
                tenant_id: row.get(1)?,
                applied_cursor: sqlite_u64(row.get(2)?, "applied projection cursor")?,
                applied_head_hash: row.get(3)?,
                snapshot_id: row.get(4)?,
                last_error_code: row.get(5)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn record_remote_status(store: &Store, status: &SyncStatus) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let conn = store.lock()?;
    conn.execute(
        "UPDATE cloud_replication_state
         SET tenant_id = CASE WHEN ?2 = '' THEN tenant_id ELSE ?2 END,
             cloud_head = ?3, project_version = ?4,
             status_head_hash = CASE WHEN ?5 = '' THEN NULL ELSE ?5 END,
             project_status = CASE WHEN ?6 = '' THEN NULL ELSE ?6 END,
             retention_days = ?7, earliest_available_seq = ?8,
             last_server_time = ?9, updated_at = ?10
         WHERE project_id = ?1",
        params![
            status.project_id,
            status.tenant_id,
            sqlite_i64(status.cloud_head, "cloud head")?,
            sqlite_i64(status.project_version, "project version")?,
            status.head_hash,
            status.project_status,
            i64::from(status.retention_days),
            sqlite_i64(status.earliest_available_seq, "retention boundary")?,
            status.server_time,
            now
        ],
    )?;
    Ok(())
}

fn mark_empty_project_coverage(store: &Store, project_id: &str) -> Result<()> {
    let conn = store.lock()?;
    conn.execute(
        "UPDATE cloud_replication_state
         SET coverage_kind = 'verified_empty_project', coverage_start_seq = 0,
             head_hash = 'GENESIS', updated_at = ?2
         WHERE project_id = ?1 AND cursor = 0",
        params![project_id, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

fn record_sync_error(store: &Store, project_id: &str, code: &str) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let conn = store.lock()?;
    conn.execute(
        "UPDATE cloud_replication_state
         SET last_error_code = ?2, last_error_at = ?3, updated_at = ?3
         WHERE project_id = ?1",
        params![project_id, code, now],
    )?;
    Ok(())
}

fn freshness(state: &ReplicationState, lag_events: Option<u64>) -> (bool, Option<String>) {
    if let Some(code) = state.last_error_code.as_ref() {
        return (true, Some(format!("last_sync_failed:{code}")));
    }
    if let Some(lag) = lag_events {
        if lag > 0 {
            return (true, Some(format!("lagging_by_{lag}_events")));
        }
    } else {
        return (true, Some("cloud_head_not_observed".to_string()));
    }
    let Some(last_sync_at) = state.last_sync_at.as_deref() else {
        return (true, Some("never_synchronized".to_string()));
    };
    let Ok(parsed) = DateTime::parse_from_rfc3339(last_sync_at) else {
        return (true, Some("invalid_last_sync_time".to_string()));
    };
    let age = Utc::now()
        .signed_duration_since(parsed.with_timezone(&Utc))
        .num_seconds()
        .max(0);
    if age > STALE_AFTER_SECONDS {
        return (true, Some(format!("last_sync_is_{age}_seconds_old")));
    }
    (false, None)
}

fn stored_counts(store: &Store, config: Option<&CloudLinkConfig>) -> Result<StoredCounts> {
    let conn = store.lock()?;
    let project_id = config.map(|value| value.project_id.as_str());
    let link_id = config.map(|value| value.link_id.as_str());
    let count = |sql: &str, project_id: Option<&str>| -> Result<u64> {
        let value: i64 = match project_id {
            Some(project_id) => conn.query_row(sql, [project_id], |row| row.get(0))?,
            None => conn.query_row(sql, [], |row| row.get(0))?,
        };
        Ok(sqlite_u64(value, "stored count")?)
    };
    let outbox_count = |predicate: &str| -> Result<u64> {
        let sql = if link_id.is_some() {
            format!("SELECT COUNT(*) FROM cloud_outbox WHERE link_id = ?1 AND ({predicate})")
        } else {
            format!("SELECT COUNT(*) FROM cloud_outbox WHERE {predicate}")
        };
        let value: i64 = if let Some(link_id) = link_id {
            conn.query_row(&sql, [link_id], |row| row.get(0))?
        } else {
            conn.query_row(&sql, [], |row| row.get(0))?
        };
        Ok(sqlite_u64(value, "stored outbox count")?)
    };
    let outbox_text = |expression: &str| -> Result<Option<String>> {
        let sql = if link_id.is_some() {
            format!("SELECT {expression} FROM cloud_outbox WHERE link_id = ?1")
        } else {
            format!("SELECT {expression} FROM cloud_outbox")
        };
        if let Some(link_id) = link_id {
            Ok(conn.query_row(&sql, [link_id], |row| row.get(0))?)
        } else {
            Ok(conn.query_row(&sql, [], |row| row.get(0))?)
        }
    };
    let outbox_last_error_code = if let Some(link_id) = link_id {
        conn.query_row(
            "SELECT last_error_code FROM cloud_outbox
             WHERE link_id = ?1 AND last_error_code IS NOT NULL
             ORDER BY updated_at DESC, origin_seq DESC LIMIT 1",
            [link_id],
            |row| row.get(0),
        )
        .optional()?
    } else {
        conn.query_row(
            "SELECT last_error_code FROM cloud_outbox WHERE last_error_code IS NOT NULL
             ORDER BY updated_at DESC, origin_seq DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?
    };
    let inactive_outbox_unresolved: i64 = if let Some(link_id) = link_id {
        conn.query_row(
            "SELECT COUNT(*) FROM cloud_outbox
             WHERE link_id <> ?1 AND (state <> 'ACKNOWLEDGED' OR NOT EXISTS(
               SELECT 1 FROM cloud_command_receipts receipt
               WHERE receipt.command_id = cloud_outbox.command_id
             ))",
            [link_id],
            |row| row.get(0),
        )?
    } else {
        conn.query_row(
            "SELECT COUNT(*) FROM cloud_outbox
             WHERE state <> 'ACKNOWLEDGED' OR NOT EXISTS(
               SELECT 1 FROM cloud_command_receipts receipt
               WHERE receipt.command_id = cloud_outbox.command_id
             )",
            [],
            |row| row.get(0),
        )?
    };
    let legacy_quarantined_outbox: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cloud_outbox_legacy_quarantine",
        [],
        |row| row.get(0),
    )?;
    let legacy_quarantined_unresolved: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cloud_outbox_legacy_quarantine
         WHERE legacy_state <> 'ACKNOWLEDGED'",
        [],
        |row| row.get(0),
    )?;
    let command_failure_records: i64 = if let Some(link_id) = link_id {
        conn.query_row(
            "SELECT COUNT(*) FROM cloud_command_failures failure
             JOIN cloud_outbox outbox ON outbox.command_id = failure.command_id
             WHERE outbox.link_id = ?1",
            [link_id],
            |row| row.get(0),
        )?
    } else {
        conn.query_row("SELECT COUNT(*) FROM cloud_command_failures", [], |row| {
            row.get(0)
        })?
    };
    let abandoned_generations: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cloud_origin_abandonments",
        [],
        |row| row.get(0),
    )?;
    let abandoned_unresolved_commands: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cloud_outbox outbox
         JOIN cloud_origin_abandonments abandonment
           ON abandonment.link_id = outbox.link_id
         WHERE outbox.state <> 'ACKNOWLEDGED'",
        [],
        |row| row.get(0),
    )?;
    Ok(StoredCounts {
        projects: count("SELECT COUNT(*) FROM cloud_replication_state", None)?,
        inbound_events: count(
            if project_id.is_some() {
                "SELECT COUNT(*) FROM cloud_inbound_events WHERE project_id = ?1"
            } else {
                "SELECT COUNT(*) FROM cloud_inbound_events"
            },
            project_id,
        )?,
        receipts: count(
            if project_id.is_some() {
                "SELECT COUNT(*) FROM cloud_command_receipts WHERE project_id = ?1"
            } else {
                "SELECT COUNT(*) FROM cloud_command_receipts"
            },
            project_id,
        )?,
        outbox_rows: outbox_count("1 = 1")?,
        outbox_pending: outbox_count("state IN ('PENDING', 'IN_FLIGHT')")?,
        outbox_pending_only: outbox_count("state = 'PENDING'")?,
        outbox_in_flight: outbox_count("state = 'IN_FLIGHT'")?,
        outbox_acknowledged: outbox_count("state = 'ACKNOWLEDGED'")?,
        outbox_failed: outbox_count("state = 'FAILED'")?,
        outbox_invariant_violations: outbox_count(
            "state = 'ACKNOWLEDGED' AND NOT EXISTS(
               SELECT 1 FROM cloud_command_receipts r
               WHERE r.command_id = cloud_outbox.command_id
             )",
        )?,
        outbox_ready: outbox_count(
            "((state = 'PENDING' AND (next_attempt_at IS NULL OR julianday(next_attempt_at) <= julianday('now')))
             OR (state = 'IN_FLIGHT' AND (lease_expires_at IS NULL OR julianday(lease_expires_at) <= julianday('now'))))
             AND NOT EXISTS(
               SELECT 1 FROM cloud_origin_abandonments abandonment
               WHERE abandonment.link_id = cloud_outbox.link_id
             )",
        )?,
        outbox_next_attempt_at: outbox_text(
            "MIN(CASE
               WHEN state = 'PENDING' THEN next_attempt_at
               WHEN state = 'IN_FLIGHT' THEN lease_expires_at
             END)",
        )?,
        outbox_last_error_code,
        command_failure_records: sqlite_u64(
            command_failure_records,
            "cloud command failure record count",
        )?,
        inactive_outbox_unresolved: sqlite_u64(
            inactive_outbox_unresolved,
            "inactive unresolved outbox count",
        )?,
        abandoned_generations: sqlite_u64(
            abandoned_generations,
            "abandoned cloud generation count",
        )?,
        abandoned_unresolved_commands: sqlite_u64(
            abandoned_unresolved_commands,
            "abandoned unresolved command count",
        )?,
        legacy_quarantined_outbox: sqlite_u64(
            legacy_quarantined_outbox,
            "legacy quarantine count",
        )?,
        legacy_quarantined_unresolved: sqlite_u64(
            legacy_quarantined_unresolved,
            "unresolved legacy quarantine count",
        )?,
        local_events: count("SELECT COUNT(*) FROM events", None)?,
    })
}

fn load_blocking_failure(
    store: &Store,
    link_id: Option<&str>,
) -> Result<Option<CloudCommandFailureDiagnostic>> {
    let conn = store.lock()?;
    let sql = if link_id.is_some() {
        "SELECT outbox.command_id, outbox.origin_seq, outbox.attempt_count,
                COALESCE(failure.error_code, outbox.last_error_code, 'CLOUD_COMMAND_FAILED'),
                failure.http_status, COALESCE(failure.retryable, 0),
                COALESCE(failure.message,
                         'structured diagnostic unavailable for a pre-schema-15 failure'),
                failure.details_json, failure.retry_after,
                COALESCE(failure.occurred_at, outbox.updated_at)
         FROM cloud_outbox outbox
         LEFT JOIN cloud_command_failures failure ON failure.failure_id = (
             SELECT latest.failure_id FROM cloud_command_failures latest
             WHERE latest.command_id = outbox.command_id
             ORDER BY latest.occurred_at DESC, latest.rowid DESC LIMIT 1
         )
         WHERE outbox.link_id = ?1 AND outbox.state = 'FAILED'
           AND NOT EXISTS(
             SELECT 1 FROM cloud_command_receipts receipt
             WHERE receipt.command_id = outbox.command_id
           )
         ORDER BY outbox.origin_seq LIMIT 1"
    } else {
        "SELECT outbox.command_id, outbox.origin_seq, outbox.attempt_count,
                COALESCE(failure.error_code, outbox.last_error_code, 'CLOUD_COMMAND_FAILED'),
                failure.http_status, COALESCE(failure.retryable, 0),
                COALESCE(failure.message,
                         'structured diagnostic unavailable for a pre-schema-15 failure'),
                failure.details_json, failure.retry_after,
                COALESCE(failure.occurred_at, outbox.updated_at)
         FROM cloud_outbox outbox
         LEFT JOIN cloud_command_failures failure ON failure.failure_id = (
             SELECT latest.failure_id FROM cloud_command_failures latest
             WHERE latest.command_id = outbox.command_id
             ORDER BY latest.occurred_at DESC, latest.rowid DESC LIMIT 1
         )
         WHERE outbox.state = 'FAILED'
           AND NOT EXISTS(
             SELECT 1 FROM cloud_command_receipts receipt
             WHERE receipt.command_id = outbox.command_id
           )
         ORDER BY outbox.updated_at DESC, outbox.origin_seq LIMIT 1"
    };
    type BlockingFailureRow = (
        String,
        i64,
        i64,
        String,
        Option<i64>,
        i64,
        String,
        Option<String>,
        Option<String>,
        String,
    );
    let row: Option<BlockingFailureRow> = match link_id {
        Some(link_id) => conn
            .query_row(sql, [link_id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ))
            })
            .optional()?,
        None => conn
            .query_row(sql, [], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ))
            })
            .optional()?,
    };
    let Some((
        command_id,
        origin_seq,
        attempt_count,
        error_code,
        http_status,
        retryable,
        message,
        details_json,
        retry_after,
        occurred_at,
    )) = row
    else {
        return Ok(None);
    };
    let details = details_json
        .map(|value| {
            serde_json::from_str(&value)
                .context("CORRUPT_STORE: cloud command failure details are not valid JSON")
        })
        .transpose()?;
    Ok(Some(CloudCommandFailureDiagnostic {
        command_id,
        origin_seq: sqlite_u64(origin_seq, "blocking command origin sequence")?,
        attempt_count: sqlite_u64(attempt_count, "blocking command attempt count")?,
        error_code,
        http_status: http_status
            .map(|value| {
                u16::try_from(value)
                    .context("CORRUPT_STORE: cloud command failure HTTP status is outside u16")
            })
            .transpose()?,
        retryable: retryable != 0,
        message,
        details,
        retry_after,
        occurred_at,
    }))
}

fn link_is_abandoned(store: &Store, link_id: &str) -> Result<bool> {
    let conn = store.lock()?;
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM cloud_origin_abandonments WHERE link_id = ?1)",
        [link_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

fn load_config_optional_at(path: &Path) -> Result<Option<CloudLinkConfig>> {
    match load_stored_config_optional_at(path)? {
        None => Ok(None),
        Some(StoredCloudLinkConfig::Current(config)) => Ok(Some(config)),
        Some(StoredCloudLinkConfig::Legacy(_)) => bail!(
            "CLOUD_LINK_UPGRADE_REQUIRED: cloud config version 1 has no durable link generation; rerun `foremerge cloud link` with the existing project and service URL"
        ),
    }
}

fn auth_recovery_path(config_path: &Path) -> Result<PathBuf> {
    Ok(config_path
        .parent()
        .context("cloud config parent")?
        .join(AUTH_RECOVERY_FILE))
}

fn load_auth_recovery_optional_at(config_path: &Path) -> Result<Option<CloudAuthRecovery>> {
    let path = auth_recovery_path(config_path)?;
    if !path.exists() {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("inspect cloud auth recovery pointer {}", path.display()))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        bail!(
            "INVALID_INPUT: cloud auth recovery pointer must be a regular file: {}",
            path.display()
        );
    }
    if metadata.len() > MAX_CONFIG_BYTES {
        bail!("RESOURCE_LIMIT: cloud auth recovery pointer exceeds {MAX_CONFIG_BYTES} bytes");
    }
    let bytes = fs::read(&path)
        .with_context(|| format!("read cloud auth recovery pointer {}", path.display()))?;
    let recovery: CloudAuthRecovery = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "CORRUPT_STORE: parse auth recovery pointer {}",
            path.display()
        )
    })?;
    if recovery.version != AUTH_RECOVERY_VERSION {
        bail!(
            "UNSUPPORTED_SCHEMA: cloud auth recovery version {} is unsupported; expected {AUTH_RECOVERY_VERSION}",
            recovery.version
        );
    }
    if keyring_locator(&recovery.credential_ref).is_none() {
        bail!("CORRUPT_STORE: cloud auth recovery must reference an OS-keyring credential");
    }
    for (label, value) in [
        ("recovery connector id", recovery.connector_id.as_deref()),
        ("recovery tenant id", recovery.tenant_id.as_deref()),
        ("recovery project id", recovery.project_id.as_deref()),
        ("recovery origin id", recovery.origin_id.as_deref()),
    ] {
        if let Some(value) = value {
            validate_identifier(value, label)?;
        }
    }
    if normalize_base_url(&recovery.base_url)? != recovery.base_url {
        bail!("CORRUPT_STORE: cloud auth recovery service URL is not normalized");
    }
    DateTime::parse_from_rfc3339(&recovery.created_at)
        .context("CORRUPT_STORE: cloud auth recovery created_at is not RFC3339")?;
    Ok(Some(recovery))
}

fn save_auth_recovery_at(config_path: &Path, recovery: &CloudAuthRecovery) -> Result<()> {
    let path = auth_recovery_path(config_path)?;
    if load_auth_recovery_optional_at(config_path)?.is_some() {
        bail!(
            "CLOUD_LOGIN_RECOVERY_REQUIRED: an earlier connector grant still needs cleanup; run `foremerge cloud logout`"
        );
    }
    let parent = path.parent().context("cloud auth recovery parent")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create cloud config directory {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let temp = parent.join(format!(".cloud-auth-{}.tmp", Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec_pretty(recovery)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write_result = (|| -> Result<()> {
        use std::io::Write;
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        // Same-directory hard-link publication is atomic and refuses to
        // replace an existing pointer. A check-then-rename would let two
        // concurrent logins overwrite the only locator for one live grant.
        fs::hard_link(&temp, &path)?;
        fs::remove_file(&temp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_result.with_context(|| format!("persist cloud auth recovery pointer {}", path.display()))
}

fn remove_auth_recovery_at(config_path: &Path, credential_ref: &str) -> Result<bool> {
    let Some(recovery) = load_auth_recovery_optional_at(config_path)? else {
        return Ok(false);
    };
    if recovery.credential_ref != credential_ref {
        bail!(
            "CLOUD_LOGIN_RECOVERY_MISMATCH: refusing to remove a recovery pointer for another credential"
        );
    }
    let path = auth_recovery_path(config_path)?;
    fs::remove_file(&path)
        .with_context(|| format!("remove cloud auth recovery pointer {}", path.display()))?;
    Ok(true)
}

fn load_stored_config_optional_at(path: &Path) -> Result<Option<StoredCloudLinkConfig>> {
    if !path.exists() {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect cloud config {}", path.display()))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        bail!(
            "INVALID_INPUT: cloud config must be a regular file: {}",
            path.display()
        );
    }
    if metadata.len() > MAX_CONFIG_BYTES {
        bail!("RESOURCE_LIMIT: cloud config exceeds {MAX_CONFIG_BYTES} bytes");
    }
    let bytes = fs::read(path).with_context(|| format!("read cloud config {}", path.display()))?;
    let document: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("CORRUPT_STORE: parse cloud config {}", path.display()))?;
    let version = document
        .get("version")
        .and_then(Value::as_u64)
        .context("CORRUPT_STORE: cloud config version is missing or invalid")?;
    let stored = match version {
        1 => StoredCloudLinkConfig::Legacy(
            serde_json::from_value(document)
                .context("CORRUPT_STORE: parse legacy cloud config version 1")?,
        ),
        current if current == u64::from(CONFIG_VERSION) => StoredCloudLinkConfig::Current(
            serde_json::from_value(document)
                .context("CORRUPT_STORE: parse current cloud config")?,
        ),
        _ => bail!(
            "UNSUPPORTED_SCHEMA: cloud config version {version} is unsupported; expected 1 or {CONFIG_VERSION}"
        ),
    };
    match &stored {
        StoredCloudLinkConfig::Legacy(config) if config.version != 1 => {
            bail!("CORRUPT_STORE: legacy cloud config carries the wrong version")
        }
        StoredCloudLinkConfig::Current(config) if config.version != CONFIG_VERSION => {
            bail!("CORRUPT_STORE: current cloud config carries the wrong version")
        }
        _ => {}
    }
    let (_, project_id, base_url, origin_id) =
        stored_config_identity(&stored).expect("stored config has identity");
    validate_identifier(project_id, "configured project")?;
    validate_identifier(origin_id, "configured origin")?;
    normalize_base_url(base_url)?;
    validate_credential_ref(stored_config_credential_ref(&stored))?;
    let linked_at = match &stored {
        StoredCloudLinkConfig::Current(config) => {
            validate_identifier(&config.link_id, "configured link generation")?;
            &config.linked_at
        }
        StoredCloudLinkConfig::Legacy(config) => &config.linked_at,
    };
    DateTime::parse_from_rfc3339(linked_at)
        .context("CORRUPT_STORE: cloud config linked_at is not RFC3339")?;
    Ok(Some(stored))
}

fn stored_config_identity(
    value: &StoredCloudLinkConfig,
) -> Option<(Option<&str>, &str, &str, &str)> {
    Some(match value {
        StoredCloudLinkConfig::Current(config) => (
            Some(config.link_id.as_str()),
            config.project_id.as_str(),
            config.base_url.as_str(),
            config.origin_id.as_str(),
        ),
        StoredCloudLinkConfig::Legacy(config) => (
            None,
            config.project_id.as_str(),
            config.base_url.as_str(),
            config.origin_id.as_str(),
        ),
    })
}

fn stored_config_credential_ref(value: &StoredCloudLinkConfig) -> &str {
    match value {
        StoredCloudLinkConfig::Current(config) => &config.credential_ref,
        StoredCloudLinkConfig::Legacy(config) => &config.credential_ref,
    }
}

fn save_config_at(path: &Path, config: &CloudLinkConfig) -> Result<()> {
    let parent = path.parent().context("cloud config parent")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create cloud config directory {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    if path.exists() {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            bail!(
                "INVALID_INPUT: cloud config must be a regular file: {}",
                path.display()
            );
        }
    }
    let temp = parent.join(format!(".cloud-{}.tmp", Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec_pretty(config)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write_result = (|| -> Result<()> {
        use std::io::Write;
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_result
}

fn validate_identifier(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        bail!(
            "INVALID_INPUT: {label} must be 1-128 ASCII letters, digits, dots, underscores, or hyphens"
        );
    }
    Ok(())
}

fn validate_credential_ref(value: &str) -> Result<()> {
    if let Some(name) = value.strip_prefix("env:") {
        let mut bytes = name.bytes();
        if !bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            bail!("INVALID_INPUT: credential environment variable name is invalid");
        }
        return Ok(());
    }
    if keyring_locator(value).is_some() {
        return Ok(());
    }
    bail!(
        "INVALID_INPUT: --credential-ref must use env:VARIABLE or keyring:fmc_<32 lowercase hex>; raw credentials are never persisted"
    )
}

fn keyring_locator(reference: &str) -> Option<&str> {
    let locator = reference.strip_prefix(crate::cloud_auth::KEYRING_REF_PREFIX)?;
    let suffix = locator.strip_prefix("fmc_")?;
    (suffix.len() == 32
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some(locator)
}

fn new_keyring_reference() -> String {
    format!("keyring:fmc_{}", Uuid::new_v4().simple())
}

fn resolve_environment_credential(reference: &str) -> Result<String> {
    validate_credential_ref(reference)?;
    let Some(name) = reference.strip_prefix("env:") else {
        bail!("CLOUD_CREDENTIAL_PROVIDER_ERROR: keyring credential requires managed resolution");
    };
    let token = std::env::var(name).map_err(|_| {
        anyhow::anyhow!(
            "CLOUD_CREDENTIAL_MISSING: configured credential environment variable is not set"
        )
    })?;
    if token.trim().is_empty() {
        bail!("CLOUD_CREDENTIAL_MISSING: configured credential environment variable is empty");
    }
    Ok(token)
}

fn load_stored_credential(
    reference: &str,
    secrets: &dyn CloudSecretStore,
) -> Result<StoredCredential> {
    validate_credential_ref(reference)?;
    let locator = keyring_locator(reference).ok_or_else(|| {
        anyhow::anyhow!("CLOUD_CREDENTIAL_PROVIDER_ERROR: expected keyring reference")
    })?;
    let encoded = secrets
        .get(locator)?
        .ok_or_else(|| anyhow::anyhow!("CLOUD_CREDENTIAL_MISSING: keyring credential is absent"))?;
    StoredCredential::decode(&encoded)
}

fn store_credential(
    reference: &str,
    credential: &StoredCredential,
    secrets: &dyn CloudSecretStore,
) -> Result<()> {
    let locator = keyring_locator(reference).ok_or_else(|| {
        anyhow::anyhow!("CLOUD_CREDENTIAL_PROVIDER_ERROR: expected keyring reference")
    })?;
    let encoded = credential.encode()?;
    secrets.put(locator, &encoded)
}

fn delete_stored_credential(reference: &str, secrets: &dyn CloudSecretStore) -> Result<bool> {
    let locator = keyring_locator(reference).ok_or_else(|| {
        anyhow::anyhow!("CLOUD_CREDENTIAL_PROVIDER_ERROR: expected keyring reference")
    })?;
    secrets.delete(locator)
}

fn credential_binding_for_link(
    request: &CloudLinkRequest,
    secrets: &dyn CloudSecretStore,
) -> Result<Option<CredentialBinding>> {
    if request.credential_ref.starts_with("env:") {
        return Ok(None);
    }
    let active = match load_stored_credential(&request.credential_ref, secrets)? {
        StoredCredential::Active(active) => active,
        StoredCredential::RefreshInFlight(_) => bail!(
            "CLOUD_CREDENTIAL_REFRESH_INCOMPLETE: a prior refresh did not complete; log in again before linking"
        ),
        StoredCredential::PendingRevocation(_) => bail!(
            "CLOUD_LOGIN_RECOVERY_REQUIRED: this credential is pending revocation and cannot activate a link"
        ),
        StoredCredential::DeviceAuthorizationPending(_) => bail!(
            "CLOUD_DEVICE_AUTHORIZATION_PENDING: finish device login before activating a link"
        ),
    };
    active.validate()?;
    if active.refresh_expired(Utc::now())? {
        bail!("CLOUD_CREDENTIAL_EXPIRED: connector refresh credential has expired; log in again");
    }
    let request_base_url = normalize_base_url(&request.base_url)?;
    if request_base_url != active.base_url {
        bail!(
            "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: credential service origin does not match --base-url"
        );
    }
    Ok(Some(CredentialBinding {
        tenant_id: active.tenant_id,
        connector_id: active.connector_id,
        project_id: active.project_id,
        origin_id: active.origin_id,
    }))
}

struct CredentialHealth {
    available: bool,
    kind: String,
    state: String,
    error_code: Option<String>,
    access_expires_at: Option<String>,
    refresh_expires_at: Option<String>,
    refresh_in_flight: bool,
}

fn credential_health(reference: &str, secrets: &dyn CloudSecretStore) -> CredentialHealth {
    if let Some(name) = reference.strip_prefix("env:") {
        let available = std::env::var(name)
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        return CredentialHealth {
            available,
            kind: "environment".to_string(),
            state: if available { "ready" } else { "missing" }.to_string(),
            error_code: (!available).then(|| "CLOUD_CREDENTIAL_MISSING".to_string()),
            access_expires_at: None,
            refresh_expires_at: None,
            refresh_in_flight: false,
        };
    }
    match load_stored_credential(reference, secrets) {
        Ok(StoredCredential::Active(active)) => {
            let validation = active.validate();
            let expired = validation.is_ok() && active.refresh_expired(Utc::now()).unwrap_or(true);
            CredentialHealth {
                available: validation.is_ok() && !expired,
                kind: "keyring".to_string(),
                state: if validation.is_err() {
                    "corrupt"
                } else if expired {
                    "expired"
                } else {
                    "ready"
                }
                .to_string(),
                error_code: validation
                    .err()
                    .map(|error| error_code(&error))
                    .or_else(|| expired.then(|| "CLOUD_CREDENTIAL_EXPIRED".to_string())),
                access_expires_at: Some(active.access_expires_at),
                refresh_expires_at: Some(active.refresh_expires_at),
                refresh_in_flight: false,
            }
        }
        Ok(StoredCredential::RefreshInFlight(marker)) => {
            let validation = marker.validate();
            let expired = validation.is_ok() && marker.refresh_expired(Utc::now()).unwrap_or(true);
            CredentialHealth {
                available: validation.is_ok() && !expired,
                kind: "keyring".to_string(),
                state: if validation.is_err() {
                    "corrupt"
                } else if expired {
                    "expired"
                } else {
                    "refresh_in_flight"
                }
                .to_string(),
                error_code: validation
                    .err()
                    .map(|error| error_code(&error))
                    .or_else(|| expired.then(|| "CLOUD_CREDENTIAL_EXPIRED".to_string())),
                access_expires_at: None,
                refresh_expires_at: Some(marker.refresh_expires_at),
                refresh_in_flight: true,
            }
        }
        Ok(StoredCredential::PendingRevocation(pending)) => {
            let validation = pending.validate();
            CredentialHealth {
                available: validation.is_ok(),
                kind: "keyring".to_string(),
                state: if validation.is_ok() {
                    "pending_revocation"
                } else {
                    "corrupt"
                }
                .to_string(),
                error_code: validation.err().map(|error| error_code(&error)),
                access_expires_at: None,
                refresh_expires_at: None,
                refresh_in_flight: false,
            }
        }
        Ok(StoredCredential::DeviceAuthorizationPending(pending)) => {
            let validation = pending.validate();
            CredentialHealth {
                available: validation.is_ok(),
                kind: "keyring".to_string(),
                state: if validation.is_ok() {
                    "device_authorization_pending"
                } else {
                    "corrupt"
                }
                .to_string(),
                error_code: validation.err().map(|error| error_code(&error)),
                access_expires_at: None,
                refresh_expires_at: Some(pending.expires_at),
                refresh_in_flight: false,
            }
        }
        Err(error) => CredentialHealth {
            available: false,
            kind: "keyring".to_string(),
            state: "unavailable".to_string(),
            error_code: Some(error_code(&error)),
            access_expires_at: None,
            refresh_expires_at: None,
            refresh_in_flight: false,
        },
    }
}

fn normalize_base_url(value: &str) -> Result<String> {
    let mut url = Url::parse(value).context("INVALID_INPUT: parse --base-url")?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("INVALID_INPUT: --base-url cannot contain credentials, query, or fragment");
    }
    if url.path() != "/" && !url.path().is_empty() {
        bail!("INVALID_INPUT: --base-url must not contain a path");
    }
    match url.scheme() {
        "https" => {}
        "http" if host_is_loopback(&url) => {}
        "http" => bail!("INVALID_INPUT: cloud HTTP is allowed only for a loopback test server"),
        _ => bail!("INVALID_INPUT: --base-url must use HTTPS"),
    }
    url.set_path("");
    Ok(url.as_str().trim_end_matches('/').to_string())
}

pub(crate) fn host_is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    })
}

fn project_endpoint(base_url: &str, project_id: &str, suffix: &[&str]) -> Result<Url> {
    let mut url = Url::parse(base_url).context("parse configured cloud base URL")?;
    {
        let mut segments = url.path_segments_mut().map_err(|_| {
            anyhow::anyhow!("INVALID_INPUT: configured cloud base URL cannot be a base")
        })?;
        segments.clear();
        segments.extend(["sync", "v1", "projects", project_id]);
        segments.extend(suffix.iter().copied());
    }
    Ok(url)
}

fn well_known_key_url(base_url: &str) -> Result<Url> {
    let mut url = Url::parse(base_url).context("parse configured cloud base URL")?;
    {
        let mut segments = url.path_segments_mut().map_err(|_| {
            anyhow::anyhow!("INVALID_INPUT: configured cloud base URL cannot be a base")
        })?;
        segments.clear();
        segments.extend([".well-known", "foremerge-snapshot-key"]);
    }
    Ok(url)
}

fn auth_endpoint(base_url: &str, suffix: &[&str]) -> Result<Url> {
    let mut url = Url::parse(base_url).context("parse configured cloud base URL")?;
    {
        let mut segments = url.path_segments_mut().map_err(|_| {
            anyhow::anyhow!("INVALID_INPUT: configured cloud base URL cannot be a base")
        })?;
        segments.clear();
        segments.extend(["api", "v1", "auth", "device"]);
        segments.extend(suffix.iter().copied());
    }
    Ok(url)
}

struct CredentialRefreshLease {
    lease_id: String,
}

/// Synchronously releases this process's SQLite refresh lease when an async
/// credential-refresh future is cancelled. The keyring's durable
/// `RefreshInFlight` marker is intentionally left intact, so reclaiming the
/// lease retries the same idempotent rotation pair after an ambiguous commit.
struct CredentialRefreshLeaseGuard {
    store: Store,
    link_id: String,
    lease: CredentialRefreshLease,
    armed: bool,
}

impl CredentialRefreshLeaseGuard {
    fn new(store: &Store, config: &CloudLinkConfig, lease: CredentialRefreshLease) -> Self {
        Self {
            store: store.clone(),
            link_id: config.link_id.clone(),
            lease,
            armed: true,
        }
    }

    fn lease(&self) -> &CredentialRefreshLease {
        &self.lease
    }

    fn release(&mut self) -> Result<()> {
        release_credential_refresh_lease_by_id(&self.store, &self.link_id, &self.lease.lease_id)?;
        self.armed = false;
        Ok(())
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CredentialRefreshLeaseGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = release_credential_refresh_lease_by_id(
                &self.store,
                &self.link_id,
                &self.lease.lease_id,
            );
        }
    }
}

fn claim_credential_refresh_lease(
    store: &Store,
    path: &Path,
    config: &CloudLinkConfig,
) -> Result<CredentialRefreshLease> {
    let now = Utc::now();
    let now_text = now.to_rfc3339_opts(SecondsFormat::Micros, true);
    let expires_at = (now + ChronoDuration::seconds(REFRESH_LEASE_SECONDS))
        .to_rfc3339_opts(SecondsFormat::Micros, true);
    let lease_id = format!("lease_{}", Uuid::new_v4().simple());
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let current = load_config_optional_at(path)?
        .ok_or_else(|| anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link was removed"))?;
    if current != *config {
        bail!("CLOUD_LINK_CHANGED: cloud link changed before credential refresh");
    }
    let generation = load_link_generation_conn(&tx, &config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    validate_active_link_generation(&generation, config)?;
    if generation.connector_id.is_none() || generation.tenant_id.is_none() {
        bail!(
            "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: keyring credential requires a tenant- and connector-bound link"
        );
    }
    let existing: (Option<String>, Option<String>) = tx.query_row(
        "SELECT credential_refresh_lease_id, credential_refresh_lease_expires_at
         FROM cloud_link_generations WHERE link_id = ?1",
        [&config.link_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    match existing {
        (None, None) => {}
        (Some(_), Some(value)) => {
            let expires = DateTime::parse_from_rfc3339(&value)
                .context("CORRUPT_STORE: credential refresh lease expiry is not RFC3339")?
                .with_timezone(&Utc);
            if expires > now {
                bail!(
                    "CLOUD_CREDENTIAL_REFRESH_IN_PROGRESS: another connector process is refreshing this credential"
                );
            }
        }
        _ => bail!("CORRUPT_STORE: credential refresh lease fields are incoherent"),
    }
    let updated = tx.execute(
        "UPDATE cloud_link_generations
         SET credential_refresh_lease_id = ?2,
             credential_refresh_lease_expires_at = ?3,
             updated_at = ?4
         WHERE link_id = ?1 AND state = 'ACTIVE' AND connector_id IS NOT NULL",
        params![config.link_id, lease_id, expires_at, now_text],
    )?;
    if updated != 1 {
        bail!("CLOUD_LINK_CHANGED: link changed while claiming credential refresh lease");
    }
    tx.commit()?;
    Ok(CredentialRefreshLease { lease_id })
}

fn release_credential_refresh_lease_by_id(
    store: &Store,
    link_id: &str,
    lease_id: &str,
) -> Result<()> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let conn = store.lock()?;
    let updated = conn.execute(
        "UPDATE cloud_link_generations
         SET credential_refresh_lease_id = NULL,
             credential_refresh_lease_expires_at = NULL,
             updated_at = ?3
         WHERE link_id = ?1 AND credential_refresh_lease_id = ?2",
        params![link_id, lease_id, now],
    )?;
    if updated != 1 {
        bail!("CLOUD_CREDENTIAL_REFRESH_LEASE_LOST: refresh lease ownership changed");
    }
    Ok(())
}

fn complete_credential_refresh(
    store: &Store,
    path: &Path,
    config: &CloudLinkConfig,
    lease: &CredentialRefreshLease,
    reference: &str,
    credential: &ActiveCredential,
    secrets: &dyn CloudSecretStore,
) -> Result<()> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let mut conn = store.lock()?;
    let tx = Store::immediate_tx(&mut conn)?;
    let current = load_config_optional_at(path)?
        .ok_or_else(|| anyhow::anyhow!("CLOUD_LINK_CHANGED: cloud link was removed"))?;
    if current != *config {
        bail!("CLOUD_LINK_CHANGED: cloud link changed while completing credential refresh");
    }
    let generation = load_link_generation_conn(&tx, &config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    validate_active_link_generation(&generation, config)?;
    validate_active_credential_identity(&generation, config, credential)?;
    let owns_lease: bool = tx.query_row(
        "SELECT credential_refresh_lease_id = ?2
         FROM cloud_link_generations WHERE link_id = ?1",
        params![config.link_id, lease.lease_id],
        |row| row.get(0),
    )?;
    if !owns_lease {
        bail!("CLOUD_CREDENTIAL_REFRESH_LEASE_LOST: refresh lease ownership changed");
    }
    // The keyring write and SQLite commit cannot be one physical transaction.
    // Keeping the SQLite writer lock across the keyring replacement prevents
    // another process sharing this repository from claiming the same lease.
    // A crash after this write leaves a usable new credential plus an expiring
    // lease; it never restores or reuses the rotated refresh token.
    store_credential(
        reference,
        &StoredCredential::Active(credential.clone()),
        secrets,
    )?;
    let cleared = tx.execute(
        "UPDATE cloud_link_generations
         SET credential_refresh_lease_id = NULL,
             credential_refresh_lease_expires_at = NULL,
             updated_at = ?3
         WHERE link_id = ?1 AND credential_refresh_lease_id = ?2",
        params![config.link_id, lease.lease_id, now],
    )?;
    if cleared != 1 {
        bail!("CLOUD_CREDENTIAL_REFRESH_LEASE_LOST: refresh lease ownership changed");
    }
    tx.commit()?;
    Ok(())
}

fn validate_active_credential_identity(
    generation: &LinkGeneration,
    config: &CloudLinkConfig,
    credential: &ActiveCredential,
) -> Result<()> {
    credential.validate()?;
    if credential.base_url != config.base_url
        || credential.project_id != config.project_id
        || credential.origin_id != config.origin_id
        || generation.tenant_id.as_deref() != Some(credential.tenant_id.as_str())
        || generation.connector_id.as_deref() != Some(credential.connector_id.as_str())
    {
        bail!(
            "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: stored credential does not match the active link"
        );
    }
    Ok(())
}

fn validate_in_flight_credential_identity(
    generation: &LinkGeneration,
    config: &CloudLinkConfig,
    credential: &crate::cloud_auth::RefreshInFlightCredential,
) -> Result<()> {
    credential.validate()?;
    if credential.base_url != config.base_url
        || credential.project_id != config.project_id
        || credential.origin_id != config.origin_id
        || generation.tenant_id.as_deref() != Some(credential.tenant_id.as_str())
        || generation.connector_id.as_deref() != Some(credential.connector_id.as_str())
    {
        bail!(
            "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: refresh-in-flight credential does not match the active link"
        );
    }
    Ok(())
}

fn scope_contains(scope: &str, required: &str) -> bool {
    scope
        .split_ascii_whitespace()
        .any(|value| value == required)
}

fn scopes_equal(left: &str, right: &str) -> bool {
    let mut left = left.split_ascii_whitespace().collect::<Vec<_>>();
    let mut right = right.split_ascii_whitespace().collect::<Vec<_>>();
    left.sort_unstable();
    left.dedup();
    right.sort_unstable();
    right.dedup();
    left == right
}

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
struct RefreshRequest<'a> {
    refresh_token: &'a str,
    rotation_id: &'a str,
}

async fn refresh_connector_credential(
    client: &Client,
    marker: &crate::cloud_auth::RefreshInFlightCredential,
) -> Result<ActiveCredential> {
    if marker.refresh_expired(Utc::now())? {
        bail!("CLOUD_CREDENTIAL_EXPIRED: connector refresh credential has expired; log in again");
    }
    let url = auth_endpoint(&marker.base_url, &["refresh"])?;
    let body = RefreshRequest {
        refresh_token: &marker.refresh_token,
        rotation_id: &marker.rotation_id,
    };
    for attempt in 0..MAX_HTTP_ATTEMPTS {
        let response = match client
            .post(url.clone())
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) if attempt + 1 < MAX_HTTP_ATTEMPTS => {
                tokio::time::sleep(retry_delay(attempt)).await;
                continue;
            }
            Err(_) => {
                bail!(
                    "CLOUD_UNAVAILABLE: connector refresh failed before a complete response; retrying the stable rotation is safe"
                )
            }
        };
        let status = response.status();
        let bytes = read_body_within(response, MAX_AUTH_RESPONSE_BYTES)
            .await
            .map_err(|error| match error {
                BodyError::TooLarge => {
                    anyhow::anyhow!("RESOURCE_LIMIT: connector refresh response is too large")
                }
                BodyError::Interrupted(_) => anyhow::anyhow!(
                    "CLOUD_UNAVAILABLE: connector refresh response ended early; retrying the stable rotation is safe"
                ),
            })?;
        if status.is_success() {
            let response: ConnectorTokenResponse = serde_json::from_slice(&bytes)
                .context("CLOUD_PROTOCOL_ERROR: decode connector refresh response")?;
            let credential = response.into_active(marker.base_url.clone())?;
            if credential.connector_id != marker.connector_id
                || credential.tenant_id != marker.tenant_id
                || credential.project_id != marker.project_id
                || credential.origin_id != marker.origin_id
                || !scopes_equal(&credential.scope, &marker.scope)
            {
                bail!(
                    "CLOUD_CREDENTIAL_IDENTITY_MISMATCH: rotated credential identity or scope changed"
                );
            }
            return Ok(credential);
        }
        if retryable_status(status) && attempt + 1 < MAX_HTTP_ATTEMPTS {
            tokio::time::sleep(retry_delay(attempt)).await;
            continue;
        }
        let oauth = serde_json::from_slice::<OAuthErrorResponse>(&bytes).ok();
        let oauth_code = oauth.as_ref().map(|value| value.error.as_str());
        if oauth_code == Some("invalid_grant") {
            bail!("CLOUD_CREDENTIAL_INVALID: connector refresh grant is invalid; log in again");
        }
        let code = if status == StatusCode::TOO_MANY_REQUESTS {
            "CLOUD_RATE_LIMITED"
        } else {
            "CLOUD_AUTH_REFRESH_FAILED"
        };
        bail!("{code}: connector refresh was rejected by the control service");
    }
    bail!("CLOUD_UNAVAILABLE: connector refresh failed after bounded retries")
}

struct AccessTokenRequest<'a> {
    required_scope: Option<&'a str>,
    rejected_access_token: Option<&'a str>,
    delete_invalid_grant: bool,
}

async fn resolve_access_token(
    client: &Client,
    store: &Store,
    path: &Path,
    config: &CloudLinkConfig,
    secrets: &dyn CloudSecretStore,
    request: AccessTokenRequest<'_>,
) -> Result<String> {
    let AccessTokenRequest {
        required_scope,
        rejected_access_token,
        delete_invalid_grant,
    } = request;
    validate_current_link(store, path, config)?;
    if config.credential_ref.starts_with("env:") {
        if rejected_access_token.is_some() {
            bail!(
                "CLOUD_AUTH_ERROR: environment credentials cannot be refreshed; replace the hosted/CI token"
            );
        }
        return resolve_environment_credential(&config.credential_ref);
    }

    let initial = load_stored_credential(&config.credential_ref, secrets)?;
    if matches!(
        initial,
        StoredCredential::PendingRevocation(_) | StoredCredential::DeviceAuthorizationPending(_)
    ) {
        bail!(
            "CLOUD_LOGIN_RECOVERY_REQUIRED: connector credential is pending revocation and cannot authorize cloud requests"
        );
    }
    if let StoredCredential::Active(active) = &initial {
        let generation = load_link_generation(store, &config.link_id)?.ok_or_else(|| {
            anyhow::anyhow!(
                "CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable"
            )
        })?;
        validate_active_link_generation(&generation, config)?;
        validate_active_credential_identity(&generation, config, active)?;
        if let Some(required_scope) = required_scope {
            if !scope_contains(&active.scope, required_scope) {
                bail!("CLOUD_SCOPE_MISSING: connector credential lacks {required_scope}");
            }
        }
        let another_process_refreshed =
            rejected_access_token.is_some_and(|rejected| rejected != active.access_token.as_str());
        if another_process_refreshed
            || rejected_access_token.is_none() && !active.access_needs_refresh(Utc::now())?
        {
            return Ok(active.access_token.clone());
        }
    }

    let lease = claim_credential_refresh_lease(store, path, config)?;
    let mut lease_guard = CredentialRefreshLeaseGuard::new(store, config, lease);
    let current = load_stored_credential(&config.credential_ref, secrets)?;
    let generation = load_link_generation(store, &config.link_id)?.ok_or_else(|| {
        anyhow::anyhow!("CLOUD_LINK_GENERATION_MISSING: configured link generation is not durable")
    })?;
    let marker = match current {
        StoredCredential::Active(active) => {
            validate_active_credential_identity(&generation, config, &active)?;
            if let Some(required_scope) = required_scope {
                if !scope_contains(&active.scope, required_scope) {
                    bail!("CLOUD_SCOPE_MISSING: connector credential lacks {required_scope}");
                }
            }
            let another_process_refreshed = rejected_access_token
                .is_some_and(|rejected| rejected != active.access_token.as_str());
            if another_process_refreshed
                || rejected_access_token.is_none() && !active.access_needs_refresh(Utc::now())?
            {
                lease_guard.release()?;
                return Ok(active.access_token);
            }
            let marker = active.marker(Utc::now());
            store_credential(&config.credential_ref, &marker, secrets)?;
            let StoredCredential::RefreshInFlight(marker) = marker else {
                unreachable!("active credential always creates a refresh marker")
            };
            marker
        }
        StoredCredential::RefreshInFlight(marker) => marker,
        StoredCredential::PendingRevocation(_) => {
            bail!(
                "CLOUD_LOGIN_RECOVERY_REQUIRED: connector credential is pending revocation and cannot be refreshed"
            )
        }
        StoredCredential::DeviceAuthorizationPending(_) => {
            bail!(
                "CLOUD_DEVICE_AUTHORIZATION_PENDING: pending device authorization cannot refresh an active link"
            )
        }
    };
    validate_in_flight_credential_identity(&generation, config, &marker)?;
    if let Some(required_scope) = required_scope {
        if !scope_contains(&marker.scope, required_scope) {
            bail!("CLOUD_SCOPE_MISSING: connector credential lacks {required_scope}");
        }
    }
    let refreshed = match refresh_connector_credential(client, &marker).await {
        Ok(value) => value,
        Err(error) => {
            if delete_invalid_grant && error_code(&error) == "CLOUD_CREDENTIAL_INVALID" {
                let _ = delete_stored_credential(&config.credential_ref, secrets);
            }
            return Err(error);
        }
    };
    complete_credential_refresh(
        store,
        path,
        config,
        lease_guard.lease(),
        &config.credential_ref,
        &refreshed,
        secrets,
    )?;
    lease_guard.disarm();
    Ok(refreshed.access_token)
}

struct CloudHttp<'a> {
    client: Client,
    store: &'a Store,
    path: &'a Path,
    config: &'a CloudLinkConfig,
    secrets: &'a dyn CloudSecretStore,
}

impl<'a> CloudHttp<'a> {
    fn new(
        store: &'a Store,
        path: &'a Path,
        config: &'a CloudLinkConfig,
        secrets: &'a dyn CloudSecretStore,
        timeout_seconds: u64,
    ) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(timeout_seconds.min(5)))
            .timeout(Duration::from_secs(timeout_seconds))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("foremerge/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            client,
            store,
            path,
            config,
            secrets,
        })
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(
        &self,
        url: Url,
        max_bytes: usize,
    ) -> Result<T> {
        let mut last_transport_error = None;
        let mut rejected_token = None::<String>;
        for attempt in 0..MAX_HTTP_ATTEMPTS {
            let token = resolve_access_token(
                &self.client,
                self.store,
                self.path,
                self.config,
                self.secrets,
                AccessTokenRequest {
                    required_scope: Some("sync:read"),
                    rejected_access_token: rejected_token.as_deref(),
                    delete_invalid_grant: true,
                },
            )
            .await?;
            match self
                .client
                .get(url.clone())
                .bearer_auth(&token)
                .header("Accept", "application/json")
                .send()
                .await
            {
                Ok(response) => {
                    let status = response.status();
                    if status == StatusCode::UNAUTHORIZED && rejected_token.is_none() {
                        rejected_token = Some(token);
                        continue;
                    }
                    let bytes = match read_body_within(response, max_bytes).await {
                        Ok(bytes) => bytes,
                        Err(BodyError::TooLarge) => {
                            bail!("RESOURCE_LIMIT: cloud response exceeds {max_bytes} bytes")
                        }
                        Err(BodyError::Interrupted(error)) => return Err(error.into()),
                    };
                    if status.is_success() {
                        return serde_json::from_slice(&bytes)
                            .context("CLOUD_PROTOCOL_ERROR: decode cloud JSON response");
                    }
                    let envelope = serde_json::from_slice::<ErrorEnvelope>(&bytes).ok();
                    let retryable = retryable_status(status)
                        || envelope.as_ref().is_some_and(|value| value.error.retryable);
                    if retryable && attempt + 1 < MAX_HTTP_ATTEMPTS {
                        tokio::time::sleep(retry_delay(attempt)).await;
                        continue;
                    }
                    let code = envelope
                        .as_ref()
                        .map(|value| value.error.code.as_str())
                        .filter(|value| valid_error_code(value))
                        .unwrap_or_else(|| status_error_code(status))
                        .to_string();
                    let message = envelope
                        .map(|value| value.error.message.replace(&token, "[redacted]"))
                        .unwrap_or_else(|| format!("cloud returned HTTP {status}"));
                    bail!("{code}: {message}");
                }
                Err(error) => {
                    last_transport_error = Some(error);
                    if attempt + 1 < MAX_HTTP_ATTEMPTS {
                        tokio::time::sleep(retry_delay(attempt)).await;
                        continue;
                    }
                }
            }
        }
        let error = last_transport_error.context("cloud request failed without a response")?;
        bail!("CLOUD_UNAVAILABLE: cloud request failed after {MAX_HTTP_ATTEMPTS} attempts: {error}")
    }

    async fn post_command(
        &self,
        url: Url,
        envelope_json: &str,
        max_bytes: usize,
    ) -> std::result::Result<CommandReceipt, CommandPostError> {
        let mut rejected_token = None::<String>;
        let (response, token) = loop {
            let token = resolve_access_token(
                &self.client,
                self.store,
                self.path,
                self.config,
                self.secrets,
                AccessTokenRequest {
                    required_scope: Some("sync:write"),
                    rejected_access_token: rejected_token.as_deref(),
                    delete_invalid_grant: true,
                },
            )
            .await
            .map_err(|error| {
                let code = error_code(&error);
                CommandPostError::new(
                    code.clone(),
                    "cloud credential provider could not authorize the command",
                    matches!(
                        code.as_str(),
                        "CLOUD_UNAVAILABLE"
                            | "CLOUD_RATE_LIMITED"
                            | "CLOUD_CREDENTIAL_REFRESH_IN_PROGRESS"
                    ),
                )
            })?;
            let response = self
                .client
                .post(url.clone())
                .bearer_auth(&token)
                .header("Accept", "application/json")
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(envelope_json.to_owned())
                .send()
                .await
                .map_err(|_| {
                    CommandPostError::new(
                        "CLOUD_UNAVAILABLE",
                        "cloud command request failed before a complete response",
                        true,
                    )
                })?;
            if response.status() == StatusCode::UNAUTHORIZED && rejected_token.is_none() {
                rejected_token = Some(token);
                continue;
            }
            break (response, token);
        };
        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(bounded_retry_after);
        let bytes = read_body_within(response, max_bytes)
            .await
            .map_err(|error| {
                let ambiguous = status.is_success() || retryable_status(status);
                match error {
                    BodyError::TooLarge => CommandPostError::new(
                        if ambiguous {
                            "CLOUD_RECEIPT_AMBIGUOUS"
                        } else {
                            "RESOURCE_LIMIT"
                        },
                        format!("cloud command response exceeds {max_bytes} bytes"),
                        ambiguous,
                    ),
                    BodyError::Interrupted(_) => CommandPostError::new(
                        if status.is_success() {
                            "CLOUD_RECEIPT_AMBIGUOUS"
                        } else {
                            "CLOUD_UNAVAILABLE"
                        },
                        "cloud command response ended before it was complete",
                        ambiguous,
                    ),
                }
                .with_response(status, None, retry_after.clone())
            })?;
        if status.is_success() {
            return serde_json::from_slice(&bytes).map_err(|_| {
                CommandPostError::new(
                    "CLOUD_RECEIPT_AMBIGUOUS",
                    "cloud accepted the command but returned an invalid receipt; retrying the same command id is safe",
                    true,
                )
                .with_response(status, None, retry_after.clone())
            });
        }
        let error = serde_json::from_slice::<ErrorEnvelope>(&bytes).ok();
        let retryable =
            retryable_status(status) || error.as_ref().is_some_and(|value| value.error.retryable);
        let code = error
            .as_ref()
            .map(|value| value.error.code.as_str())
            .filter(|value| valid_error_code(value))
            .unwrap_or_else(|| status_error_code(status))
            .to_string();
        let message = error
            .as_ref()
            .map(|value| value.error.message.replace(&token, "[redacted]"))
            .unwrap_or_else(|| format!("cloud returned HTTP {status}"));
        let details = error
            .and_then(|value| value.error.details)
            .map(|value| redact_error_details(value, &token));
        Err(
            CommandPostError::new(code, message, retryable).with_response(
                status,
                details,
                retry_after,
            ),
        )
    }
}

fn retry_delay(attempt: usize) -> Duration {
    Duration::from_millis((100_u64 << attempt.min(3)).min(800))
}

fn retry_delay_for_failure(failure: &CommandPostError, attempt: usize) -> Duration {
    let backoff = retry_delay(attempt);
    let Some(value) = failure.retry_after.as_deref() else {
        return backoff;
    };
    let seconds = value
        .parse::<u64>()
        .ok()
        .or_else(|| {
            DateTime::parse_from_rfc2822(value).ok().map(|retry_at| {
                retry_at
                    .with_timezone(&Utc)
                    .signed_duration_since(Utc::now())
                    .num_seconds()
                    .max(0) as u64
            })
        })
        .unwrap_or(0)
        .min(120);
    backoff.max(Duration::from_secs(seconds))
}

fn bounded_text(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    if max_bytes < 3 {
        return String::new();
    }
    let mut end = max_bytes - 3;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

fn bounded_retry_after(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > MAX_RETRY_AFTER_BYTES
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_graphic() || byte == b' ')
    {
        return None;
    }
    Some(value.to_string())
}

fn bounded_error_details(details: Option<Value>) -> Option<Value> {
    details.map(|value| {
        let serialized = serde_json::to_vec(&value).unwrap_or_default();
        if serialized.len() <= MAX_COMMAND_ERROR_DETAILS_BYTES {
            value
        } else {
            json!({
                "truncated": true,
                "original_bytes": serialized.len(),
            })
        }
    })
}

fn redact_error_details(value: Value, token: &str) -> Value {
    match value {
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(key, value)| {
                    let normalized = key.to_ascii_lowercase();
                    let sensitive = [
                        "authorization",
                        "cookie",
                        "credential",
                        "password",
                        "secret",
                        "token",
                        "private_key",
                    ]
                    .iter()
                    .any(|needle| normalized.contains(needle));
                    (
                        key,
                        if sensitive {
                            Value::String("[redacted]".to_string())
                        } else {
                            redact_error_details(value, token)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| redact_error_details(value, token))
                .collect(),
        ),
        Value::String(value) => Value::String(value.replace(token, "[redacted]")),
        value => value,
    }
}

fn retryable_status(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

/// Failures fixed outside the command itself may be retried by the operator's
/// next explicit `cloud flush`. Sequence/version conflicts are deliberately
/// absent: replaying them without reconciliation cannot make progress.
fn retryable_on_explicit_flush(code: &str) -> bool {
    matches!(
        code,
        "UNAUTHENTICATED"
            | "CLOUD_AUTH_ERROR"
            | "FORBIDDEN"
            | "PROJECT_UNAVAILABLE"
            | "PROJECT_NOT_FOUND"
            | "NOT_FOUND"
    )
}

fn status_error_code(status: StatusCode) -> &'static str {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => "CLOUD_AUTH_ERROR",
        StatusCode::NOT_FOUND => "NOT_FOUND",
        StatusCode::CONFLICT => "CLOUD_CONFLICT",
        _ => "CLOUD_API_ERROR",
    }
}

fn valid_error_code(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
}

pub(crate) fn error_code(error: &anyhow::Error) -> String {
    let message = format!("{error:#}");
    message
        .split_once(':')
        .map(|(code, _)| code)
        .filter(|code| valid_error_code(code))
        .unwrap_or("CLOUD_SYNC_FAILED")
        .to_string()
}

fn sqlite_i64(value: u64, label: &str) -> Result<i64> {
    i64::try_from(value)
        .with_context(|| format!("RESOURCE_LIMIT: {label} exceeds SQLite integer range"))
}

fn sqlite_u64(value: i64, label: &str) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("CORRUPT_STORE: negative {label}: {error}"),
            )),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::RegisterAgentRequest;
    use crate::protocol::sync::ProviderObservation;
    use serde_json::json;

    /// RFC 8032, section 7.1, test 2. The other snapshot tests sign with the
    /// library that verifies, so they would not notice one that agrees only
    /// with itself; Cloud signs elsewhere.
    #[test]
    fn ed25519_verification_agrees_with_the_published_test_vector() {
        fn bytes<const N: usize>(hex: &str) -> [u8; N] {
            let decoded: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
                .collect();
            decoded.try_into().unwrap()
        }
        let key = VerifyingKey::from_bytes(&bytes(
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        ))
        .unwrap();
        let signature = Signature::from_bytes(&bytes(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
             085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ));
        assert!(key.verify(&[0x72], &signature).is_ok());
        assert!(key.verify(&[0x73], &signature).is_err());
    }

    #[test]
    fn provider_evidence_is_immutable_scoped_and_requires_verified_assurance() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("foremerge.db")).unwrap();
        ensure_replication_state(&store, "prj_provider").unwrap();
        let mut conn = store.lock().unwrap();
        let tx = Store::immediate_tx(&mut conn).unwrap();
        let mut observation = ProjectedProviderObservation {
            observation_id: "pob_repo".into(),
            provider: "github".into(),
            kind: "repository.linked".into(),
            subject: json!({"repository": "example/repo"}),
            data: json!({"linked": true}),
            assurance: "provider-verified".into(),
            observed_at: "2026-10-19T12:00:00+00:00".into(),
        };
        let apply =
            |observation: &ProjectedProviderObservation, tenant: &str, event_seq, applied_seq| {
                project_provider_observation(
                    &tx,
                    tenant,
                    "prj_provider",
                    observation,
                    event_seq,
                    applied_seq,
                    "EVENT",
                    "2026-10-19T12:00:01Z",
                )
            };
        apply(&observation, "ten_provider", 1, 1).unwrap();
        observation.observed_at = "2026-10-19T12:00:00.000000Z".into();
        apply(&observation, "ten_provider", 1, 2).unwrap();
        assert!(
            apply(&observation, "ten_other", 1, 3)
                .unwrap_err()
                .to_string()
                .contains("CLOUD_REPLAY_MISMATCH")
        );
        observation.data = json!({"linked": false});
        assert!(
            apply(&observation, "ten_provider", 1, 3)
                .unwrap_err()
                .to_string()
                .contains("CLOUD_REPLAY_MISMATCH")
        );
        observation.data = json!({"linked": true});
        observation.assurance = "agent-reported".into();
        assert!(
            apply(&observation, "ten_provider", 1, 3)
                .unwrap_err()
                .to_string()
                .contains("CLOUD_PROJECTION_INVALID")
        );
        observation.assurance = "provider-verified".into();
        assert!(apply(&observation, "ten_provider", 4, 3).is_err());
        let graph_count: i64 = tx
            .query_row("SELECT COUNT(*) FROM graph_nodes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            graph_count, 0,
            "provider evidence grants no agent graph authority"
        );
        let mut payload = serde_json::to_value(&observation).unwrap();
        payload["new_authority"] = json!(true);
        assert!(serde_json::from_value::<ProjectedProviderObservation>(payload).is_err());
    }

    /// Cloud's own progress still arrives, for a row nothing here has touched.
    #[test]
    fn cloud_moves_an_intent_until_something_here_does() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("foremerge.db")).unwrap();
        ensure_replication_state(&store, "prj_remote").unwrap();
        let mut conn = store.lock().unwrap();
        let tx = Store::immediate_tx(&mut conn).unwrap();
        ensure_projection_state_tx(
            &tx,
            "prj_remote",
            Some("ten_remote"),
            "2026-10-19T12:00:00Z",
        )
        .unwrap();
        let agent: Agent = serde_json::from_value(json!({
            "id": "agt_remote", "name": "remote", "model": null, "capabilities": [],
            "worktree": null, "git_branch": null, "git_head": null, "status": "ACTIVE",
            "registered_at": "2026-10-19T12:00:00Z"
        }))
        .unwrap();
        project_agent(
            &tx,
            "prj_remote",
            "ten_remote",
            &agent,
            1,
            "EVENT",
            "2026-10-19T12:00:00Z",
        )
        .unwrap();
        let apply = |seq: u64, status: &str, minute: u64| {
            let intent: Intent = serde_json::from_value(json!({
                "id": "int_remote", "agent_id": "agt_remote", "task_id": "tsk_remote",
                "task": "remote", "summary": "Remote work", "rationale": null,
                "scopes": [], "depends_on": [], "metadata": {}, "status": status,
                "created_at": "2026-10-19T12:00:00Z",
                "updated_at": format!("2026-10-19T12:{minute:02}:00Z")
            }))
            .unwrap();
            project_intent(
                &tx,
                "prj_remote",
                "ten_remote",
                &intent,
                seq,
                "SNAPSHOT",
                "2026-10-19T13:00:00Z",
            )
            .unwrap();
            tx.query_row(
                "SELECT status, updated_at FROM intents WHERE id = 'int_remote'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .unwrap()
        };
        let at = |status: &str, time: &str| (status.to_string(), time.to_string());
        assert_eq!(apply(2, "INTENT", 1), at("INTENT", "2026-10-19T12:01:00Z"));
        assert_eq!(
            apply(3, "CLAIMED", 2),
            at("CLAIMED", "2026-10-19T12:02:00Z")
        );
        assert_eq!(
            apply(4, "IN_PROGRESS", 3),
            at("IN_PROGRESS", "2026-10-19T12:03:00Z")
        );
        // Activity here that changed no status, written with another offset.
        tx.execute(
            "UPDATE intents SET updated_at = '2026-10-19T14:10:00+02:00'",
            [],
        )
        .unwrap();
        assert_eq!(
            apply(5, "IN_PROGRESS", 4),
            at("IN_PROGRESS", "2026-10-19T14:10:00+02:00")
        );
        tx.execute(
            "UPDATE intents SET status = 'DISCARDED', updated_at = '2026-10-19T12:20:00Z'",
            [],
        )
        .unwrap();
        assert_eq!(
            apply(6, "IN_PROGRESS", 30),
            at("DISCARDED", "2026-10-19T12:20:00Z")
        );
    }

    #[test]
    fn canonical_json_sorts_every_object_level() {
        let first = json!({"z": 1, "a": {"y": 2, "b": 3}});
        let second = json!({"a": {"b": 3, "y": 2}, "z": 1});
        assert_eq!(
            canonical_json_bytes(&first).unwrap(),
            canonical_json_bytes(&second).unwrap()
        );
        assert_eq!(
            String::from_utf8(canonical_json_bytes(&first).unwrap()).unwrap(),
            r#"{"a":{"b":3,"y":2},"z":1}"#
        );
    }

    #[test]
    fn command_failure_diagnostics_are_bounded_before_persistence() {
        let failure = CommandPostError::new(
            "CLOUD_API_ERROR",
            format!("prefix {}", "é".repeat(4_000)),
            false,
        )
        .with_response(
            StatusCode::CONFLICT,
            Some(json!({"payload": "x".repeat(MAX_COMMAND_ERROR_DETAILS_BYTES * 2)})),
            Some("9\nforged".to_string()),
        );
        assert!(failure.message.len() <= MAX_COMMAND_ERROR_MESSAGE_BYTES);
        assert!(failure.message.is_char_boundary(failure.message.len()));
        assert!(
            serde_json::to_vec(failure.details.as_ref().unwrap())
                .unwrap()
                .len()
                <= MAX_COMMAND_ERROR_DETAILS_BYTES
        );
        assert_eq!(failure.details.as_ref().unwrap()["truncated"], true);
        assert!(failure.retry_after.is_none());
    }

    #[test]
    fn auth_recovery_publication_never_clobbers_an_existing_locator() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("foremerge").join("cloud.json");
        let recovery = |credential_ref: &str| CloudAuthRecovery {
            version: AUTH_RECOVERY_VERSION,
            credential_ref: credential_ref.to_string(),
            base_url: "https://cloud.example".to_string(),
            connector_id: Some("conn_test".to_string()),
            tenant_id: Some("ten_test".to_string()),
            project_id: Some("prj_test".to_string()),
            origin_id: Some("orgn_test".to_string()),
            created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true),
        };
        let first = "keyring:fmc_11111111111111111111111111111111";
        let second = "keyring:fmc_22222222222222222222222222222222";
        save_auth_recovery_at(&config_path, &recovery(first)).unwrap();
        let error = save_auth_recovery_at(&config_path, &recovery(second))
            .expect_err("second recovery locator cannot replace the first");
        assert!(format!("{error:#}").contains("CLOUD_LOGIN_RECOVERY_REQUIRED"));
        assert_eq!(
            load_auth_recovery_optional_at(&config_path)
                .unwrap()
                .unwrap()
                .credential_ref,
            first
        );
    }

    #[test]
    fn command_hash_matches_the_coordinator_golden_material() {
        let command = Command::RegisterAgent(RegisterAgentRequest {
            agent_id: None,
            name: "cloud-agent-1".into(),
            model: Some("test".into()),
            capabilities: vec!["testing".into()],
            worktree: None,
        });
        assert_eq!(
            command_body_hash(&command).unwrap(),
            "sha256:291fb6f2a139df699f7f670c081dfb713c9a58b239acc3884e121a84a7910ddc"
        );
    }

    #[test]
    fn stale_delivery_failures_cannot_overwrite_a_newer_lease() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("foremerge.db")).unwrap();
        let now = Utc::now().to_rfc3339();
        {
            let conn = store.lock().unwrap();
            conn.execute(
                "INSERT INTO cloud_link_generations(
                   link_id, config_version, base_url, tenant_id, project_id, origin_id,
                   state, sequence_status, last_origin_seq, observed_project_version,
                   linked_at, tenant_bound_at, superseded_at, created_at, updated_at
                 ) VALUES('lnk_1', 2, 'https://cloud.example/', 'ten_1', 'prj_1',
                          'orgn_1', 'ACTIVE', 'READY', 1, 0, ?1, ?1, NULL, ?1, ?1)",
                [&now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cloud_outbox(
                   command_id, link_id, tenant_id, project_id, origin_id, origin_seq,
                   schema_version, body_hash, expected_project_version, envelope_hash,
                   envelope_json, state, attempt_count, created_at, updated_at
                 ) VALUES('cmd_1', 'lnk_1', 'ten_1', 'prj_1', 'orgn_1', 1, 1,
                          'sha256:test', 0, 'sha256:test', '{}', 'IN_FLIGHT', 2, ?1, ?1)",
                [&now],
            )
            .unwrap();
        }

        let retry_failure = CommandPostError::new("CLOUD_UNAVAILABLE", "test retry failure", true);
        let retry_error =
            schedule_outbox_retry(&store, "cmd_1", &retry_failure, Duration::from_millis(1), 1)
                .unwrap_err();
        assert!(retry_error.to_string().contains("CLOUD_OUTBOX_LEASE_LOST"));
        let terminal_failure =
            CommandPostError::new("CLOUD_API_ERROR", "test terminal failure", false);
        let failure_error = mark_outbox_failed(&store, "cmd_1", &terminal_failure, 1).unwrap_err();
        assert!(
            failure_error
                .to_string()
                .contains("CLOUD_OUTBOX_LEASE_LOST")
        );

        let conn = store.lock().unwrap();
        let state: (String, i64, Option<String>) = conn
            .query_row(
                "SELECT state, attempt_count, last_error_code
                 FROM cloud_outbox WHERE command_id = 'cmd_1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, ("IN_FLIGHT".into(), 2, None));
    }

    #[tokio::test]
    async fn cancelling_a_stalled_refresh_releases_its_lease_for_immediate_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("foremerge.db")).unwrap();
        let config_path = temp.path().join("foremerge").join("cloud.json");
        let now = Utc::now().to_rfc3339();
        let config = CloudLinkConfig {
            version: CONFIG_VERSION,
            link_id: "lnk_refresh_cancel".to_string(),
            project_id: "prj_refresh_cancel".to_string(),
            base_url: "https://cloud.example".to_string(),
            origin_id: "orgn_refresh_cancel".to_string(),
            credential_ref: "keyring:fmc_11111111111111111111111111111111".to_string(),
            linked_at: now.clone(),
        };
        save_config_at(&config_path, &config).unwrap();
        {
            let conn = store.lock().unwrap();
            conn.execute(
                "INSERT INTO cloud_link_generations(
                   link_id, config_version, base_url, tenant_id, connector_id,
                   project_id, origin_id, state, sequence_status, last_origin_seq,
                   observed_project_version, linked_at, tenant_bound_at,
                   superseded_at, created_at, updated_at
                 ) VALUES(?1, 2, ?2, 'ten_refresh_cancel', 'conn_refresh_cancel',
                          ?3, ?4, 'ACTIVE', 'READY', 0, 0, ?5, ?5, NULL, ?5, ?5)",
                params![
                    config.link_id,
                    config.base_url,
                    config.project_id,
                    config.origin_id,
                    now
                ],
            )
            .unwrap();
        }

        let stalled_store = store.clone();
        let stalled_config = config.clone();
        let stalled_path = config_path.clone();
        let cancelled = tokio::time::timeout(Duration::from_millis(10), async move {
            let lease =
                claim_credential_refresh_lease(&stalled_store, &stalled_path, &stalled_config)
                    .unwrap();
            let _guard = CredentialRefreshLeaseGuard::new(&stalled_store, &stalled_config, lease);
            std::future::pending::<()>().await;
        })
        .await;
        assert!(cancelled.is_err(), "simulated refresh must be cancelled");

        let lease_state: (Option<String>, Option<String>) = store
            .lock()
            .unwrap()
            .query_row(
                "SELECT credential_refresh_lease_id, credential_refresh_lease_expires_at
                 FROM cloud_link_generations WHERE link_id = ?1",
                [&config.link_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(lease_state, (None, None));

        let recovered = claim_credential_refresh_lease(&store, &config_path, &config)
            .expect("the same stable refresh marker can reclaim immediately");
        let mut recovered_guard = CredentialRefreshLeaseGuard::new(&store, &config, recovered);
        recovered_guard.release().unwrap();
    }

    #[test]
    fn transaction_enqueue_rejects_a_superseded_link_generation() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("foremerge.db")).unwrap();
        let now = Utc::now().to_rfc3339();
        let stale_config = CloudLinkConfig {
            version: CONFIG_VERSION,
            link_id: "lnk_stale".to_string(),
            project_id: "prj_1".to_string(),
            base_url: "https://cloud-a.example".to_string(),
            origin_id: "orgn_1".to_string(),
            credential_ref: "env:PATH".to_string(),
            linked_at: now.clone(),
        };
        let mut conn = store.lock().unwrap();
        conn.execute(
            "INSERT INTO cloud_link_generations(
               link_id, config_version, base_url, tenant_id, project_id, origin_id,
               state, sequence_status, last_origin_seq, observed_project_version,
               linked_at, tenant_bound_at, superseded_at, created_at, updated_at
             ) VALUES(?1, 2, ?2, 'ten_1', ?3, ?4, 'SUPERSEDED', 'READY', 0, 0,
                      ?5, ?5, ?5, ?5, ?5)",
            params![
                stale_config.link_id,
                stale_config.base_url,
                stale_config.project_id,
                stale_config.origin_id,
                now
            ],
        )
        .unwrap();
        let tx = Store::immediate_tx(&mut conn).unwrap();
        let error = enqueue_command_tx(
            &tx,
            &stale_config,
            CloudEnqueueRequest {
                command: Command::RegisterAgent(RegisterAgentRequest {
                    agent_id: None,
                    name: "stale".to_string(),
                    model: None,
                    capabilities: Vec::new(),
                    worktree: None,
                }),
                correlation_id: None,
                causation_id: None,
            },
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("CLOUD_LINK_STALE"));
        tx.rollback().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM cloud_outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn raw_credentials_are_refused_without_echoing_them() {
        let secret = "super-secret-token";
        let error = validate_credential_ref(secret).unwrap_err().to_string();
        assert!(!error.contains(secret));
        assert!(error.contains("env:VARIABLE"));
    }

    #[test]
    fn client_privacy_boundary_rejects_disallowed_classes_before_enqueue() {
        validate_cloud_command_payload(&json!({
            "type": "publish_intent",
            "data": {
                "intent_id": "int_1",
                "task_id": "tsk_1",
                "agent_id": "agt_1",
                "task": "safe task",
                "summary": "safe summary",
                "rationale": null,
                "metadata": {},
                "scopes": [],
                "depends_on": []
            }
        }))
        .expect("minimal coordination facts are allowed");

        for payload in [
            json!({"metadata": {"private_key": "nope"}}),
            json!({"env": {"TOKEN": "nope"}}),
            json!({"rationale": "private reasoning"}),
            json!({"worktree": "/Users/private/repository"}),
            json!({"nested": {"stdout": "full output"}}),
        ] {
            let error = validate_cloud_command_payload(&payload)
                .expect_err("private data class must fail locally");
            assert!(format!("{error:#}").starts_with("DISALLOWED_DATA_CLASS:"));
        }

        let error = validate_cloud_command_payload(&json!({"summary": "x".repeat(32_769)}))
            .expect_err("oversized text must fail locally");
        assert!(format!("{error:#}").starts_with("FIELD_TOO_LARGE:"));
    }

    #[test]
    fn client_privacy_boundary_allows_only_typed_resolution_rationale() {
        let lifecycle =
            Command::ApproveConflictResolution(crate::protocol::ApproveConflictResolutionRequest {
                approval_id: "apr_1".to_string(),
                conflict_id: "cfl_1".to_string(),
                agent_id: "agt_1".to_string(),
                resolution: "Keep the additive contract".to_string(),
                rationale: "It preserves both callers".to_string(),
            });
        validate_cloud_command_payload(&serde_json::to_value(lifecycle).unwrap())
            .expect("typed proposal rationale is an intentional shared field");

        let publish = json!({
            "type": "publish_intent",
            "data": {"rationale": "private local reasoning"}
        });
        let error = validate_cloud_command_payload(&publish)
            .expect_err("intent rationale remains local-only");
        assert!(format!("{error:#}").starts_with("DISALLOWED_DATA_CLASS:"));
    }

    #[test]
    fn snapshot_canonical_bytes_include_provider_observations() {
        let snapshot = ProjectSnapshot {
            snapshot_id: "snp_1".into(),
            schema_version: SCHEMA_VERSION,
            tenant_id: "ten_1".into(),
            project_id: "prj_1".into(),
            project_version: 0,
            head_seq: 0,
            head_hash: "GENESIS".into(),
            earliest_available_seq: 1,
            created_at: "2026-08-29T00:00:00.000000Z".into(),
            projections: crate::protocol::sync::SnapshotProjections {
                agents: vec![],
                intents: vec![],
                claims: vec![],
                conflicts: vec![],
                provider_observations: vec![ProviderObservation {
                    observation_id: "obs_1".into(),
                    provider: "github".into(),
                    kind: "pull_request".into(),
                    subject: json!({"number": 1}),
                    data: json!({"state": "open"}),
                    assurance: "provider_observed".into(),
                    observed_at: "2026-08-29T00:00:00.000000Z".into(),
                    received_at: "2026-08-29T00:00:00.000000Z".into(),
                    event_seq: 0,
                }],
                coordination_messages: vec![],
                conflict_resolution_approvals: vec![],
                conflict_resolutions: vec![],
            },
            payload_hash: String::new(),
            signature: crate::protocol::sync::SnapshotSignature {
                algorithm: "Ed25519".into(),
                key_id: "key_1".into(),
                value: String::new(),
            },
        };
        let value: Value =
            serde_json::from_slice(&snapshot_canonical_bytes(&snapshot).unwrap()).unwrap();
        assert_eq!(
            value["projections"]["provider_observations"][0]["observation_id"],
            "obs_1"
        );
        assert_eq!(value["tenant_id"], "ten_1");
    }
}
