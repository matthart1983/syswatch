//! The TUI on a pty, stopped the ways a terminal session is stopped. Each
//! way must leave the pty as it was before syswatch started: out of raw
//! mode, off the alternate screen and with the cursor shown. Only `q` and
//! Ctrl-C typed at the keyboard used to; SIGTERM, SIGINT, SIGHUP and a
//! panic ended the process with the terminal still raw.
//!
//! The collector tests end the collector thread under a running TUI, which
//! must then stop presenting its last sample as live.
//!
//! There is no `[lib]` target, so these tests drive the built binary. The
//! panics are asked for through `SYSWATCH_DEBUG_PANIC`, which only debug
//! builds read, so those tests are compiled for debug builds only.

#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_syswatch");

const ENTER: &str = "\x1b[?1049h";
const LEAVE: &str = "\x1b[?1049l";
const SHOW_CURSOR: &str = "\x1b[?25h";
const HIDE_CURSOR: &str = "\x1b[?25l";

/// Starting the collector can take seconds on a loaded machine, and the
/// first frame only appears after its first sample. Generous, because
/// it's polled.
const START_DEADLINE: Duration = Duration::from_secs(120);
/// From a stop request to exit is one 50 ms loop slice when all is well.
const EXIT_DEADLINE: Duration = Duration::from_secs(60);

/// Held from `openpty` until the new descriptors are close-on-exec, and
/// across every spawn, so no child started by another test inherits a
/// pty's master and keeps it from hanging up.
static FORK: Mutex<()> = Mutex::new(());

/// A new pty, `rows` by `cols`, as (master, slave).
fn open_pty(rows: u16, cols: u16) -> (OwnedFd, OwnedFd) {
    // Linux declares openpty's last parameter `*const`, macOS `*mut`.
    let mut size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty writes two descriptors through valid pointers and
    // reads `size`; the name and termios pointers may be null. Each
    // descriptor is owned by exactly one OwnedFd from here on.
    unsafe {
        let rc = libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size as *mut libc::winsize as _,
        );
        assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
        for fd in [master, slave] {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    }
}

fn termios(fd: &OwnedFd) -> libc::termios {
    // SAFETY: tcgetattr fills the zero-initialised struct it is given.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        let rc = libc::tcgetattr(fd.as_raw_fd(), &mut t);
        assert_eq!(rc, 0, "tcgetattr: {}", std::io::Error::last_os_error());
        t
    }
}

/// A temporary HOME with its XDG directories, and a command that uses it.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        Home(tempfile::tempdir().expect("temp dir"))
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn command(&self) -> Command {
        let h = self.path();
        let mut cmd = Command::new(BIN);
        cmd.env("HOME", h)
            .env("XDG_CONFIG_HOME", h.join("config"))
            .env("XDG_DATA_HOME", h.join("data"))
            .env("XDG_STATE_HOME", h.join("state"))
            .env("XDG_CACHE_HOME", h.join("cache"))
            .env("TERM", "xterm-256color")
            .env_remove("SYSWATCH_DEBUG_PANIC")
            .env_remove("RUST_BACKTRACE");
        cmd
    }
}

/// A process whose stdin, stdout and stderr are one fresh pty, and
/// everything it has written there so far.
struct Pty {
    child: Child,
    slave: OwnedFd,
    master: fs::File,
    chunks: Receiver<Vec<u8>>,
    output: String,
    before: libc::termios,
    cols: u16,
}

impl Pty {
    const ROWS: u16 = 50;
    const COLS: u16 = 140;

