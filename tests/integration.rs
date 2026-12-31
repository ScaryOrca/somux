//! End-to-end tests: run the real `somux` binary inside a PTY and inspect the
//! screen through a VT100 parser.

use std::ffi::CString;
use std::fs;
use std::num::NonZeroU16;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_socket() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("somux-it-{}-{}.sock", std::process::id(), n))
}

fn test_hostname() -> String {
    let mut buf = [0u8; 256];
    let r = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    assert_eq!(r, 0, "gethostname failed");
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).trim().to_string()
}

fn cleanup(socket: &Path) {
    let _ = Command::new(env!("CARGO_BIN_EXE_somux"))
        .args(["kill-server"])
        .env("SOMUX_SOCKET", socket)
        .output();
    for _ in 0..200 {
        if !socket.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let _ = fs::remove_file(socket);
}

fn run_cli(socket: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_somux"))
        .args(args)
        .env("SOMUX_SOCKET", socket)
        .env("SHELL", "/bin/sh")
        .output()
        .expect("run somux cli")
}

fn cli_stdout(socket: &Path, args: &[&str]) -> String {
    let out = run_cli(socket, args);
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn cli_stderr(socket: &Path, args: &[&str]) -> String {
    let out = run_cli(socket, args);
    String::from_utf8_lossy(&out.stderr).to_string()
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

struct TestClient {
    pid: i32,
    master: RawFd,
    parser: vt100::Parser,
    rows: u16,
    cols: u16,
    eof: bool,
    reaped: bool,
    raw: Vec<u8>,
    query_tail: Vec<u8>,
    answered_fg: bool,
    answered_bg: bool,
}

impl TestClient {
    fn spawn(args: &[&str], socket: &Path, cwd: &Path, rows: u16, cols: u16) -> Self {
        let exe = env!("CARGO_BIN_EXE_somux");
        let argv_c: Vec<CString> = std::iter::once(exe)
            .chain(args.iter().copied())
            .map(|s| CString::new(s).unwrap())
            .collect();
        let mut argv: Vec<*const libc::c_char> = argv_c.iter().map(|s| s.as_ptr()).collect();
        argv.push(ptr::null());

        let mut env_parts: Vec<Vec<u8>> = Vec::new();
        for (k, v) in std::env::vars_os() {
            if k == "SOMUX_SOCKET"
                || k == "SHELL"
                || k == "TERM"
                || k == "HOME"
                || k == "HISTFILE"
            {
                continue;
            }
            let mut b = k.as_bytes().to_vec();
            b.push(b'=');
            b.extend_from_slice(v.as_bytes());
            env_parts.push(b);
        }
        env_parts.push(format!("SOMUX_SOCKET={}", socket.to_string_lossy()).into_bytes());
        env_parts.push(b"SHELL=/bin/sh".to_vec());
        env_parts.push(b"TERM=xterm-256color".to_vec());
        // Keep test shells from reading or writing the real user's dotfiles
        // (in particular ~/.bash_history) by giving each test an isolated HOME.
        env_parts.push(format!("HOME={}", cwd.to_string_lossy()).into_bytes());
        env_parts.push(b"HISTFILE=/dev/null".to_vec());
        let env_c: Vec<CString> = env_parts
            .into_iter()
            .map(|b| CString::new(b).unwrap())
            .collect();
        let mut envp: Vec<*const libc::c_char> = env_c.iter().map(|s| s.as_ptr()).collect();
        envp.push(ptr::null());

        let cwd_c = CString::new(cwd.as_os_str().as_bytes()).unwrap();
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        let r =
            unsafe { libc::openpty(&mut master, &mut slave, ptr::null_mut(), ptr::null(), &ws) };
        assert_eq!(r, 0, "openpty failed: {}", std::io::Error::last_os_error());
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            unsafe {
                libc::close(master);
                libc::setsid();
                libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave, 0);
                libc::dup2(slave, 1);
                libc::dup2(slave, 2);
                if slave > 2 {
                    libc::close(slave);
                }
                libc::chdir(cwd_c.as_ptr());
                libc::execve(argv_c[0].as_ptr(), argv.as_ptr(), envp.as_ptr());
                libc::_exit(127);
            }
        }
        unsafe {
            libc::close(slave);
        }
        Self {
            pid,
            master,
            parser: vt100::Parser::new(
                NonZeroU16::new(rows).unwrap(),
                NonZeroU16::new(cols).unwrap(),
                0,
            ),
            rows,
            cols,
            eof: false,
            reaped: false,
            raw: Vec::new(),
            query_tail: Vec::new(),
            answered_fg: false,
            answered_bg: false,
        }
    }

    fn process_output(&mut self, bytes: &[u8]) {
        self.raw.extend_from_slice(bytes);
        self.parser.process(bytes);
        self.maybe_answer_terminal_queries(bytes);
    }

    /// Emulates a light outer terminal: answers the somux client's OSC 10/11
    /// color queries with black foreground and white background.
    fn maybe_answer_terminal_queries(&mut self, bytes: &[u8]) {
        self.query_tail.extend_from_slice(bytes);
        if self.query_tail.len() > 4096 {
            let keep = 256usize.min(self.query_tail.len());
            let drop_n = self.query_tail.len() - keep;
            self.query_tail.drain(..drop_n);
        }
        let mut replies: Vec<Vec<u8>> = Vec::new();
        if !self.answered_fg && contains_subslice(&self.query_tail, b"\x1b]10;?") {
            self.answered_fg = true;
            replies.push(b"\x1b]10;rgb:0000/0000/0000\x1b\\".to_vec());
        }
        if !self.answered_bg && contains_subslice(&self.query_tail, b"\x1b]11;?") {
            self.answered_bg = true;
            replies.push(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\".to_vec());
        }
        for reply in replies {
            self.send(&reply);
        }
    }

    fn pump(&mut self, timeout_ms: i32) -> bool {
        let mut pfd = libc::pollfd {
            fd: self.master,
            events: libc::POLLIN,
            revents: 0,
        };
        let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if r <= 0 {
            return false;
        }
        if pfd.revents & libc::POLLIN != 0 {
            let mut buf = [0u8; 65536];
            let n = unsafe {
                libc::read(
                    self.master,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n > 0 {
                let bytes = buf[..n as usize].to_vec();
                self.process_output(&bytes);
                return true;
            }
            if n == 0 {
                self.eof = true;
            }
            return false;
        }
        if pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            let mut buf = [0u8; 65536];
            let n = unsafe {
                libc::read(
                    self.master,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n > 0 {
                let bytes = buf[..n as usize].to_vec();
                self.process_output(&bytes);
                return true;
            }
            self.eof = true;
        }
        false
    }

    fn wait_for<F: FnMut(&Self) -> bool>(&mut self, timeout_ms: u64, mut cond: F) -> bool {
        let start = Instant::now();
        loop {
            if cond(self) {
                return true;
            }
            if self.eof {
                return cond(self);
            }
            let elapsed = start.elapsed().as_millis() as u64;
            if elapsed >= timeout_ms {
                return cond(self);
            }
            let step = (timeout_ms - elapsed).min(20) as i32;
            if self.pump(step) {
                // Drain the rest of any buffered frame so conditions never
                // observe a partially rendered screen.
                while self.pump(0) {}
            }
        }
    }

    fn wait_text(&mut self, needle: &str, timeout_ms: u64) -> bool {
        let needle = needle.to_string();
        self.wait_for(timeout_ms, move |c| c.screen_text().contains(&needle))
    }

    fn wait_gone(&mut self, needle: &str, timeout_ms: u64) -> bool {
        let needle = needle.to_string();
        self.wait_for(timeout_ms, move |c| !c.screen_text().contains(&needle))
    }

    fn wait_status_contains(&mut self, needle: &str, timeout_ms: u64) -> bool {
        let needle = needle.to_string();
        self.wait_for(timeout_ms, move |c| c.status().contains(&needle))
    }

    fn char_cols(&self, y: u16, ch: char) -> Vec<u16> {
        let row = self.row_text(y);
        row.char_indices()
            .filter(|(_, c)| *c == ch)
            .map(|(i, _)| row[..i].chars().count() as u16)
            .collect()
    }

    /// Vertical divider column inside the outer focus frame, if any.
    fn inner_separator_col(&self, y: u16) -> Option<u16> {
        self.char_cols(y, '│')
            .into_iter()
            .find(|&x| x > 0 && x < self.cols - 1)
    }

    fn screen_text(&self) -> String {
        self.parser.screen().contents()
    }

    fn row_text(&self, y: u16) -> String {
        let screen = self.parser.screen();
        let mut out = String::new();
        for x in 0..self.cols {
            if let Some(cell) = screen.cell(y, x) {
                if cell.is_wide_continuation() {
                    continue;
                }
                let c = cell.contents();
                if c.is_empty() {
                    out.push(' ');
                } else {
                    out.push_str(c);
                }
            }
        }
        out
    }

    /// The bottom status bar row.
    fn status(&self) -> String {
        self.row_text(self.rows - 1)
    }

    /// The session-name part of the status bar (before the two-space gap and
    /// active buffer label).
    fn status_session(&self) -> String {
        self.status()
            .trim_start()
            .split("  ")
            .next()
            .unwrap_or("")
            .trim()
            .to_string()
    }

    fn has_line(&self, needle: &str) -> bool {
        self.screen_text().lines().any(|l| l.trim_end() == needle)
    }

    fn find_text(&self, needle: &str) -> Option<(u16, u16)> {
        for y in 0..self.rows {
            let row = self.row_text(y);
            if let Some(byte_idx) = row.find(needle) {
                let x = row[..byte_idx].chars().count() as u16;
                return Some((x, y));
            }
        }
        None
    }

    fn dump(&self) -> String {
        let mut s = String::new();
        for y in 0..self.rows {
            s.push_str(&format!("{:02}|{}\n", y, self.row_text(y)));
        }
        s
    }

    fn send(&mut self, bytes: &[u8]) {
        let mut off = 0;
        while off < bytes.len() {
            let n = unsafe {
                libc::write(
                    self.master,
                    bytes[off..].as_ptr() as *const libc::c_void,
                    bytes.len() - off,
                )
            };
            assert!(
                n > 0,
                "write to pty failed: {}",
                std::io::Error::last_os_error()
            );
            off += n as usize;
        }
    }

    fn send_str(&mut self, s: &str) {
        self.send(s.as_bytes());
    }

    fn wait_exit(&mut self, timeout_ms: u64) -> Option<i32> {
        let start = Instant::now();
        loop {
            let mut status = 0;
            let r = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
            if r == self.pid {
                self.reaped = true;
                for _ in 0..10 {
                    if !self.pump(10) {
                        break;
                    }
                }
                if libc::WIFEXITED(status) {
                    return Some(libc::WEXITSTATUS(status));
                }
                return Some(-1);
            }
            if r < 0 {
                self.reaped = true;
                return None;
            }
            if start.elapsed().as_millis() as u64 > timeout_ms {
                return None;
            }
            self.pump(20);
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(self.master, libc::TIOCSWINSZ, &ws);
            libc::kill(self.pid, libc::SIGWINCH);
        }
        self.rows = rows;
        self.cols = cols;
        self.parser.set_size(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
        );
    }
}

impl Drop for TestClient {
    fn drop(&mut self) {
        if !self.reaped {
            unsafe {
                libc::kill(self.pid, libc::SIGKILL);
                let mut status = 0;
                libc::waitpid(self.pid, &mut status, 0);
            }
        }
        unsafe {
            libc::close(self.master);
        }
    }
}

fn temp_cwd(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("somux-cwd-{}-{}-{}", std::process::id(), tag, n));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Owns a test socket path and working directory, cleaning up the server and
/// temp directory even if a test panics.
struct TestEnv {
    socket: PathBuf,
    cwd: PathBuf,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        Self {
            socket: unique_socket(),
            cwd: temp_cwd(tag),
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        cleanup(&self.socket);
        let _ = fs::remove_dir_all(&self.cwd);
    }
}

#[test]
fn session_status_bar_detach_and_reattach() {
    let env = TestEnv::new("basic");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let mut c = TestClient::spawn(&["new-session", "-s", "main"], &socket, &cwd, 30, 100);
    assert!(
        c.wait_status_contains("1: sh", 5000),
        "status bar missing buffer:\n{}",
        c.dump()
    );

    // Status bar is on the bottom row and shows session name then active buffer.
    // There is no help/hint text on the right.
    let status = c.status();
    assert!(
        status.contains("main"),
        "status missing session name:\n{}",
        c.dump()
    );
    assert!(
        !status.contains("^a b buffers"),
        "status should not show buffer hint:\n{}",
        c.dump()
    );
    assert!(
        !status.contains("^a ? help"),
        "status should not show help hint:\n{}",
        c.dump()
    );
    assert_eq!(
        status.trim_end(),
        " main  1: sh",
        "status bar should only contain session and active buffer:\n{}",
        c.dump()
    );
    let name_x = status.find("main").unwrap();
    let buf_x = status.find("1: sh").unwrap();
    assert!(
        name_x < buf_x,
        "session name should precede active buffer:\n{}",
        c.dump()
    );
    assert!(
        !status.contains('│'),
        "status bar should not have a divider between session and buffer:\n{}",
        c.dump()
    );

    // Monochrome status bar: black background everywhere, white session and
    // active-buffer text.
    let status_y = c.rows - 1;
    {
        let screen = c.parser.screen();
        for x in 0..c.cols {
            let cell = screen.cell(status_y, x).unwrap();
            assert_eq!(
                cell.bgcolor(),
                vt100::Color::Rgb(0, 0, 0),
                "status bar background should be black at x={x}:\n{}",
                c.dump()
            );
        }
        for (needle, is_bold) in [("main", true), ("1: sh", false)] {
            let byte_idx = status.find(needle).unwrap();
            let x = status[..byte_idx].chars().count() as u16;
            let cell = screen.cell(status_y, x).unwrap();
            assert_eq!(
                cell.fgcolor(),
                vt100::Color::Rgb(255, 255, 255),
                "{needle} should be white on the status bar:\n{}",
                c.dump()
            );
            if is_bold {
                assert!(cell.bold(), "{needle} should be bold:\n{}", c.dump());
            } else {
                assert!(
                    !cell.bold(),
                    "buffer label should not be bold in the status bar:\n{}",
                    c.dump()
                );
            }
        }
    }

    // No sidebar: the first row is pane content, not UI.
    assert!(!c.row_text(0).contains("1: sh"));
    assert!(!c.row_text(0).contains("main"));

    // Pane occupies the full width (no left sidebar); output starts at column 0.
    c.send_str("echo SOMUX_HELLO\r");
    assert!(
        c.wait_text("SOMUX_HELLO", 5000),
        "command output missing:\n{}",
        c.dump()
    );
    assert!(
        c.wait_for(5000, |c| c.has_line("SOMUX_HELLO")),
        "output should start at column 0 with no sidebar:\n{}",
        c.dump()
    );

    // Detach with prefix + d; session and its contents persist.
    c.send(b"\x01d");
    let code = c.wait_exit(3000).expect("client should exit after detach");
    assert_eq!(code, 0);
    drop(c);

    let ls = cli_stdout(&socket, &["ls"]);
    assert!(ls.contains("main: 1 buffer (0 attached)"), "ls was: {ls}");

    let mut c2 = TestClient::spawn(&["attach", "-t", "main"], &socket, &cwd, 30, 100);
    assert!(
        c2.wait_status_contains("main", 5000),
        "reattach missing status bar:\n{}",
        c2.dump()
    );
    assert!(c2.wait_status_contains("1: sh", 5000), "{}", c2.dump());
    assert!(
        c2.wait_text("SOMUX_HELLO", 5000),
        "reattached screen missing output:\n{}",
        c2.dump()
    );

    c2.send(b"\x01d");
    assert_eq!(c2.wait_exit(3000), Some(0));
}

#[test]
fn buffers_are_hidden_and_chooser_selects_them() {
    let env = TestEnv::new("buffers");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let mut c = TestClient::spawn(&["new", "-s", "bufs"], &socket, &cwd, 30, 100);
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());
    assert!(!c.status().contains("2: sh"));
    assert!(!c.screen_text().contains("2: sh"));

    // Create a second buffer: inactive buffer names are not shown anywhere,
    // and only the active buffer appears in the status bar.
    c.send(b"\x01c");
    assert!(
        c.wait_status_contains("2: sh", 5000),
        "second buffer missing:\n{}",
        c.dump()
    );
    assert!(
        c.wait_for(3000, |c| !c.screen_text().contains("1: sh")),
        "inactive buffer should be hidden:\n{}",
        c.dump()
    );

    c.send_str("echo BUF_TWO_MARK\r");
    assert!(c.wait_text("BUF_TWO_MARK", 5000), "{}", c.dump());

    // Ctrl+a b opens the buffer list, showing both buffers.
    c.send(b"\x01b");
    assert!(
        c.wait_text("Buffers", 3000),
        "buffer chooser missing:\n{}",
        c.dump()
    );
    assert!(
        c.screen_text().contains("1: sh"),
        "chooser should list buffer 1:\n{}",
        c.dump()
    );
    assert!(
        c.screen_text().contains("2: sh"),
        "chooser should list buffer 2:\n{}",
        c.dump()
    );
    assert!(
        c.screen_text().contains("(current)"),
        "chooser should mark active buffer:\n{}",
        c.dump()
    );
    assert!(
        !c.screen_text().contains('▸'),
        "buffer picker should not show an arrow marker:\n{}",
        c.dump()
    );
    assert!(
        !c.screen_text().contains("↑/↓ select") && !c.screen_text().contains("Esc cancel"),
        "buffer picker should not show help text below the list:\n{}",
        c.dump()
    );
    assert!(
        c.screen_text().contains("> "),
        "buffer picker should have a fuzzy search input line:\n{}",
        c.dump()
    );
    {
        // Buffer picker is a white dialog with black text; the selected row
        // is inverted to black bg with white text.
        let selected_y = (0..c.rows - 1)
            .find(|&y| c.row_text(y).contains("2: sh  (current)"))
            .expect("selected buffer row in chooser");
        let selected_row = c.row_text(selected_y);
        let byte_idx = selected_row.find("2: sh").unwrap();
        let x = selected_row[..byte_idx].chars().count() as u16;
        let cell = c.parser.screen().cell(selected_y, x).unwrap();
        assert_eq!(
            cell.bgcolor(),
            vt100::Color::Rgb(0, 0, 0),
            "selected row bg:\n{}",
            c.dump()
        );
        assert_eq!(
            cell.fgcolor(),
            vt100::Color::Rgb(255, 255, 255),
            "selected row fg:\n{}",
            c.dump()
        );

        let other_y = (0..c.rows - 1)
            .find(|&y| c.row_text(y).contains("1: sh"))
            .expect("unselected buffer row in chooser");
        let other_row = c.row_text(other_y);
        let byte_idx = other_row.find("1: sh").unwrap();
        let x = other_row[..byte_idx].chars().count() as u16;
        let cell = c.parser.screen().cell(other_y, x).unwrap();
        assert_eq!(
            cell.bgcolor(),
            vt100::Color::Rgb(255, 255, 255),
            "unselected row bg:\n{}",
            c.dump()
        );
        assert_eq!(
            cell.fgcolor(),
            vt100::Color::Rgb(0, 0, 0),
            "unselected row fg:\n{}",
            c.dump()
        );

        // Border on the item row is also black on white.
        let border_byte = other_row.find('│').expect("dialog left border");
        let border_x = other_row[..border_byte].chars().count() as u16;
        let border_cell = c.parser.screen().cell(other_y, border_x).unwrap();
        assert_eq!(
            border_cell.bgcolor(),
            vt100::Color::Rgb(255, 255, 255),
            "border bg:\n{}",
            c.dump()
        );
        assert_eq!(
            border_cell.fgcolor(),
            vt100::Color::Rgb(0, 0, 0),
            "border fg:\n{}",
            c.dump()
        );
    }

    // Esc cancels the chooser and keeps buffer 2 active.
    c.send(b"\x1b");
    assert!(
        c.wait_gone("Buffers", 3000),
        "Esc should close chooser:\n{}",
        c.dump()
    );
    assert!(c.status().contains("2: sh"));
    assert!(c.screen_text().contains("BUF_TWO_MARK"));

    // Open chooser again, select buffer 1 with the arrow keys and Enter.
    c.send(b"\x01b");
    assert!(c.wait_text("Buffers", 3000), "{}", c.dump());
    c.send(b"\x1b[A"); // Up
    c.send(b"\r");
    assert!(
        c.wait_status_contains("1: sh", 4000),
        "should switch to buffer 1:\n{}",
        c.dump()
    );
    assert!(c.wait_gone("Buffers", 2000), "{}", c.dump());
    assert!(
        c.wait_gone("BUF_TWO_MARK", 3000),
        "buffer 2 content should be hidden:\n{}",
        c.dump()
    );

    // Next/previous buffer still work and restore hidden content.
    c.send(b"\x01n");
    assert!(c.wait_status_contains("2: sh", 4000), "{}", c.dump());
    assert!(
        c.wait_text("BUF_TWO_MARK", 3000),
        "buffer 2 should be restored:\n{}",
        c.dump()
    );
    c.send(b"\x01p");
    assert!(c.wait_status_contains("1: sh", 4000), "{}", c.dump());
    assert!(c.wait_gone("BUF_TWO_MARK", 3000), "{}", c.dump());

    // Rename buffer 1 -> "work".
    c.send(b"\x011");
    assert!(c.wait_status_contains("1: sh", 4000), "{}", c.dump());
    c.send(b"\x01,");
    assert!(
        c.wait_text("Rename buffer", 3000),
        "rename prompt missing:\n{}",
        c.dump()
    );
    assert!(
        !c.screen_text().contains("Enter confirm") && !c.screen_text().contains("Esc cancel"),
        "rename buffer prompt should have no help text:\n{}",
        c.dump()
    );
    {
        // Prompt dialogs use the same white background/black text scheme as
        // the buffer picker.
        let y = (0..c.rows - 1)
            .find(|&y| c.row_text(y).contains("Rename buffer"))
            .expect("prompt title row");
        let row = c.row_text(y);
        let byte = row.find("Rename buffer").unwrap();
        let x = row[..byte].chars().count() as u16;
        let cell = c.parser.screen().cell(y, x).unwrap();
        assert_eq!(
            cell.fgcolor(),
            vt100::Color::Rgb(0, 0, 0),
            "prompt title fg:\n{}",
            c.dump()
        );
        assert_eq!(
            cell.bgcolor(),
            vt100::Color::Rgb(255, 255, 255),
            "prompt title bg:\n{}",
            c.dump()
        );
    }
    c.send(b"\x15work\r");
    assert!(
        c.wait_status_contains("1: work", 5000),
        "renamed buffer missing:\n{}",
        c.dump()
    );
    assert!(
        c.wait_gone("Rename buffer", 2000),
        "prompt should close:\n{}",
        c.dump()
    );
    assert!(!c.status().contains("1: sh"));

    // Rename buffer 2 -> "editor" for fuzzy-finder tests.
    c.send(b"\x012");
    assert!(c.wait_status_contains("2: sh", 4000), "{}", c.dump());
    c.send(b"\x01,");
    assert!(c.wait_text("Rename buffer", 3000), "{}", c.dump());
    c.send(b"\x15editor\r");
    assert!(c.wait_status_contains("2: editor", 5000), "{}", c.dump());
    assert!(c.wait_gone("Rename buffer", 2000), "{}", c.dump());

    // Fuzzy finder: type a subsequence of the buffer name to filter; Enter
    // switches to the top match. The active buffer is "2: editor".
    c.send(b"\x01b");
    assert!(c.wait_text("Buffers", 3000), "{}", c.dump());
    c.send_str("wrk");
    assert!(
        c.wait_text("> wrk", 3000),
        "query text missing:\n{}",
        c.dump()
    );
    assert!(
        c.wait_for(3000, |c| {
            c.screen_text().contains("1: work")
                && !(0..c.rows - 1).any(|y| c.row_text(y).contains("2: editor"))
        }),
        "query 'wrk' should filter to the work buffer only:\n{}",
        c.dump()
    );
    c.send(b"\r");
    assert!(
        c.wait_status_contains("1: work", 4000),
        "Enter should switch to filtered buffer:\n{}",
        c.dump()
    );
    assert!(c.wait_gone("Buffers", 2000), "{}", c.dump());
    assert!(
        c.wait_gone("BUF_TWO_MARK", 3000),
        "buffer 2 content should be hidden:\n{}",
        c.dump()
    );

    // Filter with a more scattered subsequence and switch back to editor.
    c.send(b"\x01b");
    assert!(c.wait_text("Buffers", 3000), "{}", c.dump());
    c.send_str("edt");
    assert!(c.wait_text("> edt", 3000), "{}", c.dump());
    assert!(
        c.wait_for(3000, |c| {
            c.screen_text().contains("2: editor")
                && !(0..c.rows - 1).any(|y| c.row_text(y).contains("1: work"))
        }),
        "query 'edt' should filter to the editor buffer only:\n{}",
        c.dump()
    );
    c.send(b"\x1b[A"); // arrow keys still work (single match stays selected)
    c.send(b"\r");
    assert!(c.wait_status_contains("2: editor", 4000), "{}", c.dump());
    assert!(
        c.wait_text("BUF_TWO_MARK", 3000),
        "buffer 2 should be restored:\n{}",
        c.dump()
    );

    // Buffers can also be picked by number (matching "N: name" labels).
    c.send(b"\x01b");
    assert!(c.wait_text("Buffers", 3000), "{}", c.dump());
    c.send_str("1");
    assert!(c.wait_text("> 1", 3000), "{}", c.dump());
    assert!(
        c.wait_for(3000, |c| {
            c.screen_text().contains("1: work")
                && !(0..c.rows - 1).any(|y| c.row_text(y).contains("2: editor"))
        }),
        "typing 1 should filter to buffer 1:\n{}",
        c.dump()
    );
    c.send(b"\r");
    assert!(
        c.wait_status_contains("1: work", 4000),
        "number filter should pick buffer 1:\n{}",
        c.dump()
    );
    assert!(c.wait_gone("BUF_TWO_MARK", 3000));

    c.send(b"\x01b");
    assert!(c.wait_text("Buffers", 3000), "{}", c.dump());
    c.send_str("2");
    assert!(c.wait_text("> 2", 3000), "{}", c.dump());
    assert!(
        c.wait_for(3000, |c| {
            c.screen_text().contains("2: editor")
                && !(0..c.rows - 1).any(|y| c.row_text(y).contains("1: work"))
        }),
        "typing 2 should filter to buffer 2:\n{}",
        c.dump()
    );
    c.send(b"\r");
    assert!(
        c.wait_status_contains("2: editor", 4000),
        "number filter should pick buffer 2:\n{}",
        c.dump()
    );
    assert!(c.wait_text("BUF_TWO_MARK", 3000));

    // Vim keys (j/k) are query characters now, not navigation; non-matching
    // queries show a no-matches message. Backspace clears the query, Esc closes.
    c.send(b"\x01b");
    assert!(c.wait_text("Buffers", 3000), "{}", c.dump());
    c.send_str("j");
    assert!(
        c.wait_text("No matching buffers", 3000),
        "j should be typed into query:\n{}",
        c.dump()
    );
    assert!(c.screen_text().contains("> j"));
    c.send(b"\x7f");
    assert!(
        c.wait_text(">  ", 3000),
        "backspace should clear the query:\n{}",
        c.dump()
    );
    assert!(c.screen_text().contains("1: work") && c.screen_text().contains("2: editor"));
    c.send(b"\x1b");
    assert!(c.wait_gone("Buffers", 3000));
    assert!(c.status().contains("2: editor"));

    // Kill buffer 2: first cancel with n, then confirm with y.
    c.send(b"\x01&");
    assert!(
        c.wait_text("Kill buffer", 3000),
        "kill prompt missing:\n{}",
        c.dump()
    );
    c.send(b"n");
    assert!(
        c.wait_gone("Kill buffer", 2000),
        "n should cancel:\n{}",
        c.dump()
    );
    assert!(
        c.status().contains("2: editor"),
        "buffer 2 should survive cancel:\n{}",
        c.dump()
    );
    assert!(c.screen_text().contains("BUF_TWO_MARK"));

    c.send(b"\x01&");
    assert!(c.wait_text("Kill buffer", 3000));
    c.send(b"y");
    assert!(
        c.wait_status_contains("1: work", 4000),
        "buffer 1 should become active:\n{}",
        c.dump()
    );
    assert!(
        c.wait_gone("BUF_TWO_MARK", 3000),
        "killed buffer content should vanish:\n{}",
        c.dump()
    );
    assert!(!c.screen_text().contains("2: editor"));

    // Chooser now lists only the remaining buffer.
    c.send(b"\x01b");
    assert!(c.wait_text("Buffers", 3000), "{}", c.dump());
    assert!(c.screen_text().contains("1: work"));
    assert!(!c.screen_text().contains("2: "));
    c.send(b"\x1b");
    assert!(c.wait_gone("Buffers", 3000));
    assert!(c.wait_status_contains("1: work", 2000));

    // Killing the last buffer ends the session and detaches the client.
    c.send(b"\x01&");
    assert!(c.wait_text("Kill buffer", 3000));
    c.send(b"y");
    let code = c
        .wait_exit(4000)
        .expect("client should exit when session ends");
    assert_eq!(code, 0);
    drop(c);

    let out = run_cli(&socket, &["ls"]);
    assert!(
        !out.status.success(),
        "expected no server after last session ended"
    );
}

#[test]
fn panes_split_focus_zoom_resize_kill() {
    let env = TestEnv::new("panes");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let mut c = TestClient::spawn(&["new", "-s", "panes"], &socket, &cwd, 30, 100);
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());
    assert!(c.status().contains("panes"));

    let black = vt100::Color::Rgb(0, 0, 0);
    let light = vt100::Color::Rgb(0xcc, 0xcc, 0xcc);
    let default_bg = vt100::Color::Default;
    let cell_at = |c: &TestClient, x: u16, y: u16| -> (String, vt100::Color, vt100::Color, bool) {
        let cell = c.parser.screen().cell(y, x).unwrap();
        let text = if cell.is_wide_continuation() {
            String::new()
        } else {
            cell.contents().to_string()
        };
        (text, cell.fgcolor(), cell.bgcolor(), cell.bold())
    };

    // Split left/right. Like tmux's joined borders, there is no outer frame:
    // the only vertical border is the shared one at x=49 (outside pane content
    // at columns 0 and 99).
    c.send(b"\x01%");
    assert!(
        c.wait_for(4000, |c| c.inner_separator_col(1).is_some()),
        "expected vertical pane separator:\n{}",
        c.dump()
    );
    let right_pane_sep = c.inner_separator_col(1).unwrap();
    assert_eq!(right_pane_sep, 49, "half split of 100 cols:\n{}", c.dump());
    assert_eq!(
        c.char_cols(5, '│'),
        vec![right_pane_sep],
        "no outer frame borders:\n{}",
        c.dump()
    );
    assert_ne!(
        c.row_text(0).chars().next(),
        Some('╭'),
        "no outer frame corner:\n{}",
        c.dump()
    );

    // tmux two-pane indicator: with the right pane active, only the bottom
    // half of the shared vertical divider is active (bold black); the top half
    // is inactive very light gray.
    assert_eq!(cell_at(&c, right_pane_sep, 0).0, "│");
    assert_eq!(
        cell_at(&c, right_pane_sep, 0).1,
        light,
        "top half should be inactive:\n{}",
        c.dump()
    );
    assert!(!cell_at(&c, right_pane_sep, 0).3);
    assert_eq!(
        cell_at(&c, right_pane_sep, 15).1,
        black,
        "bottom half should be active:\n{}",
        c.dump()
    );
    assert!(cell_at(&c, right_pane_sep, 15).3);
    assert_eq!(cell_at(&c, right_pane_sep, 15).2, default_bg);
    assert_eq!(cell_at(&c, right_pane_sep, 28).1, black);
    assert!(cell_at(&c, right_pane_sep, 28).3);

    c.send_str("echo RIGHT_PANE_MARK\r");
    assert!(c.wait_text("RIGHT_PANE_MARK", 5000), "{}", c.dump());
    let (rx, _) = c.find_text("RIGHT_PANE_MARK").unwrap();
    assert!(
        rx > right_pane_sep,
        "right pane text should be right of separator:\n{}",
        c.dump()
    );

    // Focus left with prefix+h: now the top half of the shared divider is
    // active (bold black) and the bottom half is inactive (light gray).
    c.send(b"\x01h");
    c.send_str("echo LEFT_PANE_MARK\r");
    assert!(c.wait_text("LEFT_PANE_MARK", 5000), "{}", c.dump());
    let (lx, _) = c.find_text("LEFT_PANE_MARK").unwrap();
    assert!(
        lx < right_pane_sep,
        "left pane text should be left of separator:\n{}",
        c.dump()
    );
    assert_eq!(
        cell_at(&c, right_pane_sep, 1).1,
        black,
        "top half should be active:\n{}",
        c.dump()
    );
    assert!(cell_at(&c, right_pane_sep, 1).3);
    assert_eq!(
        cell_at(&c, right_pane_sep, 15).1,
        light,
        "bottom half should be inactive:\n{}",
        c.dump()
    );
    assert!(!cell_at(&c, right_pane_sep, 15).3);

    // Focus right, then split top/bottom inside the right column.
    c.send(b"\x01l");
    c.send(b"\x01\"");
    assert!(
        c.wait_for(4000, |c| {
            (1..c.rows - 1).any(|y| {
                let row = c.row_text(y);
                row.chars()
                    .skip(right_pane_sep as usize + 1)
                    .any(|ch| ch == '─')
            })
        }),
        "expected horizontal separator in right column:\n{}",
        c.dump()
    );
    assert!(
        c.wait_text("RIGHT_PANE_MARK", 3000),
        "top-right pane keeps its content:\n{}",
        c.dump()
    );
    {
        // Three panes: border segments adjacent to the active bottom-right
        // pane are bold black; others are very light gray. Borders join with
        // proper box-drawing junctions:
        // - the root vertical divider meets the horizontal divider at a `├`.
        let top_cell = c.parser.screen().cell(1, right_pane_sep).unwrap();
        assert_eq!(top_cell.contents(), "│");
        assert_eq!(
            top_cell.bgcolor(),
            default_bg,
            "inactive divider bg:\n{}",
            c.dump()
        );
        assert_eq!(
            top_cell.fgcolor(),
            light,
            "inactive divider fg:\n{}",
            c.dump()
        );
        assert!(
            !top_cell.bold(),
            "inactive divider should not be bold:\n{}",
            c.dump()
        );

        let lower_y = c.rows - 3;
        let lower_cell = c.parser.screen().cell(lower_y, right_pane_sep).unwrap();
        assert_eq!(lower_cell.contents(), "│", "dump:\n{}", c.dump());
        assert_eq!(
            lower_cell.bgcolor(),
            default_bg,
            "active divider bg:\n{}",
            c.dump()
        );
        assert_eq!(
            lower_cell.fgcolor(),
            black,
            "active divider fg:\n{}",
            c.dump()
        );
        assert!(lower_cell.bold());

        let h_y = (1..c.rows - 1)
            .find(|&y| {
                c.row_text(y)
                    .chars()
                    .skip(right_pane_sep as usize + 1)
                    .any(|ch| ch == '─')
            })
            .expect("horizontal divider row");
        let h_x = c
            .row_text(h_y)
            .char_indices()
            .skip_while(|(i, _)| (*i as u16) <= right_pane_sep + 1)
            .find(|(_, ch)| *ch == '─')
            .unwrap()
            .0 as u16;
        let h_cell = c.parser.screen().cell(h_y, h_x).unwrap();
        assert_eq!(
            h_cell.bgcolor(),
            default_bg,
            "horizontal divider bg:\n{}",
            c.dump()
        );
        assert_eq!(
            h_cell.fgcolor(),
            black,
            "horizontal divider fg:\n{}",
            c.dump()
        );
        assert!(h_cell.bold());

        // Joined junction at the intersection of the root vertical divider and
        // the right column's horizontal divider is an active `├`.
        assert_eq!(
            cell_at(&c, right_pane_sep, h_y),
            ("├".into(), black, default_bg, true),
            "junction glyph/style:\n{}",
            c.dump()
        );
        // There is no outer frame: row 0 starts with pane content, not a corner.
        assert_ne!(cell_at(&c, 0, 0).0, "╭");
        assert_ne!(cell_at(&c, 99, 0).0, "╮");
    }
    let (_, right_y) = c.find_text("RIGHT_PANE_MARK").unwrap();
    c.send_str("echo BOTTOM_RIGHT_MARK\r");
    assert!(c.wait_text("BOTTOM_RIGHT_MARK", 5000), "{}", c.dump());
    let (bx, by) = c.find_text("BOTTOM_RIGHT_MARK").unwrap();
    assert!(
        by > right_y,
        "new stacked pane should be below old one:\n{}",
        c.dump()
    );
    assert!(bx > right_pane_sep);

    // Directional focus uses the most recently used adjacent pane, like tmux:
    // top-right -> left -> right should return to top-right, not bottom-right.
    let horizontal_divider_y = (1..c.rows - 1)
        .find(|&y| {
            c.row_text(y)
                .chars()
                .skip(right_pane_sep as usize + 1)
                .any(|ch| ch == '─')
        })
        .expect("horizontal divider row");
    c.send(b"\x01k"); // top-right
    c.send(b"\x01h"); // left
    c.send(b"\x01l"); // right: should return to top-right
    c.send_str("echo FOCUS_RETURN_TOP\r");
    assert!(
        c.wait_text("FOCUS_RETURN_TOP", 5000),
        "{}",
        c.dump()
    );
    let (_, return_y) = c.find_text("FOCUS_RETURN_TOP").unwrap();
    assert!(
        return_y < horizontal_divider_y,
        "moving back right should focus the most recently used top-right pane:\n{}",
        c.dump()
    );
    c.send(b"\x01j"); // restore bottom-right as active pane for zoom test
    c.send(b"\x01h"); // left
    c.send(b"\x01l"); // right: should return to bottom-right
    c.send_str("echo FOCUS_RETURN_BOTTOM\r");
    assert!(
        c.wait_text("FOCUS_RETURN_BOTTOM", 5000),
        "{}",
        c.dump()
    );
    let (_, return_bottom_y) = c.find_text("FOCUS_RETURN_BOTTOM").unwrap();
    assert!(
        return_bottom_y > horizontal_divider_y,
        "moving back right should focus the most recently used bottom-right pane:\n{}",
        c.dump()
    );

    // Zoom the active pane (bottom right): other panes hidden.
    c.send(b"\x01z");
    assert!(
        c.wait_gone("LEFT_PANE_MARK", 3000),
        "zoom should hide other panes:\n{}",
        c.dump()
    );
    assert!(c.wait_gone("RIGHT_PANE_MARK", 3000), "{}", c.dump());
    assert!(c.wait_text("BOTTOM_RIGHT_MARK", 3000), "{}", c.dump());
    assert!(
        c.wait_for(2000, |c| c.status().trim_end().ends_with("ZOOM")),
        "zoom indicator missing from status bar:\n{}",
        c.dump()
    );
    // Copy mode and zoom indicators can be shown together.
    c.send(b"\x01[");
    assert!(
        c.wait_for(2000, |c| c
            .status()
            .trim_end()
            .ends_with("COPY  ZOOM")),
        "copy and zoom indicators should combine:\n{}",
        c.dump()
    );
    c.send(b"\x1b");
    assert!(
        c.wait_for(2000, |c| {
            let status = c.status();
            !status.contains("COPY") && status.trim_end().ends_with("ZOOM")
        }),
        "leaving copy mode should keep the zoom indicator:\n{}",
        c.dump()
    );
    // Prefix indicator also combines with zoom.
    c.send(b"\x01");
    assert!(
        c.wait_for(2000, |c| {
            let status = c.status();
            status.contains("^a …") && status.trim_end().ends_with("ZOOM")
        }),
        "prefix and zoom indicators should combine:\n{}",
        c.dump()
    );
    c.send(b"\x1b");
    assert!(
        c.wait_for(3000, |c| !c.status().contains("^a …")),
        "prefix indicator should clear:\n{}",
        c.dump()
    );
    // Unzoom.
    c.send(b"\x01z");
    assert!(
        c.wait_text("LEFT_PANE_MARK", 3000),
        "unzoom should restore panes:\n{}",
        c.dump()
    );
    assert!(c.wait_text("RIGHT_PANE_MARK", 3000), "{}", c.dump());
    assert!(
        c.wait_for(2000, |c| !c.status().contains("ZOOM")),
        "zoom indicator should clear on unzoom:\n{}",
        c.dump()
    );

    // Resize: active pane is bottom-right; Ctrl+Left moves the root separator left.
    let before_sep = c.inner_separator_col(1).unwrap();
    assert_eq!(before_sep, 49, "{}", c.dump());
    c.send(b"\x01\x1b[1;5D"); // prefix + Ctrl+Left
    assert!(
        c.wait_for(4000, |c| c.inner_separator_col(1) == Some(44)),
        "separator should move left after Ctrl+Left resize:\n{}",
        c.dump()
    );

    // Sticky resize mode: keep tapping Ctrl+Left WITHOUT pressing the prefix
    // again; each tap moves the divider one more step (45% -> 40% -> 35%).
    c.send(b"\x1b[1;5D");
    assert!(
        c.wait_for(4000, |c| c.inner_separator_col(1) == Some(39)),
        "second Ctrl+Left without prefix should resize again:\n{}",
        c.dump()
    );
    c.send(b"\x1b[1;5D");
    assert!(
        c.wait_for(4000, |c| c.inner_separator_col(1) == Some(34)),
        "third Ctrl+Left without prefix should resize again:\n{}",
        c.dump()
    );

    // Multiple repeated sequences in one burst also work (35% -> 40% -> 45%).
    c.send(b"\x1b[1;5C\x1b[1;5C");
    assert!(
        c.wait_for(4000, |c| c.inner_separator_col(1) == Some(44)),
        "two Ctrl+Right sequences in one burst should resize twice:\n{}",
        c.dump()
    );

    // After an idle pause the resize window expires by itself (simulating
    // releasing Ctrl): a later Ctrl+Left is forwarded to the pane instead of
    // resizing, and the divider stays put.
    std::thread::sleep(Duration::from_millis(750));
    c.pump(20);
    c.send(b"\x1b[1;5D");
    c.send_str("echo TIMEOUT_EXIT_DONE\r");
    assert!(
        c.wait_text("TIMEOUT_EXIT_DONE", 5000),
        "pane should receive input after resize mode times out:\n{}",
        c.dump()
    );
    assert_eq!(
        c.inner_separator_col(1),
        Some(44),
        "Ctrl+Left after idle timeout should not resize:\n{}",
        c.dump()
    );

    // Re-enter resize mode, then verify an ordinary key exits it immediately
    // and a following Ctrl+Left no longer resizes.
    c.send(b"\x01\x1b[1;5D"); // prefix + Ctrl+Left: 45% -> 40% (separator x=39)
    assert!(
        c.wait_for(4000, |c| c.inner_separator_col(1) == Some(39)),
        "prefix resize should move separator again:\n{}",
        c.dump()
    );
    c.send(b" ");
    c.send(b"\x1b[1;5D");
    c.send_str("echo KEY_EXIT_DONE\r");
    assert!(
        c.wait_text("KEY_EXIT_DONE", 5000),
        "pane should receive input after resize mode exits:\n{}",
        c.dump()
    );
    assert_eq!(
        c.inner_separator_col(1),
        Some(39),
        "Ctrl+Left after leaving resize mode should not resize:\n{}",
        c.dump()
    );

    // Kill the active pane (confirm with y). We are back to two panes
    // (left + top-right), so the tmux half-border indicator applies: the
    // active right pane highlights the bottom half of the divider.
    c.send(b"\x01x");
    assert!(
        c.wait_text("Kill pane", 3000),
        "kill prompt missing:\n{}",
        c.dump()
    );
    assert!(
        c.screen_text().contains("Kill the active pane? [y/N]"),
        "kill prompt question missing:\n{}",
        c.dump()
    );
    assert!(
        !c.screen_text().contains("y confirm"),
        "kill prompt should not show extra help text:\n{}",
        c.dump()
    );
    c.send(b"y");
    assert!(
        c.wait_gone("BOTTOM_RIGHT_MARK", 3000),
        "killed pane should vanish:\n{}",
        c.dump()
    );
    assert!(
        c.wait_text("LEFT_PANE_MARK", 3000),
        "other panes remain:\n{}",
        c.dump()
    );
    assert!(c.wait_text("RIGHT_PANE_MARK", 3000), "{}", c.dump());
    let sep_now = c.inner_separator_col(1).unwrap();
    assert_eq!(
        cell_at(&c, sep_now, 1).1,
        light,
        "two-pane right active: top half inactive:\n{}",
        c.dump()
    );
    assert_eq!(
        cell_at(&c, sep_now, 20).1,
        black,
        "two-pane right active: bottom half active:\n{}",
        c.dump()
    );
    assert!(cell_at(&c, sep_now, 20).3);

    // Prefix+o moves focus to the other pane; typing then goes there, and the
    // two-pane indicator switches to the top half (left pane active).
    c.send(b"\x01o");
    c.send_str("echo CYCLE_LEFT\r");
    assert!(c.wait_text("CYCLE_LEFT", 5000), "{}", c.dump());
    let (cx, _) = c.find_text("CYCLE_LEFT").unwrap();
    assert!(
        cx < sep_now,
        "focus should have cycled to the left pane:\n{}",
        c.dump()
    );
    assert_eq!(
        cell_at(&c, sep_now, 1).1,
        black,
        "two-pane left active: top half active:\n{}",
        c.dump()
    );
    assert!(cell_at(&c, sep_now, 1).3);
    assert_eq!(
        cell_at(&c, sep_now, 20).1,
        light,
        "two-pane left active: bottom half inactive:\n{}",
        c.dump()
    );

    c.send(b"\x01d");
    assert_eq!(c.wait_exit(3000), Some(0));
}

#[test]
fn two_pane_stacked_border_indicator() {
    let env = TestEnv::new("stacked");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let mut c = TestClient::spawn(&["new", "-s", "vertical"], &socket, &cwd, 24, 80);
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());

    let black = vt100::Color::Rgb(0, 0, 0);
    let light = vt100::Color::Rgb(0xcc, 0xcc, 0xcc);

    // Stacked two-pane split: outer pane area is 80x23, so the horizontal
    // divider is at row 11 spanning the full width. The newly created bottom
    // pane is active; tmux's two-pane indicator colors the right half of the
    // border (x > 40) active black and leaves the left half light gray.
    c.send(b"\x01\"");
    assert!(
        c.wait_for(4000, |c| {
            c.char_cols(11, '─').len() == c.cols as usize
        }),
        "expected full-width horizontal divider:\n{}",
        c.dump()
    );
    let cell = |c: &TestClient, x: u16, y: u16| {
        let cell = c.parser.screen().cell(y, x).unwrap();
        (
            cell.contents().to_string(),
            cell.fgcolor(),
            cell.bgcolor(),
            cell.bold(),
        )
    };
    assert_eq!(
        cell(&c, 10, 11),
        ("─".into(), light, vt100::Color::Default, false)
    );
    assert_eq!(
        cell(&c, 50, 11),
        ("─".into(), black, vt100::Color::Default, true)
    );
    assert_eq!(
        cell(&c, 40, 11).1,
        light,
        "x<=40 is left half:\n{}",
        c.dump()
    );
    assert_eq!(
        cell(&c, 41, 11).1,
        black,
        "x>40 is right half:\n{}",
        c.dump()
    );

    // Focus the top pane: now the left half (x <= 40) is active black and the
    // right half is light gray.
    c.send(b"\x01k");
    c.send_str("echo TOP_PANE\r");
    assert!(c.wait_text("TOP_PANE", 5000), "{}", c.dump());
    assert_eq!(
        cell(&c, 10, 11),
        ("─".into(), black, vt100::Color::Default, true)
    );
    assert_eq!(
        cell(&c, 40, 11).1,
        black,
        "x<=40 is left half:\n{}",
        c.dump()
    );
    assert_eq!(
        cell(&c, 50, 11),
        ("─".into(), light, vt100::Color::Default, false)
    );
    assert_eq!(
        cell(&c, 41, 11).1,
        light,
        "x>40 is right half:\n{}",
        c.dump()
    );

    // No outer frame lines: only the horizontal divider, none of the screen
    // edges are box-drawing border glyphs.
    assert_eq!(c.char_cols(0, '│'), Vec::<u16>::new());
    assert_eq!(c.row_text(0).chars().filter(|ch| *ch == '─').count(), 0);
    assert_eq!(
        c.row_text(c.rows - 2)
            .chars()
            .filter(|ch| *ch == '─')
            .count(),
        0
    );

    c.send(b"\x01d");
    assert_eq!(c.wait_exit(3000), Some(0));
}

#[test]
fn sessions_switch_rename_list_kill() {
    let env = TestEnv::new("sessions");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let host = test_hostname();
    let mut c = TestClient::spawn(&["new", "-s", "alpha"], &socket, &cwd, 30, 100);
    assert!(c.wait_status_contains("alpha", 5000), "{}", c.dump());
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());
    c.send_str("echo ALPHA_MARKER\r");
    assert!(c.wait_text("ALPHA_MARKER", 5000), "{}", c.dump());

    // New session via prefix+C defaults to the hostname and switches to it.
    c.send(b"\x01C");
    assert!(
        c.wait_text(&format!("new session: {host}"), 4000),
        "toast missing hostname session name:\n{}",
        c.dump()
    );
    assert!(
        c.wait_for(4000, |c| c.status_session() == host),
        "status bar should show hostname session:\n{}",
        c.dump()
    );
    assert!(c.wait_status_contains("1: sh", 3000));
    assert!(
        c.wait_gone("ALPHA_MARKER", 3000),
        "new session should have fresh screen:\n{}",
        c.dump()
    );
    c.send_str("echo HOST_MARKER\r");
    assert!(c.wait_text("HOST_MARKER", 5000), "{}", c.dump());

    let ls = cli_stdout(&socket, &["ls"]);
    assert!(ls.contains("alpha: 1 buffer (0 attached)"), "ls was:\n{ls}");
    assert!(
        ls.contains(&format!("{host}: 1 buffer (1 attached)")),
        "ls was:\n{ls}"
    );

    // Rename the hostname session -> beta.
    c.send(b"\x01$");
    assert!(c.wait_text("Rename session", 3000), "{}", c.dump());
    assert!(
        !c.screen_text().contains("Enter confirm") && !c.screen_text().contains("Esc cancel"),
        "rename session prompt should have no help text:\n{}",
        c.dump()
    );
    c.send(b"\x15beta\r");
    assert!(
        c.wait_for(4000, |c| c.status_session() == "beta"),
        "status bar should show beta:\n{}",
        c.dump()
    );
    let ls = cli_stdout(&socket, &["ls"]);
    assert!(ls.contains("beta: 1 buffer (1 attached)"), "ls was:\n{ls}");
    assert!(!ls.contains(&format!("{host}:")));

    // Session chooser: switch back to alpha (Up from beta, since alpha is first).
    c.send(b"\x01s");
    assert!(
        c.wait_text("Sessions", 3000),
        "chooser missing:\n{}",
        c.dump()
    );
    assert!(c.wait_text("alpha", 3000));
    {
        // Session chooser matches the buffer picker's white dialog scheme,
        // with the selected row inverted (black bg, white text).
        let white = vt100::Color::Rgb(255, 255, 255);
        let black = vt100::Color::Rgb(0, 0, 0);
        let title_y = (0..c.rows - 1)
            .find(|&y| c.row_text(y).contains("Sessions"))
            .expect("session chooser title row");
        let title_row = c.row_text(title_y);
        let byte = title_row.find("Sessions").unwrap();
        let x = title_row[..byte].chars().count() as u16;
        let title_cell = c.parser.screen().cell(title_y, x).unwrap();
        assert_eq!(
            title_cell.fgcolor(),
            black,
            "session chooser title fg:\n{}",
            c.dump()
        );
        assert_eq!(
            title_cell.bgcolor(),
            white,
            "session chooser title bg:\n{}",
            c.dump()
        );

        let beta_y = (0..c.rows - 1)
            .find(|&y| c.row_text(y).contains("beta"))
            .expect("selected session row");
        let beta_row = c.row_text(beta_y);
        let byte = beta_row.find("beta").unwrap();
        let x = beta_row[..byte].chars().count() as u16;
        let beta_cell = c.parser.screen().cell(beta_y, x).unwrap();
        assert_eq!(
            beta_cell.fgcolor(),
            white,
            "selected session fg:\n{}",
            c.dump()
        );
        assert_eq!(
            beta_cell.bgcolor(),
            black,
            "selected session bg:\n{}",
            c.dump()
        );

        let alpha_y = (0..c.rows - 1)
            .find(|&y| c.row_text(y).contains("alpha"))
            .expect("unselected session row");
        let alpha_row = c.row_text(alpha_y);
        let byte = alpha_row.find("alpha").unwrap();
        let x = alpha_row[..byte].chars().count() as u16;
        let alpha_cell = c.parser.screen().cell(alpha_y, x).unwrap();
        assert_eq!(
            alpha_cell.fgcolor(),
            black,
            "unselected session fg:\n{}",
            c.dump()
        );
        assert_eq!(
            alpha_cell.bgcolor(),
            white,
            "unselected session bg:\n{}",
            c.dump()
        );
    }
    assert!(
        !c.screen_text().contains('▸'),
        "chooser should not show an arrow marker:\n{}",
        c.dump()
    );
    c.send(b"\x1b[A"); // Up
    c.send(b"\r");
    assert!(
        c.wait_for(4000, |c| c.status_session() == "alpha"),
        "should switch to alpha:\n{}",
        c.dump()
    );
    assert!(
        c.wait_text("ALPHA_MARKER", 4000),
        "alpha screen should be restored:\n{}",
        c.dump()
    );
    assert!(
        c.wait_gone("Sessions", 2000),
        "chooser should close:\n{}",
        c.dump()
    );

    // Help overlay lists the new buffer chooser key and closes on any key.
    c.send(b"\x01?");
    assert!(
        c.wait_text("Keybindings", 3000),
        "help missing:\n{}",
        c.dump()
    );
    assert!(
        c.screen_text().contains("list / select buffer"),
        "help missing ^a b entry:\n{}",
        c.dump()
    );
    {
        // Help overlay also matches the white dialog scheme.
        let y = (0..c.rows - 1)
            .find(|&y| c.row_text(y).contains("Keybindings"))
            .expect("help title row");
        let row = c.row_text(y);
        let byte = row.find("Keybindings").unwrap();
        let x = row[..byte].chars().count() as u16;
        let cell = c.parser.screen().cell(y, x).unwrap();
        assert_eq!(
            cell.fgcolor(),
            vt100::Color::Rgb(0, 0, 0),
            "help title fg:\n{}",
            c.dump()
        );
        assert_eq!(
            cell.bgcolor(),
            vt100::Color::Rgb(255, 255, 255),
            "help title bg:\n{}",
            c.dump()
        );
    }
    c.send(b"q");
    assert!(
        c.wait_gone("Keybindings", 2000),
        "help should close:\n{}",
        c.dump()
    );

    // Prefix indicator appears in the status bar while waiting for the command key.
    c.send(b"\x01");
    assert!(
        c.wait_text("^a …", 2000),
        "prefix indicator missing:\n{}",
        c.dump()
    );
    assert!(
        c.status().contains("^a …"),
        "prefix indicator should be in status bar:\n{}",
        c.dump()
    );
    c.send(b"\x1b"); // bare Esc cancels the prefix after a short timeout
    assert!(
        c.wait_gone("^a …", 3000),
        "prefix indicator should clear:\n{}",
        c.dump()
    );

    // Detach; both sessions persist.
    c.send(b"\x01d");
    assert_eq!(c.wait_exit(3000), Some(0));
    drop(c);
    let ls = cli_stdout(&socket, &["ls"]);
    assert!(ls.contains("alpha: 1 buffer (0 attached)"), "ls was:\n{ls}");
    assert!(ls.contains("beta: 1 buffer (0 attached)"), "ls was:\n{ls}");

    // Attach with no -t picks the most recently active session (alpha).
    let mut recent = TestClient::spawn(&["attach"], &socket, &cwd, 30, 100);
    assert!(
        recent.wait_for(5000, |c| c.status_session() == "alpha"),
        "default attach should pick alpha:\n{}",
        recent.dump()
    );
    assert!(recent.wait_text("ALPHA_MARKER", 4000), "{}", recent.dump());
    recent.send(b"\x01d");
    assert_eq!(recent.wait_exit(3000), Some(0));
    drop(recent);

    // Attach to beta from CLI.
    let mut c2 = TestClient::spawn(&["attach", "-t", "beta"], &socket, &cwd, 30, 100);
    assert!(
        c2.wait_for(5000, |c| c.status_session() == "beta"),
        "{}",
        c2.dump()
    );
    assert!(c2.wait_text("HOST_MARKER", 4000), "{}", c2.dump());

    // Kill alpha from CLI; beta stays.
    let out = run_cli(&socket, &["kill-session", "-t", "alpha"]);
    assert!(out.status.success(), "kill-session failed: {:?}", out);
    let ls = cli_stdout(&socket, &["ls"]);
    assert!(!ls.contains("alpha"), "ls was:\n{ls}");
    assert!(ls.contains("beta: 1 buffer (1 attached)"), "ls was:\n{ls}");
    assert!(!c2.eof);

    // Killing the server detaches attached clients with a message.
    let out = run_cli(&socket, &["kill-server"]);
    assert!(out.status.success());
    let code = c2
        .wait_exit(3000)
        .expect("client should exit on kill-server");
    assert_eq!(code, 0);
    let raw = String::from_utf8_lossy(&c2.raw).to_string();
    assert!(
        raw.contains("server exiting") || c2.screen_text().contains("server exiting"),
        "expected detach message, raw tail: {:?}",
        &raw[raw.len().saturating_sub(300)..]
    );
    drop(c2);
}

#[test]
fn literal_prefix_and_cli_errors() {
    let env = TestEnv::new("misc");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();

    // No server yet: ls/attach fail cleanly.
    assert!(!run_cli(&socket, &["ls"]).status.success());
    let err = cli_stderr(&socket, &["attach", "-t", "nope"]);
    assert!(err.contains("no server running"), "stderr was: {err}");

    let host = test_hostname();
    let mut c = TestClient::spawn(&[], &socket, &cwd, 24, 90); // default new session, auto name = hostname
    assert!(
        c.wait_for(5000, |c| c.status_session() == host),
        "default session should be named {host}:\n{}",
        c.dump()
    );
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());

    // Duplicate session name is rejected.
    let mut dup = TestClient::spawn(&["new", "-s", host.as_str()], &socket, &cwd, 24, 90);
    assert_eq!(
        dup.wait_exit(3000),
        Some(1),
        "duplicate session should fail"
    );
    let raw = String::from_utf8_lossy(&dup.raw).to_string();
    assert!(raw.contains("duplicate session"), "output was: {raw}");

    // Missing session attach is rejected.
    let mut ghost = TestClient::spawn(&["attach", "-t", "ghost"], &socket, &cwd, 24, 90);
    assert_eq!(
        ghost.wait_exit(3000),
        Some(1),
        "missing session should fail"
    );
    let raw = String::from_utf8_lossy(&ghost.raw).to_string();
    assert!(raw.contains("can't find session"), "output was: {raw}");

    // A second default-named session appends -1, then -2, etc.
    c.send(b"\x01C");
    assert!(
        c.wait_text(&format!("new session: {host}-1"), 4000),
        "expected hostname-1 session:\n{}",
        c.dump()
    );
    assert!(
        c.wait_for(4000, |c| c.status_session() == format!("{host}-1")),
        "status bar should show {host}-1:\n{}",
        c.dump()
    );

    // Send a literal Ctrl+a to the pane: run `cat` and look for its ^A echo.
    c.send_str("cat\r");
    std::thread::sleep(Duration::from_millis(300));
    c.pump(100);
    c.send(b"\x01\x01");
    c.send(b"\x04"); // EOF to cat
    assert!(
        c.wait_text("^A", 4000),
        "literal Ctrl+a should reach the pane:\n{}",
        c.dump()
    );
    c.send_str("echo AFTER_LITERAL\r");
    assert!(
        c.wait_text("AFTER_LITERAL", 5000),
        "shell should still work:\n{}",
        c.dump()
    );

    // Resize the terminal; content and status bar remain visible at the new size.
    c.resize(35, 110);
    std::thread::sleep(Duration::from_millis(200));
    let second = format!("{host}-1");
    assert!(
        c.wait_for(3000, |c| c.status_session() == second),
        "after resize:\n{}",
        c.dump()
    );
    assert!(
        c.wait_status_contains("1: sh", 3000),
        "after resize:\n{}",
        c.dump()
    );

    c.send(b"\x01d");
    assert_eq!(c.wait_exit(3000), Some(0));
    drop(c);
}

