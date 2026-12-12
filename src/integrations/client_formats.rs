//! MCP configuration for the clients with formats of their own: Gemini CLI,
//! GitHub Copilot CLI and OpenCode, whose project JSON setup edits and which
//! may carry comments, and Goose, whose user-level YAML it only reads.
//!
//! The JSON formats follow the rules the Claude Code and Cursor writer
//! follows. Only the `foremerge` entry is written and everything else is kept
//! as it is. An entry that is already current is left alone, and a differing
//! one is replaced only with `--force`. A file setup cannot parse is never
//! rewritten, with or without `--force`.
//!
//! These clients read more than one file, so what counts is the entry a client
//! picks, not the one setup wrote. [`selected`] finds it, and setup, doctor and
//! their warnings all judge that one.

use super::{
    Client, FileInstall, McpOutcome, command_resolves_to_foremerge, is_error_code,
    mcp_entry_current, write_managed,
};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// What doctor needs to know about one client's Foremerge entry.
#[derive(Debug, Default)]
pub(super) struct Probe {
    /// The entry the client will launch is current for this repository.
    pub(super) configured: bool,
    /// An entry exists that setup will not replace without `--force`.
    pub(super) stale: bool,
    /// The binary the entry launches, when it names one.
    pub(super) command: Option<String>,
    /// Something setup cannot fix, worded as the next step.
    pub(super) problem: Option<String>,
    /// Something that may stop the client launching the entry.
    pub(super) warning: Option<String>,
    /// The file the client takes its entry from, and that entry as `command`,
    /// `args` and `cwd`, for the checks every project file shares.
    pub(super) source: Option<(PathBuf, Value)>,
}

/// Where a client is started: a checkout, and the directory in it that setup
/// or doctor was run from. Clients look for project files from there upwards,
/// so a package in a larger repository can have its own.
#[derive(Debug, Clone, Copy)]
pub(super) struct Place<'a> {
    pub(super) root: &'a Path,
    pub(super) start: &'a Path,
}

impl Place<'_> {
    /// From the starting directory up to the checkout's root, nearest first.
    fn directories(self) -> Vec<PathBuf> {
        let below = super::canonical(self.start)
            .strip_prefix(super::canonical(self.root))
            .map(Path::to_path_buf)
            .unwrap_or_default();
        below
            .ancestors()
            .map(|relative| {
                if relative.as_os_str().is_empty() {
                    self.root.to_path_buf()
                } else {
                    self.root.join(relative)
                }
            })
            .collect()
    }
}

impl Probe {
    fn problem(problem: String) -> Probe {
        Probe {
            problem: Some(problem),
            ..Probe::default()
        }
    }
}

/// Whether `client` is configured through this module.
pub(super) fn handles(client: Client) -> bool {
    matches!(
        client,
        Client::Gemini | Client::Copilot | Client::OpenCode | Client::Goose
    )
}

/// The file setup writes for `client`. Goose's is user level, so it does not
/// depend on `root`, and it is `None` when no home directory can be found.
pub(super) fn config_path(client: Client, root: &Path) -> Option<PathBuf> {
    match JsonFormat::of(client) {
        Some(format) => Some(format.path(root)),
        None => goose_config_path(),
    }
}

/// How doctor names the entry setup would refuse to replace.
pub(super) fn entry_label(client: Client) -> &'static str {
    match client {
        Client::OpenCode => "mcp.foremerge entry",
        Client::Goose => "extensions.foremerge entry in Goose's user configuration",
        _ => "mcpServers.foremerge entry",
    }
}

/// What the client calls itself.
fn title(client: Client) -> &'static str {
    match client {
        Client::Gemini => "Gemini CLI",
        Client::Copilot => "Copilot CLI",
        Client::OpenCode => "OpenCode",
        Client::Goose => "Goose",
        other => other.name(),
    }
}

pub(super) fn configure(
    place: Place<'_>,
    client: Client,
    foremerge_exe: &Path,
    force: bool,
    configure_mcp: bool,
) -> Result<McpOutcome> {
    if !configure_mcp {
        let probe = probe(place, client);
        let next_step = probe.problem.or_else(|| {
            (!probe.configured).then(|| match config_path(client, place.root) {
                Some(path) => format!("Configure Foremerge in {}.", path.display()),
                None => format!("Run `foremerge setup {}`.", client.name()),
            })
        });
        return Ok(McpOutcome {
            install: None,
            configured: probe.configured,
            command: probe.command,
            next_step,
            warning: probe.warning,
        });
    }
    match JsonFormat::of(client) {
        Some(format) => configure_json(format, place, foremerge_exe, force),
        None => configure_goose(foremerge_exe, force),
    }
}

pub(super) fn probe(place: Place<'_>, client: Client) -> Probe {
    match JsonFormat::of(client) {
        Some(format) => probe_json(format, place),
        None => probe_goose(),
    }
}

/// An error's message without its leading code, for text worded as a step.
fn reason(error: &anyhow::Error) -> String {
    let message = format!("{error:#}");
    match message.split_once(':') {
        Some((code, rest)) if is_error_code(code) => rest.trim_start().to_string(),
        _ => message,
    }
}

fn unchanged(path: &Path) -> FileInstall {
    FileInstall {
        path: path.to_string_lossy().into_owned(),
        status: "unchanged".to_string(),
    }
}

// ---------------------------------------------------------------------------
// JSON clients: Gemini CLI, GitHub Copilot CLI, OpenCode
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonFormat {
    /// `.gemini/settings.json`: `mcpServers`, each with `command` and `args`.
    Gemini,
    /// `.github/mcp.json`: `mcpServers`, or the bare form where every
    /// top-level key is a server, each with `type`, `command` and `args`.
    Copilot,
    /// `opencode.json`: `mcp`, each local server with `type: "local"` and one
    /// `command` array holding the program and its arguments.
    OpenCode,
}

/// Where in a JSON configuration file a `foremerge` entry sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Location {
    /// `mcpServers.foremerge`.
    McpServers,
    /// `foremerge` at the top level: Copilot CLI's bare form.
    TopLevel,
    /// `mcp.foremerge`: OpenCode's V1 form, which V2 still reads, and which
    /// wins over a V2 entry of the same name.
    OpenCodeMcp,
    /// `mcp.servers.foremerge`: OpenCode's V2 form.
    OpenCodeServers,
}

