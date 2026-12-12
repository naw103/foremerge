//! Compatibility facade for Foremerge's public protocol types.
//!
//! Wire and domain types live in [`protocol`](crate::protocol) so the local product and
//! the Cloud coordinator compile against one definition. `DoctorReport` stays
//! in this crate because it includes diagnostics from local-only integrations.

pub use crate::protocol::*;
use serde::{Deserialize, Serialize};

/// Run a trusted named check on the merge of two ChangeSets' candidate
/// commits. As with `run_verification`, the caller names a registered check
/// and never supplies the command.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PairValidationRequest {
    pub changeset_ids: [String; 2],
    pub check: String,
}

/// One of the two ChangeSets a pair validation merged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PairMember {
    pub changeset_id: String,
    pub intent_id: String,
    pub agent_id: String,
    pub summary: String,
    /// The ChangeSet's status when the pair was validated. Pair validation
    /// never changes it.
    pub status: String,
    /// The candidate commit that was merged: the accepted commit once there
    /// is one, otherwise the commit the ChangeSet was published from.
    pub commit: String,
}

/// A recorded finding between the two intents of a pair.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PairFinding {
    pub conflict_id: String,
    pub kind: String,
    pub severity: String,
    pub status: String,
}

/// How the two ChangeSets of a pair overlap. Both lists can be empty: the
/// pair is still validated. A failing check on such a pair is something
/// conflict detection did not see only if the same check passes on each side
/// alone.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PairOverlap {
    /// Every finding recorded between the two intents, in any status.
    pub findings: Vec<PairFinding>,
    /// Paths both candidates changed, each relative to its own diff base.
    pub shared_paths: Vec<String>,
}

/// What Git's merge of the two candidates produced.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PairMerge {
    pub merge_bases: Vec<String>,
    pub clean: bool,
    /// The merged tree, which is exactly what the check ran on.
    pub tree: String,
    /// The throwaway merge commit that was checked out for the check. `None`
    /// when the merge conflicted and nothing ran.
    pub commit: Option<String>,
    pub conflicted_paths: Vec<String>,
}

/// The result of validating two ChangeSets together. It is evidence only:
/// recording it never changes either ChangeSet or intent, and it neither
/// satisfies nor fails the acceptance gate.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PairValidation {
    pub id: String,
    pub changesets: Vec<PairMember>,
    pub check: String,
    pub command: Vec<String>,
    /// The check's registered timeout.
    pub timeout_seconds: u64,
    pub overlap: PairOverlap,
    pub merge: PairMerge,
    /// `PASSED` or `FAILED` when the check ran on a clean merge,
    /// `MERGE_CONFLICT` when the merge conflicted and the check did not run,
    /// or `STALE` when the check changed the merged tree while it ran, so its
    /// result says nothing about the merge. `FAILED` means this check failed
    /// on this merged tree and no more: it does not say that the two pieces of
    /// work caused it between them.
    pub outcome: String,
    /// Whether the command passed. `None` when it did not run.
    pub passed: Option<bool>,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u128,
    /// Whether the result is about the merged tree as Git made it. False only
    /// for `STALE`. It says nothing about why a check failed.
    pub authoritative: bool,
    pub stale_reason: Option<String>,
    /// The validation exclusion rules in force, and the generated files they
    /// covered when the check ended. Absent when the check did not run.
    pub exclusion_ruleset_digest: Option<String>,
    pub excluded_paths: Vec<String>,
    pub run_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub version: String,
    pub database: String,
    pub database_ok: bool,
    /// Why the store cannot be used when `database_ok` is false, as the typed
    /// code and full message of the CLI's error envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_error: Option<DoctorError>,
    pub event_chain_ok: Option<bool>,
    pub events_verified: usize,
    pub git_available: bool,
    pub git_repository: bool,
    pub git_root: Option<String>,
    pub git_common_dir: Option<String>,
    pub shared_across_worktrees: bool,
    pub api_bind: String,
    pub token_configured: bool,
    pub mcp_transport: String,
    /// Whether the installation itself works: store, event chain, Git, clients.
    pub ready: bool,
    /// Whether work could actually be accepted here. Separate from `ready`
    /// because a perfectly healthy installation under a strict policy with no
    /// runnable check can never accept a ChangeSet, and reporting only `ready`
    /// made that look fine.
    pub acceptance_ready: bool,
    pub next_step: String,
    /// Per-client integration diagnostics; present only when the doctor run
    /// was asked to inspect specific clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clients: Option<Vec<crate::integrations::ClientDiagnostic>>,
    /// Whether the repository's registered verification checks can actually
    /// run here. Absent when the store is not bound to a Git repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<crate::checks::CheckDiagnostic>,
    /// Every `foremerge` binary on `PATH` or in the installers' directories.
    #[serde(default)]
    pub installations: Vec<crate::integrations::Installation>,
    /// Conditions that do not stop this installation working now but will
    /// break it later, such as a second installation at another version.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Linked-Cloud command delivery health, when run inside a Git repository
    /// that has been linked with `foremerge cloud login`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<crate::cloud::CloudDoctorDiagnostic>,
    /// Whether a newer release exists. Present only when the doctor run was
    /// asked to check, because checking is a network request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_check: Option<crate::upgrade::VersionCheck>,
}