#[test]
fn shell_exit_ends_session_and_server() {
    let env = TestEnv::new("exit");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let mut c = TestClient::spawn(&["new", "-s", "solo"], &socket, &cwd, 30, 100);
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());
    c.send_str("exit\r");
    let code = c
        .wait_exit(5000)
        .expect("client should exit when shell exits");
    assert_eq!(code, 0);
    let raw = String::from_utf8_lossy(&c.raw).to_string();
    assert!(
        raw.contains("session solo ended"),
        "expected end message, raw tail: {:?}",
        &raw[raw.len().saturating_sub(300)..]
    );
    drop(c);
    let out = run_cli(&socket, &["ls"]);
    assert!(
        !out.status.success(),
        "server should exit after last session ended"
    );
}

#[test]
fn multiple_clients_share_session() {
    let env = TestEnv::new("multi");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let mut a = TestClient::spawn(&["new", "-s", "shared"], &socket, &cwd, 30, 100);
    assert!(a.wait_status_contains("1: sh", 5000), "{}", a.dump());
    a.send_str("echo SHARED_MARK\r");
    assert!(a.wait_text("SHARED_MARK", 5000), "{}", a.dump());

    let mut b = TestClient::spawn(&["attach", "-t", "shared"], &socket, &cwd, 30, 100);
    assert!(
        b.wait_text("SHARED_MARK", 5000),
        "second client should see existing screen:\n{}",
        b.dump()
    );
    let ls = cli_stdout(&socket, &["ls"]);
    assert!(
        ls.contains("shared: 1 buffer (2 attached)"),
        "ls was:\n{ls}"
    );

    // Typing in one client's pane is visible in both.
    b.send_str("echo FROM_B_CLIENT\r");
    assert!(b.wait_text("FROM_B_CLIENT", 5000), "{}", b.dump());
    assert!(
        a.wait_text("FROM_B_CLIENT", 5000),
        "first client should see second client's input:\n{}",
        a.dump()
    );

    // Creating and switching buffers affects the shared session.
    a.send(b"\x01c");
    assert!(a.wait_status_contains("2: sh", 5000), "{}", a.dump());
    assert!(
        b.wait_status_contains("2: sh", 5000),
        "second client should follow buffer switch:\n{}",
        b.dump()
    );
    assert!(a.status().contains("2: sh") && !a.status().contains("1: sh"));
    assert!(b.status().contains("2: sh") && !b.status().contains("1: sh"));

    // Second client picks buffer 1 from the chooser; both clients update.
    b.send(b"\x01b");
    assert!(b.wait_text("Buffers", 3000), "{}", b.dump());
    b.send(b"\x1b[A"); // Up to buffer 1
    b.send(b"\r");
    assert!(b.wait_status_contains("1: sh", 4000), "{}", b.dump());
    assert!(
        a.wait_status_contains("1: sh", 4000),
        "first client should follow chooser switch:\n{}",
        a.dump()
    );
    assert!(
        a.wait_text("SHARED_MARK", 3000),
        "buffer 1 content restored on both:\n{}",
        a.dump()
    );
    assert!(b.wait_text("SHARED_MARK", 3000));
    assert!(a.wait_gone("Buffers", 2000));

    // Killing the session from the CLI detaches both clients.
    let out = run_cli(&socket, &["kill-session", "-t", "shared"]);
    assert!(out.status.success(), "kill-session failed: {:?}", out);
    assert_eq!(a.wait_exit(3000), Some(0));
    assert_eq!(b.wait_exit(3000), Some(0));
    let raw = String::from_utf8_lossy(&b.raw).to_string();
    assert!(
        raw.contains("session shared killed"),
        "raw tail: {:?}",
        &raw[raw.len().saturating_sub(300)..]
    );
    drop(a);
    drop(b);
    assert!(!run_cli(&socket, &["ls"]).status.success());
}

