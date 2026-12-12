//! `setup` and `doctor` must agree on every platform, for every client, under
//! every name the binary is installed as. 0.5.0 shipped a doctor that rejected
//! the registration its own setup wrote whenever the binary was not named
//! exactly `foremerge`: always on Windows (`foremerge.exe`), and everywhere
//! for `fmg`. The setup and doctor tests in `e2e.rs` use a shell-script Codex
//! stub, so they only run on Unix, and nothing caught it.
//!
//! This file runs on Linux, macOS and Windows. It uses its own harness
//! (`harness = false`) so the Codex stub can be a real executable on every
//! platform: the test binary copies itself in as `codex`, `claude`, `cursor`,
//! `gemini`, `copilot`, `opencode` and `goose`, and when started under one of
//! those names it acts as that CLI instead of running tests. Windows resolves
//! a bare command to `name.exe` only, so a script stub would never be found
//! there. Every client doctor probes has a stub first on `PATH`, so no real
//! client installed on the machine is ever run.

use serde_json::{Value, json};
use std::env::consts::EXE_SUFFIX;
use std::ffi::OsStr;
use std::fs;
use std::panic;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output};
use std::sync::OnceLock;

const CLIENTS: [&str; 7] = [
    "claude", "cursor", "codex", "gemini", "copilot", "opencode", "goose",
];

/// The clients whose registration setup writes. It prints Goose's for the user
/// to add: that file holds every provider and extension they have.
const REGISTERED: [&str; 6] = ["claude", "cursor", "codex", "gemini", "copilot", "opencode"];

/// What `goose configure` leaves behind.
const GOOSE_CONFIGURED: &str = "\
GOOSE_PROVIDER: openai
extensions:
  developer:
    bundled: true
    display_name: Developer
    enabled: true
    name: developer
    timeout: 300
    type: builtin
GOOSE_MODEL: gpt-4o
";

/// Where the copied client stubs live, set once by `main`.
static STUB_DIR: OnceLock<PathBuf> = OnceLock::new();

