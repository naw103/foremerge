//! Opt-in Git hooks.
//!
//! There is one: a `prepare-commit-msg` hook that writes a
//! `Foremerge-Intent: <id>` trailer, one per intent still under way in the
//! committing worktree, so the link between an intent and the commits that
//! implement it lives in Git itself. It is visible in `git log`, survives
//! without Foremerge, and gives `record_commit` an anchor to reconcile against.
//!
//! The trailer is provenance, not attestation. Anyone who writes a commit
//! message can write one, an agent included, so nothing here treats it as
//! proof of anything.
//!
//! Only `foremerge hooks install` installs the hook; `setup` never does. The
//! hook must never block or noticeably slow a commit, so the script it
//! installs exits 0 whatever happens, and [`prepare_commit_msg`], which it
//! runs, swallows every failure. It reads the ledger read-only and does
//! nothing at all in a repository without one.

use crate::Store;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The trailer key the hook writes and `record_commit` reads.
pub const TRAILER_KEY: &str = "Foremerge-Intent";

/// The one hook Foremerge installs.
pub const HOOK_NAME: &str = "prepare-commit-msg";

/// The line that marks a hook file as Foremerge's. A hook without it is
/// someone else's and is never overwritten or removed.
const MARKER: &str = "# foremerge-managed: prepare-commit-msg";

/// What a hook that chains to ours runs; `status` and `uninstall` look for it
/// in a hook that is not ours.
const RUNNER_ARGUMENTS: &str = "hooks prepare-commit-msg";

/// Intent statuses that end the work. Every other status is work still under
/// way. An ACCEPTED intent counts as ended because its work is pinned at the
/// accepted commit, so commits made after acceptance are not part of it.
const ENDED_INTENT_STATUSES: [&str; 3] = ["ACCEPTED", "COMMITTED", "DISCARDED"];

/// Where the hook is, or would be, and what is there.
#[derive(Debug, Clone, Serialize)]
pub struct HookReport {
    pub hook: &'static str,
    /// `install`: `installed`, `updated` (its text or its missing executable
    /// permission was repaired) or `unchanged`. `uninstall`: `removed` or
    /// `absent`, or `foreign` or `chained` when the file there is not
    /// Foremerge's and was left alone. `status`: `installed`, `outdated`
    /// (Foremerge's, but not what this build would write), `not_executable`
    /// (Foremerge's, but Git ignores it), `absent`, `foreign`, or `chained`
    /// (not Foremerge's, but it runs the Foremerge hook).
    pub state: &'static str,
    pub path: PathBuf,
    pub hooks_dir: PathBuf,
    /// The configured `core.hooksPath`, when it is what chose `hooks_dir`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core_hooks_path: Option<String>,
    /// The ledger the hook reads in this worktree: the repository's own. A
    /// custom one is never recorded in the hook, which every worktree, and
    /// with `core.hooksPath` other repositories, share.
    pub ledger: PathBuf,
    pub ledger_exists: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Where Git looks for hooks from `cwd`, and the ledger beside it.
struct HookLocation {
    hooks_dir: PathBuf,
    core_hooks_path: Option<String>,
    ledger: PathBuf,
    /// The ledger `--database` or `FOREMERGE_DB` named, when it is not the
    /// repository's own.
    custom_ledger: Option<PathBuf>,
}

impl HookLocation {
    fn find(cwd: &Path, database: Option<&Path>) -> Result<Self> {
        // `--git-path hooks` is the directory Git itself runs hooks from:
        // `core.hooksPath` when set, resolved as Git resolves it, otherwise
        // the common directory's `hooks`, shared by every worktree.
        let output = git_lines(
            cwd,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-common-dir",
                "--git-path",
                "hooks",
            ],
        )
        .map_err(|error| {
            anyhow::anyhow!(
                "INVALID_INPUT: hooks are managed from inside a Git worktree, and {} is not in one: {error:#}",
                cwd.display()
            )
        })?;
        let [common_dir, hooks_dir] = output.as_slice() else {
            bail!("git rev-parse named no common directory and hooks directory");
        };
        let core_hooks_path = git_lines(cwd, &["config", "--get", "core.hooksPath"])
            .ok()
            .and_then(|lines| lines.into_iter().next())
            .filter(|value| !value.is_empty());
        let ledger = ledger_path(cwd, Path::new(common_dir), None);
        let custom_ledger = database
            .map(|database| ledger_path(cwd, Path::new(common_dir), Some(database)))
            .filter(|custom| !same_path(custom, &ledger));
        Ok(Self {
            hooks_dir: PathBuf::from(hooks_dir),
            core_hooks_path,
            ledger,
            custom_ledger,
        })
    }

