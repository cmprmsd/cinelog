// Find in a recording: every place in one session where a text appears, as a command line
// (at its start) or as a line of output (when that line was written).

import type { SearchHit, SearchParams, SearchResponse } from './api/types';

/** Commands and output chunks per request (a page holds at most about 2000 line hits). */
export const FIND_PAGE = 500;
export const FIND_PAGES = 20;
/** Matches kept; the list says when there are more. */
export const FIND_MAX = 5000;

/**
 * The search for `q` inside session `session`: one hit per matching line. `hidden`: the
 * session filter already narrows it to this one, hidden (`TERM=dumb`) or not.
 */
export function findParams(session: string, q: string, cursor?: string): SearchParams {
  return { q, in: 'both', session, lines: true, hidden: true, limit: FIND_PAGE, ...(cursor ? { cursor } : {}) };
}

export interface Found {
  /** Oldest first. */
  hits: SearchHit[];
  /** The server or the page cap left matches out. */
  truncated: boolean;
}

/**
 * Follows the pages (the API answers newest first) up to `maxPages` or `max` matches, and
 * sorts the matches by time.
 */
export async function collectMatches(
  fetchPage: (cursor: string | undefined) => Promise<SearchResponse>,
  maxPages = FIND_PAGES,
  max = FIND_MAX,
): Promise<Found> {
  const hits: SearchHit[] = [];
  let truncated = false;
  let cursor: string | undefined;
  for (let page = 0; ; page += 1) {
    if (page === maxPages || hits.length >= max) {
      truncated = true;
      break;
    }
    const r = await fetchPage(cursor);
    hits.push(...r.hits);
    truncated ||= r.partial || r.capped;
    if (!r.next) break;
    cursor = r.next;
  }
  // Stable: lines of one chunk without their own times keep their order.
  hits.sort((a, b) => a.t - b.t);
  return { hits, truncated };
}

/**
 * The rail's marks: one per 1/`buckets` of the session, so a long list of matches draws at
 * most `buckets` marks.
 */
export function railMarks(times: readonly number[], duration: number, buckets = 1000): number[] {
  if (!(duration > 0)) return [...new Set(times)];
  const seen = new Set<number>();
  const out: number[] = [];
  for (const t of times) {
    const b = Math.floor((t / duration) * buckets);
    if (seen.has(b)) continue;
    seen.add(b);
    out.push(t);
  }
  return out;
}

/** Player time within this of a match still counts as being at it (playback moves on). */
export const AT_MATCH = 0.6;
const EPS = 0.001;

/** How many of the ascending `times` are at or before `t` (binary search). */
function countUpTo(times: readonly number[], t: number): number {
  let lo = 0;
  let hi = times.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (times[mid]! <= t) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

const near = (times: readonly number[], selected: number | null, t: number): selected is number =>
  selected !== null && selected < times.length && Math.abs(times[selected]! - t) <= AT_MATCH;

/** The match the player is at: `selected` while near it, else the last one at or before `t`. */
export function matchAt(times: readonly number[], selected: number | null, t: number): number {
  if (near(times, selected, t)) return selected;
  return countUpTo(times, t + EPS) - 1;
}

/**
 * The match `dir` steps from the player's position, wrapping around the ends; `null`
 * without matches. Steps by index, so matches a split second apart are not skipped.
 */
export function stepMatch(
  times: readonly number[],
  selected: number | null,
  t: number,
  dir: 1 | -1,
): { i: number; wrapped: boolean } | null {
  const n = times.length;
  if (!n) return null;
  let i: number;
  if (near(times, selected, t)) {
    // The one beside the selected match (also at the same time or a split second away),
    // skipping those the playback has already passed.
    i = selected + dir;
    if (dir === 1) while (i < n && times[i]! < t - EPS) i += 1;
    else while (i >= 0 && times[i]! > t + EPS) i -= 1;
  } else {
    // The first match after the player, the last one before it.
    i = dir === 1 ? countUpTo(times, t + EPS) : countUpTo(times, t - EPS - 1e-9) - 1;
  }
  if (i >= n) return { i: 0, wrapped: true };
  if (i < 0) return { i: n - 1, wrapped: true };
  return { i, wrapped: false };
}
