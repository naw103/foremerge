"""Recompute every number in the report from runs.jsonl: python3 analyse.py [folder]"""
import json
import random
import sys
from collections import defaultdict
from pathlib import Path

ARMS, CLIENTS = 'ABC', ('claude', 'codex')
DRAWS = 20000


def load(folder):
    """Read runs.jsonl. Only blocks with all three arms are compared."""
    rows = [json.loads(line) for line in (Path(folder) / 'runs.jsonl').read_text().splitlines()]
    final, void = [r for r in rows if not r['void']], [r for r in rows if r['void']]
    done = defaultdict(set)
    for r in final:
        done[r['pair'], r['client'], r['repeat']].add(r['arm'])
    return [r for r in final if len(done[r['pair'], r['client'], r['repeat']]) == 3], final, void


def rates(records, arm, value=lambda r: float(r['joint_failure'])):
    """Mean per pair (and client), so every pair weighs the same."""
    cells = defaultdict(list)
    for r in records:
        if r['arm'] == arm:
            cells[r['pair']].append(value(r))
    return {k: sum(v) / len(v) for k, v in cells.items()}


def contrast(records, one, other, rng):
    """Mean paired difference with a 95% interval from resampling whole pairs."""
    a, b = rates(records, one), rates(records, other)
    diffs = [a[k] - b[k] for k in sorted(a.keys() & b.keys())]
    if not diffs:
        return None
    draws = sorted(sum(rng.choices(diffs, k=len(diffs))) / len(diffs) for _ in range(DRAWS))
    # Exact two-sided sign-flip test over pairs.
    observed, n = abs(sum(diffs)), len(diffs)
    if n <= 16:
        extreme = sum(abs(sum(d if m >> i & 1 else -d for i, d in enumerate(diffs))) >= observed - 1e-12 for m in range(2 ** n)) / 2 ** n
    else:
        extreme = sum(abs(sum(rng.choice((d, -d)) for d in diffs)) >= observed - 1e-12 for _ in range(DRAWS)) / DRAWS
    return {'difference': sum(diffs) / n, 'low': draws[int(.025 * DRAWS)], 'high': draws[int(.975 * DRAWS)], 'p': extreme, 'pairs': n}


def summary(folder):
    records, final, void = load(folder)
    rng = random.Random(1)
    out = {'finished': len(final), 'in_complete_blocks': len(records), 'void': [(v['name'], v['void'][:200]) for v in void],
           'usd': round(sum(r['usd'] for r in final + void), 2), 'cells': {}, 'contrasts': {}, 'detail': {}}
    for label in ('collision', 'independent'):
        for client in (*CLIENTS, 'both'):
            group = [r for r in records if r['label'] == label and client in (r['client'], 'both')]
            if not group:
                continue
            for arm in ARMS:
                rows = [r for r in group if r['arm'] == arm]
                kinds = defaultdict(int)
                for r in rows:
                    if r['joint_failure']:
                        kinds[r['failure_kind']] += 1
                out['cells'][f'{label}/{client}/{arm}'] = {
                    'failed': sum(r['joint_failure'] for r in rows), 'runs': len(rows), 'first_failure_kind': dict(kinds),
                    'own_tasks_passed': sum(sum(bool(x) for x in r['own_branch_pass']) for r in rows), 'tasks': 2 * len(rows),
                    'one_branch_contains_other': sum(any(r['contains_peer']) for r in rows),
                    'usd_per_run': round(sum(r['usd'] for r in rows) / len(rows), 3),
                    'wall_s_per_run': round(sum(r['agent_wall_s'] for r in rows) / len(rows)),
                    'hit_limit': sum(any(a['limit'] or a['ended'] != 'finished' for a in r['agents']) for r in rows)}
            for other in 'AB':
                out['contrasts'][f'{label}/{client}/C-{other}'] = contrast(group, 'C', other, rng)
            out['contrasts'][f'{label}/{client}/B-A'] = contrast(group, 'B', 'A', rng)
    for kind in sorted({r['kind'] for r in records}):
        out['detail'][kind] = {arm: '%d/%d' % (sum(r['joint_failure'] for r in records if r['kind'] == kind and r['arm'] == arm),
                                              sum(r['kind'] == kind and r['arm'] == arm for r in records)) for arm in ARMS}
    # Looked at after the results were known.
    out['exploratory'] = {'failed_by_start': {}, 'follow_up': {}}
    for label in ('collision', 'independent'):
        for stagger in (0, 60):
            out['exploratory']['failed_by_start'][f'{label}/second agent {stagger} s later'] = {
                arm: '%d/%d' % (sum(r['joint_failure'] for r in records if (r['label'], r['stagger_s'], r['arm']) == (label, stagger, arm)),
                                sum((r['label'], r['stagger_s'], r['arm']) == (label, stagger, arm) for r in records)) for arm in ARMS}
    for client in CLIENTS:
        late = [r for r in records if (r['label'], r['stagger_s'], r['client']) == ('collision', 60, client)]
        out['exploratory']['failed_by_start'][f'collision/second agent 60 s later/{client}'] = {
            arm: '%d/%d' % (sum(r['joint_failure'] for r in late if r['arm'] == arm), sum(r['arm'] == arm for r in late)) for arm in ARMS}
    seen = Path(folder) / 'findings-by-run.json'
    if seen.exists():
        rows = json.loads(seen.read_text())

        def share(group, key):
            return '%d/%d' % (sum(bool(x[key]) for x in group), len(group))
        out['findings'] = {'severities_shown': sorted({s for x in rows for s in x['live_severities']})}
        for shape in ('same place', 'new caller', 'independent'):
            group = [x for x in rows if x['shape'] == shape]
            out['findings'][shape] = {
                'shown_to_agents': share(group, 'live_finding'),
                'shown_when_started_together': share([x for x in group if x['stagger_s'] == 0], 'live_finding'),
                'shown_when_second_started_60_s_later': share([x for x in group if x['stagger_s'] == 60], 'live_finding'),
                'replay_with_both_plans_open': share(group, 'replay_finding')}
        for shown in (True, False):
            group = [x for x in rows if x['shape'] != 'independent' and x['live_finding'] == shown]
            out['findings']['colliding runs broken, finding shown' if shown else 'colliding runs broken, no finding shown'] = share(group, 'joint_failure')
    carried = Path(folder) / 'carryover.json'
    if carried.exists():
        value = json.loads(carried.read_text())
        out['replay_against_later_version'] = {'compared': value['compared'], 'runs': value['runs'], 'runs_with_different_findings': len(value['runs_with_different_findings'])}
    extra = Path(folder) / 'followup/runs.jsonl'
    if extra.exists():
        rows = [json.loads(line) for line in extra.read_text().splitlines()]
        out['exploratory']['follow_up'] = {arm: '%d/%d' % (sum(r['joint_failure'] for r in rows if r['arm'] == arm and not r['void']),
                                                           sum(r['arm'] == arm and not r['void'] for r in rows)) for arm in 'BC'}
        out['exploratory']['follow_up_usd'] = round(sum(r['usd'] for r in rows), 2)
    return out


if __name__ == '__main__':
    folder = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parent
    print(json.dumps(summary(folder), indent=1))
