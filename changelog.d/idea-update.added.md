- `foremerge update` upgrades the running installation to the latest release,
  or says how. It first works out how the binary was installed. On macOS and
  Linux, a binary from install.sh or a release archive is replaced in place:
  update downloads the platform archive and the `.sha256` file published beside
  it, refuses a mismatch before writing anything, checks that the new binary
  reports the new version, and renames it over the old one, `fmg` included. A
  `cargo install`, `cargo binstall` or npm install gets the command that
  upgrades it instead, so that tool's own record of the install stays right,
  and Windows gets the download links and steps. A development build in a
  Cargo build directory is refused. Update then reads each agent client's MCP
  entry in the repository it runs in and says which clients to restart, and
  whether `foremerge setup` must run again because an entry pins a path that
  is gone or that the upgrade moves. `--check` reports all of this and changes
  nothing. Update never opens a ledger.
- `foremerge doctor --check-updates`, or `FOREMERGE_CHECK_UPDATES=1`, asks
  GitHub's releases API whether a newer release exists, reports the answer in
  `update_check` and prints one line about it. It is off by default: without
  it, doctor makes no network request. The answer is cached for a day in the
  user cache directory (`~/Library/Caches/foremerge` on macOS,
  `$XDG_CACHE_HOME/foremerge` or `~/.cache/foremerge` elsewhere on Unix,
  `%LOCALAPPDATA%\foremerge` on Windows), never in a ledger. A check that fails
  prints one line, and doctor reports everything else as before.
- `FOREMERGE_RELEASES_URL` points both at a mirror, or a test server, instead
  of GitHub: `{url}/latest` answers as GitHub's latest-release endpoint does,
  and `{url}/download/{tag}/{file}` serves the archives and their checksums.
  `https`, `http` and `file` URLs are accepted.
