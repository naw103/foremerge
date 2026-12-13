use crate::api::{self, ApiState};
use crate::db::DATABASE_SCHEMA_VERSION;
use crate::git;
use crate::model::*;
use crate::{
    Foremerge, Store, checks, cloud, exclusions, export, integrations, ledger, mcp, upgrade, watch,
};
use anyhow::{Context, Result, bail};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

const DEFAULT_BIND: &str = "127.0.0.1:47811";

#[derive(Debug, Parser)]
#[command(
    // Clap overrides this with the name the binary was actually invoked as, so
    // the short `fmg` alias gets usage and error text naming `fmg`.
    name = "foremerge",
    version,
    about = "Catch intent conflicts before code conflicts",
    long_about = "The open-source coordination protocol for coding agents, built above Git.\n\nForemerge stores semantic intents, advisory claims, conflicts, ChangeSets, validation, decisions, and provenance in SQLite shared through Git's common directory."
)]
struct Cli {
    /// Emit a stable JSON success/error envelope on stdout.
    #[arg(long, global = true)]
    json: bool,

    /// Override the SQLite database path (or set FOREMERGE_DB).
    #[arg(long, global = true, env = "FOREMERGE_DB")]
    database: Option<PathBuf>,

    /// Resolve Git and runtime state from this directory.
    #[arg(long, global = true, default_value = ".")]
    cwd: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Initialize the shared SQLite store under Git's common directory.
    Init,
    /// Install native skills and MCP configuration for coding-agent clients.
    Setup {
        #[arg(value_enum, default_value_t = ClientArg::All)]
        client: ClientArg,
        /// Replace a differing Foremerge-managed skill or MCP entry.
        #[arg(long)]
        force: bool,
        /// Install skills only; do not register or write MCP configuration.
        #[arg(long)]
        skip_mcp: bool,
        /// Install the skill once for your user account instead of into this
        /// repository, so every repository and linked worktree inherits it.
        #[arg(long)]
        user_skill: bool,
    },
    /// Verify Git, SQLite, shared storage, MCP, and optional client integration.
    Doctor {
        #[arg(long, value_enum)]
        client: Option<ClientArg>,
        /// Also ask GitHub whether a newer release exists. Off by default,
        /// because it is a network request; the answer is cached for a day.
        /// FOREMERGE_CHECK_UPDATES=1 does the same for scripts.
        #[arg(
            long,
            env = "FOREMERGE_CHECK_UPDATES",
            value_parser = clap::builder::FalseyValueParser::new()
        )]
        check_updates: bool,
    },
    /// Upgrade this installation to the latest release, or say how to.
    ///
    /// Asks GitHub for the latest release (or the mirror named by
    /// FOREMERGE_RELEASES_URL). A binary from a release archive or install.sh
    /// is replaced in place on macOS and Linux, and only after the archive's
    /// SHA-256 matches the .sha256 file published beside it. A binary installed
    /// by cargo or npm is left to that tool: upgrade prints the command to run.
    /// On Windows it prints the download link and the steps. It then names the
    /// agent clients to restart and says whether `foremerge setup` needs to run
    /// again, and names any process that has this repository's ledger open,
    /// since each keeps the old version until its client restarts it. It never
    /// opens a ledger, and never replaces a development build.
    Upgrade {
        /// Report what upgrade would do, and replace nothing. Still asks for the
        /// latest release, and remembers the answer in the user cache.
        #[arg(long)]
        check: bool,
    },
    /// Run the loopback JSON API daemon.
    Daemon {
        #[arg(long, default_value = DEFAULT_BIND)]
        bind: SocketAddr,
        /// Disable bearer auth for a trusted local test only.
        #[arg(long)]
        no_auth: bool,
    },
    /// Run the newline-delimited MCP stdio server.
    Mcp,
    /// Link, inspect, deliver queued commands, and pull verified cloud state.
    #[command(subcommand)]
    Cloud(CloudCommand),
    /// Register coding agents.
    #[command(subcommand)]
    Agent(AgentCommand),
    /// Publish semantic intent before editing.
    #[command(subcommand)]
    Intent(IntentCommand),
    /// Claim, query, start, watch, or discard work.
    #[command(subcommand)]
    Work(WorkCommand),
    /// Read what changed for open work since a cursor, made by someone else:
    /// conflicts, messages, settled conflicts, assessments, and related work
    /// accepted, landed or discarded.
    ///
    /// Read-only: it never creates, initializes or migrates a ledger, and
    /// reading twice from one cursor returns the same entries. Pass the
    /// returned next_cursor as --after to read on.
    Updates {
        /// Read for this agent; repeat for several. Without it, every live
        /// agent registered with the worktree holding PATH.
        #[arg(long = "agent")]
        agent_ids: Vec<String>,
        /// A file or directory in the worktree whose agents to read for. It
        /// need not exist yet. Defaults to --cwd.
        path: Option<PathBuf>,
        /// A next_cursor from an earlier read. Without it, the read starts
        /// where the earliest of the agents registered.
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Check, list, and resolve intent conflicts.
    #[command(subcommand)]
    Conflicts(ConflictCommand),
    /// Record and read assessments of related work.
    #[command(subcommand)]
    Assess(AssessCommand),
    /// Publish, inspect, validate, accept, and commit ChangeSets.
    #[command(subcommand)]
    Changeset(ChangeSetCommand),
    /// Send coordination messages and read agent inboxes.
    #[command(subcommand)]
    Coordinate(CoordinateCommand),
    /// Inspect semantic events.
    #[command(subcommand)]
    Events(EventCommand),
    /// Export the current semantic dependency graph.
    Graph,
    /// Show what every agent is doing right now on one screen.
    Status {
        /// Also say whether a newer release exists, as `doctor --check-updates`
        /// does. Off by default, because it is a network request; the answer is
        /// cached for a day. FOREMERGE_CHECK_UPDATES=1 does the same.
        #[arg(
            long,
            env = "FOREMERGE_CHECK_UPDATES",
            value_parser = clap::builder::FalseyValueParser::new()
        )]
        check_updates: bool,
    },
    /// See a finding in a throwaway sandbox, with nothing to set up.
    ///
    /// Creates a new directory under the system temporary directory holding a
    /// Git repository, two worktrees and a Foremerge store of its own. Two
    /// agents publish the colliding PaymentService plans from the README, and
    /// the demo prints the finding, the related_work the second agent
    /// receives, the assessment it records, and the acceptance gate refusing
    /// the unresolved HIGH finding. The sandbox is removed at the end, also
    /// when the demo fails, unless --keep is given.
    ///
    /// It never reads or writes the repository in the current directory or
    /// its ledger. The global --cwd and --database options and FOREMERGE_DB
    /// are ignored. It refuses to run while GIT_DIR, GIT_WORK_TREE or another
    /// variable that points Git at a repository is set, and when the system
    /// temporary directory is inside a Git repository.
    Demo {
        /// Leave the sandbox in place and print its path and commands to explore it.
        #[arg(long)]
        keep: bool,
    },
    /// Write the coordination record of a branch, a task or one intent as
    /// Markdown, for a pull request or a reviewer without Foremerge.
    ///
    /// Covers the current worktree's branch unless --branch, --task or
    /// --intent names something else. Reads this machine's ledger without
    /// writing to it: it never creates, migrates or changes one. Absolute paths
    /// outside the repository are withheld. Nothing else is, so read the record
    /// before you publish it.
    Export(ExportArgs),
    /// Show the status screen live, redrawn every few seconds, without writing
    /// to the ledger. Ctrl-C exits.
    ///
    /// Each frame opens the ledger read-only and closes it again, so nothing is
    /// held open between frames. With --json, each frame is one status
    /// envelope on its own line.
    Watch {
        /// Seconds between frames, from 1 to 3600.
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = watch::DEFAULT_INTERVAL_SECONDS,
            value_parser = clap::value_parser!(u64).range(1..=3600)
        )]
        interval: u64,
        /// Print one frame and exit.
        #[arg(long)]
        once: bool,
    },
    /// Configure trusted named verification commands available to MCP agents.
    #[command(subcommand)]
    Checks(CheckCommand),
    /// Configure digest-bound exclusions for generated, untracked validation output.
    #[command(subcommand)]
    ValidationExclusions(ValidationExclusionCommand),
    /// Create an isolated Git worktree.
    #[command(subcommand)]
    Worktree(WorktreeCommand),
    /// Recover the coordination ledger: set it aside, start fresh, or restore a backup.
    #[command(subcommand)]
    Ledger(LedgerCommand),
    /// Foremerge's hooks: the opt-in Git hook that adds a Foremerge-Intent
    /// trailer to commits, and the edit hook an agent client runs.
    #[command(subcommand)]
    Hooks(HooksCommand),
    /// Raw JSON API escape hatch using configured local auth.
    Request(RequestArgs),
}

