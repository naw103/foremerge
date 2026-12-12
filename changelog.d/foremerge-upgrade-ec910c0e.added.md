- `foremerge upgrade` upgrades the running installation to the latest release,
  or says how. It first works out how the binary was installed. On macOS and
  Linux, a binary from install.sh or a release archive is replaced in place:
  upgrade downloads the platform archive and the `.sha256` file published beside
  it, refuses a mismatch before writing anything, checks that the new binary
  reports the new version, and renames it over the old one. `fmg` beside it is
  replaced too when it is Foremerge's. When nothing in it says so, it is left
  alone and reported in `left_alone`. A `cargo install`, `cargo binstall` or npm
  install gets the command that upgrades it instead, so that tool's own record
  of the install stays right, and Windows gets the download links and steps. A
  development build in a Cargo build directory is refused. Upgrade then reads
  each agent client's MCP entry in the repository it runs in and says which
  clients to restart, and whether `foremerge setup` must run again because an
  entry pins a path that is gone or that the upgrade moves. Before replacing
  anything it also names each process that has the repository's ledger open, in
  `ledger_holders` and a next step, and says to restart every agent client that
  uses the installation, since a running session keeps the version it loaded. It
  checks only that repository's ledger, and does not claim to know what a listed
  process runs. It warns and goes ahead: replacing the binary does not disturb
  those processes, and `foremerge ledger migrate` already refuses while the
  ledger is held. `--check` reports all of this and replaces nothing. Upgrade
  never opens a ledger.
- `foremerge doctor --check-updates`, or `FOREMERGE_CHECK_UPDATES=1`, asks
  GitHub's releases API whether a newer release exists, reports the answer in
  `update_check` and prints one line about it. It is off by default: without it,
  doctor makes no network request. The answer is cached for a day in the user
  cache directory (`~/Library/Caches/foremerge` on macOS,
  `$XDG_CACHE_HOME/foremerge` or `~/.cache/foremerge` elsewhere on Unix,
  `%LOCALAPPDATA%\foremerge` on Windows), never in a ledger. A check that fails
  prints one line, and doctor reports everything else as before. `foremerge
  status --check-updates`, or the same variable, adds the same answer to
  `status`: an `update_check` field with `--json`, and an Update line on the
  screen. The HTTP and MCP status answers do not change.
- `FOREMERGE_RELEASES_URL` points both at a mirror, or a test server, instead of
  GitHub: `{url}/latest` answers as GitHub's latest-release endpoint does, and
  `{url}/download/{tag}/{file}` serves the archives and their checksums. It must
  be an `https` or `file` URL, or `http` for a server on the same machine, and
  may not hold a user name, password, query or fragment.