#[test]
fn multiple_clients_follow_latest_active_size() {
    let env = TestEnv::new("multi-size");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let mut large = TestClient::spawn(&["new", "-s", "sized"], &socket, &cwd, 30, 100);
    assert!(large.wait_status_contains("1: sh", 5000), "{}", large.dump());

    // Attaching a smaller client shrinks the shared session.
    let mut small = TestClient::spawn(&["attach", "-t", "sized"], &socket, &cwd, 15, 60);
    assert!(small.wait_status_contains("1: sh", 5000), "{}", small.dump());
    small.send_str("echo SMALL_SIZE=$(stty size)\r");
    assert!(
        small.wait_text("SMALL_SIZE=14 60", 5000),
        "session should shrink to the attached client size:\n{}",
        small.dump()
    );

    // Input from the larger client makes it the active/controlling client
    // again, so the session expands to its size.
    large.send_str("echo LARGE_SIZE=$(stty size)\r");
    assert!(
        large.wait_text("LARGE_SIZE=29 100", 5000),
        "session should expand when the larger client is used again:\n{}",
        large.dump()
    );

    // Input from the smaller client shrinks it again.
    small.send_str("echo SMALL_AGAIN=$(stty size)\r");
    assert!(
        small.wait_text("SMALL_AGAIN=14 60", 5000),
        "session should shrink when the smaller client is used again:\n{}",
        small.dump()
    );

    // Detaching the smaller (latest) client makes the remaining larger client
    // latest again, expanding the session without requiring input from it.
    small.send(b"\x01d");
    assert_eq!(small.wait_exit(3000), Some(0));
    assert!(
        large.wait_status_contains("1: sh", 4000),
        "session should expand to the remaining client after detach:\n{}",
        large.dump()
    );
    large.send_str("echo LARGE_AGAIN=$(stty size)\r");
    assert!(
        large.wait_text("LARGE_AGAIN=29 100", 5000),
        "session should remain at the larger remaining client size:\n{}",
        large.dump()
    );

    large.send(b"\x01d");
    assert_eq!(large.wait_exit(3000), Some(0));
}