#[derive(Debug, Subcommand)]
enum HooksCommand {
    /// Install a prepare-commit-msg hook that adds a `Foremerge-Intent: <id>`
    /// trailer for each intent under way in the committing worktree.
    ///
    /// The trailer is provenance, not attestation: anyone can write one. The
    /// hook never blocks a commit: it exits 0 whatever happens, reads the
    /// ledger read-only, does nothing in a repository without a ledger, and
    /// leaves merge commits, untouched templates, empty messages and messages
    /// that already name an intent alone. It is installed where Git runs
    /// hooks from, `core.hooksPath` included, and never replaces a hook
    /// Foremerge did not write: that is refused, with the line to add to it
    /// instead. `setup` never installs it. The hook reads each repository's
    /// own ledger, so this refuses another one named by --database or
    /// FOREMERGE_DB.
    Install,
    /// Remove the commit hook if Foremerge installed it; any other hook is left
    /// alone.
    Uninstall,
    /// Say whether the commit hook is installed where Git will run it.
    Status,
    /// What the Claude Code plugin runs before an edit: a PreToolUse hook for
    /// Edit, Write, MultiEdit and NotebookEdit.
    ///
    /// It reads the client's hook input on stdin. It reminds each session and
    /// subagent once to declare its own work, and shows what other agents
    /// changed around this worktree's open work since the last edit. It reads
    /// the ledger read-only, never blocks the edit, always exits 0, and prints
    /// nothing unless it has something to add. FOREMERGE_EDIT_REMINDER=off and
    /// FOREMERGE_UPDATES=off turn the two parts off; FOREMERGE_UPDATES_INTERVAL
    /// sets how many seconds pass between update reads (default 15).
    Edit,
    /// What the installed hook runs, with Git's prepare-commit-msg arguments.
    /// It prints nothing and always exits 0.
    #[command(hide = true)]
    PrepareCommitMsg {
        message_file: PathBuf,
        source: Option<String>,
        commit: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum LedgerCommand {
    /// Move the ledger into a timestamped backup directory, then create a fresh
    /// ledger or restore one from a backup.
    ///
    /// Use it when no Foremerge build you can install opens the ledger, for
    /// example after a development build migrated it, or to roll back to a
    /// backup. Nothing is deleted: the current ledger and its WAL move intact
    /// into `backups/` beside it. Refuses while any other process, such as an
    /// agent client's MCP server, has the ledger open. Without --yes it only
    /// reports what it would do.
    Reset {
        /// Restore this ledger file (a backup) instead of starting empty.
        /// A relative path resolves against --cwd.
        #[arg(long, value_name = "BACKUP")]
        from: Option<PathBuf>,
        /// Apply the reset. Without it nothing is changed.
        #[arg(long)]
        yes: bool,
        /// Allow writing the ledger at a schema newer than any published release.
        #[arg(long)]
        allow_development_build: bool,
    },
    /// Migrate the ledger to this build's schema, backing it up first.
    ///
    /// Ordinary commands refuse a ledger at an older schema with
    /// MIGRATION_REQUIRED instead of migrating it, because a migration is one
    /// way: older Foremerge builds cannot open the ledger afterwards. Upgrade
    /// every client first. Refuses while any other process has the ledger
    /// open. Without --yes it only reports what it would do.
    Migrate {
        /// Apply the migration. Without it nothing is changed.
        #[arg(long)]
        yes: bool,
        /// Allow migrating the ledger to a schema newer than any published release.
        #[arg(long)]
        allow_development_build: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ClientArg {
    Codex,
    Claude,
    Cursor,
    Gemini,
    Copilot,
    #[value(name = "opencode")]
    OpenCode,
    Goose,
    /// Codex, Claude Code and Cursor. Name the other clients one at a time.
    All,
}

#[derive(Debug, Subcommand)]
enum CloudCommand {
    /// Keep verified Cloud state and queued commands current until Ctrl-C.
    Watch {
        /// Poll interval in seconds; network failures use bounded backoff.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=60))]
        interval_seconds: u64,
        /// Run one verified delivery cycle and exit.
        #[arg(long)]
        once: bool,
    },
    /// Authenticate this repository through Foremerge Cloud's device flow and link it.
    Login {
        /// Cloud service origin, for example `https://cloud.foremerge.com`.
        #[arg(long)]
        base_url: String,
        /// Human-readable connector name shown during approval.
        #[arg(long, default_value = "Foremerge CLI")]
        client_name: String,
        /// Requested connector scope; repeat for a restricted grant.
        #[arg(long = "scope")]
        scopes: Vec<String>,
        /// Replace an environment-managed link; keyring links require logout then unlink.
        #[arg(long)]
        force: bool,
        /// Per-request connect/read deadline.
        #[arg(long, default_value_t = 15)]
        timeout_seconds: u64,
    },
    /// Link this Git repository to one cloud project without uploading local history.
    Link {
        /// Foremerge Cloud project identifier.
        #[arg(long, alias = "project-id")]
        project: String,
        /// Cloud service origin, for example `https://cloud.foremerge.com`.
        #[arg(long)]
        base_url: String,
        /// Stable connector origin id; generated on first link when omitted.
        #[arg(long, alias = "origin-id")]
        origin: Option<String>,
        /// Credential lookup reference. Raw credentials are never persisted.
        #[arg(long, default_value = cloud::DEFAULT_CREDENTIAL_REF)]
        credential_ref: String,
        /// Replace a different existing link while preserving cached evidence.
        #[arg(long)]
        force: bool,
    },
    /// Report link, credential, cursor, lag, freshness, and coverage state.
    Status,
    /// Deliver only commands already committed to the durable cloud outbox.
    Flush {
        /// Maximum acknowledged commands in one invocation.
        #[arg(long, default_value_t = 100)]
        max_commands: usize,
        /// Per-request connect/read deadline.
        #[arg(long, default_value_t = 15)]
        timeout_seconds: u64,
    },
    /// Pull and verify retained canonical events, bootstrapping from a signed snapshot if needed.
    Sync {
        /// Maximum events requested per page.
        #[arg(long, default_value_t = 250)]
        page_size: usize,
        /// Bound work performed by one invocation.
        #[arg(long, default_value_t = 100)]
        max_pages: usize,
        /// Per-request connect/read deadline.
        #[arg(long, default_value_t = 15)]
        timeout_seconds: u64,
    },
    /// Revoke the connector refresh grant and remove its OS-keyring secret.
    Logout {
        /// Remove only the local keyring secret when the control service is unreachable.
        #[arg(long)]
        local_only: bool,
        /// Per-request connect/read deadline.
        #[arg(long, default_value_t = 15)]
        timeout_seconds: u64,
    },
    /// Retire a blocked cloud origin without skipping or rewriting any command.
    AbandonOrigin {
        /// Exact FIFO-blocking failed command reported by `cloud status`.
        #[arg(long)]
        failed_command: String,
        /// Operator audit reason retained with the immutable abandonment record.
        #[arg(long)]
        reason: String,
        /// Confirm that local and cloud state may permanently differ.
        #[arg(long)]
        acknowledge_local_cloud_divergence: bool,
    },
    /// Remove only the repository link; preserve all local and cached cloud evidence.
    Unlink,
}

impl ClientArg {
    fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            other => other.clients()[0].name(),
        }
    }

    fn clients(self) -> Vec<integrations::Client> {
        match self {
            Self::Codex => vec![integrations::Client::Codex],
            Self::Claude => vec![integrations::Client::Claude],
            Self::Cursor => vec![integrations::Client::Cursor],
            Self::Gemini => vec![integrations::Client::Gemini],
            Self::Copilot => vec![integrations::Client::Copilot],
            Self::OpenCode => vec![integrations::Client::OpenCode],
            Self::Goose => vec![integrations::Client::Goose],
            Self::All => vec![
                integrations::Client::Codex,
                integrations::Client::Claude,
                integrations::Client::Cursor,
            ],
        }
    }
}

#[derive(Debug, Subcommand)]
enum CheckCommand {
    /// Add or replace a trusted argv validation command in private shared state.
    Set {
        name: String,
        #[arg(long, default_value_t = 300)]
        timeout_seconds: u64,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// List trusted verification checks available to MCP agents.
    List,
    /// Remove a trusted verification check.
    Remove { name: String },
    /// Warn when a published symbol scope names something that exists nowhere
    /// in the worktree. Off by default.
    VerifySymbols {
        #[arg(action = clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Show or set what acceptance requires when Foremerge verified nothing.
    Policy {
        /// Omit to show the current policy.
        #[arg(value_enum)]
        policy: Option<AcceptancePolicyArg>,
    },
}

/// CLI spelling of `checks::AcceptancePolicy`.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum AcceptancePolicyArg {
    /// Only work Foremerge verified itself may be accepted.
    Strict,
    /// Work with nothing to verify may be accepted, recorded as UNVERIFIED
    /// with a reason. A check that ran and failed still needs an operator
    /// override.
    Advisory,
}

impl From<AcceptancePolicyArg> for checks::AcceptancePolicy {
    fn from(value: AcceptancePolicyArg) -> Self {
        match value {
            AcceptancePolicyArg::Strict => Self::Strict,
            AcceptancePolicyArg::Advisory => Self::Advisory,
        }
    }
}

#[derive(Debug, Subcommand)]
enum ValidationExclusionCommand {
    /// Show the normalized ruleset, digest, and repository-private path.
    Show,
    /// Replace all exact-path and directory-prefix rules atomically.
    Set {
        /// Exact repository-relative path, or a directory prefix ending in '/'.
        #[arg(long = "path")]
        paths: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// Register an agent/model and its isolated worktree.
    Register {
        #[arg(long)]
        name: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long = "capability")]
        capabilities: Vec<String>,
        #[arg(long)]
        worktree: Option<PathBuf>,
        /// Register without Git worktree metadata.
        #[arg(long)]
        no_worktree: bool,
    },
    /// List registered agents with id, name, model, worktree, and status.
    List,
}

#[derive(Debug, Subcommand)]
enum IntentCommand {
    /// Publish intent, scopes, and dependencies; returns pre-code conflicts.
    Publish {
        #[arg(long = "agent")]
        agent_id: String,
        #[arg(long)]
        task: String,
        #[arg(long)]
        summary: String,
        #[arg(long)]
        rationale: Option<String>,
        /// Repeatable. KIND: symbol, api, schema, config, infra, test,
        /// migration, env, file, component, contract, domain.
        /// OPERATION: add, extend, modify (preserve what other work
        /// depends on) or replace, remove, rename, migrate (do not).
        /// Only a declared operation can produce a HIGH finding; an
        /// omitted one is inferred and capped below HIGH.
        /// Example: symbol:PaymentService=replace
        #[arg(
            long = "scope",
            value_name = "KIND:KEY[=OPERATION]",
            verbatim_doc_comment
        )]
        scopes: Vec<String>,
        #[arg(long = "depends-on")]
        depends_on: Vec<String>,
        #[arg(long = "metadata-json", default_value = "{}")]
        metadata: String,
    },
    /// Show one intent: summary, task, owning agent, scopes, status, and open
    /// conflict ids.
    Show { intent_id: String },
    /// Say whether an agent registered to a worktree has an active intent.
    ///
    /// Active means any status but ACCEPTED, COMMITTED or DISCARDED, on an
    /// intent owned by an agent registered with this worktree. A linked
    /// worktree and the main checkout are different worktrees. Read-only: it
    /// never creates, initializes or migrates a ledger. It always prints JSON
    /// and exits 0. When it cannot answer, `active` is null and `unavailable`
    /// says why, so a hook can stay silent.
    Active {
        /// A file or directory in the worktree, which need not exist yet.
        /// Defaults to --cwd; a relative path resolves against --cwd.
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum WorkCommand {
    /// Create advisory semantic claims; overlap warns but succeeds.
    Claim {
        #[arg(long = "agent")]
        agent_id: String,
        #[arg(long = "intent")]
        intent_id: String,
        /// Repeatable. KIND: symbol, api, schema, config, infra, test,
        /// migration, env, file, component, contract, domain.
        /// No OPERATION: that is declared on `intent publish`. A scope
        /// ending in =OPERATION is rejected unless an intent declared a
        /// scope with that literal name.
        /// Example: symbol:PaymentService
        #[arg(
            long = "scope",
            value_name = "KIND:KEY",
            required = true,
            verbatim_doc_comment
        )]
        scopes: Vec<String>,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long, default_value_t = 3600)]
        lease_seconds: u64,
    },
    /// Query ownership, upcoming work, claims, ChangeSets, and conflict counts.
    Query {
        #[arg(long = "agent")]
        agent_id: Option<String>,
        #[arg(long)]
        status: Option<String>,
        /// Only work whose intent declared or claimed this scope.
        /// KIND: symbol, api, schema, config, infra, test, migration,
        /// env, file, component, contract, domain.
        /// No OPERATION: a scope ending in =OPERATION is rejected unless
        /// an intent declared a scope with that literal name.
        /// Example: symbol:PaymentService
        #[arg(long, value_name = "KIND:KEY", verbatim_doc_comment)]
        scope: Option<String>,
        /// Only intents that are neither COMMITTED nor DISCARDED, applied
        /// before --limit.
        #[arg(long)]
        open: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Transition claimed work to IN_PROGRESS.
    Start {
        intent_id: String,
        #[arg(long = "agent")]
        agent_id: String,
    },
    /// Take over an intent whose agent has stopped. Refused unless the intent
    /// is stranded: no live claim, nothing done on it for two hours, not
    /// waiting on a human, and an owner that has fallen silent, so it cannot
    /// take work from a busy agent or from under a reviewer.
    Adopt {
        intent_id: String,
        #[arg(long = "agent")]
        agent_id: String,
        /// Recorded on the handover.
        #[arg(long)]
        reason: String,
        /// Adopt an intent that has a published ChangeSet. Without it such an
        /// intent is refused, because it may be finished work waiting on
        /// review. It waives that check alone: the intent still needs no live
        /// claim and an owner that has fallen silent.
        #[arg(long)]
        allow_published_changeset: bool,
    },
    /// Mark your own finished work as waiting on a person, such as a review
    /// or a human commit. It is then never treated as stopped work: findings
    /// against it are recorded, later agents see it as waiting, and it cannot
    /// be adopted. Allowed in IN_PROGRESS, PROVISIONAL and VALIDATED; an
    /// ACCEPTED intent already counts as waiting until its commit is recorded.
    Wait {
        intent_id: String,
        #[arg(long = "agent")]
        agent_id: String,
        /// What the work waits for, shown to other agents, for example
        /// "review of pull request 61".
        #[arg(long)]
        reason: String,
    },
    /// End a wait marked with `work wait`: you are working on the intent
    /// again. Claiming its scopes does the same where claiming is allowed;
    /// once a ChangeSet is published, use this. With --human instead of
    /// --agent, a person clears the wait of work whose owner will not return;
    /// that records no activity, so untouched work then reads as stopped.
    Resume {
        intent_id: String,
        #[arg(long = "agent", required_unless_present = "human")]
        agent_id: Option<String>,
        /// Act as a person rather than as the owning agent.
        #[arg(long, conflicts_with = "agent_id")]
        human: bool,
    },
    /// Poll semantic events as they cross useful boundaries.
    Watch {
        #[arg(long, default_value_t = 0)]
        after_seq: i64,
        #[arg(long, default_value_t = 500)]
        interval_ms: u64,
        /// Print currently available events and exit.
        #[arg(long)]
        once: bool,
    },
    /// Close work that will not continue, preserving its audit trail:
    /// abandoned work, accepted work that a person rejected, or with
    /// --landed, work that reached Git without going through acceptance.
    /// With --human instead of --agent, a person closes anyone's work.
    Discard {
        intent_id: String,
        #[arg(long = "agent", required_unless_present = "human")]
        agent_id: Option<String>,
        /// Act as a person rather than as the owning agent.
        #[arg(long, conflicts_with_all = ["agent_id", "landed"])]
        human: bool,
        #[arg(long)]
        reason: String,
        /// The commit, branch or tag the work landed in. The intent still ends
        /// DISCARDED, never ACCEPTED: this records where the work went, not
        /// that it was verified. Refused unless the ref resolves and contains
        /// the intent's published ChangeSet commit, if it has one, and while
        /// only the branch the work was done on holds that commit.
        #[arg(long, value_name = "REF")]
        landed: Option<String>,
        /// The branch the work was done on is also where it was meant to
        /// land, so record it although no other branch holds it.
        #[arg(long, requires = "landed")]
        allow_own_branch: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConflictCommand {
    /// Run an explainable preflight against active intent.
    Check {
        #[arg(long = "agent")]
        agent_id: Option<String>,
        /// Check a persisted intent by id (int_*).
        #[arg(long = "intent-id", conflicts_with = "intent")]
        intent_id: Option<String>,
        /// Free-form intent text for a provisional preflight. Intent ids are
        /// rejected here; pass them with --intent-id instead.
        #[arg(long, conflicts_with = "intent_id")]
        intent: Option<String>,
        /// Repeatable. KIND: symbol, api, schema, config, infra, test,
        /// migration, env, file, component, contract, domain.
        /// OPERATION: add, extend, modify (preserve what other work
        /// depends on) or replace, remove, rename, migrate (do not).
        /// Only a declared operation can produce a HIGH finding; an
        /// omitted one is inferred and capped below HIGH.
        /// Example: symbol:PaymentService=replace
        #[arg(
            long = "scope",
            value_name = "KIND:KEY[=OPERATION]",
            verbatim_doc_comment
        )]
        scopes: Vec<String>,
    },
    /// List persisted conflicts.
    List {
        #[arg(long)]
        status: Option<String>,
    },
    /// List immutable detection occurrences for one durable conflict identity.
    Detections { conflict_id: String },
    /// Approve one exact resolution proposal as a conflict party.
    Approve {
        conflict_id: String,
        #[arg(long = "agent")]
        agent_id: String,
        #[arg(long)]
        resolution: String,
        #[arg(long)]
        rationale: String,
    },
    /// List immutable proposal approvals for one conflict.
    Approvals { conflict_id: String },
    /// Record a decision and resolve a persisted conflict.
    #[command(long_about = "Record a decision and resolve a persisted conflict.\n\n\
            On a local conflict any registered agent may resolve from the CLI, and no approval is \
            needed; cited messages and approvals are kept as provenance. On a conflict shared \
            through Foremerge Cloud the resolver must own one of its two intents, and when those \
            have different owners must cite one --approval-id that the other owner created for \
            these exact terms.")]
    Resolve {
        conflict_id: String,
        /// The resolving agent; the decision is recorded under this id.
        #[arg(long = "agent")]
        agent_id: String,
        /// Free-form decision title describing the agreed outcome, for example
        /// 'sequenced: provider abstraction lands first' or 'split scopes'.
        #[arg(long)]
        resolution: String,
        /// Why this resolution is correct. When an approval is cited, send the
        /// same resolution and rationale it approved.
        #[arg(long)]
        rationale: String,
        /// Optional conflict-linked conversation provenance. Repeat the flag
        /// to cite more than one message; messages never authorize resolution.
        #[arg(long = "coordination-message-id")]
        coordination_message_ids: Vec<String>,
        /// The other owner's approval of these exact terms. Required only for a
        /// Cloud-shared conflict whose two intents have different owners.
        #[arg(long = "approval-id")]
        approval_ids: Vec<String>,
    },
}

