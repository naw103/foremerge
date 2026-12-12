//! `foremerge upgrade` and `doctor --check-updates`, against a release server
//! this suite runs itself on loopback, or a `file://` mirror. Nothing here
//! reaches the network, the real home directory or a real installation: every
//! run gets a temporary HOME, cache and Cargo home, and the binaries `upgrade`
//! may replace are copies in temporary directories.

use serde_json::{Value, json};
#[cfg(unix)]
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

const RELEASES_URL_ENV: &str = "FOREMERGE_RELEASES_URL";
const NEWER_TAG: &str = "v99.0.0";
const NEWER_VERSION: &str = "99.0.0";

fn foremerge_bin() -> &'static Path {
    assert_cmd::cargo::cargo_bin!("foremerge")
}

#[cfg(unix)]
fn fmg_bin() -> &'static Path {
    assert_cmd::cargo::cargo_bin!("fmg")
}

/// A release server on loopback. It records every connection and every
/// request path, and answers 404 for anything it was not given.
struct ReleaseServer {
    url: String,
    connections: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl ReleaseServer {
    fn start(routes: HashMap<String, Vec<u8>>) -> Self {
        Self::start_redirecting(routes, None)
    }

    /// Answers `/latest` with a redirect to `location`.
    fn redirecting_to(location: &str) -> Self {
        Self::start_redirecting(HashMap::new(), Some(location.to_string()))
    }

    fn start_redirecting(routes: HashMap<String, Vec<u8>>, redirect: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let url = format!("http://{}", listener.local_addr().expect("local address"));
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (seen, log) = (connections.clone(), requests.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                seen.fetch_add(1, Ordering::SeqCst);
                let mut head = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => head.extend_from_slice(&buffer[..read]),
                    }
                }
                let path = String::from_utf8_lossy(&head)
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                // Recorded before answering, so a client that got its answer
                // and exited has always been counted.
                log.lock().expect("request log").push(path.clone());
                if let (Some(location), "/latest") = (&redirect, path.as_str()) {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    continue;
                }
                let (status, body) = match routes.get(&path) {
                    Some(body) => ("200 OK", body.clone()),
                    None => ("404 Not Found", b"not found".to_vec()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        Self {
            url,
            connections,
            requests,
        }
    }

    fn latest_only(tag: &str) -> Self {
        Self::start(HashMap::from([(
            "/latest".to_string(),
            json!({ "tag_name": tag }).to_string().into_bytes(),
        )]))
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("request log").clone()
    }
}

/// A temporary HOME, caches and working directory, so nothing reads or writes
/// the real ones.
struct Sandbox {
    temp: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create sandbox");
        for directory in ["home", "cache", "localappdata", "work"] {
            fs::create_dir_all(temp.path().join(directory)).expect("create sandbox directory");
        }
        Self { temp }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.temp.path().join(relative)
    }

    fn work(&self) -> PathBuf {
        self.path("work")
    }

    /// Where the version check should cache its answer on this platform.
    fn cache_file(&self) -> PathBuf {
        let base = if cfg!(windows) {
            self.path("localappdata")
        } else if cfg!(target_os = "macos") {
            self.path("home").join("Library").join("Caches")
        } else {
            self.path("cache")
        };
        base.join("foremerge").join("latest-release.json")
    }

    /// `binary` with this sandbox's environment, run from its working
    /// directory, which is not a Git repository.
    fn command(&self, binary: &Path, releases_url: &str) -> Command {
        let mut command = Command::new(binary);
        command
            .current_dir(self.work())
            .env("HOME", self.path("home"))
            .env("USERPROFILE", self.path("home"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("XDG_CONFIG_HOME", self.path("home").join(".config"))
            .env_remove("GOOSE_PATH_ROOT")
            .env("LOCALAPPDATA", self.path("localappdata"))
            .env("CARGO_HOME", self.path("home").join(".cargo"))
            .env(RELEASES_URL_ENV, releases_url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env_remove("FOREMERGE_CHECK_UPDATES")
            .env_remove("FOREMERGE_DB");
        for proxy in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            command.env_remove(proxy);
        }
        command.arg("--cwd").arg(self.work());
        command
    }

    /// As [`Sandbox::command`], with a `PATH` holding only the system
    /// directories, so client probes find no real agent client and `tar` is
    /// the system's.
    #[cfg(unix)]
    fn isolated(&self, binary: &Path, releases_url: &str) -> Command {
        let mut command = self.command(binary, releases_url);
        command.env("PATH", "/usr/bin:/bin");
        command
    }
}

fn json_output(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout was not one JSON value: {error}\nstatus: {}\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn succeeded(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "command failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    json_output(output)
}

#[cfg(unix)]
fn failed(output: &Output) -> Value {
    assert!(
        !output.status.success(),
        "command unexpectedly succeeded: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    json_output(output)
}

fn doctor(sandbox: &Sandbox, url: &str, extra: &[&str]) -> Output {
    sandbox
        .command(foremerge_bin(), url)
        .arg("--json")
        .arg("doctor")
        .args(extra)
        .output()
        .expect("run doctor")
}

/// `foremerge updates` reads what other agents did. One letter less must not
/// replace the program, so there is no `update` command.
#[test]
fn there_is_no_update_command_to_mistake_for_the_updates_feed() {
    let sandbox = Sandbox::new();
    let server = ReleaseServer::latest_only(NEWER_TAG);
    let output = sandbox
        .command(foremerge_bin(), &server.url)
        .arg("update")
        .output()
        .expect("run foremerge update");
    assert!(!output.status.success());
    assert!(spoken(&output).contains("upgrade"), "{}", spoken(&output));
    assert_eq!(server.connections(), 0);
}

#[test]
fn doctor_makes_no_request_unless_asked() {
    let sandbox = Sandbox::new();
    let server = ReleaseServer::latest_only(NEWER_TAG);

    let report = succeeded(&doctor(&sandbox, &server.url, &[]));
    assert!(
        report["data"].get("update_check").is_none(),
        "doctor reported a version check nobody asked for: {report}"
    );

    // Set but false reads as off, as a script exporting 0 would mean.
    let output = sandbox
        .command(foremerge_bin(), &server.url)
        .env("FOREMERGE_CHECK_UPDATES", "0")
        .args(["--json", "doctor"])
        .output()
        .expect("run doctor");
    assert!(succeeded(&output)["data"].get("update_check").is_none());

    assert_eq!(
        server.connections(),
        0,
        "doctor connected to the release server without being asked"
    );
    assert!(
        !sandbox.cache_file().exists(),
        "doctor wrote a version cache without being asked"
    );
}

#[test]
fn doctor_check_updates_reports_a_newer_release_and_caches_it_for_a_day() {
    let sandbox = Sandbox::new();
    let server = ReleaseServer::latest_only(NEWER_TAG);

    let output = doctor(&sandbox, &server.url, &["--check-updates"]);
    let check = succeeded(&output)["data"]["update_check"].clone();
    assert_eq!(check["current"], env!("CARGO_PKG_VERSION"));
    assert_eq!(check["latest"], NEWER_VERSION);
    assert_eq!(check["update_available"], true);
    assert_eq!(check["cached"], false);
    assert_eq!(check["source"], format!("{}/latest", server.url));
    assert!(check.get("error").is_none(), "{check}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "update check: Foremerge {NEWER_VERSION} is available"
        )),
        "{stderr}"
    );
    assert_eq!(server.requests(), vec!["/latest".to_string()]);
    assert!(
        sandbox.cache_file().is_file(),
        "the answer belongs in the user cache directory"
    );

    // The environment variable opts in as the flag does, and a second check
    // within the day is answered from the cache.
    let output = sandbox
        .command(foremerge_bin(), &server.url)
        .env("FOREMERGE_CHECK_UPDATES", "1")
        .args(["--json", "doctor"])
        .output()
        .expect("run doctor");
    let check = succeeded(&output)["data"]["update_check"].clone();
    assert_eq!(check["cached"], true);
    assert_eq!(check["latest"], NEWER_VERSION);
    assert_eq!(server.requests().len(), 1, "the cached answer was not used");

    // A cached answer from another source is not reused.
    let other = ReleaseServer::latest_only(&format!("v{}", env!("CARGO_PKG_VERSION")));
    let check =
        succeeded(&doctor(&sandbox, &other.url, &["--check-updates"]))["data"]["update_check"]
            .clone();
    assert_eq!(check["cached"], false);
    assert_eq!(check["update_available"], false);
    assert_eq!(other.requests().len(), 1);
}

#[test]
fn doctor_carries_on_with_one_line_when_the_update_check_fails() {
    let sandbox = Sandbox::new();
    // A port nothing listens on: bound, then released.
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        format!("http://{}", listener.local_addr().expect("local address"))
    };
    let output = doctor(&sandbox, &closed, &["--check-updates"]);
    let report = succeeded(&output);
    let check = &report["data"]["update_check"];
    assert!(check["error"].is_string(), "{check}");
    assert!(check.get("latest").is_none());
    assert!(check.get("update_available").is_none());
    // Everything else is still reported.
    assert!(report["data"]["version"].is_string());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("update check:"))
        .collect();
    assert_eq!(lines.len(), 1, "{stderr}");
    assert!(
        lines[0].contains("could not check for a newer Foremerge release"),
        "{stderr}"
    );
    assert!(!sandbox.cache_file().exists(), "a failure is not cached");
}

/// Everything a run wrote for someone to read.
fn spoken(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// A mirror's URL shows up in reports, errors and the cache, so one that
/// carries a secret is refused, and the refusal does not repeat it. Plain HTTP
/// to another machine is refused too.
#[test]
fn a_mirror_url_with_credentials_or_plain_http_is_refused_without_repeating_it() {
    let sandbox = Sandbox::new();
    let server = ReleaseServer::latest_only(NEWER_TAG);
    let address = server.url.trim_start_matches("http://");
    // Once: macOS kills a program whose file was written over after it ran.
    #[cfg(unix)]
    let binary = install_copies(&sandbox.path("tools/bin"));
    for (url, reason) in [
        (
            format!("http://user:hunter2@{address}"),
            "user name or password",
        ),
        (format!("http://hunter2@{address}"), "user name or password"),
        (
            format!("http://:hunter2@{address}"),
            "user name or password",
        ),
        (format!("{}?token=hunter2", server.url), "without a query"),
        (format!("{}#hunter2", server.url), "without a query"),
        ("hunter2".to_string(), "is not a URL"),
        ("ftp://mirror.invalid/hunter2".to_string(), "https or file"),
        (
            "http://mirror.invalid/hunter2".to_string(),
            "on this machine",
        ),
    ] {
        let output = doctor(&sandbox, &url, &["--check-updates"]);
        let check = succeeded(&output)["data"]["update_check"].clone();
        let error = check["error"].as_str().unwrap_or_default();
        assert!(error.contains(reason), "{reason}: {check}");
        assert!(error.contains(RELEASES_URL_ENV), "{check}");
        assert!(!spoken(&output).contains("hunter2"), "{}", spoken(&output));
        let status = status(&sandbox, &url, &["--check-updates"]);
        assert!(!spoken(&status).contains("hunter2"), "{}", spoken(&status));

        #[cfg(unix)]
        {
            for args in [&["--json", "upgrade"][..], &["upgrade", "--check"]] {
                let output = sandbox
                    .isolated(&binary, &url)
                    .args(args)
                    .output()
                    .expect("run upgrade");
                assert!(!output.status.success(), "{}", spoken(&output));
                assert!(spoken(&output).contains(reason), "{}", spoken(&output));
                assert!(!spoken(&output).contains("hunter2"), "{}", spoken(&output));
            }
        }
    }
    assert_eq!(server.connections(), 0, "a refused mirror is never asked");
    assert!(!sandbox.cache_file().exists(), "and nothing is cached");
}

/// A mirror on this machine may use HTTP, but cannot send the request on to
/// another one over HTTP. A redirect's target, which may be a signed URL, is
/// not shown when it fails.
#[test]
fn a_redirect_is_followed_only_to_https_and_its_target_is_not_shown() {
    for (location, refused) in [
        ("http://mirror.invalid/latest?signature=hunter2", true),
        // Nothing listens there, so the request itself fails.
        ("https://127.0.0.1:1/latest?signature=hunter2", false),
    ] {
        let sandbox = Sandbox::new();
        let server = ReleaseServer::redirecting_to(location);
        let output = doctor(&sandbox, &server.url, &["--check-updates"]);
        let check = succeeded(&output)["data"]["update_check"].clone();
        let error = check["error"].as_str().unwrap_or_default();
        assert_eq!(
            error.contains("refused a redirect"),
            refused,
            "{location}: {check}"
        );
        assert!(
            error.contains(&format!("{}/latest", server.url)),
            "the error names what was asked: {check}"
        );
        assert!(!spoken(&output).contains("hunter2"), "{}", spoken(&output));
    }
}

#[cfg(unix)]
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
    } else {
        None
    }
}

