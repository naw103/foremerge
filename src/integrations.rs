use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use uuid::Uuid;

mod client_formats;

/// Client probes and Codex registration commands run external CLIs that may
/// hang (first-run prompts, wrapper scripts waiting on stdin). Mirror the
/// validation runner's bounded posture: closed stdin, capped capture, its own
/// process group, and a hard timeout that kills the whole group.
const CLIENT_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// Extra time allowed for the capture readers to observe EOF after the
/// probe's process group has been killed.
const CAPTURE_GRACE: Duration = Duration::from_secs(2);
const MAX_CLIENT_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub(crate) struct BoundedOutput {
    pub(crate) success: bool,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

/// Reads a probe output stream on a detached thread and delivers the captured
/// bytes over a channel at EOF. The thread is never joined directly: the
/// caller receives with a deadline, and the thread terminates on its own once
/// every writer of the pipe is gone.
fn capture_bounded(stream: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut stream = stream;
        let mut captured = Vec::new();
        let mut buffer = [0_u8; 8 * 1024];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let remaining = MAX_CLIENT_OUTPUT_BYTES.saturating_sub(captured.len());
                    captured.extend_from_slice(&buffer[..read.min(remaining)]);
                }
            }
        }
        let _ = sender.send(captured);
    });
    receiver
}

fn recv_until(receiver: &mpsc::Receiver<Vec<u8>>, deadline: Instant) -> Option<Vec<u8>> {
    receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
}

/// Kill the probe's whole process group, not only the direct child: a wrapper
/// script can leave background descendants that inherited the output pipes,
/// and they must die for the capture readers to ever see EOF. Uses the same
/// `/bin/kill` group signal as the validation runner.
fn kill_probe_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .status();
    }
    let _ = child.kill();
}

fn run_bounded(command: Command) -> Result<BoundedOutput> {
    run_bounded_with_timeout(command, CLIENT_COMMAND_TIMEOUT)
}

pub(crate) fn run_bounded_with_timeout(
    mut command: Command,
    timeout: Duration,
) -> Result<BoundedOutput> {
    let program = command.get_program().to_string_lossy().into_owned();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("run {program}"))?;
    let stdout = child
        .stdout
        .take()
        .map(capture_bounded)
        .ok_or_else(|| anyhow::anyhow!("capture {program} stdout"))?;
    let stderr = child
        .stderr
        .take()
        .map(capture_bounded)
        .ok_or_else(|| anyhow::anyhow!("capture {program} stderr"))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("wait for {program}"))?
        {
            break status;
        }
        if Instant::now() >= deadline {
            kill_probe_tree(&mut child);
            let _ = child.wait();
            bail!(
                "RESOURCE_LIMIT: {program} did not finish within {} seconds",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    // The child has exited, but background descendants that inherited its
    // output pipes keep the readers from seeing EOF. Bound the collection by
    // the remaining deadline, then kill the group and allow a short grace for
    // the readers to drain.
    let stdout_bytes = recv_until(&stdout, deadline);
    let stderr_bytes = recv_until(&stderr, deadline);
    let (stdout, stderr) = match (stdout_bytes, stderr_bytes) {
        (Some(stdout), Some(stderr)) => (stdout, stderr),
        (stdout_bytes, stderr_bytes) => {
            kill_probe_tree(&mut child);
            let grace = Instant::now() + CAPTURE_GRACE;
            let stdout_bytes = stdout_bytes.or_else(|| recv_until(&stdout, grace));
            let stderr_bytes = stderr_bytes.or_else(|| recv_until(&stderr, grace));
            match (stdout_bytes, stderr_bytes) {
                (Some(stdout), Some(stderr)) => (stdout, stderr),
                _ => bail!(
                    "RESOURCE_LIMIT: {program} exited but left background processes holding its output pipes, so its output could not be captured within {} seconds",
                    timeout.as_secs()
                ),
            }
        }
    };
    Ok(BoundedOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

/// Wrap `error` with `action` while keeping any UPPER_SNAKE error code first,
/// so typed codes (RESOURCE_LIMIT, ALREADY_EXISTS, ...) are not demoted to the
/// generic ERROR by the setup failure envelope. Errors without a code get
/// `fallback_code`.
pub(crate) fn coded(error: anyhow::Error, fallback_code: &str, action: &str) -> anyhow::Error {
    let message = format!("{error:#}");
    match message.split_once(':') {
        Some((code, rest)) if is_error_code(code) => {
            anyhow::anyhow!("{code}: {action}: {}", rest.trim_start())
        }
        _ => anyhow::anyhow!("{fallback_code}: {action}: {message}"),
    }
}

fn is_error_code(candidate: &str) -> bool {
    !candidate.is_empty()
        && candidate
            .chars()
            .all(|character| character.is_ascii_uppercase() || character == '_')
}

pub const SKILL_CONTENT: &str = include_str!("../.codex/skills/foremerge/SKILL.md");

/// Marker Foremerge appends to every skill file it installs, naming the release
/// that produced the body and a digest of that body.
///
/// The digest is what lets a later release tell a file this installer wrote
/// from one an operator edited. Foremerge's own unedited file may be upgraded
/// in place, because replacing it destroys nothing; an edited file still
/// requires --force.
const SKILL_STAMP_PREFIX: &str = "<!-- foremerge:managed ";
const SKILL_STAMP_SUFFIX: &str = "-->";

/// The body of every Foremerge skill file released before stamping existed.
///
/// Stamping arrived after v0.3.1, so the whole pre-stamp installed base is
/// these three bodies: v0.1.0, v0.2.0, and v0.3.0/v0.3.1, which shipped an
/// identical file. A file matching one of them is provably untouched and may
/// be refreshed in place; an unstamped file matching none of them is somebody's
/// own work and needs `--force`.
///
/// Each entry is the SHA-256 of `skill_body` for that release, which for an
/// unstamped file is the file verbatim. Recompute with
/// `git show vX.Y.Z:.codex/skills/foremerge/SKILL.md | shasum -a 256`.
const PRE_STAMP_SKILL_DIGESTS: &[&str] = &[
    "3c16ef8ed787bb749784a2b7fa728a80a931f1fbb7df0a695c5c03325610143b",
    "ffa4d100e05c7ca74df00f83c05ad52a36eafc140465ddab17abbb321d37f9d9",
    "247a1e96ec93a9a3459f530ff331e2c5d1bbfdf8e823650307aef0ace1ddcda2",
];

/// How an installed skill file relates to the one this release would write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillState {
    /// Already carries this release's instructions, stamped or not.
    Current,
    /// Foremerge's own file, untouched since it was written, from a different
    /// release. Upgrading it is not an overwrite of anyone's work.
    Replaceable,
    /// Edited after Foremerge wrote it. Replacing it needs --force.
    Edited,
}

/// The skill text without a trailing managed stamp. Both the embedded copy and
/// on-disk files are canonicalized through this, so a stamp can never nest
/// inside the body it describes.
fn skill_body(content: &str) -> &str {
    let trimmed = content.trim_end_matches('\n');
    match trimmed.rfind('\n') {
        Some(cut) if is_skill_stamp(&trimmed[cut + 1..]) => &content[..=cut],
        None if is_skill_stamp(trimmed) => "",
        _ => content,
    }
}

fn is_skill_stamp(line: &str) -> bool {
    line.starts_with(SKILL_STAMP_PREFIX) && line.ends_with(SKILL_STAMP_SUFFIX)
}

fn skill_digest(body: &str) -> String {
    format!("{:x}", Sha256::digest(body.as_bytes()))
}

/// The digest a file's own stamp records, if it carries a well-formed one.
fn skill_stamp_digest(content: &str) -> Option<&str> {
    let trimmed = content.trim_end_matches('\n');
    let line = trimmed.rsplit('\n').next()?;
    if !is_skill_stamp(line) {
        return None;
    }
    line.split_whitespace()
        .find_map(|token| token.strip_prefix("sha256="))
}

/// The exact bytes setup installs: this release's body plus its stamp.
fn desired_skill() -> String {
    let body = skill_body(SKILL_CONTENT);
    let mut content = String::with_capacity(body.len() + 96);
    content.push_str(body);
    if !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(SKILL_STAMP_PREFIX);
    content.push_str("version=");
    content.push_str(env!("CARGO_PKG_VERSION"));
    content.push_str(" sha256=");
    content.push_str(&skill_digest(body));
    content.push(' ');
    content.push_str(SKILL_STAMP_SUFFIX);
    content.push('\n');
    content
}

fn skill_state(existing: &str) -> SkillState {
    let body = skill_body(existing);
    if body == skill_body(SKILL_CONTENT) {
        // Same instructions this release ships. Nothing to rewrite, even when
        // the file predates stamping and so carries no marker of its own.
        return SkillState::Current;
    }
    match skill_stamp_digest(existing) {
        // A stamp still matching its own body proves nothing was edited after
        // Foremerge wrote the file, so this release may upgrade it in place.
        Some(recorded) if recorded == skill_digest(body) => SkillState::Replaceable,
        Some(_) => SkillState::Edited,
        // Releases before stamping left no marker of their own, so an
        // unstamped file is identified by its content instead. Matching a body
        // Foremerge actually shipped proves nobody has touched it, which is
        // the same thing a stamp proves. Anything else unstamped was written
        // by someone: treating it as Foremerge's own would silently discard
        // their work, which is exactly what the README promises never happens
        // without --force.
        None if PRE_STAMP_SKILL_DIGESTS.contains(&skill_digest(body).as_str()) => {
            SkillState::Replaceable
        }
        None => SkillState::Edited,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    Codex,
    Claude,
    Cursor,
    Gemini,
    Copilot,
    OpenCode,
    Goose,
}

impl Client {
    /// Every client Foremerge knows. `setup all` covers the first three.
    pub(crate) const EVERY: [Self; 7] = [
        Self::Codex,
        Self::Claude,
        Self::Cursor,
        Self::Gemini,
        Self::Copilot,
        Self::OpenCode,
        Self::Goose,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Cursor => "cursor",
            Self::Gemini => "gemini",
            Self::Copilot => "copilot",
            Self::OpenCode => "opencode",
            Self::Goose => "goose",
        }
    }

    /// Each client's own documented project skill directory. Copilot CLI reads
    /// `.github/skills`; Goose recommends the portable `.agents/skills`.
    fn skill_path(self, root: &Path) -> PathBuf {
        let directory = match self {
            Self::Copilot => ".github",
            Self::Goose => ".agents",
            _ => return root.join(format!(".{}/skills/foremerge/SKILL.md", self.name())),
        };
        root.join(directory).join("skills/foremerge/SKILL.md")
    }

    /// Where this client reads skills that apply to every repository.
    ///
    /// The coordination store lives in Git's common directory, so linked
    /// worktrees share it; a skill written into the working tree does not
    /// follow. Every `git worktree add` therefore produced a worktree that
    /// inherited the shared state and none of the instructions for using it.
    /// A user-level skill is installed once and covers both.
    ///
    /// Cursor has no user-level skills directory, so it stays repository-local.
    fn user_skill_path(self) -> Option<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        match self {
            Self::Claude | Self::Codex => {
                Some(home.join(format!(".{}/skills/foremerge/SKILL.md", self.name())))
            }
            // The others read user-level skills too, but setup has no tested
            // path for them, so they keep the repository copy.
            Self::Cursor | Self::Gemini | Self::Copilot | Self::OpenCode | Self::Goose => None,
        }
    }

    fn mcp_path(self, root: &Path) -> Option<PathBuf> {
        if client_formats::handles(self) {
            return client_formats::config_path(self, root);
        }
        self.mcp_relative_path().map(|relative| root.join(relative))
    }

    /// The project MCP file, relative to the checkout root. Codex has none: its
    /// registration lives in user-level configuration.
    fn mcp_relative_path(self) -> Option<&'static str> {
        match self {
            Self::Codex => None,
            Self::Claude => Some(".mcp.json"),
            Self::Cursor => Some(".cursor/mcp.json"),
            // Their files, names and precedence are in `client_formats`.
            Self::Gemini | Self::Copilot | Self::OpenCode | Self::Goose => None,
        }
    }

    fn executable(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Cursor => "cursor-agent",
            Self::Gemini => "gemini",
            Self::Copilot => "copilot",
            Self::OpenCode => "opencode",
            Self::Goose => "goose",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileInstall {
    pub path: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientInstallReport {
    pub client: String,
    pub skill: FileInstall,
    pub mcp: Option<FileInstall>,
    pub mcp_configured: bool,
    /// The binary the client's MCP entry launches once setup is done. Usually
    /// the binary that ran setup, but an existing entry naming another current
    /// installation is kept as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_command: Option<String>,
    pub next_step: Option<String>,
    pub warning: Option<String>,
    pub error: Option<String>,
}

struct McpOutcome {
    install: Option<FileInstall>,
    configured: bool,
    command: Option<String>,
    next_step: Option<String>,
    warning: Option<String>,
}

/// Human-readable scope label for the one setup write that lands outside the
/// repository: the Codex CLI stores MCP registrations in user-level
/// configuration rather than a project file.
pub const CODEX_MCP_SCOPE: &str = "Codex user-level configuration (codex mcp)";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientDiagnostic {
    pub client: String,
    pub client_available: bool,
    pub skill_path: String,
    pub skill_installed: bool,
    pub skill_current: bool,
    pub mcp_path: Option<String>,
    pub mcp_configured: bool,
    pub ready: bool,
    pub next_step: Option<String>,
    /// The binary the client's MCP entry launches, when it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_command: Option<String>,
    /// Set when that binary is not this one and reports another version, or
    /// when the client may not launch the entry setup wrote (another file it
    /// reads first defines `foremerge` too).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Problems with the project MCP file itself: a `--cwd` naming another
    /// checkout, or a generated file tracked by Git.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_config_warnings: Vec<String>,
}

/// One `foremerge` binary found where a shell or an MCP client could launch it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Installation {
    pub path: String,
    /// The version the binary reports, or `None` when it could not be run.
    pub version: Option<String>,
    /// Whether this is the binary currently running.
    pub this_binary: bool,
    /// Whether this is the npm package's launcher script for the binary
    /// currently running. It is not a second installation: it runs this one.
    #[serde(default)]
    pub npm_launcher: bool,
}

/// The names this crate installs its binary under: `foremerge`, and `fmg`, the
/// same program under a short name. Release archives and `cargo install` put
/// both in one directory from one build.
const BINARY_NAMES: [&str; 2] = ["foremerge", "fmg"];

/// Whether `file_name` is one of this crate's binaries as this platform names
/// executables. Windows appends `.exe` and compares file names without regard
/// to case, so `FOREMERGE.EXE` is the same file there; elsewhere the name is
/// exact.
fn is_foremerge_binary_name(file_name: &str) -> bool {
    BINARY_NAMES.iter().any(|name| {
        let expected = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        if cfg!(windows) {
            file_name.eq_ignore_ascii_case(&expected)
        } else {
            file_name == expected
        }
    })
}

/// The version of the binary at `path`, known only when it is this process's
/// own executable.
///
/// Diagnostics never run another binary to ask. A `foremerge` on `PATH` can be
/// anything, including a wrapper that ignores `--version` and starts a server,
/// which opens and so can migrate a ledger: exactly what diagnostics must never
/// do. Restricting to absolute `PATH` entries did not make that safe, because
/// repository-local tool directories are commonly absolute. Other installations
/// are reported by path with no version.
fn version_of(path: &Path, current_exe: &Path) -> (Option<String>, bool) {
    if paths_match(path, current_exe) {
        (Some(env!("CARGO_PKG_VERSION").to_string()), true)
    } else {
        (None, false)
    }
}

/// Every distinct `foremerge` binary on `PATH` or in the two directories the
/// documented installers use (`~/.local/bin` for install.sh, `~/.cargo/bin`
/// for cargo install), plus the running one.
///
/// Two installers put two binaries in two places, and `foremerge setup` pins
/// each client to whichever one ran it. Upgrading one way then leaves the
/// shell and the clients on different versions, and the newer one migrates the
/// ledger out from under the older.
pub fn installations(current_exe: &Path) -> Vec<Installation> {
    // Absolute entries only. A relative `PATH` entry resolves against this
    // process's working directory, which is a repository, so a `foremerge` in
    // repository content would be run.
    let mut directories: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|value| {
            std::env::split_paths(&value)
                .filter(|directory| directory.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        directories.push(home.join(".local").join("bin"));
        directories.push(home.join(".cargo").join("bin"));
    }
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME").map(PathBuf::from) {
        directories.push(cargo_home.join("bin"));
    }
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut found = Vec::new();
    let candidates = std::iter::once(
        current_exe
            .canonicalize()
            .unwrap_or_else(|_| current_exe.to_path_buf()),
    )
    .chain(directories.into_iter().flat_map(|directory| {
        launcher_names()
            .iter()
            .map(move |name| directory.join(name))
    }));
    for candidate in candidates {
        if !candidate.is_file() {
            continue;
        }
        let canonical = candidate
            .canonicalize()
            .unwrap_or_else(|_| candidate.clone());
        if seen.contains(&canonical) {
            continue;
        }
        let (mut version, this_binary) = version_of(&candidate, current_exe);
        let npm_launcher = !this_binary
            && npm_launcher_script(&canonical)
                .is_some_and(|script| launches_this_binary(&script, current_exe));
        seen.push(canonical);
        if npm_launcher {
            version = Some(env!("CARGO_PKG_VERSION").to_string());
        }
        found.push(Installation {
            path: candidate.to_string_lossy().into_owned(),
            version,
            this_binary,
            npm_launcher,
        });
    }
    found
}

/// The names a shell or client could launch Foremerge by from a `PATH`
/// directory. On Windows npm installs a `foremerge.cmd` shim rather than an
/// executable, so without it an npm installation there is never found.
fn launcher_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["foremerge.exe", "foremerge.cmd"]
    } else {
        &["foremerge"]
    }
}

