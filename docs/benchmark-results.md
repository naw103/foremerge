# Benchmark results

13 December 2026. A small study by the project itself on Foremerge 1.0, with its schedule fixed before the first counted run. Every
task comes from one Python library, and nobody outside the project took part. The larger study in the
[benchmark plan](benchmark-plan.md) has not been run.

## In short

Two coding agents worked at the same time on two tasks in one repository, each in its own Git worktree. When both had
stopped, a script merged their branches with Git's own merge, nobody repaired anything, and a hidden test for each task ran on
the result.

Three setups were compared:

- **No coordination.** Each agent got its task and the rule that both branches are merged automatically and a broken merge is
  rejected. It was not told that another agent was working.
- **Notes board.** The same, plus a shared board where each agent posts what it is about to change and reads what the other
  posted, with written steps for using it: post your plan, read the other plan, agree who goes first, merge finished work
  before your own. The board only stores and shows what agents post; it compares nothing and checks nothing. It was built for
  this study from Foremerge with Foremerge's checks switched off, and is not a product.
- **Foremerge 1.0**, with the skill it ships. Agents start with `begin_work` and finish with `finish_work`.

Broken merges, out of every run of that kind:

| Tasks | No coordination | Notes board | Foremerge 1.0 |
| --- | --- | --- | --- |
| Colliding (18 pairs) | 68 of 72 | 1 of 72 | 2 of 72 |
| Not colliding (6 pairs) | 0 of 24 | 0 of 24 | 0 of 24 |

- All three broken coordinated runs come from one pair, e09, whose hidden test is faulty (see below). Without it, the notes
  board and Foremerge each broke 0 of 68.
- With Foremerge, the share of broken merges on colliding tasks was 92 points lower than without coordination (95% interval:
  78 to 100).
- Cost of a run on colliding tasks, in model calls: $0.15 with no coordination, $0.38 with the notes board, $0.36 with
  Foremerge.

## What Foremerge saw

Agents were shown a finding in 70 of 72 Foremerge runs on colliding tasks. Where one task changed a function that the other
was starting to use, which Git merges cleanly, `finish_work` stopped the later agent in 6 of those 36 runs and named the branch
to merge first; none of the 36 broke. 106 of 192 Foremerge agents declared what their new code uses. On tasks that do not
collide, 13 of 24 runs showed a finding, mostly two plans touching the same file; none stopped the work.

## How it was done

- **Tasks:** 24 pairs on [boltons](https://github.com/mahmoud/boltons) 26.2.0, 18 that collide and 6 that do not, written by a
  separate session that was not told what Foremerge had changed. Each pair was proven beforehand by merging reference
  solutions: colliding pairs conflict or fail a hidden test, and one combined tree passes both tasks.
- **Runs:** each pair, with each of two agents (Claude Code with Claude Opus 5.5, Codex CLI with GPT-6.1 Sol at low effort), in
  each setup, twice: 288 runs, in an order fixed before the first run. The second agent started either together with the
  first or 60 seconds later.
- **Hidden tests** were written by a model from another provider (GPT-6 Astra) than the author of the tasks and solutions
  (Claude), from the task text and the library's source alone.
- **Agents** ran in their normal setup, in a sealed sandbox that could reach only the model provider.
- **Nothing was dropped.** Runs that failed for technical reasons, such as a lost connection to a model provider, were
  repeated, and are listed in the records.

## Disclosed problems

- **A faulty hidden test.** Pair e09's first test requires a new name to be the last entry of `__all__`, which a correct
  solution need not do. It was found after the runs and left in, so every run was scored alike. The records also give every
  number without e09.
- **The wrong build at first.** The first pass of Foremerge runs used a build from before the last fixes, by mistake. All 96
  Foremerge runs were repeated on the release code; the counted results are the repeat, and both are in the records.
- **The build differs from the release in one rule.** The repeat ran Foremerge with the fix for unmerged work at commit
  `c20c19f`. Release 1.0.0 has its final form, `8ce652c`, which differs only in how a landing is recorded.

## What this does not show

- Anything about other languages, large repositories, long tasks, or more than two agents.
- How often real work collides. We chose colliding tasks on purpose, so "68 of 72" is not a rate to expect.
- Time saved, or less review work. Neither was measured.

## Check it yourself

Everything is in [`benchmarks/results/2026-12-13`](../benchmarks/results/2026-12-13): the schedule, the tasks with their hidden tests and solutions, the prompts and skills each setup was given, one
record per run, both agents' patches, and the analysis.

```sh
python3 benchmarks/results/2026-12-13/analyse.py benchmarks/results/2026-12-13
```

This recomputes every number on this page. The runner that starts the agents is not published yet.