type Test = (&'static str, fn());

const TESTS: [Test; 7] = [
    (
        "setup_then_doctor_agree_for_every_client_and_binary_name",
        setup_then_doctor_agree_for_every_client_and_binary_name,
    ),
    (
        "doctors_force_step_repairs_a_stale_registration_under_every_name",
        doctors_force_step_repairs_a_stale_registration_under_every_name,
    ),
    (
        "doctor_in_an_unconfigured_worktree_names_the_setup_to_run_there",
        doctor_in_an_unconfigured_worktree_names_the_setup_to_run_there,
    ),
    (
        "doctor_never_names_setup_for_a_file_setup_will_not_rewrite",
        doctor_never_names_setup_for_a_file_setup_will_not_rewrite,
    ),
    (
        "goose_waits_for_its_own_first_run_and_doctor_says_so",
        goose_waits_for_its_own_first_run_and_doctor_says_so,
    ),
    (
        "goose_setup_prints_an_entry_that_doctor_accepts_once_pasted",
        goose_setup_prints_an_entry_that_doctor_accepts_once_pasted,
    ),
    (
        "force_moves_every_client_to_the_binary_that_ran_it",
        force_moves_every_client_to_the_binary_that_ran_it,
    ),
];

fn main() {
    let rest: Vec<String> = std::env::args().skip(1).collect();
    // The copies are real files, so the running executable's own name says
    // which CLI to be. argv[0] is whatever the caller typed (`codex`, or a
    // resolved path), which differs by platform.
    let this = std::env::current_exe().expect("locate the running executable");
    match this.file_stem().and_then(OsStr::to_str) {
        Some("codex") => process::exit(codex_stub(&rest)),
        Some("claude" | "cursor" | "gemini" | "copilot" | "opencode" | "goose") => {
            process::exit(version_only_stub(&rest))
        }
        _ => {}
    }

    let options = Options::parse(&rest);
    let selected: Vec<Test> = TESTS
        .into_iter()
        .filter(|(name, _)| options.selects(name))
        .collect();
    if options.list {
        for (name, _) in &selected {
            println!("{name}: test");
        }
        return;
    }

    let stubs = tempfile::tempdir().expect("create stub directory");
    install_stubs(stubs.path());
    STUB_DIR
        .set(stubs.path().to_path_buf())
        .expect("stub directory is set once");

    println!("\nrunning {} tests", selected.len());
    let mut failed = Vec::new();
    for (name, test) in &selected {
        let outcome = panic::catch_unwind(test);
        println!(
            "test {name} ... {}",
            if outcome.is_ok() { "ok" } else { "FAILED" }
        );
        if outcome.is_err() {
            failed.push(*name);
        }
    }
    println!(
        "\ntest result: {}. {} passed; {} failed",
        if failed.is_empty() { "ok" } else { "FAILED" },
        selected.len() - failed.len(),
        failed.len()
    );
    // process::exit skips destructors, so remove the stubs first.
    drop(stubs);
    if !failed.is_empty() {
        process::exit(1);
    }
}

/// The subset of libtest's command line this harness honours, so `cargo test`
/// and runners built on it select the same tests they would elsewhere.
#[derive(Default)]
struct Options {
    filters: Vec<String>,
    skips: Vec<String>,
    exact: bool,
    list: bool,
    /// Nothing here is `#[ignore]`d, so a run or listing of only ignored tests
    /// selects nothing.
    ignored_only: bool,
}

impl Options {
    fn parse(args: &[String]) -> Options {
        let mut options = Options::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--list" => options.list = true,
                "--exact" => options.exact = true,
                "--ignored" => options.ignored_only = true,
                "--skip" => options.skips.extend(args.next().cloned()),
                // libtest options that take a value as the next argument.
                "--test-threads" | "--format" | "--color" | "--logfile" | "-Z"
                | "--shuffle-seed" | "--report-time" => {
                    args.next();
                }
                flag if flag.starts_with('-') => {}
                filter => options.filters.push(filter.to_string()),
            }
        }
        options
    }

    fn selects(&self, name: &str) -> bool {
        let matches = |pattern: &String| {
            if self.exact {
                name == pattern
            } else {
                name.contains(pattern.as_str())
            }
        };
        !self.ignored_only
            && (self.filters.is_empty() || self.filters.iter().any(matches))
            && !self.skips.iter().any(matches)
    }
}

// ---------------------------------------------------------------------------
// Client stubs
// ---------------------------------------------------------------------------

fn install_stubs(directory: &Path) {
    let this = std::env::current_exe().expect("locate the test binary");
    for client in CLIENTS {
        fs::copy(&this, directory.join(format!("{client}{EXE_SUFFIX}")))
            .unwrap_or_else(|error| panic!("install the {client} stub: {error}"));
    }
}

/// `--version` is all doctor asks of every client but Codex; their MCP
/// registrations are files Foremerge reads itself.
fn version_only_stub(args: &[String]) -> i32 {
    if args == ["--version"] {
        println!("client-stub 0.0.0");
        0
    } else {
        1
    }
}

/// The `codex mcp` subcommands Foremerge calls, backed by one JSON file named
/// by `CODEX_STUB_STATE`. Mirrors the Unix shell stub in `e2e.rs`.
fn codex_stub(args: &[String]) -> i32 {
    let Some(state) = std::env::var_os("CODEX_STUB_STATE").map(PathBuf::from) else {
        eprintln!("codex-stub: CODEX_STUB_STATE is not set");
        return 2;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--version"] => {
            println!("codex-stub 0.0.0");
            0
        }
        ["mcp", "get", "foremerge", ..] => match fs::read_to_string(&state) {
            Ok(entry) => {
                print!("{entry}");
                0
            }
            Err(_) => 1,
        },
        ["mcp", "list"] => {
            if state.is_file() {
                println!("foremerge");
            }
            0
        }
        ["mcp", "add", "foremerge", rest @ ..] => {
            let rest = match rest {
                ["--", rest @ ..] => rest,
                rest => rest,
            };
            let [command, args @ ..] = rest else {
                return 1;
            };
            let entry = json!({ "command": command, "args": args });
            fs::write(&state, entry.to_string()).map_or(1, |()| 0)
        }
        ["mcp", "remove", "foremerge"] => {
            let _ = fs::remove_file(&state);
            0
        }
        _ => 1,
    }
}

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