    fn report(&self, state: &'static str) -> HookReport {
        HookReport {
            hook: HOOK_NAME,
            state,
            path: self.hooks_dir.join(HOOK_NAME),
            hooks_dir: self.hooks_dir.clone(),
            core_hooks_path: self.core_hooks_path.clone(),
            ledger: self.ledger.clone(),
            ledger_exists: self.ledger.is_file(),
            warnings: Vec::new(),
        }
    }
}

/// Whether two paths name one file, through links and relative parts when both
/// can be resolved. A ledger that does not exist yet is compared by its
/// directory.
fn same_path(left: &Path, right: &Path) -> bool {
    let resolve = |path: &Path| {
        path.canonicalize().ok().or_else(|| {
            let parent = path.parent()?.canonicalize().ok()?;
            Some(parent.join(path.file_name()?))
        })
    };
    left == right || matches!((resolve(left), resolve(right)), (Some(a), Some(b)) if a == b)
}

/// What is at the hook's path.
enum Existing {
    Absent,
    Ours { text: String, executable: bool },
    Foreign { chained: bool },
}

/// Whether Git will run this file. Git ignores a hook without execute
/// permission. Windows has no such permission, and Git there runs any hook.
#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    true
}

fn existing_hook(path: &Path) -> Result<Existing> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Existing::Absent),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", path.display()));
        }
    };
    // A link or anything else that is not a plain file is someone's
    // arrangement, whatever it points at.
    if !metadata.is_file() {
        return Ok(Existing::Foreign { chained: false });
    }
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if text.lines().any(|line| line.trim() == MARKER) {
        Ok(Existing::Ours {
            text,
            executable: is_executable(&metadata),
        })
    } else {
        Ok(Existing::Foreign {
            chained: text.contains(RUNNER_ARGUMENTS),
        })
    }
}

/// Install the `prepare-commit-msg` hook where Git will run it from `cwd`.
///
/// Refuses, changing nothing, when a hook Foremerge did not write is already
/// there, and says how to call ours from it instead. Refuses a custom ledger
/// too: one script serves every worktree, so it can only read each
/// repository's own.
pub fn install(cwd: &Path, database: Option<&Path>, executable: &Path) -> Result<HookReport> {
    let location = HookLocation::find(cwd, database)?;
    if let Some(custom) = &location.custom_ledger {
        bail!(
            "INVALID_INPUT: the commit hook reads the repository's own ledger, {}, and cannot be installed for {}. Nothing was changed. Run `foremerge hooks install` without --database and with FOREMERGE_DB unset to install it for the repository's own ledger",
            location.ledger.display(),
            custom.display()
        );
    }
    let path = location.hooks_dir.join(HOOK_NAME);
    let script = hook_script(executable);
    let state = match existing_hook(&path)? {
        Existing::Foreign { chained } => {
            let already = if chained {
                " It already appears to run the Foremerge hook."
            } else {
                ""
            };
            bail!(
                "HOOK_EXISTS: {} is not a hook Foremerge installed, so it is left as it is.{already} To add the {TRAILER_KEY} trailer from it, add this line to it: {}",
                path.display(),
                chain_line(executable)
            );
        }
        Existing::Ours { text, .. } if is_edited(&text) => bail!(
            "HOOK_EXISTS: {} was installed by Foremerge and has been edited since, so it is left as it is. To update it, move your own lines elsewhere, delete the file and run `foremerge hooks install` again",
            path.display()
        ),
        Existing::Ours { text, executable } if text == script && executable => "unchanged",
        Existing::Ours { .. } => "updated",
        Existing::Absent => "installed",
    };
    if state != "unchanged" {
        write_hook(&location.hooks_dir, &path, &script)?;
    }
    let mut report = location.report(state);
    report.warnings = install_warnings(&report);
    Ok(report)
}

