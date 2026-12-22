//! The loop that reads the shell's output and writes its input.
//!
//! It is `alacritty_terminal`'s own `EventLoop` (Apache-2.0 / MIT) with one addition: the bytes pass through a [`Scanner`]
//! before they reach the parser. The scanner lifts out the two kinds of sequences that the parser ignores and Term wants:
//! the shell's marks of where a prompt, a command and its output begin and end (OSC 133), and pictures (the kitty graphics
//! protocol, APC `G`). They are handed over in order with the text, at the moment the cursor is where they belong.

use alacritty_terminal::event::{Event, EventListener, OnResize};
use alacritty_terminal::event_loop::Msg;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
use alacritty_terminal::tty::{self, EventedPty};
use alacritty_terminal::vte::ansi;
use polling::{Event as PollingEvent, Events, PollMode, Poller};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::num::NonZeroUsize;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::Instant;

/// The tokens the pty registers itself under (alacritty_terminal's own, which it does not export).
const PTY_READ_WRITE_TOKEN: usize = 0;
const PTY_CHILD_EVENT_TOKEN: usize = 1;
/// Most bytes read before the terminal is brought up to date.
const READ_BUFFER_SIZE: usize = 0x10_0000;
/// Most bytes read while the terminal is locked.
const MAX_LOCKED_READ: usize = u16::MAX as usize;
/// A picture sequence larger than this is dropped (a screen-sized PNG is a few MiB).
const MAX_APC: usize = 64 << 20;
/// An operating-system command longer than this is not one of ours: it goes to the parser as it is.
const MAX_OSC: usize = 8192;

// ------------------------------------------------------------------ the scanner

