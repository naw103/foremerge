//! `foremerge demo`: the headline finding, played in a throwaway sandbox.
//!
//! The demo exists for someone who has not set anything up yet, so it must be
//! safe to run from anywhere, including from inside a repository that already
//! has a ledger. It therefore never resolves anything from the current
//! directory. Everything it touches lives in one new directory under the system
//! temporary directory: a Git repository with two worktrees, and a Foremerge
//! store at an explicit path inside that repository. The store is driven
//! through the library's service API, not by running this binary again, so no
//! global `--cwd`, `--database` or `FOREMERGE_DB` can redirect it.
//!
//! Git itself can still be redirected by its environment: `GIT_DIR` and its
//! relatives make every Git command act on another repository whatever its
//! working directory. The service runs Git with the inherited environment, so
//! the demo refuses to start while one of those is set rather than risk
//! reading or writing the repository it names. It also refuses when the
//! temporary directory is itself inside a Git repository, because the sandbox
//! would then be written into that repository's working tree.

use crate::checks;
use crate::model::*;
use crate::{Foremerge, Store};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::json;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use uuid::Uuid;

/// Every sandbox directory name starts with this, and removal refuses any
/// directory whose name does not.
const SANDBOX_PREFIX: &str = "foremerge-demo-";

/// Variables that point Git at a repository other than the one its working
/// directory is in. The demo refuses to run while any of them is set.
const REPOSITORY_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

/// Repository-local variables (`git rev-parse --local-env-vars`) removed from
/// the Git commands the demo runs itself, on top of the refusal above.
const GIT_LOCAL_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_GRAFT_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_NAMESPACE",
];

/// The README's worked example, so the demo shows what the docs describe.
const FIRST_AGENT: &str = "stripe-agent";
const SECOND_AGENT: &str = "paypal-agent";
const SYMBOL: &str = "PaymentService";
const FIRST_TASK: &str = "modernize-payments";
const FIRST_SUMMARY: &str = "Replace PaymentService with StripePaymentService";
const SECOND_TASK: &str = "add-paypal";
const SECOND_SUMMARY: &str = "Add PayPal support to PaymentService";
const ASSESSMENT_RATIONALE: &str = "stripe-agent replaces the class this work extends; agree a PaymentProvider contract with it before writing code.";

const SEED_SOURCE: &str = "class PaymentService:\n    \"\"\"Charges an order with the card provider.\"\"\"\n\n    def charge(self, order):\n        return {\"provider\": \"card\", \"amount\": order.total}\n";
const STRIPE_SOURCE: &str = "class StripePaymentService:\n    \"\"\"Charges an order through Stripe.\"\"\"\n\n    def charge(self, order):\n        return {\"provider\": \"stripe\", \"amount\": order.total}\n";
const SOURCE_FILE: &str = "payment_service.py";

/// What the caller asked for.
pub struct Options {
    /// Leave the sandbox in place instead of removing it.
    pub keep: bool,
    /// Global options the caller passed that the demo does not use, reported
    /// back so nobody mistakes them for having had an effect.
    pub ignored_options: Vec<String>,
}

/// What the demo did. `--json` prints a short summary: where it ran, the
/// finding, the assessment and the acceptance gate's answer. The full objects
/// are kept for the text rendering only, so the demo's JSON does not become a
/// second, larger contract for the domain types.
#[derive(Debug, Serialize)]
pub struct Report {
    pub sandbox: PathBuf,
    pub sandbox_removed: bool,
    pub database: PathBuf,
    pub ignored_options: Vec<String>,
    /// The sandbox runs the advisory verification policy, because it has no
    /// test suite to verify, so the gate the demo shows is the conflict gate.
    pub verification_policy: &'static str,
    /// The HIGH finding the second agent's intent raised.
    pub finding: Finding,
    /// What the second agent recorded about it.
    pub assessment: AssessmentSummary,
    pub acceptance: Acceptance,
    #[serde(skip)]
    pub agents: Vec<Agent>,
    #[serde(skip)]
    pub first_publish: PublishIntentOutcome,
    #[serde(skip)]
    pub second_publish: PublishIntentOutcome,
    #[serde(skip)]
    pub assessment_detail: Assessment,
}