impl Location {
    fn label(self) -> &'static str {
        match self {
            Self::McpServers => "mcpServers.foremerge",
            Self::TopLevel => "foremerge",
            Self::OpenCodeMcp => "mcp.foremerge",
            Self::OpenCodeServers => "mcp.servers.foremerge",
        }
    }

    fn container(self) -> &'static str {
        match self {
            Self::McpServers => "`mcpServers`",
            Self::TopLevel => "the top-level object",
            Self::OpenCodeMcp => "`mcp`",
            Self::OpenCodeServers => "`mcp.servers`",
        }
    }
}

impl JsonFormat {
    fn of(client: Client) -> Option<JsonFormat> {
        match client {
            Client::Gemini => Some(Self::Gemini),
            Client::Copilot => Some(Self::Copilot),
            Client::OpenCode => Some(Self::OpenCode),
            _ => None,
        }
    }

    fn client(self) -> Client {
        match self {
            Self::Gemini => Client::Gemini,
            Self::Copilot => Client::Copilot,
            Self::OpenCode => Client::OpenCode,
        }
    }

    fn path(self, root: &Path) -> PathBuf {
        match self {
            Self::Gemini => root.join(".gemini").join("settings.json"),
            Self::Copilot => root.join(".github").join("mcp.json"),
            // OpenCode reads either name; write the one that exists.
            Self::OpenCode => {
                let json = root.join("opencode.json");
                let jsonc = root.join("opencode.jsonc");
                if !json.exists() && jsonc.exists() {
                    jsonc
                } else {
                    json
                }
            }
        }
    }

    /// The project files the client reads, the one it prefers first.
    ///
    /// Copilot CLI walks from its working directory up to the repository root;
    /// the nearest file wins, and `.mcp.json`, which Claude Code uses too,
    /// wins over `.github/mcp.json` beside it. OpenCode walks up to the
    /// filesystem root, nearest first, and every `.opencode` directory wins
    /// over every plain file. Gemini CLI reads one project file. User-level and
    /// managed settings are not read here.
    fn candidates(self, place: Place<'_>) -> Vec<PathBuf> {
        match self {
            Self::Gemini => vec![self.path(place.root)],
            Self::Copilot => place
                .directories()
                .iter()
                .flat_map(|directory| {
                    [
                        directory.join(".mcp.json"),
                        directory.join(".github").join("mcp.json"),
                    ]
                })
                .collect(),
            Self::OpenCode => {
                let directories = place
                    .directories()
                    .into_iter()
                    .chain(place.root.ancestors().skip(1).map(Path::to_path_buf))
                    .collect::<Vec<_>>();
                let files = |directory: PathBuf| {
                    ["opencode.json", "opencode.jsonc"].map(|name| directory.join(name))
                };
                directories
                    .iter()
                    .flat_map(|directory| files(directory.join(".opencode")))
                    .chain(directories.iter().cloned().flat_map(files))
                    .collect()
            }
        }
    }

    /// An entry as the `command`, `args` and `cwd` Claude Code and Cursor
    /// entries have, so one set of rules judges them all.
    fn normalized(self, entry: &Value) -> Option<Value> {
        let mut normalized = match self {
            Self::Gemini | Self::Copilot => json!({
                "command": entry.get("command")?,
                "args": entry.get("args").cloned().unwrap_or_else(|| json!([]))
            }),
            Self::OpenCode => {
                let (program, args) = entry.get("command")?.as_array()?.split_first()?;
                json!({ "command": program, "args": args })
            }
        };
        if let Some(cwd) = entry.get("cwd") {
            normalized["cwd"] = cwd.clone();
        }
        Some(normalized)
    }

    fn find(self, document: &Value) -> Option<(Location, &Value)> {
        match self {
            Self::Gemini => document
                .get("mcpServers")?
                .get("foremerge")
                .map(|entry| (Location::McpServers, entry)),
            Self::Copilot => match document.get("mcpServers") {
                Some(servers) => servers
                    .get("foremerge")
                    .map(|entry| (Location::McpServers, entry)),
                None => document
                    .get("foremerge")
                    .map(|entry| (Location::TopLevel, entry)),
            },
            Self::OpenCode => {
                let mcp = document.get("mcp")?;
                mcp.get("foremerge")
                    .map(|entry| (Location::OpenCodeMcp, entry))
                    .or_else(|| {
                        mcp.get("servers")?
                            .get("foremerge")
                            .map(|entry| (Location::OpenCodeServers, entry))
                    })
            }
        }
    }

    /// Where a new entry goes. A Copilot file already in the bare form keeps
    /// it: adding `mcpServers` would hide every server it lists. OpenCode gets
    /// the V1 form, which every OpenCode release reads.
    fn new_location(self, document: &Value) -> Location {
        match self {
            Self::Copilot if is_bare_copilot(document) => Location::TopLevel,
            Self::Gemini | Self::Copilot => Location::McpServers,
            Self::OpenCode => Location::OpenCodeMcp,
        }
    }

    fn desired(self, foremerge_exe: &Path, root: &Path) -> Value {
        let command = foremerge_exe.to_string_lossy();
        let root = root.to_string_lossy();
        match self {
            Self::Gemini => json!({
                "command": command,
                "args": ["--cwd", root, "mcp"]
            }),
            Self::Copilot => json!({
                "type": "local",
                "command": command,
                "args": ["--cwd", root, "mcp"],
                "tools": ["*"]
            }),
            Self::OpenCode => json!({
                "type": "local",
                "command": [command, "--cwd", root, "mcp"]
            }),
        }
    }

    /// The same test the Claude Code and Cursor entries pass, in each
    /// client's shape: an absolute path to an existing Foremerge binary,
    /// ending in `mcp`, that starts in this repository.
    fn current(self, entry: &Value, root: &Path) -> bool {
        let launches = match self {
            // Gemini prefers `httpUrl` and `url` to `command` when present.
            Self::Gemini => entry.get("url").is_none() && entry.get("httpUrl").is_none(),
            Self::Copilot => copilot_local(entry),
            Self::OpenCode => {
                entry.get("type").and_then(Value::as_str) == Some("local")
                    && entry.get("enabled") != Some(&Value::Bool(false))
                    && entry.get("disabled") != Some(&Value::Bool(true))
            }
        };
        launches
            && self
                .normalized(entry)
                .is_some_and(|entry| mcp_entry_current(&entry, root))
    }

    fn command(self, entry: &Value) -> Option<String> {
        let command = match self {
            Self::Gemini | Self::Copilot => entry.get("command")?,
            Self::OpenCode => entry.get("command")?.get(0)?,
        };
        command.as_str().map(str::to_string)
    }
}

/// Copilot CLI's documented types for a server it starts as a process.
fn copilot_local(entry: &Value) -> bool {
    matches!(
        entry.get("type").and_then(Value::as_str),
        Some("local" | "stdio")
    )
}