#[test]
fn panes_answer_color_scheme_queries_for_light_terminal() {
    let env = TestEnv::new("theme");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    // TestClient answers the outer terminal's color queries as a light theme
    // (black foreground, white background), like Ghostty with background
    // #ffffff.
    let mut c = TestClient::spawn(&["new", "-s", "theme"], &socket, &cwd, 30, 100);
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());

    // The server derives light mode from the client's detected colors and
    // exports COLORFGBG for shells/children.
    c.send_str("echo COLORFGBG=$COLORFGBG\r");
    assert!(
        c.wait_text("COLORFGBG=0;15", 5000),
        "expected light COLORFGBG in pane shell:\n{}",
        c.dump()
    );

    // OSC 11 background query (what OpenCode's TUI uses): reply must be white.
    c.send_str(
        "stty raw -echo; printf '\\033]11;?\\033\\\\'; dd bs=1 count=25 2>/dev/null | cat -v; stty sane; echo OSC11_DONE\r",
    );
    assert!(
        c.wait_text("rgb:ffff/ffff/ffff", 5000),
        "expected white OSC 11 reply inside pane:\n{}",
        c.dump()
    );
    assert!(c.wait_text("OSC11_DONE", 5000), "{}", c.dump());

    // OSC 10 foreground query: reply must be black.
    c.send_str(
        "stty raw -echo; printf '\\033]10;?\\033\\\\'; dd bs=1 count=25 2>/dev/null | cat -v; stty sane; echo OSC10_DONE\r",
    );
    assert!(
        c.wait_text("rgb:0000/0000/0000", 5000),
        "expected black OSC 10 reply inside pane:\n{}",
        c.dump()
    );
    assert!(c.wait_text("OSC10_DONE", 5000), "{}", c.dump());

    // CSI ?996n color-scheme query: reply ?997;2n = light.
    c.send_str(
        "stty raw -echo; printf '\\033[?996n'; dd bs=1 count=9 2>/dev/null | cat -v; stty sane; echo CSI996_DONE\r",
    );
    assert!(
        c.wait_text("997;2n", 5000),
        "expected light CSI ?996n reply inside pane:\n{}",
        c.dump()
    );
    assert!(c.wait_text("CSI996_DONE", 5000), "{}", c.dump());
    assert!(!c.screen_text().contains("997;1n"));

    c.send(b"\x01d");
    assert_eq!(c.wait_exit(3000), Some(0));
}