struct Fixture {
    temp: tempfile::TempDir,
    root: PathBuf,
    codex_state: PathBuf,
    /// Goose's user configuration, under the fixture's `GOOSE_PATH_ROOT`.
    goose_config: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let temp = tempfile::tempdir().expect("create fixture directory");
        let root = temp.path().join("repo");
        fs::create_dir(&root).expect("create repository directory");
        let codex_state = temp.path().join("codex-mcp.json");
        let goose_config = temp.path().join("goose-root/config/config.yaml");
        fs::create_dir_all(goose_config.parent().expect("config has a directory"))
            .expect("create Goose configuration directory");
        fs::write(&goose_config, GOOSE_CONFIGURED).expect("write Goose configuration");
        let fixture = Fixture {
            temp,
            root,
            codex_state,
            goose_config,
        };
        for args in [
            &["init", "--quiet"][..],
            &["config", "user.name", "Foremerge Test"],
            &["config", "user.email", "foremerge-test@example.invalid"],
            &["config", "commit.gpgsign", "false"],
            &[
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "initial fixture",
            ],
        ] {
            let output = fixture.command("git").args(args).output().expect("run git");
            assert!(output.status.success(), "git {args:?}: {output:?}");
        }
        fixture
    }

    /// A command that finds the client stubs first on PATH, keeps the Codex
    /// registration and Goose's user configuration inside this fixture, and
    /// cannot see the real home directory's installations or configuration.
    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let stubs = STUB_DIR.get().expect("stubs are installed").clone();
        let mut paths = vec![stubs];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let mut command = Command::new(program);
        command
            .current_dir(&self.root)
            .env("PATH", std::env::join_paths(paths).expect("join PATH"))
            .env("CODEX_STUB_STATE", &self.codex_state)
            .env("HOME", self.temp.path())
            .env("USERPROFILE", self.temp.path())
            .env("XDG_CONFIG_HOME", self.temp.path().join(".config"))
            .env("APPDATA", self.temp.path().join("AppData"))
            .env("GOOSE_PATH_ROOT", self.temp.path().join("goose-root"));
        command
    }

    /// Runs foremerge and returns its envelope, whether or not it succeeded.
    fn foremerge_output(&self, binary: &Path, args: &[&str]) -> (bool, Value) {
        let output = self
            .command(binary)
            .arg("--json")
            .arg("--cwd")
            .arg(&self.root)
            .args(args)
            .output()
            .expect("run foremerge");
        (output.status.success(), parse(&output))
    }

    fn foremerge(&self, binary: &Path, args: &[&str]) -> Value {
        self.foremerge_in(binary, &self.root, args)
    }

    /// Runs `binary` against the checkout at `cwd`, a worktree of this
    /// fixture's repository or the repository itself.
    fn foremerge_in(&self, binary: &Path, cwd: &Path, args: &[&str]) -> Value {
        let output = self
            .command(binary)
            .arg("--json")
            .arg("--cwd")
            .arg(cwd)
            .args(args)
            .output()
            .expect("run foremerge");
        let value = parse(&output);
        assert!(
            output.status.success() && value["ok"] == true,
            "{} {args:?} failed: {value}",
            binary.display()
        );
        value
    }

    /// Doctor run under the same name that ran setup. Under the other name it
    /// rightly warns that the client launches a binary it did not run: it
    /// cannot tell an `fmg` from this build from one an older install left
    /// behind without running it.
    fn doctor(&self, binary: &Path, client: &str) -> Value {
        let doctor = self.foremerge(binary, &["doctor", "--client", client]);
        doctor["data"]["clients"][0].clone()
    }

    /// Registers `binary` with `client`, adding the entry by hand where setup
    /// only prints it.
    fn register(&self, binary: &Path, client: &str) {
        let setup = self.foremerge(binary, &["setup", client]);
        if client == "goose" {
            self.paste_goose_entry(&setup["data"]["clients"][0]);
        }
    }

    /// Does what setup's Goose step says: puts the lines it printed under
    /// `extensions:`, exactly as printed, in place of any entry there.
    fn paste_goose_entry(&self, report: &Value) {
        let step = report["next_step"]
            .as_str()
            .unwrap_or_else(|| panic!("setup prints no Goose entry: {report}"));
        let (_, entry) = step
            .split_once('\n')
            .unwrap_or_else(|| panic!("the step holds no entry: {step}"));
        fs::write(
            &self.goose_config,
            GOOSE_CONFIGURED.replace("extensions:\n", &format!("extensions:\n{entry}\n")),
        )
        .expect("add the printed Goose entry");
    }

    /// The client's project or user configuration file.
    fn config_file(&self, client: &str) -> PathBuf {
        match client {
            "codex" => self.codex_state.clone(),
            "claude" => self.root.join(".mcp.json"),
            "cursor" => self.root.join(".cursor/mcp.json"),
            "gemini" => self.root.join(".gemini/settings.json"),
            "copilot" => self.root.join(".github/mcp.json"),
            "opencode" => self.root.join("opencode.json"),
            "goose" => self.goose_config.clone(),
            other => panic!("unknown client {other}"),
        }
    }

    /// The `foremerge` MCP command this client is registered to launch.
    fn registered_command(&self, client: &str) -> Option<String> {
        let file = self.config_file(client);
        if client == "goose" {
            // Setup prints the command as a double-quoted scalar, which is a
            // JSON string.
            let text = fs::read_to_string(file).ok()?;
            let entry = text.split("\n  foremerge:\n").nth(1)?;
            let line = entry
                .lines()
                .map(str::trim_start)
                .find(|line| line.starts_with("cmd: "))?;
            return serde_json::from_str(&line["cmd: ".len()..]).ok();
        }
        let pointer = match client {
            "codex" => "/command",
            "opencode" => "/mcp/foremerge/command/0",
            _ => "/mcpServers/foremerge/command",
        };
        let value: Value = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
        value.pointer(pointer)?.as_str().map(str::to_string)
    }

    /// Writes a registration that names a binary that no longer exists, the
    /// state a deleted or moved install leaves behind.
    fn write_stale_registration(&self, client: &str) {
        let gone = self
            .temp
            .path()
            .join("uninstalled")
            .join(format!("foremerge{EXE_SUFFIX}"));
        let command = gone.to_string_lossy();
        let entry = json!({ "command": command, "args": ["mcp"] });
        let file = self.config_file(client);
        let text = match client {
            "codex" => entry.to_string(),
            "claude" | "cursor" | "gemini" => {
                json!({ "mcpServers": { "foremerge": entry } }).to_string()
            }
            "copilot" => json!({
                "mcpServers": {
                    "foremerge": { "type": "local", "command": command, "args": ["mcp"] }
                }
            })
            .to_string(),
            "opencode" => json!({
                "mcp": { "foremerge": { "type": "local", "command": [command, "mcp"] } }
            })
            .to_string(),
            "goose" => GOOSE_CONFIGURED.replace(
                "extensions:\n",
                &format!(
                    "extensions:\n  foremerge:\n    enabled: true\n    type: stdio\n    cmd: {}\n    args:\n    - mcp\n",
                    Value::String(command.into_owned())
                ),
            ),
            other => panic!("unknown client {other}"),
        };
        fs::create_dir_all(file.parent().expect("registration has a directory"))
            .expect("create registration directory");
        fs::write(file, text).expect("write stale registration");
    }
}

