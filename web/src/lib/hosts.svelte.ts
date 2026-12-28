// The host names of the index (`GET /api/hosts`), offered by the host filter of the search:
// the hosts sessions were recorded on, and those a block terminal reported commands from.
// Loaded on first use; a fresh `hello` and a forget reload them, and so does every new
// opening of the filters (a host appears with the first session or command from it).

import { api } from './api/client';
import { bus } from './api/events.svelte';
import type { Host } from './api/types';

class KnownHosts {
  list = $state<Host[]>([]);
  private loading: Promise<void> | null = null;
  private subscribed = false;

  /** Loads the list unless it is loaded or loading; `force` reloads. */
  load(force = false): Promise<void> {
    if (!this.subscribed) {
      this.subscribed = true;
      bus.subscribe((e) => {
        if (e.type === 'hello' || e.type === 'forgotten') void this.load(true);
      });
    }
    if (this.loading && !force) return this.loading;
    const p = api.hosts().then(
      (r) => {
        if (this.loading === p) this.list = r.hosts;
      },
      () => {
        // Suggestions only: the field still takes any name. The next load retries.
        if (this.loading === p) this.loading = null;
      },
    );
    this.loading = p;
    return p;
  }
}

export const knownHosts = new KnownHosts();
