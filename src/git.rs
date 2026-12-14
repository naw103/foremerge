use crate::exclusions;
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{LazyLock, mpsc};
use std::time::{Duration, Instant};

static DECLARATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)\b(?:fn|struct|enum|trait|class|interface|type|def|function|module)\s+([A-Za-z_][A-Za-z0-9_]*)",
    )
    .expect("valid declaration regex")
});

const MAX_HASH_BYTES: u64 = 512 * 1024 * 1024;

/// The variables that say which repository, worktree and index Git works on
/// (`git rev-parse --local-env-vars`, without the configuration ones). Git
/// sets some of them for a hook, so a Foremerge run from one inherits them.
pub const LOCATION_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_NAMESPACE",
];

/// The configuration variables an isolated Git leaves out as well.
const CONFIG_ENV: &[&str] = &["GIT_CONFIG", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"];

/// Paths an isolated Git reads in place of the user's configuration and
/// hooks. Neither needs to exist: Git reads a missing configuration file as
/// empty and finds no hooks in a missing directory.
#[derive(Debug, Clone)]
struct Isolation {
    no_config: PathBuf,
    no_hooks: PathBuf,
}

static ISOLATION: std::sync::RwLock<Option<Isolation>> = std::sync::RwLock::new(None);

/// Run every Git command this crate starts, until the guard is dropped,
/// without the user's global or system configuration, hooks, or
/// repository-locating environment.
///
/// `foremerge demo` uses it so that a global `core.fsmonitor` command, a
/// global hooks directory or a signing requirement cannot run during its
/// sandboxed scenario, in the commands the service runs as well as its own.
/// It works through each command's own environment and arguments, never the
/// process environment, but it applies to the whole process while held, so
/// it is for a process doing nothing else, such as `foremerge demo`.
pub fn isolate(no_config: PathBuf, no_hooks: PathBuf) -> IsolationGuard {
    if let Ok(mut slot) = ISOLATION.write() {
        *slot = Some(Isolation {
            no_config,
            no_hooks,
        });
    }
    IsolationGuard { _private: () }
}

/// Ends [`isolate`] when dropped.
#[must_use = "isolation ends when the guard is dropped"]
pub struct IsolationGuard {
    _private: (),
}

impl Drop for IsolationGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = ISOLATION.write() {
            *slot = None;
        }
    }
}

/// A `git` command, isolated while [`isolate`] is in effect. Every Git
/// command in this module starts here.
fn command() -> Command {
    let mut command = Command::new("git");
    let isolation = ISOLATION.read().ok().and_then(|slot| slot.clone());
    if let Some(isolation) = isolation {
        command
            .arg("-c")
            .arg(format!("core.hooksPath={}", isolation.no_hooks.display()))
            .arg("-c")
            .arg("core.fsmonitor=false")
            .arg("-c")
            .arg("commit.gpgsign=false")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &isolation.no_config)
            .env("GIT_TERMINAL_PROMPT", "0");
        for name in LOCATION_ENV.iter().chain(CONFIG_ENV) {
            command.env_remove(name);
        }
    }
    if OWN_LOCATION.get() {
        for name in LOCATION_ENV {
            command.env_remove(name);
        }
    }
    command
}