fn parse(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout was not one JSON value: {error}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn foremerge_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_foremerge"))
}

/// Every name the binary is installed under.
fn binaries() -> [&'static Path; 2] {
    [foremerge_bin(), Path::new(env!("CARGO_BIN_EXE_fmg"))]
}

/// Whether two paths name the same file. Windows runners hand out temp paths
/// in 8.3 short form, so compare canonical forms rather than strings.
fn same_file(left: &Path, right: &Path) -> bool {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    canonical(left) == canonical(right)
}

fn assert_registers(fixture: &Fixture, client: &str, binary: &Path) {
    let registered = fixture
        .registered_command(client)
        .unwrap_or_else(|| panic!("{client}: no registration was written"));
    assert!(
        same_file(Path::new(&registered), binary),
        "{client}: setup registers the binary that ran it; expected {}, got {registered}",
        binary.display()
    );
}

/// The setup report names the binary the client will launch, whether setup
/// wrote the registration or found it already current.
fn assert_reports_launch(client: &str, report: &Value, binary: &Path) {
    let launched = report["mcp_command"]
        .as_str()
        .unwrap_or_else(|| panic!("{client}: setup names no launched binary: {report}"));
    assert!(
        same_file(Path::new(launched), binary),
        "{client}: expected {}, got {launched}",
        binary.display()
    );
}