/// The finding the demo reports.
#[derive(Debug, Serialize)]
pub struct Finding {
    pub id: String,
    pub kind: String,
    pub severity: String,
    pub scope: Option<Scope>,
    pub explanation: String,
    /// The agent whose earlier intent it was raised against.
    pub against_agent: String,
}

/// The assessment the demo records.
#[derive(Debug, Serialize)]
pub struct AssessmentSummary {
    pub verdict: String,
    pub action: String,
}

/// The acceptance gate's answer to the first agent's ChangeSet.
#[derive(Debug, Serialize)]
pub struct Acceptance {
    pub changeset_id: String,
    pub accepted: bool,
    pub code: String,
    pub message: String,
}

/// Run the demo in a new sandbox and remove the sandbox afterwards unless
/// `options.keep` is set. On failure the sandbox is removed as well.
pub fn run(options: Options) -> Result<Report> {
    refuse_repository_env(|name| std::env::var_os(name))?;
    let temp = temp_root()?;
    let sandbox = Sandbox::create(&temp, options.keep)?;
    let report = match play(&sandbox.root, options) {
        Ok(report) => report,
        Err(error) => {
            if sandbox.keep {
                eprintln!(
                    "foremerge demo failed; the sandbox is kept at {}",
                    sandbox.root.display()
                );
            }
            return Err(error);
        }
    };
    let removed = sandbox.finish()?;
    Ok(Report {
        sandbox_removed: removed,
        ..report
    })
}

/// Refuse while the environment points Git at some other repository.
fn refuse_repository_env(lookup: impl Fn(&str) -> Option<OsString>) -> Result<()> {
    let set: Vec<&str> = REPOSITORY_ENV
        .iter()
        .copied()
        .filter(|name| lookup(name).is_some())
        .collect();
    if !set.is_empty() {
        bail!(
            "INVALID_INPUT: foremerge demo will not run while {} is set, because Git would act on the repository it names instead of the demo's sandbox; unset it and run the demo again",
            set.join(", ")
        );
    }
    Ok(())
}

/// The system temporary directory, resolved, provided no Git repository
/// contains it.
fn temp_root() -> Result<PathBuf> {
    let temp = std::env::temp_dir();
    let temp = temp
        .canonicalize()
        .with_context(|| format!("resolve the system temporary directory {}", temp.display()))?;
    if let Some(repository) = enclosing_repository(&temp) {
        bail!(
            "INVALID_INPUT: the system temporary directory {} is inside the Git repository at {}, so the demo's sandbox would be written into that repository; point TMPDIR at a directory outside any repository and run the demo again",
            temp.display(),
            repository.display()
        );
    }
    Ok(temp)
}

/// The nearest directory at or above `directory` that holds a `.git` entry.
fn enclosing_repository(directory: &Path) -> Option<PathBuf> {
    directory
        .ancestors()
        .find(|candidate| std::fs::symlink_metadata(candidate.join(".git")).is_ok())
        .map(Path::to_path_buf)
}

/// The sandbox directory, removed when dropped unless it is kept.
struct Sandbox {
    root: PathBuf,
    keep: bool,
    armed: bool,
}

impl Sandbox {
    fn create(temp: &Path, keep: bool) -> Result<Self> {
        let name = format!(
            "{SANDBOX_PREFIX}{}",
            &Uuid::new_v4().simple().to_string()[..12]
        );
        let root = temp.join(name);
        // `create_dir`, not `create_dir_all`: a directory that already exists
        // is never adopted, so removal only ever deletes what this run made.
        std::fs::create_dir(&root)
            .with_context(|| format!("create the demo sandbox {}", root.display()))?;
        Ok(Self {
            root,
            keep,
            armed: true,
        })
    }

