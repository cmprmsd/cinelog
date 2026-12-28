import { expect, FIX, search, test } from './helpers.ts';

test.describe('search', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/');
  });

  test('highlights command hits with <mark>', async ({ page }) => {
    await search(page, 'needle');
    const rows = page.getByTestId('results').getByRole('listitem');
    await expect(rows.first()).toBeVisible();
    const marks = page.getByTestId('results').locator('mark');
    await expect(marks.first()).toHaveText('needle');
    await expect(rows.filter({ hasText: 'grep -n needle haystack.txt' })).toHaveCount(1);
  });

  test('finds output and renders markup as text', async ({ page }) => {
    await search(page, 'onerror', 'out');
    const row = page.getByTestId('results').getByRole('listitem').first();
    await expect(row).toContainText(FIX.evil);
    await expect(row.locator('mark')).toHaveText('onerror');
    await expect(page.getByTestId('results').locator('img')).toHaveCount(0);
    expect(await page.title()).toBe('cinelog');
  });

  test('groups hits of one command', async ({ page }) => {
    await search(page, 'needle', 'both');
    const head = page.getByTestId('results').getByRole('listitem').filter({ hasText: 'grep -n needle' }).first();
    const more = head.getByRole('button', { name: /1 more hit/ });
    await expect(more).toBeVisible();
    await more.click();
    await expect(page.getByTestId('results').getByRole('listitem').filter({ hasText: 'a needle in the haystack' })).toHaveCount(1);
  });

  test('keeps filters in the URL', async ({ page }) => {
    await search(page, 'e');
    // The mock always flags a one-letter scan; a real server only when the scan hit its cap.
    if (process.env.CINELOG_E2E_MOCK) await expect(page.getByTestId('partial')).toBeVisible();
    await page.getByRole('button', { name: 'Filters' }).click();
    await page.getByLabel('exit').selectOption('fail');
    await expect(page).toHaveURL(/exit=fail/);
    await expect(page.getByRole('list', { name: 'Active filters' })).toContainText('exit ≠0');
    await page.reload();
    await expect(page.getByTestId('search-input')).toHaveValue('e');
    await expect(page.getByRole('list', { name: 'Active filters' })).toContainText('exit ≠0');
    const rows = page.getByTestId('results').getByRole('listitem');
    await expect(rows.filter({ hasText: 'cat evil.html' })).toHaveCount(1);
    await expect(rows.filter({ hasText: 'echo hello' })).toHaveCount(0);
    const count = page.getByTestId('result-count');
    await expect(count).not.toContainText('…');
    const failed = (await count.textContent())!;
    await page.getByRole('button', { name: 'Remove filter exit ≠0' }).click();
    await expect(page).not.toHaveURL(/exit=/);
    // The list is virtualised and `echo hello` may sit below the rendered rows: compare counts.
    await expect(count).not.toContainText('…');
    await expect(count).not.toHaveText(failed);
    await expect(count).toHaveText(/^\d+\+? hits$/);
  });

  test('the host filter offers the known hosts', async ({ page }) => {
    await search(page, 'e');
    await page.getByRole('button', { name: 'Filters' }).click();
    const host = page.getByTestId('search-host-input');
    await expect(host).toHaveAttribute('list', 'search-host-list');
    // The names come from the server (`GET /api/hosts`).
    await expect(page.locator(`#search-host-list option[value="${FIX.host}"]`)).toHaveCount(1);
    await host.fill(FIX.host);
    await host.press('Enter');
    await expect(page).toHaveURL(new RegExp(`host=${FIX.host}`));
    await expect(page.getByRole('list', { name: 'Active filters' })).toContainText(`host: ${FIX.host}`);
    await expect(page.getByTestId('results').getByRole('listitem').first()).toContainText(`@${FIX.host}`);
  });

  test('filters by command; the list beside the player resizes', async ({ page }) => {
    await search(page, 'haystack', 'out');
    const rows = page.getByTestId('results').getByRole('listitem');
    // `ls /srv` prints haystack.txt too (a real server also finds the echoed command line).
    await expect(rows.filter({ hasText: 'ls /srv' })).toHaveCount(1);
    await page.getByRole('button', { name: 'Filters' }).click();
    await page.getByTestId('search-command-input').fill('GREP');
    await page.getByTestId('search-command-input').press('Enter');
    await expect(page).toHaveURL(/command=GREP/);
    await expect(rows.filter({ hasText: 'ls /srv' })).toHaveCount(0);
    await expect(rows.filter({ hasNotText: 'grep -n needle haystack.txt' })).toHaveCount(0);
    await expect(rows.first()).toContainText('grep -n needle haystack.txt');

    await rows.first().locator('a.hit').click();
    const list = page.locator('section.results');
    const splitter = page.getByTestId('search-splitter');
    await expect(splitter).toBeVisible();
    const before = (await list.boundingBox())!.width;
    const box = (await splitter.boundingBox())!;
    await page.mouse.move(box.x + box.width / 2, box.y + 100);
    await page.mouse.down();
    await page.mouse.move(box.x + 200, box.y + 100, { steps: 5 });
    await page.mouse.up();
    await expect.poll(async () => (await list.boundingBox())!.width).toBeGreaterThan(before + 150);
    await splitter.focus();
    await page.keyboard.press('Enter');
    await expect.poll(async () => Math.round((await list.boundingBox())!.width)).toBe(Math.round(before));
  });

  test('marks legacy and approximate hits', async ({ page }) => {
    await search(page, 'legacy-target');
    const row = page.getByTestId('results').getByRole('listitem').first();
    await expect(row.locator('.badge.approx')).toHaveText('approx');
    await expect(row.locator('.badge.legacy')).toBeVisible();
  });

  test('a failing next page is requested once, then again only on retry', async ({ page }) => {
    let cursorCalls = 0;
    let fail = true;
    await page.route('**/api/search?*', async (route) => {
      const url = new URL(route.request().url());
      // The page that beforeEach opened may still be loading its own (empty) search.
      if (url.searchParams.has('session') || url.searchParams.get('q') !== 'needle') return route.continue();
      if (url.searchParams.get('cursor')) {
        cursorCalls += 1;
        if (fail) return route.fulfill({ status: 503, json: { error: 'unavailable', message: 'index rebuild in progress' } });
        return route.fulfill({ json: { hits: [], next: null, partial: false, capped: false } });
      }
      const r = await (await route.fetch()).json();
      const hits = Array.from({ length: 5 }, (_, i) => ({ ...r.hits[0], id: `c:paged:${i}`, cmd_seq: 1000 + i }));
      return route.fulfill({ json: { hits, next: 'p2', partial: false, capped: false } });
    });
    await page.goto('/?q=needle');
    await expect(page.getByRole('status').filter({ hasText: 'index rebuild in progress' })).toBeVisible();
    await page.waitForTimeout(1500);
    expect(cursorCalls).toBe(1);
    // Scrolling the failed list does not retry on its own either.
    await page.getByTestId('results').hover();
    await page.mouse.wheel(0, 400);
    await page.waitForTimeout(300);
    expect(cursorCalls).toBe(1);
    fail = false;
    await page.getByTestId('retry-more').click();
    await expect(page.getByTestId('result-count')).toHaveText('5 hits');
    expect(cursorCalls).toBe(2);
  });
});