/// Remove the hook if Foremerge installed it. A hook Foremerge did not write
/// is left alone, and the report says so.
pub fn uninstall(cwd: &Path, database: Option<&Path>) -> Result<HookReport> {
    let location = HookLocation::find(cwd, database)?;
    let path = location.hooks_dir.join(HOOK_NAME);
    let mut report = match existing_hook(&path)? {
        Existing::Absent => location.report("absent"),
        Existing::Ours { text, .. } if is_edited(&text) => {
            let mut report = location.report("edited");
            report.warnings.push(format!(
                "{} was installed by Foremerge and has been edited since, so it was left as it is; delete it, or the lines from `{MARKER}` on that Foremerge wrote, by hand",
                path.display()
            ));
            report
        }
        Existing::Ours { .. } => {
            std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
            location.report("removed")
        }
        Existing::Foreign { chained } => {
            let mut report = location.report(if chained { "chained" } else { "foreign" });
            report.warnings.push(if chained {
                format!(
                    "{} is not a hook Foremerge installed, so it was left as it is; it runs the Foremerge hook, so remove the line that runs `{RUNNER_ARGUMENTS}` from it by hand",
                    path.display()
                )
            } else {
                format!(
                    "{} is not a hook Foremerge installed, so it was left as it is",
                    path.display()
                )
            });
            report
        }
    };
    report.warnings.extend(core_hooks_path_warning(&report));
    Ok(report)
}

/// Say whether the hook is installed where Git will run it from `cwd`.
pub fn status(cwd: &Path, database: Option<&Path>, executable: &Path) -> Result<HookReport> {
    let location = HookLocation::find(cwd, database)?;
    let path = location.hooks_dir.join(HOOK_NAME);
    let state = match existing_hook(&path)? {
        Existing::Absent => "absent",
        Existing::Ours {
            executable: false, ..
        } => "not_executable",
        Existing::Ours { text, .. } if is_edited(&text) => "edited",
        Existing::Ours { text, .. } if text == hook_script(executable) => "installed",
        Existing::Ours { .. } => "outdated",
        Existing::Foreign { chained: true } => "chained",
        Existing::Foreign { chained: false } => "foreign",
    };
    let mut report = location.report(state);
    if state == "not_executable" {
        report.warnings.push(
            "the installed hook is not executable, so Git ignores it and commits get no trailer; run `foremerge hooks install` to repair it".to_string(),
        );
    }
    if let Some(custom) = &location.custom_ledger {
        report.warnings.push(format!(
            "the hook reads {}, not {}, which --database or FOREMERGE_DB names here",
            location.ledger.display(),
            custom.display()
        ));
    }
    if state == "edited" {
        report.warnings.push(
            "the installed hook has been edited since Foremerge wrote it, so `foremerge hooks install` and `uninstall` leave it alone".to_string(),
        );
    }
    if state == "outdated" {
        report.warnings.push(
            "the installed hook is Foremerge's but not what this build writes, for example because it names another Foremerge binary; run `foremerge hooks install` to update it".to_string(),
        );
    }
    report.warnings.extend(install_warnings(&report));
    Ok(report)
}

fn install_warnings(report: &HookReport) -> Vec<String> {
    let mut warnings = Vec::new();
    if !report.ledger_exists {
        warnings.push(format!(
            "there is no Foremerge ledger at {} yet, so the hook does nothing until `foremerge init` or `foremerge setup` creates one",
            report.ledger.display()
        ));
    }
    warnings.extend(core_hooks_path_warning(report));
    warnings
}