/// Foremerge states which scopes overlap and how the declared operations
/// relate. What that means for the work is the agent's judgement, and
/// recording it is what turns that judgement into provenance.
#[derive(Debug, Subcommand)]
enum AssessCommand {
    /// Record what this agent concluded about one related intent.
    Record {
        #[arg(long)]
        agent_id: String,
        #[arg(long)]
        intent_id: String,
        #[arg(long)]
        related_intent_id: String,
        /// conflicts, compatible, duplicate, or depends_on.
        #[arg(long)]
        verdict: String,
        #[arg(long)]
        rationale: String,
        /// proceeding, rescoping, waiting, or abandoning.
        #[arg(long)]
        action: String,
    },
    /// List every assessment recorded for one intent.
    List {
        #[arg(long)]
        intent_id: String,
    },
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)] // Parsed once at startup; boxing would only complicate clap's surface.
enum ChangeSetCommand {
    /// Publish a provisional semantic ChangeSet linked to the current Git state.
    Publish {
        #[arg(long = "agent")]
        agent_id: String,
        #[arg(long = "intent")]
        intent_id: String,
        #[arg(long)]
        summary: String,
        #[arg(long = "file")]
        files: Vec<String>,
        #[arg(long = "symbol")]
        symbols: Vec<String>,
        #[arg(long = "contract")]
        contracts: Vec<String>,
        #[arg(long = "dependency")]
        dependencies: Vec<String>,
        #[arg(long = "reported-test")]
        reported_tests: Vec<String>,
        #[arg(long)]
        decision: Option<String>,
        #[arg(long = "decision-rationale", requires = "decision")]
        decision_rationale: Option<String>,
        #[arg(long = "provenance-json", default_value = "{}")]
        provenance: String,
        #[arg(long)]
        git_ref: Option<String>,
        /// True diff base when known (for example the fork point of this
        /// agent branch); defaults to the candidate commit's first parent.
        #[arg(long)]
        base_ref: Option<String>,
        #[arg(long)]
        worktree: Option<PathBuf>,
    },
    /// Show one ChangeSet including provenance and Git fingerprint.
    Show { changeset_id: String },
    /// List every validation attempt, including stale non-authoritative runs.
    Attempts { changeset_id: String },
    /// Run a Foremerge-owned argv validation against the exact ChangeSet fingerprint.
    Validate {
        changeset_id: String,
        #[arg(long)]
        worktree: Option<PathBuf>,
        #[arg(long, default_value_t = 300)]
        timeout_seconds: u64,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Run a registered check on Git's merge of two ChangeSets' candidate
    /// commits, in a throwaway checkout, and record the result naming both.
    /// Evidence only: it changes neither ChangeSet and does not gate
    /// acceptance. A merge that conflicts is reported without running the
    /// check.
    ValidatePair {
        changeset_id: String,
        other_changeset_id: String,
        /// Name of a check registered with `foremerge checks set`.
        #[arg(long)]
        check: String,
    },
    /// List the pair validations a ChangeSet was part of, newest first.
    Pairs { changeset_id: String },
    /// Pin a validated, clean candidate as `refs/foremerge/accepted/<id>`.
    Accept {
        changeset_id: String,
        #[arg(long)]
        git_ref: Option<String>,
        #[arg(long)]
        allow_high_conflicts: bool,
        /// Accept work Foremerge did not verify, or verified as failing. The
        /// ChangeSet records it as UNVERIFIED or FAILED with your reason, so
        /// the audit trail never implies a check ran when none did.
        #[arg(long)]
        allow_unverified: bool,
        /// Required rationale when overriding unresolved HIGH conflicts or
        /// accepting unverified work.
        #[arg(long)]
        override_reason: Option<String>,
    },
    /// Record the durable Git commit after integration. The commit must have
    /// the accepted commit in its history or, after a squash or rebase merge,
    /// hold every change the candidate made. Refused while only the branch the
    /// work was done on holds it: that work is finished, not landed.
    Commit {
        changeset_id: String,
        #[arg(long = "git-ref")]
        git_ref: String,
        /// The branch the work was done on is also where it was meant to
        /// land, so record it although no other branch holds it.
        #[arg(long)]
        allow_own_branch: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CoordinateCommand {
    /// Send a durable directed coordination message.
    Send {
        #[arg(long = "from")]
        from_agent_id: String,
        #[arg(long = "to")]
        to_agent_id: String,
        #[arg(long)]
        message: String,
        #[arg(long = "conflict")]
        conflict_id: Option<String>,
        #[arg(long = "changeset")]
        changeset_id: Option<String>,
    },
    /// Read durable messages for an agent.
    Inbox {
        /// Agent id (positional form, kept for compatibility with --agent).
        agent_id: Option<String>,
        /// Agent id, matching the --agent convention of sibling commands.
        #[arg(long = "agent")]
        agent: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum EventCommand {
    /// List append-only semantic events after a sequence number.
    List {
        #[arg(long, default_value_t = 0)]
        after_seq: i64,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Verify the append-only event chain through a separate paged reader.
    Audit {
        #[arg(long, default_value_t = 1000)]
        page_size: usize,
    },
}

#[derive(Debug, Subcommand)]
enum WorktreeCommand {
    /// Create a branch in a new isolated Git worktree using stock Git.
    Create {
        #[arg(long)]
        branch: String,
        #[arg(long)]
        path: PathBuf,
        #[arg(long, default_value = "HEAD")]
        base: String,
    },
}

#[derive(Debug, Args)]
struct ExportArgs {
    /// Export this branch: intents published by an agent that registered on
    /// it, and intents with a ChangeSet published from it. Defaults to the
    /// current worktree's branch.
    #[arg(long, conflicts_with_all = ["task", "intent"])]
    branch: Option<String>,
    /// Export every intent published under this task name, or task id.
    #[arg(long, conflicts_with = "intent")]
    task: Option<String>,
    /// Export one intent (int_...).
    #[arg(long)]
    intent: Option<String>,
    /// Write the Markdown to this file instead of standard output, replacing
    /// a file that is there. A relative path resolves against --cwd. The
    /// ledger and the files beside it are refused, by any name.
    #[arg(long, value_name = "FILE")]
    output: Option<PathBuf>,
}

#[derive(Debug, Clone, ValueEnum)]
enum HttpMethod {
    Get,
    Post,
}

#[derive(Debug, Args)]
struct RequestArgs {
    #[arg(value_enum)]
    method: HttpMethod,
    /// Versioned path, for example /v1/work?status=INTENT.
    path: String,
    /// JSON request body for POST.
    #[arg(long)]
    body: Option<String>,
    #[arg(long, env = "FOREMERGE_URL", default_value = "http://127.0.0.1:47811")]
    url: String,
}

/// How the requested command finished, so `main` can pick an exit code without
/// inspecting command state again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Completion {
    /// The command finished normally.
    Normal,
    /// The daemon's shutdown grace expired with HTTP work still in flight, so
    /// the process is exiting on the bound rather than on a completed drain.
    ForcedShutdown,
}

fn exit_code(completion: Completion) -> i32 {
    match completion {
        Completion::Normal => 0,
        Completion::ForcedShutdown => 1,
    }
}

/// The command-line entry point, shared by the `foremerge` and `fmg` binaries.
pub fn run() {
    // `Cli::parse()`, taken apart only to keep the subcommand's name, which a
    // defect report names. Clap's own names, never the arguments, which can
    // carry paths and summaries.
    let mut matches = Cli::command().get_matches();
    let command_name = command_path(&matches);
    let cli = Cli::from_arg_matches_mut(&mut matches)
        .unwrap_or_else(|error| error.format(&mut Cli::command()).exit());
    // The commit hook runs this before every commit, so it skips the logging
    // and async runtime set-up below, and it must never fail a commit.
    if let Commands::Hooks(HooksCommand::PrepareCommitMsg {
        message_file,
        source,
        commit: _,
    }) = &cli.command
    {
        let cwd = cli.cwd.canonicalize().unwrap_or(cli.cwd.clone());
        crate::hooks::prepare_commit_msg(
            &cwd,
            cli.database.as_deref(),
            message_file,
            source.as_deref(),
        );
        std::process::exit(0);
    }
    let mcp_mode = matches!(&cli.command, Commands::Mcp);
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let json_mode = cli.json;
    // The runtime is built by hand rather than through `#[tokio::main]` so the
    // process can bound its own teardown: `shutdown_timeout` drops pending
    // tasks (running validation cancellation guards) and then stops waiting on
    // blocking work that cannot be cancelled, such as a wedged child process.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: build Tokio runtime: {error}");
            std::process::exit(1);
        }
    };
    let code = match runtime.block_on(execute(cli)) {
        Ok(completion) => {
            if completion == Completion::ForcedShutdown {
                eprintln!(
                    "error: shutdown grace of {} seconds expired with requests still in flight; exiting without waiting for them",
                    api::shutdown_grace().as_secs()
                );
            }
            exit_code(completion)
        }
        Err(error) => {
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|value| value.kind() == io::ErrorKind::BrokenPipe)
            {
                0
            } else {
                let report = mcp::DefectReport::for_error(
                    mcp::ReportSurface::CliCommand,
                    &command_name,
                    &error,
                );
                if json_mode && !mcp_mode {
                    // A confirmed defect has one code on every surface.
                    let code = match &report {
                        Some(report) if report.confirmed() => mcp::INTERNAL_ERROR.to_string(),
                        _ => error_code(&error),
                    };
                    let mut body = json!({ "code": code, "message": format!("{error:#}") });
                    if let Some(report) = &report {
                        body["defect_report"] = report.to_json();
                    }
                    let line = serde_json::to_string(&json!({ "ok": false, "error": body }))
                        .expect("serialize error");
                    if let Err(write_error) = write_stdout_line(&line) {
                        if write_error
                            .downcast_ref::<io::Error>()
                            .is_none_or(|value| value.kind() != io::ErrorKind::BrokenPipe)
                        {
                            eprintln!("error: {write_error:#}");
                        }
                    }
                } else {
                    eprintln!("error: {error:#}");
                }
                if let Some(report) = &report {
                    eprintln!("{}", report.text());
                }
                1
            }
        }
    };
    // Bounded teardown, then a deliberate exit: without both, dropping the
    // runtime would block indefinitely on an uncancellable blocking task.
    runtime.shutdown_timeout(api::RUNTIME_SHUTDOWN_GRACE);
    std::process::exit(code);
}

async fn execute(cli: Cli) -> Result<Completion> {
    // The demo works only in a sandbox it creates, so it is dispatched before
    // anything below resolves the current directory, its repository or a
    // database path from it.
    if let Commands::Demo { keep } = cli.command {
        run_demo(keep, &cli)?;
        return Ok(Completion::Normal);
    }
    let cwd = cli.cwd.canonicalize().unwrap_or(cli.cwd.clone());
    // Answered before the database path below is resolved: it finds the
    // ledger from the worktree it is asked about rather than from --cwd, and
    // an edit hook runs it before every write, so it skips that lookup.
    if let Commands::Intent(IntentCommand::Active { path }) = &cli.command {
        let report = active_intent_report(&cwd, path.as_deref(), cli.database.as_deref());
        emit(cli.json, serde_json::to_value(report)?)?;
        return Ok(Completion::Normal);
    }
    // Never fails and never prints an error: a client hook must not break
    // the edit it runs before.
    if let Commands::Hooks(HooksCommand::Edit) = &cli.command {
        let mut input = String::new();
        let _ = io::Read::read_to_string(&mut io::stdin(), &mut input);
        if let Some(output) = edit_hook(&input, &cwd, cli.database.as_deref()) {
            let _ = write_stdout_line(&output);
        }
        return Ok(Completion::Normal);
    }
    // Read-only like `intent active`, and run by the same hook.
    if let Commands::Updates {
        agent_ids,
        path,
        after,
        limit,
    } = &cli.command
    {
        let report = updates_report(
            &cwd,
            path.as_deref(),
            cli.database.as_deref(),
            agent_ids,
            after.as_deref(),
            *limit,
        )?;
        emit(cli.json, serde_json::to_value(report)?)?;
        return Ok(Completion::Normal);
    }
    // Hook management writes only into Git's hooks directory and never opens
    // the ledger for writing, so it is answered before anything else is.
    if let Commands::Hooks(command) = &cli.command {
        let report = match command {
            HooksCommand::Install => {
                let executable = std::env::current_exe().context("resolve Foremerge executable")?;
                crate::hooks::install(&cwd, cli.database.as_deref(), &executable)?
            }
            HooksCommand::Uninstall => crate::hooks::uninstall(&cwd, cli.database.as_deref())?,
            HooksCommand::Status => {
                let executable = std::env::current_exe().context("resolve Foremerge executable")?;
                crate::hooks::status(&cwd, cli.database.as_deref(), &executable)?
            }
            // Answered above, where nothing it meets can fail the edit.
            HooksCommand::Edit => bail!("unsupported command dispatch"),
            HooksCommand::PrepareCommitMsg {
                message_file,
                source,
                commit: _,
            } => {
                // `run` answers this before the runtime starts; this is only
                // reached when `execute` is called some other way.
                crate::hooks::prepare_commit_msg(
                    &cwd,
                    cli.database.as_deref(),
                    message_file,
                    source.as_deref(),
                );
                return Ok(Completion::Normal);
            }
        };
        if !cli.json {
            for warning in &report.warnings {
                eprintln!("warning: {warning}");
            }
        }
        emit(cli.json, serde_json::to_value(report)?)?;
        return Ok(Completion::Normal);
    }
    let database = git::resolve_database_path(&cwd, cli.database.as_deref());
    let mut completion = Completion::Normal;
    match cli.command {
        Commands::Init => {
            let service = open_service(&database, &cwd)?;
            let token_path = ensure_token(&cwd)?;
            emit(
                cli.json,
                json!({
                    "database": service.store().path(),
                    "runtime_dir": token_path.parent(),
                    "token_file": token_path,
                    "shared_across_worktrees": git::discover(&cwd).is_ok(),
                    "next_step": "foremerge --json doctor"
                }),
            )?;
        }
        Commands::Setup {
            client,
            force,
            skip_mcp,
            user_skill,
        } => {
            let repo = git::discover(&cwd).context(
                "INVALID_INPUT: client setup must run inside the Git repository to coordinate",
            )?;
            // Setup writes client configuration, which needs nothing from an
            // existing ledger, so it leaves one alone. That lets an upgrade
            // repoint every client at the new binary before `ledger migrate`,
            // as the upgrade guide orders it, instead of refusing with
            // MIGRATION_REQUIRED. It still refuses a ledger bound to another
            // repository, as opening it did, read without writing so the check
            // works before the migration. A repository with no ledger yet still
            // gets one.
            let existing = Store::peek_schema_version(&database)?;
            match existing {
                None => {
                    open_service(&database, &cwd)?;
                }
                Some(_) => crate::service::ensure_ledger_repository(&database, &repo.common_dir)?,
            }
            let token_path = ensure_token(&cwd)?;
            let executable = std::env::current_exe().context("resolve Foremerge executable")?;
            let doctor_client = client.name();
            let clients = client.clients();
            let reports = integrations::install(
                &repo.root,
                &cwd,
                &clients,
                &executable,
                force,
                !skip_mcp,
                user_skill,
            );
            let failures: Vec<String> = reports
                .iter()
                .filter_map(|report| {
                    report
                        .error
                        .as_ref()
                        .map(|error| format!("{}: {error}", report.client))
                })
                .collect();
            let mut warnings = integrations::setup_installation_warnings(
                &reports,
                &executable,
                &integrations::installations(&executable),
                doctor_client,
            );
            if let Some(stored_version) =
                existing.filter(|stored| *stored < DATABASE_SCHEMA_VERSION)
            {
                warnings.push(format!(
                    "MIGRATION_REQUIRED: the ledger is database schema {stored_version} and this build uses schema {DATABASE_SCHEMA_VERSION}, so clients cannot use it yet. Once every client is set up, close their sessions, run `foremerge ledger migrate` to see what it will do, then `foremerge ledger migrate --yes`"
                ));
            }
            if clients.contains(&integrations::Client::Claude)
                && !repository_rule_names_foremerge(&repo.root)
            {
                warnings.push(
                    "if Claude Code cannot start Foremerge later, its agent may edit without saying so, and setup installs nothing that would. Add a rule to AGENTS.md or CLAUDE.md, such as: \"Coordinate through Foremerge: follow the foremerge skill before you change any file. If Foremerge is unavailable, stop and say so.\" See https://github.com/naw103/foremerge/blob/main/docs/agent-clients.md#make-coordination-a-rule-of-the-repository"
                        .to_string(),
                );
            }
            for warning in &warnings {
                eprintln!("warning: {warning}");
            }
            let data = json!({
                "repository": repo.root,
                "database": database,
                "token_file": token_path,
                "clients": reports,
                "warnings": warnings,
                "next_step": format!("foremerge --json doctor --client {doctor_client}")
            });
            if failures.is_empty() {
                emit(cli.json, data)?;
            } else {
                let code = reports
                    .iter()
                    .find_map(|report| report.error.as_deref())
                    .map(error_code_from_message)
                    .unwrap_or_else(|| "ERROR".to_string());
                let message = format!(
                    "setup did not complete for {} of {} client(s): {}",
                    failures.len(),
                    reports.len(),
                    failures.join("; ")
                );
                if cli.json {
                    write_stdout_line(&serde_json::to_string(&json!({
                        "ok": false,
                        "error": { "code": code, "message": message },
                        "data": data
                    }))?)?;
                } else {
                    write_stdout_line(&serde_json::to_string_pretty(&data)?)?;
                    eprintln!("error: {message}");
                }
                std::process::exit(1);
            }
        }
        Commands::Doctor {
            client,
            check_updates,
        } => {
            // Diagnostics are observational: do not create the runtime
            // directory/database or run migrations merely by inspecting it.
            // A read-only open skips migration, and with it the schema check
            // that makes every other command, and the MCP server, refuse a
            // ledger written by a newer build. Doctor called that ledger
            // healthy while nothing else could open it.
            let (diagnostic_store, database_error) = match Store::open_existing_read_only(&database)
                .and_then(|store| store.ensure_current_schema().map(|()| store))
            {
                Ok(store) => (Some(store), None),
                Err(error) => (
                    None,
                    Some(DoctorError {
                        code: error_code(&error),
                        message: format!("{error:#}"),
                    }),
                ),
            };
            let (database_ok, event_chain_ok, events_verified) = match diagnostic_store.as_ref() {
                Some(store) => match store.audit_event_chain(1000) {
                    Ok(audit) => (true, Some(audit.valid), audit.events_verified),
                    Err(_) => (true, Some(false), 0),
                },
                None => (false, None, 0),
            };
            let repo = git::discover(&cwd).ok();
            let cloud_diagnostics = repo
                .as_ref()
                .map(|_| cloud::diagnose(diagnostic_store.as_ref(), &cwd));
            let token_path = git::runtime_dir(&cwd).join("token");
            let executable = std::env::current_exe().context("resolve Foremerge executable")?;
            let executable = executable.canonicalize().unwrap_or(executable);
            let installations = integrations::installations(&executable);
            let client_diagnostics = client.map(|value| {
                integrations::diagnose(
                    repo.as_ref()
                        .map_or(cwd.as_path(), |value| value.root.as_path()),
                    &cwd,
                    &value.clients(),
                    &executable,
                    &installations,
                )
            });
            let mut warnings = integrations::installation_warnings(&installations);
            warnings.extend(client_diagnostics.iter().flatten().flat_map(|value| {
                value
                    .warning
                    .iter()
                    .chain(&value.mcp_config_warnings)
                    .cloned()
            }));
            let clients_ready = client_diagnostics
                .as_ref()
                .is_none_or(|values| values.iter().all(|value| value.ready));
            let next_client_step = client_diagnostics
                .as_ref()
                .and_then(|values| values.iter().find_map(|value| value.next_step.clone()));
            // Acceptance is verification-gated, so a repository whose checks
            // cannot run is one where no work can ever be accepted. That was
            // only discoverable by an agent failing at the last step, which is
            // the worst possible moment to find out.
            let checks_diagnosis = repo
                .as_ref()
                .map(|value| checks::diagnose(&checks::registry_path(&value.common_dir), &cwd));
            // Acceptance readiness is a claim about this repository, so it
            // cannot outrank the installation it depends on. Without a store,
            // a repository, or a readable registry there is nothing to accept
            // into, and reporting it as ready said the opposite.
            let infrastructure_ready =
                database_ok && event_chain_ok == Some(true) && git::available() && clients_ready;
            let acceptance_ready = infrastructure_ready
                && repo.is_some()
                && checks_diagnosis
                    .as_ref()
                    .is_some_and(|diagnosis| diagnosis.acceptance_possible);
            // `init` only fixes a store that does not exist yet. For any other
            // failure it would be refused, usually with the same error.
            let database_next_step =
                database_error
                    .as_ref()
                    .and_then(|error| match error.code.as_str() {
                        "NOT_INITIALIZED" => None,
                        "MIGRATION_REQUIRED" => Some(
                            "This build needs to migrate the ledger, which older builds cannot open afterwards. Upgrade every client in this repository to this version and close their sessions. Then run `foremerge ledger migrate` to see what it will do, and `foremerge ledger migrate --yes` to do it; it backs the ledger up first"
                                .to_string(),
                        ),
                        "UNSUPPORTED_SCHEMA" => Some(format!(
                            "Install a Foremerge release that supports this ledger's schema (database_error names the build that migrated it; this build is version {}), run `foremerge setup` with it, then restart agent clients so their MCP servers relaunch. If no release supports it, `foremerge ledger reset` sets the ledger aside and starts a fresh one or restores a backup",
                            env!("CARGO_PKG_VERSION")
                        )),
                        // "Resolve the ERROR error" reads as nonsense, and an
                        // untyped failure is exactly where the message, not
                        // the code, carries the diagnosis.
                        "ERROR" => Some(
                            "Fix what database_error reports for this ledger, then run foremerge doctor again"
                                .to_string(),
                        ),
                        code => Some(format!(
                            "Resolve the {code} condition in database_error, then run foremerge doctor again"
                        )),
                    });
            let report = DoctorReport {
                version: env!("CARGO_PKG_VERSION").to_string(),
                database: database.to_string_lossy().into_owned(),
                database_ok,
                database_error,
                event_chain_ok,
                events_verified,
                git_available: git::available(),
                git_repository: repo.is_some(),
                git_root: repo
                    .as_ref()
                    .map(|value| value.root.to_string_lossy().into_owned()),
                git_common_dir: repo
                    .as_ref()
                    .map(|value| value.common_dir.to_string_lossy().into_owned()),
                shared_across_worktrees: repo.is_some(),
                api_bind: DEFAULT_BIND.to_string(),
                token_configured: token_path.is_file(),
                mcp_transport: "stdio (newline-delimited JSON-RPC; MCP 2026-07-28 and 2025-11-25)"
                    .to_string(),
                ready: infrastructure_ready,
                acceptance_ready,
                // The missing repository is checked first: without one, every
                // repository-scoped command refuses, so telling the operator to
                // run `init` here would name a command that cannot succeed.
                next_step: if repo.is_none() {
                    "cd into the Git repository you want to coordinate, then run foremerge init"
                        .to_string()
                } else if let Some(next_step) = database_next_step {
                    next_step
                } else if !database_ok {
                    "foremerge init".to_string()
                } else if let Some(next_step) = next_client_step {
                    next_step
                } else if repo.is_some() {
                    "foremerge --json agent register --name agent-1 --model your-model".to_string()
                } else {
                    "Run inside a Git worktree (recommended), or continue with --database PATH."
                        .to_string()
                },
                clients: client_diagnostics,
                checks: checks_diagnosis.clone(),
                installations,
                warnings: warnings.clone(),
                cloud: cloud_diagnostics,
                // Only on request: the default local workflow makes no
                // network call, and a diagnostic is no exception.
                update_check: if check_updates {
                    Some(upgrade::check_for_update().await)
                } else {
                    None
                },
            };
            let update_summary = report
                .update_check
                .as_ref()
                .map(upgrade::VersionCheck::summary);
            emit(cli.json, serde_json::to_value(report)?)?;
            for warning in &warnings {
                eprintln!("warning: {warning}");
            }
            if let Some(diagnosis) = checks_diagnosis {
                for warning in &diagnosis.warnings {
                    eprintln!("warning: {warning}");
                }
            }
            if let Some(summary) = update_summary {
                eprintln!("update check: {summary}");
            }
        }
        Commands::Upgrade { check } => {
            // Resolved once, before anything can replace the file: on Linux
            // the running executable's path reads as deleted afterwards.
            let executable = std::env::current_exe().context("resolve Foremerge executable")?;
            let executable = executable.canonicalize().unwrap_or(executable);
            let root = git::discover(&cwd).map_or_else(|_| cwd.clone(), |repo| repo.root);
            let report = upgrade::upgrade(upgrade::UpgradeRequest {
                binary: executable,
                root,
                start: cwd.clone(),
                clients: integrations::Client::EVERY.to_vec(),
                dry_run: check,
                database: database.clone(),
            })
            .await?;
            if cli.json {
                emit(true, serde_json::to_value(&report)?)?;
            } else {
                write_stdout_line(&upgrade::render(&report))?;
            }
        }
        Commands::Daemon { bind, no_auth } => {
            if !bind.ip().is_loopback() {
                bail!(
                    "REFUSED_BIND: the daemon binds loopback only; coordination between machines is outside this project's scope"
                )
            }
            let service = open_service(&database, &cwd)?;
            let token = if no_auth {
                None
            } else {
                Some(read_or_create_token(&cwd)?)
            };
            if !cli.json {
                eprintln!("Foremerge API listening on http://{bind}");
            }
            let outcome = api::serve(ApiState { service, token }, bind).await?;
            if outcome.grace_expired() {
                completion = Completion::ForcedShutdown;
            }
        }
        Commands::Mcp => {
            match open_mcp_service(&cwd, cli.database.as_deref()) {
                Ok(service) => {
                    // A Cloud-linked repository keeps syncing while the MCP
                    // server runs; an unlinked one returns at once.
                    let _background_sync =
                        crate::cloud_watch::spawn_background(service.clone(), cwd.clone());
                    mcp::run_stdio(service).await?;
                }
                // Exiting here is reported by clients only as a closed
                // connection, and their agents carry on uncoordinated without
                // saying so. Stay up and serve the reason instead. The error
                // still goes to stderr, which clients keep as the server log.
                // The server tries again while it serves, with the same
                // function, so a lock that clears or an operator's fix takes
                // effect without the client relaunching it.
                Err(unavailable) => {
                    eprintln!("error: {}", unavailable.message());
                    eprintln!(
                        "foremerge mcp: serving without the coordination store; initialize reports this error, and tool calls return it while retrying the store at most once a second"
                    );
                    let database_override = cli.database.clone();
                    let reopen_cwd = cwd.clone();
                    // Held for the life of the server: a store that opens
                    // later starts the Cloud sync it would have started at
                    // launch, and dropping the guard stops it.
                    let background_sync = std::sync::Arc::new(std::sync::Mutex::new(None));
                    let sync_guard = std::sync::Arc::clone(&background_sync);
                    mcp::run_stdio_recovering(unavailable, move || {
                        let service = open_mcp_service(&reopen_cwd, database_override.as_deref())?;
                        let mut guard = sync_guard
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if guard.is_none() {
                            *guard = crate::cloud_watch::spawn_background(
                                service.clone(),
                                reopen_cwd.clone(),
                            );
                        }
                        Ok(service)
                    })
                    .await?;
                    drop(background_sync);
                }
            }
        }
        Commands::Checks(command) => {
            // The trusted check registry is repository-scoped: resolve it
            // through Git discovery first so a non-Git directory fails before
            // any store file is created.
            let registry_path = checks::path(&cwd)?;
            // Opening the service surfaces store problems and binds the shared
            // store to this repository before validation policy changes.
            open_service(&database, &cwd)?;
            let registry = match command {
                CheckCommand::Set {
                    name,
                    timeout_seconds,
                    command,
                } => checks::set_at(
                    &registry_path,
                    &name,
                    checks::NamedCheck {
                        command,
                        timeout_seconds,
                    },
                )?,
                CheckCommand::List => checks::load_at(&registry_path)?,
                CheckCommand::Remove { name } => checks::remove_at(&registry_path, &name)?,
                CheckCommand::VerifySymbols { enabled } => {
                    checks::set_verify_symbol_scopes_at(&registry_path, enabled)?
                }
                CheckCommand::Policy { policy: None } => checks::load_at(&registry_path)?,
                CheckCommand::Policy {
                    policy: Some(policy),
                } => checks::set_policy_at(&registry_path, policy.into())?,
            };
            emit(
                cli.json,
                json!({ "path": registry_path, "registry": registry }),
            )?;
        }
        Commands::ValidationExclusions(command) => {
            let repo = git::discover(&cwd).context(
                "INVALID_INPUT: validation exclusions must be configured inside a Git repository",
            )?;
            let path = exclusions::config_path(&repo.common_dir);
            let loaded = match command {
                ValidationExclusionCommand::Show => exclusions::load_at(&path)?,
                ValidationExclusionCommand::Set { paths } => exclusions::replace(&cwd, paths)?,
            };
            emit(
                cli.json,
                json!({
                    "path": path,
                    "ruleset": loaded.rules,
                    "digest": loaded.digest,
                    "mcp_mutation_allowed": false,
                }),
            )?;
        }
        Commands::Ledger(command) => {
            // Same guard as `open_service`: outside a repository the default
            // path names a stray store nobody meant.
            if cli.database.is_none() && git::discover(&cwd).is_err() {
                bail!(
                    "INVALID_INPUT: no Git repository at {}; run this inside the repository whose ledger you mean, or pass --database PATH",
                    cwd.display()
                );
            }
            let value = match command {
                LedgerCommand::Reset {
                    from,
                    yes,
                    allow_development_build,
                } => {
                    let from = from.map(|path| {
                        if path.is_absolute() {
                            path
                        } else {
                            cwd.join(path)
                        }
                    });
                    // The ledger records the repository it belongs to; pass this
                    // one so a backup from another repository is refused rather
                    // than restored into a store every command will then reject.
                    let repository = git::discover(&cwd).ok().map(|repo| repo.common_dir);
                    ledger::reset(
                        &database,
                        from.as_deref(),
                        yes,
                        repository.as_deref(),
                        allow_development_build,
                    )?
                }
                LedgerCommand::Migrate {
                    yes,
                    allow_development_build,
                } => ledger::migrate(&database, yes, allow_development_build)?,
            };
            emit(cli.json, value)?;
        }
        Commands::Request(request) => run_raw_request(&cwd, request, cli.json).await?,
        // Both only read, so neither goes through `open_service`, which
        // creates a ledger that is not there and writes the repository
        // binding into one that is.
        Commands::Export(args) => run_export(&cwd, &database, args, cli.json)?,
        Commands::Watch { interval, once } => {
            let common_dir = git::discover(&cwd).ok().map(|repo| repo.common_dir);
            watch::run(
                watch::Options {
                    interval: Duration::from_secs(interval),
                    once,
                    json: cli.json,
                },
                || Foremerge::new(open_read_only_store(&database, common_dir.as_deref())?).status(),
                render_status,
                error_code,
            )
            .await?;
        }
        Commands::Worktree(WorktreeCommand::Create { branch, path, base }) => {
            let output = Command::new("git")
                .arg("-C")
                .arg(&cwd)
                .args(["worktree", "add", "-b", &branch])
                .arg(&path)
                .arg(&base)
                .output()?;
            if !output.status.success() {
                bail!(
                    "GIT_ERROR: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            emit(
                cli.json,
                json!({ "branch": branch, "path": path, "base": base, "created": true }),
            )?;
        }
        // Answered above; never opens the ledger.
        Commands::Hooks(_) => bail!("unsupported command dispatch"),
        command => {
            let service = open_service(&database, &cwd)?;
            execute_service(command, service, &cwd, cli.json).await?;
        }
    }
    Ok(completion)
}

/// Run `foremerge demo`. The global `--cwd` and `--database` (or
/// `FOREMERGE_DB`) are ignored rather than refused, so an environment that
/// exports `FOREMERGE_DB` can still run the demo, and saying so on stderr keeps
/// anyone from thinking they took effect.
fn run_demo(keep: bool, cli: &Cli) -> Result<()> {
    let mut ignored_options = Vec::new();
    if cli.cwd.as_os_str() != "." {
        ignored_options.push("--cwd".to_string());
    }
    if cli.database.is_some() {
        ignored_options.push("--database".to_string());
    }
    if !ignored_options.is_empty() {
        eprintln!(
            "note: foremerge demo ignores {} (and FOREMERGE_DB); it uses only the sandbox it creates",
            ignored_options.join(" and ")
        );
    }
    let report = crate::demo::run(crate::demo::Options {
        keep,
        ignored_options,
    })?;
    if cli.json {
        emit(true, serde_json::to_value(&report)?)
    } else {
        write_stdout_line(crate::demo::render(&report, &program_name()).trim_end())
    }
}

/// Whether `AGENTS.md` or `CLAUDE.md` at the repository root mentions Foremerge.
/// It is a word search, so it can tell that nobody wrote a rule, not that the
/// rule is a good one.
fn repository_rule_names_foremerge(root: &Path) -> bool {
    ["AGENTS.md", "CLAUDE.md", ".claude/CLAUDE.md"]
        .iter()
        .filter_map(|name| fs::read_to_string(root.join(name)).ok())
        .any(|text| text.to_lowercase().contains("foremerge"))
}

/// The name this binary was invoked as, `fmg` or `foremerge`, for commands
/// printed back to the user.
fn program_name() -> String {
    let invoked = std::env::args_os()
        .next()
        .and_then(|value| {
            Path::new(&value)
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    if invoked == "fmg" {
        invoked
    } else {
        "foremerge".to_string()
    }
}

/// Open the coordination store for a repository-scoped command.
///
/// Outside a repository `resolve_database_path` falls back to a `.foremerge`
/// directory beside the working directory. That fallback creates an empty store
/// and then answers from it, so `status` run from a home directory reported
/// zero agents and zero intents for a database nobody meant to exist, while the
/// real state sat in the repository the operator had in mind. Refuse instead.
///
/// An explicit `--database` is a different case: the operator has said which
/// store they mean, so nothing is being guessed on their behalf.
fn open_service(database: &Path, cwd: &Path) -> Result<Foremerge> {
    let service = Foremerge::new(Store::open(database)?);
    service.bind_repository_cwd(cwd)?;
    Ok(service)
}

/// Resolve and open the store `foremerge mcp` serves, or say why it cannot.
///
/// The server runs this at startup and, while the store stays unavailable,
/// again before requests that need it, so it resolves everything afresh each
/// time: the repository, and from it the ledger's path. It has to be safe to
/// repeat. It never creates the default repository store, and `Store::open`
/// never migrates: a ledger at an older schema is refused with
/// `MIGRATION_REQUIRED` and left as it was.
fn open_mcp_service(
    cwd: &Path,
    database_override: Option<&Path>,
) -> std::result::Result<Foremerge, mcp::StoreUnavailable> {
    let database = git::resolve_database_path(cwd, database_override);
    // Clients register one portable MCP entry and spawn it in the directory
    // the operator is working in, so the repository is resolved here the way
    // git resolves one: from where the process runs. Outside a repository that
    // resolution has no answer, and opening a store would create a stray one
    // beside the spawn directory rather than coordinate anything. So serve the
    // reason without a store instead: registry and directory checkers spawn
    // servers outside any repository to read the handshake, and so do clients
    // launched from a home directory. Plugin hosts may start MCP
    // automatically, so the default repository store must also exist already:
    // starting a client is not permission to opt a repository into
    // coordination, and neither is a retry.
    if database_override.is_none() {
        if let Err(error) = git::discover(cwd) {
            // Only a directory with no repository marker anywhere above it is
            // outside a repository. Git missing, or Git refusing a repository
            // that is there, has a different cause and a different fix, so it
            // keeps Git's own error.
            let (code, reason) = if !git::available() {
                (
                    mcp::GIT_UNAVAILABLE,
                    format!(
                        "{}: could not run git to resolve the repository at {}; Foremerge needs Git on the PATH of the client that starts it: {error:#}",
                        mcp::GIT_UNAVAILABLE,
                        cwd.display()
                    ),
                )
            } else if !git::repository_marker_exists(cwd) {
                (
                    mcp::NOT_A_REPOSITORY,
                    format!(
                        "{}: no Git repository at {}; the MCP server resolves its repository from the directory the client spawns it in, so start the client inside a repository or register it with an explicit --cwd",
                        mcp::NOT_A_REPOSITORY,
                        cwd.display()
                    ),
                )
            } else {
                (
                    mcp::REPOSITORY_UNREADABLE,
                    format!(
                        "{}: Git could not open the repository at {}: {error:#}",
                        mcp::REPOSITORY_UNREADABLE,
                        cwd.display()
                    ),
                )
            };
            return Err(mcp::StoreUnavailable::without_repository(code, reason));
        }
        // Serve the reason rather than exiting, for the same reason an
        // unopenable ledger does: a server that dies before the handshake
        // reaches the operator as nothing but a closed connection, and the
        // agent it was meant to coordinate never hears about it. Every outcome
        // here is a reason to report, not a reason to die, and none of them
        // creates a store.
        if let Err(error) = std::fs::symlink_metadata(&database) {
            let (code, reason) = if error.kind() == io::ErrorKind::NotFound {
                (
                    "NOT_INITIALIZED",
                    format!(
                        "NOT_INITIALIZED: Foremerge is not initialized in {}; run `foremerge init` there to coordinate its agents",
                        cwd.display()
                    ),
                )
            } else {
                // A ledger that exists but cannot even be inspected, typically
                // a permission denial on it or its directory. `init` cannot fix
                // that, so it must not be reported as an uninitialized
                // repository.
                (
                    "ERROR",
                    format!("inspect Foremerge database {}: {error}", database.display()),
                )
            };
            return Err(mcp::StoreUnavailable::new(code, reason, &database));
        }
    }
    // The default ledger is opened existing-only, so one that disappears
    // after the check above is refused rather than recreated empty. An
    // explicit --database keeps `Store::open`'s behavior.
    let opened = if database_override.is_none() {
        Store::open_existing(&database).and_then(|store| {
            let service = Foremerge::new(store);
            service.bind_repository_cwd(cwd)?;
            Ok(service)
        })
    } else {
        open_service(&database, cwd)
    };
    opened.map_err(|error| {
        mcp::StoreUnavailable::new(error_code(&error), format!("{error:#}"), &database)
            .with_defect_report(&error)
    })
}

/// The answer to `intent active`.
#[derive(Debug, Default, serde::Serialize)]
struct ActiveIntentReport {
    /// Whether an agent registered to `worktree` has an intent that has not
    /// ended. Null when Foremerge could not answer; `unavailable` says why.
    active: Option<bool>,
    /// The worktree's root, canonicalized, once it is known.
    worktree: Option<PathBuf>,
    /// The ledger that was read, once it is known.
    database: Option<PathBuf>,
    /// Agents registered with this worktree, in registration order.
    agent_ids: Vec<String>,
    /// Their intents that have not ended, oldest first.
    intent_ids: Vec<String>,
    unavailable: Option<DoctorError>,
}

/// Answer `intent active` for the worktree holding `path`, or `cwd`.
///
/// It never fails. An edit hook asks this before every write and has to stay
/// silent whenever Foremerge cannot answer, so every failure becomes
/// `unavailable` with `active` null rather than an error and a nonzero exit.
fn active_intent_report(
    cwd: &Path,
    path: Option<&Path>,
    database: Option<&Path>,
) -> ActiveIntentReport {
    let mut report = ActiveIntentReport::default();
    if let Err(error) = find_active_intents(&mut report, cwd, path, database) {
        report.active = None;
        report.unavailable = Some(DoctorError {
            code: error_code(&error),
            message: format!("{error:#}"),
        });
    }
    report
}

fn find_active_intents(
    report: &mut ActiveIntentReport,
    cwd: &Path,
    path: Option<&Path>,
    database: Option<&Path>,
) -> Result<()> {
    let target = match path {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => cwd.join(path),
        None => cwd.to_path_buf(),
    };
    // The file an agent is about to write, and even its directory, may not
    // exist yet. The worktree is the one its nearest existing ancestor is in.
    let directory = target
        .ancestors()
        .find(|ancestor| ancestor.is_dir())
        .with_context(|| {
            format!(
                "INVALID_INPUT: no existing directory holds {}",
                target.display()
            )
        })?;
    let (root, common_dir) = worktree_and_common_dir(directory).map_err(|error| {
        let code = if !git::available() {
            mcp::GIT_UNAVAILABLE
        } else if !git::repository_marker_exists(directory) {
            mcp::NOT_A_REPOSITORY
        } else {
            mcp::REPOSITORY_UNREADABLE
        };
        anyhow::anyhow!(
            "{code}: no Git worktree at {}: {error:#}",
            directory.display()
        )
    })?;
    let root = root.canonicalize().unwrap_or(root);
    report.worktree = Some(root.clone());
    let database = match database {
        Some(database) if database.is_absolute() => database.to_path_buf(),
        Some(database) => cwd.join(database),
        None => common_dir.join("foremerge").join("state.sqlite3"),
    };
    report.database = Some(database.clone());

    // Opened as `doctor` opens it: read-only, refusing a ledger at any other
    // schema, and never creating one where there is none.
    let store = Store::open_existing_read_only(&database)?;
    store.ensure_current_schema()?;
    crate::service::ensure_ledger_repository(&database, &common_dir)?;
    let conn = store.lock()?;
    (report.agent_ids, report.intent_ids) = crate::hooks::active_intents(&conn, &root)?;
    report.active = Some(!report.intent_ids.is_empty());
    Ok(())
}

/// Whether an environment variable turns a hook part off.
fn hook_part_off(name: &str) -> bool {
    matches!(
        std::env::var(name).unwrap_or_default().as_str(),
        "0" | "off" | "OFF" | "Off" | "false" | "no"
    )
}

/// Keep only characters safe in a file name.
fn marker_safe(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
        .collect()
}

/// A directory only this user can use, for the hook's per-session markers.
/// None when one cannot be had safely, and the hook then stays silent.
fn private_marker_directory() -> Option<PathBuf> {
    let base = std::env::temp_dir();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        // The uid of this process, read from a file it creates. Anyone can
        // write to the shared temporary directory, so the name cannot be
        // guessed, and `create_new` refuses a path that exists, links
        // included, instead of truncating what is there. The answer comes from
        // the open file, not from a second look at the path.
        let probe = base.join(format!(".foremerge-hook-{}", uuid::Uuid::new_v4().simple()));
        let uid = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&probe)
            .ok()
            .map(|file| {
                let uid = file.metadata().map(|metadata| metadata.uid()).ok();
                let _ = fs::remove_file(&probe);
                uid
            })??;
        let directory = base.join(format!("foremerge-edit-hook-{uid}"));
        let _ = fs::DirBuilder::new().mode(0o700).create(&directory);
        let metadata = fs::symlink_metadata(&directory).ok()?;
        (metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0)
            .then_some(directory)
    }
    #[cfg(not(unix))]
    {
        let directory = base.join("foremerge-edit-hook");
        fs::create_dir_all(&directory).ok()?;
        Some(directory)
    }
}

const REMINDER_UNDECLARED: &str = "Foremerge: no agent registered for this worktree{here} has an active intent, so this edit is invisible to every other agent's conflict check. Before changing files meant for the repository, follow the foremerge skill's 'Coordinate before editing' steps: register_agent with this worktree, publish_intent with the scopes you will change, then claim_work and start_work. If you already declared this work, check that your agent was registered with this worktree. This reminder never blocks the edit and appears once per session.";

const REMINDER_OTHERS_DECLARED: &str = "Foremerge: agents registered for this worktree{here} have open intents, but each agent declares its own work and another agent's intent does not cover yours. If this session or subagent has not registered its own agent and published its own intent, follow the foremerge skill's 'Coordinate before editing' steps before changing more files: register_agent with this worktree, publish_intent with the scopes you will change, then claim_work and start_work. This reminder never blocks the edit and appears once per session and once per subagent.";

/// Answer the Claude Code PreToolUse edit hook: the reminder and the
/// updates notice, as hook output JSON, or None when there is nothing to say
/// or anything went wrong.
fn edit_hook(input: &str, process_cwd: &Path, database: Option<&Path>) -> Option<String> {
    let input: Value = serde_json::from_str(input).ok()?;
    if !matches!(
        input["tool_name"].as_str(),
        Some("Edit" | "Write" | "MultiEdit" | "NotebookEdit")
    ) {
        return None;
    }
    let remind = !hook_part_off("FOREMERGE_EDIT_REMINDER");
    let updates = !hook_part_off("FOREMERGE_UPDATES");
    if !remind && !updates {
        return None;
    }
    let session = marker_safe(input["session_id"].as_str()?);
    if session.is_empty() {
        return None;
    }
    let subagent = input["agent_id"]
        .as_str()
        .map(marker_safe)
        .unwrap_or_default();
    let target = input["tool_input"]["file_path"]
        .as_str()
        .or_else(|| input["tool_input"]["notebook_path"].as_str())
        .map(PathBuf::from);
    let cwd = input["cwd"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| process_cwd.to_path_buf());
    let markers = private_marker_directory()?;
    let name = if subagent.is_empty() {
        session
    } else {
        format!("{session}-{subagent}")
    };
    let marker = markers.join(&name);
    let mut context = Vec::<String>::new();

    if remind && !marker.exists() {
        let report = active_intent_report(&cwd, target.as_deref(), database);
        if let Some(active) = report.active {
            // One reminder per marker: create_dir is atomic, so parallel
            // first edits remind once.
            if fs::create_dir(&marker).is_ok() {
                let here = report
                    .worktree
                    .as_ref()
                    .map(|worktree| format!(" ({})", worktree.display()))
                    .unwrap_or_default();
                let text = if active {
                    REMINDER_OTHERS_DECLARED
                } else {
                    REMINDER_UNDECLARED
                };
                context.push(text.replace("{here}", &here));
            }
        }
    }

    if updates {
        let interval = std::env::var("FOREMERGE_UPDATES_INTERVAL")
            .ok()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(15);
        let now = chrono::Utc::now().timestamp();
        let state = markers.join(format!("{name}.updates"));
        // A damaged file reads as none, and every agent is then read for from
        // its registration.
        let mut told: ToldUpdates = fs::read_to_string(&state)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        if now - told.checked_at >= interval {
            told.checked_at = now;
            // Recorded on failure too, keeping the old positions, so a
            // repository without a ledger is asked once per interval, not on
            // every edit.
            if let Ok(Some(notice)) =
                hook_updates(&cwd, target.as_deref(), database, &mut told.positions)
            {
                context.push(notice);
            }
            let staged = markers.join(format!("{name}.updates.{}", std::process::id()));
            if serde_json::to_string(&told).is_ok_and(|line| fs::write(&staged, line).is_ok()) {
                let _ = fs::rename(&staged, &state);
            }
        }
    }

    if context.is_empty() {
        return None;
    }
    serde_json::to_string(&json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "additionalContext": context.join("\n\n"),
        }
    }))
    .ok()
}