/// A Copilot file in the bare form: no `mcpServers`, and top-level entries
/// that look like servers.
fn is_bare_copilot(document: &Value) -> bool {
    document.as_object().is_some_and(|object| {
        !object.contains_key("mcpServers")
            && object.values().any(|value| {
                ["command", "url", "type"]
                    .iter()
                    .any(|key| value.get(key).is_some())
            })
    })
}

fn insert(document: &mut Value, location: Location, entry: Value) -> Result<()> {
    let object = document
        .as_object_mut()
        .ok_or_else(|| anyhow!("INVALID_INPUT: MCP config must contain a JSON object"))?;
    let servers = match location {
        Location::TopLevel => object,
        Location::McpServers => child_object(object, "mcpServers")?,
        Location::OpenCodeMcp => child_object(object, "mcp")?,
        Location::OpenCodeServers => child_object(child_object(object, "mcp")?, "servers")?,
    };
    servers.insert("foremerge".to_string(), entry);
    Ok(())
}

fn child_object<'a>(
    object: &'a mut Map<String, Value>,
    key: &str,
) -> Result<&'a mut Map<String, Value>> {
    object
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| anyhow!("INVALID_INPUT: {key} must be a JSON object"))
}

/// A JSON configuration file as its client reads it.
struct JsonFile {
    document: Value,
    /// False when the file parses only once its comments and trailing commas
    /// are removed. Rewriting it would lose them, so setup never does.
    rewritable: bool,
}

/// `Ok(None)` when the file does not exist. A file holding only whitespace
/// reads as an empty object.
fn read_json(path: &Path) -> Result<Option<JsonFile>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("read MCP config {}", path.display()));
        }
    };
    if text.trim().is_empty() {
        return Ok(Some(JsonFile {
            document: json!({}),
            rewritable: true,
        }));
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(document) => Ok(Some(JsonFile {
            document,
            rewritable: true,
        })),
        Err(strict) => strip_jsonc(&text)
            .and_then(|plain| serde_json::from_str::<Value>(&plain).ok())
            .map(|document| {
                Some(JsonFile {
                    document,
                    rewritable: false,
                })
            })
            .ok_or_else(|| {
                anyhow!(
                    "INVALID_INPUT: parse MCP config {}: {strict}",
                    path.display()
                )
            }),
    }
}