/// The npm launcher script behind `candidate`, a canonical path found on
/// `PATH`, when it has the shape npm gives one.
///
/// On Unix npm links `bin/foremerge` to the package's `bin/foremerge.js`, so
/// the canonical path is the script itself. On Windows npm writes a
/// `foremerge.cmd` shim instead: a global install puts it in the prefix,
/// beside the prefix's `node_modules`, and a project install or an `npx` run
/// puts it in `node_modules\.bin`, which `npx` and npm scripts add to `PATH`.
/// The shim's text is never parsed or run: only the script at npm's fixed
/// location for that layout is considered, and [`launches_this_binary`] still
/// decides whether it is this installation's.
fn npm_launcher_script(candidate: &Path) -> Option<PathBuf> {
    let name = candidate.file_name()?.to_str()?;
    if name == "foremerge.js" {
        return Some(candidate.to_path_buf());
    }
    if !name.eq_ignore_ascii_case("foremerge.cmd") {
        return None;
    }
    let directory = candidate.parent()?;
    let packages = if directory
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(".bin"))
    {
        directory.parent()?.to_path_buf()
    } else {
        directory.join("node_modules")
    };
    packages
        .join("foremerge")
        .join("bin")
        .join("foremerge.js")
        .canonicalize()
        .ok()
}

/// Whether `launcher`, a canonical path found on `PATH`, is the npm
/// `foremerge` package's launcher for the binary running as `current_exe`.
///
/// npm puts a link to the package's `bin/foremerge.js` on `PATH`, and that
/// script runs the binary from a platform package such as
/// `foremerge-darwin-arm64`. Without this, every npm install reported its own
/// launcher as a second installation of unknown version. Nothing is run to
/// decide: the launcher's manifest must be the `foremerge` package at this
/// version, pin the running binary's platform package at this version, and
/// that platform package must be where Node resolves it from the launcher.
fn launches_this_binary(launcher: &Path, current_exe: &Path) -> bool {
    let version = env!("CARGO_PKG_VERSION");
    let manifest = |dir: &Path| -> Option<Value> {
        serde_json::from_str(&fs::read_to_string(dir.join("package.json")).ok()?).ok()
    };
    let Some(launcher_package) = launcher
        .file_name()
        .filter(|name| *name == "foremerge.js")
        .and_then(|_| launcher.parent())
        .filter(|bin| bin.file_name().is_some_and(|name| name == "bin"))
        .and_then(Path::parent)
    else {
        return false;
    };
    let Ok(binary) = current_exe.canonicalize() else {
        return false;
    };
    let Some(platform_package) = binary
        .parent()
        .filter(|bin| bin.file_name().is_some_and(|name| name == "bin"))
        .and_then(Path::parent)
    else {
        return false;
    };
    let Some(platform_name) = platform_package
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| name.starts_with("foremerge-"))
    else {
        return false;
    };
    let Some(launcher_manifest) = manifest(launcher_package) else {
        return false;
    };
    let pinned = launcher_manifest["name"] == "foremerge"
        && launcher_manifest["version"] == version
        && launcher_manifest["optionalDependencies"][platform_name] == version;
    let platform_matches = manifest(platform_package).is_some_and(|platform| {
        platform["name"] == platform_name && platform["version"] == version
    });
    // Node looks for a dependency in `node_modules` beside the requiring
    // package and then in each ancestor's, skipping directories that are
    // themselves named `node_modules`.
    let resolved = launcher_package
        .ancestors()
        .filter(|directory| {
            directory
                .file_name()
                .is_none_or(|name| name != "node_modules")
        })
        .any(|directory| directory.join("node_modules").join(platform_name) == platform_package);
    pinned && platform_matches && resolved
}

/// A warning for each other installation. Their versions are not checked,
/// because checking means running them, so every other copy is reported: a
/// shell and an MCP client can each launch a different one, and a newer build
/// migrates the ledger so an older one cannot open it.
pub fn installation_warnings(installations: &[Installation]) -> Vec<String> {
    let current = env!("CARGO_PKG_VERSION");
    let this_path = installations
        .iter()
        .find(|value| value.this_binary)
        .map_or("this binary", |value| value.path.as_str());
    installations
        .iter()
        .filter(|value| !value.this_binary && !value.npm_launcher)
        .map(|value| {
            format!(
                "Another foremerge is installed at {}, while {this_path} is {current}. Its version was not checked, because that would mean running it. A shell and an MCP client can each launch a different installation, and once a newer build has migrated the ledger an older one cannot open it. Keep one installation, or upgrade both the same way, then run `foremerge setup` so every client launches the one you kept.",
                value.path
            )
        })
        .collect()
}

/// When a client is configured to launch a different binary than this one, say
/// so: `doctor` otherwise describes this binary while the client runs another.
///
/// The configured command is compared, never run. Its version is reported only
/// when the path is one of the installations this process found for itself; a
/// command pointing anywhere else is named without a version, because the only
/// way to learn one would be to execute a program named by repository content.
fn launched_binary_warning(
    client: Client,
    command: &str,
    current_exe: &Path,
    installations: &[Installation],
) -> Option<String> {
    let path = Path::new(command);
    if !path.is_absolute() || !path.is_file() || paths_match(path, current_exe) {
        return None;
    }
    let known = installations
        .iter()
        .find(|installation| paths_match(Path::new(&installation.path), path));
    if known.is_some_and(|installation| {
        installation.version.as_deref() == Some(env!("CARGO_PKG_VERSION"))
    }) {
        // A second copy of this same version launches the same code.
        return None;
    }
    let described = match known.and_then(|installation| installation.version.as_deref()) {
        Some(version) => format!("Foremerge {version}"),
        None => "a binary this command did not run and cannot identify".to_string(),
    };
    Some(format!(
        "{} launches {command} ({described}), not this binary ({}, Foremerge {}). If that is the Foremerge you mean to keep, nothing needs to change. To have {} launch this binary instead, run `{} setup {} --force`{}, then restart the client.",
        client.name(),
        current_exe.display(),
        env!("CARGO_PKG_VERSION"),
        client.name(),
        shell_quoted(current_exe),
        client.name(),
        if client == Client::Codex {
            CODEX_REMOVE_FIRST
        } else {
            ""
        }
    ))
}

/// Setup keeps a current Codex registration even under --force, so the
/// registration has to go before setup can write another.
const CODEX_REMOVE_FIRST: &str = " (for codex, run `codex mcp remove foremerge` first: setup keeps a current Codex registration even with --force)";

