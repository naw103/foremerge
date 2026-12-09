- `doctor` and `setup` also read a `cwd` field in a client's entry, which some
  clients start the server in. An entry that starts in another repository is no
  longer reported as configured, and doctor warns that agents would use that
  repository's ledger. This covers Claude Code and Cursor entries too.
- `doctor` and `setup` read a client's `--cwd=PATH` the way the server does,
  the same as `--cwd PATH`. Before, only the separate form counted, so an
  entry written `--cwd=/another/repository` was reported ready with no next
  step, and plain setup kept it as `unchanged`, while the server it started
  read and wrote that repository's ledger. It is now not ready and needs
  `setup --force`, like the separate form. A `--cwd` with no value, or given
  twice, which the server refuses, is never reported ready.
- Claude Code can call `check_conflicts` again. Its input schema had a
  top-level `anyOf` requiring `intent_id` or `intent`, and Claude Code drops any
  tool whose schema has one, so the tool was missing from Claude Code sessions.
  The schema no longer has it; a call with neither field is still refused with
  `INVALID_INPUT`, as before.
- `publish_intent` lists a stored conflict once, however many overlapping
  scopes reach it, and each `related_work` entry states one overlap per scope
  it names, keeping the strongest, instead of one per pair of scopes. An intent
  declaring one skill file, published against an intent declaring five copies
  of it, got the same `cfl_` id five times and five overlaps for the one shared
  file, one asserted and four token matches against the other copies. Storage
  always held one conflict; only the response changes. When several overlaps
  reach one conflict, the strongest is now the one recorded first, so an
  asserted HIGH is never stored only as an observation of a MEDIUM conflict.