fn core_hooks_path_warning(report: &HookReport) -> Option<String> {
    report.core_hooks_path.as_ref().map(|configured| {
        format!(
            "core.hooksPath is set to {configured}, so the hook lives in {} and every repository using that directory runs it; it does nothing in a repository without a Foremerge ledger",
            report.hooks_dir.display()
        )
    })
}

fn write_hook(hooks_dir: &Path, path: &Path, script: &str) -> Result<()> {
    std::fs::create_dir_all(hooks_dir)
        .with_context(|| format!("create hooks directory {}", hooks_dir.display()))?;
    // Written beside the hook and renamed over it, so Git never runs a
    // half-written script.
    let staging = hooks_dir.join(format!(".{HOOK_NAME}.foremerge-{}", std::process::id()));
    std::fs::write(&staging, script).with_context(|| format!("write {}", staging.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("make {} executable", staging.display()))?;
    }
    std::fs::rename(&staging, path).with_context(|| {
        let _ = std::fs::remove_file(&staging);
        format!("install {}", path.display())
    })
}

/// Whether a hook Foremerge installed holds anything Foremerge did not write.
///
/// Replacing or removing it would then delete someone's lines. Only the line
/// naming the binary varies between scripts Foremerge wrote. When a release
/// changes the script, the texts earlier releases wrote belong here too, or
/// every hook they installed reads as edited.
fn is_edited(text: &str) -> bool {
    let without_binary = |script: &str| {
        script
            .lines()
            .filter(|line| !line.starts_with("foremerge='"))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    without_binary(text) != without_binary(&hook_script(Path::new("foremerge")))
}

/// The hook script. It runs the Foremerge binary that installed it, or the
/// one on `PATH` when that is gone, and exits 0 whatever happens, so a
/// missing binary, a broken ledger or anything else can never block a commit.
pub fn hook_script(executable: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         {MARKER}\n\
         # Installed by `foremerge hooks install`; `foremerge hooks uninstall` removes it.\n\
         # Adds a {TRAILER_KEY} trailer for each intent under way in this worktree.\n\
         # The trailer is provenance, not attestation: anyone can write one.\n\
         # It never blocks a commit: whatever happens, it exits 0.\n\
         foremerge={executable}\n\
         [ -x \"$foremerge\" ] || foremerge=$(command -v foremerge 2>/dev/null) || exit 0\n\
         \"$foremerge\" {RUNNER_ARGUMENTS} \"$@\" >/dev/null 2>&1\n\
         exit 0\n",
        executable = shell_quote(&shell_path(executable)),
    )
}

/// The line that runs Foremerge's hook from someone else's
/// `prepare-commit-msg`.
pub fn chain_line(executable: &Path) -> String {
    format!(
        "{} {RUNNER_ARGUMENTS} \"$@\" >/dev/null 2>&1 || true",
        shell_quote(&shell_path(executable))
    )
}

/// A path as the hook's shell reads it. Git for Windows runs hooks with its
/// own `sh`, which reads forward slashes.
fn shell_path(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// What the installed hook runs, with Git's `prepare-commit-msg` arguments.
///
/// Never fails and never prints: every problem means the commit goes ahead
/// without a trailer. Returns the intents it wrote trailers for, for tests.
pub fn prepare_commit_msg(
    cwd: &Path,
    database: Option<&Path>,
    message_file: &Path,
    source: Option<&str>,
) -> Vec<String> {
    add_intent_trailers(cwd, database, message_file, source).unwrap_or_default()
}

fn add_intent_trailers(
    cwd: &Path,
    database: Option<&Path>,
    message_file: &Path,
    source: Option<&str>,
) -> Result<Vec<String>> {
    // A merge commit records where two lines of work met, not one intent's
    // work. With no source, the message is about to be written in the editor
    // and has no text yet, and with `template` it is an untouched template:
    // Git aborts a commit left like either, and a trailer alone would make it
    // commit instead.
    if matches!(source, None | Some("merge" | "template")) {
        return Ok(Vec::new());
    }
    let message_file = if message_file.is_absolute() {
        message_file.to_path_buf()
    } else {
        cwd.join(message_file)
    };
    let message =
        std::fs::read(&message_file).with_context(|| format!("read {}", message_file.display()))?;
    let message = String::from_utf8_lossy(&message);
    // An agent may have written the trailer itself, or the commit is being
    // amended or rewritten: what is there stays as it is.
    let separators = git_lines(cwd, &["config", "--get", "trailer.separators"])
        .ok()
        .and_then(|lines| lines.into_iter().next())
        .unwrap_or_default();
    if carries_intent_trailer(&message, &separators) {
        return Ok(Vec::new());
    }
    let Some(active) = worktree_active_intents(cwd, database)? else {
        return Ok(Vec::new());
    };
    if active.intent_ids.is_empty() {
        return Ok(Vec::new());
    }
    // `git commit -m ""` and the like: Git aborts on an empty message, and a
    // trailer alone would make it commit instead.
    let comments = comment_handling(cwd);
    if message_is_empty(cwd, &message, comments)? {
        return Ok(Vec::new());
    }
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd);
    if comments == Comments::Kept {
        // Every line is text here, so none may be taken for a trailing
        // comment that the trailer has to go above.
        command.args(["-c", "core.commentChar=\u{1}"]);
    }
    command.args([
        "interpret-trailers",
        "--in-place",
        // A commit message has no divider: a `---` line in it is text, to
        // Git's own reader too.
        "--no-divider",
        "--where",
        "end",
        "--if-exists",
        "addIfDifferent",
        "--if-missing",
        "add",
    ]);
    for intent_id in &active.intent_ids {
        // `=` is read here whatever `trailer.separators` says, and Git writes
        // the separator that setting names, which is the one it reads back.
        command
            .arg("--trailer")
            .arg(format!("{TRAILER_KEY}={intent_id}"));
    }
    let status = command
        .arg(&message_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("run git interpret-trailers")?;
    if !status.success() {
        bail!("git interpret-trailers failed with {status}");
    }
    Ok(active.intent_ids)
}

/// Whether a commit message already has a `Foremerge-Intent` line, written by
/// anyone. Deliberately broader than Git's trailer parser: any such line
/// means someone has said which intent this is, and the hook stays out of it.
/// `separators` is the configured `trailer.separators`; `:` and `=` count
/// whatever it holds.
pub fn carries_intent_trailer(message: &str, separators: &str) -> bool {
    message.lines().any(|line| {
        line.split_once(|character| {
            matches!(character, ':' | '=') || separators.contains(character)
        })
        .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case(TRAILER_KEY))
    })
}

/// What Git will do with the message's comment lines when it commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Comments {
    /// They are text: a subject may begin with `#`.
    Kept,
    /// They are removed, and everything below a scissors line with them.
    Stripped,
}

