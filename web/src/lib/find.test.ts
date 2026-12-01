import { describe, expect, it } from 'vitest';
import type { SearchResponse } from './api/types';
import { collectMatches, findParams, matchAt, railMarks, stepMatch } from './find';
import { hit } from './test-data';

const page = (ts: number[], next: string | null, over: Partial<SearchResponse> = {}): SearchResponse => ({
  hits: ts.map((t, i) => hit({ id: `o:${t}:${i}`, kind: 'output', t })),
  next,
  partial: false,
  capped: false,
  ...over,
});

describe('find in a recording', () => {
  it('asks for every matching line of the session', () => {
    // `hidden`: a hidden (`TERM=dumb` legacy) session is found in too; `session` narrows it.
    expect(findParams('u1', 'added')).toEqual({ q: 'added', in: 'both', session: 'u1', lines: true, hidden: true, limit: 500 });
    expect(findParams('u1', 'added', 'c2').cursor).toBe('c2');
  });

  it('follows every page and sorts the matches by time', async () => {
    const asked: (string | undefined)[] = [];
    const found = await collectMatches(async (cursor) => {
      asked.push(cursor);
      return cursor ? page([2, 2, 1], null) : page([9, 5, 5.5], 'p2');
    });
    expect(asked).toEqual([undefined, 'p2']);
    expect(found.hits.map((h) => h.t)).toEqual([1, 2, 2, 5, 5.5, 9]);
    expect(found.hits.slice(1, 3).map((h) => h.id)).toEqual(['o:2:0', 'o:2:1']);
    expect(found.truncated).toBe(false);
  });

  it('flags a partial scan and the page cap', async () => {
    expect((await collectMatches(async () => page([1], null, { partial: true }))).truncated).toBe(true);
    const capped = await collectMatches(async () => page([1], 'more'), 3);
    expect(capped.hits).toHaveLength(3);
    expect(capped.truncated).toBe(true);
    let pages = 0;
    const many = await collectMatches(
      async () => {
        pages += 1;
        return page([1, 2, 3, 4], 'more');
      },
      20,
      10,
    );
    expect([pages, many.hits.length, many.truncated]).toEqual([3, 12, true]);
  });

  it('draws at most one rail mark per slice of the session', () => {
    expect(railMarks([1, 1.01, 1.99, 2.5, 50, 99.99], 100, 100)).toEqual([1, 2.5, 50, 99.99]);
    expect(railMarks([3, 3, 4], 0)).toEqual([3, 4]);
  });

  it('knows which match the player is at', () => {
    const times = [4, 4.2, 10];
    expect(matchAt(times, null, 0)).toBe(-1);
    expect(matchAt(times, null, 4.2)).toBe(1);
    expect(matchAt(times, null, 30)).toBe(2);
    expect(matchAt(times, 0, 4.3), 'the selected one while playback is near it').toBe(0);
    expect(matchAt(times, 0, 9), 'not once it moved on').toBe(1);
  });

  it('steps by match, also between matches a split second apart, and wraps', () => {
    const times = [4, 4.2, 10];
    expect(stepMatch([], null, 0, 1)).toBeNull();
    expect(stepMatch(times, null, 0, 1)).toEqual({ i: 0, wrapped: false });
    expect(stepMatch(times, 0, 4, 1)).toEqual({ i: 1, wrapped: false });
    expect(stepMatch(times, 1, 4.25, 1)).toEqual({ i: 2, wrapped: false });
    expect(stepMatch(times, 2, 10, 1)).toEqual({ i: 0, wrapped: true });
    expect(stepMatch(times, 1, 4.2, -1)).toEqual({ i: 0, wrapped: false });
    expect(stepMatch(times, 0, 4, -1)).toEqual({ i: 2, wrapped: true });
    // The player was moved away from the selected match: step from where it is now.
    expect(stepMatch(times, 0, 7, 1)).toEqual({ i: 2, wrapped: false });
    expect(stepMatch(times, 2, 7, -1)).toEqual({ i: 1, wrapped: false });
    expect(stepMatch(times, null, 4, 1), 'a match exactly here is not the next one').toEqual({ i: 1, wrapped: false });
    // Playback moved on from the selected match past the next one: never step back to it.
    expect(stepMatch(times, 0, 4.5, 1)).toEqual({ i: 2, wrapped: false });
    // Matches at one time (lines indexed before line times) are stepped through one by one.
    expect(stepMatch([4.2, 4.2, 10], 0, 4.2, 1)).toEqual({ i: 1, wrapped: false });
    expect(stepMatch([4.2, 4.2, 10], 1, 4.2, -1)).toEqual({ i: 0, wrapped: false });
  });
});
