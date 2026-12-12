- `foremerge changeset validate-pair <A> <B> --check <name>` runs a registered
  check on Git's merge of two ChangeSets' candidate commits and records the
  result as evidence naming both. Two pieces of work can each pass their own
  check and still be wrong together, for example when one renames something
  the other has just started to call, and neither one's own validation can see
  that. The outcome is `PASSED` or `FAILED` on a clean merge, `MERGE_CONFLICT`
  when the two do not merge, in which case the check does not run, or `STALE`
  when the check changed the tree it ran on. `FAILED` says that the check failed
  on the merged tree, not that the two caused it between them: work already
  broken alone fails there too. The check runs under the same rules as
  `run_verification`, in a throwaway checkout of the merge that is removed
  afterwards, and no agent's worktree is touched. The result changes neither
  ChangeSet and does not gate acceptance. It is recorded as a
  `pair_validation.completed` event and in the graph, and
  `foremerge changeset pairs <ID>` lists a ChangeSet's results. It needs Git
  2.38 or newer, and is on the CLI only for now. See
  [Pair validation](docs/protocol.md#pair-validation).
