use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path as AxumPath, Query, State},
    http::{HeaderValue, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{Duration as ChronoDuration, Utc};
use ed25519_dalek::{Signer, SigningKey};
use foremerge::protocol::sync::{
    CanonicalEvent, Command as SyncCommand, CommandEnvelope, CommandReceipt,
    ConflictResolutionApprovedPayload, ConflictResolvedPayload, CoordinationSentPayload, EventPage,
    ProjectSnapshot, ProviderObservation, SCHEMA_VERSION, SnapshotProjections, SnapshotSignature,
    SnapshotVerificationKey, StartWorkCommand, SyncStatus,
};
use foremerge::protocol::{
    ConflictLifecycleStatus, ConflictResolution, ConflictResolutionApproval,
    ConflictStatusTransition, CoordinationMessage,
};
use foremerge::{
    Foremerge, Store, api,
    cloud::{
        self, CloudAbandonOriginRequest, CloudEnqueueRequest, CloudLinkRequest, DeliveryOptions,
        SyncOptions, canonical_event_hash, snapshot_canonical_bytes,
    },
    git, mcp,
    model::{
        Agent, ClaimWorkRequest, Conflict, Intent, Operation, PublishIntentRequest,
        RegisterAgentRequest, ResolveConflictRequest, Scope, ScopeClaim,
    },
};
use http_body_util::BodyExt;
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const PROJECT_ID: &str = "prj_cloud_test";
const TENANT_ID: &str = "ten_cloud_test";
const ORIGIN_ID: &str = "orgn_cloud_test";

struct RepoFixture {
    _temp: TempDir,
    root: PathBuf,
    database: PathBuf,
    store: Store,
}

#[derive(Clone)]
struct MockCloud {
    inner: Arc<MockCloudInner>,
}

struct MockCloudInner {
    status: SyncStatus,
    pages: BTreeMap<u64, EventPage>,
    snapshot: ProjectSnapshot,
    key: SnapshotVerificationKey,
    requested_after: Mutex<Vec<u64>>,
    status_failures_remaining: Mutex<usize>,
    status_requests: AtomicUsize,
    command_requests: Mutex<Vec<CommandEnvelope>>,
    command_request_bodies: Mutex<Vec<Vec<u8>>>,
    command_receipts: Mutex<BTreeMap<String, CommandReceipt>>,
    command_failures_remaining: Mutex<usize>,
    malformed_command_successes_remaining: Mutex<usize>,
    command_delay_millis: AtomicU64,
    command_error: Mutex<Option<MockCommandError>>,
    commit_before_command_failure: bool,
    receipt_project_id: String,
    next_receipt_project_version: AtomicU64,
}

#[derive(Clone)]
struct MockCommandError {
    status: StatusCode,
    body: Value,
    retry_after: Option<String>,
}

struct MockServer {
    base_url: String,
    task: JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Deserialize)]
struct EventQuery {
    after: u64,
    limit: usize,
}

impl MockCloud {
    fn new(status: SyncStatus, pages: BTreeMap<u64, EventPage>) -> Self {
        let (snapshot, key) = signed_snapshot(0, "GENESIS", 1, 0);
        let initial_project_version = status.project_version;
        Self {
            inner: Arc::new(MockCloudInner {
                status,
                pages,
                snapshot,
                key,
                requested_after: Mutex::new(Vec::new()),
                status_failures_remaining: Mutex::new(0),
                status_requests: AtomicUsize::new(0),
                command_requests: Mutex::new(Vec::new()),
                command_request_bodies: Mutex::new(Vec::new()),
                command_receipts: Mutex::new(BTreeMap::new()),
                command_failures_remaining: Mutex::new(0),
                malformed_command_successes_remaining: Mutex::new(0),
                command_delay_millis: AtomicU64::new(0),
                command_error: Mutex::new(None),
                commit_before_command_failure: false,
                receipt_project_id: PROJECT_ID.to_string(),
                next_receipt_project_version: AtomicU64::new(initial_project_version),
            }),
        }
    }

    fn with_snapshot(mut self, snapshot: ProjectSnapshot, key: SnapshotVerificationKey) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("mock state is not shared yet")
            .snapshot = snapshot;
        Arc::get_mut(&mut self.inner)
            .expect("mock state is not shared yet")
            .key = key;
        self
    }

    fn with_status_failures(mut self, count: usize) -> Self {
        *Arc::get_mut(&mut self.inner)
            .expect("mock state is not shared yet")
            .status_failures_remaining
            .get_mut()
            .expect("status failure mutex") = count;
        self
    }

    fn with_command_failures(mut self, count: usize, commit_before_failure: bool) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("mock state is not shared yet");
        *inner
            .command_failures_remaining
            .get_mut()
            .expect("command failure mutex") = count;
        inner.commit_before_command_failure = commit_before_failure;
        self
    }

    fn with_receipt_project(mut self, project_id: &str) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("mock state is not shared yet")
            .receipt_project_id = project_id.to_string();
        self
    }

    fn with_malformed_command_successes(mut self, count: usize) -> Self {
        *Arc::get_mut(&mut self.inner)
            .expect("mock state is not shared yet")
            .malformed_command_successes_remaining
            .get_mut()
            .expect("malformed command response mutex") = count;
        self
    }

    fn with_command_delay_millis(mut self, delay_millis: u64) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("mock state is not shared yet")
            .command_delay_millis = AtomicU64::new(delay_millis);
        self
    }

    fn with_command_error(
        mut self,
        status: StatusCode,
        body: Value,
        retry_after: Option<&str>,
    ) -> Self {
        *Arc::get_mut(&mut self.inner)
            .expect("mock state is not shared yet")
            .command_error
            .get_mut()
            .expect("command error mutex") = Some(MockCommandError {
            status,
            body,
            retry_after: retry_after.map(str::to_string),
        });
        self
    }

    fn set_command_delay_millis(&self, delay_millis: u64) {
        self.inner
            .command_delay_millis
            .store(delay_millis, Ordering::SeqCst);
    }

    fn requested_after(&self) -> Vec<u64> {
        self.inner
            .requested_after
            .lock()
            .expect("request log")
            .clone()
    }

    fn status_requests(&self) -> usize {
        self.inner.status_requests.load(Ordering::SeqCst)
    }

    fn command_requests(&self) -> Vec<CommandEnvelope> {
        self.inner
            .command_requests
            .lock()
            .expect("command request log")
            .clone()
    }

    fn command_request_bodies(&self) -> Vec<Vec<u8>> {
        self.inner
            .command_request_bodies
            .lock()
            .expect("command request body log")
            .clone()
    }
}

async fn spawn_mock(cloud: MockCloud) -> MockServer {
    let app = Router::new()
        .route(
            "/.well-known/foremerge-snapshot-key",
            get(mock_snapshot_key),
        )
        .route("/sync/v1/projects/{project_id}/status", get(mock_status))
        .route("/sync/v1/projects/{project_id}/events", get(mock_events))
        .route(
            "/sync/v1/projects/{project_id}/commands",
            post(mock_command),
        )
        .route(
            "/sync/v1/projects/{project_id}/snapshots/latest",
            get(mock_snapshot),
        )
        .with_state(cloud);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock cloud");
    let address = listener.local_addr().expect("mock cloud address");
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve mock cloud");
    });
    MockServer {
        base_url: format!("http://{address}"),
        task,
    }
}

async fn mock_status(
    AxumPath(project_id): AxumPath<String>,
    State(cloud): State<MockCloud>,
) -> Response {
    cloud.inner.status_requests.fetch_add(1, Ordering::SeqCst);
    if project_id != cloud.inner.status.project_id {
        return StatusCode::NOT_FOUND.into_response();
    }
    let should_fail = {
        let mut remaining = cloud
            .inner
            .status_failures_remaining
            .lock()
            .expect("status failures");
        if *remaining == 0 {
            false
        } else {
            *remaining -= 1;
            true
        }
    };
    if should_fail {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "code": "CLOUD_BUSY",
                    "message": "temporary coordinator overload",
                    "retryable": true
                }
            })),
        )
            .into_response();
    }
    Json(cloud.inner.status.clone()).into_response()
}

async fn mock_events(
    AxumPath(project_id): AxumPath<String>,
    Query(query): Query<EventQuery>,
    State(cloud): State<MockCloud>,
) -> Response {
    if project_id != cloud.inner.status.project_id || query.limit == 0 {
        return StatusCode::NOT_FOUND.into_response();
    }
    cloud
        .inner
        .requested_after
        .lock()
        .expect("request log")
        .push(query.after);
    let page = cloud
        .inner
        .pages
        .get(&query.after)
        .cloned()
        .unwrap_or(EventPage {
            events: Vec::new(),
            project_version: cloud.inner.status.project_version,
            next_after: query.after,
            has_more: false,
        });
    Json(page).into_response()
}

async fn mock_snapshot(
    AxumPath(project_id): AxumPath<String>,
    State(cloud): State<MockCloud>,
) -> Response {
    if project_id != cloud.inner.status.project_id {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(cloud.inner.snapshot.clone()).into_response()
}

async fn mock_snapshot_key(State(cloud): State<MockCloud>) -> Json<SnapshotVerificationKey> {
    Json(cloud.inner.key.clone())
}

async fn mock_command(
    AxumPath(project_id): AxumPath<String>,
    State(cloud): State<MockCloud>,
    body: Bytes,
) -> Response {
    let envelope: CommandEnvelope = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    if project_id != PROJECT_ID
        || envelope.origin_id != ORIGIN_ID
        || cloud::command_body_hash(&envelope.command).ok().as_deref()
            != Some(envelope.body_hash.as_str())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "code": "BODY_HASH_MISMATCH",
                    "message": "invalid mock command envelope",
                    "retryable": false
                }
            })),
        )
            .into_response();
    }
    cloud
        .inner
        .command_requests
        .lock()
        .expect("command request log")
        .push(envelope.clone());
    cloud
        .inner
        .command_request_bodies
        .lock()
        .expect("command request body log")
        .push(body.to_vec());

    let delay_millis = cloud.inner.command_delay_millis.load(Ordering::SeqCst);
    if delay_millis > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay_millis)).await;
    }

    let command_error = cloud
        .inner
        .command_error
        .lock()
        .expect("command error")
        .clone();
    if let Some(error) = command_error {
        let mut response = (error.status, Json(error.body)).into_response();
        if let Some(retry_after) = error.retry_after {
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_str(&retry_after).expect("valid mock Retry-After"),
            );
        }
        return response;
    }

    if let Some(stored) = cloud
        .inner
        .command_receipts
        .lock()
        .expect("command receipts")
        .get(&envelope.command_id)
        .cloned()
    {
        let mut replay = stored;
        replay.replayed = true;
        return Json(replay).into_response();
    }

    let project_version = match envelope.expected_project_version {
        Some(expected) => {
            let next = expected + 1;
            cloud
                .inner
                .next_receipt_project_version
                .fetch_max(next, Ordering::SeqCst);
            next
        }
        None => {
            cloud
                .inner
                .next_receipt_project_version
                .fetch_add(1, Ordering::SeqCst)
                + 1
        }
    };
    let receipt = CommandReceipt {
        command_id: envelope.command_id.clone(),
        project_id: cloud.inner.receipt_project_id.clone(),
        project_version,
        first_event_seq: Some(envelope.origin_seq),
        last_event_seq: Some(envelope.origin_seq),
        replayed: false,
        result: json!({"accepted": true}),
    };
    let malformed_success = {
        let mut remaining = cloud
            .inner
            .malformed_command_successes_remaining
            .lock()
            .expect("malformed command responses");
        if *remaining == 0 {
            false
        } else {
            *remaining -= 1;
            true
        }
    };
    if malformed_success {
        cloud
            .inner
            .command_receipts
            .lock()
            .expect("command receipts")
            .insert(envelope.command_id.clone(), receipt);
        return (StatusCode::OK, "{malformed-receipt").into_response();
    }
    let should_fail = {
        let mut remaining = cloud
            .inner
            .command_failures_remaining
            .lock()
            .expect("command failures");
        if *remaining == 0 {
            false
        } else {
            *remaining -= 1;
            true
        }
    };
    if should_fail {
        if cloud.inner.commit_before_command_failure {
            cloud
                .inner
                .command_receipts
                .lock()
                .expect("command receipts")
                .insert(envelope.command_id.clone(), receipt);
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "code": "CLOUD_BUSY",
                    "message": "temporary coordinator overload",
                    "retryable": true
                }
            })),
        )
            .into_response();
    }
    cloud
        .inner
        .command_receipts
        .lock()
        .expect("command receipts")
        .insert(envelope.command_id.clone(), receipt.clone());
    Json(receipt).into_response()
}

fn git<I, S>(cwd: &Path, args: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn create_repo() -> RepoFixture {
    let temp = tempfile::tempdir().expect("create fixture directory");
    let root = temp.path().join("repo");
    fs::create_dir(&root).expect("create repository directory");
    git(&root, ["init", "--quiet"]);
    let database = git::resolve_database_path(&root, None);
    let store = Store::open(&database).expect("open store");
    RepoFixture {
        _temp: temp,
        root,
        database,
        store,
    }
}

fn add_linked_worktree(repo: &RepoFixture) -> PathBuf {
    fs::write(repo.root.join("fixture.txt"), "shared repository\n").unwrap();
    git(&repo.root, ["config", "user.name", "Foremerge Test"]);
    git(
        &repo.root,
        ["config", "user.email", "foremerge-test@example.invalid"],
    );
    git(&repo.root, ["add", "fixture.txt"]);
    git(&repo.root, ["commit", "--quiet", "-m", "fixture"]);
    let second = repo._temp.path().join("repo-second-worktree");
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo.root)
        .args(["worktree", "add", "--quiet", "--detach"])
        .arg(&second)
        .arg("HEAD")
        .output()
        .expect("add linked worktree");
    assert!(
        output.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    second
}

fn link(repo: &RepoFixture, server: &MockServer) {
    link_base(repo, &server.base_url, ORIGIN_ID, false).expect("link cloud project");
}

fn link_base(
    repo: &RepoFixture,
    base_url: &str,
    origin_id: &str,
    force: bool,
) -> anyhow::Result<cloud::CloudStatus> {
    let linked = cloud::link(
        &repo.store,
        &repo.root,
        CloudLinkRequest {
            project_id: PROJECT_ID.to_string(),
            base_url: base_url.to_string(),
            origin_id: Some(origin_id.to_string()),
            credential_ref: "env:PATH".to_string(),
            force,
        },
    )?;
    assert!(linked.linked);
    assert!(!linked.local_history_queued);
    assert_eq!(
        linked.mutation_mode,
        "agent_intent_and_conflict_lifecycle_publish_through"
    );
    Ok(linked)
}

fn bind_active_generation(repo: &RepoFixture, observed_project_version: u64) -> String {
    let now = Utc::now().to_rfc3339();
    let conn = Connection::open(&repo.database).expect("open fixture database");
    let link_id: String = conn
        .query_row(
            "SELECT link_id FROM cloud_link_generations WHERE state = 'ACTIVE'",
            [],
            |row| row.get(0),
        )
        .expect("active link generation");
    conn.execute(
        "UPDATE cloud_link_generations
         SET tenant_id = ?2, tenant_bound_at = COALESCE(tenant_bound_at, ?3),
             observed_project_version = MAX(COALESCE(observed_project_version, 0), ?4),
             updated_at = ?3
         WHERE link_id = ?1",
        params![
            link_id,
            TENANT_ID,
            now,
            i64::try_from(observed_project_version).unwrap()
        ],
    )
    .expect("bind fixture generation");
    link_id
}

fn command_envelope(origin_seq: u64) -> CommandEnvelope {
    let command = SyncCommand::RegisterAgent(RegisterAgentRequest {
        agent_id: None,
        name: format!("cloud-agent-{origin_seq}"),
        model: Some("test".to_string()),
        capabilities: vec!["testing".to_string()],
        worktree: None,
    });
    CommandEnvelope {
        schema_version: SCHEMA_VERSION,
        command_id: format!("cmd_{origin_seq}"),
        origin_id: ORIGIN_ID.to_string(),
        origin_seq,
        body_hash: cloud::command_body_hash(&command).expect("command body hash"),
        expected_project_version: Some(origin_seq - 1),
        correlation_id: None,
        causation_id: None,
        command,
    }
}

fn seed_outbox(
    repo: &RepoFixture,
    envelope: &CommandEnvelope,
    state: &str,
    attempt_count: u64,
    lease_expires_at: Option<String>,
) {
    let now = Utc::now().to_rfc3339();
    let link_id = bind_active_generation(repo, 0);
    let conn = Connection::open(&repo.database).expect("reopen outbox fixture database");
    conn.execute(
        "UPDATE cloud_link_generations
         SET tenant_id = ?2, tenant_bound_at = COALESCE(tenant_bound_at, ?3),
             observed_project_version = COALESCE(observed_project_version, 0),
             last_origin_seq = MAX(last_origin_seq, ?4), updated_at = ?3
         WHERE link_id = ?1",
        params![
            link_id,
            TENANT_ID,
            now,
            i64::try_from(envelope.origin_seq).unwrap()
        ],
    )
    .expect("bind outbox fixture generation");
    let envelope_json = serde_json::to_string(envelope).unwrap();
    let envelope_hash = format!("sha256:{:x}", Sha256::digest(envelope_json.as_bytes()));
    conn.execute(
        "INSERT INTO cloud_outbox(
           command_id, link_id, tenant_id, project_id, origin_id, origin_seq,
           schema_version, body_hash, expected_project_version, envelope_hash,
           envelope_json, state, attempt_count, last_attempt_at, in_flight_at,
           lease_expires_at, next_attempt_at, last_error_code, created_at, updated_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                  NULL, NULL, ?14, NULL, NULL, ?15, ?15)",
        params![
            envelope.command_id,
            link_id,
            TENANT_ID,
            PROJECT_ID,
            envelope.origin_id,
            i64::try_from(envelope.origin_seq).unwrap(),
            i64::from(envelope.schema_version),
            envelope.body_hash,
            i64::try_from(envelope.expected_project_version.unwrap()).unwrap(),
            envelope_hash,
            envelope_json,
            state,
            i64::try_from(attempt_count).unwrap(),
            lease_expires_at,
            now,
        ],
    )
    .expect("seed cloud outbox");
}

fn outbox_state(repo: &RepoFixture, command_id: &str) -> (String, u64, Option<String>) {
    let conn = Connection::open(&repo.database).expect("open outbox fixture database");
    conn.query_row(
        "SELECT state, attempt_count, last_error_code FROM cloud_outbox WHERE command_id = ?1",
        [command_id],
        |row| {
            Ok((
                row.get(0)?,
                u64::try_from(row.get::<_, i64>(1)?).unwrap(),
                row.get(2)?,
            ))
        },
    )
    .expect("read outbox state")
}