/// A path as a shell needs it in a copied command: as is when it holds only
/// characters no shell treats specially, and quoted otherwise, with single
/// quotes on Unix and double quotes on Windows.
pub(crate) fn shell_quoted(path: &Path) -> String {
    let text = path.display().to_string();
    let plain = text.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '/' | '.' | '_' | '-' | ':' | '+')
            || (cfg!(windows) && c == '\\')
    });
    if plain {
        text
    } else if cfg!(windows) {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// Setup's warnings about which `foremerge` a shell runs and which one each
/// configured client launches, followed by one for every other installation.
///
/// Setup pins an absolute binary into each client it configures, and keeps an
/// existing entry that already names another current installation. A shell
/// runs whichever `foremerge` comes first on `PATH`. When the two differ, an
/// operator upgrades or runs one build while the clients launch another, and
/// the newer one migrates the ledger out from under the older. The paths are
/// compared, never run.
pub fn setup_installation_warnings(
    reports: &[ClientInstallReport],
    current_exe: &Path,
    installations: &[Installation],
    setup_client: &str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    // Paths a launch warning already names, so the generic warning below does
    // not report the same installation a second time.
    let mut named: Vec<PathBuf> = Vec::new();
    if let Some(shell) = shell_foremerge() {
        let mut launched: Vec<(PathBuf, Vec<&str>)> = Vec::new();
        for report in reports.iter().filter(|report| report.mcp_configured) {
            let Some(command) = report.mcp_command.as_deref().map(PathBuf::from) else {
                continue;
            };
            match launched
                .iter_mut()
                .find(|(existing, _)| paths_match(existing, &command))
            {
                Some((_, clients)) => clients.push(&report.client),
                None => launched.push((command, vec![&report.client])),
            }
        }
        for (command, clients) in launched {
            if runs_same_binary(&shell, &command, current_exe) {
                continue;
            }
            let describe = |path: &Path| {
                if paths_match(path, current_exe) {
                    format!(
                        "{} (this binary, Foremerge {})",
                        path.display(),
                        env!("CARGO_PKG_VERSION")
                    )
                } else {
                    path.display().to_string()
                }
            };
            let unrun: Vec<String> = [&shell, &command]
                .into_iter()
                .filter(|path| !paths_match(path, current_exe))
                .map(|path| path.display().to_string())
                .collect();
            let unverified = match unrun.as_slice() {
                [only] => format!("{only} was not run, so its version was not checked"),
                _ => "Neither was run, so their versions were not checked".to_string(),
            };
            let codex_first = if clients.contains(&Client::Codex.name()) {
                CODEX_REMOVE_FIRST
            } else {
                ""
            };
            // Neither binary is assumed to be the right one: either may be a
            // different build installed on purpose, so name both and the step
            // that keeps each.
            let launched_directory = command
                .parent()
                .map_or_else(|| command.display().to_string(), shell_quoted);
            warnings.push(format!(
                "`foremerge` on PATH resolves to {}, but {} will launch {}. {unverified}. A shell and the clients can then run different builds, and once a newer build has migrated the ledger an older one cannot open it. Decide which one to keep: either may be a different build you installed on purpose. To have the clients launch the one on PATH, run `{} setup {setup_client} --force`{codex_first}. To keep the one the clients launch, remove the other from PATH or put {launched_directory} ahead of it.",
                describe(&shell),
                clients.join(" and "),
                describe(&command),
                shell_quoted(&shell),
            ));
            named.push(shell.clone());
            named.push(command);
        }
    }
    let rest: Vec<Installation> = installations
        .iter()
        .filter(|installation| {
            installation.this_binary
                || !named
                    .iter()
                    .any(|path| paths_match(path, Path::new(&installation.path)))
        })
        .cloned()
        .collect();
    warnings.extend(installation_warnings(&rest));
    warnings
}

/// The file a shell runs for a bare `foremerge`: the first launcher name in an
/// absolute `PATH` entry. Only looked up, never run. Relative entries are
/// skipped for the same reason [`installations`] skips them.
fn shell_foremerge() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .flat_map(|directory| {
            launcher_names()
                .iter()
                .map(move |name| directory.join(name))
        })
        .find(|candidate| launchable(candidate))
}

/// Whether a shell would run `path`: a regular file, executable on Unix.
#[cfg(unix)]
fn launchable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Whether a shell would run `path`. Windows decides by extension, which
/// [`launcher_names`] already fixes.
#[cfg(not(unix))]
fn launchable(path: &Path) -> bool {
    path.is_file()
}

/// Whether running `shell` runs the same program as `command`: the same file,
/// or the npm launcher for this binary when `command` is this binary.
fn runs_same_binary(shell: &Path, command: &Path, current_exe: &Path) -> bool {
    if paths_match(shell, command) {
        return true;
    }
    let canonical = shell.canonicalize().unwrap_or_else(|_| shell.to_path_buf());
    paths_match(command, current_exe)
        && npm_launcher_script(&canonical)
            .is_some_and(|script| launches_this_binary(&script, current_exe))
}

pub fn install(
    root: &Path,
    start: &Path,
    clients: &[Client],
    foremerge_exe: &Path,
    force: bool,
    configure_mcp: bool,
    user_skill: bool,
) -> Vec<ClientInstallReport> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    clients
        .iter()
        .copied()
        .map(|client| {
            install_client(
                &root,
                start,
                client,
                foremerge_exe,
                force,
                configure_mcp,
                user_skill,
            )
        })
        .collect()
}

///
/// `start` is the directory the client would be started in: some clients
/// prefer configuration nearer to it than the checkout's root.
pub fn diagnose(
    root: &Path,
    start: &Path,
    clients: &[Client],
    current_exe: &Path,
    installations: &[Installation],
) -> Vec<ClientDiagnostic> {
    let checkout = Checkout::inspect(root);
    clients
        .iter()
        .copied()
        .map(|client| diagnose_client(root, start, &checkout, client, current_exe, installations))
        .collect()
}

/// The checkout a diagnosis describes, as Git sees it.
///
/// Every query here is read-only, and a query Git does not answer leaves its
/// field empty. A diagnosis reads an empty field as "unknown", so a Git
/// command that failed can never manufacture a warning.
struct Checkout {
    root: PathBuf,
    common_dir: Option<PathBuf>,
    /// This repository's other worktrees that have a working tree on disk.
    other_worktrees: Vec<PathBuf>,
}

impl Checkout {
    fn inspect(root: &Path) -> Checkout {
        let root = canonical(root);
        let common_dir = git_common_dir(&root);
        let other_worktrees = if common_dir.is_some() {
            worktree_paths(&root)
                .into_iter()
                .filter(|worktree| *worktree != root && worktree.is_dir())
                .collect()
        } else {
            Vec::new()
        };
        Checkout {
            root,
            common_dir,
            other_worktrees,
        }
    }

    /// Whether Git tracks `relative` in this checkout's index.
    fn tracks(&self, relative: &str) -> bool {
        git_query(&self.root, &["ls-files", "--cached", "--", relative])
            .is_some_and(|listing| !listing.trim().is_empty())
    }
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// A read-only Git query run in `directory`. `None` when Git did not answer.
fn git_query(directory: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The repository `directory` belongs to, as its canonical Git common
/// directory: the directory every worktree of one repository shares, and the
/// one its ledger lives in.
///
/// `rev-parse` reads no index and runs no hook or configured program, so it is
/// safe to ask about a directory named by repository content.
fn git_common_dir(directory: &Path) -> Option<PathBuf> {
    git_query(
        directory,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map(|value| canonical(Path::new(value.trim())))
    .filter(|value| !value.as_os_str().is_empty())
}

/// Every worktree of the repository at `root` that has a working tree, as
/// canonical paths, this one included. Bare entries have no working tree to
/// hold client configuration, so they are left out.
fn worktree_paths(root: &Path) -> Vec<PathBuf> {
    let Some(listing) = git_query(root, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };
    listing
        .split("\n\n")
        .filter_map(|block| {
            let mut path = None;
            for line in block.lines() {
                if let Some(value) = line.strip_prefix("worktree ") {
                    path = Some(PathBuf::from(value));
                } else if line == "bare" {
                    return None;
                }
            }
            path.map(|path| canonical(&path))
        })
        .collect()
}

/// Whether `root` holds any Foremerge configuration for `client`: its skill
/// file, or a `foremerge` entry in its project MCP file. Codex's MCP
/// registration is user-level, so for Codex only the skill is per checkout.
fn has_client_configuration(client: Client, root: &Path) -> bool {
    client.skill_path(root).is_file()
        || client
            .mcp_path(root)
            .is_some_and(|path| mcp_json_entry(&path).is_some())
}

/// The setup step for a worktree that has no configuration for `client` while
/// the repository has other worktrees. Setup configures only the checkout it
/// runs in, so a worktree created after setup gets nothing from it, and an
/// operator who set up another worktree has no reason to expect that.
fn worktree_setup_step(client: Client, checkout: &Checkout) -> Option<String> {
    if checkout.other_worktrees.is_empty() || has_client_configuration(client, &checkout.root) {
        return None;
    }
    let name = client.name();
    let configured: Vec<&PathBuf> = checkout
        .other_worktrees
        .iter()
        .filter(|worktree| has_client_configuration(client, worktree))
        .collect();
    let mut step = format!(
        "Run `foremerge setup {name}` from this worktree ({}). Setup configures only the checkout it runs in, so each worktree needs its own run",
        checkout.root.display()
    );
    match configured.as_slice() {
        [] => step.push('.'),
        [only] => step.push_str(&format!(
            ": {} has {name} configuration from setup run there, and this worktree has none.",
            only.display()
        )),
        [first, rest @ ..] => step.push_str(&format!(
            ": {} and {} other worktree(s) have {name} configuration from setup run there, and this worktree has none.",
            first.display(),
            rest.len()
        )),
    }
    Some(step)
}

/// Where the server a project MCP entry starts looks for its repository.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ServerDirectory {
    /// The directory the client itself runs in.
    Client,
    /// One the entry names, with `--cwd` in its arguments or with a `cwd`
    /// field of its own, which some clients start the server process in.
    Named { path: PathBuf, flag: bool },
    /// Neither: a `--cwd` or `cwd` no server can start with.
    Malformed,
}

/// Where `entry`'s server looks for its repository. A relative path is read
/// from `root`, where a client started in this checkout runs.
fn server_directory(entry: &Value, root: &Path) -> ServerDirectory {
    let process = match entry.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(cwd)) if !cwd.trim().is_empty() => Some(root.join(cwd)),
        Some(_) => return ServerDirectory::Malformed,
    };
    let flag = entry
        .get("args")
        .and_then(Value::as_array)
        .map_or(CwdArgument::Absent, |args| args_cwd(args));
    match (flag, process) {
        (CwdArgument::Malformed, _) => ServerDirectory::Malformed,
        (CwdArgument::Pinned(path), process) => ServerDirectory::Named {
            path: process.as_deref().unwrap_or(root).join(path),
            flag: true,
        },
        (CwdArgument::Absent, Some(path)) => ServerDirectory::Named { path, flag: false },
        (CwdArgument::Absent, None) => ServerDirectory::Client,
    }
}