/// A stand-in release: an archive in the published layout whose two binaries
/// are scripts that report `version`, and its `.sha256` file.
#[cfg(unix)]
struct FakeRelease {
    archive: String,
    bytes: Vec<u8>,
    sha256: String,
    foremerge: String,
    fmg: String,
}

#[cfg(unix)]
impl FakeRelease {
    fn build(sandbox: &Sandbox, tag: &str, version: &str) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;
        let target = release_target()?;
        let source = sandbox.path("release-source");
        fs::create_dir_all(&source).expect("create release source");
        let script =
            |name: &str| format!("#!/bin/sh\n# new {name}\necho \"foremerge {version}\"\n");
        for name in ["foremerge", "fmg"] {
            let path = source.join(name);
            fs::write(&path, script(name)).expect("write release binary");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let archive = format!("foremerge-{tag}-{target}.tar.gz");
        let archive_path = sandbox.path(&archive);
        let status = Command::new("tar")
            // Keeps macOS from adding AppleDouble entries.
            .env("COPYFILE_DISABLE", "1")
            .arg("-czf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&source)
            .args(["foremerge", "fmg"])
            .status()
            .expect("run tar");
        assert!(status.success(), "tar could not build the fixture archive");
        let bytes = fs::read(&archive_path).expect("read archive");
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        Some(Self {
            archive,
            bytes,
            sha256,
            foremerge: script("foremerge"),
            fmg: script("fmg"),
        })
    }

    fn routes(&self, tag: &str, checksum_file: String) -> HashMap<String, Vec<u8>> {
        HashMap::from([
            (
                "/latest".to_string(),
                json!({ "tag_name": tag }).to_string().into_bytes(),
            ),
            (
                format!("/download/{tag}/{}", self.archive),
                self.bytes.clone(),
            ),
            (
                format!("/download/{tag}/{}.sha256", self.archive),
                checksum_file.into_bytes(),
            ),
        ])
    }

    fn published_checksum(&self) -> String {
        format!("{}  {}\n", self.sha256, self.archive)
    }
}

/// Copies of this build's two binaries in `directory`, as install.sh leaves
/// them. Returns the `foremerge` copy.
#[cfg(unix)]
fn install_copies(directory: &Path) -> PathBuf {
    fs::create_dir_all(directory).expect("create install directory");
    fs::copy(foremerge_bin(), directory.join("foremerge")).expect("copy foremerge");
    fs::copy(fmg_bin(), directory.join("fmg")).expect("copy fmg");
    directory.join("foremerge")
}

#[cfg(unix)]
fn entries(directory: &Path) -> BTreeSet<String> {
    fs::read_dir(directory)
        .expect("list directory")
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

#[cfg(unix)]
fn write_mcp_entry(path: &Path, command: &str, cwd: &Path) {
    fs::create_dir_all(path.parent().expect("config directory")).expect("create config dir");
    let config = json!({
        "mcpServers": {
            "foremerge": { "command": command, "args": ["--cwd", cwd, "mcp"] }
        }
    });
    fs::write(path, serde_json::to_vec_pretty(&config).expect("encode")).expect("write config");
}

#[cfg(unix)]
#[test]
fn upgrade_replaces_an_archive_install_in_place_and_names_the_clients_to_restart() {
    let sandbox = Sandbox::new();
    let Some(release) = FakeRelease::build(&sandbox, NEWER_TAG, NEWER_VERSION) else {
        return;
    };
    let server = ReleaseServer::start(release.routes(NEWER_TAG, release.published_checksum()));
    let bin = sandbox.path("tools/bin");
    let binary = install_copies(&bin);
    let work = sandbox.work();
    // Claude launches the binary being upgraded; Cursor's entry pins a binary
    // that is gone.
    write_mcp_entry(&work.join(".mcp.json"), &binary.to_string_lossy(), &work);
    write_mcp_entry(
        &work.join(".cursor").join("mcp.json"),
        "/nonexistent/foremerge",
        &work,
    );

    let output = sandbox
        .isolated(&binary, &server.url)
        .args(["--json", "upgrade"])
        .output()
        .expect("run upgrade");
    let data = succeeded(&output)["data"].clone();
    assert_eq!(data["install_method"], "release_archive");
    assert_eq!(data["action"], "replaced");
    assert_eq!(data["dry_run"], false);
    assert_eq!(data["latest_version"], NEWER_VERSION);
    assert_eq!(data["sha256"], release.sha256);
    assert_eq!(data["files"].as_array().map(Vec::len), Some(2), "{data}");

    // Both names now hold the new release, and nothing else was left behind.
    assert_eq!(fs::read_to_string(&binary).unwrap(), release.foremerge);
    assert_eq!(fs::read_to_string(bin.join("fmg")).unwrap(), release.fmg);
    assert_eq!(
        entries(&bin),
        BTreeSet::from(["fmg".to_string(), "foremerge".to_string()])
    );
    let version = Command::new(&binary)
        .arg("--version")
        .output()
        .expect("run the new binary");
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("foremerge {NEWER_VERSION}")
    );
    assert_eq!(
        server.requests(),
        vec![
            "/latest".to_string(),
            format!("/download/{NEWER_TAG}/{}", release.archive),
            format!("/download/{NEWER_TAG}/{}.sha256", release.archive),
        ]
    );

    let clients = data["clients"].as_array().expect("clients");
    let client = |name: &str| {
        clients
            .iter()
            .find(|client| client["client"] == name)
            .unwrap_or_else(|| panic!("no {name} in {data}"))
    };
    assert_eq!(client("claude")["launches_this_binary"], true);
    assert_eq!(client("claude")["setup_needed"], false);
    assert!(
        client("claude")["advice"]
            .as_str()
            .unwrap()
            .starts_with("Restart claude")
    );
    assert_eq!(client("cursor")["launches_this_binary"], false);
    assert_eq!(client("cursor")["setup_needed"], true);
    let steps = data["next_steps"].to_string();
    assert!(steps.contains("foremerge setup all"), "{steps}");
}

/// `fmg` is a short name another program may have. Only one that says it is
/// Foremerge is replaced, and it is read, never run, to find out.
#[cfg(unix)]
#[test]
fn upgrade_leaves_an_unrelated_fmg_alone_and_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    let Some(release) = FakeRelease::build(&sandbox, NEWER_TAG, NEWER_VERSION) else {
        return;
    };
    let server = ReleaseServer::start(release.routes(NEWER_TAG, release.published_checksum()));
    let bin = sandbox.path("tools/bin");
    let binary = install_copies(&bin);
    let ran = sandbox.path("it-ran");
    let unrelated = format!("#!/bin/sh\n# foremerge\ntouch '{}'\n", ran.display());
    let fmg = bin.join("fmg");
    fs::write(&fmg, &unrelated).expect("write an unrelated fmg");
    fs::set_permissions(&fmg, fs::Permissions::from_mode(0o755)).expect("chmod");

