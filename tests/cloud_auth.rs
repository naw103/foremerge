use anyhow::{Result, bail};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{SecondsFormat, Utc};
use foremerge::{
    Store,
    cloud::{
        self, CloudLinkRequest, CloudLoginRequest, CloudLogoutOptions, CloudSecretStore,
        SyncOptions,
    },
    git,
};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tempfile::TempDir;
use tokio::task::JoinHandle;

const PROJECT_ID: &str = "prj_auth_test";
const TENANT_ID: &str = "ten_auth_test";
const ORIGIN_ID: &str = "orgn_auth_test";
const CONNECTOR_ID: &str = "conn_auth_test";
const ACCESS_ONE: &str = "access_initial_PRIVATE";
const ACCESS_TWO: &str = "access_rotated_PRIVATE";
const ACCESS_THREE: &str = "access_rotated_again_PRIVATE";
const REFRESH_ONE: &str = "fmr_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const REFRESH_TWO: &str = "fmr_BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
const REFRESH_THREE: &str = "fmr_CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";

struct RepoFixture {
    _temp: TempDir,
    root: PathBuf,
    database: PathBuf,
    store: Store,
}

#[derive(Clone, Default)]
struct MemorySecrets {
    values: Arc<Mutex<BTreeMap<String, String>>>,
    fail_next_active_put: Arc<AtomicBool>,
    fail_active_puts: Arc<AtomicBool>,
    last_deleted: Arc<Mutex<Option<String>>>,
}

impl MemorySecrets {
    fn fail_next_active_put(&self) {
        self.fail_next_active_put.store(true, Ordering::SeqCst);
    }

    fn fail_active_puts(&self, value: bool) {
        self.fail_active_puts.store(value, Ordering::SeqCst);
    }

    fn only_document(&self) -> Option<String> {
        self.values
            .lock()
            .expect("secret map")
            .values()
            .next()
            .cloned()
    }

    fn count(&self) -> usize {
        self.values.lock().expect("secret map").len()
    }

    fn last_deleted(&self) -> Option<String> {
        self.last_deleted.lock().expect("deleted secret").clone()
    }

    fn expire_active_access_token(&self) {
        let mut values = self.values.lock().unwrap();
        let document = values.values_mut().next().expect("active credential");
        let mut value: Value = serde_json::from_str(document).unwrap();
        assert_eq!(value["state"], "active");
        value["access_expires_at"] = json!("2020-01-01T00:00:00.000000Z");
        *document = serde_json::to_string(&value).unwrap();
    }
}

impl CloudSecretStore for MemorySecrets {
    fn get(&self, locator: &str) -> Result<Option<String>> {
        Ok(self
            .values
            .lock()
            .map_err(|_| anyhow::anyhow!("test secret mutex poisoned"))?
            .get(locator)
            .cloned())
    }

