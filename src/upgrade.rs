//! Upgrading Foremerge: the opt-in version check in `doctor`, and
//! `foremerge upgrade`.
//!
//! Both need the network, and Foremerge's default local workflow makes no
//! network request, so neither runs unless someone asks for it: `doctor`
//! checks only with `--check-updates` or [`CHECK_UPDATES_ENV`], and `upgrade` is
//! a command of its own. Neither opens a ledger. The version check's answer is
//! cached for a day in the user's cache directory, never in a ledger.
//!
//! `upgrade` replaces a binary itself only where it can do so safely: one
//! unpacked from a release archive, by hand or by `install.sh`, on macOS or
//! Linux. It downloads that platform's archive and the `.sha256` file published
//! beside it, refuses a mismatch before writing anything, then unpacks the new
//! binary beside the old one and renames it over it, so each path always holds
//! one complete binary or the other. `foremerge` and `fmg` are two renames: if
//! the second fails, the first has already been replaced, and the error says
//! which. Every other installation gets the command
//! that upgrades it instead: replacing a `cargo install` or npm binary behind
//! its tool's back would leave that tool's own record of the install wrong.

use crate::cloud::host_is_loopback;
use crate::integrations::{self, Client, Installation};
use crate::ledger::{self, HolderCheck};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Points the version check and `upgrade` at a mirror, or at a test server,
/// instead of GitHub. `{url}/latest` must answer with the JSON GitHub's
/// latest-release endpoint returns (only `tag_name` is read), and
/// `{url}/download/{tag}/{file}` must serve each release archive and its
/// `.sha256` file. `https` and `file` URLs are accepted, and `http` for a server
/// on this machine: the checksum comes from the same place as the archive, so
/// over plain HTTP neither vouches for the other. A URL that carries
/// credentials is refused, because reports, errors and the cache show it.
pub const RELEASES_URL_ENV: &str = "FOREMERGE_RELEASES_URL";

/// Set to `1` or `true` to make `doctor` check for a newer release, as
/// `--check-updates` does, for scripts that cannot add the flag.
pub const CHECK_UPDATES_ENV: &str = "FOREMERGE_CHECK_UPDATES";

const LATEST_RELEASE_API: &str = "https://api.github.com/repos/naw103/foremerge/releases/latest";
const RELEASE_DOWNLOADS: &str = "https://github.com/naw103/foremerge/releases/download";
const RELEASES_PAGE: &str = "https://github.com/naw103/foremerge/releases";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a version check's answer is reused before asking again.
const CACHE_TTL_SECONDS: u64 = 24 * 60 * 60;
/// `doctor` is a diagnostic, so its check gives up quickly.
const DOCTOR_TIMEOUT: Duration = Duration::from_secs(5);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(unix)]
const UNPACK_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_METADATA_BYTES: usize = 1024 * 1024;
/// A release archive is around 10 MB; anything near this is not one.
const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;
const ACCEPT_JSON: &str = "application/vnd.github+json, application/json;q=0.9";
const ACCEPT_ANY: &str = "*/*";

/// The names a release archive carries the program under: `foremerge`, and
/// `fmg`, the same program under a short name.
const BINARY_NAMES: [&str; 2] = ["foremerge", "fmg"];

/// Carried by every Foremerge program from 1.0 on, so `upgrade` can tell
/// Foremerge's own `fmg` from an unrelated program of that name by reading it,
/// without running it. A static, and read through `black_box`, so the compiler
/// keeps the bytes together in the program.
static PROGRAM_MARKER: [u8; 64] =
    *b"foremerge-program-marker:5f0f7d1c-8c0b-4a53-9a35-0c6b1f6de1a4:v1";

/// A release version: `MAJOR.MINOR.PATCH`, optionally with a pre-release
/// suffix such as `-rc.1`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    core: [u64; 3],
    pre: Vec<String>,
}