/// The JSON left once JSONC's `//` and `/* */` comments and its trailing
/// commas are removed, or `None` when a block comment is never closed. Used
/// only to read: a file that needs it is never rewritten.
fn strip_jsonc(text: &str) -> Option<String> {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(character) = chars.next() {
        if in_string {
            plain.push(character);
            match character {
                '\\' => plain.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match character {
            '"' => {
                in_string = true;
                plain.push(character);
            }
            '/' if chars.peek() == Some(&'/') => {
                while chars.next_if(|next| *next != '\n').is_some() {}
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut previous = '\0';
                let mut closed = false;
                for next in chars.by_ref() {
                    if previous == '*' && next == '/' {
                        closed = true;
                        break;
                    }
                    previous = next;
                }
                if !closed {
                    return None;
                }
                plain.push(' ');
            }
            _ => plain.push(character),
        }
    }
    let characters: Vec<char> = plain.chars().collect();
    let mut json = String::with_capacity(plain.len());
    let mut in_string = false;
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        index += 1;
        if in_string {
            json.push(character);
            if character == '\\' {
                if let Some(&escaped) = characters.get(index) {
                    json.push(escaped);
                    index += 1;
                }
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        if character == ',' {
            let next = characters[index..]
                .iter()
                .find(|next| !next.is_whitespace());
            if matches!(next, Some('}' | ']')) {
                continue;
            }
        }
        if character == '"' {
            in_string = true;
        }
        json.push(character);
    }
    Some(json)
}

fn configure_json(
    format: JsonFormat,
    place: Place<'_>,
    foremerge_exe: &Path,
    force: bool,
) -> Result<McpOutcome> {
    let path = format.path(place.root);
    let install = merge_json(format, &path, place.root, foremerge_exe, force)?;
    // The file is right now, and the client may still prefer another one.
    let probe = probe_json(format, place);
    Ok(McpOutcome {
        install: Some(install),
        configured: probe.configured,
        command: probe.command,
        next_step: probe.problem,
        warning: probe.warning,
    })
}

fn merge_json(
    format: JsonFormat,
    path: &Path,
    root: &Path,
    foremerge_exe: &Path,
    force: bool,
) -> Result<FileInstall> {
    let client = format.client().name();
    let file = read_json(path)?.unwrap_or(JsonFile {
        document: json!({}),
        rewritable: true,
    });
    if !file.document.is_object() {
        bail!(
            "INVALID_INPUT: MCP config must contain a JSON object: {}",
            path.display()
        );
    }
    let desired = format.desired(foremerge_exe, root);
    let location = match format.find(&file.document) {
        // A current entry can launch another Foremerge, which `--force` is
        // there to replace.
        Some((_, entry)) if *entry == desired || (!force && format.current(entry, root)) => {
            return Ok(unchanged(path));
        }
        Some((location, entry)) if !force => bail!(
            "ALREADY_EXISTS: {} already defines {} as {}; inspect it or rerun `foremerge setup {client} --force` to replace it with this binary and repository",
            path.display(),
            location.label(),
            serde_json::to_string(entry).unwrap_or_else(|_| "an unserializable entry".to_string())
        ),
        Some((location, _)) => location,
        None => format.new_location(&file.document),
    };
    if !file.rewritable {
        bail!(
            "INVALID_INPUT: {} has comments or trailing commas, which setup would lose by rewriting it. Add this to {} by hand: {}",
            path.display(),
            location.container(),
            serde_json::to_string_pretty(&json!({ "foremerge": desired }))?
        );
    }
    let mut document = file.document;
    insert(&mut document, location, desired)?;
    let mut encoded = serde_json::to_vec_pretty(&document)?;
    encoded.push(b'\n');
    write_managed(path, &encoded, true)
}

/// The `foremerge` entry a client picks, and the file it is in.
struct Selected {
    path: PathBuf,
    entry: Value,
    rewritable: bool,
}

/// A file the client reads before any entry was found, which this reader
/// cannot judge.
struct Unreadable {
    path: PathBuf,
    reason: String,
}

/// The entry the client picks: the first one in the files it reads, in the
/// order it prefers them. A higher one replaces a lower one whole.
fn selected(format: JsonFormat, place: Place<'_>) -> Result<Option<Selected>, Unreadable> {
    for path in format.candidates(place) {
        let file = match read_json(&path) {
            Ok(None) => continue,
            Ok(Some(file)) if file.document.is_object() => file,
            Ok(Some(_)) => {
                return Err(Unreadable {
                    path,
                    reason: "it does not hold a JSON object".to_string(),
                });
            }
            Err(error) => {
                return Err(Unreadable {
                    path,
                    reason: reason(&error),
                });
            }
        };
        if let Some((_, entry)) = format.find(&file.document) {
            return Ok(Some(Selected {
                path,
                entry: entry.clone(),
                rewritable: file.rewritable,
            }));
        }
    }
    Ok(None)
}

fn probe_json(format: JsonFormat, place: Place<'_>) -> Probe {
    let client = format.client().name();
    let title = title(format.client());
    let own = format.path(place.root);
    // Setup refuses to rewrite such a file even with --force, so naming setup
    // as the next step would name a command that fails.
    let by_hand = || {
        format!(
            "{} has comments or trailing commas, which setup would lose by rewriting it. Add the `foremerge` entry by hand (`foremerge setup {client}` prints it), then run `foremerge doctor --client {client}` again.",
            own.display()
        )
    };
    let selected = match selected(format, place) {
        Ok(Some(selected)) => selected,
        Ok(None) => {
            return match read_json(&own) {
                Ok(Some(file)) if !file.rewritable => Probe::problem(by_hand()),
                _ => Probe::default(),
            };
        }
        Err(Unreadable { path, reason }) => {
            return Probe::problem(format!(
                "{title} reads {}, and Foremerge cannot: {reason}. Fix the file, then run `foremerge doctor --client {client}` again.",
                path.display()
            ));
        }
    };
    let ours = selected.path == own;
    let shared = selected
        .path
        .file_name()
        .is_some_and(|name| name == ".mcp.json");
    let normalized = format.normalized(&selected.entry);
    // Claude Code's file need not say what kind of server it is.
    let current = if shared {
        normalized
            .as_ref()
            .is_some_and(|entry| mcp_entry_current(entry, place.root))
    } else {
        format.current(&selected.entry, place.root)
    };
    let mut probe = Probe {
        configured: current,
        stale: !current && ours,
        command: format.command(&selected.entry),
        source: normalized.map(|entry| (selected.path.clone(), entry)),
        ..Probe::default()
    };
    if !current && !ours {
        let repair = if selected.path == place.root.join(".mcp.json") {
            " (`foremerge setup claude --force` rewrites it)"
        } else {
            ""
        };
        probe.problem = Some(format!(
            "{title} uses the `foremerge` entry in {}, which it prefers to {}, and that entry is not current for this repository. Repair or remove it{repair}, then run `foremerge doctor --client {client}` again.",
            selected.path.display(),
            own.display()
        ));
    } else if !current && !selected.rewritable {
        probe.problem = Some(by_hand());
    } else if current && shared && !copilot_local(&selected.entry) {
        probe.warning = Some(format!(
            "Copilot CLI launches the `foremerge` entry in {}, which it prefers to {}. That entry has no \"type\", which every server in Copilot's documentation has; if Copilot lists no Foremerge tools, add \"type\": \"stdio\" to it.",
            selected.path.display(),
            own.display()
        ));
    }
    probe
}

// ---------------------------------------------------------------------------
// Goose: user-level YAML
// ---------------------------------------------------------------------------

const GOOSE_CONFIG: &str = "config.yaml";
const GOOSE_TIMEOUT_SECONDS: u64 = 300;

/// Goose's user configuration file, found the way Goose finds it: under
/// `GOOSE_PATH_ROOT` when that is absolute, otherwise in the platform's
/// configuration directory (`$XDG_CONFIG_HOME/goose` or `~/.config/goose` on
/// macOS and Linux, `%APPDATA%\Block\goose\config` on Windows).
fn goose_config_path() -> Option<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    if let Some(root) = absolute("GOOSE_PATH_ROOT") {
        return Some(root.join("config").join(GOOSE_CONFIG));
    }
    let directory = if cfg!(windows) {
        absolute("APPDATA")?
            .join("Block")
            .join("goose")
            .join("config")
    } else {
        absolute("XDG_CONFIG_HOME")
            .or_else(|| absolute("HOME").map(|home| home.join(".config")))?
            .join("goose")
    };
    Some(directory.join(GOOSE_CONFIG))
}

const GOOSE_NO_HOME: &str = "Could not locate Goose's user configuration: set HOME, or GOOSE_PATH_ROOT as Goose itself reads it.";

/// The entry to add, worded as a step. Setup does not edit Goose's
/// configuration: it is the user's own, for every project and every provider,
/// and Goose discards a file it cannot parse the next time it saves.
fn goose_step(path: &Path, foremerge_exe: &Path, replace: bool) -> String {
    let what = if replace {
        "Replace the `foremerge` entry"
    } else {
        "Add this"
    };
    let with = if replace { " with this" } else { "" };
    format!(
        "{what} under `extensions:` in {}{with}, then run `foremerge doctor --client goose`. Setup does not edit Goose's user configuration.\n{}",
        path.display(),
        goose_entry_lines(2, foremerge_exe).join("\n")
    )
}

/// Goose runs its first-time setup only while it has no configuration file, so
/// creating one to hold the entry would skip it.
fn goose_first_run_step(path: &Path) -> String {
    format!(
        "Goose has no user configuration at {} yet. Run `goose configure` once, then run `foremerge setup goose`, which prints the entry to add.",
        path.display()
    )
}

fn configure_goose(foremerge_exe: &Path, force: bool) -> Result<McpOutcome> {
    let path = goose_config_path().ok_or_else(|| anyhow!("INVALID_INPUT: {GOOSE_NO_HOME}"))?;
    let outcome = |configured: bool, command: Option<String>, next_step: Option<String>| {
        Ok(McpOutcome {
            install: None,
            configured,
            command,
            next_step,
            warning: None,
        })
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return outcome(false, None, Some(goose_first_run_step(&path)));
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read Goose configuration {}", path.display()));
        }
    };
    let entry = match GooseConfig::parse(&text) {
        Ok(config) => config.foremerge_entry(),
        Err(_) => return outcome(false, None, Some(goose_step(&path, foremerge_exe, false))),
    };
    match entry {
        None => outcome(false, None, Some(goose_step(&path, foremerge_exe, false))),
        Some(Some(entry)) if entry.current() => {
            let other = entry.cmd.as_deref() != Some(foremerge_exe.to_string_lossy().as_ref());
            outcome(
                true,
                entry.cmd.clone(),
                (force && other).then(|| goose_step(&path, foremerge_exe, true)),
            )
        }
        Some(entry) => outcome(
            false,
            entry.and_then(|entry| entry.cmd),
            Some(goose_step(&path, foremerge_exe, true)),
        ),
    }
}

fn probe_goose() -> Probe {
    let Some(path) = goose_config_path() else {
        return Probe::problem(GOOSE_NO_HOME.to_string());
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Probe::problem(goose_first_run_step(&path));
        }
        Err(error) => {
            return Probe::problem(format!(
                "Could not read {}: {error}. Check the file, then run `foremerge doctor --client goose` again.",
                path.display()
            ));
        }
    };
    let config = match GooseConfig::parse(&text) {
        Ok(config) => config,
        Err(reason) => {
            return Probe::problem(format!(
                "Foremerge cannot tell whether {} has its entry: {reason}. `foremerge setup goose` prints the entry to compare; Goose's own extension list shows whether it loaded.",
                path.display()
            ));
        }
    };
    match config.foremerge_entry() {
        None => Probe::default(),
        Some(Some(entry)) if entry.current() => Probe {
            configured: true,
            command: entry.cmd,
            ..Probe::default()
        },
        Some(entry) => Probe {
            command: entry.as_ref().and_then(|entry| entry.cmd.clone()),
            problem: Some(format!(
                "The `foremerge` entry under `extensions:` in {} is not one Goose can start here ({}). Run `foremerge setup goose`, which prints the entry to replace it with.",
                path.display(),
                entry.map_or_else(
                    || "Foremerge cannot read it".to_string(),
                    |entry| entry.describe()
                )
            )),
            ..Probe::default()
        },
    }
}

