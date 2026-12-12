//! The published JSON Schemas, used as a reader outside this crate would use
//! them: the files on disk against what the real binary prints.

use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn schema(file: &str, definition: Option<&str>) -> jsonschema::Validator {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs/schemas/v1")
        .join(file);
    let mut schema: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    if let Some(definition) = definition {
        schema["$ref"] = json!(format!("#/$defs/{definition}"));
    }
    jsonschema::validator_for(&schema).unwrap()
}

fn foremerge(repo: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_foremerge"))
        .env_remove("FOREMERGE_DB")
        .arg("--cwd")
        .arg(repo)
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    serde_json::from_slice::<Value>(&output.stdout).unwrap()["data"].take()
}

#[test]
fn what_the_binary_prints_matches_the_published_files() {
    let repo = TempDir::new().unwrap();
    let repo = repo.path();
    let git = Command::new("git")
        .args(["init", "-q"])
        .arg(repo)
        .status()
        .unwrap();
    assert!(git.success());
    foremerge(repo, &["init"]);

    let agent = schema("entities.schema.json", Some("Agent"));
    let intent = schema("entities.schema.json", Some("Intent"));
    let conflict = schema("entities.schema.json", Some("Conflict"));
    for (name, operation) in [("stripe", "replace"), ("paypal", "extend")] {
        let registered = foremerge(
            repo,
            &["agent", "register", "--name", name, "--no-worktree"],
        );
        assert!(agent.is_valid(&registered), "{registered:#}");
        let published = foremerge(
            repo,
            &[
                "intent",
                "publish",
                "--agent",
                registered["id"].as_str().unwrap(),
                "--task",
                name,
                "--summary",
                name,
                "--scope",
                &format!("symbol:PaymentService={operation}"),
            ],
        );
        assert!(intent.is_valid(&published["intent"]), "{published:#}");
        for found in published["conflicts"].as_array().unwrap() {
            assert!(conflict.is_valid(found), "{found:#}");
        }
    }

    let event = schema("events.schema.json", None);
    let events = foremerge(repo, &["events", "list"]);
    let events = events.as_array().unwrap();
    let types = events
        .iter()
        .map(|event| event["event_type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        types,
        [
            "agent.registered",
            "intent.published",
            "agent.registered",
            "intent.published",
            "conflict.detected"
        ]
    );
    for written in events {
        assert!(event.is_valid(written), "{written:#}");
        // The file has to be able to say no, or the line above means nothing.
        let mut broken = written.clone();
        broken["payload"] = json!({});
        assert!(!event.is_valid(&broken), "{broken:#}");
    }
}
