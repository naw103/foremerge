- The Claude Code plugin's edit hook says when the plugin cannot coordinate a
  session because `foremerge` is not on `PATH`. It used to stay silent there,
  although the plugin's MCP server cannot start then either, so an agent could
  edit a coordinated repository with nobody told. It speaks once per session and
  per subagent, to the agent and the user, only in a repository that has a
  Foremerge ledger, and still never blocks an edit.
- `foremerge setup claude` warns when neither `AGENTS.md` nor `CLAUDE.md`
  mentions Foremerge, with a rule to paste. Setup installs nothing that would
  notice a server that later fails to start.
- The docs now state what 1.x promises about three things. `HIGH` is the only
  conflict severity that blocks acceptance, and a future confidence value will
  not gate by itself. A ChangeSet's `git_ref` moves with its lifecycle, while
  `provenance.git.candidate` never changes, and the docs say what it, `head` and
  `dirty` do and do not show. Adapters that extract scopes canonicalize and
  never adjudicate.
