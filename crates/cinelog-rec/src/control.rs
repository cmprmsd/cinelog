//! Recording decisions shared by the output and main threads (plan §4.4, §5.3, §5.5, §5.7).
//!
//! [`Control`] sits behind one mutex. Every event that reaches the writer is sent while
//! holding it, so `o`/`i` events, markers and pause boundaries are queued in exactly the
//! order the recorder decided them, with monotonic timestamps.

use std::ops::Range;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cinelog_core::clock::Clock;
use cinelog_detect::{Foreground, NestedClaim};
use cinelog_proto::{
    CastMarker, ClockSync, CmdRecord, DoneRecord, MuxTarget, NestedMode, ScannedMarker, TermHook, TermHookScanner,
    TermPiece, TmuxContext, WireMessage,
};

use crate::events::{EventTx, Msg, Payload};
use crate::input::{self, InputContext, InputRules, PromptGate, TermFlags};
use crate::pause::PauseMachine;
use crate::reg::RegistryHandle;
use crate::screen::{AltScreen, PromptTail};
use crate::seq::SeqAssigner;
use crate::term::{CmdKey, TermEvent, TermSessions};
use crate::writer::WriterShared;

/// Synthetic output that returns a player to the primary screen (§5.3).
pub(crate) const ALT_FIXUP: &[u8] = b"\x1b[?1049l\x1b[0m";
/// After a `cmd`/`done` marker the foreground is polled quickly for this long.
pub(crate) const FAST_POLL_WINDOW_US: u64 = 500_000;

/// How long the first output and input of a recording wait for the terminal's `InitShell`
/// hook (PROTOCOL §9.2), and how much of it.
pub(crate) const PREAMBLE_US: u64 = 3_000_000;
const PREAMBLE_BYTES: usize = 64 * 1024;
/// A sequence that may be a terminal hook is recorded as text once it is this old.
const HOOK_IDLE_US: u64 = 1_000_000;
/// Open commands remembered as owners of terminal shells.
const MAX_OPEN_CMDS: usize = 256;
/// The start of a possible hook is kept from the terminal while it is at most this long
/// (a `CommandFinished` hook is a few hundred bytes).
const HOST_HOLD_MAX: usize = 64 * 1024;

/// What the output thread writes to the terminal once a block terminal runs shells in
/// this recording (PROTOCOL §9.6). Offsets count the bytes passed to
/// [`Control::on_output`] since the recording began.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct HostPlan {
    /// Text to write before the output byte at this offset, in stream order.
    pub inserts: Vec<(u64, Vec<u8>)>,
    /// Output before this offset is written now. What follows may be the start of a hook:
    /// a banner that ends a command goes in front of the hook, so it waits.
    pub upto: u64,
}

/// The start of a recording, held until it is clear whether a block terminal is about to
/// bootstrap the shell: what it types to ask for the bootstrap, and the echo, is dropped.
#[derive(Debug)]
struct Preamble {
    held: Vec<(u64, Held)>,
    bytes: usize,
    deadline: u64,
}

#[derive(Debug)]
enum Held {
    /// `o`/`i` data: dropped when the terminal bootstraps the shell.
    Data(Payload),
    /// A resize or a marker that does not come from the shell: says nothing about a
    /// bootstrap, keeps its place, and is written either way.
    Kept(Payload),
}

/// Process-tree access needed while handling markers.
pub(crate) trait Probe: Send + Sync {
    /// §5.3: a `nested-start` claim is a recorder in the current foreground job.
    fn corroborate(&self, claim: NestedClaim) -> bool;
    /// Current foreground classification, `None` if it cannot be read.
    fn foreground(&self) -> Option<Foreground>;
}

/// Wakes the main thread so it switches to fast foreground polling.
#[derive(Debug, Default)]
pub(crate) struct FastPoll {
    until: AtomicU64,
    wake: Option<OwnedFd>,
}

impl FastPoll {
    pub(crate) fn new(wake: Option<OwnedFd>) -> Self {
        Self {
            until: AtomicU64::new(0),
            wake,
        }
    }

    pub(crate) fn until(&self) -> u64 {
        self.until.load(Ordering::Acquire)
    }