thread_local! {
    static OWN_LOCATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `work` with every Git command it starts on this thread finding its
/// repository from the directory it is given, whatever [`LOCATION_ENV`] this
/// process inherited. For reading a checkout that is not the one Foremerge
/// was started for.
pub fn ignoring_inherited_location<T>(work: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            OWN_LOCATION.set(self.0);
        }
    }
    let _restore = Restore(OWN_LOCATION.replace(true));
    work()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoContext {
    pub root: PathBuf,
    pub common_dir: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitSnapshot {
    pub root: PathBuf,
    pub common_dir: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub tree: Option<String>,
    pub dirty: bool,
    pub changed_files: Vec<String>,
    pub excluded_paths: Vec<String>,
    pub exclusion_ruleset_digest: String,
    pub diff_hash: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolInference {
    pub symbols: Vec<String>,
    pub truncated: bool,
    pub captured_bytes: usize,
    pub total_bytes: u64,
}

pub fn available() -> bool {
    command().arg("--version").output().is_ok()
}

/// Whether anything at or above `start` could make it a repository: a `.git`
/// directory or gitfile, or `GIT_DIR` in the environment.
///
/// This tells "not a repository" apart from "a repository Git refused to
/// open" (dubious ownership, a broken gitfile, unreadable metadata) without
/// parsing Git's messages, which follow the user's locale. A `false` here
/// means no answer exists; a `true` alongside a failed [`discover`] means Git
/// had one and refused it, and its own error says why.
pub fn repository_marker_exists(start: impl AsRef<Path>) -> bool {
    std::env::var_os("GIT_DIR").is_some()
        || start
            .as_ref()
            .ancestors()
            .any(|directory| std::fs::symlink_metadata(directory.join(".git")).is_ok())
}

pub fn discover(start: impl AsRef<Path>) -> Result<RepoContext> {
    let start = start.as_ref();
    let root = git_output(start, &["rev-parse", "--show-toplevel"]).with_context(|| {
        format!(
            "INVALID_INPUT: {} is not inside a Git worktree",
            start.display()
        )
    })?;
    let common = git_output(
        start,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .context("resolve Git common directory")?;
    let branch = git_output(start, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok();
    let head = git_output(start, &["rev-parse", "--verify", "HEAD"]).ok();
    Ok(RepoContext {
        root: PathBuf::from(root),
        common_dir: PathBuf::from(common),
        branch,
        head,
    })
}

pub fn resolve_database_path(start: impl AsRef<Path>, override_path: Option<&Path>) -> PathBuf {
    if let Some(path) = override_path {
        return absolutize(start.as_ref(), path);
    }
    match discover(start.as_ref()) {
        Ok(repo) => repo.common_dir.join("foremerge").join("state.sqlite3"),
        Err(_) => start.as_ref().join(".foremerge").join("state.sqlite3"),
    }
}

pub fn runtime_dir(start: impl AsRef<Path>) -> PathBuf {
    discover(start.as_ref())
        .map(|repo| repo.common_dir.join("foremerge"))
        .unwrap_or_else(|_| start.as_ref().join(".foremerge"))
}

fn absolutize(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

pub fn snapshot(worktree: impl AsRef<Path>) -> Result<GitSnapshot> {
    let worktree = worktree.as_ref();
    let repo = discover(worktree)?;
    let exclusions = exclusions::load_at(&exclusions::config_path(&repo.common_dir))?;
    let status = git_output_bytes(
        worktree,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    let fields = status
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .collect::<Vec<_>>();
    let mut changed_files = BTreeSet::new();
    let mut untracked_files = BTreeSet::new();
    let mut excluded_paths = BTreeSet::new();
    let mut index = 0;
    while index < fields.len() {
        let entry = fields[index];
        index += 1;
        if entry.len() < 3 {
            continue;
        }
        let status_code = &entry[..2];
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        if !path.is_empty() && status_code == b"??" && exclusions.excludes(&path) {
            excluded_paths.insert(path);
        } else if !path.is_empty() {
            changed_files.insert(path.clone());
            if status_code == b"??" {
                untracked_files.insert(path);
            }
        }
        if (status_code.contains(&b'R') || status_code.contains(&b'C')) && index < fields.len() {
            let original = String::from_utf8_lossy(fields[index]).into_owned();
            index += 1;
            if !original.is_empty() {
                changed_files.insert(original);
            }
        }
    }

    let mut digest = Sha256::new();
    let mut hashed_bytes = if repo.head.is_some() {
        hash_git_output(
            worktree,
            &["diff", "--no-ext-diff", "--no-textconv", "--binary", "HEAD"],
            &mut digest,
            "reduce or split the ChangeSet",
        )?
    } else {
        0
    };
    for file in &untracked_files {
        let path = worktree.join(file);
        digest.update(file.as_bytes());
        let metadata = std::fs::symlink_metadata(&path)
            .with_context(|| format!("inspect untracked path {}", path.display()))?;
        if metadata.file_type().is_symlink() {
            digest.update(b"symlink\0");
            let target = std::fs::read_link(&path)
                .with_context(|| format!("read untracked symlink {}", path.display()))?;
            hashed_bytes = hashed_bytes.saturating_add(target.as_os_str().len() as u64);
            if hashed_bytes > MAX_HASH_BYTES {
                bail!(
                    "RESOURCE_LIMIT: snapshot content exceeds {MAX_HASH_BYTES} bytes; ignore generated files before publishing"
                );
            }
            digest.update(target.to_string_lossy().as_bytes());
        } else if metadata.is_file() {
            if hashed_bytes.saturating_add(metadata.len()) > MAX_HASH_BYTES {
                bail!(
                    "RESOURCE_LIMIT: snapshot content exceeds {MAX_HASH_BYTES} bytes; ignore generated files before publishing"
                );
            }
            digest.update(b"file\0");
            let mut input = open_untracked_file(&path)?;
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let read = input
                    .read(&mut buffer)
                    .with_context(|| format!("read untracked file {}", path.display()))?;
                if read == 0 {
                    break;
                }
                hashed_bytes = hashed_bytes.saturating_add(read as u64);
                if hashed_bytes > MAX_HASH_BYTES {
                    bail!(
                        "RESOURCE_LIMIT: snapshot content exceeds {MAX_HASH_BYTES} bytes; ignore generated files before publishing"
                    );
                }
                digest.update(&buffer[..read]);
            }
        } else {
            digest.update(b"other\0");
        }
    }
    let diff_hash = format!("{:x}", digest.finalize());
    let tree = git_output(worktree, &["rev-parse", "HEAD^{tree}"]).ok();
    let fingerprint_material = format!(
        "{}|{}|{}|{}|{}|{}|{}",
        repo.common_dir.display(),
        repo.root.display(),
        repo.head.as_deref().unwrap_or("UNBORN"),
        tree.as_deref().unwrap_or("NO_TREE"),
        diff_hash,
        changed_files.iter().cloned().collect::<Vec<_>>().join("\0"),
        exclusions.digest,
    );
    let fingerprint = format!(
        "sha256:{:x}",
        Sha256::digest(fingerprint_material.as_bytes())
    );
    Ok(GitSnapshot {
        root: repo.root,
        common_dir: repo.common_dir,
        branch: repo.branch,
        head: repo.head,
        tree,
        dirty: !changed_files.is_empty(),
        changed_files: changed_files.into_iter().collect(),
        excluded_paths: excluded_paths.into_iter().collect(),
        exclusion_ruleset_digest: exclusions.digest,
        diff_hash,
        fingerprint,
    })
}

pub fn diff_files(worktree: impl AsRef<Path>) -> Result<Vec<String>> {
    Ok(snapshot(worktree)?.changed_files)
}

/// Whether the repository history is shallow. Commits at a shallow clone's
/// boundary are reported without parents even though the real history has
/// them, so a missing first parent in a shallow repository must not be
/// treated as a root commit.
pub fn is_shallow(worktree: impl AsRef<Path>) -> Result<bool> {
    Ok(
        git_output(worktree.as_ref(), &["rev-parse", "--is-shallow-repository"])
            .context("determine whether the repository is shallow")?
            == "true",
    )
}

/// The first parent of a commit, or `None` for a root commit. In a shallow
/// repository a `None` is ambiguous; check [`is_shallow`] before treating it
/// as a true root.
pub fn first_parent(worktree: impl AsRef<Path>, commit: &str) -> Result<Option<String>> {
    let line = git_output(
        worktree.as_ref(),
        &["rev-list", "--parents", "--max-count=1", commit],
    )
    .with_context(|| format!("INVALID_INPUT: resolve parents of commit '{commit}'"))?;
    Ok(line.split_whitespace().nth(1).map(str::to_string))
}

/// The empty tree object id in this repository's object format, used as the
/// diff base for a root commit.
pub fn empty_tree_id(worktree: impl AsRef<Path>) -> Result<String> {
    let output = command()
        .arg("-C")
        .arg(worktree.as_ref())
        .args(["hash-object", "-t", "tree", "--stdin"])
        .stdin(Stdio::null())
        .output()
        .context("run git hash-object")?;
    if !output.status.success() {
        bail!(
            "git hash-object failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// SHA-256 over the binary patch bytes of `git diff <base> <commit>`, bounded
/// by the same content budget as snapshot hashing.
pub fn diff_patch_hash(worktree: impl AsRef<Path>, base: &str, commit: &str) -> Result<String> {
    let mut digest = Sha256::new();
    hash_git_output(
        worktree.as_ref(),
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--binary",
            base,
            commit,
        ],
        &mut digest,
        "if the candidate is a merge commit, its default first-parent diff spans the entire merged-in branch, so pass --base-ref (HTTP/MCP: base_ref) with the true fork point; otherwise reduce or split the ChangeSet",
    )?;
    Ok(format!("{:x}", digest.finalize()))
}

/// The lines `git diff <base> [<commit>]` adds, with their place in the new
/// file. Without a commit the worktree's tracked files are compared. Bounded:
/// a very large diff is read only as far as the capture limit.
pub fn added_lines_with_places(
    worktree: impl AsRef<Path>,
    base: &str,
    commit: Option<&str>,
) -> Result<Vec<crate::engine::dependency::AddedLine>> {
    let mut args = vec![
        // Paths as they are, and one hunk per change, whatever the
        // configuration says.
        "-c",
        "core.quotePath=false",
        "-c",
        "diff.interHunkContext=0",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-prefix",
        "--no-renames",
        "--unified=0",
        base,
    ];
    args.extend(commit);
    let output = git_output_bytes_limited(worktree.as_ref(), &args)?;
    Ok(parse_added_lines(&String::from_utf8_lossy(&output.bytes)))
}

/// The paths a branch's own commits change between `base` and `head`, chosen
/// as [`own_added_lines`] chooses them.
pub fn own_changed_paths(
    worktree: impl AsRef<Path>,
    base: &str,
    head: &str,
    branch: Option<&str>,
) -> Result<Vec<String>> {
    let range = format!("{base}..{head}");
    let mut args = vec![
        "-c",
        "core.quotePath=false",
        "log",
        "--no-merges",
        "--format=",
        "--name-only",
        "--no-renames",
        range.as_str(),
    ];
    let (exclude, exclude_remote);
    if let Some(branch) = branch {
        exclude = format!("--exclude={branch}");
        exclude_remote = format!("--exclude=*/{branch}");
        args.extend([
            "--not",
            exclude.as_str(),
            "--branches",
            exclude_remote.as_str(),
            "--remotes",
        ]);
    }
    let output = git_output_bytes_limited(worktree.as_ref(), &args)?;
    let paths: BTreeSet<String> = String::from_utf8_lossy(&output.bytes)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    Ok(paths.into_iter().collect())
}

/// The lines a branch's own commits add between `base` and `head`: commits
/// that no other local or remote branch holds, merges left out. Code merged
/// in from the main line or from another agent's branch is not this work's.
/// Without a branch name every commit counts. Only lines still there at
/// `head` count, with their line numbers there.
pub fn own_added_lines(
    worktree: impl AsRef<Path>,
    base: &str,
    head: &str,
    branch: Option<&str>,
) -> Result<Vec<crate::engine::dependency::AddedLine>> {
    let Some(branch) = branch else {
        return added_lines_with_places(worktree, base, Some(head));
    };
    let range = format!("{base}..{head}");
    let exclude = format!("--exclude={branch}");
    let exclude_remote = format!("--exclude=*/{branch}");
    let args = [
        "-c",
        "core.quotePath=false",
        "-c",
        "diff.interHunkContext=0",
        "log",
        "--no-merges",
        "--format=",
        "--patch",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-prefix",
        "--no-renames",
        "--unified=0",
        range.as_str(),
        "--not",
        exclude.as_str(),
        "--branches",
        exclude_remote.as_str(),
        "--remotes",
    ];
    let output = git_output_bytes_limited(worktree.as_ref(), &args)?;
    // Each commit's patch also holds lines a later commit removed again. Only
    // what remains at `head` is the work's code, so the branch's own lines are
    // looked up in the diff from `base` to `head`, which also gives their
    // place in the final file.
    let own: std::collections::HashSet<(String, String)> =
        parse_added_lines(&String::from_utf8_lossy(&output.bytes))
            .into_iter()
            .map(|line| (line.file, line.text))
            .collect();
    Ok(added_lines_with_places(worktree, base, Some(head))?
        .into_iter()
        .filter(|line| own.contains(&(line.file.clone(), line.text.clone())))
        .collect())
}

fn parse_added_lines(diff: &str) -> Vec<crate::engine::dependency::AddedLine> {
    let mut found = Vec::new();
    let mut file: Option<String> = None;
    let mut next = 0_u64;
    // Lines still owed by the current hunk. Counting them is what tells an
    // added line that happens to start with `++ ` from a file header.
    let (mut removed, mut added) = (0_u64, 0_u64);
    for line in diff.lines() {
        if removed > 0 && line.starts_with('-') {
            removed -= 1;
        } else if added > 0 && line.starts_with('+') {
            if let Some(file) = &file {
                found.push(crate::engine::dependency::AddedLine {
                    file: file.clone(),
                    line: next,
                    text: line[1..].to_string(),
                });
            }
            added -= 1;
            next += 1;
        } else if let Some(path) = line.strip_prefix("+++ ") {
            file = (path != "/dev/null").then(|| path.trim_end_matches('\t').to_string());
        } else if let Some(header) = line.strip_prefix("@@ -") {
            let range = |text: &str| -> Option<(u64, u64)> {
                let (start, count) = text.split_once(',').unwrap_or((text, "1"));
                Some((start.parse().ok()?, count.parse().ok()?))
            };
            let mut parts = header.split_whitespace();
            let old = parts.next().and_then(range);
            let new = parts
                .next()
                .and_then(|part| part.strip_prefix('+'))
                .and_then(range);
            if let (Some((_, old_count)), Some((start, new_count))) = (old, new) {
                (removed, added, next) = (old_count, new_count, start);
            }
        }
    }
    found
}

#[cfg(unix)]
fn open_untracked_file(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| {
            format!(
                "open untracked file without following links {}",
                path.display()
            )
        })?;
    if !file.metadata()?.is_file() {
        bail!("untracked path is not a regular file: {}", path.display());
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_untracked_file(path: &Path) -> Result<File> {
    let file =
        File::open(path).with_context(|| format!("open untracked file {}", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("untracked path is not a regular file: {}", path.display());
    }
    Ok(file)
}

pub fn infer_symbols(worktree: impl AsRef<Path>) -> Result<Vec<String>> {
    Ok(infer_symbols_report(worktree)?.symbols)
}

pub fn infer_symbols_report(worktree: impl AsRef<Path>) -> Result<SymbolInference> {
    let worktree = worktree.as_ref();
    if discover(worktree)?.head.is_none() {
        return Ok(SymbolInference {
            symbols: Vec::new(),
            truncated: false,
            captured_bytes: 0,
            total_bytes: 0,
        });
    }
    let diff = git_output_bytes_limited(
        worktree,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--unified=0",
            "HEAD",
        ],
    )?;
    let diff_text = String::from_utf8_lossy(&diff.bytes);
    let mut symbols = BTreeSet::new();
    for line in diff_text.lines() {
        if !(line.starts_with('+') || line.starts_with('-'))
            || line.starts_with("+++")
            || line.starts_with("---")
        {
            continue;
        }
        for captures in DECLARATION_RE.captures_iter(line) {
            if let Some(name) = captures.get(1) {
                symbols.insert(name.as_str().to_string());
            }
        }
    }
    Ok(SymbolInference {
        symbols: symbols.into_iter().collect(),
        truncated: diff.truncated,
        captured_bytes: diff.bytes.len(),
        total_bytes: diff.total_bytes,
    })
}

pub fn verify_ref(worktree: impl AsRef<Path>, git_ref: &str) -> Result<String> {
    git_output(
        worktree.as_ref(),
        &["rev-parse", "--verify", &format!("{git_ref}^{{commit}}")],
    )
    .with_context(|| format!("INVALID_INPUT: Git ref '{git_ref}' does not resolve to a commit"))
}

/// Whether a name means a different commit in each worktree, such as `HEAD`,
/// `HEAD~2`, `@{-1}` or `ORIG_HEAD`, rather than one commit in the repository.
pub fn is_worktree_relative(git_ref: &str) -> bool {
    const PER_WORKTREE: [&str; 9] = [
        "HEAD",
        "FETCH_HEAD",
        "ORIG_HEAD",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
        "BISECT_HEAD",
        "AUTO_MERGE",
    ];
    let name = git_ref
        .split(['~', '^', '@', ':'])
        .next()
        .unwrap_or_default();
    name.is_empty()
        // Where file names ignore case, Git finds `head` too.
        || PER_WORKTREE
            .iter()
            .any(|relative| relative.eq_ignore_ascii_case(name))
        || ["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// A directory to read a repository's commits from when no particular worktree
/// will do: the main checkout, or the common directory itself when there is
/// none, as in a bare repository.
pub fn directory_for_commits(common_dir: &Path) -> PathBuf {
    let common_dir = path_for_git(common_dir);
    if let Some(parent) = common_dir.parent() {
        let shared = discover(parent).is_ok_and(|repo| {
            match (
                repo.common_dir.canonicalize(),
                common_dir.as_path().canonicalize(),
            ) {
                (Ok(found), Ok(wanted)) => found == wanted,
                _ => false,
            }
        });
        if shared {
            return parent.to_path_buf();
        }
    }
    common_dir
}

pub fn ensure_clean(worktree: impl AsRef<Path>) -> Result<()> {
    let snapshot = snapshot(worktree)?;
    if snapshot.dirty {
        bail!(
            "CHECK_FAILED: worktree {} is dirty; commit or discard changes before acceptance: {}",
            snapshot.root.display(),
            snapshot.changed_files.join(", ")
        );
    }
    // Excluded generated files are deliberately kept out of the fingerprint, so
    // they do not make the worktree dirty. They must still be gone before
    // acceptance: the validated tree contained them and the accepted commit
    // does not, so leaving them lets a candidate be accepted whose validation
    // depended on content that is not in the commit. Deleting them cannot
    // invalidate the ChangeSet, because their presence and content were
    // excluded from the fingerprint in the first place.
    if !snapshot.excluded_paths.is_empty() {
        bail!(
            "CHECK_FAILED: worktree {} still holds excluded generated files; remove them before acceptance (this does not change the fingerprint): {}",
            snapshot.root.display(),
            snapshot.excluded_paths.join(", ")
        );
    }
    Ok(())
}

pub fn create_accepted_ref(
    worktree: impl AsRef<Path>,
    changeset_id: &str,
    commit: &str,
) -> Result<String> {
    let ref_name = format!("refs/foremerge/accepted/{changeset_id}");
    let resolved = verify_ref(&worktree, commit)?;
    match git_output(worktree.as_ref(), &["update-ref", &ref_name, &resolved, ""]) {
        Ok(_) => {}
        Err(error) => {
            let existing = verify_ref(&worktree, &ref_name).ok();
            if existing.as_deref() != Some(resolved.as_str()) {
                return Err(error).with_context(|| format!("create accepted ref {ref_name}"));
            }
        }
    }
    Ok(ref_name)
}

/// How many commits `tip` has that `base` does not, counting only those that
/// change one of `paths` when any are given. Paths are taken literally, never
/// as pathspec magic or globs; a directory counts every file beneath it.
pub fn count_commits_since(
    worktree: impl AsRef<Path>,
    base: &str,
    tip: &str,
    paths: &[&str],
) -> Result<usize> {
    let range = format!("{base}..{tip}");
    let mut args = vec!["--literal-pathspecs", "rev-list", "--count", range.as_str()];
    if !paths.is_empty() {
        args.push("--");
        args.extend_from_slice(paths);
    }
    git_output(worktree.as_ref(), &args)?
        .parse()
        .context("parse git rev-list --count")
}

pub fn is_ancestor(worktree: impl AsRef<Path>, ancestor: &str, descendant: &str) -> Result<bool> {
    let output = command()
        .arg("-C")
        .arg(worktree.as_ref())
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .output()
        .context("run git merge-base --is-ancestor")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git merge-base failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// Where a commit can be found, seen from the work it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitReach {
    /// A tag, the main line, or a branch that holds no unmerged work.
    Landed,
    /// Only branches that hold unmerged work hold it: the branch the work was
    /// done on, other open work's branches, or fetched pull request refs. They
    /// are listed by name.
    Unmerged(Vec<String>),
    /// No branch, remote branch or tag holds it.
    Unreachable,
}

/// Branch names taken for a repository's main line, beside any remote's
/// default branch.
const MAIN_LINE_BRANCHES: [&str; 4] = ["main", "master", "trunk", "develop"];

/// Where a remote keeps the refs of pull or merge requests, when it is
/// configured to fetch them.
const REVIEW_REF_PREFIXES: [&str; 3] = ["pr/", "pull/", "merge-requests/"];

/// Whether a commit got further than branches that hold unmerged work.
///
/// Every commit on a branch contains the work committed there, so containment
/// alone reads a finished, unmerged branch as landed. `own` are the branches
/// the work was done on, and `unmerged` the branches other open work was
/// published from. Neither counts as a landing, nor does a fetched pull
/// request ref. A tag counts, and so does the main line: a remote's default
/// branch or a conventional name, so that work done directly on it has landed
/// once it is committed. In a repository with one branch and no remote, that
/// branch is the main line.
pub fn commit_reach(
    worktree: impl AsRef<Path>,
    commit: &str,
    own: &[String],
    unmerged: &[String],
) -> Result<CommitReach> {
    let worktree = worktree.as_ref();
    let refs = |args: &[&str]| -> Result<Vec<(String, String)>> {
        let mut command = vec!["for-each-ref", "--format=%(refname) %(symref)"];
        command.extend_from_slice(args);
        Ok(git_output(worktree, &command)?
            .lines()
            .map(|line| line.split_once(' ').unwrap_or((line, "")))
            .map(|(name, target)| (name.to_string(), target.trim().to_string()))
            .collect())
    };
    let remotes: Vec<String> = git_output(worktree, &["remote"])?
        .lines()
        .map(|name| format!("refs/remotes/{}/", name.trim()))
        .collect();
    // The branch a ref names, without its remote; `None` for a tag.
    let branch = |name: &str| -> Option<String> {
        if let Some(local) = name.strip_prefix("refs/heads/") {
            return Some(local.to_string());
        }
        let remote = name.strip_prefix("refs/remotes/")?;
        Some(
            remotes
                .iter()
                .filter_map(|prefix| name.strip_prefix(prefix.as_str()))
                // The longest remote name that fits, when one prefixes another.
                .min_by_key(|rest| rest.len())
                .unwrap_or(remote)
                .to_string(),
        )
    };
    let all = refs(&["refs/heads", "refs/remotes"])?;
    let is_alias =
        |name: &str, target: &str| name.starts_with("refs/remotes/") && !target.is_empty();
    let mut main_line: Vec<String> = MAIN_LINE_BRANCHES
        .iter()
        .map(|name| name.to_string())
        .collect();
    main_line.extend(
        all.iter()
            .filter(|(name, target)| is_alias(name, target))
            .filter_map(|(_, target)| branch(target)),
    );
    let branches: Vec<&String> = all
        .iter()
        .filter(|(name, target)| !is_alias(name, target))
        .map(|(name, _)| name)
        .collect();
    let only_branch = branches.len() == 1 && branches[0].starts_with("refs/heads/");
    let contains = format!("--contains={commit}");
    let holders: Vec<String> = refs(&[&contains, "refs/heads", "refs/remotes", "refs/tags"])?
        .into_iter()
        .filter(|(name, target)| !is_alias(name, target))
        .map(|(name, _)| name)
        .collect();
    if holders.is_empty() {
        return Ok(CommitReach::Unreachable);
    }
    let mut held_back = Vec::new();
    for holder in &holders {
        let Some(name) = branch(holder) else {
            return Ok(CommitReach::Landed);
        };
        let review = holder.starts_with("refs/remotes/")
            && REVIEW_REF_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix));
        let work = own.contains(&name) || unmerged.contains(&name);
        if main_line.contains(&name) || only_branch || !(review || work) {
            return Ok(CommitReach::Landed);
        }
        if !held_back.contains(&name) {
            held_back.push(name);
        }
    }
    Ok(CommitReach::Unmerged(held_back))
}

/// How a commit that is not a descendant of an accepted candidate was shown
/// to hold every change the candidate made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentContainment {
    /// The merge bases of the candidate and the landed commit. The candidate's
    /// changes are measured against each one.
    pub merge_bases: Vec<String>,
    /// How many distinct paths the candidate changed, all of which were found
    /// holding the candidate's change.
    pub paths_checked: usize,
    /// Paths where the landed commit holds the candidate's change and other
    /// changes besides, such as edits that landed on the target branch first.
    pub paths_with_other_changes: Vec<String>,
}

/// Why content containment could not be shown. Each variant is a refusal, not
/// a Git failure: the commit may still be the right one, but nothing here
/// proves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainmentRefusal {
    /// The landed commit is already in the candidate's own history.
    Predates,
    /// The two commits have no common history.
    NoMergeBase { shallow: bool },
    /// The candidate changes nothing relative to this merge base, so every
    /// commit would trivially "contain" it.
    NoChange { merge_base: String },
    /// These paths do not hold the candidate's change, each with the reason.
    Paths {
        merge_base: String,
        changed: usize,
        missing: Vec<(String, &'static str)>,
    },
}

impl ContainmentRefusal {
    /// What the caller can do next, in one sentence.
    pub fn remedy(&self) -> &'static str {
        match self {
            Self::Predates => {
                "Record the commit the work landed in, which comes after the accepted candidate."
            }
            Self::NoMergeBase { .. } => {
                "Record the commit in this repository's history that the work landed in."
            }
            Self::NoChange { .. } => {
                "An empty candidate can be recorded only through ancestry: record a commit that has the accepted commit in its history."
            }
            Self::Paths { .. } => {
                "Record the commit the work actually landed in, or, if what landed differs from what was accepted, publish and validate a revision for it."
            }
        }
    }
}

impl std::fmt::Display for ContainmentRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const SHOWN: usize = 10;
        match self {
            Self::Predates => write!(
                formatter,
                "it predates the accepted candidate (it is already in the candidate's own history)"
            ),
            Self::NoMergeBase { shallow } => {
                write!(
                    formatter,
                    "it shares no history with the accepted candidate"
                )?;
                if *shallow {
                    write!(
                        formatter,
                        "; this repository is shallow, so fetch more history and retry"
                    )?;
                }
                Ok(())
            }
            Self::NoChange { merge_base } => write!(
                formatter,
                "the accepted candidate makes no change relative to merge base {merge_base}, so content cannot show that it landed"
            ),
            Self::Paths {
                merge_base,
                changed,
                missing,
            } => {
                write!(
                    formatter,
                    "{} of the {changed} path(s) the candidate changed since merge base {merge_base} do not hold its change: ",
                    missing.len()
                )?;
                let shown = missing
                    .iter()
                    .take(SHOWN)
                    .map(|(path, reason)| format!("{path} ({reason})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(formatter, "{shown}")?;
                if missing.len() > SHOWN {
                    write!(formatter, ", and {} more", missing.len() - SHOWN)?;
                }
                Ok(())
            }
        }
    }
}

/// One side of a `git diff --raw` entry: a mode and an object id, or `None`
/// when the path is absent on that side.
type RawSide = Option<(String, String)>;

struct RawChange {
    /// The path exactly as Git stores it. Paths are bytes, not text, so two
    /// distinct non-UTF-8 names must never collapse into one key.
    path: Vec<u8>,
    old: RawSide,
    new: RawSide,
}

const ZERO_MODE: &str = "000000";
const MAX_RAW_DIFF_BYTES: usize = 64 * 1024 * 1024;
const MAX_COMPARED_BLOB_BYTES: usize = 64 * 1024 * 1024;
/// How much [`added_line_survival`] reads, and how long it goes on starting
/// new files, before it leaves the rest uncompared.
const MAX_SURVIVAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SURVIVAL_TIME: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether `landed` holds every change `candidate` made since their common
/// history, judged by content rather than ancestry.
///
/// This is for a landing that rewrote the candidate's commits: a squash merge
/// or a rebase merge. For each merge base of the two commits, every path the
/// candidate changed relative to that base must, at `landed`:
///
/// - be identical to the candidate's version, or
/// - for a regular file, already contain the candidate's change, meaning a
///   line-level three-way merge of the candidate's version into the landed
///   version (with the merge base's version as the common ancestor) is clean
///   and changes nothing. Other edits to the same file, such as entries that
///   landed on the target branch first, are allowed.
///
/// A deletion must be a deletion at `landed`, and a mode the candidate set
/// must be the mode at `landed`. Symbolic links and submodules count only
/// when they match exactly. A commit already in the candidate's history, and
/// a candidate that changes nothing, are refused outright, since content
/// would prove nothing about either.
///
/// The merge is Git's own `merge-file`, which reads no attributes, so a
/// repository's custom merge drivers cannot make a missing change look
/// present. Paths are compared without rename detection: a rename is a
/// deletion plus an addition, and both must have landed.
///
/// `Ok(Err(_))` is a refusal with its reason; `Err(_)` means Git itself failed.
pub fn content_containment(
    worktree: impl AsRef<Path>,
    candidate: &str,
    landed: &str,
) -> Result<std::result::Result<ContentContainment, ContainmentRefusal>> {
    let worktree = worktree.as_ref();
    if is_ancestor(worktree, landed, candidate)? {
        return Ok(Err(ContainmentRefusal::Predates));
    }
    let merge_bases = merge_bases(worktree, candidate, landed)?;
    if merge_bases.is_empty() {
        return Ok(Err(ContainmentRefusal::NoMergeBase {
            shallow: is_shallow(worktree)?,
        }));
    }
    let landed_differences: std::collections::BTreeMap<Vec<u8>, RawChange> =
        raw_diff(worktree, candidate, landed)?
            .into_iter()
            .map(|change| (change.path.clone(), change))
            .collect();
    let mut checked = BTreeSet::new();
    let mut with_other_changes = BTreeSet::new();
    let mut scratch = None;
    for merge_base in &merge_bases {
        let changes = raw_diff(worktree, merge_base, candidate)?;
        if changes.is_empty() {
            return Ok(Err(ContainmentRefusal::NoChange {
                merge_base: merge_base.clone(),
            }));
        }
        let mut missing = Vec::new();
        for change in &changes {
            checked.insert(change.path.clone());
            // Absent from the candidate-to-landed diff: identical at both.
            let Some(difference) = landed_differences.get(&change.path) else {
                continue;
            };
            // `difference.old` is the candidate's side, `.new` the landed one.
            let verdict = match (&change.new, &difference.new) {
                (None, None) => Ok(()),
                (None, Some(_)) => Err("still present; the candidate deleted it"),
                (Some(_), None) => Err("missing"),
                (Some((candidate_mode, candidate_blob)), Some((landed_mode, landed_blob))) => {
                    let mode_set_by_candidate = change
                        .old
                        .as_ref()
                        .is_none_or(|(base_mode, _)| base_mode != candidate_mode);
                    // First, before any blob comparison: a symbolic link's
                    // blob is its target text, so a link and a regular file
                    // can share an object id while reading as different
                    // things. Only the executable bit of a regular file may
                    // differ, and only when the candidate did not set it.
                    if entry_type(landed_mode) != entry_type(candidate_mode) {
                        Err("a different kind of entry (regular file, symbolic link or submodule)")
                    } else if landed_mode != candidate_mode && mode_set_by_candidate {
                        Err("different file mode")
                    } else if landed_blob == candidate_blob {
                        Ok(())
                    } else if !is_regular_file(candidate_mode) || !is_regular_file(landed_mode) {
                        Err("different, and not a regular file")
                    } else {
                        let base_blob = change
                            .old
                            .as_ref()
                            .filter(|(mode, _)| is_regular_file(mode))
                            .map(|(_, blob)| blob.as_str());
                        if scratch.is_none() {
                            scratch = Some(ScratchDir::create()?);
                        }
                        let directory = scratch.as_ref().expect("scratch directory");
                        line_merge_contains(
                            worktree,
                            &directory.path,
                            base_blob,
                            candidate_blob,
                            landed_blob,
                        )?
                    }
                }
            };
            match verdict {
                Ok(()) => {
                    if difference.new.is_some() {
                        with_other_changes.insert(change.path.clone());
                    }
                }
                Err(reason) => missing.push((display_path(&change.path), reason)),
            }
        }
        if !missing.is_empty() {
            return Ok(Err(ContainmentRefusal::Paths {
                merge_base: merge_base.clone(),
                changed: changes.len(),
                missing,
            }));
        }
    }
    Ok(Ok(ContentContainment {
        merge_bases,
        paths_checked: checked.len(),
        paths_with_other_changes: with_other_changes
            .iter()
            .map(|path| display_path(path))
            .collect(),
    }))
}

/// A Git path for messages and evidence. Non-UTF-8 bytes are shown as
/// U+FFFD; comparison always uses the exact bytes.
fn display_path(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

fn is_regular_file(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

/// What kind of tree entry a mode names. Two modes of one kind differ only in
/// the executable bit of a regular file.
fn entry_type(mode: &str) -> &str {
    match mode {
        "100644" | "100755" => "regular file",
        "120000" => "symbolic link",
        "160000" => "submodule",
        other => other,
    }
}

/// Whether the landed version of a regular file already holds the
/// candidate's change: the three-way line merge of the candidate's version
/// into it is clean and leaves it byte-for-byte unchanged.
fn line_merge_contains(
    worktree: &Path,
    scratch: &Path,
    base_blob: Option<&str>,
    candidate_blob: &str,
    landed_blob: &str,
) -> Result<std::result::Result<(), &'static str>> {
    let Some(landed) = blob_bytes(worktree, landed_blob)? else {
        return Ok(Err("too large to compare line by line"));
    };
    let Some(candidate) = blob_bytes(worktree, candidate_blob)? else {
        return Ok(Err("too large to compare line by line"));
    };
    let base = match base_blob {
        Some(blob) => match blob_bytes(worktree, blob)? {
            Some(bytes) => bytes,
            None => return Ok(Err("too large to compare line by line")),
        },
        None => Vec::new(),
    };
    let landed_path = scratch.join("landed");
    let base_path = scratch.join("base");
    let candidate_path = scratch.join("candidate");
    std::fs::write(&landed_path, &landed).context("write landed version for comparison")?;
    std::fs::write(&base_path, &base).context("write merge base version for comparison")?;
    std::fs::write(&candidate_path, &candidate)
        .context("write candidate version for comparison")?;
    // `merge-file` exits with the number of conflicts, or a negative status
    // for an error such as a binary input. Only a clean merge can show
    // containment, so every other status is a refusal.
    let output = command()
        .arg("-C")
        .arg(worktree)
        .args(["merge-file", "-p", "-q"])
        .arg(&landed_path)
        .arg(&base_path)
        .arg(&candidate_path)
        .stdin(Stdio::null())
        .output()
        .context("run git merge-file")?;
    Ok(match output.status.code() {
        Some(0) if output.stdout == landed => Ok(()),
        Some(0) => Err("lacks the candidate's change"),
        Some(1..=127) => Err("conflicts with the candidate's change"),
        _ => Err("different, and could not be compared line by line"),
    })
}

/// A private directory for the three files a line merge compares, removed
/// when dropped.
struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn create() -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "foremerge-containment-{}",
            uuid::Uuid::new_v4().simple()
        ));
        // The files compared here are repository source, so the directory is
        // private to the owner on a shared machine.
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&path)
            .with_context(|| format!("create comparison directory {}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A blob's bytes, or `None` when it is over the comparison budget.
fn blob_bytes(worktree: &Path, blob: &str) -> Result<Option<Vec<u8>>> {
    match git_output_bounded(
        worktree,
        &["cat-file", "blob", blob],
        MAX_COMPARED_BLOB_BYTES,
    )? {
        Bounded::Complete(bytes) => Ok(Some(bytes)),
        Bounded::Exceeded => Ok(None),
    }
}

/// Every merge base of two commits; empty when they share no history.
fn merge_bases(worktree: &Path, first: &str, second: &str) -> Result<Vec<String>> {
    let output = command()
        .arg("-C")
        .arg(worktree)
        .args(["merge-base", "--all", first, second])
        .output()
        .context("run git merge-base --all")?;
    match output.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(str::to_string)
            .collect()),
        Some(1) if output.stdout.is_empty() => Ok(Vec::new()),
        _ => bail!(
            "git merge-base --all failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// Every path that differs between `from` and `to`, from the repository root,
/// with the same pinned options as `raw_diff`. There is no rename detection,
/// so a renamed file is listed under its old path and its new path. `from` may
/// be a tree, such as the empty tree for a root commit. Non-UTF-8 bytes in a
/// path are replaced, so use this for reporting, not for addressing content.
pub fn changed_paths(worktree: impl AsRef<Path>, from: &str, to: &str) -> Result<Vec<String>> {
    Ok(raw_diff(worktree.as_ref(), from, to)?
        .into_iter()
        .map(|change| String::from_utf8_lossy(&change.path).into_owned())
        .collect())
}

/// The paths that differ between two commits, each with its mode and object id
/// on both sides. Every option that configuration could otherwise change is
/// pinned: `diff.renames` (`--no-renames`), `diff.relative` and the current
/// directory (`--no-relative`, so paths are always from the repository root and
/// never filtered to a subdirectory), `diff.ignoreSubmodules`
/// (`--ignore-submodules=none`), `core.abbrev` (`--no-abbrev`), and external
/// diff and text conversion drivers. `-z` keeps every byte of a path,
/// newlines included.
fn raw_diff(worktree: &Path, from: &str, to: &str) -> Result<Vec<RawChange>> {
    let bytes = match git_output_bounded(
        worktree,
        &[
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--no-ext-diff",
            "--no-textconv",
            "--no-relative",
            "--ignore-submodules=none",
            from,
            to,
            "--",
        ],
        MAX_RAW_DIFF_BYTES,
    )? {
        Bounded::Complete(bytes) => bytes,
        Bounded::Exceeded => bail!(
            "RESOURCE_LIMIT: the path list between {from} and {to} exceeds {MAX_RAW_DIFF_BYTES} bytes"
        ),
    };
    let mut fields = bytes.split(|byte| *byte == 0);
    let mut changes = Vec::new();
    while let Some(header) = fields.next() {
        if header.is_empty() {
            continue;
        }
        let header = String::from_utf8_lossy(header);
        let path = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("git diff --raw entry without a path: {header}"))?;
        let path = path.to_vec();
        let parts: Vec<&str> = header.trim_start_matches(':').split(' ').collect();
        let [old_mode, new_mode, old_id, new_id, _status] = parts.as_slice() else {
            bail!("unexpected git diff --raw entry: {header}");
        };
        let side = |mode: &str, object: &str| {
            (mode != ZERO_MODE).then(|| (mode.to_string(), object.to_string()))
        };
        changes.push(RawChange {
            path,
            old: side(old_mode, old_id),
            new: side(new_mode, new_id),
        });
    }
    Ok(changes)
}

/// One file in which `landed` lacks lines the candidate added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedFile {
    pub path: String,
    pub lines_added: usize,
    pub lines_missing: usize,
    /// The path is absent from `landed`.
    pub absent: bool,
}

/// Whether the lines a candidate added since its base are still in a landed
/// commit. See [`added_line_survival`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddedLineSurvival {
    /// Paths the candidate changed and left as regular files.
    pub files_checked: usize,
    pub dropped: Vec<DroppedFile>,
    /// Paths that were not compared: binary, over a budget, or not a regular
    /// file at `landed`.
    pub not_compared: Vec<String>,
}

/// Whether every line `candidate` added relative to `base` is still in
/// `landed`, counted per file as a multiset.
///
/// A line is added when the candidate's version of a file holds more copies
/// of it than the base's version did, and present when the landed version
/// holds at least as many copies as were added. So a line moved within a file
/// is not an addition, and dropping one copy of a line that also appears
/// elsewhere in the landed file (a closing brace, say) goes unnoticed; the
/// check never blames the candidate for other edits to lines it did not add.
/// Lines are compared after `normalize_line`, which makes whitespace-only
/// differences irrelevant, and blank lines are not counted.
///
/// Paths are compared without rename detection and only as regular files. A
/// path identical at both commits holds everything by construction and is not
/// read. Blobs are read through one `git cat-file --batch` process.
pub fn added_line_survival(
    worktree: impl AsRef<Path>,
    base: &str,
    candidate: &str,
    landed: &str,
) -> Result<AddedLineSurvival> {
    let worktree = worktree.as_ref();
    let changes = raw_diff(worktree, base, candidate)?;
    let landed_differences: std::collections::BTreeMap<Vec<u8>, RawChange> =
        raw_diff(worktree, candidate, landed)?
            .into_iter()
            .map(|change| (change.path.clone(), change))
            .collect();
    let mut survival = AddedLineSurvival::default();
    let mut reader: Option<BlobReader> = None;
    let started = std::time::Instant::now();
    for change in &changes {
        let Some((candidate_mode, candidate_blob)) = &change.new else {
            continue;
        };
        if !is_regular_file(candidate_mode) {
            continue;
        }
        survival.files_checked += 1;
        // Absent from the candidate-to-landed diff: identical at both.
        let Some(difference) = landed_differences.get(&change.path) else {
            continue;
        };
        let path = display_path(&change.path);
        // The check is advice given while the caller waits, so it stops at a
        // budget and names what it did not get to.
        if started.elapsed() > MAX_SURVIVAL_TIME
            || reader
                .as_ref()
                .is_some_and(|reader| reader.read > MAX_SURVIVAL_BYTES)
        {
            survival.not_compared.push(path);
            continue;
        }
        if reader.is_none() {
            reader = Some(BlobReader::start(worktree)?);
        }
        let blobs = reader.as_mut().expect("blob reader");
        let Some(candidate_text) = blobs.text(candidate_blob)? else {
            survival.not_compared.push(path);
            continue;
        };
        let base_text = match change
            .old
            .as_ref()
            .filter(|(mode, _)| is_regular_file(mode))
        {
            Some((_, blob)) => match blobs.text(blob)? {
                Some(text) => text,
                None => {
                    survival.not_compared.push(path);
                    continue;
                }
            },
            None => Vec::new(),
        };
        let added = added_lines(&base_text, &candidate_text);
        if added.is_empty() {
            continue;
        }
        let (landed_counts, absent) = match &difference.new {
            None => (std::collections::HashMap::new(), true),
            Some((mode, blob)) if is_regular_file(mode) => match blobs.text(blob)? {
                Some(text) => (line_counts(&text), false),
                None => {
                    survival.not_compared.push(path);
                    continue;
                }
            },
            Some(_) => {
                survival.not_compared.push(path);
                continue;
            }
        };
        let lines_added = added.values().sum();
        let lines_missing = added
            .iter()
            .map(|(line, count)| {
                count.saturating_sub(landed_counts.get(line).copied().unwrap_or(0))
            })
            .sum();
        if lines_missing > 0 {
            survival.dropped.push(DroppedFile {
                path,
                lines_added,
                lines_missing,
                absent,
            });
        }
    }
    Ok(survival)
}

/// A line as [`added_line_survival`] compares it: leading and trailing
/// whitespace removed and every inner run of whitespace read as one space.
/// An empty result is a blank line, which is never counted.
fn normalize_line(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How many times each non-blank normalized line occurs in a file.
fn line_counts(text: &[u8]) -> std::collections::HashMap<String, usize> {
    let mut counts = std::collections::HashMap::new();
    for line in String::from_utf8_lossy(text).lines() {
        let line = normalize_line(line);
        if !line.is_empty() {
            *counts.entry(line).or_insert(0) += 1;
        }
    }
    counts
}

/// The lines `candidate` holds more copies of than `base`, with how many more.
fn added_lines(base: &[u8], candidate: &[u8]) -> std::collections::HashMap<String, usize> {
    let base = line_counts(base);
    line_counts(candidate)
        .into_iter()
        .filter_map(|(line, count)| {
            let added = count.saturating_sub(base.get(&line).copied().unwrap_or(0));
            (added > 0).then_some((line, added))
        })
        .collect()
}

/// Reads blobs through one `git cat-file --batch` process, so comparing many
/// files costs one process rather than one per blob.
struct BlobReader {
    /// Bytes read from Git so far, skipped blobs included.
    read: u64,
    child: std::process::Child,
    input: std::process::ChildStdin,
    output: std::io::BufReader<std::process::ChildStdout>,
}

impl BlobReader {
    fn start(worktree: &Path) -> Result<Self> {
        let mut child = command()
            .arg("-C")
            .arg(worktree)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("run git cat-file --batch")?;
        let input = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("open git cat-file input"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("capture git cat-file output"))?;
        Ok(Self {
            read: 0,
            child,
            input,
            output: std::io::BufReader::new(output),
        })
    }

    /// A blob's bytes when it is text within the comparison budget; `None`
    /// for a binary blob (a NUL byte in its first 8000 bytes, Git's own
    /// test) or one over [`MAX_COMPARED_BLOB_BYTES`].
    fn text(&mut self, blob: &str) -> Result<Option<Vec<u8>>> {
        use std::io::{BufRead, Write};
        writeln!(self.input, "{blob}").context("write to git cat-file")?;
        self.input.flush().context("write to git cat-file")?;
        let mut header = String::new();
        self.output
            .read_line(&mut header)
            .context("read from git cat-file")?;
        let fields: Vec<&str> = header.split_whitespace().collect();
        let [_, "blob", size] = fields.as_slice() else {
            bail!(
                "git cat-file --batch: object {blob} is not a readable blob: {}",
                header.trim()
            );
        };
        let size: u64 = size
            .parse()
            .with_context(|| format!("git cat-file --batch: bad size in {}", header.trim()))?;
        self.read += size;
        // The content is followed by one newline.
        if size > MAX_COMPARED_BLOB_BYTES as u64 {
            std::io::copy(&mut (&mut self.output).take(size + 1), &mut std::io::sink())
                .context("read from git cat-file")?;
            return Ok(None);
        }
        let mut bytes = vec![0_u8; size as usize + 1];
        self.output
            .read_exact(&mut bytes)
            .context("read from git cat-file")?;
        bytes.pop();
        if bytes[..bytes.len().min(8000)].contains(&0) {
            return Ok(None);
        }
        Ok(Some(bytes))
    }
}

impl Drop for BlobReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The values of every `key` trailer in a commit's message, in order, as
/// Git's own trailer parser reads them (`key` matches case-insensitively).
pub fn commit_trailers(worktree: impl AsRef<Path>, commit: &str, key: &str) -> Result<Vec<String>> {
    let format = format!("--format=%(trailers:key={key},valueonly,unfold)");
    let output = git_output(
        worktree.as_ref(),
        &[
            "-c",
            "log.showSignature=false",
            "show",
            "--no-patch",
            "--no-color",
            &format,
            commit,
            "--",
        ],
    )?;
    Ok(output
        .lines()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect())
}

enum Bounded {
    Complete(Vec<u8>),
    Exceeded,
}

/// A Git command's stdout, stopping at `max_bytes`. A failure carries Git's
/// stderr.
fn git_output_bounded(cwd: &Path, args: &[&str], max_bytes: usize) -> Result<Bounded> {
    let mut child = command()
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("capture git stdout"))?;
    let mut captured = Vec::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = stdout
            .read(&mut buffer)
            .with_context(|| format!("read git {} output", args.join(" ")))?;
        if read == 0 {
            break;
        }
        if captured.len() + read > max_bytes {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Bounded::Exceeded);
        }
        captured.extend_from_slice(&buffer[..read]);
    }
    let output = child
        .wait_with_output()
        .with_context(|| format!("wait for git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(Bounded::Complete(captured))
}

pub fn common_dir_is_shared(first: impl AsRef<Path>, second: impl AsRef<Path>) -> Result<bool> {
    Ok(discover(first)?.common_dir == discover(second)?.common_dir)
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = command()
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("git {} failed: {stderr}", args.join(" "));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_output_bytes(cwd: &Path, args: &[&str]) -> Result<Vec<u8>> {
    const MAX_STATUS_BYTES: usize = 16 * 1024 * 1024;
    let mut child = command()
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("capture git stdout"))?;
    let mut captured = Vec::new();
    let mut exceeded = false;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = stdout
            .read(&mut buffer)
            .with_context(|| format!("read git {} output", args.join(" ")))?;
        if read == 0 {
            break;
        }
        let remaining = MAX_STATUS_BYTES.saturating_sub(captured.len());
        captured.extend_from_slice(&buffer[..read.min(remaining)]);
        exceeded |= read > remaining;
    }
    let status = child
        .wait()
        .with_context(|| format!("wait for git {}", args.join(" ")))?;
    if !status.success() {
        bail!("git {} failed with status {status}", args.join(" "));
    }
    if exceeded {
        bail!(
            "RESOURCE_LIMIT: git status exceeded {MAX_STATUS_BYTES} bytes; clean or ignore generated files before publishing"
        );
    }
    Ok(captured)
}

fn hash_git_output(
    cwd: &Path,
    args: &[&str],
    digest: &mut Sha256,
    over_budget_hint: &str,
) -> Result<u64> {
    let mut child = command()
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("capture git stdout"))?;
    let mut buffer = [0_u8; 64 * 1024];
    let mut hashed_bytes = 0_u64;
    loop {
        let read = stdout
            .read(&mut buffer)
            .with_context(|| format!("read git {} output", args.join(" ")))?;
        if read == 0 {
            break;
        }
        hashed_bytes = hashed_bytes.saturating_add(read as u64);
        if hashed_bytes > MAX_HASH_BYTES {
            let _ = child.kill();
            let _ = child.wait();
            bail!("RESOURCE_LIMIT: git diff exceeds {MAX_HASH_BYTES} bytes; {over_budget_hint}");
        }
        digest.update(&buffer[..read]);
    }
    let status = child
        .wait()
        .with_context(|| format!("wait for git {}", args.join(" ")))?;
    if status.success() {
        Ok(hashed_bytes)
    } else {
        bail!("git {} failed with status {status}", args.join(" "))
    }
}

struct LimitedOutput {
    bytes: Vec<u8>,
    truncated: bool,
    total_bytes: u64,
}

fn git_output_bytes_limited(cwd: &Path, args: &[&str]) -> Result<LimitedOutput> {
    const MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
    let mut child = command()
        .arg("-C")
        .arg(cwd)
        .args(args)
        // A partial clone would otherwise fetch what it lacks: advisory reads
        // never go to the network.
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("capture git stdout"))?;
    let mut captured = Vec::new();
    let mut total_bytes = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = stdout
            .read(&mut buffer)
            .with_context(|| format!("read git {} output", args.join(" ")))?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(read as u64);
        let remaining = MAX_CAPTURE_BYTES.saturating_sub(captured.len());
        captured.extend_from_slice(&buffer[..read.min(remaining)]);
    }
    let status = child
        .wait()
        .with_context(|| format!("wait for git {}", args.join(" ")))?;
    if status.success() {
        Ok(LimitedOutput {
            truncated: total_bytes > captured.len() as u64,
            total_bytes,
            bytes: captured,
        })
    } else {
        bail!("git {} failed with status {status}", args.join(" "));
    }
}