    for args in [
        &["--json", "upgrade", "--check"][..],
        &["--json", "upgrade"],
    ] {
        let output = sandbox
            .isolated(&binary, &server.url)
            .args(args)
            .output()
            .expect("run upgrade");
        let data = succeeded(&output)["data"].clone();
        assert_eq!(data["files"].as_array().map(Vec::len), Some(1), "{data}");
        let left = data["left_alone"][0].as_str().unwrap_or_default();
        assert!(left.ends_with("tools/bin/fmg"), "{data}");
        assert!(
            data["warnings"].to_string().contains("is left as it is"),
            "{data}"
        );
        assert_eq!(fs::read_to_string(&fmg).unwrap(), unrelated);
    }
    assert_eq!(fs::read_to_string(&binary).unwrap(), release.foremerge);
    assert!(!ran.exists(), "upgrade ran the unrelated program");
}

/// Upgrade looks at every client Foremerge can set up, and names only those
/// configured here.
#[cfg(unix)]
#[test]
fn upgrade_names_the_other_clients_configured_here_and_no_more() {
    let sandbox = Sandbox::new();
    let Some(release) = FakeRelease::build(&sandbox, NEWER_TAG, NEWER_VERSION) else {
        return;
    };
    let server = ReleaseServer::start(release.routes(NEWER_TAG, release.published_checksum()));
    let binary = install_copies(&sandbox.path("tools/bin"));
    let work = sandbox.work();
    let command = binary.to_string_lossy();
    // Copilot reads Claude Code's file too, which does not make it a client
    // anyone uses here.
    write_mcp_entry(&work.join(".mcp.json"), &command, &work);
    write_mcp_entry(&work.join(".gemini/settings.json"), &command, &work);

    let output = sandbox
        .isolated(&binary, &server.url)
        .args(["--json", "upgrade", "--check"])
        .output()
        .expect("run upgrade --check");
    let data = succeeded(&output)["data"].clone();
    let names: Vec<&str> = data["clients"]
        .as_array()
        .expect("clients")
        .iter()
        .filter_map(|client| client["client"].as_str())
        .collect();
    assert_eq!(names, ["claude", "gemini"], "{data}");
    assert!(
        data["next_steps"]
            .to_string()
            .contains("`foremerge setup all` and `foremerge setup gemini`"),
        "{data}"
    );
}