/// Warnings about the project MCP file at `path` for `client`, beyond whether
/// its entry is current: a `--cwd` naming another checkout, and a generated
/// file committed to Git, which is how one checkout's paths reach another.
fn project_config_warnings(
    client: Client,
    path: &Path,
    entry: &Value,
    checkout: &Checkout,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let name = client.name();
    let directory = match server_directory(entry, &checkout.root) {
        ServerDirectory::Named { path, flag } => Some((path, flag)),
        ServerDirectory::Client | ServerDirectory::Malformed => None,
    };
    // Setup repairs the file it writes. Another one the client prefers is for
    // whoever wrote it.
    let repair = if client
        .mcp_path(&checkout.root)
        .is_some_and(|own| paths_match(&own, path))
    {
        format!("Run `foremerge setup {name} --force` from this checkout to point it here.")
    } else {
        "Point that entry here or remove it.".to_string()
    };
    if let Some((cwd, flag)) = &directory {
        if let Some(warning) = cwd_warning(name, path, cwd, *flag, checkout, &repair) {
            warnings.push(warning);
        }
    }
    let binary = entry
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| Path::new(command).is_absolute());
    // Only an absolute path reaches another clone as this checkout's. Judged
    // as written, because a relative one was resolved above.
    let checkout_cwd = directory
        .filter(|(_, flag)| {
            let written = if *flag {
                match entry
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|args| args_cwd(args))
                {
                    Some(CwdArgument::Pinned(path)) => Some(path),
                    _ => None,
                }
            } else {
                entry.get("cwd").and_then(Value::as_str).map(PathBuf::from)
            };
            written.is_some_and(|path| path.is_absolute())
        })
        .map(|(path, flag)| (path, if flag { "--cwd" } else { "cwd" }));
    let relative = path.parent().map(canonical).and_then(|parent| {
        let file = parent.join(path.file_name()?);
        let relative = file.strip_prefix(&checkout.root).ok()?;
        Some(relative.to_string_lossy().replace('\\', "/"))
    });
    if let Some(relative) = relative.as_deref().filter(|relative| {
        (binary.is_some() || checkout_cwd.is_some()) && checkout.tracks(relative)
    }) {
        let repair = format!(
            "Stop tracking it (`git rm --cached {relative}`) and ignore it, then run `foremerge setup {name}` in each checkout."
        );
        // A pinned `--cwd` binds every copy to one checkout's ledger. A pinned
        // binary alone does not: the server still serves the checkout the
        // client starts it in, and only fails where that path is missing.
        warnings.push(match checkout_cwd {
            Some((cwd, setting)) => format!(
                "{} is tracked by Git, and its foremerge entry starts the server with {setting} {}, one checkout on one machine. Every clone and worktree that checks it out starts a server bound to that checkout and its ledger, or one that fails to start where that path does not exist. {repair}",
                path.display(),
                cwd.display()
            ),
            None => format!(
                "{} is tracked by Git, and its foremerge entry launches {}, an absolute path on one machine. A clone where that path does not exist cannot start the server, and one where it holds another build runs that build. The server still serves whichever checkout the client starts it in. {repair}",
                path.display(),
                binary.unwrap_or_default()
            ),
        });
    }
    warnings
}

/// A warning when an entry's `--cwd` names a checkout other than this one.
///
/// Another repository is the worst case: its server reads and writes that
/// repository's ledger, so agents here coordinate with the wrong agents and
/// nobody here sees their work. Another worktree of this repository shares the
/// ledger, so it is milder, but the entry belongs to that worktree. A `--cwd`
/// that does not resolve at all is left to the stale-entry next step.
fn cwd_warning(
    name: &str,
    path: &Path,
    cwd: &Path,
    flag: bool,
    checkout: &Checkout,
    repair: &str,
) -> Option<String> {
    let setting = if flag { "--cwd" } else { "cwd" };
    if paths_match(cwd, &checkout.root) || !cwd.is_dir() {
        return None;
    }
    let ours = checkout.common_dir.as_ref()?;
    let theirs = git_common_dir(cwd)?;
    if theirs != *ours {
        return Some(format!(
            "{} starts the {name} MCP server with {setting} {}, which is a different repository (Git common directory {}). Agents here would read and write that repository's ledger, not this one's, so agents in this repository never see their work. {repair}",
            path.display(),
            cwd.display(),
            theirs.display()
        ));
    }
    let their_root = git_query(cwd, &["rev-parse", "--show-toplevel"])
        .map(|value| canonical(Path::new(value.trim())))?;
    if their_root == checkout.root {
        // A directory inside this checkout: not another worktree.
        return None;
    }
    Some(format!(
        "{} starts the {name} MCP server with {setting} {}, another worktree of this repository. It shares this repository's ledger, but the entry belongs to that worktree: it stops working when that worktree is moved or removed, and setup here will not replace it without --force. {repair}",
        path.display(),
        cwd.display()
    ))
}

#[allow(clippy::too_many_arguments)]
fn install_client(
    root: &Path,
    start: &Path,
    client: Client,
    foremerge_exe: &Path,
    force: bool,
    configure_mcp: bool,
    user_skill: bool,
) -> ClientInstallReport {
    // A user-level skill covers every repository and every linked worktree.
    // Clients without such a directory fall back to the repository copy rather
    // than inventing a path the client will never read.
    let skill_path = match user_skill.then(|| client.user_skill_path()).flatten() {
        Some(path) => path,
        None => client.skill_path(root),
    };
    let mut report = ClientInstallReport {
        client: client.name().to_string(),
        skill: FileInstall {
            path: skill_path.to_string_lossy().into_owned(),
            status: "failed".to_string(),
        },
        mcp: None,
        mcp_configured: false,
        mcp_command: None,
        next_step: None,
        warning: None,
        error: None,
    };
    let state = fs::read_to_string(&skill_path)
        .ok()
        .as_deref()
        .map(skill_state);
    let skill = match state {
        // Already this release's instructions. Leave the file exactly as it is,
        // so a source clone's tracked skill files are never rewritten just to
        // gain a stamp.
        Some(SkillState::Current) => Ok(FileInstall {
            path: skill_path.to_string_lossy().into_owned(),
            status: "unchanged".to_string(),
        }),
        // Upgrading Foremerge's own unedited file overwrites nothing the
        // operator wrote, so it does not require --force.
        state => write_managed(
            &skill_path,
            desired_skill().as_bytes(),
            force || state == Some(SkillState::Replaceable),
        ),
    };
    match skill {
        Ok(skill) => report.skill = skill,
        Err(error) => {
            report.error = Some(format!("{error:#}"));
            return report;
        }
    }
    match configure_client_mcp(root, start, client, foremerge_exe, force, configure_mcp) {
        Ok(outcome) => {
            report.mcp = outcome.install;
            report.mcp_configured = outcome.configured;
            report.mcp_command = outcome.command;
            report.next_step = outcome.next_step;
            report.warning = outcome.warning;
        }
        Err(error) => {
            report.error = Some(format!("{error:#}"));
        }
    }
    report
}

fn configure_client_mcp(
    root: &Path,
    start: &Path,
    client: Client,
    foremerge_exe: &Path,
    force: bool,
    configure_mcp: bool,
) -> Result<McpOutcome> {
    match client {
        Client::Codex => {
            if configure_mcp {
                configure_codex_mcp(root, foremerge_exe, force)
            } else {
                let (configured, command, warning) = match codex_mcp_entry() {
                    Ok(Some(entry)) if entry.registration() == CodexRegistration::Current => {
                        (true, entry.command, None)
                    }
                    Ok(_) => (false, None, None),
                    Err(error) => (
                        false,
                        None,
                        Some(format!("Could not probe the codex CLI: {error:#}")),
                    ),
                };
                Ok(McpOutcome {
                    install: None,
                    configured,
                    command,
                    next_step: (!configured).then(|| {
                        format!(
                            "Run `codex mcp add foremerge -- {} mcp` to enable Foremerge tools.",
                            foremerge_exe.display()
                        )
                    }),
                    warning,
                })
            }
        }
        Client::Claude | Client::Cursor => {
            let path = client.mcp_path(root).expect("project MCP path");
            let command = || {
                mcp_json_entry(&path)
                    .and_then(|entry| entry.get("command")?.as_str().map(str::to_string))
            };
            if configure_mcp {
                let change = merge_mcp_config(&path, root, foremerge_exe, force)?;
                Ok(McpOutcome {
                    install: Some(change),
                    configured: true,
                    command: command(),
                    next_step: None,
                    warning: None,
                })
            } else {
                let configured = mcp_json_configured(&path, root);
                Ok(McpOutcome {
                    install: None,
                    configured,
                    command: configured.then(command).flatten(),
                    next_step: (!configured)
                        .then(|| format!("Configure Foremerge in {}.", path.display())),
                    warning: None,
                })
            }
        }
        Client::Gemini | Client::Copilot | Client::OpenCode | Client::Goose => {
            let place = client_formats::Place { root, start };
            client_formats::configure(place, client, foremerge_exe, force, configure_mcp)
        }
    }
}

fn diagnose_client(
    root: &Path,
    start: &Path,
    checkout: &Checkout,
    client: Client,
    current_exe: &Path,
    installations: &[Installation],
) -> ClientDiagnostic {
    let skill_path = client.skill_path(root);
    let skill_installed = skill_path.is_file();
    // Unreadable or non-UTF-8 content is never Foremerge's own file, so it is
    // treated as edited and kept behind --force.
    let skill_state = skill_installed
        .then(|| fs::read_to_string(&skill_path).ok())
        .map(|text| text.as_deref().map_or(SkillState::Edited, skill_state));
    let skill_current = skill_state == Some(SkillState::Current);
    let mcp_path = client.mcp_path(root);
    // Codex keeps its registration in user-global configuration, so a present
    // entry pointing elsewhere needs --force and a message naming both
    // repositories. Project JSON entries only need the generic --force step.
    let mut mcp_command: Option<String> = None;
    let mut mcp_config_warnings = Vec::new();
    let mut format_warning: Option<String> = None;
    let (mcp_configured, mcp_probe_error, mcp_entry_stale) = match mcp_path.as_deref() {
        // Clients whose configuration Foremerge reads in the client's own
        // format, including Goose's user-level file, which has no project path.
        _ if client_formats::handles(client) => {
            let probe = client_formats::probe(client_formats::Place { root, start }, client);
            if let Some((path, entry)) = &probe.source {
                mcp_config_warnings = project_config_warnings(client, path, entry, checkout);
            }
            mcp_command = probe.command;
            format_warning = probe.warning;
            (probe.configured, probe.problem, probe.stale)
        }
        Some(path) => {
            if let Some(entry) = mcp_json_entry(path) {
                mcp_command = entry
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                mcp_config_warnings = project_config_warnings(client, path, &entry, checkout);
            }
            (
                mcp_json_configured(path, root),
                None,
                mcp_json_entry_stale(path, root),
            )
        }
        None => match codex_mcp_entry() {
            Ok(Some(entry)) => {
                mcp_command.clone_from(&entry.command);
                match entry.registration() {
                    CodexRegistration::Current => (true, None, false),
                    // Setup upgrades this form on its own, so a plain `setup
                    // codex` is the correct next step.
                    CodexRegistration::Upgradable => (false, None, false),
                    CodexRegistration::Foreign => (false, None, true),
                }
            }
            Ok(None) => (false, None, false),
            Err(error) => (false, Some(format!("{error:#}")), false),
        },
    };
    let warning = mcp_command
        .as_deref()
        .and_then(|command| launched_binary_warning(client, command, current_exe, installations));
    let warning = match (warning, format_warning) {
        (Some(launched), Some(format)) => Some(format!("{launched} {format}")),
        (launched, format) => launched.or(format),
    };
    // Setup refuses to replace managed content that differs from this release,
    // so offering a plain `setup` here would name a command that cannot
    // succeed. Report what actually blocks it and ask for --force instead.
    let mut blocked: Vec<&str> = Vec::new();
    if skill_state == Some(SkillState::Edited) {
        blocked.push("skill file");
    }
    if mcp_entry_stale {
        blocked.push(match client {
            Client::Codex => "Codex MCP registration",
            Client::Claude | Client::Cursor => "mcpServers.foremerge entry",
            other => client_formats::entry_label(other),
        });
    }
    let client_available = command_available(client.executable())
        || (client == Client::Cursor && command_available("cursor"));
    let ready = client_available && skill_current && mcp_configured;
    let next_step = if !client_available {
        Some(format!("Install the {} client.", client.name()))
    } else if let Some(error) = mcp_probe_error {
        Some(match client {
            Client::Codex => format!(
                "Could not probe the codex CLI ({error}); check that `codex` works, then run `foremerge doctor --client codex` again."
            ),
            // The other clients' probes word their own next step.
            _ => error,
        })
    } else if !blocked.is_empty() {
        Some(force_setup_step(client, &blocked))
    } else if !skill_current || !mcp_configured {
        Some(worktree_setup_step(client, checkout).unwrap_or_else(|| {
            format!(
                "Run `foremerge setup {}` from this repository.",
                client.name()
            )
        }))
    } else {
        None
    };
    ClientDiagnostic {
        client: client.name().to_string(),
        client_available,
        skill_path: skill_path.to_string_lossy().into_owned(),
        skill_installed,
        skill_current,
        mcp_path: mcp_path.map(|value| value.to_string_lossy().into_owned()),
        mcp_configured,
        ready,
        next_step,
        mcp_command,
        warning,
        mcp_config_warnings,
    }
}