/// Whether `needle` appears anywhere in the repository's tracked files.
///
/// Used only for the opt-in symbol-existence advisory. `git grep` is used
/// because it already respects tracked files and ignore rules, and because Git
/// is a dependency this project already has. A failure to run is reported as
/// "found", so a broken search can never manufacture a warning.
pub fn tracked_content_contains(worktree: &Path, needle: &str) -> bool {
    if needle.trim().is_empty() {
        return true;
    }
    command()
        .arg("-C")
        .arg(worktree)
        .args(["grep", "--ignore-case", "--fixed-strings", "--quiet", "-e"])
        .arg(needle)
        .output()
        .map(|output| match output.status.code() {
            // `git grep` reports a match with 0 and a clean "no match" with 1.
            // Only 1 is evidence of absence. Anything else, including the 128
            // Git uses for its own failures and the None of a signal, means the
            // search did not run, and a search that did not run must not be
            // read as a missing symbol.
            Some(0) => true,
            Some(1) => false,
            _ => true,
        })
        .unwrap_or(true)
}

/// Whether `value` is a full object id (SHA-1 or SHA-256) in Git's lowercase
/// hexadecimal spelling, rather than a ref name or an abbreviation.
pub fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A Git command aimed at the repository whose common directory is given,
/// whatever directory Foremerge runs in.
///
/// Pair validation uses this: it reads two candidates and builds a throwaway
/// checkout, and must not act on any worktree. The variables that could point
/// Git at another repository, worktree or index are cleared. A Foremerge run
/// from inside a Git hook inherits them, and a `GIT_INDEX_FILE` naming an
/// agent's index would have the checkout write into it. Configuration is kept,
/// because the merge must be the one the repository is configured to make.
fn repository_git(common_dir: &Path) -> Command {
    let common_dir = path_for_git(common_dir);
    let mut command = ignoring_inherited_location(command);
    command
        .arg("--git-dir")
        .arg(&common_dir)
        .current_dir(&common_dir)
        .stdin(Stdio::null());
    command
}

