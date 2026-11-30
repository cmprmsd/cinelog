import { describe, expect, it } from 'vitest';
import type { Timeline, TimelineBlock, TimelineRow } from '../../lib/api/types';
import { filterTimeline } from './filter';

const S = 'aaaaaaaa-0000-7000-8000-000000000001';

function block(seq: number, typed: string): TimelineBlock {
  return { session: S, seq, t_start: seq, ts_start: seq, ts_end: seq + 1, exit: 0, typed, cwd: '/srv', approx: false, depth: 0 };
}

function row(key: string, blocks: TimelineBlock[], parent: string | null = null): TimelineRow {
  return {
    key,
    label: key,
    host: 'h1',
    user: 'alice',
    tmux: { server: null, session_id: null, session: null, window: null, window_name: null, pane: null, pane_index: null },
    holder_comm: null,
    tty: null,
    group: null,
    parent,
    depth: parent ? 1 : 0,
    sessions: [],
    blocks,
    marks: [],
    density: [],
    activity: [],
  };
}

function timeline(lanes: TimelineRow[][], over: Partial<Timeline> = {}): Timeline {
  return {
    from: 0,
    to: 100,
    group: 'user',
    lanes: lanes.map((rows, i) => ({ key: `user:${i}`, label: `u${i}`, rows })),
    idle: [],
    annotations: [],
    commands: lanes.flat().reduce((n, r) => n + r.blocks.length, 0),
    aggregated: false,
    bin_secs: null,
    activity_bin_secs: 60,
    ...over,
  };
}

const keys = (tl: Timeline) => tl.lanes.map((l) => l.rows.map((r) => `${r.key}:${r.blocks.map((b) => b.seq).join(',')}`));

describe('filterTimeline', () => {
  const tl = timeline([
    [row('a', [block(1, 'ssh db1'), block(2, 'ls')]), row('b', [block(3, 'make')])],
    [row('c', [block(4, 'vim notes')]), row('c-sudo', [block(5, 'SSH db2')], 'c')],
  ]);

  it('keeps matching commands, their rows and the rows they nest in', () => {
    const f = filterTimeline(tl, ' Ssh ')!;
    expect(f.matched).toBe(2);
    expect(keys(f.timeline)).toEqual([['a:1'], ['c:', 'c-sudo:5']]);
    expect(f.timeline.commands).toBe(tl.commands);
  });

  it('drops lanes without a match', () => {
    expect(keys(filterTimeline(tl, 'make')!.timeline)).toEqual([['b:3']]);
    expect(filterTimeline(tl, 'nothing here')).toEqual({ timeline: { ...tl, lanes: [] }, matched: 0 });
  });

  it('is off for an empty needle and for density responses', () => {
    expect(filterTimeline(tl, '  ')).toBeNull();
    expect(filterTimeline({ ...tl, aggregated: true }, 'ssh')).toBeNull();
  });
});