    fn spawn(mut cmd: Command) -> Self {
        let turn = FORK.lock().unwrap_or_else(PoisonError::into_inner);
        let (master, slave) = open_pty(Self::ROWS, Self::COLS);
        let before = termios(&slave);
        let stdio = |fd: &OwnedFd| Stdio::from(fd.try_clone().unwrap());
        cmd.stdin(stdio(&slave))
            .stdout(stdio(&slave))
            .stderr(stdio(&slave));
        // A session of its own, without the pty as its controlling
        // terminal: macOS revokes the slave when a session leader exits,
        // and the checks after the exit need it.
        // SAFETY: setsid is async-signal-safe, which is all that may run
        // between fork and exec, and touches only the child.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn syswatch");
        drop(turn);
        // A blocking reader on a thread: poll(2) on macOS does not
        // support devices.
        let master = fs::File::from(master);
        let mut reader = master.try_clone().unwrap();
        let (tx, chunks) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0; 16384];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Pty {
            child,
            slave,
            master,
            chunks,
            output: String::new(),
            before,
            cols: Self::COLS,
        }
    }

    /// Collect output until `done` holds or `timeout` passes.
    fn read_until(&mut self, timeout: Duration, done: impl Fn(&str) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while !done(&self.output) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self
                .chunks
                .recv_timeout(left.min(Duration::from_millis(100)))
            {
                Ok(chunk) => self.output.push_str(&String::from_utf8_lossy(&chunk)),
                Err(_) if left.is_zero() => return false,
                Err(_) => {}
            }
        }
        true
    }

    /// Wait for the first frame. Drawing it hides the cursor, and by then
    /// the TUI is in its loop.
    fn wait_for_first_frame(&mut self) {
        let drawn = self.read_until(START_DEADLINE, |out| {
            out.find(ENTER)
                .is_some_and(|at| out[at..].contains(HIDE_CURSOR))
        });
        assert!(drawn, "no first frame: {:?}", self.output);
    }

    /// Wait for `text` to be drawn. A frame only rewrites the cells that
    /// changed, which can split a word between two cursor moves, so the
    /// terminal is resized now and then: that redraws every cell.
    fn wait_for_text(&mut self, text: &str) {
        let deadline = Instant::now() + START_DEADLINE;
        while !self.read_until(Duration::from_millis(500), |out| out.contains(text)) {
            assert!(
                Instant::now() < deadline,
                "{text:?} never drawn: {:?}",
                self.tail()
            );
            self.cols = if self.cols == Self::COLS {
                Self::COLS - 1
            } else {
                Self::COLS
            };
            let size = libc::winsize {
                ws_row: Self::ROWS,
                ws_col: self.cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: TIOCSWINSZ reads the winsize it is given.
            unsafe {
                libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size);
            }
            self.signal(libc::SIGWINCH);
        }
    }

    fn signal(&self, sig: libc::c_int) {
        // SAFETY: plain kill(2) on our own child's pid.
        let rc = unsafe { libc::kill(self.child.id() as libc::pid_t, sig) };
        assert_eq!(rc, 0, "kill: {}", std::io::Error::last_os_error());
    }

    fn type_keys(&mut self, keys: &[u8]) {
        self.master.write_all(keys).unwrap();
    }

    /// Wait for the process to exit, then collect what it wrote before it
    /// did.
    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + EXIT_DEADLINE;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("syswatch did not exit: {:?}", self.tail());
            }
            self.read_until(Duration::from_millis(50), |_| false);
        };
        // The process is gone, so the pty's buffer holds the rest: read
        // until it has been quiet for a moment.
        let mut seen = usize::MAX;
        while seen != self.output.len() {
            seen = self.output.len();
            self.read_until(Duration::from_millis(300), |_| false);
        }
        status
    }

    /// The output from entering the alternate screen on, where the escape
    /// sequences that undo it can appear.
    fn tail(&self) -> &str {
        self.output
            .find(ENTER)
            .map_or(self.output.as_str(), |at| &self.output[at..])
    }

    /// What was written after the terminal was handed back.
    fn after_restore(&self) -> &str {
        let tail = self.tail();
        let at = tail
            .find(LEAVE)
            .unwrap_or_else(|| panic!("never left the alternate screen: {tail:?}"));
        &tail[at..]
    }

    /// The alternate screen was left and the cursor shown, in that order,
    /// and the pty's modes are what they were before syswatch started.
    fn assert_restored(&self) {
        let rest = self.after_restore();
        assert!(rest.contains(SHOW_CURSOR), "cursor not shown: {rest:?}");
        assert!(!rest.contains(ENTER), "drew again after leaving: {rest:?}");
        self.assert_modes_restored();
    }

    fn assert_modes_restored(&self) {
        let after = termios(&self.slave);
        let canonical = libc::ICANON | libc::ECHO | libc::ISIG;
        assert_eq!(self.before.c_lflag & canonical, canonical);
        // macOS sets PENDIN itself when ICANON comes back; it is pending
        // input state, not a mode syswatch failed to restore.
        assert_eq!(
            after.c_lflag & !libc::PENDIN,
            self.before.c_lflag & !libc::PENDIN
        );
        assert_eq!(after.c_iflag, self.before.c_iflag);
        assert_eq!(after.c_oflag, self.before.c_oflag);
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Start the TUI with `args`, wait for its first frame, stop it with
/// `stop`, and check that it exits 0 and puts the terminal back.
fn stops_cleanly(args: &[&str], stop: impl FnOnce(&mut Pty)) {
    let home = Home::new();
    let mut cmd = home.command();
    cmd.args(["--tick", "100"]).args(args);
    let mut pty = Pty::spawn(cmd);
    pty.wait_for_first_frame();
    stop(&mut pty);
    let status = pty.wait();
    assert_eq!(status.code(), Some(0), "{status}: {:?}", pty.tail());
    pty.assert_restored();
}

fn signal(sig: libc::c_int) -> impl FnOnce(&mut Pty) {
    move |pty| pty.signal(sig)
}

#[test]
fn sigterm_restores_the_terminal_and_exits_0() {
    stops_cleanly(&[], signal(libc::SIGTERM));
}

#[test]
fn sigint_restores_the_terminal_and_exits_0() {
    stops_cleanly(&[], signal(libc::SIGINT));
}

#[test]
fn sighup_restores_the_terminal_and_exits_0() {
    stops_cleanly(&[], signal(libc::SIGHUP));
}

#[test]
fn lite_restores_the_terminal_on_each_signal() {
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        stops_cleanly(&["--lite"], signal(sig));
    }
}

