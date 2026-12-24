//! The shell's terminal: its width, the messages printed on it, and the
//! capture that `.testcase` and `.output memory` put in its place
//! (`cli_output_capture` in SQLite 3.54.1's `shell.c`; v0.17, #65).
//!
//! While a capture is on, what the shell prints to standard output and
//! to standard error (through [`err!`](crate::err)) is kept instead,
//! for `.check` to look at.

use std::cell::RefCell;
use std::io::IsTerminal;

thread_local! {
    static CAPTURE: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
    /// `-screenwidth N`.
    static WIDTH: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Print a line to standard error, or into the capture.
#[macro_export]
macro_rules! err {
    ($($t:tt)*) => {
        $crate::term::error(format_args!($($t)*))
    };
}

/// [`err!`](crate::err)'s work.
pub fn error(m: std::fmt::Arguments<'_>) {
    if !capture(format!("{m}\n").as_bytes()) {
        eprintln!("{m}");
    }
}

/// Start an empty capture.
pub fn capture_start() {
    CAPTURE.with_borrow_mut(|c| *c = Some(Vec::new()));
}

/// Drop the capture, if there is one.
pub fn capture_end() {
    CAPTURE.with_borrow_mut(|c| *c = None);
}

/// Whether a capture is on; `b` is then added to it.
pub fn capture(b: &[u8]) -> bool {
    CAPTURE.with_borrow_mut(|c| {
        c.as_mut().is_some_and(|c| {
            c.extend_from_slice(b);
            true
        })
    })
}

/// What the capture holds, `None` without one.
pub fn captured() -> Option<Vec<u8>> {
    CAPTURE.with_borrow(Clone::clone)
}

/// Fix the width [`width`] gives.
pub fn set_width(w: i64) {
    WIDTH.set(w);
}

/// The terminal's width in columns: `-screenwidth`'s, else what `stty`
/// says of the terminal any standard stream is on (80 without one).
pub fn width() -> i64 {
    let set = WIDTH.get();
    if set > 0 {
        return set;
    }
    let terminal = std::io::stdin().is_terminal()
        || std::io::stdout().is_terminal()
        || std::io::stderr().is_terminal();
    terminal
        .then(|| std::fs::File::open("/dev/tty").ok())
        .flatten()
        .and_then(|tty| {
            std::process::Command::new("stty")
                .arg("size")
                .stdin(tty)
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
        })
        .and_then(|o| {
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.split_whitespace().nth(1)?.parse().ok()
        })
        .filter(|w| *w > 0)
        .unwrap_or(80)
}
