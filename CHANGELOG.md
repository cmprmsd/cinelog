# Changelog

What changed in each release of cinelog. The GitHub release of a version shows its section, followed by the list of commits.

## 1.3.2 — 2026-12-29

Cleaner keystrokes from block terminals, and links that open the live view.

### Block terminals (ZischT, Warp)

- **The keystrokes of a session in ZischT are the command lines.** ZischT has its own line editor and sends each command to the shell as a paste, wrapped in control bytes of its own, and asks the shell for its input buffer in between. All of that was recorded as typed input, so the keys overlay showed tiles like `␐␛[200~ls␛[201~` and `Esci` for every command, most visibly for the commands its agent runs. The recorder now writes one input event per command, holding the command line, and none of the terminal's own traffic. Keys typed into a running program (an editor, a pager) are recorded as before. See [PROTOCOL.md §9.2](https://github.com/cmprmsd/cinelog/blob/main/docs/PROTOCOL.md).
- **The terminal's setup script no longer shows at the start of a recording.** The recorder holds the first moments of a recording back until it knows whether a block terminal is setting the shell up, and drops what the terminal typed for that. A resize of the window in those moments released them early, and the script (`unsetopt ZLE; WARP_SESSION_ID=…`) was recorded as input and output. A resize now waits in line.

### Web UI

- **A link to a running session opens its live view.** The address the MOTD and `cinelog link` print is the session's permanent one (`/s/<uuid>`). Opened from outside while the session is still being recorded, it now shows the live view, which has "Open recording"; a link to a command or a position (`?cmd=`, `?t=`) opens the recording as before, and so does every link inside the UI.
- **A pasted line shows as its text in the keys overlay**, also in recordings made before this release, instead of the paste markers around it.

## 1.3.1 — 2026-12-28

Works inside ZischT, and records the commands typed on remote hosts there.

There is no release 1.3.0: its tag exists, but the release build did not link the aarch64 binary with the build tools pinned then, and nothing was published. 1.3.1 is the same source with the release workflow fixed.

### Block terminals (ZischT, Warp)

- **cinelog and ZischT work together.** ZischT bootstraps every shell it shows blocks for, and the plugin's `exec` into the recorder cut that bootstrap off: the tab never became usable. ZischT now starts `cinelog rec` itself as the process of a zsh tab (`session.record_with_cinelog`, on by default), and the plugin never execs in the middle of a terminal's bootstrap. In a terminal of that family that does not start the recorder, the shell works and is not recorded, with one warning.
- **The terminal's traffic stays out of the recording.** The bootstrap script the terminal types, its shell hooks and the output of its helper commands are not written to the cast, and the helper commands are not commands.
- **Commands on remote hosts, with nothing installed there.** After `ssh host` in ZischT, each command typed on the remote host is recorded as its own entry (command line, output, exit status, working directory, remote user and host), nested under the local `ssh host`. `cinelog search --host <remote>` finds them; results show the remote host. Lines that start with a space stay hidden there too.
- **Begin/End lines in every block.** With `shell.banners` (the default), each block starts and ends with the right-aligned `Begin [time]` / `End   [time]` line, also for the commands on remote hosts: there the recorder writes the two lines, to the terminal and into the recording. Apart from these lines the terminal receives the shell's output unchanged.
- **The MOTD is the first block of a tab**, and `cs` prints it again.
- These commands come from the terminal's shell hooks, which are not authenticated: they are marked `src: "term"`, and `record.terminal_hooks = false` turns reading them off. See [PROTOCOL.md §9](https://github.com/cmprmsd/cinelog/blob/main/docs/PROTOCOL.md).

### Web UI

- **The host filter offers the known hosts.** The field completes from the hosts of the index: those sessions were recorded on and those reached through a login in a block terminal (marked "remote login"). Any other name can still be typed.
- A command that ran on a remote host names it in the command strip's tooltip.
- Web API, additive: `GET /api/hosts` (`HostList`) and `Command.host`.

### Protocol, index

- Protocol 1, additive: wire kind `term` (a shell a block terminal bootstrapped announces its session id) and cast marker `term-shell`. Older recorders ignore `term`; older readers keep `term-shell` raw.
- `index.db` moves to schema version 5 with the table `command_hosts` (the host of a command that ran elsewhere than its session). It is migrated on the first start; a binary older than this one then opens the database read-only.