/// A canonical path in the spelling Git accepts. On Windows,
/// `std::fs::canonicalize` returns a verbatim `\\?\C:\...` path, which is
/// stripped back to `C:\...`; everywhere else the path is unchanged.
fn path_for_git(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(rest) = path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        if !rest.starts_with(r"UNC\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

fn repository_output(common_dir: &Path, args: &[&str]) -> Result<Output> {
    let mut command = repository_git(common_dir);
    command.args(args);
    bounded_output(command, args[0], PAIR_GIT_TIMEOUT)
}

/// How long one Git step of a pair validation may take. Git can run the
/// repository's merge drivers and checkout filters, which are programs like
/// any other, before the check and its own timeout start.
const PAIR_GIT_TIMEOUT: Duration = Duration::from_secs(600);

/// How much of one stream of a Git step is kept. A path list longer than this
/// is refused rather than cut short.
const PAIR_GIT_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Run a prepared Git command for at most `limit`, killing it and anything it
/// started when the time is up.
fn bounded_output(mut command: Command, step: &str, limit: Duration) -> Result<Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let deadline = Instant::now() + limit;
    let mut child = command.spawn().with_context(|| format!("run git {step}"))?;
    // A filter that outlives Git can hold a pipe open, so the readers are
    // waited for against the same deadline rather than joined.
    let (sender, receiver) = mpsc::channel();
    let streams: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|stream| Box::new(stream) as _),
        child.stderr.take().map(|stream| Box::new(stream) as _),
    ];
    for (index, stream) in streams.into_iter().enumerate() {
        let sender = sender.clone();
        std::thread::spawn(move || {
            let captured = stream.map_or_else(|| Ok((Vec::new(), false)), read_capped);
            let _ = sender.send((index, captured));
        });
    }
    let mut captured = [Vec::new(), Vec::new()];
    let mut exceeded = false;
    let finished = (|| -> Result<Option<ExitStatus>> {
        for _ in 0..captured.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok((index, read)) = receiver.recv_timeout(left) else {
                return Ok(None);
            };
            let (bytes, over) = read.with_context(|| format!("read git {step} output"))?;
            captured[index] = bytes;
            exceeded |= over;
        }
        loop {
            if let Some(status) = child
                .try_wait()
                .with_context(|| format!("wait for git {step}"))?
            {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })();
    let status = match finished {
        Ok(Some(status)) => status,
        unfinished => {
            kill_process_tree(&mut child);
            unfinished?;
            bail!(
                "RESOURCE_LIMIT: git {step} did not finish within {} seconds; a merge driver or checkout filter it runs may be stuck",
                limit.as_secs()
            );
        }
    };
    if exceeded {
        bail!("RESOURCE_LIMIT: git {step} printed more than {PAIR_GIT_OUTPUT_BYTES} bytes");
    }
    let [stdout, stderr] = captured;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Everything in `stream` up to [`PAIR_GIT_OUTPUT_BYTES`], and whether there
/// was more. The rest is read and dropped, so the writer never blocks.
fn read_capped(mut stream: Box<dyn Read + Send>) -> std::io::Result<(Vec<u8>, bool)> {
    let mut captured = Vec::new();
    let mut exceeded = false;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Ok((captured, exceeded));
        }
        let room = PAIR_GIT_OUTPUT_BYTES - captured.len();
        captured.extend_from_slice(&buffer[..read.min(room)]);
        exceeded |= read > room;
    }
}