#[test]
fn dense_restores_the_terminal_on_each_signal() {
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        stops_cleanly(&["--dense"], signal(sig));
    }
}

/// The controls: raw mode delivers Ctrl-C as a key, and it and `q` always
/// quit cleanly.
#[test]
fn ctrl_c_typed_restores_the_terminal_and_exits_0() {
    stops_cleanly(&[], |pty| pty.type_keys(b"\x03"));
}

#[test]
fn q_restores_the_terminal_and_exits_0() {
    stops_cleanly(&[], |pty| pty.type_keys(b"q"));
}

/// Record a short session headlessly and return its chunk file.
fn record_a_session(home: &Home) -> PathBuf {
    fn chunks(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                chunks(&path, found);
            } else if path.extension().is_some_and(|x| x == "swr") {
                found.push(path);
            }
        }
    }
    let mut cmd = home.command();
    cmd.args(["--record", "--keep", "1h", "--tick", "100"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = {
        let _turn = FORK.lock().unwrap_or_else(PoisonError::into_inner);
        cmd.spawn().expect("spawn syswatch --record")
    };
    // `run_ring` creates the chunk just before it samples and only looks
    // for a stop request between samples, so once the file exists at
    // least one tick will be in it.
    let deadline = Instant::now() + START_DEADLINE;
    let chunk = loop {
        let mut found = Vec::new();
        chunks(home.path(), &mut found);
        if let Some(path) = found.pop() {
            break path;
        }
        assert!(child.try_wait().unwrap().is_none(), "recorder exited");
        assert!(Instant::now() < deadline, "no chunk file");
        std::thread::sleep(Duration::from_millis(20));
    };
    // SAFETY: plain kill(2) on our own child's pid.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let status = child.wait().unwrap();
    assert!(status.success(), "recorder: {status}");
    chunk
}

#[test]
fn replay_restores_the_terminal_on_each_signal() {
    let home = Home::new();
    let chunk = record_a_session(&home);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        stops_cleanly(&["--replay", chunk.to_str().unwrap()], signal(sig));
    }
}

