//! One agent changes a function, another starts calling it. Their branches
//! merge without a Git conflict and the result is broken, so Foremerge has to
//! say so while both can still act.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

struct Repo {
    _temp: TempDir,
    one: PathBuf,
    two: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn foremerge(dir: &Path, args: &[&str]) -> Value {
    let output = Command::new(assert_cmd::cargo::cargo_bin!("foremerge"))
        .arg("--cwd")
        .arg(dir)
        .arg("--json")
        .args(args)
        .output()
        .expect("foremerge runs");
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        output.status.success(),
        "foremerge {args:?}: {text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str::<Value>(&text).expect("JSON answer")["data"].clone()
}

fn repo() -> Repo {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("repo");
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Test"]);
    git(&root, &["config", "user.email", "test@example.invalid"]);
    std::fs::write(
        root.join("pkg/strutils.py"),
        "def cardinalize(noun, count):\n    return noun if count == 1 else noun + 's'\n\n\ndef slugify(text):\n    return text.lower()\n",
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "Start"]);
    let (one, two) = (temp.path().join("one"), temp.path().join("two"));
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task1",
            one.to_str().unwrap(),
        ],
    );
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task2",
            two.to_str().unwrap(),
        ],
    );
    foremerge(&root, &["init"]);
    Repo {
        _temp: temp,
        one,
        two,
    }
}

fn agent(dir: &Path, name: &str) -> String {
    let dir_text = dir.to_str().unwrap();
    foremerge(
        dir,
        &["agent", "register", "--name", name, "--worktree", dir_text],
    )["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn plan(dir: &Path, agent: &str, task: &str, summary: &str, scopes: &[&str]) -> Value {
    let mut args = vec![
        "intent",
        "publish",
        "--agent",
        agent,
        "--task",
        task,
        "--summary",
        summary,
    ];
    for scope in scopes {
        args.extend(["--scope", scope]);
    }
    foremerge(dir, &args)
}

fn publish(dir: &Path, agent: &str, plan: &Value, scope: &str, file: &str, text: &str) -> Value {
    let intent = plan["intent"]["id"].as_str().unwrap();
    foremerge(
        dir,
        &[
            "work", "claim", "--agent", agent, "--intent", intent, "--scope", scope,
        ],
    );
    foremerge(dir, &["work", "start", intent, "--agent", agent]);
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "Work"]);
    foremerge(
        dir,
        &[
            "changeset",
            "publish",
            "--agent",
            agent,
            "--intent",
            intent,
            "--summary",
            "Done",
        ],
    )
}

const CALLER: &str = "from pkg.strutils import cardinalize\n\n\ndef describe(noun, count):\n    return f'{count} {cardinalize(noun, count)}'\n";
const RENAMED: &str = "def pluralize_for_count(noun, count):\n    return noun if count == 1 else noun + 's'\n\n\ndef slugify(text):\n    return text.lower()\n";

