use crate::model::*;
use crate::{Foremerge, cloud, flow};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// The newest legacy MCP revision: a session opened by `initialize`.
///
/// `initialize` answers with this when the client asks for a revision the
/// server cannot serve. It used to echo `2026-07-28` back while speaking this
/// revision's wire shape, and a client that speaks only the newer era took that
/// answer at face value. The newer revision has no handshake at all, so it is
/// never one `initialize` can honestly name.
const LEGACY_PROTOCOL: &str = "2025-11-25";

/// Every legacy revision `initialize` may answer with, newest first.
///
/// One wire shape serves all four. The older revisions lack only things this
/// server adds and an older client ignores: tool `title` and
/// `structuredContent` (2025-06-18) and tool `annotations` (2025-03-26). The
/// one thing 2025-03-26 requires that later revisions dropped, receiving
/// JSON-RPC batches, is handled in [`dispatch`]. `2026-07-28` is not here: it
/// is a different era, not an older legacy revision.
const LEGACY_PROTOCOLS: [&str; 4] = [LEGACY_PROTOCOL, "2025-06-18", "2025-03-26", "2024-11-05"];

/// The revision to answer `initialize` with.
///
/// MCP asks a server to answer with the client's own revision when it speaks
/// it, and with another it speaks, normally its newest, otherwise. Always
/// answering the newest turned away strict clients on an older revision.
fn negotiate_protocol(params: &Value) -> &'static str {
    params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .and_then(|requested| {
            LEGACY_PROTOCOLS
                .into_iter()
                .find(|supported| *supported == requested)
        })
        .unwrap_or(LEGACY_PROTOCOL)
}

/// The modern MCP revision: no session, and every request carries its
/// protocol version and client capabilities in `params._meta`.
const MODERN_PROTOCOL: &str = "2026-07-28";

/// Every revision this server speaks, newest first, as `server/discover` and
/// the unsupported-version error list them. A dual-era client picks the
/// modern entry and ignores the legacy one.
const SUPPORTED_PROTOCOLS: [&str; 2] = [MODERN_PROTOCOL, LEGACY_PROTOCOL];

/// The per-request `_meta` keys of the modern revision.
const PROTOCOL_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const CLIENT_INFO_KEY: &str = "io.modelcontextprotocol/clientInfo";

/// `UnsupportedProtocolVersionError` in the modern revision.
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// How long a modern client may treat the tool catalog as fresh.
///
/// The catalog is compiled into the binary and is the same for every caller
/// and every store state, so it changes only when the binary does, and a
/// client relaunches the server for that.
const CATALOG_TTL_MS: u64 = 3_600_000;

/// Shown once when a person runs `foremerge mcp` in a terminal.
///
/// Coding agents launch this command with a pipe on stdin, so they never see
/// this. It goes to stderr because stdout carries the protocol.
const INTERACTIVE_NOTICE: &str = "\
foremerge mcp is a machine interface. It speaks JSON-RPC over stdin and stdout and is
meant to be launched by a coding agent, not typed at directly. It is now waiting for a
message on stdin, which is normal.

To wire it into Claude Code, Codex, or Cursor instead:

    foremerge setup all

To read coordination state yourself, use the ordinary CLI:

    foremerge status
    foremerge agent list
    foremerge --help

Press Ctrl-C to exit.
";

/// What a server with a working store tells the agent, in the `initialize`
/// and the `server/discover` result alike.
const INSTRUCTIONS: &str = "Call begin_work before creating or editing any file meant for the repository, with every file and symbol you will change or use. If it says started, write code; if not, read what others lists, record_assessment for each, then start_work. When the work is committed, call finish_work and do what its next says. Finished work stays open until it is merged: never discard it. Claims are advisory. Resolve HIGH conflicts with the other agent. After a merge, record_commit. After a context summary or a resumed session, read back your work before editing: query_work with your agent_id and open, get_intent for each, and read_updates.";

/// Why the MCP server is running without its coordination store.
///
/// Exiting when the store cannot be opened is reported by clients only as a
/// closed connection: the tools never appear, nothing reaches the agent, and
/// the agent carries on uncoordinated without saying so. A ledger migrated by
/// a newer build went unnoticed that way for days. So the server stays up,
/// completes the handshake, and puts this in front of the agent instead, in
/// the instructions `initialize` and `server/discover` return and in the
/// result of every tool call.
#[derive(Debug, Clone)]
pub struct StoreUnavailable {
    code: String,
    message: String,
    /// The ledger that could not be opened, or `None` when no repository was
    /// resolved and so there is no ledger to name.
    database: Option<String>,
    remedy: String,
    /// Whether the server answering with this tries the store again, which
    /// [`run_stdio_recovering`] does and [`run_stdio_unavailable`] does not.
    /// It changes what the instructions and the remedy promise.
    recovers: bool,
    /// Set when the store failed to open for a reason that is, or may be,
    /// Foremerge's own defect rather than the operator's to fix. Boxed, so the
    /// error every open returns stays small.
    defect_report: Option<Box<DefectReport>>,
}

impl StoreUnavailable {
    /// `code` is the open error's typed prefix, such as `UNSUPPORTED_SCHEMA`,
    /// and `message` its full text.
    pub fn new(code: impl Into<String>, message: impl Into<String>, database: &Path) -> Self {
        let code = code.into();
        let remedy = remedy(&code, false);
        Self {
            code,
            message: message.into(),
            database: Some(database.display().to_string()),
            remedy,
            recovers: false,
            defect_report: None,
        }
    }

    /// Attach a defect report when `error`, the reason the store could not be
    /// opened, is Foremerge's own failure. Operator states such as
    /// `MIGRATION_REQUIRED` and a locked or unreadable ledger get none.
    pub fn with_defect_report(mut self, error: &anyhow::Error) -> Self {
        self.defect_report =
            DefectReport::for_error(ReportSurface::CliCommand, "mcp", error).map(Box::new);
        // A confirmed defect has one code on every surface.
        if self
            .defect_report
            .as_ref()
            .is_some_and(|report| report.confirmed())
        {
            self.code = INTERNAL_ERROR.to_string();
            self.remedy = remedy(&self.code, self.recovers);
        }
        self
    }

    /// No repository was resolved, so there is no ledger to open: `code` is
    /// [`NOT_A_REPOSITORY`], [`GIT_UNAVAILABLE`] or [`REPOSITORY_UNREADABLE`].
    /// Directory and registry checkers start servers outside any repository
    /// to read the handshake and the tool catalog, and so do clients launched
    /// from a home directory; exiting would show them nothing but a closed
    /// connection.
    pub fn without_repository(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            database: None,
            remedy: remedy(code, false),
            recovers: false,
            defect_report: None,
        }
    }

    /// The error's typed prefix, such as `NOT_INITIALIZED`, or `ERROR`.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// The full reason, as the server writes it to its stderr log.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The same reason, served by a server that tries the store again.
    fn recovering(mut self) -> Self {
        self.recovers = true;
        self.remedy = remedy(&self.code, true);
        self
    }

    /// What a request is told while an attempt to open the store has been
    /// running for `waited` and has not finished. Nothing has failed yet, so
    /// repeating the last failure would be stale: the ledger may well exist
    /// now. An open that outlasts the wait is almost always queued behind
    /// another process's write lock, so that is what it says.
    fn still_opening(&self, waited: Duration) -> Self {
        let seconds = waited.as_secs().max(1);
        let unit = if seconds == 1 { "second" } else { "seconds" };
        let message = format!(
            "an attempt to open the coordination ledger has been waiting for {seconds} {unit}, usually because another process holds its write lock; the server keeps that attempt running and serves every call normally once it opens"
        );
        Self {
            code: "ERROR".to_string(),
            message,
            database: self.database.clone(),
            remedy: remedy("ERROR", true),
            recovers: true,
            defect_report: None,
        }
    }

    fn instructions(&self) -> String {
        let reason = self.message.trim_end().trim_end_matches('.');
        // A server that tries again must not tell the agent the error is
        // permanent: the agent would stop calling, and never see the fix.
        let (tools, recovery) = if self.recovers {
            (
                "Foremerge tools return this error until it does",
                format!(" {RECOVERY_NOTICE}"),
            )
        } else {
            ("every Foremerge tool returns this error", String::new())
        };
        let instructions = match &self.database {
            Some(database) => format!(
                "Foremerge unavailable: {reason}. The server is running, but it could not open the coordination ledger at {database}, so {tools} and this session is not coordinated with other agents.{recovery} {UNAVAILABLE_GUIDANCE} For the user: {}",
                self.remedy
            ),
            None => format!(
                "Foremerge unavailable: {reason}. The server is running, but it could not resolve a Git repository where it was started, so there is no coordination ledger, {tools}, and this session is not coordinated with other agents.{recovery} {UNAVAILABLE_GUIDANCE} For the user: {}",
                self.remedy
            ),
        };
        match &self.defect_report {
            Some(report) => format!("{instructions} {}", report.text()),
            None => instructions,
        }
    }

    /// Answer a tool call with the reason instead of a result. An unknown tool
    /// is still a protocol error, exactly as when the store is available.
    fn tool_call(&self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "tools/call requires a name".to_string()))?;
        if !tool_catalog().iter().any(|tool| tool["name"] == name) {
            return Err((-32602, format!("unknown tool: {name}")));
        }
        let mut body = json!({
            "error": format!("Foremerge unavailable: {}", self.message),
            "code": self.code,
            "message": self.message,
            "database": self.database,
            "guidance": UNAVAILABLE_GUIDANCE,
            "remedy": self.remedy,
        });
        if let Some(report) = &self.defect_report {
            body["defect_report"] = report.to_json();
        }
        Ok(tool_result(body, true))
    }
}

/// What an agent does on meeting an unavailable store. Tool results carry it
/// as well as the instructions, because not every client shows the agent the
/// instructions, and the remedy is addressed to whoever configures the client.
/// The code an unavailable server reports when it was started outside a
/// repository.
pub const NOT_A_REPOSITORY: &str = "NOT_A_REPOSITORY";

/// The code an unavailable server reports when it could not run Git at all.
pub const GIT_UNAVAILABLE: &str = "GIT_UNAVAILABLE";

/// The code an unavailable server reports when a repository is there but Git
/// refused to open it.
pub const REPOSITORY_UNREADABLE: &str = "REPOSITORY_UNREADABLE";

const UNAVAILABLE_GUIDANCE: &str = "Tell the user and leave the fix to them: do not delete, move, or edit the ledger, and do not change the MCP client configuration.";

/// What an unavailable server that tries the store again tells the agent, in
/// the instructions, on top of the reason and the remedy.
const RECOVERY_NOTICE: &str = "The server tries again when a Foremerge tool is called, at most once a second, so once the cause is fixed the next call is served normally, without a restart.";

/// What the operator does about a store the server could not open.
///
/// `recovers` says whether this server tries the store again on later calls.
/// When it does, a fix that leaves the server's own launch alone, such as
/// `init`, `ledger migrate` or a lock clearing, needs no restart. A fix that
/// changes where or how the client launches it still does.
fn remedy(code: &str, recovers: bool) -> String {
    const RELAUNCH: &str = "then restart the client session so it relaunches `foremerge mcp`";
    // What follows the operator's fix, completing the sentence that names it.
    let then = if recovers {
        "; the server tries again on the next Foremerge tool call, so the session needs no restart"
            .to_string()
    } else {
        format!(", {RELAUNCH}")
    };
    if code == NOT_A_REPOSITORY {
        // Nothing is broken: the client started the server somewhere that is
        // not a repository. Which repository to coordinate is the operator's
        // choice, so the server names both ways to make it.
        format!(
            "Start the client from inside the repository you want coordinated, or register the server as `foremerge --cwd /absolute/path/to/repository mcp`, {RELAUNCH}. Nothing else is wrong."
        )
    } else if code == GIT_UNAVAILABLE {
        if recovers {
            // A running process keeps the PATH it was started with, so only
            // Git installed into a directory already on it is found again.
            "Install Git, or make it available on the PATH of the client that starts Foremerge. The server looks for Git again on the next Foremerge tool call, but with the PATH it was started with: if the client's PATH had to change, restart the client session so it relaunches `foremerge mcp`.".to_string()
        } else {
            format!(
                "Install Git, or make it available on the PATH of the client that starts Foremerge, {RELAUNCH}."
            )
        }
    } else if code == REPOSITORY_UNREADABLE {
        // Git's own error, carried in the message, names the cause: commonly
        // `safe.directory` ownership protection, a gitfile pointing nowhere,
        // or metadata the client's user cannot read.
        format!(
            "Run `git status` in that directory as the user the client runs as, fix what Git reports there{then}."
        )
    } else if code == "NOT_INITIALIZED" {
        // Initializing a repository is the operator's decision, so the server
        // says what to run rather than running it. A client starting is not
        // permission to opt a repository into coordination, and neither is a
        // later retry: it only opens a ledger `init` has already created.
        format!(
            "Run `foremerge init` in this repository if you want its agents coordinated{then}. Until then Foremerge is inactive here, which is a valid state: nothing else is wrong."
        )
    } else if code == "MIGRATION_REQUIRED" {
        // Migrating is one way, so it is the operator's step, never the
        // server's: an older client still using the ledger would be locked out.
        // A retry opens the ledger only once the operator has migrated it.
        let close = if recovers {
            "close the sessions still running an older one"
        } else {
            "close their sessions"
        };
        format!(
            "This server is Foremerge {} and the ledger is at an older schema. Upgrade every client in this repository to this version and {close}. Then, in the repository, run `foremerge ledger migrate` to see what it will do and `foremerge ledger migrate --yes` to do it (it backs the ledger up first){then}.",
            crate::db::build_label()
        )
    } else if code == "UNSUPPORTED_SCHEMA" {
        // Name the binary: the client may launch a different one than the
        // `foremerge` on the operator's PATH, and the version alone cannot
        // tell a development build from the release it will become.
        let binary = std::env::current_exe().map_or_else(
            |_| "foremerge".to_string(),
            |path| path.display().to_string(),
        );
        // A new binary needs a new process, so upgrading always means a
        // restart. Setting the ledger aside does not.
        let reset = if recovers {
            ", and the server tries the resulting ledger on the next Foremerge tool call, with no restart"
        } else {
            ""
        };
        format!(
            "This server is {binary} (version {}). Upgrade the binary this client launches to a Foremerge release that supports the ledger's schema, and run `foremerge setup` with it, {RELAUNCH}. If no release supports that schema yet, a development build has migrated this ledger: `foremerge ledger reset` sets it aside and starts a fresh one or restores a backup{reset}.",
            env!("CARGO_PKG_VERSION")
        )
    } else {
        let transient = if recovers {
            "nothing needs doing: the server opens the ledger once the lock clears"
        } else {
            "the restart alone is enough"
        };
        format!(
            "Run `foremerge doctor` in the repository to diagnose the ledger and fix the cause{then}. If the cause was transient, such as another process holding the database lock, {transient}."
        )
    }
}

/// The code a defect report names. An error that carries no typed code is
/// reported under it, the name the JSON API already gives such an error.
pub(crate) const INTERNAL_ERROR: &str = "INTERNAL_ERROR";

/// Where a defect report opens a new issue.
const ISSUE_TRACKER: &str = "https://github.com/naw103/foremerge/issues/new";

/// What a defect report tells whoever meets a confirmed failure of
/// Foremerge, agent or person.
pub(crate) const DEFECT_REPORT_HINT: &str = "This is a defect in Foremerge, not a refusal: tell the user and offer them this prefilled issue link, which holds only the version, error code, command, OS and architecture; do not file it yourself.";

/// What a report tells them about an error nothing anticipated, which may be
/// Foremerge's or may come from input or a machine state no code names yet.
pub(crate) const POSSIBLE_DEFECT_HINT: &str = "Foremerge did not expect this error. If the input and the machine look right, it may be a defect in Foremerge: tell the user and offer them this prefilled issue link, which holds only the version, command, OS and architecture; do not file it yourself.";

/// Where a defect was met, which the report names beside the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReportSurface {
    McpTool,
    CliCommand,
}

/// How to report a failure that is Foremerge's own, rather than a refusal or
/// a problem with the machine it runs on.
///
/// Agents met such failures, worked around them or stopped, and the defect
/// never reached the issue tracker. The report is a link, never a request:
/// nothing leaves the machine unless a person opens it and submits the issue,
/// and the link holds only the version, the code, the tool or command, and the
/// OS and architecture. The error message stays out of it, because messages
/// carry paths, ids, scope keys and summaries from the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DefectReport {
    url: String,
    /// True for a confirmed failure of Foremerge, reported as
    /// [`INTERNAL_ERROR`]. False for an error nothing anticipated, which may
    /// be Foremerge's: the hint says so instead of asserting a defect.
    confirmed: bool,
}

impl DefectReport {
    /// A report for `error`, or `None` when the error is not Foremerge's own
    /// failure. `command` is the MCP tool or CLI subcommand that failed.
    pub(crate) fn for_error(
        surface: ReportSurface,
        command: &str,
        error: &anyhow::Error,
    ) -> Option<Self> {
        fault(error).map(|fault| Self::new(surface, command, fault == Fault::Confirmed))
    }

    fn new(surface: ReportSurface, command: &str, confirmed: bool) -> Self {
        let version = crate::db::build_label();
        // Callers pass a tool or subcommand name, never input. Anything else is
        // replaced whole rather than cleaned, so no part of it reaches the link.
        let named = !command.is_empty()
            && command.len() <= 64
            && command.chars().all(|character| {
                character.is_ascii_lowercase()
                    || character.is_ascii_digit()
                    || matches!(character, '_' | '-' | ' ')
            });
        let command = if named { command } else { "unknown" };
        let label = match surface {
            ReportSurface::McpTool => "MCP tool",
            ReportSurface::CliCommand => "CLI command",
        };
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        let (title, failed, code) = if confirmed {
            (
                format!("{INTERNAL_ERROR} in {command} (Foremerge {version})"),
                "Foremerge failed with an internal error.",
                INTERNAL_ERROR,
            )
        } else {
            (
                format!("Unexpected error in {command} (Foremerge {version})"),
                "Foremerge failed with an error it did not expect. It may be a defect.",
                "none",
            )
        };
        let body = format!(
            "{failed}\n\n\
             - Version: {version}\n\
             - Error code: {code}\n\
             - {label}: {command}\n\
             - OS and architecture: {os} {arch}\n\n\
             What were you doing when it happened? This issue is public, so leave out \
             paths, repository names and anything from your coordination ledger.\n"
        );
        Self {
            url: format!(
                "{ISSUE_TRACKER}?title={}&body={}",
                percent_encode(&title),
                percent_encode(&body)
            ),
            confirmed,
        }
    }

    /// Whether the failure is confirmed as Foremerge's own.
    pub(crate) fn confirmed(&self) -> bool {
        self.confirmed
    }

    fn hint(&self) -> &'static str {
        if self.confirmed {
            DEFECT_REPORT_HINT
        } else {
            POSSIBLE_DEFECT_HINT
        }
    }

    /// The report as a JSON field value: the hint, the link and whether the
    /// defect is confirmed.
    pub(crate) fn to_json(&self) -> Value {
        json!({ "hint": self.hint(), "url": self.url, "confirmed": self.confirmed })
    }

    /// The report as one line of prose for a log or the MCP instructions.
    pub(crate) fn text(&self) -> String {
        format!("{} {}", self.hint(), self.url)
    }
}

/// How sure Foremerge is that a failure is its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// An [`INTERNAL_ERROR`], or a statement SQLite refused for a reason that
    /// is not the database file or the machine.
    Confirmed,
    /// An error no code anticipated and no recognized cause explains. It may
    /// be Foremerge's, or input or a machine state nothing names yet.
    Possible,
}

/// Whether `error` is Foremerge's own failure, and how sure that is.
///
/// Every refusal and operator state carries a typed code, such as
/// `INVALID_INPUT` or `MIGRATION_REQUIRED`, and none of them is a defect; only
/// [`INTERNAL_ERROR`] is. A code counts at any layer of the chain, so context
/// added around a refusal does not turn it into a defect. A failure whose
/// cause is the machine (a file or a program that could not be used, a
/// locked, read-only, full or damaged database, an unreachable daemon) or input
/// that did not parse is none either. The first layer recognized decides. What
/// is left is possible, never confirmed: nothing anticipated it, which does not
/// prove whose it is.
fn fault(error: &anyhow::Error) -> Option<Fault> {
    for cause in error.chain() {
        if let Some(code) = typed_code(&cause.to_string()) {
            return (code == INTERNAL_ERROR).then_some(Fault::Confirmed);
        }
        if let Some(sqlite) = cause.downcast_ref::<rusqlite::Error>() {
            return (!sqlite_environment(sqlite)).then_some(Fault::Confirmed);
        }
        if cause.is::<std::io::Error>()
            || cause.is::<serde_json::Error>()
            || cause.is::<reqwest::Error>()
        {
            return None;
        }
    }
    Some(Fault::Possible)
}

/// The typed code an error message starts with, as the CLI and the JSON API
/// read it: the text before the first colon, when it is all capitals and
/// underscores.
fn typed_code(message: &str) -> Option<&str> {
    message
        .split_once(':')
        .map(|(prefix, _)| prefix)
        .filter(|prefix| {
            !prefix.is_empty()
                && prefix
                    .chars()
                    .all(|character| character.is_ascii_uppercase() || character == '_')
        })
}