/// A terminal that stops reading, as a frozen SSH session does, blocks the
/// TUI in a write, where it cannot answer a signal. With the signal handled
/// nothing but SIGKILL would end it, so after 5 seconds unanswered the
/// process leaves raw mode, which needs no write, and ends as an unhandled
/// SIGTERM would.
#[cfg(target_os = "linux")]
#[test]
fn sigterm_ends_a_tui_whose_terminal_stopped_reading() {
    let home = Home::new();
    let mut cmd = home.command();
    cmd.args(["--tick", "100"]);
    let mut pty = Pty::spawn(cmd);
    pty.wait_for_first_frame();
    // Suspend the pty's output: every write syswatch makes from here on,
    // the restore's included, blocks.
    // SAFETY: tcflow only changes the flow state of the pty it is given.
    let rc = unsafe { libc::tcflow(pty.slave.as_raw_fd(), libc::TCOOFF) };
    assert_eq!(rc, 0, "tcflow: {}", std::io::Error::last_os_error());
    pty.signal(libc::SIGTERM);
    let status = pty.wait();
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status}");
    let after = termios(&pty.slave);
    let canonical = libc::ICANON | libc::ECHO | libc::ISIG;
    assert_eq!(after.c_lflag & canonical, canonical, "left in raw mode");
}

/// Closing the terminal window or losing the SSH connection hangs the pty
/// up: syswatch gets SIGHUP and every write fails. `kill -HUP` above leaves
/// the pty working, so it does not cover this. Linux only: macOS revokes
/// the slave when the session leader exits (see `Pty::spawn`).
#[cfg(target_os = "linux")]
#[test]
fn a_hangup_exits_0() {
    let home = Home::new();
    let mut cmd = home.command();
    cmd.args(["--tick", "100"]);
    let turn = FORK.lock().unwrap_or_else(PoisonError::into_inner);
    let (master, slave) = open_pty(Pty::ROWS, Pty::COLS);
    let stdio = || Stdio::from(slave.try_clone().unwrap());
    cmd.stdin(stdio()).stdout(stdio()).stderr(stdio());
    // The pty as the controlling terminal, the way a terminal emulator or
    // sshd runs a program.
    // SAFETY: setsid and ioctl are async-signal-safe, which is all that
    // may run between fork and exec, and touch only the child.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn syswatch");
    drop(turn);
    drop(cmd);
    drop(slave);

    // Read here rather than on a thread, which would hold the master open.
    let mut master = fs::File::from(master);
    let mut output = String::new();
    let deadline = Instant::now() + START_DEADLINE;
    while !output
        .find(ENTER)
        .is_some_and(|at| output[at..].contains(HIDE_CURSOR))
    {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("no first frame: {output:?}");
        }
        let mut fds = [libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: poll reads and writes the one pollfd it is given.
        if unsafe { libc::poll(fds.as_mut_ptr(), 1, 100) } > 0 {
            let mut buf = [0; 16384];
            let n = master.read(&mut buf).unwrap();
            output.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }
    // Close the master, as a terminal window closing does.
    drop(master);
    let deadline = Instant::now() + EXIT_DEADLINE;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("syswatch did not exit after the hangup");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(0), "{status}");
}

