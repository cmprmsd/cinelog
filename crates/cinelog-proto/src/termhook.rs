//! Shell hooks of block terminals (`docs/PROTOCOL.md` §9).
//!
//! ZischT and Warp bootstrap every shell they show blocks for, local or behind `ssh`, with a
//! script that reports each prompt and command in-band. cinelog reads those reports from the
//! output it records: they are what makes a command on a remote host, where nothing of
//! cinelog runs, a command of its own in the recording.
//!
//! [`TermHookScanner`] sits on the *recording* path only. The terminal gets every byte
//! unchanged and undelayed; the scanner decides what of it is written to the cast: text
//! stays, a hook becomes a [`TermHook`], and the output of the terminal's in-band helper
//! commands is dropped.
//!
//! ```text
//! ESC P $ d <hex of JSON> ST            a hook (DCS; ST = ESC \ or 0x9c)
//! ESC P $ f <JSON> ST                   a hook, JSON as is
//! ESC ] 9278 ; d ; <hex of JSON> ST     a hook (OSC; ST = BEL or ESC \)
//! ESC ] 9278 ; f ; <JSON> ST            a hook, JSON as is
//! ESC ] 9277 ; A ST … ESC ] 9277 ; B ST output of an in-band helper command
//! ESC ] 9279 ST                         "reset grid" after a hook (ConPTY)
//! ```
//!
//! The JSON is `{"hook": <name>, "value": {…}}`.

use std::ops::Range;

use memchr::memchr;
use serde_json::Value;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const C1_ST: u8 = 0x9c;

/// Longest hook held back. `Bootstrapped` lists every function, alias and exported variable
/// of the shell, hex-encoded.
pub const MAX_TERM_HOOK: usize = 8 << 20;
/// Longest output of one in-band helper command that is dropped unseen.
pub const MAX_TERM_GENERATOR: usize = 8 << 20;

/// One hook, reduced to what a recorder uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermHook {
    /// A shell asks for its bootstrap script: the terminal types the script next.
    InitShell {
        session: u64,
        shell: String,
        user: String,
        host: String,
        subshell: bool,
    },
    /// The terminal's ssh wrapper is about to start the remote shell `remote_session`.
    Ssh {
        session: u64,
        remote_session: u64,
        remote_shell: String,
    },
    /// preexec: `command` starts.
    Preexec { session: u64, command: String },
    /// precmd, first half: the command (if any) ended with `exit`.
    CommandFinished { session: u64, exit: i32 },
    /// precmd, second half. `in_band`: it follows one of the terminal's helper commands.
    Precmd { session: u64, cwd: String, in_band: bool },
    /// The bootstrap script ran to its end.
    Bootstrapped { session: u64 },
    /// A remote shell exits.
    ExitShell { session: u64 },
    /// Any other hook, and any that does not parse: protocol traffic all the same.
    Other,
}