/// The entry setup prints, one line per element, at `indent` spaces. It
/// carries no `--cwd`: Goose's configuration is user level, so one entry
/// serves every repository, and Goose starts each extension in the session's
/// working directory, where the server resolves its repository.
fn goose_entry_lines(indent: usize, foremerge_exe: &Path) -> Vec<String> {
    let key = " ".repeat(indent);
    let field = " ".repeat(indent + 2);
    // A JSON string is a valid YAML double-quoted scalar, whatever the path.
    let command = Value::String(foremerge_exe.to_string_lossy().into_owned()).to_string();
    vec![
        format!("{key}foremerge:"),
        format!("{field}enabled: true"),
        format!("{field}type: stdio"),
        format!("{field}name: foremerge"),
        format!("{field}description: Coordinate parallel coding agents with Foremerge"),
        format!("{field}cmd: {command}"),
        format!("{field}args: [mcp]"),
        format!("{field}timeout: {GOOSE_TIMEOUT_SECONDS}"),
    ]
}

/// One line of the file, without its line break.
struct Line<'a> {
    text: &'a str,
}

impl<'a> Line<'a> {
    fn indent(&self) -> usize {
        self.text.len() - self.text.trim_start_matches(' ').len()
    }

    fn content(&self) -> &'a str {
        &self.text[self.indent()..]
    }

    fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }

    fn is_comment(&self) -> bool {
        self.content().trim_start().starts_with('#')
    }

    /// Blank or a comment: a line that carries no structure.
    fn is_blank(&self) -> bool {
        self.is_empty() || self.is_comment()
    }
}

/// Goose's `config.yaml`, read only as far as setup needs.
///
/// This is not a YAML parser. It reads the block-mapping layout Goose itself
/// writes (Goose rewrites the whole file through serde_yaml whenever a
/// setting changes) and refuses anything else rather than guessing at it.
/// Foremerge never writes the file: a wrong edit would cost the user every
/// setting they have, because Goose discards a configuration it cannot parse.
struct GooseConfig<'a> {
    lines: Vec<Line<'a>>,
    foremerge: Option<EntryLines>,
}

/// The lines of the `foremerge` entry under `extensions`.
#[derive(Debug, Clone, Copy)]
struct EntryLines {
    indent: usize,
    first: usize,
    last: usize,
}

impl<'a> GooseConfig<'a> {
    fn parse(text: &'a str) -> Result<GooseConfig<'a>, String> {
        let lines = text.lines().map(|text| Line { text }).collect::<Vec<_>>();
        let mut top: Vec<(usize, String, &str)> = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            let number = index + 1;
            if line.is_empty() {
                continue;
            }
            let content = line.content();
            if content.starts_with('\t') {
                return Err(format!("line {number} is indented with a tab"));
            }
            if line.is_comment() || line.indent() > 0 {
                continue;
            }
            if content == "---"
                || content.starts_with("--- ")
                || content == "..."
                || content.starts_with('%')
            {
                return Err(format!(
                    "line {number} starts another YAML document or a directive"
                ));
            }
            let (key, rest) = mapping_entry(content)
                .ok_or_else(|| format!("line {number} is not a top-level `key: value` entry"))?;
            top.push((index, key, rest));
        }
        let mut headers = top
            .iter()
            .enumerate()
            .filter(|(_, (_, key, _))| key == "extensions");
        let foremerge = match (headers.next(), headers.next()) {
            (None, _) => None,
            (Some(_), Some(_)) => return Err("it defines `extensions` more than once".to_string()),
            (Some((position, (header, _, rest))), None) => {
                let end = top
                    .get(position + 1)
                    .map_or(lines.len(), |(index, _, _)| *index);
                foremerge_lines(&lines, *header, end, rest)?
            }
        };
        Ok(GooseConfig { lines, foremerge })
    }

    /// `None` when there is no `foremerge` entry; `Some(None)` when there is
    /// one in a shape setup does not read.
    fn foremerge_entry(&self) -> Option<Option<GooseEntry>> {
        self.foremerge
            .map(|entry| goose_entry(&self.lines, (entry.first, entry.last), entry.indent))
    }
}