fn kill_process_tree(child: &mut Child) {
    #[cfg(unix)]
    let killer = Command::new("/bin/kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(windows)]
    let killer = Command::new("taskkill")
        .args(["/PID", &child.id().to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(any(unix, windows))]
    let _ = killer;
    let _ = child.kill();
    let _ = child.wait();
}

fn failure_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_string()
}

/// Confirm that `commit` names a commit present in the repository.
pub fn require_commit_in(common_dir: &Path, commit: &str) -> Result<()> {
    if !is_object_id(commit) {
        bail!("INVALID_INPUT: '{commit}' is not a full commit id");
    }
    let output = repository_output(
        common_dir,
        &["cat-file", "-e", &format!("{commit}^{{commit}}")],
    )?;
    if !output.status.success() {
        bail!(
            "INVALID_INPUT: commit {commit} is not in this repository; a candidate whose branch was deleted can be garbage collected"
        );
    }
    Ok(())
}

/// Every merge base of two commits, read through the common directory.
fn merge_bases_in(common_dir: &Path, first: &str, second: &str) -> Result<Vec<String>> {
    let output = repository_output(common_dir, &["merge-base", "--all", first, second])?;
    match output.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(str::to_string)
            .collect()),
        Some(1) if output.stdout.is_empty() => Ok(Vec::new()),
        _ => bail!("git merge-base --all failed: {}", failure_text(&output)),
    }
}

/// The paths that differ between `from` and `to`, or every path in `to` when
/// there is no `from`. Configuration that could change the list is pinned the
/// same way [`content_containment`] pins it.
pub fn changed_paths_in(common_dir: &Path, from: Option<&str>, to: &str) -> Result<Vec<String>> {
    for commit in from.into_iter().chain([to]) {
        if !is_object_id(commit) {
            bail!("INVALID_INPUT: '{commit}' is not a full commit id");
        }
    }
    let empty_tree;
    let from = match from {
        Some(from) => from,
        None => {
            let output = repository_output(common_dir, &["hash-object", "-t", "tree", "--stdin"])?;
            if !output.status.success() {
                bail!("git hash-object failed: {}", failure_text(&output));
            }
            empty_tree = String::from_utf8_lossy(&output.stdout).trim().to_string();
            empty_tree.as_str()
        }
    };
    let output = repository_output(
        common_dir,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-relative",
            "--ignore-submodules=none",
            from,
            to,
            "--",
        ],
    )?;
    if !output.status.success() {
        bail!("git diff --name-only failed: {}", failure_text(&output));
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(display_path)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}

/// What merging two commits produced.
///
/// Computed by `git merge-tree --write-tree`, Git's own merge with the
/// repository's merge configuration and drivers, the same merge an integrator
/// would make. It needs no worktree, so nothing checked out anywhere changes.
/// Git chooses the merge base, as `git merge` would, including a virtual one
/// when the history has several.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitMerge {
    /// The merge bases of the two commits.
    pub merge_bases: Vec<String>,
    /// Whether every path merged without a conflict.
    pub clean: bool,
    /// The merged tree. After a conflict it holds conflict markers.
    pub tree: String,
    /// The paths that did not merge cleanly; empty for a clean merge.
    pub conflicted_paths: Vec<String>,
}

/// Merge two commits without a worktree. Needs Git 2.38 or newer.
pub fn merge_commits(common_dir: &Path, first: &str, second: &str) -> Result<CommitMerge> {
    for commit in [first, second] {
        require_commit_in(common_dir, commit)?;
    }
    let merge_bases = merge_bases_in(common_dir, first, second)?;
    if merge_bases.is_empty() {
        bail!(
            "INVALID_INPUT: commits {first} and {second} share no history, so there is no merge to check"
        );
    }
    let output = repository_output(
        common_dir,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            "--no-messages",
            first,
            second,
        ],
    )?;
    let clean = match output.status.code() {
        Some(0) => true,
        Some(1) => false,
        // 129 is Git's usage error, which is what a release without
        // `--write-tree` answers.
        Some(129) => bail!(
            "git merge-tree --write-tree is not supported by this Git; pair validation needs Git 2.38 or newer: {}",
            failure_text(&output)
        ),
        _ => bail!(
            "git merge-tree --write-tree failed: {}",
            failure_text(&output)
        ),
    };
    let mut fields = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty());
    let tree = fields
        .next()
        .map(|field| String::from_utf8_lossy(field).into_owned())
        .filter(|tree| is_object_id(tree))
        .ok_or_else(|| anyhow::anyhow!("git merge-tree --write-tree did not report a tree"))?;
    let conflicted_paths = if clean {
        Vec::new()
    } else {
        fields
            .map(display_path)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    Ok(CommitMerge {
        merge_bases,
        clean,
        tree,
        conflicted_paths,
    })
}

/// Record a merged tree as a commit with the given parents, so a checkout of it
/// looks like the merge an integrator would make.
///
/// The identity and dates are fixed, so one tree and one set of parents always
/// give the same commit id, and nothing from the user's configuration, such as
/// an identity or commit signing, is needed or used. No ref points at the
/// commit, so `git gc` prunes it like any other unreachable object.
pub fn commit_merged_tree(
    common_dir: &Path,
    tree: &str,
    parents: &[&str],
    message: &str,
) -> Result<String> {
    let mut command = repository_git(common_dir);
    command.args(["commit-tree", "--no-gpg-sign"]);
    let mut seen = BTreeSet::new();
    for parent in parents {
        if seen.insert(*parent) {
            command.arg("-p").arg(parent);
        }
    }
    command
        .arg("-m")
        .arg(message)
        .arg(tree)
        .env("GIT_AUTHOR_NAME", "Foremerge")
        .env("GIT_AUTHOR_EMAIL", "foremerge@localhost")
        .env("GIT_AUTHOR_DATE", "1000000000 +0000")
        .env("GIT_COMMITTER_NAME", "Foremerge")
        .env("GIT_COMMITTER_EMAIL", "foremerge@localhost")
        .env("GIT_COMMITTER_DATE", "1000000000 +0000");
    let output = bounded_output(command, "commit-tree", PAIR_GIT_TIMEOUT)?;
    if !output.status.success() {
        bail!("git commit-tree failed: {}", failure_text(&output));
    }
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !is_object_id(&commit) {
        bail!("git commit-tree did not report a commit id");
    }
    Ok(commit)
}