fn receipt_count(repo: &RepoFixture, command_id: &str) -> u64 {
    let conn = Connection::open(&repo.database).expect("open receipt fixture database");
    u64::try_from(
        conn.query_row(
            "SELECT COUNT(*) FROM cloud_command_receipts WHERE command_id = ?1",
            [command_id],
            |row| row.get::<_, i64>(0),
        )
        .expect("count command receipts"),
    )
    .unwrap()
}

fn local_event_count(repo: &RepoFixture) -> u64 {
    let conn = Connection::open(&repo.database).expect("open local event database");
    u64::try_from(
        conn.query_row("SELECT COUNT(*) FROM events", [], |row| {
            row.get::<_, i64>(0)
        })
        .expect("count local events"),
    )
    .unwrap()
}

fn projection_provenance_count(repo: &RepoFixture, provenance: &str) -> u64 {
    let conn = Connection::open(&repo.database).expect("open projection database");
    u64::try_from(
        conn.query_row(
            "SELECT COUNT(*) FROM cloud_projection_entities WHERE provenance = ?1",
            [provenance],
            |row| row.get::<_, i64>(0),
        )
        .expect("count projection provenance"),
    )
    .unwrap()
}

fn supported_projection_rows(repo: &RepoFixture) -> Value {
    let conn = Connection::open(&repo.database).expect("open projection database");
    let mut agents_statement = conn
        .prepare(
            "SELECT id, name, model, capabilities_json, worktree, git_branch, git_head,
                    status, registered_at
             FROM agents ORDER BY id",
        )
        .unwrap();
    let agents = agents_statement
        .query_map([], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "model": row.get::<_, Option<String>>(2)?,
                "capabilities": serde_json::from_str::<Value>(&row.get::<_, String>(3)?).unwrap(),
                "worktree": row.get::<_, Option<String>>(4)?,
                "git_branch": row.get::<_, Option<String>>(5)?,
                "git_head": row.get::<_, Option<String>>(6)?,
                "status": row.get::<_, String>(7)?,
                "registered_at": row.get::<_, String>(8)?,
            }))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    drop(agents_statement);
    let mut intents_statement = conn
        .prepare(
            "SELECT i.id, i.agent_id, i.task_id, t.title, i.summary, i.rationale,
                    i.scopes_json, i.depends_on_json, i.metadata_json, i.status,
                    i.created_at, i.updated_at
             FROM intents i JOIN tasks t ON t.id = i.task_id ORDER BY i.id",
        )
        .unwrap();
    let intents = intents_statement
        .query_map([], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "agent_id": row.get::<_, String>(1)?,
                "task_id": row.get::<_, String>(2)?,
                "task": row.get::<_, String>(3)?,
                "summary": row.get::<_, String>(4)?,
                "rationale": row.get::<_, Option<String>>(5)?,
                "scopes": serde_json::from_str::<Value>(&row.get::<_, String>(6)?).unwrap(),
                "depends_on": serde_json::from_str::<Value>(&row.get::<_, String>(7)?).unwrap(),
                "metadata": serde_json::from_str::<Value>(&row.get::<_, String>(8)?).unwrap(),
                "status": row.get::<_, String>(9)?,
                "created_at": row.get::<_, String>(10)?,
                "updated_at": row.get::<_, String>(11)?,
            }))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    json!({ "agents": agents, "intents": intents })
}

fn event(seq: u64, prev_hash: &str) -> CanonicalEvent {
    let created_at = format!("2026-08-28T12:00:{seq:02}.000000Z");
    let agent = agent_record(seq, &created_at);
    agent_event(seq, prev_hash, agent)
}

fn agent_record(seq: u64, registered_at: &str) -> Agent {
    Agent {
        id: format!("agt_{seq}"),
        name: format!("cloud-agent-{seq}"),
        model: Some("test-model".to_string()),
        capabilities: vec!["testing".to_string()],
        worktree: None,
        git_branch: None,
        git_head: None,
        status: "ACTIVE".to_string(),
        registered_at: registered_at.to_string(),
    }
}

fn agent_event(seq: u64, prev_hash: &str, agent: Agent) -> CanonicalEvent {
    let created_at = format!("2026-08-28T12:00:{seq:02}.000000Z");
    let mut event = CanonicalEvent {
        tenant_id: TENANT_ID.to_string(),
        project_id: PROJECT_ID.to_string(),
        seq,
        event_id: format!("evt_{seq}"),
        schema_version: SCHEMA_VERSION,
        event_type: "agent.registered".to_string(),
        entity_type: "agent".to_string(),
        entity_id: agent.id.clone(),
        actor_id: Some(agent.id.clone()),
        payload: json!({
            "agent": agent,
            "assurance": "authenticated_client_reported"
        }),
        created_at,
        prev_hash: prev_hash.to_string(),
        event_hash: String::new(),
    };
    event.event_hash = canonical_event_hash(&event).expect("hash event");
    event
}

fn intent_record(agent_id: &str, intent_id: &str, task_id: &str, created_at: &str) -> Intent {
    Intent {
        id: intent_id.to_string(),
        agent_id: agent_id.to_string(),
        task_id: task_id.to_string(),
        task: "coordinate replay".to_string(),
        summary: "Coordinate replay-complete projections".to_string(),
        rationale: None,
        scopes: vec![ScopeClaim::new(
            Scope::new("component", "cloud-replay"),
            Operation::Modify,
        )],
        depends_on: Vec::new(),
        metadata: json!({}),
        status: "INTENT".to_string(),
        created_at: created_at.to_string(),
        updated_at: created_at.to_string(),
        open_conflicts: None,
        warnings: Vec::new(),
    }
}

fn intent_event(seq: u64, prev_hash: &str, intent: Intent) -> CanonicalEvent {
    let mut event = CanonicalEvent {
        tenant_id: TENANT_ID.to_string(),
        project_id: PROJECT_ID.to_string(),
        seq,
        event_id: format!("evt_{seq}"),
        schema_version: SCHEMA_VERSION,
        event_type: "intent.published".to_string(),
        entity_type: "intent".to_string(),
        entity_id: intent.id.clone(),
        actor_id: Some(intent.agent_id.clone()),
        payload: serde_json::to_value(intent).expect("serialize intent event"),
        created_at: format!("2026-08-28T12:00:{seq:02}.000000Z"),
        prev_hash: prev_hash.to_string(),
        event_hash: String::new(),
    };
    event.event_hash = canonical_event_hash(&event).expect("hash event");
    event
}

fn conflict_record(
    id: &str,
    source_intent_id: &str,
    target_intent_id: &str,
    detected_at: &str,
) -> Conflict {
    Conflict {
        id: id.to_string(),
        kind: "shared_contract".to_string(),
        severity: "MEDIUM".to_string(),
        score: 0.8,
        source_intent_id: Some(source_intent_id.to_string()),
        target_intent_id: target_intent_id.to_string(),
        scope: Some(Scope::new("component", "cloud-replay")),
        explanation: "Both intents change `cloud-replay`; coordinate the shared contract."
            .to_string(),
        suggestion: "Coordinate the contract before either implementation proceeds.".to_string(),
        evidence: json!({
            "rule": "FM-C003",
            "asserted": true,
            "source_scope": "component:cloud-replay",
            "target_scope": "component:cloud-replay"
        }),
        status: "OPEN".to_string(),
        detected_at: detected_at.to_string(),
        previously_settled: false,
    }
}

fn conflict_event(seq: u64, prev_hash: &str, conflict: Conflict, actor_id: &str) -> CanonicalEvent {
    let mut event = CanonicalEvent {
        tenant_id: TENANT_ID.to_string(),
        project_id: PROJECT_ID.to_string(),
        seq,
        event_id: format!("evt_conflict_{seq}"),
        schema_version: SCHEMA_VERSION,
        event_type: "conflict.detected".to_string(),
        entity_type: "conflict".to_string(),
        entity_id: conflict.id.clone(),
        actor_id: Some(actor_id.to_string()),
        payload: serde_json::to_value(conflict).expect("serialize conflict event"),
        created_at: format!("2026-08-28T12:00:{seq:02}.000000Z"),
        prev_hash: prev_hash.to_string(),
        event_hash: String::new(),
    };
    event.event_hash = canonical_event_hash(&event).expect("hash conflict event");
    event
}

fn lifecycle_event(
    seq: u64,
    prev_hash: &str,
    event_type: &str,
    entity_type: &str,
    entity_id: &str,
    actor_id: &str,
    payload: Value,
) -> CanonicalEvent {
    let mut event = CanonicalEvent {
        tenant_id: TENANT_ID.to_string(),
        project_id: PROJECT_ID.to_string(),
        seq,
        event_id: format!("evt_lifecycle_{seq}"),
        schema_version: SCHEMA_VERSION,
        event_type: event_type.to_string(),
        entity_type: entity_type.to_string(),
        entity_id: entity_id.to_string(),
        actor_id: Some(actor_id.to_string()),
        payload,
        created_at: format!("2026-08-28T12:00:{seq:02}.000000Z"),
        prev_hash: prev_hash.to_string(),
        event_hash: String::new(),
    };
    event.event_hash = canonical_event_hash(&event).expect("hash lifecycle event");
    event
}

fn resolved_conflict_history() -> (
    Agent,
    Agent,
    Intent,
    Intent,
    Conflict,
    CoordinationMessage,
    ConflictResolutionApproval,
    ConflictResolution,
    Vec<CanonicalEvent>,
) {
    let (agent_a, agent_b, intent_a, intent_b, mut conflict, mut events) = conflict_history();
    let message = CoordinationMessage {
        id: "msg_cloud_resolution".to_string(),
        from_agent_id: agent_a.id.clone(),
        to_agent_id: agent_b.id.clone(),
        message: "Please approve the additive contract.".to_string(),
        conflict_id: Some(conflict.id.clone()),
        changeset_id: None,
        status: "UNREAD".to_string(),
        created_at: "2026-08-28T12:00:06.000000Z".to_string(),
    };
    let event_6 = lifecycle_event(
        6,
        &events.last().unwrap().event_hash,
        "coordination.sent",
        "coordination_message",
        &message.id,
        &agent_a.id,
        serde_json::to_value(CoordinationSentPayload {
            message: message.clone(),
            transition: ConflictStatusTransition {
                from: ConflictLifecycleStatus::Open,
                to: ConflictLifecycleStatus::Coordinating,
            },
        })
        .unwrap(),
    );
    events.push(event_6);

    let resolution_text = "Keep the additive contract".to_string();
    let rationale = "It preserves both callers".to_string();
    let proposal_digest = foremerge::engine::conflict_resolution_proposal_digest(
        &conflict.id,
        &resolution_text,
        &rationale,
    )
    .unwrap();
    let approval = ConflictResolutionApproval {
        approval_id: "apr_cloud_resolution".to_string(),
        conflict_id: conflict.id.clone(),
        approver_agent_id: agent_b.id.clone(),
        resolution: resolution_text.clone(),
        rationale: rationale.clone(),
        proposal_digest: proposal_digest.clone(),
        approved_at: "2026-08-28T12:00:07.000000Z".to_string(),
    };
    let event_7 = lifecycle_event(
        7,
        &events.last().unwrap().event_hash,
        "conflict.resolution_approved",
        "conflict_resolution_approval",
        &approval.approval_id,
        &agent_b.id,
        serde_json::to_value(ConflictResolutionApprovedPayload {
            approval: approval.clone(),
            transition: ConflictStatusTransition {
                from: ConflictLifecycleStatus::Coordinating,
                to: ConflictLifecycleStatus::Coordinating,
            },
        })
        .unwrap(),
    );
    events.push(event_7);

    let resolution = ConflictResolution {
        decision_id: "dec_cloud_resolution".to_string(),
        conflict_id: conflict.id.clone(),
        intent_id: intent_a.id.clone(),
        resolver_agent_id: agent_a.id.clone(),
        resolution: resolution_text,
        rationale,
        coordination_message_ids: vec![message.id.clone()],
        approval_ids: vec![approval.approval_id.clone()],
        proposal_digest,
        resolved_at: "2026-08-28T12:00:08.000000Z".to_string(),
    };
    conflict.status = "RESOLVED".to_string();
    let event_8 = lifecycle_event(
        8,
        &events.last().unwrap().event_hash,
        "conflict.resolved",
        "conflict",
        &conflict.id,
        &agent_a.id,
        serde_json::to_value(ConflictResolvedPayload {
            conflict: conflict.clone(),
            resolution: resolution.clone(),
        })
        .unwrap(),
    );
    events.push(event_8);
    (
        agent_a, agent_b, intent_a, intent_b, conflict, message, approval, resolution, events,
    )
}