/// Finds the `foremerge` entry in the `extensions` block between lines
/// `header` and `end`.
fn foremerge_lines(
    lines: &[Line<'_>],
    header: usize,
    end: usize,
    rest: &str,
) -> Result<Option<EntryLines>, String> {
    let value = value_text(rest).ok_or("the `extensions` line has a value setup cannot read")?;
    let body: Vec<usize> = (header + 1..end)
        .filter(|&index| !lines[index].is_blank())
        .collect();
    if !value.is_empty() {
        return if matches!(value, "{}" | "~" | "null" | "Null" | "NULL") && body.is_empty() {
            Ok(None)
        } else {
            Err(format!(
                "`extensions` holds `{value}` rather than indented entries"
            ))
        };
    }
    let Some(&first) = body.first() else {
        return Ok(None);
    };
    let indent = lines[first].indent();
    let mut children: Vec<(String, usize)> = Vec::new();
    for &index in &body {
        let line = &lines[index];
        if line.indent() < indent {
            return Err(format!(
                "line {} is indented less than the entries above it",
                index + 1
            ));
        }
        if line.indent() == indent {
            let (name, _) = mapping_entry(line.content()).ok_or_else(|| {
                format!("line {} under `extensions` is not a named entry", index + 1)
            })?;
            children.push((name, index));
        }
    }
    // A comment at or left of the entries' indent ends an entry: it belongs
    // to whatever follows. Anything deeper belongs to the entry.
    let between_entries =
        |line: &Line<'_>| line.is_empty() || (line.is_comment() && line.indent() <= indent);
    let last_line = |from: usize, to: usize| {
        (from..to)
            .rev()
            .find(|&index| !between_entries(&lines[index]))
            .unwrap_or(from)
    };
    let mut foremerge = None;
    for (position, (name, start)) in children.iter().enumerate() {
        if name != "foremerge" {
            continue;
        }
        if foremerge.is_some() {
            return Err("`extensions` defines `foremerge` more than once".to_string());
        }
        let next = children.get(position + 1).map_or(end, |(_, index)| *index);
        foremerge = Some(EntryLines {
            indent,
            first: *start,
            last: last_line(*start, next),
        });
    }
    Ok(foremerge)
}

/// The fields of a Goose extension entry setup checks.
#[derive(Debug, Default)]
struct GooseEntry {
    /// As written, so a quoted `"true"`, which Goose rejects, does not pass.
    enabled: Option<String>,
    kind: Option<String>,
    cmd: Option<String>,
    args: Option<Vec<String>>,
    cwd: Option<String>,
}

impl GooseEntry {
    /// Enabled, started as a process, launching an absolute Foremerge binary
    /// with `mcp` last, and not pinned to one directory by `--cwd` or `cwd`.
    fn current(&self) -> bool {
        self.enabled
            .as_deref()
            .is_some_and(|value| matches!(value, "true" | "True" | "TRUE"))
            && self.kind.as_deref() == Some("stdio")
            && self
                .cmd
                .as_deref()
                .is_some_and(command_resolves_to_foremerge)
            && self.args.as_ref().is_some_and(|args| {
                args.last().map(String::as_str) == Some("mcp")
                    && !args
                        .iter()
                        .any(|arg| arg == "--cwd" || arg.starts_with("--cwd="))
            })
            && self.cwd.is_none()
    }

    fn describe(&self) -> String {
        let field = |value: &Option<String>| value.as_deref().unwrap_or("unset").to_string();
        format!(
            "enabled: {}, type: {}, cmd: {}, args: {}, cwd: {}",
            field(&self.enabled),
            field(&self.kind),
            field(&self.cmd),
            self.args
                .as_ref()
                .map_or_else(|| "unset".to_string(), |args| format!("{args:?}")),
            field(&self.cwd)
        )
    }
}

/// The `foremerge` entry between `first` and `last`, or `None` when it is in
/// a shape setup does not take apart (a flow mapping, a multi-line flow
/// sequence, YAML-only escapes, a repeated key).
fn goose_entry(
    lines: &[Line<'_>],
    (first, last): (usize, usize),
    entry_indent: usize,
) -> Option<GooseEntry> {
    let (_, rest) = mapping_entry(lines[first].content())?;
    if !value_text(rest)?.is_empty() {
        return None;
    }
    let mut entry = GooseEntry::default();
    let mut seen: Vec<String> = Vec::new();
    let mut field_indent = None;
    let mut current: Option<String> = None;
    for line in &lines[first + 1..=last] {
        if line.is_blank() {
            continue;
        }
        let indent = line.indent();
        let field = *field_indent.get_or_insert(indent);
        if indent <= entry_indent || indent < field {
            return None;
        }
        let content = line.content();
        let item = content
            .strip_prefix("- ")
            .or_else(|| (content == "-").then_some(""));
        if indent == field && item.is_none() {
            let (key, rest) = mapping_entry(content)?;
            if seen.contains(&key) {
                return None;
            }
            seen.push(key.clone());
            let value = value_text(rest)?;
            match key.as_str() {
                "enabled" => entry.enabled = Some(value.to_string()),
                "type" => entry.kind = scalar(value)?,
                "cmd" => entry.cmd = scalar(value)?,
                "cwd" => entry.cwd = scalar(value)?,
                "args" if value.is_empty() => entry.args = Some(Vec::new()),
                "args" => entry.args = Some(flow_sequence(value)?),
                _ => {}
            }
            current = Some(key);
            continue;
        }
        // A sequence item or a nested line belongs to the field above it.
        // Only `args` is read, and it must be a plain list of strings.
        if current.as_deref() == Some("args") {
            let value = value_text(item?)?;
            entry.args.as_mut()?.push(scalar(value)??);
        }
    }
    Some(entry)
}

/// A block mapping entry, `key: value`: the key, unquoted, and the text after
/// the colon. `None` for anything else, a sequence item included.
fn mapping_entry(content: &str) -> Option<(String, &str)> {
    let (key, rest) = if let Some(quoted) = content.strip_prefix('"') {
        let close = closing_double_quote(quoted)?;
        let key = serde_json::from_str::<String>(&content[..close + 2]).ok()?;
        (key, &quoted[close + 1..])
    } else if let Some(quoted) = content.strip_prefix('\'') {
        let close = closing_single_quote(quoted)?;
        (quoted[..close].replace("''", "'"), &quoted[close + 1..])
    } else {
        if content.starts_with(|character: char| "-?:,[]{}#&*!|>%@`".contains(character)) {
            return None;
        }
        let colon = plain_key_end(content)?;
        (content[..colon].trim_end().to_string(), &content[colon..])
    };
    let rest = rest.strip_prefix(':')?;
    if !(rest.is_empty() || rest.starts_with([' ', '\t'])) || key.is_empty() {
        return None;
    }
    Some((key, rest))
}

/// Where a plain key's colon is: the first `:` followed by a space or the end
/// of the line, unless a comment starts first.
fn plain_key_end(content: &str) -> Option<usize> {
    let bytes = content.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        match byte {
            b':' if index + 1 == bytes.len() || matches!(bytes[index + 1], b' ' | b'\t') => {
                return Some(index);
            }
            b'#' if index > 0 && matches!(bytes[index - 1], b' ' | b'\t') => return None,
            _ => {}
        }
    }
    None
}

/// The byte index of the `"` that closes a double-quoted scalar whose opening
/// quote has been removed.
fn closing_double_quote(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => return Some(index),
            _ => {}
        }
    }
    None
}

