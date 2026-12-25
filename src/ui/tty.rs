//! The terminal the TUI draws on: raw mode, the alternate screen and the
//! hidden cursor, and putting all three back however the session ends.
//!
//! `app::run` used to undo them only when its loop ended with a key. A `?`
//! on a failed draw returned past that, a panic unwound past it, and
//! SIGTERM, SIGINT or SIGHUP killed the process outright, so the shell came
//! back without echo or line editing. [`restore`] is idempotent and every
//! exit reaches it: the [`Session`] guard, the panic hook, and the stop
//! request [`watch_stop_signals`] raises for `app::run` to answer.
//!
//! Ported from netwatch's `ui/tty.rs`.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant};

use crossterm::{
    cursor, execute, queue,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};

/// True from [`enter`] until the first [`restore`] after it.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// True once a [`restore`] has written everything it had to write. A
/// terminal that has stopped reading blocks that write, and then this stays
/// false.
static RESTORED: AtomicBool = AtomicBool::new(false);

/// Set by SIGTERM, SIGINT or SIGHUP (the console's close events on Windows).
static STOP: AtomicBool = AtomicBool::new(false);

/// The first panic on a thread other than the TUI's, for `app::run` to name
/// when the session ends.
static BACKGROUND_PANIC: OnceLock<String> = OnceLock::new();

static PANIC_HOOK_INIT: Once = Once::new();

/// How long the TUI has to answer a stop signal before the signal's default
/// action ends the process instead.
const STOP_DEADLINE: Duration = Duration::from_secs(5);

/// Restores the terminal when it drops, during an unwind as well.
#[must_use = "the terminal is restored when the Session drops"]
pub struct Session(());

impl Drop for Session {
    fn drop(&mut self) {
        restore();
    }
}

/// Switch on raw mode and the alternate screen. If the second step fails,
/// raw mode is switched off again before the error returns.
pub fn enter() -> io::Result<Session> {
    enable_raw_mode()?;
    RESTORED.store(false, Ordering::SeqCst);
    ACTIVE.store(true, Ordering::SeqCst);
    if let Err(error) = execute!(io::stdout(), EnterAlternateScreen) {
        restore();
        return Err(error);
    }
    Ok(Session(()))
}

/// Ask the terminal for clicks and the wheel, or stop asking. Motion is left
/// out: nothing reacts to it, and it would wake the loop on every pixel.
pub fn set_mouse(on: bool) -> io::Result<()> {
    write_mouse(&mut io::stdout(), on)
}

#[cfg(unix)]
fn write_mouse(out: &mut impl Write, on: bool) -> io::Result<()> {
    // Presses, releases and wheel (1000), with SGR coordinates (1006).
    let state = if on { 'h' } else { 'l' };
    write!(out, "\x1b[?1000{state}\x1b[?1006{state}")?;
    out.flush()
}

#[cfg(not(unix))]
fn write_mouse(out: &mut impl Write, on: bool) -> io::Result<()> {
    if on {
        execute!(out, crossterm::event::EnableMouseCapture)
    } else {
        execute!(out, crossterm::event::DisableMouseCapture)
    }
}

/// Put the terminal back as [`enter`] found it. Only the first call after
/// `enter` does anything, so any exit path can call it.
pub fn restore() {
    restore_if_active(&mut io::stdout(), disable_raw_mode);
}

fn restore_if_active(out: &mut impl Write, raw_off: impl FnOnce() -> io::Result<()>) {
    if ACTIVE.swap(false, Ordering::SeqCst) {
        restore_into(out, raw_off);
        RESTORED.store(true, Ordering::SeqCst);
    }
}

/// Each step runs whether or not the one before it worked: a terminal that
/// refuses to leave raw mode should still get its main screen and cursor
/// back.
fn restore_into(out: &mut impl Write, raw_off: impl FnOnce() -> io::Result<()>) {
    let _ = write_mouse(out, false);
    let _ = raw_off();
    let _ = queue!(out, LeaveAlternateScreen);
    let _ = queue!(out, cursor::Show);
    let _ = out.flush();
}

/// Install the TUI's panic hook, once. Call it on the thread that draws,
/// before [`enter`].
///
/// A panic on the TUI thread ends the session, and so does any panic when
/// the build aborts on panic, so the hook restores the terminal before the
/// report is printed into the user's shell. The previous hook prints it,
/// with the backtrace `RUST_BACKTRACE` asks for. A report holding control
/// characters is printed here instead, with them replaced, because after
/// the restore the shell is what reads it. A panic on another thread leaves
/// the TUI running and stays off the screen, where the default hook would
/// write it over the frame. The first is kept for [`background_panic`].
///
/// The TUI thread must never `catch_unwind`. The hook takes any panic there
/// as the end of the session and has handed the terminal back before the
/// unwind could be caught, so the session would carry on drawing over the
/// shell.
pub fn install_panic_hook() {
    PANIC_HOOK_INIT.call_once(|| {
        let tui = std::thread::current().id();
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("unnamed");
            let report = info.to_string();
            if !is_fatal(thread.id() == tui) {
                let _ = BACKGROUND_PANIC.set(format!(
                    "a background thread ({}) {}",
                    printable(name),
                    printable(&report)
                ));
                return;
            }
            restore();
            if report.chars().any(|c| c.is_control() && c != '\n') {
                print_report(name, &printable_lines(&report));
            } else {
                prev(info);
            }
        }));
    });
}

/// `text` on one line, with each control character replaced.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' => ' ',
            c if c.is_control() => '\u{b7}',
            c => c,
        })
        .collect()
}