### Upgrade

`zimfw update` fetches and verifies the new binary. With a team install, also run `sudo ~/.zim/modules/cinelog/bin/cinelog install --team --upgrade` to update the root-owned copy and restart the team server; update every binary that shares a database. Recording inside ZischT needs ZischT 0.8.0 or newer, which starts the recorder itself. Shells that are open during the update keep their old recorder until they are closed.

## 1.2.1 — 2026-12-01

Find in a recording, and output hits that land on the line that matched.

### Web UI

- **Find in a recording.** The player has a find field (`f`). It lists every command line and every output line of this recording that contains the text, with its time and the command it belongs to, and marks them on the timeline rail. A click, Enter / Shift+Enter or `n` / `N` jumps from one to the next. It is independent of the search that opened the recording and also works in hidden (legacy `TERM=dumb`) sessions. Inside one long interactive command such as `ssh`, where everything is that command's output, find "Successfully added" and step through each place it happened.
- **Output hits seek to the line that matched.** A hit in output used to seek to the start of its chunk: up to 128 lines earlier, in a slow `ssh` session minutes earlier. It now seeks to the moment the matching line was on screen in full; for a progress line redrawn with `\r`, that is when it was finished. This applies to the search list, `n` / `N` and `cinelog search`.

### Index and API

- `index.db` moves to schema version 4, with one time per output line (`outputs.line_dt`, usually one byte per line). It is migrated on the first start.
- **Output indexed before the upgrade keeps seeking to its chunk** until you run `cinelog index --rebuild` (annotations are kept). Everything recorded from now on gets line times on its own.
- A 1.2.0 binary that finds the migrated database opens it read-only and does not index, so update every binary that shares a database, the team binary included.
- Web API: `GET /api/search?lines=true` returns one hit per matching output line (`id` `o:<chunk>:<line>`), at most about 2000 per page, and a page always ends after a whole chunk. `SearchHit.t` of an output hit is now the time of the matched line. A search limited to one `session` with a term under 3 characters reads only that session instead of scanning newest first across all of them. See [docs/API.md](https://github.com/cmprmsd/cinelog/blob/main/docs/API.md).
- Forgetting a time range also drops the line times of the chunks it blanks.

### Upgrade

`zimfw update` fetches and verifies the new binary. With a team install, also run `sudo ~/.zim/modules/cinelog/bin/cinelog install --team --upgrade` to update the root-owned copy and restart the team server. Then, for precise jumps into older recordings, `cinelog index --rebuild` once.

## 1.2.0 — 2026-12-01

Search for the person behind a root shell and within one command, HTTPS-only access on the uplink address, and a resizable, clearer player and timeline.

### Search

- **Team root shells match their member.** In a team install every command of a root shell is stored as `root`, so `user=alice` found nothing that alice did after `sudo -i`. The user filter now also matches the session's person (`sudo_user`, else the claimed user, else the user), the same way the timeline groups people.
- **Filter by command.** A new `command` filter (the web filter bar, `cinelog search --command`, `command=` in the API) keeps only commands whose typed or expanded text contains the value, and their output. Together with an output search it searches what one long-running command such as `ssh` printed.
- **Hits name their tmux window and pane:** `tmux work › 1 build · 0`, spelled out on hover, instead of `work %1`.

### Web UI

- **Plain HTTP is redirected.** A client that speaks HTTP to the TLS port gets a 307 to the same path over https: the request's host and port when the Host check allows them, so port forwards keep working, else the server's URL host. Nothing else is served over plain HTTP.
- **URLs show the uplink address.** Without `server.hostnames`, printed URLs (install, the team login line, `server.json`) use the source address of the default route when a listener serves it and the certificate names it, else the host name.
- **Resizable split** between the result list and the player: drag it, or use the arrow keys and Home/End; Enter or a double click resets it. The width is remembered. Narrow screens still stack the two.
- **Live filter in the timeline.** A filter box narrows the loaded timeline as you type to the commands whose first line contains the text and the rows holding them. It is kept in the URL (`filter=`). Very busy windows (over 20 000 commands, shown aggregated) cannot be filtered: zoom in.
- **Clearer pane rows in the timeline:** a divider where a tmux session's next window starts, the pane id where a label repeats (a closed pane's place was reused), a caption for the label format and spelled-out tooltips.
- Fixed: the sidebar's session tree could run under the status footer.