/// A typed failure inside a doctor report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorError {
    /// The error's typed prefix, such as `UNSUPPORTED_SCHEMA`, or `ERROR`.
    pub code: String,
    pub message: String,
}

#[cfg(test)]
mod scope_kind_docs_tests {
    use super::*;

    fn read_repo_file(path: &str) -> String {
        let full = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
        std::fs::read_to_string(&full)
            .unwrap_or_else(|error| panic!("read {}: {error}", full.display()))
    }

    /// Agents read the definitions in protocol.md and the skill, and clients
    /// read the enum in the README and the OpenAPI spec. Each must say the
    /// same thing as the table the parser checks.
    #[test]
    fn every_published_kind_list_matches_the_definitions() {
        let protocol = read_repo_file("docs/protocol.md");
        for (name, definition) in SCOPE_KINDS {
            let row = format!("| `{name}` | {definition} |");
            assert!(
                protocol.contains(&row),
                "docs/protocol.md must define `{name}` exactly as SCOPE_KINDS does: {row}"
            );
        }

        let names = scope_kind_names();
        let readme = read_repo_file("README.md");
        assert!(
            readme.contains(&format!("```text\n{}\n```", names.join(" "))),
            "README.md must list exactly the scope kinds, in order"
        );

        // The enum must be the live `enum:` of each schema's `kind` property,
        // not merely text somewhere in the file, such as a comment.
        let openapi = read_repo_file("docs/openapi.yaml");
        let enum_line = format!("enum: [{}]", names.join(", "));
        for schema in ["Scope", "ScopeClaim"] {
            let kind_lines = openapi_property_lines(&openapi, schema, "kind");
            assert!(
                kind_lines.iter().any(|line| line.trim() == enum_line),
                "docs/openapi.yaml {schema}.kind must carry `{enum_line}`"
            );
        }

        // The tie-break rules are part of the vocabulary: rewording one
        // changes what a kind names, so each must stay as written in both
        // the protocol and the skill agents read.
        for rule in [
            "- A path is always `file`.",
            "- `api` is what is called; `contract` is what is sent, received or emitted.",
            "- `schema` is data at rest; a message in flight is `contract`.",
            "- An environment variable is `env`, never `config`.",
            "- The operation is never part of the key.",
        ] {
            assert!(
                protocol.contains(rule),
                "docs/protocol.md must keep the rule: {rule}"
            );
        }
        let skill = read_repo_file(".codex/skills/foremerge/SKILL.md");
        for rule in [
            "- A path is always `file`, test and configuration files included.",
            "`api` is an entry point that is called",
            "`contract` is what is sent, received or emitted across a boundary",
            "`schema` is stored data",
            "`config` is a setting by its key, `env` an environment variable by its name (never its value), `test` a test by its name.",
            "- The operation never goes in the key",
        ] {
            assert!(skill.contains(rule), "the skill must keep the rule: {rule}");
        }
        for name in names {
            assert!(
                skill.contains(&format!("`{name}`")),
                "the skill must say when to use `{name}`"
            );
        }
    }

    /// The lines of one property of one component schema in the OpenAPI
    /// file, read by indentation: schemas sit at four spaces, their
    /// properties at eight.
    fn openapi_property_lines<'a>(spec: &'a str, schema: &str, property: &str) -> Vec<&'a str> {
        let schema_header = format!("    {schema}:");
        let property_header = format!("        {property}:");
        let indent = |line: &str| line.len() - line.trim_start().len();
        let mut lines = spec.lines().skip_while(|line| *line != schema_header);
        assert!(
            lines.next().is_some(),
            "docs/openapi.yaml has no schema {schema}"
        );
        let block: Vec<&str> = lines
            .take_while(|line| line.trim().is_empty() || indent(line) > 4)
            .collect();
        let mut property_lines = block.iter().skip_while(|line| **line != property_header);
        assert!(
            property_lines.next().is_some(),
            "docs/openapi.yaml {schema} has no property {property}"
        );
        property_lines
            .take_while(|line| line.trim().is_empty() || indent(line) > 8)
            .copied()
            .collect()
    }
}