fn conflict_projection_rows(repo: &RepoFixture) -> Value {
    let conn = Connection::open(&repo.database).expect("open conflict projection database");
    let mut conflict_statement = conn
        .prepare(
            "SELECT id, kind, severity, score, source_intent_id, target_intent_id,
                    scope_json, scope_identity, explanation, suggestion, evidence_json,
                    status, detected_at
             FROM conflicts ORDER BY id",
        )
        .unwrap();
    let conflicts = conflict_statement
        .query_map([], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "kind": row.get::<_, String>(1)?,
                "severity": row.get::<_, String>(2)?,
                "score": row.get::<_, f64>(3)?,
                "source_intent_id": row.get::<_, Option<String>>(4)?,
                "target_intent_id": row.get::<_, String>(5)?,
                "scope": serde_json::from_str::<Value>(&row.get::<_, String>(6)?).unwrap(),
                "scope_identity": row.get::<_, String>(7)?,
                "explanation": row.get::<_, String>(8)?,
                "suggestion": row.get::<_, String>(9)?,
                "evidence": serde_json::from_str::<Value>(&row.get::<_, String>(10)?).unwrap(),
                "status": row.get::<_, String>(11)?,
                "detected_at": row.get::<_, String>(12)?,
            }))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    drop(conflict_statement);
    let mut alias_statement = conn
        .prepare(
            "SELECT tenant_id, project_id, cloud_conflict_id, local_conflict_id,
                    provenance, source_intent_id, target_intent_id, kind, scope_identity,
                    first_applied_seq, last_applied_seq, canonical_json
             FROM cloud_conflict_aliases ORDER BY cloud_conflict_id",
        )
        .unwrap();
    let aliases = alias_statement
        .query_map([], |row| {
            Ok(json!({
                "tenant_id": row.get::<_, String>(0)?,
                "project_id": row.get::<_, String>(1)?,
                "cloud_conflict_id": row.get::<_, String>(2)?,
                "local_conflict_id": row.get::<_, String>(3)?,
                "provenance": row.get::<_, String>(4)?,
                "source_intent_id": row.get::<_, String>(5)?,
                "target_intent_id": row.get::<_, String>(6)?,
                "kind": row.get::<_, String>(7)?,
                "scope_identity": row.get::<_, String>(8)?,
                "first_applied_seq": row.get::<_, i64>(9)?,
                "last_applied_seq": row.get::<_, i64>(10)?,
                "canonical": serde_json::from_str::<Value>(&row.get::<_, String>(11)?).unwrap(),
            }))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    drop(alias_statement);
    let detections: i64 = conn
        .query_row("SELECT COUNT(*) FROM conflict_detections", [], |row| {
            row.get(0)
        })
        .unwrap();
    let edges: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM graph_edges edge
             JOIN graph_nodes source ON source.id = edge.from_node_id
             JOIN graph_nodes target ON target.id = edge.to_node_id
             WHERE (source.kind = 'Intent' AND target.kind = 'Conflict'
                    AND edge.kind = 'HAS_CONFLICT')
                OR (source.kind = 'Conflict' AND target.kind = 'Intent'
                    AND edge.kind = 'CONFLICTS_WITH')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    json!({
        "conflicts": conflicts,
        "aliases": aliases,
        "detections": detections,
        "conflict_edges": edges,
    })
}

fn cloud_lifecycle_projection_rows(repo: &RepoFixture) -> Value {
    let conn = Connection::open(&repo.database).expect("open lifecycle projection database");
    let mut statement = conn
        .prepare(
            "SELECT entity_type, entity_id, cloud_conflict_id, local_conflict_id, canonical_json
             FROM cloud_conflict_lifecycle_entities
             ORDER BY entity_type, entity_id",
        )
        .unwrap();
    let entities = statement
        .query_map([], |row| {
            Ok(json!({
                "entity_type": row.get::<_, String>(0)?,
                "entity_id": row.get::<_, String>(1)?,
                "cloud_conflict_id": row.get::<_, String>(2)?,
                "local_conflict_id": row.get::<_, String>(3)?,
                "canonical": serde_json::from_str::<Value>(&row.get::<_, String>(4)?).unwrap(),
            }))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM conflicts WHERE id = 'cfl_cloud_conflict'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    json!({"entities": entities, "status": status})
}

fn conflict_history() -> (Agent, Agent, Intent, Intent, Conflict, Vec<CanonicalEvent>) {
    let agent_a = agent_record(1, "2026-08-28T12:00:01.000000Z");
    let agent_b = agent_record(2, "2026-08-28T12:00:02.000000Z");
    let event_1 = agent_event(1, "GENESIS", agent_a.clone());
    let event_2 = agent_event(2, &event_1.event_hash, agent_b.clone());
    let mut intent_a = intent_record(
        &agent_a.id,
        "int_alpha_conflict",
        "tsk_alpha_conflict",
        "2026-08-28T12:00:03.000000Z",
    );
    intent_a.task = "coordinate alpha replay".to_string();
    intent_a.summary = "Extend the shared cloud replay contract".to_string();
    let event_3 = intent_event(3, &event_2.event_hash, intent_a.clone());
    let mut intent_b = intent_record(
        &agent_b.id,
        "int_beta_conflict",
        "tsk_beta_conflict",
        "2026-08-28T12:00:04.000000Z",
    );
    intent_b.task = "coordinate beta replay".to_string();
    intent_b.summary = "Modify the shared cloud replay contract".to_string();
    let event_4 = intent_event(4, &event_3.event_hash, intent_b.clone());
    let conflict = conflict_record(
        "cfl_cloud_conflict",
        &intent_a.id,
        &intent_b.id,
        "2026-08-28T12:00:04.500000Z",
    );
    let event_5 = conflict_event(5, &event_4.event_hash, conflict.clone(), &agent_b.id);
    (
        agent_a,
        agent_b,
        intent_a,
        intent_b,
        conflict,
        vec![event_1, event_2, event_3, event_4, event_5],
    )
}

fn status(head: u64, head_hash: &str, earliest_available_seq: u64) -> SyncStatus {
    SyncStatus {
        tenant_id: TENANT_ID.to_string(),
        project_id: PROJECT_ID.to_string(),
        project_version: head,
        cloud_head: head,
        head_hash: head_hash.to_string(),
        earliest_available_seq,
        project_status: "ACTIVE".to_string(),
        retention_days: 30,
        server_time: "2026-08-28T12:01:00.000000Z".to_string(),
    }
}

fn signed_snapshot(
    head_seq: u64,
    head_hash: &str,
    earliest_available_seq: u64,
    project_version: u64,
) -> (ProjectSnapshot, SnapshotVerificationKey) {
    signed_snapshot_for_tenant(
        TENANT_ID,
        head_seq,
        head_hash,
        earliest_available_seq,
        project_version,
    )
}

fn signed_snapshot_for_tenant(
    tenant_id: &str,
    head_seq: u64,
    head_hash: &str,
    earliest_available_seq: u64,
    project_version: u64,
) -> (ProjectSnapshot, SnapshotVerificationKey) {
    signed_snapshot_with_projections(
        tenant_id,
        head_seq,
        head_hash,
        earliest_available_seq,
        project_version,
        SnapshotProjections {
            agents: Vec::new(),
            intents: Vec::new(),
            claims: Vec::new(),
            conflicts: Vec::new(),
            provider_observations: Vec::new(),
            coordination_messages: Vec::new(),
            conflict_resolution_approvals: Vec::new(),
            conflict_resolutions: Vec::new(),
        },
    )
}

fn signed_snapshot_with_projections(
    tenant_id: &str,
    head_seq: u64,
    head_hash: &str,
    earliest_available_seq: u64,
    project_version: u64,
    projections: SnapshotProjections,
) -> (ProjectSnapshot, SnapshotVerificationKey) {
    let signing_key = SigningKey::from_bytes(&[7_u8; 32]);
    let mut snapshot = ProjectSnapshot {
        snapshot_id: format!("snp_{head_seq}"),
        schema_version: SCHEMA_VERSION,
        tenant_id: tenant_id.to_string(),
        project_id: PROJECT_ID.to_string(),
        project_version,
        head_seq,
        head_hash: head_hash.to_string(),
        earliest_available_seq,
        created_at: "2026-08-28T12:00:30.000000Z".to_string(),
        projections,
        payload_hash: String::new(),
        signature: SnapshotSignature {
            algorithm: "Ed25519".to_string(),
            key_id: "key_test_1".to_string(),
            value: String::new(),
        },
    };
    let canonical = snapshot_canonical_bytes(&snapshot).expect("canonical snapshot");
    snapshot.payload_hash = format!("sha256:{:x}", Sha256::digest(&canonical));
    snapshot.signature.value = STANDARD.encode(signing_key.sign(&canonical).to_bytes());
    let key = SnapshotVerificationKey {
        algorithm: "Ed25519".to_string(),
        key_id: "key_test_1".to_string(),
        public_key: STANDARD.encode(signing_key.verifying_key().to_bytes()),
    };
    (snapshot, key)
}

fn page(events: Vec<CanonicalEvent>, project_version: u64, has_more: bool) -> EventPage {
    let next_after = events.last().map(|event| event.seq).unwrap_or(0);
    EventPage {
        events,
        project_version,
        next_after,
        has_more,
    }
}

fn default_sync_options() -> SyncOptions {
    SyncOptions {
        timeout_seconds: 3,
        ..SyncOptions::default()
    }
}

fn default_delivery_options() -> DeliveryOptions {
    DeliveryOptions {
        timeout_seconds: 3,
        ..DeliveryOptions::default()
    }
}

fn enqueue_request(name: &str) -> CloudEnqueueRequest {
    CloudEnqueueRequest {
        command: SyncCommand::RegisterAgent(RegisterAgentRequest {
            agent_id: None,
            name: name.to_string(),
            model: Some("test".to_string()),
            capabilities: vec!["testing".to_string()],
            worktree: None,
        }),
        correlation_id: Some(format!("cor_{name}")),
        causation_id: None,
    }
}

fn state_sensitive_enqueue_request() -> CloudEnqueueRequest {
    CloudEnqueueRequest {
        command: SyncCommand::StartWork(StartWorkCommand {
            agent_id: "agt_state_sensitive".to_string(),
            intent_id: "int_state_sensitive".to_string(),
        }),
        correlation_id: None,
        causation_id: None,
    }
}

#[test]
fn typed_enqueue_allocates_a_durable_per_link_sequence_and_immutable_envelope() {
    let repo = create_repo();
    let linked = link_base(&repo, "https://cloud.example.invalid", ORIGIN_ID, false)
        .expect("link without contacting cloud");
    let link_id = bind_active_generation(&repo, 7);
    assert_eq!(linked.link_id.as_deref(), Some(link_id.as_str()));

    let first = cloud::enqueue_command(&repo.store, &repo.root, enqueue_request("first"))
        .expect("enqueue first command");
    let second = cloud::enqueue_command(&repo.store, &repo.root, enqueue_request("second"))
        .expect("enqueue second command");
    assert_eq!(first.envelope.origin_seq, 1);
    assert_eq!(second.envelope.origin_seq, 2);
    assert_eq!(first.envelope.expected_project_version, None);
    assert_eq!(second.envelope.expected_project_version, None);
    assert_eq!(first.link_id, link_id);
    assert_eq!(first.tenant_id, TENANT_ID);

    let conn = Connection::open(&repo.database).expect("inspect outbox");
    let stored: (String, String, String, String, Option<i64>, String, String) = conn
        .query_row(
            "SELECT link_id, tenant_id, project_id, origin_id,
                    expected_project_version, envelope_hash, envelope_json
             FROM cloud_outbox WHERE command_id = ?1",
            [&first.envelope.command_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .expect("stored envelope");
    assert_eq!(stored.0, link_id);
    assert_eq!(stored.1, TENANT_ID);
    assert_eq!(stored.2, PROJECT_ID);
    assert_eq!(stored.3, ORIGIN_ID);
    assert_eq!(stored.4, None);
    assert_eq!(
        stored.5,
        format!("sha256:{:x}", Sha256::digest(stored.6.as_bytes()))
    );
    assert_eq!(
        serde_json::from_str::<Value>(&stored.6).unwrap(),
        serde_json::to_value(&first.envelope).unwrap()
    );
    assert!(
        conn.execute(
            "UPDATE cloud_outbox SET envelope_json = '{}' WHERE command_id = ?1",
            [&first.envelope.command_id]
        )
        .is_err(),
        "envelope bytes are immutable"
    );

    let shown = cloud::status(&repo.store, &repo.root).expect("cloud status");
    assert!(shown.enqueue_ready);
    assert_eq!(shown.last_enqueued_origin_seq, Some(2));
    assert_eq!(shown.outbox_pending, 2);
    assert_eq!(
        shown.mutation_mode,
        "agent_intent_and_conflict_lifecycle_publish_through"
    );
}

#[test]
fn state_sensitive_command_envelopes_retain_the_optional_cas_capability() {
    let repo = create_repo();
    link_base(&repo, "https://cloud.example.invalid", ORIGIN_ID, false).expect("link");
    bind_active_generation(&repo, 7);

    let outcome =
        cloud::enqueue_command(&repo.store, &repo.root, state_sensitive_enqueue_request())
            .expect("enqueue state-sensitive command");
    assert_eq!(outcome.envelope.expected_project_version, Some(7));
    let stored: Option<i64> = Connection::open(&repo.database)
        .unwrap()
        .query_row(
            "SELECT expected_project_version FROM cloud_outbox WHERE command_id = ?1",
            [&outcome.envelope.command_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, Some(7));

    let lifecycle = cloud::enqueue_command(
        &repo.store,
        &repo.root,
        CloudEnqueueRequest {
            command: SyncCommand::CoordinateConflict(
                foremerge::protocol::CoordinateConflictRequest {
                    message_id: "msg_concurrent".to_string(),
                    conflict_id: "cfl_concurrent".to_string(),
                    from_agent_id: "agt_a".to_string(),
                    to_agent_id: "agt_b".to_string(),
                    message: "Coordinate the shared contract.".to_string(),
                },
            ),
            correlation_id: Some("cfl_concurrent".to_string()),
            causation_id: None,
        },
    )
    .expect("enqueue authoritative lifecycle command");
    assert_eq!(lifecycle.envelope.expected_project_version, None);
    let stored: Option<i64> = Connection::open(&repo.database)
        .unwrap()
        .query_row(
            "SELECT expected_project_version FROM cloud_outbox WHERE command_id = ?1",
            [&lifecycle.envelope.command_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, None);
}

#[test]
fn concurrent_connections_allocate_each_origin_sequence_once() {
    let repo = create_repo();
    link_base(&repo, "https://cloud.example.invalid", ORIGIN_ID, false).expect("link");
    bind_active_generation(&repo, 20);
    let workers = 8_usize;
    let barrier = Arc::new(Barrier::new(workers));
    let handles = (0..workers)
        .map(|index| {
            let barrier = Arc::clone(&barrier);
            let database = repo.database.clone();
            let root = repo.root.clone();
            std::thread::spawn(move || {
                let store = Store::open(database).expect("open concurrent store");
                barrier.wait();
                cloud::enqueue_command(&store, &root, enqueue_request(&format!("worker-{index}")))
                    .expect("concurrent enqueue")
                    .envelope
            })
        })
        .collect::<Vec<_>>();
    let mut envelopes = handles
        .into_iter()
        .map(|handle| handle.join().expect("enqueue thread"))
        .collect::<Vec<_>>();
    envelopes.sort_by_key(|value| value.origin_seq);
    assert_eq!(
        envelopes
            .iter()
            .map(|value| value.origin_seq)
            .collect::<Vec<_>>(),
        (1..=u64::try_from(workers).unwrap()).collect::<Vec<_>>()
    );
    assert!(
        envelopes
            .iter()
            .all(|value| value.expected_project_version.is_none()),
        "authoritatively re-evaluated commands must not seal one origin's cached project head"
    );
}

#[test]
fn failed_enqueue_rolls_back_the_counter_and_reopen_continues_from_committed_state() {
    let repo = create_repo();
    link_base(&repo, "https://cloud.example.invalid", ORIGIN_ID, false).expect("link");
    let link_id = bind_active_generation(&repo, 3);
    {
        let conn = Connection::open(&repo.database).expect("install crash fixture");
        conn.execute_batch(
            "CREATE TRIGGER cloud_outbox_test_abort
             AFTER INSERT ON cloud_outbox
             BEGIN SELECT RAISE(ABORT, 'simulated crash boundary'); END;",
        )
        .expect("install abort trigger");
    }
    let error = cloud::enqueue_command(&repo.store, &repo.root, enqueue_request("rolled-back"))
        .expect_err("enqueue transaction must roll back as one unit");
    assert!(format!("{error:#}").contains("simulated crash boundary"));
    {
        let conn = Connection::open(&repo.database).expect("inspect rollback");
        let state: (i64, i64) = conn
            .query_row(
                "SELECT last_origin_seq,
                        (SELECT COUNT(*) FROM cloud_outbox WHERE link_id = ?1)
                 FROM cloud_link_generations WHERE link_id = ?1",
                [&link_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("rollback state");
        assert_eq!(state, (0, 0));
        conn.execute("DROP TRIGGER cloud_outbox_test_abort", [])
            .expect("remove abort trigger");
    }
    let first = cloud::enqueue_command(&repo.store, &repo.root, enqueue_request("committed"))
        .expect("enqueue after rollback");
    assert_eq!(first.envelope.origin_seq, 1);
    let reopened = Store::open(&repo.database).expect("reopen after committed enqueue");
    let second = cloud::enqueue_command(&reopened, &repo.root, enqueue_request("after-reopen"))
        .expect("continue durable sequence after reopen");
    assert_eq!(second.envelope.origin_seq, 2);
}

#[test]
fn unresolved_commands_block_unlink_and_relink_without_changing_the_active_generation() {
    let repo = create_repo();
    let linked =
        link_base(&repo, "https://cloud-a.example.invalid", ORIGIN_ID, false).expect("link A");
    bind_active_generation(&repo, 0);
    cloud::enqueue_command(&repo.store, &repo.root, enqueue_request("pending"))
        .expect("enqueue pending command");

    let unlink_error = cloud::unlink(&repo.store, &repo.root)
        .expect_err("unlink must not strand an attempted command");
    assert!(format!("{unlink_error:#}").contains("CLOUD_OUTBOX_UNLINK_BLOCKED"));
    let relink_error = link_base(
        &repo,
        "https://cloud-b.example.invalid",
        "orgn_cloud_other",
        true,
    )
    .expect_err("relink must not strand an attempted command");
    assert!(format!("{relink_error:#}").contains("CLOUD_OUTBOX_RELINK_BLOCKED"));
    let shown = cloud::status(&repo.store, &repo.root).expect("status remains on link A");
    assert_eq!(shown.link_id, linked.link_id);
    assert_eq!(
        shown.base_url.as_deref(),
        Some("https://cloud-a.example.invalid")
    );
    assert_eq!(shown.outbox_pending, 1);
}

#[test]
fn a_legacy_config_file_cannot_bypass_the_unresolved_unlink_guard() {
    let repo = create_repo();
    link_base(&repo, "https://cloud.example.invalid", ORIGIN_ID, false).expect("link");
    bind_active_generation(&repo, 0);
    cloud::enqueue_command(&repo.store, &repo.root, enqueue_request("pending"))
        .expect("enqueue pending command");
    let path = cloud::config_path(&repo.root).expect("config path");
    let current: Value =
        serde_json::from_slice(&fs::read(&path).expect("read config")).expect("parse config");
    fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "project_id": current["project_id"],
            "base_url": current["base_url"],
            "origin_id": current["origin_id"],
            "credential_ref": current["credential_ref"],
            "linked_at": current["linked_at"]
        }))
        .unwrap(),
    )
    .expect("simulate a stale version-1 pointer");

    let error = cloud::unlink(&repo.store, &repo.root)
        .expect_err("legacy pointer must not strand current generation work");
    assert!(format!("{error:#}").contains("CLOUD_OUTBOX_UNLINK_BLOCKED"));
    assert!(path.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_project_status_uses_the_literal_genesis_contract() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(cloud).await;
    link(&repo, &server);

    let outcome = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("sync an empty literal-GENESIS project");
    assert!(outcome.complete);
    assert_eq!(outcome.status.cursor, 0);
    assert_eq!(outcome.status.verified_cache_cursor, 0);
    assert_eq!(outcome.status.applied_projection_cursor, 0);
    assert_eq!(outcome.status.verified_cache_head_hash, "GENESIS");
    assert_eq!(outcome.status.applied_projection_head_hash, "GENESIS");
    assert_eq!(outcome.status.projection_lag_events, 0);
    assert!(outcome.status.coverage.remote_projection_applied);
    assert_eq!(outcome.status.cloud_head, Some(0));
    assert_eq!(outcome.status.cloud_head_hash.as_deref(), Some("GENESIS"));
    assert_eq!(outcome.status.coverage.kind, "verified_empty_project");
    assert_eq!(outcome.status.coverage.starts_at_seq, Some(0));
    assert!(outcome.status.enqueue_ready);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_events_are_deduplicated_without_advancing_twice() {
    let repo = create_repo();
    let event_1 = event(1, "GENESIS");
    let pages = BTreeMap::from([(0, page(vec![event_1.clone(), event_1.clone()], 1, false))]);
    let cloud = MockCloud::new(status(1, &event_1.event_hash, 1), pages);
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);

    let outcome = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("sync duplicate page");
    assert_eq!(outcome.events_stored, 1);
    assert_eq!(outcome.duplicates_ignored, 1);
    assert_eq!(outcome.status.cursor, 1);
    assert_eq!(outcome.status.inbound_events, 1);
    assert_eq!(outcome.status.applied_projection_cursor, 1);
    assert_eq!(outcome.status.projection_lag_events, 0);
    assert_eq!(projection_provenance_count(&repo, "CLOUD_ONLY"), 1);
    assert_eq!(local_event_count(&repo), 0);
    assert_eq!(outcome.status.tenant_id.as_deref(), Some(TENANT_ID));
    assert_eq!(outcome.status.project_version, Some(1));
    assert_eq!(outcome.status.retention_days, Some(30));
    assert!(outcome.status.link_tenant_bound);
    assert_eq!(
        outcome.status.link_generation_status.as_deref(),
        Some("ACTIVE")
    );
    assert_eq!(
        outcome.status.link_sequence_status.as_deref(),
        Some("READY")
    );
    assert!(outcome.status.enqueue_ready);
    assert_eq!(outcome.status.last_enqueued_origin_seq, Some(0));
    assert_eq!(cloud.requested_after(), vec![0]);

    let repeated = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("repeat completed sync");
    assert_eq!(repeated.pages_fetched, 0);
    assert_eq!(repeated.status.inbound_events, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gap_rolls_back_the_entire_page_and_preserves_the_cursor() {
    let repo = create_repo();
    let event_1 = event(1, "GENESIS");
    let event_3 = event(3, &event_1.event_hash);
    let pages = BTreeMap::from([(0, page(vec![event_1, event_3.clone()], 3, false))]);
    let cloud = MockCloud::new(status(3, &event_3.event_hash, 1), pages);
    let server = spawn_mock(cloud).await;
    link(&repo, &server);

    let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect_err("gap must fail");
    assert!(format!("{error:#}").contains("CLOUD_GAP"));
    let state = cloud::status(&repo.store, &repo.root).expect("status after gap");
    assert_eq!(state.cursor, 0);
    assert_eq!(state.applied_projection_cursor, 0);
    assert_eq!(state.inbound_events, 0);
    assert_eq!(state.last_error_code.as_deref(), Some("CLOUD_GAP"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsupported_tail_rolls_back_typed_projection_but_preserves_verified_evidence() {
    let repo = create_repo();
    let event_1 = event(1, "GENESIS");
    let mut unsupported = CanonicalEvent {
        tenant_id: TENANT_ID.to_string(),
        project_id: PROJECT_ID.to_string(),
        seq: 2,
        event_id: "evt_unsupported_2".to_string(),
        schema_version: SCHEMA_VERSION,
        event_type: "claim.created".to_string(),
        entity_type: "claim".to_string(),
        entity_id: "clm_unsupported".to_string(),
        actor_id: Some(event_1.entity_id.clone()),
        payload: json!({"claim_id": "clm_unsupported"}),
        created_at: "2026-08-28T12:00:02.000000Z".to_string(),
        prev_hash: event_1.event_hash.clone(),
        event_hash: String::new(),
    };
    unsupported.event_hash = canonical_event_hash(&unsupported).unwrap();
    let pages = BTreeMap::from([(0, page(vec![event_1, unsupported.clone()], 2, false))]);
    let cloud = MockCloud::new(status(2, &unsupported.event_hash, 1), pages);
    let server = spawn_mock(cloud).await;
    link(&repo, &server);

    let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect_err("unsupported event must stop projection application");
    assert!(format!("{error:#}").contains("CLOUD_UNSUPPORTED_EVENT"));

    let state = cloud::status(&repo.store, &repo.root).unwrap();
    assert_eq!(state.verified_cache_cursor, 2);
    assert_eq!(state.applied_projection_cursor, 0);
    assert_eq!(state.projection_lag_events, 2);
    assert_eq!(
        state.projection_last_error_code.as_deref(),
        Some("CLOUD_UNSUPPORTED_EVENT")
    );
    assert!(!state.coverage.remote_projection_applied);
    assert_eq!(state.inbound_events, 2);
    assert!(
        Foremerge::new(repo.store.clone())
            .list_agents()
            .unwrap()
            .is_empty()
    );
    assert_eq!(projection_provenance_count(&repo, "CLOUD_ONLY"), 0);
    assert_eq!(local_event_count(&repo), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_registration_rejects_any_payload_beyond_agent_and_authenticated_assurance() {
    let repo = create_repo();
    let mut event = event(1, "GENESIS");
    event
        .payload
        .as_object_mut()
        .unwrap()
        .insert("unexpected".to_string(), json!(true));
    event.event_hash = canonical_event_hash(&event).unwrap();
    let cloud = MockCloud::new(
        status(1, &event.event_hash, 1),
        BTreeMap::from([(0, page(vec![event], 1, false))]),
    );
    let server = spawn_mock(cloud).await;
    link(&repo, &server);

    let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect_err("unexpected agent registration fields must fail closed");
    assert!(format!("{error:#}").contains("CLOUD_PROJECTION_INVALID"));
    let state = cloud::status(&repo.store, &repo.root).unwrap();
    assert_eq!(state.verified_cache_cursor, 1);
    assert_eq!(state.applied_projection_cursor, 0);
    assert!(
        Foremerge::new(repo.store.clone())
            .list_agents()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cursor_survives_reopen_and_resumes_at_the_next_page() {
    let mut repo = create_repo();
    let event_1 = event(1, "GENESIS");
    let event_2 = event(2, &event_1.event_hash);
    let pages = BTreeMap::from([
        (0, page(vec![event_1], 2, true)),
        (1, page(vec![event_2.clone()], 2, false)),
    ]);
    let cloud = MockCloud::new(status(2, &event_2.event_hash, 1), pages);
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);

    let first = cloud::sync(
        &repo.store,
        &repo.root,
        SyncOptions {
            max_pages: 1,
            ..default_sync_options()
        },
    )
    .await
    .expect("first bounded sync");
    assert_eq!(first.status.cursor, 1);
    assert_eq!(first.status.applied_projection_cursor, 1);
    assert_eq!(local_event_count(&repo), 0);
    assert!(!first.complete);
    assert!(!first.status.enqueue_ready);
    assert_eq!(
        first.status.enqueue_blocked_reason.as_deref(),
        Some("project_version_not_synchronized")
    );

    repo.store = Store::open(&repo.database).expect("reopen durable store");
    let second = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("resume sync");
    assert_eq!(second.status.cursor, 2);
    assert_eq!(second.status.applied_projection_cursor, 2);
    assert_eq!(second.status.projection_lag_events, 0);
    assert_eq!(
        Foremerge::new(repo.store.clone())
            .list_agents()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(local_event_count(&repo), 0);
    assert!(second.complete);
    assert!(second.status.enqueue_ready);
    assert_eq!(cloud.requested_after(), vec![0, 1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tampered_snapshot_is_rejected_before_cursor_or_cache_changes() {
    let repo = create_repo();
    let snapshot_head_hash = "ab".repeat(32);
    let (mut snapshot, key) = signed_snapshot(3, &snapshot_head_hash, 4, 3);
    snapshot.created_at = "2026-08-28T12:00:31.000000Z".to_string();
    let cloud = MockCloud::new(status(5, &"cd".repeat(32), 4), BTreeMap::new())
        .with_snapshot(snapshot, key);
    let server = spawn_mock(cloud).await;
    link(&repo, &server);

    let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect_err("tampered snapshot must fail");
    assert!(format!("{error:#}").contains("CLOUD_HASH_MISMATCH"));
    let state = cloud::status(&repo.store, &repo.root).expect("status after tamper");
    assert_eq!(state.cursor, 0);
    assert_eq!(state.inbound_events, 0);
    assert!(state.snapshot_id.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_signed_by_another_key_is_rejected_before_cursor_or_cache_changes() {
    let repo = create_repo();
    let snapshot_head_hash = "ab".repeat(32);
    let (mut snapshot, key) = signed_snapshot(3, &snapshot_head_hash, 4, 3);
    // The payload hash still matches, so only the signature can refuse it.
    let canonical = snapshot_canonical_bytes(&snapshot).expect("canonical snapshot");
    let another_key = SigningKey::from_bytes(&[8_u8; 32]);
    snapshot.signature.value = STANDARD.encode(another_key.sign(&canonical).to_bytes());
    let cloud = MockCloud::new(status(5, &"cd".repeat(32), 4), BTreeMap::new())
        .with_snapshot(snapshot, key);
    let server = spawn_mock(cloud).await;
    link(&repo, &server);

    let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect_err("a snapshot signed by another key must fail");
    assert!(
        format!("{error:#}").contains("CLOUD_SIGNATURE_INVALID"),
        "{error:#}"
    );
    let state = cloud::status(&repo.store, &repo.root).expect("status after refusal");
    assert_eq!(state.cursor, 0);
    assert_eq!(state.inbound_events, 0);
    assert!(state.snapshot_id.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_validly_signed_snapshot_for_another_tenant_is_rejected() {
    let repo = create_repo();
    let snapshot_head_hash = "ab".repeat(32);
    let (snapshot, key) = signed_snapshot_for_tenant("ten_other", 3, &snapshot_head_hash, 4, 3);
    let cloud = MockCloud::new(status(5, &"cd".repeat(32), 4), BTreeMap::new())
        .with_snapshot(snapshot, key);
    let server = spawn_mock(cloud).await;
    link(&repo, &server);

    let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect_err("cross-tenant snapshot must fail");
    assert!(format!("{error:#}").contains("CLOUD_TENANT_MISMATCH"));
    let state = cloud::status(&repo.store, &repo.root).expect("status after tenant mismatch");
    assert_eq!(state.cursor, 0);
    assert_eq!(state.inbound_events, 0);
    assert!(state.snapshot_id.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_cursor_bootstraps_from_a_signed_snapshot_then_pulls_the_tail() {
    let repo = create_repo();
    let snapshot_head_hash = "ab".repeat(32);
    let (snapshot, key) = signed_snapshot(3, &snapshot_head_hash, 4, 3);
    let event_4 = event(4, &snapshot_head_hash);
    let event_5 = event(5, &event_4.event_hash);
    let pages = BTreeMap::from([
        (3, page(vec![event_4], 5, true)),
        (4, page(vec![event_5.clone()], 5, false)),
    ]);
    let cloud =
        MockCloud::new(status(5, &event_5.event_hash, 4), pages).with_snapshot(snapshot, key);
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);

    let outcome = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("snapshot bootstrap and tail sync");
    assert!(outcome.snapshot_bootstrapped);
    assert_eq!(outcome.events_stored, 2);
    assert_eq!(outcome.status.cursor, 5);
    assert_eq!(outcome.status.coverage.kind, "verified_snapshot_tail");
    assert_eq!(outcome.status.coverage.starts_at_seq, Some(3));
    assert!(outcome.status.coverage.remote_projection_applied);
    assert_eq!(outcome.status.applied_projection_cursor, 5);
    assert_eq!(outcome.status.projection_lag_events, 0);
    assert_eq!(cloud.requested_after(), vec![3, 4]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_reset_caches_but_does_not_apply_invalid_provider_assurance() {
    let repo = create_repo();
    let snapshot_head_hash = "ab".repeat(32);
    let (snapshot, key) = signed_snapshot_with_projections(
        TENANT_ID,
        3,
        &snapshot_head_hash,
        4,
        3,
        SnapshotProjections {
            agents: Vec::new(),
            intents: Vec::new(),
            claims: Vec::new(),
            conflicts: Vec::new(),
            provider_observations: vec![ProviderObservation {
                observation_id: "pob_retained_1".to_string(),
                provider: "github".to_string(),
                kind: "pull_request".to_string(),
                subject: json!({"repository": "example/repo", "number": 1}),
                data: json!({"state": "open"}),
                assurance: "provider_verified".to_string(),
                observed_at: "2026-08-28T12:00:02.000000Z".to_string(),
                received_at: "2026-08-28T12:00:03.000000Z".to_string(),
                event_seq: 3,
            }],
            coordination_messages: Vec::new(),
            conflict_resolution_approvals: Vec::new(),
            conflict_resolutions: Vec::new(),
        },
    );
    let cloud = MockCloud::new(status(5, &"cd".repeat(32), 4), BTreeMap::new())
        .with_snapshot(snapshot, key);
    let server = spawn_mock(cloud).await;
    link(&repo, &server);

    let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect_err("invalid signed provider state must not become applied");
    assert!(format!("{error:#}").contains("CLOUD_PROJECTION_INVALID"));

    let state = cloud::status(&repo.store, &repo.root).expect("status after cached snapshot");
    assert_eq!(state.cursor, 3, "verified snapshot must remain cached");
    assert_eq!(state.verified_cache_cursor, 3);
    assert_eq!(state.applied_projection_cursor, 0);
    assert_eq!(state.applied_projection_head_hash, "GENESIS");
    assert_eq!(state.projection_lag_events, 3);
    assert_eq!(
        state.projection_last_error_code.as_deref(),
        Some("CLOUD_PROJECTION_INVALID")
    );
    assert!(!state.coverage.remote_projection_applied);
    assert_eq!(state.snapshot_id.as_deref(), Some("snp_3"));
    assert_eq!(state.inbound_events, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn signed_snapshot_plus_tail_matches_genesis_replay_for_supported_projections() {
    let replay_repo = create_repo();
    let snapshot_repo = create_repo();
    let agent = agent_record(1, "2026-08-28T12:00:01.000000Z");
    let event_1 = agent_event(1, "GENESIS", agent.clone());
    let intent = intent_record(
        &agent.id,
        "int_replay_2",
        "tsk_replay_2",
        "2026-08-28T12:00:02.000000Z",
    );
    let event_2 = intent_event(2, &event_1.event_hash, intent.clone());

    let replay_cloud = MockCloud::new(
        status(2, &event_2.event_hash, 1),
        BTreeMap::from([(0, page(vec![event_1.clone(), event_2.clone()], 2, false))]),
    );
    let replay_server = spawn_mock(replay_cloud).await;
    link(&replay_repo, &replay_server);
    let replay = cloud::sync(
        &replay_repo.store,
        &replay_repo.root,
        default_sync_options(),
    )
    .await
    .expect("replay supported history from genesis");

    let (snapshot, key) = signed_snapshot_with_projections(
        TENANT_ID,
        1,
        &event_1.event_hash,
        2,
        1,
        SnapshotProjections {
            agents: vec![agent],
            intents: Vec::new(),
            claims: Vec::new(),
            conflicts: Vec::new(),
            provider_observations: Vec::new(),
            coordination_messages: Vec::new(),
            conflict_resolution_approvals: Vec::new(),
            conflict_resolutions: Vec::new(),
        },
    );
    let snapshot_cloud = MockCloud::new(
        status(2, &event_2.event_hash, 2),
        BTreeMap::from([(1, page(vec![event_2.clone()], 2, false))]),
    )
    .with_snapshot(snapshot, key);
    let snapshot_server = spawn_mock(snapshot_cloud).await;
    link(&snapshot_repo, &snapshot_server);
    let bootstrapped = cloud::sync(
        &snapshot_repo.store,
        &snapshot_repo.root,
        default_sync_options(),
    )
    .await
    .expect("bootstrap supported projection and replay its tail");

    assert_eq!(
        supported_projection_rows(&replay_repo),
        supported_projection_rows(&snapshot_repo)
    );
    assert_eq!(replay.status.applied_projection_cursor, 2);
    assert_eq!(bootstrapped.status.applied_projection_cursor, 2);
    assert_eq!(
        replay.status.applied_projection_head_hash,
        event_2.event_hash
    );
    assert_eq!(
        replay.status.applied_projection_head_hash,
        bootstrapped.status.applied_projection_head_hash
    );
    assert_eq!(projection_provenance_count(&replay_repo, "CLOUD_ONLY"), 3);
    assert_eq!(projection_provenance_count(&snapshot_repo, "CLOUD_ONLY"), 3);
    assert_eq!(local_event_count(&replay_repo), 0);
    assert_eq!(local_event_count(&snapshot_repo), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn conflict_projection_from_genesis_matches_the_same_signed_snapshot() {
    let replay_repo = create_repo();
    let snapshot_repo = create_repo();
    let (agent_a, agent_b, intent_a, intent_b, conflict, events) = conflict_history();
    let head_hash = events.last().unwrap().event_hash.clone();

    let replay_cloud = MockCloud::new(
        status(5, &head_hash, 1),
        BTreeMap::from([(0, page(events.clone(), 5, false))]),
    );
    let replay_server = spawn_mock(replay_cloud).await;
    link(&replay_repo, &replay_server);
    let replay = cloud::sync(
        &replay_repo.store,
        &replay_repo.root,
        default_sync_options(),
    )
    .await
    .expect("replay canonical conflict from genesis");

    let (snapshot, key) = signed_snapshot_with_projections(
        TENANT_ID,
        5,
        &head_hash,
        6,
        5,
        SnapshotProjections {
            agents: vec![agent_a, agent_b],
            intents: vec![intent_a, intent_b],
            claims: Vec::new(),
            conflicts: vec![conflict],
            provider_observations: Vec::new(),
            coordination_messages: Vec::new(),
            conflict_resolution_approvals: Vec::new(),
            conflict_resolutions: Vec::new(),
        },
    );
    let snapshot_cloud =
        MockCloud::new(status(5, &head_hash, 6), BTreeMap::new()).with_snapshot(snapshot, key);
    let snapshot_server = spawn_mock(snapshot_cloud).await;
    link(&snapshot_repo, &snapshot_server);
    let bootstrapped = cloud::sync(
        &snapshot_repo.store,
        &snapshot_repo.root,
        default_sync_options(),
    )
    .await
    .expect("project canonical conflict from signed snapshot");

    assert_eq!(
        conflict_projection_rows(&replay_repo),
        conflict_projection_rows(&snapshot_repo)
    );
    assert_eq!(replay.status.applied_projection_cursor, 5);
    assert_eq!(bootstrapped.status.applied_projection_cursor, 5);
    assert_eq!(conflict_projection_rows(&replay_repo)["detections"], 0);
    assert_eq!(conflict_projection_rows(&replay_repo)["conflict_edges"], 2);
    assert_eq!(local_event_count(&replay_repo), 0);
    assert_eq!(local_event_count(&snapshot_repo), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn resolved_conflict_lifecycle_replays_from_events_and_signed_snapshot() {
    let replay_repo = create_repo();
    let snapshot_repo = create_repo();
    let (agent_a, agent_b, intent_a, intent_b, conflict, message, approval, resolution, events) =
        resolved_conflict_history();
    let head_hash = events.last().unwrap().event_hash.clone();

    let replay_cloud = MockCloud::new(
        status(8, &head_hash, 1),
        BTreeMap::from([(0, page(events, 8, false))]),
    );
    let replay_server = spawn_mock(replay_cloud).await;
    link(&replay_repo, &replay_server);
    let replay = cloud::sync(
        &replay_repo.store,
        &replay_repo.root,
        default_sync_options(),
    )
    .await
    .expect("replay canonical conflict lifecycle from genesis");

    let (snapshot, key) = signed_snapshot_with_projections(
        TENANT_ID,
        8,
        &head_hash,
        9,
        8,
        SnapshotProjections {
            agents: vec![agent_a, agent_b],
            intents: vec![intent_a, intent_b],
            claims: Vec::new(),
            conflicts: vec![conflict],
            provider_observations: Vec::new(),
            coordination_messages: vec![message],
            conflict_resolution_approvals: vec![approval],
            conflict_resolutions: vec![resolution],
        },
    );
    let snapshot_cloud =
        MockCloud::new(status(8, &head_hash, 9), BTreeMap::new()).with_snapshot(snapshot, key);
    let snapshot_server = spawn_mock(snapshot_cloud).await;
    link(&snapshot_repo, &snapshot_server);
    let bootstrapped = cloud::sync(
        &snapshot_repo.store,
        &snapshot_repo.root,
        default_sync_options(),
    )
    .await
    .expect("apply complete signed lifecycle projection");

    assert_eq!(
        cloud_lifecycle_projection_rows(&replay_repo),
        cloud_lifecycle_projection_rows(&snapshot_repo)
    );
    assert_eq!(replay.status.applied_projection_cursor, 8);
    assert_eq!(bootstrapped.status.applied_projection_cursor, 8);
    assert_eq!(
        cloud_lifecycle_projection_rows(&replay_repo)["status"],
        "RESOLVED"
    );
    assert_eq!(
        cloud_lifecycle_projection_rows(&replay_repo)["entities"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let service = Foremerge::new(replay_repo.store.clone());
    let inbox = service
        .inbox("agt_2")
        .expect("read projected coordination inbox");
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].id, "msg_cloud_resolution");
    assert_eq!(inbox[0].conflict_id.as_deref(), Some("cfl_cloud_conflict"));
    let approvals = service
        .conflict_resolution_approvals("cfl_cloud_conflict")
        .expect("read projected proposal approval");
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].approval_id, "apr_cloud_resolution");
    assert_eq!(local_event_count(&replay_repo), 0);
    assert_eq!(local_event_count(&snapshot_repo), 0);

    // Codex review of I-071: what other machines did reaches the reader's
    // updates although the local log has no event for it, the same whether it
    // came event by event or in one snapshot, and whatever the page size.
    for repo in [&replay_repo, &snapshot_repo] {
        let service = Foremerge::new(repo.store.clone());
        let read = |agent: &str, after: Option<&str>, limit: usize| {
            service
                .read_updates(&[agent.to_string()], after, limit)
                .expect("read updates")
        };
        let mut seen = BTreeMap::new();
        for agent in ["agt_1", "agt_2"] {
            let all = read(agent, None, 50);
            assert!(!all.more);
            for entry in &all.entries {
                assert_eq!(entry.agent_id, agent);
                assert_ne!(
                    (entry.kind.as_str(), entry.other_agent_id.as_deref()),
                    ("message", Some(agent)),
                    "nobody is told what it did itself"
                );
                assert_eq!(entry.conflict_id.as_deref(), Some("cfl_cloud_conflict"));
            }
            let mut paged = Vec::new();
            let mut after: Option<String> = None;
            loop {
                let page = read(agent, after.as_deref(), 1);
                assert!(page.entries.len() <= 1);
                paged.extend(page.entries);
                after = Some(page.next_cursor);
                if !page.more {
                    break;
                }
            }
            let ids = |entries: &[foremerge::model::UpdateEntry]| {
                let mut ids = entries
                    .iter()
                    .map(|entry| (entry.kind.clone(), entry.event_id.clone()))
                    .collect::<Vec<_>>();
                ids.sort();
                ids
            };
            assert_eq!(ids(&paged), ids(&all.entries), "{agent}: one at a time");
            assert!(
                read(agent, after.as_deref(), 50).entries.is_empty(),
                "{agent}: told once"
            );
            // A place in another project's sequence is no place in this one:
            // everything here is still to be read.
            let cursor = after.unwrap();
            let (local, cloud) = cursor.split_once('@').expect("a place in the project");
            let (_, place) = cloud.split_once('.').unwrap();
            let elsewhere = format!("{local}@00000000.{place}");
            assert_eq!(
                ids(&read(agent, Some(&elsewhere), 50).entries),
                ids(&all.entries),
                "{agent}: after linking another project"
            );
            seen.insert(
                agent,
                all.entries
                    .iter()
                    .map(|entry| entry.kind.clone())
                    .collect::<std::collections::BTreeSet<_>>(),
            );
        }
        assert!(seen["agt_1"].contains("conflict") && seen["agt_2"].contains("conflict"));
        assert!(seen["agt_2"].contains("message"), "{seen:?}");
        let all_kinds = seen
            .values()
            .flatten()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        for kind in [
            "conflict",
            "message",
            "conflict_approved",
            "conflict_settled",
        ] {
            assert!(all_kinds.contains(kind), "{kind}: {seen:?}");
        }
        // A first sync brings the whole history. An agent that registered
        // after all of it is not handed it as news.
        {
            let conn = rusqlite::Connection::open(&repo.database).expect("open the ledger");
            conn.execute(
                "UPDATE agents SET registered_at = '2099-01-01T00:00:00+00:00' WHERE id = 'agt_2'",
                [],
            )
            .expect("register agt_2 later");
        }
        assert!(read("agt_2", None, 50).entries.is_empty());
    }
    assert_eq!(local_event_count(&replay_repo), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn linked_conflict_lifecycle_routes_cli_mcp_and_api_without_fabricating_local_state() {
    let open_repo = create_repo();
    let (agent_a, agent_b, _, _, conflict, open_events) = conflict_history();
    let open_head = open_events.last().unwrap().event_hash.clone();
    let open_cloud = MockCloud::new(
        status(5, &open_head, 1),
        BTreeMap::from([(0, page(open_events, 5, false))]),
    );
    let open_server = spawn_mock(open_cloud.clone()).await;
    link(&open_repo, &open_server);
    cloud::sync(&open_repo.store, &open_repo.root, default_sync_options())
        .await
        .expect("project OPEN cloud conflict before outbound lifecycle commands");

    let coordinated = cli_output_async(
        open_repo.root.clone(),
        vec![
            "coordinate".into(),
            "send".into(),
            "--from".into(),
            agent_a.id.clone(),
            "--to".into(),
            agent_b.id.clone(),
            "--message".into(),
            "  Compare the exact contract.  ".into(),
            "--conflict".into(),
            conflict.id.clone(),
        ],
    )
    .await;
    assert!(
        coordinated.status.success(),
        "linked CLI coordination failed: {}",
        String::from_utf8_lossy(&coordinated.stderr)
    );
    let coordinated = cli_json(&coordinated);
    assert_eq!(
        coordinated["data"]["local_projection_state"],
        "AWAITING_VERIFIED_SYNC"
    );
    assert_eq!(coordinated["data"]["cloud"]["canonical"], true);

    let service = Foremerge::new(open_repo.store.clone());
    let approved = mcp::handle_message(
        &service,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "approve_conflict_resolution",
                "arguments": {
                    "conflict_id": conflict.id,
                    "agent_id": agent_b.id,
                    "resolution": "  Keep the additive contract  ",
                    "rationale": "It preserves both callers"
                }
            }
        }),
    )
    .await
    .expect("MCP approval response");
    assert_eq!(approved["result"]["isError"], false, "{approved}");
    assert_eq!(
        approved["result"]["structuredContent"]["local_projection_state"],
        "AWAITING_VERIFIED_SYNC"
    );

    let open_commands = open_cloud.command_requests();
    assert_eq!(open_commands.len(), 2);
    assert!(
        open_commands
            .iter()
            .all(|command| command.expected_project_version.is_none())
    );
    match &open_commands[0].command {
        SyncCommand::CoordinateConflict(request) => {
            assert_eq!(request.conflict_id, "cfl_cloud_conflict");
            assert_eq!(request.message, "Compare the exact contract.");
            assert!(request.message_id.starts_with("msg_"));
        }
        command => panic!("unexpected CLI command: {command:?}"),
    }
    let approval_id = match &open_commands[1].command {
        SyncCommand::ApproveConflictResolution(request) => {
            assert_eq!(request.conflict_id, "cfl_cloud_conflict");
            assert_eq!(request.resolution, "Keep the additive contract");
            assert!(request.approval_id.starts_with("apr_"));
            request.approval_id.clone()
        }
        command => panic!("unexpected MCP command: {command:?}"),
    };
    let open_conn = Connection::open(&open_repo.database).unwrap();
    let open_local_counts: (i64, i64, String) = open_conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM coordination_messages),
                    (SELECT COUNT(*) FROM conflict_resolution_approvals),
                    (SELECT status FROM conflicts WHERE id = 'cfl_cloud_conflict')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(open_local_counts, (0, 0, "OPEN".to_string()));

    let resolution_repo = create_repo();
    let (_, _, _, _, _, message, canonical_approval, _, mut history) = resolved_conflict_history();
    history.truncate(7);
    let approval_head = history.last().unwrap().event_hash.clone();
    let resolution_cloud = MockCloud::new(
        status(7, &approval_head, 1),
        BTreeMap::from([(0, page(history, 7, false))]),
    );
    let resolution_server = spawn_mock(resolution_cloud.clone()).await;
    link(&resolution_repo, &resolution_server);
    cloud::sync(
        &resolution_repo.store,
        &resolution_repo.root,
        default_sync_options(),
    )
    .await
    .expect("project canonical coordination and approval evidence");
    let resolution_service = Foremerge::new(resolution_repo.store.clone());
    resolution_service
        .bind_repository_cwd(&resolution_repo.root)
        .expect("bind resolution repository");
    let app = api::router(api::ApiState {
        service: resolution_service,
        token: None,
    });
    let (status, resolved) = api_post(
        app,
        "/v1/conflicts/cfl_cloud_conflict/resolve",
        json!({
            "agent_id": "agt_1",
            "resolution": "Keep the additive contract",
            "rationale": "It preserves both callers",
            "coordination_message_ids": [message.id],
            "approval_ids": [canonical_approval.approval_id]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(
        resolved["data"]["local_projection_state"],
        "AWAITING_VERIFIED_SYNC"
    );
    assert_eq!(resolved["data"]["cloud"]["canonical"], true);
    let resolution_commands = resolution_cloud.command_requests();
    assert_eq!(resolution_commands.len(), 1);
    match &resolution_commands[0].command {
        SyncCommand::ResolveConflict(request) => {
            assert_eq!(request.conflict_id, "cfl_cloud_conflict");
            assert_eq!(request.coordination_message_ids, ["msg_cloud_resolution"]);
            assert_eq!(request.approval_ids, ["apr_cloud_resolution"]);
        }
        command => panic!("unexpected API command: {command:?}"),
    }
    assert_ne!(approval_id, "apr_cloud_resolution");
    let resolution_conn = Connection::open(&resolution_repo.database).unwrap();
    let resolution_local: (String, i64) = resolution_conn
        .query_row(
            "SELECT status, (SELECT COUNT(*) FROM conflict_resolution_decisions)
             FROM conflicts WHERE id = 'cfl_cloud_conflict'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(resolution_local, ("COORDINATING".to_string(), 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_conflict_events_and_restart_keep_one_lifecycle_without_a_detection() {
    let mut repo = create_repo();
    let (_, agent_b, _, _, mut conflict, mut events) = conflict_history();
    let event_5 = events.last().unwrap().clone();
    conflict.evidence = json!({
        "target_scope": "component:cloud-replay",
        "source_scope": "component:cloud-replay",
        "asserted": true,
        "rule": "FM-C003"
    });
    let event_6 = conflict_event(6, &event_5.event_hash, conflict, &agent_b.id);
    events.push(event_5);
    events.push(event_6.clone());
    let mock = MockCloud::new(
        status(6, &event_6.event_hash, 1),
        BTreeMap::from([(0, page(events, 6, false))]),
    );
    let server = spawn_mock(mock.clone()).await;
    link(&repo, &server);

    let first = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("apply duplicate and redetected canonical conflict");
    assert_eq!(first.duplicates_ignored, 1);
    assert_eq!(first.status.applied_projection_cursor, 6);
    assert_eq!(
        conflict_projection_rows(&repo)["conflicts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        conflict_projection_rows(&repo)["aliases"][0]["last_applied_seq"],
        6
    );
    assert_eq!(conflict_projection_rows(&repo)["detections"], 0);
    assert_eq!(local_event_count(&repo), 0);

    repo.store = Store::open(&repo.database).expect("reopen projected conflict store");
    let repeated = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("resume after projected conflict restart");
    assert_eq!(repeated.pages_fetched, 0);
    assert_eq!(repeated.status.applied_projection_cursor, 6);
    assert_eq!(
        conflict_projection_rows(&repo)["conflicts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(conflict_projection_rows(&repo)["detections"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflict_with_an_unprojected_intent_rolls_back_the_typed_tail() {
    let repo = create_repo();
    let (_, _, _, _, mut conflict, mut events) = conflict_history();
    conflict.target_intent_id = "int_missing_conflict".to_string();
    let previous_hash = events[3].event_hash.clone();
    events[4] = conflict_event(5, &previous_hash, conflict, "agt_2");
    let head_hash = events[4].event_hash.clone();
    let mock = MockCloud::new(
        status(5, &head_hash, 1),
        BTreeMap::from([(0, page(events, 5, false))]),
    );
    let server = spawn_mock(mock.clone()).await;
    link(&repo, &server);

    let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect_err("unknown conflict endpoint must fail closed");
    assert!(format!("{error:#}").contains("CLOUD_PROJECTION_MISSING_DEPENDENCY"));
    let state = cloud::status(&repo.store, &repo.root).unwrap();
    assert_eq!(state.verified_cache_cursor, 5);
    assert_eq!(state.applied_projection_cursor, 0);
    assert!(
        conflict_projection_rows(&repo)["conflicts"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(local_event_count(&repo), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_conflict_payload_cannot_mutate_an_applied_lifecycle() {
    let repo = create_repo();
    let (_, agent_b, _, _, conflict, events) = conflict_history();
    let event_5 = events[4].clone();
    let mut changed = conflict;
    changed.suggestion = "Ignore the other intent.".to_string();
    let event_6 = conflict_event(6, &event_5.event_hash, changed, &agent_b.id);
    let mock = MockCloud::new(
        status(6, &event_6.event_hash, 1),
        BTreeMap::from([
            (0, page(events, 5, true)),
            (5, page(vec![event_6], 6, false)),
        ]),
    );
    let server = spawn_mock(mock).await;
    link(&repo, &server);

    let first = cloud::sync(
        &repo.store,
        &repo.root,
        SyncOptions {
            max_pages: 1,
            ..default_sync_options()
        },
    )
    .await
    .expect("apply the first canonical conflict");
    assert_eq!(first.status.applied_projection_cursor, 5);
    let before = conflict_projection_rows(&repo);

    let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect_err("changed stable conflict must fail closed");
    assert!(format!("{error:#}").contains("CLOUD_CONFLICT_SEMANTIC_MISMATCH"));
    let state = cloud::status(&repo.store, &repo.root).unwrap();
    assert_eq!(state.verified_cache_cursor, 6);
    assert_eq!(state.applied_projection_cursor, 5);
    assert_eq!(conflict_projection_rows(&repo), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn conflict_projection_rejects_unsupported_shape_status_and_actor() {
    for invalid in ["shape", "status", "actor", "source"] {
        let repo = create_repo();
        let (_, _, _, _, _, mut events) = conflict_history();
        match invalid {
            "shape" => {
                events[4]
                    .payload
                    .as_object_mut()
                    .unwrap()
                    .insert("assurance".to_string(), json!("invented"));
            }
            "status" => {
                events[4]
                    .payload
                    .as_object_mut()
                    .unwrap()
                    .insert("status".to_string(), json!("RESOLVED"));
            }
            "actor" => events[4].actor_id = Some("agt_unrelated_actor".to_string()),
            "source" => {
                events[4]
                    .payload
                    .as_object_mut()
                    .unwrap()
                    .insert("source_intent_id".to_string(), Value::Null);
            }
            _ => unreachable!(),
        }
        events[4].event_hash = canonical_event_hash(&events[4]).unwrap();
        let mock = MockCloud::new(
            status(5, &events[4].event_hash, 1),
            BTreeMap::from([(0, page(events, 5, false))]),
        );
        let server = spawn_mock(mock).await;
        link(&repo, &server);

        let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
            .await
            .expect_err("unsupported conflict material must fail closed");
        let rendered = format!("{error:#}");
        if invalid == "status" {
            assert!(rendered.contains("CLOUD_UNSUPPORTED_CONFLICT_LIFECYCLE"));
        } else {
            assert!(rendered.contains("CLOUD_PROJECTION_INVALID"));
        }
        let state = cloud::status(&repo.store, &repo.root).unwrap();
        assert_eq!(state.verified_cache_cursor, 5);
        assert_eq!(state.applied_projection_cursor, 0);
        assert!(
            conflict_projection_rows(&repo)["conflicts"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_conflict_id_cannot_alias_an_unrelated_local_lifecycle() {
    let repo = create_repo();
    let (_, _, _, _, conflict, events) = conflict_history();
    let event_5 = events[4].clone();
    let mock = MockCloud::new(
        status(5, &event_5.event_hash, 1),
        BTreeMap::from([
            (0, page(events[..4].to_vec(), 4, true)),
            (4, page(vec![event_5], 5, false)),
        ]),
    );
    let server = spawn_mock(mock).await;
    link(&repo, &server);
    cloud::sync(
        &repo.store,
        &repo.root,
        SyncOptions {
            max_pages: 1,
            ..default_sync_options()
        },
    )
    .await
    .expect("project conflict dependencies first");

    let conn = Connection::open(&repo.database).unwrap();
    conn.execute(
        "INSERT INTO conflicts(
           id, kind, severity, score, source_intent_id, target_intent_id,
           scope_json, scope_identity, explanation, suggestion, evidence_json,
           status, detected_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'OPEN', ?12)",
        params![
            "cfl_equivalent_local",
            conflict.kind,
            conflict.severity,
            conflict.score,
            conflict.source_intent_id,
            conflict.target_intent_id,
            serde_json::to_string(&conflict.scope).unwrap(),
            "component:cloud-replay",
            conflict.explanation,
            conflict.suggestion,
            serde_json::to_string(&conflict.evidence).unwrap(),
            "2026-08-28T12:00:04.250000Z",
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conflicts(
           id, kind, severity, score, source_intent_id, target_intent_id,
           scope_json, scope_identity, explanation, suggestion, evidence_json,
           status, detected_at
         ) VALUES(
           'cfl_cloud_conflict', 'duplicate_work', 'MEDIUM', 0.7,
           'int_alpha_conflict', 'int_beta_conflict', 'null', '<none>',
           'unrelated lifecycle', 'keep separate', '{}', 'OPEN',
           '2026-08-28T12:00:04.300000Z'
         )",
        [],
    )
    .unwrap();
    drop(conn);

    let error = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect_err("one cloud id cannot ambiguously name another local lifecycle");
    assert!(format!("{error:#}").contains("CLOUD_ENTITY_COLLISION"));
    let state = cloud::status(&repo.store, &repo.root).unwrap();
    assert_eq!(state.verified_cache_cursor, 5);
    assert_eq!(state.applied_projection_cursor, 4);
    let conn = Connection::open(&repo.database).unwrap();
    let counts: (i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM conflicts),
                    (SELECT COUNT(*) FROM cloud_conflict_aliases)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (2, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn canonical_conflict_aliases_an_equivalent_local_two_origin_lifecycle() {
    let repo = create_repo();
    let service = Foremerge::new(repo.store.clone());
    service.bind_repository_cwd(&repo.root).unwrap();
    let agent_a = service
        .register_agent(RegisterAgentRequest {
            agent_id: Some("agt_alias_a".to_string()),
            name: "alias-agent-a".to_string(),
            model: Some("test-model".to_string()),
            capabilities: vec!["testing".to_string()],
            worktree: None,
        })
        .unwrap()
        .agent;
    let agent_b = service
        .register_agent(RegisterAgentRequest {
            agent_id: Some("agt_alias_b".to_string()),
            name: "alias-agent-b".to_string(),
            model: Some("test-model".to_string()),
            capabilities: vec!["testing".to_string()],
            worktree: None,
        })
        .unwrap()
        .agent;
    let intent_a = service
        .publish_intent(PublishIntentRequest {
            intent_id: Some("int_alias_alpha".to_string()),
            task_id: Some("tsk_alias_alpha".to_string()),
            agent_id: agent_a.id.clone(),
            task: "alpha alias task".to_string(),
            summary: "Expand the authorization adapter".to_string(),
            rationale: None,
            scopes: vec![ScopeClaim::new(
                Scope::new("component", "cloud-replay"),
                Operation::Modify,
            )],
            depends_on: Vec::new(),
            metadata: json!({}),
        })
        .unwrap()
        .intent;
    let published_b = service
        .publish_intent(PublishIntentRequest {
            intent_id: Some("int_alias_beta".to_string()),
            task_id: Some("tsk_alias_beta".to_string()),
            agent_id: agent_b.id.clone(),
            task: "beta alias task".to_string(),
            summary: "Instrument transport retry telemetry".to_string(),
            rationale: None,
            scopes: vec![ScopeClaim::new(
                Scope::new("component", "cloud-replay"),
                Operation::Modify,
            )],
            depends_on: Vec::new(),
            metadata: json!({}),
        })
        .unwrap();
    assert_eq!(published_b.conflicts.len(), 1);
    let intent_b = published_b.intent;
    let local_conflict = published_b.conflicts[0].clone();
    let local_events_before = local_event_count(&repo);

    let mut remote_agent_a = agent_a;
    remote_agent_a.registered_at = "2026-08-28T12:00:01.000000Z".to_string();
    let mut remote_agent_b = agent_b;
    remote_agent_b.registered_at = "2026-08-28T12:00:02.000000Z".to_string();
    let event_1 = agent_event(1, "GENESIS", remote_agent_a);
    let event_2 = agent_event(2, &event_1.event_hash, remote_agent_b.clone());
    let mut remote_intent_a = intent_a;
    remote_intent_a.created_at = "2026-08-28T12:00:03.000000Z".to_string();
    remote_intent_a.updated_at = remote_intent_a.created_at.clone();
    let event_3 = intent_event(3, &event_2.event_hash, remote_intent_a);
    let mut remote_intent_b = intent_b;
    remote_intent_b.created_at = "2026-08-28T12:00:04.000000Z".to_string();
    remote_intent_b.updated_at = remote_intent_b.created_at.clone();
    let event_4 = intent_event(4, &event_3.event_hash, remote_intent_b);
    let mut remote_conflict = local_conflict.clone();
    remote_conflict.id = "cfl_cloud_alias".to_string();
    remote_conflict.detected_at = "2026-08-28T12:00:04.500000Z".to_string();
    let event_5 = conflict_event(5, &event_4.event_hash, remote_conflict, &remote_agent_b.id);
    let mock = MockCloud::new(
        status(5, &event_5.event_hash, 1),
        BTreeMap::from([(
            0,
            page(vec![event_1, event_2, event_3, event_4, event_5], 5, false),
        )]),
    );
    let server = spawn_mock(mock.clone()).await;
    link(&repo, &server);

    let synced = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("alias the coordinator lifecycle to equivalent local evidence");
    assert_eq!(synced.status.applied_projection_cursor, 5);
    let projection = conflict_projection_rows(&repo);
    assert_eq!(projection["conflicts"].as_array().unwrap().len(), 1);
    assert_eq!(
        projection["aliases"][0]["cloud_conflict_id"],
        "cfl_cloud_alias"
    );
    assert_eq!(
        projection["aliases"][0]["local_conflict_id"],
        local_conflict.id
    );
    assert_eq!(projection["aliases"][0]["provenance"], "LOCAL_RECONCILED");
    assert_eq!(projection["detections"], 1);
    assert_eq!(local_event_count(&repo), local_events_before);

    let lifecycle_error = service
        .resolve_conflict(
            &local_conflict.id,
            ResolveConflictRequest {
                agent_id: remote_agent_b.id,
                resolution: "choose one implementation".to_string(),
                rationale: "cloud lifecycle is not replayable yet".to_string(),
            },
        )
        .expect_err("local lifecycle changes must not diverge from canonical OPEN state");
    assert!(format!("{lifecycle_error:#}").contains("CLOUD_AUTHORITATIVE_CONFLICT"));

    let app = api::router(api::ApiState {
        service,
        token: None,
    });
    let (status, routed) = api_post(
        app,
        "/v1/coordinate",
        json!({
            "from_agent_id": "agt_alias_a",
            "to_agent_id": "agt_alias_b",
            "message": "Coordinate the aliased lifecycle",
            "conflict_id": local_conflict.id
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{routed}");
    assert_eq!(
        routed["data"]["local_projection_state"],
        "AWAITING_VERIFIED_SYNC"
    );
    let commands = mock.command_requests();
    assert_eq!(commands.len(), 1);
    match &commands[0].command {
        SyncCommand::CoordinateConflict(request) => {
            assert_eq!(request.conflict_id, "cfl_cloud_alias");
        }
        command => panic!("unexpected aliased conflict command: {command:?}"),
    }
    assert_eq!(local_event_count(&repo), local_events_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlink_removes_only_config_and_preserves_local_and_cloud_evidence() {
    let repo = create_repo();
    let service = Foremerge::new(repo.store.clone());
    service
        .bind_repository_cwd(&repo.root)
        .expect("bind repository");
    service
        .register_agent(RegisterAgentRequest {
            agent_id: None,
            name: "local-agent".to_string(),
            model: None,
            capabilities: Vec::new(),
            worktree: None,
        })
        .expect("write local event");

    let event_1 = event(1, "GENESIS");
    let pages = BTreeMap::from([(0, page(vec![event_1.clone()], 1, false))]);
    let cloud = MockCloud::new(status(1, &event_1.event_hash, 1), pages);
    let server = spawn_mock(cloud).await;
    link(&repo, &server);
    cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("sync before unlink");

    let unlinked = cloud::unlink(&repo.store, &repo.root).expect("unlink");
    assert!(unlinked.unlinked);
    assert_eq!(unlinked.preserved_inbound_events, 1);
    assert_eq!(unlinked.preserved_outbox_rows, 0);
    assert!(unlinked.local_state_preserved);
    let agents = service.list_agents().expect("local and projected agents");
    assert_eq!(agents.len(), 2);
    assert!(agents.iter().any(|agent| agent.name == "local-agent"));
    assert!(agents.iter().any(|agent| agent.id == event_1.entity_id));

    let state = cloud::status(&repo.store, &repo.root).expect("status after unlink");
    assert!(!state.linked);
    assert_eq!(state.inbound_events, 1);
    assert_eq!(state.preserved_projects, 1);
    assert!(state.local_events > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retryable_status_failures_use_a_bounded_retry_and_then_succeed() {
    let repo = create_repo();
    let event_1 = event(1, "GENESIS");
    let pages = BTreeMap::from([(0, page(vec![event_1.clone()], 1, false))]);
    let cloud = MockCloud::new(status(1, &event_1.event_hash, 1), pages).with_status_failures(2);
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);

    let outcome = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("retry transient status failures");
    assert!(outcome.complete);
    assert_eq!(cloud.status_requests(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ambiguous_post_after_server_commit_retries_the_identical_envelope() {
    let repo = create_repo();
    let cloud =
        MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new()).with_command_failures(1, true);
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "PENDING", 0, None);

    let outcome = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect("recover ambiguous committed command through idempotent retry");
    assert_eq!(outcome.http_attempts, 2);
    assert_eq!(outcome.acknowledged_commands, 1);
    assert_eq!(outcome.replayed_receipts, 1);
    assert!(outcome.complete);
    assert_eq!(outbox_state(&repo, &envelope.command_id).0, "ACKNOWLEDGED");
    assert_eq!(receipt_count(&repo, &envelope.command_id), 1);

    let requests = cloud.command_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        serde_json::to_value(&requests[0]).unwrap(),
        serde_json::to_value(&requests[1]).unwrap()
    );
    assert_eq!(requests[0].body_hash, envelope.body_hash);
    let bodies = cloud.command_request_bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(bodies[0], serde_json::to_vec(&envelope).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_success_receipt_is_retried_as_an_ambiguous_commit() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new())
        .with_malformed_command_successes(1);
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "PENDING", 0, None);

    let outcome = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect("recover receipt by replaying the exact accepted command");
    assert_eq!(outcome.http_attempts, 2);
    assert_eq!(outcome.replayed_receipts, 1);
    assert_eq!(cloud.command_requests().len(), 2);
    assert_eq!(cloud.command_requests()[0].command_id, envelope.command_id);
    assert_eq!(cloud.command_requests()[0].body_hash, envelope.body_hash);
    assert_eq!(outbox_state(&repo, &envelope.command_id).0, "ACKNOWLEDGED");
    assert_eq!(receipt_count(&repo, &envelope.command_id), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retryable_command_failures_are_bounded_and_each_attempt_is_durable() {
    let repo = create_repo();
    let cloud =
        MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new()).with_command_failures(2, false);
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "PENDING", 0, None);

    let outcome = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect("retry transient command failures");
    assert_eq!(outcome.http_attempts, 3);
    assert_eq!(
        outbox_state(&repo, &envelope.command_id),
        ("ACKNOWLEDGED".to_string(), 3, None)
    );
    assert_eq!(cloud.command_requests().len(), 3);
    let shown = cloud::status(&repo.store, &repo.root).expect("status after recovered retries");
    assert_eq!(shown.command_failure_records, 2);
    assert!(shown.outbox_blocking_failure.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_flush_stops_after_three_retryable_failures_and_keeps_the_row_pending() {
    let repo = create_repo();
    let cloud =
        MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new()).with_command_failures(4, false);
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "PENDING", 0, None);

    let error = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect_err("one invocation must not retry forever");
    assert!(format!("{error:#}").contains("remains durably queued after 3 bounded attempts"));
    assert_eq!(
        outbox_state(&repo, &envelope.command_id),
        ("PENDING".to_string(), 3, Some("CLOUD_BUSY".to_string()))
    );
    assert_eq!(cloud.command_requests().len(), 3);
    let shown = cloud::status(&repo.store, &repo.root).expect("pending retry status");
    assert_eq!(shown.outbox_pending, 1);
    assert!(shown.outbox_next_attempt_at.is_some());
    assert_eq!(shown.command_failure_records, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_in_flight_lease_blocks_duplicate_delivery_until_reclaimable() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    let live_lease = (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339();
    seed_outbox(&repo, &envelope, "IN_FLIGHT", 1, Some(live_lease));

    let outcome = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect("a leased command is ordinary incomplete work");
    assert_eq!(outcome.http_attempts, 0);
    assert!(!outcome.complete);
    assert!(outcome.next_attempt_at.is_some());
    assert!(cloud.command_requests().is_empty());
    assert_eq!(outbox_state(&repo, &envelope.command_id).0, "IN_FLIGHT");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_acknowledged_duplicate_is_not_posted_or_persisted_twice() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "PENDING", 0, None);

    cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect("first command delivery");
    let repeated = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect("repeat completed flush");
    assert_eq!(repeated.http_attempts, 0);
    assert_eq!(repeated.acknowledged_commands, 0);
    assert!(repeated.complete);
    assert_eq!(cloud.command_requests().len(), 1);
    assert_eq!(receipt_count(&repo, &envelope.command_id), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_acknowledged_row_without_its_receipt_is_reported_as_corrupt() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(cloud).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "ACKNOWLEDGED", 1, None);

    let shown = cloud::status(&repo.store, &repo.root).expect("inspect corrupt outbox");
    assert_eq!(shown.outbox_invariant_violations, 1);
    assert!(!shown.outbox_delivery_ready);
    let error = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect_err("acknowledgement without a receipt must fail closed");
    assert!(format!("{error:#}").contains("CORRUPT_STORE"));

    let unlink_error = cloud::unlink(&repo.store, &repo.root)
        .expect_err("acknowledgement without receipt must also block unlink");
    assert!(format!("{unlink_error:#}").contains("CLOUD_OUTBOX_UNLINK_BLOCKED"));
    let relink_error = cloud::link(
        &repo.store,
        &repo.root,
        CloudLinkRequest {
            project_id: PROJECT_ID.to_string(),
            base_url: "http://127.0.0.1:9".to_string(),
            origin_id: Some("orgn_corrupt_replacement".to_string()),
            credential_ref: "env:PATH".to_string(),
            force: true,
        },
    )
    .expect_err("acknowledgement without receipt must also block relink");
    assert!(format!("{relink_error:#}").contains("CLOUD_OUTBOX_RELINK_BLOCKED"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn structured_409_failure_can_only_retire_the_whole_origin_and_preserves_evidence() {
    let repo = create_repo();
    let long_message = format!("stale project head {}", "x".repeat(4_000));
    let mock = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new()).with_command_error(
        StatusCode::CONFLICT,
        json!({
            "error": {
                "code": "PROJECT_VERSION_CONFLICT",
                "message": long_message,
                "retryable": false,
                "details": {
                    "expected": 7,
                    "actual": 9,
                    "access_token": "must-not-persist"
                }
            }
        }),
        Some("17"),
    );
    let server = spawn_mock(mock.clone()).await;
    link(&repo, &server);
    let first = command_envelope(1);
    let second = command_envelope(2);
    seed_outbox(&repo, &first, "PENDING", 0, None);
    seed_outbox(&repo, &second, "PENDING", 0, None);

    let error = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect_err("stale immutable head must fail without advancing the origin");
    assert!(format!("{error:#}").contains("PROJECT_VERSION_CONFLICT"));
    assert_eq!(mock.command_requests().len(), 1);
    assert_eq!(outbox_state(&repo, &first.command_id).0, "FAILED");
    assert_eq!(outbox_state(&repo, &second.command_id).0, "PENDING");

    let shown = cloud::status(&repo.store, &repo.root).expect("status with blocker detail");
    let failure = shown
        .outbox_blocking_failure
        .as_ref()
        .expect("structured blocker");
    assert_eq!(failure.command_id, first.command_id);
    assert_eq!(failure.origin_seq, 1);
    assert_eq!(failure.attempt_count, 1);
    assert_eq!(failure.error_code, "PROJECT_VERSION_CONFLICT");
    assert_eq!(failure.http_status, Some(409));
    assert!(!failure.retryable);
    assert!(failure.message.len() <= 2 * 1024);
    assert_eq!(failure.retry_after.as_deref(), Some("17"));
    assert_eq!(failure.details.as_ref().unwrap()["expected"], 7);
    assert_eq!(
        failure.details.as_ref().unwrap()["access_token"],
        "[redacted]"
    );
    assert_eq!(shown.command_failure_records, 1);
    assert!(shown.recovery_required);
    assert_eq!(shown.continuity_state, "blocked");
    assert!(!shown.local_cloud_divergence);

    let confirmation = cloud::abandon_origin(
        &repo.store,
        &repo.root,
        CloudAbandonOriginRequest {
            failed_command_id: first.command_id.clone(),
            reason: "coordinator head cannot be reconciled".to_string(),
            acknowledge_local_cloud_divergence: false,
        },
    )
    .expect_err("origin abandonment requires explicit divergence confirmation");
    assert!(format!("{confirmation:#}").contains("CONFIRMATION_REQUIRED"));

    let before_rows: Vec<(String, String, String)> = {
        let conn = Connection::open(&repo.database).unwrap();
        let mut statement = conn
            .prepare(
                "SELECT command_id, state, envelope_json FROM cloud_outbox ORDER BY origin_seq",
            )
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let abandoned = cli_output(
        &repo.root,
        [
            "cloud",
            "abandon-origin",
            "--failed-command",
            first.command_id.as_str(),
            "--reason",
            "coordinator head cannot be reconciled",
            "--acknowledge-local-cloud-divergence",
        ],
    );
    assert!(
        abandoned.status.success(),
        "{}",
        String::from_utf8_lossy(&abandoned.stderr)
    );
    let abandoned = cli_json(&abandoned);
    assert_eq!(abandoned["data"]["failed_command_id"], first.command_id);
    assert_eq!(abandoned["data"]["unresolved_commands_preserved"], 2);
    assert_eq!(abandoned["data"]["local_cloud_divergence"], true);

    let after_rows: Vec<(String, String, String)> = {
        let conn = Connection::open(&repo.database).unwrap();
        let mut statement = conn
            .prepare(
                "SELECT command_id, state, envelope_json FROM cloud_outbox ORDER BY origin_seq",
            )
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(
        after_rows, before_rows,
        "abandonment never rewrites a command"
    );
    let shown = cloud::status(&repo.store, &repo.root).expect("abandoned status");
    assert_eq!(shown.continuity_state, "abandoned");
    assert_eq!(shown.link_generation_status.as_deref(), Some("ABANDONED"));
    assert!(shown.local_cloud_divergence);
    assert_eq!(shown.abandoned_generations, 1);
    assert_eq!(shown.abandoned_unresolved_commands, 2);
    assert_eq!(shown.outbox_ready, 0);
    let doctor = cli_json(&cli_output(&repo.root, ["doctor"]));
    assert_eq!(doctor["data"]["cloud"]["recovery_required"], true);
    assert_eq!(doctor["data"]["cloud"]["continuity_state"], "abandoned");
    assert_eq!(
        doctor["data"]["cloud"]["outbox_blocking_failure"]["http_status"],
        409
    );

    let requests_before = mock.command_requests().len();
    let flush_error = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect_err("abandoned origin must never send its later command");
    assert!(format!("{flush_error:#}").contains("CLOUD_ORIGIN_ABANDONED"));
    assert_eq!(mock.command_requests().len(), requests_before);

    let unlinked = cloud::unlink(&repo.store, &repo.root)
        .expect("explicitly abandoned env-backed origin may unlink");
    assert!(unlinked.unlinked);
    let same_origin = link_base(&repo, &server.base_url, ORIGIN_ID, false)
        .expect_err("an abandoned origin can never be reactivated");
    assert!(format!("{same_origin:#}").contains("CLOUD_ABANDONED_ORIGIN_REUSE"));
    let fresh = link_base(&repo, &server.base_url, "orgn_cloud_fresh", false)
        .expect("a genuinely fresh origin may link");
    assert!(fresh.local_cloud_divergence);
    assert_eq!(fresh.abandoned_unresolved_commands, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_relink_cannot_send_unresolved_rows_to_another_service_origin() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(cloud).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "PENDING", 0, None);

    let error = cloud::link(
        &repo.store,
        &repo.root,
        CloudLinkRequest {
            project_id: PROJECT_ID.to_string(),
            base_url: "http://127.0.0.1:9".to_string(),
            origin_id: Some("orgn_cloud_replacement".to_string()),
            credential_ref: "env:PATH".to_string(),
            force: true,
        },
    )
    .expect_err("unresolved rows must stay bound to their original service URL");
    assert!(format!("{error:#}").contains("CLOUD_OUTBOX_RELINK_BLOCKED"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_explicit_flush_retries_repaired_operational_failures_but_not_sequence_conflicts() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "FAILED", 1, None);
    {
        let conn = Connection::open(&repo.database).expect("open outbox fixture database");
        conn.execute(
            "UPDATE cloud_outbox SET last_error_code = 'PROJECT_UNAVAILABLE'
             WHERE command_id = ?1",
            [&envelope.command_id],
        )
        .expect("record repaired operational failure");
    }

    let recovered = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect("explicit flush may retry after external project repair");
    assert_eq!(recovered.acknowledged_commands, 1);
    assert_eq!(outbox_state(&repo, &envelope.command_id).1, 2);

    let conflicted = command_envelope(2);
    seed_outbox(&repo, &conflicted, "FAILED", 1, None);
    {
        let conn = Connection::open(&repo.database).expect("open outbox fixture database");
        conn.execute(
            "UPDATE cloud_outbox SET last_error_code = 'ORIGIN_SEQUENCE_GAP'
             WHERE command_id = ?1",
            [&conflicted.command_id],
        )
        .expect("record sequence conflict");
    }
    let error = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect_err("a sequence conflict requires reconciliation, not blind replay");
    assert!(format!("{error:#}").contains("ORIGIN_SEQUENCE_GAP"));
    assert_eq!(cloud.command_requests().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn body_hash_and_receipt_mismatches_fail_closed_and_are_diagnosable() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);
    let mut envelope = command_envelope(1);
    envelope.body_hash = format!("sha256:{}", "0".repeat(64));
    seed_outbox(&repo, &envelope, "PENDING", 0, None);

    let error = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect_err("a changed durable command body must not be posted");
    assert!(format!("{error:#}").contains("CLOUD_OUTBOX_BLOCKED"));
    assert!(cloud.command_requests().is_empty());
    assert_eq!(
        outbox_state(&repo, &envelope.command_id),
        (
            "FAILED".to_string(),
            0,
            Some("CLOUD_OUTBOX_BODY_HASH_MISMATCH".to_string())
        )
    );
    let shown = cloud::status(&repo.store, &repo.root).expect("status after body mismatch");
    assert_eq!(shown.outbox_failed, 1);
    assert_eq!(
        shown.outbox_last_error_code.as_deref(),
        Some("CLOUD_OUTBOX_BODY_HASH_MISMATCH")
    );
    assert!(!shown.outbox_delivery_ready);

    let doctor = cli_output(&repo.root, ["doctor"]);
    assert!(doctor.status.success());
    let doctor = cli_json(&doctor);
    assert_eq!(doctor["data"]["cloud"]["outbox_failed"], 1);
    assert_eq!(doctor["data"]["cloud"]["outbox_delivery_ready"], false);

    let second_repo = create_repo();
    let wrong_receipt_cloud =
        MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new()).with_receipt_project("prj_wrong");
    let second_server = spawn_mock(wrong_receipt_cloud).await;
    link(&second_repo, &second_server);
    let second_envelope = command_envelope(1);
    seed_outbox(&second_repo, &second_envelope, "PENDING", 0, None);
    let error = cloud::flush_outbox(
        &second_repo.store,
        &second_repo.root,
        default_delivery_options(),
    )
    .await
    .expect_err("a receipt for another project must not be persisted");
    assert!(format!("{error:#}").contains("CLOUD_RECEIPT_MISMATCH"));
    assert_eq!(receipt_count(&second_repo, &second_envelope.command_id), 0);
    assert_eq!(
        outbox_state(&second_repo, &second_envelope.command_id).0,
        "FAILED"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_envelope_hash_detects_metadata_tampering_before_any_http_request() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "PENDING", 0, None);
    {
        let conn = Connection::open(&repo.database).expect("open tamper fixture database");
        conn.execute("DROP TRIGGER cloud_outbox_identity_immutable", [])
            .expect("simulate an offline damaged store");
        let mut changed = serde_json::to_value(&envelope).unwrap();
        changed["correlation_id"] = json!("cor_tampered");
        conn.execute(
            "UPDATE cloud_outbox SET envelope_json = ?2 WHERE command_id = ?1",
            params![
                envelope.command_id,
                serde_json::to_string(&changed).unwrap()
            ],
        )
        .expect("tamper with excluded body-hash metadata");
    }

    let error = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect_err("full envelope hash must catch metadata tampering");
    assert!(format!("{error:#}").contains("CLOUD_OUTBOX_BLOCKED"));
    assert!(cloud.command_requests().is_empty());
    assert_eq!(
        outbox_state(&repo, &envelope.command_id).2.as_deref(),
        Some("CLOUD_OUTBOX_ENVELOPE_HASH_MISMATCH")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_in_flight_lease_is_reclaimed_after_a_client_crash() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(cloud).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    let expired = (Utc::now() - ChronoDuration::minutes(5)).to_rfc3339();
    seed_outbox(&repo, &envelope, "IN_FLIGHT", 1, Some(expired));

    let outcome = cloud::flush_outbox(&repo.store, &repo.root, default_delivery_options())
        .await
        .expect("reclaim expired in-flight command");
    assert_eq!(outcome.http_attempts, 1);
    assert_eq!(outbox_state(&repo, &envelope.command_id).1, 2);
    assert_eq!(outbox_state(&repo, &envelope.command_id).0, "ACKNOWLEDGED");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_version_and_event_head_are_kept_as_independent_counters() {
    let repo = create_repo();
    let event_1 = event(1, "GENESIS");
    let event_2 = event(2, &event_1.event_hash);
    let remote_status = SyncStatus {
        project_version: 1,
        cloud_head: 2,
        head_hash: event_2.event_hash.clone(),
        ..status(2, &event_2.event_hash, 1)
    };
    let pages = BTreeMap::from([(0, page(vec![event_1, event_2], 1, false))]);
    let cloud = MockCloud::new(remote_status, pages);
    let server = spawn_mock(cloud).await;
    link(&repo, &server);

    let outcome = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("pull two events from one project-version increment");
    assert_eq!(outcome.status.cursor, 2);
    assert_eq!(outcome.status.cloud_head, Some(2));
    assert_eq!(outcome.status.project_version, Some(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_mcp_and_api_use_one_receipt_barrier_and_minimal_cloud_commands() {
    let repo = create_repo();
    let mock = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(mock.clone()).await;
    let service = Foremerge::new(repo.store.clone());
    service
        .bind_repository_cwd(&repo.root)
        .expect("bind shared repository");
    link(&repo, &server);
    cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("verify link before mutations");

    let registered = cli_output_async(
        repo.root.clone(),
        vec![
            "agent".into(),
            "register".into(),
            "--name".into(),
            "cli-agent".into(),
            "--model".into(),
            "test-model".into(),
            "--capability".into(),
            "testing".into(),
        ],
    )
    .await;
    assert!(
        registered.status.success(),
        "CLI registration failed: {}",
        String::from_utf8_lossy(&registered.stderr)
    );
    let registered = cli_json(&registered);
    let cli_agent_id = registered["data"]["id"].as_str().unwrap().to_string();
    assert_eq!(registered["data"]["cloud"]["canonical"], true);
    assert_eq!(
        registered["data"]["cloud"]["delivery_state"],
        "ACKNOWLEDGED"
    );

    let mcp_published = mcp::handle_message(
        &service,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "publish_intent",
                "arguments": {
                    "intent_id": "int_mcp_01",
                    "task_id": "tsk_mcp_01",
                    "agent_id": cli_agent_id,
                    "task": "mcp task",
                    "summary": "publish through MCP",
                    "rationale": "private reasoning must stay local",
                    "metadata": {
                        "prompt": "private prompt",
                        "secret": "private secret",
                        "stdout": "private stdout"
                    }
                }
            }
        }),
    )
    .await
    .expect("MCP response");
    assert_eq!(mcp_published["result"]["isError"], false);
    assert_eq!(
        mcp_published["result"]["structuredContent"]["intent"]["id"],
        "int_mcp_01"
    );
    assert_eq!(
        mcp_published["result"]["structuredContent"]["cloud"]["canonical"],
        true
    );

    let app = api::router(api::ApiState {
        service: service.clone(),
        token: None,
    });
    let (register_status, api_registered) = api_post(
        app.clone(),
        "/v1/agents/register",
        json!({
            "agent_id": "agt_api_01",
            "name": "api-agent",
            "model": "test-model",
            "worktree": repo.root
        }),
    )
    .await;
    assert_eq!(register_status, StatusCode::OK, "{api_registered}");
    assert_eq!(api_registered["data"]["id"], "agt_api_01");
    assert_eq!(api_registered["data"]["cloud"]["canonical"], true);

    let (publish_status, api_published) = api_post(
        app,
        "/v1/intents",
        json!({
            "intent_id": "int_api_01",
            "task_id": "tsk_api_01",
            "agent_id": "agt_api_01",
            "task": "api task",
            "summary": "publish through API",
            "rationale": "another private rationale",
            "metadata": { "env": "private env", "stderr": "private stderr" }
        }),
    )
    .await;
    assert_eq!(publish_status, StatusCode::OK, "{api_published}");
    assert_eq!(api_published["data"]["intent"]["id"], "int_api_01");
    assert_eq!(api_published["data"]["cloud"]["canonical"], true);

    let commands = mock.command_requests();
    assert_eq!(commands.len(), 4);
    assert_eq!(
        commands
            .iter()
            .map(|command| command.origin_seq)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    assert!(
        commands
            .iter()
            .all(|command| command.expected_project_version.is_none()),
        "register-agent and publish-intent envelopes must be safe across concurrent origins"
    );
    assert!(mock.command_request_bodies().iter().all(|body| {
        serde_json::from_slice::<Value>(body).unwrap()["expected_project_version"].is_null()
    }));
    match &commands[0].command {
        SyncCommand::RegisterAgent(request) => {
            assert_eq!(request.agent_id.as_deref(), Some(cli_agent_id.as_str()));
            assert_eq!(request.name, "cli-agent");
            assert_eq!(request.model.as_deref(), Some("test-model"));
            assert_eq!(request.capabilities, vec!["testing"]);
            assert_eq!(request.worktree, None);
        }
        other => panic!("expected register command, got {other:?}"),
    }
    match &commands[1].command {
        SyncCommand::PublishIntent(request) => {
            assert_eq!(request.intent_id.as_deref(), Some("int_mcp_01"));
            assert_eq!(request.task_id.as_deref(), Some("tsk_mcp_01"));
            assert_eq!(request.rationale, None);
            assert_eq!(request.metadata, json!({}));
        }
        other => panic!("expected publish command, got {other:?}"),
    }
    match &commands[2].command {
        SyncCommand::RegisterAgent(request) => {
            assert_eq!(request.agent_id.as_deref(), Some("agt_api_01"));
            assert_eq!(request.worktree, None);
        }
        other => panic!("expected register command, got {other:?}"),
    }
    match &commands[3].command {
        SyncCommand::PublishIntent(request) => {
            assert_eq!(request.intent_id.as_deref(), Some("int_api_01"));
            assert_eq!(request.task_id.as_deref(), Some("tsk_api_01"));
            assert_eq!(request.rationale, None);
            assert_eq!(request.metadata, json!({}));
        }
        other => panic!("expected publish command, got {other:?}"),
    }

    let conn = Connection::open(&repo.database).expect("inspect local-only private fields");
    let mcp_private: (Option<String>, String) = conn
        .query_row(
            "SELECT rationale, metadata_json FROM intents WHERE id = 'int_mcp_01'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        mcp_private.0.as_deref(),
        Some("private reasoning must stay local")
    );
    assert!(mcp_private.1.contains("private secret"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn atomic_enqueue_failure_rolls_back_the_local_agent_and_origin_sequence() {
    let repo = create_repo();
    let mock = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(mock).await;
    let service = Foremerge::new(repo.store.clone());
    service.bind_repository_cwd(&repo.root).unwrap();
    link(&repo, &server);
    cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .unwrap();
    {
        let conn = Connection::open(&repo.database).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER cloud_publish_through_test_abort
             AFTER INSERT ON cloud_outbox
             BEGIN SELECT RAISE(ABORT, 'simulated atomic enqueue crash'); END;",
        )
        .unwrap();
    }

    let failed = cli_output_async(
        repo.root.clone(),
        vec![
            "agent".into(),
            "register".into(),
            "--name".into(),
            "rolled-back-agent".into(),
        ],
    )
    .await;
    assert!(!failed.status.success());
    let conn = Connection::open(&repo.database).unwrap();
    let state: (i64, i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agents),
                    (SELECT COUNT(*) FROM cloud_outbox),
                    (SELECT last_origin_seq FROM cloud_link_generations WHERE state = 'ACTIVE')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(state, (0, 0, 0));
    conn.execute("DROP TRIGGER cloud_publish_through_test_abort", [])
        .unwrap();
    drop(conn);

    let retried = cli_output_async(
        repo.root.clone(),
        vec![
            "agent".into(),
            "register".into(),
            "--name".into(),
            "committed-agent".into(),
        ],
    )
    .await;
    assert!(retried.status.success());
    assert_eq!(cli_json(&retried)["data"]["cloud"]["origin_seq"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unavailable_cloud_is_explicitly_degraded_and_later_flush_recovers() {
    let repo = create_repo();
    let mock =
        MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new()).with_command_failures(3, false);
    let server = spawn_mock(mock).await;
    let service = Foremerge::new(repo.store.clone());
    service.bind_repository_cwd(&repo.root).unwrap();
    link(&repo, &server);
    cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .unwrap();

    let degraded = cli_output_async(
        repo.root.clone(),
        vec![
            "agent".into(),
            "register".into(),
            "--name".into(),
            "degraded-agent".into(),
        ],
    )
    .await;
    assert!(!degraded.status.success());
    let degraded_json = cli_json(&degraded);
    assert_eq!(degraded_json["error"]["code"], "CLOUD_MUTATION_DEGRADED");
    assert!(
        degraded_json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("local attempted mutation")
    );

    let conn = Connection::open(&repo.database).unwrap();
    let durable: (i64, String, String) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agents), command_id, state
             FROM cloud_outbox",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(durable.0, 1);
    assert_eq!(durable.2, "PENDING");
    conn.execute(
        "UPDATE cloud_outbox SET next_attempt_at = NULL WHERE command_id = ?1",
        [&durable.1],
    )
    .unwrap();
    drop(conn);

    let recovered = cloud::flush_outbox(
        &repo.store,
        &repo.root,
        DeliveryOptions {
            timeout_seconds: 3,
            ..DeliveryOptions::default()
        },
    )
    .await
    .expect("retry durable command after connectivity returns");
    assert_eq!(recovered.acknowledged_commands, 1);
    assert_eq!(receipt_count(&repo, &durable.1), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn automatic_receipt_barrier_has_one_two_second_deadline_and_releases_its_lease() {
    let repo = create_repo();
    let mock =
        MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new()).with_command_delay_millis(5_000);
    let server = spawn_mock(mock.clone()).await;
    let service = Foremerge::new(repo.store.clone());
    service.bind_repository_cwd(&repo.root).unwrap();
    link(&repo, &server);
    cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .unwrap();
    let app = api::router(api::ApiState {
        service,
        token: None,
    });

    let started = tokio::time::Instant::now();
    let (status, body) = api_post(
        app,
        "/v1/agents/register",
        json!({
            "agent_id": "agt_deadline_01",
            "name": "deadline-agent"
        }),
    )
    .await;
    let elapsed = started.elapsed();

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "CLOUD_MUTATION_DEGRADED");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("two-second wall-clock budget")
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(1_800),
        "automatic barrier returned too early after {elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(4),
        "automatic barrier exceeded its one overall deadline: {elapsed:?}"
    );

    let conn = Connection::open(&repo.database).unwrap();
    let durable: (
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agents), command_id, state, in_flight_at,
                    lease_expires_at, next_attempt_at
             FROM cloud_outbox",
            [],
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
        .unwrap();
    let error_code: String = conn
        .query_row(
            "SELECT last_error_code FROM cloud_outbox WHERE command_id = ?1",
            [&durable.1],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(durable.0, 1);
    assert_eq!(durable.2, "PENDING");
    assert_eq!(durable.3, None);
    assert_eq!(durable.4, None);
    assert_eq!(durable.5, None);
    assert_eq!(error_code, "CLOUD_MUTATION_DEADLINE");
    drop(conn);

    mock.set_command_delay_millis(0);
    let recovered = cloud::flush_outbox(
        &repo.store,
        &repo.root,
        DeliveryOptions {
            timeout_seconds: 3,
            ..DeliveryOptions::default()
        },
    )
    .await
    .expect("manual flush should immediately recover the durable command");
    assert_eq!(recovered.acknowledged_commands, 1);
    assert_eq!(receipt_count(&repo, &durable.1), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn canonical_replay_reconciles_pending_local_agent_and_intent_without_duplicate_rows() {
    let repo = create_repo();
    let agent = Agent {
        id: "agt_pending_reconcile".to_string(),
        name: "pending-agent".to_string(),
        model: Some("test-model".to_string()),
        capabilities: vec!["testing".to_string()],
        worktree: None,
        git_branch: None,
        git_head: None,
        status: "ACTIVE".to_string(),
        registered_at: "2026-08-28T12:00:01.000000Z".to_string(),
    };
    let event_1 = agent_event(1, "GENESIS", agent.clone());
    let intent = intent_record(
        &agent.id,
        "int_pending_reconcile",
        "tsk_pending_reconcile",
        "2026-08-28T12:00:02.000000Z",
    );
    let event_2 = intent_event(2, &event_1.event_hash, intent.clone());
    let mock = MockCloud::new(
        status(2, &event_2.event_hash, 1),
        BTreeMap::from([(0, page(vec![event_1, event_2], 2, false))]),
    )
    .with_command_failures(6, false);
    let server = spawn_mock(mock).await;
    let service = Foremerge::new(repo.store.clone());
    service.bind_repository_cwd(&repo.root).unwrap();
    link(&repo, &server);
    bind_active_generation(&repo, 0);
    let app = api::router(api::ApiState {
        service: service.clone(),
        token: None,
    });

    let (register_status, register_body) = api_post(
        app.clone(),
        "/v1/agents/register",
        json!({
            "agent_id": agent.id,
            "name": agent.name,
            "model": agent.model,
            "capabilities": agent.capabilities
        }),
    )
    .await;
    assert_eq!(register_status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(register_body["error"]["code"], "CLOUD_MUTATION_DEGRADED");

    let (intent_status, intent_body) = api_post(
        app,
        "/v1/intents",
        json!({
            "intent_id": intent.id,
            "task_id": intent.task_id,
            "agent_id": intent.agent_id,
            "task": intent.task,
            "summary": intent.summary,
            "rationale": "private local rationale",
            "scopes": [{
                "kind": "component",
                "key": "cloud-replay",
                "operation": "modify"
            }],
            "metadata": {"prompt": "private local prompt"}
        }),
    )
    .await;
    assert_eq!(intent_status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(intent_body["error"]["code"], "CLOUD_MUTATION_DEGRADED");
    assert_eq!(local_event_count(&repo), 2);

    let synced = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("reconcile canonical events with pending local attempts");
    assert_eq!(synced.status.applied_projection_cursor, 2);
    assert_eq!(service.list_agents().unwrap().len(), 1);
    let reconciled = service.get_intent("int_pending_reconcile").unwrap();
    assert_eq!(
        reconciled.rationale.as_deref(),
        Some("private local rationale")
    );
    assert_eq!(
        reconciled.metadata,
        json!({"prompt": "private local prompt"})
    );
    let conn = Connection::open(&repo.database).unwrap();
    let counts: (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agents),
                    (SELECT COUNT(*) FROM tasks),
                    (SELECT COUNT(*) FROM intents),
                    (SELECT COUNT(*) FROM cloud_outbox)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 1, 1, 2));
    assert_eq!(projection_provenance_count(&repo, "LOCAL_RECONCILED"), 3);
    assert_eq!(projection_provenance_count(&repo, "CLOUD_ONLY"), 0);
    assert_eq!(local_event_count(&repo), 2);
}

/// Cloud says only that an intent was published, and sync can bring that back
/// long after the work has moved on here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn syncing_a_publication_back_keeps_what_the_intent_became_locally() {
    let repo = create_repo();
    let worktree = add_linked_worktree(&repo);
    let service = Foremerge::new(repo.store.clone());
    service.bind_repository_cwd(&repo.root).unwrap();
    let mut agent = service
        .register_agent(RegisterAgentRequest {
            agent_id: Some("agt_ahead".to_string()),
            name: "ahead-agent".to_string(),
            model: None,
            capabilities: Vec::new(),
            worktree: Some(worktree.to_string_lossy().into_owned()),
        })
        .unwrap()
        .agent;
    agent.registered_at = "2026-08-28T12:00:01.000000Z".to_string();
    let states = [
        "INTENT",
        "CLAIMED",
        "IN_PROGRESS",
        "PROVISIONAL",
        "DISCARDED",
    ];
    let mut events = vec![agent_event(1, "GENESIS", agent.clone())];
    let mut before = Vec::new();
    for (index, reached) in states.into_iter().enumerate() {
        let scope = Scope::new("component", format!("area-{index}"));
        let published = service
            .publish_intent(PublishIntentRequest {
                intent_id: Some(format!("int_ahead_{index}")),
                task_id: Some(format!("tsk_ahead_{index}")),
                agent_id: agent.id.clone(),
                task: format!("task {index}"),
                summary: format!("Change area {index}"),
                rationale: None,
                scopes: vec![ScopeClaim::new(scope.clone(), Operation::Modify)],
                depends_on: Vec::new(),
                metadata: json!({}),
            })
            .unwrap()
            .intent;
        if matches!(reached, "CLAIMED" | "IN_PROGRESS" | "PROVISIONAL") {
            service
                .claim_work(ClaimWorkRequest {
                    agent_id: agent.id.clone(),
                    intent_id: published.id.clone(),
                    scopes: vec![scope],
                    reason: None,
                    lease_seconds: 3600,
                })
                .unwrap();
        }
        if matches!(reached, "IN_PROGRESS" | "PROVISIONAL") {
            service.start_work(&agent.id, &published.id).unwrap();
        }
        if reached == "PROVISIONAL" {
            service
                .publish_changeset(
                    serde_json::from_value(json!({
                        "agent_id": agent.id,
                        "intent_id": published.id,
                        "summary": "Changed it",
                    }))
                    .unwrap(),
                )
                .unwrap();
        }
        if reached == "DISCARDED" {
            service
                .discard_work(&agent.id, &published.id, "no longer needed")
                .unwrap();
        }
        let local = service.get_intent(&published.id).unwrap();
        assert_eq!(local.status, reached);
        before.push(local);

        let mut canonical = published;
        canonical.created_at = format!("2026-08-28T12:00:{:02}.000000Z", index + 2);
        canonical.updated_at = canonical.created_at.clone();
        let previous = events.last().unwrap().event_hash.clone();
        events.push(intent_event(index as u64 + 2, &previous, canonical));
    }
    let head = events.len() as u64;
    let head_hash = events.last().unwrap().event_hash.clone();
    let server = spawn_mock(MockCloud::new(
        status(head, &head_hash, 1),
        BTreeMap::from([(0, page(events, head, false))]),
    ))
    .await;
    link(&repo, &server);

    let synced = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .expect("sync the publications back");
    assert_eq!(synced.status.applied_projection_cursor, head);
    assert_eq!(projection_provenance_count(&repo, "CLOUD_ONLY"), 0);
    let lifecycle = |intent: &Intent| (intent.status.clone(), intent.updated_at.clone());
    let after: Vec<_> = before
        .iter()
        .map(|local| lifecycle(&service.get_intent(&local.id).unwrap()))
        .collect();
    assert_eq!(after, before.iter().map(lifecycle).collect::<Vec<_>>());
}

/// Well under the request timeout these tests set, and well over the moment it
/// takes to read past a limit.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(20);

/// Answers every request with a chunked body of `size` bytes and then leaves
/// the body open, so a reader that waits for the end waits for its timeout.
async fn spawn_endless_response(size: usize) -> MockServer {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut request = [0_u8; 16 * 1024];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                          transfer-encoding: chunked\r\n\r\n",
                    )
                    .await;
                let chunk = vec![b' '; 64 * 1024];
                for _ in 0..size.div_ceil(chunk.len()) {
                    let header = format!("{:x}\r\n", chunk.len());
                    if socket.write_all(header.as_bytes()).await.is_err()
                        || socket.write_all(&chunk).await.is_err()
                        || socket.write_all(b"\r\n").await.is_err()
                    {
                        return;
                    }
                }
                std::future::pending::<()>().await;
            });
        }
    });
    MockServer {
        base_url: format!("http://{address}"),
        task,
    }
}

/// A response that does not say how long it is must still stop at the limit,
/// not be held in memory until it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_response_of_unknown_length_is_dropped_once_it_passes_its_limit() {
    let repo = create_repo();
    let server = spawn_endless_response(4 * 1024 * 1024).await;
    link(&repo, &server);

    let sync = cloud::sync(
        &repo.store,
        &repo.root,
        SyncOptions {
            timeout_seconds: 60,
            ..SyncOptions::default()
        },
    );
    let error = tokio::time::timeout(PATIENCE, sync)
        .await
        .expect("sync stops at the limit instead of waiting for the end")
        .expect_err("an oversized status is refused");
    assert!(format!("{error:#}").contains("RESOURCE_LIMIT"), "{error:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_receipt_of_unknown_length_is_dropped_once_it_passes_its_limit() {
    let repo = create_repo();
    let server = spawn_endless_response(4 * 1024 * 1024).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "PENDING", 0, None);
    let flush = cloud::flush_outbox(
        &repo.store,
        &repo.root,
        DeliveryOptions {
            timeout_seconds: 60,
            ..DeliveryOptions::default()
        },
    );
    let _ = tokio::time::timeout(PATIENCE, flush)
        .await
        .expect("flush stops at the limit instead of waiting for the end");
    // Cloud may have committed the command, so it stays queued for a retry.
    let (state, attempts, code) = outbox_state(&repo, &envelope.command_id);
    assert_eq!(state, "PENDING");
    assert_eq!(attempts, 3);
    assert_eq!(code.as_deref(), Some("CLOUD_RECEIPT_AMBIGUOUS"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_git_worktree_locations_share_one_link_and_gap_free_origin_sequence() {
    let repo = create_repo();
    let second_worktree = add_linked_worktree(&repo);
    assert_eq!(
        git::resolve_database_path(&second_worktree, None),
        repo.database
    );
    let mock = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(mock.clone()).await;
    let service = Foremerge::new(repo.store.clone());
    service.bind_repository_cwd(&repo.root).unwrap();
    link(&repo, &server);
    cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .unwrap();
    assert_eq!(
        cloud::config_path(&second_worktree).unwrap(),
        cloud::config_path(&repo.root).unwrap()
    );

    let first = cli_output_async(
        repo.root.clone(),
        vec![
            "agent".into(),
            "register".into(),
            "--name".into(),
            "first-location".into(),
        ],
    )
    .await;
    assert!(first.status.success());
    let second = cli_output_async(
        second_worktree.clone(),
        vec![
            "agent".into(),
            "register".into(),
            "--name".into(),
            "second-location".into(),
        ],
    )
    .await;
    assert!(second.status.success());
    assert_eq!(cli_json(&first)["data"]["cloud"]["origin_seq"], 1);
    assert_eq!(cli_json(&second)["data"]["cloud"]["origin_seq"], 2);

    let commands = mock.command_requests();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].origin_seq, 1);
    assert_eq!(commands[1].origin_seq, 2);
    for command in commands {
        match command.command {
            SyncCommand::RegisterAgent(request) => assert_eq!(request.worktree, None),
            other => panic!("expected register command, got {other:?}"),
        }
    }
    let conn = Connection::open(&repo.database).unwrap();
    let local_worktrees = conn
        .prepare("SELECT worktree FROM agents ORDER BY registered_at, id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let first_canonical = fs::canonicalize(&repo.root).unwrap();
    let second_canonical = fs::canonicalize(&second_worktree).unwrap();
    assert!(
        local_worktrees
            .iter()
            .any(|path| Path::new(path) == first_canonical)
    );
    assert!(
        local_worktrees
            .iter()
            .any(|path| Path::new(path) == second_canonical)
    );
}

#[test]
fn unlinked_cli_registration_keeps_the_legacy_shape_and_has_no_outbox() {
    let repo = create_repo();
    let registered = cli_output(
        &repo.root,
        ["agent", "register", "--name", "standalone-agent"],
    );
    assert!(registered.status.success());
    let registered = cli_json(&registered);
    assert!(registered["data"].get("cloud").is_none());
    assert!(
        registered["data"]["id"]
            .as_str()
            .unwrap()
            .starts_with("agt_")
    );
    let conn = Connection::open(&repo.database).unwrap();
    let outbox: i64 = conn
        .query_row("SELECT COUNT(*) FROM cloud_outbox", [], |row| row.get(0))
        .unwrap();
    assert_eq!(outbox, 0);
}

fn foremerge_bin() -> &'static Path {
    assert_cmd::cargo::cargo_bin!("foremerge")
}

fn cli_output<I, S>(root: &Path, args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Command::new(foremerge_bin())
        .arg("--json")
        .arg("--cwd")
        .arg(root)
        .args(args)
        .output()
        .expect("run Foremerge CLI")
}

async fn cli_output_async(root: PathBuf, args: Vec<String>) -> Output {
    tokio::task::spawn_blocking(move || cli_output(&root, args))
        .await
        .expect("join Foremerge CLI")
}

async fn api_post(app: Router, path: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .expect("call loopback API");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect loopback response")
        .to_bytes();
    let value = serde_json::from_slice(&bytes).expect("decode loopback response");
    (status, value)
}

fn cli_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "CLI output was not JSON: {error}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn cloud_cli_json_link_status_and_unlink_never_persist_a_raw_token() {
    let repo = create_repo();
    let raw_secret = "secret-that-must-not-be-persisted";
    let rejected = cli_output(
        &repo.root,
        [
            "cloud",
            "link",
            "--project",
            PROJECT_ID,
            "--base-url",
            "https://cloud.example.invalid",
            "--credential-ref",
            raw_secret,
        ],
    );
    assert!(!rejected.status.success());
    let rejected_json = cli_json(&rejected);
    assert_eq!(rejected_json["error"]["code"], "INVALID_INPUT");
    assert!(!String::from_utf8_lossy(&rejected.stdout).contains(raw_secret));

    let linked = cli_output(
        &repo.root,
        [
            "cloud",
            "link",
            "--project",
            PROJECT_ID,
            "--base-url",
            "https://cloud.example.invalid",
            "--origin",
            ORIGIN_ID,
            "--credential-ref",
            "env:PATH",
        ],
    );
    assert!(linked.status.success());
    assert_eq!(cli_json(&linked)["data"]["linked"], true);

    let shown = cli_output(&repo.root, ["cloud", "status"]);
    assert!(shown.status.success());
    let shown = cli_json(&shown);
    assert_eq!(shown["data"]["credential_ref"], "env:PATH");
    assert_eq!(shown["data"]["local_history_queued"], false);
    assert_eq!(
        shown["data"]["mutation_mode"],
        "agent_intent_and_conflict_lifecycle_publish_through"
    );

    let config = fs::read_to_string(cloud::config_path(&repo.root).expect("config path"))
        .expect("read cloud config");
    assert!(!config.contains(raw_secret));
    let unlinked = cli_output(&repo.root, ["cloud", "unlink"]);
    assert!(unlinked.status.success());
    assert_eq!(cli_json(&unlinked)["data"]["local_state_preserved"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_cli_json_flush_delivers_only_a_pre_enqueued_command() {
    let repo = create_repo();
    let cloud = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(cloud.clone()).await;
    link(&repo, &server);
    let envelope = command_envelope(1);
    seed_outbox(&repo, &envelope, "PENDING", 0, None);

    let flushed = cli_output(
        &repo.root,
        [
            "cloud",
            "flush",
            "--max-commands",
            "1",
            "--timeout-seconds",
            "3",
        ],
    );
    assert!(
        flushed.status.success(),
        "flush failed: {}",
        String::from_utf8_lossy(&flushed.stderr)
    );
    let flushed = cli_json(&flushed);
    assert_eq!(flushed["data"]["acknowledged_commands"], 1);
    assert_eq!(flushed["data"]["http_attempts"], 1);
    assert_eq!(cloud.command_requests().len(), 1);
    assert_eq!(receipt_count(&repo, &envelope.command_id), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continuous_sync_once_advances_verified_state_without_manual_sync() {
    let repo = create_repo();
    let event_1 = event(1, "GENESIS");
    let pages = BTreeMap::from([(0, page(vec![event_1.clone()], 1, false))]);
    let mock = MockCloud::new(status(1, &event_1.event_hash, 1), pages);
    let server = spawn_mock(mock).await;
    link(&repo, &server);
    let service = Foremerge::new(repo.store.clone());

    let update = foremerge::cloud_watch::cycle(&service, &repo.root)
        .await
        .unwrap();

    assert_eq!(update.project_id, PROJECT_ID);
    assert_eq!(update.verified_cursor, 1);
    assert_eq!(update.applied_cursor, 1);
    assert_eq!(update.projection_lag_events, 0);
    assert_eq!(update.pending_commands, 0);
    assert!(update.high_conflict_ids.is_empty());
    assert!(update.delivery_error_code.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_watch_cli_once_reports_verified_state_and_rejects_zero_interval() {
    let repo = create_repo();
    let mock = MockCloud::new(status(0, "GENESIS", 1), BTreeMap::new());
    let server = spawn_mock(mock).await;
    link(&repo, &server);
    let root = repo.root.clone();
    let output =
        tokio::task::spawn_blocking(move || cli_output(&root, ["cloud", "watch", "--once"]))
            .await
            .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["verified_cursor"], 0);
    assert_eq!(value["data"]["project_id"], PROJECT_ID);
    let output = cli_output(
        &repo.root,
        ["cloud", "watch", "--interval-seconds", "0", "--once"],
    );
    assert!(!output.status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_observation_replay_and_retention_recovery_preserve_later_agents() {
    let repo = create_repo();
    let snapshot_repo = create_repo();
    let first = event(1, "GENESIS");
    let mut observed = CanonicalEvent {
        tenant_id: TENANT_ID.into(),
        project_id: PROJECT_ID.into(),
        seq: 2,
        event_id: "evt_provider_2".into(),
        schema_version: SCHEMA_VERSION,
        event_type: "provider.observed".into(),
        entity_type: "provider_observation".into(),
        entity_id: "pob_repository".into(),
        actor_id: None,
        payload: json!({"observation_id":"pob_repository", "provider":"github", "kind":"repository.linked",
            "subject":{"repository":"example/repo"}, "data":{"linked":true},
            "assurance":"provider-verified", "observed_at":"2026-08-28T12:00:02+00:00"}),
        created_at: "2026-08-28T12:00:02.000000Z".into(),
        prev_hash: first.event_hash.clone(),
        event_hash: String::new(),
    };
    observed.event_hash = canonical_event_hash(&observed).unwrap();
    let third = event(3, &observed.event_hash);
    let server = spawn_mock(MockCloud::new(
        status(3, &third.event_hash, 1),
        BTreeMap::from([(0, page(vec![first, observed, third.clone()], 1, false))]),
    ))
    .await;
    link(&repo, &server);
    let replay = cloud::sync(&repo.store, &repo.root, default_sync_options())
        .await
        .unwrap();
    assert_eq!(replay.status.applied_projection_cursor, 3);
    assert_eq!(
        Foremerge::new(repo.store.clone())
            .list_agents()
            .unwrap()
            .len(),
        2
    );

    let (snapshot, key) = signed_snapshot_with_projections(
        TENANT_ID,
        2,
        &third.prev_hash,
        3,
        1,
        SnapshotProjections {
            agents: vec![agent_record(1, "2026-08-28T12:00:01.000000Z")],
            intents: vec![],
            claims: vec![],
            conflicts: vec![],
            provider_observations: vec![ProviderObservation {
                observation_id: "pob_repository".into(),
                provider: "github".into(),
                kind: "repository.linked".into(),
                subject: json!({"repository":"example/repo"}),
                data: json!({"linked":true}),
                assurance: "provider-verified".into(),
                observed_at: "2026-08-28T12:00:02.000000Z".into(),
                received_at: "2026-08-28T12:00:02.000000Z".into(),
                event_seq: 2,
            }],
            coordination_messages: vec![],
            conflict_resolution_approvals: vec![],
            conflict_resolutions: vec![],
        },
    );
    let snapshot_server = spawn_mock(
        MockCloud::new(
            status(3, &third.event_hash, 3),
            BTreeMap::from([(2, page(vec![third], 1, false))]),
        )
        .with_snapshot(snapshot, key),
    )
    .await;
    link(&snapshot_repo, &snapshot_server);
    let recovered = cloud::sync(
        &snapshot_repo.store,
        &snapshot_repo.root,
        default_sync_options(),
    )
    .await
    .unwrap();
    assert_eq!(recovered.status.applied_projection_cursor, 3);
    assert_eq!(
        Foremerge::new(snapshot_repo.store.clone())
            .list_agents()
            .unwrap()
            .len(),
        2
    );
    let projected = |repo: &RepoFixture| -> String {
        Connection::open(&repo.database)
            .unwrap()
            .query_row(
                "SELECT canonical_json FROM cloud_provider_observations",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(projected(&repo), projected(&snapshot_repo));
}