    /// Remove the sandbox unless it is kept. Returns whether it was removed.
    fn finish(mut self) -> Result<bool> {
        self.armed = false;
        if self.keep {
            return Ok(false);
        }
        remove_sandbox(&self.root)?;
        Ok(true)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if self.armed && !self.keep {
            if let Err(error) = remove_sandbox(&self.root) {
                eprintln!("warning: {error:#}");
            }
        }
    }
}

fn remove_sandbox(root: &Path) -> Result<()> {
    let named = root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(SANDBOX_PREFIX));
    if !named {
        bail!(
            "refusing to remove {}, which is not a demo sandbox",
            root.display()
        );
    }
    std::fs::remove_dir_all(root)
        .with_context(|| format!("remove the demo sandbox {}", root.display()))
}

/// Build the sandbox and play the scenario in it.
fn play(sandbox: &Path, options: Options) -> Result<Report> {
    let repo = sandbox.join("repo");
    let first_tree = sandbox.join(FIRST_AGENT);
    let second_tree = sandbox.join(SECOND_AGENT);
    let git = SandboxGit::new(sandbox);
    // Every Git command the service runs for the scenario, not only the
    // demo's own, is kept away from the caller's global and system
    // configuration and hooks: a global `core.fsmonitor` or hooks directory
    // must not run outside the sandbox (Codex review of I-030).
    let _isolated = crate::git::isolate(git.no_config.clone(), git.no_hooks.clone());

    git.run(
        sandbox,
        &["-c", "init.defaultBranch=main", "init", "--quiet", "repo"],
    )?;
    git.run(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    git.run(&repo, &["config", "user.name", "Foremerge Demo"])?;
    git.run(&repo, &["config", "user.email", "demo@foremerge.invalid"])?;
    git.run(&repo, &["config", "commit.gpgsign", "false"])?;
    std::fs::write(repo.join(SOURCE_FILE), SEED_SOURCE)
        .with_context(|| format!("write {SOURCE_FILE} in the demo sandbox"))?;
    git.run(&repo, &["add", SOURCE_FILE])?;
    git.run(
        &repo,
        &[
            "commit",
            "--quiet",
            "--no-verify",
            "-m",
            "Add PaymentService",
        ],
    )?;
    for (branch, tree) in [
        ("agent/stripe", &first_tree),
        ("agent/paypal", &second_tree),
    ] {
        let tree = tree.to_string_lossy();
        git.run(&repo, &["worktree", "add", "-b", branch, tree.as_ref()])?;
    }

    let database = repo.join(".git").join("foremerge").join("state.sqlite3");
    let service = Foremerge::new(Store::open(&database)?);

    let first_agent = register(&service, FIRST_AGENT, &first_tree)?;
    let second_agent = register(&service, SECOND_AGENT, &second_tree)?;

    // Registration bound the store to the repository Git resolved for the
    // worktrees. Check it is the sandbox's before anything reads repository
    // configuration through that binding.
    let common_dir = service
        .repository_common_dir()?
        .context("the demo store was not bound to the sandbox repository")?;
    let common_dir = common_dir.canonicalize().unwrap_or(common_dir);
    if !common_dir.starts_with(sandbox) {
        bail!(
            "INVALID_INPUT: Git resolved the demo worktrees to {}, which is outside the sandbox {}; the demo stopped before using it",
            common_dir.display(),
            sandbox.display()
        );
    }
    // The sandbox has no test suite to verify, so it takes the advisory
    // policy, as the README suggests for such a repository. That leaves the
    // HIGH finding as the only thing the acceptance gate can refuse on.
    checks::set_policy_at(
        &checks::registry_path(&common_dir),
        checks::AcceptancePolicy::Advisory,
    )?;

    let first_publish = service.publish_intent(intent_request(
        &first_agent.id,
        FIRST_TASK,
        FIRST_SUMMARY,
        Operation::Replace,
    ))?;
    let second_publish = service.publish_intent(intent_request(
        &second_agent.id,
        SECOND_TASK,
        SECOND_SUMMARY,
        Operation::Extend,
    ))?;
    if !second_publish
        .conflicts
        .iter()
        .any(|conflict| conflict.severity == "HIGH")
    {
        bail!("the demo expected a HIGH finding for the second intent and Foremerge reported none");
    }
    let related = second_publish
        .related_work
        .iter()
        .find(|entry| entry.intent_id == first_publish.intent.id)
        .context("the demo expected the first intent in the second agent's related_work")?;

    let assessment = service.record_assessment(RecordAssessmentRequest {
        agent_id: second_agent.id.clone(),
        intent_id: second_publish.intent.id.clone(),
        related_intent_id: related.intent_id.clone(),
        verdict: AssessmentVerdict::Conflicts,
        rationale: ASSESSMENT_RATIONALE.to_string(),
        action: AssessmentAction::Waiting,
    })?;

    // The first agent published before the second existed, so it was told of
    // nothing and goes ahead: claim, start, commit, publish, ask to accept.
    service.claim_work(ClaimWorkRequest {
        agent_id: first_agent.id.clone(),
        intent_id: first_publish.intent.id.clone(),
        scopes: vec![Scope::new("symbol", SYMBOL)],
        reason: Some("Replacing the payment provider".to_string()),
        lease_seconds: 3600,
    })?;
    service.start_work(&first_agent.id, &first_publish.intent.id)?;
    std::fs::write(first_tree.join(SOURCE_FILE), STRIPE_SOURCE)
        .with_context(|| format!("write {SOURCE_FILE} in the demo sandbox"))?;
    git.run(
        &first_tree,
        &[
            "commit",
            "--quiet",
            "--no-verify",
            "-a",
            "-m",
            FIRST_SUMMARY,
        ],
    )?;
    let changeset = service.publish_changeset(PublishChangeSetRequest {
        agent_id: first_agent.id.clone(),
        intent_id: first_publish.intent.id.clone(),
        summary: FIRST_SUMMARY.to_string(),
        files: Vec::new(),
        symbols: Vec::new(),
        contracts: Vec::new(),
        dependencies: Vec::new(),
        tests: Vec::new(),
        decisions: Vec::new(),
        provenance: json!({}),
        git_ref: None,
        base_ref: None,
        worktree: Some(first_tree.to_string_lossy().into_owned()),
    })?;
    let acceptance = match service.accept_changeset(
        &changeset.id,
        AcceptRequest {
            git_ref: None,
            allow_high_conflicts: false,
            allow_unverified: false,
            override_reason: None,
        },
    ) {
        Ok(_) => bail!(
            "the acceptance gate accepted a ChangeSet with an unresolved HIGH finding, which the demo did not expect"
        ),
        Err(error) => {
            let message = format!("{error:#}");
            let Some(code) = message
                .split_once(':')
                .map(|(code, _)| code)
                .filter(|code| *code == "BLOCKING_CONFLICT")
            else {
                bail!(
                    "the demo expected the acceptance gate to refuse with BLOCKING_CONFLICT, and it said: {message}"
                );
            };
            Acceptance {
                changeset_id: changeset.id.clone(),
                accepted: false,
                code: code.to_string(),
                message,
            }
        }
    };
    // Close the store before the sandbox is removed.
    drop(service);

    let high = second_publish
        .conflicts
        .iter()
        .find(|conflict| conflict.severity == "HIGH")
        .with_context(|| "the demo expected the second intent to raise a HIGH finding")?;
    let finding = Finding {
        id: high.id.clone(),
        kind: high.kind.clone(),
        severity: high.severity.clone(),
        scope: high.scope.clone(),
        explanation: high.explanation.clone(),
        against_agent: first_agent.name.clone(),
    };
    let assessment = assessment.assessment;
    Ok(Report {
        sandbox: sandbox.to_path_buf(),
        sandbox_removed: false,
        database,
        ignored_options: options.ignored_options,
        verification_policy: "advisory",
        finding,
        assessment: AssessmentSummary {
            verdict: assessment.verdict.as_str().to_string(),
            action: assessment.action.as_str().to_string(),
        },
        acceptance,
        agents: vec![first_agent, second_agent],
        first_publish,
        second_publish,
        assessment_detail: assessment,
    })
}

fn register(service: &Foremerge, name: &str, worktree: &Path) -> Result<Agent> {
    Ok(service
        .register_agent(RegisterAgentRequest {
            name: name.to_string(),
            model: None,
            capabilities: Vec::new(),
            worktree: Some(worktree.to_string_lossy().into_owned()),
        })?
        .agent)
}

fn intent_request(
    agent_id: &str,
    task: &str,
    summary: &str,
    operation: Operation,
) -> PublishIntentRequest {
    PublishIntentRequest {
        agent_id: agent_id.to_string(),
        task: task.to_string(),
        summary: summary.to_string(),
        rationale: None,
        scopes: vec![ScopeClaim::new(Scope::new("symbol", SYMBOL), operation)],
        depends_on: Vec::new(),
        metadata: json!({}),
    }
}

/// Git, run only inside the sandbox and isolated from the caller's
/// repository-locating variables and from global and system configuration,
/// so a signing requirement or a global hook cannot stall or fail the demo.
struct SandboxGit {
    no_config: PathBuf,
    no_hooks: PathBuf,
}

impl SandboxGit {
    fn new(sandbox: &Path) -> Self {
        // Neither path exists: Git reads a missing configuration file as empty
        // and finds no hooks in a missing directory.
        Self {
            no_config: sandbox.join(".no-global-gitconfig"),
            no_hooks: sandbox.join(".no-hooks"),
        }
    }

    fn run(&self, directory: &Path, args: &[&str]) -> Result<()> {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(directory)
            .arg("-c")
            .arg(format!("core.hooksPath={}", self.no_hooks.display()))
            .arg("-c")
            .arg("commit.gpgsign=false")
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.no_config)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        for name in GIT_LOCAL_ENV {
            command.env_remove(name);
        }
        let output = command
            .output()
            .context("run git; foremerge demo needs Git on PATH")?;
        if !output.status.success() {
            bail!(
                "GIT_ERROR: git {} failed in the demo sandbox: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }
}

/// Render the report as a short narrated screen of plain text. `program` is
/// the name the binary was invoked as, used in the commands it suggests.
pub fn render(report: &Report, program: &str) -> String {
    let mut out = String::new();
    let first = &report.first_publish;
    let second = &report.second_publish;
    let first_agent = agent_name(report, &first.intent.agent_id);
    let second_agent = agent_name(report, &second.intent.agent_id);

    text(
        &mut out,
        "Foremerge demo: two agents plan colliding changes in a throwaway repository.",
    );
    line(&mut out, &format!("Sandbox: {}", report.sandbox.display()));
    text(
        &mut out,
        "The demo uses only this new directory. It never reads or writes the repository you ran it from.",
    );

    line(&mut out, "");
    step(
        &mut out,
        1,
        &format!("{first_agent} and {second_agent} register, each in its own Git worktree."),
    );

    line(&mut out, "");
    step(
        &mut out,
        2,
        &format!("{first_agent} declares its plan before writing any code:"),
    );
    push_intent(&mut out, &first.intent);
    if first.conflicts.is_empty() {
        note(
            &mut out,
            "Nothing else is declared yet, so Foremerge reports nothing.",
        );
    }

    line(&mut out, "");
    step(&mut out, 3, &format!("{second_agent} declares its plan:"));
    push_intent(&mut out, &second.intent);
    note(
        &mut out,
        "Foremerge reports a finding while both worktrees are still unchanged:",
    );
    for conflict in &second.conflicts {
        let scope = conflict
            .scope
            .as_ref()
            .map(|scope| format!("  {}:{}", scope.kind, scope.key))
            .unwrap_or_default();
        let rule = conflict.evidence["rule"]
            .as_str()
            .map(|rule| format!("  {rule}"))
            .unwrap_or_default();
        line(
            &mut out,
            &format!(
                "{DETAIL}{}  {}{scope}{rule}",
                conflict.severity, conflict.kind
            ),
        );
        detail(&mut out, &conflict.explanation);
        detail(&mut out, &format!("Suggestion: {}", conflict.suggestion));
    }

    line(&mut out, "");
    step(
        &mut out,
        4,
        &format!("{second_agent} also receives related_work, the plans that overlap its own:"),
    );
    for entry in &second.related_work {
        detail(&mut out, &format!("{}: {}", entry.agent, entry.summary));
        for overlap in &entry.overlap {
            detail(
                &mut out,
                &format!(
                    "{}:{}: theirs {}, yours {}{}",
                    overlap.scope.kind,
                    overlap.scope.key,
                    overlap.their_operation.as_str(),
                    overlap.your_operation.as_str(),
                    if overlap.asserted {
                        ", both declared"
                    } else {
                        ""
                    },
                ),
            );
        }
    }
    note(
        &mut out,
        "Foremerge states what overlaps. Deciding what it means is the agent's job.",
    );

    line(&mut out, "");
    step(
        &mut out,
        5,
        &format!(
            "{second_agent} records its assessment: {}, {}.",
            report.assessment.verdict, report.assessment.action
        ),
    );
    detail(&mut out, &report.assessment_detail.rationale);

    line(&mut out, "");
    step(
        &mut out,
        6,
        &format!(
            "{first_agent} published first, so nothing was reported to it. It goes ahead: it commits, publishes a ChangeSet and asks for acceptance. The acceptance gate refuses:"
        ),
    );
    detail(&mut out, &report.acceptance.message);
    note(
        &mut out,
        "The finding never stopped either agent from working. Acceptance waits until the agents resolve it, or an operator overrides it with a recorded reason.",
    );
    note(
        &mut out,
        "The sandbox has no test suite, so it uses the advisory verification policy and skips the passing named check a real repository would run before acceptance.",
    );

    line(&mut out, "");
    if report.sandbox_removed {
        line(&mut out, "Removed the sandbox.");
        line(
            &mut out,
            &format!("Next, in your own repository: `{program} init`, then `{program} setup all`."),
        );
    } else {
        line(
            &mut out,
            &format!("Kept the sandbox at {}", report.sandbox.display()),
        );
        line(&mut out, "To explore it:");
        line(
            &mut out,
            &format!("  cd {}", shell_quoted(&report.sandbox.join("repo"))),
        );
        line(&mut out, &format!("  {program} status"));
        line(&mut out, &format!("  {program} conflicts list"));
        line(
            &mut out,
            &format!("  {program} intent show {}", second.intent.id),
        );
        if std::env::var_os("FOREMERGE_DB").is_some() {
            text(
                &mut out,
                "FOREMERGE_DB is set in this shell; unset it first, or those commands read that store instead.",
            );
        }
        line(&mut out, "Delete that directory when you are done.");
    }
    out
}

/// Columns the narration wraps at, so it reads in a default 80-column terminal.
const WIDTH: usize = 78;
/// Indent for the narration under a numbered step.
const NOTE: &str = "   ";
/// Indent for what Foremerge returned, set apart from the narration.
const DETAIL: &str = "     ";

fn text(out: &mut String, value: &str) {
    out.push_str(&wrap(value, "", "", WIDTH));
}

fn step(out: &mut String, number: usize, value: &str) {
    out.push_str(&wrap(value, &format!("{number}. "), NOTE, WIDTH));
}

fn note(out: &mut String, value: &str) {
    out.push_str(&wrap(value, NOTE, NOTE, WIDTH));
}

fn detail(out: &mut String, value: &str) {
    out.push_str(&wrap(value, DETAIL, DETAIL, WIDTH));
}

fn agent_name<'a>(report: &'a Report, agent_id: &str) -> &'a str {
    report
        .agents
        .iter()
        .find(|agent| agent.id == agent_id)
        .map_or("an agent", |agent| agent.name.as_str())
}

fn push_intent(out: &mut String, intent: &Intent) {
    detail(out, &intent.summary);
    for claim in &intent.scopes {
        detail(
            out,
            &format!(
                "scope {}:{}, operation {}",
                claim.scope.kind,
                claim.scope.key,
                claim.operation.as_str()
            ),
        );
    }
}

fn line(out: &mut String, value: &str) {
    out.push_str(value);
    out.push('\n');
}

/// Word-wrap `value` to `width` columns. The first line starts with `first`
/// and the rest with `rest`. A word longer than a line is kept whole rather
/// than broken.
fn wrap(value: &str, first: &str, rest: &str, width: usize) -> String {
    let mut out = String::new();
    let mut current = String::new();
    let mut prefix = first;
    for word in value.split_whitespace() {
        if !current.is_empty() && prefix.len() + current.len() + 1 + word.len() > width {
            line(&mut out, &format!("{prefix}{current}"));
            current.clear();
            prefix = rest;
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        line(&mut out, &format!("{prefix}{current}"));
    }
    out
}

/// A path as the user's shell needs it on a `cd` line: as is when it holds
/// only characters no shell treats specially, and quoted otherwise, with
/// single quotes on Unix and double quotes on Windows.
fn shell_quoted(path: &Path) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn a_variable_that_points_git_elsewhere_is_refused_by_name() {
        let error = refuse_repository_env(|name| {
            (name == "GIT_DIR" || name == "GIT_INDEX_FILE").then(|| OsString::from("/elsewhere"))
        })
        .unwrap_err()
        .to_string();
        assert!(error.starts_with("INVALID_INPUT:"), "{error}");
        assert!(error.contains("GIT_DIR, GIT_INDEX_FILE"), "{error}");
        refuse_repository_env(|_| None).expect("a clean environment runs");
    }

    #[test]
    fn a_directory_inside_a_repository_is_found_and_one_outside_is_not() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().canonicalize().expect("resolve");
        let nested = root.join("repo").join("deep").join("tmp");
        std::fs::create_dir_all(&nested).expect("create nested directory");
        assert_eq!(enclosing_repository(&nested), None);
        std::fs::create_dir(root.join("repo").join(".git")).expect("mark repository");
        assert_eq!(enclosing_repository(&nested), Some(root.join("repo")));
    }

    #[test]
    fn removal_refuses_a_directory_that_is_not_a_demo_sandbox() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let other = temp.path().join("not-a-sandbox");
        std::fs::create_dir(&other).expect("create directory");
        assert!(remove_sandbox(&other).is_err());
        assert!(other.is_dir(), "a directory that is not a sandbox survives");
    }

    #[test]
    fn wrapping_keeps_every_word_and_respects_the_width() {
        let text = "One intent will replace `PaymentService` while the other will extend it; both declared their operations on the exact same scope.";
        let wrapped = wrap(text, "6. ", "   ", 40);
        assert!(wrapped.lines().all(|line| line.len() <= 40), "{wrapped}");
        assert!(wrapped.starts_with("6. One intent"), "{wrapped}");
        assert!(
            wrapped.lines().skip(1).all(|line| line.starts_with("   ")),
            "{wrapped}"
        );
        let rejoined: Vec<&str> = wrapped.split_whitespace().skip(1).collect();
        assert_eq!(rejoined, text.split_whitespace().collect::<Vec<_>>());
    }
}