/// By Git's rule, comment lines are stripped only from a message that was
/// edited, unless `commit.cleanup` says otherwise. Git sets `GIT_EDITOR=:` for
/// this hook when no editor will open. A `--cleanup` given on the command line
/// is not passed to hooks, so it cannot be seen here.
fn comment_handling(cwd: &Path) -> Comments {
    let configured = git_lines(cwd, &["config", "--get", "commit.cleanup"])
        .ok()
        .and_then(|lines| lines.into_iter().next());
    let edited = std::env::var_os("GIT_EDITOR").is_none_or(|editor| editor != ":");
    match configured.as_deref() {
        Some("strip") => Comments::Stripped,
        Some("whitespace" | "verbatim") => Comments::Kept,
        _ if edited => Comments::Stripped,
        _ => Comments::Kept,
    }
}

/// Whether the message has no text once Git has cleaned it up.
fn message_is_empty(cwd: &Path, message: &str, comments: Comments) -> Result<bool> {
    use std::io::Write;
    if comments == Comments::Kept {
        return Ok(message.trim().is_empty());
    }
    let kept: String = message
        .lines()
        .take_while(|line| !is_scissors_line(line))
        .flat_map(|line| [line, "\n"])
        .collect();
    let mut child = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["stripspace", "--strip-comments"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("run git stripspace")?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("open git stripspace input"))?
        .write_all(kept.as_bytes())
        .context("write to git stripspace")?;
    let output = child.wait_with_output().context("run git stripspace")?;
    if !output.status.success() {
        bail!("git stripspace failed with {}", output.status);
    }
    Ok(output.stdout.iter().all(u8::is_ascii_whitespace))
}