/// SQLite failures that describe the database file or the machine rather than
/// a statement Foremerge got wrong: the operator's to fix, not a defect.
fn sqlite_environment(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode;
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _) if matches!(
            failure.code,
            ErrorCode::PermissionDenied
                | ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::OutOfMemory
                | ErrorCode::ReadOnly
                | ErrorCode::OperationInterrupted
                | ErrorCode::SystemIoFailure
                | ErrorCode::DatabaseCorrupt
                | ErrorCode::DiskFull
                | ErrorCode::CannotOpen
                | ErrorCode::FileLockingProtocolFailed
                | ErrorCode::NoLargeFileSupport
                | ErrorCode::NotADatabase
        )
    )
}

/// Percent-encode everything but RFC 3986's unreserved characters, so the
/// text survives as one query parameter value.
fn percent_encode(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    encoded
}

/// A failed tool call's result: the error, and for a failure that is or may
/// be Foremerge's own a defect report, with [`INTERNAL_ERROR`] as the code
/// when it is confirmed.
fn tool_error(tool: &str, error: &anyhow::Error) -> Value {
    let mut body = json!({ "error": format!("{error:#}") });
    if let Some(report) = DefectReport::for_error(ReportSurface::McpTool, tool, error) {
        if report.confirmed() {
            body["code"] = json!(INTERNAL_ERROR);
        }
        body["defect_report"] = report.to_json();
    }
    body
}

/// The state one request is answered from.
#[derive(Clone, Copy)]
enum Backend<'a> {
    Ready(&'a Foremerge),
    /// A working store served to one client session over stdio, which also
    /// remembers how far it has told each agent about updates.
    Session(&'a Session),
    Unavailable(&'a StoreUnavailable),
}

/// Opens the store again, exactly as the server tried to at startup.
type Reopen = Arc<dyn Fn() -> Result<Foremerge, StoreUnavailable> + Send + Sync>;

/// How often an unavailable server tries the store, and how long a request
/// waits for one try.
#[derive(Clone, Copy, Debug)]
struct Pacing {
    /// The least time from the end of one attempt to the start of the next.
    interval: Duration,
    /// The longest a request waits for the attempt it started.
    wait: Duration,
}

/// One attempt a second at most, and never more than two seconds of waiting
/// for one.
///
/// An attempt resolves the repository with a few short `git` processes and,
/// when a ledger exists, opens it, which holds the ledger's write lock for the
/// length of a schema check. A failure that never clears, a repository that
/// never runs `foremerge init` above all, therefore costs at most one attempt
/// a second however fast an agent calls, and nothing while the server is
/// idle, because only requests start attempts. A second is still shorter than
/// any fix takes an operator, so the agent's first call after the fix is
/// served.
///
/// A healthy open takes tens of milliseconds, so two seconds is ample for it,
/// yet it is a fifth of the ten-second busy timeout an attempt queued behind
/// another process's write lock can run to. Such an attempt keeps running on
/// its blocking thread after its request gives up, only the request that
/// started an attempt waits for it, and no attempt starts while one runs. A
/// lock held for minutes therefore costs one two-second wait per attempt, not
/// one per call.
const PACING: Pacing = Pacing {
    interval: Duration::from_secs(1),
    wait: Duration::from_secs(2),
};

/// An attempt to open the store, running on a blocking thread. It yields when
/// it finished, so a result collected late is not mistaken for a fresh one.
struct Attempt {
    started: Instant,
    handle: tokio::task::JoinHandle<(Instant, Result<Foremerge, StoreUnavailable>)>,
}

/// An unavailable server's way back to ready.
struct Recovery {
    /// The newest failure: the startup one until an attempt fails.
    failure: StoreUnavailable,
    /// Shown instead of `failure` while an attempt outlasts the wait.
    opening: Option<StoreUnavailable>,
    /// `None` for a server that never tries again.
    reopen: Option<Reopen>,
    attempt: Option<Attempt>,
    /// When the last attempt finished, or the server started.
    finished_at: Instant,
    pacing: Pacing,
}

impl Recovery {
    fn never(failure: StoreUnavailable) -> Self {
        Self {
            failure,
            opening: None,
            reopen: None,
            attempt: None,
            finished_at: Instant::now(),
            pacing: PACING,
        }
    }

    fn new(failure: StoreUnavailable, reopen: Reopen, pacing: Pacing) -> Self {
        Self {
            failure: failure.recovering(),
            opening: None,
            reopen: Some(reopen),
            attempt: None,
            // The caller has just tried and failed, so the first retry waits
            // out the interval like any other.
            finished_at: Instant::now(),
            pacing,
        }
    }

    /// What a request is told while the store stays unavailable.
    fn reason(&self) -> &StoreUnavailable {
        self.opening.as_ref().unwrap_or(&self.failure)
    }

    /// Try the store when the pacing allows, and return it once it opens.
    async fn try_open(&mut self) -> Option<Foremerge> {
        let reopen = Arc::clone(self.reopen.as_ref()?);
        if let Some(attempt) = self.attempt.take() {
            if !attempt.handle.is_finished() {
                // An earlier request already waited for this attempt. Waiting
                // again would make every call as slow as the wait while a lock
                // is held, and starting another would queue two behind it.
                self.opening = Some(self.failure.still_opening(attempt.started.elapsed()));
                self.attempt = Some(attempt);
                return None;
            }
            if let Some(service) = self.settle(attempt.handle.await) {
                return Some(service);
            }
        }
        if self.finished_at.elapsed() < self.pacing.interval {
            return None;
        }
        let started = Instant::now();
        let mut handle = tokio::task::spawn_blocking(move || {
            let outcome = reopen();
            (Instant::now(), outcome)
        });
        match tokio::time::timeout(self.pacing.wait, &mut handle).await {
            Ok(joined) => self.settle(joined),
            Err(_) => {
                self.opening = Some(self.failure.still_opening(started.elapsed()));
                self.attempt = Some(Attempt { started, handle });
                None
            }
        }
    }

    /// Record how an attempt ended. A failure replaces the reason every later
    /// request is given, and reaches the server's log when it changed.
    fn settle(
        &mut self,
        joined: Result<(Instant, Result<Foremerge, StoreUnavailable>), tokio::task::JoinError>,
    ) -> Option<Foremerge> {
        self.opening = None;
        let (finished_at, outcome) = joined.unwrap_or_else(|error| {
            // An attempt that panicked is Foremerge's own failure.
            let panicked = error.is_panic();
            let stopped = StoreUnavailable {
                code: if panicked { INTERNAL_ERROR } else { "ERROR" }.to_string(),
                message: format!("the attempt to open the coordination ledger stopped: {error}"),
                database: self.failure.database.clone(),
                remedy: String::new(),
                recovers: false,
                defect_report: panicked
                    .then(|| Box::new(DefectReport::new(ReportSurface::CliCommand, "mcp", true))),
            };
            (Instant::now(), Err(stopped))
        });
        self.finished_at = finished_at;
        match outcome {
            Ok(service) => Some(service),
            Err(failure) => {
                let failure = failure.recovering();
                if failure.code != self.failure.code || failure.message != self.failure.message {
                    log(format_args!("error: {}", failure.message));
                }
                self.failure = failure;
                None
            }
        }
    }
}

/// One stdio server process serves one client session, so what it has
/// already told each agent can live in the process.
struct Session {
    service: Foremerge,
    /// The next_cursor of the last updates shown to each agent, by agent id.
    told: Mutex<HashMap<String, String>>,
}

impl Session {
    fn new(service: Foremerge) -> Self {
        Self {
            service,
            told: Mutex::new(HashMap::new()),
        }
    }
}

/// Write one line to the server's log, its stderr, which clients keep beside
/// the session. `eprintln!` panics when the write fails, and a client that
/// closed the pipe mid-session must cost the line, not the server.
fn log(line: std::fmt::Arguments<'_>) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// What the server answers from, owned by the loop that reads stdin.
///
/// It only ever moves from unavailable to ready. A ready server never reopens:
/// a ledger replaced or migrated under it is refused by every call with
/// `LEDGER_REPLACED` or `UNSUPPORTED_SCHEMA`, because reopening would quietly
/// move the session onto a different ledger.
enum State {
    Ready(Session),
    Unavailable(Box<Recovery>),
}

impl State {
    /// Before answering `message`, give an unavailable store another try if
    /// the answer depends on it, and become ready if it opens.
    async fn prepare(&mut self, message: &Value) {
        let Self::Unavailable(recovery) = self else {
            return;
        };
        if !reads_store(message) {
            return;
        }
        let Some(service) = recovery.try_open().await else {
            return;
        };
        log(format_args!(
            "foremerge mcp: opened the coordination ledger at {}; serving every call normally",
            service.store().path().display()
        ));
        *self = Self::Ready(Session::new(service));
    }

    fn backend(&self) -> Backend<'_> {
        match self {
            Self::Ready(session) => Backend::Session(session),
            Self::Unavailable(recovery) => Backend::Unavailable(recovery.reason()),
        }
    }
}

/// Whether answering `message` depends on the store: a tool call, or the
/// instructions `initialize` and `server/discover` carry. Only these make an
/// unavailable server try the store again. The catalog, `ping` and
/// notifications read the same either way.
fn reads_store(message: &Value) -> bool {
    let reads = |entry: &Value| {
        entry.get("id").is_some()
            && matches!(
                entry.get("method").and_then(Value::as_str),
                Some("tools/call" | "initialize" | "server/discover")
            )
    };
    match message {
        Value::Array(batch) => batch.iter().any(reads),
        message => reads(message),
    }
}

pub async fn run_stdio(service: Foremerge) -> anyhow::Result<()> {
    serve_stdio(State::Ready(Session::new(service))).await
}

/// Serve MCP without a store, so the client can still tell the agent why.
///
/// This server never tries the store again: every tool call returns the same
/// reason until the client relaunches it. `foremerge mcp` serves with
/// [`run_stdio_recovering`] instead.
pub async fn run_stdio_unavailable(unavailable: StoreUnavailable) -> anyhow::Result<()> {
    serve_stdio(State::Unavailable(Box::new(Recovery::never(unavailable)))).await
}

/// Serve MCP without a store, and keep trying to open it.
///
/// A lock held past the busy timeout at startup, or an operator's fix such as
/// `foremerge init` or `foremerge ledger migrate --yes`, used to need the
/// client to relaunch the server. Now, while the store is unavailable, a
/// request whose answer depends on it calls `reopen`, which must repeat what
/// the caller tried at startup, and the first success makes the server ready
/// for that request and every later one, exactly as if it had started ready.
/// A failure is answered with its own reason rather than the startup one.
/// Attempts start at most once a second, only one runs at a time, and a
/// request waits at most two seconds for the one it started.
///
/// `reopen` runs again and again, so it must leave nothing behind when it
/// fails: it must not create a ledger the operator has not initialized, nor
/// migrate one.
pub async fn run_stdio_recovering<F>(unavailable: StoreUnavailable, reopen: F) -> anyhow::Result<()>
where
    F: Fn() -> Result<Foremerge, StoreUnavailable> + Send + Sync + 'static,
{
    let recovery = Recovery::new(unavailable, Arc::new(reopen), PACING);
    serve_stdio(State::Unavailable(Box::new(recovery))).await
}

async fn serve_stdio(mut state: State) -> anyhow::Result<()> {
    let stdin = tokio::io::stdin();
    // A terminal on stdin means a person is here, not a client. Real clients
    // get byte-identical behaviour because their stdin is a pipe.
    let interactive = std::io::stdin().is_terminal();
    if interactive {
        eprint!("{INTERACTIVE_NOTICE}");
    }
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(message) => {
                state.prepare(&message).await;
                dispatch(state.backend(), message).await
            }
            Err(error) => {
                if interactive {
                    eprintln!("\n{}", interactive_parse_hint(line.trim()));
                }
                Some(jsonrpc_error(
                    Value::Null,
                    -32700,
                    &format!("parse error: {error}"),
                ))
            }
        };
        if let Some(response) = response {
            let mut encoded = serde_json::to_vec(&response)?;
            encoded.push(b'\n');
            stdout.write_all(&encoded).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

/// Explains a parse failure to a person typing at the terminal.
///
/// Typing a bare tool name is the likely mistake, because tool names are what
/// the agent-facing documentation shows, so that case gets the exact line to
/// paste. The catalog is consulted rather than a hand-written list so the hint
/// cannot drift as tools are added.
fn interactive_parse_hint(input: &str) -> String {
    let Some(tool) = tool_catalog()
        .into_iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(input))
    else {
        return format!(
            "This interface reads one JSON-RPC message per line, so \"{input}\" was not understood.\n\
             If you meant to use Foremerge yourself, run `foremerge --help` instead."
        );
    };

    // Most tools take arguments, so an empty-argument call would be rejected.
    // Only offer a line to paste when that line actually works, which means
    // the tool accepts no input at all. An empty `required` list is not enough:
    // `check_conflicts` declares none yet still demands an intent at runtime.
    let schema = tool.get("inputSchema");
    let required: Vec<&str> = schema
        .and_then(|schema| schema.get("required"))
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let takes_no_input = schema
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.is_empty());

    if takes_no_input {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": input, "arguments": {} }
        });
        return format!(
            "\"{input}\" is a real tool, but this interface reads JSON-RPC rather than bare\n\
             tool names. The equivalent line to paste is:\n\n    {call}\n\n\
             Reading the same state with `foremerge status` in another terminal is easier."
        );
    }

    let schema_request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {}
    });
    let needs = if required.is_empty() {
        "this one takes arguments".to_string()
    } else {
        format!("this one needs arguments: {}", required.join(", "))
    };
    format!(
        "\"{input}\" is a real tool, but this interface reads JSON-RPC rather than bare\n\
         tool names, and {needs}.\n\n\
         To see its full schema, paste:\n\n    {schema_request}\n\n\
         Driving the lifecycle by hand is rarely what you want. `foremerge --help` exposes\n\
         the same operations as ordinary commands."
    )
}

pub async fn handle_message(service: &Foremerge, message: Value) -> Option<Value> {
    dispatch(Backend::Ready(service), message).await
}

/// Answer one line from the client: a single message, or a JSON-RPC batch.
///
/// Only revision 2025-03-26 has batches, and it requires a server to receive
/// them, so answering that revision means accepting them. They are accepted
/// whatever revision was negotiated: a later client never sends one, and
/// refusing one gains nothing. `initialize` may not travel in a batch, so it is
/// refused there. Entries are answered in order, and a batch holding only
/// notifications gets no reply at all, as JSON-RPC 2.0 requires.
///
/// Every message, alone or in a batch, is checked against JSON-RPC 2.0's
/// request object before it is served, so an invalid one is answered with
/// `-32600` rather than mistaken for a notification and dropped.
async fn dispatch(backend: Backend<'_>, message: Value) -> Option<Value> {
    let Value::Array(batch) = message else {
        if let Some(invalid) = invalid_request(&message) {
            return Some(invalid);
        }
        return respond(backend, message).await;
    };
    if batch.is_empty() {
        return Some(jsonrpc_error(
            Value::Null,
            -32600,
            "invalid request: empty batch",
        ));
    }
    let mut responses = Vec::new();
    for entry in batch {
        let response = if let Some(invalid) = invalid_request(&entry) {
            Some(invalid)
        } else if entry.get("method").and_then(Value::as_str) == Some("initialize") {
            entry.get("id").cloned().map(|id| {
                jsonrpc_error(
                    id,
                    -32600,
                    "invalid request: initialize must not be part of a batch",
                )
            })
        } else {
            respond(backend, entry).await
        };
        responses.extend(response);
    }
    (!responses.is_empty()).then_some(Value::Array(responses))
}

/// The `-32600` answer for a message that is not a JSON-RPC 2.0 request or
/// notification, or `None` when it is one.
///
/// A request needs `"jsonrpc": "2.0"` and a string `method`; `params`, when
/// present, must be an object or an array; and `id`, when present, must be a
/// string, a number or null. A message without an `id` is a notification only
/// if it is otherwise valid, so this runs before anything treats a missing
/// `id` as a reason to stay silent. The answer carries the message's `id` when
/// that `id` is well formed, and null otherwise.
fn invalid_request(message: &Value) -> Option<Value> {
    let invalid = |id: Value, reason: &str| {
        Some(jsonrpc_error(
            id,
            -32600,
            &format!("invalid request: {reason}"),
        ))
    };
    let Some(object) = message.as_object() else {
        return invalid(Value::Null, "a message must be a JSON object");
    };
    let id = match object.get("id") {
        None => Value::Null,
        Some(id @ (Value::String(_) | Value::Number(_) | Value::Null)) => id.clone(),
        Some(_) => return invalid(Value::Null, "id must be a string, a number or null"),
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return invalid(id, "jsonrpc must be \"2.0\"");
    }
    if !object.get("method").is_some_and(Value::is_string) {
        return invalid(id, "method must be a string");
    }
    if object
        .get("params")
        .is_some_and(|params| !params.is_object() && !params.is_array())
    {
        return invalid(id, "params must be an object or an array");
    }
    None
}

/// Which MCP revision one request is served under.
///
/// Decided per request, never per process: the modern revision is stateless,
/// and a legacy session must keep working beside it. The modern revision
/// allows one server to serve both eras on the same stdio process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Era {
    /// `initialize`, then requests without a protocol version in `_meta`.
    Legacy,
    /// Requests whose `_meta` names `2026-07-28`.
    Modern,
}

/// Why a request was refused before either era could serve it.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// The per-request `_meta` is incomplete or mistyped. The modern revision
    /// requires `-32602` for this.
    Malformed(String),
    /// `_meta` names a revision this server does not speak.
    Unsupported(String),
}

impl Refusal {
    fn response(self, id: Value) -> Value {
        match self {
            Self::Malformed(message) => jsonrpc_error(id, -32602, &message),
            Self::Unsupported(requested) => jsonrpc_error_with_data(
                id,
                UNSUPPORTED_PROTOCOL_VERSION,
                "Unsupported protocol version",
                json!({ "supported": SUPPORTED_PROTOCOLS, "requested": requested }),
            ),
        }
    }
}

/// Tell the era of one request from its `params._meta`.
///
/// The protocol version key is the claim, as in the official SDK: present
/// means the client chose a revision for this request, absent means a legacy
/// request. `initialize` stays the legacy handshake unless it carries a
/// complete modern envelope, so a legacy client that happens to send `_meta`
/// is never refused its handshake. `server/discover` exists only in the
/// modern revision, so without the claim it is a malformed modern request
/// rather than an unknown method.
fn era(method: &str, params: &Value) -> Result<Era, Refusal> {
    let meta = params
        .get("_meta")
        .filter(|meta| meta.is_object())
        .unwrap_or(&Value::Null);
    let Some(claim) = meta.get(PROTOCOL_VERSION_KEY) else {
        if method == "server/discover" {
            return Err(Refusal::Malformed(format!(
                "server/discover belongs to MCP {MODERN_PROTOCOL} and requires params._meta with {PROTOCOL_VERSION_KEY} and {CLIENT_CAPABILITIES_KEY}"
            )));
        }
        return Ok(Era::Legacy);
    };
    let checked = match claim.as_str() {
        None => Err(Refusal::Malformed(format!(
            "{PROTOCOL_VERSION_KEY} must be a string"
        ))),
        Some(MODERN_PROTOCOL) => match envelope_problem(meta) {
            Some(problem) => Err(Refusal::Malformed(problem)),
            None => Ok(Era::Modern),
        },
        // Listed in `supported`, so a client that retries with it is served
        // under the revision it named rather than refused in a loop.
        Some(LEGACY_PROTOCOL) => Ok(Era::Legacy),
        Some(requested) => Err(Refusal::Unsupported(requested.to_string())),
    };
    if method == "initialize" && checked != Ok(Era::Modern) {
        return Ok(Era::Legacy);
    }
    checked
}

/// The first problem with a modern request's `_meta`, or `None` when it is
/// complete. The protocol version is checked by the caller.
fn envelope_problem(meta: &Value) -> Option<String> {
    match meta.get(CLIENT_CAPABILITIES_KEY) {
        None => {
            return Some(format!(
                "params._meta is missing {CLIENT_CAPABILITIES_KEY}, which MCP {MODERN_PROTOCOL} requires on every request"
            ));
        }
        Some(capabilities) if !capabilities.is_object() => {
            return Some(format!("{CLIENT_CAPABILITIES_KEY} must be an object"));
        }
        Some(_) => {}
    }
    let info = meta.get(CLIENT_INFO_KEY)?;
    let named = |field: &str| info.get(field).is_some_and(Value::is_string);
    if named("name") && named("version") {
        None
    } else {
        Some(format!(
            "{CLIENT_INFO_KEY} must be an object with string name and version"
        ))
    }
}