    fn put(&self, locator: &str, secret: &str) -> Result<()> {
        let active = serde_json::from_str::<Value>(secret)
            .ok()
            .and_then(|value| {
                value
                    .get("state")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .as_deref()
            == Some("active");
        if active
            && (self.fail_active_puts.load(Ordering::SeqCst)
                || self.fail_next_active_put.swap(false, Ordering::SeqCst))
        {
            bail!("CLOUD_KEYRING_UNAVAILABLE: injected keyring replacement failure");
        }
        self.values
            .lock()
            .map_err(|_| anyhow::anyhow!("test secret mutex poisoned"))?
            .insert(locator.to_string(), secret.to_string());
        Ok(())
    }

    fn delete(&self, locator: &str) -> Result<bool> {
        let removed = self
            .values
            .lock()
            .map_err(|_| anyhow::anyhow!("test secret mutex poisoned"))?
            .remove(locator);
        if let Some(value) = removed.as_ref() {
            *self.last_deleted.lock().unwrap() = Some(value.clone());
        }
        Ok(removed.is_some())
    }
}

struct UnavailableSecrets;

impl CloudSecretStore for UnavailableSecrets {
    fn get(&self, _locator: &str) -> Result<Option<String>> {
        bail!("CLOUD_KEYRING_UNAVAILABLE: injected unavailable keyring")
    }

    fn put(&self, _locator: &str, _secret: &str) -> Result<()> {
        bail!("CLOUD_KEYRING_UNAVAILABLE: injected unavailable keyring")
    }

    fn delete(&self, _locator: &str) -> Result<bool> {
        bail!("CLOUD_KEYRING_UNAVAILABLE: injected unavailable keyring")
    }
}

#[derive(Clone)]
struct AuthCloud {
    inner: Arc<AuthCloudInner>,
}

struct AuthCloudInner {
    poll_results: Mutex<VecDeque<&'static str>>,
    initial_access_lifetime: u64,
    current_access: Mutex<String>,
    current_refresh: Mutex<String>,
    refresh_replays: Mutex<BTreeMap<String, Value>>,
    refresh_bodies: Mutex<Vec<Value>>,
    revoke_bodies: Mutex<Vec<Value>>,
    status_authorizations: Mutex<Vec<String>>,
    reject_next_status: AtomicBool,
    reject_revoke: AtomicBool,
    invalid_token_identity: AtomicBool,
    block_recovery_path: Mutex<Option<PathBuf>>,
    device_requests: AtomicUsize,
}

impl AuthCloud {
    fn new(initial_access_lifetime: u64) -> Self {
        Self {
            inner: Arc::new(AuthCloudInner {
                poll_results: Mutex::new(VecDeque::from(["success"])),
                initial_access_lifetime,
                current_access: Mutex::new(ACCESS_ONE.to_string()),
                current_refresh: Mutex::new(REFRESH_ONE.to_string()),
                refresh_replays: Mutex::new(BTreeMap::new()),
                refresh_bodies: Mutex::new(Vec::new()),
                revoke_bodies: Mutex::new(Vec::new()),
                status_authorizations: Mutex::new(Vec::new()),
                reject_next_status: AtomicBool::new(false),
                reject_revoke: AtomicBool::new(false),
                invalid_token_identity: AtomicBool::new(false),
                block_recovery_path: Mutex::new(None),
                device_requests: AtomicUsize::new(0),
            }),
        }
    }

    fn with_poll_results(self, results: &[&'static str]) -> Self {
        *self.inner.poll_results.lock().expect("poll results") = results.iter().copied().collect();
        self
    }

    fn reject_next_status(&self) {
        self.inner.reject_next_status.store(true, Ordering::SeqCst);
    }

    fn reject_revoke(&self, value: bool) {
        self.inner.reject_revoke.store(value, Ordering::SeqCst);
    }

    fn invalidate_token_identity(&self) {
        self.inner
            .invalid_token_identity
            .store(true, Ordering::SeqCst);
    }

    fn block_recovery_path(&self, path: PathBuf) {
        *self.inner.block_recovery_path.lock().unwrap() = Some(path);
    }

    fn refresh_bodies(&self) -> Vec<Value> {
        self.inner.refresh_bodies.lock().unwrap().clone()
    }

    fn revoke_bodies(&self) -> Vec<Value> {
        self.inner.revoke_bodies.lock().unwrap().clone()
    }

    fn status_authorizations(&self) -> Vec<String> {
        self.inner.status_authorizations.lock().unwrap().clone()
    }

    fn device_requests(&self) -> usize {
        self.inner.device_requests.load(Ordering::SeqCst)
    }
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

async fn spawn_mock(cloud: AuthCloud) -> MockServer {
    let app = Router::new()
        .route("/api/v1/auth/device", post(device_authorize))
        .route("/api/v1/auth/device/token", post(device_token))
        .route("/api/v1/auth/device/refresh", post(device_refresh))
        .route("/api/v1/auth/device/revoke", post(device_revoke))
        .route("/sync/v1/projects/{project_id}/status", get(sync_status))
        .with_state(cloud);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind auth mock");
    let address = listener.local_addr().expect("auth mock address");
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve auth mock");
    });
    MockServer {
        base_url: format!("http://{address}"),
        task,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceRequest {
    client_name: String,
    scopes: Vec<String>,
}

async fn device_authorize(
    State(cloud): State<AuthCloud>,
    headers: HeaderMap,
    Json(request): Json<DeviceRequest>,
) -> Response {
    cloud.inner.device_requests.fetch_add(1, Ordering::SeqCst);
    if let Some(path) = cloud.inner.block_recovery_path.lock().unwrap().take() {
        fs::create_dir_all(path).expect("block recovery file with directory");
    }
    if request.client_name.len() < 2 || request.scopes.is_empty() {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let host = headers
        .get("host")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1");
    let off_origin = request.client_name == "evil prompt";
    Json(json!({
        "device_code": format!("fmd_{}", "D".repeat(64)),
        "user_code": "ABCD-EFGH",
        "verification_uri": if off_origin { "https://evil.example/device".to_string() } else { format!("http://{host}/device") },
        "verification_uri_complete": if off_origin { "https://evil.example/device?user_code=ABCD-EFGH".to_string() } else { format!("http://{host}/device?user_code=ABCD-EFGH") },
        "expires_in": 60,
        "interval": 1,
        "additive_control_capability": "ignored"
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PollRequest {
    device_code: String,
}

async fn device_token(
    State(cloud): State<AuthCloud>,
    Json(request): Json<PollRequest>,
) -> Response {
    if request.device_code != format!("fmd_{}", "D".repeat(64)) {
        return oauth_error("invalid_grant");
    }
    let result = cloud
        .inner
        .poll_results
        .lock()
        .expect("poll results")
        .pop_front()
        .unwrap_or("success");
    match result {
        "authorization_pending" | "slow_down" | "expired_token" | "access_denied" => {
            oauth_error(result)
        }
        "malformed_success" => (StatusCode::OK, "{").into_response(),
        _ => {
            let mut response =
                token_response(ACCESS_ONE, REFRESH_ONE, cloud.inner.initial_access_lifetime);
            if cloud.inner.invalid_token_identity.load(Ordering::SeqCst) {
                response["project_id"] = json!("invalid project id");
            }
            Json(response).into_response()
        }
    }
}

fn oauth_error(code: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": code,
            "error_description": "generic device authorization state"
        })),
    )
        .into_response()
}

fn token_response(access: &str, refresh: &str, expires_in: u64) -> Value {
    json!({
        "access_token": access,
        "token_type": "Bearer",
        "issued_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "expires_in": expires_in,
        "refresh_token": refresh,
        "refresh_token_expires_in": 7_776_000,
        "scope": "sync:read sync:write analysis:read",
        "connector_id": CONNECTOR_ID,
        "tenant_id": TENANT_ID,
        "project_id": PROJECT_ID,
        "origin_id": ORIGIN_ID,
        "additive_token_capability": { "enabled": true }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshRequest {
    refresh_token: String,
    rotation_id: String,
}

async fn device_refresh(
    State(cloud): State<AuthCloud>,
    Json(request): Json<RefreshRequest>,
) -> Response {
    let body = json!({
        "refresh_token": request.refresh_token,
        "rotation_id": request.rotation_id
    });
    cloud
        .inner
        .refresh_bodies
        .lock()
        .expect("refresh bodies")
        .push(body.clone());
    if let Some(replay) = cloud
        .inner
        .refresh_replays
        .lock()
        .expect("refresh replays")
        .get(&request.rotation_id)
        .cloned()
    {
        return Json(replay).into_response();
    }
    let current = cloud
        .inner
        .current_refresh
        .lock()
        .expect("current refresh")
        .clone();
    if request.refresh_token != current || !request.rotation_id.starts_with("rot_") {
        return oauth_error("invalid_grant");
    }
    let (next_access, next_refresh) = if current == REFRESH_ONE {
        (ACCESS_TWO, REFRESH_TWO)
    } else {
        (ACCESS_THREE, REFRESH_THREE)
    };
    let response = token_response(next_access, next_refresh, 300);
    *cloud.inner.current_access.lock().expect("current access") = next_access.to_string();
    *cloud.inner.current_refresh.lock().expect("current refresh") = next_refresh.to_string();
    cloud
        .inner
        .refresh_replays
        .lock()
        .expect("refresh replays")
        .insert(request.rotation_id, response.clone());
    Json(response).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeRequest {
    refresh_token: String,
}

async fn device_revoke(
    State(cloud): State<AuthCloud>,
    Json(request): Json<RevokeRequest>,
) -> Response {
    cloud
        .inner
        .revoke_bodies
        .lock()
        .expect("revoke bodies")
        .push(json!({ "refresh_token": request.refresh_token }));
    if cloud.inner.reject_revoke.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    Json(json!({ "message": "Token revocation request accepted." })).into_response()
}

async fn sync_status(State(cloud): State<AuthCloud>, headers: HeaderMap) -> Response {
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    cloud
        .inner
        .status_authorizations
        .lock()
        .expect("status authorizations")
        .push(authorization.clone());
    if cloud.inner.reject_next_status.swap(false, Ordering::SeqCst) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let expected = format!(
        "Bearer {}",
        cloud.inner.current_access.lock().expect("current access")
    );
    if authorization != expected {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({
        "tenant_id": TENANT_ID,
        "project_id": PROJECT_ID,
        "project_version": 0,
        "cloud_head": 0,
        "head_hash": "GENESIS",
        "earliest_available_seq": 1,
        "project_status": "ACTIVE",
        "retention_days": 30,
        "server_time": "2026-08-28T12:00:00.000000Z"
    }))
    .into_response()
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
    let temp = tempfile::tempdir().expect("fixture directory");
    let root = temp.path().join("repo");
    fs::create_dir(&root).expect("repository directory");
    git(&root, ["init", "--quiet"]);
    let database = git::resolve_database_path(&root, None);
    let store = Store::open(&database).expect("store");
    RepoFixture {
        _temp: temp,
        root,
        database,
        store,
    }
}

fn login_request(base_url: &str) -> CloudLoginRequest {
    CloudLoginRequest {
        base_url: base_url.to_string(),
        client_name: "Foremerge auth integration test".to_string(),
        scopes: Vec::new(),
        force: false,
        timeout_seconds: 5,
    }
}

async fn login_fixture(
    repo: &RepoFixture,
    server: &MockServer,
    secrets: &MemorySecrets,
) -> cloud::CloudLoginOutcome {
    cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        secrets,
        |_| Ok(()),
    )
    .await
    .expect("device login")
}

fn assert_repository_has_no_secret(repo: &RepoFixture, secret: &str) {
    let mut paths = vec![
        repo.database.clone(),
        PathBuf::from(format!("{}-wal", repo.database.display())),
        PathBuf::from(format!("{}-shm", repo.database.display())),
        cloud::config_path(&repo.root).expect("config path"),
    ];
    paths.push(
        cloud::config_path(&repo.root)
            .expect("config path")
            .parent()
            .unwrap()
            .join("cloud-auth-recovery.json"),
    );
    paths.retain(|path| path.exists());
    for path in paths {
        let bytes = fs::read(&path).expect("read local connector artifact");
        assert!(
            !bytes
                .windows(secret.len())
                .any(|window| window == secret.as_bytes()),
            "{} contains secret material",
            path.display()
        );
    }
}

#[tokio::test]
async fn happy_device_flow_binds_authoritative_identity_without_disclosing_tokens() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300);
    let server = spawn_mock(cloud.clone()).await;
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let captured = prompts.clone();
    let outcome = cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        &secrets,
        move |prompt| {
            captured.lock().unwrap().push(prompt.clone());
            Ok(())
        },
    )
    .await
    .expect("device login");

    assert_eq!(outcome.project_id, PROJECT_ID);
    assert_eq!(outcome.origin_id, ORIGIN_ID);
    assert_eq!(outcome.tenant_id, TENANT_ID);
    assert_eq!(outcome.connector_id, CONNECTOR_ID);
    assert!(outcome.credential_ref.starts_with("keyring:fmc_"));
    assert_eq!(prompts.lock().unwrap()[0].user_code, "ABCD-EFGH");
    let rendered = serde_json::to_string(&outcome).unwrap();
    for secret in [
        ACCESS_ONE,
        REFRESH_ONE,
        ACCESS_TWO,
        REFRESH_TWO,
        &format!("fmd_{}", "D".repeat(64)),
    ] {
        assert!(!rendered.contains(secret));
        assert_repository_has_no_secret(&repo, secret);
    }
    let status = cloud::status_with_secret_store(&repo.store, &repo.root, &secrets).unwrap();
    assert_eq!(status.connector_id.as_deref(), Some(CONNECTOR_ID));
    assert_eq!(status.credential_kind.as_deref(), Some("keyring"));
    assert_eq!(status.credential_state, "ready");
    assert!(status.credential_available);
    let acknowledgement = cloud.refresh_bodies();
    assert_eq!(acknowledgement.len(), 1);
    assert_eq!(acknowledgement[0]["refresh_token"], REFRESH_ONE);
    assert!(
        acknowledgement[0]["rotation_id"]
            .as_str()
            .is_some_and(|value| value.starts_with("rot_"))
    );
}

#[tokio::test]
async fn pending_and_slow_down_are_polled_to_success_without_exposing_device_code() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud =
        AuthCloud::new(300).with_poll_results(&["authorization_pending", "slow_down", "success"]);
    let server = spawn_mock(cloud).await;
    let prompt_text = Arc::new(Mutex::new(String::new()));
    let captured = prompt_text.clone();
    let outcome = cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        &secrets,
        move |prompt| {
            *captured.lock().unwrap() = serde_json::to_string(prompt)?;
            Ok(())
        },
    )
    .await
    .expect("pending device flow eventually succeeds");
    assert!(outcome.authenticated);
    assert!(!prompt_text.lock().unwrap().contains("fmd_"));
}

#[tokio::test]
async fn committed_exchange_with_an_incomplete_first_body_repolls_the_same_device_code() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300).with_poll_results(&["malformed_success", "success"]);
    let server = spawn_mock(cloud).await;

    let outcome = login_fixture(&repo, &server, &secrets).await;
    assert!(outcome.authenticated);
    assert_eq!(secrets.count(), 1);
}

#[tokio::test]
async fn restart_reuses_the_persisted_device_code_after_bounded_malformed_responses() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300).with_poll_results(&[
        "malformed_success",
        "malformed_success",
        "malformed_success",
        "success",
    ]);
    let server = spawn_mock(cloud.clone()).await;

    let first_error = cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        &secrets,
        |_| Ok(()),
    )
    .await
    .expect_err("first process exhausts bounded malformed-response retries");
    assert!(format!("{first_error:#}").contains("remained malformed"));
    assert_eq!(cloud.device_requests(), 1);
    assert_eq!(secrets.count(), 1);
    let pending = secrets.only_document().unwrap();
    assert!(pending.contains("\"state\":\"device_authorization_pending\""));

    let outcome = cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        &secrets,
        |_| Ok(()),
    )
    .await
    .expect("second process recovers the exact consumed response");
    assert!(outcome.authenticated);
    assert_eq!(
        cloud.device_requests(),
        1,
        "no second device flow is minted"
    );
    assert_eq!(secrets.count(), 1);
}

