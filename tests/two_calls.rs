//! `begin_work` and `finish_work`: the short path through the lifecycle. Each
//! must stop wherever the single-step calls would have stopped an agent.

use foremerge::{Foremerge, Store, checks, mcp};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

struct Fixture {
    temp: TempDir,
    service: Foremerge,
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
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn commit(dir: &Path, file: &str, text: &str) {
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "--no-gpg-sign", "-m", file]);
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "test@example.invalid"]);
        commit(&root, "seed.txt", "seed\n");
        let (one, two) = (temp.path().join("one"), temp.path().join("two"));
        for (branch, path) in [("task1", &one), ("task2", &two)] {
            let path = path.to_str().unwrap();
            git(&root, &["worktree", "add", "-q", "-b", branch, path]);
        }
        let service = Foremerge::new(Store::open(temp.path().join("state.sqlite3")).unwrap());
        service.bind_repository_cwd(&root).unwrap();
        Self {
            temp,
            service,
            one,
            two,
        }
    }

    fn check(&self, name: &str, command: &[&str]) {
        checks::set(
            &self.temp.path().join("repo"),
            name,
            checks::NamedCheck {
                command: command.iter().map(|word| word.to_string()).collect(),
                timeout_seconds: 60,
            },
        )
        .unwrap();
    }

    /// The result and whether the call succeeded.
    async fn call(&self, tool: &str, arguments: Value) -> (bool, Value) {
        let response = mcp::handle_message(
            &self.service,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": tool, "arguments": arguments }
            }),
        )
        .await
        .unwrap();
        let result = &response["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        (
            result["isError"] == false,
            serde_json::from_str(text).unwrap(),
        )
    }

    async fn ok(&self, tool: &str, arguments: Value) -> Value {
        let (ok, value) = self.call(tool, arguments).await;
        assert!(ok, "{tool}: {value:#}");
        value
    }

    async fn begin(&self, worktree: &Path, name: &str, summary: &str, scopes: Value) -> Value {
        self.ok(
            "begin_work",
            json!({
                "name": name, "model": "test", "worktree": worktree,
                "task": summary, "summary": summary, "scopes": scopes
            }),
        )
        .await
    }

    async fn finish(&self, begun: &Value) -> Value {
        self.ok(
            "finish_work",
            json!({
                "agent_id": begun["agent_id"], "intent_id": begun["intent_id"], "summary": "done"
            }),
        )
        .await
    }

    async fn intent_status(&self, begun: &Value) -> String {
        self.ok("get_intent", json!({ "id": begun["intent_id"] }))
            .await["intent"]["status"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

fn file(key: &str) -> Value {
    json!([{ "kind": "file", "key": key, "operation": "modify" }])
}

fn symbol(key: &str, operation: &str) -> Value {
    json!([{ "kind": "symbol", "key": key, "operation": operation }])
}

fn next(value: &Value) -> &str {
    value["next"].as_str().unwrap()
}

#[tokio::test]
async fn two_calls_take_independent_work_from_nothing_to_accepted() {
    let fixture = Fixture::new();
    fixture.check("test", &["git", "--version"]);
    let one = fixture
        .begin(&fixture.one, "one", "Reword the guide", file("guide.md"))
        .await;
    assert_eq!(one["started"], true, "{one:#}");
    assert_eq!(one["status"], "IN_PROGRESS");
    let two = fixture
        .begin(&fixture.two, "two", "Parse dates", file("dates.py"))
        .await;
    assert_eq!(two["started"], true, "{two:#}");
    assert!(two.get("others").is_none(), "{two:#}");

    // More than one commit: the ChangeSet has to cover all of them.
    commit(&fixture.one, "guide.md", "guide\n");
    commit(&fixture.one, "more.md", "more\n");
    let done = fixture.finish(&one).await;
    assert_eq!(done["accepted"], true, "{done:#}");
    assert_eq!(done["status"], "ACCEPTED");
    assert_eq!(done["check"]["name"], "test");
    assert!(done["check"].get("output").is_none());
    assert_eq!(fixture.intent_status(&one).await, "ACCEPTED");
    let changeset = fixture
        .ok("get_changeset", json!({ "id": done["changeset_id"] }))
        .await;
    assert_eq!(changeset["files"], json!(["guide.md", "more.md"]));
    // Accepted is where it stops: nothing says the work has landed.
    assert!(changeset["integration_commit"].is_null(), "{changeset:#}");
}

#[tokio::test]
async fn work_that_overlaps_is_not_started_until_the_overlap_is_assessed() {
    let fixture = Fixture::new();
    fixture.check("test", &["git", "--version"]);
    let one = fixture
        .begin(
            &fixture.one,
            "one",
            "Rename the total function",
            symbol("Cart::total", "rename"),
        )
        .await;
    commit(&fixture.one, "cart.py", "def grand_total(): pass\n");
    let finished = fixture.finish(&one).await;
    assert_eq!(finished["accepted"], true, "{finished:#}");

    let plan = symbol("Cart::total", "extend");
    let two = fixture
        .begin(&fixture.two, "two", "Add tax to the total", plan.clone())
        .await;
    assert_eq!(two["started"], false, "{two:#}");
    assert_eq!(two["status"], "CLAIMED");
    let other = &two["others"][0];
    assert_eq!(other["intent_id"], one["intent_id"]);
    assert_eq!(other["code_published"], true);
    assert_eq!(other["branch"], "task1");
    assert_eq!(
        other["overlaps"],
        json!(["symbol:Cart::total: you extend, they rename"])
    );
    assert_eq!(other["conflicts"][0]["severity"], "HIGH", "{two:#}");
    assert!(next(&two).contains("record_assessment"));

    fixture
        .ok(
            "record_assessment",
            json!({
                "agent_id": two["agent_id"], "intent_id": two["intent_id"],
                "related_intent_id": one["intent_id"], "verdict": "depends_on",
                "rationale": "Built on the renamed function", "action": "proceeding"
            }),
        )
        .await;
    // Asked again once everything is assessed, it starts the same intent.
    let again = fixture
        .begin(&fixture.two, "two", "Add tax to the total", plan)
        .await;
    assert_eq!(again["intent_id"], two["intent_id"]);
    assert_eq!(again["started"], true, "{again:#}");

    // Passing the check does not get past an open HIGH conflict.
    commit(&fixture.two, "tax.py", "tax = 1\n");
    let blocked = fixture.finish(&two).await;
    assert_eq!(blocked["accepted"], false);
    assert_eq!(blocked["check"]["passed"], true);
    assert_eq!(blocked["status"], "VALIDATED");
    assert!(next(&blocked).contains("BLOCKING_CONFLICT"), "{blocked:#}");
}

#[tokio::test]
async fn repeating_a_lost_call_finds_the_same_agent_and_intent() {
    let fixture = Fixture::new();
    let first = fixture
        .begin(&fixture.one, "one", "Parse dates", file("dates.py"))
        .await;
    let second = fixture
        .begin(&fixture.one, "one", "Parse dates", file("dates.py"))
        .await;
    assert_eq!(first["agent_id"], second["agent_id"]);
    assert_eq!(first["intent_id"], second["intent_id"]);
    assert_eq!(second["started"], true, "{second:#}");
    let agents = fixture.ok("list_agents", json!({})).await;
    assert_eq!(agents.as_array().unwrap().len(), 1, "{agents:#}");

    // The same name on another plan is another participant, as it is with
    // register_agent: it may be a second live process.
    let other = fixture
        .begin(&fixture.one, "one", "Parse times", file("times.py"))
        .await;
    assert_ne!(other["agent_id"], first["agent_id"]);
}

#[tokio::test]
async fn stopped_work_is_a_footnote_unless_a_conflict_with_it_is_on_record() {
    let fixture = Fixture::new();
    let stale = fixture
        .begin(
            &fixture.one,
            "one",
            "Extend totals",
            symbol("Cart::total", "extend"),
        )
        .await;
    let database = rusqlite::Connection::open(fixture.temp.path().join("state.sqlite3")).unwrap();
    let stop = |intent: &Value| {
        let long_ago = "2020-01-01T00:00:00+00:00";
        let id = intent["intent_id"].as_str().unwrap();
        for statement in [
            "UPDATE claims SET created_at = ?1, lease_expires_at = ?1 WHERE intent_id = ?2",
            "UPDATE intents SET updated_at = ?1 WHERE id = ?2",
            "UPDATE agents SET last_seen_at = ?1 WHERE id = (SELECT agent_id FROM intents WHERE id = ?2)",
        ] {
            database.execute(statement, [long_ago, id]).unwrap();
        }
    };
    stop(&stale);
    let mild = fixture
        .begin(
            &fixture.two,
            "two",
            "Round totals",
            symbol("Cart::total", "modify"),
        )
        .await;
    assert_eq!(mild["started"], true, "{mild:#}");
    assert_eq!(mild["stopped_work"], json!([stale["intent_id"]]));

    // A destructive plan records a HIGH conflict with it even so.
    let harsh = fixture
        .begin(
            &fixture.two,
            "three",
            "Remove totals",
            symbol("Cart::total", "remove"),
        )
        .await;
    assert_eq!(harsh["started"], false, "{harsh:#}");
    let listed = harsh["others"].as_array().unwrap();
    let entry = listed
        .iter()
        .find(|entry| entry["intent_id"] == stale["intent_id"])
        .unwrap_or_else(|| panic!("the stopped intent has a conflict on record: {harsh:#}"));
    assert_eq!(entry["conflicts"][0]["severity"], "HIGH");
}

#[tokio::test]
async fn a_plan_that_changes_nothing_is_not_started() {
    let fixture = Fixture::new();
    for scopes in [json!([]), symbol("Cart::total", "use")] {
        let begun = fixture
            .begin(&fixture.one, "one", "Look around", scopes)
            .await;
        assert_eq!(begun["started"], false, "{begun:#}");
        assert_eq!(begun["status"], "INTENT");
        assert!(next(&begun).contains("declared nothing"), "{begun:#}");
    }
    let (ok, refused) = fixture
        .call("begin_work", json!({ "task": "t", "summary": "s" }))
        .await;
    assert!(!ok);
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("name and worktree")
    );
}

#[tokio::test]
async fn finishing_stops_at_uncommitted_changes_and_then_at_a_failed_check() {
    let fixture = Fixture::new();
    fixture.check("test", &["git", "no-such-command"]);
    let one = fixture
        .begin(&fixture.one, "one", "Parse dates", file("dates.py"))
        .await;
    std::fs::write(fixture.one.join("dates.py"), "draft\n").unwrap();
    let dirty = fixture.finish(&one).await;
    assert_eq!(dirty["accepted"], false);
    assert!(next(&dirty).starts_with("Commit your changes"), "{dirty:#}");
    assert!(dirty.get("check").is_none(), "nothing ran: {dirty:#}");

    commit(&fixture.one, "dates.py", "dates\n");
    let failed = fixture.finish(&one).await;
    assert_eq!(failed["accepted"], false);
    assert_eq!(failed["status"], "PROVISIONAL");
    assert_eq!(failed["check"]["passed"], false);
    let output = failed["check"]["output"].as_str().unwrap();
    assert!(output.contains("no-such-command"), "{output}");
    assert_ne!(failed["changeset_id"], dirty["changeset_id"]);

    // Fixed, the same call goes through as a revision.
    fixture.check("test", &["git", "--version"]);
    let done = fixture.finish(&one).await;
    assert_eq!(done["accepted"], true, "{done:#}");
    let old = fixture
        .ok("get_changeset", json!({ "id": failed["changeset_id"] }))
        .await;
    assert_eq!(old["status"], "SUPERSEDED");
}

#[tokio::test]
async fn a_check_that_cannot_finish_leaves_the_work_unaccepted() {
    let fixture = Fixture::new();
    // It writes a file the fingerprint covers, so its result is stale.
    fixture.check("test", &["git", "archive", "-o", "made.txt", "HEAD"]);
    let one = fixture
        .begin(&fixture.one, "one", "Parse dates", file("dates.py"))
        .await;
    commit(&fixture.one, "dates.py", "dates\n");
    let stale = fixture.finish(&one).await;
    assert_eq!(stale["accepted"], false, "{stale:#}");
    assert_eq!(stale["status"], "PROVISIONAL");
    assert!(next(&stale).contains("STALE_CHANGESET"), "{stale:#}");
    assert_eq!(fixture.intent_status(&one).await, "PROVISIONAL");
}

#[tokio::test]
async fn without_a_check_the_work_is_left_open_and_never_discarded() {
    let fixture = Fixture::new();
    let one = fixture
        .begin(&fixture.one, "one", "Parse dates", file("dates.py"))
        .await;
    commit(&fixture.one, "dates.py", "dates\n");
    let open = fixture.finish(&one).await;
    assert_eq!(open["accepted"], false, "{open:#}");
    assert_eq!(open["status"], "PROVISIONAL");
    assert!(next(&open).contains("mark_waiting"));
    assert!(next(&open).contains("Never discard"));
}

#[tokio::test]
async fn several_checks_need_a_name_and_a_wrong_one_stores_nothing() {
    let fixture = Fixture::new();
    fixture.check("lint", &["git", "--version"]);
    fixture.check("test", &["git", "--version"]);
    let one = fixture
        .begin(&fixture.one, "one", "Parse dates", file("dates.py"))
        .await;
    commit(&fixture.one, "dates.py", "dates\n");
    let mut arguments = json!({
        "agent_id": one["agent_id"], "intent_id": one["intent_id"], "summary": "done"
    });
    let (ok, unnamed) = fixture.call("finish_work", arguments.clone()).await;
    assert!(!ok);
    assert!(unnamed["error"].as_str().unwrap().contains("lint, test"));
    arguments["check"] = json!("tset");
    let (ok, wrong) = fixture.call("finish_work", arguments.clone()).await;
    assert!(!ok);
    assert!(wrong["error"].as_str().unwrap().starts_with("NOT_FOUND"));
    assert_eq!(fixture.intent_status(&one).await, "IN_PROGRESS");

    arguments["check"] = json!("test");
    let done = fixture.ok("finish_work", arguments).await;
    assert_eq!(done["accepted"], true, "{done:#}");
}

#[tokio::test]
async fn an_unmet_dependency_is_named_and_the_work_stays_open() {
    let fixture = Fixture::new();
    fixture.check("test", &["git", "--version"]);
    let one = fixture
        .begin(&fixture.one, "one", "Reword the guide", file("guide.md"))
        .await;
    let two = fixture
        .begin(&fixture.two, "two", "Parse dates", file("dates.py"))
        .await;
    commit(&fixture.two, "dates.py", "dates\n");
    let blocked = fixture
        .ok(
            "finish_work",
            json!({
                "agent_id": two["agent_id"], "intent_id": two["intent_id"],
                "summary": "done", "dependencies": [one["intent_id"]]
            }),
        )
        .await;
    assert_eq!(blocked["accepted"], false);
    assert_eq!(blocked["status"], "VALIDATED");
    assert!(
        next(&blocked).contains("UNSATISFIED_DEPENDENCY"),
        "{blocked:#}"
    );
}

#[tokio::test]
async fn overrides_are_not_arguments_of_the_short_path() {
    let fixture = Fixture::new();
    let (ok, refused) = fixture
        .call(
            "finish_work",
            json!({
                "agent_id": "agt_1", "intent_id": "int_1", "summary": "done",
                "allow_unverified": true
            }),
        )
        .await;
    assert!(!ok);
    let error = refused["error"].as_str().unwrap();
    assert!(error.contains("allow_unverified"), "{error}");
}

/// The point of the two calls: what an agent reads for work nobody else is
/// touching stays small.
#[tokio::test]
async fn the_answers_stay_short() {
    let fixture = Fixture::new();
    fixture.check("test", &["git", "--version"]);
    let begun = fixture
        .begin(&fixture.one, "one", "Parse dates", file("dates.py"))
        .await;
    commit(&fixture.one, "dates.py", "dates\n");
    let done = fixture.finish(&begun).await;
    for (answer, limit) in [(begun, 400), (done, 600)] {
        let size = answer.to_string().len();
        assert!(size <= limit, "{size} bytes, over {limit}: {answer:#}");
    }
}

#[tokio::test]
async fn finishing_with_nothing_committed_publishes_nothing() {
    let fixture = Fixture::new();
    fixture.check("test", &["git", "--version"]);
    let one = fixture
        .begin(&fixture.one, "one", "Parse dates", file("dates.py"))
        .await;
    let empty = fixture.finish(&one).await;
    assert_eq!(empty["accepted"], false, "{empty:#}");
    assert!(next(&empty).contains("Nothing is committed"), "{empty:#}");
    assert_eq!(fixture.intent_status(&one).await, "IN_PROGRESS");

    commit(&fixture.one, "dates.py", "dates\n");
    assert_eq!(fixture.finish(&one).await["accepted"], true);
    let again = fixture.finish(&one).await;
    assert_eq!(again["accepted"], true, "{again:#}");
    assert!(next(&again).contains("already accepted"), "{again:#}");
}

/// The case the dependency search exists for: code finished first changes a
/// function, later code calls the old one. Finishing the later work must stop
/// before it is accepted, while the agent can still merge and fix it.
#[tokio::test]
async fn finished_work_that_breaks_yours_stops_the_finish_before_acceptance() {
    let fixture = Fixture::new();
    fixture.check("test", &["git", "--version"]);
    let one = fixture
        .begin(
            &fixture.one,
            "one",
            "Rename get_quantile",
            symbol("stats.get_quantile", "rename"),
        )
        .await;
    commit(&fixture.one, "stats.py", "def quantile(q): pass\n");
    assert_eq!(fixture.finish(&one).await["accepted"], true);

    let two = fixture
        .begin(&fixture.two, "two", "Write a report", file("report.py"))
        .await;
    assert_eq!(two["started"], true, "{two:#}");
    commit(
        &fixture.two,
        "report.py",
        "from stats import get_quantile\nx = get_quantile(5)\n",
    );
    let stopped = fixture.finish(&two).await;
    assert_eq!(stopped["accepted"], false, "{stopped:#}");
    let first = &stopped["merge_first"][0];
    assert_eq!(first["intent_id"], one["intent_id"]);
    assert_eq!(first["branch"], "task1");
    assert!(first["conflict_id"].as_str().unwrap().starts_with("cfl_"));
    assert!(stopped.get("check").is_none(), "nothing ran: {stopped:#}");

    // Merged and fixed, the same call goes through.
    git(&fixture.two, &["merge", "-q", "--no-edit", "task1"]);
    commit(
        &fixture.two,
        "report.py",
        "from stats import quantile\nx = quantile(5)\n",
    );
    let done = fixture.finish(&two).await;
    assert_eq!(done["accepted"], true, "{done:#}");
}

#[tokio::test]
async fn work_finished_first_that_does_not_merge_with_yours_is_named() {
    let fixture = Fixture::new();
    fixture.check("test", &["git", "--version"]);
    let one = fixture
        .begin(&fixture.one, "one", "Reword the guide", file("guide.md"))
        .await;
    let two = fixture
        .begin(&fixture.two, "two", "Shorten the guide", file("guide.md"))
        .await;
    commit(&fixture.one, "guide.md", "one\n");
    commit(&fixture.two, "guide.md", "two\n");
    assert_eq!(fixture.finish(&one).await["accepted"], true);
    let stopped = fixture.finish(&two).await;
    assert_eq!(stopped["accepted"], false, "{stopped:#}");
    assert_eq!(
        stopped["merge_first"][0]["conflicted_files"],
        json!(["guide.md"])
    );
}

#[tokio::test]
async fn a_repeated_begin_after_starting_says_to_read_what_is_new() {
    let fixture = Fixture::new();
    let plan = symbol("Cart::total", "extend");
    let one = fixture
        .begin(&fixture.one, "one", "Extend totals", plan.clone())
        .await;
    assert_eq!(one["started"], true);
    fixture
        .begin(
            &fixture.two,
            "two",
            "Remove totals",
            symbol("Cart::total", "remove"),
        )
        .await;
    let again = fixture
        .begin(&fixture.one, "one", "Extend totals", plan)
        .await;
    assert_eq!(again["started"], true, "{again:#}");
    assert!(!again["others"].as_array().unwrap().is_empty());
    assert!(next(&again).starts_with("Already started"), "{again:#}");
}

#[tokio::test]
async fn two_copies_of_one_call_at_once_make_one_agent() {
    let fixture = Fixture::new();
    let (first, second) = tokio::join!(
        fixture.begin(&fixture.one, "one", "Parse dates", file("dates.py")),
        fixture.begin(&fixture.one, "one", "Parse dates", file("dates.py")),
    );
    assert_eq!(first["agent_id"], second["agent_id"]);
    assert_eq!(first["intent_id"], second["intent_id"]);
}

/// A claim says "I am changing this". Two plans that only call the same
/// function must not raise a claim overlap against each other.
#[tokio::test]
async fn plans_that_only_use_the_same_function_do_not_collide() {
    let fixture = Fixture::new();
    let uses = json!([
        { "kind": "file", "key": "a.py", "operation": "add" },
        { "kind": "symbol", "key": "PaymentService::charge", "operation": "use" }
    ]);
    let one = fixture
        .begin(&fixture.one, "one", "Bill orders", uses.clone())
        .await;
    let mut other = uses;
    other[0]["key"] = json!("b.py");
    let two = fixture
        .begin(&fixture.two, "two", "Bill refunds", other)
        .await;
    assert_eq!(one["started"], true, "{one:#}");
    assert_eq!(two["started"], true, "{two:#}");
    let status = fixture.ok("status", json!({})).await;
    assert!(
        status.to_string().matches("cfl_").count() == 0,
        "{status:#}"
    );

    // Asked for directly, a scope the plan only uses is not claimed either.
    let (ok, refused) = fixture
        .call(
            "claim_work",
            json!({
                "agent_id": two["agent_id"], "intent_id": two["intent_id"],
                "scopes": [{ "kind": "symbol", "key": "PaymentService::charge" }]
            }),
        )
        .await;
    assert!(!ok);
    assert!(refused["error"].as_str().unwrap().contains("only uses"));
}

/// Found in review. An answer can be lost, and the retry is the only way the
/// agent learns which ChangeSet to record once its work is merged.
#[tokio::test]
async fn finishing_again_after_acceptance_names_the_same_changeset() {
    let fixture = Fixture::new();
    fixture.check("test", &["git", "--version"]);
    let one = fixture
        .begin(&fixture.one, "one", "Reword the guide", file("guide.md"))
        .await;
    commit(&fixture.one, "guide.md", "guide\n");
    let done = fixture.finish(&one).await;
    assert_eq!(done["accepted"], true, "{done:#}");
    let again = fixture.finish(&one).await;
    assert_eq!(again["accepted"], true, "{again:#}");
    assert_eq!(again["changeset_id"], done["changeset_id"], "{again:#}");
    assert_eq!(again["status"], "ACCEPTED");
}

/// Found in review. A call removed again before finishing is not code that
/// relies on what another plan renames.
#[tokio::test]
async fn a_call_that_was_added_and_removed_again_does_not_stop_the_finish() {
    let fixture = Fixture::new();
    fixture.check("test", &["git", "--version"]);
    let one = fixture
        .begin(
            &fixture.one,
            "one",
            "Rename get_quantile",
            symbol("stats.get_quantile", "rename"),
        )
        .await;
    commit(&fixture.one, "stats.py", "def quantile(q): pass\n");
    assert_eq!(fixture.finish(&one).await["accepted"], true);

    let two = fixture
        .begin(&fixture.two, "two", "Write a report", file("report.py"))
        .await;
    commit(
        &fixture.two,
        "report.py",
        "from stats import get_quantile\nx = get_quantile(5)\n",
    );
    commit(&fixture.two, "report.py", "x = 5\n");
    let done = fixture.finish(&two).await;
    assert_eq!(done["accepted"], true, "{done:#}");
    assert!(
        done.get("merge_first")
            .is_none_or(|first| first == &json!([])),
        "{done:#}"
    );
}