#[test]
fn pane_cursor_style_is_forwarded_to_outer_terminal() {
    let env = TestEnv::new("cursor-style");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let mut c = TestClient::spawn(&["new", "-s", "cursor"], &socket, &cwd, 15, 80);
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());

    c.send_str("printf '\\033[6 q'\r");
    assert!(
        c.wait_for(3000, |c| {
            c.parser.screen().cursor_style() == vt100::CursorStyle::SteadyVerticalBar
        }),
        "steady vertical bar cursor should be forwarded:\n{}",
        c.dump()
    );

    c.send_str("printf '\\033[5 q'\r");
    assert!(
        c.wait_for(3000, |c| {
            c.parser.screen().cursor_style() == vt100::CursorStyle::BlinkVerticalBar
        }),
        "blinking vertical bar cursor should be forwarded:\n{}",
        c.dump()
    );

    c.send_str("printf '\\033[3 q'\r");
    assert!(
        c.wait_for(3000, |c| {
            c.parser.screen().cursor_style() == vt100::CursorStyle::BlinkUnderline
        }),
        "blinking underline cursor should be forwarded:\n{}",
        c.dump()
    );

    c.send_str("printf '\\033[0 q'\r");
    assert!(
        c.wait_for(3000, |c| {
            c.parser.screen().cursor_style() == vt100::CursorStyle::Default
        }),
        "default cursor style should be forwarded:\n{}",
        c.dump()
    );

    c.send_str("printf '\\033[6 q'\r");
    assert!(
        c.wait_for(3000, |c| {
            c.parser.screen().cursor_style() == vt100::CursorStyle::SteadyVerticalBar
        }),
        "vertical bar cursor should be forwarded before detach:\n{}",
        c.dump()
    );

    // Detaching restores the outer terminal's default cursor style.
    c.send(b"\x01d");
    assert_eq!(c.wait_exit(3000), Some(0));
    assert_eq!(
        c.parser.screen().cursor_style(),
        vt100::CursorStyle::Default,
        "detach should restore the default cursor style"
    );
}