#[tokio::test]
async fn restart_replays_the_stable_initial_acknowledgement_rotation() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300);
    cloud.reject_revoke(true);
    let server = spawn_mock(cloud.clone()).await;
    secrets.fail_active_puts(true);

    let error = cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        &secrets,
        |_| Ok(()),
    )
    .await
    .expect_err("first process loses the acknowledged-token keyring commit");
    assert!(format!("{error:#}").contains("CLOUD_LOGIN_RECOVERY_REQUIRED"));
    assert!(
        secrets
            .only_document()
            .unwrap()
            .contains("\"state\":\"refresh_in_flight\"")
    );
    assert_eq!(cloud.device_requests(), 1);
    let first_rotation = cloud.refresh_bodies();
    assert_eq!(first_rotation.len(), 1);

    cloud.reject_revoke(false);
    secrets.fail_active_puts(false);
    let outcome = cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        &secrets,
        |_| Ok(()),
    )
    .await
    .expect("second process replays and commits the stable rotation");
    assert!(outcome.linked);
    assert_eq!(cloud.device_requests(), 1);
    let rotations = cloud.refresh_bodies();
    assert_eq!(rotations.len(), 2);
    assert_eq!(rotations[0], rotations[1]);
}

#[tokio::test]
async fn proactive_refresh_and_one_401_retry_rotate_once_and_use_the_new_access_token() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(1);
    let server = spawn_mock(cloud.clone()).await;
    login_fixture(&repo, &server, &secrets).await;
    secrets.expire_active_access_token();

    cloud::sync_with_secret_store(&repo.store, &repo.root, SyncOptions::default(), &secrets)
        .await
        .expect("proactive refresh sync");
    assert_eq!(cloud.refresh_bodies().len(), 2);
    let rotated_bearer = format!("Bearer {ACCESS_THREE}");
    assert_eq!(
        cloud.status_authorizations().last().map(String::as_str),
        Some(rotated_bearer.as_str())
    );

    let second_repo = create_repo();
    let second_secrets = MemorySecrets::default();
    let second_cloud = AuthCloud::new(300);
    let second_server = spawn_mock(second_cloud.clone()).await;
    login_fixture(&second_repo, &second_server, &second_secrets).await;
    second_cloud.reject_next_status();
    cloud::sync_with_secret_store(
        &second_repo.store,
        &second_repo.root,
        SyncOptions::default(),
        &second_secrets,
    )
    .await
    .expect("401 refresh retry sync");
    assert_eq!(second_cloud.refresh_bodies().len(), 2);
    assert_eq!(
        second_cloud.status_authorizations(),
        vec![
            format!("Bearer {ACCESS_TWO}"),
            format!("Bearer {ACCESS_THREE}")
        ]
    );
}