/// What one session, or one subagent in it, has been told by the edit hook.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct ToldUpdates {
    /// When the hook last looked, whatever it found.
    checked_at: i64,
    /// The next_cursor of the last read for each agent, by agent id. Agent ids
    /// are unique across ledgers, so a session that moves between repositories
    /// keeps its place in each of them.
    positions: BTreeMap<String, String>,
}

/// The most agents whose positions one session keeps. Past it, only those of
/// the worktree being edited are kept.
const TOLD_AGENTS_LIMIT: usize = 200;

/// The most pages one check reads for one agent.
const HOOK_PAGES: usize = 10;

/// The notice for the agents of the worktree being edited, moving each one's
/// position past what the notice covers.
///
/// Each agent is read for on its own, from its own position. One position for
/// the whole worktree would skip what had happened to an agent that registered
/// or came back since the last read.
fn hook_updates(
    cwd: &Path,
    target: Option<&Path>,
    database: Option<&Path>,
    positions: &mut BTreeMap<String, String>,
) -> Result<Option<String>> {
    let (store, root) = worktree_ledger(cwd, target, database)?;
    let conn = store.lock()?;
    let tx = conn.unchecked_transaction()?;
    let agents = live_worktree_agents(&tx, &root)?;
    let mut entries = Vec::new();
    let mut more = false;
    for agent in &agents {
        let reader = std::slice::from_ref(agent);
        // A position the ledger does not know is from before it was reset or
        // restored.
        let mut after = positions
            .get(agent)
            .filter(|cursor| crate::updates::cursor_fits(&tx, reader, cursor))
            .cloned();
        // Read to the end rather than one page: what is worth showing may come
        // after a page that is not, and the edit does not wait for the next
        // check.
        for page in 1..=HOOK_PAGES {
            let updates = crate::updates::collect(
                &tx,
                reader,
                after.as_deref(),
                crate::updates::DEFAULT_LIMIT,
            )?;
            entries.extend(updates.entries);
            after = Some(updates.next_cursor);
            if !updates.more {
                break;
            }
            more |= page == HOOK_PAGES;
        }
        if let Some(position) = after {
            positions.insert(agent.clone(), position);
        }
    }
    if positions.len() > TOLD_AGENTS_LIMIT {
        positions.retain(|agent, _| agents.contains(agent));
    }
    updates_notice(&tx, &entries, more)
}