/// The line `git commit --verbose` writes above the diff it appends, with any
/// comment character. Git discards it and everything below.
fn is_scissors_line(line: &str) -> bool {
    let mut characters = line.chars();
    characters.next().is_some()
        && characters.as_str() == " ------------------------ >8 ------------------------"
}

/// The intents still under way for the agents registered with one worktree.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ActiveIntents {
    /// The worktree's root, canonicalized.
    pub worktree: PathBuf,
    /// The ledger that was read.
    pub database: PathBuf,
    /// Agents registered with this worktree, in registration order.
    pub agent_ids: Vec<String>,
    /// Their intents that have not ended, oldest first.
    pub intent_ids: Vec<String>,
}

/// The intents under way in the worktree holding `cwd`, or `None` when the
/// repository has no ledger.
///
/// Read-only: it opens the ledger as `doctor` does, never creating,
/// initializing or migrating one, and refuses a ledger at another schema or
/// bound to another repository. It costs one Git process.
pub fn worktree_active_intents(
    cwd: &Path,
    database: Option<&Path>,
) -> Result<Option<ActiveIntents>> {
    let lines = git_lines(
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ],
    )?;
    let [root, common_dir] = lines.as_slice() else {
        bail!("git rev-parse named no worktree root and common directory");
    };
    let root = PathBuf::from(root);
    let root = root.canonicalize().unwrap_or(root);
    let common_dir = PathBuf::from(common_dir);
    let database = ledger_path(cwd, &common_dir, database);
    if !database.is_file() {
        return Ok(None);
    }
    let store = Store::open_existing_read_only(&database)?;
    store.ensure_current_schema()?;
    crate::service::ensure_ledger_repository(&database, &common_dir)?;
    let conn = store.lock()?;
    let (agent_ids, intent_ids) = active_intents(&conn, &root)?;
    Ok(Some(ActiveIntents {
        worktree: root,
        database,
        agent_ids,
        intent_ids,
    }))
}