fn kinds(value: &Value) -> Vec<String> {
    value["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|conflict| conflict["kind"].as_str().unwrap().to_string())
        .collect()
}

/// The caller never says it uses the function. Publishing its code finds it.
#[test]
fn new_code_calling_a_function_another_plan_renames_is_reported_when_published() {
    let repo = repo();
    let (one, two) = (agent(&repo.one, "renamer"), agent(&repo.two, "reporter"));
    let rename = plan(
        &repo.one,
        &one,
        "rename",
        "Rename cardinalize",
        &["symbol:strutils.cardinalize=rename"],
    );
    let report = plan(
        &repo.two,
        &two,
        "report",
        "Add a report module",
        &["file:pkg/report.py=add"],
    );
    assert!(kinds(&report).is_empty(), "nothing declares the connection");

    let published = publish(
        &repo.two,
        &two,
        &report,
        "file:pkg/report.py",
        "pkg/report.py",
        CALLER,
    );
    let warnings = published["warnings"].as_array().expect("warnings");
    assert_eq!(warnings.len(), 1, "{published}");
    let warning = warnings[0].as_str().unwrap();
    assert!(warning.contains("pkg/report.py:5"), "{warning}");
    assert!(
        warning.contains(rename["intent"]["id"].as_str().unwrap()),
        "{warning}"
    );
    assert_eq!(published["open_conflicts"]["count"], 1);
}

/// The caller finished first. The plan to rename hears about it before any
/// code is written, and is told which branch to build on.
#[test]
fn planning_to_change_a_function_finished_work_already_calls_is_reported_at_once() {
    let repo = repo();
    let (one, two) = (agent(&repo.one, "renamer"), agent(&repo.two, "reporter"));
    let report = plan(
        &repo.two,
        &two,
        "report",
        "Add a report module",
        &["file:pkg/report.py=add"],
    );
    publish(
        &repo.two,
        &two,
        &report,
        "file:pkg/report.py",
        "pkg/report.py",
        CALLER,
    );

    let rename = plan(
        &repo.one,
        &one,
        "rename",
        "Rename cardinalize",
        &["symbol:strutils.cardinalize=rename"],
    );
    assert_eq!(kinds(&rename), ["changed_dependency"]);
    let conflict = &rename["conflicts"][0];
    assert_eq!(conflict["severity"], "MEDIUM");
    assert_eq!(conflict["evidence"]["asserted"], false);
    let warning = rename["warnings"][0].as_str().unwrap();
    assert!(warning.contains("branch `task2`"), "{warning}");

    // Publishing the rename sees the same pair again, as the same conflict.
    let renamed = publish(
        &repo.one,
        &one,
        &rename,
        "symbol:strutils.cardinalize",
        "pkg/strutils.py",
        RENAMED,
    );
    assert_eq!(renamed["open_conflicts"]["count"], 1);
}

/// Saying so in the plan finds it first, and as a fact.
#[test]
fn declaring_what_a_plan_uses_finds_the_rename_before_any_code() {
    let repo = repo();
    let (one, two) = (agent(&repo.one, "renamer"), agent(&repo.two, "reporter"));
    plan(
        &repo.one,
        &one,
        "rename",
        "Rename cardinalize",
        &["symbol:strutils.cardinalize=rename"],
    );
    let report = plan(
        &repo.two,
        &two,
        "report",
        "Add a report module",
        &["file:pkg/report.py=add", "symbol:strutils.cardinalize=use"],
    );
    assert_eq!(kinds(&report), ["destructive_vs_additive"]);
    assert_eq!(report["conflicts"][0]["severity"], "HIGH");
}

/// Independent work stays quiet, through plans and published code alike.
#[test]
fn work_that_does_not_touch_the_changed_function_is_not_reported() {
    let repo = repo();
    let (one, two) = (agent(&repo.one, "renamer"), agent(&repo.two, "slugger"));
    let rename = plan(
        &repo.one,
        &one,
        "rename",
        "Rename cardinalize",
        &["symbol:strutils.cardinalize=rename"],
    );
    let links = plan(
        &repo.two,
        &two,
        "links",
        "Add link building",
        &["file:pkg/links.py=add", "symbol:strutils.slugify=use"],
    );
    assert!(kinds(&links).is_empty());
    let published = publish(
        &repo.two,
        &two,
        &links,
        "file:pkg/links.py",
        "pkg/links.py",
        "from pkg.strutils import slugify\n\n\ndef link(text):\n    return '/' + slugify(text)\n",
    );
    assert!(published.get("warnings").is_none(), "{published}");
    assert_eq!(published["open_conflicts"]["count"], 0);
    let renamed = publish(
        &repo.one,
        &one,
        &rename,
        "symbol:strutils.cardinalize",
        "pkg/strutils.py",
        RENAMED,
    );
    assert!(renamed.get("warnings").is_none(), "{renamed}");
}