#[tokio::test]
async fn failed_keyring_commit_releases_its_lease_and_logout_replays_the_rotation_immediately() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(1);
    let server = spawn_mock(cloud.clone()).await;
    login_fixture(&repo, &server, &secrets).await;
    secrets.expire_active_access_token();
    secrets.fail_next_active_put();

    let error =
        cloud::sync_with_secret_store(&repo.store, &repo.root, SyncOptions::default(), &secrets)
            .await
            .expect_err("rotated credential keyring commit fails");
    assert!(format!("{error:#}").contains("CLOUD_KEYRING_UNAVAILABLE"));
    let marker = secrets.only_document().expect("refresh marker remains");
    assert!(marker.contains("\"state\":\"refresh_in_flight\""));

    let lease_state: (Option<String>, Option<String>) = Connection::open(&repo.database)
        .unwrap()
        .query_row(
            "SELECT credential_refresh_lease_id, credential_refresh_lease_expires_at
             FROM cloud_link_generations WHERE state = 'ACTIVE'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(lease_state, (None, None));
    let logout = cloud::logout_with_secret_store(
        &repo.store,
        &repo.root,
        CloudLogoutOptions::default(),
        &secrets,
    )
    .await
    .expect("logout recovers rotation before revoke");
    assert!(logout.remote_revocation_accepted);
    assert!(logout.local_secret_removed);
    let refreshes = cloud.refresh_bodies();
    assert_eq!(refreshes.len(), 3);
    assert_eq!(refreshes[1], refreshes[2]);
    assert_eq!(
        cloud.revoke_bodies(),
        vec![json!({ "refresh_token": REFRESH_THREE })]
    );
    let deleted: Value = serde_json::from_str(&secrets.last_deleted().unwrap()).unwrap();
    let replay = cloud
        .inner
        .refresh_replays
        .lock()
        .unwrap()
        .values()
        .find(|value| value["refresh_token"] == REFRESH_THREE)
        .cloned()
        .unwrap();
    let issued_at = chrono::DateTime::parse_from_rfc3339(replay["issued_at"].as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        deleted["access_expires_at"],
        json!(
            (issued_at + chrono::Duration::seconds(300))
                .to_rfc3339_opts(SecondsFormat::Micros, true)
        )
    );
    assert_eq!(
        deleted["refresh_expires_at"],
        json!(
            (issued_at + chrono::Duration::seconds(7_776_000))
                .to_rfc3339_opts(SecondsFormat::Micros, true)
        )
    );
    let repeated = cloud::logout_with_secret_store(
        &repo.store,
        &repo.root,
        CloudLogoutOptions::default(),
        &secrets,
    )
    .await
    .expect("repeated logout is locally idempotent");
    assert!(repeated.logged_out);
    assert!(!repeated.remote_revocation_requested);
}