async fn respond(backend: Backend<'_>, message: Value) -> Option<Value> {
    let id = message.get("id").cloned()?;
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    let era = match era(method, &params) {
        Ok(era) => era,
        Err(refusal) => return Some(refusal.response(id)),
    };
    let result = match (era, method) {
        (Era::Legacy, "initialize") => {
            // The client's revision when this server serves it as a legacy
            // session, the newest legacy one otherwise. Echoing a revision it
            // cannot serve, 2026-07-28 above all, is how the mismatch started.
            Ok(json!({
                "protocolVersion": negotiate_protocol(&params),
                "capabilities": capabilities(),
                "serverInfo": server_info(),
                "instructions": instructions(backend)
            }))
        }
        (Era::Legacy, "ping") => Ok(json!({})),
        (Era::Legacy, "tools/list") => Ok(json!({ "tools": tool_catalog() })),
        (Era::Modern, "server/discover") => Ok(discover(backend)),
        (Era::Modern, "tools/list") => Ok(json!({
            "tools": tool_catalog(),
            "ttlMs": CATALOG_TTL_MS,
            "cacheScope": "public"
        })),
        (_, "tools/call") => match backend {
            Backend::Ready(service) => call_tool(service, params, None).await,
            Backend::Session(session) => {
                call_tool(&session.service, params, Some(&session.told)).await
            }
            Backend::Unavailable(unavailable) => unavailable.tool_call(&params),
        },
        // `initialize`, `notifications/initialized` and `ping` do not exist in
        // the modern revision, and `server/discover` does not exist in the
        // legacy one.
        _ => {
            return Some(jsonrpc_error(
                id,
                -32601,
                &format!("method not found: {method}"),
            ));
        }
    };
    match result {
        Ok(mut value) => {
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "_meta".to_string(),
                    json!({ "io.modelcontextprotocol/serverInfo": server_info() }),
                );
                // Required on every modern result. Legacy results stay as
                // they were: the field means nothing to a 2025-11-25 client.
                if era == Era::Modern {
                    object.insert("resultType".to_string(), json!("complete"));
                }
            }
            Some(json!({ "jsonrpc": "2.0", "id": id, "result": value }))
        }
        Err((code, message)) => Some(jsonrpc_error(id, code, &message)),
    }
}

fn capabilities() -> Value {
    json!({ "tools": { "listChanged": false } })
}

fn instructions(backend: Backend<'_>) -> String {
    match backend {
        Backend::Ready(_) | Backend::Session(_) => INSTRUCTIONS.to_string(),
        Backend::Unavailable(unavailable) => unavailable.instructions(),
    }
}

/// The modern revision's replacement for the `initialize` result.
///
/// It is cacheable, and `private` because the instructions can name this
/// machine's repository and ledger. An unavailable store is the operator's to
/// fix, so that answer is marked stale at once rather than held by a client
/// after the fix.
fn discover(backend: Backend<'_>) -> Value {
    let ttl_ms = match backend {
        Backend::Ready(_) | Backend::Session(_) => CATALOG_TTL_MS,
        Backend::Unavailable(_) => 0,
    };
    json!({
        "supportedVersions": SUPPORTED_PROTOCOLS,
        "capabilities": capabilities(),
        "instructions": instructions(backend),
        "ttlMs": ttl_ms,
        "cacheScope": "private"
    })
}

#[derive(Debug, Deserialize)]
struct StartWorkToolRequest {
    agent_id: String,
    intent_id: String,
}

#[derive(Debug, Deserialize)]
struct RunVerificationToolRequest {
    changeset_id: String,
    check: String,
}

#[derive(Debug, Deserialize)]
struct ResolveConflictToolRequest {
    conflict_id: String,
    agent_id: String,
    resolution: String,
    rationale: String,
    #[serde(default)]
    coordination_message_ids: Vec<String>,
    #[serde(default)]
    approval_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveConflictResolutionToolRequest {
    conflict_id: String,
    agent_id: String,
    resolution: String,
    rationale: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListConflictApprovalsToolRequest {
    conflict_id: String,
}

#[derive(Debug, Deserialize)]
struct AcceptChangeSetToolRequest {
    changeset_id: String,
    #[serde(default)]
    git_ref: Option<String>,
    #[serde(default)]
    allow_high_conflicts: bool,
    /// Accepted into the struct only so it can be refused by name. Without the
    /// field serde drops it silently, and an agent sending it would get a
    /// normal acceptance while the documentation promised a refusal.
    #[serde(default)]
    allow_unverified: bool,
    #[serde(default)]
    override_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AdoptWorkToolRequest {
    agent_id: String,
    intent_id: String,
    reason: String,
    #[serde(default)]
    allow_published_changeset: bool,
}

#[derive(Debug, Deserialize)]
struct DiscardWorkToolRequest {
    agent_id: String,
    intent_id: String,
    reason: String,
    #[serde(default)]
    landed_ref: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RecordCommitToolRequest {
    changeset_id: String,
    git_ref: String,
}

#[derive(Debug, Deserialize)]
struct IdToolRequest {
    id: String,
}

#[derive(Debug, Deserialize)]
struct MarkWaitingToolRequest {
    agent_id: String,
    intent_id: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default = "waiting_by_default")]
    waiting: bool,
}

fn waiting_by_default() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadUpdatesToolRequest {
    agent_id: String,
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

/// Updates attached to an ordinary tool result: few enough to read at a
/// glance, with a pointer to read_updates for the rest.
const ATTACHED_UPDATES_LIMIT: usize = 10;

async fn call_tool(
    service: &Foremerge,
    params: Value,
    told: Option<&Mutex<HashMap<String, String>>>,
) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "tools/call requires a name".to_string()))?;
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    // The agent a call acts for, whose updates ride along with its result.
    // read_updates is the read itself, so nothing rides along with it, and
    // the agent query_work names is a filter, often someone else: telling the
    // caller that agent's updates would also mark them as told.
    let named_agent = arguments["agent_id"]
        .as_str()
        .or_else(|| arguments["from_agent_id"].as_str())
        .map(str::to_string);
    let (acting_agent, read_updates_agent) = match name {
        "read_updates" => (None, named_agent),
        "query_work" => (None, None),
        _ => (named_agent, None),
    };
    let outcome: anyhow::Result<Value> = match name {
        "approve_conflict_resolution" => {
            let service = service.clone();
            let store = service.store().clone();
            match mcp_blocking(move || {
                parse::<ApproveConflictResolutionToolRequest>(
                    "approve_conflict_resolution",
                    arguments,
                )
                .and_then(|request| {
                    service.approve_conflict_resolution_publish_through(
                        &request.conflict_id,
                        ResolveConflictRequest {
                            agent_id: request.agent_id,
                            resolution: request.resolution,
                            rationale: request.rationale,
                        },
                    )
                })
            })
            .await
            {
                Ok(attempt) => cloud::complete_routed_mutation(&store, attempt).await,
                Err(error) => Err(error),
            }
        }
        "list_conflict_approvals" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<ListConflictApprovalsToolRequest>("list_conflict_approvals", arguments)
                    .and_then(|request| service.conflict_resolution_approvals(&request.conflict_id))
                    .and_then(to_value)
            })
            .await
        }
        "register_agent" => {
            let service = service.clone();
            let store = service.store().clone();
            match mcp_blocking(move || {
                parse::<RegisterAgentRequest>("register_agent", arguments)
                    .and_then(|request| service.register_agent_publish_through(request))
            })
            .await
            {
                Ok(attempt) => {
                    let local_reference = format!("agent {}", attempt.local.agent.id);
                    cloud::complete_mutation_attempt(&store, attempt, &local_reference).await
                }
                Err(error) => Err(error),
            }
        }
        "publish_intent" => {
            let service = service.clone();
            let store = service.store().clone();
            match mcp_blocking(move || {
                parse::<PublishIntentRequest>("publish_intent", arguments)
                    .and_then(|request| service.publish_intent_publish_through(request))
            })
            .await
            {
                Ok(attempt) => {
                    let local_reference = format!("intent {}", attempt.local.intent.id);
                    cloud::complete_mutation_attempt(&store, attempt, &local_reference).await
                }
                Err(error) => Err(error),
            }
        }
        "begin_work" => match parse::<BeginWorkRequest>("begin_work", arguments) {
            Ok(request) => flow::begin_work(service, request).await.and_then(to_value),
            Err(error) => Err(error),
        },
        "finish_work" => match parse::<FinishWorkRequest>("finish_work", arguments) {
            Ok(request) => flow::finish_work(service, request).await.and_then(to_value),
            Err(error) => Err(error),
        },
        "record_assessment" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<RecordAssessmentRequest>("record_assessment", arguments)
                    .and_then(|request| service.record_assessment(request))
                    .and_then(to_value)
            })
            .await
        }
        "claim_work" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<ClaimWorkRequest>("claim_work", arguments)
                    .and_then(|request| service.claim_work(request))
                    .and_then(to_value)
            })
            .await
        }
        "query_work" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<WorkQuery>("query_work", arguments)
                    .and_then(|request| service.query_work(request))
                    .and_then(to_value)
            })
            .await
        }
        "check_conflicts" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<ConflictCheckRequest>("check_conflicts", arguments)
                    .and_then(|request| service.check_conflicts(request))
                    .and_then(to_value)
            })
            .await
        }
        "publish_changeset" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<PublishChangeSetRequest>("publish_changeset", arguments)
                    .and_then(|request| service.publish_changeset(request))
                    .and_then(to_value)
            })
            .await
        }
        "coordinate_with_agent" => {
            let service = service.clone();
            let store = service.store().clone();
            match mcp_blocking(move || {
                parse::<CoordinateRequest>("coordinate_with_agent", arguments)
                    .and_then(|request| service.coordinate_with_agent_publish_through(request))
            })
            .await
            {
                Ok(attempt) => cloud::complete_routed_mutation(&store, attempt).await,
                Err(error) => Err(error),
            }
        }
        "start_work" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<StartWorkToolRequest>("start_work", arguments)
                    .and_then(|request| service.start_work(&request.agent_id, &request.intent_id))
                    .and_then(to_value)
            })
            .await
        }
        "run_verification" => {
            match parse::<RunVerificationToolRequest>("run_verification", arguments) {
                Ok(request) => service
                    .validate_changeset_with_check(
                        &request.changeset_id,
                        CheckValidationRequest {
                            check: request.check,
                        },
                    )
                    .await
                    .and_then(to_value),
                Err(error) => Err(error),
            }
        }
        "resolve_conflict" => {
            let service = service.clone();
            let store = service.store().clone();
            match mcp_blocking(move || {
                parse::<ResolveConflictToolRequest>("resolve_conflict", arguments).and_then(
                    |request| {
                        // Over MCP only a party may resolve, as in 1.0.
                        service.resolve_conflict_publish_through(
                            &request.conflict_id,
                            ResolveConflictRequest {
                                agent_id: request.agent_id,
                                resolution: request.resolution,
                                rationale: request.rationale,
                            },
                            request.coordination_message_ids,
                            request.approval_ids,
                            true,
                        )
                    },
                )
            })
            .await
            {
                Ok(attempt) => cloud::complete_routed_mutation(&store, attempt).await,
                Err(error) => Err(error),
            }
        }
        "accept_changeset" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<AcceptChangeSetToolRequest>("accept_changeset", arguments)
                    .and_then(|request| {
                        if request.allow_high_conflicts
                            || request.allow_unverified
                            || request.override_reason.is_some()
                        {
                            anyhow::bail!(
                                "FORBIDDEN: acceptance overrides are operator actions and are not accepted over MCP; ask a human operator to review and run the override from the CLI, or from the HTTP API with the daemon token"
                            );
                        }
                        service.accept_changeset(
                            &request.changeset_id,
                            AcceptRequest {
                                git_ref: request.git_ref,
                                allow_high_conflicts: false,
                                // Agents never override. Accepting work with
                                // nothing to verify is governed by the
                                // repository's acceptance policy, which a human
                                // sets once, not by the agent asking nicely.
                                allow_unverified: false,
                                override_reason: None,
                            },
                        )
                    })
                    .and_then(to_value)
            })
            .await
        }
        "adopt_work" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<AdoptWorkToolRequest>("adopt_work", arguments)
                    .and_then(|request| {
                        service.adopt_intent(
                            &request.agent_id,
                            &request.intent_id,
                            &request.reason,
                            request.allow_published_changeset,
                        )
                    })
                    .and_then(to_value)
            })
            .await
        }
        "discard_work" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<DiscardWorkToolRequest>("discard_work", arguments)
                    .and_then(|request| match request.landed_ref.as_deref() {
                        Some(landed_ref) => service.close_landed_work(
                            &request.agent_id,
                            &request.intent_id,
                            &request.reason,
                            landed_ref,
                        ),
                        None => service.discard_work(
                            &request.agent_id,
                            &request.intent_id,
                            &request.reason,
                        ),
                    })
                    .and_then(to_value)
            })
            .await
        }
        "record_commit" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<RecordCommitToolRequest>("record_commit", arguments)
                    .and_then(|request| {
                        service.record_commit(&request.changeset_id, &request.git_ref)
                    })
                    .and_then(to_value)
            })
            .await
        }
        "list_agents" => {
            let service = service.clone();
            mcp_blocking(move || service.list_agents().and_then(to_value)).await
        }
        "mark_waiting" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<MarkWaitingToolRequest>("mark_waiting", arguments)
                    .and_then(|request| {
                        if request.waiting {
                            service.mark_waiting(
                                &request.agent_id,
                                &request.intent_id,
                                request.reason.as_deref().unwrap_or_default(),
                            )
                        } else {
                            service.resume_work(&request.agent_id, &request.intent_id)
                        }
                    })
                    .and_then(to_value)
            })
            .await
        }
        "get_intent" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<IdToolRequest>("get_intent", arguments)
                    .and_then(|request| service.show_intent(&request.id))
                    .and_then(to_value)
            })
            .await
        }
        "get_changeset" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<IdToolRequest>("get_changeset", arguments)
                    .and_then(|request| service.get_changeset(&request.id))
                    .and_then(to_value)
            })
            .await
        }
        "read_updates" => {
            let service = service.clone();
            mcp_blocking(move || {
                parse::<ReadUpdatesToolRequest>("read_updates", arguments).and_then(|request| {
                    service.read_updates(
                        std::slice::from_ref(&request.agent_id),
                        request.after.as_deref(),
                        request.limit.unwrap_or(crate::updates::DEFAULT_LIMIT),
                    )
                })
            })
            .await
            .and_then(|updates| {
                if let (Some(told), Some(agent)) = (told, read_updates_agent) {
                    remember_told(told, &agent, &updates.next_cursor);
                }
                to_value(updates)
            })
        }
        "status" => {
            let service = service.clone();
            mcp_blocking(move || service.status().and_then(to_value)).await
        }
        _ => return Err((-32602, format!("unknown tool: {name}"))),
    };
    let mut result = match outcome {
        Ok(value) => {
            #[cfg(test)]
            crate::schemas::check_tool_result(name, &value);
            let subject = acting_agent.or_else(|| {
                match name {
                    "register_agent" => value["id"].as_str(),
                    "begin_work" => value["agent_id"].as_str(),
                    _ => None,
                }
                .map(str::to_string)
            });
            let mut result = tool_result(value, false);
            if let (Some(told), Some(agent)) = (told, subject) {
                if let Some(text) = attached_updates(service, told, &agent).await {
                    if let Some(content) = result["content"].as_array_mut() {
                        content.push(json!({ "type": "text", "text": text }));
                    }
                }
            }
            result
        }
        Err(error) => tool_result(tool_error(name, &error), true),
    };
    // A Cloud-linked repository whose sync needs a person says so on every
    // tool result; an unlinked one adds nothing.
    if let Ok(Some(attention)) = crate::cloud_watch::attention(service) {
        if let Some(content) = result["content"].as_array_mut() {
            content.push(json!({ "type": "text", "text": attention.to_string() }));
        }
    }
    Ok(result)
}

/// Record that `agent` has now been told everything up to `cursor`, unless it
/// had already been told more.
fn remember_told(told: &Mutex<HashMap<String, String>>, agent: &str, cursor: &str) {
    let Ok(mut told) = told.lock() else { return };
    let newer = match told.get(agent) {
        Some(previous) => match (
            crate::updates::Position::decode(previous),
            crate::updates::Position::decode(cursor),
        ) {
            (Ok(previous), Ok(next)) => next.is_past(&previous),
            _ => true,
        },
        None => true,
    };
    if newer {
        told.insert(agent.to_string(), cursor.to_string());
    }
}

/// What changed for `agent`'s open work since this session last told it, as
/// a second text block for the tool result, or None when nothing did. The
/// first call for an agent reads from its registration. Any failure here is
/// swallowed: these updates ride along with a call that already succeeded.
async fn attached_updates(
    service: &Foremerge,
    told: &Mutex<HashMap<String, String>>,
    agent: &str,
) -> Option<String> {
    let after = told.lock().ok()?.get(agent).cloned();
    let service = service.clone();
    let reader = agent.to_string();
    let updates = mcp_blocking(move || {
        service.read_updates(
            std::slice::from_ref(&reader),
            after.as_deref(),
            ATTACHED_UPDATES_LIMIT,
        )
    })
    .await
    .ok()?;
    remember_told(told, agent, &updates.next_cursor);
    if updates.entries.is_empty() {
        // Nothing yet is not nothing: what is still unread may be a HIGH
        // conflict or a message, so the agent has to hear that it is there.
        return updates.more.then(|| {
            format!(
                "Foremerge has more updates for {agent} than this call read, and they may include a HIGH conflict or a message. Before editing further, call read_updates with after {} until more is false.",
                updates.next_cursor
            )
        });
    }
    let mut text = format!("Foremerge updates for {agent} since your last Foremerge call:");
    for entry in &updates.entries {
        text.push_str("\n- ");
        text.push_str(&entry.summary);
        if let Some(words) = &entry.text {
            let words: String = words.chars().take(300).collect();
            text.push_str(&format!(" \"{words}\""));
        }
    }
    if updates.more {
        text.push_str(&format!(
            "\nMore: call read_updates with after {}.",
            updates.next_cursor
        ));
    }
    text.push_str("\nAct on HIGH conflicts and messages before editing further.");
    Some(text)
}

async fn mcp_blocking<T, F>(operation: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| {
            if error.is_panic() {
                anyhow::anyhow!("INTERNAL_ERROR: blocking coordinator operation panicked: {error}")
            } else {
                anyhow::anyhow!("blocking coordinator operation failed: {error}")
            }
        })?
}

/// Deserializes a tool's arguments, and when they are refused, says what to
/// send instead.
///
/// Serde alone decides whether the call is accepted, so validation is exactly
/// as strict as the request types make it. Only a refusal is explained, from
/// the tool's advertised schema: a bare "missing field `action`" left agents
/// that had lost the schema to a context summary guessing again.
fn parse<T: serde::de::DeserializeOwned>(tool: &str, value: Value) -> anyhow::Result<T> {
    T::deserialize(&value).map_err(|error| anyhow::anyhow!(argument_error(tool, &value, &error)))
}

/// The INVALID_INPUT message for arguments that did not deserialize: the
/// tool, each field that is missing, invalid or of the wrong type, what it
/// takes, and a hint to load the schema rather than guess again.
fn argument_error(tool: &str, arguments: &Value, error: &serde_json::Error) -> String {
    let schema = tool_catalog()
        .into_iter()
        .find(|definition| definition["name"] == tool)
        .map(|definition| definition["inputSchema"].clone());
    let problems = schema
        .as_ref()
        .map(|schema| {
            let mut problems = Vec::new();
            argument_problems(schema, arguments, "", &mut problems);
            problems
        })
        .unwrap_or_default();
    let detail = if problems.is_empty() {
        error.to_string()
    } else {
        problems.join("; ")
    };
    format!(
        "INVALID_INPUT: {tool} arguments rejected: {detail}. Load the {tool} tool schema again \
         (tools/list, or your client's tool search) and send every required field; \
         after a context summary, do not guess the arguments."
    )
}

/// Walks `value` against the subset of JSON Schema the catalog uses and
/// describes each departure serde would refuse: a missing required field, a
/// value outside an enum, or a value of the wrong type. Fields the schema does
/// not know are mentioned as well, since a misnamed field is the usual reason
/// a required one is missing.
fn argument_problems(schema: &Value, value: &Value, path: &str, problems: &mut Vec<String>) {
    let expected = schema.get("type").and_then(Value::as_str);
    if expected.is_some_and(|expected| !has_json_type(value, expected)) {
        problems.push(format!(
            "`{path}` must be {}, not {}",
            describe_shape(schema),
            json_type_name(value)
        ));
        return;
    }
    let allowed = schema.get("enum").and_then(Value::as_array);
    if allowed.is_some_and(|allowed| !allowed.contains(value)) {
        problems.push(format!(
            "`{path}` is {value}, which is not {}",
            describe_shape(schema)
        ));
        return;
    }
    match value {
        Value::Object(object) => {
            let properties = schema.get("properties").and_then(Value::as_object);
            let required = schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str);
            for field in required {
                if !object.contains_key(field) {
                    let field_schema = properties.and_then(|properties| properties.get(field));
                    problems.push(missing_field(&join_path(path, field), field_schema));
                }
            }
            let Some(properties) = properties else {
                return;
            };
            let mut unknown = Vec::new();
            for (field, field_value) in object {
                match properties.get(field) {
                    Some(field_schema) => argument_problems(
                        field_schema,
                        field_value,
                        &join_path(path, field),
                        problems,
                    ),
                    None => unknown.push(format!("`{}`", join_path(path, field))),
                }
            }
            if !unknown.is_empty() && !problems.is_empty() {
                let known: Vec<&str> = properties.keys().map(String::as_str).collect();
                problems.push(format!(
                    "{} {} not in the schema, which takes {}",
                    unknown.join(", "),
                    if unknown.len() == 1 { "is" } else { "are" },
                    known.join(", ")
                ));
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    argument_problems(item_schema, item, &format!("{path}[{index}]"), problems);
                }
            }
        }
        _ => {}
    }
}

fn missing_field(path: &str, schema: Option<&Value>) -> String {
    let Some(schema) = schema else {
        return format!("missing required field `{path}`");
    };
    let mut message = format!(
        "missing required field `{path}`, {}",
        describe_shape(schema)
    );
    if matches!(
        schema.get("type").and_then(Value::as_str),
        Some("array" | "object")
    ) {
        message.push_str(&format!(", for example {}", example_value(schema)));
    }
    if let Some(description) = schema.get("description").and_then(Value::as_str) {
        message.push_str(&format!(" ({})", description.trim_end_matches('.')));
    }
    message
}