fn merge_mcp_config(
    path: &Path,
    root: &Path,
    foremerge_exe: &Path,
    force: bool,
) -> Result<FileInstall> {
    let mut document = if path.exists() {
        let bytes =
            fs::read(path).with_context(|| format!("read MCP config {}", path.display()))?;
        serde_json::from_slice::<Value>(&bytes)
            .with_context(|| format!("INVALID_INPUT: parse MCP config {}", path.display()))?
    } else {
        json!({})
    };
    let object = document.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "INVALID_INPUT: MCP config must contain a JSON object: {}",
            path.display()
        )
    })?;
    let servers = object
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("INVALID_INPUT: mcpServers must be a JSON object"))?;
    let desired = json!({
        "command": foremerge_exe.to_string_lossy(),
        "args": ["--cwd", root.to_string_lossy(), "mcp"]
    });
    if let Some(existing) = servers.get("foremerge") {
        if existing == &desired {
            return Ok(FileInstall {
                path: path.to_string_lossy().into_owned(),
                status: "unchanged".to_string(),
            });
        }
        if !force {
            if mcp_entry_current(existing, root) {
                return Ok(FileInstall {
                    path: path.to_string_lossy().into_owned(),
                    status: "unchanged".to_string(),
                });
            }
            bail!(
                "ALREADY_EXISTS: {} already defines mcpServers.foremerge as {}; inspect it or rerun with --force to replace it with the absolute installed path",
                path.display(),
                serde_json::to_string(existing)
                    .unwrap_or_else(|_| "an unserializable entry".to_string())
            );
        }
    }
    servers.insert("foremerge".to_string(), desired);
    let mut encoded = serde_json::to_vec_pretty(&document)?;
    encoded.push(b'\n');
    write_managed(path, &encoded, true)
}

fn configure_codex_mcp(_root: &Path, foremerge_exe: &Path, force: bool) -> Result<McpOutcome> {
    if !command_available("codex") {
        return Ok(McpOutcome {
            install: None,
            configured: false,
            command: None,
            next_step: Some(format!(
                "Run `codex mcp add foremerge -- {} mcp` after installing Codex CLI.",
                foremerge_exe.display()
            )),
            warning: None,
        });
    }
    // A probe failure must abort configuration: treating it as "no entry" would
    // silently replace a registration this process could not even read.
    let existing = codex_mcp_entry()?;
    if let Some(entry) = &existing {
        match entry.registration() {
            CodexRegistration::Current if !force => {
                return Ok(McpOutcome {
                    install: Some(FileInstall {
                        path: CODEX_MCP_SCOPE.to_string(),
                        status: "unchanged".to_string(),
                    }),
                    configured: true,
                    command: entry.command.clone(),
                    next_step: None,
                    warning: None,
                });
            }
            // An explicit force also repoints a valid older installation.
            CodexRegistration::Current => {}
            // Foremerge's own pinned form. Replacing it frees Codex to serve
            // every repository, and destroys nothing an operator wrote.
            CodexRegistration::Upgradable => {}
            CodexRegistration::Foreign if !force => bail!(
                "ALREADY_EXISTS: Codex already defines a user-global `foremerge` MCP entry ({}); inspect it or rerun `foremerge setup codex --force` to replace it",
                entry.serialized()
            ),
            CodexRegistration::Foreign => {}
        }
        let mut remove = Command::new("codex");
        remove.args(["mcp", "remove", "foremerge"]);
        let output = run_bounded(remove)
            .map_err(|error| coded(error, "CHECK_FAILED", "run `codex mcp remove foremerge`"))?;
        if !output.success {
            bail!(
                "CHECK_FAILED: Codex could not replace the existing Foremerge MCP entry: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    // The Codex CLI has no atomic replace: the previous registration is
    // already gone at this point, so a failed add must say so and explain how
    // to restore it.
    let removed_note = existing.as_ref().map(|entry| {
        format!(
            "; note: the previous user-global registration ({}) was already removed; restore it with {}",
            entry.serialized(),
            entry.restore_command()
        )
    });
    // No --cwd: Codex spawns stdio servers in the directory it was launched
    // from, so one registration serves every repository.
    let mut add = Command::new("codex");
    add.args(["mcp", "add", "foremerge", "--"])
        .arg(foremerge_exe)
        .arg("mcp");
    let output = run_bounded(add).map_err(|error| {
        let error = coded(error, "CHECK_FAILED", "run `codex mcp add foremerge`");
        match removed_note.as_deref() {
            Some(note) => anyhow::anyhow!("{error:#}{note}"),
            None => error,
        }
    })?;
    if !output.success {
        bail!(
            "CHECK_FAILED: Codex could not register the Foremerge MCP server: {}{}",
            String::from_utf8_lossy(&output.stderr).trim(),
            removed_note.as_deref().unwrap_or("")
        );
    }
    let warning = existing
        .filter(|entry| matches!(entry.cwd, CwdArgument::Pinned(_)))
        .map(|entry| {
            let previous = match &entry.cwd {
                CwdArgument::Pinned(cwd) => cwd.display().to_string(),
                _ => "one repository".to_string(),
            };
            format!(
                "Codex was pinned to {previous} and is now portable: one registration serves every repository, resolved from the directory Codex is launched in."
            )
        });
    Ok(McpOutcome {
        install: Some(FileInstall {
            path: CODEX_MCP_SCOPE.to_string(),
            status: "written".to_string(),
        }),
        configured: true,
        command: Some(foremerge_exe.to_string_lossy().into_owned()),
        next_step: None,
        warning,
    })
}

/// The Codex CLI's `foremerge` MCP entry, as far as it can be recovered from
/// `codex mcp get` output. `command` is `None` when only the plain-text form
/// was parseable.
/// How Codex's recorded `foremerge` registration relates to the portable one
/// setup writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexRegistration {
    /// The portable form: resolves its repository from the spawn directory.
    Current,
    /// Foremerge's own earlier form, pinned to one repository with `--cwd`.
    Upgradable,
    /// Anything else, including a disabled or unreadable entry. Never replaced
    /// without --force.
    Foreign,
}

#[derive(Debug)]
struct CodexEntry {
    enabled: bool,
    command: Option<String>,
    cwd: CwdArgument,
}

impl CodexEntry {
    /// How this registration relates to the one setup would write.
    ///
    /// Codex stores MCP registrations in user-global configuration, so a
    /// registration that names a repository can only ever serve that one.
    /// Setup registers the portable form instead, which carries no `--cwd` and
    /// resolves the repository from the working directory Codex spawns it in,
    /// the way git resolves a repository from where it is run.
    fn registration(&self) -> CodexRegistration {
        // A disabled registration does not serve tools, and an entry whose
        // command Codex did not report cannot be verified. Neither is safe to
        // replace on Foremerge's own authority.
        if !self.enabled {
            return CodexRegistration::Foreign;
        }
        let Some(command) = self.command.as_deref() else {
            return CodexRegistration::Foreign;
        };
        if !command_resolves_to_foremerge(command) {
            return CodexRegistration::Foreign;
        }
        match self.cwd {
            // The pre-portable form Foremerge itself used to write. Replacing
            // it destroys nothing an operator authored, and leaving it in place
            // would keep Codex pinned to one repository.
            CwdArgument::Pinned(_) => CodexRegistration::Upgradable,
            CwdArgument::Absent => CodexRegistration::Current,
            // Present but unusable. Calling this current would report a
            // registration Codex refuses to start as healthy, and it is not
            // the pinned form either, so repairing it stays an explicit
            // operator decision rather than something setup does silently.
            CwdArgument::Malformed => CodexRegistration::Foreign,
        }
    }

    fn serialized(&self) -> String {
        format!(
            "command: {}, cwd: {}",
            self.command.as_deref().unwrap_or("unknown"),
            match &self.cwd {
                CwdArgument::Pinned(cwd) => cwd.display().to_string(),
                CwdArgument::Absent => "unset".to_string(),
                CwdArgument::Malformed => "present but empty".to_string(),
            }
        )
    }

    fn restore_command(&self) -> String {
        match (self.command.as_deref(), &self.cwd) {
            (Some(command), CwdArgument::Pinned(cwd)) => {
                format!(
                    "`codex mcp add foremerge -- {command} --cwd {} mcp`",
                    cwd.display()
                )
            }
            _ => {
                "`codex mcp add foremerge -- <foremerge binary> --cwd <repository> mcp`".to_string()
            }
        }
    }
}

/// The Codex CLI's recorded `foremerge` MCP entry. Returns `Ok(Some(_))` when
/// an entry exists, `Ok(None)` only when its absence is verifiable, and `Err`
/// when the codex CLI could not be read at all. Callers must never treat a
/// probe failure as absence: doing so would bypass the second-repository
/// refusal and silently overwrite another repository's registration.
fn codex_mcp_entry() -> Result<Option<CodexEntry>> {
    let mut json_probe = Command::new("codex");
    json_probe.args(["mcp", "get", "foremerge", "--json"]);
    if let Ok(output) = run_bounded(json_probe) {
        if output.success {
            let parsed = serde_json::from_slice::<Value>(&output.stdout)
                .ok()
                .as_ref()
                .and_then(parse_codex_entry);
            if let Some(entry) = parsed {
                return Ok(Some(entry));
            }
        }
    }
    let mut text_probe = Command::new("codex");
    text_probe.args(["mcp", "get", "foremerge"]);
    let output = run_bounded(text_probe).map_err(|error| {
        coded(
            error,
            "CHECK_FAILED",
            "read the Codex MCP registration with `codex mcp get foremerge`; check that the codex CLI works, then re-run setup",
        )
    })?;
    if output.success {
        let text = String::from_utf8_lossy(&output.stdout);
        let parsed = serde_json::from_str::<Value>(&text)
            .ok()
            .as_ref()
            .and_then(parse_codex_entry);
        if let Some(entry) = parsed {
            return Ok(Some(entry));
        }
        let cwd = cwd_argument(text.split_whitespace());
        // Plain output marks disabled registrations as "name (disabled)".
        return Ok(Some(CodexEntry {
            command: None,
            cwd,
            enabled: !text.contains("(disabled)"),
        }));
    }
    // `codex mcp get` reports a missing entry and a broken CLI the same way
    // (a nonzero exit), so absence is only verifiable through a successful
    // `codex mcp list` that does not name the entry.
    let mut list_probe = Command::new("codex");
    list_probe.args(["mcp", "list"]);
    let listed = run_bounded(list_probe).map_err(|error| {
        coded(
            error,
            "CHECK_FAILED",
            "confirm the Codex MCP registration state with `codex mcp list`; check that the codex CLI works, then re-run setup",
        )
    })?;
    if !listed.success {
        bail!(
            "CHECK_FAILED: `codex mcp get foremerge` and `codex mcp list` both failed ({}); check that the codex CLI works, then re-run setup",
            String::from_utf8_lossy(&listed.stderr).trim()
        );
    }
    let listing = String::from_utf8_lossy(&listed.stdout);
    let names_foremerge = listing
        .split(|character: char| {
            !(character.is_ascii_alphanumeric() || character == '_' || character == '-')
        })
        .any(|token| token == "foremerge");
    if names_foremerge {
        bail!(
            "CHECK_FAILED: Codex lists a `foremerge` MCP entry but `codex mcp get foremerge` could not read it; check that the codex CLI works, then re-run setup"
        );
    }
    Ok(None)
}

/// A `--cwd` carrying no value pins the registration to nothing. Reading it as
/// a path would make a malformed entry look like Foremerge's own pinned form
/// and so replaceable without --force. Reading it as *absent* is equally wrong
/// in the other direction: absent is the portable form setup writes, so the
/// entry would be reported as current when Codex will not start it at all.
fn parse_cwd(value: &str) -> CwdArgument {
    if value.trim().is_empty() {
        CwdArgument::Malformed
    } else {
        CwdArgument::Pinned(PathBuf::from(value))
    }
}

/// How a list of MCP server arguments sets `--cwd`, read the way the server's
/// own argument parser reads them: `--cwd PATH` and `--cwd=PATH` name the same
/// directory, and a `--cwd` with no value, or given twice, starts nothing.
///
/// Doctor's readiness and its wrong-checkout warning, setup's decision to keep
/// an existing entry, and the Codex probe all read `--cwd` here, so they cannot
/// disagree about one entry.
fn cwd_argument<'a>(args: impl IntoIterator<Item = &'a str>) -> CwdArgument {
    let mut args = args.into_iter();
    let mut found = None;
    while let Some(arg) = args.next() {
        let value = if arg == "--cwd" {
            // `--cwd` as the final argument has no value to take.
            let Some(value) = args.next() else {
                return CwdArgument::Malformed;
            };
            value
        } else if let Some(value) = arg.strip_prefix("--cwd=") {
            value
        } else {
            continue;
        };
        if found.is_some() {
            // The server's parser refuses `--cwd` given twice.
            return CwdArgument::Malformed;
        }
        found = Some(parse_cwd(value));
    }
    found.unwrap_or(CwdArgument::Absent)
}

/// [`cwd_argument`] over JSON arguments. A non-string argument reads as an
/// empty one, so a `--cwd` followed by one carries no value.
fn args_cwd(args: &[Value]) -> CwdArgument {
    cwd_argument(args.iter().map(|arg| arg.as_str().unwrap_or("")))
}

/// What an MCP entry's `--cwd` says about it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CwdArgument {
    /// No `--cwd` at all: the portable form, which resolves the repository
    /// from the directory the client spawns the server in.
    Absent,
    /// A `--cwd` naming a directory, which serves only that one repository.
    /// For Codex it is the pre-portable form Foremerge used to write.
    Pinned(PathBuf),
    /// A `--cwd` with no usable value, or given twice. The server refuses it,
    /// so the entry cannot serve anything.
    Malformed,
}

