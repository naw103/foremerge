# Benchmark records, 13 December 2026

The records behind [`docs/benchmark-results.md`](../../../docs/benchmark-results.md). Setups are named by letter: **A**, no
coordination; **B**, the notes board (Foremerge with its checks switched off, built only for this study); **C**, Foremerge 1.0
with the skill it ships.

- `corpus/`: the 24 task pairs, their reference solutions and hidden tests.
- `prompts/`, `skills/`: exactly what each setup's agents were given.
- `schedule.json`: the run order, fixed before the first run.
- `runs.jsonl`: one record per counted run. `patches.jsonl`: both agents' changes.
- `first-build/`: the first pass of setup C, which used an older build by mistake. Not counted; kept.
- `rerun/`: setup C again on the release code. Counted.
- `without-e09/`: the analysis without the pair whose hidden test is faulty.
- `analyse.py`: recomputes every number. Run `python3 analyse.py .` in this folder.

The full agent transcripts are not published.