#[test]
fn scrollback_mouse_wheel_and_click_focus() {
    let env = TestEnv::new("scroll");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let mut c = TestClient::spawn(&["new", "-s", "scroll"], &socket, &cwd, 15, 80);
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());

    // The client enables SGR mouse button-event reporting on the outer
    // terminal while attached.
    assert!(
        contains_subslice(&c.raw, b"\x1b[?1002h") && contains_subslice(&c.raw, b"\x1b[?1006h"),
        "client should enable mouse reporting on the outer terminal"
    );

    // Produce more lines than the 14-row pane can display.
    c.send_str("i=1; while [ $i -le 80 ]; do echo SCROLL_LINE_$i; i=$((i+1)); done\r");
    assert!(c.wait_text("SCROLL_LINE_80", 5000), "{}", c.dump());
    assert!(
        c.wait_for(2000, |c| c.has_line("SCROLL_LINE_80")),
        "{}",
        c.dump()
    );
    assert!(
        !c.has_line("SCROLL_LINE_1"),
        "line 1 should be in scrollback:\n{}",
        c.dump()
    );
    assert!(
        !c.parser.screen().hide_cursor(),
        "cursor should be visible at the live view"
    );

    // Mouse wheel up over the pane scrolls into scrollback and hides the
    // cursor. Send 8 notches in one burst (5 lines each).
    let before = c.screen_text();
    let wheel_up = b"\x1b[<64;10;5M".repeat(8);
    c.send(&wheel_up);
    assert!(
        c.wait_for(3000, |c| c.screen_text() != before
            && !c.has_line("SCROLL_LINE_80")),
        "wheel up should scroll into scrollback:\n{}",
        c.dump()
    );
    assert!(
        c.parser.screen().hide_cursor(),
        "cursor should be hidden while scrolled"
    );
    assert!(
        (1..=50).any(|n| c.has_line(&format!("SCROLL_LINE_{n}"))),
        "older scrollback lines should be visible:\n{}",
        c.dump()
    );

    // Wheel down returns to the live bottom view.
    let wheel_down = b"\x1b[<65;10;5M".repeat(10);
    c.send(&wheel_down);
    assert!(
        c.wait_for(3000, |c| c.has_line("SCROLL_LINE_80")),
        "wheel down should return to the bottom:\n{}",
        c.dump()
    );
    assert!(!c.parser.screen().hide_cursor());

    // Keyboard scrolling: prefix + PageUp, then prefix + End (bottom).
    c.send(b"\x01\x1b[5~");
    assert!(
        c.wait_for(3000, |c| !c.has_line("SCROLL_LINE_80")),
        "prefix+PageUp should scroll up:\n{}",
        c.dump()
    );
    c.send(b"\x01\x1b[4~");
    assert!(
        c.wait_for(3000, |c| c.has_line("SCROLL_LINE_80")),
        "prefix+End should jump back to the bottom:\n{}",
        c.dump()
    );

    // Typing into the pane jumps back to the live view if scrolled.
    c.send(b"\x01\x1b[5~");
    assert!(
        c.wait_for(3000, |c| !c.has_line("SCROLL_LINE_80")),
        "{}",
        c.dump()
    );
    c.send_str("echo RESET_SCROLL_DONE\r");
    assert!(c.wait_text("RESET_SCROLL_DONE", 5000), "{}", c.dump());
    assert!(
        c.wait_for(2000, |c| c.has_line("SCROLL_LINE_80")),
        "{}",
        c.dump()
    );

    // Split left/right and click inside the inactive left pane: focus moves
    // there, so subsequent typing goes to the left pane.
    c.send(b"\x01%");
    assert!(
        c.wait_for(4000, |c| c.inner_separator_col(1) == Some(39)),
        "expected vertical separator at x=39:\n{}",
        c.dump()
    );
    c.send(b"\x1b[<0;5;5M\x1b[<0;5;5m");
    c.send_str("echo CLICK_FOCUS_LEFT\r");
    assert!(c.wait_text("CLICK_FOCUS_LEFT", 5000), "{}", c.dump());
    let (x, _) = c.find_text("CLICK_FOCUS_LEFT").unwrap();
    assert!(
        x < 39,
        "typing after clicking the left pane should go to the left pane:\n{}",
        c.dump()
    );

    c.send(b"\x01d");
    assert_eq!(c.wait_exit(3000), Some(0));
}