#[tokio::test]
async fn logout_revokes_recovered_rotation_even_when_keyring_is_read_only() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(1);
    let server = spawn_mock(cloud.clone()).await;
    login_fixture(&repo, &server, &secrets).await;
    secrets.expire_active_access_token();
    secrets.fail_active_puts(true);

    let error =
        cloud::sync_with_secret_store(&repo.store, &repo.root, SyncOptions::default(), &secrets)
            .await
            .expect_err("refresh cannot commit to a read-only keyring");
    assert!(format!("{error:#}").contains("CLOUD_KEYRING_UNAVAILABLE"));
    assert!(
        secrets
            .only_document()
            .unwrap()
            .contains("\"state\":\"refresh_in_flight\"")
    );

    let logout = cloud::logout_with_secret_store(
        &repo.store,
        &repo.root,
        CloudLogoutOptions::default(),
        &secrets,
    )
    .await
    .expect("logout can revoke the replayed token without replacing the marker");
    assert!(logout.remote_revocation_accepted);
    assert!(logout.local_secret_removed);
    assert_eq!(
        cloud.revoke_bodies(),
        vec![json!({ "refresh_token": REFRESH_THREE })]
    );
    assert_eq!(secrets.count(), 0);
}

#[tokio::test]
async fn credential_identity_mismatch_fails_before_transmission_and_local_only_logout_is_explicit()
{
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300);
    let server = spawn_mock(cloud.clone()).await;
    let outcome = login_fixture(&repo, &server, &secrets).await;

    let error = cloud::link_with_secret_store(
        &repo.store,
        &repo.root,
        CloudLinkRequest {
            project_id: "prj_wrong".to_string(),
            base_url: server.base_url.clone(),
            origin_id: Some(ORIGIN_ID.to_string()),
            credential_ref: outcome.credential_ref,
            force: true,
        },
        &secrets,
    )
    .expect_err("authoritative project cannot be overridden");
    let message = format!("{error:#}");
    assert!(message.contains("CLOUD_CREDENTIAL_IDENTITY_MISMATCH"));
    assert!(!message.contains(ACCESS_ONE));
    assert!(!message.contains(REFRESH_ONE));

    drop(server);
    let logout = cloud::logout_with_secret_store(
        &repo.store,
        &repo.root,
        CloudLogoutOptions {
            local_only: true,
            timeout_seconds: 5,
        },
        &secrets,
    )
    .await
    .expect("explicit local-only logout works offline");
    assert!(!logout.remote_revocation_requested);
    assert!(logout.local_secret_removed);
    assert!(cloud::config_path(&repo.root).unwrap().exists());
}