/// A detached checkout of one commit in a private temporary directory,
/// registered with the repository only while it exists.
///
/// Dropping it removes the checkout and its registration, on every way out of
/// the code that holds it, errors and cancellation included;
/// [`TemporaryWorktree::remove`] does the same and reports anything it could
/// not remove. Hooks are disabled while it is made, so making it runs nothing
/// but Git. It never touches another worktree or another registration.
#[derive(Debug)]
pub struct TemporaryWorktree {
    common_dir: PathBuf,
    /// The private directory holding the checkout, created and removed here.
    root: PathBuf,
    path: PathBuf,
    /// `<common dir>/worktrees/<name>`, Git's registration of the checkout.
    admin_dir: Option<PathBuf>,
    removed: bool,
}

impl TemporaryWorktree {
    pub fn create(common_dir: &Path, commit: &str) -> Result<Self> {
        if !is_object_id(commit) {
            bail!("INVALID_INPUT: '{commit}' is not a full commit id");
        }
        let name = format!("foremerge-pair-{}", uuid::Uuid::new_v4().simple());
        let root = std::env::temp_dir().join(&name);
        // The checkout is repository source, so the directory is private to
        // the owner on a shared machine.
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&root)
            .with_context(|| format!("create temporary directory {}", root.display()))?;
        // Git records the canonical path, and `/tmp` is a symbolic link on
        // some systems, so name the checkout the way Git will.
        let root = path_for_git(&std::fs::canonicalize(&root).unwrap_or(root));
        let mut worktree = Self {
            common_dir: path_for_git(
                &std::fs::canonicalize(common_dir).unwrap_or_else(|_| common_dir.to_path_buf()),
            ),
            path: root.join(&name),
            root,
            admin_dir: None,
            removed: false,
        };
        let hooks = worktree.root.join("no-hooks");
        std::fs::create_dir(&hooks)
            .with_context(|| format!("create empty hooks directory {}", hooks.display()))?;
        let mut hooks_path = std::ffi::OsString::from("core.hooksPath=");
        hooks_path.push(&hooks);
        let mut add = repository_git(&worktree.common_dir);
        add.arg("-c")
            .arg(hooks_path)
            .args(["worktree", "add", "--detach", "--quiet"])
            .arg(&worktree.path)
            .arg(commit);
        let output = bounded_output(add, "worktree add", PAIR_GIT_TIMEOUT);
        // Read before looking at the result: an add that was killed part way
        // may have registered the checkout, and dropping `worktree` then has
        // to remove that too.
        worktree.admin_dir = worktree.read_admin_dir();
        let output = output?;
        if !output.status.success() {
            bail!(
                "git worktree add failed for the temporary checkout: {}",
                failure_text(&output)
            );
        }
        if worktree.admin_dir.is_none() {
            bail!(
                "git worktree add did not register the temporary checkout under {}",
                worktree.common_dir.join("worktrees").display()
            );
        }
        Ok(worktree)
    }

    /// The root of the checkout.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Remove the checkout and its registration, saying what is left if
    /// anything could not be removed.
    pub fn remove(mut self) -> Result<()> {
        self.cleanup()
    }

    /// Where the checkout's `.git` file says its registration is, accepted
    /// only when that is an entry directly under this repository's
    /// `worktrees` directory.
    fn read_admin_dir(&self) -> Option<PathBuf> {
        let text = std::fs::read_to_string(self.path.join(".git")).ok()?;
        let location = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        // `worktree.useRelativePaths` writes the location relative to the
        // checkout.
        let location = if location.is_absolute() {
            location
        } else {
            self.path.join(location)
        };
        let location = std::fs::canonicalize(&location).ok()?;
        let worktrees = std::fs::canonicalize(self.common_dir.join("worktrees")).ok()?;
        (location.parent() == Some(worktrees.as_path())).then_some(location)
    }

    fn cleanup(&mut self) -> Result<()> {
        if self.removed {
            return Ok(());
        }
        self.removed = true;
        let mut git_error = None;
        if self.path.exists() {
            let mut remove = repository_git(&self.common_dir);
            remove
                .args(["worktree", "remove", "--force", "--force"])
                .arg(&self.path);
            match bounded_output(remove, "worktree remove", PAIR_GIT_TIMEOUT) {
                Ok(output) if output.status.success() => {}
                Ok(output) => git_error = Some(failure_text(&output)),
                Err(error) => git_error = Some(error.to_string()),
            }
        }
        // If Git could not remove the registration, remove that one entry,
        // which is what `git worktree prune` would do for it, without pruning
        // anything else: another worktree whose directory is merely missing,
        // on an unmounted disk say, must keep its registration.
        let mut left = Vec::new();
        if let Some(admin_dir) = self.admin_dir.as_deref() {
            if admin_dir.exists() && std::fs::remove_dir_all(admin_dir).is_err() {
                left.push(admin_dir.display().to_string());
            }
        }
        if self.root.exists() && std::fs::remove_dir_all(&self.root).is_err() {
            left.push(self.root.display().to_string());
        }
        if left.is_empty() {
            return Ok(());
        }
        bail!(
            "CLEANUP_FAILED: the temporary checkout could not be fully removed; remove {} by hand{}",
            left.join(" and "),
            git_error
                .map(|error| format!(" (git worktree remove said: {error})"))
                .unwrap_or_default()
        )
    }
}

impl Drop for TemporaryWorktree {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn names_that_move_with_the_worktree_are_told_from_shared_ones() {
        for relative in [
            "HEAD",
            "head",
            "HEAD~2",
            "HEAD^{commit}",
            "@",
            "@{-1}",
            "ORIG_HEAD",
            "refs/bisect/bad",
        ] {
            assert!(is_worktree_relative(relative), "{relative}");
        }
        for shared in [
            "main",
            "main~1",
            "main@{1}",
            "origin/HEAD",
            "heads-up",
            "refs/heads/main",
            "v1.0.0",
            "8f37bb3",
        ] {
            assert!(!is_worktree_relative(shared), "{shared}");
        }
    }

    fn git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn snapshot_includes_untracked_content() {
        let temp = TempDir::new().unwrap();
        git(temp.path(), &["init", "-q"]);
        git(temp.path(), &["config", "user.email", "test@example.com"]);
        git(temp.path(), &["config", "user.name", "Test"]);
        fs::write(temp.path().join("tracked.txt"), "one\n").unwrap();
        git(temp.path(), &["add", "tracked.txt"]);
        git(temp.path(), &["commit", "-qm", "initial"]);
        fs::write(temp.path().join("new.txt"), "first\n").unwrap();
        let first = snapshot(temp.path()).unwrap();
        fs::write(temp.path().join("new.txt"), "second\n").unwrap();
        let second = snapshot(temp.path()).unwrap();
        assert!(first.dirty);
        assert!(first.changed_files.contains(&"new.txt".to_string()));
        assert_ne!(first.fingerprint, second.fingerprint);
    }