impl TermHook {
    /// Parses the JSON of one hook. Never fails: what it cannot read is [`TermHook::Other`].
    pub fn from_json(json: &[u8]) -> Self {
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(json) else {
            return Self::Other;
        };
        let Some(name) = map.get("hook").and_then(Value::as_str) else {
            return Self::Other;
        };
        let empty = Value::Null;
        let v = map.get("value").unwrap_or(&empty);
        let text = |key: &str| v.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
        let Some(session) = v.get("session_id").and_then(Value::as_u64) else {
            return Self::Other;
        };
        match name {
            "InitShell" => Self::InitShell {
                session,
                shell: text("shell"),
                user: text("user"),
                host: text("hostname"),
                subshell: v.get("is_subshell").and_then(Value::as_bool).unwrap_or(false),
            },
            "SSH" => match v.get("remote_session_id").and_then(Value::as_u64) {
                Some(remote_session) if remote_session != 0 => Self::Ssh {
                    session,
                    remote_session,
                    remote_shell: text("remote_shell"),
                },
                _ => Self::Other,
            },
            "Preexec" => Self::Preexec {
                session,
                command: text("command"),
            },
            "CommandFinished" => Self::CommandFinished {
                session,
                exit: v
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .and_then(|c| i32::try_from(c).ok())
                    .unwrap_or(0),
            },
            "Precmd" => Self::Precmd {
                session,
                cwd: text("pwd"),
                in_band: v
                    .get("is_after_in_band_command")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            "Bootstrapped" => Self::Bootstrapped { session },
            "ExitShell" => Self::ExitShell { session },
            _ => Self::Other,
        }
    }
}

/// What the scanner makes of the output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermPiece {
    /// Output to record.
    Text(Vec<u8>),
    /// A hook, and where its sequence stood in the stream: byte offsets counted over
    /// everything fed so far, from its ESC to the end of its terminator.
    Hook(TermHook, Range<u64>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Payload {
    Hex,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intro {
    /// `ESC P $`
    Dcs,
    /// `ESC ] 9 2 7`
    Osc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    /// ESC seen.
    Esc,
    /// `n` bytes of the introducer after ESC matched.
    DcsIntro(usize),
    OscIntro(usize),
    /// `ESC ] 9 2 7` and one more digit: which OSC it is.
    OscCode(u8),
    /// `ESC ] 9278 ;` read, expecting the payload kind.
    HookKind,
    /// `ESC ] 9278 ; <kind>` read, expecting `;`.
    HookSep(Payload),
    /// Reading the payload of a hook; `start` is its offset in `held`.
    HookPayload {
        intro: Intro,
        kind: Payload,
        start: usize,
        esc: bool,
    },
    /// `ESC ] 9277 ;` read, expecting `A` or `B`.
    GenKind,
    /// `ESC ] 9277 ; <A|B>` or `ESC ] 9279` read, expecting the terminator; `open`: what the
    /// sequence does to the generator state (`None`: nothing).
    Tail {
        open: Option<bool>,
        esc: bool,
    },
}

const DCS_INTRO: &[u8] = b"P$";
const OSC_INTRO: &[u8] = b"]927";

/// The streaming scanner. Its result does not depend on how the input is split into
/// [`feed`](Self::feed) calls.
#[derive(Debug, Clone)]
pub struct TermHookScanner {
    state: State,
    /// Bytes of the current candidate sequence, starting with its ESC.
    held: Vec<u8>,
    /// Inside the output of an in-band helper command: text is dropped.
    generator: bool,
    generator_bytes: usize,
    hooks: u64,
    /// Bytes taken by earlier `feed` calls.
    fed: u64,
    /// Stream offset of the byte being looked at, and of the ESC that starts `held`.
    at: u64,
    held_at: u64,
}

impl Default for TermHookScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl TermHookScanner {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            held: Vec::new(),
            generator: false,
            generator_bytes: 0,
            hooks: 0,
            fed: 0,
            at: 0,
            held_at: 0,
        }
    }

    /// Bytes fed so far.
    pub fn fed(&self) -> u64 {
        self.fed
    }

    /// Number of hooks found so far.
    pub fn hooks(&self) -> u64 {
        self.hooks
    }

    /// Bytes held back: a sequence that may still become a hook.
    pub fn held_len(&self) -> usize {
        self.held.len()
    }

    fn text(&mut self, bytes: &[u8], out: &mut Vec<TermPiece>) {
        if bytes.is_empty() {
            return;
        }
        if self.generator {
            self.generator_bytes += bytes.len();
            if self.generator_bytes <= MAX_TERM_GENERATOR {
                return;
            }
            // No helper command prints this much: the end marker was lost.
            self.generator = false;
        }
        match out.last_mut() {
            Some(TermPiece::Text(t)) => t.extend_from_slice(bytes),
            _ => out.push(TermPiece::Text(bytes.to_vec())),
        }
    }

    /// The held bytes are ordinary output after all.
    fn release(&mut self, out: &mut Vec<TermPiece>) {
        let held = std::mem::take(&mut self.held);
        self.text(&held, out);
        self.state = State::Ground;
    }

    fn hook(&mut self, kind: Payload, start: usize, out: &mut Vec<TermPiece>) {
        let payload = &self.held[start..];
        let hook = match kind {
            Payload::Json => TermHook::from_json(payload),
            Payload::Hex => match decode_hex(payload) {
                Some(json) => TermHook::from_json(&json),
                None => TermHook::Other,
            },
        };
        self.hooks += 1;
        self.held.clear();
        self.state = State::Ground;
        out.push(TermPiece::Hook(hook, self.held_at..self.at + 1));
    }

    /// Feeds one byte in a state other than `Ground`. `false`: the byte was not consumed
    /// and is fed again (the scanner is back in `Ground`).
    fn step(&mut self, b: u8, out: &mut Vec<TermPiece>) -> bool {
        match self.state {
            State::Ground => unreachable!("handled by feed"),
            State::Esc => match b {
                b'P' => self.push(b, State::DcsIntro(1)),
                b']' => self.push(b, State::OscIntro(1)),
                _ => return self.reject(out),
            },
            State::DcsIntro(n) => {
                if n < DCS_INTRO.len() {
                    if b != DCS_INTRO[n] {
                        return self.reject(out);
                    }
                    self.push(b, State::DcsIntro(n + 1));
                } else {
                    let kind = match b {
                        b'd' => Payload::Hex,
                        b'f' => Payload::Json,
                        _ => return self.reject(out),
                    };
                    self.held.push(b);
                    self.state = State::HookPayload {
                        intro: Intro::Dcs,
                        kind,
                        start: self.held.len(),
                        esc: false,
                    };
                }
            }
            State::OscIntro(n) => {
                if n < OSC_INTRO.len() {
                    if b != OSC_INTRO[n] {
                        return self.reject(out);
                    }
                    self.push(b, State::OscIntro(n + 1));
                } else if matches!(b, b'7'..=b'9') {
                    self.push(b, State::OscCode(b));
                } else {
                    return self.reject(out);
                }
            }
            State::OscCode(code) => match (code, b) {
                (b'8', b';') => self.push(b, State::HookKind),
                (b'7', b';') => self.push(b, State::GenKind),
                (b'9', BEL) => {
                    self.held.clear();
                    self.state = State::Ground;
                }
                (b'9', ESC) => self.push(b, State::Tail { open: None, esc: true }),
                _ => return self.reject(out),
            },
            State::HookKind => match b {
                b'd' => self.push(b, State::HookSep(Payload::Hex)),
                b'f' => self.push(b, State::HookSep(Payload::Json)),
                _ => return self.reject(out),
            },
            State::HookSep(kind) => {
                if b != b';' {
                    return self.reject(out);
                }
                self.held.push(b);
                self.state = State::HookPayload {
                    intro: Intro::Osc,
                    kind,
                    start: self.held.len(),
                    esc: false,
                };
            }
            State::HookPayload {
                intro,
                kind,
                start,
                esc,
            } => {
                if esc {
                    if b != b'\\' {
                        return self.reject_at_esc(out);
                    }
                    self.held.pop();
                    self.hook(kind, start, out);
                    return true;
                }
                let done = match intro {
                    Intro::Dcs => b == C1_ST && kind == Payload::Hex,
                    Intro::Osc => b == BEL,
                };
                if done {
                    self.hook(kind, start, out);
                    return true;
                }
                let ok = match kind {
                    Payload::Hex => b.is_ascii_hexdigit(),
                    // JSON as is: no control characters, they would end the sequence.
                    Payload::Json => b >= 0x20 && b != 0x7f,
                };
                if b == ESC {
                    self.held.push(b);
                    self.state = State::HookPayload {
                        intro,
                        kind,
                        start,
                        esc: true,
                    };
                } else if ok && self.held.len() - start < MAX_TERM_HOOK {
                    self.held.push(b);
                } else {
                    return self.reject(out);
                }
            }
            State::GenKind => match b {
                b'A' => self.push(
                    b,
                    State::Tail {
                        open: Some(true),
                        esc: false,
                    },
                ),
                b'B' => self.push(
                    b,
                    State::Tail {
                        open: Some(false),
                        esc: false,
                    },
                ),
                _ => return self.reject(out),
            },
            State::Tail { open, esc } => {
                let end = if esc { b == b'\\' } else { b == BEL };
                if end {
                    self.held.clear();
                    self.state = State::Ground;
                    if let Some(open) = open {
                        self.generator = open;
                        self.generator_bytes = 0;
                    }
                } else if !esc && b == ESC {
                    self.push(b, State::Tail { open, esc: true });
                } else if esc {
                    return self.reject_at_esc(out);
                } else {
                    return self.reject(out);
                }
            }
        }
        true
    }

    fn push(&mut self, b: u8, next: State) {
        self.held.push(b);
        self.state = next;
    }

    fn reject(&mut self, out: &mut Vec<TermPiece>) -> bool {
        self.release(out);
        false
    }

    /// Like [`Self::reject`] when the last held byte is an ESC that did not become ST: it
    /// may start the next sequence, so it stays held as a new candidate.
    fn reject_at_esc(&mut self, out: &mut Vec<TermPiece>) -> bool {
        self.held.pop();
        self.release(out);
        self.held.push(ESC);
        self.held_at = self.at - 1;
        self.state = State::Esc;
        false
    }

    /// Scans `input` and appends what it holds to `out`, in order.
    pub fn feed(&mut self, input: &[u8], out: &mut Vec<TermPiece>) {
        let base = self.fed;
        self.fed += input.len() as u64;
        let mut i = 0;
        while i < input.len() {
            if self.state == State::Ground {
                let rest = &input[i..];
                match memchr(ESC, rest) {
                    None => {
                        self.text(rest, out);
                        return;
                    }
                    Some(k) => {
                        self.text(&rest[..k], out);
                        self.held_at = base + (i + k) as u64;
                        i += k + 1;
                        self.held.push(ESC);
                        self.state = State::Esc;
                    }
                }
                continue;
            }
            self.at = base + i as u64;
            if self.step(input[i], out) {
                i += 1;
            }
        }
    }

    /// Releases held-back bytes as text (end of the stream, or the stream went quiet in
    /// the middle of a sequence). The scanner stays usable.
    pub fn flush(&mut self, out: &mut Vec<TermPiece>) {
        if !self.held.is_empty() {
            self.release(out);
        }
    }
}

fn decode_hex(hex: &[u8]) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = Vec::with_capacity(hex.len() / 2);
    let mut digits = hex.iter();
    while let (Some(&hi), Some(&lo)) = (digits.next(), digits.next()) {
        out.push(nibble(hi)? << 4 | nibble(lo)?);
    }
    Some(out)
}