fn join_path(path: &str, field: &str) -> String {
    if path.is_empty() {
        field.to_string()
    } else {
        format!("{path}.{field}")
    }
}

fn has_json_type(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(number) if number.is_f64() => "a fractional number",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// What a schema accepts, in words, for example `one of "proceeding",
/// "rescoping"` or `an array of at least 1, each an object with kind (...) and
/// key (a string)`.
fn describe_shape(schema: &Value) -> String {
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        let allowed: Vec<String> = allowed.iter().map(Value::to_string).collect();
        return format!("one of {}", allowed.join(", "));
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => "a string".to_string(),
        Some("boolean") => "true or false".to_string(),
        Some("integer") => {
            let minimum = schema.get("minimum").and_then(Value::as_i64);
            let maximum = schema.get("maximum").and_then(Value::as_i64);
            match (minimum, maximum) {
                (Some(minimum), Some(maximum)) => {
                    format!("an integer from {minimum} to {maximum}")
                }
                _ => "an integer".to_string(),
            }
        }
        Some("array") => {
            let item = schema
                .get("items")
                .map(describe_shape)
                .unwrap_or_else(|| "values".to_string());
            match schema.get("minItems").and_then(Value::as_u64) {
                Some(minimum) if minimum > 0 => {
                    format!("an array of at least {minimum}, each {item}")
                }
                _ => format!("an array, each item {item}"),
            }
        }
        Some("object") => {
            let properties = schema.get("properties").and_then(Value::as_object);
            let required: Vec<String> = schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|field| {
                    let shape = properties
                        .and_then(|properties| properties.get(field))
                        .map(describe_shape)
                        .unwrap_or_else(|| "a value".to_string());
                    format!("{field} ({shape})")
                })
                .collect();
            match required.as_slice() {
                [] => "an object".to_string(),
                [only] => format!("an object with {only}"),
                [rest @ .., last] => format!("an object with {} and {last}", rest.join(", ")),
            }
        }
        _ => "a value".to_string(),
    }
}

/// A minimal value the schema accepts, holding only required fields: the
/// first allowed value of an enum, "..." for free text.
fn example_value(schema: &Value) -> Value {
    if let Some(first) = schema
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|allowed| allowed.first())
    {
        return first.clone();
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("object") => {
            let properties = schema.get("properties").and_then(Value::as_object);
            let mut example = serde_json::Map::new();
            for field in schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let value = properties
                    .and_then(|properties| properties.get(field))
                    .map(example_value)
                    .unwrap_or(Value::Null);
                example.insert(field.to_string(), value);
            }
            Value::Object(example)
        }
        Some("array") => json!([schema
            .get("items")
            .map(example_value)
            .unwrap_or(Value::Null)]),
        Some("integer") => schema.get("minimum").cloned().unwrap_or(json!(1)),
        Some("boolean") => json!(false),
        _ => json!("..."),
    }
}

fn to_value<T: serde::Serialize>(value: T) -> anyhow::Result<Value> {
    serde_json::to_value(value).map_err(Into::into)
}

fn tool_result(value: Value, is_error: bool) -> Value {
    let mut result = json!({
        "content": [{ "type": "text", "text": serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string()) }],
        "isError": is_error,
    });
    // MCP defines structuredContent as a JSON object, and clients that validate
    // results (Claude Code among them) reject the whole response when it holds
    // anything else. query_work and list_agents answer with arrays, so a
    // non-object result travels in the text block alone.
    if value.is_object() {
        result["structuredContent"] = value;
    }
    result
}

/// A JSON-RPC 2.0 error response: `jsonrpc`, `id` and `error`, and nothing
/// else.
///
/// It used to carry a top-level `_meta` with the server's identity. MCP puts
/// `_meta` inside a result or params object, never beside `error`, and strict
/// clients validate the envelope: the official TypeScript client rejects the
/// extra member as an unrecognized key. That made its `server/discover` probe
/// look unanswered, so instead of falling back to `initialize` at once it
/// waited out the whole probe timeout, sixty seconds by default, before
/// connecting.
fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

/// The same envelope with the error's optional `data` member, which JSON-RPC
/// 2.0 allows inside `error` and the unsupported-version error requires.
fn jsonrpc_error_with_data(id: Value, code: i64, message: &str, data: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message, "data": data },
    })
}

fn server_info() -> Value {
    json!({ "name": "foremerge", "version": env!("CARGO_PKG_VERSION") })
}

/// A scope an intent declares, together with what it will do to that scope.
///
/// The operation is required because the agent knows it and Foremerge cannot
/// reliably recover it from prose. Declaring it is what lets a conflict be
/// stated as fact rather than guessed from wording.
fn scope_claim_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "kind": {
                "type": "string",
                "enum": scope_kind_names(),
                "description": SCOPE_KIND_DESCRIPTION
            },
            "key": { "type": "string", "minLength": 1, "description": SCOPE_KEY_DESCRIPTION },
            "operation": {
                "type": "string",
                "enum": ["add", "extend", "modify", "replace", "remove", "rename", "migrate", "use"],
                "description": "What this intent does to this scope. add/extend/modify preserve what other work depends on; replace/remove/rename/migrate do not. use: your code calls it and does not change it, so you hear if another agent does."
            }
        },
        "required": ["kind", "key", "operation"],
        "additionalProperties": false
    })
}

const SCOPE_KIND_DESCRIPTION: &str = "What sort of thing the scope names. Any path is file, test and config files included. symbol: a code construct, Class::method. api: an entry point that is called (HTTP route, RPC method, MCP tool, CLI command). contract: what is sent or emitted across a boundary (payload, event, protocol, error code). schema: stored data (table, column). config: a setting key. env: a variable name. test: a test by name. component: a unit larger than one symbol. domain: a feature area. infra: build, CI or deployment. migration: an ordered data change.";
/// For the tools that repeat or look up a scope a plan already declared. The
/// full definitions are on the two tools that declare one.
const SCOPE_KIND_REPEATED: &str = "The kind, as the plan declares it. begin_work defines each.";
const SCOPE_KEY_DESCRIPTION: &str = "The name within that kind, for example PaymentService, POST /orders, or src/billing.rs. Comparison is case-insensitive.";

fn scope_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "kind": {
                "type": "string",
                "enum": scope_kind_names(),
                "description": SCOPE_KIND_REPEATED
            },
            "key": { "type": "string", "minLength": 1, "description": SCOPE_KEY_DESCRIPTION }
        },
        "required": ["kind", "key"],
        "additionalProperties": false
    })
}

fn tool(
    name: &str,
    title: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    read_only: bool,
    idempotent: bool,
) -> Value {
    // Tool results intentionally keep their domain shape: most are objects,
    // while query_work is an array. Omit the optional outputSchema instead of
    // advertising a false common object contract.
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        },
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": false,
            "idempotentHint": idempotent,
            "openWorldHint": false
        }
    })
}

fn with_destructive_hint(mut definition: Value) -> Value {
    definition["annotations"]["destructiveHint"] = Value::Bool(true);
    definition
}