    #[test]
    fn snapshot_parses_rename_records_without_phantom_paths() {
        let temp = TempDir::new().unwrap();
        git(temp.path(), &["init", "-q"]);
        git(temp.path(), &["config", "user.email", "test@example.com"]);
        git(temp.path(), &["config", "user.name", "Test"]);
        fs::write(temp.path().join("abcdef.txt"), "one\n").unwrap();
        git(temp.path(), &["add", "abcdef.txt"]);
        git(temp.path(), &["commit", "-qm", "initial"]);
        git(temp.path(), &["mv", "abcdef.txt", "renamed.txt"]);

        let snapshot = snapshot(temp.path()).unwrap();
        assert!(snapshot.changed_files.contains(&"abcdef.txt".to_string()));
        assert!(snapshot.changed_files.contains(&"renamed.txt".to_string()));
        assert!(!snapshot.changed_files.contains(&"def.txt".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_hashes_untracked_symlink_text_without_following_target() {
        use std::os::unix::fs::symlink;

        let repo = TempDir::new().unwrap();
        let external = TempDir::new().unwrap();
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["config", "user.email", "test@example.com"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        git(repo.path(), &["add", "tracked.txt"]);
        git(repo.path(), &["commit", "-qm", "initial"]);
        let target = external.path().join("secret.txt");
        fs::write(&target, "first secret\n").unwrap();
        symlink(&target, repo.path().join("link.txt")).unwrap();

        let first = snapshot(repo.path()).unwrap();
        fs::write(&target, "different secret\n").unwrap();
        let second = snapshot(repo.path()).unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        assert!(first.changed_files.contains(&"link.txt".to_string()));
    }

    #[test]
    fn snapshot_rejects_untracked_content_over_the_hash_budget() {
        let repo = TempDir::new().unwrap();
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["config", "user.email", "test@example.com"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        git(repo.path(), &["commit", "--allow-empty", "-qm", "initial"]);
        File::create(repo.path().join("generated.bin"))
            .unwrap()
            .set_len(MAX_HASH_BYTES + 1)
            .unwrap();

        let error = snapshot(repo.path()).unwrap_err();
        assert!(format!("{error:#}").starts_with("RESOURCE_LIMIT:"));
    }

    #[test]
    fn validation_exclusions_apply_only_to_untracked_paths_and_bind_the_digest() {
        let repo = TempDir::new().unwrap();
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["config", "user.email", "test@example.com"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        git(repo.path(), &["add", "tracked.txt"]);
        git(repo.path(), &["commit", "-qm", "initial"]);

        crate::exclusions::replace(repo.path(), vec!["generated/".into()]).unwrap();
        let clean_with_rules = snapshot(repo.path()).unwrap();
        fs::create_dir(repo.path().join("generated")).unwrap();
        fs::write(repo.path().join("generated/coverage.log"), "first\n").unwrap();
        let excluded = snapshot(repo.path()).unwrap();
        assert_eq!(clean_with_rules.fingerprint, excluded.fingerprint);
        assert!(!excluded.dirty);
        assert_eq!(excluded.excluded_paths, vec!["generated/coverage.log"]);
        fs::write(repo.path().join("generated/coverage.log"), "second\n").unwrap();
        assert_eq!(
            excluded.fingerprint,
            snapshot(repo.path()).unwrap().fingerprint
        );

        fs::write(repo.path().join("tracked.txt"), "changed\n").unwrap();
        let tracked = snapshot(repo.path()).unwrap();
        assert!(tracked.dirty);
        assert!(tracked.changed_files.contains(&"tracked.txt".to_string()));
        assert_ne!(tracked.fingerprint, excluded.fingerprint);

        fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        crate::exclusions::replace(repo.path(), vec!["other-generated/".into()]).unwrap();
        fs::remove_dir_all(repo.path().join("generated")).unwrap();
        let different_rules = snapshot(repo.path()).unwrap();
        assert_ne!(clean_with_rules.fingerprint, different_rules.fingerprint);
    }

    #[test]
    fn symbol_inference_reports_truncation() {
        let repo = TempDir::new().unwrap();
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["config", "user.email", "test@example.com"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        git(repo.path(), &["commit", "--allow-empty", "-qm", "initial"]);
        let large = format!("fn CapturedSymbol() {{}}\n{}", "x".repeat(5 * 1024 * 1024));
        fs::write(repo.path().join("large.rs"), large).unwrap();
        git(repo.path(), &["add", "large.rs"]);

        let report = infer_symbols_report(repo.path()).unwrap();
        assert!(report.truncated);
        assert!(report.total_bytes > report.captured_bytes as u64);
        assert!(report.symbols.contains(&"CapturedSymbol".to_string()));
    }
}

#[cfg(test)]
mod symbol_search_tests {
    use super::*;

    /// The advisory exists to say a declared symbol appears nowhere. A search
    /// that could not run has not established that. `git grep` exits 128 for
    /// its own failures, which `ExitStatus::success` cannot tell apart from the
    /// 1 it uses for an honest "no match".
    #[test]
    fn a_search_that_could_not_run_is_not_evidence_of_a_missing_symbol() {
        let temp = tempfile::tempdir().expect("temp dir");
        // Not a repository, so `git grep` fails with 128 rather than answering.
        let probe = std::process::Command::new("git")
            .arg("-C")
            .arg(temp.path())
            .args(["grep", "--quiet", "-e", "Anything"])
            .output()
            .expect("run git grep");
        assert_eq!(
            probe.status.code(),
            Some(128),
            "this test is meaningless unless git actually fails here"
        );

        assert!(
            tracked_content_contains(temp.path(), "Anything"),
            "a failed search must report found, so it cannot manufacture a warning"
        );
    }
}

#[cfg(test)]
mod containment_tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    /// A repository on `trunk` with one commit holding `files`, ready for a
    /// candidate branch and a landing to be built on it.
    fn containment_repo(files: &[(&str, &[u8])]) -> TempDir {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test"]);
        git(root, &["config", "commit.gpgsign", "false"]);
        git(root, &["checkout", "-q", "-b", "trunk"]);
        for (path, content) in files {
            fs::write(root.join(path), content).unwrap();
        }
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "base"]);
        temp
    }

    /// Write `files` (a `None` content deletes the path), commit everything on
    /// the current branch, and return the new commit.
    fn commit_files(root: &Path, files: &[(&str, Option<&[u8]>)]) -> String {
        for (path, content) in files {
            match content {
                Some(content) => fs::write(root.join(path), content).unwrap(),
                None => fs::remove_file(root.join(path)).unwrap(),
            }
        }
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "change", "--allow-empty"]);
        git_output(root, &["rev-parse", "HEAD"]).unwrap()
    }

    fn refused_paths(
        result: std::result::Result<ContentContainment, ContainmentRefusal>,
    ) -> Vec<(String, &'static str)> {
        match result {
            Err(ContainmentRefusal::Paths { missing, .. }) => missing,
            other => panic!("expected a refusal naming paths, got {other:?}"),
        }
    }

    #[test]
    fn a_repository_merge_driver_cannot_make_a_missing_change_look_present() {
        // A driver that always keeps "our" side would make any merge-based
        // check report the landed file as already holding the candidate's
        // change. The line merge used here reads no attributes.
        let temp = containment_repo(&[
            ("pinned.txt", b"one\n"),
            (".gitattributes", b"pinned.txt merge=keep-ours\n"),
        ]);
        let root = temp.path();
        git(root, &["config", "merge.keep-ours.driver", "true"]);
        git(root, &["checkout", "-q", "-b", "candidate"]);
        let candidate = commit_files(root, &[("pinned.txt", Some(b"two\n"))]);
        git(root, &["checkout", "-q", "trunk"]);
        let landed = commit_files(root, &[("other.txt", Some(b"other\n"))]);
        let missing = refused_paths(content_containment(root, &candidate, &landed).unwrap());
        assert_eq!(
            missing,
            vec![("pinned.txt".to_string(), "lacks the candidate's change")]
        );
    }

    #[test]
    fn a_squash_combined_with_other_work_holds_the_candidate() {
        let temp = containment_repo(&[("shared.txt", b"a\nb\nc\nd\ne\nf\ng\nh\n")]);
        let root = temp.path();
        git(root, &["checkout", "-q", "-b", "candidate"]);
        let candidate = commit_files(root, &[("shared.txt", Some(b"A\nb\nc\nd\ne\nf\ng\nh\n"))]);
        git(root, &["checkout", "-q", "trunk"]);
        let landed = commit_files(
            root,
            &[
                ("shared.txt", Some(b"A\nb\nc\nd\ne\nf\ng\nH\n")),
                ("extra.txt", Some(b"another candidate\n")),
            ],
        );
        let contained = content_containment(root, &candidate, &landed)
            .unwrap()
            .unwrap();
        assert_eq!(contained.paths_checked, 1);
        assert_eq!(
            contained.paths_with_other_changes,
            vec!["shared.txt".to_string()]
        );
    }

    #[test]
    fn deletions_renames_and_modes_must_land_exactly() {
        let temp = containment_repo(&[("old.txt", b"moved\n"), ("tool.sh", b"echo\n")]);
        let root = temp.path();
        // Modes are set in the index only, so the worktree's must not count.
        git(root, &["config", "core.fileMode", "false"]);
        git(root, &["checkout", "-q", "-b", "candidate"]);
        fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
        git(root, &["add", "-A"]);
        git(root, &["update-index", "--chmod=+x", "tool.sh"]);
        git(root, &["commit", "-qm", "rename and make executable"]);
        let candidate = git_output(root, &["rev-parse", "HEAD"]).unwrap();

        // The landing copied the file instead of moving it and kept the mode.
        git(root, &["checkout", "-q", "trunk"]);
        let partial = commit_files(root, &[("new.txt", Some(b"moved\n"))]);
        let mut missing = refused_paths(content_containment(root, &candidate, &partial).unwrap());
        missing.sort();
        assert_eq!(
            missing,
            vec![
                (
                    "old.txt".to_string(),
                    "still present; the candidate deleted it"
                ),
                ("tool.sh".to_string(), "different file mode"),
            ]
        );

        // The full landing, rewritten as a squash, holds all three.
        commit_files(root, &[("old.txt", None)]);
        git(root, &["update-index", "--chmod=+x", "tool.sh"]);
        git(root, &["commit", "-qm", "finish the landing"]);
        let complete = git_output(root, &["rev-parse", "HEAD"]).unwrap();
        let contained = content_containment(root, &candidate, &complete)
            .unwrap()
            .unwrap();
        assert_eq!(contained.paths_checked, 3);
        assert!(contained.paths_with_other_changes.is_empty());
    }

    #[test]
    fn a_binary_file_counts_only_when_it_matches_exactly() {
        let temp = containment_repo(&[("image.bin", b"\0base\0")]);
        let root = temp.path();
        git(root, &["checkout", "-q", "-b", "candidate"]);
        let candidate = commit_files(root, &[("image.bin", Some(b"\0candidate\0"))]);
        git(root, &["checkout", "-q", "trunk"]);
        let different = commit_files(root, &[("image.bin", Some(b"\0candidate\0plus\0"))]);
        let missing = refused_paths(content_containment(root, &candidate, &different).unwrap());
        assert_eq!(
            missing,
            vec![(
                "image.bin".to_string(),
                "different, and could not be compared line by line"
            )]
        );
        let exact = commit_files(root, &[("image.bin", Some(b"\0candidate\0"))]);
        assert!(
            content_containment(root, &candidate, &exact)
                .unwrap()
                .is_ok()
        );
    }

    #[test]
    fn a_landing_in_the_candidates_own_history_or_with_no_shared_history_is_refused() {
        let temp = containment_repo(&[("file.txt", b"one\n")]);
        let root = temp.path();
        let base = git_output(root, &["rev-parse", "HEAD"]).unwrap();
        git(root, &["checkout", "-q", "-b", "candidate"]);
        let candidate = commit_files(root, &[("file.txt", Some(b"two\n"))]);
        assert_eq!(
            content_containment(root, &candidate, &base).unwrap(),
            Err(ContainmentRefusal::Predates)
        );
        git(root, &["checkout", "-q", "--orphan", "unrelated"]);
        let unrelated = commit_files(root, &[("file.txt", Some(b"two\n"))]);
        assert_eq!(
            content_containment(root, &candidate, &unrelated).unwrap(),
            Err(ContainmentRefusal::NoMergeBase { shallow: false })
        );
    }
    fn git_stdin(cwd: &Path, args: &[&str], input: &[u8]) -> String {
        use std::io::Write;
        let mut child = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// A tree holding exactly `entries` (mode, object id, path bytes), built
    /// through the index so that no filesystem limit on names applies.
    fn tree_of(root: &Path, entries: &[(&str, String, Vec<u8>)]) -> String {
        git(root, &["read-tree", "--empty"]);
        let mut input = Vec::new();
        for (mode, object, path) in entries {
            input.extend_from_slice(format!("{mode} {object}\t").as_bytes());
            input.extend_from_slice(path);
            input.push(0);
        }
        git_stdin(root, &["update-index", "-z", "--index-info"], &input);
        let tree = git_output(root, &["write-tree"]).unwrap();
        // `--index-info` can skip a path it refuses and still succeed, so a
        // dropped entry would silently change what the test compares.
        let listed = git_output(root, &["ls-tree", "-r", "-z", "--name-only", &tree]).unwrap();
        assert_eq!(
            listed.split('\0').filter(|name| !name.is_empty()).count(),
            entries.len(),
            "the tree must hold every entry: {listed:?}"
        );
        tree
    }

    /// A symbolic link's blob is its target text, so a link to `payload` has
    /// the same object id as a regular file containing `payload`. Equal blobs
    /// therefore prove nothing when the entry type differs: reading the link
    /// follows it somewhere else entirely.
    #[test]
    fn an_entry_type_substitution_with_an_equal_blob_is_refused() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test"]);
        let blob = |content: &[u8]| git_stdin(root, &["hash-object", "-w", "--stdin"], content);
        let commit = |mode: &str, object: &str, parent: Option<&str>| {
            let tree = tree_of(root, &[(mode, object.to_string(), b"config.txt".to_vec())]);
            let mut args = vec!["commit-tree", tree.as_str(), "-m", "commit"];
            if let Some(parent) = parent {
                args.extend(["-p", parent]);
            }
            git_output(root, &args).unwrap()
        };
        let original = blob(b"original");
        let payload = blob(b"payload");

        // A regular file whose content the candidate changed, landed as a
        // symbolic link with the same blob.
        let base = commit("100644", &original, None);
        let candidate = commit("100644", &payload, Some(&base));
        let landed = commit("120000", &payload, Some(&base));
        let refused = content_containment(root, &candidate, &landed)
            .unwrap()
            .expect_err("a symbolic link is not the accepted regular file");
        assert!(refused.to_string().contains("config.txt"), "{refused}");

        // The other way round: a link the candidate retargeted, landed as a
        // regular file holding the target text.
        let base = commit("120000", &original, None);
        let candidate = commit("120000", &payload, Some(&base));
        let landed = commit("100644", &payload, Some(&base));
        content_containment(root, &candidate, &landed)
            .unwrap()
            .expect_err("a regular file is not the accepted symbolic link");

        // An executable bit set only on the target side is still allowed.
        let base = commit("100644", &original, None);
        let candidate = commit("100644", &payload, Some(&base));
        let landed = commit("100755", &payload, Some(&base));
        content_containment(root, &candidate, &landed)
            .unwrap()
            .expect("a mode the candidate did not set may differ within regular files");
    }

    #[test]
    fn hostile_paths_and_diff_configuration_cannot_change_the_verdict() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test"]);
        // Git for Windows refuses control characters in paths unless this is
        // off. Such a path can still arrive in history made elsewhere, and the
        // check must handle it there too.
        git(root, &["config", "core.protectNTFS", "false"]);
        let blob = |content: &[u8]| git_stdin(root, &["hash-object", "-w", "--stdin"], content);
        let base_entries = vec![
            ("100644", blob(b"echo\n"), b"tool.sh".to_vec()),
            ("100644", blob(b"\0old\xff"), b"image.bin".to_vec()),
            ("100644", blob(b"plain\n"), b"plain.txt".to_vec()),
        ];
        let base_tree = tree_of(root, &base_entries);
        let base = git_output(root, &["commit-tree", &base_tree, "-m", "base"]).unwrap();

        let mut candidate_entries = vec![
            // An executable-bit change with the same content.
            ("100755", base_entries[0].1.clone(), b"tool.sh".to_vec()),
            ("100644", blob(b"\0new\xff"), b"image.bin".to_vec()),
            base_entries[2].clone(),
            ("100644", blob(b"odd path\n"), b"odd\nname".to_vec()),
            ("120000", blob(b"plain.txt"), b"link".to_vec()),
            ("160000", base.clone(), b"submodule".to_vec()),
        ];
        // Two invalid UTF-8 names that read the same once made lossy, so a
        // text key would merge them.
        #[cfg(unix)]
        {
            candidate_entries.push(("100644", blob(b"first\n"), b"invalid\xfe".to_vec()));
            candidate_entries.push(("100644", blob(b"second\n"), b"invalid\xff".to_vec()));
        }
        let candidate_tree = tree_of(root, &candidate_entries);
        let candidate = git_output(
            root,
            &[
                "commit-tree",
                &candidate_tree,
                "-p",
                &base,
                "-m",
                "candidate",
            ],
        )
        .unwrap();
        let rewritten = git_output(
            root,
            &[
                "commit-tree",
                &candidate_tree,
                "-p",
                &base,
                "-m",
                "rewritten",
            ],
        )
        .unwrap();
        assert_ne!(candidate, rewritten);

        // Configuration that would hide renames, submodules or paths outside
        // the current directory, run from a subdirectory.
        git(root, &["config", "diff.renames", "true"]);
        git(root, &["config", "diff.relative", "true"]);
        git(root, &["config", "diff.ignoreSubmodules", "all"]);
        git(root, &["config", "core.abbrev", "4"]);
        fs::create_dir(root.join("nested")).unwrap();
        let nested = root.join("nested");

        let contained = content_containment(&nested, &candidate, &rewritten)
            .unwrap()
            .unwrap();
        assert_eq!(contained.merge_bases, vec![base.clone()]);
        assert_eq!(contained.paths_checked, candidate_entries.len() - 1);
        assert!(contained.paths_with_other_changes.is_empty());

        // Each changed path, dropped on its own, is named as missing.
        for (index, (_, _, path)) in candidate_entries.iter().enumerate() {
            if path.as_slice() == b"plain.txt" {
                continue;
            }
            let mut entries = candidate_entries.clone();
            entries.remove(index);
            let tree = tree_of(root, &entries);
            let variant =
                git_output(root, &["commit-tree", &tree, "-p", &base, "-m", "variant"]).unwrap();
            let missing =
                refused_paths(content_containment(&nested, &candidate, &variant).unwrap());
            assert_eq!(
                missing,
                vec![(String::from_utf8_lossy(path).into_owned(), "missing")],
                "dropping {path:?}"
            );
        }

        // The executable bit and the submodule commit must match too.
        let mut entries = candidate_entries.clone();
        entries[0].0 = "100644";
        entries[5].1 = candidate.clone();
        let tree = tree_of(root, &entries);
        let variant =
            git_output(root, &["commit-tree", &tree, "-p", &base, "-m", "variant"]).unwrap();
        let mut missing =
            refused_paths(content_containment(&nested, &candidate, &variant).unwrap());
        missing.sort();
        assert_eq!(
            missing,
            vec![
                ("submodule".to_string(), "different, and not a regular file"),
                ("tool.sh".to_string(), "different file mode"),
            ]
        );
    }
}

#[cfg(test)]
mod added_line_tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn repo(files: &[(&str, &[u8])]) -> (TempDir, String) {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test"]);
        git(root, &["config", "commit.gpgsign", "false"]);
        git(root, &["checkout", "-q", "-b", "trunk"]);
        let base = commit(root, files);
        (temp, base)
    }