/// The answer to `updates`: the read, and whom it was read for.
#[derive(Debug, serde::Serialize)]
struct UpdatesReport {
    #[serde(flatten)]
    updates: Updates,
    /// The agents read for, in registration order when found by worktree.
    agent_ids: Vec<String>,
    /// The worktree whose agents were read for, when no --agent was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree: Option<PathBuf>,
    /// The entries worth interrupting an agent for, as text an edit hook can
    /// put in front of it: HIGH conflicts, messages, settled conflicts,
    /// related work landed or discarded, adoption. Null when there are none.
    notice: Option<String>,
}

/// Lines in a hook notice before the rest are counted instead.
const NOTICE_LINES: usize = 8;

fn updates_notice(
    conn: &rusqlite::Connection,
    entries: &[UpdateEntry],
    more: bool,
) -> Result<Option<String>> {
    let urgent = entries
        .iter()
        .filter(|entry| match entry.kind.as_str() {
            "conflict" => entry.severity.as_deref() == Some("HIGH"),
            "message" | "conflict_settled" | "conflict_approved" | "related_accepted"
            | "related_landed" | "related_discarded" | "adopted" => true,
            _ => false,
        })
        .collect::<Vec<_>>();
    if urgent.is_empty() {
        return Ok(more.then(|| {
            "Foremerge: there are more updates on open work in this worktree than one check reads, and they may include a HIGH conflict or a message. Before editing further, read your own with read_updates until more is false. This notice never blocks the edit.".to_string()
        }));
    }
    let mut notice =
        "Foremerge: other agents changed things around open work in this worktree since you last checked. Each line names the agent whose work it is about; only the lines for your own agent id are yours to act on:"
            .to_string();
    for entry in urgent.iter().take(NOTICE_LINES) {
        let name: String = conn
            .query_row(
                "SELECT name FROM agents WHERE id = ?1",
                [&entry.agent_id],
                |row| row.get(0),
            )
            .unwrap_or_default();
        notice.push_str(&format!(
            "\n- For {name} ({}): {}",
            entry.agent_id, entry.summary
        ));
        if let Some(words) = &entry.text {
            let words: String = words.chars().take(200).collect();
            notice.push_str(&format!(" \"{words}\""));
        }
    }
    if urgent.len() > NOTICE_LINES {
        notice.push_str(&format!("\n- and {} more.", urgent.len() - NOTICE_LINES));
    }
    if more {
        notice.push_str("\nThere are more updates than fit here.");
    }
    notice.push_str(
        "\nFinish the edit in hand, then read your own in full with read_updates and act on any HIGH conflict (check_conflicts, coordinate_with_agent) before editing further. This notice never blocks the edit.",
    );
    Ok(Some(notice))
}

/// The ledger of the worktree holding `path`, or `cwd`, opened read-only, and
/// that worktree's root.
fn worktree_ledger(
    cwd: &Path,
    path: Option<&Path>,
    database: Option<&Path>,
) -> Result<(Store, PathBuf)> {
    let target = match path {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => cwd.join(path),
        None => cwd.to_path_buf(),
    };
    let directory = target
        .ancestors()
        .find(|ancestor| ancestor.is_dir())
        .with_context(|| {
            format!(
                "INVALID_INPUT: no existing directory holds {}",
                target.display()
            )
        })?;
    let (root, common_dir) = worktree_and_common_dir(directory)
        .map_err(|error| anyhow::anyhow!("NOT_A_REPOSITORY: {error:#}"))?;
    let root = root.canonicalize().unwrap_or(root);
    let database = match database {
        Some(database) if database.is_absolute() => database.to_path_buf(),
        Some(database) => cwd.join(database),
        None => common_dir.join("foremerge").join("state.sqlite3"),
    };
    let store = Store::open_existing_read_only(&database)?;
    store.ensure_current_schema()?;
    crate::service::ensure_ledger_repository(&database, &common_dir)?;
    Ok((store, root))
}

/// The agents registered with the worktree at `root` that are still calling
/// Foremerge, in registration order.
fn live_worktree_agents(conn: &rusqlite::Connection, root: &Path) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT id, worktree, last_seen_at FROM agents WHERE worktree IS NOT NULL
         ORDER BY registered_at, id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, worktree, last_seen_at)| {
            let worktree = PathBuf::from(worktree);
            worktree.canonicalize().unwrap_or(worktree) == root
                && !crate::service::is_stale(last_seen_at)
        })
        .map(|(id, _, _)| id)
        .collect())
}

fn updates_report(
    cwd: &Path,
    path: Option<&Path>,
    database: Option<&Path>,
    agent_ids: &[String],
    after: Option<&str>,
    limit: usize,
) -> Result<UpdatesReport> {
    let (store, root) = worktree_ledger(cwd, path, database)?;
    let conn = store.lock()?;
    let (agents, worktree) = if agent_ids.is_empty() {
        (live_worktree_agents(&conn, &root)?, Some(root))
    } else {
        for agent in agent_ids {
            let known: Option<String> = conn
                .query_row("SELECT id FROM agents WHERE id = ?1", [agent], |row| {
                    row.get(0)
                })
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    error => Err(error),
                })?;
            if known.is_none() {
                bail!("NOT_FOUND: agent {agent}");
            }
        }
        (agent_ids.to_vec(), None)
    };
    let tx = conn.unchecked_transaction()?;
    let updates = crate::updates::collect(&tx, &agents, after, limit)?;
    let notice = updates_notice(&tx, &updates.entries, updates.more)?;
    drop(tx);
    Ok(UpdatesReport {
        updates,
        agent_ids: agents,
        worktree,
        notice,
    })
}

