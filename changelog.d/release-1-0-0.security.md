- The bundled SQLite is now 3.54.1, which fixes RUSTSEC-2026-0459: opening a
  database together with a crafted `-wal` file could read stale memory. This is
  the fix 0.7.0 said would follow. Building from source now needs Rust 1.89 or
  newer, up from 1.85. The prebuilt binaries and the npm package need no Rust.
- Updated url to 2.5.9 (RUSTSEC-2026-0592) and rustix to 1.1.6
  (RUSTSEC-2026-0486). The Cloud connector verifies snapshot signatures with
  ed25519-dalek 3 and curve25519-dalek 5.1.0, which carries the fix for
  RUSTSEC-2026-0620.