### Privacy

- **Forgetting also drops the tmux window name.** tmux names a window after the command in it, and the session keeps the latest name, so a forgotten command could stay visible in the session list, tree, timeline and search hits. A session with a forgotten command or range now keeps no window name.

### Dependencies

- cookie 0.18.3 (RUSTSEC-2026-0594: private cookie nonces could repeat in processes that fork).

### Upgrade

`zimfw update` fetches and verifies the new binary. With a team install, also run `sudo ~/.zim/modules/cinelog/bin/cinelog install --team --upgrade`.

## 1.1.0 — 2026-11-14

tmux sessions, nested shells and terminal activity in the timeline and the sidebar.

### Timeline

- **Panes are grouped by tmux session.** Each tmux session is a group with a header that folds it; shells outside tmux form their own group. Panes are ordered by window and pane index and named `<window> <window name> · <pane index>` (`0 deploy · 1`) instead of `ops:0.%1`.
- **Nested shells get their own row.** A `sudo -i` inside a pane is drawn in an indented row below it (`↳ root (sudo)`) instead of being merged into the pane's row. The row is tinted, and shaded stronger from the start to the end of each nested session.
- **A shell that attached to tmux points to its panes.** While a shell runs `tmux attach`, its own recording pauses and the panes are recorded. That pause is now drawn quieter, names the tmux session, and a click unfolds and highlights its panes.
- **Activity strip.** A thin strip under every row shows keystrokes and output per minute, also where no command boundaries exist: inside `ssh`, an editor or a nested shell. Strong blue is the terminal the person was typing in, light blue is typing in another of their terminals at the same time, grey is output without keystrokes. Only counts are indexed, no content. Suppressed input (password prompts, `record.input = false`) is not counted, and the strip is left out in the aggregated view of very busy windows.

### Sidebar

- tmux servers show a live dot or "since <date>" instead of their process id.
- A tmux session shows how many recordings it holds, starts open while it is live, and lists the shells that attached to it. A shell links to the tmux sessions it attached to.
- Windows show index and name; a window with one pane has no separate pane line.
- Nested sessions carry a `sudo` badge.

### Recorder

- **Attach link.** After pausing for a tmux client, the recorder asks that client's own tmux server which session it attached to and notes it in the cast. It only asks for a client running as the same user, so `sudo tmux attach` stays unlinked. A later `switch-client` is not followed.
- **Fixed: pane names missing outside a UTF-8 locale.** With `LANG` unset, `C` or `POSIX`, tmux replaced the separators in the recorder's query, so a pane was recorded without its session, window and pane names and showed up as `$1` / `%3`. Sessions recorded that way keep their ids; new ones are named.

Both apply to shells started after the upgrade; running recorders keep the old binary until their shell exits.

### Index and API

- `index.db` moves to schema version 3 (pane index, activity counts). It is migrated on the first start; pane indexes of existing sessions are filled in from what is already indexed.
- **Activity for existing recordings needs a rebuild:** run `cinelog index --rebuild` once (annotations are kept). Without it, only sessions recorded from now on have an activity strip. Casts of the old plugin never get one.
- A 1.0.x binary that finds the migrated database opens it read-only and does not index, so update every binary that shares a database.
- Web API: new fields only (`TimelineRow.group`, `parent`, `depth`, `activity`; `TimelineMark.tmux`; `TmuxLocation.pane_index`; more detail in `/api/tree`). One behaviour change: nested sessions are no longer listed in their parent's timeline row, they have a row of their own. See [docs/API.md](https://github.com/cmprmsd/cinelog/blob/main/docs/API.md).

### Upgrade

`zimfw update` fetches and verifies the new binary. With a team install, also run `sudo ~/.zim/modules/cinelog/bin/cinelog install --team --upgrade` to update the root-owned copy and restart the team server.

## 1.0.1 — 2026-11-09

Polish and first-install fixes for 1.0.

### Web UI