/// The terminal's in-band helper commands: typed into the shell by the terminal, never by
/// the user, so they are no commands of the recording.
pub fn is_term_helper_command(command: &str) -> bool {
    command.trim_start().starts_with("warp_run_generator_command")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> String {
        s.bytes().map(|b| format!("{b:02x}")).collect()
    }

    fn dcs(json: &str) -> Vec<u8> {
        format!("\x1bP$d{}\x1b\\", hex(json)).into_bytes()
    }

    fn osc(json: &str) -> Vec<u8> {
        format!("\x1b]9278;d;{}\x07", hex(json)).into_bytes()
    }

    fn scan(input: &[u8]) -> Vec<TermPiece> {
        let mut s = TermHookScanner::new();
        let mut out = Vec::new();
        s.feed(input, &mut out);
        s.flush(&mut out);
        out
    }

    fn text(s: &str) -> TermPiece {
        TermPiece::Text(s.as_bytes().to_vec())
    }

    const PREEXEC: &str = r#"{"hook": "Preexec", "value": {"command": "ls -la \"x\"", "session_id": 42}}"#;

    #[test]
    fn hooks_are_cut_out_of_the_text() {
        let mut input = b"before".to_vec();
        input.extend(dcs(PREEXEC));
        input.extend(b"after");
        assert_eq!(
            scan(&input),
            [
                text("before"),
                TermPiece::Hook(
                    TermHook::Preexec {
                        session: 42,
                        command: "ls -la \"x\"".into()
                    },
                    6..6 + dcs(PREEXEC).len() as u64
                ),
                text("after"),
            ]
        );
    }

    #[test]
    fn every_framing_is_read() {
        let finished =
            r#"{"hook": "CommandFinished", "value": {"exit_code": 3, "next_block_id": "precmd-7-1", "session_id": 7}}"#;
        // The whole input is the hook, in each framing.
        let is_hook = |input: &[u8]| {
            let want = TermPiece::Hook(TermHook::CommandFinished { session: 7, exit: 3 }, 0..input.len() as u64);
            assert_eq!(scan(input), [want], "{}", String::from_utf8_lossy(input));
        };
        is_hook(&dcs(finished));
        is_hook(&osc(finished));
        // C1 ST as a single byte, as the shell prints it.
        let mut c1 = format!("\x1bP$d{}", hex(finished)).into_bytes();
        c1.push(0x9c);
        is_hook(&c1);
        is_hook(format!("\x1b]9278;d;{}\x1b\\", hex(finished)).as_bytes());
        is_hook(format!("\x1b]9278;f;{finished}\x07").as_bytes());
        is_hook(format!("\x1bP$f{finished}\x1b\\").as_bytes());
    }

    #[test]
    fn the_hooks_a_recorder_uses() {
        let one = |json: &str| match scan(&dcs(json)).pop() {
            Some(TermPiece::Hook(h, _)) => h,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            one(
                r#"{"hook": "InitShell", "value": {"session_id": 1234567890123456789, "shell": "zsh", "user": "alice", "hostname": "db1"}}"#
            ),
            TermHook::InitShell {
                session: 1234567890123456789,
                shell: "zsh".into(),
                user: "alice".into(),
                host: "db1".into(),
                subshell: false
            }
        );
        assert_eq!(
            one(
                r#"{"hook": "InitShell", "value": {"session_id": 5, "shell": "bash", "user": "root", "hostname": "box", "is_subshell": true, "wsl_name": ""}}"#
            ),
            TermHook::InitShell {
                session: 5,
                shell: "bash".into(),
                user: "root".into(),
                host: "box".into(),
                subshell: true
            }
        );
        assert_eq!(
            one(
                r#"{"hook": "SSH", "value": {"socket_path": "/x/1", "remote_shell": "zsh", "session_id": 1, "remote_session_id": 99, "external_control_master": false}}"#
            ),
            TermHook::Ssh {
                session: 1,
                remote_session: 99,
                remote_shell: "zsh".into()
            }
        );
        assert_eq!(
            one(r#"{"hook": "SSH", "value": {"remote_shell": "zsh", "session_id": 1, "remote_session_id": 0}}"#),
            TermHook::Other,
            "0 is no session"
        );
        assert_eq!(
            one(
                "{\"hook\": \"Precmd\", \"value\": {\n \"exit_code\": 0,\n \"pwd\": \"/srv/app\",\n \"session_id\": 9\n }}"
            ),
            TermHook::Precmd {
                session: 9,
                cwd: "/srv/app".into(),
                in_band: false
            }
        );
        assert_eq!(
            one(r#"{"hook": "Precmd", "value": {"pwd": "", "session_id": 9, "is_after_in_band_command": true}}"#),
            TermHook::Precmd {
                session: 9,
                cwd: String::new(),
                in_band: true
            }
        );
        assert_eq!(
            one(r#"{"hook": "Bootstrapped", "value": {"histfile": "/h", "session_id": 9, "shell": "zsh"}}"#),
            TermHook::Bootstrapped { session: 9 }
        );
        assert_eq!(
            one(r#"{"hook": "ExitShell", "value": {"session_id": 9}}"#),
            TermHook::ExitShell { session: 9 }
        );
        assert_eq!(
            one(r#"{ "hook": "InputBuffer", "value": { "buffer": "ls", "session_id": 9 } }"#),
            TermHook::Other
        );
        assert_eq!(one(r#"{"hook": "ClearOnNextBlock"}"#), TermHook::Other);
        assert_eq!(one("not json"), TermHook::Other);
    }

    #[test]
    fn the_result_does_not_depend_on_the_split() {
        let mut input = b"a\x1b[31mred\x1b[0m".to_vec();
        input.extend(dcs(PREEXEC));
        input.extend(b"out\x1b]9277;A\x0712;abcdef\x1b]9277;B\x07\x1b]9279\x07");
        input.extend(osc(
            r#"{"hook": "CommandFinished", "value": {"exit_code": 0, "session_id": 42}}"#,
        ));
        input.extend(b"\x1bP$x not ours \x1b\\ tail \x1b");
        let whole = scan(&input);
        assert_eq!(whole.len(), 5, "{whole:?}");
        for cut in 0..=input.len() {
            let mut s = TermHookScanner::new();
            let mut out = Vec::new();
            s.feed(&input[..cut], &mut out);
            s.feed(&input[cut..], &mut out);
            s.flush(&mut out);
            // Text pieces may be split differently; their concatenation may not.
            assert_eq!(merge(out), merge(whole.clone()), "cut at {cut}");
        }
    }

    fn merge(pieces: Vec<TermPiece>) -> Vec<TermPiece> {
        let mut out: Vec<TermPiece> = Vec::new();
        for p in pieces {
            match (out.last_mut(), p) {
                (Some(TermPiece::Text(a)), TermPiece::Text(b)) => a.extend(b),
                (_, p) => out.push(p),
            }
        }
        out
    }

    #[test]
    fn other_sequences_pass_through_unchanged() {
        for s in [
            "\x1b[1;32mok\x1b[0m",
            "\x1b]0;title\x07",
            "\x1b]133;A\x07",
            "\x1b]9270;x\x07",
            "\x1b]92780;d;00\x07",
            "\x1bP1$r0m\x1b\\",
            "\x1bP$q\"p\x1b\\",
            "\x1bP$dnot hex\x1b\\",
            "\x1bP$d41\x07",
            "\x1b]9278;x;41\x07",
            "\x1b]9277;C\x07",
            "plain \x1b",
            "\x1b\x1b\x1b]9278",
        ] {
            assert_eq!(scan(s.as_bytes()), [text(s)], "{s:?}");
        }
    }

    #[test]
    fn a_broken_hook_is_text_and_the_next_one_is_found() {
        let mut input = b"\x1bP$d4142".to_vec();
        input.extend(dcs(PREEXEC));
        let out = scan(&input);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0], text("\x1bP$d4142"));
        assert!(matches!(out[1], TermPiece::Hook(TermHook::Preexec { .. }, _)));
    }

    #[test]
    fn helper_output_is_dropped() {
        let out = scan(b"a\x1b]9277;A\x0730;3132333b6f75747075743b30\x1b]9277;B\x07b");
        assert_eq!(out, [text("ab")]);
        // An end marker without a start is dropped too and changes nothing.
        assert_eq!(scan(b"a\x1b]9277;B\x07b"), [text("ab")]);
    }

    #[test]
    fn helper_output_without_an_end_does_not_swallow_the_session() {
        let mut s = TermHookScanner::new();
        let mut out = Vec::new();
        s.feed(b"\x1b]9277;A\x07", &mut out);
        let block = vec![b'x'; 1 << 20];
        for _ in 0..(MAX_TERM_GENERATOR >> 20) {
            s.feed(&block, &mut out);
        }
        assert!(out.is_empty());
        s.feed(b"visible again", &mut out);
        assert_eq!(out, [text("visible again")]);
    }

    #[test]
    fn an_oversized_hook_is_released_as_text() {
        let mut s = TermHookScanner::new();
        let mut out = Vec::new();
        s.feed(b"\x1bP$d", &mut out);
        let block = vec![b'a'; 1 << 20];
        for _ in 0..=(MAX_TERM_HOOK >> 20) {
            s.feed(&block, &mut out);
        }
        assert_eq!(s.held_len(), 0);
        let bytes: usize = out
            .iter()
            .map(|p| match p {
                TermPiece::Text(t) => t.len(),
                TermPiece::Hook(..) => panic!("no hook"),
            })
            .sum();
        assert_eq!(bytes, 4 + MAX_TERM_HOOK + (1 << 20));
    }

    #[test]
    fn helper_commands() {
        assert!(is_term_helper_command(" warp_run_generator_command 12 'git status'"));
        assert!(is_term_helper_command(
            "warp_run_generator_command_native_completions 6c73"
        ));
        assert!(!is_term_helper_command("echo warp_run_generator_command"));
    }
}
