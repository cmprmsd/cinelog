//! Shells a block terminal reports through its hooks (PROTOCOL.md §9).
//!
//! The terminal bootstraps every shell it shows blocks for: its own session shell,
//! subshells, and the remote login shell of its ssh wrapper. Each then reports its prompts
//! and commands in-band. [`TermSessions`] turns those reports into `cmd`/`done` markers for
//! the shells that do not mark their commands themselves (no cinelog plugin: a remote
//! host, bash), and knows when the terminal is typing its bootstrap script, which is not
//! recorded.

use cinelog_proto::{
    Cmd, Done, Extra, SRC_TERM, Skip, TERM_SH_BASE, TermHook, TermShell, TermVia, is_term_helper_command,
};

/// Shells remembered at once; the oldest is forgotten first.
const MAX_SESSIONS: usize = 64;
/// ssh logins announced but not started yet.
const MAX_ANNOUNCED: usize = 16;
/// The bootstrap script is a few hundred KiB at most and takes well under a second.
const PASTE_MAX_US: u64 = 30_000_000;
const PASTE_MAX_BYTES: u64 = 4 << 20;
/// The byte the terminal types before every command line it submits, to empty the shell's
/// line editor ("kill buffer", bound by its bootstrap script).
const SUBMIT_START: u8 = 0x10;
/// A command line is cut at 16 KiB (§3) anyway.
const SUBMIT_MAX: usize = 64 << 10;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// An open command: `(sh, n)` of its `cmd` marker.
pub(crate) type CmdKey = (u32, u64);

#[derive(Debug)]
struct Session {
    id: u64,
    sh: u32,
    shell: String,
    user: String,
    host: String,
    via: TermVia,
    cwd: String,
    /// Counter of this shell's commands.
    n: u64,
    open: Option<u64>,
    /// The shell marks its own commands (`term` marker of the plugin).
    native: bool,
    /// `term-shell` was written.
    announced: bool,
    /// One of the terminal's helper commands runs.
    helper: bool,
    /// The command that was running when the shell appeared; the shell ends with it.
    owner: Option<CmdKey>,
    /// Since when the terminal types its bootstrap script into this shell, and how much
    /// of it was dropped.
    paste: Option<(u64, u64)>,
}

/// What a hook adds to the recording.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TermEvent {
    Shell(TermShell),
    Cmd(Cmd),
    Done(Done),
    /// A command whose line starts with a space: hidden, as the plugin hides it (§2.1).
    Skip(Skip),
    /// The command line the terminal submitted for the command that starts now: the
    /// input to record for it (see [`TermSessions::at_prompt`]).
    Typed(String),
}

#[derive(Debug)]
pub(crate) struct TermSessions {
    sessions: Vec<Session>,
    announced_ssh: Vec<u64>,
    next_sh: u32,
    /// What was typed since the last [`SUBMIT_START`]: the command line the terminal
    /// submitted, if a `Preexec` follows before the next prompt.
    submit: Option<Vec<u8>>,
    /// The innermost shell the terminal reports is at its prompt.
    at_prompt: bool,
}

impl Default for TermSessions {
    fn default() -> Self {
        Self {
            sessions: Vec::new(),
            announced_ssh: Vec::new(),
            next_sh: TERM_SH_BASE,
            submit: None,
            at_prompt: false,
        }
    }
}

impl TermSessions {
    fn find(&mut self, id: u64) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    fn start(&mut self, id: u64, t: u64, owner: Option<CmdKey>) -> &mut Session {
        self.sessions.retain(|s| s.id != id);
        if self.sessions.len() == MAX_SESSIONS {
            self.sessions.remove(0);
        }
        let sh = self.next_sh;
        self.next_sh = self.next_sh.checked_add(1).unwrap_or(TERM_SH_BASE);
        self.sessions.push(Session {
            id,
            sh,
            shell: String::new(),
            user: String::new(),
            host: String::new(),
            via: TermVia::Local,
            cwd: String::new(),
            n: 0,
            open: None,
            native: false,
            announced: false,
            helper: false,
            owner,
            paste: Some((t, 0)),
        });
        self.sessions.last_mut().expect("just pushed")
    }