fn parse_codex_entry(value: &Value) -> Option<CodexEntry> {
    let object = find_command_object(value)?;
    let command = object
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_string);
    let cwd = object
        .get("args")
        .and_then(Value::as_array)
        .map_or(CwdArgument::Absent, |args| args_cwd(args));
    Some(CodexEntry {
        command,
        cwd,
        enabled: find_enabled_flag(value).unwrap_or(true),
    })
}

/// Codex reports `"enabled": false` for disabled registrations; the flag can
/// sit above the transport object, so search the whole value. Absence means
/// enabled, matching Codex versions that predate the flag.
fn find_enabled_flag(value: &Value) -> Option<bool> {
    match value {
        Value::Object(map) => map
            .get("enabled")
            .and_then(Value::as_bool)
            .or_else(|| map.values().find_map(find_enabled_flag)),
        Value::Array(items) => items.iter().find_map(find_enabled_flag),
        _ => None,
    }
}

fn find_command_object(value: &Value) -> Option<&Map<String, Value>> {
    match value {
        Value::Object(map) => {
            if map.get("command").is_some_and(Value::is_string) {
                return Some(map);
            }
            map.values().find_map(find_command_object)
        }
        Value::Array(items) => items.iter().find_map(find_command_object),
        _ => None,
    }
}

fn command_available(command: &str) -> bool {
    let mut probe = Command::new(command);
    probe.arg("--version");
    run_bounded(probe).is_ok_and(|output| output.success)
}

fn mcp_json_configured(path: &Path, root: &Path) -> bool {
    mcp_json_entry(path).is_some_and(|entry| mcp_entry_current(&entry, root))
}

/// The `mcpServers.foremerge` entry recorded in a project MCP file, if the file
/// exists, parses, and defines one.
fn mcp_json_entry(path: &Path) -> Option<Value> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value.get("mcpServers")?.get("foremerge").cloned())
}

/// The corrective step when setup would refuse to replace managed content that
/// differs from this release. Naming `--force` is what separates this from the
/// plain step: without it the suggested command fails with ALREADY_EXISTS.
fn force_setup_step(client: Client, blocked: &[&str]) -> String {
    format!(
        "Run `foremerge setup {} --force` from this repository: setup will not replace the existing {} without it.",
        client.name(),
        blocked.join(" and ")
    )
}

/// True when the project MCP file already defines `mcpServers.foremerge` but
/// the entry is not current for this repository. Setup refuses to replace such
/// an entry without --force, so the diagnostic must ask for --force rather than
/// a plain `setup`.
fn mcp_json_entry_stale(path: &Path, root: &Path) -> bool {
    mcp_json_entry(path).is_some_and(|entry| !mcp_entry_current(&entry, root))
}

/// True only for an entry that is verifiably current for this repository: its
/// command is an absolute path to an existing Foremerge binary, its last
/// argument is `mcp`, and any `--cwd` argument canonicalizes to `root`.
fn mcp_entry_current(entry: &Value, root: &Path) -> bool {
    let Some(command) = entry.get("command").and_then(Value::as_str) else {
        return false;
    };
    let Some(args) = entry.get("args").and_then(Value::as_array) else {
        return false;
    };
    if args.last().and_then(Value::as_str) != Some("mcp") || !args.iter().all(Value::is_string) {
        return false;
    }
    if !command_resolves_to_foremerge(command) {
        return false;
    }
    match server_directory(entry, root) {
        ServerDirectory::Client => true,
        ServerDirectory::Named { path, flag } => {
            paths_match(&path, root)
                // A process may start anywhere in the checkout and still find
                // this repository.
                || (!flag
                    && git_query(&path, &["rev-parse", "--show-toplevel"])
                        .is_some_and(|top| paths_match(Path::new(top.trim()), root)))
        }
        ServerDirectory::Malformed => false,
    }
}

fn command_resolves_to_foremerge(command: &str) -> bool {
    let path = Path::new(command);
    path.is_absolute()
        && path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(is_foremerge_binary_name)
        && path.is_file()
}

fn paths_match(left: &Path, right: &Path) -> bool {
    let left = left.canonicalize().unwrap_or_else(|_| left.to_path_buf());
    let right = right.canonicalize().unwrap_or_else(|_| right.to_path_buf());
    left == right
}

