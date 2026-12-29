<script lang="ts">
  import { api, ApiFailure, errorText, isAbort, retryNotFound } from '../api/client';
  import AnnotationsPanel from '../annotations/AnnotationsPanel.svelte';
  import type { BusEvent, Command, SessionDetail } from '../api/types';
  import { bus } from '../api/events.svelte';
  import { chapterAt, nextChapter, prevChapter, stepHit } from '../chapters';
  import ExportMenu from '../export/ExportMenu.svelte';
  import type { FitMode } from '../fit';
  import { toSearchParams, type SearchState } from '../filters';
  import { collectMatches, findParams, matchAt, railMarks, stepMatch, type Found } from '../find';
  import { fmtClock, fmtDuration, fmtTs, keyLabel, oneLine, tzLabel } from '../format';
  import { useKeys } from '../keymap';
  import { markerBands } from '../markers';
  import { collectHitTimes } from '../results';
  import { playerTheme, prefs } from '../prefs.svelte';
  import { liveHref, sessionHref } from '../route';
  import { router } from '../router.svelte';
  import type { AnnotationSpan, TimeRange } from '../spans';
  import CommandStrip from './CommandStrip.svelte';
  import FitToggle from './FitToggle.svelte';
  import Player from './Player.svelte';
  import Rail from './Rail.svelte';
  import Snippet from './Snippet.svelte';
  import { whereLabel } from '../tmux';

  interface Props {
    uuid: string;
    /** Where to start: a time, or a command (its start). A new object seeks again. */
    target: { t?: number | null; cmd?: number | null };
    search: SearchState;
    onclose?: () => void;
    /** A command of this session was forgotten (lets the result list drop its hits). */
    onforget?: (session: string, seq: number) => void;
  }
  let { uuid, target, search, onclose, onforget }: Props = $props();

  const HIT_DEBOUNCE_MS = 200;
  const HIT_PAGE = 500;
  /** At most this many pages of session hits (10 000) feed `n`/`N` and the rail. */
  const HIT_PAGES = 20;

  let detail = $state<SessionDetail | null>(null);
  let commands = $state<Command[]>([]);
  let loadError = $state<string | null>(null);
  let hitTimes = $state<number[]>([]);
  let hitsTruncated = $state(false);
  let currentTime = $state(0);
  let duration = $state<number | null>(null);
  let playing = $state(false);
  let keys = $state<string[]>([]);
  let seek = $state({ t: 0, nonce: 0 });
  let notice = $state<string | null>(null);
  let exportMenu: ExportMenu | undefined = $state();
  let annotations: AnnotationsPanel | undefined = $state();
  let annotationSpans = $state<AnnotationSpan[]>([]);
  let selection = $state<TimeRange | null>(null);
  let player: Player | undefined = $state();
  let fitEffective = $state<FitMode>('screen');
  let reload = $state(0);

  /** Find in this recording: its own query, independent of the search that opened it. */
  const FIND_DEBOUNCE_MS = 250;
  /** Matches listed below the player; `n`/`N` and the rail reach all of them. */
  const FIND_LIST_MAX = 300;
  let findText = $state('');
  let found = $state.raw<Found>({ hits: [], truncated: false });
  let findBusy = $state(false);
  let findError = $state<string | null>(null);
  /** The match last jumped to, while the player stays near it. */
  let findSel = $state<number | null>(null);
  let findList = $state(true);
  let findInput: HTMLInputElement | undefined = $state();
  const findQuery = $derived(findText.trim());
  const findTimes = $derived(found.hits.map((h) => h.t));
  const findAt = $derived(matchAt(findTimes, findSel, currentTime));

  const s = $derived(detail?.session ?? null);
  const total = $derived(duration ?? s?.duration ?? commands.at(-1)?.t_end ?? 0);
  const current = $derived(chapterAt(commands, currentTime));
  const currentCmd = $derived(current >= 0 ? commands[current] : undefined);
  const focusSeq = $derived(target.cmd ?? null);
  const marks = $derived(markerBands(detail?.markers ?? [], detail?.masked ?? [], total, s?.scope ?? null));
  // While finding, the rail and `n`/`N` follow the matches instead of the search's hits.
  const railHits = $derived(railMarks(findQuery ? findTimes : hitTimes, total));

  $effect(() => {
    const id = uuid;
    void reload;
    const ctl = new AbortController();
    loadError = null;
    retryNotFound(() => Promise.all([api.session(id, ctl.signal), api.commands(id, ctl.signal)]), ctl.signal).then(
      ([d, c]) => {
        // A link from outside to a session that is still running, without a position in
        // it, means "show me that terminal": the live view, which links back here.
        const entered = router.path === sessionHref(id) && router.takeEntry(router.path);
        if (entered && d.session.state === 'live' && router.search === '') {
          router.goto(liveHref(id), { replace: true });
          return;
        }
        detail = d;
        commands = c.commands;
      },
      (e) => {
        if (isAbort(e)) return;
        detail = null;
        commands = [];
        loadError =
          e instanceof ApiFailure && e.status === 404 ? 'This session does not exist or was forgotten.' : errorText(e);
      },
    );
    return () => ctl.abort();
  });

  // Something of this session was forgotten elsewhere (another browser, the CLI): reload.
  // Our own forget reloads by itself, so its event is skipped once.
  let ownForget: string | null = null;
  const forgetKey = (seq: number) => `${uuid}:${seq}`;
  $effect(() =>
    bus.subscribe((e: BusEvent) => {
      if (e.type !== 'forgotten' || e.data.target.uuid !== uuid) return;
      const t = e.data.target;
      if (t.kind === 'command' && ownForget === forgetKey(t.seq)) {
        ownForget = null;
        return;
      }
      seekTo(currentTime);
      reload += 1;
    }),
  );

  // Seek target: a time wins; a command resolves once the chapters are known. Each target
  // object seeks once (a reload after forget does not jump back).
  let seekedTarget: Props['target'] | null = null;
  let nonce = 0;
  $effect(() => {
    const tg = target;
    if (tg === seekedTarget) return;
    if (tg.t !== null && tg.t !== undefined) {
      seekedTarget = tg;
      seekTo(tg.t);
    } else if (tg.cmd !== null && tg.cmd !== undefined) {
      const c = commands.find((x) => x.seq === tg.cmd);
      if (c) {
        seekedTarget = tg;
        seekTo(c.t_start);
      }
    } else {
      seekedTarget = tg;
    }
  });

  // Hits of the current query inside this session, for `n`/`N` and the rail. Every cursor
  // page is followed: the API is newest-first, so one page would lose the oldest hits.
  const hitQuery = $derived(search.q ? JSON.stringify(search) : '');
  let firstHitQuery = true;
  $effect(() => {
    const id = uuid;
    const key = hitQuery;
    void reload;
    if (!key) {
      hitTimes = [];
      hitsTruncated = false;
      return;
    }
    const ctl = new AbortController();
    const state = JSON.parse(key) as SearchState;
    const run = () => {
      const now = new Date();
      collectHitTimes(
        (cursor) => api.search(toSearchParams(state, now, { session: id, limit: HIT_PAGE, cursor }), ctl.signal),
        HIT_PAGES,
      ).then(
        (r) => {
          hitTimes = r.times;
          hitsTruncated = r.truncated;
        },
        () => {},
      );
    };
    const timer = setTimeout(run, firstHitQuery ? 0 : HIT_DEBOUNCE_MS);
    firstHitQuery = false;
    return () => {
      clearTimeout(timer);
      ctl.abort();
    };
  });

  $effect(() => {
    const q = findQuery;
    const id = uuid;
    void reload;
    findSel = null;
    findError = null;
    if (!q) {
      found = { hits: [], truncated: false };
      findBusy = false;
      return;
    }
    findBusy = true;
    const ctl = new AbortController();
    const timer = setTimeout(() => {
      collectMatches((cursor) => api.search(findParams(id, q, cursor), ctl.signal)).then(
        (r) => {
          found = r;
          findBusy = false;
        },
        (e) => {
          if (isAbort(e)) return;
          found = { hits: [], truncated: false };
          findBusy = false;
          findError = errorText(e);
        },
      );
    }, FIND_DEBOUNCE_MS);
    return () => {
      clearTimeout(timer);
      ctl.abort();
    };
  });

  function seekTo(t: number): void {
    nonce += 1;
    seek = { t, nonce };
  }

  function jumpToMatch(i: number): void {
    const h = found.hits[i];
    if (!h) return;
    findSel = i;
    seekTo(h.t);
  }

  function stepFind(dir: 1 | -1): void {
    // The matches of the previous text are still listed until the new ones arrive.
    if (findBusy) return;
    const step = stepMatch(findTimes, findSel, currentTime, dir);
    if (!step) {
      if (!findBusy) flash('No matches in this recording.');
      return;
    }
    jumpToMatch(step.i);
    if (step.wrapped) flash(dir === 1 ? 'Back at the first match.' : 'Back at the last match.');
  }

  function findKey(e: KeyboardEvent): void {
    if (e.key !== 'Enter' || e.isComposing) return;
    e.preventDefault();
    stepFind(e.shiftKey ? -1 : 1);
  }

  function flash(text: string): void {
    notice = text;
    setTimeout(() => {
      if (notice === text) notice = null;
    }, 2500);
  }

  $effect(() =>
    useKeys({
      'next-chapter': () => {
        const c = nextChapter(commands, currentTime);
        if (c) seekTo(c.t_start);
      },
      'prev-chapter': () => {
        const c = prevChapter(commands, currentTime);
        if (c) seekTo(c.t_start);
      },
      'next-hit': () => {
        if (findQuery) return stepFind(1);
        const t = stepHit(hitTimes, currentTime, 1);
        if (t !== undefined) seekTo(t);
        else if (hitTimes.length) flash('No further hits in this session.');
      },
      'prev-hit': () => {
        if (findQuery) return stepFind(-1);
        const t = stepHit(hitTimes, currentTime, -1);
        if (t !== undefined) seekTo(t);
        else if (hitTimes.length) flash('No earlier hits in this session.');
      },
      find: () => {
        if (!findInput) return false;
        findInput.focus();
        findInput.select();
      },
      'toggle-play': () => player?.toggle(),
      'back-5': () => player?.step(-5),
      'forward-5': () => player?.step(5),
      export: () => exportMenu?.open() ?? false,
      annotate: () => annotations?.annotate() ?? false,
      'toggle-fit': () => prefs.toggleFit(),
      escape: () => {
        if (exportMenu?.close()) return;
        if (selection) {
          selection = null;
          return;
        }
        if (!onclose) return false;
        onclose();
      },
    }),
  );

  const linkFor = (c: Command | undefined) => location.origin + sessionHref(uuid, c ? { cmd: c.seq } : {});

  async function copyLink(): Promise<void> {
    const url = linkFor(currentCmd);
    try {
      await navigator.clipboard.writeText(url);
      flash('Link copied.');
    } catch {
      window.prompt('Copy this link:', url);
    }
  }

  async function forgetCurrent(): Promise<void> {
    const c = currentCmd;
    if (!c) return;
    const ok = window.confirm(
      `Forget "$ ${oneLine(c.typed).slice(0, 80)}"?\n\nIt is removed from search, and playback and export mask its output. The cast file on disk is not changed.`,
    );
    if (!ok) return;
    ownForget = forgetKey(c.seq);
    try {
      await api.forget({ session_uuid: uuid, cmd_seq: c.seq });
      flash('Forgotten.');
      // Reloads the chapters, markers and hits, and remounts the player so the masked
      // recording replaces the one already loaded; the new player resumes at this position.
      seekTo(currentTime);
      reload += 1;
      onforget?.(uuid, c.seq);
    } catch (e) {
      ownForget = null;
      flash(`Forget failed: ${errorText(e)}`);
    }
  }

  function onKey(data: string): void {
    keys = [...keys, keyLabel(data)].slice(-40);
  }

  const location_ = (d: SessionDetail) => (d.session.tmux.pane ? `tmux ${whereLabel(d.session)}` : whereLabel(d.session));