/// The byte index of the `'` that closes a single-quoted scalar whose opening
/// quote has been removed. `''` is an escaped quote.
fn closing_single_quote(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\'' {
            if bytes.get(index + 1) == Some(&b'\'') {
                index += 2;
                continue;
            }
            return Some(index);
        }
        index += 1;
    }
    None
}

/// The byte index of the `]` that closes a one-line flow sequence.
fn closing_bracket(text: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        match quote {
            Some('"') => {
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == '"' {
                    quote = None;
                }
            }
            Some(_) => {
                if character == '\'' {
                    quote = None;
                }
            }
            None => match character {
                '"' | '\'' => quote = Some(character),
                '[' | '{' if index > 0 => return None,
                ']' => return Some(index),
                _ => {}
            },
        }
    }
    None
}

/// The value after a mapping colon, without a trailing comment. `None` when
/// it is something this reader does not take apart, such as an unterminated
/// quote or a flow sequence continued on the next line.
fn value_text(rest: &str) -> Option<&str> {
    let value = rest.trim_start();
    if value.starts_with('#') {
        return Some("");
    }
    let end = if let Some(quoted) = value.strip_prefix('"') {
        closing_double_quote(quoted)? + 2
    } else if let Some(quoted) = value.strip_prefix('\'') {
        closing_single_quote(quoted)? + 2
    } else if value.starts_with('[') {
        closing_bracket(value)? + 1
    } else {
        value
            .find(" #")
            .or_else(|| value.find("\t#"))
            .unwrap_or(value.len())
    };
    let (value, after) = value.split_at(end);
    let after = after.trim_start();
    (after.is_empty() || after.starts_with('#')).then(|| value.trim_end())
}

/// A scalar this reader understands: `Some(None)` for null, `None` for
/// anything it does not (a nested collection, an anchor, a tag, a block
/// scalar, a YAML-only escape).
fn scalar(value: &str) -> Option<Option<String>> {
    if matches!(value, "" | "~" | "null" | "Null" | "NULL") {
        return Some(None);
    }
    if value.starts_with('"') {
        return serde_json::from_str::<String>(value).ok().map(Some);
    }
    if let Some(inner) = value
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
        .filter(|_| value.len() >= 2)
    {
        return Some(Some(inner.replace("''", "'")));
    }
    if value.starts_with(|character: char| "[]{}&*!|>%@`'\"".contains(character)) {
        return None;
    }
    Some(Some(value.to_string()))
}

/// A one-line flow sequence of scalars, such as `[mcp]` or `["--cwd", "/x"]`.
fn flow_sequence(value: &str) -> Option<Vec<String>> {
    let inner = value.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut items = Vec::new();
    let mut start = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, character) in inner.char_indices() {
        match quote {
            Some('"') => {
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == '"' {
                    quote = None;
                }
            }
            Some(_) => {
                if character == '\'' {
                    quote = None;
                }
            }
            None => match character {
                '"' | '\'' => quote = Some(character),
                ',' => {
                    items.push(&inner[start..index]);
                    start = index + 1;
                }
                _ => {}
            },
        }
    }
    items.push(&inner[start..]);
    items.into_iter().map(|item| scalar(item.trim())?).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executable(directory: &Path) -> PathBuf {
        let path = directory.join(format!("foremerge{}", std::env::consts::EXE_SUFFIX));
        fs::write(&path, "").unwrap();
        path
    }

    /// The layout Goose writes after a `goose configure` session, through
    /// serde_yaml: indentless sequences, `{}` and `null` values, quoting only
    /// where a plain scalar would read as something else.
    const GOOSE_WRITTEN: &str = "\
GOOSE_PROVIDER: anthropic
extensions:
  developer:
    available_tools: []
    bundled: true
    description: null
    display_name: Developer
    enabled: true
    name: developer
    timeout: 300
    type: builtin
  memory:
    args:
    - -y
    - '@modelcontextprotocol/server-memory'
    cmd: npx
    description: ''
    enabled: false
    env_keys: []
    envs: {}
    name: memory
    timeout: 300
    type: stdio