impl Version {
    /// Parses `0.7.1`, `v0.7.1` or `0.8.0-rc.1` and refuses anything else,
    /// build metadata included. A tag goes into a download URL, so only digits,
    /// letters, dots and hyphens may reach one.
    fn parse(text: &str) -> Option<Self> {
        let text = text.strip_prefix('v').unwrap_or(text);
        if text.is_empty() || text.len() > 64 {
            return None;
        }
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut numbers = [0_u64; 3];
        let mut parts = core.split('.');
        for slot in &mut numbers {
            let part = parts.next()?;
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            *slot = part.parse().ok()?;
        }
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre {
            None => Vec::new(),
            Some(pre) => {
                let identifiers: Vec<String> = pre.split('.').map(str::to_string).collect();
                let valid = identifiers.iter().all(|identifier| {
                    !identifier.is_empty()
                        && identifier
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                });
                if !valid {
                    return None;
                }
                identifiers
            }
        };
        Some(Self { core: numbers, pre })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.core;
        write!(formatter, "{major}.{minor}.{patch}")?;
        if !self.pre.is_empty() {
            write!(formatter, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // A pre-release comes before the release it leads up to.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => compare_pre_release(&self.pre, &other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Semantic Versioning's pre-release order: numeric identifiers numerically
/// and below alphanumeric ones, and a shorter list first when one is a prefix
/// of the other.
fn compare_pre_release(left: &[String], right: &[String]) -> Ordering {
    for (left, right) in left.iter().zip(right) {
        let ordering = match (left.parse::<u64>(), right.parse::<u64>()) {
            (Ok(left), Ok(right)) => left.cmp(&right),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => left.cmp(right),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

fn current_version() -> Version {
    Version::parse(CURRENT_VERSION).expect("the crate version is a release version")
}

/// Where release metadata and archives come from: GitHub, or the mirror named
/// by [`RELEASES_URL_ENV`].
#[derive(Debug, Clone)]
struct ReleaseSource {
    latest: String,
    downloads: String,
}

impl ReleaseSource {
    fn from_env() -> Result<Self> {
        let Some(value) = std::env::var_os(RELEASES_URL_ENV) else {
            return Ok(Self::github());
        };
        let value = value
            .to_str()
            .ok_or_else(|| anyhow!("INVALID_INPUT: {RELEASES_URL_ENV} is not valid UTF-8"))?;
        let base = value.trim().trim_end_matches('/');
        if base.is_empty() {
            return Ok(Self::github());
        }
        // None of these errors repeat the value: it may hold a password.
        let url = reqwest::Url::parse(base)
            .map_err(|error| anyhow!("INVALID_INPUT: {RELEASES_URL_ENV} is not a URL: {error}"))?;
        if !url.username().is_empty() || url.password().is_some() {
            bail!(
                "INVALID_INPUT: {RELEASES_URL_ENV} holds a user name or password, which reports and errors would show. Use a mirror that needs none, or a file URL"
            );
        }
        if url.query().is_some() || url.fragment().is_some() {
            bail!(
                "INVALID_INPUT: {RELEASES_URL_ENV} must be a plain base URL, without a query or a fragment"
            );
        }
        match url.scheme() {
            "https" | "file" => {}
            "http" if host_is_loopback(&url) => {}
            "http" => bail!(
                "INVALID_INPUT: {RELEASES_URL_ENV} may use http only for a server on this machine. Over plain HTTP, the checksum cannot vouch for the archive; use https"
            ),
            _ => bail!("INVALID_INPUT: {RELEASES_URL_ENV} must be an https or file URL"),
        }
        Ok(Self {
            latest: format!("{base}/latest"),
            downloads: format!("{base}/download"),
        })
    }

    fn github() -> Self {
        Self {
            latest: LATEST_RELEASE_API.to_string(),
            downloads: RELEASE_DOWNLOADS.to_string(),
        }
    }

    fn asset(&self, tag: &str, file: &str) -> String {
        format!("{}/{tag}/{file}", self.downloads)
    }
}

/// Reads `url`, up to `limit` bytes. `file` URLs are read from disk, for
/// mirrors on a shared filesystem and for tests.
async fn fetch(url: &str, timeout: Duration, limit: usize, accept: &str) -> Result<Vec<u8>> {
    let parsed = reqwest::Url::parse(url).with_context(|| format!("parse {url}"))?;
    if parsed.scheme() == "file" {
        let path = parsed
            .to_file_path()
            .map_err(|()| anyhow!("{url} does not name a local file"))?;
        let length = fs::metadata(&path)
            .with_context(|| format!("read {}", path.display()))?
            .len();
        if length > limit as u64 {
            bail!("{} is larger than {limit} bytes", path.display());
        }
        return fs::read(&path).with_context(|| format!("read {}", path.display()));
    }
    // Follow redirects, as GitHub's downloads need, but never from HTTPS to
    // anything less, nor over plain HTTP to another machine: the checksum
    // comes from the same place as the archive, so the transport is what keeps
    // the pair honest.
    let redirects = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else if attempt.url().scheme() != "https"
            && (!host_is_loopback(attempt.url())
                || attempt
                    .previous()
                    .iter()
                    .any(|previous| previous.scheme() == "https"))
        {
            attempt.error("refused a redirect to a URL that is not HTTPS")
        } else {
            attempt.follow()
        }
    });
    let client = reqwest::Client::builder()
        .user_agent(concat!("foremerge/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .redirect(redirects)
        .build()
        .context("build the HTTP client")?;
    let mut response = client
        .get(parsed)
        .header(reqwest::header::ACCEPT, accept)
        .send()
        .await
        // Named by the URL asked for. A redirect's target can be a signed one,
        // which is a credential of its own.
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("request {url}"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("{url} answered HTTP {status}");
    }
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("{url} is larger than {limit} bytes");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("read {url}"))?
    {
        if body.len() + chunk.len() > limit {
            bail!("{url} is larger than {limit} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The latest release's tag, such as `v0.7.1`, checked to be a version.
async fn fetch_latest_tag(source: &ReleaseSource, timeout: Duration) -> Result<String> {
    let body = fetch(&source.latest, timeout, MAX_METADATA_BYTES, ACCEPT_JSON).await?;
    let value: Value = serde_json::from_slice(&body)
        .with_context(|| format!("{} did not answer with JSON", source.latest))?;
    let tag = value
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("{} names no tag_name", source.latest))?;
    if Version::parse(tag).is_none() {
        bail!(
            "{} names a tag that is not a version: {tag:?}",
            source.latest
        );
    }
    Ok(tag.to_string())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// A version check's answer as cached on disk, keyed by where it came from so
/// a mirror's answer is never mistaken for GitHub's.
#[derive(Debug, Serialize, Deserialize)]
struct CachedRelease {
    source: String,
    checked_at: u64,
    tag: String,
}

fn absolute_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// The per-user cache directory for this platform: `~/Library/Caches` on
/// macOS, `$XDG_CACHE_HOME` or `~/.cache` elsewhere on Unix, and
/// `%LOCALAPPDATA%` on Windows.
fn user_cache_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        absolute_env("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        absolute_env("HOME").map(|home| home.join("Library").join("Caches"))
    } else {
        absolute_env("XDG_CACHE_HOME")
            .or_else(|| absolute_env("HOME").map(|home| home.join(".cache")))
    }
}

/// Where the version check keeps its answer: `foremerge/latest-release.json`
/// in the user's cache directory.
pub fn cache_file() -> Option<PathBuf> {
    user_cache_dir().map(|dir| dir.join("foremerge").join("latest-release.json"))
}

fn read_cached(source: &str, now: u64) -> Option<CachedRelease> {
    let entry: CachedRelease = serde_json::from_slice(&fs::read(cache_file()?).ok()?).ok()?;
    // A timestamp from the future means a clock moved; ask again rather than
    // trust an answer of unknown age.
    let fresh = entry.checked_at <= now.saturating_add(300)
        && now.saturating_sub(entry.checked_at) < CACHE_TTL_SECONDS;
    (entry.source == source && fresh && Version::parse(&entry.tag).is_some()).then_some(entry)
}

/// Records an answer for a day. A cache that cannot be written only means the
/// next check asks again, so failures are ignored.
fn write_cached(source: &str, tag: &str, now: u64) {
    let Some(path) = cache_file() else {
        return;
    };
    let entry = CachedRelease {
        source: source.to_string(),
        checked_at: now,
        tag: tag.to_string(),
    };
    let _ = (|| -> Result<()> {
        let directory = path.parent().context("cache directory")?;
        fs::create_dir_all(directory)?;
        let temp = directory.join(format!(
            ".latest-release-{}.tmp",
            uuid::Uuid::new_v4().simple()
        ));
        fs::write(&temp, serde_json::to_vec(&entry)?)?;
        if let Err(error) = fs::rename(&temp, &path) {
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
        Ok(())
    })();
}

/// What `doctor --check-updates` found out about newer releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionCheck {
    /// This build's version.
    pub current: String,
    /// The latest published release, when the check got an answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    /// Whether `latest` is newer than `current`. Absent when the check failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_available: Option<bool>,
    /// When the answer was fetched, as RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    /// Whether the answer came from the day-long cache instead of the network.
    pub cached: bool,
    /// The URL asked for the latest release.
    pub source: String,
    /// Why the check failed. Doctor reports everything else regardless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What to run when a newer release exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

impl VersionCheck {
    fn answered(source: &str, tag: &str, checked_at: u64, cached: bool) -> Self {
        let latest = Version::parse(tag).expect("cached and fetched tags are validated");
        let newer = latest > current_version();
        Self {
            current: CURRENT_VERSION.to_string(),
            latest: Some(latest.to_string()),
            update_available: Some(newer),
            checked_at: i64::try_from(checked_at)
                .ok()
                .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
                .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            cached,
            source: source.to_string(),
            error: None,
            next_step: newer.then(|| {
                "Run `foremerge upgrade --check` to see how to upgrade this installation, then `foremerge upgrade`".to_string()
            }),
        }
    }

    fn failed(source: String, error: &anyhow::Error) -> Self {
        Self {
            current: CURRENT_VERSION.to_string(),
            latest: None,
            update_available: None,
            checked_at: None,
            cached: false,
            source,
            error: Some(one_line(&format!("{error:#}"))),
            next_step: None,
        }
    }

    /// The one line `doctor` prints about the check.
    pub fn summary(&self) -> String {
        if let Some(error) = &self.error {
            return format!("could not check for a newer Foremerge release, carrying on: {error}");
        }
        let latest = self.latest.as_deref().unwrap_or("unknown");
        match self.update_available {
            Some(true) => format!(
                "Foremerge {latest} is available; this is {}. Run `foremerge upgrade --check` to see how to upgrade this installation.",
                self.current
            ),
            _ if latest == self.current => {
                format!("Foremerge {} is the latest release.", self.current)
            }
            _ => format!(
                "this build ({}) is newer than the latest release ({latest}).",
                self.current
            ),
        }
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Asks for the latest release, using a cached answer under a day old. Never
/// fails: a failure is reported in the result, and the caller carries on.
pub async fn check_for_update() -> VersionCheck {
    let source = match ReleaseSource::from_env() {
        Ok(source) => source,
        Err(error) => return VersionCheck::failed(String::new(), &error),
    };
    let now = unix_now();
    if let Some(cached) = read_cached(&source.latest, now) {
        return VersionCheck::answered(&source.latest, &cached.tag, cached.checked_at, true);
    }
    match fetch_latest_tag(&source, DOCTOR_TIMEOUT).await {
        Ok(tag) => {
            write_cached(&source.latest, &tag, now);
            VersionCheck::answered(&source.latest, &tag, now, false)
        }
        Err(error) => VersionCheck::failed(source.latest, &error),
    }
}

/// How the running binary was installed, which decides what `upgrade` may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMethod {
    /// A release archive, unpacked by hand or by `install.sh`.
    ReleaseArchive,
    /// `cargo install`.
    Cargo,
    /// `cargo binstall`, which keeps its own record beside cargo's.
    CargoBinstall,
    /// The npm package's platform binary.
    Npm,
    /// A binary in a Cargo build directory, such as `target/debug`.
    DevelopmentBuild,
    /// A package manager's binary, or one renamed so it is not recognizable.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Detected {
    method: InstallMethod,
    /// How it was installed, as a phrase completing "Foremerge 0.7.0 at PATH, ...".
    installed_by: String,
    /// The command that upgrades it, where its own tool should.
    command: Option<String>,
    /// Whether upgrading that way puts the binary at a different path, so
    /// client entries pinned to this one need `foremerge setup` again.
    moves_binary: bool,
}

impl Detected {
    fn new(method: InstallMethod, installed_by: impl Into<String>) -> Self {
        Self {
            method,
            installed_by: installed_by.into(),
            command: None,
            moves_binary: false,
        }
    }

    fn with_command(mut self, command: impl Into<String>) -> Self {
        self.command = Some(command.into());
        self
    }
}

fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn is_release_binary_name(name: &str) -> bool {
    BINARY_NAMES.iter().any(|candidate| {
        let expected = exe_name(candidate);
        if cfg!(windows) {
            name.eq_ignore_ascii_case(&expected)
        } else {
            name == expected
        }
    })
}

fn component_is(component: Component<'_>, name: &str) -> bool {
    matches!(component, Component::Normal(value) if value == name)
}

/// The Cargo home `cargo install` writes to: `$CARGO_HOME`, or `.cargo` in the
/// home directory.
fn cargo_home() -> Option<PathBuf> {
    absolute_env("CARGO_HOME").or_else(|| {
        absolute_env("HOME")
            .or_else(|| absolute_env("USERPROFILE"))
            .map(|home| home.join(".cargo"))
    })
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn same_file(left: &Path, right: &Path) -> bool {
    canonical(left) == canonical(right)
}

/// Decides how `binary`, a canonical path, was installed. Reads only the path
/// itself and the install records Cargo keeps; runs nothing.
fn detect(binary: &Path, cargo_home: Option<&Path>) -> Detected {
    if is_build_output(binary) {
        return Detected::new(
            InstallMethod::DevelopmentBuild,
            "a development build in a Cargo build directory",
        );
    }
    if let Some(detected) = npm_install(binary) {
        return detected;
    }
    if let Some(detected) = cargo_install(binary, cargo_home) {
        return detected;
    }
    let recognizable = binary
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_release_binary_name);
    if !recognizable || package_managed(binary) {
        return Detected::new(
            InstallMethod::Other,
            "installed by a package manager, or under a name a release does not use",
        );
    }
    Detected::new(
        InstallMethod::ReleaseArchive,
        "installed from a release archive or by install.sh",
    )
}

/// A binary under a `target` directory, or in a directory with Cargo's build
/// layout (a custom `CARGO_TARGET_DIR` need not be called `target`).
fn is_build_output(binary: &Path) -> bool {
    let Some(directory) = binary.parent() else {
        return false;
    };
    let under_target = directory
        .components()
        .any(|component| component_is(component, "target"));
    let cargo_layout = [Some(directory), directory.parent()]
        .into_iter()
        .flatten()
        .any(|candidate| {
            candidate.join(".fingerprint").is_dir() && candidate.join("deps").is_dir()
        });
    under_target || cargo_layout
}

/// The npm package's platform binary, `node_modules/foremerge-<platform>/bin/<name>`.
fn npm_install(binary: &Path) -> Option<Detected> {
    let platform_package = binary.parent()?.parent()?;
    let in_npm_layout = binary
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "bin")
        && platform_package
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("foremerge-"))
        && platform_package
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "node_modules");
    if !in_npm_layout {
        return None;
    }
    if binary
        .components()
        .any(|component| component_is(component, "_npx"))
    {
        let mut detected = Detected::new(InstallMethod::Npm, "run by npx from its package cache")
            .with_command("npx foremerge@latest setup all");
        // npx unpacks each version into its own cache directory.
        detected.moves_binary = true;
        return Some(detected);
    }
    // The directory that holds the outermost node_modules: a project, which
    // has a package.json, or npm's global prefix, which does not.
    let root = binary
        .ancestors()
        .filter(|ancestor| {
            ancestor
                .file_name()
                .is_some_and(|name| name == "node_modules")
        })
        .last()?
        .parent()?;
    if root.join("package.json").is_file() {
        Some(
            Detected::new(
                InstallMethod::Npm,
                format!("installed by npm in the project at {}", root.display()),
            )
            .with_command(format!(
                "npm install --prefix {} foremerge@latest",
                shell_quote(&root.to_string_lossy())
            )),
        )
    } else {
        Some(
            Detected::new(InstallMethod::Npm, "installed globally by npm")
                .with_command("npm install -g foremerge@latest"),
        )
    }
}

/// A `cargo install` binary: in the `bin` directory of an install root, with
/// Cargo's own record of a `foremerge` install beside it. The root is the
/// Cargo home unless `--root`, `CARGO_INSTALL_ROOT` or Cargo's configuration
/// named another, which the command then has to name too. A binary copied
/// there by hand has no record, and is treated as the archive it came from.
fn cargo_install(binary: &Path, cargo_home: Option<&Path>) -> Option<Detected> {
    let directory = binary.parent()?;
    if directory.file_name()? != "bin" {
        return None;
    }
    let root = directory.parent()?;
    let source = [".crates2.json", ".crates.toml"].iter().find_map(|name| {
        fs::read_to_string(root.join(name))
            .ok()
            .and_then(|text| installed_source(&text))
    })?;
    let root_option = if cargo_home.is_some_and(|home| same_file(root, home)) {
        String::new()
    } else {
        format!(" --root {}", shell_quote(&root.to_string_lossy()))
    };
    let binstall = fs::read_to_string(root.join("binstall").join("crates-v1.json"))
        .is_ok_and(|text| text.contains("\"foremerge\""));
    if binstall {
        return Some(
            Detected::new(InstallMethod::CargoBinstall, "installed by cargo binstall")
                .with_command(format!("cargo binstall{root_option} foremerge")),
        );
    }
    let (installed_by, command) = cargo_command(&source);
    let command = command.replacen(
        "cargo install --locked",
        &format!("cargo install --locked{root_option}"),
        1,
    );
    Some(Detected::new(InstallMethod::Cargo, installed_by).with_command(command))
}

/// The source Cargo recorded for its `foremerge` install. Both of Cargo's
/// records key an install as `"foremerge 0.7.0 (SOURCE)"`.
fn installed_source(text: &str) -> Option<String> {
    let pattern = regex::Regex::new(r#""foremerge [0-9][^ "]* \(([^)"]+)\)""#).ok()?;
    pattern
        .captures(text)
        .map(|captures| captures[1].to_string())
}

/// How to describe a Cargo install from `source`, and the command that
/// upgrades it from the same place.
fn cargo_command(source: &str) -> (String, String) {
    if let Some(rest) = source.strip_prefix("git+") {
        let url = rest.split_once('#').map_or(rest, |(url, _)| url);
        let (url, query) = url.split_once('?').unwrap_or((url, ""));
        let mut command = format!("cargo install --locked --git {}", shell_quote(url));
        if let Some(branch) = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("branch="))
        {
            let _ = write!(command, " --branch {}", shell_quote(branch));
        }
        command.push_str(" foremerge");
        (format!("installed by cargo install from {url}"), command)
    } else if let Some(rest) = source.strip_prefix("path+") {
        let path = reqwest::Url::parse(rest)
            .ok()
            .and_then(|url| url.to_file_path().ok())
            .map_or_else(|| rest.to_string(), |path| path.display().to_string());
        (
            format!(
                "installed by cargo install from the checkout at {path}; update that checkout first"
            ),
            format!("cargo install --locked --path {}", shell_quote(&path)),
        )
    } else {
        (
            "installed by cargo install from crates.io".to_string(),
            "cargo install --locked foremerge".to_string(),
        )
    }
}

/// Paths a system package manager owns. `upgrade` leaves those to it.
fn package_managed(binary: &Path) -> bool {
    const SYSTEM_PREFIXES: [&str; 9] = [
        "/nix/",
        "/usr/bin/",
        "/usr/sbin/",
        "/bin/",
        "/sbin/",
        "/usr/lib/",
        "/usr/libexec/",
        "/snap/",
        "/home/linuxbrew/",
    ];
    let text = binary.to_string_lossy();
    SYSTEM_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix))
        || binary.components().any(|component| {
            let name = component.as_os_str().to_string_lossy().to_ascii_lowercase();
            name == "cellar" || name == "scoop" || name == "chocolatey"
        })
}

/// Quotes `value` for a POSIX shell, or for PowerShell on Windows, when it
/// holds anything beyond plain path characters.
fn shell_quote(value: &str) -> String {
    let plain = !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || "/._-~:=@+,\\".contains(character)
        });
    if plain {
        value.to_string()
    } else if cfg!(windows) {
        format!("\"{}\"", value.replace('"', "`\""))
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

/// The release target this build runs as, which names its release archive.
fn release_target() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64-apple-darwin")
    } else if cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    )) {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(all(
        target_os = "linux",
        target_arch = "aarch64",
        target_env = "gnu"
    )) {
        Some("aarch64-unknown-linux-gnu")
    } else if cfg!(all(
        target_os = "windows",
        target_arch = "x86_64",
        target_env = "msvc"
    )) {
        Some("x86_64-pc-windows-msvc")
    } else {
        None
    }
}

/// What `upgrade` did, or would do with `--check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeAction {
    /// This build is the latest release, or newer.
    UpToDate,
    /// `--check`: the binary would be replaced from the release archive.
    WouldReplace,
    /// The binary was replaced from the release archive.
    Replaced,
    /// Another tool owns the install; `command` upgrades it.
    RunCommand,
    /// Windows: download and replace by hand, following `next_steps`.
    DownloadManually,
    /// A development build, which `upgrade` never replaces.
    Refused,
}

/// How one agent client relates to the upgrade: what it launches, and what
/// it needs before it runs the new release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientLaunch {
    pub client: String,
    /// The command the client's Foremerge MCP entry launches.
    pub launches: String,
    /// Whether that is the binary this upgrade concerns.
    pub launches_this_binary: bool,
    /// Whether `foremerge setup` must run again before the client can start
    /// the upgraded binary, because the path its entry pins goes stale.
    pub setup_needed: bool,
    pub advice: String,
}

/// A process that had the repository's ledger open when `upgrade` ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerHolder {
    pub pid: u32,
    /// The process's command line, where the platform reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// The result of `foremerge upgrade`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpgradeReport {
    pub current_version: String,
    /// The latest published release. Absent when it refused before asking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    pub update_available: bool,
    /// The running binary, with symbolic links resolved.
    pub binary: String,
    pub install_method: InstallMethod,
    pub installed_by: String,
    pub action: UpgradeAction,
    /// True for `--check`, which replaces nothing. It asks for the latest
    /// release as `upgrade` does, and remembers the answer in the user cache.
    pub dry_run: bool,
    /// The command that upgrades an install another tool owns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum_url: Option<String>,
    /// The verified SHA-256 of the archive that was installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// The files replaced, or that would be.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Files beside the binary under Foremerge's other name that do not say
    /// they are Foremerge, and so are left as they are.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_alone: Vec<String>,
    /// Agent clients configured in the repository it ran in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clients: Vec<ClientLaunch>,
    /// The ledger of the repository it ran in, when one exists there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger: Option<String>,
    /// Processes that had that ledger open, checked before anything was
    /// replaced. A pid does not show what a process runs: it may be an old
    /// Foremerge session, or another program such as a database viewer.
    /// `upgrade` warns about them and does not refuse.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ledger_holders: Vec<LedgerHolder>,
    pub next_steps: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// What `foremerge upgrade` was asked to do.
#[derive(Debug, Clone)]
pub struct UpgradeRequest {
    /// The running binary.
    pub binary: PathBuf,
    /// The repository whose client configuration to inspect.
    pub root: PathBuf,
    /// The directory it was run in, where a client would look for nearer
    /// configuration than the repository's root.
    pub start: PathBuf,
    /// The clients to inspect there.
    pub clients: Vec<Client>,
    /// That repository's ledger, checked for processes holding it open.
    /// `upgrade` never opens it.
    pub database: PathBuf,
    /// `--check`: report, replace nothing.
    pub dry_run: bool,
}

/// Runs `foremerge upgrade`.
pub async fn upgrade(request: UpgradeRequest) -> Result<UpgradeReport> {
    let binary = canonical(&request.binary);
    let detected = detect(&binary, cargo_home().as_deref());
    let mut report = UpgradeReport {
        current_version: CURRENT_VERSION.to_string(),
        latest_version: None,
        update_available: false,
        binary: binary.display().to_string(),
        install_method: detected.method,
        installed_by: detected.installed_by.clone(),
        action: UpgradeAction::UpToDate,
        dry_run: request.dry_run,
        command: None,
        archive_url: None,
        checksum_url: None,
        sha256: None,
        files: Vec::new(),
        left_alone: Vec::new(),
        clients: Vec::new(),
        ledger: None,
        ledger_holders: Vec::new(),
        next_steps: Vec::new(),
        warnings: Vec::new(),
    };
    if detected.method == InstallMethod::DevelopmentBuild {
        let reason = format!(
            "{} is a development build in a Cargo build directory, and `foremerge upgrade` never replaces one. Rebuild it from source, or install a release with install.sh, cargo install or npm.",
            binary.display()
        );
        if !request.dry_run {
            bail!("REFUSED: {reason}");
        }
        report.action = UpgradeAction::Refused;
        report.next_steps.push(reason);
        return Ok(report);
    }

    let source = ReleaseSource::from_env()?;
    let tag = fetch_latest_tag(&source, LOOKUP_TIMEOUT)
        .await
        .map_err(|error| {
            anyhow!(
                "UPDATE_CHECK_FAILED: could not learn the latest release from {}: {}; nothing was changed",
                source.latest,
                one_line(&format!("{error:#}"))
            )
        })?;
    write_cached(&source.latest, &tag, unix_now());
    let latest = Version::parse(&tag).expect("fetch_latest_tag validates the tag");
    let current = current_version();
    report.latest_version = Some(latest.to_string());
    if latest <= current {
        report.next_steps.push(if latest == current {
            format!("Nothing to do: {CURRENT_VERSION} is the latest release.")
        } else {
            format!(
                "Nothing to do: this build ({CURRENT_VERSION}) is newer than the latest release ({latest})."
            )
        });
        return Ok(report);
    }
    report.update_available = true;

    let ReleaseFiles { files, left_alone } = release_files(&binary);
    let installations = integrations::installations(&binary);
    report.clients = client_launches(
        &request.root,
        &request.start,
        &request.clients,
        &binary,
        &files,
        &installations,
        detected.moves_binary,
    );
    report.warnings = other_installations(&installations, &files);
    // Before anything is replaced, and with no connection of this process's
    // own to the ledger, so the check cannot see `upgrade` itself.
    check_ledger(&mut report, &request.database);

    match (detected.method, release_target()) {
        (InstallMethod::ReleaseArchive, Some(target)) if cfg!(windows) => {
            let archive = format!("foremerge-{tag}-{target}.zip");
            let archive_url = source.asset(&tag, &archive);
            let checksum_url = format!("{archive_url}.sha256");
            let directory = binary.parent().unwrap_or(&binary);
            report.action = UpgradeAction::DownloadManually;
            report.next_steps =
                windows_steps(&archive, &archive_url, &checksum_url, directory, &files);
            report_left_alone(&mut report, &left_alone);
            report.archive_url = Some(archive_url);
            report.checksum_url = Some(checksum_url);
        }
        (InstallMethod::ReleaseArchive, Some(target)) => {
            let archive = format!("foremerge-{tag}-{target}.tar.gz");
            let archive_url = source.asset(&tag, &archive);
            let checksum_url = format!("{archive_url}.sha256");
            report.files = files
                .iter()
                .map(|file| file.display().to_string())
                .collect();
            report_left_alone(&mut report, &left_alone);
            if request.dry_run {
                report.action = UpgradeAction::WouldReplace;
            } else {
                let archive_bytes = fetch(
                    &archive_url,
                    DOWNLOAD_TIMEOUT,
                    MAX_ARCHIVE_BYTES,
                    ACCEPT_ANY,
                )
                .await
                .map_err(|error| {
                    anyhow!(
                        "UPGRADE_FAILED: could not download {archive_url}: {}; nothing was changed",
                        one_line(&format!("{error:#}"))
                    )
                })?;
                let checksum = fetch(
                    &checksum_url,
                    LOOKUP_TIMEOUT,
                    MAX_METADATA_BYTES,
                    ACCEPT_ANY,
                )
                .await
                .map_err(|error| {
                    anyhow!(
                        "UPGRADE_FAILED: could not download {checksum_url}: {}; nothing was changed",
                        one_line(&format!("{error:#}"))
                    )
                })?;
                let expected = published_checksum(&String::from_utf8_lossy(&checksum), &archive)?;
                let actual = format!("{:x}", Sha256::digest(&archive_bytes));
                if actual != expected {
                    bail!(
                        "CHECKSUM_MISMATCH: {archive} has SHA-256 {actual}, but {checksum_url} publishes {expected}. The download is not the published release, so nothing was changed"
                    );
                }
                replace_in_place(&files, &archive_bytes, &archive, &latest.to_string())?;
                report.action = UpgradeAction::Replaced;
                report.sha256 = Some(actual);
            }
            report.archive_url = Some(archive_url);
            report.checksum_url = Some(checksum_url);
        }
        (InstallMethod::ReleaseArchive, None) => {
            report.action = UpgradeAction::RunCommand;
            report.installed_by = format!(
                "{}; no release archive is published for this platform",
                report.installed_by
            );
            report.command = Some("cargo install --locked foremerge".to_string());
        }
        _ => {
            report.action = UpgradeAction::RunCommand;
            report.command.clone_from(&detected.command);
        }
    }
    report
        .next_steps
        .extend(next_steps(&report, &request.root, &latest));
    Ok(report)
}

/// What an archive upgrade does with the files beside the running binary.
struct ReleaseFiles {
    /// The running binary, and its twin under the other name.
    files: Vec<PathBuf>,
    /// A file under the other name that is not known to be the twin.
    left_alone: Vec<PathBuf>,
}

/// The files an archive upgrade replaces: the running binary, and its twin
/// under the other name when that is a regular file beside it, as install.sh
/// and the archives leave them, and carries Foremerge's own marker. `fmg` is a
/// short name another program may have. A twin that is a symbolic link is
/// neither replaced nor reported.
fn release_files(binary: &Path) -> ReleaseFiles {
    let mut found = ReleaseFiles {
        files: vec![binary.to_path_buf()],
        left_alone: Vec::new(),
    };
    let (Some(directory), Some(name)) = (
        binary.parent(),
        binary.file_name().and_then(|name| name.to_str()),
    ) else {
        return found;
    };
    for other in BINARY_NAMES.map(exe_name) {
        if other == name {
            continue;
        }
        let twin = directory.join(&other);
        if !fs::symlink_metadata(&twin).is_ok_and(|metadata| metadata.is_file()) {
            continue;
        }
        if is_foremerge_program(&twin) {
            found.files.push(twin);
        } else {
            found.left_alone.push(twin);
        }
    }
    found
}

/// Whether the file at `path` carries [`PROGRAM_MARKER`]. It is only read. One
/// that cannot be read, or is too large to be a release binary, is not known
/// to be Foremerge's.
fn is_foremerge_program(path: &Path) -> bool {
    let marker: &[u8] = std::hint::black_box(&PROGRAM_MARKER);
    let readable =
        fs::metadata(path).is_ok_and(|metadata| metadata.len() <= MAX_ARCHIVE_BYTES as u64);
    readable
        && fs::read(path).is_ok_and(|bytes| {
            bytes
                .windows(marker.len())
                .any(|window| window[0] == marker[0] && window == marker)
        })
}

fn report_left_alone(report: &mut UpgradeReport, left_alone: &[PathBuf]) {
    for file in left_alone {
        let file = file.display().to_string();
        report.warnings.push(format!(
            "{file} is left as it is. Nothing in it says it is Foremerge, so it may be another program, or Foremerge from before 1.0. If it is Foremerge's, replace it with the one in the release archive."
        ));
        report.left_alone.push(file);
    }
}

/// Each configured client's entry, compared with the binary being upgraded.
/// Uses the same diagnosis `doctor --client` reports, so the command named is
/// exactly what that client launches; nothing it names is run.
fn client_launches(
    root: &Path,
    start: &Path,
    clients: &[Client],
    binary: &Path,
    files: &[PathBuf],
    installations: &[Installation],
    moves_binary: bool,
) -> Vec<ClientLaunch> {
    integrations::diagnose(root, start, clients, binary, installations)
        .into_iter()
        // Copilot CLI also reads the `.mcp.json` that Claude Code uses, so an
        // entry there does not show that anyone here uses Copilot.
        .filter(|diagnostic| {
            diagnostic.client != Client::Copilot.name()
                || diagnostic.skill_installed
                || diagnostic
                    .mcp_path
                    .as_deref()
                    .is_some_and(|path| Path::new(path).is_file())
        })
        .filter_map(|diagnostic| {
            let command = diagnostic.mcp_command?;
            Some(launch_advice(
                &diagnostic.client,
                &command,
                binary,
                files,
                moves_binary,
            ))
        })
        .collect()
}

fn launch_advice(
    client: &str,
    command: &str,
    binary: &Path,
    files: &[PathBuf],
    moves_binary: bool,
) -> ClientLaunch {
    let path = Path::new(command);
    let (launches_this_binary, setup_needed, advice) = if !path.is_absolute() {
        (
            false,
            false,
            format!(
                "Restart {client}. Its MCP entry launches `{command}` from the client's own PATH, so check that it finds {}.",
                binary.display()
            ),
        )
    } else if files.iter().any(|file| same_file(path, file)) {
        if moves_binary {
            (
                true,
                true,
                format!(
                    "Run `foremerge setup {client}` with the upgraded binary, then restart {client}. Its MCP entry pins {command}, and upgrading this way puts the new binary somewhere else."
                ),
            )
        } else {
            (
                true,
                false,
                format!(
                    "Restart {client}: its MCP server keeps running the old binary until the client relaunches it. Its entry already launches {command}, so the path needs no new setup."
                ),
            )
        }
    } else if !path.exists() {
        (
            false,
            true,
            format!(
                "Run `foremerge setup {client}` with the upgraded binary, then restart {client}. Its MCP entry launches {command}, which no longer exists."
            ),
        )
    } else {
        (
            false,
            false,
            format!(
                "{client} launches {command}, another installation that this upgrade does not change. To move {client} to {}, run `foremerge setup {client} --force` with it, then restart {client}.",
                binary.display()
            ),
        )
    };
    ClientLaunch {
        client: client.to_string(),
        launches: command.to_string(),
        launches_this_binary,
        setup_needed,
        advice,
    }
}

/// A warning for each other `foremerge` found, which this upgrade leaves as it
/// is. The npm launcher runs this binary, so it is not another one.
fn other_installations(installations: &[Installation], files: &[PathBuf]) -> Vec<String> {
    installations
        .iter()
        .filter(|installation| !installation.this_binary && !installation.npm_launcher)
        .filter(|installation| {
            !files
                .iter()
                .any(|file| same_file(Path::new(&installation.path), file))
        })
        .map(|installation| {
            format!(
                "Another foremerge is installed at {}, and this upgrade does not change it. A shell or a client that launches it keeps the old version; remove it, or upgrade it the way it was installed.",
                installation.path
            )
        })
        .collect()
}

/// Names the processes that have the repository's ledger open. Replacing the
/// binary does not disturb them, and a Foremerge session among them keeps the
/// version it loaded until it restarts. Only this repository's ledger is
/// checked. A platform that cannot list them gets a warning instead.
fn check_ledger(report: &mut UpgradeReport, database: &Path) {
    if ledger::ledger_files(database).is_empty() {
        return;
    }
    report.ledger = Some(database.display().to_string());
    match ledger::holders(database) {
        HolderCheck::Checked(found) => {
            report.ledger_holders = found
                .into_iter()
                .map(|holder| LedgerHolder {
                    pid: holder.pid,
                    command: holder.command,
                })
                .collect();
        }
        HolderCheck::Unavailable(reason) => report.warnings.push(format!(
            "Could not check which processes have the ledger at {} open ({reason}). A Foremerge session keeps the version it loaded until it restarts, so restart every agent client that uses this installation.",
            database.display()
        )),
    }
}

fn describe_holders(holders: &[LedgerHolder]) -> String {
    holders
        .iter()
        .map(|holder| match holder.command.as_deref() {
            Some(command) => format!("pid {} ({command})", holder.pid),
            None => format!("pid {}", holder.pid),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn next_steps(report: &UpgradeReport, root: &Path, latest: &Version) -> Vec<String> {
    let mut steps = Vec::new();
    match (report.action, report.command.as_deref()) {
        (UpgradeAction::RunCommand, Some(command)) => steps.push(format!(
            "Run `{command}`. Foremerge leaves this install to the tool that made it, so that tool's own record of it stays right."
        )),
        (UpgradeAction::RunCommand, None) => steps.push(format!(
            "Upgrade it with the package manager that installed it, or replace it with a release from {RELEASES_PAGE}."
        )),
        _ => {}
    }
    steps.extend(report.clients.iter().map(|client| client.advice.clone()));
    if let (false, Some(database)) = (report.ledger_holders.is_empty(), report.ledger.as_deref()) {
        steps.push(format!(
            "These processes have this repository's ledger at {database} open: {}. Only this repository's ledger was checked, and a pid does not show which Foremerge version a process runs, or whether it is Foremerge at all. A Foremerge session keeps the version it loaded until it restarts, so restart every agent client that uses this installation before you rely on {latest}. If a ledger needs migrating, stop the processes holding it first: `foremerge ledger migrate` refuses while any do.",
            describe_holders(&report.ledger_holders)
        ));
    }
    if report.clients.is_empty() {
        steps.push(format!(
            "No agent client configured in {} launches Foremerge. Restart any client session that runs it elsewhere: it keeps the old binary until it relaunches.",
            root.display()
        ));
    }
    // `all` is Codex, Claude Code and Cursor. Any other client is set up by
    // name, so name the ones configured here.
    let by_name = report
        .clients
        .iter()
        .map(|client| client.client.as_str())
        .filter(|name| !["codex", "claude", "cursor"].contains(name))
        .map(|name| format!(" and `foremerge setup {name}`"))
        .collect::<String>();
    steps.push(format!(
        "Run `foremerge setup all`{by_name} in each repository you coordinate, so its clients get {latest}'s skill, then `foremerge doctor --client <name>` there to confirm. If doctor reports MIGRATION_REQUIRED, follow its next_step."
    ));
    steps
}

/// Windows locks a running executable, so `upgrade` gives the steps instead of
/// replacing one.
fn windows_steps(
    archive: &str,
    archive_url: &str,
    checksum_url: &str,
    directory: &Path,
    files: &[PathBuf],
) -> Vec<String> {
    let names = files
        .iter()
        .filter_map(|file| file.file_name())
        .map(|name| name.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" and ");
    vec![
        "foremerge upgrade does not replace a binary on Windows, where a running .exe cannot be overwritten. These are the steps instead.".to_string(),
        format!("Download {archive_url} and {checksum_url}."),
        format!(
            "In PowerShell, run `(Get-FileHash {archive} -Algorithm SHA256).Hash.ToLower()` and compare it with the digest in {archive}.sha256. Stop if they differ."
        ),
        "Close every agent client session that runs Foremerge.".to_string(),
        format!(
            "Extract {names} from the archive into {}, replacing what is there under the same name.",
            directory.display()
        ),
    ]
}

/// The digest in a release's `.sha256` file, which reads `HEX  ARCHIVE`.
fn published_checksum(text: &str, archive: &str) -> Result<String> {
    let mut tokens = text.split_whitespace();
    let digest = tokens.next().unwrap_or_default().to_ascii_lowercase();
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("UPGRADE_FAILED: {archive}.sha256 holds no SHA-256 digest; nothing was changed");
    }
    if let Some(name) = tokens.next() {
        let name = name.trim_start_matches('*');
        if name != archive {
            bail!(
                "CHECKSUM_MISMATCH: {archive}.sha256 is the checksum of {name}, not {archive}; nothing was changed"
            );
        }
    }
    Ok(digest)
}

/// A directory beside the binaries, so the finished files can be renamed into
/// place on the same filesystem. Removed on drop.
#[cfg(unix)]
struct Staging {
    path: PathBuf,
}

#[cfg(unix)]
impl Staging {
    fn create(directory: &Path) -> Result<Self> {
        let path = directory.join(format!(
            ".foremerge-upgrade-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir(&path).map_err(|error| {
            anyhow!(
                "UPGRADE_FAILED: cannot write to {} ({error}), so the binary there cannot be replaced; nothing was changed. Re-run with permission to write there, or reinstall with install.sh",
                directory.display()
            )
        })?;
        Ok(Self { path })
    }
}

#[cfg(unix)]
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Unpacks the verified archive beside the binaries, checks each new binary
/// reports `version`, then renames each over the old one.
#[cfg(unix)]
fn replace_in_place(
    files: &[PathBuf],
    archive: &[u8],
    archive_name: &str,
    version: &str,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let directory = files[0].parent().context("the binary's directory")?;
    let staging = Staging::create(directory)?;
    let archive_path = staging.path.join(archive_name);
    fs::write(&archive_path, archive)
        .with_context(|| format!("UPGRADE_FAILED: write {}", archive_path.display()))?;
    let unpacked = staging.path.join("unpacked");
    fs::create_dir(&unpacked)?;
    unpack(&archive_path, &unpacked)?;

    let mut staged = Vec::new();
    for target in files {
        let name = target.file_name().context("the binary's file name")?;
        let candidate = unpacked.join(name);
        let is_file = fs::symlink_metadata(&candidate).is_ok_and(|metadata| metadata.is_file());
        if !is_file {
            bail!(
                "UPGRADE_FAILED: {archive_name} holds no {} to install; nothing was changed",
                name.to_string_lossy()
            );
        }
        let mode =
            fs::metadata(target).map_or(0o755, |metadata| metadata.permissions().mode() & 0o7777);
        fs::set_permissions(&candidate, fs::Permissions::from_mode(mode | 0o500))?;
        let reported = probe_version(&candidate, &staging.path)?;
        if reported != version {
            bail!(
                "UPGRADE_FAILED: the new {} reports version {reported}, not {version}; nothing was changed",
                name.to_string_lossy()
            );
        }
        fs::File::open(&candidate)?.sync_all()?;
        staged.push((candidate, target));
    }
    let mut replaced: Vec<String> = Vec::new();
    for (candidate, target) in staged {
        if let Err(error) = fs::rename(&candidate, target) {
            let done = if replaced.is_empty() {
                "Nothing was changed.".to_string()
            } else {
                format!("Already replaced: {}.", replaced.join(", "))
            };
            bail!(
                "UPGRADE_FAILED: could not move the new binary to {}: {error}. {done}",
                target.display()
            );
        }
        replaced.push(target.display().to_string());
    }
    Ok(())
}

#[cfg(not(unix))]
fn replace_in_place(_: &[PathBuf], _: &[u8], _: &str, _: &str) -> Result<()> {
    bail!("UPGRADE_FAILED: replacing a binary in place is supported on macOS and Linux only")
}

/// Unpacks a `.tar.gz` with the system `tar`, as install.sh does, so no
/// archive library is linked in for one command.
#[cfg(unix)]
fn unpack(archive: &Path, into: &Path) -> Result<()> {
    let tar = std::env::var_os("PATH")
        .map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        // A relative PATH entry would resolve inside whatever directory this
        // runs in, which is usually a repository.
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("tar"))
        .chain([PathBuf::from("/usr/bin/tar"), PathBuf::from("/bin/tar")])
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            anyhow!(
                "UPGRADE_FAILED: tar is needed to unpack the release archive; nothing was changed"
            )
        })?;
    let mut command = std::process::Command::new(&tar);
    command.arg("-xzf").arg(archive).arg("-C").arg(into);
    let output = integrations::run_bounded_with_timeout(command, UNPACK_TIMEOUT)
        .with_context(|| format!("UPGRADE_FAILED: run {}; nothing was changed", tar.display()))?;
    if !output.success {
        bail!(
            "UPGRADE_FAILED: {} could not unpack {}: {}; nothing was changed",
            tar.display(),
            archive.display(),
            one_line(&String::from_utf8_lossy(&output.stderr))
        );
    }
    Ok(())
}