#[cfg(unix)]
#[test]
fn upgrade_refuses_an_archive_whose_checksum_does_not_match() {
    let sandbox = Sandbox::new();
    let Some(release) = FakeRelease::build(&sandbox, NEWER_TAG, NEWER_VERSION) else {
        return;
    };
    let wrong = format!("{}  {}\n", "0".repeat(64), release.archive);
    let server = ReleaseServer::start(release.routes(NEWER_TAG, wrong));
    let bin = sandbox.path("tools/bin");
    let binary = install_copies(&bin);
    let before = fs::read(&binary).expect("read binary");
    let fmg_before = fs::read(bin.join("fmg")).expect("read fmg");

    let output = sandbox
        .isolated(&binary, &server.url)
        .args(["--json", "upgrade"])
        .output()
        .expect("run upgrade");
    let error = failed(&output)["error"].clone();
    assert_eq!(error["code"], "CHECKSUM_MISMATCH", "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("nothing was changed"),
        "{error}"
    );
    assert_eq!(fs::read(&binary).unwrap(), before, "the binary was touched");
    assert_eq!(fs::read(bin.join("fmg")).unwrap(), fmg_before);
    assert_eq!(
        entries(&bin),
        BTreeSet::from(["fmg".to_string(), "foremerge".to_string()]),
        "a mismatch must be refused before anything is written beside the binary"
    );
}