    /// Write `files` (empty content deletes the path) and commit them.
    fn commit(root: &Path, files: &[(&str, &[u8])]) -> String {
        for (path, content) in files {
            if content.is_empty() {
                fs::remove_file(root.join(path)).unwrap();
            } else {
                fs::write(root.join(path), content).unwrap();
            }
        }
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "change", "--allow-empty"]);
        git_output(root, &["rev-parse", "HEAD"]).unwrap()
    }

    /// Found in review. A line one commit adds and a later commit removes is
    /// not in the work, so it is not reported as the work's code.
    #[test]
    fn own_added_lines_are_the_ones_that_remain() {
        let (temp, base) = repo(&[("a.py", b"x = 1\n")]);
        let root = temp.path();
        git(root, &["checkout", "-q", "-b", "topic"]);
        commit(root, &[("a.py", b"x = 1\ny = get_quantile(5)\n")]);
        let head = commit(root, &[("a.py", b"x = 1\ny = 2\n")]);
        let texts: Vec<String> = own_added_lines(root, &base, &head, Some("topic"))
            .unwrap()
            .into_iter()
            .map(|line| line.text)
            .collect();
        assert_eq!(texts, ["y = 2"]);
    }

    #[test]
    fn added_lines_carry_their_place_and_are_not_confused_with_headers() {
        let diff = "diff --git a.py a.py\n--- a.py\n+++ a.py\n@@ -1,2 +1,2 @@ def x\n-old\n--- gone\n+new\n+++ kept\n@@ -9,0 +10 @@\n+last\ndiff --git b.py b.py\n--- b.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n";
        let places: Vec<_> = parse_added_lines(diff)
            .into_iter()
            .map(|line| (line.file, line.line, line.text))
            .collect();
        assert_eq!(
            places,
            [
                ("a.py".to_string(), 1, "new".to_string()),
                ("a.py".to_string(), 2, "++ kept".to_string()),
                ("a.py".to_string(), 10, "last".to_string()),
            ]
        );
    }

    #[test]
    fn added_lines_are_a_per_line_multiset_that_ignores_whitespace_blanks_and_moves() {
        let base = b"fn a() {\n}\n\nfn b() {\n}\n";
        // `fn b` moves above `fn a`, a second closing brace and a new
        // function arrive, and whitespace changes on a line already there.
        let candidate = b"fn b() {\n}\n\n  fn   a() {  \n}\n\n\nfn c() {\n    call();\n}\n";
        let added = added_lines(base, candidate);
        let mut added: Vec<(String, usize)> = added.into_iter().collect();
        added.sort();
        assert_eq!(
            added,
            vec![
                ("call();".to_string(), 1),
                ("fn c() {".to_string(), 1),
                ("}".to_string(), 1),
            ]
        );
        assert_eq!(normalize_line("\t let  x =\t1; \r"), "let x = 1;");
        assert!(line_counts(b"\n  \n\t\n").is_empty());
    }

    #[test]
    fn a_landing_that_drops_added_lines_is_reported_per_file() {
        let (temp, base) = repo(&[
            ("kept.txt", b"one\n"),
            ("partial.txt", b"head\ntail\n"),
            ("gone.txt", b"start\n"),
            ("image.bin", b"\0\x01old"),
        ]);
        let root = temp.path();
        git(root, &["checkout", "-q", "-b", "candidate"]);
        let candidate = commit(
            root,
            &[
                ("kept.txt", b"one\ntwo\n"),
                (
                    "partial.txt",
                    b"head\nadded one\nadded two\nadded three\ntail\n",
                ),
                ("gone.txt", b"start\nnew line\n"),
                ("image.bin", b"\0\x01new"),
            ],
        );
        git(root, &["checkout", "-q", "trunk"]);
        // The landing keeps kept.txt as the candidate wrote it, re-indents one
        // added line and drops another, deletes gone.txt, and changes the
        // binary file again.
        let landed = commit(
            root,
            &[
                ("kept.txt", b"one\ntwo\n"),
                ("partial.txt", b"head\n    added one\nadded three\ntail\n"),
                ("gone.txt", b""),
                ("image.bin", b"\0\x01other"),
            ],
        );
        let survival = added_line_survival(root, &base, &candidate, &landed).unwrap();
        assert_eq!(survival.files_checked, 4);
        assert_eq!(
            survival.dropped,
            vec![
                DroppedFile {
                    path: "gone.txt".to_string(),
                    lines_added: 1,
                    lines_missing: 1,
                    absent: true,
                },
                DroppedFile {
                    path: "partial.txt".to_string(),
                    lines_added: 3,
                    lines_missing: 1,
                    absent: false,
                },
            ]
        );
        assert_eq!(survival.not_compared, vec!["image.bin".to_string()]);
    }

    #[test]
    fn a_landing_that_holds_every_added_line_reports_nothing() {
        let (temp, base) = repo(&[("notes.txt", b"a\nb\n")]);
        let root = temp.path();
        git(root, &["checkout", "-q", "-b", "candidate"]);
        let candidate = commit(root, &[("notes.txt", b"a\nnew\nb\n")]);
        // The candidate itself, and a later commit that keeps its line and
        // adds others, both hold everything it added.
        let survival = added_line_survival(root, &base, &candidate, &candidate).unwrap();
        assert_eq!(
            survival,
            AddedLineSurvival {
                files_checked: 1,
                ..Default::default()
            }
        );
        let later = commit(
            root,
            &[("notes.txt", b"z\na\nnew\nb\n"), ("more.txt", b"x\n")],
        );
        let survival = added_line_survival(root, &base, &candidate, &later).unwrap();
        assert_eq!(
            survival,
            AddedLineSurvival {
                files_checked: 1,
                ..Default::default()
            }
        );
    }
}

#[cfg(test)]
mod pair_merge_tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// A repository whose `trunk` holds `shared.txt`, plus a branch per entry
    /// in `branches` that rewrites it, returning each branch's commit.
    fn pair_repo(branches: &[(&str, &str)]) -> (TempDir, PathBuf, Vec<String>) {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "-b", "trunk"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join("shared.txt"), "one\ntwo\nthree\n").unwrap();
        git(&root, &["add", "shared.txt"]);
        git(&root, &["commit", "-qm", "base"]);
        let mut commits = Vec::new();
        for (branch, content) in branches {
            git(&root, &["checkout", "-q", "-b", branch, "trunk"]);
            fs::write(root.join("shared.txt"), content).unwrap();
            git(&root, &["commit", "-qam", branch]);
            commits.push(git(&root, &["rev-parse", "HEAD"]));
        }
        git(&root, &["checkout", "-q", "trunk"]);
        let common = PathBuf::from(git(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ));
        (temp, common, commits)
    }

    fn registered_worktrees(common: &Path) -> Vec<String> {
        let output = repository_output(common, &["worktree", "list", "--porcelain"]).unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn two_commits_merge_cleanly_or_name_the_paths_that_conflict() {
        let (_temp, common, commits) = pair_repo(&[
            ("first", "ONE\ntwo\nthree\n"),
            ("second", "one\ntwo\nTHREE\n"),
            ("third", "uno\ntwo\nthree\n"),
        ]);
        let clean = merge_commits(&common, &commits[0], &commits[1]).unwrap();
        assert!(clean.clean);
        assert!(clean.conflicted_paths.is_empty());
        assert_eq!(clean.merge_bases.len(), 1);
        let merged = git(
            &common,
            &["cat-file", "-p", &format!("{}:shared.txt", clean.tree)],
        );
        assert_eq!(merged, "ONE\ntwo\nTHREE");

        let conflicted = merge_commits(&common, &commits[0], &commits[2]).unwrap();
        assert!(!conflicted.clean);
        assert_eq!(conflicted.conflicted_paths, vec!["shared.txt".to_string()]);

        // Both candidates changed the file, each relative to its own base.
        assert_eq!(
            changed_paths_in(&common, Some(&clean.merge_bases[0]), &commits[0]).unwrap(),
            vec!["shared.txt".to_string()]
        );
        assert_eq!(
            changed_paths_in(&common, None, &commits[0]).unwrap(),
            vec!["shared.txt".to_string()]
        );
    }

    #[test]
    fn commits_with_no_shared_history_or_that_are_not_ids_are_refused() {
        let (_temp, common, commits) = pair_repo(&[("first", "ONE\ntwo\nthree\n")]);
        let empty_tree = String::from_utf8_lossy(
            &repository_output(&common, &["hash-object", "-t", "tree", "--stdin"])
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        let orphan = commit_merged_tree(&common, &empty_tree, &[], "orphan").unwrap();
        let error = merge_commits(&common, &commits[0], &orphan)
            .unwrap_err()
            .to_string();
        assert!(error.contains("share no history"), "{error}");
        for bad in ["HEAD", "--output=/tmp/x", "abc123"] {
            let error = merge_commits(&common, &commits[0], bad)
                .unwrap_err()
                .to_string();
            assert!(error.starts_with("INVALID_INPUT:"), "{bad}: {error}");
        }
    }

    #[test]
    fn the_throwaway_merge_commit_is_reproducible_and_needs_no_identity() {
        let (_temp, common, commits) = pair_repo(&[
            ("first", "ONE\ntwo\nthree\n"),
            ("second", "one\ntwo\nTHREE\n"),
        ]);
        // No identity anywhere: the repository's own is removed, and the test
        // process may have none either.
        git(&common, &["config", "--unset", "user.name"]);
        git(&common, &["config", "--unset", "user.email"]);
        git(&common, &["config", "commit.gpgsign", "true"]);
        let merge = merge_commits(&common, &commits[0], &commits[1]).unwrap();
        let parents = [commits[0].as_str(), commits[1].as_str()];
        let first = commit_merged_tree(&common, &merge.tree, &parents, "pair").unwrap();
        let second = commit_merged_tree(&common, &merge.tree, &parents, "pair").unwrap();
        assert_eq!(first, second);
        assert_eq!(
            git(
                &common,
                &["rev-parse", &format!("{first}^1"), &format!("{first}^2")]
            ),
            format!("{}\n{}", commits[0], commits[1])
        );
    }

    /// A checkout filter or merge driver is a program of the repository's, and
    /// runs before the check's own timeout starts. One that hangs is killed,
    /// with the checkout it was part of.
    #[cfg(unix)]
    #[test]
    fn a_git_step_that_hangs_is_killed_with_everything_it_started() {
        let (temp, common, _commits) = pair_repo(&[]);
        let marker = temp.path().join("survived");
        let mut command = repository_git(&common);
        command.args([
            "-c",
            &format!("alias.hang=!sleep 4; touch '{}'", marker.display()),
            "hang",
        ]);
        let started = Instant::now();
        let error = bounded_output(command, "hang", Duration::from_secs(1))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("RESOURCE_LIMIT:"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(3), "{error}");
        std::thread::sleep(Duration::from_secs(4));
        assert!(!marker.exists(), "what Git started was left running");
    }

    #[test]
    fn a_temporary_worktree_runs_no_hooks_and_leaves_nothing_registered() {
        let (temp, common, commits) = pair_repo(&[("first", "ONE\ntwo\nthree\n")]);
        let marker = temp.path().join("hook-ran");
        let hook = common.join("hooks").join("post-checkout");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let before = registered_worktrees(&common);

        let worktree = TemporaryWorktree::create(&common, &commits[0]).unwrap();
        let path = worktree.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        // Git for Windows checks text out with CRLF unless told otherwise.
        assert_eq!(
            fs::read_to_string(path.join("shared.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "ONE\ntwo\nthree\n"
        );
        assert!(registered_worktrees(&common).len() == before.len() + 1);
        assert!(!marker.exists(), "the post-checkout hook ran");
        worktree.remove().unwrap();
        assert!(!root.exists(), "{} was left behind", root.display());
        assert_eq!(registered_worktrees(&common), before);

        // Dropping it without `remove` cleans up the same way.
        let dropped = TemporaryWorktree::create(&common, &commits[0]).unwrap();
        let root = dropped.path().parent().unwrap().to_path_buf();
        drop(dropped);
        assert!(!root.exists());
        assert_eq!(registered_worktrees(&common), before);
    }

    #[test]
    fn cleanup_removes_only_its_own_registration_when_git_cannot() {
        let (temp, common, commits) = pair_repo(&[("first", "ONE\ntwo\nthree\n")]);
        // Another worktree whose directory has gone missing, as on an
        // unmounted disk: its registration must survive our cleanup.
        let missing = temp.path().join("elsewhere");
        git(
            &common,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                missing.to_str().unwrap(),
                &commits[0],
            ],
        );
        fs::remove_dir_all(&missing).unwrap();
        let before = registered_worktrees(&common);

        let worktree = TemporaryWorktree::create(&common, &commits[0]).unwrap();
        let root = worktree.path().parent().unwrap().to_path_buf();
        // Break the checkout so `git worktree remove` refuses it.
        fs::remove_file(worktree.path().join(".git")).unwrap();
        worktree.remove().unwrap();
        assert!(!root.exists());
        assert_eq!(registered_worktrees(&common), before);
    }
}