</script>

<section class="session" aria-label="Session" data-testid="session-view" data-uuid={uuid}>
  {#if loadError}
    <div class="banner warn" role="alert">{loadError}</div>
    {#if onclose}<button type="button" onclick={onclose}>Close</button>{/if}
  {:else if !detail || !s}
    <p class="muted" role="status">Loading session…</p>
  {:else}
    <!-- Header, player, rail, strip and the current command fill the visible height; the
         player takes what the others leave. Annotations follow below. -->
    <div class="stage">
      <header class="head">
        <div class="title">
          <h2>
            {#if s.state === 'live'}<span class="live-dot" aria-label="live"></span>{/if}
            <span>{s.user}@{s.host}</span>
            {#if s.sudo_user}<span class="muted">(sudo by {s.sudo_user})</span>{/if}
          </h2>
          <div class="meta muted">
            <span>{fmtTs(s.started_at, prefs.utc)} {tzLabel(prefs.utc)}</span>
            <span>{fmtDuration(s.duration)}</span>
            <span>{location_(detail)}</span>
            <span>{s.scope}</span>
            {#if s.state !== 'ended'}<span class="badge">{s.state}</span>{/if}
            {#if s.legacy}<span class="badge legacy">legacy</span>{/if}
            {#if detail.play_mode === 'segmented'}<span class="badge" title="large cast, loaded in segments">segmented</span>{/if}
          </div>
          {#if detail.parent || detail.children.length}
            <div class="links">
              {#if detail.parent}
                <a href={`/s/${detail.parent.uuid}`} onclick={router.link} data-testid="parent-link"
                  >↖ back to parent ({detail.parent.user})</a
                >
              {/if}
              {#each detail.children as c (c.uuid)}
                <a href={`/s/${c.uuid}`} onclick={router.link}>↘ nested: {c.user} {fmtTs(c.started_at, prefs.utc).slice(11, 19)}</a>
              {/each}
            </div>
          {/if}
        </div>
        <div class="actions">
          {#if s.state === 'live' && router.path !== liveHref(uuid)}
            <a class="btn" href={liveHref(uuid)} onclick={router.link} data-testid="watch-live">Watch live</a>
          {/if}
          <button type="button" onclick={copyLink} title="Copy a link to the current command">Copy link</button>
          <ExportMenu bind:this={exportMenu} {uuid} command={currentCmd ?? null} {selection} onnotice={flash} />
          <button type="button" onclick={forgetCurrent} disabled={!currentCmd} title="Remove the current command from search and playback"
            >Forget…</button
          >
          <button
            type="button"
            aria-pressed={prefs.keystrokeOverlay}
            onclick={() => prefs.setKeystrokeOverlay(!prefs.keystrokeOverlay)}
            title="Show keystrokes over the terminal">Keys overlay</button
          >
          <FitToggle effective={fitEffective} />
          {#if onclose}<button type="button" onclick={onclose} aria-label="Close player">✕</button>{/if}
        </div>
      </header>

      {#key `${uuid}:${reload}`}
        <Player
          bind:this={player}
          {uuid}
          {seek}
          theme={playerTheme(prefs.resolved)}
          keystrokeOverlay={prefs.keystrokeOverlay}
          fit={prefs.fit}
          bind:effectiveFit={fitEffective}
          bind:currentTime
          bind:duration
          bind:playing
          oninput={onKey}
        />
      {/key}

      <Rail
        duration={total}
        {commands}
        bands={marks.bands}
        nested={marks.nested}
        hits={railHits}
        {currentTime}
        onseek={seekTo}
        bind:selection
        annotations={annotationSpans}
      />
      <CommandStrip {commands} {current} {focusSeq} onseek={seekTo} />

      <div class="find" data-testid="session-find">
        <div class="findbar" role="search">
          <input
            bind:this={findInput}
            bind:value={findText}
            type="search"
            placeholder="Find in this recording"
            aria-label="Find in this recording"
            title="Commands and output of this recording (f); Enter / Shift+Enter: next / previous"
            spellcheck="false"
            autocomplete="off"
            onkeydown={findKey}
            data-testid="find-input"
          />
          {#if findQuery}
            <span
              class="muted count"
              aria-live="polite"
              title={found.truncated ? 'Terms under 3 characters scan for half a second, and at most 10 000 chunks are read: type more to narrow it down' : undefined}
              data-testid="find-count"
            >
              {#if findError}{findError}{:else if findBusy}searching…{:else if found.hits.length}{findAt >= 0
                  ? `${findAt + 1} of ${found.hits.length}`
                  : `${found.hits.length} match${found.hits.length === 1 ? '' : 'es'}`}{found.truncated ? ' (incomplete)' : ''}{:else if found.truncated}no matches yet (incomplete){:else}no
                matches{/if}
            </span>
            <button type="button" onclick={() => stepFind(-1)} disabled={!found.hits.length} aria-label="Previous match" title="Previous match (Shift+Enter, N)"
              >↑</button
            >
            <button type="button" onclick={() => stepFind(1)} disabled={!found.hits.length} aria-label="Next match" title="Next match (Enter, n)"
              >↓</button
            >
            <button type="button" aria-pressed={findList} onclick={() => (findList = !findList)} disabled={!found.hits.length}>List</button>
          {/if}
        </div>
        {#if findQuery && findList && found.hits.length}
          <ol class="matches" aria-label="Matches in this recording" data-testid="find-matches">
            {#each found.hits.slice(0, FIND_LIST_MAX) as h, i (h.id)}
              <li>
                <button type="button" class:current={i === findAt} aria-current={i === findAt ? 'true' : undefined} onclick={() => jumpToMatch(i)}>
                  <span class="at mono">{fmtClock(h.t)}</span>
                  <span class="what">{h.kind === 'command' ? '$' : ''}</span>
                  <Snippet parts={h.snippet} />
                  {#if h.kind === 'output' && h.typed}<span class="muted owner" title={h.typed}>{oneLine(h.typed)}</span>{/if}
                </button>
              </li>
            {/each}
            {#if found.hits.length > FIND_LIST_MAX}
              <li class="muted more">{found.hits.length - FIND_LIST_MAX} more: step with <kbd>n</kbd>/<kbd>N</kbd></li>
            {/if}
          </ol>
        {/if}
      </div>

      <div class="foot" data-testid="session-foot">
        {#if currentCmd}
          <div class="cmdinfo" data-testid="current-command">
            <code>$ {oneLine(currentCmd.typed)}</code>
            <span class={`exit ${currentCmd.exit === null ? 'unknown' : currentCmd.exit === 0 ? 'ok' : 'fail'}`}>{currentCmd.exit ?? '?'}</span>
            {#if currentCmd.cwd}<span class="muted mono">{currentCmd.cwd}</span>{/if}
            {#if currentCmd.approx}<span class="badge approx">approx</span>{/if}
          </div>
        {/if}
        {#if hitTimes.length && !findQuery}
          <span class="muted" data-testid="hit-count"
            >{hitTimes.length} hit{hitTimes.length === 1 ? '' : 's'} here{hitsTruncated ? ' (more hits than shown)' : ''} ·
            <kbd>n</kbd>/<kbd>N</kbd></span
          >
        {/if}
        {#if keys.length}
          <div class="keys" aria-label="Recent keystrokes" data-testid="keystrokes">
            {#each keys as k, i (i)}<kbd>{k}</kbd>{/each}
          </div>
        {/if}
        {#if notice}<p class="notice" role="status">{notice}</p>{/if}
      </div>
    </div>
    <AnnotationsPanel
      bind:this={annotations}
      bind:spans={annotationSpans}
      session={uuid}
      {commands}
      current={currentCmd ?? null}
      {currentTime}
      {selection}
      onseek={seekTo}
    />
  {/if}
</section>

<style>
  .session {
    display: grid;
    /* One column as wide as the panel: the player scales to it instead of widening it. */
    grid-template-columns: minmax(0, 1fr);
    gap: 0.5rem;
    align-content: start;
    min-width: 0;
    padding: var(--pad);
    --pad: 0.6rem;
  }
  .stage {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    /* header, player, rail, command strip, find, current command */
    grid-template-rows: auto minmax(var(--player-min), 1fr) auto auto auto auto;
    gap: 0.5rem;
    /* The height of the scrolling pane around the view (its container), or of the window
       where there is none. When the rest needs more (a phone), the stage grows and the pane
       scrolls. */
    min-height: calc(100cqh - 2 * var(--pad));
    --player-min: 12rem;
  }
  .head {
    /* Above the player's overlays, so the export menu stays clickable. */
    position: relative;
    z-index: 20;
    display: flex;
    flex-wrap: wrap;
    gap: 0.4rem 1rem;
    justify-content: space-between;
  }
  h2 {
    display: flex;
    gap: 0.4rem;
    align-items: center;
    margin: 0;
    font-size: 1.05rem;
  }
  .meta {
    display: flex;
    flex-wrap: wrap;
    gap: 0.1rem 0.8rem;
    font-size: 0.88em;
  }
  .links {
    display: flex;
    flex-wrap: wrap;
    gap: 0.2rem 0.8rem;
    font-size: 0.88em;
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 0.3rem;
    align-items: flex-start;
  }
  .foot {
    display: flex;
    flex-wrap: wrap;
    gap: 0.4rem 1rem;
    align-items: center;
    /* One line even when empty, so the first keystroke does not shrink the player. */
    min-height: 1.75rem;
    font-size: 0.9em;
  }
  .cmdinfo {
    display: flex;
    gap: 0.5rem;
    align-items: center;
    min-width: 0;
  }
  .cmdinfo code {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .keys {
    display: flex;
    gap: 0.15rem;
    overflow: hidden;
    max-width: 100%;
  }
  .notice {
    margin: 0;
    color: var(--fg-muted);
  }
  .find {
    display: grid;
    gap: 0.3rem;
    min-width: 0;
    font-size: 0.9em;
  }
  .findbar {
    display: flex;
    flex-wrap: wrap;
    gap: 0.3rem 0.5rem;
    align-items: center;
  }
  .findbar input {
    flex: 0 1 22rem;
    min-width: 10rem;
  }
  .matches {
    margin: 0;
    padding: 0;
    list-style: none;
    /* A few rows; the player keeps the rest of the height. */
    max-height: 9.5rem;
    overflow: auto;
    border: 1px solid var(--border);
    border-radius: 4px;
  }
  .matches button {
    display: flex;
    gap: 0.6rem;
    align-items: baseline;
    width: 100%;
    min-width: 0;
    padding: 0.15rem 0.5rem;
    border: 0;
    border-radius: 0;
    background: none;
    text-align: left;
    overflow: hidden;
  }
  .matches button:hover,
  .matches button.current {
    background: var(--bg-sunk);
  }
  .matches button.current {
    box-shadow: inset 3px 0 0 var(--accent);
  }
  .at {
    flex: none;
    min-width: 3.5em;
    text-align: right;
    color: var(--fg-muted);
  }
  .what {
    flex: none;
    width: 0.8em;
    color: var(--fg-muted);
  }
  .owner {
    margin-left: auto;
    padding-left: 1rem;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 40%;
    flex: 0 1 auto;
  }
  .more {
    padding: 0.15rem 0.5rem;
  }
</style>