/// A panic on the thread that draws ends the session. Its report used to
/// go onto the alternate screen, in raw mode, and the shell came back
/// unusable.
#[cfg(debug_assertions)]
#[test]
fn a_ui_panic_restores_the_terminal_before_its_report() {
    for view in [&[][..], &["--lite"], &["--dense"]] {
        let home = Home::new();
        let trigger = home.path().join("panic-now");
        let mut cmd = home.command();
        cmd.args(["--tick", "100"])
            .args(view)
            .env("SYSWATCH_DEBUG_PANIC", format!("ui:{}", trigger.display()))
            .env("RUST_BACKTRACE", "0");
        let mut pty = Pty::spawn(cmd);
        pty.wait_for_first_frame();
        fs::write(&trigger, b"").unwrap();
        let status = pty.wait();
        assert_eq!(status.code(), Some(101), "{status}: {:?}", pty.tail());
        let tail = pty.tail();
        let report = tail
            .find("debug panic requested at ui")
            .unwrap_or_else(|| panic!("no panic report: {tail:?}"));
        let at = |seq: &str| {
            tail.find(seq)
                .unwrap_or_else(|| panic!("{seq:?}: {tail:?}"))
        };
        assert!(at(LEAVE) < report, "{tail:?}");
        assert!(at(SHOW_CURSOR) < report, "{tail:?}");
        pty.assert_restored();
    }
}

/// A collector thread that ends leaves the UI with its last sample and no
/// newer one coming. The header kept saying `LIVE` over it, and the panic
/// report was written across the frame.
#[cfg(debug_assertions)]
#[test]
fn a_collector_panic_turns_the_live_badge_to_stalled() {
    let home = Home::new();
    let trigger = home.path().join("panic-now");
    let mut cmd = home.command();
    cmd.args(["--tick", "100"]).env(
        "SYSWATCH_DEBUG_PANIC",
        format!("collector:{}", trigger.display()),
    );
    let mut pty = Pty::spawn(cmd);
    pty.wait_for_first_frame();
    pty.wait_for_text("LIVE");
    assert!(!pty.output.contains("STALLED"), "{:?}", pty.tail());
    fs::write(&trigger, b"").unwrap();
    pty.wait_for_text("STALLED");

    // The session stays up and answers keys; quitting names the reason
    // on the restored terminal and exits 1.
    assert!(pty.child.try_wait().unwrap().is_none());
    pty.type_keys(b"q");
    let status = pty.wait();
    assert_eq!(status.code(), Some(1), "{status}: {:?}", pty.tail());
    pty.assert_restored();
    let said = "debug panic requested at collector";
    let rest = pty.after_restore();
    assert!(rest.contains("live data stopped"), "{rest:?}");
    assert!(rest.contains("syswatch-collector"), "{rest:?}");
    assert!(rest.contains(said), "{rest:?}");
    // Not written over the frame while the TUI was up.
    let tail = pty.tail();
    assert!(tail.find(said) > tail.find(LEAVE), "{tail:?}");
}

/// Lite and Dense have no `LIVE` badge to change, so they gain a marker.
#[cfg(debug_assertions)]
#[test]
fn lite_and_dense_mark_a_stopped_collector() {
    for view in ["--lite", "--dense"] {
        let home = Home::new();
        let trigger = home.path().join("panic-now");
        let mut cmd = home.command();
        cmd.args(["--tick", "100", view]).env(
            "SYSWATCH_DEBUG_PANIC",
            format!("collector:{}", trigger.display()),
        );
        let mut pty = Pty::spawn(cmd);
        pty.wait_for_first_frame();
        assert!(!pty.output.contains("STALLED"), "{view}: {:?}", pty.tail());
        fs::write(&trigger, b"").unwrap();
        pty.wait_for_text("STALLED");
        // A stop signal still ends the session cleanly, and the reason
        // is still given.
        pty.signal(libc::SIGTERM);
        let status = pty.wait();
        assert_eq!(status.code(), Some(1), "{view}: {status}");
        pty.assert_restored();
        let rest = pty.after_restore();
        assert!(rest.contains("live data stopped"), "{view}: {rest:?}");
    }
}