/// The root of the worktree holding `directory`, and its Git common
/// directory, from one `git rev-parse`. `git::discover` also reads the branch
/// and HEAD, which this query has no use for, at three more Git processes on
/// every edit the hook sees.
fn worktree_and_common_dir(directory: &Path) -> Result<(PathBuf, PathBuf)> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ])
        .output()
        .context("run git rev-parse")?;
    if !output.status.success() {
        bail!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    match (lines.next(), lines.next()) {
        (Some(root), Some(common_dir)) if !root.is_empty() && !common_dir.is_empty() => {
            Ok((PathBuf::from(root), PathBuf::from(common_dir)))
        }
        _ => bail!("git rev-parse named no worktree root and common directory"),
    }
}

/// Open the ledger for a command that only reads it: never created, migrated
/// or written. It is refused where `open_service` would refuse it: a ledger
/// at another schema, or one bound to another repository.
fn open_read_only_store(database: &Path, common_dir: Option<&Path>) -> Result<Store> {
    let store = Store::open_existing_read_only(database)?;
    store.ensure_current_schema()?;
    if let Some(common_dir) = common_dir {
        crate::service::ensure_ledger_repository(database, common_dir)?;
    }
    Ok(store)
}

/// `export`: read the record through a read-only connection, then print it or
/// write it to `--output`.
fn run_export(cwd: &Path, database: &Path, args: ExportArgs, json_mode: bool) -> Result<()> {
    let repo = git::discover(cwd).ok();
    let selection = match (args.branch, args.task, args.intent) {
        (Some(branch), _, _) => export::Selection::branch(&branch),
        (_, Some(task), _) => export::Selection::Task(task),
        (_, _, Some(intent)) => export::Selection::Intent(intent.trim().to_string()),
        (None, None, None) => match repo.as_ref() {
            Some(repo) => match repo.branch.as_deref() {
                Some(branch) => export::Selection::branch(branch),
                None => bail!(
                    "INVALID_INPUT: this worktree is on a detached HEAD, so it has no branch to export; pass --branch, --task or --intent"
                ),
            },
            None => bail!(
                "INVALID_INPUT: no Git repository at {}, so there is no current branch to export; run this inside the repository, or pass --branch, --task or --intent",
                cwd.display()
            ),
        },
    };
    let output = args.output.map(|path| {
        if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        }
    });
    // Before anything is read: the record is written over whatever the path
    // names, so a mistyped one must not reach the ledger or its backups.
    if let Some(output) = output.as_deref() {
        ensure_output_outside_ledger(output, database)?;
        if fs::metadata(output).is_ok_and(|metadata| !metadata.is_file()) {
            bail!(
                "INVALID_INPUT: --output {} is there and is not a regular file",
                output.display()
            );
        }
    }
    let store = open_read_only_store(
        database,
        repo.as_ref().map(|repo| repo.common_dir.as_path()),
    )?;
    let roots: Vec<PathBuf> = repo.into_iter().map(|repo| repo.root).collect();
    let record = export::export(&store, &selection, &roots)?;
    drop(store);
    match output {
        Some(output) => {
            write_export(&output, &record.markdown)
                .with_context(|| format!("write the export to {}", output.display()))?;
            if json_mode {
                let mut value = serde_json::to_value(&record)?;
                if let Some(object) = value.as_object_mut() {
                    object.remove("markdown");
                    object.insert("output".to_string(), json!(output));
                }
                emit(true, value)?;
            } else {
                eprintln!("Wrote the coordination record to {}", output.display());
            }
        }
        None if json_mode => emit(true, serde_json::to_value(&record)?)?,
        None => {
            let stdout = io::stdout();
            let mut stdout = stdout.lock();
            stdout.write_all(record.markdown.as_bytes())?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Put `text` at `path` in one step: written to a new file beside it and
/// renamed into place, so an interrupted export leaves what was there, and the
/// contents of an existing file are never written into. That file may have
/// another name somewhere else.
fn write_export(path: &Path, text: &str) -> Result<()> {
    // Through a symbolic link, to the file it names.
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let existing = fs::metadata(&path).ok();
    let name = path
        .file_name()
        .context("it names no file")?
        .to_string_lossy();
    let staged = path.with_file_name(format!(".{name}.{}.tmp", Uuid::new_v4().simple()));
    let written = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        if let Some(metadata) = existing {
            fs::set_permissions(&staged, metadata.permissions())?;
        }
        fs::rename(&staged, &path)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&staged);
    }
    written
}

/// Whether `path` is a second name for a file under `directory`: a hard link.
#[cfg(unix)]
fn is_another_name_for_a_file_in(path: &Path, directory: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(target) = fs::metadata(path) else {
        return false;
    };
    if target.nlink() < 2 {
        return false;
    }
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory).into_iter().flatten().flatten();
        for entry in entries {
            match entry.metadata() {
                Ok(metadata) if metadata.is_dir() => pending.push(entry.path()),
                Ok(metadata)
                    if (metadata.dev(), metadata.ino()) == (target.dev(), target.ino()) =>
                {
                    return true;
                }
                _ => {}
            }
        }
    }
    false
}

/// Elsewhere the standard library cannot tell. [`write_export`] replaces the
/// name and leaves the ledger's file as it is.
#[cfg(not(unix))]
fn is_another_name_for_a_file_in(_: &Path, _: &Path) -> bool {
    false
}

/// Refuse an export path inside the ledger's directory, which holds the
/// ledger, its write-ahead log, the repository token and ledger backups. A
/// symbolic link is judged by where it points, and a hard link by the file it
/// is another name for.
fn ensure_output_outside_ledger(output: &Path, database: &Path) -> Result<()> {
    fn resolve(path: &Path) -> PathBuf {
        if let Ok(resolved) = path.canonicalize() {
            return resolved;
        }
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => parent
                .canonicalize()
                .map(|parent| parent.join(name))
                .unwrap_or_else(|_| path.to_path_buf()),
            _ => path.to_path_buf(),
        }
    }
    let is_link = std::fs::symlink_metadata(output)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false);
    if is_link && output.canonicalize().is_err() {
        bail!(
            "INVALID_INPUT: --output {} is a symbolic link to a file that does not exist; name the file itself",
            output.display()
        );
    }
    if let Some(ledger_dir) = database.parent() {
        let ledger_dir = resolve(ledger_dir);
        if resolve(output).starts_with(&ledger_dir) {
            bail!(
                "INVALID_INPUT: --output {} is inside the ledger's directory {}; write the export somewhere else",
                output.display(),
                ledger_dir.display()
            );
        }
        if is_another_name_for_a_file_in(output, &ledger_dir) {
            bail!(
                "INVALID_INPUT: --output {} is another name for a file in the ledger's directory {}; write the export somewhere else",
                output.display(),
                ledger_dir.display()
            );
        }
    }
    Ok(())
}

async fn execute_service(
    command: Commands,
    service: Foremerge,
    cwd: &Path,
    json_mode: bool,
) -> Result<()> {
    let value = match command {
        Commands::Cloud(CloudCommand::Watch {
            interval_seconds,
            once,
        }) => {
            let mut previous = None;
            let mut failures = 0_u32;
            loop {
                let result = tokio::select! {
                    result = crate::cloud_watch::cycle(&service, cwd) => result,
                    result = tokio::signal::ctrl_c() => { result?; return Ok(()); }
                };
                match result {
                    Ok(update) => {
                        failures = 0;
                        if previous.as_ref() != Some(&update) {
                            emit(json_mode, serde_json::to_value(&update)?)?;
                        }
                        previous = Some(update);
                    }
                    Err(error) => {
                        let code = cloud::error_code(&error);
                        if once || code == "NOT_LINKED" {
                            return Err(error);
                        }
                        if failures == 0 {
                            emit(json_mode, json!({"sync": "degraded", "error_code": code}))?;
                        }
                        failures = failures.saturating_add(1);
                    }
                }
                if once {
                    return Ok(());
                }
                tokio::select! {
                    _ = tokio::time::sleep(crate::cloud_watch::retry_delay(interval_seconds, failures)) => {},
                    result = tokio::signal::ctrl_c() => { result?; return Ok(()); }
                }
            }
        }
        Commands::Cloud(CloudCommand::Login {
            base_url,
            client_name,
            scopes,
            force,
            timeout_seconds,
        }) => serde_json::to_value(
            cloud::login(
                service.store(),
                cwd,
                cloud::CloudLoginRequest {
                    base_url,
                    client_name,
                    scopes,
                    force,
                    timeout_seconds,
                },
                |prompt| emit_cloud_device_prompt(json_mode, prompt),
            )
            .await?,
        )?,
        Commands::Cloud(CloudCommand::Link {
            project,
            base_url,
            origin,
            credential_ref,
            force,
        }) => serde_json::to_value(cloud::link(
            service.store(),
            cwd,
            cloud::CloudLinkRequest {
                project_id: project,
                base_url,
                origin_id: origin,
                credential_ref,
                force,
            },
        )?)?,
        Commands::Cloud(CloudCommand::Status) => {
            serde_json::to_value(cloud::status(service.store(), cwd)?)?
        }
        Commands::Cloud(CloudCommand::Flush {
            max_commands,
            timeout_seconds,
        }) => serde_json::to_value(
            cloud::flush_outbox(
                service.store(),
                cwd,
                cloud::DeliveryOptions {
                    max_commands,
                    timeout_seconds,
                },
            )
            .await?,
        )?,
        Commands::Cloud(CloudCommand::Sync {
            page_size,
            max_pages,
            timeout_seconds,
        }) => serde_json::to_value(
            cloud::sync(
                service.store(),
                cwd,
                cloud::SyncOptions {
                    page_size,
                    max_pages,
                    timeout_seconds,
                },
            )
            .await?,
        )?,
        Commands::Cloud(CloudCommand::Logout {
            local_only,
            timeout_seconds,
        }) => serde_json::to_value(
            cloud::logout(
                service.store(),
                cwd,
                cloud::CloudLogoutOptions {
                    local_only,
                    timeout_seconds,
                },
            )
            .await?,
        )?,
        Commands::Cloud(CloudCommand::AbandonOrigin {
            failed_command,
            reason,
            acknowledge_local_cloud_divergence,
        }) => serde_json::to_value(cloud::abandon_origin(
            service.store(),
            cwd,
            cloud::CloudAbandonOriginRequest {
                failed_command_id: failed_command,
                reason,
                acknowledge_local_cloud_divergence,
            },
        )?)?,
        Commands::Cloud(CloudCommand::Unlink) => {
            serde_json::to_value(cloud::unlink(service.store(), cwd)?)?
        }
        Commands::Agent(AgentCommand::Register {
            name,
            model,
            capabilities,
            worktree,
            no_worktree,
        }) => {
            let worktree = if no_worktree {
                None
            } else {
                Some(
                    worktree
                        .unwrap_or_else(|| cwd.to_path_buf())
                        .to_string_lossy()
                        .into_owned(),
                )
            };
            let attempt = service.register_agent_publish_through(RegisterAgentRequest {
                agent_id: None,
                name,
                model,
                capabilities,
                worktree,
            })?;
            let local_reference = format!("agent {}", attempt.local.agent.id);
            cloud::complete_mutation_attempt(service.store(), attempt, &local_reference).await?
        }
        Commands::Agent(AgentCommand::List) => serde_json::to_value(service.list_agents()?)?,
        Commands::Intent(IntentCommand::Show { intent_id }) => {
            serde_json::to_value(service.show_intent(&intent_id)?)?
        }
        Commands::Intent(IntentCommand::Publish {
            agent_id,
            task,
            summary,
            rationale,
            scopes,
            depends_on,
            metadata,
        }) => {
            let attempt = service.publish_intent_publish_through(PublishIntentRequest {
                intent_id: None,
                task_id: None,
                agent_id,
                task,
                scopes: parse_scope_claims(&scopes, &summary)?,
                summary,
                rationale,
                depends_on,
                metadata: serde_json::from_str(&metadata).context("parse --metadata-json")?,
            })?;
            let local_reference = format!("intent {}", attempt.local.intent.id);
            cloud::complete_mutation_attempt(service.store(), attempt, &local_reference).await?
        }
        Commands::Work(WorkCommand::Claim {
            agent_id,
            intent_id,
            scopes,
            reason,
            lease_seconds,
        }) => serde_json::to_value(service.claim_work(ClaimWorkRequest {
            agent_id,
            intent_id,
            scopes: parse_scopes(&scopes)?,
            reason,
            lease_seconds,
        })?)?,
        Commands::Work(WorkCommand::Query {
            agent_id,
            status,
            scope,
            open,
            limit,
        }) => serde_json::to_value(service.query_work(WorkQuery {
            agent_id,
            status,
            scope: scope.as_deref().map(Scope::parse).transpose()?,
            open,
            limit,
        })?)?,
        Commands::Work(WorkCommand::Start {
            intent_id,
            agent_id,
        }) => serde_json::to_value(service.start_work(&agent_id, &intent_id)?)?,
        Commands::Work(WorkCommand::Adopt {
            intent_id,
            agent_id,
            reason,
            allow_published_changeset,
        }) => serde_json::to_value(service.adopt_intent(
            &agent_id,
            &intent_id,
            &reason,
            allow_published_changeset,
        )?)?,
        Commands::Work(WorkCommand::Wait {
            intent_id,
            agent_id,
            reason,
        }) => serde_json::to_value(service.mark_waiting(&agent_id, &intent_id, &reason)?)?,
        Commands::Work(WorkCommand::Resume {
            intent_id,
            agent_id,
            human: _,
        }) => serde_json::to_value(match agent_id {
            Some(agent_id) => service.resume_work(&agent_id, &intent_id)?,
            None => service.clear_wait_as_human(&intent_id)?,
        })?,
        Commands::Work(WorkCommand::Discard {
            intent_id,
            agent_id,
            human: _,
            reason,
            landed,
            allow_own_branch,
        }) => serde_json::to_value(match (agent_id, landed) {
            (Some(agent_id), Some(landed)) if allow_own_branch => {
                service.close_landed_work_on_own_branch(&agent_id, &intent_id, &reason, &landed)?
            }
            (Some(agent_id), Some(landed)) => {
                service.close_landed_work(&agent_id, &intent_id, &reason, &landed)?
            }
            (Some(agent_id), None) => service.discard_work(&agent_id, &intent_id, &reason)?,
            (None, _) => service.discard_work_as_human(&intent_id, &reason)?,
        })?,
        Commands::Work(WorkCommand::Watch {
            mut after_seq,
            interval_ms,
            once,
        }) => {
            loop {
                let events = service.events(after_seq, 100)?;
                for event in &events {
                    emit(json_mode, serde_json::to_value(event)?)?;
                    after_seq = event.seq;
                }
                if once {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(interval_ms.clamp(100, 10_000))).await;
            }
            return Ok(());
        }
        Commands::Conflicts(ConflictCommand::Check {
            agent_id,
            intent_id,
            intent,
            scopes,
        }) => serde_json::to_value(service.check_conflicts(ConflictCheckRequest {
            agent_id,
            intent_id,
            scopes: parse_scope_claims(&scopes, intent.as_deref().unwrap_or_default())?,
            intent,
        })?)?,
        Commands::Assess(AssessCommand::Record {
            agent_id,
            intent_id,
            related_intent_id,
            verdict,
            rationale,
            action,
        }) => serde_json::to_value(
            service.record_assessment(RecordAssessmentRequest {
                agent_id,
                intent_id,
                related_intent_id,
                verdict: serde_json::from_value(serde_json::json!(verdict))
                    .context("--verdict must be conflicts, compatible, duplicate, or depends_on")?,
                rationale,
                action: serde_json::from_value(serde_json::json!(action))
                    .context("--action must be proceeding, rescoping, waiting, or abandoning")?,
            })?,
        )?,
        Commands::Assess(AssessCommand::List { intent_id }) => {
            serde_json::to_value(service.list_assessments(&intent_id)?)?
        }
        Commands::Conflicts(ConflictCommand::List { status }) => {
            serde_json::to_value(service.list_conflicts(status.as_deref())?)?
        }
        Commands::Conflicts(ConflictCommand::Detections { conflict_id }) => {
            serde_json::to_value(service.conflict_detections(&conflict_id)?)?
        }
        Commands::Conflicts(ConflictCommand::Approve {
            conflict_id,
            agent_id,
            resolution,
            rationale,
        }) => {
            let attempt = service.approve_conflict_resolution_publish_through(
                &conflict_id,
                ResolveConflictRequest {
                    agent_id,
                    resolution,
                    rationale,
                },
            )?;
            cloud::complete_routed_mutation(service.store(), attempt).await?
        }
        Commands::Conflicts(ConflictCommand::Approvals { conflict_id }) => {
            serde_json::to_value(service.conflict_resolution_approvals(&conflict_id)?)?
        }
        Commands::Conflicts(ConflictCommand::Resolve {
            conflict_id,
            agent_id,
            resolution,
            rationale,
            coordination_message_ids,
            approval_ids,
        }) => {
            let attempt = service.resolve_conflict_publish_through(
                &conflict_id,
                ResolveConflictRequest {
                    agent_id,
                    resolution,
                    rationale,
                },
                coordination_message_ids,
                approval_ids,
                false,
            )?;
            cloud::complete_routed_mutation(service.store(), attempt).await?
        }
        Commands::Changeset(ChangeSetCommand::Publish {
            agent_id,
            intent_id,
            summary,
            files,
            symbols,
            contracts,
            dependencies,
            reported_tests,
            decision,
            decision_rationale,
            provenance,
            git_ref,
            base_ref,
            worktree,
        }) => {
            let tests = reported_tests
                .into_iter()
                .map(|value| {
                    let (command, status) = value.split_once('=').unwrap_or((&value, "REPORTED"));
                    TestEvidence {
                        command: command.to_string(),
                        status: status.to_string(),
                        summary: Some(
                            "Agent-reported provenance; does not satisfy acceptance gate."
                                .to_string(),
                        ),
                    }
                })
                .collect();
            let decisions = decision
                .map(|title| DecisionInput {
                    title,
                    rationale: decision_rationale.unwrap_or_default(),
                    alternatives: vec![],
                })
                .into_iter()
                .collect();
            serde_json::to_value(service.publish_changeset(PublishChangeSetRequest {
                agent_id,
                intent_id,
                summary,
                files,
                symbols,
                contracts,
                dependencies,
                tests,
                decisions,
                provenance: serde_json::from_str(&provenance).context("parse --provenance-json")?,
                git_ref,
                base_ref,
                worktree: worktree.map(|value| value.to_string_lossy().into_owned()),
            })?)?
        }
        Commands::Changeset(ChangeSetCommand::Show { changeset_id }) => {
            serde_json::to_value(service.get_changeset(&changeset_id)?)?
        }
        Commands::Changeset(ChangeSetCommand::Pairs { changeset_id }) => {
            serde_json::to_value(service.pair_validations(&changeset_id)?)?
        }
        Commands::Changeset(ChangeSetCommand::Attempts { changeset_id }) => {
            serde_json::to_value(service.validation_attempts(&changeset_id)?)?
        }
        Commands::Changeset(ChangeSetCommand::Validate {
            changeset_id,
            worktree,
            timeout_seconds,
            command,
        }) => serde_json::to_value(
            service
                .validate_changeset(
                    &changeset_id,
                    ValidationRequest {
                        command,
                        worktree: worktree.map(|value| value.to_string_lossy().into_owned()),
                        timeout_seconds,
                    },
                )
                .await?,
        )?,
        Commands::Changeset(ChangeSetCommand::ValidatePair {
            changeset_id,
            other_changeset_id,
            check,
        }) => serde_json::to_value(
            service
                .validate_pair(PairValidationRequest {
                    changeset_ids: [changeset_id, other_changeset_id],
                    check,
                })
                .await?,
        )?,
        Commands::Changeset(ChangeSetCommand::Accept {
            changeset_id,
            git_ref,
            allow_high_conflicts,
            allow_unverified,
            override_reason,
        }) => serde_json::to_value(service.accept_changeset(
            &changeset_id,
            AcceptRequest {
                git_ref,
                allow_high_conflicts,
                allow_unverified,
                override_reason,
            },
        )?)?,
        Commands::Changeset(ChangeSetCommand::Commit {
            changeset_id,
            git_ref,
            allow_own_branch,
        }) => {
            let recorded = if allow_own_branch {
                service.record_commit_on_own_branch(&changeset_id, &git_ref)?
            } else {
                service.record_commit(&changeset_id, &git_ref)?
            };
            if !json_mode {
                for warning in &recorded.warnings {
                    eprintln!("warning: {warning}");
                }
            }
            serde_json::to_value(recorded)?
        }
        Commands::Coordinate(CoordinateCommand::Send {
            from_agent_id,
            to_agent_id,
            message,
            conflict_id,
            changeset_id,
        }) => {
            let attempt = service.coordinate_with_agent_publish_through(CoordinateRequest {
                from_agent_id,
                to_agent_id,
                message,
                conflict_id,
                changeset_id,
            })?;
            cloud::complete_routed_mutation(service.store(), attempt).await?
        }
        Commands::Coordinate(CoordinateCommand::Inbox { agent_id, agent }) => {
            let agent_id = match (agent_id, agent) {
                (Some(positional), Some(flag)) if positional != flag => bail!(
                    "INVALID_INPUT: the positional AGENT_ID ({positional}) and --agent ({flag}) disagree; pass the agent id once"
                ),
                (Some(positional), _) => positional,
                (None, Some(flag)) => flag,
                (None, None) => {
                    bail!("INVALID_INPUT: coordinate inbox requires an agent id via --agent")
                }
            };
            serde_json::to_value(service.inbox(&agent_id)?)?
        }
        Commands::Events(EventCommand::List { after_seq, limit }) => {
            serde_json::to_value(service.events(after_seq, limit)?)?
        }
        Commands::Events(EventCommand::Audit { page_size }) => {
            serde_json::to_value(service.store().audit_event_chain(page_size)?)?
        }
        Commands::Graph => service.graph()?,
        Commands::Status { check_updates } => {
            let report = service.status()?;
            // Only on request, as in doctor: the default local workflow makes
            // no network call. The field is added here, not to StatusReport,
            // so the HTTP and MCP status answers stay as they are.
            let update_check = if check_updates {
                Some(upgrade::check_for_update().await)
            } else {
                None
            };
            if !json_mode {
                let mut screen = render_status(&report).trim_end().to_string();
                if let Some(check) = &update_check {
                    screen.push_str(&format!("\n\nUpdate\n  {}", check.summary()));
                }
                write_stdout_line(&screen)?;
                return Ok(());
            }
            let mut value = serde_json::to_value(report)?;
            if let (Some(check), Some(object)) = (update_check, value.as_object_mut()) {
                object.insert("update_check".to_string(), serde_json::to_value(check)?);
            }
            value
        }
        _ => bail!("unsupported command dispatch"),
    };
    emit(json_mode, value)
}

