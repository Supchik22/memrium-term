//! One terminal tab: an alacritty_terminal `Term` driven by a PTY thread.

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::Msg;
use crate::ptyloop::{LoopSender, PtyLoop, Shared};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::tty::{self, Options, Shell};
use chebrium::app::Outbox;
use std::sync::Arc;

pub type TabId = u64;

/// Messages from background threads to the program (each one wakes it).
pub enum AppEvent {
    Term(TabId, Event),
    /// a picture of a path in the text was decoded for the preview (none: it could not be)
    Peek(std::path::PathBuf, Option<Arc<crate::peek::Preview>>),
}

#[derive(Clone)]
pub struct Listener {
    id: TabId,
    tx: Outbox<AppEvent>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let _ = self.tx.send(AppEvent::Term(self.id, event));
    }
}

pub struct TermSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

pub struct Tab {
    pub id: TabId,
    pub term: Arc<FairMutex<Term<Listener>>>,
    sender: LoopSender,
    /// what the output of the shell said besides text: its marks and pictures
    pub found: Shared,
    pub title: String,
    /// the shell's process, to ask where it is
    pid: u32,
}

impl Tab {
    /// `cwd`: the folder the shell starts in (the home folder when none).
    pub fn spawn(id: TabId, cols: usize, rows: usize, cell: (u16, u16), tx: Outbox<AppEvent>, cwd: Option<std::path::PathBuf>) -> std::io::Result<Tab> {
        let listener = Listener { id, tx };
        let term = Arc::new(FairMutex::new(Term::new(Config::default(), &TermSize { cols, rows }, listener.clone())));
        let size = WindowSize { num_lines: rows as u16, num_cols: cols as u16, cell_width: cell.0, cell_height: cell.1 };
        // the user's login shell from the account, not $SHELL: a session started from a dev shell inherits that one's bash
        let options = Options { shell: login_shell().map(|p| Shell::new(p, Vec::new())), working_directory: cwd.filter(|d| d.is_dir()), ..Options::default() };
        let pty = tty::new(&options, size, id)?;
        let pid = pty.child().id();
        let found = Shared::default();
        let event_loop = PtyLoop::new(term.clone(), listener, pty, found.clone())?;
        let sender = event_loop.channel();
        event_loop.spawn();
        Ok(Tab { id, term, sender, found, title: String::from("Terminal"), pid })
    }

    /// The folder the shell is in now (its current directory, read from the system).
    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        std::fs::read_link(format!("/proc/{}/cwd", self.pid)).ok()
    }

    pub fn write(&self, bytes: impl Into<Vec<u8>>) {
        let _ = self.sender.send(Msg::Input(std::borrow::Cow::Owned(bytes.into())));
    }

    pub fn resize(&self, cols: usize, rows: usize, cell: (u16, u16)) {
        self.term.lock().resize(TermSize { cols, rows });
        let size = WindowSize { num_lines: rows as u16, num_cols: cols as u16, cell_width: cell.0, cell_height: cell.1 };
        let _ = self.sender.send(Msg::Resize(size));
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
}

/// The shell the account is set up with (`/etc/passwd`), if it can be read and exists.
fn login_shell() -> Option<String> {
    let mut buf = vec![0u8; 4096];
    let mut pw = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: the buffers outlive the call and `pw_shell` is read only when getpwuid_r reports an entry
    let shell = unsafe {
        libc::getpwuid_r(libc::getuid(), pw.as_mut_ptr(), buf.as_mut_ptr().cast(), buf.len(), &mut out);
        if out.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr((*out).pw_shell).to_str().ok()?.to_string()
    };
    std::path::Path::new(&shell).is_file().then_some(shell)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of the screen and the history as lines.
    fn screen_text(t: &Tab) -> String {
        use alacritty_terminal::index::{Column, Line, Point};
        let term = t.term.lock();
        let g = term.grid();
        let mut out = String::new();
        for l in g.topmost_line().0..=g.bottommost_line().0 {
            for c in 0..g.columns() {
                out.push(g[Point::new(Line(l), Column(c))].c);
            }
            out.push('\n');
        }
        out
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..100 {
            if ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn output_reaches_the_screen_and_the_marks_of_the_shell_are_kept_in_order() {
        let (tx, _rx) = chebrium::app::channel();
        let t = Tab::spawn(7, 80, 24, (8, 16), tx, Some(std::env::temp_dir())).expect("a shell");
        std::thread::sleep(std::time::Duration::from_millis(400));
        t.write(b"printf '\\033]133;A\\007one\\n\\033]133;C\\007two\\n\\033]133;D;3\\007'\r".to_vec());
        wait_for("the marks", || t.found.lock().unwrap().marks.len() >= 3);
        let found = t.found.lock().unwrap();
        let kinds: Vec<_> = found.marks.iter().map(|m| m.kind).collect();
        use crate::ptyloop::MarkKind::*;
        // (fish marks its own prompts too: ours are among them, in order)
        let mine = [Prompt, Output, End(Some(3))];
        let mut want = mine.iter();
        let mut next = want.next();
        for k in &kinds {
            if Some(k) == next {
                next = want.next();
            }
        }
        assert!(next.is_none(), "the marks came as {kinds:?}");
        // the marks come with lines that only grow
        assert!(found.marks.windows(2).all(|w| w[0].line <= w[1].line));
        drop(found);
        let text = screen_text(&t);
        assert!(text.contains("one") && text.contains("two"), "{text}");
    }

    #[test]
    fn a_long_output_is_taken_whole_and_quickly() {
        let (tx, _rx) = chebrium::app::channel();
        let t = Tab::spawn(8, 100, 30, (8, 16), tx, Some(std::env::temp_dir())).expect("a shell");
        std::thread::sleep(std::time::Duration::from_millis(400));
        let start = std::time::Instant::now();
        t.write(b"seq 1 400000; echo done-(math 1+1)\r".to_vec());
        wait_for("the end of the output", || screen_text(&t).contains("done-2"));
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(8), "400000 lines took {took:?}");
        // the history kept the lines that fit (the default limit), the last numbers are in it
        assert!(screen_text(&t).contains("400000"));
    }

    #[test]
    fn the_shell_ending_ends_the_loop_and_a_big_paste_goes_through() {
        let (tx, rx) = chebrium::app::channel();
        let t = Tab::spawn(9, 80, 24, (8, 16), tx, Some(std::env::temp_dir())).expect("a shell");
        std::thread::sleep(std::time::Duration::from_millis(400));
        // a paste much larger than the pipe: it is queued and written as the shell takes it
        let paste = format!("echo {}; echo pasted-ok\r", "x".repeat(20_000));
        t.write(paste.into_bytes());
        wait_for("the paste", || screen_text(&t).contains("pasted-ok"));
        t.write(b"exit\r".to_vec());
        wait_for("the exit", || {
            let mut exited = false;
            for ev in rx.drain() {
                if let AppEvent::Term(_, Event::ChildExit(_)) = ev {
                    exited = true;
                }
            }
            exited
        });
    }

    #[test]
    fn a_tab_starts_in_the_folder_it_is_given_and_reports_where_it_is() {
        let (tx, _rx) = chebrium::app::channel();
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let first = Tab::spawn(1, 80, 24, (8, 16), tx.clone(), Some(dir.clone())).expect("a shell");
        // the shell needs a moment to start
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(first.cwd(), Some(dir.clone()));
        // a second tab opened from the first one's place is in the same folder
        let second = Tab::spawn(2, 80, 24, (8, 16), tx, first.cwd()).expect("a shell");
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(second.cwd(), Some(dir));
    }
}
