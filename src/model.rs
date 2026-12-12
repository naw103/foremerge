//! Compatibility facade for Foremerge's public protocol types.
//!
//! Wire and domain types live in `foremerge-protocol` so the local product and
//! the Cloud coordinator compile against one definition. `DoctorReport` stays
//! in this crate because it includes diagnostics from local-only integrations.

pub use foremerge_protocol::*;
use serde::{Deserialize, Serialize};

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