pub fn tool_catalog() -> Vec<Value> {
    let scope = scope_schema();
    let scope_claim = scope_claim_schema();
    let mut scope_checked = scope_claim.clone();
    scope_checked["properties"]["kind"]["description"] = json!(SCOPE_KIND_REPEATED);
    vec![
        tool(
            "accept_changeset",
            "Accept a validated ChangeSet",
            "Accept a ChangeSet as done so other agents may build on it. finish_work does this for you; call it alone after run_verification passes. Every gate is checked again: the worktree is clean and unchanged since publication, verification passed (unless the repository's policy is advisory and nothing was verified), no HIGH conflict on the intent is OPEN or COORDINATING, and every dependency is accepted with its commit in this one's history. On success the ChangeSet and intent become ACCEPTED, accepted_commit is pinned, and refs/foremerge/accepted/<changeset_id> is written. Accepting past a conflict you have not assessed is recorded. A failed gate returns an error naming it (CHECK_FAILED, BLOCKING_CONFLICT, UNSATISFIED_DEPENDENCY, STALE_CHANGESET, INVALID_TRANSITION) and changes nothing. Overriding a gate is an operator action on the CLI or HTTP API and is refused over MCP: ask a human. Returns the updated ChangeSet.",
            json!({
                "changeset_id": { "type": "string", "minLength": 1, "description": "The ChangeSet to accept (chg_...), as returned by publish_changeset." },
                "git_ref": { "type": "string", "minLength": 1, "description": "Optional commit to accept. Defaults to the ref recorded at publication, then the worktree HEAD. Whatever it names must resolve to the current worktree HEAD." }
            }),
            &["changeset_id"],
            false,
            false,
        ),
        with_destructive_hint(tool(
            "adopt_work",
            "Adopt stopped work",
            "Take over an intent whose agent has stopped, so the work continues under your agent id instead of being duplicated: related_work marked owner_stopped_since, or your own earlier session's work. Gates protect live work and none can be waived: the intent is INTENT, CLAIMED, IN_PROGRESS or PROVISIONAL (else INVALID_TRANSITION); for two hours nothing happened on it and its owner was silent, it holds no live claim, and it is not waiting on a human (else FORBIDDEN naming the gate). One with a published ChangeSet is refused with PUBLISHED_CHANGESET, because it may be finished work waiting on review, until you set allow_published_changeset. On success the intent is yours in the same status, its expired claims are released (claim_work again before more edits), and findings skipped while it was stopped are recorded. Returns the updated intent.",
            json!({
                "agent_id": { "type": "string", "minLength": 1, "description": "Your agent id (agt_...), which becomes the intent's owner." },
                "intent_id": { "type": "string", "minLength": 1, "description": "The stopped agent's intent (int_...) to take over." },
                "reason": { "type": "string", "minLength": 1, "description": "Why you are taking it over, for example the owner's session ended mid-task. Required and recorded; the previous owner is shown it if it returns." },
                "allow_published_changeset": { "type": "boolean", "default": false, "description": "Adopt even though the intent has a published ChangeSet. Waives that refusal only, never the three gates." }
            }),
            &["agent_id", "intent_id", "reason"],
            false,
            false,
        )),
        tool(
            "approve_conflict_resolution",
            "Approve an exact conflict resolution",
            "As one party to a conflict, approve an exact resolution and rationale, so the other party can cite the returned apr_ id in resolve_conflict. A Cloud-shared conflict between two owners needs this; a local one does not. A message never counts as approval.",
            json!({
                "conflict_id": { "type": "string", "pattern": "^cfl_[A-Za-z0-9_.-]+$", "maxLength": 128, "description": "The conflict (cfl_...)." },
                "agent_id": { "type": "string", "pattern": "^agt_[A-Za-z0-9_.-]+$", "maxLength": 128, "description": "Your agent id; you must own one of its intents." },
                "resolution": { "type": "string", "minLength": 1, "maxLength": 256, "description": "As the resolver will send it." },
                "rationale": { "type": "string", "minLength": 1, "maxLength": 4096, "description": "As the resolver will send it." }
            }),
            &["conflict_id", "agent_id", "resolution", "rationale"],
            false,
            false,
        ),
        tool(
            "begin_work",
            "Plan and start work",
            "Start here, before you change any file. Registers you (or pass agent_id), publishes your plan, claims what it changes and starts it, in one call. If nothing else needs reading, started is true: write code. If started is false, others lists the open work your plan touches: read it, call record_assessment for each, then start_work. Repeating a call whose answer was lost returns the same intent. Returns agent_id, intent_id and next, the one thing to do now.",
            json!({
                "agent_id": { "type": "string", "minLength": 1, "description": "Your agent id (agt_...), if you have one. Otherwise pass name and worktree." },
                "name": { "type": "string", "minLength": 1, "description": "Your display name, when registering." },
                "model": { "type": "string", "description": "Your model, when registering." },
                "worktree": { "type": "string", "minLength": 1, "description": "Absolute path to your Git worktree, when registering." },
                "task": { "type": "string", "minLength": 1, "description": "Short name of the task." },
                "summary": { "type": "string", "minLength": 1, "description": "What you will change, in one sentence." },
                "rationale": { "type": "string", "description": "Optional reason." },
                "scopes": { "type": "array", "items": scope_claim.clone(), "default": [], "description": "Every file and symbol you will change, and every one your new code will use." },
                "depends_on": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Intent ids this work relies on. Each must exist; not enforced." }
            }),
            &["task", "summary"],
            false,
            true,
        ),
        tool(
            "check_conflicts",
            "Check intent conflicts",
            "Ask whether planned work collides with other agents' active work, before any change exists. Read-only: nothing is stored, so use it while only planning. It runs the same comparison as publish_intent. Pass intent_id alone to list the persisted OPEN or COORDINATING conflicts on a published intent. Pass intent text with scopes, or intent_id with replacement scopes, for a what-if check against every intent that is not COMMITTED or DISCARDED; those findings carry ephemeral eph_ ids and are not recorded. Returns conflicts (each with severity, explanation, evidence and a suggested coordination step), checked_intents, blocking (true when any finding is HIGH), ephemeral, as_of_event, and the active policy.",
            json!({
                "agent_id": { "type": "string", "description": "Optional caller agent id. Informational only; it does not change which work is compared." },
                "intent_id": { "type": "string", "minLength": 1, "description": "A published intent (int_...) to check. Provide this or intent." },
                "intent": { "type": "string", "minLength": 1, "description": "Free-form summary of work not yet published, for a what-if check. Provide this or intent_id." },
                "scopes": { "type": "array", "items": scope_checked, "default": [], "description": "Scopes to compare, each with the operation you would perform. With intent_id, they replace the intent's own for this check only." }
            }),
            &[],
            true,
            false,
        ),
        tool(
            "claim_work",
            "Claim semantic work",
            "Tell other agents you are working on specific scopes of your own intent, for a limited time. begin_work does this for you; call it to renew a lease on long work or to claim more. Claims are advisory and never lock: if another intent holds a live claim on a matching scope, you still get yours, and a claim-overlap conflict is recorded and returned as a warning. The first claim moves the intent from INTENT to CLAIMED; claiming a scope again renews it. Only the intent's owner may claim, while the intent is INTENT, CLAIMED, IN_PROGRESS, PROVISIONAL or VALIDATED. Returns the claims, overlap warnings, advisory_only: true, and scope_warnings when a key ends with an operation.",
            json!({
                "agent_id": { "type": "string", "description": "Your agent id (agt_...). Must own the intent." },
                "intent_id": { "type": "string", "description": "Your intent (int_...) that the claims belong to." },
                "scopes": { "type": "array", "items": scope.clone(), "minItems": 1, "description": "The scopes to claim. Use the scopes declared on the intent; operations are not repeated here." },
                "reason": { "type": "string", "description": "Optional note shown to other agents explaining why you hold the claim." },
                "lease_seconds": { "type": "integer", "minimum": 60, "maximum": 86400, "default": 3600, "description": "How long the claim lasts, from 60 seconds to 24 hours. Ask for longer before a long run or wait." }
            }),
            &["agent_id", "intent_id", "scopes"],
            false,
            false,
        ),
        tool(
            "coordinate_with_agent",
            "Coordinate with another agent",
            "Send a stored message to another registered agent, usually to agree how two overlapping pieces of work should coexist. Use it when check_conflicts or related_work shows a clash you need the other agent to act on; afterwards, a party to the conflict records the agreement with resolve_conflict, naming this message's id. Linking a conflict_id moves that conflict from OPEN to COORDINATING. The other agent sees it with its next Foremerge call, as you see replies; nothing interrupts it. Returns the stored message, including its msg_ id.",
            json!({
                "from_agent_id": { "type": "string", "description": "Your agent id (agt_...)." },
                "to_agent_id": { "type": "string", "description": "The recipient's agent id (agt_...), for example the owner of the conflicting intent." },
                "message": { "type": "string", "minLength": 1, "description": "What you propose or need, in plain language." },
                "conflict_id": { "type": "string", "description": "Optional stored conflict (cfl_...) this message is about. An eph_ id is rejected with NOT_FOUND." },
                "changeset_id": { "type": "string", "description": "Optional ChangeSet (chg_...) this message is about. Must exist." }
            }),
            &["from_agent_id", "to_agent_id", "message"],
            false,
            false,
        ),
        with_destructive_hint(tool(
            "discard_work",
            "Discard work",
            "Close one of your own intents that will not land. Call it before you stop: an intent never closes itself, and an open one is compared against every later intent on its scopes. Finished work waiting on review or a human commit stays open: use mark_waiting. For work that will not be finished (a duplicate, work another agent took over, or accepted work a person rejected), pass a reason. For work that reached Git without a passing named check, also pass landed_ref, the commit or branch it landed in: it is checked and recorded, but the intent still ends DISCARDED, not ACCEPTED, so nothing here says the work was verified. Either way its claims are released and its OPEN or COORDINATING conflicts are dismissed. A discarded intent cannot be resumed, so publish a new one. Only the owner may discard, and not once the intent is COMMITTED or DISCARDED. Rejected ACCEPTED work keeps its ChangeSet as history, and record_commit then refuses it; landed_ref is refused for ACCEPTED work, which record_commit closes. Returns the updated intent. To agree that two intents can coexist, use resolve_conflict.",
            json!({
                "agent_id": { "type": "string", "minLength": 1, "description": "Your agent id (agt_...). Must own the intent." },
                "intent_id": { "type": "string", "minLength": 1, "description": "The intent (int_...) to discard." },
                "reason": { "type": "string", "minLength": 1, "description": "Why the work is being closed: why it was abandoned, or how it landed. Required and recorded in the event log." },
                "landed_ref": { "type": "string", "minLength": 1, "description": "Only for work that reached Git: the commit, branch or tag it landed in. Refused with INVALID_INPUT if it does not resolve to a commit, with TARGET_DIVERGED if it does not hold the published ChangeSet's changes, with NOT_LANDED while only the branch you worked on holds it (use mark_waiting until then), and with STALE_CHANGESET if that ChangeSet had uncommitted changes." }
            }),
            &["agent_id", "intent_id", "reason"],
            false,
            false,
        )),
        tool(
            "finish_work",
            "Check and accept work",
            "Finish work you have committed: publishes the ChangeSet, runs the registered check and accepts it, in one call. It stops at the first step that fails and says why in next; fix that, commit, and call it again. merge_first lists work finished before yours that your branch must take in first. Returns changeset_id, status, accepted, the check's result, and next. It never records a landing: use record_commit for that, once the work is merged.",
            json!({
                "agent_id": { "type": "string", "minLength": 1, "description": "Your agent id (agt_...)." },
                "intent_id": { "type": "string", "minLength": 1, "description": "The intent you are finishing (int_...)." },
                "summary": { "type": "string", "minLength": 1, "description": "What changed." },
                "check": { "type": "string", "minLength": 1, "description": "Registered check to run. Needed only when several are registered." },
                "dependencies": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Intent ids this builds on. Not accepted until they are, with their commits in yours." },
                "base_ref": { "type": "string", "minLength": 1, "description": "Branch or commit yours started from. Defaults to your HEAD when you began." }
            }),
            &["agent_id", "intent_id", "summary"],
            false,
            false,
        ),
        tool(
            "get_changeset",
            "Get a ChangeSet",
            "Read one ChangeSet by id. Use it to check a ChangeSet's status (PROVISIONAL, VALIDATED, ACCEPTED, COMMITTED or SUPERSEDED), its fingerprint, and its commit provenance: accepted_commit, pinned at acceptance and never changed, and integration_commit, set by record_commit. Read-only. Use get_intent for the work item itself. To find an id, status lists PROVISIONAL, VALIDATED and ACCEPTED ChangeSets, and query_work shows each intent's latest one.",
            json!({ "id": { "type": "string", "minLength": 1, "description": "The ChangeSet id (chg_...)." } }),
            &["id"],
            true,
            true,
        ),
        tool(
            "get_intent",
            "Get an intent",
            "Read one intent by id, with its owning agent, the count and ids of its OPEN or COORDINATING conflicts (check_conflicts with intent_id shows severity), the latest assessment it recorded of each related intent (assessments: verdict, action such as waiting, rationale) and those others recorded of it (assessed_by), and base: how many commits the owner's worktree HEAD has moved past the intent's base_commit, and how many of those touch its file scopes. Also its status, declared scopes and depends_on, and waiting_on_human or owner_stopped_since when set. Read it before assessing someone else's work. Read-only.",
            json!({ "id": { "type": "string", "minLength": 1, "description": "The intent id (int_...)." } }),
            &["id"],
            true,
            true,
        ),
        tool(
            "list_agents",
            "List coding agents",
            "List every registered agent in registration order, with its id, name, model, capabilities, worktree, Git branch and head at registration, and status. Read-only. Use it to find an agent id for coordinate_with_agent.",
            json!({}),
            &[],
            true,
            true,
        ),
        tool(
            "list_conflict_approvals",
            "List conflict resolution approvals",
            "Read the approvals recorded for one conflict, to find the apr_ id to cite in resolve_conflict. Read-only.",
            json!({
                "conflict_id": { "type": "string", "pattern": "^cfl_[A-Za-z0-9_.-]+$", "maxLength": 128, "description": "The conflict (cfl_...)." }
            }),
            &["conflict_id"],
            true,
            true,
        ),
        tool(
            "mark_waiting",
            "Mark finished work as waiting on a human",
            "Before you stop, mark your own finished intent as waiting on a person, such as a review or a human commit. Unmarked open work with a lapsed lease and two quiet hours reads as stopped: findings below HIGH against it are dropped and it can be adopted. Marked work never is: findings against it are recorded, later agents see it in related_work as waiting_on_human, status shows how long it has waited, and adoption refuses it. For IN_PROGRESS, PROVISIONAL or VALIDATED intents; ACCEPTED ones count as waiting until record_commit. The status is kept. waiting false resumes it, as claim_work does. Returns the intent with waiting_on_human.",
            json!({
                "agent_id": { "type": "string", "minLength": 1, "description": "Your agent id (agt_...). Must own the intent." },
                "intent_id": { "type": "string", "minLength": 1, "description": "Your intent (int_...)." },
                "reason": { "type": "string", "description": "What the work waits for, shown to other agents, for example review of pull request 61. Required when waiting is true." },
                "waiting": { "type": "boolean", "default": true, "description": "true marks the work as waiting; false resumes it." }
            }),
            &["agent_id", "intent_id"],
            false,
            false,
        ),
        tool(
            "publish_changeset",
            "Publish a provisional ChangeSet",
            "Record a finished unit of implementation for your intent so it can be verified and accepted. finish_work does this for you; call it alone to record decisions, contracts or your own tests. Commit first. Foremerge snapshots the worktree, resolves the candidate commit and its diff base, and stores a fingerprint that verification and acceptance are checked against. The ChangeSet and intent become PROVISIONAL. Publishing again while the previous ChangeSet is PROVISIONAL or VALIDATED marks that one SUPERSEDED and resets verification. Only the intent's owner may publish, while the intent is CLAIMED, IN_PROGRESS, PROVISIONAL or VALIDATED. Git itself is not modified. Returns the ChangeSet, including its chg_ id, fingerprint, and open_conflicts on the intent.",
            json!({
                "agent_id": { "type": "string", "description": "Your agent id (agt_...). Must own the intent." },
                "intent_id": { "type": "string", "description": "The intent (int_...) this implementation fulfils." },
                "summary": { "type": "string", "minLength": 1, "description": "What the change does, in one or two sentences." },
                "files": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Changed file paths. Left empty, they are inferred from uncommitted changes only." },
                "symbols": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Code symbols added or changed. Left empty, they are inferred from uncommitted changes only, so list them for committed work." },
                "contracts": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Named interfaces or agreements this change affects, for example payment-provider." },
                "dependencies": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Intent ids (int_...) this change builds on, and the dependency list acceptance enforces. accept_changeset refuses with UNSATISFIED_DEPENDENCY unless each is accepted and its commit is in this change's Git history. Ids, not package names." },
                "tests": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "command": { "type": "string", "description": "The command you ran, for example cargo test." },
                            "status": { "type": "string", "description": "Its outcome as you observed it, for example passed or failed." },
                            "summary": { "type": "string", "description": "Optional short note on what ran or failed." }
                        },
                        "required": ["command", "status"],
                        "additionalProperties": false
                    },
                    "default": [],
                    "description": "Tests you ran yourself. Recorded as history only; acceptance relies on run_verification, not on this list."
                },
                "decisions": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": { "type": "string", "description": "The decision, for example Use a provider trait." },
                            "rationale": { "type": "string", "description": "Why you chose it." },
                            "alternatives": {
                                "type": "array",
                                "items": { "type": "string" },
                                "default": [],
                                "description": "Options you considered and rejected."
                            }
                        },
                        "required": ["title", "rationale"],
                        "additionalProperties": false
                    },
                    "default": [],
                    "description": "Design decisions a reviewer or later agent should know about."
                },
                "provenance": { "type": "object", "default": {}, "description": "Optional JSON object of your own context, such as a prompt or task reference. Foremerge adds Git provenance under provenance.git." },
                "git_ref": { "type": "string", "description": "Candidate commit. Omit it: it defaults to the worktree's HEAD, and acceptance rejects any other commit with STALE_CHANGESET." },
                "base_ref": {
                    "type": "string",
                    "minLength": 1,
                    "description": "True diff base when known (for example the fork point of this agent branch); defaults to the candidate commit's first parent."
                },
                "worktree": { "type": "string", "description": "Path of the Git worktree holding the change. Defaults to your registered worktree, then the server's working directory. Must belong to your registered repository." }
            }),
            &["agent_id", "intent_id", "summary"],
            false,
            false,
        ),
        tool(
            "publish_intent",
            "Publish intent",
            "Announce work you are about to do, and the scopes it will change, before editing any file meant for the repository, documents included. begin_work does this for you, then claims and starts. The intent is stored and compared against every other active intent. Returns the intent (with its int_ id), any conflicts detected immediately, warnings (for example no scopes declared, or a key that ends with an operation such as file:src/app.rs:modify), and related_work: active intents, your own others included, that may relate to yours. asserted: true is a collision both sides declared; the rest are candidates. Assess each related_work entry and call record_assessment before changing files, then claim_work and start_work. Publishing the same summary, scopes and depends_on again on the same task returns the active intent with a warning. Your own overlapping intents on one task raise no conflict, only a warning to discard one.",
            json!({
                "agent_id": { "type": "string", "description": "Your agent id (agt_...) from register_agent." },
                "task": { "type": "string", "minLength": 1, "description": "Short name of the task this belongs to, for example payments-provider. Intents with the same task text share one task record." },
                "summary": { "type": "string", "minLength": 1, "description": "What you are going to change, in one sentence." },
                "rationale": { "type": "string", "description": "Optional reason for the change." },
                "scopes": { "type": "array", "items": scope_claim.clone(), "default": [], "description": "Every scope this work will touch, each with the operation performed on it. Conflict detection relies on these, so declare them all." },
                "depends_on": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Intent ids (int_...) this work relies on. Each must exist, or the publish is refused with INVALID_INPUT naming every unknown id; a DISCARDED one is kept with a warning. It is not enforced: to make acceptance require them, also list them in dependencies when you finish." },
                "metadata": { "type": "object", "default": {}, "description": "Optional JSON object of extra context stored with the intent. Foremerge adds base_commit, your worktree HEAD, unless you set it." }
            }),
            &["agent_id", "task", "summary"],
            false,
            false,
        ),
        tool(
            "query_work",
            "Query active work",
            "Search intents by owner, status or scope, to answer questions like who is changing this symbol, or which work still has open conflicts. Read-only. Each result joins an intent to its agent, claims, latest ChangeSet, dependents and count of OPEN or COORDINATING conflicts, so it is long: pass a filter and a small limit. With no filters it returns intents of every status, finished ones included; open drops those. Use get_intent when you have an id.",
            json!({
                "agent_id": { "type": "string", "description": "Only intents owned by this agent (agt_...)." },
                "status": { "type": "string", "description": "Only intents in this lifecycle status: INTENT, CLAIMED, IN_PROGRESS, PROVISIONAL, VALIDATED, ACCEPTED, COMMITTED or DISCARDED. Case-insensitive." },
                "scope": {
                    "type": "object",
                    "properties": scope["properties"].clone(),
                    "required": ["kind", "key"],
                    "additionalProperties": false,
                    "description": "Intents that declared, or ever claimed, a matching scope. Symbols match loosely, on their last two :: segments."
                },
                "open": { "type": "boolean", "default": false, "description": "Only intents that are neither COMMITTED nor DISCARDED, applied before limit. Use with agent_id to list your own open work." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50, "description": "Maximum number of intents to return, from 1 to 500. Default 50." }
            }),
            &[],
            true,
            true,
        ),
        tool(
            "read_updates",
            "Read updates on your work",
            "Read what other agents changed around your open intents since a cursor: conflicts they created with your work, messages to you, your conflicts they settled, their assessments of your intents, and related intents accepted, landed or discarded. In a repository linked to Foremerge Cloud that covers conflicts, messages, approvals and resolutions from other machines. New entries also arrive with your other Foremerge calls; read here after a context summary (no after) or to page on. Read-only: pass next_cursor back as after; more says whether entries remain. Returns {entries, next_cursor, more}, oldest first; each entry has kind, summary, the ids involved and any text written.",
            json!({
                "agent_id": { "type": "string", "minLength": 1, "description": "Your agent id (agt_...)." },
                "after": { "type": "string", "description": "A next_cursor from an earlier read. Omit to read from your registration." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50, "description": "Most entries to return, 1 to 500." }
            }),
            &["agent_id"],
            true,
            true,
        ),
        tool(
            "record_assessment",
            "Record an assessment of related work",
            "Record what you concluded about one entry from related_work or others. Foremerge states which scopes overlap and how the declared operations relate; deciding what that means is yours. Call this once per related intent, before you change files. Each call appends a new assessment and changes no statuses: it does not open, resolve or dismiss conflicts. Act on the verdict with coordinate_with_agent, resolve_conflict or discard_work as needed. Only the intent's owner may assess it. Returns the stored assessment with its asm_ id. When the action is waiting and the intent you wait on is already waiting, directly or through others, on yours, the response also carries wait_cycle, naming every intent in the cycle: none of them will move until one records another action.",
            json!({
                "agent_id": { "type": "string", "minLength": 1, "description": "Your agent id (agt_...). Must own intent_id." },
                "intent_id": { "type": "string", "minLength": 1, "description": "Your intent (int_...) whose publish returned the related_work." },
                "related_intent_id": { "type": "string", "minLength": 1, "description": "The other intent (int_...) from the related_work entry you are assessing. It may belong to another agent or be one of your own." },
                "verdict": {
                    "type": "string",
                    "enum": ["conflicts", "compatible", "duplicate", "depends_on"],
                    "description": "conflicts: the two plans cannot both land as written. compatible: they can. duplicate: the same work twice. depends_on: yours needs theirs to land first."
                },
                "rationale": { "type": "string", "minLength": 1, "description": "Why you reached that verdict, specific enough for a later reader to check." },
                "action": {
                    "type": "string",
                    "enum": ["proceeding", "rescoping", "waiting", "abandoning"],
                    "description": "What you will do next. proceeding: continue as planned. rescoping: change your scopes first. waiting: hold until the other work lands. abandoning: drop your intent (then call discard_work)."
                }
            }),
            &[
                "agent_id",
                "intent_id",
                "related_intent_id",
                "verdict",
                "rationale",
                "action",
            ],
            false,
            false,
        ),
        tool(
            "record_commit",
            "Record integration commit",
            "Record where accepted work landed, after it was merged through Git or a pull request. Use it last, after accept_changeset and the merge. Refused with NOT_LANDED while only the branch you worked on holds the commit: leave accepted work as it is until merged, so others still see it. The commit must have the accepted commit in its history or, after a squash or rebase merge, hold every change the candidate made, checked path by path against their merge base; otherwise the call fails with TARGET_DIVERGED naming what is missing. On success it stores integration_commit, keeps accepted_commit, moves the ChangeSet to COMMITTED and returns it; provenance.integration.method says how containment was shown (ancestor or content). warnings may hint that added lines seem missing (dropped_lines) or that the commit names another intent (intent_trailer_mismatch): look before acting on one. Foremerge itself never merges or pushes.",
            json!({
                "changeset_id": { "type": "string", "minLength": 1, "description": "An ACCEPTED ChangeSet (chg_...)." },
                "git_ref": { "type": "string", "minLength": 1, "description": "The landed commit: a SHA or ref such as main, read in the ChangeSet's worktree." }
            }),
            &["changeset_id", "git_ref"],
            false,
            false,
        ),
        tool(
            "register_agent",
            "Register coding agent",
            "Register yourself as a participant and get the agent id every other write tool needs. begin_work does this for you. Every call creates a new agent record, even for a name already in use; a warning is returned when an active agent with the same name and worktree exists, because that record's intents cannot be claimed by the new one. Passing a worktree records its Git branch and head; it must be inside the repository this server is bound to, or it is rejected with INVALID_INPUT. Returns the agent, including its agt_ id, and any warnings.",
            json!({
                "name": { "type": "string", "minLength": 1, "description": "A readable name for this agent, for example payments-stripe." },
                "model": { "type": "string", "description": "Optional model identifier, for example the LLM you are running as." },
                "capabilities": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Optional skills or areas, for example rust or payments, shown to other agents." },
                "worktree": { "type": "string", "description": "Path to your Git worktree, inside the repository this server is bound to. Recommended." }
            }),
            &["name"],
            false,
            false,
        ),
        tool(
            "resolve_conflict",
            "Resolve a persisted conflict",
            "Record an audited resolution for a durable cfl_* conflict so blocked work can proceed. Over MCP only an agent whose intent is a party may resolve it, under its own agent id. On a local conflict Foremerge does not verify agreement, so either party can clear the gate alone: agree first with coordinate_with_agent. A Cloud-shared conflict between two owners also needs the other party's approval_ids. Use discard_work instead when one side drops its work. Resolving moves the conflict to RESOLVED, clearing the acceptance gate for both intents; it changes no code, and fails if the conflict is already resolved or dismissed. Returns the updated conflict.",
            json!({
                "conflict_id": { "type": "string", "pattern": "^cfl_", "description": "The conflict to resolve (cfl_...), from check_conflicts, publish_intent or status." },
                "agent_id": { "type": "string", "minLength": 1, "description": "Your agent id (agt_...). Your intent must be one of the conflict's two parties." },
                "resolution": { "type": "string", "minLength": 1, "description": "Short title for the agreed outcome, for example sequenced: provider abstraction lands first, or split scopes. No fixed vocabulary." },
                "rationale": { "type": "string", "minLength": 1, "description": "Why this resolves the clash. Must be non-empty; its content is not checked." },
                "coordination_message_ids": {
                    "type": "array",
                    "items": { "type": "string", "pattern": "^msg_[A-Za-z0-9_.-]+$", "maxLength": 128 },
                    "maxItems": 32,
                    "default": [],
                    "description": "Optional msg_ ids where the parties agreed, kept as provenance."
                },
                "approval_ids": {
                    "type": "array",
                    "items": { "type": "string", "pattern": "^apr_[A-Za-z0-9_.-]+$", "maxLength": 128 },
                    "maxItems": 1,
                    "default": [],
                    "description": "The other party's apr_ approval of these exact terms. Required for a Cloud-shared conflict between two owners."
                }
            }),
            &["conflict_id", "agent_id", "resolution", "rationale"],
            false,
            false,
        ),
        tool(
            "run_verification",
            "Run a trusted verification check",
            "Run one named check from the trusted Foremerge registry of this repository. finish_work does this for you; call it alone after publish_changeset. Raw commands are intentionally not accepted over MCP. Acceptance relies on this result, not on tests you report yourself. The command runs in the ChangeSet's worktree with the registry's timeout. The worktree must still match the fingerprint recorded at publication, and the check may create only generated files excluded from it, or the call fails with STALE_CHANGESET; excluded files left from an earlier run fail with CHECK_FAILED before it starts. A pass moves the ChangeSet to VALIDATED; a failure leaves or returns it to PROVISIONAL. Returns whether it passed, the exit code, captured stdout and stderr, the duration, and the fingerprint it ran against.",
            json!({
                "changeset_id": { "type": "string", "minLength": 1, "description": "The ChangeSet (chg_...) to verify. Must be PROVISIONAL or VALIDATED." },
                "check": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 64,
                    "pattern": "^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$",
                    "description": "Name of a check an operator registered with foremerge checks set, for example test. Unknown names are rejected."
                }
            }),
            &["changeset_id", "check"],
            false,
            false,
        ),
        tool(
            "start_work",
            "Start claimed work",
            "Mark your claimed intent as being implemented, immediately before you change files. begin_work does this for you when nothing else needs reading; otherwise call it once you have recorded an assessment of each overlap. It moves the intent from CLAIMED to IN_PROGRESS and fails in any other state, or if you do not own the intent. Returns the updated intent with open_conflicts, the count and ids of its OPEN or COORDINATING conflicts. Starting past a conflict whose other intent you have not assessed still works, but is recorded (intent.proceeded_past_findings), listed in status and named in warnings.",
            json!({
                "agent_id": { "type": "string", "minLength": 1, "description": "Your agent id (agt_...). Must own the intent." },
                "intent_id": { "type": "string", "minLength": 1, "description": "Your CLAIMED intent (int_...)." }
            }),
            &["agent_id", "intent_id"],
            false,
            false,
        ),
        tool(
            "status",
            "Read coordinator status",
            &format!(
                "Get the whole coordination picture in one call, taken from a single consistent read: active agents, intents grouped by lifecycle status, unexpired claims, the OPEN or COORDINATING conflicts someone can act on with both parties named, and ChangeSets grouped by status. Every count is complete, but each list stops at {STATUS_LIST_LIMIT} entries and says how many it left out; COMMITTED and DISCARDED intents are counted, not listed, and conflicts below HIGH between work that has stopped are counted, not listed. wait_cycles lists open intents that are each waiting on the other, the way a stalled negotiation shows up. Read-only and takes no arguments. Use it to orient at the start of a session or before choosing work; after a summary, read your own work back with query_work (agent_id, open), get_intent and read_updates. Use query_work to filter by agent, status or scope, and get_intent or get_changeset for full detail on one item, including each party's scopes."
            ),
            json!({}),
            &[],
            true,
            true,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    /// The kind description is all an MCP client sees of the vocabulary, so
    /// it must say something about every kind the enum offers.
    #[test]
    fn the_scope_kind_description_covers_every_kind() {
        for name in scope_kind_names() {
            assert!(
                SCOPE_KIND_DESCRIPTION.contains(name),
                "SCOPE_KIND_DESCRIPTION never mentions `{name}`"
            );
        }
        for schema in [scope_schema(), scope_claim_schema()] {
            assert_eq!(
                schema["properties"]["kind"]["enum"],
                json!(scope_kind_names())
            );
        }
    }

    /// Claude Code rejected every query_work and list_agents call while their
    /// array results were sent as structuredContent, which MCP defines as an object.
    #[test]
    fn structured_content_is_only_sent_for_object_results() {
        let object = tool_result(json!({ "id": "agt_1" }), false);
        assert_eq!(object["structuredContent"], json!({ "id": "agt_1" }));

        let array = tool_result(json!([{ "id": "int_1" }]), false);
        assert!(array.get("structuredContent").is_none(), "{array}");
        assert_eq!(array["isError"], false);
        let text = array["content"][0]["text"].as_str().expect("text content");
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            json!([{ "id": "int_1" }])
        );
    }

    #[test]
    fn a_bare_tool_name_is_answered_with_the_line_that_would_have_worked() {
        let hint = interactive_parse_hint("list_agents");
        // The pasteable line has to be a real request, not prose about one.
        let line = hint
            .lines()
            .find(|line| line.trim_start().starts_with('{'))
            .expect("hint offers a JSON-RPC line");
        let parsed: Value = serde_json::from_str(line.trim()).expect("the line is valid JSON");
        assert_eq!(parsed["method"], "tools/call");
        assert_eq!(parsed["params"]["name"], "list_agents");
    }

    #[test]
    fn every_catalog_tool_is_recognised_by_the_hint() {
        // Guards against the hint drifting as tools are added or renamed.
        for tool in tool_catalog() {
            let name = tool["name"].as_str().unwrap();
            assert!(
                interactive_parse_hint(name).contains("is a real tool"),
                "{name} was not recognised"
            );
        }
    }

    /// The previous version of this test only checked that the offered line was
    /// syntactically valid JSON, which it was, while being rejected at runtime
    /// for every tool that takes required arguments. Execute it instead.
    #[tokio::test]
    async fn every_line_the_hint_offers_actually_succeeds() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        for tool in tool_catalog() {
            let name = tool["name"].as_str().unwrap().to_string();
            let required = tool
                .get("inputSchema")
                .and_then(|schema| schema.get("required"))
                .and_then(Value::as_array)
                .map(|names| names.len())
                .unwrap_or(0);

            let hint = interactive_parse_hint(&name);
            let line = hint
                .lines()
                .find(|line| line.trim_start().starts_with('{'))
                .unwrap_or_else(|| panic!("{name}: hint offered no request at all"));
            let message: Value =
                serde_json::from_str(line.trim()).expect("the offered line is valid JSON");

            // A tools/call may only be offered when it needs no arguments.
            if message["method"] == "tools/call" {
                assert_eq!(
                    required, 0,
                    "{name} requires {required} argument(s) but was offered as a bare call"
                );
            }

            let response = handle_message(&service, message)
                .await
                .unwrap_or_else(|| panic!("{name}: no response"));
            assert!(
                response.get("error").is_none(),
                "{name}: offered line returned a protocol error: {response}"
            );
            assert!(
                !response["result"]["isError"].as_bool().unwrap_or(false),
                "{name}: offered line failed at runtime: {}",
                response["result"]["structuredContent"]
            );
        }
    }

    #[test]
    fn tools_needing_arguments_name_them_instead_of_offering_a_broken_call() {
        // publish_intent requires agent_id, task and summary.
        let hint = interactive_parse_hint("publish_intent");
        for field in ["agent_id", "task", "summary"] {
            assert!(hint.contains(field), "hint should name {field}:\n{hint}");
        }
        assert!(
            !hint.contains("tools/call"),
            "a tool needing arguments must not be offered as a call:\n{hint}"
        );
    }

    /// Agents choose and fill tools from these strings alone, and registries
    /// such as Glama grade servers on them, so an undocumented parameter is a
    /// regression even when the schema is otherwise valid.
    /// The two dependency fields are the ones whose descriptions were once
    /// written backwards, and prose presence alone cannot catch that. These
    /// say what `acceptance_enforces_changeset_dependencies_and_not_intent_depends_on`
    /// proves: acceptance enforces a ChangeSet's `dependencies`, and an
    /// intent's `depends_on` is checked for existence at publish but not
    /// enforced at acceptance.
    #[test]
    fn dependency_descriptions_match_what_acceptance_enforces() {
        let catalog = tool_catalog();
        let property = |tool: &str, field: &str| -> String {
            catalog
                .iter()
                .find(|entry| entry["name"] == tool)
                .unwrap_or_else(|| panic!("tool {tool}"))["inputSchema"]["properties"][field]
                ["description"]
                .as_str()
                .unwrap_or_else(|| panic!("{tool}.{field} description"))
                .to_string()
        };
        let enforced = property("publish_changeset", "dependencies");
        assert!(enforced.contains("UNSATISFIED_DEPENDENCY"), "{enforced}");
        assert!(enforced.contains("not package"), "{enforced}");
        let recorded = property("publish_intent", "depends_on");
        assert!(recorded.contains("not enforced"), "{recorded}");
        assert!(recorded.contains("must exist"), "{recorded}");
        assert!(recorded.contains("INVALID_INPUT"), "{recorded}");
        assert!(property("begin_work", "depends_on").contains("not enforced"));
        assert!(property("finish_work", "dependencies").contains("Not accepted until"));
        let accept = catalog
            .iter()
            .find(|entry| entry["name"] == "accept_changeset")
            .expect("accept_changeset")["description"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!accept.contains("depends_on"), "{accept}");
    }

    /// Many clients put the whole tool catalogue into the model's context on
    /// every session, so its size is a recurring token cost for every user.
    /// Descriptions grew from about 13 kB to about 31 kB when they were written
    /// out properly, which was deliberate. This budget exists so the next
    /// increase is deliberate too: raise it knowingly, never to make a test
    /// pass. It went from 36,000 to 40,000 for 1.0, by the maintainer's
    /// decision, once the frozen scope-kind definitions and the 1.0 tools
    /// (`mark_waiting` among them) outgrew it and the descriptions had been
    /// tightened where that lost no accuracy. It went to 41,000, again by the
    /// maintainer's decision, for `adopt_work` and the Cloud connector's two
    /// approval tools, after `resolve_conflict` was tightened. It went to
    /// 43,000, by the maintainer's decision again, for `read_updates`.
    #[test]
    fn the_tool_catalogue_stays_within_its_context_budget() {
        const BUDGET_BYTES: usize = 43_000;
        let size = serde_json::to_string(&Value::Array(tool_catalog()))
            .expect("serialize the catalogue")
            .len();
        assert!(
            size <= BUDGET_BYTES,
            "tools/list is {size} bytes, over the {BUDGET_BYTES}-byte budget; tighten descriptions or raise the budget on purpose"
        );
    }

    #[test]
    fn every_tool_parameter_is_described() {
        fn undocumented(tool: &str, path: &str, properties: &Value, missing: &mut Vec<String>) {
            for (name, schema) in properties.as_object().into_iter().flatten() {
                let here = format!("{path}.{name}");
                let described = schema
                    .get("description")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty());
                if !described {
                    missing.push(format!("{tool}: {here}"));
                }
                if let Some(nested) = schema.get("properties") {
                    undocumented(tool, &here, nested, missing);
                }
                if let Some(nested) = schema
                    .get("items")
                    .and_then(|items| items.get("properties"))
                {
                    undocumented(tool, &format!("{here}[]"), nested, missing);
                }
            }
        }
        let mut missing = Vec::new();
        for tool in tool_catalog() {
            let name = tool["name"].as_str().unwrap();
            undocumented(name, "", &tool["inputSchema"]["properties"], &mut missing);
        }
        assert!(
            missing.is_empty(),
            "undocumented parameters:\n{}",
            missing.join("\n")
        );
    }

    #[test]
    fn unrecognised_input_is_pointed_at_the_command_line_interface() {
        let hint = interactive_parse_hint("hello");
        assert!(hint.contains("foremerge --help"));
        assert!(!hint.contains("is a real tool"));
    }

    #[test]
    fn terminal_guidance_carries_no_em_dashes() {
        assert!(!INTERACTIVE_NOTICE.contains('\u{2014}'));
        assert!(!interactive_parse_hint("list_agents").contains('\u{2014}'));
        assert!(!interactive_parse_hint("hello").contains('\u{2014}'));
    }

    /// The skill calls its list the complete lifecycle surface, and it is what
    /// an agent reads when its client loads tool schemas on demand. A tool left
    /// out there is one that agent may never look for.
    #[test]
    fn the_skill_lists_every_tool_and_no_other() {
        let section = crate::integrations::SKILL_CONTENT
            .split_once("\n## MCP tools\n")
            .expect("the skill has an MCP tools section")
            .1;
        let mut listed = section
            .lines()
            .filter(|line| line.starts_with("- "))
            .flat_map(|line| line.split('`').skip(1).step_by(2))
            .map(str::to_string)
            .collect::<Vec<_>>();
        listed.sort();
        let mut catalog = tool_catalog()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        catalog.sort();
        assert_eq!(listed, catalog);
    }

    #[tokio::test]
    async fn lists_the_complete_lifecycle_tools_in_deterministic_order() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let response = handle_message(
            &service,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
        )
        .await
        .unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        let names = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec![
                "accept_changeset",
                "adopt_work",
                "approve_conflict_resolution",
                "begin_work",
                "check_conflicts",
                "claim_work",
                "coordinate_with_agent",
                "discard_work",
                "finish_work",
                "get_changeset",
                "get_intent",
                "list_agents",
                "list_conflict_approvals",
                "mark_waiting",
                "publish_changeset",
                "publish_intent",
                "query_work",
                "read_updates",
                "record_assessment",
                "record_commit",
                "register_agent",
                "resolve_conflict",
                "run_verification",
                "start_work",
                "status",
            ]
        );
        let named = |name: &str| {
            tools
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap_or_else(|| panic!("missing tool {name}"))
        };
        assert!(tools.iter().all(|tool| tool.get("outputSchema").is_none()));
        assert_eq!(
            named("check_conflicts")["annotations"]["readOnlyHint"],
            true
        );
        assert_eq!(
            named("check_conflicts")["annotations"]["idempotentHint"],
            false
        );
        // Claude Code drops a tool whose input schema has a root anyOf,
        // oneOf or allOf, so a combinator there would hide the tool.
        for tool in tools {
            for keyword in ["anyOf", "oneOf", "allOf"] {
                assert!(
                    tool["inputSchema"].get(keyword).is_none(),
                    "{} has a root {keyword}",
                    tool["name"]
                );
            }
        }
        assert_eq!(
            named("publish_changeset")["inputSchema"]["properties"]["tests"]["items"]["required"],
            json!(["command", "status"])
        );
        assert_eq!(
            named("publish_changeset")["inputSchema"]["properties"]["decisions"]["items"]["required"],
            json!(["title", "rationale"])
        );
        assert_eq!(
            named("discard_work")["annotations"]["destructiveHint"],
            true
        );
        // Adoption takes another agent's work and releases its claims, so a
        // client that confirms destructive calls should confirm this one.
        assert_eq!(named("adopt_work")["annotations"]["destructiveHint"], true);
        for name in [
            "get_changeset",
            "get_intent",
            "list_agents",
            "query_work",
            "read_updates",
            "status",
        ] {
            assert_eq!(named(name)["annotations"]["readOnlyHint"], true);
            assert_eq!(named(name)["annotations"]["idempotentHint"], true);
        }
        assert!(
            named("run_verification")["inputSchema"]["properties"]
                .get("command")
                .is_none()
        );
        assert_eq!(
            named("run_verification")["inputSchema"]["properties"]["check"]["type"],
            "string"
        );
        assert_eq!(
            named("run_verification")["inputSchema"]["properties"]["check"]["pattern"],
            "^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$"
        );
    }

    #[tokio::test]
    async fn supports_legacy_initialize_and_direct_stateless_calls() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let initialized = handle_message(
            &service,
            json!({
                "jsonrpc": "2.0",
                "id": "init",
                "method": "initialize",
                "params": { "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }
            }),
        )
        .await
        .unwrap();
        assert_eq!(initialized["result"]["protocolVersion"], LEGACY_PROTOCOL);

        let registered = handle_message(
            &service,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "register_agent", "arguments": { "name": "mcp-agent", "model": "test" } }
            }),
        )
        .await
        .unwrap();
        assert_eq!(registered["result"]["isError"], false);
        assert!(
            registered["result"]["structuredContent"]["id"]
                .as_str()
                .unwrap()
                .starts_with("agt_")
        );
    }

    #[tokio::test]
    async fn mark_waiting_marks_and_resumes_finished_work() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let call = |name: &str, arguments: Value| {
            let service = service.clone();
            let name = name.to_string();
            async move {
                handle_message(
                    &service,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "tools/call",
                        "params": { "name": name, "arguments": arguments }
                    }),
                )
                .await
                .unwrap()["result"]
                    .clone()
            }
        };
        let agent = call("register_agent", json!({ "name": "reviewed" })).await;
        let agent_id = agent["structuredContent"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let intent = call(
            "publish_intent",
            json!({
                "agent_id": agent_id,
                "task": "reviewed",
                "summary": "Tune the voice loop",
                "scopes": [{ "kind": "file", "key": "src/voice.rs", "operation": "modify" }]
            }),
        )
        .await;
        let intent_id = intent["structuredContent"]["intent"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let claimed = call(
            "claim_work",
            json!({
                "agent_id": agent_id,
                "intent_id": intent_id,
                "scopes": [{ "kind": "file", "key": "src/voice.rs" }]
            }),
        )
        .await;
        assert_eq!(claimed["isError"], false, "{claimed}");
        call(
            "start_work",
            json!({ "agent_id": agent_id, "intent_id": intent_id }),
        )
        .await;

        let missing_reason = call(
            "mark_waiting",
            json!({ "agent_id": agent_id, "intent_id": intent_id }),
        )
        .await;
        assert_eq!(missing_reason["isError"], true, "{missing_reason}");
        assert!(
            missing_reason["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("INVALID_INPUT")
        );

        let marked = call(
            "mark_waiting",
            json!({ "agent_id": agent_id, "intent_id": intent_id, "reason": "human commit" }),
        )
        .await;
        assert_eq!(marked["isError"], false, "{marked}");
        assert_eq!(
            marked["structuredContent"]["waiting_on_human"]["reason"],
            "human commit"
        );
        let shown = call("get_intent", json!({ "id": intent_id })).await;
        assert_eq!(
            shown["structuredContent"]["waiting_on_human"]["source"],
            "marked"
        );

        let resumed = call(
            "mark_waiting",
            json!({ "agent_id": agent_id, "intent_id": intent_id, "waiting": false }),
        )
        .await;
        assert_eq!(resumed["isError"], false, "{resumed}");
        assert!(
            resumed["structuredContent"]
                .get("waiting_on_human")
                .is_none()
        );
    }

    fn initialize_request(protocol_version: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": protocol_version,
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" }
            }
        })
    }

    /// The schema no longer says that check_conflicts needs intent_id or
    /// intent, so the server must still refuse a call that sends neither.
    #[tokio::test]
    async fn check_conflicts_without_intent_id_or_intent_is_refused() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let response = handle_message(
            &service,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "check_conflicts", "arguments": { "scopes": [] } }
            }),
        )
        .await
        .expect("MCP tool response");
        assert_eq!(response["result"]["isError"], true, "{response}");
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("INVALID_INPUT") && text.contains("intent_id or intent"),
            "{response}"
        );
    }

    #[tokio::test]
    async fn initialize_answers_each_servable_revision_with_that_revision() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let unavailable = unsupported_schema();
        for backend in [Backend::Ready(&service), Backend::Unavailable(&unavailable)] {
            for requested in LEGACY_PROTOCOLS {
                let initialized = respond(backend, initialize_request(json!(requested)))
                    .await
                    .unwrap();
                assert_eq!(
                    initialized["result"]["protocolVersion"], requested,
                    "{initialized}"
                );
            }
        }
    }

    /// `2026-07-28` is the case that matters: echoing it is how the server once
    /// claimed a revision it could not hold up.
    #[tokio::test]
    async fn initialize_answers_anything_else_with_the_newest_legacy_revision() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        for requested in [
            json!(MODERN_PROTOCOL),
            json!("2024-10-07"),
            json!("2099-01-01"),
            json!(" 2025-06-18"),
            json!(""),
            json!(20241105),
            Value::Null,
        ] {
            let initialized = respond(
                Backend::Ready(&service),
                initialize_request(requested.clone()),
            )
            .await
            .unwrap();
            assert_eq!(
                initialized["result"]["protocolVersion"], LEGACY_PROTOCOL,
                "asked for {requested}: {initialized}"
            );
        }
    }

    #[tokio::test]
    async fn a_batch_is_answered_entry_by_entry_and_notifications_get_nothing() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let answered = handle_message(
            &service,
            json!([
                { "jsonrpc": "2.0", "method": "notifications/initialized" },
                { "jsonrpc": "2.0", "id": "a", "method": "ping" },
                { "jsonrpc": "2.0", "id": 3, "method": "no/such/method" },
                initialize_request(json!("2025-03-26"))
            ]),
        )
        .await
        .unwrap();
        let responses = answered.as_array().expect("a batch answers with an array");
        assert_eq!(responses.len(), 3, "{answered}");
        assert_eq!(responses[0]["id"], "a");
        assert_eq!(responses[1]["error"]["code"], -32601);
        assert_eq!(responses[2]["error"]["code"], -32600);

        let only_notifications = handle_message(
            &service,
            json!([{ "jsonrpc": "2.0", "method": "notifications/initialized" }]),
        )
        .await;
        assert!(only_notifications.is_none());
        let empty = handle_message(&service, json!([])).await.unwrap();
        assert_eq!(empty["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn an_invalid_request_is_answered_with_invalid_request_alone_or_in_a_batch() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        // (message, the id the answer must carry)
        let cases = [
            (json!({}), Value::Null),
            (json!({ "foo": "boo" }), Value::Null),
            (json!(42), Value::Null),
            (json!("ping"), Value::Null),
            (json!({ "id": 1, "method": "ping" }), json!(1)),
            (
                json!({ "jsonrpc": "1.0", "id": "x", "method": "ping" }),
                json!("x"),
            ),
            (
                json!({ "jsonrpc": 2.0, "id": 2, "method": "ping" }),
                json!(2),
            ),
            (json!({ "jsonrpc": "2.0", "id": 3 }), json!(3)),
            (json!({ "jsonrpc": "2.0", "id": 4, "method": 7 }), json!(4)),
            (
                json!({ "jsonrpc": "2.0", "id": 5, "method": "ping", "params": "bar" }),
                json!(5),
            ),
            (
                json!({ "jsonrpc": "2.0", "id": { "nested": 1 }, "method": "ping" }),
                Value::Null,
            ),
            (
                json!({ "jsonrpc": "2.0", "id": true, "method": "ping" }),
                Value::Null,
            ),
            (
                json!({ "jsonrpc": "1.0", "method": "notifications/initialized" }),
                Value::Null,
            ),
        ];
        for (message, id) in cases {
            let alone = handle_message(&service, message.clone()).await;
            let alone = alone.unwrap_or_else(|| panic!("{message} went unanswered"));
            assert_eq!(alone["error"]["code"], -32600, "{message}: {alone}");
            assert_eq!(alone["id"], id, "{message}: {alone}");

            let batch = handle_message(&service, json!([message.clone()]))
                .await
                .unwrap_or_else(|| panic!("[{message}] went unanswered"));
            assert_eq!(batch, json!([alone]), "[{message}]");
        }

        // Valid requests and notifications are unaffected, `null` and array
        // `params` included.
        let ping = handle_message(
            &service,
            json!({ "jsonrpc": "2.0", "id": null, "method": "ping", "params": [] }),
        )
        .await
        .unwrap();
        assert!(ping["result"].is_object(), "{ping}");
        let notification = handle_message(
            &service,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;
        assert!(notification.is_none());
    }

    const LEDGER: &str = "/repo/.git/foremerge/state.sqlite3";

    fn unsupported_schema() -> StoreUnavailable {
        StoreUnavailable::new(
            "UNSUPPORTED_SCHEMA",
            "UNSUPPORTED_SCHEMA: database schema 10 is newer than this build supports (9); upgrade Foremerge to open it",
            Path::new(LEDGER),
        )
    }

    #[tokio::test]
    async fn a_working_store_keeps_the_lifecycle_instructions() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let initialized = handle_message(
            &service,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        )
        .await
        .unwrap();
        assert_eq!(initialized["result"]["instructions"], INSTRUCTIONS);
    }

    #[tokio::test]
    async fn an_unavailable_store_still_completes_the_handshake_and_lists_every_tool() {
        let unavailable = unsupported_schema();
        let backend = Backend::Unavailable(&unavailable);
        let initialized = respond(
            backend,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2026-07-28", "capabilities": {} }
            }),
        )
        .await
        .unwrap();
        // Asked for a revision this server does not speak, it still answers
        // with the one it does.
        assert_eq!(initialized["result"]["protocolVersion"], LEGACY_PROTOCOL);
        assert_eq!(initialized["result"]["serverInfo"]["name"], "foremerge");
        let instructions = initialized["result"]["instructions"].as_str().unwrap();
        assert!(
            instructions.starts_with(
                "Foremerge unavailable: UNSUPPORTED_SCHEMA: database schema 10 is newer than this build supports (9); upgrade Foremerge to open it. "
            ),
            "{instructions}"
        );
        assert!(instructions.contains(LEDGER), "{instructions}");
        assert!(
            instructions.contains("restart the client session"),
            "{instructions}"
        );
        assert!(
            instructions.contains(UNAVAILABLE_GUIDANCE),
            "{instructions}"
        );
        assert!(!instructions.contains('\u{2014}'), "{instructions}");

        let ping = respond(
            backend,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
        )
        .await
        .unwrap();
        assert!(ping.get("error").is_none(), "{ping}");

        let listed = respond(
            backend,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }),
        )
        .await
        .unwrap();
        assert_eq!(listed["result"]["tools"], Value::Array(tool_catalog()));
    }

    /// The per-request `_meta` a 2026-07-28 client sends.
    fn modern_meta() -> Value {
        json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "modern", "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": {}
        })
    }

    fn modern(id: u64, method: &str, mut params: Value) -> Value {
        params["_meta"] = modern_meta();
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    #[test]
    fn the_era_is_told_from_the_protocol_version_in_meta() {
        let with_meta = |meta: Value| json!({ "_meta": meta });
        assert_eq!(era("tools/list", &json!({})), Ok(Era::Legacy));
        assert_eq!(
            era("tools/list", &with_meta(json!({ "progressToken": 1 }))),
            Ok(Era::Legacy)
        );
        assert_eq!(
            era("tools/list", &with_meta(modern_meta())),
            Ok(Era::Modern)
        );
        // A client retrying with the legacy entry from `supported` is served
        // under the revision it named.
        let mut legacy = modern_meta();
        legacy[PROTOCOL_VERSION_KEY] = json!(LEGACY_PROTOCOL);
        assert_eq!(era("tools/list", &with_meta(legacy)), Ok(Era::Legacy));

        let mut future = modern_meta();
        future[PROTOCOL_VERSION_KEY] = json!("2099-01-01");
        assert_eq!(
            era("tools/list", &with_meta(future.clone())),
            Err(Refusal::Unsupported("2099-01-01".to_string()))
        );
        let mut incomplete = modern_meta();
        incomplete
            .as_object_mut()
            .unwrap()
            .remove(CLIENT_CAPABILITIES_KEY);
        assert!(matches!(
            era("tools/list", &with_meta(incomplete.clone())),
            Err(Refusal::Malformed(_))
        ));
        let mut mistyped = modern_meta();
        mistyped[PROTOCOL_VERSION_KEY] = json!(20260728);
        assert!(matches!(
            era("tools/list", &with_meta(mistyped)),
            Err(Refusal::Malformed(_))
        ));
        let mut nameless = modern_meta();
        nameless[CLIENT_INFO_KEY] = json!({ "version": "1" });
        assert!(matches!(
            era("tools/list", &with_meta(nameless)),
            Err(Refusal::Malformed(_))
        ));

        // `initialize` stays the legacy handshake unless the envelope is a
        // complete modern one.
        for meta in [future, incomplete] {
            assert_eq!(era("initialize", &with_meta(meta)), Ok(Era::Legacy));
        }
        assert_eq!(
            era("initialize", &with_meta(modern_meta())),
            Ok(Era::Modern)
        );
        // `server/discover` exists only in the modern revision.
        assert!(matches!(
            era("server/discover", &json!({})),
            Err(Refusal::Malformed(_))
        ));
    }

    #[tokio::test]
    async fn server_discover_names_both_revisions_with_caching_hints() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let discovered = handle_message(&service, modern(1, "server/discover", json!({})))
            .await
            .unwrap();
        let result = &discovered["result"];
        assert_eq!(result["resultType"], "complete", "{discovered}");
        assert_eq!(
            result["supportedVersions"],
            json!(["2026-07-28", "2025-11-25"])
        );
        assert_eq!(result["capabilities"], capabilities());
        assert_eq!(result["instructions"], INSTRUCTIONS);
        assert_eq!(
            result["_meta"]["io.modelcontextprotocol/serverInfo"],
            server_info()
        );
        assert_eq!(result["ttlMs"], CATALOG_TTL_MS);
        assert_eq!(result["cacheScope"], "private");

        let listed = handle_message(&service, modern(2, "tools/list", json!({})))
            .await
            .unwrap();
        assert_eq!(listed["result"]["resultType"], "complete");
        assert_eq!(listed["result"]["ttlMs"], CATALOG_TTL_MS);
        assert_eq!(listed["result"]["cacheScope"], "public");
        assert_eq!(listed["result"]["tools"], Value::Array(tool_catalog()));

        let called = handle_message(
            &service,
            modern(
                3,
                "tools/call",
                json!({ "name": "register_agent", "arguments": { "name": "modern-agent", "model": "test" } }),
            ),
        )
        .await
        .unwrap();
        assert_eq!(called["result"]["resultType"], "complete", "{called}");
        assert_eq!(called["result"]["isError"], false, "{called}");

        // Removed in the modern revision, and still there for a legacy one.
        for method in ["ping", "initialize"] {
            let refused = handle_message(&service, modern(4, method, json!({})))
                .await
                .unwrap();
            assert_eq!(refused["error"]["code"], -32601, "{method}: {refused}");
        }
        let legacy_ping = handle_message(
            &service,
            json!({ "jsonrpc": "2.0", "id": 5, "method": "ping" }),
        )
        .await
        .unwrap();
        assert!(legacy_ping.get("error").is_none(), "{legacy_ping}");
        assert!(legacy_ping["result"].get("resultType").is_none());
    }

    #[tokio::test]
    async fn an_unsupported_revision_is_refused_with_the_supported_list() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let mut request = modern(1, "tools/list", json!({}));
        request["params"]["_meta"][PROTOCOL_VERSION_KEY] = json!("2099-01-01");
        let refused = handle_message(&service, request).await.unwrap();
        assert_eq!(
            refused["error"],
            json!({
                "code": -32022,
                "message": "Unsupported protocol version",
                "data": { "supported": ["2026-07-28", "2025-11-25"], "requested": "2099-01-01" }
            }),
            "{refused}"
        );
    }

    /// A dual-era client, one that speaks both revisions, probes
    /// `server/discover` first and falls back to the `initialize` handshake on
    /// any error that is not a recognized modern one. A probe missing the
    /// required client capabilities is malformed, so it is refused, and the
    /// fallback still reaches a working handshake.
    #[tokio::test]
    async fn a_malformed_discovery_probe_is_refused_and_the_handshake_still_works() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let probe = handle_message(
            &service,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "server/discover",
                "params": { "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": { "name": "modern", "version": "1" }
                }}
            }),
        )
        .await
        .unwrap();
        assert_eq!(probe["error"]["code"], -32602, "{probe}");
        assert!(probe.get("result").is_none(), "{probe}");

        // The fallback then works, and names the legacy revision rather than
        // the client's.
        let initialized = handle_message(
            &service,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": { "protocolVersion": "2026-07-28", "capabilities": {} }
            }),
        )
        .await
        .unwrap();
        assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
    }

    /// Every JSON-RPC error this server sends has exactly the three members a
    /// JSON-RPC 2.0 error response may have, in both eras. The refused
    /// discovery probe matters most: an extra member made the official
    /// TypeScript client ignore the refusal and wait out its probe timeout.
    #[tokio::test]
    async fn every_error_response_is_a_strict_json_rpc_envelope() {
        let assert_strict = |response: &Value| {
            let object = response.as_object().expect("a response object");
            let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(keys, ["error", "id", "jsonrpc"], "{response}");
            let mut error_keys: Vec<&str> = response["error"]
                .as_object()
                .expect("an error object")
                .keys()
                .map(String::as_str)
                .collect();
            error_keys.sort_unstable();
            // `data` belongs inside `error`, and only the unsupported-version
            // error carries it.
            if response["error"]["code"] == UNSUPPORTED_PROTOCOL_VERSION {
                assert_eq!(error_keys, ["code", "data", "message"], "{response}");
            } else {
                assert_eq!(error_keys, ["code", "message"], "{response}");
            }
        };
        let mut unsupported = modern(9, "tools/list", json!({}));
        unsupported["params"]["_meta"][PROTOCOL_VERSION_KEY] = json!("2099-01-01");
        let service = Foremerge::new(Store::in_memory().unwrap());
        let unavailable = unsupported_schema();
        for backend in [Backend::Ready(&service), Backend::Unavailable(&unavailable)] {
            for request in [
                json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {} }),
                json!({ "jsonrpc": "2.0", "id": 2, "method": "no/such/method" }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": { "name": "no_such_tool", "arguments": {} }
                }),
                json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {} }),
                modern(5, "ping", json!({})),
                modern(6, "initialize", json!({})),
                modern(7, "tools/call", json!({ "name": "no_such_tool" })),
                json!({
                    "jsonrpc": "2.0",
                    "id": 8,
                    "method": "server/discover",
                    "params": { "_meta": { PROTOCOL_VERSION_KEY: MODERN_PROTOCOL } }
                }),
                unsupported.clone(),
            ] {
                let response = respond(backend, request).await.expect("a response");
                assert_strict(&response);
            }
        }
        // The parse-error path builds its response with the same function.
        assert_strict(&jsonrpc_error(Value::Null, -32700, "parse error"));
    }

    /// Discovery does not depend on the store. A server that cannot open its
    /// ledger answers a modern client as it answers a legacy one, with the
    /// reason in the instructions, and marks that answer stale at once.
    #[tokio::test]
    async fn discovery_while_the_store_is_unavailable_carries_the_reason() {
        let unavailable = unsupported_schema();
        let backend = Backend::Unavailable(&unavailable);
        let discovered = respond(backend, modern(1, "server/discover", json!({})))
            .await
            .unwrap();
        let result = &discovered["result"];
        assert_eq!(result["resultType"], "complete", "{discovered}");
        assert_eq!(
            result["supportedVersions"],
            json!(SUPPORTED_PROTOCOLS),
            "{discovered}"
        );
        assert_eq!(result["instructions"], unavailable.instructions());
        assert_eq!(result["ttlMs"], 0, "{discovered}");
        let called = respond(
            backend,
            modern(
                2,
                "tools/call",
                json!({ "name": "status", "arguments": {} }),
            ),
        )
        .await
        .unwrap();
        assert_eq!(called["result"]["resultType"], "complete", "{called}");
        assert_eq!(called["result"]["isError"], true, "{called}");
        assert_eq!(
            called["result"]["structuredContent"]["code"], "UNSUPPORTED_SCHEMA",
            "{called}"
        );

        // A probe without the envelope is refused, and the legacy handshake
        // still works.
        let probe = respond(
            backend,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "server/discover", "params": {} }),
        )
        .await
        .unwrap();
        assert_eq!(probe["error"]["code"], -32602, "{probe}");
        let initialized = respond(
            backend,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {} }),
        )
        .await
        .unwrap();
        // No protocolVersion requested at all, as a legacy client may send.
        assert_eq!(initialized["result"]["protocolVersion"], LEGACY_PROTOCOL);
        assert!(
            initialized["result"]["instructions"]
                .as_str()
                .is_some_and(|text| text.starts_with("Foremerge unavailable:")),
            "{initialized}"
        );
    }

    #[tokio::test]
    async fn outside_a_repository_the_handshake_names_no_ledger_and_the_way_in() {
        let unavailable = StoreUnavailable::without_repository(
            NOT_A_REPOSITORY,
            "NOT_A_REPOSITORY: no Git repository at /home/user; start the client inside a repository",
        );
        let backend = Backend::Unavailable(&unavailable);
        let initialized = respond(
            backend,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        )
        .await
        .unwrap();
        let instructions = initialized["result"]["instructions"].as_str().unwrap();
        assert!(
            instructions.starts_with("Foremerge unavailable: NOT_A_REPOSITORY:"),
            "{instructions}"
        );
        // There is no ledger, so the instructions must not claim one failed to
        // open, and the remedy is starting in, or pointing at, a repository.
        assert!(
            !instructions.contains("could not open the coordination ledger"),
            "{instructions}"
        );
        assert!(
            instructions.contains("could not resolve a Git repository"),
            "{instructions}"
        );
        assert!(instructions.contains("--cwd"), "{instructions}");

        let listed = respond(
            backend,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
        )
        .await
        .unwrap();
        assert_eq!(listed["result"]["tools"], Value::Array(tool_catalog()));

        let refused = respond(
            backend,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "status", "arguments": {} }
            }),
        )
        .await
        .unwrap();
        let error = &refused["result"]["structuredContent"];
        assert_eq!(refused["result"]["isError"], true, "{refused}");
        assert_eq!(error["code"], NOT_A_REPOSITORY, "{refused}");
        assert_eq!(error["database"], Value::Null, "{refused}");
        assert_eq!(
            error["remedy"],
            remedy(NOT_A_REPOSITORY, false),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn every_tool_answers_with_the_reason_while_the_store_is_unavailable() {
        let unavailable = unsupported_schema();
        let backend = Backend::Unavailable(&unavailable);
        for tool in tool_catalog() {
            let name = tool["name"].as_str().unwrap();
            let response = respond(
                backend,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": name, "arguments": {} }
                }),
            )
            .await
            .unwrap();
            assert_eq!(response["result"]["isError"], true, "{name}: {response}");
            let error = &response["result"]["structuredContent"];
            assert_eq!(error["code"], "UNSUPPORTED_SCHEMA", "{name}: {response}");
            assert_eq!(error["message"], unavailable.message, "{name}: {response}");
            assert_eq!(
                error["error"],
                format!("Foremerge unavailable: {}", unavailable.message),
                "{name}: {response}"
            );
            assert_eq!(error["database"], LEDGER, "{name}: {response}");
            assert_eq!(
                error["guidance"], UNAVAILABLE_GUIDANCE,
                "{name}: {response}"
            );
            assert!(
                error["remedy"]
                    .as_str()
                    .is_some_and(|remedy| remedy.contains("supports the ledger's schema")),
                "{name}: {response}"
            );
        }

        // An unknown tool is still a protocol error, as with a working store.
        let unknown = respond(
            backend,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "no_such_tool", "arguments": {} }
            }),
        )
        .await
        .unwrap();
        assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    }

    #[test]
    fn a_store_that_fails_for_another_reason_points_at_doctor() {
        let unavailable = StoreUnavailable::new(
            "ERROR",
            "open SQLite database: unable to open database file.",
            Path::new(LEDGER),
        );
        assert!(
            unavailable.remedy.contains("foremerge doctor"),
            "{}",
            unavailable.remedy
        );
        let instructions = unavailable.instructions();
        assert!(
            instructions
                .starts_with("Foremerge unavailable: open SQLite database: unable to open database file. The server"),
            "{instructions}"
        );
        assert!(!instructions.contains('\u{2014}'), "{instructions}");
    }

    // I-074: an unavailable server tries the store again.

    fn not_initialized() -> StoreUnavailable {
        StoreUnavailable::new(
            "NOT_INITIALIZED",
            "NOT_INITIALIZED: Foremerge is not initialized in /repo; run `foremerge init` there to coordinate its agents",
            Path::new(LEDGER),
        )
    }

    /// A `reopen` that hands `open` the number of the attempt, counting from
    /// one, and the count of attempts so far.
    fn counted(
        open: impl Fn(usize) -> Result<Foremerge, StoreUnavailable> + Send + Sync + 'static,
    ) -> (Reopen, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let reopen: Reopen = Arc::new(move || open(counter.fetch_add(1, Ordering::SeqCst) + 1));
        (reopen, attempts)
    }

    fn attempts(counter: &std::sync::atomic::AtomicUsize) -> usize {
        counter.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn retrying(failure: StoreUnavailable, reopen: Reopen, pacing: Pacing) -> State {
        State::Unavailable(Box::new(Recovery::new(failure, reopen, pacing)))
    }

    /// Answer one message as the stdio loop does.
    async fn serve(state: &mut State, message: Value) -> Value {
        state.prepare(&message).await;
        dispatch(state.backend(), message)
            .await
            .expect("a response")
    }

    /// Every request may try the store, and the wait is long enough for any
    /// in-memory open.
    const EAGER: Pacing = Pacing {
        interval: Duration::ZERO,
        wait: Duration::from_secs(10),
    };

    #[tokio::test]
    async fn an_unavailable_server_becomes_ready_once_the_store_opens_in_both_eras() {
        // The same requests in each era: a legacy session, and modern
        // per-request envelopes.
        let request = |modern_era: bool, id: u64, method: &str, params: Value| {
            if modern_era {
                modern(id, method, params)
            } else {
                json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
            }
        };
        for modern_era in [false, true] {
            let (reopen, counter) = counted(|attempt| match attempt {
                1 => Err(unsupported_schema()),
                _ => Ok(Foremerge::new(Store::in_memory().unwrap())),
            });
            let mut state = retrying(not_initialized(), reopen, EAGER);

            // The catalog does not depend on the store, so it tries nothing.
            let listed = serve(&mut state, request(modern_era, 1, "tools/list", json!({}))).await;
            assert_eq!(listed["result"]["tools"], Value::Array(tool_catalog()));
            assert_eq!(attempts(&counter), 0, "tools/list must not try the store");

            // A failed attempt is answered with its own reason, not the
            // startup one.
            let status = json!({ "name": "status", "arguments": {} });
            let refused = serve(
                &mut state,
                request(modern_era, 2, "tools/call", status.clone()),
            )
            .await;
            assert_eq!(refused["result"]["isError"], true, "{refused}");
            assert_eq!(
                refused["result"]["structuredContent"]["code"], "UNSUPPORTED_SCHEMA",
                "{refused}"
            );
            assert_eq!(attempts(&counter), 1);

            // The next attempt opens it, and this very call is served.
            let registered = serve(
                &mut state,
                request(
                    modern_era,
                    3,
                    "tools/call",
                    json!({ "name": "register_agent", "arguments": { "name": "late", "model": "test" } }),
                ),
            )
            .await;
            assert_eq!(registered["result"]["isError"], false, "{registered}");
            assert!(matches!(state, State::Ready(_)));

            // From then on it is a ready server, and it never tries again.
            let served = serve(&mut state, request(modern_era, 4, "tools/call", status)).await;
            assert_eq!(served["result"]["isError"], false, "{served}");
            assert_eq!(
                served["result"]["structuredContent"]["agents"][0]["name"], "late",
                "{served}"
            );
            let instructions = if modern_era {
                let discovered =
                    serve(&mut state, request(true, 5, "server/discover", json!({}))).await;
                assert_eq!(
                    discovered["result"]["ttlMs"], CATALOG_TTL_MS,
                    "{discovered}"
                );
                discovered["result"]["instructions"].clone()
            } else {
                serve(&mut state, request(false, 5, "initialize", json!({}))).await["result"]
                    ["instructions"]
                    .clone()
            };
            assert_eq!(instructions, INSTRUCTIONS);
            assert_eq!(attempts(&counter), 2, "a ready server never reopens");
        }
    }

    #[tokio::test]
    async fn a_retrying_server_says_it_recovers_without_a_restart() {
        let (reopen, _) = counted(|_| Err(not_initialized()));
        let mut state = retrying(not_initialized(), reopen, EAGER);
        let initialized = serve(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        )
        .await;
        let instructions = initialized["result"]["instructions"].as_str().unwrap();
        assert!(
            instructions.starts_with("Foremerge unavailable: NOT_INITIALIZED:"),
            "{instructions}"
        );
        assert!(instructions.contains(RECOVERY_NOTICE), "{instructions}");
        assert!(
            !instructions.contains("every Foremerge tool returns this error")
                && !instructions.contains("restart the client session"),
            "a server that recovers must not call the error permanent: {instructions}"
        );
        assert!(!instructions.contains('\u{2014}'), "{instructions}");
        let refused = serve(
            &mut state,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "status", "arguments": {} }
            }),
        )
        .await;
        let remedy = refused["result"]["structuredContent"]["remedy"]
            .as_str()
            .unwrap();
        assert!(
            remedy.contains("foremerge init") && remedy.contains("needs no restart"),
            "{remedy}"
        );

        // A fix that changes how the client launches the server still needs
        // a restart, retrying or not.
        for code in [NOT_A_REPOSITORY, "UNSUPPORTED_SCHEMA"] {
            assert!(
                remedy_for_both(code)
                    .iter()
                    .all(|remedy| remedy.contains("restart the client session")),
                "{code}"
            );
        }
        // Every other code needs no restart once the server retries.
        for code in [
            REPOSITORY_UNREADABLE,
            "NOT_INITIALIZED",
            "MIGRATION_REQUIRED",
            "ERROR",
        ] {
            let [retrying, never] = remedy_for_both(code);
            assert!(
                retrying.contains("needs no restart")
                    && !retrying.contains("restart the client session"),
                "{code}: {retrying}"
            );
            assert!(
                never.contains("restart the client session"),
                "{code}: {never}"
            );
        }
        for remedy in remedy_for_both(GIT_UNAVAILABLE) {
            assert!(!remedy.contains('\u{2014}'), "{remedy}");
        }

        // A server that never retries keeps saying so.
        let never = unsupported_schema();
        assert!(
            never
                .instructions()
                .contains("every Foremerge tool returns this error"),
            "{}",
            never.instructions()
        );
    }

    fn remedy_for_both(code: &str) -> [String; 2] {
        [remedy(code, true), remedy(code, false)]
    }

    /// Make the last attempt `ago` old, as if that much time had passed, so
    /// pacing is tested without racing the clock on a busy machine.
    fn age_last_attempt(state: &mut State, ago: Duration) {
        let State::Unavailable(recovery) = state else {
            panic!("the server is no longer unavailable");
        };
        recovery.finished_at = Instant::now()
            .checked_sub(ago)
            .expect("the monotonic clock has run that long");
    }

    #[tokio::test]
    async fn retries_wait_out_the_interval_whatever_the_call_rate() {
        let (reopen, counter) = counted(|_| Err(unsupported_schema()));
        let pacing = Pacing {
            interval: Duration::from_secs(60),
            wait: Duration::from_secs(10),
        };
        let mut state = retrying(not_initialized(), reopen, pacing);
        let call = |id: u64| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "status", "arguments": {} }
            })
        };
        // The startup attempt counts: calls straight after it try nothing.
        for id in 0..20 {
            let answer = serve(&mut state, call(id)).await;
            assert_eq!(
                answer["result"]["structuredContent"]["code"],
                "NOT_INITIALIZED"
            );
        }
        assert_eq!(attempts(&counter), 0);

        // Once the interval has passed, the next call tries, and the calls
        // after it, however many, wait for the interval again.
        age_last_attempt(&mut state, Duration::from_secs(61));
        for id in 20..40 {
            let answer = serve(&mut state, call(id)).await;
            assert_eq!(
                answer["result"]["structuredContent"]["code"], "UNSUPPORTED_SCHEMA",
                "every call after the attempt carries its reason: {answer}"
            );
        }
        assert_eq!(attempts(&counter), 1, "one attempt per interval");

        age_last_attempt(&mut state, Duration::from_secs(61));
        serve(&mut state, call(40)).await;
        assert_eq!(attempts(&counter), 2, "and one more in the next interval");
    }

    #[tokio::test]
    async fn a_slow_attempt_holds_no_call_past_the_wait_and_never_runs_twice() {
        // An open queued behind another process's write lock runs until the
        // busy timeout. Calls meanwhile must answer promptly, and must not
        // queue a second attempt behind the first.
        // The bounds below leave a second or more either side of what they
        // tell apart, so a busy machine cannot flip them.
        let (reopen, counter) = counted(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(Foremerge::new(Store::in_memory().unwrap()))
        });
        let pacing = Pacing {
            interval: Duration::ZERO,
            wait: Duration::from_secs(2),
        };
        let mut state = retrying(not_initialized(), reopen, pacing);
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "status", "arguments": {} }
        });

        let started = Instant::now();
        let first = serve(&mut state, call.clone()).await;
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "the call that started the attempt waits only the wait: {:?}",
            started.elapsed()
        );
        let error = &first["result"]["structuredContent"];
        assert_eq!(error["code"], "ERROR", "{first}");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains("has been waiting")),
            "{first}"
        );
        assert_eq!(error["database"], LEDGER, "{first}");

        let again = Instant::now();
        let second = serve(&mut state, call.clone()).await;
        assert!(
            again.elapsed() < Duration::from_secs(1),
            "a later call does not wait for an attempt it did not start: {:?}",
            again.elapsed()
        );
        assert_eq!(second["result"]["isError"], true, "{second}");
        assert_eq!(attempts(&counter), 1, "no second attempt while one runs");

        // Once the attempt finishes in the background, the next call is
        // served without starting another.
        tokio::time::sleep(Duration::from_secs(5).saturating_sub(started.elapsed())).await;
        let served = loop {
            let answer = serve(&mut state, call.clone()).await;
            if answer["result"]["isError"] == false || started.elapsed() > Duration::from_secs(30) {
                break answer;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(served["result"]["isError"], false, "{served}");
        assert_eq!(attempts(&counter), 1);
    }

    /// Decode one percent-encoded query value, refusing anything that is not
    /// strict RFC 3986 percent-encoding of UTF-8.
    fn percent_decode(value: &str) -> String {
        let bytes = value.as_bytes();
        let mut decoded = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte == b'%' {
                let hex = value
                    .get(index + 1..index + 3)
                    .unwrap_or_else(|| panic!("truncated escape in {value}"));
                assert!(
                    hex.chars().all(|digit| digit.is_ascii_hexdigit()),
                    "bad escape %{hex} in {value}"
                );
                decoded.push(u8::from_str_radix(hex, 16).unwrap());
                index += 3;
            } else {
                assert!(
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'),
                    "unencoded {:?} in {value}",
                    char::from(byte)
                );
                decoded.push(byte);
                index += 1;
            }
        }
        String::from_utf8(decoded).expect("decodes to UTF-8")
    }

    /// The link's query, decoded: exactly `title` and `body`, in that order.
    fn report_fields(report: &DefectReport) -> (String, String) {
        let query = report
            .url
            .strip_prefix(&format!("{ISSUE_TRACKER}?"))
            .unwrap_or_else(|| panic!("not an issue link: {}", report.url));
        let fields: Vec<(&str, String)> = query
            .split('&')
            .map(|field| {
                let (name, value) = field.split_once('=').expect("name=value");
                (name, percent_decode(value))
            })
            .collect();
        let names: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["title", "body"], "{}", report.url);
        (fields[0].1.clone(), fields[1].1.clone())
    }

    fn sqlite_failure(code: std::ffi::c_int, message: &str) -> anyhow::Error {
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), Some(message.to_string()))
            .into()
    }

    #[test]
    fn a_defect_report_holds_only_the_version_code_command_and_platform() {
        let report = DefectReport::new(ReportSurface::McpTool, "publish_intent", true);
        let (title, body) = report_fields(&report);
        let version = crate::db::build_label();
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        assert_eq!(
            title,
            format!("INTERNAL_ERROR in publish_intent (Foremerge {version})")
        );
        // The whole body, so nothing else can ride along unnoticed.
        assert_eq!(
            body,
            format!(
                "Foremerge failed with an internal error.\n\n\
                 - Version: {version}\n\
                 - Error code: INTERNAL_ERROR\n\
                 - MCP tool: publish_intent\n\
                 - OS and architecture: {os} {arch}\n\n\
                 What were you doing when it happened? This issue is public, so leave out \
                 paths, repository names and anything from your coordination ledger.\n"
            )
        );

        let cli = DefectReport::new(ReportSurface::CliCommand, "intent publish", true);
        let (title, body) = report_fields(&cli);
        assert!(title.contains("in intent publish"), "{title}");
        assert!(body.contains("- CLI command: intent publish\n"), "{body}");
        assert!(cli.url.contains("intent%20publish"), "{}", cli.url);
        let text = cli.text();
        assert!(text.starts_with(DEFECT_REPORT_HINT), "{text}");
        assert!(text.ends_with(&cli.url), "{text}");
        assert!(!text.contains('\u{2014}'), "{text}");
        assert_eq!(
            cli.to_json(),
            json!({ "hint": DEFECT_REPORT_HINT, "url": cli.url, "confirmed": true })
        );

        // Codex review of I-107: an error nothing anticipated is reported as
        // possible, never as a confirmed defect, and names no code.
        let possible = DefectReport::new(ReportSurface::McpTool, "publish_changeset", false);
        let (title, body) = report_fields(&possible);
        assert_eq!(
            title,
            format!("Unexpected error in publish_changeset (Foremerge {version})")
        );
        assert!(body.contains("It may be a defect.") && body.contains("- Error code: none\n"));
        assert!(!body.contains("INTERNAL_ERROR"), "{body}");
        assert!(possible.text().starts_with(POSSIBLE_DEFECT_HINT));
        assert!(!POSSIBLE_DEFECT_HINT.contains("This is a defect"));
        assert_eq!(
            possible.to_json(),
            json!({ "hint": POSSIBLE_DEFECT_HINT, "url": possible.url, "confirmed": false })
        );
    }

    #[test]
    fn a_defect_report_never_carries_the_error_or_anything_from_the_ledger() {
        let secrets = [
            "SecretVaultKey",
            "Replace the vault ledger",
            "/Users/someone/private-repo",
            "int_0123456789abcdef",
            "agt_fedcba9876543210",
        ];
        let failures = [
            anyhow::anyhow!(
                "INTERNAL_ERROR: scope symbol:{} for '{}' in {} ({} by {})",
                secrets[0],
                secrets[1],
                secrets[2],
                secrets[3],
                secrets[4]
            ),
            sqlite_failure(
                rusqlite::ffi::SQLITE_ERROR,
                &format!("no such table: {}", secrets[0]),
            )
            .context(format!(
                "publish '{}' in {} for {} {}",
                secrets[1], secrets[2], secrets[3], secrets[4]
            )),
        ];
        for error in &failures {
            let report = DefectReport::for_error(ReportSurface::McpTool, "publish_intent", error)
                .unwrap_or_else(|| panic!("{error:#} is a defect"));
            let (title, body) = report_fields(&report);
            for secret in secrets {
                for carried in [report.url.as_str(), title.as_str(), body.as_str()] {
                    assert!(!carried.contains(secret), "{secret} leaked: {carried}");
                }
            }
        }
        // A command that is not a plain name is replaced whole, not cleaned.
        let report = DefectReport::for_error(
            ReportSurface::CliCommand,
            "intent publish /Users/someone/private-repo",
            &failures[0],
        )
        .unwrap();
        let (title, body) = report_fields(&report);
        assert!(title.contains("in unknown"), "{title}");
        assert!(body.contains("- CLI command: unknown\n"), "{body}");
        assert!(!body.contains("private"), "{body}");
    }

    #[test]
    fn only_failures_of_foremerge_itself_get_a_defect_report() {
        let is_reported = |error: &anyhow::Error| {
            DefectReport::for_error(ReportSurface::McpTool, "status", error).is_some()
        };
        // Refusals and operator states: each has a typed code and a remedy.
        for code in [
            "NOT_INITIALIZED",
            "MIGRATION_REQUIRED",
            "UNSUPPORTED_SCHEMA",
            "LEDGER_REPLACED",
            "LEDGER_IN_USE",
            "CORRUPT_STORE",
            "FORBIDDEN",
            "INVALID_INPUT",
            "INVALID_TRANSITION",
            "NOT_FOUND",
            "ALREADY_EXISTS",
            "STATE_RACE",
            "CONFLICT",
            "BLOCKING_CONFLICT",
            "STALE_CHANGESET",
            "CHECK_FAILED",
            "UNSATISFIED_DEPENDENCY",
            "TARGET_DIVERGED",
            "NOT_LANDED",
            "RESOURCE_LIMIT",
            "ERROR",
        ] {
            let error = anyhow::anyhow!("{code}: refused");
            assert!(!is_reported(&error), "{code} is not a defect");
        }
        // The machine: a file, a locked or damaged database.
        let denied = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ))
        .context("inspect Foremerge database");
        assert!(!is_reported(&denied));
        for code in [
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_LOCKED,
            rusqlite::ffi::SQLITE_READONLY,
            rusqlite::ffi::SQLITE_IOERR,
            rusqlite::ffi::SQLITE_CORRUPT,
            rusqlite::ffi::SQLITE_FULL,
            rusqlite::ffi::SQLITE_CANTOPEN,
            rusqlite::ffi::SQLITE_NOTADB,
        ] {
            let error = sqlite_failure(code, "the database file").context("open SQLite database");
            assert!(!is_reported(&error), "SQLite code {code} is the machine");
        }
        // Arguments that did not parse.
        let unparsed: anyhow::Error = serde_json::from_value::<StartWorkToolRequest>(json!({}))
            .unwrap_err()
            .into();
        assert!(!is_reported(&unparsed));

        // Foremerge's own failures.
        assert!(is_reported(&anyhow::anyhow!("INTERNAL_ERROR: broken")));
        assert_eq!(
            fault(&anyhow::anyhow!(
                "INTERNAL_ERROR: blocking coordinator operation panicked: task 7 panicked"
            )),
            Some(Fault::Confirmed)
        );
        assert_eq!(
            fault(
                &sqlite_failure(rusqlite::ffi::SQLITE_ERROR, "no such column: precise_scope")
                    .context("query intents")
            ),
            Some(Fault::Confirmed)
        );
        assert_eq!(
            fault(&sqlite_failure(
                rusqlite::ffi::SQLITE_CONSTRAINT,
                "FOREIGN KEY constraint failed"
            )),
            Some(Fault::Confirmed)
        );

        // Codex review of I-107: what nothing anticipated is possible, not
        // confirmed, and a typed refusal wrapped in untyped context is still a
        // refusal.
        assert_eq!(
            fault(&anyhow::anyhow!("git status failed with status 128")),
            Some(Fault::Possible)
        );
        let wrapped = anyhow::anyhow!("INVALID_INPUT: /tmp/plain is not inside a Git worktree")
            .context("snapshot worktree /tmp/plain");
        assert_eq!(fault(&wrapped), None);
        let wrapped_defect =
            anyhow::anyhow!("INTERNAL_ERROR: broken").context("publish the ChangeSet");
        assert_eq!(fault(&wrapped_defect), Some(Fault::Confirmed));
        let not_a_worktree = crate::git::discover(tempfile::tempdir().unwrap().path())
            .expect_err("an empty directory is not a worktree");
        assert_eq!(fault(&not_a_worktree), None, "{not_a_worktree:#}");
    }

    #[tokio::test]
    async fn a_refused_tool_call_carries_no_defect_report() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let refusals = [
            tools_call_result(&service, "start_work", json!({})).await,
            tools_call_result(&service, "get_intent", json!({ "id": "int_missing" })).await,
            tools_call_result(
                &service,
                "accept_changeset",
                json!({ "changeset_id": "chg_missing", "allow_unverified": true }),
            )
            .await,
        ];
        for result in refusals {
            assert_eq!(result["isError"], true, "{result}");
            let error = &result["structuredContent"];
            assert!(error.get("defect_report").is_none(), "{result}");
            assert!(error.get("code").is_none(), "{result}");
        }
    }

    #[test]
    fn a_store_that_failed_to_open_through_a_defect_offers_the_report() {
        let defect = sqlite_failure(
            rusqlite::ffi::SQLITE_ERROR,
            "there is already a table named idx_intents_created",
        );
        let unavailable = StoreUnavailable::new("ERROR", format!("{defect:#}"), Path::new(LEDGER))
            .with_defect_report(&defect);
        let report = unavailable.defect_report.clone().expect("a defect report");
        let (_, body) = report_fields(&report);
        assert!(body.contains("- CLI command: mcp\n"), "{body}");
        let instructions = unavailable.instructions();
        assert!(instructions.ends_with(&report.text()), "{instructions}");
        let called = unavailable
            .tool_call(&json!({ "name": "status", "arguments": {} }))
            .unwrap();
        assert_eq!(
            called["structuredContent"]["defect_report"],
            report.to_json(),
            "{called}"
        );

        let migration = anyhow::anyhow!("MIGRATION_REQUIRED: the ledger is at schema 8");
        let unavailable = StoreUnavailable::new(
            "MIGRATION_REQUIRED",
            format!("{migration:#}"),
            Path::new(LEDGER),
        )
        .with_defect_report(&migration);
        assert!(unavailable.defect_report.is_none());
        assert!(!unavailable.instructions().contains(ISSUE_TRACKER));
        let called = unavailable
            .tool_call(&json!({ "name": "status", "arguments": {} }))
            .unwrap();
        assert!(
            called["structuredContent"].get("defect_report").is_none(),
            "{called}"
        );
    }

    /// Codex review of I-071: the first call after a long stretch of other
    /// agents' events must not look like "nothing new". A read goes on over
    /// empty pages, and when even that does not reach the end, the agent is
    /// told there is more and where to go on.
    #[tokio::test]
    async fn updates_behind_empty_pages_are_shown_or_announced() {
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
                .id
        };
        let (reader, bystander, sender) = (
            register("reader"),
            register("bystander"),
            register("sender"),
        );
        let send = |to: &str, words: &str| {
            service
                .coordinate_with_agent(CoordinateRequest {
                    from_agent_id: sender.clone(),
                    to_agent_id: to.to_string(),
                    message: words.to_string(),
                    conflict_id: None,
                    changeset_id: None,
                })
                .unwrap();
        };
        // More than one page holds, less than one read goes through.
        for _ in 0..120 {
            send(&bystander, "not for the reader");
        }
        send(&reader, "stop before you edit");
        let told = Mutex::new(HashMap::new());
        let text = attached_updates(&service, &told, &reader).await.unwrap();
        assert!(text.contains("stop before you edit"), "{text}");
        assert_eq!(attached_updates(&service, &told, &reader).await, None);

        // More than one read goes through.
        for _ in 0..620 {
            send(&bystander, "not for the reader");
        }
        send(&reader, "and once more");
        let text = attached_updates(&service, &told, &reader).await.unwrap();
        assert!(
            text.contains("more updates") && text.contains("read_updates with after u1."),
            "{text}"
        );
        assert!(!text.contains("and once more"), "{text}");
        let text = attached_updates(&service, &told, &reader).await.unwrap();
        assert!(text.contains("and once more"), "{text}");
    }

    async fn tools_call_result(service: &Foremerge, name: &str, arguments: Value) -> Value {
        let message = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        handle_message(service, message)
            .await
            .expect("a tools/call is answered")["result"]
            .clone()
    }

    /// An MCP caller passes the key as a structured field, so none of the
    /// CLI's parsing ever sees it. An operation restated in that key has to be
    /// refused as a tool error rather than stored as a claim on a symbol that
    /// overlaps nothing.
    #[tokio::test]
    async fn claim_work_and_query_work_refuse_an_operation_restated_in_the_key() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let agent = tools_call_result(
            &service,
            "register_agent",
            json!({ "name": "mcp-agent", "model": "test" }),
        )
        .await["structuredContent"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let intent = tools_call_result(
            &service,
            "publish_intent",
            json!({
                "agent_id": agent,
                "task": "payments",
                "summary": "Replace PaymentService with Stripe",
                "scopes": [{ "kind": "symbol", "key": "PaymentService", "operation": "replace" }]
            }),
        )
        .await["structuredContent"]["intent"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let restated = json!({ "kind": "symbol", "key": "PaymentService=replace" });

        let claimed = tools_call_result(
            &service,
            "claim_work",
            json!({ "agent_id": agent, "intent_id": intent, "scopes": [restated] }),
        )
        .await;
        let queried = tools_call_result(&service, "query_work", json!({ "scope": restated })).await;
        for (tool, result) in [("claim_work", claimed), ("query_work", queried)] {
            assert_eq!(result["isError"], true, "{tool}: {result}");
            let error = result["structuredContent"]["error"]
                .as_str()
                .unwrap_or_default();
            assert!(error.starts_with("INVALID_INPUT:"), "{tool}: {error}");
            assert!(
                error.contains("publish_intent"),
                "{tool}: the refusal names the tool that takes an operation: {error}"
            );
        }
    }

    fn tool_error(result: &Value) -> String {
        assert_eq!(result["isError"], true, "{result}");
        result["structuredContent"]["error"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// An agent that lost the schema to a context summary sent everything but
    /// `action`. 85 of these were seen in real transcripts, each answered with
    /// a bare "missing field `action`". The call is still refused, and now the
    /// refusal says what the field takes and to reload the schema.
    #[tokio::test]
    async fn record_assessment_without_action_says_what_action_takes() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let result = tools_call_result(
            &service,
            "record_assessment",
            json!({
                "agent_id": "agt_1",
                "intent_id": "int_1",
                "related_intent_id": "int_2",
                "verdict": "compatible",
                "rationale": "Different files."
            }),
        )
        .await;
        let error = tool_error(&result);
        assert!(
            error.starts_with(
                "INVALID_INPUT: record_assessment arguments rejected: missing required field `action`, one of \"proceeding\", \"rescoping\", \"waiting\", \"abandoning\" (What you will do next."
            ),
            "{error}"
        );
        assert!(
            error.contains("Load the record_assessment tool schema again"),
            "{error}"
        );
        assert!(!error.contains('\u{2014}'), "{error}");
    }

    #[tokio::test]
    async fn claim_work_without_scopes_shows_the_shape_with_an_example() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let result = tools_call_result(
            &service,
            "claim_work",
            json!({ "agent_id": "agt_1", "intent_id": "int_1" }),
        )
        .await;
        let error = tool_error(&result);
        assert!(
            error.starts_with(
                "INVALID_INPUT: claim_work arguments rejected: missing required field `scopes`, an array of at least 1, each an object with kind (one of \"symbol\", \"api\","
            ),
            "{error}"
        );
        assert!(
            error.contains(r#"and key (a string), for example [{"kind":"symbol","key":"..."}]"#),
            "{error}"
        );
        assert!(
            error.contains("Load the claim_work tool schema again"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_invalid_enum_value_names_the_value_and_the_allowed_ones() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let result = tools_call_result(
            &service,
            "record_assessment",
            json!({
                "agent_id": "agt_1",
                "intent_id": "int_1",
                "related_intent_id": "int_2",
                "verdict": "compatible",
                "rationale": "Different files.",
                "action": "proceed"
            }),
        )
        .await;
        let error = tool_error(&result);
        assert!(
            error.contains(
                "`action` is \"proceed\", which is not one of \"proceeding\", \"rescoping\", \"waiting\", \"abandoning\""
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn nested_and_mistyped_fields_are_named_by_their_path() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let cases = [
            (
                json!([{ "key": "src/mcp.rs" }]),
                "missing required field `scopes[0].kind`, one of \"symbol\"",
            ),
            (
                json!([{ "kind": "file" }]),
                "missing required field `scopes[0].key`, a string (The name within that kind",
            ),
            (
                json!("src/mcp.rs"),
                "`scopes` must be an array of at least 1, each an object with kind",
            ),
        ];
        for (scopes, expected) in cases {
            let result = tools_call_result(
                &service,
                "claim_work",
                json!({ "agent_id": "agt_1", "intent_id": "int_1", "scopes": scopes }),
            )
            .await;
            let error = tool_error(&result);
            assert!(error.contains(expected), "{scopes}: {error}");
            assert!(error.ends_with("do not guess the arguments."), "{error}");
        }

        // Scope kinds are checked by the service, which names them already;
        // the operation is a serde enum behind a flattened struct, where
        // serde's own message names neither the field nor its position.
        let result = tools_call_result(
            &service,
            "publish_intent",
            json!({
                "agent_id": "agt_1",
                "task": "t",
                "summary": "s",
                "scopes": [
                    { "kind": "file", "key": "src/a.rs", "operation": "modify" },
                    { "kind": "file", "key": "src/b.rs", "operation": "edit" }
                ]
            }),
        )
        .await;
        let error = tool_error(&result);
        assert!(
            error.contains(
                "`scopes[1].operation` is \"edit\", which is not one of \"add\", \"extend\", \"modify\""
            ),
            "{error}"
        );
    }

    /// A misnamed field is the usual reason a required one is missing, so the
    /// refusal names it alongside the fields the tool does take.
    #[tokio::test]
    async fn a_misnamed_field_is_pointed_out_next_to_the_missing_one() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let result = tools_call_result(
            &service,
            "record_assessment",
            json!({
                "agent_id": "agt_1",
                "intent_id": "int_1",
                "related_intent_id": "int_2",
                "verdict": "compatible",
                "rationale": "Different files.",
                "next_action": "proceeding"
            }),
        )
        .await;
        let error = tool_error(&result);
        assert!(error.contains("missing required field `action`"), "{error}");
        assert!(
            error.contains("`next_action` is not in the schema, which takes "),
            "{error}"
        );
    }

    /// The explanation never turns a refusal into an acceptance: the same call
    /// with the field supplied reaches the service, and the refused one stored
    /// nothing.
    #[tokio::test]
    async fn explaining_a_refusal_does_not_loosen_validation() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        let agent = tools_call_result(&service, "register_agent", json!({ "name": "a" })).await
            ["structuredContent"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let intent = tools_call_result(
            &service,
            "publish_intent",
            json!({
                "agent_id": agent,
                "task": "t",
                "summary": "Change the billing module",
                "scopes": [{ "kind": "file", "key": "src/billing.rs", "operation": "modify" }]
            }),
        )
        .await["structuredContent"]["intent"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let refused = tools_call_result(
            &service,
            "claim_work",
            json!({ "agent_id": agent, "intent_id": intent }),
        )
        .await;
        assert!(tool_error(&refused).starts_with("INVALID_INPUT: claim_work"));
        let unchanged = tools_call_result(&service, "get_intent", json!({ "id": intent })).await;
        assert_eq!(
            unchanged["structuredContent"]["intent"]["status"], "INTENT",
            "{unchanged}"
        );

        let claimed = tools_call_result(
            &service,
            "claim_work",
            json!({
                "agent_id": agent,
                "intent_id": intent,
                "scopes": [{ "kind": "file", "key": "src/billing.rs" }]
            }),
        )
        .await;
        assert_eq!(claimed["isError"], false, "{claimed}");
    }

    /// Every tool that takes required arguments explains an empty call in its
    /// own name, field by field. This also catches a call site that passes the
    /// wrong tool name to `parse`.
    #[tokio::test]
    async fn every_tool_explains_its_missing_required_fields() {
        let service = Foremerge::new(Store::in_memory().unwrap());
        for tool in tool_catalog() {
            let name = tool["name"].as_str().unwrap();
            let required: Vec<&str> = tool["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            if required.is_empty() {
                continue;
            }
            let result = tools_call_result(&service, name, json!({})).await;
            let error = tool_error(&result);
            assert!(
                error.starts_with(&format!("INVALID_INPUT: {name} arguments rejected: ")),
                "{name}: {error}"
            );
            for field in required {
                assert!(
                    error.contains(&format!("missing required field `{field}`")),
                    "{name} does not name {field}: {error}"
                );
            }
            assert!(
                error.contains(&format!("Load the {name} tool schema again")),
                "{name}: {error}"
            );
        }
    }
}
