//! Changelog fragments: each user-visible change adds one file under
//! `changelog.d/`, and the release commit folds them into `CHANGELOG.md`.
//! `CONTRIBUTING.md` documents the format and `docs/RELEASING.md` step 3 the
//! release.
//!
//! ```console
//! cargo run --quiet --example changelog -- check
//! cargo run --quiet --example changelog -- preview
//! cargo run --quiet --example changelog -- convert <slug>
//! cargo run --quiet --example changelog -- release <version> [<YYYY-MM-DD>]
//! ```
//!
//! `check` is what `tests/changelog_fragments.rs` asserts. `preview` prints
//! the next release's sections as the fragments stand. `convert` moves
//! entries a branch wrote under `## [Unreleased]` into fragments. `release`
//! folds every fragment into `CHANGELOG.md` and deletes them; the date
//! defaults to today. It always acts on the checkout it was built from, not
//! the current directory, and touches no ledger.

mod fragments;

use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage: cargo run --quiet --example changelog -- \
                     check | preview | convert <slug> | release <version> [<YYYY-MM-DD>]";

fn main() -> ExitCode {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["check"] => fragments::check(root)
            .map(|count| {
                format!(
                    "{count} fragment(s) in {}/ are well-formed and CHANGELOG.md has \
                     nothing under Unreleased",
                    fragments::FRAGMENT_DIR
                )
            })
            .map_err(|problems| problems.join("\n")),
        ["preview"] => fragments::preview(root),
        ["convert", slug] => fragments::convert_unreleased(root, slug).map(|names| {
            let paths: Vec<String> = names
                .iter()
                .map(|name| format!("{}/{name}", fragments::FRAGMENT_DIR))
                .collect();
            format!("Moved the Unreleased entries into {}", paths.join(", "))
        }),
        ["release", version] => release(root, version, &today()),
        ["release", version, date] => release(root, version, date),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn release(root: &Path, version: &str, date: &str) -> Result<String, String> {
    let names = fragments::release(root, version, date)?;
    Ok(format!(
        "Folded {} fragment(s) into CHANGELOG.md as `## [{version}] - {date}` and deleted \
         them. Write the release's summary paragraph under that heading by hand.",
        names.len()
    ))
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}