#[test]
fn copy_mode_keyboard_and_mouse_selection() {
    let env = TestEnv::new("copy");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let mut c = TestClient::spawn(&["new", "-s", "copy"], &socket, &cwd, 20, 80);
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());

    c.send_str("printf 'COPYME OK\\n'\r");
    assert!(
        c.wait_for(10000, |c| {
            // Wait until the line's newline has moved the cursor below it so
            // copy mode starts from a settled cursor position.
            let cursor_y = c.parser.screen().cursor_position().0;
            (0..cursor_y).any(|y| c.row_text(y).trim_end() == "COPYME OK")
        }),
        "{}",
        c.dump()
    );
    let out_y = (0..c.rows - 1)
        .find(|&y| c.row_text(y).trim_end() == "COPYME OK")
        .unwrap();

    // Enter copy mode (prefix+[), move up to the output line, Home, Space to
    // anchor, Right x5 to select "COPYME", then Enter to copy and exit.
    c.send(b"\x01[");
    assert!(
        c.wait_for(5000, |c| c.status().trim_end().ends_with("COPY")),
        "copy mode indicator should be on the right of the status bar:\n{}",
        c.dump()
    );
    c.send(b"\x1b[A");
    c.send(b"\x1b[H");
    c.send(b" ");
    for _ in 0..5 {
        c.send(b"\x1b[C");
    }
    assert!(
        c.wait_for(10000, |c| {
            let cell = c.parser.screen().cell(out_y, 0).unwrap();
            cell.bgcolor() == vt100::Color::Rgb(0, 0, 0)
                && cell.fgcolor() == vt100::Color::Rgb(255, 255, 255)
        }),
        "selection should be highlighted while in copy mode:\n{}",
        c.dump()
    );
    c.send(b"\r");
    assert!(
        c.wait_for(10000, |c| contains_subslice(
            &c.raw,
            b"\x1b]52;c;Q09QWU1F\x1b\\"
        )),
        "OSC 52 clipboard sequence for COPYME missing"
    );
    assert!(
        c.wait_for(10000, |c| !c.status().contains("COPY")),
        "copy mode indicator should clear on exit:\n{}",
        c.dump()
    );

    // Internal clipboard paste: prefix+] writes the copied text to the pane.
    c.send_str("echo ");
    c.send(b"\x01]");
    c.send(b"\r");
    assert!(
        c.wait_for(10000, |c| c.has_line("COPYME")),
        "prefix+] should paste copied text into the shell:\n{}",
        c.dump()
    );

    // Mouse drag selection: press on the first character, drag right 4 cells
    // (selecting "DRAG"), release to copy.
    c.send_str("printf 'DRAG TARGET\\n'\r");
    assert!(
        c.wait_for(10000, |c| {
            (0..c.rows - 1).any(|y| c.row_text(y).trim_end() == "DRAG TARGET")
        }),
        "{}",
        c.dump()
    );
    let drag_y = (0..c.rows - 1)
        .find(|&y| c.row_text(y).trim_end() == "DRAG TARGET")
        .unwrap();
    let press = format!("\x1b[<0;1;{}M", drag_y + 1);
    let motion = format!("\x1b[<32;4;{}M", drag_y + 1);
    let release = format!("\x1b[<0;4;{}m", drag_y + 1);
    c.send(press.as_bytes());
    c.send(motion.as_bytes());
    c.send(release.as_bytes());
    assert!(
        c.wait_for(10000, |c| contains_subslice(
            &c.raw,
            b"\x1b]52;c;RFJBRw==\x1b\\"
        )),
        "OSC 52 clipboard sequence for DRAG missing:\n{}",
        c.dump()
    );

    c.send_str("echo ");
    c.send(b"\x01]");
    c.send(b"\r");
    assert!(
        c.wait_for(10000, |c| c.has_line("DRAG")),
        "pasted DRAG line missing:\n{}",
        c.dump()
    );

    c.send(b"\x01d");
    assert_eq!(c.wait_exit(5000), Some(0));
}