#[cfg(unix)]
#[test]
fn upgrade_check_reports_the_plan_and_changes_nothing() {
    let sandbox = Sandbox::new();
    let Some(release) = FakeRelease::build(&sandbox, NEWER_TAG, NEWER_VERSION) else {
        return;
    };
    let server = ReleaseServer::start(release.routes(NEWER_TAG, release.published_checksum()));
    let bin = sandbox.path("tools/bin");
    let binary = install_copies(&bin);
    let before = fs::read(&binary).expect("read binary");

    let output = sandbox
        .isolated(&binary, &server.url)
        .args(["--json", "upgrade", "--check"])
        .output()
        .expect("run upgrade --check");
    let data = succeeded(&output)["data"].clone();
    assert_eq!(data["action"], "would_replace");
    assert_eq!(data["dry_run"], true);
    assert_eq!(data["update_available"], true);
    assert_eq!(
        data["archive_url"],
        format!("{}/download/{NEWER_TAG}/{}", server.url, release.archive)
    );
    assert_eq!(data["files"].as_array().map(Vec::len), Some(2));

    let text = sandbox
        .isolated(&binary, &server.url)
        .args(["upgrade", "--check"])
        .output()
        .expect("run upgrade --check");
    assert!(text.status.success());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("Would download"), "{text}");
    assert!(text.contains("Nothing was replaced."), "{text}");

    assert_eq!(fs::read(&binary).unwrap(), before);
    assert_eq!(
        entries(&bin),
        BTreeSet::from(["fmg".to_string(), "foremerge".to_string()])
    );
    assert!(
        server.requests().iter().all(|path| path == "/latest"),
        "--check downloaded something: {:?}",
        server.requests()
    );
}