/// Runs `binary --version` and returns the version it reports. The binary is
/// the verified release, and `--version` prints and exits before anything
/// else, so this opens no ledger.
#[cfg(unix)]
fn probe_version(binary: &Path, cwd: &Path) -> Result<String> {
    let mut command = std::process::Command::new(binary);
    command.arg("--version").current_dir(cwd);
    let output = integrations::run_bounded_with_timeout(command, VERSION_PROBE_TIMEOUT)
        .with_context(|| {
            format!(
                "UPGRADE_FAILED: the new {} did not answer --version; nothing was changed",
                binary.display()
            )
        })?;
    if !output.success {
        bail!(
            "UPGRADE_FAILED: the new {} failed to run; nothing was changed",
            binary.display()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .last()
        .unwrap_or_default()
        .to_string())
}

/// `upgrade`'s report as plain text.
pub fn render(report: &UpgradeReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Foremerge {} at {}, {}.",
        report.current_version, report.binary, report.installed_by
    );
    if let Some(latest) = &report.latest_version {
        let _ = writeln!(out, "Latest release: {latest}.");
    }
    let files = report.files.join(" and ");
    let archive = report.archive_url.as_deref().unwrap_or_default();
    let checksum = report.checksum_url.as_deref().unwrap_or_default();
    match report.action {
        UpgradeAction::WouldReplace => {
            let _ = writeln!(
                out,
                "Would download {archive}, refuse it unless its SHA-256 matches {checksum}, then replace {files}. Nothing was replaced."
            );
        }
        UpgradeAction::Replaced => {
            let _ = writeln!(
                out,
                "Replaced {files} with {}. The archive's SHA-256 matched the published {} ({}).",
                report.latest_version.as_deref().unwrap_or_default(),
                checksum,
                report.sha256.as_deref().unwrap_or_default()
            );
        }
        UpgradeAction::RunCommand => {
            let _ = writeln!(
                out,
                "Left this binary as it is: the first step below upgrades it."
            );
        }
        UpgradeAction::UpToDate | UpgradeAction::DownloadManually | UpgradeAction::Refused => {}
    }
    if !report.next_steps.is_empty() {
        let _ = writeln!(out, "\nNext:");
        for (index, step) in report.next_steps.iter().enumerate() {
            let _ = writeln!(out, "  {}. {step}", index + 1);
        }
    }
    for warning in &report.warnings {
        let _ = writeln!(out, "\nwarning: {warning}");
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap_or_else(|| panic!("{text} should parse"))
    }

    #[test]
    fn versions_parse_tags_and_refuse_anything_that_could_alter_a_url() {
        assert_eq!(version("v0.7.1").to_string(), "0.7.1");
        assert_eq!(version("0.8.0-rc.1").to_string(), "0.8.0-rc.1");
        for bad in [
            "",
            "v",
            "0.7",
            "0.7.1.2",
            "0.7.x",
            "0.7.1-",
            "0.7.1-rc..1",
            "0.7.1+build",
            "0.7.1/../../x",
            "v0.7.1?",
            "-0.7.1",
        ] {
            assert!(Version::parse(bad).is_none(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn versions_order_numerically_and_put_pre_releases_first() {
        assert!(version("0.10.0") > version("0.9.9"));
        assert!(version("1.0.0") > version("0.99.99"));
        assert!(version("0.8.0") > version("0.8.0-rc.2"));
        assert!(version("0.8.0-rc.10") > version("0.8.0-rc.2"));
        assert!(version("0.8.0-rc.1") > version("0.8.0-beta"));
        assert!(version("0.8.0-rc.1.1") > version("0.8.0-rc.1"));
        assert_eq!(version("v0.7.0"), version("0.7.0"));
    }

    #[test]
    fn the_crate_version_is_one_update_can_compare() {
        assert_eq!(current_version().to_string(), CURRENT_VERSION);
    }

    #[test]
    fn a_published_checksum_must_be_a_digest_for_this_archive() {
        let digest = "a".repeat(64);
        let archive = "foremerge-v0.7.1-aarch64-apple-darwin.tar.gz";
        assert_eq!(
            published_checksum(&format!("{digest}  {archive}\n"), archive).unwrap(),
            digest
        );
        assert_eq!(
            published_checksum(&format!("{}  *{archive}", digest.to_uppercase()), archive).unwrap(),
            digest
        );
        assert_eq!(published_checksum(&digest, archive).unwrap(), digest);
        let wrong_file = published_checksum(&format!("{digest}  other.tar.gz"), archive)
            .unwrap_err()
            .to_string();
        assert!(wrong_file.starts_with("CHECKSUM_MISMATCH"), "{wrong_file}");
        assert!(published_checksum("not-a-digest  x", archive).is_err());
        assert!(published_checksum("", archive).is_err());
    }

    #[test]
    fn a_binary_in_a_cargo_build_directory_is_a_development_build() {
        let temp = tempfile::tempdir().unwrap();
        let named = temp.path().join("target").join("release").join("foremerge");
        assert_eq!(detect(&named, None).method, InstallMethod::DevelopmentBuild);
        // A custom CARGO_TARGET_DIR is recognized by its layout, not its name.
        let custom = temp.path().join("build-output").join("debug");
        fs::create_dir_all(custom.join(".fingerprint")).unwrap();
        fs::create_dir_all(custom.join("deps")).unwrap();
        assert_eq!(
            detect(&custom.join("foremerge"), None).method,
            InstallMethod::DevelopmentBuild
        );
        assert_eq!(
            detect(&custom.join("deps").join("foremerge-0123abcd"), None).method,
            InstallMethod::DevelopmentBuild
        );
    }

    #[test]
    fn npm_installs_are_told_apart_by_where_node_modules_sits() {
        let temp = tempfile::tempdir().unwrap();
        let platform_binary = |root: &Path| {
            root.join("node_modules")
                .join("foremerge")
                .join("node_modules")
                .join("foremerge-darwin-arm64")
                .join("bin")
                .join("foremerge")
        };
        let global = temp.path().join("prefix").join("lib");
        let detected = detect(&platform_binary(&global), None);
        assert_eq!(detected.method, InstallMethod::Npm);
        assert_eq!(
            detected.command.as_deref(),
            Some("npm install -g foremerge@latest")
        );

        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("package.json"), "{}").unwrap();
        let detected = detect(&platform_binary(&project), None);
        assert_eq!(detected.method, InstallMethod::Npm);
        assert_eq!(
            detected.command,
            Some(format!(
                "npm install --prefix {} foremerge@latest",
                shell_quote(&project.to_string_lossy())
            ))
        );

        let npx = temp.path().join(".npm").join("_npx").join("0123abcd");
        let detected = detect(&platform_binary(&npx), None);
        assert_eq!(detected.method, InstallMethod::Npm);
        assert!(detected.moves_binary, "npx keeps each version apart");
    }

    #[test]
    fn cargo_installs_need_cargos_own_record() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".cargo");
        fs::create_dir_all(home.join("bin")).unwrap();
        let binary = home.join("bin").join(exe_name("foremerge"));
        // Without Cargo's record, it is an archive someone copied there.
        assert_eq!(
            detect(&binary, Some(&home)).method,
            InstallMethod::ReleaseArchive
        );
        fs::write(
            home.join(".crates2.json"),
            r#"{"installs":{"foremerge 0.7.0 (registry+https://github.com/rust-lang/crates.io-index)":{"bins":["fmg","foremerge"]}}}"#,
        )
        .unwrap();
        let detected = detect(&binary, Some(&home));
        assert_eq!(detected.method, InstallMethod::Cargo);
        assert_eq!(
            detected.command.as_deref(),
            Some("cargo install --locked foremerge")
        );
        fs::create_dir_all(home.join("binstall")).unwrap();
        fs::write(
            home.join("binstall").join("crates-v1.json"),
            r#"{"name":"foremerge","version":"0.7.0"}"#,
        )
        .unwrap();
        assert_eq!(
            detect(&binary, Some(&home)).method,
            InstallMethod::CargoBinstall
        );
    }

    /// Review of 1.0.0: only the Cargo home was looked at, so a binary that
    /// `cargo install --root` put elsewhere was replaced as if it were a
    /// release archive's, behind Cargo's back.
    #[test]
    fn a_cargo_install_under_another_root_is_still_cargos() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".cargo");
        let root = temp.path().join("my tools");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(
            root.join(".crates2.json"),
            r#"{"installs":{"foremerge 0.7.0 (registry+https://github.com/rust-lang/crates.io-index)":{"bins":["fmg","foremerge"]}}}"#,
        )
        .unwrap();
        let binary = root.join("bin").join(exe_name("foremerge"));
        for cargo_home in [Some(home.as_path()), None] {
            let detected = detect(&binary, cargo_home);
            assert_eq!(detected.method, InstallMethod::Cargo);
            assert_eq!(
                detected.command,
                Some(format!(
                    "cargo install --locked --root {} foremerge",
                    shell_quote(&root.to_string_lossy())
                ))
            );
        }
        // Cargo's record of some other crate says nothing about this binary.
        fs::write(
            root.join(".crates2.json"),
            r#"{"installs":{"ripgrep 14.1.0 (registry+https://github.com/rust-lang/crates.io-index)":{"bins":["rg"]}}}"#,
        )
        .unwrap();
        assert_eq!(
            detect(&binary, Some(&home)).method,
            InstallMethod::ReleaseArchive
        );
    }

    #[test]
    fn cargo_sources_map_to_the_command_that_reinstalls_from_them() {
        assert_eq!(
            cargo_command("git+https://github.com/naw103/foremerge#5e9222a").1,
            "cargo install --locked --git https://github.com/naw103/foremerge foremerge"
        );
        assert_eq!(
            cargo_command("git+https://github.com/naw103/foremerge?branch=main#5e9222a").1,
            "cargo install --locked --git https://github.com/naw103/foremerge --branch main foremerge"
        );
        assert!(
            cargo_command("path+file:///src/foremerge")
                .1
                .starts_with("cargo install --locked --path ")
        );
        assert_eq!(
            installed_source(
                "[v1]\n\"foremerge 0.7.0 (git+https://github.com/naw103/foremerge#abc)\" = [\"fmg\", \"foremerge\"]\n"
            )
            .as_deref(),
            Some("git+https://github.com/naw103/foremerge#abc")
        );
        assert_eq!(installed_source("\"other 1.0.0 (registry+x)\""), None);
    }

    #[test]
    fn package_managers_and_unknown_names_are_left_to_their_owners() {
        assert_eq!(
            detect(
                Path::new("/nix/store/abc-foremerge-0.7.0/bin/foremerge"),
                None
            )
            .method,
            InstallMethod::Other
        );
        assert_eq!(
            detect(
                Path::new("/opt/homebrew/Cellar/foremerge/0.7.0/bin/foremerge"),
                None
            )
            .method,
            InstallMethod::Other
        );
        assert_eq!(
            detect(Path::new("/usr/bin/foremerge"), None).method,
            InstallMethod::Other
        );
        assert_eq!(
            detect(Path::new("/opt/tools/foremerge-0.7.0"), None).method,
            InstallMethod::Other
        );
        assert_eq!(
            detect(Path::new("/opt/tools/foremerge"), None).method,
            if cfg!(windows) {
                InstallMethod::Other
            } else {
                InstallMethod::ReleaseArchive
            }
        );
    }

    #[test]
    fn windows_gets_the_link_the_checksum_step_and_the_lock_explained() {
        let steps = windows_steps(
            "foremerge-v0.7.1-x86_64-pc-windows-msvc.zip",
            "https://example.invalid/foremerge-v0.7.1-x86_64-pc-windows-msvc.zip",
            "https://example.invalid/foremerge-v0.7.1-x86_64-pc-windows-msvc.zip.sha256",
            Path::new("C:/tools"),
            &[PathBuf::from("foremerge.exe"), PathBuf::from("fmg.exe")],
        );
        let text = steps.join("\n");
        assert!(text.contains("Extract foremerge.exe and fmg.exe from the archive"));
        assert!(text.contains("does not replace a binary on Windows"));
        assert!(text.contains(
            "https://example.invalid/foremerge-v0.7.1-x86_64-pc-windows-msvc.zip.sha256"
        ));
        assert!(text.contains("Get-FileHash"));
        assert!(text.contains("Close every agent client session"));
        assert!(text.contains("C:/tools"));

        // An fmg.exe that is not known to be Foremerge's is not named.
        let steps = windows_steps(
            "a.zip",
            "https://example.invalid/a.zip",
            "https://example.invalid/a.zip.sha256",
            Path::new("C:/tools"),
            &[PathBuf::from("foremerge.exe")],
        );
        assert!(!steps.join("\n").contains("fmg.exe"));
    }

    #[test]
    fn client_advice_follows_what_each_entry_launches() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("foremerge");
        let other = temp.path().join("elsewhere");
        fs::write(&binary, "").unwrap();
        fs::write(&other, "").unwrap();
        let files = vec![binary.clone()];
        let same = launch_advice("claude", &binary.to_string_lossy(), &binary, &files, false);
        assert!(same.launches_this_binary && !same.setup_needed);
        assert!(same.advice.starts_with("Restart claude"));
        let moved = launch_advice("claude", &binary.to_string_lossy(), &binary, &files, true);
        assert!(moved.setup_needed);
        let missing = temp.path().join("gone").join("foremerge");
        let gone = launch_advice("cursor", &missing.to_string_lossy(), &binary, &files, false);
        assert!(gone.setup_needed && !gone.launches_this_binary);
        let elsewhere = launch_advice("codex", &other.to_string_lossy(), &binary, &files, false);
        assert!(!elsewhere.setup_needed && !elsewhere.launches_this_binary);
        assert!(elsewhere.advice.contains("--force"));
        let bare = launch_advice("claude", "foremerge", &binary, &files, false);
        assert!(!bare.setup_needed && bare.advice.contains("PATH"));
    }

    #[test]
    fn shell_quote_leaves_plain_paths_alone() {
        assert_eq!(shell_quote("/usr/local/lib"), "/usr/local/lib");
        if !cfg!(windows) {
            assert_eq!(shell_quote("/a b/it's"), r"'/a b/it'\''s'");
        }
    }
}