/// What the scanner makes of the shell's output.
#[derive(Debug, PartialEq)]
pub enum Item<'a> {
    /// ordinary output (and every sequence Term has no use for): for the parser
    Bytes(&'a [u8]),
    /// the text of an OSC that Term reads (`133;...`, `1337;...`, `7;...`), without the introducer and the terminator
    Osc(Vec<u8>),
    /// a kitty graphics command (`G...`), without the introducer and the terminator
    Apc(Vec<u8>),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum St {
    Ground,
    /// an escape was seen: the next byte says what it begins (held back until then)
    Esc,
    Osc,
    /// an escape inside an OSC: `\` ends it
    OscEsc,
    Apc,
    ApcEsc,
}

/// Splits the output into text and the sequences Term reads. It keeps its place between reads, so a sequence cut in two
/// by the pipe is put together again.
#[derive(Debug)]
pub struct Scanner {
    state: St,
    buf: Vec<u8>,
    /// the OSC that is being read ended with BEL (so it is passed on with the same ending)
    bel: bool,
}

impl Default for Scanner {
    fn default() -> Scanner {
        Scanner { state: St::Ground, buf: Vec::new(), bel: false }
    }
}

/// Whether the parser has no use for this OSC but Term has.
fn ours(body: &[u8]) -> bool {
    body.starts_with(b"133;") || body.starts_with(b"1337;") || body.starts_with(b"7;")
}

impl Scanner {
    pub fn process<'a>(&mut self, input: &'a [u8], mut out: impl FnMut(Item<'_>)) {
        let mut i = 0;
        // the start of the run of plain bytes that has not been handed on yet
        let mut run = 0;
        while i < input.len() {
            let b = input[i];
            match self.state {
                St::Ground => {
                    if b == 0x1b {
                        if run < i {
                            out(Item::Bytes(&input[run..i]));
                        }
                        self.state = St::Esc;
                    }
                    i += 1;
                    if self.state == St::Ground {
                        continue;
                    }
                    run = i;
                }
                St::Esc => match b {
                    b']' => {
                        self.state = St::Osc;
                        self.buf.clear();
                        i += 1;
                        run = i;
                    }
                    b'_' => {
                        self.state = St::Apc;
                        self.buf.clear();
                        i += 1;
                        run = i;
                    }
                    _ => {
                        // not ours: the held escape goes on, and this byte is read afresh
                        out(Item::Bytes(&[0x1b]));
                        self.state = St::Ground;
                        run = i;
                    }
                },
                St::Osc => {
                    i += 1;
                    match b {
                        0x07 => {
                            self.bel = true;
                            self.end_osc(&mut out);
                        }
                        0x1b => self.state = St::OscEsc,
                        _ => {
                            self.buf.push(b);
                            if self.buf.len() > MAX_OSC {
                                self.give_up_osc(&mut out);
                            }
                        }
                    }
                    run = i;
                }
                St::OscEsc => {
                    if b == b'\\' {
                        i += 1;
                        self.bel = false;
                        self.end_osc(&mut out);
                    } else {
                        // the OSC was broken off by a new sequence: what was read goes to the parser, this byte is read afresh
                        self.give_up_osc(&mut out);
                        out(Item::Bytes(&[0x1b]));
                    }
                    run = i;
                }
                St::Apc => {
                    i += 1;
                    if b == 0x1b {
                        self.state = St::ApcEsc;
                    } else if self.buf.len() < MAX_APC {
                        self.buf.push(b);
                    }
                    run = i;
                }
                St::ApcEsc => {
                    if b == b'\\' {
                        i += 1;
                        self.state = St::Ground;
                        if self.buf.first() == Some(&b'G') && self.buf.len() < MAX_APC {
                            out(Item::Apc(std::mem::take(&mut self.buf)));
                        }
                        self.buf.clear();
                    } else {
                        // broken off: dropped, and this byte is read afresh
                        self.state = St::Ground;
                        self.buf.clear();
                    }
                    run = i;
                }
            }
        }
        if self.state == St::Ground && run < input.len() {
            out(Item::Bytes(&input[run..]));
        }
    }

    fn end_osc(&mut self, out: &mut impl FnMut(Item<'_>)) {
        self.state = St::Ground;
        if ours(&self.buf) {
            out(Item::Osc(std::mem::take(&mut self.buf)));
        } else {
            // not ours: it goes to the parser as it came
            let mut raw = Vec::with_capacity(self.buf.len() + 4);
            raw.extend_from_slice(b"\x1b]");
            raw.extend_from_slice(&self.buf);
            raw.extend_from_slice(if self.bel { b"\x07" } else { b"\x1b\\" });
            out(Item::Bytes(&raw));
        }
        self.buf.clear();
    }

    /// An OSC that is too long or was broken off: the parser gets what was read, without an ending.
    fn give_up_osc(&mut self, out: &mut impl FnMut(Item<'_>)) {
        self.state = St::Ground;
        let mut raw = Vec::with_capacity(self.buf.len() + 2);
        raw.extend_from_slice(b"\x1b]");
        raw.extend_from_slice(&self.buf);
        out(Item::Bytes(&raw));
        self.buf.clear();
    }
}

// ------------------------------------------------------------------ what the scanner finds, kept for the program

/// What a mark of the shell says (OSC 133, "semantic prompts").
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MarkKind {
    /// `A`: a prompt begins
    Prompt,
    /// `B`: the prompt ends, the command is typed after it
    Command,
    /// `C`: the command was run, its output begins
    Output,
    /// `D`: the command ended with this code (when the shell says it)
    End(Option<i32>),
}

/// A mark and where it was made: the line counted from the top of the history, and the column.
#[derive(Clone, Copy, Debug)]
pub struct Mark {
    pub kind: MarkKind,
    pub line: i64,
    pub col: usize,
    pub at: Instant,
}

/// A picture command with the place the cursor was at when it came.
#[derive(Debug)]
pub struct Picture {
    pub line: i64,
    pub col: usize,
    pub body: Vec<u8>,
}

/// What the loop found, for the program to read: it is shared with the thread that reads the shell.
#[derive(Default, Debug)]
pub struct Found {
    pub marks: Vec<Mark>,
    pub pictures: Vec<Picture>,
    /// the folder the shell says it is in (OSC 7), as a path
    pub cwd: Option<String>,
    /// how many times something was added: the program repaints when it changes
    pub changes: u64,
}

pub type Shared = Arc<std::sync::Mutex<Found>>;

/// Most marks and pictures that are kept (the oldest go first).
const KEEP: usize = 4000;

impl Found {
    fn osc<U: EventListener>(&mut self, term: &Term<U>, body: &[u8]) {
        use alacritty_terminal::grid::Dimensions;
        let grid = term.grid();
        let cursor = grid.cursor.point;
        let (line, col) = (grid.history_size() as i64 + cursor.line.0 as i64, cursor.column.0);
        let text = String::from_utf8_lossy(body);
        if let Some(rest) = text.strip_prefix("133;") {
            let mut parts = rest.split(';');
            let kind = match parts.next() {
                Some("A") => MarkKind::Prompt,
                Some("B") => MarkKind::Command,
                Some("C") => MarkKind::Output,
                Some("D") => MarkKind::End(parts.next().and_then(|c| c.parse().ok())),
                _ => return,
            };
            self.marks.push(Mark { kind, line, col, at: Instant::now() });
            if self.marks.len() > KEEP {
                self.marks.drain(..self.marks.len() - KEEP);
            }
            self.changes += 1;
        } else if let Some(rest) = text.strip_prefix("7;") {
            // file://host/path
            if let Some(path) = rest.strip_prefix("file://").and_then(|r| r.find('/').map(|i| &r[i..])) {
                self.cwd = Some(percent_decode(path));
                self.changes += 1;
            }
        }
    }

    fn apc<U: EventListener>(&mut self, term: &Term<U>, body: Vec<u8>) {
        use alacritty_terminal::grid::Dimensions;
        let grid = term.grid();
        let cursor = grid.cursor.point;
        self.pictures.push(Picture { line: grid.history_size() as i64 + cursor.line.0 as i64, col: cursor.column.0, body });
        if self.pictures.len() > KEEP {
            self.pictures.drain(..self.pictures.len() - KEEP);
        }
        self.changes += 1;
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 3 <= b.len() {
            if let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ------------------------------------------------------------------ the loop

/// How to send the loop something: input for the shell, a new size, or the order to stop.
#[derive(Clone)]
pub struct LoopSender {
    sender: Sender<Msg>,
    poller: Arc<Poller>,
}

impl LoopSender {
    pub fn send(&self, msg: Msg) -> io::Result<()> {
        self.sender.send(msg).map_err(|_| io::Error::new(ErrorKind::BrokenPipe, "the loop has ended"))?;
        self.poller.notify()
    }
}

struct Writing {
    source: Cow<'static, [u8]>,
    written: usize,
}

#[derive(Default)]
struct State {
    write_list: VecDeque<Cow<'static, [u8]>>,
    writing: Option<Writing>,
    parser: ansi::Processor,
    scanner: Scanner,
}

impl State {
    fn ensure_next(&mut self) {
        if self.writing.is_none() {
            self.goto_next();
        }
    }
    fn goto_next(&mut self) {
        self.writing = self.write_list.pop_front().map(|source| Writing { source, written: 0 });
    }
    fn needs_write(&self) -> bool {
        self.writing.is_some() || !self.write_list.is_empty()
    }
}

struct PeekableReceiver<T> {
    rx: Receiver<T>,
    peeked: Option<T>,
}

impl<T> PeekableReceiver<T> {
    fn peek(&mut self) -> Option<&T> {
        if self.peeked.is_none() {
            self.peeked = self.rx.try_recv().ok();
        }
        self.peeked.as_ref()
    }

    fn recv(&mut self) -> Option<T> {
        if self.peeked.is_some() {
            self.peeked.take()
        } else {
            match self.rx.try_recv() {
                Err(TryRecvError::Disconnected) => None,
                res => res.ok(),
            }
        }
    }
}

pub struct PtyLoop<T: EventedPty, U: EventListener> {
    poll: Arc<Poller>,
    pty: T,
    rx: PeekableReceiver<Msg>,
    tx: Sender<Msg>,
    terminal: Arc<FairMutex<Term<U>>>,
    events: U,
    found: Shared,
}

impl<T, U> PtyLoop<T, U>
where
    T: EventedPty + OnResize + Send + 'static,
    U: EventListener + Send + 'static,
{
    pub fn new(terminal: Arc<FairMutex<Term<U>>>, events: U, pty: T, found: Shared) -> io::Result<PtyLoop<T, U>> {
        let (tx, rx) = mpsc::channel();
        let poll = Arc::new(Poller::new()?);
        Ok(PtyLoop { poll, pty, tx, rx: PeekableReceiver { rx, peeked: None }, terminal, events, found })
    }

    pub fn channel(&self) -> LoopSender {
        LoopSender { sender: self.tx.clone(), poller: self.poll.clone() }
    }

    fn drain_channel(&mut self, state: &mut State) -> bool {
        while let Some(msg) = self.rx.recv() {
            match msg {
                Msg::Input(input) => state.write_list.push_back(input),
                Msg::Resize(size) => self.pty.on_resize(size),
                Msg::Shutdown => return false,
            }
        }
        true
    }

    fn pty_read(&mut self, state: &mut State, buf: &mut [u8]) -> io::Result<()> {
        let mut unprocessed = 0;
        let mut processed = 0;
        // the next lock of the terminal is reserved for reading the shell
        let _lease = Some(self.terminal.lease());
        let mut terminal = None;
        loop {
            match self.pty.reader().read(&mut buf[unprocessed..]) {
                Ok(0) if unprocessed == 0 => break,
                Ok(got) => unprocessed += got,
                Err(err) => match err.kind() {
                    ErrorKind::Interrupted | ErrorKind::WouldBlock => {
                        if unprocessed == 0 {
                            break;
                        }
                    }
                    _ => return Err(err),
                },
            }
            let terminal = match &mut terminal {
                Some(t) => t,
                None => terminal.insert(match self.terminal.try_lock_unfair() {
                    None if unprocessed >= READ_BUFFER_SIZE => self.terminal.lock_unfair(),
                    None => continue,
                    Some(t) => t,
                }),
            };
            let State { parser, scanner, .. } = state;
            let mut found = self.found.lock().unwrap_or_else(|e| e.into_inner());
            scanner.process(&buf[..unprocessed], |item| match item {
                Item::Bytes(b) => parser.advance(&mut **terminal, b),
                Item::Osc(body) => found.osc(&**terminal, &body),
                Item::Apc(body) => found.apc(&**terminal, body),
            });
            drop(found);
            processed += unprocessed;
            unprocessed = 0;
            // the terminal is not kept from the program for long
            if processed >= MAX_LOCKED_READ {
                break;
            }
        }
        // a redraw is queued unless every byte read was part of a synchronized update
        if state.parser.sync_bytes_count() < processed && processed > 0 {
            self.events.send_event(Event::Wakeup);
        }
        Ok(())
    }

    fn pty_write(&mut self, state: &mut State) -> io::Result<()> {
        state.ensure_next();
        'many: while let Some(mut current) = state.writing.take() {
            loop {
                match self.pty.writer().write(&current.source[current.written..]) {
                    Ok(0) => {
                        state.writing = Some(current);
                        break 'many;
                    }
                    Ok(n) => {
                        current.written += n;
                        if current.written >= current.source.len() {
                            state.goto_next();
                            break;
                        }
                    }
                    Err(err) => {
                        state.writing = Some(current);
                        match err.kind() {
                            ErrorKind::Interrupted | ErrorKind::WouldBlock => break 'many,
                            _ => return Err(err),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn spawn(mut self) -> std::thread::JoinHandle<()> {
        alacritty_terminal::thread::spawn_named("PTY reader", move || {
            let mut state = State::default();
            let mut buf = vec![0u8; READ_BUFFER_SIZE];
            let mode = PollMode::Level;
            let mut interest = PollingEvent::readable(0);
            // SAFETY: the pty outlives its registration; it is deregistered below
            if let Err(err) = unsafe { self.pty.register(&self.poll, interest, mode) } {
                eprintln!("the shell could not be watched: {err}");
                return;
            }
            let mut events = Events::with_capacity(NonZeroUsize::new(1024).expect("not zero"));
            'run: loop {
                // a synchronized update that was not finished is ended when its time is up
                let timeout = state.parser.sync_timeout().sync_timeout().map(|t| t.saturating_duration_since(Instant::now()));
                events.clear();
                if let Err(err) = self.poll.wait(&mut events, timeout) {
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    eprintln!("watching the shell failed: {err}");
                    break;
                }
                if events.is_empty() && self.rx.peek().is_none() {
                    state.parser.stop_sync(&mut *self.terminal.lock());
                    self.events.send_event(Event::Wakeup);
                    continue;
                }
                if !self.drain_channel(&mut state) {
                    break;
                }
                for event in events.iter() {
                    match event.key {
                        PTY_CHILD_EVENT_TOKEN => {
                            if let Some(tty::ChildEvent::Exited(status)) = self.pty.next_child_event() {
                                if let Some(status) = status {
                                    self.events.send_event(Event::ChildExit(status));
                                }
                                self.terminal.lock().exit();
                                self.events.send_event(Event::Wakeup);
                                break 'run;
                            }
                        }
                        PTY_READ_WRITE_TOKEN => {
                            if event.is_interrupt() {
                                continue;
                            }
                            if event.readable {
                                if let Err(err) = self.pty_read(&mut state, &mut buf) {
                                    // the shell hung up: the child's exit follows
                                    if err.raw_os_error() == Some(libc::EIO) {
                                        continue;
                                    }
                                    eprintln!("reading the shell failed: {err}");
                                    break 'run;
                                }
                            }
                            if event.writable {
                                if let Err(err) = self.pty_write(&mut state) {
                                    eprintln!("writing to the shell failed: {err}");
                                    break 'run;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let needs_write = state.needs_write();
                if needs_write != interest.writable {
                    interest.writable = needs_write;
                    if let Err(err) = self.pty.reregister(&self.poll, interest, mode) {
                        eprintln!("watching the shell failed: {err}");
                        break;
                    }
                }
            }
            let _ = self.pty.deregister(&self.poll);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the scanner makes of the pieces, one `process` call each: text as a string, the rest as tagged strings.
    fn run(pieces: &[&[u8]]) -> Vec<String> {
        let mut s = Scanner::default();
        let mut out: Vec<String> = Vec::new();
        for p in pieces {
            s.process(p, |item| match item {
                Item::Bytes(b) => {
                    let t = String::from_utf8_lossy(b).replace('\x1b', "<ESC>").replace('\x07', "<BEL>");
                    // neighbouring text is one piece, whatever way it was cut
                    match out.last_mut() {
                        Some(last) if !last.starts_with("OSC:") && !last.starts_with("APC:") => last.push_str(&t),
                        _ => out.push(t),
                    }
                }
                Item::Osc(b) => out.push(format!("OSC:{}", String::from_utf8_lossy(&b))),
                Item::Apc(b) => out.push(format!("APC:{}", String::from_utf8_lossy(&b))),
            });
        }
        out
    }

    #[test]
    fn plain_text_and_other_sequences_pass_through_unchanged() {
        assert_eq!(run(&[b"hello \x1b[31mred\x1b[0m world"]), ["hello <ESC>[31mred<ESC>[0m world"]);
        // a title is the parser's business: it comes back with the ending it had
        assert_eq!(run(&[b"a\x1b]0;title\x07b"]), ["a<ESC>]0;title<BEL>b"]);
        assert_eq!(run(&[b"a\x1b]2;t\x1b\\b"]), ["a<ESC>]2;t<ESC>\\b"]);
    }

    #[test]
    fn marks_of_the_shell_are_lifted_out_in_order_with_the_text() {
        let got = run(&[b"$ \x1b]133;A\x07ls\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07"]);
        assert_eq!(got, ["$ ", "OSC:133;A", "ls\r\n", "OSC:133;C", "out\r\n", "OSC:133;D;0"]);
    }

    #[test]
    fn a_sequence_cut_by_the_pipe_is_put_together() {
        assert_eq!(run(&[b"x\x1b", b"]133;", b"B\x1b", b"\\y"]), ["x", "OSC:133;B", "y"]);
        // a lone escape at the end waits for the next read, then goes on with what follows
        assert_eq!(run(&[b"ab\x1b", b"[1mc"]), ["ab<ESC>[1mc"]);
    }

    #[test]
    fn pictures_come_out_whole_and_other_application_commands_are_dropped() {
        let got = run(&[b"a\x1b_Ga=T,f=100;AAAA\x1b\\b", b"\x1b_Gm=1;BB", b"CC\x1b\\", b"\x1b_Xnope\x1b\\c"]);
        assert_eq!(got, ["a", "APC:Ga=T,f=100;AAAA", "b", "APC:Gm=1;BBCC", "c"]);
    }

    #[test]
    fn a_broken_off_or_overlong_osc_does_not_swallow_the_text() {
        // a new sequence starts inside it
        assert_eq!(run(&[b"\x1b]133;A\x1b[1mx"]), ["<ESC>]133;A<ESC>[1mx"]);
        let long = vec![b'z'; MAX_OSC + 10];
        let mut input = b"\x1b]0;".to_vec();
        input.extend(&long);
        input.extend(b"\x07after");
        let got = run(&[&input]);
        assert!(got.concat().ends_with("after"), "text after an overlong OSC is kept");
    }

    #[test]
    fn the_folder_and_exit_code_are_read() {
        assert_eq!(percent_decode("/home/a%20b/c"), "/home/a b/c");
        assert_eq!(percent_decode("/x%"), "/x%");
    }
}