#[cfg(unix)]
#[test]
fn upgrade_says_when_this_is_already_the_latest_release() {
    let sandbox = Sandbox::new();
    let server = ReleaseServer::latest_only(&format!("v{}", env!("CARGO_PKG_VERSION")));
    let binary = install_copies(&sandbox.path("tools/bin"));
    let before = fs::read(&binary).expect("read binary");
    let data = succeeded(
        &sandbox
            .isolated(&binary, &server.url)
            .args(["--json", "upgrade"])
            .output()
            .expect("run upgrade"),
    )["data"]
        .clone();
    assert_eq!(data["action"], "up_to_date");
    assert_eq!(data["update_available"], false);
    assert_eq!(server.requests(), vec!["/latest".to_string()]);
    assert_eq!(fs::read(&binary).unwrap(), before);
}

/// A `file://` mirror holding only the latest-release answer.
#[cfg(unix)]
fn file_mirror(sandbox: &Sandbox, tag: &str) -> String {
    let mirror = sandbox.path("mirror");
    fs::create_dir_all(&mirror).expect("create mirror");
    fs::write(
        mirror.join("latest"),
        json!({ "tag_name": tag }).to_string(),
    )
    .expect("write latest");
    format!("file://{}", mirror.display())
}

#[cfg(unix)]
#[test]
fn upgrade_prints_the_cargo_command_for_a_cargo_install_and_leaves_it_alone() {
    let sandbox = Sandbox::new();
    let mirror = file_mirror(&sandbox, NEWER_TAG);
    let cargo_home = sandbox.path("home").join(".cargo");
    let binary = install_copies(&cargo_home.join("bin"));
    fs::write(
        cargo_home.join(".crates2.json"),
        json!({
            "installs": {
                format!("foremerge {} (registry+https://github.com/rust-lang/crates.io-index)", env!("CARGO_PKG_VERSION")): {
                    "bins": ["fmg", "foremerge"]
                }
            }
        })
        .to_string(),
    )
    .expect("write cargo's record");
    let before = fs::read(&binary).expect("read binary");

    let output = sandbox
        .isolated(&binary, &mirror)
        .args(["--json", "upgrade"])
        .output()
        .expect("run upgrade");
    let data = succeeded(&output)["data"].clone();
    assert_eq!(data["install_method"], "cargo");
    assert_eq!(data["action"], "run_command");
    assert_eq!(data["command"], "cargo install --locked foremerge");
    assert_eq!(data["latest_version"], NEWER_VERSION);
    assert!(
        data["next_steps"][0]
            .as_str()
            .unwrap()
            .contains("cargo install --locked foremerge")
    );
    assert_eq!(fs::read(&binary).unwrap(), before);
    assert_eq!(
        entries(&cargo_home.join("bin")),
        BTreeSet::from(["fmg".to_string(), "foremerge".to_string()])
    );
}