- **The player fits the window.** The terminal, timeline and command strip stay on screen together. "Screen" fits the whole terminal; if that would make the text smaller than 10 px it fills the width and scrolls inside its own box. Switch with the header toggle or `w`; the choice is remembered.
- **Resized recordings play back correctly.** The player follows the recording's resize events instead of holding its starting size.
- **`A` opens the Annotations tab.**
- **Root sessions link to the team server.** A `sudo -i` inside your shell is recorded by the team server, and its links on the session page, timeline and live view now open it there (port 10000) instead of on your personal server.

### Install and shell

- **First run tells you what to do.** Until `cinelog install` has run, the MOTD says so. `install` now ends with the URL to open and the token to sign in with.
- **Login tokens stay out of recordings.** `cinelog install`, `install --team` and `token new` pause the recording around the printed token and leave a visible pause marker. Tokens printed by 1.0.0 are still in those casts: rotate them with `cinelog token new` (team: `sudo cinelog token revoke <name>` and `sudo cinelog token new <name>`).
- **Root shells point at the right fix.** A root shell that sources a user's zim module now says to run `sudo <module>/bin/cinelog install --team --system-zshrc` instead of `cinelog-fetch`, which refuses as root.
- After changing the module line in `~/.zimrc` (full URL to `cmprmsd/cinelog`), run `zimfw reinstall` once.

### Search and index

- `cinelog search --json` always includes `tags`, and `--print` shows `[a,b]` after a tagged command.
- Implausible terminal sizes (zero, or beyond 1000×500, such as bogus resizes in casts of the old plugin) are ignored instead of shrinking the player. Run `cinelog index --rebuild` once to refresh playback snapshots of large recordings; annotations are kept.

### Upgrade

`zimfw update` fetches and verifies the new binary. With a team install, also run `sudo ~/.zim/modules/cinelog/bin/cinelog install --team --upgrade` to update the root-owned copy and restart the team server.

## 1.0.0 — 2026-11-09

cinelog 1.0 is a rewrite of the old asciinema + Python plugin as one static Rust binary and a thin [zim](https://github.com/zimfw/zimfw) module. It records every interactive zsh session exactly once, indexes commands and their output, and serves search, replay, a timeline and a live view over HTTPS.

### Highlights

- **One recording per shell.** Every tmux, screen or zellij pane, ssh login and terminal tab gets its own cast, decided from the PTY rather than inherited variables. The old plugin's cross-writes between tmux panes and its broken timestamps are gone.
- **Exact commands.** In-band markers carry the typed command, its expansion, the working directory and the exit status, with a per-recording nonce so a command can only land in its own shell's cast.
- **Fast search** over commands and rendered output (SQLite FTS5 trigram), in the terminal with fzf (`cinelog search`) or in the browser.
- **Web UI** with dark mode: search with a split player and chapters per command, a timeline across panes and users, a read-only live view, annotations and tags with an overview page, and `.cast`/`.txt`/`.html` export. TLS on your LAN, a one-time token and an HttpOnly cookie.
- **Team recording** for root shells (`sudo -i`, `sudo -s`, `su`, root logins) through a root-owned install with its own hardened server and per-member tokens.
- **Old recordings stay readable:** casts from the old plugin are imported read-only, with command boundaries reconstructed from its banners.

### Install

Add the module with its download hook to `~/.zimrc` and run `zimfw install`:

```zsh
zmodule cmprmsd/cinelog --on-pull 'zsh shell/fetch.zsh'
```

Then run `~/.zim/modules/cinelog/bin/cinelog install` once: it writes the config, starts the personal server and prints your web login token. See the [README](https://github.com/cmprmsd/cinelog#install) for the details and for team (root) recording.

Coming from the old plugin? Follow [docs/MIGRATING.md](https://github.com/cmprmsd/cinelog/blob/main/docs/MIGRATING.md). Nothing is deleted, and old casts are only read.

### Binaries

Static musl builds for `x86_64` and `aarch64` Linux. `fetch.zsh` checks them against `shell/checksums/v1.0.0.sha256` on `main`, which the release workflow commits after the tag. `SHA256SUMS` below is the same list, for manual checks:

```sh
sha256sum -c --ignore-missing SHA256SUMS
```