    fn trigger(&self, until: u64) {
        self.until.fetch_max(until, Ordering::AcqRel);
        if let Some(fd) = &self.wake {
            // Non-blocking pipe: a full pipe already guarantees a wake-up.
            // SAFETY: valid fd owned by self, one-byte buffer.
            unsafe { libc::write(fd.as_raw_fd(), b"w".as_ptr().cast(), 1) };
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ControlConfig {
    pub nested: NestedMode,
    pub input: InputRules,
    /// chdir to the cwd of validated `cmd`/`done` markers (§5.7).
    pub mirror_cwd: bool,
    /// Read the shell hooks of block terminals (`record.terminal_hooks`, PROTOCOL §9).
    pub term_hooks: bool,
    /// Print the `Begin`/`End` lines of the commands taken from those hooks
    /// (`shell.banners`, PROTOCOL §9.6).
    pub term_banners: bool,
    /// Width of the terminal at the start.
    pub cols: u16,
}

pub(crate) struct Control {
    tx: EventTx,
    clock: Arc<dyn Clock>,
    cfg: ControlConfig,
    probe: Arc<dyn Probe>,
    writer: Arc<WriterShared>,
    registry: Option<Arc<RegistryHandle>>,
    fast: Arc<FastPoll>,
    pause: PauseMachine,
    seq: SeqAssigner,
    alt: AltScreen,
    /// Alternate-screen state of the *recorded* stream.
    alt_recorded: bool,
    prompt: PromptTail,
    gate: PromptGate,
    last_cwd: Option<String>,
    last_ctx: Option<TmuxContext>,
    /// Bumped whenever a marker changes the pause state or re-reads the foreground; the
    /// main thread's readings taken before that are stale and dropped.
    fg_gen: u64,
    bad_markers: u64,
    scanner_bad: u64,
    hooks: TermHookScanner,
    /// Scratch buffer of [`Self::output_segment`].
    pieces: Vec<TermPiece>,
    /// When `hooks` last saw output.
    hooks_fed: u64,
    term: TermSessions,
    /// `(sh, n)` of the commands whose `done` is still to come, innermost last.
    open_cmds: Vec<CmdKey>,
    preamble: Option<Preamble>,
    /// A block terminal bootstrapped a shell in this recording.
    term_seen: bool,
    /// Banners the output thread has not written yet.
    inserts: Vec<(u64, Vec<u8>)>,
    cols: u16,
}

impl Control {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        tx: EventTx,
        clock: Arc<dyn Clock>,
        cfg: ControlConfig,
        probe: Arc<dyn Probe>,
        writer: Arc<WriterShared>,
        registry: Option<Arc<RegistryHandle>>,
        fast: Arc<FastPoll>,
    ) -> Self {
        let preamble = cfg.term_hooks.then(|| Preamble {
            held: Vec::new(),
            bytes: 0,
            deadline: clock.boottime_us() + PREAMBLE_US,
        });
        Self {
            tx,
            clock,
            cfg,
            probe,
            writer,
            registry,
            fast,
            pause: PauseMachine::default(),
            seq: SeqAssigner::default(),
            alt: AltScreen::default(),
            alt_recorded: false,
            prompt: PromptTail::default(),
            gate: PromptGate::default(),
            last_cwd: None,
            last_ctx: None,
            fg_gen: 0,
            bad_markers: 0,
            scanner_bad: 0,
            hooks: TermHookScanner::new(),
            pieces: Vec::new(),
            hooks_fed: 0,
            term: TermSessions::default(),
            open_cmds: Vec::new(),
            preamble,
            term_seen: false,
            inserts: Vec::new(),
            cols: cfg.cols,
        }
    }

    fn now(&self) -> u64 {
        self.clock.boottime_us()
    }

    #[cfg(test)]
    pub(crate) fn is_paused(&self) -> bool {
        self.pause.is_paused()
    }

    fn degraded(&self) -> bool {
        self.writer.degraded.load(Ordering::Acquire)
    }

    fn alt_open(&self) -> bool {
        self.alt_recorded && !self.alt.active()
    }

    /// One chunk of terminal output after marker scanning. `markers[i].at` indexes `out`.
    /// `None`: the terminal gets `out` as it is.
    pub(crate) fn on_output(&mut self, out: &[u8], markers: &[ScannedMarker]) -> Option<HostPlan> {
        let t = self.now();
        let mut pos = 0;
        for m in markers {
            let at = m.at.clamp(pos, out.len());
            self.output_segment(t, &out[pos..at]);
            pos = at;
            self.on_marker(t, m);
        }
        self.output_segment(t, &out[pos..]);
        self.prompt.push(out);
        if self.cfg.input.prompt_heuristic && self.prompt.looks_like_secret_prompt() {
            self.gate.arm();
        }
        self.host_plan()
    }

    /// What the terminal is due now; also asked while the output is quiet, when a held
    /// start of a hook turned out to be none.
    pub(crate) fn host_plan(&mut self) -> Option<HostPlan> {
        if !(self.cfg.term_banners && self.term_seen) {
            return None;
        }
        let held = self.hooks.held_len();
        let fed = self.hooks.fed();
        Some(HostPlan {
            inserts: std::mem::take(&mut self.inserts),
            upto: if held > HOST_HOLD_MAX { fed } else { fed - held as u64 },
        })
    }

    /// A right-aligned `Begin [time]` or `End   [time]` line, as the plugin prints it for
    /// the commands of its shell: into the recording here, and to the terminal in front of
    /// the output byte at offset `at`.
    fn term_banner(&mut self, t: u64, label: &str, at: u64) {
        if !self.cfg.term_banners {
            return;
        }
        let now = jiff::Timestamp::from_microsecond(self.clock.realtime_us())
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
            .to_zoned(jiff::tz::TimeZone::system());
        let text = format!("{label} [{}]", now.strftime("%Y-%m-%d %H:%M:%S"));
        let width = if self.cols > 0 { usize::from(self.cols) } else { 80 };
        let line = format!("{text:>width$}\r\n").into_bytes();
        self.inserts.push((at, line.clone()));
        self.output_text(t, line);
    }

    fn output_segment(&mut self, t: u64, seg: &[u8]) {
        if seg.is_empty() {
            return;
        }
        self.alt.feed(seg);
        if !self.cfg.term_hooks {
            self.output_text(t, seg.to_vec());
            return;
        }
        // Hooks are read while paused too: the shells they describe outlive a pause.
        let mut pieces = std::mem::take(&mut self.pieces);
        self.hooks.feed(seg, &mut pieces);
        self.hooks_fed = t;
        self.term_pieces(t, &mut pieces);
        self.pieces = pieces;
    }

    fn term_pieces(&mut self, t: u64, pieces: &mut Vec<TermPiece>) {
        for piece in pieces.drain(..) {
            match piece {
                TermPiece::Text(text) => self.output_text(t, text),
                TermPiece::Hook(hook, at) => self.on_term_hook(t, hook, at),
            }
        }
    }

    /// Output that is not part of a terminal hook.
    fn output_text(&mut self, t: u64, text: Vec<u8>) {
        if self.pause.is_paused() {
            return;
        }
        self.alt_recorded = self.alt.active();
        if self.term.pasting(t) {
            self.term.paste_dropped(text.len());
            return;
        }
        if !self.degraded() {
            self.data(t, Payload::Output(text));
        }
    }

    /// Queues `o`/`i` data, or holds it while the preamble is undecided.
    fn data(&mut self, t: u64, payload: Payload) {
        let Some(p) = &mut self.preamble else {
            self.tx.data(t, payload);
            return;
        };
        p.bytes += match &payload {
            Payload::Output(d) | Payload::Input(d) => d.len(),
            _ => 0,
        };
        p.held.push((t, Held::Data(payload)));
        if p.bytes > PREAMBLE_BYTES || t >= p.deadline {
            self.end_preamble();
        }
    }

    /// The held start of the recording is ordinary content: write it.
    fn end_preamble(&mut self) {
        if let Some(p) = self.preamble.take() {
            self.write_held(p.held, true);
        }
    }

    fn write_held(&mut self, held: Vec<(u64, Held)>, data: bool) {
        for (t, h) in held {
            match h {
                Held::Data(payload) if data => {
                    self.tx.data(t, payload);
                }
                Held::Data(_) => {}
                Held::Kept(payload) => self.tx.always(t, payload),
            }
        }
    }

    /// A resize, while the start is held: after the events before it.
    fn always(&mut self, t: u64, payload: Payload) {
        match &mut self.preamble {
            Some(p) => p.held.push((t, Held::Kept(payload))),
            None => self.tx.always(t, payload),
        }
    }

    /// A marker that says nothing about the shell, while the start is held.
    fn neutral_marker(&mut self, t: u64, m: CastMarker) {
        self.always(t, Payload::Marker(Box::new(m)));
    }

    /// `at`: where the hook stood in the output.
    fn on_term_hook(&mut self, t: u64, hook: TermHook, at: Range<u64>) {
        match hook {
            // The terminal asked the fresh shell for its bootstrap: what it typed for
            // that, and the shell's first prompt, is no content.
            TermHook::InitShell { .. } => {
                if let Some(p) = self.preamble.take() {
                    self.write_held(p.held, false);
                }
                self.term_seen = true;
            }
            _ => self.end_preamble(),
        }
        let owner = self.open_cmds.last().copied();
        for ev in self.term.on_hook(t, hook, owner) {
            match ev {
                TermEvent::Shell(shell) => {
                    if self.pause.is_paused() {
                        // Not written: introduce the shell again with its next command.
                        self.term.not_announced(shell.sh);
                    }
                    self.record_marker(t, CastMarker::TermShell(shell));
                }
                TermEvent::Cmd(cmd) => {
                    self.cmd_opened((cmd.sh, cmd.n));
                    if !self.pause.is_paused() {
                        let seq = self.seq.on_cmd(cmd.sh, cmd.n);
                        self.tx.marker(t, CastMarker::Cmd(CmdRecord { seq, cmd }));
                    }
                    // The terminal starts the command's block at the hook.
                    self.term_banner(t, "Begin", at.end);
                }
                TermEvent::Skip(skip) => self.record_marker(t, CastMarker::Skip(skip)),
                TermEvent::Typed(line) => {
                    let rules = &self.cfg.input;
                    let suppressed = !rules.enabled || (rules.paused && self.pause.is_paused());
                    if !suppressed && !self.degraded() {
                        self.data(t, Payload::Input(format!("{line}\r").into_bytes()));
                    }
                }
                TermEvent::Done(done) => {
                    // And ends the block with this hook: the line is the block's last.
                    self.term_banner(t, "End  ", at.start);
                    self.cmd_closed((done.sh, done.n));
                    if !self.pause.is_paused() {
                        let seq = self.seq.on_done(done.sh, done.n);
                        self.tx.marker(t, CastMarker::Done(DoneRecord { seq, done }));
                    }
                }
            }
        }
    }

    fn cmd_opened(&mut self, key: CmdKey) {
        if self.open_cmds.len() == MAX_OPEN_CMDS {
            self.open_cmds.remove(0);
        }
        self.open_cmds.push(key);
    }

    /// `key` ended, and with it every command opened inside it that never reported its
    /// end, and the terminal shells that appeared while they ran.
    fn cmd_closed(&mut self, key: CmdKey) {
        if let Some(i) = self.open_cmds.iter().rposition(|k| *k == key) {
            for k in self.open_cmds.split_off(i) {
                self.term.on_cmd_closed(k);
            }
        }
    }

    /// Called a few times per second by the main thread: ends what only time can end.
    pub(crate) fn on_tick(&mut self) {
        let t = self.now();
        if self.preamble.as_ref().is_some_and(|p| t >= p.deadline) {
            self.end_preamble();
        }
        if self.hooks.held_len() > 0 && t.saturating_sub(self.hooks_fed) >= HOOK_IDLE_US {
            self.flush_hooks(t);
        }
    }

    /// An unfinished hook sequence is output after all.
    fn flush_hooks(&mut self, t: u64) {
        let mut pieces = std::mem::take(&mut self.pieces);
        self.hooks.flush(&mut pieces);
        self.term_pieces(t, &mut pieces);
        self.pieces = pieces;
    }

    fn record_marker(&mut self, t: u64, m: CastMarker) {
        if !self.pause.is_paused() {
            self.end_preamble();
            self.tx.marker(t, m);
        }
    }

    /// Writes the markers of a pause transition and mirrors the state into the registry
    /// (also without markers: the remaining cause may have changed).
    fn emit(&mut self, t: u64, markers: Vec<CastMarker>) {
        if !markers.is_empty() {
            self.end_preamble();
        }
        for m in markers {
            let fixup = matches!(&m, CastMarker::Resume(r) if r.alt_fixup);
            self.tx.marker(t, m);
            if fixup {
                self.tx.data(t, Payload::Output(ALT_FIXUP.to_vec()));
                self.alt_recorded = false;
            }
        }
        if let Some(reg) = &self.registry {
            reg.set_paused(self.pause.pause_reason());
        }
    }

    /// A marker from our own shell proves the shell is in front again: re-check the
    /// foreground at once so the resume lands exactly before it (`done` after `tmux a`).
    fn refresh_foreground(&mut self, t: u64) {
        if self.pause.is_paused()
            && let Some(fg) = self.probe.foreground()
        {
            self.fg_gen += 1;
            let alt = self.alt_open();
            let ms = self.pause.on_foreground(&fg, alt);
            self.emit(t, ms);
        }
    }

    fn mirror_cwd(&mut self, cwd: &str) {
        if !self.cfg.mirror_cwd || !cwd.starts_with('/') || self.last_cwd.as_deref() == Some(cwd) {
            return;
        }
        // Errors are ignored: the directory may be unreadable for us or already gone.
        let _ = std::env::set_current_dir(cwd);
        self.last_cwd = Some(cwd.to_owned());
    }

    fn on_marker(&mut self, t: u64, m: &ScannedMarker) {
        // Undecodable payloads and nonce/kind mismatches (PROTOCOL §4.1 step 4) are bad.
        let Ok(msg) = m.decode() else {
            self.bad_markers += 1;
            return;
        };
        // A marker of our own shell: nobody is going to bootstrap it from scratch now.
        self.end_preamble();
        if matches!(
            msg,
            WireMessage::NestedStart(_)
                | WireMessage::NestedEnd(_)
                | WireMessage::UserPause(_)
                | WireMessage::UserResume(_)
        ) {
            self.fg_gen += 1;
        }
        match msg {
            WireMessage::NestedStart(info) => {
                let claim = NestedClaim {
                    pid: info.pid,
                    starttime: info.starttime,
                };
                if self.probe.corroborate(claim) {
                    let ms = self.pause.on_nested_start(&info, self.cfg.nested);
                    self.emit(t, ms);
                } else {
                    self.bad_markers += 1;
                }
            }
            WireMessage::NestedEnd(info) => {
                let alt = self.alt_open();
                let ms = self.pause.on_nested_end(&info, alt);
                self.emit(t, ms);
            }
            WireMessage::UserPause(req) => {
                let ms = self.pause.on_user_pause(req.reason);
                self.emit(t, ms);
            }
            WireMessage::UserResume(_) => {
                let alt = self.alt_open();
                let ms = self.pause.on_user_resume(alt);
                self.emit(t, ms);
                if self.degraded() {
                    self.tx.control(Msg::ResumeDegraded { t });
                }
            }
            WireMessage::Hello(h) => {
                self.refresh_foreground(t);
                self.record_marker(t, CastMarker::Hello(h));
            }
            WireMessage::Cmd(cmd) => {
                self.mirror_cwd(&cmd.cwd);
                self.fast.trigger(t + FAST_POLL_WINDOW_US);
                self.refresh_foreground(t);
                self.cmd_opened((cmd.sh, cmd.n));
                if !self.pause.is_paused() {
                    let seq = self.seq.on_cmd(cmd.sh, cmd.n);
                    self.tx.marker(t, CastMarker::Cmd(CmdRecord { seq, cmd }));
                }
            }
            WireMessage::Done(done) => {
                self.mirror_cwd(&done.cwd);
                self.fast.trigger(t + FAST_POLL_WINDOW_US);
                self.refresh_foreground(t);
                self.cmd_closed((done.sh, done.n));
                if !self.pause.is_paused() {
                    let seq = self.seq.on_done(done.sh, done.n);
                    self.tx.marker(t, CastMarker::Done(DoneRecord { seq, done }));
                }
            }
            WireMessage::Skip(skip) => {
                self.refresh_foreground(t);
                self.record_marker(t, CastMarker::Skip(skip));
            }
            // The shell marks its commands itself: the terminal's reports of the same
            // commands are not taken (PROTOCOL §9.3).
            WireMessage::Term(a) => self.term.on_native(a.session),
            WireMessage::Unknown { .. } => {}
        }
    }

    /// One chunk of host input, already forwarded to the child.
    pub(crate) fn on_input(&mut self, data: &[u8], flags: TermFlags, relay_in_foreground: bool) {
        if self.cfg.term_hooks {
            self.term.on_typed(data);
        }
        let ctx = InputContext {
            flags,
            paused: self.pause.is_paused(),
            relay_in_foreground,
        };
        let rec = input::recordable(&self.cfg.input, ctx, &mut self.gate, data);
        if !rec.is_empty() && !self.degraded() {
            let t = self.now();
            // The terminal typing its bootstrap script is no keystroke of the user, nor
            // is what it sends to a shell at its prompt.
            if !self.term.pasting(t) && !self.term.at_prompt() {
                self.data(t, Payload::Input(rec.into_owned()));
            }
        }
    }

    /// Generation to pass to [`Self::on_foreground`] with a reading taken after this call.
    pub(crate) fn fg_generation(&self) -> u64 {
        self.fg_gen
    }

    /// A foreground reading of the main thread, taken without the lock. It is dropped
    /// (returns `false`) if a marker changed the pause state or re-read the foreground
    /// since `generation`: applying it would undo a newer decision (a stale tmux reading
    /// right after the resume before `done`).
    pub(crate) fn on_foreground(&mut self, fg: &Foreground, generation: u64) -> bool {
        if generation != self.fg_gen {
            return false;
        }
        let t = self.now();
        let alt = self.alt_open();
        let ms = self.pause.on_foreground(fg, alt);
        self.emit(t, ms);
        true
    }

    /// The tmux session the client `pid` attached to (resolved off-thread after its pause).
    pub(crate) fn on_mux_target(&mut self, pid: u32, target: MuxTarget) {
        if let Some(m) = self.pause.on_mux_target(pid, target) {
            let t = self.now();
            self.end_preamble();
            self.tx.marker(t, m);
        }
    }

    /// Resizes are recorded even while paused.
    pub(crate) fn on_resize(&mut self, cols: u16, rows: u16) {
        self.cols = cols;
        let t = self.now();
        self.always(t, Payload::Resize { cols, rows });
    }

    pub(crate) fn on_clock(&mut self, c: ClockSync) {
        let t = self.now();
        self.neutral_marker(t, CastMarker::Clock(c));
    }

    /// tmux context; written at start and on change, never while paused (retried later).
    pub(crate) fn on_ctx(&mut self, ctx: TmuxContext) {
        if self.pause.is_paused() || self.last_ctx.as_ref() == Some(&ctx) {
            return;
        }
        let t = self.now();
        self.last_ctx = Some(ctx.clone());
        self.neutral_marker(t, CastMarker::Ctx(ctx));
    }

    /// Counters of the marker scanner, reported by the output thread.
    pub(crate) fn set_scanner_bad(&mut self, n: u64) {
        self.scanner_bad = n;
    }

    pub(crate) fn bad_markers(&self) -> u64 {
        self.bad_markers + self.scanner_bad
    }

    /// Final `x` event.
    pub(crate) fn finish(&mut self, status: i32) {
        let t = self.now();
        self.flush_hooks(t);
        self.end_preamble();
        self.tx.flush_gap();
        self.tx.always(
            t,
            Payload::Exit {
                status,
                bad_markers: self.bad_markers(),
                dropped_bytes: self.tx.dropped_total(),
            },
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::events::{EventRx, channel};
    use crate::writer::tests::FakeClock;
    use cinelog_proto::{Cmd, Done, Encoding, Extra, NestedInfo, Nonce, NonceField, PauseRequest, Scope};
    use std::sync::Mutex;

    pub(crate) const NONCE: Nonce = Nonce::from_bytes([0xab; 16]);

    #[derive(Default)]
    pub(crate) struct FakeProbe {
        pub nested_ok: std::sync::atomic::AtomicBool,
        pub fg: Mutex<Option<Foreground>>,
    }

    impl Probe for FakeProbe {
        fn corroborate(&self, _claim: NestedClaim) -> bool {
            self.nested_ok.load(Ordering::SeqCst)
        }
        fn foreground(&self) -> Option<Foreground> {
            self.fg.lock().unwrap().clone()
        }
    }

    pub(crate) const RULES: InputRules = InputRules {
        enabled: true,
        password_prompt: true,
        prompt_heuristic: true,
        paused: true,
        relay: false,
        terminal_responses: true,
    };

    pub(crate) fn control(probe: Arc<FakeProbe>, nested: NestedMode) -> (Control, EventRx, Arc<WriterShared>) {
        let (c, rx, shared, _) = control_with(probe, nested, false);
        (c, rx, shared)
    }

    /// A control with `record.terminal_hooks` as given, and its clock.
    pub(crate) fn control_with(
        probe: Arc<FakeProbe>,
        nested: NestedMode,
        term_hooks: bool,
    ) -> (Control, EventRx, Arc<WriterShared>, Arc<FakeClock>) {
        control_cfg(probe, nested, term_hooks, false)
    }

    /// Also with the banners of terminal commands as given, 40 columns wide.
    fn control_cfg(
        probe: Arc<FakeProbe>,
        nested: NestedMode,
        term_hooks: bool,
        term_banners: bool,
    ) -> (Control, EventRx, Arc<WriterShared>, Arc<FakeClock>) {
        let (tx, rx) = channel(crate::events::QUEUE_BUDGET);
        let shared = Arc::new(WriterShared::default());
        let clock = Arc::new(FakeClock::default());
        let c = Control::new(
            tx,
            Arc::clone(&clock) as Arc<dyn Clock>,
            ControlConfig {
                nested,
                input: RULES,
                mirror_cwd: false,
                term_hooks,
                term_banners,
                cols: 40,
            },
            probe,
            Arc::clone(&shared),
            None,
            Arc::new(FastPoll::new(None)),
        );
        (c, rx, shared, clock)
    }

    pub(crate) fn marker(nonce: NonceField, msg: &WireMessage, at: usize) -> ScannedMarker {
        ScannedMarker {
            at,
            version: 1,
            nonce,
            enc: Encoding::Json,
            payload: msg.to_json(),
        }
    }

    fn cmd(sh: u32, n: u64, typed: &str) -> WireMessage {
        WireMessage::Cmd(Cmd {
            sh,
            n,
            typed: typed.into(),
            expanded: typed.into(),
            cwd: "/tmp".into(),
            user: "alice".into(),
            euid: None,
            host: "box".into(),
            pane: None,
            t: 0.0,
            trunc: false,
            extra: Extra::new(),
        })
    }

    fn done(sh: u32, n: u64) -> WireMessage {
        WireMessage::Done(Done {
            sh,
            n,
            exit: 0,
            pipestatus: vec![0],
            cwd: "/tmp".into(),
            t: 0.0,
            extra: Extra::new(),
        })
    }

    fn nested_info(kind_end: bool) -> WireMessage {
        let info = NestedInfo {
            uuid: "child".into(),
            pid: 77,
            starttime: 5,
            scope: Scope::Team,
            user: "root".into(),
            sudo_user: Some("alice".into()),
            url: None,
            exit: None,
            extra: Extra::new(),
        };
        if kind_end {
            WireMessage::NestedEnd(info)
        } else {
            WireMessage::NestedStart(info)
        }
    }

    /// Drains the queue into readable tokens.
    pub(crate) fn drain(rx: &EventRx) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(m) = rx.try_recv() {
            out.push(match m {
                Msg::Event { payload, .. } => match payload {
                    Payload::Output(d) => format!("o:{}", String::from_utf8_lossy(&d)),
                    Payload::Input(d) => format!("i:{}", String::from_utf8_lossy(&d)),
                    Payload::Marker(m) => match &*m {
                        CastMarker::Cmd(c) => format!("cmd#{}:{}", c.seq, c.cmd.typed),
                        CastMarker::Done(d) => format!("done#{:?}", d.seq),
                        other => format!("m:{}", other.kind()),
                    },
                    Payload::Resize { cols, rows } => format!("r:{cols}x{rows}"),
                    Payload::Exit {
                        status, bad_markers, ..
                    } => format!("x:{status}/bad={bad_markers}"),
                },
                Msg::Gap { .. } => "gap".into(),
                Msg::ResumeDegraded { .. } => "resume-degraded".into(),
            });
        }
        out
    }

    const S: NonceField = NonceField::Session(NONCE);

    #[test]
    fn markers_split_output_at_their_offsets() {
        let (mut c, rx, _) = control(Arc::default(), NestedMode::Pause);
        let out = b"ab$ ls\r\nfile\r\n";
        c.on_output(
            out,
            &[marker(S, &cmd(1, 1, "ls"), 4), marker(S, &done(1, 1), out.len())],
        );
        assert_eq!(drain(&rx), ["o:ab$ ", "cmd#1:ls", "o:ls\r\nfile\r\n", "done#Some(1)"]);
    }

    #[test]
    fn seq_assignment_with_interleaved_shells() {
        let (mut c, rx, _) = control(Arc::default(), NestedMode::Pause);
        c.on_output(
            b"",
            &[
                marker(S, &cmd(100, 1, "zsh"), 0),
                marker(S, &cmd(200, 1, "echo inner"), 0),
                marker(S, &done(200, 1), 0),
                marker(S, &done(100, 1), 0),
                marker(S, &cmd(100, 2, "ls"), 0),
            ],
        );
        assert_eq!(
            drain(&rx),
            [
                "cmd#1:zsh",
                "cmd#2:echo inner",
                "done#Some(2)",
                "done#Some(1)",
                "cmd#3:ls"
            ]
        );
    }

    #[test]
    fn nonce_kind_mismatch_and_garbage_count_as_bad() {
        let (mut c, rx, _) = control(Arc::default(), NestedMode::Pause);
        let mut garbage = marker(S, &cmd(1, 1, "x"), 0);
        garbage.payload = b"{not json".to_vec();
        c.on_output(
            b"",
            &[
                marker(NonceField::Recorder, &cmd(1, 1, "forged"), 0),
                marker(S, &nested_info(false), 0),
                garbage,
            ],
        );
        c.set_scanner_bad(2);
        c.finish(0);
        assert_eq!(drain(&rx), ["x:0/bad=5"]);
    }

    #[test]
    fn nested_start_requires_corroboration() {
        let probe = Arc::new(FakeProbe::default());
        let (mut c, rx, _) = control(Arc::clone(&probe), NestedMode::Pause);
        c.on_output(b"a", &[marker(NonceField::Recorder, &nested_info(false), 1)]);
        assert!(!c.is_paused());
        probe.nested_ok.store(true, Ordering::SeqCst);
        c.on_output(b"b", &[marker(NonceField::Recorder, &nested_info(false), 1)]);
        assert!(c.is_paused());
        c.on_output(b"root secret", &[]);
        c.on_input(b"whoami\r", TermFlags::UNKNOWN, false);
        c.on_resize(90, 20);
        c.on_output(b"", &[marker(NonceField::Recorder, &nested_info(true), 0)]);
        c.on_output(b"back", &[]);
        assert_eq!(
            drain(&rx),
            ["o:a", "o:b", "m:nested", "m:pause", "r:90x20", "m:resume", "o:back"]
        );
    }

    #[test]
    fn nested_record_mode_keeps_recording() {
        let probe = Arc::new(FakeProbe::default());
        probe.nested_ok.store(true, Ordering::SeqCst);
        let (mut c, rx, _) = control(probe, NestedMode::Record);
        c.on_output(b"x", &[marker(NonceField::Recorder, &nested_info(false), 0)]);
        assert!(!c.is_paused());
        assert_eq!(drain(&rx), ["m:nested", "o:x"]);
    }

    #[test]
    fn multiplexer_pause_and_alt_fixup() {
        let probe = Arc::new(FakeProbe::default());
        let (mut c, rx, _) = control(Arc::clone(&probe), NestedMode::Pause);
        // tmux's first frame leaks during the detection lag ...
        c.on_output(b"\x1b[?1049hTMUX", &[]);
        let g = c.fg_generation();
        assert!(c.on_foreground(&tmux_client(), g));
        // ... and leaves the alternate screen while paused.
        c.on_output(b"pane content\x1b[?1049l", &[]);
        // The shell's `done` arrives before the next poll: the probe sees the shell again.
        *probe.fg.lock().unwrap() = Some(Foreground::Shell);
        c.on_output(b"$ ", &[marker(S, &done(1, 1), 0)]);
        assert_eq!(
            drain(&rx),
            [
                "o:\u{1b}[?1049hTMUX",
                "m:multiplexer",
                "m:pause",
                "m:resume",
                "o:\u{1b}[?1049l\u{1b}[0m",
                "done#None",
                "o:$ "
            ]
        );
    }

    fn tmux_client() -> Foreground {
        Foreground::Multiplexer {
            pid: 9,
            comm: "tmux: client".into(),
            pgrp: 9,
        }
    }

    /// Regression: the main thread read "tmux in front" without the lock, the output
    /// thread then resumed on `done` (tmux detached), and the stale reading re-paused.
    #[test]
    fn stale_foreground_reading_after_a_marker_driven_resume_is_dropped() {
        let probe = Arc::new(FakeProbe::default());
        let (mut c, rx, _) = control(Arc::clone(&probe), NestedMode::Pause);
        assert!(c.on_foreground(&tmux_client(), c.fg_generation()));
        assert!(c.is_paused());
        // Main thread: generation taken, /proc scan in progress (tmux still attached) ...
        let g = c.fg_generation();
        // ... output thread: tmux detached, `done` arrives, the probe sees the shell.
        *probe.fg.lock().unwrap() = Some(Foreground::Shell);
        c.on_output(b"", &[marker(S, &done(1, 1), 0)]);
        assert!(!c.is_paused());
        // ... main thread applies its reading.
        assert!(!c.on_foreground(&tmux_client(), g), "stale reading dropped");
        assert!(!c.is_paused());
        c.on_output(b"$ ", &[]);
        assert_eq!(
            drain(&rx),
            ["m:multiplexer", "m:pause", "m:resume", "done#None", "o:$ "]
        );
        // A fresh reading still applies.
        assert!(c.on_foreground(&Foreground::Shell, c.fg_generation()));
    }

    /// The same race the other way round: a "shell in front" reading taken before a
    /// corroborated `nested-start` must not end the nested pause.
    #[test]
    fn stale_shell_reading_does_not_end_a_nested_pause() {
        let probe = Arc::new(FakeProbe::default());
        probe.nested_ok.store(true, Ordering::SeqCst);
        let (mut c, rx, _) = control(Arc::clone(&probe), NestedMode::Pause);
        let g = c.fg_generation();
        c.on_output(b"", &[marker(NonceField::Recorder, &nested_info(false), 0)]);
        assert!(!c.on_foreground(&Foreground::Shell, g));
        assert!(c.is_paused());
        assert_eq!(drain(&rx), ["m:nested", "m:pause"]);
    }

    #[test]
    fn registry_reason_tracks_the_remaining_cause() {
        let dir = tempfile::tempdir().unwrap();
        let reg = cinelog_core::registry::Registry::new(dir.path());
        let key = cinelog_core::registry::TtyKey::Pts(3);
        let entry = cinelog_core::registry::RegistryEntry {
            format: cinelog_core::registry::REGISTRY_FORMAT,
            pid: std::process::id(),
            starttime: 1,
            boot_id: "b".into(),
            uuid: "u".into(),
            nonce: NONCE,
            scope: Scope::Personal,
            cast: "/a.cast".into(),
            pts: "/dev/pts/3".into(),
            host_tty: String::new(),
            shell_pid: 2,
            parent_uuid: None,
            state: cinelog_core::registry::RecState::Live,
            state_reason: None,
            part: 1,
            version: String::new(),
            opts: String::new(),
        };
        let handle = Arc::new(RegistryHandle::new(reg.clone(), key.clone(), entry, None));
        handle.publish();
        let (tx, _rx) = channel(crate::events::QUEUE_BUDGET);
        let mut c = Control::new(
            tx,
            Arc::new(FakeClock::default()),
            ControlConfig {
                nested: NestedMode::Pause,
                input: RULES,
                mirror_cwd: false,
                term_hooks: false,
                term_banners: false,
                cols: 80,
            },
            Arc::new(FakeProbe::default()),
            Arc::new(WriterShared::default()),
            Some(handle),
            Arc::new(FastPoll::new(None)),
        );
        let state = || {
            let e = reg.read(&key).unwrap().unwrap();
            (e.state, e.state_reason)
        };
        let pause = WireMessage::UserPause(PauseRequest {
            reason: Some("lunch".into()),
            ..PauseRequest::default()
        });
        c.on_output(b"", &[marker(S, &pause, 0)]);
        assert!(c.on_foreground(&tmux_client(), c.fg_generation()));
        assert_eq!(
            state(),
            (cinelog_core::registry::RecState::Paused, Some("user: lunch".into()))
        );
        c.on_output(b"", &[marker(S, &WireMessage::UserResume(PauseRequest::default()), 0)]);
        assert_eq!(
            state(),
            (
                cinelog_core::registry::RecState::Paused,
                Some("multiplexer: tmux: client".into())
            ),
            "`cinelog resume` sees why it is still paused"
        );
        assert!(c.on_foreground(&Foreground::Shell, c.fg_generation()));
        assert_eq!(state(), (cinelog_core::registry::RecState::Live, None));
    }

    #[test]
    fn user_pause_and_resume_while_degraded() {
        let (mut c, rx, shared) = control(Arc::default(), NestedMode::Pause);
        let pause = WireMessage::UserPause(PauseRequest {
            reason: Some("meeting".into()),
            ..PauseRequest::default()
        });
        c.on_output(b"", &[marker(S, &pause, 0)]);
        c.on_output(b"hidden", &[marker(S, &cmd(1, 1, "secret"), 6)]);
        shared.degraded.store(true, Ordering::SeqCst);
        c.on_output(b"", &[marker(S, &WireMessage::UserResume(PauseRequest::default()), 0)]);
        c.on_output(b"dropped while degraded", &[]);
        assert_eq!(drain(&rx), ["m:pause", "m:resume", "resume-degraded"]);
    }

    #[test]
    fn input_follows_pause_and_prompt_heuristic() {
        let (mut c, rx, _) = control(Arc::default(), NestedMode::Pause);
        let zle = TermFlags {
            echo: false,
            icanon: false,
        };
        c.on_input(b"ls\r", zle, false);
        c.on_output(b"alice@remote's password: ", &[]);
        c.on_input(b"hunter2\r", zle, false);
        c.on_output(b"\r\nWelcome\r\n", &[]);
        c.on_input(b"\x1b[?62cexit\r", zle, false);
        assert_eq!(
            drain(&rx),
            ["i:ls\r", "o:alice@remote's password: ", "o:\r\nWelcome\r\n", "i:exit\r"]
        );
    }

    #[test]
    fn ctx_is_written_on_change_only() {
        let (mut c, rx, _) = control(Arc::default(), NestedMode::Pause);
        let ctx = TmuxContext {
            session_name: "main".into(),
            ..TmuxContext::default()
        };
        c.on_ctx(ctx.clone());
        c.on_ctx(ctx.clone());
        c.on_ctx(TmuxContext {
            window_name: "vim".into(),
            ..ctx
        });
        assert_eq!(drain(&rx), ["m:ctx", "m:ctx"]);
    }

    // ------------------------------------------------------------ terminal hooks (§9)

    fn hook(json: &str) -> Vec<u8> {
        let hex: String = json.bytes().map(|b| format!("{b:02x}")).collect();
        format!("\x1bP$d{hex}\x1b\\").into_bytes()
    }

    fn init_shell(session: u64, host: &str) -> Vec<u8> {
        hook(&format!(
            r#"{{"hook": "InitShell", "value": {{"session_id": {session}, "shell": "zsh", "user": "alice", "hostname": "{host}"}}}}"#
        ))
    }

    fn preexec(session: u64, command: &str) -> Vec<u8> {
        hook(&format!(
            r#"{{"hook": "Preexec", "value": {{"command": "{command}", "session_id": {session}}}}}"#
        ))
    }

    fn finished(session: u64, exit: i32) -> Vec<u8> {
        hook(&format!(
            r#"{{"hook": "CommandFinished", "value": {{"exit_code": {exit}, "next_block_id": "precmd-{session}-1", "session_id": {session}}}}}"#
        ))
    }

    fn precmd(session: u64, pwd: &str) -> Vec<u8> {
        hook(&format!(
            r#"{{"hook": "Precmd", "value": {{"exit_code": 0, "pwd": "{pwd}", "ps1": "", "session_id": {session}}}}}"#
        ))
    }

    fn term(sh: u32, session: u64) -> WireMessage {
        WireMessage::Term(cinelog_proto::TermAnnounce {
            sh,
            session,
            extra: Extra::new(),
        })
    }

    fn hooked() -> (Control, EventRx, Arc<FakeClock>) {
        let (c, rx, _, clock) = control_with(Arc::default(), NestedMode::Pause, true);
        (c, rx, clock)
    }

    fn session(c: &mut Control, m: &WireMessage) {
        c.on_output(b"", &[marker(NonceField::Session(NONCE), m, 0)]);
    }

    /// A ZischT tab: the terminal types its request for the bootstrap and then the script
    /// into the recorded shell, whose plugin marks the commands.
    #[test]
    fn the_terminal_bootstrap_of_the_recorded_shell_is_not_recorded() {
        let (mut c, rx, _) = hooked();
        c.on_output(b"box% ", &[]);
        c.on_input(b" unsetopt ZLE\r WARP_SESSION_ID=7\r", TermFlags::UNKNOWN, false);
        c.on_output(b" unsetopt ZLE\r\n WARP_SESSION_ID=7\r\n", &[]);
        assert_eq!(drain(&rx), [""; 0], "held until the terminal showed its hand");
        c.on_output(&init_shell(7, "box"), &[]);
        c.on_input(
            b" read -r -d '' WARP_BOOTSTRAP_VAR << 'EOM'\r...\rEOM\r",
            TermFlags::UNKNOWN,
            false,
        );
        c.on_output(b" read -r -d '' WARP_BOOTSTRAP_VAR << 'EOM'\r\n...\r\nEOM\r\n", &[]);
        let mut first_prompt = finished(7, 0);
        first_prompt.extend(precmd(7, "/home/alice"));
        first_prompt.extend(b"motd from .zshrc\r\n");
        c.on_output(&first_prompt, &[]);
        assert_eq!(drain(&rx), ["o:motd from .zshrc\r\n"]);

        // The plugin announces the session, then marks a command the terminal reports too.
        session(&mut c, &term(4242, 7));
        c.on_input(b"ls\r", TermFlags::UNKNOWN, false);
        session(&mut c, &cmd(4242, 1, "ls"));
        let mut out = preexec(7, "ls");
        out.extend(b"file\r\n");
        c.on_output(&out, &[]);
        session(&mut c, &done(4242, 1));
        c.on_output(&finished(7, 0), &[]);
        // At the prompt the line reaches the shell from the terminal: it is recorded as
        // the command's input when the terminal reports the command.
        assert_eq!(drain(&rx), ["cmd#1:ls", "i:ls\r", "o:file\r\n", "done#Some(1)"]);
    }

    /// The window settles while the shell starts: a resize between the terminal's typing
    /// and its first hook does not make the typed script content.
    #[test]
    fn a_resize_before_the_first_hook_does_not_record_the_bootstrap() {
        let (mut c, rx, _) = hooked();
        c.on_input(b" unsetopt ZLE; WARP_SESSION_ID=7\r", TermFlags::UNKNOWN, false);
        c.on_output(b" unsetopt ZLE; WARP_SESSION_ID=7\r\n", &[]);
        c.on_resize(120, 40);
        c.on_output(b"box% unsetopt ZLE; WARP_SESSION_ID=7\r\n", &[]);
        assert_eq!(drain(&rx), [""; 0]);
        c.on_output(&init_shell(7, "box"), &[]);
        let mut first_prompt = finished(7, 0);
        first_prompt.extend(precmd(7, "/home/alice"));
        first_prompt.extend(b"motd\r\n");
        c.on_output(&first_prompt, &[]);
        assert_eq!(drain(&rx), ["r:120x40", "o:motd\r\n"]);

        // Without a terminal the resize keeps its place among the held events.
        let (mut c, rx, _) = hooked();
        c.on_output(b"a", &[]);
        c.on_resize(120, 40);
        c.on_output(b"b", &[]);
        session(&mut c, &cmd(4242, 1, "ls"));
        assert_eq!(drain(&rx), ["o:a", "r:120x40", "o:b", "cmd#1:ls"]);
    }

    /// `ssh db1` in a recorded shell: the commands typed on db1, where nothing of cinelog
    /// runs, come from the hooks of the terminal's ssh wrapper.
    #[test]
    fn commands_on_a_remote_host_come_from_the_terminal_hooks() {
        let (mut c, rx, _) = hooked();
        session(&mut c, &term(4242, 7));
        session(&mut c, &cmd(4242, 1, "ssh db1"));
        c.on_output(
            &hook(r#"{"hook": "SSH", "value": {"socket_path": "/s/7", "remote_shell": "zsh", "session_id": 7, "remote_session_id": 99, "external_control_master": false}}"#),
            &[],
        );
        c.on_output(&init_shell(99, "db1"), &[]);
        c.on_input(b"...the bootstrap script...\r", TermFlags::UNKNOWN, false);
        c.on_output(b"...the bootstrap script...\r\n", &[]);
        let mut out = finished(99, 0);
        out.extend(precmd(99, "/home/alice"));
        out.extend(b"Last login: yesterday\r\n");
        c.on_output(&out, &[]);
        assert_eq!(drain(&rx), ["cmd#1:ssh db1", "o:Last login: yesterday\r\n"]);

        let mut out = preexec(99, "uptime");
        out.extend(b" 12:00 up 3 days\r\n");
        out.extend(finished(99, 3));
        out.extend(precmd(99, "/srv"));
        c.on_output(&out, &[]);
        let ev: Vec<Msg> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let markers: Vec<&CastMarker> = ev
            .iter()
            .filter_map(|m| match m {
                Msg::Event {
                    payload: Payload::Marker(m),
                    ..
                } => Some(&**m),
                _ => None,
            })
            .collect();
        let [
            CastMarker::TermShell(shell),
            CastMarker::Cmd(rec),
            CastMarker::Done(end),
        ] = markers[..]
        else {
            panic!("{markers:?}");
        };
        assert_eq!((shell.host.as_str(), shell.via), ("db1", cinelog_proto::TermVia::Ssh));
        assert_eq!(shell.sh, rec.cmd.sh);
        assert!(rec.cmd.sh >= cinelog_proto::TERM_SH_BASE);
        assert_eq!(
            (rec.seq, rec.cmd.typed.as_str(), rec.cmd.cwd.as_str()),
            (2, "uptime", "/home/alice")
        );
        assert_eq!((rec.cmd.user.as_str(), rec.cmd.host.as_str()), ("alice", "db1"));
        assert_eq!((end.seq, end.done.exit), (Some(2), 3));

        // `exit` on db1 never reports its end; the local `done` closes the login.
        c.on_output(&preexec(99, "exit"), &[]);
        session(&mut c, &done(4242, 1));
        c.on_output(&preexec(99, "forged later"), &[]);
        assert_eq!(drain(&rx), ["i:exit\r", "cmd#3:exit", "done#Some(1)"]);
    }

    /// A block terminal has its own line editor: at a prompt only its own traffic reaches
    /// the shell. The recorded input is the command line, when the command starts; keys
    /// typed into a running program are recorded as they come.
    #[test]
    fn at_a_block_terminals_prompt_the_input_is_the_submitted_line() {
        let (mut c, rx, _) = hooked();
        c.on_output(&init_shell(99, "db1"), &[]);
        let mut out = finished(99, 0);
        out.extend(precmd(99, "/home/alice"));
        c.on_output(&out, &[]);
        drain(&rx);

        // The request for the shell's input buffer, the byte that empties its editor and
        // the pasted line: none of it is a keystroke.
        c.on_input(b"\x1bi", TermFlags::UNKNOWN, false);
        c.on_input(b"\x10\x1b[200~vim notes\x1b[201~\n", TermFlags::UNKNOWN, false);
        c.on_input(b"\x1bi", TermFlags::UNKNOWN, false);
        assert!(drain(&rx).is_empty());

        c.on_output(&preexec(99, "vim notes"), &[]);
        let ev = drain(&rx);
        assert_eq!(ev[0], "i:vim notes\r", "{ev:?}");
        assert!(
            ev.iter().any(|e| e.ends_with(":vim notes") && e.starts_with("cmd#")),
            "{ev:?}"
        );

        // Inside the program the keyboard is the user's.
        c.on_input(b"\x1bi", TermFlags::UNKNOWN, false);
        c.on_input(b"\x10", TermFlags::UNKNOWN, false);
        assert_eq!(drain(&rx), ["i:\x1bi", "i:\x10"]);

        let mut out = finished(99, 0);
        out.extend(precmd(99, "/home/alice"));
        c.on_output(&out, &[]);
        drain(&rx);
        c.on_input(b"\x1bi", TermFlags::UNKNOWN, false);
        assert!(drain(&rx).is_empty());
    }

    /// With `shell.banners`, the commands of a shell without the plugin get the plugin's
    /// `Begin` and `End` lines: in the cast, and for the terminal right behind the hook
    /// that starts the command's block and in front of the one that ends it.
    #[test]
    fn terminal_commands_get_begin_and_end_lines() {
        let (mut c, rx, _, _) = control_cfg(Arc::default(), NestedMode::Pause, true, true);
        // No block terminal so far: the terminal gets the output as it is.
        assert_eq!(c.on_output(b"hello", &[]), None);
        let mut fed = 5;
        let mut out = init_shell(99, "db1");
        out.extend(finished(99, 0));
        out.extend(precmd(99, "/home/alice"));
        assert_eq!(
            c.on_output(&out, &[]),
            Some(HostPlan {
                inserts: vec![],
                upto: fed + out.len() as u64
            })
        );
        fed += out.len() as u64;
        drain(&rx);

        // The hook that ends the command arrives in two reads.
        let (pre, fin) = (preexec(99, "uptime"), finished(99, 3));
        let mut out = pre.clone();
        out.extend(b"up 3 days\r\n");
        out.extend(&fin[..10]);
        let plan = c.on_output(&out, &[]).unwrap();
        let [(at, begin)] = &plan.inserts[..] else {
            panic!("{plan:?}")
        };
        assert_eq!(*at, fed + pre.len() as u64);
        let begin = String::from_utf8(begin.clone()).unwrap();
        assert_eq!(begin.len(), 42, "{begin:?}");
        assert!(
            begin.trim_start().starts_with("Begin [") && begin.ends_with("]\r\n"),
            "{begin:?}"
        );
        // Its start waits: the `End` line belongs in front of it.
        assert_eq!(plan.upto, fed + out.len() as u64 - 10);
        fed += out.len() as u64;

        let mut out = fin[10..].to_vec();
        out.extend(precmd(99, "/home/alice"));
        let plan = c.on_output(&out, &[]).unwrap();
        let [(at, end)] = &plan.inserts[..] else {
            panic!("{plan:?}")
        };
        assert_eq!(*at, fed - 10);
        let end = String::from_utf8(end.clone()).unwrap();
        assert!(end.trim_start().starts_with("End   [") && end.len() == 42, "{end:?}");
        assert_eq!(plan.upto, fed + out.len() as u64);
        assert_eq!(
            drain(&rx),
            [
                "i:uptime\r".to_owned(),
                "m:term-shell".to_owned(),
                "cmd#1:uptime".to_owned(),
                format!("o:{begin}"),
                "o:up 3 days\r\n".to_owned(),
                format!("o:{end}"),
                "done#Some(1)".to_owned()
            ]
        );

        // A hidden command and a helper command of the terminal have none.
        let mut out = preexec(99, " secret");
        out.extend(finished(99, 0));
        out.extend(preexec(99, "warp_run_generator_command 1 ls"));
        out.extend(finished(99, 0));
        assert_eq!(c.on_output(&out, &[]).unwrap().inserts, []);
    }

    /// A shell with the plugin prints its own lines.
    #[test]
    fn the_shell_of_the_plugin_gets_no_lines_from_the_recorder() {
        let (mut c, _rx, _, _) = control_cfg(Arc::default(), NestedMode::Pause, true, true);
        c.on_output(&init_shell(7, "box"), &[]);
        session(&mut c, &term(4242, 7));
        let mut out = preexec(7, "ls");
        out.extend(finished(7, 0));
        assert_eq!(c.on_output(&out, &[]).unwrap().inserts, []);
    }

    #[test]
    fn hooks_split_across_reads_and_helper_output_stay_out_of_the_cast() {
        let (mut c, rx, clock) = hooked();
        session(&mut c, &term(4242, 7));
        let mut out = b"a".to_vec();
        out.extend(finished(7, 0));
        out.extend(b"b\x1b]9277;A\x073;616263\x1b]9277;B\x07c");
        for chunk in out.chunks(7) {
            c.on_output(chunk, &[]);
        }
        let text: String = drain(&rx)
            .iter()
            .map(|t| t.strip_prefix("o:").unwrap().to_owned())
            .collect();
        assert_eq!(text, "abc");

        // What only looked like a hook is output once the stream went quiet.
        c.on_output(b"x\x1bP$d4142", &[]);
        assert_eq!(drain(&rx), ["o:x"]);
        c.on_tick();
        assert_eq!(drain(&rx), [""; 0]);
        clock.boot.fetch_add(HOOK_IDLE_US, Ordering::SeqCst);
        c.on_tick();
        assert_eq!(drain(&rx), ["o:\x1bP$d4142"]);
    }

    #[test]
    fn without_a_terminal_bootstrap_the_start_is_recorded_as_it_was() {
        // The shell's own first marker ends the wait.
        let (mut c, rx, _) = hooked();
        c.on_output(b"motd\r\n", &[]);
        assert_eq!(drain(&rx), [""; 0]);
        session(&mut c, &cmd(4242, 1, "ls"));
        assert_eq!(drain(&rx), ["o:motd\r\n", "cmd#1:ls"]);
        c.on_output(b"x", &[]);
        assert_eq!(drain(&rx), ["o:x"]);

        // So does time, with the timestamps of the held events.
        let (mut c, rx, clock) = hooked();
        clock.boot.store(5, Ordering::SeqCst);
        c.on_output(b"slow rc\r\n", &[]);
        c.on_input(b"k", TermFlags::UNKNOWN, false);
        clock.boot.store(PREAMBLE_US, Ordering::SeqCst);
        c.on_tick();
        let ev: Vec<Msg> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            matches!(
                &ev[..],
                [
                    Msg::Event {
                        t: 5,
                        payload: Payload::Output(_)
                    },
                    Msg::Event {
                        t: 5,
                        payload: Payload::Input(_)
                    }
                ]
            ),
            "{ev:?}"
        );

        // And size, or a hook that is not the start of a bootstrap. A resize waits with
        // the rest.
        let (mut c, rx, _) = hooked();
        c.on_output(&vec![b'x'; PREAMBLE_BYTES + 1], &[]);
        assert_eq!(drain(&rx).len(), 1);
        let (mut c, rx, _) = hooked();
        c.on_output(b"a", &[]);
        c.on_resize(80, 24);
        assert_eq!(drain(&rx), [""; 0]);
        c.on_tick();
        assert_eq!(drain(&rx), [""; 0]);
        let (mut c, rx, _) = hooked();
        c.on_output(b"a", &[]);
        c.on_output(&precmd(7, "/"), &[]);
        assert_eq!(drain(&rx), ["o:a"]);
        let (mut c, rx, _) = hooked();
        c.on_output(b"a", &[]);
        c.finish(0);
        assert_eq!(drain(&rx), ["o:a", "x:0/bad=0"]);
    }

    #[test]
    fn with_terminal_hooks_off_the_output_is_recorded_verbatim() {
        let (mut c, rx, _) = control(Arc::default(), NestedMode::Pause);
        let h = init_shell(7, "box");
        c.on_output(&h, &[]);
        assert_eq!(drain(&rx), [format!("o:{}", String::from_utf8_lossy(&h))]);
    }

    #[test]
    fn terminal_commands_are_not_written_while_paused() {
        let (mut c, rx, _) = hooked();
        session(&mut c, &cmd(4242, 1, "ssh db1"));
        c.on_output(&init_shell(99, "db1"), &[]);
        c.on_output(&finished(99, 0), &[]);
        session(&mut c, &WireMessage::UserPause(PauseRequest::default()));
        drain(&rx);
        let mut out = preexec(99, "secret");
        out.extend(b"hidden");
        out.extend(finished(99, 0));
        c.on_output(&out, &[]);
        assert_eq!(drain(&rx), [""; 0]);
        session(&mut c, &WireMessage::UserResume(PauseRequest::default()));
        drain(&rx);
        c.on_output(&preexec(99, "ls"), &[]);
        assert_eq!(drain(&rx), ["i:ls\r", "m:term-shell", "cmd#2:ls"]);
    }
}