/// Doctor, run under `doctor_binary`, reports `client` fully set up.
fn assert_configured(fixture: &Fixture, client: &str, doctor_binary: &Path) -> Value {
    let diagnostic = fixture.doctor(doctor_binary, client);
    let context = format!(
        "{client}, doctor run as {}: {diagnostic}",
        doctor_binary.display()
    );
    assert_eq!(diagnostic["mcp_configured"], true, "{context}");
    assert_eq!(diagnostic["skill_current"], true, "{context}");
    assert_eq!(diagnostic["ready"], true, "{context}");
    assert_eq!(diagnostic["next_step"], Value::Null, "{context}");
    diagnostic
}

/// Set up and diagnosed under the same name: nothing left to do or warn about.
fn assert_ready(fixture: &Fixture, client: &str, binary: &Path) {
    let diagnostic = assert_configured(fixture, client, binary);
    assert_eq!(
        diagnostic["warning"],
        Value::Null,
        "{client}, set up and diagnosed as {}: {diagnostic}",
        binary.display()
    );
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

fn setup_then_doctor_agree_for_every_client_and_binary_name() {
    for binary in binaries() {
        for client in REGISTERED {
            let fixture = Fixture::new();
            let setup = fixture.foremerge(binary, &["setup", client]);
            let report = &setup["data"]["clients"][0];
            assert_eq!(report["mcp_configured"], true, "{client}: {report}");
            assert_eq!(report["error"], Value::Null, "{client}: {report}");
            assert_reports_launch(client, report, binary);
            assert_registers(&fixture, client, binary);
            assert_ready(&fixture, client, binary);

            // Setup again must recognise its own registration rather than
            // refusing it as someone else's (ALREADY_EXISTS on Windows in 0.5.0).
            let again = fixture.foremerge(binary, &["setup", client]);
            let report = &again["data"]["clients"][0];
            assert_eq!(report["mcp"]["status"], "unchanged", "{client}: {report}");
            assert_eq!(report["error"], Value::Null, "{client}: {report}");
            assert_reports_launch(client, report, binary);
            assert_ready(&fixture, client, binary);
        }
    }
}

/// Doctor must never recommend a command that, once run, leaves its verdict
/// unchanged. 0.5.0 broke this on Windows: doctor asked for `setup --force`,
/// which rewrote the same `.exe` path, which doctor rejected again.
fn doctors_force_step_repairs_a_stale_registration_under_every_name() {
    for binary in binaries() {
        for client in REGISTERED {
            let fixture = Fixture::new();
            fixture.foremerge(binary, &["setup", client, "--skip-mcp"]);
            fixture.write_stale_registration(client);

            let diagnostic = fixture.doctor(binary, client);
            assert_eq!(diagnostic["ready"], false, "{client}: {diagnostic}");
            let step = diagnostic["next_step"]
                .as_str()
                .unwrap_or_else(|| panic!("{client}: doctor names no next step: {diagnostic}"));
            let suggested = step
                .split('`')
                .nth(1)
                .unwrap_or_else(|| panic!("{client}: next step names no command: {step}"));
            let mut words = suggested.split_whitespace();
            assert_eq!(words.next(), Some("foremerge"), "{client}: {step}");
            let args: Vec<&str> = words.collect();
            assert!(args.contains(&"--force"), "{client}: {step}");

            // Run exactly what doctor said. The step names `foremerge` whichever
            // name doctor ran under, so that is the binary a user would run.
            fixture.foremerge(foremerge_bin(), &args);
            assert_registers(&fixture, client, foremerge_bin());
            assert_ready(&fixture, client, foremerge_bin());

            // Doctor under the name that gave the advice must agree the
            // registration is repaired. Under `fmg` it also says, rightly,
            // that the client now launches a different binary than itself.
            let diagnostic = assert_configured(&fixture, client, binary);
            if binary != foremerge_bin() {
                let warning = diagnostic["warning"].as_str().unwrap_or_else(|| {
                    panic!("{client}: doctor as fmg must name the binary the client launches: {diagnostic}")
                });
                let registered = fixture
                    .registered_command(client)
                    .expect("the repaired registration is readable");
                assert!(warning.contains(&registered), "{client}: {warning}");
            }
        }
    }
}

/// Setup configures only the checkout it runs in. In a worktree that has no
/// configuration, doctor must say so, name the worktree that has it, and name
/// a command that, run exactly as given in that worktree, makes it ready.
/// Worktree paths come from Git in forward-slash form on Windows, so this is
/// where a path comparison that only works on Unix would show.
fn doctor_in_an_unconfigured_worktree_names_the_setup_to_run_there() {
    let binary = foremerge_bin();
    for client in CLIENTS {
        let fixture = Fixture::new();
        let worktree = fixture.temp.path().join("feature");
        let output = fixture
            .command("git")
            .args(["worktree", "add", "--quiet", "-b", "feature"])
            .arg(&worktree)
            .output()
            .expect("run git worktree add");
        assert!(output.status.success(), "git worktree add: {output:?}");
        let canonical = |path: &Path| {
            path.canonicalize()
                .expect("canonicalize")
                .display()
                .to_string()
        };
        let next_step = |cwd: &Path| -> String {
            let doctor = fixture.foremerge_in(binary, cwd, &["doctor", "--client", client]);
            doctor["data"]["clients"][0]["next_step"]
                .as_str()
                .unwrap_or_else(|| panic!("{client}: doctor names no next step: {doctor}"))
                .to_string()
        };

        fixture.register(binary, client);
        let step = next_step(&worktree);
        assert!(
            step.contains(&format!("from this worktree ({})", canonical(&worktree)))
                && step.contains("configures only the checkout it runs in")
                && step.contains(&format!(
                    "{} has {client} configuration",
                    canonical(&fixture.root)
                )),
            "{client}: {step}"
        );

        let suggested = step
            .split('`')
            .nth(1)
            .unwrap_or_else(|| panic!("{client}: next step names no command: {step}"));
        let mut words = suggested.split_whitespace();
        assert_eq!(words.next(), Some("foremerge"), "{client}: {step}");
        let args: Vec<&str> = words.collect();
        fixture.foremerge_in(binary, &worktree, &args);
        let doctor = fixture.foremerge_in(binary, &worktree, &["doctor", "--client", client]);
        let diagnostic = &doctor["data"]["clients"][0];
        assert_eq!(diagnostic["ready"], true, "{client}: {diagnostic}");
        assert_eq!(
            diagnostic["next_step"],
            Value::Null,
            "{client}: {diagnostic}"
        );
    }
}

/// Gemini CLI, Copilot CLI and OpenCode all read JSON with comments and
/// trailing commas. Setup reads such a file but never rewrites it, since that
/// would drop them. Doctor must not send the user to a setup that refuses,
/// and an entry the user added by hand must count as configured.
fn doctor_never_names_setup_for_a_file_setup_will_not_rewrite() {
    let binary = foremerge_bin();
    let command = binary.to_string_lossy().into_owned();
    for client in ["gemini", "copilot", "opencode"] {
        let fixture = Fixture::new();
        fixture.foremerge(binary, &["setup", client, "--skip-mcp"]);
        let root = fixture
            .root
            .canonicalize()
            .expect("canonicalize repository root");
        let root = root.to_string_lossy();
        let (unreadable, by_hand) = match client {
            "gemini" => (
                "{\n  // mine\n  \"theme\": \"dark\",\n  \"mcpServers\": {},\n}\n".to_string(),
                format!(
                    "{{\n  // mine\n  \"theme\": \"dark\",\n  \"mcpServers\": {{\"foremerge\": {}}},\n}}\n",
                    json!({ "command": command, "args": ["--cwd", root, "mcp"] })
                ),
            ),
            "copilot" => (
                "{\n  // mine\n  \"mcpServers\": {\"other\": {\"type\": \"local\", \"command\": \"x\", \"args\": []}},\n}\n".to_string(),
                format!(
                    "{{\n  // mine\n  \"mcpServers\": {{\"foremerge\": {}}},\n}}\n",
                    json!({ "type": "local", "command": command, "args": ["--cwd", root, "mcp"] })
                ),
            ),
            "opencode" => (
                "{\n  /* mine */\n  \"mcp\": {\"other\": {\"type\": \"local\", \"command\": [\"x\"]}},\n}\n".to_string(),
                format!(
                    "{{\n  /* mine */\n  \"mcp\": {{\"foremerge\": {}}},\n}}\n",
                    json!({ "type": "local", "command": [command, "--cwd", root, "mcp"] })
                ),
            ),
            other => panic!("unknown client {other}"),
        };
        let file = fixture.config_file(client);
        fs::create_dir_all(file.parent().expect("config has a directory"))
            .expect("create config directory");
        fs::write(&file, &unreadable).expect("write client configuration");

        let diagnostic = fixture.doctor(binary, client);
        assert_eq!(diagnostic["ready"], false, "{client}: {diagnostic}");
        let step = diagnostic["next_step"].as_str().unwrap_or_default();
        assert!(step.contains("by hand"), "{client}: {diagnostic}");

        for args in [&["setup", client][..], &["setup", client, "--force"]] {
            let (succeeded, value) = fixture.foremerge_output(binary, args);
            assert!(!succeeded, "{client} {args:?} must refuse: {value}");
            assert_eq!(value["error"]["code"], "INVALID_INPUT", "{client}: {value}");
            assert!(
                value["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("by hand")),
                "{client}: the refusal must show the entry to add: {value}"
            );
            assert_eq!(
                fs::read_to_string(&file).expect("read client configuration"),
                unreadable,
                "{client} {args:?} must leave the file exactly as it was"
            );
        }

        // An entry added by hand is configured, and setup leaves the file,
        // comments and all, exactly as it is.
        fs::write(&file, &by_hand).expect("write hand-edited configuration");
        let setup = fixture.foremerge(binary, &["setup", client]);
        let report = &setup["data"]["clients"][0];
        assert_eq!(report["mcp"]["status"], "unchanged", "{client}: {report}");
        assert_eq!(report["mcp_configured"], true, "{client}: {report}");
        assert_eq!(fs::read_to_string(&file).unwrap(), by_hand, "{client}");
        assert_ready(&fixture, client, binary);
    }
}

/// Goose runs its first-time setup only while it has no configuration file,
/// so setup must not create one. It installs the skill, says what to run, and
/// doctor agrees.
fn goose_waits_for_its_own_first_run_and_doctor_says_so() {
    let binary = foremerge_bin();
    let fixture = Fixture::new();
    fs::remove_file(&fixture.goose_config).expect("remove Goose configuration");

    let setup = fixture.foremerge(binary, &["setup", "goose"]);
    let report = &setup["data"]["clients"][0];
    assert_eq!(report["error"], Value::Null, "{report}");
    assert_eq!(report["mcp_configured"], false, "{report}");
    assert_eq!(report["mcp"], Value::Null, "{report}");
    assert!(
        report["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("goose configure")),
        "{report}"
    );
    assert!(
        !fixture.goose_config.exists(),
        "setup must not create Goose's configuration"
    );
    assert!(
        fixture
            .root
            .join(".agents/skills/foremerge/SKILL.md")
            .is_file(),
        "the skill goes where Goose looks for project skills"
    );

    let diagnostic = fixture.doctor(binary, "goose");
    assert_eq!(diagnostic["ready"], false, "{diagnostic}");
    assert!(
        diagnostic["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("goose configure")),
        "{diagnostic}"
    );
}

/// Setup never edits Goose's user configuration, with or without `--force`,
/// whatever is in it. It prints the entry, and the entry it prints is one
/// doctor accepts.
fn goose_setup_prints_an_entry_that_doctor_accepts_once_pasted() {
    for binary in binaries() {
        let fixture = Fixture::new();
        // A flow mapping: valid YAML, but not the layout Goose writes, so
        // doctor says it cannot tell rather than guessing.
        let flow = "GOOSE_PROVIDER: openai\nextensions: {developer: {enabled: true, type: builtin, name: developer}}\n";
        fixture.write_stale_registration("goose");
        let stale = fs::read_to_string(&fixture.goose_config).expect("read Goose configuration");
        for (before, words) in [
            (GOOSE_CONFIGURED, "Add this"),
            (stale.as_str(), "Replace the `foremerge` entry"),
            (flow, "Add this"),
        ] {
            fs::write(&fixture.goose_config, before).expect("write Goose configuration");
            for args in [&["setup", "goose"][..], &["setup", "goose", "--force"]] {
                let setup = fixture.foremerge(binary, args);
                let report = &setup["data"]["clients"][0];
                assert_eq!(report["error"], Value::Null, "{report}");
                assert_eq!(report["mcp"], Value::Null, "{report}");
                assert_eq!(report["mcp_configured"], false, "{report}");
                assert!(
                    report["next_step"]
                        .as_str()
                        .is_some_and(|step| step.starts_with(words)),
                    "{args:?}: {report}"
                );
                assert_eq!(
                    fs::read_to_string(&fixture.goose_config).expect("read Goose configuration"),
                    before,
                    "{args:?}: setup must leave Goose's configuration alone"
                );
            }
            let diagnostic = fixture.doctor(binary, "goose");
            assert_eq!(diagnostic["ready"], false, "{diagnostic}");
            let step = diagnostic["next_step"].as_str().unwrap_or_default();
            assert!(
                step.contains("`foremerge setup goose`") && !step.contains("--force"),
                "doctor must name the command that prints the entry: {diagnostic}"
            );
        }

        fs::write(&fixture.goose_config, GOOSE_CONFIGURED).expect("write Goose configuration");
        fixture.register(binary, "goose");
        assert_registers(&fixture, "goose", binary);
        assert_ready(&fixture, "goose", binary);
        let again = fixture.foremerge(binary, &["setup", "goose"]);
        let report = &again["data"]["clients"][0];
        assert_eq!(report["mcp_configured"], true, "{report}");
        assert_eq!(report["next_step"], Value::Null, "{report}");
        assert_reports_launch("goose", report, binary);
    }
}

/// A working entry for another Foremerge is kept by a plain setup, and moved
/// by `--force`, which is how a user switches a client to a new install.
fn force_moves_every_client_to_the_binary_that_ran_it() {
    let [first, second] = binaries();
    for client in REGISTERED {
        let fixture = Fixture::new();
        fixture.foremerge(first, &["setup", client]);
        fixture.foremerge(second, &["setup", client]);
        assert_registers(&fixture, client, first);

        let forced = fixture.foremerge(second, &["setup", client, "--force"]);
        let report = &forced["data"]["clients"][0];
        assert_eq!(report["mcp"]["status"], "written", "{client}: {report}");
        assert_registers(&fixture, client, second);
        assert_ready(&fixture, client, second);

        // Nothing left to move, so nothing is written. Codex keeps its own
        // registration, which `--force` always adds again.
        if client == "codex" {
            continue;
        }
        let again = fixture.foremerge(second, &["setup", client, "--force"]);
        let report = &again["data"]["clients"][0];
        assert_eq!(report["mcp"]["status"], "unchanged", "{client}: {report}");
    }
}
