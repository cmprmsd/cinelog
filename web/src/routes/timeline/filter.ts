// Live command filter of the timeline: narrows a loaded response in the browser.

import type { Timeline, TimelineBlock } from '../../lib/api/types';

/** Lowercased `typed` per block; responses are never mutated, so blocks are stable keys. */
const lowered = new WeakMap<TimelineBlock, string>();

function lower(b: TimelineBlock): string {
  let s = lowered.get(b);
  if (s === undefined) {
    s = b.typed.toLowerCase();
    lowered.set(b, s);
  }
  return s;
}

export interface Filtered {
  timeline: Timeline;
  /** Commands that match. */
  matched: number;
}

/**
 * `tl` with only the commands whose first line contains `needle` (case-insensitive), and only
 * the rows (and lanes) holding one of them. A row a kept row is nested in stays, so the nested
 * row keeps its place. Marks, sessions and activity of kept rows are left as they are.
 * `null`: no filter, or an aggregated response (density bins have no command text).
 */
export function filterTimeline(tl: Timeline, needle: string): Filtered | null {
  const n = needle.trim().toLowerCase();
  if (!n || tl.aggregated) return null;
  let matched = 0;
  const lanes: Timeline['lanes'] = [];
  for (const lane of tl.lanes) {
    const hits = new Map<string, TimelineBlock[]>();
    for (const r of lane.rows) {
      const blocks = r.blocks.filter((b) => lower(b).includes(n));
      matched += blocks.length;
      hits.set(r.key, blocks);
    }
    const parent = new Map(lane.rows.map((r) => [r.key, r.parent]));
    const keep = new Set<string>();
    for (const r of lane.rows) {
      if (!hits.get(r.key)?.length) continue;
      for (let k: string | null | undefined = r.key; k && !keep.has(k); k = parent.get(k)) keep.add(k);
    }
    const rows = lane.rows.filter((r) => keep.has(r.key)).map((r) => ({ ...r, blocks: hits.get(r.key) ?? [] }));
    if (rows.length) lanes.push({ ...lane, rows });
  }
  return { timeline: { ...tl, lanes }, matched };
}