#[test]
fn new_buffer_split_and_session_use_session_cwd() {
    let env = TestEnv::new("cwd");
    let socket = env.socket.clone();
    let cwd = env.cwd.clone();
    let cwd_str = cwd.to_string_lossy().to_string();
    let mut c = TestClient::spawn(&["new", "-s", "cwdtest"], &socket, &cwd, 30, 110);
    assert!(c.wait_status_contains("1: sh", 5000), "{}", c.dump());

    c.send_str("cd /\r");
    c.send_str("echo CWD_ONE=$(pwd)\r");
    assert!(c.wait_text("CWD_ONE=/", 5000), "{}", c.dump());
    assert!(!c.screen_text().contains("CWD_ONE=/home"));

    // Like tmux, new buffers use the session's starting directory, not the
    // active pane's current directory (/).
    c.send(b"\x01c");
    assert!(c.wait_status_contains("2: sh", 5000), "{}", c.dump());
    c.send_str("echo BUF_CWD=$(pwd)\r");
    assert!(
        c.wait_text(&format!("BUF_CWD={cwd_str}"), 5000),
        "new buffer should start in the session cwd:\n{}",
        c.dump()
    );

    // Splits also use the session's starting directory.
    c.send_str("cd /\r");
    c.send(b"\x01%");
    c.send_str("echo SPLIT_CWD=$(pwd)\r");
    assert!(
        c.wait_text(&format!("SPLIT_CWD={cwd_str}"), 5000),
        "new split should start in the session cwd:\n{}",
        c.dump()
    );

    // A new session started from this one inherits its starting directory,
    // not the active pane's current directory (/).
    c.send_str("cd /\r");
    c.send(b"\x01C");
    let host = test_hostname();
    assert!(
        c.wait_text(&format!("new session: {host}"), 4000),
        "new session toast missing:\n{}",
        c.dump()
    );
    c.send_str("echo SESSION_CWD=$(pwd)\r");
    assert!(
        c.wait_text(&format!("SESSION_CWD={cwd_str}"), 5000),
        "new session should start in the previous session cwd:\n{}",
        c.dump()
    );

    c.send(b"\x01d");
    assert_eq!(c.wait_exit(3000), Some(0));
}