/// `text` with each control character but the newline replaced.
fn printable_lines(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && c != '\n' {
                '\u{b7}'
            } else {
                c
            }
        })
        .collect()
}

/// Print a fatal panic's report as the default hook would, with `clean` in
/// place of what it says: the backtrace if `RUST_BACKTRACE` asks for one, in
/// full for `full`, and how to ask if not. Not `eprintln!`, which panics if
/// the terminal has hung up, and a panic in the hook aborts.
fn print_report(thread: &str, clean: &str) {
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "\nthread '{}' {clean}", printable(thread));
    let style = std::env::var_os("RUST_BACKTRACE").filter(|style| style != "0");
    let Some(style) = style else {
        let _ = writeln!(
            err,
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace"
        );
        return;
    };
    let trace = Backtrace::force_capture();
    if trace.status() != BacktraceStatus::Captured {
        return;
    }
    // Each frame ends its own line.
    let _ = if style == "full" {
        write!(err, "stack backtrace:\n{trace:#}")
    } else {
        writeln!(
            err,
            "stack backtrace:\n{trace}note: Some details are omitted, \
             run with `RUST_BACKTRACE=full` for a verbose backtrace."
        )
    };
}

/// A panic ends the process when it is on the TUI thread, whose unwind leaves
/// `main`, or anywhere in a build that aborts on panic.
fn is_fatal(on_tui_thread: bool) -> bool {
    on_tui_thread || cfg!(panic = "abort")
}

/// The first background-thread panic of this session, as one line naming the
/// thread, if there was one.
pub fn background_panic() -> Option<&'static str> {
    BACKGROUND_PANIC.get().map(String::as_str)
}

/// Turn SIGTERM, SIGINT and SIGHUP (Ctrl-C, Ctrl-Break and the console
/// closing on Windows) into a request that [`stop_requested`] reports, for
/// the TUI loop to answer by restoring the terminal and returning. Call it
/// before [`enter`].
///
/// The loop only looks between frames, so a TUI blocked writing to a
/// terminal that has stopped reading (a frozen SSH session) never answers.
/// The handler's thread waits [`STOP_DEADLINE`] for the restore and then
/// ends the process itself. If the handler cannot be installed, the signals
/// keep their default action, as before.
pub fn watch_stop_signals() {
    let _ = ctrlc::set_handler(|| {
        STOP.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + STOP_DEADLINE;
        while Instant::now() < deadline {
            if RESTORED.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !RESTORED.load(Ordering::SeqCst) {
            unanswered_stop();
        }
    });
}

/// End the process as an unhandled SIGTERM would. Raw mode goes first: that
/// is a terminal setting, not a write, so it works on a terminal that has
/// stopped reading.
#[cfg(unix)]
fn unanswered_stop() {
    let _ = disable_raw_mode();
    // SAFETY: SIG_DFL is a valid static disposition constant, and kill(2)
    // on this process's own pid only delivers the signal.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
        libc::kill(libc::getpid(), libc::SIGTERM);
    }
}

/// Windows ends the process itself once a close handler returns.
#[cfg(not(unix))]
fn unanswered_stop() {}

/// Whether a stop signal has arrived.
pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Whether a stop signal arrives within `wait`. A terminal that hangs up
/// fails the frame's write a moment before or after its SIGHUP is seen;
/// this lets the failed write wait for the signal that explains it.
pub fn stop_requested_within(wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        if stop_requested() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A panic for the pty tests to ask for, compiled into debug builds only:
/// release binaries do not contain it.
///
/// `SYSWATCH_DEBUG_PANIC=<site>:<path>` panics at the call named `site`
/// (`ui` in the draw loop, `collector` in the collector thread) once `path`
/// exists, so a test decides when by creating the file.
#[cfg(debug_assertions)]
pub fn debug_panic_point(site: &str) {
    let Some(spec) = std::env::var_os("SYSWATCH_DEBUG_PANIC") else {
        return;
    };
    let spec = spec.to_string_lossy();
    if let Some((at, path)) = spec.split_once(':') {
        if at == site && std::path::Path::new(path).exists() {
            panic!("debug panic requested at {site}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn restore_writes_every_step_even_when_raw_mode_fails() {
        let mut out = Vec::new();
        restore_into(&mut out, || Err(io::Error::other("not a tty")));
        let out = String::from_utf8(out).unwrap();
        let at = |seq: &str| out.find(seq).unwrap_or_else(|| panic!("{seq:?}: {out:?}"));
        assert!(at("\x1b[?1000l") < at("\x1b[?1049l"), "{out:?}");
        assert!(at("\x1b[?1049l") < at("\x1b[?25h"), "{out:?}");
    }

    #[test]
    fn restore_runs_once() {
        ACTIVE.store(true, Ordering::SeqCst);
        let mut calls = 0;
        let mut first = Vec::new();
        restore_if_active(&mut first, || {
            calls += 1;
            Ok(())
        });
        let mut second = Vec::new();
        restore_if_active(&mut second, || {
            calls += 1;
            Ok(())
        });
        assert_eq!(calls, 1);
        assert!(second.is_empty(), "{second:?}");
        #[cfg(unix)]
        assert!(!first.is_empty());
    }

    #[test]
    fn only_the_tui_thread_is_fatal_unless_panics_abort() {
        assert!(is_fatal(true));
        assert_eq!(is_fatal(false), cfg!(panic = "abort"));
    }

    #[test]
    fn a_panic_report_loses_its_control_characters() {
        assert_eq!(printable("a\x1b]52;c\x07\nb"), "a\u{b7}]52;c\u{b7} b");
        assert_eq!(printable_lines("a\x1b[2J\nb"), "a\u{b7}[2J\nb");
    }
}