#[tokio::test]
async fn login_cannot_orphan_an_existing_keyring_grant_and_rejects_off_origin_prompts() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300);
    let server = spawn_mock(cloud.clone()).await;
    login_fixture(&repo, &server, &secrets).await;
    assert_eq!(secrets.count(), 1);
    let mut replacement = login_request(&server.base_url);
    replacement.force = true;
    let error =
        cloud::login_with_secret_store(&repo.store, &repo.root, replacement, &secrets, |_| Ok(()))
            .await
            .expect_err("second login requires explicit old-grant cleanup");
    assert!(format!("{error:#}").contains("CLOUD_LOGIN_REPLACEMENT_REQUIRES_LOGOUT"));
    assert_eq!(cloud.device_requests(), 1);
    assert_eq!(secrets.count(), 1);

    let other_repo = create_repo();
    let other_secrets = MemorySecrets::default();
    let mut request = login_request(&server.base_url);
    request.client_name = "evil prompt".to_string();
    let error = cloud::login_with_secret_store(
        &other_repo.store,
        &other_repo.root,
        request,
        &other_secrets,
        |_| Ok(()),
    )
    .await
    .expect_err("off-origin verification prompt is refused");
    assert!(format!("{error:#}").contains("must use the configured cloud origin"));
    assert_eq!(other_secrets.count(), 0);
}