    /// Input of the host terminal, as typed (before any input rule): kept in memory only
    /// until the next hook, to read the submitted command line from it.
    pub(crate) fn on_typed(&mut self, data: &[u8]) {
        if let Some(i) = data.iter().rposition(|&b| b == SUBMIT_START) {
            self.submit = Some(data[i + 1..].to_vec());
        } else if let Some(buf) = &mut self.submit {
            buf.extend_from_slice(data);
        }
        if self.submit.as_ref().is_some_and(|b| b.len() > SUBMIT_MAX) {
            self.submit = None;
        }
    }

    /// Whether a shell of the terminal waits at its prompt. The terminal has its own line
    /// editor: nothing the user types reaches the shell then. What does reach it is the
    /// terminal's doing: the byte that empties the shell's editor, its request for the
    /// shell's input buffer, the lines of its helper commands, and the command line it
    /// submits. None of that is a keystroke, so it is not recorded as typed; the line of
    /// a command the user ran is recorded when the command starts ([`TermEvent::Typed`]).
    /// While a command runs, keys go to the program and are recorded as they come.
    pub(crate) fn at_prompt(&self) -> bool {
        self.at_prompt
    }

    /// One hook at boottime `t`. `owner`: the innermost open command of the recording.
    pub(crate) fn on_hook(&mut self, t: u64, hook: TermHook, owner: Option<CmdKey>) -> Vec<TermEvent> {
        let mut out = Vec::new();
        match hook {
            TermHook::Precmd { .. } => self.at_prompt = true,
            TermHook::Preexec { .. } | TermHook::InitShell { .. } => self.at_prompt = false,
            _ => {}
        }
        // A submitted line belongs to the `Preexec` that follows it at once; a prompt or a
        // new shell in between means it was something else.
        let submitted = match hook {
            TermHook::Preexec { .. } => self.submit.take().as_deref().and_then(submitted_line),
            TermHook::Other | TermHook::Ssh { .. } => None,
            _ => {
                self.submit = None;
                None
            }
        };
        match hook {
            TermHook::Ssh { remote_session, .. } => {
                if self.announced_ssh.len() == MAX_ANNOUNCED {
                    self.announced_ssh.remove(0);
                }
                self.announced_ssh.push(remote_session);
            }
            TermHook::InitShell {
                session,
                shell,
                user,
                host,
                subshell,
            } => {
                let ssh = self.announced_ssh.iter().position(|&id| id == session);
                if let Some(i) = ssh {
                    self.announced_ssh.remove(i);
                }
                let s = self.start(session, t, owner);
                s.shell = shell;
                s.user = user;
                s.host = host;
                s.via = match (ssh, subshell) {
                    (Some(_), _) => TermVia::Ssh,
                    (None, true) => TermVia::Subshell,
                    (None, false) => TermVia::Local,
                };
            }
            TermHook::Preexec { session, command } => {
                let Some(s) = self.find(session) else { return out };
                s.paste = None;
                let helper = is_term_helper_command(&command);
                // zsh reports the line as typed, also when the terminal's submission
                // could not be read.
                let line = submitted
                    .clone()
                    .or_else(|| (s.shell == "zsh").then(|| command.clone()));
                if let Some(line) = line.filter(|line| !helper && !line.starts_with(' ')) {
                    out.push(TermEvent::Typed(line));
                }
                if s.native {
                    return out;
                }
                if helper {
                    s.helper = true;
                    return out;
                }
                // zsh reports the line as typed. bash reports the first simple command of
                // the line, with aliases expanded: there the line the terminal submitted
                // is the command.
                let command = match submitted {
                    Some(line) if s.shell != "zsh" => line,
                    _ => command,
                };
                if command.starts_with(' ') {
                    // Its end is not reported either.
                    s.helper = true;
                    out.push(TermEvent::Skip(Skip {
                        sh: s.sh,
                        t: 0.0,
                        extra: Extra::new(),
                    }));
                    return out;
                }
                if !s.announced {
                    s.announced = true;
                    out.push(TermEvent::Shell(TermShell {
                        sh: s.sh,
                        shell: s.shell.clone(),
                        user: s.user.clone(),
                        host: s.host.clone(),
                        via: s.via,
                        extra: Extra::new(),
                    }));
                }
                s.n += 1;
                s.open = Some(s.n);
                let mut extra = Extra::new();
                extra.insert("src".into(), SRC_TERM.into());
                let mut cmd = Cmd {
                    sh: s.sh,
                    n: s.n,
                    typed: command,
                    expanded: String::new(),
                    cwd: s.cwd.clone(),
                    user: s.user.clone(),
                    euid: None,
                    host: s.host.clone(),
                    pane: None,
                    t: 0.0,
                    trunc: false,
                    extra,
                };
                // Cuts overlong text like the plugin does; with these fields it cannot fail.
                let _ = cmd.fit_to_wire();
                out.push(TermEvent::Cmd(cmd));
            }
            TermHook::CommandFinished { session, exit } => {
                let Some(s) = self.find(session) else { return out };
                s.paste = None;
                if std::mem::take(&mut s.helper) {
                    return out;
                }
                if let Some(n) = s.open.take() {
                    out.push(TermEvent::Done(Done {
                        sh: s.sh,
                        n,
                        exit,
                        pipestatus: Vec::new(),
                        cwd: String::new(),
                        t: 0.0,
                        extra: Extra::new(),
                    }));
                }
            }
            TermHook::Precmd { session, cwd, in_band } => {
                if let Some(s) = self.find(session) {
                    s.paste = None;
                    if !in_band && !cwd.is_empty() {
                        s.cwd = cwd;
                    }
                }
            }
            TermHook::Bootstrapped { session } => {
                if let Some(s) = self.find(session) {
                    s.paste = None;
                }
            }
            TermHook::ExitShell { session } => self.sessions.retain(|s| s.id != session),
            TermHook::Other => {}
        }
        out
    }