fn write_managed(path: &Path, content: &[u8], force: bool) -> Result<FileInstall> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                bail!(
                    "INVALID_INPUT: managed integration path must be a regular file: {}",
                    path.display()
                );
            }
            let existing = fs::read(path)?;
            if existing == content {
                return Ok(FileInstall {
                    path: path.to_string_lossy().into_owned(),
                    status: "unchanged".to_string(),
                });
            }
            if !force {
                bail!(
                    "ALREADY_EXISTS: {} already exists with different content; inspect it or rerun with --force",
                    path.display()
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(anyhow::Error::from(error))
                .with_context(|| format!("inspect {}", path.display()));
        }
    }
    let parent = path.parent().context("integration file parent")?;
    fs::create_dir_all(parent)?;
    // A replaced file keeps its mode. The rename would otherwise give a
    // private configuration file the umask default.
    let existing_permissions = fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());
    let temp_path = parent.join(format!(".foremerge-{}.tmp", Uuid::new_v4().simple()));
    let write_result = (|| -> Result<()> {
        let mut file = create_staging_file(&temp_path, existing_permissions.is_some())?;
        file.write_all(content)?;
        file.sync_all()?;
        if let Some(permissions) = existing_permissions {
            fs::set_permissions(&temp_path, permissions)?;
        }
        fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result?;
    Ok(FileInstall {
        path: path.to_string_lossy().into_owned(),
        status: "written".to_string(),
    })
}

/// Creates the file whose contents will be renamed into place. One that
/// `replaces` a file is readable by its owner alone until it takes that file's
/// mode, so the contents of a private file are never exposed on the way.
fn create_staging_file(path: &Path, replaces: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if replaces {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = replaces;
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_staged_replacement_is_private_before_anything_is_written_to_it() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let staged = temp.path().join("staged");
        create_staging_file(&staged, true).unwrap();
        assert_eq!(mode(&staged) & 0o077, 0, "{:o}", mode(&staged));

        // The replacement then has the mode of the file it replaces.
        for original in [0o600, 0o644] {
            let path = temp.path().join(format!("config-{original:o}"));
            fs::write(&path, "before").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(original)).unwrap();
            write_managed(&path, b"after", true).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"after");
            assert_eq!(mode(&path), original);
        }
    }

    /// The directory an entry names for its server, as the warnings read it.
    fn entry_cwd(entry: &Value) -> Option<PathBuf> {
        match server_directory(entry, Path::new("")) {
            ServerDirectory::Named { path, .. } => Some(path),
            ServerDirectory::Client | ServerDirectory::Malformed => None,
        }
    }

    fn executable_name() -> &'static str {
        if cfg!(windows) {
            "foremerge.exe"
        } else {
            "foremerge"
        }
    }

    /// Lay out an npm install the way npm does: the launcher package and its
    /// platform package, either hoisted side by side or nested under the
    /// launcher. Returns the launcher script and the platform binary.
    fn npm_layout(
        root: &Path,
        nested: bool,
        launcher_version: &str,
        pin: &str,
    ) -> (PathBuf, PathBuf) {
        let version = env!("CARGO_PKG_VERSION");
        let launcher = root.join("lib/node_modules/foremerge");
        let platform = if nested {
            launcher.join("node_modules/foremerge-test-platform")
        } else {
            root.join("lib/node_modules/foremerge-test-platform")
        };
        fs::create_dir_all(launcher.join("bin")).unwrap();
        fs::create_dir_all(platform.join("bin")).unwrap();
        fs::write(
            launcher.join("package.json"),
            json!({
                "name": "foremerge",
                "version": launcher_version,
                "optionalDependencies": { "foremerge-test-platform": pin }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(launcher.join("bin/foremerge.js"), "#!/usr/bin/env node\n").unwrap();
        fs::write(
            platform.join("package.json"),
            json!({ "name": "foremerge-test-platform", "version": version }).to_string(),
        )
        .unwrap();
        fs::write(platform.join("bin/foremerge"), "binary").unwrap();
        (
            launcher.join("bin/foremerge.js").canonicalize().unwrap(),
            platform.join("bin/foremerge"),
        )
    }

    #[test]
    fn the_npm_launcher_for_this_binary_is_not_a_second_installation() {
        let version = env!("CARGO_PKG_VERSION");
        for nested in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (launcher, binary) = npm_layout(temp.path(), nested, version, version);
            assert!(launches_this_binary(&launcher, &binary), "nested: {nested}");
        }
    }

    #[test]
    fn an_npm_launcher_that_does_not_pin_this_binary_is_still_reported() {
        let version = env!("CARGO_PKG_VERSION");
        let temp = tempfile::tempdir().unwrap();
        let (launcher, binary) = npm_layout(temp.path(), false, "0.0.1", version);
        assert!(
            !launches_this_binary(&launcher, &binary),
            "launcher version differs"
        );

        let temp = tempfile::tempdir().unwrap();
        let (launcher, binary) = npm_layout(temp.path(), false, version, "0.0.1");
        assert!(
            !launches_this_binary(&launcher, &binary),
            "platform pin differs"
        );

        // The same packages, but this binary is a copy Node would not resolve
        // from the launcher, so the launcher runs some other binary.
        let temp = tempfile::tempdir().unwrap();
        let (launcher, _) = npm_layout(temp.path(), false, version, version);
        let elsewhere = tempfile::tempdir().unwrap();
        let (_, other_binary) = npm_layout(elsewhere.path(), false, version, version);
        assert!(
            !launches_this_binary(&launcher, &other_binary),
            "unrelated binary"
        );

        // Not a launcher script at all.
        let temp = tempfile::tempdir().unwrap();
        let (_, binary) = npm_layout(temp.path(), false, version, version);
        let script = temp.path().join("lib/node_modules/foremerge/bin/other.js");
        fs::write(&script, "").unwrap();
        assert!(!launches_this_binary(
            &script.canonicalize().unwrap(),
            &binary
        ));
    }

    #[test]
    fn a_windows_npm_shim_leads_to_the_launcher_beside_it() {
        // npm's global layout on Windows: the shim in the prefix, packages in
        // the prefix's `node_modules`, the platform package hoisted beside
        // the launcher.
        let version = env!("CARGO_PKG_VERSION");
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().join("npm");
        let launcher = prefix.join("node_modules/foremerge");
        let platform = prefix.join("node_modules/foremerge-test-platform");
        fs::create_dir_all(launcher.join("bin")).unwrap();
        fs::create_dir_all(platform.join("bin")).unwrap();
        fs::write(
            launcher.join("package.json"),
            json!({
                "name": "foremerge",
                "version": version,
                "optionalDependencies": { "foremerge-test-platform": version }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(launcher.join("bin/foremerge.js"), "").unwrap();
        fs::write(
            platform.join("package.json"),
            json!({ "name": "foremerge-test-platform", "version": version }).to_string(),
        )
        .unwrap();
        fs::write(platform.join("bin/foremerge.exe"), "binary").unwrap();
        fs::write(prefix.join("foremerge.cmd"), "@ECHO off\r\n").unwrap();

        let shim = prefix.join("foremerge.cmd").canonicalize().unwrap();
        let script = npm_launcher_script(&shim).expect("the launcher beside the shim");
        assert_eq!(
            script,
            launcher.join("bin/foremerge.js").canonicalize().unwrap()
        );
        assert!(launches_this_binary(
            &script,
            &platform.join("bin/foremerge.exe")
        ));

        // A project install, or an `npx` run, which uses the same layout in
        // npm's cache: the shim in `node_modules\.bin`, the packages beside
        // that directory.
        let project = tempfile::tempdir().unwrap();
        let modules = project.path().join("node_modules");
        let launcher = modules.join("foremerge");
        let platform = modules.join("foremerge-test-platform");
        fs::create_dir_all(launcher.join("bin")).unwrap();
        fs::create_dir_all(platform.join("bin")).unwrap();
        fs::create_dir_all(modules.join(".bin")).unwrap();
        fs::write(
            launcher.join("package.json"),
            json!({
                "name": "foremerge",
                "version": version,
                "optionalDependencies": { "foremerge-test-platform": version }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(launcher.join("bin/foremerge.js"), "").unwrap();
        fs::write(
            platform.join("package.json"),
            json!({ "name": "foremerge-test-platform", "version": version }).to_string(),
        )
        .unwrap();
        fs::write(platform.join("bin/foremerge.exe"), "binary").unwrap();
        fs::write(modules.join(".bin/foremerge.cmd"), "@ECHO off\r\n").unwrap();
        let shim = modules.join(".bin/foremerge.cmd").canonicalize().unwrap();
        let script = npm_launcher_script(&shim).expect("the launcher beside .bin");
        assert_eq!(
            script,
            launcher.join("bin/foremerge.js").canonicalize().unwrap()
        );
        assert!(launches_this_binary(
            &script,
            &platform.join("bin/foremerge.exe")
        ));

        // A `foremerge.cmd` with no npm package beside it is some other
        // wrapper, so it stays a separate installation to warn about.
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("foremerge.cmd"), "").unwrap();
        let shim = other.path().join("foremerge.cmd").canonicalize().unwrap();
        assert_eq!(npm_launcher_script(&shim), None);
        assert_eq!(
            npm_launcher_script(Path::new("/usr/local/bin/foremerge")),
            None
        );
    }

    #[test]
    fn a_path_the_shell_would_split_is_quoted() {
        let plain = Path::new("/tmp/foremerge-demo-abc/repo");
        assert_eq!(shell_quoted(plain), "/tmp/foremerge-demo-abc/repo");
        if cfg!(windows) {
            assert_eq!(
                shell_quoted(Path::new("C:\\Temp Dir\\repo")),
                "\"C:\\Temp Dir\\repo\""
            );
        } else {
            assert_eq!(
                shell_quoted(Path::new("/tmp/with space/it's/repo")),
                "'/tmp/with space/it'\\''s/repo'"
            );
        }
    }

    /// Codex review of I-078: readiness, the wrong-checkout warning, setup's
    /// keep decision and the Codex probe read `--cwd` through one parser, so
    /// the joined form a server accepts is never ready in one and foreign in
    /// another.
    #[test]
    fn every_reader_takes_both_cwd_forms_and_the_same_malformed_values() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("own")).unwrap();
        let root = temp.path().join("own").canonicalize().unwrap();
        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        let exe = temp.path().join(executable_name());
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        let own = root.display().to_string();
        let foreign = other.display().to_string();
        let joined_own = format!("--cwd={own}");
        let joined_foreign = format!("--cwd={foreign}");
        let cases: [(Vec<Value>, CwdArgument, bool); 11] = [
            (vec![json!("mcp")], CwdArgument::Absent, true),
            (
                vec![json!("--cwd"), json!(own), json!("mcp")],
                CwdArgument::Pinned(root.clone()),
                true,
            ),
            (
                vec![json!(joined_own), json!("mcp")],
                CwdArgument::Pinned(root.clone()),
                true,
            ),
            (
                vec![json!("--cwd"), json!(foreign), json!("mcp")],
                CwdArgument::Pinned(other.clone()),
                false,
            ),
            (
                vec![json!(joined_foreign), json!("mcp")],
                CwdArgument::Pinned(other.clone()),
                false,
            ),
            (
                vec![json!("mcp"), json!("--cwd")],
                CwdArgument::Malformed,
                false,
            ),
            (
                vec![json!("--cwd="), json!("mcp")],
                CwdArgument::Malformed,
                false,
            ),
            (
                vec![json!("--cwd"), json!("  "), json!("mcp")],
                CwdArgument::Malformed,
                false,
            ),
            (
                vec![json!("--cwd"), json!(7), json!("mcp")],
                CwdArgument::Malformed,
                false,
            ),
            // The server's own parser refuses `--cwd` given twice, in any form.
            (
                vec![json!(joined_own), json!("--cwd"), json!(own), json!("mcp")],
                CwdArgument::Malformed,
                false,
            ),
            (
                vec![json!(joined_own), json!(joined_own), json!("mcp")],
                CwdArgument::Malformed,
                false,
            ),
        ];
        for (args, expected, current) in cases {
            assert_eq!(args_cwd(&args), expected, "{args:?}");
            let entry = json!({ "command": exe.display().to_string(), "args": args });
            // Readiness and setup's keep decision.
            assert_eq!(mcp_entry_current(&entry, &root), current, "{args:?}");
            // The wrong-checkout warning reads the same directory, or none.
            let named = match &expected {
                CwdArgument::Pinned(path) => Some(path.clone()),
                CwdArgument::Absent | CwdArgument::Malformed => None,
            };
            assert_eq!(entry_cwd(&entry), named, "{args:?}");
            // The Codex probe, as JSON and as plain text.
            assert_eq!(
                parse_codex_entry(&entry).expect("entry parses").cwd,
                expected,
                "{args:?}"
            );
            // Plain text cannot carry a blank or non-string argument.
            let textual = args
                .iter()
                .all(|arg| arg.as_str().is_some_and(|text| !text.trim().is_empty()));
            if textual {
                let text: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
                assert_eq!(cwd_argument(text.iter().copied()), expected, "{args:?}");
            }
        }
    }

    #[test]
    fn entry_cwd_reads_both_argument_forms_and_nothing_else() {
        let cwd = |args: Value| entry_cwd(&json!({ "command": "/bin/foremerge", "args": args }));
        assert_eq!(
            cwd(json!(["--cwd", "/repo", "mcp"])),
            Some(PathBuf::from("/repo"))
        );
        assert_eq!(
            cwd(json!(["--cwd=/repo", "mcp"])),
            Some(PathBuf::from("/repo"))
        );
        assert_eq!(cwd(json!(["mcp"])), None);
        // `--cwd` as the last argument has no value to take.
        assert_eq!(cwd(json!(["mcp", "--cwd"])), None);
        assert_eq!(entry_cwd(&json!({ "command": "/bin/foremerge" })), None);
    }

    #[test]
    fn installation_warnings_skip_the_npm_launcher() {
        let installations = vec![
            Installation {
                path: "/prefix/lib/node_modules/foremerge-x/bin/foremerge".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
                this_binary: true,
                npm_launcher: false,
            },
            Installation {
                path: "/prefix/bin/foremerge".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
                this_binary: false,
                npm_launcher: true,
            },
            Installation {
                path: "/home/user/.local/bin/foremerge".to_string(),
                version: None,
                this_binary: false,
                npm_launcher: false,
            },
        ];
        let warnings = installation_warnings(&installations);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("/home/user/.local/bin/foremerge"));
    }

    #[test]
    fn project_integrations_merge_without_clobbering_other_servers() {
        let temp = tempfile::tempdir().unwrap();
        let cursor_config = temp.path().join(".cursor/mcp.json");
        fs::create_dir_all(cursor_config.parent().unwrap()).unwrap();
        fs::write(
            &cursor_config,
            br#"{"mcpServers":{"existing":{"command":"existing"}},"custom":true}"#,
        )
        .unwrap();
        let reports = install(
            temp.path(),
            temp.path(),
            &[Client::Claude, Client::Cursor],
            Path::new("/usr/local/bin/foremerge"),
            false,
            true,
            false,
        );
        assert_eq!(reports.len(), 2);
        assert!(reports.iter().all(|report| report.error.is_none()));
        assert_eq!(
            fs::read_to_string(temp.path().join(".claude/skills/foremerge/SKILL.md")).unwrap(),
            desired_skill()
        );
        let cursor: Value = serde_json::from_slice(&fs::read(cursor_config).unwrap()).unwrap();
        assert_eq!(cursor["custom"], true);
        assert_eq!(cursor["mcpServers"]["existing"]["command"], "existing");
        assert_eq!(
            cursor["mcpServers"]["foremerge"]["command"],
            "/usr/local/bin/foremerge"
        );
        let second = install(
            temp.path(),
            temp.path(),
            &[Client::Claude, Client::Cursor],
            Path::new("/usr/local/bin/foremerge"),
            false,
            true,
            false,
        );
        assert!(
            second
                .iter()
                .all(|report| report.skill.status == "unchanged" && report.error.is_none())
        );
    }

    #[test]
    fn only_an_absolute_existing_foremerge_binary_is_verifiably_current() {
        // Bare and relative commands resolve in the MCP client's own PATH and
        // working directory, not this process's, so they are never blessed.
        assert!(!command_resolves_to_foremerge("foremerge"));
        assert!(!command_resolves_to_foremerge("target/debug/foremerge"));
        assert!(!command_resolves_to_foremerge("/nonexistent/foremerge"));
        let temp = tempfile::tempdir().unwrap();
        // Both installed names, as this platform spells them. Windows names
        // the release binaries `foremerge.exe` and `fmg.exe`, so a test that
        // used the bare name there would pass without modelling a real install.
        for name in BINARY_NAMES {
            let path = temp
                .path()
                .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
            fs::write(&path, b"#!/bin/sh\n").unwrap();
            assert!(
                command_resolves_to_foremerge(&path.to_string_lossy()),
                "{} must resolve",
                path.display()
            );
        }
        let other = temp.path().join("not-foremerge");
        fs::write(&other, b"#!/bin/sh\n").unwrap();
        assert!(!command_resolves_to_foremerge(&other.to_string_lossy()));
    }

    #[test]
    fn binary_names_follow_the_platform_convention() {
        for other in ["foremerge-old", "not-foremerge", "fmgx", "foremerge.sh", ""] {
            assert!(!is_foremerge_binary_name(other), "{other:?} must not match");
        }
        if cfg!(windows) {
            for name in ["foremerge.exe", "fmg.exe", "FOREMERGE.EXE", "Fmg.Exe"] {
                assert!(is_foremerge_binary_name(name), "{name:?} must match");
            }
            // Windows does not run a file without its extension.
            assert!(!is_foremerge_binary_name("foremerge"));
            assert!(!is_foremerge_binary_name("fmg"));
        } else {
            assert!(is_foremerge_binary_name("foremerge"));
            assert!(is_foremerge_binary_name("fmg"));
            // Unix file names are case-sensitive, and nothing installs an
            // `.exe` there.
            assert!(!is_foremerge_binary_name("Foremerge"));
            assert!(!is_foremerge_binary_name("foremerge.exe"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_is_not_hung_by_a_background_descendant_holding_the_pipes() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "echo probe-ok; sleep 30 & exit 0"]);
        let started = Instant::now();
        let output = run_bounded_with_timeout(command, Duration::from_secs(3)).unwrap();
        assert!(output.success);
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "probe-ok");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "capture must be bounded even when a descendant holds the pipes; took {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_kills_a_probe_that_exceeds_its_deadline() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let started = Instant::now();
        let error = run_bounded_with_timeout(command, Duration::from_secs(1)).unwrap_err();
        assert!(format!("{error:#}").starts_with("RESOURCE_LIMIT:"));
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "the deadline must bound the probe; took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_portable_codex_entry_is_current_and_a_pinned_one_upgrades() {
        // The form setup writes: no --cwd, so it serves whichever repository
        // Codex is launched in.
        let portable = serde_json::json!({
            "name": "foremerge",
            "enabled": true,
            "transport": { "command": "/usr/local/bin/foremerge", "args": ["mcp"] },
        });
        // command_resolves_to_foremerge requires the binary to exist, so point
        // at one that does.
        let temp = tempfile::tempdir().unwrap();
        let exe = temp.path().join(executable_name());
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        let mut entry = parse_codex_entry(&portable).expect("entry parses");
        entry.command = Some(exe.to_string_lossy().into_owned());
        assert_eq!(entry.registration(), CodexRegistration::Current);

        // Foremerge's earlier pinned form upgrades without --force.
        let pinned = CodexEntry {
            command: Some(exe.to_string_lossy().into_owned()),
            cwd: CwdArgument::Pinned(PathBuf::from("/somewhere/else")),
            enabled: true,
        };
        assert_eq!(pinned.registration(), CodexRegistration::Upgradable);
    }

    #[test]
    fn a_cwd_with_no_value_does_not_read_as_a_pinned_registration() {
        let temp = tempfile::tempdir().unwrap();
        let exe = temp.path().join(executable_name());
        fs::write(&exe, b"#!/bin/sh\n").unwrap();

        // A `--cwd` carrying no value pins the entry to nothing. Reading it as
        // Pinned("") would classify a malformed entry as Foremerge's own pinned
        // form, which setup replaces without --force. Absent is wrong the other
        // way: it is the portable form, so a registration Codex cannot start
        // would be reported as current and left alone.
        for empty in ["", "   "] {
            let json = serde_json::json!({
                "transport": {
                    "command": exe.to_string_lossy(),
                    "args": ["--cwd", empty, "mcp"],
                },
            });
            let entry = parse_codex_entry(&json).expect("entry parses");
            assert_eq!(
                entry.cwd,
                CwdArgument::Malformed,
                "an empty --cwd is neither a path nor the portable form: {empty:?}"
            );
            assert_eq!(
                entry.registration(),
                CodexRegistration::Foreign,
                "a registration Codex will not start must not be reported as current"
            );
        }

        // A real path still reads as pinned.
        let pinned = serde_json::json!({
            "transport": {
                "command": exe.to_string_lossy(),
                "args": ["--cwd", "/some/repo", "mcp"],
            },
        });
        let entry = parse_codex_entry(&pinned).expect("entry parses");
        assert_eq!(entry.cwd, CwdArgument::Pinned(PathBuf::from("/some/repo")));
        assert_eq!(entry.registration(), CodexRegistration::Upgradable);
    }

    #[test]
    fn disabled_unverifiable_or_foreign_codex_entries_need_force() {
        let temp = tempfile::tempdir().unwrap();
        let exe = temp.path().join(executable_name());
        fs::write(&exe, b"#!/bin/sh\n").unwrap();

        // A registration the operator disabled must not be silently re-added.
        let disabled = CodexEntry {
            command: Some(exe.to_string_lossy().into_owned()),
            cwd: CwdArgument::Absent,
            enabled: false,
        };
        assert_eq!(disabled.registration(), CodexRegistration::Foreign);

        // An entry whose command Codex did not report cannot be verified.
        let unverifiable = CodexEntry {
            command: None,
            cwd: CwdArgument::Absent,
            enabled: true,
        };
        assert_eq!(unverifiable.registration(), CodexRegistration::Foreign);

        // Someone else's `foremerge` entry pointing at a different program.
        let foreign = CodexEntry {
            command: Some("/usr/bin/env".to_string()),
            cwd: CwdArgument::Absent,
            enabled: true,
        };
        assert_eq!(foreign.registration(), CodexRegistration::Foreign);

        let no_flag = serde_json::json!({
            "transport": { "command": "foremerge", "args": [] },
        });
        assert!(parse_codex_entry(&no_flag).expect("entry parses").enabled);
    }

    #[test]
    fn a_foreign_codex_registration_is_reported_as_needing_force() {
        let step = force_setup_step(Client::Codex, &["Codex MCP registration"]);
        assert!(
            step.contains("`foremerge setup codex --force`"),
            "step must name --force: {step}"
        );
        assert!(
            step.contains("Codex MCP registration"),
            "step must name the Codex registration, not a project JSON entry: {step}"
        );
    }

    #[test]
    fn stale_managed_content_asks_for_force_and_names_what_blocks_setup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let path = root.join(".mcp.json");

        // An absent file and a current entry must not demand --force.
        assert!(!mcp_json_entry_stale(&path, &root));
        let exe = root.join(executable_name());
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "mcpServers": {
                    "foremerge": {
                        "command": exe.to_string_lossy(),
                        "args": ["--cwd", root.to_string_lossy(), "mcp"],
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            !mcp_json_entry_stale(&path, &root),
            "a current entry is replaced in place, so it must not demand --force"
        );

        // An entry pointing at another repository is refused without --force.
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "mcpServers": {
                    "foremerge": {
                        "command": exe.to_string_lossy(),
                        "args": ["--cwd", "/somewhere/else", "mcp"],
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(mcp_json_entry_stale(&path, &root));

        let step = force_setup_step(
            Client::Claude,
            &["skill file", "mcpServers.foremerge entry"],
        );
        assert!(
            step.contains("`foremerge setup claude --force`"),
            "step must name --force: {step}"
        );
        assert!(
            step.contains("skill file and mcpServers.foremerge entry"),
            "step must name every blocking artifact: {step}"
        );
    }

    #[test]
    fn installed_skill_carries_a_stamp_over_this_release_body() {
        let installed = desired_skill();
        assert_eq!(
            skill_body(&installed),
            skill_body(SKILL_CONTENT),
            "stamping must not alter the instructions themselves"
        );
        assert_eq!(
            skill_stamp_digest(&installed),
            Some(skill_digest(skill_body(SKILL_CONTENT)).as_str()),
            "the stamp must record the digest of the body it follows"
        );
        assert!(installed.contains(env!("CARGO_PKG_VERSION")));
        assert_eq!(
            skill_state(&installed),
            SkillState::Current,
            "the bytes setup writes must read back as current"
        );
        // Stamping is a fixed point. If a source clone's tracked file ever ends
        // up stamped, canonicalizing it must strip that stamp rather than nest
        // a second one inside the body.
        let body = skill_body(&installed);
        let restamped = format!(
            "{body}{SKILL_STAMP_PREFIX}version=9.9.9 sha256={} {SKILL_STAMP_SUFFIX}\n",
            skill_digest(body)
        );
        assert_eq!(skill_body(&restamped), skill_body(SKILL_CONTENT));
    }

    #[test]
    fn an_unedited_older_skill_upgrades_without_force() {
        let body = "# Foremerge\n\nOld instructions from an earlier release.\n";
        let stamped = format!(
            "{body}{SKILL_STAMP_PREFIX}version=0.0.1 sha256={} {SKILL_STAMP_SUFFIX}\n",
            skill_digest(body)
        );
        assert_eq!(skill_state(&stamped), SkillState::Replaceable);

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".claude/skills/foremerge/SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &stamped).unwrap();
        let reports = install(
            temp.path(),
            temp.path(),
            &[Client::Claude],
            Path::new("/usr/local/bin/foremerge"),
            false,
            false,
            false,
        );
        assert!(
            reports[0].error.is_none(),
            "an unedited older file must upgrade without --force: {:?}",
            reports[0].error
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), desired_skill());
    }

    #[test]
    fn an_edited_skill_still_requires_force() {
        let body = "# Foremerge\n\nOld instructions from an earlier release.\n";
        let edited = format!(
            "{body}A line the operator added.\n{SKILL_STAMP_PREFIX}version=0.0.1 sha256={} {SKILL_STAMP_SUFFIX}\n",
            skill_digest(body)
        );
        assert_eq!(
            skill_state(&edited),
            SkillState::Edited,
            "a body that no longer matches its own stamp was edited"
        );

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".claude/skills/foremerge/SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &edited).unwrap();
        let reports = install(
            temp.path(),
            temp.path(),
            &[Client::Claude],
            Path::new("/usr/local/bin/foremerge"),
            false,
            false,
            false,
        );
        assert!(
            reports[0]
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("ALREADY_EXISTS:")),
            "edited content must stay behind --force: {:?}",
            reports[0].error
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            edited,
            "the operator's file must be left byte-for-byte intact"
        );
    }

    #[test]
    fn an_unstamped_body_matching_this_release_is_left_alone() {
        // A source clone's tracked skill files carry no stamp. Setup must
        // recognize them as current rather than rewriting tracked content.
        assert_eq!(skill_state(SKILL_CONTENT), SkillState::Current);

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".claude/skills/foremerge/SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, SKILL_CONTENT).unwrap();
        let reports = install(
            temp.path(),
            temp.path(),
            &[Client::Claude],
            Path::new("/usr/local/bin/foremerge"),
            false,
            false,
            false,
        );
        assert!(reports[0].error.is_none());
        assert_eq!(reports[0].skill.status, "unchanged");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            SKILL_CONTENT,
            "an unstamped current body must not be rewritten"
        );
    }

    #[test]
    fn coded_preserves_typed_error_codes_through_context() {
        let wrapped = coded(
            anyhow::anyhow!("RESOURCE_LIMIT: codex did not finish within 10 seconds"),
            "CHECK_FAILED",
            "run `codex mcp add foremerge`",
        );
        assert_eq!(
            format!("{wrapped:#}"),
            "RESOURCE_LIMIT: run `codex mcp add foremerge`: codex did not finish within 10 seconds"
        );
        let fallback = coded(
            anyhow::anyhow!("no such file"),
            "CHECK_FAILED",
            "run `codex mcp add foremerge`",
        );
        assert!(format!("{fallback:#}").starts_with("CHECK_FAILED: "));
    }

    /// An unstamped file carries no provenance of its own, so content is the
    /// only evidence available. Matching nothing Foremerge ever shipped means
    /// somebody wrote it, and the README promises that survives an upgrade.
    #[test]
    fn an_unstamped_custom_skill_is_not_replaced_without_force() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".claude/skills/foremerge/SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "custom instructions").unwrap();
        assert_eq!(skill_state("custom instructions"), SkillState::Edited);
        let reports = install(
            temp.path(),
            temp.path(),
            &[Client::Claude],
            Path::new("foremerge"),
            false,
            false,
            false,
        );
        assert!(
            reports[0]
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("ALREADY_EXISTS:")),
            "unstamped custom content must stay behind --force: {:?}",
            reports[0].error
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "custom instructions",
            "an upgrade must not discard instructions somebody wrote"
        );

        // --force is how the operator says it may go.
        let forced = install(
            temp.path(),
            temp.path(),
            &[Client::Claude],
            Path::new("foremerge"),
            true,
            false,
            false,
        );
        assert!(forced[0].error.is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), desired_skill());
    }

    /// The pre-stamp installed base still has to upgrade cleanly: a file whose
    /// body is exactly what an earlier release shipped is provably untouched,
    /// so refreshing it is not an overwrite and must not demand --force.
    #[test]
    fn a_released_pre_stamp_skill_still_upgrades_in_place() {
        for digest in PRE_STAMP_SKILL_DIGESTS {
            assert_eq!(
                digest.len(),
                64,
                "a pre-stamp digest must be a full SHA-256: {digest}"
            );
        }
        let shipped = std::process::Command::new("git")
            .args(["show", "v0.1.0:.codex/skills/foremerge/SKILL.md"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output();
        let Ok(shipped) = shipped else { return };
        if !shipped.status.success() {
            return;
        }
        let body = String::from_utf8(shipped.stdout).expect("skill text is UTF-8");
        assert_eq!(
            skill_state(&body),
            SkillState::Replaceable,
            "the v0.1.0 body must still be recognised as Foremerge's own"
        );
    }
}