#[tokio::test]
async fn unavailable_keyring_fails_clearly_without_plaintext_fallback() {
    let repo = create_repo();
    let cloud = AuthCloud::new(300);
    let server = spawn_mock(cloud.clone()).await;
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompt_count = prompts.clone();
    let error = cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        &UnavailableSecrets,
        move |_| {
            prompt_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .await
    .expect_err("login must not fall back when keyring is unavailable");
    let message = format!("{error:#}");
    assert!(message.contains("CLOUD_KEYRING_UNAVAILABLE"));
    assert!(!message.contains(ACCESS_ONE));
    assert!(!message.contains(REFRESH_ONE));
    assert!(!cloud::config_path(&repo.root).unwrap().exists());
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert!(cloud.revoke_bodies().is_empty());
}

#[tokio::test]
async fn post_token_validation_failure_revokes_and_removes_pending_credentials() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300);
    cloud.invalidate_token_identity();
    let server = spawn_mock(cloud.clone()).await;

    let error = cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        &secrets,
        |_| Ok(()),
    )
    .await
    .expect_err("invalid post-token identity must fail login");
    assert!(format!("{error:#}").contains("connector token identity is invalid"));
    assert_eq!(
        cloud.revoke_bodies(),
        vec![json!({ "refresh_token": REFRESH_ONE })]
    );
    assert_eq!(secrets.count(), 0);
    let status = cloud::status_with_secret_store(&repo.store, &repo.root, &secrets).unwrap();
    assert!(!status.linked);
    assert_eq!(status.credential_state, "not_configured");
    assert_repository_has_no_secret(&repo, REFRESH_ONE);
}

#[tokio::test]
async fn recovery_pointer_write_failure_stops_before_showing_authorization() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300);
    let recovery_path = cloud::config_path(&repo.root)
        .unwrap()
        .parent()
        .unwrap()
        .join("cloud-auth-recovery.json");
    cloud.block_recovery_path(recovery_path);
    let server = spawn_mock(cloud.clone()).await;
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompt_count = prompts.clone();

    let error = cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        &secrets,
        move |_| {
            prompt_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .await
    .expect_err("unwritable recovery target must stop login");
    assert!(format!("{error:#}").contains("recovery pointer must be a regular file"));
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert!(cloud.revoke_bodies().is_empty());
    assert_eq!(secrets.count(), 0);
}