    /// The plugin of the shell behind `session` marks its commands itself.
    pub(crate) fn on_native(&mut self, session: u64) {
        match self.find(session) {
            Some(s) => s.native = true,
            None => {
                // The shell was bootstrapped before this recording saw it.
                let s = self.start(session, 0, None);
                s.native = true;
                s.paste = None;
            }
        }
    }

    /// The `term-shell` marker of shell `sh` did not reach the cast (paused).
    pub(crate) fn not_announced(&mut self, sh: u32) {
        if let Some(s) = self.sessions.iter_mut().find(|s| s.sh == sh) {
            s.announced = false;
        }
    }

    /// The command `key` ended: the shells that appeared while it ran are gone with it
    /// (`ssh host` returned), also those that never said goodbye.
    pub(crate) fn on_cmd_closed(&mut self, key: CmdKey) {
        self.sessions.retain(|s| s.owner != Some(key));
    }

    /// Whether the terminal is typing a bootstrap script right now: neither that input nor
    /// its echo is recorded. A window that does not close (the shell died in the middle)
    /// ends by itself.
    pub(crate) fn pasting(&mut self, t: u64) -> bool {
        let mut any = false;
        for s in &mut self.sessions {
            if let Some((since, bytes)) = s.paste {
                if t.saturating_sub(since) > PASTE_MAX_US || bytes > PASTE_MAX_BYTES {
                    s.paste = None;
                } else {
                    any = true;
                }
            }
        }
        any
    }

    /// `bytes` were left out of the recording because of [`Self::pasting`].
    pub(crate) fn paste_dropped(&mut self, bytes: usize) {
        for s in &mut self.sessions {
            if let Some((_, n)) = &mut s.paste {
                *n += bytes as u64;
            }
        }
    }
}