fn parse_scopes(values: &[String]) -> Result<Vec<Scope>> {
    values.iter().map(|value| Scope::parse(value)).collect()
}

/// Parse `KIND:KEY=OPERATION`, the form an intent declares.
///
/// The operation may be omitted, in which case it is inferred from the
/// summary and marked as inferred. Agents always declare it; the inference
/// exists so a person typing at a terminal is not forced to. An inferred
/// operation never produces an asserted conflict, so the cost of omitting it
/// is a weaker signal rather than a wrong one.
fn parse_scope_claims(values: &[String], summary: &str) -> Result<Vec<ScopeClaim>> {
    values
        .iter()
        .map(|value| {
            let (scope_text, operation) = match value.rsplit_once('=') {
                Some((scope_text, operation)) => (scope_text, Some(operation)),
                None => (value.as_str(), None),
            };
            let scope = Scope::parse(scope_text)?;
            match operation {
                Some(operation) => Ok(ScopeClaim::new(scope, Operation::parse(operation)?)),
                None => {
                    let inferred = crate::conflict::infer_operation(summary, &scope)
                        .unwrap_or(Operation::Modify);
                    Ok(ScopeClaim::inferred(scope, inferred))
                }
            }
        })
        .collect()
}

fn scope_text(scope: &Scope) -> String {
    format!("{}:{}", scope.kind, scope.key)
}

fn pad(value: &str, width: usize) -> String {
    format!("{value:<width$}")
}

/// How long something has waited, to the minute under a day and to the hour
/// past it: `45m`, `3h 05m`, `2d 4h`.
fn waited_text(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else {
        format!("{minutes}m")
    }
}

/// Render the status report as one readable plain-text screen with aligned
/// columns and no color codes. Where the report left entries out, the screen
/// says how many and which command lists them.
fn render_status(report: &StatusReport) -> String {
    let mut out = String::new();

    // Counting silent agents as active is how `status` came to claim eleven
    // agents were working when most had been dead for hours.
    let stale = report.stale_agents;
    let live = (report.agents.len() + report.agents_omitted).saturating_sub(stale);
    out.push_str(&format!(
        "Agents ({live} active{})\n",
        if stale > 0 {
            format!(", {stale} silent for over 2h")
        } else {
            String::new()
        }
    ));
    if report.agents.is_empty() {
        out.push_str("  none\n");
    } else {
        let name_width = column_width(report.agents.iter().map(|agent| agent.name.as_str()));
        let model_width = column_width(
            report
                .agents
                .iter()
                .map(|agent| agent.model.as_deref().unwrap_or("-")),
        );
        for agent in &report.agents {
            out.push_str(&format!(
                "  {}  {}  {}\n",
                pad(&agent.name, name_width),
                pad(agent.model.as_deref().unwrap_or("-"), model_width),
                agent.worktree.as_deref().unwrap_or("-"),
            ));
        }
    }
    push_omitted(
        &mut out,
        "  ",
        report.agents_omitted,
        "foremerge agent list",
    );

    let intent_total: usize = report.intents.iter().map(|group| group.count).sum();
    out.push_str(&format!("\nIntents ({intent_total})\n"));
    if report.intents.is_empty() {
        out.push_str("  none\n");
    }
    for group in &report.intents {
        let mut counts = vec![group.count.to_string()];
        if group.stranded > 0 {
            counts.push(format!("{} stranded", group.stranded));
        }
        if group.waiting_on_human > 0 {
            counts.push(format!("{} waiting on a human", group.waiting_on_human));
        }
        out.push_str(&format!("  {} ({})\n", group.status, counts.join(", ")));
        let name_width = column_width(
            group
                .intents
                .iter()
                .map(|intent| intent.agent_name.as_str()),
        );
        for intent in &group.intents {
            let marker = match (&intent.waiting_on_human, intent.stranded) {
                (Some(waiting), _) => format!(
                    "[waiting on a human for {}] ",
                    waited_text(waiting.waited_seconds)
                ),
                (None, true) => "[stranded] ".to_string(),
                (None, false) => String::new(),
            };
            out.push_str(&format!(
                "    {}  {}  {}{}\n",
                intent.id,
                pad(&intent.agent_name, name_width),
                marker,
                intent.summary,
            ));
            if let Some(waiting) = &intent.waiting_on_human {
                out.push_str(&format!(
                    "      since {}: {}\n",
                    waiting.since, waiting.reason
                ));
            }
        }
        push_omitted(
            &mut out,
            "    ",
            group.omitted,
            &format!("foremerge work query --status {}", group.status),
        );
    }

    out.push_str(&format!(
        "\nActive claims ({})\n",
        report.claims.len() + report.claims_omitted
    ));
    if report.claims.is_empty() {
        out.push_str("  none\n");
    } else {
        let name_width = column_width(report.claims.iter().map(|claim| claim.agent_name.as_str()));
        let scopes: Vec<String> = report
            .claims
            .iter()
            .map(|claim| scope_text(&claim.scope))
            .collect();
        let scope_width = column_width(scopes.iter().map(String::as_str));
        for (claim, scope) in report.claims.iter().zip(&scopes) {
            out.push_str(&format!(
                "  {}  {}  {}  lease expires {}\n",
                pad(&claim.agent_name, name_width),
                pad(scope, scope_width),
                claim.intent_id,
                claim.lease_expires_at,
            ));
        }
    }
    push_omitted(
        &mut out,
        "  ",
        report.claims_omitted,
        "foremerge work query",
    );

    out.push_str(&format!(
        "\nConflicts ({} open or coordinating)\n",
        report.conflicts.len() + report.conflicts_omitted + report.conflicts_on_stopped_work
    ));
    if report.conflicts.is_empty()
        && report.conflicts_omitted == 0
        && report.conflicts_on_stopped_work == 0
    {
        out.push_str("  none\n");
    }
    for conflict in &report.conflicts {
        let scope = conflict
            .scope
            .as_ref()
            .map(|value| format!("  scope {}", scope_text(value)))
            .unwrap_or_default();
        out.push_str(&format!(
            "  {}  {}  {}  {}{}\n",
            conflict.id, conflict.kind, conflict.severity, conflict.status, scope,
        ));
        if let (Some(agent_name), Some(intent_id)) = (
            conflict.source_agent_name.as_deref(),
            conflict.source_intent_id.as_deref(),
        ) {
            out.push_str(&format!("    {agent_name} ({intent_id})\n"));
        }
        out.push_str(&format!(
            "    {} ({})\n",
            conflict.target_agent_name, conflict.target_intent_id,
        ));
    }
    // The list holds OPEN and COORDINATING conflicts, and `conflicts list`
    // takes one status, so the hint names both.
    push_omitted(
        &mut out,
        "  ",
        report.conflicts_omitted,
        "foremerge conflicts list --status OPEN, and --status COORDINATING",
    );
    if report.conflicts_on_stopped_work > 0 {
        out.push_str(&format!(
            "  {} below HIGH involve only work that has stopped or finished; \
             closing or adopting that work clears them\n",
            report.conflicts_on_stopped_work
        ));
    }

    // Shown only when there is one, so a ledger without a stalled
    // negotiation reads as it always did.
    if !report.wait_cycles.is_empty() {
        out.push_str(&format!(
            "\nWait cycles ({})\n",
            report.wait_cycles.len() + report.wait_cycles_omitted
        ));
        for cycle in &report.wait_cycles {
            out.push_str(&format!("  {}\n", cycle.message));
            for wait in &cycle.waits {
                out.push_str(&format!(
                    "    {} waits on {} ({})\n",
                    wait.intent_id, wait.waiting_on, wait.assessment_id
                ));
            }
        }
        // No other read lists cycles, so the hint says how to reach the rest.
        if report.wait_cycles_omitted > 0 {
            out.push_str(&format!(
                "  ... and {} more, listed once those above are broken\n",
                report.wait_cycles_omitted
            ));
        }
    }

    // Shown only when there is something to show: on a ledger where agents
    // assess what they are told about, this section never appears.
    let proceeded_total =
        report.proceeded_past_findings.len() + report.proceeded_past_findings_omitted;
    if proceeded_total > 0 {
        out.push_str(&format!(
            "\nWent ahead past unassessed findings ({proceeded_total})\n"
        ));
        let name_width = column_width(
            report
                .proceeded_past_findings
                .iter()
                .map(|entry| entry.agent_name.as_str()),
        );
        for entry in &report.proceeded_past_findings {
            let action = match entry.changeset_id.as_deref() {
                Some(changeset_id) => format!("{} {changeset_id}", entry.action),
                None => entry.action.clone(),
            };
            out.push_str(&format!(
                "  {}  {}  {}  {}\n",
                entry.intent_id,
                pad(&entry.agent_name, name_width),
                action,
                entry.recorded_at,
            ));
            for finding in &entry.findings {
                out.push_str(&format!(
                    "    {}  {}  {}  not assessed: {}\n",
                    finding.conflict_id, finding.kind, finding.severity, finding.related_intent_id,
                ));
            }
        }
        push_omitted(
            &mut out,
            "  ",
            report.proceeded_past_findings_omitted,
            "the intent.proceeded_past_findings events in foremerge events list",
        );
    }

    let changeset_total: usize = report.changesets.iter().map(|group| group.count).sum();
    out.push_str(&format!("\nChangeSets ({changeset_total})\n"));
    if report.changesets.is_empty() {
        out.push_str("  none\n");
    }
    for group in &report.changesets {
        if group.ids.is_empty() {
            out.push_str(&format!("  {} ({})\n", group.status, group.count));
        } else {
            let more = if group.omitted > 0 {
                format!(" and {} more", group.omitted)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "  {} ({}): {}{more}\n",
                group.status,
                group.count,
                group.ids.join(", ")
            ));
        }
    }

    out
}

/// Say how many entries a capped section left out, and where to find them.
fn push_omitted(out: &mut String, indent: &str, omitted: usize, command: &str) {
    if omitted > 0 {
        out.push_str(&format!("{indent}... and {omitted} more: {command}\n"));
    }
}

fn column_width<'a>(values: impl Iterator<Item = &'a str>) -> usize {
    values.map(str::len).max().unwrap_or(0)
}