#[tokio::test]
async fn failed_link_and_revoke_retain_a_logout_recovery_path() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300);
    cloud.reject_revoke(true);
    let server = spawn_mock(cloud.clone()).await;
    let connection = Connection::open(&repo.database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER fail_auth_link_insert
             BEFORE INSERT ON cloud_link_generations
             BEGIN SELECT RAISE(ABORT, 'injected link activation failure'); END;",
        )
        .unwrap();

    let error = cloud::login_with_secret_store(
        &repo.store,
        &repo.root,
        login_request(&server.base_url),
        &secrets,
        |_| Ok(()),
    )
    .await
    .expect_err("link and revoke failure must remain recoverable");
    assert!(format!("{error:#}").contains("CLOUD_LOGIN_RECOVERY_REQUIRED"));
    assert_eq!(secrets.count(), 1);
    assert!(!cloud::config_path(&repo.root).unwrap().exists());
    let status = cloud::status_with_secret_store(&repo.store, &repo.root, &secrets).unwrap();
    assert!(!status.linked);
    assert!(status.credential_available);
    assert_eq!(status.credential_state, "login_recovery_required");
    assert_eq!(
        status.credential_error_code.as_deref(),
        Some("CLOUD_LOGIN_RECOVERY_REQUIRED")
    );
    assert_repository_has_no_secret(&repo, REFRESH_ONE);

    connection
        .execute_batch("DROP TRIGGER fail_auth_link_insert;")
        .unwrap();
    cloud.reject_revoke(false);
    let logout = cloud::logout_with_secret_store(
        &repo.store,
        &repo.root,
        CloudLogoutOptions::default(),
        &secrets,
    )
    .await
    .expect("recovery-only logout retries revocation");
    assert!(logout.remote_revocation_accepted);
    assert!(logout.local_secret_removed);
    assert!(!logout.link_preserved);
    assert_eq!(secrets.count(), 0);
    let status = cloud::status_with_secret_store(&repo.store, &repo.root, &secrets).unwrap();
    assert_eq!(status.credential_state, "not_configured");
}

#[tokio::test]
async fn keyring_link_requires_logout_before_unlink() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300);
    let server = spawn_mock(cloud).await;
    login_fixture(&repo, &server, &secrets).await;

    let error = cloud::unlink_with_secret_store(&repo.store, &repo.root, &secrets)
        .expect_err("live keyring grant must block unlink");
    assert!(format!("{error:#}").contains("CLOUD_LOGOUT_REQUIRED"));
    assert!(cloud::config_path(&repo.root).unwrap().exists());
    assert_eq!(secrets.count(), 1);

    cloud::logout_with_secret_store(
        &repo.store,
        &repo.root,
        CloudLogoutOptions::default(),
        &secrets,
    )
    .await
    .expect("remote logout succeeds");
    let unlinked = cloud::unlink_with_secret_store(&repo.store, &repo.root, &secrets)
        .expect("logout then unlink succeeds");
    assert!(unlinked.unlinked);
    assert!(!cloud::config_path(&repo.root).unwrap().exists());
}

#[tokio::test]
async fn local_only_logout_can_delete_a_corrupt_keyring_document_before_unlink() {
    let repo = create_repo();
    let secrets = MemorySecrets::default();
    let cloud = AuthCloud::new(300);
    let server = spawn_mock(cloud).await;
    let login = login_fixture(&repo, &server, &secrets).await;
    let locator = login
        .credential_ref
        .strip_prefix("keyring:")
        .expect("keyring reference");
    secrets.put(locator, "{corrupt-keyring-document").unwrap();

    let logout = cloud::logout_with_secret_store(
        &repo.store,
        &repo.root,
        CloudLogoutOptions {
            local_only: true,
            timeout_seconds: 5,
        },
        &secrets,
    )
    .await
    .expect("explicit local-only cleanup does not decode the secret");
    assert!(logout.local_secret_removed);
    assert!(!logout.remote_revocation_requested);
    assert_eq!(secrets.count(), 0);

    let unlinked = cloud::unlink_with_secret_store(&repo.store, &repo.root, &secrets)
        .expect("unlink proceeds only after corrupt keyring entry is removed");
    assert!(unlinked.unlinked);
}