/// The command line in what the terminal typed after [`SUBMIT_START`]: the line, in a
/// bracketed paste where the shell asked for one (fish: after the line's leading blanks),
/// then the newline that runs it. `None` for anything else, also for a line with control
/// characters (the terminal removes ESC from what it submits).
fn submitted_line(typed: &[u8]) -> Option<String> {
    let typed = typed.strip_suffix(b"\n").or_else(|| typed.strip_suffix(b"\r"))?;
    let line = match typed.windows(PASTE_START.len()).position(|w| w == PASTE_START) {
        Some(at) => {
            let (blanks, pasted) = typed.split_at(at);
            if !blanks.iter().all(|b| matches!(b, b' ' | b'\t')) {
                return None;
            }
            let pasted = pasted.strip_prefix(PASTE_START)?.strip_suffix(PASTE_END)?;
            [blanks, pasted].concat()
        }
        None => typed.to_vec(),
    };
    let line = String::from_utf8(line).ok()?;
    let plain = line.chars().all(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    (plain && !line.trim().is_empty()).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init(session: u64, host: &str, subshell: bool) -> TermHook {
        TermHook::InitShell {
            session,
            shell: "zsh".into(),
            user: "alice".into(),
            host: host.into(),
            subshell,
        }
    }

    fn preexec(session: u64, command: &str) -> TermHook {
        TermHook::Preexec {
            session,
            command: command.into(),
        }
    }

    fn finished(session: u64, exit: i32) -> TermHook {
        TermHook::CommandFinished { session, exit }
    }

    fn precmd(session: u64, cwd: &str) -> TermHook {
        TermHook::Precmd {
            session,
            cwd: cwd.into(),
            in_band: false,
        }
    }

    fn kinds(ev: &[TermEvent]) -> Vec<String> {
        ev.iter()
            .map(|e| match e {
                TermEvent::Shell(s) => format!("shell:{}@{}:{:?}", s.user, s.host, s.via),
                TermEvent::Cmd(c) => format!("cmd:{}:{}:{}:{}", c.sh - TERM_SH_BASE, c.n, c.typed, c.cwd),
                TermEvent::Done(d) => format!("done:{}:{}:{}", d.sh - TERM_SH_BASE, d.n, d.exit),
                TermEvent::Skip(k) => format!("skip:{}", k.sh - TERM_SH_BASE),
                TermEvent::Typed(_) => String::new(),
            })
            .filter(|kind| !kind.is_empty())
            .collect()
    }

    /// The events without the input to record.
    fn marks(ev: Vec<TermEvent>) -> Vec<TermEvent> {
        ev.into_iter().filter(|e| !matches!(e, TermEvent::Typed(_))).collect()
    }

    fn typed(ev: &[TermEvent]) -> Vec<&str> {
        ev.iter()
            .filter_map(|e| match e {
                TermEvent::Typed(line) => Some(line.as_str()),
                _ => None,
            })
            .collect()
    }

    /// At a prompt the terminal's own traffic reaches the shell, not the user's keys: the
    /// recorded input is the line of each command the user ran.
    #[test]
    fn the_input_of_a_command_is_the_line_the_terminal_submitted() {
        let mut t = TermSessions::default();
        assert!(!t.at_prompt(), "no block terminal: input is recorded as it comes");
        t.on_hook(0, bash(9, "db1"), None);
        assert!(!t.at_prompt(), "the bootstrap window has its own rule");
        t.on_hook(1, precmd(9, "/"), None);
        assert!(t.at_prompt());

        // bash: the submitted line, not the first simple command bash reports.
        t.on_typed(b"\x1bi");
        t.on_typed(b"\x10\x1b[200~cd /tmp && make\x1b[201~\n");
        let ev = t.on_hook(2, preexec(9, "cd /tmp"), None);
        assert_eq!(typed(&ev), ["cd /tmp && make"]);
        assert!(!t.at_prompt(), "a command runs: keys go to it");
        t.on_hook(3, finished(9, 0), None);
        assert!(!t.at_prompt());
        t.on_hook(3, precmd(9, "/tmp"), None);
        assert!(t.at_prompt());

        // A hidden line and the terminal's helper commands are nobody's keystrokes.
        t.on_typed(b"\x10\x1b[200~ export TOKEN=x\x1b[201~\n");
        assert!(typed(&t.on_hook(4, preexec(9, "export TOKEN=x"), None)).is_empty());
        t.on_hook(5, precmd(9, "/tmp"), None);
        let helper = "warp_run_generator_command 1 'ls'";
        assert!(is_term_helper_command(helper));
        t.on_typed(format!("\x10{helper}\n").as_bytes());
        assert!(typed(&t.on_hook(6, preexec(9, helper), None)).is_empty());
        t.on_hook(7, precmd(9, "/tmp"), None);

        // bash without a readable submission: nothing is made up.
        assert!(typed(&t.on_hook(8, preexec(9, "ls"), None)).is_empty());

        // zsh reports its line itself; a shell with the plugin gets the input too.
        let mut t = TermSessions::default();
        t.on_hook(0, init(7, "here", false), None);
        t.on_native(7);
        t.on_hook(1, precmd(7, "/"), None);
        let ev = t.on_hook(2, preexec(7, "git status"), None);
        assert_eq!(typed(&ev), ["git status"]);
        assert!(kinds(&ev).is_empty(), "its commands are the plugin's");
    }

    #[test]
    fn a_remote_shell_gets_commands_with_its_host_and_cwd() {
        let mut t = TermSessions::default();
        let owner = Some((4242, 7));
        assert!(
            t.on_hook(
                0,
                TermHook::Ssh {
                    session: 1,
                    remote_session: 99,
                    remote_shell: "zsh".into()
                },
                owner
            )
            .is_empty()
        );
        assert!(t.on_hook(1, init(99, "db1", false), owner).is_empty());
        assert!(
            t.on_hook(2, finished(99, 0), owner).is_empty(),
            "the precmd of the bootstrap"
        );
        assert!(t.on_hook(2, precmd(99, "/home/alice"), owner).is_empty());
        let ev = marks(t.on_hook(3, preexec(99, "systemctl status app"), owner));
        assert_eq!(
            kinds(&ev),
            ["shell:alice@db1:Ssh", "cmd:0:1:systemctl status app:/home/alice"]
        );
        let TermEvent::Cmd(c) = &ev[1] else { panic!() };
        assert_eq!(c.extra.get("src").and_then(|v| v.as_str()), Some("term"));
        assert_eq!((c.user.as_str(), c.host.as_str()), ("alice", "db1"));
        assert_eq!(kinds(&t.on_hook(4, finished(99, 3), owner)), ["done:0:1:3"]);
        t.on_hook(4, precmd(99, "/srv"), owner);
        assert_eq!(kinds(&t.on_hook(5, preexec(99, "ls"), owner)), ["cmd:0:2:ls:/srv"]);
    }

    #[test]
    fn a_shell_with_the_plugin_is_left_alone() {
        let mut t = TermSessions::default();
        t.on_hook(0, init(5, "box", false), None);
        t.on_native(5);
        assert!(marks(t.on_hook(1, preexec(5, "ls"), None)).is_empty());
        assert!(t.on_hook(2, finished(5, 0), None).is_empty());
        // Announced before any hook of that session was seen.
        t.on_native(6);
        assert!(t.on_hook(3, preexec(6, "ls"), None).is_empty());
        assert!(!t.pasting(3));
    }

    #[test]
    fn hooks_of_unknown_sessions_are_ignored() {
        let mut t = TermSessions::default();
        assert!(t.on_hook(0, preexec(1, "ls"), None).is_empty());
        assert!(t.on_hook(0, finished(1, 0), None).is_empty());
    }

    #[test]
    fn helper_commands_are_no_commands() {
        let mut t = TermSessions::default();
        t.on_hook(0, init(5, "box", true), None);
        assert!(
            t.on_hook(1, preexec(5, " warp_run_generator_command 3 'git status'"), None)
                .is_empty()
        );
        assert!(t.on_hook(2, finished(5, 0), None).is_empty());
        t.on_hook(
            2,
            TermHook::Precmd {
                session: 5,
                cwd: String::new(),
                in_band: true,
            },
            None,
        );
        assert_eq!(
            kinds(&t.on_hook(3, preexec(5, "pwd"), None)),
            ["shell:alice@box:Subshell", "cmd:0:1:pwd:"]
        );
    }

    fn bash(session: u64, host: &str) -> TermHook {
        TermHook::InitShell {
            session,
            shell: "bash".into(),
            user: "alice".into(),
            host: host.into(),
            subshell: false,
        }
    }

    /// bash reports `$BASH_COMMAND`: the first simple command of the line.
    #[test]
    fn the_line_of_a_bash_command_is_the_one_the_terminal_submitted() {
        let mut t = TermSessions::default();
        t.on_hook(0, bash(9, "db1"), None);
        t.on_hook(1, finished(9, 0), None);
        t.on_typed(b"\x1bi");
        t.on_typed(b"\x10\x1b[200~cd /tmp && ");
        t.on_typed(b"make\x1b[201~\n");
        assert_eq!(
            kinds(&t.on_hook(2, preexec(9, "cd /tmp"), None))[1],
            "cmd:0:1:cd /tmp && make:"
        );
        // Used once: the next command without a submission keeps what the shell reports.
        assert_eq!(kinds(&t.on_hook(3, preexec(9, "ls -l"), None)), ["cmd:0:2:ls -l:"]);
        // No bracketed paste (an old bash), and an alias the shell expanded.
        t.on_typed(b"\x10ll\n");
        assert_eq!(kinds(&t.on_hook(4, preexec(9, "ls -l --color"), None)), ["cmd:0:3:ll:"]);
        // A leading space hides the line although bash never reports it.
        t.on_typed(b"\x10\x1b[200~ export TOKEN=x\x1b[201~\n");
        assert_eq!(kinds(&t.on_hook(5, preexec(9, "export TOKEN=x"), None)), ["skip:0"]);
        t.on_hook(6, finished(9, 0), None);

        // Not a submission: typed before the last prompt, into a program, or not plain.
        t.on_typed(b"\x10\x1b[200~old line\x1b[201~\n");
        t.on_hook(7, finished(9, 0), None);
        assert_eq!(kinds(&t.on_hook(8, preexec(9, "true"), None)), ["cmd:0:4:true:"]);
        for typed in [
            &b"\x10\x1b[200~unfinished"[..],
            b"\x10\x1b[200~a\x1b[201~\nmore",
            b"\x10x\x1b[Ay\n",
            b"\x10\x1b[200~a\x1b[201~trailing\n",
            b"\x10 \n",
            b"no start\n",
        ] {
            t.on_hook(9, finished(9, 0), None);
            t.on_typed(typed);
            let ev = kinds(&t.on_hook(10, preexec(9, "true"), None));
            assert!(ev[0].ends_with(":true:"), "{typed:?}: {ev:?}");
        }
        t.on_hook(11, finished(9, 0), None);
        t.on_typed(&[&[SUBMIT_START][..], &vec![b'x'; SUBMIT_MAX + 1], b"\n"].concat());
        assert!(kinds(&t.on_hook(12, preexec(9, "true"), None))[0].ends_with(":true:"));
    }

    /// zsh reports the whole line itself, exactly.
    #[test]
    fn a_zsh_command_keeps_the_line_its_shell_reports() {
        let mut t = TermSessions::default();
        t.on_hook(0, init(9, "db1", false), None);
        t.on_typed(b"\x10\x1b[200~something else\x1b[201~\n");
        assert_eq!(kinds(&t.on_hook(1, preexec(9, "ls"), None))[1], "cmd:0:1:ls:");
    }

    #[test]
    fn a_command_after_a_space_is_hidden() {
        let mut t = TermSessions::default();
        t.on_hook(0, init(9, "db1", false), None);
        let ev = t.on_hook(1, preexec(9, " export TOKEN=secret"), None);
        assert!(
            matches!(&ev[..], [TermEvent::Skip(s)] if s.sh >= TERM_SH_BASE),
            "{ev:?}"
        );
        assert!(t.on_hook(2, finished(9, 0), None).is_empty());
        // The next command is the shell's first.
        let ev = marks(t.on_hook(3, preexec(9, "ls"), None));
        assert!(
            matches!(&ev[..], [TermEvent::Shell(_), TermEvent::Cmd(c)] if c.n == 1),
            "{ev:?}"
        );
    }

    #[test]
    fn the_paste_window_spans_init_to_the_first_prompt() {
        let mut t = TermSessions::default();
        assert!(!t.pasting(0));
        t.on_hook(10, init(5, "box", false), None);
        assert!(t.pasting(11));
        t.on_hook(12, finished(5, 0), None);
        assert!(!t.pasting(13));

        // A shell that dies in the middle does not keep the window open.
        t.on_hook(20, init(6, "box", false), None);
        assert!(t.pasting(20 + PASTE_MAX_US));
        assert!(!t.pasting(21 + PASTE_MAX_US));
        t.on_hook(30, init(7, "box", false), None);
        t.paste_dropped(PASTE_MAX_BYTES as usize + 1);
        assert!(!t.pasting(31));
    }

    #[test]
    fn shells_end_with_the_command_they_appeared_in() {
        let mut t = TermSessions::default();
        t.on_hook(0, init(1, "box", false), None);
        t.on_hook(1, init(99, "db1", false), Some((10, 3)));
        t.on_cmd_closed((10, 2));
        assert_eq!(kinds(&t.on_hook(2, preexec(99, "ls"), None)).len(), 2);
        t.on_cmd_closed((10, 3));
        assert!(t.on_hook(3, preexec(99, "ls"), None).is_empty(), "gone with `ssh db1`");
        assert_eq!(
            kinds(&t.on_hook(4, preexec(1, "ls"), None)).len(),
            2,
            "the local shell stays"
        );

        t.on_hook(5, init(77, "db2", false), None);
        t.on_hook(6, TermHook::ExitShell { session: 77 }, None);
        assert!(t.on_hook(7, preexec(77, "ls"), None).is_empty());
    }

    #[test]
    fn a_new_init_restarts_the_session_and_the_table_is_bounded() {
        let mut t = TermSessions::default();
        t.on_hook(0, init(5, "a", false), None);
        t.on_hook(1, preexec(5, "one"), None);
        t.on_hook(2, init(5, "b", true), None);
        assert_eq!(
            kinds(&t.on_hook(3, preexec(5, "two"), None)),
            ["shell:alice@b:Subshell", "cmd:1:1:two:"]
        );
        for id in 100..(100 + 2 * MAX_SESSIONS as u64) {
            t.on_hook(4, init(id, "x", false), None);
        }
        assert_eq!(t.sessions.len(), MAX_SESSIONS);
        assert!(t.on_hook(5, preexec(5, "three"), None).is_empty());
    }

    #[test]
    fn overlong_commands_are_cut() {
        let mut t = TermSessions::default();
        t.on_hook(0, init(5, "a", false), None);
        let ev = marks(t.on_hook(1, preexec(5, &"x".repeat(100_000)), None));
        let TermEvent::Cmd(c) = &ev[1] else { panic!() };
        assert!(c.trunc && c.typed.len() <= cinelog_proto::MAX_COMMAND_TEXT);
    }
}