fn emit(json_mode: bool, value: Value) -> Result<()> {
    if json_mode {
        write_stdout_line(&serde_json::to_string(
            &json!({ "ok": true, "data": value }),
        )?)?;
    } else if let Some(array) = value.as_array() {
        if array.is_empty() {
            write_stdout_line("No results.")?;
        } else {
            write_stdout_line(&serde_json::to_string_pretty(&value)?)?;
        }
    } else {
        write_stdout_line(&serde_json::to_string_pretty(&value)?)?;
    }
    Ok(())
}

fn emit_cloud_device_prompt(
    json_mode: bool,
    prompt: &cloud::DeviceAuthorizationPrompt,
) -> Result<()> {
    if json_mode {
        return write_stdout_line(&serde_json::to_string(&cloud_device_prompt_event(prompt))?);
    }
    write_stdout_line(&format!(
        "Authorize Foremerge Cloud\nOpen: {}\nCode: {}\nDirect link: {}",
        prompt.verification_uri, prompt.user_code, prompt.verification_uri_complete
    ))
}

fn cloud_device_prompt_event(prompt: &cloud::DeviceAuthorizationPrompt) -> Value {
    json!({
        "ok": true,
        "event": "cloud_device_authorization",
        "data": prompt,
    })
}

fn write_stdout_line(value: &str) -> Result<()> {
    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    stdout.write_all(value.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn ensure_token(cwd: &Path) -> Result<PathBuf> {
    let path = git::runtime_dir(cwd).join("token");
    let parent = path.parent().expect("token parent");
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    if !path.exists() {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(mut file) => file.write_all(Uuid::new_v4().simple().to_string().as_bytes())?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let metadata = std::fs::symlink_metadata(&path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        bail!(
            "INVALID_INPUT: token path must be a regular file: {}",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(path)
}

fn read_or_create_token(cwd: &Path) -> Result<String> {
    let path = ensure_token(cwd)?;
    let token = std::fs::read_to_string(&path)?.trim().to_string();
    if token.is_empty() {
        bail!("CORRUPT_STORE: token file is empty: {}", path.display());
    }
    Ok(token)
}

async fn run_raw_request(cwd: &Path, request: RequestArgs, json_mode: bool) -> Result<()> {
    if !request.path.starts_with('/') || request.path.contains("..") {
        bail!("INVALID_INPUT: API path must be absolute and cannot contain '..'");
    }
    let url = format!("{}{}", request.url.trim_end_matches('/'), request.path);
    let parsed_url = reqwest::Url::parse(&url).context("INVALID_INPUT: parse --url")?;
    let loopback = parsed_url
        .host_str()
        .and_then(|host| host.parse::<std::net::IpAddr>().ok())
        .is_some_and(|address| address.is_loopback());
    if parsed_url.scheme() != "http" || !loopback {
        bail!(
            "INVALID_INPUT: raw requests may send the repository token only to a loopback HTTP address"
        );
    }
    let client = reqwest::Client::builder().no_proxy().build()?;
    let mut builder = match request.method {
        HttpMethod::Get => client.get(&url),
        HttpMethod::Post => client.post(&url),
    };
    let token_path = git::runtime_dir(cwd).join("token");
    if token_path.exists() {
        builder = builder.bearer_auth(read_or_create_token(cwd)?);
    }
    if let Some(body) = request.body {
        builder = builder.json(&serde_json::from_str::<Value>(&body).context("parse --body JSON")?);
    }
    let response = builder.send().await?;
    let status = response.status();
    let value = response.json::<Value>().await?;
    if !status.is_success() {
        bail!("API_ERROR: HTTP {status}: {value}");
    }
    if json_mode {
        write_stdout_line(&serde_json::to_string(&value)?)?;
    } else {
        write_stdout_line(&serde_json::to_string_pretty(&value)?)?;
    }
    Ok(())
}

/// The subcommand path clap matched, such as `intent publish`.
fn command_path(matches: &clap::ArgMatches) -> String {
    let mut names = Vec::new();
    let mut current = matches;
    while let Some((name, next)) = current.subcommand() {
        names.push(name);
        current = next;
    }
    names.join(" ")
}

fn error_code(error: &anyhow::Error) -> String {
    error_code_from_message(&format!("{error:#}"))
}

fn error_code_from_message(message: &str) -> String {
    message
        .split_once(':')
        .map(|(value, _)| value)
        .filter(|value| {
            value
                .chars()
                .all(|character| character.is_ascii_uppercase() || character == '_')
        })
        .unwrap_or("ERROR")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// `--help` is how an agent without MCP learns to declare an operation,
    /// and only a declared operation can produce a HIGH finding. The kinds and
    /// operations in that text are typed by hand, so hold them to the parser.
    #[test]
    fn scope_help_names_the_form_and_every_kind_and_operation_the_parser_accepts() {
        let rejected = Scope::parse("unknown:key").unwrap_err().to_string();
        let kinds = rejected
            .rsplit_once("use one of ")
            .map(|(_, kinds)| kinds.to_string())
            .expect("the unknown-kind error lists every valid kind");
        let operations = |keep: fn(Operation) -> bool| {
            Operation::ALL
                .iter()
                .copied()
                .filter(|operation| keep(*operation))
                .map(Operation::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let expected = [
            kinds,
            operations(Operation::additive),
            operations(Operation::destructive),
        ];

        let cli = Cli::command();
        for path in [["intent", "publish"], ["conflicts", "check"]] {
            let command = path.join(" ");
            let scope = cli
                .find_subcommand(path[0])
                .and_then(|family| family.find_subcommand(path[1]))
                .and_then(|found| found.get_arguments().find(|arg| arg.get_id() == "scopes"))
                .unwrap_or_else(|| panic!("`{command}` has a --scope argument"));
            let value_names: Vec<&str> = scope
                .get_value_names()
                .unwrap_or_default()
                .iter()
                .map(|name| name.as_str())
                .collect();
            assert_eq!(value_names, ["KIND:KEY[=OPERATION]"], "`{command} --scope`");
            let help = scope
                .get_help()
                .map(ToString::to_string)
                .unwrap_or_default();
            let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
            for list in &expected {
                assert!(
                    help.contains(list.as_str()),
                    "`{command} --scope` help should list {list}, got: {help}"
                );
            }
            assert!(
                help.contains("HIGH"),
                "`{command} --scope` help should say what reaches HIGH, got: {help}"
            );
        }
    }

    #[test]
    fn a_forced_shutdown_is_reported_through_a_nonzero_exit_code() {
        assert_eq!(exit_code(Completion::Normal), 0);
        assert_eq!(exit_code(Completion::ForcedShutdown), 1);
    }

    #[test]
    fn the_runtime_teardown_bound_is_finite_and_shorter_than_the_http_grace() {
        // The documented worst case is the HTTP grace plus this bound, so a
        // teardown bound at or above the grace would silently double it.
        assert!(api::RUNTIME_SHUTDOWN_GRACE > Duration::ZERO);
        assert!(api::RUNTIME_SHUTDOWN_GRACE < api::shutdown_grace());
    }

    /// `work claim` and `work query` take a plain scope, and their help has to
    /// say so: the `--scope` an agent saw on `intent publish` carries an
    /// operation, and this one must not. The kinds are typed by hand, so hold
    /// them to the parser.
    #[test]
    fn work_scope_help_names_the_plain_form_and_every_kind_the_parser_accepts() {
        let rejected = Scope::parse("unknown:key").unwrap_err().to_string();
        let kinds = rejected
            .rsplit_once("use one of ")
            .map(|(_, kinds)| kinds.to_string())
            .expect("the unknown-kind error lists every valid kind");

        let cli = Cli::command();
        let work = cli.find_subcommand("work").expect("`work` is a command");
        for (command, id) in [("claim", "scopes"), ("query", "scope")] {
            let scope = work
                .find_subcommand(command)
                .and_then(|found| found.get_arguments().find(|arg| arg.get_id() == id))
                .unwrap_or_else(|| panic!("`work {command}` has a --scope argument"));
            let value_names: Vec<&str> = scope
                .get_value_names()
                .unwrap_or_default()
                .iter()
                .map(|name| name.as_str())
                .collect();
            assert_eq!(value_names, ["KIND:KEY"], "`work {command} --scope`");
            let help = scope
                .get_help()
                .map(ToString::to_string)
                .unwrap_or_default();
            let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                help.contains(&kinds),
                "`work {command} --scope` help should list {kinds}, got: {help}"
            );
            assert!(
                help.contains("=OPERATION is rejected"),
                "`work {command} --scope` help should say an operation is refused, got: {help}"
            );
        }
    }

    /// A wait cycle gets its own section on the status screen, naming both
    /// intents and each waiting assessment, and the section is absent when
    /// there is none.
    #[test]
    fn the_status_screen_shows_a_wait_cycle_only_when_there_is_one() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let mut intents = Vec::new();
        for name in ["left", "right"] {
            let agent = service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent;
            let intent = service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: "wait-cycle".into(),
                    summary: format!("{name} extends the ledger"),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(
                        Scope::new("symbol", "CreditLedger"),
                        Operation::Extend,
                    )],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent;
            intents.push((agent, intent));
        }
        assert!(!render_status(&service.status().unwrap()).contains("Wait cycles"));
        let mut recorded = Vec::new();
        for (mine, theirs) in [(0, 1), (1, 0)] {
            let outcome = service
                .record_assessment(RecordAssessmentRequest {
                    agent_id: intents[mine].0.id.clone(),
                    intent_id: intents[mine].1.id.clone(),
                    related_intent_id: intents[theirs].1.id.clone(),
                    verdict: AssessmentVerdict::DependsOn,
                    rationale: "Theirs lands first.".into(),
                    action: AssessmentAction::Waiting,
                })
                .unwrap();
            recorded.push(outcome);
        }
        assert!(recorded[0].wait_cycle.is_none());
        assert_eq!(recorded[1].action, AssessmentAction::Waiting);
        assert!(recorded[1].wait_cycle.is_some());

        let screen = render_status(&service.status().unwrap());
        assert!(screen.contains("\nWait cycles (1)\n"), "{screen}");
        for (mine, theirs) in [(0, 1), (1, 0)] {
            let line = format!(
                "    {} waits on {} ({})",
                intents[mine].1.id, intents[theirs].1.id, recorded[mine].id
            );
            assert!(screen.contains(&line), "missing {line:?} in:\n{screen}");
        }
    }

    /// `status` lists OPEN and COORDINATING conflicts under one limit, so the
    /// command it prints for the overflow has to reach both. Twenty-six HIGH
    /// conflicts, all being coordinated: 25 are listed, and the one left out
    /// is found only by `--status COORDINATING`, which an OPEN-only hint would
    /// never have pointed to.
    #[test]
    fn the_status_overflow_hint_reaches_coordinating_conflicts() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let register = |name: &str| {
            service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent
        };
        let publish = |agent: &Agent, key: &str, operation: Operation| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: "status-overflow".into(),
                    summary: format!("{operation:?} {key}"),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(Scope::new("symbol", key), operation)],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap();
        };
        let replacer = register("replacer");
        let extender = register("extender");
        let pairs = STATUS_LIST_LIMIT + 1;
        for index in 0..pairs {
            let key = format!("Ledger{index:02}");
            publish(&replacer, &key, Operation::Replace);
            publish(&extender, &key, Operation::Extend);
        }
        let open = service.list_conflicts(Some("OPEN")).unwrap();
        assert_eq!(open.len(), pairs);
        assert!(open.iter().all(|conflict| conflict.severity == "HIGH"));
        for conflict in &open {
            service
                .coordinate_with_agent(CoordinateRequest {
                    from_agent_id: extender.id.clone(),
                    to_agent_id: replacer.id.clone(),
                    message: "Which of us goes first?".into(),
                    conflict_id: Some(conflict.id.clone()),
                    changeset_id: None,
                })
                .unwrap();
        }

        let report = service.status().unwrap();
        assert_eq!(report.conflicts.len(), STATUS_LIST_LIMIT);
        assert_eq!(report.conflicts_omitted, 1, "HIGH ones are capped too");
        assert!(
            report
                .conflicts
                .iter()
                .all(|conflict| conflict.status == "COORDINATING")
        );

        let screen = render_status(&report);
        let hint = screen
            .lines()
            .find(|line| line.contains("... and 1 more:"))
            .unwrap_or_else(|| panic!("no overflow line in:\n{screen}"));
        assert!(hint.contains("--status OPEN"), "{hint}");
        assert!(hint.contains("--status COORDINATING"), "{hint}");
        // What the hint names finds every conflict the list holds or left out.
        let listed: usize = ["OPEN", "COORDINATING"]
            .into_iter()
            .map(|status| service.list_conflicts(Some(status)).unwrap().len())
            .sum();
        assert_eq!(listed, report.conflicts.len() + report.conflicts_omitted);
        assert!(service.list_conflicts(Some("OPEN")).unwrap().is_empty());
    }

    #[test]
    fn cloud_login_json_prompt_is_progress_without_secret_device_material() {
        let prompt = cloud::DeviceAuthorizationPrompt {
            user_code: "ABCD-EFGH".to_string(),
            verification_uri: "https://cloud.example/device".to_string(),
            verification_uri_complete: "https://cloud.example/device?user_code=ABCD-EFGH"
                .to_string(),
            expires_in: 600,
            interval: 5,
        };
        let value = cloud_device_prompt_event(&prompt);
        assert_eq!(value["ok"], true);
        assert_eq!(value["event"], "cloud_device_authorization");
        assert_eq!(value["data"]["user_code"], "ABCD-EFGH");
        let encoded = serde_json::to_string(&value).unwrap();
        assert!(!encoded.contains("device_code"));
        assert!(!encoded.contains("access_token"));
        assert!(!encoded.contains("refresh_token"));
    }

    /// Work that started past a finding nobody assessed gets its own section,
    /// naming the intent, the call and each finding with the intent it is
    /// against, and the section is gone once that intent is assessed.
    #[test]
    fn status_shows_work_that_went_ahead_past_an_unassessed_finding() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let register = |name: &str| {
            service
                .register_agent(RegisterAgentRequest {
                    agent_id: None,
                    name: name.into(),
                    model: None,
                    capabilities: vec![],
                    worktree: None,
                })
                .unwrap()
                .agent
        };
        let publish = |agent: &Agent, summary: &str| {
            service
                .publish_intent(PublishIntentRequest {
                    intent_id: None,
                    task_id: None,
                    agent_id: agent.id.clone(),
                    task: format!("{}-task", agent.name),
                    summary: summary.into(),
                    rationale: None,
                    scopes: vec![ScopeClaim::new(
                        Scope::new("symbol", "Ledger::append"),
                        Operation::Modify,
                    )],
                    depends_on: vec![],
                    metadata: json!({}),
                })
                .unwrap()
                .intent
        };
        let earlier = register("earlier");
        let hasty = register("hasty");
        let theirs = publish(&earlier, "Batch ledger appends");
        let mine = publish(&hasty, "Record timing metrics");
        let mut open = service.list_conflicts(Some("OPEN")).unwrap();
        assert_eq!(open.len(), 1, "{open:?}");
        let finding = open.remove(0);
        service
            .claim_work(ClaimWorkRequest {
                agent_id: hasty.id.clone(),
                intent_id: mine.id.clone(),
                scopes: vec![Scope::new("symbol", "Ledger::append")],
                reason: None,
                lease_seconds: 600,
            })
            .unwrap();
        service.start_work(&hasty.id, &mine.id).unwrap();

        let screen = render_status(&service.status().unwrap());
        let section = screen
            .split("\nWent ahead past unassessed findings (1)\n")
            .nth(1)
            .unwrap_or_else(|| panic!("no section in:\n{screen}"));
        let mut lines = section.lines();
        let entry = lines.next().unwrap();
        assert!(
            entry.starts_with(&format!("  {}  hasty  start_work  ", mine.id)),
            "{entry}"
        );
        let named = lines.next().unwrap();
        assert!(named.contains(&finding.id), "{named}");
        assert!(
            named.ends_with(&format!("not assessed: {}", theirs.id)),
            "{named}"
        );

        service
            .record_assessment(RecordAssessmentRequest {
                agent_id: hasty.id.clone(),
                intent_id: mine.id.clone(),
                related_intent_id: theirs.id.clone(),
                verdict: crate::model::AssessmentVerdict::Compatible,
                rationale: "batching and timing compose".into(),
                action: crate::model::AssessmentAction::Proceeding,
            })
            .unwrap();
        let screen = render_status(&service.status().unwrap());
        assert!(!screen.contains("Went ahead past"), "{screen}");
    }
}