GOOSE_MODEL: claude-sonnet
GOOSE_MODE: smart_approve
";

    #[test]
    fn goose_reads_its_own_rewrite_of_the_entry_as_current() {
        let temp = tempfile::tempdir().unwrap();
        let exe = executable(temp.path());
        let command = Value::String(exe.to_string_lossy().into_owned());
        // What serde_yaml writes back after Goose next saves the file.
        let text = format!(
            "extensions:\n  foremerge:\n    enabled: true\n    type: stdio\n    name: foremerge\n    description: ''\n    cmd: {command}\n    args:\n    - mcp\n    envs: {{}}\n    env_keys: []\n    timeout: 300\n    cwd: null\n    bundled: null\nGOOSE_PROVIDER: openai\n"
        );
        let config = GooseConfig::parse(&text).unwrap();
        assert!(config.foremerge_entry().unwrap().unwrap().current());
    }

    #[test]
    fn goose_entries_that_pin_a_directory_or_are_disabled_are_not_current() {
        let temp = tempfile::tempdir().unwrap();
        let exe = executable(temp.path());
        let command = Value::String(exe.to_string_lossy().into_owned());
        for (fields, why) in [
            (
                "enabled: false\n    type: stdio\n    cmd: {c}\n    args: [mcp]",
                "disabled",
            ),
            (
                "enabled: \"true\"\n    type: stdio\n    cmd: {c}\n    args: [mcp]",
                "quoted true is a string",
            ),
            (
                "enabled: true\n    type: stdio\n    cmd: {c}\n    args: [--cwd, /repo, mcp]",
                "pinned by --cwd",
            ),
            (
                "enabled: true\n    type: stdio\n    cmd: {c}\n    args: [mcp]\n    cwd: /repo",
                "pinned by cwd",
            ),
            (
                "enabled: true\n    type: stdio\n    cmd: foremerge\n    args: [mcp]",
                "bare command",
            ),
            (
                "enabled: true\n    type: builtin\n    cmd: {c}\n    args: [mcp]",
                "not stdio",
            ),
        ] {
            let text = format!(
                "extensions:\n  foremerge:\n    {}\n",
                fields.replace("{c}", &command.to_string())
            );
            let config = GooseConfig::parse(&text).unwrap();
            let entry = config.foremerge_entry().unwrap().unwrap();
            assert!(!entry.current(), "{why}: {entry:?}");
        }
    }

    #[test]
    fn goose_refuses_layouts_it_does_not_read() {
        for (text, why) in [
            ("extensions: {developer: {enabled: true}}\n", "flow mapping"),
            ("extensions:\n- developer\n", "sequence"),
            ("extensions:\n  - developer\n", "indented sequence"),
            ("extensions:\n\tdeveloper:\n", "tab"),
            ("---\nextensions: {}\n", "document marker"),
            ("extensions: {}\nextensions: {}\n", "repeated key"),
            ("- a\n- b\n", "top-level sequence"),
            (
                "extensions:\n    developer:\n      enabled: true\n  memory:\n    enabled: true\n",
                "inconsistent indent",
            ),
            (
                "extensions:\n  foremerge:\n    enabled: true\n  foremerge:\n    enabled: true\n",
                "repeated foremerge",
            ),
            (
                "PROMPT: \"first\nsecond\"\n",
                "multi-line scalar continued at column 0",
            ),
        ] {
            assert!(GooseConfig::parse(text).is_err(), "{why}: {text:?}");
        }
    }

    #[test]
    fn goose_entries_in_shapes_it_does_not_read_are_never_current() {
        for text in [
            "extensions:\n  foremerge: {enabled: true}\n",
            "extensions:\n  foremerge:\n    cmd: \"\\x41\"\n",
            "extensions:\n  foremerge:\n    args: [a,\n      b]\n",
            "extensions:\n  foremerge:\n    args:\n      key: value\n",
            "extensions:\n  foremerge:\n    cmd: a\n    cmd: b\n",
        ] {
            let config = GooseConfig::parse(text).unwrap();
            assert!(
                matches!(config.foremerge_entry(), Some(None)),
                "{text:?} should be an entry setup cannot read"
            );
        }
    }

    #[test]
    fn the_goose_entry_setup_prints_reads_back_as_current_for_any_path() {
        let temp = tempfile::tempdir().unwrap();
        // Windows allows neither a colon nor a double quote in a name.
        let name = if cfg!(windows) {
            "dir with odd # chars and 'quotes'"
        } else {
            "dir with: odd # chars \"and\" 'quotes'"
        };
        let directory = temp.path().join(name);
        fs::create_dir(&directory).unwrap();
        let exe = executable(&directory);
        let entry = goose_entry_lines(2, &exe).join("\n");
        for text in [
            format!("extensions:\n{entry}\n"),
            GOOSE_WRITTEN.replace("GOOSE_MODEL:", &format!("{entry}\nGOOSE_MODEL:")),
            format!("GOOSE_PROVIDER: openai\nextensions:\n{entry}").replace('\n', "\r\n"),
        ] {
            let entry = GooseConfig::parse(&text)
                .unwrap()
                .foremerge_entry()
                .unwrap_or_else(|| panic!("no entry in {text}"))
                .unwrap();
            assert_eq!(entry.cmd.as_deref(), Some(exe.to_string_lossy().as_ref()));
            assert!(entry.current(), "{entry:?}");
        }
    }

    #[test]
    fn jsonc_comments_and_trailing_commas_are_read_but_strings_are_kept() {
        let text = r#"{
  // servers
  "mcpServers": {
    /* the one */ "foremerge": {"command": "/a//b", "args": ["/*", "mcp",],},
  },
  "url": "http://example.invalid/x",
}"#;
        let plain = strip_jsonc(text).unwrap();
        let value: Value = serde_json::from_str(&plain).unwrap();
        assert_eq!(value["mcpServers"]["foremerge"]["command"], "/a//b");
        assert_eq!(
            value["mcpServers"]["foremerge"]["args"],
            json!(["/*", "mcp"])
        );
        assert_eq!(value["url"], "http://example.invalid/x");
        assert_eq!(strip_jsonc("{ /* open"), None);
    }

    #[test]
    fn opencode_finds_v1_entries_before_v2_ones() {
        let document = json!({
            "mcp": {
                "foremerge": { "type": "local", "command": ["/v1"] },
                "servers": { "foremerge": { "type": "local", "command": ["/v2"] } }
            }
        });
        let (location, entry) = JsonFormat::OpenCode.find(&document).unwrap();
        assert_eq!(location, Location::OpenCodeMcp);
        assert_eq!(entry["command"][0], "/v1");
        let v2 = json!({ "mcp": { "servers": { "foremerge": { "command": ["/v2"] } } } });
        assert_eq!(
            JsonFormat::OpenCode.find(&v2).map(|(location, _)| location),
            Some(Location::OpenCodeServers)
        );
    }

    #[test]
    fn opencode_entries_must_be_enabled_local_and_end_in_mcp() {
        let temp = tempfile::tempdir().unwrap();
        let exe = executable(temp.path());
        let root = temp.path();
        let desired = JsonFormat::OpenCode.desired(&exe, root);
        assert!(JsonFormat::OpenCode.current(&desired, root));
        let mut disabled = desired.clone();
        disabled["enabled"] = json!(false);
        assert!(!JsonFormat::OpenCode.current(&disabled, root));
        let mut disabled = desired.clone();
        disabled["disabled"] = json!(true);
        assert!(!JsonFormat::OpenCode.current(&disabled, root));
        let mut remote = desired.clone();
        remote["type"] = json!("remote");
        assert!(!JsonFormat::OpenCode.current(&remote, root));
        let elsewhere = json!({
            "type": "local",
            "command": [exe.to_string_lossy(), "--cwd", "/elsewhere", "mcp"]
        });
        assert!(!JsonFormat::OpenCode.current(&elsewhere, root));
    }

    #[test]
    fn copilot_keeps_a_bare_file_bare_and_needs_a_process_type() {
        let temp = tempfile::tempdir().unwrap();
        let exe = executable(temp.path());
        let root = temp.path();
        let bare = json!({ "other": { "type": "local", "command": "x", "args": [] } });
        assert_eq!(JsonFormat::Copilot.new_location(&bare), Location::TopLevel);
        assert_eq!(
            JsonFormat::Copilot.new_location(&json!({})),
            Location::McpServers
        );
        let desired = JsonFormat::Copilot.desired(&exe, root);
        assert!(JsonFormat::Copilot.current(&desired, root));
        let mut stdio = desired.clone();
        stdio["type"] = json!("stdio");
        assert!(JsonFormat::Copilot.current(&stdio, root));
        let mut untyped = desired.clone();
        untyped.as_object_mut().unwrap().remove("type");
        assert!(!JsonFormat::Copilot.current(&untyped, root));
    }
}