#[cfg(unix)]
#[test]
fn upgrade_prints_the_npm_command_for_an_npm_install_and_leaves_it_alone() {
    let sandbox = Sandbox::new();
    let mirror = file_mirror(&sandbox, NEWER_TAG);
    // npm's global layout: the platform package nested under the launcher.
    let platform_bin = sandbox
        .path("npm-prefix/lib/node_modules/foremerge/node_modules")
        .join("foremerge-test-platform")
        .join("bin");
    let binary = install_copies(&platform_bin);
    let before = fs::read(&binary).expect("read binary");

    let output = sandbox
        .isolated(&binary, &mirror)
        .args(["--json", "upgrade"])
        .output()
        .expect("run upgrade");
    let data = succeeded(&output)["data"].clone();
    assert_eq!(data["install_method"], "npm");
    assert_eq!(data["action"], "run_command");
    assert_eq!(data["command"], "npm install -g foremerge@latest");
    assert_eq!(fs::read(&binary).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn upgrade_refuses_a_development_build_without_asking_anything() {
    let sandbox = Sandbox::new();
    let server = ReleaseServer::latest_only(NEWER_TAG);
    // A copy under a `target` directory, so a fault in the guard could never
    // replace this suite's own build.
    let binary = install_copies(&sandbox.path("checkout/target/debug"));
    let before = fs::read(&binary).expect("read binary");

    let output = sandbox
        .isolated(&binary, &server.url)
        .args(["--json", "upgrade"])
        .output()
        .expect("run upgrade");
    let error = failed(&output)["error"].clone();
    assert_eq!(error["code"], "REFUSED", "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("development build"),
        "{error}"
    );

    let data = succeeded(
        &sandbox
            .isolated(&binary, &server.url)
            .args(["--json", "upgrade", "--check"])
            .output()
            .expect("run upgrade --check"),
    )["data"]
        .clone();
    assert_eq!(data["install_method"], "development_build");
    assert_eq!(data["action"], "refused");

    assert_eq!(fs::read(&binary).unwrap(), before);
    assert_eq!(server.connections(), 0, "a refusal needs no network");
}

fn status(sandbox: &Sandbox, url: &str, extra: &[&str]) -> Output {
    sandbox
        .command(foremerge_bin(), url)
        .arg("--json")
        .arg("status")
        .args(extra)
        .output()
        .expect("run status")
}

#[test]
fn status_adds_the_update_line_only_when_asked() {
    let sandbox = Sandbox::new();
    let server = ReleaseServer::latest_only(NEWER_TAG);

    let report = succeeded(&status(&sandbox, &server.url, &[]));
    assert!(
        report["data"].get("update_check").is_none(),
        "status reported a version check nobody asked for: {report}"
    );
    let text = sandbox
        .command(foremerge_bin(), &server.url)
        .env("FOREMERGE_CHECK_UPDATES", "0")
        .arg("status")
        .output()
        .expect("run status");
    assert!(text.status.success());
    assert!(
        !String::from_utf8_lossy(&text.stdout).contains("\nUpdate\n"),
        "{}",
        String::from_utf8_lossy(&text.stdout)
    );
    assert_eq!(
        server.connections(),
        0,
        "status connected to the release server without being asked"
    );

    let report = succeeded(&status(&sandbox, &server.url, &["--check-updates"]));
    let check = &report["data"]["update_check"];
    assert_eq!(check["current"], env!("CARGO_PKG_VERSION"));
    assert_eq!(check["latest"], NEWER_VERSION);
    assert_eq!(check["update_available"], true);
    // The rest of the status report is unchanged.
    assert!(report["data"]["agents"].is_array(), "{report}");

    // The environment variable opts in as the flag does, here from the cache.
    let text = sandbox
        .command(foremerge_bin(), &server.url)
        .env("FOREMERGE_CHECK_UPDATES", "1")
        .arg("status")
        .output()
        .expect("run status");
    assert!(text.status.success());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains(&format!(
            "\nUpdate\n  Foremerge {NEWER_VERSION} is available"
        )),
        "{text}"
    );
    assert_eq!(server.requests(), vec!["/latest".to_string()]);
}

/// A process holding `path` open until dropped.
#[cfg(unix)]
struct OpenFileHolder(std::process::Child);

#[cfg(unix)]
impl OpenFileHolder {
    fn hold(path: &Path) -> Self {
        use std::io::BufRead;
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 3<\"$0\"; echo ready; exec sleep 120")
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn holder");
        // The file is open once the shell says so.
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("holder stdout"))
            .read_line(&mut line)
            .expect("read holder");
        assert_eq!(line.trim(), "ready");
        Self(child)
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

#[cfg(unix)]
impl Drop for OpenFileHolder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
#[test]
fn upgrade_names_the_processes_that_hold_the_ledger_open_and_does_not_refuse() {
    let sandbox = Sandbox::new();
    let Some(release) = FakeRelease::build(&sandbox, NEWER_TAG, NEWER_VERSION) else {
        return;
    };
    let server = ReleaseServer::start(release.routes(NEWER_TAG, release.published_checksum()));
    let bin = sandbox.path("tools/bin");
    let binary = install_copies(&bin);
    // The sandbox's working directory is not a repository, so its ledger is
    // .foremerge/state.sqlite3 there. upgrade never opens it, so its contents
    // do not matter.
    let database = sandbox.work().join(".foremerge").join("state.sqlite3");
    fs::create_dir_all(database.parent().expect("ledger directory")).expect("create ledger dir");
    fs::write(&database, b"not opened by upgrade").expect("write ledger");
    let database = database.canonicalize().expect("canonical ledger path");

    // Negative control: a ledger nobody holds is named, with no holders and
    // no step about them.
    let data = succeeded(
        &sandbox
            .isolated(&binary, &server.url)
            .args(["--json", "upgrade", "--check"])
            .output()
            .expect("run upgrade --check"),
    )["data"]
        .clone();
    assert_eq!(data["ledger"], database.display().to_string());
    assert!(data.get("ledger_holders").is_none(), "{data}");
    assert!(
        !data["next_steps"].to_string().contains("ledger at"),
        "{data}"
    );

    let holder = OpenFileHolder::hold(&database);
    let data = succeeded(
        &sandbox
            .isolated(&binary, &server.url)
            .args(["--json", "upgrade", "--check"])
            .output()
            .expect("run upgrade --check"),
    )["data"]
        .clone();
    assert_eq!(data["action"], "would_replace", "{data}");
    let pids: Vec<u64> = data["ledger_holders"]
        .as_array()
        .unwrap_or_else(|| panic!("no ledger_holders: {data}"))
        .iter()
        .filter_map(|holder| holder["pid"].as_u64())
        .collect();
    assert!(
        pids.contains(&u64::from(holder.pid())),
        "pid {} is missing from {pids:?}",
        holder.pid()
    );
    let steps = data["next_steps"].to_string();
    assert!(steps.contains(&format!("pid {}", holder.pid())), "{steps}");
    assert!(
        steps.contains("Only this repository's ledger was checked"),
        "{steps}"
    );
    assert!(
        steps.contains("restart every agent client that uses this installation"),
        "{steps}"
    );
    // A pid is not evidence of a version, so the step claims none.
    assert!(
        !steps.contains(&format!("running Foremerge {}", env!("CARGO_PKG_VERSION"))),
        "{steps}"
    );

    // The real upgrade goes ahead while the ledger is held, and says so.
    let output = sandbox
        .isolated(&binary, &server.url)
        .arg("upgrade")
        .output()
        .expect("run upgrade");
    assert!(
        output.status.success(),
        "upgrade refused while the ledger was held: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains(&format!("pid {}", holder.pid())), "{text}");
    assert_eq!(fs::read_to_string(&binary).unwrap(), release.foremerge);
    drop(holder);
}