/// The agents registered with the worktree at `root`, in registration order,
/// and their intents that have not ended, oldest first.
pub(crate) fn active_intents(
    conn: &rusqlite::Connection,
    root: &Path,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut agent_ids = Vec::new();
    let mut intent_ids = Vec::new();
    // Registration stores the canonical worktree root, so the comparison is
    // canonical too: a symlinked spelling of the same worktree still matches.
    let mut agents = conn.prepare(
        "SELECT id, worktree FROM agents WHERE worktree IS NOT NULL
         ORDER BY registered_at, id",
    )?;
    let registered = agents.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for agent in registered {
        let (id, worktree) = agent?;
        let worktree = PathBuf::from(worktree);
        if worktree.canonicalize().unwrap_or(worktree) == root {
            agent_ids.push(id);
        }
    }
    if !agent_ids.is_empty() {
        let mut intents = conn.prepare(
            "SELECT id, agent_id FROM intents WHERE status NOT IN (?1, ?2, ?3)
             ORDER BY created_at, id",
        )?;
        let open = intents.query_map(ENDED_INTENT_STATUSES, |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for intent in open {
            let (id, agent_id) = intent?;
            if agent_ids.contains(&agent_id) {
                intent_ids.push(id);
            }
        }
    }
    Ok((agent_ids, intent_ids))
}

/// The ledger for a repository: `--database` (or `FOREMERGE_DB`) when given,
/// resolved against `cwd`, otherwise the one in the Git common directory.
fn ledger_path(cwd: &Path, common_dir: &Path, database: Option<&Path>) -> PathBuf {
    match database {
        Some(database) if database.is_absolute() => database.to_path_buf(),
        Some(database) => cwd.join(database),
        None => common_dir.join("foremerge").join("state.sqlite3"),
    }
}

/// A Git command's stdout as trimmed lines. A failure carries Git's stderr.
fn git_lines(cwd: &Path, args: &[&str]) -> Result<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_already_naming_an_intent_is_recognised_in_any_case() {
        assert!(carries_intent_trailer(
            "Subject\n\nBody\n\nForemerge-Intent: int_1\n",
            ""
        ));
        assert!(carries_intent_trailer(
            "Subject\n\nforemerge-intent: int_1",
            ""
        ));
        assert!(carries_intent_trailer(
            "Subject\n\nForemerge-Intent : int_1",
            ""
        ));
        assert!(!carries_intent_trailer(
            "Subject\n\nSigned-off-by: a <a@b>\n",
            ""
        ));
        assert!(!carries_intent_trailer(
            "Subject mentions Foremerge-Intent without a colon\n",
            ""
        ));
        // Whatever separator wrote it: `=` is always Git's to read, and others
        // are when the repository configures them.
        assert!(carries_intent_trailer("S\n\nForemerge-Intent= int_1\n", ""));
        assert!(carries_intent_trailer(
            "S\n\nForemerge-Intent% int_1\n",
            "%:"
        ));
        assert!(!carries_intent_trailer(
            "S\n\nForemerge-Intent% int_1\n",
            ":"
        ));
        // A comment line is not a trailer, so the editor's help text, which
        // might quote one, does not stop the hook.
        assert!(!carries_intent_trailer("# Foremerge-Intent: int_1\n", ""));
    }

    #[test]
    fn a_verbose_commit_is_judged_on_the_text_above_its_scissors_line() {
        assert!(is_scissors_line(
            "# ------------------------ >8 ------------------------"
        ));
        assert!(is_scissors_line(
            "; ------------------------ >8 ------------------------"
        ));
        assert!(!is_scissors_line(
            "------------------------ >8 ------------------------"
        ));
        let cwd = std::env::temp_dir();
        let verbose = "\n# Please enter the commit message\n# ------------------------ >8 ------------------------\n# Do not modify or remove the line above.\ndiff --git a/x b/x\n+added\n";
        assert!(message_is_empty(&cwd, verbose, Comments::Stripped).unwrap());
        assert!(
            !message_is_empty(&cwd, &format!("Subject\n{verbose}"), Comments::Stripped).unwrap()
        );
        assert!(message_is_empty(&cwd, "\n\n# only comments\n", Comments::Stripped).unwrap());
        // Not edited, so `#123 Fix it` is a subject and only blank is empty.
        assert!(!message_is_empty(&cwd, "#123 Fix it\n", Comments::Kept).unwrap());
        assert!(message_is_empty(&cwd, "\n \n", Comments::Kept).unwrap());
    }

    #[test]
    fn the_script_is_marked_quotes_its_binary_and_always_exits_zero() {
        let script = hook_script(Path::new("/opt/it's here/foremerge"));
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.lines().any(|line| line == MARKER));
        assert!(
            script.contains("foremerge='/opt/it'\\''s here/foremerge'"),
            "{script}"
        );
        assert!(script.trim_end().ends_with("exit 0"));
        assert!(script.contains("|| exit 0"));
        assert!(
            chain_line(Path::new("/bin/foremerge")).ends_with("\"$@\" >/dev/null 2>&1 || true")
        );
    }

    #[test]
    fn a_relative_database_resolves_against_cwd_and_the_default_is_the_common_directory() {
        let cwd = Path::new("/work/tree");
        let common = Path::new("/work/repo/.git");
        assert_eq!(
            ledger_path(cwd, common, None),
            PathBuf::from("/work/repo/.git/foremerge/state.sqlite3")
        );
        assert_eq!(
            ledger_path(cwd, common, Some(Path::new("ledger.sqlite3"))),
            PathBuf::from("/work/tree/ledger.sqlite3")
        );
        assert_eq!(
            ledger_path(cwd, common, Some(Path::new("/elsewhere/l.sqlite3"))),
            PathBuf::from("/elsewhere/l.sqlite3")
        );
    }
}
